//! 链路诊断 8 分支优先级白话归因决策树与时延/抖动/带宽质量判定纯函数。
//!
//! 归因顺序参考 OpenUU `LinkDiagnosisEvaluator.DiagnoseHolePunchFailure`，并补齐对端 TUN 与单端对称 NAT：
//! 同局域网网段却走中继 → 本机 TUN → 对端 TUN → 双端 IPv6 直连待排查 → UDP 封禁 →
//! 双端对称 NAT4 → 单端对称 NAT4 → 缺公网 IPv6 + 运营商 CGNAT。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::diagnostics::{LinkDiagReport, NatTopologyKind};

/// 诊断条目健康等级。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DiagHealthLevel {
    #[default]
    Good,
    Warning,
    Critical,
}

/// 链路未能直连（或直连但存在隐患）的根因分类，按优先级从高到低排列。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinkRootCause {
    /// 链路已直连且无路径层面隐患。
    DirectHealthy,
    /// ① 同局域网网段，却未走局域网直连（AP 隔离 / 多网段 / TUN 劫持局域网流量）。
    SameLanMissed,
    /// ② 本机 TUN 虚拟网卡劫持了 UDP 打洞流量。
    LocalTunHijack,
    /// ③ 对端 TUN 虚拟网卡劫持了 UDP 打洞流量。
    RemoteTunHijack,
    /// ④ 双端有公网 IPv6 但尚未直连。保留既有序列化名称，防火墙仅是待核实的原因之一。
    Ipv6FirewallBlocked,
    /// ⑤ 至少一端网络封禁 UDP（企业网/校园网）。
    UdpBlocked,
    /// ⑥ 双端均为对称 NAT4。
    BothSymmetricNat,
    /// ⑦ 单端为对称 NAT4。
    SingleSymmetricNat,
    /// ⑧ 缺公网 IPv6，且 IPv4 处于运营商级 CGNAT 之后。
    CgnatWithoutIpv6,
}

/// 归因决策树输出：根因、等级与白话标题/解释（中文，直接面向普通用户）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LinkDiagnosis {
    pub cause: LinkRootCause,
    pub level: DiagHealthLevel,
    pub headline: String,
    pub detail: String,
    /// 是否建议展开「复制代理规则 / AI 排障提示词」指引。
    pub suggest_guides: bool,
}

/// 时延/抖动/带宽质量判定结论。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinkQualityVerdict {
    Good,
    SevereJitterOrLoss,
    HighLatency,
    LowBandwidth,
}

/// 严重抖动/丢包判定阈值（丢包 ≥2%、抖动 ≥42ms 或 RTT 极差 ≥95ms）。
const SEVERE_LOSS_PERCENT: f32 = 2.0;
const SEVERE_JITTER_MS: u32 = 42;
const SEVERE_RTT_SPREAD_MS: u32 = 95;
/// 高时延阈值（RTT 均值 ≥125ms）。
const HIGH_LATENCY_MS: u32 = 125;
/// 低带宽阈值（下行 <2.4 Mbps 且已实测）。
const LOW_BANDWIDTH_MBPS: f32 = 2.4;

/// 执行 8 分支优先级白话归因决策树。
///
/// 设计原因：路径层面的根因必须按「最可能 + 最可操作」排序，用户只需看第一条结论即可动手；
/// 约束：直连且未命中同网段漏连时返回 `DirectHealthy`；本机代理（非 TUN）仅作为附加说明追加，
/// 不抢占根因，因为系统代理通常不劫持 UDP。
pub fn diagnose_link(report: &LinkDiagReport) -> LinkDiagnosis {
    let local = &report.local_env;
    let remote = &report.remote_env;
    let v6_note = ipv6_status_note(local.has_global_ipv6, remote.has_global_ipv6);

    if report.same_lan_missed {
        return LinkDiagnosis {
            cause: LinkRootCause::SameLanMissed,
            level: DiagHealthLevel::Critical,
            headline: "同一局域网却没走内网直连".to_owned(),
            detail: "两台设备在同一局域网网段，但画面却绕道中继/公网。常见原因：路由器开启了 AP 隔离/访客网络、两台设备不在同一网段，或代理软件 TUN 模式接管了局域网流量。请关闭 AP 隔离或在代理中放行局域网网段。".to_owned(),
            suggest_guides: true,
        };
    }
    if report.path_mode.is_direct() {
        let mut detail = "已建立点对点直连，画面不经过任何中继服务器。".to_owned();
        if let Some(tun) = local.tun_interface.as_deref().filter(|_| local.has_tun()) {
            detail.push_str(&format!(
                "检测到本机虚拟网卡「{tun}」，若后续出现卡顿可为 NNDesk 添加直连规则。"
            ));
        }
        return LinkDiagnosis {
            cause: LinkRootCause::DirectHealthy,
            level: DiagHealthLevel::Good,
            headline: "点对点直连，路径最优".to_owned(),
            detail,
            suggest_guides: false,
        };
    }

    let (cause, headline, mut detail) = classify_relay_cause(report, &v6_note);
    if !local.has_tun() && local.proxy_detected {
        detail.push_str(
            "另外检测到本机开启了系统代理，部分流量可能被代理绕行，建议为 NNDesk 设置直连。",
        );
    }
    LinkDiagnosis {
        cause,
        level: DiagHealthLevel::Warning,
        headline,
        detail,
        suggest_guides: true,
    }
}

/// 对中继或未知路径给出排查方向。公网地址仅能证明接口配置，入站拦截需要独立证据。
fn classify_relay_cause(report: &LinkDiagReport, v6_note: &str) -> (LinkRootCause, String, String) {
    let local = &report.local_env;
    let remote = &report.remote_env;
    let both_v6 = local.has_global_ipv6 && remote.has_global_ipv6;

    if local.has_tun() {
        let tun = local.tun_interface.as_deref().unwrap_or_default();
        let mut detail = format!(
            "本机虚拟网卡「{tun}」（Clash/Mihomo/Surge 等 TUN 模式）接管了 UDP 流量，打洞包被送进代理隧道，只能退回中继。请为 nndesk-desktop / nndesk-host 进程与服务器域名添加 DIRECT 规则，或临时关闭 TUN。"
        );
        if !both_v6 {
            detail.push_str(v6_note);
        }
        return (
            LinkRootCause::LocalTunHijack,
            "本机代理 TUN 劫持了直连流量".to_owned(),
            detail,
        );
    }
    if remote.has_tun() {
        let tun = remote.tun_interface.as_deref().unwrap_or_default();
        let mut detail = format!(
            "被控端虚拟网卡「{tun}」接管了 UDP 流量，导致对端无法回应打洞。请在被控端代理软件中为 nndesk-host / nndesk-desktop 添加 DIRECT 规则或关闭 TUN。"
        );
        if !both_v6 {
            detail.push_str(v6_note);
        }
        return (
            LinkRootCause::RemoteTunHijack,
            "对端代理 TUN 劫持了直连流量".to_owned(),
            detail,
        );
    }
    if both_v6 {
        return (
            LinkRootCause::Ipv6FirewallBlocked,
            "双方都有公网 IPv6，尚未确认直连".to_owned(),
            "请先检查两端的 IPv6 连通性。若防火墙日志显示 NNDesk 的 UDP 流量被拦截，再为对应流量添加放行规则。".to_owned(),
        );
    }
    if local.nat_kind == NatTopologyKind::UdpBlocked
        || remote.nat_kind == NatTopologyKind::UdpBlocked
    {
        return (
            LinkRootCause::UdpBlocked,
            "当前网络封禁了 UDP".to_owned(),
            format!(
                "至少一端处于封禁 UDP 的网络（常见于公司、学校或酒店网络），无法打洞直连，只能使用中继。可尝试切换手机热点或家庭宽带。{v6_note}"
            ),
        );
    }
    let local_sym = local.nat_kind == NatTopologyKind::Symmetric;
    let remote_sym = remote.nat_kind == NatTopologyKind::Symmetric;
    if local_sym && remote_sym {
        return (
            LinkRootCause::BothSymmetricNat,
            "双方都是对称 NAT4，直连取决于两端的端口映射".to_owned(),
            format!(
                "两端的公网端口都可能随目的地址变化。支持直连升级的双方会保持中继会话，在后台按端口步长或生日碰撞策略自动尝试直连。若仍经中继，可启用 IPv6 或检查路由器的 UPnP 设置。{v6_note}"
            ),
        );
    }
    if local_sym || remote_sym {
        let side = if local_sym { "本机" } else { "被控端" };
        return (
            LinkRootCause::SingleSymmetricNat,
            format!("{side}是对称 NAT4，打洞困难"),
            format!(
                "{side}的公网端口可能随目的地址变化。支持直连升级的双方会在后台按端口步长或生日碰撞策略自动尝试直连，期间继续使用中继。若仍经中继，可在{side}启用 IPv6 或检查路由器的 UPnP 设置。{v6_note}"
            ),
        );
    }
    (
        LinkRootCause::CgnatWithoutIpv6,
        "运营商大内网 + 缺少公网 IPv6".to_owned(),
        format!(
            "宽带处于运营商级 NAT（CGNAT，大内网）之后，又缺少可用的公网 IPv6，暂时只能经中继转发。可向运营商申请公网 IP 或在光猫开启 IPv6。{v6_note}"
        ),
    )
}

/// 根据双端 IPv6 可用性生成补充说明，供多个归因分支复用。
pub fn ipv6_status_note(local_v6: bool, remote_v6: bool) -> String {
    match (local_v6, remote_v6) {
        (false, false) => "（双方均无公网 IPv6）",
        (false, true) => "（本机缺少公网 IPv6）",
        (true, false) => "（被控端缺少公网 IPv6）",
        (true, true) => "",
    }
    .to_owned()
}

/// 判定时延/抖动/带宽质量：严重抖动丢包 > 高时延 > 低带宽 > 良好。
///
/// 设计原因：抖动与丢包对远控体验破坏最大（卡顿/花屏），优先级高于稳定的高时延；
/// 带宽仅在实测值大于 0 时参与判定，避免未测速时误报。
pub fn evaluate_link_quality(report: &LinkDiagReport) -> LinkQualityVerdict {
    let spread = report.rtt_max_ms.saturating_sub(report.rtt_min_ms);
    if report.loss_percent >= SEVERE_LOSS_PERCENT
        || report.jitter_ms >= SEVERE_JITTER_MS
        || spread >= SEVERE_RTT_SPREAD_MS
    {
        return LinkQualityVerdict::SevereJitterOrLoss;
    }
    if report.rtt_avg_ms >= HIGH_LATENCY_MS {
        return LinkQualityVerdict::HighLatency;
    }
    if report.downlink_mbps > 0.0 && report.downlink_mbps < LOW_BANDWIDTH_MBPS {
        return LinkQualityVerdict::LowBandwidth;
    }
    LinkQualityVerdict::Good
}
