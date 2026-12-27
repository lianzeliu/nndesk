//! 复用主连接时在新 GoP 前携带代次，迟到旧流仍保留原编号。
//!
//! 约束：16 位线缆 `route_epoch` 严禁编码为 `0`（`0` 保留作未协商/非法值）；
//! 超过 `u16::MAX` 时按 `u16::MAX -> 1` 回绕，与 `VideoDeliveryFeedback` 协议契约完全一致。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicU64, Ordering};

use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;

const MAGIC: &[u8; 12] = b"NNDeskEpoch1";
pub(crate) const STREAM_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// 将从零开始的内部单调代际映射到非零线缆代次，首次切换使用不同身份。
pub(crate) fn to_wire_epoch(generation: u64) -> u16 {
    (generation % u64::from(u16::MAX) + 1) as u16
}

/// 以非零 16 位代次的半环顺序恢复内部单调代际，拒绝迟到旧流。
///
/// 同步 CAS 保证两条认证连接并发接收前导时不会倒退；旧对端以 1 表示首次切换。
pub(crate) fn advance_received_generation(
    limit: &AtomicU64,
    wire: u16,
    legacy_mapping: bool,
) -> Option<u64> {
    if wire == 0 {
        return None;
    }
    loop {
        let current = limit.load(Ordering::Acquire);
        let current_wire = if legacy_mapping && current == 0 {
            u64::from(u16::MAX)
        } else if legacy_mapping {
            u64::from(to_wire_epoch(current - 1))
        } else {
            u64::from(to_wire_epoch(current))
        };
        let distance = (u64::from(wire) + u64::from(u16::MAX) - current_wire) % u64::from(u16::MAX);
        if distance > u64::from(u16::MAX) / 2 {
            return None;
        }
        let next = current.checked_add(distance)?;
        if next == current {
            return Some(current);
        }
        match limit.compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(next),
            Err(_) => continue,
        }
    }
}

/// 非法 codec 位置上的哨兵保证前导块与合法业务帧头互斥；仅编码非零 16 位线缆代次。
pub(crate) fn prefix(epoch: u64) -> [u8; VIDEO_FRAME_HEADER_SIZE] {
    let mut bytes = [0xff; VIDEO_FRAME_HEADER_SIZE];
    bytes[..12].copy_from_slice(MAGIC);
    bytes[12..14].copy_from_slice(&to_wire_epoch(epoch).to_be_bytes());
    bytes
}

/// 只接受对齐的完整前导块且拒绝 `0` 代次，解码时不得再次映射已编码的线缆值。
pub(crate) fn decode(bytes: &[u8; VIDEO_FRAME_HEADER_SIZE]) -> Option<u64> {
    let epoch = u16::from_be_bytes([bytes[12], bytes[13]]) as u64;
    let mut expected = [0xff; VIDEO_FRAME_HEADER_SIZE];
    expected[..12].copy_from_slice(MAGIC);
    expected[12..14].copy_from_slice(&(epoch as u16).to_be_bytes());
    (epoch > 0 && *bytes == expected).then_some(epoch)
}

#[cfg(test)]
#[path = "../tests/unit/video_epoch.rs"]
mod tests;
