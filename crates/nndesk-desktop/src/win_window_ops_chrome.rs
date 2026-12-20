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
            strip_banner_window_border(hwnd);
            clear_banner_window_region(hwnd);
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

/// 去掉被控悬浮窗的方形边框线：透明已生效后，Win11 DWM 仍给窗口画
/// 1px 边框与阴影（GPUI PopUp 窗口样式为 0 即 WS_OVERLAPPED），收起/展开
/// 都能看到方框描边。剥掉边框类样式位，并用 DWM 属性关掉边框色与
/// 非客户区渲染（连带阴影），只留圆点/胶囊本身。幂等：每秒 tick 重复
/// 调用时样式无变化则不触发 FRAMECHANGED，避免重绘闪烁。
#[cfg(windows)]
fn strip_banner_window_border(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::{
        Graphics::Dwm::{
            DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_NCRENDERING_POLICY,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute,
        },
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW, SetWindowPos, WS_BORDER, WS_CAPTION,
            WS_DLGFRAME, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_WINDOWEDGE, WS_THICKFRAME,
        },
    };

    // SAFETY: hwnd 已由调用方核验存活且归属当前进程；样式读写与 DWM
    // 属性设置均为该窗口自身的装饰配置，不影响客户区绘制与命中。
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let border_bits = WS_BORDER | WS_DLGFRAME | WS_THICKFRAME | WS_CAPTION;
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let ex_border_bits = WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE;
        let mut changed = false;
        if style & border_bits != 0 {
            SetWindowLongW(hwnd, GWL_STYLE, (style & !border_bits) as i32);
            changed = true;
        }
        if ex_style & ex_border_bits != 0 {
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex_style & !ex_border_bits) as i32);
            changed = true;
        }
        if changed {
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        // Win11 边框色设为无色；旧系统不支持该属性时返回错误，忽略即可。
        let border_color = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            (&raw const border_color).cast(),
            std::mem::size_of_val(&border_color) as u32,
        );
        // 关非客户区渲染：DWM 不再画边框与投影，只剩客户区自绘内容。
        let nc_policy = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY as u32,
            (&raw const nc_policy).cast(),
            std::mem::size_of_val(&nc_policy) as u32,
        );
        // 不让 DWM 给窗口套圆角裁剪，胶囊圆角由 GPUI 自绘抗锯齿。
        let corner = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const corner).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

/// 清除被控悬浮窗上可能残留的窗口区域裁剪，改走真透明渲染。
/// 区域裁剪无抗锯齿：圆点不够圆、展开胶囊边缘锯齿，且展开/缩回时
/// 按过渡中的客户区尺寸设区域会把缩回后的圆点裁掉大半（只剩三分之一）。
/// 真透明已由绕开 Root 主题底 + `WindowBackgroundAppearance::Transparent`
/// 保证（DirectComposition 预乘 alpha、清屏 alpha=0），GPUI 自绘圆角
/// 自带抗锯齿，无需区域兜底；此处仅清掉旧版本可能留下的区域。
#[cfg(windows)]
fn clear_banner_window_region(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{GetWindowRgnBox, SetWindowRgn},
    };

    let mut existing = RECT::default();
    // SAFETY: hwnd 已由调用方核验；existing 为本地 RECT，只读区域包围盒。
    // 无区域时 GetWindowRgnBox 返回 ERROR(0)，此时无需清除，避免每秒重绘。
    if unsafe { GetWindowRgnBox(hwnd, &mut existing) } != 0 {
        // SAFETY: 传空区域句柄即移除窗口区域，系统负责释放旧区域。
        unsafe {
            SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
        }
    }
}

/// 取被控悬浮窗的原生句柄，供收起态小圆点拖动同步移窗；
/// 非 Windows 返回 `None`（系统移动接管，无需手动移窗）。
/// 缩放不在此缓存：窗口创建时记下的 scale 在跨屏拖动、系统缩放变更或
/// 远控改分辨率后即过期，移窗时按当前 DPI 现查（见下）。
pub fn controlled_banner_hwnd(window: &gpui_kit::Window) -> Option<isize> {
    #[cfg(windows)]
    {
        resolve_verified_gpui_hwnd(window).map(|hwnd| hwnd as isize)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

/// 把目标客户区逻辑原点/尺寸换算为 `SetWindowPos` 的窗口矩形物理参数：
/// GPUI `bounds().origin` 与视图尺寸都是客户区坐标（`WM_MOVE` 的 lparam
/// 即客户区左上角），而 `SetWindowPos` 的 x/y/cx/cy 是含非客户区边框的
/// 窗口矩形。GPUI PopUp 样式为 0（`WS_OVERLAPPED`），其
/// `WM_NCCALCSIZE` 处理只把客户区顶边拉回窗口顶边，左右/底边框内缩
/// 仍在；直接把客户区坐标喂给 `SetWindowPos` 会让客户区整体右移一个
/// 左边框内缩量，且展开/缩回都以当前（已偏移的）客户区原点为基准，
/// 每往返一次再漂移一个内缩量——锚点数学再对也依旧偏移。
/// 故窗口原点须减去实测内缩、窗口尺寸须加上实测边框总宽高，
/// 使客户区精确落在目标位置/尺寸。`size` 为 `None` 时尺寸返回 0
/// （配合 `SWP_NOSIZE` 只移动）。
#[cfg(any(windows, test))]
pub(crate) fn banner_window_rect_params(
    x: f32,
    y: f32,
    size: Option<(f32, f32)>,
    scale: f32,
    inset: (i32, i32),
    border: (i32, i32),
) -> (i32, i32, i32, i32) {
    let window_x = (x * scale).round() as i32 - inset.0;
    let window_y = (y * scale).round() as i32 - inset.1;
    let (window_cx, window_cy) = match size {
        Some((w, h)) => (
            (w * scale).round() as i32 + border.0,
            (h * scale).round() as i32 + border.1,
        ),
        None => (0, 0),
    };
    (window_x, window_y, window_cx, window_cy)
}

#[cfg(test)]
#[path = "../tests/suites/banner_bounds.rs"]
mod banner_bounds_tests;

/// 按客户区逻辑坐标同步移动被控悬浮窗，`size` 为 `Some` 时同一次
/// `SetWindowPos` 原子改位置+尺寸（展开/缩回锚定圆点中心，避免先移
/// 后缩的中间帧跳动）；`None` 时只移动（收起态小圆点拖动，窗口紧跟
/// 光标不脱手）。Windows 的 `start_window_move` 为空操作，原生 Drag
/// 命中区又会吞点击，故圆点自建判定后经此同步移窗。句柄每次复核；
/// DPI 与非客户区内缩/边框每次现查现测，不用创建时缓存值（跨屏、
/// 缩放变更、去边框样式生效后缓存都会过期并造成偏移）。
pub fn set_controlled_banner_bounds_hwnd(hwnd: isize, x: f32, y: f32, size: Option<(f32, f32)>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{POINT, RECT},
            Graphics::Gdi::ClientToScreen,
            UI::{
                HiDpi::GetDpiForWindow,
                WindowsAndMessaging::{
                    GetClientRect, GetWindowRect, GetWindowThreadProcessId, IsWindow,
                    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
                },
            },
        };

        if hwnd == 0 {
            return;
        }
        let hwnd = hwnd as windows_sys::Win32::Foundation::HWND;
        // SAFETY: 先复核句柄存活且归属当前进程，再只读查询当前 DPI 与
        // 窗口/客户区矩形，最后仅移动位置（及可选尺寸）不改层级/激活态。
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                return;
            }
            // 当前 DPI 现查：创建时缓存的 scale 跨屏/缩放变更后过期，
            // 用旧 scale 换算会让落点按距原点距离成比例偏移。
            let dpi = GetDpiForWindow(hwnd);
            let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
            // 实测非客户区几何：客户区原点相对窗口原点的内缩与边框
            // 总宽高。查询失败时按无边框处理（退回旧行为，不阻断移窗）。
            let mut window_rect = RECT::default();
            let mut client_rect = RECT::default();
            let mut client_origin = POINT::default();
            let (inset, border) = if GetWindowRect(hwnd, &mut window_rect) != 0
                && GetClientRect(hwnd, &mut client_rect) != 0
                && ClientToScreen(hwnd, &mut client_origin) != 0
            {
                (
                    (
                        client_origin.x - window_rect.left,
                        client_origin.y - window_rect.top,
                    ),
                    (
                        ((window_rect.right - window_rect.left)
                            - (client_rect.right - client_rect.left))
                            .max(0),
                        ((window_rect.bottom - window_rect.top)
                            - (client_rect.bottom - client_rect.top))
                            .max(0),
                    ),
                )
            } else {
                ((0, 0), (0, 0))
            };
            let (window_x, window_y, window_cx, window_cy) =
                banner_window_rect_params(x, y, size, scale, inset, border);
            let flags = if size.is_some() {
                SWP_NOZORDER | SWP_NOACTIVATE
            } else {
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
            };
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                window_x,
                window_y,
                window_cx,
                window_cy,
                flags,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, x, y, size);
    }
}
