//! 设备详情页顶部「设备指挥卡」（Device Command Header Card）与大号 `44×44` 原创几何系统图标。
//!
//! 严格遵循 Apple HIG 原生极简美学：干净表面 + `1px` 细描边 + 清晰的身份/状态信息 + 分层主次 CTA
//! （在线：`连接桌面` + `观看模式`；已连接：`显示远控窗口` + 柔和危险描边 `断开连接`；离线：`局域网唤醒` 或 `设备离线`），
//! 彻底告别花哨深蓝光环背景与装饰噪点。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, Role, anchored,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, Device, DeviceOs, StreamProfile};

use crate::{
    console::{
        MainConsoleView, NoticeKind,
        device_detail::render_device_context_menu,
        device_grid::{device_codec_badge, device_path_badge},
        device_hero::render_command_status_pill,
    },
    theme::ThemeTokens,
};

/// 渲染顶部设备指挥卡：左侧 `44×44` 系统图标与精炼技术摘要，右侧清晰分层操作 CTA 与 `⋮` 菜单，
/// 已建立远控时于卡片底部内嵌一条极克制的活跃会话提示带。
pub(super) fn render_device_command_card(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    // 详情标题：有自定义 ID 的机器（我的设备/其他设备一致）显示「ID · 电脑名」，
    // 没设 ID 或电脑名为空/与 ID 相同时只显示其一；菜单/重命名仍用真实电脑名。
    let device_name = match device
        .custom_alias
        .as_deref()
        .map(str::trim)
        .filter(|alias| !alias.is_empty())
    {
        Some(alias) if !device.name.trim().is_empty() && device.name.trim() != alias => {
            format!("{alias} · {}", device.name)
        }
        Some(alias) => alias.to_owned(),
        None => device.name.clone(),
    };
    let menu_device_name = device.name.clone();
    let connected = active_sessions > 0;
    let has_wol = device.wol.is_some();
    let launching = view.session_launching_for == Some(device_id);
    let summary_line = format_device_command_summary(device, online, active_sessions);

    let cta_cluster = render_command_cta_cluster(
        CommandCtaSpec {
            device: device.clone(),
            device_id,
            device_name: menu_device_name,
            online,
            connected,
            active_sessions,
            has_wol,
            launching,
            menu_open: view.device_menu_open,
            default_profile,
        },
        theme,
        cx,
    );

    div()
        .id("device-command-header-card")
        .relative()
        .flex_shrink_0()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(if connected {
            theme.accent.opacity(0.42)
        } else {
            theme.border_strong
        })
        .bg(theme.surface)
        .shadow_sm()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(20.0))
                .py(px(18.0))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.0))
                        .flex()
                        .items_center()
                        .gap(px(14.0))
                        .child(render_os_badge_lg(theme, device.os, online || connected))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(theme.text_title)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .child(device_name),
                                        )
                                        .child(render_command_status_pill(
                                            theme,
                                            online || connected,
                                            if online || connected {
                                                "在线"
                                            } else {
                                                "离线"
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(if connected {
                                            theme.accent
                                        } else {
                                            theme.muted
                                        })
                                        .truncate()
                                        .child(summary_line),
                                ),
                        ),
                )
                .child(cta_cluster),
        )
        .when(connected, |card| {
            let status_text = if active_sessions > 1 {
                format!("正在远控此设备 · {active_sessions} 个活跃窗口")
            } else {
                "正在远控此设备".to_owned()
            };
            card.child(
                div()
                    .id("device-command-connected-strip")
                    .w_full()
                    .px(px(20.0))
                    .py(px(9.0))
                    .rounded_b(px(9.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(theme.accent_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .child(Icon::new(IconName::MonitorPlay).size(px(14.0)))
                            .child(status_text),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child("端到端加密通道已建立"),
                    ),
            )
        })
        .into_any_element()
}

/// 顶部设备指挥卡右侧 CTA 渲染参数集合。
struct CommandCtaSpec {
    device: Device,
    device_id: nndesk_domain::DeviceId,
    device_name: String,
    online: bool,
    connected: bool,
    active_sessions: usize,
    has_wol: bool,
    launching: bool,
    menu_open: bool,
    default_profile: StreamProfile,
}

/// 渲染指挥卡右侧操作簇：根据已连接 / 在线 / 离线含 WoL / 纯离线四态呈现主次操作按钮及 `⋮` 更多菜单。
fn render_command_cta_cluster(
    spec: CommandCtaSpec,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = spec.device_id;
    let profile_connect = spec.default_profile.clone();
    let profile_view = spec.default_profile;

    let mut cluster = div().flex_shrink_0().flex().items_center().gap(px(8.0));

    if spec.connected {
        cluster = cluster
            .child(
                Button::new("device-cmd-focus")
                    .primary()
                    .icon(IconName::MonitorPlay)
                    .label("显示远控窗口")
                    .on_click(cx.listener(move |view, _, _, cx| {
                        match view.bridge.focus_device_session(&device_id) {
                            Ok(()) => view.show_notice(NoticeKind::Info, "已前置显示远控窗口", cx),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
            )
            .child(
                div()
                    .id("device-cmd-disconnect")
                    .role(Role::Button)
                    .aria_label("断开连接")
                    .h(px(32.0))
                    .px(px(12.0))
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.danger.opacity(0.45))
                    .bg(theme.background)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(theme.text_sm)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .hover(move |style| style.bg(theme.danger_hover).border_color(theme.danger))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        match view.bridge.disconnect_device_sessions(&device_id) {
                            Ok(()) => {
                                view.refresh_snapshots(cx);
                                view.show_notice(
                                    NoticeKind::Info,
                                    "已断开该设备的全部活跃远控会话",
                                    cx,
                                );
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    }))
                    .child("断开连接"),
            );
    } else if spec.online {
        cluster = cluster
            .child(
                Button::new("device-cmd-connect")
                    .primary()
                    .disabled(spec.launching)
                    .icon(IconName::Monitor)
                    .label(if spec.launching {
                        "连接中…"
                    } else {
                        "连接桌面"
                    })
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.launch_device_session(
                            device_id,
                            AccessMode::FullControl,
                            profile_connect.clone(),
                            None,
                            window,
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("device-cmd-viewonly")
                    .outline()
                    .disabled(spec.launching)
                    .icon(IconName::Eye)
                    .label("观看模式")
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.launch_device_session(
                            device_id,
                            AccessMode::ViewOnly,
                            profile_view.clone(),
                            None,
                            window,
                            cx,
                        );
                    })),
            );
    } else if spec.has_wol {
        cluster = cluster.child(
            Button::new("device-cmd-wol")
                .primary()
                .icon(IconName::Power)
                .label("局域网唤醒")
                .on_click(cx.listener(
                    move |view, _, _, cx| match view.bridge.wake_device(device_id) {
                        Ok(()) => view.show_notice(
                            NoticeKind::Success,
                            "已向离线设备发送 Wake-on-LAN 魔术包",
                            cx,
                        ),
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    },
                )),
        );
    } else {
        cluster = cluster.child(
            Button::new("device-cmd-offline")
                .outline()
                .disabled(true)
                .icon(IconName::Monitor)
                .label("设备离线"),
        );
    }

    cluster
        .child(
            div()
                .relative()
                .flex_shrink_0()
                .child(
                    div()
                        .id("device-more-menu-trigger")
                        .role(Role::Button)
                        .aria_label("更多设备操作")
                        .w(px(32.0))
                        .h(px(32.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(if spec.menu_open {
                            theme.border_strong
                        } else {
                            theme.border
                        })
                        .bg(if spec.menu_open {
                            theme.hover
                        } else {
                            theme.background
                        })
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .tooltip(|window, cx| Tooltip::new("更多设备操作").build(window, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.device_menu_open = !view.device_menu_open;
                            view.more_actions_open = false;
                            window.focus(&view.focus_handle, cx);
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::EllipsisVertical).small()),
                )
                .when(spec.menu_open, |anchor_host| {
                    anchor_host.child(
                        div().absolute().top_full().right_0().child(
                            deferred(
                                anchored()
                                    .anchor(Anchor::TopRight)
                                    .snap_to_window_with_margin(px(8.0))
                                    .child(render_device_context_menu(
                                        spec.device.clone(),
                                        spec.device_name,
                                        spec.active_sessions,
                                        theme,
                                        cx,
                                    )),
                            )
                            .with_priority(1),
                        ),
                    )
                }),
        )
        .into_any_element()
}

/// 生成设备指挥卡第二行精炼技术摘要：优先突出活跃远控、其次展示系统与链路/编码参数，离线诚实说明 WoL 能力。
fn format_device_command_summary(device: &Device, online: bool, active_sessions: usize) -> String {
    let os_label = match device.os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Remote Host",
    };
    if active_sessions > 0 {
        return format!(
            "正在远控 · {active_sessions} 个会话 · {os_label} · {}",
            device_codec_badge(device)
        );
    }
    if online {
        return format!(
            "{os_label} · {} · {}",
            device_path_badge(device),
            device_codec_badge(device)
        );
    }
    if device.wol.is_some() {
        format!(
            "{os_label} · 已配置局域网唤醒 · {}",
            device_path_badge(device)
        )
    } else {
        format!("{os_label} · 设备当前离线 · 待目标主机上线后即可连接")
    }
}

/// 渲染 `44×44` 圆角承载的大号原创几何系统图标（Windows 四宫格 / macOS 极简显示器 / Linux 终端）。
fn render_os_badge_lg(theme: ThemeTokens, os: DeviceOs, online: bool) -> AnyElement {
    let bg = if !online {
        theme.os_offline
    } else {
        match os {
            DeviceOs::Windows => theme.os_windows,
            DeviceOs::MacOs => theme.os_macos,
            DeviceOs::Linux => theme.os_linux,
            DeviceOs::Unknown => theme.muted,
        }
    };
    let fg = theme.primary_foreground;
    let glyph: AnyElement = match os {
        DeviceOs::Windows => {
            let pane = || div().w(px(9.0)).h(px(9.0)).rounded(px(2.0)).bg(fg);
            div()
                .flex()
                .flex_col()
                .gap(px(2.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(2.5))
                        .child(pane())
                        .child(pane()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(2.5))
                        .child(pane())
                        .child(pane()),
                )
                .into_any_element()
        }
        DeviceOs::MacOs => div()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w(px(23.0))
                    .h(px(16.0))
                    .rounded(px(3.0))
                    .border(px(2.0))
                    .border_color(fg),
            )
            .child(div().w(px(3.5)).h(px(3.0)).bg(fg))
            .child(div().w(px(12.0)).h(px(2.0)).rounded_full().bg(fg))
            .into_any_element(),
        DeviceOs::Linux => Icon::new(IconName::SquareTerminal)
            .size(px(22.0))
            .text_color(fg)
            .into_any_element(),
        DeviceOs::Unknown => Icon::new(IconName::Monitor)
            .size(px(21.0))
            .text_color(fg)
            .into_any_element(),
    };

    div()
        .w(px(44.0))
        .h(px(44.0))
        .flex_shrink_0()
        .rounded(px(11.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .child(glyph)
        .into_any_element()
}
