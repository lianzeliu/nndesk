//! 主控制台发起远程桌面会话、持久化终端窗口、独立双栏文件传输窗口及右侧传输抽屉的调度子模块。
//!
//! 拆离自 `console/actions.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::Context;
use nndesk_domain::{AccessMode, DeviceId, StreamProfile};

use crate::{
    bridge::SessionLaunchRequest,
    console::{MainConsoleView, NoticeKind},
};

impl MainConsoleView {
    /// 按设备与指定模式/画质发起远程桌面连接，内置短冷却防双击重入避免重复拉起双会话窗。
    pub(crate) fn launch_device_session(
        &mut self,
        device_id: DeviceId,
        access_mode: AccessMode,
        profile: StreamProfile,
        preferred_display_id: Option<u16>,
        cx: &mut Context<Self>,
    ) {
        if self.session_launching_for == Some(device_id) {
            return;
        }
        let Some(device) = self
            .devices
            .iter()
            .find(|item| item.id == device_id)
            .cloned()
        else {
            self.show_notice(NoticeKind::Error, "未找到目标设备", cx);
            return;
        };
        self.session_launching_for = Some(device_id);
        let req = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode,
            profile,
            preferred_display_id,
        };
        let device_name = device.name.clone();
        // 「其他设备」的 alias 设备重连时桥接内要先向服务端重新解析并回写本地库，
        // 是同步等待网络/磁盘的调用，必须整段放后台执行器，否则被 GPUI 主线程
        // I/O 安全拦截；普通设备走同一路径只是多一次线程投递。
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let bridge_for_open = Arc::clone(&bridge);
            let result = cx
                .background_executor()
                .spawn(async move { bridge_for_open.open_session(req) })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(()) => {
                    let count = view.bridge.active_session_count(&device_id);
                    view.active_session_counts.insert(device_id, count);
                    let mode_text = match access_mode {
                        AccessMode::FullControl => "远控会话",
                        AccessMode::ViewOnly => "观看模式会话",
                    };
                    view.show_notice(
                        NoticeKind::Success,
                        format!("正在打开 {} 的{}", device_name, mode_text),
                        cx,
                    );
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(600))
                            .await;
                        let _ = this.update(cx, |view, cx| {
                            if view.session_launching_for == Some(device_id) {
                                view.session_launching_for = None;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
                Err(err) => {
                    view.session_launching_for = None;
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            });
        })
        .detach();
    }

    /// 在后台线程拉起指定设备的独立原生远程终端窗口（未建链时自动按需建立轻量 Plane 0+3 会话，绝不阻塞 UI）。
    pub(crate) fn open_terminal_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.terminal_opening_for.is_some() {
            return;
        }
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.terminal_opening_for = Some(device_id);
        let target_name = self
            .devices
            .iter()
            .find(|d| d.id == device_id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "远端设备".to_owned());
        self.show_notice(
            NoticeKind::Info,
            format!("正在连接 {target_name} 的远程持久化终端…"),
            cx,
        );

        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.open_terminal(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.terminal_opening_for = None;
                match result {
                    Ok(()) => view.show_notice(
                        NoticeKind::Success,
                        format!("已打开 {target_name} 的远程终端窗口"),
                        cx,
                    ),
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            });
        })
        .detach();
    }

    /// 优先异步拉起独立双栏文件传输窗口（防重入）；仅当桥接层尚未接入独立窗口时回退到右侧文件传输抽屉。
    pub(crate) fn open_file_transfer_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.file_transfer_opening_for.is_some() {
            return;
        }
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.file_transfer_opening_for = Some(device_id);
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.open_file_transfer_window(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.file_transfer_opening_for = None;
                match result {
                    Ok(()) => cx.notify(),
                    Err(err) if err.contains("尚未接入独立文件传输窗口") => {
                        view.open_file_drawer(device_id, cx);
                    }
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            });
        })
        .detach();
    }

    /// 打开指定设备对应的右侧文件传输抽屉并启动进度刷新轮询。
    pub(crate) fn open_file_drawer(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.open_file_drawer_for(Some(device_id), cx);
    }

    /// 供组合根或控制台内打开文件传输抽屉，可选指定目标设备并在打开期间刷新流式进度。
    pub fn open_file_drawer_for(&mut self, device_id: Option<DeviceId>, cx: &mut Context<Self>) {
        let resolved = device_id
            .or_else(|| self.selected_device().map(|device| device.id))
            .or_else(|| self.devices.first().map(|device| device.id));
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.confirming_cancel_transfer = None;
        self.file_drawer_device_id = resolved;
        let was_open = self.file_drawer_open;
        self.file_drawer_open = true;
        self.pending_root_focus = true;
        self.transfers = self.bridge.transfers();
        if !was_open {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(450))
                        .await;
                    let keep_polling = this
                        .update(cx, |view, cx| {
                            if !view.file_drawer_open {
                                return false;
                            }
                            let next = view.bridge.transfers();
                            if next != view.transfers {
                                view.transfers = next;
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !keep_polling {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// 关闭文件传输抽屉并将键盘焦点安全交还控制台根节点。
    pub(crate) fn close_file_drawer(&mut self, cx: &mut Context<Self>) {
        self.file_drawer_open = false;
        self.confirming_cancel_transfer = None;
        self.pending_root_focus = true;
        cx.notify();
    }
}
