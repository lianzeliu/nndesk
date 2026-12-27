//! RFC 5389 / RFC 5780 STUN 线缆编解码与多异源 NAT 拓扑判定模块。
//!
//! 关键设计约束（NAT Traversal V3）：
//! - **消除 False-EIM 误判**：`global_mapping == EndpointIndependent` 严格要求同一套接字与网络代际内
//!   存在至少 2 个不同 `server_ip`，且**全部**有效公网观测完全一致（零矛盾）。
//! - **国内共识与全局 EIM 分离**：存在多出口矛盾时保留 `preferred_egress` 供诊断与排序参考，
//!   但绝不凭地理/层级猜测某矛盾地址为 VPN，也绝不把局部共识升级为全局 EIM。
//! - **完整保留多出口 CGNAT 证据**：逐公网 IP 汇总出口档案最多保留 16 个（`MAX_STUN_EGRESS_SUMMARIES`）。
//! - **区分 ADM 与 APDM**：基于带端口的完整目的地址 `StunObservationSample.server_addr` 判断
//!   同 IP 不同端口是否复用映射。
//! - **抖动递增窗口识别**：支持 `+2..+15` 等同向带抖动顺序分配（`SequentialWindow`）。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use crate::{
    net_env::is_unusable_direct_ip,
    stats::{IpAddressScope, classify_ip_address_scope},
};

use nndesk_domain::{FilteringBehavior, MappingBehavior, NatProfile, PortAllocation};

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_BINDING_ERROR: u16 = 0x0111;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_HEADER_LEN: usize = 20;

const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_CHANGE_REQUEST: u16 = 0x0003;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_UNKNOWN_ATTRIBUTES: u16 = 0x000A;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_LEGACY_XOR_MAPPED_ADDRESS: u16 = 0x8020;
const ATTR_RESPONSE_ORIGIN: u16 = 0x802B;
const ATTR_OTHER_ADDRESS: u16 = 0x802C;

const CHANGE_IP_FLAG: u8 = 0x04;
const CHANGE_PORT_FLAG: u8 = 0x02;

/// V3 多出口 CGNAT 观测汇总上限（从旧版 4 提升到 16，完整保留多运营商出口池证据）。
pub const MAX_STUN_EGRESS_SUMMARIES: usize = 16;

/// 多出口观测行为分类（与 `domain::traversal_v3::EgressBehavior` 一一对应，避免 Wave 1 编译竞态）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunEgressBehavior {
    #[default]
    Unknown,
    SingleObserved,
    MultipleObserved,
    DestinationDependent,
    TimeVarying,
}

/// 独立地址族 UDP 可达性状态（与 `domain::traversal_v3::Reachability` 一一对应）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunReachability {
    #[default]
    Unknown,
    Confirmed,
    Unavailable,
}

/// V3 端口分配证据（支持 `+2..+15` 带抖动顺序窗口，与 `domain::traversal_v3::PortAllocationV3` 一一对应）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunPortAllocationV3 {
    #[default]
    Unknown,
    Preserved,
    SequentialWindow {
        min_step: i16,
        max_step: i16,
        median_step: i16,
        /// bit0 (0x01) = 存在偶数映射端口，bit1 (0x02) = 存在奇数映射端口。
        parity_mask: u8,
        sample_count: u8,
        confidence: u8,
    },
    Randomized,
}

/// 单个公网 IPv4 出口的观测汇总证据。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunEgressObservation {
    pub public_ip: Ipv4Addr,
    pub mapping: MappingBehavior,
    pub allocation: StunPortAllocationV3,
    pub latest_port: u16,
    pub sample_count: u8,
    pub confidence: u8,
    /// 该出口内单一映射地址最多被多少个不同服务器 IP 观测到（用于排序首选出口，不代表全局 EIM）。
    pub distinct_server_count: u8,
    /// 若该出口所有观测均落在同一端口，则记录该共识地址。
    pub consistent_mapped_addr: Option<SocketAddr>,
}

/// 传输层 V3 观测证据汇总（Wave 2/3 可直接零损投影到 `domain::traversal_v3::NatProfileV3`）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunV3Evidence {
    pub generation: u64,
    pub global_mapping: MappingBehavior,
    pub filtering: FilteringBehavior,
    pub egress_behavior: StunEgressBehavior,
    /// 指向 `egresses` 中共识最强的出口索引；即使存在其他矛盾出口导致 `global_mapping != EIM` 仍保留。
    pub preferred_egress: Option<u8>,
    pub egresses: Vec<StunEgressObservation>,
    pub ipv4_udp: StunReachability,
    pub ipv6_udp: StunReachability,
    pub confidence: u8,
}

/// 完整 STUN 观测样本（保留目的端口、逻辑事务 ID、发包顺序、RFC 5780 来源与 RTT）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunObservationSample {
    /// 实际发包目标服务器完整地址（IP + 端口），用于区分 ADM 与 APDM。
    pub server_addr: SocketAddr,
    /// 逻辑事务 ID（重传复用同一 ID，按此去重同时保持原始发包顺序）。
    pub logical_tx_id: [u8; 12],
    /// 原始发包顺序序号。
    pub send_order: usize,
    /// RFC 5780 `RESPONSE-ORIGIN`（若服务器提供）。
    pub response_origin: Option<SocketAddr>,
    /// RFC 5780 `OTHER-ADDRESS`（若服务器提供）。
    pub other_addr: Option<SocketAddr>,
    /// 本机公网映射地址。
    pub mapped_addr: SocketAddr,
    /// 观测 RTT（毫秒）。
    pub rtt_ms: u32,
}

/// 解析后的完整 STUN Binding 响应（兼容 Success `0x0101` 与 Error `0x0111`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParsedStunBindingResponse {
    pub mapped_addr: Option<SocketAddr>,
    pub response_origin: Option<SocketAddr>,
    pub other_addr: Option<SocketAddr>,
    pub error_code: Option<u16>,
    pub unknown_attributes: [u16; 4],
    pub unknown_attr_count: usize,
}

/// 四服 STUN 异源对比得出的本机 UDP NAT 拓扑分类。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunNatTopology {
    /// 多异源**无矛盾**确认的端点无关型锥形 NAT（或公网直通 / 1:1 端口保持）。
    Cone,
    /// 地址/端口相关型对称 NAT，每次访问不同目标分配不同外部端口或出口 IP。
    Symmetric,
    /// 本机套接字正常绑定但全部异源 STUN UDP 探测均无响应（且公网 TCP 可达）。
    UdpBlocked,
    /// 尚未探测、单次观测、或存在多出口矛盾未收敛。
    #[default]
    Unknown,
}

impl StunNatTopology {
    /// 返回与诊断报告、日志及协议侧一致的稳定小写分类码。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Cone => "cone",
            Self::Symmetric => "symmetric",
            Self::UdpBlocked => "udp_blocked",
            Self::Unknown => "unknown",
        }
    }

    /// 转换为领域层统一的 `NatTopologyKind` 值对象。
    pub const fn into_domain(self) -> nndesk_domain::NatTopologyKind {
        match self {
            Self::Cone => nndesk_domain::NatTopologyKind::Cone,
            Self::Symmetric => nndesk_domain::NatTopologyKind::Symmetric,
            Self::UdpBlocked => nndesk_domain::NatTopologyKind::UdpBlocked,
            Self::Unknown => nndesk_domain::NatTopologyKind::Unknown,
        }
    }
}

impl From<StunNatTopology> for nndesk_domain::NatTopologyKind {
    fn from(value: StunNatTopology) -> Self {
        value.into_domain()
    }
}

/// 单台异源 STUN 服务器返回的公网映射观测样本（向后兼容旧构造与测试）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunServerObservation {
    /// 实际发送探测包的目标 STUN 服务器 IP（用于异源去重，防止同源两包伪造锥形确认）。
    pub server_ip: IpAddr,
    /// 该服务器观测到的本机出口 `IP:Port`。
    pub mapped_addr: SocketAddr,
}

/// STUN 异源探测完整报告（同时服务旧 V2 路径与 V3 证据投影）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunTopologyProbe {
    pub local_port: u16,
    pub topology: StunNatTopology,
    pub external_addr: Option<SocketAddr>,
    pub confirmed_cone: bool,
    pub port_preserved: bool,
    pub port_stride: Option<i32>,
    pub observations: Vec<StunServerObservation>,
    /// 映射行为独立于拓扑概要保存；存在任何矛盾时绝不标记为 `EndpointIndependent`。
    pub mapping: MappingBehavior,
    /// 入站过滤行为（仅经独立未污染套接字完成 RFC 5780 `CHANGE-REQUEST` 探测后才会非 `Unknown`）。
    pub filtering: FilteringBehavior,
    /// V2 端口分配模型（保持/可预测步长/随机）。
    pub allocation: PortAllocation,
    /// 观测到的不同公网 IPv4 出口数量（上限 16，不再截断到 4）。
    pub public_ipv4_count: u8,
    pub confidence: u8,
    /// 带目的端口、事务 ID 与发包顺序的完整样本列表。
    pub samples: Vec<StunObservationSample>,
    /// V3 证据汇总（含最多 16 个逐出口档案与 `preferred_egress` 共识索引）。
    pub v3_evidence: StunV3Evidence,
}

impl StunTopologyProbe {
    /// 提取可安全注入的 Reflexive 候选；对称 NAT 与 UDP 封禁严格返回 `None`。
    /// 存在矛盾的局部共识虽非 `confirmed_cone`，仍保留 `external_addr` 作为低置信 Reflexive 候选。
    pub fn to_cone_probe_result(&self) -> Option<StunNatProbeResult> {
        if self.topology == StunNatTopology::Symmetric
            || self.topology == StunNatTopology::UdpBlocked
        {
            return None;
        }
        let addr = self.external_addr?;
        Some(StunNatProbeResult {
            local_port: self.local_port,
            external_addr: addr,
            confirmed_cone: self.confirmed_cone,
        })
    }

    /// 仅对已**一致证实**的 EIM 或可预测步长产生预测候选；矛盾样本绝不输出虚假 EIM 预测。
    pub fn predicted_external_addrs(&self) -> Vec<SocketAddr> {
        let Some(last) = self.external_addr else {
            return Vec::new();
        };
        if self.mapping == MappingBehavior::EndpointIndependent {
            return vec![last];
        }
        let PortAllocation::Sequential { stride, .. } = self.allocation else {
            return Vec::new();
        };
        if stride == 0 || stride.unsigned_abs() > 2048 {
            return Vec::new();
        }
        (0..=2)
            .filter_map(|step| {
                let port = u16::try_from(i32::from(last.port()) + step * stride).ok()?;
                (port != 0).then(|| SocketAddr::new(last.ip(), port))
            })
            .collect()
    }

    /// 本套接字实测 Reflexive 映射候选（单观测或局部共识也保留，但不冒充全局 EIM）。
    pub fn reflexive_candidate_addrs(&self) -> Vec<SocketAddr> {
        self.external_addr.into_iter().collect()
    }

    /// 端点初始化与候选注入共用：保留实测 Reflexive 映射并附加已验证的预测窗口。
    pub fn initial_candidate_addrs(&self) -> Vec<SocketAddr> {
        let mut addrs = self.reflexive_candidate_addrs();
        for addr in self.predicted_external_addrs() {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        if self.public_ipv4_count > 1 {
            for obs in &self.observations {
                if !addrs.contains(&obs.mapped_addr) {
                    addrs.push(obs.mapped_addr);
                }
            }
        }
        addrs.truncate(8);
        addrs
    }

    /// 将 STUN 观测事实投影为 V2 领域 NAT 档案（受 `MAX_OBSERVED_PUBLIC_ADDRS = 4` 兼容约束）。
    pub fn to_nat_profile(&self) -> NatProfile {
        let mut observed = Vec::new();
        if self.mapping == MappingBehavior::EndpointIndependent {
            if let Some(confirmed) = self.external_addr {
                observed.push(confirmed);
            }
            for obs in &self.observations {
                if !observed.contains(&obs.mapped_addr) {
                    observed.push(obs.mapped_addr);
                }
            }
        } else {
            for obs in &self.observations {
                if !observed.contains(&obs.mapped_addr) {
                    observed.push(obs.mapped_addr);
                }
            }
            if observed.is_empty()
                && let Some(addr) = self.external_addr
            {
                observed.push(addr);
            }
        }
        let mut profile = NatProfile {
            generation: self.v3_evidence.generation,
            mapping: self.mapping,
            filtering: self.filtering,
            allocation: self.allocation,
            observed_public_addrs: observed,
            ipv4_udp_reachable: self.external_addr.is_some(),
            ipv6_udp_reachable: self.v3_evidence.ipv6_udp == StunReachability::Confirmed,
            gateway_mapping_available: false,
            hairpin_supported: None,
            confidence: self.confidence,
        };
        profile.sanitize();
        profile
    }
}

/// 国内 STUN 并发探测确认的可注入公网映射结果（保持与既有调用方 100% 兼容）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunNatProbeResult {
    pub local_port: u16,
    pub external_addr: SocketAddr,
    pub confirmed_cone: bool,
}

/// 构造标准 20 字节 RFC 5389 STUN Binding Request 报文。
pub fn build_stun_binding_request(transaction_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut packet = [0u8; STUN_HEADER_LEN];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet
}

/// 构造带 RFC 5780 `CHANGE-REQUEST (0x0003)` 属性的 28 字节 STUN Binding Request。
pub fn build_stun_change_request(
    transaction_id: [u8; 12],
    change_ip: bool,
    change_port: bool,
) -> [u8; 28] {
    let mut packet = [0u8; 28];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&8u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet[20..22].copy_from_slice(&ATTR_CHANGE_REQUEST.to_be_bytes());
    packet[22..24].copy_from_slice(&4u16.to_be_bytes());
    let mut flags = 0u8;
    if change_ip {
        flags |= CHANGE_IP_FLAG;
    }
    if change_port {
        flags |= CHANGE_PORT_FLAG;
    }
    packet[27] = flags;
    packet
}

/// 解析 RFC 5389 / RFC 5780 Binding Response（同时兼容 Success 与 Error `420`）。
pub fn parse_stun_binding_response_full(
    packet: &[u8],
    expected_tx_id: &[u8; 12],
) -> Option<ParsedStunBindingResponse> {
    if packet.len() < STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    if msg_type != STUN_BINDING_SUCCESS && msg_type != STUN_BINDING_ERROR {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if cookie != STUN_MAGIC_COOKIE || &packet[8..20] != expected_tx_id {
        return None;
    }
    let body_end = STUN_HEADER_LEN.saturating_add(msg_len).min(packet.len());
    let mut offset = STUN_HEADER_LEN;
    let mut parsed = ParsedStunBindingResponse::default();
    let mut xor_mapped: Option<SocketAddr> = None;
    let mut plain_mapped: Option<SocketAddr> = None;

    while offset + 4 <= body_end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        let value_start = offset + 4;
        let value_end = value_start.saturating_add(attr_len);
        if value_end > body_end {
            break;
        }
        let value = &packet[value_start..value_end];
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS | ATTR_LEGACY_XOR_MAPPED_ADDRESS if xor_mapped.is_none() => {
                xor_mapped = decode_mapped_attr(value, expected_tx_id, true);
            }
            ATTR_MAPPED_ADDRESS if plain_mapped.is_none() => {
                plain_mapped = decode_mapped_attr(value, expected_tx_id, false);
            }
            ATTR_RESPONSE_ORIGIN if parsed.response_origin.is_none() => {
                parsed.response_origin = decode_mapped_attr(value, expected_tx_id, false);
            }
            ATTR_OTHER_ADDRESS if parsed.other_addr.is_none() => {
                parsed.other_addr = decode_mapped_attr(value, expected_tx_id, false);
            }
            ATTR_ERROR_CODE if msg_type == STUN_BINDING_ERROR && value.len() >= 4 => {
                let class = u16::from(value[2] & 0x07);
                let number = u16::from(value[3]);
                parsed.error_code = Some(class * 100 + number);
            }
            ATTR_UNKNOWN_ATTRIBUTES if msg_type == STUN_BINDING_ERROR => {
                for chunk in value.as_chunks::<2>().0 {
                    if parsed.unknown_attr_count < parsed.unknown_attributes.len() {
                        parsed.unknown_attributes[parsed.unknown_attr_count] =
                            u16::from_be_bytes([chunk[0], chunk[1]]);
                        parsed.unknown_attr_count += 1;
                    }
                }
            }
            _ => {}
        }
        let padded_len = (attr_len + 3) & !3;
        offset = value_start.saturating_add(padded_len);
    }

    if msg_type == STUN_BINDING_SUCCESS {
        parsed.mapped_addr = xor_mapped.or(plain_mapped);
        parsed.mapped_addr?;
    } else if parsed.error_code.is_none() {
        return None;
    }
    Some(parsed)
}

/// 解析 RFC 5389 STUN Binding Response，严格校验事务 ID 与 Magic Cookie，
/// 优先提取 `XOR-MAPPED-ADDRESS`（含兼容国内部分节点的 `0x8020` 草案属性），回退 `MAPPED-ADDRESS`。
pub fn parse_stun_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    let parsed = parse_stun_binding_response_full(packet, expected_tx_id)?;
    if parsed.error_code.is_some() {
        return None;
    }
    parsed.mapped_addr
}

/// 根据**无服务器来源标签**的公网观测列表检查地址是否一致。
///
/// 重要语义说明：该函数仅检验纯地址切片内的出现次数与同 IP 单端口一致性，
/// **不独立证明**这些观测来自不同的 STUN 服务器 IP；需要严谨的多服务器 EIM 判定请使用
/// `classify_stun_samples` 或 `classify_stun_topology`。
pub fn select_cone_external_addr(
    local_port: u16,
    observations: &[SocketAddr],
) -> Option<(SocketAddr, bool)> {
    let public_v4: Vec<SocketAddr> = observations
        .iter()
        .copied()
        .filter(|addr| is_valid_public_ipv4_mapping(*addr))
        .collect();
    if public_v4.is_empty() {
        return None;
    }

    let mut ports_per_ip: HashMap<IpAddr, HashSet<u16>> = HashMap::new();
    let mut counts: HashMap<SocketAddr, usize> = HashMap::new();
    for addr in &public_v4 {
        ports_per_ip
            .entry(addr.ip())
            .or_default()
            .insert(addr.port());
        *counts.entry(*addr).or_insert(0) += 1;
    }
    if let Some((&addr, _)) = counts.iter().find(|(sa, count)| {
        **count >= 2
            && ports_per_ip
                .get(&sa.ip())
                .is_some_and(|ports| ports.len() == 1)
    }) {
        return Some((addr, true));
    }

    if public_v4.len() == 1 && public_v4[0].port() == local_port {
        return Some((public_v4[0], false));
    }
    None
}

/// 基于异源 STUN 观测集合纯确定性判定拓扑（向后兼容接口；无目的端口信息）。
pub fn classify_stun_topology(
    local_port: u16,
    observations: &[StunServerObservation],
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let mut deduped = Vec::with_capacity(observations.len());
    for obs in observations {
        if !is_valid_public_ipv4_mapping(obs.mapped_addr) {
            continue;
        }
        if !deduped.contains(obs) {
            deduped.push(*obs);
        }
    }

    classify_distinct_stun_observations(local_port, deduped)
}

/// 供 `RoundContext::observe()` 直接复用的完整样本分类入口（保留目的端口、代际与多出口证据）。
pub fn classify_stun_samples(
    local_port: u16,
    samples: &[StunObservationSample],
) -> StunTopologyProbe {
    classify_stun_samples_with_generation(local_port, 0, samples)
}

/// 带显式网络代际标签的完整样本分类入口。
pub fn classify_stun_samples_with_generation(
    local_port: u16,
    generation: u64,
    samples: &[StunObservationSample],
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    // 1) 按逻辑事务 ID 去重重传，并保持原始发包顺序（send_order）。
    let mut seen_tx: HashSet<[u8; 12]> = HashSet::new();
    let mut valid_samples: Vec<StunObservationSample> = Vec::with_capacity(samples.len());
    for sample in samples {
        if !is_valid_public_ipv4_mapping(sample.mapped_addr) {
            continue;
        }
        // 全零事务 ID 仅允许测试人工合成时按 (server_addr, mapped_addr) 去重。
        let is_synthetic_tx = sample.logical_tx_id == [0u8; 12];
        if !is_synthetic_tx && !seen_tx.insert(sample.logical_tx_id) {
            continue;
        }
        if is_synthetic_tx
            && valid_samples.iter().any(|existing| {
                existing.server_addr == sample.server_addr
                    && existing.mapped_addr == sample.mapped_addr
            })
        {
            continue;
        }
        valid_samples.push(*sample);
    }
    valid_samples.sort_by_key(|s| s.send_order);

    let mut legacy_obs = Vec::with_capacity(valid_samples.len());
    for sample in &valid_samples {
        let obs = StunServerObservation {
            server_ip: sample.server_addr.ip(),
            mapped_addr: sample.mapped_addr,
        };
        if !legacy_obs.contains(&obs) {
            legacy_obs.push(obs);
        }
    }

    if valid_samples.is_empty() {
        return StunTopologyProbe {
            local_port,
            v3_evidence: StunV3Evidence {
                generation,
                ..Default::default()
            },
            ..Default::default()
        };
    }

    // 2) 汇总所有公网 IPv4 出口（保留最多 16 个，绝不丢弃多出口 CGNAT）。
    let mut server_ips_all: HashSet<IpAddr> = HashSet::new();
    let mut mapped_addrs_all: HashMap<SocketAddr, HashSet<IpAddr>> = HashMap::new();
    let mut samples_by_ip: Vec<(Ipv4Addr, Vec<StunObservationSample>)> = Vec::new();
    let mut ip_index: HashMap<Ipv4Addr, usize> = HashMap::new();
    let mut same_dest_mapped: HashMap<SocketAddr, HashSet<SocketAddr>> = HashMap::new();
    let mut same_dest_ips: HashMap<SocketAddr, HashSet<Ipv4Addr>> = HashMap::new();

    for sample in &valid_samples {
        let server_ip = sample.server_addr.ip();
        server_ips_all.insert(server_ip);
        mapped_addrs_all
            .entry(sample.mapped_addr)
            .or_default()
            .insert(server_ip);
        if sample.server_addr.port() != 0 {
            same_dest_mapped
                .entry(sample.server_addr)
                .or_default()
                .insert(sample.mapped_addr);
        }
        if let IpAddr::V4(pub_ip) = sample.mapped_addr.ip() {
            if sample.server_addr.port() != 0 {
                same_dest_ips
                    .entry(sample.server_addr)
                    .or_default()
                    .insert(pub_ip);
            }
            if let Some(&idx) = ip_index.get(&pub_ip) {
                samples_by_ip[idx].1.push(*sample);
            } else {
                let idx = samples_by_ip.len();
                ip_index.insert(pub_ip, idx);
                samples_by_ip.push((pub_ip, vec![*sample]));
            }
        }
    }

    let distinct_public_ip_count = samples_by_ip.len();
    let public_ipv4_count = distinct_public_ip_count.min(MAX_STUN_EGRESS_SUMMARIES) as u8;

    // 3) 检查是否存在目的 IP+端口 级别的 ADM / APDM 区分证据。
    let (has_same_ip_diff_port_diff_mapped, has_same_ip_diff_port_same_mapped) =
        detect_same_ip_port_sensitivity(&valid_samples);
    let has_diff_ip_diff_mapped = detect_diff_ip_mapped_divergence(&valid_samples);
    let has_time_varying_ip = same_dest_ips.values().any(|ips| ips.len() >= 2);

    // 4) 构造逐出口摘要（按观测强度保留最多 16 个）。
    let mut egresses: Vec<StunEgressObservation> =
        Vec::with_capacity(distinct_public_ip_count.min(MAX_STUN_EGRESS_SUMMARIES));
    for (pub_ip, ip_samples) in &samples_by_ip {
        egresses.push(build_egress_observation(
            local_port,
            *pub_ip,
            ip_samples,
            has_same_ip_diff_port_diff_mapped,
            has_same_ip_diff_port_same_mapped,
            has_diff_ip_diff_mapped,
        ));
    }
    // 超过 16 个极罕见出口时优先保留证据最强的 16 个。
    if egresses.len() > MAX_STUN_EGRESS_SUMMARIES {
        egresses.sort_by_key(|e| {
            (
                std::cmp::Reverse(e.distinct_server_count),
                std::cmp::Reverse(e.sample_count),
                std::cmp::Reverse(e.confidence),
            )
        });
        egresses.truncate(MAX_STUN_EGRESS_SUMMARIES);
    }

    // 选出首选共识出口索引（仅作为独立出口排序，绝不冒充全局 EIM）。
    let preferred_egress = egresses
        .iter()
        .enumerate()
        .max_by_key(|(_, e)| {
            (
                e.distinct_server_count >= 2 && e.consistent_mapped_addr.is_some(),
                e.distinct_server_count,
                e.sample_count,
                e.consistent_mapped_addr.is_some(),
                e.confidence,
            )
        })
        .map(|(idx, _)| idx as u8);

    // 5) 严格判定 global_mapping：EIM 必须 >= 2 个不同 server_ip 且全部观测零矛盾！
    if mapped_addrs_all.len() == 1 {
        let (&single_addr, servers) = mapped_addrs_all.iter().next().expect("已判定非空");
        let port_preserved = single_addr.port() == local_port;
        if servers.len() >= 2 {
            // 零矛盾 + 多异源确认：唯一允许判定 EndpointIndependent 的路径。
            let egress_idx = preferred_egress.unwrap_or(0) as usize;
            if let Some(egress) = egresses.get_mut(egress_idx) {
                egress.mapping = MappingBehavior::EndpointIndependent;
                egress.allocation = if port_preserved {
                    StunPortAllocationV3::Preserved
                } else {
                    StunPortAllocationV3::Unknown
                };
                egress.confidence = 90;
            }
            let evidence = StunV3Evidence {
                generation,
                global_mapping: MappingBehavior::EndpointIndependent,
                filtering: FilteringBehavior::Unknown,
                egress_behavior: StunEgressBehavior::SingleObserved,
                preferred_egress,
                egresses,
                ipv4_udp: StunReachability::Confirmed,
                ipv6_udp: StunReachability::Unknown,
                confidence: 90,
            };
            return StunTopologyProbe {
                local_port,
                topology: StunNatTopology::Cone,
                external_addr: Some(single_addr),
                confirmed_cone: true,
                port_preserved,
                port_stride: None,
                observations: legacy_obs,
                mapping: MappingBehavior::EndpointIndependent,
                filtering: FilteringBehavior::Unknown,
                allocation: if port_preserved {
                    PortAllocation::Preserved
                } else {
                    PortAllocation::Unknown
                },
                public_ipv4_count,
                confidence: 90,
                samples: valid_samples,
                v3_evidence: evidence,
            };
        }

        // 单服务器 IP（含单台双端口回送完全相同映射）：保持 Unknown，绝不升 EIM 也绝不误判 Symmetric。
        let confidence = if valid_samples.len() >= 2 { 25 } else { 20 };
        let evidence = StunV3Evidence {
            generation,
            global_mapping: MappingBehavior::Unknown,
            filtering: FilteringBehavior::Unknown,
            egress_behavior: StunEgressBehavior::SingleObserved,
            preferred_egress,
            egresses,
            ipv4_udp: StunReachability::Confirmed,
            ipv6_udp: StunReachability::Unknown,
            confidence,
        };
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Unknown,
            external_addr: Some(single_addr),
            confirmed_cone: false,
            port_preserved,
            port_stride: None,
            observations: legacy_obs,
            mapping: MappingBehavior::Unknown,
            filtering: FilteringBehavior::Unknown,
            allocation: PortAllocation::Unknown,
            public_ipv4_count,
            confidence,
            samples: valid_samples,
            v3_evidence: evidence,
        };
    }

    // 6) 存在矛盾映射（mapped_addrs_all.len() >= 2）：严禁判定 EndpointIndependent！
    if distinct_public_ip_count == 1 {
        let ports: Vec<u16> = valid_samples
            .iter()
            .map(|sample| sample.mapped_addr.port())
            .collect();
        let stride = detect_adaptive_stride(&ports);
        let legacy_allocation = match stride {
            Some((delta, confidence, deviation)) => PortAllocation::Sequential {
                stride: delta,
                confidence,
                deviation,
            },
            None => PortAllocation::Randomized,
        };
        let window_alloc = detect_sequential_window(&ports);
        // 有明确目的端口时精确区分 ADM 与 APDM；否则保守归为 APDM。
        let global_mapping = if has_same_ip_diff_port_diff_mapped {
            MappingBehavior::AddressPortDependent
        } else if has_same_ip_diff_port_same_mapped && has_diff_ip_diff_mapped {
            MappingBehavior::AddressDependent
        } else {
            MappingBehavior::AddressPortDependent
        };
        let confidence = if stride.is_some() || window_alloc.is_some() {
            75
        } else {
            60
        };
        if let Some(egress) = egresses.first_mut() {
            egress.mapping = global_mapping;
            if let Some(window) = window_alloc {
                egress.allocation = window;
            }
            egress.confidence = confidence;
        }
        let egress_behavior = if same_dest_mapped.values().any(|m| m.len() >= 2) {
            StunEgressBehavior::TimeVarying
        } else {
            StunEgressBehavior::SingleObserved
        };
        let evidence = StunV3Evidence {
            generation,
            global_mapping,
            filtering: FilteringBehavior::Unknown,
            egress_behavior,
            preferred_egress,
            egresses,
            ipv4_udp: StunReachability::Confirmed,
            ipv6_udp: StunReachability::Unknown,
            confidence,
        };
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Symmetric,
            external_addr: valid_samples.last().map(|s| s.mapped_addr),
            confirmed_cone: false,
            port_preserved: false,
            port_stride: stride.map(|(delta, _, _)| delta),
            observations: legacy_obs,
            mapping: global_mapping,
            filtering: FilteringBehavior::Unknown,
            allocation: legacy_allocation,
            public_ipv4_count,
            confidence,
            samples: valid_samples,
            v3_evidence: evidence,
        };
    }

    // 多公网出口（如 2 国内一致 + 1 海外矛盾，或 9 IP CGNAT 出口池）：
    // - global_mapping 严格保持 Unknown（绝不晋升全局 EIM，绝不凭地理猜测 VPN）；
    // - preferred_egress 保留共识最强的出口摘要供诊断与后续目标特定探测使用。
    let egress_behavior = if has_time_varying_ip {
        StunEgressBehavior::TimeVarying
    } else {
        StunEgressBehavior::DestinationDependent
    };
    let preferred_consensus = preferred_egress
        .and_then(|idx| egresses.get(idx as usize))
        .filter(|e| e.distinct_server_count >= 2)
        .and_then(|e| e.consistent_mapped_addr);

    let (topology, external_addr, confidence) = if let Some(consensus_addr) = preferred_consensus {
        // 存在局部多异源共识但同时存在矛盾出口：拓扑诚实标为 Unknown（非 Cone，非 confirmed_cone），
        // 保留 consensus_addr 为 external_addr 与 preferred_egress 供参考。
        (StunNatTopology::Unknown, Some(consensus_addr), 45)
    } else {
        // 多出口且无任何共识（典型按目的哈希的多 IP CGNAT 池）。
        (
            StunNatTopology::Symmetric,
            valid_samples.last().map(|s| s.mapped_addr),
            35,
        )
    };

    let evidence = StunV3Evidence {
        generation,
        global_mapping: MappingBehavior::Unknown,
        filtering: FilteringBehavior::Unknown,
        egress_behavior,
        preferred_egress,
        egresses,
        ipv4_udp: StunReachability::Confirmed,
        ipv6_udp: StunReachability::Unknown,
        confidence,
    };

    StunTopologyProbe {
        local_port,
        topology,
        external_addr,
        confirmed_cone: false,
        port_preserved: false,
        port_stride: None,
        observations: legacy_obs,
        mapping: MappingBehavior::Unknown,
        filtering: FilteringBehavior::Unknown,
        allocation: if preferred_consensus.is_some() {
            PortAllocation::Unknown
        } else {
            PortAllocation::Randomized
        },
        public_ipv4_count,
        confidence,
        samples: valid_samples,
        v3_evidence: evidence,
    }
}

/// 统计同一目的 IP 在不同目的端口上的映射是否变化（区分 ADM 与 APDM 的核心证据）。
fn detect_same_ip_port_sensitivity(samples: &[StunObservationSample]) -> (bool, bool) {
    let mut by_server_ip: HashMap<IpAddr, Vec<(u16, SocketAddr)>> = HashMap::new();
    for s in samples {
        if s.server_addr.port() == 0 {
            continue;
        }
        by_server_ip
            .entry(s.server_addr.ip())
            .or_default()
            .push((s.server_addr.port(), s.mapped_addr));
    }
    let mut diff_port_diff_mapped = false;
    let mut diff_port_same_mapped = false;
    for entries in by_server_ip.values() {
        for i in 0..entries.len() {
            for j in (i + 1)..entries.len() {
                let (p1, m1) = entries[i];
                let (p2, m2) = entries[j];
                if p1 != p2 {
                    if m1 != m2 {
                        diff_port_diff_mapped = true;
                    } else {
                        diff_port_same_mapped = true;
                    }
                }
            }
        }
    }
    (diff_port_diff_mapped, diff_port_same_mapped)
}

/// 检查不同目的 IP 之间是否出现映射差异。
fn detect_diff_ip_mapped_divergence(samples: &[StunObservationSample]) -> bool {
    for i in 0..samples.len() {
        for j in (i + 1)..samples.len() {
            if samples[i].server_addr.ip() != samples[j].server_addr.ip()
                && samples[i].mapped_addr != samples[j].mapped_addr
            {
                return true;
            }
        }
    }
    false
}

/// 构建单个公网 IPv4 出口的汇总档案（含 `SequentialWindow` 与出口内共识统计）。
fn build_egress_observation(
    local_port: u16,
    public_ip: Ipv4Addr,
    samples: &[StunObservationSample],
    global_same_ip_diff_port_diff: bool,
    global_same_ip_diff_port_same: bool,
    global_diff_ip_diff: bool,
) -> StunEgressObservation {
    let mut by_addr: HashMap<SocketAddr, HashSet<IpAddr>> = HashMap::new();
    let mut ports = Vec::with_capacity(samples.len());
    for s in samples {
        by_addr
            .entry(s.mapped_addr)
            .or_default()
            .insert(s.server_addr.ip());
        ports.push(s.mapped_addr.port());
    }
    let (best_addr, best_servers) = by_addr
        .iter()
        .max_by_key(|(_, servers)| servers.len())
        .map(|(&addr, servers)| (addr, servers.len()))
        .unwrap_or((SocketAddr::from((public_ip, 0)), 0));
    let consistent_mapped_addr = (by_addr.len() == 1).then_some(best_addr);
    let latest_port = samples.last().map(|s| s.mapped_addr.port()).unwrap_or(0);
    let sample_count = samples.len().min(u8::MAX as usize) as u8;
    let distinct_server_count = best_servers.min(u8::MAX as usize) as u8;

    let (mapping, allocation, confidence) = if by_addr.len() == 1 {
        let preserved = best_addr.port() == local_port;
        let alloc = if preserved {
            StunPortAllocationV3::Preserved
        } else {
            StunPortAllocationV3::Unknown
        };
        if best_servers >= 2 {
            (MappingBehavior::EndpointIndependent, alloc, 80)
        } else {
            (MappingBehavior::Unknown, alloc, 25)
        }
    } else {
        let window = detect_sequential_window(&ports);
        let (alloc, conf) = match window {
            Some(w @ StunPortAllocationV3::SequentialWindow { confidence, .. }) => (w, confidence),
            Some(other) => (other, 50),
            None => (StunPortAllocationV3::Randomized, 45),
        };
        let mapping = if global_same_ip_diff_port_diff {
            MappingBehavior::AddressPortDependent
        } else if global_same_ip_diff_port_same && global_diff_ip_diff {
            MappingBehavior::AddressDependent
        } else {
            MappingBehavior::AddressPortDependent
        };
        (mapping, alloc, conf)
    };

    StunEgressObservation {
        public_ip,
        mapping,
        allocation,
        latest_port,
        sample_count,
        confidence,
        distinct_server_count,
        consistent_mapped_addr,
    }
}

/// 识别带抖动的同向顺序端口分配窗口（例如实测 `111.48.134.218` 的 `+2..+15` 递增）。
///
/// 约束：
/// - 至少 2 个端口，且所有相邻差值同号、非零、可放入 `i16`；
/// - 常数步长上限 2048；带抖动递增要求最大步长 `<= 64` 且步长跨度 `<= 32`，
///   既能覆盖运营商 CGNAT 并发噪声，也能拒绝随机跳变端口。
pub fn detect_sequential_window(ports: &[u16]) -> Option<StunPortAllocationV3> {
    if ports.len() < 2 {
        return None;
    }
    let deltas: Vec<i32> = ports
        .windows(2)
        .map(|w| i32::from(w[1]) - i32::from(w[0]))
        .collect();
    if deltas.contains(&0) {
        return None;
    }
    let all_pos = deltas.iter().all(|&d| d > 0);
    let all_neg = deltas.iter().all(|&d| d < 0);
    if !all_pos && !all_neg {
        return None;
    }
    let mut sorted = deltas.clone();
    sorted.sort_unstable();
    let min_step_i32 = sorted[0];
    let max_step_i32 = sorted[sorted.len() - 1];
    let max_abs = min_step_i32.unsigned_abs().max(max_step_i32.unsigned_abs());
    if max_abs == 0 || max_abs > 2048 {
        return None;
    }
    let is_constant = min_step_i32 == max_step_i32;
    let spread = (max_step_i32 - min_step_i32) as u32;
    if !is_constant {
        if deltas.len() == 1 || max_abs > 64 || spread > 32 {
            return None;
        }
    } else if deltas.len() == 1 && max_abs > 16 {
        return None;
    }
    let median_step_i32 = if sorted.len().is_multiple_of(2) {
        let hi = sorted.len() / 2;
        (sorted[hi - 1] + sorted[hi]) / 2
    } else {
        sorted[sorted.len() / 2]
    };
    // 线缆掩码表示映射端口本身的奇偶性，与预测端的绝对端口检查一致。
    let mut parity_mask = 0u8;
    for &port in ports {
        if port.is_multiple_of(2) {
            parity_mask |= 0x01;
        } else {
            parity_mask |= 0x02;
        }
    }
    let confidence = if is_constant {
        match deltas.len() {
            1 => 55,
            2 => 72,
            _ => 85,
        }
    } else {
        match deltas.len() {
            2 => 55,
            3..=4 => 65,
            _ => 75,
        }
    };
    Some(StunPortAllocationV3::SequentialWindow {
        min_step: i16::try_from(min_step_i32).ok()?,
        max_step: i16::try_from(max_step_i32).ok()?,
        median_step: i16::try_from(median_step_i32).ok()?,
        parity_mask,
        sample_count: ports.len().min(u8::MAX as usize) as u8,
        confidence,
    })
}

/// 从观测序列提取旧版 V2 自适应主步长（保持与既有 `PortAllocation::Sequential` 兼容）。
fn detect_adaptive_stride(ports: &[u16]) -> Option<(i32, u8, u16)> {
    if ports.len() < 2 {
        return None;
    }
    let deltas: Vec<i32> = ports
        .windows(2)
        .map(|pair| i32::from(pair[1]) - i32::from(pair[0]))
        .collect();
    match deltas.len() {
        1 => {
            let delta = deltas[0];
            (1..=8).contains(&delta.abs()).then_some((delta, 55, 0))
        }
        2 => {
            let first = deltas[0];
            let second = deltas[1];
            if first != 0 && first == second && (1..=2048).contains(&first.abs()) {
                Some((first, 72, 0))
            } else if (first > 0) == (second > 0) && (first - second).abs() <= 2 {
                let average = (f64::from(first) + f64::from(second)) / 2.0;
                let stride = average.round_ties_even() as i32;
                let magnitude = stride.abs();
                if (8..=2048).contains(&magnitude) {
                    let deviation = first
                        .abs_diff(stride)
                        .max(second.abs_diff(stride))
                        .min(u16::MAX as u32) as u16;
                    Some((stride, 60, deviation))
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => {
            let n = ports.len() as f64;
            let mean_index = (n - 1.0) / 2.0;
            let mean_port = ports.iter().map(|port| f64::from(*port)).sum::<f64>() / n;
            let mut covariance = 0.0;
            let mut variance = 0.0;
            for (index, port) in ports.iter().enumerate() {
                let centered = index as f64 - mean_index;
                covariance += centered * (f64::from(*port) - mean_port);
                variance += centered * centered;
            }
            if variance <= 0.0 {
                return None;
            }
            let slope = covariance / variance;
            let stride = slope.round_ties_even() as i32;
            let magnitude = stride.unsigned_abs();
            if magnitude == 0 || magnitude > 2048 {
                return None;
            }
            let intercept = mean_port - f64::from(stride) * mean_index;
            let deviation = ports
                .iter()
                .enumerate()
                .map(|(index, port)| {
                    (f64::from(*port) - (intercept + f64::from(stride) * index as f64)).abs()
                })
                .fold(0.0_f64, f64::max)
                .ceil();
            let tolerance = (magnitude / 8).clamp(2, 8);
            if !deviation.is_finite() || deviation > f64::from(tolerance) {
                return None;
            }
            let confidence = if deviation == 0.0 { 85 } else { 65 };
            Some((stride, confidence, deviation as u16))
        }
    }
}

/// 接收按发包顺序排列且已验证来源的旧观测样本，委派到统一的无 False-EIM 分类核心。
pub(crate) fn classify_distinct_stun_observations(
    local_port: u16,
    deduped: Vec<StunServerObservation>,
) -> StunTopologyProbe {
    let samples: Vec<StunObservationSample> = deduped
        .into_iter()
        .enumerate()
        .map(|(index, obs)| StunObservationSample {
            // port=0 表示调用方未提供目的端口，分类器仍会严格执行零矛盾 EIM 门槛与多出口保留。
            server_addr: SocketAddr::new(obs.server_ip, 0),
            logical_tx_id: [0u8; 12],
            send_order: index,
            response_origin: None,
            other_addr: None,
            mapped_addr: obs.mapped_addr,
            rtt_ms: 0,
        })
        .collect();
    classify_stun_samples(local_port, &samples)
}

/// 结合「已向真实公网 IP 发出的 STUN 探测数」与「公网 TCP 基础连通性」精确区分 `Unknown` 与 `UdpBlocked`。
pub fn classify_stun_topology_with_reachability(
    local_port: u16,
    observations: &[StunServerObservation],
    real_public_targets_sent: usize,
    wan_tcp_reachable: bool,
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }
    if !observations.is_empty() {
        return classify_stun_topology(local_port, observations);
    }
    let topology = if real_public_targets_sent > 0 && wan_tcp_reachable {
        StunNatTopology::UdpBlocked
    } else {
        StunNatTopology::Unknown
    };
    let ipv4_udp = if topology == StunNatTopology::UdpBlocked {
        StunReachability::Unavailable
    } else {
        StunReachability::Unknown
    };
    StunTopologyProbe {
        local_port,
        topology,
        v3_evidence: StunV3Evidence {
            ipv4_udp,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 校验 STUN 返回地址是否为真实可用的公网单播 IPv4（自动拦截私网、CGNAT、保留段与 Fake-IP）。
pub(crate) fn is_valid_public_ipv4_mapping(addr: SocketAddr) -> bool {
    addr.is_ipv4()
        && addr.port() > 0
        && matches!(
            classify_ip_address_scope(addr.ip()),
            IpAddressScope::GlobalUnicast
        )
        && !is_unusable_direct_ip(addr.ip())
}

/// 校验 STUN 返回地址是否为真实可用的公网单播 IPv6（拦截链路本地、ULA 与 TUN 虚拟段）。
pub(crate) fn is_valid_public_ipv6_mapping(addr: SocketAddr) -> bool {
    addr.is_ipv6()
        && addr.port() > 0
        && matches!(
            classify_ip_address_scope(addr.ip()),
            IpAddressScope::GlobalUnicast
        )
        && !is_unusable_direct_ip(addr.ip())
}

/// 解码 RFC 5389 IPv4/IPv6 地址属性（`MAPPED-ADDRESS`、`XOR-MAPPED-ADDRESS`、`RESPONSE-ORIGIN`、`OTHER-ADDRESS`）。
fn decode_mapped_attr(value: &[u8], tx_id: &[u8; 12], xored: bool) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = if xored {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    match family {
        0x01 => {
            let ip = if xored {
                Ipv4Addr::new(
                    value[4] ^ cookie_bytes[0],
                    value[5] ^ cookie_bytes[1],
                    value[6] ^ cookie_bytes[2],
                    value[7] ^ cookie_bytes[3],
                )
            } else {
                Ipv4Addr::new(value[4], value[5], value[6], value[7])
            };
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        0x02 if value.len() >= 20 => {
            let mut raw = [0u8; 16];
            if xored {
                for i in 0..4 {
                    raw[i] = value[4 + i] ^ cookie_bytes[i];
                }
                for i in 0..12 {
                    raw[4 + i] = value[8 + i] ^ tx_id[i];
                }
            } else {
                raw.copy_from_slice(&value[4..20]);
            }
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(raw),
                port,
                0,
                0,
            )))
        }
        _ => None,
    }
}
