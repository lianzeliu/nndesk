//! 本机被远控桌面置顶悬浮提示窗视图（`HostControlledBannerView`）：
//! 当主控制台最小化至托盘或被其他窗口遮挡时，在屏幕顶缘呈现极简可拖拽胶囊提示条：
//! 实时显示控制端设备名、等宽连接计时 `HH:MM:SS`、「详情」展开入口与一键「断开」按钮。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    Context, FontWeight, IntoElement, Render, Subscription, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, size,
};
use nndesk_application::ports::storage::ThemePreference;

use crate::{
    bridge::{IncomingControllerSession, UiAppBridge},
    theme::{ActiveThemePreferences, ThemeTokens, apply_theme_preference},
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 收起态圆点窗边长（逻辑像素）：默认只显示小圆点，不占屏幕。
pub const BANNER_COLLAPSED_SIZE: f32 = 36.0;
/// 展开态胶囊窗宽度（逻辑像素）。
pub const BANNER_EXPANDED_WIDTH: f32 = 388.0;
/// 展开态胶囊窗高度（逻辑像素）。
pub const BANNER_EXPANDED_HEIGHT: f32 = 44.0;

/// 格式化秒数为 `HH:MM:SS` 等宽时长文本。
pub fn format_duration_hms(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// 桌面置顶防捕获「本机被控中」悬浮胶囊窗根视图。
pub struct HostControlledBannerView {
    bridge: Arc<dyn UiAppBridge>,
    on_expand_console: Arc<dyn Fn() + Send + Sync>,
    on_layout_changed: Arc<dyn Fn() + Send + Sync>,
    controllers: Vec<IncomingControllerSession>,
    expanded: bool,
    theme_prefs: ActiveThemePreferences,
    _appearance_sub: Subscription,
}

impl HostControlledBannerView {
    /// 创建桌面被控悬浮提示视图并绑定系统主题外观变更订阅。
    pub fn new(
        bridge: Arc<dyn UiAppBridge>,
        on_expand_console: Arc<dyn Fn() + Send + Sync>,
        on_layout_changed: Arc<dyn Fn() + Send + Sync>,
        theme_prefs: ActiveThemePreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_theme_preference(
            theme_prefs.preference,
            theme_prefs.reduce_motion,
            window.appearance(),
            cx,
        );
        let controllers = bridge.incoming_controllers();
        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.theme_prefs.preference == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.theme_prefs.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });
        Self {
            bridge,
            on_expand_console,
            on_layout_changed,
            controllers,
            expanded: false,
            theme_prefs,
            _appearance_sub: appearance_sub,
        }
    }

    /// 切换圆点/详情展开态并同步缩放悬浮窗尺寸。
    fn toggle_expanded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded = !self.expanded;
        if self.expanded {
            window.resize(size(px(BANNER_EXPANDED_WIDTH), px(BANNER_EXPANDED_HEIGHT)));
        } else {
            window.resize(size(px(BANNER_COLLAPSED_SIZE), px(BANNER_COLLAPSED_SIZE)));
        }
        // 尺寸变化后强制整窗重绘，清理透明区域的重绘残留（右侧蓝色溢出）。
        window.refresh();
        // 通知桌面层同步悬浮窗状态（置顶/防录屏属性刷新）。
        (self.on_layout_changed)();
        cx.notify();
    }

    /// 刷新当前入站被控会话快照并重绘计时器。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.controllers = self.bridge.incoming_controllers();
        cx.notify();
    }

    /// 同步主控制台广播的主题变更。
    pub fn apply_theme(
        &mut self,
        preference: ThemePreference,
        reduce_motion: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_prefs = ActiveThemePreferences {
            preference,
            reduce_motion,
        };
        apply_theme_preference(preference, reduce_motion, window.appearance(), cx);
        cx.notify();
    }
}

impl Render for HostControlledBannerView {
    /// 渲染被控胶囊摘要与操作按钮：整条胶囊作为外层 `WindowDragRegion` 并禁用双击缩放，
    /// 摘要、左右边距、按钮间隙与盾牌图标像素均可拖；「详情」「断开」两个 `Button` 各自
    /// `.titlebar_interactive()` 仅遮挡自身精确命中框，既保留点击又避免按钮间隙形成拖动死区。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let count = self.controllers.len();
        let longest_secs = self
            .controllers
            .iter()
            .map(|item| item.connected_secs)
            .max()
            .unwrap_or(0);
        let summary = match self.controllers.first() {
            Some(first) if count > 1 => format!("{} 等 {count} 台正在远控", first.client_name),
            Some(first) => format!("正在被 {} 远控", first.client_name),
            None => "本机远控已结束".to_owned(),
        };
        let expand_cb = Arc::clone(&self.on_expand_console);

        if !self.expanded {
            // 收起态：视觉只显示 12px 小圆点，但整个 36px 透明热区都可点击
            // 展开详情，避免圆点太小难以点中。
            return WindowDragRegion::new("nndesk-host-controlled-banner")
                .allow_double_click(false)
                .size_full()
                .child(
                    div()
                        .id("host-controlled-banner-dot")
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .titlebar_interactive()
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_expanded(window, cx);
                        }))
                        .child(
                            div()
                                .w(px(12.0))
                                .h(px(12.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(gpui_kit::rgb(0x22c55e)),
                        ),
                );
        }

        WindowDragRegion::new("nndesk-host-controlled-banner")
            .allow_double_click(false)
            .size_full()
            .px(px(12.0))
            .bg(theme.popup_surface)
            .rounded_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("host-controlled-banner-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pr(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("host-controlled-banner-dot-expanded")
                            .w(px(14.0))
                            .h(px(14.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(gpui_kit::rgb(0x22c55e))
                            .cursor_pointer()
                            .titlebar_interactive()
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.toggle_expanded(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(summary),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(theme.text_xs)
                            .text_color(theme.accent)
                            .child(format_duration_hms(longest_secs)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new("host-banner-expand")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Maximize2)
                            .label("详情")
                            .titlebar_interactive()
                            .on_click(cx.listener(move |_, _, _, _| {
                                (expand_cb)();
                            })),
                    )
                    .child(
                        Button::new("host-banner-disconnect")
                            .danger()
                            .xsmall()
                            .label("断开")
                            .titlebar_interactive()
                            .on_click(cx.listener(|view, _, _, cx| {
                                let _ = view.bridge.disconnect_all_incoming_controllers();
                                view.controllers = view.bridge.incoming_controllers();
                                cx.notify();
                            })),
                    )
                    .child(
                        Icon::new(IconName::Shield)
                            .size(px(13.0))
                            .text_color(theme.accent),
                    ),
            )
    }
}
