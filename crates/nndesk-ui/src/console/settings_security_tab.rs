//! 设置页「安全」分页实现：同账号控制权限、允许外部设备接入、协助文件互传。
//!
//! 外部验证方式固定为临时验证码与无人值守密码两者均可，不再提供选择；
//! 无人值守密码的更改入口在快速连接页「本机密码 → 更改」。
//! 异步提交与回执逻辑拆分至 `settings_security_actions.rs` 以保持单文件高内聚。
//!
//! @author kongweiguang

#[path = "settings_security_actions.rs"]
mod actions;

pub use actions::{should_apply_unattended_password_result, unattended_password_result_notice};
use gpui_kit::{AnyElement, Context, SharedString, component::switch::Switch, prelude::*};

use crate::{
    console::{MainConsoleView, NoticeKind, settings_tabs::setting_row},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 渲染「安全」分页：同账号控制权限、允许外部设备接入、协助文件互传权限。
pub(super) fn render_security_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;

    panel_card(theme)
        .child(section_header(
            theme,
            "访问权限与安全校验",
            Some(SharedString::from("敏感密码仅通过系统加密 Vault 保存")),
        ))
        .child(setting_row(
            "允许同账号控制本设备",
            "同一账号下的受信任设备可直接连接本机，无需验证码或无人值守密码",
            true,
            theme,
            Switch::new("settings-allow-same-account")
                .checked(prefs.allow_same_account_control)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    let _ =
                        view.commit_ui_prefs_change(|p| p.allow_same_account_control = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "允许外部设备接入",
            "关闭后，仅允许已授权的信任设备连接本机（拒绝外部临时验证码与无人值守密码）",
            true,
            theme,
            Switch::new("settings-allow-incoming-assist")
                .checked(settings.access_policy.allow_incoming)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    if !view.commit_settings_change(
                        |draft| draft.access_policy.allow_incoming = enabled,
                        window,
                        cx,
                    ) {
                        view.settings_draft.access_policy.allow_incoming =
                            view.bridge.settings().access_policy.allow_incoming;
                        if let Some(err) = view.last_settings_error().map(str::to_owned) {
                            view.show_notice(NoticeKind::Error, format!("切换失败：{err}"), cx);
                        }
                    }
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "被远程协助时允许文件互传",
            "开启后远控协助方可通过低优先级安全通道与本机互传文件",
            false,
            theme,
            Switch::new("settings-allow-assist-files")
                .checked(prefs.allow_assist_file_transfer)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    let _ =
                        view.commit_ui_prefs_change(|p| p.allow_assist_file_transfer = enabled, cx);
                }))
                .into_any_element(),
        ))
        .into_any_element()
}
