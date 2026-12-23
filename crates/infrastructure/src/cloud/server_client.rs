//! 自建 `nndesk-server` HTTP/JSON 客户端（严格对齐 `nndesk-server/docs/api.md` v1 契约）：
//! 完整封装全部 `/api/v1/*` 端点、受控主机（`host`）与纯主控端（`controller`）角色声明、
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
    pub device_count: u64,
    #[serde(default)]
    pub controller_count: u64,
}

/// 服务端单条设备视图（`POST /devices/register`、`heartbeat`、`GET /devices`、`PATCH` 共用）。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerDeviceView {
    pub endpoint_id: String,
    pub name: String,
    /// 全局唯一自定义 ID（旧服务器不返回时为 `None`）。
    #[serde(default)]
    pub alias: Option<String>,
    pub os: String,
    #[serde(default)]
    pub role: Option<String>,
    pub favorite: bool,
    pub wol_mac: Option<String>,
    pub wol_broadcast: Option<String>,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    pub last_seen_at: String,
    pub online: bool,
    /// 设备自测到服务端的最近心跳往返延迟（毫秒）；旧服务端不返回时为 `None`。
    #[serde(default)]
    pub latency_ms: Option<u32>,
    /// 主板指纹哈希；旧服务端不返回时为 `None`。
    #[serde(default)]
    pub machine_fingerprint: Option<String>,
}

/// `GET /api/v1/devices` 响应体：
/// - `devices`：当前账号名下的受控桌面主机列表（`role = "host"`）；
/// - `controller_endpoint_ids`：当前账号名下已注册的移动端或纯主控桌面节点标识列表，
///   使用 `#[serde(default)]` 保持对未返回该字段的旧版自建服务器 100% 向后兼容。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServerDevicesListResponse {
    #[serde(default)]
    pub devices: Vec<ServerDeviceView>,
    #[serde(default)]
    pub controller_endpoint_ids: Vec<String>,
}

/// `POST /api/v1/devices/register` 请求体：
/// - `role` 为 `None` 时服务端默认按桌面受控主机（`"host"`）注册；委派服务模式下桌面主控端显式传 `Some("controller")`；
/// - `favorite` 为 `None` 时省略字段，防止覆盖云端已保存的收藏状态。
#[derive(Clone, Debug, Serialize)]
pub struct RegisterDeviceRequest {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_broadcast: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    /// 主板指纹哈希；服务端据此清理同机离线旧身份。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_fingerprint: Option<String>,
}

/// `POST /api/v1/devices/{endpoint_id}/heartbeat` 免登录心跳请求体：
/// 未登录账号的被控端凭 `X-Access-Key` 续期在线态（服务端更新 last_seen）。
#[derive(Clone, Debug, Serialize)]
pub struct UnauthHeartbeatRequest {
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    /// 上一次心跳自测的往返延迟（毫秒）；首次无测量值时省略不带。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_fingerprint: Option<String>,
}

/// `POST /api/v1/devices/heartbeat` 请求体。
#[derive(Clone, Debug, Serialize)]
pub struct HeartbeatDeviceRequest {
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    /// 上一次心跳自测的往返延迟（毫秒）；首次无测量值时省略不带。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_fingerprint: Option<String>,
}

/// `PATCH /api/v1/devices/{endpoint_id}` 请求体（仅序列化需更新的字段）。
#[derive(Clone, Debug, Default, Serialize)]
pub struct PatchDeviceRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    /// 自定义 ID：`Some(Some(alias))` 设置，`Some(None)` 清除，`None` 不修改。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_double_option"
    )]
    pub alias: Option<Option<String>>,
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

/// `GET /api/v1/resolve/{alias}` 响应体：自定义 ID 解析结果（不含直连地址，防地址泄露）。
#[derive(Clone, Debug, Deserialize)]
pub struct ResolveAliasResponse {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    pub online: bool,
    pub relay_url: Option<String>,
    pub alias: String,
    /// 设备自测到服务端的最近心跳往返延迟（毫秒）；旧服务端不返回时为 `None`。
    #[serde(default)]
    pub latency_ms: Option<u32>,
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
        let http = Client::builder()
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
    pub async fn logout(&self, server_url: &str, token: &str) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::POST,
                &format!("{base}/api/v1/auth/logout"),
                Some(token),
                None,
            )
            .await?;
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

    /// 调用 `POST /api/v1/devices/register` 幂等绑定/刷新本机设备。
    pub async fn register_device(
        &self,
        server_url: &str,
        token: &str,
        req: &RegisterDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/devices/register"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `POST /api/v1/devices/heartbeat` 续期本机在线态并上报最新可达地址，
    /// 同时实测本次请求往返毫秒耗时返回，调用方在下一次心跳以 `latency_ms` 上报
    /// （复用现有心跳，不增加请求数）。
    pub async fn heartbeat_device(
        &self,
        server_url: &str,
        token: &str,
        req: &HeartbeatDeviceRequest,
    ) -> Result<(ServerDeviceView, u32), String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let view = self
            .send_json(
                Method::POST,
                &format!("{base}/api/v1/devices/heartbeat"),
                Some(token),
                Some(req),
            )
            .await?;
        let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        Ok((view, latency_ms))
    }

    /// 调用 `POST /api/v1/devices/{endpoint_id}/heartbeat` 免登录心跳：
    /// 不带账号令牌，靠 `X-Access-Key` 头鉴权，供未登录被控端续期在线态，
    /// 使 resolve 返回的 `online` 准确。旧服务端无此接口时返回错误，调用方静默忽略。
    pub async fn unauth_heartbeat(
        &self,
        server_url: &str,
        endpoint_id: &str,
        req: &UnauthHeartbeatRequest,
    ) -> Result<(ServerDeviceView, u32), String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let view = self
            .send_json(
                Method::POST,
                &format!("{base}/api/v1/devices/{endpoint_id}/heartbeat"),
                None,
                Some(req),
            )
            .await?;
        let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        Ok((view, latency_ms))
    }

    /// 调用 `GET /api/v1/devices` 拉取当前账号名下受控主机列表（含实时 `online` 标志）与同账号主控白名单。
    pub async fn list_devices(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<ServerDevicesListResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/devices"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `PATCH /api/v1/devices/{endpoint_id}` 同步设备名称或收藏状态。
    pub async fn patch_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        req: &PatchDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::PATCH,
            &format!("{base}/api/v1/devices/{endpoint_id}"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 同 `patch_device`，但保留 HTTP 状态码（设置自定义 ID 区分 409 占用用）。
    pub async fn patch_device_checked(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        req: &PatchDeviceRequest,
    ) -> Result<ServerDeviceView, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(|message| ServerApiError {
            status: None,
            message,
        })?;
        self.send_json_checked(
            Method::PATCH,
            &format!("{base}/api/v1/devices/{endpoint_id}"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `POST /api/v1/devices/{endpoint_id}/alias/force`：验证码（服务端 access-key）正确时
    /// 强制抢占已被其他设备占用的自定义 ID；验证码错误或服务端未启用 access-key 返回 403。
    pub async fn force_set_alias(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        alias: &str,
        access_key: &str,
    ) -> Result<ServerDeviceView, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(|message| ServerApiError {
            status: None,
            message,
        })?;
        #[derive(Serialize)]
        struct ForceAliasRequest<'a> {
            alias: &'a str,
            access_key: &'a str,
        }
        self.send_json_checked(
            Method::POST,
            &format!("{base}/api/v1/devices/{endpoint_id}/alias/force"),
            Some(token),
            Some(&ForceAliasRequest { alias, access_key }),
        )
        .await
    }

    /// 调用 `POST /api/v1/devices/{endpoint_id}/alias/bind`：不登录绑定本机自定义 ID。
    ///
    /// 凭请求头 `X-Access-Key`（由 `send_json_checked` 统一带上）证明归属；服务端未配
    /// access-key 返回 403，alias 被其他设备占用返回 409，`force_access_key`（服务器验证码）
    /// 正确时强制抢占、错误返回 403。`name`/`os` 供服务端首次登记该设备时落行。
    pub async fn bind_alias(
        &self,
        server_url: &str,
        endpoint_id: &str,
        alias: &str,
        name: Option<&str>,
        os: Option<&str>,
        force_access_key: Option<&str>,
    ) -> Result<ServerDeviceView, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(|message| ServerApiError {
            status: None,
            message,
        })?;
        #[derive(Serialize)]
        struct BindAliasRequest<'a> {
            alias: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            name: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            os: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            force_access_key: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            machine_fingerprint: Option<String>,
        }
        self.send_json_checked(
            Method::POST,
            &format!("{base}/api/v1/devices/{endpoint_id}/alias/bind"),
            None,
            Some(&BindAliasRequest {
                alias,
                name,
                os,
                force_access_key,
                machine_fingerprint: crate::current_machine_fingerprint_hex(),
            }),
        )
        .await
    }

    /// 调用 `GET /api/v1/resolve/{alias}` 按自定义 ID 解析目标设备（无需登录，带访问密钥头）。
    ///
    /// 错误文案按状态码区分：404 自定义 ID 不存在、401/403 访问密钥错误、其余透传服务端中文错误；
    /// 网络层失败在 `send_json` 中统一报「无法连接自建服务器」。
    pub async fn resolve_alias(
        &self,
        server_url: &str,
        alias: &str,
    ) -> Result<ResolveAliasResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let alias = alias.trim();
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/resolve/{alias}"),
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

    /// 调用 `DELETE /api/v1/devices/{endpoint_id}`（缺省语义=登出清理）：
    /// 带 alias 的行服务端降级为无主行保留 ID 可解析，其余真删。
    /// 登出清理本机行走此路径；用户 UI 删除设备必须走 `delete_device_purge`。
    pub async fn delete_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), String> {
        self.delete_device_impl(server_url, token, endpoint_id, false)
            .await
    }

    /// 调用 `DELETE /api/v1/devices/{endpoint_id}?purge=true`（用户 UI 删除设备）：
    /// 服务端真删整行，自定义 ID 随之不可解析，不降级无主行。
    pub async fn delete_device_purge(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), String> {
        self.delete_device_impl(server_url, token, endpoint_id, true)
            .await
    }

    /// DELETE 设备共享实现：`purge` 决定是否带 `?purge=true` 真删。
    async fn delete_device_impl(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        purge: bool,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let query = if purge { "?purge=true" } else { "" };
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::DELETE,
                &format!("{base}/api/v1/devices/{endpoint_id}{query}"),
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
            message: format!("无法连接自建服务器：{err}"),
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

        serde_json::from_slice(&bytes).map_err(|err| ServerApiError {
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

/// 判断服务端设备条目是否属于纯主控端（`role == "controller"` 或移动端系统 `android` / `ios`），
/// 防止异常或全量响应中的不可被控主控节点混入桌面受控主机设备簿。
pub fn is_controller_device_view(view: &ServerDeviceView) -> bool {
    if view
        .role
        .as_deref()
        .is_some_and(|role| role.trim().eq_ignore_ascii_case("controller"))
    {
        return true;
    }
    matches!(
        view.os.trim().to_ascii_lowercase().as_str(),
        "android" | "ios"
    )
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
