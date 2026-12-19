//! 桌面端单实例保护与本机唤醒 IPC 回归测试：
//! 覆盖同目录重复启动拦截与前置唤醒、启动前早期唤醒缓冲、退出过渡态无缝接管、
//! 隔离数据目录（`NNDESK_CONFIG_ROOT`）互不干扰、残留 `.ipc` 自愈及伪造令牌拒绝。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream},
    thread,
    time::Duration,
};

use crossbeam_channel::unbounded;
use nndesk_desktop::{
    runtime::WindowCommand,
    single_instance::{SingleInstanceGuard, SingleInstanceOutcome, instance_scope_key},
};
use tempfile::TempDir;

#[test]
fn duplicate_launch_in_same_data_dir_activates_existing_primary_and_delivers_focus_command() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("首次获取单实例锁不应失败")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let second = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("二次启动探测不应返回 IO 错误");

    match second {
        SingleInstanceOutcome::ActivatedExisting { primary_pid } => {
            assert_eq!(primary_pid, std::process::id());
        }
        other => panic!("同目录重复启动应唤醒已有实例，实际得到：{other:?}"),
    }

    let cmd = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("主实例窗口通道应收到前置控制台命令");
    assert!(
        matches!(cmd, WindowCommand::FocusConsoleWindow),
        "唤醒指令必须是 FocusConsoleWindow"
    );

    drop(primary);
    assert!(
        !dir.path().join("nndesk-desktop.instance.ipc").exists(),
        "主实例释放守卫后应清理残留 .ipc 端点文件"
    );
}

#[test]
fn early_wakeup_before_window_channel_attached_is_buffered_and_replayed() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    // 模拟主实例仍在 DesktopRuntime::start() 初始化、尚未绑定 GPUI 窗口命令通道时收到重复启动。
    let second = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("初始化期二次启动唤醒不应失败");
    assert!(matches!(
        second,
        SingleInstanceOutcome::ActivatedExisting { .. }
    ));

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let replayed = rx
        .recv_timeout(Duration::from_millis(500))
        .expect("绑定窗口命令通道后应立即回放启动期缓冲的 FocusConsoleWindow");
    assert!(matches!(replayed, WindowCommand::FocusConsoleWindow));
}

#[test]
fn shutdown_handoff_allows_relaunch_to_take_over_after_primary_exits() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    // 模拟主实例已退出事件循环并处于优雅关闭回收阶段，200ms 后彻底释放锁。
    primary.begin_shutdown();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(primary);
    });

    let relaunched = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(3),
        None,
    )
    .expect("退出交接期间重启探测不应失败");

    releaser.join().expect("旧实例释放线程应正常结束");

    match relaunched {
        SingleInstanceOutcome::Primary(new_guard) => {
            assert!(new_guard.listen_port() > 0);
        }
        other => panic!("旧实例退出后新实例应无缝接管为 Primary，实际得到：{other:?}"),
    }
}

#[test]
fn distinct_data_directories_do_not_collide_for_isolated_acceptance_runs() {
    let dir_a = TempDir::new().expect("创建隔离目录 A");
    let dir_b = TempDir::new().expect("创建隔离目录 B");

    let guard_a = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir_a.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("获取目录 A 单实例锁");
    let guard_b = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir_b.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("获取目录 B 单实例锁");

    assert!(matches!(guard_a, SingleInstanceOutcome::Primary(_)));
    assert!(matches!(guard_b, SingleInstanceOutcome::Primary(_)));
    assert_ne!(
        instance_scope_key(dir_a.path()),
        instance_scope_key(dir_b.path())
    );
}

#[test]
fn stale_ipc_file_is_replaced_cleanly_by_new_primary() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let ipc_path = dir.path().join("nndesk-desktop.instance.ipc");
    fs::write(&ipc_path, "999999 65530 deadbeefdeadbeefdeadbeefdeadbeef\n")
        .expect("写入模拟崩溃遗留的脏 .ipc 文件");

    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("存在脏 .ipc 文件时仍应成功获取锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("无存活主实例时应覆盖脏 .ipc 并成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let second = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("二次启动应使用新写入的有效 .ipc 唤醒主实例");
    assert!(matches!(
        second,
        SingleInstanceOutcome::ActivatedExisting { .. }
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1)),
        Ok(WindowCommand::FocusConsoleWindow)
    ));
}

#[test]
fn forged_token_over_loopback_is_rejected_without_focusing_window() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("获取主实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), primary.listen_port());
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(1)).expect("连接本机监听端口");
    stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("设置读超时");
    writeln!(stream, "FOCUS 00000000000000000000000000000000").expect("发送伪造令牌");
    stream.flush().expect("刷新写缓冲");

    let mut reply = String::new();
    let _ = BufReader::new(&stream).read_line(&mut reply);
    assert!(
        reply.trim().is_empty(),
        "伪造令牌不得收到 OK 响应，实际收到：{reply:?}"
    );
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "伪造令牌绝不能触发主控制台前置命令"
    );
}

#[test]
fn dropped_window_receiver_auto_transitions_to_shutting_down_and_hands_off_cleanly() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);
    // 模拟 GPUI 事件循环已退出销毁接收端，但主线程尚未执行到 `begin_shutdown()` 的临界窗口。
    drop(rx);

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(180));
        drop(primary);
    });

    let relaunched = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(3),
        None,
    )
    .expect("临界退出窗口内的二次启动探测不应失败");
    releaser.join().expect("旧实例释放线程应正常结束");

    assert!(
        matches!(relaunched, SingleInstanceOutcome::Primary(_)),
        "接收端已销毁时绝不能误报 ActivatedExisting，而应等待旧实例退出后成为 Primary，实际：{relaunched:?}"
    );
}

#[test]
fn shutting_down_primary_reads_authenticated_request_and_replies_without_reset() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("获取主实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let ipc_raw =
        fs::read_to_string(dir.path().join("nndesk-desktop.instance.ipc")).expect("读取 .ipc");
    let token = ipc_raw
        .split_whitespace()
        .nth(2)
        .expect("解析唤醒令牌")
        .to_owned();

    primary.begin_shutdown();

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), primary.listen_port());

    // 1. 合法令牌应完整收到 `SHUTTING_DOWN`（不会因未读完输入而触发 Winsock TCP RST）。
    let mut authed =
        TcpStream::connect_timeout(&addr, Duration::from_secs(1)).expect("连接监听端口");
    authed
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("设置读超时");
    writeln!(authed, "FOCUS {token}").expect("发送合法令牌");
    authed.flush().expect("刷新写缓冲");
    let mut reply = String::new();
    BufReader::new(&authed)
        .read_line(&mut reply)
        .expect("合法令牌必须收到 SHUTTING_DOWN 而非连接重置");
    assert_eq!(reply.trim(), "SHUTTING_DOWN");

    // 2. 伪造令牌即使在退出阶段也不得泄露状态。
    let mut forged =
        TcpStream::connect_timeout(&addr, Duration::from_secs(1)).expect("连接监听端口");
    forged
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("设置读超时");
    writeln!(forged, "FOCUS 11111111111111111111111111111111").expect("发送伪造令牌");
    forged.flush().expect("刷新写缓冲");
    let mut forged_reply = String::new();
    let _ = BufReader::new(&forged).read_line(&mut forged_reply);
    assert!(
        forged_reply.trim().is_empty(),
        "伪造令牌在退出期也不得获得任何状态响应，实际：{forged_reply:?}"
    );
}

#[test]
fn scope_key_is_stable_and_normalizes_trailing_separators() {
    let dir = TempDir::new().expect("创建临时目录");
    let base = dir.path();
    let with_sep = base.join(".");
    assert_eq!(instance_scope_key(base), instance_scope_key(&with_sep));

    #[cfg(windows)]
    {
        let upper = std::path::PathBuf::from(base.to_string_lossy().to_uppercase());
        assert_eq!(instance_scope_key(base), instance_scope_key(&upper));
    }
}

#[test]
fn duplicate_launch_with_connect_target_forwards_connect_command_to_primary() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        None,
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };
    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    // 模拟双击桌面快捷方式：已有实例运行时 --connect 目标应转发给主实例自动连接。
    let second = SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
        Some("123"),
    )
    .expect("带连接目标的二次启动探测不应失败");
    assert!(matches!(
        second,
        SingleInstanceOutcome::ActivatedExisting { .. }
    ));

    let focus = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("主实例应先收到前置窗口命令");
    assert!(matches!(focus, WindowCommand::FocusConsoleWindow));
    let connect = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("主实例应收到转发的连接目标命令");
    assert!(
        matches!(connect, WindowCommand::ConnectTarget(ref target) if target == "123"),
        "转发目标必须是快捷方式的自定义 ID"
    );
}
