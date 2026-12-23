//! 高性能远程桌面渲染画布：整合 GPUI `canvas` 图像绘制、0ms 硬件光标叠加、键鼠焦点捕获恢复与拖拽传文件。
//!
//! 几何换算与滚轮映射位于子模块 `video_canvas_geometry.rs`，GPU 纹理生命周期池位于 `video_canvas_store.rs`，
//! 本模块保持全部公开符号稳定重导出，并确保每个文件严格 `< 500` 行。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use gpui_kit::{
    AnyElement, Bounds, Context, Corners, ExternalPaths, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PinchEvent, Pixels, Point, ScrollDelta, ScrollEvent, canvas, div,
    point, prelude::*, px, size,
};
use nndesk_application::{KeyState, NormalizedCoord};

use crate::session::cursor_overlay_view::CursorOverlayState;

#[path = "video_canvas_geometry.rs"]
mod geometry;
#[path = "video_canvas_store.rs"]
mod store;

pub use geometry::{
    ScaleMode, ViewportGeometry, WHEEL_MICRO_STEPS_PER_NOTCH, WHEEL_PIXELS_PER_NOTCH,
    compute_cursor_overlay_bounds, compute_cursor_overlay_bounds_at, map_scroll_delta_to_wheel,
};
pub use store::{CursorOverlayStore, VideoFrameStore};

use crate::{
    session::{
        RemoteSessionView,
        input_bridge::{
            REMOTE_CANVAS_CAPTURED_KEY_CONTEXT, REMOTE_CANVAS_KEY_CONTEXT, map_mouse_button,
        },
    },
    theme::ThemeTokens,
};

/// 渲染远端桌面视频画布：包含 DPI 校正 `canvas` 图像绘制、0ms 硬件光标叠加、坐标映射、键鼠桥接与文件拖拽。
///
/// 设计原因与交互约束：
/// - 由上层传入本帧 `current_scale_factor`，在 prepaint 阶段与 `view.window_scale_factor` 比对，
///   确保窗口拖入不同 DPI 显示器时必定走 `update_canvas_bounds()` 触发自适应分辨率同步；
/// - 当存在任何打开的顶栏互斥浮层（`active_topbar_popover`）或控制中心菜单时，
///   首次点击画布仅收起浮层并调用 `restore_canvas_capture_state` 归还焦点，绝不将点击穿透发送给远端造成误点；
/// - 正常点击画布会结束浮栏的临时显示，同时恢复输入捕获并向远端发送本次按下。
pub fn render(
    view: &mut RemoteSessionView,
    current_scale_factor: f32,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let current_frame = view.frame_store.current_image_with_flag();
    // 光标由独立实体绘制（见 cursor_overlay_view）：此处只推送最新状态（推送内先同步快照），
    // 鼠标移动时单独推送并只刷新光标实体，不再整视图重渲染。
    push_cursor_overlay(view, current_scale_factor, cx);
    let resolution = view.effective_resolution();
    let scale_mode = view.scale_mode;
    let native_scroll = view.native_scroll;
    let entity = cx.entity().clone();
    let measure_entity = entity.downgrade();

    let drawing = canvas(
        move |bounds, window, app| {
            let scale_factor = if current_scale_factor.is_finite() && current_scale_factor > 0.0 {
                current_scale_factor
            } else {
                window.scale_factor()
            };
            if let Some(entity) = measure_entity.upgrade() {
                let view_ref = entity.read(app);
                let bounds_changed = view_ref.canvas_bounds != Some(bounds);
                let scale_changed = (view_ref.window_scale_factor - scale_factor).abs() > 0.001;
                if bounds_changed || scale_changed {
                    app.defer(move |app| {
                        entity.update(app, |view, cx| {
                            view.update_canvas_bounds(bounds, scale_factor, cx);
                        });
                    });
                }
            }
        },
        move |bounds, (), window, _app| {
            let Some((image, painted_flag)) = current_frame else {
                return;
            };
            let scale_factor = if current_scale_factor.is_finite() && current_scale_factor > 0.0 {
                current_scale_factor
            } else {
                window.scale_factor()
            };
            let geometry = ViewportGeometry::new_with_scale_factor(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                resolution.0,
                resolution.1,
                scale_mode,
                scale_factor,
            );
            let geometry = if scale_mode == ScaleMode::NativeOneToOne {
                geometry.with_native_scroll(native_scroll)
            } else {
                geometry
            };
            let (x, y, width, height) = geometry.image_bounds();
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            let image_bounds = Bounds::new(
                point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                size(px(width), px(height)),
            );
            if window
                .paint_image(bounds, image_bounds, Corners::default(), image, 0, false)
                .is_ok()
            {
                painted_flag.store(true, Ordering::Release);
            }
        },
    )
    .absolute()
    .inset_0();

    let accent = theme.accent;
    let passthrough = view.can_control_remote() && !view.has_blocking_overlay();

    let mut area = div()
        .id("nndesk-session-canvas")
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(theme.hero_canvas_bg)
        .track_focus(&view.focus_handle)
        .when(passthrough, |el| {
            el.key_context(if view.input_bridge.is_capturing() {
                REMOTE_CANVAS_CAPTURED_KEY_CONTEXT
            } else {
                REMOTE_CANVAS_KEY_CONTEXT
            })
        })
        .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_2().border_color(accent))
        .on_drag_move::<ExternalPaths>(cx.listener(|view, _, _, cx| {
            if !view.file_drag_hover {
                view.file_drag_hover = true;
                cx.notify();
            }
        }))
        .on_drop::<ExternalPaths>(cx.listener(|view, paths: &ExternalPaths, window, cx| {
            view.file_drag_hover = false;
            let raw_paths: Vec<String> = paths
                .paths()
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if !raw_paths.is_empty() {
                let drop_target = map_window_point(view, window.mouse_position()).map(|coord| {
                    (
                        view.snapshot.active_display_id.unwrap_or(0),
                        coord.x,
                        coord.y,
                    )
                });
                view.handle_dropped_files_at(raw_paths, drop_target, cx);
            }
        }))
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            view.handle_canvas_hover(*hovered, cx);
        }))
        .child(drawing)
        .child(view.cursor_view.clone())
        .when(view.file_drag_hover && cx.has_active_drag(), |el| {
            el.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .px(px(18.0))
                            .py(px(10.0))
                            .rounded(px(10.0))
                            .bg(theme.accent)
                            .text_color(theme.primary_foreground)
                            .child("松开传到被控机（落点目录，桌面兜底）"),
                    ),
            )
        })
        .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
            view.handle_mouse_move(event.position, cx);
        }))
        .on_scroll(cx.listener(|view, event: &ScrollEvent, _, cx| {
            handle_scroll(view, event, cx);
        }))
        .on_pinch(cx.listener(|view, event: &PinchEvent, _, cx| {
            handle_pinch(view, event, cx);
        }))
        .on_key_down(
            cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                view.handle_key_down(event, window, cx);
            }),
        )
        .on_key_up(
            cx.listener(|view, event: &gpui_kit::KeyUpEvent, window, cx| {
                view.handle_key_up(event, window, cx);
            }),
        )
        .on_modifiers_changed(cx.listener(
            |view, event: &gpui_kit::ModifiersChangedEvent, window, cx| {
                view.handle_modifiers_changed(event, window, cx);
            },
        ));

    for mouse_button in MouseButton::all() {
        area = area
            .on_mouse_down(
                mouse_button,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    // 若存在任何打开的顶栏浮层（含页签右键菜单）或控制中心菜单，首次点击画布仅收起浮层并归还焦点，
                    // 绝不把点击穿透发送给远端桌面造成误点！
                    if view.dismiss_open_menus_with_focus(window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if view.fullscreen_hud.dismiss_transient_reveal() {
                        cx.notify();
                    }
                    view.restore_canvas_capture_state(window, cx);
                    view.handle_mouse_button(event.button, KeyState::Pressed, event.position, cx);
                }),
            )
            .on_mouse_up(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| {
                    view.handle_mouse_button(event.button, KeyState::Released, event.position, cx);
                }),
            )
            .on_mouse_up_out(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| {
                    view.handle_mouse_button_out(event.button, event.position, cx);
                }),
            );
    }

    area.into_any_element()
}

/// 将当前光标裁决与位图推送给独立光标实体；实体内部去重，仅变化时重绘。
///
/// 调用点：会话渲染（形状/裁决/几何变化）与鼠标移动（仅位置变化）。
/// 鼠标移动路径只走这里、不再 `cx.notify()` 会话视图，光标位置因此
/// 不等视频帧与整视图重渲染，形状仍为远端位图。
pub(crate) fn push_cursor_overlay(
    view: &mut RemoteSessionView,
    scale_factor: f32,
    cx: &mut Context<RemoteSessionView>,
) {
    // 鼠标移动路径不经整视图渲染，必须先同步桥接光标快照（形状位图/代次），
    // 否则叠加实体会用陈旧形状甚至上一代位图。
    view.sync_cursor_snapshot_from_bridge(cx);
    let decision = view.resolve_cursor_render_decision();
    view.last_cursor_decision = decision;
    let state = decision.overlay.and_then(|placement| {
        view.cursor_overlay
            .current_image_with_flag()
            .map(|(image, painted_flag)| CursorOverlayState {
                image,
                painted_flag,
                metrics: view.cursor_overlay.metrics(),
                placement,
                pointer_local: view.local_pointer_canvas,
                resolution: view.effective_resolution(),
                scale_mode: view.scale_mode,
                native_scroll: view.native_scroll,
                scale_factor,
            })
    });
    let cursor_view = view.cursor_view.clone();
    cursor_view.update(cx, |overlay, cx| overlay.set_state(state, cx));
}

/// 处理滚轮事件：阻断弹层打开时严格隔离不透传；1:1 溢出模式下按住 `Alt` 平移本地视口，其余情况透传可靠滚轮事件。
fn handle_scroll(
    view: &mut RemoteSessionView,
    event: &ScrollEvent,
    cx: &mut Context<RemoteSessionView>,
) {
    if view.has_blocking_overlay() {
        return;
    }
    let resolution = view.effective_resolution();
    if view.scale_mode == ScaleMode::NativeOneToOne
        && event.modifiers.alt
        && let Some(bounds) = view.canvas_bounds
    {
        let (mut dx, mut dy) = match event.delta {
            ScrollDelta::Lines(delta) => (
                delta.x * WHEEL_PIXELS_PER_NOTCH,
                delta.y * WHEEL_PIXELS_PER_NOTCH,
            ),
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
        };
        if event.modifiers.shift && dx == 0.0 {
            dx = dy;
            dy = 0.0;
        }
        let next = ViewportGeometry::clamp_native_scroll_with_scale(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            resolution.0,
            resolution.1,
            view.window_scale_factor,
            (view.native_scroll.0 - dx, view.native_scroll.1 - dy),
        );
        if next != view.native_scroll {
            view.native_scroll = next;
            cx.notify();
        }
        cx.stop_propagation();
        return;
    }

    if !view.can_control_remote() {
        return;
    }
    let scale = view.bridge.wheel_system_scroll_scale();
    let events = view.input_bridge.on_scroll_with_scale(
        event.delta,
        event.modifiers,
        view.snapshot.access_mode,
        view.is_streaming(),
        scale,
    );
    for item in events {
        let _ = view.bridge.send_reliable_input(item);
    }
    // 合法远控滚轮即使因余量不足暂未发包，也必须消费事件，防止小幅滚动同时带动本地父容器。
    cx.stop_propagation();
}

/// 处理笔记本触摸板双指捏合缩放手势：先同步远端指针位置以锚定缩放中心，再透传 `Ctrl + 高精度滚轮` 序列。
fn handle_pinch(
    view: &mut RemoteSessionView,
    event: &PinchEvent,
    cx: &mut Context<RemoteSessionView>,
) {
    if !view.can_control_remote() || view.has_blocking_overlay() {
        return;
    }
    if matches!(
        event.phase,
        gpui_kit::TouchPhase::Started | gpui_kit::TouchPhase::Moved
    ) && let Some(coord) = map_window_point(view, event.position)
        && let Some(allowed) = view
            .input_bridge
            .on_mouse_move(coord, view.snapshot.access_mode)
    {
        let display_id = view.snapshot.active_display_id.unwrap_or(0);
        let _ = view
            .bridge
            .send_mouse_move(display_id, allowed.x, allowed.y);
    }
    let events = view.input_bridge.on_pinch(
        event.delta,
        event.phase,
        view.snapshot.access_mode,
        view.is_streaming(),
    );
    if !events.is_empty() {
        for item in events {
            let _ = view.bridge.send_reliable_input(item);
        }
        cx.stop_propagation();
    }
}

/// 将屏幕像素点结合当前画布几何（含 DPI 缩放因子）映射为协议归一化坐标，供点击与移动事件复用。
pub fn map_window_point(
    view: &RemoteSessionView,
    position: Point<Pixels>,
) -> Option<NormalizedCoord> {
    let bounds = view.canvas_bounds?;
    let resolution = view.effective_resolution();
    let geometry = ViewportGeometry::new_with_scale_factor(
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
        resolution.0,
        resolution.1,
        view.scale_mode,
        view.window_scale_factor,
    );
    let geometry = if view.scale_mode == ScaleMode::NativeOneToOne {
        geometry.with_native_scroll(view.native_scroll)
    } else {
        geometry
    };
    geometry.map_to_normalized(
        f32::from(position.x - bounds.origin.x),
        f32::from(position.y - bounds.origin.y),
    )
}

/// 包装外部鼠标按钮映射到协议按钮的辅助导出，供点击释放逻辑调用。
pub fn protocol_mouse_button(button: MouseButton) -> nndesk_application::MouseButton {
    map_mouse_button(button)
}
