//! Windows 电源动作、提权特权、防休眠与默认扬声器静音底层 Win32 FFI 实现。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{ffi::c_void, mem::size_of, ptr};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError,
            HANDLE, LUID, RPC_E_CHANGED_MODE,
        },
        Security::{
            AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES,
            TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::{
    error::InfraError,
    platform::win_power_backend::{
        SOFTWARE_SAS_GENERATION_VALUE, WINDOWS_POLICIES_SYSTEM_SUBKEY,
        plan_software_sas_generation_update,
    },
};

type Hkey = isize;
const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002_u32 as i32 as isize;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const KEY_WOW64_64KEY: u32 = 0x0100;
const REG_DWORD: u32 = 4;
const ERROR_FILE_NOT_FOUND_CODE: i32 = 2;
const ERROR_MORE_DATA_CODE: i32 = 234;

const EWX_LOGOFF: u32 = 0x0000_0000;
const SHTDN_REASON_MAJOR_OTHER: u32 = 0x0000_0000;
const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;

const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
const ES_CONTINUOUS: u32 = 0x8000_0000;

#[link(name = "user32")]
unsafe extern "system" {
    fn LockWorkStation() -> i32;
    fn ExitWindowsEx(u_flags: u32, dw_reason: u32) -> i32;
    fn BlockInput(f_block_it: i32) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn InitiateSystemShutdownExW(
        machine_name: *const u16,
        message: *const u16,
        timeout: u32,
        force_apps_closed: i32,
        reboot_after_shutdown: i32,
        reason: u32,
    ) -> i32;
    fn RegOpenKeyExW(
        h_key: Hkey,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        phk_result: *mut Hkey,
    ) -> i32;
    fn RegCreateKeyExW(
        h_key: Hkey,
        lp_sub_key: *const u16,
        reserved: u32,
        lp_class: *const u16,
        dw_options: u32,
        sam_desired: u32,
        lp_security_attributes: *const c_void,
        phk_result: *mut Hkey,
        lpdw_disposition: *mut u32,
    ) -> i32;
    fn RegQueryValueExW(
        h_key: Hkey,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        h_key: Hkey,
        lp_value_name: *const u16,
        reserved: u32,
        dw_type: u32,
        lp_data: *const u8,
        cb_data: u32,
    ) -> i32;
    fn RegCloseKey(h_key: Hkey) -> i32;
}

struct OwnedHkey(Hkey);
impl Drop for OwnedHkey {
    fn drop(&mut self) {
        if self.0 != 0 {
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    fn SetLastError(dw_err_code: u32);
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedLibrary(*mut c_void);
impl Drop for OwnedLibrary {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

/// 调用 Win32 `LockWorkStation()` 锁定当前交互式桌面。
pub(crate) fn lock_workstation() -> Result<(), InfraError> {
    // SAFETY: 无参 Win32 调用，立即检查返回值与 OS 错误码。
    unsafe { SetLastError(0) };
    if unsafe { LockWorkStation() } != 0 {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    Err(InfraError::SystemControl {
        action: "lock_screen",
        reason: format!("Win32 LockWorkStation 执行失败（OS 错误码 {code}）"),
    })
}

/// 调用 Win32 `ExitWindowsEx(EWX_LOGOFF)` 注销当前交互式用户会话。
pub(crate) fn sign_out_session() -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe {
        ExitWindowsEx(
            EWX_LOGOFF,
            SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    } != 0
    {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    Err(InfraError::SystemControl {
        action: "sign_out",
        reason: format!("Win32 ExitWindowsEx(EWX_LOGOFF) 执行失败（OS 错误码 {code}）"),
    })
}

/// 读取 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration` 当前 DWORD 值。
/// 固定四字节缓冲区只接受完整 DWORD；缺失、错误类型或超长数据视为未配置以触发覆盖修复，
/// 真实访问错误仍向上传递，避免把损坏的 REG_SZ 误报为权限不足。
fn read_software_sas_generation() -> Result<Option<u32>, i32> {
    let subkey_w = to_wide_null(WINDOWS_POLICIES_SYSTEM_SUBKEY);
    let value_w = to_wide_null(SOFTWARE_SAS_GENERATION_VALUE);
    let mut hkey: Hkey = 0;
    let open_rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            KEY_QUERY_VALUE | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if open_rc == ERROR_FILE_NOT_FOUND_CODE {
        return Ok(None);
    }
    if open_rc != 0 {
        return Err(open_rc);
    }
    let _guard = OwnedHkey(hkey);
    let mut reg_type = 0u32;
    let mut raw = [0u8; 4];
    let mut cb_data = raw.len() as u32;
    let query_rc = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            raw.as_mut_ptr(),
            &mut cb_data,
        )
    };
    if query_rc == ERROR_FILE_NOT_FOUND_CODE || query_rc == ERROR_MORE_DATA_CODE {
        return Ok(None);
    }
    if query_rc != 0 {
        return Err(query_rc);
    }
    if reg_type != REG_DWORD || cb_data != 4 {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes(raw)))
}

/// 幂等确保 `HKLM\...\Policies\System\SoftwareSASGeneration` 已置位服务权限（位 0），
/// 防止 Windows Server 静默丢弃 `sas.dll!SendSAS(FALSE)` 导致锁屏无法弹出密码框。
pub(crate) fn ensure_software_sas_generation_enabled() -> Result<(), InfraError> {
    let current = match read_software_sas_generation() {
        Ok(val) => val,
        Err(rc) => {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: format!(
                    "读取 Windows 软件安全注意序列策略 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE} 失败（Win32 错误码 {rc}）"
                ),
            });
        }
    };
    let Some(desired) = plan_software_sas_generation_update(current) else {
        return Ok(());
    };

    let subkey_w = to_wide_null(WINDOWS_POLICIES_SYSTEM_SUBKEY);
    let value_w = to_wide_null(SOFTWARE_SAS_GENERATION_VALUE);
    let mut hkey: Hkey = 0;
    let mut disposition = 0u32;
    let create_rc = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            ptr::null(),
            &mut hkey,
            &mut disposition,
        )
    };
    if create_rc != 0 {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: format!(
                "Windows 未启用 SoftwareSASGeneration 策略（当前值 {current:?}），自动写入 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE}={desired} 失败（Win32 错误码 {create_rc}）；请在被控端组策略启用「软件安全注意序列」或以管理员设置该注册表项为 1/3"
            ),
        });
    }
    let _guard = OwnedHkey(hkey);
    let bytes = desired.to_le_bytes();
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            value_w.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if set_rc != 0 {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: format!(
                "Windows 未启用 SoftwareSASGeneration 策略（当前值 {current:?}），写入 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE}={desired} 失败（Win32 错误码 {set_rc}）；请在被控端组策略启用「软件安全注意序列」或以管理员设置该注册表项为 1/3"
            ),
        });
    }
    Ok(())
}

/// 服务进程 SAS broker 命名事件：仅 SYSTEM/管理员可触发。
/// v3：旧版对象可能被残留进程句柄持有且残留信号态，换名彻底隔离。
const SAS_BROKER_EVENT_NAME: &str = r"Global\NNDeskSendSas-v3";
/// 旧版服务事件名：覆盖安装不重启服务时旧服务进程仍只监听旧名，
/// Worker 依次回退触发，避免新旧版本错位时 CAD 直接报 broker 不可用。
const SAS_BROKER_LEGACY_EVENT_NAMES: [&str; 2] =
    [r"Global\NNDeskSendSas-v2", r"Global\NNDeskSendSas-v1"];
/// 服务启动宽限：期内信号一律排空丢弃，服务启停/安装绝不触发 SendSAS，
/// 只认宽限后远端明确 PowerAction 的触发。
const SAS_BROKER_STARTUP_GRACE_MS: u32 = 10_000;
const SAS_BROKER_EVENT_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)";
const EVENT_MODIFY_STATE: u32 = 0x0002;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const INFINITE: u32 = 0xFFFF_FFFF;
const ERROR_ALREADY_EXISTS_CODE: u32 = 183;
/// 两次 SendSAS 最小间隔：冷却期内重复信号一律排空丢弃，防无限 Ctrl+Alt+Del。
const SAS_BROKER_COOLDOWN_MS: u32 = 5_000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        lp_event_attributes: *const c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> isize;
    fn OpenEventW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> isize;
    fn SetEvent(h_event: isize) -> i32;
    fn ResetEvent(h_event: isize) -> i32;
    fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}

/// 事件句柄 RAII：所有退出路径（含线程启动失败、监听循环异常退出）统一关闭，不泄漏。
struct OwnedEvent(isize);
// SAFETY: 事件句柄可跨线程等待/触发，独占所有权随结构体移动。
unsafe impl Send for OwnedEvent {}
impl Drop for OwnedEvent {
    fn drop(&mut self) {
        if self.0 != 0 {
            let _ = unsafe { CloseHandle(HANDLE(self.0 as *mut c_void)) };
        }
    }
}

/// 本进程是否位于 Session 0（SCM 服务进程所在会话）；查询失败按非服务处理。
fn current_process_in_session_zero() -> bool {
    let mut session_id = u32::MAX;
    // SAFETY: session_id 为栈上有效输出指针。
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) != 0 && session_id == 0 }
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut c_void,
        security_descriptor_size: *mut u32,
    ) -> i32;
}

/// 在 SCM 服务进程（Session 0）内启动 SAS broker 监听线程。
///
/// 设计原因：`SendSAS(FALSE)` 要求调用方是真正的系统服务进程；服务派生到
/// 用户会话的 SYSTEM Worker（sidecar）直接调用会被 Windows 静默丢弃
/// （返回 void、无错误码，表现为「已发送但安全桌面不弹」）。
/// Worker 改为触发本命名事件，由服务进程亲自调用 `SendSAS(FALSE)`。
/// 创建 SAS broker 事件的单次尝试结果。
enum SasBrokerCreate {
    /// 本进程独占创建成功。
    Unique(OwnedEvent),
    /// 事件已被旧服务进程持有（启停重叠期），等其退出后重试。
    AlreadyExists,
    /// 创建失败，携带 OS 错误码。
    Failed(u32),
}

/// 单次尝试创建 SAS broker 命名事件（手动重置、初始无信号、仅 SYSTEM/管理员）。
fn try_create_sas_broker_event() -> SasBrokerCreate {
    let sddl_w = to_wide_null(SAS_BROKER_EVENT_SDDL);
    let mut sd: *mut c_void = ptr::null_mut();
    // SAFETY: SDDL 为静态字符串，输出安全描述符由 LocalFree 释放。
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
    {
        return SasBrokerCreate::Failed(unsafe { GetLastError().0 });
    }
    // SECURITY_ATTRIBUTES 布局：nLength(DWORD) + lpSecurityDescriptor + bInheritHandle(BOOL)
    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        security_descriptor: *mut c_void,
        inherit_handle: i32,
    }
    let attrs = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        security_descriptor: sd,
        inherit_handle: 0,
    };
    let name_w = to_wide_null(SAS_BROKER_EVENT_NAME);
    unsafe { SetLastError(0) };
    // SAFETY: attrs/name_w 在调用期间存活；手动重置事件，初始无信号，
    // 信号清理由监听线程显式 ResetEvent，不依赖自动重置语义。
    let event = OwnedEvent(unsafe {
        CreateEventW(
            (&attrs as *const SecurityAttributes).cast(),
            1,
            0,
            name_w.as_ptr(),
        )
    });
    let last = unsafe { GetLastError().0 };
    unsafe { LocalFree(sd) };
    if event.0 == 0 {
        return SasBrokerCreate::Failed(last);
    }
    if last == ERROR_ALREADY_EXISTS_CODE {
        // event 在此 drop 关闭句柄，不占用旧进程的事件对象。
        return SasBrokerCreate::AlreadyExists;
    }
    SasBrokerCreate::Unique(event)
}

pub fn start_sas_broker_listener() -> Result<(), InfraError> {
    std::thread::Builder::new()
        .name("nndesk-sas-broker".to_owned())
        .spawn(move || {
            // 新旧服务启停重叠时旧进程仍持有事件：等其退出后接管，
            // 绝不因 ALREADY_EXISTS 放弃监听（否则 CAD 永久报 broker 不可用）。
            let event = loop {
                match try_create_sas_broker_event() {
                    SasBrokerCreate::Unique(event) => break event,
                    SasBrokerCreate::AlreadyExists => {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                    SasBrokerCreate::Failed(code) => {
                        tracing::warn!(code, "创建 SAS broker 事件失败，Ctrl+Alt+Del 不可用");
                        return;
                    }
                }
            };
            // 启动先清信号并宽限排空：残留/启停期信号绝不触发 SendSAS。
            // 宽限按固定截止时刻计，重复信号不延长宽限。
            // SAFETY: event 由本线程独占持有，循环退出时 RAII 关闭。
            unsafe { ResetEvent(event.0) };
            let grace_deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(u64::from(SAS_BROKER_STARTUP_GRACE_MS));
            loop {
                let remaining = grace_deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                // SAFETY: 同上。
                let rc = unsafe {
                    WaitForSingleObject(
                        event.0,
                        remaining.as_millis().min(u128::from(u32::MAX)) as u32,
                    )
                };
                if rc == WAIT_TIMEOUT {
                    break;
                }
                if rc != WAIT_OBJECT_0 {
                    return;
                }
                // SAFETY: 同上。
                unsafe { ResetEvent(event.0) };
                tracing::warn!("SAS broker 启动宽限期内触发已丢弃");
            }
            loop {
                // SAFETY: 同上。
                if unsafe { WaitForSingleObject(event.0, INFINITE) } != WAIT_OBJECT_0 {
                    break;
                }
                // 唤醒即清信号，再执行；执行后冷却排空重复信号。
                // SAFETY: 同上。
                unsafe { ResetEvent(event.0) };
                tracing::info!("SAS broker 收到触发，执行 SendSAS");
                if let Err(err) = send_sas_direct() {
                    tracing::warn!(%err, "SAS broker 执行 SendSAS 失败");
                }
                // 冷却：期间到达的信号全部丢弃，防重复触发无限 Ctrl+Alt+Del。
                loop {
                    // SAFETY: 同上。
                    let rc = unsafe { WaitForSingleObject(event.0, SAS_BROKER_COOLDOWN_MS) };
                    if rc == WAIT_TIMEOUT {
                        break;
                    }
                    if rc != WAIT_OBJECT_0 {
                        return;
                    }
                    // SAFETY: 同上。
                    unsafe { ResetEvent(event.0) };
                    tracing::warn!("SAS broker 冷却期内重复触发已丢弃");
                }
            }
        })
        .map_err(|err| InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("启动 SAS broker 线程失败：{err}"),
        })?;
    Ok(())
}

/// 触发服务进程 SAS broker 事件：先当前名，旧服务未重启时回退旧名；
/// 全部打不开返回最后的 OS 错误码（2=不存在、5=无权限）便于定位。
fn signal_sas_broker() -> Result<(), u32> {
    let mut last_error = 0;
    for name in std::iter::once(SAS_BROKER_EVENT_NAME).chain(SAS_BROKER_LEGACY_EVENT_NAMES) {
        let name_w = to_wide_null(name);
        unsafe { SetLastError(0) };
        // SAFETY: name_w 在调用期间存活；句柄由 RAII 在返回时关闭。
        let event = OwnedEvent(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name_w.as_ptr()) });
        if event.0 == 0 {
            last_error = unsafe { GetLastError().0 };
            continue;
        }
        // SAFETY: event 为刚打开的有效句柄。
        if unsafe { SetEvent(event.0) } != 0 {
            return Ok(());
        }
        last_error = unsafe { GetLastError().0 };
    }
    Err(last_error)
}

/// 发送 Ctrl+Alt+Del：优先经服务进程 broker 执行；无 broker 时仅 Session 0
/// 服务进程可直调，非服务进程直调会被 Windows 静默丢弃，绝不假报成功。
pub(crate) fn send_sas_ctrl_alt_del() -> Result<(), InfraError> {
    if !is_current_process_elevated()? {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: "发送 Ctrl+Alt+Del（SendSAS）需要以系统服务或管理员权限运行".to_owned(),
        });
    }
    let broker_error = match signal_sas_broker() {
        Ok(()) => return Ok(()),
        Err(code) => code,
    };
    if !current_process_in_session_zero() {
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!(
                "SAS broker 不可用（OS 错误码 {broker_error}）且本进程非系统服务，SendSAS 直调会被系统丢弃；请确认 nnDesk 服务正在运行"
            ),
        });
    }
    send_sas_direct()
}

/// 校验 `SoftwareSASGeneration` 策略后动态加载 `sas.dll` 并调用 `SendSAS(FALSE)`。
/// 仅应在 SCM 服务进程内调用；非服务进程调用会被 Windows 静默丢弃。
fn send_sas_direct() -> Result<(), InfraError> {
    ensure_software_sas_generation_enabled()?;
    let dll_wide = to_wide_null("sas.dll");
    unsafe { SetLastError(0) };
    let module = unsafe { LoadLibraryW(dll_wide.as_ptr()) };
    if module.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("动态加载 sas.dll 失败（OS 错误码 {code}）"),
        });
    }
    let _lib_guard = OwnedLibrary(module);
    let symbol = unsafe { GetProcAddress(module, c"SendSAS".as_ptr().cast::<u8>()) };
    if symbol.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("未在 sas.dll 中找到 SendSAS 导出函数（OS 错误码 {code}）"),
        });
    }
    // SAFETY: `SendSAS` 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`。
    let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(symbol) };
    unsafe { send_sas(0) };
    Ok(())
}

/// 启用 `SeShutdownPrivilege` 后执行重启或关机。
pub(crate) fn initiate_power_transition(reboot: bool) -> Result<(), InfraError> {
    let action = if reboot { "restart" } else { "shutdown" };
    enable_shutdown_privilege(action)?;
    unsafe { SetLastError(0) };
    if unsafe {
        InitiateSystemShutdownExW(
            ptr::null(),
            ptr::null(),
            0,
            1,
            i32::from(reboot),
            SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    } != 0
    {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if code == ERROR_ACCESS_DENIED.0 {
        return Err(InfraError::PermissionDenied {
            action,
            reason: "当前账户缺少关机/重启权限（ERROR_ACCESS_DENIED）".to_owned(),
        });
    }
    Err(InfraError::SystemControl {
        action,
        reason: format!("Win32 InitiateSystemShutdownExW 执行失败（OS 错误码 {code}）"),
    })
}

thread_local! {
    static CURRENT_THREAD_BLOCK_INPUT_HELD: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// 在当前 OS 线程上调用 Win32 `BlockInput`（仅供物理输入锁专用线程调用）。
///
/// `BlockInput(FALSE)` 返回 0 且 `GetLastError()==0` 时不能盲目当作成功：必须结合本线程
/// 是否确实持有锁定核验；仅当本线程未持有锁定（目标态已为解除）时才视为成功。
pub(crate) fn call_block_input_on_current_thread(locked: bool) -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe { BlockInput(i32::from(locked)) } != 0 {
        CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.set(locked));
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if !locked && code == ERROR_SUCCESS.0 {
        let was_held = CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.get());
        if !was_held {
            CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.set(false));
            return Ok(());
        }
        return Err(InfraError::SystemControl {
            action: "lock_remote_input",
            reason: "Win32 BlockInput(FALSE) 返回失败且 GetLastError=0，线程仍持有锁定，保留恢复责任重试"
                .to_owned(),
        });
    }
    if code == ERROR_ACCESS_DENIED.0 {
        return Err(InfraError::PermissionDenied {
            action: "lock_remote_input",
            reason: "锁定/解锁远端物理键鼠（BlockInput）需要管理员或系统服务权限".to_owned(),
        });
    }
    Err(InfraError::SystemControl {
        action: "lock_remote_input",
        reason: format!("Win32 BlockInput({locked}) 执行失败（OS 错误码 {code}）"),
    })
}

/// 查询当前进程令牌是否已提权。
pub(crate) fn is_current_process_elevated() -> Result<bool, InfraError> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|err| {
        InfraError::SystemControl {
            action: "token_elevation",
            reason: format!("打开进程令牌失败：{err}"),
        }
    })?;
    let _token_guard = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .map_err(|err| InfraError::SystemControl {
        action: "token_elevation",
        reason: format!("查询进程提权状态失败：{err}"),
    })?;
    if elevation.TokenIsElevated != 0 {
        return Ok(true);
    }
    // LocalSystem 服务令牌无 UAC 分割，TokenIsElevated 恒为 0，
    // 必须按令牌用户 SID（S-1-5-18）识别，否则服务态被误判未提权，
    // supports_ctrl_alt_del=false 且 SendSAS 在执行前就被拒绝。
    Ok(token_user_is_local_system(token))
}

/// 判定令牌用户是否为 LocalSystem（S-1-5-18）。
fn token_user_is_local_system(token: HANDLE) -> bool {
    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 || needed > 64 * 1024 {
        return false;
    }
    let mut buf = vec![0u8; needed as usize];
    if unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .is_err()
    {
        return false;
    }
    // SAFETY: 成功返回后缓冲区头部即 TOKEN_USER，Sid 指向缓冲区内 SID。
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    // SID 结构：Revision(1) SubAuthorityCount(1) IdentifierAuthority(6) SubAuthority[n](4)
    // S-1-5-18 => revision=1, count=1, authority=5, sub[0]=18。
    let sid = user.User.Sid.0.cast::<u8>();
    if sid.is_null() {
        return false;
    }
    let revision = unsafe { *sid };
    let count = unsafe { *sid.add(1) };
    let authority = unsafe { std::slice::from_raw_parts(sid.add(2), 6) };
    if revision != 1 || count != 1 || authority != [0, 0, 0, 0, 0, 5] {
        return false;
    }
    let sub = unsafe { u32::from_le_bytes(*(sid.add(8).cast::<[u8; 4]>())) };
    sub == 18
}

fn enable_shutdown_privilege(action: &'static str) -> Result<(), InfraError> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .map_err(|err| InfraError::PermissionDenied {
        action,
        reason: format!("打开进程令牌失败：{err}"),
    })?;
    let _token_guard = OwnedHandle(token);
    let priv_name = to_wide_null("SeShutdownPrivilege");
    let mut luid = LUID::default();
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(priv_name.as_ptr()), &mut luid) }
        .map_err(|err| InfraError::SystemControl {
            action,
            reason: format!("查询 SeShutdownPrivilege LUID 失败：{err}"),
        })?;
    let mut tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        ..Default::default()
    };
    tp.Privileges[0].Luid = luid;
    tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    unsafe { SetLastError(0) };
    unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }.map_err(|err| {
        InfraError::PermissionDenied {
            action,
            reason: format!("启用 SeShutdownPrivilege 失败：{err}"),
        }
    })?;
    if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        return Err(InfraError::PermissionDenied {
            action,
            reason: "当前令牌未分配 SeShutdownPrivilege，请以管理员或系统服务运行".to_owned(),
        });
    }
    Ok(())
}

pub(super) struct ComInitGuard {
    should_uninit: bool,
}
impl ComInitGuard {
    pub(super) fn init_mta() -> Result<Self, InfraError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("初始化 COM 失败：{hr:?}"),
            })
        }
    }
}
impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub(super) struct OwnedCoTaskMem(pub(super) PWSTR);
impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
        }
    }
}

/// 只读探测当前宿主机是否存在可用或可握手的 IddCx 虚拟显示器驱动。
pub(crate) fn has_virtual_display_driver() -> bool {
    crate::platform::virtual_display_win::has_usable_windows_virtual_display()
}

/// 在当前线程调用 Win32 `SetThreadExecutionState`。
pub(crate) fn set_thread_execution_state(inhibit: bool) -> Result<(), InfraError> {
    let flags = if inhibit {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    if unsafe { SetThreadExecutionState(flags) } == 0 {
        return Err(InfraError::SystemControl {
            action: "windows_sleep_inhibit",
            reason: format!("Win32 SetThreadExecutionState(0x{flags:08X}) 执行失败"),
        });
    }
    Ok(())
}

pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
