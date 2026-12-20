//! 被控端软编钳制/切屏一致性回归测试。
//!
//! @author kongweiguang

#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator, VirtualDisplayMode,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    StreamProfile, VideoCodecKind,
};
use support::MemoryEndpoint;

#[derive(Default)]
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

#[derive(Default)]
struct SimpleVddPort {
    next_id: AtomicU16,
    active: Mutex<Vec<VirtualDisplayHandle>>,
}

impl VirtualDisplayPort for SimpleVddPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 200;
        let h = VirtualDisplayHandle::with_slot_mode(id, spec.slot, spec.mode, format!("vdd-{id}"));
        self.active.lock().expect("lock").push(h.clone());
        Ok(h)
    }

    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.active
            .lock()
            .expect("lock")
            .retain(|item| item.token != handle.token);
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.active.lock().expect("lock").clear();
        Ok(())
    }
}

fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("显示屏 {}", id + 1),
        model_name: Some(format!("DELL-{id}")),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        x: i32::from(id) * 2560,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

#[tokio::test]
async fn host_software_codec_clamp_and_virtual_display_switch_keep_negotiated_invariants() {
    let viewer_id = EndpointIdentity::parse("nndesk_v3_clamp_viewer_0123").expect("id");
    let host_id = EndpointIdentity::parse("nndesk_v3_clamp_host_012345").expect("id");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::Hevc, VideoCodecKind::H264];
    caps.supports_yuv444 = true;
    caps.supports_hdr10 = true;
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2160;
    caps.max_fps = 144;

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "clamp-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps.clone(),
                displays: vec![physical_display(0, true), physical_display(1, false)],
                default_profile: StreamProfile::office_true_color(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(Arc::new(SimpleVddPort::default())),
        )
        .expect("host"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], now, 600, false)
        .expect("pin");

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::office_true_color(),
    )
    .expect("viewer");

    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::office_true_color(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: caps,
                client_name: "ClampViewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("connect");

    let record = accept_task.await.expect("record");
    assert_eq!(record.negotiated.selected_codec, VideoCodecKind::Hevc);
    assert_eq!(record.negotiated.chroma, ChromaSubsampling::Yuv444);

    let mut injector = NoopInjector;

    // 1. 挂载虚拟屏（此时 orchestrator.displays 尚未刷新该新屏 id=200）：negotiated.display_id 必须同步为 200 绝不闪回 0
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("attach vdd");

    // 2. 关闭硬件编解码（强制软编）后再发送 UpdateProfile(Hevc + Yuv444)：必须持续钳制在 H264 + Yuv420 + Bit8 且保持 display_id = 200
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SetHardwareCodec { enabled: false },
        &mut injector,
    )
    .expect("disable hw codec");

    let mut custom_req = StreamProfile::office_true_color();
    custom_req.target_fps = 120;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::UpdateProfile(custom_req),
        &mut injector,
    )
    .expect("update profile while sw codec");

    let sw_neg = host
        .active_sessions()
        .into_iter()
        .find(|s| s.session_id == record.session_id)
        .expect("active session")
        .negotiated;
    assert_eq!(sw_neg.selected_codec, VideoCodecKind::H264);
    assert_eq!(sw_neg.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(sw_neg.color_depth, ColorDepth::Bit8);
    assert_eq!(sw_neg.display_id, 200);
    assert!(
        sw_neg
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("软编解码"))
    );

    // 3. 重新开启硬件编解码：自动按 current_profile 恢复 Hevc + Yuv444
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SetHardwareCodec { enabled: true },
        &mut injector,
    )
    .expect("re-enable hw codec");
    let hw_neg = host
        .active_sessions()
        .into_iter()
        .find(|s| s.session_id == record.session_id)
        .expect("active session")
        .negotiated;
    assert_eq!(hw_neg.selected_codec, VideoCodecKind::Hevc);
    assert_eq!(hw_neg.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(hw_neg.display_id, 200);
}
