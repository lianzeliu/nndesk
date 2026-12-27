//! 无显示器弹框触发/只弹一次/拒绝不重弹回归测试。
//!
//! @author kongweiguang

use nndesk_ui::session::no_display_prompt::NoDisplayPrompt;

/// 有显示器（物理或虚拟在用）永不弹；无显示器只弹一次，拒绝后不重弹。
#[test]
fn prompts_once_only_when_no_display() {
    let mut prompt = NoDisplayPrompt::default();
    // 平时有显示器：完全不受影响。
    assert!(!prompt.on_topology(true, true));
    assert!(!prompt.open);
    // 中途拔掉显示器：弹框。
    assert!(prompt.on_topology(false, true));
    assert!(prompt.open);
    // 拒绝后本会话不再弹。
    prompt.close();
    assert!(!prompt.on_topology(false, true));
    assert!(!prompt.open);
    // 显示器回来再拔掉，同会话仍不重弹。
    assert!(!prompt.on_topology(true, true));
    assert!(!prompt.on_topology(false, true));
    // 新会话重置后可再弹一次。
    prompt.reset();
    assert!(prompt.on_topology(false, true));
}

/// 会话已结束不弹；显示器出现自动关框。
#[test]
fn no_prompt_when_session_dead_and_closes_when_display_returns() {
    let mut prompt = NoDisplayPrompt::default();
    assert!(!prompt.on_topology(false, false));
    assert!(prompt.on_topology(false, true));
    assert!(!prompt.on_topology(true, true));
    assert!(!prompt.open);
}

/// 连接中/连接失败时拓扑未到达（默认为空）绝不弹，也不消耗本会话的弹框机会；
/// 真正进入推流且拓扑确认为空才弹；离开推流自动关框。
#[test]
fn no_prompt_while_connecting_or_failed() {
    let mut prompt = NoDisplayPrompt::default();
    // 连接中、重连、失败：streaming=false，拓扑默认为空，不弹。
    for _ in 0..3 {
        assert!(!prompt.on_topology(false, false));
        assert!(!prompt.open);
    }
    // 连接成功进入推流、拓扑确认为空：照常弹一次（机会没被连接阶段消耗）。
    assert!(prompt.on_topology(false, true));
    assert!(prompt.open);
    // 弹框开着时连接断开离开推流：自动关框，不残留在失败画面上。
    assert!(!prompt.on_topology(false, false));
    assert!(!prompt.open);
}
