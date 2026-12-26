//! 跨平台硬件原始相对鼠标输入与光标锁定引擎（`PointerLockHandle`）：
//! - **Windows**：在会话窗口主线程挂载 `SetWindowSubclass` 拦截 `WM_INPUT`，锁鼠态调用 `RegisterRawInputDevices`
//!   读取真实硬件原始鼠标增量 `(RAWMOUSE.lLastX, lLastY)`，同时将隐藏系统光标持续回中（`SetCursorPos`）并辅以精确客户区
//!   `ClipCursor`，彻底根除过去仅靠窗口坐标相减导致光标抵住边缘 `dx=0, dy=0` 无法 360° 旋转的顽疾；
//! - **macOS**：调用 CoreGraphics `CGAssociateMouseAndMouseCursorPosition(false)` 解耦光标与物理鼠标位移，
//!   并在锁鼠生命周期内以高刷采样线程读取 `CGGetLastMouseDelta` 真实硬件位移；
//! - **Linux X11**：按需动态加载 `libX11.so.6` 与 `libXi.so.6` 订阅 `XI_RawMotion` 硬件增量并持续回中指针；
//! - 停用、窗口失焦（`WM_ACTIVATE(WA_INACTIVE)` / `WM_KILLFOCUS`）或 `Drop` 时无条件释放约束，确保零泄漏。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering},
};

use crate::win_window_ops::SessionWindowTarget;

#[cfg(target_os = "linux")]
#[path = "x11_cursor_lock.rs"]
mod x11_raw;

#[cfg(target_os = "macos")]
#[path = "macos_cursor_lock.rs"]
mod macos_raw;

/// 硬件原始鼠标相对位移回调签名 `(dx, dy)`。
pub type RawMouseDeltaCallback = Arc<dyn Fn(i16, i16) + Send + Sync>;

/// 全局活跃指针锁计数，确保最后一个持有者退出时立即解除全局系统光标约束与 RawInput 订阅。
static ACTIVE_LOCK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 将任意 `i32` 原始硬件鼠标位移无损拆分为若干个 `i16` 步进投递给回调，防止超高 CPI 甩枪溢出截断。
pub fn emit_split_raw_delta(raw_dx: i32, raw_dy: i32, on_delta: &dyn Fn(i16, i16)) {
    let mut rem_x = raw_dx;
    let mut rem_y = raw_dy;
    while rem_x != 0 || rem_y != 0 {
        let step_x = rem_x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let step_y = rem_y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        on_delta(step_x, step_y);
        rem_x -= i32::from(step_x);
        rem_y -= i32::from(step_y);
    }
}

/// 单个远控会话窗口持有的跨平台原始锁鼠句柄；支持重入开关并在 `Drop` 时自动解除全部系统约束。
pub struct PointerLockHandle {
    active: AtomicBool,
    hardware_raw_active: AtomicBool,
    win32_hwnd: AtomicIsize,
    x11_window: AtomicU64,
    on_delta: Option<RawMouseDeltaCallback>,
    worker_stop: Mutex<Option<Arc<AtomicBool>>>,
}

impl PointerLockHandle {
    /// 在 GPUI 主线程绑定精确会话窗口目标；Windows 下同步挂载安全的窗口子类化过程以接收 `WM_INPUT`。
    pub fn attach_window_on_gui_thread(&self, target: &SessionWindowTarget) {
        if let Some(hwnd) = target.win32_hwnd.filter(|h| *h != 0) {
            self.win32_hwnd.store(hwnd, Ordering::Release);
            #[cfg(windows)]
            if let Some(cb) = &self.on_delta {
                win32_raw::install_subclass_on_gui_thread(hwnd, Arc::clone(cb));
            }
        }
        if let Some(xid) = target.x11_window.filter(|w| *w != 0) {
            self.x11_window.store(xid, Ordering::Release);
        }
    }

    /// 返回当前是否已由底层 OS RawInput / CoreGraphics / XInput2 直接接管相对位移采集；
    /// 为 `true` 时上层桥接必须忽略普通窗口 `MouseMove` 坐标差分，避免 `SetCursorPos` 回中引发反向抵消或双倍位移。
    pub fn delivers_hardware_deltas(&self) -> bool {
        self.hardware_raw_active.load(Ordering::Acquire)
    }

    /// 启用或停用当前会话窗口的硬件原始锁鼠与光标持续回中。
    ///
    /// 返回是否确实处于目标状态，供上层在异步全屏/前台切换尚未落地时诚实重试而非误以为已锁定
    /// （移植上游 981d805 的真实状态反馈，适配 fork 的布尔锁鼠模型）。
    pub fn set_active(&self, active: bool) -> bool {
        if active {
            if self.activate_platform_raw_lock() {
                self.hardware_raw_active.store(true, Ordering::Release);
                if !self.active.swap(true, Ordering::AcqRel) {
                    ACTIVE_LOCK_COUNT.fetch_add(1, Ordering::AcqRel);
                }
            } else {
                self.release_if_held();
            }
        } else {
            self.release_if_held();
        }
        self.active.load(Ordering::Acquire) == active
    }

    /// 激活当前平台的底层原始鼠标采集与光标锁定，成功返回 `true`。
    fn activate_platform_raw_lock(&self) -> bool {
        let Some(cb) = &self.on_delta else {
            return false;
        };

        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            win32_raw::activate_for_hwnd(hwnd, Arc::clone(cb))
        }

        #[cfg(target_os = "macos")]
        {
            self.stop_worker_thread();
            macos_raw::activate(Arc::clone(cb), &self.worker_stop)
        }

        #[cfg(target_os = "linux")]
        {
            self.stop_worker_thread();
            let x11_win = self.x11_window.load(Ordering::Acquire);
            x11_raw::activate(x11_win, Arc::clone(cb), &self.worker_stop)
        }

        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = cb;
            false
        }
    }

    /// 若当前句柄持有锁鼠状态，则立即停用后台采集、递减全局计数并在最后一个持有者退出时释放系统级光标锁。
    fn release_if_held(&self) {
        self.hardware_raw_active.store(false, Ordering::Release);
        self.stop_worker_thread();

        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win32_raw::deactivate_for_hwnd(hwnd);
            }
        }

        if self.active.swap(false, Ordering::AcqRel) {
            let prev = ACTIVE_LOCK_COUNT.fetch_sub(1, Ordering::AcqRel);
            if prev <= 1 {
                release_global_platform_lock();
            }
        }
    }

    /// 通知非 Windows 平台的锁鼠采样线程立即退出。
    fn stop_worker_thread(&self) {
        if let Some(stop) = self
            .worker_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            stop.store(true, Ordering::Release);
        }
    }
}

impl Drop for PointerLockHandle {
    /// 句柄销毁时无条件解除锁鼠约束并清理窗口槽位映射，防止窗口关闭或异常退出导致系统鼠标被困。
    fn drop(&mut self) {
        self.release_if_held();
        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win32_raw::unregister_slot(hwnd);
            }
        }
    }
}

/// 创建一个未绑定回调的占位锁鼠句柄（用于仅测试状态切换的轻量场景）。
pub fn new_pointer_lock_handle() -> PointerLockHandle {
    PointerLockHandle {
        active: AtomicBool::new(false),
        hardware_raw_active: AtomicBool::new(false),
        win32_hwnd: AtomicIsize::new(0),
        x11_window: AtomicU64::new(0),
        on_delta: None,
        worker_stop: Mutex::new(None),
    }
}

/// 创建绑定原始硬件位移回调的锁鼠句柄，供会话桥接将 `(dx, dy)` 零损直推 Plane 1 Datagram 发送队列。
pub fn new_pointer_lock_handle_with_callback(on_delta: RawMouseDeltaCallback) -> PointerLockHandle {
    PointerLockHandle {
        active: AtomicBool::new(false),
        hardware_raw_active: AtomicBool::new(false),
        win32_hwnd: AtomicIsize::new(0),
        x11_window: AtomicU64::new(0),
        on_delta: Some(on_delta),
        worker_stop: Mutex::new(None),
    }
}

/// 释放全局平台级鼠标约束（当 `ACTIVE_LOCK_COUNT` 归零时调用）。
fn release_global_platform_lock() {
    #[cfg(windows)]
    win32_raw::release_global_raw_and_clip();

    #[cfg(target_os = "macos")]
    macos_raw::release_association();
}

#[cfg(windows)]
mod win32_raw {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        UI::{
            Input::{
                GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
                RAWINPUTHEADER, RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                ClipCursor, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
                SetCursorPos, WA_INACTIVE, WM_ACTIVATE, WM_DISPLAYCHANGE, WM_ENTERSIZEMOVE,
                WM_EXITSIZEMOVE, WM_INPUT, WM_KILLFOCUS, WM_MOVE, WM_NCDESTROY, WM_SIZE,
            },
        },
    };

    use super::{ACTIVE_LOCK_COUNT, RawMouseDeltaCallback, emit_split_raw_delta};

    const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
    const CURSOR_LOCK_SUBCLASS_ID: usize = 0x4E4E_444B;
    const SAFE_CLIP_INSET_PX: i32 = 8;

    struct Win32RawSlot {
        active: AtomicBool,
        /// 窗口正处于系统拖动或缩放循环中；期间必须暂停围栏以免把拖动本身锁死在旧矩形内。
        in_size_move: AtomicBool,
        on_delta: RawMouseDeltaCallback,
    }

    static SLOTS: OnceLock<Mutex<HashMap<isize, Arc<Win32RawSlot>>>> = OnceLock::new();

    fn slots() -> &'static Mutex<HashMap<isize, Arc<Win32RawSlot>>> {
        SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// 在 GPUI STA 主线程为指定会话 `HWND` 安装幂等子类过程，拦截 `WM_INPUT` 与失焦保护。
    pub(super) fn install_subclass_on_gui_thread(hwnd_raw: isize, on_delta: RawMouseDeltaCallback) {
        let hwnd = hwnd_raw as HWND;
        // SAFETY: 仅在窗口所属本进程主线程安装子类化回调，生命周期由 `WM_NCDESTROY` 自动卸载闭合。
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 || pid != std::process::id() {
                return;
            }
            slots().lock().unwrap_or_else(|p| p.into_inner()).insert(
                hwnd_raw,
                Arc::new(Win32RawSlot {
                    active: AtomicBool::new(false),
                    in_size_move: AtomicBool::new(false),
                    on_delta,
                }),
            );
            let _ = SetWindowSubclass(
                hwnd,
                Some(raw_input_subclass_proc),
                CURSOR_LOCK_SUBCLASS_ID,
                0,
            );
        }
    }

    /// 为已绑定会话 `HWND` 启用 `RegisterRawInputDevices` 鼠标原始增量订阅、客户区中心回中与 `ClipCursor`。
    pub(super) fn activate_for_hwnd(hwnd_raw: isize, on_delta: RawMouseDeltaCallback) -> bool {
        if hwnd_raw == 0 {
            return false;
        }
        let hwnd = hwnd_raw as HWND;
        // SAFETY: 校验 `hwnd` 有效、属于本进程且当前处于前台激活态，防止后台窗口抢夺用户鼠标。
        unsafe {
            if IsWindow(hwnd) == 0 || GetForegroundWindow() != hwnd {
                return false;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 || pid != std::process::id() {
                return false;
            }
        }

        let slot = {
            let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(guard.entry(hwnd_raw).or_insert_with(|| {
                Arc::new(Win32RawSlot {
                    active: AtomicBool::new(false),
                    in_size_move: AtomicBool::new(false),
                    on_delta,
                })
            }))
        };

        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: 0,
            hwndTarget: hwnd,
        };
        // SAFETY: 向当前会话窗口注册标准 HID 鼠标原始输入（`dwFlags = 0` 仅在窗口聚焦时投递 `WM_INPUT`）。
        let registered = unsafe {
            RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) != 0
        };
        if !registered {
            return false;
        }
        if !recenter_and_clip_hwnd(hwnd) {
            // 部分失败回滚：仅当全局没有其他活跃锁鼠持有者时立即卸载刚注册的 RawInput，避免泄漏。
            if ACTIVE_LOCK_COUNT.load(Ordering::Acquire) == 0 {
                release_global_raw_only();
            }
            return false;
        }
        slot.active.store(true, Ordering::Release);
        true
    }

    /// 按 HWND 查找已注册的锁鼠槽位克隆，供子类过程读取状态。
    fn lookup_slot(hwnd_raw: isize) -> Option<Arc<Win32RawSlot>> {
        slots()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&hwnd_raw)
            .cloned()
    }

    /// 停用指定会话窗口的锁鼠标记（可跨线程安全调用）。
    pub(super) fn deactivate_for_hwnd(hwnd_raw: isize) {
        if let Some(slot) = slots()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&hwnd_raw)
        {
            slot.active.store(false, Ordering::Release);
        }
    }

    /// 从全局映射表移除已销毁句柄槽位。
    pub(super) fn unregister_slot(hwnd_raw: isize) {
        if let Some(slot) = slots()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&hwnd_raw)
        {
            slot.active.store(false, Ordering::Release);
        }
    }

    /// 仅注销本进程鼠标 RawInput 订阅（不动 `ClipCursor`），供激活部分失败时回滚刚注册的设备。
    fn release_global_raw_only() {
        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: std::ptr::null_mut(),
        };
        // SAFETY: `RIDEV_REMOVE` 要求 `hwndTarget == NULL`。
        unsafe {
            let _ = RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        }
    }

    /// 注销本进程鼠标 RawInput 订阅并调用 `ClipCursor(NULL)` 释放系统光标范围。
    pub(super) fn release_global_raw_and_clip() {
        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: std::ptr::null_mut(),
        };
        // SAFETY: `RIDEV_REMOVE` 要求 `hwndTarget == NULL`，`ClipCursor(NULL)` 为标准解锁调用。
        unsafe {
            let _ = RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
            let _ = ClipCursor(std::ptr::null());
        }
    }

    /// 计算精确客户区屏幕坐标，将系统光标回中并刷新 `ClipCursor` 边界，确保无限 360° 旋转绝不触边。
    fn recenter_and_clip_hwnd(hwnd: HWND) -> bool {
        // SAFETY: `hwnd` 已校验有效；通过 `GetClientRect` + `ClientToScreen` 精确转换客户区屏幕坐标。
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            if GetClientRect(hwnd, &mut client) == 0 {
                return false;
            }
            let width = client.right - client.left;
            let height = client.bottom - client.top;
            if width <= SAFE_CLIP_INSET_PX * 2 || height <= SAFE_CLIP_INSET_PX * 2 {
                return false;
            }
            let mut top_left = POINT {
                x: client.left,
                y: client.top,
            };
            let mut bottom_right = POINT {
                x: client.right,
                y: client.bottom,
            };
            if ClientToScreen(hwnd, &mut top_left) == 0
                || ClientToScreen(hwnd, &mut bottom_right) == 0
            {
                return false;
            }
            let clip = RECT {
                left: top_left.x + SAFE_CLIP_INSET_PX,
                top: top_left.y + SAFE_CLIP_INSET_PX,
                right: bottom_right.x - SAFE_CLIP_INSET_PX,
                bottom: bottom_right.y - SAFE_CLIP_INSET_PX,
            };
            if clip.right <= clip.left || clip.bottom <= clip.top {
                return false;
            }
            let center_x = (clip.left + clip.right) / 2;
            let center_y = (clip.top + clip.bottom) / 2;
            let _ = ClipCursor(&clip);
            let _ = SetCursorPos(center_x, center_y);
            true
        }
    }

    /// 会话窗口子类化回调：读取 `WM_INPUT` 原始硬件鼠标位移并持续将隐藏光标拉回窗口中心。
    unsafe extern "system" fn raw_input_subclass_proc(
        hwnd: HWND,
        umsg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uidsubclass: usize,
        _dwrefdata: usize,
    ) -> LRESULT {
        let hwnd_key = hwnd as isize;
        match umsg {
            WM_INPUT => {
                let maybe_slot = slots()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&hwnd_key)
                    .cloned();
                if let Some(slot) = maybe_slot
                    && slot.active.load(Ordering::Acquire)
                {
                    let mut raw: RAWINPUT = unsafe { std::mem::zeroed() };
                    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                    let copied = unsafe {
                        GetRawInputData(
                            lparam as HRAWINPUT,
                            RID_INPUT,
                            (&mut raw as *mut RAWINPUT).cast(),
                            &mut size,
                            std::mem::size_of::<RAWINPUTHEADER>() as u32,
                        )
                    };
                    if copied != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE {
                        let mouse = unsafe { raw.data.mouse };
                        if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0
                            && (mouse.lLastX != 0 || mouse.lLastY != 0)
                        {
                            emit_split_raw_delta(mouse.lLastX, mouse.lLastY, &*slot.on_delta);
                            let _ = recenter_and_clip_hwnd(hwnd);
                        }
                    }
                }
            }
            WM_ENTERSIZEMOVE => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(true, Ordering::Release);
                }
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                }
            }
            WM_EXITSIZEMOVE => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                    if slot.active.load(Ordering::Acquire) {
                        let _ = recenter_and_clip_hwnd(hwnd);
                    }
                }
            }
            WM_SIZE | WM_MOVE | WM_DISPLAYCHANGE => {
                if let Some(slot) = lookup_slot(hwnd_key)
                    && slot.active.load(Ordering::Acquire)
                    && !slot.in_size_move.load(Ordering::Acquire)
                {
                    let _ = recenter_and_clip_hwnd(hwnd);
                }
            }
            WM_KILLFOCUS => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                }
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                }
            }
            WM_ACTIVATE => {
                let state = (wparam & 0xFFFF) as u32;
                if state == WA_INACTIVE {
                    if let Some(slot) = lookup_slot(hwnd_key) {
                        slot.in_size_move.store(false, Ordering::Release);
                    }
                    unsafe {
                        let _ = ClipCursor(std::ptr::null());
                    }
                } else {
                    let is_locked = slots()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&hwnd_key)
                        .is_some_and(|s| {
                            s.active.load(Ordering::Acquire)
                                && !s.in_size_move.load(Ordering::Acquire)
                        });
                    if is_locked {
                        let _ = recenter_and_clip_hwnd(hwnd);
                    }
                }
            }
            WM_NCDESTROY => {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                }
                unregister_slot(hwnd_key);
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                    let _ = RemoveWindowSubclass(
                        hwnd,
                        Some(raw_input_subclass_proc),
                        CURSOR_LOCK_SUBCLASS_ID,
                    );
                }
            }
            _ => {}
        }
        unsafe { DefSubclassProc(hwnd, umsg, wparam, lparam) }
    }
}
