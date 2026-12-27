//! 验证分流出口、顺序映射、Windows 单目标 ICMP 错误和周期通告的安全边界。
//!
//! @author kongweiguang

use nndesk_domain::{MappingBehavior, PortAllocation};
use nndesk_transport::stun::{
    MAX_STUN_EGRESS_SUMMARIES, StunEgressBehavior, StunObservationSample, StunPortAllocationV3,
    classify_stun_samples,
};
use nndesk_transport::{
    StunNatTopology, StunServerObservation, StunTopologyProbe, classify_stun_topology,
    external_addr_maintainer::{
        run_external_addr_maintainer, run_external_addr_maintainer_tracked,
    },
    probe_stun_on_socket, probe_stun_on_socket_with_extra,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// 为每个观测使用独立服务端，避免同源去重掩盖出口分歧。
fn classify(ports: &[u16], outlier: bool) -> StunTopologyProbe {
    let mut samples: Vec<_> = ports
        .iter()
        .enumerate()
        .map(|(index, port)| StunServerObservation {
            server_ip: Ipv4Addr::new(127, 0, 0, 1 + index as u8).into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], *port)),
        })
        .collect();
    if outlier {
        samples.push(StunServerObservation {
            server_ip: Ipv4Addr::new(1, 1, 1, 1).into(),
            mapped_addr: "209.95.133.75:13301".parse().unwrap(),
        });
    }
    classify_stun_topology(45000, &samples)
}

/// V3 消除 False-EIM：2 台一致 + 1 台矛盾绝不晋升全局 EIM，但必须保留首选出口共识与单观测 Reflexive 候选。
#[test]
fn split_route_contradiction_prevents_false_eim_while_preserving_preferred_egress() {
    let probe = classify(&[59781, 59781], true);
    let addr = "61.183.115.203:59781".parse().unwrap();
    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert_eq!(probe.mapping, MappingBehavior::Unknown);
    assert_eq!(probe.v3_evidence.global_mapping, MappingBehavior::Unknown);
    assert_eq!(
        probe.v3_evidence.egress_behavior,
        StunEgressBehavior::DestinationDependent
    );
    assert!(!probe.confirmed_cone);
    assert_eq!(probe.external_addr, Some(addr));
    assert!(probe.predicted_external_addrs().is_empty());
    let pref_idx = probe
        .v3_evidence
        .preferred_egress
        .expect("应保留首选出口索引") as usize;
    assert_eq!(
        probe.v3_evidence.egresses[pref_idx].public_ip,
        Ipv4Addr::new(61, 183, 115, 203)
    );
    assert_eq!(
        probe.v3_evidence.egresses[pref_idx].distinct_server_count,
        2
    );

    let mut mixed = probe.observations;
    mixed.push(StunServerObservation {
        server_ip: Ipv4Addr::new(1, 0, 0, 1).into(),
        mapped_addr: "209.95.133.75:13309".parse().unwrap(),
    });
    let mixed_probe = classify_stun_topology(45000, &mixed);
    assert_eq!(mixed_probe.mapping, MappingBehavior::Unknown);
    assert!(!mixed_probe.confirmed_cone);
    assert!(mixed_probe.predicted_external_addrs().is_empty());

    // 只有零矛盾 + >=2 个不同 server_ip 才允许判定 EndpointIndependent。
    let unanimous = classify(&[59781, 59781], false);
    assert_eq!(unanimous.topology, StunNatTopology::Cone);
    assert_eq!(unanimous.mapping, MappingBehavior::EndpointIndependent);
    assert!(unanimous.confirmed_cone);
    assert_eq!(unanimous.predicted_external_addrs(), vec![addr]);

    let single = classify(&[59781], false);
    assert!(!single.port_preserved && !single.confirmed_cone);
    assert_eq!(single.to_cone_probe_result().unwrap().external_addr, addr);
}

/// 实测 9 个公网出口 IP 的多出口 CGNAT 池必须全部保留（不再在 4 个处截断），超过 16 个则按上限截断。
#[test]
fn multi_exit_cgnat_preserves_nine_and_caps_at_sixteen() {
    let nine_ips = [
        [43, 227, 137, 125],
        [43, 227, 139, 125],
        [103, 46, 244, 125],
        [111, 48, 134, 218],
        [111, 48, 134, 90],
        [111, 48, 134, 253],
        [111, 48, 114, 90],
        [58, 48, 102, 220],
        [58, 48, 102, 221],
    ];
    let samples: Vec<StunObservationSample> = nine_ips
        .iter()
        .enumerate()
        .map(|(i, ip)| StunObservationSample {
            server_addr: SocketAddr::from(([198, 51, 100, 1 + i as u8], 3478)),
            logical_tx_id: [(i + 1) as u8; 12],
            send_order: i,
            response_origin: None,
            other_addr: None,
            mapped_addr: SocketAddr::from((*ip, 40000 + i as u16)),
            rtt_ms: 25,
        })
        .collect();
    let probe = classify_stun_samples(39000, &samples);
    assert_eq!(probe.public_ipv4_count, 9);
    assert_eq!(probe.v3_evidence.egresses.len(), 9);
    assert_eq!(probe.v3_evidence.global_mapping, MappingBehavior::Unknown);
    assert_eq!(
        probe.v3_evidence.egress_behavior,
        StunEgressBehavior::DestinationDependent
    );
    assert!(!probe.confirmed_cone);

    let twenty_samples: Vec<StunObservationSample> = (0..20)
        .map(|i| StunObservationSample {
            server_addr: SocketAddr::from(([198, 51, 100, 1 + i as u8], 3478)),
            logical_tx_id: [(i + 1) as u8; 12],
            send_order: i,
            response_origin: None,
            other_addr: None,
            mapped_addr: SocketAddr::from(([203, 0, 113, 1 + i as u8], 41000 + i as u16)),
            rtt_ms: 20,
        })
        .collect();
    let capped = classify_stun_samples(39000, &twenty_samples);
    assert_eq!(capped.v3_evidence.egresses.len(), MAX_STUN_EGRESS_SUMMARIES);
    assert_eq!(capped.public_ipv4_count, MAX_STUN_EGRESS_SUMMARIES as u8);
}

/// 实测 `111.48.134.218` 的带抖动递增序列（`+2..+15`）必须识别为 `SequentialWindow`。
#[test]
fn detects_jittered_sequential_window_from_live_home_sequence() {
    let ports = [59358u16, 59373, 59379, 59381, 59390, 59395];
    let samples: Vec<StunObservationSample> = ports
        .iter()
        .enumerate()
        .map(|(i, port)| StunObservationSample {
            server_addr: SocketAddr::from(([198, 51, 100, 1 + i as u8], 3478)),
            logical_tx_id: [(i + 1) as u8; 12],
            send_order: i,
            response_origin: None,
            other_addr: None,
            mapped_addr: SocketAddr::from(([111, 48, 134, 218], *port)),
            rtt_ms: 30,
        })
        .collect();
    let probe = classify_stun_samples(40000, &samples);
    assert_eq!(probe.v3_evidence.egresses.len(), 1);
    assert_eq!(
        probe.v3_evidence.egresses[0].allocation,
        StunPortAllocationV3::SequentialWindow {
            min_step: 2,
            max_step: 15,
            median_step: 6,
            parity_mask: 0b11,
            sample_count: 6,
            confidence: 75,
        }
    );
}

/// 基于带端口的 `server_addr` 精确区分 ADM（同 IP 异端口复用）与 APDM（同 IP 异端口变化）。
#[test]
fn distinguishes_adm_from_apdm_using_destination_port() {
    let adm_samples = [
        StunObservationSample {
            server_addr: "198.51.100.10:3478".parse().unwrap(),
            logical_tx_id: [1; 12],
            send_order: 0,
            response_origin: None,
            other_addr: None,
            mapped_addr: "61.183.115.203:50000".parse().unwrap(),
            rtt_ms: 20,
        },
        StunObservationSample {
            server_addr: "198.51.100.10:3479".parse().unwrap(),
            logical_tx_id: [2; 12],
            send_order: 1,
            response_origin: None,
            other_addr: None,
            mapped_addr: "61.183.115.203:50000".parse().unwrap(),
            rtt_ms: 20,
        },
        StunObservationSample {
            server_addr: "198.51.100.20:3478".parse().unwrap(),
            logical_tx_id: [3; 12],
            send_order: 2,
            response_origin: None,
            other_addr: None,
            mapped_addr: "61.183.115.203:50004".parse().unwrap(),
            rtt_ms: 22,
        },
    ];
    let adm = classify_stun_samples(40000, &adm_samples);
    assert_eq!(adm.mapping, MappingBehavior::AddressDependent);
    assert_eq!(
        adm.v3_evidence.global_mapping,
        MappingBehavior::AddressDependent
    );

    let apdm_samples = [
        adm_samples[0],
        StunObservationSample {
            mapped_addr: "61.183.115.203:50002".parse().unwrap(),
            ..adm_samples[1]
        },
        adm_samples[2],
    ];
    let apdm = classify_stun_samples(40000, &apdm_samples);
    assert_eq!(apdm.mapping, MappingBehavior::AddressPortDependent);
    assert_eq!(
        apdm.v3_evidence.global_mapping,
        MappingBehavior::AddressPortDependent
    );
}

/// 正负步长以最后一次发包为基准，混合出口、非线性和越界端口均不能生成伪候选。
#[test]
fn symmetric_predictions_require_consistent_small_deltas() {
    for (ports, stride, expected) in [
        ([42, 43, 44], 1, vec![44, 45, 46]),
        ([42, 44, 46], 2, vec![46, 48, 50]),
        ([44, 43, 42], -1, vec![42, 41, 40]),
        ([3, 2, 1], -1, vec![1]),
        ([65532, 65533, 65534], 1, vec![65534, 65535]),
    ] {
        let probe = classify(&ports, false);
        assert_eq!(probe.topology, StunNatTopology::Symmetric);
        assert_eq!(probe.port_stride, Some(stride));
        assert_eq!(
            probe.predicted_external_addrs(),
            expected
                .into_iter()
                .map(|port| SocketAddr::from(([61, 183, 115, 203], port)))
                .collect::<Vec<_>>()
        );
    }
    for probe in [
        classify(&[40, 42, 43], false),
        classify(&[40, 50], false),
        classify(&[40, 41], true),
    ] {
        assert_eq!(probe.port_stride, None);
        assert!(probe.predicted_external_addrs().is_empty());
    }
}

/// 双端口共用一个 IP，故意逆序响应以验证步长使用发送顺序而非回包顺序。
#[tokio::test]
async fn custom_dual_port_keeps_send_order_and_ignores_duplicate_target() {
    let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let targets = [
        first.local_addr().unwrap(),
        second.local_addr().unwrap(),
        first.local_addr().unwrap(),
    ];
    let responder = async {
        for (socket, port) in [(&second, 41002_u16), (&first, 41000_u16)] {
            let mut packet = [0_u8; 32];
            let (_, source) = socket.recv_from(&mut packet).await.unwrap();
            packet[..4].copy_from_slice(&[1, 1, 0, 12]);
            packet[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0, 0, 61, 183, 115, 203]);
            packet[26..28].copy_from_slice(&port.to_be_bytes());
            socket.send_to(&packet, source).await.unwrap();
        }
    };
    let (probe, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_stun_on_socket_with_extra(&client, &[], &targets),
            responder
        )
    })
    .await
    .unwrap();
    assert_eq!(probe.observations.len(), 2);
    assert_eq!(probe.port_stride, Some(2));
    assert_eq!(probe.external_addr.unwrap().port(), 41002);
}

/// 显式启用 Windows ICMP 错误上报，使测试真实覆盖调用方传入未配置韧性选项的套接字。
#[cfg(windows)]
fn enable_reset(socket: &UdpSocket) {
    use std::{os::windows::io::AsRawSocket, ptr};
    use windows_sys::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, WSAIoctl};
    let enabled = 1_i32;
    let mut returned = 0;
    assert_eq!(
        unsafe {
            WSAIoctl(
                socket.as_raw_socket() as _,
                SIO_UDP_CONNRESET,
                ptr::from_ref(&enabled).cast(),
                size_of_val(&enabled) as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        },
        0
    );
}

/// 先向已关闭端口发包，再让同一客户端接收有效事务，单个坏目标不能结束整轮探测。
#[tokio::test]
async fn closed_loopback_target_does_not_hide_valid_reply() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr().unwrap().to_string();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    #[cfg(windows)]
    enable_reset(&client);
    let closed = UdpSocket::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    client.send_to(b"icmp", closed).await.unwrap();
    let responder = async {
        let mut bytes = [0_u8; 32];
        let (_, peer) = server.recv_from(&mut bytes).await.unwrap();
        bytes[..4].copy_from_slice(&[1, 1, 0, 12]);
        bytes[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x12, 0x34, 61, 183, 115, 203]);
        server.send_to(&bytes, peer).await.unwrap();
    };
    let servers = [server_addr.as_str()];
    let (probe, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(probe_stun_on_socket(&client, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(
        probe.external_addr,
        Some(SocketAddr::from(([61, 183, 115, 203], 0x1234)))
    );
}

/// 真实 Iroh 端点：临时套接字观测绝不注入新映射，只在真实公网 IP 变化时移除陈旧告示并停止取消。
#[tokio::test]
async fn maintainer_never_synthesizes_ephemeral_mapping_and_removes_stale_on_change() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let bound = endpoint.bound_sockets()[0].port();
    let initial = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], bound)),
        }],
    );
    let old = initial.external_addr.unwrap();
    endpoint.add_external_addr(old).await;
    let (cache, mut observer) = watch::channel(initial);
    let cancel = CancellationToken::new();
    let (submit, samples) = mpsc::channel(1);
    let samples = std::sync::Arc::new(tokio::sync::Mutex::new(samples));
    let (started, mut starts) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_external_addr_maintainer(
        endpoint.clone(),
        cache,
        Duration::from_millis(1),
        cancel.clone(),
        move || {
            let samples = samples.clone();
            started.send(()).unwrap();
            async move { samples.lock().await.recv().await.unwrap() }
        },
    ));
    let rotated_ip = Ipv4Addr::new(61, 183, 115, 204);
    let rotated = SocketAddr::new(rotated_ip.into(), bound);
    let ephemeral_port = if bound == 49000 { 49001 } else { 49000 };
    for (sample_index, (mapped, preserved)) in [
        (SocketAddr::new(rotated_ip.into(), ephemeral_port), true),
        ("209.95.133.75:13301".parse().unwrap(), false),
    ]
    .into_iter()
    .enumerate()
    {
        timeout(Duration::from_secs(2), starts.recv())
            .await
            .unwrap()
            .unwrap();
        let probe = classify_stun_topology(
            ephemeral_port,
            &[StunServerObservation {
                server_ip: Ipv4Addr::LOCALHOST.into(),
                mapped_addr: mapped,
            }],
        );
        assert_eq!(probe.port_preserved, preserved);
        submit.send(probe.clone()).await.unwrap();
        timeout(Duration::from_secs(2), observer.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*observer.borrow_and_update(), probe);
        // 临时观测套接字的新 IP/端口绝不被合成成传输候选。
        assert!(!endpoint.remove_external_addr(&mapped).await);
        assert!(!endpoint.remove_external_addr(&rotated).await);
        if sample_index == 0 {
            // 真实公网 IP 变化后，旧的同套接字候选已失效并被移除。
            assert!(!endpoint.remove_external_addr(&old).await);
        }
    }
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(observer.changed().await.is_err());
    endpoint.close().await;
}

/// 真实公网 IP 变化时代次递增触发会话立即维护，重复同一地址则不抖动。
#[tokio::test]
async fn maintainer_generation_triggers_on_public_ip_change_only() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let bound = endpoint.bound_sockets()[0].port();
    let initial = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], bound)),
        }],
    );
    let (cache_tx, _cache_rx) = watch::channel(initial);
    let (generation_tx, mut generation_rx) = watch::channel(0_u64);
    let cancel = CancellationToken::new();
    let (submit, samples) = mpsc::channel(1);
    let samples = std::sync::Arc::new(tokio::sync::Mutex::new(samples));
    let (started, mut starts) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_external_addr_maintainer_tracked(
        endpoint.clone(),
        cache_tx,
        generation_tx,
        Duration::from_millis(1),
        cancel.clone(),
        move || {
            let samples = samples.clone();
            started.send(()).unwrap();
            async move { samples.lock().await.recv().await.unwrap() }
        },
    ));
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    let rotated_ip = Ipv4Addr::new(61, 183, 115, 204);
    let rotated = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::new(rotated_ip.into(), bound),
        }],
    );
    submit.send(rotated.clone()).await.unwrap();
    timeout(Duration::from_secs(2), generation_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*generation_rx.borrow_and_update(), 1);
    // 下一轮提交相同公网 IP，不得继续增加代次造成维护重试抖动。
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    submit.send(rotated).await.unwrap();
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*generation_rx.borrow_and_update(), 1);
    cancel.cancel();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    endpoint.close().await;
}

/// 单台自建双端口 STUN 在两个端口回送**完全相同**的外部 IP:端口时，绝不能判成对称 NAT。
///
/// 旧实现只看 `observations.len() >= 2 && single_external_ip` 就落到 Symmetric + Randomized，
/// 会把稳定 NAT 误标为地址端口相关型并让双方选到 `RelayMaintenance`（pre-release 审计 P1-01）。
#[test]
fn identical_mapping_from_one_dual_port_stun_site_stays_unknown() {
    let mapped: SocketAddr = "61.183.115.203:40400".parse().unwrap();
    let dual_port = [
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: mapped,
        },
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: mapped,
        },
    ];
    let probe = classify_stun_topology(40400, &dual_port);
    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert_eq!(probe.mapping, MappingBehavior::Unknown);
    assert_eq!(probe.allocation, PortAllocation::Unknown);
    assert!(!probe.confirmed_cone);
    assert_eq!(
        probe.external_addr,
        Some(mapped),
        "仍须保留实测 Reflexive 候选，走谨慎直连优先"
    );
    assert!(
        probe.predicted_external_addrs().is_empty(),
        "没有分歧证据时不得生成端口预测"
    );

    // 同一外部 IP 但端口确实分歧：这才是 APDM 证据，仍应判为对称。
    let diverging = [
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: mapped,
        },
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: "61.183.115.203:40408".parse().unwrap(),
        },
    ];
    let probe = classify_stun_topology(40400, &diverging);
    assert_eq!(probe.topology, StunNatTopology::Symmetric);
    assert_eq!(probe.mapping, MappingBehavior::AddressPortDependent);
}
