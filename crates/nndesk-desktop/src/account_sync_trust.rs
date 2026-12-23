//! 账号机器列表按指纹合并入本地设备簿 + trusted_endpoint_ids 免密白名单注入。
//!
//! 设计约束：
//! - 机器以 fingerprint 为主键合并（endpoint 变化仍同一台，保存密码随迁）；
//!   本机指纹行只回填 alias 不进列表；上一轮同步集消失的指纹连本地副本清掉，
//!   「其他设备」本地记录（无指纹）不受影响，分组/隐藏不跟 alias 走；
//! - 免密白名单只认 trusted_endpoint_ids，不再把机器列表 endpoint 自动信任；
//! - 合并写入失败向上报错（界面展示），不吞。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use chrono::{Local, Utc};
use nndesk_application::{
    clean_peer_display_name_for_os, is_placeholder_device_name,
    ports::{storage::DeviceRepository, transport::PeerAddress},
};
use nndesk_domain::{AccessMode, Device, EndpointIdentity, TrustRecord};
use tracing::{debug, warn};

use super::AccountSyncManager;
use crate::server_client::{MachinesListResponse, PatchMachineRequest, api_to_device_os};

/// 入站握手触发按需同步的超时上限，兼顾局域网/公网快速响应与离线降级不拖慢 PIN 握手。
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
/// 未知入站节点触发按需云端白名单拉取的最小去抖间隔。
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
/// 已知云端信任节点入站复核吊销状态的最小去抖间隔（合并同手机并发打开的多条轻量/桌面流）。
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

impl AccountSyncManager {
    /// 将账号机器列表按指纹合并入本地设备簿，并提取 trusted 免密白名单。
    /// 本机指纹行只回填 alias；写入失败报错不吞；旧代次响应返回 false 丢弃。
    pub(super) async fn merge_machines(
        &self,
        expected_gen: u64,
        cloud: &MachinesListResponse,
    ) -> Result<bool, String> {
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        let now = Utc::now();
        let existing = self
            .device_repo
            .list_devices()
            .await
            .map_err(|err| format!("读取本地设备簿失败：{err}"))?;
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        let mut by_fingerprint: HashMap<String, Device> = HashMap::new();
        let mut by_endpoint: HashMap<String, Device> = HashMap::new();
        for dev in existing {
            match &dev.machine_fingerprint {
                Some(fp) if !fp.trim().is_empty() => {
                    by_fingerprint.insert(fp.clone(), dev);
                }
                _ => {
                    by_endpoint.insert(dev.endpoint_id.as_str().to_owned(), dev);
                }
            }
        }

        let mut trusted_endpoints = Vec::new();
        for raw in &cloud.trusted_endpoint_ids {
            let Ok(ep) = EndpointIdentity::parse(raw) else {
                continue;
            };
            if self.is_self_endpoint(&ep) || trusted_endpoints.contains(&ep) {
                continue;
            }
            trusted_endpoints.push(ep);
        }

        let previous_local_alias = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .local_custom_alias
            .clone();
        let local_fingerprint = self.local_identity().fingerprint;
        let mut peer_hints = HashMap::new();
        let mut local_custom_alias = previous_local_alias;
        let mut synced_endpoints = Vec::new();
        let mut fingerprint_by_endpoint = HashMap::new();
        let mut current_fingerprints: HashSet<String> = HashSet::new();

        for item in &cloud.machines {
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            let fingerprint = item.fingerprint.trim().to_owned();
            if fingerprint.is_empty() {
                continue;
            }
            current_fingerprints.insert(fingerprint.clone());
            if fingerprint == local_fingerprint {
                // 本机行：alias 以服务端为准回填（含空=未设置/被强抢），不进列表。
                local_custom_alias = item
                    .alias
                    .as_deref()
                    .map(|alias| alias.trim().to_ascii_lowercase())
                    .filter(|alias| !alias.is_empty());
                if let Some(stale) = by_fingerprint.remove(&fingerprint) {
                    let _ = self.device_repo.delete_device(stale.id).await;
                }
                continue;
            }
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if self.is_self_endpoint(&ep) {
                continue;
            }
            synced_endpoints.push(ep.clone());
            fingerprint_by_endpoint.insert(ep.as_str().to_owned(), fingerprint.clone());
            peer_hints.insert(
                ep.as_str().to_owned(),
                PeerAddress {
                    endpoint_id: ep.clone(),
                    relay_url: item.relay_url.clone(),
                    direct_addrs: item.direct_addrs.clone(),
                },
            );

            let item_os = api_to_device_os(&item.os);
            // 按指纹找旧记录（endpoint 可变）；找不到再按 endpoint 认领无指纹本地行。
            let existing_dev = by_fingerprint
                .remove(&fingerprint)
                .or_else(|| by_endpoint.remove(ep.as_str()));
            let previous_endpoint = existing_dev
                .as_ref()
                .map(|dev| dev.endpoint_id.as_str().to_owned())
                .filter(|old| old != ep.as_str());
            let mut dev = match existing_dev {
                Some(mut dev) => {
                    dev.endpoint_id = ep.clone();
                    dev.os = item_os;
                    dev
                }
                None => {
                    let clean_name = clean_peer_display_name_for_os(&item.name, item_os);
                    match Device::new(clean_name, ep.clone(), item_os, now) {
                        Ok(created) => created,
                        Err(_) => continue,
                    }
                }
            };
            if is_placeholder_device_name(&item.name) {
                if !is_placeholder_device_name(&dev.name) {
                    self.spawn_cloud_name_repair(fingerprint.clone(), dev.name.clone());
                } else {
                    let friendly = clean_peer_display_name_for_os(&item.name, item_os);
                    let _ = dev.rename(friendly, now);
                }
            } else {
                let _ = dev.rename(&item.name, now);
            }
            dev.favorite = item.favorite;
            dev.machine_fingerprint = Some(fingerprint.clone());
            dev.custom_alias = item
                .alias
                .as_deref()
                .map(str::trim)
                .filter(|alias| !alias.is_empty())
                .map(str::to_owned);
            dev.wol = match item.wol_mac.as_deref() {
                Some(mac) => match nndesk_domain::MacAddress::parse(mac) {
                    Ok(parsed_mac) => {
                        let mut wol = nndesk_domain::WakeOnLanConfig::new(parsed_mac);
                        if let Some(broadcast) = item
                            .wol_broadcast
                            .as_deref()
                            .map(str::trim)
                            .filter(|b| !b.is_empty())
                        {
                            wol.broadcast_addr = broadcast.to_owned();
                        }
                        Some(wol)
                    }
                    Err(_) => None,
                },
                None => None,
            };
            if item.online {
                dev.mark_online(item.direct_addrs.clone(), now);
                dev.latency_ms = item.latency_ms;
            } else {
                dev.mark_offline(now);
                dev.lan_addresses = item.direct_addrs.clone();
            }
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            // endpoint 被另一条无指纹旧行占着时先删旧行，避免唯一索引冲突整轮失败。
            if let Some(stale) = by_endpoint.remove(ep.as_str()) {
                let _ = self.device_repo.delete_device(stale.id).await;
            }
            self.device_repo
                .save_cloud_synced_device_details(&dev)
                .await
                .map_err(|err| format!("写入同步机器至本地设备簿失败：{err}"))?;
            if let Some(old_endpoint) = previous_endpoint {
                crate::runtime::migrate_device_credential(&self.vault, &old_endpoint, ep.as_str())
                    .await;
            }
        }

        // 本轮列表已无的指纹行（含上一轮同步集消失、重启后残留、换账号旧行）：
        // 连本地副本清掉，不掉进「其他设备」。无指纹本地记录不在此列。
        for (fingerprint, stale) in by_fingerprint.drain() {
            if !current_fingerprints.contains(&fingerprint) {
                let _ = self.device_repo.delete_device(stale.id).await;
            }
        }

        let remote_count = synced_endpoints.len();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return Ok(false);
        }
        guard.peer_hints = peer_hints;
        guard.synced_endpoints = synced_endpoints;
        guard.fingerprint_by_endpoint = fingerprint_by_endpoint;
        guard.local_custom_alias = local_custom_alias;
        guard.trusted_endpoints = trusted_endpoints;
        guard.last_sync_count = remote_count;
        guard.last_synced_at = Some(Local::now().format("%H:%M:%S").to_string());
        guard.last_synced_instant = Some(Instant::now());
        Ok(true)
    }

    /// 核验当前登录会话仍存在且代次等于 `expected_gen`，防止旧账号成功响应在切换后提交动态信任。
    fn session_generation_matches(&self, expected_gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen && guard.session.is_some()
    }

    /// 在 `policy_apply_lock` 保护下将基础 `AccessPolicy` 与同账号免 PIN 信任节点合成后写入被控端编排器。
    pub(super) fn apply_effective_access_policy(&self) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.apply_effective_access_policy_locked()
    }

    /// 已持有 `policy_apply_lock` 时执行的有效访问策略合成与发布共享路径。
    /// 设计约束：每次合成先剔除保留标签的动态信任条目，确保切换/注销后旧账号设备无法以静态白名单残留。
    pub(super) fn apply_effective_access_policy_locked(&self) -> Result<(), String> {
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        policy.trusted_peers.retain(|tp| {
            tp.display_name != "同账号信任设备" && tp.display_name != "同账号信任移动设备"
        });
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (signed_in, trusted_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.session.is_some(), guard.trusted_endpoints.clone())
        };

        if signed_in && allow_same {
            let now = Utc::now();
            // 免密白名单只认 trusted_endpoint_ids（各端 trust/report 的主控 endpoint）。
            for ep in trusted_eps {
                let label = "同账号信任设备";
                if self.is_self_endpoint(&ep) {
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

        self.host_orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新被控端访问策略失败：{err}"))
    }

    /// 入站握手前按需刷新 trusted 白名单：新登录主控首连免密、登出 DELETE trust 后即时撤销。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if self.is_self_endpoint(peer) {
            return;
        }
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !allow_same {
            return;
        }
        let is_statically_trusted = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked);
        if is_statically_trusted {
            return;
        }
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if !signed_in || !self.access_key_configured() {
            // 入站预检是自动路径：未填密钥不拉设备列表刷被拒日志，沿用缓存信任。
            return;
        }

        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };

        let (maybe_sess, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            let known_cloud = guard.trusted_endpoints.contains(peer);
            let debounce = if known_cloud {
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
            (sess, self.session_generation.load(Ordering::SeqCst))
        };

        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api
                .list_machines(&maybe_sess.server_url, &maybe_sess.token),
        )
        .await
        {
            Ok(Ok(cloud_resp)) => match self.merge_machines(expected_gen, &cloud_resp).await {
                Ok(true) => {
                    let _ = self.apply_effective_access_policy();
                }
                Ok(false) => {
                    debug!("入站预检云端响应属于已过期账号会话代次，已丢弃");
                }
                Err(err) => {
                    warn!("入站预检合并云端白名单失败：{err}");
                    self.record_sync_error(Some(err));
                }
            },
            Ok(Err(err)) if err.contains("unauthorized") => {
                warn!("入站预检发现桌面端账号令牌已失效，清理过期会话：{err}");
                drop(_sync_guard);
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!("入站预检失效会话清理本地凭据失败：{clear_err}");
                }
            }
            Ok(Err(err)) => {
                debug!("入站预检刷新云端白名单暂不可用，沿用最近缓存：{err}");
            }
            Err(_) => {
                debug!("入站预检刷新云端白名单超时，沿用最近缓存继续握手");
            }
        }
    }

    /// 当云端设备名仍为占位值而本地已知真实设备名时，异步将真实设备名回补至云端。
    fn spawn_cloud_name_repair(&self, fingerprint: String, known_real_name: String) {
        if !self.access_key_configured() {
            // 自动回补路径统一门控：未填密钥不发 PATCH 刷被拒日志。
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
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            let req = PatchMachineRequest {
                name: Some(known_real_name),
                ..Default::default()
            };
            if let Err(err) = api
                .patch_machine(&sess.server_url, &sess.token, &fingerprint, &req)
                .await
            {
                debug!("回补云端占位机器名失败：{err}");
            }
        });
    }
}
