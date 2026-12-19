//! 重写版音频管线回归测试：
//! - 系统音频 20ms 帧 / `Application::Audio` / 128kbps CBR / FEC 关闭（opus1 FEC+丢包预期失真），麦克风 10ms；
//! - 固定目标水位抖动缓冲（100ms 起播 / 60ms 恢复 / 240ms 过载丢最旧帧淡化）；
//! - 极慢速水位微调（±200ppm）吸收时钟漂移，无复杂状态机；
//! - 欠载/恢复/裁剪边界 5~10ms 交叉淡化无阶跃。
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

/// 验证 100ms 起播门控、乱序重排、起播/欠载 5ms 淡化无阶跃、过载裁剪淡化。
#[test]
fn jitter_buffer_fixed_target_reorder_declick_and_trim() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    assert_eq!(jb.declick_fade_frames(), 240);
    assert_eq!(DECLICK_CROSSFADE_MS, 5);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let dc = dc_packet(0.80);
    // 2 包（40ms < 100ms）不起播。
    jb.push_packet(102, 20, &dc, &mut dec).unwrap();
    jb.push_packet(101, 20, &dc, &mut dec).unwrap();
    let mut out = vec![0.0_f32; 960];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(out.iter().all(|&x| x == 0.0), "未满 100ms 不起播");
    // 补齐至 5 包（100ms）起播，含乱序早包 100。
    for seq in [100, 103, 104] {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    assert!(jb.stats().reordered_packets >= 1);
    let mut stream = vec![0.0_f32; 960 * 10];
    jb.pop_samples(&mut stream, &mut dec).unwrap();
    assert!(
        stream[0] > 0.0 && stream[0] < 0.01,
        "起播淡入 {}",
        stream[0]
    );
    assert!((stream[239] - 0.80).abs() < 1e-4);
    assert!(jb.stats().underrun_events >= 1);
    assert_eq!(*stream.last().unwrap(), 0.0);
    let max_step = stream
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_step < 0.01, "起播/欠载最大阶跃 {max_step}");

    // 过载：灌入 300ms 积压触发裁剪，极性反转经淡化无硬阶跃。
    let pos = dc_packet(0.75);
    let neg = dc_packet(-0.75);
    for seq in 200..206u32 {
        jb.push_packet(seq, 20, &pos, &mut dec).unwrap();
    }
    for seq in 206..220u32 {
        jb.push_packet(seq, 20, &neg, &mut dec).unwrap();
    }
    assert!(jb.stats().overrun_trim_events >= 1, "超 240ms 应裁剪");
    let mut trimmed = vec![0.0_f32; 960 * 4];
    jb.pop_samples(&mut trimmed, &mut dec).unwrap();
    let max_trim_step = trimmed
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_trim_step < 0.02, "裁剪阶跃 {max_trim_step}");
}

/// 验证欠载恢复只需 60ms、极慢速微调方向与上限、大缺口跳过。
#[test]
fn jitter_buffer_resume_level_adjust_and_gap_skip() {
    let dc = dc_packet(0.5);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    for seq in 1..=5u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let mut out = vec![0.0_f32; 960 * 12];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(jb.stats().underrun_events >= 1);
    // 恢复 60ms（3 包）即出声。
    for seq in 100..=102u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let mut out2 = vec![0.0_f32; 960];
    jb.pop_samples(&mut out2, &mut dec).unwrap();
    assert!(out2.iter().any(|&x| x > 0.1), "60ms 恢复出声");

    // 水位偏高时漂移补偿为正且 ≤5000ppm；大缺口跳过不 PLC 爆发。
    for seq in 103..=110u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    jb.pop_samples(&mut out2, &mut dec).unwrap();
    let ppm = jb.stats().drift_adjust_ppm;
    assert!((0..=5000).contains(&ppm), "补偿上限 5000ppm，实际 {ppm}");
    let plc_before = jb.stats().plc_concealed_frames;
    for seq in 210..=220u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    assert!(jb.stats().gap_skipped_packets >= 90);
    assert!(jb.stats().plc_concealed_frames - plc_before <= 4);
}

/// 验证稳态长跑：20ms 包匀速供/消费 60 秒零欠载零裁剪，波形无阶跃；
/// 周期突发积压时靠裁剪淡化吸收，同样无爆音阶跃。
#[test]
fn jitter_buffer_steady_state_and_burst_no_clicks() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let sine = |idx: u64| -> Vec<u8> {
        let samples: Vec<f32> = (0..960u64)
            .map(|i| {
                let n = idx * 960 + i;
                (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 48_000.0).sin() * 0.8
            })
            .collect();
        pack(&samples)
    };
    let mut seq = 1u32;
    let mut idx = 0u64;
    for _ in 0..5 {
        jb.push_packet(seq, 20, &sine(idx), &mut dec).unwrap();
        seq += 1;
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut max_step = 0.0_f32;
    let mut prev = 0.0_f32;
    for tick in 0..3000u64 {
        if tick > 0 && tick % 250 == 0 {
            // 每 5 秒突发多投 2 包（+40ms 积压）。
            for _ in 0..2 {
                jb.push_packet(seq, 20, &sine(idx), &mut dec).unwrap();
                seq += 1;
                idx += 1;
            }
        }
        jb.push_packet(seq, 20, &sine(idx), &mut dec).unwrap();
        seq += 1;
        idx += 1;
        jb.pop_samples(&mut out, &mut dec).unwrap();
        for &x in &out {
            max_step = max_step.max((x - prev).abs());
            prev = x;
        }
    }
    assert_eq!(jb.stats().underrun_events, 0, "稳态不得欠载");
    assert!(max_step < 0.16, "全程无拼接阶跃，最大步进 {max_step}");
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(buffered_ms <= 260, "水位受控，实际 {buffered_ms}ms");
}

/// 真机日志复现：生产比消费快 0.18%（1800ppm）持续 3 分钟，
/// 漂移补偿应吸收过量生产，零硬裁剪、零欠载、水位不爬满。
#[test]
fn jitter_buffer_overproduction_1800ppm_no_hard_trim() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let dc = dc_packet(0.5);
    let mut seq = 0u32;
    for _ in 0..5 {
        seq += 1;
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let mut out = vec![0.0_f32; 960];
    // 每消费 20ms，生产 20ms×1.0018：用累加器决定本轮是否多推一包。
    let mut credit = 0.0_f64;
    let mut max_buffered_ms = 0usize;
    for _ in 0..9000 {
        credit += 1.0018;
        while credit >= 1.0 {
            credit -= 1.0;
            seq += 1;
            jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
        }
        jb.pop_samples(&mut out, &mut dec).unwrap();
        max_buffered_ms = max_buffered_ms.max(jb.buffered_pcm_frames() * 1000 / 48_000);
    }
    let st = jb.stats();
    assert_eq!(st.overrun_trim_events, 0, "3 分钟零硬裁剪 {st:?}");
    assert_eq!(st.underrun_events, 0, "零欠载 {st:?}");
    assert!(max_buffered_ms < 200, "水位峰值 {max_buffered_ms}ms");
    assert!(
        (1000..=3000).contains(&st.drift_adjust_ppm),
        "平衡补偿约 1800ppm，实际 {}",
        st.drift_adjust_ppm
    );
}

/// 广域网抖动自适应：反复欠载时目标水位升档加深，稳定后慢降回收。
#[test]
fn jitter_buffer_adaptive_target_rises_on_underrun_and_decays() {
    let dc = dc_packet(0.5);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    assert_eq!(jb.stats().target_buffer_ms, 100);
    let mut seq = 0u32;
    let mut out = vec![0.0_f32; 960];
    // 三轮“供 200ms 后断供”模拟抖动欠载，每轮目标应升档。
    for round in 0..3 {
        for _ in 0..10 {
            seq += 1;
            jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
        }
        // 消费 400ms，必然欠载。
        for _ in 0..20 {
            jb.pop_samples(&mut out, &mut dec).unwrap();
        }
        assert!(
            jb.stats().target_buffer_ms >= 150 + round * 50,
            "第 {round} 轮欠载后目标升档，实际 {}ms",
            jb.stats().target_buffer_ms
        );
    }
    let raised = jb.stats().target_buffer_ms;
    // 稳定供/消费 12 秒无欠载，目标慢降但不低于 100ms。
    for _ in 0..600 {
        seq += 1;
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
        jb.pop_samples(&mut out, &mut dec).unwrap();
    }
    let decayed = jb.stats().target_buffer_ms;
    assert!(
        decayed < raised && decayed >= 100,
        "稳定后慢降 {raised} -> {decayed}ms"
    );
}

/// 真机日志复现二：水位稳、零裁剪零欠载，但 drift_ppm 在 0~1500 间
/// 大幅跳变（包相位锯齿推拉步长）致 20 余秒后爆音。PI 平滑后
/// 5 秒窗口 drift 变化应受限、平衡点近乎恒定。
#[test]
fn jitter_buffer_drift_smooth_under_packet_phase_jitter() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let dc = dc_packet(0.5);
    let mut seq = 0u32;
    for _ in 0..6 {
        seq += 1;
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    // 5ms 拉取节奏、20ms 包到达相位错开 + 生产快 600ppm（日志平衡点量级）：
    // 瞬时水位呈 ±20ms 锯齿，旧控制器 drift 随之大幅跳变。
    let mut out = vec![0.0_f32; 240];
    let mut credit = 0.0_f64;
    let mut drift_samples: Vec<i32> = Vec::new();
    for tick in 0..(240 * 90) {
        credit += 0.25015; // 每 5ms 生产 0.25015 包 = 快 600ppm
        while credit >= 1.0 {
            credit -= 1.0;
            seq += 1;
            jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
        }
        jb.pop_samples(&mut out, &mut dec).unwrap();
        if tick % 1000 == 999 {
            drift_samples.push(jb.stats().drift_adjust_ppm);
        }
    }
    let st = jb.stats();
    assert_eq!(st.overrun_trim_events, 0, "零裁剪 {st:?}");
    assert_eq!(st.underrun_events, 0, "零欠载 {st:?}");
    // 30 秒后（第 6 个 5 秒采样起）drift 5 秒变化率受限且近乎恒定。
    for w in drift_samples[6..].windows(2) {
        assert!(
            (w[1] - w[0]).abs() <= 250,
            "drift 5 秒变化受限，采样 {drift_samples:?}"
        );
    }
    let tail = &drift_samples[drift_samples.len() - 6..];
    let spread = tail.iter().max().unwrap() - tail.iter().min().unwrap();
    assert!(spread <= 300, "平衡点 drift 近乎恒定，尾部 {tail:?}");
}

/// 初始灌入对齐：连接瞬间整批 backlog 灌入只保留最新目标水位，
/// 起播前静默丢弃不计裁剪事件（旧版开头 trims=5 丢 760ms）。
#[test]
fn jitter_buffer_initial_burst_aligns_without_trim_events() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let dc = dc_packet(0.5);
    // 一次灌入 1 秒 backlog（50 包），期间不拉取。
    for seq in 1..=50u32 {
        jb.push_packet(seq, 20, &dc, &mut dec).unwrap();
    }
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(
        buffered_ms <= 120,
        "初始对齐到目标附近，实际 {buffered_ms}ms"
    );
    assert_eq!(jb.stats().overrun_trim_events, 0, "起播前不计裁剪");
    let mut out = vec![0.0_f32; 960];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(out.iter().any(|&x| x > 0.1), "对齐后正常起播");
    assert_eq!(jb.stats().overrun_trim_events, 0);
}
