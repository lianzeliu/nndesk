//! RustDesk 式极简音频链路长时仿真（重写版回归）：
//! 发送端 Opus 256kbps 编码 -> 网络抖动/突发/丢包/乱序/时钟漂移 ->
//! ReceiveBuffer 按序解码 -> 大环形缓冲 -> 预缓冲门控渲染器（512 帧回调）。
//! 断言：起播后不反复欠载、波形无阶跃爆音、水位有界。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{f32::consts::TAU, sync::Arc};

use nndesk_application::{AppError, ports::media::AudioFrame};
use nndesk_media::audio::{
    OpusAudioEncoder, PacketDecoder, PacketMeta, ReceiveBuffer,
    player::{PlaybackPipeline, PlaybackSharedState, RealtimeAudioRenderer},
};

/// 确定性伪随机（LCG），仿真可复现。
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.0 >> 33
    }
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % ((hi - lo) as u64)) as i64
    }
}

/// 预编码 duration_sec 秒 440Hz 正弦 Opus 包（256kbps 立体声，与生产一致）。
fn encode_packets(duration_sec: usize) -> Vec<Vec<u8>> {
    let mut enc = OpusAudioEncoder::new_system_stereo().expect("编码器");
    let mut packets = Vec::with_capacity(duration_sec * 100);
    let mut payload = Vec::new();
    for i in 0..duration_sec * 100 {
        let mut pcm = vec![0.0f32; 480 * 2];
        for f in 0..480 {
            let t = (i * 480 + f) as f32 / 48_000.0;
            let v = (TAU * 440.0 * t).sin() * 0.5;
            pcm[f * 2] = v;
            pcm[f * 2 + 1] = v;
        }
        enc.encode_10ms_frame(&pcm, &mut payload).expect("编码");
        packets.push(payload.clone());
    }
    packets
}

struct SimResult {
    underrun_events: u64,
    plc_frames: u64,
    max_delta: f32,
    max_ring_frames: usize,
    played_frames: u64,
    silent_after_start_frames: u64,
}

/// 仿真：drift_ppm 正=发送端快；jitter_us 到达抖动幅度；loss_permille 丢包率。
fn simulate(duration_sec: usize, drift_ppm: i64, jitter_us: i64, loss_permille: u64) -> SimResult {
    simulate_burst(duration_sec, drift_ppm, jitter_us, loss_permille, 0)
}

/// burst_ms>0 时包按该周期攒齐突发到达（模拟中继批量转发）。
fn simulate_burst(
    duration_sec: usize,
    drift_ppm: i64,
    jitter_us: i64,
    loss_permille: u64,
    burst_ms: i64,
) -> SimResult {
    let packets = encode_packets(duration_sec);
    // 到达时刻表：发送间隔 10ms*(1+drift) + 抖动；突发模式每 30 包攒齐一起到。
    let mut rng = Lcg(0x1234_5678);
    let mut arrivals: Vec<(u64, u32)> = Vec::new();
    let mut lost = 0u64;
    for (i, _) in packets.iter().enumerate() {
        if rng.next() % 1000 < loss_permille {
            lost += 1;
            continue;
        }
        let send_us = (i as i64 * 10_000) + (i as i64 * 10_000 * drift_ppm) / 1_000_000;
        let mut arrive = send_us + rng.range(-jitter_us, jitter_us);
        if burst_ms > 0 {
            let period = burst_ms * 1_000;
            arrive = (arrive / period + 1) * period;
        }
        let arrive = arrive.max(0) as u64;
        arrivals.push((arrive, i as u32));
    }
    arrivals.sort();
    let _ = lost;

    let shared = Arc::new(PlaybackSharedState::new(48_000, 2, false, 1.0, None));
    let mut producer = shared.take_ring_producer().expect("producer");
    let mut renderer = RealtimeAudioRenderer::new(Arc::clone(&shared));
    let mut pipeline = PlaybackPipeline::new(48_000, 2).expect("pipeline");

    let total_us = duration_sec as u64 * 1_000_000;
    let callback_frames = 512usize;
    let callback_us = callback_frames as u64 * 1_000_000 / 48_000;
    let mut next_callback = callback_us;
    let mut next_arrival = 0usize;
    let mut out = vec![0.0f32; callback_frames * 2];
    let mut max_delta = 0.0f32;
    let mut last_sample = 0.0f32;
    let mut started = false;
    let mut silent_after_start = 0u64;
    let mut played = 0u64;
    let mut max_ring = 0usize;

    let mut now = 0u64;
    while now < total_us {
        now += 1_000; // 1ms 步进
        while next_arrival < arrivals.len() && arrivals[next_arrival].0 <= now {
            let (_, seq) = arrivals[next_arrival];
            next_arrival += 1;
            let frame = AudioFrame {
                seq,
                timestamp_us: u64::from(seq) * 10_000,
                sample_rate: 48_000,
                channels: 2,
                frame_ms: 10,
                discontinuity: false,
                stream_restart: false,
                payload: packets[seq as usize].clone(),
            };
            pipeline.push_frame_at(&frame, now);
        }
        pipeline.pump_into_ring(&mut producer, now);
        max_ring = max_ring.max(producer.available_read() / 2);
        if now >= next_callback {
            next_callback += callback_us;
            renderer.render_into_f32(&mut out);
            let energy: f32 = out.iter().map(|s| s.abs()).sum();
            if energy > 0.01 {
                started = true;
                played += callback_frames as u64;
            } else if started && now < duration_sec as u64 * 1_000_000 {
                silent_after_start += callback_frames as u64;
            }
            for frame in out.as_chunks::<2>().0 {
                max_delta = max_delta.max((frame[0] - last_sample).abs());
                last_sample = frame[0];
            }
        }
    }
    SimResult {
        underrun_events: shared.underrun_events(),
        plc_frames: pipeline.receive_stats().plc_concealed_frames,
        max_delta,
        max_ring_frames: max_ring,
        played_frames: played,
        silent_after_start_frames: silent_after_start,
    }
}

/// 10 分钟局域网仿真：±30ms 抖动、0.5% 丢包、发送端快 200ppm。
#[test]
fn ten_minute_lan_simulation_no_crackle() {
    let r = simulate(600, 200, 30_000, 5);
    assert_eq!(r.underrun_events, 0, "起播后不应欠载");
    assert_eq!(r.silent_after_start_frames, 0, "起播后不应静音断续");
    assert!(r.max_delta < 0.2, "波形阶跃过大: {}", r.max_delta);
    assert!(
        r.max_ring_frames < 48_000,
        "水位失控: {}",
        r.max_ring_frames
    );
    assert!(r.plc_frames > 0, "丢包应由 PLC 隐藏");
    assert!(r.played_frames > 500 * 48_000, "播放量不足");
}

/// 发送端慢 500ppm（极端晶振差）：10 分钟最多重缓冲一次，不反复爆音。
#[test]
fn slow_sender_drift_rebuffers_at_most_once() {
    let r = simulate(600, -500, 10_000, 0);
    assert!(r.underrun_events <= 1, "欠载次数 {}", r.underrun_events);
    assert!(r.max_delta < 0.2, "波形阶跃过大: {}", r.max_delta);
}

/// 预缓冲门控：环形缓冲不足 500ms 时静音，攒够后起播。
#[test]
fn prebuffer_gate_holds_until_500ms() {
    let packets = encode_packets(1);
    let shared = Arc::new(PlaybackSharedState::new(48_000, 2, false, 1.0, None));
    let mut producer = shared.take_ring_producer().expect("producer");
    let mut renderer = RealtimeAudioRenderer::new(Arc::clone(&shared));
    let mut pipeline = PlaybackPipeline::new(48_000, 2).expect("pipeline");
    let mut out = vec![0.0f32; 512 * 2];
    for seq in 0..20u32 {
        let frame = AudioFrame {
            seq,
            timestamp_us: u64::from(seq) * 10_000,
            sample_rate: 48_000,
            channels: 2,
            frame_ms: 10,
            discontinuity: false,
            stream_restart: false,
            payload: packets[seq as usize].clone(),
        };
        pipeline.push_frame_at(&frame, u64::from(seq) * 10_000);
    }
    pipeline.pump_into_ring(&mut producer, 200_000);
    renderer.render_into_f32(&mut out);
    assert!(out.iter().all(|s| *s == 0.0), "200ms 不应起播");
    for seq in 20..60u32 {
        let frame = AudioFrame {
            seq,
            timestamp_us: u64::from(seq) * 10_000,
            sample_rate: 48_000,
            channels: 2,
            frame_ms: 10,
            discontinuity: false,
            stream_restart: false,
            payload: packets[seq as usize].clone(),
        };
        pipeline.push_frame_at(&frame, u64::from(seq) * 10_000);
    }
    pipeline.pump_into_ring(&mut producer, 600_000);
    renderer.render_into_f32(&mut out);
    assert!(out.iter().any(|s| s.abs() > 0.01), "600ms 应起播");
}

/// 常量测试解码器：载荷单 f32，解码为 480 帧常量。
struct ConstDecoder;
impl PacketDecoder for ConstDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        out.clear();
        out.resize(480, f32::from_le_bytes(payload[..4].try_into().unwrap()));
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
        out.resize(n, -1.0);
        Ok(())
    }
}

/// 乱序重排、迟到丢弃、长缺口跳过、generation 重启、序号回绕。
#[test]
fn receive_buffer_reorder_late_gap_restart_wrap() {
    let mut rb = ReceiveBuffer::new(48_000, 1);
    let mut dec = ConstDecoder;
    let pkt = |v: f32| v.to_le_bytes().to_vec();
    // 乱序 0,2,1,3
    rb.push_packet_at(0, 10, &pkt(0.0), 0, &mut dec);
    rb.push_packet_at(2, 10, &pkt(2.0), 10_000, &mut dec);
    rb.push_packet_at(1, 10, &pkt(1.0), 20_000, &mut dec);
    rb.push_packet_at(3, 10, &pkt(3.0), 30_000, &mut dec);
    let mut dst = vec![0.0f32; 480 * 4];
    assert_eq!(rb.pop_pcm(&mut dst), 480 * 4);
    assert_eq!(dst[0], 0.0);
    assert_eq!(dst[480], 1.0);
    assert_eq!(dst[960], 2.0);
    // 迟到包丢弃
    rb.push_packet_at(2, 10, &pkt(9.0), 40_000, &mut dec);
    assert_eq!(rb.stats().late_dropped_packets, 1);
    // 长缺口：4..23 缺失，24 到达后 flush 超时 -> 不 PLC 长猜，整段跳过重置淡入
    rb.push_packet_at(24, 10, &pkt(24.0), 50_000, &mut dec);
    rb.flush_at(50_000 + 201_000, &mut dec);
    assert_eq!(rb.stats().plc_concealed_frames, 0);
    assert_eq!(rb.stats().skipped_gap_frames, 20);
    let mut dst = vec![0.0f32; 480];
    assert_eq!(rb.pop_pcm(&mut dst), 480);
    assert!(
        dst[0] < 24.0 && dst[479] > 20.0,
        "大缺口后应淡入: {} -> {}",
        dst[0],
        dst[479]
    );
    // generation 重启
    rb.push_packet_with_generation_at(0, 10, &pkt(7.0), 200_000, 1, &mut dec);
    rb.push_packet_with_generation_at(0, 10, &pkt(8.0), 210_000, 2, &mut dec);
    assert_eq!(rb.stats().sequence_resets, 1);
    // 序号回绕
    let mut rb2 = ReceiveBuffer::new(48_000, 1);
    rb2.push_packet_at(u32::MAX, 10, &pkt(1.0), 0, &mut dec);
    rb2.push_packet_at(0, 10, &pkt(2.0), 10_000, &mut dec);
    rb2.push_packet_at(1, 10, &pkt(3.0), 20_000, &mut dec);
    let mut dst = vec![0.0f32; 480 * 3];
    assert_eq!(rb2.pop_pcm(&mut dst), 480 * 3);
    assert_eq!(dst[960], 3.0);
}

/// 中继 100ms 批量突发到达：预缓冲吸收，起播后零欠载零静音。
#[test]
fn relay_burst_100ms_no_crackle() {
    let r = simulate_burst(120, 0, 5_000, 0, 100);
    assert_eq!(r.underrun_events, 0);
    assert_eq!(r.silent_after_start_frames, 0);
    assert!(r.max_delta < 0.2, "波形阶跃过大: {}", r.max_delta);
}

/// 可靠流重置丢陈旧：缺口快速补齐跳过，迟到旧包丢弃不回头拼接。
#[test]
fn stream_reset_gap_resolves_fast() {
    let mut rb = ReceiveBuffer::new(48_000, 1);
    let mut dec = ConstDecoder;
    let pkt = |v: f32| v.to_le_bytes().to_vec();
    rb.push_packet_at(0, 10, &pkt(0.0), 0, &mut dec);
    // 1 号随流重置被丢弃，2..=10 在新流到达；攒够 6 包即补齐不等超时。
    for seq in 2..=10u32 {
        rb.push_packet_at(seq, 10, &pkt(seq as f32), u64::from(seq) * 10_000, &mut dec);
    }
    assert_eq!(rb.stats().plc_concealed_frames, 1);
    rb.push_packet_at(1, 10, &pkt(1.0), 200_000, &mut dec);
    assert_eq!(rb.stats().late_dropped_packets, 1);
    let mut dst = vec![0.0f32; 480 * 10];
    assert_eq!(rb.pop_pcm(&mut dst), 480 * 10);
}

/// 采集不连续/流重开标志：不 PLC 硬补，流重开干净重置序号。
#[test]
fn discontinuity_and_stream_restart_skip_plc() {
    let mut rb = ReceiveBuffer::new(48_000, 1);
    let mut dec = ConstDecoder;
    let pkt = |v: f32| v.to_le_bytes().to_vec();
    rb.push_packet_at(0, 10, &pkt(1.0), 0, &mut dec);
    // 1..=2 缺失，3 号带不连续标志：跳过缺口不 PLC
    rb.push_packet_with_flags_at(
        3,
        10,
        &pkt(1.0),
        30_000,
        PacketMeta {
            generation: None,
            discontinuity: true,
            stream_restart: false,
        },
        &mut dec,
    );
    rb.flush_at(30_000 + 201_000, &mut dec);
    assert_eq!(rb.stats().plc_concealed_frames, 0);
    assert_eq!(rb.stats().skipped_gap_frames, 2);
    // 流重开首帧序号回跳：重置而非当大缺口
    rb.push_packet_with_flags_at(
        0,
        10,
        &pkt(2.0),
        300_000,
        PacketMeta {
            generation: None,
            discontinuity: false,
            stream_restart: true,
        },
        &mut dec,
    );
    assert_eq!(rb.stats().sequence_resets, 1);
    assert_eq!(rb.stats().plc_concealed_frames, 0);
}
