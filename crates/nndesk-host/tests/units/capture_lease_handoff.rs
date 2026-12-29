//! 无头被控端独占采集租约分阶段热交接、失败回滚与同编码色度/位深重建回归测试（Issue #63）。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    FileTransferService, HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator,
    ReliableInputEvent, RemotePowerAction, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
            InputInjector, PixelFormat, ScreenCapturer, VideoEncoder,
        },
        system::HostPowerControlPort,
        transport::PeerAddress,
    },
    tools::VirtualClipboardShelf,
    viewer::handshake::execute_viewer_auth,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, StreamProfile,
    VideoCodecKind,
};
use nndesk_infrastructure::{
    ClipboardOutboundGuard, FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy,
};
use nndesk_media::{
    CodecBackendKind, EncoderBackendChoice, EncoderSelectionOverride, EncoderSelectionRequest,
    HostMediaConfig, HostMediaRunner,
};
use nndesk_transport::{
    AbrConfig, AbrController, EndpointConfig, IrohTransportEndpoint, PeerTransport,
    TransportEndpoint,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use super::{HostProfileUpdate, apply_hot_profile_update, rebuild_media_runner_with_request};
use crate::{
    host_ext_handlers::WebRtcSessionSlot,
    session_control::{ControlContext, ControlRxArgs, SessionControlState},
    session_pumps::{
        SessionPumpDeps, clip_bulk::ClipGate, session_cursor::PrimaryCursorConfig,
        subordinate::SubordinateDisplayMap,
    },
    session_vclip_bridge::HostVirtualClipboardMount,
    shared_peer::SharedPeerTransport,
};

/// 模拟 Windows `IDXGIOutputDuplication` 独占租约状态机：
/// 同一 `display_id` 并发二次打开立即返回 `DXGI_ERROR_ACCESS_DENIED (0x80070005)`。
#[derive(Default)]
struct ExclusiveLeaseState {
    open_displays: HashSet<u16>,
    events: Vec<String>,
    suspend_calls: usize,
    resume_calls: usize,
    open_calls: usize,
}

impl ExclusiveLeaseState {
    fn open(&mut self, display_id: u16) -> Result<(), AppError> {
        self.open_calls += 1;
        if !self.open_displays.insert(display_id) {
            self.events.push(format!("open_denied:{display_id}"));
            return Err(AppError::Media(
                "DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned(),
            ));
        }
        self.events.push(format!("open:{display_id}"));
        Ok(())
    }

    fn release(&mut self, display_id: u16, reason: &str) {
        if self.open_displays.remove(&display_id) {
            self.events.push(format!("{reason}:{display_id}"));
        }
    }
}

/// 绑定独占租约状态机的确定性采集器替身。
struct ExclusiveLeaseCapturer {
    display_id: u16,
    lease_held: bool,
    sent_frame: bool,
    state: Arc<Mutex<ExclusiveLeaseState>>,
}

impl ExclusiveLeaseCapturer {
    fn try_open(display_id: u16, state: Arc<Mutex<ExclusiveLeaseState>>) -> Result<Self, AppError> {
        state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open(display_id)?;
        Ok(Self {
            display_id,
            lease_held: true,
            sent_frame: false,
            state,
        })
    }
}

impl Drop for ExclusiveLeaseCapturer {
    fn drop(&mut self) {
        if self.lease_held {
            self.lease_held = false;
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release(self.display_id, "drop");
        }
    }
}

impl ScreenCapturer for ExclusiveLeaseCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![display_info(0, true), display_info(1, false)])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        if self.display_id == display_id {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.lease_held {
            guard.release(self.display_id, "switch_release");
            self.lease_held = false;
        }
        guard.open(display_id)?;
        self.display_id = display_id;
        self.lease_held = true;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.sent_frame {
            return Ok(CaptureOutcome::Unchanged);
        }
        self.sent_frame = true;
        let width = 160u32;
        let height = 90u32;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![64; (width * height * 4) as usize],
            cursor: None,
        }))
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("DXGI")
    }

    fn suspend_capture_lease(&mut self) -> Result<(), AppError> {
        if !self.lease_held {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.suspend_calls += 1;
        guard.release(self.display_id, "suspend");
        self.lease_held = false;
        Ok(())
    }

    fn resume_capture_lease(&mut self) -> Result<(), AppError> {
        if self.lease_held {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.resume_calls += 1;
        guard.open(self.display_id)?;
        self.lease_held = true;
        self.sent_frame = false;
        Ok(())
    }
}

/// 可配置真实 `negotiated_config()` 降级与关键帧输出的参数化编码器替身。
struct NegotiatedStubEncoder {
    codec: VideoCodecKind,
    hardware: bool,
    config: EncoderConfig,
    negotiated_chroma: ChromaSubsampling,
    negotiated_depth: ColorDepth,
    keyframe: bool,
}

impl VideoEncoder for NegotiatedStubEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.config = cfg.clone();
        Ok(())
    }

    fn negotiated_config(&self) -> Option<EncoderConfig> {
        let mut cfg = self.config.clone();
        cfg.chroma = self.negotiated_chroma;
        cfg.color_depth = self.negotiated_depth;
        Some(cfg)
    }

    fn request_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.keyframe;
        self.keyframe = false;
        out.clear();
        if self.codec == VideoCodecKind::Hevc {
            if is_keyframe {
                out.extend_from_slice(&[
                    0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01, 0, 0,
                    0, 1, 0x26, 0x01,
                ]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01]);
            }
        } else if is_keyframe {
            out.extend_from_slice(&[
                0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x88,
            ]);
        } else {
            out.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]);
        }
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: self.negotiated_depth == ColorDepth::Bit10,
            is_chroma_444: self.negotiated_chroma == ChromaSubsampling::Yuv444,
        })
    }
}

struct NoopPowerControl;

impl HostPowerControlPort for NoopPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }
    fn execute_power_action(&self, _: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_input_locked(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_host_audio_muted(&self, _: bool) -> Result<(), AppError> {
        Ok(())
    }
}

struct NoopInjector;

impl InputInjector for NoopInjector {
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

fn display_info(id: u16, is_primary: bool) -> DisplayInfo {
    DisplayInfo {
        id,
        name: format!(r"\\.\DISPLAY{}", id + 1),
        model_name: Some(format!("Mock-{id}")),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: i32::from(id) * 1920,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

fn hevc_full_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        supports_yuv444: true,
        supports_hdr10: true,
        yuv444_hdr_mutually_exclusive: false,
        max_width: 3840,
        max_height: 2160,
        max_fps: 120,
        supports_virtual_display: true,
        supports_opus_audio: false,
        supports_true_opus: false,
        prefers_constrained_baseline: false,
        audio_output_devices: Vec::new(),
        audio_input_devices: Vec::new(),
    }
}

fn base_enc_cfg(chroma: ChromaSubsampling, color_depth: ColorDepth) -> EncoderConfig {
    EncoderConfig {
        width: 160,
        height: 90,
        target_fps: 30,
        bitrate_kbps: 12_000,
        chroma,
        color_depth,
        intra_refresh: true,
    }
}

fn make_override(
    fail_stage1: Arc<AtomicBool>,
    downgrade_444_to_420: Arc<AtomicBool>,
) -> EncoderSelectionOverride {
    Arc::new(move |candidate| {
        if fail_stage1.load(Ordering::SeqCst) {
            return Err(AppError::Media(
                "stage1 candidate encoder failed".to_owned(),
            ));
        }
        let is_hw = candidate.backend == EncoderBackendChoice::Hardware;
        let backend = if is_hw {
            CodecBackendKind::MfGenericHardware
        } else {
            CodecBackendKind::OpenH264Software
        };
        let negotiated_chroma = if downgrade_444_to_420.load(Ordering::SeqCst) {
            ChromaSubsampling::Yuv420
        } else {
            candidate.config.chroma
        };
        Ok((
            backend,
            Box::new(NegotiatedStubEncoder {
                codec: candidate.codec,
                hardware: is_hw,
                config: candidate.config.clone(),
                negotiated_chroma,
                negotiated_depth: ColorDepth::Bit8,
                keyframe: true,
            }),
        ))
    })
}

struct LeaseTestHarness {
    ctx: Arc<ControlContext>,
    lease_state: Arc<Mutex<ExclusiveLeaseState>>,
    fail_stage1: Arc<AtomicBool>,
    downgrade_444_to_420: Arc<AtomicBool>,
    session_generation: u64,
    viewer_peer: Arc<nndesk_transport::IrohPeerTransport>,
    host_ep: Arc<IrohTransportEndpoint>,
    viewer_ep: Arc<IrohTransportEndpoint>,
}

impl Drop for LeaseTestHarness {
    /// 即使断言 panic 也立即取消会话令牌，避免 tokio runtime 退出时阻塞在 `spawn_blocking` 桥接任务上。
    fn drop(&mut self) {
        self.ctx.cancel.cancel();
    }
}

impl LeaseTestHarness {
    async fn shutdown(self) {
        self.ctx.cancel.cancel();
        self.ctx
            .subordinate_runners
            .shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .await;
        let runner = self
            .ctx
            .media_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
            })
            .await;
        }
        let _ = self
            .ctx
            .peer
            .close("lease test done", Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .viewer_peer
            .close("lease test done", Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .host_ep
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .viewer_ep
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
    }
}

async fn build_harness(initial_codec: VideoCodecKind) -> LeaseTestHarness {
    let lease_state = Arc::new(Mutex::new(ExclusiveLeaseState::default()));
    let fail_stage1 = Arc::new(AtomicBool::new(false));
    let downgrade_444_to_420 = Arc::new(AtomicBool::new(false));
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer ep"),
    );
    let caps = hevc_full_caps();
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "lease-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps.clone(),
                displays: vec![
                    display_info(0, true).to_descriptor(),
                    display_info(1, false).to_descriptor(),
                ],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("build orchestrator"),
    );
    let pin = orchestrator
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin")
        .code()
        .to_owned();
    let host_addr = host_ep.local_peer_address().expect("host addr");
    let orch_accept = Arc::clone(&orchestrator);
    let host_ep_accept = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let peer = host_ep_accept.accept_peer().await.expect("accept peer");
        let peer_arc = Arc::new(peer);
        let transport: Box<dyn nndesk_application::ports::transport::PeerTransport> =
            Box::new(SharedPeerTransport::new(Arc::clone(&peer_arc)));
        let record = orch_accept
            .handle_incoming_peer(
                transport,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("handle incoming peer");
        (peer_arc, record)
    });
    let viewer_peer = Arc::new(
        viewer_ep
            .connect_peer(host_addr.clone(), Instant::now() + Duration::from_secs(5))
            .await
            .expect("connect peer"),
    );
    let viewer_transport: Arc<dyn nndesk_application::ports::transport::PeerTransport> =
        Arc::clone(&viewer_peer) as _;
    let mut initial_profile = StreamProfile::balanced();
    initial_profile.preferred_codec = initial_codec;
    initial_profile.chroma = ChromaSubsampling::Yuv420;
    initial_profile.color_depth = ColorDepth::Bit8;
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_addr.endpoint_id),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: initial_profile,
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.into_bytes(),
        capabilities: caps.clone(),
        client_name: "lease-viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    execute_viewer_auth(
        &viewer_transport,
        &req,
        ShutdownDeadline::from_timeout(Duration::from_secs(5)),
    )
    .await
    .expect("viewer auth");
    viewer_transport
        .send_control(&ControlMessage::UpdateProfile(req.profile))
        .await
        .expect("send initial profile");
    let (host_peer, record) = accept_task.await.expect("join accept");

    let initial_cap = ExclusiveLeaseCapturer::try_open(0, Arc::clone(&lease_state))
        .expect("open initial exclusive lease");
    let initial_enc_cfg = base_enc_cfg(ChromaSubsampling::Yuv420, ColorDepth::Bit8);
    let runner = HostMediaRunner::spawn(
        Box::new(initial_cap),
        Box::new(NegotiatedStubEncoder {
            codec: initial_codec,
            hardware: true,
            config: initial_enc_cfg.clone(),
            negotiated_chroma: ChromaSubsampling::Yuv420,
            negotiated_depth: ColorDepth::Bit8,
            keyframe: true,
        }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 30,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 4,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn initial runner");
    let runner_slot = Arc::new(Mutex::new(Some(runner)));
    let enc_cfg = Arc::new(Mutex::new(initial_enc_cfg));
    let subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&runner_slot), Arc::clone(&enc_cfg));
    subordinate_runners.configure_primary_cursor(PrimaryCursorConfig {
        display_id: 0,
        binding_generation: record.session_generation,
        requested_mode: record.current_profile.cursor_mode,
        backend_label: "DXGI",
        view_only: false,
        peer_supported: false,
        privacy_active: false,
    });
    {
        let guard = runner_slot.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("runner present");
        subordinate_runners
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
    }

    let lease_for_builder = Arc::clone(&lease_state);
    let deps = SessionPumpDeps {
        config_root: None,
        is_system_service: false,
        has_elevated_input_privilege: false,
        viewport_fit: None,
        orchestrator: Arc::clone(&orchestrator),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(NoopPowerControl),
        audio_endpoint: None,
        preferred_virtual_mic: Arc::new(std::sync::RwLock::new(None)),
        terminal_backend: crate::RemoteTerminalBackend::default(),
        default_profile: StreamProfile::balanced(),
        displays: vec![display_info(0, true), display_info(1, false)],
        displays_override: None,
        download_dir: std::env::temp_dir().join("nndesk-lease-host-test"),
        allow_file_transfer: false,
        prefer_hardware_encoder: true,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        capturer_factory: Arc::new(move |display_id, _| {
            Ok(Box::new(ExclusiveLeaseCapturer::try_open(
                display_id,
                Arc::clone(&lease_for_builder),
            )?))
        }),
        injector_factory: Arc::new(|_| Ok(Box::new(NoopInjector))),
        encoder_override: Some(make_override(
            Arc::clone(&fail_stage1),
            Arc::clone(&downgrade_444_to_420),
        )),
        relay_cap_policy_provider: Arc::new(|| nndesk_transport::RelayCapPolicy::PublicDefault),
    };

    let (webrtc_slot, webrtc_ctrl_rx, _) = WebRtcSessionSlot::new();
    let ctx = Arc::new(ControlContext::from(ControlRxArgs {
        app: None,
        deps,
        peer: host_peer,
        webrtc_slot,
        webrtc_ctrl_rx,
        file_guard: Arc::new(HostFileAccessGuard::with_policy(HostFileAccessPolicy {
            forbidden_roots: Vec::new(),
            allowed_roots: None,
            session_trust: FileSessionTrust::AssistPin,
            allow_assist_file_transfer: false,
        })),
        virtual_clip_shelf: Arc::new(VirtualClipboardShelf::new()),
        vclip_mount: Arc::new(HostVirtualClipboardMount::new(None)),
        ext_replied: AtomicBool::new(true),
        orchestrator,
        clipboard: None,
        clipboard_sync_enabled: Arc::new(AtomicBool::new(false)),
        clipboard_outbound: ClipboardOutboundGuard::new(),
        clip_gate: Arc::new(ClipGate::new(false)),
        audio_enabled: Arc::new(AtomicBool::new(false)),
        selected_output_device: Arc::new(Mutex::new(None)),
        selected_input_device: Arc::new(Mutex::new(None)),
        audio_notify: Arc::new(Notify::new()),
        mic_passthrough_enabled: Arc::new(AtomicBool::new(false)),
        voice_intercom_enabled: Arc::new(AtomicBool::new(false)),
        mic_player: Arc::new(Mutex::new(None)),
        control_state: Arc::new(SessionControlState::new(true)),
        system_control: Arc::new(NoopPowerControl),
        media_runner: runner_slot,
        subordinate_runners,
        runner_bridge_cancel: Arc::new(Mutex::new(CancellationToken::new())),
        injector: Arc::new(Mutex::new(Box::new(NoopInjector))),
        abr: Arc::new(Mutex::new(AbrController::new(AbrConfig::from_profile(
            &StreamProfile::balanced(),
        )))),
        active_enc_cfg: enc_cfg,
        active_codec: Arc::new(Mutex::new(initial_codec)),
        active_hw_encode: Arc::new(AtomicBool::new(true)),
        capture_backend: "DXGI",
        peer_capabilities: caps,
        session_id: record.session_id,
        granted_mode: AccessMode::FullControl,
        video_free: false,
        cancel: CancellationToken::new(),
        reclaim_notify: CancellationToken::new(),
        voice_op_lock: Arc::new(AsyncMutex::new(())),
        runner_op_lock: Arc::new(AsyncMutex::new(())),
        input_uipi_blocked: Arc::new(nndesk_application::InputUipiBlockTracker::new()),
        primary_recovery_rx: None,
    }));

    LeaseTestHarness {
        ctx,
        lease_state,
        fail_stage1,
        downgrade_444_to_420,
        session_generation: record.session_generation,
        viewer_peer,
        host_ep,
        viewer_ep,
    }
}

/// 1. 独占采集租约下，无头主屏热重建必须在打开替代采集器前释放旧租约并在同屏成功接管。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn primary_staged_handoff_releases_old_lease_before_opening_replacement() {
    let harness = build_harness(VideoCodecKind::H264).await;
    let old_id = harness
        .ctx
        .media_runner
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .runner_id();
    let req = EncoderSelectionRequest::new(
        VideoCodecKind::Hevc,
        base_enc_cfg(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
        true,
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        nndesk_application::ports::media::H264ProfileHint::High,
    );
    let negotiated =
        rebuild_media_runner_with_request(&harness.ctx, req, 0, false, None, None, false)
            .await
            .expect("staged handoff should succeed on exclusive display");
    assert_eq!(negotiated.selected_codec, VideoCodecKind::Hevc);
    let new_id = harness
        .ctx
        .media_runner
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .runner_id();
    assert_ne!(new_id, old_id);
    {
        let state = harness.lease_state.lock().unwrap();
        assert!(state.suspend_calls >= 1);
        assert!(state.open_displays.contains(&0));
        assert!(!state.events.iter().any(|e| e.starts_with("open_denied:")));
        let suspend_pos = state.events.iter().position(|e| e == "suspend:0").unwrap();
        let second_open_pos = state
            .events
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, e)| (e == "open:0").then_some(i))
            .unwrap();
        assert!(suspend_pos < second_open_pos);
    }
    harness.shutdown().await;
}

/// 2. Stage 1 候选编码器构造失败时，旧运行器绝不应被暂停且已提交状态保持不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stage1_candidate_encoder_failure_leaves_old_runner_untouched() {
    let harness = build_harness(VideoCodecKind::H264).await;
    harness.fail_stage1.store(true, Ordering::SeqCst);
    let old_id = harness
        .ctx
        .media_runner
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .runner_id();
    let req = EncoderSelectionRequest::new(
        VideoCodecKind::Hevc,
        base_enc_cfg(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
        true,
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        nndesk_application::ports::media::H264ProfileHint::High,
    );
    let err = rebuild_media_runner_with_request(&harness.ctx, req, 0, false, None, None, false)
        .await
        .expect_err("stage1 failure must propagate");
    assert!(err.to_string().contains("stage1") || err.to_string().contains("编码器"));
    {
        let state = harness.lease_state.lock().unwrap();
        assert_eq!(state.suspend_calls, 0);
        assert_eq!(state.resume_calls, 0);
        assert_eq!(state.open_calls, 1);
    }
    assert_eq!(
        harness
            .ctx
            .media_runner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .runner_id(),
        old_id
    );
    assert_eq!(
        *harness.ctx.active_codec.lock().unwrap(),
        VideoCodecKind::H264
    );
    harness.shutdown().await;
}

/// 3. 提交围栏（revision fence）拒绝时，必须先销毁候选运行器释放租约，再恢复旧运行器。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revision_fence_failure_shuts_down_candidate_before_resuming_old_lease() {
    let harness = build_harness(VideoCodecKind::H264).await;
    let old_id = harness
        .ctx
        .media_runner
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .runner_id();
    let mut profile_a = StreamProfile::balanced();
    profile_a.preferred_codec = VideoCodecKind::Hevc;
    let tx_a = harness
        .ctx
        .orchestrator
        .handle_profile_update_control(harness.ctx.session_id, &profile_a)
        .expect("tx A");
    let mut profile_b = StreamProfile::balanced();
    profile_b.preferred_codec = VideoCodecKind::H264;
    profile_b.target_fps = 90;
    let _tx_b = harness
        .ctx
        .orchestrator
        .handle_profile_update_control(harness.ctx.session_id, &profile_b)
        .expect("tx B");
    let req = EncoderSelectionRequest::new(
        VideoCodecKind::Hevc,
        base_enc_cfg(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
        true,
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        nndesk_application::ports::media::H264ProfileHint::High,
    );
    let _err = rebuild_media_runner_with_request(
        &harness.ctx,
        req,
        0,
        false,
        None,
        Some(HostProfileUpdate::new(harness.session_generation, tx_a)),
        false,
    )
    .await
    .expect_err("stale revision fence must fail");
    assert_eq!(
        harness
            .ctx
            .media_runner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .runner_id(),
        old_id
    );
    assert_eq!(
        *harness.ctx.active_codec.lock().unwrap(),
        VideoCodecKind::H264
    );
    {
        let state = harness.lease_state.lock().unwrap();
        assert_eq!(state.suspend_calls, 1);
        assert_eq!(state.resume_calls, 1);
        assert!(!state.events.iter().any(|e| e.starts_with("open_denied:")));
        assert_eq!(
            state.events,
            vec!["open:0", "suspend:0", "open:0", "drop:0", "open:0"]
        );
    }
    harness.shutdown().await;
}

/// 4. 同编码（HEVC）仅切换色度 4:4:4 时必须走热重建路径并诚实发布编码器 `negotiated_config()` 的降级结果。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_codec_chroma_change_rebuilds_and_publishes_negotiated_downgrade() {
    let harness = build_harness(VideoCodecKind::Hevc).await;
    harness.downgrade_444_to_420.store(true, Ordering::SeqCst);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::Hevc;
    profile.chroma = ChromaSubsampling::Yuv444;
    profile.color_depth = ColorDepth::Bit8;
    let tx = harness
        .ctx
        .orchestrator
        .handle_profile_update_control(harness.ctx.session_id, &profile)
        .expect("begin profile tx");
    let update = HostProfileUpdate::new(harness.session_generation, tx);
    apply_hot_profile_update(&harness.ctx, &update).await;

    {
        let state = harness.lease_state.lock().unwrap();
        assert!(state.suspend_calls >= 1);
        assert!(state.open_calls >= 2);
        assert!(!state.events.iter().any(|e| e.starts_with("open_denied:")));
    }
    let committed_chroma = harness
        .ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == harness.ctx.session_id)
        .expect("session record")
        .negotiated
        .chroma;
    assert_eq!(committed_chroma, ChromaSubsampling::Yuv420);
    assert_eq!(
        harness.ctx.active_enc_cfg.lock().unwrap().chroma,
        ChromaSubsampling::Yuv420
    );
    harness.shutdown().await;
}
