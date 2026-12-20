//! 采集时间轴对齐与序号缺口映射回归测试：丢块缺口必须等量透传到输出序号，
//! WASAPI 位置缺口/重叠必须精确插静音/裁剪，超限与不连续标志必须重置期望。
//!
//! @author kongweiguang

use super::{CaptureSeqMapper, TimelineAlignment, WasapiTimelineAligner};

/// 连续块序号映射为连续输出序号，且输出从 1 起。
#[test]
fn seq_mapper_passes_consecutive_chunks_through() {
    let mut mapper = CaptureSeqMapper::new();
    assert_eq!(mapper.map_chunk_seq(0), 1);
    assert_eq!(mapper.map_chunk_seq(1), 2);
    assert_eq!(mapper.map_chunk_seq(2), 3);
}

/// 丢块留下的块序号缺口等量透传：块 2 后直接到块 6，输出必须跳过 3 个序号，
/// 接收端才能知道丢了 3 帧并做 PLC，而不是硬拼接。
#[test]
fn seq_mapper_preserves_drop_gap() {
    let mut mapper = CaptureSeqMapper::new();
    assert_eq!(mapper.map_chunk_seq(0), 1);
    assert_eq!(mapper.map_chunk_seq(1), 2);
    assert_eq!(mapper.map_chunk_seq(2), 3);
    // 块 3、4、5 在采集队列被丢弃。
    assert_eq!(mapper.map_chunk_seq(6), 7);
    assert_eq!(mapper.map_chunk_seq(7), 8);
}

/// 后端重绑后块序号从头计数：显式重置基准后输出只前进一格，绝不回退。
#[test]
fn seq_mapper_never_goes_backwards_after_backend_reset() {
    let mut mapper = CaptureSeqMapper::new();
    assert_eq!(mapper.map_chunk_seq(40), 1);
    assert_eq!(mapper.map_chunk_seq(41), 2);
    mapper.note_backend_reset();
    assert_eq!(mapper.map_chunk_seq(0), 3);
    assert_eq!(mapper.map_chunk_seq(1), 4);
    // 重置后新后端内部的丢块缺口仍然透传。
    assert_eq!(mapper.map_chunk_seq(4), 7);
}

/// 未通知的序号重置（差值大到不可能是真实丢块）与重复序号都只前进一格，保持严格单调。
#[test]
fn seq_mapper_treats_implausible_jump_as_reset() {
    let mut mapper = CaptureSeqMapper::new();
    assert_eq!(mapper.map_chunk_seq(1_000_000), 1);
    assert_eq!(mapper.map_chunk_seq(0), 2);
    assert_eq!(mapper.map_chunk_seq(0), 3);
    assert_eq!(mapper.map_chunk_seq(1), 4);
}

/// 首包只建立期望；位置连续时整包对齐，位置超前时按缺口帧数精确插入静音。
#[test]
fn aligner_inserts_silence_for_exact_position_gap() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(
        aligner.on_packet(1_000, 480, false),
        TimelineAlignment::Aligned
    );
    assert_eq!(
        aligner.on_packet(1_480, 480, false),
        TimelineAlignment::Aligned
    );
    // 缺了 960 帧（20ms）：插入等量静音，期望推进到本包末尾。
    assert_eq!(
        aligner.on_packet(2_920, 480, false),
        TimelineAlignment::InsertSilence { src_frames: 960 }
    );
    assert_eq!(
        aligner.on_packet(3_400, 480, false),
        TimelineAlignment::Aligned
    );
    assert_eq!(aligner.discontinuity_count(), 0);
}

/// 位置滞后裁掉重叠帧；整包重叠整包丢弃且期望不回退，下一包不误判缺口。
#[test]
fn aligner_trims_overlap_and_drops_fully_overlapped_packet() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    // 本包首帧比期望早 100 帧：裁掉重叠的 100 帧。
    assert_eq!(
        aligner.on_packet(380, 480, false),
        TimelineAlignment::TrimOverlap { src_frames: 100 }
    );
    // 期望已推进到 860；迟到重复包（380..860）整包落在已发出时间轴内，整包丢弃。
    assert_eq!(
        aligner.on_packet(380, 480, false),
        TimelineAlignment::DropFullyOverlapped
    );
    // 期望未回退，紧接着的正常包仍然对齐（不补假静音）。
    assert_eq!(
        aligner.on_packet(860, 480, false),
        TimelineAlignment::Aligned
    );
}

/// 缺口超过 500ms 上限按不连续重置：不塞静音，计数并重置期望到本包末尾。
#[test]
fn aligner_resets_on_oversized_gap() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    // 缺口 48000 帧（1 秒）超过 500ms 上限。
    assert_eq!(
        aligner.on_packet(48_480, 480, false),
        TimelineAlignment::ResetDiscontinuity
    );
    assert_eq!(aligner.discontinuity_count(), 1);
    assert_eq!(
        aligner.on_packet(48_960, 480, false),
        TimelineAlignment::Aligned
    );
}

/// 恰好 500ms 缺口仍在上限内插入静音；驱动不连续标志无条件重置并计数。
#[test]
fn aligner_boundary_gap_and_discontinuity_flag() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    assert_eq!(
        aligner.on_packet(480 + 24_000, 480, false),
        TimelineAlignment::InsertSilence { src_frames: 24_000 }
    );
    // 标志命中时即使位置连续也重置期望（驱动明确告知时间轴断裂）。
    assert_eq!(
        aligner.on_packet(24_960, 480, true),
        TimelineAlignment::ResetDiscontinuity
    );
    assert_eq!(aligner.discontinuity_count(), 1);
    assert_eq!(
        aligner.on_packet(25_440, 480, false),
        TimelineAlignment::Aligned
    );
}
