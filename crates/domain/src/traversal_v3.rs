//! NAT Traversal V3 领域模型、多出口档案、资源上限与确定性四消息协同规划器（零 I/O）。
//!
//! 冻结契约：所有结构体与枚举的字段顺序、位宽与判别值严格对齐设计文档第 2.3 节；
//! 国内/局部出口共识与全局 EIM 严格分离，只有零矛盾全量观测才允许声明全局 EIM。
//!
//! @author kongweiguang

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::{
    nat_profile::{FilteringBehavior, MappingBehavior},
    traversal_policy::{PunchRole, TraversalStrategy},
};

/// V3 档案允许携带的最大观测 IPv4 出口数量，覆盖多出口 CGNAT 池同时约束帧体积。
pub const MAX_V3_EGRESS_PROFILES: usize = 16;
/// V3 桌面端默认/全局硬上限：最大 IPv4 打洞 socket 数。
pub const MAX_V3_SOCKETS: u16 = 160;
/// V3 桌面端默认/全局硬上限：最大发送速率（包/秒）。
pub const MAX_V3_PPS: u16 = 240;
/// V3 移动端默认上限：最大 IPv4 打洞 socket 数。
pub const MOBILE_DEFAULT_MAX_SOCKETS: u16 = 64;
/// V3 移动端默认上限：最大发送速率（包/秒）。
pub const MOBILE_DEFAULT_MAX_PPS: u16 = 120;
/// V3 最大稳定端猜测目标端口数（对应 Tier 2+）。
pub const MAX_V3_GUESSES: u16 = 640;
/// V3 最大探测阶段持续时长（毫秒，对应 Tier 2+）。
pub const MAX_V3_PROBE_DURATION_MS: u16 = 5_500;
/// V3 nomination grace 默认时长（毫秒），与探测时长共享同一总墙钟截止时间。
pub const DEFAULT_NOMINATION_GRACE_MS: u16 = 400;
/// V3 nomination grace 允许的协议上界（毫秒），防止恶意对端拖长轮次。
pub const MAX_V3_NOMINATION_GRACE_MS: u16 = 1_000;
/// V3 可预测策略最大目标端口数。
pub const MAX_V3_PREDICTED_TARGETS: u16 = 64;
/// 非对称生日策略允许的困难端最小 socket 池下限；不足时确定性降级。
pub const MIN_BIRTHDAY_DIFFICULT_SOCKETS: u16 = 16;
/// 非对称生日策略允许的稳定端最小猜测数量下限。
pub const MIN_BIRTHDAY_GUESSES: u16 = 16;
/// 可预测步长窗口生效的最小置信度阈值。
pub const MIN_PREDICTABLE_CONFIDENCE: u8 = 40;
/// 可预测步长窗口生效的最小样本数阈值（至少两次观测才能形成步长）。
pub const MIN_PREDICTABLE_SAMPLES: u8 = 2;
/// 奇偶掩码：偶数端口位。
pub const PARITY_EVEN_BIT: u8 = 0b01;
/// 奇偶掩码：奇数端口位。
pub const PARITY_ODD_BIT: u8 = 0b10;

/// 与 V2 领域层 `PunchRole` 保持同一类型定义，避免重复枚举导致线缆语义漂移。
pub type TraversalRole = PunchRole;

/// 单端公网 IPv4 出口一致性分类（判别值 0..=4 线缆冻结）。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum EgressBehavior {
    /// 观测不足，尚无法判断出口行为。
    #[default]
    Unknown = 0,
    /// 所有有效观测收敛至同一公网 IP。
    SingleObserved = 1,
    /// 存在多个公网 IP，但尚无充分证据区分目的分流或时间轮转。
    MultipleObserved = 2,
    /// 同一时间窗内按目的地址分流至不同公网出口（如多运营商 CGNAT 出口池）。
    DestinationDependent = 3,
    /// 同一目的地址在不同时间切换了公网出口。
    TimeVarying = 4,
}

/// 协议族 UDP 可达性三态（判别值 0..=2 线缆冻结）。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Reachability {
    #[default]
    Unknown = 0,
    Confirmed = 1,
    Unavailable = 2,
}

/// V3 端口分配模型（内层判别值 0..=3 线缆冻结），支持带抖动递增窗口与奇偶偏好。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortAllocationV3 {
    /// 观测不足或无法归类（tag 0）。
    #[default]
    Unknown,
    /// 端口保持不变（tag 1）。
    Preserved,
    /// 带抖动线性递增/递减窗口，覆盖实测 `+2..+15` 等 CGNAT 分配特征（tag 2）。
    SequentialWindow {
        min_step: i16,
        max_step: i16,
        median_step: i16,
        parity_mask: u8,
        sample_count: u8,
        confidence: u8,
    },
    /// 无法以有界步长窗口解释的随机分配（tag 3）。
    Randomized,
}

impl PortAllocationV3 {
    /// 判断该端口分配模型是否具备可用于预测窗口的最小证据。
    pub const fn is_predictable(&self) -> bool {
        matches!(
            self,
            Self::SequentialWindow {
                min_step,
                max_step,
                sample_count,
                confidence,
                ..
            } if *confidence >= MIN_PREDICTABLE_CONFIDENCE
                && *sample_count >= MIN_PREDICTABLE_SAMPLES
                && (*min_step != 0 || *max_step != 0)
        )
    }

    /// 校验步长上下界、样本数、奇偶掩码与置信度范围。
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Self::SequentialWindow {
            min_step,
            max_step,
            median_step,
            parity_mask,
            sample_count,
            confidence,
        } = *self
        {
            if min_step > median_step || median_step > max_step {
                return Err("V3 端口步长窗口上下界非法");
            }
            if parity_mask > (PARITY_EVEN_BIT | PARITY_ODD_BIT) {
                return Err("V3 端口奇偶掩码非法");
            }
            if sample_count == 0 {
                return Err("V3 端口步长窗口样本数不能为零");
            }
            if confidence > 100 {
                return Err("V3 端口步长窗口置信度超出范围");
            }
        }
        Ok(())
    }

    /// 按中位步长优先、窗口内抖动偏移其次推导合法单播候选端口，严格受预算上限约束。
    ///
    /// 设计约束：仅当 `is_predictable()` 成立且 `last_observed_port != 0` 时生成候选；
    /// `parity_mask` 为 `0` 或 `0b11` 时允许奇偶全部端口。
    pub fn predicted_ports(
        &self,
        last_observed_port: u16,
        steps: usize,
        budget: usize,
    ) -> Vec<u16> {
        let Self::SequentialWindow {
            min_step,
            max_step,
            median_step,
            parity_mask,
            ..
        } = *self
        else {
            return Vec::new();
        };
        if !self.is_predictable() || last_observed_port == 0 || steps == 0 || budget == 0 {
            return Vec::new();
        }
        let max_jitter = (i32::from(median_step) - i32::from(min_step))
            .max(i32::from(max_step) - i32::from(median_step))
            .clamp(0, 16);
        let anchor_step = if median_step != 0 {
            i64::from(median_step)
        } else if max_step != 0 {
            i64::from(max_step)
        } else {
            i64::from(min_step)
        };
        let allow_even = parity_mask == 0 || (parity_mask & PARITY_EVEN_BIT) != 0;
        let allow_odd = parity_mask == 0 || (parity_mask & PARITY_ODD_BIT) != 0;

        let mut out = Vec::with_capacity(budget.min(MAX_V3_PREDICTED_TARGETS as usize));
        let base = i64::from(last_observed_port);
        for step in 1..=steps {
            let center = base + step as i64 * anchor_step;
            if !(1024..=65535).contains(&center) {
                break;
            }
            for delta in 0..=max_jitter {
                let offsets: [i64; 2] = if delta == 0 {
                    [0, 0]
                } else {
                    [i64::from(delta), -i64::from(delta)]
                };
                let count = if delta == 0 { 1 } else { 2 };
                for &offset in &offsets[..count] {
                    let candidate = center + offset;
                    if !(1024..=65535).contains(&candidate) {
                        continue;
                    }
                    let port = candidate as u16;
                    let is_even = port.is_multiple_of(2);
                    if (is_even && !allow_even) || (!is_even && !allow_odd) {
                        continue;
                    }
                    if !out.contains(&port) {
                        out.push(port);
                        if out.len() >= budget {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }
}

/// 单个公网 IPv4 出口的独立 NAT 行为观测（字段顺序线缆冻结）。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct EgressNatProfile {
    pub public_ip: Ipv4Addr,
    pub mapping: MappingBehavior,
    pub allocation: PortAllocationV3,
    pub latest_port: u16,
    pub sample_count: u8,
    pub confidence: u8,
}

impl EgressNatProfile {
    /// 校验单出口观测的 IP、端口、分配模型与置信度边界。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.public_ip.is_unspecified()
            || self.public_ip.is_multicast()
            || self.public_ip == Ipv4Addr::BROADCAST
        {
            return Err("V3 出口公网 IP 非法");
        }
        if self.latest_port == 0 {
            return Err("V3 出口观测端口不能为零");
        }
        if self.confidence > 100 {
            return Err("V3 出口置信度超出范围");
        }
        self.allocation.validate()
    }
}

/// V3 单端多出口 NAT 观测档案（字段顺序线缆冻结）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct NatProfileV3 {
    pub generation: u64,
    pub global_mapping: MappingBehavior,
    pub filtering: FilteringBehavior,
    pub egress_behavior: EgressBehavior,
    pub preferred_egress: Option<u8>,
    pub egresses: Vec<EgressNatProfile>,
    pub ipv4_udp: Reachability,
    pub ipv6_udp: Reachability,
    pub confidence: u8,
}

impl NatProfileV3 {
    /// 校验多出口列表长度、`preferred_egress` 索引与全部子条目边界。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.egresses.len() > MAX_V3_EGRESS_PROFILES {
            return Err("V3 NAT 出口观测数量超出上限");
        }
        if self.confidence > 100 {
            return Err("V3 NAT 档案置信度超出范围");
        }
        if let Some(index) = self.preferred_egress
            && usize::from(index) >= self.egresses.len()
        {
            return Err("V3 preferred_egress 索引越界");
        }
        for egress in &self.egresses {
            egress.validate()?;
        }
        Ok(())
    }

    /// 返回优先观测出口档案（用于诊断或同目标簇参考，绝不等价于全局 EIM）。
    pub fn preferred_egress_profile(&self) -> Option<&EgressNatProfile> {
        self.preferred_egress
            .and_then(|idx| self.egresses.get(usize::from(idx)))
    }

    /// 严格判定全局 EIM：要求 `global_mapping` 为 EIM、不存在多出口分流/时间抖动，
    /// 且全部已观测出口零矛盾并指向同一公网 IPv4（杜绝把局部共识当成全局 EIM）。
    pub fn is_global_eim(&self) -> bool {
        if self.global_mapping != MappingBehavior::EndpointIndependent {
            return false;
        }
        if matches!(
            self.egress_behavior,
            EgressBehavior::DestinationDependent
                | EgressBehavior::TimeVarying
                | EgressBehavior::MultipleObserved
        ) {
            return false;
        }
        let Some((first, rest)) = self.egresses.split_first() else {
            return false;
        };
        if first.mapping != MappingBehavior::EndpointIndependent {
            return false;
        }
        rest.iter().all(|egress| {
            egress.mapping == MappingBehavior::EndpointIndependent
                && egress.public_ip == first.public_ip
        })
    }

    /// 判断端点是否属于目的相关映射或多出口分流/轮转等困难 NAT。
    pub fn is_difficult(&self) -> bool {
        matches!(
            self.global_mapping,
            MappingBehavior::AddressDependent | MappingBehavior::AddressPortDependent
        ) || matches!(
            self.egress_behavior,
            EgressBehavior::DestinationDependent
                | EgressBehavior::TimeVarying
                | EgressBehavior::MultipleObserved
        )
    }

    /// 仅在单一/非分流出口场景下承认局部步长可用于稳定侧预测，避免多出口池误判目标 IP。
    pub fn predictable_egress(&self) -> Option<&EgressNatProfile> {
        if matches!(
            self.egress_behavior,
            EgressBehavior::DestinationDependent | EgressBehavior::TimeVarying
        ) {
            return None;
        }
        if let Some(preferred) = self.preferred_egress_profile()
            && preferred.allocation.is_predictable()
        {
            return Some(preferred);
        }
        if self.egresses.len() == 1 && self.egresses[0].allocation.is_predictable() {
            return Some(&self.egresses[0]);
        }
        None
    }

    /// 返回当前档案是否具有可用于协同预测的步长模型。
    pub fn has_predictable_allocation(&self) -> bool {
        self.predictable_egress().is_some()
    }

    /// 从可预测出口生成有界目标端口序列。
    pub fn predicted_ports(&self, steps: usize, budget: usize) -> Vec<u16> {
        let Some(egress) = self.predictable_egress() else {
            return Vec::new();
        };
        egress
            .allocation
            .predicted_ports(egress.latest_port, steps, budget)
    }
}

/// 单端在 V3 `Offer/Answer` 中宣告的本轮打洞资源上限（字段顺序线缆冻结）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct TraversalResourceLimit {
    pub max_sockets: u16,
    pub max_pps: u16,
}

impl TraversalResourceLimit {
    /// 桌面端默认资源上限（160 sockets / 240 pps）。
    pub const DESKTOP_DEFAULT: Self = Self {
        max_sockets: MAX_V3_SOCKETS,
        max_pps: MAX_V3_PPS,
    };

    /// 移动端默认资源上限（64 sockets / 120 pps）。
    pub const MOBILE_DEFAULT: Self = Self {
        max_sockets: MOBILE_DEFAULT_MAX_SOCKETS,
        max_pps: MOBILE_DEFAULT_MAX_PPS,
    };

    /// 校验资源上限非零且不突破 V3 协议全局天花板。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_sockets == 0 || self.max_sockets > MAX_V3_SOCKETS {
            return Err("V3 资源上限 socket 数超出范围");
        }
        if self.max_pps == 0 || self.max_pps > MAX_V3_PPS {
            return Err("V3 资源上限 PPS 超出范围");
        }
        Ok(())
    }

    /// 将资源上限收敛到非零的协议范围，供内部预算安全使用。
    pub const fn clamped_to_protocol_max(self) -> Self {
        let sockets = if self.max_sockets == 0 {
            1
        } else if self.max_sockets > MAX_V3_SOCKETS {
            MAX_V3_SOCKETS
        } else {
            self.max_sockets
        };
        let pps = if self.max_pps == 0 {
            1
        } else if self.max_pps > MAX_V3_PPS {
            MAX_V3_PPS
        } else {
            self.max_pps
        };
        Self {
            max_sockets: sockets,
            max_pps: pps,
        }
    }
}

impl Default for TraversalResourceLimit {
    fn default() -> Self {
        Self::DESKTOP_DEFAULT
    }
}

/// V3 档位预算（对齐设计文档第 3 节第 8 项）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraversalTierBudget {
    pub difficult_sockets: u16,
    pub stable_guesses: u16,
    pub max_pps: u16,
    pub probe_duration_ms: u16,
}

/// 按 `attempt_tier` 返回冻结的 V3 预算档位：
/// - Tier 0: 64 sockets / 320 guesses / 140 pps / 4200 ms
/// - Tier 1: 128 sockets / 512 guesses / 200 pps / 4800 ms
/// - Tier 2+: 160 sockets / 640 guesses / 240 pps / 5500 ms
pub const fn tier_budget_v3(attempt_tier: u8) -> TraversalTierBudget {
    match attempt_tier {
        0 => TraversalTierBudget {
            difficult_sockets: 64,
            stable_guesses: 320,
            max_pps: 140,
            probe_duration_ms: 4_200,
        },
        1 => TraversalTierBudget {
            difficult_sockets: 128,
            stable_guesses: 512,
            max_pps: 200,
            probe_duration_ms: 4_800,
        },
        _ => TraversalTierBudget {
            difficult_sockets: 160,
            stable_guesses: 640,
            max_pps: 240,
            probe_duration_ms: 5_500,
        },
    }
}

/// V3 四消息握手阶段下发的协同打洞计划（字段顺序线缆冻结）。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct TraversalPlanV3 {
    pub strategy: TraversalStrategy,
    pub initiator_role: TraversalRole,
    pub responder_role: TraversalRole,
    pub attempt_tier: u8,
    pub initiator_reserved_sockets: u16,
    pub requested_responder_sockets: u16,
    pub stable_guess_count: u16,
    pub max_packets_per_sec: u16,
    pub probe_duration_ms: u16,
    pub nomination_grace_ms: u16,
    pub max_predicted_targets: u16,
    pub initiator_profile_gen: u64,
    pub responder_profile_gen: u64,
}

impl TraversalPlanV3 {
    /// 校验计划全部字段边界及策略与角色/预算的一致性，防止恶意对端放大资源消耗。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.initiator_reserved_sockets == 0 || self.initiator_reserved_sockets > MAX_V3_SOCKETS
        {
            return Err("V3 发起方预留 socket 数超出范围");
        }
        if self.requested_responder_sockets == 0
            || self.requested_responder_sockets > MAX_V3_SOCKETS
        {
            return Err("V3 应答方请求 socket 数超出范围");
        }
        if self.max_packets_per_sec == 0 || self.max_packets_per_sec > MAX_V3_PPS {
            return Err("V3 打洞速率超出范围");
        }
        if self.probe_duration_ms == 0 || self.probe_duration_ms > MAX_V3_PROBE_DURATION_MS {
            return Err("V3 探测时长超出范围");
        }
        if self.nomination_grace_ms > MAX_V3_NOMINATION_GRACE_MS {
            return Err("V3 nomination grace 时长超出范围");
        }
        if self.stable_guess_count > MAX_V3_GUESSES {
            return Err("V3 稳定端猜测数量超出范围");
        }
        if self.max_predicted_targets > MAX_V3_PREDICTED_TARGETS {
            return Err("V3 预测目标数量超出范围");
        }
        match self.strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.stable_guess_count != 0
                    || self.max_predicted_targets != 0
                {
                    return Err("V3 直探或中继维护策略不允许猜测或困难端角色");
                }
            }
            TraversalStrategy::AsymmetricBirthday => {
                if self.initiator_role == self.responder_role {
                    return Err("V3 非对称生日策略必须区分稳定端与困难端");
                }
                let difficult_sockets = if self.initiator_role == PunchRole::Difficult {
                    self.initiator_reserved_sockets
                } else {
                    self.requested_responder_sockets
                };
                if difficult_sockets < MIN_BIRTHDAY_DIFFICULT_SOCKETS
                    || self.stable_guess_count < MIN_BIRTHDAY_GUESSES
                {
                    return Err("V3 非对称生日策略预算不足");
                }
            }
            TraversalStrategy::PredictableStride => {
                if self.initiator_role == self.responder_role {
                    return Err("V3 可预测策略必须区分稳定端与困难端");
                }
            }
            TraversalStrategy::DualPredictable => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.max_predicted_targets == 0
                {
                    return Err("V3 双侧可预测策略需要预测目标预算");
                }
            }
        }
        Ok(())
    }

    /// 仅允许实际预留减少；生日困难端不足时生成双方可验证的保守计划。
    pub fn with_initiator_allocation(mut self, actual: u16) -> Result<Self, &'static str> {
        self.validate()?;
        if actual == 0 || actual > self.initiator_reserved_sockets {
            return Err("V3 发起方实际 socket 数超出预留范围");
        }
        if self.strategy == TraversalStrategy::AsymmetricBirthday
            && self.initiator_role == PunchRole::Difficult
            && actual < MIN_BIRTHDAY_DIFFICULT_SOCKETS
        {
            return Ok(relay_maintenance_plan_v3(
                self.attempt_tier,
                self.max_packets_per_sec,
                self.initiator_profile_gen,
                self.responder_profile_gen,
            ));
        }
        self.initiator_reserved_sockets = actual;
        self.validate()?;
        Ok(self)
    }

    /// 从双方观测重建完整计划，仅接受发起方可证明的预留缩减。
    pub fn validate_against(&self, input: PlanV3Input<'_>) -> Result<(), &'static str> {
        self.validate()?;
        input.initiator_limit.validate()?;
        input.responder_limit.validate()?;
        let expected =
            plan_traversal_v3(input).with_initiator_allocation(self.initiator_reserved_sockets)?;
        if *self != expected {
            return Err("V3 计划与双方观测或资源上限不一致");
        }
        Ok(())
    }

    /// 按本端是否为发起方返回对应角色。
    pub const fn role_for(&self, initiator: bool) -> TraversalRole {
        if initiator {
            self.initiator_role
        } else {
            self.responder_role
        }
    }
}

/// 双方基于 `TraversalPlanV3` 与应答方 `Ready.actual_sockets` 确定性推导出的最终执行计划。
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct EffectiveTraversalPlanV3 {
    pub strategy: TraversalStrategy,
    pub initiator_role: TraversalRole,
    pub responder_role: TraversalRole,
    pub attempt_tier: u8,
    pub initiator_sockets: u16,
    pub responder_sockets: u16,
    pub stable_guess_count: u16,
    pub max_packets_per_sec: u16,
    pub probe_duration_ms: u16,
    pub nomination_grace_ms: u16,
    pub max_predicted_targets: u16,
    pub downgraded: bool,
}

impl EffectiveTraversalPlanV3 {
    /// 按本端是否为发起方返回最终角色。
    pub const fn role_for(&self, initiator: bool) -> TraversalRole {
        if initiator {
            self.initiator_role
        } else {
            self.responder_role
        }
    }

    /// 按本端是否为发起方返回最终获批的 IPv4 打洞 socket 池总数（含主 socket）。
    pub const fn sockets_for(&self, initiator: bool) -> u16 {
        if initiator {
            self.initiator_sockets
        } else {
            self.responder_sockets
        }
    }
}

/// 确定性推导 `EffectiveTraversalPlanV3` 失败时的明确中止原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TraversalV3AbortReason {
    InvalidPlan(&'static str),
    InsufficientSockets,
}

/// V3 规划输入参数包，避免调用处多参数位置混淆。
#[derive(Clone, Debug)]
pub struct PlanV3Input<'a> {
    pub initiator: &'a NatProfileV3,
    pub responder: &'a NatProfileV3,
    pub initiator_limit: TraversalResourceLimit,
    pub responder_limit: TraversalResourceLimit,
    pub attempt_tier: u8,
}

/// 根据双方 `NatProfileV3`、资源上限与档位纯确定性生成 `TraversalPlanV3`。
///
/// 设计约束：
/// - 只有 `is_global_eim()` 才允许担任 `Stable` 端与对端配对生日/预测；
/// - 任何多出口分流或时间轮转（`DestinationDependent` / `TimeVarying`）均不被视为稳定端，
///   也不强行跨未知目的 IP 套用单一出口步长；
/// - 资源上限不足 `MIN_BIRTHDAY_DIFFICULT_SOCKETS` 时直接降级为 `RelayMaintenance`，
///   保证双方不进入无意义的高开销失败轮次。
pub fn plan_traversal_v3(input: PlanV3Input<'_>) -> TraversalPlanV3 {
    let init_lim = input.initiator_limit.clamped_to_protocol_max();
    let resp_lim = input.responder_limit.clamped_to_protocol_max();
    let clamped_pps = init_lim.max_pps.min(resp_lim.max_pps).max(1);
    let init_cap = init_lim.max_sockets.max(1);
    let resp_cap = resp_lim.max_sockets.max(1);

    let init_gen = input.initiator.generation;
    let resp_gen = input.responder.generation;
    let tier = input.attempt_tier;
    let budget = tier_budget_v3(tier);

    let init_stable = input.initiator.is_global_eim();
    let resp_stable = input.responder.is_global_eim();

    if init_stable && resp_stable {
        return direct_plan_v3(tier, clamped_pps, init_gen, resp_gen);
    }

    if init_stable || resp_stable {
        let (initiator_role, responder_role, difficult, difficult_cap) = if init_stable {
            (
                PunchRole::Stable,
                PunchRole::Difficult,
                input.responder,
                resp_cap,
            )
        } else {
            (
                PunchRole::Difficult,
                PunchRole::Stable,
                input.initiator,
                init_cap,
            )
        };
        if difficult.has_predictable_allocation() {
            let difficult_sockets = 4_u16.min(difficult_cap).max(1);
            let (init_sockets, resp_sockets) = if initiator_role == PunchRole::Difficult {
                (difficult_sockets, 1)
            } else {
                (1, difficult_sockets)
            };
            return TraversalPlanV3 {
                strategy: TraversalStrategy::PredictableStride,
                initiator_role,
                responder_role,
                attempt_tier: tier,
                initiator_reserved_sockets: init_sockets,
                requested_responder_sockets: resp_sockets,
                stable_guess_count: 64,
                max_packets_per_sec: budget.max_pps.min(clamped_pps).clamp(1, 120),
                probe_duration_ms: 2_500,
                nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
                max_predicted_targets: MAX_V3_PREDICTED_TARGETS,
                initiator_profile_gen: init_gen,
                responder_profile_gen: resp_gen,
            };
        }
        let difficult_sockets = budget.difficult_sockets.min(difficult_cap);
        let stable_guesses = budget.stable_guesses.min(MAX_V3_GUESSES);
        if difficult_sockets < MIN_BIRTHDAY_DIFFICULT_SOCKETS
            || stable_guesses < MIN_BIRTHDAY_GUESSES
        {
            return relay_maintenance_plan_v3(tier, clamped_pps, init_gen, resp_gen);
        }
        let (init_sockets, resp_sockets) = if initiator_role == PunchRole::Difficult {
            (difficult_sockets, 1)
        } else {
            (1, difficult_sockets)
        };
        return TraversalPlanV3 {
            strategy: TraversalStrategy::AsymmetricBirthday,
            initiator_role,
            responder_role,
            attempt_tier: tier,
            initiator_reserved_sockets: init_sockets,
            requested_responder_sockets: resp_sockets,
            stable_guess_count: stable_guesses,
            max_packets_per_sec: budget.max_pps.min(clamped_pps).max(1),
            probe_duration_ms: budget.probe_duration_ms,
            nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
            max_predicted_targets: 0,
            initiator_profile_gen: init_gen,
            responder_profile_gen: resp_gen,
        };
    }

    let init_predictable = input.initiator.has_predictable_allocation();
    let resp_predictable = input.responder.has_predictable_allocation();
    if init_predictable && resp_predictable {
        return TraversalPlanV3 {
            strategy: TraversalStrategy::DualPredictable,
            initiator_role: PunchRole::Stable,
            responder_role: PunchRole::Stable,
            attempt_tier: tier,
            initiator_reserved_sockets: 1,
            requested_responder_sockets: 1,
            stable_guess_count: 64,
            max_packets_per_sec: 60_u16.min(clamped_pps).max(1),
            probe_duration_ms: 1_400,
            nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
            max_predicted_targets: MAX_V3_PREDICTED_TARGETS,
            initiator_profile_gen: init_gen,
            responder_profile_gen: resp_gen,
        };
    }
    if init_predictable || resp_predictable {
        let initiator_role = if init_predictable {
            PunchRole::Difficult
        } else {
            PunchRole::Stable
        };
        let difficult_cap = if init_predictable { init_cap } else { resp_cap };
        let difficult_sockets = 2_u16.min(difficult_cap).max(1);
        let (init_sockets, resp_sockets) = if init_predictable {
            (difficult_sockets, 1)
        } else {
            (1, difficult_sockets)
        };
        return TraversalPlanV3 {
            strategy: TraversalStrategy::PredictableStride,
            initiator_role,
            responder_role: initiator_role.opposite(),
            attempt_tier: tier,
            initiator_reserved_sockets: init_sockets,
            requested_responder_sockets: resp_sockets,
            stable_guess_count: 64,
            max_packets_per_sec: 40_u16.min(clamped_pps).max(1),
            probe_duration_ms: 2_000,
            nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
            max_predicted_targets: MAX_V3_PREDICTED_TARGETS,
            initiator_profile_gen: init_gen,
            responder_profile_gen: resp_gen,
        };
    }
    if input.initiator.is_difficult() || input.responder.is_difficult() {
        return relay_maintenance_plan_v3(tier, clamped_pps, init_gen, resp_gen);
    }
    direct_plan_v3(tier, clamped_pps, init_gen, resp_gen)
}

/// 双方在交换 `Plan` 与 `Ready { actual_sockets }` 后调用的纯确定性收敛函数（无 `TraversalV3Go`）。
///
/// 设计原因：相同 `(plan, responder_actual_sockets)` 在两端必然产生逐字段一致的
/// `EffectiveTraversalPlanV3`；若实际 socket 不满足生日策略最小下限，则双方同时降级为
/// `RelayMaintenance`（`downgraded = true`），绝不出现一侧生日喷射、一侧直探的不对称行为。
pub fn derive_effective_plan_v3(
    plan: &TraversalPlanV3,
    responder_actual_sockets: u16,
) -> Result<EffectiveTraversalPlanV3, TraversalV3AbortReason> {
    if let Err(reason) = plan.validate() {
        return Err(TraversalV3AbortReason::InvalidPlan(reason));
    }
    if responder_actual_sockets == 0 {
        return Err(TraversalV3AbortReason::InsufficientSockets);
    }
    if responder_actual_sockets > plan.requested_responder_sockets {
        return Err(TraversalV3AbortReason::InvalidPlan(
            "V3 应答方实际 socket 数超出请求范围",
        ));
    }
    let responder_sockets = responder_actual_sockets;

    let difficult_sockets = if plan.initiator_role == PunchRole::Difficult {
        plan.initiator_reserved_sockets
    } else {
        responder_sockets
    };

    if plan.strategy == TraversalStrategy::AsymmetricBirthday
        && difficult_sockets < MIN_BIRTHDAY_DIFFICULT_SOCKETS
    {
        return Ok(EffectiveTraversalPlanV3 {
            strategy: TraversalStrategy::RelayMaintenance,
            initiator_role: PunchRole::Stable,
            responder_role: PunchRole::Stable,
            attempt_tier: plan.attempt_tier,
            initiator_sockets: 1,
            responder_sockets: 1,
            stable_guess_count: 0,
            max_packets_per_sec: plan.max_packets_per_sec.clamp(1, 40),
            probe_duration_ms: plan.probe_duration_ms.min(1_200),
            nomination_grace_ms: plan.nomination_grace_ms,
            max_predicted_targets: 0,
            downgraded: true,
        });
    }

    Ok(EffectiveTraversalPlanV3 {
        strategy: plan.strategy,
        initiator_role: plan.initiator_role,
        responder_role: plan.responder_role,
        attempt_tier: plan.attempt_tier,
        initiator_sockets: plan.initiator_reserved_sockets,
        responder_sockets,
        stable_guess_count: plan.stable_guess_count,
        max_packets_per_sec: plan.max_packets_per_sec,
        probe_duration_ms: plan.probe_duration_ms,
        nomination_grace_ms: plan.nomination_grace_ms,
        max_predicted_targets: plan.max_predicted_targets,
        downgraded: false,
    })
}

/// 构造快速直探 V3 计划（零端口扩张、零猜测）。
fn direct_plan_v3(
    attempt_tier: u8,
    clamped_pps: u16,
    initiator_profile_gen: u64,
    responder_profile_gen: u64,
) -> TraversalPlanV3 {
    TraversalPlanV3 {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 80_u16.min(clamped_pps).max(1),
        probe_duration_ms: 1_200,
        nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
        max_predicted_targets: 0,
        initiator_profile_gen,
        responder_profile_gen,
    }
}

/// 构造保守中继维护 V3 计划（零端口扩张、零猜测，仅维持有界直探）。
fn relay_maintenance_plan_v3(
    attempt_tier: u8,
    clamped_pps: u16,
    initiator_profile_gen: u64,
    responder_profile_gen: u64,
) -> TraversalPlanV3 {
    TraversalPlanV3 {
        strategy: TraversalStrategy::RelayMaintenance,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 40_u16.min(clamped_pps).max(1),
        probe_duration_ms: 1_200,
        nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
        max_predicted_targets: 0,
        initiator_profile_gen,
        responder_profile_gen,
    }
}
