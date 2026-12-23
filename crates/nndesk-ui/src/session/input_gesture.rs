//! 触摸板双指捏合缩放（`PinchEvent`）与旧式触摸板合成 `Ctrl+滚轮` 透传桥接（`input_bridge` 子模块）。
//!
//! 设计原因与约束：
//! - Windows Precision Touchpad（经 GPUI `IDirectManipulation`）与 macOS 触控板（`magnifyWithEvent`）
//!   均通过 `PinchEvent { delta, phase }` 上报双指缩放，不会向窗口合成 `Ctrl+WM_MOUSEWHEEL`；
//! - 将连续小数 `delta` 按 `PINCH_MICRO_STEPS_PER_UNIT` 累积转换为协议 `high_resolution = true`
//!   的 `1/120` 滚轮微步，并仅在活跃手势区间内合成 `LCtrl` 按下/释放（与物理 `Ctrl` 状态协调，
//!   在 `Ended`、修饰键变化、失焦或断线时严格清零释放，杜绝粘滞卡键）；
//! - 同时兼容直接发送 `MK_CONTROL + WM_MOUSEWHEEL` 而不先发 `KeyDown(Ctrl)` 的旧式触摸板驱动。
//!
//! @author kongweiguang

use std::time::Instant;

use gpui_kit::{Modifiers, MouseButton as GpuiMouseButton, ScrollDelta, TouchPhase};
use nndesk_application::{KeyState, ModifierFlags, NormalizedCoord, ReliableInputEvent, hid};
use nndesk_domain::AccessMode;

use super::{InputBridge, TrackedKey, hid_to_wire_scancode, map_mouse_button};
use crate::WheelSystemScrollScale;

/// 双指捏合缩放单位增量（`delta = 1.0` 即 100% 缩放变化）对应的高精度滚轮微步数：
/// `600` 微步 = `5` 个标准 `Ctrl+滚轮` 刻度（每 `20%` 双指缩放对应 `1` 格标准缩放，手感线性跟手）。
pub const PINCH_MICRO_STEPS_PER_UNIT: f32 = 600.0;

/// 单次 `PinchEvent` 允许下发的滚轮微步幅值上限，防止异常驱动跳变导致画面瞬间缩放到极限。
pub const MAX_PINCH_STEPS_PER_EVENT: i16 = 360;

impl InputBridge {
    /// 处理归一化鼠标移动；观看模式静默屏蔽，正常模式下记录最新有效指针。
    pub fn on_mouse_move(
        &mut self,
        coord: NormalizedCoord,
        access_mode: AccessMode,
    ) -> Option<NormalizedCoord> {
        self.last_pointer = Some(coord);
        if access_mode == AccessMode::ViewOnly {
            return None;
        }
        Some(coord)
    }

    /// 重置游戏相对锁鼠模式锚点，避免切换模式、失焦或重连后的首帧位移跳变。
    pub fn reset_relative_anchor(&mut self) {
        self.last_window_cursor = None;
    }

    /// 计算游戏相对锁鼠模式的相对鼠标位移动量 `(dx, dy)`；观看模式屏蔽，首个采样仅建立锚点不跳变。
    pub fn on_relative_mouse_move(
        &mut self,
        x: f32,
        y: f32,
        access_mode: AccessMode,
    ) -> Option<(i16, i16)> {
        if access_mode == AccessMode::ViewOnly || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let Some((prev_x, prev_y)) = self.last_window_cursor else {
            self.last_window_cursor = Some((x, y));
            return None;
        };
        self.last_window_cursor = Some((x, y));
        let dx = (x - prev_x)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let dy = (y - prev_y)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        if dx == 0 && dy == 0 {
            return None;
        }
        Some((dx, dy))
    }

    /// 处理鼠标按键事件；仅释放曾经在远端画布按下的按钮并沿用按下时的显示器编号，
    /// 避免画布外点击触发幽灵抬起或中途切屏导致释放目标错配。
    pub fn on_mouse_button(
        &mut self,
        button: GpuiMouseButton,
        state: KeyState,
        display_id: u16,
        coord: Option<NormalizedCoord>,
        access_mode: AccessMode,
    ) -> Option<ReliableInputEvent> {
        if let Some(pos) = coord {
            self.last_pointer = Some(pos);
        }
        let proto_button = map_mouse_button(button);
        if access_mode == AccessMode::ViewOnly {
            if state == KeyState::Released {
                self.pressed_mouse_buttons.remove(&proto_button);
            }
            return None;
        }
        let (effective_display_id, effective_pos) = match state {
            KeyState::Pressed => {
                let pos = coord?;
                self.pressed_mouse_buttons.insert(proto_button, display_id);
                (display_id, pos)
            }
            KeyState::Released => {
                let pressed_display = self.pressed_mouse_buttons.remove(&proto_button)?;
                (pressed_display, coord.or(self.last_pointer)?)
            }
        };
        Some(ReliableInputEvent::MouseButton {
            button: proto_button,
            state,
            display_id: effective_display_id,
            pos: Some(effective_pos),
        })
    }

    /// 处理笔记本触摸板双指捏合缩放事件，将其平滑转换为远端 `Ctrl + 高精度滚轮` 缩放序列。
    ///
    /// - 观看模式或非推流态直接忽略并清理可能残留的合成缩放状态；
    /// - 若用户本地已物理按住 `Ctrl`，复用物理修饰键且不在手势结束时误放物理 `Ctrl`；
    /// - 仅在首次产出非零微步时按下合成 `Ctrl`，并在 `TouchPhase::Ended` 精准成对释放。
    pub fn on_pinch(
        &mut self,
        delta: f32,
        phase: TouchPhase,
        access_mode: AccessMode,
        streaming: bool,
    ) -> Vec<ReliableInputEvent> {
        if !streaming || access_mode == AccessMode::ViewOnly {
            self.pinch_accumulator = 0.0;
            self.synthetic_pinch_modifier = None;
            return Vec::new();
        }

        match phase {
            TouchPhase::Started => {
                self.pinch_accumulator = 0.0;
                self.release_synthetic_pinch_modifier()
            }
            TouchPhase::Moved => {
                if !delta.is_finite() || delta == 0.0 {
                    return Vec::new();
                }
                self.pinch_accumulator += delta * PINCH_MICRO_STEPS_PER_UNIT;
                let whole = self.pinch_accumulator.trunc();
                if whole == 0.0 {
                    return Vec::new();
                }
                self.pinch_accumulator -= whole;
                let steps = whole.clamp(
                    -f32::from(MAX_PINCH_STEPS_PER_EVENT),
                    f32::from(MAX_PINCH_STEPS_PER_EVENT),
                ) as i16;
                if steps == 0 {
                    return Vec::new();
                }

                let mut events = Vec::with_capacity(2);
                let ctrl_held_physically = self.modifiers.control;
                if !ctrl_held_physically && self.synthetic_pinch_modifier.is_none() {
                    let tracked = self.build_pinch_zoom_modifier_key();
                    self.synthetic_pinch_modifier = Some(tracked);
                    events.push(ReliableInputEvent::Key {
                        scancode: tracked.scancode,
                        hid_usage: Some(tracked.hid_usage),
                        state: KeyState::Pressed,
                        modifiers: self.pinch_zoom_modifier_flags(),
                    });
                }
                events.push(ReliableInputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: steps,
                    high_resolution: true,
                });
                events
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.pinch_accumulator = 0.0;
                self.release_synthetic_pinch_modifier()
            }
        }
    }

    /// 处理画布滚轮事件（单位倍率兼容入口）：委托给带系统倍率与余量累积的 `on_scroll_with_scale`。
    pub fn on_scroll(
        &mut self,
        delta: ScrollDelta,
        event_modifiers: Modifiers,
        access_mode: AccessMode,
        streaming: bool,
    ) -> Vec<ReliableInputEvent> {
        self.on_scroll_with_scale(
            delta,
            event_modifiers,
            access_mode,
            streaming,
            WheelSystemScrollScale::identity(),
        )
    }

    /// 处理带系统倍率反归一化与按轴余量累积的画布滚轮事件，同时兼容旧式触摸板驱动直接注入
    /// `MK_CONTROL + WM_MOUSEWHEEL`（未前置 `KeyDown(Ctrl)`）的场景。
    pub fn on_scroll_with_scale(
        &mut self,
        delta: ScrollDelta,
        event_modifiers: Modifiers,
        access_mode: AccessMode,
        streaming: bool,
        scale: WheelSystemScrollScale,
    ) -> Vec<ReliableInputEvent> {
        self.on_scroll_with_scale_at(
            delta,
            event_modifiers,
            access_mode,
            streaming,
            scale,
            Instant::now(),
        )
    }

    /// 以显式时间戳处理画布滚轮事件，便于回归测试确定性覆盖空闲超时与模式切换。
    pub fn on_scroll_with_scale_at(
        &mut self,
        delta: ScrollDelta,
        event_modifiers: Modifiers,
        access_mode: AccessMode,
        streaming: bool,
        scale: WheelSystemScrollScale,
        now: Instant,
    ) -> Vec<ReliableInputEvent> {
        if !streaming || access_mode == AccessMode::ViewOnly {
            self.wheel_accumulator.reset();
            return Vec::new();
        }
        let Some(wheel) = self.wheel_accumulator.push_at(delta, scale, now) else {
            return Vec::new();
        };

        let needs_synthetic_ctrl = event_modifiers.control
            && !self.modifiers.control
            && self.synthetic_pinch_modifier.is_none();
        if !needs_synthetic_ctrl {
            return vec![wheel];
        }

        let tracked = self.build_pinch_zoom_modifier_key();
        let down_flags = self.pinch_zoom_modifier_flags();
        let policy = self.modifier_policy();
        let up_flags = self.effective_mapped_flags(self.modifiers, policy);
        vec![
            ReliableInputEvent::Key {
                scancode: tracked.scancode,
                hid_usage: Some(tracked.hid_usage),
                state: KeyState::Pressed,
                modifiers: down_flags,
            },
            wheel,
            ReliableInputEvent::Key {
                scancode: tracked.scancode,
                hid_usage: Some(tracked.hid_usage),
                state: KeyState::Released,
                modifiers: up_flags,
            },
        ]
    }

    /// 在用户按下键盘键或鼠标点击前主动结束尚未收到 `Ended` 的合成缩放修饰键（如 Windows DirectManipulation 惯性尾部），
    /// 彻底杜绝缩放后立刻敲键或点击误触发 `Ctrl+W` / `Ctrl+左键`。
    pub fn drain_synthetic_pinch_modifier(&mut self) -> Vec<ReliableInputEvent> {
        self.pinch_accumulator = 0.0;
        self.release_synthetic_pinch_modifier()
    }

    /// 释放当前活跃的合成缩放修饰键（若存在且未被物理 `Ctrl` 接管），确保手势结束或中途切修饰键时零卡键。
    pub(super) fn release_synthetic_pinch_modifier(&mut self) -> Vec<ReliableInputEvent> {
        let Some(tracked) = self.synthetic_pinch_modifier.take() else {
            return Vec::new();
        };
        if self.modifiers.control {
            return Vec::new();
        }
        let policy = self.modifier_policy();
        let release_flags = self.effective_mapped_flags(self.modifiers, policy);
        vec![ReliableInputEvent::Key {
            scancode: tracked.scancode,
            hid_usage: Some(tracked.hid_usage),
            state: KeyState::Released,
            modifiers: release_flags,
        }]
    }

    /// 返回当前是否正在为触摸板缩放手势维持合成缩放修饰键（供回归测试核验防卡键闭环）。
    pub const fn is_pinch_zoom_modifier_active(&self) -> bool {
        self.synthetic_pinch_modifier.is_some()
    }

    /// 构造远端缩放所需的标准左 Control 键线缆编码（跨 Windows / Linux / macOS 通用 `Ctrl+滚轮` 缩放约定）。
    fn build_pinch_zoom_modifier_key(&self) -> TrackedKey {
        let hid_usage = hid::usage::CONTROL_LEFT;
        TrackedKey {
            scancode: hid_to_wire_scancode(hid_usage),
            hid_usage,
        }
    }

    /// 构造包含缩放 `CTRL` 位图的有效修饰键标志。
    fn pinch_zoom_modifier_flags(&self) -> ModifierFlags {
        let policy = self.modifier_policy();
        self.effective_mapped_flags(self.modifiers, policy)
            .with(ModifierFlags::CTRL)
    }
}
