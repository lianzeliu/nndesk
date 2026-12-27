//! V3 虚拟 NAT 矩阵：真实分类器、规划器与调度序列共同驱动确定性映射。
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr},
};

use nndesk_domain::{
    EgressBehavior, EgressNatProfile, FilteringBehavior, NatProfileV3, PlanV3Input,
    PortAllocationV3, Reachability, TraversalResourceLimit, TraversalStrategy,
    derive_effective_plan_v3, plan_traversal_v3,
};
use nndesk_transport::{
    oob_punch_engine::{OobPunchConfig, PunchSchedule},
    stun::{
        StunEgressBehavior, StunObservationSample, StunPortAllocationV3, StunReachability,
        classify_stun_samples_with_generation,
    },
};

const PORT_MIN: u32 = 1024;
const PORT_RANGE: u32 = 64_512;
const LEFT_IP: Ipv4Addr = Ipv4Addr::new(61, 183, 115, 202);
const RIGHT_IP: Ipv4Addr = Ipv4Addr::new(111, 48, 134, 218);
const OTHER_IP: Ipv4Addr = Ipv4Addr::new(43, 227, 137, 125);
const HIDDEN_IP: Ipv4Addr = Ipv4Addr::new(139, 159, 72, 10);

/// 虚拟时间 1,000-seed 矩阵场景枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VirtualScenario {
    EimVsApdf,
    EimVsSequential,
    EimVsApdmJittered,
    EimVsSingleIpRandomSymmetric,
    EimVsMultiIpPoolUnobserved,
    ApdfVsMultiIpPoolCgnat,
}

/// 虚拟时间单轮/多轮仿真统计汇总。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VirtualMatrixSummary {
    pub seeds: usize,
    pub successes: usize,
    pub false_positives: usize,
    pub avg_packets_used: u64,
    pub max_duration_ms: u64,
}

impl VirtualMatrixSummary {
    /// 通过实际命中次数计算成功率。
    pub fn success_rate(&self) -> f64 {
        if self.seeds == 0 {
            0.0
        } else {
            self.successes as f64 / self.seeds as f64
        }
    }
}

/// 独立种子的确定性混合，避免虚拟映射和猜测之间的人为关联。
fn vhash(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// 用不同目的地生成 STUN 样本，并将生产分类器的证据投影到领域类型。
pub fn classify(mapped: &[SocketAddr], generation: u64) -> NatProfileV3 {
    let servers = [
        SocketAddr::from(([8, 8, 8, 8], 3478)),
        SocketAddr::from(([8, 8, 8, 8], 3479)),
        SocketAddr::from(([1, 1, 1, 1], 3478)),
        SocketAddr::from(([9, 9, 9, 9], 3478)),
        SocketAddr::from(([9, 9, 9, 9], 3479)),
        SocketAddr::from(([8, 8, 4, 4], 3478)),
        SocketAddr::from(([1, 0, 0, 1], 3478)),
        SocketAddr::from(([1, 0, 0, 1], 3479)),
    ];
    let samples: Vec<_> = mapped
        .iter()
        .enumerate()
        .map(|(i, &mapped_addr)| StunObservationSample {
            server_addr: servers[i],
            logical_tx_id: [i as u8 + 1; 12],
            send_order: i,
            response_origin: None,
            other_addr: None,
            mapped_addr,
            rtt_ms: 10,
        })
        .collect();
    let evidence = classify_stun_samples_with_generation(40_000, generation, &samples).v3_evidence;
    NatProfileV3 {
        generation: evidence.generation,
        global_mapping: evidence.global_mapping,
        filtering: evidence.filtering,
        egress_behavior: match evidence.egress_behavior {
            StunEgressBehavior::Unknown => EgressBehavior::Unknown,
            StunEgressBehavior::SingleObserved => EgressBehavior::SingleObserved,
            StunEgressBehavior::MultipleObserved => EgressBehavior::MultipleObserved,
            StunEgressBehavior::DestinationDependent => EgressBehavior::DestinationDependent,
            StunEgressBehavior::TimeVarying => EgressBehavior::TimeVarying,
        },
        preferred_egress: evidence.preferred_egress,
        egresses: evidence
            .egresses
            .iter()
            .map(|e| EgressNatProfile {
                public_ip: e.public_ip,
                mapping: e.mapping,
                allocation: match e.allocation {
                    StunPortAllocationV3::Unknown => PortAllocationV3::Unknown,
                    StunPortAllocationV3::Preserved => PortAllocationV3::Preserved,
                    StunPortAllocationV3::Randomized => PortAllocationV3::Randomized,
                    StunPortAllocationV3::SequentialWindow {
                        min_step,
                        max_step,
                        median_step,
                        parity_mask,
                        sample_count,
                        confidence,
                    } => PortAllocationV3::SequentialWindow {
                        min_step,
                        max_step,
                        median_step,
                        parity_mask,
                        sample_count,
                        confidence,
                    },
                },
                latest_port: e.latest_port,
                sample_count: e.sample_count,
                confidence: e.confidence,
            })
            .collect(),
        ipv4_udp: match evidence.ipv4_udp {
            StunReachability::Unknown => Reachability::Unknown,
            StunReachability::Confirmed => Reachability::Confirmed,
            StunReachability::Unavailable => Reachability::Unavailable,
        },
        ipv6_udp: match evidence.ipv6_udp {
            StunReachability::Unknown => Reachability::Unknown,
            StunReachability::Confirmed => Reachability::Confirmed,
            StunReachability::Unavailable => Reachability::Unavailable,
        },
        confidence: evidence.confidence,
    }
}

/// 为预测场景生成观测序列及随后的真实映射；抖动样本覆盖两种奇偶端口。
fn sequential_ports(seed: u64, jittered: bool) -> (Vec<u16>, Vec<u16>) {
    let mut current = (20_000 + vhash(seed ^ 2) % 25_000) as u16;
    let mut observed = vec![current];
    let stride = 1 + (vhash(seed) % 4) as u16;
    for i in 0..7u64 {
        let step = if jittered {
            match i {
                0 => 2,
                1 => 15,
                _ => 2 + (vhash(seed ^ 0x100 ^ i) % 14) as u16,
            }
        } else {
            stride
        };
        current += step;
        observed.push(current);
    }
    let mut future = Vec::new();
    for i in 0..4u64 {
        current += if jittered {
            2 + (vhash(seed ^ 0x200 ^ i) % 14) as u16
        } else {
            stride
        };
        future.push(current);
    }
    (observed, future)
}

/// 每轮依据生产计划建立双向调度，再以模拟映射与完整目标地址判定能否相遇。
pub fn simulate_virtual_round(
    scenario: VirtualScenario,
    seed: u64,
    max_rounds: u8,
) -> (bool, bool, u64, u64) {
    let mut packets = 0u64;
    let mut duration = 0u64;
    for tier in 0..max_rounds.max(1) {
        let round_seed = seed ^ u64::from(tier).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let left_addr = SocketAddr::from((LEFT_IP, 40_000));
        let left_samples = if scenario == VirtualScenario::ApdfVsMultiIpPoolCgnat {
            vec![
                SocketAddr::from((LEFT_IP, 40_000)),
                SocketAddr::from((LEFT_IP, 45_000)),
                SocketAddr::from((LEFT_IP, 35_000)),
                SocketAddr::from((LEFT_IP, 50_000)),
            ]
        } else {
            vec![left_addr; 4]
        };
        let mut left = classify(&left_samples, 1);
        // 过滤由独立 RFC 5780 探测得到，不从映射样本伪造。
        left.filtering = FilteringBehavior::AddressPortDependent;
        let (observed, future, actual_ip) = match scenario {
            VirtualScenario::EimVsApdf => {
                let p = 30_000 + (vhash(round_seed) % 20_000) as u16;
                (vec![SocketAddr::from((RIGHT_IP, p)); 4], vec![p], RIGHT_IP)
            }
            VirtualScenario::EimVsSequential | VirtualScenario::EimVsApdmJittered => {
                let (obs, future) =
                    sequential_ports(round_seed, scenario == VirtualScenario::EimVsApdmJittered);
                (
                    obs.into_iter()
                        .map(|p| SocketAddr::from((RIGHT_IP, p)))
                        .collect(),
                    future,
                    RIGHT_IP,
                )
            }
            VirtualScenario::EimVsSingleIpRandomSymmetric => {
                let obs = [30_000, 41_000, 23_000, 52_000]
                    .into_iter()
                    .map(|p| SocketAddr::from((RIGHT_IP, p)))
                    .collect();
                (obs, Vec::new(), RIGHT_IP)
            }
            VirtualScenario::EimVsMultiIpPoolUnobserved
            | VirtualScenario::ApdfVsMultiIpPoolCgnat => (
                vec![
                    SocketAddr::from((RIGHT_IP, 31_000)),
                    SocketAddr::from((OTHER_IP, 51_000)),
                    SocketAddr::from((RIGHT_IP, 33_000)),
                    SocketAddr::from((OTHER_IP, 47_000)),
                ],
                vec![38_000],
                HIDDEN_IP,
            ),
        };
        let mut right = classify(&observed, 2);
        right.filtering = FilteringBehavior::AddressPortDependent;
        let plan = plan_traversal_v3(PlanV3Input {
            initiator: &left,
            responder: &right,
            initiator_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
            responder_limit: TraversalResourceLimit::DESKTOP_DEFAULT,
            attempt_tier: tier,
        });
        let effective = derive_effective_plan_v3(&plan, plan.requested_responder_sockets).unwrap();
        let right_candidate = *observed.last().unwrap();
        let left_config = OobPunchConfig {
            session_nonce: round_seed ^ 0x55aa_55aa,
            remote_candidates: vec![right_candidate],
            remote_public_ipv4: right.egresses.iter().map(|e| e.public_ip).collect(),
            remote_predicted_ports: right
                .predicted_ports(16, usize::from(plan.max_predicted_targets)),
            role: Some(effective.initiator_role),
            effective_plan_v3: Some(effective.clone()),
            ..Default::default()
        };
        let right_config = OobPunchConfig {
            session_nonce: round_seed,
            remote_candidates: vec![left_addr],
            remote_public_ipv4: vec![LEFT_IP],
            remote_predicted_ports: left
                .predicted_ports(16, usize::from(plan.max_predicted_targets)),
            role: Some(effective.responder_role),
            effective_plan_v3: Some(effective.clone()),
            ..Default::default()
        };
        let left_sockets = vec![false; usize::from(effective.initiator_sockets)];
        let right_sockets = vec![false; usize::from(effective.responder_sockets)];
        let left_schedule = PunchSchedule::new(&left_config, &left_sockets);
        let right_schedule = PunchSchedule::new(&right_config, &right_sockets);
        let mut open = HashSet::new();
        for &(index, target) in right_schedule.sequence() {
            if target != left_addr {
                continue;
            }
            let port = if scenario == VirtualScenario::EimVsSingleIpRandomSymmetric {
                (PORT_MIN
                    + (vhash(round_seed ^ (index as u64) ^ 0x7890) % u64::from(PORT_RANGE)) as u32)
                    as u16
            } else {
                future[index % future.len()]
            };
            open.insert(SocketAddr::from((actual_ip, port)));
        }
        packets += (left_schedule.sequence().len() + right_schedule.sequence().len()) as u64;
        duration += u64::from(plan.probe_duration_ms);
        let hit = left_schedule
            .sequence()
            .iter()
            .any(|(_, target)| open.contains(target));
        let false_positive = scenario == VirtualScenario::ApdfVsMultiIpPoolCgnat
            && (plan.strategy != TraversalStrategy::RelayMaintenance
                || plan.stable_guess_count > 0);
        if hit || false_positive {
            return (hit, false_positive, packets, duration);
        }
    }
    (false, false, packets, duration)
}

/// 运行确定性矩阵并汇总实际目标命中与计划耗时。
pub fn run_virtual_matrix(
    scenario: VirtualScenario,
    seed_count: usize,
    max_rounds: u8,
) -> VirtualMatrixSummary {
    let mut summary = VirtualMatrixSummary {
        seeds: seed_count,
        ..Default::default()
    };
    let mut total_packets = 0u64;
    for i in 0..seed_count {
        let seed = 0x2026_1227_0000_0000u64 ^ i as u64;
        let (ok, fp, pkts, dur) = simulate_virtual_round(scenario, seed, max_rounds);
        summary.successes += usize::from(ok);
        summary.false_positives += usize::from(fp);
        total_packets += pkts;
        summary.max_duration_ms = summary.max_duration_ms.max(dur);
    }
    if seed_count > 0 {
        summary.avg_packets_used = total_packets / seed_count as u64;
    }
    summary
}
