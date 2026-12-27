//! 复用主连接时在新 GoP 前携带代次，迟到旧流仍保留原编号。
//!
//! 约束：16 位线缆 `route_epoch` 严禁编码为 `0`（`0` 保留作未协商/非法值）；
//! 超过 `u16::MAX` 时按 `u16::MAX -> 1` 回绕，与 `VideoDeliveryFeedback` 协议契约完全一致。
//!
//! @author kongweiguang

use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;

const MAGIC: &[u8; 12] = b"NNDeskEpoch1";
pub(crate) const STREAM_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// 将内部单调 `route_epoch` 映射为非零 16 位线缆代次（`0` 保留，非零按 `1..=u16::MAX` 回绕）。
pub(crate) fn to_wire_epoch(epoch: u64) -> u16 {
    if epoch == 0 {
        0
    } else {
        (((epoch - 1) % u64::from(u16::MAX)) + 1) as u16
    }
}

/// 计算下一个非零 16 位线缆 `route_epoch`：`0 -> 1`，`u16::MAX -> 1`，其余 `+1`。
///
/// 设计原因：避免直接 `wrapping_add(1)` 产生非法 `0` 代次导致对端前导块与交付反馈包被拒绝。
pub(crate) fn next_wire_epoch(current: u64) -> u64 {
    let wire = to_wire_epoch(current);
    if wire == 0 || wire == u16::MAX {
        1
    } else {
        u64::from(wire) + 1
    }
}

/// 非法 codec 位置上的哨兵保证前导块与合法业务帧头互斥；仅编码非零 16 位线缆代次。
pub(crate) fn prefix(epoch: u64) -> [u8; VIDEO_FRAME_HEADER_SIZE] {
    let mut bytes = [0xff; VIDEO_FRAME_HEADER_SIZE];
    bytes[..12].copy_from_slice(MAGIC);
    bytes[12..14].copy_from_slice(&to_wire_epoch(epoch).to_be_bytes());
    bytes
}

/// 只接受对齐的完整前导块且拒绝 `0` 代次，不能将半帧误判为路径切换。
pub(crate) fn decode(bytes: &[u8; VIDEO_FRAME_HEADER_SIZE]) -> Option<u64> {
    let epoch = u16::from_be_bytes([bytes[12], bytes[13]]) as u64;
    (epoch > 0 && *bytes == prefix(epoch)).then_some(epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证 16 位线缆 `route_epoch` 回绕绝不产生非法 `0`，且前导编解码在边界值处往返一致。
    #[test]
    fn wire_epoch_wraps_u16_max_to_one_and_never_zero() {
        assert_eq!(next_wire_epoch(0), 1);
        assert_eq!(next_wire_epoch(1), 2);
        assert_eq!(
            next_wire_epoch(u64::from(u16::MAX) - 1),
            u64::from(u16::MAX)
        );
        assert_eq!(next_wire_epoch(u64::from(u16::MAX)), 1);
        assert_eq!(to_wire_epoch(u64::from(u16::MAX)), u16::MAX);
        assert_eq!(to_wire_epoch(u64::from(u16::MAX) + 1), 1);
        assert_eq!(decode(&prefix(0)), None);
        assert_eq!(
            decode(&prefix(u64::from(u16::MAX))),
            Some(u64::from(u16::MAX))
        );
        assert_eq!(
            decode(&prefix(next_wire_epoch(u64::from(u16::MAX)))),
            Some(1)
        );
    }
}
