//! RustDesk 式极简接收缓冲（重写版，替代原自适应抖动缓冲全套补丁）：
//! - 到包即按序号解码进 PCM 队列，不设播放截止锚点、不算自适应目标、不做漂移 PI；
//! - 音频走可靠有序流，乱序仅剩路径切换瞬态，小窗口（60ms 或 6 包）足够；
//!   小缺口（≤30ms）PLC 补齐，大缺口/不连续/流重开跳过重置淡入，PLC 长猜必变质；
//! - 稳定性全部交给下游大环形缓冲 + 预缓冲门控（见 player.rs），这里只保证
//!   解码顺序正确、波形连续、内存有界。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};

use nndesk_application::AppError;

/// 乱序等待上限：可靠流内有序，缺口只来自流重置丢陈旧，等 60ms 即补齐。
pub const REORDER_WAIT_US: u64 = 60_000;
/// 缺口后未来包攒够该数量即证明缺包不会来，立即补齐不等超时。
const REORDER_RESOLVE_PACKETS: usize = 6;
/// 乱序窗口包数上限（50 包 × 10ms = 500ms），超出丢最远未来包防内存膨胀。
const MAX_REORDER_PACKETS: usize = 50;
/// 单次缺口 PLC 上限（3 帧 × 10ms = 30ms）：超过即跳过重置淡入，PLC 长猜必变质。
pub const MAX_PLC_FRAMES: usize = 3;
/// PCM 队列上限帧数（1.2s @48kHz）；下游环形缓冲正常消费时远达不到，
/// 达到说明播放端已停滞，丢最旧保最新防延迟无限累积。
const MAX_PCM_FRAMES: usize = 57_600;
/// 无包间隔超过该时长后序号回跳视为发送端重启。
const RESTART_GAP_US: u64 = 300_000;

/// 包标志：采集不连续 / 流重开首帧，播放端据此淡入或重置而非 PLC 硬补。
#[derive(Clone, Copy, Debug, Default)]
pub struct PacketMeta {
    pub generation: Option<u64>,
    pub discontinuity: bool,
    pub stream_restart: bool,
}

/// 供接收缓冲驱动的解码策略（真 Opus FEC/PLC 及测试解码器）。
pub trait PacketDecoder {
    /// 校验线缆 frame_ms 与载荷实际时长一致（真 Opus 查 TOC），不一致拒绝入流。
    fn validate_packet_duration(&self, _payload: &[u8], _frame_ms: u8) -> Result<(), AppError> {
        Ok(())
    }
    /// 解码一包为交错 f32 样本写入 out。
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError>;
    /// 用下一包带内 FEC 恢复当前缺包；成功返回 Ok(true)。
    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError>;
    /// 原生 PLC 合成 frame_samples_per_ch 帧写入 out。
    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError>;
    /// 流重启时重置解码器历史。
    fn reset(&mut self) {}
}

/// 接收缓冲统计（诊断日志与测试断言）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReceiveStats {
    pub received_packets: u64,
    pub reordered_packets: u64,
    pub late_dropped_packets: u64,
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
    pub skipped_gap_frames: u64,
    pub sequence_resets: u64,
    pub decode_errors: u64,
}

struct QueuedPacket {
    payload: Vec<u8>,
    arrival_us: u64,
    discontinuity: bool,
}

/// 极简接收缓冲：序号重排 + 到包解码 + PLC 补缺口，输出连续 PCM。
pub struct ReceiveBuffer {
    sample_rate: u32,
    channels: usize,
    frame_samples_per_ch: usize,
    reorder: BTreeMap<i64, QueuedPacket>,
    pcm: VecDeque<f32>,
    expected: Option<i64>,
    anchor_raw: Option<u32>,
    anchor_unwrapped: i64,
    generation: Option<u64>,
    last_arrival_us: u64,
    decode_scratch: Vec<f32>,
    /// 不连续/大缺口后待淡入帧数（每声道样本数），解码输出逐帧爬升。
    fade_in_remaining: usize,
    diag_decoded: crate::audio::diag_dump::DiagWavWriter,
    stats: ReceiveStats,
}

impl ReceiveBuffer {
    /// 创建接收缓冲（采样率/声道与解码器输出一致）。
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        let sr = sample_rate.max(8_000);
        Self {
            sample_rate: sr,
            channels: channels.max(1),
            frame_samples_per_ch: (sr as usize * 10) / 1000,
            reorder: BTreeMap::new(),
            pcm: VecDeque::with_capacity(MAX_PCM_FRAMES * channels.max(1) / 4),
            expected: None,
            anchor_raw: None,
            anchor_unwrapped: 0,
            generation: None,
            last_arrival_us: 0,
            decode_scratch: Vec::new(),
            fade_in_remaining: 0,
            diag_decoded: crate::audio::diag_dump::DiagWavWriter::from_env("decoded"),
            stats: ReceiveStats::default(),
        }
    }

    /// 统计快照。
    pub const fn stats(&self) -> ReceiveStats {
        self.stats
    }

    /// 已解码待泵送 PCM 帧数（每声道）。
    pub fn buffered_pcm_frames(&self) -> usize {
        self.pcm.len() / self.channels
    }

    /// 推入一包（显式到达时间）。解码能解的立刻解，缺口留待 flush 超时补齐。
    pub fn push_packet_at<D: PacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        decoder: &mut D,
    ) {
        self.push_internal(
            seq,
            frame_ms,
            payload,
            now_us,
            PacketMeta::default(),
            decoder,
        );
    }

    /// 推入带采集不连续/流重开标志的包：重开即重置解码与缓冲，不连续则淡入不 PLC。
    pub fn push_packet_with_flags_at<D: PacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        meta: PacketMeta,
        decoder: &mut D,
    ) {
        self.push_internal(seq, frame_ms, payload, now_us, meta, decoder);
    }

    /// 推入带 stream generation 的包；generation 变化即权威重启边界。
    pub fn push_packet_with_generation_at<D: PacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: u64,
        decoder: &mut D,
    ) {
        self.push_internal(
            seq,
            frame_ms,
            payload,
            now_us,
            PacketMeta {
                generation: Some(generation),
                ..PacketMeta::default()
            },
            decoder,
        );
    }

    fn push_internal<D: PacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        meta: PacketMeta,
        decoder: &mut D,
    ) {
        let generation = meta.generation;
        let discontinuity = meta.discontinuity;
        let stream_restart = meta.stream_restart;
        if payload.is_empty() {
            return;
        }
        self.stats.received_packets += 1;
        if frame_ms == 0
            || frame_ms > 20
            || decoder.validate_packet_duration(payload, frame_ms).is_err()
        {
            self.stats.decode_errors += 1;
            return;
        }
        if stream_restart && self.anchor_raw.is_some() {
            // 流重开首帧是权威新流边界：清旧缓冲重置解码，序号断层不当大缺口 PLC。
            self.begin_stream(seq, now_us, decoder, true);
            self.enqueue(i64::from(seq), frame_ms, payload, now_us, true, decoder);
            return;
        }
        if let Some(generation_value) = generation {
            if self.generation.is_some_and(|g| g != generation_value) && self.anchor_raw.is_some() {
                self.begin_stream(seq, now_us, decoder, true);
            }
            self.generation = Some(generation_value);
        }
        let Some(anchor_raw) = self.anchor_raw else {
            self.begin_stream(seq, now_us, decoder, false);
            self.enqueue(
                i64::from(seq),
                frame_ms,
                payload,
                now_us,
                discontinuity,
                decoder,
            );
            return;
        };
        // 序号展开：以最近锚点为基准做 wrapping 差分，天然处理 u32 回绕。
        let delta = seq.wrapping_sub(anchor_raw) as i32;
        let unwrapped = self.anchor_unwrapped + i64::from(delta);
        let expected = self.expected.unwrap_or(unwrapped);
        if unwrapped < expected {
            // 已播过/已补过的迟到包：丢弃。若长空窗后大幅回跳，是发送端重启。
            if now_us.saturating_sub(self.last_arrival_us) >= RESTART_GAP_US
                && expected - unwrapped > MAX_REORDER_PACKETS as i64
            {
                self.begin_stream(seq, now_us, decoder, true);
                self.enqueue(
                    i64::from(seq),
                    frame_ms,
                    payload,
                    now_us,
                    discontinuity,
                    decoder,
                );
            } else {
                self.stats.late_dropped_packets += 1;
            }
            return;
        }
        if delta > 0 {
            self.anchor_raw = Some(seq);
            self.anchor_unwrapped = unwrapped;
        }
        self.enqueue(unwrapped, frame_ms, payload, now_us, discontinuity, decoder);
    }

    fn begin_stream<D: PacketDecoder>(
        &mut self,
        raw_seq: u32,
        now_us: u64,
        decoder: &mut D,
        is_restart: bool,
    ) {
        if is_restart {
            self.stats.sequence_resets += 1;
            decoder.reset();
        }
        self.anchor_raw = Some(raw_seq);
        self.anchor_unwrapped = i64::from(raw_seq);
        self.expected = Some(i64::from(raw_seq));
        self.reorder.clear();
        self.pcm.clear();
        self.last_arrival_us = now_us;
    }

    fn enqueue<D: PacketDecoder>(
        &mut self,
        unwrapped: i64,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        discontinuity: bool,
        decoder: &mut D,
    ) {
        self.last_arrival_us = now_us;
        self.frame_samples_per_ch =
            ((self.sample_rate as usize) * usize::from(frame_ms) / 1000).max(1);
        if self.expected != Some(unwrapped) {
            self.stats.reordered_packets += 1;
        }
        self.reorder
            .entry(unwrapped)
            .or_insert_with(|| QueuedPacket {
                payload: payload.to_vec(),
                arrival_us: now_us,
                discontinuity,
            });
        while self.reorder.len() > MAX_REORDER_PACKETS {
            let Some((&furthest, _)) = self.reorder.last_key_value() else {
                break;
            };
            if Some(furthest) == self.expected {
                break;
            }
            self.reorder.remove(&furthest);
            self.stats.late_dropped_packets += 1;
        }
        self.drain_in_order(decoder);
        // 缺口已有足够未来包证明缺包不会来了（窗口深度超等待包数），立即补齐不等超时。
        if self.reorder.len() >= REORDER_RESOLVE_PACKETS {
            self.resolve_gap(decoder);
        }
        self.cap_pcm();
    }

    /// 周期调用：缺口等待超时（60ms）后 PLC 补齐/跳过，保证断流恢复不卡死。
    pub fn flush_at<D: PacketDecoder>(&mut self, now_us: u64, decoder: &mut D) {
        let Some(expected) = self.expected else {
            return;
        };
        if self.reorder.contains_key(&expected) {
            self.drain_in_order(decoder);
            return;
        }
        let Some((_, oldest)) = self.reorder.first_key_value() else {
            return;
        };
        if now_us.saturating_sub(oldest.arrival_us) >= REORDER_WAIT_US {
            self.resolve_gap(decoder);
            self.cap_pcm();
        }
    }

    /// 补齐当前缺口：小缺口 FEC/PLC（上限 30ms），大缺口跳过重置淡入。
    fn resolve_gap<D: PacketDecoder>(&mut self, decoder: &mut D) {
        let Some(expected) = self.expected else {
            return;
        };
        let Some((&next, _)) = self.reorder.first_key_value() else {
            return;
        };
        if next <= expected {
            self.drain_in_order(decoder);
            return;
        }
        let gap = (next - expected) as usize;
        let next_discontinuity = self
            .reorder
            .first_key_value()
            .is_some_and(|(_, pkt)| pkt.discontinuity);
        if gap <= MAX_PLC_FRAMES && !next_discontinuity {
            for i in 0..gap {
                self.conceal_one(decoder, i == gap - 1);
            }
        } else {
            // 大缺口或采集不连续：PLC 长猜波形必变质成电流声，直接跳过、
            // 重置解码器历史并对下一帧淡入，一次干净断续代替数秒震荡。
            self.stats.skipped_gap_frames += gap as u64;
            decoder.reset();
            self.fade_in_remaining = self.frame_samples_per_ch / 2;
        }
        self.expected = Some(next);
        self.drain_in_order(decoder);
    }

    /// 一帧 PLC/FEC 隐藏并追加到 PCM 队列。use_fec 仅对紧邻下一包的那帧尝试。
    fn conceal_one<D: PacketDecoder>(&mut self, decoder: &mut D, use_fec: bool) {
        self.decode_scratch.clear();
        let mut recovered = false;
        if use_fec && let Some((_, next_pkt)) = self.reorder.first_key_value() {
            let payload = next_pkt.payload.clone();
            recovered = decoder
                .decode_inband_fec(
                    &payload,
                    self.frame_samples_per_ch,
                    &mut self.decode_scratch,
                )
                .unwrap_or(false)
                && !self.decode_scratch.is_empty();
        }
        if recovered {
            self.stats.fec_recovered_frames += 1;
        } else {
            self.decode_scratch.clear();
            if decoder
                .decode_plc(self.frame_samples_per_ch, &mut self.decode_scratch)
                .is_err()
                || self.decode_scratch.is_empty()
            {
                self.stats.decode_errors += 1;
                decoder.reset();
                self.decode_scratch.clear();
                self.decode_scratch
                    .resize(self.frame_samples_per_ch * self.channels, 0.0);
            }
            self.stats.plc_concealed_frames += 1;
        }
        // 诊断落盘：解码后（含 PLC）PCM（默认关闭，见 diag_dump）。
        self.diag_decoded.write_frame(&self.decode_scratch);
        self.pcm.extend(self.decode_scratch.iter().copied());
    }

    /// 按序解码所有连续包进 PCM 队列；坏包 PLC 兜底不中断流。
    fn drain_in_order<D: PacketDecoder>(&mut self, decoder: &mut D) {
        while let Some(expected) = self.expected {
            let Some(pkt) = self.reorder.remove(&expected) else {
                break;
            };
            self.decode_scratch.clear();
            let ok = decoder
                .decode_packet(&pkt.payload, &mut self.decode_scratch)
                .is_ok()
                && !self.decode_scratch.is_empty();
            if !ok {
                self.stats.decode_errors += 1;
                self.decode_scratch.clear();
                if decoder
                    .decode_plc(self.frame_samples_per_ch, &mut self.decode_scratch)
                    .is_err()
                    || self.decode_scratch.is_empty()
                {
                    decoder.reset();
                    self.decode_scratch.clear();
                    self.decode_scratch
                        .resize(self.frame_samples_per_ch * self.channels, 0.0);
                }
                self.stats.plc_concealed_frames += 1;
            }
            if pkt.discontinuity && self.fade_in_remaining == 0 {
                self.fade_in_remaining = self.frame_samples_per_ch / 2;
            }
            self.apply_fade_in();
            // 诊断落盘：解码后（含 PLC）PCM（默认关闭，见 diag_dump）。
            self.diag_decoded.write_frame(&self.decode_scratch);
            self.pcm.extend(self.decode_scratch.iter().copied());
            self.expected = Some(expected + 1);
        }
    }

    /// 对刚解码 PCM 做 5ms 线性淡入（不连续/大缺口/流重开后防拼接爆音）。
    fn apply_fade_in(&mut self) {
        if self.fade_in_remaining == 0 {
            return;
        }
        let total = self.frame_samples_per_ch / 2;
        let frames = self.decode_scratch.len() / self.channels;
        for frame in 0..frames {
            if self.fade_in_remaining == 0 {
                break;
            }
            let done = total.saturating_sub(self.fade_in_remaining);
            let gain = (done + 1) as f32 / (total + 1) as f32;
            for c in 0..self.channels {
                self.decode_scratch[frame * self.channels + c] *= gain;
            }
            self.fade_in_remaining -= 1;
        }
    }

    fn cap_pcm(&mut self) {
        let max_samples = MAX_PCM_FRAMES * self.channels;
        if self.pcm.len() > max_samples {
            let drop = self.pcm.len() - max_samples / 2;
            self.pcm.drain(..drop);
        }
    }

    /// 弹出最多 dst.len() 个交错样本，返回实际帧数（每声道）。
    pub fn pop_pcm(&mut self, dst: &mut [f32]) -> usize {
        let frames = (dst.len() / self.channels).min(self.buffered_pcm_frames());
        for slot in dst.iter_mut().take(frames * self.channels) {
            *slot = self.pcm.pop_front().unwrap_or(0.0);
        }
        frames
    }
}
