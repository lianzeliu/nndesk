//! 非美式布局下字符键按物理键位发送的回归测试；键名取自 GPUI Windows 后端在对应布局上的实际输出。
//!
//! @author kongweiguang

use nndesk_application::{KeyState, ReliableInputEvent, hid};
use nndesk_domain::AccessMode;
use nndesk_ui::{
    InputBridge, KeyDispatchOutcome,
    gpui_kit::{Keystroke, Modifiers},
};

/// 构造无修饰键的按键事件。
fn stroke(key: &str, key_char: &str) -> Keystroke {
    Keystroke {
        modifiers: Modifiers::none(),
        key: key.to_owned(),
        key_char: Some(key_char.to_owned()),
    }
}

/// 以指定 Set-1 扫描码按下一个键并返回远端事件。
fn press(bridge: &mut InputBridge, scancode: u32, key: &Keystroke) -> Vec<ReliableInputEvent> {
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(scancode));
    match bridge.on_key_down(key, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => events,
        other => panic!("期望远端事件，实际为 {other:?}"),
    }
}

/// 以指定 Set-1 扫描码抬起一个键。
fn release(bridge: &mut InputBridge, scancode: u32, key: &Keystroke) -> Option<ReliableInputEvent> {
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(scancode));
    bridge.on_key_up(key, AccessMode::FullControl)
}

/// 断言事件序列仅含一个指定扫描码与状态的键事件。
fn assert_key(events: &[ReliableInputEvent], expected: u32, expected_state: KeyState) {
    assert!(
        matches!(events, [ReliableInputEvent::Key { scancode, state, .. }]
            if *scancode == expected && *state == expected_state),
        "期望扫描码 {expected:#x}，实际为 {events:?}"
    );
}

/// 土耳其语 Q、德语与法语布局：每个字符键都以自身物理键位成对按下与抬起，而非字符在美式布局上的键位。
#[test]
fn non_us_layout_keys_use_physical_position() {
    let cases = [
        // 土耳其语 Q：`ı` 与 `i` 键名相同，Shift 后分别为 `I` 与 `İ`。
        (0x17, "i", "ı"),
        (0x17, "i", "I"),
        (0x28, "i", "i"),
        (0x28, "İ", "İ"),
        (0x27, "ş", "ş"),
        (0x34, "ç", "ç"),
        (0x33, "ö", "ö"),
        (0x35, ".", "."),
        (0x35, ":", ":"),
        (0x2B, ",", ","),
        (0x0C, "*", "*"),
        (0x08, "/", "/"),
        // 德语 QWERTZ 与法语 AZERTY。
        (0x15, "z", "z"),
        (0x2C, "y", "y"),
        (0x10, "a", "a"),
        (0x1E, "q", "q"),
        // ISO 键与小键盘运算符。
        (0x56, "<", "<"),
        (0xE035, "/", "/"),
        (0x37, "*", "*"),
        (0x4E, "+", "+"),
    ];
    for (scancode, key, key_char) in cases {
        let mut bridge = InputBridge::new();
        let key = stroke(key, key_char);
        let events = press(&mut bridge, scancode, &key);
        assert_key(&events, scancode, KeyState::Pressed);
        let released = release(&mut bridge, scancode, &key);
        assert_key(released.as_slice(), scancode, KeyState::Released);
        assert_eq!(bridge.tracked_key_count(), 0);
    }
}

/// 同名的两个键可同时按住；按住期间松开 Shift 或切换布局改变键名，仍按物理键位成对释放。
#[test]
fn release_pairs_by_position_when_name_changes() {
    let mut bridge = InputBridge::new();
    press(&mut bridge, 0x17, &stroke("i", "ı"));
    press(&mut bridge, 0x28, &stroke("İ", "İ"));
    assert_eq!(bridge.tracked_key_count(), 2);

    let released = release(&mut bridge, 0x28, &stroke("'", "'"));
    assert_key(released.as_slice(), 0x28, KeyState::Released);
    let released = release(&mut bridge, 0x17, &stroke("i", "i"));
    assert_key(released.as_slice(), 0x17, KeyState::Released);
    assert_eq!(bridge.tracked_key_count(), 0);
}

/// 美式布局主键区以及命名键、小键盘数字和小数点：有无物理键位时发送的事件完全一致。
#[test]
fn us_layout_and_named_keys_are_unchanged() {
    let rows = [
        (0x02, "1234567890-="),
        (0x02, "!@#$%^&*()_+"),
        (0x10, "qwertyuiop[]"),
        (0x1E, "asdfghjkl;'`"),
        (0x2B, "\\zxcvbnm,./"),
        (0x47, "789"),
        (0x4B, "456"),
        (0x4F, "1230."),
    ];
    let mut keys: Vec<(u32, String)> = rows
        .iter()
        .flat_map(|(first, row)| (*first..).zip(row.chars().map(String::from)))
        .collect();
    let named = [
        (0x39, "space"),
        (0x1C, "enter"),
        (0xE01C, "enter"),
        (0x0F, "tab"),
        (0x0E, "backspace"),
        (0xE04B, "left"),
        (0x4B, "left"),
        (0x47, "home"),
        (0x53, "delete"),
    ];
    keys.extend(named.map(|(scancode, name)| (scancode, name.to_owned())));

    for (scancode, name) in keys {
        let key = stroke(&name, &name);
        let mut by_name = InputBridge::new();
        let mut by_position = InputBridge::new();
        assert_eq!(
            press(&mut by_position, scancode, &key),
            press(&mut by_name, 0, &key),
            "按下 {name} ({scancode:#x})"
        );
        assert_eq!(
            release(&mut by_position, scancode, &key),
            release(&mut by_name, 0, &key),
            "抬起 {name} ({scancode:#x})"
        );
    }
}

/// 小键盘小数点输出逗号的布局按文本发送，不登记按键，也不误放其他键。
#[test]
fn comma_decimal_key_is_sent_as_text() {
    let mut bridge = InputBridge::new();
    press(&mut bridge, 0x33, &stroke("ö", "ö"));
    let comma = stroke(",", ",");
    assert_eq!(
        press(&mut bridge, 0x53, &comma),
        [ReliableInputEvent::UnicodeText {
            text: ",".to_owned()
        }]
    );
    assert_eq!(release(&mut bridge, 0x53, &comma), None);
    assert_eq!(bridge.tracked_key_count(), 1);
}
