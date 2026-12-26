//! 被控机无物理鼠标时自动开启 Mouse Keys 的兜底守卫。
//!
//! 背景：无鼠标时 Windows 抑制系统光标，DXGI 形状不随悬停变化（卡箭头），
//! 远端光标甚至不上报可见。真虚拟 HID 鼠标需要 UMDF2+VHF 驱动打包与签名，
//! 本批先用系统自带 Mouse Keys 让光标恢复显示与形状更新；这不是真虚拟 HID。
//! 守卫引用计数：首个会话保存原设置并开启，末个会话结束写回原设置；
//! `fWinIni=0` 不落注册表，进程崩溃不污染用户设置。
//!
//! @author kongweiguang

use std::sync::{Mutex, OnceLock};

/// 纯判定：仅无物理鼠标且 Mouse Keys 未开时才需要兜底开启。
pub const fn should_enable_mouse_keys(mouse_present: bool, already_on: bool) -> bool {
    !mouse_present && !already_on
}

/// 守卫动作，纯逻辑供跨平台测试锁定开关/恢复配对。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseKeysAction {
    /// 无鼠标且未开启：保存原设置并开启。
    Enable,
    /// 物理鼠标回来或会话结束：写回原设置。
    Restore,
}

/// 热插拔复检纯判定：平时有鼠标完全不动设置；中途拔掉才开启，插回只撤守卫自己开的。
pub fn monitor_action(
    mouse_present: bool,
    already_on: bool,
    enabled_by_guard: bool,
) -> Option<MouseKeysAction> {
    if should_enable_mouse_keys(mouse_present, already_on) && !enabled_by_guard {
        Some(MouseKeysAction::Enable)
    } else if mouse_present && enabled_by_guard {
        Some(MouseKeysAction::Restore)
    } else {
        None
    }
}

/// 进程全局守卫状态：持有者计数、是否由守卫开启、原始标志与复检线程标记。
#[derive(Default)]
struct MouseKeysGlobal {
    holders: u32,
    enabled_by_guard: bool,
    saved_flags: Option<u32>,
    monitor_running: bool,
}

fn global() -> &'static Mutex<MouseKeysGlobal> {
    static GLOBAL: OnceLock<Mutex<MouseKeysGlobal>> = OnceLock::new();
    GLOBAL.get_or_init(|| Mutex::new(MouseKeysGlobal::default()))
}

/// 在全局锁内按一次探测结果开启/恢复；有物理鼠标时绝不改设置。
fn apply_probe(state: &mut MouseKeysGlobal) {
    let (mouse_present, already_on, original_flags) = probe();
    match monitor_action(mouse_present, already_on, state.enabled_by_guard) {
        Some(MouseKeysAction::Enable) => {
            state.saved_flags = original_flags;
            state.enabled_by_guard = true;
            set_mouse_keys(true);
        }
        Some(MouseKeysAction::Restore) => {
            state.enabled_by_guard = false;
            let saved = state.saved_flags.take();
            set_mouse_keys_flags(saved);
        }
        _ => {}
    }
}

/// RAII 守卫：会话存活期间持有并热插拔复检，Drop 时末个持有者恢复原设置。
pub struct MouseKeysGuard {
    active: bool,
}

impl MouseKeysGuard {
    /// 登记持有者并立即探测一次；首个持有者另起 2 秒复检线程覆盖中途拔插。
    pub fn acquire() -> Self {
        let spawn_monitor = {
            let mut state = global().lock().unwrap_or_else(|p| p.into_inner());
            state.holders = state.holders.saturating_add(1);
            apply_probe(&mut state);
            if state.monitor_running {
                false
            } else {
                state.monitor_running = true;
                true
            }
        };
        if spawn_monitor {
            std::thread::spawn(|| {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let mut state = global().lock().unwrap_or_else(|p| p.into_inner());
                    if state.holders == 0 {
                        state.monitor_running = false;
                        break;
                    }
                    apply_probe(&mut state);
                }
            });
        }
        Self { active: true }
    }
}

impl Drop for MouseKeysGuard {
    /// 末个守卫释放时写回开启前的原始标志；用户原本开着则不误关。
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = global().lock().unwrap_or_else(|p| p.into_inner());
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 && state.enabled_by_guard {
            state.enabled_by_guard = false;
            let saved = state.saved_flags.take();
            set_mouse_keys_flags(saved);
        }
    }
}

/// 探测物理鼠标与当前 Mouse Keys 状态；非 Windows 返回有鼠标不兜底。
#[cfg(windows)]
fn probe() -> (bool, bool, Option<u32>) {
    use windows::Win32::UI::Accessibility::MOUSEKEYS;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, MKF_MOUSEKEYSON, SM_MOUSEPRESENT, SPI_GETMOUSEKEYS,
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    // SAFETY: GetSystemMetrics 无副作用；SystemParametersInfoW 写入栈上 MOUSEKEYS。
    unsafe {
        let mouse_present = GetSystemMetrics(SM_MOUSEPRESENT) != 0;
        let mut keys = MOUSEKEYS {
            cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
            ..Default::default()
        };
        let ok = SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            keys.cbSize,
            Some(std::ptr::addr_of_mut!(keys).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok();
        if ok {
            (
                mouse_present,
                keys.dwFlags & MKF_MOUSEKEYSON != 0,
                Some(keys.dwFlags),
            )
        } else {
            (mouse_present, false, None)
        }
    }
}

/// 非 Windows 平台不做 Mouse Keys 兜底。
#[cfg(not(windows))]
fn probe() -> (bool, bool, Option<u32>) {
    (true, false, None)
}

/// 开启 Mouse Keys（仅运行时，不写注册表）。
#[cfg(windows)]
fn set_mouse_keys(on: bool) {
    use windows::Win32::UI::WindowsAndMessaging::MKF_MOUSEKEYSON;
    if on {
        set_mouse_keys_flags(Some(MKF_MOUSEKEYSON));
    }
}

/// 按标志位写回 Mouse Keys 设置；`None` 时清除开启位。
#[cfg(windows)]
fn set_mouse_keys_flags(flags: Option<u32>) {
    use windows::Win32::UI::Accessibility::MOUSEKEYS;
    use windows::Win32::UI::WindowsAndMessaging::{
        MKF_MOUSEKEYSON, SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        SystemParametersInfoW,
    };

    // SAFETY: 先读当前结构体保留速度等参数，只改 dwFlags 后写回；fWinIni=0 不落盘。
    unsafe {
        let mut keys = MOUSEKEYS {
            cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
            ..Default::default()
        };
        let _ = SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            keys.cbSize,
            Some(std::ptr::addr_of_mut!(keys).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        keys.dwFlags = match flags {
            Some(saved) => (keys.dwFlags & !MKF_MOUSEKEYSON) | (saved & MKF_MOUSEKEYSON),
            None => keys.dwFlags & !MKF_MOUSEKEYSON,
        };
        let _ = SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            keys.cbSize,
            Some(std::ptr::addr_of_mut!(keys).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
fn set_mouse_keys(_on: bool) {}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
fn set_mouse_keys_flags(_flags: Option<u32>) {}
