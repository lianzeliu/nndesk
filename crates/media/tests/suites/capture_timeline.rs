//! 采集时间轴对齐与序号缺口映射回归测试：丢块缺口必须等量透传到输出序号，
//! WASAPI 位置缺口精确插静音、超限与不连续标志重置期望；位置造假（恒零/倒退/
//! 推进不符）必须停用对齐整包直通，绝不丢弃真实音频导致无声。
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

/// 位置倒退/重叠绝不丢包裁剪：判定位置不可信、停用对齐，后续整包直通。
/// 这是彻底无声的回归锁：旧版把后续真实包全部判整包重叠丢弃。
#[test]
fn aligner_never_drops_on_overlapping_position() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    assert!(!aligner.position_untrusted());
    // 本包首帧比期望早 100 帧（位置造假/重复）：整包直通并停用对齐。
    assert_eq!(
        aligner.on_packet(380, 480, false),
        TimelineAlignment::Aligned
    );
    assert!(aligner.position_untrusted());
    // 停用后无论位置如何变化都整包直通，真实音频一包不丢。
    assert_eq!(
        aligner.on_packet(380, 480, false),
        TimelineAlignment::Aligned
    );
    // 位置不可信只停用位置对齐，驱动不连续标志仍触发淡入（卡顿硬拼接遮掩）。
    assert_eq!(
        aligner.on_packet(999_999, 480, true),
        TimelineAlignment::ResetDiscontinuity
    );
    assert_eq!(aligner.discontinuity_count(), 1);
    // 连续标志只首包淡入，避免逐块衰减。
    assert_eq!(
        aligner.on_packet(999_999, 480, true),
        TimelineAlignment::Aligned
    );
    assert_eq!(aligner.discontinuity_count(), 1);
}

/// 进程环回典型造假：device position 恒为 0。每包都必须整包直通，绝不无声。
#[test]
fn aligner_passes_through_when_device_position_always_zero() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    for _ in 0..100 {
        assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    }
    assert!(aligner.position_untrusted());
}

/// 部分驱动典型造假：首包位置真实、后续恒为 0。后续每包整包直通，绝不无声。
#[test]
fn aligner_passes_through_when_position_zero_after_first_packet() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(
        aligner.on_packet(123_456, 480, false),
        TimelineAlignment::Aligned
    );
    for _ in 0..100 {
        assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    }
    assert!(aligner.position_untrusted());
}

/// 位置推进过快（单位不符，如按字节/时钟 tick 计数）：连续两包都需缺口补偿时
/// 判定不可信停用对齐，避免真实音频被假静音淹没；首包补偿后即直通。
#[test]
fn aligner_disables_when_position_advances_too_fast() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(aligner.on_packet(0, 480, false), TimelineAlignment::Aligned);
    // 位置每包推进 1920（4 倍帧数）：第一包先按缺口插静音。
    assert_eq!(
        aligner.on_packet(1_920, 480, false),
        TimelineAlignment::InsertSilence { src_frames: 1_440 }
    );
    // 第二包又出现缺口：判定不可信，整包直通且不再插静音。
    assert_eq!(
        aligner.on_packet(3_840, 480, false),
        TimelineAlignment::Aligned
    );
    assert!(aligner.position_untrusted());
    assert_eq!(
        aligner.on_packet(5_760, 480, false),
        TimelineAlignment::Aligned
    );
}

/// 驱动每包都置不连续标志：只首包触发重置淡入，后续整包直通不逐块衰减。
#[test]
fn aligner_only_fades_in_on_first_consecutive_discontinuity_flag() {
    let mut aligner = WasapiTimelineAligner::new(48_000);
    assert_eq!(
        aligner.on_packet(0, 480, true),
        TimelineAlignment::ResetDiscontinuity
    );
    for i in 1..10u64 {
        assert_eq!(
            aligner.on_packet(i * 480, 480, true),
            TimelineAlignment::Aligned
        );
    }
    assert_eq!(aligner.discontinuity_count(), 1);
    // 标志消失后再次命中仍可触发一次重置。
    assert_eq!(
        aligner.on_packet(4_800, 480, false),
        TimelineAlignment::Aligned
    );
    assert_eq!(
        aligner.on_packet(5_280, 480, true),
        TimelineAlignment::ResetDiscontinuity
    );
    assert_eq!(aligner.discontinuity_count(), 2);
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
