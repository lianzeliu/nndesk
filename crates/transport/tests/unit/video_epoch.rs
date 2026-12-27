//! 线缆代次与内部代际的边界回归测试。
//! @author kongweiguang

use super::*;

/// 验证 16 位线缆 `route_epoch` 回绕绝不产生非法 `0`，且前导编解码在边界值处往返一致。
#[test]
fn wire_epoch_wraps_u16_max_to_one_and_never_zero() {
    let last = u64::from(u16::MAX) - 1;
    assert_eq!(to_wire_epoch(last), u16::MAX);
    assert_eq!(to_wire_epoch(last + 1), 1);
    assert_eq!(to_wire_epoch(last + 2), 2);
    let mut invalid = prefix(0);
    invalid[12..14].fill(0);
    assert_eq!(decode(&invalid), None);
    assert_eq!(decode(&prefix(last)), Some(u64::from(u16::MAX)));
    assert_eq!(decode(&prefix(last + 1)), Some(1));

    let generation = AtomicU64::new(last);
    assert_eq!(
        advance_received_generation(&generation, u16::MAX, false),
        Some(last)
    );
    assert_eq!(
        advance_received_generation(&generation, 1, false),
        Some(last + 1)
    );
    assert_eq!(
        advance_received_generation(&generation, u16::MAX, false),
        None
    );
    assert_eq!(
        advance_received_generation(&generation, 2, false),
        Some(last + 2)
    );
}

/// 初始中继会话和首次切换必须使用不同的合法反馈身份。
#[test]
fn initial_relay_and_first_transition_have_distinct_nonzero_wire_epochs() {
    assert_eq!(to_wire_epoch(0), 1);
    assert_eq!(to_wire_epoch(1), 2);
}
