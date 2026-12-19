//! 自适应音频抗抖动缓冲（`AdaptiveJitterBuffer`）与 5ms 线性交叉淡入淡出防爆音引擎（Declick）：
//! 1. 基于 `seq` 展开序号的轻量有序重排窗口，吸收 QUIC Datagram 乱序到达与重复包；
//! 2. 丢包时优先调用下一包带内 FEC（In-band FEC）恢复，无紧邻后续包时调用原生 PLC 插值补偿；
//! 3. `60ms` 起播预缓冲水位与 `200ms` 动态平滑水位裁剪（Overrun Trim）；
//! 4. 任何缓冲欠载（Underrun）、恢复起播或水位裁剪边界强制执行 **5ms（48kHz 下 240 samples/ch）**
//!    线性交叉淡入淡出（Crossfade / Declick），确保任意极端网络抖动下输出波形连续无突变阶跃。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};

use nndesk_application::AppError;

/// 默认起播预缓冲水位（60 ms = 6 × 10ms Opus 帧）：吸收声卡时钟漂移与视频突发占用，避免欠载卡顿。
pub const DEFAULT_PREBUFFER_MS: usize = 60;
/// 默认最高允许缓冲水位（200 ms），超出即触发带 5ms 交叉淡化的平滑收缩。
pub const DEFAULT_MAX_BUFFER_MS: usize = 200;
/// 触发 200ms 收缩后回落的安全目标水位（90 ms），留出迟滞区间避免边界反复裁剪。
pub const DEFAULT_TRIM_TARGET_MS: usize = 90;
/// 强制防爆音线性交叉淡入淡出窗口时长（5 ms = 48kHz 下严格 240 samples/ch）。
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// 乱序重排窗口最大包数上限。
const MAX_REORDER_WINDOW_PACKETS: usize = 16;
/// 突发空窗期最多连续生成的 PLC 帧数（2 × 10ms = 20ms），随后平滑淡出归零等待新预缓冲。
const MAX_CONSECUTIVE_EMPTY_PLC_FRAMES: usize = 2;
/// 序号跳变重锚定阈值：若发送端重绑重置序号导致偏移超过该窗口，立即重锚定而非死锁丢包。
const SEQ_RESET_THRESHOLD: i32 = 120;

/// 供 `AdaptiveJitterBuffer` 驱动的音频帧解码策略接口（支持真 Opus FEC/PLC 及测试解码器）。
pub trait JitterPacketDecoder {
    /// 解码正常到达的一包载荷，将交错 `f32` 样本（采样率与声道由解码器固定）写入 `out`。
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError>;

    /// 尝试使用紧邻下一包（`seq + 1`）携带的带内 FEC 信息恢复当前丢失包；
    /// 成功恢复时写入 `out` 并返回 `Ok(true)`，不支持或无 FEC 数据返回 `Ok(false)`。
    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError>;

    /// 调用解码器原生丢包隐藏（PLC）合成 `frame_samples_per_ch` 帧平滑过渡波形写入 `out`。
    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError>;
}

/// 抖动缓冲内部等待重排的未解码数据包。
#[derive(Clone, Debug)]
struct QueuedPacket {
    frame_ms: u8,
    payload: Vec<u8>,
}

/// 抖动缓冲运行统计指标（供诊断日志与确定性单元测试断言）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JitterBufferStats {
    pub received_packets: u64,
    pub reordered_packets: u64,
    pub late_dropped_packets: u64,
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
    pub underrun_events: u64,
    pub overrun_trim_events: u64,
}

/// 自适应抗抖动缓冲与 5ms 交叉淡入淡出防爆音器。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    prebuffer_frames: usize,
    max_buffer_frames: usize,
    trim_target_frames: usize,
    fade_frames: usize,
    default_frame_samples_per_ch: usize,
    reorder_map: BTreeMap<i64, QueuedPacket>,
    pcm_queue: VecDeque<f32>,
    anchor_raw_seq: Option<u32>,
    anchor_unwrapped: i64,
    expected_seq: Option<i64>,
    playing: bool,
    has_decoded_any: bool,
    consecutive_plc: usize,
    /// 每个声道最近一次输出的线性样本值（未乘外部音量），用于欠载/恢复 5ms 平滑斜坡。
    last_output_frame: Vec<f32>,
    /// 欠载衰减起点与当前剩余衰减帧数（`0` 表示已衰减至 `0.0`）。
    underrun_fade_start: Vec<f32>,
    underrun_fade_pos: usize,
    /// 起播/恢复交叉淡入起点与已执行帧数（`< fade_frames` 时处于 5ms 交叉淡入期）。
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    decode_scratch: Vec<f32>,
    stats: JitterBufferStats,
}

impl AdaptiveJitterBuffer {
    /// 按目标采样率（如 `48_000`）与声道数（`1` 或 `2`）创建默认抖动缓冲（60ms 预缓冲 / 200ms 收缩 / 5ms Declick）。
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self::with_watermarks(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_MAX_BUFFER_MS,
            DEFAULT_TRIM_TARGET_MS,
        )
    }

    /// 按自定义水位毫秒数创建自适应抗抖动缓冲（单测与特殊链路可调参）。
    pub fn with_watermarks(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        max_buffer_ms: usize,
        trim_target_ms: usize,
    ) -> Self {
        let sr = sample_rate.max(8_000) as usize;
        let ch = channels.max(1);
        let fade_frames = ((sr * DECLICK_CROSSFADE_MS) / 1000).max(1);
        let prebuffer_frames = ((sr * prebuffer_ms) / 1000).max(fade_frames);
        let max_buffer_frames =
            ((sr * max_buffer_ms) / 1000).max(prebuffer_frames + fade_frames * 2);
        let trim_target_frames = ((sr * trim_target_ms) / 1000).clamp(
            prebuffer_frames,
            max_buffer_frames.saturating_sub(fade_frames),
        );
        let default_frame_samples_per_ch = (sr * 10) / 1000;

        Self {
            sample_rate: sr as u32,
            channels: ch,
            prebuffer_frames,
            max_buffer_frames,
            trim_target_frames,
            fade_frames,
            default_frame_samples_per_ch,
            reorder_map: BTreeMap::new(),
            pcm_queue: VecDeque::with_capacity(max_buffer_frames * ch * 2),
            anchor_raw_seq: None,
            anchor_unwrapped: 0,
            expected_seq: None,
            playing: false,
            has_decoded_any: false,
            consecutive_plc: 0,
            last_output_frame: vec![0.0; ch],
            underrun_fade_start: vec![0.0; ch],
            underrun_fade_pos: fade_frames,
            resume_fade_start: vec![0.0; ch],
            resume_fade_pos: fade_frames,
            decode_scratch: Vec::with_capacity(default_frame_samples_per_ch * ch * 2),
            stats: JitterBufferStats::default(),
        }
    }

    /// 返回当前累计统计快照。
    pub const fn stats(&self) -> JitterBufferStats {
        self.stats
    }

    /// 返回 5ms Declick 窗口对应的每声道帧数（48kHz 下为 `240`）。
    pub const fn declick_fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 返回当前已解码 PCM 队列中缓存的每声道帧数。
    pub fn buffered_pcm_frames(&self) -> usize {
        self.pcm_queue.len() / self.channels
    }

    /// 推入一包到达的网络音频帧：执行 `seq` 乱序重排、按序即时解码与 60ms 超限交叉淡化裁剪。
    pub fn push_packet<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if payload.is_empty() {
            return Ok(());
        }
        self.stats.received_packets += 1;
        let unwrapped = self.unwrap_sequence(seq);

        if let Some(exp) = self.expected_seq {
            if unwrapped < exp {
                // 若当前处于未起播预缓冲期且尚未解码消费任何帧，允许更早序号的乱序首包回填并修正起播锚点。
                if !self.playing && self.pcm_queue.is_empty() {
                    self.expected_seq = Some(unwrapped);
                    self.stats.reordered_packets += 1;
                } else {
                    self.stats.late_dropped_packets += 1;
                    return Ok(());
                }
            } else if unwrapped > exp {
                // 若此前已因断流欠载彻底排空回到 Buffering 空窗态，新到达的首包直接作为新起播锚点，免除对已流逝静音期的无效等待。
                if !self.playing && self.pcm_queue.is_empty() && self.reorder_map.is_empty() {
                    self.expected_seq = Some(unwrapped);
                } else {
                    self.stats.reordered_packets += 1;
                }
            }
        } else {
            self.expected_seq = Some(unwrapped);
        }

        self.reorder_map
            .entry(unwrapped)
            .or_insert_with(|| QueuedPacket {
                frame_ms: frame_ms.max(5),
                payload: payload.to_vec(),
            });

        if frame_ms > 0 {
            self.default_frame_samples_per_ch =
                ((self.sample_rate as usize) * usize::from(frame_ms) / 1000).max(1);
        }

        // 若乱序窗口积压超出容量上限，强制推进填补缺失序号并消费最早包。
        while self.reorder_map.len() > MAX_REORDER_WINDOW_PACKETS {
            self.conceal_or_advance_one(decoder)?;
            self.drain_in_order_packets(decoder)?;
        }

        // 仅当已处于播放态或已攒满 20ms 起播预缓冲水位时才解码出窗，为预缓冲期首包乱序留足重排窗口。
        if self.playing || self.total_available_frames() >= self.prebuffer_frames {
            self.drain_in_order_packets(decoder)?;
            self.trim_overrun_with_crossfade();
        }
        Ok(())
    }

    /// 弹出交错 `f32` 播放样本填充 `dst`：
    /// 自动执行 20ms 预缓冲门控、丢包 FEC/PLC 实时补偿，以及欠载/起播 5ms 线性交叉淡入淡出。
    pub fn pop_samples<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if dst.is_empty() {
            return Ok(());
        }
        let ch = self.channels;
        let requested_frames = dst.len() / ch;
        if self.playing {
            self.drain_in_order_packets(decoder)?;
        } else if self.total_available_frames() >= self.prebuffer_frames {
            // 起播预缓冲门控达标：先按最小连续序号排干有序包，不足时再推进填补乱序缺口。
            self.drain_in_order_packets(decoder)?;
            while self.buffered_pcm_frames() < self.prebuffer_frames && !self.reorder_map.is_empty()
            {
                self.conceal_or_advance_one(decoder)?;
                self.drain_in_order_packets(decoder)?;
            }
            if self.buffered_pcm_frames() >= self.prebuffer_frames {
                self.playing = true;
                self.resume_fade_start
                    .copy_from_slice(&self.last_output_frame);
                self.resume_fade_pos = 0;
            }
        }

        for frame_idx in 0..requested_frames {
            if self.playing && self.buffered_pcm_frames() == 0 {
                self.replenish_when_empty(decoder)?;
            }

            let out_base = frame_idx * ch;
            if self.playing && self.pcm_queue.len() >= ch {
                let fade_in_alpha = if self.resume_fade_pos < self.fade_frames {
                    let a = (self.resume_fade_pos + 1) as f32 / (self.fade_frames as f32);
                    self.resume_fade_pos += 1;
                    Some(a)
                } else {
                    None
                };

                for c in 0..ch {
                    let raw = self.pcm_queue.pop_front().unwrap_or(0.0);
                    let smoothed = match fade_in_alpha {
                        Some(alpha) => self.resume_fade_start[c] * (1.0 - alpha) + raw * alpha,
                        None => raw,
                    };
                    dst[out_base + c] = smoothed;
                    self.last_output_frame[c] = smoothed;
                }
            } else {
                // 处于预缓冲等待或刚进入欠载：执行严格 5ms（240 帧）线性衰减至 0.0，严禁硬阶跃归零。
                if self.playing {
                    self.playing = false;
                    self.stats.underrun_events += 1;
                    self.underrun_fade_start
                        .copy_from_slice(&self.last_output_frame);
                    self.underrun_fade_pos = 0;
                }
                if self.underrun_fade_pos < self.fade_frames {
                    let gain =
                        1.0 - ((self.underrun_fade_pos + 1) as f32 / (self.fade_frames as f32));
                    self.underrun_fade_pos += 1;
                    for c in 0..ch {
                        let v = self.underrun_fade_start[c] * gain;
                        dst[out_base + c] = v;
                        self.last_output_frame[c] = v;
                    }
                } else {
                    for c in 0..ch {
                        dst[out_base + c] = 0.0;
                        self.last_output_frame[c] = 0.0;
                    }
                }
            }
        }

        // 处理非整声道倍数的尾部残余槽位（正常声卡缓冲恒为声道整数倍）。
        for rem in &mut dst[requested_frames * ch..] {
            *rem = 0.0;
        }
        Ok(())
    }

    /// 将网络 `u32` 包序号展开为单调 `i64` 序号，并在发送端序号大幅重置时平滑重锚定。
    fn unwrap_sequence(&mut self, seq: u32) -> i64 {
        match self.anchor_raw_seq {
            None => {
                self.anchor_raw_seq = Some(seq);
                self.anchor_unwrapped = i64::from(seq);
                self.anchor_unwrapped
            }
            Some(prev_raw) => {
                let delta = (seq.wrapping_sub(prev_raw)) as i32;
                if !(-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
                    let reset_seq = self.anchor_unwrapped + 1;
                    self.anchor_raw_seq = Some(seq);
                    self.anchor_unwrapped = reset_seq;
                    self.reorder_map.clear();
                    self.expected_seq = Some(reset_seq);
                    return reset_seq;
                }
                let unwrapped = self.anchor_unwrapped + i64::from(delta);
                if delta > 0 {
                    self.anchor_raw_seq = Some(seq);
                    self.anchor_unwrapped = unwrapped;
                }
                unwrapped
            }
        }
    }

    /// 估算已解码 PCM 帧与重排窗口待解码包合计可用的每声道总帧数。
    fn total_available_frames(&self) -> usize {
        let queued_pkt_frames: usize = self
            .reorder_map
            .values()
            .map(|p| (self.sample_rate as usize * usize::from(p.frame_ms)) / 1000)
            .sum();
        self.buffered_pcm_frames() + queued_pkt_frames
    }

    /// 将重排窗口中所有连续命中的 `expected_seq` 数据包依次解码推入 `pcm_queue`。
    fn drain_in_order_packets<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        while let Some(exp) = self.expected_seq {
            let Some(pkt) = self.reorder_map.remove(&exp) else {
                break;
            };
            self.decode_scratch.clear();
            decoder.decode_packet(&pkt.payload, &mut self.decode_scratch)?;
            self.pcm_queue.extend(self.decode_scratch.iter().copied());
            self.expected_seq = Some(exp + 1);
            self.has_decoded_any = true;
            self.consecutive_plc = 0;
        }
        Ok(())
    }

    /// 当 `pcm_queue` 耗尽但仍处于 `Playing` 态时，利用后续乱序包触发 FEC/PLC 或短时微抖动 PLC。
    fn replenish_when_empty<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if !self.reorder_map.is_empty() {
            self.conceal_or_advance_one(decoder)?;
            self.drain_in_order_packets(decoder)?;
            return Ok(());
        }

        if self.has_decoded_any && self.consecutive_plc < MAX_CONSECUTIVE_EMPTY_PLC_FRAMES {
            self.decode_scratch.clear();
            decoder.decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)?;
            self.pcm_queue.extend(self.decode_scratch.iter().copied());
            self.consecutive_plc += 1;
            self.stats.plc_concealed_frames += 1;
            if let Some(exp) = self.expected_seq {
                self.expected_seq = Some(exp + 1);
            }
        }
        Ok(())
    }

    /// 针对当前缺失的 `expected_seq` 执行一次带内 FEC 恢复或原生 PLC 补偿并推进期望序号。
    fn conceal_or_advance_one<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        let Some(exp) = self.expected_seq else {
            return Ok(());
        };
        self.decode_scratch.clear();
        let recovered_via_fec = if let Some(next_pkt) = self.reorder_map.get(&(exp + 1)) {
            let samples_per_ch =
                ((self.sample_rate as usize) * usize::from(next_pkt.frame_ms) / 1000).max(1);
            decoder.decode_inband_fec(
                &next_pkt.payload,
                samples_per_ch,
                &mut self.decode_scratch,
            )?
        } else {
            false
        };

        if recovered_via_fec && !self.decode_scratch.is_empty() {
            self.stats.fec_recovered_frames += 1;
        } else {
            self.decode_scratch.clear();
            decoder.decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)?;
            self.stats.plc_concealed_frames += 1;
        }

        self.pcm_queue.extend(self.decode_scratch.iter().copied());
        self.expected_seq = Some(exp + 1);
        self.consecutive_plc += 1;
        Ok(())
    }

    /// 当已缓冲样本超过 60ms 水位时，保留队首 `5ms` 与跳过裁剪区后的 `5ms` 做线性交叉融合，无爆音回落至目标水位。
    fn trim_overrun_with_crossfade(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        if pcm_frames <= self.max_buffer_frames {
            return;
        }
        let fade = self.fade_frames;
        if pcm_frames <= fade * 2 {
            return;
        }
        let desired_drop = pcm_frames.saturating_sub(self.trim_target_frames);
        let trim_frames = desired_drop.min(pcm_frames - fade * 2);
        if trim_frames == 0 {
            return;
        }

        let ch = self.channels;
        let b_offset_samples = (fade + trim_frames) * ch;
        let denom = (fade + 1) as f32;

        // 将队首段 `A[0..fade]` 与跳跃后的段 `B[fade + trim_frames .. 2*fade + trim_frames]` 线性交叉混合写入临时缓冲。
        let mut blended = Vec::with_capacity(fade * ch);
        for f in 0..fade {
            let alpha = ((f + 1) as f32) / denom;
            let a_base = f * ch;
            let b_base = b_offset_samples + f * ch;
            for c in 0..ch {
                let sample_a = self.pcm_queue[a_base + c];
                let sample_b = self.pcm_queue[b_base + c];
                blended.push(sample_a * (1.0 - alpha) + sample_b * alpha);
            }
        }

        // 移除已参与混合的 `A + 裁剪区 + B`（共 `2*fade + trim_frames` 帧），再将融合后的 `fade` 帧压回队首，净裁掉 `fade + trim_frames` 帧？
        // 注意：移除 `fade + trim_frames` 帧并用 `blended` 原地覆盖新的队首 `fade` 帧，即可精确净裁掉 `trim_frames` 帧！
        self.pcm_queue.drain(..(fade + trim_frames) * ch);
        for (idx, val) in blended.into_iter().enumerate() {
            self.pcm_queue[idx] = val;
        }
        self.stats.overrun_trim_events += 1;
    }
}
