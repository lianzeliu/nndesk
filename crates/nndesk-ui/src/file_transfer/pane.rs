//! 双栏文件浏览器单侧窗格头部、导航工具栏、路径快捷跳转下拉与行内新建文件夹条。
//!
//! 文件表格表头与可滚动行列表拆分至 `pane_table.rs`，保持单文件篇幅克制高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, anchored,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        tooltip::Tooltip,
    },
    deferred, div,
    prelude::*,
    px,
};

use crate::{
    bridge::RemoteFsEntry,
    file_transfer::{
        FileTransferView,
        pane_table::{icon_for_fs_entry, render_file_rows, render_table_header},
        state::{
            FilePaneSide, FilePaneState, display_path_label, is_restricted_service_root_listing,
        },
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
    },
};

/// 渲染单侧（本机或远端）完整文件浏览器窗格。
pub fn render_file_pane(
    view: &FileTransferView,
    side: FilePaneSide,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let (pane, other_pane, roots, quick_jump_open) = match side {
        FilePaneSide::Local => (
            &view.local_pane,
            &view.remote_pane,
            &view.local_roots,
            view.local_quick_jump_open,
        ),
        FilePaneSide::Remote => (
            &view.remote_pane,
            &view.local_pane,
            &view.remote_roots,
            view.remote_quick_jump_open,
        ),
    };
    let can_send = pane.can_send_to(other_pane);
    let prefix = side.id_prefix();

    div()
        .id(SharedString::from(format!("ft-pane-{prefix}")))
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(theme.background)
        .when(side == FilePaneSide::Local, |el| {
            el.border_r_1().border_color(theme.border)
        })
        .child(render_pane_header(view, side, can_send, theme, cx))
        .child(render_pane_toolbar(
            view,
            side,
            pane,
            roots,
            quick_jump_open,
            theme,
            cx,
        ))
        .when(is_restricted_service_root_listing(side, pane), |col| {
            col.child(render_remote_service_scope_hint(theme))
        })
        .when(pane.creating_folder, |col| {
            col.child(render_new_folder_bar(view, side, theme, cx))
        })
        .child(render_table_header(side, pane, theme, cx))
        .child(render_file_rows(side, pane, theme, cx))
        .into_any_element()
}

/// 渲染窗格顶部标题行：左栏为「本机 + 主机名 + 右侧 `发送 →`」，右栏为「左侧 `← 发送` + 远端徽标 + 设备名」。
fn render_pane_header(
    view: &FileTransferView,
    side: FilePaneSide,
    can_send: bool,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let local_identity = || {
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface_subtle)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .flex_shrink_0()
                    .child("本机"),
            )
            .child(
                div()
                    .text_size(theme.text_sm)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .truncate()
                    .child(view.local_hostname.clone()),
            )
    };

    let remote_identity = || {
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.success_pill_border)
                    .bg(theme.success_pill_bg)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.primary_foreground)
                    .flex_shrink_0()
                    .child("远端"),
            )
            .child(
                div()
                    .text_size(theme.text_sm)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .truncate()
                    .child(view.device_name.clone()),
            )
    };

    let row = div()
        .h(px(44.0))
        .flex_shrink_0()
        .px(px(12.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0));

    match side {
        FilePaneSide::Local => row
            .child(local_identity())
            .child(
                Button::new("ft-send-local-to-remote")
                    .primary()
                    .small()
                    .disabled(!can_send)
                    .label("发送 →")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.send_selected_from(FilePaneSide::Local, cx);
                    })),
            )
            .into_any_element(),
        FilePaneSide::Remote => row
            .child(
                Button::new("ft-send-remote-to-local")
                    .primary()
                    .small()
                    .disabled(!can_send)
                    .label("← 发送")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.send_selected_from(FilePaneSide::Remote, cx);
                    })),
            )
            .child(remote_identity())
            .into_any_element(),
    }
}

/// 渲染窗格导航工具栏：`←` 后退、`↑` 上级、`↻` 刷新、`📁+` 新建文件夹与可编辑路径栏/快捷跳转下拉。
fn render_pane_toolbar(
    view: &FileTransferView,
    side: FilePaneSide,
    pane: &FilePaneState,
    roots: &[RemoteFsEntry],
    quick_jump_open: bool,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();

    div()
        .h(px(38.0))
        .flex_shrink_0()
        .px(px(10.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-back")))
                .ghost()
                .xsmall()
                .disabled(!pane.can_go_back() || pane.loading)
                .icon(IconName::ArrowLeft)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.go_back(side, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-up")))
                .ghost()
                .xsmall()
                .disabled(!pane.can_go_up() || pane.loading)
                .icon(IconName::ArrowUp)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.go_up(side, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-refresh")))
                .ghost()
                .xsmall()
                .disabled(pane.loading)
                .icon(IconName::RefreshCw)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.refresh_pane(side, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-new-folder")))
                .ghost()
                .xsmall()
                .disabled(pane.is_at_root() || pane.loading)
                .icon(IconName::FolderPlus)
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.toggle_new_folder_bar(side, window, cx);
                })),
        )
        .child(render_path_bar(
            view,
            side,
            pane,
            roots,
            quick_jump_open,
            theme,
            cx,
        ))
        .into_any_element()
}

/// 渲染双态路径栏：默认左区点击进入编辑、右区 `ChevronDown` 打开快捷跳转；
/// 编辑态切换为高亮输入框与 `ArrowRight` 提交按钮，提交按钮在 `mouse_down` 阶段拦截冒泡以先于 `Blur` 完成导航。
fn render_path_bar(
    view: &FileTransferView,
    side: FilePaneSide,
    pane: &FilePaneState,
    roots: &[RemoteFsEntry],
    quick_jump_open: bool,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let path_icon = if pane.is_at_root() {
        IconName::Monitor
    } else {
        IconName::FolderOpen
    };

    let bar_border = if pane.editing_path {
        theme.accent
    } else {
        theme.border
    };
    let bar = div()
        .id(SharedString::from(format!("ft-{prefix}-path-bar")))
        .h(px(26.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(bar_border)
        .bg(theme.surface)
        .overflow_hidden()
        .flex()
        .items_center();

    let bar = if pane.editing_path {
        let path_input = match side {
            FilePaneSide::Local => &view.local_path_input,
            FilePaneSide::Remote => &view.remote_path_input,
        };
        bar.child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(8.0))
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    Icon::new(path_icon)
                        .size(px(13.0))
                        .text_color(theme.accent)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .child(Input::new(path_input).appearance(false).xsmall()),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!("ft-{prefix}-path-go")))
                .h_full()
                .w(px(26.0))
                .flex_shrink_0()
                .border_l_1()
                .border_color(theme.border)
                .hover(move |style| style.bg(theme.hover))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .tooltip(|window, cx| {
                    Tooltip::new("跳转到路径")
                        .build(window, cx)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |view, _, window, cx| {
                        cx.stop_propagation();
                        window.prevent_default();
                        view.submit_path_input(side, window, cx);
                    }),
                )
                .child(
                    Icon::new(IconName::ArrowRight)
                        .size(px(13.0))
                        .text_color(theme.accent),
                ),
        )
    } else {
        let path_label = display_path_label(&pane.current_path);
        bar.child(
            div()
                .id(SharedString::from(format!("ft-{prefix}-path-edit-trigger")))
                .flex_1()
                .min_w_0()
                .h_full()
                .px(px(8.0))
                .hover(move |style| style.bg(theme.hover))
                .cursor_text()
                .flex()
                .items_center()
                .gap(px(6.0))
                .tooltip(|window, cx| {
                    Tooltip::new("点击输入路径")
                        .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    cx.stop_propagation();
                    view.begin_path_edit(side, window, cx);
                }))
                .child(
                    Icon::new(path_icon)
                        .size(px(13.0))
                        .text_color(theme.accent)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.foreground)
                        .truncate()
                        .child(path_label),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "ft-{prefix}-quick-jump-trigger"
                )))
                .h_full()
                .w(px(24.0))
                .flex_shrink_0()
                .border_l_1()
                .border_color(theme.border)
                .hover(move |style| style.bg(theme.hover))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .tooltip(|window, cx| {
                    Tooltip::new("快捷目录")
                        .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    cx.stop_propagation();
                    view.toggle_quick_jump(side, window, cx);
                }))
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(12.0))
                        .text_color(theme.subtle),
                ),
        )
    };

    div()
        .relative()
        .flex_1()
        .min_w_0()
        .child(bar)
        .when(quick_jump_open, |host| {
            host.child(
                div().absolute().top_full().left_0().child(
                    deferred(
                        anchored()
                            .anchor(Anchor::TopLeft)
                            .snap_to_window_with_margin(px(8.0))
                            .child(render_quick_jump_menu(side, roots, theme, cx)),
                    )
                    .with_priority(1),
                ),
            )
        })
        .into_any_element()
}

/// 渲染远端系统服务隔离模式下的克制只读说明条，解释根视图仅列出用户/公共目录而非缺失磁盘。
fn render_remote_service_scope_hint(theme: ThemeTokens) -> AnyElement {
    div()
        .id("ft-remote-service-scope-hint")
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(5.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(6.0))
        .tooltip(|window, cx| {
            Tooltip::new("远端以系统服务模式运行，为保障权限隔离仅开放当前用户目录与公共目录")
            .build(window, cx)
        })
        .child(
            Icon::new(IconName::Info)
                .size(px(12.5))
                .text_color(theme.muted)
                .flex_shrink_0(),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.0))
                .text_color(theme.muted)
                .truncate()
                .child("远端以系统服务模式运行，为保障权限隔离仅开放当前用户目录与公共目录"),
        )
        .into_any_element()
}

/// 渲染路径栏下方的快捷跳转浮层菜单（「此电脑」+ 已缓存的盘符与常用目录）。
fn render_quick_jump_menu(
    side: FilePaneSide,
    roots: &[RemoteFsEntry],
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let mut surface = popup_surface(theme, px(248.0)).child(
        menu_item_row(
            SharedString::from(format!("ft-{prefix}-jump-root")),
            theme,
            IconName::Monitor,
            "此电脑",
            None,
            false,
            false,
        )
        .on_click(cx.listener(move |view, _, _, cx| {
            view.close_quick_jump(cx);
            view.navigate_to(side, String::new(), true, cx);
        })),
    );

    if !roots.is_empty() {
        surface = surface.child(popup_divider(theme));
        for (idx, root) in roots.iter().enumerate() {
            let target_path = root.path.clone();
            let icon = icon_for_fs_entry(root);
            surface = surface.child(
                menu_item_row(
                    SharedString::from(format!("ft-{prefix}-jump-{idx}")),
                    theme,
                    icon,
                    root.name.clone(),
                    None,
                    false,
                    false,
                )
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.close_quick_jump(cx);
                    view.navigate_to(side, target_path.clone(), true, cx);
                })),
            );
        }
    }

    div()
        .id(SharedString::from(format!(
            "ft-{prefix}-quick-jump-popover"
        )))
        .occlude()
        .pt(px(4.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            surface
                .id(SharedString::from(format!("ft-{prefix}-quick-jump-list")))
                .max_h(px(280.0))
                .overflow_y_scroll(),
        )
        .into_any_element()
}

/// 渲染行内紧凑新建文件夹输入条（名称输入框 + 确认/取消按钮，创建在途时自动禁用防重提交）。
fn render_new_folder_bar(
    view: &FileTransferView,
    side: FilePaneSide,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let (input_entity, busy) = match side {
        FilePaneSide::Local => (
            &view.local_new_folder_input,
            view.local_pane.creating_folder_busy,
        ),
        FilePaneSide::Remote => (
            &view.remote_new_folder_input,
            view.remote_pane.creating_folder_busy,
        ),
    };

    div()
        .id(SharedString::from(format!("ft-{prefix}-new-folder-bar")))
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(
            Icon::new(IconName::FolderPlus)
                .size(px(14.0))
                .text_color(theme.accent),
        )
        .child(div().flex_1().min_w_0().child(Input::new(input_entity)))
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-mkdir-confirm")))
                .primary()
                .xsmall()
                .disabled(busy)
                .label(if busy { "创建中…" } else { "创建" })
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.submit_new_folder(side, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-mkdir-cancel")))
                .ghost()
                .xsmall()
                .disabled(busy)
                .label("取消")
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.cancel_new_folder(side, window, cx);
                })),
        )
        .into_any_element()
}
