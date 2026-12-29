//! 被控端（Host）会话编排、准入鉴权、多槽位虚拟屏与流协商模块导出。
//!
//! @author kongweiguang

pub mod auth;
mod control_router;
pub mod display_slots;
pub mod host_orchestrator;
mod incoming_handshake;
mod slot_ownership;
mod topology_sync;
pub mod uipi_tracker;

pub use auth::{
    ColorFormatArbitration, DefaultHostAuthVerifier, HostAuthVerifier, apply_software_codec_clamp,
    negotiate_stream_for_display, negotiate_stream_parameters, resolve_color_and_hdr_exclusivity,
    resolve_h264_profile_hint,
};
pub use display_slots::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots};
pub use host_orchestrator::{
    AssistAuthMode, CommittedHostMediaProfile, ControlledTopologyTransitionGuard,
    DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW, EffectiveStreamConstraint,
    HostMediaProfileTransaction, HostSessionConfig, HostSessionOrchestrator, HostSessionRecord,
};
pub use topology_sync::{PendingTopologyDelivery, SessionTopologySyncState};
pub use uipi_tracker::{InputUipiBlockTracker, is_uipi_recovery_candidate_reliable_event};
