//! VRAM 零拷贝运行期中段 DXGI 失败降级回归测试：
//! 可降级 DXGI/D3D11 失败必须切 CPU GDI 且不发送致命退出原因，仅降级不可用或不可降级错误才通知会话关闭。
//!
//! @author kongweiguang

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use tokio::sync::watch;

use super::{should_retry_missing_display_transition, try_degrade_vram_capture_failure};
use crate::pipeline::host_runner::{
    MAX_MISSING_DISPLAY_TRANSITION_RETRIES, MAX_MISSING_DISPLAY_TRANSITION_WINDOW,
};

/// 验证确定性 DXGI 不支持错误可透明降级 GDI：更新后端标签且不发送 `fatal_exit`，
/// 确保媒体线程继续 GDI 管线而不会触发宿主 `SessionClosing`。
#[test]
fn vram_unsupported_dxgi_error_degrades_without_fatal_exit() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));
    let mut builder_called = false;

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_UNSUPPORTED (0x887A0004)".to_owned()),
        7,
        &label,
        &fatal_tx,
        |display_id| {
            assert_eq!(display_id, 7);
            builder_called = true;
            Ok(42u32)
        },
    );

    assert_eq!(degraded, Some(42), "可降级 DXGI 失败必须构造 GDI 采集器");
    assert!(builder_called);
    assert_eq!(
        *label.lock().unwrap_or_else(|p| p.into_inner()),
        Some("GDI")
    );
    assert!(
        fatal_rx.borrow().is_none(),
        "成功降级 GDI 时严禁写入 fatal_exit 触发 SessionClosing"
    );
}

/// 验证 GDI 降级构造失败时写入友好致命原因，原始错误码只进入日志，不泄漏给主控端。
#[test]
fn vram_gdi_fallback_failure_emits_friendly_fatal_reason_without_raw_error() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_UNSUPPORTED (0x887A0004)".to_owned()),
        3,
        &label,
        &fatal_tx,
        |_| -> Result<u32, AppError> { Err(AppError::Media("模拟 GDI 不可用".to_owned())) },
    );

    assert!(degraded.is_none());
    assert_eq!(
        *label.lock().unwrap_or_else(|p| p.into_inner()),
        Some("DXGI")
    );
    let reason = fatal_rx
        .borrow()
        .clone()
        .expect("GDI 降级失败必须通知 fatal_exit");
    assert!(
        reason.contains("重新连接"),
        "致命原因应提供面向用户的下一步: {reason}"
    );
    assert!(
        !reason.contains("0x887A0004") && !reason.contains("模拟 GDI 不可用"),
        "原始错误必须只进入 tracing，不得泄漏到 SessionClosing: {reason}"
    );
}

/// 验证锁屏/访问拒绝等不可降级错误不会误降级 GDI，且直接发送不泄漏原始错误的友好原因。
#[test]
fn vram_non_degradable_error_skips_gdi_fallback_and_notifies_safely() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));
    let mut builder_called = false;

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned()),
        0,
        &label,
        &fatal_tx,
        |_| -> Result<u32, AppError> {
            builder_called = true;
            Ok(1)
        },
    );

    assert!(degraded.is_none());
    assert!(!builder_called, "不可降级错误不得尝试 GDI 降级");
    let reason = fatal_rx
        .borrow()
        .clone()
        .expect("不可降级错误仍必须通知 fatal_exit");
    assert!(
        !reason.contains("0x80070005") && !reason.contains("ACCESS_DENIED"),
        "原始错误必须只进入 tracing: {reason}"
    );
}

/// 验证独占超级屏切屏期间旧物理显示器消失（`AppError::NotFound`）享有有界重试窗口，
/// 非 `NotFound` 错误不会误入该退避分支，且耗尽次数预算后返回 `false` 交给上层收敛。
#[test]
fn vram_missing_display_transition_retries_are_bounded_and_scoped_to_not_found() {
    let mut retries = 0;
    let mut retry_since = None;
    let t0 = Instant::now();
    let not_found = AppError::NotFound("未找到 DXGI 显示器 #0".to_owned());
    let access_denied = AppError::Media("DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned());

    assert!(!should_retry_missing_display_transition(
        &access_denied,
        &mut retries,
        &mut retry_since,
        t0,
    ));
    assert_eq!(retries, 0);
    assert_eq!(retry_since, None);

    for expected in 1..=MAX_MISSING_DISPLAY_TRANSITION_RETRIES {
        assert!(should_retry_missing_display_transition(
            &not_found,
            &mut retries,
            &mut retry_since,
            t0 + Duration::from_millis(u64::from(expected - 1) * 50),
        ));
        assert_eq!(retries, expected);
        assert_eq!(retry_since, Some(t0));
    }
    assert!(
        !should_retry_missing_display_transition(
            &not_found,
            &mut retries,
            &mut retry_since,
            t0 + Duration::from_millis(u64::from(MAX_MISSING_DISPLAY_TRANSITION_RETRIES + 1) * 50),
        ),
        "耗尽拓扑切换重试预算后必须停止退避并交由上层收敛"
    );
}

/// 验证即便重试次数尚未耗尽，只要墙钟耗时超过 5 秒上限也必须立即停止重试，
/// 避免单次 DXGI 重建阻塞较长时把退避窗口无限拉长；重置状态后允许建立新窗口。
#[test]
fn vram_missing_display_transition_window_caps_elapsed_wall_clock_without_sleep() {
    let mut retries = 0;
    let mut retry_since = None;
    let t0 = Instant::now();
    let not_found = AppError::NotFound("未找到 DXGI 显示器 #0".to_owned());

    assert!(should_retry_missing_display_transition(
        &not_found,
        &mut retries,
        &mut retry_since,
        t0,
    ));
    assert_eq!(retries, 1);
    assert_eq!(retry_since, Some(t0));

    // 恰好落在墙钟窗口边界（5s）仍允许重试。
    assert!(should_retry_missing_display_transition(
        &not_found,
        &mut retries,
        &mut retry_since,
        t0 + MAX_MISSING_DISPLAY_TRANSITION_WINDOW,
    ));
    assert_eq!(retries, 2);

    // 超过墙钟窗口（5s + 1ms）即使重试次数远低于上限也必须停止。
    assert!(
        !should_retry_missing_display_transition(
            &not_found,
            &mut retries,
            &mut retry_since,
            t0 + MAX_MISSING_DISPLAY_TRANSITION_WINDOW + Duration::from_millis(1),
        ),
        "超过 5 秒墙钟上限后必须终止 NotFound 退避"
    );
    assert_eq!(retries, 2);

    // 收到切屏/帧/Unchanged 复位后可重新获得完整窗口。
    retries = 0;
    retry_since = None;
    let t1 = t0 + MAX_MISSING_DISPLAY_TRANSITION_WINDOW + Duration::from_secs(1);
    assert!(should_retry_missing_display_transition(
        &not_found,
        &mut retries,
        &mut retry_since,
        t1,
    ));
    assert_eq!(retries, 1);
    assert_eq!(retry_since, Some(t1));
}

/// 验证显式切换独占虚拟屏时，`reset_and_update_displays` 允许新虚拟屏合法接管重排后的 `display_id = 0`；
/// 而未重置的普通 `update_displays` 仍保持原有冲突隔离语义，防止意外漂移误点。
#[test]
fn explicit_topology_reset_allows_exclusive_virtual_display_to_reuse_display_id_zero() {
    use nndesk_application::ports::media::DisplayInfo;

    use crate::input::{DesktopRect, DisplayInputTopologyCache, VirtualDesktopBounds};

    let phys = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY1".to_owned(),
        model_name: None,
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 150,
        dpi_scale_percent: 150,
    };
    let virt = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY5".to_owned(),
        model_name: Some("MttVDD".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    };
    let virt_bounds = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    // 普通 update_displays 遇到同 ID 不同设备名仍维持冲突隔离。
    let mut cache = DisplayInputTopologyCache::default();
    cache.update_displays(vec![phys.clone()]);
    cache.update_displays(vec![virt.clone()]);
    assert_eq!(cache.resolve_input_target(0, virt_bounds), None);

    // 显式虚拟屏/独占切换使用 reset_and_update_displays 后，display_id = 0 立即恢复合法坐标解析。
    cache.reset_and_update_displays(vec![virt]);
    assert_eq!(
        cache.resolve_input_target(0, virt_bounds),
        Some(DesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        })
    );

    // 重置后再次遇到普通 update_displays 的未预期设备名切换，仍必须触发冲突隔离，不能永久失效。
    cache.update_displays(vec![phys]);
    assert_eq!(cache.resolve_input_target(0, virt_bounds), None);
}
