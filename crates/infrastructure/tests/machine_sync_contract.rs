//! 新机器同步协议契约与主板指纹回退纯函数测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    MACHINE_FINGERPRINT_FALLBACK_WARNING,
    cloud::server_client::{
        MachinesListResponse, ReportEndpointRequest, ReportMachineRequest, ResolveAliasResponse,
        encode_path_segment,
    },
    resolve_machine_identity,
};

#[test]
fn smbios_fingerprint_wins_and_normalizes_case() {
    let id = resolve_machine_identity(Some("  AB12CD ".to_owned()), "ep-ignored");
    assert!(id.smbios_ok);
    assert_eq!(id.fingerprint, "ab12cd");
}

#[test]
fn missing_empty_or_all_zero_smbios_falls_back_to_endpoint() {
    for raw in [
        None,
        Some(String::new()),
        Some("   ".to_owned()),
        Some("00000000".to_owned()),
    ] {
        let id = resolve_machine_identity(raw, "ABC123");
        assert!(!id.smbios_ok);
        assert_eq!(id.fingerprint, "ep:abc123");
    }
    assert_eq!(
        MACHINE_FINGERPRINT_FALLBACK_WARNING,
        "主板指纹读取失败，删配置后将视为新机"
    );
}

#[test]
fn report_and_endpoint_requests_match_contract_shape() {
    let report = serde_json::to_value(ReportMachineRequest {
        fingerprint: "fp-1".to_owned(),
        endpoint_id: "ep-1".to_owned(),
        name: "PC".to_owned(),
        os: "windows".to_owned(),
        relay_url: None,
        direct_addrs: vec!["192.168.1.2:5000".to_owned()],
        latency_ms: Some(12),
    })
    .expect("serialize report");
    assert_eq!(report["fingerprint"], "fp-1");
    assert_eq!(report["direct_addrs"][0], "192.168.1.2:5000");
    assert_eq!(report["latency_ms"], 12);
    assert!(report.get("alias").is_none() && report.get("favorite").is_none());

    let endpoint = serde_json::to_value(ReportEndpointRequest {
        fingerprint: "ep:abc".to_owned(),
        endpoint_id: "abc".to_owned(),
        relay_url: Some("https://relay.example.com".to_owned()),
        direct_addrs: Vec::new(),
    })
    .expect("serialize endpoint");
    assert_eq!(endpoint["fingerprint"], "ep:abc");
    assert!(endpoint.get("name").is_none() && endpoint.get("os").is_none());
}

#[test]
fn machine_and_list_responses_parse_contract_fields() {
    let list: MachinesListResponse = serde_json::from_value(serde_json::json!({
        "machines": [{
            "fingerprint": "fp-1", "endpoint_id": "ep-1", "name": "PC",
            "os": "windows", "alias": "myid1", "favorite": true,
            "wol_mac": "AA:BB:CC:DD:EE:FF", "wol_broadcast": "192.168.1.255",
            "relay_url": null, "direct_addrs": ["10.0.0.2:5000"],
            "latency_ms": 9, "last_seen_at": "2026-12-23T00:00:00Z",
            "online": true
        }],
        "trusted_endpoint_ids": ["ep-ctrl"]
    }))
    .expect("parse machines list");
    assert_eq!(list.machines[0].alias.as_deref(), Some("myid1"));
    assert_eq!(list.machines[0].latency_ms, Some(9));
    assert_eq!(list.trusted_endpoint_ids, vec!["ep-ctrl".to_owned()]);

    let resolved: ResolveAliasResponse = serde_json::from_value(serde_json::json!({
        "alias": "myid1", "endpoint_id": "ep-1", "name": "PC", "os": "windows",
        "relay_url": null, "direct_addrs": ["10.0.0.2:5000"],
        "online": true, "last_seen_at": "2026-12-23T00:00:00Z"
    }))
    .expect("parse resolve");
    assert_eq!(resolved.direct_addrs, vec!["10.0.0.2:5000".to_owned()]);
}

#[test]
fn path_segment_encoding_escapes_fallback_fingerprint_colon() {
    assert_eq!(encode_path_segment("ep:abc/123"), "ep%3Aabc%2F123");
    assert_eq!(encode_path_segment("fp-1_ok.~"), "fp-1_ok.~");
}
