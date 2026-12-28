//! Windows 虚拟显示器内存态附着桌面（`DISPLAY_DEVICE_ATTACHED_TO_DESKTOP`）的跨平台纯逻辑与分级编排状态机。
//!
//! 根因治本约束：
//! - 严禁依赖任何注册表持久化标志（不含 `SDC_SAVE_TO_DATABASE`、`CDS_UPDATEREGISTRY`、`CDS_NORESET`）；
//! - 严格区分「目标路径已活跃」「存在可附着路径」「暂无可用路径」，消除多 IddCx 驱动环境下静默吞错；
//! - 路径筛选同时校验 `source_busy` 与 `target_busy`，避免复用已被占用的 `sourceId`/`targetId` 导致 CCD 拒绝；
//! - 零 Win32 依赖，确保 Windows/macOS/Linux 三端干净编译并支持确定性无 sleep 单元测试。
//!
//! @author kongweiguang

use std::time::Duration;

use crate::error::InfraError;

/// 从 `QDC_ALL_PATHS` 提取的单条 CCD 路径附着候选摘要（跨平台纯数据结构）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CcdAttachCandidate {
    /// 路径当前是否已置 `DISPLAYCONFIG_PATH_ACTIVE`。
    pub active: bool,
    /// 目标监视器输出当前是否就绪（`targetInfo.targetAvailable`）。
    pub target_available: bool,
    /// 同 `(sourceInfo.adapterId, sourceInfo.id)` 是否已被其他活跃路径占用。
    pub source_busy: bool,
    /// 同 `(targetInfo.adapterId, targetInfo.id)` 是否已被其他活跃路径占用。
    pub target_busy: bool,
    /// 该路径源端 GDI 设备名是否与目标虚拟显示器匹配。
    pub gdi_matched: bool,
}

/// 目标虚拟显示器在 `QDC_ALL_PATHS` 中的可用性分类结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CcdAttachLookup {
    /// 目标设备在 CCD 视图中已存在活跃路径。
    AlreadyActive,
    /// 找到首个无源/目标冲突且已就绪的未附着路径下标。
    Attachable(usize),
    /// 暂无匹配且可安全附着的路径（如 PnP 刚启用导致 `targetAvailable` 瞬态为 `false`）。
    Unavailable,
}

/// 内存态附着虚拟显示器最终命中的成功层级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CcdAttachTier {
    /// 目标设备已处于桌面活跃拓扑，无需重复提交。
    AlreadyActive,
    /// Tier 1：携带显式新 `DISPLAYCONFIG_SOURCE_MODE` 的 CCD 附着。
    CcdWithExplicitSourceMode,
    /// Tier 2：所有路径模式索引置无效、交由内核分配模式的无模式表 CCD 拓扑提交。
    CcdModeLessTopology,
    /// Tier 3：带显式 `DM_POSITION` 的 GDI `ChangeDisplaySettingsExW(CDS_TYPE(0))` 定位附着兜底。
    GdiPositionedInMemory,
}

/// 有界轮询与附着后活跃确认策略参数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CcdAttachPolicy {
    /// 阶段 A 轮询 CCD 就绪的最大尝试次数（运行时钳制为至少 1 次）。
    pub ccd_poll_max_attempts: usize,
    /// 每次提交附着后等待 GDI `ATTACHED_TO_DESKTOP` 生效的最大确认次数（运行时钳制为至少 1 次）。
    pub settle_max_attempts: usize,
    /// 相邻两次轮询或确认之间的等待间隔。
    pub poll_interval: Duration,
}

impl CcdAttachPolicy {
    /// 生产默认策略：800ms 轮询就绪窗口 + 400ms 附着后活跃确认窗口。
    pub const DEFAULT: Self = Self {
        ccd_poll_max_attempts: 20,
        settle_max_attempts: 10,
        poll_interval: Duration::from_millis(40),
    };
}

impl Default for CcdAttachPolicy {
    /// 返回生产默认的内存态附着轮询与确认策略。
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// 底层显示附着操作抽象：生产环境对接 Win32 CCD/GDI，测试环境注入确定性故障序列。
pub trait CcdAttachOps {
    /// 查询目标设备当前在 GDI 视角下是否已附着桌面（`DISPLAY_DEVICE_ATTACHED_TO_DESKTOP`）。
    fn is_gdi_active(&mut self) -> Result<bool, InfraError>;
    /// 查询 `QDC_ALL_PATHS` 并分类目标设备的可附着状态。
    fn probe_ccd_attachable(&mut self) -> Result<CcdAttachLookup, InfraError>;
    /// Tier 1：为新激活路径附加显式 `DISPLAYCONFIG_SOURCE_MODE` 后提交 CCD 拓扑。
    fn apply_ccd_with_explicit_source_mode(&mut self, path_index: usize) -> Result<(), InfraError>;
    /// Tier 2：清空所有活跃路径模式索引，提交 `modes = None` 的无模式表 CCD 拓扑。
    fn apply_ccd_modeless_topology(&mut self, path_index: usize) -> Result<(), InfraError>;
    /// Tier 3：使用带显式 `DM_POSITION` 的零注册表 GDI 调用定位附着桌面。
    fn apply_gdi_positioned_in_memory(&mut self) -> Result<(), InfraError>;
    /// 在两次有界轮询或活跃确认之间让出时间片。
    fn wait_step(&mut self, step: Duration);
}

/// 从 `QDC_ALL_PATHS` 候选切片中分类目标虚拟显示器的附着状态。
///
/// 优先判定 `AlreadyActive`，确保调用方不会重复激活已在 CCD 中活跃的路径；
/// 筛选未附着路径时同时排除 `source_busy` 与 `target_busy`，规避多 IddCx 拓扑下的路由冲突。
pub fn classify_ccd_attach_candidates(candidates: &[CcdAttachCandidate]) -> CcdAttachLookup {
    if candidates.iter().any(|c| c.active && c.gdi_matched) {
        return CcdAttachLookup::AlreadyActive;
    }
    match candidates.iter().position(|c| {
        !c.active && c.target_available && !c.source_busy && !c.target_busy && c.gdi_matched
    }) {
        Some(idx) => CcdAttachLookup::Attachable(idx),
        None => CcdAttachLookup::Unavailable,
    }
}

/// 计算新附着虚拟显示器的桌面坐标 `(x, y)`，避免与现有活跃屏重叠并兼容无头主机。
///
/// 无头主机（无 `width > 0` 的活跃屏）必须落在 `(0, 0)` 才能被桌面正常接管；
/// 多屏环境下置于最右边缘 `(right_x, top_y)`，当右边缘并列时选择较小的 `y` 以保持顶端对齐。
pub fn compute_attach_position(active_rects: &[(i32, i32, u32, u32)]) -> (i32, i32) {
    let right_x = |x: i32, width: u32| x.saturating_add(i32::try_from(width).unwrap_or(i32::MAX));
    active_rects
        .iter()
        .copied()
        .filter(|&(_, _, width, _)| width > 0)
        .max_by(|&(ax, ay, aw, _), &(bx, by, bw, _)| {
            right_x(ax, aw)
                .cmp(&right_x(bx, bw))
                .then_with(|| by.cmp(&ay))
        })
        .map(|(x, y, width, _)| (right_x(x, width), y))
        .unwrap_or((0, 0))
}

/// 在有界窗口内复核目标设备是否真正进入 GDI `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP` 状态。
///
/// 即使 `SetDisplayConfig` 或 `ChangeDisplaySettingsExW` 返回成功，多 IddCx 驱动下桌面附着仍可能
/// 异步完成或被驱动静默拒绝；仅返回 `Ok(true)` 才视为该层级真正成功，失败时保留最后一次错误文本。
fn confirm_active<O: CcdAttachOps>(ops: &mut O, policy: CcdAttachPolicy) -> Result<bool, String> {
    let max_attempts = policy.settle_max_attempts.max(1);
    let mut last_err: Option<String> = None;
    for attempt in 0..max_attempts {
        match ops.is_gdi_active() {
            Ok(true) => return Ok(true),
            Ok(false) => last_err = None,
            Err(err) => last_err = Some(err.to_string()),
        }
        if attempt + 1 < max_attempts {
            ops.wait_step(policy.poll_interval);
        }
    }
    match last_err {
        Some(msg) => Err(msg),
        None => Ok(false),
    }
}

/// 按「有界轮询就绪 + 有序三级零注册表附着 + 后置 GDI 活跃核验」执行虚拟显示器内存态附着。
///
/// 设计约束与取舍：
/// - `ccd_poll_max_attempts` 与 `settle_max_attempts` 为 0 时安全钳制为 1，防止配置边界导致静默跳过；
/// - 阶段 A 若遇到 `probe_ccd_attachable` 硬错误则立即跳过盲轮询直达 Tier 3，缩短失败恢复延迟；
/// - 所有层级均失败或虽返回 `Ok(())` 但 GDI 仍未附着桌面时，汇总全部阶段诊断返回 `Err`，绝不吞错。
pub fn execute_virtual_display_attach<O: CcdAttachOps>(
    ops: &mut O,
    device_name: &str,
    policy: CcdAttachPolicy,
) -> Result<CcdAttachTier, InfraError> {
    let mut errors: Vec<String> = Vec::new();
    let poll_attempts = policy.ccd_poll_max_attempts.max(1);
    let mut attach_idx: Option<usize> = None;
    let mut last_gdi_err: Option<String> = None;

    // 阶段 A：有界轮询目标设备的 GDI 活跃态与 CCD 路径就绪态。
    for attempt in 0..poll_attempts {
        match ops.is_gdi_active() {
            Ok(true) => return Ok(CcdAttachTier::AlreadyActive),
            Ok(false) => last_gdi_err = None,
            Err(err) => last_gdi_err = Some(err.to_string()),
        }
        match ops.probe_ccd_attachable() {
            Ok(CcdAttachLookup::AlreadyActive) => match confirm_active(ops, policy) {
                Ok(true) => return Ok(CcdAttachTier::AlreadyActive),
                Ok(false) => {
                    errors.push("CCD 已标记活跃但 GDI 仍未附着桌面".to_owned());
                    attach_idx = None;
                    break;
                }
                Err(msg) => {
                    errors.push(format!("CCD 已标记活跃但确认 GDI 状态失败: {msg}"));
                    attach_idx = None;
                    break;
                }
            },
            Ok(CcdAttachLookup::Attachable(idx)) => {
                attach_idx = Some(idx);
                break;
            }
            Ok(CcdAttachLookup::Unavailable) => {
                if attempt + 1 < poll_attempts {
                    ops.wait_step(policy.poll_interval);
                } else {
                    errors.push("轮询超时仍无可用 CCD 路径".to_owned());
                }
            }
            Err(err) => {
                errors.push(format!("CCD 查询失败: {err}"));
                attach_idx = None;
                break;
            }
        }
    }
    if attach_idx.is_none()
        && let Some(msg) = last_gdi_err
    {
        errors.push(format!("轮询期间 GDI 活跃态查询失败: {msg}"));
    }

    // 阶段 B：有序三级零注册表附着 + 每级后置活跃核验。
    if let Some(idx) = attach_idx {
        match ops.apply_ccd_with_explicit_source_mode(idx) {
            Ok(()) => match confirm_active(ops, policy) {
                Ok(true) => return Ok(CcdAttachTier::CcdWithExplicitSourceMode),
                Ok(false) => {
                    errors.push("Tier1(CCD 显式源模式) 返回成功但设备仍未附着桌面".to_owned())
                }
                Err(msg) => errors.push(format!(
                    "Tier1(CCD 显式源模式) 返回成功但确认 GDI 状态失败: {msg}"
                )),
            },
            Err(err) => errors.push(format!("Tier1(CCD 显式源模式) 调用失败: {err}")),
        }

        match ops.apply_ccd_modeless_topology(idx) {
            Ok(()) => match confirm_active(ops, policy) {
                Ok(true) => return Ok(CcdAttachTier::CcdModeLessTopology),
                Ok(false) => {
                    errors.push("Tier2(CCD 无模式拓扑) 返回成功但设备仍未附着桌面".to_owned())
                }
                Err(msg) => errors.push(format!(
                    "Tier2(CCD 无模式拓扑) 返回成功但确认 GDI 状态失败: {msg}"
                )),
            },
            Err(err) => errors.push(format!("Tier2(CCD 无模式拓扑) 调用失败: {err}")),
        }
    }

    match ops.apply_gdi_positioned_in_memory() {
        Ok(()) => match confirm_active(ops, policy) {
            Ok(true) => return Ok(CcdAttachTier::GdiPositionedInMemory),
            Ok(false) => {
                errors.push("Tier3(GDI 定位内存态附着) 返回成功但设备仍未附着桌面".to_owned())
            }
            Err(msg) => errors.push(format!(
                "Tier3(GDI 定位内存态附着) 返回成功但确认 GDI 状态失败: {msg}"
            )),
        },
        Err(err) => errors.push(format!("Tier3(GDI 定位内存态附着) 调用失败: {err}")),
    }

    Err(InfraError::VirtualDisplay {
        reason: format!(
            "内存态附着虚拟显示器 {device_name} 到桌面失败：{}",
            errors.join("；")
        ),
    })
}
