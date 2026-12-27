//! 调度时间预算与目标顺序回归。
//! @author kongweiguang

use super::*;
use nndesk_domain::tier_budget_v3;

/// 查询 V3 冻结档位对应的标准时间表（供调度器与回归测试核对算术一致性）。
fn tier_timing_summary(attempt_tier: u8) -> PunchTimingBudget {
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
