//! NNDesk 无头被控端与 Windows Session 0 系统服务可执行入口。
//!
//! @author kongweiguang

use std::process::ExitCode;

use tracing::error;
use tracing_subscriber::EnvFilter;

/// 首行接入跨进程状态自愈看门狗早退入口，随后锁定 Windows `PerMonitorV2` DPI 感知、
/// 支持 `--version`/`-V` 快速版本查询，并执行无头宿主或系统服务生命周期。
fn main() -> ExitCode {
    if let Some(code) = nndesk_infrastructure::maybe_run_state_watchdog_from_args() {
        return code;
    }
    if let Some(code) = nndesk_media::maybe_run_codec_probe_child_from_args() {
        return code;
    }
    nndesk_infrastructure::enable_per_monitor_dpi_awareness();

    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("nndesk-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    init_tracing();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match nndesk_host::parse_cli_args(args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("参数解析失败：{err}\n\n{}", nndesk_host::format_usage());
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = nndesk_host::execute_cli(options) {
        error!("nndesk-host 退出：{err}");
        eprintln!("nndesk-host 启动或运行失败：{err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// 初始化日志：默认 `info`（支持 `RUST_LOG` 覆写），同时落文件到
/// 服务数据根 `logs/nndesk-host.log`（服务进程无控制台，采集诊断
/// 必须可导出；追加写入不截断上一轮，超过 5MB 启动时轮转保留 `.old`/`.old.1` 两代），失败回退控制台。
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let log_path = nndesk_infrastructure::DataDirLayout::resolve_default()
        .ok()
        .map(|layout| layout.root().join("logs").join("nndesk-host.log"));
    let file = log_path.as_ref().and_then(|path| {
        let dir = path.parent()?;
        std::fs::create_dir_all(dir).ok()?;
        if std::fs::metadata(path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
            let _ = std::fs::rename(dir.join("nndesk-host.log.old"), dir.join("nndesk-host.log.old.1"));
            let _ = std::fs::rename(path, dir.join("nndesk-host.log.old"));
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    match file {
        Some(file) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
        }
        None => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
}
