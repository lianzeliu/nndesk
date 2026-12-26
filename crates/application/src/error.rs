//! 应用层统一错误类型，桥接领域错误、协议错误与各出站端口适配器故障。
//!
//! @author kongweiguang

use nndesk_domain::DomainError;
use nndesk_protocol::ProtocolError;
use thiserror::Error;

/// NNDesk 应用层用例执行与端口调用错误。
#[derive(Debug, Error)]
pub enum AppError {
    /// 透传领域层状态机与不变量错误。
    #[error(transparent)]
    Domain(#[from] DomainError),

    /// 透传线缆协议编解码与边界错误。
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    /// 对端认证失败或凭据被拒绝。
    #[error("鉴权失败：{0}")]
    AuthFailed(String),

    /// 传输层建链、收发或关闭故障。
    #[error("传输层错误：{0}")]
    Transport(String),

    /// 采集、编解码、音频、输入注入或虚拟显示器故障。
    #[error("媒体管线错误：{0}")]
    Media(String),

    /// 设备簿、设置文件或密钥保险库读写故障。
    #[error("存储层错误：{0}")]
    Storage(String),

    /// 目标设备、会话或规则不存在。
    #[error("未找到目标资源：{0}")]
    NotFound(String),

    /// 乐观并发版本（revision）冲突或唯一键冲突。
    #[error("资源冲突：{0}")]
    Conflict(String),

    /// 权限不足（如观看模式下禁止输入，或非服务模式无法穿透 UAC 安全桌面）。
    #[error("权限受限：{0}")]
    PermissionDenied(String),

    /// 操作超过有界截止时间。
    #[error("操作超时：{0}")]
    Timeout(String),

    /// 操作被用户或更高代次会话主动取消。
    #[error("操作已取消：{0}")]
    Cancelled(String),

    /// 非法用例调用状态。
    #[error("当前状态不允许该操作：{0}")]
    InvalidState(String),

    /// 内部未预期故障。
    #[error("内部错误：{0}")]
    Internal(String),
}

/// 判断错误文本是否属于 Windows 锁屏、UAC 安全桌面或非交互会话导致的权限拒绝（`0x80070005`）。
pub fn is_windows_access_denied_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("0x80070005")
        || lower.contains("e_accessdenied")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("access is denied")
        || lower.contains("uac")
        || reason.contains("拒绝访问")
        || reason.contains("安全桌面")
}

/// 判断错误文本是否属于 D3D11 / DXGI 图形接口或特性级别不受支持（`0x887A0004`）引发的采集故障，
/// 或 `DuplicateOutput` 在拓扑切换后持续返回 `E_INVALIDARG`（`0x80070057`）：两者都应让零拷贝管线
/// 回退标准采集路径（DXGI 再失败则降级 GDI），而不是直接终止会话。
pub fn is_graphics_capture_unsupported_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    (lower.contains("duplicateoutput") && lower.contains("0x80070057"))
        || lower.contains("0x887a0004")
        || lower.contains("dxgi_error_unsupported")
        || lower.contains("d3d11createdevice")
        || lower.contains("feature level is not supported")
        || lower.contains("device interface or feature level")
}

/// 循环剥离重复拼接的媒体错误前缀，避免向用户暴露“被控端媒体管线启动失败：媒体管线错误：…”的嵌套文案。
pub fn strip_redundant_media_error_prefix(raw: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "被控端媒体管线启动失败：",
        "被控端媒体管线启动失败:",
        "媒体管线错误：",
        "媒体管线错误:",
    ];
    let mut current = raw.trim();
    loop {
        let mut stripped = false;
        for prefix in PREFIXES {
            if let Some(rest) = current.strip_prefix(prefix) {
                current = rest.trim();
                stripped = true;
                break;
            }
        }
        if !stripped {
            return current;
        }
    }
}

/// 将被控端媒体管线启动失败转换为单一真值、面向用户的可读中文诊断文案。
///
/// 设计原因：桌面内嵌被控端（`nndesk-desktop`）与无头系统服务（`nndesk-host`）共用同一分类规则，
/// 杜绝两处手写漂移、双重错误前缀与向普通用户直接暴露裸英文 COM 异常。
pub fn format_host_media_start_failure(err: &AppError) -> String {
    let raw = err.to_string();
    let clean = strip_redundant_media_error_prefix(&raw);
    if is_windows_access_denied_reason(clean) {
        "被控端屏幕采集被系统拒绝访问（0x80070005）：远端可能正处于息屏锁屏、UAC 安全桌面或非交互会话，请在被控端「设置 → 常规」启用「后台系统服务」后重试".to_owned()
    } else if is_graphics_capture_unsupported_reason(clean) {
        "被控端图形环境或显卡驱动不支持硬件桌面采集（0x887A0004），请检查被控端显卡驱动、避免在受限嵌套远程桌面会话中运行，或更新至最新版本后重试".to_owned()
    } else if clean.contains("未检测到任何活跃的桌面")
        || clean.contains("无可用活跃 DXGI 显示输出")
        || clean.contains("未检测到任何可用的 Windows 显示器")
    {
        "被控端当前未检测到可用显示输出（可能处于息屏或无显示器状态），请点亮远端屏幕或在被控端启用虚拟屏后重试".to_owned()
    } else {
        format!("被控端媒体管线启动失败：{clean}")
    }
}
