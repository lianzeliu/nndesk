//! 粘贴前抢同步回归：本机剪贴板自上次成功同步后未变化时不得重发旧文本，
//! 否则会覆盖被控端此后复制的文件剪贴板，远程内 Ctrl+V 粘贴出之前的文本
//! （右键粘贴不触发抢同步所以正常）。本机新复制推进序列号后必须照常抢同步。
//!
//! @author kongweiguang

use nndesk_desktop::net_diag::should_skip_pre_paste_unchanged;

/// 序列号与上次成功同步相同（本机未新复制）时跳过抢同步，不覆盖远端文件。
#[test]
fn unchanged_local_clipboard_skips_pre_paste_resync() {
    assert!(should_skip_pre_paste_unchanged(Some(42), 42));
}

/// 本机新复制推进序列号后不跳过，抢同步把新内容送到被控端。
#[test]
fn new_local_copy_still_pre_paste_syncs() {
    assert!(!should_skip_pre_paste_unchanged(Some(43), 42));
}

/// 从未同步过（游标为 0）或序列号不可用时不跳过，保留首轮抢同步。
#[test]
fn never_synced_or_unknown_seq_does_not_skip() {
    assert!(!should_skip_pre_paste_unchanged(Some(42), 0));
    assert!(!should_skip_pre_paste_unchanged(Some(0), 0));
    assert!(!should_skip_pre_paste_unchanged(None, 42));
}
