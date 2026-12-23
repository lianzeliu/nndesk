//! 自建服务器账号与机器同步管理器（`AccountSyncManager`）：
//! 本机身份=主板指纹一台机器一行；登录后 trust/report 本机主控 endpoint、
//! machines/report 本机机器、GET machines 按指纹同步列表，15s 周期同此。
//! 未登录被控心跳只由系统服务走 machines/endpoint，桌面主界面不冒用被控身份。
//!
//! @author kongweiguang

#[path = "account_sync_relay.rs"]
mod relay;
#[path = "account_sync_tasks.rs"]
mod tasks;
pub use relay::extract_startup_custom_relay_hint;
#[path = "account_sync_trust.rs"]
mod trust;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::{AppSettings, SecretVault},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_infrastructure::{EncryptedSecretVault, SqliteDeviceRepository, TomlSettingsStore};
use nndesk_transport::IrohTransportEndpoint;
use nndesk_ui::{AccountSessionSnapshot, ServerProbeResult};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    server_client::{
        MachineView, PatchMachineRequest, ReportMachineRequest, ServerApiClient, device_os_to_api,
    },
    service_host_client::ServiceHostClient,
    shared_peer::{current_device_os, resolve_effective_device_name},
};

pub(crate) const ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
/// 显式注销后若无法删除 Vault 条目，则回写该墓碑标记覆盖旧凭据，确保下次启动不会静默恢复已注销会话。
pub(crate) const ACCOUNT_SESSION_LOGOUT_MARKER_JSON: &[u8] = br#"{"state":"logged_out"}"#;
pub(crate) const HEARTBEAT_INTERVAL: Duration =
    Duration::from_secs(nndesk_domain::ONLINE_HEARTBEAT_SECS);

/// 判断 Vault 原始字节是否为显式注销墓碑标记；仅接受固定 state 字符串，避免误判正常会话 JSON。
fn is_logged_out_session_marker(raw: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("state")
                .and_then(|state| state.as_str())
                .map(str::to_owned)
        })
        .is_some_and(|state| state == "logged_out")
}

/// 统一解码 Vault 中的账号会话文本，供启动恢复与服务配置移交共用。
/// 空白内容及显式注销墓碑返回 `Ok(None)`；非法 UTF-8 返回错误，调用方不得把它降级成清除或非法 `Set`。
pub(crate) fn decode_stored_account_session_json(raw: &[u8]) -> Result<Option<String>, String> {
    if raw.is_empty() || is_logged_out_session_marker(raw) {
        return Ok(None);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|err| format!("加密 Vault 云端会话不是有效 UTF-8：{err}"))?
        .to_owned();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

/// 加密存储在 `EncryptedSecretVault` 中的持久化账号会话凭据（新增字段使用 `serde(default)` 兼容旧版本）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredAccountSession {
    pub(crate) server_url: String,
    pub(crate) username: String,
    pub(crate) token: String,
    pub(crate) relay_url: Option<String>,
    #[serde(default)]
    pub(crate) relay_quic_port: Option<u16>,
    #[serde(default)]
    pub(crate) relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub(crate) relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub(crate) nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

/// 最近一次从 `/api/v1/health` 发现的自建中继元信息（含 QAD UDP 端口与证书固定 PEM）。
#[derive(Clone, Debug, Default)]
pub(crate) struct DiscoveredRelayInfo {
    pub(crate) relay_url: Option<String>,
    pub(crate) relay_stun_ports: Option<[u16; 2]>,
    pub(crate) relay_quic_port: Option<u16>,
    pub(crate) relay_quic_cert_pem: Option<String>,
    pub(crate) nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

/// 账号同步运行时共享内存状态。
#[derive(Default)]
pub(crate) struct AccountRuntimeState {
    pub(crate) session: Option<StoredAccountSession>,
    pub(crate) discovered_relay: DiscoveredRelayInfo,
    pub(crate) last_synced_at: Option<String>,
    pub(crate) last_synced_instant: Option<Instant>,
    pub(crate) last_sync_count: usize,
    pub(crate) peer_hints: HashMap<String, PeerAddress>,
    pub(crate) synced_endpoints: Vec<EndpointIdentity>,
    /// 同步集 endpoint -> 机器指纹（改名/收藏/WoL/删除回写按指纹寻址）。
    pub(crate) fingerprint_by_endpoint: HashMap<String, String>,
    /// report/列表回填的本机自定义 ID（服务端本机机器 alias），供主页显示刷新。
    pub(crate) local_custom_alias: Option<String>,
    pub(crate) trusted_endpoints: Vec<EndpointIdentity>,
    /// 最近一次同步失败文案，界面展示不吞错；成功后清空。
    pub(crate) sync_error: Option<String>,
    /// 上一次 machines/report 实测往返延迟，下一次上报带回。
    pub(crate) last_latency_ms: Option<u32>,
}

/// 桌面端自建服务器账号、15s 心跳与同账号免 PIN 信任协调器。
pub struct AccountSyncManager {
    pub(crate) api: ServerApiClient,
    pub(crate) runtime_handle: tokio::runtime::Handle,
    pub(crate) vault: Arc<EncryptedSecretVault>,
    pub(crate) device_repo: Arc<SqliteDeviceRepository>,
    pub(crate) settings_store: Arc<TomlSettingsStore>,
    pub(crate) cached_settings: Arc<Mutex<AppSettings>>,
    pub(crate) endpoint: Arc<IrohTransportEndpoint>,
    pub(crate) host_orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) service_host: Option<Arc<ServiceHostClient>>,
    pub(crate) state: Mutex<AccountRuntimeState>,
    pub(crate) base_policy: Mutex<AccessPolicy>,
    pub(crate) allow_same_account: Mutex<bool>,
    pub(crate) device_name: Mutex<String>,
    pub(crate) sync_lock: AsyncMutex<()>,
    /// 串行化 `base_policy` / `allow_same_account` 更新与向 `host_orchestrator` 发布有效策略，
    /// 避免并发云端同步与本地开关竞态导致已关闭的 `allow_incoming` 被旧策略覆盖。
    pub(crate) policy_apply_lock: Mutex<()>,
    pub(crate) heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
    /// 偏好中的自建服务器地址（未登录解析 ID 的回退地址）。
    pub(crate) preferred_server_url: Mutex<Option<String>>,
    /// SMBIOS 主板指纹是否可读（构造时探测一次）；不可读时界面常驻提示。
    pub(crate) smbios_ok: bool,
    /// 单调递增的登录会话代次；仅在 `session_op_lock` 保护下切换会话或清理时推进，
    /// 防止旧登录/心跳/预检任务收到的延迟 `401 unauthorized` 误清空更新的登录态。
    pub(crate) session_generation: AtomicU64,
    /// 串行化账号会话 Vault 读写、状态切换与本地清理，与 `sync_lock` 保持零交叉加锁。
    pub(crate) session_op_lock: AsyncMutex<()>,
}

/// 构造 `AccountSyncManager` 的结构化初始化参数，保持装配清晰无位置歧义。
pub struct AccountSyncInit {
    pub runtime_handle: tokio::runtime::Handle,
    pub vault: Arc<EncryptedSecretVault>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub cached_settings: Arc<Mutex<AppSettings>>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    pub initial_policy: AccessPolicy,
    pub allow_same_account: bool,
    pub device_name: String,
    pub service_host: Option<Arc<ServiceHostClient>>,
}

impl AccountSyncManager {
    /// 构造账号同步管理器（尚未发起网络请求，随后通过 `restore_saved_session` 按需恢复登录态）。
    pub fn new(init: AccountSyncInit) -> Result<Arc<Self>, String> {
        let clean_name = resolve_effective_device_name(&init.device_name);
        init.host_orchestrator.update_host_name(&clean_name);
        let mgr = Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle: init.runtime_handle,
            vault: init.vault,
            device_repo: init.device_repo,
            settings_store: init.settings_store,
            cached_settings: init.cached_settings,
            endpoint: init.endpoint,
            host_orchestrator: init.host_orchestrator,
            service_host: init.service_host,
            state: Mutex::new(AccountRuntimeState::default()),
            base_policy: Mutex::new(init.initial_policy),
            allow_same_account: Mutex::new(init.allow_same_account),
            device_name: Mutex::new(clean_name),
            sync_lock: AsyncMutex::new(()),
            policy_apply_lock: Mutex::new(()),
            heartbeat_cancel: AsyncMutex::new(None),
            preferred_server_url: Mutex::new(None),
            smbios_ok: nndesk_infrastructure::resolve_machine_identity(
                nndesk_infrastructure::current_machine_fingerprint_hex(),
                "probe",
            )
            .smbios_ok,
            session_generation: AtomicU64::new(0),
            session_op_lock: AsyncMutex::new(()),
        });
        if !mgr.smbios_ok {
            // 明确日志+界面提示，不静默回退 ep: 指纹。
            let _ = mgr.local_identity();
        }
        Ok(mgr)
    }

    /// 本机被控 endpoint：委派模式为系统服务 H，单进程为桌面自身。
    /// 机器行 endpoint 必须用它，绝不用桌面主控 V 覆盖（V 只进 trust 白名单）。
    pub(crate) fn effective_host_endpoint(&self) -> EndpointIdentity {
        self.service_host
            .as_ref()
            .map(|svc| svc.endpoint_id())
            .unwrap_or_else(|| self.endpoint.local_endpoint_id())
    }

    /// 本机同步身份（主板指纹；SMBIOS 失败回退 `ep:{被控endpoint}` 并告警）。
    pub(crate) fn local_identity(&self) -> nndesk_infrastructure::MachineIdentity {
        nndesk_infrastructure::local_machine_identity(self.effective_host_endpoint().as_str())
    }

    /// 主板指纹读取失败的界面提示文案（可读时为 `None`）。
    pub(crate) fn fingerprint_warning(&self) -> Option<String> {
        if self.smbios_ok {
            None
        } else {
            Some(nndesk_infrastructure::MACHINE_FINGERPRINT_FALLBACK_WARNING.to_owned())
        }
    }

    /// 记录/清除同步失败文案供界面展示（同步失败不吞）。
    pub(crate) fn record_sync_error(&self, err: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sync_error = err;
    }

    /// 启动时从 `EncryptedSecretVault` 静默恢复已保存的账号会话，刷新健康检查 QAD 提示并启动 15s 心跳。
    ///
    /// 设计约束：加载与写入内存会话在 `session_op_lock` 下推进 `session_generation` 并清除旧动态信任；
    /// 显式注销墓碑直接跳过恢复；等待 `api.me`/`health` 后若代次已变化则放弃过期覆盖。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let (stored, expected_gen) = {
            let _op_guard = self.session_op_lock.lock().await;
            let Ok(Some(raw)) = self.vault.load_secret(ACCOUNT_SESSION_VAULT_KEY).await else {
                return;
            };
            let decoded = match decode_stored_account_session_json(&raw) {
                Ok(Some(text)) => text,
                Ok(None) => {
                    debug!("本地 Vault 没有可恢复的账号会话（空值或显式注销标记）");
                    return;
                }
                Err(err) => {
                    warn!("解码加密 Vault 云端会话失败，已忽略并保持离线模式：{err}");
                    return;
                }
            };
            let Ok(stored) = serde_json::from_str::<StoredAccountSession>(&decoded) else {
                warn!("加密 Vault 中的账号会话 JSON 已损坏，已忽略并保持离线模式");
                return;
            };
            let next_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if guard.session.is_some() {
                    return;
                }
                guard.discovered_relay = DiscoveredRelayInfo {
                    relay_url: stored.relay_url.clone(),
                    relay_quic_port: stored.relay_quic_port,
                    relay_stun_ports: stored.relay_stun_ports,
                    relay_quic_cert_pem: stored.relay_quic_cert_pem.clone(),
                    nat_discovery: stored.nat_discovery.clone(),
                };
                guard.session = Some(stored.clone());
                guard.local_custom_alias = None;
                guard.last_synced_at = None;
                guard.last_synced_instant = None;
                guard.last_sync_count = 0;
                guard.peer_hints.clear();
                guard.synced_endpoints.clear();
                guard.fingerprint_by_endpoint.clear();
                guard.trusted_endpoints.clear();
                guard.sync_error = None;
                self.session_generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            // 安装会话后立即重算策略，清除上一次登录遗留的动态同账号信任。
            if let Err(err) = self.apply_effective_access_policy() {
                warn!("恢复账号会话后清理旧动态信任策略失败：{err}");
            }
            (stored, next_gen)
        };
        if !self.access_key_configured() {
            // 空密钥自动路径全不发请求：保留会话，填好密钥后立即同步。
            self.record_sync_error(Some("未配置访问密钥，填好后自动同步".to_owned()));
            self.push_current_session_to_service_host();
            return;
        }
        match self.api.me(&stored.server_url, &stored.token).await {
            Ok(me) => {
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    debug!("账号会话在启动恢复期间已被新登录或注销替代，忽略过期的恢复响应");
                    return;
                }
                info!(username = %me.username, "已自动恢复自建服务器账号登录态");
                if let Ok((health, _)) = self.api.health(&stored.server_url).await {
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                    if !self.record_discovered_health_if_generation(expected_gen, &health) {
                        return;
                    }
                    self.update_session_relay_metadata_and_persist(expected_gen, &health)
                        .await;
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                    // 纯 STUN 服务器恢复时同样要把自建 STUN 站点推给端点（审计 P0-02）。
                    self.apply_health_hint(&health).await;
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                }
                self.push_current_session_to_service_host();
                self.reapply_matching_custom_relay_hint().await;
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                let _ = self.report_local_and_sync().await;
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.restart_heartbeat_task().await;
                }
            }
            Err(err) if err.contains("unauthorized") => {
                warn!("已保存的账号令牌已失效，自动切回未登录状态：{err}");
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!("失效账号会话清理本地凭据失败：{clear_err}");
                }
            }
            Err(err) => {
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                warn!("恢复账号态时暂未连通服务器，保留会话并在后台按心跳重试：{err}");
                self.reapply_matching_custom_relay_hint().await;
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.restart_heartbeat_task().await;
                }
            }
        }
    }

    /// 返回当前面向 UI 的只读账号会话快照（含自建服务器通告的中继地址与 QAD 端口）。
    pub fn snapshot(&self) -> AccountSessionSnapshot {
        // 被控服务 report 响应认定的本机 alias（经 IPC 快照）：未同步时回填显示；
        // 已登录且同步过则以账号同步结果为准（含已被强抢的空值），不回填。
        let host_alias = self
            .service_host
            .as_ref()
            .and_then(|svc| svc.snapshot().local_custom_alias)
            .map(|alias| alias.trim().to_ascii_lowercase())
            .filter(|alias| !alias.is_empty());
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &guard.session {
            Some(sess) => {
                let sync_summary = if guard.trusted_endpoints.is_empty() {
                    format!(
                        "已同步 {} 台账号设备 · {}s 在线心跳",
                        guard.last_sync_count,
                        nndesk_domain::ONLINE_HEARTBEAT_SECS
                    )
                } else {
                    format!(
                        "已同步 {} 台账号设备（含 {} 台免密主控端）· {}s 在线心跳",
                        guard.last_sync_count,
                        guard.trusted_endpoints.len(),
                        nndesk_domain::ONLINE_HEARTBEAT_SECS
                    )
                };
                let advertised_relay_url = sess
                    .relay_url
                    .clone()
                    .or_else(|| guard.discovered_relay.relay_url.clone());
                let qad_port = advertised_relay_url.as_deref().and_then(|url| {
                    sess.nat_discovery
                        .as_ref()
                        .and_then(|discovery| discovery.qad_for_relay(url))
                        .map(|entry| entry.port)
                        .or_else(|| {
                            guard
                                .discovered_relay
                                .nat_discovery
                                .as_ref()
                                .and_then(|discovery| discovery.qad_for_relay(url))
                                .map(|entry| entry.port)
                        })
                });
                AccountSessionSnapshot {
                    signed_in: true,
                    username: Some(sess.username.clone()),
                    server_url: sess.server_url.clone(),
                    sync_summary,
                    last_synced_at: guard.last_synced_at.clone(),
                    advertised_relay_url,
                    relay_quic_port: qad_port
                        .or(sess.relay_quic_port)
                        .or(guard.discovered_relay.relay_quic_port),
                    synced_endpoint_ids: guard
                        .synced_endpoints
                        .iter()
                        .map(|ep| ep.as_str().to_owned())
                        .collect(),
                    local_custom_alias: if guard.last_synced_at.is_some() {
                        guard.local_custom_alias.clone()
                    } else {
                        guard.local_custom_alias.clone().or(host_alias)
                    },
                    sync_error: guard.sync_error.clone(),
                    fingerprint_warning: self.fingerprint_warning(),
                }
            }
            None => AccountSessionSnapshot {
                local_custom_alias: guard.local_custom_alias.clone().or(host_alias),
                sync_error: guard.sync_error.clone(),
                fingerprint_warning: self.fingerprint_warning(),
                ..AccountSessionSnapshot::default()
            },
        }
    }

    /// 自动路径（心跳/同步/改名删除回写/入站预检/其他设备 resolve/启动恢复）统一门控：
    /// 未配置访问密钥时一律不发请求，避免空密钥被服务端拒绝刷日志。
    /// 用户显式动作（登录、手动连接解析、设 ID）不在此列，失败要给用户反馈。
    pub(crate) fn access_key_configured(&self) -> bool {
        self.api.has_access_key()
    }

    /// 热更新服务器访问密钥：后续所有 API 请求带 `X-Access-Key` 头（为空则不带）。
    /// 密钥真正变更且变为非空时，若已登录立即同步一轮并重启心跳（填好立即同步）；
    /// 同值重复保存不触发。
    pub fn set_server_access_key(self: &Arc<Self>, key: Option<&str>) {
        let changed = !self.api.access_key_equals(key);
        self.api.set_access_key(key);
        if !changed || !self.access_key_configured() {
            return;
        }
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if signed_in {
            let mgr = Arc::clone(self);
            self.runtime_handle.spawn(async move {
                if let Err(err) = mgr.report_local_and_sync().await {
                    warn!("填好访问密钥后立即同步失败（界面已报错，心跳周期重试）：{err}");
                }
                mgr.restart_heartbeat_task().await;
            });
        } else {
            // 未登录填好密钥：立即查本机老 ID 显示，不等重启。
            self.refresh_signed_out_local_alias();
        }
    }

    /// 热更新偏好服务器地址（未登录解析 ID 回退地址）。
    pub fn set_preferred_server_url(&self, url: Option<&str>) {
        let normalized = url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        *self
            .preferred_server_url
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = normalized;
    }

    /// 未登录时凭访问密钥+主板指纹查服务端指向本机的自定义 ID 并回填显示：
    /// 删配置重开后老 ID 实际还能连，界面不能显示未设置。空密钥、指纹
    /// 读不到、已登录（同步结果为准）都不查；查不到才显示未设置。
    /// 只读查询，改/清 ID 仍须登录。
    pub fn refresh_signed_out_local_alias(self: &Arc<Self>) {
        if !self.access_key_configured() || !self.smbios_ok {
            return;
        }
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if signed_in {
            return;
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let fingerprint = mgr.local_identity().fingerprint;
            let server_url = mgr.server_url_or_preferred("");
            match mgr.api.machine_alias(&server_url, &fingerprint).await {
                Ok(alias) => {
                    let mut guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                    // 查询期间已登录则以账号同步为准，不覆盖。
                    if guard.session.is_none() {
                        guard.local_custom_alias = alias;
                    }
                }
                Err(err) => {
                    debug!("未登录查本机自定义 ID 失败（保持原显示）：{err}");
                }
            }
        });
    }

    /// 按自定义 ID 向自建服务器解析对端（access-key，无需登录）；服务器地址优先当前会话，其次偏好值。
    /// 显式连接路径不做空密钥门控（失败反馈用户）；解析成功把 direct_addrs+relay
    /// 记入 peer hint，连接直连优先。解析失败明确报错，绝不死磕缓存 endpoint。
    pub async fn resolve_custom_id(
        &self,
        preferred_server_url: &str,
        alias: &str,
    ) -> Result<crate::server_client::ResolveAliasResponse, String> {
        let server_url = self.server_url_or_preferred(preferred_server_url);
        let resolved = self.api.resolve_alias(&server_url, alias).await?;
        if let Ok(ep) = EndpointIdentity::parse(&resolved.endpoint_id) {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .peer_hints
                .insert(
                    ep.as_str().to_owned(),
                    PeerAddress {
                        endpoint_id: ep,
                        relay_url: resolved.relay_url.clone(),
                        direct_addrs: resolved.direct_addrs.clone(),
                    },
                );
        }
        Ok(resolved)
    }

    /// 服务器地址解析：优先当前会话，其次调用方偏好值，空则默认地址。
    fn server_url_or_preferred(&self, preferred_server_url: &str) -> String {
        let server_url = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .session
                .as_ref()
                .map(|sess| sess.server_url.clone())
                .unwrap_or_else(|| preferred_server_url.trim().to_owned())
        };
        if server_url.is_empty() {
            nndesk_application::ports::transport::DEFAULT_SERVER_URL.to_owned()
        } else {
            server_url
        }
    }

    /// 改 ID 成功后立即回写本地快照并触发一轮同步，不等 15s 周期。
    fn note_local_alias_changed(self: &Arc<Self>, alias: Option<&str>) {
        let signed_in = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.local_custom_alias = alias
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty());
            guard.session.is_some()
        };
        if signed_in {
            let mgr = Arc::clone(self);
            self.runtime_handle.spawn(async move {
                if let Err(err) = mgr.report_local_and_sync().await {
                    warn!("改 ID 后立即同步失败（界面已报错）：{err}");
                }
            });
        }
    }

    /// 上报本机机器一行（指纹主键、被控 endpoint 与其直连/中继地址），
    /// 返回服务端机器视图供 alias 回填。委派模式地址取服务快照，单进程取自身。
    pub(crate) async fn report_local_machine(
        &self,
        sess: &StoredAccountSession,
    ) -> Result<MachineView, String> {
        let identity = self.local_identity();
        let host_endpoint = self.effective_host_endpoint();
        let (relay_url, direct_addrs) = match &self.service_host {
            Some(svc) => {
                let snap = svc.snapshot();
                (
                    snap.relay_url.or_else(|| sess.relay_url.clone()),
                    snap.direct_addrs,
                )
            }
            None => {
                let local_addr = self.endpoint.local_peer_address().ok();
                (
                    local_addr
                        .as_ref()
                        .and_then(|addr| addr.relay_url.clone())
                        .or_else(|| sess.relay_url.clone()),
                    local_addr.map(|addr| addr.direct_addrs).unwrap_or_default(),
                )
            }
        };
        let raw_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let effective_name = resolve_effective_device_name(&raw_name);
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective_name.clone();
        self.host_orchestrator.update_host_name(&effective_name);
        let latency_ms = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_latency_ms;
        let req = ReportMachineRequest {
            fingerprint: identity.fingerprint,
            endpoint_id: host_endpoint.as_str().to_owned(),
            name: effective_name,
            os: device_os_to_api(current_device_os()).to_owned(),
            relay_url,
            direct_addrs,
            latency_ms,
        };
        let (machine, measured_ms) = self
            .api
            .report_machine(&sess.server_url, &sess.token, &req)
            .await?;
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_latency_ms = Some(measured_ms);
        Ok(machine)
    }

    /// 设置本机自定义 ID：PUT /machines/{本机指纹}/alias（需登录；新协议无未登录设 ID）。
    /// 先 report 确保本机机器行存在；被占 409 由 UI 弹验证码强抢；设相同 ID 直接成功。
    pub async fn set_custom_alias(
        self: &Arc<Self>,
        _preferred_server_url: &str,
        _host_endpoint_id: &EndpointIdentity,
        alias: &str,
    ) -> Result<(), nndesk_ui::SetCustomAliasError> {
        let alias = alias.trim();
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return Err(nndesk_ui::SetCustomAliasError::Other(
                "请先登录账号后再设置本机 ID".to_owned(),
            ));
        };
        if !self.access_key_configured() {
            return Err(nndesk_ui::SetCustomAliasError::Other(
                "未配置访问密钥，请先在「快速连接」填写访问密钥".to_owned(),
            ));
        }
        if let Err(err) = self.report_local_machine(&sess).await {
            return Err(nndesk_ui::SetCustomAliasError::Other(err));
        }
        let fingerprint = self.local_identity().fingerprint;
        let alias_opt = if alias.is_empty() { None } else { Some(alias) };
        self.api
            .set_machine_alias(
                &sess.server_url,
                &sess.token,
                &fingerprint,
                alias_opt,
                false,
                None,
            )
            .await
            .map(|machine| {
                self.note_local_alias_changed(machine.alias.as_deref());
            })
            .map_err(|err| match err.status {
                Some(409) => nndesk_ui::SetCustomAliasError::Conflict(err.message),
                _ => nndesk_ui::SetCustomAliasError::Other(err.message),
            })
    }

    /// 自定义 ID 被占用时凭服务器验证码（access key）强制更改：PUT alias + force。
    pub async fn force_set_custom_alias(
        self: &Arc<Self>,
        _preferred_server_url: &str,
        _host_endpoint_id: &EndpointIdentity,
        alias: &str,
        access_key: &str,
    ) -> Result<(), String> {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return Err("请先登录账号后再设置本机 ID".to_owned());
        };
        self.report_local_machine(&sess).await?;
        let fingerprint = self.local_identity().fingerprint;
        let machine = self
            .api
            .set_machine_alias(
                &sess.server_url,
                &sess.token,
                &fingerprint,
                Some(alias.trim()),
                true,
                Some(access_key.trim()),
            )
            .await
            .map_err(|err| {
                if err.status == Some(403) {
                    "服务器验证码错误，或服务端未启用访问密钥（--access-key）".to_owned()
                } else {
                    err.message
                }
            })?;
        self.note_local_alias_changed(machine.alias.as_deref());
        Ok(())
    }

    /// 按对端 `EndpointId` 查询云端最新同步的直连地址与中继 URL 提示，辅助 P2P 一键建链。
    pub fn peer_address_hint(&self, endpoint_id: &str) -> Option<PeerAddress> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peer_hints
            .get(endpoint_id)
            .cloned()
    }

    /// 返回当前已同步缓存的同账号免密主控节点（`trusted_endpoint_ids`）只读列表。
    pub fn trusted_endpoints(&self) -> Vec<EndpointIdentity> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_endpoints
            .clone()
    }

    /// 同步用户核心设置变更（设备名与基础 `AccessPolicy`），更新被控编排器主机名并在已登录时后台同步云端。
    pub fn update_base_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        device_name: String,
    ) -> Result<(), String> {
        self.update_base_policy_and_name_with_service_sync(policy, device_name, true)
    }

    /// 供完整设置保存路径调用：在 `policy_apply_lock` 保护下先更新 `base_policy` 再合成发布有效策略，
    /// 失败时原子回滚 `base_policy`，防止并发云端同步在更新窗口内读到旧策略并覆盖新修改。
    pub(crate) fn update_base_policy_and_name_with_service_sync(
        self: &Arc<Self>,
        policy: AccessPolicy,
        device_name: String,
        push_to_service: bool,
    ) -> Result<(), String> {
        policy
            .validate()
            .map_err(|err| format!("更新被控端访问策略失败：{err}"))?;
        let effective = resolve_effective_device_name(&device_name);
        {
            let _apply_guard = self
                .policy_apply_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev_policy = {
                let mut guard = self.base_policy.lock().unwrap_or_else(|p| p.into_inner());
                let prev = guard.clone();
                *guard = policy.clone();
                prev
            };
            if let Err(err) = self.apply_effective_access_policy_locked() {
                *self.base_policy.lock().unwrap_or_else(|p| p.into_inner()) = prev_policy;
                return Err(err);
            }
            *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective.clone();
            self.host_orchestrator.update_host_name(&effective);
            if push_to_service && let Some(ref svc) = self.service_host {
                svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                    device_name: Some(effective),
                    access_policy: Some(policy),
                    ..nndesk_infrastructure::HostServiceConfigPatch::default()
                });
            }
        }
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if signed_in {
            let mgr = Arc::clone(self);
            self.runtime_handle.spawn(async move {
                let _ = mgr.report_local_and_sync().await;
            });
        }
        Ok(())
    }

    /// 动态开关「允许同账号设备免密直接控制本机」，实时增删被控端信任白名单。
    pub fn set_allow_same_account_control(&self, allow: bool) -> Result<(), String> {
        self.set_allow_same_account_control_with_service_sync(allow, true)
    }

    /// 完整偏好保存可跳过内部推送，由外层与其他字段合并为单次 UpdateConfig；
    /// 更新与发布均受 `policy_apply_lock` 串行保护，失败时回滚旧开关。
    pub(crate) fn set_allow_same_account_control_with_service_sync(
        &self,
        allow: bool,
        push_to_service: bool,
    ) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_allow = {
            let mut guard = self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev = *guard;
            *guard = allow;
            prev
        };
        if let Err(err) = self.apply_effective_access_policy_locked() {
            *self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = prev_allow;
            return Err(err);
        }
        if push_to_service && let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                allow_same_account: Some(allow),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        Ok(())
    }

    /// 探测自建服务器 `/api/v1/health` 连通性，缓存 QAD 端口与证书固定信息并返回实测延迟与中继状态。
    pub async fn test_server_connection(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let (health, latency_ms) = self.api.health(server_url).await?;
        self.record_discovered_health(&health);
        let effective_qad_port =
            health.effective_qad_port_for(health.relay_url.as_deref().unwrap_or_default());
        let relay_status = match (&health.relay_url, effective_qad_port) {
            (Some(url), Some(port)) => format!(
                "中继可用：{url}（QAD UDP {port} · 注册模式：{}）",
                health.registration_mode
            ),
            (Some(url), None) => {
                format!("中继可用：{url}（注册模式：{}）", health.registration_mode)
            }
            (None, _) => format!(
                "纯目录/直连模式，未通告内置中继（注册模式：{}）",
                health.registration_mode
            ),
        };
        Ok(ServerProbeResult {
            latency_ms,
            relay_status,
            relay_url: health.relay_url,
            relay_quic_port: effective_qad_port,
        })
    }

    /// 登录自建服务器账号：加密落盘 Token 后 trust/report+machines/report+拉取机器列表。
    pub async fn login(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self.api.login(&normalized_url, username, password).await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 在自建服务器注册新账号并直接完成登录与机器同步。
    pub async fn register(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self
            .api
            .register(&normalized_url, username, password)
            .await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 退出登录：先撤销本地会话/动态信任并停心跳（不再 report），再 DELETE trust
    /// 撤销本机主控免密登记并通知服务清会话，最后调服务端 logout 并带本机主板指纹
    /// 标记本机已退出（其他端凭 alias 把本机移入「其他设备」）；不删本机机器行。
    /// 主板指纹读不到（回退 `ep:` 身份）时不带指纹，照常登出。
    pub async fn logout(&self) -> Result<(), String> {
        // 指纹在清会话前取好（纯本地读取，不改变既有登出顺序）。
        let identity = self.local_identity();
        let logout_fingerprint = identity.smbios_ok.then_some(identity.fingerprint);
        let (active, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.session.clone(),
                self.session_generation.load(Ordering::SeqCst),
            )
        };
        let clear_result = self.clear_local_session_if_generation(expected_gen).await;
        let logout_gen = expected_gen.wrapping_add(1);
        let may_clear_service = !matches!(&clear_result, Ok(false));
        if let Some(sess) = active {
            if may_clear_service
                && self.session_generation.load(Ordering::SeqCst) == logout_gen
                && self.access_key_configured()
                && let Err(err) = self
                    .api
                    .delete_trust(
                        &sess.server_url,
                        &sess.token,
                        self.endpoint.local_endpoint_id().as_str(),
                    )
                    .await
            {
                warn!("退出登录撤销 trust 登记失败（继续注销）：{err}");
            }
            if let Some(ref svc) = self.service_host
                && may_clear_service
            {
                let _op_guard = self.session_op_lock.lock().await;
                if self.session_generation.load(Ordering::SeqCst) == logout_gen {
                    if let Err(err) = svc.clear_cloud_session().await {
                        debug!("通知系统服务清理云端会话失败（继续注销）：{err}");
                    }
                } else {
                    debug!("账号会话已在远程注销等待期间切换，跳过旧会话的服务端清除");
                }
            }
            if self.access_key_configured()
                && let Err(err) = self
                    .api
                    .logout(&sess.server_url, &sess.token, logout_fingerprint.as_deref())
                    .await
            {
                debug!("退出登录通知服务端吊销令牌失败（仍继续本地清理）：{err}");
            }
        }
        clear_result.map(|_| ())
    }

    /// 判断目标 `EndpointIdentity` 是否归属本机自身（桌面 `V` 或委派系统服务 `H`）。
    pub(crate) fn is_self_endpoint(&self, ep: &EndpointIdentity) -> bool {
        *ep == self.endpoint.local_endpoint_id()
            || self
                .service_host
                .as_ref()
                .is_some_and(|svc| svc.endpoint_id() == *ep)
    }

    /// 若当前处于服务委派模式，将最新账号会话 JSON 非阻塞同步到系统服务。
    pub(crate) fn push_current_session_to_service_host(&self) {
        let Some(ref svc) = self.service_host else {
            return;
        };
        let sess_json = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .and_then(|s| serde_json::to_string(s).ok());
        svc.push_account_session_async(sess_json);
    }

    /// 立即同步一轮（trust/report+machines/report+GET machines），返回远程机器数。
    pub async fn sync_devices(&self) -> Result<usize, String> {
        self.report_local_and_sync().await
    }

    /// 按 endpoint 查同步集机器指纹（状态映射优先，本地设备簿兜底）。
    async fn fingerprint_for_endpoint(&self, endpoint_id: &str) -> Option<String> {
        if let Some(fp) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fingerprint_by_endpoint
            .get(endpoint_id)
            .cloned()
        {
            return Some(fp);
        }
        let ep = EndpointIdentity::parse(endpoint_id).ok()?;
        use nndesk_application::ports::storage::DeviceRepository as _;
        self.device_repo
            .find_by_endpoint(&ep)
            .await
            .ok()
            .flatten()
            .and_then(|dev| dev.machine_fingerprint)
    }

    /// 登录态下把本地改名/收藏/WoL 变更 PATCH 到服务端机器（按指纹寻址）。
    /// 占位名过滤防反向覆写云端真实名；失败写 sync_error 界面展示，不吞。
    #[allow(clippy::too_many_arguments)]
    pub fn sync_device_patch_best_effort(
        self: &Arc<Self>,
        endpoint_id: String,
        name: Option<String>,
        favorite: Option<bool>,
        wol_mac: Option<Option<String>>,
        wol_broadcast: Option<Option<String>>,
    ) {
        let filtered_name = name.and_then(|raw| {
            let trimmed = raw.trim();
            if nndesk_application::is_placeholder_device_name(trimmed) {
                None
            } else {
                Some(trimmed.chars().take(64).collect())
            }
        });
        if filtered_name.is_none()
            && favorite.is_none()
            && wol_mac.is_none()
            && wol_broadcast.is_none()
        {
            return;
        }
        if !self.access_key_configured() {
            return;
        }
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let Some(fingerprint) = mgr.fingerprint_for_endpoint(&endpoint_id).await else {
                return;
            };
            let req = PatchMachineRequest {
                name: filtered_name,
                favorite,
                wol_mac,
                wol_broadcast,
            };
            if let Err(err) = mgr
                .api
                .patch_machine(&sess.server_url, &sess.token, &fingerprint, &req)
                .await
            {
                warn!(%endpoint_id, "同步机器属性变更失败：{err}");
                mgr.record_sync_error(Some(err));
            }
        });
    }

    /// 登录态下把本地删除同步到服务端：DELETE /machines/{fingerprint} 真删。
    /// 仅账号同步集设备调用（「其他设备」只删本地）；失败写 sync_error 不吞。
    pub fn sync_device_delete_best_effort(self: &Arc<Self>, endpoint_id: String) {
        if !self.access_key_configured() {
            return;
        }
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let Some(fingerprint) = mgr.fingerprint_for_endpoint(&endpoint_id).await else {
                return;
            };
            match mgr
                .api
                .delete_machine(&sess.server_url, &sess.token, &fingerprint)
                .await
            {
                Ok(()) => {
                    let mut guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                    guard
                        .synced_endpoints
                        .retain(|ep| ep.as_str() != endpoint_id);
                    guard.fingerprint_by_endpoint.remove(&endpoint_id);
                    guard.peer_hints.remove(&endpoint_id);
                }
                Err(err) => {
                    warn!(%endpoint_id, "同步删除机器失败：{err}");
                    mgr.record_sync_error(Some(err));
                }
            }
        });
    }

    /// 应用退出时停止 15s 后台心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }
}
