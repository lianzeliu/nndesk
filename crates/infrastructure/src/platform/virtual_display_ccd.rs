//! Windows CCD 内存态显示拓扑编排（主屏切换、超级屏/防窥真熄屏旁路、单虚拟屏分离与三级保底物理基线还原）。
//! 零注册表写入（不含 `SDC_SAVE_TO_DATABASE`）；存在已关闭物理屏时一律走 `virtual_display_ccd_restore` 三级保底点亮。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::{
    mem::size_of,
    time::{Duration, Instant},
};

#[cfg(windows)]
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_SOURCE_MODE, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
        SDC_ALLOW_CHANGES, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, POINTL},
};

#[cfg(windows)]
use crate::platform::{
    virtual_display::{
        TopologyRestoreOp, is_virtual_topology_entry, plan_topology_restore_preserving_virtuals,
    },
    virtual_display_ccd_attach::{
        CcdAttachCandidate, CcdAttachLookup, CcdAttachOps, CcdAttachPolicy,
        classify_ccd_attach_candidates, compute_attach_position, execute_virtual_display_attach,
    },
    virtual_display_ccd_restore::*,
    virtual_display_win::{
        WaitEventGuard, apply_in_memory_display_mode, attach_in_memory_display_positioned,
        capture_host_topology_snapshot, is_host_display_adapter_active, read_current_display_mode,
        resolve_best_in_memory_mode, utf16_null_terminated,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::VirtualDisplayMountMode,
    },
};

/// 构造统一的 Windows CCD 虚拟显示器错误对象。
fn ccd_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 判断刚附着的虚拟屏当前活跃模式是否已满足目标几何与刷新率（允许 59/60Hz ±1Hz 取整误差及驱动默认 0/1）。
#[cfg(windows)]
fn active_mode_matches_target(
    cur_width: u32,
    cur_height: u32,
    cur_hz: u16,
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> bool {
    cur_width == target_width
        && cur_height == target_height
        && (cur_hz <= 1 || (i32::from(cur_hz) - i32::from(target_hz)).abs() <= 1)
}

/// 在已就绪的 Windows 虚拟显示器上应用内存态分辨率/高刷，并按挂载模式编排 CCD 拓扑。
///
/// 性能与诊断设计：刚附着的适配器若已处于目标模式（兼容 `59/60Hz` ±1Hz 取整误差），
/// 直接跳过重复的第二次 `apply_in_memory_display_mode`（省去 500ms–2s 切模与枚举耗时），
/// 并在失败时输出 `attach` / `mode_apply` / `promote` 各阶段耗时定位线上慢点。
#[cfg(windows)]
pub(crate) fn activate_windows_virtual_adapter(
    adapter: &DisplayAdapterInfo,
    snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    mount_mode: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    if cached_physical_ccd_baseline().is_none() && snapshot.active_physical_count() > 0 {
        let _ = capture_active_ccd_topology_snapshot();
    }
    let mut attach_ms = 0u128;
    let mut mode_apply_ms = 0u128;
    let mut promote_ms = 0u128;
    let just_attached = !adapter.active;
    if just_attached {
        let t0 = Instant::now();
        let res = attach_windows_virtual_adapter_in_memory(
            &adapter.device_name,
            snapshot,
            width,
            height,
            refresh_hz,
        );
        attach_ms = t0.elapsed().as_millis();
        if let Err(err) = res {
            tracing::warn!(
                device = %adapter.device_name,
                attach_ms,
                mode_apply_ms,
                promote_ms,
                error = %err,
                "Windows 虚拟屏激活失败（attach 阶段）"
            );
            return Err(err);
        }
    }

    let skipped_mode_apply = if just_attached {
        read_current_display_mode(&adapter.device_name).and_then(|(_, _, w, h, hz, _)| {
            active_mode_matches_target(w, h, hz, width, height, refresh_hz).then_some(w)
        })
    } else {
        None
    };

    let actual_width = if let Some(w) = skipped_mode_apply {
        w
    } else {
        let t1 = Instant::now();
        let res = apply_in_memory_display_mode(&adapter.device_name, width, height, refresh_hz);
        mode_apply_ms = t1.elapsed().as_millis();
        match res {
            Ok((w, _)) => w,
            Err(err) => {
                tracing::warn!(
                    device = %adapter.device_name,
                    attach_ms,
                    mode_apply_ms,
                    promote_ms,
                    error = %err,
                    "Windows 虚拟屏激活失败（mode_apply 阶段）"
                );
                return Err(err);
            }
        }
    };

    let promote_res = match mount_mode {
        VirtualDisplayMountMode::Extended => Ok(()),
        VirtualDisplayMountMode::HeadlessPrimary => {
            let t2 = Instant::now();
            let res = promote_virtual_to_primary_ccd(
                &adapter.device_name,
                actual_width,
                snapshot,
                false,
                &[],
            );
            promote_ms = t2.elapsed().as_millis();
            res
        }
        VirtualDisplayMountMode::SuperScreenExclusive => {
            let t2 = Instant::now();
            let res = promote_virtual_to_primary_ccd(
                &adapter.device_name,
                actual_width,
                snapshot,
                true,
                &[],
            );
            promote_ms = t2.elapsed().as_millis();
            res
        }
    };
    if let Err(err) = promote_res {
        tracing::warn!(
            device = %adapter.device_name,
            attach_ms,
            mode_apply_ms,
            promote_ms,
            error = %err,
            "Windows 虚拟屏激活失败（promote 阶段）"
        );
        return Err(err);
    }
    Ok(())
}

/// 专供 `MonitorPowerOff` 真断信号熄屏：将防窥虚拟屏置为 `(0, 0)` 主桌面，用 CCD 关断所有物理屏信号，同时保留用户自建扩展虚拟屏在线。
#[cfg(windows)]
pub(crate) fn blank_physical_displays_keep_virtual_ccd(
    primary_virtual_device: &str,
    virtual_width: u32,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    let snapshot = capture_host_topology_snapshot()?;
    if cached_physical_ccd_baseline().is_none() && snapshot.active_physical_count() > 0 {
        let _ = capture_active_ccd_topology_snapshot();
    }
    promote_virtual_to_primary_ccd(
        primary_virtual_device,
        virtual_width,
        &snapshot,
        true,
        preserved_virtual_devices,
    )
}

/// 分离并停用指定 Windows 虚拟显示器（内存态 CCD 清除 `DISPLAYCONFIG_PATH_ACTIVE`，零注册表写入）。
#[cfg(windows)]
pub(crate) fn detach_windows_virtual_adapter(device_name: &str) -> Result<(), InfraError> {
    let live_snapshot = capture_host_topology_snapshot()?;
    let Some(target_entry) = live_snapshot
        .entries
        .iter()
        .find(|entry| entry.device_name.eq_ignore_ascii_case(device_name))
    else {
        return Ok(());
    };
    if !target_entry.active {
        return Ok(());
    }
    if !is_virtual_topology_entry(target_entry) {
        return Err(ccd_err(format!(
            "拒绝分离物理显示器 {}",
            target_entry.device_name
        )));
    }
    let has_other_active = live_snapshot
        .entries
        .iter()
        .any(|entry| entry.active && !entry.device_name.eq_ignore_ascii_case(device_name));
    if !has_other_active {
        return Err(InfraError::WouldBlackout {
            reason: format!("拒绝分离唯一活跃显示器 {device_name}"),
        });
    }

    let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let mut detached_any = false;
    for path in &mut paths {
        if let Some(gdi) = source_gdi_name(path)
            && gdi.eq_ignore_ascii_case(device_name)
        {
            deactivate_ccd_path_entry(path);
            detached_any = true;
        }
    }
    if !detached_any {
        return Ok(());
    }

    if target_entry.primary
        && let Some(promote_path) = paths.iter().find(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
    {
        set_source_mode_position(&mut modes, promote_path, 0, 0);
    }
    apply_ccd_with_active_only_fallback(&mut paths, &modes, "分离虚拟显示器路径")
}

/// 按之前保存的 `DisplayTopologySnapshot` 在内存态安全还原物理/虚拟显示拓扑与分辨率。
#[cfg(windows)]
pub(crate) fn restore_host_topology_snapshot(
    snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    restore_host_topology_with_ccd(snapshot, None, &[])
}

/// 结合会前原始 `CcdActiveTopologySnapshot` 执行三级保底物理屏恢复，并保留 `preserved_virtual_devices` 中的用户扩展虚拟屏。
#[cfg(windows)]
pub(crate) fn restore_host_topology_with_ccd(
    snapshot: &DisplayTopologySnapshot,
    ccd_snapshot: Option<&CcdActiveTopologySnapshot>,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    if snapshot.entries.is_empty() && ccd_snapshot.is_none() {
        return Ok(());
    }
    let live_snapshot = capture_host_topology_snapshot()?;
    let plan = plan_topology_restore_preserving_virtuals(
        snapshot,
        &live_snapshot,
        preserved_virtual_devices,
    );
    if plan.ops.is_empty() {
        return Ok(());
    }

    let mut need_relight_inactive_physical = false;
    let mut mode_targets = Vec::new();
    for op in &plan.ops {
        if let TopologyRestoreOp::RestoreActive { entry, .. } = op {
            if !live_snapshot
                .entries
                .iter()
                .any(|l| l.active && l.device_name.eq_ignore_ascii_case(&entry.device_name))
            {
                need_relight_inactive_physical = true;
            }
            if entry.width > 0 && entry.height > 0 {
                mode_targets.push((
                    entry.device_name.clone(),
                    entry.width,
                    entry.height,
                    entry.refresh_hz.max(60),
                ));
            }
        }
    }

    if need_relight_inactive_physical || ccd_snapshot.is_some() {
        restore_windows_ccd_with_three_tier_fallback(ccd_snapshot, preserved_virtual_devices)?;
    } else {
        let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
        let mut touched = false;
        for op in &plan.ops {
            match op {
                TopologyRestoreOp::RestoreActive { entry, .. } => {
                    touched |= move_gdi_paths(
                        &paths,
                        &mut modes,
                        &entry.device_name,
                        entry.position_x,
                        entry.position_y,
                    );
                }
                TopologyRestoreOp::ShiftLivePhysical {
                    device_name,
                    position_x,
                    position_y,
                } => {
                    touched |=
                        move_gdi_paths(&paths, &mut modes, device_name, *position_x, *position_y);
                }
                TopologyRestoreOp::DetachVirtual { device_name } => {
                    for path in &mut paths {
                        if source_gdi_name(path)
                            .is_some_and(|g| g.eq_ignore_ascii_case(device_name))
                        {
                            deactivate_ccd_path_entry(path);
                            touched = true;
                        }
                    }
                }
            }
        }
        if touched {
            apply_ccd_with_active_only_fallback(&mut paths, &modes, "还原在线显示器布局")?;
        }
    }

    let mut mode_errors = Vec::new();
    for (dev_name, w, h, hz) in mode_targets {
        if let Err(err) = apply_in_memory_display_mode(&dev_name, w, h, hz) {
            mode_errors.push(format!("{dev_name}: {err}"));
        }
    }
    mode_errors
        .is_empty()
        .then_some(())
        .ok_or_else(|| ccd_err(format!("还原分辨率部分异常：{}", mode_errors.join("；"))))
}

/// 查询 Windows CCD 路径与模式表（内置 `ERROR_INSUFFICIENT_BUFFER` 重试）。
#[cfg(windows)]
pub(crate) fn query_ccd_buffers(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), InfraError> {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ATTEMPTS {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if rc != ERROR_SUCCESS {
            return Err(ccd_err(format!(
                "GetDisplayConfigBufferSizes 失败（{}）",
                rc.0
            )));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let qrc = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qrc == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            return Ok((paths, modes));
        }
        if qrc == ERROR_INSUFFICIENT_BUFFER && attempt + 1 < MAX_ATTEMPTS {
            continue;
        }
        return Err(ccd_err(format!("QueryDisplayConfig 失败（{}）", qrc.0)));
    }
    Err(ccd_err("QueryDisplayConfig 多次重试后缓冲区仍不足"))
}

/// 真实 Windows CCD/GDI 零注册表内存态附着执行器，按三级策略将未附着虚拟屏并入桌面拓扑。
#[cfg(windows)]
struct WindowsCcdAttachOps<'a> {
    device_name: &'a str,
    fallback_snapshot: &'a DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    last_ccd: Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)>,
    wait_event: WaitEventGuard,
}

#[cfg(windows)]
impl CcdAttachOps for WindowsCcdAttachOps<'_> {
    /// 查询目标设备当前是否已在 GDI 枚举中具备 `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP` 标志。
    fn is_gdi_active(&mut self) -> Result<bool, InfraError> {
        is_host_display_adapter_active(self.device_name)
    }

    /// 采集 `QDC_ALL_PATHS` 并按活跃态、目标就绪度以及源/目标占用冲突分类候选路径。
    fn probe_ccd_attachable(&mut self) -> Result<CcdAttachLookup, InfraError> {
        let (paths, modes) = query_ccd_buffers(QDC_ALL_PATHS)?;
        let active_src: Vec<_> = paths
            .iter()
            .filter(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
            .map(|p| (p.sourceInfo.adapterId, p.sourceInfo.id))
            .collect();
        let active_tgt: Vec<_> = paths
            .iter()
            .filter(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
            .map(|p| (p.targetInfo.adapterId, p.targetInfo.id))
            .collect();
        let candidates: Vec<CcdAttachCandidate> = paths
            .iter()
            .map(|p| CcdAttachCandidate {
                active: (p.flags & CCD_PATH_ACTIVE_BIT) != 0,
                target_available: p.targetInfo.targetAvailable.as_bool(),
                source_busy: active_src.contains(&(p.sourceInfo.adapterId, p.sourceInfo.id)),
                target_busy: active_tgt.contains(&(p.targetInfo.adapterId, p.targetInfo.id)),
                gdi_matched: source_gdi_name(p)
                    .is_some_and(|g| g.eq_ignore_ascii_case(self.device_name)),
            })
            .collect();
        let lookup = classify_ccd_attach_candidates(&candidates);
        if matches!(lookup, CcdAttachLookup::Attachable(_)) {
            self.last_ccd = Some((paths, modes));
        }
        Ok(lookup)
    }

    /// Tier 1：预检旧活跃路径索引与路由冲突，为新路径追加显式源模式后执行零注册表 CCD 提交。
    fn apply_ccd_with_explicit_source_mode(&mut self, path_index: usize) -> Result<(), InfraError> {
        let (paths, modes) = self
            .last_ccd
            .as_ref()
            .ok_or_else(|| ccd_err("缺少可提交的 CCD 缓存快照"))?;
        let Some(raw_new_path) = paths.get(path_index) else {
            return Err(ccd_err(format!("CCD 附着路径下标越界：{path_index}")));
        };
        let mut new_path = *raw_new_path;
        let mut active_paths: Vec<DISPLAYCONFIG_PATH_INFO> = paths
            .iter()
            .copied()
            .filter(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
            .collect();

        let mut seen_src = Vec::with_capacity(active_paths.len());
        let mut seen_dst = Vec::with_capacity(active_paths.len());
        let mut active_rects = Vec::with_capacity(active_paths.len());
        for (i, p) in active_paths.iter().enumerate() {
            // SAFETY: 读取 Win32 `DISPLAYCONFIG_PATH_INFO` 模式索引联合字段。
            let src_idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx };
            let dst_idx = unsafe { p.targetInfo.Anonymous.modeInfoIdx };
            let Some(src_mode) = modes
                .get(src_idx as usize)
                .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            else {
                return Err(ccd_err(format!(
                    "旧活跃路径 #{i} 源模式索引无效：{src_idx}"
                )));
            };
            if dst_idx != CCD_MODE_IDX_INVALID
                && !modes
                    .get(dst_idx as usize)
                    .is_some_and(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
            {
                return Err(ccd_err(format!(
                    "旧活跃路径 #{i} 目标模式索引无效或类型不匹配：{dst_idx}"
                )));
            }
            let src_key = (p.sourceInfo.adapterId, p.sourceInfo.id);
            let dst_key = (p.targetInfo.adapterId, p.targetInfo.id);
            if seen_src.contains(&src_key) || seen_dst.contains(&dst_key) {
                return Err(ccd_err(format!("旧活跃路径 #{i} 存在 source/target 冲突")));
            }
            seen_src.push(src_key);
            seen_dst.push(dst_key);
            // SAFETY: 上方已校验 `infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE`。
            let sm = unsafe { src_mode.Anonymous.sourceMode };
            active_rects.push((sm.position.x, sm.position.y, sm.width, sm.height));
        }

        let new_src_key = (new_path.sourceInfo.adapterId, new_path.sourceInfo.id);
        let new_dst_key = (new_path.targetInfo.adapterId, new_path.targetInfo.id);
        if seen_src.contains(&new_src_key) || seen_dst.contains(&new_dst_key) {
            return Err(ccd_err("目标附着路径与现有活跃路径存在 source/target 冲突"));
        }

        let (pos_x, pos_y) = compute_attach_position(&active_rects);
        let chosen = resolve_best_in_memory_mode(
            self.device_name,
            self.width,
            self.height,
            self.refresh_hz,
        )?;
        let mut tier1_modes = modes.clone();
        let new_idx =
            u32::try_from(tier1_modes.len()).map_err(|_| ccd_err("CCD 模式表下标溢出"))?;
        let mut new_src_mode = DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: new_path.sourceInfo.id,
            adapterId: new_path.sourceInfo.adapterId,
            ..Default::default()
        };
        new_src_mode.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
            width: chosen.width,
            height: chosen.height,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position: POINTL { x: pos_x, y: pos_y },
        };
        tier1_modes.push(new_src_mode);

        new_path.flags |= CCD_PATH_ACTIVE_BIT;
        new_path.sourceInfo.Anonymous.modeInfoIdx = new_idx;
        new_path.targetInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
        active_paths.push(new_path);

        let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        // SAFETY: 仅提交内存态 CCD 拓扑，严禁传入 `SDC_SAVE_TO_DATABASE`。
        let rc = unsafe { SetDisplayConfig(Some(&active_paths), Some(&tier1_modes), flags) };
        (rc == ERROR_SUCCESS.0 as i32)
            .then_some(())
            .ok_or_else(|| ccd_err(format!("Tier1 SetDisplayConfig 失败（错误码 {rc}）")))
    }

    /// Tier 2：重置全部活跃路径模式索引并传 `modes = None`，交由 Windows CCD 内核统一协商模式。
    fn apply_ccd_modeless_topology(&mut self, path_index: usize) -> Result<(), InfraError> {
        let (paths, _) = self
            .last_ccd
            .as_ref()
            .ok_or_else(|| ccd_err("缺少可提交的 CCD 缓存快照"))?;
        let Some(raw_new_path) = paths.get(path_index) else {
            return Err(ccd_err(format!("CCD 附着路径下标越界：{path_index}")));
        };
        let mut paths_no_modes: Vec<DISPLAYCONFIG_PATH_INFO> = paths
            .iter()
            .copied()
            .filter(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
            .collect();
        let mut new_path = *raw_new_path;
        new_path.flags |= CCD_PATH_ACTIVE_BIT;
        paths_no_modes.push(new_path);
        for p in &mut paths_no_modes {
            p.sourceInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
            p.targetInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
        }
        let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        // SAFETY: 全部路径索引已置 `INVALID` 且传入 `None` 模式表，严禁传入 `SDC_SAVE_TO_DATABASE`。
        let rc = unsafe { SetDisplayConfig(Some(&paths_no_modes), None, flags) };
        (rc == ERROR_SUCCESS.0 as i32)
            .then_some(())
            .ok_or_else(|| ccd_err(format!("Tier2 SetDisplayConfig 失败（错误码 {rc}）")))
    }

    /// Tier 3：实时计算非重叠桌面坐标（无头回落 `(0, 0)`）并执行零注册表 GDI 定位附着。
    fn apply_gdi_positioned_in_memory(&mut self) -> Result<(), InfraError> {
        let live_snapshot =
            capture_host_topology_snapshot().unwrap_or_else(|_| self.fallback_snapshot.clone());
        let (pos_x, pos_y) = live_snapshot.right_most_active_edge_excluding(self.device_name);
        attach_in_memory_display_positioned(
            self.device_name,
            pos_x,
            pos_y,
            self.width,
            self.height,
            self.refresh_hz,
        )
    }

    /// 通过 RAII 封装的临时内核事件执行有界等待。
    fn wait_step(&mut self, step: Duration) {
        self.wait_event.wait(step);
    }
}

/// 通过「有界轮询 + 三级零注册表附着 + GDI 活跃核验」将 Windows 虚拟显示器可靠附着到桌面。
#[cfg(windows)]
fn attach_windows_virtual_adapter_in_memory(
    device_name: &str,
    fallback_snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    let mut ops = WindowsCcdAttachOps {
        device_name,
        fallback_snapshot,
        width,
        height,
        refresh_hz,
        last_ccd: None,
        wait_event: WaitEventGuard::new(),
    };
    let tier = execute_virtual_display_attach(&mut ops, device_name, CcdAttachPolicy::DEFAULT)?;
    tracing::info!(device = %device_name, ?tier, "虚拟显示器已通过内存态策略附着到桌面");
    Ok(())
}

/// 查询单条 CCD 路径源端对应的 GDI 设备名（如 `\\.\DISPLAY1`）。
#[cfg(windows)]
pub(crate) fn source_gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `src_name.header` 已填写精确类型与结构体字节数。
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) };
    if rc != ERROR_SUCCESS.0 as i32 {
        return None;
    }
    Some(utf16_null_terminated(&src_name.viewGdiDeviceName))
}

/// 将匹配目标 GDI 设备名的所有活跃 CCD 路径源坐标更新为 `(x, y)`。
#[cfg(windows)]
fn move_gdi_paths(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &mut [DISPLAYCONFIG_MODE_INFO],
    dev: &str,
    x: i32,
    y: i32,
) -> bool {
    let mut hit = false;
    for path in paths {
        if source_gdi_name(path).is_some_and(|g| g.eq_ignore_ascii_case(dev)) {
            set_source_mode_position(modes, path, x, y);
            hit = true;
        }
    }
    hit
}

/// 非 Windows 平台占位：拒绝调用 Windows CCD/IddCx 虚拟屏激活。
#[cfg(not(windows))]
pub(crate) fn activate_windows_virtual_adapter(
    _: &DisplayAdapterInfo,
    _: &DisplayTopologySnapshot,
    _: u32,
    _: u32,
    _: u16,
    _: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    Err(ccd_err("非 Windows 不支持 CCD/IddCx 激活"))
}
/// 非 Windows 平台占位：拒绝调用 Windows CCD 物理屏信号关断。
#[cfg(not(windows))]
pub(crate) fn blank_physical_displays_keep_virtual_ccd(
    _: &str,
    _: u32,
    _: &[String],
) -> Result<(), InfraError> {
    Err(ccd_err("非 Windows 不支持 CCD 熄屏"))
}
/// 非 Windows 平台空操作：虚拟屏分离在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn detach_windows_virtual_adapter(_: &str) -> Result<(), InfraError> {
    Ok(())
}
/// 非 Windows 平台空操作：拓扑快照恢复在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_snapshot(
    _: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    Ok(())
}
/// 非 Windows 平台空操作：三级保底拓扑恢复在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_with_ccd(
    _: &DisplayTopologySnapshot,
    _: Option<&CcdActiveTopologySnapshot>,
    _: &[String],
) -> Result<(), InfraError> {
    Ok(())
}
