//! 实时音频线程专用的单生产单消费（SPSC）无锁 `f32` 环形缓冲区：
//! 内部容量向上对齐 2 的整数次幂，通过 `Acquire/Release` 原子读写游标同步，
//! 确保 OS 实时音频回调（CoreAudio IOProc / CPAL 渲染与采集回调）内零互斥锁、零堆分配、零系统调用阻塞。
//!
//! @author kongweiguang

use std::{
    cell::UnsafeCell,
    sync::atomic::{AtomicUsize, Ordering},
};

/// 单生产单消费（SPSC）无锁 `f32` 音频环形缓冲。
pub struct LockFreeAudioRingBuffer {
    storage: UnsafeCell<Box<[f32]>>,
    mask: usize,
    capacity: usize,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
}

// SAFETY: 严格限定单生产者写 `write_pos`、单消费者写 `read_pos`（或由外层轻量保护），
// 双方访问互不相交的环形区间并通过 `Acquire/Release` 建立跨线程内存可见性。
unsafe impl Sync for LockFreeAudioRingBuffer {}
unsafe impl Send for LockFreeAudioRingBuffer {}

impl LockFreeAudioRingBuffer {
    /// 创建不小于 `min_samples` 的 2 次幂容量无锁环形缓冲（下限 1024 样本）。
    pub fn with_min_capacity(min_samples: usize) -> Self {
        let capacity = min_samples.max(1024).next_power_of_two();
        Self {
            storage: UnsafeCell::new(vec![0.0_f32; capacity].into_boxed_slice()),
            mask: capacity - 1,
            capacity,
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
        }
    }

    /// 返回环形缓冲最大可容纳样本数。
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// 返回当前可读样本数量快照。
    pub fn available_read(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        w.wrapping_sub(r).min(self.capacity)
    }

    /// 生产者侧无锁写入样本切片；若消费端未及时拉取导致空间不足，仅写入可容纳前缀以保持实时不阻塞。
    pub fn push_slice(&self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = self.capacity.saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write == 0 {
            return 0;
        }

        let start = w & self.mask;
        let first = to_write.min(self.capacity - start);
        let second = to_write - first;

        // SAFETY: `[start..start+first]` 与 `[0..second]` 位于消费者未触及的空闲区间。
        unsafe {
            let buf = &mut *self.storage.get();
            buf[start..start + first].copy_from_slice(&samples[..first]);
            if second > 0 {
                buf[..second].copy_from_slice(&samples[first..to_write]);
            }
        }
        self.write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// 生产者侧将任意多声道交错切片按帧求均值无锁下混写入单声道环形缓冲（零临时堆分配，专供实时播放回调喂 AEC 参考流）。
    pub fn push_downmixed_mono(&self, interleaved: &[f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let frames = interleaved.len() / ch;
        if frames == 0 {
            return 0;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = self.capacity.saturating_sub(used);
        let to_write = frames.min(free);
        if to_write == 0 {
            return 0;
        }

        // SAFETY: 仅写入 `[w .. w + to_write]` 对应的空闲槽位，最后通过 `Release` 一次性发布 `write_pos`。
        unsafe {
            let buf = &mut *self.storage.get();
            for i in 0..to_write {
                let base = i * ch;
                let mono =
                    crate::audio::resampler::downmix_frame_to_mono(&interleaved[base..base + ch]);
                buf[(w.wrapping_add(i)) & self.mask] = mono;
            }
        }
        self.write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// 消费者侧无锁读取样本填入 `dst` 前缀，返回实际读出样本数（声卡回调专用，
    /// 零锁零分配；不足部分由调用方补零/淡出）。
    pub fn pop_slice(&self, dst: &mut [f32]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(self.capacity);
        let to_read = avail.min(dst.len());
        if to_read == 0 {
            return 0;
        }
        let start = r & self.mask;
        let first = to_read.min(self.capacity - start);
        let second = to_read - first;
        // SAFETY: 区间已由生产者 Release 发布且不会被覆写（容量内未读区）。
        unsafe {
            let buf = &*self.storage.get();
            dst[..first].copy_from_slice(&buf[start..start + first]);
            if second > 0 {
                dst[first..to_read].copy_from_slice(&buf[..second]);
            }
        }
        self.read_pos
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// 消费者侧无锁读取最多 `max_samples` 个样本追加到 `out`，返回实际读出样本数。
    pub fn pop_into(&self, out: &mut Vec<f32>, max_samples: usize) -> usize {
        if max_samples == 0 {
            return 0;
        }
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let to_read = avail.min(max_samples);
        if to_read == 0 {
            return 0;
        }

        let start = r & self.mask;
        let first = to_read.min(self.capacity - start);
        let second = to_read - first;

        out.reserve(to_read);
        // SAFETY: `[start..start+first]` 与 `[0..second]` 已由生产者 `Release` 发布且不会被覆写。
        unsafe {
            let buf = &*self.storage.get();
            out.extend_from_slice(&buf[start..start + first]);
            if second > 0 {
                out.extend_from_slice(&buf[..second]);
            }
        }
        self.read_pos
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }
}
