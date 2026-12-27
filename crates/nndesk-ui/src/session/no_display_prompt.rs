//! 被控端无显示器时主控端询问添加虚拟显示器的对话框状态与覆盖层。
//!
//! 触发条件：会话拓扑为空（无物理屏也无虚拟屏在用），含会话中途拔掉显示器。
//! 平时有显示器的电脑拓扑非空，永不弹框；同一会话只弹一次，拒绝后不再弹。
//! 确认后走现有 `request_virtual_display` 通道添加虚拟显示器。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::media::VirtualDisplaySpec;

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// 无显示器弹框状态：同会话只弹一次。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NoDisplayPrompt {
    shown: bool,
    pub open: bool,
}

impl NoDisplayPrompt {
    /// 按拓扑更新：无任何显示器且本会话未弹过时打开，返回是否刚打开。
    /// 已有物理屏或虚拟屏在用（拓扑非空）永不弹；拒绝/确认后本会话不再弹。
    /// `streaming` 必须为真才弹：连接中/重连/失败时拓扑未到达、默认为空，
    /// 那是未知不是无显示器；离开推流阶段时已打开的弹框一并关闭。
    pub fn on_topology(&mut self, has_any_display: bool, streaming: bool) -> bool {
        if has_any_display || !streaming {
            self.open = false;
            return false;
        }
        if !self.shown {
            self.shown = true;
            self.open = true;
            return true;
        }
        false
    }

    /// 关闭弹框（确认或拒绝都调用），本会话不再重弹。
    pub fn close(&mut self) {
        self.open = false;
    }

    /// 新连接代次重置，允许下一会话再弹一次。
    pub fn reset(&mut self) {
        self.shown = false;
        self.open = false;
    }
}

/// 渲染无显示器询问弹框：确认添加虚拟显示器或取消。
pub fn render_no_display_prompt_overlay(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let device_name = view.device_name.clone();
    div()
        .id("session-no-display-backdrop")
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
                .id("session-no-display-card")
                .occlude()
                .w(px(388.0))
                .max_w_full()
                .p(px(18.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("远端没有显示器"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(format!(
                            "「{device_name}」当前没有可用显示器，是否添加一块虚拟显示器继续远控？"
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-no-display-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.no_display_prompt.close();
                                    view.restore_canvas_capture_state(window, cx);
                                })),
                        )
                        .child(
                            Button::new("session-no-display-confirm")
                                .primary()
                                .small()
                                .label("添加虚拟显示器")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.no_display_prompt.close();
                                    let spec = VirtualDisplaySpec {
                                        make_primary: true,
                                        ..view.local_display_spec
                                    };
                                    view.request_virtual_display(spec, None, Some(window), cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}
