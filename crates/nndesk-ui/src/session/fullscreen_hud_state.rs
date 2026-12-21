//! 全屏悬浮栏交互状态，与视图测量和计时任务分离。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Bounds, Pixels, Point, px};

/// 进入独占全屏后顶部悬浮栏自动保持展开的初始时长（`2500ms`）。
pub const FULLSCREEN_INITIAL_REVEAL_DURATION: Duration = Duration::from_millis(2500);

/// 主动调用 `window.toggle_fullscreen()` 后的异步状态防抖守卫时长，避免 OS 动画未落地前被旧值打回闪烁。
pub const FULLSCREEN_TRANSITION_GUARD_DURATION: Duration = Duration::from_millis(600);

pub const FULLSCREEN_HOVER_LEAVE_GRACE: Duration = Duration::from_millis(800);

/// 折叠态顶部中央标识（触发条）的可见尺寸，渲染与触发热区共用同一真值防漂移。
pub const FULLSCREEN_TRIGGER_STRIP_WIDTH: f32 = 64.0;
pub const FULLSCREEN_TRIGGER_STRIP_HEIGHT: f32 = 5.0;
/// 触发热区在标识四周的外扩量：只比标识略大防难触发，顶部其余位置移动不唤出。
const TRIGGER_EXPAND: f32 = 4.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum HoverState {
    #[default]
    Outside,
    Inside,
    Leaving,
}

/// 一次指针采样至多触发一次重绘或一份延迟任务，连续的画布移动无需重设期限。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoverUpdate {
    Unchanged,
    Reveal,
    StartGrace {
        generation: u64,
        leave_generation: u64,
    },
}

/// 独占全屏顶部悬浮栏纯状态机，独立于 GPUI 渲染循环以便在 `tests/fullscreen_hud.rs` 全面验证。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FullscreenHudState {
    active: bool,
    initial_reveal: bool,
    generation: u64,
    hover: HoverState,
    pointer_over_bar: bool,
    leave_generation: u64,
    pub(super) awaiting_bar_layout: bool,
    pinned: bool,
    menu_open: bool,
    hide_trigger_strip: bool,
    pending_transition: Option<(bool, Instant)>,
}

impl FullscreenHudState {
    /// 原生切换是异步 toggle；在旧请求落地前合并重复点击，否则第二次 toggle 会撤销第一次请求。
    pub fn request_toggle(&mut self, native: bool, now: Instant) -> bool {
        if self.pending_transition.is_some_and(|(target, started)| {
            target != native
                && now.saturating_duration_since(started) < FULLSCREEN_TRANSITION_GUARD_DURATION
        }) {
            return false;
        }
        self.pending_transition = Some((!native, now));
        true
    }

    /// 失活或会话换代时清掉这次交互的保活理由，保留原生全屏状态和用户的提示条偏好。
    pub fn reset_interaction(&mut self) {
        self.initial_reveal = false;
        self.hover = HoverState::Outside;
        self.pointer_over_bar = false;
        self.awaiting_bar_layout = false;
        self.pinned = false;
        self.menu_open = false;
    }

    /// 以可见栏体的实测边界决定光标归属，顶边只负责唤出，远端拖拽经过顶边时继续由画布接收。
    pub fn pointer_moved(
        &mut self,
        position: Point<Pixels>,
        width: Pixels,
        bar: Option<Bounds<Pixels>>,
        dragging: bool,
    ) -> HoverUpdate {
        self.pointer_over_bar =
            self.is_revealed() && bar.is_some_and(|bounds| bounds.contains(&position));
        if bar.is_some() {
            self.awaiting_bar_layout = false;
        } else if self.awaiting_bar_layout && self.hover == HoverState::Inside {
            return HoverUpdate::Unchanged;
        }
        // 触发热区只覆盖顶部中央标识（64×5）四周外扩 4px：宽 72px、高 9px，
        // 顶部其他位置移动不唤出，避免远控操作顶边时工具栏频繁弹出。
        let center = width / 2.0;
        let half_trigger = px(FULLSCREEN_TRIGGER_STRIP_WIDTH / 2.0 + TRIGGER_EXPAND);
        let edge = position.x >= center - half_trigger
            && position.x < center + half_trigger
            && position.y >= px(0.)
            && position.y < px(FULLSCREEN_TRIGGER_STRIP_HEIGHT + TRIGGER_EXPAND);
        if self.pointer_over_bar
            || (self.active && edge && (!dragging || self.hover == HoverState::Inside))
        {
            if self.set_hovered(true) {
                self.awaiting_bar_layout = bar.is_none();
                return HoverUpdate::Reveal;
            }
        } else if self.hover == HoverState::Inside {
            self.hover = HoverState::Leaving;
            self.leave_generation = self.leave_generation.wrapping_add(1);
            return HoverUpdate::StartGrace {
                generation: self.generation,
                leave_generation: self.leave_generation,
            };
        }
        HoverUpdate::Unchanged
    }

    /// 顶边与离栏宽限仅决定可见性，只有指针落在已展开栏体上才应切回系统光标。
    pub const fn is_pointer_over_bar(&self) -> bool {
        self.pointer_over_bar && self.is_revealed()
    }

    /// 点击画布表示继续远控，立即结束初次展示和离栏宽限，同时尊重仍有效的悬停、固定或菜单。
    pub fn dismiss_transient_reveal(&mut self) -> bool {
        let before = self.is_revealed();
        self.initial_reveal = false;
        if self.hover == HoverState::Leaving {
            self.hover = HoverState::Outside;
        }
        if !self.is_revealed() {
            self.awaiting_bar_layout = false;
            self.pointer_over_bar = false;
        }
        before != self.is_revealed()
    }

    /// 仅匹配当前全屏与本次离栏的回调可释放保活，让后续悬停、固定和菜单各自决定可见性。
    pub fn on_hover_leave_timeout(&mut self, generation: u64, leave_generation: u64) -> bool {
        self.hover == HoverState::Leaving
            && self.generation == generation
            && self.leave_generation == leave_generation
            && self.set_hovered(false)
    }

    /// 全屏切换使之前的栏体测量与延迟回调失效，重新进入时从真实布局采样指针。
    pub fn set_active(&mut self, active: bool) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.reset_interaction();
        self.active = active;
        self.initial_reveal = active;
        self.awaiting_bar_layout = active;
        self.generation
    }

    /// 系统确认本地请求或自行改变全屏状态时共用一次状态转换，旧状态与渲染帧均无需超时回滚。
    pub fn sync_with_window_fullscreen(&mut self, window_fullscreen: bool) -> Option<u64> {
        if self
            .pending_transition
            .is_some_and(|(target, _)| target == window_fullscreen)
        {
            self.pending_transition = None;
        }
        if self.active == window_fullscreen {
            return None;
        }
        Some(self.set_active(window_fullscreen))
    }

    /// 响应 `2500ms` 初始展开到期回调；仅当 `generation` 完全匹配且仍处于全屏时才允许收起。
    pub fn on_initial_reveal_timeout(&mut self, generation: u64) -> bool {
        if self.active && self.generation == generation && self.initial_reveal {
            self.initial_reveal = false;
            return true;
        }
        false
    }

    /// 离窗或模态接管时一并清除几何命中，避免上次栏体位置继续影响系统光标。
    pub fn set_hovered(&mut self, hovered: bool) -> bool {
        let before = self.is_revealed();
        self.hover = if hovered {
            HoverState::Inside
        } else {
            self.awaiting_bar_layout = false;
            self.pointer_over_bar = false;
            HoverState::Outside
        };
        self.is_revealed() != before
    }

    /// 切换固定常驻标志，固定期间悬浮栏不因离开顶部边缘而自动淡出。
    pub fn toggle_pinned(&mut self) -> bool {
        self.pinned = !self.pinned;
        self.pinned
    }

    /// 控制中心可由键盘打开，唤出浮栏时请求一次实测以正确处理静止指针。
    pub fn set_menu_open(&mut self, open: bool) {
        if open && self.active && !self.is_revealed() {
            self.awaiting_bar_layout = true;
        }
        self.menu_open = open;
    }

    /// 设置全屏收起时是否隐藏顶部提示细条（仍支持悬停顶部中央标识位置与 `Ctrl+Alt+M` / `Ctrl+Alt+F` 唤醒）。
    pub fn set_hide_trigger_strip(&mut self, hide: bool) {
        self.hide_trigger_strip = hide;
    }

    /// 切换「隐藏全屏顶部提示条」偏好并返回最新状态。
    pub fn toggle_hide_trigger_strip(&mut self) -> bool {
        self.hide_trigger_strip = !self.hide_trigger_strip;
        self.hide_trigger_strip
    }

    /// 返回是否启用了「隐藏全屏顶部提示条」偏好。
    pub const fn is_trigger_strip_hidden(&self) -> bool {
        self.hide_trigger_strip
    }

    /// 返回当前是否应绘制可见的顶部细提示条。
    pub const fn should_render_trigger_strip(&self) -> bool {
        self.active && !self.is_revealed() && !self.hide_trigger_strip
    }

    /// 返回当前是否处于独占全屏模式。
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// 返回当前单调递增的状态代次。
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// 返回是否处于固定常驻态。
    pub const fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// 悬停含短暂的离栏宽限，与首次展示、固定和菜单共同决定可见性。
    pub const fn is_revealed(&self) -> bool {
        self.active
            && (self.initial_reveal
                || !matches!(self.hover, HoverState::Outside)
                || self.pinned
                || self.menu_open)
    }
}
