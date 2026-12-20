//! 免视频流轻量 Plane 0+3 会话池与按设备/会话隔离的传输解析（`DesktopRuntime` 子模块）：
//! - 优先按 `effective_device_id`（含一次性远程协助 `DeviceId(session_id.0)`）命中已打开会话的底层 `PeerTransport`；
//! - 未开启远程桌面窗口时自动按需建立 `decodable_codecs = []` 的纯 Plane 0+3 轻量 QUIC 会话（不拉起被控端 DXGI 屏幕采集与视频编码器），
//!   同时服务于独立文件传输、免桌面端口映射与独立远程持久化终端！
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        storage::DeviceRepository,
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};
use nndesk_domain::{AccessMode, DeviceId, EndpointIdentity, StreamProfile};
use tokio_util::sync::CancellationToken;

use super::{CachedFileTransport, DesktopRuntime};
use crate::shared_peer::{current_device_os, now_unix_us};

impl DesktopRuntime {
    /// 驱逐并回收指定节点的缓存轻量 Plane 0+3 连接。
    pub fn evict_file_transport(&self, endpoint_id: &EndpointIdentity) {
        let removed = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(endpoint_id);
        if let Some(entry) = removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("evict lightweight transport", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 按设备主键检查 4 类消费者（活跃端口映射监听/启用规则、打开态终端窗、打开态文件传输窗、进行中文件传输任务）：
    /// 当全部消费者均为空时，立即关闭并驱逐该设备缓存的免视频轻量 `CachedFileTransport`。
    pub fn reclaim_idle_file_transport(&self, device_id: DeviceId) {
        let has_active_pf_listener = self
            .port_forward_runtime
            .active_count_for_session(nndesk_domain::SessionId(device_id.0), Some(device_id))
            > 0;
        if has_active_pf_listener {
            return;
        }
        let has_enabled_pf_rule = {
            let owners = self
                .port_forward_owners
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.port_forward
                .list_rules()
                .into_iter()
                .any(|rule| rule.enabled && owners.get(&rule.id) == Some(&device_id))
        };
        if has_enabled_pf_rule {
            return;
        }
        if self
            .active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&device_id)
        {
            return;
        }
        if self
            .transfer_manager
            .has_active_transfers_for_device(device_id)
        {
            return;
        }
        self.force_evict_file_transport_for_device(device_id);
    }

    /// 兼容入口：委托调用 `reclaim_idle_file_transport` 执行多消费者感知的空闲轻量连接回收。
    pub fn evict_file_transport_for_device(&self, device_id: DeviceId) {
        self.reclaim_idle_file_transport(device_id);
    }

    /// 强制驱逐并关闭指定设备的全部缓存免视频轻量连接，返回实际驱逐条数（供用户显式断开设备连接时使用）。
    pub fn force_evict_file_transport_for_device(&self, device_id: DeviceId) -> usize {
        let removed: Vec<CachedFileTransport> = {
            let mut guard = self
                .file_transports
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let matched_keys: Vec<EndpointIdentity> = guard
                .iter()
                .filter(|(_, entry)| entry.device_id == device_id)
                .map(|(ep, _)| ep.clone())
                .collect();
            matched_keys
                .into_iter()
                .filter_map(|ep| guard.remove(&ep))
                .collect()
        };
        let count = removed.len();
        for entry in removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("lightweight transport evicted", deadline.as_instant())
                    .await;
            });
        }
        count
    }

    /// 获取目标设备（或一次性协助会话）的 Plane 3 传输句柄：
    /// 1. **会话优先**：若存在匹配 `effective_device_id` / `device_id` 的活跃 `LiveViewerSession`，直接复用其 `SessionMultiplexer`；
    /// 2. **缓存复用**：若已有存活的免视频轻量 Plane 0+3 连接则直接返回；
    /// 3. **按需建链**：拨号建立 `decodable_codecs = []` 的免视频流轻量 Plane 0+3 QUIC 会话，并同步热替换关联的端口映射句柄。
    pub async fn get_or_connect_file_transport(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<(EndpointIdentity, Arc<dyn PeerTransport>, bool), String> {
        let _connection_guard = lightweight_connect_guard(device_id).await;
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id)
            && let Some(transport) = session.active_transport()
        {
            return Ok((session.snapshot().target_endpoint, transport, false));
        }

        let device = match self
            .device_repo
            .get_device(device_id)
            .await
            .map_err(|err| err.to_string())?
        {
            Some(dev) => dev,
            None if let Some(dev) = self.resolve_device_record(device_id) => dev,
            None => self
                .directory
                .list_merged_devices()
                .await
                .map_err(|err| format!("查询目标设备失败：{err}"))?
                .into_iter()
                .find(|dev| dev.id == device_id)
                .ok_or_else(|| {
                    "未找到目标设备或当前一次性远程协助会话已断开，请重新建立连接".to_owned()
                })?,
        };
        let endpoint_id = device.endpoint_id.clone();

        if let Some(session) = self
            .active_sessions_for_device(device_id, endpoint_id.as_str())
            .into_iter()
            .rev()
            .find(|s| s.active_transport().is_some())
            && let Some(transport) = session.active_transport()
        {
            return Ok((endpoint_id, transport, false));
        }

        if self.is_local_self_endpoint(&endpoint_id) {
            return Err(
                "目标设备指向本机自身节点，请先通过本机协助码建立回环桌面会话后再打开文件传输、端口映射或远程终端"
                    .to_owned(),
            );
        }

        if let Some(cached) = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&endpoint_id)
            .filter(|entry| !entry.cancel.is_cancelled())
            .map(|entry| Arc::clone(&entry.transport))
        {
            return Ok((endpoint_id, cached, true));
        }

        let mut peer_addr = PeerAddress::from_endpoint(endpoint_id.clone());
        peer_addr.direct_addrs = device.lan_addresses.clone();
        let cloud_hint = self.account_sync.peer_address_hint(endpoint_id.as_str());
        crate::shared_peer::enrich_peer_address_with_hints(&mut peer_addr, cloud_hint.as_ref());

        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(12));
        let endpoint_port: Arc<dyn TransportEndpoint> = self.endpoint.clone();
        let transport: Arc<dyn PeerTransport> = Arc::from(
            endpoint_port
                .connect(peer_addr.clone(), deadline.as_instant())
                .await
                .map_err(|err| format!("建立轻量 Plane 0+3 会话失败：{err}"))?,
        );

        let settings = self.cached_settings();
        let mut light_profile = StreamProfile::balanced();
        light_profile.target_fps = 30;
        light_profile.audio_enabled = false;
        light_profile.clipboard_sync = false;
        let mut headless_caps = self.codec_report().viewer_capabilities();
        // 关键：清空 `supported_codecs` 显式告知被控端此会话为免视频流纯工具通道（仅启用 Plane 0 控制与 Plane 3 批量流）！
        headless_caps.supported_codecs.clear();

        let connect_req = ViewerConnectRequest {
            target: peer_addr,
            device_id: Some(device_id),
            access_mode: AccessMode::FullControl,
            profile: light_profile,
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"trusted-peer".to_vec(),
            capabilities: headless_caps,
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let handshake = async {
            let granted = execute_viewer_auth(&transport, &connect_req, deadline).await?;
            if granted != AccessMode::FullControl {
                return Err(AppError::PermissionDenied(
                    "对端仅授予观看权限，无法开启文件传输、端口映射或远程终端".to_owned(),
                ));
            }
            // 轻量工具会话不广告任何扩展能力（应用目录已删除）。
            transport
                .send_control(&ControlMessage::PeerCapabilitiesExt {
                    feature_bits: 0,
                    hw_encode: false,
                    capture_backend: String::new(),
                })
                .await?;
            execute_viewer_stream_negotiation(&transport, &connect_req, deadline).await
        }
        .await;

        let bootstrap = match handshake {
            Ok(b) => b,
            Err(err) => {
                let _ = transport
                    .close(
                        "lightweight session handshake failed",
                        deadline.as_instant(),
                    )
                    .await;
                return Err(format!(
                    "轻量会话通道鉴权失败（若尚未配对信任请先建立一次远控连接）：{err}"
                ));
            }
        };
        if let Some(real_host_name) = bootstrap.remote_host_name {
            self.heal_peer_device_name(endpoint_id.clone(), bootstrap.remote_os, real_host_name);
        }

        self.port_forward_runtime.rebind_transport_for_session(
            nndesk_domain::SessionId(device_id.0),
            Some(device_id),
            Arc::clone(&transport),
        );

        let cancel = CancellationToken::new();
        let my_generation = self
            .file_transport_generation
            .fetch_add(1, Ordering::AcqRel);
        let previous = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                endpoint_id.clone(),
                CachedFileTransport {
                    generation: my_generation,
                    device_id,
                    transport: Arc::clone(&transport),
                    cancel: cancel.clone(),
                },
            );
        if let Some(old) = previous {
            old.cancel.cancel();
            let old_transport = old.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = old_transport
                    .close("replaced lightweight transport", deadline.as_instant())
                    .await;
            });
        }

        let drain_cancel = cancel;
        let drain_transport = Arc::clone(&transport);
        let rt_weak = Arc::downgrade(self);
        let ep_for_drain = endpoint_id.clone();
        self.runtime_handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = drain_cancel.cancelled() => break,
                    res = drain_transport.recv_video_frame() => {
                        if !matches!(res, Ok(Some(_))) {
                            break;
                        }
                    }
                    res = drain_transport.recv_control() => match res {
                        Ok(Some(ControlMessage::HostInfo {
                            host_os,
                            host_name,
                            ..
                        })) => {
                            if let Some(rt) = rt_weak.upgrade() {
                                rt.heal_peer_device_name(
                                    ep_for_drain.clone(),
                                    Some(host_os),
                                    host_name,
                                );
                            }
                        }
                        Ok(Some(ControlMessage::Ping { seq, client_ts_us })) => {
                            let _ = drain_transport
                                .send_control(&ControlMessage::Pong {
                                    seq,
                                    client_ts_us,
                                    host_rx_us: now_unix_us(),
                                })
                                .await;
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    },
                }
            }
            drain_cancel.cancel();
            if let Some(rt) = rt_weak.upgrade() {
                let mut guard = rt.file_transports.lock().unwrap_or_else(|p| p.into_inner());
                if guard
                    .get(&ep_for_drain)
                    .is_some_and(|entry| entry.generation == my_generation)
                {
                    guard.remove(&ep_for_drain);
                }
            }
        });

        Ok((endpoint_id, transport, true))
    }
}

/// 按设备串行化轻量会话建链，避免并发消费者重复拨号互相顶替缓存连接。
async fn lightweight_connect_guard(device_id: DeviceId) -> tokio::sync::OwnedMutexGuard<()> {
    use std::collections::HashMap;
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<DeviceId, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let lock = {
        let mut guard = LOCKS
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Arc::clone(guard.entry(device_id).or_default())
    };
    lock.lock_owned().await
}
