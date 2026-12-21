//! 设置视图主框架：顶部紧凑 3 分页下划线 Tab（`常规` | `安全` | `网络与驱动`），
//! 本文件负责分页导航、自动保存状态条与`常规`分页（原键盘并入、底部只留版本号），
//! `安全`拆离至 `settings_security_tab.rs`，键盘/链路诊断拆离至 `settings_tabs.rs`，
//! 驱动拆离至 `settings_drivers.rs`（与链路诊断上下两段同页）。
//!
//! @author kongweiguang

#[path = "settings_security_tab.rs"]
pub mod security_tab;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    component::{Sizable as _, button::Button, switch::Switch, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::storage::ThemePreference;

use crate::{
    bridge::HostServiceStatusSnapshot,
    console::{
        MainConsoleView, settings_drivers, settings_drivers_actions, settings_host_service,
        settings_hw_codec::render_hardware_codec_row,
        settings_tabs::{choice_button, render_keyboard_tab, render_network_tab, setting_row},
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 设置页顶部分页枚举：3 个分组（`常规`含原键盘与版本号/`安全`/`网络与驱动`含链路诊断与驱动）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SettingsTab {
    #[default]
    General,
    Security,
    NetworkDrivers,
}

impl SettingsTab {
    /// 按顺序返回当前平台可见的分页定义及其展示名称（三分页全平台一致，非 Windows 仅隐藏页内驱动段）。
    pub fn visible_tabs() -> &'static [(Self, &'static str, &'static str)] {
        &[
            (Self::General, "settings-tab-general", "常规"),
            (Self::Security, "settings-tab-security", "安全"),
            (
                Self::NetworkDrivers,
                "settings-tab-network-drivers",
                "网络与驱动",
            ),
        ]
    }

    /// 按顺序返回全部分页定义及其展示名称（供跨平台单元测试枚举全部分页）。
    pub const fn all() -> [(Self, &'static str, &'static str); 3] {
        [
            (Self::General, "settings-tab-general", "常规"),
            (Self::Security, "settings-tab-security", "安全"),
            (
                Self::NetworkDrivers,
                "settings-tab-network-drivers",
                "网络与驱动",
            ),
        ]
    }
}

/// 渲染 3 分页自动保存设置页，所有配置更改立即生效保存并在固定状态条反馈结果。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let effective_tab = view.settings_tab;
    let tab_body = match effective_tab {
        SettingsTab::General => render_general_page(view, theme, cx),
        SettingsTab::Security => security_tab::render_security_tab(view, theme, cx),
        SettingsTab::NetworkDrivers => render_network_drivers_page(view, theme, cx),
    };

    div()
        .id("console-pane-settings")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_title)
                                .font_weight(FontWeight::BOLD)
                                .child("设置"),
                        )
                        .child(render_save_status_banner(view, theme)),
                )
                .child(render_tabs_bar(effective_tab, theme, cx)),
        )
        .child(tab_body)
        .into_any_element()
}

/// 渲染顶部紧凑下划线分页栏：`常规` | `安全` | `网络与驱动`。
fn render_tabs_bar(
    active: SettingsTab,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut bar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(20.0))
        .border_b_1()
        .border_color(theme.border);

    for &(tab, id, label) in SettingsTab::visible_tabs() {
        let is_active = tab == active;
        bar = bar.child(
            div()
                .id(id)
                .relative()
                .pb(px(9.0))
                .pt(px(4.0))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(theme.text_sm)
                .font_weight(if is_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if is_active { theme.accent } else { theme.muted })
                .hover(move |style| style.text_color(theme.foreground))
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.settings_tab = tab;
                    if tab == SettingsTab::General {
                        view.host_service_status = view.bridge.host_service_status();
                        view.hardware_codec_status = view.bridge.hardware_codec_status();
                    } else if tab == SettingsTab::Security {
                        view.sync_security_tab_snapshot();
                    } else if tab == SettingsTab::NetworkDrivers {
                        settings_drivers_actions::trigger_silent_refresh_peripheral_drivers(
                            view, window, cx,
                        );
                    }
                    cx.notify();
                }))
                .child(label)
                .when(is_active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(2.0))
                            .rounded_full()
                            .bg(theme.accent),
                    )
                }),
        );
    }

    bar.into_any_element()
}

/// 设置页顶部状态条语义色调分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsBannerTone {
    Danger,
    Warning,
    Success,
    Subtle,
}

/// 设置页顶部状态条纯展示模型（用于外置测试确定性验证保存失败与委派同步失败的分离）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsStatusBanner {
    pub tone: SettingsBannerTone,
    pub text: String,
}

/// 统一按「本地保存错误 > 后台同步错误」优先级解析最近一次设置错误文本。
pub fn resolve_last_settings_error<'a>(
    save_error: Option<&'a str>,
    sync_error: Option<&'a str>,
) -> Option<&'a str> {
    save_error.or(sync_error)
}

/// 纯函数：区分本地自动保存失败（带「已保留草稿」）与委派服务同步警告/错误。
///
/// 优先级：本地保存失败 > 委派服务同步异常 > 最近操作成功提示 > 修订号默认占位。
pub fn describe_settings_status_banner(
    save_error: Option<&str>,
    sync_error: Option<&str>,
    status_note: Option<&str>,
    committed_revision: u64,
) -> SettingsStatusBanner {
    if let Some(err) = save_error {
        return SettingsStatusBanner {
            tone: SettingsBannerTone::Danger,
            text: format!("自动保存失败（已保留草稿）：{err}"),
        };
    }
    if let Some(err) = sync_error {
        return SettingsStatusBanner {
            tone: SettingsBannerTone::Warning,
            text: err.to_owned(),
        };
    }
    if let Some(note) = status_note {
        return SettingsStatusBanner {
            tone: SettingsBannerTone::Success,
            text: note.to_owned(),
        };
    }
    SettingsStatusBanner {
        tone: SettingsBannerTone::Subtle,
        text: format!("修订号 #{committed_revision} · 修改自动保存"),
    }
}

/// 固定高度自动保存/同步状态提示：失败告警并保留草稿，正常显示修订号。
fn render_save_status_banner(view: &MainConsoleView, theme: ThemeTokens) -> AnyElement {
    let banner = describe_settings_status_banner(
        view.settings_save_error.as_deref(),
        view.settings_sync_error.as_deref(),
        view.settings_status_note.as_deref(),
        view.settings_committed_revision,
    );
    let color = match banner.tone {
        SettingsBannerTone::Danger => theme.danger,
        SettingsBannerTone::Warning => theme.warning_text,
        SettingsBannerTone::Success => theme.success_text,
        SettingsBannerTone::Subtle => theme.muted,
    };
    let tooltip_text = SharedString::from(banner.text.clone());

    div()
        .id("settings-save-status-banner")
        .flex_1()
        .min_w_0()
        .h(px(20.0))
        .flex()
        .items_center()
        .justify_end()
        .text_size(theme.text_xs)
        .text_color(color)
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .child(div().min_w_0().truncate().child(banner.text))
        .into_any_element()
}

/// 根据后台系统服务运行态生成「开机自动启动」设置行描述，避免系统服务托管模式下误导用户。
pub fn auto_start_setting_description(host_service: &HostServiceStatusSnapshot) -> &'static str {
    if host_service.supported
        && host_service.installed
        && host_service.running
        && !host_service.starting
        && !host_service.stopping
        && host_service.delegated_active
    {
        "随系统登录自动启动主控台界面（后台被控已由系统服务常驻托管）"
    } else {
        "随系统登录自动启动 nnDesk，保持设备在线可连"
    }
}

/// 渲染「常规」分页的系统集成卡片（键盘段与版本号由 `render_general_page` 续排其下）。
fn render_general_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;
    let current_theme = settings.theme;
    let show_host_svc = view.host_service_status.supported;

    let local_device_name = if settings.device_name.trim().is_empty() {
        "本机设备".to_owned()
    } else {
        settings.device_name.trim().to_owned()
    };

    let mut card = panel_card(theme)
        .child(section_header(theme, "常规与系统集成", None))
        .child(setting_row(
            "本机设备名称",
            "在账号设备列表、局域网发现与远程协助中向其他设备展示的名称",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(local_device_name),
                )
                .child(
                    Button::new("settings-rename-local-device")
                        .small()
                        .label("修改…")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.open_rename_local_modal(window, cx);
                        })),
                )
                .into_any_element(),
        ))
        .child(setting_row(
            "外观主题",
            "即时切换浅色、深色或跟随操作系统明暗外观",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-theme-light",
                    "浅色",
                    current_theme == ThemePreference::Light,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Light,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-dark",
                    "深色",
                    current_theme == ThemePreference::Dark,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Dark,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-system",
                    "跟随系统",
                    current_theme == ThemePreference::System,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::System,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .child(setting_row(
            "减少动态效果",
            "禁用界面短过渡动效，提升静态视觉稳定性",
            true,
            theme,
            Switch::new("settings-reduce-motion")
                .checked(settings.reduce_motion)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(|draft| draft.reduce_motion = enabled, window, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "开机自动启动",
            auto_start_setting_description(&view.host_service_status),
            true,
            theme,
            Switch::new("settings-launch-startup")
                .checked(settings.launch_on_startup)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(
                        |draft| draft.launch_on_startup = enabled,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "防止电脑休眠",
            "处于活跃远控或等待接入期间阻止系统自动休眠息屏",
            true,
            theme,
            Switch::new("settings-prevent-sleep")
                .checked(prefs.prevent_sleep)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.prevent_sleep = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "远程协助剪贴板口令自动识别",
            "粘贴包含票据与验证码的完整分享口令时自动拆填目标与 PIN",
            true,
            theme,
            Switch::new("settings-clipboard-assist")
                .checked(prefs.clipboard_assist_auto_detect)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.clipboard_assist_auto_detect = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(render_hardware_codec_row(view, show_host_svc, theme, cx));

    if show_host_svc
        && let Some(host_service_row) =
            settings_host_service::render_host_service_row(view, false, theme, cx)
    {
        card = card.child(host_service_row);
    }

    card.into_any_element()
}

/// 渲染「常规」整页：系统集成卡 + 原键盘段 + 底部版本号一行（原关于页只保留版本号）。
fn render_general_page(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(render_general_tab(view, theme, cx))
        .child(render_keyboard_tab(view, theme, cx))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(4.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("版本"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .font_family(ThemeTokens::mono_font_family())
                        .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                ),
        )
        .into_any_element()
}

/// 渲染「网络与驱动」整页：链路诊断在上、驱动在下（非 Windows 只显示链路诊断段）。
fn render_network_drivers_page(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let page = div()
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(render_network_tab(view, theme, cx));
    // 驱动段仅 Windows 展示；非 Windows 仍构造后丢弃，保持驱动视图代码跨平台参与编译检查。
    let _drivers_section = settings_drivers::render_drivers_tab(view, theme, cx);
    #[cfg(windows)]
    let page = page.child(_drivers_section);
    page.into_any_element()
}
