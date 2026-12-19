//! 主控制台托盘显隐与「本机被控中」防采集悬浮胶囊窗的原生窗口属性辅助（`win_window_ops` 子模块）。
//!
//! @author kongweiguang

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// 会话窗口与调用方同属 GPUI 主线程，必须同步还原后再激活，不能排队异步显示。
pub(crate) fn focus_session(window: &mut gpui_kit::Window) {
    #[cfg(windows)]
    if let Some(hwnd) = resolve_verified_gpui_hwnd(window) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, ShowWindow};
        focus_in_order(
            unsafe { IsIconic(hwnd) != 0 },
            || unsafe {
                ShowWindow(hwnd, SW_RESTORE);
            },
            || window.activate_window(),
        );
        return;
    }
    window.activate_window();
}

/// 仅最小化时恢复，避免普通聚焦破坏已最大化的布局。
#[cfg(windows)]
fn focus_in_order(iconic: bool, restore: impl FnOnce(), activate: impl FnOnce()) {
    if iconic {
        restore();
    }
    activate();
}

#[cfg(all(test, windows))]
#[path = "../tests/suites/focus_session.rs"]
mod focus_tests;

/// 从 GPUI `Window` 提取并核验归属当前进程的 Win32 `HWND`（无效或跨进程句柄一律返回 `None`）。
#[cfg(windows)]
fn resolve_verified_gpui_hwnd(
    window: &gpui_kit::Window,
) -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    let raw = win32.hwnd.get();
    if raw == 0 {
        return None;
    }
    let hwnd = raw as windows_sys::Win32::Foundation::HWND;

    // SAFETY: `IsWindow` 与 `GetWindowThreadProcessId` 均为无副作用只读校验，确认句柄存活且归属当前进程。
    unsafe {
        if IsWindow(hwnd) == 0 {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != std::process::id() {
            return None;
        }
    }
    Some(hwnd)
}

/// 将主控制台窗口隐藏到系统托盘（Windows 下异步执行 `SW_HIDE` 从任务栏移除但保持进程与被控服务常驻）；
/// 非 Windows 或句柄不可用时返回 `false`，由调用方回退至常规最小化。
pub fn hide_console_window_to_tray(window: &gpui_kit::Window) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindowAsync};

        let Some(hwnd) = resolve_verified_gpui_hwnd(window) else {
            return false;
        };
        // SAFETY: `hwnd` 已核验存活且归属当前进程；使用 `ShowWindowAsync` 避免在 `WM_CLOSE` 回调栈内同步重入 `WndProc`。
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
        true
    }
    #[cfg(target_os = "macos")]
    {
        crate::mac_window_ops::hide_console_window(window)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
        false
    }
}

/// 将已隐藏至托盘或最小化的主控制台窗口恢复可见（保持隐藏前的最大化/常规尺寸状态），供托盘点击与单实例唤醒复用；
/// 返回 `true` 表示本次确实触发了异步恢复显示（调用方可据此补做一次延后前置激活，避免 `SW_SHOW` 尚未生效前调用 `SetForegroundWindow` 落空）。
pub fn restore_console_window_from_tray(window: &gpui_kit::Window) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOW, ShowWindowAsync,
        };

        let Some(hwnd) = resolve_verified_gpui_hwnd(window) else {
            return false;
        };
        // SAFETY: `hwnd` 已核验存活且归属当前进程；仅在最小化或隐藏态投递异步显示消息，避免将最大化窗口误还原为小窗。
        unsafe {
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                return true;
            }
            if IsWindowVisible(hwnd) == 0 {
                let _ = ShowWindowAsync(hwnd, SW_SHOW);
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        crate::mac_window_ops::restore_console_window(window)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
        false
    }
}

/// 将桌面「本机被控中」悬浮胶囊窗配置为全局无激活置顶并启用防录屏采集隔离
/// （Windows: `HWND_TOPMOST` + `WDA_EXCLUDEFROMCAPTURE`；macOS: `NSFloatingWindowLevel` + `NSWindowSharingNone`），
/// 确保被控端屏幕采集绝不会把本地安全提示条录制回传给远控端造成镜中镜干扰。
pub fn configure_host_controlled_banner_window(window: &gpui_kit::Window) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowDisplayAffinity,
            SetWindowPos, WDA_EXCLUDEFROMCAPTURE,
        };

        let Some(hwnd) = resolve_verified_gpui_hwnd(window) else {
            return;
        };

        // SAFETY: `hwnd` 已核验存活且归属当前进程，随后设置置顶层级与防录屏捕获亲和性。
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
                tracing::warn!("为被控悬浮胶囊窗设置 WDA_EXCLUDEFROMCAPTURE 防录屏标志失败");
            }
            apply_banner_window_region(hwnd);
        }
    }
    #[cfg(target_os = "macos")]
    {
        crate::mac_window_ops::configure_controlled_banner(window);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
    }
}

/// 按当前客户区尺寸给被控悬浮窗设窗口区域裁剪：收起态只留中央圆点椭圆，
/// 展开态只留全圆角胶囊。区域外像素不绘制也不命中，透明失效时也不会露出
/// 白方块/白方角，缩放后的重绘残留（右侧溢出）同样被裁掉。
/// 坐标用物理像素客户区尺寸，天然适配 DPI；尺寸切换后由同步命令再次调用。
#[cfg(windows)]
fn apply_banner_window_region(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{CreateEllipticRgn, CreateRoundRectRgn, DeleteObject},
        UI::WindowsAndMessaging::{GetWindowRgnBox, SetWindowRgn},
    };

    let mut rect = RECT::default();
    // SAFETY: hwnd 已由调用方核验；GetClientRect 只写本地 RECT。
    if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rect) } == 0 {
        return;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return;
    }
    // 收起态窗为正方形（28 逻辑像素、圆点 12），展开态为宽胶囊（388×44）。
    let collapsed = width <= height * 2;
    let (left, top, right, bottom) = if collapsed {
        // 圆点直径占窗边长 12/28，居中椭圆与绘制圆点对齐。
        let diameter = (width.min(height) * 12 / 28).max(4);
        let left = (width - diameter) / 2;
        let top = (height - diameter) / 2;
        (left, top, left + diameter, top + diameter)
    } else {
        (0, 0, width + 1, height + 1)
    };
    // 区域未变化时跳过，避免每秒重设触发重绘闪烁。
    let mut existing = RECT::default();
    // SAFETY: existing 为本地 RECT，GetWindowRgnBox 只读当前区域包围盒。
    if unsafe { GetWindowRgnBox(hwnd, &mut existing) } != 0
        && existing.left == left
        && existing.top == top
        && existing.right == right
        && existing.bottom == bottom
    {
        return;
    }
    // SAFETY: 区域句柄创建后所有权移交 SetWindowRgn，成功后系统负责释放；
    // 失败时手动 DeleteObject 避免 GDI 句柄泄漏。
    unsafe {
        let region = if collapsed {
            CreateEllipticRgn(left, top, right, bottom)
        } else {
            // 全圆角胶囊：圆角直径取窗高，与 rounded_full 绘制一致。
            CreateRoundRectRgn(left, top, right, bottom, height, height)
        };
        if region.is_null() {
            return;
        }
        if SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
        }
    }
}
