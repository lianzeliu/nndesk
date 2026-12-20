//! 真 Opus 编解码（系统 `Application::Audio` / 语音 `Application::Voip`，DTX 关闭，真带内 FEC + 原生 PLC）
//! 回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::f32::consts::TAU;

use nndesk_media::audio::{
    OPUS_AUDIO_FRAME_MS, OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_MONO_DEFAULT_BITRATE_BPS,
    OPUS_STEREO_DEFAULT_BITRATE_BPS, OPUS_SYSTEM_STEREO_COMPLEXITY, OpusAudioDecoder,
    OpusAudioEncoder, STREAM_AUDIO_SAMPLE_RATE,
};
use opus1::Application;

/// 计算浮点样本切片的均方根幅度（RMS）。
fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

/// 验证真 Opus 立体声（256kbps, `Application::Audio`）与单声道麦克风（56kbps, `Application::Voip`）
/// 在 10ms 帧长下关闭 DTX（防止系统音频/语音尾音被门控切碎）、FEC 策略与正弦波高保真往返解码：
/// 系统立体声 CELT-only 无 LBRR，FEC 必须关闭、预期丢包 0、complexity 7；
/// 麦克风语音 SILK/Hybrid 真带 LBRR，FEC 必须保持开启。
#[test]
fn true_opus_lowdelay_roundtrip_and_bitrate_budget() {
    let mut stereo_enc =
        OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声 Opus 编码器成功");
    let mut stereo_dec = OpusAudioDecoder::new(2).expect("初始化立体声 Opus 解码器成功");
    assert_eq!(stereo_enc.application(), Application::Audio);
    assert_eq!(stereo_enc.bitrate_bps(), OPUS_STEREO_DEFAULT_BITRATE_BPS);
    assert!(
        !stereo_enc.is_inband_fec_enabled(),
        "系统立体声 256kbps CELT-only 无 LBRR，FEC 必须关闭"
    );
    assert_eq!(
        stereo_enc.packet_loss_perc(),
        0,
        "系统立体声预期丢包必须为 0，不得扰动编码决策"
    );
    assert_eq!(
        stereo_enc.complexity(),
        OPUS_SYSTEM_STEREO_COMPLEXITY,
        "系统立体声 complexity 必须为 7（analysis 开启门槛）"
    );
    assert_eq!(OPUS_SYSTEM_STEREO_COMPLEXITY, 7);
    assert!(
        !stereo_enc.is_dtx_enabled(),
        "系统音频必须关闭 DTX 防止音乐/尾音被切碎"
    );
    assert_eq!(OPUS_AUDIO_FRAME_MS, 10);

    let mut mono_enc =
        OpusAudioEncoder::new_microphone_mono().expect("初始化麦克风单声道 Opus 编码器成功");
    let mut mono_dec = OpusAudioDecoder::new(1).expect("初始化单声道 Opus 解码器成功");
    assert_eq!(mono_enc.application(), Application::Voip);
    assert_eq!(mono_enc.bitrate_bps(), OPUS_MONO_DEFAULT_BITRATE_BPS);
    assert!(mono_enc.is_inband_fec_enabled());
    assert!(
        !mono_enc.is_dtx_enabled(),
        "麦克风语音也必须关闭 DTX 防止尾音断续"
    );

    let mut packet = Vec::new();
    let mut decoded = Vec::new();
    let mut total_stereo_bytes = 0usize;
    let mut last_decoded_rms = 0.0_f32;

    // 连续编码 20 帧（200ms）440Hz / 880Hz 双声道正弦波，验证压缩包远小于旧版 1920B 裸 PCM16。
    for frame_idx in 0..20usize {
        let mut pcm_stereo = Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL * 2);
        let mut pcm_mono = Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL);
        for s in 0..OPUS_FRAME_SAMPLES_PER_CHANNEL {
            let t = ((frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL + s) as f32)
                / (STREAM_AUDIO_SAMPLE_RATE as f32);
            let left = (TAU * 440.0 * t).sin() * 0.6;
            let right = (TAU * 880.0 * t).sin() * 0.6;
            pcm_stereo.push(left);
            pcm_stereo.push(right);
            pcm_mono.push(left);
        }

        stereo_enc
            .encode_10ms_frame(&pcm_stereo, &mut packet)
            .expect("立体声 10ms Opus 编码成功");
        // FEC 关闭后为 CELT-only：首帧有编码器启动瞬态（实测约 521B，仍远小于
        // 1200B Datagram MTU 与旧裸 PCM 1920B），稳态帧应约 320B。
        let packet_limit = if frame_idx == 0 { 640 } else { 380 };
        assert!(
            !packet.is_empty() && packet.len() <= packet_limit,
            "10ms @ 256kbps 立体声真 Opus 包长应约 320B（首帧启动瞬态放宽至 640B）且远小于旧裸 PCM（实际 {} 字节）",
            packet.len()
        );
        total_stereo_bytes += packet.len();

        let frames_per_ch = stereo_dec
            .decode(&packet, &mut decoded)
            .expect("立体声 Opus 解码成功");
        assert_eq!(frames_per_ch, OPUS_FRAME_SAMPLES_PER_CHANNEL);
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES_PER_CHANNEL * 2);
        if frame_idx >= 5 {
            last_decoded_rms = compute_rms(&decoded);
        }

        mono_enc
            .encode_10ms_frame(&pcm_mono, &mut packet)
            .expect("单声道 10ms Opus 编码成功");
        assert!(
            !packet.is_empty() && packet.len() < 180,
            "10ms @ 56kbps 单声道真 Opus 包长应处于紧凑区间（实际 {} 字节）",
            packet.len()
        );
        let mono_frames = mono_dec
            .decode(&packet, &mut decoded)
            .expect("单声道 Opus 解码成功");
        assert_eq!(mono_frames, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    }

    assert!(
        last_decoded_rms > 0.30 && last_decoded_rms < 0.55,
        "Opus 往返解码正弦波 RMS 能量应忠实还原（理论 0.6/sqrt(2)≈0.424，实际 {last_decoded_rms}）"
    );
    assert!(
        total_stereo_bytes < 6_800,
        "200ms 立体声真 Opus 总字节数（{total_stereo_bytes} B）相比裸 PCM（38,400 B）256kbps 下仍应降低 82% 以上"
    );
}

/// 验证 Opus 丢包隐藏（PLC）与带内前向纠错（In-band FEC）在丢帧时可生成连续过渡音频而非爆音归零，
/// 且仅当后续包真实携带 LBRR 冗余时才报告 FEC 成功（CELT-only 回退绝不误报）。
#[test]
fn opus_plc_and_inband_fec_conceal_packet_loss_smoothly() {
    let mut enc = OpusAudioEncoder::new_with_application(1, 64_000, Application::Voip, 25)
        .expect("初始化支持 SILK LBRR FEC 的单声道编码器成功");
    let mut dec = OpusAudioDecoder::new(1).expect("初始化解码器成功");

    let mut packets = Vec::with_capacity(12);
    for frame_idx in 0..12usize {
        let pcm: Vec<f32> = (0..OPUS_FRAME_SAMPLES_PER_CHANNEL)
            .map(|i| {
                let t = ((frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL + i) as f32) / 48_000.0;
                (TAU * 320.0 * t).sin() * 0.55
            })
            .collect();
        let mut pkt = Vec::new();
        enc.encode_10ms_frame(&pcm, &mut pkt).expect("编码成功");
        packets.push(pkt);
    }

    let mut out = Vec::new();
    for pkt in &packets[..6] {
        dec.decode(pkt, &mut out).expect("前导帧正常解码");
    }
    let last_good_sample = *out.last().expect("存在样本");

    // 模拟第 6 帧丢失，直接调用原生 PLC 合成 480 样本。
    let plc_len = dec
        .decode_plc(OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("原生 PLC 合成成功");
    assert_eq!(plc_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    let plc_rms = compute_rms(&out);
    assert!(
        plc_rms > 0.15,
        "活跃语音期间单帧丢包 PLC 必须保持连续音高能量而非瞬间静音，实际 RMS={plc_rms}"
    );
    let boundary_jump = (out[0] - last_good_sample).abs();
    assert!(
        boundary_jump < 0.25,
        "Opus 原生 PLC 首样本衔接应平滑无突变，实际跳变={boundary_jump}"
    );

    // 模拟第 8 帧丢失，利用紧邻到达的第 9 帧调用 `decode_fec` 恢复第 8 帧，再正常解码第 9 帧。
    dec.decode(&packets[7], &mut out).expect("解码第 7 帧");
    assert!(
        OpusAudioDecoder::packet_has_inband_fec(&packets[9]),
        "Voip 模式 + 25% 预期丢包下第 9 帧应真实携带 LBRR FEC 冗余"
    );
    let fec_len = dec
        .decode_fec(&packets[9], OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("调用 decode_fec 恢复第 8 帧成功");
    assert_eq!(fec_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    assert!(compute_rms(&out) > 0.10, "FEC/隐藏恢复帧应包含有效语音能量");
    dec.decode(&packets[9], &mut out)
        .expect("随后正常解码第 9 帧成功");

    // 不含 LBRR 的 CELT-only 包调用 decode_fec 必须诚实返回 0（绝不静默退化为 PLC 冒充 FEC）。
    let mut celt_enc = OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声编码器");
    let pcm = vec![0.2_f32; OPUS_FRAME_SAMPLES_PER_CHANNEL * 2];
    let mut celt_packet = Vec::new();
    celt_enc
        .encode_10ms_frame(&pcm, &mut celt_packet)
        .expect("编码系统音频帧成功");
    if !OpusAudioDecoder::packet_has_inband_fec(&celt_packet) {
        let mut celt_dec = OpusAudioDecoder::new(2).expect("初始化立体声解码器");
        let mut fec_out = Vec::new();
        let recovered = celt_dec
            .decode_fec(&celt_packet, OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut fec_out)
            .expect("无 LBRR 时 decode_fec 诚实返回 0");
        assert_eq!(recovered, 0);
        assert!(fec_out.is_empty());
    }
}
