//! 无头与系统服务被控端自建云端同步器（`HostCloudSyncManager`）：
//! 复用 `nndesk_infrastructure::cloud::server_client::ServerApiClient`，负责在 `nnDesk.exe` 未打开
//! 或电脑重启停留在 Windows 登录界面时，维持本机 `role = "host"` 的 30s 在线心跳、自建中继 QAD 挂载
//! 以及同账号免 PIN 信任白名单（含入站握手前按需刷新）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::SecretVault,
        transport::{DEFAULT_SERVER_URL, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{AccessMode, AccessPolicy, EndpointIdentity, TrustRecord};
use nndesk_infrastructure::{
    EncryptedSecretVault,
    cloud::server_client::{
        HeartbeatDeviceRequest, RegisterDeviceRequest, ServerApiClient, ServerDeviceView,
        ServerDevicesListResponse, UnauthHeartbeatRequest, device_os_to_api,
        is_controller_device_view,
    },
};
use nndesk_transport::{CustomRelayHint, IrohTransportEndpoint};
#[path = "cloud_sync_session.rs"]
mod session;
pub use session::{StoredHostAccountSession, extract_startup_custom_relay_hint};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::shared_peer::{current_device_os, resolve_effective_device_name};

/// 与桌面端共用的加密 Vault 账号会话存储键名，确保身份移交后可直接恢复登录态。
pub const HOST_ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(nndesk_domain::ONLINE_HEARTBEAT_SECS);
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Default)]
struct CloudSyncState {
    session: Option<StoredHostAccountSession>,
    last_synced_instant: Option<Instant>,
    synced_endpoints: Vec<EndpointIdentity>,
    controller_endpoints: Vec<EndpointIdentity>,
    /// 最近一次心跳/注册/设备列表响应里服务端认定的本机自定义 ID。
    /// 删配置重生成后服务端同指纹接管转移旧 ID 时靠它经 IPC 回填桌面本机卡片，
    /// 否则服务端已转移、本机仍显示未设置。`None` = 未绑定/尚未拿到响应。
    local_custom_alias: Option<String>,
}

/// 可合并去重的云端后台同步与中继热切换调度状态：同一时刻至多存在一个执行中的后台工作循环，
/// 连续配置变更仅保留最新目标中继策略并合并为单次后续云端同步，绝不阻塞控制面 IPC 或因旧端点 `close()` 超时。
#[derive(Default)]
struct CoalescedCloudSync {
    pending_relay_policy: Option<RelayPolicy>,
    pending: bool,
    restart_heartbeat: bool,
    worker_running: bool,
}

/// 系统服务 / 无头宿主云端心跳与同账号免密白名单管理器。
pub struct HostCloudSyncManager {
    api: ServerApiClient,
    runtime_handle: tokio::runtime::Handle,
    vault: Arc<EncryptedSecretVault>,
    endpoint: Arc<IrohTransportEndpoint>,
    orchestrator: Arc<HostSessionOrchestrator>,
    state: Mutex<CloudSyncState>,
    base_policy: Mutex<AccessPolicy>,
    allow_same_account: Mutex<bool>,
    device_name: Mutex<String>,
    sync_lock: AsyncMutex<()>,
    /// 串行化跨 Vault 读写/删除、切换账号与恢复/注销清理操作，避免并发交错覆盖状态。
    pub(crate) session_op_lock: AsyncMutex<()>,
    /// 串行化有效访问策略重算与对 `orchestrator` 的发布，避免乱序覆盖。
    policy_apply_lock: Mutex<()>,
    heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
    /// 自建服务器地址（未登录免登录心跳用）；启动时从服务偏好加载，
    /// 服务单独重启、桌面未打开时也能立即发免登录心跳，不等桌面下发。
    server_url: Mutex<Option<String>>,
    /// 免登录心跳立即触发信号：服务器地址热更新后不等下一个 15s 周期。
    unauth_heartbeat_notify: Arc<Notify>,
    coalesced_sync: Mutex<CoalescedCloudSync>,
    /// 单调递增的会话变更代次：每次外部/内部主动写入或清除会话时递增，
    /// 供启动异步 `restore_saved_session` 跨 `.await` 核验并发竞态（DEFECT-08）。
    session_generation: AtomicU64,
}

impl HostCloudSyncManager {
    /// 热更新服务器访问密钥：后续 API 请求带 `X-Access-Key` 头（为空则不带）。
    pub fn set_server_access_key(&self, key: Option<&str>) {
        self.api.set_access_key(key);
    }

    /// 热更新自建服务器地址：未登录时免登录心跳发往该地址（为空则不发）。
    pub fn set_server_url(&self, url: Option<&str>) {
        let normalized = url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let changed = {
            let mut guard = self.server_url.lock().unwrap_or_else(|p| p.into_inner());
            let changed = *guard != normalized;
            *guard = normalized;
            changed
        };
        if changed {
            // 换服务器后旧 alias 不再作数，等新服务器心跳响应重新认定。
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .local_custom_alias = None;
        }
        self.unauth_heartbeat_notify.notify_one();
    }

    /// 构造云端同步器（尚未发起网络请求，调用 `restore_saved_session` 或 `apply_session` 启动心跳）。
    pub fn new(
        runtime_handle: tokio::runtime::Handle,
        vault: Arc<EncryptedSecretVault>,
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        initial_policy: AccessPolicy,
        allow_same_account: bool,
        device_name: String,
    ) -> Result<Arc<Self>, String> {
        Self::new_with_server_config(
            runtime_handle,
            vault,
            endpoint,
            orchestrator,
            initial_policy,
            allow_same_account,
            device_name,
            Some(DEFAULT_SERVER_URL.to_owned()),
            None,
        )
    }

    /// 构造云端同步器并在免登录心跳任务启动前注入持久化的服务器地址与访问密钥，
    /// 避免服务单独重启后首轮心跳/云同步因缺少 `X-Access-Key` 被服务端拒绝。
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_server_config(
        runtime_handle: tokio::runtime::Handle,
        vault: Arc<EncryptedSecretVault>,
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        initial_policy: AccessPolicy,
        allow_same_account: bool,
        device_name: String,
        server_url: Option<String>,
        server_access_key: Option<String>,
    ) -> Result<Arc<Self>, String> {
        let clean_name = resolve_effective_device_name(&device_name);
        orchestrator.update_host_name(&clean_name);
        let api = ServerApiClient::new()?;
        api.set_access_key(server_access_key.as_deref());
        let mgr = Arc::new(Self {
            api,
            runtime_handle,
            vault,
            endpoint,
            orchestrator,
            state: Mutex::new(CloudSyncState::default()),
            base_policy: Mutex::new(initial_policy),
            allow_same_account: Mutex::new(allow_same_account),
            device_name: Mutex::new(clean_name),
            sync_lock: AsyncMutex::new(()),
            session_op_lock: AsyncMutex::new(()),
            policy_apply_lock: Mutex::new(()),
            heartbeat_cancel: AsyncMutex::new(None),
            server_url: Mutex::new(
                server_url
                    .map(|url| url.trim().to_owned())
                    .filter(|url| !url.is_empty()),
            ),
            unauth_heartbeat_notify: Arc::new(Notify::new()),
            coalesced_sync: Mutex::new(CoalescedCloudSync::default()),
            session_generation: AtomicU64::new(0),
        });
        mgr.spawn_unauth_heartbeat_task();
        Ok(mgr)
    }

    /// 判断当前内存会话是否与给定会话完全一致（供配置事务在写 Vault 前判重）。
    pub(crate) fn is_same_session(&self, stored: &StoredHostAccountSession) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .session
            .as_ref()
            .is_some_and(|existing| same_stored_session(existing, stored))
    }

    /// 在调用方已持有 `session_op_lock` 且完成 Vault 落盘后提交新会话内存态；
    /// 若账号身份（`server_url` 或 `username`）发生变更，立即清空旧账号动态白名单并重算有效策略。
    pub(crate) fn commit_stored_session_memory_with_guard(
        &self,
        _op_guard: &tokio::sync::MutexGuard<'_, ()>,
        stored: StoredHostAccountSession,
    ) -> Result<bool, String> {
        let unchanged = self.is_same_session(&stored);
        if unchanged {
            return Ok(false);
        }
        self.apply_stored_session_memory(stored)?;
        Ok(true)
    }

    /// 在调用方已持有 `session_op_lock` 且完成 Vault 清理后撤销内存会话、心跳与同账号免密白名单。
    pub(crate) async fn commit_cleared_session_memory_with_guard(
        &self,
        _op_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        self.revoke_session_memory_locked().await
    }

    /// 更新内存中的云端会话；若与原会话账号身份不同（或原本无会话但残留端点），
    /// 立即清空动态信任端点并重算有效访问策略，防止旧账号设备越权保留至新账号。
    fn apply_stored_session_memory(&self, stored: StoredHostAccountSession) -> Result<(), String> {
        let need_policy_refresh = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            let identity_changed = guard.session.as_ref().is_some_and(|prev| {
                prev.server_url != stored.server_url || prev.username != stored.username
            });
            let had_stale_endpoints =
                !guard.synced_endpoints.is_empty() || !guard.controller_endpoints.is_empty();
            guard.session = Some(stored);
            if identity_changed || had_stale_endpoints {
                guard.synced_endpoints.clear();
                guard.controller_endpoints.clear();
                guard.last_synced_instant = None;
            }
            if identity_changed {
                guard.local_custom_alias = None;
            }
            identity_changed || had_stale_endpoints
        };
        if need_policy_refresh {
            self.apply_effective_access_policy()?;
        }
        Ok(())
    }

    /// 仅将最新云端账号会话加密落盘并写入内存态（不立即上报注册），供调用方在完成中继策略/端点热切换后再统一触发上线注册，
    /// 避免在端点重绑定前把旧 UDP 监听端口误上报给服务端。
    pub async fn store_session_without_sync(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<(), String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.store_session_without_sync_locked(stored).await
    }

    /// 在 `session_op_lock` 保护下执行会话落盘与内存切换：先推进代次阻断并发恢复/迟到响应，再写 Vault 并刷新动态白名单。
    async fn store_session_without_sync_locked(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<(), String> {
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码服务账号会话失败：{err}"))?;
        self.vault
            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("写入服务加密 Vault 账号会话失败：{err}"))?;
        self.apply_stored_session_memory(stored)
    }

    /// 仅在云端账号会话实际发生变化时加密落盘并写入内存态，返回是否发生变更；
    /// 用于避免未变化的配置重放或局部同步重复触发云端注册请求。
    pub async fn store_session_without_sync_if_changed(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        if self.is_same_session(&stored) {
            return Ok(false);
        }
        self.store_session_without_sync_locked(stored).await?;
        Ok(true)
    }

    /// 调度一次可合并去重的后台云端同步（绝不在控制面 IPC 关键路径上同步等待远端 HTTP）；
    /// 若当前已有后台同步任务运行，则仅置位挂起标志，由同一任务在结束后顺带消费最新状态。
    pub fn schedule_background_sync(self: &Arc<Self>, restart_heartbeat: bool) {
        self.schedule_relay_rebind_and_sync(None, true, restart_heartbeat);
    }

    /// 在独立合并后台循环中串行执行中继端点热切换（含旧端点有界关闭）与可选的云端同步/心跳重启，
    /// 确保控制面 2s IPC 确认路径不被长达数秒的 `old_endpoint.close()` 拖垮，同时保证连续切换按最新策略生效。
    pub fn schedule_relay_rebind_and_sync(
        self: &Arc<Self>,
        relay_policy: Option<RelayPolicy>,
        sync_cloud: bool,
        restart_heartbeat: bool,
    ) {
        let effective_sync = sync_cloud && self.has_session();
        if relay_policy.is_none() && !effective_sync {
            return;
        }
        let should_spawn = {
            let mut guard = self
                .coalesced_sync
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(policy) = relay_policy {
                guard.pending_relay_policy = Some(policy);
            }
            if effective_sync {
                guard.pending = true;
            }
            guard.restart_heartbeat |= restart_heartbeat;
            if guard.worker_running {
                false
            } else {
                guard.worker_running = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            loop {
                let (next_relay_policy, do_sync, restart_hb) = {
                    let mut guard = mgr.coalesced_sync.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.pending_relay_policy.is_none() && !guard.pending {
                        guard.worker_running = false;
                        break;
                    }
                    (
                        guard.pending_relay_policy.take(),
                        std::mem::take(&mut guard.pending),
                        std::mem::take(&mut guard.restart_heartbeat),
                    )
                };
                if let Some(policy) = next_relay_policy {
                    mgr.apply_relay_policy_with_matching_hint(&policy).await;
                }
                if !do_sync || !mgr.has_session() {
                    continue;
                }
                if let Err(err) = mgr.register_and_sync_once().await {
                    // 注册失败不能静默吞：host 行无主时设 ID/同步都会查无此设备。
                    warn!("服务 host 身份注册/同步失败（下一轮心跳重试）：{err}");
                }
                if restart_hb && mgr.has_session() {
                    mgr.restart_heartbeat_task().await;
                }
            }
        });
    }

    /// 最近一次服务端响应认定的本机自定义 ID（供控制面快照回填桌面显示）。
    pub fn local_custom_alias(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .local_custom_alias
            .clone()
    }

    /// 记录心跳/注册响应里的本机 alias：仅认本机 endpoint 的响应，空值即服务端未绑定。
    fn record_local_custom_alias(&self, view: &ServerDeviceView) {
        if view.endpoint_id != self.endpoint.local_endpoint_id().as_str() {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .local_custom_alias = normalize_local_custom_alias(view.alias.as_deref());
    }

    /// 判断当前是否已持有登录态云端会话。
    pub fn has_session(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some()
    }

    /// 在中继策略与端点热切换就绪后立即执行一次本机设备注册/云端同步并重启 15s 心跳。
    pub async fn sync_and_restart_heartbeat(self: &Arc<Self>) {
        if !self.has_session() {
            return;
        }
        let _ = self.register_and_sync_once().await;
        self.restart_heartbeat_task().await;
    }

    /// 接收来自桌面端控制管道同步的最新云端账号会话：先加密落盘并按当前策略挂载匹配中继提示，再调度后台上线同步。
    pub async fn apply_session(
        self: &Arc<Self>,
        session: Option<StoredHostAccountSession>,
    ) -> Result<(), String> {
        let Some(stored) = session else {
            return self.clear_session().await;
        };
        self.store_session_without_sync(stored).await?;
        self.apply_relay_policy_with_matching_hint(&self.endpoint.relay_policy())
            .await;
        self.schedule_background_sync(true);
        Ok(())
    }

    /// 清空本地内存与 Vault 中的云端会话，停止后台心跳并立即剔除同账号免密白名单（不主动调用服务端 `/logout`，避免与桌面端竞态）。
    pub async fn clear_session(&self) -> Result<(), String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.clear_session_locked().await
    }

    /// 仅当当前会话代次仍等于 `expected_gen` 时才清理本地内存与 Vault 会话，返回是否实际执行了清理；
    /// 防止旧会话异步请求返回 `unauthorized` 时误清已切换的新账号会话。
    pub async fn clear_session_if_generation(&self, expected_gen: u64) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Ok(false);
        }
        self.clear_session_locked().await?;
        Ok(true)
    }

    /// 立即推进会话代次、撤销内存会话与动态白名单并停掉心跳，但不触碰 Vault 持久层。
    async fn revoke_session_memory_locked(&self) -> Result<(), String> {
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut guard = self
                .coalesced_sync
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.pending = false;
            guard.restart_heartbeat = false;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            guard.session = None;
            guard.last_synced_instant = None;
            guard.synced_endpoints.clear();
            guard.controller_endpoints.clear();
            // 登出后等免登录心跳重新认定 alias，不拿旧账号响应回填。
            guard.local_custom_alias = None;
        }
        self.shutdown().await;
        self.apply_effective_access_policy()
    }

    /// 在 `session_op_lock` 保护下执行完整会话清理：先立即撤销内存信任与心跳，再严格删除 Vault 会话并向上透传 Vault 错误。
    async fn clear_session_locked(&self) -> Result<(), String> {
        let policy_res = self.revoke_session_memory_locked().await;
        self.vault
            .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .map_err(|err| format!("清除服务 Vault 云端会话失败：{err}"))?;
        policy_res
    }

    /// 仅在本地更新基础访问策略、同账号免密开关与设备名称并重算白名单，返回是否需要触发云端同步
    /// （基础策略/设备名称变更或启用同账号免密；仅关闭同账号免密已在本地立即撤除白名单，无需远端重注册）；
    /// 由调用方在全事务完成后统一按需调度可合并后台同步，避免局部或无变更补丁反复触发远端请求。
    pub(crate) fn apply_policy_and_name_local(
        &self,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<bool, String> {
        let effective = resolve_effective_device_name(&device_name);
        let policy_changed = {
            let mut guard = self.base_policy.lock().unwrap_or_else(|p| p.into_inner());
            if *guard != policy {
                *guard = policy;
                true
            } else {
                false
            }
        };
        let (allow_changed, allow_enabled) = if let Some(allow) = allow_same_account {
            let mut guard = self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if *guard != allow {
                *guard = allow;
                (true, allow)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        };
        let name_changed = {
            let mut guard = self.device_name.lock().unwrap_or_else(|p| p.into_inner());
            if *guard != effective {
                *guard = effective.clone();
                true
            } else {
                false
            }
        };
        if name_changed {
            self.orchestrator.update_host_name(&effective);
        }
        if policy_changed || allow_changed {
            self.apply_effective_access_policy()?;
        }
        Ok(policy_changed || allow_enabled || name_changed)
    }

    /// 更新基础访问策略、可选同账号免密开关（`None` 时保留现有设置）与设备名称，仅在实际变更时调度后台同步。
    pub fn update_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<(), String> {
        let changed = self.apply_policy_and_name_local(policy, allow_same_account, device_name)?;
        if changed && self.has_session() {
            self.schedule_background_sync(false);
        }
        Ok(())
    }

    /// 返回当前是否允许同账号免密控制本机（供控制面与测试校验）。
    pub fn allow_same_account(&self) -> bool {
        *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 应用中继策略并按已保存云端会话自动匹配挂载自建 STUN 站点与逐中继 QAD 提示。
    pub async fn apply_relay_policy_with_matching_hint(&self, policy: &RelayPolicy) {
        let hint = if matches!(policy, RelayPolicy::Disabled) {
            CustomRelayHint::default()
        } else {
            // STUN 站点与中继无关，纯 STUN 服务器（无 `relay_url`）也必须生效。
            self.nat_discovery_hint_for(policy)
        };
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy.clone(), hint)
            .await
        {
            debug!("服务应用中继策略与 QAD 提示失败：{err}");
        }
    }

    /// 入站连接握手前按需短超时刷新同账号信任白名单（兼顾新登录秒连与退出即时吊销）。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if *peer == self.endpoint.local_endpoint_id() {
            return;
        }
        if !*self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return;
        }
        if self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked)
        {
            return;
        }
        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };
        let (expected_gen, sess) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            let known =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
            let debounce = if known {
                KNOWN_PEER_SYNC_DEBOUNCE
            } else {
                UNKNOWN_PEER_SYNC_DEBOUNCE
            };
            if guard
                .last_synced_instant
                .is_some_and(|ts| ts.elapsed() < debounce)
            {
                return;
            }
            (self.session_generation.load(Ordering::SeqCst), sess)
        };
        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api.list_devices(&sess.server_url, &sess.token),
        )
        .await
        {
            Ok(Ok(list)) => {
                if self.update_cloud_endpoints_if_generation(expected_gen, &list) {
                    let _ = self.apply_effective_access_policy();
                }
            }
            Ok(Err(err)) if err.contains("unauthorized") => {
                drop(_sync_guard);
                let _ = self.clear_session_if_generation(expected_gen).await;
            }
            Ok(Err(err)) => debug!("服务握手前刷新云端白名单暂不可用：{err}"),
            Err(_) => debug!("服务握手前刷新云端白名单超时，沿用最近缓存"),
        }
    }

    /// 停止后台 15s 心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }

    /// 持同步锁向云端注册本机并拉取同账号设备列表，跨 HTTP `.await` 核对代次防止旧账号响应污染当前会话。
    async fn register_and_sync_once(&self) -> Result<usize, String> {
        let _guard = self.sync_lock.lock().await;
        let (expected_gen, sess) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let sess = guard
                .session
                .clone()
                .ok_or_else(|| "服务未配置云端会话".to_owned())?;
            (self.session_generation.load(Ordering::SeqCst), sess)
        };

        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let reg_req = RegisterDeviceRequest {
            endpoint_id: local_id.as_str().to_owned(),
            name,
            os: device_os_to_api(current_device_os()).to_owned(),
            role: Some("host".to_owned()),
            favorite: None,
            wol_mac: None,
            wol_broadcast: None,
            relay_url,
            direct_addrs,
            machine_fingerprint: nndesk_infrastructure::current_machine_fingerprint_hex(),
        };
        if !self.api.has_access_key() {
            return Err("未配置访问密钥，已跳过设备注册".to_owned());
        }
        match self
            .api
            .register_device(&sess.server_url, &sess.token, &reg_req)
            .await
        {
            Ok(view) => {
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.record_local_custom_alias(&view);
                }
            }
            Err(err) => {
                if err.contains("unauthorized") {
                    drop(_guard);
                    let _ = self.clear_session_if_generation(expected_gen).await;
                }
                return Err(err);
            }
        }
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Ok(0);
        }
        let list = match self.api.list_devices(&sess.server_url, &sess.token).await {
            Ok(list) => list,
            Err(err) => {
                if err.contains("unauthorized") {
                    drop(_guard);
                    let _ = self.clear_session_if_generation(expected_gen).await;
                }
                return Err(err);
            }
        };
        if !self.update_cloud_endpoints_if_generation(expected_gen, &list) {
            return Ok(0);
        }
        if self.session_generation.load(Ordering::SeqCst) == expected_gen {
            self.apply_effective_access_policy()?;
        }
        Ok(list.devices.len())
    }

    /// 免登录心跳常驻任务：未登录账号时每 15s 凭 X-Access-Key 向服务端续期
    /// 本机在线态（更新 last_seen），使他人 resolve 本机自定义 ID 时 online 准确；
    /// 已登录时跳过（走原账号心跳，不重复）。服务端无此接口时静默失败。
    fn spawn_unauth_heartbeat_task(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            // 上一次心跳实测往返延迟，下一次心跳上报；首次为 None 不带。
            let mut last_latency_ms: Option<u32> = None;
            loop {
                // 首个 tick 立即触发；地址热更新经 Notify 立即再发一次，不等满 15s。
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = mgr.unauth_heartbeat_notify.notified() => {}
                }
                if mgr.has_session() || !mgr.api.has_access_key() {
                    // 未填访问密钥不发免登录心跳，避免 token_len=0 刷服务端日志；填好后自动恢复。
                    continue;
                }
                let Some(server_url) = mgr
                    .server_url
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                else {
                    continue;
                };
                let local_id = mgr.endpoint.local_endpoint_id();
                let local_addr = mgr.endpoint.local_peer_address().ok();
                let req = UnauthHeartbeatRequest {
                    name: mgr
                        .device_name
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone(),
                    os: device_os_to_api(current_device_os()).to_owned(),
                    relay_url: local_addr.as_ref().and_then(|a| a.relay_url.clone()),
                    direct_addrs: local_addr.map(|a| a.direct_addrs).unwrap_or_default(),
                    latency_ms: last_latency_ms,
                    machine_fingerprint: nndesk_infrastructure::current_machine_fingerprint_hex(),
                };
                match mgr
                    .api
                    .unauth_heartbeat(&server_url, local_id.as_str(), &req)
                    .await
                {
                    Ok((view, measured_ms)) => {
                        last_latency_ms = Some(measured_ms);
                        // 接管转移后的旧 ID 在响应 alias 里，保存供桌面回填本机卡片。
                        mgr.record_local_custom_alias(&view);
                    }
                    Err(err) => {
                        debug!("免登录心跳上报失败（旧服务端可能无此接口）：{err}");
                    }
                }
            }
        });
    }

    /// 重启后台 30s 云端心跳任务，并在每次上报与拉取设备列表前后校验会话代次。
    async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if !self.has_session() {
                return;
            }
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            // 上一次心跳实测往返延迟，下一次心跳上报；首次为 None 不带。
            let mut last_latency_ms: Option<u32> = None;
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let (expected_gen, sess) = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (mgr.session_generation.load(Ordering::SeqCst), sess)
                        };
                        if !mgr.api.has_access_key() {
                            continue;
                        }
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        let hb_req = HeartbeatDeviceRequest {
                            endpoint_id: local_id.as_str().to_owned(),
                            relay_url: local_addr
                                .as_ref()
                                .and_then(|a| a.relay_url.clone())
                                .or_else(|| sess.relay_url.clone()),
                            direct_addrs: local_addr
                                .map(|a| a.direct_addrs)
                                .unwrap_or_default(),
                            latency_ms: last_latency_ms,
                            machine_fingerprint: nndesk_infrastructure::current_machine_fingerprint_hex(),
                        };
                        match mgr.api.heartbeat_device(&sess.server_url, &sess.token, &hb_req).await {
                            Ok((view, measured_ms)) => {
                                last_latency_ms = Some(measured_ms);
                                if mgr.session_generation.load(Ordering::SeqCst) == expected_gen {
                                    mgr.record_local_custom_alias(&view);
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                warn!("服务 15s 心跳检测到账号令牌失效，清理会话：{err}");
                                if mgr.clear_session_if_generation(expected_gen).await.unwrap_or(false)
                                    || !mgr.has_session()
                                {
                                    break;
                                }
                                continue;
                            }
                            Err(err) if err.contains("not_found") => {
                                if mgr.session_generation.load(Ordering::SeqCst) == expected_gen {
                                    let _ = mgr.register_and_sync_once().await;
                                }
                                continue;
                            }
                            Err(err) => {
                                debug!("服务 15s 心跳上报失败：{err}");
                                continue;
                            }
                        }
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            continue;
                        }
                        let _guard = mgr.sync_lock.lock().await;
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            continue;
                        }
                        match mgr.api.list_devices(&sess.server_url, &sess.token).await {
                            Ok(list) => {
                                if mgr.update_cloud_endpoints_if_generation(expected_gen, &list) {
                                    let _ = mgr.apply_effective_access_policy();
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                drop(_guard);
                                if mgr.clear_session_if_generation(expected_gen).await.unwrap_or(false)
                                    || !mgr.has_session()
                                {
                                    break;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        });
    }

    /// 仅当内存会话仍存在且代次匹配 `expected_gen` 时才更新云端同步端点白名单，返回是否已采纳。
    fn update_cloud_endpoints_if_generation(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> bool {
        let local_id = self.endpoint.local_endpoint_id();
        let mut controller_eps = Vec::new();
        for raw in &cloud.controller_endpoint_ids {
            if let Ok(ep) = EndpointIdentity::parse(raw)
                && ep != local_id
                && !controller_eps.contains(&ep)
            {
                controller_eps.push(ep);
            }
        }
        let local_fingerprint = nndesk_infrastructure::current_machine_fingerprint_hex();
        let mut synced_eps = Vec::new();
        let mut local_custom_alias: Option<Option<String>> = None;
        for item in &cloud.devices {
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if ep == local_id {
                local_custom_alias = Some(normalize_local_custom_alias(item.alias.as_deref()));
                continue;
            }
            // 同主板指纹、非本机 = 删配置前的旧身份（无论在线离线，关闭服务
            // 未等离线时它还显示在线）：不进信任列表，也不抢本机 alias。
            if local_fingerprint.is_some()
                && item.machine_fingerprint.as_deref() == local_fingerprint.as_deref()
            {
                controller_eps.retain(|ctrl| ctrl != &ep);
                continue;
            }
            if is_controller_device_view(item) {
                if !controller_eps.contains(&ep) {
                    controller_eps.push(ep);
                }
            } else if !synced_eps.contains(&ep) {
                synced_eps.push(ep);
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return false;
        }
        guard.synced_endpoints = synced_eps;
        guard.controller_endpoints = controller_eps;
        if let Some(alias) = local_custom_alias {
            guard.local_custom_alias = alias;
        }
        guard.last_synced_instant = Some(Instant::now());
        true
    }

    /// 串行汇总基础访问策略与同账号免密端点并发布到 `HostSessionOrchestrator`。
    fn apply_effective_access_policy(&self) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let local_id = self.endpoint.local_endpoint_id();
        let (signed_in, synced_eps, controller_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.session.is_some(),
                guard.synced_endpoints.clone(),
                guard.controller_endpoints.clone(),
            )
        };
        if signed_in && allow_same {
            let now = Utc::now();
            for (ep, label) in synced_eps
                .into_iter()
                .map(|ep| (ep, "同账号信任设备"))
                .chain(
                    controller_eps
                        .into_iter()
                        .map(|ep| (ep, "同账号信任主控端")),
                )
            {
                if ep == local_id {
                    continue;
                }
                if !policy
                    .trusted_peers
                    .iter()
                    .any(|tp| tp.peer_endpoint == ep && !tp.revoked)
                {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: label.to_owned(),
                        granted_mode: AccessMode::FullControl,
                        trusted_at: now,
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
        }
        self.orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新服务被控端访问策略失败：{err}"))
    }
}

/// 归一化服务端返回的本机 alias：去空白、转小写，空即未绑定。
fn normalize_local_custom_alias(alias: Option<&str>) -> Option<String> {
    alias
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
}

/// 逐字段比对云端账号会话是否完全一致，用于避免未变更会话触发冗余注册与中继重绑。
fn same_stored_session(a: &StoredHostAccountSession, b: &StoredHostAccountSession) -> bool {
    a.server_url == b.server_url
        && a.username == b.username
        && a.token == b.token
        && a.relay_url == b.relay_url
        && a.relay_quic_port == b.relay_quic_port
        && a.relay_stun_ports == b.relay_stun_ports
        && a.relay_quic_cert_pem == b.relay_quic_cert_pem
        && a.nat_discovery == b.nat_discovery
}
