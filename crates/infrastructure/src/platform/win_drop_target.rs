//! 远控拖放文件落点目录探测模块：将远端画布落点归一化坐标映射至宿主机真实屏幕坐标，
//! 并在 Windows 下探测光标下方顶层窗口（桌面 / 资源管理器活动标签页文件夹）以实现“拖到哪放哪”。
//!
//! 设计约束与安全边界：
//! - 严禁返回不存在路径或含 `..` 相对回溯的路径；
//! - COM 查询在独立 STA 作用域内执行，任何异常/超时/非文件系统虚拟目录（如“此电脑”）均安全回退至桌面或默认目录；
//! - 非 Windows 平台统一回退至用户桌面 → 系统下载目录 → 兜底目录，零额外运行时依赖。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use nndesk_application::ports::media::DisplayInfo;

/// 将画布归一化落点 `(display_id, x_norm, y_norm)` 按显示器拓扑换算为宿主机虚拟桌面像素坐标。
///
/// 归一化坐标约定与输入协议一致：`0..=65535` 映射到对应显示器的 `[origin, origin + size - 1]` 闭区间。
pub fn normalized_drop_to_screen_point(
    displays: &[DisplayInfo],
    display_id: u16,
    x_norm: u16,
    y_norm: u16,
) -> Option<(i32, i32)> {
    let target = displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| displays.iter().find(|d| d.is_primary))
        .or_else(|| displays.first())?;
    if target.width == 0 || target.height == 0 {
        return None;
    }
    let max_x = target.width.saturating_sub(1) as f64;
    let max_y = target.height.saturating_sub(1) as f64;
    let rel_x = ((f64::from(x_norm) / 65535.0) * max_x).round() as i32;
    let rel_y = ((f64::from(y_norm) / 65535.0) * max_y).round() as i32;
    Some((
        target.x.saturating_add(rel_x),
        target.y.saturating_add(rel_y),
    ))
}

/// 解析当前操作系统的友好默认文件接收目录：优先用户真实桌面（拖入文件立即可见），
/// 其次系统「下载」目录，最后兜底至调用方提供的 `fallback_dir`。
///
/// Windows `LocalSystem` 服务模式下优先通过 `resolve_active_console_user_known_dirs()` 解析
/// 当前活动控制台用户的真实桌面与下载目录，避免 `dirs::desktop_dir()` 指向 `systemprofile\Desktop`。
pub fn resolve_system_default_drop_dir(fallback_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(user_dirs) = crate::platform::win_session::resolve_active_console_user_known_dirs()
    {
        if let Some(desktop) = user_dirs.desktop
            && desktop.is_dir()
        {
            return desktop;
        }
        if let Some(downloads) = user_dirs.downloads
            && downloads.is_dir()
        {
            return downloads;
        }
    }
    if let Some(desktop) = dirs::desktop_dir()
        && desktop.is_dir()
    {
        return desktop;
    }
    if let Some(downloads) = dirs::download_dir()
        && downloads.is_dir()
    {
        return downloads;
    }
    fallback_dir.to_path_buf()
}

/// 根据宿主机虚拟桌面像素坐标 `(screen_x, screen_y)` 探测拖放落点对应的真实本地文件夹目录。
///
/// - Windows：若落点命中文件资源管理器（`CabinetWClass`），读取其当前活动标签页的真实本地文件夹路径；
///   若命中桌面（`Progman` / `WorkerW`）或其他普通窗口/虚拟目录，则安全回退至桌面/下载/兜底目录；
/// - macOS / Linux：统一返回系统默认接收目录（桌面优先）。
pub fn resolve_drop_target_dir_at_point(
    screen_x: i32,
    screen_y: i32,
    fallback_dir: &Path,
) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(dir) = win_impl::detect_windows_drop_dir(screen_x, screen_y)
            && dir.is_dir()
        {
            return dir;
        }
    }
    #[cfg(not(windows))]
    let _ = (screen_x, screen_y);

    resolve_system_default_drop_dir(fallback_dir)
}

#[cfg(windows)]
mod win_impl {
    use std::path::PathBuf;

    use windows::{
        Win32::{
            Foundation::{HWND, MAX_PATH, POINT},
            System::{
                Com::{
                    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                    CoTaskMemFree, CoUninitialize, IServiceProvider,
                },
                Variant::VARIANT,
            },
            UI::{
                Shell::{
                    IFolderView, IPersistFolder2, IShellBrowser, IShellWindows, IWebBrowserApp,
                    SHGetPathFromIDListW, SID_STopLevelBrowser, ShellWindows,
                },
                WindowsAndMessaging::{
                    FindWindowExW, GA_ROOT, GetAncestor, GetClassNameW, IsWindowVisible,
                    WindowFromPoint,
                },
            },
        },
        core::{Interface, PCWSTR, w},
    };

    /// RAII COM STA 守卫，确保本次探测初始化的 COM 套件在任意返回路径上严格配对反初始化。
    struct ComStaGuard {
        should_uninit: bool,
    }

    impl ComStaGuard {
        fn enter() -> Option<Self> {
            use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
            // SAFETY: 当前函数在独立阻塞工作线程调用，仅在 `CoInitializeEx` 成功时负责配对 `CoUninitialize`。
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if hr.is_ok() {
                Some(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                // 线程已在其他套件初始化，无法按 STA 使用但不应错误调用 `CoUninitialize`。
                None
            } else {
                None
            }
        }
    }

    impl Drop for ComStaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: 仅当构造阶段 `CoInitializeEx` 返回成功时才执行对应 `CoUninitialize`。
                unsafe { CoUninitialize() };
            }
        }
    }

    /// 探测指定屏幕像素坐标下的 Windows 窗口：命中桌面返回真实桌面路径，命中资源管理器返回其当前打开目录。
    pub(super) fn detect_windows_drop_dir(screen_x: i32, screen_y: i32) -> Option<PathBuf> {
        // 服务 `--worker` 线程可能尚未附着活动输入桌面，`WindowFromPoint` 前必须同步桌面句柄。
        let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
        let pt = POINT {
            x: screen_x,
            y: screen_y,
        };
        // SAFETY: `WindowFromPoint` 为纯只读 Win32 命中查询，无生命周期副作用。
        let hit_hwnd = unsafe { WindowFromPoint(pt) };
        if hit_hwnd.0.is_null() {
            return None;
        }
        // SAFETY: `GetAncestor(GA_ROOT)` 为只读顶层窗口查询。
        let root_hwnd = unsafe { GetAncestor(hit_hwnd, GA_ROOT) };
        let target_hwnd = if root_hwnd.0.is_null() {
            hit_hwnd
        } else {
            root_hwnd
        };

        let class_name = read_window_class_name(target_hwnd);
        if class_name.eq_ignore_ascii_case("Progman") || class_name.eq_ignore_ascii_case("WorkerW")
        {
            if let Some(desktop) =
                crate::platform::win_session::resolve_active_console_user_known_dirs()
                    .and_then(|d| d.desktop)
                    .filter(|p| p.is_dir())
            {
                return Some(desktop);
            }
            return dirs::desktop_dir().filter(|p| p.is_dir());
        }
        if class_name.eq_ignore_ascii_case("CabinetWClass") {
            // 在独立全新 OS 线程中执行 STA COM 查询，并通过有界通道超时防卡死，
            // 避免 Tokio 阻塞线程池 MTA 冲突（`RPC_E_CHANGED_MODE`）或 COM 调用无限期挂起。
            let raw_hwnd = target_hwnd.0 as usize;
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let _ = std::thread::Builder::new()
                .name("nndesk-win-drop-sta".to_owned())
                .spawn(move || {
                    let _ =
                        crate::platform::win_session::sync_current_thread_to_active_input_desktop();
                    let _ = tx.send(query_explorer_window_folder(HWND(raw_hwnd as *mut _)));
                })
                .ok()?;
            return rx
                .recv_timeout(std::time::Duration::from_millis(800))
                .ok()
                .flatten();
        }
        None
    }

    /// 读取指定 Win32 窗口句柄的类名（最大 256 宽字符）。
    fn read_window_class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: `buf` 有效且长度以宽字符数传入，`GetClassNameW` 返回写入字符数。
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    }

    /// 在 Windows 11 多标签资源管理器下查找当前可见的活动标签页 `ShellTabWindowClass` 子窗口句柄。
    fn find_active_explorer_tab_hwnd(explorer_hwnd: HWND) -> Option<HWND> {
        let mut child = HWND::default();
        loop {
            // SAFETY: 枚举直接子窗口仅读取句柄，不修改窗口状态。
            let next = unsafe {
                FindWindowExW(
                    Some(explorer_hwnd),
                    Some(child),
                    w!("ShellTabWindowClass"),
                    PCWSTR::null(),
                )
            }
            .ok()?;
            if next.0.is_null() {
                return None;
            }
            // SAFETY: 只读可见性探测。
            if unsafe { IsWindowVisible(next) }.as_bool() {
                return Some(next);
            }
            child = next;
        }
    }

    /// 通过 `IShellWindows` 查询指定资源管理器顶层窗口当前活动标签页对应的本地文件系统目录。
    fn query_explorer_window_folder(explorer_hwnd: HWND) -> Option<PathBuf> {
        let _com = ComStaGuard::enter()?;
        let active_tab = find_active_explorer_tab_hwnd(explorer_hwnd);

        // SAFETY: 已在 STA 套件中初始化，实例化系统 `ShellWindows` COM 集合对象。
        let shell_windows: IShellWindows =
            unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }.ok()?;
        // SAFETY: 只读查询集合长度。
        let count = unsafe { shell_windows.Count() }.ok()?;
        let mut fallback_same_window: Option<PathBuf> = None;

        for idx in 0..count {
            let index_var = VARIANT::from(idx);
            // SAFETY: 索引处于 `0..count` 合法区间。
            let Ok(disp) = (unsafe { shell_windows.Item(&index_var) }) else {
                continue;
            };
            let Ok(browser) = disp.cast::<IWebBrowserApp>() else {
                continue;
            };
            // SAFETY: 读取关联顶层 `HWND`。
            let Ok(raw_hwnd) = (unsafe { browser.HWND() }) else {
                continue;
            };
            if raw_hwnd.0 != explorer_hwnd.0 as isize {
                continue;
            }

            let Ok(service_provider) = browser.cast::<IServiceProvider>() else {
                continue;
            };
            // SAFETY: 通过标准 `SID_STopLevelBrowser` 查询当前标签页对应的 `IShellBrowser`。
            let Ok(shell_browser) =
                (unsafe { service_provider.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) })
            else {
                continue;
            };

            let tab_matches = match active_tab {
                Some(active_tab_hwnd) => {
                    // SAFETY: 读取标签页关联句柄并与当前可见的 `ShellTabWindowClass` 对比。
                    unsafe { shell_browser.GetWindow() }
                        .map(|h| h == active_tab_hwnd)
                        .unwrap_or(false)
                }
                None => true,
            };

            let Some(path) = extract_shell_browser_fs_path(&shell_browser) else {
                continue;
            };
            if tab_matches {
                return Some(path);
            }
            if active_tab.is_none() && fallback_same_window.is_none() {
                fallback_same_window = Some(path);
            }
        }
        fallback_same_window
    }

    /// 从 `IShellBrowser` 当前活动视图提取本地文件系统目录路径，虚拟目录（如“此电脑”）返回 `None`。
    fn extract_shell_browser_fs_path(shell_browser: &IShellBrowser) -> Option<PathBuf> {
        // SAFETY: 查询活动 `IShellView` 并向下转换为 `IFolderView` 与 `IPersistFolder2`。
        let shell_view = unsafe { shell_browser.QueryActiveShellView() }.ok()?;
        let folder_view: IFolderView = shell_view.cast().ok()?;
        let persist_folder: IPersistFolder2 = unsafe { folder_view.GetFolder() }.ok()?;
        let pidl = unsafe { persist_folder.GetCurFolder() }.ok()?;
        if pidl.is_null() {
            return None;
        }
        let mut path_buf = [0u16; MAX_PATH as usize];
        // SAFETY: `pidl` 由 `GetCurFolder` 分配并在下方立即通过 `CoTaskMemFree` 释放。
        let ok = unsafe { SHGetPathFromIDListW(pidl, &mut path_buf) }.as_bool();
        unsafe { CoTaskMemFree(Some(pidl.cast())) };
        if !ok {
            return None;
        }
        let nul_pos = path_buf
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(path_buf.len());
        let path_str = String::from_utf16_lossy(&path_buf[..nul_pos]);
        let trimmed = path_str.trim();
        if trimmed.is_empty() {
            return None;
        }
        let path = PathBuf::from(trimmed);
        path.is_dir().then_some(path)
    }
}
