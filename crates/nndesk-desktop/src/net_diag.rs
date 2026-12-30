//! 桌面端被控能力扩展（`PeerCapabilitiesExt`）、进程级零阻塞网络环境缓存与 `DiagProbeRequest` 微秒级回执助手。
//!
//! 根因设计约束（#86 P0-1 / P0-4 / P0-6）：
//! - **UI 渲染期零网络请求**：`read_local_net_env_fast` 与 `read_local_net_probe_fast` 仅读取/刷新本机网卡与内核路由信息
//!   （IPv6 + TUN 虚拟网卡识别），**绝不在 GPUI `render()` 中隐式触发公网 STUN 探测**，避免冷启动离线/沙箱/DNS 受限时刷出虚假告警；
//! - **实测态显式区分**：`CachedEnvSlot` 独立记录 `stun_probed`、探测耗时、公网反射地址与检测时间戳；仅当用户点击
//!   「无感诊断」或被控端收到对端真实 `DiagProbeRequest` 时才执行异步公网 STUN 探测；
//! - **WebRTC P2P 优先回包**：`reply_diag_probe_request` 优先经活跃 `WebRtcSessionSlot` 回传，使浏览器端测得真实 P2P RTT 与下行吞吐。
//!
//! @author kongweiguang

use std::{
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Local;
use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_media::CaptureBackendKind;
use nndesk_transport::{detect_local_interface_env, detect_local_network_env, probe_stun_topology};
use nndesk_ui::LocalNetProbeSnapshot;

/// 被控端对外声明支持的扩展特性位全集（供能力展示复用）。
pub const HOST_EXT_FEATURE_BITS: u64 =
    nndesk_protocol::KNOWN_FEATURE_BITS | nndesk_protocol::FEAT_CURSOR_PRESENTATION;

/// 当前进程是否运行在 Windows 交互桌面会话（安全桌面/Session 0 为否）。
pub fn interactive_app_desktop() -> bool {
    cfg!(windows) && crate::virtual_clip_bridge::is_interactive_desktop_session()
}

const STATIC_NIC_REFRESH_TTL: Duration = Duration::from_secs(15);
const STUN_ENV_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedEnvSlot {
    snapshot: PeerNetEnvSnapshot,
    nic_checked_at: Instant,
    stun_updated_at: Option<Instant>,
    last_probe_ms: Option<u32>,
    reflexive_addr: Option<String>,
    checked_at_label: Option<String>,
}

static LOCAL_NET_ENV_CACHE: OnceLock<RwLock<CachedEnvSlot>> = OnceLock::new();
static LOCAL_NET_ENV_REFRESHING: AtomicBool = AtomicBool::new(false);

/// 初始化使用与刷新相同的零发包采样，确保首次展示也包含内核路由信息。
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
            last_probe_ms: None,
            reflexive_addr: None,
            checked_at_label: None,
        })
    })
}

/// 将 `nndesk-media` 的屏幕采集后端枚举映射为面向协议与诊断面板的精简短标签。
pub const fn capture_backend_short_label(kind: CaptureBackendKind) -> &'static str {
    kind.short_label()
}

/// 返回当前宿主操作系统默认采用的屏幕采集后端短标签。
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

/// 缓存到期按完整诊断的接口与路由规则重采，避免刷新把有效 IPv6 覆盖为无。
pub fn read_local_net_probe_fast() -> LocalNetProbeSnapshot {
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
    let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
    LocalNetProbeSnapshot {
        env: guard.snapshot.clone(),
        probed: guard.stun_updated_at.is_some(),
        probe_elapsed_ms: guard.last_probe_ms,
        reflexive_addr: guard.reflexive_addr.clone(),
        checked_at_label: guard.checked_at_label.clone(),
    }
}

/// 0ms 零网络开销读取本机 `PeerNetEnvSnapshot`（保持既有签名兼容，不再隐式拉起后台公网 STUN）。
pub fn read_local_net_env_fast(_runtime: Option<&tokio::runtime::Handle>) -> PeerNetEnvSnapshot {
    read_local_net_probe_fast().env
}

/// 在后台异步单飞预热本机完整网络环境（仅在收到远端 `DiagProbeRequest` 等显式诊断事件且缓存过期时调用）。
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
        let _ = refresh_local_net_probe_full().await;
        LOCAL_NET_ENV_REFRESHING.store(false, Ordering::Release);
    });
}

/// 完整诊断汇总代理与 STUN，后台网卡任务异常时采用快缓存同源的接口快照。
pub async fn refresh_local_net_probe_full() -> LocalNetProbeSnapshot {
    let started = Instant::now();
    let local_fut = tokio::task::spawn_blocking(detect_local_network_env);
    let stun_fut = probe_stun_topology();
    let (local_res, stun) = tokio::join!(local_fut, stun_fut);
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
    let local = local_res.unwrap_or_else(|_| detect_local_interface_env());
    let reflexive_addr = stun
        .external_addr
        .or_else(|| stun.observations.first().map(|obs| obs.mapped_addr))
        .map(|addr| addr.to_string());
    let checked_at_label = Some(Local::now().format("%H:%M:%S").to_string());
    let fresh = PeerNetEnvSnapshot {
        nat_kind: stun.topology.into_domain(),
        has_global_ipv6: local.has_global_ipv6,
        tun_interface: local.tun_interface,
        proxy_detected: local.proxy_detected,
        hw_encode: false,
        capture_backend: String::new(),
        missing_permissions: Vec::new(),
    };
    {
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot = fresh.clone();
        guard.nic_checked_at = Instant::now();
        guard.stun_updated_at = Some(Instant::now());
        guard.last_probe_ms = Some(elapsed_ms);
        guard.reflexive_addr = reflexive_addr.clone();
        guard.checked_at_label = checked_at_label.clone();
    }
    LocalNetProbeSnapshot {
        env: fresh,
        probed: true,
        probe_elapsed_ms: Some(elapsed_ms),
        reflexive_addr,
        checked_at_label,
    }
}

/// 执行完整本机网络环境探测并返回 `PeerNetEnvSnapshot`（兼容既有调用点）。
pub async fn refresh_local_net_env_full() -> PeerNetEnvSnapshot {
    refresh_local_net_probe_full().await.env
}

/// 判断当前轮询序列号是否已被同会话消费（如已成功供给文件），避免混合格式剪贴板重放同序列文本。
pub fn should_skip_poll_for_same_seq(
    seq_before: Option<u64>,
    last_polled_seq: Option<u64>,
) -> bool {
    matches!(seq_before, Some(seq) if seq != 0 && last_polled_seq == Some(seq))
}

/// 判断当前剪贴板序列号是否命中已成功供给文件的批次；命中时跳过粘贴前抢同步，避免同序列混合文本撤回对端挂载。
pub fn should_skip_pre_paste_for_offered_files(
    current_seq: Option<u64>,
    last_offered_file_seq: u64,
) -> bool {
    matches!(current_seq, Some(seq) if seq != 0 && last_offered_file_seq == seq)
}

/// 判断本机剪贴板自上次成功同步后是否未再变化；未变化时跳过粘贴前抢同步，
/// 绝不重发旧文本/图像覆盖被控端此后复制的文件剪贴板（右键粘贴不走抢同步故正常）。
/// 本机新复制会推进序列号，此时不跳过，抢同步照常把新内容送到被控端。
pub fn should_skip_pre_paste_unchanged(current_seq: Option<u64>, last_synced_seq: u64) -> bool {
    matches!(current_seq, Some(seq) if seq != 0 && last_synced_seq == seq)
}

/// 慢读取后提交裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardPostReadGate {
    Proceed,
    RetryLater,
    Cancelled,
}

/// 统一复核慢读取结束后的实时状态与剪贴板序列号。
pub fn evaluate_clipboard_slow_read_gate(
    live_ok: bool,
    seq_before: Option<u64>,
    seq_after: Option<u64>,
) -> ClipboardPostReadGate {
    if !live_ok {
        ClipboardPostReadGate::Cancelled
    } else if seq_after != seq_before {
        ClipboardPostReadGate::RetryLater
    } else {
        ClipboardPostReadGate::Proceed
    }
}
