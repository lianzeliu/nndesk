//! 无头被控端扩展能力（`PeerCapabilitiesExt`）、进程级零阻塞网络环境缓存与 `DiagProbeRequest` 微秒级回执助手。
//!
//! 根因设计约束（#86 P0-1 / P0-4 / P0-6）：
//! - `read_local_net_env_fast` 仅读取本机网卡与内核路由（IPv6/TUN），绝不隐式触发公网 STUN；
//! - `reply_diag_probe_request` 收到真实探测请求时后台单飞预热 STUN 拓扑，并优先沿活跃 `WebRtcSessionSlot` 回传；
//! - `collect_offered_clipboard_files` 自动经 `HostFileAccessGuard` 过滤敏感黑名单目录并登记会话显式分享白名单。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_protocol::ControlMessage;
use nndesk_transport::{
    IrohPeerTransport, build_diag_probe_response, detect_local_interface_env,
    detect_local_network_env, probe_stun_topology,
};

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 无头被控端扩展能力位：显式开启穿透 V3 与视频交付反馈（独立应用位已退役，不恢复）。
pub const HOST_EXT_FEATURE_BITS: u64 = nndesk_protocol::KNOWN_FEATURE_BITS
    | nndesk_protocol::FEAT_CURSOR_PRESENTATION
    | nndesk_protocol::FEAT_TRAVERSAL_V3
    | nndesk_protocol::FEAT_VIDEO_DELIVERY_FEEDBACK;

const STATIC_NIC_REFRESH_TTL: Duration = Duration::from_secs(15);
const STUN_ENV_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedEnvSlot {
    snapshot: PeerNetEnvSnapshot,
    nic_checked_at: Instant,
    stun_updated_at: Option<Instant>,
}

static LOCAL_NET_ENV_CACHE: OnceLock<RwLock<CachedEnvSlot>> = OnceLock::new();
static LOCAL_NET_ENV_REFRESHING: AtomicBool = AtomicBool::new(false);

/// 初始化使用与刷新相同的零发包采样，确保首次对端回包也包含内核路由信息。
fn env_cache() -> &'static RwLock<CachedEnvSlot> {
    LOCAL_NET_ENV_CACHE.get_or_init(|| {
        let fast = detect_local_interface_env();
        RwLock::new(CachedEnvSlot {
            snapshot: PeerNetEnvSnapshot {
                nat_kind: NatTopologyKind::Unknown,
                has_global_ipv6: fast.has_global_ipv6,
                tun_interface: fast.tun_interface,
                proxy_detected: false,
                hw_encode: false,
                capture_backend: String::new(),
                missing_permissions: Vec::new(),
            },
            nic_checked_at: Instant::now(),
            stun_updated_at: None,
        })
    })
}

/// 返回当前无头宿主操作系统采用的屏幕采集后端短标签。
pub fn default_platform_capture_backend_label() -> &'static str {
    #[cfg(windows)]
    {
        "DXGI"
    }
    #[cfg(target_os = "macos")]
    {
        "SCK"
    }
    #[cfg(target_os = "linux")]
    {
        match nndesk_media::capture::linux_session::detect_current_linux_display_backend() {
            Ok(nndesk_media::capture::linux_session::LinuxDisplayBackend::Wayland) => "PipeWire",
            _ => "X11",
        }
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        "Stub"
    }
}

/// 构造无头被控端向主控端发送的权威 `ControlMessage::PeerCapabilitiesExt`。
pub fn build_host_peer_capabilities_ext(hw_encode: bool, capture_backend: &str) -> ControlMessage {
    ControlMessage::PeerCapabilitiesExt {
        feature_bits: HOST_EXT_FEATURE_BITS,
        hw_encode,
        capture_backend: capture_backend.to_owned(),
    }
}

/// 缓存到期按完整诊断的接口与路由规则重采，避免对端收到缺少路由回退的 IPv6 结论。
pub fn read_local_net_env_fast() -> PeerNetEnvSnapshot {
    let nic_stale = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        guard.nic_checked_at.elapsed() >= STATIC_NIC_REFRESH_TTL
    };
    if nic_stale {
        let fast = detect_local_interface_env();
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot.has_global_ipv6 = fast.has_global_ipv6;
        guard.snapshot.tun_interface = fast.tun_interface;
        guard.nic_checked_at = Instant::now();
    }
    env_cache()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .snapshot
        .clone()
}

/// 后台单飞刷新代理与 STUN，网卡任务异常时采用快缓存同源的接口快照。
pub fn warm_local_net_env_async(runtime: &tokio::runtime::Handle) {
    let stale = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        guard
            .stun_updated_at
            .is_none_or(|ts| ts.elapsed() >= STUN_ENV_CACHE_TTL)
    };
    if !stale || LOCAL_NET_ENV_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    runtime.spawn(async move {
        let local_fut = tokio::task::spawn_blocking(detect_local_network_env);
        let stun_fut = probe_stun_topology();
        let (local_res, stun) = tokio::join!(local_fut, stun_fut);
        let local = local_res.unwrap_or_else(|_| detect_local_interface_env());
        let fresh = PeerNetEnvSnapshot {
            nat_kind: stun.topology.into_domain(),
            has_global_ipv6: local.has_global_ipv6,
            tun_interface: local.tun_interface,
            proxy_detected: local.proxy_detected,
            hw_encode: false,
            capture_backend: String::new(),
            missing_permissions: Vec::new(),
        };
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot = fresh;
        guard.nic_checked_at = Instant::now();
        guard.stun_updated_at = Some(Instant::now());
        drop(guard);
        LOCAL_NET_ENV_REFRESHING.store(false, Ordering::Release);
    });
}

/// `DiagProbeRequest` 无头被控端回包参数包。
pub(crate) struct DiagProbeReplyArgs<'a> {
    pub probe_id: u64,
    pub client_send_us: u64,
    pub echo_bytes: u32,
    pub hw_encode: bool,
    pub capture_backend: &'a str,
    pub missing_permissions: Vec<String>,
}

/// 被控端收到 `ControlMessage::DiagProbeRequest` 时零阻塞填充 `host_env` 并优先经活跃 WebRTC P2P 通道回传。
pub(crate) fn reply_diag_probe_request(
    peer: &Arc<IrohPeerTransport>,
    webrtc_slot: Option<&WebRtcSessionSlot>,
    args: DiagProbeReplyArgs<'_>,
) {
    if let Ok(current) = tokio::runtime::Handle::try_current() {
        warm_local_net_env_async(&current);
    }
    let mut host_env = read_local_net_env_fast();
    host_env.hw_encode = args.hw_encode;
    host_env.capture_backend = args.capture_backend.to_owned();
    host_env.missing_permissions = args.missing_permissions;
    let resp = build_diag_probe_response(
        args.probe_id,
        args.client_send_us,
        args.echo_bytes,
        host_env,
    );
    if !peer.try_enqueue_control(resp.clone()) {
        let peer_async = Arc::clone(peer);
        let slot_async = webrtc_slot.cloned();
        tokio::spawn(async move {
            if let Some(slot) = slot_async {
                let _ = slot.send_control_prefer_p2p(&peer_async, &resp).await;
            } else {
                let _ = peer_async.send_control(&resp).await;
            }
        });
    }
}

/// 旧版 `FEAT_REMOTE_FILE_OFFER` 剪贴板文件采集三态结果。
#[derive(Debug, PartialEq, Eq)]
pub enum LegacyClipboardFilesOutcome {
    /// 成功采集并登记白名单的顶层普通文件列表。
    Offered(Vec<nndesk_protocol::OfferedRemoteFile>),
    /// 当前剪贴板不含可供给的顶层普通文件（或已全部被安全策略过滤）。
    Empty,
    /// 读取失败（例如剪贴板瞬时占用），调用方不得推进游标并应下一拍重试。
    RetryLater,
}

/// 锁外准备完成的旧版剪贴板普通文件清单；尚未写入 `HostFileAccessGuard` 白名单。
#[derive(Debug)]
pub struct PreparedLegacyClipboardFiles {
    prepared_paths: Vec<PathBuf>,
    files: Vec<nndesk_protocol::OfferedRemoteFile>,
}

impl PreparedLegacyClipboardFiles {
    /// 返回即将下发给对端的顶层普通文件元数据列表。
    pub fn files(&self) -> &[nndesk_protocol::OfferedRemoteFile] {
        &self.files
    }

    /// 返回待在短临界区内写入白名单的已规范化文件路径。
    pub fn prepared_paths(&self) -> &[PathBuf] {
        &self.prepared_paths
    }

    /// 消费自身取出待发送的旧版文件列表。
    pub fn into_files(self) -> Vec<nndesk_protocol::OfferedRemoteFile> {
        self.files
    }

    /// 仅在状态复核通过后执行纯内存白名单原子提交。
    pub fn commit_whitelist(&self, file_guard: Option<&HostFileAccessGuard>) {
        let _ = self.commit_whitelist_with_rollback(file_guard);
    }

    /// 执行纯内存白名单提交并返回修订号绑定的回滚令牌，供发送前漂移或发送失败时精确撤销候选。
    pub fn commit_whitelist_with_rollback(
        &self,
        file_guard: Option<&HostFileAccessGuard>,
    ) -> Option<nndesk_infrastructure::ClipboardOfferRollback> {
        file_guard.and_then(|guard| {
            guard.commit_clipboard_offered_files_with_rollback(&self.prepared_paths)
        })
    }
}

/// 两阶段旧版剪贴板文件采集准备结果，使调用方能把慢 I/O 与 `ClipGate` 提交锁完全解耦。
#[derive(Debug)]
pub enum PreparedLegacyClipboardFilesOutcome {
    /// 至少存在一个通过安全校验的顶层普通文件，等待短临界区提交白名单后发送。
    Prepared(PreparedLegacyClipboardFiles),
    /// 读到了剪贴板文件列表，但全部被安全策略过滤或非普通文件；提交阶段应清空旧白名单。
    AllFiltered,
    /// 当前剪贴板不含新文件列表。
    Empty,
    /// 读取失败，调用方应保持旧游标并在下一拍重试。
    RetryLater,
}

/// 在锁外完成旧版 `FEAT_REMOTE_FILE_OFFER` 剪贴板文件读取、规范化、黑名单过滤与元数据收集（不修改白名单）。
pub fn prepare_offered_clipboard_files_since(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    cursor: &mut Option<u64>,
    file_guard: Option<&HostFileAccessGuard>,
) -> PreparedLegacyClipboardFilesOutcome {
    let prev_cursor = *cursor;
    let raw_paths: Vec<PathBuf> = match clipboard.poll_changed_files_since(cursor) {
        Ok(Some(paths)) if !paths.is_empty() => paths.into_iter().take(64).collect(),
        Ok(_) => return PreparedLegacyClipboardFilesOutcome::Empty,
        Err(err) => {
            *cursor = prev_cursor;
            tracing::warn!(%err, "无头被控端读取旧版剪贴板文件列表失败，等待下一拍重试");
            return PreparedLegacyClipboardFilesOutcome::RetryLater;
        }
    };
    let candidate_paths = match file_guard {
        Some(guard) => guard.prepare_clipboard_offered_files(&raw_paths),
        None => raw_paths,
    };
    let mut accepted_paths = Vec::new();
    let mut offered = Vec::new();
    for path in candidate_paths {
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        offered.push(nndesk_protocol::OfferedRemoteFile {
            file_name: name.to_owned(),
            remote_path: path.to_string_lossy().into_owned(),
            size_bytes: meta.len(),
        });
        accepted_paths.push(path);
    }
    if offered.is_empty() {
        PreparedLegacyClipboardFilesOutcome::AllFiltered
    } else {
        PreparedLegacyClipboardFilesOutcome::Prepared(PreparedLegacyClipboardFiles {
            prepared_paths: accepted_paths,
            files: offered,
        })
    }
}

/// 使用外部独立游标增量提取可供主控端按需拉取的普通文件列表（上限 64 个），返回三态结果并同步维护白名单。
pub fn collect_offered_clipboard_files_since(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    cursor: &mut Option<u64>,
    file_guard: Option<&HostFileAccessGuard>,
) -> LegacyClipboardFilesOutcome {
    match prepare_offered_clipboard_files_since(clipboard, cursor, file_guard) {
        PreparedLegacyClipboardFilesOutcome::Prepared(prepared) => {
            prepared.commit_whitelist(file_guard);
            LegacyClipboardFilesOutcome::Offered(prepared.into_files())
        }
        PreparedLegacyClipboardFilesOutcome::AllFiltered => {
            if let Some(guard) = file_guard {
                guard.commit_clipboard_offered_files(&[]);
            }
            LegacyClipboardFilesOutcome::Empty
        }
        PreparedLegacyClipboardFilesOutcome::Empty => LegacyClipboardFilesOutcome::Empty,
        PreparedLegacyClipboardFilesOutcome::RetryLater => LegacyClipboardFilesOutcome::RetryLater,
    }
}

/// 从无头被控端系统剪贴板增量提取普通文件列表（兼容旧签名：以临时游标薄包装 `collect_offered_clipboard_files_since`）。
pub fn collect_offered_clipboard_files(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    file_guard: Option<&HostFileAccessGuard>,
) -> Option<Vec<nndesk_protocol::OfferedRemoteFile>> {
    let mut cursor = None;
    match collect_offered_clipboard_files_since(clipboard, &mut cursor, file_guard) {
        LegacyClipboardFilesOutcome::Offered(files) => Some(files),
        LegacyClipboardFilesOutcome::Empty | LegacyClipboardFilesOutcome::RetryLater => None,
    }
}
