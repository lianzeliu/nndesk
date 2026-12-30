//! 无头被控端已授权 Plane 0 控制消息副作用分派器（`session_control` 子模块）。
//!
//! 拆离自 `session_control.rs` 以与桌面被控端 `host_control_dispatch.rs` 架构对称，并保持单文件 `<500` 行。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    ControlMessage, HostMediaProfileTransaction, ports::transport::PeerTransport,
};
use nndesk_domain::AccessMode;
use nndesk_protocol::SystemControlKind;

use super::{ControlContext, enqueue_system_control_ack, guard_ops::HostLatestClipboardWriter};
use crate::{
    host_ext_handlers::spawn_mobile_viewport_fit_op,
    session_control_os::{
        spawn_bounded_system_ack_op, spawn_list_display_modes_op, spawn_lock_remote_input_op,
        spawn_privacy_mode_op, spawn_privacy_screen_op, spawn_set_display_mode_op,
        spawn_set_display_scale_op, spawn_tracked_lock_remote_input_op,
        spawn_tracked_privacy_mode_op,
    },
    session_media_reconfig::{
        spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op, spawn_mic_passthrough_op,
        spawn_rebind_virtual_mic_op, spawn_subscribe_display_op, spawn_unsubscribe_display_op,
        spawn_voice_intercom_op,
    },
    shared_peer::SharedPeerTransport,
};

/// 显式主屏切屏在持有 `runner_op_lock` 下的最小执行依赖包，供控制面与回归测试复用同一套生产锁序。
pub(crate) struct ExplicitSwitchArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a nndesk_application::HostSessionOrchestrator,
    pub(crate) session_id: nndesk_domain::SessionId,
    pub(crate) subordinate_runners: &'a crate::session_pumps::subordinate::SubordinateDisplayMap,
    pub(crate) media_runner: &'a std::sync::Mutex<Option<nndesk_media::HostMediaRunner>>,
    pub(crate) capture_backend: &'static str,
    pub(crate) webrtc_slot: &'a crate::host_ext_handlers::WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<nndesk_transport::IrohPeerTransport>,
}

/// 评估无头被控端 `RequestInputElevation` 请求的真实受理结果与面向用户的中文说明。
///
/// 设计原因：仅当会话为 `FullControl`、当前平台为 Windows 且进程实际具备 `SYSTEM` 或 `uiAccess=true`
/// 权限时才返回 `accepted = true`；其余场景必须如实拒绝并给出可执行的恢复指引，
/// 杜绝无头用户态进程虚报高权限后误清 UIPI 阻断跟踪器。
pub fn evaluate_headless_input_elevation_request(
    granted_mode: AccessMode,
    is_windows: bool,
    has_elevated_input_privilege: bool,
) -> (bool, &'static str) {
    if granted_mode != AccessMode::FullControl {
        return (false, "观看模式会话禁止请求启用被控端高权限系统服务");
    }
    if !is_windows {
        return (
            false,
            "被控端当前非 Windows 平台，暂不支持启用 Windows 高权限系统服务",
        );
    }
    if has_elevated_input_privilege {
        return (true, "被控端已运行于系统服务高权限模式");
    }
    (
        false,
        "当前无头被控端未运行于高权限系统服务模式（缺少 SYSTEM / uiAccess 权限），请以管理员身份安装并启动 NNDeskHostService 系统服务后重连",
    )
}

/// 在持有 `runner_op_lock` 下执行显式主屏切屏：先按 `(display_id, expected_revision)` 复核编排器逻辑目标，
/// 防止排队等待锁期间已被新目标（含 `1 → 2 → 1` 同 ID 回切）取代的旧请求发起多余物理切屏、
/// 误清更新请求的 pending 围栏或回滚新目标；随后消费真实确认的 `actual_display_id` 原子提交并推送权威 `NegotiateStream`。
pub(crate) async fn run_locked_explicit_display_switch(
    args: ExplicitSwitchArgs<'_>,
    display_id: u16,
    expected_revision: u64,
) {
    let _runner_guard = args.runner_op_lock.lock().await;
    if args
        .orchestrator
        .session_negotiated_if_explicit_display_selection(
            args.session_id,
            display_id,
            expected_revision,
        )
        .is_none()
    {
        tracing::debug!(
            session_id = %args.session_id,
            display_id,
            expected_revision,
            "显式切屏获得 runner_op_lock 前已被更新目标取代或会话已结束，跳过物理切屏"
        );
        return;
    }
    args.subordinate_runners
        .unsubscribe_display(display_id)
        .await;
    // 退订副屏的异步关闭窗口内可能已被更新切屏目标取代或会话结束，必须二次复核后再发起物理切屏。
    if args
        .orchestrator
        .session_negotiated_if_explicit_display_selection(
            args.session_id,
            display_id,
            expected_revision,
        )
        .is_none()
    {
        tracing::debug!(
            session_id = %args.session_id,
            display_id,
            expected_revision,
            "显式切屏退订副屏后已被更新目标取代或会话已结束，跳过物理切屏"
        );
        return;
    }
    match args
        .subordinate_runners
        .confirm_primary_display_switch(display_id, args.capture_backend)
        .await
    {
        Ok(actual_display_id) => {
            if let Some(latest_neg) = args
                .orchestrator
                .confirm_explicit_display_switch_if_matches(
                    args.session_id,
                    display_id,
                    expected_revision,
                    actual_display_id,
                )
            {
                let msg = ControlMessage::NegotiateStream(latest_neg);
                let _ = args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &msg)
                    .await;
            }
        }
        Err(err) => {
            let actual_id = args
                .media_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map(|runner| runner.active_display_id());
            if actual_id.is_none() {
                // 物理运行器在切屏失败结算前已消失，仅当逻辑目标与修订号仍为本次请求时清理排队标记。
                args.orchestrator
                    .clear_pending_explicit_display_selection_if_revision(
                        args.session_id,
                        display_id,
                        expected_revision,
                    );
            }
            if let Some(actual_display_id) = actual_id
                && let Some(restored_neg) = args
                    .orchestrator
                    .reconcile_explicit_display_switch_if_matches(
                        args.session_id,
                        display_id,
                        expected_revision,
                        actual_display_id,
                    )
            {
                if let Some(latest_neg) = args
                    .orchestrator
                    .session_negotiated_if_explicit_display_selection(
                        args.session_id,
                        restored_neg.display_id,
                        expected_revision,
                    )
                {
                    let msg = ControlMessage::NegotiateStream(latest_neg);
                    let _ = args
                        .webrtc_slot
                        .send_control_prefer_p2p(args.peer, &msg)
                        .await;
                }
                tracing::warn!(%err, display_id, expected_revision, actual_display_id, "确认主屏切屏失败，已回退逻辑目标至实际采集屏");
            } else {
                tracing::warn!(%err, display_id, expected_revision, actual_id = ?actual_id, "确认主屏切屏失败，跳过回退（可能已被更新切屏取代或无活跃运行器）");
            }
        }
    }
}

/// 执行经 `HostSessionOrchestrator` 鉴权通过后的宿主机媒体、剪贴板、系统控制与拓扑副作用。
pub(super) fn dispatch_authorized_control_side_effects(
    ctx: &Arc<ControlContext>,
    clip_writer: Option<&HostLatestClipboardWriter>,
    msg: ControlMessage,
    media_profile_transaction: Option<HostMediaProfileTransaction>,
    explicit_display_switch_revision: Option<u64>,
) {
    if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = &msg {
        ctx.subordinate_runners
            .handle_peer_capabilities(*feature_bits);
    }
    if ctx.peer.route_p2p_control(&msg) {
        return;
    }
    match msg {
        ControlMessage::RequestIdr { display_id, .. } => {
            let hit_sub = ctx.subordinate_runners.request_idr_for(display_id);
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            if (!hit_sub || active_id == Some(display_id))
                && let Some(runner) = ctx
                    .media_runner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        }
        ControlMessage::UpdateProfile(_) if !ctx.video_free => {
            let Some(tx) = media_profile_transaction else {
                tracing::error!(session_id = %ctx.session_id, "Profile 更新缺少原子事务");
                return;
            };
            spawn_hot_profile_update_op(Arc::clone(ctx), tx);
        }
        ControlMessage::SwitchDisplay { display_id } if !ctx.video_free => {
            let Some(expected_revision) = explicit_display_switch_revision else {
                tracing::error!(session_id = %ctx.session_id, display_id, "SwitchDisplay 缺少显式切屏修订号");
                return;
            };
            let c_switch = Arc::clone(ctx);
            tokio::spawn(async move {
                run_locked_explicit_display_switch(
                    ExplicitSwitchArgs {
                        runner_op_lock: &c_switch.runner_op_lock,
                        orchestrator: &c_switch.orchestrator,
                        session_id: c_switch.session_id,
                        subordinate_runners: &c_switch.subordinate_runners,
                        media_runner: &c_switch.media_runner,
                        capture_backend: c_switch.capture_backend,
                        webrtc_slot: &c_switch.webrtc_slot,
                        peer: &c_switch.peer,
                    },
                    display_id,
                    expected_revision,
                )
                .await;
            });
        }
        ControlMessage::SubscribeDisplay {
            display_id,
            profile,
        } if !ctx.video_free => {
            spawn_subscribe_display_op(Arc::clone(ctx), display_id, profile);
        }
        ControlMessage::UnsubscribeDisplay { display_id } => {
            spawn_unsubscribe_display_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect,
        } if ctx.granted_mode == AccessMode::FullControl => {
            ctx.control_state
                .restore_host_audio_on_disconnect
                .store(restore_on_disconnect, Ordering::SeqCst);
        }
        ControlMessage::SelectAudioOutputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id;
            ctx.audio_notify.notify_waiters();
        }
        ControlMessage::SelectAudioInputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_input_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id.clone();
            if ctx.mic_passthrough_enabled.load(Ordering::SeqCst)
                && !ctx.voice_intercom_enabled.load(Ordering::SeqCst)
            {
                spawn_rebind_virtual_mic_op(Arc::clone(ctx), device_id);
            }
        }
        ControlMessage::SetHardwareCodec { enabled } if !ctx.video_free => {
            spawn_hardware_codec_toggle_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetMicPassthrough { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_mic_passthrough_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetVoiceIntercom { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_voice_intercom_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::ClipboardUpdate(payload)
            if ctx.granted_mode == AccessMode::FullControl
                && ctx.clipboard_sync_enabled.load(Ordering::SeqCst)
                && ctx.orchestrator.owns_clipboard_sync(ctx.session_id) =>
        {
            ctx.vclip_mount.withdraw();
            // 远端覆写了本机剪贴板：作废旧出站摘要，使本地重新复制回原内容能再次发送。
            ctx.clipboard_outbound.invalidate();
            if let Some(writer) = clip_writer {
                writer.submit(payload);
            }
        }
        ControlMessage::ClipboardVirtualFilesOffer {
            offer_id,
            withdrawn,
            entries,
            ..
        } if ctx.granted_mode == AccessMode::FullControl
            && ctx.clipboard_sync_enabled.load(Ordering::SeqCst)
            && ctx.orchestrator.owns_clipboard_sync(ctx.session_id)
            && ctx
                .orchestrator
                .peer_capabilities_ext(ctx.session_id)
                .is_some_and(|caps| {
                    caps.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE)
                }) =>
        {
            if withdrawn || entries.is_empty() {
                ctx.vclip_mount.withdraw();
            } else {
                let transport: Arc<dyn PeerTransport> =
                    Arc::new(SharedPeerTransport::new(Arc::clone(&ctx.peer)));
                ctx.vclip_mount.mount_tree_offer(
                    &tokio::runtime::Handle::current(),
                    transport,
                    offer_id,
                    entries,
                );
            }
        }
        ControlMessage::PowerAction(action) if ctx.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PowerAction(action),
                "执行远端电源或安全控制动作",
                |_| {},
                move || control.execute_power_action(action),
            );
        }
        ControlMessage::LockRemoteInput { locked }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_lock_remote_input_op(Arc::clone(ctx), locked);
        }
        ControlMessage::PrivacyScreen { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_privacy_screen_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetPrivacyMode { mode } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_privacy_mode_op(Arc::clone(ctx), mode);
        }
        ControlMessage::TrackedSetPrivacyMode { mode, request_seq }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_tracked_privacy_mode_op(Arc::clone(ctx), mode, request_seq);
        }
        ControlMessage::TrackedLockRemoteInput {
            locked,
            request_seq,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_tracked_lock_remote_input_op(Arc::clone(ctx), locked, request_seq);
        }
        ControlMessage::SystemControlAckTracked { .. } => {}
        ControlMessage::MuteHostAudio { muted } if ctx.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&ctx.system_control);
            let state = Arc::clone(&ctx.control_state);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "切换被控端物理扬声器静音",
                move |state| {
                    state.host_audio_muted.store(muted, Ordering::SeqCst);
                },
                move || state.run_host_mute_operation(control.as_ref(), muted),
            );
        }
        ControlMessage::ListDisplayModes { display_id } => {
            spawn_list_display_modes_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetDisplayMode {
            display_id,
            width,
            height,
            refresh_hz,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_mode_op(Arc::clone(ctx), display_id, width, height, refresh_hz);
        }
        ControlMessage::SetDisplayScale {
            display_id,
            scale_percent,
        }
        | ControlMessage::SetDisplayDpiScale {
            display_id,
            scale_percent,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_scale_op(Arc::clone(ctx), display_id, scale_percent);
        }
        ControlMessage::PeerCapabilitiesExt { .. }
            if ctx.video_free && !ctx.ext_replied.swap(true, Ordering::AcqRel) =>
        {
            let peer = Arc::clone(&ctx.peer);
            let slot = ctx.webrtc_slot.clone();
            let reply = crate::host_net_diag::build_host_peer_capabilities_ext(
                ctx.active_hw_encode.load(Ordering::Relaxed),
                ctx.capture_backend,
            );
            tokio::spawn(async move {
                let _ = slot.send_control_prefer_p2p(&peer, &reply).await;
            });
        }
        ControlMessage::MobileViewportFitRequest { .. }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            if let Some(params) = nndesk_protocol::MobileViewportFitParams::from_message(&msg) {
                spawn_mobile_viewport_fit_op(
                    Arc::clone(&ctx.peer),
                    ctx.webrtc_slot.clone(),
                    Arc::clone(&ctx.system_control),
                    Arc::clone(&ctx.control_state.viewport_fit_touched),
                    params,
                    ctx.cancel.clone(),
                );
            }
        }
        ControlMessage::WebRtcSignal { kind, payload, .. } => {
            ctx.webrtc_slot
                .handle_signal(kind, payload, Arc::clone(&ctx.peer));
        }
        ControlMessage::RequestInputElevation => {
            let (accepted, detail) = evaluate_headless_input_elevation_request(
                ctx.granted_mode,
                cfg!(windows),
                ctx.deps.has_elevated_input_privilege,
            );
            if accepted {
                ctx.input_uipi_blocked.force_clear();
            }
            enqueue_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::EnableHostService,
                accepted,
                Some(detail.to_owned()),
            );
        }
        _ => {}
    }
}
