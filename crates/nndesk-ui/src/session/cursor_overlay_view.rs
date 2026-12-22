//! 独立光标叠加实体：远端形状 + 本地位置即时绘制，与视频画布解耦。
//!
//! 设计原因：此前光标与整幅视频画在同一 `canvas` 里，鼠标每次移动都对
//! `RemoteSessionView` 调用 `cx.notify()`，触发整视图重建元素树与整帧
//! `paint_image`，光标位置被视频帧的呈现节奏拖住，表现为延迟与飘。
//! 移动端光标是独立叠加层、位置纯本地状态，故不飘。桌面端照此拆分：
//! 光标单独成实体，鼠标移动只更新本实体并 `notify` 它自己，会话视图
//! 与视频画布不重渲染；形状仍取远端位图（I 型/手型等反馈保留），
//! 位置不等网络与视频帧。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::AtomicBool};

use gpui_kit::{
    Bounds, Context, Corners, IntoElement, Render, RenderImage, Window, canvas, div, point,
    prelude::*, px, size,
};
use nndesk_domain::CursorOverlayPlacement;

use crate::session::video_canvas::{ScaleMode, ViewportGeometry, compute_cursor_overlay_bounds_at};

/// 一次光标叠加绘制所需的全部输入，由会话视图在渲染/鼠标移动时推送。
#[derive(Clone)]
pub(crate) struct CursorOverlayState {
    pub(crate) image: Arc<RenderImage>,
    pub(crate) painted_flag: Arc<AtomicBool>,
    /// `(width, height, hotspot_x, hotspot_y)`，与位图同源。
    pub(crate) metrics: (u16, u16, u16, u16),
    pub(crate) placement: CursorOverlayPlacement,
    /// 本地指针在画布内的逻辑像素坐标（`LocalPointer` 放置时使用）。
    pub(crate) pointer_local: Option<(f32, f32)>,
    pub(crate) resolution: (u32, u32),
    pub(crate) scale_mode: ScaleMode,
    pub(crate) native_scroll: (f32, f32),
    pub(crate) scale_factor: f32,
}

impl CursorOverlayState {
    /// 判断两份状态绘制结果是否一致，供实体去重避免无谓重绘。
    fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.image, &other.image)
            && self.metrics == other.metrics
            && self.placement == other.placement
            && self.pointer_local == other.pointer_local
            && self.resolution == other.resolution
            && self.scale_mode == other.scale_mode
            && self.native_scroll == other.native_scroll
            && self.scale_factor == other.scale_factor
    }
}

/// 独立光标叠加视图：只画一枚远端形状光标，铺满画布但不拦截事件。
#[derive(Default)]
pub(crate) struct CursorOverlayView {
    state: Option<CursorOverlayState>,
}

impl CursorOverlayView {
    /// 接收会话视图推送的最新光标状态；仅在绘制结果变化时通知重绘。
    pub(crate) fn set_state(&mut self, next: Option<CursorOverlayState>, cx: &mut Context<Self>) {
        let changed = match (&self.state, &next) {
            (None, None) => false,
            (Some(current), Some(next)) => !current.same_as(next),
            _ => true,
        };
        if changed {
            self.state = next;
            cx.notify();
        }
    }
}

impl Render for CursorOverlayView {
    /// 渲染光标叠加层：几何换算与旧画布内绘制完全一致，仅绘制目标独立。
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.clone();
        div().absolute().inset_0().child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _app| {
                    let Some(state) = state else {
                        return;
                    };
                    let scale_factor = if state.scale_factor.is_finite() && state.scale_factor > 0.0
                    {
                        state.scale_factor
                    } else {
                        window.scale_factor()
                    };
                    let geometry = ViewportGeometry::new_with_scale_factor(
                        f32::from(bounds.size.width),
                        f32::from(bounds.size.height),
                        state.resolution.0,
                        state.resolution.1,
                        state.scale_mode,
                        scale_factor,
                    );
                    let geometry = if state.scale_mode == ScaleMode::NativeOneToOne {
                        geometry.with_native_scroll(state.native_scroll)
                    } else {
                        geometry
                    };
                    let (cw, ch, hx, hy) = state.metrics;
                    let overlay_origin = match state.placement {
                        CursorOverlayPlacement::RemoteNormalized { x_norm, y_norm } => {
                            let (img_x, img_y, img_w, img_h) = geometry.image_bounds();
                            if img_w <= 0.0 || img_h <= 0.0 {
                                None
                            } else {
                                let rel_x = f32::from(x_norm) / 65535.0;
                                let rel_y = f32::from(y_norm) / 65535.0;
                                Some((img_x + rel_x * img_w, img_y + rel_y * img_h))
                            }
                        }
                        CursorOverlayPlacement::LocalPointer => state.pointer_local,
                    };
                    if let Some((px_x, px_y)) = overlay_origin
                        && let Some((cx_px, cy_px, draw_w, draw_h)) =
                            compute_cursor_overlay_bounds_at(
                                &geometry,
                                (px_x, px_y),
                                cw,
                                ch,
                                hx,
                                hy,
                            )
                    {
                        let cursor_bounds = Bounds::new(
                            point(bounds.origin.x + px(cx_px), bounds.origin.y + px(cy_px)),
                            size(px(draw_w), px(draw_h)),
                        );
                        if window
                            .paint_image(
                                bounds,
                                cursor_bounds,
                                Corners::default(),
                                state.image,
                                0,
                                false,
                            )
                            .is_ok()
                        {
                            state
                                .painted_flag
                                .store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                },
            )
            .absolute()
            .inset_0(),
        )
    }
}
