//! Windows `CF_HDROP` 原生剪贴板文件列表读写实现（作为 `clipboard_files` 内部平台子模块挂载）。
//!
//! 跨会话用户令牌命名管道探针已拆入子模块 `clipboard_files_win_probe.rs`。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, path::PathBuf, ptr};

use windows::Win32::{
    Foundation::GetLastError,
    UI::Shell::{DragQueryFileW, HDROP},
};

use super::{
    ClipboardFileFallback, HRESULT_CLIPBRD_E_BAD_DATA, HRESULT_CLIPBRD_E_CANT_OPEN,
    HRESULT_DV_E_DVASPECT, HRESULT_DV_E_FORMATETC, HRESULT_DV_E_LINDEX, HRESULT_DV_E_TYMED,
    HRESULT_RPC_E_CHANGED_MODE, MAX_CLIPBOARD_FILES_COUNT, OleGetDataDisposition,
    classify_ole_getdata_hresult, decide_clipboard_file_fallback,
};
use crate::error::InfraError;

#[path = "clipboard_files_win_probe.rs"]
mod probe;

pub(super) use probe::{
    CLIPBOARD_FILES_PROBE_ARG, enable_windows_service_clipboard_probe,
    is_eligible_for_user_token_probe, run_clipboard_files_probe_child,
    run_probe_pipe_exchange_for_test,
};

const CF_UNICODETEXT_FORMAT: u32 = 13;
const CF_HDROP_FORMAT: u32 = 15;
const GMEM_MOVEABLE_ZERO: u32 = 0x0002 | 0x0040;

// 编译期校验跨平台 HRESULT 常量与 `windows::Win32::Foundation::*` 逐位相等，杜绝漂移。
const _: () = {
    use windows::Win32::Foundation::{
        CLIPBRD_E_BAD_DATA, CLIPBRD_E_CANT_OPEN, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX,
        DV_E_TYMED, RPC_E_CHANGED_MODE,
    };
    assert!(HRESULT_DV_E_FORMATETC == DV_E_FORMATETC.0);
    assert!(HRESULT_DV_E_LINDEX == DV_E_LINDEX.0);
    assert!(HRESULT_DV_E_TYMED == DV_E_TYMED.0);
    assert!(HRESULT_DV_E_DVASPECT == DV_E_DVASPECT.0);
    assert!(HRESULT_CLIPBRD_E_CANT_OPEN == CLIPBRD_E_CANT_OPEN.0);
    assert!(HRESULT_CLIPBRD_E_BAD_DATA == CLIPBRD_E_BAD_DATA.0);
    assert!(HRESULT_RPC_E_CHANGED_MODE == RPC_E_CHANGED_MODE.0);
};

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

/// 剪贴板打开锁守卫，确保任意退出路径都配对调用 `CloseClipboard`。
struct ClipboardOpenGuard;

impl Drop for ClipboardOpenGuard {
    /// 离开作用域时确保与成功的 `OpenClipboard` 配对关闭剪贴板锁。
    fn drop(&mut self) {
        // SAFETY: 仅在 `OpenClipboard` 成功后构造本守卫。
        let _ = unsafe { CloseClipboard() };
    }
}

/// OLE 单元初始化守卫，确保成功的 `OleInitialize`（含 `S_OK`/`S_FALSE`）在退出时严格配对 `OleUninitialize`。
struct OleInitGuard;

impl Drop for OleInitGuard {
    /// 离开作用域时配对释放当前线程 OLE 引用计数。
    fn drop(&mut self) {
        // SAFETY: 仅在 `OleInitialize(None)` 返回 `Ok(())` 后构造本守卫。
        unsafe {
            windows::Win32::System::Ole::OleUninitialize();
        }
    }
}

/// 独占 Win32 内核句柄守卫（由探针子模块复用）。
struct OwnedHandle(windows::Win32::Foundation::HANDLE);

impl Drop for OwnedHandle {
    /// 离开作用域时关闭独占持有的 Win32 内核句柄，防止异常早退或错误路径泄漏句柄。
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄由本守卫独占持有，析构阶段仅关闭一次。
            if let Err(err) = unsafe { windows::Win32::Foundation::CloseHandle(self.0) } {
                tracing::warn!(error = %err, "关闭剪贴板探针内核句柄失败");
            }
        }
    }
}

/// 只读查询当前进程主令牌用户 SID，供探针资格核验与测试管道 ACL 构造复用。
fn current_process_user_sid() -> Option<String> {
    use windows::Win32::{
        Foundation::HANDLE,
        Security::TOKEN_QUERY,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut raw_token = HANDLE::default();
    // SAFETY: 只读打开当前进程令牌查询用户 SID，交由 `OwnedHandle` 配对关闭。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.is_err()
        || raw_token.is_invalid()
    {
        return None;
    }
    let _guard = OwnedHandle(raw_token);
    crate::platform::win_user_process::token_user_sid_string_raw(raw_token.0)
}

/// 读取 Windows 系统剪贴板中的 `CF_HDROP` 本地文件路径列表（至多 `MAX_CLIPBOARD_FILES_COUNT` 项）。
pub(super) fn read_cf_hdrop() -> Result<Vec<PathBuf>, InfraError> {
    read_cf_hdrop_inner(true)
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

/// 核心 `CF_HDROP` 读取逻辑。
///
/// 设计原因：
/// - 改为直接调用 `IsClipboardFormatAvailable(data_object_fmt)` 与 `CF_UNICODETEXT`，消除旧版
///   64 项 `EnumClipboardFormats` 截断盲区；
/// - 兜底分流统一复用纯函数 `decide_clipboard_file_fallback`，保证“文件+文本混合剪贴板”
///   在系统已宣告 `CF_HDROP` 时绝不会被 `CF_UNICODETEXT` 误跳过，同时保护纯文本高频路径。
pub(super) fn read_cf_hdrop_inner(
    allow_user_token_probe: bool,
) -> Result<Vec<PathBuf>, InfraError> {
    // Windows 服务 `--worker` 的线程可能未附着至当前活动输入桌面；先同步桌面句柄再读剪贴板。
    let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();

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
        let win32_err = unsafe { GetLastError().0 };
        return Err(InfraError::Clipboard {
            reason: format!("打开 Windows 剪贴板读取 CF_HDROP 失败（Win32 错误 {win32_err}）"),
        });
    }
    let _guard = ClipboardOpenGuard;

    let hdrop_available = unsafe { IsClipboardFormatAvailable(CF_HDROP_FORMAT) } != 0;
    let raw_handle = unsafe { GetClipboardData(CF_HDROP_FORMAT) };
    if raw_handle != 0 {
        return Ok(extract_paths_from_hdrop(HDROP(raw_handle as *mut c_void)));
    }

    let data_object_fmt = ole_data_object_format_id();
    let has_data_object =
        data_object_fmt != 0 && unsafe { IsClipboardFormatAvailable(data_object_fmt) } != 0;
    let has_unicode_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_FORMAT) } != 0;
    drop(_guard);

    match decide_clipboard_file_fallback(hdrop_available, has_data_object, has_unicode_text) {
        ClipboardFileFallback::Skip => Ok(Vec::new()),
        ClipboardFileFallback::ProbeOrOle { hdrop_available } => {
            if allow_user_token_probe && probe::is_eligible_for_user_token_probe() {
                probe::read_cf_hdrop_via_user_token_probe()
            } else {
                read_cf_hdrop_via_ole(hdrop_available)
            }
        }
    }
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

/// 经 `OleGetClipboard()` → `IDataObject::GetData(CF_HDROP)` 提取当前进程可访问的本地文件列表。
///
/// 设计约束：
/// - `OleInitialize(None)` 失败（含 `RPC_E_CHANGED_MODE`）立即上抛错误，绝不继续调用 OLE 或吞成空列表；
/// - `OleGetClipboard()` 失败与非预期 `tymed` 均保留诊断返回 `Err`（`ReleaseStgMedium` 必须先于返回）；
/// - `GetData` 失败经 `classify_ole_getdata_hresult` 精确分流，仅在确认不含 `CF_HDROP` 时返回空列表。
fn read_cf_hdrop_via_ole(hdrop_available: bool) -> Result<Vec<PathBuf>, InfraError> {
    use windows::Win32::System::{
        Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
        Ole::{OleGetClipboard, OleInitialize, ReleaseStgMedium},
    };

    // SAFETY: `windows-rs` 将 `S_OK`/`S_FALSE` 映射为 `Ok(())`，负 HRESULT 映射为 `Err`；
    // 仅在成功后创建 `OleInitGuard` 以配对调用 `OleUninitialize`。
    if let Err(err) = unsafe { OleInitialize(None) } {
        return Err(InfraError::Clipboard {
            reason: format!(
                "OleInitialize 初始化剪贴板 COM 单元失败（HRESULT=0x{:08X}）：{err}",
                err.code().0 as u32
            ),
        });
    }
    let _ole_guard = OleInitGuard;

    let data_obj = unsafe { OleGetClipboard() }.map_err(|err| InfraError::Clipboard {
        reason: format!(
            "OleGetClipboard 读取失败（HRESULT=0x{:08X}）：{err}",
            err.code().0 as u32
        ),
    })?;
    let fmt = FORMATETC {
        cfFormat: CF_HDROP_FORMAT as u16,
        ptd: ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let mut medium = match unsafe { data_obj.GetData(&fmt) } {
        Ok(m) => m,
        Err(err) => {
            let hr_code = err.code().0;
            return match classify_ole_getdata_hresult(hr_code, hdrop_available) {
                OleGetDataDisposition::EmptyConfirmed => Ok(Vec::new()),
                OleGetDataDisposition::RetryableError { hr_code } => Err(InfraError::Clipboard {
                    reason: format!(
                        "IDataObject::GetData(CF_HDROP) 失败（HRESULT=0x{:08X}，hdrop_available={hdrop_available}）：{err}",
                        hr_code as u32
                    ),
                }),
            };
        }
    };
    if (medium.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
        let tymed = medium.tymed;
        // SAFETY: 介质类型与预期不符时仍必须先释放 `STGMEDIUM`，再向上返回错误避免资源泄漏。
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
        return Err(InfraError::Clipboard {
            reason: format!(
                "IDataObject::GetData(CF_HDROP) 返回意外介质类型 tymed=0x{tymed:08X}（预期 TYMED_HGLOBAL）"
            ),
        });
    }
    // SAFETY: 已核验 `TYMED_HGLOBAL`，`hGlobal` 持有有效 `HDROP` 句柄直至 `ReleaseStgMedium`。
    let files = extract_paths_from_hdrop(unsafe { HDROP(medium.u.hGlobal.0) });
    // SAFETY: 释放由 `GetData` 返回的 `STGMEDIUM`。
    unsafe {
        ReleaseStgMedium(&mut medium);
    }
    Ok(files)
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
