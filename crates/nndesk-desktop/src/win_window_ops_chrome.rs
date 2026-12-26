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
pub fn configure_host_controlled_banner_window(window: &gpui_kit::Window, expanded: bool) {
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
            normalize_banner_client_geometry(window, hwnd);
            set_banner_window_region(hwnd, expanded);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = expanded;
        crate::mac_window_ops::configure_controlled_banner(window);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (window, expanded);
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
            WS_CHILD, WS_DLGFRAME, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_WINDOWEDGE,
            WS_POPUP, WS_THICKFRAME,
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
        // GPUI PopUp 在 Windows 上实际是 WS_OVERLAPPED(0)：不可见缩放边框会让
        // 客户区高度/原点与 GPUI 按半边框推算的 bounds 不一致，表现为圆点偏上、
        // 展开后中心下移、胶囊顶部被区域裁掉。改 WS_POPUP 后客户区即窗口区，
        // 几何归一化（见下）才能把客户区精确钉到 360×36。
        let popup_style = (style & !border_bits & !WS_CHILD) | WS_POPUP;
        if popup_style != style {
            SetWindowLongW(hwnd, GWL_STYLE, popup_style as i32);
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

/// 计算把客户区钉到目标原点/尺寸所需的窗口矩形参数（物理像素）：
/// 目标已满足返回 `None`。窗口矩形与客户区的差（非客户区边框）原样保留，
/// 只修正 GPUI 半边框推算与实际客户区不一致造成的偏移/高度差。
#[cfg(any(windows, test))]
pub(crate) fn banner_client_geometry_params(
    desired_origin: (i32, i32),
    desired_size: (i32, i32),
    window_rect: (i32, i32, i32, i32),
    client_size: (i32, i32),
    client_origin: (i32, i32),
) -> Option<(i32, i32, i32, i32)> {
    if client_origin == desired_origin && client_size == desired_size {
        return None;
    }
    let inset = (
        client_origin.0 - window_rect.0,
        client_origin.1 - window_rect.1,
    );
    let frame = (
        (window_rect.2 - window_rect.0) - client_size.0,
        (window_rect.3 - window_rect.1) - client_size.1,
    );
    Some((
        desired_origin.0 - inset.0,
        desired_origin.1 - inset.1,
        desired_size.0 + frame.0,
        desired_size.1 + frame.1,
    ))
}

/// 把客户区原点钳制在虚拟屏幕内且整窗可见，避免胶囊贴顶时顶部被裁；
/// 虚拟屏比窗口还小时退化为贴左上角。
#[cfg(any(windows, test))]
pub(crate) fn clamp_banner_client_origin(
    origin: (i32, i32),
    size: (i32, i32),
    virtual_rect: (i32, i32, i32, i32),
) -> (i32, i32) {
    let max_x = (virtual_rect.2 - size.0).max(virtual_rect.0);
    let max_y = (virtual_rect.3 - size.1).max(virtual_rect.1);
    (
        origin.0.clamp(virtual_rect.0, max_x),
        origin.1.clamp(virtual_rect.1, max_y),
    )
}

/// 实测窗口/客户区几何（窗口矩形、客户区尺寸、客户区屏幕原点）。
#[cfg(windows)]
unsafe fn measure_banner_geometry(
    hwnd: windows_sys::Win32::Foundation::HWND,
) -> Option<((i32, i32, i32, i32), (i32, i32), (i32, i32))> {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::WindowsAndMessaging::{GetClientRect, GetWindowRect},
    };
    let mut window_rect = RECT::default();
    let mut client_rect = RECT::default();
    let mut client_origin = POINT::default();
    // SAFETY: hwnd 已由调用方核验；三项均为只读几何查询。
    unsafe {
        if GetWindowRect(hwnd, &mut window_rect) == 0
            || GetClientRect(hwnd, &mut client_rect) == 0
            || ClientToScreen(hwnd, &mut client_origin) == 0
        {
            return None;
        }
    }
    Some((
        (
            window_rect.left,
            window_rect.top,
            window_rect.right,
            window_rect.bottom,
        ),
        (
            client_rect.right - client_rect.left,
            client_rect.bottom - client_rect.top,
        ),
        (client_origin.x, client_origin.y),
    ))
}

/// 虚拟屏幕矩形（物理像素），供整窗可见钳制。
#[cfg(windows)]
fn banner_virtual_rect() -> (i32, i32, i32, i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    // SAFETY: GetSystemMetrics 为无副作用只读查询。
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        (
            left,
            top,
            left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// 把悬浮窗客户区精确钉到 GPUI bounds 原点与细窄胶囊尺寸（360×36 逻辑）：
/// GPUI 按半边框推算 placement、WM_NCCALCSIZE 又把客户区顶边拉回窗口顶边，
/// 实际客户区会比预期高/偏上，展开态 flex 居中圆点随之下移、区域按 36 高
/// 裁剪又切掉胶囊顶部。每秒 tick 与创建时归一化一次，展开/缩回不再动几何。
#[cfg(windows)]
fn normalize_banner_client_geometry(
    window: &gpui_kit::Window,
    hwnd: windows_sys::Win32::Foundation::HWND,
) {
    use nndesk_ui::{BANNER_EXPANDED_HEIGHT, BANNER_EXPANDED_WIDTH};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
    };
    let scale = window.scale_factor();
    let bounds = window.bounds();
    let desired_size = (
        (BANNER_EXPANDED_WIDTH * scale).round() as i32,
        (BANNER_EXPANDED_HEIGHT * scale).round() as i32,
    );
    let desired_origin = clamp_banner_client_origin(
        (
            (bounds.origin.x.as_f32() * scale).round() as i32,
            (bounds.origin.y.as_f32() * scale).round() as i32,
        ),
        desired_size,
        banner_virtual_rect(),
    );
    // 样式刚改 WS_POPUP 时内缩会变一轮，至多两轮收敛；已达标立即返回不闪烁。
    for _ in 0..2 {
        // SAFETY: hwnd 已核验归属当前进程；只移动/缩放本窗口且不激活。
        let Some((window_rect, client_size, client_origin)) =
            (unsafe { measure_banner_geometry(hwnd) })
        else {
            return;
        };
        let Some((x, y, w, h)) = banner_client_geometry_params(
            desired_origin,
            desired_size,
            window_rect,
            client_size,
            client_origin,
        ) else {
            return;
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// 计算固定悬浮窗的窗口区域矩形（窗口坐标物理像素，含非客户区内缩）：
/// 收起态为圆点椭圆包围盒，展开态为胶囊圆角矩形包围盒。区域比视觉
/// 形状外扩保住 GPUI 自绘抗锯齿边缘（区域硬裁剪恰贴合视觉边缘会
/// 锯齿）。四边外扩 3 物理像素（右/下 +4 补偿 GDI 区域右、下边缘
/// 不包含）：此前左/上只外扩 1px，真机左上半圈仍锯齿——内缩实测
/// 与 DPI 取整只要差 1~2px，1px 余量就被吃光，区域阶梯硬裁左上
/// 抗锯齿像素。3px 余量吸收取整误差，热区仅多一圈不可见环，
/// 圆点视觉位置/大小不变。纯函数供回归测试锁定。
#[cfg(any(windows, test))]
pub(crate) fn banner_region_rect(
    expanded: bool,
    scale: f32,
    inset: (i32, i32),
) -> (i32, i32, i32, i32) {
    use nndesk_ui::{
        BANNER_COLLAPSED_SIZE, BANNER_DOT_OFFSET_X, BANNER_DOT_OFFSET_Y, BANNER_EXPANDED_HEIGHT,
        BANNER_EXPANDED_WIDTH,
    };
    let (x, y, w, h) = if expanded {
        (0.0, 0.0, BANNER_EXPANDED_WIDTH, BANNER_EXPANDED_HEIGHT)
    } else {
        (
            BANNER_DOT_OFFSET_X,
            BANNER_DOT_OFFSET_Y,
            BANNER_COLLAPSED_SIZE,
            BANNER_COLLAPSED_SIZE,
        )
    };
    (
        inset.0 + (x * scale).round() as i32 - 3,
        inset.1 + (y * scale).round() as i32 - 3,
        // 右/下多外扩 1px 补偿 GDI 区域右、下边缘不包含（见上）。
        inset.0 + ((x + w) * scale).round() as i32 + 4,
        inset.1 + ((y + h) * scale).round() as i32 + 4,
    )
}

/// 按展开态设置固定悬浮窗的窗口区域热区：窗口恒为胶囊尺寸、展开/缩回
/// 只切换内容（圆点原地不动），收起态透明区域必须裁掉否则挡下方窗口
/// 点击。区域坐标为窗口坐标（相对窗口矩形左上角），须加实测非客户区
/// 内缩并按当前 DPI 换算；与现有区域包围盒相同则跳过，避免每秒 tick
/// 重设区域闪烁。区域外不绘制不命中，透明渲染与抗锯齿不受影响
/// （区域外扩 3px，见 `banner_region_rect`）。
#[cfg(windows)]
fn set_banner_window_region(hwnd: windows_sys::Win32::Foundation::HWND, expanded: bool) {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{
            ClientToScreen, CreateEllipticRgn, CreateRoundRectRgn, DeleteObject, GetWindowRgnBox,
            SetWindowRgn,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{GetClientRect, GetWindowRect},
        },
    };

    // SAFETY: hwnd 已由调用方核验存活且归属当前进程；只读查询 DPI 与
    // 窗口/客户区矩形后设置本窗口区域，区域句柄成功移交系统、失败自删。
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let mut window_rect = RECT::default();
        let mut client_rect = RECT::default();
        let mut client_origin = POINT::default();
        let inset = if GetWindowRect(hwnd, &mut window_rect) != 0
            && GetClientRect(hwnd, &mut client_rect) != 0
            && ClientToScreen(hwnd, &mut client_origin) != 0
        {
            (
                client_origin.x - window_rect.left,
                client_origin.y - window_rect.top,
            )
        } else {
            (0, 0)
        };
        let (left, top, right, bottom) = banner_region_rect(expanded, scale, inset);
        let mut existing = RECT::default();
        if GetWindowRgnBox(hwnd, &mut existing) != 0
            && existing.left == left
            && existing.top == top
            && existing.right == right
            && existing.bottom == bottom
        {
            return;
        }
        // 展开胶囊全圆角：圆角椭圆直径取区域高度；收起圆点为正椭圆。
        let region = if expanded {
            CreateRoundRectRgn(left, top, right, bottom, bottom - top, bottom - top)
        } else {
            CreateEllipticRgn(left, top, right, bottom)
        };
        if region.is_null() {
            return;
        }
        if SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region.cast());
        }
    }
}

/// 仅把客户区尺寸钉回细窄胶囊尺寸、保持客户区原点不动（点击展开/缩回
/// 瞬间调用）：原点由每秒 tick 的完整归一化维护，这里只消高度差，
/// 保证两态圆点中心同位置、胶囊顶部不被区域裁掉。
#[cfg(windows)]
fn normalize_banner_client_size(hwnd: windows_sys::Win32::Foundation::HWND) {
    use nndesk_ui::{BANNER_EXPANDED_HEIGHT, BANNER_EXPANDED_WIDTH};
    use windows_sys::Win32::UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos},
    };
    // SAFETY: hwnd 已由调用方核验；只读查询后仅缩放本窗口且不激活。
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let desired_size = (
            (BANNER_EXPANDED_WIDTH * scale).round() as i32,
            (BANNER_EXPANDED_HEIGHT * scale).round() as i32,
        );
        for _ in 0..2 {
            let Some((window_rect, client_size, client_origin)) = measure_banner_geometry(hwnd)
            else {
                return;
            };
            let desired_origin =
                clamp_banner_client_origin(client_origin, desired_size, banner_virtual_rect());
            let Some((x, y, w, h)) = banner_client_geometry_params(
                desired_origin,
                desired_size,
                window_rect,
                client_size,
                client_origin,
            ) else {
                return;
            };
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// 按展开态同步设置被控悬浮窗区域热区（点击展开/缩回时由视图回调
/// 立即调用，不等每秒 tick）；非 Windows 为空操作（固定窗口透明区
/// 在 macOS/Linux 仍占命中，属已知平台差异）。
pub fn set_controlled_banner_region_hwnd(hwnd: isize, expanded: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};
        if hwnd == 0 {
            return;
        }
        let hwnd = hwnd as windows_sys::Win32::Foundation::HWND;
        // SAFETY: 先复核句柄存活且归属当前进程，再设置本窗口区域。
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                return;
            }
        }
        // 点击切换瞬间先把客户区尺寸钉回细窄胶囊尺寸（保持客户区原点），
        // 防止区域/客户区高度不一致在展开帧切掉胶囊顶部或让圆点下移。
        normalize_banner_client_size(hwnd);
        set_banner_window_region(hwnd, expanded);
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, expanded);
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

/// 把目标客户区逻辑原点换算为 `SetWindowPos` 的窗口矩形物理坐标：
/// GPUI `bounds().origin` 是客户区坐标（`WM_MOVE` 的 lparam 即客户区
/// 左上角），而 `SetWindowPos` 的 x/y 是含非客户区边框的窗口矩形原点，
/// 须减去实测内缩使客户区精确落位。仅圆点拖动移窗用；展开/缩回
/// 固定窗口不移窗不改尺寸，圆点原地不动。
#[cfg(any(windows, test))]
pub(crate) fn banner_window_rect_params(
    x: f32,
    y: f32,
    scale: f32,
    inset: (i32, i32),
) -> (i32, i32) {
    (
        (x * scale).round() as i32 - inset.0,
        (y * scale).round() as i32 - inset.1,
    )
}

#[cfg(test)]
#[path = "../tests/suites/banner_bounds.rs"]
mod banner_bounds_tests;

/// 按客户区逻辑坐标同步移动被控悬浮窗（仅收起态圆点拖动，窗口紧跟
/// 光标不脱手；展开/缩回固定窗口不调用）。Windows 的
/// `start_window_move` 为空操作，原生 Drag 命中区又会吞点击，故圆点
/// 自建判定后经此同步移窗。句柄每次复核；DPI 与非客户区内缩每次
/// 现查现测，不用创建时缓存值（跨屏、缩放变更后缓存过期造成偏移）。
pub fn set_controlled_banner_bounds_hwnd(hwnd: isize, x: f32, y: f32) {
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
        // 窗口/客户区矩形，最后仅移动位置不改尺寸/层级/激活态。
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                return;
            }
            let dpi = GetDpiForWindow(hwnd);
            let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
            let mut window_rect = RECT::default();
            let mut client_rect = RECT::default();
            let mut client_origin = POINT::default();
            let inset = if GetWindowRect(hwnd, &mut window_rect) != 0
                && GetClientRect(hwnd, &mut client_rect) != 0
                && ClientToScreen(hwnd, &mut client_origin) != 0
            {
                (
                    client_origin.x - window_rect.left,
                    client_origin.y - window_rect.top,
                )
            } else {
                (0, 0)
            };
            // 拖动也钳制整窗可见：圆点拖到屏幕顶边时胶囊顶部不被裁。
            let client_origin = clamp_banner_client_origin(
                ((x * scale).round() as i32, (y * scale).round() as i32),
                (
                    (nndesk_ui::BANNER_EXPANDED_WIDTH * scale).round() as i32,
                    (nndesk_ui::BANNER_EXPANDED_HEIGHT * scale).round() as i32,
                ),
                banner_virtual_rect(),
            );
            let (window_x, window_y) = (client_origin.0 - inset.0, client_origin.1 - inset.1);
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                window_x,
                window_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, x, y);
    }
}
