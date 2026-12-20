//! 设置页「关于」分页视图：产品身份信息卡（品牌图标、版本标签、一键复制版本信息、开源协议与安全校验）。
//!
//! 严格遵循 `gpui-kit-design-guides` 与 `design.md`：只读信息克制排布，零硬编码色值，所有操作均经 `UiAppBridge`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceOs;

use crate::{
    console::{MainConsoleView, NoticeKind},
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_surface::{brand_mark, mono_meta_badge, panel_card},
    },
};

/// 渲染「关于」分页：展示产品品牌与可核验元信息卡片。
pub(crate) fn render_about_tab(
    _view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let platform_label = match current_local_os() {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Desktop",
    };
    let copy_payload = format!("nnDesk {version_tag} ({platform_label}) · GPL-3.0-or-later");

    let about_card = panel_card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(14.0))
                .pb(px(12.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .min_w_0()
                        .child(brand_mark(40.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(theme.text_heading)
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(theme.foreground)
                                                .child("nnDesk"),
                                        )
                                        .child(mono_meta_badge(
                                            theme,
                                            SharedString::from(version_tag.clone()),
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child("开源端到端加密远程桌面 · 原生低延迟 P2P 直连"),
                                ),
                        ),
                )
                .child(
                    Button::new("settings-about-copy-version")
                        .ghost()
                        .small()
                        .icon(IconName::Copy)
                        .label("复制版本信息")
                        .on_click(cx.listener(move |view, _, _, cx| {
                            match view.bridge.copy_to_clipboard(&copy_payload) {
                                Ok(()) => view.show_notice(
                                    NoticeKind::Success,
                                    format!("已复制版本信息：{copy_payload}"),
                                    cx,
                                ),
                                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                            }
                        })),
                ),
        )
        .child(about_meta_row(
            "运行平台",
            platform_label,
            false,
            true,
            theme,
        ))
        .child(about_meta_row(
            "开源协议",
            "GPL-3.0-or-later",
            true,
            false,
            theme,
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(about_card)
        .into_any_element()
}

/// 渲染「关于」产品信息卡片中的单条对齐键值行，保持标签与数值稳定列对齐。
fn about_meta_row(
    label: &'static str,
    value: impl Into<SharedString>,
    mono: bool,
    border_bottom: bool,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .pb(if border_bottom { px(10.0) } else { px(0.0) })
        .when(border_bottom, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(label),
        )
        .child(
            div()
                .text_size(if mono { theme.text_xs } else { theme.text_sm })
                .text_color(theme.foreground)
                .when(mono, |el| el.font_family(ThemeTokens::mono_font_family()))
                .child(value.into()),
        )
        .into_any_element()
}
