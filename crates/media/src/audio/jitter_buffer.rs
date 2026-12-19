//! 自适应音频抗抖动缓冲（`AdaptiveJitterBuffer`）与 5ms 线性交叉淡入淡出防爆音引擎（Declick）：
//! 1. 基于 `seq` 展开序号的轻量有序重排窗口，吸收 QUIC Datagram 乱序到达与重复包；
//! 2. 丢包时优先调用下一包带内 FEC（In-band FEC）恢复，无紧邻后续包时调用原生 PLC 插值补偿；
//! 3. `60ms` 起播预缓冲水位与 `200ms` 渐进水位裁剪（播放中单次至多丢 20ms、10ms 交叉淡化）；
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
/// 欠载后恢复起播的预缓冲水位（30 ms）：首次起播仍用 60 ms 吸收建连抖动，
/// 欠载（多为源端静音停发或短时调度停顿）后若仍等满 60 ms 才出声，
/// 每次停顿都被放大成 60 ms 以上可闻空洞；30 ms（3 包）+ 5 ms 淡入足够衔接，
/// 缺口再由时钟漂移微调以 ≤0.25% 变速在数秒内无感补回目标水位。
pub const DEFAULT_RESUME_PREBUFFER_MS: usize = 30;
/// 单次缺口最多用 FEC/PLC 隐藏的包数；缺口超过该值（>160 ms 连续丢失或静音期
/// 序号跳变）直接跳过丢失区间对齐到最早到达包，避免在推包/回调锁内一次性
/// 生成上百帧 PLC（既阻塞声卡回调造成爆音，又把真实音频挤到裁剪区丢弃）。
const MAX_GAP_CONCEAL_PACKETS: i64 = 16;
/// 时钟漂移微调死区（ms）：缓冲水位偏离目标在此范围内不调速，避免恒定音高抖动。
const DRIFT_DEADBAND_MS: f64 = 4.0;
/// 时钟漂移微调增益：水位每偏离目标 1 ms（死区外）调整 100 ppm 消费速率。
/// 典型声卡晶振偏差 ±50~100 ppm 只需水位偏离目标约 5 ms 即可完全抵消；
/// 若无补偿，100 ppm 会让 60 ms 缓冲在约 600 s 后欠载（或涨满触发裁剪）一次。
const DRIFT_GAIN_PER_MS: f64 = 1.0e-4;
/// 时钟漂移微调基础上限（0.25% ≈ 4 音分，听感不可辨），同时决定欠载后水位恢复速度上限。
const DRIFT_MAX_ADJUST: f64 = 0.0025;
/// 水位大幅偏离（采集静音补帧突发一次抬高数十毫秒等）时的扩展微调上限（1% ≈ 17 音分）：
/// 仅在偏离超过 [`DRIFT_EXTENDED_THRESHOLD_MS`] 后按偏离量渐进放宽、数秒内排空突发水位，
/// 避免水位阶梯爬升到 200ms 后整段裁剪拼接（周期性爆音）；短时 1% 变速远比拼接不可闻。
const DRIFT_EXTENDED_MAX_ADJUST: f64 = 0.01;
/// 扩展微调放宽的起始偏离（ms）与每多偏离 1ms 放宽的上限增量。
const DRIFT_EXTENDED_THRESHOLD_MS: f64 = 30.0;
const DRIFT_EXTENDED_GAIN_PER_MS: f64 = 1.5e-4;
/// 水位偏差指数滑动平均时间常数（ms）：包以 10ms 块到达使瞬时水位呈 ±10ms 锯齿，
/// 若按瞬时值调速，消费步长每回调在 0 与数百 ppm 间跳变，分数相位被反复推拉造成
/// 高频成分幅度调制（粗糙/爆音感）；EMA 后步长只跟随真实时钟偏差缓慢变化。
const DRIFT_ERR_EMA_TAU_MS: f64 = 800.0;
/// 消费步长调整量斜坡上限（ppm/ms 音频）：调整量以此速率渐进逼近目标而非阶跃，
/// 2500ppm 基础上限约 125ms 斜坡到位，扩展上限约 500ms，避免变速突变本身成为不连续源。
const DRIFT_SLEW_PPM_PER_MS: f64 = 20.0;
/// 播放中单次水位裁剪最大丢弃量（ms）：旧版一次裁掉约 110ms（200→90ms）即使 5ms
/// 交叉淡化也是可闻的内容时间跳变；改为每次至多丢 20ms、10ms 交叉淡化，
/// 配合扩展漂移排空，裁剪只作最后兜底且单次跳变不可辨。
const TRIM_MAX_DROP_MS: usize = 20;
/// 水位超过最高水位两倍（长时积压）时单次裁剪放宽上限（ms），避免延迟长时间居高不下。
const TRIM_HUGE_MAX_DROP_MS: usize = 50;
/// 播放中两次裁剪的最小间隔（ms 已消费音频）：防止积压时逐包连续拼接成串。
const TRIM_COOLDOWN_MS: usize = 250;
/// 播放中裁剪交叉淡化时长（ms）：比欠载 Declick 更长，摊薄内容跳变。
const TRIM_CROSSFADE_MS: usize = 10;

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
    /// 水位裁剪累计丢弃的每声道帧数（区分偶发小裁剪与整段硬裁剪，诊断周期性爆音用）。
    pub overrun_trim_dropped_frames: u64,
    /// 因缺口过大（>16 包）被直接跳过的丢失包数（未做 PLC 隐藏）。
    pub gap_skipped_packets: u64,
    /// 最近一次时钟漂移微调量（ppm，正=加速消费以排空过高水位，负=减速以补回水位）。
    pub drift_adjust_ppm: i32,
}

/// 自适应抗抖动缓冲与 5ms 交叉淡入淡出防爆音器。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    prebuffer_frames: usize,
    resume_prebuffer_frames: usize,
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
    trim_scratch: Vec<f32>,
    /// 时钟漂移微调的分数源帧读位置（`[0, 1)`），跨回调保留保证变速相位连续。
    drift_frac: f64,
    /// 水位偏差 EMA（ms，`None` 表示尚未进入播放态采样），滤除包块锯齿。
    drift_err_ema_ms: Option<f64>,
    /// 当前实际生效的消费速率调整量（斜坡逼近目标，跨回调保留）。
    drift_adj_current: f64,
    /// 距上次播放中裁剪已消费的每声道帧数（裁剪冷却计数，初始为满冷却可立即裁剪）。
    frames_since_trim: usize,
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
        let resume_prebuffer_frames =
            ((sr * DEFAULT_RESUME_PREBUFFER_MS) / 1000).clamp(fade_frames, prebuffer_frames);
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
            resume_prebuffer_frames,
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
            trim_scratch: Vec::with_capacity(fade_frames * 2 * ch),
            drift_frac: 0.0,
            drift_err_ema_ms: None,
            drift_adj_current: 0.0,
            frames_since_trim: usize::MAX / 2,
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

        // 缺口过大时先跳过丢失区间，再对小缺口做 FEC/PLC 隐藏，封顶单次隐藏帧数。
        self.skip_huge_gap();
        // 若乱序窗口积压超出容量上限，强制推进填补缺失序号并消费最早包。
        while self.reorder_map.len() > MAX_REORDER_WINDOW_PACKETS {
            self.conceal_or_advance_one(decoder)?;
            self.drain_in_order_packets(decoder)?;
        }

        // 仅当已处于播放态或已攒满起播预缓冲水位时才解码出窗，为预缓冲期首包乱序留足重排窗口。
        if self.playing || self.total_available_frames() >= self.effective_prebuffer_frames() {
            self.drain_in_order_packets(decoder)?;
            self.trim_overrun_with_crossfade();
        }
        Ok(())
    }

    /// 当前应使用的起播预缓冲帧数：首次起播用完整水位，欠载恢复用较小的恢复水位。
    fn effective_prebuffer_frames(&self) -> usize {
        if self.has_decoded_any {
            self.resume_prebuffer_frames
        } else {
            self.prebuffer_frames
        }
    }

    /// 若期望序号与重排窗口最早包之间缺口超过可隐藏上限，直接跳过丢失区间：
    /// 这类大缺口来自静音期停发后序号跳变、静音/音量为零期间跳过解码或连续丢包，
    /// 逐包 PLC 只会生成一段假音频并长时间占用播放锁，跳过后真实音频立即衔接。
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

    /// 弹出交错 `f32` 播放样本填充 `dst`：
    /// 自动执行预缓冲门控（首次 60ms / 欠载恢复 30ms）、丢包 FEC/PLC 实时补偿、
    /// 欠载/起播 5ms 线性交叉淡入淡出，以及按缓冲水位微调消费速率（±0.25% 上限）
    /// 的时钟漂移补偿，使发送端采集时钟与本地声卡时钟的 ppm 级偏差不再周期性
    /// 把缓冲推向欠载或裁剪边界。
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
            // 起播预缓冲门控达标：先按最小连续序号排干有序包，不足时再推进填补乱序缺口。
            self.skip_huge_gap();
            self.drain_in_order_packets(decoder)?;
            while self.buffered_pcm_frames() < gate_frames && !self.reorder_map.is_empty() {
                self.conceal_or_advance_one(decoder)?;
                self.drain_in_order_packets(decoder)?;
            }
            if self.buffered_pcm_frames() >= gate_frames {
                self.playing = true;
                self.resume_fade_start
                    .copy_from_slice(&self.last_output_frame);
                self.resume_fade_pos = 0;
            }
        }

        // 按水位偏差 EMA 与目标水位（首次预缓冲量）计算消费步长：水位偏高加速排空、
        // 偏低减速补回，死区内目标调整为 0。瞬时水位因 10ms 包块呈锯齿，必须先 EMA
        // 平滑、再对调整量做斜坡限幅，否则步长逐回调跳变会调制高频波形产生粗糙爆音感；
        // 偏离过大（静音补帧突发等）时上限渐进放宽到 1%，数秒排空而非爬到裁剪线硬拼接。
        let step = if self.playing {
            let err_inst_ms = (self.buffered_pcm_frames() as f64 - self.prebuffer_frames as f64)
                * 1000.0
                / f64::from(self.sample_rate);
            let requested_ms = requested_frames as f64 * 1000.0 / f64::from(self.sample_rate);
            let alpha = requested_ms / (DRIFT_ERR_EMA_TAU_MS + requested_ms);
            let err_ms = match self.drift_err_ema_ms {
                Some(prev) => prev + (err_inst_ms - prev) * alpha,
                None => err_inst_ms,
            };
            self.drift_err_ema_ms = Some(err_ms);
            let cap = if err_ms.abs() <= DRIFT_EXTENDED_THRESHOLD_MS {
                DRIFT_MAX_ADJUST
            } else {
                (DRIFT_MAX_ADJUST
                    + (err_ms.abs() - DRIFT_EXTENDED_THRESHOLD_MS) * DRIFT_EXTENDED_GAIN_PER_MS)
                    .min(DRIFT_EXTENDED_MAX_ADJUST)
            };
            let target_adj = if err_ms.abs() <= DRIFT_DEADBAND_MS {
                0.0
            } else {
                ((err_ms.abs() - DRIFT_DEADBAND_MS) * DRIFT_GAIN_PER_MS)
                    .min(cap)
                    .copysign(err_ms)
            };
            let max_delta = DRIFT_SLEW_PPM_PER_MS * 1.0e-6 * requested_ms;
            self.drift_adj_current +=
                (target_adj - self.drift_adj_current).clamp(-max_delta, max_delta);
            self.stats.drift_adjust_ppm = (self.drift_adj_current * 1.0e6) as i32;
            1.0 + self.drift_adj_current
        } else {
            // 未播放时调整量缓慢归零、EMA 清空，恢复起播从当前真实水位重新采样，
            // 避免断流前的旧偏差在恢复瞬间造成变速阶跃。
            self.drift_adj_current = 0.0;
            self.drift_err_ema_ms = None;
            self.stats.drift_adjust_ppm = 0;
            1.0
        };

        // 分数源帧读位置：整段回调内只索引不弹出，结束时一次性 drain 已消费整数帧，
        // 避免逐样本 pop_front 的环形队列开销；插值仅在步长偏离 1.0 时改变波形。
        let mut src_pos = self.drift_frac;
        let mut underran = false;
        for frame_idx in 0..requested_frames {
            if self.playing && self.buffered_pcm_frames() <= src_pos.floor() as usize + 1 {
                self.replenish_when_empty(decoder)?;
            }

            let out_base = frame_idx * ch;
            let src_idx = src_pos.floor() as usize;
            if self.playing && src_idx < self.buffered_pcm_frames() {
                let frac = (src_pos - src_idx as f64) as f32;
                let fade_in_alpha = if self.resume_fade_pos < self.fade_frames {
                    let a = (self.resume_fade_pos + 1) as f32 / (self.fade_frames as f32);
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
                    let smoothed = match fade_in_alpha {
                        Some(alpha) => self.resume_fade_start[c] * (1.0 - alpha) + raw * alpha,
                        None => raw,
                    };
                    dst[out_base + c] = smoothed;
                    self.last_output_frame[c] = smoothed;
                }
                src_pos += step;
            } else {
                // 处于预缓冲等待或刚进入欠载：执行严格 5ms（240 帧）线性衰减至 0.0，严禁硬阶跃归零。
                if self.playing {
                    self.playing = false;
                    underran = true;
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

        // 一次性移除本回调已消费的整数帧，保留分数余数供下一回调无缝续读；
        // 欠载后读位置归零，恢复起播从新缓冲队首开始。
        let consumed = (src_pos.floor() as usize).min(self.buffered_pcm_frames());
        if consumed > 0 {
            self.pcm_queue.drain(..consumed * ch);
        }
        self.frames_since_trim = self.frames_since_trim.saturating_add(consumed);
        self.drift_frac = if underran || !self.playing {
            0.0
        } else {
            src_pos - consumed as f64
        };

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
            // 先跳过大缺口并排干已到达的有序包；只有期望包确实缺失时才做 FEC/PLC 隐藏，
            // 避免对刚跳过缺口后已到达的真实包误生成一帧隐藏音频并错位序号。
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

    /// 水位超过最高水位时交叉淡化裁剪：未起播时一次性回落目标水位（拼接点在淡入前不可闻）；
    /// 播放中只渐进丢弃至多 [`TRIM_MAX_DROP_MS`] 并设冷却间隔，10ms 交叉淡化摊薄跳变，
    /// 主要靠扩展漂移变速排空突发水位，杜绝旧版一次裁 110ms 的周期性内容拼接爆音。
    fn trim_overrun_with_crossfade(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        if pcm_frames <= self.max_buffer_frames {
            return;
        }
        let sr = self.sample_rate as usize;
        let (fade, trim_frames) = if self.playing {
            let cooldown_frames = sr * TRIM_COOLDOWN_MS / 1000;
            if self.frames_since_trim < cooldown_frames {
                return;
            }
            let fade = (sr * TRIM_CROSSFADE_MS / 1000).max(1);
            let max_drop_ms = if pcm_frames > self.max_buffer_frames * 2 {
                TRIM_HUGE_MAX_DROP_MS
            } else {
                TRIM_MAX_DROP_MS
            };
            let desired_drop = pcm_frames.saturating_sub(self.trim_target_frames);
            let trim = desired_drop.min(sr * max_drop_ms / 1000);
            (fade, trim)
        } else {
            let fade = self.fade_frames;
            let desired_drop = pcm_frames.saturating_sub(self.trim_target_frames);
            (fade, desired_drop)
        };
        if pcm_frames <= fade * 2 {
            return;
        }
        let trim_frames = trim_frames.min(pcm_frames - fade * 2);
        if trim_frames == 0 {
            return;
        }

        let ch = self.channels;
        let b_offset_samples = (fade + trim_frames) * ch;
        let denom = (fade + 1) as f32;

        // 将队首段 `A[0..fade]` 与跳跃后的段 `B[fade + trim_frames .. 2*fade + trim_frames]`
        // 线性交叉混合写入复用暂存（推包路径与声卡回调共用同一把锁，禁止此处堆分配）。
        self.trim_scratch.clear();
        for f in 0..fade {
            let alpha = ((f + 1) as f32) / denom;
            let a_base = f * ch;
            let b_base = b_offset_samples + f * ch;
            for c in 0..ch {
                let sample_a = self.pcm_queue[a_base + c];
                let sample_b = self.pcm_queue[b_base + c];
                self.trim_scratch
                    .push(sample_a * (1.0 - alpha) + sample_b * alpha);
            }
        }

        // 移除 `fade + trim_frames` 帧并用融合段原地覆盖新的队首 `fade` 帧，精确净裁掉 `trim_frames` 帧。
        self.pcm_queue.drain(..(fade + trim_frames) * ch);
        for idx in 0..self.trim_scratch.len() {
            self.pcm_queue[idx] = self.trim_scratch[idx];
        }
        self.stats.overrun_trim_events += 1;
        self.stats.overrun_trim_dropped_frames += trim_frames as u64;
        self.frames_since_trim = 0;
    }
}
