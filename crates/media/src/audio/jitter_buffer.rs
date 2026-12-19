//! Moonlight 发送定速 + NetEq-lite 接收模型（推倒重写版）：
//! 1. 发送端严格 20ms 节拍发包、超时补静音帧（见发送泵），生产节奏稳；
//! 2. 接收端小固定垫起播（目标 80ms），声卡侧 1:1 取样；
//! 3. 时钟差不用变速重采样（线性插值比率摆动会调制高频产生杂音），
//!    改 WSOLA：水位偏离目标时删/插一个音高周期并交叉淡化，
//!    改时长不改音高，拼接点相位对齐无爆音步进；
//! 4. 广域网抖动自适应：欠载即目标水位 +50ms（上限 250ms），
//!    连续 10 秒无欠载慢降 10ms 回 80ms，局域网低延迟、广域网稳；
//! 5. 欠载 5ms 淡出、恢复 5ms 淡入；丢包 PLC（FEC 已关，见编码器），
//!    大缺口直接跳过对齐；突发积压超硬上限丢弃回落目标并淡化。
//!
//! 预期延迟：局域网水位约 80ms，广域网升档至 150~250ms。
//! 诊断统计保留 buffered/trims/underruns，`drift_adjust_ppm` 为
//! WSOLA 净删/插速率估算（正=删周期加速消费），`target_buffer_ms`
//! 为当前自适应目标。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};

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
/// WSOLA 触发水位偏差（15 ms）：偏差内不调整，防包相位锯齿误触发。
const WSOLA_TRIGGER_MARGIN_MS: usize = 15;
/// WSOLA 两次调整最小间隔（已消费 50 ms）：单周期约 2.5~15ms，
/// 最大调整速率远超 ±1800ppm 时钟差，又不连续拼接。
const WSOLA_COOLDOWN_MS: usize = 50;
/// WSOLA 音高周期搜索范围（2.5~15 ms，覆盖约 67~400Hz 基频）。
const WSOLA_MIN_PERIOD_MS_X10: usize = 25;
const WSOLA_MAX_PERIOD_MS: usize = 15;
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
    /// WSOLA 净删/插速率估算（ppm，正=删周期、负=插周期）。
    pub drift_adjust_ppm: i32,
    /// 当前自适应目标水位（ms）：初始 80，欠载升档至多 250。
    pub target_buffer_ms: usize,
}

/// 小垫 + WSOLA 抗抖动队列：1:1 取样、删/插音高周期调时长、欠载淡化。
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
    pcm_queue: VecDeque<f32>,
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
    trim_scratch: Vec<f32>,
    /// 是否曾经起播：起播前积压对齐不可闻，不计丢弃事件。
    ever_played: bool,
    /// 当前自适应目标水位（ms），80..=250。
    target_ms: usize,
    /// 距上次 WSOLA 调整已消费帧数（冷却计时）。
    consumed_since_wsola: usize,
    /// 距上次欠载已消费帧数（稳定慢降计时）。
    consumed_since_underrun: usize,
    /// WSOLA 净删帧数（删为正、插为负），供 drift ppm 估算。
    wsola_net_deleted_frames: i64,
    /// 累计已消费帧数，供 drift ppm 估算分母。
    total_consumed_frames: u64,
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
            pcm_queue: VecDeque::with_capacity(max_buffer_frames * ch),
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
            trim_scratch: Vec::new(),
            ever_played: false,
            target_ms: prebuffer_ms.clamp(1, TARGET_MAX_MS),
            consumed_since_wsola: usize::MAX / 2,
            consumed_since_underrun: 0,
            wsola_net_deleted_frames: 0,
            total_consumed_frames: 0,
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
        self.pcm_queue.len() / self.channels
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
                if !self.playing && self.pcm_queue.is_empty() {
                    self.expected_seq = Some(unwrapped);
                    self.stats.reordered_packets += 1;
                } else {
                    self.stats.late_dropped_packets += 1;
                    return Ok(());
                }
            } else if unwrapped > exp {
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

    /// 弹出交错样本填充 `dst`：起播门控、PLC、WSOLA 删/插周期、
    /// 1:1 原样取样、欠载/恢复淡化。无变速重采样，输出波形与
    /// 解码 PCM 一致（WSOLA 周期与淡化窗口除外）。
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

        if self.playing {
            self.wsola_adjust_level();
        }

        let mut read_idx = 0usize;
        let mut underran = false;
        for frame_idx in 0..requested_frames {
            if self.playing && read_idx >= self.buffered_pcm_frames() {
                self.replenish_when_empty(decoder)?;
            }
            let out_base = frame_idx * ch;
            if self.playing && read_idx < self.buffered_pcm_frames() {
                let fade_alpha = if self.resume_fade_pos < self.fade_frames {
                    let a = (self.resume_fade_pos + 1) as f32 / self.fade_frames as f32;
                    self.resume_fade_pos += 1;
                    Some(a)
                } else {
                    None
                };
                for c in 0..ch {
                    let raw = self.pcm_queue[read_idx * ch + c];
                    let smoothed = match fade_alpha {
                        Some(alpha) => self.resume_fade_start[c] * (1.0 - alpha) + raw * alpha,
                        None => raw,
                    };
                    dst[out_base + c] = smoothed;
                    self.last_output_frame[c] = smoothed;
                }
                read_idx += 1;
            } else {
                if self.playing {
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
        }
        if read_idx > 0 {
            self.pcm_queue.drain(..read_idx * ch);
        }
        for rem in &mut dst[requested_frames * ch..] {
            *rem = 0.0;
        }

        self.consumed_since_wsola = self.consumed_since_wsola.saturating_add(read_idx);
        self.total_consumed_frames += read_idx as u64;
        if self.total_consumed_frames > 0 {
            self.stats.drift_adjust_ppm = (self.wsola_net_deleted_frames * 1_000_000
                / self.total_consumed_frames as i64)
                as i32;
        }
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

    /// WSOLA 水位调整：水位偏离目标超 15ms 且冷却已过时，
    /// 删（偏高）或插（偏低）一个音高周期调时长，不改音高。
    /// 操作点选在队列约 20ms 处（避开即将播放的样本），
    /// 拼接点 5ms 交叉淡化，相位对齐无爆音步进。
    fn wsola_adjust_level(&mut self) {
        let sr = self.sample_rate as usize;
        let cooldown = sr * WSOLA_COOLDOWN_MS / 1000;
        if self.consumed_since_wsola < cooldown {
            return;
        }
        let level = self.buffered_pcm_frames();
        let target = self.target_frames();
        let margin = sr * WSOLA_TRIGGER_MARGIN_MS / 1000;
        let delete = if level > target + margin {
            true
        } else if level + margin < target && level > sr * 40 / 1000 {
            false
        } else {
            return;
        };
        let period = self.detect_pitch_period_frames();
        if period == 0 {
            return;
        }
        // 操作点：队列前约 20ms 之后，且保证其后有足够样本做淡化。
        let pos = (sr * 20 / 1000).min(level.saturating_sub(period + self.fade_frames + 1));
        if level <= pos + period + self.fade_frames {
            return;
        }
        let ch = self.channels;
        let fade = self.fade_frames;
        let mut pcm: Vec<f32> = self.pcm_queue.iter().copied().collect();
        if delete {
            // 删一个周期：pos 处与 pos+period 处交叉淡化后拼接。
            for f in 0..fade {
                let alpha = (f + 1) as f32 / (fade + 1) as f32;
                for c in 0..ch {
                    let a = pcm[(pos + f) * ch + c];
                    let b = pcm[(pos + period + f) * ch + c];
                    pcm[(pos + period + f) * ch + c] = a * (1.0 - alpha) + b * alpha;
                }
            }
            pcm.drain(pos * ch..(pos + period) * ch);
            self.wsola_net_deleted_frames += period as i64;
        } else {
            // 插一个周期：复制 pos 前一周期插入，首尾交叉淡化。
            let segment: Vec<f32> = pcm[(pos - period.min(pos)) * ch..pos * ch].to_vec();
            let seg_frames = segment.len() / ch;
            if seg_frames == 0 {
                return;
            }
            let tail: Vec<f32> = pcm[pos * ch..].to_vec();
            pcm.truncate(pos * ch);
            // 插入段前 fade 与原 pos 前文淡化衔接由周期相位保证，
            // 插入段尾与后续音频交叉淡化。
            let mut inserted = segment;
            for f in 0..fade.min(seg_frames) {
                let alpha = (f + 1) as f32 / (fade + 1) as f32;
                let idx = seg_frames - fade.min(seg_frames) + f;
                for c in 0..ch {
                    let a = inserted[idx * ch + c];
                    let b = tail[f * ch + c];
                    inserted[idx * ch + c] = a * (1.0 - alpha) + b * alpha;
                }
            }
            pcm.extend(inserted);
            pcm.extend(tail);
            self.wsola_net_deleted_frames -= seg_frames as i64;
        }
        self.pcm_queue = pcm.into_iter().collect();
        self.consumed_since_wsola = 0;
    }

    /// 自相关估计音高周期（帧）：队列约 20ms 处取 20ms 窗口，
    /// 滞后 2.5~15ms 归一化相关最高者；无明显周期（静音/噪声）
    /// 返回固定 5ms，删/插靠交叉淡化兜底。
    fn detect_pitch_period_frames(&self) -> usize {
        let sr = self.sample_rate as usize;
        let ch = self.channels;
        let level = self.buffered_pcm_frames();
        let start = (sr * 20 / 1000).min(level / 3);
        let window = sr * 20 / 1000;
        let min_lag = (sr * WSOLA_MIN_PERIOD_MS_X10 / 10_000).max(1);
        let max_lag = sr * WSOLA_MAX_PERIOD_MS / 1000;
        if level < start + window + max_lag {
            return sr * 5 / 1000;
        }
        // 先混单声道缓存，避免自相关内层重复索引交错队列。
        let mono: Vec<f32> = (0..window + max_lag)
            .map(|i| {
                (0..ch)
                    .map(|c| self.pcm_queue[(start + i) * ch + c])
                    .sum::<f32>()
                    / ch as f32
            })
            .collect();
        let energy: f32 = mono[..window].iter().map(|v| v * v).sum();
        if energy < 1e-6 {
            return sr * 5 / 1000;
        }
        let mut best_lag = sr * 5 / 1000;
        let mut best_corr = 0.0_f32;
        for lag in min_lag..=max_lag {
            let mut corr = 0.0_f32;
            let mut energy2 = 0.0_f32;
            for i in 0..window {
                let a = mono[i];
                let b = mono[i + lag];
                corr += a * b;
                energy2 += b * b;
            }
            let norm = corr / (energy.sqrt() * energy2.sqrt()).max(1e-9);
            if norm > best_corr {
                best_corr = norm;
                best_lag = lag;
            }
        }
        if best_corr < 0.6 {
            sr * 5 / 1000
        } else {
            best_lag
        }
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
                self.pcm_queue.drain(..excess * self.channels);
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

    /// 丢弃队列最旧 `remove_frames` 帧：前 5ms 与丢弃后音频交叉淡化，
    /// 拼接点无阶跃；实际移除帧数计入丢弃统计。
    fn drop_oldest_with_crossfade(&mut self, remove_frames: usize) {
        let ch = self.channels;
        let fade = self.fade_frames;
        let pcm_frames = self.buffered_pcm_frames();
        // 淡化需要丢弃段之后保留 fade 帧作混合目标，移除量据此封顶。
        let remove = remove_frames.min(pcm_frames.saturating_sub(fade));
        if remove == 0 || pcm_frames <= fade {
            return;
        }
        self.trim_scratch.clear();
        let denom = (fade + 1) as f32;
        for f in 0..fade {
            let alpha = (f + 1) as f32 / denom;
            for c in 0..ch {
                let a = self.pcm_queue[f * ch + c];
                let b = self.pcm_queue[(remove + f) * ch + c];
                self.trim_scratch.push(a * (1.0 - alpha) + b * alpha);
            }
        }
        self.pcm_queue.drain(..remove * ch);
        for idx in 0..self.trim_scratch.len() {
            self.pcm_queue[idx] = self.trim_scratch[idx];
        }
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
            self.pcm_queue.extend(self.decode_scratch.iter().copied());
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
            self.pcm_queue.extend(self.decode_scratch.iter().copied());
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
        self.pcm_queue.extend(self.decode_scratch.iter().copied());
        self.expected_seq = Some(exp + 1);
        self.consecutive_plc += 1;
        Ok(())
    }
}
