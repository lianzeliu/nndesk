//! 相对鼠标、滚轮和触控手势的远端输入回归。
//!
//! @author kongweiguang

use nndesk_application::{KeyState, NormalizedCoord, ReliableInputEvent};
use nndesk_domain::AccessMode;
use nndesk_ui::{
    InputBridge, KeyDispatchOutcome,
    gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton},
};

/// 比较相对位移与模式切换后的首个样本，防止解锁、失焦或只读观看时产生跳变。
#[test]
fn game_relative_mouse_computes_deltas_blocks_view_only_and_resets_on_focus_loss() {
    let mut bridge = InputBridge::new();

    // 首个采样建立锚点不跳变
    assert_eq!(
        bridge.on_relative_mouse_move(100.0, 200.0, AccessMode::FullControl),
        None
    );
    // 后续位移准确计算相对 (dx, dy)
    assert_eq!(
        bridge.on_relative_mouse_move(118.4, 187.2, AccessMode::FullControl),
        Some((18, -13))
    );
    // 零位移不产生无效包
    assert_eq!(
        bridge.on_relative_mouse_move(118.4, 187.2, AccessMode::FullControl),
        None
    );
    // 观看模式严格屏蔽相对位移
    assert_eq!(
        bridge.on_relative_mouse_move(160.0, 240.0, AccessMode::ViewOnly),
        None
    );
    // 失焦后重置相对锚点，重新获焦的首帧绝不产生大跨度跳变
    let _ = bridge.on_focus_lost(AccessMode::FullControl);
    assert_eq!(
        bridge.on_relative_mouse_move(500.0, 400.0, AccessMode::FullControl),
        None
    );
    assert_eq!(
        bridge.on_relative_mouse_move(505.0, 392.0, AccessMode::FullControl),
        Some((5, -8))
    );
    // 极端大位移安全钳制在 i16 范围内且拒绝 NaN
    assert_eq!(
        bridge.on_relative_mouse_move(f32::NAN, 10.0, AccessMode::FullControl),
        None
    );
    assert_eq!(
        bridge.on_relative_mouse_move(100_000.0, -100_000.0, AccessMode::FullControl),
        Some((i16::MAX, i16::MIN))
    );

    // 未在画布内按下的鼠标按钮在画布外（如顶栏按钮）抬起时绝不产生幽灵释放事件
    let coord = nndesk_application::NormalizedCoord::from_unit_f32(0.25, 0.5);
    assert_eq!(
        bridge.on_mouse_move(coord, AccessMode::FullControl),
        Some(coord)
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            None,
            AccessMode::FullControl,
        ),
        None
    );
    // 画布内按下后拖出画布外抬起仍正常成对释放，避免远端拖拽卡死
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Pressed,
                0,
                Some(coord),
                AccessMode::FullControl,
            )
            .is_some()
    );
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Released,
                0,
                None,
                AccessMode::FullControl,
            )
            .is_some()
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            None,
            AccessMode::FullControl,
        ),
        None
    );
}

/// 验证缩放序列的修饰键边界，防止微量滚动积累后向远端留下按住的 Ctrl。
#[test]
fn touchpad_pinch_zoom_accumulates_synthesizes_ctrl_and_releases_cleanly() {
    use nndesk_application::hid;
    use nndesk_ui::gpui_kit::TouchPhase;

    let mut bridge = InputBridge::new();

    // 1. 观看模式与非推流态必须静默忽略捏合缩放且绝不激活合成 Ctrl
    assert!(
        bridge
            .on_pinch(0.25, TouchPhase::Moved, AccessMode::ViewOnly, true)
            .is_empty()
    );
    assert!(
        bridge
            .on_pinch(0.25, TouchPhase::Moved, AccessMode::FullControl, false)
            .is_empty()
    );
    assert!(!bridge.is_pinch_zoom_modifier_active());

    // 2. 正常放大流程：Started 清零 -> 微小 Move 累积不丢步 -> 首次非零步合成 LCtrl Down + 高精度滚轮 -> Ended 释放 LCtrl
    assert!(
        bridge
            .on_pinch(0.0, TouchPhase::Started, AccessMode::FullControl, true)
            .is_empty()
    );
    // 0.001 * 600 = 0.6（不足 1 微步），暂存到累积器
    assert!(
        bridge
            .on_pinch(0.001, TouchPhase::Moved, AccessMode::FullControl, true)
            .is_empty()
    );
    assert!(!bridge.is_pinch_zoom_modifier_active());

    // 再叠加 0.001（合计 1.2 微步 -> 产出 +1 微步，余 0.2），首次按下合成 LCtrl
    let first_move = bridge.on_pinch(0.001, TouchPhase::Moved, AccessMode::FullControl, true);
    assert_eq!(first_move.len(), 2);
    assert!(matches!(
        first_move[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert_eq!(
        first_move[1],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: true,
        }
    );
    assert!(bridge.is_pinch_zoom_modifier_active());

    // 后续缩小移动不再重复按下 LCtrl，仅发送负向高精度滚轮
    let second_move = bridge.on_pinch(-0.20, TouchPhase::Moved, AccessMode::FullControl, true);
    assert_eq!(second_move.len(), 1);
    assert_eq!(
        second_move[0],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: -119,
            high_resolution: true,
        }
    );

    // 手势结束精准成对释放合成 LCtrl，绝不卡键
    let ended = bridge.on_pinch(0.0, TouchPhase::Ended, AccessMode::FullControl, true);
    assert_eq!(ended.len(), 1);
    assert!(matches!(
        ended[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Released,
            ..
        }
    ));
    assert!(!bridge.is_pinch_zoom_modifier_active());
}

/// 分开物理与合成 Ctrl 的所有权，避免手势取消或窗口失焦时误释放用户仍按住的键。
#[test]
fn touchpad_pinch_coexists_with_physical_ctrl_and_clears_on_focus_loss() {
    use nndesk_application::hid;
    use nndesk_ui::gpui_kit::TouchPhase;

    // 1. 物理 Ctrl 已按住时：不重复按合成 Ctrl，手势结束也不误释放物理 Ctrl
    let mut bridge = InputBridge::new();
    let _ = bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    let moved = bridge.on_pinch(0.20, TouchPhase::Moved, AccessMode::FullControl, true);
    assert_eq!(
        moved,
        vec![ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
            high_resolution: true,
        }]
    );
    assert!(!bridge.is_pinch_zoom_modifier_active());
    assert!(
        bridge
            .on_pinch(0.0, TouchPhase::Ended, AccessMode::FullControl, true)
            .is_empty()
    );

    // 2. 缩放中途失焦：on_focus_lost 必须清理合成状态并下发 ReleaseAllModifiers
    let mut bridge2 = InputBridge::new();
    let _ = bridge2.on_pinch(0.10, TouchPhase::Moved, AccessMode::FullControl, true);
    assert!(bridge2.is_pinch_zoom_modifier_active());
    let guard_events = bridge2.on_focus_lost(AccessMode::FullControl);
    assert!(guard_events.contains(&ReliableInputEvent::ReleaseAllModifiers));
    assert!(!bridge2.is_pinch_zoom_modifier_active());

    // 3. 旧式触摸板直接合成 MK_CONTROL + Scroll（物理 Ctrl 未按）：自动补齐 Ctrl 按下与释放闭环
    let mut bridge3 = InputBridge::new();
    let scroll_events = bridge3.on_scroll(
        nndesk_ui::gpui_kit::ScrollDelta::Lines(nndesk_ui::gpui_kit::point(0.0, 1.0)),
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
        true,
    );
    assert_eq!(scroll_events.len(), 3);
    assert!(matches!(
        scroll_events[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert_eq!(
        scroll_events[1],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: false,
        }
    );
    assert!(matches!(
        scroll_events[2],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Released,
            ..
        }
    ));

    // 4. Windows DirectManipulation 惯性期尚未收到 Ended 时直接敲键（如 w）：
    //    必须先自动前置释放合成 LCtrl，绝不误触发 Ctrl+W 关闭标签页！
    let mut bridge4 = InputBridge::new();
    let _ = bridge4.on_pinch(0.10, TouchPhase::Moved, AccessMode::FullControl, true);
    assert!(bridge4.is_pinch_zoom_modifier_active());
    let key_w = Keystroke {
        modifiers: Modifiers::none(),
        key: "w".to_owned(),
        key_char: Some("w".to_owned()),
    };
    match bridge4.on_key_down(&key_w, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert_eq!(events.len(), 2);
            assert!(matches!(
                events[0],
                ReliableInputEvent::Key {
                    hid_usage: Some(hid::usage::CONTROL_LEFT),
                    state: KeyState::Released,
                    ..
                }
            ));
            assert!(matches!(
                events[1],
                ReliableInputEvent::Key {
                    hid_usage: Some(0x1A), // HID 'W'
                    state: KeyState::Pressed,
                    ..
                }
            ));
        }
        other => panic!("期望先释放合成 Ctrl 再发按键 W，实际得到 {other:?}"),
    }
    assert!(!bridge4.is_pinch_zoom_modifier_active());

    // 5. TouchPhase::Cancelled 同样必须清理合成 Ctrl
    let mut bridge5 = InputBridge::new();
    let _ = bridge5.on_pinch(0.10, TouchPhase::Moved, AccessMode::FullControl, true);
    let cancelled = bridge5.on_pinch(0.0, TouchPhase::Cancelled, AccessMode::FullControl, true);
    assert_eq!(cancelled.len(), 1);
    assert!(!bridge5.is_pinch_zoom_modifier_active());
}

/// 回归测试（Wave 7 P0-2）：拖拽期间发生窗口失焦或触发本地快捷键时，`on_focus_lost` 必须为所有已按下鼠标键
/// 对称补发 `MouseButton { state: Released }` 并附加 `ReleaseAllModifiers`，杜绝远端永久卡左键/卡拖拽。
#[test]
fn focus_lost_releases_held_mouse_buttons_symmetrically_before_release_all_modifiers() {
    let mut bridge = InputBridge::new();
    let coord = NormalizedCoord::from_unit_f32(0.4, 0.5);
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Pressed,
                2,
                Some(coord),
                AccessMode::FullControl,
            )
            .is_some()
    );
    let released = bridge.on_focus_lost(AccessMode::FullControl);
    assert!(
        released.iter().any(|ev| matches!(
            ev,
            ReliableInputEvent::MouseButton {
                button: nndesk_application::MouseButton::Left,
                state: KeyState::Released,
                display_id: 2,
                ..
            }
        )),
        "expected MouseButton::Left Released on focus loss, got: {released:?}"
    );
    assert_eq!(
        released.last(),
        Some(&ReliableInputEvent::ReleaseAllModifiers)
    );
    // 失焦已释放后，后续物理抬起不得重复发送幽灵 Released。
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            2,
            Some(coord),
            AccessMode::FullControl,
        ),
        None
    );
}

/// 验证 InputBridge 滚轮归一化、余量累积、失焦/切只读重置及不足 1 微步时不误发合成 Ctrl。
#[test]
fn input_bridge_scroll_accumulates_with_scale_and_resets_on_guard_boundaries() {
    use std::time::{Duration, Instant};

    use nndesk_ui::{
        WheelSystemScrollScale,
        gpui_kit::{ScrollDelta, point, px},
    };

    let t0 = Instant::now();
    let mut bridge = InputBridge::new();
    let win_scale = WheelSystemScrollScale::from_windows_spi(Some(3), Some(3));

    // Windows 3 倍率单格离散滚轮归一化为 1 格
    assert_eq!(
        bridge.on_scroll_with_scale_at(
            ScrollDelta::Lines(point(0.0, 3.0)),
            Modifiers::none(),
            AccessMode::FullControl,
            true,
            win_scale,
            t0,
        ),
        vec![ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: false,
        }]
    );

    // 微小像素滚动不足 1 微步时不输出事件（且携带 Ctrl 修饰键时也不提前发出悬空 Ctrl）
    assert!(
        bridge
            .on_scroll_with_scale_at(
                ScrollDelta::Pixels(point(px(0.0), px(0.2))),
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                },
                AccessMode::FullControl,
                true,
                win_scale,
                t0 + Duration::from_millis(10),
            )
            .is_empty()
    );

    // 再叠加 0.2px 达到 1.2 微步 -> 产出完整 Ctrl按下 + 1微步 + Ctrl释放 闭环
    let emitted = bridge.on_scroll_with_scale_at(
        ScrollDelta::Pixels(point(px(0.0), px(0.2))),
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
        true,
        win_scale,
        t0 + Duration::from_millis(20),
    );
    assert_eq!(emitted.len(), 3);
    assert_eq!(
        emitted[1],
        ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: true,
        }
    );

    // 失焦必须清空滚轮余量：先暂存 0.2px，失焦后再给 0.2px 仍不足 1 微步
    assert!(
        bridge
            .on_scroll_with_scale_at(
                ScrollDelta::Pixels(point(px(0.0), px(0.2))),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                win_scale,
                t0 + Duration::from_millis(30),
            )
            .is_empty()
    );
    let _ = bridge.on_focus_lost(AccessMode::FullControl);
    assert!(
        bridge
            .on_scroll_with_scale_at(
                ScrollDelta::Pixels(point(px(0.0), px(0.2))),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                win_scale,
                t0 + Duration::from_millis(40),
            )
            .is_empty()
    );

    // 进入只读模式或停止推流同样清空余量
    assert!(
        bridge
            .on_scroll_with_scale_at(
                ScrollDelta::Pixels(point(px(0.0), px(0.2))),
                Modifiers::none(),
                AccessMode::ViewOnly,
                true,
                win_scale,
                t0 + Duration::from_millis(50),
            )
            .is_empty()
    );
    assert!(
        bridge
            .on_scroll_with_scale_at(
                ScrollDelta::Pixels(point(px(0.0), px(0.2))),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                win_scale,
                t0 + Duration::from_millis(60),
            )
            .is_empty()
    );
}

/// 回归测试（B3）：锁定版 `gpui-pre-windows 0.3.14` 仅在窗口创建时缓存滚轮倍率，不响应运行期
/// `SPI_SETWHEELSCROLLLINES/CHARS`。存活窗口跨系统设置变更（`3 → 6 → u32::MAX → 3`）时，
/// 继续使用创建时固化快照可稳定产出离散 1 格；新窗口/新桥接按新倍率创建时同样精准输出 1 格。
#[test]
fn wheel_scale_snapshot_stays_coherent_across_runtime_spi_changes() {
    use std::time::{Duration, Instant};

    use nndesk_ui::{
        WheelSystemScrollScale,
        gpui_kit::{ScrollDelta, point},
    };

    let t0 = Instant::now();
    let expected_notch = vec![ReliableInputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 1,
        high_resolution: false,
    }];

    // 存活窗口在 SPI=3 时创建：GPUI 始终按缓存倍率 3 发射单格 Lines(0, 3.0)。
    let mut alive_bridge = InputBridge::new();
    let frozen_at_3 = WheelSystemScrollScale::from_windows_spi(Some(3), Some(3));
    for (step, simulated_os_lines) in [3u32, 6, u32::MAX, 3].into_iter().enumerate() {
        let _simulated_live_scale =
            WheelSystemScrollScale::from_windows_spi(Some(simulated_os_lines), Some(3));
        assert_eq!(
            alive_bridge.on_scroll_with_scale_at(
                ScrollDelta::Lines(point(0.0, 3.0)),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                frozen_at_3,
                t0 + Duration::from_millis(step as u64 * 400),
            ),
            expected_notch,
            "存活窗口在模拟系统设置变更为 {simulated_os_lines} 后仍须使用创建时快照输出 1 格"
        );
    }

    // 存活窗口在 SPI=u32::MAX 时创建：切回模拟 SPI=3 后继续使用创建时快照也不会爆炸。
    let mut alive_page_bridge = InputBridge::new();
    let frozen_at_page = WheelSystemScrollScale::from_windows_spi(Some(u32::MAX), Some(3));
    for (step, simulated_os_lines) in [u32::MAX, 3, 6, u32::MAX].into_iter().enumerate() {
        let _simulated_live_scale =
            WheelSystemScrollScale::from_windows_spi(Some(simulated_os_lines), Some(3));
        assert_eq!(
            alive_page_bridge.on_scroll_with_scale_at(
                ScrollDelta::Lines(point(0.0, u32::MAX as f32)),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                frozen_at_page,
                t0 + Duration::from_millis(step as u64 * 400),
            ),
            expected_notch,
            "WHEEL_PAGESCROLL 窗口在模拟系统设置变更为 {simulated_os_lines} 后仍须稳定输出 1 格"
        );
    }

    // 反证：若错误地混用实时查询倍率，`3 → u32::MAX` 归零，`u32::MAX → 3` 爆炸至 i16::MAX。
    let mut mismatch_bridge = InputBridge::new();
    assert!(
        mismatch_bridge
            .on_scroll_with_scale_at(
                ScrollDelta::Lines(point(0.0, 3.0)),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                frozen_at_page,
                t0,
            )
            .is_empty()
    );
    assert_eq!(
        mismatch_bridge.on_scroll_with_scale_at(
            ScrollDelta::Lines(point(0.0, u32::MAX as f32)),
            Modifiers::none(),
            AccessMode::FullControl,
            true,
            frozen_at_3,
            t0 + Duration::from_millis(400),
        ),
        // `u32::MAX as f32` 在 f32 精度下舍入为 `2^32`，除以 `3` 非整数，因此还会被误判为高精度并钳制至 `i16::MAX`。
        vec![ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: i16::MAX,
            high_resolution: true,
        }]
    );

    // 新窗口/新桥接按最新系统倍率（6 或 u32::MAX）创建时，单格物理滚轮精准输出 1 格。
    for new_lines in [6u32, u32::MAX] {
        let mut new_bridge = InputBridge::new();
        let new_scale = WheelSystemScrollScale::from_windows_spi(Some(new_lines), Some(new_lines));
        assert_eq!(
            new_bridge.on_scroll_with_scale_at(
                ScrollDelta::Lines(point(0.0, new_lines as f32)),
                Modifiers::none(),
                AccessMode::FullControl,
                true,
                new_scale,
                t0,
            ),
            expected_notch,
            "新窗口按倍率 {new_lines} 创建时应精准输出离散 1 格"
        );
    }
}
