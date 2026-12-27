// @author kongweiguang

use super::*;

#[test]
fn negotiated_traversal_requires_both_sides_and_respects_split_force_relay() {
    let state = NegotiatedTraversalState::new(false);
    assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);

    // 仅远端声明不生效（避免信号越过尚未冲刷的 PeerCapabilitiesExt）
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
    assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);

    // 本端冲刷完成后升级至 V3（同时声明 V2 兼容位）
    state.record_local_published_features(
        FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2 | FEAT_TRAVERSAL_V3,
    );
    assert_eq!(state.negotiated(), NegotiatedTraversal::V3);

    let permit_v3 = state.issue_round_permit(42).expect("v3 permit");
    assert!(permit_v3.is_valid());

    // 协商版本从 V3 降级为 V2（OOB 仍开启）：活跃 V3 许可必须立即失效
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2);
    assert_eq!(state.negotiated(), NegotiatedTraversal::V2);
    assert!(!permit_v3.is_valid());

    // 远端 SetForceRelay(false) 绝不能清除本机 force_relay
    state.set_local_force_relay(true);
    assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);
    state.set_remote_force_relay(true);
    state.set_remote_force_relay(false);
    assert!(state.snapshot().force_relay.local_force_relay);
    assert!(state.snapshot().force_relay.effective());
    assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);

    // 解除本机策略后恢复 V2
    state.set_local_force_relay(false);
    assert_eq!(state.negotiated(), NegotiatedTraversal::V2);

    // 不可变策略同样无法被本机或远端清除
    let immutable = NegotiatedTraversalState::new(true);
    immutable.record_local_published_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
    immutable.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
    immutable.set_local_force_relay(false);
    immutable.set_remote_force_relay(false);
    assert!(immutable.snapshot().force_relay.effective());
    assert_eq!(immutable.negotiated(), NegotiatedTraversal::Disabled);
}

#[test]
fn allows_message_gates_upgrade_signals_but_permits_cleanup() {
    let abort = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Abort {
        session_nonce: 1,
        reason: "cancel".into(),
    });
    let receipt = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::ControlReceipt {
        session_nonce: 1,
        delivered: 10,
    });
    let resume = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::ResumePrimary {
        session_nonce: 1,
        acknowledged: 8,
    });
    let v3_ready = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV3Ready {
        session_nonce: 1,
        actual_sockets: 64,
    });
    let v1_ready = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Ready { session_nonce: 1 });
    let caps = ControlMessage::PeerCapabilitiesExt {
        feature_bits: FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3,
        hw_encode: false,
        capture_backend: "test".into(),
    };

    assert!(NegotiatedTraversal::Disabled.allows_message(&caps));
    assert!(NegotiatedTraversal::Disabled.allows_message(&abort));
    assert!(NegotiatedTraversal::Disabled.allows_message(&receipt));
    assert!(NegotiatedTraversal::Disabled.allows_message(&resume));
    assert!(!NegotiatedTraversal::Disabled.allows_message(&v1_ready));
    assert!(!NegotiatedTraversal::Disabled.allows_message(&v3_ready));
    assert!(!NegotiatedTraversal::V2.allows_message(&v3_ready));
    assert!(NegotiatedTraversal::V3.allows_message(&v3_ready));
}

#[test]
fn round_permit_revokes_without_changing_policy_and_isolates_new_rounds() {
    let state = NegotiatedTraversalState::new(false);
    state.record_local_published_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);

    let p1 = state.issue_round_permit(100).unwrap();
    let policy_gen_before = state.snapshot().policy_generation;
    state.revoke_active_round(RoundRevokeReason::Timeout);
    assert!(!p1.is_valid());
    assert_eq!(state.snapshot().policy_generation, policy_gen_before);

    let p2 = state.issue_round_permit(200).unwrap();
    assert!(p2.is_valid());
    assert_eq!(p2.session_nonce(), 200);
    p2.revoke();
    assert!(!p2.is_valid());

    let p3 = state.issue_round_permit(300).unwrap();
    assert!(p3.is_valid());
}

/// 快照写入受阻时，后续策略修改和撤销不得越过尚未发布的前序代次。
#[test]
fn policy_publication_serializes_concurrent_mutation_and_revocation() {
    use std::{sync::mpsc, thread, time::Duration};

    let state = Arc::new(NegotiatedTraversalState::new(false));
    state.record_local_published_features(FEAT_OOB_P2P_UPGRADE);
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE);
    let permit = state.issue_round_permit(7).unwrap();
    let held_snapshot = state.tx.borrow();
    let (first_entered_tx, first_entered_rx) = mpsc::channel();
    let first_state = Arc::clone(&state);
    let first = thread::spawn(move || {
        first_state.mutate(|snapshot| {
            first_entered_tx.send(()).unwrap();
            snapshot.force_relay.set_local(true)
        });
    });
    first_entered_rx.recv().unwrap();

    let (second_entered_tx, second_entered_rx) = mpsc::channel();
    let second_state = Arc::clone(&state);
    let second = thread::spawn(move || {
        second_state.mutate(|snapshot| {
            second_entered_tx.send(()).unwrap();
            snapshot.force_relay.set_remote(true)
        });
    });
    let revoke_state = Arc::clone(&state);
    let revoker = thread::spawn(move || {
        revoke_state.revoke_active_round(RoundRevokeReason::NetworkChange);
    });

    let second_entered_early = second_entered_rx
        .recv_timeout(Duration::from_millis(200))
        .is_ok();
    drop(held_snapshot);
    first.join().unwrap();
    second.join().unwrap();
    revoker.join().unwrap();

    assert!(!second_entered_early, "后续更新不得越过尚未发布的策略");
    assert_eq!(state.snapshot(), *state.mu.lock().unwrap());
    assert!(!permit.is_valid(), "撤销后的许可不得被旧快照复活");
}

/// 仅双边发布后才能签发许可，切换提交必须同时匹配随机数与当前代次。
#[test]
fn cutover_commit_requires_bilateral_permit_matching_nonce_and_generation() {
    let state = NegotiatedTraversalState::new(false);
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
    assert!(state.issue_round_permit(41).is_none());
    state.record_local_published_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
    assert!(state.issue_round_permit(0).is_none());
    let permit = state.issue_round_permit(41).unwrap();
    assert_eq!(permit.negotiated(), NegotiatedTraversal::V3);
    assert_eq!(permit.commit(42, || 1), None);
    assert_eq!(permit.commit(41, || 2), Some(2));
    state.revoke_active_round(RoundRevokeReason::NetworkChange);
    assert_eq!(permit.commit(41, || 3), None);
    let next = state.issue_round_permit(43).unwrap();
    next.revoke();
    assert_eq!(next.commit(43, || 4), None);
}

/// 撤销只能发生在提交之前或之后，不能穿过正在提交的写端或媒体路由。
#[test]
fn round_revocation_cannot_interleave_with_commit() {
    use std::{sync::mpsc, thread, time::Duration};

    let state = NegotiatedTraversalState::new(false);
    state.record_local_published_features(FEAT_OOB_P2P_UPGRADE);
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE);
    let permit = state.issue_round_permit(51).unwrap();
    let committer = permit.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let (finish_tx, finish_rx) = mpsc::channel();
    let commit = thread::spawn(move || {
        committer.commit(51, || {
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            7
        })
    });
    started_rx.recv().unwrap();
    let revoker = permit.clone();
    let (revoked_tx, revoked_rx) = mpsc::channel();
    let revoke = thread::spawn(move || {
        revoker.revoke();
        revoked_tx.send(()).unwrap();
    });
    let revoked_early = revoked_rx.recv_timeout(Duration::from_millis(200)).is_ok();
    finish_tx.send(()).unwrap();
    assert_eq!(commit.join().unwrap(), Some(7));
    revoke.join().unwrap();
    assert!(!revoked_early);
    assert_eq!(permit.commit(51, || 8), None);
}

/// 重复或未预期的栅栏不能重置直连交付数，也不能清除尚未消费的重放前缀。
#[test]
fn duplicate_switch_preserves_delivery_and_replay_cursor() {
    let mut cursor = crate::control_ingress::Cursor::default();
    assert!(!cursor.accept_switch(61, 1));
    cursor.expect(Some(61));
    assert!(cursor.accept_switch(61, 1));
    assert_eq!(cursor.record_delivery(61), Some(1));
    assert!(!cursor.accept_switch(61, 2));
    assert_eq!(cursor.record_delivery(61), Some(2));
    cursor.resume(61, 0);
    cursor.expect(Some(62));
    assert!(!cursor.accept_switch(61, 1));
    assert!(!cursor.accept_switch(62, 2));
    assert!(cursor.skip_replayed());
    assert!(cursor.skip_replayed());
    assert!(!cursor.skip_replayed());
    assert!(cursor.accept_switch(62, 2));
}

/// 协商出的确切版本决定入站 Offer 类型，不能由远端选择降级或升级协议。
#[test]
fn inbound_offer_must_match_the_bilateral_version() {
    use crate::p2p_upgrade_round::offer_matches;

    let v2 = P2pUpgradeMessage::TraversalV2Offer {
        session_nonce: 71,
        cert_sha256: [0; 32],
        profile: Default::default(),
        direct_candidates: Vec::new(),
    };
    let v3 = P2pUpgradeMessage::TraversalV3Offer {
        session_nonce: 71,
        cert_sha256: [0; 32],
        profile: Default::default(),
        resource_limit: nndesk_domain::TraversalResourceLimit::DESKTOP_DEFAULT,
        direct_candidates: Vec::new(),
    };
    assert!(offer_matches(NegotiatedTraversal::V2, &v2));
    assert!(offer_matches(NegotiatedTraversal::V3, &v3));
    assert!(!offer_matches(NegotiatedTraversal::V2, &v3));
    assert!(!offer_matches(NegotiatedTraversal::V3, &v2));
    assert!(!offer_matches(NegotiatedTraversal::Disabled, &v2));
}

/// 独立撤销也必须唤醒等待者，不能只依赖后续策略快照变化。
#[tokio::test]
async fn local_round_revocation_wakes_waiter() {
    let state = NegotiatedTraversalState::new(false);
    state.record_local_published_features(FEAT_OOB_P2P_UPGRADE);
    state.record_remote_features(FEAT_OOB_P2P_UPGRADE);
    let permit = state.issue_round_permit(81).unwrap();
    let waiter = permit.clone();
    let task = tokio::spawn(async move { waiter.wait_revoked().await });
    permit.revoke();
    tokio::time::timeout(std::time::Duration::from_secs(1), task)
        .await
        .expect("独立撤销必须唤醒等待者")
        .unwrap();
}

/// 普通写入入口不能绕过轮次许可发送升级信令，清理帧不受该约束。
#[tokio::test]
async fn unpermitted_upgrade_signal_is_rejected_before_stream_wait() {
    let control = crate::control_plane::ControlPlane::pending();
    let message = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Ready { session_nonce: 1 });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        control.write_checked(&message, None, None, None),
    )
    .await
    .expect("许可校验必须发生在等待主流之前");
    assert!(matches!(
        result,
        Err(nndesk_application::AppError::Cancelled(_))
    ));
}

/// 重放占用主流锁时确认可合并，释放后仍能发送业务帧并交付最新累计确认。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receipt_contention_preserves_latest_and_business_writer() {
    use crate::{EndpointConfig, IrohTransportEndpoint};
    use nndesk_application::ports::transport::PeerTransport;
    use std::time::{Duration, Instant};

    let host = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let viewer = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let client = client.unwrap();
    let server = server.unwrap();
    let mut received = server.control.received_receipt.subscribe();
    let primary = client.control.send.lock().await;
    client.mux.writer.receipts.send_replace(Some((91, 1)));
    tokio::task::yield_now().await;
    client.mux.writer.receipts.send_replace(Some((91, 8)));
    let writer = client.mux.writer.clone();
    let business = tokio::spawn(async move {
        writer
            .write(ControlMessage::Ping {
                seq: 92,
                client_ts_us: 0,
            })
            .await
    });
    drop(primary);
    tokio::time::timeout(Duration::from_secs(2), received.changed())
        .await
        .expect("累计确认未送达")
        .unwrap();
    assert_eq!(*received.borrow_and_update(), Some((91, 8)));
    business.await.unwrap().unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), server.recv_control())
            .await
            .unwrap()
            .unwrap(),
        Some(ControlMessage::Ping { seq: 92, .. })
    ));
    assert!(!client.mux.writer.is_primary_poisoned());
    let deadline = Instant::now() + Duration::from_secs(2);
    client.close("done", deadline).await.unwrap();
    server.close("done", deadline).await.unwrap();
}

/// 主流写入遇到真实连接终止时，污染状态必须触发会话关闭而非只结束确认协程。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_primary_failure_shuts_down_session() {
    use crate::{EndpointConfig, IrohTransportEndpoint};
    use nndesk_application::ports::transport::PeerTransport;
    use std::time::{Duration, Instant};

    let host = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let viewer = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let client = client.unwrap();
    let server = server.unwrap();
    server.connection().close(0u32.into(), b"test failure");
    tokio::time::timeout(Duration::from_secs(2), client.connection().closed())
        .await
        .expect("对端连接未关闭");
    let message = ControlMessage::Ping {
        seq: 94,
        client_ts_us: 0,
    };
    assert!(client.send_control(&message).await.is_err());
    assert!(client.mux.writer.is_primary_poisoned());
    tokio::time::timeout(Duration::from_secs(2), client.shutdown.cancelled())
        .await
        .expect("主流终止后会话未关闭");
    assert!(!client.try_enqueue_control(message));
    let deadline = Instant::now() + Duration::from_secs(2);
    let _ = client.close("done", deadline).await;
    let _ = server.close("done", deadline).await;
}

/// 污染信号必须同时阻止队列、升级预留和多路复用入口继续接受工作。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn poisoned_primary_stops_writer_upgrade_and_multiplexer() {
    use crate::{EndpointConfig, IrohTransportEndpoint};
    use nndesk_application::ports::transport::PeerTransport;
    use std::time::{Duration, Instant};

    let mut config = EndpointConfig::loopback();
    config.oob_timing.exercise_loopback_relay = true;
    config.oob_timing.initial_delay = Duration::from_secs(60);
    let host = IrohTransportEndpoint::bind(config.clone()).await.unwrap();
    let viewer = IrohTransportEndpoint::bind(config).await.unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let client = client.unwrap();
    let server = server.unwrap();
    let caps = ControlMessage::PeerCapabilitiesExt {
        feature_bits: FEAT_OOB_P2P_UPGRADE,
        hw_encode: false,
        capture_backend: String::new(),
    };
    client.send_control(&caps).await.unwrap();
    client.configure_p2p_upgrade(FEAT_OOB_P2P_UPGRADE);
    assert_ne!(
        client.p2p_upgrade_phase(),
        nndesk_domain::P2pUpgradePhase::Unavailable
    );
    client.handle_p2p_upgrade_signal(P2pUpgradeMessage::TraversalV3Offer {
        session_nonce: 93,
        cert_sha256: [0; 32],
        profile: Default::default(),
        resource_limit: nndesk_domain::TraversalResourceLimit::DESKTOP_DEFAULT,
        direct_candidates: Vec::new(),
    });
    let rejected = client.last_p2p_v3_telemetry().unwrap();
    assert_eq!(
        (
            rejected.session_nonce,
            rejected.protocol_version,
            rejected.outcome
        ),
        (93, "v3", "rejected")
    );
    client
        .mux
        .writer
        .primary_poisoned
        .store(true, std::sync::atomic::Ordering::Release);
    let ping = ControlMessage::Ping {
        seq: 9,
        client_ts_us: 0,
    };
    assert!(!client.mux.writer.enqueue(ping.clone()));
    assert!(!client.try_enqueue_control(ping.clone()));
    assert!(client.send_control(&ping).await.is_err());
    assert!(!client.trigger_p2p_upgrade());
    assert_eq!(
        client.p2p_upgrade_phase(),
        nndesk_domain::P2pUpgradePhase::Unavailable
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    client.close("done", deadline).await.unwrap();
    server.close("done", deadline).await.unwrap();
}
