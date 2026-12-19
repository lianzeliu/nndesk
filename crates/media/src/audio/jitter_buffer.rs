//! 简单稳健的固定目标水位抗抖动缓冲（重写版，对齐 RustDesk 式管线）：
//! 1. 20ms 帧、固定目标缓冲 100ms 起播，欠载恢复 60ms，最高 240ms；
//! 2. `seq` 有序重排窗口吸收乱序/重复，丢包优先带内 FEC、无则原生 PLC，
//!    大缺口直接跳过对齐，不生成 PLC 爆发；
//! 3. 水位漂移补偿 PI 控制：水位误差 6 秒低通 + 积分学习时钟差 +
//!    慢斜坡，平衡点附近步长近乎恒定（真机实测瞬时水位含 ±20ms
//!    包相位锯齿，旧高增益快斜坡让步长在 0~1500ppm 间反复推拉调制爆音）；
//!    突发积压靠
//!    过载渐进小步裁剪（单次 ≤20ms + 10ms 交叉淡化），
//!    不再有 EMA/斜坡/扩展变速等复杂状态机——旧版多层修补互相耦合，
//!    周期性爆音始终无法根除，故整体换成可预测的简单模型；
//! 4. 欠载/恢复边界 5ms 线性淡入淡出，任意拼接点无阶跃；
//! 5. 目标水位自适应（对齐 RustDesk 大缓冲抗抖动策略但有界）：欠载说明
//!    当前深度扛不住网络抖动，目标 +50ms 升档（上限 400ms）；连续稳定
//!    消费 10 秒无欠载则 -10ms 慢降回 100ms，局域网低延迟、广域网
//!    自动加深，不靠固定 100ms 硬扛抖动反复欠载。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};

use nndesk_application::AppError;

/// 起播预缓冲/目标水位（100 ms = 5 × 20ms 帧）：局域网抖动绰绰有余，
/// 总延迟（采集 20 + 编码前瞻 + 缓冲 100 + 声卡）仍 < 200ms。
pub const DEFAULT_PREBUFFER_MS: usize = 100;
/// 最高允许缓冲水位（240 ms），超出丢最旧帧回落到裁剪目标并交叉淡化。
pub const DEFAULT_MAX_BUFFER_MS: usize = 240;
/// 过载裁剪回落目标水位（120 ms），留迟滞避免边界反复裁剪。
pub const DEFAULT_TRIM_TARGET_MS: usize = 120;
/// 欠载/恢复防爆音线性淡入淡出窗口（5 ms = 48kHz 下 240 samples/ch）。
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// 欠载后恢复起播水位（60 ms = 3 帧）：停顿不被放大成百毫秒空洞。
pub const DEFAULT_RESUME_PREBUFFER_MS: usize = 60;
/// 乱序重排窗口最大包数（8 × 20ms = 160ms）。
const MAX_REORDER_WINDOW_PACKETS: usize = 8;
/// 断流时最多连续 PLC 帧数（2 × 20ms），随后淡出归零等恢复水位。
const MAX_CONSECUTIVE_EMPTY_PLC_FRAMES: usize = 2;
/// 单次缺口最多 FEC/PLC 隐藏包数（4 × 20ms = 80ms），更大缺口直接跳过。
const MAX_GAP_CONCEAL_PACKETS: i64 = 4;
/// 序号重置重锚定阈值。
const SEQ_RESET_THRESHOLD: i32 = 120;
/// 水位漂移补偿 PI 控制参数。真机日志两轮定案（2026-12-19）：
/// 1. 生产比消费快约 0.18%（1800ppm），旧 ±200ppm 上限排不掉，
///    水位爬满硬裁爆音——上限须放宽到 ±5000ppm；
/// 2. 放宽后水位稳住、零裁剪，但 drift_ppm 在 0~1500 间大幅跳变、
///    20 余秒后仍爆音：瞬时水位含 20ms 包到达相位锯齿，旧增益
///    120ppm/ms + 10ppm/ms 快斜坡让消费步长被反复推拉，线性插值
///    变速调制高频成分即杂音。故改 PI：水位误差先过 6 秒低通滤除
///    包相位锯齿，比例项只做阻尼，积分项学习并保持时钟差（平衡点
///    误差回死区、步长近乎恒定），输出再经慢斜坡限速。
const LEVEL_DEADBAND_MS: f64 = 10.0;
const LEVEL_MAX_ADJUST: f64 = 0.005;
/// 水位误差低通时间常数（ms）：滤除 20ms 包相位锯齿与回调相位抖动。
const LEVEL_ERR_EMA_TAU_MS: f64 = 6_000.0;
/// 比例增益（ppm/ms 误差）：只提供阻尼，不承担稳态时钟差。
const LEVEL_KP_PPM_PER_MS: f64 = 60.0;
/// 积分增益（ppm/(ms·s)）：误差持续 30ms 时约 30ppm/s 爬升，
/// 数十秒学会 1800ppm 时钟差，期间多余水位由缓冲深度吸收。
const LEVEL_KI_PPM_PER_MS_S: f64 = 1.0;
/// 漂移调整量斜坡限幅（ppm/ms）：100ppm/s，平衡点附近近乎恒定，
/// 杜绝步长推拉调制；5000ppm 全程约 50 秒到位。
const LEVEL_SLEW_PPM_PER_MS: f64 = 0.1;
/// 播放中单次渐进裁剪上限（ms）与两次裁剪最小间隔（已消费 ms）：
/// 绝不一次丢上百毫秒，20ms 小步 + 交叉淡化听感只是极短跳过。
const TRIM_MAX_STEP_MS: usize = 20;
const TRIM_COOLDOWN_CONSUMED_MS: usize = 500;
/// 过载裁剪交叉淡化时长（ms）。
const TRIM_CROSSFADE_MS: usize = 10;
/// 自适应目标水位：欠载升档步长/上限、稳定慢降步长/周期。
/// RustDesk 用 3 秒环形缓冲 + 12 秒统计周期丢弃硬扛抖动与时钟差，
/// 代价是延迟可达数百毫秒且丢弃靠淡化兜底；这里保留有界水位 +
/// 漂移补偿，只借鉴“深度随抖动自适应”：欠载即加深、稳定即回收。
const ADAPT_MAX_TARGET_MS: usize = 400;
const ADAPT_STEP_UP_MS: usize = 50;
const ADAPT_STEP_DOWN_MS: usize = 10;
const ADAPT_STABLE_MS: usize = 10_000;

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
    /// 最近水位微调量（ppm，正=加速消费排空高水位）。
    pub drift_adjust_ppm: i32,
    /// 当前自适应目标水位（ms）：局域网 100，抖动欠载后升档至最高 400。
    pub target_buffer_ms: usize,
}

/// 固定目标水位抗抖动缓冲。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    prebuffer_frames: usize,
    resume_prebuffer_frames: usize,
    max_buffer_frames: usize,
    trim_target_frames: usize,
    /// 自适应目标水位（帧）：欠载升档、稳定慢降，上下限见 ADAPT_*。
    target_frames: usize,
    /// 距上次欠载已稳定消费帧数（慢降计时）。
    stable_consumed_frames: usize,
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
    /// 水位微调分数读位置余数，跨回调保留保证插值相位连续。
    frac_pos: f64,
    /// 当前漂移调整量（斜坡平滑后），跨回调保留。
    level_adj: f64,
    /// 水位误差低通值（ms），滤除包相位锯齿后供 PI 控制。
    level_err_ema_ms: f64,
    /// PI 积分项（ppm）：学习并保持两端时钟差，欠载恢复不丢失。
    level_integral_ppm: f64,
    /// 是否曾经起播：起播前积压对齐不可闻，不计裁剪事件。
    ever_played: bool,
    /// 距上次渐进裁剪已消费帧数（裁剪冷却计时）。
    consumed_since_trim: usize,
    stats: JitterBufferStats,
}

impl AdaptiveJitterBuffer {
    /// 按采样率与声道创建默认缓冲（100ms 目标 / 240ms 上限 / 5ms 淡化）。
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self::with_watermarks(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_MAX_BUFFER_MS,
            DEFAULT_TRIM_TARGET_MS,
        )
    }

    /// 按自定义水位毫秒数创建（单测可调参）。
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
        let trim_target_frames = ((sr * trim_target_ms) / 1000).clamp(
            prebuffer_frames,
            max_buffer_frames.saturating_sub(fade_frames),
        );
        Self {
            sample_rate: sr as u32,
            channels: ch,
            prebuffer_frames,
            resume_prebuffer_frames,
            max_buffer_frames,
            trim_target_frames,
            fade_frames,
            target_frames: prebuffer_frames,
            stable_consumed_frames: 0,
            default_frame_samples_per_ch: (sr * 20) / 1000,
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
            decode_scratch: Vec::new(),
            trim_scratch: Vec::new(),
            frac_pos: 0.0,
            level_adj: 0.0,
            level_err_ema_ms: 0.0,
            level_integral_ppm: 0.0,
            ever_played: false,
            consumed_since_trim: usize::MAX / 2,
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

    /// 推入一包网络音频帧：乱序重排、按序解码、过载丢最旧帧淡化裁剪。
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
        if self.playing || self.total_available_frames() >= self.effective_prebuffer_frames() {
            self.drain_in_order_packets(decoder)?;
            self.trim_overrun();
        }
        Ok(())
    }

    /// 当前起播水位：首次为自适应目标，欠载恢复为目标的 2/5（下限 60ms）。
    fn effective_prebuffer_frames(&self) -> usize {
        if self.has_decoded_any {
            (self.target_frames * 2 / 5).clamp(self.resume_prebuffer_frames, self.target_frames)
        } else {
            self.target_frames
        }
    }

    /// 当前过载上限：目标水位 + 初始迟滞（默认 140ms），随升档同步抬高，
    /// 广域网深缓冲不被固定 240ms 上限裁掉。
    fn effective_max_frames(&self) -> usize {
        self.target_frames + (self.max_buffer_frames - self.prebuffer_frames)
    }

    /// 当前裁剪回落目标：目标水位 + 初始迟滞（默认 20ms）。
    fn effective_trim_target_frames(&self) -> usize {
        self.target_frames + (self.trim_target_frames - self.prebuffer_frames)
    }

    /// 欠载升档：当前深度扛不住抖动，目标 +50ms（上限 400ms）。
    fn adapt_on_underrun(&mut self) {
        let sr = self.sample_rate as usize;
        let cap = sr * ADAPT_MAX_TARGET_MS / 1000;
        self.target_frames = (self.target_frames + sr * ADAPT_STEP_UP_MS / 1000).min(cap);
        self.stable_consumed_frames = 0;
        self.stats.target_buffer_ms = self.target_frames * 1000 / sr;
    }

    /// 稳定慢降：连续消费 10 秒无欠载，目标 -10ms 回收延迟（下限初始值）。
    fn adapt_on_stable(&mut self, consumed: usize) {
        if self.target_frames <= self.prebuffer_frames {
            return;
        }
        let sr = self.sample_rate as usize;
        self.stable_consumed_frames = self.stable_consumed_frames.saturating_add(consumed);
        if self.stable_consumed_frames >= sr * ADAPT_STABLE_MS / 1000 {
            self.stable_consumed_frames = 0;
            self.target_frames = self
                .target_frames
                .saturating_sub(sr * ADAPT_STEP_DOWN_MS / 1000)
                .max(self.prebuffer_frames);
            self.stats.target_buffer_ms = self.target_frames * 1000 / sr;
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

    /// 弹出交错样本填充 `dst`：起播门控、FEC/PLC、欠载/恢复淡化、极慢速水位微调。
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
            }
        }

        // 水位微调 PI 控制：误差低通滤除包相位锯齿，比例项阻尼、
        // 积分项保持时钟差，输出慢斜坡限速——平衡点步长近乎恒定，
        // 不再被瞬时水位反复推拉调制爆音。
        let step = if self.playing {
            let err_ms = (self.buffered_pcm_frames() as f64 - self.target_frames as f64) * 1000.0
                / f64::from(self.sample_rate);
            let dur_ms = requested_frames as f64 * 1000.0 / f64::from(self.sample_rate);
            let alpha = 1.0 - (-dur_ms / LEVEL_ERR_EMA_TAU_MS).exp();
            self.level_err_ema_ms += (err_ms - self.level_err_ema_ms) * alpha;
            let ema = self.level_err_ema_ms;
            if ema.abs() > LEVEL_DEADBAND_MS {
                self.level_integral_ppm = (self.level_integral_ppm
                    + ema * LEVEL_KI_PPM_PER_MS_S * dur_ms / 1000.0)
                    .clamp(-LEVEL_MAX_ADJUST * 1.0e6, LEVEL_MAX_ADJUST * 1.0e6);
            }
            let prop_ppm = if ema.abs() <= LEVEL_DEADBAND_MS {
                0.0
            } else {
                (ema.abs() - LEVEL_DEADBAND_MS) * LEVEL_KP_PPM_PER_MS * ema.signum()
            };
            let target_adj = ((prop_ppm + self.level_integral_ppm) / 1.0e6)
                .clamp(-LEVEL_MAX_ADJUST, LEVEL_MAX_ADJUST);
            // 慢斜坡：调整量按本次消费时长限速逼近目标（100ppm/s）。
            let max_delta = LEVEL_SLEW_PPM_PER_MS * dur_ms / 1.0e6;
            self.level_adj += (target_adj - self.level_adj).clamp(-max_delta, max_delta);
            self.stats.drift_adjust_ppm = (self.level_adj * 1.0e6) as i32;
            1.0 + self.level_adj
        } else {
            // 未起播/欠载：积分保留已学时钟差，误差低通重置为当前误差，
            // 恢复起播不带陈旧误差推拉步长。
            self.level_err_ema_ms = (self.buffered_pcm_frames() as f64 - self.target_frames as f64)
                * 1000.0
                / f64::from(self.sample_rate);
            1.0
        };

        let mut src_pos = self.frac_pos;
        let mut underran = false;
        for frame_idx in 0..requested_frames {
            if self.playing && self.buffered_pcm_frames() <= src_pos.floor() as usize + 1 {
                self.replenish_when_empty(decoder)?;
            }
            let out_base = frame_idx * ch;
            let src_idx = src_pos.floor() as usize;
            if self.playing && src_idx < self.buffered_pcm_frames() {
                let frac = (src_pos - src_idx as f64) as f32;
                let fade_alpha = if self.resume_fade_pos < self.fade_frames {
                    let a = (self.resume_fade_pos + 1) as f32 / self.fade_frames as f32;
                    self.resume_fade_pos += 1;
                    Some(a)
                } else {
                    None
                };
                let has_next = src_idx + 1 < self.buffered_pcm_frames();
                for c in 0..ch {
                    let a = self.pcm_queue[src_idx * ch + c];
                    let raw = if frac > 0.0 && has_next {
                        let b = self.pcm_queue[(src_idx + 1) * ch + c];
                        a + (b - a) * frac
                    } else {
                        a
                    };
                    let smoothed = match fade_alpha {
                        Some(alpha) => self.resume_fade_start[c] * (1.0 - alpha) + raw * alpha,
                        None => raw,
                    };
                    dst[out_base + c] = smoothed;
                    self.last_output_frame[c] = smoothed;
                }
                src_pos += step;
            } else {
                if self.playing {
                    self.playing = false;
                    underran = true;
                    self.stats.underrun_events += 1;
                    self.adapt_on_underrun();
                    self.underrun_fade_start
                        .copy_from_slice(&self.last_output_frame);
                    self.underrun_fade_pos = 0;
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
        let consumed = (src_pos.floor() as usize).min(self.buffered_pcm_frames());
        self.consumed_since_trim = self.consumed_since_trim.saturating_add(consumed);
        if !underran && consumed > 0 {
            self.adapt_on_stable(consumed);
        }
        if consumed > 0 {
            self.pcm_queue.drain(..consumed * ch);
        }
        self.frac_pos = if underran || !self.playing {
            0.0
        } else {
            src_pos - consumed as f64
        };
        for rem in &mut dst[requested_frames * ch..] {
            *rem = 0.0;
        }
        Ok(())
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

    /// 过载裁剪：水位超上限时丢最旧帧回落目标，拼接点 10ms 交叉淡化。
    /// 只在真正积压（>240ms）时触发，正常漂移由极慢速微调吸收，
    /// 裁剪频率极低且单次淡化后无阶跃。
    fn trim_overrun(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        // 未起播（初始预缓冲灌入过量）：拼接点在淡入前不可闻，一次对齐
        // 到目标水位，避免开头连裁；播放中只许 20ms 小步渐进裁剪且
        // 两次间隔至少消费 500ms，绝不一次丢上百毫秒造成爆音跳变。
        if !self.ever_played {
            // 初始灌入对齐：起播前积压（连接瞬间 backlog/缓存帧整批灌入）
            // 只保留最新目标水位，旧帧在淡入前静默丢弃，不计裁剪事件、
            // 不做交叉淡化——旧版逐包跨 240ms 反复触发裁剪统计，
            // 开头 trims=5 丢 760ms 且拼接点可能落在起播后可闻。
            let excess = pcm_frames.saturating_sub(self.target_frames);
            if excess > 0 {
                self.pcm_queue.drain(..excess * self.channels);
            }
            return;
        }
        if pcm_frames <= self.effective_max_frames() {
            return;
        }
        let sr = self.sample_rate as usize;
        let fade = (sr * TRIM_CROSSFADE_MS / 1000).max(1);
        if pcm_frames <= fade * 2 {
            return;
        }
        let trim_frames = if self.playing {
            if self.consumed_since_trim < sr * TRIM_COOLDOWN_CONSUMED_MS / 1000 {
                return;
            }
            pcm_frames
                .saturating_sub(self.effective_trim_target_frames())
                .min(sr * TRIM_MAX_STEP_MS / 1000)
                .min(pcm_frames - fade * 2)
        } else {
            pcm_frames
                .saturating_sub(self.target_frames)
                .min(pcm_frames - fade * 2)
        };
        if trim_frames == 0 {
            return;
        }
        let ch = self.channels;
        let b_offset = (fade + trim_frames) * ch;
        let denom = (fade + 1) as f32;
        self.trim_scratch.clear();
        for f in 0..fade {
            let alpha = (f + 1) as f32 / denom;
            for c in 0..ch {
                let a = self.pcm_queue[f * ch + c];
                let b = self.pcm_queue[b_offset + f * ch + c];
                self.trim_scratch.push(a * (1.0 - alpha) + b * alpha);
            }
        }
        self.pcm_queue.drain(..(fade + trim_frames) * ch);
        for idx in 0..self.trim_scratch.len() {
            self.pcm_queue[idx] = self.trim_scratch[idx];
        }
        self.consumed_since_trim = 0;
        self.stats.overrun_trim_events += 1;
        self.stats.overrun_trim_dropped_frames += trim_frames as u64;
    }
}
