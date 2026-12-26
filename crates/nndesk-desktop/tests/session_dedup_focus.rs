//! 本机重复连接同一台机子时切换到已有会话窗口、不新建连接的回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_domain::{AccessMode, StreamProfile};
use nndesk_infrastructure::DataDirLayout;
use nndesk_ui::SessionLaunchRequest;
use tempfile::TempDir;

use nndesk_desktop::runtime::{DesktopRuntime, WindowCommand};

/// 组装一条指向指定 endpoint 的快速连接请求（device_id 为空，模拟快速连接入口）。
fn launch_req(target: &str) -> SessionLaunchRequest {
    SessionLaunchRequest {
        device_id: None,
        target_input: target.to_owned(),
        credential: Some("123456".to_owned()),
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        preferred_display_id: None,
    }
}

/// 同一目标二次 launch 必须返回同一会话、只登记一条，并发聚焦命令而非第二个开窗命令；
/// 不同目标不去重。
#[test]
fn relaunch_same_target_focuses_existing_session_window() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let tmp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf()).expect("layout");
    let desktop = rt
        .block_on(DesktopRuntime::start(rt.handle().clone(), layout, true))
        .expect("start desktop runtime");
    let cmd_rx = desktop
        .take_window_command_receiver()
        .expect("window command rx");

    let target = "dedup_focus_peer_0123456789abcdef";
    let first = desktop
        .launch_viewer_session(launch_req(target))
        .expect("first launch");
    let second = desktop
        .launch_viewer_session(launch_req(target))
        .expect("second launch should focus existing");
    assert_eq!(
        first.session_id(),
        second.session_id(),
        "重复连接同一台必须复用已有会话"
    );
    assert_eq!(desktop.viewer_session_count(), 1, "不得登记第二条会话");

    // 命令序列：先开窗、后聚焦，不出现第二个开窗命令。
    let mut saw_open = false;
    let mut saw_focus = false;
    while let Ok(cmd) = cmd_rx.recv_timeout(Duration::from_millis(500)) {
        match cmd {
            WindowCommand::OpenSessionWindow { session } => {
                assert!(!saw_open, "重复连接不得再发开窗命令");
                assert_eq!(session.session_id(), first.session_id());
                saw_open = true;
            }
            WindowCommand::FocusSessionWindow { session_id } => {
                assert_eq!(session_id, first.session_id());
                saw_focus = true;
            }
            _ => {}
        }
        if saw_open && saw_focus {
            break;
        }
    }
    assert!(saw_open && saw_focus, "应先开窗、重复连接时聚焦已有窗口");

    // 不同目标不去重，照常新建。
    let other = desktop
        .launch_viewer_session(launch_req("dedup_focus_peer_fedcba9876543210"))
        .expect("other target launch");
    assert_ne!(other.session_id(), first.session_id());
    // 首条假目标会话可能已失败进终态被回收，不断言总数。

    rt.block_on(
        desktop.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
            Duration::from_secs(4),
        )),
    )
    .expect("shutdown desktop runtime");
}
