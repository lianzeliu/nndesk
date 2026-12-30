//! 非美式布局下字符键按物理键位发送的回归测试；键名取自 GPUI Windows 后端在对应布局上的实际输出。
//!
//! @author kongweiguang

use nndesk_application::{KeyState, ModifierFlags, ReliableInputEvent, hid};
use nndesk_domain::{AccessMode, DeviceOs};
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

/// 断言事件序列仅含一个指定扫描码、HID 与状态的键事件（忽略修饰键，供纯键位断言复用）。
fn assert_key(events: &[ReliableInputEvent], expected: u32, expected_state: KeyState) {
    assert!(
        matches!(events, [ReliableInputEvent::Key { scancode, state, .. }]
            if *scancode == expected && *state == expected_state),
        "期望扫描码 {expected:#x}，实际为 {events:?}"
    );
}

/// 断言事件序列仅含一个指定扫描码、HID、状态与修饰键位图的键事件。
fn assert_key_full(
    events: &[ReliableInputEvent],
    expected_scancode: u32,
    expected_hid: u16,
    expected_state: KeyState,
    expected_modifiers: ModifierFlags,
) {
    assert_eq!(
        events,
        [ReliableInputEvent::Key {
            scancode: expected_scancode,
            hid_usage: Some(expected_hid),
            state: expected_state,
            modifiers: expected_modifiers,
        }]
    );
}

/// 验证不重新设置物理键位时，土耳其语 `stroke("i", "ı")` 回退到键名对应的美式 `i`（`0x17`）。
fn assert_no_physical_key_leak_to_turkish_i(bridge: &mut InputBridge, stage: &str) {
    let key = stroke("i", "ı");
    match bridge.on_key_down(&key, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert!(
                matches!(
                    events.as_slice(),
                    [ReliableInputEvent::Key {
                        scancode: 0x17,
                        hid_usage: Some(0x0C),
                        state: KeyState::Pressed,
                        ..
                    }]
                ),
                "{stage} 后残留物理键位，实际事件为 {events:?}"
            );
        }
        other => panic!("{stage} 后期望远端键事件，实际为 {other:?}"),
    }
    let released = bridge.on_key_up(&key, AccessMode::FullControl);
    assert_key(released.as_slice(), 0x17, KeyState::Released);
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

/// 逗号小数点在无字符载荷时仍按物理键 `0x53`（HID `0x63`）成对按下与释放。
#[test]
fn comma_decimal_key_without_key_char_uses_physical_key() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let comma = Keystroke {
        modifiers: Modifiers::none(),
        key: ",".to_owned(),
        key_char: None,
    };
    let pressed = press(&mut bridge, 0x53, &comma);
    assert_key_full(
        &pressed,
        0x53,
        0x63,
        KeyState::Pressed,
        ModifierFlags::default(),
    );
    let released = release(&mut bridge, 0x53, &comma);
    assert_key_full(
        released.as_slice(),
        0x53,
        0x63,
        KeyState::Released,
        ModifierFlags::default(),
    );
    assert_eq!(bridge.tracked_key_count(), 0);
}

/// 按住快捷修饰键时，逗号小数点不得退化为文本，必须按物理键 `0x53`（HID `0x63`）发送并保留修饰位图。
#[test]
fn comma_decimal_key_with_shortcut_modifiers_preserves_physical_key() {
    let cases = [
        (
            Modifiers {
                control: true,
                ..Modifiers::none()
            },
            ModifierFlags::default().with(ModifierFlags::CTRL),
        ),
        (
            Modifiers {
                alt: true,
                ..Modifiers::none()
            },
            ModifierFlags::default().with(ModifierFlags::ALT),
        ),
        (
            Modifiers {
                platform: true,
                ..Modifiers::none()
            },
            ModifierFlags::default().with(ModifierFlags::META),
        ),
        // `function` 无对应线缆 `ModifierFlags` 位，但仍须避免退化为 `UnicodeText` 并成对释放。
        (
            Modifiers {
                function: true,
                ..Modifiers::none()
            },
            ModifierFlags::default(),
        ),
        // `Ctrl+Alt` 组合小键盘逗号小数点不得被本地快捷键误拦（如误判为 `Ctrl+Alt+Delete`）。
        (
            Modifiers {
                control: true,
                alt: true,
                ..Modifiers::none()
            },
            ModifierFlags::default()
                .with(ModifierFlags::CTRL)
                .with(ModifierFlags::ALT),
        ),
    ];
    for (modifiers, expected_flags) in cases {
        let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
        let key = Keystroke {
            modifiers,
            key: ",".to_owned(),
            key_char: Some(",".to_owned()),
        };
        let pressed = press(&mut bridge, 0x53, &key);
        assert_key_full(&pressed, 0x53, 0x63, KeyState::Pressed, expected_flags);
        let released = release(&mut bridge, 0x53, &key);
        assert_key_full(
            released.as_slice(),
            0x53,
            0x63,
            KeyState::Released,
            expected_flags,
        );
        assert_eq!(bridge.tracked_key_count(), 0);
    }
}

/// 按住美式主键区逗号（`0x33` / HID `0x36`）期间按下并抬起小键盘逗号小数点（`0x53` / HID `0x63`），不得误释放 `0x33`。
#[test]
fn comma_decimal_key_does_not_release_held_us_comma() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let comma = stroke(",", ",");
    let us_pressed = press(&mut bridge, 0x33, &comma);
    assert_key_full(
        &us_pressed,
        0x33,
        0x36,
        KeyState::Pressed,
        ModifierFlags::default(),
    );
    assert_eq!(
        press(&mut bridge, 0x53, &comma),
        [ReliableInputEvent::UnicodeText {
            text: ",".to_owned()
        }]
    );
    assert_eq!(release(&mut bridge, 0x53, &comma), None);
    assert_eq!(bridge.tracked_key_count(), 1);

    let us_released = release(&mut bridge, 0x33, &comma);
    assert_key_full(
        us_released.as_slice(),
        0x33,
        0x36,
        KeyState::Released,
        ModifierFlags::default(),
    );
    assert_eq!(bridge.tracked_key_count(), 0);
}

/// 验证所有正常与早退路径及追踪清理路径都会单次消费并清空 `physical_key_hid`，绝不残留到下次事件。
#[test]
fn physical_key_hid_is_consumed_across_all_paths() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let turkish_i = stroke("i", "i");
    let shortcut = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        key: "f".to_owned(),
        key_char: None,
    };
    let unknown = Keystroke {
        modifiers: Modifiers::none(),
        key: "UnknownSpecialKey".to_owned(),
        key_char: None,
    };

    // 1. 正常按下
    let pressed = press(&mut bridge, 0x28, &turkish_i);
    assert_key(&pressed, 0x28, KeyState::Pressed);
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "正常按下");

    // 2. 正常抬起
    let released = release(&mut bridge, 0x28, &turkish_i);
    assert_key(released.as_slice(), 0x28, KeyState::Released);
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "正常抬起");

    // 3. `prefer_character_input = true` 文本路径
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    assert_eq!(
        bridge.on_key_down(&turkish_i, AccessMode::FullControl, true, true),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::UnicodeText {
            text: "i".to_owned(),
        }])
    );
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "prefer_character_input 文本路径");

    // 4. `LocalShortcut` 早退
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    assert!(matches!(
        bridge.on_key_down(&shortcut, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::LocalShortcut { .. }
    ));
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "LocalShortcut 早退");

    // 5. `ViewOnly` 早退
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    assert_eq!(
        bridge.on_key_down(&turkish_i, AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::Ignored
    );
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "ViewOnly 按下早退");

    // 5b. 先真实按下再在 `ViewOnly` 下抬起，确保真正命中 `access_mode == ViewOnly` 抬起早退而非空表返回。
    let pressed_for_view_only = press(&mut bridge, 0x28, &turkish_i);
    assert_key(&pressed_for_view_only, 0x28, KeyState::Pressed);
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    assert_eq!(bridge.on_key_up(&turkish_i, AccessMode::ViewOnly), None);
    assert_eq!(bridge.tracked_key_count(), 0);
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "ViewOnly 抬起早退");

    // 6. 非推流早退
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    assert_eq!(
        bridge.on_key_down(&turkish_i, AccessMode::FullControl, false, false),
        KeyDispatchOutcome::Ignored
    );
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "非推流早退");

    // 7. `Ignored` 早退（使用非布局相关键位 `0x53`/HID `0x63` 触发未知键名忽略，并验证不污染下一次 `,`）
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x53));
    assert_eq!(
        bridge.on_key_down(&unknown, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::Ignored
    );
    let comma = stroke(",", ",");
    match bridge.on_key_down(&comma, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert_key_full(
                &events,
                0x33,
                0x36,
                KeyState::Pressed,
                ModifierFlags::default(),
            );
        }
        other => panic!("Ignored 早退后期望美式逗号物理键，实际为 {other:?}"),
    }
    let released = bridge.on_key_up(&comma, AccessMode::FullControl);
    assert_key_full(
        released.as_slice(),
        0x33,
        0x36,
        KeyState::Released,
        ModifierFlags::default(),
    );
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "Ignored 早退");

    // 8. `on_focus_lost(AccessMode::ViewOnly)`（触发 `clear_local_tracking`）
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    assert!(bridge.on_focus_lost(AccessMode::ViewOnly).is_empty());
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "on_focus_lost(ViewOnly)");

    // 9. `on_focus_lost(AccessMode::FullControl)`（触发 `release_all_for_guard`）
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    let guard_events = bridge.on_focus_lost(AccessMode::FullControl);
    assert_eq!(guard_events, [ReliableInputEvent::ReleaseAllModifiers]);
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "on_focus_lost(FullControl)");
    assert_eq!(bridge.tracked_key_count(), 0);
}

/// RemoteApp 入口与桌面入口共享 `on_key_down_inner`：无修饰逗号小数点走文本、组合键走物理键 `0x53`/`0x63`，
/// 且连续两次未重设 `physical_key_hid` 的按键事件均不会残留上一键物理扫描码。
#[test]
fn comma_decimal_key_and_consumption_in_remote_app() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let comma = stroke(",", ",");

    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x53));
    assert_eq!(
        bridge.on_key_down_remote_app(&comma, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::UnicodeText {
            text: ",".to_owned(),
        }])
    );
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "RemoteApp 无修饰逗号小数点");

    let ctrl_alt_comma = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        key: ",".to_owned(),
        key_char: Some(",".to_owned()),
    };
    let expected_flags = ModifierFlags::default()
        .with(ModifierFlags::CTRL)
        .with(ModifierFlags::ALT);
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x53));
    assert_eq!(
        bridge.on_key_down_remote_app(&ctrl_alt_comma, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
            scancode: 0x53,
            hid_usage: Some(0x63),
            state: KeyState::Pressed,
            modifiers: expected_flags,
        }])
    );
    let released = release(&mut bridge, 0x53, &ctrl_alt_comma);
    assert_key_full(
        released.as_slice(),
        0x53,
        0x63,
        KeyState::Released,
        expected_flags,
    );

    let turkish_i = stroke("i", "i");
    bridge.set_physical_key_hid(hid::win_scancode_to_hid(0x28));
    match bridge.on_key_down_remote_app(&turkish_i, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => assert_key(&events, 0x28, KeyState::Pressed),
        other => panic!("RemoteApp 按下期望 0x28 键事件，实际为 {other:?}"),
    }
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "RemoteApp 首次未重设物理键位");
    assert_no_physical_key_leak_to_turkish_i(&mut bridge, "RemoteApp 连续第二次未重设物理键位");
    let orig_released = release(&mut bridge, 0x28, &turkish_i);
    assert_key(orig_released.as_slice(), 0x28, KeyState::Released);
    assert_eq!(bridge.tracked_key_count(), 0);
}
