//! `nndesk-host` 命令行参数解析与运行模式定义。
//!
//! 支持全部生产与运维模式：
//! - `--run-console`：前台调试与 Linux systemd 服务运行模式；
//! - `--run-service`：Windows SCM 服务控制分发模式；
//! - `--worker`：由 Session 0 服务派生在活跃控制台会话中的交互式采集/输入子进程模式；
//! - `--install-service` / `--uninstall-service`：Windows SCM 服务注册与卸载；
//! - `--setup-vdd` / `--uninstall-vdd` / `--setup-steam-audio`：受控虚拟显示器与 Steam 虚拟声卡驱动运维。
//!
//! @author kongweiguang

use std::path::PathBuf;

use nndesk_infrastructure::NNDESK_SERVICE_NAME;

/// 无头被控端进程运行模式。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostRunMode {
    /// 前台控制台模式（调试或 Linux systemd 托管）。
    RunConsole,
    /// Windows SCM 服务分发模式（Session 0 监管器）。
    RunService,
    /// 交互式用户会话 Worker 模式（由 Session 0 服务拉起）。
    RunWorker {
        session_id: Option<u32>,
        desktop: Option<String>,
    },
    /// 向 Windows SCM 注册自启动宿主服务。
    InstallService,
    /// 停止并卸载已注册的 Windows 宿主服务。
    UninstallService,
    /// 启动已注册的 Windows 宿主服务（不重装）。
    StartService,
    /// 停止 Windows 宿主服务（不卸载）。
    StopService,
    /// 安装或修复随包虚拟显示器驱动，并为配置目录赋予本地标准用户写权限。
    SetupVdd { driver_dir: Option<PathBuf> },
    /// 仅卸载由 NNDesk 托管安装的虚拟显示器驱动（不误删用户自有第三方驱动）。
    UninstallVdd,
    /// 启用本机已安装的 Steam 官方 WHQL 虚拟音频驱动。
    SetupSteamAudio,
    /// 输出命令行帮助信息。
    ShowHelp,
}

/// 经严格解析与校验后的 `nndesk-host` 启动配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostCliOptions {
    pub mode: HostRunMode,
    pub config_root: Option<PathBuf>,
    pub service_name: String,
    pub loopback_only: bool,
    pub disable_hw_codec: bool,
}

impl Default for HostCliOptions {
    fn default() -> Self {
        Self {
            mode: HostRunMode::RunConsole,
            config_root: None,
            service_name: NNDESK_SERVICE_NAME.to_owned(),
            loopback_only: false,
            disable_hw_codec: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingModeTag {
    ShowHelp,
    RunConsole,
    RunService,
    RunWorker,
    InstallService,
    UninstallService,
    StartService,
    StopService,
    SetupVdd,
    UninstallVdd,
    SetupSteamAudio,
}

/// 解析命令行参数列表（不含 `argv[0]`），拒绝未知选项、重复互斥模式及非法会话编号。
pub fn parse_cli_args<I, S>(args: I) -> Result<HostCliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut mode_tag: Option<PendingModeTag> = None;
    let mut config_root: Option<PathBuf> = None;
    let mut service_name = NNDESK_SERVICE_NAME.to_owned();
    let mut loopback_only = false;
    let mut disable_hw_codec = false;
    let mut session_id: Option<u32> = None;
    let mut worker_desktop: Option<String> = None;
    let mut driver_dir: Option<PathBuf> = None;

    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => set_exclusive_tag(&mut mode_tag, PendingModeTag::ShowHelp)?,
            "--run-console" => set_exclusive_tag(&mut mode_tag, PendingModeTag::RunConsole)?,
            "--run-service" => set_exclusive_tag(&mut mode_tag, PendingModeTag::RunService)?,
            "--worker" => set_exclusive_tag(&mut mode_tag, PendingModeTag::RunWorker)?,
            "--install-service" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::InstallService)?;
            }
            "--uninstall-service" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::UninstallService)?;
            }
            "--start-service" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::StartService)?;
            }
            "--stop-service" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::StopService)?;
            }
            "--setup-vdd" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::SetupVdd)?;
            }
            "--uninstall-vdd" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::UninstallVdd)?;
            }
            "--setup-steam-audio" => {
                set_exclusive_tag(&mut mode_tag, PendingModeTag::SetupSteamAudio)?;
            }
            "--driver-dir" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--driver-dir` 缺少目录路径值".to_owned())?;
                if raw.trim().is_empty() {
                    return Err("参数 `--driver-dir` 的目录路径不能为空".to_owned());
                }
                driver_dir = Some(PathBuf::from(raw));
            }
            "--loopback-only" => {
                loopback_only = true;
            }
            "--disable-hw-codec" => {
                disable_hw_codec = true;
            }
            "--config-root" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--config-root` 缺少目录路径值".to_owned())?;
                if raw.trim().is_empty() {
                    return Err("参数 `--config-root` 的目录路径不能为空".to_owned());
                }
                config_root = Some(PathBuf::from(raw));
            }
            "--service-name" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--service-name` 缺少服务名称值".to_owned())?;
                nndesk_infrastructure::validate_service_name(&raw)
                    .map_err(|err| format!("服务名称无效：{err}"))?;
                service_name = raw;
            }
            "--session-id" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--session-id` 缺少会话编号".to_owned())?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|_| format!("`--session-id` 必须为非负整数：{raw}"))?;
                session_id = Some(parsed);
            }
            "--desktop" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "参数 `--desktop` 缺少桌面名称".to_owned())?;
                if raw.trim().is_empty() {
                    return Err("参数 `--desktop` 不能为空".to_owned());
                }
                worker_desktop = Some(raw);
            }
            other => {
                return Err(format!("未知命令行参数：{other}（使用 `--help` 查看用法）"));
            }
        }
    }

    let selected_tag = mode_tag.unwrap_or(PendingModeTag::RunConsole);
    if driver_dir.is_some() && selected_tag != PendingModeTag::SetupVdd {
        return Err("`--driver-dir` 仅可配合 `--setup-vdd` 使用".to_owned());
    }

    let resolved_mode = match selected_tag {
        PendingModeTag::RunWorker => HostRunMode::RunWorker {
            session_id,
            desktop: worker_desktop,
        },
        other => {
            if session_id.is_some() || worker_desktop.is_some() {
                return Err("`--session-id` 与 `--desktop` 仅可配合 `--worker` 使用".to_owned());
            }
            match other {
                PendingModeTag::ShowHelp => HostRunMode::ShowHelp,
                PendingModeTag::RunConsole => HostRunMode::RunConsole,
                PendingModeTag::RunService => HostRunMode::RunService,
                PendingModeTag::InstallService => HostRunMode::InstallService,
                PendingModeTag::UninstallService => HostRunMode::UninstallService,
                PendingModeTag::StartService => HostRunMode::StartService,
                PendingModeTag::StopService => HostRunMode::StopService,
                PendingModeTag::SetupVdd => HostRunMode::SetupVdd { driver_dir },
                PendingModeTag::UninstallVdd => HostRunMode::UninstallVdd,
                PendingModeTag::SetupSteamAudio => HostRunMode::SetupSteamAudio,
                PendingModeTag::RunWorker => unreachable!(),
            }
        }
    };

    Ok(HostCliOptions {
        mode: resolved_mode,
        config_root,
        service_name,
        loopback_only,
        disable_hw_codec,
    })
}

/// 生成供 `--help` 输出的简洁中文使用说明。
pub fn format_usage() -> &'static str {
    "NNDesk 无头被控端与系统服务（nndesk-host）\n\
用法：\n\
  nndesk-host --run-console [--config-root <DIR>] [--loopback-only] [--disable-hw-codec]\n\
  nndesk-host --run-service [--service-name <NAME>] [--config-root <DIR>] [--disable-hw-codec]\n\
  nndesk-host --worker [--session-id <ID>] [--desktop <NAME>] [--config-root <DIR>] [--disable-hw-codec]\n\
  nndesk-host --install-service [--service-name <NAME>] [--config-root <DIR>]\n\
  nndesk-host --uninstall-service [--service-name <NAME>]\n\
  nndesk-host --start-service [--service-name <NAME>]\n\
  nndesk-host --stop-service [--service-name <NAME>]\n\
  nndesk-host --setup-vdd [--driver-dir <DIR>]\n\
  nndesk-host --uninstall-vdd\n\
  nndesk-host --setup-steam-audio\n\
\n\
环境变量：\n\
  NNDESK_DISABLE_HW_CODEC=1    禁用全部硬件编解码探测与创建，强制使用 OpenH264 软件编解码\n"
}

fn set_exclusive_tag(
    slot: &mut Option<PendingModeTag>,
    next: PendingModeTag,
) -> Result<(), String> {
    if let Some(existing) = slot {
        return Err(format!(
            "检测到互斥的运行模式参数：已指定 {existing:?}，无法同时指定 {next:?}"
        ));
    }
    *slot = Some(next);
    Ok(())
}
