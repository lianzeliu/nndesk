//! 接收端抗抖动：WebRTC NetEq（`neteq` crate，纯 Rust 逐行移植、
//! 与 C++ 逐样本对齐验证）+ 自有 Opus 解码器适配层。
//!
//! 决策模型（每 10ms tick）：Normal / Accelerate / PreemptiveExpand /
//! Expand(PLC) / Merge，由相对延迟直方图（95 分位、指数遗忘）自适应
//! 目标水位驱动，最低目标 120ms、上限 600ms。时钟差不靠连续变比率
//! 或周期删帧吸收：水位高于目标时才偶发 Accelerate（相关性对齐的
//! WSOLA 整段压缩、重叠相加拼接），水位过低时 PreemptiveExpand
//! 拉长，丢包 Expand 做音高同步 PLC，恢复 Merge 对齐拼接。
//! 与旧 WSOLA 的本质差异：旧实现为追踪时钟差每约半秒强制删一个
//! 音高周期，音乐多声部拼接相位无法同时对齐而爆音；NetEq 只在
//! 水位偏离目标时触发、触发频率随偏离量自适应（+500ppm 时 90 秒
//! 仅约 3 次），且拼接点由互相关搜索对齐后交叉淡化，仿真多音
//! 信号最大步进等于自然步进。sinc 连续变比率方案因水位阶跃时
//! 斜率估计过冲（backlog 突发灌入后 drift 冲到约 1900ppm 再硬裁
//! 211ms）已淘汰。
//!
//! 发送端定速与采集看门狗不变；本模块只替换接收端。诊断字段保留
//! 原语义映射：buffered=NetEq 当前缓冲水位，target=直方图目标，
//! trims=Accelerate 次数/移除帧数，underruns=延迟包中断事件，
//! drift=暖机后累计（移除-插入）帧率折算 ppm，plc=Expand
//! 隐藏的 10ms 帧数。解码后 PCM（NetEq 之前）可由
//! `NNDESK_AUDIO_DUMP_WAV` 落盘诊断，见 `audio_dump`。
//!
//! @author kongweiguang

use std::collections::VecDeque;
use std::sync::Arc;

use neteq::api::audio_decoder::{AudioDecoder, AudioDecoderFactory, SpeechType};
use neteq::{AudioFrame, Config, NetEq, Operation, RtpHeader, RtpPacketInfo, SdpAudioFormat};
use nndesk_application::AppError;

use super::audio_dump::{
    DumpKind, LevelMeter, SharedAudioDump, SharedLevelMeter, audio_dump_from_env, dump_decoded_pcm,
};

/// 最低目标水位（120 ms）：NetEq `min_delay_ms`，局域网稳态水位下限。
/// 实测 80ms 时稳态水位约 110ms 长期高于目标，Accelerate 几乎每
/// tick 被触发（每 5 秒数百次、实际移除仅数 ms，余为 NoStretch
/// 空转拼接）；抬到 120ms 让目标贴近自然水位，Accelerate 只在
/// 真积压时触发，代价固定多约 40ms 延迟，仍远低于深缓冲方案。
pub const DEFAULT_PREBUFFER_MS: usize = 120;
/// 目标水位上限（600 ms）：NetEq `max_delay_ms`，广域网抖动升档封顶。
pub const DEFAULT_MAX_BUFFER_MS: usize = 600;
/// 兼容保留：旧硬裁剪回落目标。NetEq 无硬裁剪，Accelerate 渐进回落
/// 到直方图目标，此常量仅为对外 API 形态不变而保留。
pub const DEFAULT_TRIM_TARGET_MS: usize = 120;
/// 兼容保留：旧 5ms 交叉淡化窗口。NetEq 时间伸缩/Expand/Merge 内部
/// 自带相关性对齐与重叠相加淡化，此常量仅为对外 API 形态保留。
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// 兼容保留：旧欠载恢复起播水位。NetEq 无起播门控，首包到达即按
/// 决策逻辑出声，此常量仅为对外 API 形态保留。
pub const DEFAULT_RESUME_PREBUFFER_MS: usize = 48;
/// NetEq 决策 tick（10 ms）：`get_audio` 每次产出 10ms。
const TICK_MS: usize = 10;
/// 序号不连续判定阈值（包）：间隔超过约 1 秒或大幅倒退视为重连/
/// 新会话，flush 后重新锚定虚拟序号与时间戳，不让 NetEq 对秒级
/// 缺口做 Expand 拉长。
const SEQ_DISCONTINUITY_PACKETS: i32 = 50;
/// drift 诊断暖机时长（秒）：暖机后以累计时间伸缩净移除帧率
/// 折算 ppm。Accelerate 是突发式移除（攒够水位偏离才触发），
/// 短窗口估计会混叠出数倍于真时钟差的尖峰，累计估计才收敛。
const DRIFT_WARMUP_SEC: u64 = 10;
/// 注册给 NetEq 的 payload type（内部虚拟 RTP，无线上含义）。
const PAYLOAD_TYPE: u8 = 111;
/// 虚拟 RTP SSRC（内部标识，无线上含义）。
const SSRC: u32 = 0x4e4e_4445;

/// 供抖动缓冲驱动的解码策略接口（真 Opus 及测试解码器）。
/// NetEq 在 `get_audio` 内部同步解码并持有解码器，故实现须 `Send`
/// 且所有权移入抖动缓冲；FEC/PLC 方法保留接口形态，当前编码端
/// FEC 关闭、PLC 由 NetEq Expand 承担，适配层不调用这两者。
pub trait JitterPacketDecoder: Send {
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

/// 抖动缓冲运行统计（诊断日志与测试断言），字段语义映射见模块头。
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
    /// 暖机后累计时间伸缩净移除率折算的时钟差（ppm，正=生产快）。
    pub drift_adjust_ppm: i32,
    /// 当前直方图自适应目标水位（ms），下限 120、上限 600。
    pub target_buffer_ms: usize,
    /// 解码后 PCM 窗口峰值（千分比满幅，1000=满幅）：自上次
    /// `stats()` 调用以来最大值，取后清零。缓冲计数完美仍爆音时
    /// 峰值贴满/削波多即源头 PCM 本身已坏。
    pub decoded_peak_milli: u32,
    /// 解码后 PCM 窗口削波样本数（|样本|>=0.999），取后清零。
    pub decoded_clip_samples: u64,
}

/// 把自有 f32 解码器适配为 NetEq 的 i16 `AudioDecoder`：载荷首字节
/// 是入队时附加的帧长毫秒数（NetEq 需在解码前知道包时长），解码
/// 后先落盘诊断 PCM 再量化为 i16 交 NetEq。取舍：NetEq 内部全程
/// i16 定点（与 C++ 一致），16bit 量化对 128kbps Opus 无可闻损失，
/// 换来决策/伸缩/PLC 的成熟实现。
struct NetEqDecoderAdapter {
    inner: Box<dyn JitterPacketDecoder>,
    sample_rate: u32,
    channels: usize,
    dump: SharedAudioDump,
    level: SharedLevelMeter,
    scratch: Vec<f32>,
}

impl AudioDecoder for NetEqDecoderAdapter {
    /// 解码一包：剥帧长前缀、调自有解码器、落盘、f32 量化 i16，
    /// 长度与声明帧长不符时补零/截断，错误返回 -1 让 NetEq 隐藏。
    fn decode_internal(
        &mut self,
        encoded: &[u8],
        _sample_rate_hz: i32,
        decoded: &mut [i16],
        speech_type: &mut SpeechType,
    ) -> i32 {
        let Some((&frame_ms, payload)) = encoded.split_first() else {
            return -1;
        };
        self.scratch.clear();
        if self
            .inner
            .decode_packet(payload, &mut self.scratch)
            .is_err()
        {
            return -1;
        }
        dump_decoded_pcm(&self.dump, &self.scratch);
        self.level.observe(&self.scratch);
        let want_frames = self.sample_rate as usize * usize::from(frame_ms) / 1000;
        let want = want_frames * self.channels;
        let n = want.min(decoded.len());
        for (out, &sample) in decoded[..n]
            .iter_mut()
            .zip(self.scratch.iter().chain(std::iter::repeat(&0.0)))
        {
            *out = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        }
        *speech_type = SpeechType::Speech;
        n as i32
    }

    /// 解码器复位：自有解码器无复位接口，Opus 状态跨 flush 延续，
    /// CELT 帧间依赖弱，重连后首帧至多轻微音色过渡。
    fn reset(&mut self) {}

    /// 包时长（每声道样本数）：由载荷首字节帧长毫秒数换算。
    fn packet_duration(&self, encoded: &[u8]) -> i32 {
        match encoded.first() {
            Some(&frame_ms) => (self.sample_rate as usize * usize::from(frame_ms) / 1000) as i32,
            None => -1,
        }
    }

    /// 输出采样率（Hz）。
    fn sample_rate_hz(&self) -> i32 {
        self.sample_rate as i32
    }

    /// 输出声道数。
    fn channels(&self) -> usize {
        self.channels
    }
}

/// NetEq 解码器工厂：只产出一个适配解码器实例（所有权一次性移交，
/// NetEq 内部按 payload type 缓存，重复索取返回 `None`）。
struct NetEqDecoderFactory {
    pending: std::sync::Mutex<Option<Box<dyn JitterPacketDecoder>>>,
    sample_rate: u32,
    channels: usize,
    dump: SharedAudioDump,
    level: SharedLevelMeter,
}

impl AudioDecoderFactory for NetEqDecoderFactory {
    /// 首次索取时把自有解码器包装成 NetEq 解码器交出。
    fn make_decoder(&self, _format: &SdpAudioFormat) -> Option<Box<dyn AudioDecoder>> {
        let inner = self.pending.lock().ok()?.take()?;
        Some(Box::new(NetEqDecoderAdapter {
            inner,
            sample_rate: self.sample_rate,
            channels: self.channels,
            dump: Arc::clone(&self.dump),
            level: Arc::clone(&self.level),
            scratch: Vec::new(),
        }))
    }
}

/// NetEq 接收端：虚拟 RTP 序号/时间戳映射 + 10ms tick 拉取 FIFO。
/// 对外形态与旧 sinc 版一致（push/pop/stats/buffered），仅解码器
/// 所有权在构造时移入（NetEq 在 get_audio 内同步解码的要求）。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    fade_frames: usize,
    neteq: NetEq,
    frame: AudioFrame,
    /// 10ms tick 产出与声卡任意拉取粒度之间的 FIFO（交错 f32）。
    fifo: VecDeque<f32>,
    /// 是否已收到首包：首包前 pop 只填零，不驱动 NetEq 决策，
    /// 避免播放器预创建期间空转 Expand 污染中断统计。
    started: bool,
    /// 上一包原始序号与虚拟序号/时间戳锚点（重连重锚定用）。
    last_raw_seq: Option<u32>,
    virtual_seq: u32,
    virtual_timestamp: u32,
    max_virtual_seq: Option<u32>,
    received_packets: u64,
    reordered_packets: u64,
    gap_skipped_packets: u64,
    /// Accelerate/FastAccelerate tick 数（trim 事件语义映射）。
    trim_events: u64,
    /// 累计输出帧数与 drift 窗口快照（输出/移除/插入）。
    output_frames: u64,
    drift_snapshot: (u64, u64, u64),
    drift_ppm: i32,
    /// 解码后电平表（与适配解码器共享，stats 时快照清零）。
    level: SharedLevelMeter,
    /// NetEq 输出诊断落盘（与解码前落盘对照定位拼接爆音）。
    out_dump: SharedAudioDump,
    /// NetEq tick 输出 f32 暂存（落盘与 FIFO 共用，避免逐样本分配）。
    tick_scratch: Vec<f32>,
}

impl AdaptiveJitterBuffer {
    /// 按采样率、声道与解码器创建 NetEq 接收端（目标下限 120ms）。
    pub fn new(sample_rate: u32, channels: usize, decoder: Box<dyn JitterPacketDecoder>) -> Self {
        Self::with_watermarks(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_MAX_BUFFER_MS,
            DEFAULT_TRIM_TARGET_MS,
            decoder,
        )
    }

    /// 按自定义水位创建（单测可调参）：`prebuffer_ms` 映射 NetEq
    /// 最低目标，`max_buffer_ms` 映射目标上限，`trim_target_ms`
    /// 为兼容保留参数（NetEq 无硬裁剪回落点）。
    pub fn with_watermarks(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        max_buffer_ms: usize,
        trim_target_ms: usize,
        decoder: Box<dyn JitterPacketDecoder>,
    ) -> Self {
        let sr = sample_rate.max(8_000);
        let ch = channels.max(1);
        let _ = trim_target_ms;
        let dump = audio_dump_from_env(sr, ch, DumpKind::Decoded);
        let out_dump = audio_dump_from_env(sr, ch, DumpKind::Output);
        let level: SharedLevelMeter = Arc::new(LevelMeter::new());
        let factory = NetEqDecoderFactory {
            pending: std::sync::Mutex::new(Some(decoder)),
            sample_rate: sr,
            channels: ch,
            dump,
            level: Arc::clone(&level),
        };
        let config = Config {
            sample_rate_hz: sr as i32,
            max_packets_in_buffer: 200,
            max_delay_ms: max_buffer_ms as i32,
            min_delay_ms: prebuffer_ms as i32,
            ..Config::default()
        };
        let mut neteq = NetEq::builder(config)
            .decoder_factory(Arc::new(factory))
            .build();
        // SDP 形态固定 opus/48000/2（时间戳时钟 48kHz 不缩放），
        // 实际声道由适配解码器 channels() 报告，工厂不看格式。
        let _ = neteq.register_payload_type(
            i32::from(PAYLOAD_TYPE),
            &SdpAudioFormat::new("opus", 48_000, 2),
        );
        Self {
            sample_rate: sr,
            channels: ch,
            fade_frames: ((sr as usize * DECLICK_CROSSFADE_MS) / 1000).max(1),
            neteq,
            frame: AudioFrame::new(),
            fifo: VecDeque::new(),
            started: false,
            last_raw_seq: None,
            virtual_seq: 0,
            virtual_timestamp: 0,
            max_virtual_seq: None,
            received_packets: 0,
            reordered_packets: 0,
            gap_skipped_packets: 0,
            trim_events: 0,
            output_frames: 0,
            drift_snapshot: (0, 0, 0),
            drift_ppm: 0,
            level,
            out_dump,
            tick_scratch: Vec::new(),
        }
    }

    /// 返回累计统计快照（NetEq lifetime 与本地计数合并映射）；
    /// 解码电平为自上次调用以来的窗口峰值/削波数，取后清零。
    pub fn stats(&self) -> JitterBufferStats {
        let lifetime = self.neteq.lifetime_statistics();
        let (peak, clip_samples, _total) = self.level.snapshot_and_reset();
        let tick_frames = (self.sample_rate as u64 * TICK_MS as u64 / 1000).max(1);
        JitterBufferStats {
            received_packets: self.received_packets,
            reordered_packets: self.reordered_packets,
            late_dropped_packets: lifetime.packets_discarded,
            fec_recovered_frames: 0,
            plc_concealed_frames: lifetime.concealed_samples / tick_frames,
            underrun_events: lifetime.delayed_packet_outage_events,
            overrun_trim_events: self.trim_events,
            overrun_trim_dropped_frames: lifetime.removed_samples_for_acceleration,
            gap_skipped_packets: self.gap_skipped_packets,
            drift_adjust_ppm: self.drift_ppm,
            target_buffer_ms: self.neteq.target_delay_ms().max(0) as usize,
            decoded_peak_milli: (peak * 1000.0).round() as u32,
            decoded_clip_samples: clip_samples,
        }
    }

    /// 返回兼容保留的 5ms 淡化窗口每声道帧数（48kHz 下 240）。
    pub const fn declick_fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 返回当前缓冲水位每声道帧数（NetEq 缓冲 + 拉取 FIFO）。
    pub fn buffered_pcm_frames(&self) -> usize {
        let neteq_ms = self
            .neteq
            .current_network_statistics()
            .current_buffer_size_ms as usize;
        neteq_ms * self.sample_rate as usize / 1000 + self.fifo.len() / self.channels
    }

    /// 推入一包网络音频帧：映射虚拟 RTP 序号/时间戳后交 NetEq
    /// 包缓冲重排；序号大幅跳变（重连/长断流）先 flush 再重锚定，
    /// 缺口不做秒级 Expand。载荷前附加帧长字节供解码器报时长。
    pub fn push_packet(&mut self, seq: u32, frame_ms: u8, payload: &[u8]) -> Result<(), AppError> {
        if payload.is_empty() {
            return Ok(());
        }
        self.received_packets += 1;
        let frame_ms = frame_ms.max(5);
        let frame_samples = self.sample_rate * u32::from(frame_ms) / 1000;
        match self.last_raw_seq {
            None => {
                self.virtual_seq = seq;
                self.virtual_timestamp = seq.wrapping_mul(frame_samples);
            }
            Some(last_raw) => {
                let delta = seq.wrapping_sub(last_raw) as i32;
                if !(-SEQ_DISCONTINUITY_PACKETS..=SEQ_DISCONTINUITY_PACKETS).contains(&delta) {
                    // 重连/新会话/长断流：清缓冲，虚拟序号与时间戳
                    // 紧接上一包延续，NetEq 视为无缝新流。
                    if delta > 0 {
                        self.gap_skipped_packets += (delta - 1) as u64;
                    }
                    self.neteq.flush_buffers();
                    self.fifo.clear();
                    self.virtual_seq = self.virtual_seq.wrapping_add(1);
                    self.virtual_timestamp = self.virtual_timestamp.wrapping_add(frame_samples);
                    self.max_virtual_seq = None;
                } else {
                    self.virtual_seq = self.virtual_seq.wrapping_add(delta as u32);
                    self.virtual_timestamp = self
                        .virtual_timestamp
                        .wrapping_add((delta as u32).wrapping_mul(frame_samples));
                }
            }
        }
        self.last_raw_seq = Some(seq);
        if let Some(max_seq) = self.max_virtual_seq
            && (self.virtual_seq.wrapping_sub(max_seq) as i32) < 0
        {
            self.reordered_packets += 1;
        }
        if self
            .max_virtual_seq
            .is_none_or(|max_seq| (self.virtual_seq.wrapping_sub(max_seq) as i32) > 0)
        {
            self.max_virtual_seq = Some(self.virtual_seq);
        }
        let header = RtpHeader {
            marker_bit: false,
            payload_type: PAYLOAD_TYPE,
            sequence_number: (self.virtual_seq & 0xffff) as u16,
            timestamp: self.virtual_timestamp,
            ssrc: SSRC,
        };
        let mut framed = Vec::with_capacity(payload.len() + 1);
        framed.push(frame_ms);
        framed.extend_from_slice(payload);
        let info = RtpPacketInfo::new(&header, None);
        // insert 失败（重复/过晚包）由 NetEq 内部计数丢弃，不向上报错。
        let _ = self.neteq.insert_packet(&header, &framed, info);
        self.started = true;
        Ok(())
    }

    /// 弹出交错样本填充 `dst`：按 10ms tick 驱动 NetEq 决策
    /// （Normal/Accelerate/PreemptiveExpand/Expand/Merge），
    /// FIFO 吸收声卡拉取粒度与 tick 的差异；首包前填零。
    pub fn pop_samples(&mut self, dst: &mut [f32]) -> Result<(), AppError> {
        if dst.is_empty() {
            return Ok(());
        }
        let requested = dst.len() / self.channels * self.channels;
        if !self.started {
            dst.fill(0.0);
            return Ok(());
        }
        while self.fifo.len() < requested {
            self.neteq
                .get_audio(&mut self.frame, None)
                .map_err(|err| AppError::Media(format!("NetEq get_audio 失败：{err}")))?;
            match self.neteq.last_operation() {
                Operation::Accelerate | Operation::FastAccelerate => {
                    self.trim_events += 1;
                }
                _ => {}
            }
            let tick_frames = self.frame.samples_per_channel;
            if tick_frames == 0 {
                break;
            }
            self.output_frames += tick_frames as u64;
            self.tick_scratch.clear();
            self.tick_scratch
                .extend(self.frame.data().iter().map(|&s| f32::from(s) / 32768.0));
            // NetEq 后落盘：与解码前录音对照，爆音只在出盘出现即
            // 时间伸缩/拼接问题，两盘都有即采集/编码侧问题。
            dump_decoded_pcm(&self.out_dump, &self.tick_scratch);
            self.fifo.extend(self.tick_scratch.iter().copied());
            // 声道数与预期不符时（理论不发生）补齐/截断到 tick 帧长。
            let want = tick_frames * self.channels;
            let have = self.frame.data().len();
            if have < want {
                self.fifo.extend(std::iter::repeat_n(0.0, want - have));
            }
        }
        for slot in &mut dst[..requested] {
            *slot = self.fifo.pop_front().unwrap_or(0.0);
        }
        for slot in &mut dst[requested..] {
            *slot = 0.0;
        }
        self.update_drift_estimate();
        Ok(())
    }

    /// 更新 drift 诊断：暖机 10 秒（避开初始水位回落）后，用累计
    /// 时间伸缩净移除（Accelerate 移除 - PreemptiveExpand 插入）
    /// 帧率折算 ppm。这是观测映射而非控制量，NetEq 本身不估计
    /// 时钟差；累计口径对突发式移除不混叠、向真时钟差收敛。
    fn update_drift_estimate(&mut self) {
        let warmup_frames = u64::from(self.sample_rate) * DRIFT_WARMUP_SEC;
        if self.output_frames < warmup_frames {
            return;
        }
        let lifetime = self.neteq.lifetime_statistics();
        if self.drift_snapshot.0 == 0 {
            self.drift_snapshot = (
                self.output_frames,
                lifetime.removed_samples_for_acceleration,
                lifetime.inserted_samples_for_deceleration,
            );
            return;
        }
        let (snap_out, snap_removed, snap_inserted) = self.drift_snapshot;
        let out_delta = (self.output_frames - snap_out) as f64;
        let net_removed = (lifetime.removed_samples_for_acceleration as f64 - snap_removed as f64)
            - (lifetime.inserted_samples_for_deceleration as f64 - snap_inserted as f64);
        if out_delta > 0.0 {
            self.drift_ppm = (net_removed / out_delta * 1_000_000.0).round() as i32;
        }
    }
}
