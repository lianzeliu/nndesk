//! 应用层被控端媒体管线启动失败统一诊断格式化与重复前缀剥离回归测试。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError, format_host_media_start_failure, is_graphics_capture_unsupported_reason,
    is_windows_access_denied_reason, strip_redundant_media_error_prefix,
};

/// 验证重复嵌套的媒体错误前缀被彻底剥离，不再产生“被控端媒体管线启动失败：媒体管线错误：…”拼接。
#[test]
fn strip_redundant_media_error_prefix_cleans_nested_wrappers() {
    let nested = "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败 (0x887A0004)";
    assert_eq!(
        strip_redundant_media_error_prefix(nested),
        "D3D11CreateDevice 失败 (0x887A0004)"
    );
    assert_eq!(
        strip_redundant_media_error_prefix("媒体管线错误：自定义编码异常"),
        "自定义编码异常"
    );
}

/// 验证 Issue #2 的 `0x887A0004` / `D3D11CreateDevice` 报错被转换为清晰可读中文说明，
/// 且锁屏 `0x80070005`、无活跃显示输出与普通错误均按单一真值分类。
#[test]
fn format_host_media_start_failure_classifies_known_root_causes() {
    let d3d_err = AppError::Media(
        "D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)".to_owned(),
    );
    assert!(is_graphics_capture_unsupported_reason(&d3d_err.to_string()));
    let formatted_d3d = format_host_media_start_failure(&d3d_err);
    assert!(formatted_d3d.contains("0x887A0004"));
    assert!(formatted_d3d.contains("显卡驱动"));
    assert!(!formatted_d3d.contains("媒体管线错误："));

    let uac_err =
        AppError::Media("DuplicateOutput 失败：Access is denied. (0x80070005)".to_owned());
    assert!(is_windows_access_denied_reason(&uac_err.to_string()));
    let formatted_uac = format_host_media_start_failure(&uac_err);
    assert!(formatted_uac.contains("0x80070005"));
    assert!(formatted_uac.contains("后台系统服务"));

    let no_display = AppError::Media("未检测到任何活跃的桌面 DXGI 显示器".to_owned());
    let formatted_headless = format_host_media_start_failure(&no_display);
    assert!(formatted_headless.contains("虚拟屏"));

    // 拓扑切换后 DuplicateOutput 持续 E_INVALIDARG 必须归类为可回退标准路径/GDI，不得直接断会话。
    let invalid_arg = AppError::Media("DuplicateOutput 失败：参数错误。(0x80070057)".to_owned());
    assert!(is_graphics_capture_unsupported_reason(
        &invalid_arg.to_string()
    ));
    assert!(!is_windows_access_denied_reason(&invalid_arg.to_string()));

    let generic = AppError::Media("编码器队列已满".to_owned());
    let formatted_generic = format_host_media_start_failure(&generic);
    assert_eq!(formatted_generic, "被控端媒体管线启动失败：编码器队列已满");
}
