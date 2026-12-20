//! Windows Inno Setup 安装器运行互斥体：桌面端运行期间持有全局命名内核互斥体，
//! 使手动双击安装/卸载器能准确感知运行中的实例（与 `resources/windows/nndesk.iss`
//! 的 `AppMutex` 严格一致）。
//!
//! @author kongweiguang

/// NNDesk Windows Inno Setup `AppMutex` 命名互斥体（与 `resources/windows/nndesk.iss` 严格一致）。
/// 使用 `Global\` 命名空间确保跨会话与 UAC 提权态安装/卸载器均可准确感知运行中的 `nnDesk.exe`。
pub const WINDOWS_INNO_APP_MUTEX: &str = r"Global\nnDesk_Running_Mutex";

/// Windows 安装器运行互斥体 RAII 守卫：在桌面端运行（含常驻托盘）期间持有全局命名内核互斥体，
/// 进程优雅退出时关闭句柄，确保手动双击安装/卸载器准确感知运行中实例。
pub struct WindowsAppMutexGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for WindowsAppMutexGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: 句柄由 `CreateMutexW` 创建且由本守卫独占，在 Drop 时精确关闭一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

/// 持有与 `resources/windows/nndesk.iss` 中 `AppMutex` 严格一致的全局命名互斥体（非 Windows 返回 `None`）。
pub fn acquire_windows_installer_app_mutex() -> Option<WindowsAppMutexGuard> {
    #[cfg(windows)]
    {
        acquire_windows_named_mutex(WINDOWS_INNO_APP_MUTEX)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 创建指定名称的 Windows 命名互斥体并返回 RAII 守卫。
#[cfg(windows)]
fn acquire_windows_named_mutex(mutex_name: &str) -> Option<WindowsAppMutexGuard> {
    use windows::{Win32::System::Threading::CreateMutexW, core::PCWSTR};

    let wide: Vec<u16> = mutex_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` 为 NUL 结尾只读 UTF-16 字符串，不请求初始所有权仅用于存活标记。
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.ok()?;
    (!handle.is_invalid()).then_some(WindowsAppMutexGuard { handle })
}
