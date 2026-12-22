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

/// 读取 Windows 系统剪贴板中的 `CF_HDROP` 本地文件路径列表（至多 `MAX_CLIPBOARD_FILES_COUNT` 项）。
pub(super) fn read_cf_hdrop() -> Result<Vec<PathBuf>, InfraError> {
    read_cf_hdrop_inner(true)
}

/// 供 `--read-clipboard-files [pipe_name]` 登录用户主令牌子进程调用：
/// 直接在用户主令牌下读取 `CF_HDROP`；若传入命名管道路径则写入管道，否则输出至 stdout。
pub(super) fn run_clipboard_files_probe_child() -> std::process::ExitCode {
    let paths = read_cf_hdrop_inner(false).unwrap_or_default();
    if let Ok(json) = serde_json::to_vec(&paths) {
        if let Some(pipe_name) = std::env::args().nth(2) {
            use std::io::Write;
            if let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(&pipe_name) {
                let _ = pipe.write_all(&json);
                let _ = pipe.flush();
            }
        } else if let Ok(text) = String::from_utf8(json) {
            print!("{text}");
        }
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

/// 核心 `CF_HDROP` 读取逻辑：`allow_user_token_probe` 为 `true` 时，在 `LocalSystem` 服务下若仅观测到
/// OLE `DataObject` 而原始 `GetClipboardData(CF_HDROP)` 为空，则通过当前登录用户主令牌拉起短命无窗口探针读取。
fn read_cf_hdrop_inner(allow_user_token_probe: bool) -> Result<Vec<PathBuf>, InfraError> {
    use windows::Win32::System::DataExchange::EnumClipboardFormats;

    // Windows 服务 `--worker` 的线程可能未附着至当前活动输入桌面；先同步桌面句柄再读剪贴板。
    let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
    let avail = unsafe { IsClipboardFormatAvailable(CF_HDROP_FORMAT) };
    if avail == 0 && !allow_user_token_probe {
        return Ok(Vec::new());
    }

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
        if cur == data_object_fmt || cur == 0xC009 {
            has_data_object = true;
        }
        if cur == 13 {
            has_unicode_text = true;
        }
    }
    drop(_guard);

    if !allow_user_token_probe {
        return read_cf_hdrop_via_ole();
    }
    if has_data_object
        && !has_unicode_text
        && let Ok(files) = read_cf_hdrop_via_user_token_probe()
        && !files.is_empty()
    {
        return Ok(files);
    }
    if avail != 0 {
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
/// `<current_exe> --read-clipboard-files <pipe>`，通过绑定精确用户 SID 且校验客户端 PID 的
/// 一次性本地命名管道安全读取 `explorer.exe` 延迟渲染的 `CF_HDROP`。
fn read_cf_hdrop_via_user_token_probe() -> Result<Vec<PathBuf>, InfraError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree,
                WAIT_OBJECT_0,
            },
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_INBOUND, ReadFile},
            System::{
                IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
                Pipes::{
                    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
                },
                Threading::{CreateEventW, TerminateProcess, WaitForSingleObject},
            },
        },
        core::PCWSTR,
    };

    const MAX_PROBE_RESPONSE_BYTES: usize = 256 * 1024;
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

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

    // 复用仓库既有交互用户上下文解析器：自动执行锁屏检查、非 SYSTEM SID 校验与拆分管理员降权。
    let Ok(user_ctx) =
        crate::platform::win_user_process::InteractiveUserContext::resolve(None, None)
    else {
        return Ok(Vec::new());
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

    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe_name = format!(r"\\.\pipe\nndesk-vclip-probe-{}-{seq}", std::process::id());
    let pipe_wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let pipe_handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_wide.as_ptr()),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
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
        return Ok(Vec::new());
    }
    let pipe_guard = OwnedHandle(pipe_handle);

    let Ok(ev_handle) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return Ok(Vec::new());
    };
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
        Err(_) => return Ok(Vec::new()),
    };

    let args = vec![CLIPBOARD_FILES_PROBE_ARG.to_owned(), pipe_name];
    let launched = match user_ctx.launch(&exe_path, &args, None, true, false) {
        Ok(l) => l,
        Err(_) => {
            if need_wait_connect {
                // SAFETY: 必须等待已取消的 `ConnectNamedPipe` 排空后再离开作用域释放 `overlapped`。
                unsafe { cancel_and_drain_overlapped(pipe_guard.0, &overlapped) };
            }
            return Ok(Vec::new());
        }
    };
    let (child_pid, proc_raw, thread_raw) = launched.into_raw_handles();
    let proc_guard = OwnedHandle(HANDLE(proc_raw));
    let _thread_guard = OwnedHandle(HANDLE(thread_raw));

    if need_wait_connect {
        let wait = unsafe { WaitForSingleObject(ev_guard.0, 2500) };
        if wait != WAIT_OBJECT_0 {
            let _ = unsafe { TerminateProcess(proc_guard.0, 1) };
            // SAFETY: 必须排空挂起的 `ConnectNamedPipe` 后再释放栈上 `overlapped`。
            unsafe { cancel_and_drain_overlapped(pipe_guard.0, &overlapped) };
            return Ok(Vec::new());
        }
        let mut ignored = 0u32;
        if unsafe { GetOverlappedResult(pipe_guard.0, &overlapped, &mut ignored, false) }.is_err() {
            let _ = unsafe { TerminateProcess(proc_guard.0, 1) };
            return Ok(Vec::new());
        }
    }

    // 严格核验连入管道的客户端进程 PID 必须是刚派生的探针子进程，阻断本机同用户其他进程抢连投毒。
    let mut client_pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(pipe_guard.0, &mut client_pid) }.is_err()
        || client_pid != child_pid
    {
        let _ = unsafe { TerminateProcess(proc_guard.0, 1) };
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut overflowed = false;
    loop {
        let mut read_ov = OVERLAPPED {
            hEvent: ev_guard.0,
            ..Default::default()
        };
        let mut bytes_read = 0u32;
        let r = unsafe { ReadFile(pipe_guard.0, Some(&mut chunk), None, Some(&mut read_ov)) };
        match r {
            Ok(()) => {
                if unsafe { GetOverlappedResult(pipe_guard.0, &read_ov, &mut bytes_read, false) }
                    .is_err()
                {
                    break;
                }
            }
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                if unsafe { WaitForSingleObject(ev_guard.0, 1500) } != WAIT_OBJECT_0 {
                    // SAFETY: 必须等待已取消的 `ReadFile` 排空后再离开循环释放栈上 `read_ov` 与 `chunk`。
                    unsafe { cancel_and_drain_overlapped(pipe_guard.0, &read_ov) };
                    break;
                }
                if unsafe { GetOverlappedResult(pipe_guard.0, &read_ov, &mut bytes_read, false) }
                    .is_err()
                {
                    break;
                }
            }
            Err(_) => break,
        }
        if bytes_read == 0 {
            break;
        }
        let n = bytes_read as usize;
        if out.len().saturating_add(n) > MAX_PROBE_RESPONSE_BYTES {
            overflowed = true;
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    let _ = unsafe { WaitForSingleObject(proc_guard.0, 500) };
    if overflowed || out.is_empty() {
        return Ok(Vec::new());
    }
    Ok(serde_json::from_slice::<Vec<PathBuf>>(&out).unwrap_or_default())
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
