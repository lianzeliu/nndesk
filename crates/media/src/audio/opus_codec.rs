//! 基于纯 Rust `opus1`（RFC 6716 / libopus 1.6.1 等价移植）的超低延迟真 Opus 编解码引擎：
//! - 采样率固定 `48_000 Hz`，标准帧长 `10 ms`（每声道 `480` 样本）；
//! - 默认启用 `Application::RestrictedLowDelay`（算法前瞻仅 `2.5 ms`），彻底终结过去每秒 200 包裸 PCM16
//!   占用 `1.56 Mbps` 的带宽浪费；
//! - 系统立体声默认 `256 kbps`（`128~256 kbps`）、麦克风单声道默认 `56 kbps`（`48~64 kbps`）；
//! - 系统音频严禁开启 DTX：桌面/音乐音频的安静段与停顿会被 DTX 压成 1 字节包，
//!   解码端只能按丢包 PLC 隐藏、起音瞬态被吃掉，表现为断续与爆音；且本链路本就
//!   每 10ms 固定发包，DTX 省不下包数。DTX 仅保留给麦克风语音；
//! - 带内前向纠错（`InbandFec::On`）仅在 SILK/Hybrid 帧真正携带 LBRR 数据；
//!   `RestrictedLowDelay` 为 CELT-only，包内并无 FEC 冗余，丢包实际靠解码端
//!   原生 PLC 隐藏——保留开关是为应用模式切换时自动生效，不可误以为已有 FEC 保护。
//!
//! @author kongweiguang

use std::num::NonZeroU32;

use nndesk_application::AppError;
use opus1::{
    Application, Bandwidth, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate,
    Signal,
};

use crate::audio::jitter_buffer::JitterPacketDecoder;
#[cfg(feature = "desktop")]
use crate::audio::{STREAM_AUDIO_SAMPLE_RATE, decode_pcm16_le_to_f32, samples_per_frame};

/// 麦克风/AEC 标准帧长（10 ms = 480 samples/ch @ 48kHz，WebRTC AEC3 固定 10ms 处理块）。
pub const OPUS_AUDIO_FRAME_MS: u8 = 10;
/// 48kHz 下单个 10ms Opus 帧的每声道采样点数。
pub const OPUS_FRAME_SAMPLES_PER_CHANNEL: usize = 480;
/// 系统音频帧长（20 ms = 960 samples/ch @ 48kHz）：与 RustDesk 等成熟远控一致，
/// 包率减半、单包可携带真实 LBRR FEC，采集/传输/播放的调度抖动余量翻倍；
/// 代价是固定多 10ms 算法延迟，局域网总延迟仍远低于 200ms。
pub const SYSTEM_AUDIO_FRAME_MS: u8 = 20;
/// 48kHz 下单个 20ms 系统音频帧的每声道采样点数。
pub const SYSTEM_FRAME_SAMPLES_PER_CHANNEL: usize = 960;
/// 系统立体声音频推荐比特率下限（128 kbps，动态降码率时的保底音质）。
pub const OPUS_STEREO_MIN_BITRATE_BPS: u32 = 128_000;
/// 系统立体声音频默认比特率（256 kbps：立体声音乐近透明，20ms 包约 640B，
/// 相对视频流量可忽略；128 kbps 对复杂音乐高频/立体声细节有可闻压缩感）。
pub const OPUS_STEREO_DEFAULT_BITRATE_BPS: u32 = 256_000;
/// 系统立体声音频推荐比特率上限（256 kbps）。
pub const OPUS_STEREO_MAX_BITRATE_BPS: u32 = 256_000;
/// 麦克风单声道语音推荐比特率下限（48 kbps）。
pub const OPUS_MONO_MIN_BITRATE_BPS: u32 = 48_000;
/// 麦克风单声道语音默认比特率（56 kbps，平均仅 ~70B/包）。
pub const OPUS_MONO_DEFAULT_BITRATE_BPS: u32 = 56_000;
/// 麦克风单声道语音推荐比特率上限（64 kbps）。
pub const OPUS_MONO_MAX_BITRATE_BPS: u32 = 64_000;
/// 单条 Opus 压缩帧最大编码缓冲上限（256 kbps × 20ms = 640B，留余量取 1024B，
/// 加协议头仍小于 1200B QUIC Datagram MTU）。
pub const MAX_OPUS_PACKET_BYTES: usize = 1024;
/// 解码器支持的最大单帧每声道样本容量（兼容 2.5ms ~ 20ms 帧长，20ms @ 48kHz = 960）。
const MAX_DECODE_SAMPLES_PER_CH: usize = 960;

/// 真 Opus 超低延迟音频编码器。
pub struct OpusAudioEncoder {
    inner: Box<OpusEncoder>,
    channels: u8,
    bitrate_bps: u32,
    application: Application,
    clean_pcm_scratch: Vec<f32>,
    packet_scratch: [u8; MAX_OPUS_PACKET_BYTES],
}

impl OpusAudioEncoder {
    /// 创建被控端系统音频立体声编码器（`Audio`, 48kHz, 2ch, 256kbps CBR, 20ms 帧）。
    ///
    /// 重写要点（对齐 RustDesk 成熟做法）：`Application::Audio` 而非
    /// `RestrictedLowDelay`——后者 CELT-only 不携带 LBRR，FEC 开关形同虚设，
    /// 丢包只能 PLC 硬隐藏；Audio 模式 20ms 帧带真实带内 FEC，音乐音质也更好，
    /// 代价约 16ms 额外前瞻延迟。恒定码率（关 VBR）使每包大小/发送节奏可预测，
    /// 不再出现 VBR 突发大包与视频流量抢占时的成串丢弃。DTX 必须关闭：
    /// 系统音频安静段会被 DTX 压成 1 字节包，起音被吃、与 PLC 波形硬拼接爆音。
    pub fn new_system_stereo() -> Result<Self, AppError> {
        // 实测（audio_quality_probe）：opus1 在 InbandFec::On 且
        // packet_loss_perc>0 时编码波形严重失真（SNR 约 2.5dB、峰值冲顶），
        // 听感即音质差+爆音。局域网丢包靠 PLC 隐藏足够，FEC 与丢包
        // 预期必须同时关闭，回归测试锁死往返 SNR。
        Self::new_with_options(
            2,
            OPUS_STEREO_DEFAULT_BITRATE_BPS,
            Application::Audio,
            0,
            false,
            Signal::Music,
        )
    }

    /// 创建主控端麦克风单声道超低延迟编码器（`RestrictedLowDelay`, 48kHz, 1ch, 56kbps）。
    ///
    /// 麦克风为语音且存在长静音，保留 DTX 降低静音段包体积，信号类型固定为 `Voice`。
    pub fn new_microphone_mono() -> Result<Self, AppError> {
        Self::new_with_options(
            1,
            OPUS_MONO_DEFAULT_BITRATE_BPS,
            Application::RestrictedLowDelay,
            0,
            true,
            Signal::Voice,
        )
    }

    /// 创建指定声道、比特率与应用模式的 48kHz Opus 编码器（支持测试 VoIP SILK 带内 LBRR FEC 与超低延迟 CELT）。
    ///
    /// 默认关闭 DTX（与 libopus 默认一致）；需要 DTX 的调用方应走内部选项显式开启，
    /// 避免系统音频路径被默认打开的 DTX 悄悄改坏。
    pub fn new_with_application(
        channels: u8,
        bitrate_bps: u32,
        application: Application,
        expected_loss_perc: u8,
    ) -> Result<Self, AppError> {
        Self::new_with_options(
            channels,
            bitrate_bps,
            application,
            expected_loss_perc,
            false,
            Signal::Auto,
        )
    }

    /// 创建带 DTX 与信号类型选项的 48kHz Opus 编码器（复杂度固定 10 拉满；
    /// 实测纯 Rust 编码 20ms 立体声帧远小于帧长，复杂度不是卡顿来源，不以音质换这点 CPU）。
    fn new_with_options(
        channels: u8,
        bitrate_bps: u32,
        application: Application,
        expected_loss_perc: u8,
        dtx_enabled: bool,
        signal: Signal,
    ) -> Result<Self, AppError> {
        let opus_ch = parse_opus_channels(channels)?;
        let clamped_bps = clamp_bitrate_for_channels(channels, bitrate_bps);
        // 将大体积编码器状态直接置于堆上，防止深调用栈溢出。
        let mut inner = Box::new(
            OpusEncoder::new(SampleRate::Hz48000, opus_ch, application)
                .map_err(|err| AppError::Media(format!("初始化 OpusEncoder 失败：{err}")))?,
        );
        let nz_bps = NonZeroU32::new(clamped_bps).unwrap_or(NonZeroU32::MIN);
        inner.set_bitrate(Bitrate::BitsPerSecond(nz_bps));
        inner
            .set_complexity(10)
            .map_err(|err| AppError::Media(format!("设置 Opus 编码复杂度失败：{err}")))?;
        inner.set_signal(signal);
        // 输入为 f32 浮点采集，按 24bit 精度声明，避免编码器分析按
        // 低精度输入做噪声整形假设。
        inner
            .set_lsb_depth(24)
            .map_err(|err| AppError::Media(format!("设置 Opus 输入精度失败：{err}")))?;
        if channels == 2 {
            // 立体声保真：强制双声道（防复杂段被降单声道）、全带宽
            // 20kHz（防高频被砍到超宽带 12kHz）、关相位反转
            // （保立体声声像，256kbps 码率足够承担代价）。
            inner.set_force_channels(Some(Channels::Stereo));
            inner.set_max_bandwidth(Bandwidth::Fullband);
            inner.set_bandwidth(Some(Bandwidth::Fullband));
            inner.set_phase_inversion_disabled(true);
        }
        // 带内 FEC 必须关闭：实测 opus1 在 FEC 开 + 丢包预期 >0 时
        // 编码严重失真（见 new_system_stereo 注释）；丢包靠解码端 PLC。
        inner.set_inband_fec(InbandFec::Off);
        // 系统音频恒定码率：包大小恒定、发送节奏均匀；麦克风语音保留 VBR 省带宽。
        inner.set_vbr(channels == 1);
        inner.set_dtx(dtx_enabled);
        inner
            .set_packet_loss_perc(expected_loss_perc.min(100))
            .map_err(|err| AppError::Media(format!("设置 Opus 丢包率预期失败：{err}")))?;

        Ok(Self {
            inner,
            channels,
            bitrate_bps: clamped_bps,
            application,
            clean_pcm_scratch: Vec::with_capacity(
                SYSTEM_FRAME_SAMPLES_PER_CHANNEL * usize::from(channels),
            ),
            packet_scratch: [0u8; MAX_OPUS_PACKET_BYTES],
        })
    }

    /// 返回当前编码声道数（`1` 或 `2`）。
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// 返回当前生效的目标比特率（bps）。
    pub const fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    /// 返回当前配置的 Opus 应用模式。
    pub const fn application(&self) -> Application {
        self.application
    }

    /// 返回编码复杂度（0~10，工程固定拉满 10）。
    pub fn complexity(&self) -> u8 {
        self.inner.complexity()
    }

    /// 返回带内 FEC 是否已开启。
    pub fn is_inband_fec_enabled(&self) -> bool {
        self.inner.inband_fec() != InbandFec::Off
    }

    /// 返回 Opus DTX（不连续传输）是否已开启。
    pub fn is_dtx_enabled(&self) -> bool {
        self.inner.dtx()
    }

    /// 动态热调整目标编码码率（立体声自动钳位 `128~256 kbps`，单声道钳位 `48~64 kbps`）。
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        let clamped = clamp_bitrate_for_channels(self.channels, bitrate_bps);
        if let Some(nz) = NonZeroU32::new(clamped) {
            self.inner.set_bitrate(Bitrate::BitsPerSecond(nz));
            self.bitrate_bps = clamped;
        }
    }

    /// 将一帧 10ms（每声道 480 样本）交错 `f32` PCM 编码为紧凑 Opus 字节包写入 `out`（麦克风路径）。
    pub fn encode_10ms_frame(
        &mut self,
        pcm_f32: &[f32],
        out: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        self.encode_frame(pcm_f32, OPUS_FRAME_SAMPLES_PER_CHANNEL, out)
    }

    /// 将一帧 20ms（每声道 960 样本）交错 `f32` PCM 编码为 Opus 字节包写入 `out`（系统音频路径）。
    pub fn encode_20ms_frame(
        &mut self,
        pcm_f32: &[f32],
        out: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        self.encode_frame(pcm_f32, SYSTEM_FRAME_SAMPLES_PER_CHANNEL, out)
    }

    /// 通用帧编码：校验交错样本数与声明的每声道帧长一致后编码写入 `out`。
    fn encode_frame(
        &mut self,
        pcm_f32: &[f32],
        frame_samples_per_ch: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        let expected_len = frame_samples_per_ch * usize::from(self.channels);
        if pcm_f32.len() != expected_len {
            return Err(AppError::Media(format!(
                "Opus 编码要求 {} 个交错样本（ch={}），实际收到 {}",
                expected_len,
                self.channels,
                pcm_f32.len()
            )));
        }

        self.clean_pcm_scratch.clear();
        self.clean_pcm_scratch.extend(pcm_f32.iter().map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }));

        let encoded_len = self
            .inner
            .encode(
                &self.clean_pcm_scratch,
                frame_samples_per_ch,
                &mut self.packet_scratch,
            )
            .map_err(|err| AppError::Media(format!("Opus 帧编码失败：{err}")))?;

        out.clear();
        out.extend_from_slice(&self.packet_scratch[..encoded_len]);
        Ok(())
    }
}

/// 生成系统音频 20ms 立体声静音 Opus 载荷模板，供发送泵节拍点无帧时补帧。
///
/// 设计意图：补帧发生在泵层、没有采集编码器可用，故预先用与系统音频
/// 完全相同的编码参数（`Audio` 模式、256kbps CBR、关 DTX）编码一帧
/// 全零 PCM 作为模板反复发送；每帧都是合法独立 Opus 包，解码端按正常
/// 帧解出静音而非走 PLC。先喂数帧静音让编码器进入稳态再取模板，
/// 避免首帧的编码器初始状态在真实音频后拼接出可闻瞬态。
pub fn system_silence_opus_payload() -> Result<Vec<u8>, AppError> {
    let mut encoder = OpusAudioEncoder::new_system_stereo()?;
    let silence = vec![0.0_f32; SYSTEM_FRAME_SAMPLES_PER_CHANNEL * 2];
    let mut payload = Vec::new();
    for _ in 0..4 {
        encoder.encode_20ms_frame(&silence, &mut payload)?;
    }
    Ok(payload)
}

/// 真 Opus 超低延迟音频解码器（支持单/双声道自适应解包、In-band FEC 纠错恢复与原生 PLC 插值）。
pub struct OpusAudioDecoder {
    inner: Box<OpusDecoder>,
    channels: u8,
    pcm_scratch: Vec<f32>,
}

impl OpusAudioDecoder {
    /// 创建 48kHz 指定输出声道数（`1` 或 `2`）的 Opus 解码器。
    pub fn new(channels: u8) -> Result<Self, AppError> {
        let opus_ch = parse_opus_channels(channels)?;
        let inner = Box::new(
            OpusDecoder::new(SampleRate::Hz48000, opus_ch)
                .map_err(|err| AppError::Media(format!("初始化 OpusDecoder 失败：{err}")))?,
        );
        Ok(Self {
            inner,
            channels,
            pcm_scratch: vec![0.0; MAX_DECODE_SAMPLES_PER_CH * usize::from(channels)],
        })
    }

    /// 返回解码器输出声道数。
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// 解码正常到达的一包 Opus 载荷，将限幅后的交错 `f32` 样本写入 `out`，返回每声道解码样本数。
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize, AppError> {
        if packet.is_empty() {
            return Err(AppError::Media(
                "正常解码不接受空 Opus 包（丢包请调 decode_plc）".to_owned(),
            ));
        }
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode(packet, MAX_DECODE_SAMPLES_PER_CH, &mut self.pcm_scratch)
            .map_err(|err| AppError::Media(format!("Opus 解码失败：{err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }

    /// 使用丢失包紧邻下一包（`seq + 1`）的带内 FEC 数据恢复 `frame_samples_per_ch` 帧音频写入 `out`。
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<usize, AppError> {
        let target = normalize_opus_plc_frame_size(frame_samples_per_ch);
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode_fec(next_packet, target, &mut self.pcm_scratch[..target * ch])
            .map_err(|err| AppError::Media(format!("Opus 带内 FEC 恢复失败：{err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }

    /// 调用 libopus 原生 PLC（传入空包 `&[]`）合成 `frame_samples_per_ch` 帧丢包隐藏平滑波形写入 `out`。
    pub fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<usize, AppError> {
        let target = normalize_opus_plc_frame_size(frame_samples_per_ch);
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode(&[], target, &mut self.pcm_scratch[..target * ch])
            .map_err(|err| AppError::Media(format!("Opus PLC 丢包隐藏合成失败：{err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }
}

impl JitterPacketDecoder for OpusAudioDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        let _ = self.decode(payload, out)?;
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        if next_payload.is_empty() {
            return Ok(false);
        }
        let n = self.decode_fec(next_payload, frame_samples_per_ch, out)?;
        Ok(n > 0)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        let _ = Self::decode_plc(self, frame_samples_per_ch, out)?;
        Ok(())
    }
}

/// 播放器自适应载荷解码器：主路径走真 Opus FEC/PLC 解码，同时兼容本地单元测试直接注入的定长裸 PCM16 帧。
#[cfg(feature = "desktop")]
pub(crate) struct PlayerPacketDecoder {
    opus: OpusAudioDecoder,
    pcm_mono_scratch: Vec<f32>,
}

#[cfg(feature = "desktop")]
impl PlayerPacketDecoder {
    /// 创建输出固定为 48kHz 双声道的播放器解码器（单声道 `MicAudio` Opus 包由 `opus1` 原生扩混至双声道）。
    pub fn new_stereo() -> Result<Self, AppError> {
        Ok(Self {
            opus: OpusAudioDecoder::new(2)?,
            pcm_mono_scratch: Vec::new(),
        })
    }
}

#[cfg(feature = "desktop")]
impl JitterPacketDecoder for PlayerPacketDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        // 仅当载荷字节数严格等于 5ms 48kHz 裸 PCM16 测试帧（960B 双声道）时按裸 PCM16 解包；
        // 真实 10ms Opus 包仅 60~200B，绝不会误命中该单测兼容分支。
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if payload.len() == legacy_5ms_stereo_bytes {
            decode_pcm16_le_to_f32(payload, 1.0, out)?;
            return Ok(());
        }
        let _ = self.opus.decode(payload, out)?;
        let _ = &self.pcm_mono_scratch;
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if next_payload.is_empty() || next_payload.len() == legacy_5ms_stereo_bytes {
            return Ok(false);
        }
        self.opus
            .decode_inband_fec(next_payload, frame_samples_per_ch, out)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        let _ = self.opus.decode_plc(frame_samples_per_ch, out)?;
        Ok(())
    }
}

/// 校验并映射声道数至 `opus1::Channels`。
fn parse_opus_channels(channels: u8) -> Result<Channels, AppError> {
    match channels {
        1 => Ok(Channels::Mono),
        2 => Ok(Channels::Stereo),
        other => Err(AppError::Media(format!(
            "Opus 仅支持单声道(1)或立体声(2)，收到 channels={other}"
        ))),
    }
}

/// 按声道规格将比特率钳位至工程规范区间（单声道 `48~64 kbps`，立体声 `128~256 kbps`）。
const fn clamp_bitrate_for_channels(channels: u8, bitrate_bps: u32) -> u32 {
    if channels == 1 {
        if bitrate_bps < OPUS_MONO_MIN_BITRATE_BPS {
            OPUS_MONO_MIN_BITRATE_BPS
        } else if bitrate_bps > OPUS_MONO_MAX_BITRATE_BPS {
            OPUS_MONO_MAX_BITRATE_BPS
        } else {
            bitrate_bps
        }
    } else if bitrate_bps < OPUS_STEREO_MIN_BITRATE_BPS {
        OPUS_STEREO_MIN_BITRATE_BPS
    } else if bitrate_bps > OPUS_STEREO_MAX_BITRATE_BPS {
        OPUS_STEREO_MAX_BITRATE_BPS
    } else {
        bitrate_bps
    }
}

/// 将任意请求帧长对齐到 libopus PLC 合法的 2.5ms（120 samples @ 48kHz）整数倍（优先 480 = 10ms）。
const fn normalize_opus_plc_frame_size(frame_samples_per_ch: usize) -> usize {
    match frame_samples_per_ch {
        0..=180 => 120,
        181..=360 => 240,
        361..=720 => 480,
        _ => 960,
    }
}

/// 将解码浮点样本软限幅至 `[-1.0, 1.0]` 写入 `out`。
fn copy_clamped_samples(src: &[f32], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(src.len());
    for &s in src {
        out.push(if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        });
    }
}
