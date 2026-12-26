//! 远程桌面会话视图快照可视相等判定、本机显示器规格解析、有效分辨率/计时及轻状态 Toast 辅助实现。
//!
//! 拆离自 `session/lifecycle.rs` 以保持单文件严格 `<= 500` 行高内聚。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{App, Bounds, Context, Pixels, Window};
use nndesk_application::{ViewerSessionSnapshot, ports::media::VirtualDisplaySpec};

use crate::{
    bridge::SessionCommandBridge,
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, resolve_local_display_spec},
        video_canvas::ViewportGeometry,
    },
};

/// 综合桥接注入与当前窗口显示器属性解析真实本机屏幕规格。
pub(crate) fn resolve_window_local_display_spec(
    bridge: &dyn SessionCommandBridge,
    window: &Window,
    cx: &App,
) -> VirtualDisplaySpec {
    let display = window.display(cx);
    let logical_size = display.as_ref().map(|d| {
        let bounds = d.bounds();
        (f32::from(bounds.size.width), f32::from(bounds.size.height))
    });
    let refresh_hz = display
        .as_ref()
        .and_then(|d| d.refresh_interval())
        .and_then(|interval| {
            let secs = interval.as_secs_f64();
            (secs > 0.0).then(|| (1.0 / secs).round() as u16)
        });
    resolve_local_display_spec(
        bridge.local_display_spec(),
        logical_size,
        window.scale_factor(),
        refresh_hz,
    )
}

/// 比较两份 `ViewerSessionSnapshot` 的所有 UI 展示相关字段（含 `PeerCapabilitiesExt` 扩展的硬编/采集后端与抖动指标），
/// 即使路径与性能数值未变，升级阶段变化也要刷新 HUD 后缀与浮层按钮。
pub fn viewer_snapshot_visibly_equal(a: &ViewerSessionSnapshot, b: &ViewerSessionSnapshot) -> bool {
    a.session_id == b.session_id
        && a.generation == b.generation
        && a.phase == b.phase
        && a.target_endpoint == b.target_endpoint
        && a.access_mode == b.access_mode
        && a.profile == b.profile
        && a.negotiated == b.negotiated
        && a.negotiation_revision == b.negotiation_revision
        && a.local_supports_hevc == b.local_supports_hevc
        && a.displays == b.displays
        && a.active_display_id == b.active_display_id
        && a.subscribed_displays == b.subscribed_displays
        && a.force_relay == b.force_relay
        && a.remote_os == b.remote_os
        && a.remote_host_name == b.remote_host_name
        && a.remote_capabilities == b.remote_capabilities
        && a.last_error == b.last_error
        && a.telemetry.path_kind == b.telemetry.path_kind
        && a.telemetry.p2p_upgrade_phase == b.telemetry.p2p_upgrade_phase
        && a.telemetry.rtt_ms == b.telemetry.rtt_ms
        && a.telemetry.jitter_ms == b.telemetry.jitter_ms
        && a.telemetry.e2e_est_ms == b.telemetry.e2e_est_ms
        && a.telemetry.bitrate_kbps == b.telemetry.bitrate_kbps
        && a.telemetry.tx_bitrate_kbps == b.telemetry.tx_bitrate_kbps
        && a.telemetry.width == b.telemetry.width
        && a.telemetry.height == b.telemetry.height
        && a.telemetry.codec == b.telemetry.codec
        && a.telemetry.hw_accelerated == b.telemetry.hw_accelerated
        && a.telemetry.host_hw_encode == b.telemetry.host_hw_encode
        && a.telemetry.capture_backend == b.telemetry.capture_backend
        && a.telemetry.chroma == b.telemetry.chroma
        && a.telemetry.color_depth == b.telemetry.color_depth
        && a.telemetry.remote_addr == b.telemetry.remote_addr
        && a.telemetry.local_addr == b.telemetry.local_addr
        && (a.telemetry.encode_ms * 10.0).round() as i64
            == (b.telemetry.encode_ms * 10.0).round() as i64
        && (a.telemetry.decode_ms * 10.0).round() as i64
            == (b.telemetry.decode_ms * 10.0).round() as i64
        && a.telemetry.fps.round() as i64 == b.telemetry.fps.round() as i64
        && (a.telemetry.packet_loss_pct * 10.0).round() as i64
            == (b.telemetry.packet_loss_pct * 10.0).round() as i64
}

impl RemoteSessionView {
    /// 返回当前有效远端画面分辨率：优先取已解码帧真实尺寸，否则回退到协商/遥测尺寸。
    pub fn effective_resolution(&self) -> (u32, u32) {
        let frame_res = self.frame_store.resolution();
        if frame_res.0 > 0 && frame_res.1 > 0 {
            return frame_res;
        }
        if let Some(neg) = &self.snapshot.negotiated
            && neg.width > 0
            && neg.height > 0
        {
            return (neg.width, neg.height);
        }
        if self.snapshot.telemetry.width > 0 && self.snapshot.telemetry.height > 0 {
            return (
                self.snapshot.telemetry.width,
                self.snapshot.telemetry.height,
            );
        }
        (1920, 1080)
    }

    /// 将当前会话已运行时长格式化为 `HH:MM:SS` 等宽计时字符串。
    pub fn formatted_elapsed(&self) -> String {
        let total = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        let hours = total / 3600;
        let minutes = (total % 3600) / 60;
        let seconds = total % 60;
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }

    /// 更新画布最新逻辑像素边界与 DPI 倍率，钳制 1:1 滚动偏移并在开启自适应窗口时防抖同步远端分辨率。
    pub(crate) fn update_canvas_bounds(
        &mut self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        // 指针本地坐标相对旧画布原点：bounds/DPI 变化时按原点位移平移重算，
        // 平移后落到新画布外则清空，避免光标叠加与 pointer_in_video 用陈旧坐标。
        if let (Some(old), Some((x, y))) = (self.canvas_bounds, self.local_pointer_canvas) {
            let next_x = x + f32::from(old.origin.x - bounds.origin.x);
            let next_y = y + f32::from(old.origin.y - bounds.origin.y);
            self.local_pointer_canvas = if (0.0..=f32::from(bounds.size.width)).contains(&next_x)
                && (0.0..=f32::from(bounds.size.height)).contains(&next_y)
            {
                Some((next_x, next_y))
            } else {
                None
            };
        }
        self.canvas_bounds = Some(bounds);
        self.window_scale_factor = scale_factor;
        let logical_w = f32::from(bounds.size.width);
        let logical_h = f32::from(bounds.size.height);
        let res = self.effective_resolution();
        self.native_scroll = ViewportGeometry::clamp_native_scroll_with_scale(
            logical_w,
            logical_h,
            res.0,
            res.1,
            scale_factor,
            self.native_scroll,
        );
        self.schedule_adaptive_window_resize(logical_w, logical_h, scale_factor, cx);
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 展示短时自动消失的底部轻状态反馈（默认成功态）。
    pub(crate) fn show_banner_note(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Success, message, cx);
    }

    /// 展示短时自动消失的错误/拒绝告警 Toast。
    pub(crate) fn show_error_banner(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Error, message, cx);
    }

    /// 展示携带明确语义色级别的底部轻提示条。
    pub(crate) fn show_banner_with_tone(
        &mut self,
        tone: BannerTone,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.banner_generation = self.banner_generation.saturating_add(1);
        let generation = self.banner_generation;
        self.banner_note = Some((generation, tone, message.into()));
        let duration = if tone == BannerTone::Error {
            Duration::from_millis(3400)
        } else {
            Duration::from_millis(2400)
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .banner_note
                    .as_ref()
                    .is_some_and(|(g, _, _)| *g == generation)
                {
                    view.banner_note = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}
