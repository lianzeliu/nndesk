//! NNDesk 桌面端可执行入口，委托给 `nndesk_desktop::run()` 完成全链路组合与事件循环。
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

/// 启动 NNDesk 桌面客户端与内置 P2P 被控端组合根；首行依次接入状态自愈看门狗与跨进程硬件编解码
/// 隔离探针早退入口，随后幂等锁定 `PerMonitorV2` DPI 感知并支持 `--version`/`-V` 与 `--disable-hw-codec`。
fn main() {
    nndesk_infrastructure::run_state_watchdog_and_exit_if_matched();
    nndesk_media::run_codec_probe_child_and_exit_if_matched();
    nndesk_infrastructure::enable_per_monitor_dpi_awareness();

    let args: Vec<String> = std::env::args().skip(1).collect();
    // 桌面快捷方式双击入口：`--connect <自定义 ID 或 EndpointId>` 启动后自动连接该主机；
    // 已有实例运行时经单实例 IPC 转发给已有实例，不开第二个实例。
    let mut connect_target: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--connect" {
            if let Some(target) = iter.next() {
                connect_target = Some(target.clone());
            }
            continue;
        }
        if let Some(target) = arg.strip_prefix("--connect=") {
            connect_target = Some(target.to_owned());
            continue;
        }
        match arg.as_str() {
            "--version" | "-V" => {
                println!("nnDesk {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!(
                    "nnDesk {} - 跨平台低延迟点对点远程桌面客户端与被控端\n\n用法:\n  nnDesk [选项]\n\n选项:\n  -V, --version        输出版本号并退出\n  -h, --help           输出帮助说明并退出\n  --disable-hw-codec   禁用 GPU 硬件编解码探测与加速，强制使用软件编解码\n  --connect <目标>     启动后自动连接指定主机（自定义 ID 或 EndpointId，桌面快捷方式双击入口）\n\n环境变量:\n  NNDESK_DISABLE_HW_CODEC=1  同 --disable-hw-codec",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            "--disable-hw-codec" => {
                nndesk_media::set_hardware_codec_disabled_by_cli(true);
            }
            _ => {}
        }
    }
    nndesk_desktop::run(connect_target);
}
