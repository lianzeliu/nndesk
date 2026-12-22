//! 独立双栏文件传输窗口底部 `220px`「传输列表」面板：批量控制与逐行进度、吞吐与状态操作。
//!
//! 严格使用 `ThemeTokens` 语义色令牌，支持全部暂停、全部开始、全部取消、清除完结任务与单任务操作。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{TransferDirection, TransferState};

use crate::{
    bridge::TransferProgressItem,
    file_transfer::{
        FileTransferView,
        state::{format_bytes, format_throughput, format_transfer_eta},
    },
    theme::ThemeTokens,
};

/// 渲染底部 `220px`「传输列表」区：标题与 4 枚批量按钮、表头与可滚动任务表格。
pub fn render_transfer_queue(
    view: &FileTransferView,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let total_count = view.transfers.len();
    let has_in_progress = view
        .transfers
        .iter()
        .any(|item| item.task.state == TransferState::InProgress);
    let has_paused = view
        .transfers
        .iter()
        .any(|item| item.task.state == TransferState::Paused);
    let has_active = view.transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Queued
                | TransferState::InProgress
                | TransferState::Paused
                | TransferState::Verifying
        )
    });
    let has_finished = view.transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });

    let mut rows = div()
        .id("ft-transfer-queue-rows")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col();

    if view.transfers.is_empty() {
        rows = rows.child(
            div()
                .flex_1()
                .py(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("暂无文件传输任务，请在上方勾选文件后点击「发送」开始传输"),
        );
    } else {
        for item in &view.transfers {
            let confirming = view.confirming_cancel_transfer == Some(item.task.id);
            rows = rows.child(render_transfer_row(item, confirming, theme, cx));
        }
    }

    div()
        .id("ft-transfer-queue-panel")
        .h(px(220.0))
        .w_full()
        .flex_shrink_0()
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(36.0))
                .flex_shrink_0()
                .px(px(14.0))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child("传输列表"),
                        )
                        .when(total_count > 0, |header| {
                            header.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded_full()
                                    .bg(theme.hover)
                                    .text_size(px(11.0))
                                    .text_color(theme.muted)
                                    .child(format!("{total_count}")),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            Button::new("ft-queue-pause-all")
                                .ghost()
                                .xsmall()
                                .disabled(!has_in_progress)
                                .icon(IconName::Pause)
                                .label("全部暂停")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.pause_all_transfers(cx);
                                })),
                        )
                        .child(
                            Button::new("ft-queue-resume-all")
                                .ghost()
                                .xsmall()
                                .disabled(!has_paused)
                                .icon(IconName::Play)
                                .label("全部开始")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.resume_all_transfers(cx);
                                })),
                        )
                        .when(!view.confirming_cancel_all, |bar| {
                            bar.child(
                                Button::new("ft-queue-cancel-all")
                                    .ghost()
                                    .xsmall()
                                    .disabled(!has_active)
                                    .icon(IconName::X)
                                    .label("全部取消")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_all = true;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(view.confirming_cancel_all, |bar| {
                            bar.child(
                                Button::new("ft-queue-cancel-all-keep")
                                    .ghost()
                                    .xsmall()
                                    .label("返回")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_all = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("ft-queue-cancel-all-confirm")
                                    .danger()
                                    .xsmall()
                                    .label("确认全部取消")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.cancel_all_transfers(cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("ft-queue-clear-finished")
                                .ghost()
                                .xsmall()
                                .disabled(!has_finished)
                                .icon(IconName::Trash)
                                .label("清除完结任务")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.clear_finished_transfers(cx);
                                })),
                        ),
                ),
        )
        .child(render_queue_table_header(theme))
        .child(rows)
        .into_any_element()
}

/// 渲染传输列表固定 6 列表头：`名称 | 状态 | 大小 | 发送路径 | 接收路径 | 操作`。
fn render_queue_table_header(theme: ThemeTokens) -> AnyElement {
    div()
        .h(px(28.0))
        .flex_shrink_0()
        .px(px(14.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.subtle)
        .child(div().w(px(180.0)).flex_shrink_0().child("名称"))
        .child(div().w(px(196.0)).flex_shrink_0().child("状态"))
        .child(div().w(px(96.0)).flex_shrink_0().child("大小"))
        .child(div().flex_1().min_w_0().child("发送路径"))
        .child(div().flex_1().min_w_0().child("接收路径"))
        .child(
            div()
                .w(px(124.0))
                .flex_shrink_0()
                .text_right()
                .child("操作"),
        )
        .into_any_element()
}

/// 判断路径字符串是否为内部协议占位标记（而非可直接复制使用的真实磁盘路径）。
pub fn is_internal_transfer_marker(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("/@drop/")
        || trimmed == "/incoming"
        || trimmed.starts_with("/incoming/")
        || trimmed.starts_with("\\incoming\\")
}

/// 将内部传输路径标记（如 `/@drop/0/32604/15659` 或 `/incoming/`）格式化为可读文案，
/// 避免直接向用户暴露原始坐标占位符；被控端回传的真实绝对路径保持原样返回。
pub fn format_display_transfer_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("/@drop/") {
        if let Some((_, rel)) = trimmed.split_once("/@rel/")
            && !rel.is_empty()
        {
            return format!("远端落点目录/{rel}（对端未回传路径）");
        }
        return "远端落点目录（对端未回传路径）".to_owned();
    }
    if trimmed == "/incoming" || trimmed == "/incoming/" || trimmed == "\\incoming\\" {
        return "远端默认下载目录".to_owned();
    }
    if let Some((_, rel)) = trimmed.split_once("/@rel/")
        && trimmed.starts_with("/incoming/")
        && !rel.is_empty()
    {
        return format!("远端默认下载目录/{rel}");
    }
    if let Some(unc) = trimmed.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(stripped) = trimmed.strip_prefix(r"\\?\") {
        return stripped.to_owned();
    }
    trimmed.to_owned()
}

/// 渲染单条文件传输任务表格行：方向图标、流式进度条、实时吞吐/ETA/BLAKE3 校验与行内二次取消确认。
fn render_transfer_row(
    item: &TransferProgressItem,
    confirming_cancel: bool,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let task = &item.task;
    let transfer_id = task.id;
    let state = task.state;
    let ratio = task.progress_ratio().clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u32;
    let remaining = task.total_bytes.saturating_sub(task.transferred_bytes);

    let (dir_icon, src_raw, dst_raw) = match task.direction {
        TransferDirection::Upload => (
            IconName::Upload,
            task.local_path.as_str(),
            task.remote_path.as_str(),
        ),
        TransferDirection::Download => (
            IconName::Download,
            task.remote_path.as_str(),
            task.local_path.as_str(),
        ),
    };
    let src_path = format_display_transfer_path(src_raw);
    let dst_path = format_display_transfer_path(dst_raw);
    let src_copyable = (!src_raw.trim().is_empty() && !is_internal_transfer_marker(src_raw))
        .then(|| src_path.clone());
    let dst_copyable = (!dst_raw.trim().is_empty() && !is_internal_transfer_marker(dst_raw))
        .then(|| dst_path.clone());

    let (status_text, bar_color, status_color) = match state {
        TransferState::Queued => ("排队等待中".to_owned(), theme.accent, theme.muted),
        TransferState::InProgress => {
            let speed = format_throughput(item.throughput_bytes_per_sec);
            let txt =
                if let Some(eta) = format_transfer_eta(remaining, item.throughput_bytes_per_sec) {
                    format!("{pct}% · {speed} · {eta}")
                } else {
                    format!("{pct}% · {speed}")
                };
            (txt, theme.accent, theme.accent)
        }
        TransferState::Paused => (format!("{pct}% · 已暂停"), theme.subtle, theme.muted),
        TransferState::Verifying => ("尾包 BLAKE3 核验中".to_owned(), theme.accent, theme.accent),
        TransferState::Completed => (
            "已完成 · BLAKE3 ✓".to_owned(),
            theme.success,
            theme.success_text,
        ),
        TransferState::Cancelled => ("已取消".to_owned(), theme.subtle, theme.muted),
        TransferState::Failed => (
            task.error_message
                .as_deref()
                .map(|msg| format!("已失败 · {msg}"))
                .unwrap_or_else(|| "已失败".to_owned()),
            theme.danger,
            theme.danger,
        ),
    };
    let size_label = if matches!(state, TransferState::InProgress | TransferState::Paused) {
        format!(
            "{}/{}",
            format_bytes(task.transferred_bytes),
            format_bytes(task.total_bytes)
        )
    } else {
        format_bytes(task.total_bytes)
    };
    let needs_confirm = matches!(
        state,
        TransferState::InProgress | TransferState::Paused | TransferState::Verifying
    ) && task.transferred_bytes > 0;

    let can_pause = state == TransferState::InProgress;
    let can_resume = state == TransferState::Paused;
    let can_cancel = matches!(
        state,
        TransferState::Queued
            | TransferState::InProgress
            | TransferState::Paused
            | TransferState::Verifying
    );
    let can_retry = matches!(state, TransferState::Failed | TransferState::Cancelled);

    div()
        .id(SharedString::from(format!("ft-queue-row-{transfer_id}")))
        .h(px(38.0))
        .flex_shrink_0()
        .px(px(14.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .hover(move |style| style.bg(theme.hover))
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(theme.text_xs)
        .child(
            div()
                .w(px(180.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(Icon::new(dir_icon).size(px(13.0)).text_color(theme.accent))
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(task.file_name.clone()),
                ),
        )
        .child(
            div()
                .w(px(196.0))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .h(px(4.0))
                        .w_full()
                        .rounded_full()
                        .bg(theme.hover)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui_kit::relative(ratio))
                                .rounded_full()
                                .bg(bar_color),
                        ),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(status_color)
                        .truncate()
                        .child(status_text),
                ),
        )
        .child(
            div()
                .w(px(96.0))
                .flex_shrink_0()
                .font_family(ThemeTokens::mono_font_family())
                .text_color(theme.muted)
                .truncate()
                .child(size_label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .truncate()
                        .child(src_path),
                )
                .when_some(src_copyable, |cell, copy_path| {
                    cell.child(
                        Button::new(SharedString::from(format!("ft-row-copy-src-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_transfer_path(&copy_path, cx);
                            })),
                    )
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .truncate()
                        .child(dst_path),
                )
                .when_some(dst_copyable, |cell, copy_path| {
                    cell.child(
                        Button::new(SharedString::from(format!("ft-row-copy-dst-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_transfer_path(&copy_path, cx);
                            })),
                    )
                }),
        )
        .child(
            div()
                .w(px(124.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(2.0))
                .when(can_pause, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-pause-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("暂停")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.pause_transfer(transfer_id, cx);
                            })),
                    )
                })
                .when(can_resume, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-resume-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("继续")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.resume_transfer(transfer_id, cx);
                            })),
                    )
                })
                .when(can_cancel && !confirming_cancel, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-cancel-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("取消")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if needs_confirm {
                                    view.confirming_cancel_transfer = Some(transfer_id);
                                    cx.notify();
                                } else {
                                    view.cancel_transfer(transfer_id, cx);
                                }
                            })),
                    )
                })
                .when(can_cancel && confirming_cancel, |actions| {
                    actions
                        .child(
                            Button::new(SharedString::from(format!(
                                "ft-row-cancel-keep-{transfer_id}"
                            )))
                            .ghost()
                            .xsmall()
                            .label("返回")
                            .on_click(cx.listener(
                                |view, _, _, cx| {
                                    view.confirming_cancel_transfer = None;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "ft-row-cancel-confirm-{transfer_id}"
                            )))
                            .danger()
                            .xsmall()
                            .label("确认")
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    view.cancel_transfer(transfer_id, cx);
                                },
                            )),
                        )
                })
                .when(can_retry, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-retry-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label("重试")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.retry_transfer(transfer_id, cx);
                            })),
                    )
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{format_display_transfer_path, is_internal_transfer_marker};

    #[test]
    fn formats_internal_drop_and_incoming_markers() {
        assert!(is_internal_transfer_marker("/@drop/0/32604/15659"));
        assert!(is_internal_transfer_marker("/incoming/"));
        assert!(!is_internal_transfer_marker(
            "C:\\Users\\demo\\Desktop\\a.zip"
        ));

        assert_eq!(
            format_display_transfer_path("/@drop/0/32604/15659"),
            "远端落点目录（对端未回传路径）"
        );
        assert_eq!(
            format_display_transfer_path("/@drop/0/32604/15659/@rel/a/b"),
            "远端落点目录/a/b（对端未回传路径）"
        );
        assert_eq!(
            format_display_transfer_path("/incoming/"),
            "远端默认下载目录"
        );
        assert_eq!(
            format_display_transfer_path("/incoming"),
            "远端默认下载目录"
        );
        assert_eq!(
            format_display_transfer_path("/incoming/@rel/sub/dir"),
            "远端默认下载目录/sub/dir"
        );
        assert_eq!(
            format_display_transfer_path("C:\\Users\\demo\\Desktop"),
            "C:\\Users\\demo\\Desktop"
        );
        assert_eq!(
            format_display_transfer_path(r"\\?\C:\Users\demo\Desktop\a.exe"),
            r"C:\Users\demo\Desktop\a.exe"
        );
        assert_eq!(
            format_display_transfer_path(r"\\?\UNC\server\share\a.exe"),
            r"\\server\share\a.exe"
        );
    }
}
