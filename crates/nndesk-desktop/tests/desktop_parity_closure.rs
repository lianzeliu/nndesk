//! 桌面端功能闭环专项测试（二）：`HostInfo.host_name` 自动设备名自愈、远控窗内聚命名端口映射、
//! 最近连接星标持久化与被控端入站会话实时感知/踢出闭环。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, DefaultHostAuthVerifier, FileTransferService, HostPlatformCapabilities,
    HostSessionConfig, HostSessionOrchestrator, ShareTicket, ShutdownDeadline,
    ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        storage::DeviceRepository,
        system::SleepInhibitPort,
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::DesktopSessionBridge,
    shared_peer::{generate_pin_entropy, resolve_effective_device_name},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceOs, EndpointIdentity, SessionPhase, StreamProfile,
    TrustRecord, VideoCodecKind,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_protocol::{CodecCapabilities, ReliableInputEvent};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::SessionCommandBridge;

struct TinyCapturer;

impl ScreenCapturer for TinyCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let w = 160u32;
        let h = 120u32;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width: w,
            height: h,
            stride: w * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![180u8; (w * h * 4) as usize],
            cursor: None,
        }))
    }
}

struct TinyInjector;

impl InputInjector for TinyInjector {
    fn inject_reliable(&mut self, _: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

fn apply_headless_test_overrides(deps: &mut HostRuntimeDeps) {
    deps.prefer_hardware_encoder = false;
    deps.prefer_vram_zero_copy = false;
    deps.enable_audio_capture = false;
    deps.use_paired_capture_and_input = false;
    deps.capturer_builder = Arc::new(|_, _| Ok(Box::new(TinyCapturer)));
    deps.injector_builder = Arc::new(|_| Ok(Box::new(TinyInjector)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_info_heals_placeholder_device_name_and_incoming_controller_kick_closes_loop() {
    let handle = tokio::runtime::Handle::current();

    let host_tmp = tempfile::tempdir().expect("host tempdir");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let mut sw_caps = CodecCapabilities::baseline();
    sw_caps.supported_codecs = vec![VideoCodecKind::H264];
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "STUDIO-RENDER-NODE".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: sw_caps.clone(),
                displays: vec![DisplayInfo::default().to_descriptor()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create host orchestrator"),
    );
    let host_pin = host_orch
        .rotate_temporary_pin_with_policy(generate_pin_entropy().expect("entropy"), Utc::now())
        .expect("rotate pin")
        .code()
        .to_owned();
    let changed_events = Arc::new(AtomicUsize::new(0));
    let changed_counter = Arc::clone(&changed_events);
    let mut host_deps = HostRuntimeDeps::production(
        Arc::clone(&host_ep),
        Arc::clone(&host_orch),
        Arc::new(FileTransferService::new()),
        None,
        vec![DisplayInfo::default()],
        host_tmp.path().join("dl"),
    );
    apply_headless_test_overrides(&mut host_deps);
    host_deps.on_sessions_changed = Some(Arc::new(move || {
        changed_counter.fetch_add(1, Ordering::SeqCst);
    }));
    let host_service = HostRuntimeService::start(&handle, host_deps);

    let viewer_tmp = tempfile::tempdir().expect("viewer tempdir");
    let viewer_layout = DataDirLayout::from_root(viewer_tmp.path()).expect("viewer layout");
    let viewer_rt = DesktopRuntime::start(handle.clone(), viewer_layout, true)
        .await
        .expect("start viewer runtime");
    let host_addr = host_ep.local_peer_address().expect("host peer addr");

    let placeholder_dev = Device::new(
        "NNDesk-Host",
        host_addr.endpoint_id.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("placeholder device");
    let saved_dev_id = placeholder_dev.id;
    viewer_rt
        .device_repo
        .save_device(&placeholder_dev)
        .await
        .expect("save placeholder device");
    viewer_rt.set_cached_devices(vec![placeholder_dev]);

    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "NNDesk-Host".to_owned(),
        runtime: handle.clone(),
        endpoint: Arc::clone(&viewer_rt.endpoint) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr.clone(),
            device_id: Some(saved_dev_id),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: host_pin.into_bytes(),
            capabilities: sw_caps,
            client_name: resolve_effective_device_name("主控笔记本"),
            client_os: DeviceOs::MacOs,
        },
        file_transfer: Arc::clone(&viewer_rt.file_transfer),
        clipboard: None,
        diagnostics_dir: viewer_tmp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer session");
    let rt_for_heal = Arc::clone(&viewer_rt);
    session.set_on_remote_host_name(Arc::new(move |ep, os, real_name| {
        rt_for_heal.heal_peer_device_name(ep, os, real_name);
    }));

    let snap = session
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect viewer session");
    assert_eq!(snap.phase, SessionPhase::Streaming);
    assert_eq!(session.device_name(), "STUDIO-RENDER-NODE");

    let heal_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < heal_deadline {
        if viewer_rt
            .device_repo
            .get_device(saved_dev_id)
            .await
            .expect("get healed dev")
            .is_some_and(|d| d.name == "STUDIO-RENDER-NODE")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let healed = viewer_rt
        .device_repo
        .get_device(saved_dev_id)
        .await
        .expect("query healed")
        .expect("device exists");
    assert_eq!(healed.name, "STUDIO-RENDER-NODE");

    let ui_bridge = viewer_rt.ui_bridge();
    let bridge_rename = Arc::clone(&ui_bridge);
    tokio::task::spawn_blocking(move || {
        bridge_rename.rename_device(saved_dev_id, "我的渲染机备注".to_owned())
    })
    .await
    .expect("join rename")
    .expect("rename custom");
    viewer_rt.heal_peer_device_name(
        host_addr.endpoint_id.clone(),
        Some(DeviceOs::Windows),
        "STUDIO-RENDER-NODE".to_owned(),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    let preserved = viewer_rt
        .device_repo
        .get_device(saved_dev_id)
        .await
        .expect("query preserved")
        .expect("exists");
    assert_eq!(preserved.name, "我的渲染机备注");

    let sess_bridge = DesktopSessionBridge::with_desktop_hooks_and_ui_for_display(
        Arc::clone(&session),
        None,
        viewer_rt.window_command_sender(),
        Arc::clone(&viewer_rt.transfer_manager),
        Arc::clone(&viewer_rt.port_forward_runtime),
        Arc::clone(&ui_bridge),
    );
    let rec_port = sess_bridge.recommend_available_local_port(28306);
    let created_pf = tokio::task::spawn_blocking({
        let sb = Arc::clone(&sess_bridge);
        move || {
            sb.add_port_forward_rule(
                Some("MySQL 调试".to_owned()),
                rec_port,
                "127.0.0.1".to_owned(),
                3306,
            )
        }
    })
    .await
    .expect("join add pf")
    .expect("create named pf");
    assert_eq!(created_pf.rule.name, "MySQL 调试");
    assert_eq!(sess_bridge.port_forward_rules().len(), 1);
    sess_bridge
        .remove_port_forward_rule(created_pf.rule.id)
        .expect("remove pf via session bridge");
    assert!(sess_bridge.port_forward_rules().is_empty());

    let fav_ep =
        EndpointIdentity::parse("dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd")
            .expect("fav ep");
    let fav_ticket = ShareTicket {
        address: PeerAddress::from_endpoint(fav_ep),
        device_name: Some("DESIGN-MACBOOK".to_owned()),
        os: Some(DeviceOs::MacOs),
    }
    .encode()
    .expect("encode fav ticket");
    let fav_created = tokio::task::spawn_blocking({
        let b = Arc::clone(&ui_bridge);
        let t = fav_ticket.clone();
        move || b.toggle_recent_target_favorite(&t)
    })
    .await
    .expect("join fav 1")
    .expect("fav result 1")
    .expect("device created");
    assert!(fav_created.favorite);
    assert_eq!(fav_created.name, "DESIGN-MACBOOK");

    let fav_toggled = tokio::task::spawn_blocking({
        let b = Arc::clone(&ui_bridge);
        move || b.toggle_recent_target_favorite(&fav_ticket)
    })
    .await
    .expect("join fav 2")
    .expect("fav result 2")
    .expect("device toggled");
    assert!(!fav_toggled.favorite);

    let controllers = host_service.incoming_controller_snapshots();
    assert_eq!(controllers.len(), 1);
    assert_eq!(controllers[0].client_name, "主控笔记本");
    assert_eq!(controllers[0].client_os, DeviceOs::MacOs);
    assert!(!controllers[0].same_account);
    assert!(changed_events.load(Ordering::SeqCst) >= 1);

    let kicked = host_service
        .disconnect_incoming_session(controllers[0].session_id, "测试主动踢出远控连接")
        .await
        .expect("kick incoming controller");
    assert!(kicked);
    assert!(host_service.incoming_controller_snapshots().is_empty());

    let kick_wait = Instant::now() + Duration::from_secs(3);
    while Instant::now() < kick_wait {
        if session.snapshot().phase.is_terminal() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(session.snapshot().phase.is_terminal());

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = session.disconnect_and_stop("done", sd).await;
    viewer_rt.shutdown(sd).await.expect("shutdown viewer rt");
    host_service.shutdown(sd).await.expect("shutdown host svc");
    host_ep
        .shutdown(sd.as_instant())
        .await
        .expect("shutdown host ep");
    let _ = WindowCommand::SyncIncomingHostState;
}

struct FlagSleepInhibitor(AtomicBool);

impl SleepInhibitPort for FlagSleepInhibitor {
    fn set_inhibited(&self, inhibit: bool, _reason: &str) -> Result<(), AppError> {
        self.0.store(inhibit, Ordering::SeqCst);
        Ok(())
    }

    fn is_inhibited(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lightweight_file_browse_isolates_incoming_banner_and_auto_reclaims_idle_transport() {
    let handle = tokio::runtime::Handle::current();

    let viewer_tmp = tempfile::tempdir().expect("viewer tempdir");
    let viewer_layout = DataDirLayout::from_root(viewer_tmp.path()).expect("viewer layout");
    let viewer_rt = DesktopRuntime::start(handle.clone(), viewer_layout, true)
        .await
        .expect("start viewer runtime");

    let host_tmp = tempfile::tempdir().expect("host tempdir");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let mut policy = AccessPolicy::default();
    policy.trusted_peers.push(TrustRecord {
        peer_endpoint: viewer_rt.endpoint.local_endpoint_id(),
        display_name: "TrustedViewer".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: false,
    });
    let mut sw_caps = CodecCapabilities::baseline();
    sw_caps.supported_codecs = vec![VideoCodecKind::H264];
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            policy,
            HostSessionConfig {
                host_name: "SILENT-SCAN-HOST".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: sw_caps,
                displays: vec![DisplayInfo::default().to_descriptor()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create host orchestrator"),
    );
    host_orch.set_platform_capabilities(HostPlatformCapabilities {
        supports_quick_launch: false,
        ..HostPlatformCapabilities::default()
    });
    let changed_events = Arc::new(AtomicUsize::new(0));
    let changed_counter = Arc::clone(&changed_events);
    let sleep_flag = Arc::new(FlagSleepInhibitor(AtomicBool::new(false)));
    let mut host_deps = HostRuntimeDeps::production(
        Arc::clone(&host_ep),
        Arc::clone(&host_orch),
        Arc::new(FileTransferService::new()),
        None,
        vec![DisplayInfo::default()],
        host_tmp.path().join("dl"),
    );
    apply_headless_test_overrides(&mut host_deps);
    host_deps.sleep_inhibitor = Some(Arc::clone(&sleep_flag) as Arc<dyn SleepInhibitPort>);
    host_deps.on_sessions_changed = Some(Arc::new(move || {
        changed_counter.fetch_add(1, Ordering::SeqCst);
    }));
    let host_service = HostRuntimeService::start(&handle, host_deps);

    let host_addr = host_ep.local_peer_address().expect("host peer addr");
    let mut saved_dev = Device::new(
        "SILENT-SCAN-HOST",
        host_addr.endpoint_id.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("saved dev");
    saved_dev.mark_online(host_addr.direct_addrs, Utc::now());
    let saved_dev_id = saved_dev.id;
    viewer_rt
        .device_repo
        .save_device(&saved_dev)
        .await
        .expect("save dev");
    viewer_rt.set_cached_devices(vec![saved_dev]);

    let ui_bridge = viewer_rt.ui_bridge();
    let _roots = tokio::task::spawn_blocking({
        let b = Arc::clone(&ui_bridge);
        move || b.list_remote_roots(saved_dev_id)
    })
    .await
    .expect("join file browse")
    .expect("lightweight file browse succeeds");

    assert!(host_service.incoming_controller_snapshots().is_empty());
    assert_eq!(changed_events.load(Ordering::SeqCst), 0);
    assert!(!sleep_flag.is_inhibited());
    assert_eq!(viewer_rt.cached_file_transport_count(), 0);

    // 验证多消费者引用计数保护：文件传输窗与端口映射同时持有，仅在最后一个消费者退出时才回收！
    viewer_rt.mark_transfer_window_open(saved_dev_id);
    viewer_rt
        .get_or_connect_file_transport(saved_dev_id)
        .await
        .expect("connect lightweight for transfer window");
    assert_eq!(viewer_rt.cached_file_transport_count(), 1);

    let pf_port = ui_bridge.recommend_available_local_port(29100);
    let pf_rule = tokio::task::spawn_blocking({
        let b = Arc::clone(&ui_bridge);
        move || b.add_port_forward_rule(saved_dev_id, pf_port, "127.0.0.1".to_owned(), 8080)
    })
    .await
    .expect("join add pf")
    .expect("add pf rule");
    assert!(pf_rule.rule.enabled);

    viewer_rt.mark_transfer_window_closed(saved_dev_id);
    assert_eq!(viewer_rt.cached_file_transport_count(), 1);

    ui_bridge
        .remove_port_forward_rule(pf_rule.rule.id)
        .expect("remove pf rule");
    assert_eq!(viewer_rt.cached_file_transport_count(), 0);

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    viewer_rt.shutdown(sd).await.expect("shutdown viewer rt");
    host_service.shutdown(sd).await.expect("shutdown host svc");
    host_ep.shutdown(sd.as_instant()).await.expect("host ep");
}
