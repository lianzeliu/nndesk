//! `InputUipiBlockTracker` 与 `is_uipi_recovery_candidate_reliable_event` 外置回归测试。
//!
//! @author kongweiguang

use std::sync::{Arc, Barrier};

use nndesk_application::{InputUipiBlockTracker, is_uipi_recovery_candidate_reliable_event};
use nndesk_protocol::{KeyState, ModifierFlags, MouseButton, ReliableInputEvent};

/// 验证仅真实正向交互可靠事件允许作为 UIPI 恢复候选，防止抬键/未按住抬鼠标/空文本/零滚轮误清阻断态。
#[test]
fn uipi_recovery_candidate_accepts_only_real_positive_interactions() {
    let key_press = ReliableInputEvent::Key {
        scancode: 0x1E,
        hid_usage: Some(0x04),
        state: KeyState::Pressed,
        modifiers: ModifierFlags::default(),
    };
    let key_release = ReliableInputEvent::Key {
        scancode: 0x1E,
        hid_usage: Some(0x04),
        state: KeyState::Released,
        modifiers: ModifierFlags::default(),
    };
    let mouse_press = ReliableInputEvent::MouseButton {
        button: MouseButton::Left,
        state: KeyState::Pressed,
        display_id: 0,
        pos: None,
    };
    let mouse_release = ReliableInputEvent::MouseButton {
        button: MouseButton::Left,
        state: KeyState::Released,
        display_id: 0,
        pos: None,
    };
    let text_non_empty = ReliableInputEvent::UnicodeText {
        text: "a".to_owned(),
    };
    let text_empty = ReliableInputEvent::UnicodeText {
        text: String::new(),
    };
    let wheel_y = ReliableInputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 1,
        high_resolution: false,
    };
    let wheel_x = ReliableInputEvent::MouseWheel {
        delta_x: -120,
        delta_y: 0,
        high_resolution: true,
    };
    let wheel_zero = ReliableInputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 0,
        high_resolution: false,
    };

    assert!(is_uipi_recovery_candidate_reliable_event(&key_press));
    assert!(!is_uipi_recovery_candidate_reliable_event(&key_release));
    assert!(is_uipi_recovery_candidate_reliable_event(&mouse_press));
    assert!(!is_uipi_recovery_candidate_reliable_event(&mouse_release));
    assert!(is_uipi_recovery_candidate_reliable_event(&text_non_empty));
    assert!(!is_uipi_recovery_candidate_reliable_event(&text_empty));
    assert!(is_uipi_recovery_candidate_reliable_event(&wheel_y));
    assert!(is_uipi_recovery_candidate_reliable_event(&wheel_x));
    assert!(!is_uipi_recovery_candidate_reliable_event(&wheel_zero));
    assert!(!is_uipi_recovery_candidate_reliable_event(
        &ReliableInputEvent::ReleaseAllModifiers
    ));
}

/// 验证单调尝试序号防止旧成功请求覆盖新阻断态，并锁死上升/下降沿返回语义与 `force_clear`。
#[test]
fn uipi_tracker_enforces_sequence_ordering_edges_and_force_clear() {
    let tracker = InputUipiBlockTracker::new();
    assert!(!tracker.is_blocked());

    let s1 = tracker.begin_attempt();
    let s2 = tracker.begin_attempt();
    assert!(s2 > s1);

    // 未阻断时的恢复为幂等空操作
    assert!(!tracker.record_recovered(s1));
    assert!(!tracker.is_blocked());

    // 较新的 s2 命中阻断：仅首次 false -> true 上升沿返回 true
    assert!(tracker.record_blocked(s2));
    assert!(tracker.is_blocked());
    assert!(!tracker.record_blocked(s1));
    assert!(tracker.is_blocked());

    // 早于或等于 last_blocked_seq(s2) 的恢复结果一律不得清除阻断
    assert!(!tracker.record_recovered(s1));
    assert!(!tracker.record_recovered(s2));
    assert!(tracker.is_blocked());

    // 严格晚于 s2 的 s3 恢复：仅首次 true -> false 下降沿返回 true
    let s3 = tracker.begin_attempt();
    assert!(s3 > s2);
    assert!(tracker.record_recovered(s3));
    assert!(!tracker.is_blocked());
    assert!(!tracker.record_recovered(s3));

    // force_clear 清除阻断并推进基线，不影响后续新序号正常工作
    let s4 = tracker.begin_attempt();
    assert!(tracker.record_blocked(s4));
    let s5_inflight = tracker.begin_attempt();
    tracker.force_clear();
    assert!(!tracker.is_blocked());
    assert!(!tracker.record_recovered(s5_inflight));

    let s6 = tracker.begin_attempt();
    assert!(s6 > s5_inflight);
    assert!(tracker.record_blocked(s6));
    assert!(tracker.is_blocked());
    assert!(!tracker.record_recovered(s6));
    let s7 = tracker.begin_attempt();
    assert!(tracker.record_recovered(s7));
    assert!(!tracker.is_blocked());
}

/// 并发压力下多个线程交替分配序号、上报阻断与恢复时，`begin_attempt` 保持严格唯一单调且不发生死锁。
#[test]
fn uipi_tracker_concurrent_attempts_stay_monotonic_and_consistent() {
    let tracker = Arc::new(InputUipiBlockTracker::new());
    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let tracker = Arc::clone(&tracker);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut last = 0u64;
            barrier.wait();
            for i in 0..200u64 {
                let seq = tracker.begin_attempt();
                assert!(seq > last);
                last = seq;
                if i % 2 == 0 {
                    let _ = tracker.record_blocked(seq);
                } else {
                    let _ = tracker.record_recovered(seq);
                }
            }
            last
        }));
    }
    let mut max_seen = 0u64;
    for handle in handles {
        max_seen = max_seen.max(handle.join().expect("worker thread must succeed"));
    }
    let final_seq = tracker.begin_attempt();
    assert_eq!(final_seq, (threads * 200) as u64 + 1);
    assert!(final_seq > max_seen);
}

/// 回归锁死 `last_cleared_seq` 对称水位线：
/// 1) 较新恢复结算后，迟到的旧失败不得复活阻断；
/// 2) 未阻断态下较新恢复已推进 `last_cleared_seq`，暂停后迟到的旧失败同样被丢弃；
/// 3) `force_clear()` 同步推进清理水位线，挡住强清前暂停的旧失败而不影响后续新序号；
/// 4) 早于 `last_blocked_seq` 的旧恢复不得推进 `last_cleared_seq` 或清掉较新阻断。
#[test]
fn uipi_tracker_cleared_watermark_drops_stale_blocked_and_keeps_newer_events() {
    // 场景 1：s1 失败（暂停），s2 失败 -> s3 恢复 -> 迟到 record_blocked(s1) 不得复活阻断
    let t1 = InputUipiBlockTracker::new();
    let s1 = t1.begin_attempt();
    let s2 = t1.begin_attempt();
    let s3 = t1.begin_attempt();
    assert!(t1.record_blocked(s2));
    assert!(t1.record_recovered(s3));
    assert!(!t1.is_blocked());
    assert!(!t1.record_blocked(s1));
    assert!(!t1.is_blocked());

    // 场景 2：未阻断态下 s1 暂停，s2 恢复推进 last_cleared_seq -> 迟到 s1 失败被丢弃，后续 s3 仍可正常阻断
    let t2 = InputUipiBlockTracker::new();
    let s1 = t2.begin_attempt();
    let s2 = t2.begin_attempt();
    assert!(!t2.record_recovered(s2));
    assert!(!t2.is_blocked());
    assert!(!t2.record_blocked(s1));
    assert!(!t2.is_blocked());
    let s3 = t2.begin_attempt();
    assert!(t2.record_blocked(s3));
    assert!(t2.is_blocked());

    // 场景 3：s4 暂停后触发 force_clear() -> 迟到 s4 失败被丢弃，后续 s5 正常阻断并由 s6 恢复
    let t3 = InputUipiBlockTracker::new();
    let s4 = t3.begin_attempt();
    t3.force_clear();
    assert!(!t3.is_blocked());
    assert!(!t3.record_blocked(s4));
    assert!(!t3.is_blocked());
    let s5 = t3.begin_attempt();
    assert!(t3.record_blocked(s5));
    assert!(t3.is_blocked());
    let s6 = t3.begin_attempt();
    assert!(t3.record_recovered(s6));
    assert!(!t3.is_blocked());

    // 场景 4：旧恢复晚于较新阻断到达时，既不能清除 blocked，也不能推进 last_cleared_seq；
    // 随后仍需严格晚于 s_new 的序号才能恢复。
    let t4 = InputUipiBlockTracker::new();
    let s_old = t4.begin_attempt();
    let s_new = t4.begin_attempt();
    assert!(t4.record_blocked(s_new));
    assert!(!t4.record_recovered(s_old));
    assert!(t4.is_blocked());
    assert!(!t4.record_recovered(s_new));
    assert!(t4.is_blocked());
    let s_after = t4.begin_attempt();
    assert!(t4.record_recovered(s_after));
    assert!(!t4.is_blocked());
}
