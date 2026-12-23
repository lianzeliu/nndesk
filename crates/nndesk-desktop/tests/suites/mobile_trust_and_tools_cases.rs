//! 同账号移动端免密信任白名单、零污染隔离、吊销回收与免视频轻量工具通道测试用例集。
//!
//! @author kongweiguang

use super::*;

#[test]
fn machines_list_contract_and_trusted_ids() {
    // 新协议：机器列表只含被控机器，免密信任只认 trusted_endpoint_ids，
    // 机器行本身（哪怕 os=android）绝不自动变信任。
    let parsed: MachinesListResponse = serde_json::from_value(json!({
        "machines": [{
            "fingerprint": "fp-legacy-pc",
            "endpoint_id": "pc000000000000000000000000000001",
            "name": "Legacy-PC",
            "os": "windows",
            "alias": null,
            "favorite": false,
            "wol_mac": null,
            "wol_broadcast": null,
            "relay_url": null,
            "direct_addrs": [],
            "latency_ms": null,
            "last_seen_at": "2026-12-05T00:00:00Z",
            "online": true
        }],
        "trusted_endpoint_ids": ["and00000000000000000000000000002"]
    }))
    .expect("machines list must deserialize");
    assert_eq!(parsed.machines.len(), 1);
    assert_eq!(parsed.machines[0].fingerprint, "fp-legacy-pc");
    assert_eq!(
        parsed.trusted_endpoint_ids,
        vec!["and00000000000000000000000000002".to_owned()]
    );

    let machine: MachineView = serde_json::from_value(json!({
        "fingerprint": "fp-pixel",
        "endpoint_id": "and00000000000000000000000000002",
        "name": "Pixel 8",
        "os": "android",
        "favorite": false,
        "wol_mac": null,
        "wol_broadcast": null,
        "relay_url": null,
        "direct_addrs": [],
        "last_seen_at": "2026-12-05T00:00:00Z",
        "online": true
    }))
    .expect("machine view");
    assert_eq!(machine.fingerprint, "fp-pixel");

    let me: ServerMeResponse = serde_json::from_value(json!({
        "id": "u-1",
        "username": "alice",
        "device_count": 2
    }))
    .expect("me response");
    assert_eq!(me.device_count, 2);
}

#[test]
fn mobile_controller_pinless_trust_hygiene_prehandshake_and_revocation() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let (server_url, server_state, server_task) = tokio_rt.block_on(spawn_v2_mock_server());

    let host_dir = TempDir::new().expect("host_dir");
    let layout = DataDirLayout::from_root(host_dir.path()).expect("layout");
    let host_rt = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout,
            true,
        ))
        .expect("start desktop runtime");
    let bridge = host_rt.ui_bridge();

    // 1. 桌面端先注册登录（此时尚无任何手机设备注册）
    let snap = bridge
        .register_account(&server_url, "alice", "StrongPass!2026")
        .expect("register alice");
    assert!(snap.signed_in);

    // 绑定两台纯主控模拟手机端点（accept_incoming = false）
    let (mobile_a, mobile_b) = tokio_rt.block_on(async {
        let mut cfg_a = EndpointConfig::loopback();
        cfg_a.accept_incoming = false;
        let mut cfg_b = EndpointConfig::loopback();
        cfg_b.accept_incoming = false;
        (
            IrohTransportEndpoint::bind(cfg_a).await.expect("mobile_a"),
            IrohTransportEndpoint::bind(cfg_b).await.expect("mobile_b"),
        )
    });
    let ep_mobile_a = mobile_a.local_endpoint_id();
    let ep_mobile_b = mobile_b.local_endpoint_id();
    let host_addr = host_rt.endpoint.local_peer_address().expect("host addr");

    // 2. 手机 A 注册为 android/controller，桌面端执行同步：验证进入 trusted_peers 且绝不污染 SQLite 设备簿
    {
        let mut guard = server_state.lock().unwrap_or_else(|p| p.into_inner());
        guard.devices.insert(
            ep_mobile_a.as_str().to_owned(),
            MockStoredDevice {
                view: json!({
                    "endpoint_id": ep_mobile_a.as_str(),
                    "name": "Pixel 8 Pro",
                    "os": "android",
                    "role": "controller",
                    "favorite": false,
                    "wol_mac": null,
                    "wol_broadcast": null,
                    "relay_url": null,
                    "direct_addrs": [],
                    "last_seen_at": "2026-12-05T00:00:00Z",
                    "online": true
                }),
                role: "controller".to_owned(),
            },
        );
    }
    let synced_hosts = bridge.sync_account_devices().expect("sync with mobile_a");
    assert_eq!(synced_hosts, 1, "仅桌面主机计入受控设备数");
    assert_eq!(
        host_rt.account_sync.trusted_endpoints(),
        vec![ep_mobile_a.clone()]
    );
    assert!(
        host_rt
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|tp| tp.peer_endpoint == ep_mobile_a && !tp.revoked),
        "trusted_endpoint_ids 必须自动注入被控端 AccessPolicy.trusted_peers"
    );
    let sqlite_devices = tokio_rt
        .block_on(host_rt.device_repo.list_devices())
        .expect("list sqlite devices");
    assert!(
        sqlite_devices.is_empty() && bridge.devices().is_empty(),
        "移动端 controller 严禁污染桌面端 SqliteDeviceRepository 或 UI 设备列表"
    );

    // 3. 手机 B 在桌面端两个 30s 心跳之间刚完成登录注册，不点手动同步直接发起免 PIN 连接：验证入站预检钩子秒级放行！
    std::thread::sleep(Duration::from_millis(350));
    {
        let mut guard = server_state.lock().unwrap_or_else(|p| p.into_inner());
        guard.devices.insert(
            ep_mobile_b.as_str().to_owned(),
            MockStoredDevice {
                view: json!({
                    "endpoint_id": ep_mobile_b.as_str(),
                    "name": "iPad Pro",
                    "os": "ios",
                    "role": "controller",
                    "favorite": false,
                    "wol_mac": null,
                    "wol_broadcast": null,
                    "relay_url": null,
                    "direct_addrs": [],
                    "last_seen_at": "2026-12-05T00:00:00Z",
                    "online": true
                }),
                role: "controller".to_owned(),
            },
        );
    }
    tokio_rt.block_on(async {
        let light_b = connect_mobile_lightweight(&mobile_b, host_addr.clone(), "iPad Pro")
            .await
            .expect("mobile_b pre-handshake on-demand trust refresh must succeed pinlessly");
        assert!(
            bridge.incoming_controllers().is_empty(),
            "免视频轻量连接不得误触发『本机被控中』横幅"
        );
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = light_b.close("done", sd.as_instant()).await;
    });

    // 4. 手机退出登录（服务端 DELETE 移除手机 A 与手机 B），验证信任白名单立即撤销且拒绝再次免密握手
    {
        let mut guard = server_state.lock().unwrap_or_else(|p| p.into_inner());
        guard.devices.remove(ep_mobile_a.as_str());
        guard.devices.remove(ep_mobile_b.as_str());
    }
    bridge
        .sync_account_devices()
        .expect("sync after mobile logout");
    assert!(host_rt.account_sync.trusted_endpoints().is_empty());
    assert!(
        !host_rt
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(
                |tp| (tp.peer_endpoint == ep_mobile_a || tp.peer_endpoint == ep_mobile_b)
                    && !tp.revoked
            ),
        "手机端注销解绑后下次同步必须从 trusted_peers 彻底移除该节点"
    );

    tokio_rt.block_on(async {
        let err = match connect_mobile_lightweight(&mobile_a, host_addr, "Pixel 8 Pro").await {
            Ok(_) => panic!("已注销吊销的手机节点必须被拒绝免密握手"),
            Err(err) => err,
        };
        assert!(
            matches!(err, AppError::AuthFailed(_)),
            "预期返回 AuthFailed，实际为：{err:?}"
        );

        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = mobile_a.shutdown(sd.as_instant()).await;
        let _ = mobile_b.shutdown(sd.as_instant()).await;
        host_rt.shutdown(sd).await.expect("shutdown host_rt");
    });
    server_task.abort();
}

/// 零副作用桩控制器：轻量工具会话的系统控制端口，绝不在宿主机真实弹窗。
struct MockSystemControlPort;

impl HostPowerControlPort for MockSystemControlPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    fn execute_power_action(
        &self,
        _action: nndesk_application::RemotePowerAction,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_mode(&self, _mode: PrivacyScreenMode) -> Result<(), AppError> {
        Ok(())
    }
}

#[tokio::test]
async fn lightweight_mobile_http_half_close_port_forward() {
    let temp = TempDir::new().expect("temp");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("host_ep"),
    );
    let mut mobile_cfg = EndpointConfig::loopback();
    mobile_cfg.accept_incoming = false;
    let mobile_ep = Arc::new(
        IrohTransportEndpoint::bind(mobile_cfg)
            .await
            .expect("mobile_ep"),
    );

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(nndesk_domain::TrustRecord {
        peer_endpoint: mobile_ep.local_endpoint_id(),
        display_name: "同账号信任移动设备".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: false,
    });
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            policy,
            HostSessionConfig {
                host_name: "Lightweight-Host".to_owned(),
                host_os: current_device_os(),
                capabilities: test_h264_caps(),
                displays: vec![DisplayDescriptor {
                    id: 0,
                    name: "Primary".to_owned(),
                    model_name: None,
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    x: 0,
                    y: 0,
                    is_primary: true,
                    is_virtual: false,
                    scale_percent: 100,
                    dpi_scale_percent: 100,
                }],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host_orch"),
    );

    let mock_port = Arc::new(MockSystemControlPort);
    let dl_dir = temp.path().join("dl");
    let dl_cl = dl_dir.clone();
    let host_service = HostRuntimeService::start(
        &tokio::runtime::Handle::current(),
        HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: mock_port,
            audio_endpoint: None,
            sleep_inhibitor: None,
            displays: vec![test_display_info()],
            download_dir: dl_dir,
            download_dir_resolver: Arc::new(move || dl_cl.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|_, _| Ok(Box::new(IdleCapturer))),
            injector_builder: Arc::new(|_| Ok(Box::new(IdleInjector))),
            on_sessions_changed: None,
            encoder_override: None,
        },
    );

    let host_addr = host_ep.local_peer_address().expect("host_addr");
    let transport = connect_mobile_lightweight(&mobile_ep, host_addr, "Pixel 8")
        .await
        .expect("connect lightweight");

    // 在免视频轻量连接上验证 HTTP 半关闭（先 shutdown 写端再读完整响应）端口映射零截断
    let http_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
    let http_port = http_listener.local_addr().expect("http addr").port();
    let expected_http_resp =
        b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\nnndesk-mobile-http-half-close-ok";
    let http_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = http_listener.accept().await {
            let mut req_buf = Vec::new();
            let _ = sock.read_to_end(&mut req_buf).await;
            assert!(req_buf.starts_with(b"GET /mobile-preview HTTP/1.0"));
            let _ = sock.write_all(expected_http_resp).await;
            let _ = sock.shutdown().await;
        }
    });

    let free_local_port = {
        let probe = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe free local port");
        probe.local_addr().expect("probe addr").port()
    };
    let pf_runtime = PortForwardRuntime::new();
    let bound_local = pf_runtime
        .start_tcp_forward(
            PortMappingRule {
                id: Uuid::new_v4(),
                name: "Mobile-Web-Preview".to_owned(),
                protocol: PortProtocol::Tcp,
                direction: PortForwardDirection::LocalToRemote,
                bind_host: "127.0.0.1".to_owned(),
                bind_port: free_local_port,
                target_host: "127.0.0.1".to_owned(),
                target_port: http_port,
                enabled: true,
            },
            Arc::clone(&transport),
        )
        .await
        .expect("start port forward");

    let mut client = TcpStream::connect(bound_local).await.expect("connect pf");
    client
        .write_all(b"GET /mobile-preview HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write http req");
    client
        .shutdown()
        .await
        .expect("half-close client write side");
    let mut actual_resp = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut actual_resp))
        .await
        .expect("read http resp timeout")
        .expect("read http resp");
    assert_eq!(actual_resp, expected_http_resp);

    pf_runtime.shutdown_all().await;
    http_task.abort();
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = transport.close("test done", sd.as_instant()).await;
    host_service.shutdown(sd).await.expect("shutdown host");
    let _ = mobile_ep.shutdown(sd.as_instant()).await;
    let _ = host_ep.shutdown(sd.as_instant()).await;
}
