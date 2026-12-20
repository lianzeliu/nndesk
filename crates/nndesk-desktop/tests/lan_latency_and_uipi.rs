//! 局域网直连寻址优先合并、内网低延迟 RTT 权威采样与私网直连判定回归测试。
//!
//! @author kongweiguang

use nndesk_application::ports::transport::PeerAddress;
use nndesk_desktop::{
    shared_peer::enrich_peer_address_with_hints,
    viewer_pumps::{resolve_measured_rtt_ms, update_telemetry_ewma_ms},
};
use nndesk_domain::EndpointIdentity;
use nndesk_transport::has_lan_direct_addr;

/// 生成符合 Ed25519 公钥十六进制格式的确定性测试节点标识。
fn sample_endpoint() -> EndpointIdentity {
    EndpointIdentity::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        .expect("valid sample endpoint id")
}

#[test]
fn enrich_peer_address_prioritizes_lan_addrs_over_cloud_and_stale_addrs() {
    let ep = sample_endpoint();
    // 场景：目标已有旧公网/历史地址，云端提示带新局域网地址，私网必须置顶去重。
    let mut target = PeerAddress {
        endpoint_id: ep.clone(),
        direct_addrs: vec![
            "203.0.113.10:51820".to_owned(),
            "192.168.1.20:40001".to_owned(),
        ],
        relay_url: None,
    };
    let cloud_hint = PeerAddress {
        endpoint_id: ep,
        direct_addrs: vec![
            "192.168.1.20:54321".to_owned(),
            "192.168.1.20:40001".to_owned(),
            "203.0.113.10:51820".to_owned(),
            "198.51.100.8:51821".to_owned(),
        ],
        relay_url: Some("https://relay.example.com/".to_owned()),
    };

    enrich_peer_address_with_hints(&mut target, Some(&cloud_hint));

    assert_eq!(
        target.direct_addrs,
        vec![
            "192.168.1.20:40001".to_owned(),
            "192.168.1.20:54321".to_owned(),
            "203.0.113.10:51820".to_owned(),
            "198.51.100.8:51821".to_owned(),
        ]
    );
    assert_eq!(
        target.relay_url.as_deref(),
        Some("https://relay.example.com/")
    );

    // 场景 2：云端/历史地址中混排的私网 LAN 地址也必须排在公网 IP 之前。
    let mut mixed_target = PeerAddress {
        endpoint_id: sample_endpoint(),
        direct_addrs: vec!["203.0.113.10:51820".to_owned()],
        relay_url: None,
    };
    let mixed_cloud = PeerAddress {
        endpoint_id: sample_endpoint(),
        direct_addrs: vec![
            "198.51.100.8:51821".to_owned(),
            "192.168.50.18:51821".to_owned(),
        ],
        relay_url: Some("https://relay.example.com/".to_owned()),
    };
    enrich_peer_address_with_hints(&mut mixed_target, Some(&mixed_cloud));
    assert_eq!(
        mixed_target.direct_addrs,
        vec![
            "192.168.50.18:51821".to_owned(),
            "203.0.113.10:51820".to_owned(),
            "198.51.100.8:51821".to_owned(),
        ]
    );
}

#[test]
fn resolve_measured_rtt_ms_prefers_authoritative_quic_srtt_over_stale_ping_spike() {
    // 局域网 QUIC SRTT = 2ms，应用层历史/排队 Ping = 82ms：必须显示真实的 2ms 而非被拉高到 82ms。
    assert_eq!(resolve_measured_rtt_ms(2, 82), 2);
    // 传输层尚未就绪（0ms）时正确回退应用层 Ping 测得延迟。
    assert_eq!(resolve_measured_rtt_ms(0, 14), 14);
    assert_eq!(resolve_measured_rtt_ms(0, 0), 0);
}

#[test]
fn has_lan_direct_addr_accurately_distinguishes_private_and_public_candidates() {
    assert!(has_lan_direct_addr(&["192.168.10.8:4433".to_owned()]));
    assert!(has_lan_direct_addr(&["10.0.0.5:4433".to_owned()]));
    assert!(has_lan_direct_addr(&["127.0.0.1:4433".to_owned()]));
    assert!(has_lan_direct_addr(&[
        "203.0.113.1:4433".to_owned(),
        "172.16.0.12:4433".to_owned()
    ]));
    assert!(!has_lan_direct_addr(&["203.0.113.1:4433".to_owned()]));
    assert!(!has_lan_direct_addr(&["not-a-socket-addr".to_owned()]));
    assert!(!has_lan_direct_addr(&[]));
}

/// 回归测试：编解码耗时 EWMA（alpha = 0.25）平滑单次 IDR 尖峰并在静屏无新帧期间冻结历史值，
/// 防止 `frm.` 在静屏期长时间钉红。
#[test]
fn telemetry_ewma_damps_single_idr_spike_and_holds_during_idle() {
    let mut ewma = None;
    assert!((update_telemetry_ewma_ms(&mut ewma, 4.0, true) - 4.0).abs() < 1e-4);
    assert!((update_telemetry_ewma_ms(&mut ewma, 4.0, true) - 4.0).abs() < 1e-4);

    let after_spike = update_telemetry_ewma_ms(&mut ewma, 28.0, true);
    assert!((after_spike - 10.0).abs() < 1e-4);

    assert!((update_telemetry_ewma_ms(&mut ewma, 28.0, false) - 10.0).abs() < 1e-4);
    assert!((update_telemetry_ewma_ms(&mut ewma, 28.0, false) - 10.0).abs() < 1e-4);

    let recovered = update_telemetry_ewma_ms(&mut ewma, 4.0, true);
    assert!((recovered - 8.5).abs() < 1e-4);
}
