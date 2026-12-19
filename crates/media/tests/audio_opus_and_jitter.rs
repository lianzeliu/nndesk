//! 音频管线回归测试：
//! - 系统音频 20ms 帧 / `Application::Audio` / 128kbps CBR / FEC 关闭（opus1 FEC+丢包预期失真），麦克风 10ms；
//! - 接收端 WebRTC NetEq（相对延迟直方图自适应目标、最低 80ms，
//!   Accelerate/PreemptiveExpand/Expand/Merge 决策）；
//! - 时钟差 +500/+1800/-1800ppm、多音音乐、重连 backlog 突发、
//!   WAN 抖动丢包仿真：无大裁剪、无欠载、拼接无爆音步进。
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

/// 创建单声道 NetEq 抖动缓冲（直通测试解码器所有权移入）。
fn make_jb() -> AdaptiveJitterBuffer {
    AdaptiveJitterBuffer::new(
        48_000,
        1,
        Box::new(ExactFloatTestDecoder {
            channels: 1,
            last_sample: 0.0,
        }),
    )
}

/// 六音叠加音乐包（220Hz~7kHz，相位连续）：旧 WSOLA 每约半秒删
/// 音高周期在此信号上拼接爆音，NetEq 相关性对齐伸缩应无步进。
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

/// 仿真结果汇总（断言用）。
struct SimResult {
    jb: AdaptiveJitterBuffer,
    max_step: f32,
    max_single_trim_ms: u64,
    max_buffered_ms: usize,
    final_buffered_ms: usize,
}

/// 时钟差仿真：生产速率 `rate`（1.0005=+500ppm）持续 `ticks` 个
/// 20ms tick，`burst_at` 时刻额外突发灌入 10 包（200ms backlog，
/// 复现重连日志 buffered≈280ms 形态）。逐 tick 记录最大样本步进
/// 与单次 trim 移除量（旧硬裁剪一次丢 211ms 的反例锁死）。
fn run_sim(rate: f64, ticks: u64, music: bool, burst_at: Option<u64>) -> SimResult {
    let mut jb = make_jb();
    let mut seq = 0u32;
    let mut idx = 0u64;
    let packet = |idx: u64| {
        if music {
            music_packet(idx)
        } else {
            sine_packet(idx)
        }
    };
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &packet(idx)).unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut credit = 0.0_f64;
    let mut prev: Option<f32> = None;
    let mut max_step = 0.0_f32;
    let mut max_single_trim_ms = 0u64;
    let mut max_buffered_ms = 0usize;
    let mut last_dropped = 0u64;
    for tick in 0..ticks {
        credit += rate;
        while credit >= 1.0 {
            credit -= 1.0;
            seq += 1;
            jb.push_packet(seq, 20, &packet(idx)).unwrap();
            idx += 1;
        }
        if burst_at == Some(tick) {
            for _ in 0..10 {
                seq += 1;
                jb.push_packet(seq, 20, &packet(idx)).unwrap();
                idx += 1;
            }
            max_buffered_ms = max_buffered_ms.max(jb.buffered_pcm_frames() * 1000 / 48_000);
        }
        jb.pop_samples(&mut out).unwrap();
        if tick > 2 {
            for &x in &out {
                if let Some(p) = prev {
                    max_step = max_step.max((x - p).abs());
                }
                prev = Some(x);
            }
        } else {
            prev = out.last().copied();
        }
        let dropped = jb.stats().overrun_trim_dropped_frames;
        max_single_trim_ms = max_single_trim_ms.max((dropped - last_dropped) * 1000 / 48_000);
        last_dropped = dropped;
        max_buffered_ms = max_buffered_ms.max(jb.buffered_pcm_frames() * 1000 / 48_000);
    }
    let final_buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    SimResult {
        jb,
        max_step,
        max_single_trim_ms,
        max_buffered_ms,
        final_buffered_ms,
    }
}

/// 验证首包前填零、乱序重排后正常出声、目标水位下限 120ms。
#[test]
fn jitter_buffer_startup_silence_and_reorder() {
    let mut jb = make_jb();
    assert_eq!(jb.declick_fade_frames(), 240);
    assert_eq!(DECLICK_CROSSFADE_MS, 5);
    let mut out = vec![1.0_f32; 960];
    jb.pop_samples(&mut out).unwrap();
    assert!(out.iter().all(|&x| x == 0.0), "首包前填零");
    assert_eq!(jb.stats().underrun_events, 0, "首包前不计欠载");
    // 乱序到达（104 先于 103），NetEq 包缓冲重排后出声。
    for (seq, idx) in [(102u32, 0u64), (104, 2), (103, 1), (105, 3), (106, 4)] {
        jb.push_packet(seq, 20, &sine_packet(idx)).unwrap();
    }
    assert!(jb.stats().reordered_packets >= 1);
    jb.pop_samples(&mut out).unwrap();
    assert!(out.iter().any(|&x| x.abs() > 0.1), "重排后正常出声");
    assert!(
        jb.stats().target_buffer_ms >= 120,
        "目标水位下限 120ms，实际 {}",
        jb.stats().target_buffer_ms
    );
}

/// 等速稳态 60 秒双音：零欠载、水位稳在目标附近、无爆音步进
/// （NetEq Normal 路径 i16 直通，步进不超过自然步进量级）。
#[test]
fn jitter_buffer_steady_state_no_underrun() {
    let mut jb = make_jb();
    let mut seq = 0u32;
    let mut idx = 0u64;
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &dual_tone_packet(idx)).unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut prev: Option<f32> = None;
    let mut max_step = 0.0_f32;
    for tick in 0..3000u64 {
        seq += 1;
        jb.push_packet(seq, 20, &dual_tone_packet(idx)).unwrap();
        idx += 1;
        jb.pop_samples(&mut out).unwrap();
        if tick > 2 {
            for &x in &out {
                if let Some(p) = prev {
                    max_step = max_step.max((x - p).abs());
                }
                prev = Some(x);
            }
        } else {
            prev = out.last().copied();
        }
    }
    let st = jb.stats();
    assert_eq!(st.underrun_events, 0, "稳态不得欠载 {st:?}");
    // 双音自然最大步进约 0.39（10kHz 分量主导），拼接步进不应超出。
    assert!(max_step < 0.45, "稳态无爆音步进 {max_step}");
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(
        (40..=160).contains(&buffered_ms),
        "水位稳在目标附近 {buffered_ms}ms"
    );
    let _ = dual_tone_samples(0, 1);
}

/// +500ppm 多音音乐 90 秒（真机第一会话形态）：Accelerate 偶发
/// 吸收时钟差，零欠载、单次 trim 不超过 20ms、无拼接步进、
/// drift 窗口估计不过冲（旧 sinc 阶跃过冲约 1900ppm）。
#[test]
fn jitter_buffer_clock_skew_plus_500ppm_music() {
    let r = run_sim(1.0005, 4500, true, None);
    let st = r.jb.stats();
    assert_eq!(st.underrun_events, 0, "零欠载 {st:?}");
    assert_eq!(st.late_dropped_packets, 0, "零丢弃 {st:?}");
    assert!(
        r.max_single_trim_ms <= 20,
        "单次 trim 不大裁，实际 {}ms",
        r.max_single_trim_ms
    );
    assert!(r.max_step < 0.16, "多音拼接无爆音步进 {}", r.max_step);
    assert!(
        (40..=160).contains(&r.final_buffered_ms),
        "水位回落目标附近 {}ms",
        r.final_buffered_ms
    );
    assert!(
        (0..=1200).contains(&st.drift_adjust_ppm),
        "drift 估计不过冲，实际 {}ppm",
        st.drift_adjust_ppm
    );
}

/// +1800ppm 多音音乐 90 秒：Accelerate 频率自适应提高仍零欠载、
/// 无大裁剪、无拼接步进。
#[test]
fn jitter_buffer_clock_skew_plus_1800ppm_music() {
    let r = run_sim(1.0018, 4500, true, None);
    let st = r.jb.stats();
    assert_eq!(st.underrun_events, 0, "零欠载 {st:?}");
    assert_eq!(st.late_dropped_packets, 0, "零丢弃 {st:?}");
    assert!(
        r.max_single_trim_ms <= 20,
        "单次 trim 不大裁，实际 {}ms",
        r.max_single_trim_ms
    );
    assert!(r.max_step < 0.16, "多音拼接无爆音步进 {}", r.max_step);
    assert!(
        r.final_buffered_ms <= 200,
        "水位受控 {}ms",
        r.final_buffered_ms
    );
}

/// -1800ppm（生产慢）90 秒：PreemptiveExpand 拉长防欠载，
/// 零中断、无爆音步进。
#[test]
fn jitter_buffer_clock_skew_minus_1800ppm() {
    let r = run_sim(0.9982, 4500, false, None);
    let st = r.jb.stats();
    assert_eq!(st.underrun_events, 0, "减速生产防欠载 {st:?}");
    assert!(r.max_step < 0.16, "扩展拼接无爆音步进 {}", r.max_step);
    assert!(
        r.final_buffered_ms <= 200,
        "水位受控 {}ms",
        r.final_buffered_ms
    );
}

/// 重连 backlog 突发（日志形态）：稳态 5 秒后突发灌入 200ms，
/// buffered 冲到约 280ms，+500ppm 真时钟差。断言无单次大裁剪
/// （旧版硬裁 211ms）、无欠载、无丢弃、水位最终回落目标附近、
/// 多音无拼接步进。
#[test]
fn jitter_buffer_reconnect_backlog_burst_no_hard_trim() {
    let r = run_sim(1.0005, 3000, true, Some(250));
    let st = r.jb.stats();
    assert!(
        r.max_buffered_ms >= 240,
        "突发应冲高水位，峰值 {}ms",
        r.max_buffered_ms
    );
    assert_eq!(st.underrun_events, 0, "突发后不欠载 {st:?}");
    assert_eq!(st.late_dropped_packets, 0, "突发不丢弃 {st:?}");
    assert!(
        r.max_single_trim_ms <= 20,
        "无单次大裁剪，实际 {}ms",
        r.max_single_trim_ms
    );
    assert!(r.max_step < 0.16, "多音拼接无爆音步进 {}", r.max_step);
    assert!(
        r.final_buffered_ms <= 160,
        "水位最终回落 {}ms",
        r.final_buffered_ms
    );
}

/// 广域网抖动+丢包仿真：到达延迟 0~120ms、每 97 包丢 1 包，
/// 直方图目标自适应升档，Expand/Merge 隐藏丢包，无爆音步进。
#[test]
fn jitter_buffer_wan_jitter_and_loss_adaptive() {
    let mut jb = make_jb();
    let mut seq = 0u32;
    let mut idx = 0u64;
    for _ in 0..4 {
        seq += 1;
        jb.push_packet(seq, 20, &sine_packet(idx)).unwrap();
        idx += 1;
    }
    let mut out = vec![0.0_f32; 960];
    let mut pending: Vec<(u64, u32, u64)> = Vec::new();
    let mut max_step = 0.0_f32;
    let mut prev: Option<f32> = None;
    let mut rng = 0x1234_5678u64;
    for tick in 0..3000u64 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let delay = (rng >> 33) % 7;
        seq += 1;
        idx += 1;
        if !seq.is_multiple_of(97) {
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
            jb.push_packet(s, 20, &sine_packet(i)).unwrap();
        }
        jb.pop_samples(&mut out).unwrap();
        if tick > 2 {
            for &x in &out {
                if let Some(p) = prev {
                    max_step = max_step.max((x - p).abs());
                }
                prev = Some(x);
            }
        } else {
            prev = out.last().copied();
        }
    }
    let st = jb.stats();
    assert!(max_step < 0.20, "抖动/PLC 拼接无爆音步进 {max_step}");
    assert!(
        st.target_buffer_ms >= 80,
        "目标水位不低于下限，实际 {}ms",
        st.target_buffer_ms
    );
    assert!(st.plc_concealed_frames >= 1, "丢包应 Expand 隐藏 {st:?}");
}

/// 初始整批 backlog（50 包=1 秒）：不丢弃、不崩溃，持续播放后
/// Accelerate 渐进回落到目标附近。
#[test]
fn jitter_buffer_initial_burst_drains_gradually() {
    let mut jb = make_jb();
    let dc = dc_packet(0.5);
    for seq in 1..=50u32 {
        jb.push_packet(seq, 20, &dc).unwrap();
    }
    assert_eq!(jb.stats().late_dropped_packets, 0, "初始 backlog 不丢弃");
    let mut out = vec![0.0_f32; 960];
    let mut seq = 50u32;
    for _ in 0..1500 {
        seq += 1;
        jb.push_packet(seq, 20, &dc).unwrap();
        jb.pop_samples(&mut out).unwrap();
    }
    assert!(out.iter().any(|&x| x > 0.1), "持续出声");
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(buffered_ms <= 200, "水位渐进回落，实际 {buffered_ms}ms");
}

/// 序号不连续（重连重置 / 长断流跳号）：flush 重锚定后继续出声，
/// 跳号计入 gap_skipped，不做秒级 Expand。
#[test]
fn jitter_buffer_seq_discontinuity_reanchors() {
    let mut jb = make_jb();
    let mut out = vec![0.0_f32; 960];
    for seq in 1000..1010u32 {
        jb.push_packet(seq, 20, &sine_packet(u64::from(seq)))
            .unwrap();
        jb.pop_samples(&mut out).unwrap();
    }
    // 长断流：序号跳 +1000。
    for seq in 2010..2020u32 {
        jb.push_packet(seq, 20, &sine_packet(u64::from(seq)))
            .unwrap();
        jb.pop_samples(&mut out).unwrap();
    }
    assert!(jb.stats().gap_skipped_packets >= 900, "跳号计数");
    assert!(out.iter().any(|&x| x.abs() > 0.1), "跳号后继续出声");
    // 重连重置：序号回到 1。
    for seq in 1..11u32 {
        jb.push_packet(seq, 20, &sine_packet(u64::from(seq) + 5000))
            .unwrap();
        jb.pop_samples(&mut out).unwrap();
    }
    assert!(out.iter().any(|&x| x.abs() > 0.1), "重置后继续出声");
}

/// 诊断落盘：`NNDESK_AUDIO_DUMP_WAV=<路径>` 时解码前 PCM 写入
/// 该路径、NetEq 后 PCM 写入派生 `-out` 路径，析构后两文件头
/// 合法且数据区非空（三路对照定位爆音段的回归锁）。
#[test]
fn jitter_buffer_audio_dump_wav_env() {
    let path =
        std::env::temp_dir().join(format!("nndesk-audio-dump-test-{}.wav", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // SAFETY: 测试进程内临时设置，结束即移除；并发构造的抖动缓冲
    // 至多把诊断 PCM 追加进同一临时文件，不影响断言。
    unsafe { std::env::set_var("NNDESK_AUDIO_DUMP_WAV", &path) };
    {
        let mut jb = make_jb();
        let mut out = vec![0.0_f32; 960];
        for seq in 1..=120u32 {
            jb.push_packet(seq, 20, &sine_packet(u64::from(seq)))
                .unwrap();
            jb.pop_samples(&mut out).unwrap();
        }
    }
    unsafe { std::env::remove_var("NNDESK_AUDIO_DUMP_WAV") };
    let out_path = path.with_file_name(format!(
        "{}-out.wav",
        path.file_stem().unwrap().to_string_lossy()
    ));
    let out_bytes = std::fs::read(&out_path).expect("NetEq 后落盘文件应存在");
    let _ = std::fs::remove_file(&out_path);
    assert!(
        out_bytes.len() > 44 && &out_bytes[0..4] == b"RIFF",
        "NetEq 后 WAV 数据区非空，实际 {} 字节",
        out_bytes.len()
    );
    let bytes = std::fs::read(&path).expect("落盘文件应存在");
    let _ = std::fs::remove_file(&path);
    assert!(
        bytes.len() > 44,
        "WAV 数据区非空，实际 {} 字节",
        bytes.len()
    );
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let data_len = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
    assert!(data_len > 0 && 44 + data_len <= bytes.len(), "头尺寸回填");
}

/// 解码电平诊断：满幅信号峰值贴满且削波计数非零，stats 取后清零。
#[test]
fn jitter_buffer_decoded_level_peak_and_clip() {
    let mut enc = OpusAudioEncoder::new_system_stereo().expect("系统编码器");
    let mut packet = Vec::new();
    let pcm = vec![1.0_f32; SYSTEM_FRAME_SAMPLES_PER_CHANNEL * 2];
    let mut jb = make_jb();
    let mut out = vec![0.0_f32; 960];
    for seq in 1..=60u32 {
        enc.encode_20ms_frame(&pcm, &mut packet).expect("编码");
        jb.push_packet(seq, 20, &packet).unwrap();
        jb.pop_samples(&mut out).unwrap();
    }
    let stats = jb.stats();
    assert!(
        stats.decoded_peak_milli >= 990,
        "满幅峰值应贴满，实际 {}",
        stats.decoded_peak_milli
    );
    assert!(stats.decoded_clip_samples > 0, "满幅应计削波样本");
    let cleared = jb.stats();
    assert_eq!(cleared.decoded_clip_samples, 0, "stats 取后削波清零");
    assert_eq!(cleared.decoded_peak_milli, 0, "stats 取后峰值清零");
}
