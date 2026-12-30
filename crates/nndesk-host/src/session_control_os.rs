//! 无头被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器。
//!
//! @author kongweiguang

#[path = "session_control_display_ops.rs"]
mod display_ops;
#[path = "session_control_topology.rs"]
mod topology;

pub(crate) use display_ops::{
    spawn_list_display_modes_op, spawn_set_display_mode_op, spawn_set_display_scale_op,
};

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
    SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandOutcome,
    compensate_privacy_mode_to_prior_mode, host::host_orchestrator::PendingDisplayAttach,
    register_security_command, run_security_command_with_cancel,
};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayMode};
use nndesk_protocol::SystemControlKind;
use tokio::sync::Mutex as AsyncMutex;
use tracing::warn;

use topology::{
    apply_runner_and_broadcast_topology, enumerate_displays_or_override, poll_dxgi_virtual_display,
    switch_runner_and_broadcast_topology, synthesize_virtual_display_list,
};

use crate::session_control::{
    ControlContext, SessionControlState, TrackedSystemAckRequest, restore_system_control_bounded,
    send_system_control_ack,
};

pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 虚拟显示器驱动创建/切换/卸载独立超时预算（20s），覆盖真实 Windows IddCx/CCD 热插拔与模式协商耗时。
pub const VIRTUAL_DISPLAY_OP_TIMEOUT: Duration = Duration::from_secs(20);

/// 在途标志 RAII 释放守卫：无论正常返回、超时交接后台 watcher 还是 panic，均可可靠复位标记。
struct InFlightFlagGuard(Arc<AtomicBool>);

impl Drop for InFlightFlagGuard {
    /// 释放会话级虚拟屏在途标记，允许后续操作继续进入。
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 在独立超时预算下执行虚拟屏阻塞操作，并用会话级 `in_flight` 守卫防止超时后反复堆积驱动线程。
///
/// 设计原因：Windows IddCx 驱动握手或 CCD 提交偶发超过 6s；直接放弃原任务并允许重试会造成阻塞线程雪崩。
/// 超时后保持 `in_flight = true` 并由后台 watcher 等待原阻塞线程结束（若为迟到成功的 attach 则同步触发回收），
/// 最终由 RAII 守卫自动复位标记使会话自愈。
pub async fn run_virtual_display_blocking_bounded<F, W, Fut>(
    op_label: &'static str,
    timeout: Duration,
    in_flight: Arc<AtomicBool>,
    orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    op: F,
    on_late_ok: Option<W>,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    W: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("上一次虚拟屏操作仍在执行中，请稍候重试".to_owned());
    }
    let guard = InFlightFlagGuard(in_flight);
    let mut handle = tokio::task::spawn_blocking(op);
    match tokio::time::timeout(timeout, &mut handle).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(err))) => Err(err.to_string()),
        Ok(Err(err)) => Err(format!("{op_label}任务执行异常：{err}")),
        Err(_) => {
            orchestrator
                .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
            tokio::spawn(async move {
                let _guard = guard;
                if let Ok(Ok(())) = handle.await
                    && let Some(cleanup) = on_late_ok
                {
                    cleanup().await;
                }
            });
            Err(format!("{op_label}执行超时（{}s）", timeout.as_secs()))
        }
    }
}

/// 物理屏分辨率超限且未启用虚拟屏驱动时返回给主控端的人性化中文引导（严禁裸露内部英文标识）。
pub(super) const PHYSICAL_DISPLAY_FALLBACK_USER_HINT: &str =
    "被控端物理屏不支持该分辨率，请在被控端「设置 → 驱动」启用虚拟屏驱动后使用超高分或窗口自适应";

/// 在阻塞线程池中有界执行同步 OS 操作。
pub(crate) async fn run_blocking_bounded<T, F>(op_label: &'static str, op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    match tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, tokio::task::spawn_blocking(op)).await {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(err.to_string()),
        Ok(Err(err)) => Err(format!("{op_label}任务执行异常：{err}")),
        Err(_) => Err(format!("{op_label}执行超时（6s）")),
    }
}

/// 在独立后台任务中有界执行单项宿主机 OS 控制动作并回发 `SystemControlAck`。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    on_success: M,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
{
    spawn_system_ack_op_inner(ctx, kind, None, op_label, on_success, op);
}

/// 安全命令元数据：合并目标、请求序号、标签、owner 及是否涉及受控显示拓扑变更围栏。
struct SecurityControlOpMeta {
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    owner: String,
    track_topology_transition: bool,
}

/// 隐私屏/物理输入锁专用安全命令执行器：凭证约束、超时撤销与迟到副作用补偿。
///
/// 设计原因：Windows 息屏防窥（`MonitorPowerOff`）会触发显示器上下电与身份重排，
/// 启用 `track_topology_transition` 时在命令执行及撤销补偿期间持有受控拓扑围栏，
/// 并在生效或撤销后登记待重置时间窗。
fn spawn_security_control_op<F, M, C>(
    ctx: Arc<ControlContext>,
    meta: SecurityControlOpMeta,
    on_success: M,
    op: F,
    compensate: C,
) where
    F: FnOnce(&nndesk_application::SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
    C: Fn(&nndesk_application::SecurityCommandTicket) -> Result<(), AppError>
        + Send
        + Sync
        + 'static,
{
    let SecurityControlOpMeta {
        kind,
        request_seq,
        op_label,
        owner,
        track_topology_transition,
    } = meta;
    let canonical_target = match kind {
        SystemControlKind::PrivacyScreen => SECURITY_RESOURCE_PRIVACY_SCREEN,
        SystemControlKind::LockRemoteInput => SECURITY_RESOURCE_INPUT_LOCK,
        _ => op_label,
    };
    let credential = register_security_command(&owner, canonical_target, OS_CONTROL_OP_TIMEOUT);
    let cancel_token = ctx.cancel.clone();
    let transition_guard =
        track_topology_transition.then(|| ctx.orchestrator.begin_controlled_topology_transition());
    tokio::spawn(async move {
        let outcome = run_security_command_with_cancel(
            credential,
            OS_CONTROL_OP_TIMEOUT,
            op,
            compensate,
            move || cancel_token.is_cancelled(),
        )
        .await;
        let (accepted, detail) = match outcome {
            SecurityCommandOutcome::Applied => {
                on_success(&ctx.control_state);
                if track_topology_transition {
                    ctx.orchestrator.mark_controlled_topology_reset_pending(
                        DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                    );
                }
                (true, None)
            }
            SecurityCommandOutcome::Failed(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                (false, Some(reason))
            }
            SecurityCommandOutcome::AbortedBeforeEffect => (
                false,
                Some(format!("{op_label}在产生系统副作用前已超时/撤销，未执行")),
            ),
            SecurityCommandOutcome::RevokedAfterEffect {
                op_error,
                compensation_error,
            } => {
                if ctx.cancel.is_cancelled() {
                    restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                        true,
                    )
                    .await;
                }
                if track_topology_transition {
                    ctx.orchestrator.mark_controlled_topology_reset_pending(
                        DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                    );
                }
                warn!(
                    session_id = %ctx.session_id,
                    action = ?kind,
                    op_error = op_error.as_deref().unwrap_or(""),
                    compensation_error = compensation_error.as_deref().unwrap_or(""),
                    "{op_label}调用后凭证已撤销，已触发补偿恢复"
                );
                let detail = match (op_error, compensation_error) {
                    (_, Some(comp)) => format!("安全命令已撤销，且补偿恢复失败：{comp}"),
                    (Some(op), None) => format!("安全命令已撤销且原操作失败：{op}"),
                    (None, None) => "安全命令已撤销，迟到副作用已补偿恢复".to_owned(),
                };
                (false, Some(detail))
            }
            SecurityCommandOutcome::TimedOut => {
                if track_topology_transition {
                    // 超时后台监听任务仍可能在阻塞调用结束后触发迟到生效与补偿，登记待重置窗以允许后续身份变化自愈。
                    ctx.orchestrator.mark_controlled_topology_reset_pending(
                        DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                    );
                }
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}执行超时，已撤销命令凭证");
                (
                    false,
                    Some(format!(
                        "{op_label}执行超时（6s），已撤销凭证并禁止迟到生效"
                    )),
                )
            }
        };
        drop(transition_guard);
        match request_seq {
            Some(seq) => {
                crate::session_control::send_system_control_ack_tracked(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    &ctx.system_control,
                    &ctx.proactive_push_mailbox,
                    &ctx.security_ack_tx_lock,
                    TrackedSystemAckRequest {
                        action: kind,
                        owner: Some(&owner),
                        request_seq: seq,
                        accepted,
                        detail,
                    },
                )
                .await;
            }
            None => {
                send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, accepted, detail).await;
            }
        }
    });
}

/// 统一系统控制回执任务：旧消息维持无序号回执，带序号请求回传账本真实状态。
fn spawn_system_ack_op_inner<F, M>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    on_success: M,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.control_state);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                        true,
                    )
                    .await;
                    return;
                }
                match request_seq {
                    Some(seq) => {
                        crate::session_control::send_system_control_ack_tracked(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action: kind,
                                owner: None,
                                request_seq: seq,
                                accepted: true,
                                detail: None,
                            },
                        )
                        .await;
                    }
                    None => {
                        send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, true, None)
                            .await;
                    }
                }
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                match request_seq {
                    Some(seq) => {
                        crate::session_control::send_system_control_ack_tracked(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action: kind,
                                owner: None,
                                request_seq: seq,
                                accepted: false,
                                detail: Some(reason),
                            },
                        )
                        .await;
                    }
                    None => {
                        send_system_control_ack(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            kind,
                            false,
                            Some(reason),
                        )
                        .await;
                    }
                }
            }
        }
    });
}

/// 旧版布尔开关独立保留 `set_privacy_screen` 语义与独立凭证生命周期。
/// 补偿按切换前 `prior_mode` 回退：仅原模式为 Off 时关闭，已有 Active 幕布二次切换时恢复原模式而非全局 Off。
pub(crate) fn spawn_privacy_screen_op(ctx: Arc<ControlContext>, enabled: bool) {
    let control = Arc::clone(&ctx.system_control);
    let compensate_control = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: None,
            op_label: "开关远端防窥黑屏",
            owner,
            track_topology_transition: cfg!(windows)
                && prior_mode == PrivacyScreenMode::MonitorPowerOff,
        },
        move |state| state.privacy_screen_active.store(enabled, Ordering::SeqCst),
        move |ticket| control.set_privacy_screen_with_ticket(enabled, ticket),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_control.as_ref(), prior_mode, ticket)
        },
    );
}

/// 精细防窥模式切换：迟到补偿按 `prior_mode` 回退，绝不盲目全局 Off 误关原有 Active 幕布。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlContext>, mode: PrivacyScreenMode) {
    let target_active = mode != PrivacyScreenMode::Off;
    let control = Arc::clone(&ctx.system_control);
    let compensate_control = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: None,
            op_label: "切换远端防窥模式",
            owner,
            track_topology_transition: cfg!(windows)
                && (prior_mode == PrivacyScreenMode::MonitorPowerOff
                    || mode == PrivacyScreenMode::MonitorPowerOff),
        },
        move |state| {
            state
                .privacy_screen_active
                .store(target_active, Ordering::SeqCst);
        },
        move |ticket| control.set_privacy_mode_with_ticket(mode, ticket),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_control.as_ref(), prior_mode, ticket)
        },
    );
}

/// 带请求序号的精细防窥模式控制，回执携带真实生效模式供主控端对账。
/// 补偿同样按 `prior_mode` 回退，二次切换超时不得误关原幕布。
pub(crate) fn spawn_tracked_privacy_mode_op(
    ctx: Arc<ControlContext>,
    mode: PrivacyScreenMode,
    request_seq: u64,
) {
    let target_active = mode != PrivacyScreenMode::Off;
    let control = Arc::clone(&ctx.system_control);
    let compensate_control = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: Some(request_seq),
            op_label: "切换远端防窥模式",
            owner,
            track_topology_transition: cfg!(windows)
                && (prior_mode == PrivacyScreenMode::MonitorPowerOff
                    || mode == PrivacyScreenMode::MonitorPowerOff),
        },
        move |state| {
            state
                .privacy_screen_active
                .store(target_active, Ordering::SeqCst);
        },
        move |ticket| control.set_privacy_mode_with_ticket(mode, ticket),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_control.as_ref(), prior_mode, ticket)
        },
    );
}

/// 旧版物理键鼠锁定请求（独立凭证与 owner 隔离）。
pub(crate) fn spawn_lock_remote_input_op(ctx: Arc<ControlContext>, locked: bool) {
    let control = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_control = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: None,
            op_label: "切换远端物理键鼠锁定状态",
            owner,
            track_topology_transition: false,
        },
        move |state| state.input_locked_active.store(locked, Ordering::SeqCst),
        move |ticket| control.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |ticket| {
            comp_control.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}

/// 带请求序号的物理键鼠锁定请求（独立凭证与 owner 隔离）。
pub(crate) fn spawn_tracked_lock_remote_input_op(
    ctx: Arc<ControlContext>,
    locked: bool,
    request_seq: u64,
) {
    let control = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_control = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: Some(request_seq),
            op_label: "切换远端物理键鼠锁定状态",
            owner,
            track_topology_transition: false,
        },
        move |state| state.input_locked_active.store(locked, Ordering::SeqCst),
        move |ticket| control.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |ticket| {
            comp_control.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}

pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_attach_virtual_display_task(
        ctx,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

pub(crate) fn spawn_attach_virtual_display_op(
    ctx: Arc<ControlContext>,
    slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u32,
    mode: VirtualDisplayMode,
) {
    run_attach_virtual_display_task(
        ctx,
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        },
    );
}

/// 在阻塞线程池中有界执行虚拟显示器控制消息，绝不持有 `input_injector` 锁。
async fn handle_virtual_display_blocking(
    ctx: &Arc<ControlContext>,
    op_label: &'static str,
    msg: ControlMessage,
    late_attach_rollback: Option<PendingDisplayAttach>,
) -> Result<(), String> {
    let orch = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let in_flight = Arc::clone(&ctx.virtual_display_op_in_flight);
    let orch_for_op = Arc::clone(&orch);
    let on_late_ok = late_attach_rollback.map(|mut attempt| {
        let orch_for_rb = Arc::clone(&orch);
        move || async move {
            let _ = tokio::task::spawn_blocking(move || {
                attempt.observe_attached(&orch_for_rb, sid);
                let _ = attempt.rollback(&orch_for_rb, sid);
            })
            .await;
        }
    });
    run_virtual_display_blocking_bounded(
        op_label,
        VIRTUAL_DISPLAY_OP_TIMEOUT,
        in_flight,
        orch,
        move || orch_for_op.handle_virtual_display_control(sid, &msg),
        on_late_ok,
    )
    .await
}

/// 驱动只激活一次。若异步轮询被更新抢先提交，仅对同一槽位和令牌重新枚举，最终只回执一次。
///
/// 设计原因与约束：供显式虚拟屏请求与 `SetDisplayMode` 超物理屏上限自动回退超级屏复用，调用方必须已持有 `display_op_lock`；
/// 最终未被系统确认时按挂载前快照定向回收本次新增句柄，避免驱动已建屏却持续探测不到目标时累积占槽。
pub(super) async fn attach_virtual_display_locked(
    ctx: &Arc<ControlContext>,
    req_msg: ControlMessage,
    ack_kind: SystemControlKind,
) -> Result<(), String> {
    let (width, height, refresh_hz, make_primary) = match &req_msg {
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        } => (*width, *height, *refresh_hz, *make_primary),
        ControlMessage::AttachVirtualDisplay {
            width,
            height,
            refresh_hz,
            mode,
            ..
        } => (
            *width,
            *height,
            u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60),
            *mode == VirtualDisplayMode::SuperScreenExclusive,
        ),
        _ => (1920, 1080, 60, false),
    };
    let prev_names: HashSet<String> = ctx
        .orchestrator
        .displays()
        .into_iter()
        .map(|d| d.name)
        .collect();
    // 本次尝试的确认状态：提交成功后即使后续缺屏/送达失败也不再允许回滚。
    // 全生命周期持有受控显示拓扑围栏，防止并发漂移提交污染代际与注入器设备身份表。
    let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
    let mut attempt = PendingDisplayAttach::begin(&ctx.orchestrator, ctx.session_id);

    handle_virtual_display_blocking(ctx, "激活虚拟显示器", req_msg, Some(attempt.clone())).await?;
    attempt.observe_attached(&ctx.orchestrator, ctx.session_id);
    if ctx.cancel.is_cancelled() {
        ctx.orchestrator
            .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
        return Ok(());
    }

    let expected_mode = attempt
        .is_in_place_resize()
        .then_some((width, height, refresh_hz));

    let sid = ctx.session_id;
    let Some((mut base_gen, mut handle)) = ctx.orchestrator.active_display_attachment(sid) else {
        rollback_attach_attempt(ctx, &attempt).await;
        return Err("未找到当前会话的虚拟屏".into());
    };
    for _ in 0..2 {
        let handle_display_id = handle.display_id;
        let expected_device_name = handle.device_name();
        let observed = match &ctx.deps.displays_override {
            Some(base_displays) => {
                let mut list = synthesize_virtual_display_list(
                    base_displays,
                    handle_display_id,
                    width,
                    height,
                    refresh_hz,
                    make_primary,
                );
                if let Some(name) = expected_device_name
                    && let Some(display) = list.last_mut()
                {
                    display.name = name.to_owned();
                }
                Some((handle_display_id, list))
            }
            None => {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {
                        ctx.orchestrator.mark_controlled_topology_reset_pending(
                            DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                        );
                        return Ok(());
                    }
                    observed = poll_dxgi_virtual_display(&prev_names, expected_device_name, expected_mode) => observed,
                }
            }
        };

        if let Some((real_dxgi_id, refreshed)) = observed {
            let outcome = apply_runner_and_broadcast_topology(
                ctx,
                base_gen,
                ack_kind,
                refreshed,
                Some((&handle, real_dxgi_id)),
            )
            .await;
            // 提交即确认身份：后半程（切屏/发送）失败不得让回滚拆掉已确认设备。
            attempt.observe_commit(outcome.committed);
            if outcome.delivered {
                send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, ack_kind, true, None).await;
                return Ok(());
            }
        }
        if ctx.cancel.is_cancelled() || !ctx.orchestrator.is_session_active(sid) {
            ctx.orchestrator
                .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
            return Ok(());
        }
        let Some((generation, current)) = ctx.orchestrator.active_display_attachment(sid) else {
            break;
        };
        if current.slot != handle.slot
            || current.token != handle.token
            || current.mode != handle.mode
        {
            break;
        }
        base_gen = generation;
        handle = current;
    }
    rollback_attach_attempt(ctx, &attempt).await;
    Err("虚拟屏尚未完成同步，请刷新显示器列表".into())
}

/// 挂载最终未被系统确认时，按本次新增句柄定向回收并交还原主流；已确认的尝试直接跳过。
///
/// 设计原因：驱动已建屏但枚举始终看不到目标时，临时号会持续占着会话主流与槽位，客户端重试会累积占槽。
/// 回收只覆盖“挂载前快照之外新增且仍未进入拓扑”的唯一屏幕，已确认设备（含被重排编号）、后来选中的屏、
/// 被替换句柄与其他会话均不受影响；驱动卸载失败只记录告警并保留句柄，作为还原/断线清理的重试依据。
async fn rollback_attach_attempt(ctx: &Arc<ControlContext>, attempt: &PendingDisplayAttach) {
    let attempt = attempt.clone();
    let orchestrator = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let result = run_blocking_bounded("回收未确认虚拟屏", move || {
        attempt.rollback(&orchestrator, sid)
    })
    .await;
    if let Err(error) = result {
        warn!(
            session_id = %sid,
            "未确认虚拟屏定向回收失败，已保留句柄等待还原重试：{error}"
        );
    }
}

fn run_attach_virtual_display_task(ctx: Arc<ControlContext>, req_msg: ControlMessage) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        if let Err(reason) =
            attach_virtual_display_locked(&ctx, req_msg, SystemControlKind::VirtualDisplay).await
        {
            warn!(session_id = %ctx.session_id, "激活虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
        }
    });
}

/// 关屏操作本身会推进代际，必须在卸载完成之后、枚举开始之前取得基线。
pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        if let Err(reason) = handle_virtual_display_blocking(
            &ctx,
            "卸载虚拟显示器",
            ControlMessage::DetachVirtualDisplay { display_id },
            None,
        )
        .await
        {
            let kind = SystemControlKind::DetachVirtualDisplay;
            send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, false, Some(reason)).await;
            return;
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_or_override(&ctx).await;
        switch_runner_and_broadcast_topology(
            &ctx,
            base_gen,
            refreshed,
            SystemControlKind::DetachVirtualDisplay,
        )
        .await;
    });
}

/// 还原后才建立枚举基线，部分成功只更新有效拓扑，保留原操作的失败回执。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
        ctx.subordinate_runners
            .shutdown_all(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let virtual_res = handle_virtual_display_blocking(
            &ctx,
            "还原虚拟显示器",
            ControlMessage::RestoreDisplays,
            None,
        )
        .await;

        let control = Arc::clone(&ctx.system_control);
        let mode_res = run_blocking_bounded("还原物理分辨率与缩放设置", move || {
            control.restore_display_settings()
        })
        .await;

        let mut errors = Vec::new();
        if let Err(reason) = virtual_res {
            errors.push(reason);
        }
        if let Err(reason) = mode_res {
            errors.push(reason);
        } else {
            ctx.control_state
                .display_mode_modified
                .store(false, Ordering::SeqCst);
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_or_override(&ctx).await;
        if errors.is_empty() {
            switch_runner_and_broadcast_topology(
                &ctx,
                base_gen,
                refreshed,
                SystemControlKind::RestoreDisplays,
            )
            .await;
            return;
        }
        if errors.len() < 2 {
            apply_runner_and_broadcast_topology(
                &ctx,
                base_gen,
                SystemControlKind::RestoreDisplays,
                refreshed,
                None,
            )
            .await;
        }
        send_system_control_ack(
            &ctx.peer,
            &ctx.webrtc_slot,
            SystemControlKind::RestoreDisplays,
            false,
            Some(errors.join("；")),
        )
        .await;
    });
}

pub(crate) fn new_async_op_lock() -> AsyncMutex<()> {
    AsyncMutex::new(())
}
