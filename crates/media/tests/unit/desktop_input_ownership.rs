//! 桌面输入归属申请语义回归测试。
//!
//! @author kongweiguang

use super::*;

/// 桌面尾事件（抬键/抬鼠标/空滚轮/强制释放）绝不申请归属，只有真实按下与文本才申请。
#[test]
fn desktop_tail_events_never_claim_ownership() {
    let released_key = nndesk_protocol::ReliableInputEvent::Key {
        scancode: 0x1d,
        hid_usage: None,
        state: KeyState::Released,
        modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
    };
    let released_button = nndesk_protocol::ReliableInputEvent::MouseButton {
        button: MouseButton::Left,
        state: KeyState::Released,
        display_id: 0,
        pos: None,
    };
    let empty_wheel = nndesk_protocol::ReliableInputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 0,
        high_resolution: false,
    };
    assert!(!desktop_event_claims_ownership(&released_key));
    assert!(!desktop_event_claims_ownership(&released_button));
    assert!(!desktop_event_claims_ownership(&empty_wheel));
    assert!(!desktop_event_claims_ownership(
        &nndesk_protocol::ReliableInputEvent::ReleaseAllModifiers
    ));
    assert!(desktop_event_claims_ownership(
        &nndesk_protocol::ReliableInputEvent::Key {
            scancode: 0x1d,
            hid_usage: None,
            state: KeyState::Pressed,
            modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
        }
    ));
    assert!(desktop_event_claims_ownership(
        &nndesk_protocol::ReliableInputEvent::UnicodeText {
            text: "x".to_owned()
        }
    ));
}
