//! 账号机器列表按指纹合并入本地设备簿 + trusted_endpoint_ids 免密白名单注入。
//!
//! 设计约束：
//! - 机器以 fingerprint 为主键合并（endpoint 变化仍同一台，保存密码随迁）；
//!   本机指纹行只回填 alias 不进列表；上一轮同步集消失的指纹连本地副本清掉；
//! - 分区按 `logged_in`：已登录进同步集（「我的设备」）；已退出且有 alias 的
//!   同记录变换为无指纹「其他设备」（保留备注/收藏/WoL 与按 endpoint 保存的
//!   无人值守密码，连接走 resolve+密码不免密）；已退出且无 alias 的不显示、
//!   连本地副本清掉。重新登录时按指纹/endpoint/alias 认领回同步集并清重复；
//! - 免密白名单只认 trusted_endpoint_ids，不再把机器列表 endpoint 自动信任，
//!   已退出机器的 endpoint 即使仍在白名单里也剔除；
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
use crate::server_client::{
    MachineView, MachinesListResponse, PatchMachineRequest, api_to_device_os,
};

/// 从无指纹本地记录中取走第一条满足条件者（认领为同一台机器的本地副本）。
fn take_other_device(
    devices: &mut Vec<Device>,
    matches: impl Fn(&Device) -> bool,
) -> Option<Device> {
    let pos = devices.iter().position(matches)?;
    Some(devices.remove(pos))
}

/// 判断无指纹本地记录的自定义 ID 是否与目标 alias 相同（忽略大小写与首尾空白）。
fn alias_matches(dev: &Device, alias: &str) -> bool {
    dev.custom_alias
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case(alias))
}

/// 取走与目标机器同 endpoint 或同 alias 的无指纹重复记录，防分区切换后双份并存。
fn take_other_duplicates(
    devices: &mut Vec<Device>,
    ep: &EndpointIdentity,
    alias: Option<&str>,
) -> Vec<Device> {
    let mut duplicates = Vec::new();
    let mut index = 0;
    while index < devices.len() {
        if devices[index].endpoint_id == *ep
            || alias.is_some_and(|value| alias_matches(&devices[index], value))
        {
            duplicates.push(devices.remove(index));
        } else {
            index += 1;
        }
    }
    duplicates
}

/// 从服务端机器视图解析 WoL 配置（MAC 非法时视为未配置，不阻断整轮同步）。
fn wol_from_machine(item: &MachineView) -> Option<nndesk_domain::WakeOnLanConfig> {
    let mac = item.wol_mac.as_deref()?;
    let parsed_mac = nndesk_domain::MacAddress::parse(mac).ok()?;
    let mut wol = nndesk_domain::WakeOnLanConfig::new(parsed_mac);
    if let Some(broadcast) = item
        .wol_broadcast
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        wol.broadcast_addr = broadcast.to_owned();
    }
    Some(wol)
}

/// 把服务端在线态/直连地址/延迟写入本地记录（同步集与退出分区共用同一口径）。
fn apply_machine_presence(dev: &mut Device, item: &MachineView, now: chrono::DateTime<Utc>) {
    if item.online {
        dev.mark_online(item.direct_addrs.clone(), now);
        dev.latency_ms = item.latency_ms;
    } else {
        dev.mark_offline(now);
        dev.lan_addresses = item.direct_addrs.clone();
    }
}

/// 按服务端机器名更新本地名：占位名不覆写本地真实名，返回是否需要回补云端真实名。
fn rename_from_machine(dev: &mut Device, item: &MachineView, now: chrono::DateTime<Utc>) -> bool {
    if is_placeholder_device_name(&item.name) {
        if !is_placeholder_device_name(&dev.name) {
            return true;
        }
        let friendly = clean_peer_display_name_for_os(&item.name, dev.os);
        let _ = dev.rename(friendly, now);
        false
    } else {
        let _ = dev.rename(&item.name, now);
        false
    }
}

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
        // 无指纹记录（「其他设备」）保留为列表：认领/去重既要按 endpoint 也要按 alias。
        let mut other_devices: Vec<Device> = Vec::new();
        for dev in existing {
            match &dev.machine_fingerprint {
                Some(fp) if !fp.trim().is_empty() => {
                    by_fingerprint.insert(fp.clone(), dev);
                }
                _ => other_devices.push(dev),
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
        // 已退出机器的 endpoint：免密白名单里即使残留也剔除，不免密。
        let mut logged_out_endpoints: Vec<EndpointIdentity> = Vec::new();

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
            let alias = item
                .alias
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let item_os = api_to_device_os(&item.os);

            if !item.logged_in {
                // 已退出账号分区：不进同步集/指纹映射/peer hint，连接走其他设备
                // 路径（resolve alias + 无人值守密码），不免密。
                logged_out_endpoints.push(ep.clone());
                let Some(alias) = alias else {
                    // 没设 ID 的机器退出后直接不显示：指纹副本与同 endpoint
                    // 无指纹副本一并清掉（保存密码留在 Vault，日后设 ID 再退出
                    // 时仍可恢复，不在此误删）。
                    if let Some(stale) = by_fingerprint.remove(&fingerprint) {
                        let _ = self.device_repo.delete_device(stale.id).await;
                    }
                    for stale in take_other_duplicates(&mut other_devices, &ep, None) {
                        let _ = self.device_repo.delete_device(stale.id).await;
                    }
                    continue;
                };
                // 同记录变换为「其他设备」：优先认领指纹副本（备注/收藏/WoL 与
                // 按 endpoint 保存的密码都随记录保留），其次同 endpoint、同 alias
                // 的无指纹副本（endpoint 在退出期间变化时靠 alias 认领并迁密码）。
                let existing_dev = by_fingerprint
                    .remove(&fingerprint)
                    .or_else(|| take_other_device(&mut other_devices, |dev| dev.endpoint_id == ep))
                    .or_else(|| {
                        take_other_device(&mut other_devices, |dev| alias_matches(dev, &alias))
                    });
                let duplicates =
                    take_other_duplicates(&mut other_devices, &ep, Some(alias.as_str()));
                let mut old_endpoints: Vec<String> = duplicates
                    .iter()
                    .map(|dev| dev.endpoint_id.as_str().to_owned())
                    .collect();
                if let Some(dev) = &existing_dev
                    && dev.endpoint_id != ep
                {
                    old_endpoints.push(dev.endpoint_id.as_str().to_owned());
                }
                let existed = existing_dev.is_some();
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
                // 退出分区不回补云端占位名（对方已退出，不代它改名）。
                let _ = rename_from_machine(&mut dev, item, now);
                if !existed {
                    // 首次见到已退出机器：收藏/WoL 以服务端为准落本地；
                    // 已有记录保留本地收藏/WoL，不被每轮同步覆写。
                    dev.favorite = item.favorite;
                    dev.wol = wol_from_machine(item);
                }
                dev.machine_fingerprint = None;
                dev.custom_alias = Some(alias);
                apply_machine_presence(&mut dev, item, now);
                if !self.session_generation_matches(expected_gen) {
                    return Ok(false);
                }
                // 重复副本先删再写，避免 endpoint/alias 唯一索引冲突整轮失败。
                for stale in duplicates {
                    let _ = self.device_repo.delete_device(stale.id).await;
                }
                // CloudSync 作用域按传入值写 alias/指纹（含指纹清空），
                // 普通保存的 COALESCE 兜底清不掉旧指纹、会残留同步集身份。
                self.device_repo
                    .save_cloud_synced_device_details(&dev)
                    .await
                    .map_err(|err| format!("写入已退出机器至本地设备簿失败：{err}"))?;
                for old_endpoint in old_endpoints {
                    crate::runtime::migrate_device_credential(
                        &self.vault,
                        &old_endpoint,
                        ep.as_str(),
                    )
                    .await;
                }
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

            // 按指纹找旧记录（endpoint 可变）；找不到再按 endpoint、alias 认领
            // 无指纹本地行（退出期间落的「其他设备」记录，重新登录认领回同步集，
            // 备注与保存密码随之保留，不再另留一份重复）。
            let existing_dev = by_fingerprint
                .remove(&fingerprint)
                .or_else(|| take_other_device(&mut other_devices, |dev| dev.endpoint_id == ep))
                .or_else(|| {
                    alias.as_deref().and_then(|value| {
                        take_other_device(&mut other_devices, |dev| alias_matches(dev, value))
                    })
                });
            let duplicates = take_other_duplicates(&mut other_devices, &ep, alias.as_deref());
            let mut old_endpoints: Vec<String> = duplicates
                .iter()
                .map(|dev| dev.endpoint_id.as_str().to_owned())
                .collect();
            if let Some(dev) = &existing_dev
                && dev.endpoint_id != ep
            {
                old_endpoints.push(dev.endpoint_id.as_str().to_owned());
            }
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
            if rename_from_machine(&mut dev, item, now) {
                self.spawn_cloud_name_repair(fingerprint.clone(), dev.name.clone());
            }
            dev.favorite = item.favorite;
            dev.machine_fingerprint = Some(fingerprint.clone());
            dev.custom_alias = alias;
            dev.wol = wol_from_machine(item);
            apply_machine_presence(&mut dev, item, now);
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            // 同 endpoint/alias 的无指纹重复副本先删再写，避免唯一索引冲突
            // 整轮失败，也保证回同步集后「其他设备」不再留一份重复。
            for stale in duplicates {
                let _ = self.device_repo.delete_device(stale.id).await;
            }
            self.device_repo
                .save_cloud_synced_device_details(&dev)
                .await
                .map_err(|err| format!("写入同步机器至本地设备簿失败：{err}"))?;
            for old_endpoint in old_endpoints {
                crate::runtime::migrate_device_credential(&self.vault, &old_endpoint, ep.as_str())
                    .await;
            }
        }

        // 本轮列表已无的指纹行（含上一轮同步集消失、重启后残留、换账号旧行）：
        // 连本地副本清掉，不掉进「其他设备」。无指纹本地记录不在此列
        // （已退出有 alias 的已在上面变换为无指纹记录保留）。
        for (fingerprint, stale) in by_fingerprint.drain() {
            if !current_fingerprints.contains(&fingerprint) {
                let _ = self.device_repo.delete_device(stale.id).await;
            }
        }
        // 已退出机器不免密：白名单残留其 endpoint 时剔除（单进程形态下
        // 主控/被控同 endpoint 时尤其不能靠残留白名单直连）。
        trusted_endpoints.retain(|ep| !logged_out_endpoints.contains(ep));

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
