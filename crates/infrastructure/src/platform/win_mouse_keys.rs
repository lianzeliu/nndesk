//! 被控机无物理鼠标时自动开启 Mouse Keys 的兜底守卫。
//!
//! 背景：无鼠标时 Windows 抑制系统光标，DXGI 形状不随悬停变化（卡箭头）。
//! 用户已定不要虚拟 HID 驱动，只走纯软件路线：把 Mouse Keys 正确开到
//! 当前登录用户身上，让系统把指针视为存在、形状恢复更新。
//!
//! 上一版真机无效的三个静默失效点，本版逐个堵死：
//! 1. 门控 `SM_MOUSEPRESENT` 极不可靠（虚拟鼠标/触摸/笔/PS2 端口都会让它为真），
//!    改用 RawInput 枚举 `RIM_TYPEMOUSE` 设备数判定有没有鼠标；
//! 2. host worker 是 SYSTEM 身份，`SystemParametersInfo` 读写的是调用者令牌
//!    对应用户的 per-user 设置，上一版开到了 SYSTEM 身上；本版先 impersonate
//!    当前会话登录用户再读写；
//! 3. SET 失败被吞且永不重试；本版回读验证，验证通过才记为已开启，
//!    失败保留未开启状态由 2 秒复检重试，并打日志定界。
//!
//! 守卫引用计数：首个会话保存原设置并开启，末个会话结束写回原设置；
//! 不带 `SPIF_UPDATEINIFILE` 不落注册表，进程崩溃不污染用户设置。
//!
//! @author kongweiguang

use std::sync::{Mutex, OnceLock};

/// 纯判定：仅无物理鼠标且 Mouse Keys 未开时才需要兜底开启。
pub const fn should_enable_mouse_keys(mouse_present: bool, already_on: bool) -> bool {
    !mouse_present && !already_on
}

/// 纯判定：RawInput 鼠标设备数优先于 `SM_MOUSEPRESENT`。
/// 枚举成功时以设备数为准（`SM_MOUSEPRESENT` 会被虚拟鼠标/触摸/笔误报为真，
/// 正是上一版门控从未放行的嫌疑）；枚举失败才回退系统指标。
pub const fn mouse_present_from_raw_count(
    raw_mouse_count: Option<u32>,
    sm_mouse_present: bool,
) -> bool {
    match raw_mouse_count {
        Some(count) => count > 0,
        None => sm_mouse_present,
    }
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

/// 一次探测结果：鼠标存在性、登录用户 Mouse Keys 状态与原始标志。
struct Probe {
    mouse_present: bool,
    raw_mouse_count: Option<u32>,
    already_on: bool,
    original_flags: Option<u32>,
    impersonated: bool,
}

/// 进程全局守卫状态：持有者计数、是否由守卫开启（回读验证通过才置位）、
/// 原始标志与复检线程标记。
#[derive(Default)]
struct MouseKeysGlobal {
    holders: u32,
    enabled_by_guard: bool,
    saved_flags: Option<u32>,
    monitor_running: bool,
    /// 上次探测的鼠标存在性，仅变化时打日志防刷屏。
    last_mouse_present: Option<bool>,
}

fn global() -> &'static Mutex<MouseKeysGlobal> {
    static GLOBAL: OnceLock<Mutex<MouseKeysGlobal>> = OnceLock::new();
    GLOBAL.get_or_init(|| Mutex::new(MouseKeysGlobal::default()))
}

/// 在全局锁内按一次探测结果开启/恢复；有物理鼠标时绝不改设置。
/// 开启/恢复都回读验证，失败不置位、等下轮复检重试。
fn apply_probe(state: &mut MouseKeysGlobal) {
    let probe = probe();
    if state.last_mouse_present != Some(probe.mouse_present) {
        state.last_mouse_present = Some(probe.mouse_present);
        tracing::info!(
            mouse_present = probe.mouse_present,
            raw_mouse_count = ?probe.raw_mouse_count,
            mouse_keys_already_on = probe.already_on,
            impersonated_user = probe.impersonated,
            "Mouse Keys 兜底探测：鼠标存在性变化"
        );
    }
    match monitor_action(
        probe.mouse_present,
        probe.already_on,
        state.enabled_by_guard,
    ) {
        Some(MouseKeysAction::Enable) => {
            if set_mouse_keys_verified(true) {
                state.saved_flags = probe.original_flags;
                state.enabled_by_guard = true;
                tracing::info!(
                    impersonated_user = probe.impersonated,
                    "无物理鼠标，已为登录用户开启 Mouse Keys 兜底（回读验证通过）"
                );
            } else {
                tracing::warn!(
                    impersonated_user = probe.impersonated,
                    "无物理鼠标但开启 Mouse Keys 回读验证未通过，下轮复检重试"
                );
            }
        }
        Some(MouseKeysAction::Restore) => {
            if restore_mouse_keys_verified(state.saved_flags) {
                state.enabled_by_guard = false;
                state.saved_flags = None;
                tracing::info!("物理鼠标已插回，已恢复 Mouse Keys 原设置");
            } else {
                tracing::warn!("恢复 Mouse Keys 原设置回读验证未通过，下轮复检重试");
            }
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
            if restore_mouse_keys_verified(state.saved_flags) {
                tracing::info!("会话结束，已恢复 Mouse Keys 原设置");
            } else {
                tracing::warn!("会话结束恢复 Mouse Keys 原设置回读验证未通过");
            }
            state.enabled_by_guard = false;
            state.saved_flags = None;
        }
    }
}

/// 探测物理鼠标（RawInput 设备数）与登录用户 Mouse Keys 状态。
#[cfg(windows)]
fn probe() -> Probe {
    let raw_mouse_count = raw_input_mouse_count();
    let sm_present = {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_MOUSEPRESENT};
        // SAFETY: GetSystemMetrics 无副作用。
        unsafe { GetSystemMetrics(SM_MOUSEPRESENT) != 0 }
    };
    let ((already_on, original_flags), impersonated) =
        with_logged_on_user_impersonation(read_mouse_keys_flags);
    Probe {
        mouse_present: mouse_present_from_raw_count(raw_mouse_count, sm_present),
        raw_mouse_count,
        already_on,
        original_flags,
        impersonated,
    }
}

/// 非 Windows 平台不做 Mouse Keys 兜底。
#[cfg(not(windows))]
fn probe() -> Probe {
    Probe {
        mouse_present: true,
        raw_mouse_count: None,
        already_on: false,
        original_flags: None,
        impersonated: false,
    }
}

/// 开启 Mouse Keys 并回读验证登录用户侧确实已开启。
#[cfg(windows)]
fn set_mouse_keys_verified(on: bool) -> bool {
    let (verified, _) = with_logged_on_user_impersonation(|| {
        write_mouse_keys_on(on);
        read_mouse_keys_flags().0 == on
    });
    verified
}

/// 写回原始标志并回读验证开启位与原始一致。
#[cfg(windows)]
fn restore_mouse_keys_verified(saved_flags: Option<u32>) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::MKF_MOUSEKEYSON;
    let want_on = saved_flags.is_some_and(|f| f & MKF_MOUSEKEYSON != 0);
    set_mouse_keys_verified(want_on)
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
fn set_mouse_keys_verified(_on: bool) -> bool {
    false
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
fn restore_mouse_keys_verified(_saved_flags: Option<u32>) -> bool {
    false
}

/// RawInput 枚举鼠标类设备数量；枚举失败返回 `None` 交由调用方回退。
#[cfg(windows)]
fn raw_input_mouse_count() -> Option<u32> {
    use windows::Win32::UI::Input::{GetRawInputDeviceList, RAWINPUTDEVICELIST, RIM_TYPEMOUSE};

    let entry_size = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut count: u32 = 0;
    // SAFETY: 先以空缓冲查询设备总数，再按总数分配缓冲二次调用；
    // 两次调用的缓冲与计数指针均指向栈/堆上有效内存。
    unsafe {
        if GetRawInputDeviceList(None, &mut count, entry_size) == u32::MAX {
            return None;
        }
        if count == 0 {
            return Some(0);
        }
        let mut devices = vec![RAWINPUTDEVICELIST::default(); count as usize];
        let written = GetRawInputDeviceList(Some(devices.as_mut_ptr()), &mut count, entry_size);
        if written == u32::MAX {
            return None;
        }
        devices.truncate(written as usize);
        Some(devices.iter().filter(|d| d.dwType == RIM_TYPEMOUSE).count() as u32)
    }
}

/// 读取当前线程令牌对应用户的 Mouse Keys 开启位与原始标志。
#[cfg(windows)]
fn read_mouse_keys_flags() -> (bool, Option<u32>) {
    use windows::Win32::UI::Accessibility::MOUSEKEYS;
    use windows::Win32::UI::WindowsAndMessaging::{
        MKF_MOUSEKEYSON, SPI_GETMOUSEKEYS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        SystemParametersInfoW,
    };

    let mut keys = MOUSEKEYS {
        cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
        ..Default::default()
    };
    // SAFETY: SystemParametersInfoW 写入栈上 MOUSEKEYS，cbSize 已正确填写。
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            keys.cbSize,
            Some(std::ptr::addr_of_mut!(keys).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if ok {
        (keys.dwFlags & MKF_MOUSEKEYSON != 0, Some(keys.dwFlags))
    } else {
        (false, None)
    }
}

/// 写当前线程令牌对应用户的 Mouse Keys 开启位（广播变更、不落注册表）。
#[cfg(windows)]
fn write_mouse_keys_on(on: bool) {
    use windows::Win32::UI::Accessibility::MOUSEKEYS;
    use windows::Win32::UI::WindowsAndMessaging::{
        MKF_MOUSEKEYSON, SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, SPIF_SENDCHANGE,
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut keys = MOUSEKEYS {
        cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
        ..Default::default()
    };
    // SAFETY: 先读当前结构体保留速度等参数，只改 dwFlags 后写回；
    // SPIF_SENDCHANGE 广播 WM_SETTINGCHANGE，不带 UPDATEINIFILE 不落盘。
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            keys.cbSize,
            Some(std::ptr::addr_of_mut!(keys).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if on {
            keys.dwFlags |= MKF_MOUSEKEYSON;
        } else {
            keys.dwFlags &= !MKF_MOUSEKEYSON;
        }
        let _ = SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            keys.cbSize,
            Some(std::ptr::addr_of_mut!(keys).cast()),
            SPIF_SENDCHANGE,
        );
    }
}

/// 在 impersonate 当前会话登录用户的线程身份下执行闭包，返回结果与是否成功 impersonate。
///
/// host worker 是 SYSTEM 身份，Mouse Keys 是 per-user 设置，必须切到登录用户
/// 身份读写才作用于被控桌面；锁屏/未登录拿不到用户令牌时回退当前身份执行，
/// 由回读验证与日志暴露是否生效。impersonation 严格限定在本线程闭包内并还原，
/// 不泄漏到线程池其他任务（调用方为守卫专用复检线程与会话泵线程）。
#[cfg(windows)]
fn with_logged_on_user_impersonation<T>(f: impl FnOnce() -> T) -> (T, bool) {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{
            DuplicateTokenEx, RevertToSelf, SecurityImpersonation, TOKEN_IMPERSONATE,
            TOKEN_QUERY, TokenImpersonation,
        },
        System::{
            RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
            Threading::{GetCurrentProcessId, SetThreadToken},
        },
    };

    // SAFETY: 令牌句柄均由本函数获取并在返回前关闭；SetThreadToken 成功后
    // 必经 RevertToSelf 还原，闭包不跨线程。
    unsafe {
        let mut session_id: u32 = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id).is_err() {
            return (f(), false);
        }
        let mut user_token = HANDLE::default();
        if WTSQueryUserToken(session_id, &mut user_token).is_err() || user_token.is_invalid() {
            return (f(), false);
        }
        let mut impersonation_token = HANDLE::default();
        let duplicated = DuplicateTokenEx(
            user_token,
            TOKEN_IMPERSONATE | TOKEN_QUERY,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &mut impersonation_token,
        )
        .is_ok();
        let _ = CloseHandle(user_token);
        if !duplicated || impersonation_token.is_invalid() {
            return (f(), false);
        }
        if SetThreadToken(None, Some(impersonation_token)).is_err() {
            let _ = CloseHandle(impersonation_token);
            return (f(), false);
        }
        let result = f();
        let _ = RevertToSelf();
        let _ = CloseHandle(impersonation_token);
        (result, true)
    }
}
