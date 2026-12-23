//! 本机 ID 卡右侧紧凑账号区：非阻塞登录/注册、设备立即同步与退出登录，
//! 服务器地址复用卡内「自建服务器 / 中继」区。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, Window,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};

use nndesk_domain::{DeviceStatus, ONLINE_HEARTBEAT_SECS};

use crate::{
    bridge::IncomingControllerSession,
    console::{AccountBusyState, MainConsoleView, NoticeKind},
    theme::{ThemeTokens, ui_surface::soft_tag},
};

/// 渲染本机 ID 卡右侧的紧凑账号区：未登录为用户名/密码/登录/注册，
/// 已登录为账号名/同步状态/立即同步/退出；被控时账号行最右侧显示小蓝块。
pub fn render_account_panel(
    view: &MainConsoleView,
    theme: ThemeTokens,
    controllers: &[IncomingControllerSession],
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let account = &view.account_snapshot;
    let busy = view.account_busy.is_busy();
    let mut col = div().flex().flex_col().gap(px(8.0)).min_w_0();
    if account.signed_in {
        let syncing = view.account_busy == AccountBusyState::Syncing;
        let signing_out = view.account_busy == AccountBusyState::SigningOut;
        let username = account
            .username
            .clone()
            .unwrap_or_else(|| "已登录用户".to_owned());
        // 同步回显两行短文案：账号设备数含本机（远程同步集 + 本机 1 台），
        // 在线数含本机（远程在线 + 本机）；本机在线判断依据为已登录且已有
        // 成功同步记录（last_synced_at），未同步完成时走「正在同步」形态不计数。
        // 侧栏「我的设备」仍只数远程设备，不受此口径影响；不再显示免密主控数。
        let synced_ids = &account.synced_endpoint_ids;
        let remote_online_count = view
            .devices
            .iter()
            .filter(|device| {
                device.status == DeviceStatus::Online
                    && synced_ids
                        .iter()
                        .any(|ep| ep == device.endpoint_id.as_str())
            })
            .count();
        let (sync_line_1, sync_line_2) = match &account.last_synced_at {
            Some(ts) => (
                format!(
                    "{} 台账号设备 · 在线 {} 台",
                    synced_ids.len() + 1,
                    remote_online_count + 1
                ),
                format!("心跳 {ONLINE_HEARTBEAT_SECS}s · 同步 {ts}"),
            ),
            None => (
                "正在同步账号设备…".to_owned(),
                format!("心跳 {ONLINE_HEARTBEAT_SECS}s"),
            ),
        };
        col = col
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .min_h(px(86.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .text_color(theme.muted)
                                    .child("账号"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(22.0))
                                            .font_weight(FontWeight::BOLD)
                                            .truncate()
                                            .child(username),
                                    )
                                    .child(soft_tag(theme, "已登录")),
                            ),
                    )
                    .child(render_controlled_block_column(view, controllers, theme, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(sync_line_1),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.subtle)
                            .child(sync_line_2),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("account-sync-now")
                            .primary()
                            .small()
                            .w(px(110.0))
                            .h(px(36.0))
                            .min_h(px(36.0))
                            .max_h(px(36.0))
                            .disabled(busy)
                            .icon(IconName::RefreshCw)
                            .label(if syncing {
                                "同步中…"
                            } else {
                                "立即同步"
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                if view.account_busy.is_busy() {
                                    return;
                                }
                                view.account_busy = AccountBusyState::Syncing;
                                cx.notify();
                                let bridge = Arc::clone(&view.bridge);
                                cx.spawn(async move |this, cx| {
                                    let res = cx
                                        .background_executor()
                                        .spawn(async move { bridge.sync_account_devices() })
                                        .await;
                                    let _ = this.update(cx, |view, cx| {
                                        view.account_busy = AccountBusyState::Idle;
                                        match res {
                                            Ok(count) => {
                                                view.account_snapshot =
                                                    view.bridge.account_snapshot();
                                                view.refresh_snapshots(cx);
                                                view.show_notice(
                                                    NoticeKind::Success,
                                                    format!("设备簿同步完成，共 {count} 台设备"),
                                                    cx,
                                                );
                                            }
                                            Err(err) => {
                                                view.show_notice(NoticeKind::Error, err, cx)
                                            }
                                        }
                                    });
                                })
                                .detach();
                            })),
                    )
                    .child(
                        Button::new("account-logout")
                            .ghost()
                            .small()
                            .disabled(busy)
                            .label(if signing_out {
                                "退出中…"
                            } else {
                                "退出登录"
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                if view.account_busy.is_busy() {
                                    return;
                                }
                                view.account_busy = AccountBusyState::SigningOut;
                                cx.notify();
                                let bridge = Arc::clone(&view.bridge);
                                cx.spawn(async move |this, cx| {
                                    let res = cx
                                        .background_executor()
                                        .spawn(async move { bridge.logout_account() })
                                        .await;
                                    let _ = this.update(cx, |view, cx| {
                                        view.account_busy = AccountBusyState::Idle;
                                        match res {
                                            Ok(()) => {
                                                view.account_snapshot =
                                                    view.bridge.account_snapshot();
                                                view.refresh_snapshots(cx);
                                                view.account_error = None;
                                                view.show_notice(
                                                    NoticeKind::Info,
                                                    "已退出自建服务器账号",
                                                    cx,
                                                );
                                            }
                                            Err(err) => {
                                                view.show_notice(NoticeKind::Error, err, cx)
                                            }
                                        }
                                    });
                                })
                                .detach();
                            })),
                    )
                    .child(div().flex_1())
                    .child(render_host_service_toggle(view, theme, cx)),
            );
    } else {
        let register_mode = view.account_register_mode;
        col = col
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .min_h(px(86.0))
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(if register_mode {
                                "注册账号"
                            } else {
                                "账号登录"
                            }),
                    )
                    .child(render_controlled_block_column(view, controllers, theme, cx)),
            )
            .child(Input::new(&view.account_username_input))
            .child(Input::new(&view.account_password_input))
            .when_some(view.account_error.clone(), |col, err| {
                col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.danger)
                        .child(err),
                )
            })
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("account-submit-auth")
                            .primary()
                            .small()
                            .disabled(busy)
                            .label(if busy {
                                if register_mode {
                                    "正在注册…"
                                } else {
                                    "正在登录…"
                                }
                            } else if register_mode {
                                "注册并登录"
                            } else {
                                "登录"
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                submit_account_auth(view, window, cx);
                            })),
                    )
                    .child(
                        Button::new("account-toggle-mode")
                            .ghost()
                            .small()
                            .disabled(busy)
                            .label(if register_mode {
                                "返回登录"
                            } else {
                                "注册"
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.account_register_mode = !view.account_register_mode;
                                view.account_error = None;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(render_host_service_toggle(view, theme, cx)),
            );
    }
    if let Some(err) = account.sync_error.clone() {
        col = col.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(format!("同步失败：{err}")),
        );
    }
    if let Some(warning) = account.fingerprint_warning.clone() {
        col = col.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(warning),
        );
    }
    col.into_any_element()
}

/// 统一异步执行账号登录或注册请求（提交前自动保存服务器地址，登录后同步最新中继设置与设备簿）。
pub(crate) fn submit_account_auth(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.account_busy.is_busy() {
        return;
    }
    let input_server = view.server_url_input.read(cx).value().trim().to_owned();
    let server_url = if !input_server.is_empty() {
        input_server
    } else {
        effective_server_url(view)
    };
    if !server_url.is_empty()
        && server_url != view.ui_prefs.server_url
        && view.commit_ui_prefs_change(|prefs| prefs.server_url = server_url.clone(), cx)
    {
        view.account_snapshot.server_url = server_url.clone();
    }
    let username = view
        .account_username_input
        .read(cx)
        .value()
        .trim()
        .to_owned();
    let password = view.account_password_input.read(cx).value().to_string();
    let register_mode = view.account_register_mode;
    let bridge = Arc::clone(&view.bridge);

    view.account_busy = AccountBusyState::Submitting;
    view.account_error = None;
    cx.notify();

    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                if register_mode {
                    bridge.register_account(&server_url, &username, &password)
                } else {
                    bridge.login_account(&server_url, &username, &password)
                }
            })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.account_busy = AccountBusyState::Idle;
            match result {
                Ok(snapshot) => {
                    view.account_snapshot = snapshot;
                    view.account_error = None;
                    let latest_settings = view.bridge.settings();
                    view.sync_settings_from_saved(latest_settings, window, cx);
                    view.refresh_snapshots(cx);
                    view.show_notice(
                        NoticeKind::Success,
                        if register_mode {
                            "账号注册并登录成功"
                        } else {
                            "已登录自建服务器账号"
                        },
                        cx,
                    );
                }
                Err(err) => {
                    view.account_error = Some(err);
                    cx.notify();
                }
            }
        });
    })
    .detach();
}

/// 被控服务单个启停按键（与「立即同步」同大 110×36）：放在同步/登录按钮行最右侧，
/// 底边与「立即同步」按钮对齐、右对齐；运行中红色「停止服务」，停止时蓝色「启动服务」。
fn render_host_service_toggle(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let svc = &view.host_service_status;
    if !svc.supported {
        return div()
            .flex_shrink_0()
            .w(px(110.0))
            .h(px(36.0))
            .into_any_element();
    }
    let busy = view.host_service_busy.is_some();
    let running = svc.running;
    let label = if busy {
        if running {
            "停止中…"
        } else {
            "启动中…"
        }
    } else if running {
        "停止服务"
    } else {
        "启动服务"
    };
    div()
        .id("home-host-service-toggle")
        .flex_shrink_0()
        .w(px(110.0))
        .h(px(36.0))
        .rounded(theme.radius_panel)
        .bg(if running { theme.danger } else { theme.accent })
        .text_color(theme.primary_foreground)
        .when(!busy, |d| d.cursor_pointer().hover(|s| s.opacity(0.92)))
        .flex()
        .items_center()
        .justify_center()
        .text_size(theme.text_sm)
        .font_weight(FontWeight::BOLD)
        .on_click(cx.listener(move |view, _, window, cx| {
            if view.host_service_busy.is_some() {
                return;
            }
            if view.host_service_status.running {
                view.stop_host_service_async(window, cx);
            } else {
                view.start_host_service_async(window, cx);
            }
        }))
        .child(label)
        .into_any_element()
}

/// 账号区最右侧被控列（宽 190）：蓝块 110×50 靠右（绿点在上、「被控中」
/// 三字在下，点击跳转详情），下方逐台列出控制者（机名完整 + 各自时长，
/// 右对齐，最多 3 台、超出写「等N台」），利用同步回显右侧的空白高度。
/// 列高超出账号行预留的 86px 部分用负下边距抵消，列表溢进空白区而不撑卡片；
/// 未被控时整列留空占位，出现/消失不跳动；时长随快照刷新（connected_secs）。
fn render_controlled_block_column(
    view: &MainConsoleView,
    controllers: &[IncomingControllerSession],
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let column = div()
        .flex_shrink_0()
        .w(px(190.0))
        .flex()
        .flex_col()
        .items_end()
        .gap(px(4.0));
    // 同一设备多会话只列一台（取连接最久的），按时长降序逐台列出。
    let mut devices: Vec<&IncomingControllerSession> = Vec::new();
    for item in controllers {
        match devices
            .iter_mut()
            .find(|seen| seen.peer_endpoint == item.peer_endpoint)
        {
            Some(seen) => {
                if item.connected_secs > seen.connected_secs {
                    *seen = item;
                }
            }
            None => devices.push(item),
        }
    }
    devices.sort_by_key(|item| std::cmp::Reverse(item.connected_secs));
    let mut lines: Vec<String> = devices
        .iter()
        .take(3)
        .map(|item| {
            let name = if item.client_name.trim().is_empty() {
                "未知设备"
            } else {
                item.client_name.trim()
            };
            format!(
                "{name} · {}",
                format_connected_duration(item.connected_secs)
            )
        })
        .collect();
    if devices.len() > 3 {
        lines.push(format!("等{}台", devices.len() - 3));
    }
    // 蓝块槽位 50 + 间距 4 + 控制者每行 16；超出预留 86 的部分负边距抵消不撑卡。
    let total_h = 54.0 + lines.len() as f32 * 16.0;
    let excess = (total_h - 86.0).max(0.0);
    let _ = view;
    column
        .h(px(total_h.max(86.0)))
        .mb(px(-excess))
        .child(if controllers.is_empty() {
            // 未被控时蓝块槽位留空占位，下方按键位置不变。
            div()
                .flex_shrink_0()
                .w(px(110.0))
                .h(px(50.0))
                .into_any_element()
        } else {
            div()
                .id("home-controlled-block")
                .flex_shrink_0()
                .w(px(110.0))
                .h(px(50.0))
                .rounded(theme.radius_panel)
                .bg(theme.accent)
                .text_color(theme.primary_foreground)
                .cursor_pointer()
                .hover(move |s| s.opacity(0.92))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.open_being_controlled_view(cx);
                }))
                .child(div().size(px(10.0)).rounded_full().bg(theme.success_dot))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::BOLD)
                        .child("被控中"),
                )
                .into_any_element()
        })
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .items_end()
                .text_right()
                .text_size(px(11.0))
                .line_height(px(16.0))
                .text_color(theme.muted)
                .children(lines.into_iter().map(|line| div().child(line))),
        )
        .into_any_element()
}

/// 已连接时长格式化：1 小时内 mm:ss，超 1 小时 h:mm:ss。
fn format_connected_duration(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// 获取当前生效的自建服务器地址（优先界面偏好，其次账号快照）。
fn effective_server_url(view: &MainConsoleView) -> String {
    let from_prefs = view.ui_prefs.server_url.trim();
    if !from_prefs.is_empty() {
        from_prefs.to_owned()
    } else {
        view.account_snapshot.server_url.trim().to_owned()
    }
}
