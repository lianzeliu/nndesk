//! 每轮协商独占临时证书、探测端口与信令收件箱。
//! Traversal V2 在双方提交实际打洞套接字的新鲜 NAT 观测后才提交计划，旧协议保留 Offer/Answer 兼容。
//! @author kongweiguang

use crate::{
    control_plane::{CONTROL_STREAM_PRIORITY, STREAM_TAG_CONTROL},
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::RoundPermit,
    oob_punch_engine::{OobPunchConfig, bind_punch_sockets, execute_oob_punch},
    oob_quic_sidecar::{
        DirectQuicSidecar, EphemeralSidecarIdentity, generate_ephemeral_sidecar_identity,
        sidecar_transport_config,
    },
    stun::{
        ObserveSocketV3Options, StunEgressBehavior, StunPortAllocationV3, StunReachability,
        StunTopologyProbe, StunV3Evidence, observe_socket_v3, probe_preferred_routes,
    },
    traversal_resources::{RoundDescriptorGuard, TraversalResourceBudget},
};
use nndesk_application::AppError;
use nndesk_domain::{
    EffectiveTraversalPlanV3, EgressBehavior, EgressNatProfile, MAX_V3_EGRESS_PROFILES, NatProfile,
    NatProfileV3, PlanV3Input, PortAllocation, PortAllocationV3, PunchRole, Reachability,
    TraversalPlan, TraversalResourceLimit, TraversalStrategy, derive_effective_plan_v3,
    plan_traversal, plan_traversal_v3, predicted_ports_for_peer,
};
use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, FEAT_TRAVERSAL_V2, FEAT_TRAVERSAL_V3,
    P2pUpgradeMessage as Signal, PunchMode,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc};

pub(crate) struct RoundContext {
    pub local: String,
    pub remote: String,
    pub endpoint: Arc<std::sync::RwLock<crate::endpoint::ActiveEndpointState>>,
    pub remote_nat: std::sync::Mutex<(nndesk_domain::NatTopologyKind, Option<i32>)>,
    pub loopback: bool,
}

/// V3 单轮结构化遥测记录：供升级状态机持久化查询与结构化日志输出。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct V3RoundTelemetry {
    pub session_nonce: u64,
    pub protocol_version: &'static str,
    pub strategy: Option<TraversalStrategy>,
    pub attempt_tier: u8,
    pub initiator_reserved_sockets: u16,
    pub responder_actual_sockets: u16,
    pub effective_sockets: u16,
    pub downgraded: bool,
    pub downgrade_reason: Option<String>,
    pub duration_ms: u64,
    pub outcome: &'static str,
}

/// 一轮升级请求的协商元数据，集中传递轮次、失败档位、对端能力、受邀消息与事务许可。
pub(crate) struct EstablishParams {
    pub id: u64,
    pub failures: usize,
    pub remote_features: u64,
    pub offer: Option<Signal>,
    pub resource_limit: TraversalResourceLimit,
    pub round_permit: Option<RoundPermit>,
}

struct RoundEnvironment {
    ips: Vec<IpAddr>,
    excluded: std::collections::HashSet<IpAddr>,
    stun: Vec<SocketAddr>,
    rfc5780_sites: Vec<[SocketAddr; 2]>,
    ipv6_stun_targets: Vec<SocketAddr>,
    cached: StunTopologyProbe,
}

struct ObservedSocket {
    probe: StunTopologyProbe,
    profile: NatProfile,
    profile_v3: NatProfileV3,
    v2_candidates: Vec<String>,
    v3_candidates: Vec<String>,
    legacy_candidates: Vec<String>,
    ipv6_socket: Option<UdpSocket>,
}

/// 将传输层 `StunV3Evidence` 零损投影为领域层 `NatProfileV3`（保持 1:1 字段与判别值语义）。
pub(crate) fn stun_v3_evidence_to_nat_profile_v3(evidence: &StunV3Evidence) -> NatProfileV3 {
    let egress_behavior = match evidence.egress_behavior {
        StunEgressBehavior::Unknown => EgressBehavior::Unknown,
        StunEgressBehavior::SingleObserved => EgressBehavior::SingleObserved,
        StunEgressBehavior::MultipleObserved => EgressBehavior::MultipleObserved,
        StunEgressBehavior::DestinationDependent => EgressBehavior::DestinationDependent,
        StunEgressBehavior::TimeVarying => EgressBehavior::TimeVarying,
    };
    let map_reach = |r: StunReachability| match r {
        StunReachability::Unknown => Reachability::Unknown,
        StunReachability::Confirmed => Reachability::Confirmed,
        StunReachability::Unavailable => Reachability::Unavailable,
    };
    let egresses: Vec<EgressNatProfile> = evidence
        .egresses
        .iter()
        .take(MAX_V3_EGRESS_PROFILES)
        .map(|e| {
            let allocation = match e.allocation {
                StunPortAllocationV3::Unknown => PortAllocationV3::Unknown,
                StunPortAllocationV3::Preserved => PortAllocationV3::Preserved,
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
                StunPortAllocationV3::Randomized => PortAllocationV3::Randomized,
            };
            EgressNatProfile {
                public_ip: e.public_ip,
                mapping: e.mapping,
                allocation,
                latest_port: e.latest_port,
                sample_count: e.sample_count,
                confidence: e.confidence,
            }
        })
        .collect();
    let preferred_egress = evidence
        .preferred_egress
        .filter(|&idx| usize::from(idx) < egresses.len());
    NatProfileV3 {
        generation: evidence.generation,
        global_mapping: evidence.global_mapping,
        filtering: evidence.filtering,
        egress_behavior,
        preferred_egress,
        egresses,
        ipv4_udp: map_reach(evidence.ipv4_udp),
        ipv6_udp: map_reach(evidence.ipv6_udp),
        confidence: evidence.confidence,
    }
}

/// 生成 V3 直接候选列表：严格禁止在 `!port_preserved` 时伪造投机性的 `(public_ip, local_port)` 候选。
fn build_v3_direct_candidates(
    probe: &StunTopologyProbe,
    local_ips: &[IpAddr],
    excluded: &std::collections::HashSet<IpAddr>,
    local_port: u16,
    loopback: bool,
) -> Vec<String> {
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for obs in &probe.observations {
        if !addrs.contains(&obs.mapped_addr) && !obs.mapped_addr.ip().is_unspecified() {
            addrs.push(obs.mapped_addr);
        }
    }
    for sample in &probe.samples {
        if !addrs.contains(&sample.mapped_addr) && !sample.mapped_addr.ip().is_unspecified() {
            addrs.push(sample.mapped_addr);
        }
    }
    if let Some(external) = probe.external_addr
        && !addrs.contains(&external)
        && !external.ip().is_unspecified()
    {
        addrs.push(external);
    }
    if loopback {
        addrs.push(SocketAddr::from(([127, 0, 0, 1], local_port)));
    }
    // 仅允许加入本机物理网卡 IPv4（LAN / 私网 / 测试环回）及端口保持场景下的公网 IP。
    for ip in local_ips {
        if ip.is_ipv4() && (!ip.is_loopback() || loopback) && !excluded.contains(ip) {
            let is_global = matches!(
                crate::stats::classify_ip_address_scope(*ip),
                crate::stats::IpAddressScope::GlobalUnicast
            );
            if is_global && !probe.port_preserved {
                // 关键修复：端口未保持时绝不伪造投机性的 `(public_ip, oob_local_port)` 候选！
                continue;
            }
            let addr = SocketAddr::new(*ip, local_port);
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
    }
    addrs
        .into_iter()
        .filter(|a| !a.ip().is_unspecified() && a.port() != 0)
        .map(|a| a.to_string())
        .collect()
}

/// 只为实际绑定的 IPv6 地址预留位置，纯 IPv4 轮次仍可用满线缆预算。
fn append_ipv6(candidates: &mut Vec<String>, ips: &[IpAddr], port: u16) {
    let ipv6: Vec<_> = ips
        .iter()
        .filter(|ip| ip.is_ipv6())
        .map(|ip| SocketAddr::new(*ip, port).to_string())
        .collect();
    let limit = nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES;
    candidates.truncate(limit - ipv6.len().min(2));
    candidates.extend(ipv6);
    candidates.truncate(limit);
}

/// 始终通过原会话传递证书指纹与切换标记；若持有 `RoundPermit` 则在写锁内复核有效性。
pub(crate) async fn signal(mux: &SidecarMux, msg: Signal) -> Result<(), AppError> {
    mux.writer
        .write(ControlMessage::P2pUpgradeSignal(msg))
        .await
}

/// 携 `RoundPermit` 发送单轮信令（V3 握手与取消安全路径）。
pub(crate) async fn signal_with_permit(
    mux: &SidecarMux,
    msg: Signal,
    permit: Option<&RoundPermit>,
) -> Result<(), AppError> {
    match permit {
        Some(rp) => {
            mux.writer
                .write_with_permit(ControlMessage::P2pUpgradeSignal(msg), rp.clone())
                .await
        }
        None => signal(mux, msg).await,
    }
}

/// 所有阶段按随机轮号匹配，过期答复不能推动当前状态机。
pub(crate) fn nonce(msg: &Signal) -> u64 {
    match *msg {
        Signal::Offer { session_nonce, .. }
        | Signal::Answer { session_nonce, .. }
        | Signal::Ready { session_nonce }
        | Signal::DirectSwitchReady { session_nonce, .. }
        | Signal::Abort { session_nonce, .. }
        | Signal::ControlReceipt { session_nonce, .. }
        | Signal::ResumePrimary { session_nonce, .. }
        | Signal::TraversalV2Offer { session_nonce, .. }
        | Signal::TraversalV2Answer { session_nonce, .. }
        | Signal::TraversalV2Plan { session_nonce, .. }
        | Signal::TraversalV2Ready { session_nonce }
        | Signal::TraversalV3Offer { session_nonce, .. }
        | Signal::TraversalV3Answer { session_nonce, .. }
        | Signal::TraversalV3Plan { session_nonce, .. }
        | Signal::TraversalV3Ready { session_nonce, .. } => session_nonce,
    }
}

/// 单阶段有界等待，同轮 Abort 立即解除占用。
pub(crate) async fn receive(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<Signal, AppError> {
    tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(msg) = rx.recv().await {
            if nonce(&msg) == id {
                return match msg {
                    Signal::Abort { reason, .. } => Err(AppError::Transport(reason)),
                    other => Ok(other),
                };
            }
        }
        Err(AppError::Cancelled("信令泵已关闭".into()))
    })
    .await
    .map_err(|_| AppError::Timeout("等待升级信令".into()))?
}

fn strategy_to_mode(strategy: TraversalStrategy) -> PunchMode {
    match strategy {
        TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
            PunchMode::ConeDirect
        }
        TraversalStrategy::PredictableStride | TraversalStrategy::DualPredictable => {
            PunchMode::LinearStride
        }
        TraversalStrategy::AsymmetricBirthday => PunchMode::BirthdaySpray,
    }
}

/// 计算本轮额外绑定的打洞套接字数量（不含首个主套接字），不再限制 127，按桌面 160 / 移动 64 上限扩容。
pub(crate) fn desired_extra_sockets(plan: Option<&TraversalPlan>, role: PunchRole) -> usize {
    let Some(plan) = plan else {
        return 0;
    };
    let difficult_extra = if role == PunchRole::Difficult
        && matches!(
            plan.strategy,
            TraversalStrategy::AsymmetricBirthday | TraversalStrategy::PredictableStride
        ) {
        usize::from(plan.difficult_socket_count).saturating_sub(1)
    } else {
        0
    };
    let prediction_aux = usize::from(matches!(plan.strategy, TraversalStrategy::DualPredictable));
    difficult_extra + prediction_aux
}

impl RoundContext {
    /// 端点缓存、中继端口与 RFC 5780 站点来自同一代配置，网卡枚举与异步探测都在解锁后执行。
    fn environment(&self) -> RoundEnvironment {
        let (endpoint, stun, resolved_sites, cached) = {
            let state = self.endpoint.read().unwrap();
            (
                state.endpoint.clone(),
                state.relay_hint.stun_addrs.clone(),
                state.relay_hint.resolved_stun_sites.clone(),
                state.stun.snapshot(),
            )
        };
        let mut rfc5780_sites = Vec::new();
        let mut ipv6_stun_targets = Vec::new();
        for site in resolved_sites {
            if site.is_ipv6 {
                for addr in &site.addrs {
                    if addr.is_ipv6() && !ipv6_stun_targets.contains(addr) {
                        ipv6_stun_targets.push(*addr);
                    }
                }
            } else if site.supports_rfc5780 && site.addrs.len() >= 2 {
                rfc5780_sites.push([site.addrs[0], site.addrs[1]]);
            }
        }
        let excluded = crate::net_env::detect_local_tun_ips();
        let ips = crate::net_env::sanitize_direct_socket_addrs_excluding(
            endpoint.addr().ip_addrs().copied(),
            &excluded,
        )
        .into_iter()
        .map(|addr| addr.ip())
        .collect();
        RoundEnvironment {
            ips,
            excluded,
            stun,
            rfc5780_sites,
            ipv6_stun_targets,
            cached,
        }
    }

    /// 在同一个实际打洞套接字上执行新鲜 V3/V2 STUN 观测，保留 RFC 5780 过滤证据与真实 IPv6 可达性。
    async fn observe(
        &self,
        socket: &UdpSocket,
        env: &RoundEnvironment,
        use_v3: bool,
    ) -> Result<ObservedSocket, AppError> {
        let (probe, mut profile_v3) = if self.loopback {
            let p = StunTopologyProbe::default();
            let v3 = NatProfileV3 {
                generation: 1,
                ipv4_udp: Reachability::Confirmed,
                ipv6_udp: Reachability::Unknown,
                ..Default::default()
            };
            (p, v3)
        } else if use_v3 {
            let options = ObserveSocketV3Options {
                generation: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs().max(1))
                    .unwrap_or(1),
                extra_stun_addrs: env.stun.clone(),
                rfc5780_sites: env.rfc5780_sites.clone(),
                ipv6_stun_targets: env.ipv6_stun_targets.clone(),
                enable_stride_probe: true,
                overall_budget: None,
            };
            let obs = observe_socket_v3(socket, &options).await;
            let v3 = stun_v3_evidence_to_nat_profile_v3(&obs.evidence);
            (obs.probe, v3)
        } else {
            let p = probe_preferred_routes(socket, &env.stun).await;
            let v3 = stun_v3_evidence_to_nat_profile_v3(&p.v3_evidence);
            (p, v3)
        };
        let port = socket
            .local_addr()
            .map_err(|err| AppError::Transport(err.to_string()))?
            .port();
        let mut profile = probe.to_nat_profile();
        let mut v2_addrs: Vec<SocketAddr> = Vec::new();
        for obs in &probe.observations {
            if !v2_addrs.contains(&obs.mapped_addr) {
                v2_addrs.push(obs.mapped_addr);
            }
        }
        if let Some(external) = probe.external_addr
            && !v2_addrs.contains(&external)
        {
            v2_addrs.push(external);
        }
        if self.loopback {
            v2_addrs.push(SocketAddr::from(([127, 0, 0, 1], port)));
        }
        for ip in &env.ips {
            if ip.is_ipv4() && (!ip.is_loopback() || self.loopback) && !env.excluded.contains(ip) {
                let addr = SocketAddr::new(*ip, port);
                if !v2_addrs.contains(&addr) {
                    v2_addrs.push(addr);
                }
            }
        }

        let mut legacy_addrs = probe.initial_candidate_addrs();
        legacy_addrs.extend(v2_addrs.iter().copied());
        if probe.topology == crate::stun::StunNatTopology::Unknown {
            // 旧协议兼容：仅用于 V1 候选提示，不把缓存映射写入新 V2/V3 档案候选。
            legacy_addrs.extend(
                env.cached
                    .predicted_external_addrs()
                    .into_iter()
                    .filter(|addr| !addr.ip().is_unspecified()),
            );
        }

        let mut ipv6_socket = None;
        let has_ipv6 = !self.loopback && env.ips.iter().any(IpAddr::is_ipv6);
        let mut v2_candidates: Vec<String> = v2_addrs
            .into_iter()
            .filter(|addr| !addr.ip().is_unspecified())
            .map(|addr| addr.to_string())
            .collect();
        let mut v3_candidates =
            build_v3_direct_candidates(&probe, &env.ips, &env.excluded, port, self.loopback);
        let mut legacy_candidates: Vec<String> = legacy_addrs
            .into_iter()
            .filter(|addr| !addr.ip().is_unspecified())
            .map(|addr| addr.to_string())
            .collect();
        if has_ipv6 {
            match bind_punch_sockets(PunchMode::ConeDirect, 1, true).await {
                Ok(mut v6) => {
                    let v6_socket = v6.remove(0);
                    let v6_port = v6_socket
                        .local_addr()
                        .map_err(|err| AppError::Transport(err.to_string()))?
                        .port();
                    append_ipv6(&mut v2_candidates, &env.ips, v6_port);
                    append_ipv6(&mut v3_candidates, &env.ips, v6_port);
                    append_ipv6(&mut legacy_candidates, &env.ips, v6_port);
                    profile.ipv6_udp_reachable = true;
                    // V3 严格不因 bind([::]:0) 成功就标 Confirmed；保持 observe_socket_v3 真实结果。
                    let _ = &mut profile_v3.ipv6_udp;
                    ipv6_socket = Some(v6_socket);
                }
                Err(err) => tracing::debug!(%err, "IPv6 候选不可用，沿用本轮 IPv4 映射"),
            }
        }
        v2_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        v3_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        legacy_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        Ok(ObservedSocket {
            probe,
            profile,
            profile_v3,
            v2_candidates,
            v3_candidates,
            legacy_candidates,
            ipv6_socket,
        })
    }

    /// 按计划角色组成套接字集合：稳定端仅保留单 IPv4 套接字，困难端按预算扩容（Desktop 160 / Mobile 64）。
    async fn allocate_sockets(
        &self,
        primary: UdpSocket,
        ipv6: Option<UdpSocket>,
        plan: Option<&TraversalPlan>,
        role: PunchRole,
        legacy_mode: Option<PunchMode>,
        resource_limit: TraversalResourceLimit,
    ) -> Result<(Vec<UdpSocket>, usize, Option<RoundDescriptorGuard>), AppError> {
        let _ = legacy_mode;
        let desired_extra = desired_extra_sockets(plan, role);
        let desired_ipv4_total = 1usize
            .saturating_add(desired_extra)
            .min(usize::from(resource_limit.max_sockets));
        let need_aux = plan.is_some_and(|p| p.strategy == TraversalStrategy::DualPredictable);
        let budget = TraversalResourceBudget::for_profile(
            crate::traversal_resources::TraversalResourceProfile::Custom(resource_limit),
        );
        let allocated = budget
            .allocate_round_sockets(
                primary,
                desired_ipv4_total,
                need_aux,
                ipv6,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let (sockets, actual_ipv4, guard) = allocated.into_parts();
        Ok((sockets, actual_ipv4, Some(guard)))
    }

    /// 证书指纹仅来自已认证主流，QUIC 接管同一个胜出的 UDP 端口。
    /// 返回 `(sidecar, send, recv, telemetry)`，供升级状态机记录结构化 V3 遥测。
    pub(crate) async fn establish(
        &self,
        mux: &SidecarMux,
        rx: &mut mpsc::Receiver<Signal>,
        params: EstablishParams,
        handshaking: impl FnOnce(),
    ) -> Result<
        (
            Arc<DirectQuicSidecar>,
            noq::SendStream,
            noq::RecvStream,
            V3RoundTelemetry,
        ),
        AppError,
    > {
        let round_start = tokio::time::Instant::now();
        let EstablishParams {
            id,
            failures,
            remote_features,
            offer,
            resource_limit,
            round_permit,
        } = params;
        let initiator = offer.is_none();
        let peer_v3 =
            remote_features & FEAT_TRAVERSAL_V3 != 0 && remote_features & FEAT_OOB_P2P_UPGRADE != 0;
        let peer_v2 =
            remote_features & FEAT_TRAVERSAL_V2 != 0 && remote_features & FEAT_OOB_P2P_UPGRADE != 0;
        let use_v3 = match &offer {
            Some(Signal::TraversalV3Offer { .. }) => true,
            Some(_) => false,
            None => peer_v3,
        };
        let use_v2 = !use_v3
            && match &offer {
                Some(Signal::TraversalV2Offer { .. }) => true,
                Some(_) => false,
                None => peer_v2,
            };

        let env = self.environment();
        let primary = bind_punch_sockets(PunchMode::ConeDirect, 1, false)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Transport("无法绑定 IPv4 打洞套接字".into()))?;
        let mut observed = self.observe(&primary, &env, use_v3).await?;
        let identity = generate_ephemeral_sidecar_identity()?;
        let cancel_token = mux.cancel.child_token();

        if use_v3 {
            let attempt_tier = failures.min(u8::MAX as usize) as u8;
            let local_limit = resource_limit.clamped_to_protocol_max();
            let mut telemetry = V3RoundTelemetry {
                session_nonce: id,
                protocol_version: "v3",
                attempt_tier,
                ..Default::default()
            };
            let v3_budget = TraversalResourceBudget::for_profile(
                crate::traversal_resources::TraversalResourceProfile::Custom(local_limit),
            );
            let result = if initiator {
                signal_with_permit(
                    mux,
                    Signal::TraversalV3Offer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile_v3.clone(),
                        resource_limit: local_limit,
                        direct_candidates: observed.v3_candidates.clone(),
                    },
                    round_permit.as_ref(),
                )
                .await?;
                let answer = receive(rx, id).await?;
                let Signal::TraversalV3Answer {
                    cert_sha256: pin,
                    profile: remote_profile,
                    resource_limit: remote_limit,
                    direct_candidates,
                    ..
                } = answer
                else {
                    return Err(AppError::InvalidState("升级 V3 应答阶段不匹配".into()));
                };
                remote_profile.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 档案无效：{reason}"))
                })?;
                remote_limit.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 资源上限无效：{reason}"))
                })?;

                let mut plan = plan_traversal_v3(PlanV3Input {
                    initiator: &observed.profile_v3,
                    responder: &remote_profile,
                    initiator_limit: local_limit,
                    responder_limit: remote_limit,
                    attempt_tier,
                });
                // 发起方在发送 Plan 前按计划实际预留自身 IPv4 打洞池，将真实预留数写入 `initiator_reserved_sockets`。
                let desired_init = usize::from(plan.initiator_reserved_sockets);
                let need_aux = plan.strategy == TraversalStrategy::DualPredictable;
                let (sockets, actual_init, descriptor_guard) = v3_budget
                    .allocate_round_sockets(
                        primary,
                        desired_init,
                        need_aux,
                        observed.ipv6_socket.take(),
                        &cancel_token,
                    )
                    .await
                    .into_parts();
                plan.initiator_reserved_sockets =
                    actual_init.clamp(1, usize::from(nndesk_domain::MAX_V3_SOCKETS)) as u16;
                plan.validate().map_err(|reason| {
                    AppError::InvalidState(format!("本端 V3 计划无效：{reason}"))
                })?;
                signal_with_permit(
                    mux,
                    Signal::TraversalV3Plan {
                        session_nonce: id,
                        plan: plan.clone(),
                    },
                    round_permit.as_ref(),
                )
                .await?;
                // 等待 Ready 期间若收到 Abort 立即返回，且套接字随 guard 退出零泄漏回收。
                let Signal::TraversalV3Ready {
                    actual_sockets: responder_actual_sockets,
                    ..
                } = receive(rx, id).await?
                else {
                    return Err(AppError::InvalidState("缺少 V3 就绪确认".into()));
                };
                let effective = derive_effective_plan_v3(&plan, responder_actual_sockets).map_err(
                    |reason| AppError::InvalidState(format!("V3 最终计划推导失败：{reason:?}")),
                )?;
                telemetry.strategy = Some(effective.strategy);
                telemetry.initiator_reserved_sockets = effective.initiator_sockets;
                telemetry.responder_actual_sockets = responder_actual_sockets;
                telemetry.effective_sockets = effective.sockets_for(true);
                telemetry.downgraded = effective.downgraded;
                if effective.downgraded {
                    telemetry.downgrade_reason = Some(format!(
                        "socket 不足降级 (init={}, resp={})",
                        effective.initiator_sockets, responder_actual_sockets
                    ));
                }
                let role = effective.role_for(true);
                let mode = strategy_to_mode(effective.strategy);
                let _guard = descriptor_guard;
                self.run_punch_v3(
                    mux,
                    id,
                    identity,
                    pin,
                    remote_profile,
                    direct_candidates,
                    effective,
                    role,
                    mode,
                    sockets,
                    true,
                    round_permit.as_ref(),
                    handshaking,
                )
                .await
            } else {
                let Some(Signal::TraversalV3Offer {
                    cert_sha256: pin,
                    profile: remote_profile,
                    resource_limit: remote_limit,
                    direct_candidates,
                    ..
                }) = offer
                else {
                    return Err(AppError::InvalidState("缺少 V3 发起观测".into()));
                };
                remote_profile.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 档案无效：{reason}"))
                })?;
                remote_limit.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 资源上限无效：{reason}"))
                })?;

                signal_with_permit(
                    mux,
                    Signal::TraversalV3Answer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile_v3.clone(),
                        resource_limit: local_limit,
                        direct_candidates: observed.v3_candidates.clone(),
                    },
                    round_permit.as_ref(),
                )
                .await?;
                let Signal::TraversalV3Plan { plan, .. } = receive(rx, id).await? else {
                    return Err(AppError::InvalidState("缺少 V3 计划".into()));
                };
                plan.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 计划无效：{reason}"))
                })?;
                // 校验策略及角色与双方实际观测的一致性（禁止静默不对称执行）。
                let expected = plan_traversal_v3(PlanV3Input {
                    initiator: &remote_profile,
                    responder: &observed.profile_v3,
                    initiator_limit: remote_limit,
                    responder_limit: local_limit,
                    attempt_tier: plan.attempt_tier,
                });
                if plan.strategy != expected.strategy
                    || plan.initiator_role != expected.initiator_role
                    || plan.responder_role != expected.responder_role
                {
                    return Err(AppError::InvalidState(
                        "对端 V3 计划与双方观测不匹配".into(),
                    ));
                }
                let desired_resp = usize::from(plan.requested_responder_sockets);
                let need_aux = plan.strategy == TraversalStrategy::DualPredictable;
                let (sockets, actual_resp, descriptor_guard) = v3_budget
                    .allocate_round_sockets(
                        primary,
                        desired_resp,
                        need_aux,
                        observed.ipv6_socket.take(),
                        &cancel_token,
                    )
                    .await
                    .into_parts();
                let actual_sockets =
                    actual_resp.clamp(1, usize::from(nndesk_domain::MAX_V3_SOCKETS)) as u16;
                let effective =
                    derive_effective_plan_v3(&plan, actual_sockets).map_err(|reason| {
                        AppError::InvalidState(format!("V3 最终计划推导失败：{reason:?}"))
                    })?;
                signal_with_permit(
                    mux,
                    Signal::TraversalV3Ready {
                        session_nonce: id,
                        actual_sockets,
                    },
                    round_permit.as_ref(),
                )
                .await?;
                telemetry.attempt_tier = effective.attempt_tier;
                telemetry.strategy = Some(effective.strategy);
                telemetry.initiator_reserved_sockets = effective.initiator_sockets;
                telemetry.responder_actual_sockets = actual_sockets;
                telemetry.effective_sockets = effective.sockets_for(false);
                telemetry.downgraded = effective.downgraded;
                if effective.downgraded {
                    telemetry.downgrade_reason = Some(format!(
                        "socket 不足降级 (init={}, resp={})",
                        effective.initiator_sockets, actual_sockets
                    ));
                }
                let role = effective.role_for(false);
                let mode = strategy_to_mode(effective.strategy);
                let _guard = descriptor_guard;
                self.run_punch_v3(
                    mux,
                    id,
                    identity,
                    pin,
                    remote_profile,
                    direct_candidates,
                    effective,
                    role,
                    mode,
                    sockets,
                    false,
                    round_permit.as_ref(),
                    handshaking,
                )
                .await
            };
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = if result.is_ok() { "ok" } else { "failed" };
            let (direct, send, recv) = result?;
            return Ok((direct, send, recv, telemetry));
        }

        if use_v2 {
            let mut telemetry = V3RoundTelemetry {
                session_nonce: id,
                protocol_version: "v2",
                attempt_tier: failures.min(u8::MAX as usize) as u8,
                ..Default::default()
            };
            if initiator {
                signal_with_permit(
                    mux,
                    Signal::TraversalV2Offer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile.clone(),
                        direct_candidates: observed.v2_candidates.clone(),
                    },
                    round_permit.as_ref(),
                )
                .await?;
                let answer = receive(rx, id).await?;
                let Signal::TraversalV2Answer {
                    cert_sha256: pin,
                    profile: mut remote_profile,
                    direct_candidates,
                    ..
                } = answer
                else {
                    return Err(AppError::InvalidState("升级 V2 应答阶段不匹配".into()));
                };
                remote_profile.sanitize();
                let plan = plan_traversal(
                    &observed.profile,
                    &remote_profile,
                    failures.min(u32::MAX as usize) as u32,
                );
                plan.validate()
                    .map_err(|reason| AppError::InvalidState(format!("本端计划无效：{reason}")))?;
                signal_with_permit(
                    mux,
                    Signal::TraversalV2Plan {
                        session_nonce: id,
                        plan: plan.clone(),
                    },
                    round_permit.as_ref(),
                )
                .await?;
                if !matches!(receive(rx, id).await?, Signal::TraversalV2Ready { .. }) {
                    return Err(AppError::InvalidState("缺少 V2 就绪确认".into()));
                }
                let role = plan.role_for(true);
                let mode = strategy_to_mode(plan.strategy);
                let (sockets, actual, _guard) = self
                    .allocate_sockets(
                        primary,
                        observed.ipv6_socket.take(),
                        Some(&plan),
                        role,
                        None,
                        resource_limit,
                    )
                    .await?;
                telemetry.strategy = Some(plan.strategy);
                telemetry.effective_sockets = actual as u16;
                let (direct, send, recv) = self
                    .run_punch(
                        mux,
                        id,
                        identity,
                        pin,
                        remote_profile,
                        direct_candidates,
                        Some(plan),
                        role,
                        mode,
                        None,
                        sockets,
                        true,
                        handshaking,
                    )
                    .await?;
                telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
                telemetry.outcome = "ok";
                return Ok((direct, send, recv, telemetry));
            }
            let Some(Signal::TraversalV2Offer {
                cert_sha256: pin,
                profile: mut remote_profile,
                direct_candidates,
                ..
            }) = offer
            else {
                return Err(AppError::InvalidState("缺少 V2 发起观测".into()));
            };
            remote_profile.sanitize();
            signal_with_permit(
                mux,
                Signal::TraversalV2Answer {
                    session_nonce: id,
                    cert_sha256: identity.cert_sha256,
                    profile: observed.profile.clone(),
                    direct_candidates: observed.v2_candidates.clone(),
                },
                round_permit.as_ref(),
            )
            .await?;
            let plan = match receive(rx, id).await? {
                Signal::TraversalV2Plan { plan, .. } => plan,
                _ => return Err(AppError::InvalidState("缺少 V2 计划".into())),
            };
            plan.validate()
                .map_err(|reason| AppError::InvalidState(format!("对端计划无效：{reason}")))?;
            let expected = plan_traversal(&remote_profile, &observed.profile, 0);
            if plan.strategy != expected.strategy
                || plan.initiator_role != expected.initiator_role
                || plan.responder_role != expected.responder_role
            {
                return Err(AppError::InvalidState("对端计划与双方观测不匹配".into()));
            }
            let role = plan.role_for(false);
            let mode = strategy_to_mode(plan.strategy);
            let (sockets, actual, _guard) = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    Some(&plan),
                    role,
                    None,
                    resource_limit,
                )
                .await?;
            signal_with_permit(
                mux,
                Signal::TraversalV2Ready { session_nonce: id },
                round_permit.as_ref(),
            )
            .await?;
            telemetry.strategy = Some(plan.strategy);
            telemetry.effective_sockets = actual as u16;
            let (direct, send, recv) = self
                .run_punch(
                    mux,
                    id,
                    identity,
                    pin,
                    remote_profile,
                    direct_candidates,
                    Some(plan),
                    role,
                    mode,
                    None,
                    sockets,
                    false,
                    handshaking,
                )
                .await?;
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = "ok";
            return Ok((direct, send, recv, telemetry));
        }

        // 旧协议 FEAT_OOB_P2P_UPGRADE 兼容路径：Offer/Answer 内联模式，不支持 V2/V3 计划交换。
        let mut telemetry = V3RoundTelemetry {
            session_nonce: id,
            protocol_version: "v1",
            attempt_tier: failures.min(u8::MAX as usize) as u8,
            ..Default::default()
        };
        if initiator {
            let (remote_nat, remote_stride) = *self.remote_nat.lock().unwrap();
            let mode = crate::oob_punch_wire::round_punch_mode(
                &observed.probe,
                remote_nat,
                remote_stride,
                failures,
            );
            signal_with_permit(
                mux,
                Signal::Offer {
                    session_nonce: id,
                    nat_kind: observed.probe.topology.into(),
                    port_stride: observed.probe.port_stride,
                    cert_sha256: identity.cert_sha256,
                    direct_candidates: observed.legacy_candidates.clone(),
                    punch_mode: mode,
                },
                round_permit.as_ref(),
            )
            .await?;
            let answer = receive(rx, id).await?;
            let Signal::Answer {
                cert_sha256: pin,
                direct_candidates,
                port_stride,
                punch_mode,
                nat_kind,
                ..
            } = answer
            else {
                return Err(AppError::InvalidState("升级应答阶段不匹配".into()));
            };
            if punch_mode != mode {
                return Err(AppError::InvalidState("升级应答模式不匹配".into()));
            }
            *self.remote_nat.lock().unwrap() = (nat_kind, port_stride);
            signal_with_permit(
                mux,
                Signal::Ready { session_nonce: id },
                round_permit.as_ref(),
            )
            .await?;
            let (sockets, actual, _guard) = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    None,
                    PunchRole::Stable,
                    Some(mode),
                    resource_limit,
                )
                .await?;
            telemetry.effective_sockets = actual as u16;
            let (direct, send, recv) = self
                .run_punch(
                    mux,
                    id,
                    identity,
                    pin,
                    NatProfile::default(),
                    direct_candidates,
                    None,
                    PunchRole::Stable,
                    mode,
                    port_stride,
                    sockets,
                    true,
                    handshaking,
                )
                .await?;
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = "ok";
            Ok((direct, send, recv, telemetry))
        } else {
            let Some(Signal::Offer {
                cert_sha256: pin,
                direct_candidates,
                port_stride,
                punch_mode: mode,
                ..
            }) = offer
            else {
                return Err(AppError::InvalidState("缺少升级发起消息".into()));
            };
            signal_with_permit(
                mux,
                Signal::Answer {
                    session_nonce: id,
                    nat_kind: observed.probe.topology.into(),
                    port_stride: observed.probe.port_stride,
                    cert_sha256: identity.cert_sha256,
                    direct_candidates: observed.legacy_candidates.clone(),
                    punch_mode: mode,
                },
                round_permit.as_ref(),
            )
            .await?;
            if !matches!(receive(rx, id).await?, Signal::Ready { .. }) {
                return Err(AppError::InvalidState("缺少探测同步标记".into()));
            }
            let (sockets, actual, _guard) = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    None,
                    PunchRole::Stable,
                    Some(mode),
                    resource_limit,
                )
                .await?;
            telemetry.effective_sockets = actual as u16;
            let (direct, send, recv) = self
                .run_punch(
                    mux,
                    id,
                    identity,
                    pin,
                    NatProfile::default(),
                    direct_candidates,
                    None,
                    PunchRole::Stable,
                    mode,
                    port_stride,
                    sockets,
                    false,
                    handshaking,
                )
                .await?;
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = "ok";
            Ok((direct, send, recv, telemetry))
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_punch_v3(
        &self,
        mux: &SidecarMux,
        id: u64,
        identity: EphemeralSidecarIdentity,
        pin: [u8; 32],
        remote_profile: NatProfileV3,
        remote_candidates: Vec<String>,
        effective: EffectiveTraversalPlanV3,
        own_role: PunchRole,
        mode: PunchMode,
        sockets: Vec<UdpSocket>,
        initiator: bool,
        round_permit: Option<&RoundPermit>,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        let predicted_ports = if effective.max_predicted_targets > 0 {
            remote_profile.predicted_ports(16, usize::from(effective.max_predicted_targets))
        } else {
            Vec::new()
        };
        let remote_public_ipv4: Vec<std::net::Ipv4Addr> = remote_profile
            .egresses
            .iter()
            .map(|e| e.public_ip)
            .collect();
        let config = OobPunchConfig {
            session_nonce: id,
            local_id: self.local.clone(),
            remote_id: self.remote.clone(),
            local_cert_sha256: identity.cert_sha256,
            remote_cert_sha256: pin,
            mode,
            remote_candidates: remote_candidates
                .iter()
                .filter_map(|addr| addr.parse::<SocketAddr>().ok())
                .filter(|addr| !addr.ip().is_loopback() || self.loopback)
                .collect(),
            remote_port_stride: None,
            timeout: Duration::from_millis(
                u64::from(effective.probe_duration_ms) + u64::from(effective.nomination_grace_ms),
            ),
            birthday_socket_count: usize::from(effective.sockets_for(initiator)),
            max_packets_per_sec: u32::from(effective.max_packets_per_sec),
            enable_low_ttl_prewarm: false,
            plan: None,
            role: Some(own_role),
            remote_predicted_ports: predicted_ports,
            remote_public_ipv4,
            allow_loopback: self.loopback,
            effective_plan_v3: Some(effective),
            probe_duration: None,
            nomination_grace: None,
            signaling_skew: Duration::ZERO,
        };
        let cancel = mux.cancel.child_token();
        let punched = if let Some(rp) = round_permit {
            tokio::select! {
                biased;
                _ = rp.wait_revoked() => {
                    cancel.cancel();
                    return Err(AppError::Cancelled("V3 打洞期间轮次许可已撤销".into()));
                }
                res = execute_oob_punch(sockets, config, cancel.clone()) => res?,
            }
        } else {
            execute_oob_punch(sockets, config, cancel).await?
        };
        if let Some(rp) = round_permit
            && !rp.is_valid()
        {
            return Err(AppError::Cancelled("V3 握手前轮次许可已撤销".into()));
        }
        handshaking();
        let budget = Duration::from_secs(3);
        let direct = if initiator {
            DirectQuicSidecar::establish_client(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        } else {
            DirectQuicSidecar::establish_server(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        };
        let (send, recv) =
            tokio::time::timeout(budget, control_stream(direct.connection(), initiator))
                .await
                .map_err(|_| AppError::Timeout("直连控制流健康检查".into()))??;
        Ok((Arc::new(direct), send, recv))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_punch(
        &self,
        mux: &SidecarMux,
        id: u64,
        identity: EphemeralSidecarIdentity,
        pin: [u8; 32],
        remote_profile: NatProfile,
        remote_candidates: Vec<String>,
        plan: Option<TraversalPlan>,
        own_role: PunchRole,
        mode: PunchMode,
        legacy_remote_stride: Option<i32>,
        sockets: Vec<UdpSocket>,
        initiator: bool,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        // 双侧可预测必须使用零邻居容差：每步只发送一个中心端口，才能与对端预测序号严格对齐；
        // 稳定端向困难端预测时保留 ±2 容差以吸收分配器抖动。
        let neighbor_tolerance = if matches!(
            plan.as_ref().map(|plan| plan.strategy),
            Some(TraversalStrategy::DualPredictable)
        ) {
            0
        } else {
            2
        };
        let predicted_ports = predicted_ports_for_peer(&remote_profile, 64, neighbor_tolerance);
        let remote_public_ipv4 = remote_profile.public_ipv4_ips();
        let plan_stride = matches!(
            plan.as_ref().map(|plan| plan.strategy),
            Some(TraversalStrategy::PredictableStride | TraversalStrategy::DualPredictable)
        )
        .then_some(remote_profile.allocation)
        .and_then(|allocation| match allocation {
            PortAllocation::Sequential { stride, .. } if stride != 0 => Some(stride),
            _ => None,
        });
        let config = OobPunchConfig {
            session_nonce: id,
            local_id: self.local.clone(),
            remote_id: self.remote.clone(),
            local_cert_sha256: identity.cert_sha256,
            remote_cert_sha256: pin,
            mode,
            remote_candidates: remote_candidates
                .iter()
                .filter_map(|addr| addr.parse::<SocketAddr>().ok())
                .filter(|addr| !addr.ip().is_loopback() || self.loopback)
                .collect(),
            remote_port_stride: plan_stride.or(legacy_remote_stride),
            timeout: plan
                .as_ref()
                .map(|plan| Duration::from_millis(u64::from(plan.duration_ms)))
                .unwrap_or(Duration::from_secs(3)),
            birthday_socket_count: usize::from(nndesk_domain::MAX_V3_SOCKETS),
            max_packets_per_sec: plan
                .as_ref()
                .map(|plan| u32::from(plan.max_packets_per_sec))
                .unwrap_or(80),
            enable_low_ttl_prewarm: false,
            plan,
            role: Some(own_role),
            remote_predicted_ports: predicted_ports,
            remote_public_ipv4,
            allow_loopback: self.loopback,
            ..Default::default()
        };
        let punched = execute_oob_punch(sockets, config, mux.cancel.child_token()).await?;
        handshaking();
        let budget = Duration::from_secs(3);
        let direct = if initiator {
            DirectQuicSidecar::establish_client(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        } else {
            DirectQuicSidecar::establish_server(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        };
        let (send, recv) =
            tokio::time::timeout(budget, control_stream(direct.connection(), initiator))
                .await
                .map_err(|_| AppError::Timeout("直连控制流健康检查".into()))??;
        Ok((Arc::new(direct), send, recv))
    }
}

#[cfg(test)]
#[path = "../tests/unit/round_environment.rs"]
mod tests;

/// 在已认证直连流上交换路由标签与回声，以实际应用往返作为切换前置条件。
async fn control_stream(
    conn: &noq::Connection,
    initiator: bool,
) -> Result<(noq::SendStream, noq::RecvStream), AppError> {
    let (mut send, mut recv) = if initiator {
        conn.open_bi().await
    } else {
        conn.accept_bi().await
    }
    .map_err(|err| AppError::Transport(err.to_string()))?;
    send.set_priority(CONTROL_STREAM_PRIORITY)
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if initiator {
        send.write_all(&[STREAM_TAG_CONTROL])
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    let mut tag = [255];
    recv.read_exact(&mut tag)
        .await
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if tag != [STREAM_TAG_CONTROL] {
        return Err(AppError::Transport("直连控制标签错误".into()));
    }
    if !initiator {
        send.write_all(&tag)
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    Ok((send, recv))
}
