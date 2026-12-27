//! NAT Traversal V3 综合回归：
//! - Layer A：1,000-seed 确定性虚拟时间矩阵（EIM↔APDF、Sequential、+2..+15 抖动递增、单 IP 随机对称、多 IP CGNAT 诚实失败）
//! - Layer B：真实 UDP/QUIC 回归（4 消息部分分配对称性、降级一致、DualPredictable IPv6 路由隔离、
//!   nomination grace 不受 just_replied 与外层超时吞噬、V3↔V2 降级与 Abort 立即唤醒）。
//!
//! @author kongweiguang

#[path = "support/nat_sim.rs"]
mod nat_sim;
#[path = "support/nat_sim_v3.rs"]
mod nat_sim_v3;

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use nat_sim::{Gateway, NatKind};
use nat_sim_v3::{VirtualScenario, run_virtual_matrix};
use nndesk_domain::{
    EffectiveTraversalPlanV3, EgressBehavior, EgressNatProfile, FilteringBehavior, MappingBehavior,
    NatProfileV3, PlanV3Input, PortAllocationV3, PunchRole, Reachability, TraversalPlanV3,
    TraversalResourceLimit, TraversalStrategy, derive_effective_plan_v3, plan_traversal_v3,
};
use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, FEAT_TRAVERSAL_V2, FEAT_TRAVERSAL_V3, P2pUpgradeMessage,
    PunchMode, decode_control_frame, encode_control_frame,
};
use nndesk_transport::{
    bind_resilient_udp_socket,
    oob_punch_engine::{OobPunchConfig, PunchSchedule, execute_oob_punch_with_sender},
    oob_punch_wire::{PunchKind, decode_punch_packet, derive_punch_key, encode_punch_packet},
    oob_quic_sidecar::generate_ephemeral_sidecar_identity,
};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

/// 绑定本地环回客户端 UDP 套接字。
async fn client_socket() -> UdpSocket {
    bind_resilient_udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap()
}

/// 生成双方临时证书指纹。
fn identities() -> (
    nndesk_transport::oob_quic_sidecar::EphemeralSidecarIdentity,
    nndesk_transport::oob_quic_sidecar::EphemeralSidecarIdentity,
) {
    (
        generate_ephemeral_sidecar_identity().unwrap(),
        generate_ephemeral_sidecar_identity().unwrap(),
    )
}

/// Layer A：1,000-seed 确定性虚拟时间 NAT 矩阵验证。
#[test]
fn layer_a_1000_seed_virtual_nat_matrix() {
    let apdf = run_virtual_matrix(VirtualScenario::EimVsApdf, 1_000, 1);
    assert_eq!(apdf.successes, 1_000, "EIM↔APDF 必须 100% 收敛");
    assert_eq!(apdf.false_positives, 0);

    let seq = run_virtual_matrix(VirtualScenario::EimVsSequential, 1_000, 1);
    assert_eq!(seq.successes, 1_000, "EIM↔Sequential 必须 100% 收敛");
    assert_eq!(seq.false_positives, 0);

    let jittered = run_virtual_matrix(VirtualScenario::EimVsApdmJittered, 1_000, 1);
    assert!(
        jittered.success_rate() >= 0.90,
        "EIM↔ApdmJittered (+2..+15) 命中率应 ≥ 90%，实际={:.3}",
        jittered.success_rate()
    );
    assert_eq!(jittered.false_positives, 0);

    let sym3 = run_virtual_matrix(VirtualScenario::EimVsSingleIpRandomSymmetric, 1_000, 3);
    // 理论三轮独立条件碰撞概率为 94.695%；1,000 样本允许合理采样波动 [0.90, 0.99]。
    assert!(
        (0.90..=0.99).contains(&sym3.success_rate()),
        "EIM↔SingleIpRandomSymmetric 三轮命中率应接近 94.7%，实际={:.3}",
        sym3.success_rate()
    );
    assert_eq!(sym3.false_positives, 0);

    let unobserved = run_virtual_matrix(VirtualScenario::EimVsMultiIpPoolUnobserved, 1_000, 1);
    assert_eq!(
        unobserved.successes, 0,
        "未观测出口 IP 时物理命中率严格为 0"
    );
    assert_eq!(unobserved.false_positives, 0);

    let cgnat = run_virtual_matrix(VirtualScenario::ApdfVsMultiIpPoolCgnat, 1_000, 1);
    assert_eq!(cgnat.successes, 0, "APDF↔多 IP CGNAT 必须诚实失败");
    assert_eq!(
        cgnat.false_positives, 0,
        "不得对多 IP CGNAT 误判直连或狂喷猜测"
    );
    assert!(
        cgnat.max_duration_ms <= 1_500,
        "不可解拓扑必须快速有界退避，实际={}ms",
        cgnat.max_duration_ms
    );
    eprintln!(
        "Layer A 1000-seed matrix: EIM<->APDF={}/1000, EIM<->Seq={}/1000, EIM<->Jittered={}/1000, EIM<->RandomSym3={}/1000, EIM<->MultiIpUnobs={}/1000 (fp={}), APDF<->MultiIpCgnat={}/1000 (fp={}, max_ms={})",
        apdf.successes,
        seq.successes,
        jittered.successes,
        sym3.successes,
        unobserved.successes,
        unobserved.false_positives,
        cgnat.successes,
        cgnat.false_positives,
        cgnat.max_duration_ms
    );
}

/// 模拟器各类映射都能生成有效的预留观测，V3 与 V2 共用同一 NAT 实现。
#[tokio::test]
async fn shared_nat_variants_produce_bounded_observation_ports() {
    let kinds = [
        NatKind::Full,
        NatKind::AddressRestricted,
        NatKind::PortRestricted,
        NatKind::Adm,
        NatKind::ApdmRandom,
        NatKind::ApdmStride {
            base: 30_000,
            stride: 2,
            jitter: 0,
        },
        NatKind::Alias,
    ];
    for (i, kind) in kinds.into_iter().enumerate() {
        let gateway = Gateway::new(kind, 9000 + i as u64).await;
        gateway.reserve_observations(2);
        assert_ne!(gateway.planned_port(0), 0);
        assert_ne!(gateway.planned_port(1), 0);
    }
}

/// 实际 STUN 样本、分类器与领域预测必须对映射端口使用同一奇偶语义。
#[test]
fn odd_mapped_ports_with_even_stride_survive_classification_and_prediction() {
    let samples = [40_001, 40_003, 40_005]
        .map(|port| SocketAddr::from((Ipv4Addr::new(111, 48, 134, 218), port)));
    let profile = nat_sim_v3::classify(&samples, 9);
    let PortAllocationV3::SequentialWindow { parity_mask, .. } = profile.egresses[0].allocation
    else {
        panic!("STUN 样本应识别为顺序分配");
    };
    assert_eq!(parity_mask, nndesk_domain::PARITY_ODD_BIT);
    assert!(profile.predicted_ports(1, 8).contains(&40_007));
}

/// 通过真实发送钩子测量持续吞吐，验证小数信用不会被总节拍取整损失。
#[tokio::test]
async fn actual_sender_reaches_planned_data_rate_under_total_cap() {
    let timestamps = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&timestamps);
    let effective = EffectiveTraversalPlanV3 {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier: 0,
        initiator_sockets: 1,
        responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 200,
        probe_duration_ms: 2_000,
        nomination_grace_ms: 30,
        max_predicted_targets: 0,
        downgraded: false,
    };
    let config = OobPunchConfig {
        session_nonce: 42,
        local_id: "peer-a".into(),
        remote_id: "peer-b".into(),
        local_cert_sha256: [1; 32],
        remote_cert_sha256: [2; 32],
        remote_candidates: vec!["127.0.0.2:40000".parse().unwrap()],
        allow_loopback: true,
        max_packets_per_sec: 140,
        effective_plan_v3: Some(effective),
        ..Default::default()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        execute_oob_punch_with_sender(
            vec![client_socket().await],
            config,
            CancellationToken::new(),
            move |_index, _source, packet, _destination| {
                captured.lock().unwrap().push(std::time::Instant::now());
                Ok(packet.len())
            },
        ),
    )
    .await
    .expect("打洞必须在总期限内结束");
    assert!(result.is_err(), "无对端响应时必须超时");
    let times = timestamps.lock().unwrap();
    eprintln!("实际发送 {} 个数据包（2 秒，140 PPS 总上限）", times.len());
    assert!(
        (210..=241).contains(&times.len()),
        "140 PPS 总额下两秒应接近 238 个数据包，实际 {}",
        times.len()
    );
    for (i, start) in times.iter().enumerate() {
        let in_window = times[i..]
            .iter()
            .take_while(|t| t.duration_since(*start) < Duration::from_secs(1))
            .count();
        assert!(in_window <= 140, "一秒内发送 {in_window} 包，超过总 PPS");
    }
}

/// 控制回复和主动探测共享同一滑动窗口，入站压力不能放大发送上限。
#[tokio::test]
async fn control_and_probe_sends_share_the_total_rate_cap() {
    let local = client_socket().await;
    let local_addr = local.local_addr().unwrap();
    let peer = client_socket().await;
    let peer_addr = peer.local_addr().unwrap();
    let nonce = 93;
    let key = derive_punch_key(nonce, "peer-a", "peer-b", &[1; 32], &[2; 32]);
    let peer_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(3));
        for sequence in 0..500u16 {
            ticker.tick().await;
            let packet = encode_punch_packet(PunchKind::Ping, sequence | 0x4000, nonce, &key);
            peer.send_to(&packet, local_addr).await.unwrap();
        }
    });
    let captures = Arc::new(std::sync::Mutex::new(Vec::new()));
    let output = Arc::clone(&captures);
    let config = OobPunchConfig {
        session_nonce: nonce,
        local_id: "peer-a".into(),
        remote_id: "peer-b".into(),
        local_cert_sha256: [1; 32],
        remote_cert_sha256: [2; 32],
        remote_candidates: vec![peer_addr],
        allow_loopback: true,
        max_packets_per_sec: 40,
        probe_duration: Some(Duration::from_millis(1_500)),
        nomination_grace: Some(Duration::from_millis(20)),
        ..Default::default()
    };
    let result = execute_oob_punch_with_sender(
        vec![local],
        config,
        CancellationToken::new(),
        move |_index, _source, packet, _destination| {
            let kind = decode_punch_packet(packet, nonce, &key).unwrap().kind;
            output
                .lock()
                .unwrap()
                .push((std::time::Instant::now(), kind));
            Ok(packet.len())
        },
    )
    .await;
    peer_task.abort();
    assert!(result.is_err());
    let sends = captures.lock().unwrap();
    assert!(sends.iter().any(|(_, kind)| *kind == PunchKind::Ping));
    assert!(sends.iter().any(|(_, kind)| *kind == PunchKind::Pong));
    for (i, (start, _)) in sends.iter().enumerate() {
        let count = sends[i..]
            .iter()
            .take_while(|(time, _)| time.duration_since(*start) < Duration::from_secs(1))
            .count();
        assert!(count <= 40, "控制和数据在一秒内共发送 {count} 包");
    }
}

/// 总截止时间独立于低速发送节拍，不能被一秒的节拍间隔推迟。
#[tokio::test]
async fn overall_deadline_is_independent_of_slow_send_interval() {
    let config = OobPunchConfig {
        session_nonce: 94,
        local_id: "peer-a".into(),
        remote_id: "peer-b".into(),
        local_cert_sha256: [1; 32],
        remote_cert_sha256: [2; 32],
        remote_candidates: vec!["127.0.0.2:40000".parse().unwrap()],
        allow_loopback: true,
        max_packets_per_sec: 1,
        probe_duration: Some(Duration::from_millis(100)),
        nomination_grace: Some(Duration::from_millis(20)),
        ..Default::default()
    };
    let start = std::time::Instant::now();
    let result = execute_oob_punch_with_sender(
        vec![client_socket().await],
        config,
        CancellationToken::new(),
        |_index, _source, packet, _destination| Ok(packet.len()),
    )
    .await;
    assert!(result.is_err());
    assert!(start.elapsed() < Duration::from_millis(500));
}

/// 4 消息 V3 部分分配对称性：发起方预留 87、应答方实际 1 时，双方必须推导出完全一致的有效计划。
#[test]
fn v3_partial_allocation_symmetry_and_downgrade_parity() {
    let eim = NatProfileV3 {
        generation: 10,
        global_mapping: MappingBehavior::EndpointIndependent,
        filtering: FilteringBehavior::AddressPortDependent,
        egress_behavior: EgressBehavior::SingleObserved,
        preferred_egress: Some(0),
        egresses: vec![EgressNatProfile {
            public_ip: Ipv4Addr::new(61, 183, 115, 202),
            mapping: MappingBehavior::EndpointIndependent,
            allocation: PortAllocationV3::Preserved,
            latest_port: 41_000,
            sample_count: 3,
            confidence: 95,
        }],
        ipv4_udp: Reachability::Confirmed,
        ipv6_udp: Reachability::Unavailable,
        confidence: 95,
    };
    let sym = NatProfileV3 {
        generation: 20,
        global_mapping: MappingBehavior::AddressPortDependent,
        filtering: FilteringBehavior::AddressPortDependent,
        egress_behavior: EgressBehavior::SingleObserved,
        preferred_egress: Some(0),
        egresses: vec![EgressNatProfile {
            public_ip: Ipv4Addr::new(111, 48, 134, 218),
            mapping: MappingBehavior::AddressPortDependent,
            allocation: PortAllocationV3::Randomized,
            latest_port: 59_358,
            sample_count: 3,
            confidence: 80,
        }],
        ipv4_udp: Reachability::Confirmed,
        ipv6_udp: Reachability::Unavailable,
        confidence: 80,
    };

    // 场景 1：initiator=87 (difficult), responder=1 -> 双方完全一致。
    let mut plan = plan_traversal_v3(PlanV3Input {
        initiator: &sym,
        responder: &eim,
        initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        responder_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        attempt_tier: 2,
    });
    assert_eq!(plan.strategy, TraversalStrategy::AsymmetricBirthday);
    plan.initiator_reserved_sockets = 87;
    assert!(derive_effective_plan_v3(&plan, 120).is_err());
    let init_eff = derive_effective_plan_v3(&plan, 1).unwrap();
    let resp_eff = derive_effective_plan_v3(&plan, 1).unwrap();
    assert_eq!(init_eff, resp_eff);
    assert_eq!(init_eff.initiator_sockets, 87);
    assert_eq!(init_eff.responder_sockets, 1);
    assert!(!init_eff.downgraded);

    // 场景 2：应答方作为困难端仅实际绑定 8 个 socket（低于最小下限 16）-> 双方同时降级为 RelayMaintenance。
    let plan_resp_diff = TraversalPlanV3 {
        strategy: TraversalStrategy::AsymmetricBirthday,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Difficult,
        attempt_tier: 1,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 128,
        stable_guess_count: 512,
        max_packets_per_sec: 200,
        probe_duration_ms: 4_800,
        nomination_grace_ms: 400,
        max_predicted_targets: 0,
        initiator_profile_gen: 10,
        responder_profile_gen: 20,
    };
    let eff_a = derive_effective_plan_v3(&plan_resp_diff, 8).unwrap();
    let eff_b = derive_effective_plan_v3(&plan_resp_diff, 8).unwrap();
    assert_eq!(eff_a, eff_b);
    assert!(eff_a.downgraded);
    assert_eq!(eff_a.strategy, TraversalStrategy::RelayMaintenance);
    assert_eq!(eff_a.stable_guess_count, 0);
}

/// 回归 Bug #1：`DualPredictable` 绝不能把 IPv6 直连候选路由到 IPv4 辅助 socket。
#[test]
fn dual_predictable_never_routes_ipv6_to_ipv4_aux_socket() {
    let cfg = OobPunchConfig {
        session_nonce: 777,
        remote_candidates: vec![
            "198.51.100.2:4000".parse().unwrap(),
            "[2606:4700::1]:5000".parse().unwrap(),
        ],
        remote_public_ipv4: vec![Ipv4Addr::new(198, 51, 100, 2)],
        remote_predicted_ports: vec![4001, 4002, 4003],
        plan: Some(nndesk_domain::TraversalPlan {
            strategy: TraversalStrategy::DualPredictable,
            initiator_role: PunchRole::Stable,
            responder_role: PunchRole::Stable,
            stable_guess_count: 64,
            difficult_socket_count: 1,
            max_packets_per_sec: 60,
            duration_ms: 1_400,
            max_predicted_targets: 64,
        }),
        ..Default::default()
    };
    // sockets: 0 = v4 primary (prediction), 1 = v4 aux, 2 = v6
    let schedule = PunchSchedule::new(&cfg, &[false, false, true]);
    for &(sock_idx, target) in schedule.sequence() {
        if target.is_ipv6() {
            assert_eq!(
                sock_idx, 2,
                "IPv6 候选必须走 IPv6 socket，实际走了 {sock_idx}"
            );
        }
    }
    // 无 IPv6 socket 时，IPv6 候选必须被忽略，绝不能路由到 IPv4 aux (index 1)。
    let schedule_v4_only = PunchSchedule::new(&cfg, &[false, false]);
    assert!(
        schedule_v4_only
            .sequence()
            .iter()
            .all(|(_, addr)| addr.is_ipv4()),
        "无 IPv6 socket 时不得把 IPv6 目标排入 IPv4 序列"
    );
    // route_off_prediction 也必须尊重地址族隔离。
    let v6_target: SocketAddr = "[2606:4700::1]:5000".parse().unwrap();
    assert_eq!(
        schedule_v4_only.route_off_prediction(0, v6_target, false),
        Some(0),
        "IPv6 目标在无 IPv6 备用 socket 时绝不能被重定向到 IPv4 aux(1)"
    );
}

/// 回归 V3 线格式门控：4 种 V3 帧编解码闭环且必须同时满足 `FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3`。
#[test]
fn v3_wire_messages_roundtrip_and_require_all_feature_bits() {
    let profile = NatProfileV3 {
        generation: 1,
        global_mapping: MappingBehavior::EndpointIndependent,
        filtering: FilteringBehavior::AddressPortDependent,
        egress_behavior: EgressBehavior::SingleObserved,
        preferred_egress: Some(0),
        egresses: vec![EgressNatProfile {
            public_ip: Ipv4Addr::new(61, 183, 115, 202),
            mapping: MappingBehavior::EndpointIndependent,
            allocation: PortAllocationV3::Preserved,
            latest_port: 40_000,
            sample_count: 2,
            confidence: 90,
        }],
        ipv4_udp: Reachability::Confirmed,
        ipv6_udp: Reachability::Unknown,
        confidence: 90,
    };
    let plan = TraversalPlanV3 {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier: 0,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 80,
        probe_duration_ms: 1_200,
        nomination_grace_ms: 400,
        max_predicted_targets: 0,
        initiator_profile_gen: 1,
        responder_profile_gen: 1,
    };
    let msgs = [
        P2pUpgradeMessage::TraversalV3Offer {
            session_nonce: 11,
            cert_sha256: [1; 32],
            profile: profile.clone(),
            resource_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
            direct_candidates: vec!["61.183.115.202:40000".into()],
        },
        P2pUpgradeMessage::TraversalV3Answer {
            session_nonce: 11,
            cert_sha256: [2; 32],
            profile,
            resource_limit: TraversalResourceLimit::MOBILE_DEFAULT,
            direct_candidates: vec!["111.48.134.218:59358".into()],
        },
        P2pUpgradeMessage::TraversalV3Plan {
            session_nonce: 11,
            plan,
        },
        P2pUpgradeMessage::TraversalV3Ready {
            session_nonce: 11,
            actual_sockets: 87,
        },
    ];
    for msg in msgs {
        let cm = ControlMessage::P2pUpgradeSignal(msg);
        let required = cm.required_feature_bit();
        assert_eq!(required, FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
        assert_ne!(required & FEAT_TRAVERSAL_V2, FEAT_TRAVERSAL_V2);
        let encoded = encode_control_frame(&cm).unwrap();
        let decoded = decode_control_frame(&encoded).unwrap();
        assert_eq!(decoded, cm);
    }
}

/// Layer B：真实 UDP 场景下验证 V3 `EffectiveTraversalPlanV3` 统一截止时间、
/// 提名重传不被 `just_replied` 吞没，以及取消令牌立即终止探测。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layer_b_v3_effective_plan_and_cancel_during_probing() {
    let left = Arc::new(Gateway::new(NatKind::Full, 1200).await);
    let right = Arc::new(Gateway::new(NatKind::PortRestricted, 1201).await);
    let ids = identities();
    let nonce = 2026_1227_u64;

    let effective = EffectiveTraversalPlanV3 {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier: 0,
        initiator_sockets: 1,
        responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 120,
        probe_duration_ms: 1_500,
        nomination_grace_ms: 400,
        max_predicted_targets: 0,
        downgraded: false,
    };

    let left_cfg = OobPunchConfig {
        session_nonce: nonce,
        local_id: "peer-a".into(),
        remote_id: "peer-b".into(),
        local_cert_sha256: ids.0.cert_sha256,
        remote_cert_sha256: ids.1.cert_sha256,
        mode: PunchMode::ConeDirect,
        remote_candidates: vec![right.advertised()],
        allow_loopback: true,
        effective_plan_v3: Some(effective.clone()),
        role: Some(PunchRole::Stable),
        max_packets_per_sec: 120,
        ..Default::default()
    };
    let right_cfg = OobPunchConfig {
        session_nonce: nonce,
        local_id: "peer-b".into(),
        remote_id: "peer-a".into(),
        local_cert_sha256: ids.1.cert_sha256,
        remote_cert_sha256: ids.0.cert_sha256,
        mode: PunchMode::ConeDirect,
        remote_candidates: vec![left.advertised()],
        allow_loopback: true,
        effective_plan_v3: Some(effective),
        role: Some(PunchRole::Stable),
        max_packets_per_sec: 120,
        ..Default::default()
    };

    let key = derive_punch_key(
        nonce,
        "peer-a",
        "peer-b",
        &ids.0.cert_sha256,
        &ids.1.cert_sha256,
    );
    let dropped_cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dc_r = dropped_cnt.clone();
    let lg = left.clone();
    let rg = right.clone();
    let lg2 = left.clone();
    let rg2 = right.clone();

    let (l, r) = tokio::join!(
        execute_oob_punch_with_sender(
            vec![client_socket().await],
            left_cfg,
            CancellationToken::new(),
            move |_idx, src, bytes, dst| lg.send_sync(&rg, src, bytes, dst),
        ),
        execute_oob_punch_with_sender(
            vec![client_socket().await],
            right_cfg,
            CancellationToken::new(),
            move |_idx, src, bytes, dst| {
                // 连续丢弃前 2 个提名 Pong，验证 nomination grace 重传不被 just_replied 抑制。
                let is_nom_pong = decode_punch_packet(bytes, nonce, &key)
                    .is_some_and(|p| p.kind == PunchKind::Pong && p.seq & 0x8000 != 0);
                if is_nom_pong && dc_r.fetch_add(1, std::sync::atomic::Ordering::AcqRel) < 2 {
                    return Ok(bytes.len());
                }
                rg2.send_sync(&lg2, src, bytes, dst)
            },
        ),
    );
    let (l, r) = (l.unwrap(), r.unwrap());
    assert!(dropped_cnt.load(std::sync::atomic::Ordering::Acquire) >= 2);
    assert_eq!(l.remote_addr.ip(), IpAddr::V4(right.public_ip()));
    assert_eq!(r.remote_addr.ip(), IpAddr::V4(left.public_ip()));
    assert!(left.sent_count() > 0 && left.delivered_count() > 0);
    assert!(right.sent_count() > 0 && right.delivered_count() > 0);

    // 打洞完成后继续走模拟器转发，确认胜出的双向映射可承载后续数据。
    let left_socket = UdpSocket::from_std(l.socket).unwrap();
    let right_socket = UdpSocket::from_std(r.socket).unwrap();
    let mut data = [0u8; 8];
    tokio::select! {
        result = left.forward_loop(&right, l.local_addr, l.remote_addr) => panic!("左侧转发提前结束: {result:?}"),
        result = right.forward_loop(&left, r.local_addr, r.remote_addr) => panic!("右侧转发提前结束: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(2), async {
            left_socket.send_to(b"v3-data", l.remote_addr).await.unwrap();
            right_socket.recv_from(&mut data).await.unwrap().0
        }) => assert_eq!(&data[..result.expect("转发超时")], b"v3-data"),
    }

    // 验证取消令牌在探测/宽限期内立即终止。
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let sink = client_socket().await;
    let cfg = OobPunchConfig {
        session_nonce: nonce + 1,
        local_id: "peer-a".into(),
        remote_id: "peer-b".into(),
        local_cert_sha256: ids.0.cert_sha256,
        remote_cert_sha256: ids.1.cert_sha256,
        mode: PunchMode::ConeDirect,
        remote_candidates: vec![sink.local_addr().unwrap()],
        allow_loopback: true,
        timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let start = tokio::time::Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });
    let res = execute_oob_punch_with_sender(
        vec![client_socket().await],
        cfg,
        cancel,
        |_idx, _src, bytes, _dst| Ok(bytes.len()),
    )
    .await;
    assert!(res.is_err());
    assert!(
        start.elapsed() < Duration::from_millis(600),
        "取消必须立即终止探测"
    );
}
