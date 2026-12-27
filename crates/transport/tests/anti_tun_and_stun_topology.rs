//! 抗 Clash/Mihomo/Surge TUN Fake-IP 污染、macOS `utun0..3` 零误报、物理网卡优先排序、
//! 本地代理 8ms 快检、Cloudflare 无 QAD 识别与四服异源 STUN 拓扑判定集成测试。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, TcpListener},
    str::FromStr,
    time::Duration,
};

use iroh::{RelayUrl, TransportAddr};
use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{EndpointIdentity, NatTopologyKind, TransportPathKind};
use nndesk_transport::{
    CustomRelayHint, InterfaceAddrSample, StunNatTopology, StunServerObservation,
    build_custom_relay_config, build_share_ticket, classify_ip_path_kind, classify_stun_topology,
    classify_stun_topology_with_reachability, has_lan_direct_addr, inspect_interface_samples,
    is_cloudflare_no_qad_relay, is_native_global_ipv6, is_tun_fake_ipv4, is_tun_virtual_ip,
    is_tun_virtual_ipv6, is_unusable_direct_ip, net_env::inspect_interface_samples_with_route,
    parse_share_ticket, parse_stun_binding_response, peer_address_to_endpoint_addr,
    probe_proxy_ports_with_timeout, probe_stun_on_socket, rank_global_ipv6_from_samples,
    rank_private_ipv4_from_samples, sanitize_direct_socket_addrs, select_local_display_ip,
    select_local_display_ip_for_remote, smooth_rtt_jitter_ms,
};
use tokio::net::UdpSocket;

/// 固定接口归属，避免默认路由或本机 VPN 影响回归结果。
fn sample(name: &str, ip: impl Into<IpAddr>) -> InterfaceAddrSample {
    InterfaceAddrSample {
        name: name.to_owned(),
        ip: ip.into(),
        is_loopback: false,
    }
}

/// 交换机和网桥的自定义标签可以包含 VPN 名称，宿主地址归属应由接口本身决定。
#[test]
fn host_bridge_can_own_the_only_global_ipv6() {
    let global: Ipv6Addr = "240e:390:abcd::1".parse().expect("global IPv6");
    for name in [
        "vEthernet (External-IPv6)",
        "vEthernet (WireGuard Lab)",
        "bridge0",
        "br0",
        "br-lan",
        "br-mihomo",
    ] {
        let samples = [sample(name, global)];
        let probe = inspect_interface_samples(&samples);
        assert!(probe.has_global_ipv6, "{name}");
        assert!(!probe.tun_detected, "{name}");
        assert_eq!(
            inspect_interface_samples_with_route(&samples, || panic!(
                "unexpected route lookup for {name}"
            )),
            probe
        );
        assert_eq!(
            rank_global_ipv6_from_samples(None, &samples),
            [global],
            "{name}"
        );
    }
}

/// 默认路由只能在同一层级内优先，重复枚举也不能使网桥地址挤占物理地址。
#[test]
fn route_prefers_an_ipv6_within_its_interface_tier() {
    let physical: Ipv6Addr = "240e::1".parse().expect("physical");
    let first: Ipv6Addr = "240e::2".parse().expect("bridge");
    let routed: Ipv6Addr = "240e::3".parse().expect("route");
    for bridge in ["vEthernet (External-IPv6)", "br0"] {
        let samples = [
            sample(bridge, first),
            sample(bridge, routed),
            sample("WLAN", physical),
            sample(bridge, first),
        ];
        assert_eq!(
            rank_global_ipv6_from_samples(Some(routed), &samples),
            [physical, routed, first]
        );
        assert_eq!(
            rank_global_ipv6_from_samples(Some(routed), &samples[..2]),
            [routed, first]
        );
    }
}

/// 仅有 IPv6 的隧道也应显示接口名，路由与网桥别名都不能把它重新变成直连候选。
#[test]
fn tunnel_ipv6_cannot_reenter_through_alias_or_route() {
    for name in [
        "utun4",
        "wg0",
        "Mihomo",
        "aTrustVNIC",
        "CloudflareWARP",
        "cloudflarewarp",
        "Cloudflare WARP",
        "warp",
    ] {
        for address in ["2606:4700::1", "fd42::1", "fdfe:dcba:9876::1"] {
            let route: Ipv6Addr = address.parse().expect("route");
            let samples = [sample(name, route), sample("bridge0", route)];
            for interfaces in [&samples[..1], &samples[..]] {
                let probe = inspect_interface_samples(interfaces);
                assert!(!probe.has_global_ipv6, "{name} {route}");
                assert!(probe.tun_detected, "{name} {route}");
                assert_eq!(probe.tun_interface, Some(format!("{name} ({route})")));
                assert_eq!(
                    inspect_interface_samples_with_route(interfaces, || Some(route)),
                    probe
                );
                assert!(rank_global_ipv6_from_samples(Some(route), interfaces).is_empty());
            }
        }
    }
}

/// WARP 只按完整名称匹配，包含相同单词的用户网桥仍可承载宿主公网地址。
#[test]
fn warp_names_are_not_substring_matches() {
    let global: Ipv6Addr = "2606:4700::1".parse().expect("global");
    assert!(nndesk_transport::is_tun_adapter_name("CloudflareWARP"));
    for name in [
        "WarpSpeed Ethernet",
        "vEthernet (Warp)",
        "br-cloudflarewarp",
    ] {
        let samples = [sample(name, global)];
        let probe = inspect_interface_samples(&samples);
        assert!(probe.has_global_ipv6 && !probe.tun_detected, "{name}");
        assert_eq!(
            rank_global_ipv6_from_samples(Some(global), &samples),
            [global]
        );
    }
}

/// 快缓存每次重采都须补全 IPv4 单栈或 Android 空样本，同时能反映路由消失和切换到 TUN。
#[test]
fn route_fills_missing_ipv6_with_or_without_interface_samples() {
    let samples = [sample("en0", Ipv4Addr::new(192, 168, 1, 10))];
    let global: Ipv6Addr = "240e::1".parse().expect("global");
    let tunnel: Ipv6Addr = "fdfe:dcba:9876::1".parse().expect("tunnel");
    for interfaces in [&samples[..], &[]] {
        let baseline = inspect_interface_samples(interfaces);
        assert!(!baseline.has_global_ipv6);
        let probe = inspect_interface_samples_with_route(interfaces, || Some(global));
        assert!(probe.has_global_ipv6 && !probe.tun_detected);
        assert_eq!(
            inspect_interface_samples_with_route(interfaces, || Some(global)),
            probe
        );
        assert_eq!(
            inspect_interface_samples_with_route(interfaces, || None),
            baseline
        );
        assert_eq!(
            rank_global_ipv6_from_samples(Some(global), interfaces),
            [global]
        );
        let probe = inspect_interface_samples_with_route(interfaces, || Some(tunnel));
        assert!(probe.tun_detected && !probe.has_global_ipv6);
        assert!(rank_global_ipv6_from_samples(Some(tunnel), interfaces).is_empty());
    }
}

/// 验证 `198.18.0.0/15`（Fake-IP）与 `fdfe:dcba:9876::/48`（TUN IPv6）在路径分类、票据清洗与端点拨号转换中被全链路拦截，
/// 彻底根治 `stats.rs` 将 `198.18.0.1` 误判为公网 `DirectWan` 的缺陷。
#[test]
fn fake_ip_and_tun_ipv6_are_filtered_across_stats_discovery_and_tickets() {
    let fake_v4_low = Ipv4Addr::new(198, 18, 0, 1);
    let fake_v4_high = Ipv4Addr::new(198, 19, 255, 254);
    let normal_public_v4 = Ipv4Addr::new(198, 20, 1, 1);
    let tun_v6 = Ipv6Addr::from_str("fdfe:dcba:9876::1").expect("tun v6");
    let global_v6 = Ipv6Addr::from_str("2408:8207:1800::88").expect("global v6");

    assert!(is_tun_fake_ipv4(fake_v4_low));
    assert!(is_tun_fake_ipv4(fake_v4_high));
    assert!(!is_tun_fake_ipv4(normal_public_v4));
    assert!(is_tun_virtual_ipv6(tun_v6));
    assert!(is_tun_virtual_ip(IpAddr::V4(fake_v4_low)));
    assert!(is_tun_virtual_ip(IpAddr::V6(tun_v6)));
    assert!(is_unusable_direct_ip(IpAddr::V4(fake_v4_low)));
    assert!(is_unusable_direct_ip(IpAddr::V6(tun_v6)));
    assert!(is_native_global_ipv6(global_v6));

    // 核心回归断言：198.18.0.1 绝不可再被判为公网 DirectWan，也绝不可被算作合法 LAN 直连候选。
    assert_eq!(
        classify_ip_path_kind(IpAddr::V4(fake_v4_low)),
        TransportPathKind::DirectLan
    );
    assert_eq!(
        classify_ip_path_kind(IpAddr::V4(fake_v4_high)),
        TransportPathKind::DirectLan
    );
    assert_eq!(
        classify_ip_path_kind(IpAddr::V6(tun_v6)),
        TransportPathKind::DirectLan
    );
    assert_eq!(
        classify_ip_path_kind(IpAddr::V4(normal_public_v4)),
        TransportPathKind::DirectWan
    );
    assert!(!has_lan_direct_addr(&[
        "198.18.0.1:9000".to_owned(),
        "[fdfe:dcba:9876::2]:9000".to_owned(),
    ]));
    assert!(has_lan_direct_addr(&["192.168.31.18:9000".to_owned()]));

    // sanitize_direct_socket_addrs：剔除 Fake-IP / TUN IPv6 / 环回，并保证公网 IPv6 > 公网 IPv4 > 物理私网 IPv4。
    let cleaned = sanitize_direct_socket_addrs([
        SocketAddr::from_str("198.18.0.1:7000").expect("sa"),
        SocketAddr::from_str("[fdfe:dcba:9876::1]:7000").expect("sa"),
        SocketAddr::from_str("127.0.0.1:7000").expect("sa"),
        SocketAddr::from_str("192.168.10.5:7000").expect("sa"),
        SocketAddr::from_str("198.20.1.1:7000").expect("sa"),
        SocketAddr::from_str("[2408:8207:1800::88]:7000").expect("sa"),
    ]);
    assert_eq!(
        cleaned,
        vec![
            SocketAddr::from_str("[2408:8207:1800::88]:7000").expect("v6"),
            SocketAddr::from_str("198.20.1.1:7000").expect("wan v4"),
            SocketAddr::from_str("192.168.10.5:7000").expect("lan v4"),
        ]
    );

    // 分享票据与 EndpointAddr 双向清洗 Fake-IP。
    let dummy_id =
        EndpointIdentity::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .expect("valid id");
    let polluted_peer = PeerAddress {
        endpoint_id: dummy_id,
        relay_url: Some("https://relay.nndesk.example./".to_owned()),
        direct_addrs: vec![
            "198.18.0.1:8899".to_owned(),
            "[fdfe:dcba:9876::9]:8899".to_owned(),
            "192.168.50.8:8899".to_owned(),
        ],
    };
    let ticket = build_share_ticket(polluted_peer.clone(), None, None).expect("build ticket");
    let reparsed = parse_share_ticket(&ticket).expect("parse ticket");
    assert_eq!(
        reparsed.address.direct_addrs,
        vec!["192.168.50.8:8899".to_owned()]
    );

    let ep_addr = peer_address_to_endpoint_addr(&polluted_peer, true).expect("endpoint addr");
    let ip_list: Vec<SocketAddr> = ep_addr.ip_addrs().copied().collect();
    assert_eq!(
        ip_list,
        vec![SocketAddr::from_str("192.168.50.8:8899").expect("clean lan")]
    );
    assert!(
        ep_addr
            .addrs
            .iter()
            .any(|a| matches!(a, TransportAddr::Relay(_)))
    );
}

/// 验证 `select_local_display_ip_for_remote` 同子网最长前缀匹配与 `smooth_rtt_jitter_ms` RFC 3550 一阶平滑抖动计算。
#[test]
fn select_local_display_ip_longest_prefix_and_rtt_jitter_smoothing() {
    let local_candidates = vec![
        "127.0.0.1:5000".to_owned(),
        "198.18.0.1:5000".to_owned(),
        "192.168.1.25:5000".to_owned(),
        "192.168.50.42:5000".to_owned(),
        "[240e:390:aaaa::10]:5000".to_owned(),
        "[2408:8207:bbbb::20]:5000".to_owned(),
    ];

    assert_eq!(
        select_local_display_ip_for_remote(
            TransportPathKind::DirectLan,
            &local_candidates,
            Some("192.168.50.199:9000"),
        ),
        Some("192.168.50.42".to_owned())
    );
    assert_eq!(
        select_local_display_ip_for_remote(
            TransportPathKind::DirectWan,
            &local_candidates,
            Some("[2408:8207:bbbb::999]:9000"),
        ),
        Some("2408:8207:bbbb::20".to_owned())
    );
    // 无远端提示时同样严格跳过 127.0.0.1 与 198.18.0.1。
    let fallback = select_local_display_ip(TransportPathKind::DirectLan, &local_candidates)
        .expect("non-fake ip");
    assert_ne!(fallback, "198.18.0.1");
    assert_ne!(fallback, "127.0.0.1");

    // RTT 抖动采样：首帧 prev_rtt=0 时保持 0，随后突发跳变至 52ms 时精准反映波动并按 RFC 3550 平滑收敛。
    let j0 = smooth_rtt_jitter_ms(0.0, 0.0, 20.0);
    assert_eq!(j0, 0.0);
    let j1 = smooth_rtt_jitter_ms(j0, 20.0, 52.0);
    assert!(j1 > 1.5, "spike must increase smoothed jitter: {j1}");
    let j2 = smooth_rtt_jitter_ms(j1, 52.0, 52.0);
    assert!(j2 < j1, "stable samples must decay jitter smoothly");
}

/// 验证 OpenUU 核心准则：macOS 系统 `utun0..3` 仅挂载 `fe80::` Link-Local 时绝不误报为 TUN；
/// 挂载 Fake-IP / 隧道 IPv4 / `fdfe:dcba:9876::/48` 时精准检出，且物理网卡排在所有虚拟网卡之前。
#[test]
fn macos_utun_link_local_never_false_positives_and_physical_nics_rank_first() {
    let macos_clean = vec![
        InterfaceAddrSample {
            name: "en0".to_owned(),
            ip: IpAddr::from_str("192.168.3.15").expect("ip"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "en0".to_owned(),
            ip: IpAddr::from_str("240e:3b0:1234::9").expect("v6"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun0".to_owned(),
            ip: IpAddr::from_str("fe80::1").expect("ll"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun1".to_owned(),
            ip: IpAddr::from_str("fe80::a1b2:c3d4").expect("ll"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun2".to_owned(),
            ip: IpAddr::from_str("fe80::9988").expect("ll"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun3".to_owned(),
            ip: IpAddr::from_str("fe80::7766").expect("ll"),
            is_loopback: false,
        },
    ];
    let clean_env = inspect_interface_samples(&macos_clean);
    assert!(
        !clean_env.tun_detected && clean_env.tun_interface.is_none(),
        "macOS system utun0..3 with only fe80:: must NEVER trigger TUN warning"
    );
    assert!(clean_env.has_global_ipv6);

    let mut clash_active = macos_clean;
    clash_active.push(InterfaceAddrSample {
        name: "utun4".to_owned(),
        ip: IpAddr::from_str("198.18.0.1").expect("fake ip"),
        is_loopback: false,
    });
    let clash_env = inspect_interface_samples(&clash_active);
    assert!(clash_env.tun_detected);
    assert_eq!(
        clash_env.tun_interface.as_deref(),
        Some("utun4 (198.18.0.1)")
    );

    // 即使默认路由探测先命中了 WSL/Docker/Wintun 虚拟私网 IP，物理网卡 en0/WLAN 也必须排在最前面。
    let mixed_nics = vec![
        InterfaceAddrSample {
            name: "vEthernet (WSL)".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(172, 24, 16, 1)),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "docker0".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1)),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "Mihomo".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "WLAN".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(192, 168, 31, 88)),
            is_loopback: false,
        },
    ];
    let ranked = rank_private_ipv4_from_samples(
        &[Ipv4Addr::new(198, 18, 0, 1), Ipv4Addr::new(172, 24, 16, 1)],
        &mixed_nics,
    );
    assert_eq!(
        ranked.first().copied(),
        Some(Ipv4Addr::new(192, 168, 31, 88))
    );
    assert!(!ranked.contains(&Ipv4Addr::new(198, 18, 0, 1)));
}

/// 验证本地代理端口 8ms 快检与 Cloudflare 无 UDP 7842 QAD 中继自动关闭 QUIC QAD 配置。
#[test]
fn fast_local_proxy_probe_and_cloudflare_no_qad_relay_detection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral proxy mock");
    let port = listener.local_addr().expect("local addr").port();
    let hit = probe_proxy_ports_with_timeout(
        Ipv4Addr::LOCALHOST,
        &[(port, "MockClash")],
        Duration::from_millis(8),
    );
    assert_eq!(hit, Some(format!("MockClash (127.0.0.1:{port})")));
    drop(listener);

    let cf_worker = RelayUrl::from_str("https://nndesk-relay.team.workers.dev/").expect("url");
    let cf_tunnel = RelayUrl::from_str("https://demo-relay.trycloudflare.com/").expect("url");
    let custom_domain = RelayUrl::from_str("https://relay.mycompany.cn/").expect("url");

    assert!(is_cloudflare_no_qad_relay(&cf_worker, None, false));
    assert!(is_cloudflare_no_qad_relay(&cf_tunnel, None, false));
    assert!(!is_cloudflare_no_qad_relay(
        &custom_domain,
        Some("nginx"),
        false
    ));
    assert!(is_cloudflare_no_qad_relay(
        &custom_domain,
        Some("cloudflare"),
        false
    ));
    assert!(is_cloudflare_no_qad_relay(&custom_domain, None, true));

    // Cloudflare 域名在默认 CustomRelayHint 下必须自动禁用 QAD（quic = None）。
    let cf_cfg = build_custom_relay_config(cf_tunnel, &CustomRelayHint::default(), false);
    assert!(
        cf_cfg.quic.is_none(),
        "Cloudflare tunnel relay must disable UDP 7842 QAD automatically"
    );
    let self_hosted_cfg =
        build_custom_relay_config(custom_domain, &CustomRelayHint::default(), false);
    assert!(
        self_hosted_cfg.quic.is_some(),
        "direct self-hosted HTTPS relay keeps QAD enabled by default"
    );
}

/// 构造一条带标准 RFC 5389 `XOR-MAPPED-ADDRESS` 的 STUN Binding Success Response 报文。
fn encode_mock_stun_xor_response(tx_id: [u8; 12], mapped: SocketAddrV4) -> Vec<u8> {
    let cookie: u32 = 0x2112_A442;
    let cookie_bytes = cookie.to_be_bytes();
    let xport = mapped.port() ^ ((cookie >> 16) as u16);
    let oct = mapped.ip().octets();
    let xip = [
        oct[0] ^ cookie_bytes[0],
        oct[1] ^ cookie_bytes[1],
        oct[2] ^ cookie_bytes[2],
        oct[3] ^ cookie_bytes[3],
    ];
    let mut pkt = Vec::with_capacity(32);
    pkt.extend_from_slice(&0x0101_u16.to_be_bytes());
    pkt.extend_from_slice(&12_u16.to_be_bytes());
    pkt.extend_from_slice(&cookie_bytes);
    pkt.extend_from_slice(&tx_id);
    pkt.extend_from_slice(&0x0020_u16.to_be_bytes());
    pkt.extend_from_slice(&8_u16.to_be_bytes());
    pkt.extend_from_slice(&[0x00, 0x01]);
    pkt.extend_from_slice(&xport.to_be_bytes());
    pkt.extend_from_slice(&xip);
    pkt
}

/// 验证四服异源 STUN 拓扑判定矩阵（分流代理容忍 `Cone`、同 IP 异端口 `Symmetric`、同源去重、`UdpBlocked`）
/// 以及 `probe_stun_on_socket` 零 `drop`/零重绑原位探测引擎。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_server_stun_classifies_cone_symmetric_udp_blocked_without_rebinding_socket() {
    let tx = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let sample_pkt = encode_mock_stun_xor_response(
        tx,
        SocketAddrV4::new(Ipv4Addr::new(114, 114, 114, 1), 54321),
    );
    assert_eq!(
        parse_stun_binding_response(&sample_pkt, &tx),
        Some(SocketAddr::from_str("114.114.114.1:54321").expect("sa"))
    );

    // 1a) 两台一致 + 一台矛盾：V3 严禁误报 Cone/EndpointIndependent，但保留 preferred_egress 共识。
    let contradicted_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("120.92.2.2").expect("s2"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("104.18.3.3").expect("s4"),
            mapped_addr: SocketAddr::from_str("45.76.1.9:60001").expect("proxy"),
        },
    ];
    let contradicted = classify_stun_topology(41200, &contradicted_obs);
    assert_eq!(contradicted.topology, StunNatTopology::Unknown);
    assert_eq!(
        NatTopologyKind::from(contradicted.topology),
        NatTopologyKind::Unknown
    );
    assert!(!contradicted.confirmed_cone);
    assert_eq!(
        contradicted.external_addr,
        Some(SocketAddr::from_str("221.216.10.5:41234").expect("ext"))
    );
    assert!(contradicted.v3_evidence.preferred_egress.is_some());

    // 1b) 三台异源零矛盾一致 -> Cone!
    let cone_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("120.92.2.2").expect("s2"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("104.18.3.3").expect("s4"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
    ];
    let cone = classify_stun_topology(41200, &cone_obs);
    assert_eq!(cone.topology, StunNatTopology::Cone);
    assert_eq!(NatTopologyKind::from(cone.topology), NatTopologyKind::Cone);
    assert!(cone.confirmed_cone);
    assert_eq!(
        cone.external_addr,
        Some(SocketAddr::from_str("221.216.10.5:41234").expect("ext"))
    );

    // 2) 同一公网出口 IP 出现两个不同端口 -> Symmetric，且绝不产出可注入的锥形候选。
    let sym_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m1"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("120.92.2.2").expect("s2"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41235").expect("m2"),
        },
    ];
    let sym = classify_stun_topology(41200, &sym_obs);
    assert_eq!(sym.topology, StunNatTopology::Symmetric);
    assert!(sym.to_cone_probe_result().is_none());

    // 3) 同一 server_ip 重复两包不可伪造 confirmed_cone；
    //    Fake-IP 回包、零发包或离线（公网 TCP 不可达）严禁误报 UdpBlocked，必须返回 Unknown；
    //    仅当真实向公网发出 STUN 包全超时且公网 TCP 证实可达时才判 UdpBlocked。
    let dup_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("same"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:55555").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("same"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:55555").expect("m"),
        },
    ];
    assert!(!classify_stun_topology(40000, &dup_obs).confirmed_cone);
    let fake_only = vec![StunServerObservation {
        server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
        mapped_addr: SocketAddr::from_str("198.18.0.1:50000").expect("fake"),
    }];
    assert_eq!(
        classify_stun_topology(40000, &fake_only).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology(40000, &[]).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &[], 0, true).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &[], 3, false).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &fake_only, 3, true).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &[], 3, true).topology,
        StunNatTopology::UdpBlocked
    );

    // 4) 存活套接字原位探测（无 drop 再 bind）：端口在探测前后严格保持同一 fd/local_port；
    //    目标为 Fake-IP 或非公网静默地址（无真实公网发包）时返回 Unknown，彻底消除离线/沙箱红点误报。
    let dead_srv = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind silent stun");
    let dead_addr = dead_srv.local_addr().expect("dead addr").to_string();
    let client_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
    let port_before = client_sock.local_addr().expect("addr").port();
    let fake_target_probe = probe_stun_on_socket(&client_sock, &["198.18.0.1:3478"]).await;
    assert_eq!(fake_target_probe.topology, StunNatTopology::Unknown);
    let loopback_probe = probe_stun_on_socket(&client_sock, &[dead_addr.as_str()]).await;
    let port_after = client_sock.local_addr().expect("addr").port();
    assert_eq!(port_before, port_after);
    assert_eq!(loopback_probe.local_port, port_before);
    assert_eq!(loopback_probe.topology, StunNatTopology::Unknown);
}
