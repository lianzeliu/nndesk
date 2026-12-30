//! 主机到被控端剪贴板粘贴闭环回归：
//! 1. 粘贴前 `<=80ms` 抢同步超时不得污染 `last_synced_clipboard_seq`，后续 250ms 轮询仍须把最新内容送到被控端；
//! 2. 被控端收到 `ClipboardUpdate` 后注入紧随其后的 `Ctrl+V` 按键前，必须等待异步剪贴板写入落盘。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, ClipboardPayload, ControlMessage, DefaultHostAuthVerifier,
    DisplayDescriptor, FileTransferService, HostSessionConfig, HostSessionOrchestrator, KeyState,
    ModifierFlags, ReliableInputEvent, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        system::ClipboardPort,
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    host_net_diag::{
        ClipboardPostReadGate, LegacyClipboardFilesOutcome, PreparedLegacyClipboardFilesOutcome,
        collect_offered_clipboard_files_since, commit_file_offer_sent,
        evaluate_clipboard_slow_read_gate, prepare_offered_clipboard_files_since,
        should_skip_poll_for_same_seq, should_skip_pre_paste_for_offered_files,
    },
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::DesktopSessionBridge,
    shared_peer::{current_device_os, now_unix_us},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, SessionPhase, StreamProfile, VideoCodecKind};
use nndesk_infrastructure::{
    ClipboardBackend, ClipboardOutboundGuard, FileAccessOperation, FileSessionTrust,
    HostFileAccessGuard, HostFileAccessPolicy, InfraError, MemoryClipboardBackend,
    SystemClipboardPort, SystemControlAdapter, SystemControlBackend,
};
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::SessionCommandBridge;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const TEST_WIDTH: u32 = 640;
const TEST_HEIGHT: u32 = 360;

/// 轻量合成画面采集器，避免测试附着真实桌面捕获设备。
struct PatternCapturer {
    frame_index: u32,
}

impl PatternCapturer {
    fn new() -> Self {
        Self { frame_index: 0 }
    }
}

impl ScreenCapturer for PatternCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(Vec::new())
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 每帧生成确定性的 BGRA 画面，仅驱动会话保持在流式状态。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let value = ((self.frame_index * 13) & 0xFF) as u8;
        for chunk in data.as_chunks_mut::<4>().0 {
            chunk[0] = value;
            chunk[1] = 255u8.wrapping_sub(value);
            chunk[2] = 64;
            chunk[3] = 255;
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_us(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 仅声明 H264 软编能力的轻量能力集，避免测试争用真实硬件编解码器。
fn h264_software_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        supports_virtual_display: false,
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 零副作用系统控制桩，避免测试触发真实锁屏/关机。
#[derive(Default)]
struct RecordingSystemControl;

impl SystemControlBackend for RecordingSystemControl {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Ok(())
    }
}

/// 记录剪贴板写入与键盘注入先后顺序的慢写剪贴板。
struct OrderedSlowClipboard {
    log: Arc<Mutex<Vec<&'static str>>>,
    delay: Duration,
}

#[async_trait]
impl ClipboardPort for OrderedSlowClipboard {
    /// 宿主反向发送泵无需产生内容，避免测试噪声。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        Ok(None)
    }

    /// 模拟真实 Windows 剪贴板写入耗时并记录完成时刻，验证按键不会抢跑。
    async fn write(&self, _payload: &ClipboardPayload) -> Result<(), AppError> {
        tokio::time::sleep(self.delay).await;
        self.log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push("clipboard_write");
        Ok(())
    }
}

/// 仅记录可靠按键注入顺序的观测型注入器。
struct OrderedInjector {
    log: Arc<Mutex<Vec<&'static str>>>,
}

impl InputInjector for OrderedInjector {
    /// 记录按键注入，用于与被控端剪贴板写入完成顺序做断言。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        if matches!(event, ReliableInputEvent::Key { .. }) {
            self.log
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push("input_key");
        }
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

/// 带可调读取延迟与可控序列号的内存剪贴板后端，用于精确复现抢同步超时场景。
struct DelayedReadBackend {
    seq: AtomicU64,
    delay_ms: Mutex<u64>,
    slot: Mutex<Option<ClipboardPayload>>,
}

impl DelayedReadBackend {
    /// 创建初始为空的带序列号剪贴板后端。
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            delay_ms: Mutex::new(0),
            slot: Mutex::new(None),
        }
    }

    /// 模拟本地用户复制新内容并推进系统序列号，同时指定本次读取延迟。
    fn simulate_local_copy(&self, payload: ClipboardPayload, delay_ms: u64) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload);
        *self.delay_ms.lock().unwrap_or_else(|p| p.into_inner()) = delay_ms;
        self.seq.fetch_add(1, Ordering::SeqCst);
    }

    /// 调整后续读取延迟，便于在抢同步超时后让常规轮询快速完成。
    fn set_delay_ms(&self, delay_ms: u64) {
        *self.delay_ms.lock().unwrap_or_else(|p| p.into_inner()) = delay_ms;
    }
}

impl ClipboardBackend for DelayedReadBackend {
    /// 按当前配置延迟后返回剪贴板内容，帮助制造抢同步 80ms 预算超时。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        let delay = *self.delay_ms.lock().unwrap_or_else(|p| p.into_inner());
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        Ok(self.slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::SeqCst))
    }
}

/// 启动带指定剪贴板与输入注入器的真实回环被控端与主控端会话，返回关闭句柄。
struct ClipboardHarness {
    _temp: TempDir,
    host: Arc<HostRuntimeService>,
    viewer_ep: Arc<IrohTransportEndpoint>,
    host_ep: Arc<IrohTransportEndpoint>,
    viewer: Arc<LiveViewerSession>,
    bridge: Arc<DesktopSessionBridge>,
}

impl ClipboardHarness {
    /// 装配被控端服务与主控端会话，统一处理引脚轮换与端点生命周期。
    async fn connect(
        host_clip: Arc<dyn ClipboardPort>,
        viewer_clip: Arc<dyn ClipboardPort>,
        viewer_sys_clip: Option<Arc<SystemClipboardPort>>,
        injector_builder: nndesk_desktop::host_service::InjectorBuilder,
    ) -> Result<Self, Box<dyn Error>> {
        let temp = TempDir::new()?;
        let host_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
        let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
        let host_addr = host_ep.local_peer_address()?;
        let host_config = HostSessionConfig {
            host_name: "clip-reg-host".to_owned(),
            host_os: current_device_os(),
            capabilities: h264_software_caps(),
            displays: vec![DisplayDescriptor {
                id: 0,
                name: "Clipboard Display".to_owned(),
                model_name: None,
                width: TEST_WIDTH,
                height: TEST_HEIGHT,
                refresh_hz: 30,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: true,
                scale_percent: 100,
                dpi_scale_percent: 100,
            }],
            default_profile: StreamProfile::balanced(),
        };
        let orchestrator = Arc::new(HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )?);
        let pin = orchestrator
            .rotate_temporary_pin([7, 3, 1, 9, 5, 2, 8, 6], Utc::now(), 300, false)?
            .code()
            .to_owned();
        let downloads = temp.path().join("downloads");
        let downloads_for_resolver = downloads.clone();
        let deps = HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator,
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: Some(host_clip),
            system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
                RecordingSystemControl,
            ))),
            audio_endpoint: None,
            sleep_inhibitor: None,
            terminal_port: None,
            displays: vec![DisplayInfo {
                id: 0,
                name: "Clipboard Display".to_owned(),
                model_name: None,
                width: TEST_WIDTH,
                height: TEST_HEIGHT,
                refresh_hz: 30,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: true,
                scale_percent: 100,
                dpi_scale_percent: 100,
            }],
            download_dir: downloads,
            download_dir_resolver: Arc::new(move || downloads_for_resolver.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|_, _| Ok(Box::new(PatternCapturer::new()))),
            injector_builder,
            on_sessions_changed: None,
            encoder_override: None,
        };
        let host = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
        let viewer = LiveViewerSession::create(ViewerSessionInit {
            device_name: "clip-reg-host".to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: h264_software_caps(),
                client_name: "clip-reg-viewer".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: Some(viewer_clip),
            diagnostics_dir: temp.path().to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })?;
        if let Some(sys_clip) = viewer_sys_clip {
            viewer.set_system_clipboard(Some(sys_clip));
        }
        let snapshot = viewer
            .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
            .await?;
        assert_eq!(snapshot.phase, SessionPhase::Streaming);
        let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
        Ok(Self {
            _temp: temp,
            host,
            viewer_ep,
            host_ep,
            viewer,
            bridge,
        })
    }

    /// 优雅断开会话并回收双端资源，避免后台任务泄漏到后续测试。
    async fn shutdown(self) {
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
        let _ = self
            .viewer
            .disconnect_and_stop("clipboard regression test done", deadline)
            .await;
        let _ = self.host.shutdown(deadline).await;
        let _ = self.viewer_ep.shutdown(deadline.as_instant()).await;
        let _ = self.host_ep.shutdown(deadline.as_instant()).await;
    }
}

/// 主控端粘贴前抢同步超时后，250ms 常规轮询必须继续把最新剪贴板送达被控端。
#[tokio::test]
async fn prepaste_timeout_does_not_poison_polling_so_controller_copy_reaches_host() -> TestResult {
    let host_backend = Arc::new(MemoryClipboardBackend::new());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let viewer_backend = Arc::new(DelayedReadBackend::new());
    let viewer_sys = Arc::new(SystemClipboardPort::with_backend(viewer_backend.clone()));
    let harness = ClipboardHarness::connect(
        host_clip,
        Arc::clone(&viewer_sys) as Arc<dyn ClipboardPort>,
        Some(Arc::clone(&viewer_sys)),
        Arc::new(|_| {
            Ok(Box::new(OrderedInjector {
                log: Arc::new(Mutex::new(Vec::new())),
            }))
        }),
    )
    .await?;

    // 等待建链后的首拍轮询建立初始“已同步”序号。
    tokio::time::sleep(Duration::from_millis(80)).await;
    let expected = ClipboardPayload::Text("controller-copied-after-prepaste-timeout".to_owned());
    // 读取延迟 120ms 超过 80ms 抢同步预算，复现冷启动/剪贴板竞争下的超时。
    viewer_backend.simulate_local_copy(expected.clone(), 120);
    harness.bridge.pre_paste_clipboard_sync();
    // 超时后恢复正常读取速度，后续 250ms 轮询应立即补发，而不是被误记为已同步跳过。
    viewer_backend.set_delay_ms(0);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if host_backend.read_raw().ok().flatten() == Some(expected.clone()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "抢同步超时后常规轮询未把主控端新复制内容送达被控端"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    harness.shutdown().await;
    Ok(())
}

/// 双向 `A → B → A` 回归：远端写入本机剪贴板后，本地重新复制回原内容必须再次送达对端。
///
/// 根因：出站去重只看“上次已发送摘要”，远端覆写本机剪贴板（B）后该记录仍然有效，
/// 于是第二次 A 被误判为已同步，随后 `Ctrl+V` 粘到的仍是 B。
#[tokio::test]
async fn a_to_b_to_a_copy_reaches_host_again() -> TestResult {
    let host_backend = Arc::new(MemoryClipboardBackend::new());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let viewer_backend = Arc::new(DelayedReadBackend::new());
    let viewer_sys = Arc::new(SystemClipboardPort::with_backend(viewer_backend.clone()));
    let harness = ClipboardHarness::connect(
        host_clip,
        Arc::clone(&viewer_sys) as Arc<dyn ClipboardPort>,
        Some(Arc::clone(&viewer_sys)),
        Arc::new(|_| {
            Ok(Box::new(OrderedInjector {
                log: Arc::new(Mutex::new(Vec::new())),
            }))
        }),
    )
    .await?;

    let alpha = ClipboardPayload::Text("alpha-original".to_owned());
    let bravo = ClipboardPayload::Text("bravo-from-host".to_owned());

    // 1. 主控端复制 A，后台轮询送达被控端。
    viewer_backend.simulate_local_copy(alpha.clone(), 0);
    wait_for_payload(&host_backend, &alpha, "首次 A 未送达被控端").await;

    // 2. 被控端复制 B，主控端应用 B 到本机剪贴板（回环抑制生效）。
    host_backend.simulate_local_copy(Some(bravo.clone()))?;
    host_backend.simulate_change_sequence(1_000);
    wait_for_payload(&viewer_backend, &bravo, "被控端 B 未写入主控端剪贴板").await;

    // 3. 主控端再次复制回 A：绝不能因为“已发送过 A”而静默丢弃。
    viewer_backend.simulate_local_copy(alpha.clone(), 0);
    wait_for_payload(&host_backend, &alpha, "A → B → A 的第二次 A 未送达被控端").await;

    harness.shutdown().await;
    Ok(())
}

/// 等待指定剪贴板后端出现期望载荷，超时即失败并打印上下文。
async fn wait_for_payload(
    backend: &Arc<impl ClipboardBackend + 'static>,
    expected: &ClipboardPayload,
    message: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if backend.read_raw().ok().flatten().as_ref() == Some(expected) {
            return;
        }
        assert!(Instant::now() < deadline, "{message}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 被控端在注入粘贴按键前必须等待异步剪贴板写入完成，防止 `Ctrl+V` 抢跑粘贴旧内容。
#[tokio::test]
async fn host_waits_for_pending_clipboard_write_before_injecting_paste_key() -> TestResult {
    let order_log = Arc::new(Mutex::new(Vec::new()));
    let host_clip: Arc<dyn ClipboardPort> = Arc::new(OrderedSlowClipboard {
        log: Arc::clone(&order_log),
        delay: Duration::from_millis(80),
    });
    let log_for_injector = Arc::clone(&order_log);
    let harness = ClipboardHarness::connect(
        host_clip,
        Arc::new(SystemClipboardPort::with_backend(Arc::new(
            MemoryClipboardBackend::new(),
        ))) as Arc<dyn ClipboardPort>,
        None,
        Arc::new(move |_| {
            Ok(Box::new(OrderedInjector {
                log: Arc::clone(&log_for_injector),
            }))
        }),
    )
    .await?;

    let transport = harness.viewer.active_transport().expect("active transport");
    transport
        .send_control(&ControlMessage::ClipboardUpdate(ClipboardPayload::Text(
            "paste-must-see-this".to_owned(),
        )))
        .await?;
    transport
        .send_control(&ControlMessage::InputReliable(ReliableInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::CTRL),
        }))
        .await?;

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if order_log.lock().unwrap_or_else(|p| p.into_inner()).len() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "被控端未完成剪贴板写入与粘贴按键注入"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let order = order_log.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(
        order,
        vec!["clipboard_write", "input_key"],
        "被控端必须先把剪贴板写入落盘再注入粘贴按键"
    );
    harness.shutdown().await;
    Ok(())
}

/// 可模拟文件读取瞬时报错或 `poll_changed_files_since` 锁外单次 panic 的剪贴板后端。
struct FaultInjectingFilesBackend {
    seq: AtomicU64,
    text_slot: Mutex<Option<ClipboardPayload>>,
    files_slot: Mutex<Vec<std::path::PathBuf>>,
    fail_files_once: AtomicBool,
}

impl FaultInjectingFilesBackend {
    fn new(seq: u64) -> Self {
        Self {
            seq: AtomicU64::new(seq),
            text_slot: Mutex::new(None),
            files_slot: Mutex::new(Vec::new()),
            fail_files_once: AtomicBool::new(false),
        }
    }

    fn copy_files(&self, seq: u64, files: Vec<std::path::PathBuf>) {
        *self.files_slot.lock().unwrap_or_else(|p| p.into_inner()) = files;
        self.seq.store(seq, Ordering::SeqCst);
    }
}

impl ClipboardBackend for FaultInjectingFilesBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(self
            .text_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        *self.text_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::SeqCst))
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, InfraError> {
        if self.fail_files_once.swap(false, Ordering::AcqRel) {
            return Err(InfraError::Clipboard {
                reason: "模拟剪贴板占用".to_owned(),
            });
        }
        Ok(self
            .files_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }
}

/// 在 `SystemClipboardPort::guard` 加锁之前的 `change_sequence()` 中触发一次 `spawn_blocking` panic，
/// 避免测试自身把防回环锁打中毒，同时严格验证发送泵遇到 `JoinError` 时跳过本轮且不落入文本分支。
struct LockFreePanicSysBackend {
    seq: Arc<AtomicU64>,
    initial_poll_seen: AtomicBool,
    armed: AtomicBool,
    awaiting_first_seq_on_tick: AtomicBool,
    panicked_once: AtomicBool,
    fell_through_before_recovery: AtomicBool,
    recovered_after_panic: AtomicBool,
}

impl LockFreePanicSysBackend {
    fn new(seq: Arc<AtomicU64>) -> Self {
        Self {
            seq,
            initial_poll_seen: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            awaiting_first_seq_on_tick: AtomicBool::new(false),
            panicked_once: AtomicBool::new(false),
            fell_through_before_recovery: AtomicBool::new(false),
            recovered_after_panic: AtomicBool::new(false),
        }
    }

    fn arm_next_blocking_panic(&self) {
        self.awaiting_first_seq_on_tick
            .store(true, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }
}

impl ClipboardBackend for LockFreePanicSysBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(None)
    }

    fn write_raw(&self, _payload: &ClipboardPayload) -> Result<(), InfraError> {
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        let cur = self.seq.load(Ordering::SeqCst);
        if self.armed.load(Ordering::SeqCst) {
            if self
                .awaiting_first_seq_on_tick
                .swap(false, Ordering::SeqCst)
            {
                return Some(cur);
            }
            if self.armed.swap(false, Ordering::SeqCst) {
                self.panicked_once.store(true, Ordering::SeqCst);
                panic!("模拟剪贴板文件读取任务 panic，用于验证 JoinError 跳过分支");
            }
        }
        Some(cur)
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, InfraError> {
        if self.panicked_once.load(Ordering::SeqCst) {
            self.recovered_after_panic.store(true, Ordering::SeqCst);
        }
        Ok(Vec::new())
    }
}

/// 独立文本剪贴板后端，与 `LockFreePanicSysBackend` 共享序列号并观测是否发生 `JoinError` 落穿。
struct ObservedTextBackend {
    seq: Arc<AtomicU64>,
    text_slot: Mutex<Option<ClipboardPayload>>,
    sys: Arc<LockFreePanicSysBackend>,
}

impl ClipboardBackend for ObservedTextBackend {
    /// 记录 `seq == 1` 已进入文本读取，证明首拍已完成 `spawn_blocking` 检查并退出文件轮询分支，
    /// 避免在首拍在途时武装 panic 触发竞态。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        if self.seq.load(Ordering::SeqCst) == 1 {
            self.sys.initial_poll_seen.store(true, Ordering::SeqCst);
        }
        if self.sys.panicked_once.load(Ordering::SeqCst)
            && !self.sys.recovered_after_panic.load(Ordering::SeqCst)
        {
            self.sys
                .fell_through_before_recovery
                .store(true, Ordering::SeqCst);
        }
        Ok(self
            .text_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        *self.text_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::SeqCst))
    }
}

/// 验证旧版 `collect_offered_clipboard_files_since` 的读取失败不推游标、发送失败同序列号重试、
/// `Empty` 清空敏感白名单以及成功发送后重置 `last_sent`（`文本 A → 文件 → 文本 A`）。
#[test]
fn legacy_collect_offered_files_since_retries_and_resets_text_dedup() -> TestResult {
    let temp = TempDir::new()?;
    let cfg_root = temp.path().join("cfg");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&cfg_root)?;
    std::fs::create_dir_all(&work)?;
    let shared = work.join("report.txt");
    let vault = cfg_root.join("vault.toml");
    std::fs::write(&shared, b"report")?;
    std::fs::write(&vault, b"secret")?;

    let backend = Arc::new(FaultInjectingFilesBackend::new(10));
    backend.copy_files(10, vec![shared.clone(), vault.clone()]);
    let clipboard = SystemClipboardPort::with_backend(backend.clone());
    let file_guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: vec![cfg_root],
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: false,
    });

    let mut last_files_seq = None;
    let mut last_polled_seq = Some(9);
    let outbound = ClipboardOutboundGuard::new();
    let text_a = blake3::hash(b"T:alpha");
    let mut last_sent = Some((outbound.generation(), text_a));

    // 1. 读取失败返回 RetryLater，绝不推进游标，也不写入白名单。
    backend.fail_files_once.store(true, Ordering::Release);
    let mut candidate = last_files_seq;
    assert_eq!(
        collect_offered_clipboard_files_since(&clipboard, &mut candidate, Some(&file_guard)),
        LegacyClipboardFilesOutcome::RetryLater
    );
    assert_eq!(candidate, None);
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_err()
    );

    // 2. 模拟首次发送失败：未提交 `last_files_seq`/`last_polled_seq`，同序列号下一拍必须仍可重新采集。
    let mut attempt1 = last_files_seq;
    match collect_offered_clipboard_files_since(&clipboard, &mut attempt1, Some(&file_guard)) {
        LegacyClipboardFilesOutcome::Offered(files) => {
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_name, "report.txt");
        }
        other => panic!("期望首次采集返回 Offered，收到 {other:?}"),
    }
    assert_eq!(attempt1, Some(10));
    // 模拟发送失败：不更新 last_files_seq / last_polled_seq / last_sent。
    assert_eq!(last_files_seq, None);
    assert!(outbound.is_duplicate(last_sent, text_a));

    let mut attempt2 = last_files_seq;
    match collect_offered_clipboard_files_since(&clipboard, &mut attempt2, Some(&file_guard)) {
        LegacyClipboardFilesOutcome::Offered(files) => {
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_name, "report.txt");
        }
        other => panic!("发送失败后同序列号必须可重新采集，收到 {other:?}"),
    }
    assert!(
        file_guard
            .authorize(&vault, FileAccessOperation::ReadDownload)
            .is_err()
    );

    // 3. 发送成功后统一提交双游标并重置文本去重缓存。
    commit_file_offer_sent(
        &mut last_files_seq,
        &mut last_polled_seq,
        &mut last_sent,
        attempt2,
        Some(10),
    );
    assert_eq!(last_files_seq, Some(10));
    assert_eq!(last_polled_seq, Some(10));
    assert!(last_sent.is_none());
    assert!(!outbound.is_duplicate(last_sent, text_a));

    // 4. 全敏感文件批次返回 Empty、推进游标并清空旧白名单。
    backend.copy_files(11, vec![vault]);
    let mut filtered_cursor = last_files_seq;
    assert_eq!(
        collect_offered_clipboard_files_since(&clipboard, &mut filtered_cursor, Some(&file_guard)),
        LegacyClipboardFilesOutcome::Empty
    );
    assert_eq!(filtered_cursor, Some(11));
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_err()
    );
    Ok(())
}

/// 验证 `prepare_offered_clipboard_files_since` 与白名单提交彻底分离，且慢读后状态门禁拦截失配状态。
#[test]
fn prepare_commit_whitelist_separation_and_post_read_gate() -> TestResult {
    let temp = TempDir::new()?;
    let old_file = temp.path().join("old.txt");
    let new_file = temp.path().join("new.txt");
    std::fs::write(&old_file, b"old")?;
    std::fs::write(&new_file, b"new")?;

    let file_guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: Vec::new(),
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: false,
    });
    let accepted_old = file_guard.replace_clipboard_offered_files(std::slice::from_ref(&old_file));
    assert_eq!(accepted_old.len(), 1);

    let backend = Arc::new(FaultInjectingFilesBackend::new(20));
    backend.copy_files(20, vec![new_file.clone()]);
    let clipboard = SystemClipboardPort::with_backend(backend);

    let mut cursor = None;
    let prepared =
        match prepare_offered_clipboard_files_since(&clipboard, &mut cursor, Some(&file_guard)) {
            PreparedLegacyClipboardFilesOutcome::Prepared(prep) => prep,
            other => panic!("期望返回 Prepared，收到 {other:?}"),
        };
    assert_eq!(prepared.files().len(), 1);
    assert!(
        file_guard
            .authorize(&old_file, FileAccessOperation::ReadDownload)
            .is_ok()
    );
    assert!(
        file_guard
            .authorize(&new_file, FileAccessOperation::ReadDownload)
            .is_err(),
        "prepare 阶段绝不得修改白名单"
    );

    assert_eq!(
        evaluate_clipboard_slow_read_gate(false, Some(20), Some(20)),
        ClipboardPostReadGate::Cancelled
    );
    assert_eq!(
        evaluate_clipboard_slow_read_gate(true, Some(20), Some(21)),
        ClipboardPostReadGate::RetryLater
    );
    assert_eq!(
        evaluate_clipboard_slow_read_gate(true, Some(20), Some(20)),
        ClipboardPostReadGate::Proceed
    );

    prepared.commit_whitelist(Some(&file_guard));
    assert!(
        file_guard
            .authorize(&new_file, FileAccessOperation::ReadDownload)
            .is_ok(),
        "显式 commit_whitelist 后新文件必须获准下载"
    );
    assert!(
        file_guard
            .authorize(&old_file, FileAccessOperation::ReadDownload)
            .is_err(),
        "新白名单提交必须原子替换旧白名单"
    );
    Ok(())
}

/// 验证真实主控端发送泵在 `spawn_blocking` 返回 `JoinError`（panic）时跳过本轮、
/// 绝不落入文本分支或推进游标，且下一拍恢复后仍能把最新剪贴板内容送达被控端。
#[tokio::test]
async fn viewer_pump_skips_spawn_blocking_join_error_and_recovers_next_tick() -> TestResult {
    let host_backend = Arc::new(MemoryClipboardBackend::new());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let shared_seq = Arc::new(AtomicU64::new(1));
    let sys_backend = Arc::new(LockFreePanicSysBackend::new(Arc::clone(&shared_seq)));
    let text_backend = Arc::new(ObservedTextBackend {
        seq: Arc::clone(&shared_seq),
        text_slot: Mutex::new(None),
        sys: Arc::clone(&sys_backend),
    });
    let viewer_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(text_backend.clone()));
    let viewer_sys = Arc::new(SystemClipboardPort::with_backend(sys_backend.clone()));
    let harness = ClipboardHarness::connect(
        host_clip,
        viewer_clip,
        Some(viewer_sys),
        Arc::new(|_| {
            Ok(Box::new(OrderedInjector {
                log: Arc::new(Mutex::new(Vec::new())),
            }))
        }),
    )
    .await?;

    // 确定性等待对端扩展能力握手到位且首拍 seq == 1 已完整退出轮询分支，再在锁外注入单次 panic，
    // 消除固定 sleep 在慢速 CI 上的首拍竞态，确保下一拍必然进入文件供给 spawn_blocking 并触发 JoinError。
    let caps_deadline = Instant::now() + Duration::from_secs(3);
    let mut caps_ready = false;
    while Instant::now() < caps_deadline {
        if harness
            .viewer
            .remote_capabilities_ext()
            .is_some_and(|ext| ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE))
        {
            caps_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        caps_ready,
        "等待对端 remote_capabilities_ext(FEAT_BIDIR_VIRTUAL_FILE_TREE) 超时"
    );
    let initial_poll_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < initial_poll_deadline {
        if sys_backend.initial_poll_seen.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        sys_backend.initial_poll_seen.load(Ordering::SeqCst),
        "等待主控端剪贴板泵完成首拍 seq == 1 轮询超时"
    );
    let expected = ClipboardPayload::Text("after-join-error-recovery".to_owned());
    *text_backend
        .text_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(expected.clone());
    sys_backend.arm_next_blocking_panic();
    shared_seq.store(2, Ordering::SeqCst);

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut delivered = false;
    while Instant::now() < deadline {
        if host_backend.read_raw().ok().flatten().as_ref() == Some(&expected) {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    harness.shutdown().await;

    assert!(
        sys_backend.panicked_once.load(Ordering::SeqCst),
        "测试未触发 spawn_blocking panic"
    );
    assert!(
        !sys_backend
            .fell_through_before_recovery
            .load(Ordering::SeqCst),
        "spawn_blocking 发生 JoinError 后不得落入文本分支"
    );
    assert!(
        delivered,
        "spawn_blocking 发生 JoinError 后未跳过本轮并在下一拍恢复同步"
    );
    Ok(())
}

/// 仅记录主控端下发剪贴板写入的宿主后端（`read_raw` 恒为空，避免宿主回声覆盖测试序列号）。
#[derive(Default)]
struct RecordingHostClipboardBackend {
    writes: Mutex<Vec<ClipboardPayload>>,
}

impl ClipboardBackend for RecordingHostClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(None)
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.writes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(payload.clone());
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(1)
    }
}

/// 混合格式（`CF_HDROP + CF_UNICODETEXT`）桌面会话回归：
/// 已供给文件序列号上按下粘贴前抢同步不得重发同序列文本，而新文本序列号仍须正常送达被控端。
#[tokio::test]
async fn desktop_prepaste_skips_offered_file_seq_and_syncs_new_text_seq() -> TestResult {
    assert!(should_skip_poll_for_same_seq(Some(10), Some(10)));
    assert!(!should_skip_poll_for_same_seq(Some(0), Some(0)));
    assert!(!should_skip_poll_for_same_seq(Some(11), Some(10)));
    assert!(!should_skip_poll_for_same_seq(None, Some(10)));

    assert!(should_skip_pre_paste_for_offered_files(Some(10), 10));
    assert!(!should_skip_pre_paste_for_offered_files(Some(0), 0));
    assert!(!should_skip_pre_paste_for_offered_files(Some(11), 10));
    assert!(!should_skip_pre_paste_for_offered_files(None, 10));

    let temp = TempDir::new()?;
    let shared_file = temp.path().join("bundle.txt");
    std::fs::write(&shared_file, b"bundle")?;

    let host_backend = Arc::new(RecordingHostClipboardBackend::default());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let viewer_backend = Arc::new(FaultInjectingFilesBackend::new(1));
    let mixed_text = ClipboardPayload::Text(shared_file.to_string_lossy().into_owned());
    let viewer_sys = Arc::new(SystemClipboardPort::with_backend(viewer_backend.clone()));
    let injected_keys = Arc::new(Mutex::new(Vec::new()));
    let injector_log = Arc::clone(&injected_keys);
    let harness = ClipboardHarness::connect(
        host_clip,
        Arc::clone(&viewer_sys) as Arc<dyn ClipboardPort>,
        Some(Arc::clone(&viewer_sys)),
        Arc::new(move |_| {
            Ok(Box::new(OrderedInjector {
                log: Arc::clone(&injector_log),
            }))
        }),
    )
    .await?;

    // 等待对端扩展能力握手到位，避免首拍在 `remote_capabilities_ext` 尚未抵达前落入纯文本分支。
    let caps_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < caps_deadline {
        if harness
            .viewer
            .remote_capabilities_ext()
            .is_some_and(|ext| ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 模拟用户在剪贴板写入混合格式（`CF_HDROP + CF_UNICODETEXT`，序列号 10）：
    // 先确认真实发出文件供给并置位 `last_offered_file_seq == 10`，随后通过真实可靠按键输入消费
    // `pending_pre_paste` 并触发 FIFO 泵执行 `paste_sync_now`，验证不重发同序列文本。
    *viewer_backend
        .text_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(mixed_text.clone());
    viewer_backend.copy_files(10, vec![shared_file]);
    let offer_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < offer_deadline {
        if harness.viewer.last_offered_file_seq() == 10 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let observed_file_seq = harness.viewer.last_offered_file_seq();
    tokio::time::sleep(Duration::from_millis(350)).await;
    harness.bridge.pre_paste_clipboard_sync();
    harness
        .bridge
        .send_reliable_input(ReliableInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::CTRL),
        })?;
    let key1_deadline = Instant::now() + Duration::from_secs(2);
    while injected_keys
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_empty()
    {
        assert!(
            Instant::now() < key1_deadline,
            "seq 10 粘贴按键未抵达被控端（未能确认 paste_sync_now 已执行）"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let writes_during_file_seq = host_backend
        .writes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();

    // 切到真实新文本序列号 11 后，同样发送真实可靠按键触发 `paste_sync_now`，必须正常送达并清零。
    let deadline = Instant::now() + Duration::from_secs(2);
    let fresh_text = ClipboardPayload::Text("fresh-text-seq-11".to_owned());
    *viewer_backend
        .text_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(fresh_text.clone());
    viewer_backend.copy_files(11, Vec::new());
    harness.bridge.pre_paste_clipboard_sync();
    harness
        .bridge
        .send_reliable_input(ReliableInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::CTRL),
        })?;
    let mut delivered_fresh = false;
    while Instant::now() < deadline {
        let key_count = injected_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        if key_count >= 2
            && host_backend
                .writes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&fresh_text)
            && harness.viewer.last_offered_file_seq() == 0
        {
            delivered_fresh = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    harness.shutdown().await;

    assert_eq!(
        observed_file_seq, 10,
        "混合格式首拍必须真实发出文件供给并记录序列号 10"
    );
    assert!(
        !writes_during_file_seq.contains(&mixed_text),
        "已供给文件序列号 10 上的轮询与粘贴前抢同步不得重发同序列混合文本，收到：{writes_during_file_seq:?}"
    );
    assert!(
        delivered_fresh,
        "新文本序列号 11 必须正常抢同步/轮询送达被控端并清零 last_offered_file_seq"
    );
    Ok(())
}

/// 一次性同步门闩，用于在阻塞剪贴板后端线程内精确编排 T1–T6 抢同步/文件供给竞态。
struct OneShotBarrier {
    armed: AtomicBool,
    entered: Mutex<bool>,
    entered_cv: std::sync::Condvar,
    released: Mutex<bool>,
    released_cv: std::sync::Condvar,
}

impl OneShotBarrier {
    fn disarmed() -> Self {
        Self {
            armed: AtomicBool::new(false),
            entered: Mutex::new(false),
            entered_cv: std::sync::Condvar::new(),
            released: Mutex::new(false),
            released_cv: std::sync::Condvar::new(),
        }
    }

    fn arm(&self) {
        *self.entered.lock().unwrap_or_else(|p| p.into_inner()) = false;
        *self.released.lock().unwrap_or_else(|p| p.into_inner()) = false;
        self.armed.store(true, Ordering::Release);
    }

    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn pause_once(&self) {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return;
        }
        *self.entered.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.entered_cv.notify_all();
        let mut released = self.released.lock().unwrap_or_else(|p| p.into_inner());
        while !*released {
            let (guard, timeout) = self
                .released_cv
                .wait_timeout(released, Duration::from_secs(3))
                .unwrap_or_else(|p| p.into_inner());
            released = guard;
            if timeout.timed_out() {
                break;
            }
        }
    }

    fn wait_entered(&self) {
        let mut entered = self.entered.lock().unwrap_or_else(|p| p.into_inner());
        while !*entered {
            let (guard, timeout) = self
                .entered_cv
                .wait_timeout(entered, Duration::from_secs(3))
                .unwrap_or_else(|p| p.into_inner());
            entered = guard;
            assert!(!timeout.timed_out(), "等待进入测试屏障超时");
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.released_cv.notify_all();
    }
}

/// 面向桌面 T1–T6 确定性竞态验证的可控屏障混合剪贴板后端。
///
/// 关键设计：文件轮询屏障不在 `read_files_raw()` 内阻塞（否则仍持有 `SystemClipboardPort::guard` 会挡住
/// 抢同步进入 `read_raw()`），而是等 `poll_changed_files_since` 释放 `guard` 后，在 `evaluate_clipboard_slow_read_gate`
/// 的 `change_sequence()` 复核点精确拦住文件供给线程。
struct BarrierMixedDesktopBackend {
    seq: AtomicU64,
    text_slot: Mutex<Option<ClipboardPayload>>,
    files_slot: Mutex<Vec<std::path::PathBuf>>,
    poll_thread: Mutex<Option<std::thread::ThreadId>>,
    skip_poll_seq_calls: AtomicU64,
    file_barrier: Arc<OneShotBarrier>,
    prepaste_barrier: Arc<OneShotBarrier>,
}

impl ClipboardBackend for BarrierMixedDesktopBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.prepaste_barrier.pause_once();
        Ok(self
            .text_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        *self.text_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        let should_pause = {
            let mut slot = self.poll_thread.lock().unwrap_or_else(|p| p.into_inner());
            if *slot == Some(std::thread::current().id()) {
                if self.skip_poll_seq_calls.load(Ordering::Acquire) > 0 {
                    self.skip_poll_seq_calls.fetch_sub(1, Ordering::AcqRel);
                    false
                } else {
                    *slot = None;
                    true
                }
            } else {
                false
            }
        };
        if should_pause {
            self.file_barrier.pause_once();
        }
        Some(self.seq.load(Ordering::SeqCst))
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, InfraError> {
        let files = self
            .files_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if !files.is_empty() && self.file_barrier.is_armed() {
            // 跳过 `poll_changed_files_since` 内部持锁复核的那一次 `change_sequence()`，
            // 精确拦在锁外 `evaluate_clipboard_slow_read_gate` 复核点。
            self.skip_poll_seq_calls.store(1, Ordering::Release);
            *self.poll_thread.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(std::thread::current().id());
        }
        Ok(files)
    }
}

/// 确定性 T1–T6 屏障回归（桌面会话 `paste_sync_now`）：
/// 抢同步在 `last_offered_file_seq == 0` 时启动并卡在读取屏障，期间文件供给完成 seq 10 下发并写入
/// `last_offered_file_seq = 10`；释放抢同步屏障后，会话仲裁锁必须拦截 `ClipboardUpdate`，绝不撤销挂载。
#[tokio::test]
async fn desktop_prepaste_arbiter_blocks_stale_text_after_concurrent_file_offer() -> TestResult {
    use nndesk_infrastructure::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;

    let temp = TempDir::new()?;
    let shared_file = temp.path().join("desktop_raced.txt");
    std::fs::write(&shared_file, b"desktop-raced")?;

    let host_backend = Arc::new(RecordingHostClipboardBackend::default());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let file_barrier = Arc::new(OneShotBarrier::disarmed());
    let prepaste_barrier = Arc::new(OneShotBarrier::disarmed());
    let viewer_backend = Arc::new(BarrierMixedDesktopBackend {
        seq: AtomicU64::new(1),
        text_slot: Mutex::new(None),
        files_slot: Mutex::new(Vec::new()),
        poll_thread: Mutex::new(None),
        skip_poll_seq_calls: AtomicU64::new(0),
        file_barrier: Arc::clone(&file_barrier),
        prepaste_barrier: Arc::clone(&prepaste_barrier),
    });
    let viewer_sys = Arc::new(SystemClipboardPort::with_backend(viewer_backend.clone()));
    let injected_keys = Arc::new(Mutex::new(Vec::new()));
    let injector_log = Arc::clone(&injected_keys);
    let harness = ClipboardHarness::connect(
        host_clip,
        Arc::clone(&viewer_sys) as Arc<dyn ClipboardPort>,
        Some(Arc::clone(&viewer_sys)),
        Arc::new(move |_| {
            Ok(Box::new(OrderedInjector {
                log: Arc::clone(&injector_log),
            }))
        }),
    )
    .await?;

    let caps_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < caps_deadline {
        if harness
            .viewer
            .remote_capabilities_ext()
            .is_some_and(|ext| ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // T1: 装载 seq 10 混合剪贴板并拦住轮询的文件读取，保证此时 last_offered_file_seq == 0。
    let mixed_text = ClipboardPayload::Text(shared_file.to_string_lossy().into_owned());
    file_barrier.arm();
    prepaste_barrier.arm();
    *viewer_backend
        .text_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(mixed_text.clone());
    *viewer_backend
        .files_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = vec![shared_file];
    viewer_backend.seq.store(10, Ordering::SeqCst);

    let fb = Arc::clone(&file_barrier);
    tokio::task::spawn_blocking(move || fb.wait_entered()).await?;
    assert_eq!(harness.viewer.last_offered_file_seq(), 0);

    // T2: 经真实可靠按键消费 pending_pre_paste，让 paste_sync_now 通过前置判断并停在读取屏障。
    harness.bridge.pre_paste_clipboard_sync();
    harness
        .bridge
        .send_reliable_input(ReliableInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::CTRL),
        })?;
    let pb = Arc::clone(&prepaste_barrier);
    tokio::task::spawn_blocking(move || pb.wait_entered()).await?;
    let prepaste_blocked_at = Instant::now();

    // T3–T4: 放行文件轮询赢得仲裁锁并完成 seq 10 下发。
    file_barrier.release();
    let offer_deadline = Instant::now() + Duration::from_secs(2);
    while harness.viewer.last_offered_file_seq() != 10 {
        assert!(
            Instant::now() < offer_deadline,
            "桌面文件供给未完成 seq 10 下发"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // T5: 在 80ms 抢同步预算内放行读取屏障，确保 paste_sync_now 确实取得载荷并走仲裁锁复核。
    let blocked_elapsed = prepaste_blocked_at.elapsed();
    prepaste_barrier.release();
    assert!(
        blocked_elapsed < PRE_PASTE_SYNC_BUDGET,
        "桌面抢同步屏障释放耗时 {blocked_elapsed:?} 超过预算，无法排除超时早退"
    );

    // T6: 等待按键被注入（证明 paste_sync_now 已跑完）并断言宿主未收到同序列混合文本。
    let key_deadline = Instant::now() + Duration::from_secs(2);
    while injected_keys
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_empty()
    {
        assert!(
            Instant::now() < key_deadline,
            "粘贴按键未在抢同步完成后转发"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let writes = host_backend
        .writes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    harness.shutdown().await;

    assert!(
        !writes.contains(&mixed_text),
        "仲裁锁必须阻止同序列抢同步向被控端发送 ClipboardUpdate，收到：{writes:?}"
    );
    Ok(())
}

/// 验证旧版 `commit_whitelist_with_rollback` 在候选 B 漂移/发送失败时精确保留 A，并在清空后拒绝复活。
#[test]
fn legacy_whitelist_rollback_preserves_a_and_ignores_post_clear_rollback() -> TestResult {
    let temp = TempDir::new()?;
    let file_a = temp.path().join("a.txt");
    let file_b = temp.path().join("b.txt");
    std::fs::write(&file_a, b"alpha")?;
    std::fs::write(&file_b, b"bravo")?;

    let file_guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: Vec::new(),
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: false,
    });
    let backend = Arc::new(FaultInjectingFilesBackend::new(30));
    backend.copy_files(30, vec![file_a.clone()]);
    let clipboard = SystemClipboardPort::with_backend(backend.clone());

    let mut cursor = None;
    let prep_a =
        match prepare_offered_clipboard_files_since(&clipboard, &mut cursor, Some(&file_guard)) {
            PreparedLegacyClipboardFilesOutcome::Prepared(prep) => prep,
            other => panic!("期望 A 返回 Prepared，收到 {other:?}"),
        };
    let _rb_a = prep_a
        .commit_whitelist_with_rollback(Some(&file_guard))
        .expect("rollback A");

    backend.copy_files(31, vec![file_b.clone()]);
    let mut candidate_cursor = cursor;
    let prep_b = match prepare_offered_clipboard_files_since(
        &clipboard,
        &mut candidate_cursor,
        Some(&file_guard),
    ) {
        PreparedLegacyClipboardFilesOutcome::Prepared(prep) => prep,
        other => panic!("期望 B 返回 Prepared，收到 {other:?}"),
    };
    let rb_b = prep_b
        .commit_whitelist_with_rollback(Some(&file_guard))
        .expect("rollback B");
    assert!(file_guard.rollback_clipboard_offered_files(rb_b));
    assert!(
        file_guard
            .authorize(&file_a, FileAccessOperation::ReadDownload)
            .is_ok()
    );
    assert!(
        file_guard
            .authorize(&file_b, FileAccessOperation::ReadDownload)
            .is_err()
    );

    // 清空后晚到回滚不得复活 A。
    let rb_b2 = prep_b
        .commit_whitelist_with_rollback(Some(&file_guard))
        .expect("rollback B2");
    file_guard.clear_clipboard_offered_files();
    assert!(!file_guard.rollback_clipboard_offered_files(rb_b2));
    assert!(
        file_guard
            .authorize(&file_a, FileAccessOperation::ReadDownload)
            .is_err()
    );
    Ok(())
}
