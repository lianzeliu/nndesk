//! Windows 系统服务运行态分类与受控 UAC 运维白名单参数回归测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    DriverSetupAction, HOST_INSTALL_SERVICE_ARG, HOST_UNINSTALL_SERVICE_ARG,
    HostServiceRuntimeState, NNDESK_SERVICE_NAME, query_windows_service_status,
};

/// 验证系统服务启停参数严格收敛于固定白名单，且只读状态判定语义准确。
#[test]
fn host_service_admin_actions_and_state_classification_are_strict() {
    assert_eq!(
        DriverSetupAction::InstallHostService.cli_arg(),
        HOST_INSTALL_SERVICE_ARG
    );
    assert_eq!(
        DriverSetupAction::UninstallHostService.cli_arg(),
        HOST_UNINSTALL_SERVICE_ARG
    );
    assert!(HostServiceRuntimeState::Running.is_active_or_starting());
    assert!(HostServiceRuntimeState::StartPending.is_active_or_starting());
    assert!(!HostServiceRuntimeState::Stopped.is_active_or_starting());
    assert!(!HostServiceRuntimeState::NotInstalled.is_active_or_starting());
    assert!(!HostServiceRuntimeState::StopPending.is_active_or_starting());
    assert!(!HostServiceRuntimeState::Unsupported.is_active_or_starting());

    // 只读查询不应触发任何 UAC 或修改动作，在 Windows 与非 Windows 均应合法返回状态。
    let queried = query_windows_service_status(NNDESK_SERVICE_NAME)
        .expect("只读查询服务状态在当前平台应成功返回");
    #[cfg(not(windows))]
    assert_eq!(queried, HostServiceRuntimeState::Unsupported);
    #[cfg(windows)]
    let _ = queried;
}
