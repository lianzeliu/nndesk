//! 本机 ID 卡右侧紧凑账号区：非阻塞登录/注册、设备立即同步与退出登录，
//! 服务器地址复用卡内「自建服务器 / 中继」区，并提供本机节点 ID 快捷复制。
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

use crate::{
    console::{AccountBusyState, MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{soft_tag, status_dot},
    },
};

/// 渲染本机 ID 卡右侧的紧凑账号区：未登录为用户名/密码/登录/注册，
/// 已登录为账号名/同步状态/立即同步/退出；底部小字保留 P2P 节点标识复制。
pub fn render_account_panel(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let account = &view.account_snapshot;
    let busy = view.account_busy.is_busy();
    let endpoint_full = view.node_status.endpoint_id.as_str().to_owned();
    let endpoint_short = view.node_status.endpoint_id.short_label();
    let endpoint_copy = endpoint_full.clone();
    let mut col = div().flex().flex_col().gap(px(8.0)).min_w_0();
    if account.signed_in {
        let syncing = view.account_busy == AccountBusyState::Syncing;
        let signing_out = view.account_busy == AccountBusyState::SigningOut;
        let username = account
            .username
            .clone()
            .unwrap_or_else(|| "已登录用户".to_owned());
        let sync_line = match &account.last_synced_at {
            Some(ts) => format!("{} · 最近同步 {}", account.sync_summary, ts),
            None => account.sync_summary.clone(),
        };
        col = col
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("账号登录"),
                    )
                    .child(soft_tag(theme, "已登录")),
            )
            .child(
                div()
                    .text_size(theme.text_body)
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate()
                    .child(username),
            )
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(sync_line),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("account-sync-now")
                            .primary()
                            .small()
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
                    ),
            );
    } else {
        let register_mode = view.account_register_mode;
        col = col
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
                    .items_center()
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
                    ),
            );
    }
    col.child(
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(status_dot(theme, view.node_status.ready))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(ThemeTokens::mono_font_family())
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .child(endpoint_full),
            )
            .child(
                Button::new("account-copy-endpoint")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Copy)
                    .label("复制")
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.copy_text(
                            &endpoint_copy,
                            format!("已复制本机 EndpointId：{endpoint_short}"),
                            cx,
                        );
                    })),
            ),
    )
    .into_any_element()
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

/// 获取当前生效的自建服务器地址（优先界面偏好，其次账号快照）。
fn effective_server_url(view: &MainConsoleView) -> String {
    let from_prefs = view.ui_prefs.server_url.trim();
    if !from_prefs.is_empty() {
        from_prefs.to_owned()
    } else {
        view.account_snapshot.server_url.trim().to_owned()
    }
}
