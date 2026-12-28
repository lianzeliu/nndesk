//! NNDesk 纯 GPUI + `gpui-kit` 界面层：提供主题令牌单一定义源、主控制台窗口与独立远程桌面会话窗口。
//!
//! 本层严禁依赖 `tokio`、`iroh`、`rusqlite`、`windows` 或直接调用文件系统/子进程/原始套接字；
//! 所有业务操作均经由 `UiAppBridge` 与 `SessionCommandBridge` 解耦接入 `nndesk-application`。
//!
//! @author kongweiguang

pub use gpui_kit;
pub use gpui_pre;

pub mod bridge;
pub mod console;
pub mod controlled_banner;
pub mod file_transfer;
pub mod link_diagnostics_panel;
pub mod session;
pub mod theme;
pub mod wheel;
pub(crate) mod window_drag;

pub use bridge::{
    AccountSessionSnapshot, AssistAuthMode, AudioDeviceItem, ConsoleLinkDiagOutcome,
    CursorShapeUpdate, DisplayModeDescriptor, DriverChoiceOption, DriverReadiness,
    FsDirectoryListing, HardwareCodecMode, HardwareCodecStatusSnapshot, HostPlatformCapabilities,
    HostServiceStatusSnapshot, InMemoryUiBridge, IncomingControllerSession, LocalNetProbeSnapshot,
    LocalNodeStatus, MacKeyMapping, MacModifierTarget, OfferedRemoteFilesSummary,
    PeripheralDriverSnapshot, PortForwardRuleView, RemoteFsEntry, RemoteFsEntryKind,
    ResolvedCustomId, ServerProbeResult, SessionCommandBridge, SessionLaunchRequest,
    SetCustomAliasError, SystemControlAck, SystemControlKind, TransferProgressItem, UiAppBridge,
    UiExtraPreferences, VirtualAudioDriverSummary, VirtualDisplayDriverSummary,
};
pub use console::{
    ConsoleNav, MainConsoleView,
    quick_assist_local::permission_banner_summary,
    settings_hw_codec::{
        HardwareCodecRowPresentation, HardwareCodecTone, describe_hardware_codec_setting,
        startup_driver_fault_notice_text,
    },
    settings_view::SettingsTab,
};
pub use controlled_banner::{
    BANNER_COLLAPSED_SIZE, BANNER_DOT_OFFSET_X, BANNER_DOT_OFFSET_Y, BANNER_EXPANDED_HEIGHT,
    BANNER_EXPANDED_WIDTH, BannerMoveWindowCallback, HostControlledBannerView,
    banner_collapsed_origin, banner_window_origin, format_duration_hms,
};
pub use file_transfer::FileTransferView;
pub use session::{
    HostAudioSwitchGate, RemoteElevationActionGate, RemoteSessionView,
    capabilities::{
        AckOutcome, BannerTone, ControlCapabilityDecision, SessionFeature, SystemControlAckTracker,
        TrackedSystemControlAck, evaluate_feature_capability, resolve_local_display_spec,
    },
    capture_policy::{
        FullscreenInputLockTransition, OsInputLockInput, OsInputLockPlan,
        WindowInputLockToggleResult, resolve_fullscreen_input_lock_transition,
        resolve_os_input_lock_plan, resolve_window_input_lock_toggle,
    },
    evaluate_host_audio_switch_gates, evaluate_host_audio_switch_gates_with_confirmation,
    evaluate_remote_elevation_action_gate,
    fullscreen_hud::{FULLSCREEN_INITIAL_REVEAL_DURATION, FullscreenHudState},
    input_bridge::{
        InputBridge, KeyDispatchOutcome, LOCAL_CAPTURE_KEY_CONTEXT, LocalShortcutAction,
        MAX_PINCH_STEPS_PER_EVENT, PINCH_MICRO_STEPS_PER_UNIT, REMOTE_CANVAS_CAPTURED_KEY_CONTEXT,
        REMOTE_CANVAS_KEY_CONTEXT, bind_remote_passthrough_keys, current_local_os,
        format_local_shortcut, format_shortcut_for_os, hid_to_wire_scancode, is_modifier_hid,
        key_name_to_scancode, map_mouse_button, remote_passthrough_key_bindings,
        resolve_key_name_to_hid, settings_shortcut_labels_for_os, to_modifier_flags,
    },
    video_canvas::{
        CursorOverlayStore, ScaleMode, VideoFrameStore, ViewportGeometry,
        WHEEL_MICRO_STEPS_PER_NOTCH, WHEEL_PIXELS_PER_NOTCH, compute_cursor_overlay_bounds,
        map_scroll_delta_to_wheel,
    },
};
pub use theme::{
    ActiveThemePreferences, ThemePalette, ThemeTokens, UiMetrics, apply_theme_preference,
    contrast_ratio, contrasting_foreground, is_dark_appearance, resolve_is_dark, resolve_palette,
    ui_surface::{
        MACOS_TRAFFIC_LIGHT_INSET_PX, TitlebarLayoutBudget, console_titlebar_budget,
        control_center_right_offset_px, session_topbar_budget, titlebar_layout_budget,
    },
    window_controls::{register_window_should_close, request_window_close},
};
pub use wheel::{
    DEFAULT_SYSTEM_SCROLL_LINES, WHEEL_SEQUENCE_RESET_TIMEOUT, WheelAxisScale,
    WheelDeltaAccumulator, WheelSystemScrollScale,
};
/// 判断指定文本输入框是否正处于系统输入法组字（preedit/marked text）阶段，供所有 `PressEnter` 订阅共用以避免截断候选上屏。
pub(crate) fn is_ime_composing<T: 'static>(
    input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::Context<T>,
) -> bool {
    use gpui_kit::EntityInputHandler as _;

    input.update(cx, |state, cx| {
        state.marked_text_range(window, cx).is_some()
    })
}

/// 返回界面层对齐的默认窗口基础标题，供桌面端组合根校验依赖接线与窗口标题。
pub fn application_title() -> &'static str {
    "nnDesk"
}
