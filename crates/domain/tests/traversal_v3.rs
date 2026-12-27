//! NAT Traversal V3 领域模型、多出口 EIM 语义、档位预算与四消息对称收敛测试。
//!
//! @author kongweiguang

use std::net::Ipv4Addr;

use nndesk_domain::{
    DEFAULT_NOMINATION_GRACE_MS, EgressBehavior, EgressNatProfile, FilteringBehavior,
    MAX_V3_EGRESS_PROFILES, MAX_V3_PPS, MAX_V3_SOCKETS, MappingBehavior, NatProfileV3,
    PARITY_EVEN_BIT, PARITY_ODD_BIT, PlanV3Input, PortAllocationV3, PunchRole, Reachability,
    TraversalResourceLimit, TraversalStrategy, TraversalV3AbortReason, derive_effective_plan_v3,
    plan_traversal_v3, tier_budget_v3,
};

/// 构造单个公网 IPv4 出口档案。
fn egress(
    ip: Ipv4Addr,
    mapping: MappingBehavior,
    allocation: PortAllocationV3,
    port: u16,
) -> EgressNatProfile {
    EgressNatProfile {
        public_ip: ip,
        mapping,
        allocation,
        latest_port: port,
        sample_count: 4,
        confidence: 90,
    }
}

/// 构造单出口全局 EIM 档案。
fn global_eim(ip: Ipv4Addr, generation: u64) -> NatProfileV3 {
    NatProfileV3 {
        generation,
        global_mapping: MappingBehavior::EndpointIndependent,
        filtering: FilteringBehavior::AddressPortDependent,
        egress_behavior: EgressBehavior::SingleObserved,
        preferred_egress: Some(0),
        egresses: vec![egress(
            ip,
            MappingBehavior::EndpointIndependent,
            PortAllocationV3::Preserved,
            40000,
        )],
        ipv4_udp: Reachability::Confirmed,
        ipv6_udp: Reachability::Unavailable,
        confidence: 90,
    }
}

/// 构造单出口随机对称档案。
fn random_symmetric(ip: Ipv4Addr, generation: u64) -> NatProfileV3 {
    NatProfileV3 {
        generation,
        global_mapping: MappingBehavior::AddressPortDependent,
        filtering: FilteringBehavior::AddressPortDependent,
        egress_behavior: EgressBehavior::SingleObserved,
        preferred_egress: Some(0),
        egresses: vec![egress(
            ip,
            MappingBehavior::AddressPortDependent,
            PortAllocationV3::Randomized,
            51000,
        )],
        ipv4_udp: Reachability::Confirmed,
        ipv6_udp: Reachability::Unavailable,
        confidence: 85,
    }
}

/// 验证 V3 判别值严格对齐设计文档第 2.3 节。
#[test]
fn enum_discriminants_match_frozen_spec() {
    assert_eq!(EgressBehavior::Unknown as u8, 0);
    assert_eq!(EgressBehavior::SingleObserved as u8, 1);
    assert_eq!(EgressBehavior::MultipleObserved as u8, 2);
    assert_eq!(EgressBehavior::DestinationDependent as u8, 3);
    assert_eq!(EgressBehavior::TimeVarying as u8, 4);

    assert_eq!(Reachability::Unknown as u8, 0);
    assert_eq!(Reachability::Confirmed as u8, 1);
    assert_eq!(Reachability::Unavailable as u8, 2);
}

/// 验证多出口冲突、DestinationDependent 与 TimeVarying 均不得误判为全局 EIM。
#[test]
fn global_eim_rejects_local_consensus_or_contradictions() {
    let eim = global_eim(Ipv4Addr::new(61, 183, 115, 202), 1);
    assert!(eim.is_global_eim());

    // 空出口列表禁止声称全局 EIM
    let mut empty = eim.clone();
    empty.egresses.clear();
    empty.preferred_egress = None;
    assert!(!empty.is_global_eim());

    // 多出口不同 IP 即使单个出口为 EIM 也不能声称全局 EIM
    let mut multi = eim.clone();
    multi.egresses.push(egress(
        Ipv4Addr::new(209, 95, 133, 75),
        MappingBehavior::EndpointIndependent,
        PortAllocationV3::Preserved,
        40001,
    ));
    assert!(!multi.is_global_eim());

    // DestinationDependent 与 TimeVarying 均拒绝全局 EIM 且拒绝局部步长预测
    for behavior in [
        EgressBehavior::DestinationDependent,
        EgressBehavior::TimeVarying,
    ] {
        let mut p = global_eim(Ipv4Addr::new(111, 48, 134, 218), 2);
        p.egress_behavior = behavior;
        p.egresses[0].allocation = PortAllocationV3::SequentialWindow {
            min_step: 2,
            max_step: 15,
            median_step: 6,
            parity_mask: PARITY_EVEN_BIT | PARITY_ODD_BIT,
            sample_count: 6,
            confidence: 80,
        };
        assert!(!p.is_global_eim());
        assert!(p.is_difficult());
        assert!(!p.has_predictable_allocation());
    }
}

/// 验证 Tier 0 / 1 / 2+ 冻结预算与桌面/移动资源上限裁剪。
#[test]
fn tier_budgets_and_resource_clamping() {
    let t0 = tier_budget_v3(0);
    assert_eq!(
        (
            t0.difficult_sockets,
            t0.stable_guesses,
            t0.max_pps,
            t0.probe_duration_ms
        ),
        (64, 320, 140, 4_200)
    );
    let t1 = tier_budget_v3(1);
    assert_eq!(
        (
            t1.difficult_sockets,
            t1.stable_guesses,
            t1.max_pps,
            t1.probe_duration_ms
        ),
        (128, 512, 200, 4_800)
    );
    let t2 = tier_budget_v3(2);
    let t9 = tier_budget_v3(9);
    assert_eq!(t2, t9);
    assert_eq!(
        (
            t2.difficult_sockets,
            t2.stable_guesses,
            t2.max_pps,
            t2.probe_duration_ms
        ),
        (160, 640, 240, 5_500)
    );

    let init = global_eim(Ipv4Addr::new(61, 183, 115, 202), 10);
    let resp = random_symmetric(Ipv4Addr::new(43, 227, 137, 125), 20);

    // 桌面 ↔ 桌面 Tier 2 跑满 160/640/240/5500
    let desktop_plan = plan_traversal_v3(PlanV3Input {
        initiator: &init,
        responder: &resp,
        initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        responder_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        attempt_tier: 2,
    });
    assert_eq!(desktop_plan.strategy, TraversalStrategy::AsymmetricBirthday);
    assert_eq!(desktop_plan.initiator_role, PunchRole::Stable);
    assert_eq!(desktop_plan.responder_role, PunchRole::Difficult);
    assert_eq!(desktop_plan.initiator_reserved_sockets, 1);
    assert_eq!(desktop_plan.requested_responder_sockets, MAX_V3_SOCKETS);
    assert_eq!(desktop_plan.stable_guess_count, 640);
    assert_eq!(desktop_plan.max_packets_per_sec, MAX_V3_PPS);
    assert_eq!(desktop_plan.probe_duration_ms, 5_500);
    assert_eq!(
        desktop_plan.nomination_grace_ms,
        DEFAULT_NOMINATION_GRACE_MS
    );
    assert_eq!(desktop_plan.initiator_profile_gen, 10);
    assert_eq!(desktop_plan.responder_profile_gen, 20);
    desktop_plan.validate().unwrap();

    // 桌面 ↔ 移动 Tier 2 被应答方移动端资源上限裁剪至 64 sockets / 120 pps
    let mobile_plan = plan_traversal_v3(PlanV3Input {
        initiator: &init,
        responder: &resp,
        initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        responder_limit: TraversalResourceLimit::MOBILE_DEFAULT,
        attempt_tier: 2,
    });
    assert_eq!(mobile_plan.strategy, TraversalStrategy::AsymmetricBirthday);
    assert_eq!(mobile_plan.requested_responder_sockets, 64);
    assert_eq!(mobile_plan.max_packets_per_sec, 120);
    mobile_plan.validate().unwrap();

    // 困难端资源低于 16 sockets 时直接降级为 RelayMaintenance
    let tiny_plan = plan_traversal_v3(PlanV3Input {
        initiator: &init,
        responder: &resp,
        initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        responder_limit: TraversalResourceLimit {
            max_sockets: 8,
            max_pps: 60,
        },
        attempt_tier: 0,
    });
    assert_eq!(tiny_plan.strategy, TraversalStrategy::RelayMaintenance);
    assert_eq!(tiny_plan.stable_guess_count, 0);
    tiny_plan.validate().unwrap();
}

/// 验证部分分配下发起方与应答方调用 `derive_effective_plan_v3` 得到完全对称结果。
#[test]
fn effective_plan_partial_allocation_and_downgrade_symmetry() {
    let init = global_eim(Ipv4Addr::new(61, 183, 115, 202), 1);
    let resp = random_symmetric(Ipv4Addr::new(111, 48, 134, 218), 2);
    let plan = plan_traversal_v3(PlanV3Input {
        initiator: &init,
        responder: &resp,
        initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        responder_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        attempt_tier: 1,
    });
    assert_eq!(plan.requested_responder_sockets, 128);

    // 部分分配 40 sockets（仍 >= 16），双方同时接受缩水后的池大小
    let eff = derive_effective_plan_v3(&plan, 40).unwrap();
    assert_eq!(eff.strategy, TraversalStrategy::AsymmetricBirthday);
    assert_eq!(eff.initiator_sockets, 1);
    assert_eq!(eff.responder_sockets, 40);
    assert!(!eff.downgraded);

    // 应答方上报超出请求值必须拒绝，不能静默修正非法 Ready。
    assert!(matches!(
        derive_effective_plan_v3(&plan, 160),
        Err(TraversalV3AbortReason::InvalidPlan(_))
    ));

    // 应答方仅分配 12 sockets（< 16），双方同时确定性降级为 RelayMaintenance
    let eff_down = derive_effective_plan_v3(&plan, 12).unwrap();
    assert_eq!(eff_down.strategy, TraversalStrategy::RelayMaintenance);
    assert_eq!(eff_down.initiator_role, PunchRole::Stable);
    assert_eq!(eff_down.responder_role, PunchRole::Stable);
    assert_eq!(eff_down.initiator_sockets, 1);
    assert_eq!(eff_down.responder_sockets, 1);
    assert_eq!(eff_down.stable_guess_count, 0);
    assert!(eff_down.downgraded);

    // 应答方报告 0 sockets 时明确中止
    assert_eq!(
        derive_effective_plan_v3(&plan, 0),
        Err(TraversalV3AbortReason::InsufficientSockets)
    );
}

/// 零上限应在公开校验时拒绝，内部归一化仍可安全构造预算。
#[test]
fn zero_limits_are_rejected_and_internal_clamping_is_nonzero() {
    for limit in [
        TraversalResourceLimit {
            max_sockets: 0,
            max_pps: 120,
        },
        TraversalResourceLimit {
            max_sockets: 64,
            max_pps: 0,
        },
        TraversalResourceLimit {
            max_sockets: 0,
            max_pps: 0,
        },
    ] {
        assert!(limit.validate().is_err());
        limit.clamped_to_protocol_max().validate().unwrap();
    }
}

/// 发起方缩容和每个确定性字段均由同一个规划器复核。
#[test]
fn responder_checks_every_plan_field_and_initiator_downgrade() {
    let initiator = random_symmetric(Ipv4Addr::new(111, 48, 134, 218), 10);
    let responder = global_eim(Ipv4Addr::new(61, 183, 115, 202), 20);
    let input = || PlanV3Input {
        initiator: &initiator,
        responder: &responder,
        initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        responder_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        attempt_tier: 1,
    };
    let original = plan_traversal_v3(input());
    let partial = original.clone().with_initiator_allocation(32).unwrap();
    partial.validate_against(input()).unwrap();
    let downgraded = original.clone().with_initiator_allocation(8).unwrap();
    assert_eq!(downgraded.strategy, TraversalStrategy::RelayMaintenance);
    downgraded.validate_against(input()).unwrap();
    assert_eq!(
        derive_effective_plan_v3(&downgraded, 1).unwrap().strategy,
        TraversalStrategy::RelayMaintenance
    );
    assert!(original.clone().with_initiator_allocation(0).is_err());
    assert!(
        original
            .clone()
            .with_initiator_allocation(original.initiator_reserved_sockets + 1)
            .is_err()
    );

    let mut variants = Vec::new();
    let mut bad = partial.clone();
    bad.initiator_profile_gen += 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.responder_profile_gen += 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.max_packets_per_sec -= 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.probe_duration_ms -= 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.nomination_grace_ms -= 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.stable_guess_count -= 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.max_predicted_targets += 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.requested_responder_sockets += 1;
    variants.push(bad);
    let mut bad = partial.clone();
    bad.attempt_tier = 0;
    variants.push(bad);
    for bad in variants {
        assert!(bad.validate_against(input()).is_err(), "accepted {bad:?}");
    }
}

/// 同为奇数的端口以偶数步长递增时，预测结果仍应保留奇数端口。
#[test]
fn odd_ports_with_even_stride_remain_predictable() {
    let allocation = PortAllocationV3::SequentialWindow {
        min_step: 2,
        max_step: 2,
        median_step: 2,
        parity_mask: PARITY_ODD_BIT,
        sample_count: 3,
        confidence: 72,
    };
    assert!(allocation.predicted_ports(40_005, 1, 8).contains(&40_007));
}

/// 校验窗口边界，并确认既有偶数端口过滤契约。
#[test]
fn validation_and_jittered_sequential_prediction() {
    let mut profile = NatProfileV3 {
        egresses: (0..=MAX_V3_EGRESS_PROFILES)
            .map(|i| {
                egress(
                    Ipv4Addr::new(203, 0, 113, (i + 1) as u8),
                    MappingBehavior::AddressPortDependent,
                    PortAllocationV3::Randomized,
                    40000,
                )
            })
            .collect(),
        ..Default::default()
    };
    assert!(profile.validate().is_err());
    profile.egresses.truncate(MAX_V3_EGRESS_PROFILES);
    profile.preferred_egress = Some(MAX_V3_EGRESS_PROFILES as u8);
    assert!(profile.validate().is_err());
    profile.preferred_egress = Some(0);
    profile.validate().unwrap();

    let alloc = PortAllocationV3::SequentialWindow {
        min_step: 2,
        max_step: 10,
        median_step: 6,
        parity_mask: PARITY_EVEN_BIT,
        sample_count: 5,
        confidence: 80,
    };
    alloc.validate().unwrap();
    let predicted = alloc.predicted_ports(59390, 2, 10);
    assert!(!predicted.is_empty());
    assert!(predicted.len() <= 10);
    assert!(predicted.contains(&59396));
    assert!(predicted.iter().all(|port| port % 2 == 0));

    let bad_alloc = PortAllocationV3::SequentialWindow {
        min_step: 10,
        max_step: 2,
        median_step: 6,
        parity_mask: PARITY_EVEN_BIT | PARITY_ODD_BIT,
        sample_count: 3,
        confidence: 70,
    };
    assert!(bad_alloc.validate().is_err());
}
