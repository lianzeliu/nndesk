//! 白话链路诊断领域模型：双端网络环境快照、链路体检报告与 RTT 一阶差分抖动统计纯函数。
//!
//! 本模块只描述「诊断事实」，归因决策树见 `diagnostics_eval`，代理直连规则与 AI 排障提示词见
//! `diagnostics_rules`；全部为零 I/O 纯值对象，可被桌面、移动端与浏览器 WASM 主控端共享。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

pub use crate::{
    diagnostics_eval::{
        DiagHealthLevel, LinkDiagnosis, LinkQualityVerdict, LinkRootCause, diagnose_link,
        evaluate_link_quality, ipv6_status_note,
    },
    diagnostics_local::{
        LocalEnvDiagnosis, LocalEnvStatus, build_local_ai_troubleshoot_prompt, diagnose_local_env,
    },
    diagnostics_rules::{
        AiPromptRole, DOMESTIC_STUN_HOSTS, NNDESK_DIRECT_PROCESS_NAMES, ProxyDirectTargets,
        ProxyRuleFlavor, build_ai_troubleshoot_prompt, build_fake_ip_filter,
        build_proxy_direct_rules, collect_direct_targets,
    },
};

/// 单端 NAT 拓扑类型（由传输层多 STUN 异源映射对比判定）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum NatTopologyKind {
    /// 锥形 NAT（NAT1~3）：同一本地端口对不同目标映射一致，可打洞直连。
    Cone,
    /// 对称 NAT（NAT4）：每个目标映射不同端口，打洞成功率极低。
    Symmetric,
    /// UDP 出站被整体封禁（常见企业网/校园网防火墙）。
    UdpBlocked,
    /// 尚未探测或探测失败。
    #[default]
    Unknown,
}

impl NatTopologyKind {
    /// 返回面向普通用户的中文白话标签，供诊断卡片徽标与复制报告直接展示。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Cone => "锥形 NAT（易直连）",
            Self::Symmetric => "对称 NAT4（难直连）",
            Self::UdpBlocked => "UDP 被封禁",
            Self::Unknown => "未知",
        }
    }

    /// 面向单机预检的精细中文标签：按 `probed` 诚实区分「待检测」与「未检出（离线或 DNS 受限）」。
    pub fn local_label_zh(self, probed: bool) -> &'static str {
        match (self, probed) {
            (Self::Unknown, false) => "待检测",
            (Self::Unknown, true) => "未检出（离线或 DNS 受限）",
            _ => self.label_zh(),
        }
    }
}

/// 单端网络与采集环境快照：主控端本地采样，被控端经 `DiagProbeResponse` 回传。
///
/// 注意：该结构体会进入 `postcard` 线缆（`DiagProbeResponse.host_env`），
/// 一经发布严禁增删改字段或调整顺序，新增信息只能通过新的控制消息变体承载。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PeerNetEnvSnapshot {
    pub nat_kind: NatTopologyKind,
    /// 是否拥有可路由的全局单播 IPv6（排除 `fe80::`、ULA 与 TUN 假地址）。
    pub has_global_ipv6: bool,
    /// 检测到的 TUN 虚拟网卡名（如 `Clash`、`Mihomo`、`utun7`、`wintun`），无则 `None`。
    pub tun_interface: Option<String>,
    /// 是否检测到本机系统代理或常见代理监听端口。
    pub proxy_detected: bool,
    /// 当前是否使用硬件编码器（主控端恒为 `false`）。
    pub hw_encode: bool,
    /// 屏幕采集后端名称（如 `DXGI`、`WGC`、`SCK`、`PipeWire`；主控端为空串）。
    pub capture_backend: String,
    /// 缺失的系统权限中文描述（如“屏幕录制”“辅助功能”）。
    pub missing_permissions: Vec<String>,
}

impl PeerNetEnvSnapshot {
    /// 判断该端是否存在 TUN 虚拟网卡劫持风险。
    pub fn has_tun(&self) -> bool {
        self.tun_interface
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    }
}

/// 链路实际走的传输路径模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinkPathMode {
    /// 同局域网直连。
    Lan,
    /// 公网 IPv4 打洞直连。
    DirectIpv4,
    /// 公网 IPv6 直连。
    DirectIpv6,
    /// 经加密中继转发。
    Relay,
    /// 尚未建立或无法判定。
    #[default]
    Unknown,
}

impl LinkPathMode {
    /// 判断是否为点对点直连路径（局域网或公网直连）。
    pub fn is_direct(self) -> bool {
        matches!(self, Self::Lan | Self::DirectIpv4 | Self::DirectIpv6)
    }
}

/// 一次无感链路诊断的完整报告（由传输层诊断执行器组装，交给归因决策树解释）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkDiagReport {
    pub path_mode: LinkPathMode,
    pub rtt_avg_ms: u32,
    pub rtt_min_ms: u32,
    pub rtt_max_ms: u32,
    /// 相邻 RTT 样本一阶差分绝对值的均值（RFC 3550 风格简化抖动）。
    pub jitter_ms: u32,
    pub uplink_mbps: f32,
    pub downlink_mbps: f32,
    /// 丢包率百分比（0.0 ~ 100.0）。
    pub loss_percent: f32,
    pub local_env: PeerNetEnvSnapshot,
    pub remote_env: PeerNetEnvSnapshot,
    /// 对端直连地址与本机同局域网网段，但实际链路却走了中继或公网（多见 AP 隔离/TUN 劫持）。
    pub same_lan_missed: bool,
}

/// RTT 样本统计结果。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct RttStats {
    pub avg_ms: u32,
    pub min_ms: u32,
    pub max_ms: u32,
    pub jitter_ms: u32,
}

/// 由按时间顺序采集的 RTT 样本计算均值/最小/最大与一阶差分抖动。
///
/// 设计原因：抖动采用相邻样本差分绝对值均值，而非 `max - min`，避免单个尖刺把整体抖动放大；
/// 约束：空样本返回全零，单样本抖动为 0；内部用 `u64` 累加防溢出，结果四舍五入取整。
pub fn compute_rtt_stats(samples_ms: &[u32]) -> RttStats {
    let Some((&first, rest)) = samples_ms.split_first() else {
        return RttStats::default();
    };
    let mut sum = u64::from(first);
    let mut min_ms = first;
    let mut max_ms = first;
    let mut diff_sum = 0_u64;
    let mut prev = first;
    for &sample in rest {
        sum += u64::from(sample);
        min_ms = min_ms.min(sample);
        max_ms = max_ms.max(sample);
        diff_sum += u64::from(sample.abs_diff(prev));
        prev = sample;
    }
    let count = samples_ms.len() as u64;
    let avg_ms = rounded_div(sum, count);
    let jitter_ms = if rest.is_empty() {
        0
    } else {
        rounded_div(diff_sum, rest.len() as u64)
    };
    RttStats {
        avg_ms,
        min_ms,
        max_ms,
        jitter_ms,
    }
}

/// 由字节数与耗时微秒数换算 Mbps（耗时为 0 时返回 0，杜绝除零与无穷大污染 UI）。
pub fn throughput_mbps(bytes: u64, elapsed_us: u64) -> f32 {
    if elapsed_us == 0 {
        return 0.0;
    }
    let bits = bytes as f64 * 8.0;
    let mbps = bits / elapsed_us as f64;
    if mbps.is_finite() { mbps as f32 } else { 0.0 }
}

/// 四舍五入整数除法并饱和到 `u32`，供统计量取整使用。
fn rounded_div(numerator: u64, denominator: u64) -> u32 {
    if denominator == 0 {
        return 0;
    }
    let value = (numerator + denominator / 2) / denominator;
    u32::try_from(value).unwrap_or(u32::MAX)
}
