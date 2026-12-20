//! 快速连接视图：顶部一体化焦点连接条（智能解析分享口令/自定义 ID + 最近连接胶囊），
//! 下方本机连接凭证卡（`quick_assist_local.rs`）。局域网 mDNS 发现入口已移除。
//!
//! 严格适配最小窗宽 `900px`：输入栏与双卡在窄窗下平滑折行，绝不挤爆或截断关键操作按钮。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Entity, FontWeight, MouseButton, SharedString, Subscription, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, Device, DeviceId, EndpointIdentity};

use crate::{
    bridge::SessionLaunchRequest,
    console::{
        MainConsoleView, NoticeKind, account_view::render_account_panel,
        controlled_view::count_unique_controller_devices,
        quick_assist_local::render_local_device_card, settings_tabs::render_server_relay_section,
    },
    theme::ThemeTokens,
};

pub use crate::console::quick_assist_lan::{
    compact_ticket, format_pin, is_custom_alias_like, parse_assist_share_input,
    preferred_lan_address_label,
};

/// 渲染快速连接主内容区：上卡左右分栏（左本机 ID/密码/服务器，右账号/被控蓝卡），
/// 下卡连接远程设备与本机协助凭证二合一。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("console-pane-quick-assist")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(render_local_identity_card(view, theme, cx))
        .child(
            crate::theme::ui_surface::panel_card(theme)
                .child(render_focus_connect_section(view, theme, cx))
                .child(div().h(px(1.0)).bg(theme.border))
                .child(render_local_device_card(view, theme, cx)),
        )
        .into_any_element()
}

/// 初始化快速连接页的目标票据与验证码输入框及其剪贴板口令自动拆填/回车提交订阅。
pub(super) fn init_assist_inputs(
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) -> (Entity<InputState>, Entity<InputState>, Vec<Subscription>) {
    let target_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("输入自定义 ID / 粘贴对端票据 / EndpointId / 分享口令")
    });
    let credential_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("验证码 / 无人值守密码")
            .masked(true)
    });
    let target_sub = cx.subscribe_in(
        &target_input,
        window,
        |view, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change if view.ui_prefs.clipboard_assist_auto_detect => {
                let raw = input.read(cx).value().to_string();
                let (parsed_target, parsed_pin) = parse_assist_share_input(&raw);
                if let Some(pin) = parsed_pin
                    && parsed_target != raw.trim()
                {
                    view.assist_target_input.update(cx, |state, cx| {
                        state.set_value(parsed_target, window, cx);
                    });
                    view.assist_credential_input.update(cx, |state, cx| {
                        state.set_value(pin, window, cx);
                    });
                    view.assist_error = None;
                    view.show_notice(NoticeKind::Info, "已自动识别分享口令中的票据与验证码", cx);
                }
            }
            InputEvent::PressEnter { .. }
                if view.active_modal.is_none() && !crate::is_ime_composing(input, window, cx) =>
            {
                submit_assist_connection(view, window, cx)
            }
            _ => {}
        },
    );
    let cred_sub = cx.subscribe_in(
        &credential_input,
        window,
        |view, input, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && view.active_modal.is_none()
                && !crate::is_ime_composing(input, window, cx)
            {
                submit_assist_connection(view, window, cx);
            }
        },
    );
    (target_input, credential_input, vec![target_sub, cred_sub])
}

/// 本机自定义 ID 权威值：已登录且完成过同步时以服务端为准（服务端为 null 即已被
/// 强制转移走/未设置，显示未设置，绝不回退本地旧偏好）；未登录/未同步才回退本地偏好。
pub(crate) fn effective_local_custom_alias(view: &MainConsoleView) -> String {
    let account = &view.account_snapshot;
    if account.signed_in && account.last_synced_at.is_some() {
        return account
            .local_custom_alias
            .clone()
            .filter(|alias| !alias.trim().is_empty())
            .unwrap_or_default();
    }
    view.ui_prefs.custom_alias.clone()
}

/// 主页本机身份卡片：左右分栏，左列本机 ID / 本机密码上下排列、下方自建服务器，
/// 右列账号、连通提示与被控蓝卡，中间竖分隔线；两个「更改」按钮同列上下对齐。
/// 右列连通提示与被控蓝卡各预留固定高度槽位，出现/消失时卡片高度不跳动。
fn render_local_identity_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let local_alias = effective_local_custom_alias(view);
    let display = if local_alias.trim().is_empty() {
        "未设置".to_owned()
    } else {
        local_alias
    };
    let password_state = if view.unattended_password_configured {
        "已设置"
    } else {
        "未设置"
    };
    let controlled_count = count_unique_controller_devices(&view.incoming_controllers);
    // 两个「更改」按钮上下对齐：值列固定宽，按钮同列起始。
    let value_col_w = px(120.0);
    let label = |text: &'static str| {
        div()
            .text_size(theme.text_sm)
            .text_color(theme.muted)
            .child(text)
    };
    crate::theme::ui_surface::panel_card(theme)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_stretch()
                .gap(px(24.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(320.0))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(label("本机 ID"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(12.0))
                                        .child(
                                            div()
                                                .w(value_col_w)
                                                .flex_shrink_0()
                                                .truncate()
                                                .text_size(px(20.0))
                                                .line_height(gpui_kit::relative(1.2))
                                                .font_weight(FontWeight::BOLD)
                                                .font_family(ThemeTokens::mono_font_family())
                                                .text_color(theme.foreground)
                                                .child(display),
                                        )
                                        .child(
                                            Button::new("home-change-custom-alias")
                                                .small()
                                                .label("更改")
                                                .on_click(cx.listener(|view, _, window, cx| {
                                                    view.open_change_custom_alias_modal(window, cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(label("本机密码"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(12.0))
                                        .child(
                                            div()
                                                .w(value_col_w)
                                                .flex_shrink_0()
                                                .text_size(px(15.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(password_state),
                                        )
                                        .child(
                                            Button::new("home-change-unattended-password")
                                                .small()
                                                .label("更改")
                                                .on_click(cx.listener(|view, _, window, cx| {
                                                    view.open_change_unattended_password_modal(
                                                        window, cx,
                                                    );
                                                })),
                                        ),
                                ),
                        )
                        .child(render_server_relay_section(view, theme, cx)),
                )
                .child(div().w(px(1.0)).flex_shrink_0().bg(theme.border))
                .child(
                    div()
                        .w(px(360.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .justify_between()
                        .gap(px(14.0))
                        .child(render_account_panel(view, theme, cx))
                        // 连通提示预留两行固定高度：无提示时留空占位，出现时不撑高卡片。
                        .child(div().h(px(36.0)).flex_shrink_0().min_w_0().when_some(
                            view.server_probe_note.clone(),
                            |slot, (ok, text)| {
                                slot.child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .line_height(gpui_kit::relative(1.5))
                                        .text_color(if ok {
                                            theme.success_text
                                        } else {
                                            theme.danger
                                        })
                                        .child(text),
                                )
                            },
                        ))
                        // 被控蓝卡预留固定高度：未被控时留空占位，被控时填入不撑高卡片。
                        .child(div().h(px(66.0)).flex_shrink_0().when(
                            controlled_count > 0,
                            |slot| {
                                slot.child(render_controlled_message_card(
                                    controlled_count,
                                    theme,
                                    cx,
                                ))
                            },
                        )),
                ),
        )
        .into_any_element()
}

/// 右侧主区域本机 ID 卡片空白处的蓝色「本机被控中」提示（原左上侧栏卡片移此）：
/// 点击跳转「本机被控中」详情，保留原详情入口功能。
fn render_controlled_message_card(
    count: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("home-controlled-card")
        .flex_shrink_0()
        .w_full()
        .h_full()
        .px(px(14.0))
        .py(px(12.0))
        .rounded(theme.radius_panel)
        .bg(theme.accent)
        .text_color(theme.primary_foreground)
        .cursor_pointer()
        .hover(move |s| s.opacity(0.92))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .on_click(cx.listener(|view, _, _, cx| {
            view.open_being_controlled_view(cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(Icon::new(IconName::Shield).size(px(14.0)))
                        .child("本机被控中"),
                )
                .child(Icon::new(IconName::Maximize2).size(px(13.0))),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.primary_foreground.opacity(0.9))
                .child(format!("当前有 {count} 台设备正在控制此电脑")),
        )
        .into_any_element()
}

/// 手动把输入框里的自定义 ID 解析后保存到「其他设备」（不发起连接）。
fn save_alias_device_manually(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if view.save_alias_device_busy {
        return;
    }
    let raw_target = view.assist_target_input.read(cx).value().to_string();
    let (parsed_target, _) = parse_assist_share_input(&raw_target);
    if !is_custom_alias_like(&parsed_target) {
        view.assist_error = Some("请输入自定义 ID 后再保存到其他设备".to_owned());
        cx.notify();
        return;
    }
    let alias = parsed_target;
    let bridge = std::sync::Arc::clone(&view.bridge);
    view.save_alias_device_busy = true;
    view.assist_error = None;
    cx.notify();
    cx.spawn(async move |this, cx| {
        // 解析（网络）与保存（SQLite）都走桥接的同步等待接口，必须整段在后台执行器跑；
        // 回到 GPUI 主线程再同步调用会被主线程 I/O 安全拦截。
        let result = cx
            .background_executor()
            .spawn(async move {
                let resolved = bridge.resolve_custom_id(&alias)?;
                // 本账号已有该设备：不写入「其他设备」，回主线程提示已在本账号中。
                if bridge
                    .account_snapshot()
                    .synced_endpoint_ids
                    .iter()
                    .any(|ep| ep == &resolved.endpoint_id)
                {
                    return Ok::<_, String>((false, resolved.alias));
                }
                bridge.save_custom_alias_device(&resolved)?;
                Ok::<_, String>((true, resolved.alias))
            })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.save_alias_device_busy = false;
            match result {
                Ok((true, saved_alias)) => {
                    view.refresh_snapshots(cx);
                    view.show_notice(
                        NoticeKind::Success,
                        format!("已保存「{}」到其他设备", saved_alias),
                        cx,
                    );
                }
                Ok((false, saved_alias)) => {
                    view.refresh_snapshots(cx);
                    view.show_notice(
                        NoticeKind::Info,
                        format!("「{}」已在本账号中，无需保存到其他设备", saved_alias),
                        cx,
                    );
                }
                Err(err) => {
                    view.assist_error = Some(format!("保存到其他设备失败：{err}"));
                }
            }
            cx.notify();
        });
    })
    .detach();
}

/// 统一执行远控连接提交：先尝试智能解析分享口令自动拆填目标与 PIN，再经桥接发起真实 P2P 会话。
pub(crate) fn submit_assist_connection(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let raw_target = view.assist_target_input.read(cx).value().to_string();
    let (parsed_target, parsed_pin) = parse_assist_share_input(&raw_target);
    if parsed_target.is_empty() {
        view.assist_error =
            Some("请输入自定义 ID、EndpointId、nnd1:... 协助票据或完整分享口令".to_owned());
        cx.notify();
        return;
    }

    if parsed_target != raw_target.trim() {
        let clean = parsed_target.clone();
        view.assist_target_input.update(cx, |state, cx| {
            state.set_value(clean, window, cx);
        });
    }

    let raw_cred = view.assist_credential_input.read(cx).value().to_string();
    let credential = if !raw_cred.trim().is_empty() {
        Some(raw_cred.trim().to_owned())
    } else if let Some(pin) = parsed_pin {
        let fill = pin.clone();
        view.assist_credential_input.update(cx, |state, cx| {
            state.set_value(fill, window, cx);
        });
        Some(pin)
    } else {
        None
    };

    submit_connection_target(view, parsed_target, credential, cx);
}

/// 快捷方式 `--connect <目标>` 入口：切到快速连接页并复用同一连接逻辑
/// （自定义 ID 先经服务端解析，EndpointId/票据直接连接；无凭证时同账号信任或由对端校验）。
pub(crate) fn connect_to_shortcut_target(
    view: &mut MainConsoleView,
    target: &str,
    cx: &mut Context<MainConsoleView>,
) {
    let (parsed_target, parsed_pin) = parse_assist_share_input(target);
    if parsed_target.is_empty() {
        return;
    }
    view.select_nav(crate::console::ConsoleNav::QuickAssist, cx);
    submit_connection_target(view, parsed_target, parsed_pin, cx);
}

/// 连接核心：自定义 ID 先经自建服务器解析（带访问密钥、无需登录），成功后保存到「其他设备」并连接；
/// EndpointId/票据直接经桥接发起会话。快速连接提交与桌面快捷方式共用。
fn submit_connection_target(
    view: &mut MainConsoleView,
    parsed_target: String,
    credential: Option<String>,
    cx: &mut Context<MainConsoleView>,
) {
    if is_custom_alias_like(&parsed_target) {
        let alias = parsed_target.clone();
        let bridge = std::sync::Arc::clone(&view.bridge);
        let profile = view.settings_draft.default_profile.clone();
        view.assist_error = None;
        view.show_notice(
            NoticeKind::Info,
            format!("正在解析自定义 ID「{alias}」…"),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let alias_for_resolve = alias.clone();
            let bridge_for_resolve = std::sync::Arc::clone(&bridge);
            let resolved = cx
                .background_executor()
                .spawn(async move { bridge_for_resolve.resolve_custom_id(&alias_for_resolve) })
                .await;
            let _ = this.update(cx, |view, cx| match resolved {
                Ok(resolved) => {
                    let req = SessionLaunchRequest {
                        device_id: None,
                        target_input: resolved.endpoint_id.clone(),
                        credential,
                        access_mode: AccessMode::FullControl,
                        profile,
                        preferred_display_id: None,
                    };
                    match view.bridge.open_session(req) {
                        Ok(()) => {
                            // 本账号已有该设备：不自动保存到「其他设备」，分组保持「我的设备」。
                            let resolved_name = resolved.name.clone();
                            let in_account = view
                                .account_snapshot
                                .synced_endpoint_ids
                                .iter()
                                .any(|ep| ep == &resolved.endpoint_id);
                            if !in_account {
                                // 自动保存走 SQLite 同步等待接口，必须投递后台执行器，
                                // 在 GPUI 主线程同步调用会被主线程 I/O 安全拦截。
                                let bridge_for_save = std::sync::Arc::clone(&view.bridge);
                                cx.spawn(async move |this, cx| {
                                    let result = cx
                                        .background_executor()
                                        .spawn(async move {
                                            bridge_for_save.save_custom_alias_device(&resolved)
                                        })
                                        .await;
                                    let _ = this.update(cx, |view, cx| match result {
                                        Ok(()) => view.refresh_snapshots(cx),
                                        Err(err) => view.show_notice(
                                            NoticeKind::Error,
                                            format!("保存到其他设备失败：{err}"),
                                            cx,
                                        ),
                                    });
                                })
                                .detach();
                            }
                            view.record_recent_assist_target(&alias);
                            view.assist_error = None;
                            view.show_notice(
                                NoticeKind::Success,
                                format!("正在连接 {}（{}）…", resolved_name, alias),
                                cx,
                            );
                        }
                        Err(err) => {
                            view.assist_error = Some(err);
                            cx.notify();
                        }
                    }
                }
                Err(err) => {
                    view.assist_error = Some(
                        if alias.len() == 6 && alias.chars().all(|ch| ch.is_ascii_digit()) {
                            format!("{err}；若这是验证码，请同时输入对端票据/自定义 ID")
                        } else {
                            err
                        },
                    );
                    cx.notify();
                }
            });
        })
        .detach();
        return;
    }

    let req = SessionLaunchRequest {
        device_id: None,
        target_input: parsed_target.clone(),
        credential,
        access_mode: AccessMode::FullControl,
        profile: view.settings_draft.default_profile.clone(),
        preferred_display_id: None,
    };
    match view.bridge.open_session(req) {
        Ok(()) => {
            view.record_recent_assist_target(&parsed_target);
            view.assist_error = None;
            view.show_notice(NoticeKind::Success, "正在建立 P2P 加密连接…", cx);
        }
        Err(err) => {
            view.assist_error = Some(err);
            cx.notify();
        }
    }
}

/// 渲染下卡上半「连接远程设备」区：自适应组合输入框 + 主按钮 + 最近连接快捷胶囊。
fn render_focus_connect_section(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.assist_error.clone();
    let recent_targets = view.recent_assist_targets.clone();

    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child("连接远程设备"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.0))
                        .child(Input::new(&view.assist_target_input)),
                )
                .child(
                    div()
                        .w(px(140.0))
                        .flex_shrink_0()
                        .child(Input::new(&view.assist_credential_input)),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new("assist-save-alias-device")
                            .disabled(view.save_alias_device_busy)
                            .label(if view.save_alias_device_busy {
                                "保存中…"
                            } else {
                                "保存到其他设备"
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                save_alias_device_manually(view, cx);
                            })),
                    ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new("assist-connect-submit")
                            .primary()
                            .label("发起连接")
                            .on_click(cx.listener(|view, _, window, cx| {
                                submit_assist_connection(view, window, cx);
                            })),
                    ),
                ),
        )
        // 最近连接固定预留位置：无记录时也占同样高度，出现时不撑动下方布局。
        .child(render_recent_chips_bar(view, recent_targets, theme, cx))
        .when_some(error_text, |card, err| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .into_any_element()
}

/// 最近连接条目解析与设备簿关联结果（支持 `nnd1:` 分享票据与裸 `EndpointId`）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentTargetResolved {
    pub matched_device_id: Option<DeviceId>,
    pub display_name: Option<String>,
    pub chip_label: String,
}

/// 解析最近连接记录中的 `nnd1:` 票据（提取 `endpoint_id` 与对端真实 `device_name`）并与本地设备簿匹配。
pub fn resolve_recent_target_info(target: &str, devices: &[Device]) -> RecentTargetResolved {
    let trimmed = target.trim();
    if is_custom_alias_like(trimmed) {
        let matched = devices.iter().find(|dev| {
            dev.custom_alias
                .as_deref()
                .is_some_and(|alias| alias.eq_ignore_ascii_case(trimmed))
        });
        let display_name = matched.map(|dev| dev.name.clone());
        let chip_label = match &display_name {
            Some(name) => format!("{name} · {trimmed}"),
            None => trimmed.to_owned(),
        };
        return RecentTargetResolved {
            matched_device_id: matched.map(|dev| dev.id),
            display_name,
            chip_label,
        };
    }
    let (parsed_ep, ticket_name) = if trimmed.starts_with("nnd1:") {
        match nndesk_application::ShareTicket::decode(trimmed) {
            Ok(ticket) => (Some(ticket.address.endpoint_id), ticket.device_name),
            Err(_) => (None, None),
        }
    } else {
        (EndpointIdentity::parse(trimmed).ok(), None)
    };

    let matched = devices.iter().find(|dev| {
        if let Some(ep) = &parsed_ep {
            &dev.endpoint_id == ep
        } else {
            dev.endpoint_id.as_str().eq_ignore_ascii_case(trimmed)
        }
    });

    let clean_ticket_name = ticket_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !nndesk_application::is_placeholder_device_name(n))
        .map(str::to_owned);
    let display_name = matched
        .map(|d| d.name.clone())
        .filter(|n| !nndesk_application::is_placeholder_device_name(n))
        .or(clean_ticket_name);

    let short_code = parsed_ep
        .as_ref()
        .map(EndpointIdentity::short_label)
        .unwrap_or_else(|| compact_ticket(trimmed));
    let chip_label = match &display_name {
        Some(name) => format!("{name} · {short_code}"),
        None => short_code,
    };

    RecentTargetResolved {
        matched_device_id: matched.map(|d| d.id),
        display_name,
        chip_label,
    }
}

/// 渲染输入栏下方的紧凑「最近连接」胶囊行，支持点击回填、单条移除与一键清空。
/// 固定高度预留（表头 20 + 间距 6 + 胶囊行 26）：无记录时留空占位，
/// 胶囊单行不折行溢出隐藏，记录出现/消失都不改变卡片高度。
fn render_recent_chips_bar(
    view: &MainConsoleView,
    recent_targets: Vec<String>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let has_recent = !recent_targets.is_empty();
    let mut tags_row = div()
        .h(px(26.0))
        .flex()
        .flex_nowrap()
        .overflow_hidden()
        .items_center()
        .gap(px(6.0));
    for target in recent_targets {
        let info = resolve_recent_target_info(&target, &view.devices);
        let chip_label = info.chip_label;
        let target_fill = target.clone();
        let target_remove = target.clone();
        let fill_id = SharedString::from(format!("assist-recent-fill-{target}"));
        let rm_id = SharedString::from(format!("assist-recent-rm-{target}"));

        tags_row = tags_row.child(
            div()
                .h(px(26.0))
                .pl(px(8.0))
                .pr(px(4.0))
                .rounded_full()
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface_subtle)
                .flex()
                .items_center()
                .gap(px(2.0))
                .text_size(px(11.5))
                .text_color(theme.muted)
                .child(
                    div()
                        .id(fill_id)
                        .h_full()
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .font_family(ThemeTokens::mono_font_family())
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            let val = target_fill.clone();
                            view.assist_target_input.update(cx, |state, cx| {
                                state.set_value(val, window, cx);
                            });
                            view.assist_error = None;
                            cx.notify();
                        }))
                        .child(chip_label),
                )
                .child(
                    div()
                        .id(rm_id)
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded_full()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.subtle)
                        .hover(move |style| style.bg(theme.selected).text_color(theme.foreground))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            view.recent_assist_targets
                                .retain(|item| item != &target_remove);
                            view.persist_recent_assist_targets();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::X).size(px(11.5))),
                ),
        );
    }

    div()
        .h(px(52.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("最近连接"),
                )
                .when(has_recent, |header| {
                    header.child(
                        Button::new("assist-clear-recent")
                            .ghost()
                            .xsmall()
                            .label("清空")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.recent_assist_targets.clear();
                                view.persist_recent_assist_targets();
                                cx.notify();
                            })),
                    )
                }),
        )
        .child(tags_row)
        .into_any_element()
}
