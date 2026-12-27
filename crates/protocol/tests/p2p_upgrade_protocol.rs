//! 冻结带外升级控制帧的标签、协商能力位与双向字节数约束。
//!
//! @author kongweiguang

use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, KNOWN_FEATURE_BITS, MAX_CONTROL_MESSAGE_DISCRIMINANT,
    MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES, NatTopologyKind, P2pUpgradeMessage,
    PunchMode, decode_control_frame, encode_control_frame, try_decode_control_frame_tolerant,
};

/// 用同一组候选覆盖请求和应答，防止任一方向遗漏长度校验。
fn proposals(candidates: Vec<String>) -> [P2pUpgradeMessage; 2] {
    [
        P2pUpgradeMessage::Offer {
            session_nonce: 43,
            nat_kind: NatTopologyKind::Symmetric,
            port_stride: Some(-2),
            cert_sha256: [0x42; 32],
            direct_candidates: candidates.clone(),
            punch_mode: PunchMode::LinearStride,
        },
        P2pUpgradeMessage::Answer {
            session_nonce: 43,
            nat_kind: NatTopologyKind::Symmetric,
            port_stride: None,
            cert_sha256: [0x12; 32],
            direct_candidates: candidates,
            punch_mode: PunchMode::BirthdaySpray,
        },
    ]
}

/// 验证外层与内层的实际线缆字节，并确认恰好达到限制的帧仍能双向传递。
#[test]
fn round_trips_with_frozen_tags_and_feature_bit() {
    assert_eq!(MAX_CONTROL_MESSAGE_DISCRIMINANT, 75);
    assert_eq!(FEAT_OOB_P2P_UPGRADE, 1 << 6);
    assert_ne!(KNOWN_FEATURE_BITS & FEAT_OOB_P2P_UPGRADE, 0);
    let messages = proposals(vec!["a".repeat(96); MAX_P2P_UPGRADE_CANDIDATES])
        .into_iter()
        .chain([
            P2pUpgradeMessage::Ready { session_nonce: 43 },
            P2pUpgradeMessage::DirectSwitchReady {
                session_nonce: 43,
                switch_epoch: 2,
            },
            P2pUpgradeMessage::Abort {
                session_nonce: 43,
                reason: "a".repeat(MAX_P2P_UPGRADE_REASON_BYTES),
            },
        ]);
    for (tag, signal) in messages.enumerate() {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(&wire[4..6], &[55, tag as u8]);
        assert_eq!(message.required_feature_bit(), FEAT_OOB_P2P_UPGRADE);
        assert_eq!(decode_control_frame(&wire).unwrap(), message);
    }
}

/// 绕过发送端校验构造线缆帧，确认严格与容错接收端都会拒绝超限的已知消息。
#[test]
fn rejects_invalid_candidates_and_reasons_on_both_sides() {
    let invalid = [
        vec!["a".to_owned(); MAX_P2P_UPGRADE_CANDIDATES + 1],
        vec![String::new()],
        vec!["界".repeat(33)],
    ];
    for signal in invalid
        .into_iter()
        .flat_map(proposals)
        .chain([P2pUpgradeMessage::Abort {
            session_nonce: 43,
            reason: "é".repeat(MAX_P2P_UPGRADE_REASON_BYTES / 2 + 1),
        }])
    {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        assert!(encode_control_frame(&message).is_err());
        let payload = postcard::to_allocvec(&message).unwrap();
        let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
        frame.extend(payload);
        assert!(decode_control_frame(&frame).is_err());
        assert!(try_decode_control_frame_tolerant(&frame).is_err());
    }
}

/// Traversal V2 在追加标签上保持双向线缆兼容，并要求 OOB 与 V2 两个能力位。
#[test]
fn traversal_v2_roundtrips_and_requires_both_feature_bits() {
    use nndesk_domain::{NatProfile, PunchRole, TraversalPlan, TraversalStrategy};
    use nndesk_protocol::FEAT_TRAVERSAL_V2;

    assert_ne!(KNOWN_FEATURE_BITS & FEAT_TRAVERSAL_V2, 0);
    let profile = NatProfile::default();
    let plan = TraversalPlan {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        stable_guess_count: 0,
        difficult_socket_count: 1,
        max_packets_per_sec: 60,
        duration_ms: 1200,
        max_predicted_targets: 0,
    };
    let signals = [
        P2pUpgradeMessage::TraversalV2Offer {
            session_nonce: 7,
            cert_sha256: [1; 32],
            profile: profile.clone(),
            direct_candidates: vec!["203.0.113.7:4000".into()],
        },
        P2pUpgradeMessage::TraversalV2Answer {
            session_nonce: 7,
            cert_sha256: [2; 32],
            profile,
            direct_candidates: vec!["203.0.113.8:5000".into()],
        },
        P2pUpgradeMessage::TraversalV2Plan {
            session_nonce: 7,
            plan: plan.clone(),
        },
        P2pUpgradeMessage::TraversalV2Ready { session_nonce: 7 },
    ];
    for signal in signals {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let required = message.required_feature_bit();
        assert_ne!(required & FEAT_OOB_P2P_UPGRADE, 0);
        assert_ne!(required & FEAT_TRAVERSAL_V2, 0);
        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(decode_control_frame(&wire).unwrap(), message);
    }

    for signal in [
        P2pUpgradeMessage::TraversalV2Offer {
            session_nonce: 7,
            cert_sha256: [1; 32],
            profile: NatProfile {
                observed_public_addrs: (0..5)
                    .map(|index| format!("203.0.113.{}:4000", index + 1).parse().unwrap())
                    .collect(),
                ..Default::default()
            },
            direct_candidates: Vec::new(),
        },
        P2pUpgradeMessage::TraversalV2Answer {
            session_nonce: 7,
            cert_sha256: [2; 32],
            profile: NatProfile {
                observed_public_addrs: (0..5)
                    .map(|index| format!("203.0.113.{}:4000", index + 1).parse().unwrap())
                    .collect(),
                ..Default::default()
            },
            direct_candidates: Vec::new(),
        },
        P2pUpgradeMessage::TraversalV2Plan {
            session_nonce: 7,
            plan: TraversalPlan {
                max_packets_per_sec: 81,
                ..plan
            },
        },
    ] {
        assert!(encode_control_frame(&ControlMessage::P2pUpgradeSignal(signal)).is_err());
    }
}

/// 将未来的未知帧紧贴已知帧，确保跳过的长度不会吞掉下一帧。
#[test]
fn unknown_tag_preserves_next_frame() {
    let next = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Ready { session_nonce: 1 });
    let unknown_tag = MAX_CONTROL_MESSAGE_DISCRIMINANT as u8 + 1;
    let mut stream = vec![0, 0, 0, 2, unknown_tag, 0xff];
    stream.extend(encode_control_frame(&next).unwrap());
    let (unknown, consumed) = try_decode_control_frame_tolerant(&stream).unwrap().unwrap();
    assert_eq!((unknown, consumed), (None, 6));
    assert_eq!(decode_control_frame(&stream[consumed..]).unwrap(), next);
}

/// 只提供数量与无效元素，区分数量即时拒绝与尝试解码元素后的错误。
#[test]
fn rejects_declared_candidate_count_before_reading_first_string() {
    for signal in proposals(Vec::new()) {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let mut payload = postcard::to_allocvec(&message).unwrap();
        payload.truncate(payload.len() - 2);
        payload.push(33);
        payload.extend([0xff; 33]);
        assert_eq!(
            postcard::from_bytes::<ControlMessage>(&payload),
            Err(postcard::Error::SerdeDeCustom)
        );
    }
}

/// 冻结 V1/V2 全部枚举与结构体及 `P2pUpgradeMessage` 变体 `0..=10` 的逐字节 Postcard 黄金向量。
#[test]
fn golden_v1_v2_postcard_byte_vectors_are_frozen() {
    use nndesk_domain::{
        FilteringBehavior, MappingBehavior, NatProfile, PortAllocation, PunchRole, TraversalPlan,
        TraversalStrategy,
    };

    assert_eq!(
        postcard::to_allocvec(&MappingBehavior::Unknown).unwrap(),
        &[0]
    );
    assert_eq!(
        postcard::to_allocvec(&MappingBehavior::EndpointIndependent).unwrap(),
        &[1]
    );
    assert_eq!(
        postcard::to_allocvec(&MappingBehavior::AddressDependent).unwrap(),
        &[2]
    );
    assert_eq!(
        postcard::to_allocvec(&MappingBehavior::AddressPortDependent).unwrap(),
        &[3]
    );

    assert_eq!(
        postcard::to_allocvec(&FilteringBehavior::Unknown).unwrap(),
        &[0]
    );
    assert_eq!(
        postcard::to_allocvec(&FilteringBehavior::EndpointIndependent).unwrap(),
        &[1]
    );
    assert_eq!(
        postcard::to_allocvec(&FilteringBehavior::AddressDependent).unwrap(),
        &[2]
    );
    assert_eq!(
        postcard::to_allocvec(&FilteringBehavior::AddressPortDependent).unwrap(),
        &[3]
    );

    assert_eq!(
        postcard::to_allocvec(&PortAllocation::Unknown).unwrap(),
        &[0]
    );
    assert_eq!(
        postcard::to_allocvec(&PortAllocation::Preserved).unwrap(),
        &[1]
    );
    assert_eq!(
        postcard::to_allocvec(&PortAllocation::Sequential {
            stride: -2,
            confidence: 85,
            deviation: 1,
        })
        .unwrap(),
        &[2, 3, 85, 1]
    );
    assert_eq!(
        postcard::to_allocvec(&PortAllocation::Randomized).unwrap(),
        &[3]
    );

    let profile = NatProfile {
        generation: 42,
        mapping: MappingBehavior::EndpointIndependent,
        filtering: FilteringBehavior::AddressPortDependent,
        allocation: PortAllocation::Sequential {
            stride: 3,
            confidence: 75,
            deviation: 2,
        },
        observed_public_addrs: vec![
            "203.0.113.7:4000".parse().unwrap(),
            "[2001:db8::1]:5000".parse().unwrap(),
        ],
        ipv4_udp_reachable: true,
        ipv6_udp_reachable: true,
        gateway_mapping_available: true,
        hairpin_supported: Some(false),
        confidence: 90,
    };
    assert_eq!(
        postcard::to_allocvec(&profile).unwrap(),
        &[
            42, 1, 3, 2, 6, 75, 2, 2, 0, 203, 0, 113, 7, 160, 31, 1, 32, 1, 13, 184, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 1, 136, 39, 1, 1, 1, 1, 0, 90
        ]
    );

    let plan = TraversalPlan {
        strategy: TraversalStrategy::AsymmetricBirthday,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Difficult,
        stable_guess_count: 192,
        difficult_socket_count: 64,
        max_packets_per_sec: 60,
        duration_ms: 4000,
        max_predicted_targets: 16,
    };
    assert_eq!(
        postcard::to_allocvec(&plan).unwrap(),
        &[3, 0, 1, 192, 1, 64, 60, 160, 31, 16]
    );

    let expected: [(P2pUpgradeMessage, &[u8]); 11] = [
        (
            P2pUpgradeMessage::Offer {
                session_nonce: 0x0102_0304,
                nat_kind: NatTopologyKind::Symmetric,
                port_stride: Some(-2),
                cert_sha256: [0x42; 32],
                direct_candidates: vec!["203.0.113.1:3340".into()],
                punch_mode: PunchMode::LinearStride,
            },
            &[
                0, 0, 0, 60, 55, 0, 132, 134, 136, 8, 1, 1, 3, 66, 66, 66, 66, 66, 66, 66, 66, 66,
                66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66, 66,
                66, 66, 1, 16, 50, 48, 51, 46, 48, 46, 49, 49, 51, 46, 49, 58, 51, 51, 52, 48, 1,
            ],
        ),
        (
            P2pUpgradeMessage::Answer {
                session_nonce: 0x0102_0304,
                nat_kind: NatTopologyKind::Symmetric,
                port_stride: None,
                cert_sha256: [0x12; 32],
                direct_candidates: vec!["203.0.113.2:3341".into()],
                punch_mode: PunchMode::BirthdaySpray,
            },
            &[
                0, 0, 0, 59, 55, 1, 132, 134, 136, 8, 1, 0, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18,
                18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18, 18,
                18, 1, 16, 50, 48, 51, 46, 48, 46, 49, 49, 51, 46, 50, 58, 51, 51, 52, 49, 2,
            ],
        ),
        (
            P2pUpgradeMessage::Ready { session_nonce: 43 },
            &[0, 0, 0, 3, 55, 2, 43],
        ),
        (
            P2pUpgradeMessage::DirectSwitchReady {
                session_nonce: 43,
                switch_epoch: 2,
            },
            &[0, 0, 0, 4, 55, 3, 43, 2],
        ),
        (
            P2pUpgradeMessage::Abort {
                session_nonce: 43,
                reason: "timeout".into(),
            },
            &[0, 0, 0, 11, 55, 4, 43, 7, 116, 105, 109, 101, 111, 117, 116],
        ),
        (
            P2pUpgradeMessage::ControlReceipt {
                session_nonce: 43,
                delivered: 128,
            },
            &[0, 0, 0, 5, 55, 5, 43, 128, 1],
        ),
        (
            P2pUpgradeMessage::ResumePrimary {
                session_nonce: 43,
                acknowledged: 120,
            },
            &[0, 0, 0, 4, 55, 6, 43, 120],
        ),
        (
            P2pUpgradeMessage::TraversalV2Offer {
                session_nonce: 7,
                cert_sha256: [1; 32],
                profile: profile.clone(),
                direct_candidates: vec!["203.0.113.7:4000".into()],
            },
            &[
                0, 0, 0, 93, 55, 7, 7, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
                1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 42, 1, 3, 2, 6, 75, 2, 2, 0, 203, 0, 113, 7,
                160, 31, 1, 32, 1, 13, 184, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 136, 39, 1, 1, 1,
                1, 0, 90, 1, 16, 50, 48, 51, 46, 48, 46, 49, 49, 51, 46, 55, 58, 52, 48, 48, 48,
            ],
        ),
        (
            P2pUpgradeMessage::TraversalV2Answer {
                session_nonce: 7,
                cert_sha256: [2; 32],
                profile,
                direct_candidates: vec!["203.0.113.8:5000".into()],
            },
            &[
                0, 0, 0, 93, 55, 8, 7, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
                2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 42, 1, 3, 2, 6, 75, 2, 2, 0, 203, 0, 113, 7,
                160, 31, 1, 32, 1, 13, 184, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 136, 39, 1, 1, 1,
                1, 0, 90, 1, 16, 50, 48, 51, 46, 48, 46, 49, 49, 51, 46, 56, 58, 53, 48, 48, 48,
            ],
        ),
        (
            P2pUpgradeMessage::TraversalV2Plan {
                session_nonce: 7,
                plan,
            },
            &[0, 0, 0, 13, 55, 9, 7, 3, 0, 1, 192, 1, 64, 60, 160, 31, 16],
        ),
        (
            P2pUpgradeMessage::TraversalV2Ready { session_nonce: 7 },
            &[0, 0, 0, 3, 55, 10, 7],
        ),
    ];
    for (tag, (signal, golden)) in expected.into_iter().enumerate() {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(wire.as_slice(), golden, "tag {tag} 线缆字节漂移");
        assert_eq!(decode_control_frame(golden).unwrap(), message);
    }
}

/// Traversal V3 特性位不并入 `KNOWN_FEATURE_BITS`，内层标签冻结为 `11..=14`，并拒绝超限分配与尾随字节。
#[test]
fn traversal_v3_roundtrips_feature_bits_bounds_and_trailing_bytes() {
    use std::net::Ipv4Addr;

    use nndesk_domain::{
        DEFAULT_NOMINATION_GRACE_MS, EgressBehavior, EgressNatProfile, FilteringBehavior,
        MAX_V3_EGRESS_PROFILES, MappingBehavior, NatProfileV3, PortAllocationV3, PunchRole,
        Reachability, TraversalPlanV3, TraversalResourceLimit, TraversalStrategy,
    };
    use nndesk_protocol::{
        FEAT_TRAVERSAL_V3, FEAT_VIDEO_DELIVERY_FEEDBACK, try_decode_control_frame,
    };

    assert_eq!(FEAT_TRAVERSAL_V3, 1 << 20);
    assert_eq!(FEAT_VIDEO_DELIVERY_FEEDBACK, 1 << 21);
    assert_eq!(KNOWN_FEATURE_BITS & FEAT_TRAVERSAL_V3, 0);
    assert_eq!(KNOWN_FEATURE_BITS & FEAT_VIDEO_DELIVERY_FEEDBACK, 0);

    let profile = NatProfileV3 {
        generation: 99,
        global_mapping: MappingBehavior::AddressPortDependent,
        filtering: FilteringBehavior::AddressPortDependent,
        egress_behavior: EgressBehavior::DestinationDependent,
        preferred_egress: Some(0),
        egresses: vec![EgressNatProfile {
            public_ip: Ipv4Addr::new(111, 48, 134, 218),
            mapping: MappingBehavior::AddressPortDependent,
            allocation: PortAllocationV3::SequentialWindow {
                min_step: 2,
                max_step: 15,
                median_step: 6,
                parity_mask: 0b11,
                sample_count: 6,
                confidence: 82,
            },
            latest_port: 59395,
            sample_count: 6,
            confidence: 82,
        }],
        ipv4_udp: Reachability::Confirmed,
        ipv6_udp: Reachability::Unavailable,
        confidence: 82,
    };
    let plan = TraversalPlanV3 {
        strategy: TraversalStrategy::AsymmetricBirthday,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Difficult,
        attempt_tier: 1,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 128,
        stable_guess_count: 512,
        max_packets_per_sec: 200,
        probe_duration_ms: 4800,
        nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
        max_predicted_targets: 0,
        initiator_profile_gen: 1,
        responder_profile_gen: 99,
    };

    let signals = [
        (
            11u8,
            P2pUpgradeMessage::TraversalV3Offer {
                session_nonce: 77,
                cert_sha256: [0xaa; 32],
                profile: profile.clone(),
                resource_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
                direct_candidates: vec!["61.183.115.202:3340".into()],
            },
        ),
        (
            12u8,
            P2pUpgradeMessage::TraversalV3Answer {
                session_nonce: 77,
                cert_sha256: [0xbb; 32],
                profile: profile.clone(),
                resource_limit: TraversalResourceLimit::MOBILE_DEFAULT,
                direct_candidates: vec!["111.48.134.218:59395".into()],
            },
        ),
        (
            13u8,
            P2pUpgradeMessage::TraversalV3Plan {
                session_nonce: 77,
                plan,
            },
        ),
        (
            14u8,
            P2pUpgradeMessage::TraversalV3Ready {
                session_nonce: 77,
                actual_sockets: 64,
            },
        ),
    ];

    for (expected_tag, signal) in signals {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let required = message.required_feature_bit();
        assert_eq!(required, FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
        assert!(message.has_required_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3));
        assert!(!message.has_required_features(FEAT_OOB_P2P_UPGRADE));
        assert!(!message.has_required_features(FEAT_TRAVERSAL_V3));

        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(&wire[4..6], &[55, expected_tag]);
        assert_eq!(decode_control_frame(&wire).unwrap(), message);

        // 在帧载荷内部注入尾随多余字节：strict / stream / tolerant 三入口均须拒绝
        let mut with_trailing = wire.clone();
        let new_len = (wire.len() - 4 + 1) as u32;
        with_trailing[..4].copy_from_slice(&new_len.to_be_bytes());
        with_trailing.push(0x99);
        assert!(decode_control_frame(&with_trailing).is_err());
        assert!(try_decode_control_frame(&with_trailing).is_err());
        assert!(try_decode_control_frame_tolerant(&with_trailing).is_err());
    }

    // 超限 egresses 必须在反序列化阶段拒绝分配
    let mut huge_profile = profile;
    huge_profile.egresses = (0..=MAX_V3_EGRESS_PROFILES)
        .map(|i| EgressNatProfile {
            public_ip: Ipv4Addr::new(203, 0, 113, (i + 1) as u8),
            mapping: MappingBehavior::AddressPortDependent,
            allocation: PortAllocationV3::Randomized,
            latest_port: 40000,
            sample_count: 1,
            confidence: 50,
        })
        .collect();
    let bad_msg = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV3Offer {
        session_nonce: 88,
        cert_sha256: [0xcc; 32],
        profile: huge_profile,
        resource_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        direct_candidates: Vec::new(),
    });
    assert!(encode_control_frame(&bad_msg).is_err());
    let raw = postcard::to_allocvec(&bad_msg).unwrap();
    let mut framed = (raw.len() as u32).to_be_bytes().to_vec();
    framed.extend(raw);
    assert!(decode_control_frame(&framed).is_err());
    assert!(try_decode_control_frame_tolerant(&framed).is_err());

    // 声明超大 egresses 长度但实际未跟满载荷，必须在读取首元素前即拒绝
    let empty_egress = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV3Offer {
        session_nonce: 88,
        cert_sha256: [0xcc; 32],
        profile: NatProfileV3 {
            egresses: Vec::new(),
            preferred_egress: None,
            ..Default::default()
        },
        resource_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        direct_candidates: Vec::new(),
    });
    let mut crafted = postcard::to_allocvec(&empty_egress).unwrap();
    // 尾部布局: [egresses_len=0, ipv4_udp=0, ipv6_udp=0, conf=0, max_sockets_le, max_pps_le, cands_len=0]
    let egress_len_idx = crafted.len() - 8;
    crafted[egress_len_idx] = (MAX_V3_EGRESS_PROFILES + 1) as u8;
    assert_eq!(
        postcard::from_bytes::<ControlMessage>(&crafted),
        Err(postcard::Error::SerdeDeCustom)
    );
}
