//! CPAL 输入 PCM 帧的固定容量回收池与所有权边界。
//!
//! 所有样本缓冲在建流期分配；实时回调只借出、填写并归还，背压时丢弃整帧而不增长堆内存。
//!
//! @author kongweiguang

use std::{mem, sync::Arc};

use crossbeam_channel::{Receiver, Sender, bounded};

/// 有界原始 10ms PCM 采集块队列上限（30 帧 × 10ms = 300ms）：
/// 编码线程被视频负载短暂抢占时靠队列吸收抖动，而不是丢块硬拼接爆音；
/// 真丢块时块序号缺口透传给接收端做 PLC。
pub(super) const MAX_QUEUED_RAW_PCM_CHUNKS: usize = 200;

/// 固定的可回收 PCM 帧缓冲池。所有 Vec 在流建立期分配，RT 回调只借出/归还，绝不增长堆内存。
pub(super) struct CaptureFramePool {
    tx: Sender<Vec<f32>>,
    rx: Receiver<Vec<f32>>,
}

impl CaptureFramePool {
    /// 预分配固定数量的帧缓冲；池耗尽或下游背压时丢弃整帧，而不是在回调中再分配。
    pub(super) fn new(frame_samples: usize) -> Arc<Self> {
        let (tx, rx) = bounded(MAX_QUEUED_RAW_PCM_CHUNKS + 1);
        for _ in 0..(MAX_QUEUED_RAW_PCM_CHUNKS + 1) {
            let _ = tx.try_send(Vec::with_capacity(frame_samples));
        }
        Arc::new(Self { tx, rx })
    }

    /// 非阻塞借出一个预分配缓冲；池耗尽时返回 `None`，调用方只能丢帧而不能临时分配。
    pub(super) fn checkout(&self) -> Option<Vec<f32>> {
        self.rx.try_recv().ok()
    }
}

/// 回调线程向编码侧交付的定长 10ms 浮点 PCM 块。
///
/// `seq` 在分帧时分配：池耗尽/队列满丢弃的块同样消耗序号，缺口经
/// `CaptureSeqMapper` 等量透传到输出帧序号，接收端据此做 PLC 而非硬拼接。
/// `discontinuity` 表示本块之前时间轴发生断裂（WASAPI 不连续标志/超限缺口），
/// 编码侧据此触发淡入消除咔哒声。
pub(crate) struct RawPcmCaptureChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
    pub seq: u64,
    pub discontinuity: bool,
    pool: Option<Arc<CaptureFramePool>>,
}

impl RawPcmCaptureChunk {
    /// 为非池化来源（如原生 WASAPI）保留原有构造方式，序号与不连续标志由采集线程分帧时给出。
    #[cfg(target_os = "windows")]
    pub(crate) fn new(samples: Vec<f32>, timestamp_us: u64, seq: u64, discontinuity: bool) -> Self {
        Self {
            samples,
            timestamp_us,
            seq,
            discontinuity,
            pool: None,
        }
    }

    /// 从固定池借出帧缓冲，并在 chunk Drop 时无分配归还，供下一个 RT 回调复用。
    pub(super) fn with_pool(
        samples: Vec<f32>,
        timestamp_us: u64,
        seq: u64,
        discontinuity: bool,
        pool: Arc<CaptureFramePool>,
    ) -> Self {
        Self {
            samples,
            timestamp_us,
            seq,
            discontinuity,
            pool: Some(pool),
        }
    }
}

impl Drop for RawPcmCaptureChunk {
    /// 将样本缓冲归还固定池；非池化 WASAPI chunk 保持原有 Vec 所有权语义。
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let mut samples = mem::take(&mut self.samples);
            samples.clear();
            // 池通道在创建期有界预分配；归还失败时也只走普通 Drop，不做任何分配。
            let _ = pool.tx.try_send(samples);
        }
    }
}
