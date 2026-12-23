//! 自建服务器本机设备注册、15s 周期心跳与本地会话清理（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::ports::{
    storage::{SecretVault, SettingsStore},
    transport::{RelayPolicy, TransportEndpoint},
};
use nndesk_transport::CustomRelayHint;
use nndesk_ui::AccountSessionSnapshot;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::{
    ACCOUNT_SESSION_LOGOUT_MARKER_JSON, ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager,
    DiscoveredRelayInfo, HEARTBEAT_INTERVAL, StoredAccountSession, relay::hint_from_health,
};
use crate::{
    server_client::{
        HeartbeatDeviceRequest, RegisterDeviceRequest, ServerHealthResponse, device_os_to_api,
    },
    shared_peer::{current_device_os, resolve_effective_device_name},
};

impl AccountSyncManager {
    /// 启动恢复登录态后重新挂载发现提示。
    ///
    /// 设计原因：自建 STUN 站点与中继策略无关，纯 STUN 服务器（无 `relay_url`）也必须生效；
    /// QAD 端口与固定证书只由 `apply_relay_policy_with_hint` 在 `Custom` 下采用。
    pub(super) async fn reapply_matching_custom_relay_hint(&self) {
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if matches!(current.relay_policy, RelayPolicy::Disabled) {
            return;
        }
        let hint = self.nat_discovery_hint_for(&current.relay_policy);
        if hint != CustomRelayHint::default()
            && let Err(err) = self
                .endpoint
                .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                .await
        {
            warn!("启动恢复自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 把最新健康响应中的 STUN 站点与 QAD 提示实时推给端点。
    pub(super) async fn apply_health_hint(&self, health: &ServerHealthResponse) {
        let policy = self.endpoint.relay_policy();
        if matches!(policy, RelayPolicy::Disabled) {
            return;
        }
        let urls = match &policy {
            RelayPolicy::Custom(urls) => urls.clone(),
            RelayPolicy::Disabled => Vec::new(),
        };
        let hint = hint_from_health(&urls, &policy, health);
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy, hint)
            .await
        {
            warn!("应用自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 绑定本机节点并拉取当前账号受控主机与移动端白名单，合并入本地 SQLite 与同账号免 PIN 信任策略。
    /// 设计约束：跨网络 `.await` 绑定起始会话代次，任何旧账号的成功响应在提交前必须核验代次后被丢弃。
    pub(super) async fn register_local_and_sync(&self) -> Result<usize, String> {
        let _sync_guard = self.sync_lock.lock().await;
        let (sess, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let sess = guard
                .session
                .clone()
                .ok_or_else(|| "请先登录自建服务器账号后再同步设备".to_owned())?;
            (sess, self.session_generation.load(Ordering::SeqCst))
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
        let raw_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let effective_name = resolve_effective_device_name(&raw_name);
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective_name.clone();
        self.host_orchestrator.update_host_name(&effective_name);

        let reg_req = RegisterDeviceRequest {
            endpoint_id: local_id.as_str().to_owned(),
            name: effective_name,
            os: device_os_to_api(current_device_os()).to_owned(),
            // 系统服务委派模式下，桌面端以 `role = "controller"` 注册纯主控身份（不污染其他设备的主机列表，
            // 同时自动进入同账号 `controller_endpoint_ids` 免密白名单）；由系统服务独立以 `role = "host"` 注册。
            role: Some("controller".to_owned()),
            favorite: None,
            wol_mac: None,
            wol_broadcast: None,
            relay_url,
            direct_addrs,
            machine_fingerprint: nndesk_infrastructure::current_machine_fingerprint_hex(),
        };
        if !self.access_key_configured() {
            return Err("未配置访问密钥，已跳过设备注册（填好密钥后自动同步）".to_owned());
        }
        self.api
            .register_device(&sess.server_url, &sess.token, &reg_req)
            .await?;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            debug!("账号本机注册响应到达时登录会话已切换，已丢弃旧代次结果");
            return Ok(0);
        }

        let cloud_resp = self.api.list_devices(&sess.server_url, &sess.token).await?;
        if !self.merge_cloud_devices(expected_gen, &cloud_resp).await? {
            debug!("账号设备清单响应属于已过期会话代次，已丢弃");
            return Ok(0);
        }
        self.apply_effective_access_policy()?;
        Ok(cloud_resp.devices.len())
    }

    /// 重启 15s 周期心跳与设备/主控白名单拉取任务，先取消旧任务防重复并发。
    pub(super) async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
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
                        let (sess, expected_gen) = {
                            let guard = mgr
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (sess, mgr.session_generation.load(Ordering::SeqCst))
                        };
                        if !mgr.access_key_configured() {
                            // 未填访问密钥：不发心跳，避免空密钥被服务端拒刷屏；填好后下一周期自动恢复。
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
                        let heartbeat_result = mgr
                            .api
                            .heartbeat_device(&sess.server_url, &sess.token, &hb_req)
                            .await;
                        if let Ok((_, measured_ms)) = &heartbeat_result {
                            last_latency_ms = Some(*measured_ms);
                        }
                        if let Err(err) = heartbeat_result {
                            if err.contains("unauthorized") {
                                warn!("15s 心跳检测到账号会话令牌已失效，自动切回未登录态：{err}");
                                if let Err(clear_err) = mgr
                                    .clear_local_session_if_generation(expected_gen)
                                    .await
                                {
                                    warn!("心跳失效会话清理本地凭据失败：{clear_err}");
                                }
                                break;
                            }
                            if err.contains("not_found") {
                                let _ = mgr.register_local_and_sync().await;
                                continue;
                            }
                            debug!("自建服务器 15s 心跳上报失败：{err}");
                            continue;
                        }
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            debug!("心跳成功响应到达时账号会话已切换，停止旧心跳循环");
                            break;
                        }

                        let _sync_guard = mgr.sync_lock.lock().await;
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            break;
                        }
                        match mgr
                            .api
                            .list_devices(&sess.server_url, &sess.token)
                            .await
                        {
                            Ok(cloud_resp) => {
                                if matches!(
                                    mgr.merge_cloud_devices(expected_gen, &cloud_resp).await,
                                    Ok(true)
                                ) {
                                    let _ = mgr.apply_effective_access_policy();
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                warn!("心跳设备同步检测到账号令牌失效，自动切回未登录态：{err}");
                                drop(_sync_guard);
                                if let Err(clear_err) = mgr
                                    .clear_local_session_if_generation(expected_gen)
                                    .await
                                {
                                    warn!("心跳失效会话清理本地凭据失败：{clear_err}");
                                }
                                break;
                            }
                            Err(err) => {
                                debug!("心跳拉取账号设备清单失败：{err}");
                            }
                        }
                    }
                }
            }
        });
    }

    /// 仅当当前登录会话代次仍等于 `expected_gen` 时执行本地清理，防止延迟 401 误杀新会话。
    pub(super) async fn clear_local_session_if_generation(
        &self,
        expected_gen: u64,
    ) -> Result<bool, String> {
        self.clear_local_session_impl(expected_gen).await
    }

    /// 在 `session_op_lock` 串行保护下原子核验代次、推进代次并清理所有会话状态。
    /// 设计约束：先立即撤销内存会话与动态信任再删除 Vault；删除失败时回写注销墓碑并向调用方传播错误。
    async fn clear_local_session_impl(&self, expected_gen: u64) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Ok(false);
        }
        let policy_res = self.revoke_session_memory_locked().await;
        let vault_res = match self.vault.delete_secret(ACCOUNT_SESSION_VAULT_KEY).await {
            Ok(()) => Ok(()),
            Err(delete_err) => {
                // 删除失败时用墓碑覆盖旧凭据，防止下次启动静默恢复已注销账号。
                match self
                    .vault
                    .store_secret(
                        ACCOUNT_SESSION_VAULT_KEY,
                        ACCOUNT_SESSION_LOGOUT_MARKER_JSON,
                    )
                    .await
                {
                    Ok(()) => Err(format!(
                        "清除本地加密 Vault 账号会话失败（已写入注销墓碑）：{delete_err}"
                    )),
                    Err(marker_err) => Err(format!(
                        "清除本地加密 Vault 账号会话失败：{delete_err}；写入注销墓碑也失败：{marker_err}"
                    )),
                }
            }
        };
        match (policy_res, vault_res) {
            (Ok(()), Ok(())) => Ok(true),
            (Err(policy_err), Ok(())) => Err(policy_err),
            (Ok(()), Err(vault_err)) => Err(vault_err),
            (Err(policy_err), Err(vault_err)) => Err(format!("{policy_err}；{vault_err}")),
        }
    }

    /// 在已持有 `session_op_lock` 时立即推进代次、清空内存会话与动态端点并发布重置策略；
    /// 不触碰 Vault，确保后续持久层失败也绝不会保留旧账号的内存访问权限。
    async fn revoke_session_memory_locked(&self) -> Result<(), String> {
        // 在任何 await 前同步清除服务 desired，防止 401/登出期间轮询重新推送旧 Bearer。
        if let Some(ref svc) = self.service_host {
            svc.push_account_session_async(None);
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            // 代次推进与内存会话/动态端点清除必须处于同一把状态锁内，避免并发读取到旧代次配新会话。
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            guard.session = None;
            guard.local_custom_alias = None;
            guard.discovered_relay = DiscoveredRelayInfo::default();
            guard.last_synced_at = None;
            guard.last_synced_instant = None;
            guard.last_sync_count = 0;
            guard.peer_hints.clear();
            guard.synced_endpoints.clear();
            guard.controller_endpoints.clear();
        }
        let policy_res = self.apply_effective_access_policy();
        self.shutdown().await;
        policy_res
    }

    /// 登录/注册成功后的公共落盘、设备同步与心跳启动流程。
    /// 中继严格按用户配置的自建服务器地址走：服务器通告的 relay 只用于 QAD/STUN 提示匹配，
    /// 绝不据此自动切换或持久化中继策略。
    /// 设计约束：新会话提交时原子推进代次并清空旧账号动态端点/信任，避免旧账号权限残留到新身份。
    pub(super) async fn finish_auth_session(
        self: &Arc<Self>,
        server_url: String,
        username: String,
        token: String,
    ) -> Result<AccountSessionSnapshot, String> {
        let health_opt = self.api.health(&server_url).await.ok().map(|(h, _)| h);
        let relay_url = health_opt.as_ref().and_then(|h| h.relay_url.clone());
        let relay_quic_port = health_opt.as_ref().and_then(|h| h.relay_quic_port);
        let relay_quic_cert_pem = health_opt
            .as_ref()
            .and_then(|h| h.relay_quic_cert_pem.clone());

        let stored = StoredAccountSession {
            server_url,
            username,
            token,
            relay_url: relay_url.clone(),
            relay_quic_port,
            relay_stun_ports: health_opt
                .as_ref()
                .and_then(|health| health.relay_stun_ports),
            relay_quic_cert_pem,
            nat_discovery: health_opt.as_ref().and_then(|h| h.nat_discovery.clone()),
        };
        let discovered = health_opt
            .as_ref()
            .map(|health| DiscoveredRelayInfo {
                relay_url: health.relay_url.clone(),
                relay_quic_port: health.relay_quic_port,
                relay_stun_ports: health.relay_stun_ports,
                relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
                nat_discovery: health.nat_discovery.clone(),
            })
            .unwrap_or_default();
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码账号会话失败：{err}"))?;
        let installed_gen = {
            let _op_guard = self.session_op_lock.lock().await;
            self.vault
                .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                .await
                .map_err(|err| format!("写入加密 Vault 账号会话失败：{err}"))?;
            let installed_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.session = Some(stored);
                guard.local_custom_alias = None;
                guard.discovered_relay = discovered;
                guard.last_synced_at = None;
                guard.last_synced_instant = None;
                guard.last_sync_count = 0;
                guard.peer_hints.clear();
                guard.synced_endpoints.clear();
                guard.controller_endpoints.clear();
                self.session_generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            // 安装/替换会话后立即清除旧账号的动态信任策略，再继续后续中继与应用同步。
            self.apply_effective_access_policy()?;
            self.push_current_session_to_service_host();
            installed_gen
        };

        // 纯 STUN 服务器（无 `relay_url`）也必须把自建 STUN 站点推给端点（审计 P0-02）；
        // 通告与已配置中继不匹配时 hint 内部只保留 STUN 站点，不改中继策略。
        if let Some(health) = &health_opt {
            self.apply_health_hint(health).await;
        }

        // 注册/同步失败（没填密钥、服务端暂时拒绝等）不得阻断登录完成：会话已落盘，
        // 若在此 return Err 会留下「已登录但没启动心跳」的僵尸态，后填密钥也不自动同步。
        // 心跳照常启动周期重试，填好密钥时 set_server_access_key 立即再触发一轮。
        if let Err(err) = self.register_local_and_sync().await {
            warn!("登录已完成，设备注册/同步暂失败（心跳将周期重试）：{err}");
        }
        // host 行绑账号+alias 同步在登录完成前落定，列表只剩新机、旧 ID 立即显示。
        self.ensure_service_host_row_in_account().await;
        if self.session_generation.load(Ordering::SeqCst) == installed_gen {
            self.restart_heartbeat_task().await;
        }
        Ok(self.snapshot())
    }

    /// 缓存健康检查通告的中继地址、QAD 端口与固定证书 PEM。
    pub(super) fn record_discovered_health(&self, health: &ServerHealthResponse) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
    }

    /// 仅当当前登录代次仍匹配且存在会话时写入发现的中继元信息，返回是否采纳；
    /// 防止启动恢复的迟到健康响应污染已切换的新账号会话。
    pub(super) fn record_discovered_health_if_generation(
        &self,
        expected_gen: u64,
        health: &ServerHealthResponse,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return false;
        }
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
        true
    }

    /// 刷新已登录会话内存快照中的中继元信息；当 `relay_url`、`relay_quic_port` 或 `relay_quic_cert_pem`
    /// 较本地 Vault 缓存发生变化时同步加密写回 `EncryptedSecretVault`，确保下次冷启动直接使用最新 QAD 证书与端口。
    /// 设计约束：写回全程持有 `session_op_lock` 并在写入前核验 `expected_gen`，
    /// 保证过期启动恢复流程永远不能覆盖新登录账号所写入的 Vault 会话。
    pub(super) async fn update_session_relay_metadata_and_persist(
        &self,
        expected_gen: u64,
        health: &ServerHealthResponse,
    ) {
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return;
        }
        let updated_to_persist = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return;
            }
            let Some(sess) = guard.session.as_mut() else {
                return;
            };
            let changed = sess.relay_url != health.relay_url
                || sess.relay_quic_port != health.relay_quic_port
                || sess.relay_stun_ports != health.relay_stun_ports
                || sess.relay_quic_cert_pem != health.relay_quic_cert_pem
                || sess.nat_discovery != health.nat_discovery;
            if !changed {
                return;
            }
            sess.relay_url = health.relay_url.clone();
            sess.relay_quic_port = health.relay_quic_port;
            sess.relay_stun_ports = health.relay_stun_ports;
            sess.relay_quic_cert_pem = health.relay_quic_cert_pem.clone();
            sess.nat_discovery = health.nat_discovery.clone();
            sess.clone()
        };
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return;
        }
        match serde_json::to_vec(&updated_to_persist) {
            Ok(encoded) => {
                if let Err(err) = self
                    .vault
                    .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                    .await
                {
                    warn!("持久化刷新后的自建中继 QAD 元信息至加密 Vault 失败：{err}");
                }
            }
            Err(err) => {
                warn!("编码刷新后的账号会话 JSON 失败：{err}");
            }
        }
    }
}

/// 忽略首尾空白与尾部斜杠，判断自定义中继 URL 列表是否指向指定通告中继地址。
pub(super) fn urls_contain_relay(urls: &[String], advertised: &str) -> bool {
    let target = advertised.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    urls.iter().any(|entry| {
        entry
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(target)
    })
}
