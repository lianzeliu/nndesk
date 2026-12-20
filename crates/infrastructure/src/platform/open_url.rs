//! 在系统默认浏览器中安全打开受信任的 HTTPS 外部链接（如驱动官方获取页）。
//!
//! @author kongweiguang

#[cfg(not(windows))]
use std::process::Command;

use crate::error::InfraError;

/// 在系统默认浏览器中安全打开受信任的 HTTPS URL（拒绝非 `https://` 协议与控制字符）。
///
/// 设计取舍：Windows 下直接调用 Win32 `ShellExecuteW("open", ...)` 而非 `cmd /C start`，
/// 避免 GUI 进程闪现黑色 CMD 窗口、杜绝 Shell 元字符解析风险且不阻塞调用线程。
pub fn open_url_in_browser(url: &str) -> Result<(), InfraError> {
    if !url.starts_with("https://") || url.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(InfraError::invalid_input(
            "url",
            "拒绝打开非 HTTPS 或包含控制字符的链接",
        ));
    }

    #[cfg(windows)]
    {
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::PCWSTR,
        };

        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 宽字符串均以 NUL 结尾且在同步调用期间有效；`ShellExecuteW` 返回值 > 32 表示成功。
        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = hinst.0 as usize;
        if code <= 32 {
            return Err(InfraError::SystemControl {
                action: "open_url",
                reason: format!("启动系统浏览器失败（ShellExecuteW 返回码 {code}）"),
            });
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        let status = Command::new("open").arg(url).status();
        #[cfg(all(unix, not(target_os = "macos")))]
        let status = Command::new("xdg-open").arg(url).status();

        let status = status.map_err(|error| InfraError::SystemControl {
            action: "open_url",
            reason: format!("启动系统浏览器失败：{error}"),
        })?;
        if !status.success() {
            return Err(InfraError::SystemControl {
                action: "open_url",
                reason: format!("系统浏览器返回非零退出码：{:?}", status.code()),
            });
        }
        Ok(())
    }
}
