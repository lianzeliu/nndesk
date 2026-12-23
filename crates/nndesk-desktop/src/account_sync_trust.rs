//! 同账号受控主机设备簿合并、移动端 `controller_endpoint_ids` 免密信任白名单合成与入站握手按需刷新（`account_sync` 子模块）。
//!
//! 设计约束：
//! - `SqliteDeviceRepository` 仅写入受控桌面主机（`role == "host"`），严格剔除 `controller_endpoint_ids`
//!   及任何 `role == "controller"` / `os == "android" | "ios"` 条目，保证桌面设备列表零污染；
//! - `apply_effective_access_policy` 始终以纯净静态 `base_policy` 为基底叠加当前云端主机与移动端主控节点，
//!   当手机端退出登录（`DELETE /api/v1/devices/{id}`）后，下次心跳或入站预检自动将其从 `trusted_peers` 移除；
//! - `refresh_trust_for_incoming_peer` 通过 `sync_lock` 串行消重与短超时拉取，彻底消除 15s 心跳窗口内的竞态。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use chrono::{Local, Utc};
use nndesk_application::{
    clean_peer_display_name_for_os, is_placeholder_device_name,
    ports::{storage::DeviceRepository, transport::PeerAddress},
};
use nndesk_domain::{AccessMode, AccessPolicy, Device, EndpointIdentity, TrustRecord};
use tracing::{debug, warn};

use super::AccountSyncManager;
use crate::server_client::{
    PatchDeviceRequest, ServerDevicesListResponse, api_to_device_os, is_controller_device_view,
};

/// 入站握手触发按需同步的超时上限，兼顾局域网/公网快速响应与离线降级不拖慢 PIN 握手。
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
/// 未知入站节点触发按需云端白名单拉取的最小去抖间隔。
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
/// 已知云端信任节点入站复核吊销状态的最小去抖间隔（合并同手机并发打开的多条轻量/桌面流）。
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

impl AccountSyncManager {
    /// 将服务端返回的受控主机列表合并入本地 SQLite 设备簿，并提取同账号移动端主控白名单（绝不将手机写入设备簿）。
    /// 设计约束：所有写入前与提交时均校验 `expected_gen`，旧账号迟到的成功响应必须返回 `false` 且不得污染设备簿或动态信任。
    pub(super) async fn merge_cloud_devices(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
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
        let mut by_ep: HashMap<String, Device> = existing
            .into_iter()
            .map(|dev| (dev.endpoint_id.as_str().to_owned(), dev))
            .collect();

        let mut controller_endpoints = Vec::new();
        for raw_ctrl_id in &cloud.controller_endpoint_ids {
            let Ok(ep) = EndpointIdentity::parse(raw_ctrl_id) else {
                continue;
            };
            if self.is_self_endpoint(&ep) || controller_endpoints.contains(&ep) {
                continue;
            }
            controller_endpoints.push(ep);
        }

        // 上一轮账号同步集：本轮云端已消失的条目要连本地副本一起清掉，
        // 否则删配置重生成后旧本机会残留在「其他设备」里。手动保存的其他设备
        // 从未进过同步集，不受影响。
        let (previous_synced, previous_local_alias): (Vec<EndpointIdentity>, Option<String>) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.synced_endpoints.clone(),
                guard.local_custom_alias.clone(),
            )
        };
        // 本轮云端 endpoint 全集：别名接管迁移只删「云端已不存在的旧本地行」，
        // 旧行若仍在云端列表里是独立设备，删本地副本只会被下一轮同步重建。
        let cloud_endpoint_ids: std::collections::HashSet<String> = cloud
            .devices
            .iter()
            .map(|item| item.endpoint_id.trim().to_ascii_lowercase())
            .collect();
        let local_fingerprint = nndesk_infrastructure::current_machine_fingerprint_hex();
        let mut peer_hints = HashMap::new();
        // 本机 host 行暂缺（服务未注册/列表未含）时保留上一轮 alias 回填显示，
        // 不误清本机 ID；只有 host 行存在且 alias 为空才认定 ID 已被清除。
        let mut local_custom_alias: Option<String> = previous_local_alias;
        let mut synced_endpoints = Vec::new();
        let mut remote_count = 0usize;
        for item in &cloud.devices {
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if self.is_self_endpoint(&ep) {
                // 本机设备 alias 同步回主页显示（绑定在被控端 H 上，V 条目一般无 alias）。
                // 区分「host 行存在但 alias 空」（ID 已清除，清掉）与「host 行暂缺」
                // （保留上一轮回填）：纯主控 V 行出现不算 host 行，绝不据此误清；
                // 任一本机行带 alias 则以服务端值为准刷新。
                let item_alias = item
                    .alias
                    .as_deref()
                    .map(str::trim)
                    .filter(|alias| !alias.is_empty())
                    .map(|alias| alias.to_ascii_lowercase());
                if item_alias.is_some() {
                    local_custom_alias = item_alias;
                } else if !is_controller_device_view(item) {
                    local_custom_alias = None;
                }
                // 心跳拉取时若发现云端本机条目仍为历史占位名（如旧版 NNDesk-Host 或截断短码），
                // 而本机已解析出真实计算机名，则主动异步回补云端，无需等待重启。
                if is_placeholder_device_name(&item.name) {
                    let local_name = self
                        .device_name
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    if !is_placeholder_device_name(&local_name) {
                        self.spawn_cloud_name_repair(ep.as_str().to_owned(), local_name);
                    }
                }
                continue;
            }
            // 同主板指纹、非本机 = 删配置前的旧身份：无论在线离线都不进列表并清
            // 本地残留，只剩新本机。关闭服务没等离线就删配置时旧身份在服务端还
            // 显示在线，保留它会让旧 ID 挂在旧条目上、本机 alias 同步不过来。
            if local_fingerprint.is_some()
                && item.machine_fingerprint.as_deref() == local_fingerprint.as_deref()
            {
                controller_endpoints.retain(|ctrl| ctrl != &ep);
                if let Some(stale) = by_ep.remove(ep.as_str()) {
                    let _ = self.device_repo.delete_device(stale.id).await;
                }
                continue;
            }
            if is_controller_device_view(item) {
                if !controller_endpoints.contains(&ep) {
                    controller_endpoints.push(ep);
                }
                continue;
            }

            remote_count += 1;
            synced_endpoints.push(ep.clone());
            peer_hints.insert(
                ep.as_str().to_owned(),
                PeerAddress {
                    endpoint_id: ep.clone(),
                    relay_url: item.relay_url.clone(),
                    direct_addrs: item.direct_addrs.clone(),
                },
            );

            let item_os = api_to_device_os(&item.os);
            let mut dev = match by_ep.remove(ep.as_str()) {
                Some(mut existing_dev) => {
                    existing_dev.os = item_os;
                    if is_placeholder_device_name(&item.name) {
                        if !is_placeholder_device_name(&existing_dev.name) {
                            self.spawn_cloud_name_repair(
                                ep.as_str().to_owned(),
                                existing_dev.name.clone(),
                            );
                        } else {
                            let friendly = clean_peer_display_name_for_os(&item.name, item_os);
                            let _ = existing_dev.rename(friendly, now);
                        }
                    } else {
                        let _ = existing_dev.rename(&item.name, now);
                    }
                    existing_dev.favorite = item.favorite;
                    existing_dev
                }
                None => {
                    let clean_name = clean_peer_display_name_for_os(&item.name, item_os);
                    match Device::new(clean_name, ep.clone(), item_os, now) {
                        Ok(mut created) => {
                            created.favorite = item.favorite;
                            created
                        }
                        Err(_) => continue,
                    }
                }
            };
            // 别名接管合并：同一 alias 的旧 endpoint 本地行（云端已不存在）与新行并存时，
            // 把收藏/备注迁移到新行、保存密码随后迁键，旧行在新行落盘后删除，
            // 不留重复设备。旧行仍在云端列表则不动（独立设备，见 cloud_endpoint_ids）。
            let item_alias_norm = item
                .alias
                .as_deref()
                .map(str::trim)
                .filter(|alias| !alias.is_empty())
                .map(|alias| alias.to_ascii_lowercase());
            let mut alias_takeover_old_rows: Vec<Device> = Vec::new();
            if let Some(alias_norm) = &item_alias_norm {
                let old_keys: Vec<String> = by_ep
                    .iter()
                    .filter(|(old_ep, old_dev)| {
                        old_ep.as_str() != ep.as_str()
                            && !cloud_endpoint_ids.contains(old_ep.as_str())
                            && old_dev.custom_alias.as_deref().is_some_and(|old_alias| {
                                old_alias.trim().eq_ignore_ascii_case(alias_norm)
                            })
                    })
                    .map(|(old_ep, _)| old_ep.clone())
                    .collect();
                for old_key in old_keys {
                    if let Some(old_dev) = by_ep.remove(&old_key) {
                        alias_takeover_old_rows.push(old_dev);
                    }
                }
                if alias_takeover_old_rows.iter().any(|old| old.favorite) {
                    dev.favorite = true;
                }
                if dev
                    .notes
                    .as_deref()
                    .is_none_or(|notes| notes.trim().is_empty())
                    && let Some(notes) = alias_takeover_old_rows
                        .iter()
                        .find_map(|old| old.notes.clone())
                        .filter(|notes| !notes.trim().is_empty())
                {
                    dev.notes = Some(notes);
                }
            }
            // 同步服务端自定义 ID 到本地记录，侧栏/详情据此显示 ID。
            // 本循环只处理账号同步集内的设备，alias 以服务端为准：服务端为空
            // （ID 已被清除）时本地旧 ID 一并清掉，避免另一端仍显示旧 ID。
            // 分组已改为以同步集为准，清 alias 不会让设备卡在「我的设备」；
            // 同步集外设备（登出降级的无主行、「其他设备」本地保存的 ID）
            // 不进入本循环，本地 alias 不会被账号同步误删。
            dev.custom_alias = item
                .alias
                .as_deref()
                .map(str::trim)
                .filter(|alias| !alias.is_empty())
                .map(str::to_owned);
            if let Some(mac) = item.wol_mac.as_deref()
                && let Ok(parsed_mac) = nndesk_domain::MacAddress::parse(mac)
            {
                let mut wol = nndesk_domain::WakeOnLanConfig::new(parsed_mac);
                if let Some(broadcast) = item.wol_broadcast.as_deref().map(str::trim)
                    && !broadcast.is_empty()
                {
                    wol.broadcast_addr = broadcast.to_owned();
                }
                dev.wol = Some(wol);
            }
            if item.online {
                dev.mark_online(item.direct_addrs.clone(), now);
                // 服务端下发的该设备自测心跳延迟，供侧栏卡片展示。
                dev.latency_ms = item.latency_ms;
            } else {
                dev.mark_offline(now);
            }
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            match self
                .device_repo
                .save_cloud_synced_device_details(&dev)
                .await
            {
                Ok(()) => {
                    // 新行已落盘（含迁移的收藏/备注）才删旧行并迁保存密码，
                    // 任一步失败旧行/旧键保留，下轮同步重试，不丢数据。
                    for old_dev in &alias_takeover_old_rows {
                        crate::runtime::migrate_device_credential(
                            &self.vault,
                            old_dev.endpoint_id.as_str(),
                            ep.as_str(),
                        )
                        .await;
                        let _ = self.device_repo.delete_device(old_dev.id).await;
                    }
                }
                Err(err) => {
                    warn!(endpoint = %ep.short_label(), "写入云端同步设备至本地 SQLite 失败：{err}");
                }
            }
        }

        // 自愈兜底：若本地 SQLite 曾因历史原因残留与纯主控手机同 EndpointId 的条目，立即剔除。
        for ctrl_ep in &controller_endpoints {
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            if let Some(accidental) = by_ep.remove(ctrl_ep.as_str()) {
                let _ = self.device_repo.delete_device(accidental.id).await;
            }
        }

        // 清理上一轮同步集里本轮已消失的本地副本（服务端已删旧身份/解绑等），
        // 防止它们掉进「其他设备」残留。
        for prev_ep in &previous_synced {
            if synced_endpoints.contains(prev_ep) || self.is_self_endpoint(prev_ep) {
                continue;
            }
            if let Some(stale) = by_ep.remove(prev_ep.as_str()) {
                let _ = self.device_repo.delete_device(stale.id).await;
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return Ok(false);
        }
        guard.peer_hints = peer_hints;
        guard.synced_endpoints = synced_endpoints;
        guard.local_custom_alias = local_custom_alias;
        guard.controller_endpoints = controller_endpoints;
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
                        .map(|ep| (ep, "同账号信任移动设备")),
                )
            {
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

    /// 入站连接进入鉴权握手前按需刷新云端同账号信任白名单：
    /// 既解决手机刚登录尚未等到 15s 心跳时的首连免密，又确保手机刚退出登录 `DELETE` 吊销后即时撤销信任。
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
            let known_cloud =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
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
                .list_devices(&maybe_sess.server_url, &maybe_sess.token),
        )
        .await
        {
            Ok(Ok(cloud_resp)) => match self.merge_cloud_devices(expected_gen, &cloud_resp).await {
                Ok(true) => {
                    let _ = self.apply_effective_access_policy();
                }
                Ok(false) => {
                    debug!("入站预检云端响应属于已过期账号会话代次，已丢弃");
                }
                Err(err) => {
                    debug!("入站预检合并云端白名单失败：{err}");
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
    fn spawn_cloud_name_repair(&self, endpoint_id: String, known_real_name: String) {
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
            let req = PatchDeviceRequest {
                name: Some(known_real_name),
                favorite: None,
                ..Default::default()
            };
            if let Err(err) = api
                .patch_device(&sess.server_url, &sess.token, &endpoint_id, &req)
                .await
            {
                debug!(%endpoint_id, "回补云端占位设备名失败：{err}");
            }
        });
    }
}
