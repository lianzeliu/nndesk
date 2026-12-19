//! 主控制台 `228px` 极简左侧导航栏（Apple HIG 原生工作台美学，彻底零冗余）：
//! - 顶部条件挂载「本机被控中」状态提示卡（本机被远控且当前未停留在被控详情页时展示）；
//! - 顶层唯一功能导航：`快速连接`（自定义 ID/票据/口令连接与本机协助凭证）；
//! - 主体可滚动区：`我的设备`（本账号同步）与 `其他设备`（经自定义 ID 保存的非本账号设备）分组展示，
//!   不再设置冗余的「全部设备」中转页，亦不在底栏堆砌内部 P2P 节点状态噪音。
//!
//! 遵循 GPUI Kit 设计规范：导航选中态采用柔和背景填充 + 字重区分，不加单侧竖条。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, anchored,
    assets::IconName,
    component::{Icon, Sizable as _},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, Device, DeviceStatus, StreamProfile};

use crate::{
    console::{
        ConsoleNav, MainConsoleView, NoticeKind, controlled_view::count_unique_controller_devices,
        modals::ConsoleModal, quick_assist::effective_local_custom_alias,
    },
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::{os_badge, status_dot},
    },
};

/// 为指定设备创建桌面快捷方式：目标优先自定义 ID（alias），无 alias 用 EndpointId；
/// 创建涉及 COM 与磁盘 I/O，整段投递后台执行器，结果回主线程提示。
pub(crate) fn create_shortcut_for_device(
    view: &mut MainConsoleView,
    device: &Device,
    cx: &mut Context<MainConsoleView>,
) {
    let name = device.name.clone();
    let target = device
        .custom_alias
        .clone()
        .filter(|alias| !alias.trim().is_empty())
        .unwrap_or_else(|| device.endpoint_id.as_str().to_owned());
    let bridge = std::sync::Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { bridge.create_desktop_shortcut(&name, &target) })
            .await;
        let _ = this.update(cx, |view, cx| match result {
            Ok(path) => view.show_notice(
                NoticeKind::Success,
                format!("已创建桌面快捷方式：{path}"),
                cx,
            ),
            Err(err) => view.show_notice(
                NoticeKind::Error,
                format!("创建桌面快捷方式失败：{err}"),
                cx,
            ),
        });
    })
    .detach();
}

/// 左侧栏顶层主导航固定标签顺序（极简直达：仅保留「快速连接」，不含冗余列表、收藏与设置），
/// 供外置测试核验导航信息架构。
pub const SIDEBAR_PRIMARY_NAV_LABELS: [&str; 1] = ["本机信息-连接"];

/// 渲染 `228px` 极简左侧导航栏。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let devices_expanded = view.my_devices_expanded;
    let show_controlled_card =
        !view.incoming_controllers.is_empty() && view.active_nav != ConsoleNav::BeingControlled;
    let controlled_count = count_unique_controller_devices(&view.incoming_controllers);

    let local_endpoint = &view.node_status.endpoint_id;
    // 分组规则：「我的设备」只放本账号同步集里的设备；不在同步集的归「其他设备」。
    // 本账号设备即使曾用自定义 ID 连接被写入 custom_alias，也以账号同步为准留在「我的设备」，
    // 不重复出现在「其他设备」。登出后同步集清空，本地残留的已同步设备（含刚才连接本机的
    // 主控机）全部落到「其他设备」，不再挂在「我的设备」里。例外：刚登录尚未完成首轮同步时
    // 同步集为空，此时无 alias 设备暂留「我的设备」避免列表闪跳，同步完成后按同步集归位。
    let synced = &view.account_snapshot.synced_endpoint_ids;
    let awaiting_first_sync =
        view.account_snapshot.signed_in && view.account_snapshot.last_synced_at.is_none();
    let is_other = |device: &Device| {
        if synced.iter().any(|ep| ep == device.endpoint_id.as_str()) {
            return false;
        }
        device.custom_alias.is_some() || !awaiting_first_sync
    };
    let remote_devices: Vec<&Device> = view
        .devices
        .iter()
        .filter(|device| &device.endpoint_id != local_endpoint && !is_other(device))
        .collect();
    let other_devices: Vec<&Device> = view
        .devices
        .iter()
        .filter(|device| &device.endpoint_id != local_endpoint && is_other(device))
        .collect();
    let remote_online = remote_devices
        .iter()
        .filter(|device| device.status == DeviceStatus::Online)
        .count();

    // 快速连接按钮与本机设备行融为一体：同属一个灰色圆角容器，按钮行在上、
    // 本机行在下，不再白底分离。整块容器的选中底色、悬停回显、手型指针与点击
    // 导航统一由容器承担，两个子行只做纯视觉展示——任意区域（标题行、本机行、
    // 图标与留白）悬停都有底色变化、点击都进入「本机信息-连接」。
    // 注意：GPUI 的 hover/on_click 依赖带 id 的有状态元素跟踪鼠标状态，容器
    // 必须有 id，否则 hover 样式永不触发（此前容器无 id 且点击只绑在标题行，
    // 表现为整块无悬停回显、本机行点不动）。
    // 悬停底色：未选中用 hover 令牌（与设备行一致）；已选中在 selected 基础上
    // 再加深一档到 border_strong（浅/深色下都比 selected 更醒目），既保留选中
    // 语义又给出明确回显。
    let quick_assist_selected = view.active_nav == ConsoleNav::QuickAssist;
    let primary_nav = div()
        .id("sidebar-nav-quick-assist")
        .flex()
        .flex_col()
        .mb(px(16.0))
        .rounded(theme.radius_ctrl)
        .cursor_pointer()
        .when(quick_assist_selected, |item| item.bg(theme.selected))
        .hover(move |style| {
            style.bg(if quick_assist_selected {
                theme.border_strong
            } else {
                theme.hover
            })
        })
        .on_click(cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::QuickAssist, cx)))
        .child(primary_nav_item(
            IconName::Link2,
            "本机信息-连接",
            quick_assist_selected,
            theme,
        ))
        .child(render_local_id_name_line(view, theme));

    let device_count_label = if remote_devices.is_empty() {
        None
    } else {
        Some(SharedString::from(format!(
            "{remote_online}/{}",
            remote_devices.len()
        )))
    };

    let mut device_section = div().flex().flex_col().child(section_group_header(
        "sidebar-group-devices",
        "我的设备",
        device_count_label,
        devices_expanded,
        theme,
        cx.listener(|view, _, _, cx| {
            view.my_devices_expanded = !view.my_devices_expanded;
            cx.notify();
        }),
    ));

    if devices_expanded {
        if remote_devices.is_empty() {
            device_section = device_section.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .child("暂无已保存设备，可登录同步或使用快速连接"),
            );
        } else {
            for device in remote_devices {
                let selected = view.active_nav == ConsoleNav::Device(device.id);
                let active_sessions = view.bridge.active_session_count(&device.id);
                device_section = device_section.child(device_nav_item(
                    device,
                    selected,
                    active_sessions,
                    view.sidebar_context_device == Some(device.id),
                    theme,
                    cx,
                ));
            }
        }
    }

    // 「其他设备」分组：经自定义 ID 保存的非本账号设备，收藏/备注/重连与我的设备一致（详情页复用）。
    let other_expanded = view.other_devices_expanded;
    let other_online = other_devices
        .iter()
        .filter(|device| device.status == DeviceStatus::Online)
        .count();
    let mut other_section = div()
        .flex()
        .flex_col()
        .mt(px(14.0))
        .child(section_group_header(
            "sidebar-group-other-devices",
            "其他设备",
            if other_devices.is_empty() {
                None
            } else {
                Some(SharedString::from(format!(
                    "{other_online}/{}",
                    other_devices.len()
                )))
            },
            other_expanded,
            theme,
            cx.listener(|view, _, _, cx| {
                view.other_devices_expanded = !view.other_devices_expanded;
                cx.notify();
            }),
        ));
    if other_expanded {
        if other_devices.is_empty() {
            other_section = other_section.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .child("暂无其他设备，用自定义 ID 连接或点「保存到其他设备」后显示"),
            );
        } else {
            for device in other_devices {
                let selected = view.active_nav == ConsoleNav::Device(device.id);
                let active_sessions = view.bridge.active_session_count(&device.id);
                other_section = other_section.child(device_nav_item(
                    device,
                    selected,
                    active_sessions,
                    view.sidebar_context_device == Some(device.id),
                    theme,
                    cx,
                ));
            }
        }
    }

    div()
        .id("console-sidebar")
        .w(theme.metrics.sidebar_width)
        .h_full()
        .flex_shrink_0()
        .bg(theme.sidebar)
        .border_r_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .child(
            div()
                .id("console-sidebar-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(10.0))
                .py(px(12.0))
                .when(show_controlled_card, |scroll| {
                    scroll.child(render_controlled_message_card(controlled_count, theme, cx))
                })
                .child(primary_nav)
                .child(device_section)
                .child(other_section),
        )
        .into_any_element()
}

/// 左侧栏「快速连接」标题正下方（同一区块）：本机 ID 与电脑名称，与快速连接按钮合为一体，
/// 完全按侧栏设备行样式——在线绿点 + OS 图标（Windows 四宫格）+ 两行文字
/// （第一行 ID、第二行电脑名称小字灰色）。本机程序运行即在线，恒绿点。
/// ID 与本机身份卡同源（`effective_local_custom_alias`，改 ID 后随快照刷新立即更新，
/// 未设置显示「未设置」）；电脑名称取设置中的本机设备名称，空则回退「本机设备」。
/// 只在此处展示一处，快速连接卡片内不再重复。本行是纯视觉子行（无 id、无点击
/// 处理），悬停回显与点击导航由外层整块容器统一承担，点本行任意位置同样进入
/// 「本机信息-连接」。
fn render_local_id_name_line(view: &MainConsoleView, theme: ThemeTokens) -> AnyElement {
    let local_alias = effective_local_custom_alias(view);
    let id_display = if local_alias.trim().is_empty() {
        "未设置".to_owned()
    } else {
        local_alias
    };
    let device_name = if view.settings_draft.device_name.trim().is_empty() {
        "本机设备".to_owned()
    } else {
        view.settings_draft.device_name.trim().to_owned()
    };
    div()
        .h(px(46.0))
        .px(px(10.0))
        .flex()
        .items_center()
        .gap(px(9.0))
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
        .child(status_dot(theme, true))
        .child(os_badge(theme, current_local_os(), true))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().truncate().child(id_display))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.subtle)
                        .truncate()
                        .child(device_name),
                ),
        )
        .into_any_element()
}

/// 渲染侧栏最顶部的蓝色折叠提示卡片（本机被远控中且详情页已收起时展示，点击展开「本机被控中」主视图）。
fn render_controlled_message_card(
    count: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("sidebar-controlled-card")
        .mb(px(12.0))
        .px(px(12.0))
        .py(px(10.0))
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
                .truncate()
                .child(format!("当前有 {count} 台设备正在控制此电脑")),
        )
        .into_any_element()
}

/// 渲染侧栏可折叠分组标题行（`我的设备` + 在线计数 + 展开箭头）。
fn section_group_header(
    id: &'static str,
    title: &'static str,
    count_label: Option<SharedString>,
    expanded: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(10.0))
        .pt(px(2.0))
        .pb(px(6.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.subtle)
        .hover(move |style| style.text_color(theme.muted))
        .on_click(on_click)
        .child(title)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .when_some(count_label, |right, text| {
                    right.child(
                        div()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .text_color(theme.subtle)
                            .child(text),
                    )
                })
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.0)),
                ),
        )
        .into_any_element()
}

/// 渲染单台设备侧栏导航项：在线/离线点、原创几何 OS 图标、标题与活跃连接数小角标；
/// 有自定义 ID 的机器（我的设备/其他设备一致）主标题显示 ID、电脑名/备注名作副标题小字，
/// 没设 ID 的显示电脑名。右键展开上下文菜单（重命名 / 创建桌面快捷方式 / 删除设备），菜单锚定在该行下方；
/// 删除复用详情页二次确认弹层与既有删除逻辑（我的设备删服务端、其他设备删本地），远控中禁用防误删。
fn device_nav_item(
    device: &Device,
    selected: bool,
    active_sessions: usize,
    context_open: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let online = device.status == DeviceStatus::Online;
    let alias = device
        .custom_alias
        .as_deref()
        .map(str::trim)
        .filter(|alias| !alias.is_empty());
    let label = SharedString::from(alias.unwrap_or(device.name.as_str()).to_owned());
    // 副标题仅在主标题为 ID 且电脑名非空、与 ID 不同时展示，避免重复占行高。
    let subtitle = alias
        .filter(|alias| !device.name.trim().is_empty() && device.name.trim() != *alias)
        .map(|_| SharedString::from(device.name.clone()));
    let stable_id = SharedString::from(format!("sidebar-device-{}", device.id));
    let menu_device = device.clone();
    let rename_name = device.name.clone();
    let delete_name = device.name.clone();
    let delete_disabled = active_sessions > 0;

    div()
        .id(stable_id)
        .relative()
        // 带副标题时加高一行小字，避免主副标题挤压截断。
        .h(if subtitle.is_some() {
            px(46.0)
        } else {
            theme.metrics.nav_item_height
        })
        .mb(px(2.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .gap(px(9.0))
        .cursor_pointer()
        .text_size(theme.text_sm)
        .text_color(if online {
            theme.foreground
        } else {
            theme.subtle
        })
        .when(selected, |item| {
            item.bg(theme.selected).font_weight(FontWeight::SEMIBOLD)
        })
        .when(!selected, |item| {
            item.hover(move |style| style.bg(theme.hover))
        })
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |view, _, _, cx| {
                view.sidebar_context_device = Some(device_id);
                cx.notify();
            }),
        )
        .on_click(
            cx.listener(move |view, event: &gpui_kit::ClickEvent, window, cx| {
                view.sidebar_context_device = None;
                view.select_nav(ConsoleNav::Device(device_id), cx);
                // 双击直接连接（复用详情页「连接桌面」路径，alias 设备在桥接内先解析）；
                // 单击仅选中打开详情，右键菜单不受影响。launch 内有防重入冷却。
                if event.click_count() >= 2 {
                    view.launch_device_session(
                        device_id,
                        AccessMode::FullControl,
                        StreamProfile::default(),
                        None,
                        window,
                        cx,
                    );
                }
            }),
        )
        .when(context_open, |item| {
            item.child(
                div().absolute().top_full().left(px(10.0)).child(
                    deferred(
                        anchored()
                            .anchor(Anchor::TopLeft)
                            .snap_to_window_with_margin(px(8.0))
                            .child(
                                div()
                                    .id("sidebar-device-context-menu")
                                    .pt(px(4.0))
                                    .occlude()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                                    .child(
                                        popup_surface(theme, px(196.0))
                                            .child(
                                                menu_item_row(
                                                    "sidebar-dev-menu-rename",
                                                    theme,
                                                    IconName::Pencil,
                                                    "重命名",
                                                    None,
                                                    false,
                                                    false,
                                                )
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.sidebar_context_device = None;
                                                        // 复用详情页重命名弹层与保存路径：
                                                        // 预填当前显示名，空名拦截，保存后刷新列表。
                                                        view.open_rename_modal(
                                                            device_id,
                                                            &rename_name,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .child(
                                                menu_item_row(
                                                    "sidebar-dev-menu-shortcut",
                                                    theme,
                                                    IconName::Link2,
                                                    "创建桌面快捷方式",
                                                    None,
                                                    false,
                                                    false,
                                                )
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.sidebar_context_device = None;
                                                    create_shortcut_for_device(
                                                        view,
                                                        &menu_device,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(popup_divider(theme))
                                            .child(
                                                menu_item_row(
                                                    "sidebar-dev-menu-remove",
                                                    theme,
                                                    IconName::Trash,
                                                    if delete_disabled {
                                                        "删除设备（远控中）"
                                                    } else {
                                                        "删除设备"
                                                    },
                                                    None,
                                                    false,
                                                    !delete_disabled,
                                                )
                                                .when(delete_disabled, |row| row.opacity(0.45))
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.sidebar_context_device = None;
                                                        if delete_disabled {
                                                            view.show_notice(
                                                                NoticeKind::Info,
                                                                "该设备正在远控中，请先断开远控后再删除",
                                                                cx,
                                                            );
                                                        } else {
                                                            view.open_confirm_modal(
                                                                ConsoleModal::ConfirmDeleteDevice {
                                                                    device_id,
                                                                    device_name: delete_name
                                                                        .clone(),
                                                                },
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    },
                                                )),
                                            ),
                                    ),
                            ),
                    )
                    .with_priority(1),
                ),
            )
        })
        .child(status_dot(theme, online))
        .child(os_badge(theme, device.os, online))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().truncate().child(label))
                .when_some(subtitle, |col, subtitle| {
                    col.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.subtle)
                            .truncate()
                            .child(subtitle),
                    )
                }),
        )
        .when(active_sessions > 0, |item| {
            item.child(
                div()
                    .min_w(px(18.0))
                    .h(px(18.0))
                    .px(px(5.0))
                    .flex_shrink_0()
                    .rounded(px(5.0))
                    .bg(theme.accent_soft)
                    .text_color(theme.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(active_sessions.to_string()),
            )
        })
        .into_any_element()
}

/// 渲染顶层扁平主导航项（`快速连接`）的标题行：纯视觉子行，不带 id、不绑
/// 点击、不设指针——圆角底色、悬停回显、手型指针与点击导航全由外层容器统一
/// 承担（与本机设备行融为一整块可点区域），本行只保留选中字重/图标色。
/// 若在此再绑 on_click，点标题行会与容器点击冒泡叠加触发两次导航。
fn primary_nav_item(
    icon: IconName,
    title: &'static str,
    selected: bool,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .relative()
        .h(theme.metrics.nav_item_height)
        .px(px(10.0))
        .flex()
        .items_center()
        .gap(px(9.0))
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
        .when(selected, |item| item.font_weight(FontWeight::SEMIBOLD))
        .child(Icon::new(icon).small().text_color(if selected {
            theme.accent
        } else {
            theme.muted
        }))
        .child(div().flex_1().min_w_0().truncate().child(title))
        .into_any_element()
}
