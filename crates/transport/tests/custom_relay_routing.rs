//! Wave 3 回归测试：验证纯 HTTP 自建中继（无 UDP 7842 QAD）下本机寻址/票据 `relay_url` 回填（Bug 1A）
//! 与裸 `EndpointId` / 缺省中继目标在 `RelayPolicy::Custom` 下自动补全拨号中继路由（Bug 1B）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::Watcher as _;
use nndesk_application::ports::transport::{PeerAddress, RelayPolicy, TransportEndpoint};
use nndesk_domain::DeviceOs;
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, RelayConnectionSnapshot,
    build_peer_address_from_endpoint, build_share_ticket, diagnose_connect_failure,
    parse_share_ticket, peer_address_to_endpoint_addr, resolve_effective_dial_target,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// 验证在未开放 UDP 7842 QUIC QAD 的纯 HTTP 自建中继场景下：
/// 1) 冷启动尚无 `home_relay_status` 时，`IrohTransportEndpoint::local_peer_address` 与 `nnd1:` 分享票据立即回填自定义 `relay_url`；
/// 2) 纯 HTTP 探测选中候选 Home Relay（无 UDP QAD）后，`build_peer_address_from_endpoint` 直接从 `home_relay_status` 提取该 URL；
/// 3) 热切换与切回 `RelayPolicy::Disabled` 后状态严格同步且不残留中继地址。
#[tokio::test]
async fn local_peer_address_and_share_ticket_populate_custom_http_relay_without_qad()
-> Result<(), Box<dyn std::error::Error>> {
    let custom_policy = RelayPolicy::Custom(vec![
        "http://127.0.0.1:3340".to_owned(),
        "http://127.0.0.1:3341".to_owned(),
    ]);
    let config = EndpointConfig::loopback().with_relay_policy(custom_policy);
    let ep = IrohTransportEndpoint::bind(config).await?;

    // 确认冷启动无 UDP QAD 响应时底层 `endpoint.addr().relay_urls()` 为空（复现生产 Bug 1A 根因前提）。
    let raw_ep = ep.current_endpoint()?;
    assert!(
        raw_ep.addr().relay_urls().next().is_none(),
        "无 UDP QAD 响应时 endpoint.addr().relay_urls() 为空"
    );

    // `IrohTransportEndpoint::local_peer_address` 返回的本机寻址与导出的 `nnd1:` 票据均携带首个自定义中继 URL。
    let local_addr = ep.local_peer_address()?;
    assert_eq!(
        local_addr.relay_url.as_deref(),
        Some("http://127.0.0.1:3340/")
    );
    let ticket = build_share_ticket(
        local_addr,
        Some("Server-Host".to_owned()),
        Some(DeviceOs::Windows),
    )?;
    let decoded = parse_share_ticket(&ticket)?;
    assert_eq!(
        decoded.address.relay_url.as_deref(),
        Some("http://127.0.0.1:3340/")
    );

    // 启动纯 TCP HTTP `/ping` 响应器（零 UDP QAD），验证一旦 `home_relay_status` 出现条目，
    // `build_peer_address_from_endpoint` 也能直接提取出该 HTTP 中继 URL。
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let expected_http_relay = format!("http://{http_addr}/");
    let http_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = http_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                if tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf))
                    .await
                    .is_ok()
                {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            });
        }
    });

    ep.apply_relay_policy(RelayPolicy::Custom(vec![format!("http://{http_addr}")]))
        .await?;
    let swapped_raw = ep.current_endpoint()?;
    let probe_deadline = Instant::now() + Duration::from_millis(800);
    while swapped_raw.home_relay_status().get().is_empty() && Instant::now() < probe_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if !swapped_raw.home_relay_status().get().is_empty() {
        let from_raw = build_peer_address_from_endpoint(&swapped_raw)?;
        assert_eq!(
            from_raw.relay_url.as_deref(),
            Some(expected_http_relay.as_str())
        );
    }
    assert_eq!(
        ep.local_peer_address()?.relay_url.as_deref(),
        Some(expected_http_relay.as_str())
    );

    // 热切换至另一自建 HTTP 中继后，`local_peer_address` 立即同步更新为新中继 URL。
    ep.apply_relay_policy(RelayPolicy::Custom(vec![
        "http://10.20.30.40:7788".to_owned(),
    ]))
    .await?;
    assert_eq!(
        ep.local_peer_address()?.relay_url.as_deref(),
        Some("http://10.20.30.40:7788/")
    );

    // 热切换回 `Disabled` 后，`local_peer_address` 必须清空 `relay_url`。
    ep.apply_relay_policy(RelayPolicy::Disabled).await?;
    assert_eq!(ep.local_peer_address()?.relay_url, None);

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    http_task.abort();
    Ok(())
}

/// 验证 `resolve_effective_dial_target` 在三态 `RelayPolicy` 下的目标中继补全与显式地址保留语义。
#[tokio::test]
async fn resolve_effective_dial_target_handles_custom_default_and_disabled_policies()
-> Result<(), Box<dyn std::error::Error>> {
    let ep =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key([11u8; 32])).await?;
    let peer_id = ep.local_endpoint_id();
    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;

    let bare_target = PeerAddress::from_endpoint(peer_id);
    let custom_policy = RelayPolicy::Custom(vec![
        "http://192.168.50.10:3340, http://192.168.50.11:3340".to_owned(),
    ]);

    // 1. Custom + `relay_url: None` -> 自动补全首个合法自定义中继并注入 `EndpointAddr`。
    let (eff_none, allow_custom) = resolve_effective_dial_target(&bare_target, &custom_policy)?;
    assert!(allow_custom);
    assert_eq!(
        eff_none.relay_url.as_deref(),
        Some("http://192.168.50.10:3340/")
    );
    let iroh_addr = peer_address_to_endpoint_addr(&eff_none, allow_custom)?;
    assert_eq!(
        iroh_addr
            .relay_urls()
            .next()
            .map(ToString::to_string)
            .as_deref(),
        Some("http://192.168.50.10:3340/")
    );

    // 2. Custom + 空白字符串 `relay_url` -> 视同缺失并自动补全。
    let mut blank_target = bare_target.clone();
    blank_target.relay_url = Some("   ".to_owned());
    let (eff_blank, _) = resolve_effective_dial_target(&blank_target, &custom_policy)?;
    assert_eq!(
        eff_blank.relay_url.as_deref(),
        Some("http://192.168.50.10:3340/")
    );

    // 3. Custom + 目标已显式附带另一中继 URL -> 严格保留目标显式地址不覆盖。
    let mut explicit_target = bare_target.clone();
    explicit_target.relay_url = Some("http://explicit.relay.local:9000/".to_owned());
    let (eff_explicit, _) = resolve_effective_dial_target(&explicit_target, &custom_policy)?;
    assert_eq!(
        eff_explicit.relay_url.as_deref(),
        Some("http://explicit.relay.local:9000/")
    );

    // 4. 默认自建服务器策略 + `relay_url: None` -> 自动补全默认服务器中继地址，且允许中继。
    let (eff_default, allow_default) =
        resolve_effective_dial_target(&bare_target, &RelayPolicy::default())?;
    assert!(allow_default);
    assert_eq!(
        eff_default.relay_url.as_deref(),
        Some("http://zeliu.goip.de:21116/")
    );

    // 5. Disabled -> `allow_relay == false`，转换出的 `EndpointAddr` 不包含任何中继。
    let (eff_disabled, allow_disabled) =
        resolve_effective_dial_target(&explicit_target, &RelayPolicy::Disabled)?;
    assert!(!allow_disabled);
    let disabled_addr = peer_address_to_endpoint_addr(&eff_disabled, allow_disabled)?;
    assert!(disabled_addr.relay_urls().next().is_none());

    // 6. 配合 `diagnose_connect_failure`：补全后的目标在自定义中继已连通时不再误报“目标未附带中继地址”。
    let relay_snap = RelayConnectionSnapshot {
        connected: true,
        home_relay_url: Some("http://192.168.50.10:3340/".to_owned()),
        last_error: None,
        observed_public_addrs: 0,
    };
    let diag = diagnose_connect_failure(&custom_policy, &eff_none, &relay_snap, true, None);
    assert!(!diag.contains("目标未附带中继地址"), "实际诊断文本：{diag}");
    assert!(diag.contains("192.168.50.10:3340"), "实际诊断文本：{diag}");

    Ok(())
}

/// 验证 `IrohTransportEndpoint::connect_peer` 在 `RelayPolicy::Custom` 下拨打裸 `EndpointId`（无直连 IP、无 `relay_url`）时，
/// 不会因 `presets::Minimal` 无 Pkarr DNS 而以无寻址信息秒败，而是真实向本机自建 HTTP 中继端口发起 TCP 连接。
#[tokio::test]
async fn connect_peer_routes_bare_endpoint_id_over_custom_http_relay_listener()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let listen_addr = listener.local_addr()?;
    let accepted_connections = Arc::new(AtomicUsize::new(0));
    let accepted_clone = Arc::clone(&accepted_connections);

    let accept_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted_clone.fetch_add(1, Ordering::AcqRel);
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                let _ =
                    tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf)).await;
            });
        }
    });

    let remote_stub =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key([22u8; 32])).await?;
    let remote_id = remote_stub.local_endpoint_id();
    remote_stub
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;

    let relay_url = format!("http://{listen_addr}");
    let viewer_ep = IrohTransportEndpoint::bind(
        EndpointConfig::loopback().with_relay_policy(RelayPolicy::Custom(vec![relay_url])),
    )
    .await?;

    // 构造完全不含直连地址且 `relay_url: None` 的裸目标（模拟仅保存了 EndpointId 的历史受信任设备或旧票据）。
    let bare_target = parse_share_ticket(remote_id.as_str())?.address;
    assert!(bare_target.direct_addrs.is_empty());
    assert!(bare_target.relay_url.is_none());

    let err = match viewer_ep
        .connect_peer(bare_target, Instant::now() + Duration::from_millis(450))
        .await
    {
        Ok(_) => return Err("对端已离线且伪监听器非真实中继，不应建链成功".into()),
        Err(err) => err,
    };
    let err_msg = err.to_string();
    assert!(
        !err_msg.contains("No addressing information"),
        "不应因 EndpointAddr 缺少 relay_url 触发 No addressing information：{err_msg}"
    );
    assert!(
        !err_msg.contains("目标未附带中继地址"),
        "不应误报目标未附带中继地址：{err_msg}"
    );
    assert!(
        accepted_connections.load(Ordering::Acquire) >= 1,
        "应当向自定义 HTTP 中继监听端口发起真实 TCP 连接"
    );

    viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    accept_task.abort();
    Ok(())
}
