//! 设置页「常规」分页键盘段实现：平台自适应本地保留功能快捷键速查、`还原默认按键` 与跨平台 macOS 按键映射。
//!
//! 拆离自 `console/settings_tabs.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, SharedString,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use super::{choice_button, setting_row};
use crate::{
    bridge::{MacKeyMapping, MacModifierTarget},
    console::{MainConsoleView, NoticeKind},
    session::input_bridge::{current_local_os, settings_shortcut_labels_for_os},
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header},
    },
};

/// 渲染「常规」分页键盘段：平台自适应本地保留功能快捷键速查、`还原默认按键` 与跨平台 macOS 按键映射。
pub(crate) fn render_keyboard_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mapping = view.ui_prefs.mac_key_mapping;
    let local_os = current_local_os();
    let shortcuts = settings_shortcut_labels_for_os(local_os);
    let swap_active = mapping == MacKeyMapping::ctrl_command_swap();

    let mut shortcut_card = panel_card(theme).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(section_header(
                theme,
                "功能快捷键",
                Some(SharedString::from("本地最高优先级保留，绝不误传远端")),
            ))
            .child(
                Button::new("settings-reset-keybinds")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RotateCw)
                    .label("还原默认按键")
                    .on_click(cx.listener(|view, _, _, cx| {
                        if view.commit_ui_prefs_change(
                            |p| p.mac_key_mapping = MacKeyMapping::default(),
                            cx,
                        ) {
                            view.show_notice(
                                NoticeKind::Info,
                                "已还原默认快捷键与 macOS 键位映射",
                                cx,
                            );
                        } else if let Some(err) = view.settings_save_error.clone() {
                            view.show_notice(NoticeKind::Error, format!("还原失败：{err}"), cx);
                        }
                    })),
            ),
    );

    for (idx, (label, shortcut)) in shortcuts.iter().enumerate() {
        let is_last = idx + 1 == shortcuts.len();
        shortcut_card = shortcut_card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .py(px(7.0))
                .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(*label),
                )
                .child(mono_meta_badge(theme, SharedString::from(*shortcut))),
        );
    }

    let mac_card = panel_card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(section_header(
                    theme,
                    "跨平台 macOS 按键映射",
                    Some(SharedString::from(
                        "Windows / Linux 与 macOS 互控时自动双向转换修饰键",
                    )),
                ))
                .child(choice_button(
                    "settings-mac-swap-preset",
                    "智能互换 Ctrl ↔ ⌘",
                    swap_active,
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        let next = if swap_active {
                            MacKeyMapping::default()
                        } else {
                            MacKeyMapping::ctrl_command_swap()
                        };
                        if view.commit_ui_prefs_change(|p| p.mac_key_mapping = next, cx) {
                            view.show_notice(
                                NoticeKind::Info,
                                if swap_active {
                                    "已恢复直觉映射（Win → ⌘、Ctrl → ⌃）"
                                } else {
                                    "已启用智能互换（Ctrl ↔ ⌘，保持复制粘贴肌肉记忆）"
                                },
                                cx,
                            );
                        } else if let Some(err) = view.settings_save_error.clone() {
                            view.show_notice(NoticeKind::Error, format!("切换失败：{err}"), cx);
                        }
                    }),
                )),
        )
        .child(mac_modifier_row(
            "Win / Super 键映射为",
            "settings-mac-win",
            mapping.win_key,
            true,
            theme,
            |view, target, cx| {
                view.commit_ui_prefs_change(|p| p.mac_key_mapping.win_key = target, cx);
            },
            cx,
        ))
        .child(mac_modifier_row(
            "Alt 键映射为",
            "settings-mac-alt",
            mapping.alt_key,
            true,
            theme,
            |view, target, cx| {
                view.commit_ui_prefs_change(|p| p.mac_key_mapping.alt_key = target, cx);
            },
            cx,
        ))
        .child(mac_modifier_row(
            "Ctrl 键映射为",
            "settings-mac-ctrl",
            mapping.ctrl_key,
            false,
            theme,
            |view, target, cx| {
                view.commit_ui_prefs_change(|p| p.mac_key_mapping.ctrl_key = target, cx);
            },
            cx,
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(shortcut_card)
        .child(mac_card)
        .into_any_element()
}

/// 渲染单行 macOS 修饰键映射选择器（Command / Option / Control）。
fn mac_modifier_row(
    label: &'static str,
    id_prefix: &'static str,
    current: MacModifierTarget,
    border_bottom: bool,
    theme: ThemeTokens,
    on_select: impl Fn(&mut MainConsoleView, MacModifierTarget, &mut Context<MainConsoleView>)
    + Copy
    + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let options = [
        (MacModifierTarget::Command, "cmd", "Command (⌘)"),
        (MacModifierTarget::Option, "opt", "Option (⌥)"),
        (MacModifierTarget::Control, "ctrl", "Control (⌃)"),
    ];
    let mut group = div().flex().items_center().gap(px(6.0));
    for (target, suffix, text) in options {
        let id = SharedString::from(format!("{id_prefix}-{suffix}"));
        group = group.child(choice_button(
            id,
            text,
            current == target,
            theme,
            cx.listener(move |view, _, _, cx| on_select(view, target, cx)),
        ));
    }

    setting_row(
        label,
        "远控 macOS 会话内自动映射生效",
        border_bottom,
        theme,
        group.into_any_element(),
    )
}
