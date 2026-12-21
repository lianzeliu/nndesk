//! 将 `ThemeTokens` 单点投影到 `gpui-kit` 全局主题，确保所有 Kit 控件与自绘区域完全同源。
//!
//! @author kongweiguang

use gpui_kit::component::Theme as KitTheme;

use std::time::Duration;

use super::ThemeTokens;

/// 将 NNDesk 语义令牌投影到 `gpui-kit` 主题颜色、圆角与字体；界面无动效，组件过渡时长与弹簧全部归零。
///
/// Windows 普通界面固定使用 `Segoe UI`（由 DirectWrite 自动回退中文），
/// 统一关闭外扩焦点光晕以维持紧凑桌面几何。
pub fn apply_kit_palette(theme: &mut KitTheme, tokens: ThemeTokens) {
    let dark = tokens.is_dark();
    let colors = &mut theme.colors;

    colors.background = tokens.background;
    colors.foreground = tokens.foreground;
    colors.muted_foreground = tokens.muted;
    colors.border = tokens.border;
    colors.input = tokens.border_strong;
    colors.sidebar = tokens.sidebar;
    colors.sidebar_foreground = tokens.foreground;
    colors.sidebar_border = tokens.border;
    colors.sidebar_accent = tokens.selected;
    colors.sidebar_accent_foreground = tokens.foreground;
    colors.sidebar_primary = tokens.accent;
    colors.sidebar_primary_foreground = tokens.primary_foreground;
    colors.popover = tokens.popup_surface;
    colors.popover_foreground = tokens.foreground;
    colors.accent = tokens.selected;
    colors.accent_foreground = tokens.foreground;

    colors.primary = tokens.accent;
    colors.primary_hover = tokens.accent_hover;
    colors.primary_active = tokens.accent_hover;
    colors.primary_foreground = tokens.primary_foreground;

    colors.button = tokens.surface;
    colors.button_hover = tokens.hover;
    colors.button_active = tokens.selected;
    colors.button_foreground = tokens.foreground;
    colors.button_primary = tokens.accent;
    colors.button_primary_hover = tokens.accent_hover;
    colors.button_primary_active = tokens.accent_hover;
    colors.button_primary_foreground = tokens.primary_foreground;
    colors.button_secondary = tokens.surface_subtle;
    colors.button_secondary_hover = tokens.hover;
    colors.button_secondary_active = tokens.selected;
    colors.button_secondary_foreground = tokens.foreground;

    colors.secondary = tokens.surface_subtle;
    colors.secondary_hover = tokens.hover;
    colors.secondary_active = tokens.selected;
    colors.secondary_foreground = tokens.foreground;

    colors.caret = tokens.accent;
    colors.progress_bar = tokens.accent;
    colors.slider_bar = tokens.accent;
    colors.slider_thumb = tokens.primary_foreground;
    colors.selection = tokens.accent.opacity(if dark { 0.28 } else { 0.22 });
    colors.ring = tokens.accent;
    colors.drag_border = tokens.accent;
    colors.drop_target = tokens.selected;
    colors.group_box = tokens.surface_subtle;
    colors.group_box_foreground = tokens.foreground;
    colors.muted = tokens.surface_subtle;
    colors.skeleton = tokens.hover;
    colors.switch = tokens.border_strong;
    colors.switch_thumb = tokens.primary_foreground;
    colors.overlay = tokens.scrim;

    colors.list = tokens.surface;
    colors.list_even = tokens.surface;
    colors.list_head = tokens.sidebar;
    colors.list_hover = tokens.hover;
    colors.list_active = tokens.selected;
    colors.list_active_border = tokens.accent;

    colors.tab = tokens.surface;
    colors.tab_bar = tokens.sidebar;
    colors.tab_bar_segmented = tokens.surface_subtle;
    colors.tab_active = tokens.background;
    colors.tab_active_foreground = tokens.foreground;
    colors.tab_foreground = tokens.muted;

    colors.scrollbar = tokens.background.opacity(0.0);
    colors.scrollbar_thumb = tokens.muted.opacity(if dark { 0.40 } else { 0.34 });
    colors.scrollbar_thumb_hover = tokens.muted.opacity(if dark { 0.70 } else { 0.62 });

    colors.title_bar = tokens.background;
    colors.title_bar_border = tokens.border;
    colors.status_bar = tokens.sidebar;
    colors.status_bar_border = tokens.border;
    colors.window_border = tokens.border;

    colors.success = tokens.success;
    colors.success_hover = tokens.success.opacity(0.92);
    colors.success_active = tokens.success.opacity(0.86);
    colors.success_foreground = tokens.foreground_on(tokens.success);
    colors.button_success = colors.success;
    colors.button_success_hover = colors.success_hover;
    colors.button_success_active = colors.success_active;
    colors.button_success_foreground = colors.success_foreground;

    colors.warning = tokens.warning;
    colors.warning_hover = tokens.warning.opacity(0.92);
    colors.warning_active = tokens.warning.opacity(0.86);
    colors.warning_foreground = tokens.foreground_on(tokens.warning);
    colors.button_warning = colors.warning;
    colors.button_warning_hover = colors.warning_hover;
    colors.button_warning_active = colors.warning_active;
    colors.button_warning_foreground = colors.warning_foreground;

    colors.danger = tokens.danger;
    colors.danger_hover = tokens.danger.opacity(0.92);
    colors.danger_active = tokens.danger.opacity(0.86);
    colors.danger_foreground = tokens.foreground_on(tokens.danger);
    colors.button_danger = colors.danger;
    colors.button_danger_hover = colors.danger_hover;
    colors.button_danger_active = colors.danger_active;
    colors.button_danger_foreground = colors.danger_foreground;

    colors.info = tokens.accent;
    colors.info_hover = tokens.accent_hover;
    colors.info_active = tokens.accent_hover;
    colors.info_foreground = tokens.primary_foreground;
    colors.button_info = colors.info;
    colors.button_info_hover = colors.info_hover;
    colors.button_info_active = colors.info_active;
    colors.button_info_foreground = colors.info_foreground;

    colors.link = tokens.accent;
    colors.link_hover = tokens.accent_hover;
    colors.link_active = tokens.accent_hover;

    theme.radius = tokens.radius_ctrl;
    theme.radius_lg = tokens.radius_panel;
    theme.motion.duration_fast = Duration::ZERO;
    theme.motion.duration_normal = Duration::ZERO;
    theme.motion.duration_slow = Duration::ZERO;
    theme.motion.spring_control = theme.motion.spring_control.with_travel(false);
    theme.motion.spring_move = theme.motion.spring_move.with_travel(false);
    theme.focus_ring = true;

    #[cfg(target_os = "windows")]
    if theme.font_family != "Segoe UI" {
        theme.font_family = "Segoe UI".into();
    }
    #[cfg(not(target_os = "windows"))]
    if theme.font_family.is_empty() {
        theme.font_family =
            ThemeTokens::ui_font_fallbacks_for_os(crate::session::input_bridge::current_local_os())
                [0]
            .into();
    }
    if theme.mono_font_family.is_empty() || theme.mono_font_family == "JetBrains Mono" {
        theme.mono_font_family = ThemeTokens::mono_font_family();
    }
}
