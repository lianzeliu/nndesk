//! 远程画布键鼠捕获归还、阻断弹层输入隔离、弹层期本地快捷键放行与会话终态浮层清理回归测试。
//!
//! @author kongweiguang

use nndesk_application::{
    IdrReason, MacKeyMapping, ReliableInputEvent, RemotePowerAction, ViewerSessionSnapshot,
    ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{
    AccessMode, DeviceOs, EndpointIdentity, SessionGeneration, SessionId, SessionPhase,
    StreamProfile, TelemetrySnapshot,
};
use nndesk_ui::{
    FullscreenHudState, InputBridge, LocalShortcutAction, SessionCommandBridge,
    gpui_kit::{Keystroke, Modifiers},
    session::{
        TopbarPopover,
        capabilities::sync_input_bridge_from_snapshot_with_overlay,
        capture_policy::{
            CanvasCaptureInput, OverlayKeyDecision, can_open_session_topbar_popovers,
            clear_all_session_overlays, resolve_canvas_capture, resolve_overlay_key_decision,
            should_forward_remote_pointer_or_modifiers,
        },
        control_center::ControlCenterState,
    },
};

/// 仅实现必填方法与 `mac_key_mapping` 的最小测试桥接桩，用于锁定快照轮询捕获态守卫。
struct CaptureSyncBridgeStub {
    mapping: MacKeyMapping,
}

macro_rules! stub_ok_methods {
    ($(fn $name:ident(&self $(, $arg:ident : $ty:ty)*) -> $ret:ty = $val:expr;)*) => {
        $(fn $name(&self $(, $arg : $ty)*) -> $ret { $val })*
    };
}

impl SessionCommandBridge for CaptureSyncBridgeStub {
    stub_ok_methods! {
        fn send_reliable_input(&self, _e: ReliableInputEvent) -> Result<(), String> = Ok(());
        fn send_mouse_move(&self, _d: u16, _x: u16, _y: u16) -> Result<(), String> = Ok(());
        fn send_mouse_relative(&self, _dx: i16, _dy: i16) -> Result<(), String> = Ok(());
        fn release_all_modifiers(&self) -> Result<(), String> = Ok(());
        fn switch_display(&self, _id: u16) -> Result<(), String> = Ok(());
        fn request_virtual_display(&self, _s: VirtualDisplaySpec) -> Result<(), String> = Ok(());
        fn restore_physical_displays(&self) -> Result<(), String> = Ok(());
        fn update_profile(&self, _p: StreamProfile) -> Result<(), String> = Ok(());
        fn request_idr(&self, _r: IdrReason) -> Result<(), String> = Ok(());
        fn set_privacy_screen(&self, _e: bool) -> Result<(), String> = Ok(());
        fn set_lock_remote_input(&self, _l: bool) -> Result<(), String> = Ok(());
        fn set_host_muted(&self, _m: bool) -> Result<(), String> = Ok(());
        fn set_mic_passthrough(&self, _e: bool) -> Result<(), String> = Ok(());
        fn set_always_on_top(&self, _e: bool) -> Result<(), String> = Ok(());
        fn send_power_action(&self, _a: RemotePowerAction) -> Result<(), String> = Ok(());
        fn capture_screenshot(&self) -> Result<String, String> = Ok(String::new());
        fn export_diagnostics(&self) -> Result<String, String> = Ok(String::new());
        fn upload_dropped_files(&self, _p: Vec<String>) -> Result<(), String> = Ok(());
        fn open_file_transfer(&self) -> Result<(), String> = Ok(());
        fn open_port_forward(&self) -> Result<(), String> = Ok(());
        fn reconnect(&self) -> Result<(), String> = Ok(());
        fn disconnect(&self, _r: &str) -> Result<(), String> = Ok(());
    }

    fn mac_key_mapping(&self) -> MacKeyMapping {
        self.mapping
    }
}

/// 构造最小推流态 `ViewerSessionSnapshot` 测试夹具。
fn make_streaming_snapshot() -> ViewerSessionSnapshot {
    ViewerSessionSnapshot {
        session_id: SessionId::new(),
        generation: SessionGeneration(1),
        phase: SessionPhase::Streaming,
        target_endpoint: EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("endpoint"),
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::default(),
        negotiated: None,
        negotiation_revision: 0,
        local_supports_hevc: true,
        displays: Vec::new(),
        active_display_id: Some(0),
        subscribed_displays: Vec::new(),
        force_relay: false,
        remote_os: Some(DeviceOs::MacOs),
        remote_host_name: None,
        remote_capabilities: None,
        telemetry: TelemetrySnapshot::default(),
        last_error: None,
    }
}

/// 构造指定修饰键与键名的测试按键事件。
fn make_keystroke(key: &str, modifiers: Modifiers) -> Keystroke {
    Keystroke {
        modifiers,
        key: key.to_owned(),
        key_char: None,
    }
}

#[test]
fn capture_restores_only_when_all_overlays_dismissed_in_full_control_streaming() {
    // 弹层全部收起 + 控制模式 + 推流中 + 开启系统组合键捕获：必须恢复捕获。
    assert!(resolve_canvas_capture(CanvasCaptureInput::new(
        true, true, true, false
    )));
    // 任意阻断浮层仍存在：绝不恢复捕获（防止弹层内输入被透传远端）。
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        true, true, true, true
    )));
    // 观看模式、未推流或用户关闭系统组合键捕获：一律不捕获。
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        true, true, false, false
    )));
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        true, false, true, false
    )));
    assert!(!resolve_canvas_capture(CanvasCaptureInput::new(
        false, true, true, false
    )));
}

#[test]
fn default_input_is_conservative_and_never_captures() {
    assert!(!resolve_canvas_capture(CanvasCaptureInput::default()));
}

#[test]
fn input_bridge_capture_round_trips_after_popover_pause() {
    let mut bridge = InputBridge::default();
    let open = CanvasCaptureInput::new(true, true, true, true);
    bridge.set_capturing(resolve_canvas_capture(open));
    assert!(!bridge.is_capturing(), "弹层展开期间必须暂停捕获");

    let dismissed = CanvasCaptureInput::new(true, true, true, false);
    bridge.set_capturing(resolve_canvas_capture(dismissed));
    assert!(
        bridge.is_capturing(),
        "弹层收起后必须恢复捕获，绝不残留 false"
    );
}

/// 回归测试：阻断弹层展开期间严格隔离鼠标移动、滚轮与修饰键向远端透传。
#[test]
fn blocking_overlays_isolate_pointer_scroll_and_modifiers() {
    assert!(should_forward_remote_pointer_or_modifiers(true, false));
    assert!(!should_forward_remote_pointer_or_modifiers(true, true));
    assert!(!should_forward_remote_pointer_or_modifiers(false, false));
    assert!(!should_forward_remote_pointer_or_modifiers(false, true));
}

/// 回归测试：
/// 1. 非模态浮层（控制中心 / 顶栏弹层）打开时，本地保留快捷键（`Ctrl+Alt+M/F/H/U`）照常放行生效，
///    非本地快捷键仍严格阻断透传给远端；
/// 2. 模态对话框（危险电源确认 / 端口映射弹窗）打开时，阻断除 `Esc` 外的全部本地快捷键，
///    杜绝在模态框上叠加控制中心或切迷你窗。
#[test]
fn local_shortcuts_work_while_blocking_overlay_is_open_and_non_shortcuts_stay_blocked() {
    let ctrl_alt = Modifiers {
        control: true,
        alt: true,
        ..Modifiers::none()
    };
    for (key, expected) in [
        ("m", LocalShortcutAction::ToggleControlCenter),
        ("f", LocalShortcutAction::ToggleFullscreen),
        ("h", LocalShortcutAction::ToggleTelemetryHud),
        ("u", LocalShortcutAction::ToggleMiniWindow),
    ] {
        // 非模态浮层打开：本地快捷键继续放行
        assert_eq!(
            resolve_overlay_key_decision(&make_keystroke(key, ctrl_alt), true, false),
            OverlayKeyDecision::ExecuteLocalShortcut(expected),
            "非模态弹层打开时本地快捷键 Ctrl+Alt+{key} 必须继续生效"
        );
        // 模态对话框打开：本地快捷键严格拦截，绝不叠加浮层
        assert_eq!(
            resolve_overlay_key_decision(&make_keystroke(key, ctrl_alt), true, true),
            OverlayKeyDecision::BlockRemoteInOverlay,
            "模态对话框打开期间 Ctrl+Alt+{key} 必须被隔离阻断"
        );
    }

    // 普通键与远端 Ctrl+C 在弹层打开期间必须严格阻断，绝不泄漏远端
    assert_eq!(
        resolve_overlay_key_decision(&make_keystroke("a", Modifiers::none()), true, false),
        OverlayKeyDecision::BlockRemoteInOverlay
    );
    assert_eq!(
        resolve_overlay_key_decision(
            &make_keystroke(
                "c",
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                }
            ),
            true,
            false
        ),
        OverlayKeyDecision::BlockRemoteInOverlay
    );

    // 弹层关闭后普通键正常进入 InputBridge 透传
    assert_eq!(
        resolve_overlay_key_decision(&make_keystroke("a", Modifiers::none()), false, false),
        OverlayKeyDecision::ForwardToInputBridge
    );
}

/// 回归测试：240ms 快照轮询在任何阻断浮层打开期间绝不能把 `input_bridge.capturing` 偷翻回 `true`，
/// 同时保持 `mac_key_mapping` 热更新，待浮层收起后恢复捕获。
#[test]
fn snapshot_poll_never_restores_capture_while_blocking_overlay_is_open() {
    let swapped = MacKeyMapping::ctrl_command_swap();
    let bridge = CaptureSyncBridgeStub { mapping: swapped };
    let mut input_bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let snapshot = make_streaming_snapshot();

    // 阻断浮层打开期间（例如控制中心或电源确认框开启）：快照轮询必须维持 capturing == false
    sync_input_bridge_from_snapshot_with_overlay(
        &mut input_bridge,
        &bridge,
        &snapshot,
        AccessMode::FullControl,
        true,
        true,
    );
    assert!(
        !input_bridge.is_capturing(),
        "阻断浮层打开期间定时快照同步绝不能将 capturing 偷翻回 true"
    );
    assert_eq!(
        input_bridge.mac_key_mapping(),
        swapped,
        "修饰键映射热更新不受阻断浮层影响"
    );

    // 阻断浮层关闭后：快照同步正常恢复 capturing == true
    sync_input_bridge_from_snapshot_with_overlay(
        &mut input_bridge,
        &bridge,
        &snapshot,
        AccessMode::FullControl,
        true,
        false,
    );
    assert!(input_bridge.is_capturing());
}

/// 回归测试：会话进入终态（`Failed` / `Closed`）时禁止再触发安全盾牌、网络遥测或控制中心弹层。
#[test]
fn terminal_phases_block_session_topbar_popovers() {
    assert!(!can_open_session_topbar_popovers(SessionPhase::Failed));
    assert!(!can_open_session_topbar_popovers(SessionPhase::Closed));
    assert!(can_open_session_topbar_popovers(SessionPhase::Streaming));
    assert!(can_open_session_topbar_popovers(
        SessionPhase::ConnectingTransport
    ));
    assert!(can_open_session_topbar_popovers(
        SessionPhase::Reconnecting { attempt: 1 }
    ));
}

/// 回归测试：会话进入终态或代次切换时一次性清理全部浮层（控制中心、顶栏弹层、电源确认、端口映射模态框），
/// 杜绝旧 `deferred` 浮层盖在连接失败或断线卡片之上。
#[test]
fn terminal_phase_clears_all_session_overlays_and_modals() {
    let mut cc = ControlCenterState::default();
    cc.open_menu();
    cc.show_more_resolutions = true;
    let mut fs_hud = FullscreenHudState::default();
    let _ = fs_hud.set_active(true);
    fs_hud.set_menu_open(true);
    let mut topbar_pop = Some(TopbarPopover::Security);
    let mut power_confirm = Some(RemotePowerAction::Restart);
    let mut pf_open = true;
    let mut pf_err = Some("端口冲突".to_owned());

    let cleared = clear_all_session_overlays(
        &mut cc,
        &mut fs_hud,
        &mut topbar_pop,
        &mut power_confirm,
        &mut pf_open,
        &mut pf_err,
    );
    assert!(cleared);
    assert!(!cc.open && !cc.show_more_resolutions);
    assert_eq!(topbar_pop, None);
    assert_eq!(power_confirm, None);
    assert!(!pf_open && pf_err.is_none());

    // 重复调用保持幂等返回 false
    assert!(!clear_all_session_overlays(
        &mut cc,
        &mut fs_hud,
        &mut topbar_pop,
        &mut power_confirm,
        &mut pf_open,
        &mut pf_err,
    ));
}
