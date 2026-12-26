//! 控制中心色彩与编码单飞等待态、快照可见相等与 HEVC 置灰门控回归测试（Issue #63）。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{StreamNegotiation, ViewerSessionSnapshot};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, EndpointIdentity, SessionGeneration, SessionId,
    SessionPhase, StreamProfile, TelemetrySnapshot, VideoCodecKind,
};
use nndesk_ui::session::{
    PendingQualityCodecChange, QualityCodecSettlement, capabilities::SYSTEM_CONTROL_ACK_TIMEOUT,
    effective_quality_format, hevc_pill_disabled_reason, settle_pending_quality_codec_change,
    viewer_snapshot_visibly_equal,
};

/// 构造最小推流态快照夹具，供可见相等判定测试仅翻转单一字段。
fn base_snapshot() -> ViewerSessionSnapshot {
    ViewerSessionSnapshot {
        session_id: SessionId::new(),
        generation: SessionGeneration(1),
        phase: SessionPhase::Streaming,
        target_endpoint: EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("endpoint"),
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        negotiated: Some(negotiation(
            VideoCodecKind::H264,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
        )),
        negotiation_revision: 1,
        local_supports_hevc: true,
        displays: Vec::new(),
        active_display_id: Some(0),
        subscribed_displays: vec![0],
        force_relay: false,
        remote_os: None,
        remote_host_name: None,
        remote_capabilities: None,
        telemetry: TelemetrySnapshot::default(),
        last_error: None,
    }
}

/// 构造指定编码、色度与位深的权威流协商结果。
fn negotiation(
    codec: VideoCodecKind,
    chroma: ChromaSubsampling,
    depth: ColorDepth,
) -> StreamNegotiation {
    StreamNegotiation {
        selected_codec: codec,
        chroma,
        color_depth: depth,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 12_000,
        display_id: 0,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    }
}

/// 仅 `telemetry.color_depth`、`negotiation_revision` 或 `local_supports_hevc` 变更时也必须触发视图刷新。
#[test]
fn viewer_snapshot_visibly_equal_detects_color_depth_and_revision_changes() {
    let base = base_snapshot();
    assert!(viewer_snapshot_visibly_equal(&base, &base));

    let mut depth_changed = base.clone();
    depth_changed.telemetry.color_depth = Some(ColorDepth::Bit10);
    assert!(!viewer_snapshot_visibly_equal(&base, &depth_changed));

    let mut rev_changed = base.clone();
    rev_changed.negotiation_revision = base.negotiation_revision + 1;
    assert!(!viewer_snapshot_visibly_equal(&base, &rev_changed));

    let mut hevc_cap_changed = base.clone();
    hevc_cap_changed.local_supports_hevc = false;
    assert!(!viewer_snapshot_visibly_equal(&base, &hevc_cap_changed));
}

/// 验证单飞等待态仅在 `negotiation_revision` 推进后结算，且正确区分生效、H.264 降级、主机原因去重、失败与钳制。
#[test]
fn pending_quality_codec_change_settles_truthfully_without_duplicate_banners() {
    let pending = PendingQualityCodecChange {
        requested_codec: VideoCodecKind::Hevc,
        requested_chroma: ChromaSubsampling::Yuv444,
        requested_depth: ColorDepth::Bit8,
        baseline_codec: VideoCodecKind::H264,
        baseline_chroma: ChromaSubsampling::Yuv420,
        baseline_depth: ColorDepth::Bit8,
        baseline_negotiation_revision: 3,
        expect_h264_downgrade_note: false,
        submitted_at: Instant::now(),
    };

    // 修订号未推进前即使快照重复轮询也必须保持等待态。
    let same_rev_neg = negotiation(
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv444,
        ColorDepth::Bit8,
    );
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 3, Some(&same_rev_neg), false),
        QualityCodecSettlement::StillPending
    );

    // 修订号推进且匹配目标格式 -> 生效。
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&same_rev_neg), false),
        QualityCodecSettlement::Applied {
            h264_downgraded: false
        }
    );

    // 被控端携带新 adjustment_reasons 且格式与目标不一致 -> 交由主机横幅单次展示，避免双横幅。
    let fallback_h264 = negotiation(
        VideoCodecKind::H264,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&fallback_h264), true),
        QualityCodecSettlement::AdjustedByHostReason
    );

    // 无新原因但回到请求前基线 -> 切换失败恢复原设置。
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&fallback_h264), false),
        QualityCodecSettlement::Failed
    );

    // 无新原因但落到第三种可用格式（HEVC 4:2:0 8-bit）-> 钳制提示。
    let clamped_hevc = negotiation(
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&clamped_hevc), false),
        QualityCodecSettlement::Clamped
    );

    // 切回 H.264 并同步关闭 4:4:4/HDR10 时保留专用降级说明分支。
    let downgrade_pending = PendingQualityCodecChange {
        requested_codec: VideoCodecKind::H264,
        requested_chroma: ChromaSubsampling::Yuv420,
        requested_depth: ColorDepth::Bit8,
        baseline_codec: VideoCodecKind::Hevc,
        baseline_chroma: ChromaSubsampling::Yuv444,
        baseline_depth: ColorDepth::Bit8,
        baseline_negotiation_revision: 4,
        expect_h264_downgrade_note: true,
        submitted_at: Instant::now() - SYSTEM_CONTROL_ACK_TIMEOUT,
    };
    assert_eq!(
        settle_pending_quality_codec_change(&downgrade_pending, 5, Some(&fallback_h264), false),
        QualityCodecSettlement::Applied {
            h264_downgraded: true
        }
    );
    assert!(downgrade_pending.submitted_at.elapsed() >= SYSTEM_CONTROL_ACK_TIMEOUT);
    assert_eq!(SYSTEM_CONTROL_ACK_TIMEOUT, Duration::from_secs(8));
}

/// 验证 HEVC 胶囊在等待中、软编模式与本机无 HEVC 能力时的禁用优先级与文案键，以及生效格式优先读取 `negotiated`。
#[test]
fn hevc_pill_gating_and_effective_format_truth() {
    assert_eq!(
        hevc_pill_disabled_reason(true, true, true),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_pending"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason(false, true, false),
        Some(nndesk_ui::i18n::t(
            "session.quality.software_codec_limit_note"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason(false, false, false),
        Some(nndesk_ui::i18n::t(
            "session.quality.software_codec_limit_note"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason(true, false, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_unsupported"
        ))
    );
    assert_eq!(hevc_pill_disabled_reason(true, true, false), None);

    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::Hevc;
    profile.chroma = ChromaSubsampling::Yuv444;
    profile.color_depth = ColorDepth::Bit10;
    let neg = negotiation(
        VideoCodecKind::H264,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        effective_quality_format(&profile, Some(&neg)),
        (
            VideoCodecKind::H264,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8
        )
    );
    assert_eq!(
        effective_quality_format(&profile, None),
        (
            VideoCodecKind::Hevc,
            ChromaSubsampling::Yuv444,
            ColorDepth::Bit10
        )
    );
}
