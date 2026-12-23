//! 无头被控端运行模式分发器：衔接 CLI 选项、Windows SCM 服务、Session 0 监管器与信号优雅停机。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AppError, AudioEndpointPort, ShutdownDeadline, ports::media::VirtualDisplayPort,
};
use nndesk_infrastructure::{
    DataDirLayout, InfraError, LocalSealedKeyFileProvider, ServiceDispatchHooks,
    SystemVirtualDisplayPort, WindowsServiceConfig, WindowsSessionSupervisorBackend,
    create_audio_endpoint_port, find_bundled_vdd_dir, install_or_update_windows_service,
    run_windows_service_dispatcher, setup_bundled_vdd_driver, setup_steam_virtual_audio,
    start_windows_service, stop_windows_service, uninstall_managed_vdd_driver,
    uninstall_windows_service, virtual_display_state_path,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    cli::{HostCliOptions, HostRunMode, format_usage},
    control_ipc::{default_control_pipe_name, run_host_control_pipe_server},
    headless_host::{HeadlessHostConfig, HeadlessHostRuntime},
    supervisor::{Session0Supervisor, SupervisorConfig},
};

const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);

/// RAII 虚拟显示器与默认麦克风联合还原守卫：确保任何提前退出或 panic 展开路径都会强制还原显示与录音端点。
pub struct VirtualDisplayRestoreGuard {
    virtual_display: Arc<dyn VirtualDisplayPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
}

impl VirtualDisplayRestoreGuard {
    /// 绑定需要兜底还原的虚拟显示器端口实例。
    pub fn new(virtual_display: Arc<dyn VirtualDisplayPort>) -> Self {
        Self {
            virtual_display,
            audio_endpoint: None,
        }
    }

    /// 额外绑定需要兜底还原的系统默认麦克风端口。
    pub fn with_audio_endpoint(mut self, audio_endpoint: Arc<dyn AudioEndpointPort>) -> Self {
        self.audio_endpoint = Some(audio_endpoint);
        self
    }
}

impl Drop for VirtualDisplayRestoreGuard {
    fn drop(&mut self) {
        if let Err(err) = self.virtual_display.restore_all() {
            warn!("退出守卫还原虚拟显示器拓扑失败：{err}");
        }
        if let Some(ref ep) = self.audio_endpoint
            && let Err(err) = ep.restore_original_default_mic()
        {
            warn!("退出守卫还原系统默认麦克风失败：{err}");
        }
    }
}

/// 根据解析后的 CLI 参数执行对应的无头被控端运行或运维模式。
pub fn execute_cli(options: HostCliOptions) -> Result<(), AppError> {
    if options.disable_hw_codec {
        nndesk_media::set_hardware_codec_disabled_by_cli(true);
    }
    match options.mode.clone() {
        HostRunMode::ShowHelp => {
            println!("{}", format_usage());
            Ok(())
        }
        HostRunMode::InstallService => {
            let mut config = WindowsServiceConfig::for_current_exe(&options.service_name)?;
            let resolved_root = match options.config_root {
                Some(root) => root,
                None if cfg!(windows) => DataDirLayout::resolve_default()?.root().to_path_buf(),
                None => DataDirLayout::resolve_default()?.root().to_path_buf(),
            };
            unlock_legacy_host_dir(&resolved_root);
            config.config_root = Some(resolved_root);
            install_or_update_windows_service(&config)?;
            info!(
                service = %config.service_name,
                config_root = ?config.config_root,
                "Windows 宿主服务已安装并启动"
            );
            Ok(())
        }
        HostRunMode::UninstallService => {
            uninstall_windows_service(&options.service_name)?;
            info!(service = %options.service_name, "Windows 宿主服务已卸载");
            Ok(())
        }
        HostRunMode::StartService => {
            start_windows_service(&options.service_name)?;
            info!(service = %options.service_name, "Windows 宿主服务已启动");
            Ok(())
        }
        HostRunMode::StopService => {
            stop_windows_service(&options.service_name)?;
            info!(service = %options.service_name, "Windows 宿主服务已停止");
            Ok(())
        }
        HostRunMode::SetupVdd { driver_dir } => {
            let resolved_dir = match driver_dir {
                Some(dir) => dir,
                None => find_bundled_vdd_dir().ok_or_else(|| {
                    AppError::from(InfraError::InvalidInput {
                        field: "driver_dir",
                        reason: "未在安装目录同级 drivers\\vdd 下找到随包虚拟显示器驱动".to_owned(),
                    })
                })?,
            };
            let summary = setup_bundled_vdd_driver(&resolved_dir)?;
            info!(driver_dir = %resolved_dir.display(), %summary, "虚拟显示器驱动安装/修复完成");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::UninstallVdd => {
            let summary = uninstall_managed_vdd_driver()?;
            info!(%summary, "托管虚拟显示器驱动卸载流程完成");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::SetupSteamAudio => {
            let summary = setup_steam_virtual_audio()?;
            info!(%summary, "Steam 虚拟音频驱动启用流程完成");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::RunConsole => run_headless_until_signal(options, None, None, false),
        HostRunMode::RunWorker {
            session_id,
            desktop,
        } => {
            nndesk_infrastructure::platform::clipboard_files::enable_windows_service_clipboard_probe();
            let _com_sec_guard =
                match nndesk_infrastructure::platform::configure_service_worker_com_security() {
                    Ok(guard) => Some(guard),
                    Err(err) => {
                        warn!("初始化 Worker 交互式 COM 安全策略失败（不影响主流程）：{err}");
                        None
                    }
                };
            run_headless_until_signal(options, session_id, desktop, true)
        }
        HostRunMode::RunService => run_windows_service_mode(options),
    }
}

/// 解析本次启动应使用的 `DataDirLayout`（桌面与服务共用主程序目录 `.nndesk`）。
/// 旧版 `.nndesk/host` 独立副本曾被 ACL 锁定仅 SYSTEM+管理员；共用配置后不再使用，
/// 安装时重置其权限继承，用户可自行删除（不自动清理）。
fn unlock_legacy_host_dir(shared_root: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let legacy = shared_root.join("host");
        if legacy.is_dir() {
            let system_root = std::env::var_os("SystemRoot")
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
            let _ = std::process::Command::new(system_root.join("System32").join("icacls.exe"))
                .arg(&legacy)
                .args(["/reset", "/T", "/C", "/Q"])
                .creation_flags(0x0800_0000)
                .output();
        }
    }
    #[cfg(not(windows))]
    let _ = shared_root;
}

pub fn resolve_layout(options: &HostCliOptions) -> Result<DataDirLayout, AppError> {
    match &options.config_root {
        Some(root) => {
            // 旧服务注册命令行可能仍指向 `.nndesk/host` 独立副本：归一到共用 `.nndesk`。
            let shared = if root.file_name().is_some_and(|name| name == "host")
                && root
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .is_some_and(|name| name == ".nndesk" || name == ".nndesk-dev")
            {
                root.parent().expect("已校验父目录存在").to_path_buf()
            } else {
                root.clone()
            };
            Ok(DataDirLayout::from_root(shared)?)
        }
        None => Ok(DataDirLayout::resolve_default()?),
    }
}

fn run_headless_until_signal(
    options: HostCliOptions,
    worker_session_id: Option<u32>,
    worker_desktop: Option<String>,
    is_service_worker: bool,
) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let rt = build_tokio_runtime()?;
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    if !options.loopback_only {
        let recovery = if is_service_worker && cfg!(windows) {
            sys_vdisp.service_worker_startup_self_heal()
        } else {
            sys_vdisp.startup_self_heal()
        };
        if let Err(err) = recovery {
            warn!("无头被控端启动自检还原历史虚拟显示器状态失败：{err}");
        }
    }
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::clone(&sys_vdisp) as Arc<dyn VirtualDisplayPort>;
    let audio_endpoint = create_audio_endpoint_port(layout.root());
    if !options.loopback_only {
        let _ = audio_endpoint.recover_stale_endpoint_on_startup();
    }
    let _restore_guard = VirtualDisplayRestoreGuard::new(Arc::clone(&virtual_display))
        .with_audio_endpoint(Arc::clone(&audio_endpoint));

    rt.block_on(async move {
        if let Some(sid) = worker_session_id {
            info!(
                session_id = sid,
                desktop = worker_desktop.as_deref().unwrap_or("winsta0\\default"),
                "交互式用户会话 Worker 进程启动"
            );
        }
        let mut cfg = HeadlessHostConfig::production(layout.clone(), options.loopback_only);
        if options.disable_hw_codec {
            cfg.prefer_hardware_encoder = false;
            cfg.prefer_vram_zero_copy = false;
        }
        if is_service_worker {
            // 系统服务 Worker 运行在 `LocalSystem` 令牌下，强制使用受目录 ACL 保护的本地密钥文件，
            // 彻底规避每用户 Windows Credential Manager 不可读写导致的 `VaultKeyMismatch`。
            cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
                layout.local_vault_key_path(),
            )));
        }
        cfg.virtual_display = Some(Arc::clone(&virtual_display));
        cfg.system_virtual_display = Some(Arc::clone(&sys_vdisp));
        cfg.audio_endpoint = (!options.loopback_only).then(|| Arc::clone(&audio_endpoint));
        cfg.follow_input_desktop = is_service_worker;
        let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;

        let restart_trigger = CancellationToken::new();
        let control_cancel = CancellationToken::new();
        let control_task = if is_service_worker && !options.loopback_only {
            let host_for_ipc = Arc::clone(&host);
            let restart_for_ipc = restart_trigger.clone();
            let cancel_for_ipc = control_cancel.clone();
            Some(tokio::spawn(async move {
                if let Err(err) = run_host_control_pipe_server(
                    default_control_pipe_name(),
                    host_for_ipc,
                    restart_for_ipc,
                    true,
                    cancel_for_ipc,
                )
                .await
                {
                    warn!("系统服务控制面命名管道退出异常：{err}");
                }
            }))
        } else {
            None
        };

        tokio::select! {
            _ = wait_for_shutdown_signal() => {
                info!("收到停机信号，开始按 ShutdownDeadline 优雅回收无头被控端");
            }
            _ = restart_trigger.cancelled() => {
                info!("控制面请求身份切换重启，开始优雅退出等待 Session 0 监管器无缝拉起新实例");
            }
        }
        control_cancel.cancel();
        if let Some(task) = control_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        host.shutdown(ShutdownDeadline::from_timeout(DEFAULT_SHUTDOWN_TIMEOUT))
            .await
    })
}

fn run_windows_service_mode(options: HostCliOptions) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let exe_path = std::env::current_exe()
        .map_err(|err| AppError::from(InfraError::storage_io("获取服务可执行路径", err)))?;
    let mut base_worker_args = vec![
        "--config-root".to_owned(),
        layout.root().to_string_lossy().into_owned(),
    ];
    if options.loopback_only {
        base_worker_args.push("--loopback-only".to_owned());
    }
    if options.disable_hw_codec {
        base_worker_args.push("--disable-hw-codec".to_owned());
    }

    let backend = Arc::new(WindowsSessionSupervisorBackend::new(
        exe_path.clone(),
        base_worker_args,
    ));
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    if !options.loopback_only
        && let Err(err) = sys_vdisp.startup_self_heal()
    {
        warn!("无头被控端启动自检还原历史虚拟显示器状态失败：{err}");
    }
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::clone(&sys_vdisp) as Arc<dyn VirtualDisplayPort>;
    let audio_endpoint = create_audio_endpoint_port(layout.root());
    let _ = audio_endpoint.recover_stale_endpoint_on_startup();
    let supervisor = Arc::new(
        Session0Supervisor::new(
            backend,
            Arc::clone(&virtual_display),
            SupervisorConfig::default(),
        )
        .with_audio_endpoint(Arc::clone(&audio_endpoint)),
    );

    let stop_cancel = CancellationToken::new();
    let stop_trigger = stop_cancel.clone();
    let wake_handle = supervisor.wake_handle();
    let supervisor_for_body = Arc::clone(&supervisor);
    let vdisp_for_body = Arc::clone(&virtual_display);
    let audio_for_body = Arc::clone(&audio_endpoint);

    let hooks = ServiceDispatchHooks {
        on_stop: Arc::new(move || {
            stop_trigger.cancel();
        }),
        on_session_change: Arc::new(move |event_type| {
            info!(
                event_type,
                "SCM 上报控制台会话变更，立即唤醒 Session 0 监管器"
            );
            wake_handle.notify_one();
        }),
        run_body: Box::new(move || {
            let _restore_guard =
                VirtualDisplayRestoreGuard::new(vdisp_for_body).with_audio_endpoint(audio_for_body);
            let rt = build_tokio_runtime().map_err(|err| InfraError::InvalidInput {
                field: "tokio_runtime",
                reason: err.to_string(),
            })?;
            rt.block_on(async move { supervisor_for_body.run(stop_cancel).await })
                .map_err(|err| InfraError::InvalidInput {
                    field: "session0_supervisor",
                    reason: err.to_string(),
                })
        }),
    };

    // SAS broker 必须在 SCM 服务进程内执行 SendSAS，Worker 直调会被静默丢弃。
    #[cfg(windows)]
    if let Err(err) = nndesk_infrastructure::start_sas_broker_listener() {
        warn!("启动 SAS broker 失败，Ctrl+Alt+Del 可能无效：{err}");
    }

    run_windows_service_dispatcher(&options.service_name, hooks).map_err(|err| {
        error!("Windows SCM 服务运行异常：{err}");
        AppError::from(err)
    })
}

fn build_tokio_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-host")
        .build()
        .map_err(|err| AppError::Internal(format!("初始化 Tokio 运行时失败：{err}")))
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
