//! 一轮探测由一个 future 独占全部 socket；读、写、限速与交接共享生命周期。
//! 角色在双方观测交换后确定：稳定端单套接字有界猜端口/预测，困难端多套接字集中访问稳定端点。
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    task::Poll,
    time::Duration,
};

use crate::{IpAddressScope, classify_ip_address_scope};
use nndesk_application::AppError;
use nndesk_domain::{
    EffectiveTraversalPlanV3, MAX_V3_EGRESS_PROFILES, MAX_V3_PPS, MAX_V3_SOCKETS, PunchRole,
    TraversalStrategy,
};
use nndesk_protocol::{MAX_P2P_UPGRADE_CANDIDATES, PunchMode};
use tokio::{io::ReadBuf, net::UdpSocket, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    oob_punch_schedule::{
        MAX_PEER_REFLEXIVE, build_two_phase_difficult_sequence, compute_timing_budget,
        compute_timing_budget_from_effective_v3, create_monotonic_ticker, data_rate_pps,
        interleaved_birthday_targets, interleaved_divisible_targets,
    },
    oob_punch_wire::{
        BIRTHDAY_TARGETS, PACKET_LEN, PunchKind, decode_punch_packet, derive_punch_key,
        encode_punch_packet,
    },
    udp_socket::{
        bind_resilient_udp_socket, is_transient_udp_recv_error, restore_unicast_ttl,
        try_get_unicast_ttl, try_set_low_ttl,
    },
};

/// IPv4 打洞池硬上限（含主 IPv4 socket），与 V3 桌面端预算 160 一致。
const MAX_SOCKETS: usize = MAX_V3_SOCKETS as usize;
/// 允许附带少量 IPv6 / 辅助 socket 与 160 条 IPv4 池同时存在。
const MAX_ENGINE_SOCKETS: usize = MAX_SOCKETS + 4;
const MAX_RATE: u32 = MAX_V3_PPS as u32;
const GRACE: Duration = Duration::from_millis(50);
/// 提名应答宽限期：失败方必须至少跨过一个完整提名重传周期才能离场，
/// 否则提名 Pong 丢包时两侧会给出不一致结果（审计 P1-06）。
const NOMINATION_GRACE_MIN: Duration = Duration::from_millis(120);
const NOMINATION_GRACE_MAX: Duration = Duration::from_millis(400);
/// 提名宽限覆盖的探测节拍倍数：配合 1/4 探测让位于备选扫描的调度，约覆盖 1.5 轮提名重传。
const NOMINATION_GRACE_TICKS: u32 = 6;
/// 单候选若在窗口内收不到可确认证据即降权，继续扫描备选，防止单向候选垄断整轮。
const TENTATIVE_DEADLINE: Duration = Duration::from_millis(320);
const CHALLENGE_INTERVAL: Duration = Duration::from_millis(120);
// 协调端选定一条实测路径后才置位，解决多对端口同时命中时双端各自选胜的问题。
const NOMINATED: u16 = 1 << 15;
// 同一公网地址下可能收到自己的探测，以发起方向区分 NAT 回环与有效对端。
const FOLLOWER: u16 = 1 << 14;
const REPLY_QUEUE_CAP: usize = 64;
type Path = (usize, SocketAddr);

pub struct OobPunchConfig {
    pub session_nonce: u64,
    pub local_id: String,
    pub remote_id: String,
    pub local_cert_sha256: [u8; 32],
    pub remote_cert_sha256: [u8; 32],
    pub mode: PunchMode,
    pub remote_candidates: Vec<SocketAddr>,
    pub remote_port_stride: Option<i32>,
    pub timeout: Duration,
    pub birthday_socket_count: usize,
    pub max_packets_per_sec: u32,
    pub enable_low_ttl_prewarm: bool,
    /// 双端观测交换后由规划器确定的显式计划；旧协议兼容路径为 `None`。
    pub plan: Option<nndesk_domain::TraversalPlan>,
    /// 本端在本轮计划中的角色，必须由会话层按计划填写。
    pub role: Option<PunchRole>,
    /// 由远端 NAT 档案推导出的预测端口窗口（最多 64 个，仅对公网 IPv4 展开）。
    pub remote_predicted_ports: Vec<u16>,
    /// 远端实测公网 IPv4 观测 IP（可覆盖测试/模拟器入口，正常由 NAT 档案填充）。
    pub remote_public_ipv4: Vec<Ipv4Addr>,
    /// 允许测试在环回别名上验证端口预测/生日调度；生产与默认均关闭。
    pub allow_loopback: bool,
    /// V3 四消息握手确定性推导出的最终执行计划；存在时优先驱动预算与两阶段调度。
    pub effective_plan_v3: Option<EffectiveTraversalPlanV3>,
    /// 主动探测阶段时长（不含 nomination grace）；为 `None` 时取 `effective_plan_v3` 或 `timeout`。
    pub probe_duration: Option<Duration>,
    /// 提名应答宽限时长；为 `None` 时取 `effective_plan_v3` 或 `nomination_grace(interval)`。
    pub nomination_grace: Option<Duration>,
    /// 估算信令单向/往返偏移，仅用于 `AsymmetricBirthday` 稳定端起喷延迟估算。
    pub signaling_skew: Duration,
}

impl Default for OobPunchConfig {
    /// 默认禁用无条件低 TTL 预热，速率与预算落在生产安全范围。
    fn default() -> Self {
        Self {
            session_nonce: 0,
            local_id: String::new(),
            remote_id: String::new(),
            local_cert_sha256: [0; 32],
            remote_cert_sha256: [0; 32],
            mode: PunchMode::ConeDirect,
            remote_candidates: Vec::new(),
            remote_port_stride: None,
            timeout: Duration::from_secs(3),
            birthday_socket_count: MAX_SOCKETS,
            max_packets_per_sec: 80,
            enable_low_ttl_prewarm: false,
            plan: None,
            role: None,
            remote_predicted_ports: Vec::new(),
            remote_public_ipv4: Vec::new(),
            allow_loopback: false,
            effective_plan_v3: None,
            probe_duration: None,
            nomination_grace: None,
            signaling_skew: Duration::ZERO,
        }
    }
}

pub struct OobPunchSuccess {
    pub socket: std::net::UdpSocket,
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub mode: PunchMode,
}

/// 生日模式使用独立端口维持多个 NAT 映射，其他模式复用单端口；池受限时按可用数量优雅降级。
pub async fn bind_punch_sockets(
    mode: PunchMode,
    birthday_count: usize,
    bind_v6: bool,
) -> Result<Vec<UdpSocket>, AppError> {
    let count = if mode == PunchMode::BirthdaySpray {
        birthday_count.clamp(1, MAX_SOCKETS)
    } else {
        1
    };
    let addr = if bind_v6 {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let mut sockets = Vec::with_capacity(count);
    for _ in 0..count {
        match bind_resilient_udp_socket(addr).await {
            Ok(socket) => sockets.push(socket),
            Err(err) if !sockets.is_empty() => {
                tracing::warn!(
                    desired = count,
                    bound = sockets.len(),
                    %err,
                    "NAT 套接字池受系统限制已降级，继续使用已绑定套接字"
                );
                break;
            }
            Err(err) => return Err(transport(err)),
        }
    }
    Ok(sockets)
}

/// 保留系统错误文本供控制流诊断。
fn transport(error: io::Error) -> AppError {
    AppError::Transport(error.to_string())
}

/// 直接候选优先级：LAN/环回优先、其次公网 IPv6 与普通公网 IPv4 Reflexive，最后 CGNAT。
fn direct_target_priority(ip: IpAddr) -> u8 {
    match classify_ip_address_scope(ip) {
        IpAddressScope::Loopback => 0,
        IpAddressScope::PrivateLan | IpAddressScope::LinkLocal => 1,
        IpAddressScope::GlobalUnicast if ip.is_ipv6() => 2,
        IpAddressScope::GlobalUnicast => 3,
        IpAddressScope::CarrierGradeNat => 4,
        IpAddressScope::TunnelFake => 5,
    }
}

/// 判断候选是否可作为端口扩张目标；只允许公网 IPv4（测试显式允许环回别名）。
fn is_expansion_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_link_local()
                && (matches!(
                    classify_ip_address_scope(IpAddr::V4(v4)),
                    IpAddressScope::GlobalUnicast
                ) || (allow_loopback && v4.is_loopback()))
        }
        IpAddr::V6(_) => false,
    }
}

/// 有序探测路径计划：在绑定时一次性生成确定序列，纯测试可直接遍历同一计划统计预算。
#[derive(Clone, Debug, Default)]
pub struct PunchSchedule {
    sequence: Vec<(usize, SocketAddr)>,
    cursor: usize,
    /// 双侧可预测时承担逐序号预测的套接字：映射序号必须严格 = 预测序号。
    prediction_socket: Option<usize>,
    /// IPv4 备用套接字：仅承载 IPv4 直连候选/挑战/非窗口回复，避免污染预测序号。
    aux_socket: Option<usize>,
    /// IPv6 套接字：仅承载 IPv6 直连候选与回复，绝不混用 IPv4 备用套接字。
    aux_v6_socket: Option<usize>,
    /// 预测步骤目标集合，用于区分“序号内”与“序号外”发送。
    prediction_targets: HashSet<SocketAddr>,
}

impl PunchSchedule {
    /// 按配置与套接字地址族生成有序计划；调用方与测试共用同一调度真值源。
    pub fn new(config: &OobPunchConfig, socket_is_ipv6: &[bool]) -> Self {
        let strategy = effective_strategy(config);
        let role = effective_role(config);
        let first_v4 = socket_is_ipv6.iter().position(|v6| !*v6);
        let first_v6 = socket_is_ipv6.iter().position(|v6| *v6);
        let direct_pairs = build_direct_pairs(config, socket_is_ipv6, first_v4, first_v6);
        let mut sequence = Vec::new();
        let expansion_ips = expansion_ips(config);
        let v4_socket = first_v4.or(first_v6);
        let mut prediction_targets = HashSet::new();

        match strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                sequence.extend(direct_pairs);
            }
            TraversalStrategy::PredictableStride => {
                if role == PunchRole::Difficult {
                    let pool: Vec<usize> = socket_is_ipv6
                        .iter()
                        .enumerate()
                        .filter_map(|(index, v6)| (!*v6).then_some(index))
                        .collect();
                    append_pool_sequence(
                        &mut sequence,
                        &direct_pairs,
                        &pool,
                        &stable_peer_targets(config, &expansion_ips),
                    );
                } else if let Some(socket) = v4_socket {
                    let predicted = divisible_targets(config, &expansion_ips);
                    append_single_socket_sequence(&mut sequence, &direct_pairs, socket, &predicted);
                } else {
                    sequence.extend(direct_pairs);
                }
            }
            TraversalStrategy::DualPredictable => {
                // 严格按地址族分离辅助套接字：绝不把 IPv6 候选路由到 IPv4 备用套接字。
                let aux_v4 = socket_is_ipv6
                    .iter()
                    .enumerate()
                    .filter_map(|(index, v6)| (!*v6).then_some(index))
                    .nth(1);
                if let Some(socket) = first_v4 {
                    // 双向可预测的根因修复（审计 P0-04）：预测目标按计划顺序**独占**主 IPv4 套接字，
                    // 一步一条新映射；IPv4 直连候选改由备用 IPv4 套接字发送，IPv6 直连候选走 first_v6。
                    let predicted = divisible_targets(config, &expansion_ips);
                    if predicted.is_empty() {
                        sequence.extend(direct_pairs);
                        return Self {
                            sequence,
                            cursor: 0,
                            prediction_socket: None,
                            aux_socket: None,
                            aux_v6_socket: first_v6,
                            prediction_targets,
                        };
                    }
                    for addr in &predicted {
                        prediction_targets.insert(*addr);
                    }
                    sequence.extend(predicted.iter().map(|addr| (socket, *addr)));
                    for (_, addr) in &direct_pairs {
                        if addr.is_ipv6() {
                            if let Some(v6) = first_v6 {
                                sequence.push((v6, *addr));
                            }
                        } else if let Some(aux) = aux_v4 {
                            sequence.push((aux, *addr));
                        }
                    }
                    return Self {
                        sequence,
                        cursor: 0,
                        prediction_socket: Some(socket),
                        aux_socket: aux_v4,
                        aux_v6_socket: first_v6,
                        prediction_targets,
                    };
                }
                sequence.extend(direct_pairs);
            }
            TraversalStrategy::AsymmetricBirthday => {
                if role == PunchRole::Difficult {
                    let pool: Vec<usize> = socket_is_ipv6
                        .iter()
                        .enumerate()
                        .filter_map(|(index, v6)| (!*v6).then_some(index))
                        .collect();
                    let targets = stable_peer_targets(config, &expansion_ips);
                    // V3 两阶段：困难端 Phase 1 严格先向单个最佳已验证 EIM 稳定端点每 socket 发 1 Ping。
                    build_two_phase_difficult_sequence(
                        &mut sequence,
                        &direct_pairs,
                        &pool,
                        &targets,
                    );
                } else if let Some(socket) = v4_socket {
                    let guesses = birthday_targets(config, &expansion_ips);
                    append_single_socket_sequence(&mut sequence, &direct_pairs, socket, &guesses);
                } else {
                    sequence.extend(direct_pairs);
                }
            }
        }
        Self {
            sequence,
            cursor: 0,
            prediction_socket: None,
            aux_socket: None,
            aux_v6_socket: first_v6,
            prediction_targets,
        }
    }

    /// 暴露完整有序计划供统计回归直接验证映射创建与互异端口预算。
    pub fn sequence(&self) -> &[(usize, SocketAddr)] {
        &self.sequence
    }

    /// 该套接字是否承担逐序号预测（映射序号敏感）。
    pub fn is_prediction_socket(&self, socket: usize) -> bool {
        self.prediction_socket == Some(socket)
    }

    /// 该目标是否属于计划内的预测步骤。
    pub fn is_prediction_target(&self, target: SocketAddr) -> bool {
        self.prediction_targets.contains(&target)
    }

    /// 备用 IPv4 套接字；没有备用套接字时返回 `None`。
    pub fn aux_socket(&self) -> Option<usize> {
        self.aux_socket
    }

    /// 预测窗口总步数：窗口内每步必须恰好消耗一条新映射。
    pub fn prediction_window(&self) -> usize {
        self.prediction_targets.len()
    }

    /// 把一次发送重定向到不污染预测序号且**地址族匹配**的套接字。
    ///
    /// 约束：
    /// - 只要预测窗口未走完，任何非预测目标的发送都会让本机 NAT 多消耗一条顺手分配，
    ///   使后续预测端口整体错位（审计 P0-04），所以窗口内直接返回 `None`（绝不丢弃回复，由调用方保留在队列）；
    /// - IPv6 目标绝不路由到 IPv4 备用套接字，IPv4 目标绝不路由到 IPv6 套接字。
    pub fn route_off_prediction(
        &self,
        socket: usize,
        target: SocketAddr,
        window_open: bool,
    ) -> Option<usize> {
        if !self.is_prediction_socket(socket) || self.is_prediction_target(target) {
            return Some(socket);
        }
        if window_open {
            return None;
        }
        let candidate_aux = if target.is_ipv6() {
            self.aux_v6_socket
        } else {
            self.aux_socket
        };
        Some(candidate_aux.filter(|aux| *aux != socket).unwrap_or(socket))
    }
}

/// 提名后的离场宽限：必须跨过一个对端提名重传周期，让丢包的一侧仍能再收到一次提名。
pub fn nomination_grace(interval: Duration) -> Duration {
    interval
        .saturating_mul(NOMINATION_GRACE_TICKS)
        .clamp(NOMINATION_GRACE_MIN, NOMINATION_GRACE_MAX)
}

impl Iterator for PunchSchedule {
    type Item = (usize, SocketAddr);

    /// 顺序取下一项；序列循环使用但稳定端第一遍保证覆盖全部互异猜测端口。
    fn next(&mut self) -> Option<Self::Item> {
        if self.sequence.is_empty() {
            return None;
        }
        let item = self.sequence[self.cursor % self.sequence.len()];
        self.cursor = self.cursor.wrapping_add(1);
        Some(item)
    }
}

fn effective_strategy(config: &OobPunchConfig) -> TraversalStrategy {
    if let Some(plan) = &config.effective_plan_v3 {
        return plan.strategy;
    }
    if let Some(plan) = &config.plan {
        return plan.strategy;
    }
    match config.mode {
        PunchMode::ConeDirect => TraversalStrategy::DirectCandidates,
        PunchMode::LinearStride => TraversalStrategy::PredictableStride,
        PunchMode::BirthdaySpray => TraversalStrategy::AsymmetricBirthday,
    }
}

fn effective_role(config: &OobPunchConfig) -> PunchRole {
    config.role.unwrap_or(PunchRole::Stable)
}

/// 提取远端可扩张公网 IPv4；显式字段优先，其次仅取公网单播/测试允许的环回别名，绝不含 LAN 与 IPv6。
fn expansion_ips(config: &OobPunchConfig) -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    for ip in &config.remote_public_ipv4 {
        if is_expansion_ip(IpAddr::V4(*ip), config.allow_loopback)
            && !ips.contains(ip)
            && ips.len() < MAX_V3_EGRESS_PROFILES
        {
            ips.push(*ip);
        }
    }
    if !ips.is_empty() {
        return ips;
    }
    let mut sorted = config.remote_candidates.clone();
    sorted.sort_by_key(|addr| direct_target_priority(addr.ip()));
    for addr in sorted {
        if let IpAddr::V4(v4) = addr.ip()
            && is_expansion_ip(addr.ip(), config.allow_loopback)
            && !ips.contains(&v4)
            && ips.len() < MAX_V3_EGRESS_PROFILES
        {
            ips.push(v4);
        }
    }
    ips
}

/// 直接候选去重排序并按地址族匹配持久套接字；IPv6/LAN 永不附加端口预测。
fn build_direct_pairs(
    config: &OobPunchConfig,
    _socket_is_ipv6: &[bool],
    first_v4: Option<usize>,
    first_v6: Option<usize>,
) -> Vec<(usize, SocketAddr)> {
    let mut targets = config.remote_candidates.clone();
    targets.sort_by_key(|addr| (direct_target_priority(addr.ip()), addr.port()));
    targets.dedup();
    let mut pairs = Vec::with_capacity(targets.len());
    for addr in targets {
        let socket = if addr.is_ipv6() { first_v6 } else { first_v4 };
        if let Some(socket) = socket {
            pairs.push((socket, addr));
        }
    }
    pairs
}

/// 稳定端向远端公网 IPv4 **交错**发送预测窗口（修复 IP#0 独占全部 64 槽位缺陷）。
fn divisible_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let limit = config
        .effective_plan_v3
        .as_ref()
        .map(|p| usize::from(p.max_predicted_targets))
        .filter(|c| *c > 0)
        .unwrap_or(64);
    let fallback_bases: Vec<SocketAddr> = config
        .remote_candidates
        .iter()
        .copied()
        .filter(|base| is_expansion_ip(base.ip(), config.allow_loopback))
        .collect();
    interleaved_divisible_targets(
        expansion_ips,
        &config.remote_predicted_ports,
        config.remote_port_stride,
        &fallback_bases,
        limit,
    )
}

/// 稳定端有界互素步长猜端口；跨公网 IP 交错喷射且每个 IP 使用独立置换种子 `seed ^ hash(ip)`。
fn birthday_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let total = config
        .effective_plan_v3
        .as_ref()
        .map(|plan| usize::from(plan.stable_guess_count))
        .or_else(|| {
            config
                .plan
                .as_ref()
                .map(|plan| usize::from(plan.stable_guess_count))
        })
        .filter(|count| *count > 0)
        .unwrap_or(BIRTHDAY_TARGETS);
    interleaved_birthday_targets(config.session_nonce, total, expansion_ips)
}

/// 困难端瞄准的同一批稳定对端精确端点：远端公网 IPv4 的观测候选地址，按预算截断。
fn stable_peer_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let matches_public = |addr: &SocketAddr| {
        expansion_ips.is_empty()
            || matches!(addr.ip(), IpAddr::V4(v4) if expansion_ips.contains(&v4))
    };
    let mut candidates = config.remote_candidates.clone();
    candidates.sort_by_key(|addr| (direct_target_priority(addr.ip()), addr.port()));
    for addr in &candidates {
        if addr.is_ipv4() && matches_public(addr) && seen.insert(*addr) {
            targets.push(*addr);
            if targets.len() >= 4 {
                return targets;
            }
        }
    }
    if targets.is_empty() {
        for addr in candidates {
            if addr.is_ipv4() && seen.insert(addr) {
                targets.push(addr);
                if targets.len() >= 4 {
                    break;
                }
            }
        }
    }
    targets
}

/// 单持久套接字：先快速覆盖直接候选，再覆盖互异猜测/预测，两者交错保留 LAN/IPv6 自愈机会。
fn append_single_socket_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    socket: usize,
    expansion_targets: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    if expansion_targets.is_empty() {
        return;
    }
    for (index, addr) in expansion_targets.iter().enumerate() {
        sequence.push((socket, *addr));
        if (index + 1) % 16 == 0 && !direct_pairs.is_empty() {
            sequence.push(direct_pairs[(index / 16) % direct_pairs.len()]);
        }
    }
}

/// 困难端：每个池套接字轮流瞄准同一批稳定端点，并保留低频直接候选探测。
fn append_pool_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    pool: &[usize],
    stable_targets: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    if pool.is_empty() || stable_targets.is_empty() {
        return;
    }
    let mut emitted = 0usize;
    for round in 0..4 {
        for &socket in pool {
            for &target in stable_targets {
                if let Some(&pair) = direct_pairs.get(emitted % direct_pairs.len().max(1))
                    && emitted % 32 == 31
                    && !direct_pairs.is_empty()
                {
                    sequence.push(pair);
                }
                sequence.push((socket, target));
                emitted += 1;
            }
        }
        if round == 3 {
            break;
        }
    }
    // 循环边界再补一次池首套接字，保证短预算轮也能让每个套接字至少创建映射。
    if let (Some(&socket), Some(&target)) = (pool.first(), stable_targets.first())
        && !sequence.contains(&(socket, target))
    {
        sequence.push((socket, target));
    }
}

/// 计划是否为双困难生日打洞（双方都开池建映射并互猜端口）。
fn is_dual_difficult(config: &OobPunchConfig) -> bool {
    config.plan.as_ref().is_some_and(|plan| {
        plan.strategy == TraversalStrategy::AsymmetricBirthday
            && plan.initiator_role == PunchRole::Difficult
            && plan.responder_role == PunchRole::Difficult
    })
}

/// 双困难调度：先让池内每个套接字向对端观测端点发一包建映射，
/// 再由主套接字完整覆盖猜测端口，期间周期性刷新池映射防过期。
/// 顺序约束：映射必须先于对端猜测到达而存在，故建映射段排在猜测段之前；
/// 猜测段完整发完优先于池的重复刷新，序列总量与速率×时长预算对齐。
fn append_dual_birthday_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    pool: &[usize],
    stable_targets: &[SocketAddr],
    guesses: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    let (Some(&primary), Some(&target)) = (pool.first(), stable_targets.first()) else {
        return;
    };
    for &socket in pool {
        sequence.push((socket, target));
    }
    for (index, addr) in guesses.iter().enumerate() {
        sequence.push((primary, *addr));
        if (index + 1) % 32 == 0 {
            // 刷新一个池映射并顺带直探，防 NAT 映射在长轮次中过期。
            let socket = pool[(index / 32) % pool.len()];
            sequence.push((socket, target));
            if !direct_pairs.is_empty() {
                sequence.push(direct_pairs[(index / 32) % direct_pairs.len()]);
            }
        }
    }
    // 猜测走完后池再整体刷新一轮，覆盖对端猜测段后半程到达的包。
    for &socket in pool {
        sequence.push((socket, target));
    }
}

/// 对端身份候选或观测公网 IP 的任意端口均视为已通告可达端点；跨 IP 别名走认证 peer-reflexive。
fn is_known_remote(source: SocketAddr, config: &OobPunchConfig) -> bool {
    config.remote_candidates.contains(&source)
}

struct PathEvidence {
    saw_ping: bool,
    replied: bool,
    samples: u8,
    rtt: Duration,
    routable: bool,
    peer_reflexive: bool,
    peer_nominated: bool,
    nomination_replied: bool,
    /// 已应答的提名 Pong 数量，用于丢包场景下的重传收敛诊断。
    nomination_replies: u8,
    created: Instant,
    last_challenge: Option<Instant>,
    challenge_validated: bool,
}

impl Default for PathEvidence {
    fn default() -> Self {
        Self {
            saw_ping: false,
            replied: false,
            samples: 0,
            rtt: Duration::ZERO,
            routable: false,
            peer_reflexive: false,
            peer_nominated: false,
            nomination_replied: false,
            nomination_replies: 0,
            created: Instant::now(),
            last_challenge: None,
            challenge_validated: false,
        }
    }
}

struct Pending {
    sent: Instant,
    target: SocketAddr,
}

struct Attempt {
    leader: bool,
    focus: Option<(Path, Instant)>,
    winner: Option<(Path, Instant)>,
    paths: HashMap<Path, PathEvidence>,
    pending: HashMap<(usize, u16), Pending>,
    replies: VecDeque<(Path, u16)>,
    peer_reflexive_count: usize,
    probe_counter: u64,
}

impl Attempt {
    /// 构造只接受当前轮方向标记的对端探测，leader 负责提名。
    fn new(leader: bool) -> Self {
        Self {
            leader,
            focus: None,
            winner: None,
            paths: HashMap::new(),
            pending: HashMap::new(),
            replies: VecDeque::new(),
            peer_reflexive_count: 0,
            probe_counter: 0,
        }
    }

    /// 插入路径证据；对 peer-reflexive 严格应用上限并在满池时淘汰最早未验证候选。
    fn insert_path(&mut self, path: Path, routable: bool, peer_reflexive: bool, now: Instant) {
        if self.paths.contains_key(&path) {
            return;
        }
        if peer_reflexive {
            if self.peer_reflexive_count >= MAX_PEER_REFLEXIVE {
                let eviction = self
                    .paths
                    .iter()
                    .filter(|(_, ev)| ev.peer_reflexive && !ev.routable)
                    .min_by_key(|(_, ev)| ev.created)
                    .map(|(p, _)| *p);
                let Some(evict) = eviction else {
                    return;
                };
                if self.paths.remove(&evict).is_some() {
                    self.peer_reflexive_count = self.peer_reflexive_count.saturating_sub(1);
                }
            }
            self.peer_reflexive_count += 1;
        }
        self.paths.insert(
            path,
            PathEvidence {
                routable,
                peer_reflexive,
                created: now,
                ..Default::default()
            },
        );
    }

    /// 仅排队有效响应的最短去重队列，满时丢弃重复而非阻塞后续反探。
    fn queue_reply(&mut self, path: Path, seq: u16) {
        if self.replies.len() < REPLY_QUEUE_CAP && !self.replies.contains(&(path, seq)) {
            if seq & NOMINATED != 0 {
                // 提名应答优先排入队首，保证控制通道第一时间重传提名 Pong。
                self.replies.push_front((path, seq));
            } else {
                self.replies.push_back((path, seq));
            }
        }
    }

    /// 取出第一条当前可安全发送的回复；预测窗口内的“序号外”回复保留在队列中等待窗口关闭或备用套接字，绝不静默丢弃。
    fn pop_routable_reply(
        &mut self,
        schedule: &PunchSchedule,
        window_open: bool,
    ) -> Option<(Path, u16, usize)> {
        let pos = self.replies.iter().position(|(path, _)| {
            schedule
                .route_off_prediction(path.0, path.1, window_open)
                .is_some()
        })?;
        let (path, seq) = self.replies.remove(pos)?;
        let reply_socket = schedule.route_off_prediction(path.0, path.1, window_open)?;
        Some((path, seq, reply_socket))
    }

    /// 到期清空 tentative focus 证据；继续保留扫描预算探测其他候选。
    fn expire_focus(&mut self, now: Instant) {
        if let Some((_, deadline)) = self.focus
            && now >= deadline
        {
            self.focus = None;
        }
    }

    /// 选择下一条 Ping 路径：挑战优先于轮换，focus 占 3/4 探测但每 4 次必让出一次备选扫描。
    /// 第四项表示该路径是否来自计划序列（用于推进预测窗口计数）。
    fn next_probe_path(
        &mut self,
        schedule: &mut PunchSchedule,
        retired: &[bool],
        now: Instant,
    ) -> Option<(usize, SocketAddr, bool, bool)> {
        self.probe_counter = self.probe_counter.wrapping_add(1);
        let challenge = self
            .paths
            .iter()
            .filter(|(_, ev)| {
                ev.peer_reflexive
                    && !ev.routable
                    && ev.last_challenge.is_none_or(|sent| {
                        now.saturating_duration_since(sent) >= CHALLENGE_INTERVAL
                    })
            })
            .min_by_key(|(_, ev)| ev.created)
            .map(|(path, _)| *path);
        if let Some(path) = challenge
            && self.probe_counter.is_multiple_of(2)
            && !retired.get(path.0).copied().unwrap_or(false)
        {
            if let Some(ev) = self.paths.get_mut(&path) {
                ev.last_challenge = Some(now);
            }
            return Some((path.0, path.1, false, false));
        }
        let focus_active = self
            .focus
            .filter(|(_, deadline)| now < *deadline)
            .map(|(path, _)| path);
        if let Some(path) = focus_active
            && self.probe_counter % 4 != 3
            && !retired.get(path.0).copied().unwrap_or(false)
        {
            return Some((path.0, path.1, true, false));
        }
        // 跳过已退役套接字的调度项，最多尝试整个序列一轮。
        let len = schedule.sequence().len();
        for _ in 0..len {
            let (socket, addr) = schedule.next()?;
            if retired.get(socket).copied().unwrap_or(false) {
                continue;
            }
            let is_focus = focus_active.is_some_and(|focus| focus == (socket, addr));
            return Some((socket, addr, is_focus, true));
        }
        None
    }
}

/// 借用 socket 注册同一个 waker，取消即解除所有读操作，无需后台任务或 Arc 回收。
async fn receive(
    sockets: &[UdpSocket],
    cursor: usize,
    bytes: &mut [u8],
) -> io::Result<(Path, usize)> {
    poll_fn(|cx| {
        for offset in 0..sockets.len() {
            let index = (cursor + offset) % sockets.len();
            let mut buffer = ReadBuf::new(bytes);
            match sockets[index].poll_recv_from(cx, &mut buffer) {
                Poll::Ready(result) => {
                    return Poll::Ready(result.map(|addr| ((index, addr), buffer.filled().len())));
                }
                Poll::Pending => (),
            }
        }
        Poll::Pending
    })
    .await
}

/// 统一入口：直接网络 socket 发送。
pub async fn execute_oob_punch(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
) -> Result<OobPunchSuccess, AppError> {
    type DirectHook = fn(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>;
    execute_oob_punch_internal::<DirectHook>(local_sockets, config, cancel, None).await
}

/// 可注入确定性发送钩子的入口：钩子参数为（套接字下标、本机源地址、报文、目标地址）。
/// 生产路径使用直接 socket，NAT 模拟器用它转发到网关状态机而不改变引擎调度与收包路径。
pub async fn execute_oob_punch_with_sender<F>(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
    send_hook: F,
) -> Result<OobPunchSuccess, AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    execute_oob_punch_internal(local_sockets, config, cancel, Some(send_hook)).await
}

async fn execute_oob_punch_internal<F>(
    mut local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
    send_hook: Option<F>,
) -> Result<OobPunchSuccess, AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    let ipv4_count = local_sockets
        .iter()
        .filter(|s| s.local_addr().is_ok_and(|a| a.is_ipv4()))
        .count();
    if local_sockets.is_empty()
        || local_sockets.len() > MAX_ENGINE_SOCKETS
        || ipv4_count > MAX_SOCKETS
        || config.remote_candidates.is_empty()
        || config.remote_candidates.len() > MAX_P2P_UPGRADE_CANDIDATES
        || config.local_id.is_empty()
        || config.remote_id.is_empty()
        || config.local_id == config.remote_id
        || config.local_cert_sha256 == [0; 32]
        || config.remote_cert_sha256 == [0; 32]
        || config.max_packets_per_sec == 0
        || config.remote_candidates.iter().any(|addr| {
            addr.port() == 0
                || addr.ip().is_unspecified()
                || addr.ip().is_multicast()
                || addr.ip() == IpAddr::V4(Ipv4Addr::BROADCAST)
        })
    {
        return Err(AppError::InvalidState("无效的打洞身份、候选或预算".into()));
    }
    if let Some(plan) = &config.plan
        && let Err(reason) = plan.validate()
    {
        return Err(AppError::InvalidState(format!("无效打洞计划：{reason}")));
    }
    let (path, rtt) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled("带外打洞".into())),
        result = drive(&local_sockets, &config, send_hook) => result?,
    };
    let socket = local_sockets
        .swap_remove(path.0)
        .into_std()
        .map_err(transport)?;
    drop(local_sockets);
    Ok(OobPunchSuccess {
        local_addr: socket.local_addr().map_err(transport)?,
        remote_addr: path.1,
        mode: config.mode,
        rtt,
        socket,
    })
}

/// 按统一墙钟截止时间驱动探测与 nomination grace 两阶段：
/// - 15% 速率预留控制通道给 Pong/挑战/提名，探测节拍使用 `MissedTickBehavior::Skip` 单调时钟；
/// - 到达 `probe_deadline` 后停止新探测，但仍允许在 `overall_deadline` 内完成已激活的 nomination grace；
/// - 迟到 nomination 绝不能把轮次顺延超过 `overall_deadline`。
async fn drive<F>(
    sockets: &[UdpSocket],
    config: &OobPunchConfig,
    mut send_hook: Option<F>,
) -> Result<(Path, Duration), AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    let key = derive_punch_key(
        config.session_nonce,
        &config.local_id,
        &config.remote_id,
        &config.local_cert_sha256,
        &config.remote_cert_sha256,
    );
    let socket_is_ipv6: Vec<bool> = sockets
        .iter()
        .map(|socket| socket.local_addr().map(|addr| addr.is_ipv6()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(transport)?;
    let socket_addrs: Vec<SocketAddr> = sockets
        .iter()
        .map(|socket| socket.local_addr().map_err(transport))
        .collect::<Result<_, _>>()?;
    let mut schedule = PunchSchedule::new(config, &socket_is_ipv6);
    if schedule.sequence().is_empty() {
        return Err(AppError::InvalidState("候选与绑定地址族不匹配".into()));
    }
    let initiator = config.local_id < config.remote_id;
    let total_rate = if let Some(plan) = &config.effective_plan_v3 {
        config
            .max_packets_per_sec
            .min(u32::from(plan.max_packets_per_sec))
            .clamp(1, MAX_RATE)
    } else if let Some(plan) = &config.plan {
        config
            .max_packets_per_sec
            .min(u32::from(plan.max_packets_per_sec))
            .clamp(1, MAX_RATE)
    } else {
        config.max_packets_per_sec.clamp(1, MAX_RATE)
    };
    let raw_interval = Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(total_rate)));
    let fallback_grace = config
        .nomination_grace
        .unwrap_or_else(|| nomination_grace(raw_interval));
    let timing = if let Some(plan) = &config.effective_plan_v3 {
        // V3 模式下按双方确定性协商的 effective plan 计算 15% 控制通道、估算起喷偏移与统一截止时间。
        let role_initiator = match config.role {
            Some(role) => role == plan.initiator_role,
            None => initiator,
        };
        compute_timing_budget_from_effective_v3(plan, role_initiator, config.signaling_skew)
    } else {
        let probe_dur = config.probe_duration.unwrap_or(config.timeout);
        let difficult_sockets = sockets
            .iter()
            .zip(&socket_is_ipv6)
            .filter(|(_, v6)| !**v6)
            .count()
            .max(1);
        let stable_guesses = config
            .plan
            .as_ref()
            .map(|p| usize::from(p.stable_guess_count))
            .unwrap_or(0);
        // 仅当调用方显式配置 `probe_duration` 或使用 V3 plan 时，grace 独立叠加在 `probe_duration` 之后；
        // 旧版单 `timeout` 配置仍确保 `overall_deadline` 至少覆盖 `timeout` 并在其尾部留出 grace。
        let effective_grace = if config.probe_duration.is_some() {
            fallback_grace
        } else {
            config
                .nomination_grace
                .unwrap_or_else(|| fallback_grace.min(config.timeout / 3))
        };
        let effective_probe = if config.probe_duration.is_some() {
            probe_dur
        } else {
            probe_dur
                .saturating_sub(effective_grace)
                .max(Duration::from_millis(50))
        };
        compute_timing_budget(
            difficult_sockets,
            stable_guesses,
            total_rate,
            effective_probe,
            effective_grace,
            config.signaling_skew,
            false,
        )
    };
    // 总节拍始终受调用方和协商计划中较小的 PPS 限制。
    let interval = raw_interval;
    let data_rate = data_rate_pps(total_rate);
    let data_interval = Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(data_rate)));
    let nomination_window = timing.nomination_grace;
    let start = Instant::now();
    let spray_start = start + timing.stable_start_delay;
    let probe_deadline = start + timing.probe_duration;
    let overall_deadline = start + timing.overall_duration;
    let mut ticker = create_monotonic_ticker(interval);
    // 独立截止时间保留小数节拍；滑动窗口覆盖控制与数据的全部发送。
    let mut next_total_send = start;
    let mut next_data_send = start;
    let mut recent_sends = VecDeque::new();
    let window_len = schedule.prediction_window();
    let mut window_sent = 0usize;
    let mut attempt = Attempt::new(initiator);
    let mut retired = vec![false; sockets.len()];
    let mut warmed = vec![false; sockets.len()];
    let mut receive_cursor = 0;
    let mut seq = 0u16;
    let mut just_replied = false;
    let mut buffer = [0; PACKET_LEN + 1];

    loop {
        let now = Instant::now();
        if let Some((path, until)) = attempt.winner
            && (now >= until || now >= overall_deadline)
        {
            let rtt = attempt
                .paths
                .get(&path)
                .map(|evidence| evidence.rtt)
                .unwrap_or_default();
            return Ok((path, rtt));
        }
        if now >= overall_deadline {
            return Err(AppError::Timeout("带外打洞".into()));
        }
        // 已过主动探测截止时间但尚无 winner 时仍继续收包等待在途响应直至 overall_deadline。
        attempt.expire_focus(now);

        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(overall_deadline) => continue,
            _ = async {
                if next_total_send > Instant::now() {
                    tokio::select! {
                        _ = ticker.tick() => {},
                        _ = tokio::time::sleep_until(next_total_send) => {},
                    }
                }
            } => {
                let now = Instant::now();
                if now < next_total_send {
                    continue;
                }
                while recent_sends.front().is_some_and(|sent| now.duration_since(*sent) >= Duration::from_secs(1)) {
                    recent_sends.pop_front();
                }
                if recent_sends.len() >= total_rate as usize {
                    next_total_send = recent_sends[0] + Duration::from_secs(1);
                    continue;
                }
                let window_open = window_sent < window_len;
                let has_nominated_or_grace_reply = attempt.winner.is_some()
                    || attempt.replies.iter().any(|(_, number)| number & NOMINATED != 0);
                // 修复 just_replied 抑制提名重传：提名 Pong 或 grace 期内的回复永不被 just_replied 截断。
                let can_reply_now = !just_replied || has_nominated_or_grace_reply;
                let reply = if can_reply_now {
                    attempt.pop_routable_reply(&schedule, window_open)
                } else {
                    None
                };
                if let Some((path, number, reply_socket)) = reply {
                    let packet = encode_punch_packet(PunchKind::Pong, number, config.session_nonce, &key);
                    let result = send_with(sockets, &mut send_hook, &socket_addrs, reply_socket, &packet, path.1).await;
                    let sent_at = Instant::now();
                    recent_sends.push_back(sent_at);
                    next_total_send = advance_pacing_deadline(next_total_send, interval, sent_at);
                    just_replied = true;
                    match result {
                        Ok(_) => {
                            let leader = attempt.leader;
                            let mut nominated_answer = false;
                            let mut routable_now = false;
                            // 关键修复：从辅助套接字发送回复时绝不污染原主套接字证据！
                            if reply_socket == path.0 {
                                if let Some(ev) = attempt.paths.get_mut(&path) {
                                    ev.replied = true;
                                    if number & NOMINATED != 0 {
                                        ev.nomination_replied = true;
                                        ev.nomination_replies = ev.nomination_replies.saturating_add(1);
                                        nominated_answer = true;
                                        routable_now = ev.routable;
                                    }
                                }
                            } else {
                                let aux_path = (reply_socket, path.1);
                                let known = is_known_remote(path.1, config);
                                if !attempt.paths.contains_key(&aux_path) {
                                    attempt.insert_path(aux_path, known, !known, now);
                                }
                                if let Some(ev) = attempt.paths.get_mut(&aux_path) {
                                    ev.replied = true;
                                    if number & NOMINATED != 0 {
                                        ev.nomination_replied = true;
                                        ev.nomination_replies = ev.nomination_replies.saturating_add(1);
                                    }
                                }
                            }
                            if nominated_answer && !leader && routable_now {
                                // 失败方不再“发完一个未确认 Pong 就离场”，但顺延上限严格锁死在 overall_deadline。
                                let until = (now + nomination_window).min(overall_deadline);
                                attempt.winner = Some(match attempt.winner {
                                    Some((existing, deadline)) if existing == path => {
                                        (path, deadline.max(until))
                                    }
                                    other => other.unwrap_or((path, until)),
                                });
                            }
                        }
                        Err(err) if transient_send_error(&err) => (),
                        Err(err) => return Err(transport(err)),
                    }
                    continue;
                }
                if attempt.winner.is_some() || now >= probe_deadline || now < spray_start {
                    // 已提名、过探测截止或等待起喷时保持收包活跃。
                    next_total_send = now + interval;
                    just_replied = false;
                    continue;
                }
                if now < next_data_send {
                    // 下一次数据截止独立于总节拍，不丢失小数间隔。
                    next_total_send = next_data_send;
                    just_replied = false;
                    continue;
                }
                let Some((socket_index, target, focus_probe, from_schedule)) =
                    attempt.next_probe_path(&mut schedule, &retired, now)
                else {
                    next_total_send = now + interval;
                    just_replied = false;
                    continue;
                };
                // 序号保护：预测套接字只允许向计划内预测步骤发送，其余全部改走地址族匹配的备用套接字。
                let Some(socket_index) = schedule.route_off_prediction(
                    socket_index,
                    target,
                    window_sent < window_len,
                ) else {
                    next_total_send = now + interval;
                    just_replied = false;
                    continue;
                };
                if from_schedule && window_sent < window_len {
                    window_sent += 1;
                }
                seq = seq.wrapping_add(1) & !(NOMINATED | FOLLOWER);
                let direction = if attempt.leader { 0 } else { FOLLOWER };
                let nomination = if attempt.leader && focus_probe { NOMINATED } else { 0 };
                let packet = encode_punch_packet(
                    PunchKind::Ping,
                    seq | direction | nomination,
                    config.session_nonce,
                    &key,
                );
                let socket = &sockets[socket_index];
                let mut prewarm_original = None;
                if config.enable_low_ttl_prewarm
                    && !warmed[socket_index]
                    && let Some(original) = try_get_unicast_ttl(socket)
                {
                    warmed[socket_index] = true;
                    if try_set_low_ttl(socket, 3) {
                        prewarm_original = Some(original);
                    }
                }
                let result = send_with(
                    sockets,
                    &mut send_hook,
                    &socket_addrs,
                    socket_index,
                    &packet,
                    target,
                )
                .await;
                if let Some(original) = prewarm_original
                    && !restore_unicast_ttl(socket, original)
                {
                    tracing::warn!(
                        socket = socket_index,
                        "低 TTL 预热后恢复原始跳数失败，弃用该套接字"
                    );
                    retired[socket_index] = true;
                }
                just_replied = false;
                let sent_at = Instant::now();
                recent_sends.push_back(sent_at);
                next_total_send = advance_pacing_deadline(next_total_send, interval, sent_at);
                next_data_send = advance_pacing_deadline(next_data_send, data_interval, sent_at);
                match result {
                    Ok(_) => {
                        attempt.pending.retain(|_, pending| {
                            sent_at.saturating_duration_since(pending.sent) <= Duration::from_secs(3)
                        });
                        attempt.pending.insert(
                            (socket_index, seq | direction | nomination),
                            Pending {
                                sent: sent_at,
                                target,
                            },
                        );
                    }
                    Err(err) if transient_send_error(&err) => (),
                    Err(err) => return Err(transport(err)),
                }
            }
            result = receive(sockets, receive_cursor, &mut buffer) => {
                let (path, size) = match result {
                    Ok(value) => value,
                    Err(err) if is_transient_udp_recv_error(&err) || err.raw_os_error() == Some(10040) => continue,
                    Err(err) => return Err(transport(err)),
                };
                receive_cursor = (path.0 + 1) % sockets.len();
                // 关键顺序：先验证 MAC/轮次，再把来源作为 peer-reflexive 候选，绝不先按 IP 白名单丢弃。
                let Some(packet) = decode_punch_packet(&buffer[..size], config.session_nonce, &key) else {
                    continue;
                };
                let now = Instant::now();
                match packet.kind {
                    PunchKind::Ping => {
                        if (packet.seq & FOLLOWER != 0) != attempt.leader {
                            continue;
                        }
                        if !attempt.paths.contains_key(&path) {
                            let known = is_known_remote(path.1, config);
                            attempt.insert_path(path, known, !known, now);
                        }
                        if let Some(ev) = attempt.paths.get_mut(&path) {
                            ev.saw_ping = true;
                            if packet.seq & NOMINATED != 0 {
                                ev.peer_nominated = true;
                                if !attempt.leader {
                                    attempt.focus = Some((path, now + TENTATIVE_DEADLINE));
                                }
                            }
                        }
                        attempt.queue_reply(path, packet.seq);
                    }
                    PunchKind::Pong => {
                        let Some(pending) = attempt.pending.remove(&(path.0, packet.seq)) else {
                            continue;
                        };
                        let known = is_known_remote(path.1, config);
                        if !attempt.paths.contains_key(&path) {
                            attempt.insert_path(path, false, !known, now);
                        }
                        if !attempt.paths.contains_key(&path) {
                            // 上限已满且无可淘汰项时仍视作一次性 RTT 响应，不建立可提名候选。
                            continue;
                        }
                        let rtt = now.saturating_duration_since(pending.sent);
                        let nominated_pong = packet.seq & NOMINATED != 0;
                        // 只有直发候选或发往该新来源的挑战收到应答才具备可返回性；跨 IP Pong 本身不越过挑战。
                        let validated = known || pending.target == path.1;
                        if !validated {
                            continue;
                        }
                        let mut follower_winner = false;
                        if let Some(ev) = attempt.paths.get_mut(&path) {
                            ev.routable = true;
                            ev.challenge_validated = true;
                            ev.samples = ev.samples.saturating_add(1);
                            ev.rtt = rtt;
                            if !attempt.leader
                                && ev.peer_nominated
                                && ev.nomination_replied
                                && attempt.winner.is_none()
                            {
                                follower_winner = true;
                            }
                        }
                        if attempt.leader {
                            if nominated_pong && attempt.winner.is_none() {
                                attempt.winner = Some((path, (now + GRACE).min(overall_deadline)));
                            } else if !nominated_pong && attempt.winner.is_none() {
                                let should_focus = match attempt.focus {
                                    None => true,
                                    Some((focus, deadline)) => focus != path && now >= deadline,
                                };
                                if should_focus {
                                    attempt.focus = Some((path, now + TENTATIVE_DEADLINE));
                                }
                            }
                        } else if follower_winner && attempt.winner.is_none() {
                            attempt.winner = Some((path, (now + nomination_window).min(overall_deadline)));
                        }
                        let _ = pending.target;
                    }
                }
            }
        }
    }
}

/// 最多保留一个间隔的迟到信用，兼容粗粒度定时器且避免长时间停顿后的突发。
fn advance_pacing_deadline(deadline: Instant, interval: Duration, now: Instant) -> Instant {
    (deadline + interval).max(now.checked_sub(interval).unwrap_or(now))
}

fn transient_send_error(err: &io::Error) -> bool {
    is_transient_udp_recv_error(err)
        || matches!(
            err.kind(),
            io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
        )
}

/// 统一直接发送与测试钩子发送；钩子存在时仍按真实套接字源地址记账。
async fn send_with<F>(
    sockets: &[UdpSocket],
    send_hook: &mut Option<F>,
    socket_addrs: &[SocketAddr],
    socket_index: usize,
    bytes: &[u8],
    target: SocketAddr,
) -> io::Result<usize>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    if let Some(hook) = send_hook.as_mut() {
        hook(socket_index, socket_addrs[socket_index], bytes, target)
    } else {
        sockets[socket_index].send_to(bytes, target).await
    }
}
