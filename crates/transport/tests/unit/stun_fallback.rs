//! 同一打洞端口上的双阶段 STUN 回归。@author kongweiguang
use super::*;
use crate::stun_wire::{StunServerObservation, classify_distinct_stun_observations};

/// 将旧测试输入转换为真实样本，合并和去重均由生产代码执行。
fn merge_stun_observations(
    primary: Vec<StunServerObservation>,
    fallback: Vec<StunServerObservation>,
) -> Vec<StunServerObservation> {
    let samples = |observations: Vec<StunServerObservation>| {
        observations
            .into_iter()
            .enumerate()
            .map(|(send_order, obs)| StunObservationSample {
                server_addr: SocketAddr::new(obs.server_ip, 0),
                logical_tx_id: [0; 12],
                send_order,
                response_origin: None,
                other_addr: None,
                mapped_addr: obs.mapped_addr,
                rtt_ms: 0,
            })
            .collect()
    };
    merge_stun_samples(samples(primary), samples(fallback))
        .into_iter()
        .map(|sample| StunServerObservation {
            server_ip: sample.server_addr.ip(),
            mapped_addr: sample.mapped_addr,
        })
        .collect()
}

/// 主节点返回无效映射时，备用节点应收到原端口的探测且返回可用候选。
#[tokio::test]
async fn fallback_preserves_punch_socket() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let primary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let fallback = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let fallback_host = fallback.local_addr().unwrap().to_string();
    let servers = [fallback_host.as_str()];
    let extras = [primary.local_addr().unwrap()];
    let responder = async {
        for (server, ip) in [(&primary, [0, 0, 0, 0]), (&fallback, [61, 183, 115, 203])] {
            let mut packet = [0; 32];
            let (_, source) = server.recv_from(&mut packet).await.unwrap();
            assert_eq!(source, socket.local_addr().unwrap());
            packet[..4].copy_from_slice(&[1, 1, 0, 12]);
            packet[20..28].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x12, 0x34]);
            packet[28..].copy_from_slice(&ip);
            server.send_to(&packet, source).await.unwrap();
        }
    };
    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &[], &extras, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(
        probe.external_addr,
        Some("61.183.115.203:4660".parse().unwrap())
    );
}

/// 首轮收到私网/发卡地址且另一国内节点超时时，应在同一端口回退到两台海外异源节点并确认 Cone。
#[tokio::test]
async fn hairpin_and_domestic_timeout_falls_back_to_two_overseas_cone() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_hairpin = bind_loopback_ip(1).await;
    let (Some(domestic_silent), Some(overseas_a), Some(overseas_b)) = (
        try_bind_loopback_ip(2).await,
        try_bind_loopback_ip(3).await,
        try_bind_loopback_ip(4).await,
    ) else {
        // 默认 macOS runner 未配置 127.0.0.2..4 别名；纯合并判定已由上方跨平台测试覆盖。
        return;
    };

    let d1 = domestic_hairpin.local_addr().unwrap().to_string();
    let d2 = domestic_silent.local_addr().unwrap().to_string();
    let o1 = overseas_a.local_addr().unwrap().to_string();
    let o2 = overseas_b.local_addr().unwrap().to_string();
    let domestic = [d1.as_str(), d2.as_str()];
    let overseas = [o1.as_str(), o2.as_str()];

    let responder = async {
        let mut buf = [0u8; 64];
        let (len, src) = domestic_hairpin.recv_from(&mut buf).await.unwrap();
        assert_eq!(src, client_addr);
        let resp = encode_mapped_response(&buf[..len], [192, 168, 1, 10], 41234);
        domestic_hairpin.send_to(&resp, src).await.unwrap();

        let ((), ()) = tokio::join!(
            async {
                let mut b = [0u8; 64];
                let (l, s) = overseas_a.recv_from(&mut b).await.unwrap();
                assert_eq!(s, client_addr);
                let r = encode_mapped_response(&b[..l], [203, 0, 113, 10], 51234);
                overseas_a.send_to(&r, s).await.unwrap();
            },
            async {
                let mut b = [0u8; 64];
                let (l, s) = overseas_b.recv_from(&mut b).await.unwrap();
                assert_eq!(s, client_addr);
                let r = encode_mapped_response(&b[..l], [203, 0, 113, 10], 51234);
                overseas_b.send_to(&r, s).await.unwrap();
            }
        );
    };

    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
    })
    .await
    .unwrap();

    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert_eq!(
        probe.external_addr,
        Some("203.0.113.10:51234".parse().unwrap())
    );
    assert_eq!(probe.observations.len(), 2);
}

/// 首轮仅得 1 条有效国内观测时仍须触发海外回退：同映射合并为 Cone，异端口合并为 Symmetric。
#[tokio::test]
async fn single_domestic_plus_overseas_merges_into_cone_and_symmetric() {
    for (overseas_port, expected_topology, expected_confirmed) in [
        (41234_u16, StunNatTopology::Cone, true),
        (41240_u16, StunNatTopology::Symmetric, false),
    ] {
        let socket = bind_loopback_ip(1).await;
        let client_addr = socket.local_addr().unwrap();
        let domestic_ok = bind_loopback_ip(1).await;
        let (Some(domestic_silent), Some(overseas_ok)) =
            (try_bind_loopback_ip(2).await, try_bind_loopback_ip(3).await)
        else {
            return;
        };

        let d1 = domestic_ok.local_addr().unwrap().to_string();
        let d2 = domestic_silent.local_addr().unwrap().to_string();
        let o1 = overseas_ok.local_addr().unwrap().to_string();
        let domestic = [d1.as_str(), d2.as_str()];
        let overseas = [o1.as_str()];

        let responder = async {
            let mut buf = [0u8; 64];
            let (len, src) = domestic_ok.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, client_addr);
            let resp = encode_mapped_response(&buf[..len], [61, 183, 115, 203], 41234);
            domestic_ok.send_to(&resp, src).await.unwrap();

            let (len2, src2) = overseas_ok.recv_from(&mut buf).await.unwrap();
            assert_eq!(src2, client_addr);
            let resp2 = encode_mapped_response(&buf[..len2], [61, 183, 115, 203], overseas_port);
            overseas_ok.send_to(&resp2, src2).await.unwrap();
        };

        let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
        })
        .await
        .unwrap();

        assert_eq!(probe.local_port, client_addr.port());
        assert_eq!(probe.topology, expected_topology);
        assert_eq!(probe.confirmed_cone, expected_confirmed);
        assert_eq!(probe.observations.len(), 2);
    }
}

/// 两个海外条目解析到同一 IP（以及命中首轮已查询 IP）必须去重，绝不伪造 Cone。
#[tokio::test]
async fn duplicate_overseas_server_ip_and_phase1_overlap_stay_unknown() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_silent = bind_loopback_ip(1).await;
    let (Some(overseas_same_a), Some(overseas_same_b)) =
        (try_bind_loopback_ip(2).await, try_bind_loopback_ip(2).await)
    else {
        return;
    };
    let overseas_phase1_dup = bind_loopback_ip(1).await;

    let d1 = domestic_silent.local_addr().unwrap().to_string();
    let o1 = overseas_same_a.local_addr().unwrap().to_string();
    let o2 = overseas_same_b.local_addr().unwrap().to_string();
    let o_dup = overseas_phase1_dup.local_addr().unwrap().to_string();
    let domestic = [d1.as_str()];
    let overseas = [o1.as_str(), o2.as_str(), o_dup.as_str()];

    let responder = async {
        let mut buf_a = [0u8; 64];
        let mut buf_b = [0u8; 64];
        tokio::select! {
            res = overseas_same_a.recv_from(&mut buf_a) => {
                let (len, src) = res.unwrap();
                assert_eq!(src, client_addr);
                let resp = encode_mapped_response(&buf_a[..len], [203, 0, 113, 20], 50001);
                overseas_same_a.send_to(&resp, src).await.unwrap();
                0u8
            }
            res = overseas_same_b.recv_from(&mut buf_b) => {
                let (len, src) = res.unwrap();
                assert_eq!(src, client_addr);
                let resp = encode_mapped_response(&buf_b[..len], [203, 0, 113, 20], 50001);
                overseas_same_b.send_to(&resp, src).await.unwrap();
                1u8
            }
        }
    };

    let (probe, received_idx) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
    })
    .await
    .unwrap();

    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert!(!probe.confirmed_cone);
    assert_eq!(probe.observations.len(), 1);
    let (other_received, received_twice) = if received_idx == 0 {
        (
            overseas_same_b.try_recv_from(&mut [0u8; 64]).is_ok(),
            overseas_same_a.try_recv_from(&mut [0u8; 64]).is_ok(),
        )
    } else {
        (
            overseas_same_a.try_recv_from(&mut [0u8; 64]).is_ok(),
            overseas_same_b.try_recv_from(&mut [0u8; 64]).is_ok(),
        )
    };
    assert!(
        !other_received && !received_twice,
        "exactly one overseas server sharing IP must receive a single request"
    );
    assert!(
        overseas_phase1_dup.try_recv_from(&mut [0u8; 64]).is_err(),
        "overseas server sharing Phase 1 IP must be skipped"
    );
}

/// 首轮已收敛为 Cone 时立即返回，绝不向海外回退节点发包。
#[tokio::test]
async fn primary_cone_skips_overseas_fallback() {
    let socket = bind_loopback_ip(1).await;
    let d_a = bind_loopback_ip(1).await;
    let Some(d_b) = try_bind_loopback_ip(2).await else {
        return;
    };
    let overseas = bind_loopback_ip(1).await;

    let d1 = d_a.local_addr().unwrap().to_string();
    let d2 = d_b.local_addr().unwrap().to_string();
    let o1 = overseas.local_addr().unwrap().to_string();

    let responder = async {
        tokio::join!(
            async {
                let mut b = [0u8; 64];
                let (l, s) = d_a.recv_from(&mut b).await.unwrap();
                let r = encode_mapped_response(&b[..l], [61, 183, 115, 203], 44000);
                d_a.send_to(&r, s).await.unwrap();
            },
            async {
                let mut b = [0u8; 64];
                let (l, s) = d_b.recv_from(&mut b).await.unwrap();
                let r = encode_mapped_response(&b[..l], [61, 183, 115, 203], 44000);
                d_b.send_to(&r, s).await.unwrap();
            }
        )
    };

    let domestic = [d1.as_str(), d2.as_str()];
    let overseas_list = [o1.as_str()];
    let (probe, _) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_routes(&socket, &domestic, &[], &overseas_list),
            responder
        )
    })
    .await
    .unwrap();

    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert!(
        overseas.try_recv_from(&mut [0u8; 64]).is_err(),
        "conclusive primary round must not query overseas fallback"
    );
}

/// 全超时（主 + 海外）严格受共享总预算约束并安全低于 2.4s，Fake-IP/离线保持 Unknown。
#[tokio::test]
async fn all_timeout_bounded_under_mobile_budget_and_fake_ip_stays_unknown() {
    let socket = bind_loopback_ip(1).await;
    let silent_a = bind_loopback_ip(1).await;
    let silent_b = match try_bind_loopback_ip(2).await {
        Some(sock) => sock,
        None => bind_loopback_ip(1).await,
    };
    let d1 = silent_a.local_addr().unwrap().to_string();
    let o1 = silent_b.local_addr().unwrap().to_string();

    let started = Instant::now();
    let probe = probe_routes(
        &socket,
        &[d1.as_str(), "198.18.0.1:3478"],
        &[],
        &[o1.as_str()],
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert!(
        elapsed < Duration::from_millis(2_400),
        "total STUN probe elapsed {elapsed:?} exceeded mobile 2.4s budget"
    );
}

/// 验证单次 TCP 确认语义：真实公网发包全超时 + TCP 可达 -> `UdpBlocked`；
/// 存在非公网回包或 TCP 不可达 -> `Unknown`。
#[tokio::test]
async fn finalize_probe_distinguishes_udp_blocked_from_unknown_via_single_tcp_check() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reachable_addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let _ = listener.accept().await;
    });
    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let real_public_ips = vec!["203.0.113.10".parse().unwrap()];

    let blocked = finalize_probe_samples(
        45678,
        Vec::new(),
        false,
        &real_public_ips,
        Some(&[reachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(blocked.topology, StunNatTopology::UdpBlocked);

    let hairpin_unknown = finalize_probe_samples(
        45678,
        Vec::new(),
        true,
        &real_public_ips,
        Some(&[reachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(hairpin_unknown.topology, StunNatTopology::Unknown);

    let offline_unknown = finalize_probe_samples(
        45678,
        Vec::new(),
        false,
        &real_public_ips,
        Some(&[unreachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(offline_unknown.topology, StunNatTopology::Unknown);

    accept_task.abort();
}

/// 同 IP 双端口回包只能算 1 个独立服务器 IP，绝不能提前触发 110ms settling 截断；
/// 且 settling 必须协同尚未触发的 180ms 重传时间窗。
#[test]
fn settling_counts_distinct_server_ips_and_coordinates_with_retry() {
    let sample = |ip: [u8; 4], port: u16, tx: u8, order: usize| StunObservationSample {
        server_addr: SocketAddr::from((ip, port)),
        logical_tx_id: [tx; 12],
        send_order: order,
        response_origin: None,
        other_addr: None,
        mapped_addr: SocketAddr::from(([61, 183, 115, 203], 40000)),
        rtt_ms: 15,
    };
    let same_ip_dual_port = [
        Some(sample([198, 51, 100, 1], 3478, 1, 0)),
        Some(sample([198, 51, 100, 1], 3479, 2, 1)),
    ];
    assert_eq!(count_distinct_server_ips(&[], &same_ip_dual_port), 1);

    let now = tokio::time::Instant::now();
    let recv_deadline = now + Duration::from_millis(520);
    assert!(
        compute_settle_deadline(now, 1, true, Some(now + STUN_RETRY_INTERVAL), recv_deadline)
            .is_none()
    );

    // 跨轮累计已达 2 个不同 server_ip 时，若还有未响应的不同 IP 且重传未发出，则将 settling 推迟到重传后。
    let with_prev =
        count_distinct_server_ips(&[IpAddr::from([203, 0, 113, 5])], &same_ip_dual_port);
    assert_eq!(with_prev, 2);
    let retry_at = now + STUN_RETRY_INTERVAL;
    let coordinated =
        compute_settle_deadline(now, with_prev, true, Some(retry_at), recv_deadline).unwrap();
    assert_eq!(coordinated, retry_at + SECOND_OBSERVATION_SETTLE_BUDGET);

    // 若已无待响应的不同 IP 或重传已完成，则直接从当前时刻起等待 110ms。
    let immediate = compute_settle_deadline(now, with_prev, false, None, recv_deadline).unwrap();
    assert_eq!(immediate, now + SECOND_OBSERVATION_SETTLE_BUDGET);
}

/// 按逻辑事务 ID 去重重传样本，并保持原始发包顺序。
#[test]
fn merge_stun_samples_dedups_by_logical_tx_id() {
    let s1 = StunObservationSample {
        server_addr: "198.51.100.1:3478".parse().unwrap(),
        logical_tx_id: [1; 12],
        send_order: 0,
        response_origin: None,
        other_addr: None,
        mapped_addr: "61.183.115.203:40000".parse().unwrap(),
        rtt_ms: 20,
    };
    let dup_tx = StunObservationSample { rtt_ms: 190, ..s1 };
    let s2 = StunObservationSample {
        server_addr: "198.51.100.2:3478".parse().unwrap(),
        logical_tx_id: [2; 12],
        send_order: 1,
        response_origin: None,
        other_addr: None,
        mapped_addr: "61.183.115.203:40002".parse().unwrap(),
        rtt_ms: 25,
    };
    let merged = merge_stun_samples(vec![s1], vec![dup_tx, s2]);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].send_order, 0);
    assert_eq!(merged[1].send_order, 1);
}

/// RFC 5780 过滤探测遇到 `420 Unknown Attribute (0x0003)` 时立即返回 `Unknown`，不触发重试风暴；
/// 空 IPv6 目标严禁假报 `Confirmed`。
#[tokio::test]
async fn rfc5780_420_stops_cleanly_and_empty_ipv6_stays_unknown() {
    let server = bind_loopback_ip(1).await;
    let server_addr = server.local_addr().unwrap();
    let responder = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        // 1) 基线 Binding Success
        let (len, peer) = server.recv_from(&mut buf).await.unwrap();
        let ok = encode_mapped_response(&buf[..len], [61, 183, 115, 203], 40000);
        server.send_to(&ok, peer).await.unwrap();
        // 2) CHANGE-REQUEST -> 420 Unknown Attribute (0x0003)
        let (len, peer) = server.recv_from(&mut buf).await.unwrap();
        let mut err = Vec::new();
        err.extend_from_slice(&0x0111u16.to_be_bytes());
        err.extend_from_slice(&0u16.to_be_bytes());
        err.extend_from_slice(&buf[4..20.min(len)]);
        err.extend_from_slice(&[0x00, 0x09, 0x00, 0x04, 0, 0, 4, 20]);
        err.extend_from_slice(&[0x00, 0x0a, 0x00, 0x02, 0x00, 0x03, 0, 0]);
        let body = (err.len() - 20) as u16;
        err[2..4].copy_from_slice(&body.to_be_bytes());
        server.send_to(&err, peer).await.unwrap();
        // 绝不应该收到第 3 次重试探测。
        assert!(
            tokio::time::timeout(Duration::from_millis(120), server.recv_from(&mut buf))
                .await
                .is_err()
        );
    });
    let filtering = probe_rfc5780_on_fresh_socket(&[server_addr], Duration::from_millis(400)).await;
    assert_eq!(filtering, FilteringBehavior::Unknown);
    responder.await.unwrap();

    assert_eq!(
        check_ipv6_udp_reachability(&[], Duration::from_millis(50)).await,
        StunReachability::Unknown
    );
}
