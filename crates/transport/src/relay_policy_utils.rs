//! `RelayPolicy` URL 校验、Home Relay 健康度快照、Cloudflare 无 QAD 中继配置组装与建链失败诊断辅助模块。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, net::IpAddr, str::FromStr, time::Duration};

use crate::{
    net_env::{is_cloudflare_no_qad_relay, is_unusable_direct_ip},
    stats::{IpAddressScope, classify_ip_address_scope},
};
use iroh::{Endpoint, RelayConfig, RelayUrl, Watcher as _};
use nndesk_application::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};
use tracing::warn;

/// 经严格校验后的中继运行模式，确保 `Custom` 与 `Disabled` 绝不隐式连接公共 N0 基础设施。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidatedRelayMode {
    Custom(Vec<RelayUrl>),
    Disabled,
}

impl ValidatedRelayMode {
    /// 判断当前策略是否允许使用中继转发路径。
    pub fn allows_relay(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// 校验并解析 `RelayPolicy`：拒绝空列表或非 `http(s)://` 畸形地址，对合法 URL 保序去重。
pub fn validate_relay_policy(policy: &RelayPolicy) -> Result<ValidatedRelayMode, AppError> {
    match policy {
        RelayPolicy::Disabled => Ok(ValidatedRelayMode::Disabled),
        RelayPolicy::Custom(raw_urls) => {
            let parsed = parse_relay_policy_urls(raw_urls)?;
            if parsed.is_empty() {
                return Err(AppError::InvalidState(
                    "自定义中继模式至少需要提供一个合法的 http(s):// 中继地址".to_owned(),
                ));
            }
            Ok(ValidatedRelayMode::Custom(parsed))
        }
    }
}

/// 解析多条或分隔符拼接的自定义 `iroh-relay` 地址并执行协议头校验与去重。
pub fn parse_relay_policy_urls(raw_entries: &[String]) -> Result<Vec<RelayUrl>, AppError> {
    let mut urls = Vec::new();
    for entry in raw_entries {
        for piece in entry.split([',', ';', '\n', '\r']) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法自定义中继地址 `{trimmed}`：{err}"))
            })?;
            let scheme = url.scheme();
            if scheme != "https" && scheme != "http" {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址必须使用 http:// 或 https:// 协议：`{trimmed}`"
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址缺少有效主机名：`{trimmed}`"
                )));
            }
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// 自定义中继附加连接提示：逐中继 QUIC QAD 状态、NAT 发现站点与自建服固定证书（DER）。
/// DNS 站点数与解析后地址数硬上限，避免恶意/异常服务通告拖慢端点启动。
const MAX_STUN_HOSTS: usize = 8;
const MAX_STUN_ADDRS: usize = 16;
/// 单轮站点 DNS 预算：只取消未完成的查询，已完成结果必须在超时后继续生效。
const STUN_DNS_BUDGET: Duration = Duration::from_millis(350);

/// 单条中继 URL 的 QUIC 地址发现（QAD）状态。
///
/// 设计原因：`relay_quic_port: Option<u16>` 无法区分「服务器没通告」与「服务器明确关闭」，
/// 前者可以沿用 Iroh 默认 7842，后者必须映射为 `RelayConfig::new(url, None)`，
/// 否则会把 UDP 7842 探针打到明确关闭 QAD 的服务器上（审计 P1-10）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum QadState {
    /// 服务器未通告任何 QAD 信息（旧服务器或字段缺失），允许 Iroh 默认端口与 Cloudflare 探测参与判定。
    #[default]
    Unknown,
    /// 服务器显式关闭 QAD：严禁任何默认值重新打开。
    Disabled,
    /// 服务器显式通告 QAD 主机与端口；端口只作用于该条规范化中继 URL。
    Configured { host: String, port: u16 },
}

/// 规范化中继 URL 作为逐中继状态键：忽略大小写、首尾空白与尾部斜杠。
pub fn normalize_relay_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// 从完整 URL、`host:port`、`[ipv6]:port` 或裸主机中集中提取规范化裸主机名（去方括号、小写）。
///
/// 设计原因：桌面端与服务端旧代码曾直接把完整 `advertised` URL 作为 QAD 主机名写入，
/// 导致 `build_custom_relay_config` 比较主机时误判为“拆分子域”并错误关闭 QAD。
pub fn extract_host_from_url_or_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = if let Some(pos) = trimmed.find("://") {
        &trimmed[pos + 3..]
    } else {
        trimmed
    };
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() {
        return None;
    }
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next()?
    } else if host_port.parse::<IpAddr>().is_ok() {
        host_port
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let normalized = normalized_host(host);
    (!normalized.is_empty()).then_some(normalized)
}

/// 提取 URL 主机（去方括号、小写），用于判断 QAD 是否与中继同一主机。
fn normalized_host(host: &str) -> String {
    // 调用方可能传完整 URL（legacy QAD 把 advertised URL 当 host），剥 scheme/端口/路径。
    let raw = host.trim();
    let raw = raw.split("://").last().unwrap_or(raw);
    let raw = raw.split('/').next().unwrap_or(raw);
    let raw = raw.rsplit('@').next().unwrap_or(raw);
    let raw = if raw.starts_with('[') {
        raw.split(']').next().unwrap_or(raw)
    } else {
        raw.split(':').next().unwrap_or(raw)
    };
    raw.trim_matches(['[', ']']).to_ascii_lowercase()
}

/// 单个 STUN 发现站点的完整能力元数据（保留 `id` 与 `supports_rfc5780` 供全链路透传）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunSiteMeta {
    pub id: String,
    pub host: String,
    pub ports: [u16; 2],
    pub supports_rfc5780: bool,
}

/// 解析后的 STUN 站点（含地址族与双端口信息），供 V3 规划器与 RFC 5780 过滤探测直接消费。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedStunSite {
    pub id: String,
    pub host: String,
    pub is_ipv6: bool,
    pub addrs: Vec<std::net::SocketAddr>,
    pub supports_rfc5780: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomRelayHint {
    /// 域名只在异步绑定时解析，避免账号状态锁内发生 DNS I/O。
    pub stun_host: Option<(String, [u16; 2])>,
    /// NAT 发现 v2 多站点域名列表；与 `stun_host` 共存以保持旧会话反序列化兼容。
    pub stun_hosts: Vec<(String, [u16; 2])>,
    /// 全链路透传的 STUN 站点完整元数据（保留 `id` 与 `supports_rfc5780`）。
    pub stun_sites: Vec<StunSiteMeta>,
    /// 解析后的 STUN 站点列表（按确定性顺序排序，保留地址族、双端口与 `supports_rfc5780`）。
    pub resolved_stun_sites: Vec<ResolvedStunSite>,
    /// 自建 STUN 双端口直接寻址，避免云端地址发现依赖公共 DNS。
    /// 始终排序去重，DNS 完成顺序绝不改变端点复用比较结果。
    pub stun_addrs: Vec<std::net::SocketAddr>,
    /// 规范化中继 URL -> QAD 状态；`BTreeMap` 保证遍历顺序稳定且逐中继隔离。
    qad: BTreeMap<String, QadState>,
    /// 额外信任的 X.509 证书 DER 字节列表（与内置 Mozilla 根证书合并，绝不跳过 TLS 校验）。
    pub extra_root_certs_der: Vec<Vec<u8>>,
    /// 自建服务器访问密钥；组装 `RelayConfig` 时作为 iroh relay `auth_token` 发送，为空则不发送。
    pub auth_token: Option<String>,
}

impl CustomRelayHint {
    /// 记录指定中继的 QAD 状态；端口 0 视为服务器显式关闭。
    pub fn set_qad(&mut self, relay_url: &str, state: QadState) {
        let state = match state {
            QadState::Configured { port: 0, .. } => QadState::Disabled,
            other => other,
        };
        self.qad.insert(normalize_relay_key(relay_url), state);
    }

    /// 记录指定中继的显式 QAD 主机与端口；若误传完整 URL，自动剥离协议、端口与路径提取裸主机。
    pub fn set_qad_configured(&mut self, relay_url: &str, host: &str, port: u16) {
        let clean_host =
            extract_host_from_url_or_host(host).unwrap_or_else(|| host.trim().to_owned());
        self.set_qad(
            relay_url,
            QadState::Configured {
                host: clean_host,
                port,
            },
        );
    }

    /// 基于完整中继 URL（如 legacy `relay_url`）设置 QAD 配置，保证始终只保存裸主机名。
    pub fn set_qad_configured_from_relay_url(
        &mut self,
        relay_url: &str,
        advertised_url_or_host: &str,
        port: u16,
    ) {
        let Some(host) = extract_host_from_url_or_host(advertised_url_or_host) else {
            return;
        };
        self.set_qad(relay_url, QadState::Configured { host, port });
    }

    /// 记录指定中继显式关闭 QAD。
    pub fn set_qad_disabled(&mut self, relay_url: &str) {
        self.set_qad(relay_url, QadState::Disabled);
    }

    /// 返回指定中继的 QAD 状态；未通告时严格为 `Unknown`。
    pub fn qad_state(&self, relay_url: &str) -> QadState {
        self.qad
            .get(&normalize_relay_key(relay_url))
            .cloned()
            .unwrap_or_default()
    }

    /// 返回仍需 Cloudflare 无 QAD 嗅探的中继：只有 `Unknown` 才允许被探测结果关闭。
    pub fn qad_urls_needing_probe(&self, urls: &[RelayUrl]) -> Vec<RelayUrl> {
        urls.iter()
            .filter(|url| matches!(self.qad_state(url.as_str()), QadState::Unknown))
            .cloned()
            .collect()
    }

    /// 清空全部逐中继 QAD 与证书提示，只保留与中继无关的 NAT 发现信息。
    pub fn clear_relay_scoped(&mut self) {
        self.qad.clear();
        self.extra_root_certs_der.clear();
    }

    /// 字面地址立即可用，保留域名以便在重新绑定时刷新 DNS。
    pub fn from_stun_ports(url: Option<&str>, ports: Option<[u16; 2]>) -> Self {
        let mut hint = Self::default();
        if let (Some(url), Some(ports)) = (url.and_then(|url| url.parse::<RelayUrl>().ok()), ports)
            && let Some(host) = url.host_str()
        {
            let host = host.trim_matches(['[', ']']);
            if let Ok(ip) = host.parse::<IpAddr>() {
                hint.add_ports(ip, ports);
                hint.record_stun_site_meta("embedded", host, ports, false);
                hint.record_resolved_site("embedded", host, vec![ip], ports, false);
            } else {
                hint.stun_host = Some((host.into(), ports));
                hint.record_stun_site_meta("embedded", host, ports, false);
            }
        }
        hint
    }

    /// 追加一个 NAT 发现站点（默认 `supports_rfc5780 = false`，保持旧调用方兼容）。
    pub fn add_stun_site(&mut self, host: &str, ports: [u16; 2]) {
        self.add_stun_site_with_discovery("", host, ports, false);
    }

    /// 追加一个包含完整发现元数据的 NAT 发现站点（保留 `id`、`host`、双端口与 `supports_rfc5780`）。
    pub fn add_stun_site_with_discovery(
        &mut self,
        id: &str,
        host: &str,
        ports: [u16; 2],
        supports_rfc5780: bool,
    ) {
        let host = host.trim().trim_matches(['[', ']']);
        if host.is_empty() || ports.iter().all(|port| *port == 0) {
            return;
        }
        self.record_stun_site_meta(id, host, ports, supports_rfc5780);
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.add_ports(ip, ports);
            self.record_resolved_site(id, host, vec![ip], ports, supports_rfc5780);
            return;
        }
        let entry = (host.to_owned(), ports);
        if self.stun_hosts.len() < MAX_STUN_HOSTS && !self.stun_hosts.contains(&entry) {
            self.stun_hosts.push(entry);
        }
    }

    /// 返回全部显式宣告 `supports_rfc5780 == true` 的 STUN 站点元数据。
    pub fn rfc5780_stun_sites(&self) -> Vec<&StunSiteMeta> {
        self.stun_sites
            .iter()
            .filter(|site| site.supports_rfc5780)
            .collect()
    }

    /// 返回全部已解析且宣告 `supports_rfc5780 == true` 的双端口地址对（同一地址族）。
    pub fn resolved_rfc5780_pairs(&self) -> Vec<[std::net::SocketAddr; 2]> {
        self.resolved_stun_sites
            .iter()
            .filter(|site| site.supports_rfc5780 && site.addrs.len() >= 2)
            .map(|site| [site.addrs[0], site.addrs[1]])
            .collect()
    }

    /// 写入或合并站点元数据，避免重复记录并保留最强的 `supports_rfc5780` 能力声明。
    fn record_stun_site_meta(&mut self, id: &str, host: &str, ports: [u16; 2], rfc5780: bool) {
        let id = id.trim();
        let host_norm = normalized_host(host);
        if let Some(existing) = self
            .stun_sites
            .iter_mut()
            .find(|site| normalized_host(&site.host) == host_norm && site.ports == ports)
        {
            if existing.id.is_empty() && !id.is_empty() {
                existing.id = id.to_owned();
            }
            existing.supports_rfc5780 |= rfc5780;
            return;
        }
        if self.stun_sites.len() < MAX_STUN_HOSTS {
            self.stun_sites.push(StunSiteMeta {
                id: id.to_owned(),
                host: host.to_owned(),
                ports,
                supports_rfc5780: rfc5780,
            });
        }
    }

    /// 按地址族拆分并记录解析后的 STUN 站点，保持确定性排序避免触发无谓端点重建。
    fn record_resolved_site(
        &mut self,
        id: &str,
        host: &str,
        ips: Vec<IpAddr>,
        ports: [u16; 2],
        supports_rfc5780: bool,
    ) {
        for is_ipv6 in [false, true] {
            let mut addrs = Vec::new();
            for ip in ips.iter().copied().filter(|ip| ip.is_ipv6() == is_ipv6) {
                for port in ports {
                    let sa = std::net::SocketAddr::new(ip, port);
                    if port != 0 && !addrs.contains(&sa) {
                        addrs.push(sa);
                    }
                }
            }
            if addrs.is_empty() {
                continue;
            }
            addrs.sort_unstable();
            let host_norm = normalized_host(host);
            if let Some(existing) = self
                .resolved_stun_sites
                .iter_mut()
                .find(|site| normalized_host(&site.host) == host_norm && site.is_ipv6 == is_ipv6)
            {
                for addr in addrs {
                    if !existing.addrs.contains(&addr) {
                        existing.addrs.push(addr);
                    }
                }
                existing.addrs.sort_unstable();
                existing.supports_rfc5780 |= supports_rfc5780;
                if existing.id.is_empty() && !id.is_empty() {
                    existing.id = id.trim().to_owned();
                }
            } else {
                self.resolved_stun_sites.push(ResolvedStunSite {
                    id: id.trim().to_owned(),
                    host: host.to_owned(),
                    is_ipv6,
                    addrs,
                    supports_rfc5780,
                });
            }
        }
        self.resolved_stun_sites.sort_by(|a, b| {
            normalized_host(&a.host)
                .cmp(&normalized_host(&b.host))
                .then_with(|| a.is_ipv6.cmp(&b.is_ipv6))
                .then_with(|| a.addrs.cmp(&b.addrs))
        });
    }

    /// 忽略禁用端口与重复记录，保留通告顺序供步长分析。
    fn add_ports(&mut self, ip: std::net::IpAddr, ports: [u16; 2]) {
        for port in ports {
            let addr = std::net::SocketAddr::new(ip, port);
            if port != 0
                && self.stun_addrs.len() < MAX_STUN_ADDRS
                && !self.stun_addrs.contains(&addr)
            {
                self.stun_addrs.push(addr);
            }
        }
    }

    /// 将解析结果写入站点列表：先全量合并，再按 `(IP, 端口)` 排序去重并截断。
    ///
    /// 关键约束：**不能**在合并阶段按完成顺序截断，否则同一组地址在 DNS 返回顺序不同时会得出
    /// 不同子集，从而触发不必要的端点重建（审计 P1-04）。
    pub(crate) fn merge_resolved_stun_sites(&mut self, resolved: Vec<(Vec<IpAddr>, [u16; 2])>) {
        for (ips, ports) in resolved {
            for ip in ips {
                for port in ports {
                    let addr = std::net::SocketAddr::new(ip, port);
                    if port != 0 && !self.stun_addrs.contains(&addr) {
                        self.stun_addrs.push(addr);
                    }
                }
            }
        }
        self.stun_addrs.sort_unstable();
        self.stun_addrs.dedup();
        self.stun_addrs.truncate(MAX_STUN_ADDRS);
    }

    /// 对端点绑定施加独立 DNS 预算，离线时沿用国内 STUN 回退；多站点域名并发解析并使用总预算，
    /// 并同步保留每个站点的 `id`、地址族、双端口与 `supports_rfc5780` 元数据。
    pub(crate) async fn resolve_stun_host(&mut self) {
        let mut entries = self.stun_hosts.clone();
        if let Some(legacy) = self.stun_host.clone()
            && !entries.contains(&legacy)
            && entries.len() < MAX_STUN_HOSTS
        {
            entries.push(legacy);
        }
        if entries.is_empty() {
            return;
        }
        let meta_snapshot = self.stun_sites.clone();
        let resolved_named =
            resolve_hosts_with_budget_named(entries, STUN_DNS_BUDGET, |host| async move {
                let addrs = tokio::net::lookup_host((host.as_str(), 0)).await.ok()?;
                Some(addrs.map(|addr| addr.ip()).collect::<Vec<_>>())
            })
            .await;
        let mut raw_pairs = Vec::with_capacity(resolved_named.len());
        for (host, ips, ports) in resolved_named {
            let meta = meta_snapshot
                .iter()
                .find(|m| normalized_host(&m.host) == normalized_host(&host) && m.ports == ports);
            let id = meta.map(|m| m.id.as_str()).unwrap_or("");
            let rfc5780 = meta.is_some_and(|m| m.supports_rfc5780);
            self.record_resolved_site(id, &host, ips.clone(), ports, rfc5780);
            raw_pairs.push((ips, ports));
        }
        self.merge_resolved_stun_sites(raw_pairs);
    }
}

/// 在总预算内并发解析站点并保留原始主机名，供解析后回填 `supports_rfc5780` 等元数据。
pub(crate) async fn resolve_hosts_with_budget_named<F, Fut>(
    entries: Vec<(String, [u16; 2])>,
    budget: Duration,
    lookup: F,
) -> Vec<(String, Vec<IpAddr>, [u16; 2])>
where
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>> + Send,
{
    let mut tasks = tokio::task::JoinSet::new();
    for (host, ports) in entries {
        let lookup = lookup.clone();
        tasks.spawn(async move {
            let ips = lookup(host.clone()).await?;
            Some((host, ips, ports))
        });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut resolved = Vec::new();
    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(Ok(Some(value)))) => resolved.push(value),
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    tasks.abort_all();
    resolved
}

#[cfg(test)]
/// 在总预算内并发解析全部站点，并**在超时之外**累积已完成结果。
///
/// 设计原因：把累积向量放进 `timeout` 内部会让一个挂起的解析器丢弃其余已成功结果（审计 P1-03），
/// 因此每个完成的查询立即写入返回值，只有未完成的任务在截止时刻被取消。
pub(crate) async fn resolve_hosts_with_budget<F, Fut>(
    entries: Vec<(String, [u16; 2])>,
    budget: Duration,
    lookup: F,
) -> Vec<(Vec<IpAddr>, [u16; 2])>
where
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>> + Send,
{
    let mut tasks = tokio::task::JoinSet::new();
    for (host, ports) in entries {
        let lookup = lookup.clone();
        tasks.spawn(async move { lookup(host).await.map(|ips| (ips, ports)) });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut resolved = Vec::new();
    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(Ok(Some(value)))) => resolved.push(value),
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    tasks.abort_all();
    resolved
}

/// 按逐中继 QAD 状态与 Cloudflare 无 QAD 识别结果构造单条 `RelayConfig`。
///
/// 设计原因：QAD 端口只属于通告它的中继；`Unknown` 才允许 Iroh 默认端口，
/// `Disabled` 必须彻底关闭，`Configured` 只在主机一致时应用（Iroh 1.5 的 `RelayQuicConfig`
/// 只有端口字段，无法把 QAD 发往独立的 UDP 域名，因此拆分子域时宁可关闭也不打到错误主机）。
pub fn build_custom_relay_config(
    url: RelayUrl,
    hint: &CustomRelayHint,
    probed_no_qad: bool,
) -> RelayConfig {
    let cfg = build_custom_relay_config_inner(url, hint, probed_no_qad);
    match hint
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        Some(token) => cfg.with_auth_token(token.to_owned()),
        None => cfg,
    }
}

/// 按逐中继 QAD 状态构造不含鉴权令牌的单条 `RelayConfig`（鉴权由外层统一注入）。
fn build_custom_relay_config_inner(
    url: RelayUrl,
    hint: &CustomRelayHint,
    probed_no_qad: bool,
) -> RelayConfig {
    let relay_host = url.host_str().map(normalized_host);
    match hint.qad_state(url.as_str()) {
        QadState::Disabled => RelayConfig::new(url, None),
        QadState::Configured { host, port } => {
            if port == 0 {
                // 端口 0 在任何构造路径上都等同“不使用 QAD”，绝不能让 Iroh 发 UDP 0 探针。
                return RelayConfig::new(url, None);
            }
            let advertised = normalized_host(&host);
            if !advertised.is_empty() && Some(&advertised) != relay_host.as_ref() {
                warn!(
                    relay = %url, qad_host = %advertised, port,
                    "QAD 主机与中继主机不一致，Iroh 无法为独立 UDP 域名寻址，已关闭该中继的 QAD 以避免错发"
                );
                return RelayConfig::new(url, None);
            }
            let mut cfg = RelayConfig::from(url);
            if let Some(quic) = cfg.quic.as_mut() {
                quic.port = port;
            }
            cfg
        }
        QadState::Unknown => {
            if probed_no_qad || is_cloudflare_no_qad_relay(&url, None, false) {
                RelayConfig::new(url, None)
            } else {
                RelayConfig::from(url)
            }
        }
    }
}

/// 本地端点与 Home Relay 的真实连接健康快照（用于状态栏准确呈现与建链失败根因诊断）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayConnectionSnapshot {
    pub connected: bool,
    pub home_relay_url: Option<String>,
    pub last_error: Option<String>,
    pub observed_public_addrs: usize,
}

/// 读取底层 `iroh::Endpoint` 的实时 Home Relay 连接状态与真实公网直连地址数量（剔除 TUN Fake-IP）。
pub fn inspect_relay_connection(endpoint: &Endpoint) -> RelayConnectionSnapshot {
    let statuses = endpoint.home_relay_status().get();
    let connected_relay = statuses
        .iter()
        .find(|status| status.is_connected())
        .map(|status| status.url().to_string());
    let fallback_relay = statuses.first().map(|status| status.url().to_string());
    let last_error = if connected_relay.is_some() {
        None
    } else {
        statuses
            .iter()
            .find_map(|status| status.last_error().map(|err| format!("{err:#}")))
    };
    let addr = endpoint.addr();
    let observed_public_addrs = addr
        .ip_addrs()
        .filter(|sock| {
            !is_unusable_direct_ip(sock.ip())
                && matches!(
                    classify_ip_address_scope(sock.ip()),
                    IpAddressScope::GlobalUnicast
                )
        })
        .count();
    let home_relay_url = connected_relay
        .clone()
        .or(fallback_relay)
        .or_else(|| addr.relay_urls().next().map(ToString::to_string));

    RelayConnectionSnapshot {
        connected: connected_relay.is_some(),
        home_relay_url,
        last_error,
        observed_public_addrs,
    }
}

/// 根据本机中继健康度、当前策略与目标票据完整度，生成可直接指导排查的中文建链失败原因。
pub fn diagnose_connect_failure(
    policy: &RelayPolicy,
    target: &PeerAddress,
    local_relay: &RelayConnectionSnapshot,
    timed_out: bool,
    raw_error: Option<&str>,
) -> String {
    let prefix = if timed_out {
        "连接对端 Iroh 节点超时"
    } else {
        "连接对端 Iroh 节点失败"
    };
    let detail_suffix = raw_error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("（底层错误：{s}）"))
        .unwrap_or_default();

    if matches!(policy, RelayPolicy::Disabled) {
        return format!(
            "{prefix}：当前已禁用公网中继（仅允许局域网直连），跨网连接请在「快速连接」配置自建服务器/中继{detail_suffix}"
        );
    }

    if !local_relay.connected {
        let relay_kind = match policy {
            RelayPolicy::Custom(_) => "自建服务器中继",
            RelayPolicy::Disabled => "中继",
        };
        let err_hint = local_relay
            .last_error
            .as_deref()
            .map(|e| format!("：{e}"))
            .unwrap_or_default();
        return format!(
            "{prefix}：本机尚未连通{relay_kind}{err_hint}。公网跨家庭网连接需双方均连通同一套中继，请检查网络/系统代理或部署国内自建 nndesk-server 中继{detail_suffix}"
        );
    }

    let local_host = local_relay
        .home_relay_url
        .as_deref()
        .map(short_relay_host)
        .unwrap_or("已连通");

    match target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(peer_relay) => {
            let peer_host = short_relay_host(peer_relay);
            format!(
                "{prefix}（本机中继 {local_host} 已连通，对端中继 {peer_host}）：请确认对端未关闭程序、双方使用同一套中继且对端网络可访问该中继；请检查自建服务器中继端口与访问密钥配置{detail_suffix}"
            )
        }
        None => {
            format!(
                "{prefix}（本机中继 {local_host} 已连通，但目标未附带中继地址且公网 Pkarr 节点查询未命中）：请让对端刷新并重新复制最新 nnd1: 分享票据，或确认双方均已连接同一自建服务器{detail_suffix}"
            )
        }
    }
}

fn short_relay_host(url: &str) -> &str {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.trim_end_matches('/').trim_end_matches('.')
}

#[cfg(test)]
#[path = "../tests/unit/relay_policy_utils.rs"]
mod tests;
