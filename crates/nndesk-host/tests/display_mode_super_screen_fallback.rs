//! 无头被控端（`nndesk-host`）`SetDisplayMode` 遇物理屏上限自动回退独占超级屏、无驱动人性化中文提示与 `RequestInputElevation` 回执回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, RemotePowerAction, ShutdownDeadline, ViewerConnectRequest,
    ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
        },
        system::{DisplayModeDescriptor, HostPowerControlPort},
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, DeviceOs, PrivacyScreenMode, StreamProfile, VideoCodecKind, VirtualDisplayMode,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{
    DataDirLayout, InfraError, MemoryClipboardBackend, MemoryMasterKeyProvider,
    PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, SystemClipboardPort,
};
use nndesk_protocol::{
    CodecCapabilities, ControlMessage, DisplayDescriptor, HostPlatformCapabilities,
    ReliableInputEvent, SystemControlKind,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const EXPECTED_CLEAN_FALLBACK_HINT: &str =
    "被控端物理屏不支持该分辨率，请在被控端「设置 → 驱动」启用虚拟屏驱动后使用超高分或窗口自适应";

/// 构造 `2240x1400` 物理内屏测试拓扑快照。
fn sample_physical_display() -> DisplayInfo {
    DisplayInfo {
        width: 2240,
        height: 1400,
        model_name: Some("2240x1400 Panel".to_owned()),
        ..DisplayInfo::default()
    }
}

/// 零物理显示器依赖的合成画面采集器。
struct SyntheticCapturer {
    display_id: u16,
    frame_idx: u64,
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![sample_physical_display()])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.frame_idx += 1;
        let width = 320u32;
        let height = 200u32;
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: self.frame_idx * 16_000,
            dirty_rects: Vec::new(),
            data: vec![0x66; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 零副作用输入注入器，记录最新同步的显示器拓扑并支持按需模拟 UIPI 拦截与派发标志。
struct NoopInjector {
    topologies: Arc<Mutex<Vec<Vec<DisplayInfo>>>>,
    simulate_uipi: Arc<std::sync::atomic::AtomicBool>,
    dispatch_ok: Arc<std::sync::atomic::AtomicBool>,
    last_dispatched: bool,
}

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, ev: &ReliableInputEvent) -> Result<(), AppError> {
        self.last_dispatched = false;
        if !matches!(ev, ReliableInputEvent::ReleaseAllModifiers)
            && self.simulate_uipi.load(Ordering::Acquire)
        {
            return Err(AppError::PermissionDenied(
                "SendInput 被系统 UIPI 拦截".to_owned(),
            ));
        }
        self.last_dispatched = self.dispatch_ok.load(Ordering::Acquire);
        Ok(())
    }

    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        self.last_dispatched = self.dispatch_ok.load(Ordering::Acquire);
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        self.last_dispatched = self.dispatch_ok.load(Ordering::Acquire);
        Ok(())
    }

    fn take_last_input_dispatched(&mut self) -> bool {
        std::mem::take(&mut self.last_dispatched)
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.topologies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(displays);
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.last_dispatched = false;
        Ok(())
    }
}

/// 模拟物理内屏上限为 `2240x1400` 的宿主系统控制端口：非物理原生档位返回 `physical_display_mode_mismatch`。
struct PhysicalPanelPowerControl;

impl HostPowerControlPort for PhysicalPanelPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_display_mode_switch: true,
            supports_virtual_display: true,
            ..HostPlatformCapabilities::default()
        }
    }
    fn execute_power_action(&self, _: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_mode(&self, _: PrivacyScreenMode) -> Result<(), AppError> {
        Ok(())
    }
    fn set_input_locked(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_host_audio_muted(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        Ok(())
    }
    fn list_display_modes(&self, _: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(vec![DisplayModeDescriptor {
            width: 2240,
            height: 1400,
            refresh_hz: 60,
        }])
    }
    fn set_display_mode(&self, _: u16, w: u32, h: u32, _: u16) -> Result<(), AppError> {
        if w == 2240 && h == 1400 {
            return Ok(());
        }
        Err(AppError::from(InfraError::Unsupported {
            feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
            reason: format!("物理屏不支持 {w}x{h}"),
        }))
    }
    fn set_display_scale(&self, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn restore_display_settings(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 可配置成功或未安装驱动失败的观测型虚拟显示器端口。
struct MockSuperScreenVdd {
    driver_available: bool,
    attached_specs: Mutex<Vec<VirtualDisplaySpec>>,
    restore_calls: AtomicUsize,
}

impl MockSuperScreenVdd {
    /// 构造虚拟屏驱动可用或缺失的测试替身。
    fn new(driver_available: bool) -> Self {
        Self {
            driver_available,
            attached_specs: Mutex::new(Vec::new()),
            restore_calls: AtomicUsize::new(0),
        }
    }
}

impl VirtualDisplayPort for MockSuperScreenVdd {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        if !self.driver_available {
            return Err(AppError::InvalidState(
                "未检测到已安装的虚拟显示器驱动".to_owned(),
            ));
        }
        self.attached_specs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(spec);
        Ok(VirtualDisplayHandle {
            display_id: 100,
            slot: spec.slot,
            mode: spec.mode,
            token: "host-super-100".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 启动隔离无头被控端并建立 `FullControl` 主控连接，支持注入可控 UIPI 拦截、派发标志与输入提权状态。
async fn start_headless_host_session_with_uipi(
    layout: DataDirLayout,
    vdd: Arc<MockSuperScreenVdd>,
    simulate_uipi: Arc<std::sync::atomic::AtomicBool>,
    dispatch_ok: Arc<std::sync::atomic::AtomicBool>,
    input_elevation_privilege_override: Option<bool>,
) -> Result<
    (
        Arc<HeadlessHostRuntime>,
        Arc<IrohTransportEndpoint>,
        Arc<dyn PeerTransport>,
    ),
    Box<dyn Error>,
> {
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x77; 32]));
    let topologies = Arc::new(Mutex::new(Vec::new()));
    let capturer_factory: CapturerFactoryFn = Arc::new(|display_id, _| {
        Ok(Box::new(SyntheticCapturer {
            display_id,
            frame_idx: 0,
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(move |_| {
        Ok(Box::new(NoopInjector {
            topologies: Arc::clone(&topologies),
            simulate_uipi: Arc::clone(&simulate_uipi),
            dispatch_ok: Arc::clone(&dispatch_ok),
            last_dispatched: false,
        }))
    });

    let cfg = HeadlessHostConfig {
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        allow_file_transfer: false,
        displays_override: Some(vec![sample_physical_display()]),
        master_key_provider: Some(master_key),
        virtual_display: Some(vdd),
        clipboard: Some(Arc::new(SystemClipboardPort::with_backend(Arc::new(
            MemoryClipboardBackend::new(),
        )))),
        power_control_override: Some(Arc::new(PhysicalPanelPowerControl)),
        input_elevation_privilege_override,
        capturer_factory: Some(capturer_factory),
        injector_factory: Some(injector_factory),
        ..HeadlessHostConfig::production(layout, true)
    };

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "Fallback-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;
    Ok((host, viewer_ep, transport))
}

/// 沿用默认非阻断、真实派发成功配置启动隔离无头被控端会话。
async fn start_headless_host_session(
    layout: DataDirLayout,
    vdd: Arc<MockSuperScreenVdd>,
) -> Result<
    (
        Arc<HeadlessHostRuntime>,
        Arc<IrohTransportEndpoint>,
        Arc<dyn PeerTransport>,
    ),
    Box<dyn Error>,
> {
    start_headless_host_session_with_uipi(
        layout,
        vdd,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        Some(true),
    )
    .await
}

/// 在有界超时内等待匹配目标谓词的控制消息。
async fn recv_matching_control<F, T>(
    transport: &Arc<dyn PeerTransport>,
    timeout: Duration,
    mut matcher: F,
) -> Result<T, Box<dyn Error>>
where
    F: FnMut(ControlMessage) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(msg))) => {
                if let Some(hit) = matcher(msg) {
                    return Ok(hit);
                }
            }
            Ok(Ok(None)) => return Err("控制通道提前关闭".into()),
            Ok(Err(err)) => return Err(Box::new(err)),
            Err(_) => break,
        }
    }
    Err("等待目标控制消息超时".into())
}

/// 验证无头/服务 worker：
/// 1) 收到 `RequestInputElevation` 直接回发已运行于高权限系统服务模式；
/// 2) 收到超出物理上限的 `SetDisplayMode(3840x2160)` 时自动无感挂载独占超级屏、推送新 `DisplayTopology` 并回发成功 `DisplayMode` Ack；
/// 3) 随后发送 `RestoreDisplays` 自动拔除超级屏并恢复物理主屏。
#[tokio::test]
async fn headless_host_set_display_mode_auto_mounts_super_screen_and_handles_elevation_ack()
-> TestResult {
    let tmp = TempDir::new()?;
    let layout = DataDirLayout::from_root(tmp.path())?;
    let vdd = Arc::new(MockSuperScreenVdd::new(true));
    let (host, viewer_ep, transport) =
        start_headless_host_session(layout, Arc::clone(&vdd)).await?;

    // 1. 验证 RequestInputElevation 即时返回结构化 EnableHostService 高权限确认
    transport
        .send_control(&ControlMessage::RequestInputElevation)
        .await?;
    let elev_detail = recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::EnableHostService,
            accepted: true,
            detail,
        } => Some(detail.unwrap_or_default()),
        _ => None,
    })
    .await?;
    assert_eq!(elev_detail, "被控端已运行于系统服务高权限模式");

    // 2. 验证 SetDisplayMode(3840x2160, refresh_hz=0) 超物理屏上限自动回退独占超级屏
    transport
        .send_control(&ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 0,
        })
        .await?;

    let mut latest_topology: Option<Vec<DisplayDescriptor>> = None;
    recv_matching_control(&transport, Duration::from_secs(4), |msg| match msg {
        ControlMessage::DisplayTopology(list) => {
            latest_topology = Some(list);
            None
        }
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DisplayMode,
            accepted: true,
            ..
        } => Some(()),
        _ => None,
    })
    .await?;

    let specs = vdd
        .attached_specs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].width, 3840);
    assert_eq!(specs[0].height, 2160);
    assert_eq!(specs[0].refresh_hz, 60);
    assert!(specs[0].make_primary);
    assert_eq!(specs[0].mode, VirtualDisplayMode::SuperScreenExclusive);

    let topo = latest_topology.expect("回退超级屏后必须先广播新 DisplayTopology");
    assert!(
        topo.iter()
            .any(|d| d.is_virtual && d.is_primary && d.width == 3840 && d.height == 2160),
        "新拓扑必须包含 3840x2160 独占超级屏：{topo:?}"
    );

    // 3. 验证 RestoreDisplays 拔除超级屏还原物理屏闭环
    transport
        .send_control(&ControlMessage::RestoreDisplays)
        .await?;
    let mut restored_topology: Option<Vec<DisplayDescriptor>> = None;
    recv_matching_control(&transport, Duration::from_secs(4), |msg| match msg {
        ControlMessage::DisplayTopology(list) => {
            restored_topology = Some(list);
            None
        }
        ControlMessage::SystemControlAck {
            action: SystemControlKind::RestoreDisplays,
            accepted: true,
            ..
        } => Some(()),
        _ => None,
    })
    .await?;
    assert_eq!(vdd.restore_calls.load(Ordering::SeqCst), 1);
    let restored = restored_topology.expect("还原后必须广播物理 DisplayTopology");
    assert!(restored.iter().all(|d| !d.is_virtual));

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
    let _ = transport.close("test done", sd.as_instant()).await;
    host.shutdown(sd).await?;
    viewer_ep.shutdown(sd.as_instant()).await?;
    Ok(())
}

/// 验证被控端未安装虚拟屏驱动时，超限 `SetDisplayMode` 返回干净人性化中文说明，严禁裸露 `physical_display_mode_mismatch`。
#[tokio::test]
async fn headless_host_set_display_mode_without_vdd_returns_clean_chinese_guidance_never_internal_code()
-> TestResult {
    let tmp = TempDir::new()?;
    let layout = DataDirLayout::from_root(tmp.path())?;
    let vdd = Arc::new(MockSuperScreenVdd::new(false));
    let (host, viewer_ep, transport) = start_headless_host_session(layout, vdd).await?;

    transport
        .send_control(&ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 60,
        })
        .await?;

    let detail = recv_matching_control(&transport, Duration::from_secs(4), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DisplayMode,
            accepted: false,
            detail,
        } => Some(detail.unwrap_or_default()),
        _ => None,
    })
    .await?;

    assert_eq!(detail, EXPECTED_CLEAN_FALLBACK_HINT);
    assert!(!detail.contains(PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE));

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
    let _ = transport.close("test done", sd.as_instant()).await;
    host.shutdown(sd).await?;
    viewer_ep.shutdown(sd.as_instant()).await?;
    Ok(())
}

/// 回归测试（Issue #70）：验证无头被控端在 UIPI 阻断后忽略 `Released`、`MouseMove` 与未实际派发的 `Pressed`，
/// 仅在真实派发成功且为恢复候选时发送被动 `InputElevationRequired(accepted=true, detail=None)`，
/// 且 `RequestInputElevation` 会调用 `force_clear()` 阻止随后发出多余恢复通知。
#[tokio::test]
async fn headless_host_uipi_tracker_ignores_release_move_and_undispatched_and_force_clears()
-> TestResult {
    use nndesk_protocol::{DatagramPacket, KeyState, MouseButton};

    let tmp = TempDir::new()?;
    let layout = DataDirLayout::from_root(tmp.path())?;
    let vdd = Arc::new(MockSuperScreenVdd::new(false));
    let simulate_uipi = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let dispatch_ok = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (host, viewer_ep, transport) = start_headless_host_session_with_uipi(
        layout,
        vdd,
        Arc::clone(&simulate_uipi),
        Arc::clone(&dispatch_ok),
        Some(true),
    )
    .await?;

    // 1. Pressed 命中 UIPI 阻断 -> 发出 accepted=false
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let blocked = recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::InputElevationRequired,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(!blocked);

    // 2. 依次发送 Released、MouseMove 以及未真实派发的 Pressed（dispatch_ok=false）：均不得触发恢复 ACK
    simulate_uipi.store(false, Ordering::Release);
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Released,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    transport
        .send_datagram(&DatagramPacket::MouseMove {
            seq: 1,
            display_id: 0,
            x_norm: 10_000,
            y_norm: 10_000,
        })
        .await?;
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let premature =
        recv_matching_control(&transport, Duration::from_millis(250), |msg| match msg {
            ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted: true,
                ..
            } => Some(()),
            _ => None,
        })
        .await;
    assert!(
        premature.is_err(),
        "Released / MouseMove / 未实际派发的 Pressed 绝不得发射恢复 ACK"
    );

    // 3. 真实派发成功的 Pressed -> 发射被动 recovery ACK（detail=None）
    dispatch_ok.store(true, Ordering::Release);
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let detail = recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::InputElevationRequired,
            accepted: true,
            detail,
        } => Some(detail),
        _ => None,
    })
    .await?;
    assert!(detail.is_none());

    // 4. 再次阻断后发送 RequestInputElevation -> force_clear + EnableHostService(accepted=true)，
    //    随后的真实 Pressed 不得再发出多余的 InputElevationRequired(accepted=true)
    simulate_uipi.store(true, Ordering::Release);
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let blocked_again =
        recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
            ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted: false,
                ..
            } => Some(()),
            _ => None,
        })
        .await;
    assert!(blocked_again.is_ok());

    simulate_uipi.store(false, Ordering::Release);
    transport
        .send_control(&ControlMessage::RequestInputElevation)
        .await?;
    recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::EnableHostService,
            accepted: true,
            ..
        } => Some(()),
        _ => None,
    })
    .await?;
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let after_force_clear =
        recv_matching_control(&transport, Duration::from_millis(250), |msg| match msg {
            ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted: true,
                ..
            } => Some(()),
            _ => None,
        })
        .await;
    assert!(
        after_force_clear.is_err(),
        "force_clear 清除阻断后不应再发出多余的被动恢复 ACK"
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
    let _ = transport.close("test done", sd.as_instant()).await;
    host.shutdown(sd).await?;
    viewer_ep.shutdown(sd.as_instant()).await?;
    Ok(())
}

/// 回归测试（Issue #76）：确认无头端虚拟屏超时预算大于 6s（>=20s），
/// 且会话级 `in_flight` 守卫在超时后拒绝并发堆积并在原阻塞线程迟到完成后自动复位自愈。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_virtual_display_timeout_budget_and_in_flight_reentry_guard() -> TestResult {
    use nndesk_application::{DefaultHostAuthVerifier, HostSessionConfig, HostSessionOrchestrator};
    use nndesk_host::{VIRTUAL_DISPLAY_OP_TIMEOUT, run_virtual_display_blocking_bounded};
    use std::sync::Condvar;
    use std::sync::atomic::AtomicBool;

    assert!(VIRTUAL_DISPLAY_OP_TIMEOUT > Duration::from_secs(6));
    assert!(VIRTUAL_DISPLAY_OP_TIMEOUT >= Duration::from_secs(20));

    let orch = Arc::new(HostSessionOrchestrator::new(
        nndesk_domain::AccessPolicy::default(),
        HostSessionConfig {
            host_name: "vdd-timeout-host".to_owned(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            displays: vec![sample_physical_display().to_descriptor()],
            default_profile: StreamProfile::balanced(),
        },
        Arc::new(DefaultHostAuthVerifier),
        None,
    )?);
    let in_flight = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let late_cleaned = Arc::new(tokio::sync::Notify::new());

    // 1. 触发一次短超时操作（原线程仍被 Condvar 阻塞）
    let gate_op = Arc::clone(&gate);
    let cleanup_notify = Arc::clone(&late_cleaned);
    let first = run_virtual_display_blocking_bounded(
        "测试挂载",
        Duration::from_millis(40),
        Arc::clone(&in_flight),
        Arc::clone(&orch),
        move || {
            let (lock, cv) = &*gate_op;
            let mut release = lock.lock().expect("gate lock");
            while !*release {
                release = cv.wait(release).expect("gate wait");
            }
            Ok(())
        },
        Some(move || async move {
            cleanup_notify.notify_one();
        }),
    )
    .await;
    assert!(first.is_err());
    assert!(in_flight.load(Ordering::Acquire));

    // 2. 在途期间重试必须被拒绝且不堆积新阻塞线程
    let second = run_virtual_display_blocking_bounded(
        "测试挂载",
        Duration::from_secs(1),
        Arc::clone(&in_flight),
        Arc::clone(&orch),
        || Ok(()),
        None::<fn() -> std::future::Ready<()>>,
    )
    .await;
    assert_eq!(
        second.as_ref().map_err(String::as_str),
        Err("上一次虚拟屏操作仍在执行中，请稍候重试")
    );

    // 3. 放行原阻塞线程后，watcher 完成迟到回收并复位 in_flight 标记
    {
        let (lock, cv) = &*gate;
        *lock.lock().expect("gate lock") = true;
        cv.notify_all();
    }
    tokio::time::timeout(Duration::from_secs(2), late_cleaned.notified())
        .await
        .expect("迟到完成必须触发清理回调");
    let deadline = Instant::now() + Duration::from_secs(2);
    while in_flight.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "in_flight 标记未在 watcher 结束后复位"
        );
        tokio::task::yield_now().await;
    }

    // 4. 复位后下一次操作正常成功
    let third = run_virtual_display_blocking_bounded(
        "测试挂载",
        Duration::from_secs(1),
        Arc::clone(&in_flight),
        Arc::clone(&orch),
        || Ok(()),
        None::<fn() -> std::future::Ready<()>>,
    )
    .await;
    assert!(third.is_ok());
    Ok(())
}

/// 验证无头被控端 `RequestInputElevation` 决策矩阵覆盖全部权限、平台与模式组合。
#[test]
fn evaluate_headless_input_elevation_request_matrix() {
    use nndesk_host::evaluate_headless_input_elevation_request;

    // 1. 观看模式无论平台或权限均拒绝
    let (ok, detail) = evaluate_headless_input_elevation_request(AccessMode::ViewOnly, true, true);
    assert!(!ok);
    assert!(detail.contains("观看模式"));

    // 2. 非 Windows 平台即使 FullControl 且标志为 true 也如实拒绝
    let (ok, detail) =
        evaluate_headless_input_elevation_request(AccessMode::FullControl, false, true);
    assert!(!ok);
    assert!(detail.contains("非 Windows"));

    // 3. Windows + FullControl + 具备 SYSTEM/uiAccess 权限 -> 受理
    let (ok, detail) =
        evaluate_headless_input_elevation_request(AccessMode::FullControl, true, true);
    assert!(ok);
    assert_eq!(detail, "被控端已运行于系统服务高权限模式");

    // 4. Windows + FullControl + 缺少 SYSTEM/uiAccess 权限 -> 如实拒绝并指引安装启动服务
    let (ok, detail) =
        evaluate_headless_input_elevation_request(AccessMode::FullControl, true, false);
    assert!(!ok);
    assert!(detail.contains("NNDeskHostService"));
}

/// 回归测试（Issue #75）：当无头被控端不具备 `SYSTEM / uiAccess` 权限时，
/// `RequestInputElevation` 必须回发 `EnableHostService(accepted=false)` 且不得调用 `force_clear()` 抹除 UIPI 阻断态。
#[tokio::test]
async fn headless_host_without_elevation_privilege_rejects_request_and_keeps_uipi_blocked()
-> TestResult {
    use nndesk_protocol::{KeyState, MouseButton};

    let tmp = TempDir::new()?;
    let layout = DataDirLayout::from_root(tmp.path())?;
    let vdd = Arc::new(MockSuperScreenVdd::new(false));
    let simulate_uipi = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let dispatch_ok = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (host, viewer_ep, transport) = start_headless_host_session_with_uipi(
        layout,
        vdd,
        Arc::clone(&simulate_uipi),
        Arc::clone(&dispatch_ok),
        Some(false),
    )
    .await?;

    // 1. 触发 UIPI 阻断
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let blocked = recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::InputElevationRequired,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(!blocked);

    // 2. 发起 RequestInputElevation -> 必须如实拒绝（accepted=false）
    transport
        .send_control(&ControlMessage::RequestInputElevation)
        .await?;
    let (accepted, detail) =
        recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
            ControlMessage::SystemControlAck {
                action: SystemControlKind::EnableHostService,
                accepted,
                detail,
            } => Some((accepted, detail.unwrap_or_default())),
            _ => None,
        })
        .await?;
    assert!(!accepted);
    assert!(!detail.is_empty());

    // 3. 由于未调用 force_clear()，随后一次真实派发成功的 Pressed 仍必须发出被动恢复 ACK(accepted=true)
    simulate_uipi.store(false, Ordering::Release);
    dispatch_ok.store(true, Ordering::Release);
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::MouseButton {
                button: MouseButton::Left,
                state: KeyState::Pressed,
                display_id: 0,
                pos: None,
            },
        ))
        .await?;
    let recovered = recv_matching_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::InputElevationRequired,
            accepted: true,
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    assert!(
        recovered.is_ok(),
        "未高权限拒绝提权请求后不得调用 force_clear()，真实输入恢复时仍应发出被动恢复 ACK"
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
    let _ = transport.close("test done", sd.as_instant()).await;
    host.shutdown(sd).await?;
    viewer_ep.shutdown(sd.as_instant()).await?;
    Ok(())
}
