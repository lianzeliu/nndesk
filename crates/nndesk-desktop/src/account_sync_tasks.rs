//! 自建服务器机器同步周期（trust/report+machines/report+GET machines）、15s 心跳与会话清理。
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
use crate::server_client::ServerHealthResponse;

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

    /// 一轮完整同步：trust/report 本机主控 endpoint → machines/report 本机机器
    /// （alias 回填）→ GET machines 按指纹合并列表与 trusted 白名单。
    /// 空密钥不发任何请求并明确报错；失败写 sync_error 界面展示不吞；
    /// 401 令牌失效自动清会话。跨 await 核验代次，旧账号响应丢弃。
    pub(super) async fn report_local_and_sync(&self) -> Result<usize, String> {
        let result = self.report_local_and_sync_inner().await;
        match &result {
            Ok(_) => self.record_sync_error(None),
            Err(err) => {
                warn!("账号机器同步失败（界面已报错）：{err}");
                self.record_sync_error(Some(err.clone()));
            }
        }
        result
    }

    /// 同步内层：不写 sync_error，由外层统一记录。
    async fn report_local_and_sync_inner(&self) -> Result<usize, String> {
        if !self.access_key_configured() {
            return Err("未配置访问密钥，填好后自动同步".to_owned());
        }
        let _sync_guard = self.sync_lock.lock().await;
        let (sess, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let sess = guard
                .session
                .clone()
                .ok_or_else(|| "请先登录自建服务器账号后再同步".to_owned())?;
            (sess, self.session_generation.load(Ordering::SeqCst))
        };
        let sync_once: Result<usize, String> = async {
            self.api
                .report_trust(
                    &sess.server_url,
                    &sess.token,
                    self.endpoint.local_endpoint_id().as_str(),
                )
                .await?;
            let machine = self.report_local_machine(&sess).await?;
            if self.session_generation.load(Ordering::SeqCst) == expected_gen
                && let Some(alias) = machine
                    .alias
                    .as_deref()
                    .map(|alias| alias.trim().to_ascii_lowercase())
                    .filter(|alias| !alias.is_empty())
            {
                // report 响应 alias 先回填；为空时不误清，列表本机行为准确认清除。
                self.state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .local_custom_alias = Some(alias);
            }
            let list = self
                .api
                .list_machines(&sess.server_url, &sess.token)
                .await?;
            if !self.merge_machines(expected_gen, &list).await? {
                debug!("机器列表响应属于已过期会话代次，已丢弃");
                return Ok(0);
            }
            self.apply_effective_access_policy()?;
            // 返回数只计同步集（已登录）远程机器，与「我的设备」口径一致；
            // 已退出机器落「其他设备」或不显示，不计入。
            Ok(list
                .machines
                .iter()
                .filter(|item| {
                    item.logged_in && item.fingerprint != self.local_identity().fingerprint
                })
                .count())
        }
        .await;
        match sync_once {
            Err(err) if err.contains("unauthorized") => {
                warn!("同步检测到账号令牌已失效，自动切回未登录态：{err}");
                drop(_sync_guard);
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!("失效会话清理本地凭据失败：{clear_err}");
                }
                Err(err)
            }
            other => other,
        }
    }

    /// 重启 15s 周期同步任务（每周期一轮完整同步），先取消旧任务防重复并发。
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
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let signed_in = mgr
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .session
                            .is_some();
                        if !signed_in {
                            break;
                        }
                        if !mgr.access_key_configured() {
                            continue;
                        }
                        // 失败已写 sync_error 界面展示，下一周期重试。
                        let _ = mgr.report_local_and_sync().await;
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
            guard.fingerprint_by_endpoint.clear();
            guard.trusted_endpoints.clear();
            guard.sync_error = None;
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
                guard.fingerprint_by_endpoint.clear();
                guard.trusted_endpoints.clear();
                guard.sync_error = None;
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

        // 同步失败（没填密钥等）不阻断登录完成，但必须写 sync_error 界面报错；
        // 心跳照常启动周期重试，填好密钥时 set_server_access_key 立即再触发一轮。
        if let Err(err) = self.report_local_and_sync().await {
            warn!("登录已完成，机器同步暂失败（界面已报错，心跳周期重试）：{err}");
        }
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
