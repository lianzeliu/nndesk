//! Windows `LocalSystem` 服务跨会话用户令牌 `CF_HDROP` 命名管道探针子模块（由 `clipboard_files_win` 挂载）。
//!
//! 设计原因：
//! - Session 0 `LocalSystem` 服务直接 `OleGetClipboard()` 读取延迟渲染 `CF_HDROP` 时常受跨会话权限隔离限制；
//! - 本模块在服务模式与 `S-1-5-18` 身份双重确认后，经随机 UUID、独占首实例、精确 SID 与客户端 PID
//!   双重绑定的本地命名管道，向受限登录用户主令牌短命子进程取回有界 JSON 文件列表。
//!
//! @author kongweiguang

use std::{
    ffi::OsString,
    io::Write,
    mem::size_of,
    os::windows::io::AsRawHandle,
    path::PathBuf,
    process::{Child, ExitCode},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::*,
    Security,
    Storage::FileSystem as Fs,
    System::{IO::*, Pipes::*, Threading::*},
};
use windows::core::PCWSTR;

use super::{
    super::{
        MAX_PROBE_RESPONSE_BYTES, PROBE_PIPE_PREFIX, encode_probe_paths_bounded,
        validate_probe_pipe_name,
    },
    OwnedHandle, current_process_user_sid,
};
use crate::{
    error::InfraError,
    platform::win_user_process::{
        InteractiveUserContext, UserLaunchErrorKind, is_interactive_user_sid,
    },
};

pub(crate) const CLIPBOARD_FILES_PROBE_ARG: &str = "--read-clipboard-files";
const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_millis(2500);
const TERMINATE_REAP_TIMEOUT_MS: u32 = 500;
static SERVICE_CLIPBOARD_PROBE_ENABLED: AtomicBool = AtomicBool::new(false);

/// 构造统一的剪贴板探针错误，确保上层 `clipboard_arboard` 可识别并避免同一拍双倍重读。
fn probe_err(reason: impl Into<String>) -> InfraError {
    InfraError::Clipboard {
        reason: reason.into(),
    }
}

/// 探针子进程句柄托管方式：生产路径接管 `CreateProcessAsUserW` 原始句柄，测试路径托管 `Child`。
enum ProbeChild {
    Raw(u32, OwnedHandle),
    Std(Child),
}

impl ProbeChild {
    /// 返回子进程 PID 与可用于等待及退出码查询的借用句柄。
    fn pid_and_handle(&self) -> (u32, HANDLE) {
        match self {
            Self::Raw(pid, process) => (*pid, process.0),
            Self::Std(child) => (child.id(), HANDLE(child.as_raw_handle())),
        }
    }
}

/// 供 Windows `NNDeskHostService --worker` 显式开启跨会话探针；普通桌面客户端绝不调用。
pub(crate) fn enable_windows_service_clipboard_probe() {
    SERVICE_CLIPBOARD_PROBE_ENABLED.store(true, Ordering::Release);
}

/// 正向核验当前进程是否同时满足服务 `--worker` 显式开关与 `LocalSystem`（`S-1-5-18`）主令牌。
pub(crate) fn is_eligible_for_user_token_probe() -> bool {
    SERVICE_CLIPBOARD_PROBE_ENABLED.load(Ordering::Acquire)
        && current_process_user_sid()
            .as_deref()
            .is_some_and(|sid| sid.eq_ignore_ascii_case("S-1-5-18"))
}

/// 供 `--read-clipboard-files <pipe_name>` 登录用户主令牌子进程调用。
///
/// 安全约束：严格要求恰好 3 个参数并匹配随机 UUID 管道前缀，彻底拒绝任意文件写入与 stdout 输出；
/// 使用 `encode_probe_paths_bounded` 保证超长列表在 256 KiB 内输出合法 JSON 数组，防重试风暴。
pub(crate) fn run_clipboard_files_probe_child() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().take(4).collect();
    if args.len() != 3 {
        return ExitCode::FAILURE;
    }
    let (Ok(flag), Ok(pipe_name)) = (args[1].clone().into_string(), args[2].clone().into_string())
    else {
        return ExitCode::FAILURE;
    };
    if flag != CLIPBOARD_FILES_PROBE_ARG || !validate_probe_pipe_name(&pipe_name) {
        return ExitCode::FAILURE;
    }
    let paths = match super::read_cf_hdrop_inner(false) {
        Ok(files) => files,
        Err(err) => {
            tracing::warn!(error = %err, "剪贴板探针子进程读取 CF_HDROP 失败");
            return ExitCode::FAILURE;
        }
    };
    let json = encode_probe_paths_bounded(&paths, MAX_PROBE_RESPONSE_BYTES);
    if json.is_empty() {
        return ExitCode::FAILURE;
    }
    let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(&pipe_name) else {
        return ExitCode::FAILURE;
    };
    if pipe.write_all(&json).is_err() || pipe.flush().is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// 取消挂起 Overlapped I/O 并等待内核排空，杜绝栈上 `OVERLAPPED` 与缓冲区被提前释放。
unsafe fn cancel_and_drain_overlapped(pipe: HANDLE, ov: &OVERLAPPED) {
    if let Err(err) = unsafe { CancelIoEx(pipe, Some(ov)) }
        && err.code() != ERROR_NOT_FOUND.to_hresult()
    {
        tracing::warn!(hr = format_args!("0x{:08X}", err.code().0 as u32), error = %err, "CancelIoEx 取消剪贴板探针挂起 I/O 失败");
    }
    let mut drained = 0u32;
    if let Err(err) = unsafe { GetOverlappedResult(pipe, ov, &mut drained, true) } {
        let code = err.code();
        if code != ERROR_OPERATION_ABORTED.to_hresult() && code != ERROR_BROKEN_PIPE.to_hresult() {
            tracing::warn!(hr = format_args!("0x{:08X}", code.0 as u32), error = %err, "GetOverlappedResult 排空剪贴板探针 I/O 异常");
        }
    }
}

/// 计算距总截止时间的剩余毫秒预算（已超时返回 `0`，未超时至少 `1ms`）。
fn remaining_budget_ms(deadline: Instant) -> u32 {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        0
    } else {
        u32::try_from(rem.as_millis()).unwrap_or(u32::MAX).max(1)
    }
}

/// 异常终止探针子进程并做独立 500ms 有界回收；已自然退出时跳过终止调用避免误报告警。
fn terminate_and_reap(proc_handle: HANDLE) {
    if unsafe { WaitForSingleObject(proc_handle, 0) } == WAIT_OBJECT_0 {
        return;
    }
    if let Err(err) = unsafe { TerminateProcess(proc_handle, 1) }
        && unsafe { WaitForSingleObject(proc_handle, 0) } != WAIT_OBJECT_0
    {
        tracing::warn!(hr = format_args!("0x{:08X}", err.code().0 as u32), error = %err, "TerminateProcess 终止剪贴板探针子进程失败");
    }
    let reap = unsafe { WaitForSingleObject(proc_handle, TERMINATE_REAP_TIMEOUT_MS) };
    if reap != WAIT_OBJECT_0 {
        tracing::warn!(
            wait = format_args!("0x{:08X}", reap.0),
            "剪贴板探针子进程终止后 500ms 内未回收"
        );
    }
}

/// 在已验证用户主令牌下派生无窗口探针子进程并经独占命名管道读取 `CF_HDROP`。
///
/// 设计约束：`deadline` 覆盖上下文解析到退出等待全流程；仅对确定无交互用户或锁屏态返回空列表，
/// 其余瞬时错误（会话切换、令牌/环境暂不可用、锁屏态未知等）返回 `Err` 触发重试。
pub(super) fn read_cf_hdrop_via_user_token_probe() -> Result<Vec<PathBuf>, InfraError> {
    let deadline = Instant::now() + PROBE_TOTAL_TIMEOUT;
    let user_ctx = match InteractiveUserContext::resolve(None, None) {
        Ok(ctx) => ctx,
        Err(e)
            if matches!(
                e.kind(),
                UserLaunchErrorKind::NoInteractiveUser | UserLaunchErrorKind::DesktopLocked
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(e) => {
            return Err(probe_err(format!(
                "解析交互用户剪贴板探针上下文失败（可重试）：{e}"
            )));
        }
    };
    let user_sid = user_ctx.user_sid();
    if !is_interactive_user_sid(user_sid) {
        return Ok(Vec::new());
    }
    let exe_path = std::env::current_exe()
        .map_err(|e| probe_err(format!("获取剪贴板探针可执行文件路径失败：{e}")))?;
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})");
    run_probe_pipe_exchange(&sddl, deadline, |pipe_name| {
        let args = vec![CLIPBOARD_FILES_PROBE_ARG.to_owned(), pipe_name.to_owned()];
        let (pid, p, t) = user_ctx
            .launch(&exe_path, &args, None, true, false)
            .map_err(|e| probe_err(format!("派生登录用户剪贴板探针进程失败：{e}")))?
            .into_raw_handles();
        // 主线程句柄不再需要，立即交由 `OwnedHandle` 释放内核句柄引用。
        drop(OwnedHandle(HANDLE(t)));
        Ok(ProbeChild::Raw(pid, OwnedHandle(HANDLE(p))))
    })
}

/// 供外置回归测试复用生产级独占管道、`WaitForMultipleObjects`、PID 校验与分块读取逻辑。
pub(crate) fn run_probe_pipe_exchange_for_test<F>(
    sddl: &str,
    timeout: Duration,
    launcher: F,
) -> Result<Vec<PathBuf>, InfraError>
where
    F: FnOnce(&str) -> Result<Child, InfraError>,
{
    let effective = if sddl.is_empty() {
        let sid = current_process_user_sid()
            .ok_or_else(|| probe_err("获取当前测试进程 SID 以构造剪贴板探针 ACL 失败"))?;
        format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
    } else {
        sddl.to_owned()
    };
    run_probe_pipe_exchange(&effective, Instant::now() + timeout, |p| {
        launcher(p).map(ProbeChild::Std)
    })
}

/// 创建绑定显式 SDDL 的独占首实例命名管道（拒绝远程客户端与句柄继承）。
fn create_exclusive_probe_pipe(sddl: &str, pipe_name: &str) -> Result<OwnedHandle, InfraError> {
    use Security::Authorization::*;
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd = Security::PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| probe_err(format!("构造剪贴板探针管道安全描述符失败：{e}")))?;
    let pipe_wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let sa = Security::SECURITY_ATTRIBUTES {
        nLength: size_of::<Security::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let pipe_handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_wide.as_ptr()),
            Fs::PIPE_ACCESS_INBOUND | Fs::FILE_FLAG_OVERLAPPED | Fs::FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            64 * 1024,
            2000,
            Some(&sa),
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    if pipe_handle.is_invalid() {
        return Err(probe_err("创建独占剪贴板探针命名管道失败"));
    }
    Ok(OwnedHandle(pipe_handle))
}

/// 同时等待连接事件与子进程退出句柄；子进程提前退出时零超时复核竞态后立即取消返回。
fn wait_for_probe_connect(
    pipe: HANDLE,
    ev: HANDLE,
    proc_handle: HANDLE,
    ov: &OVERLAPPED,
    deadline: Instant,
) -> Result<(), InfraError> {
    let wait_ms = remaining_budget_ms(deadline);
    let wait = if wait_ms == 0 {
        WAIT_TIMEOUT
    } else {
        unsafe { WaitForMultipleObjects(&[ev, proc_handle], false, wait_ms) }
    };
    if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
        && unsafe { WaitForSingleObject(ev, 0) } != WAIT_OBJECT_0
    {
        unsafe { cancel_and_drain_overlapped(pipe, ov) };
        let mut exit_code = u32::MAX;
        let _ = unsafe { GetExitCodeProcess(proc_handle, &mut exit_code) };
        return Err(probe_err(format!(
            "剪贴板探针子进程在连接管道前已退出（退出码 {exit_code}）"
        )));
    }
    if wait != WAIT_OBJECT_0 && wait != WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
        let msg = format!("等待剪贴板探针连接管道超时或失败（wait=0x{:08X}）", wait.0);
        return Err(unsafe { abort_io(pipe, ov, proc_handle, msg) });
    }
    let mut ignored = 0u32;
    unsafe { GetOverlappedResult(pipe, ov, &mut ignored, false) }.map_err(|e| unsafe {
        abort_io(
            pipe,
            ov,
            proc_handle,
            format!("完成剪贴板探针管道连接失败：{e}"),
        )
    })
}

/// 终止探针子进程并返回统一错误，避免读取/校验失败路径重复编写终止样板代码。
fn abort_probe(proc_handle: HANDLE, reason: impl Into<String>) -> InfraError {
    terminate_and_reap(proc_handle);
    probe_err(reason)
}

/// 终止子进程并取消排空挂起 Overlapped I/O 后返回错误。
unsafe fn abort_io(pipe: HANDLE, ov: &OVERLAPPED, proc_handle: HANDLE, msg: String) -> InfraError {
    terminate_and_reap(proc_handle);
    unsafe { cancel_and_drain_overlapped(pipe, ov) };
    probe_err(msg)
}

/// 在总截止时间内从已校验 PID 的命名管道分块读取不超过 256 KiB 的载荷。
fn read_probe_pipe_response(
    pipe: HANDLE,
    ev: HANDLE,
    proc_handle: HANDLE,
    deadline: Instant,
) -> Result<Vec<u8>, InfraError> {
    let (mut out, mut chunk) = (Vec::new(), [0u8; 4096]);
    loop {
        let wait_ms = remaining_budget_ms(deadline);
        if wait_ms == 0 {
            return Err(abort_probe(proc_handle, "读取剪贴板探针响应超出总截止时间"));
        }
        let _ = unsafe { ResetEvent(ev) };
        let mut ov = OVERLAPPED {
            hEvent: ev,
            ..Default::default()
        };
        let stage = match unsafe { Fs::ReadFile(pipe, Some(&mut chunk), None, Some(&mut ov)) } {
            Ok(()) => "同步",
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => break,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                if unsafe { WaitForSingleObject(ev, wait_ms) } != WAIT_OBJECT_0 {
                    return Err(unsafe {
                        abort_io(pipe, &ov, proc_handle, "等待剪贴板探针管道读取超时".into())
                    });
                }
                "异步"
            }
            Err(e) => {
                return Err(abort_probe(
                    proc_handle,
                    format!("读取剪贴板探针管道失败：{e}"),
                ));
            }
        };
        let mut n = 0u32;
        match unsafe { GetOverlappedResult(pipe, &ov, &mut n, false) } {
            Ok(()) if n == 0 => break,
            Ok(()) => {}
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => break,
            Err(e) => {
                return Err(unsafe {
                    abort_io(
                        pipe,
                        &ov,
                        proc_handle,
                        format!("读取剪贴板探针管道{stage}结果失败：{e}"),
                    )
                });
            }
        }
        if out.len().saturating_add(n as usize) > MAX_PROBE_RESPONSE_BYTES {
            return Err(abort_probe(
                proc_handle,
                "剪贴板探针响应超过 256 KiB 安全上限",
            ));
        }
        out.extend_from_slice(&chunk[..n as usize]);
    }
    Ok(out)
}

/// 统一执行探针管道创建、异步连接监听、PID 校验、有界分块读取、退出码核验与 JSON 解码。
fn run_probe_pipe_exchange<F: FnOnce(&str) -> Result<ProbeChild, InfraError>>(
    sddl: &str,
    deadline: Instant,
    launcher: F,
) -> Result<Vec<PathBuf>, InfraError> {
    let pipe_name = format!("{PROBE_PIPE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let pipe_guard = create_exclusive_probe_pipe(sddl, &pipe_name)?;
    let ev_guard = OwnedHandle(
        unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| probe_err(format!("创建剪贴板探针等待事件失败：{e}")))?,
    );
    let mut ov = OVERLAPPED {
        hEvent: ev_guard.0,
        ..Default::default()
    };
    let need_wait = match unsafe { ConnectNamedPipe(pipe_guard.0, Some(&mut ov)) } {
        Ok(()) => false,
        Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => false,
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => true,
        Err(e) => return Err(probe_err(format!("监听剪贴板探针命名管道失败：{e}"))),
    };
    let child = if remaining_budget_ms(deadline) == 0 {
        Err(probe_err("派生剪贴板探针子进程前已超出总截止时间"))
    } else {
        launcher(&pipe_name)
    }
    .inspect_err(|_| {
        if need_wait {
            unsafe { cancel_and_drain_overlapped(pipe_guard.0, &ov) };
        }
    })?;
    let (child_pid, proc_handle) = child.pid_and_handle();
    if need_wait {
        wait_for_probe_connect(pipe_guard.0, ev_guard.0, proc_handle, &ov, deadline)?;
    }
    let mut client_pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(pipe_guard.0, &mut client_pid) }.is_err()
        || client_pid != child_pid
    {
        return Err(abort_probe(
            proc_handle,
            format!("剪贴板探针管道客户端 PID 校验失败（期望 {child_pid}，实际 {client_pid}）"),
        ));
    }
    let out = read_probe_pipe_response(pipe_guard.0, ev_guard.0, proc_handle, deadline)?;
    let exit_wait_ms = remaining_budget_ms(deadline);
    if exit_wait_ms == 0
        || unsafe { WaitForSingleObject(proc_handle, exit_wait_ms) } != WAIT_OBJECT_0
    {
        return Err(abort_probe(
            proc_handle,
            "剪贴板探针子进程未在截止时间内正常退出",
        ));
    }
    let mut exit_code = u32::MAX;
    if unsafe { GetExitCodeProcess(proc_handle, &mut exit_code) }.is_err() || exit_code != 0 {
        return Err(probe_err(format!(
            "剪贴板探针子进程异常退出（退出码 {exit_code}）"
        )));
    }
    if out.is_empty() {
        return Err(probe_err("剪贴板探针子进程未返回有效载荷"));
    }
    serde_json::from_slice(&out)
        .map_err(|e| probe_err(format!("解析剪贴板探针 JSON 响应失败：{e}")))
}
