//! 无头被控端与系统服务单会话文件访问安全边界守卫（`HostFileAccessGuard`）与跨进程视口账本控制器工厂。
//!
//! 根因设计（#86 P0-6 / P0-7 / P0-8 / P0-9）：
//! - 严格区分 `TrustedOwner`（同账号免密 `TrustedPeerKey` / 无人值守密码）与 `AssistPin`（临时 6 位协助 PIN）；
//! - Windows `LocalSystem` 服务模式与桌面端一致不收敛文件根目录（全盘可访问），仅硬性拉黑 NNDesk `DataDirLayout`
//!   （`vault.toml`、`vault.key`、`settings.toml`、`devices.sqlite` 等密钥凭证目录）；
//! - 兼容隔离回环测试将 `download_dir` 置于临时 `config_root/downloads` 的目录布局，同时零妥协拦截根内敏感密钥与配置文件；
//! - 构造绑定跨进程共享账本路径的 `HostViewportFitController`（`HostService` 或 `UserWorker`），冷启动立即自愈残留窗口与交接状态。
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

use nndesk_application::{AuthMethod, ports::system::HostPowerControlPort};
use nndesk_infrastructure::{
    DataDirLayout, FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy,
    HostViewportFitController, OwnerKind, collect_default_forbidden_roots,
    create_host_power_control, is_path_within_root, resolve_shared_viewport_ledger_path,
};
use tracing::warn;

/// 检测当前进程是否运行于 Windows `LocalSystem` 等系统特权服务令牌下。
/// 仅当进程令牌 SID 为真实交互登录用户（`S-1-5-21-...` / `S-1-12-1-...`）时返回 `false`；
/// 查询失败或系统/服务账户一律按系统服务处理（文件守卫保守侧）。
pub fn detect_is_system_service_process() -> bool {
    #[cfg(windows)]
    {
        !current_process_is_interactive_user()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
fn current_process_is_interactive_user() -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, LocalFree},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut raw_token: HANDLE = core::ptr::null_mut();
    // SAFETY: 打开当前进程只读查询令牌，成功后在本函数内关闭。
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
    if ok == 0 || raw_token.is_null() {
        return false;
    }
    let mut needed = 0u32;
    // SAFETY: 首次传空缓冲区探测 `TOKEN_USER` 所需字节数。
    unsafe {
        let _ = GetTokenInformation(raw_token, TokenUser, core::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 || needed > 4096 {
        // SAFETY: 关闭上方成功打开的令牌句柄。
        unsafe { CloseHandle(raw_token) };
        return false;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` 容量等于 `needed`，令牌句柄有效。
    let ok = unsafe {
        GetTokenInformation(
            raw_token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    // SAFETY: 关闭上方成功打开的令牌句柄。
    unsafe { CloseHandle(raw_token) };
    if ok == 0 {
        return false;
    }
    // SAFETY: `GetTokenInformation(TokenUser)` 成功后缓冲区起始即为有效 `TOKEN_USER`。
    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_wide_ptr: *mut u16 = core::ptr::null_mut();
    // SAFETY: `token_user.User.Sid` 有效，转换出的字符串缓冲通过 `LocalFree` 释放。
    let conv_ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wide_ptr) };
    if conv_ok == 0 || sid_wide_ptr.is_null() {
        return false;
    }
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` 返回以 NUL 结尾的宽字符串。
    unsafe {
        while *sid_wide_ptr.add(len) != 0 && len < 256 {
            len += 1;
        }
    }
    // SAFETY: `sid_wide_ptr[..len]` 在 `LocalFree` 前有效。
    let sid = String::from_utf16_lossy(unsafe { core::slice::from_raw_parts(sid_wide_ptr, len) });
    // SAFETY: 释放由 `ConvertSidToStringSidW` 分配的本地堆内存。
    unsafe {
        let _ = LocalFree(sid_wide_ptr.cast());
    }
    let upper = sid.to_ascii_uppercase();
    let parts: Vec<&str> = upper.split('-').collect();
    (upper.starts_with("S-1-5-21-") && parts.len() >= 8)
        || (upper.starts_with("S-1-12-1-") && parts.len() >= 7)
}

/// 检测当前无头宿主进程是否真正具备高权限输入注入能力（`SYSTEM` 完整性级别或 `uiAccess=true`）。
///
/// 设计原因：仅凭进程运行于 `nndesk-host` 无头形态并不代表已获 `SYSTEM / uiAccess` 权限；
/// 如实读取当前进程令牌信息可防止主控端被误导回执「已运行于系统服务高权限模式」并错误清除 UIPI 阻断态。
pub fn detect_has_elevated_input_privilege() -> bool {
    #[cfg(windows)]
    {
        matches!(
            nndesk_media::input::win_sendinput::current_process_privilege(),
            Some((_, priv_info))
                if priv_info.integrity_rid
                    >= nndesk_media::input::win_sendinput::SECURITY_MANDATORY_SYSTEM_RID
                    || priv_info.ui_access
        )
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 将鉴权方式映射为文件系统信任等级（同账号免密与无人值守机主为 `TrustedOwner`，临时协助码为 `AssistPin`）。
pub const fn map_auth_to_file_trust(auth_method: AuthMethod) -> FileSessionTrust {
    match auth_method {
        AuthMethod::TrustedPeerKey | AuthMethod::UnattendedPassword => {
            FileSessionTrust::TrustedOwner
        }
        AuthMethod::TemporaryPin => FileSessionTrust::AssistPin,
    }
}

/// 为单条无头/服务被控会话构造 `HostFileAccessGuard`（支持剪贴板 Offer 显式单文件白名单与符号链接防逃逸）。
pub fn build_headless_file_access_guard(
    explicit_config_root: Option<&Path>,
    download_dir: &Path,
    is_system_service: bool,
    auth_method: AuthMethod,
    allow_assist_file_transfer: bool,
) -> Arc<HostFileAccessGuard> {
    let resolved_root = explicit_config_root
        .map(Path::to_path_buf)
        .or_else(|| {
            DataDirLayout::resolve_default()
                .ok()
                .map(|l| l.root().to_path_buf())
        })
        .unwrap_or_else(|| download_dir.join(".nndesk-protected"));
    let session_trust = map_auth_to_file_trust(auth_method);

    if !is_path_within_root(download_dir, &resolved_root) {
        return Arc::new(HostFileAccessGuard::for_current_host(
            &resolved_root,
            is_system_service,
            session_trust,
            allow_assist_file_transfer,
        ));
    }

    let forbidden_roots: Vec<_> = collect_default_forbidden_roots(&resolved_root)
        .into_iter()
        .filter(|root| {
            !is_path_within_root(root, &resolved_root) || !is_path_within_root(&resolved_root, root)
        })
        .collect();
    // 系统服务模式与桌面端一致：不收敛允许根，全盘可访问，仅 nnDesk 自身目录黑名单生效。
    let _ = is_system_service;
    Arc::new(
        HostFileAccessGuard::with_policy(HostFileAccessPolicy {
            forbidden_roots,
            allowed_roots: None,
            session_trust,
            allow_assist_file_transfer,
        })
        .with_config_download_exception(&resolved_root, download_dir),
    )
}

/// 构造绑定跨进程共享视口账本路径的无头/系统服务 `HostPowerControlPort` 与 `HostViewportFitController`，
/// 并在非回环生产态立即执行 `ViewportLedger` 冷启动自愈（平滑接手桌面端 `handoff_pending` 账本或恢复崩溃残留窗口）。
pub fn create_headless_power_and_viewport_control(
    config_root: &Path,
    owner_kind: OwnerKind,
    loopback_only: bool,
) -> (
    Arc<dyn HostPowerControlPort>,
    Arc<HostViewportFitController>,
) {
    let ledger_path = resolve_shared_viewport_ledger_path(Some(config_root)).ok();

    #[cfg(windows)]
    let (power, controller): (
        Arc<dyn HostPowerControlPort>,
        Arc<HostViewportFitController>,
    ) = {
        let ctrl = Arc::new(HostViewportFitController::for_owner(
            owner_kind,
            ledger_path,
        ));
        let adapter = nndesk_infrastructure::SystemControlAdapter::system()
            .with_viewport_fit_controller(Arc::clone(&ctrl));
        (Arc::new(adapter), ctrl)
    };

    #[cfg(target_os = "macos")]
    let (power, controller): (
        Arc<dyn HostPowerControlPort>,
        Arc<HostViewportFitController>,
    ) = {
        let ctrl = Arc::new(HostViewportFitController::for_owner(
            owner_kind,
            ledger_path,
        ));
        let adapter = nndesk_infrastructure::MacPowerControl::new()
            .with_viewport_fit_controller(Arc::clone(&ctrl))
            .with_privacy_exclusion_synchronizer(
                Arc::new(|window_ids| {
                    nndesk_media::set_global_excluded_windows(window_ids)
                        .map(|_| ())
                        .map_err(|err| nndesk_infrastructure::InfraError::InvalidInput {
                            field: "privacy_exclusion",
                            reason: err.to_string(),
                        })
                }),
                true,
            );
        (Arc::new(adapter), ctrl)
    };

    #[cfg(not(any(windows, target_os = "macos")))]
    let (power, controller): (
        Arc<dyn HostPowerControlPort>,
        Arc<HostViewportFitController>,
    ) = {
        let ctrl = Arc::new(HostViewportFitController::for_owner(
            owner_kind,
            ledger_path,
        ));
        (create_host_power_control(), ctrl)
    };

    if !loopback_only {
        nndesk_infrastructure::configure_global_state_watchdog_dir(config_root.to_path_buf());
        if let Err(err) = controller.startup_self_heal() {
            warn!("无头被控端启动自检恢复活动窗口视口自适应账本失败：{err}");
        }
    }
    let _ = create_host_power_control;
    (power, controller)
}
