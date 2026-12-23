//! Windows `CF_HDROP` 原生剪贴板文件列表读写实现（作为 `clipboard_files` 内部平台子模块挂载）。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, path::PathBuf, ptr};

use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

use super::MAX_CLIPBOARD_FILES_COUNT;
use crate::error::InfraError;

const CF_HDROP_FORMAT: u32 = 15;
const GMEM_MOVEABLE_ZERO: u32 = 0x0002 | 0x0040;
/// 子进程探针命令行标记：由 `LocalSystem` 服务在仅观测到 OLE `DataObject` 时以当前登录用户主令牌拉起，
/// 读取 `CF_HDROP` 文件列表输出 JSON 后立即退出。
pub(super) const CLIPBOARD_FILES_PROBE_ARG: &str = "--read-clipboard-files";

/// Win32 `DROPFILES` 20 字节标准头部（`f_wide = 1` 表示紧随其后为 UTF-16LE 双 NUL 列表）。
#[repr(C)]
struct RawDropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    /// 打开 Windows 系统剪贴板以读取或写入数据。
    fn OpenClipboard(hwnd_new_owner: isize) -> i32;
    /// 关闭先前由当前线程打开的系统剪贴板。
    fn CloseClipboard() -> i32;
    /// 清空系统剪贴板并使当前线程接管所有权。
    fn EmptyClipboard() -> i32;
    /// 检测系统剪贴板是否包含指定格式的数据。
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    /// 获取系统剪贴板中指定格式的数据句柄。
    fn GetClipboardData(format: u32) -> isize;
    /// 将指定格式全局内存句柄写入并移交系统剪贴板托管。
    fn SetClipboardData(format: u32, mem: isize) -> isize;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// 分配供剪贴板传递的可移动全局内存块。
    fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
    /// 锁定全局内存块并返回可读写裸指针。
    fn GlobalLock(mem: isize) -> *mut u8;
    /// 解除全局内存块锁定。
    fn GlobalUnlock(mem: isize) -> i32;
    /// 在移交系统剪贴板失败时释放全局内存块。
    fn GlobalFree(mem: isize) -> isize;
}

struct ClipboardOpenGuard;

impl Drop for ClipboardOpenGuard {
    /// 离开作用域时确保与成功的 `OpenClipboard` 配对关闭剪贴板锁。
    fn drop(&mut self) {
        // SAFETY: 与成功的 `OpenClipboard` 配对关闭。
        let _ = unsafe { CloseClipboard() };
    }
}

/// 供 Windows `NNDeskHostService --worker` 显式开启跨会话用户令牌剪贴板文件探针。
/// 桌面客户端 `nnDesk.exe` 绝不调用本函数，从根源阻断普通用户进程误自派生新实例。
pub(super) fn enable_windows_service_clipboard_probe() {
    SERVICE_CLIPBOARD_PROBE_ENABLED.store(true, std::sync::atomic::Ordering::Release);
}

static SERVICE_CLIPBOARD_PROBE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 正向核验当前进程是否同时满足：
/// 1. 显式处于 Windows 服务 `--worker` 模式（已调用 `enable_windows_service_clipboard_probe()`）；
/// 2. 当前进程主令牌用户 SID 严格为 `LocalSystem`（`S-1-5-18`）。
fn is_eligible_for_user_token_probe() -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::TOKEN_QUERY,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    if !SERVICE_CLIPBOARD_PROBE_ENABLED.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let mut raw_token = HANDLE::default();
    // SAFETY: 只读打开当前进程令牌以核验 SID，随后立即关闭。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.is_err()
        || raw_token.is_invalid()
    {
        return false;
    }
    let sid = crate::platform::win_user_process::token_user_sid_string_raw(raw_token.0);
    // SAFETY: 关闭合法令牌句柄。
    unsafe {
        let _ = CloseHandle(raw_token);
    }
    sid.as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("S-1-5-18"))
}

/// 读取 Windows 系统剪贴板中的 `CF_HDROP` 本地文件路径列表（至多 `MAX_CLIPBOARD_FILES_COUNT` 项）。
pub(super) fn read_cf_hdrop() -> Result<Vec<PathBuf>, InfraError> {
    read_cf_hdrop_inner(true)
}

/// 供 `--read-clipboard-files [pipe_name]` 登录用户主令牌子进程调用：
/// 直接在用户主令牌下读取 `CF_HDROP`；读取或写入失败时以非零退出码退出且不输出 `[]`，
/// 避免将瞬时 `OpenClipboard` 锁冲突静默吞成空列表。
pub(super) fn run_clipboard_files_probe_child() -> std::process::ExitCode {
    let Ok(paths) = read_cf_hdrop_inner(false) else {
        return std::process::ExitCode::FAILURE;
    };
    let Ok(json) = serde_json::to_vec(&paths) else {
        return std::process::ExitCode::FAILURE;
    };
    if let Some(pipe_name) = std::env::args().nth(2) {
        use std::io::Write;
        let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(&pipe_name) else {
            return std::process::ExitCode::FAILURE;
        };
        if pipe.write_all(&json).is_err() || pipe.flush().is_err() {
            return std::process::ExitCode::FAILURE;
        }
    } else if let Ok(text) = String::from_utf8(json) {
        print!("{text}");
    } else {
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

/// 从 `HDROP` 句柄中提取最多 `MAX_CLIPBOARD_FILES_COUNT` 个本地文件路径。
fn extract_paths_from_hdrop(hdrop: HDROP) -> Vec<PathBuf> {
    if hdrop.0.is_null() {
        return Vec::new();
    }
    // SAFETY: `0xFFFF_FFFF` 查询 `HDROP` 中包含的文件数量。
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) } as usize;
    let capped = count.min(MAX_CLIPBOARD_FILES_COUNT);
    let mut files = Vec::with_capacity(capped);
    for idx in 0..capped {
        let char_len = unsafe { DragQueryFileW(hdrop, idx as u32, None) } as usize;
        if char_len == 0 {
            continue;
        }
        let mut buf = vec![0u16; char_len + 1];
        let copied = unsafe { DragQueryFileW(hdrop, idx as u32, Some(&mut buf)) } as usize;
        if copied > 0 {
            files.push(PathBuf::from(String::from_utf16_lossy(&buf[..copied])));
        }
    }
    files
}

/// 核心 `CF_HDROP` 读取逻辑：
/// - 先尝试直接 `GetClipboardData(CF_HDROP)`；
/// - 若未直接命中，再在 `OpenClipboard` 内枚举是否含 OLE `DataObject`：
///   - `allow_user_token_probe == true` 且当前进程满足 `LocalSystem + Worker` 资格时，
///     拉起登录用户主令牌短命探针读取，并将错误向上传播以触发 `RetryLater`；
///   - 其余情形（含子进程自身或普通桌面进程）在检测到 `CF_HDROP` 或 OLE `DataObject` 时直接走本地 `OleGetClipboard()` 兜底。
fn read_cf_hdrop_inner(allow_user_token_probe: bool) -> Result<Vec<PathBuf>, InfraError> {
    use windows::Win32::System::DataExchange::EnumClipboardFormats;

    // Windows 服务 `--worker` 的线程可能未附着至当前活动输入桌面；先同步桌面句柄再读剪贴板。
    let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
    let avail = unsafe { IsClipboardFormatAvailable(CF_HDROP_FORMAT) };

    let mut opened = false;
    for attempt in 0..3 {
        if unsafe { OpenClipboard(0) } != 0 {
            opened = true;
            break;
        }
        if attempt < 2 {
            std::thread::yield_now();
        }
    }
    if !opened {
        return Err(InfraError::Clipboard {
            reason: "打开 Windows 剪贴板读取 CF_HDROP 失败".to_owned(),
        });
    }
    let _guard = ClipboardOpenGuard;

    let raw_handle = unsafe { GetClipboardData(CF_HDROP_FORMAT) };
    if raw_handle != 0 {
        return Ok(extract_paths_from_hdrop(HDROP(raw_handle as *mut c_void)));
    }

    let data_object_fmt = ole_data_object_format_id();
    let mut has_data_object = false;
    let mut has_unicode_text = false;
    let mut cur = 0u32;
    for _ in 0..64 {
        cur = unsafe { EnumClipboardFormats(cur) };
        if cur == 0 {
            break;
        }
        if data_object_fmt != 0 && cur == data_object_fmt {
            has_data_object = true;
        }
        if cur == 13 {
            has_unicode_text = true;
        }
    }
    drop(_guard);

    if allow_user_token_probe
        && has_data_object
        && !has_unicode_text
        && is_eligible_for_user_token_probe()
    {
        return read_cf_hdrop_via_user_token_probe();
    }
    if avail != 0 || (has_data_object && !has_unicode_text) {
        return read_cf_hdrop_via_ole();
    }
    Ok(Vec::new())
}

/// 获取系统剪贴板 OLE `DataObject` 格式 ID（Windows 资源管理器 `Ctrl+C` 复制文件时必含此格式）。
fn ole_data_object_format_id() -> u32 {
    use std::sync::OnceLock;
    use windows::{Win32::System::DataExchange::RegisterClipboardFormatW, core::PCWSTR};

    static CF_DATA_OBJECT: OnceLock<u32> = OnceLock::new();
    *CF_DATA_OBJECT.get_or_init(|| {
        let wide: Vec<u16> = "DataObject\0".encode_utf16().collect();
        // SAFETY: `wide` 为静态 NUL 结尾 UTF-16 字符串。
        unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
    })
}

/// 在 `LocalSystem` 服务模式下，复用 `win_user_process::InteractiveUserContext`（含锁屏态复核、
/// 拆分管理员受限关联令牌降权、`TokenUIAccess=0` 与独立用户环境块）派生无窗口短命探针
/// `<current_exe> --read-clipboard-files <pipe>`，通过不可预测随机 UUID、独占首实例且绑定精确用户 SID 与
/// 客户端 PID 的一次性本地命名管道安全读取 `explorer.exe` 延迟渲染的 `CF_HDROP`。
fn read_cf_hdrop_via_user_token_probe() -> Result<Vec<PathBuf>, InfraError> {
    use std::time::{Duration, Instant};
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE,
                HLOCAL, LocalFree, WAIT_OBJECT_0,
            },
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{
                FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_INBOUND, ReadFile,
            },
            System::{
                IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
                Pipes::{
                    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
                },
                Threading::{
                    CreateEventW, GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
                },
            },
        },
        core::PCWSTR,
    };

    const MAX_PROBE_RESPONSE_BYTES: usize = 256 * 1024;
    const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_millis(2500);

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 关闭合法 Win32 内核句柄。
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// 取消挂起的异步 Overlapped I/O 并等待内核彻底排空，杜绝栈上 `OVERLAPPED` / 缓冲区被提前释放触发 UAF。
    unsafe fn cancel_and_drain_overlapped(pipe: HANDLE, ov: &OVERLAPPED) {
        // SAFETY: `pipe` 与 `ov` 在等待完成返回前保持有效。
        unsafe {
            let _ = CancelIoEx(pipe, Some(ov));
            let mut drained = 0u32;
            let _ = GetOverlappedResult(pipe, ov, &mut drained, true);
        }
    }

    /// 计算距探针整体截止时间的剩余毫秒预算（最少返回 1ms 或已超时返回 0）。
    fn remaining_budget_ms(deadline: Instant) -> u32 {
        let now = Instant::now();
        if now >= deadline {
            0
        } else {
            u32::try_from(deadline.saturating_duration_since(now).as_millis())
                .unwrap_or(u32::MAX)
                .max(1)
        }
    }

    /// 异常终止探针子进程并做有界回收，避免孤儿探针残留。
    fn terminate_and_reap(proc_handle: HANDLE) {
        // SAFETY: `proc_handle` 为有效子进程句柄。
        unsafe {
            let _ = TerminateProcess(proc_handle, 1);
            let _ = WaitForSingleObject(proc_handle, 500);
        }
    }

    // 复用仓库既有交互用户上下文解析器：自动执行锁屏检查、非 SYSTEM SID 校验与拆分管理员降权。
    let user_ctx =
        match crate::platform::win_user_process::InteractiveUserContext::resolve(None, None) {
            Ok(ctx) => ctx,
            // 锁屏/无登录用户属于正常无交互态，不触发高频重试。
            Err(_) => return Ok(Vec::new()),
        };
    let user_sid = user_ctx.user_sid();
    if !crate::platform::win_user_process::is_interactive_user_sid(user_sid) {
        return Ok(Vec::new());
    }

    let exe_path = std::env::current_exe().map_err(|err| InfraError::Clipboard {
        reason: format!("获取当前可执行文件路径失败：{err}"),
    })?;

    // 仅允许 SYSTEM 与当前已校验交互用户 SID 访问本一次性本地命名管道，并拒绝任何远程客户端。
    let sddl_wide: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})\0")
        .encode_utf16()
        .collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|err| InfraError::Clipboard {
        reason: format!("构造剪贴板探针管道安全描述符失败：{err}"),
    })?;

    // 使用不可预测的随机 UUID + `FILE_FLAG_FIRST_PIPE_INSTANCE` 阻断本机预创建管道名抢占。
    let pipe_name = format!(
        r"\\.\pipe\nndesk-vclip-probe-{}",
        uuid::Uuid::new_v4().simple()
    );
    let pipe_wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let pipe_handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_wide.as_ptr()),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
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
        return Err(InfraError::Clipboard {
            reason: "创建独占剪贴板探针命名管道失败".to_owned(),
        });
    }
    let pipe_guard = OwnedHandle(pipe_handle);

    let ev_handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|err| {
        InfraError::Clipboard {
            reason: format!("创建剪贴板探针等待事件失败：{err}"),
        }
    })?;
    let ev_guard = OwnedHandle(ev_handle);
    let mut overlapped = OVERLAPPED {
        hEvent: ev_guard.0,
        ..Default::default()
    };
    let connect_res = unsafe { ConnectNamedPipe(pipe_guard.0, Some(&mut overlapped)) };
    let need_wait_connect = match connect_res {
        Ok(()) => false,
        Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => false,
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => true,
        Err(err) => {
            return Err(InfraError::Clipboard {
                reason: format!("监听剪贴板探针命名管道失败：{err}"),
            });
        }
    };

    let deadline = Instant::now() + PROBE_TOTAL_TIMEOUT;
    let args = vec![CLIPBOARD_FILES_PROBE_ARG.to_owned(), pipe_name];
    let launched = match user_ctx.launch(&exe_path, &args, None, true, false) {
        Ok(l) => l,
        Err(err) => {
            if need_wait_connect {
                // SAFETY: 必须等待已取消的 `ConnectNamedPipe` 排空后再离开作用域释放 `overlapped`。
                unsafe { cancel_and_drain_overlapped(pipe_guard.0, &overlapped) };
            }
            return Err(InfraError::Clipboard {
                reason: format!("派生登录用户剪贴板探针进程失败：{err}"),
            });
        }
    };
    let (child_pid, proc_raw, thread_raw) = launched.into_raw_handles();
    let proc_guard = OwnedHandle(HANDLE(proc_raw));
    let _thread_guard = OwnedHandle(HANDLE(thread_raw));

    if need_wait_connect {
        let wait_ms = remaining_budget_ms(deadline);
        let wait = unsafe { WaitForSingleObject(ev_guard.0, wait_ms) };
        if wait != WAIT_OBJECT_0 {
            terminate_and_reap(proc_guard.0);
            // SAFETY: 必须排空挂起的 `ConnectNamedPipe` 后再释放栈上 `overlapped`。
            unsafe { cancel_and_drain_overlapped(pipe_guard.0, &overlapped) };
            return Err(InfraError::Clipboard {
                reason: "等待登录用户剪贴板探针连接管道超时".to_owned(),
            });
        }
        let mut ignored = 0u32;
        if let Err(err) =
            unsafe { GetOverlappedResult(pipe_guard.0, &overlapped, &mut ignored, false) }
        {
            terminate_and_reap(proc_guard.0);
            return Err(InfraError::Clipboard {
                reason: format!("完成剪贴板探针管道连接失败：{err}"),
            });
        }
    }

    // 严格核验连入管道的客户端进程 PID 必须是刚派生的探针子进程，阻断本机同用户其他进程抢连投毒。
    let mut client_pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(pipe_guard.0, &mut client_pid) }.is_err()
        || client_pid != child_pid
    {
        terminate_and_reap(proc_guard.0);
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板探针管道客户端 PID 校验失败（期望 {child_pid}，实际 {client_pid}）"
            ),
        });
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let wait_ms = remaining_budget_ms(deadline);
        if wait_ms == 0 {
            terminate_and_reap(proc_guard.0);
            return Err(InfraError::Clipboard {
                reason: "读取登录用户剪贴板探针响应超出总截止时间".to_owned(),
            });
        }
        let mut read_ov = OVERLAPPED {
            hEvent: ev_guard.0,
            ..Default::default()
        };
        let mut bytes_read = 0u32;
        let r = unsafe { ReadFile(pipe_guard.0, Some(&mut chunk), None, Some(&mut read_ov)) };
        match r {
            Ok(()) => {
                if let Err(err) =
                    unsafe { GetOverlappedResult(pipe_guard.0, &read_ov, &mut bytes_read, false) }
                {
                    if err.code() == ERROR_BROKEN_PIPE.to_hresult() {
                        break;
                    }
                    terminate_and_reap(proc_guard.0);
                    return Err(InfraError::Clipboard {
                        reason: format!("读取剪贴板探针管道同步结果失败：{err}"),
                    });
                }
            }
            Err(err) if err.code() == ERROR_BROKEN_PIPE.to_hresult() => break,
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                if unsafe { WaitForSingleObject(ev_guard.0, wait_ms) } != WAIT_OBJECT_0 {
                    terminate_and_reap(proc_guard.0);
                    // SAFETY: 必须等待已取消的 `ReadFile` 排空后再离开循环释放栈上 `read_ov` 与 `chunk`。
                    unsafe { cancel_and_drain_overlapped(pipe_guard.0, &read_ov) };
                    return Err(InfraError::Clipboard {
                        reason: "等待登录用户剪贴板探针管道读取超时".to_owned(),
                    });
                }
                if let Err(err) =
                    unsafe { GetOverlappedResult(pipe_guard.0, &read_ov, &mut bytes_read, false) }
                {
                    if err.code() == ERROR_BROKEN_PIPE.to_hresult() {
                        break;
                    }
                    terminate_and_reap(proc_guard.0);
                    return Err(InfraError::Clipboard {
                        reason: format!("读取剪贴板探针管道异步结果失败：{err}"),
                    });
                }
            }
            Err(err) => {
                terminate_and_reap(proc_guard.0);
                return Err(InfraError::Clipboard {
                    reason: format!("读取剪贴板探针管道失败：{err}"),
                });
            }
        }
        if bytes_read == 0 {
            break;
        }
        let n = bytes_read as usize;
        if out.len().saturating_add(n) > MAX_PROBE_RESPONSE_BYTES {
            terminate_and_reap(proc_guard.0);
            return Err(InfraError::Clipboard {
                reason: "剪贴板探针响应超过 256 KiB 安全上限".to_owned(),
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }

    let exit_wait_ms = remaining_budget_ms(deadline).max(200);
    if unsafe { WaitForSingleObject(proc_guard.0, exit_wait_ms) } != WAIT_OBJECT_0 {
        terminate_and_reap(proc_guard.0);
        return Err(InfraError::Clipboard {
            reason: "剪贴板探针子进程未在截止时间内正常退出".to_owned(),
        });
    }
    let mut exit_code = u32::MAX;
    if unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) }.is_err() || exit_code != 0 {
        return Err(InfraError::Clipboard {
            reason: format!("剪贴板探针子进程异常退出（退出码 {exit_code}）"),
        });
    }
    if out.is_empty() {
        return Err(InfraError::Clipboard {
            reason: "剪贴板探针子进程未返回有效载荷".to_owned(),
        });
    }
    serde_json::from_slice::<Vec<PathBuf>>(&out).map_err(|err| InfraError::Clipboard {
        reason: format!("解析剪贴板探针 JSON 响应失败：{err}"),
    })
}

/// 经 `OleGetClipboard()` → `IDataObject::GetData(CF_HDROP)` 提取当前进程可访问的本地文件列表。
fn read_cf_hdrop_via_ole() -> Result<Vec<PathBuf>, InfraError> {
    use windows::Win32::System::{
        Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
        Ole::{OleGetClipboard, OleInitialize, OleUninitialize, ReleaseStgMedium},
    };

    // SAFETY: 若初始化成功则在函数退出时配对反初始化。
    let ole_inited = unsafe { OleInitialize(None) }.is_ok();
    let result = (|| -> Result<Vec<PathBuf>, InfraError> {
        let Ok(data_obj) = (unsafe { OleGetClipboard() }) else {
            return Ok(Vec::new());
        };
        let fmt = FORMATETC {
            cfFormat: CF_HDROP_FORMAT as u16,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let Ok(mut medium) = (unsafe { data_obj.GetData(&fmt) }) else {
            return Ok(Vec::new());
        };
        let files = if (medium.tymed & (TYMED_HGLOBAL.0 as u32)) != 0 {
            // SAFETY: 已核验 `TYMED_HGLOBAL`，`hGlobal` 持有有效 `HDROP` 句柄直至 `ReleaseStgMedium`。
            extract_paths_from_hdrop(unsafe { HDROP(medium.u.hGlobal.0) })
        } else {
            Vec::new()
        };
        // SAFETY: 释放由 `GetData` 返回的 `STGMEDIUM`。
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
        Ok(files)
    })();
    if ole_inited {
        // SAFETY: 与上方成功的 `OleInitialize` 严格配对。
        unsafe {
            OleUninitialize();
        }
    }
    result
}

/// 将本地文件路径列表按 UTF-16LE `DROPFILES` 结构写入 Windows 系统剪贴板 `CF_HDROP`。
pub(super) fn write_cf_hdrop(paths: &[PathBuf]) -> Result<(), InfraError> {
    let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if s.contains('\0') {
            return Err(InfraError::Clipboard {
                reason: "剪贴板文件路径不能包含内嵌 NUL 字符".to_owned(),
            });
        }
        wide_list.extend(s.encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0);

    let header_size = size_of::<RawDropFilesHeader>();
    let payload_bytes = wide_list.len() * size_of::<u16>();
    let total_bytes = header_size + payload_bytes;

    // SAFETY: 分配可移动全局内存供 `SetClipboardData` 移交系统托管。
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE_ZERO, total_bytes) };
    if hmem == 0 {
        return Err(InfraError::Clipboard {
            reason: "分配 CF_HDROP 全局内存失败".to_owned(),
        });
    }
    let ptr_mem = unsafe { GlobalLock(hmem) };
    if ptr_mem.is_null() {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "锁定 CF_HDROP 全局内存失败".to_owned(),
        });
    }

    // SAFETY: `total_bytes` 精确容纳 20 字节 `RawDropFilesHeader` 与双 NUL 宽字符数组。
    unsafe {
        let header = RawDropFilesHeader {
            p_files: header_size as u32,
            pt_x: 0,
            pt_y: 0,
            f_nc: 0,
            f_wide: 1,
        };
        ptr::write_unaligned(ptr_mem.cast::<RawDropFilesHeader>(), header);
        ptr::copy_nonoverlapping(
            wide_list.as_ptr().cast::<u8>(),
            ptr_mem.add(header_size),
            payload_bytes,
        );
        let _ = GlobalUnlock(hmem);
    }

    if unsafe { OpenClipboard(0) } == 0 {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "打开 Windows 剪贴板写入 CF_HDROP 失败".to_owned(),
        });
    }
    let _guard = ClipboardOpenGuard;
    let _ = unsafe { EmptyClipboard() };
    // SAFETY: `SetClipboardData` 成功后 `hmem` 所有权归 Windows 剪贴板，失败时由本函数 `GlobalFree`。
    if unsafe { SetClipboardData(CF_HDROP_FORMAT, hmem) } == 0 {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "SetClipboardData(CF_HDROP) 写入失败".to_owned(),
        });
    }
    Ok(())
}
