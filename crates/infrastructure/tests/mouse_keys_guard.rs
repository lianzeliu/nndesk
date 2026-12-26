//! 无物理鼠标 Mouse Keys 兜底判定与热插拔复检回归测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::platform::win_mouse_keys::{
    MouseKeysAction, monitor_action, should_enable_mouse_keys,
};

/// 仅无鼠标且未开启时兜底；有鼠标或用户已开都不动设置。
#[test]
fn enable_only_when_no_mouse_and_not_already_on() {
    assert!(should_enable_mouse_keys(false, false));
    assert!(!should_enable_mouse_keys(true, false));
    assert!(!should_enable_mouse_keys(false, true));
    assert!(!should_enable_mouse_keys(true, true));
}

/// 平时有鼠标完全不受影响；中途拔掉才开启，插回只撤守卫自己开的。
#[test]
fn hotplug_monitor_never_touches_normal_machine() {
    // 有鼠标：无论 Mouse Keys 开关都不动作。
    assert_eq!(monitor_action(true, false, false), None);
    assert_eq!(monitor_action(true, true, false), None);
    // 中途拔掉：开启兜底。
    assert_eq!(
        monitor_action(false, false, false),
        Some(MouseKeysAction::Enable)
    );
    // 兜底已开且仍无鼠标：不重复开启。
    assert_eq!(monitor_action(false, true, true), None);
    // 物理鼠标插回：恢复原设置，避免双鼠标。
    assert_eq!(
        monitor_action(true, true, true),
        Some(MouseKeysAction::Restore)
    );
    // 用户自己开的 Mouse Keys：插回也不误关。
    assert_eq!(monitor_action(false, true, false), None);
}
