//! 被控端已建链会话可靠控制消息路由：执行 `FullControl` 权限门禁、跨会话槽位归属校验的多槽位虚拟屏挂载/拔除与单连接多屏订阅。
//!
//! @author kongweiguang

use nndesk_domain::{AccessMode, SessionId, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{
    CodecCapabilities, ControlMessage, DisplayDescriptor, KeyState, PeerCapabilitiesExtInfo,
    StreamNegotiation,
};

use nndesk_protocol::ReliableInputEvent;

use crate::{
    error::AppError,
    host::{
        auth::{
            apply_software_codec_clamp, fit_dimensions_within_caps, negotiate_stream_for_display,
        },
        display_slots::AUTO_VIRTUAL_DISPLAY_SLOT,
        host_orchestrator::{
            ActiveHostSession, CommittedHostMediaProfile, EffectiveStreamConstraint,
            HostInternalState, HostMediaProfileTransaction, HostSessionOrchestrator,
        },
        slot_ownership::{
            purge_detached_virtual_displays, resolve_detached_display_ids_in_topology,
        },
    },
    ports::media::{InputInjector, VirtualDisplayHandle, VirtualDisplaySpec},
};

/// 虚拟屏挂载三阶段请求参数包，避免多参数签名触发 clippy 警告。
struct VirtualDisplayAttachRequest<'a> {
    session_id: SessionId,
    message: &'a ControlMessage,
    requested_slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u16,
    mode: VirtualDisplayMode,
    make_primary: bool,
    permission_label: &'static str,
}

/// 读取最后成功提交的媒体配置及当前候选 revision fence，二者故意独立，避免候选B污染已提交A。
fn committed_media_snapshot(entry: &ActiveHostSession) -> CommittedHostMediaProfile {
    CommittedHostMediaProfile {
        profile: entry.record.last_committed_profile.clone(),
        effective_fallback: entry.record.last_committed_effective_fallback.clone(),
        revision: entry.media_revision,
    }
}

/// 在调用方持有的同一把 state lock 内原子安装候选，并返回该次安装的精确事务。
///
/// 订阅只会因 profile 非法而失败，因此先完成校验和订阅；成功返回的事务绝不会出现
/// “候选已安装但调用方拿不到 revision”的半状态。
fn apply_media_profile_update(
    entry: &mut ActiveHostSession,
    profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> Result<HostMediaProfileTransaction, AppError> {
    profile.validate()?;
    let active_display_id = entry.record.active_display_id;
    entry
        .display_slots
        .subscribe_display(active_display_id, profile.clone())?;

    let previous = entry.record.current_profile.clone();
    let snapshot = committed_media_snapshot(entry);
    let candidate_revision = entry.media_revision.wrapping_add(1);
    entry.rollback_snapshot = Some(snapshot.clone());
    entry.media_revision = candidate_revision;
    entry.record.current_profile = profile.clone();
    if previous.preferred_codec != profile.preferred_codec
        || previous.chroma != profile.chroma
        || previous.color_depth != profile.color_depth
    {
        entry.effective_fallback = None;
    }

    // 候选协商在同一把锁内从候选 profile 计算并快照。
    let candidate_negotiation =
        negotiate_session_stream(entry, profile, Some(&previous), host_caps, displays, None);
    entry.record.negotiated = candidate_negotiation.clone();
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    Ok(HostMediaProfileTransaction {
        snapshot,
        candidate_revision,
        candidate_profile: profile.clone(),
        candidate_negotiation,
    })
}

/// 恢复最后成功提交的配置；调用方必须已经完成自己事务的 revision 围栏。
fn restore_committed_media_profile(
    entry: &mut ActiveHostSession,
    candidate_profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    let restore_profile = entry.record.last_committed_profile.clone();
    let restore_fallback = entry.record.last_committed_effective_fallback.clone();
    let active_display_id = entry.record.active_display_id;
    if entry
        .display_slots
        .subscribe_display(active_display_id, restore_profile.clone())
        .is_err()
    {
        return false;
    }
    entry.record.current_profile = restore_profile;
    entry.effective_fallback = restore_fallback;
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    // 回滚本身推进 revision fence，确保失败候选的迟到 commit 无法再次生效。
    entry.media_revision = entry.media_revision.wrapping_add(1);
    entry.rollback_snapshot = None;
    recompute_session_negotiation(entry, Some(candidate_profile), host_caps, displays, None);
    true
}

/// 旧快照 API 的兼容围栏；新调用方应使用事务 API 的精确 candidate_revision，而不使用此处启发式。
fn rollback_media_profile_entry(
    entry: &mut ActiveHostSession,
    snapshot: &CommittedHostMediaProfile,
    candidate_profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    let revision_matches = entry.media_revision == snapshot.revision
        || entry.media_revision == snapshot.revision.wrapping_add(1);
    if !revision_matches || &entry.record.current_profile != candidate_profile {
        return false;
    }
    restore_committed_media_profile(entry, candidate_profile, host_caps, displays)
}

/// 事务回滚只接受当前 revision 与 candidate_revision 完全相等，不根据 snapshot revision 推测候选代次。
fn rollback_media_profile_transaction_entry(
    entry: &mut ActiveHostSession,
    transaction: &HostMediaProfileTransaction,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    if entry.media_revision != transaction.candidate_revision {
        return false;
    }
    restore_committed_media_profile(entry, &transaction.candidate_profile, host_caps, displays)
}

impl HostSessionOrchestrator {
    /// 返回最后成功提交的媒体配置及当前候选 revision fence，不会把未提交候选当成已提交配置。
    pub fn committed_host_media_profile(
        &self,
        session_id: SessionId,
    ) -> Option<CommittedHostMediaProfile> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(committed_media_snapshot)
    }

    /// 按 expected_revision 原子标记当前候选为已提交；过期 revision 返回 `false`，成功不推进 revision。
    pub fn commit_host_media_profile(
        &self,
        session_id: SessionId,
        expected_revision: u64,
        effective_fallback: Option<EffectiveStreamConstraint>,
    ) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if entry.media_revision != expected_revision {
            return false;
        }
        entry.record.last_committed_profile = entry.record.current_profile.clone();
        entry.record.last_committed_effective_fallback = effective_fallback;
        entry.rollback_snapshot = None;
        true
    }

    /// 仅当 revision 等于快照值或其下一个候选值、且候选仍是最新 profile 时才回滚。
    pub fn rollback_host_media_profile(
        &self,
        session_id: SessionId,
        snapshot: &CommittedHostMediaProfile,
        candidate_profile: &StreamProfile,
    ) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        rollback_media_profile_entry(entry, snapshot, candidate_profile, &host_caps, &displays)
    }

    /// 按原子事务回滚候选；仅当当前 revision 精确等于 `tx.candidate_revision` 时才恢复最后提交配置。
    pub fn rollback_host_media_profile_transaction(
        &self,
        session_id: SessionId,
        tx: &HostMediaProfileTransaction,
    ) -> bool {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        rollback_media_profile_transaction_entry(entry, tx, &host_caps, &displays)
    }

    /// 兼容旧调用方：使用路由器在候选前自动保存的快照，同样恢复 profile 和 runtime fallback。
    ///
    /// 返回 `false` 表示会话不存在、快照不匹配、恢复配置非法或当前 revision 已经变化。
    pub fn rollback_profile_if_unchanged(
        &self,
        session_id: SessionId,
        failed_profile: &StreamProfile,
        restore_profile: StreamProfile,
    ) -> bool {
        if restore_profile.validate().is_err() {
            return false;
        }
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if &entry.record.current_profile != failed_profile {
            return false;
        }
        let Some(snapshot) = entry.rollback_snapshot.clone() else {
            return false;
        };
        if snapshot.profile != restore_profile {
            return false;
        }
        rollback_media_profile_entry(entry, &snapshot, failed_profile, &host_caps, &displays)
    }

    /// 在单次 state-lock 获取中原子处理 UpdateProfile，并返回快照、候选 revision 与候选 profile。
    ///
    /// 组合根应直接使用返回值进行提交/回滚，不得再调用 `committed_host_media_profile` 或自行加一推算 revision。
    pub fn handle_profile_update_control(
        &self,
        session_id: SessionId,
        profile: &StreamProfile,
    ) -> Result<HostMediaProfileTransaction, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        let host_caps = state.config.capabilities.clone();
        let displays = state.config.displays.clone();
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        if !entry.record.is_desktop_video_session() {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        apply_media_profile_update(entry, profile, &host_caps, &displays)
    }

    /// 在单次 state-lock 获取中原子鉴权并受理 `SwitchDisplay`，返回该次显式切屏独占的修订号。
    ///
    /// 设计原因：调用方将修订号贯穿至物理切屏结算与失败回退，确保 `1 → 2 → 1` 等同 ID 连续切屏下
    /// 迟到的旧请求无法清除或回滚新请求的状态。fork 已删除连接用途模型，仅保留桌面视频会话门禁。
    pub fn handle_switch_display_control(
        &self,
        session_id: SessionId,
        display_id: u16,
    ) -> Result<u64, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        if !entry.record.is_desktop_video_session() {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        entry.record.active_display_id = display_id;
        let rev = entry.explicit_display_selection_revision.wrapping_add(1);
        entry.explicit_display_selection_revision = rev;
        entry.pending_explicit_display_selection_revision = Some(rev);
        recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        Ok(rev)
    }

    /// 仅当会话逻辑显示 ID、协商显示 ID 与显式切屏修订号全部精确匹配时返回权威 `StreamNegotiation`。
    pub fn session_negotiated_if_explicit_display_selection(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
        expected_revision: u64,
    ) -> Option<StreamNegotiation> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        let entry = guard.sessions.get(&session_id)?;
        if entry.record.active_display_id != expected_display_id
            || entry.record.negotiated.display_id != expected_display_id
            || entry.explicit_display_selection_revision != expected_revision
        {
            return None;
        }
        Some(entry.record.negotiated.clone())
    }

    /// 仅当逻辑显示 ID 与显式切屏修订号同时精确匹配且当前排队标记仍归属该修订时才清除 pending，
    /// 避免晚到的旧切屏失败（尤其 `1 → 2 → 1` 同 ID 回切）误清更新请求的所有权围栏。
    pub fn clear_pending_explicit_display_selection_if_revision(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
        expected_revision: u64,
    ) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if let Some(entry) = guard.sessions.get_mut(&session_id)
            && entry.record.active_display_id == expected_display_id
            && entry.explicit_display_selection_revision == expected_revision
            && entry.pending_explicit_display_selection_revision == Some(expected_revision)
        {
            entry.pending_explicit_display_selection_revision = None;
        }
    }

    /// 仅当逻辑 `active_display_id` 与显式切屏修订号同时精确匹配时，原子提交采集端真实确认的
    /// `actual_display_id`（允许合法物理重编号）并仅清除同一修订的 pending 标记。
    pub fn confirm_explicit_display_switch_if_matches(
        &self,
        session_id: SessionId,
        requested_display_id: u16,
        expected_revision: u64,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.active_display_id != requested_display_id
            || entry.explicit_display_selection_revision != expected_revision
        {
            return None;
        }
        if entry.pending_explicit_display_selection_revision == Some(expected_revision) {
            entry.pending_explicit_display_selection_revision = None;
        }
        if actual_display_id != requested_display_id
            || entry.record.negotiated.display_id != actual_display_id
        {
            entry.record.active_display_id = actual_display_id;
            recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        }
        Some(entry.record.negotiated.clone())
    }

    /// 仅当逻辑 `active_display_id` 仍为失败目标且修订号精确匹配时，清除同修订 pending 标记；
    /// 若 `expected_failed_target != actual_display_id` 则回退至采集端实际仍在抓取的 `actual_display_id`。
    pub fn reconcile_explicit_display_switch_if_matches(
        &self,
        session_id: SessionId,
        expected_failed_target: u16,
        expected_revision: u64,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.active_display_id != expected_failed_target
            || entry.explicit_display_selection_revision != expected_revision
        {
            return None;
        }
        if entry.pending_explicit_display_selection_revision == Some(expected_revision) {
            entry.pending_explicit_display_selection_revision = None;
        }
        if expected_failed_target == actual_display_id {
            return None;
        }
        entry.record.active_display_id = actual_display_id;
        recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        Some(entry.record.negotiated.clone())
    }

    /// 独立处理虚拟显示器控制消息（三阶段短锁设计，彻底解耦 `input_injector` 与 `self.state`）。
    ///
    /// 锁序与并发约束：
    /// - 全程仅持有 `virtual_display_op_lock` 串行化硬件驱动操作，**绝不持有 `input_injector` 锁**；
    /// - Phase 1 短持 `self.state` 校验权限/槽位并拷贝快照后立即释放；
    /// - Phase 2 仅持 `virtual_display_op_lock` 执行可能阻塞数秒的驱动 attach/detach/restore，
    ///   期间 `displays()`、`active_sessions()` 与键鼠输入 `InputReliable` 完全不被阻塞；
    /// - Phase 3 短持 `self.state` 复核会话代次并原子提交变更；若 `attach` 在 Phase 2 返回后会话已断开
    ///   或被新代次替换，立即在释放 `self.state` 后调用 `detach_virtual_display` 回收幽灵虚拟屏。
    pub fn handle_virtual_display_control(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
    ) -> Result<(), AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        match message {
            ControlMessage::AttachVirtualDisplay {
                slot,
                width,
                height,
                refresh_hz,
                mode,
            } => {
                let hz = u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60);
                self.handle_virtual_display_attach_3phase(VirtualDisplayAttachRequest {
                    session_id,
                    message,
                    requested_slot: *slot,
                    width: *width,
                    height: *height,
                    refresh_hz: hz,
                    mode: *mode,
                    make_primary: *mode == VirtualDisplayMode::SuperScreenExclusive,
                    permission_label: "挂载远端虚拟显示器",
                })
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                let (requested_slot, mode) = if *make_primary {
                    (0, VirtualDisplayMode::SuperScreenExclusive)
                } else {
                    (AUTO_VIRTUAL_DISPLAY_SLOT, VirtualDisplayMode::Extend)
                };
                self.handle_virtual_display_attach_3phase(VirtualDisplayAttachRequest {
                    session_id,
                    message,
                    requested_slot,
                    width: *width,
                    height: *height,
                    refresh_hz: *refresh_hz,
                    mode,
                    make_primary: *make_primary,
                    permission_label: "变更远端显示器拓扑",
                })
            }
            ControlMessage::DetachVirtualDisplay { display_id } => {
                self.handle_virtual_display_detach_3phase(session_id, message, *display_id)
            }
            ControlMessage::RestoreDisplays => {
                self.handle_virtual_display_restore_3phase(session_id, message)
            }
            _ => Err(AppError::InvalidState(
                "非虚拟显示器控制消息不得路由至 handle_virtual_display_control".to_owned(),
            )),
        }
    }

    /// 虚拟屏挂载 / 原地改分辨率三阶段短锁实现（供 `AttachVirtualDisplay` 与 `RequestVirtualDisplay` 复用）。
    fn handle_virtual_display_attach_3phase(
        &self,
        req: VirtualDisplayAttachRequest<'_>,
    ) -> Result<(), AppError> {
        let VirtualDisplayAttachRequest {
            session_id,
            message,
            requested_slot,
            width,
            height,
            refresh_hz,
            mode,
            make_primary,
            permission_label,
        } = req;
        // Phase 1: 短持 state 锁完成权限、配额校验与端口可用性检查，克隆槽位工作副本后立即释放。
        let (port, expected_gen, resolved_slot, phys_plus_other, mut slots_work) = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            let entry = guard
                .sessions
                .get(&session_id)
                .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
            if !entry.record.is_desktop_video_session() {
                return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
            }
            require_full_control(entry.record.granted_mode, permission_label)?;
            let port = self
                .virtual_display_port
                .clone()
                .ok_or_else(|| AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned()))?;
            let resolved_slot = guard.slot_registry.resolve_slot_for_session(
                &entry.display_slots,
                session_id,
                requested_slot,
                mode,
            )?;
            let physical_count = guard
                .config
                .displays
                .iter()
                .filter(|d| !d.is_virtual)
                .count();
            let other_virtual_count = guard
                .slot_registry
                .occupied_slots_excluding(session_id)
                .len();
            (
                port,
                entry.record.session_generation,
                resolved_slot,
                physical_count.saturating_add(other_virtual_count),
                entry.display_slots.clone(),
            )
        };

        // Phase 2: 仅持 virtual_display_op_lock 执行硬件阻塞操作（零 state 锁、零 injector 锁）。
        let (attach_res, detached_handles) = slots_work.attach_virtual_display_recording_detached(
            port.as_ref(),
            phys_plus_other,
            VirtualDisplaySpec {
                slot: resolved_slot,
                width,
                height,
                refresh_hz,
                make_primary,
                mode,
            },
        );

        // Phase 3: 短持 state 锁清理途中已拆旧屏、复核会话代次并原子提交新句柄；
        // 若会话已断开或换代，先释放 state 锁再回收刚刚新建的幽灵虚拟屏。
        let reclaim_ghost: Option<VirtualDisplayHandle> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let state = &mut *guard;
            let same_gen_or_gone = state
                .sessions
                .get(&session_id)
                .is_none_or(|entry| entry.record.session_generation == expected_gen);
            if let Some(entry) = state.sessions.get_mut(&session_id)
                && entry.record.session_generation == expected_gen
            {
                entry
                    .display_slots
                    .apply_detached_handles_locked(&detached_handles);
            }
            if same_gen_or_gone {
                for old in &detached_handles {
                    state.slot_registry.release_detached_handle(session_id, old);
                }
            }
            match attach_res {
                Ok((handle, op)) => {
                    let is_in_place = matches!(
                        op,
                        crate::host::display_slots::VirtualDisplayAttachOp::InPlaceResize { .. }
                    );
                    let host_caps = state.config.capabilities.clone();
                    let displays_snapshot = state.config.displays.clone();
                    let still_valid = state.sessions.get(&session_id).is_some_and(|entry| {
                        entry.record.session_generation == expected_gen
                            && entry.record.granted_mode == AccessMode::FullControl
                    });
                    if !still_valid {
                        (!is_in_place).then_some(handle)
                    } else if let Some(entry) = state.sessions.get_mut(&session_id) {
                        entry
                            .display_slots
                            .commit_attached_handle_locked(&handle, op);
                        let handle = entry
                            .display_slots
                            .ensure_unique_display_id(&handle, &displays_snapshot);
                        state.slot_registry.record_attached(session_id, &handle);
                        entry.record.active_display_id = handle.display_id;
                        entry.explicit_display_selection_revision =
                            entry.explicit_display_selection_revision.wrapping_add(1);
                        entry.pending_explicit_display_selection_revision = None;
                        recompute_session_negotiation(
                            entry,
                            None,
                            &host_caps,
                            &displays_snapshot,
                            Some((width, height)),
                        );
                        return Ok(());
                    } else {
                        (!is_in_place).then_some(handle)
                    }
                }
                Err(err) => return Err(err),
            }
        };

        if let Some(ghost) = reclaim_ghost {
            let _ = port.detach_virtual_display(&ghost);
            Err(AppError::NotFound(format!(
                "会话 {session_id} 已断开、换代或权限变更，已回收滞后挂载的虚拟显示器"
            )))
        } else {
            Err(AppError::InvalidState(format!(
                "会话 {session_id} 已断开、换代或失去完全控制权限，已中止虚拟显示器状态提交"
            )))
        }
    }

    /// 虚拟屏卸载三阶段短锁实现。
    fn handle_virtual_display_detach_3phase(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        display_id: u16,
    ) -> Result<(), AppError> {
        enum DetachPlan {
            Owned(VirtualDisplayHandle),
            Retained(VirtualDisplayHandle),
            Untracked(String),
        }

        // Phase 1: 短锁完成权限校验、端口可用性检查并定位待卸载目标。
        let (port, expected_gen, plan) = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            let detach_target = guard
                .config
                .displays
                .iter()
                .find(|display| display.id == display_id);
            let owned_by_other = guard.sessions.iter().any(|(&sid, other)| {
                sid != session_id
                    && other
                        .display_slots
                        .contains_display_id(display_id, detach_target)
            });
            let entry = guard
                .sessions
                .get(&session_id)
                .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
            if !entry.record.is_desktop_video_session() {
                return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
            }
            require_full_control(entry.record.granted_mode, "卸载远端虚拟显示器")?;
            let port = self
                .virtual_display_port
                .clone()
                .ok_or_else(|| AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned()))?;
            if owned_by_other {
                return Err(AppError::Conflict(format!(
                    "虚拟显示器 #{display_id} 正被另一活跃远控会话占用，无法单独关闭"
                )));
            }
            let plan = if let Some(handle) = entry
                .display_slots
                .find_display_handle_cloned(display_id, detach_target)
            {
                DetachPlan::Owned(handle)
            } else if entry.display_slots.contains_display_id(display_id, None) {
                return Err(AppError::Conflict(format!(
                    "显示器 #{display_id} 的设备身份已变化，请刷新后重试"
                )));
            } else if let Some(target) = detach_target.filter(|display| display.is_virtual) {
                if let Some(retained) = guard.retained_virtual_displays.iter().find(|handle| {
                    handle
                        .device_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&target.name))
                }) {
                    DetachPlan::Retained(retained.clone())
                } else {
                    DetachPlan::Untracked(target.name.clone())
                }
            } else {
                return Err(AppError::NotFound(format!(
                    "未找到已激活的虚拟显示器 #{display_id}"
                )));
            };
            (port, entry.record.session_generation, plan)
        };

        // Phase 2: 零 state 锁执行驱动卸载。
        let hw_res = match &plan {
            DetachPlan::Owned(handle) | DetachPlan::Retained(handle) => {
                match port.detach_virtual_display(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => Ok(()),
                    Err(err) => Err(err),
                }
            }
            DetachPlan::Untracked(name) => port.detach_untracked_virtual_display(display_id, name),
        };
        hw_res?;

        // Phase 3: 短锁原子更新槽位、暂存表、缓存拓扑与拓扑代际。
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        match &plan {
            DetachPlan::Owned(handle) => {
                let same_gen_or_gone = state
                    .sessions
                    .get(&session_id)
                    .is_none_or(|entry| entry.record.session_generation == expected_gen);
                if same_gen_or_gone {
                    state
                        .slot_registry
                        .release_detached_handle(session_id, handle);
                }
                if let Some(entry) = state.sessions.get_mut(&session_id)
                    && entry.record.session_generation == expected_gen
                {
                    let _ = entry.display_slots.remove_exact_handle(handle);
                    entry.display_slots.unsubscribe_display(display_id);
                }
            }
            DetachPlan::Retained(handle) => {
                state.retained_virtual_displays.retain(|item| {
                    !(item.slot == handle.slot
                        && item.mode == handle.mode
                        && item.token == handle.token)
                });
                if let Some(entry) = state.sessions.get_mut(&session_id)
                    && entry.record.session_generation == expected_gen
                {
                    entry.display_slots.unsubscribe_display(display_id);
                }
            }
            DetachPlan::Untracked(_) => {
                if let Some(entry) = state.sessions.get_mut(&session_id)
                    && entry.record.session_generation == expected_gen
                {
                    entry.display_slots.unsubscribe_display(display_id);
                }
            }
        }
        purge_detached_virtual_displays(
            &mut state.config.displays,
            &state.last_physical_displays,
            &[display_id],
        );
        HostInternalState::bump_topology_fields(
            &mut state.topology_generation,
            &mut state.topology_reset_generation,
            true,
        );
        let host_caps = state.config.capabilities.clone();
        let updated_displays = state.config.displays.clone();
        if let Some(entry) = state.sessions.get_mut(&session_id)
            && entry.record.session_generation == expected_gen
        {
            if entry.record.active_display_id == display_id {
                select_fallback_display(entry, &updated_displays)?;
                entry.explicit_display_selection_revision =
                    entry.explicit_display_selection_revision.wrapping_add(1);
                entry.pending_explicit_display_selection_revision = None;
                recompute_session_negotiation(entry, None, &host_caps, &updated_displays, None);
            }
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
        }
        Ok(())
    }

    /// 还原虚拟显示器三阶段短锁实现。
    fn handle_virtual_display_restore_3phase(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
    ) -> Result<(), AppError> {
        let port = self.virtual_display_port.clone();
        // Phase 1: 短锁校验并原子认领本会话待还原句柄。
        let (expected_gen, owned_handles, retained_handles, displays_snapshot) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let state = &mut *guard;
            let entry = state
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
            if !entry.record.is_desktop_video_session() {
                return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
            }
            require_full_control(entry.record.granted_mode, "还原远端显示器拓扑")?;
            let expected_gen = entry.record.session_generation;
            if port.is_none() {
                return Ok(());
            }
            let owned_handles = state
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, &mut entry.display_slots);
            let retained_handles = if state
                .slot_registry
                .has_other_session_virtual_displays(session_id)
            {
                Vec::new()
            } else {
                std::mem::take(&mut state.retained_virtual_displays)
            };
            (
                expected_gen,
                owned_handles,
                retained_handles,
                state.config.displays.clone(),
            )
        };

        let Some(port) = port else {
            return Ok(());
        };

        // Phase 2: 零 state 锁执行全部驱动还原调用。
        let mut detached_handles = Vec::new();
        let mut unsubscribed_ids = Vec::new();
        let mut failed_owned = Vec::new();
        let mut failed_retained = Vec::new();
        let mut first_error: Option<AppError> = None;

        let owned = owned_handles.into_iter().map(|handle| (handle, false));
        let retained = retained_handles.into_iter().map(|handle| (handle, true));
        for (mut handle, is_retained) in owned.chain(retained) {
            if is_retained {
                if handle.token.trim().is_empty() {
                    first_error.get_or_insert_with(|| {
                        AppError::InvalidState("无法确认暂存虚拟显示器身份".to_owned())
                    });
                    failed_retained.push(handle);
                    continue;
                }
                if let Some(dev) = handle.device_name()
                    && let Some(live) = displays_snapshot
                        .iter()
                        .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                {
                    handle.display_id = live.id;
                }
            }
            match port.restore_physical_topology(&handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {
                    if !is_retained {
                        unsubscribed_ids.push(handle.display_id);
                    }
                    if handle.device_name().is_some() {
                        detached_handles.push(handle);
                    }
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                    if is_retained {
                        failed_retained.push(handle);
                    } else {
                        failed_owned.push(handle);
                    }
                }
            }
        }

        // Phase 3: 短锁回写失败句柄、更新缓存拓扑并收敛活跃会话主流。
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        state.retained_virtual_displays.extend(failed_retained);
        let detached_ids =
            resolve_detached_display_ids_in_topology(&displays_snapshot, &detached_handles);
        purge_detached_virtual_displays(
            &mut state.config.displays,
            &state.last_physical_displays,
            &detached_ids,
        );
        if !detached_ids.is_empty() {
            HostInternalState::bump_topology_fields(
                &mut state.topology_generation,
                &mut state.topology_reset_generation,
                true,
            );
        }
        let host_caps = state.config.capabilities.clone();
        let updated_displays = state.config.displays.clone();
        if let Some(entry) = state.sessions.get_mut(&session_id)
            && entry.record.session_generation == expected_gen
        {
            for id in unsubscribed_ids {
                entry.unsubscribe_if_absent(id, &displays_snapshot);
            }
            for handle in failed_owned {
                state.slot_registry.record_attached(session_id, &handle);
                entry
                    .display_slots
                    .restore_handle_after_failed_teardown(handle);
            }
            reconcile_restored_displays(entry, &detached_ids, &host_caps, &updated_displays)?;
        } else if !failed_owned.is_empty() {
            // 会话在 Phase 2 并发断开或换代时，保留 Phase 1 已认领但卸载失败的句柄，防止成为无人追踪的孤儿屏。
            state.retained_virtual_displays.extend(failed_owned);
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(())
    }

    /// 处理已建链会话的可靠控制消息：严格拦截 `ViewOnly` 修改指令，虚拟屏拓扑控制直接委托给三阶段短锁入口。
    /// 批量还原按句柄来源分别回滚，仅本会话已卸载的屏幕可清理尚未出现在拓扑里的临时订阅。
    /// 已退役的独立应用/目录消息按白名单忽略，免视频工具不占交互槽位，不能借完全控制权限注入输入或改变桌面拓扑。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some((removed, restore)) = self.remove_session_and_restore(session_id, false)
            else {
                return Ok(());
            };
            if removed.record.is_desktop_video_session()
                && removed.record.granted_mode == AccessMode::FullControl
            {
                let release = input_injector.release_all_modifiers();
                return restore.and(release);
            }
            return restore;
        }

        // 虚拟显示器控制走独立三阶段短锁入口，绝不占用 `input_injector` 锁或跨硬件 I/O 持有 `self.state`。
        if matches!(
            message,
            ControlMessage::AttachVirtualDisplay { .. }
                | ControlMessage::DetachVirtualDisplay { .. }
                | ControlMessage::RequestVirtualDisplay { .. }
                | ControlMessage::RestoreDisplays
        ) {
            return self.handle_virtual_display_control(session_id, message);
        }

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        if !crate::ports::transport::host_control_allowed(message) {
            return Ok(());
        }
        if !entry.record.is_desktop_video_session()
            && matches!(
                message,
                ControlMessage::InputReliable(_)
                    | ControlMessage::LockRemoteInput { .. }
                    | ControlMessage::TrackedLockRemoteInput { .. }
                    | ControlMessage::RequestInputElevation
                    | ControlMessage::PrivacyScreen { .. }
                    | ControlMessage::SetPrivacyMode { .. }
                    | ControlMessage::TrackedSetPrivacyMode { .. }
                    | ControlMessage::SwitchDisplay { .. }
                    | ControlMessage::SubscribeDisplay { .. }
                    | ControlMessage::UnsubscribeDisplay { .. }
                    | ControlMessage::UpdateProfile(_)
                    | ControlMessage::SetDisplayMode { .. }
                    | ControlMessage::SetDisplayScale { .. }
                    | ControlMessage::SetDisplayDpiScale { .. }
                    | ControlMessage::MobileViewportFitRequest { .. }
            )
        {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(entry.record.granted_mode, "注入键鼠输入事件")?;
                input_injector.inject_reliable(event)?;
                // 只有真实前台交互注入成功后才转移剪贴板归属：释放类事件与被拒输入绝不能抢归属。
                if claims_clipboard_ownership(event) {
                    let peer = entry.record.peer_endpoint.clone();
                    state.clipboard_owners.insert(peer, session_id);
                }
                Ok(())
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::UpdateProfile(profile) => {
                apply_media_profile_update(entry, profile, &host_caps, &displays_snapshot)?;
                Ok(())
            }
            ControlMessage::SetHardwareCodec { enabled } => {
                if entry.prefer_hardware_codec != *enabled {
                    entry.effective_fallback = None;
                }
                entry.prefer_hardware_codec = *enabled;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::SubscribeDisplay {
                display_id,
                profile,
            } => {
                entry
                    .display_slots
                    .subscribe_display(*display_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::UnsubscribeDisplay { display_id } => {
                entry.display_slots.unsubscribe_display(*display_id);
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::AttachVirtualDisplay { .. }
            | ControlMessage::DetachVirtualDisplay { .. }
            | ControlMessage::RequestVirtualDisplay { .. }
            | ControlMessage::RestoreDisplays => unreachable!("虚拟显示器控制消息已提前分派"),
            ControlMessage::SetForceRelay { enabled } => {
                entry.record.force_relay = *enabled;
                Ok(())
            }
            ControlMessage::SelectAudioOutputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端音频输出采集设备")?;
                entry.record.selected_audio_output_device = device_id.clone();
                Ok(())
            }
            ControlMessage::SelectAudioInputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端麦克风注入设备")?;
                entry.record.selected_audio_input_device = device_id.clone();
                Ok(())
            }
            ControlMessage::PrivacyScreen { .. }
            | ControlMessage::SetPrivacyMode { .. }
            | ControlMessage::TrackedSetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "切换隐私黑屏")
            }
            ControlMessage::LockRemoteInput { .. }
            | ControlMessage::TrackedLockRemoteInput { .. } => {
                require_full_control(entry.record.granted_mode, "锁定远端键鼠")
            }
            ControlMessage::SystemControlAckTracked { .. } => Ok(()),
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(entry.record.granted_mode, "切换被控端物理扬声器静音")
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "切换麦克风透传")
            }
            ControlMessage::SetVoiceIntercom { .. } => {
                require_full_control(entry.record.granted_mode, "切换语音对讲")
            }
            ControlMessage::SetDisplayMode { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器分辨率")
            }
            ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器缩放比例")
            }
            ControlMessage::PowerAction(_) => {
                require_full_control(entry.record.granted_mode, "执行远端电源或安全组合键动作")
            }
            ControlMessage::ClipboardUpdate(_) => {
                require_full_control(entry.record.granted_mode, "写入被控端剪贴板")
            }
            ControlMessage::RequestInputElevation => {
                require_full_control(entry.record.granted_mode, "请求启用被控端高权限系统服务")
            }
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => {
                entry.peer_capabilities_ext = Some(PeerCapabilitiesExtInfo {
                    feature_bits: *feature_bits,
                    hw_encode: *hw_encode,
                    capture_backend: capture_backend.clone(),
                });
                Ok(())
            }
            ControlMessage::RemoteFilesOffered { .. } => {
                require_full_control(entry.record.granted_mode, "向被控端投递远端文件供给")
            }
            ControlMessage::MobileViewportFitRequest { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端活动窗口视口自适应")
            }
            ControlMessage::DiagProbeRequest { .. }
            | ControlMessage::DiagProbeResponse { .. }
            | ControlMessage::MobileViewportFitAck { .. }
            | ControlMessage::WebRtcSignal { .. } => Ok(()),
            _ => Ok(()),
        }
    }
}

impl ActiveHostSession {
    /// 驱动可能先于拓扑刷新就卸载本会话的临时屏。仅当编号未被在线屏占用时，才能直接退订旧编号。
    pub(super) fn unsubscribe_if_absent(
        &mut self,
        display_id: u16,
        displays: &[DisplayDescriptor],
    ) {
        if !displays.iter().any(|display| display.id == display_id) {
            self.display_slots.unsubscribe_display(display_id);
        }
    }
}

/// 批量还原与重连回滚共用同一收尾逻辑，部分卸载成功时旧连接也必须切回在线屏并同步主流参数。
pub(super) fn reconcile_restored_displays(
    entry: &mut ActiveHostSession,
    detached_ids: &[u16],
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    for &display_id in detached_ids {
        entry.display_slots.unsubscribe_display(display_id);
    }
    let active = entry.record.active_display_id;
    if detached_ids.contains(&active) || !displays.iter().any(|display| display.id == active) {
        select_fallback_display(entry, displays)?;
    }
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    recompute_session_negotiation(entry, None, host_caps, displays, None);
    Ok(())
}

/// 重连时独占超级屏可能是唯一订阅，回退只为在线目标补齐缺失的主流订阅，保留已有分窗的画质设置。
fn select_fallback_display(
    entry: &mut ActiveHostSession,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    let target = entry
        .display_slots
        .active_handles()
        .iter()
        .rev()
        .find_map(|handle| {
            let name = handle.device_name()?;
            displays
                .iter()
                .find(|display| display.is_virtual && display.name.eq_ignore_ascii_case(name))
        })
        .or_else(|| displays.iter().find(|d| d.is_primary && !d.is_virtual))
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.first());
    if let Some(display) = target
        && !entry
            .display_slots
            .subscribed_displays()
            .contains_key(&display.id)
    {
        entry
            .display_slots
            .subscribe_display(display.id, entry.record.current_profile.clone())?;
    }
    entry.record.active_display_id = target.map_or(0, |display| display.id);
    Ok(())
}

/// 按指定 profile 纯计算会话协商，供候选事务快照与正式写回共用同一套钳制和回退规则。
/// 拓扑尚未回报的显式虚拟屏几何也走同一等比尺寸函数，避免该瞬时路径重新引入独立宽高钳制。
fn negotiate_session_stream(
    entry: &ActiveHostSession,
    profile: &StreamProfile,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) -> StreamNegotiation {
    let active_id = entry.record.active_display_id;
    let mut negotiated = negotiate_stream_for_display(
        profile,
        previous_profile,
        &entry.record.peer_capabilities,
        host_caps,
        displays_snapshot,
        Some(active_id),
    );
    let in_snapshot = displays_snapshot.iter().any(|d| d.id == active_id);
    if !in_snapshot {
        negotiated.display_id = active_id;
        if let Some((w, h)) = explicit_geometry {
            (negotiated.width, negotiated.height) = fit_dimensions_within_caps(
                w,
                h,
                entry
                    .record
                    .peer_capabilities
                    .max_width
                    .min(host_caps.max_width),
                entry
                    .record
                    .peer_capabilities
                    .max_height
                    .min(host_caps.max_height),
            );
        }
    }
    if !entry.prefer_hardware_codec {
        apply_software_codec_clamp(&mut negotiated, profile);
    }
    if let Some(constraint) = &entry.effective_fallback {
        negotiated.selected_codec = constraint.codec;
        negotiated.chroma = constraint.chroma;
        negotiated.color_depth = constraint.color_depth;
        for reason in &constraint.reasons {
            if !negotiated.adjustment_reasons.contains(reason) {
                negotiated.adjustment_reasons.push(reason.clone());
            }
        }
    }
    negotiated
}

/// 统一重算并写回会话权威 `StreamNegotiation`：保证切屏/挂载虚拟屏后 `negotiated.display_id`
/// 始终与 `active_display_id` 严格一致（绝不在拓扑尚未刷新时闪回 `0`），并在软编模式下强制钳制为 H.264 8-bit。
pub(crate) fn recompute_session_negotiation(
    entry: &mut ActiveHostSession,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) {
    let negotiated = negotiate_session_stream(
        entry,
        &entry.record.current_profile,
        previous_profile,
        host_caps,
        displays_snapshot,
        explicit_geometry,
    );
    entry.record.negotiated = negotiated;
    if let Some(cap) = entry.record.session_bitrate_cap_kbps {
        entry.record.negotiated.target_fps = entry.record.negotiated.target_fps.min(60);
        entry.record.negotiated.initial_bitrate_kbps =
            entry.record.negotiated.initial_bitrate_kbps.min(cap);
    }
}

/// 判定一条可靠输入事件是否代表真实前台交互：只有按下/文本/滚轮才能转移剪贴板归属，
/// 释放类事件（含 `ReleaseAllModifiers`）必须保持现有归属不动。
fn claims_clipboard_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { .. } | ReliableInputEvent::MouseWheel { .. } => true,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

/// 强制校验当前会话具有 `FullControl` 权限，拒绝 `ViewOnly` 修改被控端任何状态。
fn require_full_control(mode: AccessMode, action: &str) -> Result<(), AppError> {
    if mode == AccessMode::ViewOnly {
        return Err(AppError::PermissionDenied(format!(
            "观看模式会话禁止{action}"
        )));
    }
    Ok(())
}
