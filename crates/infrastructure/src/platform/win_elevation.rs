//! Windows 真实管理员权级判定与 Explorer 桌面外壳 COM 代理启动。
//!
//! 根因说明：
//! - Windows 下受限降权/SAFER 令牌（例如高权限进程经 `runas /trustlevel:0x20000` 或
//!   `CreateRestrictedToken` 派生）会保留 `TokenIsElevated == 1`（`TokenElevationTypeFull`），
//!   但 `BUILTIN\Administrators (S-1-5-32-544)` 已被置为 `SE_GROUP_USE_FOR_DENY_ONLY`；
//! - 此时若仅靠 `TokenElevation` 判权会误判为管理员，且直接调用 `ShellExecute("runas")` /
//!   `ProcessStartInfo(Verb = "runas")` 时 Windows 会误以为调用方已提权而跳过 UAC，
//!   导致安装器或运维子进程以无管理员权限失败退出；
//! - 经由 Explorer 桌面的 `IShellWindows` -> `IShellBrowser` -> `IShellView` ->
//!   `IShellFolderViewDual` -> `IShellDispatch2::ShellExecute` 代理启动，可切回桌面外壳
//!   干净的 `TokenElevationTypeLimited / TokenIsElevated = 0` 令牌，使后续 `runas` 正常弹 UAC，
//!   并让升级/切换后重启的 GUI 保持普通用户权限以避免 UIPI 破坏拖放。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::path::{Path, PathBuf};

#[cfg(windows)]
use crate::error::InfraError;

/// Windows 当前进程令牌的真实管理员权级分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowsProcessElevationState {
    /// 当前令牌实际是 `BUILTIN\Administrators` 的有效启用成员（涵盖提权管理员、`LocalSystem` 与关闭 UAC 的管理员）。
    RealAdmin,
    /// 标准普通用户或正常 UAC 拆分后的受限令牌（`TokenIsElevated = 0`，非有效管理员）。
    StandardUnelevated,
    /// 假提权受限令牌：`TokenIsElevated = 1`，但 `BUILTIN\Administrators` 被禁用或移除，
    /// 直接调用 `runas` 会被系统误判为已提权而跳过 UAC。
    RestrictedElevatedToken,
}

/// 纯函数：根据 `TokenIsElevated` 与 `CheckTokenMembership(Administrators)` 分类当前进程真实权级。
///
/// 优先信任真实管理员组成员身份，避免关闭 UAC 或特殊系统令牌被误判；仅在非管理员成员且
/// `TokenIsElevated = 1` 时识别为必须绕开直接 `runas` 的受限降权令牌。
pub fn classify_windows_elevation(
    token_is_elevated: bool,
    is_admin_member: bool,
) -> WindowsProcessElevationState {
    if is_admin_member {
        WindowsProcessElevationState::RealAdmin
    } else if token_is_elevated {
        WindowsProcessElevationState::RestrictedElevatedToken
    } else {
        WindowsProcessElevationState::StandardUnelevated
    }
}

/// 查询当前 Windows 进程的真实管理员权级状态（同时核验 `TokenElevation` 与 `BUILTIN\Administrators` 成员关系）。
#[cfg(windows)]
pub fn current_process_elevation_state() -> Result<WindowsProcessElevationState, InfraError> {
    win_impl::current_process_elevation_state()
}

/// 查询当前 Windows 进程是否实际具备有效管理员权限（`BUILTIN\Administrators` 启用成员）。
#[cfg(windows)]
pub fn is_current_process_real_admin() -> Result<bool, InfraError> {
    Ok(current_process_elevation_state()? == WindowsProcessElevationState::RealAdmin)
}

/// 解析 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` 绝对路径，避免受工作目录同名文件劫持。
#[cfg(windows)]
pub fn resolve_windows_powershell_exe() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

/// 将 PowerShell 脚本按 UTF-16LE + 标准 Base64 编码，供 `-EncodedCommand` 免引号/免环境变量传递。
#[cfg(windows)]
pub fn encode_powershell_encoded_command(script: &str) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64_STANDARD.encode(bytes)
}

/// 构造“等待旧 PID 退出后再以原目录启动新实例”的 PowerShell `-EncodedCommand` 载荷。
///
/// 设计取舍：可执行路径经 UTF-8 Base64 内嵌于脚本内部，免去环境变量依赖与任何引号/弯引号/`$` 转义问题，
/// 便于直接经 Explorer 桌面外壳 `IShellDispatch2::ShellExecute` 传递以恢复干净普通用户令牌。
#[cfg(windows)]
pub fn build_windows_relaunch_ps_encoded_command(exe_path: &Path, old_pid: u32) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

    let exe_b64 = BASE64_STANDARD.encode(exe_path.to_string_lossy().as_bytes());
    let ps_script = format!(
        "$exe = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{exe_b64}')); Wait-Process -Id {old_pid} -Timeout 12 -ErrorAction SilentlyContinue; $wd = Split-Path -Parent $exe; Start-Process -FilePath $exe -WorkingDirectory $wd"
    );
    encode_powershell_encoded_command(&ps_script)
}

/// 通过 `explorer.exe` 桌面外壳 COM（`IShellDispatch2::ShellExecute`）代理启动外部进程。
///
/// 设计取舍：在独立短生命周期 STA 线程中初始化与释放 COM，彻底避免与 GPUI UI 线程或
/// Tokio 阻塞线程池既有 MTA/STA 公寓模式冲突（`RPC_E_CHANGED_MODE`）。
#[cfg(windows)]
pub fn launch_via_explorer_shell(
    file: &Path,
    args: &str,
    working_dir: Option<&Path>,
    verb: &str,
    show_cmd: i32,
) -> Result<(), InfraError> {
    let file = file.to_path_buf();
    let args = args.to_owned();
    let working_dir = working_dir.map(Path::to_path_buf);
    let verb = verb.to_owned();

    std::thread::Builder::new()
        .name("nndesk-explorer-shell-launch".to_owned())
        .spawn(move || {
            win_impl::launch_via_explorer_shell_sta(
                &file,
                &args,
                working_dir.as_deref(),
                &verb,
                show_cmd,
            )
        })
        .map_err(|err| InfraError::SystemControl {
            action: "launch_via_explorer_shell",
            reason: format!("创建 Explorer COM 代理线程失败：{err}"),
        })?
        .join()
        .map_err(|_| InfraError::SystemControl {
            action: "launch_via_explorer_shell",
            reason: "Explorer COM 代理线程异常中止".to_owned(),
        })?
}

#[cfg(windows)]
mod win_impl {
    use std::{ffi::c_void, mem::size_of, path::Path};

    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            Security::{
                AllocateAndInitializeSid, CheckTokenMembership, FreeSid, GetTokenInformation, PSID,
                SECURITY_NT_AUTHORITY, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
            },
            System::{
                Com::{
                    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
                    CoInitializeEx, CoUninitialize, IDispatch, IServiceProvider,
                },
                SystemServices::{DOMAIN_ALIAS_RID_ADMINS, SECURITY_BUILTIN_DOMAIN_RID},
                Threading::{GetCurrentProcess, OpenProcessToken},
                Variant::VARIANT,
            },
            UI::Shell::{
                IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellView, IShellWindows,
                SID_STopLevelBrowser, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
                ShellWindows,
            },
        },
        core::{BOOL, BSTR, Interface},
    };

    use super::{WindowsProcessElevationState, classify_windows_elevation};
    use crate::error::InfraError;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 句柄由 `OpenProcessToken` 获取且仅由本守卫关闭一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct OwnedSid(PSID);

    impl Drop for OwnedSid {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: SID 由 `AllocateAndInitializeSid` 分配且仅由本守卫释放一次。
                unsafe {
                    let _ = FreeSid(self.0);
                }
            }
        }
    }

    struct ComApartmentGuard {
        should_uninitialize: bool,
    }

    impl Drop for ComApartmentGuard {
        fn drop(&mut self) {
            if self.should_uninitialize {
                // SAFETY: 仅在同线程 `CoInitializeEx` 成功后配对调用 `CoUninitialize`。
                unsafe { CoUninitialize() };
            }
        }
    }

    /// 探查当前进程令牌 `TokenElevation` 与 `BUILTIN\Administrators` 启用组成员关系。
    pub(super) fn current_process_elevation_state()
    -> Result<WindowsProcessElevationState, InfraError> {
        let mut token = HANDLE::default();
        // SAFETY: 打开当前进程查询令牌，成功后交由 `OwnedHandle` 托管关闭。
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(
            |err| InfraError::SystemControl {
                action: "token_elevation",
                reason: format!("打开进程令牌失败：{err}"),
            },
        )?;
        let _token_guard = OwnedHandle(token);

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        // SAFETY: `elevation` 大小与 `TokenElevation` 输出结构完全匹配且缓冲有效。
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

        let mut admin_sid = PSID::default();
        // SAFETY: 构造 `S-1-5-32-544`（`BUILTIN\Administrators`）SID，成功后由 `OwnedSid` 释放。
        unsafe {
            AllocateAndInitializeSid(
                &SECURITY_NT_AUTHORITY,
                2,
                SECURITY_BUILTIN_DOMAIN_RID as u32,
                DOMAIN_ALIAS_RID_ADMINS as u32,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut admin_sid,
            )
        }
        .map_err(|err| InfraError::SystemControl {
            action: "token_elevation",
            reason: format!("构造管理员组 SID 失败：{err}"),
        })?;
        let _sid_guard = OwnedSid(admin_sid);

        let mut is_member = BOOL(0);
        // SAFETY: 传 `None` 检查当前进程令牌有效成员身份（`DENY_ONLY` 组返回 FALSE）。
        unsafe { CheckTokenMembership(None, admin_sid, &mut is_member) }.map_err(|err| {
            InfraError::SystemControl {
                action: "token_elevation",
                reason: format!("核验管理员组成员身份失败：{err}"),
            }
        })?;

        Ok(classify_windows_elevation(
            elevation.TokenIsElevated != 0,
            is_member.as_bool(),
        ))
    }

    /// 在已隔离的 STA 线程内经由 `IShellWindows` 定位桌面外壳并以 `IShellDispatch2::ShellExecute` 发起启动。
    pub(super) fn launch_via_explorer_shell_sta(
        file: &Path,
        args: &str,
        working_dir: Option<&Path>,
        verb: &str,
        show_cmd: i32,
    ) -> Result<(), InfraError> {
        let map_com_err = |stage: &str, err: windows::core::Error| InfraError::SystemControl {
            action: "launch_via_explorer_shell",
            reason: format!("{stage}失败：{err}"),
        };

        // SAFETY: 本函数仅在新建专用 STA 线程中调用；若成功初始化则由守卫析构时配对反初始化。
        let init_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if init_hr.is_err() {
            return Err(map_com_err("初始化 COM STA", init_hr.into()));
        }
        let _com_guard = ComApartmentGuard {
            should_uninitialize: true,
        };

        // SAFETY: 依次沿桌面外壳标准 COM 接口链拿到 `explorer.exe` 的 `IShellDispatch2`。
        let shell_windows: IShellWindows =
            unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER) }
                .map_err(|err| map_com_err("连接 IShellWindows", err))?;

        let mut hwnd = 0i32;
        let empty_loc = VARIANT::default();
        let empty_root = VARIANT::default();
        let desktop: IDispatch = unsafe {
            shell_windows.FindWindowSW(
                &empty_loc,
                &empty_root,
                SWC_DESKTOP,
                &mut hwnd,
                SWFO_NEEDDISPATCH,
            )
        }
        .map_err(|err| map_com_err("查找桌面外壳窗口", err))?;

        let service_provider: IServiceProvider = desktop
            .cast()
            .map_err(|err| map_com_err("转换 IServiceProvider", err))?;
        let browser: IShellBrowser =
            unsafe { service_provider.QueryService(&SID_STopLevelBrowser) }
                .map_err(|err| map_com_err("查询 IShellBrowser", err))?;
        let view: IShellView = unsafe { browser.QueryActiveShellView() }
            .map_err(|err| map_com_err("查询活动 IShellView", err))?;
        let view_disp: IDispatch = unsafe { view.GetItemObject(SVGIO_BACKGROUND) }
            .map_err(|err| map_com_err("获取桌面视图对象", err))?;
        let folder_view: IShellFolderViewDual = view_disp
            .cast()
            .map_err(|err| map_com_err("转换 IShellFolderViewDual", err))?;
        let app_disp: IDispatch = unsafe { folder_view.Application() }
            .map_err(|err| map_com_err("获取外壳 Application 对象", err))?;
        let shell_dispatch: IShellDispatch2 = app_disp
            .cast()
            .map_err(|err| map_com_err("转换 IShellDispatch2", err))?;

        let file_bstr = BSTR::from(&*file.to_string_lossy());
        let args_var = VARIANT::from(BSTR::from(args));
        let dir_var = match working_dir {
            Some(dir) => VARIANT::from(BSTR::from(&*dir.to_string_lossy())),
            None => VARIANT::default(),
        };
        let verb_var = if verb.is_empty() {
            VARIANT::default()
        } else {
            VARIANT::from(BSTR::from(verb))
        };
        let show_var = VARIANT::from(show_cmd);

        // SAFETY: 所有 `BSTR` / `VARIANT` 参数在同步跨进程 COM 调用期间保持存活。
        unsafe {
            shell_dispatch.ShellExecute(&file_bstr, &args_var, &dir_var, &verb_var, &show_var)
        }
        .map_err(|err| map_com_err("调用 IShellDispatch2::ShellExecute", err))
    }
}
