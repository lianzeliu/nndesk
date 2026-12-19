//! Moonlight 发送定速 + NetEq-lite 接收模型（推倒重写版）：
//! 1. 发送端严格 20ms 节拍发包、超时补静音帧（见发送泵），生产节奏稳；
//! 2. 接收端小固定垫起播（目标 80ms），声卡侧 1:1 取样；
//! 3. 时钟差用高质量 sinc 变比率重采样吸收：比率由慢速学习时钟差
//!    后近乎恒定（分钟级更新、变化率极低），水位只做慢速校正。
//!    线性插值比率摆动调制高频、WSOLA 删/插周期在音乐多声部时
//!    拼接相位无法同时对齐（每约半秒一删即爆音），均已淘汰；
//! 4. 广域网抖动自适应：欠载即目标水位 +50ms（上限 250ms），
//!    连续 10 秒无欠载慢降 10ms 回 80ms，局域网低延迟、广域网稳；
//! 5. 欠载 5ms 淡出、恢复 5ms 淡入；丢包 PLC（FEC 已关，见编码器），
//!    大缺口直接跳过对齐；突发积压超硬上限丢弃回落目标并淡化。
//!
//! 预期延迟：局域网水位约 80ms，广域网升档至 150~250ms。
//! 诊断统计保留 buffered/trims/underruns，`drift_adjust_ppm` 为
//! sinc 变比率当前调整量（ppm，正=加速消费），`target_buffer_ms`
//! 为当前自适应目标。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use super::resampler::VariableRatioSincResampler;

use nndesk_application::AppError;

/// 起播预缓冲/初始目标水位（80 ms = 4 × 20ms 帧）：局域网小垫低延迟。
pub const DEFAULT_PREBUFFER_MS: usize = 80;
/// PCM 队列容量上限（600 ms）：只作内存上界，实际水位由硬上限丢弃约束。
pub const DEFAULT_MAX_BUFFER_MS: usize = 600;
/// 丢弃回落目标水位（80 ms，与初始目标一致；自适应升档后按当前目标回落）。
pub const DEFAULT_TRIM_TARGET_MS: usize = 80;
/// 欠载/恢复/丢弃拼接防爆音交叉淡化窗口（5 ms = 48kHz 下 240 samples/ch）。
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// 欠载恢复起播水位下限（48 ms）：实际取当前目标的 3/5 与此下限较大者。
pub const DEFAULT_RESUME_PREBUFFER_MS: usize = 48;
/// 乱序重排窗口最大包数（8 × 20ms = 160ms）。
const MAX_REORDER_WINDOW_PACKETS: usize = 8;
/// 断流时最多连续 PLC 帧数（2 × 20ms），随后淡出归零等恢复水位。
const MAX_CONSECUTIVE_EMPTY_PLC_FRAMES: usize = 2;
/// 单次缺口最多 FEC/PLC 隐藏包数（4 × 20ms = 80ms），更大缺口直接跳过。
const MAX_GAP_CONCEAL_PACKETS: i64 = 4;
/// 序号重置重锚定阈值。
const SEQ_RESET_THRESHOLD: i32 = 120;
/// 自适应目标水位上限（250 ms）：广域网抖动升档封顶，延迟有界。
const TARGET_MAX_MS: usize = 250;
/// 欠载一次目标升档步长（50 ms）：快速加深扛抖动。
const TARGET_RAISE_STEP_MS: usize = 50;
/// 稳定慢降步长（10 ms）：网络变好后逐步回收延迟。
const TARGET_DECAY_STEP_MS: usize = 10;
/// 稳定慢降评估间隔（连续消费 10 秒无欠载才降一档）。
const TARGET_DECAY_PERIOD_MS: usize = 10_000;
/// 时钟差学习死区（水位 EMA 偏离目标 15ms 内不学习）：包到达相位
/// 锯齿 ±10ms 不误触发，等速稳态比率保持恰为 1 逐样本直通。
const SKEW_LEARN_DEADBAND_MS: f64 = 12.0;
/// 时钟差学习时间常数（秒）：由水位斜率估计时钟差并慢速逼近，
/// 约半分钟收敛，之后比率恒定（积分学习会过冲振荡，已淘汰）。
const SKEW_LEARN_TAU_SEC: f64 = 15.0;
/// 水位比例校正增益（ppm/ms，死区外部分）：慢速把水位拉回目标。
const SKEW_PROP_GAIN: f64 = 1.5;
/// 比率变化率上限（ppm/s）：极低变化率防音高滑动感。
const SKEW_SLEW_PPM_PER_SEC: f64 = 60.0;
/// 学习时钟差钳制（±5000ppm）：覆盖真机实测 1800~3000ppm。
const SKEW_MAX_PPM: f64 = 5000.0;
/// 水位 EMA 时间常数（秒）：滤除包相位锯齿只看慢漂移。
const LEVEL_EMA_TAU_SEC: f64 = 5.0;
/// 硬上限丢弃触发余量：水位超当前目标 +200ms 立即丢弃回落，
/// 断流后整批 backlog 不把延迟拖到秒级。
const HARD_DROP_MARGIN_MS: usize = 200;

/// 供抖动缓冲驱动的解码策略接口（真 Opus FEC/PLC 及测试解码器）。
pub trait JitterPacketDecoder {
    /// 解码正常到达的一包载荷写入 `out`。
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError>;
    /// 用紧邻下一包带内 FEC 恢复丢失包；成功返回 `Ok(true)`。
    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError>;
    /// 原生 PLC 合成 `frame_samples_per_ch` 帧写入 `out`。
    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError>;
}

/// 重排窗口中待解码的数据包。
#[derive(Clone, Debug)]
struct QueuedPacket {
    frame_ms: u8,
    payload: Vec<u8>,
}

/// 抖动缓冲运行统计（诊断日志与测试断言）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JitterBufferStats {
    pub received_packets: u64,
    pub reordered_packets: u64,
    pub late_dropped_packets: u64,
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
    pub underrun_events: u64,
    pub overrun_trim_events: u64,
    pub overrun_trim_dropped_frames: u64,
    pub gap_skipped_packets: u64,
    /// sinc 变比率当前调整量（ppm，正=加速消费、负=减速）。
    pub drift_adjust_ppm: i32,
    /// 当前自适应目标水位（ms）：初始 80，欠载升档至多 250。
    pub target_buffer_ms: usize,
}

/// 小垫 + sinc 变比率抗抖动队列：慢速学习时钟差、比率近乎恒定、欠载淡化。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    /// 起播/目标水位（帧）。
    prebuffer_frames: usize,
    /// 欠载恢复起播水位（帧）。
    resume_prebuffer_frames: usize,
    /// 队列容量上界（帧）。
    max_buffer_frames: usize,
    fade_frames: usize,
    default_frame_samples_per_ch: usize,
    reorder_map: BTreeMap<i64, QueuedPacket>,
    pcm: VariableRatioSincResampler,
    anchor_raw_seq: Option<u32>,
    anchor_unwrapped: i64,
    expected_seq: Option<i64>,
    playing: bool,
    has_decoded_any: bool,
    consecutive_plc: usize,
    last_output_frame: Vec<f32>,
    underrun_fade_start: Vec<f32>,
    underrun_fade_pos: usize,
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    decode_scratch: Vec<f32>,
    /// 是否曾经起播：起播前积压对齐不可闻，不计丢弃事件。
    ever_played: bool,
    /// 当前自适应目标水位（ms），80..=250。
    target_ms: usize,
    /// 距上次欠载已消费帧数（稳定慢降计时）。
    consumed_since_underrun: usize,
    /// 已学习时钟差（ppm）：积分项，收敛后比率恒定。
    learned_skew_ppm: f64,
    /// 当前生效比率调整量（ppm）：向目标值限速逼近。
    current_skew_ppm: f64,
    /// 水位 EMA（ms）：时钟差学习只看慢漂移。
    level_ema_ms: Option<f64>,
    stats: JitterBufferStats,
}

impl AdaptiveJitterBuffer {
    /// 按采样率与声道创建默认小垫缓冲（80ms 目标 / 600ms 容量 / 5ms 淡化）。
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self::with_watermarks(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_MAX_BUFFER_MS,
            DEFAULT_TRIM_TARGET_MS,
        )
    }

    /// 按自定义水位毫秒数创建（单测可调参）：目标、容量、丢弃回落目标。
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
        let resume_prebuffer_frames =
            ((sr * DEFAULT_RESUME_PREBUFFER_MS) / 1000).clamp(fade_frames, prebuffer_frames);
        let max_buffer_frames =
            ((sr * max_buffer_ms) / 1000).max(prebuffer_frames + fade_frames * 2);
        let _ = trim_target_ms;
        Self {
            sample_rate: sr as u32,
            channels: ch,
            prebuffer_frames,
            resume_prebuffer_frames,
            max_buffer_frames,
            fade_frames,
            default_frame_samples_per_ch: (sr * 20) / 1000,
            reorder_map: BTreeMap::new(),
            pcm: VariableRatioSincResampler::new(ch),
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
            decode_scratch: Vec::new(),
            ever_played: false,
            target_ms: prebuffer_ms.clamp(1, TARGET_MAX_MS),
            consumed_since_underrun: 0,
            learned_skew_ppm: 0.0,
            current_skew_ppm: 0.0,
            level_ema_ms: None,
            stats: JitterBufferStats {
                target_buffer_ms: prebuffer_ms,
                ..JitterBufferStats::default()
            },
        }
    }

    /// 返回累计统计快照。
    pub const fn stats(&self) -> JitterBufferStats {
        self.stats
    }

    /// 返回 5ms 淡化窗口每声道帧数（48kHz 下 240）。
    pub const fn declick_fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 返回已解码 PCM 队列每声道帧数。
    pub fn buffered_pcm_frames(&self) -> usize {
        self.pcm.buffered_frames()
    }

    /// 推入一包网络音频帧：乱序重排、按序解码、积压超硬上限丢弃回落。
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
                if !self.playing && self.pcm.buffered_frames() == 0 {
                    self.expected_seq = Some(unwrapped);
                    self.stats.reordered_packets += 1;
                } else {
                    self.stats.late_dropped_packets += 1;
                    return Ok(());
                }
            } else if unwrapped > exp {
                if !self.playing && self.pcm.buffered_frames() == 0 && self.reorder_map.is_empty() {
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
        self.skip_huge_gap();
        while self.reorder_map.len() > MAX_REORDER_WINDOW_PACKETS {
            self.conceal_or_advance_one(decoder)?;
            self.drain_in_order_packets(decoder)?;
        }
        // 到包即按序解码入队列，起播门控只在 pop 侧判定，避免重排窗口
        // 先被撑爆触发假 PLC 丢首包。
        self.drain_in_order_packets(decoder)?;
        self.enforce_level_cap();
        Ok(())
    }

    /// 当前目标水位帧数（自适应目标毫秒换算）。
    fn target_frames(&self) -> usize {
        (self.sample_rate as usize * self.target_ms / 1000).max(self.fade_frames)
    }

    /// 当前起播水位：首次为当前目标，欠载恢复为目标 3/5（下限 48ms），
    /// 缩短静音空洞又不至于刚恢复就再欠载。
    fn effective_prebuffer_frames(&self) -> usize {
        if self.ever_played {
            (self.target_frames() * 3 / 5).max(self.resume_prebuffer_frames)
        } else {
            self.target_frames()
        }
    }

    /// 缺口超过可隐藏上限直接跳过对齐最早到达包。
    fn skip_huge_gap(&mut self) {
        let (Some(exp), Some((&smallest, _))) =
            (self.expected_seq, self.reorder_map.first_key_value())
        else {
            return;
        };
        if smallest - exp > MAX_GAP_CONCEAL_PACKETS {
            self.stats.gap_skipped_packets += (smallest - exp) as u64;
            self.expected_seq = Some(smallest);
            self.consecutive_plc = 0;
        }
    }

    /// 弹出交错样本填充 `dst`：起播门控、PLC、sinc 变比率取样
    /// （比率慢速学习时钟差后近乎恒定）、欠载/恢复淡化。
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
        let gate_frames = self.effective_prebuffer_frames();
        if self.playing {
            self.skip_huge_gap();
            self.drain_in_order_packets(decoder)?;
        } else if self.total_available_frames() >= gate_frames {
            self.skip_huge_gap();
            self.drain_in_order_packets(decoder)?;
            while self.buffered_pcm_frames() < gate_frames && !self.reorder_map.is_empty() {
                self.conceal_or_advance_one(decoder)?;
                self.drain_in_order_packets(decoder)?;
            }
            if self.buffered_pcm_frames() >= gate_frames {
                self.playing = true;
                self.ever_played = true;
                self.resume_fade_start
                    .copy_from_slice(&self.last_output_frame);
                self.resume_fade_pos = 0;
                self.consumed_since_underrun = 0;
            }
        }

        // sinc 变比率消费：先尽量补齐（重排/PLC），再整块拉取；
        // 可拉帧数不足部分走欠载淡出。比率由时钟差慢速学习决定。
        let mut read_frames = 0usize;
        let mut underran = false;
        if self.playing {
            while self.pcm.available_output_frames() < requested_frames {
                let before = self.buffered_pcm_frames();
                self.replenish_when_empty(decoder)?;
                if self.buffered_pcm_frames() == before {
                    break;
                }
            }
            read_frames = self.pcm.available_output_frames().min(requested_frames);
            if read_frames > 0 {
                self.pcm.pull(&mut dst[..read_frames * ch]);
                // 恢复淡入：前 fade_frames 与淡入前最后一帧交叉淡化。
                if self.resume_fade_pos < self.fade_frames {
                    let fade_now = (self.fade_frames - self.resume_fade_pos).min(read_frames);
                    for f in 0..fade_now {
                        let alpha = (self.resume_fade_pos + f + 1) as f32 / self.fade_frames as f32;
                        for c in 0..ch {
                            dst[f * ch + c] =
                                self.resume_fade_start[c] * (1.0 - alpha) + dst[f * ch + c] * alpha;
                        }
                    }
                    self.resume_fade_pos += fade_now;
                }
                for c in 0..ch {
                    self.last_output_frame[c] = dst[(read_frames - 1) * ch + c];
                }
            }
            if read_frames < requested_frames {
                self.playing = false;
                underran = true;
                self.stats.underrun_events += 1;
                self.underrun_fade_start
                    .copy_from_slice(&self.last_output_frame);
                self.underrun_fade_pos = 0;
                self.consumed_since_underrun = 0;
                // 广域网抖动自适应：欠载即升档加深目标水位。
                self.target_ms = (self.target_ms + TARGET_RAISE_STEP_MS).min(TARGET_MAX_MS);
                self.stats.target_buffer_ms = self.target_ms;
            }
        }
        for frame_idx in read_frames..requested_frames {
            let out_base = frame_idx * ch;
            if self.underrun_fade_pos < self.fade_frames {
                let gain = 1.0 - (self.underrun_fade_pos + 1) as f32 / self.fade_frames as f32;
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
        for rem in &mut dst[requested_frames * ch..] {
            *rem = 0.0;
        }
        self.update_skew_estimate(requested_frames);
        let read_idx = read_frames;
        // 稳定慢降：连续消费 10 秒无欠载，目标水位降一档回收延迟。
        if self.playing && !underran {
            self.consumed_since_underrun = self.consumed_since_underrun.saturating_add(read_idx);
            let decay_period = (self.sample_rate as usize * TARGET_DECAY_PERIOD_MS / 1000).max(1);
            if self.consumed_since_underrun >= decay_period {
                self.consumed_since_underrun = 0;
                let floor_ms = (self.prebuffer_frames * 1000 / self.sample_rate as usize).max(1);
                if self.target_ms > floor_ms {
                    self.target_ms = self
                        .target_ms
                        .saturating_sub(TARGET_DECAY_STEP_MS)
                        .max(floor_ms);
                    self.stats.target_buffer_ms = self.target_ms;
                }
            }
        }
        Ok(())
    }

    /// 时钟差慢速学习：水位 EMA 偏离目标超死区时积分学习时钟差，
    /// 生效比率以极低变化率逼近（学习值+慢速比例校正），收敛后
    /// 近乎恒定，sinc 连续取样无拼接、无调制。等速稳态死区内
    /// 比率保持恰为 1，逐样本直通。
    fn update_skew_estimate(&mut self, requested_frames: usize) {
        let dt = requested_frames as f64 / f64::from(self.sample_rate);
        if dt <= 0.0 {
            return;
        }
        let level_ms = self.buffered_pcm_frames() as f64 * 1000.0 / f64::from(self.sample_rate);
        // 水位斜率（ms/s）即生产/消费速率差：斜率×1000 + 当前调整量
        // = 时钟差估计。慢速逼近该估计，收敛后比率恒定无振荡。
        let slope_ms_per_sec = match self.level_ema_ms {
            Some(prev) => (level_ms - prev) / LEVEL_EMA_TAU_SEC,
            None => 0.0,
        };
        let ema = match self.level_ema_ms {
            Some(prev) => prev + (level_ms - prev) * (dt / (LEVEL_EMA_TAU_SEC + dt)),
            None => level_ms,
        };
        self.level_ema_ms = Some(ema);
        if !self.playing {
            return;
        }
        let error_ms = ema - self.target_ms as f64;
        let excess = error_ms.abs() - SKEW_LEARN_DEADBAND_MS;
        if excess > 0.0 || self.learned_skew_ppm.abs() > 10.0 {
            let estimate = (self.current_skew_ppm + slope_ms_per_sec * 1000.0)
                .clamp(-SKEW_MAX_PPM, SKEW_MAX_PPM);
            self.learned_skew_ppm += (estimate - self.learned_skew_ppm) * (dt / SKEW_LEARN_TAU_SEC);
        }
        let prop = if excess > 0.0 {
            (error_ms.signum() * excess * SKEW_PROP_GAIN).clamp(-250.0, 250.0)
        } else {
            0.0
        };
        let target_ppm = (self.learned_skew_ppm + prop).clamp(-SKEW_MAX_PPM, SKEW_MAX_PPM);
        let max_delta = SKEW_SLEW_PPM_PER_SEC * dt;
        self.current_skew_ppm += (target_ppm - self.current_skew_ppm).clamp(-max_delta, max_delta);
        self.pcm.set_step(1.0 + self.current_skew_ppm / 1_000_000.0);
        self.stats.drift_adjust_ppm = self.current_skew_ppm.round() as i32;
    }

    /// 积压硬上限：起播前静默对齐到目标（不计丢弃）；起播后水位超
    /// 当前目标 +200ms 立即丢弃回落目标并交叉淡化。
    fn enforce_level_cap(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        if !self.ever_played {
            // 连接瞬间 backlog 整批灌入（远超目标）只保留最新目标水位，
            // 旧帧在淡入前静默丢弃，不计丢弃事件、不做交叉淡化；
            // 正常起播 overshoot 一两包不触发，避免吃掉首包内容。
            let align_trigger = self.target_frames() + self.sample_rate as usize / 10;
            if pcm_frames <= align_trigger {
                return;
            }
            let excess = pcm_frames.saturating_sub(self.target_frames());
            if excess > 0 {
                self.pcm.drop_oldest(excess);
            }
            return;
        }
        let hard_trigger =
            self.target_frames() + self.sample_rate as usize * HARD_DROP_MARGIN_MS / 1000;
        if pcm_frames > hard_trigger || pcm_frames > self.max_buffer_frames {
            let remove = pcm_frames.saturating_sub(self.target_frames());
            self.drop_oldest_with_crossfade(remove);
        }
    }

    /// 丢弃队列最旧 `remove_frames` 帧（积压硬上限回落）：
    /// 推进 sinc 读位置，拼接点靠恢复淡化掩盖，实际移除量计入统计。
    fn drop_oldest_with_crossfade(&mut self, remove_frames: usize) {
        let remove = remove_frames.min(self.buffered_pcm_frames());
        if remove == 0 {
            return;
        }
        self.pcm.drop_oldest(remove);
        self.resume_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.resume_fade_pos = 0;
        self.stats.overrun_trim_events += 1;
        self.stats.overrun_trim_dropped_frames += remove as u64;
    }

    /// `u32` 序号展开为单调 `i64`，发送端大幅重置时重锚定。
    fn unwrap_sequence(&mut self, seq: u32) -> i64 {
        match self.anchor_raw_seq {
            None => {
                self.anchor_raw_seq = Some(seq);
                self.anchor_unwrapped = i64::from(seq);
                self.anchor_unwrapped
            }
            Some(prev_raw) => {
                let delta = seq.wrapping_sub(prev_raw) as i32;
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

    /// 已解码 PCM 与重排窗口合计可用帧数。
    fn total_available_frames(&self) -> usize {
        let queued: usize = self
            .reorder_map
            .values()
            .map(|p| (self.sample_rate as usize * usize::from(p.frame_ms)) / 1000)
            .sum();
        self.buffered_pcm_frames() + queued
    }

    /// 按序解码重排窗口中连续命中的包。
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
            self.pcm.push(&self.decode_scratch);
            self.expected_seq = Some(exp + 1);
            self.has_decoded_any = true;
            self.consecutive_plc = 0;
        }
        Ok(())
    }

    /// 播放中队列耗尽时用后续包 FEC/PLC 或短时 PLC 补齐。
    fn replenish_when_empty<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if !self.reorder_map.is_empty() {
            self.skip_huge_gap();
            let before = self.buffered_pcm_frames();
            self.drain_in_order_packets(decoder)?;
            if self.buffered_pcm_frames() == before {
                self.conceal_or_advance_one(decoder)?;
                self.drain_in_order_packets(decoder)?;
            }
            return Ok(());
        }
        if self.has_decoded_any && self.consecutive_plc < MAX_CONSECUTIVE_EMPTY_PLC_FRAMES {
            self.decode_scratch.clear();
            decoder.decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)?;
            self.pcm.push(&self.decode_scratch);
            self.consecutive_plc += 1;
            self.stats.plc_concealed_frames += 1;
            if let Some(exp) = self.expected_seq {
                self.expected_seq = Some(exp + 1);
            }
        }
        Ok(())
    }

    /// 对缺失的期望序号做一次 FEC 恢复或 PLC 并推进序号。
    fn conceal_or_advance_one<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        let Some(exp) = self.expected_seq else {
            return Ok(());
        };
        self.decode_scratch.clear();
        let recovered = if let Some(next_pkt) = self.reorder_map.get(&(exp + 1)) {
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
        if recovered && !self.decode_scratch.is_empty() {
            self.stats.fec_recovered_frames += 1;
        } else {
            self.decode_scratch.clear();
            decoder.decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)?;
            self.stats.plc_concealed_frames += 1;
        }
        self.pcm.push(&self.decode_scratch);
        self.expected_seq = Some(exp + 1);
        self.consecutive_plc += 1;
        Ok(())
    }
}
