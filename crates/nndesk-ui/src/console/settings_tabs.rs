//! 设置页「网络」分页实现及复用的设置行与分段按钮构造器（「键盘」分页拆离在 `console/settings_keyboard_tab.rs`）。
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
    console::{MainConsoleView, NoticeKind},
    link_diagnostics_panel::{LinkDiagSectionSpec, render_link_diagnostics_section},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 渲染「网络」分页：自建服务器地址/访问密钥/本机自定义 ID、Iroh 中继策略与自定义 Relay 地址。
pub(crate) fn render_network_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    // 中继只能用自建服务器：旧配置的「仅直连」读入时已迁移为默认自建服务器，UI 不再提供该选项。
    let is_custom_relay =
        view.editing_custom_relay || matches!(settings.relay_policy, RelayPolicy::Custom(_));
    let probe_busy = view.server_probe_busy;
    let probe_note = view.server_probe_note.clone();

    let server_card = panel_card(theme)
        .child(section_header(
            theme,
            "自建服务器（nnDesk Server）",
            Some(SharedString::from(
                "所有连接经自建服务器协调：自定义 ID 解析、账号设备簿与中继打洞",
            )),
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&view.server_url_input)),
                )
                .child(
                    Button::new("settings-save-server-url")
                        .small()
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
                                        draft.relay_policy =
                                            RelayPolicy::Custom(vec![relay_url])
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
                )
                .child(
                    Button::new("settings-test-server")
                        .outline()
                        .small()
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
                                            let port_suffix = match probe.relay_quic_port {
                                                Some(port) => format!(" · UDP {port}"),
                                                None => String::new(),
                                            };
                                            view.server_probe_note = Some((
                                                true,
                                                format!(
                                                    "连通正常 · 延迟 {} ms · {}{port_suffix}",
                                                    probe.latency_ms, probe.relay_status
                                                ),
                                            ));
                                            if view.commit_ui_prefs_change(
                                                |p| p.server_url = url.clone(),
                                                cx,
                                            ) {
                                                view.account_snapshot.server_url = url;
                                            }
                                            cx.notify();
                                        }
                                        Err(err) => {
                                            view.server_probe_note = Some((false, err));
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
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&view.server_access_key_input)),
                )
                .child(
                    Button::new("settings-save-access-key")
                        .small()
                        .label("保存密钥")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let key = view
                                .server_access_key_input
                                .read(cx)
                                .value()
                                .trim()
                                .to_owned();
                            if view.commit_ui_prefs_change(
                                |p| p.server_access_key = key.clone(),
                                cx,
                            ) {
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
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&view.custom_alias_input)),
                )
                .child(
                    Button::new("settings-save-custom-alias")
                        .small()
                        .disabled(view.custom_alias_busy)
                        .label(if view.custom_alias_busy {
                            "保存中…"
                        } else {
                            "保存自定义 ID"
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.custom_alias_busy {
                                return;
                            }
                            let alias = view
                                .custom_alias_input
                                .read(cx)
                                .value()
                                .trim()
                                .to_owned();
                            let bridge = Arc::clone(&view.bridge);
                            view.custom_alias_busy = true;
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                let alias_for_save = alias.clone();
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        bridge.set_custom_alias(&alias_for_save)
                                    })
                                    .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.custom_alias_busy = false;
                                    match res {
                                        Ok(()) => {
                                            let _ = view.commit_ui_prefs_change(
                                                |p| p.custom_alias = alias.clone(),
                                                cx,
                                            );
                                            view.show_notice(
                                                NoticeKind::Success,
                                                if alias.is_empty() {
                                                    "已清除本机自定义 ID".to_owned()
                                                } else {
                                                    format!("本机自定义 ID 已设为「{alias}」")
                                                },
                                                cx,
                                            );
                                        }
                                        Err(err) => {
                                            view.show_notice(NoticeKind::Error, err, cx);
                                        }
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("自定义 ID 需先登录账号设置，全局唯一；他人在快速连接输入该 ID 即可连接本机（仍需验证码/无人值守密码）。"),
        )
        .when_some(probe_note, |card, (ok, text)| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(if ok { theme.success_text } else { theme.danger })
                    .child(text),
            )
        })
        ;

    let relay_card = panel_card(theme)
        .child(section_header(theme, "P2P 传输与中继策略", None))
        .child(setting_row(
            "Iroh 中继策略",
            "优先 UDP 打洞直连，仅穿透失败时自动走端到端加密中继",
            true,
            theme,
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-relay-custom",
                    "自建私有中继",
                    is_custom_relay,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = true;
                        let urls = parse_relay_urls(&view.custom_relay_input.read(cx).value());
                        if urls.is_empty() {
                            view.settings_save_error = None;
                            view.settings_status_note =
                                Some("请输入自建 iroh-relay 地址并点击“应用地址”保存".to_owned());
                            cx.notify();
                        } else {
                            view.commit_settings_change(
                                |draft| draft.relay_policy = RelayPolicy::Custom(urls),
                                window,
                                cx,
                            );
                        }
                    }),
                ))
                .into_any_element(),
        ))
        .when(is_custom_relay, |card| {
            card.child(
                div()
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&view.custom_relay_input)),
                    )
                    .child(
                        Button::new("settings-apply-custom-relay")
                            .small()
                            .label("应用地址")
                            .on_click(cx.listener(|view, _, window, cx| {
                                let urls =
                                    parse_relay_urls(&view.custom_relay_input.read(cx).value());
                                view.commit_settings_change(
                                    |draft| draft.relay_policy = RelayPolicy::Custom(urls),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
        })
        .child(
            div()
                .pt(px(10.0))
                .border_t_1()
                .border_color(theme.border)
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
                )),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(server_card)
        .child(relay_card)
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

/// 将逗号或换行分隔的自定义私有中继 URL 文本清洗为非空地址列表。
fn parse_relay_urls(raw: &str) -> Vec<String> {
    raw.split([',', '\n', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}
