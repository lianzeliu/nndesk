//! 领域层串流 500Mbps 上限与端到端帧耗时计算不变量外置单元测试。
//!
//! @author kongweiguang

use nndesk_domain::{
    CursorMode, MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS,
    QualityPreset, StreamProfile, TelemetrySnapshot, VirtualDisplayMode,
};

#[test]
fn stream_profile_accepts_up_to_500_mbps_and_rejects_above_ceiling() {
    assert_eq!(MAX_STREAM_BITRATE_KBPS, 500_000);
    assert_eq!(MAX_EXTEND_VIRTUAL_DISPLAYS, 3);
    assert_eq!(MAX_TOTAL_DISPLAYS, 5);

    let mut custom = StreamProfile::balanced();
    custom.quality_preset = QualityPreset::Custom;
    custom.cursor_mode = CursorMode::Smart;
    custom.min_bitrate_kbps = 1_000;
    custom.max_bitrate_kbps = 500_000;
    custom
        .validate()
        .expect("500 Mbps custom bitrate must pass validation");

    custom.max_bitrate_kbps = 500_001;
    assert!(
        custom.validate().is_err(),
        "bitrate above 500 Mbps must be rejected"
    );
}

#[test]
fn telemetry_snapshot_computes_frame_delay_ms_from_encode_and_decode_durations() {
    let snap = TelemetrySnapshot {
        encode_ms: 1.85,
        decode_ms: 1.35,
        ..TelemetrySnapshot::default()
    };
    assert!((snap.frame_delay_ms() - 3.20).abs() < 1e-4);

    let guarded = TelemetrySnapshot {
        encode_ms: -2.0,
        decode_ms: f32::NAN,
        ..TelemetrySnapshot::default()
    };
    assert_eq!(guarded.frame_delay_ms(), 0.0);
    assert_eq!(VirtualDisplayMode::default(), VirtualDisplayMode::Extend);
}
