//! V3 非对称生日攻击两阶段调度器、预留 15% 控制通道与按公网 IP 去重端口置换。
//!
//! 关键设计约束（对齐设计文档第 3 节第 5、8 项）：
//! - **15% 控制通道预留**：`R_d = floor(0.85 * R)` 用于主动探测，`R - R_d` 预留给 Pong / 挑战 / 提名；
//! - **Tier 0 / 1 / 2+ 精确预算**：64/320/140/4200ms、128/512/200/4800ms、160/640/240/5500ms；
//! - **非对称生日两阶段**：困难端 Phase 1 严格先向**单个最佳已验证 EIM 稳定端点**每 socket 发 1 个 Ping；
//!   稳定端按 `warmup + signaling_skew + scheduling_jitter` 延迟起喷（绝不写死 350–500ms 盲睡，且期间保持收包活跃），
//!   再按公网 IP 交错喷射，每个 IP 使用独立置换种子 `seed ^ hash(ip)`；
//! - **`divisible_targets` 跨 IP 交错**：避免 IP#0 独占全部 64 个预测槽位；
//! - **单调节拍**：统一使用 `MissedTickBehavior::Skip` 消除漂移与突发补发。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use nndesk_domain::{EffectiveTraversalPlanV3, tier_budget_v3};

use crate::oob_punch_wire::{build_birthday_target_ports, build_stride_targets};

/// V3 peer-reflexive 已认证候选上限（从旧版 4 提升到 16，完整覆盖多出口 CGNAT）。
pub(crate) const MAX_PEER_REFLEXIVE: usize = 16;
/// 控制通道预留比例（分子/分母 = 15/100），保证高负载喷射下 Pong/提名/挑战仍即时发出。
pub(crate) const CONTROL_LANE_RESERVE_PCT: u32 = 15;
/// 稳定端估算起喷偏移中的调度抖动余量（毫秒）。
pub(crate) const DEFAULT_SCHEDULING_JITTER_MS: u64 = 35;
/// 默认未提供实测 RTT 时的信令偏移估算（毫秒）。
pub(crate) const DEFAULT_SIGNALING_SKEW_MS: u64 = 40;
/// 预测窗口默认槽位上限。
pub(crate) const MAX_DIVISIBLE_TARGETS: usize = 64;

/// 预计算的 V3 单轮时间与速率预算，确保 probing deadline 与 nomination grace 严格有界。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PunchTimingBudget {
    pub total_pps: u32,
    pub data_pps: u32,
    pub control_pps: u32,
    pub warmup_ms: u64,
    pub guess_ms: u64,
    pub margin_ms: u64,
    /// 稳定端在 AsymmetricBirthday 下的估算起喷偏移（保持收包活跃，绝不盲睡阻塞）。
    pub stable_start_delay: Duration,
    /// 主动探测阶段时长（不含 nomination grace）。
    pub probe_duration: Duration,
    /// 提名应答宽限时长（与 probe_duration 共同构成同一总墙钟上限）。
    pub nomination_grace: Duration,
    /// 单轮统一总墙钟时长上限。
    pub overall_duration: Duration,
}

/// 由总发送速率计算主动探测可用数据通道速率（预留 15% 控制通道）。
#[inline]
pub(crate) fn data_rate_pps(total_pps: u32) -> u32 {
    let clamped = total_pps.max(1);
    let data = (u64::from(clamped) * u64::from(100 - CONTROL_LANE_RESERVE_PCT)) / 100;
    (data as u32).max(1)
}

/// 计算 `count` 个包在 `rate_pps` 速率下所需的上取整毫秒数。
#[inline]
pub(crate) fn ceil_ms_for_packets(count: usize, rate_pps: u32) -> u64 {
    let r = u64::from(rate_pps.max(1));
    (count as u64).saturating_mul(1_000).div_ceil(r)
}

/// 为指定公网 IP 推导独立置换种子（`seed ^ hash(ip)`），杜绝多 IP 共享同一猜测端口排列。
pub(crate) fn per_ip_permutation_seed(base_seed: u64, ip: Ipv4Addr) -> u64 {
    let mut input = [0u8; 12];
    input[..8].copy_from_slice(&base_seed.to_be_bytes());
    input[8..12].copy_from_slice(&ip.octets());
    let digest = blake3::hash(&input);
    let ip_hash = u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap());
    base_seed ^ ip_hash
}

/// 按 Tier 0/1/2+ 预算与困难端实际 socket 数预计算整轮时间表。
pub(crate) fn compute_timing_budget(
    difficult_sockets: usize,
    stable_guesses: usize,
    total_pps: u32,
    probe_duration: Duration,
    nomination_grace: Duration,
    signaling_skew: Duration,
    is_asymmetric_birthday_stable: bool,
) -> PunchTimingBudget {
    let total_pps = total_pps.max(1);
    let data_pps = data_rate_pps(total_pps);
    let control_pps = total_pps.saturating_sub(data_pps).max(1);
    let warmup_ms = ceil_ms_for_packets(difficult_sockets.max(1), data_pps);
    let guess_ms = ceil_ms_for_packets(stable_guesses, data_pps);
    let probe_ms = probe_duration.as_millis() as u64;
    let margin_ms = probe_ms.saturating_sub(warmup_ms.saturating_add(guess_ms));

    let stable_start_delay = if is_asymmetric_birthday_stable && difficult_sockets > 1 {
        let skew_ms = if signaling_skew.is_zero() {
            DEFAULT_SIGNALING_SKEW_MS
        } else {
            signaling_skew.as_millis() as u64
        };
        let raw_delay = warmup_ms
            .saturating_add(skew_ms)
            .saturating_add(DEFAULT_SCHEDULING_JITTER_MS);
        // 留出猜测与至少半个宽限缓冲，防止估算偏移吃光探测窗口。
        let max_delay = probe_ms
            .saturating_sub(guess_ms.min(probe_ms / 2))
            .min(probe_ms / 2);
        Duration::from_millis(raw_delay.min(max_delay))
    } else {
        Duration::ZERO
    };

    PunchTimingBudget {
        total_pps,
        data_pps,
        control_pps,
        warmup_ms,
        guess_ms,
        margin_ms,
        stable_start_delay,
        probe_duration,
        nomination_grace,
        overall_duration: probe_duration.saturating_add(nomination_grace),
    }
}

/// 基于 `EffectiveTraversalPlanV3` 直接生成预计算时间预算。
pub(crate) fn compute_timing_budget_from_effective_v3(
    plan: &EffectiveTraversalPlanV3,
    initiator: bool,
    signaling_skew: Duration,
) -> PunchTimingBudget {
    let difficult_sockets = if plan.initiator_role == nndesk_domain::PunchRole::Difficult {
        usize::from(plan.initiator_sockets)
    } else {
        usize::from(plan.responder_sockets)
    };
    let my_role = plan.role_for(initiator);
    let is_asymmetric_birthday_stable = plan.strategy
        == nndesk_domain::TraversalStrategy::AsymmetricBirthday
        && my_role == nndesk_domain::PunchRole::Stable;
    compute_timing_budget(
        difficult_sockets,
        usize::from(plan.stable_guess_count),
        u32::from(plan.max_packets_per_sec),
        Duration::from_millis(u64::from(plan.probe_duration_ms)),
        Duration::from_millis(u64::from(plan.nomination_grace_ms)),
        signaling_skew,
        is_asymmetric_birthday_stable,
    )
}

/// 查询 V3 冻结档位对应的标准时间表（供调度器与回归测试核对算术一致性）。
#[allow(dead_code)]
pub(crate) fn tier_timing_summary(attempt_tier: u8) -> PunchTimingBudget {
    let b = tier_budget_v3(attempt_tier);
    compute_timing_budget(
        usize::from(b.difficult_sockets),
        usize::from(b.stable_guesses),
        u32::from(b.max_pps),
        Duration::from_millis(u64::from(b.probe_duration_ms)),
        Duration::from_millis(u64::from(nndesk_domain::DEFAULT_NOMINATION_GRACE_MS)),
        Duration::ZERO,
        false,
    )
}

/// 创建无漂移单调节拍器，严格使用 `MissedTickBehavior::Skip` 防止调度抖动触发突发发包风暴。
pub(crate) fn create_monotonic_ticker(interval: Duration) -> tokio::time::Interval {
    let safe_interval = interval.max(Duration::from_micros(500));
    let mut ticker = tokio::time::interval(safe_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker
}

/// 稳定端 `AsymmetricBirthday` 跨公网 IP 交错猜测目标生成，每个 IP 使用独立置换种子 `seed ^ hash(ip)`。
pub(crate) fn interleaved_birthday_targets(
    session_nonce: u64,
    total: usize,
    expansion_ips: &[Ipv4Addr],
) -> Vec<SocketAddr> {
    if total == 0 || expansion_ips.is_empty() {
        return Vec::new();
    }
    let ip_count = expansion_ips.len();
    // 每个 IP 至多分配 ceil(total / ip_count) 个互异猜测端口，随后轮询交错输出。
    let per_ip = total.div_ceil(ip_count);
    let per_ip_lists: Vec<(Ipv4Addr, Vec<u16>)> = expansion_ips
        .iter()
        .map(|&ip| {
            let ip_seed = per_ip_permutation_seed(session_nonce, ip);
            (ip, build_birthday_target_ports(ip_seed, per_ip))
        })
        .collect();

    let mut targets = Vec::with_capacity(total);
    let mut seen = HashSet::with_capacity(total);
    for round in 0..per_ip {
        for (ip, ports) in &per_ip_lists {
            if let Some(&port) = ports.get(round) {
                let addr = SocketAddr::new(IpAddr::V4(*ip), port);
                if seen.insert(addr) {
                    targets.push(addr);
                    if targets.len() >= total {
                        return targets;
                    }
                }
            }
        }
    }
    targets
}

/// 跨公网 IP 交错生成可预测端口目标，修复旧实现 IP#0 独占全部 64 个槽位的缺陷。
pub(crate) fn interleaved_divisible_targets(
    expansion_ips: &[Ipv4Addr],
    predicted_ports: &[u16],
    stride_fallback: Option<i32>,
    fallback_bases: &[SocketAddr],
    limit: usize,
) -> Vec<SocketAddr> {
    let cap = limit.min(MAX_DIVISIBLE_TARGETS);
    let mut targets = Vec::new();
    let mut seen = HashSet::new();

    if !predicted_ports.is_empty() && !expansion_ips.is_empty() {
        for &port in predicted_ports {
            if port == 0 {
                continue;
            }
            for &ip in expansion_ips {
                let addr = SocketAddr::new(IpAddr::V4(ip), port);
                if seen.insert(addr) {
                    targets.push(addr);
                    if targets.len() >= cap {
                        return targets;
                    }
                }
            }
        }
    }

    if targets.is_empty()
        && let Some(stride) = stride_fallback.filter(|s| *s != 0)
    {
        let per_base: Vec<Vec<SocketAddr>> = fallback_bases
            .iter()
            .map(|base| build_stride_targets(*base, stride, crate::oob_punch_wire::STRIDE_WINDOW))
            .collect();
        let max_len = per_base.iter().map(Vec::len).max().unwrap_or(0);
        for step in 0..max_len {
            for list in &per_base {
                if let Some(&addr) = list.get(step)
                    && seen.insert(addr)
                {
                    targets.push(addr);
                    if targets.len() >= cap {
                        return targets;
                    }
                }
            }
        }
    }
    targets
}

/// 构建困难端 `AsymmetricBirthday` 两阶段序列：
/// - Phase 1：每个池 socket 严格先向**单个最佳已验证 EIM 稳定端点**发送 1 个 Ping；
/// - Phase 2：补齐次要稳定端点与低频直连候选探测。
pub(crate) fn build_two_phase_difficult_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    pool: &[usize],
    stable_targets: &[SocketAddr],
) {
    if pool.is_empty() || stable_targets.is_empty() {
        sequence.extend_from_slice(direct_pairs);
        return;
    }

    // Phase 1: 每个 socket 仅发 1 个 Ping 到单个最佳已验证稳定端点，第一时间撑开全部映射。
    let best_target = stable_targets[0];
    for &socket in pool {
        sequence.push((socket, best_target));
    }

    // Phase 2: 覆盖次要稳定端点、低频直连候选与重复保活。
    let secondary_targets = &stable_targets[1..];
    if !secondary_targets.is_empty() {
        for &target in secondary_targets {
            for &socket in pool {
                sequence.push((socket, target));
            }
        }
    }
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    let mut emitted = 0usize;
    for _round in 0..3 {
        for &socket in pool {
            for &target in stable_targets {
                if !direct_pairs.is_empty() && emitted % 32 == 31 {
                    sequence.push(direct_pairs[(emitted / 32) % direct_pairs.len()]);
                }
                sequence.push((socket, target));
                emitted += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_budgets_match_design_doc_exact_arithmetic() {
        let t0 = tier_timing_summary(0);
        assert_eq!(
            (
                t0.total_pps,
                t0.data_pps,
                t0.warmup_ms,
                t0.guess_ms,
                t0.margin_ms
            ),
            (140, 119, 538, 2690, 972)
        );

        let t1 = tier_timing_summary(1);
        assert_eq!(
            (
                t1.total_pps,
                t1.data_pps,
                t1.warmup_ms,
                t1.guess_ms,
                t1.margin_ms
            ),
            (200, 170, 753, 3012, 1035)
        );

        let t2 = tier_timing_summary(2);
        assert_eq!(
            (
                t2.total_pps,
                t2.data_pps,
                t2.warmup_ms,
                t2.guess_ms,
                t2.margin_ms
            ),
            (240, 204, 785, 3138, 1577)
        );
    }

    #[test]
    fn interleaved_birthday_uses_distinct_per_ip_permutations() {
        let ip1: Ipv4Addr = "198.51.100.1".parse().unwrap();
        let ip2: Ipv4Addr = "198.51.100.2".parse().unwrap();
        let targets = interleaved_birthday_targets(0xdead_beef, 16, &[ip1, ip2]);
        assert_eq!(targets.len(), 16);
        // 交错输出：偶数位 ip1，奇数位 ip2
        assert_eq!(targets[0].ip(), IpAddr::V4(ip1));
        assert_eq!(targets[1].ip(), IpAddr::V4(ip2));
        let p1: Vec<u16> = targets
            .iter()
            .filter(|a| a.ip() == IpAddr::V4(ip1))
            .map(|a| a.port())
            .collect();
        let p2: Vec<u16> = targets
            .iter()
            .filter(|a| a.ip() == IpAddr::V4(ip2))
            .map(|a| a.port())
            .collect();
        assert_ne!(p1, p2, "不同公网 IP 必须使用独立端口置换种子");
    }

    #[test]
    fn divisible_targets_interleave_across_public_ips() {
        let ip1: Ipv4Addr = "198.51.100.1".parse().unwrap();
        let ip2: Ipv4Addr = "198.51.100.2".parse().unwrap();
        let ports: Vec<u16> = (4000..4064).collect();
        let targets = interleaved_divisible_targets(&[ip1, ip2], &ports, None, &[], 64);
        assert_eq!(targets.len(), 64);
        let c1 = targets.iter().filter(|a| a.ip() == IpAddr::V4(ip1)).count();
        let c2 = targets.iter().filter(|a| a.ip() == IpAddr::V4(ip2)).count();
        assert_eq!(c1, 32);
        assert_eq!(c2, 32);
    }

    #[test]
    fn difficult_phase_one_targets_single_best_eim_first() {
        let pool: Vec<usize> = (0..4).collect();
        let best: SocketAddr = "198.51.100.1:4000".parse().unwrap();
        let secondary: SocketAddr = "198.51.100.2:4001".parse().unwrap();
        let direct = vec![(0usize, "192.168.1.5:5000".parse().unwrap())];
        let mut seq = Vec::new();
        build_two_phase_difficult_sequence(&mut seq, &direct, &pool, &[best, secondary]);
        assert_eq!(
            &seq[..4],
            &[(0, best), (1, best), (2, best), (3, best)],
            "Phase 1 必须严格每 socket 先向单个最佳 EIM 稳定端点发 1 个 Ping"
        );
    }
}
