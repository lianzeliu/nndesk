//! 本机被远控桌面置顶防录屏胶囊窗生命周期编排（`windowing` 子模块）：
//! - 当存在入站远控会话时，在主显示器顶部居中偏右按 `360 × 36` 打开无标题栏置顶胶囊窗（Windows 下挂载 `HWND_TOPMOST` + `WDA_EXCLUDEFROMCAPTURE`），并驱动 `1000ms` 读秒刷新同步悬浮窗与主控制台；
//! - 当全部入站远控会话结束或被主动踢出时，立即销毁关闭悬浮胶囊窗并刷新主控制台返回原导航页。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    App, AppContext as _, Bounds, Pixels, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowDecorations, WindowKind, WindowOptions, px, size,
};
use nndesk_ui::{
    ActiveThemePreferences, BANNER_EXPANDED_HEIGHT, BANNER_EXPANDED_WIDTH,
    BannerMoveWindowCallback, HostControlledBannerView, banner_collapsed_origin,
    banner_window_origin,
};
use tracing::warn;

use super::WindowRegistry;
use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    win_window_ops::{
        configure_host_controlled_banner_window, controlled_banner_hwnd,
        set_controlled_banner_bounds_hwnd, set_controlled_banner_region_hwnd,
    },
};

const BANNER_WIDTH: f32 = BANNER_EXPANDED_WIDTH;
const BANNER_HEIGHT: f32 = BANNER_EXPANDED_HEIGHT;
// macOS 顶部菜单栏 + 刘海安全高度约 37pt，设 48pt 彻底避免悬浮被控胶囊条与系统顶栏重叠遮挡。
#[cfg(target_os = "macos")]
const BANNER_TOP_MARGIN: f32 = 48.0;
#[cfg(not(target_os = "macos"))]
const BANNER_TOP_MARGIN: f32 = 18.0;
const BANNER_EDGE_MARGIN: f32 = 16.0;

/// 同步入站被控状态至主控制台视图与桌面置顶悬浮胶囊窗：非空时打开/刷新胶囊窗，变空时立即关闭。
pub(super) fn sync_incoming_host_banner(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    if let Some((console_handle, weak_console)) = registry.borrow().console.clone() {
        let _ = console_handle.update(cx, |_, _, cx| {
            let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
        });
    }

    let controllers = desktop_runtime.incoming_controller_snapshots();
    if controllers.is_empty() {
        let existing = registry.borrow_mut().controlled_banner.take();
        if let Some((handle, _)) = existing {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        return;
    }

    if let Some((handle, weak_banner)) = registry.borrow().controlled_banner.clone() {
        let alive = handle
            .update(cx, |_, window, cx| {
                let expanded = weak_banner
                    .update(cx, |view, _| view.is_expanded())
                    .unwrap_or(false);
                configure_host_controlled_banner_window(window, expanded);
                let _ = weak_banner.update(cx, |view, cx| view.refresh(cx));
            })
            .is_ok();
        if alive {
            return;
        }
        registry.borrow_mut().controlled_banner = None;
    }

    // 固定窗口恒为胶囊尺寸，默认收起只画小圆点（其余透明+区域裁剪热区）；
    // 展开/缩回只切换内容不移窗，圆点原地不动。
    let mut bounds = compute_banner_bounds(cx);
    // 记住上次拖动停留位置（存的是圆点坐标）：反算窗口原点，恢复时按全部显示器
    // 组成的虚拟屏钳制——选离保存位置最近的显示器整窗钳入，副屏位置不拉回主屏，
    // 显示器已拔掉时落到现存最近屏，展开胶囊不被屏幕边缘裁掉。
    if let Some((x, y)) = desktop_runtime.prefs.controlled_banner_position() {
        let (wx, wy) = banner_window_origin((x, y));
        bounds.origin = gpui_kit::point(px(wx), px(wy));
        let displays: Vec<(f32, f32, f32, f32)> = cx
            .displays()
            .iter()
            .map(|display| {
                let db = display.bounds();
                (
                    f32::from(db.origin.x),
                    f32::from(db.origin.y),
                    f32::from(db.size.width),
                    f32::from(db.size.height),
                )
            })
            .collect();
        if let Some((cx0, cy0)) = clamp_origin_to_displays(
            (wx, wy),
            (BANNER_EXPANDED_WIDTH, BANNER_EXPANDED_HEIGHT),
            &displays,
        ) {
            bounds.origin = gpui_kit::point(px(cx0), px(cy0));
        }
    }
    let settings = desktop_runtime.cached_settings();
    let theme_prefs = ActiveThemePreferences {
        preference: settings.theme,
    };
    let bridge = desktop_runtime.ui_bridge();
    let expand_tx = desktop_runtime.window_command_sender();
    let on_expand: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = expand_tx.send(WindowCommand::OpenBeingControlledConsole);
    });
    // 圆点拖动同步移窗：窗口打开后把 HWND 填入共享槽，鼠标移动
    // 事件内直接 SetWindowPos，窗口紧跟光标不脱手（非 Windows 槽为空）。
    // 缩放不缓存：移窗时按当前 DPI 现查，跨屏/缩放变更后不偏移。
    let banner_hwnd: Arc<std::sync::Mutex<Option<isize>>> = Arc::new(std::sync::Mutex::new(None));
    let layout_tx = desktop_runtime.window_command_sender();
    let layout_hwnd = Arc::clone(&banner_hwnd);
    // 展开/缩回立即切换窗口区域热区（收起=圆点、展开=胶囊），不等 tick。
    let on_layout_changed: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |expanded| {
        if let Some(hwnd) = *layout_hwnd.lock().unwrap_or_else(|p| p.into_inner()) {
            set_controlled_banner_region_hwnd(hwnd, expanded);
        }
        let _ = layout_tx.send(WindowCommand::SyncIncomingHostState);
    });
    let hwnd_slot = Arc::clone(&banner_hwnd);
    let on_move_window: BannerMoveWindowCallback = Arc::new(move |x, y| {
        if let Some(hwnd) = *hwnd_slot.lock().unwrap_or_else(|p| p.into_inner()) {
            set_controlled_banner_bounds_hwnd(hwnd, x, y);
        }
    });

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // macOS 胶囊由应用侧自绘拖动区接管（`app_owns_titlebar_drag: true`）：
        // 当 `titlebar` 为 `None` 时 `gpui-pre-macos` 仅使用 `Titled | FullSizeContentView`，
        // 不添加 `NSWindowStyleMask::Closable`（避免原生红叉与左侧 12px 胶囊文本重叠），
        // 同时 `_opaqueRectForWindowMoveWhenInTitlebar` 仍按 `app_owns_titlebar_drag` 返回全视图，
        // `performWindowDragWithEvent:` 与 `is_movable` 保持生效；Windows/Linux 保持原 `Some(...)` 不变。
        titlebar: (!cfg!(target_os = "macos")).then(|| TitlebarOptions {
            title: Some("nnDesk · 正在被远控".into()),
            appears_transparent: true,
            ..Default::default()
        }),
        focus: false,
        show: true,
        // macOS/Windows 继续使用非激活浮窗 `PopUp`；Linux X11 下 `PopUp` 会设置
        // `override_redirect=1`，导致窗口管理器忽略 `_NET_WM_MOVERESIZE`（`start_window_move()`），
        // 因此 Linux 改用受窗口管理器接管的 `Floating` 保证被控胶囊可正常拖动。
        kind: if cfg!(target_os = "linux") {
            WindowKind::Floating
        } else {
            WindowKind::PopUp
        },
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_min_size: Some(size(px(BANNER_WIDTH), px(BANNER_HEIGHT))),
        window_decorations: Some(WindowDecorations::Client),
        // 收起态只显示小绿点：窗口背景透明，避免白方块底。
        window_background: WindowBackgroundAppearance::Transparent,
        // macOS 上自绘胶囊拖动区由应用侧接管 `start_window_move`，需关闭 AppKit 原生标题栏拖动；
        // Windows/Linux 保持默认值，继续依赖 `WindowControlArea::Drag` 原生命中行为。
        app_owns_titlebar_drag: cfg!(target_os = "macos"),
        ..WindowOptions::default()
    };

    let rt_tick = Arc::clone(&desktop_runtime);
    let reg_tick = Rc::clone(registry);
    let reg_release = Rc::clone(registry);

    // 不走 gpui_kit::open_window：其 Root 插件会给根视图刷不透明主题背景，
    // 使 WindowBackgroundAppearance::Transparent 在 Windows 上仍是白方块。
    // 胶囊窗不需要对话框/通知等 Root 插件，直接以视图为根打开。
    match cx.open_window(window_options, move |window, cx| {
        let target_handle = window.window_handle();
        configure_host_controlled_banner_window(window, false);
        *banner_hwnd.lock().unwrap_or_else(|p| p.into_inner()) = controlled_banner_hwnd(window);

        let entity = cx.new(|cx| {
            HostControlledBannerView::new(
                bridge,
                on_expand,
                on_layout_changed,
                on_move_window,
                theme_prefs,
                window,
                cx,
            )
        });
        let weak_banner = entity.downgrade();

        cx.observe_release(&entity, move |_view, _cx| {
            let mut guard = reg_release.borrow_mut();
            if guard
                .controlled_banner
                .as_ref()
                .is_some_and(|(h, _)| *h == target_handle)
            {
                guard.controlled_banner = None;
            }
        })
        .detach();

        cx.spawn(async move |app| {
            let mut last_saved_origin: Option<(f32, f32)> = None;
            loop {
                app.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                if rt_tick.incoming_controller_snapshots().is_empty() {
                    let rt_close = Arc::clone(&rt_tick);
                    let reg_close = Rc::clone(&reg_tick);
                    app.update(|cx| sync_incoming_host_banner(rt_close, &reg_close, cx));
                    break;
                }
                // 每秒刷新置顶/防录屏属性并清掉可能残留的旧窗口区域；
                // 位置变化（收起圆点或展开胶囊拖动）落盘，下次被控恢复。
                let expanded = weak_banner
                    .update(app, |view, _| view.is_expanded())
                    .unwrap_or(false);
                let origin = target_handle
                    .update(app, |_, window, _| {
                        configure_host_controlled_banner_window(window, expanded);
                        window.bounds().origin
                    })
                    .ok();
                if let Some(origin) = origin {
                    // 固定窗口原点加圆点偏移即圆点坐标落盘（与旧版
                    // 收起小窗原点语义一致）。
                    let (x, y) = banner_collapsed_origin(origin);
                    if last_saved_origin != Some((x, y)) {
                        last_saved_origin = Some((x, y));
                        if let Err(err) = rt_tick.prefs.save_controlled_banner_position(x, y) {
                            warn!("保存被控悬浮窗位置失败：{err}");
                        }
                    }
                }
                let alive = weak_banner.update(app, |view, cx| view.refresh(cx)).is_ok();
                if !alive {
                    break;
                }
                let reg_console = Rc::clone(&reg_tick);
                app.update(|cx| {
                    if let Some((console_h, weak_c)) = reg_console.borrow().console.clone() {
                        let _ = console_h.update(cx, |_, _, cx| {
                            let _ = weak_c.update(cx, |view, cx| view.refresh_snapshots(cx));
                        });
                    }
                });
            }
        })
        .detach();

        entity
    }) {
        Ok(handle) => {
            let entity = handle.entity(cx).expect("胶囊窗根视图刚创建必然存在");
            registry.borrow_mut().controlled_banner = Some((handle.into(), entity.downgrade()));
        }
        Err(err) => {
            warn!("打开桌面「本机被控中」置顶胶囊窗失败：{err}");
        }
    }
}

/// 将窗口原点钳制到离其最近的显示器内（虚拟屏多屏布局下不拉回主屏，
/// 也不落入 L 形布局的无屏死区）；无显示器信息时返回 `None` 保持原位。
fn clamp_origin_to_displays(
    origin: (f32, f32),
    size: (f32, f32),
    displays: &[(f32, f32, f32, f32)],
) -> Option<(f32, f32)> {
    let nearest = displays.iter().min_by(|a, b| {
        let dist = |d: &(f32, f32, f32, f32)| {
            let dx = (d.0 - origin.0).max(origin.0 - (d.0 + d.2)).max(0.0);
            let dy = (d.1 - origin.1).max(origin.1 - (d.1 + d.3)).max(0.0);
            dx * dx + dy * dy
        };
        dist(a).total_cmp(&dist(b))
    })?;
    let max_x = (nearest.0 + nearest.2 - size.0).max(nearest.0);
    let max_y = (nearest.1 + nearest.3 - size.1).max(nearest.1);
    Some((
        origin.0.clamp(nearest.0, max_x),
        origin.1.clamp(nearest.1, max_y),
    ))
}

fn compute_banner_bounds(cx: &App) -> Bounds<Pixels> {
    let mut bounds = Bounds::centered(None, size(px(BANNER_WIDTH), px(BANNER_HEIGHT)), cx);
    if let Some(display) = cx.primary_display() {
        let db = display.bounds();
        bounds.origin.y = db.origin.y + px(BANNER_TOP_MARGIN);
        let min_x = db.origin.x + px(BANNER_EDGE_MARGIN);
        let max_x =
            (db.origin.x + db.size.width - px(BANNER_WIDTH + BANNER_EDGE_MARGIN)).max(min_x);
        bounds.origin.x = bounds.origin.x.clamp(min_x, max_x);
    } else {
        bounds.origin.y = px(BANNER_TOP_MARGIN);
    }
    bounds
}
