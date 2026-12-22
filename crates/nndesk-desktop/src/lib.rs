//! NNDesk 桌面端唯一组合根库模块：对外暴露 `DesktopRuntime`、`HostRuntimeService`、
//! `LiveViewerSession` 与桌面主启动入口 `run()`，兼顾可执行程序与真实 E2E 环回集成测试。
//!
//! @author kongweiguang

pub mod acceptance_capturer;
pub mod account_sync;
pub mod desktop_prefs;
mod desktop_shortcut;
pub mod device_hygiene;
pub mod file_browser_client;
pub mod host_bulk;
pub mod host_control;
pub mod host_control_os;
pub mod host_ext_handlers;
pub mod host_file_security;
pub mod host_file_transfer_io;
pub mod host_fs_browser;
pub mod host_net_diag;
pub mod host_pumps;
pub mod host_service;
pub mod link_diagnostics_bridge;
#[cfg(target_os = "macos")]
mod mac_window_ops;
pub mod port_forward_runtime;
pub mod runtime;
pub mod server_client;
pub mod service_host_client;
pub mod session_bridge;
pub mod shared_peer;
pub mod single_instance;
pub mod transfer_manager;
pub mod tray;
pub mod ui_bridge;
pub mod viewer_clock_sync;
pub mod viewer_force_relay;
pub mod viewer_pumps;
pub mod viewer_session;
pub mod viewer_virtual_files;
pub mod viewer_wire_seq;
pub mod virtual_clip_bridge;
pub mod win_cursor_lock;
pub mod win_key_hook;
pub mod win_taskbar_identity;
pub mod win_window_ops;
pub mod windowing;

use std::time::Duration;

use nndesk_application::ShutdownDeadline;
use nndesk_infrastructure::DataDirLayout;
use nndesk_transport::TransportEndpoint;
use single_instance::{SingleInstanceGuard, SingleInstanceOutcome};
use tracing::{error, info, warn};

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(6);

/// 初始化结构化日志、校验单实例锁并唤醒已有实例、持有 Windows 安装器检测互斥体、
/// 启动 Tokio 与六层组合根、运行原生 GPUI 窗口并在退出时执行有界优雅回收。
pub fn run(connect_target: Option<String>) {
    let layout = match DataDirLayout::resolve_default() {
        Ok(layout) => layout,
        Err(err) => {
            eprintln!("NNDesk 无法解析数据目录：{err}");
            std::process::exit(1);
        }
    };
    init_tracing(layout.root());

    // 在拉起 Tokio、打开 SQLite 与绑定 Iroh 之前最先执行单实例裁决：
    // 若同数据目录已有实例在运行，直接交接前台激活权并唤醒已有主控制台后安静退出，彻底杜绝双进程抢占。
    // 自重启接管实例（启停服务后由旧实例直拉）：旧实例退出回收可能挂死，
    // 接管等待须远超普通双击的 7 秒，配合旧实例硬退出兜底确保界面回来。
    let takeover = std::env::var_os("NNDESK_RELAUNCH_TAKEOVER").is_some();
    if takeover {
        // SAFETY: 进程刚启动、尚未拉起任何工作线程，移除环境变量无并发风险，
        // 避免后续子进程误继承接管标记。
        unsafe { std::env::remove_var("NNDESK_RELAUNCH_TAKEOVER") };
    }
    let single_instance = match if takeover {
        SingleInstanceGuard::acquire_takeover(layout.root(), Duration::from_secs(60))
    } else {
        SingleInstanceGuard::acquire_or_activate(layout.root(), connect_target.as_deref())
    } {
        Ok(SingleInstanceOutcome::Primary(guard)) => guard,
        Ok(SingleInstanceOutcome::ActivatedExisting { primary_pid }) => {
            info!(
                primary_pid,
                "检测到已有 nnDesk 实例正在运行，已唤醒主控制台窗口，当前重复进程退出"
            );
            return;
        }
        Ok(SingleInstanceOutcome::AlreadyRunningUnreachable) => {
            warn!(
                "检测到已有 nnDesk 实例持有单实例锁但未响应唤醒，为防止配置与连接冲突已放弃重复启动"
            );
            return;
        }
        Err(err) => {
            warn!("初始化单实例保护失败，降级继续启动：{err}");
            // 仅在极端文件系统异常时降级继续，避免阻断用户正常启动。
            return run_without_single_instance(layout, connect_target);
        }
    };

    if !run_as_primary(layout, Some(single_instance), connect_target) {
        std::process::exit(1);
    }
}

/// 极端异常回退路径：当无法在数据目录创建单实例 IPC 文件时仍允许主程序运行。
fn run_without_single_instance(layout: DataDirLayout, connect_target: Option<String>) {
    if !run_as_primary(layout, None, connect_target) {
        std::process::exit(1);
    }
}

/// 作为唯一主实例执行组合根启动、原生 GPUI 事件循环与有界优雅退出回收（返回 `false` 表示启动失败）。
fn run_as_primary(
    layout: DataDirLayout,
    single_instance: Option<SingleInstanceGuard>,
    connect_target: Option<String>,
) -> bool {
    let _installer_mutex_guard = nndesk_infrastructure::acquire_windows_installer_app_mutex();

    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("NNDesk 无法初始化 Tokio 异步运行时：{err}");
            return false;
        }
    };

    // 将组合根异步初始化与退出统一放到 Tokio 工作线程执行，确保主线程始终保持干净 COM 状态供 GPUI STA 初始化。
    let rt_handle = tokio_rt.handle().clone();
    let desktop_runtime = match tokio_rt.block_on(
        tokio_rt
            .spawn(async move { runtime::DesktopRuntime::start(rt_handle, layout, false).await }),
    ) {
        Ok(Ok(rt)) => rt,
        Ok(Err(err)) => {
            error!("NNDesk 桌面端组合根启动失败：{err}");
            eprintln!("NNDesk 桌面端组合根启动失败：{err}");
            return false;
        }
        Err(err) => {
            error!("NNDesk 桌面端组合根初始化任务异常终止：{err}");
            eprintln!("NNDesk 桌面端组合根初始化任务异常终止：{err}");
            return false;
        }
    };

    if let Some(guard) = &single_instance {
        guard.attach_window_command_sender(desktop_runtime.window_command_sender());
    }
    // 桌面快捷方式冷启动：窗口命令通道就绪后投递连接目标，GPUI 命令泵处理时自动发起连接。
    if let Some(target) = connect_target {
        let _ = desktop_runtime
            .window_command_sender()
            .send(runtime::WindowCommand::ConnectTarget(target));
    }

    info!(
        endpoint_id = %desktop_runtime.endpoint.local_endpoint_id().short_label(),
        "NNDesk 桌面端组合根就绪，进入 GPUI 原生事件循环"
    );

    let shutdown_handle = single_instance
        .as_ref()
        .map(SingleInstanceGuard::shutdown_handle);
    windowing::run_native_windows(std::sync::Arc::clone(&desktop_runtime), shutdown_handle);

    // 硬退出兜底：界面已关后退出回收若在无界 await 上挂死，进程不退会挡死
    // 自重启接管实例（主界面消失不回来）。回收预算 6+2 秒，10 秒未退直接强退。
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(10));
        error!("退出回收超时未完成，强制退出进程以释放单实例锁");
        std::process::exit(0);
    });

    if let Some(guard) = &single_instance {
        guard.begin_shutdown();
    }

    let shutdown_deadline = ShutdownDeadline::from_timeout(SHUTDOWN_BUDGET);
    let rt_for_shutdown = std::sync::Arc::clone(&desktop_runtime);
    match tokio_rt
        .block_on(tokio_rt.spawn(async move { rt_for_shutdown.shutdown(shutdown_deadline).await }))
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            error!("NNDesk 退出回收超时或出现异常：{err}");
        }
        Err(err) => {
            error!("NNDesk 退出回收任务异常终止：{err}");
        }
    }
    tokio_rt.shutdown_timeout(Duration::from_secs(2));
    drop(single_instance);
    true
}

/// 初始化日志：优先读取 `RUST_LOG`（默认 `info`），同时落文件到
/// `<配置根>/logs/nndesk.log`（GUI 程序无控制台，诊断日志必须可导出；
/// 超过 5MB 启动时轮转一份 `.old`）。文件打开失败回退控制台。
fn init_tracing(config_root: &std::path::Path) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let log_dir = config_root.join("logs");
    let log_path = log_dir.join("nndesk.log");
    let file = std::fs::create_dir_all(&log_dir).ok().and_then(|()| {
        if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
            let _ = std::fs::rename(&log_path, log_dir.join("nndesk.log.old"));
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok()
    });
    match file {
        Some(file) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
            info!(path = %log_path.display(), "NNDesk 日志文件已启用");
        }
        None => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .try_init();
        }
    }
}
