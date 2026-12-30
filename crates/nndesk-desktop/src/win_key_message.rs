//! GUI 线程键盘消息的物理键位采样：补齐 GPUI `Keystroke` 不携带扫描码的缺口。
//!
//! 设计原因：
//! - 键名与 `VkKeyScanExW` 都无法还原键位：土耳其语 Q 布局上 `ı` 与 `i` 两个键的键名同为 `i`；
//! - 锁定版 GPUI 在 `GetMessageW` 返回后、`DispatchMessageW` 之前就处理按下消息，窗口子类过程看不到它，
//!   因此使用仅作用于本线程的 `WH_GETMESSAGE` 钩子；只读取消息，不修改也不拦截，IME 链路不受影响。
//!
//! @author kongweiguang

/// 在 GUI 线程安装一次采样钩子；非 Windows 平台为空操作。
pub fn install_on_gui_thread() {
    #[cfg(windows)]
    win_impl::install();
}

/// 返回本线程最近取出的键盘消息的物理键位；GPUI 同步派发按键，故在按键回调内即为当前按键。
pub fn current_physical_key_hid() -> Option<u16> {
    #[cfg(windows)]
    {
        nndesk_protocol::hid::win_scancode_to_hid(win_impl::current_scancode())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
mod win_impl {
    use std::cell::Cell;

    use tracing::warn;
    use windows_sys::Win32::{
        Foundation::{LPARAM, LRESULT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CallNextHookEx, HC_ACTION, MSG, PM_REMOVE, SetWindowsHookExW, WH_GETMESSAGE,
            WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    };

    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
        /// 最近一次键盘消息的扫描码（含 `0x0100_0000` 扩展位）；`0` 表示未知。
        static SCANCODE: Cell<u32> = const { Cell::new(0) };
    }

    /// 读取本线程最近一次键盘消息的扫描码。
    pub(super) fn current_scancode() -> u32 {
        SCANCODE.get()
    }

    /// 安装线程级钩子；失败时按键保持原有键名解析。钩子随线程退出由系统回收。
    pub(super) fn install() {
        if INSTALLED.get() {
            return;
        }
        // SAFETY: 回调位于本模块且仅绑定当前线程，线程级钩子无需模块句柄。
        let hook = unsafe {
            SetWindowsHookExW(
                WH_GETMESSAGE,
                Some(get_message_proc),
                std::ptr::null_mut(),
                GetCurrentThreadId(),
            )
        };
        if hook.is_null() {
            warn!("SetWindowsHookExW(WH_GETMESSAGE) 安装失败，字符键将按键名解析键位");
            return;
        }
        INSTALLED.set(true);
    }

    /// 记录从队列移除的按下/抬起消息的扫描码，随后原样交给下一个钩子。
    ///
    /// 设计原因：虽然 Win32 文档描述 `WH_GETMESSAGE` 的 `wParam` 仅为 `PM_REMOVE`/`PM_NOREMOVE`，
    /// 但 Windows 11 内核实测会原样透传 `PeekMessageW` 的完整 `wRemoveMsg`（含 `PM_NOYIELD`、`PM_QS_*`
    /// 等高位标志），且锁定版 `gpui-pre-windows 0.3.14` 的 `run_foreground_task` 正是使用
    /// `PeekMessageW(..., PM_REMOVE | PM_QS_INPUT)` 取出输入消息；严格相等判断会静默漏采，
    /// 故按位检测 `PM_REMOVE`，并额外校验 `lparam != 0` 以防御异常宿主回调传空指针。
    unsafe extern "system" fn get_message_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code == HC_ACTION as i32 && (wparam as u32 & PM_REMOVE) != 0 && lparam != 0 {
            // SAFETY: `HC_ACTION` 且 `lparam != 0` 时系统保证其指向有效的 `MSG`。
            let msg = unsafe { &*(lparam as *const MSG) };
            if matches!(
                msg.message,
                WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
            ) {
                let bits = msg.lParam as u32;
                SCANCODE.set(((bits >> 16) & 0xFF) | (bits & 0x0100_0000));
            }
        }
        // SAFETY: 参数原样转交钩子链。
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }
}
