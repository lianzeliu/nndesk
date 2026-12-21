//! 设置页「网络与驱动」分页链路诊断段实现及复用的设置行与分段按钮构造器（键盘段拆离在 `console/settings_keyboard_tab.rs`）。
//!
//! @author kongweiguang

#[path = "settings_keyboard_tab.rs"]
mod keyboard_tab;

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, SharedString,
    component::{Disableable as _, Sizable as _, button::Button, input::Input},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::transport::RelayPolicy;

pub(crate) use keyboard_tab::render_keyboard_tab;

use crate::{
    console::{MainConsoleView, NoticeKind, quick_assist::CONNECT_ROW_H},
    link_diagnostics_panel::{LinkDiagSectionSpec, render_link_diagnostics_section},
    theme::{ThemeTokens, ui_surface::panel_card},
};

/// 渲染快速连接本机 ID 卡内的「自建服务器 / 中继」区：同一地址同时作账号/ID 解析与中继，
/// 保存地址即同步中继指向该服务器（二合一），不再有独立 P2P 中继地址行。
pub(crate) fn render_server_relay_section(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let probe_busy = view.server_probe_busy;
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("自建服务器 / 中继"),
                )
                .child(
                    Button::new("settings-test-server")
                        .outline()
                        .small()
                        .h(px(CONNECT_ROW_H))
                        .min_h(px(CONNECT_ROW_H))
                        .max_h(px(CONNECT_ROW_H))
                        .disabled(probe_busy)
                        .label(if probe_busy {
                            "探测中…"
                        } else {
                            "测试连通性"
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.server_probe_busy {
                                return;
                            }
                            let url = view.server_url_input.read(cx).value().trim().to_owned();
                            let url_for_probe = url.clone();
                            let bridge = Arc::clone(&view.bridge);
                            view.server_probe_busy = true;
                            view.server_probe_note = None;
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                let res =
                                    cx.background_executor()
                                        .spawn(async move {
                                            bridge.test_server_connection(&url_for_probe)
                                        })
                                        .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.server_probe_busy = false;
                                    match res {
                                        Ok(probe) => {
                                            // 绿点小卡两行：标题只报结论与延迟，地址细节放第二行小字。
                                            let (title, detail) = match &probe.relay_url {
                                                Some(relay_url) => {
                                                    let port_suffix = match probe.relay_quic_port {
                                                        Some(port) => format!(" · UDP {port}"),
                                                        None => String::new(),
                                                    };
                                                    (
                                                        format!(
                                                            "连通正常 · 延迟 {} ms · 中继可用",
                                                            probe.latency_ms
                                                        ),
                                                        format!("{relay_url}{port_suffix}"),
                                                    )
                                                }
                                                None => (
                                                    format!(
                                                        "连通正常 · 延迟 {} ms · 纯目录/直连",
                                                        probe.latency_ms
                                                    ),
                                                    "未通告内置中继".to_owned(),
                                                ),
                                            };
                                            view.server_probe_note = Some((true, title, detail));
                                            if view.commit_ui_prefs_change(
                                                |p| p.server_url = url.clone(),
                                                cx,
                                            ) {
                                                view.account_snapshot.server_url = url;
                                            }
                                            cx.notify();
                                        }
                                        Err(err) => {
                                            view.server_probe_note =
                                                Some((false, "连通失败".to_owned(), err));
                                            cx.notify();
                                        }
                                    }
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div().flex_1().min_w_0().h(px(CONNECT_ROW_H)).child(
                        Input::new(&view.server_url_input)
                            .min_h(px(CONNECT_ROW_H))
                            .max_h(px(CONNECT_ROW_H)),
                    ),
                )
                .child(
                    Button::new("settings-save-server-url")
                        .small()
                        .w(px(84.0))
                        .h(px(CONNECT_ROW_H))
                        .min_h(px(CONNECT_ROW_H))
                        .max_h(px(CONNECT_ROW_H))
                        .flex_shrink_0()
                        .label("保存地址")
                        .on_click(cx.listener(|view, _, window, cx| {
                            let url = view.server_url_input.read(cx).value().trim().to_owned();
                            if url.is_empty() {
                                view.show_notice(
                                    NoticeKind::Error,
                                    "自建服务器地址不能为空（所有连接经自建服务器协调）",
                                    cx,
                                );
                                return;
                            }
                            if view.commit_ui_prefs_change(|p| p.server_url = url.clone(), cx) {
                                view.account_snapshot.server_url = url.clone();
                                // 中继直接按已配置的自建服务器地址走，不再探测/推荐切换。
                                let relay_url = url.clone();
                                view.commit_settings_change(
                                    |draft| {
                                        draft.relay_policy = RelayPolicy::Custom(vec![relay_url])
                                    },
                                    window,
                                    cx,
                                );
                                view.show_notice(
                                    NoticeKind::Success,
                                    "已保存自建服务器地址，中继同步指向该服务器",
                                    cx,
                                );
                            } else if let Some(err) = view.last_settings_error().map(str::to_owned)
                            {
                                view.show_notice(NoticeKind::Error, format!("保存失败：{err}"), cx);
                            }
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div().flex_1().min_w_0().h(px(CONNECT_ROW_H)).child(
                        Input::new(&view.server_access_key_input)
                            .min_h(px(CONNECT_ROW_H))
                            .max_h(px(CONNECT_ROW_H)),
                    ),
                )
                .child(
                    Button::new("settings-save-access-key")
                        .small()
                        .w(px(84.0))
                        .h(px(CONNECT_ROW_H))
                        .min_h(px(CONNECT_ROW_H))
                        .max_h(px(CONNECT_ROW_H))
                        .flex_shrink_0()
                        .label("保存密钥")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let key = view
                                .server_access_key_input
                                .read(cx)
                                .value()
                                .trim()
                                .to_owned();
                            if view
                                .commit_ui_prefs_change(|p| p.server_access_key = key.clone(), cx)
                            {
                                view.show_notice(
                                    NoticeKind::Success,
                                    "已保存服务器访问密钥（API 与中继立即生效）",
                                    cx,
                                );
                            } else if let Some(err) = view.last_settings_error().map(str::to_owned)
                            {
                                view.show_notice(NoticeKind::Error, format!("保存失败：{err}"), cx);
                            }
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染「网络与驱动」分页链路诊断段：服务器/中继设置已搬到快速连接本机 ID 卡，此处只保留链路诊断。
pub(crate) fn render_network_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    panel_card(theme)
        .child(render_link_diagnostics_section(
            LinkDiagSectionSpec {
                id_prefix: "settings-net",
                expanded: view.link_diag.expanded,
                compact: false,
                model: view.build_console_link_diag_model(),
                on_toggle: cx.listener(|view, _, _, cx| {
                    view.toggle_console_link_diag(cx);
                }),
                on_run_probe: cx.listener(|view, _, _, cx| {
                    view.trigger_console_link_diag(cx);
                }),
                on_copy_rules: cx.listener(|view, _, _, cx| {
                    view.copy_console_proxy_rules(cx);
                }),
                on_copy_ai_prompt: cx.listener(|view, _, _, cx| {
                    view.copy_console_ai_prompt(cx);
                }),
            },
            theme,
        ))
        .into_any_element()
}

/// 设置行右侧状态指示器的语义级别（圆点传递语义色，文字保持高对比度可读）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SettingStatusTone {
    Success,
    Warning,
    Muted,
}

/// 计算设置行状态指示点与标签前景色：
/// `Success` / `Warning` 均使用 `theme.foreground` 保障浅/深双主题满足 WCAG AA（>= 4.5:1），
/// 靠语义圆点色传达状态；`Muted` 使用 `theme.muted`。
pub(crate) const fn setting_status_colors(
    tone: SettingStatusTone,
    theme: ThemeTokens,
) -> (Hsla, Hsla) {
    match tone {
        SettingStatusTone::Success => (theme.success, theme.foreground),
        SettingStatusTone::Warning => (theme.warning, theme.foreground),
        SettingStatusTone::Muted => (theme.muted, theme.muted),
    }
}

/// 渲染设置行右侧共享的「语义圆点 + 状态标签」轻量指示器，统一服务行与硬件编解码行并消除对比度缺陷。
pub(crate) fn setting_status_indicator(
    label: &'static str,
    tone: SettingStatusTone,
    theme: ThemeTokens,
) -> AnyElement {
    let (dot_color, text_color) = setting_status_colors(tone, theme);
    let dot_size = theme.metrics.gap_sm;
    div()
        .flex()
        .items_center()
        .gap(theme.metrics.gap_sm)
        .text_size(theme.text_xs)
        .text_color(text_color)
        .child(div().w(dot_size).h(dot_size).rounded_full().bg(dot_color))
        .child(label)
        .into_any_element()
}

/// 渲染设置项双列行，支持传入自定义富文本或带状态图标的副标题元素。
pub(crate) fn setting_row_with_desc(
    title: impl Into<SharedString>,
    desc: AnyElement,
    show_divider: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(px(16.0))
        .gap_y(px(8.0))
        .pb(if show_divider { px(12.0) } else { px(0.0) })
        .when(show_divider, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .gap(px(2.0))
                .min_w(px(200.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .child(desc),
        )
        .child(div().flex_shrink_0().max_w_full().child(control))
        .into_any_element()
}

/// 渲染标准设置项双列行（左侧主副标题 + 右侧控件）。
pub(crate) fn setting_row(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    border_bottom: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    let desc = div()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(description.into())
        .into_any_element();
    setting_row_with_desc(title, desc, border_bottom, theme, control)
}

/// 渲染支持禁用态的分段选择胶囊按钮，遵循桌面端默认指针、按压反馈与令牌高度。
pub(crate) fn choice_button_with_disabled(
    id: impl Into<SharedString>,
    label: &'static str,
    selected: bool,
    disabled: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id.into())
        .h(theme.metrics.control_height_sm)
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .bg(if selected {
            theme.accent_soft
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(theme.text_xs)
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if selected {
            theme.accent
        } else {
            theme.foreground
        })
        .when(disabled, |el| el.opacity(0.48))
        .when(!disabled, |el| {
            el.hover(move |style| {
                if selected {
                    style
                } else {
                    style.bg(theme.hover)
                }
            })
            .active(move |style| style.bg(theme.selected))
            .on_click(on_click)
        })
        .child(label)
        .into_any_element()
}

/// 渲染设置页分段选择胶囊按钮，选中态采用清晰 `accent` 描边与 `accent_soft` 填充。
pub(crate) fn choice_button(
    id: impl Into<SharedString>,
    label: &'static str,
    active: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    choice_button_with_disabled(id, label, active, false, theme, on_click)
}
