//! 视频交付反馈估计与显示器生命周期的回归测试。
//! @author kongweiguang

use super::*;

fn bounds(r0: u64, policy: u64, cwnd: Option<u64>, agg: Option<u64>) -> DeliveryRateBounds {
    DeliveryRateBounds {
        r0_bps: r0,
        policy_cap_bps: policy,
        cwnd_cap_bps: cwnd,
        aggregate_display_cap_bps: agg,
    }
}

/// 验证 `R_b` 估计器在缺失、未协商、乱序、过期、样本不足时均安全回退 `R_0`，
/// 并受策略/拥塞窗口/多屏聚合上限联合钳位。
#[test]
fn estimator_fallbacks_clamps_and_invalidates_on_native_path_change() {
    let t0 = Instant::now();
    let b = bounds(92_750, 333_000, Some(300_000), Some(280_000));
    let mut est = VideoDeliveryFeedbackEstimator::new(false);
    assert_eq!(est.effective_rb_bps(b, t0), 92_750);

    est.set_enabled(true);
    let id0 = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: Some(PathId::from(10u32)),
        display_id: 0,
    };
    assert!(est.sync_identity(id0));
    assert!(!est.sync_identity(id0));
    assert_eq!(est.effective_rb_bps(b, t0), 92_750);

    // 首条样本仅建立基线。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0
    ));
    assert_eq!(est.effective_rb_bps(b, t0), 92_750);

    // 时长或字节不足：拒绝更新估值。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 2_000,
            receiver_elapsed_us: 20_000,
        },
        t0 + Duration::from_millis(10)
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(10)),
        92_750
    );

    // 有效窗口：100ms 收到 30_000B => 300_000 B/s * 0.85 = 255_000 B/s。
    assert!(est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 5,
            received_wire_bytes: 31_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100)
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        255_000
    );

    // 乱序倒退样本必须被忽略。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 4,
            received_wire_bytes: 40_000,
            receiver_elapsed_us: 210_000,
        },
        t0 + Duration::from_millis(200)
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(200)),
        255_000
    );

    // 受到更紧的 cwnd 上限钳位。
    let tight = bounds(92_750, 333_000, Some(180_000), Some(280_000));
    assert_eq!(
        est.effective_rb_bps(tight, t0 + Duration::from_millis(200)),
        180_000
    );

    // 过期后回退 R_0。
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(800)),
        92_750
    );

    // 即使 route_epoch 未变，native Iroh PathId 变化也必须立即失效旧 R_b 与基线。
    let id1 = DeliveryPathIdentity {
        native_path_id: Some(PathId::from(11u32)),
        ..id0
    };
    assert!(est.sync_identity(id1));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(150)),
        92_750
    );
}

/// 新鲜反馈可降到 `R_0` 以下，并在极低速率样本下钳到 1 B/s 安全地板。
#[test]
fn fresh_low_feedback_lowers_rate_to_safe_minimum() {
    let t0 = Instant::now();
    let b = bounds(200_000, 500_000, None, None);
    let identity = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: None,
        display_id: 0,
    };
    let mut measured = VideoDeliveryFeedbackEstimator::new(true);
    measured.sync_identity(identity);
    assert!(!measured.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert!(measured.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 21_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        measured.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        170_000
    );

    let mut floor_limited = VideoDeliveryFeedbackEstimator::new(true);
    floor_limited.sync_identity(identity);
    assert!(!floor_limited.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert!(floor_limited.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 30_000,
            receiver_elapsed_us: u64::MAX,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        floor_limited.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        1
    );
}

/// 新鲜高吞吐反馈可越过 `R_0`，并受策略、拥塞窗口和多屏聚合三项上限联合约束。
#[test]
fn fresh_high_feedback_rises_to_the_tightest_upper_bound() {
    let t0 = Instant::now();
    let mut estimator = VideoDeliveryFeedbackEstimator::new(true);
    estimator.sync_identity(DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: None,
        display_id: 0,
    });
    assert!(!estimator.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert!(estimator.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 301_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    let now = t0 + Duration::from_millis(100);
    let all_caps = bounds(200_000, 900_000, Some(500_000), Some(350_000));
    assert_eq!(all_caps.effective_upper_bound_bps(), 350_000);
    assert_eq!(estimator.effective_rb_bps(all_caps, now), 350_000);
    assert_eq!(
        estimator.effective_rb_bps(bounds(200_000, 280_000, Some(500_000), Some(350_000)), now),
        280_000
    );
    assert_eq!(
        estimator.effective_rb_bps(bounds(200_000, 900_000, Some(275_000), Some(350_000)), now),
        275_000
    );
    assert_eq!(
        estimator.effective_rb_bps(bounds(200_000, 900_000, Some(500_000), Some(180_000)), now),
        180_000
    );
}

/// 初始中继路径无需先升级即可接受真实的接收端反馈。
#[test]
fn fresh_relay_feedback_updates_sender_before_route_upgrade() {
    let now = Instant::now();
    let handle = crate::video_sender::SenderFeedbackHandle::new(7, true);
    handle.sync_identity(0, 0, 0, None);
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    tracker.record_received_frame(1, 7, 1, 8_000, now);
    let baseline = tracker
        .poll_ready_samples(true, Duration::ZERO, now)
        .pop()
        .unwrap();
    assert!(!handle.ingest_datagram(&baseline.into_datagram().unwrap(), now));

    let later = now + Duration::from_millis(100);
    tracker.record_received_frame(1, 7, 2, 30_000, later);
    let sample = tracker
        .poll_ready_samples(true, Duration::ZERO, later)
        .pop()
        .unwrap();
    assert!(handle.ingest_datagram(&sample.into_datagram().unwrap(), later));
    assert!(handle.effective_rb_bps(bounds(50_000, 400_000, None, None), later) > 50_000);
}

/// 接收端显示器反馈状态与接收槽位采用相同上限。
#[test]
fn tracker_is_bounded_and_release_discards_old_counters() {
    let now = Instant::now();
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    for display_id in 0..17 {
        tracker.record_received_frame(
            1,
            display_id,
            1,
            5_000,
            now + Duration::from_millis(u64::from(display_id)),
        );
    }
    assert!(tracker.displays.len() <= crate::video_incoming_queue::MAX_TRACKED_DISPLAYS);
    assert!(
        !tracker.displays.contains_key(&0),
        "满容量时淘汰最久未更新的槽位并清理其累计字节"
    );
    tracker.reset_display(16);
    assert!(!tracker.displays.contains_key(&16));
    tracker.record_received_frame(1, 16, 2, 100, now + Duration::from_millis(20));
    let sample = tracker
        .poll_ready_samples(true, Duration::ZERO, now + Duration::from_millis(21))
        .into_iter()
        .find(|sample| sample.display_id == 16)
        .unwrap();
    assert_eq!(sample.received_wire_bytes, 100);
}

/// 已读取帧头的旧流不得在路径切换、退订重订或槽位淘汰后写入新反馈。
#[test]
fn late_stream_cannot_contaminate_new_display_incarnation() {
    let now = Instant::now();
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    let last_generation = u64::from(u16::MAX) - 1;
    let (old, _, _) = tracker.prepare_display(last_generation, 3, now);
    assert!(tracker.accept_stream_frame(3, last_generation, old, 4, true, now));
    let (wrapped, reset, _) = tracker.prepare_display(last_generation + 1, 3, now);
    assert!(reset);
    assert_ne!(old, wrapped);
    assert!(!tracker.accept_stream_frame(3, last_generation, old, 4, false, now));
    assert!(tracker.accept_stream_frame(3, last_generation + 1, wrapped, 0, true, now));

    tracker.reset_display(3);
    let (resubscribed, _, _) = tracker.prepare_display(last_generation + 1, 3, now);
    assert_ne!(wrapped, resubscribed);
    assert!(!tracker.accept_stream_frame(3, last_generation + 1, wrapped, 0, false, now));
    for display in 4..20 {
        tracker.prepare_display(last_generation + 1, display, now);
    }
    assert!(!tracker.accept_stream_frame(3, last_generation + 1, resubscribed, 0, false, now));
}

/// 建立完全隔离的环回 QUIC 连接，避免回归测试依赖外部中继。
async fn feedback_loopback_pair() -> (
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

/// 旧版对端第一次切换时携带线缆代次 1，仍须隔离旧连接的流。
#[test]
fn legacy_first_prefixed_epoch_advances_generation() {
    let generation = std::sync::atomic::AtomicU64::new(0);
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    assert_eq!(tracker.accept_prefix(&generation, 1), Some(1));
    assert_eq!(tracker.wire_epoch(1), 1);
    assert_eq!(tracker.accept_prefix(&generation, 2), Some(2));
    assert_eq!(tracker.wire_epoch(2), 2);
    assert_eq!(tracker.accept_prefix(&generation, 1), None);
}

/// 真实 QUIC 发送与接收循环在初始路径交换 29 字节反馈，不依赖直连升级。
#[tokio::test]
async fn real_sender_receiver_exchange_initial_epoch_feedback_datagrams() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize},
    };

    use bytes::Bytes;
    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
    use tokio::sync::{Notify, watch};
    use tokio_util::sync::CancellationToken;

    use crate::{
        multiplexer_sidecar::MediaRoute,
        quic_adapter::QuicConn,
        video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig},
        video_receiver::{IncomingVideoQueue, run_video_receiver_with_feedback},
        video_sender::{
            BudgetPauseState, SenderFeedbackHandle, SenderSlotHooks,
            run_video_sender_with_slot_and_feedback,
        },
    };

    let (_server_ep, _client_ep, client, server) = feedback_loopback_pair().await;

    let shutdown = CancellationToken::new();
    let incoming = IncomingVideoQueue::new();
    let receiver_metrics = Arc::new(Mutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let tracker = Arc::new(Mutex::new(VideoDeliveryFeedbackTracker::new()));
    let received_epoch = Arc::new(AtomicU64::new(0));
    let feedback_conn = server.clone();
    let callback = Arc::new(move |packet: DatagramPacket| {
        let bytes = packet.to_bytes().unwrap();
        assert_eq!(bytes.len(), 29);
        feedback_conn.send_datagram(Bytes::from(bytes)).unwrap();
    });
    let receiver_task = tokio::spawn(run_video_receiver_with_feedback(
        QuicConn::Iroh(server),
        Arc::clone(&received_epoch),
        Arc::clone(&incoming),
        receiver_metrics,
        Arc::new(|| {}),
        Arc::new(AtomicBool::new(true)),
        Some(callback),
        tracker,
        shutdown.clone(),
    ));

    let backlog = Arc::new(Mutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let notify = Arc::new(Notify::new());
    let feedback = SenderFeedbackHandle::new(7, true);
    let (_pause_tx, pause_rx) = watch::channel(BudgetPauseState::default());
    let sender_task = tokio::spawn(run_video_sender_with_slot_and_feedback(
        MediaRoute::new(client.clone()),
        Arc::clone(&backlog),
        Arc::clone(&notify),
        Arc::new(Notify::new()),
        Arc::new(|| {}),
        SenderSlotHooks {
            shared_skip_flag: Arc::new(AtomicBool::new(false)),
            bp_handle: None,
            active_slot_count: Arc::new(AtomicUsize::new(1)),
            target_bitrate_kbps: Arc::new(AtomicU32::new(2_664)),
            budget_pause_rx: pause_rx,
        },
        Some(feedback.clone()),
        shutdown.clone(),
    ));

    for seq in 1..=2 {
        if seq == 2 {
            // 以生产反馈节流周期驱动第二帧，形成可测量的接收时间窗口。
            let mut pacing = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_millis(120),
                Duration::from_millis(120),
            );
            pacing.tick().await;
        }
        let now = Instant::now();
        let flags = if seq == 1 {
            FrameFlags::empty().with(FrameFlags::KEY_FRAME)
        } else {
            FrameFlags::empty()
        };
        let frame = QueuedVideoFrame {
            header: VideoFrameHeader::new(seq, seq, 7, WireVideoCodec::Hevc, flags, 8_192),
            payload: Bytes::from(vec![0x22; 8_192]),
            enqueued_at: now,
        };
        backlog.lock().unwrap().push(frame, now);
        notify.notify_one();
        let delivered = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.header.frame_seq, seq);
        let wire = tokio::time::timeout(Duration::from_secs(3), client.read_datagram())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wire.len(), 29);
        let packet = DatagramPacket::decode(&wire).unwrap();
        assert!(matches!(
            packet,
            DatagramPacket::VideoDeliveryFeedback {
                route_epoch: 1,
                display_id: 7,
                ..
            }
        ));
        assert_eq!(feedback.ingest_datagram(&packet, Instant::now()), seq == 2);
    }
    assert!(
        feedback.effective_rb_bps(bounds(1_000, 1_000_000, None, None), Instant::now()) > 1_000
    );

    // 旧对端首个切换前导为 1；即使旧版初始流还在，也要进入新的内部代际。
    let mut legacy = client.open_uni().await.unwrap();
    legacy
        .write_all(&crate::video_epoch::prefix(0))
        .await
        .unwrap();
    let legacy_header = VideoFrameHeader::new(
        3,
        3,
        7,
        WireVideoCodec::Hevc,
        FrameFlags::empty().with(FrameFlags::KEY_FRAME),
        8_192,
    );
    legacy
        .write_all(&legacy_header.to_bytes().unwrap())
        .await
        .unwrap();
    legacy.write_all(&[0x44; 8_192]).await.unwrap();
    legacy.finish().unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered.header.frame_seq, 3);
    assert_eq!(received_epoch.load(std::sync::atomic::Ordering::Acquire), 1);
    let wire = tokio::time::timeout(Duration::from_secs(3), client.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        DatagramPacket::decode(&wire).unwrap(),
        DatagramPacket::VideoDeliveryFeedback {
            route_epoch: 1,
            display_id: 7,
            ..
        }
    ));

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), sender_task)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), receiver_task)
        .await
        .unwrap()
        .unwrap();
}

/// 在真实接收流上跨越 `65535 -> 1`，并让旧代载荷在切换完成后才结束。
#[tokio::test]
async fn real_receiver_wrap_delivers_new_stream_and_rejects_late_payload() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
    use tokio_util::sync::CancellationToken;

    use crate::{
        quic_adapter::QuicConn,
        video_queue::{VideoFrameBacklog, VideoQueueConfig},
        video_receiver::{IncomingVideoQueue, run_video_receiver_with_feedback},
    };

    let (_server_ep, _client_ep, client, server) = feedback_loopback_pair().await;
    let generation = u64::from(u16::MAX) - 1;
    let received_epoch = Arc::new(AtomicU64::new(generation));
    let tracker = Arc::new(Mutex::new(VideoDeliveryFeedbackTracker::new()));
    let incoming = IncomingVideoQueue::new();
    let shutdown = CancellationToken::new();
    let (feedback_tx, mut feedback_rx) = tokio::sync::mpsc::unbounded_channel();
    let callback = Arc::new(move |packet| {
        feedback_tx.send(packet).unwrap();
    });
    let receiver = tokio::spawn(run_video_receiver_with_feedback(
        QuicConn::Iroh(server),
        Arc::clone(&received_epoch),
        Arc::clone(&incoming),
        Arc::new(Mutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        ))),
        Arc::new(|| {}),
        Arc::new(AtomicBool::new(true)),
        Some(callback),
        Arc::clone(&tracker),
        shutdown.clone(),
    ));
    let header = |seq, display| {
        VideoFrameHeader::new(
            seq,
            seq,
            display,
            WireVideoCodec::Hevc,
            FrameFlags::empty().with(FrameFlags::KEY_FRAME),
            8_192,
        )
        .to_bytes()
        .unwrap()
    };
    let payload = vec![0x33; 8_192];

    let mut before = client.open_uni().await.unwrap();
    before
        .write_all(&crate::video_epoch::prefix(generation))
        .await
        .unwrap();
    before.write_all(&header(10, 7)).await.unwrap();
    before.write_all(&payload).await.unwrap();
    before.finish().unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((first.header.display_id, first.header.frame_seq), (7, 10));

    let mut late = client.open_uni().await.unwrap();
    late.write_all(&crate::video_epoch::prefix(generation))
        .await
        .unwrap();
    late.write_all(&header(11, 8)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if tracker.lock().unwrap().displays.contains_key(&8) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("旧代帧头必须先进入载荷等待");

    for (seq, display) in [(12, 7), (13, 8)] {
        let mut next = client.open_uni().await.unwrap();
        next.write_all(&crate::video_epoch::prefix(generation + 1))
            .await
            .unwrap();
        next.write_all(&header(seq, display)).await.unwrap();
        next.write_all(&payload).await.unwrap();
        next.finish().unwrap();
        let delivered = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (delivered.header.display_id, delivered.header.frame_seq),
            (display, seq)
        );
    }
    assert_eq!(received_epoch.load(Ordering::Acquire), generation + 1);
    late.write_all(&payload).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), late.stopped())
        .await
        .unwrap()
        .unwrap();
    {
        let guard = tracker.lock().unwrap();
        let state = guard.displays.get(&8).unwrap();
        assert_eq!(state.route_epoch, 1);
        assert_eq!(state.latest_frame_seq, 13);
        assert_eq!(
            state.received_wire_bytes,
            (8_192 + nndesk_protocol::VIDEO_FRAME_HEADER_SIZE) as u64
        );
    }
    let mut observed = Vec::new();
    for _ in 0..3 {
        observed.push(
            tokio::time::timeout(Duration::from_secs(3), feedback_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert!(observed.iter().any(|packet| matches!(
        packet,
        DatagramPacket::VideoDeliveryFeedback {
            route_epoch: 1,
            display_id: 8,
            ..
        }
    )));
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), receiver)
        .await
        .unwrap()
        .unwrap();
}
