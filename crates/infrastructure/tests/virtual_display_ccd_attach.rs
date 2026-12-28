//! Windows 虚拟显示器内存态附着桌面（Issue #72）纯逻辑分类、坐标计算与三级零注册表编排状态机回归测试。
//!
//! 全部用例基于确定性内存桩实现零 `sleep` 执行，在 Windows/macOS/Linux 三端均可直接运行。
//!
//! @author kongweiguang

use std::{collections::VecDeque, time::Duration};

use nndesk_infrastructure::{
    CcdAttachCandidate, CcdAttachLookup, CcdAttachOps, CcdAttachPolicy, CcdAttachTier, InfraError,
    classify_ccd_attach_candidates, compute_attach_position, execute_virtual_display_attach,
};

/// 构造统一的测试错误值，简化各阶段失败桩定义。
fn mock_err(msg: &str) -> InfraError {
    InfraError::VirtualDisplay {
        reason: msg.to_owned(),
    }
}

/// 零 `sleep` 确定性附着操作桩，按预设队列回放 GDI 状态、CCD 探测与三级提交结果并记录完整调用轨迹。
struct FakeAttachOps {
    gdi_states: VecDeque<Result<bool, InfraError>>,
    gdi_fallback: Result<bool, InfraError>,
    probes: VecDeque<Result<CcdAttachLookup, InfraError>>,
    tier1_result: Result<(), InfraError>,
    tier2_result: Result<(), InfraError>,
    tier3_result: Result<(), InfraError>,
    tier1_calls: Vec<usize>,
    tier2_calls: Vec<usize>,
    tier3_calls: usize,
    wait_calls: usize,
    probe_calls: usize,
    gdi_calls: usize,
}

impl FakeAttachOps {
    /// 构造默认全部成功、GDI 始终未活跃的空测试桩。
    fn new() -> Self {
        Self {
            gdi_states: VecDeque::new(),
            gdi_fallback: Ok(false),
            probes: VecDeque::new(),
            tier1_result: Ok(()),
            tier2_result: Ok(()),
            tier3_result: Ok(()),
            tier1_calls: Vec::new(),
            tier2_calls: Vec::new(),
            tier3_calls: 0,
            wait_calls: 0,
            probe_calls: 0,
            gdi_calls: 0,
        }
    }

    /// 预置 GDI 活跃态回放序列，队列耗尽后沿用 `gdi_fallback`。
    fn with_gdi_states(
        mut self,
        states: impl IntoIterator<Item = Result<bool, InfraError>>,
    ) -> Self {
        self.gdi_states = states.into_iter().collect();
        self
    }

    /// 预置 CCD 探测结果序列，队列耗尽后返回最后一次状态或 `Unavailable`。
    fn with_probes(
        mut self,
        probes: impl IntoIterator<Item = Result<CcdAttachLookup, InfraError>>,
    ) -> Self {
        self.probes = probes.into_iter().collect();
        self
    }
}

impl CcdAttachOps for FakeAttachOps {
    /// 回放一次 GDI 活跃态查询并累计调用次数。
    fn is_gdi_active(&mut self) -> Result<bool, InfraError> {
        self.gdi_calls += 1;
        match self.gdi_states.pop_front() {
            Some(state) => state,
            None => match &self.gdi_fallback {
                Ok(v) => Ok(*v),
                Err(e) => Err(mock_err(&e.to_string())),
            },
        }
    }

    /// 回放一次 CCD 路径分类查询并累计调用次数。
    fn probe_ccd_attachable(&mut self) -> Result<CcdAttachLookup, InfraError> {
        self.probe_calls += 1;
        self.probes
            .pop_front()
            .unwrap_or(Ok(CcdAttachLookup::Unavailable))
    }

    /// 记录 Tier 1 调用路径下标并返回预设结果。
    fn apply_ccd_with_explicit_source_mode(&mut self, path_index: usize) -> Result<(), InfraError> {
        self.tier1_calls.push(path_index);
        self.tier1_result
            .as_ref()
            .copied()
            .map_err(|e| mock_err(&e.to_string()))
    }

    /// 记录 Tier 2 调用路径下标并返回预设结果。
    fn apply_ccd_modeless_topology(&mut self, path_index: usize) -> Result<(), InfraError> {
        self.tier2_calls.push(path_index);
        self.tier2_result
            .as_ref()
            .copied()
            .map_err(|e| mock_err(&e.to_string()))
    }

    /// 记录 Tier 3 调用次数并返回预设结果。
    fn apply_gdi_positioned_in_memory(&mut self) -> Result<(), InfraError> {
        self.tier3_calls += 1;
        self.tier3_result
            .as_ref()
            .copied()
            .map_err(|e| mock_err(&e.to_string()))
    }

    /// 仅统计等待次数，杜绝测试中发生真实线程睡眠。
    fn wait_step(&mut self, _step: Duration) {
        self.wait_calls += 1;
    }
}

/// 构造用于测试的快速策略，缩短计数上限同时完整验证轮询与确认语义。
fn fast_policy(poll: usize, settle: usize) -> CcdAttachPolicy {
    CcdAttachPolicy {
        ccd_poll_max_attempts: poll,
        settle_max_attempts: settle,
        poll_interval: Duration::from_millis(1),
    }
}

#[test]
fn classify_candidates_prioritizes_active_and_filters_conflicts() {
    // 若已存在活跃且匹配目标设备的路径，必须优先返回 AlreadyActive 而非挑选其他空闲路径。
    let already = [
        CcdAttachCandidate {
            active: false,
            target_available: true,
            source_busy: false,
            target_busy: false,
            gdi_matched: true,
        },
        CcdAttachCandidate {
            active: true,
            target_available: true,
            source_busy: false,
            target_busy: false,
            gdi_matched: true,
        },
    ];
    assert_eq!(
        classify_ccd_attach_candidates(&already),
        CcdAttachLookup::AlreadyActive
    );

    // 跳过 target_available=false、source_busy=true、target_busy=true 与 gdi_matched=false。
    let mixed = [
        CcdAttachCandidate {
            active: false,
            target_available: false,
            source_busy: false,
            target_busy: false,
            gdi_matched: true,
        },
        CcdAttachCandidate {
            active: false,
            target_available: true,
            source_busy: true,
            target_busy: false,
            gdi_matched: true,
        },
        CcdAttachCandidate {
            active: false,
            target_available: true,
            source_busy: false,
            target_busy: true,
            gdi_matched: true,
        },
        CcdAttachCandidate {
            active: false,
            target_available: true,
            source_busy: false,
            target_busy: false,
            gdi_matched: false,
        },
        CcdAttachCandidate {
            active: false,
            target_available: true,
            source_busy: false,
            target_busy: false,
            gdi_matched: true,
        },
    ];
    assert_eq!(
        classify_ccd_attach_candidates(&mixed),
        CcdAttachLookup::Attachable(4)
    );

    // 全部候选不可用时返回 Unavailable。
    assert_eq!(
        classify_ccd_attach_candidates(&mixed[..4]),
        CcdAttachLookup::Unavailable
    );
    assert_eq!(
        classify_ccd_attach_candidates(&[]),
        CcdAttachLookup::Unavailable
    );
}

#[test]
fn compute_attach_position_handles_headless_zero_width_and_multi_monitor() {
    // 无头主机（空列表）与仅含零宽条目必须落在 (0, 0)。
    assert_eq!(compute_attach_position(&[]), (0, 0));
    assert_eq!(compute_attach_position(&[(100, 50, 0, 1080)]), (0, 0));

    // 单屏落在右侧边缘且保持 y 对齐。
    assert_eq!(compute_attach_position(&[(0, 0, 1920, 1080)]), (1920, 0));

    // 多屏含负坐标左副屏时选择最右边缘。
    assert_eq!(
        compute_attach_position(&[(-1920, 100, 1920, 1080), (0, 0, 2560, 1440)]),
        (2560, 0)
    );

    // 两个活跃屏并列最右边缘时选择较小的 y 坐标以维持顶端对齐。
    assert_eq!(
        compute_attach_position(&[(0, 200, 1920, 1080), (0, -50, 1920, 1080)]),
        (1920, -50)
    );

    // 不同 (x, width) 组合但 right_x 同为 1100 且 y 均为正值时，仍取较小 y。
    assert_eq!(
        compute_attach_position(&[(100, 300, 1000, 800), (0, 120, 1100, 800)]),
        (1100, 120)
    );

    // 极端大坐标不触发整数溢出。
    assert_eq!(
        compute_attach_position(&[(i32::MAX - 10, 0, 100, 100)]),
        (i32::MAX, 0)
    );
}

#[test]
fn already_active_gdi_returns_immediately_without_apply_calls() {
    let mut ops = FakeAttachOps::new().with_gdi_states([Ok(true)]);
    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(5, 3))
        .expect("初始 GDI 已活跃应直接成功");
    assert_eq!(tier, CcdAttachTier::AlreadyActive);
    assert_eq!(ops.probe_calls, 0);
    assert!(ops.tier1_calls.is_empty());
    assert!(ops.tier2_calls.is_empty());
    assert_eq!(ops.tier3_calls, 0);
}

#[test]
fn polls_transient_unavailable_then_attaches_via_tier1() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(false), Ok(false), Ok(true)])
        .with_probes([
            Ok(CcdAttachLookup::Unavailable),
            Ok(CcdAttachLookup::Unavailable),
            Ok(CcdAttachLookup::Attachable(2)),
        ]);
    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(5, 3))
        .expect("瞬态未就绪恢复后 Tier 1 应成功");
    assert_eq!(tier, CcdAttachTier::CcdWithExplicitSourceMode);
    assert_eq!(ops.probe_calls, 3);
    assert_eq!(ops.tier1_calls, vec![2]);
    assert!(ops.tier2_calls.is_empty());
    assert_eq!(ops.tier3_calls, 0);
    assert_eq!(ops.wait_calls, 2);
}

#[test]
fn falls_back_to_tier2_when_tier1_errors() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(true)])
        .with_probes([Ok(CcdAttachLookup::Attachable(1))]);
    ops.tier1_result = Err(mock_err("SetDisplayConfig 87"));

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(3, 2))
        .expect("Tier 1 失败后应自动升级到 Tier 2 成功");
    assert_eq!(tier, CcdAttachTier::CcdModeLessTopology);
    assert_eq!(ops.tier1_calls, vec![1]);
    assert_eq!(ops.tier2_calls, vec![1]);
    assert_eq!(ops.tier3_calls, 0);
}

#[test]
fn escalates_to_tier2_when_tier1_returns_ok_but_gdi_stays_inactive() {
    // 第 1 次 GDI 查询为阶段 A；第 2、3 次为 Tier 1 settle 确认失败；第 4 次为 Tier 2 settle 成功。
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(false), Ok(false), Ok(true)])
        .with_probes([Ok(CcdAttachLookup::Attachable(3))]);

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(3, 2))
        .expect("Tier 1 假成功应被后置 GDI 核验拦截并升级到 Tier 2");
    assert_eq!(tier, CcdAttachTier::CcdModeLessTopology);
    assert_eq!(ops.tier1_calls, vec![3]);
    assert_eq!(ops.tier2_calls, vec![3]);
    assert_eq!(ops.tier3_calls, 0);
}

#[test]
fn falls_back_to_tier3_when_tier1_and_tier2_fail() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(true)])
        .with_probes([Ok(CcdAttachLookup::Attachable(0))]);
    ops.tier1_result = Err(mock_err("tier1 fail"));
    ops.tier2_result = Err(mock_err("tier2 fail"));

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(3, 2))
        .expect("Tier 1/2 均失败后 Tier 3 应成功");
    assert_eq!(tier, CcdAttachTier::GdiPositionedInMemory);
    assert_eq!(ops.tier1_calls, vec![0]);
    assert_eq!(ops.tier2_calls, vec![0]);
    assert_eq!(ops.tier3_calls, 1);
}

#[test]
fn falls_back_to_tier3_when_ccd_poll_times_out_unavailable() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(false), Ok(false), Ok(true)])
        .with_probes([
            Ok(CcdAttachLookup::Unavailable),
            Ok(CcdAttachLookup::Unavailable),
            Ok(CcdAttachLookup::Unavailable),
        ]);

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(3, 2))
        .expect("CCD 轮询超时后应自动走 Tier 3 兜底");
    assert_eq!(tier, CcdAttachTier::GdiPositionedInMemory);
    assert_eq!(ops.probe_calls, 3);
    assert!(ops.tier1_calls.is_empty());
    assert!(ops.tier2_calls.is_empty());
    assert_eq!(ops.tier3_calls, 1);
}

#[test]
fn falls_back_immediately_to_tier3_when_ccd_probe_errors() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(true)])
        .with_probes([Err(mock_err("QueryDisplayConfig 50"))]);

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(10, 2))
        .expect("CCD 硬错误应停止盲轮询并直达 Tier 3");
    assert_eq!(tier, CcdAttachTier::GdiPositionedInMemory);
    assert_eq!(ops.probe_calls, 1);
    assert!(ops.tier1_calls.is_empty());
    assert!(ops.tier2_calls.is_empty());
    assert_eq!(ops.tier3_calls, 1);
}

#[test]
fn falls_back_to_tier3_when_ccd_reports_already_active_but_gdi_remains_inactive() {
    // 阶段 A: gdi=false -> probe=AlreadyActive -> confirm_active(false, false) -> 跳过 Tier1/2 直达 Tier 3 -> gdi=true。
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(false), Ok(false), Ok(true)])
        .with_probes([Ok(CcdAttachLookup::AlreadyActive)]);

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY5", fast_policy(4, 2))
        .expect("CCD 假活跃且 GDI 未附着应回退到 Tier 3");
    assert_eq!(tier, CcdAttachTier::GdiPositionedInMemory);
    assert!(ops.tier1_calls.is_empty());
    assert!(ops.tier2_calls.is_empty());
    assert_eq!(ops.tier3_calls, 1);
}

#[test]
fn returns_diagnostic_error_when_all_tiers_fail_or_never_attach() {
    // 场景 A：全部层级显式报错。
    let mut ops_err = FakeAttachOps::new()
        .with_gdi_states([Ok(false)])
        .with_probes([Ok(CcdAttachLookup::Attachable(0))]);
    ops_err.tier1_result = Err(mock_err("t1_boom"));
    ops_err.tier2_result = Err(mock_err("t2_boom"));
    ops_err.tier3_result = Err(mock_err("t3_boom"));

    let err = execute_virtual_display_attach(&mut ops_err, r"\\.\DISPLAY5", fast_policy(2, 1))
        .expect_err("全部层级失败必须返回 Err 绝不吞错");
    let msg = err.to_string();
    assert!(msg.contains(r"\\.\DISPLAY5"), "错误应含设备名: {msg}");
    assert!(msg.contains("t1_boom"), "错误应含 Tier1 诊断: {msg}");
    assert!(msg.contains("t2_boom"), "错误应含 Tier2 诊断: {msg}");
    assert!(msg.contains("t3_boom"), "错误应含 Tier3 诊断: {msg}");

    // 场景 B：全部层级返回 Ok(()) 但 GDI 始终未附着桌面。
    let mut ops_silent = FakeAttachOps::new().with_probes([Ok(CcdAttachLookup::Attachable(0))]);
    let silent_err =
        execute_virtual_display_attach(&mut ops_silent, r"\\.\DISPLAY6", fast_policy(2, 2))
            .expect_err("假成功但 GDI 始终未附着必须返回 Err");
    let silent_msg = silent_err.to_string();
    assert!(
        silent_msg.contains("Tier1"),
        "应含 Tier1 诊断: {silent_msg}"
    );
    assert!(
        silent_msg.contains("Tier2"),
        "应含 Tier2 诊断: {silent_msg}"
    );
    assert!(
        silent_msg.contains("Tier3"),
        "应含 Tier3 诊断: {silent_msg}"
    );
}

#[test]
fn zero_attempt_policy_clamps_to_at_least_one_check() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(true)])
        .with_probes([Ok(CcdAttachLookup::Attachable(7))]);

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY9", fast_policy(0, 0))
        .expect("零上限策略应钳制为至少 1 次检查而不静默跳过");
    assert_eq!(tier, CcdAttachTier::CcdWithExplicitSourceMode);
    assert_eq!(ops.probe_calls, 1);
    assert_eq!(ops.tier1_calls, vec![7]);
    assert!(ops.gdi_calls >= 2);
}

#[test]
fn falls_back_to_tier3_when_tier1_errors_and_tier2_returns_ok_but_stays_inactive() {
    // 阶段 A: gdi=false -> Attachable(4)；Tier1 返回 Err；Tier2 返回 Ok 但 settle(false, false)；Tier3 Ok 且 gdi=true。
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Ok(false), Ok(false), Ok(true)])
        .with_probes([Ok(CcdAttachLookup::Attachable(4))]);
    ops.tier1_result = Err(mock_err("tier1_invalid_param"));

    let tier = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY8", fast_policy(3, 2))
        .expect("Tier1 报错且 Tier2 假成功未活跃时应落入 Tier3 成功");
    assert_eq!(tier, CcdAttachTier::GdiPositionedInMemory);
    assert_eq!(ops.tier1_calls, vec![4]);
    assert_eq!(ops.tier2_calls, vec![4]);
    assert_eq!(ops.tier3_calls, 1);
}

#[test]
fn preserves_gdi_confirm_error_message_when_all_tiers_fail() {
    let mut ops = FakeAttachOps::new()
        .with_gdi_states([Ok(false), Err(mock_err("enum_gdi_failed"))])
        .with_probes([Ok(CcdAttachLookup::Attachable(0))]);
    ops.tier2_result = Err(mock_err("tier2_denied"));
    ops.tier3_result = Err(mock_err("tier3_failed"));

    let err = execute_virtual_display_attach(&mut ops, r"\\.\DISPLAY7", fast_policy(1, 1))
        .expect_err("确认 GDI 状态持续报错且后续层级失败必须返回 Err");
    let msg = err.to_string();
    assert!(
        msg.contains("enum_gdi_failed"),
        "错误链应保留 confirm_active GDI 根因: {msg}"
    );
    assert!(
        msg.contains("tier2_denied"),
        "错误链应保留 Tier2 原因: {msg}"
    );
    assert!(
        msg.contains("tier3_failed"),
        "错误链应保留 Tier3 原因: {msg}"
    );
}
