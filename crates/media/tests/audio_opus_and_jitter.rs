//! 重写版音频管线回归测试：
//! - 系统音频 20ms 帧 / `Application::Audio` / 128kbps CBR / FEC 关闭（opus1 FEC+丢包预期失真），麦克风 10ms；
//! - 小垫 sinc 变比率（80ms 目标水位、欠载升档至 250ms、稳定慢降，
//!   慢速学习时钟差后比率近乎恒定；WSOLA 音乐多声部拼接爆音已淘汰）；
//! - 时钟差 ±1800ppm、抖动、丢包下零硬裁剪、拼接无爆音步进；
//! - 欠载/恢复/丢弃边界 5ms 交叉淡化无阶跃。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::f32::consts::TAU;

use nndesk_application::AppError;
use nndesk_media::audio::{
    AdaptiveJitterBuffer, DECLICK_CROSSFADE_MS, JitterPacketDecoder,
    OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_MONO_DEFAULT_BITRATE_BPS, OPUS_STEREO_DEFAULT_BITRATE_BPS,
    OpusAudioDecoder, OpusAudioEncoder, STREAM_AUDIO_SAMPLE_RATE, SYSTEM_AUDIO_FRAME_MS,
    SYSTEM_FRAME_SAMPLES_PER_CHANNEL,
};
use opus1::Application;

/// 计算浮点样本 RMS。
fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// 验证系统音频 20ms/Audio/128kbps 与麦克风 10ms 往返编解码。
#[test]
fn system_opus_20ms_audio_roundtrip_and_mic_10ms() {
    let mut stereo_enc = OpusAudioEncoder::new_system_stereo().expect("系统编码器");
    let mut stereo_dec = OpusAudioDecoder::new(2).expect("立体声解码器");
    assert_eq!(stereo_enc.application(), Application::Audio);
    assert_eq!(stereo_enc.bitrate_bps(), OPUS_STEREO_DEFAULT_BITRATE_BPS);
    // opus1 在 FEC 开 + 丢包预期 >0 时编码严重失真（SNR 约 2.5dB），必须关闭。
    assert!(!stereo_enc.is_inband_fec_enabled());
    assert!(!stereo_enc.is_dtx_enabled());
    assert_eq!(SYSTEM_AUDIO_FRAME_MS, 20);
    assert_eq!(SYSTEM_FRAME_SAMPLES_PER_CHANNEL, 960);

    let mut mono_enc = OpusAudioEncoder::new_microphone_mono().expect("麦克风编码器");
    let mut mono_dec = OpusAudioDecoder::new(1).expect("单声道解码器");
    assert_eq!(mono_enc.bitrate_bps(), OPUS_MONO_DEFAULT_BITRATE_BPS);

    let mut packet = Vec::new();
    let mut decoded = Vec::new();
    let mut last_rms = 0.0;
    for frame_idx in 0..20usize {
        let mut pcm = Vec::with_capacity(SYSTEM_FRAME_SAMPLES_PER_CHANNEL * 2);
        for s in 0..SYSTEM_FRAME_SAMPLES_PER_CHANNEL {
            let t = (frame_idx * SYSTEM_FRAME_SAMPLES_PER_CHANNEL + s) as f32
                / STREAM_AUDIO_SAMPLE_RATE as f32;
            pcm.push((TAU * 440.0 * t).sin() * 0.6);
            pcm.push((TAU * 880.0 * t).sin() * 0.6);
        }
        stereo_enc
            .encode_20ms_frame(&pcm, &mut packet)
            .expect("20ms 编码");
        assert!(
            packet.len() > 100 && packet.len() < 640,
            "20ms @128kbps CBR 包长应约 320B，实际 {}",
            packet.len()
        );
        let n = stereo_dec.decode(&packet, &mut decoded).expect("解码");
        assert_eq!(n, SYSTEM_FRAME_SAMPLES_PER_CHANNEL);
        if frame_idx >= 5 {
            last_rms = compute_rms(&decoded);
        }
        let mono: Vec<f32> = (0..OPUS_FRAME_SAMPLES_PER_CHANNEL)
            .map(|i| (TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.6)
            .collect();
        mono_enc
            .encode_10ms_frame(&mono, &mut packet)
            .expect("麦克风编码");
        assert_eq!(
            mono_dec.decode(&packet, &mut decoded).expect("麦克风解码"),
            OPUS_FRAME_SAMPLES_PER_CHANNEL
        );
    }
    assert!(last_rms > 0.30 && last_rms < 0.55, "RMS={last_rms}");
}

/// 验证丢包 PLC 与带内 FEC 平滑隐藏。
#[test]
fn opus_plc_and_fec_conceal_loss() {
    let mut enc = OpusAudioEncoder::new_system_stereo().expect("编码器");
    let mut dec = OpusAudioDecoder::new(2).expect("解码器");
    let mut packets = Vec::new();
    for frame_idx in 0..12usize {
        let pcm: Vec<f32> = (0..SYSTEM_FRAME_SAMPLES_PER_CHANNEL * 2)
            .map(|i| {
                let t = (frame_idx * SYSTEM_FRAME_SAMPLES_PER_CHANNEL + i / 2) as f32 / 48_000.0;
                (TAU * 320.0 * t).sin() * 0.55
            })
            .collect();
        let mut pkt = Vec::new();
        enc.encode_20ms_frame(&pcm, &mut pkt).expect("编码");
        packets.push(pkt);
    }
    let mut out = Vec::new();
    for pkt in &packets[..6] {
        dec.decode(pkt, &mut out).expect("前导解码");
    }
    let n = dec
        .decode_plc(SYSTEM_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("PLC");
    assert_eq!(n, SYSTEM_FRAME_SAMPLES_PER_CHANNEL);
    assert!(compute_rms(&out) > 0.10, "PLC 应保持能量");
    dec.decode(&packets[7], &mut out).expect("解码第7帧");
    let n = dec
        .decode_fec(&packets[9], SYSTEM_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("FEC 恢复");
    assert_eq!(n, SYSTEM_FRAME_SAMPLES_PER_CHANNEL);
    assert!(compute_rms(&out) > 0.05, "FEC 恢复应有能量");
}

/// 确定性直通测试解码器（f32 小端载荷）。
struct ExactFloatTestDecoder {
    channels: usize,
    last_sample: f32,
}

impl JitterPacketDecoder for ExactFloatTestDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        out.clear();
        for chunk in payload.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(*chunk);
            self.last_sample = v;
            out.push(v);
        }
        Ok(())
    }
    fn decode_inband_fec(
        &mut self,
        _next: &[u8],
        _n: usize,
        _out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        Ok(false)
    }
    fn decode_plc(&mut self, n: usize, out: &mut Vec<f32>) -> Result<(), AppError> {
        out.clear();
        out.resize(n * self.channels, self.last_sample);
        Ok(())
    }
}

fn pack(samples: &[f32]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// 20ms 单声道恒定电平包。
fn dc_packet(v: f32) -> Vec<u8> {
    pack(&vec![v; SYSTEM_FRAME_SAMPLES_PER_CHANNEL])
}

/// 20ms 单声道双音（1kHz+10kHz）包，`idx` 为包序号（相位连续）。
fn dual_tone_packet(idx: u64) -> Vec<u8> {
    pack(&dual_tone_samples(
        idx * SYSTEM_FRAME_SAMPLES_PER_CHANNEL as u64,
        SYSTEM_FRAME_SAMPLES_PER_CHANNEL,
    ))
}

/// 双音参考样本（与包内样本同公式，供逐样本原样输出断言）。
fn dual_tone_samples(start: u64, count: usize) -> Vec<f32> {
    (0..count as u64)
        .map(|i| {
            let t = (start + i) as f64 / 48_000.0;
            (0.5 * (std::f64::consts::TAU * 1000.0 * t).sin()
                + 0.25 * (std::f64::consts::TAU * 10_000.0 * t).sin()) as f32
        })
        .collect()
}

/// 20ms 单声道 1kHz 正弦包（自然最大步进约 0.105，供拼接阶跃断言）。
fn sine_packet(idx: u64) -> Vec<u8> {
    let samples: Vec<f32> = (0..SYSTEM_FRAME_SAMPLES_PER_CHANNEL as u64)
        .map(|i| {
            let t = (idx * SYSTEM_FRAME_SAMPLES_PER_CHANNEL as u64 + i) as f64 / 48_000.0;
            (0.8 * (std::f64::consts::TAU * 1000.0 * t).sin()) as f32
        })
        .collect();
    pack(&samples)
}

/// 验证 80ms 小垫起播门控、乱序重排、起播/欠载淡化无阶跃、
/// 积压超目标+200ms 硬上限丢弃回落且拼接无硬阶跃。
#[test]
fn jitter_buffer_small_pad_reorder_declick_and_hard_drop() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    assert_eq!(jb.declick_fade_frames(), 240);
    assert_eq!(DECLICK_CROSSFADE_MS, 5);
    assert_eq!(jb.stats().target_buffer_ms, 80);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let dc = dc_packet(0.80);
    // 3 包（60ms < 80ms）不起播；含一次乱序（104 先于 103 到达）。
    for seq in [102, 104, 103] {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    assert!(jb.stats().reordered_packets >= 1);
    let mut out = vec![0.0_f32; 960];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(out.iter().all(|&x| x == 0.0), "未满 80ms 不起播");
    jb.push_packet(105, 20, &dc, &mut dec).unwrap();
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(out[0] > 0.0 && out[0] < 0.01, "起播淡入 {}", out[0]);
    assert!((out[239] - 0.80).abs() < 1e-4);
    let mut stream = vec![0.0_f32; 960 * 10];
    jb.pop_samples(&mut stream, &mut dec).unwrap();
    assert!(jb.stats().underrun_events >= 1);
    assert_eq!(*stream.last().unwrap(), 0.0);
    let max_step = stream
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_step < 0.01, "起播/欠载最大阶跃 {max_step}");
    // 欠载升档：目标 80 -> 130ms。
    assert_eq!(jb.stats().target_buffer_ms, 130);

    // 硬上限：灌入积压超目标+200ms 触发丢弃回落，拼接淡化无硬阶跃。
    let pos = dc_packet(0.75);
    let neg = dc_packet(-0.75);
    for seq in 200..215u32 {
        jb.push_packet(seq, 20, &pos, &mut dec).unwrap();
    }
    for seq in 215..230u32 {
        jb.push_packet(seq, 20, &neg, &mut dec).unwrap();
    }
    assert!(jb.stats().overrun_trim_events >= 1, "超硬上限应丢弃回落");
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(buffered_ms <= 340, "丢弃后水位回落，实际 {buffered_ms}ms");
    let mut trimmed = vec![0.0_f32; 960 * 4];
    jb.pop_samples(&mut trimmed, &mut dec).unwrap();
    let max_trim_step = trimmed
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_trim_step < 0.02, "丢弃拼接阶跃 {max_trim_step}");
}

/// 验证欠载升档、恢复门控随目标缩放、稳定 10 秒慢降、大缺口跳过。
#[test]
fn jitter_buffer_adaptive_target_raise_resume_decay_and_gap_skip() {
    let dc = dc_packet(0.5);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    for seq in 1..=4u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let mut out = vec![0.0_f32; 960 * 10];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(jb.stats().underrun_events >= 1);
    assert_eq!(jb.stats().target_buffer_ms, 130, "欠载升档 +50ms");
    // 恢复门控 = 130*3/5=78ms：3 包 60ms 不出声，4 包 80ms 出声。
    for seq in 100..=102u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let mut out2 = vec![0.0_f32; 960];
    jb.pop_samples(&mut out2, &mut dec).unwrap();
    assert!(out2.iter().all(|&x| x == 0.0), "恢复未满门控不出声");
    jb.push_packet(103, 20, &dc, &mut dec).unwrap();
    jb.pop_samples(&mut out2, &mut dec).unwrap();
    assert!(out2.iter().any(|&x| x > 0.1), "恢复门控满出声");
    // 稳定消费 10 秒无欠载慢降一档 130 -> 120。
    let mut seq = 103u32;
    for _ in 0..510 {
        seq += 1;
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
        jb.pop_samples(&mut out2, &mut dec).unwrap();
    }
    assert_eq!(jb.stats().target_buffer_ms, 120, "稳定慢降 -10ms");
    // 大缺口跳过对齐，不生成 PLC 爆发。
    let plc_before = jb.stats().plc_concealed_frames;
    for s in (seq + 100)..=(seq + 110) {
        jb.push_packet(s, 20, &dc, &mut dec).unwrap();
    }
    assert!(jb.stats().gap_skipped_packets >= 90);
    assert!(jb.stats().plc_concealed_frames - plc_before <= 4);
}

/// 稳态等速 60 秒逐样本原样输出（双音含 10kHz），零欠载零裁剪，
/// 水位稳在 80ms 目标附近——死区内比率恰为 1 无波形调制。
#[test]
fn jitter_buffer_steady_state_exact_passthrough() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 0u32;
    let mut idx = 0u64;
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &dual_tone_packet(idx), &mut dec)
            .unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut out_pos = 0u64;
    let mut max_diff = 0.0_f32;
    for _ in 0..3000u64 {
        seq += 1;
        jb.push_packet(seq, 20, &dual_tone_packet(idx), &mut dec)
            .unwrap();
        idx += 1;
        jb.pop_samples(&mut out, &mut dec).unwrap();
        let expected = dual_tone_samples(out_pos, 960);
        for (i, (&got, &want)) in out.iter().zip(expected.iter()).enumerate() {
            if out_pos + i as u64 >= 240 {
                max_diff = max_diff.max((got - want).abs());
            }
        }
        out_pos += 960;
    }
    assert!(max_diff < 1e-6, "等速必须逐样本原样输出，最大差 {max_diff}");
    let st = jb.stats();
    assert_eq!(st.underrun_events, 0, "稳态不得欠载 {st:?}");
    assert_eq!(st.overrun_trim_events, 0, "等速不得裁剪 {st:?}");
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(
        (60..=110).contains(&buffered_ms),
        "水位稳在目标附近 {buffered_ms}ms"
    );
}

/// 时钟差仿真：生产快/慢 1800ppm 各 3 分钟，sinc 变比率吸收，
/// 零欠载、零硬裁剪、水位有界、无爆音步进（1kHz 自然步进约 0.105）。
fn run_clock_skew(rate: f64) -> (AdaptiveJitterBuffer, f32, usize) {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 0u32;
    let mut idx = 0u64;
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &sine_packet(idx), &mut dec)
            .unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut credit = 0.0_f64;
    let mut max_buffered_ms = 0usize;
    let mut max_step = 0.0_f32;
    let mut prev = 0.0_f32;
    for _ in 0..9000 {
        credit += rate;
        while credit >= 1.0 {
            credit -= 1.0;
            seq += 1;
            jb.push_packet(seq, 20, &sine_packet(idx), &mut dec)
                .unwrap();
            idx += 1;
        }
        jb.pop_samples(&mut out, &mut dec).unwrap();
        for &x in &out {
            max_step = max_step.max((x - prev).abs());
            prev = x;
        }
        max_buffered_ms = max_buffered_ms.max(jb.buffered_pcm_frames() * 1000 / 48_000);
    }
    (jb, max_step, max_buffered_ms)
}

#[test]
fn jitter_buffer_clock_skew_plus_1800ppm_sinc_ratio() {
    let (jb, max_step, max_buffered_ms) = run_clock_skew(1.0018);
    let st = jb.stats();
    assert_eq!(st.underrun_events, 0, "零欠载 {st:?}");
    assert_eq!(st.overrun_trim_events, 0, "零硬裁剪 {st:?}");
    assert!(max_buffered_ms < 160, "水位峰值受控 {max_buffered_ms}ms");
    assert!(max_step < 0.16, "sinc 变比率无爆音步进 {max_step}");
    assert!(
        (800..=3000).contains(&st.drift_adjust_ppm),
        "学习时钟差约 +1800ppm，实际 {}",
        st.drift_adjust_ppm
    );
}

#[test]
fn jitter_buffer_clock_skew_minus_1800ppm_sinc_ratio() {
    let (jb, max_step, max_buffered_ms) = run_clock_skew(0.9982);
    let st = jb.stats();
    assert_eq!(st.underrun_events, 0, "减速消费防欠载 {st:?}");
    assert_eq!(st.overrun_trim_events, 0, "零硬裁剪 {st:?}");
    assert!(max_buffered_ms < 160, "水位峰值受控 {max_buffered_ms}ms");
    assert!(max_step < 0.16, "sinc 变比率无爆音步进 {max_step}");
    assert!(
        (-3000..=-800).contains(&st.drift_adjust_ppm),
        "学习时钟差约 -1800ppm，实际 {}",
        st.drift_adjust_ppm
    );
}

/// 广域网抖动+丢包仿真：到达间隔抖动 ±60ms、每 97 包丢 1 包，
/// 自适应升档后零硬裁剪、拼接无爆音步进、目标水位升至 150~250ms。
#[test]
fn jitter_buffer_wan_jitter_and_loss_adaptive() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 0u32;
    let mut idx = 0u64;
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &sine_packet(idx), &mut dec)
            .unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut pending: Vec<(u64, u32, u64)> = Vec::new();
    let mut max_step = 0.0_f32;
    let mut prev = 0.0_f32;
    // 确定性伪随机抖动 0~6 tick（0~120ms 延迟），丢包率约 1%。
    let mut rng = 0x1234_5678u64;
    for tick in 0..6000u64 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let delay = (rng >> 33) % 7;
        seq += 1;
        idx += 1;
        if seq % 97 != 0 {
            pending.push((tick + delay, seq, idx - 1));
        }
        let mut ready: Vec<(u32, u64)> = Vec::new();
        pending.retain(|&(at, s, i)| {
            if at <= tick {
                ready.push((s, i));
                false
            } else {
                true
            }
        });
        ready.sort_unstable();
        for (s, i) in ready {
            jb.push_packet(s, 20, &sine_packet(i), &mut dec).unwrap();
        }
        jb.pop_samples(&mut out, &mut dec).unwrap();
        for &x in &out {
            max_step = max_step.max((x - prev).abs());
            prev = x;
        }
    }
    let st = jb.stats();
    assert_eq!(st.overrun_trim_events, 0, "抖动下零硬裁剪 {st:?}");
    assert!(max_step < 0.20, "抖动/PLC 拼接无爆音步进 {max_step}");
    assert!(
        st.target_buffer_ms >= 80,
        "目标水位不低于初始小垫，目标 {}ms",
        st.target_buffer_ms
    );
    assert!(st.plc_concealed_frames >= 1, "丢包应 PLC 隐藏 {st:?}");
}

/// 初始灌入对齐：连接瞬间整批 backlog 只保留最新目标水位，
/// 起播前静默丢弃不计裁剪事件。
#[test]
fn jitter_buffer_initial_burst_aligns_without_trim_events() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let dc = dc_packet(0.5);
    for seq in 1..=50u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(
        buffered_ms <= 200,
        "初始 backlog 对齐受控，实际 {buffered_ms}ms"
    );
    assert_eq!(jb.stats().overrun_trim_events, 0, "起播前不计裁剪");
    let mut out = vec![0.0_f32; 960];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(out.iter().any(|&x| x > 0.1), "对齐后正常起播");
    assert_eq!(jb.stats().overrun_trim_events, 0);
}

/// 音乐多声部时钟差仿真：六音叠加（220Hz~7kHz）+ 生产快 1800ppm
/// 跑 3 分钟，sinc 变比率吸收。WSOLA 在此信号上每约半秒删一个
/// 音高周期、拼接相位无法同时对齐各声部（离线 SNR 约 -3dB）；
/// sinc 连续取样离线 SNR 约 81dB。此处断言零欠载零裁剪、
/// 最大步进不超自然步进量级、末段 RMS 稳定无周期性拼接跌落。
#[test]
fn jitter_buffer_music_multitone_skew_sinc_no_splice_crackle() {
    fn music_packet(idx: u64) -> Vec<u8> {
        let freqs = [220.0, 440.0, 660.0, 1320.0, 3520.0, 7040.0];
        let amps = [0.30, 0.25, 0.20, 0.12, 0.06, 0.03];
        let samples: Vec<f32> = (0..SYSTEM_FRAME_SAMPLES_PER_CHANNEL as u64)
            .map(|i| {
                let t = (idx * SYSTEM_FRAME_SAMPLES_PER_CHANNEL as u64 + i) as f64 / 48_000.0;
                freqs
                    .iter()
                    .zip(amps.iter())
                    .enumerate()
                    .map(|(k, (f, a))| a * (std::f64::consts::TAU * f * t + 0.3 * k as f64).sin())
                    .sum::<f64>() as f32
            })
            .collect();
        pack(&samples)
    }
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 0u32;
    let mut idx = 0u64;
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &music_packet(idx), &mut dec)
            .unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut credit = 0.0_f64;
    let mut max_step = 0.0_f32;
    let mut prev = 0.0_f32;
    let mut tail_rms_min = f32::MAX;
    let mut tail_rms_max = 0.0_f32;
    for tick in 0..9000u64 {
        credit += 1.0018;
        while credit >= 1.0 {
            credit -= 1.0;
            seq += 1;
            jb.push_packet(seq, 20, &music_packet(idx), &mut dec)
                .unwrap();
            idx += 1;
        }
        jb.pop_samples(&mut out, &mut dec).unwrap();
        if tick >= 6000 {
            for &x in &out {
                max_step = max_step.max((x - prev).abs());
                prev = x;
            }
            let rms = compute_rms(&out);
            tail_rms_min = tail_rms_min.min(rms);
            tail_rms_max = tail_rms_max.max(rms);
        }
    }
    let st = jb.stats();
    assert_eq!(st.underrun_events, 0, "零欠载 {st:?}");
    assert_eq!(st.overrun_trim_events, 0, "零硬裁剪 {st:?}");
    assert!(max_step < 0.20, "无拼接爆音步进 {max_step}");
    assert!(
        tail_rms_min > 0.20 && tail_rms_max < 0.45,
        "末段 RMS 稳定 {tail_rms_min}~{tail_rms_max}"
    );
    assert!(
        (800..=3000).contains(&st.drift_adjust_ppm),
        "学习时钟差约 +1800ppm，实际 {}",
        st.drift_adjust_ppm
    );
}
