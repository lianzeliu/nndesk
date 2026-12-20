//! 主控制台轻量模态弹层：设备重命名、删除设备二次确认与重启/关机危险电源确认。
//!
//! 所有模态弹层严格遮挡底层点击（`.occlude()` + `stop_propagation`），点击遮罩背景不会关闭弹层，
//! 仅允许通过右上角 `X`、底部确认/取消按钮或 `Esc` 键关闭，彻底杜绝点击穿透到 Hero 卡片。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FocusHandle, Focusable as _, FontWeight, Hsla, KeyDownEvent, Pixels,
    SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::{AccessMode, DeviceId, StreamProfile};

use crate::bridge::SetCustomAliasError;

use crate::{
    console::{MainConsoleView, NoticeKind, port_forward_drawer},
    theme::{ThemeTokens, ui_popup::popup_surface},
};

/// 主控制台当前激活的轻量交互弹层类型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleModal {
    /// 设备重命名输入框（自动聚焦，回车保存、Esc 取消）。
    RenameDevice { device_id: DeviceId },
    /// 本机对外显示名称修改弹层（同步更新设置、被控编排器与云端注册）。
    RenameLocalDevice,
    /// 删除设备二次确认弹层。
    ConfirmDeleteDevice {
        device_id: DeviceId,
        device_name: String,
    },
    /// 重启/关机等危险电源指令二次确认弹层。
    ConfirmPowerAction {
        device_id: DeviceId,
        device_name: String,
        action: RemotePowerAction,
    },
    /// 居中端口映射管理弹层（支持自定义规则名称与内网跳板）。
    PortForward { device_id: Option<DeviceId> },
    /// 停用并卸载 Windows 后台系统服务二次确认弹层。
    ConfirmDisableHostService,
    /// 清除固定无人值守密码二次确认弹层（处于仅无人值守密码模式时提示将自动回退临时验证码）。
    ConfirmClearUnattendedPassword { fallback_to_pin_only: bool },
    /// 主页更改本机自定义 ID 输入弹层（复用设置页保存逻辑）。
    ChangeCustomAlias,
    /// 自定义 ID 被占用：输入服务器验证码后强制更改。
    ForceCustomAlias { alias: String },
    /// 主页更改本机密码（无人值守密码）输入弹层（复用设置页保存逻辑）。
    ChangeUnattendedPassword,
    /// 连接非本账号设备（其他设备）时输入对方无人值守密码。
    ConnectDevicePassword {
        device_id: DeviceId,
        device_name: String,
        access_mode: AccessMode,
        profile: StreamProfile,
        preferred_display_id: Option<u16>,
    },
}

/// 判断模态框是否为高危动作二次确认弹窗，复用统一对话框焦点围栏与 Escape 焦点归还路径。
pub(crate) fn is_confirm_modal(modal: &ConsoleModal) -> bool {
    matches!(
        modal,
        ConsoleModal::ConfirmDeleteDevice { .. }
            | ConsoleModal::ConfirmPowerAction { .. }
            | ConsoleModal::ConfirmDisableHostService
            | ConsoleModal::ConfirmClearUnattendedPassword { .. }
    )
}

/// 当前模态弹层可能需要 IME 组字守卫的文本输入集合归属。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModalInputScope {
    None,
    Rename,
    ConnectPassword,
    PortForward,
}

impl ModalInputScope {
    /// 返回作用域内输入框的稳定标识，供策略矩阵与集成测试核对 IME 守卫覆盖面。
    pub(crate) const fn ime_input_labels(self) -> &'static [&'static str] {
        match self {
            Self::None => &[],
            Self::Rename => &["rename_device_input"],
            Self::ConnectPassword => &["connect_password_input"],
            Self::PortForward => &[
                "pf_rule_name_input",
                "pf_local_port_input",
                "pf_remote_host_input",
                "pf_remote_port_input",
            ],
        }
    }
}

/// 按弹层类型确定需要检查 IME 组字状态的输入控件集合。
pub(crate) fn modal_input_scope(modal: &ConsoleModal) -> ModalInputScope {
    match modal {
        ConsoleModal::RenameDevice { .. } | ConsoleModal::RenameLocalDevice => {
            ModalInputScope::Rename
        }
        ConsoleModal::PortForward { .. } => ModalInputScope::PortForward,
        ConsoleModal::ConfirmDeleteDevice { .. }
        | ConsoleModal::ConfirmPowerAction { .. }
        | ConsoleModal::ConfirmDisableHostService
        | ConsoleModal::ConfirmClearUnattendedPassword { .. } => ModalInputScope::None,
        ConsoleModal::ChangeCustomAlias
        | ConsoleModal::ForceCustomAlias { .. }
        | ConsoleModal::ChangeUnattendedPassword => ModalInputScope::Rename,
        ConsoleModal::ConnectDevicePassword { .. } => ModalInputScope::ConnectPassword,
    }
}

/// 统一模态弹层焦点与按键生命周期策略；渲染封装、按键路由和集成测试共享同一真值源。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConsoleModalFocusPolicy {
    kind: &'static str,
    confirm: bool,
    dialog_focus_containment: bool,
    wrapper_mounts_end_sentinel: bool,
    unified_tab_containment: bool,
    unified_escape_close: bool,
    ime_guarded_escape: bool,
    ime_guard_inputs: &'static [&'static str],
}

impl ConsoleModalFocusPolicy {
    /// 返回弹层变体的稳定名称，便于集成测试逐一核对覆盖矩阵。
    pub fn kind(&self) -> &'static str {
        self.kind
    }

    /// 标识该弹层是否为高危动作二次确认弹窗。
    pub fn is_confirm(&self) -> bool {
        self.confirm
    }

    /// 指示渲染层是否为其包裹对话框焦点作用域与 `Role::Dialog`。
    pub fn wraps_dialog_focus(&self) -> bool {
        self.dialog_focus_containment
    }

    /// 指示渲染层是否在弹层卡片外层挂载统一的 `app_modal_end` 焦点尾哨兵。
    pub fn wrapper_mounts_end_sentinel(&self) -> bool {
        self.wrapper_mounts_end_sentinel
    }

    /// 指示该弹层是否挂载了唯一的焦点尾哨兵。
    pub fn mounts_end_sentinel(&self) -> bool {
        self.wrapper_mounts_end_sentinel
    }

    /// 指示 `app_keys` 是否统一对该弹层执行 Tab/Shift+Tab 焦点围栏。
    pub fn contains_tab_focus(&self) -> bool {
        self.unified_tab_containment
    }

    /// 指示 `app_keys` 是否统一接管该弹层的 Escape 关闭与焦点归还。
    pub fn closes_on_escape(&self) -> bool {
        self.unified_escape_close
    }

    /// 指示 Escape 路由是否受活动输入框 IME 组字状态保护。
    pub fn guards_escape_ime(&self) -> bool {
        self.ime_guarded_escape
    }

    /// 返回 IME 组字守卫需要检查的输入框标识集合。
    pub fn ime_guard_inputs(&self) -> &'static [&'static str] {
        self.ime_guard_inputs
    }
}

/// 返回弹层变体的稳定名称，作为策略矩阵与测试断言键。
fn modal_kind(modal: &ConsoleModal) -> &'static str {
    match modal {
        ConsoleModal::RenameDevice { .. } => "RenameDevice",
        ConsoleModal::RenameLocalDevice => "RenameLocalDevice",
        ConsoleModal::ConfirmDeleteDevice { .. } => "ConfirmDeleteDevice",
        ConsoleModal::ConfirmPowerAction { .. } => "ConfirmPowerAction",
        ConsoleModal::PortForward { .. } => "PortForward",
        ConsoleModal::ConfirmDisableHostService => "ConfirmDisableHostService",
        ConsoleModal::ConfirmClearUnattendedPassword { .. } => "ConfirmClearUnattendedPassword",
        ConsoleModal::ChangeCustomAlias => "ChangeCustomAlias",
        ConsoleModal::ForceCustomAlias { .. } => "ForceCustomAlias",
        ConsoleModal::ChangeUnattendedPassword => "ChangeUnattendedPassword",
        ConsoleModal::ConnectDevicePassword { .. } => "ConnectDevicePassword",
    }
}

/// 从弹层变体推导焦点与键盘策略：所有变体均纳入统一对话框围栏和 Escape 路由，
/// 外层统一挂载焦点尾哨兵。
pub(crate) fn modal_focus_policy(modal: &ConsoleModal) -> ConsoleModalFocusPolicy {
    ConsoleModalFocusPolicy {
        kind: modal_kind(modal),
        confirm: is_confirm_modal(modal),
        dialog_focus_containment: true,
        wrapper_mounts_end_sentinel: true,
        unified_tab_containment: true,
        unified_escape_close: true,
        ime_guarded_escape: true,
        ime_guard_inputs: modal_input_scope(modal).ime_input_labels(),
    }
}

impl MainConsoleView {
    /// 对所有模态弹层统一执行 Tab/Shift+Tab 焦点围栏、IME 组字守卫与 Esc 关闭并归还焦点。
    pub(super) fn app_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (scope, policy) = {
            let Some(modal) = self.active_modal.as_ref() else {
                return;
            };
            (modal_input_scope(modal), modal_focus_policy(modal))
        };
        let active_input = match scope {
            ModalInputScope::Rename => [&self.rename_device_input]
                .into_iter()
                .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::ConnectPassword => [&self.connect_password_input]
                .into_iter()
                .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::PortForward => [
                &self.pf_rule_name_input,
                &self.pf_local_port_input,
                &self.pf_remote_host_input,
                &self.pf_remote_port_input,
            ]
            .into_iter()
            .find(|input| input.read(cx).focus_handle(cx).is_focused(window)),
            ModalInputScope::None => None,
        };
        if policy.guards_escape_ime()
            && active_input.is_some_and(|input| crate::is_ime_composing(input, window, cx))
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key == "tab" && policy.contains_tab_focus() {
            let advance = if event.keystroke.modifiers.shift {
                Window::focus_prev
            } else {
                Window::focus_next
            };
            advance(window, cx);
            if !self.app_modal_focus.contains_focused(window, cx) {
                if event.keystroke.modifiers.shift {
                    window.focus(&self.app_modal_end, cx);
                    window.focus_prev(cx);
                } else {
                    window.focus(&self.app_modal_focus, cx);
                    window.focus_next(cx);
                }
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if matches!(key, "escape" | "esc") && policy.closes_on_escape() {
            self.close_modal(cx);
            window.prevent_default();
            cx.stop_propagation();
        }
    }

    /// 统一模态焦点入口：清除待归还根焦点标记，记录触发前真实焦点供关闭归还，并立即聚焦弹层起始目标。
    pub(crate) fn begin_modal_focus(
        &mut self,
        focus_target: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_root_focus = false;
        self.app_return_focus = window.focused(cx);
        window.focus(focus_target, cx);
    }

    /// 为暂时拿不到 `Window` 的端口映射入口登记延迟焦点迁入，下一次 `render` 将捕获触发前焦点并聚焦规则名输入框。
    pub(crate) fn defer_port_forward_modal_focus(&mut self) {
        self.pending_root_focus = true;
    }

    /// 返回全部 `ConsoleModal` 变体的焦点生命周期策略矩阵，供集成测试与渲染决策共享同一真值源。
    pub fn console_modal_focus_policies() -> Vec<ConsoleModalFocusPolicy> {
        let device_id = DeviceId::new();
        [
            ConsoleModal::RenameDevice { device_id },
            ConsoleModal::RenameLocalDevice,
            ConsoleModal::ConfirmDeleteDevice {
                device_id,
                device_name: "测试设备".to_owned(),
            },
            ConsoleModal::ConfirmPowerAction {
                device_id,
                device_name: "测试设备".to_owned(),
                action: RemotePowerAction::Restart,
            },
            ConsoleModal::PortForward {
                device_id: Some(device_id),
            },
            ConsoleModal::ConfirmDisableHostService,
            ConsoleModal::ConfirmClearUnattendedPassword {
                fallback_to_pin_only: false,
            },
            ConsoleModal::ChangeCustomAlias,
            ConsoleModal::ForceCustomAlias {
                alias: "home-pc".to_owned(),
            },
            ConsoleModal::ChangeUnattendedPassword,
            ConsoleModal::ConnectDevicePassword {
                device_id,
                device_name: "测试设备".to_owned(),
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::default(),
                preferred_display_id: None,
            },
        ]
        .iter()
        .map(modal_focus_policy)
        .collect()
    }

    /// 打开高危二次确认弹层：保存触发前焦点供取消/确认/Esc 归还，并将键盘焦点迁入弹层焦点作用域。
    pub(crate) fn open_confirm_modal(
        &mut self,
        modal: ConsoleModal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_modal = Some(modal);
        let focus_target = self.app_modal_focus.clone();
        self.begin_modal_focus(&focus_target, window, cx);
        cx.notify();
    }

    /// 打开设备重命名弹层，预填当前设备名称并全选文本以便直接键入替换，同时立即将焦点切入重命名输入框。
    pub(crate) fn open_rename_modal(
        &mut self,
        device_id: DeviceId,
        current_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = current_name.to_owned();
        self.rename_device_input.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
            state.select_all(window, cx);
        });
        self.rename_error = None;
        self.active_modal = Some(ConsoleModal::RenameDevice { device_id });
        let input_focus = self.rename_device_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 校验并提交设备重命名请求，成功后经 `UiAppBridge` 持久化并刷新快照。
    pub(crate) fn submit_rename_device(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        let next_name = self.rename_device_input.read(cx).value().trim().to_owned();
        if next_name.is_empty() {
            self.rename_error = Some("设备名称不能为空".to_owned());
            cx.notify();
            return;
        }
        match self.bridge.rename_device(device_id, next_name) {
            Ok(updated) => {
                self.close_modal(cx);
                self.refresh_snapshots(cx);
                self.show_notice(
                    NoticeKind::Success,
                    format!("已重命名为「{}」", updated.name),
                    cx,
                );
            }
            Err(err) => {
                self.rename_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 打开主页更改本机自定义 ID 弹层：预填当前 ID 并聚焦输入框（不登录也可设置，
    /// 未登录提交走 bind 接口凭访问密钥绑定）。
    pub(crate) fn open_change_custom_alias_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = crate::console::quick_assist::effective_local_custom_alias(self);
        self.change_alias_input.update(cx, |state, cx| {
            state.set_value(current, window, cx);
            state.select_all(window, cx);
        });
        self.active_modal = Some(ConsoleModal::ChangeCustomAlias);
        let input_focus = self.change_alias_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 打开主页更改本机密码（无人值守密码）弹层：清空输入并聚焦，保存复用设置页逻辑。
    pub(crate) fn open_change_unattended_password_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.home_unattended_password_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        self.active_modal = Some(ConsoleModal::ChangeUnattendedPassword);
        let input_focus = self
            .home_unattended_password_input
            .read(cx)
            .focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 保存本机自定义 ID（设置页与主页「更改」共用）：409 占用时弹验证码强制更改框。
    pub(crate) fn submit_custom_alias(&mut self, alias: String, cx: &mut Context<Self>) {
        if self.custom_alias_busy {
            return;
        }
        let bridge = std::sync::Arc::clone(&self.bridge);
        self.custom_alias_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let alias_for_save = alias.clone();
            let res = cx
                .background_executor()
                .spawn(async move { bridge.set_custom_alias(&alias_for_save) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.custom_alias_busy = false;
                match res {
                    Ok(()) => {
                        let alias = alias.trim().to_ascii_lowercase();
                        let _ = view.commit_ui_prefs_change(|p| p.custom_alias = alias.clone(), cx);
                        // 设置页/主页输入框与主页 ID 卡片立即显示新 ID，不等 30s 同步。
                        view.custom_alias_input.update(cx, |state, cx| {
                            state.set_value(alias.clone(), window, cx);
                        });
                        view.change_alias_input.update(cx, |state, cx| {
                            state.set_value(alias.clone(), window, cx);
                        });
                        view.refresh_snapshots(cx);
                        if matches!(view.active_modal, Some(ConsoleModal::ChangeCustomAlias)) {
                            view.close_modal(cx);
                        }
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
                    Err(SetCustomAliasError::Conflict(_)) => {
                        view.force_alias_error = None;
                        view.active_modal = Some(ConsoleModal::ForceCustomAlias {
                            alias: alias.clone(),
                        });
                        cx.notify();
                    }
                    Err(SetCustomAliasError::Other(err)) => {
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 凭服务器验证码强制更改被占用的自定义 ID；失败留在弹层内显示服务端中文错误。
    pub(crate) fn submit_force_custom_alias(&mut self, alias: String, cx: &mut Context<Self>) {
        if self.force_alias_busy {
            return;
        }
        let code = self
            .force_alias_code_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if code.is_empty() {
            self.force_alias_error = Some("请输入服务器验证码".to_owned());
            cx.notify();
            return;
        }
        let bridge = std::sync::Arc::clone(&self.bridge);
        self.force_alias_busy = true;
        self.force_alias_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let alias_for_save = alias.clone();
            let res = cx
                .background_executor()
                .spawn(async move { bridge.force_set_custom_alias(&alias_for_save, &code) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.force_alias_busy = false;
                match res {
                    Ok(()) => {
                        let alias = alias.trim().to_ascii_lowercase();
                        let _ = view.commit_ui_prefs_change(|p| p.custom_alias = alias.clone(), cx);
                        view.custom_alias_input.update(cx, |state, cx| {
                            state.set_value(alias.clone(), window, cx);
                        });
                        view.change_alias_input.update(cx, |state, cx| {
                            state.set_value(alias.clone(), window, cx);
                        });
                        view.refresh_snapshots(cx);
                        view.close_modal(cx);
                        view.show_notice(
                            NoticeKind::Success,
                            format!("本机自定义 ID 已强制更改为「{alias}」"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.force_alias_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 关闭当前模态确认或输入弹层、清理临时错误文案并将键盘焦点交还控制台根节点。
    pub(crate) fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.rename_error = None;
        self.force_alias_error = None;
        self.port_forward_error = None;
        self.pending_root_focus = true;
        cx.notify();
    }
}

/// 渲染模态弹层统一标题行（左侧语义图标 + 标题，右侧固定 `X` 关闭按钮）。
fn render_modal_header(
    theme: ThemeTokens,
    icon: IconName,
    icon_color: Hsla,
    title: &'static str,
    close_id: &'static str,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                ),
        )
        .child(
            Button::new(close_id)
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_modal(cx);
                })),
        )
        .into_any_element()
}

/// 渲染通用二次确认弹层（删除设备、危险电源动作、停用服务、清除密码共用统一头部与动作栏）。
#[allow(clippy::too_many_arguments)]
fn render_confirm_modal(
    theme: ThemeTokens,
    width: Pixels,
    icon_color: Hsla,
    title: &'static str,
    body: impl Into<SharedString>,
    close_id: &'static str,
    cancel_id: &'static str,
    confirm_id: &'static str,
    confirm_label: &'static str,
    confirm_disabled: bool,
    on_confirm: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    popup_surface(theme, width)
        .p(px(18.0))
        .gap(px(12.0))
        .child(render_modal_header(
            theme,
            IconName::TriangleAlert,
            icon_color,
            title,
            close_id,
            cx,
        ))
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(body.into()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(
                    Button::new(cancel_id)
                        .small()
                        .label("取消")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_modal(cx);
                        })),
                )
                .child(
                    Button::new(confirm_id)
                        .danger()
                        .small()
                        .disabled(confirm_disabled)
                        .label(confirm_label)
                        .on_click(on_confirm),
                ),
        )
        .into_any_element()
}

/// 渲染主控制台居中模态弹层；遮罩层严格拦截鼠标按下与点击，防止误关或穿透至底层 Hero 预览卡。
pub fn render_console_modal(
    view: &MainConsoleView,
    modal: &ConsoleModal,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let card: AnyElement = match modal {
        ConsoleModal::RenameDevice { device_id } => {
            let target_id = *device_id;
            let error_note = view.rename_error.clone();
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    "重命名设备",
                    "modal-rename-close",
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("按回车保存修改，按 Esc 或点击右上角关闭按钮取消。"),
                )
                .child(Input::new(&view.rename_device_input))
                .when_some(error_note, |box_el, err| {
                    box_el.child(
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
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-rename-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_modal(cx);
                                })),
                        )
                        .child(
                            Button::new("modal-rename-save")
                                .primary()
                                .small()
                                .label("保存")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.submit_rename_device(target_id, cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::RenameLocalDevice => {
            let error_note = view.rename_error.clone();
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    "修改本机名称",
                    "modal-rename-local-close",
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("修改后将同步更新本机协助名片、局域网广播与云端设备列表。"),
                )
                .child(Input::new(&view.rename_device_input))
                .when_some(error_note, |box_el, err| {
                    box_el.child(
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
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-rename-local-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                        )
                        .child(
                            Button::new("modal-rename-local-save")
                                .primary()
                                .small()
                                .label("保存")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.submit_rename_local_device(cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::ConfirmDeleteDevice {
            device_id,
            device_name,
        } => {
            let target_id = *device_id;
            let display_name = device_name.clone();
            render_confirm_modal(
                theme,
                px(384.0),
                theme.danger,
                "删除设备",
                format!(
                    "确定从设备簿删除「{display_name}」？删除后如需再次远控，需通过协助票据或局域网重新发现连接。"
                ),
                "modal-del-close",
                "modal-del-cancel",
                "modal-del-confirm",
                "确认删除",
                false,
                cx.listener(move |view, _, _, cx| {
                    view.close_modal(cx);
                    if view.bridge.active_session_count(&target_id) > 0 {
                        view.show_notice(
                            NoticeKind::Info,
                            "该设备正在远控中，请先断开远控后再删除",
                            cx,
                        );
                        return;
                    }
                    match view.bridge.remove_device(target_id) {
                        Ok(()) => {
                            view.refresh_snapshots(cx);
                            view.show_notice(
                                NoticeKind::Info,
                                format!("已删除设备「{display_name}」"),
                                cx,
                            );
                        }
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmPowerAction {
            device_id,
            device_name,
            action,
        } => {
            let target_id = *device_id;
            let power_action = *action;
            let (title, body, confirm_label, done_msg) = match power_action {
                RemotePowerAction::Restart => (
                    "确认重启远端设备",
                    format!(
                        "即将向「{device_name}」下发系统重启指令，远端未保存的工作可能会丢失并中断当前远控连接。"
                    ),
                    "确认重启",
                    "已向远端下发重启指令",
                ),
                RemotePowerAction::Shutdown => (
                    "确认关闭远端设备",
                    format!(
                        "即将向「{device_name}」下发关机指令，关机后需物理开机或通过局域网唤醒 (WoL) 才能重新连接。"
                    ),
                    "确认关机",
                    "已向远端下发关机指令",
                ),
                RemotePowerAction::LockScreen => (
                    "确认锁定远端屏幕",
                    format!("即将锁定「{device_name}」的操作系统桌面。"),
                    "确认锁屏",
                    "已向远端下发锁屏指令",
                ),
                RemotePowerAction::SignOut => (
                    "确认注销远端会话",
                    format!(
                        "即将注销「{device_name}」当前操作系统登录会话，未保存的应用数据可能丢失。"
                    ),
                    "确认注销",
                    "已向远端下发注销指令",
                ),
                RemotePowerAction::SendCtrlAltDel => (
                    "确认发送 Ctrl+Alt+Del",
                    format!("即将向「{device_name}」发送安全组合键 Ctrl+Alt+Del。"),
                    "确认发送",
                    "已发送 Ctrl+Alt+Del",
                ),
            };
            render_confirm_modal(
                theme,
                px(392.0),
                theme.danger,
                title,
                body,
                "modal-power-close",
                "modal-power-cancel",
                "modal-power-confirm",
                confirm_label,
                false,
                cx.listener(move |view, _, _, cx| {
                    view.close_modal(cx);
                    match view.bridge.send_power_action(target_id, power_action) {
                        Ok(()) => {
                            view.show_notice(NoticeKind::Info, done_msg, cx);
                        }
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                }),
                cx,
            )
        }
        ConsoleModal::PortForward { device_id } => {
            port_forward_drawer::render_port_forward_modal_card(view, *device_id, theme, window, cx)
        }
        ConsoleModal::ConfirmDisableHostService => {
            let body = if view.host_service_status.delegated_active {
                "停用并卸载 Windows 后台系统服务后，本机将切回普通模式运行。锁屏远程解锁、息屏唤醒与 UAC 管理员窗口控制将不可用，关闭应用后也无法无人值守连接。需要管理员权限确认，完成后应用会自动重启。"
            } else {
                "停用并卸载 Windows 后台系统服务后，本机将切回普通模式运行。锁屏远程解锁、息屏唤醒与 UAC 管理员窗口控制将不可用，关闭应用后也无法无人值守连接。需要管理员权限确认。"
            };
            render_confirm_modal(
                theme,
                px(384.0),
                theme.warning,
                "停用后台系统服务？",
                body,
                "modal-disable-service-close",
                "modal-disable-service-cancel",
                "modal-disable-service-confirm",
                "停用服务",
                view.host_service_busy.is_some(),
                cx.listener(|view, _, window, cx| {
                    view.close_modal(cx);
                    view.disable_host_service_async(window, cx);
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmClearUnattendedPassword {
            fallback_to_pin_only,
        } => {
            let fallback = *fallback_to_pin_only;
            let body = if fallback {
                "当前外部验证方式为「仅无人值守密码」。清除密码后，将自动切换为「仅临时验证码」以防外部设备无法验证连接。"
            } else {
                "清除后，外部设备将无法使用固定无人值守密码连接本机。"
            };
            render_confirm_modal(
                theme,
                px(384.0),
                theme.warning,
                "清除无人值守密码？",
                body,
                "modal-clear-unattended-close",
                "modal-clear-unattended-cancel",
                "modal-clear-unattended-confirm",
                "清除密码",
                view.unattended_password_pending.is_some(),
                cx.listener(move |view, _, window, cx| {
                    view.close_modal(cx);
                    view.clear_unattended_password_operation(fallback, window, cx);
                }),
                cx,
            )
        }
        ConsoleModal::ChangeCustomAlias => popup_surface(theme, px(384.0))
            .p(px(18.0))
            .gap(px(12.0))
            .child(render_modal_header(
                theme,
                IconName::Pencil,
                theme.accent,
                "更改本机自定义 ID",
                "modal-change-alias-close",
                cx,
            ))
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child("1-20 位字母数字-_，首位非 0，全局唯一；留空保存为清除。"),
            )
            .child(Input::new(&view.change_alias_input))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .pt(px(4.0))
                    .child(
                        Button::new("modal-change-alias-cancel")
                            .small()
                            .label("取消")
                            .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                    )
                    .child(
                        Button::new("modal-change-alias-save")
                            .primary()
                            .small()
                            .disabled(view.custom_alias_busy)
                            .label(if view.custom_alias_busy {
                                "保存中…"
                            } else {
                                "保存"
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                let alias =
                                    view.change_alias_input.read(cx).value().trim().to_owned();
                                view.submit_custom_alias(alias, cx);
                            })),
                    ),
            )
            .into_any_element(),
        ConsoleModal::ForceCustomAlias { alias } => {
            let target_alias = alias.clone();
            let error_note = view.force_alias_error.clone();
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::TriangleAlert,
                    theme.warning,
                    "自定义 ID 已被占用",
                    "modal-force-alias-close",
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(format!(
                            "该 ID「{target_alias}」已被占用，输入服务器验证码后可强制更改"
                        )),
                )
                .child(Input::new(&view.force_alias_code_input))
                .when_some(error_note, |box_el, err| {
                    box_el.child(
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
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-force-alias-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                        )
                        .child(
                            Button::new("modal-force-alias-confirm")
                                .primary()
                                .small()
                                .disabled(view.force_alias_busy)
                                .label(if view.force_alias_busy {
                                    "更改中…"
                                } else {
                                    "强制更改"
                                })
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.submit_force_custom_alias(target_alias.clone(), cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::ChangeUnattendedPassword => popup_surface(theme, px(384.0))
            .p(px(18.0))
            .gap(px(12.0))
            .child(render_modal_header(
                theme,
                IconName::Pencil,
                theme.accent,
                "更改本机密码",
                "modal-change-password-close",
                cx,
            ))
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child("无人值守密码至少 6 位，对方凭本机 ID 与此密码连接。"),
            )
            .child(Input::new(&view.home_unattended_password_input))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .pt(px(4.0))
                    .child(
                        Button::new("modal-change-password-cancel")
                            .small()
                            .label("取消")
                            .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                    )
                    .child(
                        Button::new("modal-change-password-save")
                            .primary()
                            .small()
                            .disabled(view.unattended_password_pending.is_some())
                            .label(if view.unattended_password_pending.is_some() {
                                "保存中…"
                            } else {
                                "保存"
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.submit_home_unattended_password(window, cx);
                            })),
                    ),
            )
            .into_any_element(),
        ConsoleModal::ConnectDevicePassword { device_name, .. } => {
            let error_note = view.connect_password_error.clone();
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Monitor,
                    theme.accent,
                    "输入无人值守密码",
                    "modal-connect-password-close",
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(format!(
                            "连接「{device_name}」需要对方的无人值守密码，连接成功后将加密保存在本机，下次自动连接。"
                        )),
                )
                .child(Input::new(&view.connect_password_input))
                .when_some(error_note, |box_el, err| {
                    box_el.child(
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
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-connect-password-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                        )
                        .child(
                            Button::new("modal-connect-password-connect")
                                .primary()
                                .small()
                                .label("连接")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.submit_connect_device_password(window, cx);
                                })),
                        ),
                )
                .into_any_element()
        }
    };

    let focus_policy = modal_focus_policy(modal);
    div()
        .id("console-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("console-modal-card-wrapper")
                .occlude()
                .when(focus_policy.dialog_focus_containment, |wrapper| {
                    wrapper
                        .track_focus(&view.app_modal_focus)
                        .tab_group()
                        .role(gpui_kit::Role::Dialog)
                })
                .child(card)
                .when(focus_policy.wrapper_mounts_end_sentinel, |wrapper| {
                    wrapper.child(div().absolute().track_focus(&view.app_modal_end))
                }),
        )
        .into_any_element()
}
