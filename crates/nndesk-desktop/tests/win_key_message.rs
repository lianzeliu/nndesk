//! GUI 线程键盘消息物理键位采样测试：消息仅投递到测试线程自身队列，不产生任何系统输入。
//!
//! @author kongweiguang
#![cfg(windows)]

use nndesk_desktop::win_key_message::{current_physical_key_hid, install_on_gui_thread};
use windows_sys::Win32::{
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW, WM_KEYDOWN, WM_KEYUP,
        WM_USER,
    },
};

/// 向本线程投递一条消息并取出，模拟 GPUI 消息循环。
fn pump(message: u32, vk: usize, lparam: u32) {
    // SAFETY: 仅操作当前线程自身的消息队列。
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        assert_ne!(
            PostThreadMessageW(GetCurrentThreadId(), message, vk, lparam as isize),
            0
        );
        assert_ne!(
            PeekMessageW(&mut msg, std::ptr::null_mut(), message, message, PM_REMOVE),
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
}
