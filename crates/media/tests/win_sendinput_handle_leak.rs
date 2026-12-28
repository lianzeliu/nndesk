//! Windows `SendInput` 工作线程内核句柄泄漏隔离回归测试。
//!
//! 设计原因与约束：
//! - `GetProcessHandleCount` 返回整个测试进程的全局句柄数；若与其他并发启动 `libtest`
//!   工作线程或 `WinSendInputWorker` 的用例共处同一测试二进制，兄弟线程启动的句柄抖动会污染
//!   `after <= before + 8` 断言并引发偶发误报；
//! - 将本用例独立为单测试集成二进制，在不添加 sleep、重试或放宽阈值的前提下保证测量纯净。
//!
//! @author kongweiguang
#![cfg(all(feature = "desktop", windows))]

use nndesk_media::input::win_sendinput::WinSendInputWorker;

/// 真机验证专用输入线程高频重复执行 `probe_worker_thread`（含输入桌面同步）时内核句柄数保持平稳，绝不泄漏 `HDESK`。
#[test]
fn repeated_worker_desktop_sync_does_not_leak_kernel_handles() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessHandleCount(h_process: isize, pdw_handle_count: *mut u32) -> i32;
    }
    let query_handles = || -> u32 {
        let mut count = 0u32;
        // SAFETY: 查询当前进程内核句柄总数，纯只读诊断 API。
        let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        assert_ne!(ok, 0);
        count
    };

    let worker = WinSendInputWorker::new();
    let _ = worker.probe_worker_thread().expect("预热专用输入线程");
    let before = query_handles();
    for _ in 0..80 {
        let probe = worker.probe_worker_thread().expect("重复探测输入桌面");
        assert!(probe.desktop_sync_attempted_ok);
    }
    let after = query_handles();
    assert!(
        after <= before + 8,
        "重复 80 次桌面同步后句柄不应线性泄漏（before={before}, after={after}）"
    );
}
