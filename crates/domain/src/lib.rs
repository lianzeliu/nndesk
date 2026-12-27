//! NNDesk 领域层：纯领域模型、显式状态机、不变量与安全规则，零运行态/I/O/平台依赖。
//!
//! @author kongweiguang

/// 在线心跳间隔（秒）：对齐 RustDesk REG_INTERVAL 15s；服务端在线 TTL 为其 2 倍。
/// 桌面端/宿主端心跳任务、设备在线刷新与 UI 回显文案共用此常量，防漂移。
pub const ONLINE_HEARTBEAT_SECS: u64 = 15;

pub mod cursor;
pub mod device;
pub mod diagnostics;
pub mod diagnostics_eval;
pub mod diagnostics_local;
pub mod diagnostics_rules;
pub mod error;
pub mod nat_profile;
pub mod security;
pub mod session;
pub mod stream;
pub mod transfer;
pub mod traversal_policy;
pub mod traversal_v3;
pub mod virtual_display_classify;

pub use cursor::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorOverlayPlacement,
    CursorPresentation, CursorRenderDecision, HostCursorResolution, ViewerCursorDecisionInput,
    resolve_host_cursor_capture, resolve_viewer_cursor_decision,
};
pub use device::{
    Device, DeviceDiscoverySource, DeviceId, DeviceOs, DeviceStatus, EndpointIdentity, MacAddress,
    WakeOnLanConfig,
};
pub use diagnostics::{
    LinkDiagReport, LinkPathMode, NatTopologyKind, PeerNetEnvSnapshot, RttStats, compute_rtt_stats,
    throughput_mbps,
};
pub use diagnostics_eval::{
    DiagHealthLevel, LinkDiagnosis, LinkQualityVerdict, LinkRootCause, diagnose_link,
    evaluate_link_quality, ipv6_status_note,
};
pub use diagnostics_local::{
    LocalEnvDiagnosis, LocalEnvStatus, build_local_ai_troubleshoot_prompt, diagnose_local_env,
};
pub use diagnostics_rules::{
    AiPromptRole, DOMESTIC_STUN_HOSTS, NNDESK_DIRECT_PROCESS_NAMES, ProxyDirectTargets,
    ProxyRuleFlavor, build_ai_troubleshoot_prompt, build_fake_ip_filter, build_proxy_direct_rules,
    collect_direct_targets,
};
pub use error::{DomainError, DomainErrorCode};
pub use nat_profile::{
    FilteringBehavior, MAX_OBSERVED_PUBLIC_ADDRS, MappingBehavior, NatProfile, PortAllocation,
};
pub use security::{
    AccessDecision, AccessPolicy, BruteForceGuard, BruteForceRecord, PinRotationPolicy,
    TemporaryPin, TrustRecord,
};
pub use session::{RemoteSession, SessionGeneration, SessionId, SessionPhase, SessionTransition};
pub use stream::{
    AccessMode, AudioDeviceBrief, ChromaSubsampling, ColorDepth, CursorMode,
    MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS,
    MIN_STREAM_BITRATE_KBPS, P2pUpgradePhase, PrivacyScreenMode, QualityPreset, StreamProfile,
    TelemetrySnapshot, TransportPathKind, VideoCodecKind, VirtualDisplayMode,
};
pub use transfer::{
    DEFAULT_TRANSFER_CHUNK_SIZE, MAX_TRANSFER_CHUNK_SIZE, PortForwardDirection, PortMappingRule,
    PortProtocol, TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec,
};
pub use traversal_policy::{
    PunchRole, TraversalPlan, TraversalStrategy, plan_traversal, predicted_ports_for_peer,
};
pub use traversal_v3::{
    DEFAULT_NOMINATION_GRACE_MS, EffectiveTraversalPlanV3, EgressBehavior, EgressNatProfile,
    MAX_V3_EGRESS_PROFILES, MAX_V3_GUESSES, MAX_V3_NOMINATION_GRACE_MS, MAX_V3_PPS,
    MAX_V3_PREDICTED_TARGETS, MAX_V3_PROBE_DURATION_MS, MAX_V3_SOCKETS,
    MIN_BIRTHDAY_DIFFICULT_SOCKETS, MIN_BIRTHDAY_GUESSES, MOBILE_DEFAULT_MAX_PPS,
    MOBILE_DEFAULT_MAX_SOCKETS, NatProfileV3, PARITY_EVEN_BIT, PARITY_ODD_BIT, PlanV3Input,
    PortAllocationV3, Reachability, TraversalPlanV3, TraversalResourceLimit, TraversalRole,
    TraversalTierBudget, TraversalV3AbortReason, derive_effective_plan_v3, plan_traversal_v3,
    tier_budget_v3,
};
pub use virtual_display_classify::{
    DISPLAY_MONITOR_ACTIVE_FLAG, DxgiRawOutputMeta, GdiMonitorRecord, MS_BASIC_RENDER_DEVICE_ID,
    MS_BASIC_RENDER_VENDOR_ID, VirtualDisplayDriverKind, classify_virtual_driver,
    is_microsoft_basic_render_adapter, select_active_gdi_monitor,
    select_two_pass_dxgi_device_names, should_include_dxgi_adapter_output,
};
