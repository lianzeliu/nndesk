//! 音质回归：系统编码器往返 SNR 与重采样失真量化锁死。
//! 背景：opus1 在 InbandFec::On 且 packet_loss_perc>0 时编码严重失真
//! （实测 SNR 约 2.5dB、峰值冲顶），用户听感音质差+爆音；此测试防复发。
use nndesk_media::audio::{OpusAudioDecoder, OpusAudioEncoder, StatefulResampler};

/// 计算参考与实际信号在给定延迟对齐下的信噪比（dB）。
fn snr_db(reference: &[f32], actual: &[f32], delay: usize) -> f64 {
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    for i in 0..actual.len().saturating_sub(delay) {
        let r = f64::from(reference[i]);
        let a = f64::from(actual[i + delay]);
        sig += r * r;
        err += (r - a) * (r - a);
    }
    10.0 * (sig / err.max(1e-20)).log10()
}

/// 系统立体声编码器 20ms 往返 SNR 必须 >25dB 且峰值不冲顶。
#[test]
fn system_opus_roundtrip_snr_above_25db() {
    let sr = 48_000usize;
    let mut input = Vec::with_capacity(sr * 2 * 2);
    for n in 0..sr * 2 {
        let t = n as f64 / sr as f64;
        let l = 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()
            + 0.25 * (2.0 * std::f64::consts::PI * 5000.0 * t).sin();
        let r = 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * t + 0.7).sin()
            + 0.25 * (2.0 * std::f64::consts::PI * 7000.0 * t).sin();
        input.push(l as f32);
        input.push(r as f32);
    }
    let mut enc = OpusAudioEncoder::new_system_stereo().unwrap();
    let mut dec = OpusAudioDecoder::new(2).unwrap();
    let mut output = Vec::new();
    let mut pkt = Vec::new();
    let mut frame_out = Vec::new();
    for chunk in input.chunks(960 * 2) {
        enc.encode_20ms_frame(chunk, &mut pkt).unwrap();
        dec.decode(&pkt, &mut frame_out).unwrap();
        output.extend_from_slice(&frame_out);
    }
    let mut best = f64::MIN;
    for delay in (0..4000).step_by(2) {
        best = best.max(snr_db(&input, &output, delay));
    }
    let peak_out = output.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        best > 25.0,
        "系统 Opus 往返 SNR 必须 >25dB，实测 {best:.1}dB"
    );
    assert!(peak_out < 0.9, "峰值不得冲顶，实测 {peak_out:.3}");
}

/// 44.1k→48k sinc 重采样 10kHz 正弦 SNR 必须 >60dB。
#[test]
fn sinc_resampler_44k1_to_48k_snr_above_60db() {
    let mut rs = StatefulResampler::new(44_100, 2, 48_000, 2);
    let mut src = Vec::new();
    for n in 0..44_100 {
        let t = n as f64 / 44_100.0;
        let v = (0.7 * (2.0 * std::f64::consts::PI * 10_000.0 * t).sin()) as f32;
        src.push(v);
        src.push(v);
    }
    let mut resampled = Vec::new();
    let mut all = Vec::new();
    for chunk in src.chunks(441 * 2) {
        rs.process(chunk, &mut resampled);
        all.extend_from_slice(&resampled);
    }
    // 跳过起始核延迟段后与理想 48k 正弦比对（延迟约 32 源样本≈35 输出帧）。
    let skip = 100usize;
    let mut reference = Vec::new();
    for n in 0..(all.len() / 2).saturating_sub(skip) {
        let t = (n + skip) as f64 / 48_000.0;
        let v = (0.7 * (2.0 * std::f64::consts::PI * 10_000.0 * t).sin()) as f32;
        reference.push(v);
        reference.push(v);
    }
    let mut best = f64::MIN;
    for delay in 0..200 {
        best = best.max(snr_db(&reference, &all[skip * 2..], delay * 2));
    }
    assert!(best > 60.0, "sinc 重采样 SNR 必须 >60dB，实测 {best:.1}dB");
}

/// 音乐类多音+噪声信号在指定码率下的往返 SNR 与最大包长。
fn music_roundtrip(bitrate_bps: u32) -> (f64, usize) {
    let sr = 48_000usize;
    let mut input = Vec::with_capacity(sr * 2 * 2);
    let mut lcg = 0x1234_5678u32;
    let mut noise = move || {
        lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (lcg >> 9) as f32 / (1u32 << 23) as f32 - 1.0
    };
    for n in 0..sr * 2 {
        let t = n as f64 / sr as f64;
        let env = 0.7 + 0.3 * (2.0 * std::f64::consts::PI * 0.5 * t).sin();
        let mut l = 0.0f64;
        let mut r = 0.0f64;
        for (i, f) in [110.0, 440.0, 1_320.0, 3_500.0, 7_000.0, 12_000.0, 16_000.0]
            .iter()
            .enumerate()
        {
            let amp = 0.16 / (1.0 + i as f64 * 0.35);
            l += amp * (2.0 * std::f64::consts::PI * f * t).sin();
            r += amp * (2.0 * std::f64::consts::PI * f * t + 0.9).sin();
        }
        // 峰值约 0.12 量级（与用户实测电平一致）+ 高频噪声细节。
        input.push((l * env * 0.35) as f32 + noise() * 0.012);
        input.push((r * env * 0.35) as f32 + noise() * 0.012);
    }
    let mut enc = OpusAudioEncoder::new_system_stereo().unwrap();
    enc.set_bitrate_bps(bitrate_bps);
    let mut dec = OpusAudioDecoder::new(2).unwrap();
    let mut output = Vec::new();
    let mut pkt = Vec::new();
    let mut frame_out = Vec::new();
    let mut max_pkt = 0usize;
    for chunk in input.chunks(960 * 2) {
        enc.encode_20ms_frame(chunk, &mut pkt).unwrap();
        max_pkt = max_pkt.max(pkt.len());
        dec.decode(&pkt, &mut frame_out).unwrap();
        output.extend_from_slice(&frame_out);
    }
    let mut best = f64::MIN;
    for delay in (0..4000).step_by(2) {
        best = best.max(snr_db(&input, &output, delay));
    }
    (best, max_pkt)
}

/// 系统音频默认 256kbps/复杂度 10，音乐信号 SNR 显著优于旧 128kbps。
#[test]
fn system_opus_256k_music_snr_beats_128k() {
    let enc = OpusAudioEncoder::new_system_stereo().unwrap();
    assert_eq!(enc.bitrate_bps(), 256_000, "系统音频默认码率须为 256kbps");
    assert_eq!(enc.complexity(), 10, "编码复杂度须拉满");
    let (snr_128, _) = music_roundtrip(128_000);
    let (snr_256, max_pkt) = music_roundtrip(256_000);
    println!("music SNR: 128kbps={snr_128:.1}dB 256kbps={snr_256:.1}dB max_pkt={max_pkt}B");
    assert!(
        snr_256 > snr_128 + 3.0,
        "256kbps SNR({snr_256:.1}dB) 须显著优于 128kbps({snr_128:.1}dB)"
    );
    assert!(max_pkt <= 1024, "256kbps 包长 {max_pkt}B 不得超缓冲");
}
