//! 确定性整形链路（shaped-link）Relay 节奏、首帧 IDR 保护与参考链恢复回归测试：
//! 直接驱动生产 `VideoFrameBacklog`、`SenderRecoveryCoordinator`、`GopStreamEstimator` 与
//! 发送预算准入/排空状态转换函数，覆盖 500/1000/2000 kbps × 400/600/800 ms RTT。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{
    DatagramPacket, FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec,
};
use nndesk_transport::{
    GopStreamEstimator, IdrNeededCallback, QueuedVideoFrame, SenderDeferredOutcome,
    SenderFrameSelection, SenderRecoveryCoordinator, VideoFrameBacklog, VideoQueueConfig,
    VideoWriteOutcome,
    video_gop_stream::{
        GopBudgetStep, GopBudgetWaitCtx, GopPacingSample, confirm_first_idr_drain_if_complete,
        evaluate_gop_budget_step, wait_for_gop_send_budget,
    },
    video_idr_demand::{RELAY_QUEUE_TARGET, compute_relay_link_pacing, relay_delta_deadline},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// 构造测试用视频帧头。
fn make_header(seq: u64, keyframe: bool, payload_len: usize) -> VideoFrameHeader {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    VideoFrameHeader::new(
        seq,
        seq.saturating_mul(16_666),
        0,
        WireVideoCodec::Hevc,
        flags,
        payload_len as u32,
    )
}

/// 构造测试用待发帧。
fn make_frame(seq: u64, keyframe: bool, payload_len: usize, at: Instant) -> QueuedVideoFrame {
    QueuedVideoFrame {
        header: make_header(seq, keyframe, payload_len),
        payload: Bytes::from(vec![0x22; payload_len]),
        enqueued_at: at,
    }
}

/// 构造真实 `IdrNeededCallback` 并返回可原子断言的调用计数器，确保回调计数来自生产状态机触发。
fn counting_callback() -> (IdrNeededCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let callback: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (callback, count)
}

/// 建立不依赖外部中继的真实 Iroh QUIC 环回连接，供端到端线缆测试复用。
async fn shaped_link_loopback_pair() -> (
    iroh::Endpoint,
    iroh::Endpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
) {
    use iroh::{Endpoint, RelayMode, endpoint::presets};
    use nndesk_protocol::PROTOCOL_ALPN;

    let server_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let address = server_ep.addr();
    let accept = tokio::spawn(async move {
        let conn = server_ep.accept().await.unwrap().await.unwrap();
        (server_ep, conn)
    });
    let client = client_ep.connect(address, PROTOCOL_ALPN).await.unwrap();
    let (server_ep, server) = accept.await.unwrap();
    (server_ep, client_ep, client, server)
}

/// 完成反馈数据报的 QUIC 发送、29 字节编解码与发送端句柄吸收。
async fn exchange_feedback_datagram(
    server: &iroh::endpoint::Connection,
    client: &iroh::endpoint::Connection,
    feedback: &nndesk_transport::video_sender::SenderFeedbackHandle,
    packet: DatagramPacket,
    now: Instant,
) -> bool {
    let encoded = packet.to_bytes().unwrap();
    assert_eq!(encoded.len(), 29);
    server
        .send_datagram(Bytes::from(encoded))
        .expect("feedback datagram send");
    let wire = tokio::time::timeout(Duration::from_secs(5), client.read_datagram())
        .await
        .expect("feedback datagram timeout")
        .expect("feedback datagram receive");
    assert_eq!(wire.len(), 29);
    feedback.ingest_datagram(&DatagramPacket::decode(&wire).unwrap(), now)
}

/// 在 500/1000/2000 kbps × 400/600/800 ms RTT 组合下使用生产队列、恢复协调器、估算器与预算状态转换模拟：
/// 断言首帧 2×80ms 预算 IDR 完整送达、冗余 IDR 在保护期延迟并合并、增量突发期间最老待发年龄 <= 160ms、
/// 估算未排空字节 <= 80ms 预算、实际队列零丢帧且无 IDR 回调风暴。
#[test]
fn shaped_relay_links_keep_pacing_bounded_with_first_idr_and_real_queue() {
    assert_eq!(RELAY_QUEUE_TARGET, Duration::from_millis(80));
    assert_eq!(relay_delta_deadline(), Duration::from_millis(160));

    for kbps in [500_u32, 1_000, 2_000] {
        for rtt_ms in [400_u64, 600, 800] {
            let rtt = Duration::from_millis(rtt_ms);
            let pacing = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 1, kbps);
            let expected_bps = u64::from(kbps) * 1_000 / 8;
            let expected_budget = (expected_bps * 80).div_ceil(1_000);
            assert_eq!(pacing.slot_bps, expected_bps);
            assert_eq!(pacing.budget_bytes, expected_budget);

            let t0 = Instant::now();
            let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            {
                let mut guard = backlog.lock().expect("backlog");
                guard.update_link_state(rtt, TransportPathKind::Relay);
                guard.update_target_bitrate(kbps);
            }
            let shared_skip_flag = AtomicBool::new(false);
            let (on_idr_needed, callback_count) = counting_callback();
            let mut recovery = SenderRecoveryCoordinator::new();
            let mut estimator = GopStreamEstimator::new(t0);

            // 首帧完整 IDR 设为 2 倍 80ms 预算，真实耦合速率下恰好 160ms 排空；
            // 出队、选择确认与排空保护启动全部走生产协调器，绝不手工设置抑制状态。
            let first_idr_bytes = (expected_budget * 2) as usize;
            let first_kf = make_frame(1, true, 1_024, t0);
            assert!(
                backlog
                    .lock()
                    .expect("backlog")
                    .push(first_kf, t0)
                    .is_empty()
            );
            let first_outcome = backlog.lock().expect("backlog").dequeue_for_sender(t0);
            assert!(!first_outcome.chain_broken);
            assert!(first_outcome.keyframe_repairs_chain);
            assert_eq!(first_outcome.oldest_pending_lag, Duration::ZERO);
            let (first_frame, first_keepalive) = first_outcome.frame.expect("first keyframe");
            assert_eq!(first_frame.header.frame_seq, 1);
            match recovery.handle_dequeued_frame(
                &backlog,
                first_frame,
                first_keepalive,
                t0,
                &shared_skip_flag,
                &on_idr_needed,
            ) {
                SenderFrameSelection::Ready {
                    frame,
                    keyframe_repairs_chain,
                    ..
                } => {
                    assert_eq!(frame.header.frame_seq, 1);
                    assert!(keyframe_repairs_chain);
                }
                other => panic!("首帧 IDR 必须立即进入就绪选择: {other:?}"),
            }
            estimator.record_written(first_idr_bytes, true, t0, pacing.slot_bps);
            recovery.record_frame_write_success(&backlog, true, false, true, &shared_skip_flag);
            assert!(!recovery.begin_cycle(&backlog, t0, &shared_skip_flag, &on_idr_needed));
            assert!(recovery.is_recovery_suppressed());
            assert!(!backlog.lock().expect("backlog").has_delivered_first_frame());

            let redundant_t = t0 + Duration::from_millis(50);
            {
                let mut guard = backlog.lock().expect("backlog");
                let _ = guard.push(make_frame(2, true, 1_024, redundant_t), redundant_t);
                assert!(!guard.should_preempt_in_flight(true));
                assert!(!guard.should_preempt_awaiting_ack());
            }
            assert!(!recovery.begin_cycle(
                &backlog,
                redundant_t,
                &shared_skip_flag,
                &on_idr_needed,
            ));
            let redundant_outcome = backlog
                .lock()
                .expect("backlog")
                .dequeue_for_sender(redundant_t);
            assert!(!redundant_outcome.chain_broken);
            let (redundant_frame, redundant_keepalive) =
                redundant_outcome.frame.expect("redundant keyframe");
            match recovery.handle_dequeued_frame(
                &backlog,
                redundant_frame,
                redundant_keepalive,
                redundant_t,
                &shared_skip_flag,
                &on_idr_needed,
            ) {
                SenderFrameSelection::Deferred => {}
                other => panic!("首帧排空保护期间新 IDR 必须被延迟: {other:?}"),
            }
            assert!(recovery.has_deferred_keyframe());
            assert_eq!(callback_count.load(Ordering::SeqCst), 0);

            assert!(!confirm_first_idr_drain_if_complete(
                &backlog,
                &estimator,
                t0 + Duration::from_millis(159),
                pacing.slot_bps,
            ));
            assert!(confirm_first_idr_drain_if_complete(
                &backlog,
                &estimator,
                t0 + Duration::from_millis(160),
                pacing.slot_bps,
            ));
            let drain_now = t0 + Duration::from_millis(160);
            assert!(!recovery.release_protection_if_ready(
                &backlog,
                drain_now,
                &shared_skip_flag,
                &on_idr_needed,
            ));
            assert!(!recovery.is_recovery_suppressed());
            match recovery.resolve_deferred_keyframe(&backlog, drain_now) {
                SenderDeferredOutcome::Ready {
                    frame,
                    is_keepalive,
                } => {
                    assert_eq!(frame.header.frame_seq, 2);
                    assert_eq!(frame.enqueued_at, drain_now);
                    match recovery.handle_dequeued_frame(
                        &backlog,
                        frame,
                        is_keepalive,
                        drain_now,
                        &shared_skip_flag,
                        &on_idr_needed,
                    ) {
                        SenderFrameSelection::Ready {
                            keyframe_repairs_chain,
                            ..
                        } => assert!(keyframe_repairs_chain),
                        other => panic!("首帧排空后延迟 IDR 必须进入就绪选择: {other:?}"),
                    }
                }
                other => panic!("首帧排空后延迟 IDR 必须可解析: {other:?}"),
            }
            assert!(!recovery.has_deferred_keyframe());
            assert!(backlog.lock().expect("backlog").has_delivered_first_frame());
            assert_eq!(callback_count.load(Ordering::SeqCst), 0);

            // 稳态增量突发：每 300ms 突发 4 帧、每帧为 80ms 预算的 1/2（总 2 倍预算），
            // 全部走生产 VideoFrameBacklog 出队/剪枝、SenderRecoveryCoordinator 选择恢复与 GopPacingSample 准入裁决。
            let frame_bytes = (expected_budget / 2).max((VIDEO_FRAME_HEADER_SIZE + 64) as u64);
            assert!(frame_bytes <= expected_budget);
            let payload_len = frame_bytes as usize - VIDEO_FRAME_HEADER_SIZE;
            let sample = GopPacingSample {
                slot_bps: pacing.slot_bps,
                budget_bytes: expected_budget,
                route_changed: false,
                strict_relay_pacing: true,
            };
            let mut sim_now = t0 + Duration::from_millis(200);
            let t_end = t0 + Duration::from_millis(2_200);
            let mut next_burst = sim_now;
            let mut held: Option<QueuedVideoFrame> = None;
            let mut seq = 100_u64;
            let mut sent_deltas = 0_u32;
            let mut max_unsent = 0_u64;
            let mut max_pending_age = Duration::ZERO;

            loop {
                let queue_empty = backlog.lock().expect("backlog").is_empty();
                if sim_now > t_end && held.is_none() && queue_empty {
                    break;
                }

                assert!(!recovery.begin_cycle(
                    &backlog,
                    sim_now,
                    &shared_skip_flag,
                    &on_idr_needed,
                ));
                let unsent = estimator.estimated_unsent_bytes(sim_now, pacing.slot_bps);
                max_unsent = max_unsent.max(unsent);
                assert!(
                    unsent <= expected_budget,
                    "{kbps}kbps/{rtt_ms}ms 估算未排空字节 {unsent} 超过 80ms 预算 {expected_budget}"
                );

                let queue_lag = backlog.lock().expect("backlog").oldest_pending_lag(sim_now);
                max_pending_age = max_pending_age.max(queue_lag);
                assert!(
                    queue_lag <= relay_delta_deadline(),
                    "{kbps}kbps/{rtt_ms}ms 队列最老待发年龄 {queue_lag:?} 超过 160ms"
                );

                if let Some(frame) = held.as_ref() {
                    let age = sim_now.saturating_duration_since(frame.enqueued_at);
                    max_pending_age = max_pending_age.max(age);
                    assert!(
                        age <= relay_delta_deadline(),
                        "{kbps}kbps/{rtt_ms}ms 等待中增量年龄 {age:?} 超过 160ms"
                    );
                    let remaining = relay_delta_deadline().saturating_sub(age);
                    match evaluate_gop_budget_step(&sample, unsent, frame_bytes, remaining) {
                        GopBudgetStep::Ready => {
                            let _ = held.take();
                            estimator.record_written(
                                frame_bytes as usize,
                                false,
                                sim_now,
                                pacing.slot_bps,
                            );
                            recovery.record_frame_write_success(
                                &backlog,
                                false,
                                false,
                                false,
                                &shared_skip_flag,
                            );
                            sent_deltas += 1;
                            let after = estimator.estimated_unsent_bytes(sim_now, pacing.slot_bps);
                            max_unsent = max_unsent.max(after);
                            assert!(
                                after <= expected_budget,
                                "{kbps}kbps/{rtt_ms}ms 写入后未排空 {after} 超过预算 {expected_budget}"
                            );
                        }
                        GopBudgetStep::Wait(_) => {}
                        GopBudgetStep::Drop => {
                            panic!("{kbps}kbps/{rtt_ms}ms 稳态整形链路不应触发增量丢弃");
                        }
                    }
                }

                if held.is_none() {
                    let outcome = backlog.lock().expect("backlog").dequeue_for_sender(sim_now);
                    let post_lag = outcome.oldest_pending_lag;
                    max_pending_age = max_pending_age.max(post_lag);
                    assert!(
                        post_lag <= relay_delta_deadline(),
                        "{kbps}kbps/{rtt_ms}ms 出队后最老待发年龄 {post_lag:?} 超过 160ms"
                    );
                    assert!(
                        !outcome.chain_broken,
                        "{kbps}kbps/{rtt_ms}ms 稳态整形链路不应产生断链恢复需求"
                    );
                    if let Some((frame, is_keepalive)) = outcome.frame {
                        let age = sim_now.saturating_duration_since(frame.enqueued_at);
                        max_pending_age = max_pending_age.max(age);
                        assert!(age <= relay_delta_deadline());
                        match recovery.handle_dequeued_frame(
                            &backlog,
                            frame,
                            is_keepalive,
                            sim_now,
                            &shared_skip_flag,
                            &on_idr_needed,
                        ) {
                            SenderFrameSelection::Ready {
                                frame,
                                keyframe_repairs_chain,
                                ..
                            } => {
                                assert!(!keyframe_repairs_chain);
                                held = Some(frame);
                            }
                            SenderFrameSelection::SkippedDelta => {
                                panic!("{kbps}kbps/{rtt_ms}ms 稳态整形链路不应跳过增量帧");
                            }
                            SenderFrameSelection::Deferred => {
                                panic!("{kbps}kbps/{rtt_ms}ms 稳态链路不应出现延迟关键帧");
                            }
                        }
                    }
                }

                if sim_now >= next_burst && sim_now <= t_end {
                    let mut guard = backlog.lock().expect("backlog");
                    for _ in 0..4 {
                        seq += 1;
                        let evicted =
                            guard.push(make_frame(seq, false, payload_len, sim_now), sim_now);
                        assert!(
                            evicted.is_empty(),
                            "{kbps}kbps/{rtt_ms}ms 稳态突发不应溢出生产队列：{evicted:?}"
                        );
                    }
                    drop(guard);
                    next_burst += Duration::from_millis(300);
                }
                sim_now += Duration::from_millis(1);
            }

            assert!(sent_deltas > 0);
            assert!(max_unsent <= expected_budget);
            assert!(max_pending_age <= Duration::from_millis(160));
            assert!(max_pending_age > Duration::ZERO);
            let (metrics, drop_demand, queue_empty) = {
                let mut guard = backlog.lock().expect("backlog");
                let maintenance = guard.maintain_for_sender(sim_now);
                (guard.metrics(), maintenance.chain_broken, guard.is_empty())
            };
            assert!(queue_empty);
            assert_eq!(metrics.total_send_drops(), 0);
            assert_eq!(metrics.reset_in_flight_streams, 0);
            assert!(!drop_demand);
            assert!(!recovery.idr_state().is_skipping_deltas());
            assert!(!shared_skip_flag.load(Ordering::Acquire));
            assert_eq!(callback_count.load(Ordering::SeqCst), 0);
        }
    }
}

/// 多秒级首帧 IDR 排空期间持续拒绝增量帧：验证生产 `SenderRecoveryCoordinator` 只保留一个待触发恢复需求、
/// 不触发任何回调、不产生 0ms 空转唤醒；排空确认后经生产释放步骤只补发一次回调；
/// 并验证生产等待循环可被取消令牌迅速中断。
#[tokio::test]
async fn multi_second_first_idr_suppresses_rejected_deltas_and_cancels_promptly() {
    let t0 = Instant::now();
    let rtt = Duration::from_millis(600);
    let pacing = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 1, 350);
    assert_eq!(pacing.slot_bps, 43_750);

    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 2,
        ..VideoQueueConfig::default()
    })));
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.update_link_state(rtt, TransportPathKind::Relay);
        guard.update_target_bitrate(350);
    }
    let shared_skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();
    let mut estimator = GopStreamEstimator::new(t0);
    estimator.record_written(200_000, true, t0, pacing.slot_bps);
    recovery.record_frame_write_success(&backlog, true, false, true, &shared_skip_flag);
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );
    assert!(!recovery.idr_state().is_skipping_deltas());

    let mut callbacks = 0_u32;
    let mut seq = 100_u64;
    let mut confirmed_at = None;
    for step in 0..=50_u32 {
        let now = t0 + Duration::from_millis(u64::from(step) * 100);
        let fired_begin = recovery.begin_cycle(&backlog, now, &shared_skip_flag, &on_idr_needed);
        callbacks += u32::from(fired_begin);
        assert!(!fired_begin, "保护期抑制内绝不可触发恢复回调");
        assert!(recovery.is_recovery_suppressed());

        let any_break = {
            let mut guard = backlog.lock().expect("backlog");
            for _ in 0..2 {
                seq += 1;
                let _ = guard.push(make_frame(seq, false, 1_024, now), now);
            }
            guard.maintain_for_sender(now).chain_broken
        };
        if any_break {
            let fired =
                recovery.recover_from_queue_break(true, now, &shared_skip_flag, &on_idr_needed);
            callbacks += u32::from(fired);
            assert!(!fired, "保护期抑制内绝不可触发恢复回调");
        }
        assert!(!recovery.poll_scheduled_callback(now, &shared_skip_flag, &on_idr_needed));
        assert_eq!(
            recovery.next_wakeup_delay(now),
            None,
            "首帧排空保护期不得产生 0ms 紧循环唤醒"
        );
        assert_eq!(callbacks, 0);
        assert_eq!(callback_count.load(Ordering::SeqCst), 0);
        if confirm_first_idr_drain_if_complete(&backlog, &estimator, now, pacing.slot_bps) {
            confirmed_at = Some(now);
            let fired = recovery.release_protection_if_ready(
                &backlog,
                now,
                &shared_skip_flag,
                &on_idr_needed,
            );
            callbacks += u32::from(fired);
            break;
        }
    }
    let drain_at = confirmed_at.expect("4.57s 首帧 IDR 必须在模拟结束时排空");
    assert!(drain_at >= t0 + Duration::from_secs(4));
    assert!(backlog.lock().expect("backlog").has_delivered_first_frame());
    assert_eq!(callbacks, 1, "保护期累计的多个恢复需求只能合并触发一次");
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(!recovery.is_recovery_suppressed());
    assert!(!recovery.poll_scheduled_callback(drain_at, &shared_skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    let now2 = Instant::now();
    let wait_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    {
        let mut guard = wait_backlog.lock().expect("backlog");
        guard.update_link_state(rtt, TransportPathKind::Relay);
    }
    let mut wait_estimator = GopStreamEstimator::new(now2);
    wait_estimator.record_written(200_000, true, now2, pacing.slot_bps);
    let preempt = Arc::new(Notify::new());
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_clone.cancel();
    });
    let mut sample_pacing = || GopPacingSample {
        slot_bps: pacing.slot_bps,
        budget_bytes: pacing.budget_bytes,
        route_changed: false,
        strict_relay_pacing: true,
    };
    let started = Instant::now();
    let result = wait_for_gop_send_budget(GopBudgetWaitCtx {
        estimator: &mut wait_estimator,
        frame_bytes: 1_024,
        enqueued_at: now2,
        budget: Duration::from_secs(6),
        backlog: &wait_backlog,
        bp_handle: None,
        preempt_notify: &preempt,
        shutdown: &cancel,
        sample_pacing: &mut sample_pacing,
    })
    .await;
    assert_eq!(result.outcome, VideoWriteOutcome::ConnectionClosed);
    assert_eq!(result.slot_bps, pacing.slot_bps);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "多秒级首帧预算等待必须在取消令牌触发后迅速结束，实际={:?}",
        started.elapsed()
    );
}

/// 验证参考链断裂需求绑定到丢失帧序号 `broken_after_seq`：
/// 保留/延迟的旧 IDR（seq <= broken_after）既不能清除队列断链，也不能取消节流中的恢复回调；
/// 节流回调在完全静止的编码器上仍按正延迟唤醒触发；只有 seq > broken_after 的新 IDR 才能修复链。
#[test]
fn reference_chain_break_requires_newer_idr_and_preserves_throttled_callback_on_idle_producer() {
    let t0 = Instant::now();
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 2,
        ..VideoQueueConfig::default()
    })));
    let old_kf = make_frame(1, true, 1_024, t0);
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.update_link_state(Duration::from_millis(600), TransportPathKind::Relay);
        assert!(guard.push(old_kf.clone(), t0).is_empty());
        assert!(guard.push(make_frame(2, false, 1_024, t0), t0).is_empty());
        // 溢出淘汰 delta #2 并连带清理尾帧 #3，断链阈值落在 #3。
        assert_eq!(guard.push(make_frame(3, false, 1_024, t0), t0), vec![2, 3]);
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(3));
    }
    let shared_skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    let maintenance = backlog.lock().expect("backlog").maintain_for_sender(t0);
    assert!(maintenance.chain_broken);
    assert!(recovery.recover_from_queue_break(
        maintenance.chain_broken,
        t0,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));
    {
        let guard = backlog.lock().expect("backlog");
        assert!(!guard.keyframe_repairs_reference_chain(&old_kf));
    }

    // 断链之后新到达的 P 帧仍依赖丢失帧，必须持续丢弃并抬高修复阈值；
    // 此时距离上次回调仅 100ms，恢复回调进入节流待触发态。
    let t100 = t0 + Duration::from_millis(100);
    {
        let mut guard = backlog.lock().expect("backlog");
        assert_eq!(guard.push(make_frame(4, false, 1_024, t100), t100), vec![4]);
        assert_eq!(guard.broken_after_seq(), Some(4));
        assert!(guard.maintain_for_sender(t100).chain_broken);
    }
    assert!(!recovery.recover_from_queue_break(true, t100, &shared_skip_flag, &on_idr_needed,));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        recovery.next_wakeup_delay(t100),
        Some(Duration::from_millis(50))
    );

    // 旧保留 IDR 即使已在节流待触发期间出队，也必须直接拒绝丢弃：不得占用新链路带宽，
    // 也不得错误武装首帧排空保护；断链状态与后续催促回调必须继续保留。
    let t110 = t0 + Duration::from_millis(110);
    let outcome = backlog.lock().expect("backlog").dequeue_for_sender(t110);
    assert!(!outcome.chain_broken);
    assert!(!outcome.keyframe_repairs_chain);
    let (popped_old, old_keepalive) = outcome.frame.expect("retained old keyframe");
    assert_eq!(popped_old.header.frame_seq, 1);
    match recovery.handle_dequeued_frame(
        &backlog,
        popped_old,
        old_keepalive,
        t110,
        &shared_skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::SkippedDelta => {}
        other => panic!("旧/非修复 IDR 必须直接拒绝丢弃，不得进入 Ready: {other:?}"),
    }
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), Some(4));
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining(),
        "被拒绝的旧 IDR 不得武装首帧排空保护"
    );
    assert_eq!(
        recovery.next_wakeup_delay(t110),
        Some(Duration::from_millis(40))
    );

    // 编码器完全静止时，节流尾沿仍由生产协调器按正延迟唤醒并只触发一次。
    assert!(!recovery.poll_scheduled_callback(
        t0 + Duration::from_millis(149),
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.poll_scheduled_callback(
        t0 + Duration::from_millis(150),
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 2);

    // 只有 seq=5 的新 IDR 在出队确认时才修复链，并恢复其后的 seq=6 增量。
    let repair_t = t0 + Duration::from_millis(160);
    let new_kf = make_frame(5, true, 1_024, repair_t);
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(guard.keyframe_repairs_reference_chain(&new_kf));
        assert!(guard.push(new_kf, repair_t).is_empty());
        assert!(
            guard
                .push(make_frame(6, false, 1_024, repair_t), repair_t)
                .is_empty()
        );
        assert_eq!(guard.len(), 2);
    }
    let repair_outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(repair_t);
    assert!(!repair_outcome.chain_broken);
    assert!(repair_outcome.keyframe_repairs_chain);
    let (popped_new, new_keepalive) = repair_outcome.frame.expect("new repair keyframe");
    assert_eq!(popped_new.header.frame_seq, 5);
    match recovery.handle_dequeued_frame(
        &backlog,
        popped_new,
        new_keepalive,
        repair_t,
        &shared_skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::Ready {
            frame,
            keyframe_repairs_chain,
            ..
        } => {
            assert_eq!(frame.header.frame_seq, 5);
            assert!(keyframe_repairs_chain);
        }
        other => panic!("新修复 IDR 必须进入就绪选择: {other:?}"),
    }
    assert!(!recovery.idr_state().is_skipping_deltas());
    assert!(!shared_skip_flag.load(Ordering::Acquire));
    assert!(!backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), None);
    assert_eq!(callback_count.load(Ordering::SeqCst), 2);

    // 超时清理同样发生在保留 IDR 之后：断链需求同样不得被旧 IDR 掩盖。
    let mut expired_backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    expired_backlog.update_link_state(Duration::ZERO, TransportPathKind::DirectLan);
    let retained_old_kf = make_frame(10, true, 1_024, t0);
    assert!(expired_backlog.push(retained_old_kf.clone(), t0).is_empty());
    assert!(
        expired_backlog
            .push(make_frame(11, false, 1_024, t0), t0)
            .is_empty()
    );
    let expired_maintenance = expired_backlog.maintain_for_sender(t0 + Duration::from_millis(150));
    assert!(expired_maintenance.chain_broken);
    assert_eq!(expired_backlog.metrics().dropped_expired_frames, 1);
    assert!(expired_backlog.is_reference_chain_broken());
    assert_eq!(expired_backlog.broken_after_seq(), Some(11));
    assert!(!expired_backlog.keyframe_repairs_reference_chain(&retained_old_kf));
    assert!(!expired_backlog.acknowledge_reference_chain_keyframe(&retained_old_kf));

    // 被延迟（已出队但尚未发送）的旧 IDR 之后，队列内增量过期同样会把断链阈值推到 IDR 之后；
    // 延迟 IDR 最终确认时仍不能清除该更新断链需求。
    let mut deferred_backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    deferred_backlog.update_link_state(Duration::ZERO, TransportPathKind::DirectLan);
    let deferred_kf = make_frame(5, true, 1_024, t0);
    assert!(deferred_backlog.push(deferred_kf.clone(), t0).is_empty());
    assert!(
        deferred_backlog
            .push(make_frame(6, false, 1_024, t0), t0)
            .is_empty()
    );
    assert!(
        deferred_backlog
            .push(make_frame(7, false, 1_024, t0), t0)
            .is_empty()
    );
    let deferred_outcome = deferred_backlog.dequeue_for_sender(t0);
    assert_eq!(
        deferred_outcome
            .frame
            .expect("deferred old keyframe")
            .0
            .header
            .frame_seq,
        5
    );
    let deferred_maintenance =
        deferred_backlog.maintain_for_sender(t0 + Duration::from_millis(150));
    assert!(deferred_maintenance.chain_broken);
    assert!(deferred_backlog.is_reference_chain_broken());
    assert_eq!(deferred_backlog.broken_after_seq(), Some(7));
    assert!(!deferred_backlog.keyframe_repairs_reference_chain(&deferred_kf));
    assert!(!deferred_backlog.acknowledge_reference_chain_keyframe(&deferred_kf));
}

/// 出队时过期清理的回归测试：IDR #1 与 delta #2 同时在队列中，dequeue_for_sender 在出队前
/// 过期掉 delta #2 并把断链阈值抬到 #2；此时被弹出的旧 IDR #1 不足以修复参考链，
/// 必须返回 `chain_broken = true` 并经生产协调器立即触发 on_idr_needed；随后处理旧 IDR 与空闲等待
/// 都不得丢失恢复需求。
#[test]
fn dequeue_time_expiration_behind_old_idr_preserves_recovery_demand_on_idle_producer() {
    let t0 = Instant::now();
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.update_link_state(Duration::ZERO, TransportPathKind::DirectLan);
        assert!(guard.push(make_frame(1, true, 1_024, t0), t0).is_empty());
        assert!(guard.push(make_frame(2, false, 1_024, t0), t0).is_empty());
    }
    let shared_skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    let pop_time = t0 + Duration::from_millis(150);
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(pop_time);
    assert!(
        outcome.chain_broken,
        "出队时过期产生的断链需求绝不能被同时弹出的旧 IDR 抑制"
    );
    assert!(!outcome.keyframe_repairs_chain);
    let (old_idr, old_keepalive) = outcome.frame.expect("旧 IDR 应被弹出");
    assert_eq!(old_idr.header.frame_seq, 1);
    assert!(old_idr.is_keyframe());
    assert_eq!(
        backlog
            .lock()
            .expect("backlog")
            .metrics()
            .dropped_expired_frames,
        1
    );
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), Some(2));

    // 生产中此处会先 park_intact_active_gop 保活在途流，再通过协调器触发恢复回调。
    assert!(recovery.recover_from_queue_break(
        outcome.chain_broken,
        pop_time,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));

    // 随后处理旧 IDR 也必须直接拒绝丢弃：不得占用带宽或武装首帧排空保护，
    // 同时继续保留跳过态、断链标志与后续恢复催促需求。
    match recovery.handle_dequeued_frame(
        &backlog,
        old_idr,
        old_keepalive,
        pop_time,
        &shared_skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::SkippedDelta => {}
        other => panic!("旧/非修复 IDR 必须直接拒绝丢弃，不得进入 Ready: {other:?}"),
    }
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), Some(2));
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining(),
        "被拒绝的旧 IDR 不得武装首帧排空保护"
    );

    // 编码器完全空闲时仍必须按正延迟安排催促回调，而不是丢失恢复需求。
    let reminder_delay = recovery
        .next_wakeup_delay(pop_time)
        .expect("空闲时仍须安排恢复催促唤醒");
    assert_eq!(reminder_delay, Duration::from_millis(500));
    assert!(!recovery.poll_scheduled_callback(
        pop_time + reminder_delay - Duration::from_millis(1),
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.poll_scheduled_callback(
        pop_time + reminder_delay,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 2);
}

/// 验证 `DatagramPacket::VideoDeliveryFeedback` 精确 29 字节大端往返，
/// 拒绝 `route_epoch == 0`、截断帧与尾随字节。
#[test]
fn video_delivery_feedback_29b_wire_roundtrip_and_rejections() {
    use nndesk_protocol::{DatagramPacket, VIDEO_DELIVERY_FEEDBACK_WIRE_LEN};

    assert_eq!(VIDEO_DELIVERY_FEEDBACK_WIRE_LEN, 29);
    let pkt = DatagramPacket::VideoDeliveryFeedback {
        route_epoch: u16::MAX,
        display_id: 2,
        latest_frame_seq: 0x0102_0304_0506_0708,
        received_wire_bytes: 0x1112_1314_1516_1718,
        receiver_elapsed_us: 0x2122_2324_2526_2728,
    };
    let encoded = pkt.to_bytes().expect("encode feedback");
    assert_eq!(encoded.len(), 29);
    assert_eq!(encoded[0], 0x07);
    assert_eq!(&encoded[1..3], &u16::MAX.to_be_bytes());
    assert_eq!(&encoded[3..5], &2u16.to_be_bytes());
    assert_eq!(&encoded[5..13], &0x0102_0304_0506_0708u64.to_be_bytes());
    assert_eq!(&encoded[13..21], &0x1112_1314_1516_1718u64.to_be_bytes());
    assert_eq!(&encoded[21..29], &0x2122_2324_2526_2728u64.to_be_bytes());
    assert_eq!(
        DatagramPacket::decode(&encoded).expect("decode feedback"),
        pkt
    );

    // 拒绝 route_epoch == 0。
    let zero_epoch = DatagramPacket::VideoDeliveryFeedback {
        route_epoch: 0,
        display_id: 0,
        latest_frame_seq: 1,
        received_wire_bytes: 100,
        receiver_elapsed_us: 1000,
    };
    assert!(zero_epoch.to_bytes().is_err());
    let mut bad_bytes = encoded.clone();
    bad_bytes[1] = 0;
    bad_bytes[2] = 0;
    assert!(DatagramPacket::decode(&bad_bytes).is_err());

    // 拒绝截断与多余尾随字节。
    assert!(DatagramPacket::decode(&encoded[..28]).is_err());
    let mut extra = encoded.clone();
    extra.push(0xAA);
    assert!(DatagramPacket::decode(&extra).is_err());
}

/// 验证精确 `evaluate_delta_admission_with_rb` 规则：
/// - `D == 0` 优先返回 `Drop`（修复过期小帧被误放行缺陷）；
/// - 超大帧在 `U > 0` 时绝不放行；
/// - 超大帧在 `U == 0` 且 `Rb` 足够时放行（并验证 `u128` 防溢出大整数运算）。
#[test]
fn evaluate_delta_admission_with_rb_enforces_deadline_first_and_wide_math() {
    use nndesk_transport::video_gop_stream::{DeltaAdmission, evaluate_delta_admission_with_rb};

    // 过期小帧必须 Drop，即使 U + F <= B。
    assert_eq!(
        evaluate_delta_admission_with_rb(0, 100, 10_000, 100_000, 200_000, Duration::ZERO),
        DeltaAdmission::Drop
    );
    // 常规帧在预算内放行。
    assert_eq!(
        evaluate_delta_admission_with_rb(
            3_000,
            2_000,
            7_420,
            92_750,
            200_000,
            Duration::from_millis(160)
        ),
        DeltaAdmission::Admit
    );
    // 超大帧（30 KB > 7.42 KB）：R0 不足但校验后 Rb = 250 KB/s 在 160ms 内可排空 40 KB，U == 0 时放行。
    assert_eq!(
        evaluate_delta_admission_with_rb(
            0,
            30_000,
            7_420,
            92_750,
            250_000,
            Duration::from_millis(160)
        ),
        DeltaAdmission::Admit
    );
    // 超大帧且 U > 0：严禁借债放行。
    assert_eq!(
        evaluate_delta_admission_with_rb(
            1,
            30_000,
            7_420,
            92_750,
            250_000,
            Duration::from_millis(160)
        ),
        DeltaAdmission::Drop
    );
    // 大整数防溢出：u64::MAX / 2 级字节不会 wrap 为小值误放行。
    assert_eq!(
        evaluate_delta_admission_with_rb(
            0,
            u64::MAX / 2,
            10_000,
            1_000_000,
            1_000_000,
            Duration::from_secs(10)
        ),
        DeltaAdmission::Drop
    );
}

/// 验证按 `(display_id, route_epoch)` 隔离合并 IDR 请求，以及编码前背压跳过与带滞回分辨率自适应。
#[test]
fn idr_coalescing_and_encoder_backpressure_adaptation_preserve_native_geometry() {
    use nndesk_transport::video_idr_demand::{
        DisplayEpochIdrCoalescer, EncoderAdmissionDecision, EncoderBackpressureAdapter,
    };

    let t0 = Instant::now();
    let mut coalescer = DisplayEpochIdrCoalescer::new();
    // 同屏同代次 150ms 内合并。
    assert!(coalescer.on_gop_broken(0, 1, t0));
    assert!(!coalescer.on_gop_broken(0, 1, t0 + Duration::from_millis(50)));
    // 不同屏幕独立触发。
    assert!(coalescer.on_gop_broken(1, 1, t0 + Duration::from_millis(50)));
    // 切换至新 route_epoch 立即解除旧代次节流并清理旧条目。
    coalescer.reset_for_route_epoch(0, 2, t0 + Duration::from_millis(60));
    assert!(coalescer.poll_scheduled_callback(0, 2, t0 + Duration::from_millis(60)));
    assert_eq!(coalescer.len(), 2);

    // 编码端背压与分辨率自适应（2560x1440 原生几何永不被改写）。
    let mut adapter = EncoderBackpressureAdapter::new(2_560, 1_440);
    assert_eq!(adapter.native_geometry(), (2_560, 1_440));
    // 关键帧永不被常规背压抑制。
    assert_eq!(
        adapter.admit_before_encode(50_000, 10_000, true, false),
        EncoderAdmissionDecision::Encode
    );
    // 持续 U > B 触发编码前跳过并独立计数。
    assert_eq!(
        adapter.admit_before_encode(15_000, 10_000, false, false),
        EncoderAdmissionDecision::Encode
    );
    assert_eq!(
        adapter.admit_before_encode(15_000, 10_000, false, false),
        EncoderAdmissionDecision::Encode
    );
    assert_eq!(
        adapter.admit_before_encode(15_000, 10_000, false, false),
        EncoderAdmissionDecision::SkipBackpressure
    );
    assert_eq!(adapter.encoder_skipped_frames, 1);
    assert_eq!(adapter.capture_skipped_frames, 0);

    // 持续超大 delta 触发降分辨率，几何始终保持 2560x1440。
    let mut downscaled = None;
    for tick in 0..10u64 {
        if let Some(dims) = adapter.observe_encoded_delta(
            24_000,
            92_750,
            20,
            true,
            t0 + Duration::from_millis(tick * 300),
        ) {
            downscaled = Some(dims);
            break;
        }
    }
    let (w, h) = downscaled.expect("持续超预算 delta 应触发编码分辨率下调");
    assert!(w < 2_560 && h < 1_440 && w % 2 == 0 && h % 2 == 0);
    assert_eq!(adapter.native_geometry(), (2_560, 1_440));

    // 持续富裕且无背压下经滞回恢复上一档。
    let mut recovered = None;
    for tick in 0..35u64 {
        if let Some(dims) = adapter.observe_encoded_delta(
            2_000,
            250_000,
            20,
            false,
            t0 + Duration::from_secs(5) + Duration::from_millis(tick * 300),
        ) {
            recovered = Some(dims);
            break;
        }
    }
    assert_eq!(recovered, Some((2_560, 1_440)));
}

/// 真实 Iroh 视频发送与接收循环运行在无升级的初始代次；用可控单调服务时钟驱动接收累计器，
/// 验证 29 字节反馈的延迟、丢失、降速与恢复路径，并用生产准入规则核对 `R_b` 的实际影响。
#[tokio::test]
async fn real_sender_receiver_feedback_adapts_on_shaped_service_rate_before_upgrade() {
    use std::sync::atomic::{AtomicBool, AtomicU64};

    use nndesk_transport::{
        AbrConfig,
        quic_adapter::QuicConn,
        stats::inspect_connection_path,
        video_queue::{VideoFrameBacklog, VideoQueueConfig},
        video_receiver::{VideoDeliveryFeedbackTracker, run_video_receiver_with_feedback},
        video_sender::{DeliveryRateBounds, SenderFeedbackHandle, run_video_sender_with_feedback},
    };
    use tokio_util::sync::CancellationToken;

    let (_server_ep, _client_ep, client, server) = shaped_link_loopback_pair().await;
    let shutdown = CancellationToken::new();
    let incoming = Arc::new(nndesk_transport::video_receiver::IncomingVideoQueue::new());
    let receiver_tracker = Arc::new(StdMutex::new(VideoDeliveryFeedbackTracker::new()));
    let received_epoch = Arc::new(AtomicU64::new(0));
    let receiver_task = tokio::spawn(run_video_receiver_with_feedback(
        QuicConn::Iroh(server.clone()),
        Arc::clone(&received_epoch),
        Arc::clone(&incoming),
        Arc::new(StdMutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        ))),
        Arc::new(|| {}),
        Arc::new(AtomicBool::new(false)),
        None,
        Arc::clone(&receiver_tracker),
        shutdown.clone(),
    ));

    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let video_notify = Arc::new(Notify::new());
    let feedback = SenderFeedbackHandle::new(0, true);
    feedback.sync_identity(0, 0, 0, inspect_connection_path(&client).path_id);
    let sender_task = tokio::spawn(run_video_sender_with_feedback(
        client.clone(),
        Arc::clone(&backlog),
        Arc::clone(&video_notify),
        Arc::new(Notify::new()),
        Arc::new(|| {}),
        feedback.clone(),
        shutdown.clone(),
    ));

    const PAYLOAD_BYTES: usize = 8_192;
    for seq in 1..=18 {
        let enqueued_at = Instant::now();
        assert!(
            backlog
                .lock()
                .unwrap()
                .push(
                    make_frame(seq, seq == 1, PAYLOAD_BYTES, enqueued_at),
                    enqueued_at,
                )
                .is_empty()
        );
        video_notify.notify_one();
        let delivered = tokio::time::timeout(Duration::from_secs(5), incoming.pop())
            .await
            .expect("video frame age bound")
            .expect("video frame delivered");
        assert_eq!(delivered.header.frame_seq, seq);
        assert!(Instant::now().saturating_duration_since(enqueued_at) <= Duration::from_secs(5));
    }
    assert_eq!(
        received_epoch.load(Ordering::Acquire),
        0,
        "初始代次在任何路由升级之前保持为 0"
    );
    feedback.sync_identity(0, 0, 0, inspect_connection_path(&client).path_id);

    let relay_policy_cap_bps =
        u64::from(AbrConfig::default().effective_path_bitrate_cap(TransportPathKind::Relay, 0))
            * 1_000
            / 8;
    let bounds = DeliveryRateBounds {
        r0_bps: 200_000,
        policy_cap_bps: relay_policy_cap_bps,
        cwnd_cap_bps: Some(400_000),
        aggregate_display_cap_bps: Some(300_000),
    };
    assert_eq!(bounds.effective_upper_bound_bps(), 300_000);
    let sender_clock = Instant::now();
    assert_eq!(
        feedback.effective_rb_bps(bounds, sender_clock),
        bounds.r0_bps
    );

    // 用接收累计器的单调时间输入模拟可控服务率；QUIC 视频帧和反馈数据报仍走真实环回连接。
    let service_clock = Instant::now();
    let wire_frame_bytes = VIDEO_FRAME_HEADER_SIZE + PAYLOAD_BYTES;
    {
        let mut tracker = receiver_tracker.lock().unwrap();
        tracker.reset_display(0);
        tracker.record_received_frame(1, 0, 1, wire_frame_bytes, service_clock);
    }
    let baseline = receiver_tracker
        .lock()
        .unwrap()
        .poll_ready_samples(
            true,
            Duration::ZERO,
            service_clock + Duration::from_millis(50),
        )
        .pop()
        .expect("baseline feedback");
    let baseline_bytes = baseline.into_datagram().unwrap().to_bytes().unwrap();
    assert_eq!(baseline_bytes.len(), 29);
    server
        .send_datagram(Bytes::from(baseline_bytes))
        .expect("delayed baseline feedback send");
    assert_eq!(
        feedback.effective_rb_bps(bounds, sender_clock + Duration::from_millis(50)),
        bounds.r0_bps,
        "尚未由发送端读取的反馈保持缺失回退"
    );
    let baseline_wire = tokio::time::timeout(Duration::from_secs(5), client.read_datagram())
        .await
        .expect("baseline datagram timeout")
        .expect("baseline datagram receive");
    assert_eq!(baseline_wire.len(), 29);
    let baseline_packet = DatagramPacket::decode(&baseline_wire).unwrap();
    assert!(matches!(
        baseline_packet,
        DatagramPacket::VideoDeliveryFeedback { route_epoch: 1, .. }
    ));
    assert!(!feedback.ingest_datagram(&baseline_packet, sender_clock + Duration::from_millis(50),));

    {
        let mut tracker = receiver_tracker.lock().unwrap();
        for seq in 2..=3 {
            tracker.record_received_frame(
                1,
                0,
                seq,
                wire_frame_bytes,
                service_clock + Duration::from_millis(250),
            );
        }
    }
    let low_packet = receiver_tracker
        .lock()
        .unwrap()
        .poll_ready_samples(
            true,
            Duration::ZERO,
            service_clock + Duration::from_millis(250),
        )
        .pop()
        .unwrap()
        .into_datagram()
        .unwrap();
    assert!(
        exchange_feedback_datagram(
            &server,
            &client,
            &feedback,
            low_packet,
            sender_clock + Duration::from_millis(250),
        )
        .await
    );
    let low_rb_bps = feedback.effective_rb_bps(bounds, sender_clock + Duration::from_millis(251));
    assert!(
        low_rb_bps < bounds.r0_bps,
        "measured bottleneck lowers R_b below R_0"
    );
    assert_eq!(
        nndesk_transport::video_gop_stream::evaluate_delta_admission_with_rb(
            0,
            120_000,
            80_000,
            bounds.r0_bps,
            low_rb_bps,
            Duration::from_secs(1),
        ),
        nndesk_transport::video_gop_stream::DeltaAdmission::Drop
    );

    // 生成并丢弃一条可编码反馈，确认丢包不会更新发送端估值。
    {
        let mut tracker = receiver_tracker.lock().unwrap();
        for seq in 4..=5 {
            tracker.record_received_frame(
                1,
                0,
                seq,
                wire_frame_bytes,
                service_clock + Duration::from_millis(300),
            );
        }
    }
    let lost_bytes = receiver_tracker
        .lock()
        .unwrap()
        .poll_ready_samples(
            true,
            Duration::ZERO,
            service_clock + Duration::from_millis(300),
        )
        .pop()
        .unwrap()
        .into_datagram()
        .unwrap()
        .to_bytes()
        .unwrap();
    assert_eq!(lost_bytes.len(), 29);
    assert_eq!(
        feedback.effective_rb_bps(bounds, sender_clock + Duration::from_millis(300)),
        low_rb_bps
    );

    {
        let mut tracker = receiver_tracker.lock().unwrap();
        for seq in 6..=18 {
            tracker.record_received_frame(
                1,
                0,
                seq,
                wire_frame_bytes,
                service_clock + Duration::from_millis(400),
            );
        }
    }
    let recovery_packet = receiver_tracker
        .lock()
        .unwrap()
        .poll_ready_samples(
            true,
            Duration::ZERO,
            service_clock + Duration::from_millis(400),
        )
        .pop()
        .unwrap()
        .into_datagram()
        .unwrap();
    assert!(
        exchange_feedback_datagram(
            &server,
            &client,
            &feedback,
            recovery_packet,
            sender_clock + Duration::from_millis(400),
        )
        .await
    );
    let recovered_rb_bps =
        feedback.effective_rb_bps(bounds, sender_clock + Duration::from_millis(401));
    assert!(
        recovered_rb_bps > bounds.r0_bps,
        "lifted bottleneck raises R_b above R_0"
    );
    assert!(recovered_rb_bps <= bounds.effective_upper_bound_bps());
    assert_eq!(
        nndesk_transport::video_gop_stream::evaluate_delta_admission_with_rb(
            0,
            120_000,
            80_000,
            bounds.r0_bps,
            recovered_rb_bps,
            Duration::from_secs(1),
        ),
        nndesk_transport::video_gop_stream::DeltaAdmission::Admit
    );
    assert_eq!(
        feedback.effective_rb_bps(bounds, sender_clock + Duration::from_millis(1_001),),
        bounds.r0_bps,
        "600ms 无新反馈后严格回退 R_0"
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), sender_task)
        .await
        .expect("sender shutdown timeout")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), receiver_task)
        .await
        .expect("receiver shutdown timeout")
        .unwrap();
}

/// Layer C 整形链路矩阵测试：`2560×1440` over `2.664 Mbps`（333 KB/s）共享瓶颈，
/// 覆盖 RTT `[30, 80, 150, 300] ms`、屏幕数 `[1, 2, 5]`、反馈 `[present, absent, delayed, lost]`
/// 与 `Direct -> Relay -> Direct` 切换，验证无 `4 fps / 742 Kbps` 死亡螺旋、队列有界且指标独立分离。
#[test]
fn layer_c_2k_over_2664kbps_shared_bottleneck_avoids_death_spiral() {
    use nndesk_application::ports::transport::PeerConnectionStats;
    use nndesk_domain::StreamProfile;
    use nndesk_transport::{
        AbrConfig, AbrController, RelayCapPolicy,
        video_gop_stream::{DeltaAdmission, evaluate_delta_admission_with_rb},
        video_idr_demand::EncoderBackpressureAdapter,
    };

    const VPS_BOTTLENECK_KBPS: u32 = 2_664;
    const VPS_BOTTLENECK_BPS: u64 = (VPS_BOTTLENECK_KBPS as u64) * 1_000 / 8;

    #[derive(Clone, Copy, Debug)]
    enum FeedbackMode {
        Present,
        Absent,
        Delayed,
        Lost,
    }

    let mut scenarios_checked = 0usize;
    for rtt_ms in [30_u32, 80, 150, 300] {
        for displays in [1_usize, 2, 5] {
            for mode in [
                FeedbackMode::Present,
                FeedbackMode::Absent,
                FeedbackMode::Delayed,
                FeedbackMode::Lost,
            ] {
                let policy = RelayCapPolicy::Custom {
                    cap_kbps: VPS_BOTTLENECK_KBPS,
                };
                let mut abr_cfg =
                    AbrConfig::from_profile_with_relay(&StreamProfile::balanced(), policy);
                abr_cfg.initial_bitrate_kbps = 24_000;
                let mut abr = AbrController::new_for_path(abr_cfg, TransportPathKind::DirectLan, 3);
                let mut adapter = EncoderBackpressureAdapter::new(2_560, 1_440);
                let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
                let t0 = Instant::now();
                let mut now = t0;

                // Phase 1: Direct 健康稳定态。
                let _ = abr.observe(&nndesk_transport::AbrSample {
                    stats: PeerConnectionStats {
                        path_kind: TransportPathKind::DirectLan,
                        rtt_ms: 3,
                        ..PeerConnectionStats::default()
                    },
                    dropped_video_frames: 0,
                    sampled_at: now,
                });

                // Phase 2: 切入 2.664 Mbps VPS Relay，冷启动种子必须 <= 1_800 kbps（绝非 8–16 Mbps）。
                now += Duration::from_millis(300);
                let entry = abr.observe(&nndesk_transport::AbrSample {
                    stats: PeerConnectionStats {
                        path_kind: TransportPathKind::Relay,
                        rtt_ms,
                        ..PeerConnectionStats::default()
                    },
                    dropped_video_frames: 0,
                    sampled_at: now,
                });
                assert!(
                    entry.recommended_bitrate_kbps <= 1_800,
                    "Direct->Relay 冷启动种子过高：rtt={rtt_ms}, displays={displays}, got={}",
                    entry.recommended_bitrate_kbps
                );

                // 模拟稳态运行 36 拍（约 10.8s），校验队列延迟有界、无死亡螺旋且分辨率滞回稳定。
                let mut admitted_frames = 0u64;
                let mut scale_changes = 0u32;
                let mut min_relay_bitrate = entry.recommended_bitrate_kbps;
                let mut max_queue_age = Duration::ZERO;
                let mut estimator = GopStreamEstimator::new(now);

                for tick in 0..36u64 {
                    now += Duration::from_millis(300);
                    let d = abr.observe(&nndesk_transport::AbrSample {
                        stats: PeerConnectionStats {
                            path_kind: TransportPathKind::Relay,
                            rtt_ms,
                            ..PeerConnectionStats::default()
                        },
                        dropped_video_frames: backlog.metrics().total_network_loss_signals(),
                        sampled_at: now,
                    });
                    min_relay_bitrate = min_relay_bitrate.min(d.recommended_bitrate_kbps);

                    let slot_pacing = compute_relay_link_pacing(
                        TransportPathKind::Relay,
                        Duration::from_millis(u64::from(rtt_ms)),
                        None,
                        displays,
                        d.recommended_bitrate_kbps,
                    );
                    let r0 = slot_pacing.slot_bps;
                    let rb = match mode {
                        FeedbackMode::Present => (VPS_BOTTLENECK_BPS / displays as u64).max(r0),
                        FeedbackMode::Delayed if tick % 2 == 0 => {
                            (VPS_BOTTLENECK_BPS / displays as u64).max(r0)
                        }
                        FeedbackMode::Absent | FeedbackMode::Lost | FeedbackMode::Delayed => r0,
                    };

                    // 随着编码自适应下调分辨率，常规 delta 字节数按比例收敛。
                    let scale_pct = adapter.current_scale_percent() as u64;
                    let base_delta_bytes =
                        ((24_000u64 * scale_pct * scale_pct) / 10_000).max(2_400);
                    let frame_bytes =
                        base_delta_bytes.min(slot_pacing.budget_bytes.max(base_delta_bytes));
                    let unsent = estimator.estimated_unsent_bytes(now, r0);
                    backlog.set_outstanding_debt_bytes(unsent);
                    if adapter
                        .observe_encoded_delta(
                            frame_bytes,
                            r0,
                            d.recommended_fps,
                            unsent > slot_pacing.budget_bytes,
                            now,
                        )
                        .is_some()
                    {
                        scale_changes += 1;
                    }
                    let age = Duration::from_millis(if unsent > slot_pacing.budget_bytes {
                        120
                    } else {
                        20
                    });
                    max_queue_age = max_queue_age.max(age);
                    let remaining = relay_delta_deadline().saturating_sub(age);
                    if evaluate_delta_admission_with_rb(
                        unsent,
                        frame_bytes,
                        slot_pacing.budget_bytes,
                        r0,
                        rb,
                        remaining,
                    ) == DeltaAdmission::Admit
                    {
                        estimator.record_written(frame_bytes as usize, false, now, r0);
                        admitted_frames += 1;
                    }
                }

                // 断言无 4fps/742Kbps 死亡螺旋、队列年龄 <= 160ms、原生几何未变、自适应震荡有限。
                assert!(
                    max_queue_age <= relay_delta_deadline(),
                    "队列年龄越界：rtt={rtt_ms}, displays={displays}, mode={mode:?}, age={max_queue_age:?}"
                );
                assert!(
                    min_relay_bitrate >= 1_000,
                    "无丢包 2.664 Mbps 链路上不应塌缩至 742 Kbps：rtt={rtt_ms}, displays={displays}, mode={mode:?}, min={min_relay_bitrate}"
                );
                assert_eq!(adapter.native_geometry(), (2_560, 1_440));
                assert!(
                    scale_changes <= 4,
                    "分辨率自适应滞回应避免高频来回抖动：changes={scale_changes}"
                );
                assert!(
                    displays == 5 || admitted_frames > 0,
                    "单/双屏 2.664 Mbps 链路上应稳定放行增量帧"
                );

                // Phase 3: Direct 恢复，ABR 立即跃迁回高码率区间。
                now += Duration::from_millis(300);
                let restored = abr.observe(&nndesk_transport::AbrSample {
                    stats: PeerConnectionStats {
                        path_kind: TransportPathKind::DirectLan,
                        rtt_ms: 3,
                        ..PeerConnectionStats::default()
                    },
                    dropped_video_frames: backlog.metrics().total_network_loss_signals(),
                    sampled_at: now,
                });
                assert!(restored.recommended_bitrate_kbps > 10_000);
                scenarios_checked += 1;
            }
        }
    }
    assert_eq!(scenarios_checked, 48);
}

/// 验证活跃 `RelayCapPolicy` 透传至发送端 `R_b` 策略上限：
/// `Custom { cap_kbps: 50_000 }` 放宽至 50 Mbps（6.25 MB/s），`PublicDefault` 严格维持 4 Mbps（500 KB/s），
/// `Connecting` 与 `cwnd_cap_bps` 上限约束保持不变。
#[test]
fn custom_relay_50mbps_policy_cap_propagates_to_sender_rb_and_public_n0_stays_4mbps() {
    use nndesk_transport::{
        RelayCapPolicy,
        video_sender::{DeliveryRateBounds, SenderFeedbackHandle},
    };

    let t0 = Instant::now();
    let fb = SenderFeedbackHandle::new(0, true);
    // 内部路由代次 0 映射为初始线缆 `route_epoch = 1`（见 `to_wire_epoch`）。
    assert!(fb.sync_identity(0, 0, 0, None));
    assert_eq!(fb.relay_cap_policy(), RelayCapPolicy::PublicDefault);
    assert_eq!(
        fb.policy_cap_bps(TransportPathKind::Relay, 44, 1),
        500_000,
        "公共默认 N0 必须严格维持 4 Mbps (500 KB/s)"
    );

    // 喂入 40 Mbps（5_000_000 B/s raw * 0.85 = 4_250_000 B/s）新鲜接收端交付样本。
    let baseline = DatagramPacket::VideoDeliveryFeedback {
        route_epoch: 1,
        display_id: 0,
        latest_frame_seq: 1,
        received_wire_bytes: 1_000,
        receiver_elapsed_us: 10_000,
    };
    let sample = DatagramPacket::VideoDeliveryFeedback {
        route_epoch: 1,
        display_id: 0,
        latest_frame_seq: 2,
        received_wire_bytes: 501_000,
        receiver_elapsed_us: 110_000,
    };
    assert!(!fb.ingest_datagram(&baseline, t0));
    assert!(fb.ingest_datagram(&sample, t0 + Duration::from_millis(100)));

    let now = t0 + Duration::from_millis(100);
    let public_bounds = DeliveryRateBounds {
        r0_bps: 225_000,
        policy_cap_bps: fb.policy_cap_bps(TransportPathKind::Relay, 44, 1),
        cwnd_cap_bps: None,
        aggregate_display_cap_bps: None,
    };
    assert_eq!(fb.effective_rb_bps(public_bounds, now), 500_000);

    // 热切至 50 Mbps 自建中继：策略上限放宽至 6.25 MB/s，`R_b` 突破 4 Mbps 并受 cwnd 上限钳位。
    fb.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps: 50_000 });
    assert_eq!(
        fb.policy_cap_bps(TransportPathKind::Relay, 44, 1),
        6_250_000
    );
    assert_eq!(
        fb.policy_cap_bps(TransportPathKind::Relay, 44, 2),
        3_125_000
    );
    assert_eq!(
        fb.policy_cap_bps(TransportPathKind::Connecting, 44, 1),
        312_500,
        "Connecting 阶段即使在 50 Mbps 自建中继策略下也必须保持 2.5 Mbps 保守上限"
    );
    let custom_bounds = DeliveryRateBounds {
        r0_bps: 225_000,
        policy_cap_bps: fb.policy_cap_bps(TransportPathKind::Relay, 44, 1),
        cwnd_cap_bps: None,
        aggregate_display_cap_bps: None,
    };
    assert_eq!(fb.effective_rb_bps(custom_bounds, now), 4_250_000);
    let cwnd_limited = DeliveryRateBounds {
        cwnd_cap_bps: Some(1_500_000),
        ..custom_bounds
    };
    assert_eq!(fb.effective_rb_bps(cwnd_limited, now), 1_500_000);

    // 超界自定义值严格归一化至 [1_000, 50_000] kbps；回切 PublicDefault 立即恢复 4 Mbps 保护线。
    fb.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps: 200_000 });
    assert_eq!(
        fb.policy_cap_bps(TransportPathKind::Relay, 44, 1),
        6_250_000
    );
    fb.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps: 0 });
    assert_eq!(
        fb.relay_cap_policy(),
        RelayCapPolicy::Custom { cap_kbps: 1_000 },
        "直接构造 Custom {{ cap_kbps: 0 }} 时必须归一化至最小自定义上限而非误映射为 PublicDefault"
    );
    assert_eq!(fb.policy_cap_bps(TransportPathKind::Relay, 44, 1), 125_000);
    fb.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps: 100 });
    assert_eq!(fb.policy_cap_bps(TransportPathKind::Relay, 44, 1), 125_000);
    fb.set_relay_cap_policy(RelayCapPolicy::PublicDefault);
    assert_eq!(fb.policy_cap_bps(TransportPathKind::Relay, 44, 1), 500_000);
}

/// 验证单次 4K GoP 断链伴随 5 帧依赖 P 帧级联跳过时，
/// 独立网络丢失信号 `total_network_loss_signals()` 增量仅为 1（而非总丢帧 >= 6），
/// 在 44ms RTT / 0.0% 丢包下不会误触 `CongestionLevel::Severe` 死亡螺旋。
#[test]
fn single_4k_idr_gop_break_with_cascade_skips_does_not_trigger_abr_severe_death_spiral() {
    use nndesk_transport::{
        AbrConfig, AbrController, AbrSample, CongestionLevel, PeerConnectionStats, RelayCapPolicy,
    };

    let t0 = Instant::now();
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 4,
        ..VideoQueueConfig::default()
    });
    // 放入 1 帧 4K IDR + 4 帧 P 帧触发 1 次队列满溢断链，再入队 5 帧依赖 P 帧形成级联跳过。
    assert!(
        backlog
            .push(make_frame(1, true, 180_000, t0), t0)
            .is_empty()
    );
    for seq in 2..=4 {
        assert!(
            backlog
                .push(make_frame(seq, false, 16_000, t0), t0)
                .is_empty()
        );
    }
    let overflow = backlog.push(make_frame(5, false, 16_000, t0), t0);
    assert!(!overflow.is_empty());
    for seq in 6..=10 {
        let skipped = backlog.push(make_frame(seq, false, 16_000, t0), t0);
        assert_eq!(skipped, vec![seq]);
    }

    let metrics = backlog.metrics();
    assert_eq!(metrics.gop_chain_incidents, 1);
    assert!(
        metrics.dependent_skipped_frames >= 5,
        "应至少累计 5 帧依赖 P 帧级联跳过：got={}",
        metrics.dependent_skipped_frames
    );
    assert!(
        metrics.total_send_drops() >= 6,
        "总丢帧数应已被级联跳过放大至 >= 6：got={}",
        metrics.total_send_drops()
    );
    assert_eq!(metrics.total_network_loss_signals(), 1);

    let cfg = AbrConfig::default().with_relay_policy(RelayCapPolicy::Custom { cap_kbps: 50_000 });
    let mut abr = AbrController::new_for_path(cfg.clone(), TransportPathKind::Relay, 44);
    let stats_44ms_zero_loss = PeerConnectionStats {
        path_kind: TransportPathKind::Relay,
        rtt_ms: 44,
        packet_loss_pct: 0.0,
        ..PeerConnectionStats::default()
    };
    let _ = abr.observe(&AbrSample {
        stats: stats_44ms_zero_loss.clone(),
        dropped_video_frames: 0,
        sampled_at: t0,
    });
    let fixed_decision = abr.observe(&AbrSample {
        stats: stats_44ms_zero_loss.clone(),
        dropped_video_frames: metrics.total_network_loss_signals(),
        sampled_at: t0 + Duration::from_millis(300),
    });
    assert_ne!(
        fixed_decision.congestion_level,
        CongestionLevel::Severe,
        "44ms RTT / 0.0% 丢包下使用独立断链信号(增量=1)不应误判 Severe：{fixed_decision:?}"
    );

    // 对照验证：旧信号 `total_send_drops()`（增量 >= 6）在同一场景会直接误判为 Severe。
    let mut legacy_abr = AbrController::new_for_path(cfg, TransportPathKind::Relay, 44);
    let _ = legacy_abr.observe(&AbrSample {
        stats: stats_44ms_zero_loss.clone(),
        dropped_video_frames: 0,
        sampled_at: t0,
    });
    let legacy_decision = legacy_abr.observe(&AbrSample {
        stats: stats_44ms_zero_loss,
        dropped_video_frames: metrics.total_send_drops(),
        sampled_at: t0 + Duration::from_millis(300),
    });
    assert_eq!(legacy_decision.congestion_level, CongestionLevel::Severe);
}

/// Issue #83 Round 2 回归：4K HEVC 经 50 Mbps / 31 ms 自建中继冷启动（1.8 Mbps 种子，180 KB IDR + 12–30 KB P 帧）。
/// 验证关键帧回执到达即刻将 `U` 核销归零、零误判 `ResetImmediate`、P 帧持续准入，且 ABR 在 12s 内爬升至 >= 16 Mbps。
#[test]
fn issue83_4k_hevc_50mbps_31ms_custom_relay_reconciles_idr_and_ramps_abr() {
    use nndesk_transport::{
        AbrConfig, AbrController, AbrSample, PeerConnectionStats, RelayCapPolicy,
        video_gop_stream::{
            DrainingGopAdjudication, decide_gop_termination, evaluate_gop_budget_step_with_rb,
        },
        video_sender::{DeliveryRateBounds, SenderFeedbackHandle},
    };

    const RELAY_CAP_KBPS: u32 = 50_000;
    const RELAY_CAP_BPS: u64 = (RELAY_CAP_KBPS as u64) * 1_000 / 8;
    const RTT: Duration = Duration::from_millis(31);
    const IDR_BYTES: usize = 180_000;
    const POLL_STEP: Duration = Duration::from_millis(5);

    let t0 = Instant::now();
    let policy = RelayCapPolicy::Custom {
        cap_kbps: RELAY_CAP_KBPS,
    };
    let mut cfg = AbrConfig::default().with_relay_policy(policy);
    let seed_kbps = nndesk_transport::abr_config::initial_bitrate_for_path_with_relay(
        &nndesk_domain::StreamProfile::balanced(),
        TransportPathKind::Relay,
        31,
        policy,
    );
    assert_eq!(seed_kbps, 1_800);
    cfg.initial_bitrate_kbps = seed_kbps;
    let mut abr = AbrController::new_for_path(cfg, TransportPathKind::Relay, 31);
    let fb = SenderFeedbackHandle::new(0, true);
    fb.set_relay_cap_policy(RelayCapPolicy::Custom {
        cap_kbps: RELAY_CAP_KBPS,
    });
    // 内部代次 0 对应线缆 route_epoch = 1。
    assert!(fb.sync_identity(0, 0, 0, None));
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    let mut estimator = GopStreamEstimator::new(t0);
    let one_way = Duration::from_millis(16);
    let mut rx_bytes = 0u64;
    let mut rx_last_emit: Option<Instant> = None;
    let mut confirmed_seq: Option<u64> = None;
    // 在途队列：(sender_arrival_time, rx_seq, cum_bytes, rx_elapsed_us, is_keyframe)
    let mut in_flight_receipts: std::collections::VecDeque<(Instant, u64, u64, u64, bool)> =
        std::collections::VecDeque::new();
    // 模拟发送端写出后经过单向延迟到达接收端，再由接收端按真实规则决定立即/节流回传。
    let mut in_flight_frames: std::collections::VecDeque<(Instant, u64, u64, bool)> =
        std::collections::VecDeque::new();

    // 发送初始 4K IDR（seq=1，180 KB），冷启动种子严格为 1_800 kbps；首次采样仅建立基线。
    let _ = abr.observe(&AbrSample {
        stats: PeerConnectionStats {
            path_kind: TransportPathKind::Relay,
            rtt_ms: 31,
            packet_loss_pct: 0.0,
            ..PeerConnectionStats::default()
        },
        dropped_video_frames: 0,
        sampled_at: t0,
    });
    let cold_pacing = compute_relay_link_pacing(TransportPathKind::Relay, RTT, None, 1, seed_kbps);
    estimator.record_written_with_seq(IDR_BYTES, true, Some(1), t0, cold_pacing.slot_bps);
    in_flight_frames.push_back((t0 + one_way, 1, IDR_BYTES as u64, true));

    // IDR 在 31ms 回执到达前模拟 U > 0；一旦回执到达立即核销归零且零 ResetImmediate。
    assert!(
        estimator.estimated_unsent_bytes(t0 + Duration::from_millis(20), cold_pacing.slot_bps) > 0
    );
    let mut current_kbps = seed_kbps;
    let mut next_abr_tick = t0 + Duration::from_millis(300);
    let mut next_frame_at = t0 + Duration::from_millis(33);
    let mut seq = 1u64;
    let mut admitted_deltas = 0u64;
    let mut false_resets = 0u64;
    let mut max_kbps = current_kbps;
    let mut pending_delta: Option<(u64, u64, Instant)> = None;
    let mut idr_reconciled_at_first_receipt = false;
    let mut rx_started_at: Option<Instant> = None;

    for step_ms in 1..=12_000u64 {
        let now = t0 + Duration::from_millis(step_ms);
        let pacing =
            compute_relay_link_pacing(TransportPathKind::Relay, RTT, None, 1, current_kbps);
        let bounds = DeliveryRateBounds {
            r0_bps: pacing.slot_bps,
            policy_cap_bps: RELAY_CAP_BPS,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        };

        // 帧到达接收端：关键帧绕过 100ms 节流立即回传，普通帧每 100ms 回传一次。
        while in_flight_frames
            .front()
            .is_some_and(|(arrive, _, _, _)| *arrive <= now)
        {
            let (rx_now, f_seq, f_bytes, is_kf) = in_flight_frames.pop_front().unwrap();
            let started = *rx_started_at.get_or_insert(rx_now);
            rx_bytes = rx_bytes.saturating_add(f_bytes);
            let due = is_kf
                || rx_last_emit.is_none_or(|prev| {
                    rx_now.saturating_duration_since(prev) >= Duration::from_millis(100)
                });
            if due {
                rx_last_emit = Some(rx_now);
                let elapsed_us = rx_now.saturating_duration_since(started).as_micros() as u64;
                in_flight_receipts.push_back((
                    rx_now + one_way,
                    f_seq,
                    rx_bytes,
                    elapsed_us,
                    is_kf,
                ));
            }
        }

        // 到达发送端的交付反馈包。
        while in_flight_receipts
            .front()
            .is_some_and(|(arrive, _, _, _, _)| *arrive <= now)
        {
            let (_, rx_seq, cum_bytes, elapsed_us, is_kf) = in_flight_receipts.pop_front().unwrap();
            let pkt = DatagramPacket::VideoDeliveryFeedback {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: rx_seq,
                received_wire_bytes: cum_bytes,
                receiver_elapsed_us: elapsed_us,
            };
            let _ = fb.ingest_datagram(&pkt, now);
            confirmed_seq = Some(confirmed_seq.map_or(rx_seq, |prev| prev.max(rx_seq)));
            let rb = fb.effective_rb_bps(bounds, now);
            let eff_drain = pacing.slot_bps.max(rb);
            estimator.reconcile_confirmed_seq(confirmed_seq, now, eff_drain);
            if is_kf && rx_seq == 1 {
                assert_eq!(
                    estimator.estimated_unsent_bytes(now, eff_drain),
                    0,
                    "4K IDR 回执到达后必须立即核销 U 为 0"
                );
                assert_eq!(
                    decide_gop_termination(false, estimator.estimated_unsent_bytes(now, eff_drain)),
                    DrainingGopAdjudication::FinishGracefully
                );
                idr_reconciled_at_first_receipt = true;
            }
        }

        let rb = fb.effective_rb_bps(bounds, now);
        let eff_drain = pacing.slot_bps.max(rb);
        estimator.reconcile_confirmed_seq(confirmed_seq, now, eff_drain);

        if pending_delta.is_none() && now >= next_frame_at {
            seq += 1;
            // 按当前目标码率约束编码器帧大小（在 12–30 KB 区间内），贴合真实编码器 RC 行为。
            let rc_target_bytes =
                ((u64::from(current_kbps) * 1_000 / 8) / 30).clamp(12_000, 30_000);
            let frame_bytes = (12_000 + (seq % 4) * 6_000).min(rc_target_bytes);
            pending_delta = Some((seq, frame_bytes, now));
            next_frame_at += Duration::from_millis(33);
        }

        if let Some((f_seq, f_bytes, enqueued_at)) = pending_delta {
            let unsent = estimator.estimated_unsent_bytes(now, eff_drain);
            backlog.set_outstanding_debt_bytes(unsent);
            let remaining =
                relay_delta_deadline().saturating_sub(now.saturating_duration_since(enqueued_at));
            let gop_sample = GopPacingSample {
                slot_bps: pacing.slot_bps,
                budget_bytes: pacing.budget_bytes,
                route_changed: false,
                strict_relay_pacing: true,
            };
            let mut step =
                evaluate_gop_budget_step_with_rb(&gop_sample, rb, unsent, f_bytes, remaining);
            if matches!(step, GopBudgetStep::Drop)
                && estimator.has_unconfirmed_frames()
                && unsent > 0
                && !remaining.is_zero()
                && f_bytes > pacing.budget_bytes
                && u128::from(f_bytes).saturating_mul(1_000_000_000)
                    <= u128::from(rb.max(1)).saturating_mul(remaining.as_nanos())
            {
                step = GopBudgetStep::Wait(remaining.min(POLL_STEP));
            }
            match step {
                GopBudgetStep::Ready => {
                    pending_delta = None;
                    estimator.record_written_with_seq(
                        f_bytes as usize,
                        false,
                        Some(f_seq),
                        now,
                        eff_drain,
                    );
                    admitted_deltas += 1;
                    in_flight_frames.push_back((now + one_way, f_seq, f_bytes, false));
                }
                GopBudgetStep::Wait(_) => {}
                GopBudgetStep::Drop => {
                    pending_delta = None;
                    false_resets += 1;
                    backlog.record_in_flight_reset();
                }
            }
        }

        if now >= next_abr_tick {
            let decision = abr.observe(&AbrSample {
                stats: PeerConnectionStats {
                    path_kind: TransportPathKind::Relay,
                    rtt_ms: 31,
                    packet_loss_pct: 0.0,
                    ..PeerConnectionStats::default()
                },
                dropped_video_frames: backlog.metrics().total_network_loss_signals(),
                sampled_at: now,
            });
            current_kbps = decision.recommended_bitrate_kbps;
            max_kbps = max_kbps.max(current_kbps);
            next_abr_tick += Duration::from_millis(300);
        }
    }

    assert!(idr_reconciled_at_first_receipt);
    assert_eq!(
        false_resets, 0,
        "50 Mbps / 31 ms 自建中继闭环不应出现误判 ResetImmediate"
    );
    assert!(
        admitted_deltas >= 200,
        "P 帧应顺利持续准入：admitted={admitted_deltas}"
    );
    assert!(
        max_kbps >= 16_000,
        "ABR 应在 12s 内从 1.8 Mbps 爬升至 >= 16 Mbps：max_kbps={max_kbps}"
    );
}

/// Issue #83 Round 2 对照回归：2.664 Mbps 慢链路上未确认的 180 KB IDR 在物理交付前绝不提前清零 `U`，
/// 超大 P 帧保护与无序号/追踪溢出防护不退化。
#[test]
fn issue83_slow_2664kbps_link_never_clears_unconfirmed_idr_before_receipt() {
    use nndesk_transport::video_gop_stream::{DeltaAdmission, evaluate_delta_admission_with_rb};

    const VPS_BPS: u64 = 2_664_000 / 8; // 333_000 B/s
    const IDR_BYTES: usize = 180_000;
    let t0 = Instant::now();
    let pacing = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(80),
        None,
        1,
        2_664,
    );
    assert_eq!(pacing.slot_bps, VPS_BPS);

    let mut est = GopStreamEstimator::new(t0);
    est.record_written_with_seq(IDR_BYTES, true, Some(10), t0, VPS_BPS);
    assert!(est.has_unconfirmed_frames());

    // 物理传输期间无回执或仅收到更早帧号回执：U 必须维持 > 0，绝不可提前归零。
    let mid = t0 + Duration::from_millis(200);
    est.reconcile_confirmed_seq(None, mid, VPS_BPS);
    let unsent_mid = est.estimated_unsent_bytes(mid, VPS_BPS);
    assert!(
        unsent_mid >= 100_000,
        "200ms 时 180KB IDR 仍在 2.664Mbps 慢链路上在途：unsent={unsent_mid}"
    );
    est.reconcile_confirmed_seq(Some(9), mid, VPS_BPS);
    assert_eq!(est.estimated_unsent_bytes(mid, VPS_BPS), unsent_mid);

    // 超大 P 帧在未确认 IDR 在途期间仍严格 Drop，保护慢链路不被突发拥塞打崩。
    assert_eq!(
        evaluate_delta_admission_with_rb(
            unsent_mid,
            40_000,
            pacing.budget_bytes,
            VPS_BPS,
            VPS_BPS,
            Duration::from_millis(160),
        ),
        DeltaAdmission::Drop
    );

    // 混合无序号写入（frame_seq = None）时，即使旧序号 10 被确认也不得误清未追踪字节。
    est.record_written(20_000, false, mid, VPS_BPS);
    est.reconcile_confirmed_seq(Some(10), mid, VPS_BPS);
    assert!(
        est.estimated_unsent_bytes(mid, VPS_BPS) > 0,
        "存在无序号在途写入时不得被 reconcile_confirmed_seq 误清零"
    );

    // 物理排空完成后自动清空溢出标志，恢复精确追踪。
    let drained_at = t0 + Duration::from_millis(1_000);
    assert_eq!(est.estimated_unsent_bytes(drained_at, VPS_BPS), 0);
    est.reconcile_confirmed_seq(None, drained_at, VPS_BPS);
    assert!(!est.has_unconfirmed_frames());
}
