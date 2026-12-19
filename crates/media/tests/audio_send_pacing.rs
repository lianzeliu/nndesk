//! 被控端发送定速回归测试：
//! - 提前到达的帧等到 20ms 节拍点才放行（5ms 相位容差内立即放行），
//!   突发投递被摊平为节拍网格；
//! - 静音只在真停滞（节拍后宽限两拍仍无帧）时补，序号与时间戳
//!   严格连续，后续真实帧不重号；单次抖动迟到绝不插入静音；
//! - 节拍相位 PLL 跟踪采集时钟：±1000ppm 漂移长时仿真零静音插入；
//! - 迟到超过宽限不追赶突发，节拍网格重新对齐；
//! - 采集层丢帧缺口保留给接收端 PLC，采集器重建序号归零时线上连续；
//! - 静音模板是合法 20ms 立体声 Opus 包且解出近静音；
//! - 系统音频编码器 DTX 关闭、启动重试退避有界（原采集节奏测试迁移保留）。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_media::audio::{
    AudioSendPacer, OPUS_FRAME_SAMPLES_PER_CHANNEL, OpusAudioDecoder, OpusAudioEncoder,
    SYSTEM_FRAME_SAMPLES_PER_CHANNEL, system_silence_opus_payload,
};

/// 构造 20ms 节拍定速器并发送首帧锚定网格（首帧序号 1、时间戳 1_000_000）。
fn anchored_pacer() -> AudioSendPacer {
    let mut pacer = AudioSendPacer::new(Duration::from_millis(20));
    assert_eq!(pacer.next_deadline(), None, "首帧前节拍未锚定");
    assert_eq!(
        pacer.take_silence_frame(Duration::from_millis(100)),
        None,
        "首帧前不补静音"
    );
    assert_eq!(
        pacer.take_real_frame(Duration::ZERO, 1, 1_000_000),
        Some(1),
        "首帧立即发送并沿用采集序号"
    );
    assert_eq!(pacer.next_deadline(), Some(Duration::from_millis(20)));
    pacer
}

/// 验证提前帧被持有到节拍点：突发连到三帧也只能逐拍放行，不突发；
/// 5ms 相位容差内到达的帧立即放行，不为等节拍点人为引入相位敏感。
#[test]
fn early_frames_wait_for_beat_grid() {
    let mut pacer = anchored_pacer();
    // t=1ms 突发到达：提前超过容差，必须等节拍点。
    pacer.note_arrival(Duration::from_millis(1));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(1), 2, 1_020_000),
        None
    );
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(14), 2, 1_020_000),
        None,
        "提前 6ms 超出容差仍持有"
    );
    // t=16ms 提前 4ms 在容差内：立即放行，下一节拍按相位误差微调。
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(16), 2, 1_020_000),
        Some(2)
    );
    let deadline = pacer.next_deadline().expect("节拍已锚定");
    assert!(
        deadline > Duration::from_millis(37) && deadline < Duration::from_millis(40),
        "相位误差 -19ms 钳位后修正约 -2.4ms，实际 {deadline:?}"
    );
    // 下一帧紧跟突发到达仍须等其节拍点（容差外）。
    pacer.note_arrival(Duration::from_millis(17));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(17), 3, 1_040_000),
        None
    );
    assert_eq!(pacer.take_real_frame(deadline, 3, 1_040_000), Some(3));
}

/// 验证静音只在真停滞时补：节拍点与宽限内绝不插入静音硬拼接，
/// 宽限两拍后才补一帧，序号连续、时间戳递增一帧长，
/// 静音后真实帧整体后移不重号。
#[test]
fn silence_fill_keeps_seq_and_timestamp_continuous() {
    let mut pacer = anchored_pacer();
    assert_eq!(pacer.silence_deadline(), Some(Duration::from_millis(60)));
    assert_eq!(
        pacer.take_silence_frame(Duration::from_millis(20)),
        None,
        "节拍点不补静音"
    );
    assert_eq!(
        pacer.take_silence_frame(Duration::from_millis(59)),
        None,
        "宽限内不补静音"
    );
    let stamp = pacer
        .take_silence_frame(Duration::from_millis(60))
        .expect("宽限后补静音");
    assert_eq!(stamp.seq, 2);
    assert_eq!(stamp.timestamp_us, 1_020_000);
    assert_eq!(pacer.silence_inserted(), 1);
    let stamp = pacer
        .take_silence_frame(Duration::from_millis(80))
        .expect("连续停滞逐拍补");
    assert_eq!(stamp.seq, 3);
    assert_eq!(stamp.timestamp_us, 1_040_000);
    // 采集序号仍是 2（采集层没产出），线上必须后移到 4。
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(100), 2, 1_060_000),
        Some(4)
    );
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(120), 3, 1_080_000),
        Some(5)
    );
}

/// 验证单次抖动迟到不插入静音：帧晚到一拍半仍直接发送，
/// 序号连续且静音计数为零（旧行为此处硬插入 20ms 静音咔哒）。
#[test]
fn jitter_late_frame_never_inserts_silence() {
    let mut pacer = anchored_pacer();
    pacer.note_arrival(Duration::from_millis(50));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(50), 2, 1_020_000),
        Some(2)
    );
    assert_eq!(pacer.silence_inserted(), 0);
}

/// 验证迟到超过宽限不追赶：只发当前帧、网格以当前时刻重新对齐，
/// 积压帧随后逐拍放行而非连发；长时饿死后也只补一帧静音。
#[test]
fn late_frame_realigns_grid_without_burst() {
    let mut pacer = anchored_pacer();
    // 下一拍 20ms，帧到 95ms 才到（迟到超过宽限）：立即发，网格对齐到 115ms。
    pacer.note_arrival(Duration::from_millis(95));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(95), 2, 1_020_000),
        Some(2)
    );
    assert_eq!(pacer.next_deadline(), Some(Duration::from_millis(115)));
    // 积压的下一帧不能紧跟连发，必须等新节拍点。
    pacer.note_arrival(Duration::from_millis(96));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(96), 3, 1_040_000),
        None
    );
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(115), 3, 1_040_000),
        Some(3)
    );

    // 泵被饿死 500ms 后醒来无帧：只补一帧静音并重新对齐，不倾泻 25 帧。
    let mut pacer = anchored_pacer();
    let stamp = pacer
        .take_silence_frame(Duration::from_millis(500))
        .expect("饿死后补一帧");
    assert_eq!(stamp.seq, 2);
    assert_eq!(pacer.next_deadline(), Some(Duration::from_millis(520)));
}

/// 验证迟到帧的相位误差被 PLL 部分吸收：下一节拍按误差 1/8 后移，
/// 长期平均速率跟踪采集时钟而非固定网格对抗漂移。
#[test]
fn small_lateness_returns_to_fixed_grid() {
    let mut pacer = anchored_pacer();
    // 20ms 节拍的帧 35ms 才到（迟到 15ms）：下一拍 40+15/8≈41.9ms。
    pacer.note_arrival(Duration::from_millis(35));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(35), 2, 1_020_000),
        Some(2)
    );
    let deadline = pacer.next_deadline().expect("节拍已锚定");
    assert!(
        deadline > Duration::from_millis(41) && deadline < Duration::from_millis(42),
        "PLL 修正后节拍 {deadline:?}"
    );
}

/// 长时漂移仿真：采集时钟 ±1000ppm、到达抖动 ±6ms，模拟泵的
/// 到达/持有/静音判定全流程 10 分钟（30000 帧）。
/// 断言零静音插入、序号严格连续、发送延迟有界——旧固定网格在
/// 100ppm 下约 200 秒必插入一帧静音或溢出丢帧硬拼接。
#[test]
fn pacer_tracks_capture_clock_drift_without_silence() {
    for drift_ppm in [-1000i64, -500, 500, 1000] {
        let mut pacer = AudioSendPacer::new(Duration::from_millis(20));
        let interval_us = 20_000f64 * (1.0 + drift_ppm as f64 / 1_000_000.0);
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut pending: std::collections::VecDeque<(u32, u64)> = std::collections::VecDeque::new();
        let mut last_sent_seq = 0u32;
        let mut max_queue = 0usize;
        let mut now_us = 0u64;
        for k in 0..30_000u64 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let jitter_us = ((rng >> 33) % 12_001) as i64 - 6_000;
            let arrival_us = (k as f64 * interval_us) as i64 + jitter_us;
            let arrival = Duration::from_micros(arrival_us.max(0) as u64);
            // 静音判定：宽限到期且无待发帧才补（泵的真实顺序）。
            if pending.is_empty()
                && let Some(deadline) = pacer.silence_deadline()
                && deadline <= arrival
            {
                let stamp = pacer.take_silence_frame(deadline).expect("宽限到期补静音");
                assert_eq!(stamp.seq, last_sent_seq + 1);
                last_sent_seq = stamp.seq;
            }
            pacer.note_arrival(arrival);
            pending.push_back(((k + 1) as u32, 1_000_000 + k * 20_000));
            max_queue = max_queue.max(pending.len());
            // 泵循环：能发的立即发，提前帧持有到节拍点（虚拟时间推进，
            // 但不超过下一帧到达时刻，避免把未来帧提前消费）。
            loop {
                let Some(&(seq, ts)) = pending.front() else {
                    break;
                };
                let send_at = Duration::from_micros(now_us).max(arrival);
                match pacer.take_real_frame(send_at, seq, ts) {
                    Some(sent) => {
                        assert_eq!(sent, last_sent_seq + 1, "序号严格连续 drift={drift_ppm}");
                        last_sent_seq = sent;
                        pending.pop_front();
                        now_us = send_at.as_micros() as u64;
                    }
                    None => {
                        // 持有到节拍点；若节拍点在下一帧到达之后，
                        // 本轮先停（队列暂存），下轮再发。
                        let deadline = pacer.next_deadline().expect("节拍已锚定");
                        let next_arrival_us = ((k + 1) as f64 * interval_us) as i64 - 6_000;
                        if (deadline.as_micros() as i64) <= next_arrival_us {
                            now_us = deadline.as_micros() as u64;
                            continue;
                        }
                        break;
                    }
                }
            }
        }
        assert_eq!(
            pacer.silence_inserted(),
            0,
            "drift={drift_ppm}ppm 10 分钟零静音插入"
        );
        assert!(max_queue <= 3, "drift={drift_ppm} 队列有界 {max_queue}");
    }
}

/// 验证采集层丢帧缺口原样保留（接收端 PLC 可见），
/// 采集器重建序号归零时线上序号连续、不触发接收端流重置。
#[test]
fn capturer_drop_gap_preserved_and_rebuild_seq_continuous() {
    let mut pacer = anchored_pacer();
    // 采集序号 2、3 被队列丢弃，下一帧是 4：线上缺口 2、3 必须保留。
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(20), 4, 1_060_000),
        Some(4)
    );
    // 采集器重建后序号从 1 重新开始：线上接续为 5、6。
    pacer.reset_beat();
    assert_eq!(pacer.next_deadline(), None, "重建后节拍解除锚定");
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(1_000), 1, 2_000_000),
        Some(5),
        "重建首帧立即发送且序号连续"
    );
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(1_020), 2, 2_020_000),
        Some(6)
    );
}

/// 验证静音模板不可用时的跳拍降级：只推进网格、不消耗序号，
/// 下一真实帧序号与上一帧仍连续（缺口只剩时间、没有序号洞）。
#[test]
fn skip_beat_advances_grid_without_consuming_seq() {
    let mut pacer = anchored_pacer();
    pacer.skip_beat(Duration::from_millis(10));
    assert_eq!(
        pacer.next_deadline(),
        Some(Duration::from_millis(20)),
        "未到节拍点跳拍无效"
    );
    pacer.skip_beat(Duration::from_millis(20));
    assert_eq!(pacer.next_deadline(), Some(Duration::from_millis(40)));
    assert_eq!(
        pacer.take_real_frame(Duration::from_millis(40), 2, 1_040_000),
        Some(2)
    );
}

/// 验证静音模板是合法 20ms 立体声 Opus 包：可重复解码、
/// 每声道 960 样本且波形为近静音，补帧不会在接收端拼出爆音。
#[test]
fn silence_payload_template_decodes_to_silence() {
    let payload = system_silence_opus_payload().expect("生成静音模板");
    assert!(payload.len() > 1, "静音模板不得是 DTX 1 字节包");
    let mut decoder = OpusAudioDecoder::new(2).expect("初始化解码器");
    let mut pcm = Vec::new();
    for _ in 0..10 {
        let per_channel = decoder.decode(&payload, &mut pcm).expect("模板可重复解码");
        assert_eq!(per_channel, SYSTEM_FRAME_SAMPLES_PER_CHANNEL);
        assert_eq!(pcm.len(), SYSTEM_FRAME_SAMPLES_PER_CHANNEL * 2);
        let peak = pcm.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(peak < 0.01, "静音模板解出峰值 {peak}，不是近静音");
    }
}

/// 验证系统音频编码器关闭 DTX：持续静音 500ms 后每帧仍为正常编码包（>1 字节），
/// 不被压成解码端只能 PLC 隐藏的 1 字节 DTX 包；麦克风编码器保留 DTX。
#[test]
fn system_encoder_disables_dtx_while_microphone_keeps_it() {
    let mut system = OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声编码器");
    assert!(!system.is_dtx_enabled(), "系统音频严禁开启 DTX");
    let silence = vec![0.0_f32; OPUS_FRAME_SAMPLES_PER_CHANNEL * 4];
    let mut packet = Vec::new();
    for frame_idx in 0..50 {
        system
            .encode_20ms_frame(&silence, &mut packet)
            .expect("静音帧编码成功");
        assert!(
            packet.len() > 1,
            "第 {frame_idx} 帧静音被 DTX 压成 {} 字节包",
            packet.len()
        );
    }

    let microphone = OpusAudioEncoder::new_microphone_mono().expect("初始化麦克风编码器");
    assert!(microphone.is_dtx_enabled(), "麦克风语音保留 DTX");
}

/// 验证音频启动重试退避：首次失败短退避快速恢复、逐次翻倍且有上限，
/// 避免旧固定 2s 退避叠加两次失败造成 5~6s 无声。
#[test]
fn audio_startup_retry_backoff_is_short_and_capped() {
    use nndesk_media::audio::audio_startup_retry_backoff;
    assert_eq!(audio_startup_retry_backoff(0), Duration::from_millis(150));
    assert_eq!(audio_startup_retry_backoff(1), Duration::from_millis(150));
    assert_eq!(audio_startup_retry_backoff(2), Duration::from_millis(300));
    assert_eq!(audio_startup_retry_backoff(3), Duration::from_millis(600));
    assert_eq!(audio_startup_retry_backoff(4), Duration::from_millis(1_000));
    assert_eq!(
        audio_startup_retry_backoff(100),
        Duration::from_millis(1_000)
    );
}
