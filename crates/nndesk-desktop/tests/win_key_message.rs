//! GUI 线程键盘消息物理键位采样测试：消息仅投递到测试线程自身队列，不产生任何系统输入。
//!
//! @author kongweiguang
#![cfg(windows)]

use nndesk_desktop::win_key_message::{current_physical_key_hid, install_on_gui_thread};
use windows_sys::Win32::{
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        MSG, PM_NOREMOVE, PM_NOYIELD, PM_QS_INPUT, PM_QS_POSTMESSAGE, PM_REMOVE, PeekMessageW,
        PostThreadMessageW, WM_KEYDOWN, WM_KEYUP, WM_USER,
    },
};

/// 向本线程投递一条消息并按指定标志取出，模拟 GPUI 消息循环。
fn pump_with_flags(message: u32, vk: usize, lparam: u32, flags: u32) {
    // SAFETY: 仅操作当前线程自身的消息队列。
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        assert_ne!(
            PostThreadMessageW(GetCurrentThreadId(), message, vk, lparam as isize),
            0
        );
        assert_ne!(
            PeekMessageW(&mut msg, std::ptr::null_mut(), message, message, flags),
            0
        );
    }
}

/// 向本线程投递一条消息并按 `PM_REMOVE` 取出。
fn pump(message: u32, vk: usize, lparam: u32) {
    pump_with_flags(message, vk, lparam, PM_REMOVE);
}

/// 将先前以 `PM_NOREMOVE` 窥视的 `WM_KEYDOWN` 消息移出本线程队列，避免污染后续断言。
fn drain_keydown() {
    // SAFETY: 仅消费当前测试线程队列中刚投递的 `WM_KEYDOWN` 消息。
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        assert_ne!(
            PeekMessageW(
                &mut msg,
                std::ptr::null_mut(),
                WM_KEYDOWN,
                WM_KEYDOWN,
                PM_REMOVE,
            ),
            0
        );
    }
}

/// 扫描码与扩展位决定键位，虚拟键码不参与；其他消息不改变当前键位。
#[test]
fn keyboard_messages_expose_physical_position() {
    pump(WM_KEYDOWN, 0xDE, 0x0028_0001);
    assert_eq!(current_physical_key_hid(), None, "未安装钩子时保持键名解析");

    install_on_gui_thread();
    install_on_gui_thread();
    // 土耳其语 Q：`i` 键为 VK_OEM_7 / 0x28，`ı` 键为 VK_I / 0x17。
    pump(WM_KEYDOWN, 0xDE, 0x0028_0001);
    assert_eq!(current_physical_key_hid(), Some(0x34));
    pump(WM_KEYDOWN, 0x49, 0x0017_0001);
    assert_eq!(current_physical_key_hid(), Some(0x0C));
    pump(WM_USER, 0, 0);
    assert_eq!(current_physical_key_hid(), Some(0x0C));
    pump(WM_KEYUP, 0xDE, 0xC028_0001);
    assert_eq!(current_physical_key_hid(), Some(0x34));
    // 主键区 `/` 与小键盘 `/` 仅由扩展位区分。
    pump(WM_KEYDOWN, 0xBF, 0x0035_0001);
    assert_eq!(current_physical_key_hid(), Some(0x38));
    pump(WM_KEYDOWN, 0x6F, 0x0135_0001);
    assert_eq!(current_physical_key_hid(), Some(0x54));

    // `PM_NOREMOVE` 仅窥视消息，不得覆盖最近一次采样值；测试后立即移除避免污染队列。
    pump_with_flags(WM_KEYDOWN, 0x49, 0x0017_0001, PM_NOREMOVE);
    assert_eq!(current_physical_key_hid(), Some(0x54));
    drain_keydown();
    assert_eq!(current_physical_key_hid(), Some(0x0C));

    // `PM_NOREMOVE | PM_QS_POSTMESSAGE` 同样未移除消息，即使高 16 位非零也不得误采样。
    pump_with_flags(
        WM_KEYDOWN,
        0xDE,
        0x0028_0001,
        PM_NOREMOVE | PM_QS_POSTMESSAGE,
    );
    assert_eq!(current_physical_key_hid(), Some(0x0C));
    drain_keydown();
    assert_eq!(current_physical_key_hid(), Some(0x34));

    // `PostThreadMessageW` 投递的消息归入 `QS_POSTMESSAGE` 而非硬件 `QS_INPUT`，
    // 纯 `PM_REMOVE | PM_QS_INPUT` 无法取出该测试消息（本测试不注入真实系统输入）；
    // 组合 `PM_QS_POSTMESSAGE` 可在真实线程队列上验证携带 `PM_QS_*` 高位标志时钩子仍按位识别 `PM_REMOVE`。
    pump_with_flags(
        WM_KEYDOWN,
        0x49,
        0x0017_0001,
        PM_REMOVE | PM_QS_INPUT | PM_QS_POSTMESSAGE,
    );
    assert_eq!(current_physical_key_hid(), Some(0x0C));

    // `PM_REMOVE | PM_NOYIELD` 同样携带额外标志位，必须正常更新采样。
    pump_with_flags(WM_KEYDOWN, 0xDE, 0x0028_0001, PM_REMOVE | PM_NOYIELD);
    assert_eq!(current_physical_key_hid(), Some(0x34));

    // `PM_NOREMOVE | PM_NOYIELD` 低位仍为 0，即使携带额外标志也不得误采样。
    pump_with_flags(WM_KEYDOWN, 0x49, 0x0017_0001, PM_NOREMOVE | PM_NOYIELD);
    assert_eq!(current_physical_key_hid(), Some(0x34));
    drain_keydown();
    assert_eq!(current_physical_key_hid(), Some(0x0C));

    // 扫描码字段为 0 的合成消息应清空采样并回退为 `None`。
    pump(WM_KEYDOWN, 0x49, 0x0000_0001);
    assert_eq!(current_physical_key_hid(), None);
}
