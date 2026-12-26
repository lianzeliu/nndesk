//! 自建 `nndesk-server` HTTP/JSON 客户端（严格对齐 `nndesk-server/docs/api.md` v1 契约）：
//! 机器以主板指纹为唯一同步主键（旧 devices/register/heartbeat 协议已删、不兼容）、
//! 统一中文错误解包与超时控制，严禁伪造响应或泄露明文凭据。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use nndesk_domain::DeviceOs;
use reqwest::{
    Client, Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Serialize};

const DEFAULT_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(6);

/// 拼出错误与底层原因链：reqwest 顶层文案只有「error sending request」，
/// DNS 失败、连接拒绝、超时全长一个样，带上 source 才能从截图定界。
fn error_with_source(err: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        message.push_str(&format!("（{cause}）"));
        source = cause.source();
    }
    message
}

/// 自建服务器 API 结构化错误：保留 HTTP 状态码，供上层区分 409 占用等情形，不靠匹配文案。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerApiError {
    pub status: Option<u16>,
    pub message: String,
}

impl std::fmt::Display for ServerApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// NAT 发现 v2 单个 STUN 观测站点。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StunSiteDiscovery {
    #[serde(default)]
    pub id: String,
    pub host: String,
    #[serde(default)]
    pub ports: [u16; 2],
    #[serde(default)]
    pub supports_rfc5780: bool,
}

/// NAT 发现 v2 与具体中继 URL 绑定的 QAD 端点。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QadEndpointDiscovery {
    pub relay_url: String,
    pub host: String,
    pub port: u16,
}

/// `GET /api/v1/health` 的可选 `nat_discovery` v2 扩展；旧服务器缺失时回退 legacy 字段。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NatDiscovery {
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub stun_sites: Vec<StunSiteDiscovery>,
    #[serde(default)]
    pub qad: Vec<QadEndpointDiscovery>,
}

impl NatDiscovery {
    /// 仅接受已确认的契约版本 2；未知版本按缺失处理并回退 legacy 字段。
    pub const fn is_v2(&self) -> bool {
        self.version == 2
    }

    /// 返回匹配指定中继 URL 的 QAD 端点（忽略尾部斜杠与大小写差异）。
    pub fn qad_for_relay(&self, relay_url: &str) -> Option<&QadEndpointDiscovery> {
        if !self.is_v2() {
            return None;
        }
        let target = relay_url.trim().trim_end_matches('/');
        self.qad.iter().find(|entry| {
            entry
                .relay_url
                .trim()
                .trim_end_matches('/')
                .eq_ignore_ascii_case(target)
        })
    }
}

/// `GET /api/v1/health` 响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerHealthResponse {
    pub status: String,
    pub version: String,
    pub relay_url: Option<String>,
    pub embedded_relay_enabled: bool,
    pub registration_mode: String,
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    #[serde(default)]
    pub relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub nat_discovery: Option<NatDiscovery>,
}

impl ServerHealthResponse {
    /// 解析该健康响应针对指定中继 URL 的有效 QAD UDP 端口：v2 qad 优先，其次 legacy `relay_quic_port`。
    pub fn effective_qad_port_for(&self, relay_url: &str) -> Option<u16> {
        self.nat_discovery
            .as_ref()
            .and_then(|discovery| discovery.qad_for_relay(relay_url))
            .map(|entry| entry.port)
            .or(self.relay_quic_port)
    }
}

/// 将服务器通告的 STUN 站点（v2 优先，legacy 回退）写入中继提示；语义与传输层解耦。
pub fn collect_stun_sites_for_hint(
    health: &ServerHealthResponse,
    relay_url: Option<&str>,
) -> Vec<(String, [u16; 2])> {
    let mut sites = Vec::new();
    if let Some(discovery) = &health.nat_discovery
        && discovery.is_v2()
    {
        for site in discovery.stun_sites.iter().take(8) {
            let host = site.host.trim();
            if !host.is_empty() && site.ports.iter().any(|port| *port != 0) {
                sites.push((host.to_owned(), site.ports));
            }
        }
    }
    if sites.is_empty()
        && let Some(ports) = health.relay_stun_ports
        && let Some(url) = relay_url
        && let Ok(parsed) = RelayHostOnly::parse(url)
    {
        sites.push((parsed, ports));
    }
    sites
}

/// 仅提取中继 URL 主机，不引入 HTTP 客户端的额外依赖。
struct RelayHostOnly;

impl RelayHostOnly {
    fn parse(url: &str) -> Result<String, ()> {
        let trimmed = url.trim();
        let without_scheme = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .ok_or(())?;
        let authority = without_scheme.split('/').next().ok_or(())?;
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = if host.starts_with('[') {
            host.split(']').next().ok_or(())?.trim_start_matches('[')
        } else {
            host.split(':').next().unwrap_or(host)
        };
        if host.is_empty() {
            Err(())
        } else {
            Ok(host.to_owned())
        }
    }
}

/// 将服务端通告的 PEM 证书链解析为 X.509 DER 字节列表，供 `CustomRelayHint` 做 QAD 证书固定（跳过畸形块、绝不 panic）。
pub fn parse_pem_certs_to_der(pem: Option<&str>) -> Vec<Vec<u8>> {
    let Some(raw) = pem.map(str::trim).filter(|text| !text.is_empty()) else {
        return Vec::new();
    };
    CertificateDer::pem_slice_iter(raw.as_bytes())
        .filter_map(Result::ok)
        .map(|cert| cert.as_ref().to_vec())
        .collect()
}

/// 账号登录/注册返回的精简用户概要。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerUserView {
    pub id: String,
    pub username: String,
}

/// `POST /api/v1/auth/{register,login}` 成功响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerAuthResponse {
    pub token: String,
    pub expires_at: String,
    pub user: ServerUserView,
}

/// `GET /api/v1/auth/me` 响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerMeResponse {
    pub id: String,
    pub username: String,
    #[serde(default)]
    pub device_count: u64,
}

/// 服务端单台机器视图（`report` / `GET /machines` / `PATCH` / `PUT alias` 共用）。
/// `fingerprint` 为同步主键（主板指纹，读不到时客户端回退 `ep:{endpoint_id}`）。
#[derive(Clone, Debug, Deserialize)]
pub struct MachineView {
    pub fingerprint: String,
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub wol_mac: Option<String>,
    #[serde(default)]
    pub wol_broadcast: Option<String>,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(default)]
    pub latency_ms: Option<u32>,
    #[serde(default)]
    pub last_seen_at: String,
    #[serde(default)]
    pub online: bool,
    /// 该机器当前是否登录本账号；`false` 表示已退出账号（其他端凭 alias 移入「其他设备」）。
    /// 旧服务端不带此字段时默认 `true`，保持原同步集行为不误分区。
    #[serde(default = "default_logged_in")]
    pub logged_in: bool,
}

/// 旧服务端机器视图缺失 `logged_in` 时的默认值：视为已登录，兼容旧协议。
fn default_logged_in() -> bool {
    true
}

/// `GET /api/v1/machines` 响应体：账号机器列表 + 同账号免密主控 endpoint 白名单。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct MachinesListResponse {
    #[serde(default)]
    pub machines: Vec<MachineView>,
    #[serde(default)]
    pub trusted_endpoint_ids: Vec<String>,
}

/// `POST /api/v1/machines/report` 请求体（Bearer，已登录本机上报/心跳）。
#[derive(Clone, Debug, Serialize)]
pub struct ReportMachineRequest {
    pub fingerprint: String,
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    /// 上一次上报自测的往返延迟（毫秒）；首次无测量值时省略不带。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
}

/// `POST /api/v1/machines/report` 与 `PUT .../alias` 响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct MachineResponse {
    pub machine: MachineView,
}

/// `POST /api/v1/machines/endpoint` 请求体（access-key，未登录被控心跳刷新地址；
/// 服务端无此机器行时 no-op，不建行、不回 alias）。
#[derive(Clone, Debug, Serialize)]
pub struct ReportEndpointRequest {
    pub fingerprint: String,
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// `PATCH /api/v1/machines/{fingerprint}` 请求体（仅序列化需更新的字段；
/// WoL 三态：外层 `Some(None)` 输出 `null` 清除，`None` 不修改）。
#[derive(Clone, Debug, Default, Serialize)]
pub struct PatchMachineRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_double_option"
    )]
    pub wol_mac: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_double_option"
    )]
    pub wol_broadcast: Option<Option<String>>,
}

/// 序列化三态可选字段：外层 `Some` 时内层 `None` 输出 JSON `null` 以便服务端清除。
fn serialize_double_option<S>(
    value: &Option<Option<String>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(inner) => serializer.serialize_some(inner),
        None => serializer.serialize_none(),
    }
}

/// `GET /api/v1/resolve/{alias}` 响应体：自定义 ID 解析结果（含直连地址，连接直连优先）。
#[derive(Clone, Debug, Deserialize)]
pub struct ResolveAliasResponse {
    pub alias: String,
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub last_seen_at: String,
}

/// `force=false` 时省略字段，请求体保持最小契约形态。
fn is_false(value: &bool) -> bool {
    !*value
}

/// 路径段百分号编码：指纹回退值含 `:`、alias 可能含保留字符，必须编码后再拼 URL。
pub fn encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.trim().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Serialize)]
struct AuthRequest<'a> {
    username: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct ApiErrorEnvelope {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
struct ApiErrorDetail {
    code: String,
    message: String,
    retry_after_secs: Option<u64>,
}

/// 面向自建 `nndesk-server` 的异步 HTTP 客户端（复用内部连接池与 TLS 配置）。
#[derive(Clone)]
pub struct ServerApiClient {
    http: Client,
    /// 服务器访问密钥（共享状态，设置页保存后热更新）；为空时请求不带 `X-Access-Key` 头。
    access_key: Arc<RwLock<Option<String>>>,
}

impl ServerApiClient {
    /// 创建带快速建连与请求超时的 HTTP 客户端（确保进程已安装 `ring` rustls 加密提供者）。
    pub fn new() -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // 自建服务器一律直连：reqwest 默认吃系统/环境代理，代理软件没开或
        // 规则把 DDNS 域名吞掉时同步直接连接层失败，浏览器却正常。
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(DEFAULT_HTTP_CONNECT_TIMEOUT)
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|err| format!("初始化 HTTP 客户端失败：{err}"))?;
        Ok(Self {
            http,
            access_key: Arc::new(RwLock::new(None)),
        })
    }

    /// 热更新服务器访问密钥：空白折叠为 `None`（不发送 `X-Access-Key` 头）。
    pub fn set_access_key(&self, key: Option<&str>) {
        let normalized = key
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Ok(mut guard) = self.access_key.write() {
            *guard = normalized;
        }
    }

    /// 是否已配置访问密钥；未配置时调用方应跳过心跳/注册重试，避免空密钥刷服务端日志。
    pub fn has_access_key(&self) -> bool {
        self.access_key_snapshot().is_some()
    }

    /// 判断候选密钥（空白折叠为未配置）与当前已配置密钥是否相同，
    /// 供上层只在密钥真正变更（尤其空→非空）时触发一次自动同步，避免重复保存反复注册。
    pub fn access_key_equals(&self, candidate: Option<&str>) -> bool {
        let normalized = candidate
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        self.access_key_snapshot() == normalized
    }

    /// 读取当前访问密钥快照（仅供请求组装，不落日志）。
    fn access_key_snapshot(&self) -> Option<String> {
        self.access_key.read().ok().and_then(|guard| guard.clone())
    }

    /// 规范化并校验服务器基础 URL（仅允许 `http://` 或 `https://`，自动剥离尾部斜杠）。
    pub fn normalize_base_url(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("请先填写自建服务器地址（例如 https://desk.example.com）".to_owned());
        }
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err("服务器地址必须以 http:// 或 https:// 开头".to_owned());
        }
        Ok(trimmed.to_owned())
    }

    /// 探测 `GET /api/v1/health`，返回健康信息与实测往返毫秒耗时。
    pub async fn health(&self, server_url: &str) -> Result<(ServerHealthResponse, u32), String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let resp: ServerHealthResponse = self
            .send_json::<(), _>(Method::GET, &format!("{base}/api/v1/health"), None, None)
            .await?;
        let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        Ok((resp, latency_ms))
    }

    /// 调用 `POST /api/v1/auth/register` 注册新账号并返回会话令牌。
    pub async fn register(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<ServerAuthResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let body = AuthRequest {
            username: username.trim(),
            password,
        };
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/auth/register"),
            None,
            Some(&body),
        )
        .await
    }

    /// 调用 `POST /api/v1/auth/login` 登录并获取会话令牌。
    pub async fn login(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<ServerAuthResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let body = AuthRequest {
            username: username.trim(),
            password,
        };
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/auth/login"),
            None,
            Some(&body),
        )
        .await
    }

    /// 调用 `POST /api/v1/auth/logout` 吊销当前 Bearer 令牌。
    /// 带本机主板指纹时以 JSON body 标记本机机器已退出账号（其他端据此分区）；
    /// 指纹读不到时不带 body，照常登出、服务端只吊销令牌。
    pub async fn logout(
        &self,
        server_url: &str,
        token: &str,
        fingerprint: Option<&str>,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let url = format!("{base}/api/v1/auth/logout");
        match fingerprint.map(str::trim).filter(|fp| !fp.is_empty()) {
            Some(fingerprint) => {
                #[derive(Serialize)]
                struct LogoutRequest<'a> {
                    fingerprint: &'a str,
                }
                let _: serde_json::Value = self
                    .send_json(
                        Method::POST,
                        &url,
                        Some(token),
                        Some(&LogoutRequest { fingerprint }),
                    )
                    .await?;
            }
            None => {
                let _: serde_json::Value = self
                    .send_json::<(), _>(Method::POST, &url, Some(token), None)
                    .await?;
            }
        }
        Ok(())
    }

    /// 调用 `GET /api/v1/auth/me` 校验当前令牌有效性并获取账号概要。
    pub async fn me(&self, server_url: &str, token: &str) -> Result<ServerMeResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/auth/me"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `POST /api/v1/machines/report`（Bearer）：已登录本机上报/心跳，
    /// 返回服务端机器视图（含 alias 回填）与本次实测往返毫秒。
    pub async fn report_machine(
        &self,
        server_url: &str,
        token: &str,
        req: &ReportMachineRequest,
    ) -> Result<(MachineView, u32), String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let resp: MachineResponse = self
            .send_json(
                Method::POST,
                &format!("{base}/api/v1/machines/report"),
                Some(token),
                Some(req),
            )
            .await?;
        let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        Ok((resp.machine, latency_ms))
    }

    /// 调用 `POST /api/v1/machines/endpoint`（access-key）：未登录被控心跳刷新地址，
    /// 服务端无行时 no-op。返回本次实测往返毫秒。
    pub async fn report_endpoint(
        &self,
        server_url: &str,
        req: &ReportEndpointRequest,
    ) -> Result<u32, String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let _: serde_json::Value = self
            .send_json(
                Method::POST,
                &format!("{base}/api/v1/machines/endpoint"),
                None,
                Some(req),
            )
            .await?;
        Ok(started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32)
    }

    /// 调用 `GET /api/v1/machines`（Bearer）拉取账号机器列表与免密白名单。
    pub async fn list_machines(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<MachinesListResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/machines"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `PATCH /api/v1/machines/{fingerprint}` 同步改名/收藏/WoL。
    pub async fn patch_machine(
        &self,
        server_url: &str,
        token: &str,
        fingerprint: &str,
        req: &PatchMachineRequest,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let fp = encode_path_segment(fingerprint);
        // 契约未规定 PATCH 返回体：按任意 JSON/空体容错，成功以 HTTP 状态为准。
        let _: serde_json::Value = self
            .send_json(
                Method::PATCH,
                &format!("{base}/api/v1/machines/{fp}"),
                Some(token),
                Some(req),
            )
            .await?;
        Ok(())
    }

    /// 调用 `DELETE /api/v1/machines/{fingerprint}` 真删机器行（alias 随之不可解析）。
    pub async fn delete_machine(
        &self,
        server_url: &str,
        token: &str,
        fingerprint: &str,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let fp = encode_path_segment(fingerprint);
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::DELETE,
                &format!("{base}/api/v1/machines/{fp}"),
                Some(token),
                None,
            )
            .await?;
        Ok(())
    }

    /// 调用 `PUT /api/v1/machines/{fingerprint}/alias` 设置/清除本机自定义 ID；
    /// 被占返回 409（保留状态码供 UI 弹强抢），`force` 时带验证码（access key）强抢。
    /// 手动设与当前相同的 ID 服务端应直接成功。
    pub async fn set_machine_alias(
        &self,
        server_url: &str,
        token: &str,
        fingerprint: &str,
        alias: Option<&str>,
        force: bool,
        verification_code: Option<&str>,
    ) -> Result<MachineView, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(|message| ServerApiError {
            status: None,
            message,
        })?;
        #[derive(Serialize)]
        struct AliasRequest<'a> {
            alias: Option<&'a str>,
            #[serde(skip_serializing_if = "is_false")]
            force: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            verification_code: Option<&'a str>,
        }
        let fp = encode_path_segment(fingerprint);
        let resp: MachineResponse = self
            .send_json_checked(
                Method::PUT,
                &format!("{base}/api/v1/machines/{fp}/alias"),
                Some(token),
                Some(&AliasRequest {
                    alias,
                    force,
                    verification_code,
                }),
            )
            .await?;
        Ok(resp.machine)
    }

    /// 调用 `GET /api/v1/machines/{fingerprint}/alias`（仅 access-key，只读）：
    /// 查指向本机指纹的自定义 ID。删配置未登录时界面据此显示老 ID
    /// （老 ID 实际还能连）；无 ID 返回 `None`。
    pub async fn machine_alias(
        &self,
        server_url: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, String> {
        let base = Self::normalize_base_url(server_url)?;
        let fp = encode_path_segment(fingerprint);
        #[derive(Deserialize)]
        struct AliasResponse {
            alias: Option<String>,
        }
        let resp: AliasResponse = self
            .send_json::<(), _>(
                Method::GET,
                &format!("{base}/api/v1/machines/{fp}/alias"),
                None,
                None,
            )
            .await?;
        Ok(resp
            .alias
            .map(|alias| alias.trim().to_ascii_lowercase())
            .filter(|alias| !alias.is_empty()))
    }

    /// 调用 `GET /api/v1/resolve/{alias}` 按自定义 ID 解析目标机器（access-key）。
    /// 解析失败明确报错（404 不存在、401/403 密钥错误），调用方不得死磕缓存 endpoint。
    pub async fn resolve_alias(
        &self,
        server_url: &str,
        alias: &str,
    ) -> Result<ResolveAliasResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let alias = alias.trim();
        let encoded = encode_path_segment(alias);
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/resolve/{encoded}"),
            None,
            None,
        )
        .await
        .map_err(|err| {
            if err.contains("HTTP 404") || err.contains("not_found") {
                format!("自定义 ID「{alias}」不存在，请确认输入或让对端先设置自定义 ID")
            } else if err.contains("HTTP 401")
                || err.contains("HTTP 403")
                || err.contains("access_key")
            {
                "服务器访问密钥错误，请在「快速连接」核对访问密钥".to_owned()
            } else {
                err
            }
        })
    }

    /// 调用 `POST /api/v1/trust/report`（Bearer）登记本机主控 endpoint 进同账号免密白名单。
    pub async fn report_trust(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        #[derive(Serialize)]
        struct TrustRequest<'a> {
            endpoint_id: &'a str,
        }
        let _: serde_json::Value = self
            .send_json(
                Method::POST,
                &format!("{base}/api/v1/trust/report"),
                Some(token),
                Some(&TrustRequest { endpoint_id }),
            )
            .await?;
        Ok(())
    }

    /// 调用 `DELETE /api/v1/trust/{endpoint_id}`（Bearer）撤销本机免密登记（登出时）。
    pub async fn delete_trust(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let ep = encode_path_segment(endpoint_id);
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::DELETE,
                &format!("{base}/api/v1/trust/{ep}"),
                Some(token),
                None,
            )
            .await?;
        Ok(())
    }

    /// 统一发送 JSON 请求并按 `docs/api.md` 错误协议解析可读中文错误。
    async fn send_json<B, R>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<R, String>
    where
        B: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        self.send_json_checked(method, url, bearer_token, body)
            .await
            .map_err(|err| err.message)
    }

    /// 同 `send_json`，但错误保留 HTTP 状态码。
    async fn send_json_checked<B, R>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<R, ServerApiError>
    where
        B: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        let mut req = self.http.request(method, url);
        if let Some(key) = self.access_key_snapshot() {
            req = req.header("X-Access-Key", key);
        }
        if let Some(token) = bearer_token {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(payload) = body {
            let encoded = serde_json::to_vec(payload).map_err(|err| ServerApiError {
                status: None,
                message: format!("序列化请求体失败：{err}"),
            })?;
            req = req
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(encoded);
        }

        let response = req.send().await.map_err(|err| ServerApiError {
            status: None,
            message: format!("无法连接自建服务器：{}", error_with_source(&err)),
        })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| ServerApiError {
            status: Some(status.as_u16()),
            message: format!("读取服务器响应失败：{err}"),
        })?;

        if !status.is_success() {
            return Err(ServerApiError {
                status: Some(status.as_u16()),
                message: format_server_error(status, &bytes),
            });
        }

        // DELETE/trust 等端点可能返回 204 空体：按 JSON null 解包，不误报解析失败。
        let payload: &[u8] = if bytes.is_empty() { b"null" } else { &bytes };
        serde_json::from_slice(payload).map_err(|err| ServerApiError {
            status: Some(status.as_u16()),
            message: format!(
                "解析服务器 JSON 响应失败（HTTP {}）：{err}",
                status.as_u16()
            ),
        })
    }
}

/// 将领域 `DeviceOs` 转换为 `nndesk-server` API 约定的小写枚举字符串。
pub const fn device_os_to_api(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "windows",
        DeviceOs::MacOs => "macos",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    }
}

/// 将 `nndesk-server` 返回的 `os` 字符串解析为领域 `DeviceOs`。
pub fn api_to_device_os(raw: &str) -> DeviceOs {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" => DeviceOs::Windows,
        "macos" | "darwin" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    }
}

/// 解析 `nndesk-server` 统一错误结构，保留防爆破 `retry_after_secs` 与可读中文说明。
fn format_server_error(status: StatusCode, body: &[u8]) -> String {
    if let Ok(env) = serde_json::from_slice::<ApiErrorEnvelope>(body) {
        if let Some(retry) = env.error.retry_after_secs {
            return format!(
                "{}（错误码：{}，请 {} 秒后重试）",
                env.error.message, env.error.code, retry
            );
        }
        return format!("{}（{}）", env.error.message, env.error.code);
    }
    format!("自建服务器返回异常状态 HTTP {}", status.as_u16())
}
