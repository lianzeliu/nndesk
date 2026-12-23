//! Windows OLE 虚拟文件直粘（`OleSetClipboard`）与边缘拖出（`DoDragDrop`）原生适配入口。
//!
//! 线程模型与根因防护：
//! - `place_virtual_files_on_clipboard` 与 `begin_virtual_file_drag_out` **必须**在交互式桌面会话（Session 1+）
//!   的单线程套件（STA）线程上调用，严禁在 Tokio MTA 工作线程或 Windows Session 0 服务监管进程直接调用；
//! - `VirtualFileDataObject` 实现双虚表 `IDataObject`（`OFFSET = 0`）+ `IDataObjectAsyncCapability`（`OFFSET = -1`），
//!   让 Explorer 在独立后台工作线程拉取 `IStream::Read`，彻底消除粘贴大文件卡死 STA 消息泵与 Explorer UI 的缺陷；
//! - 剪贴板挂载时同步暴露私有标记格式 `NNDeskVirtualClipboardOrigin` 并登记 `GetClipboardSequenceNumber()`，
//!   本机剪贴板轮询泵检测到该标记或自有序号时立即跳过，彻底根治 C↔H 双向轮询自回环乒乓风暴。
//!
//! @author kongweiguang

#[cfg(windows)]
mod com_box;
#[cfg(windows)]
mod ole_async_cap;
#[cfg(windows)]
mod ole_data_object;
#[cfg(windows)]
mod ole_medium;
#[cfg(windows)]
mod ole_stream;
mod sta_drag;

use std::{
    marker::PhantomData,
    sync::{Arc, atomic::AtomicBool},
};

#[cfg(windows)]
pub use ole_data_object::{
    clipboard_format_virtual_origin, create_virtual_file_clipboard_data_object,
    create_virtual_file_data_object, system_clipboard_has_win_virtual_origin,
};
#[cfg(windows)]
pub use ole_stream::{create_virtual_file_stream, create_virtual_file_stream_with_cancel};
pub use sta_drag::{
    DragOutCompleteCallback, VirtualFileDragHandle, current_os_thread_id,
    spawn_virtual_file_drag_out, spawn_virtual_file_drag_with_runner,
};

#[cfg(windows)]
use crate::platform::virtual_file_source::{
    VirtualClipboardWriteGuard, record_virtual_clipboard_sequence,
};
use crate::{
    error::InfraError,
    platform::virtual_file_source::{
        MAX_VIRTUAL_FILE_NAME_UTF16_UNITS, VirtualFileChunkSource, VirtualFileDescriptor,
        VirtualFileError, is_own_virtual_clipboard_sequence, is_placing_virtual_clipboard,
    },
};

const WINDOWS_TO_UNIX_EPOCH_SECS: u64 = 11_644_473_600;
const FILETIME_TICKS_PER_SEC: u64 = 10_000_000;

/// Win32 `FILEDESCRIPTORW::cFileName` 固定 UTF-16 数组长度（含末尾 NUL）。
pub const WIN32_FILE_DESCRIPTOR_NAME_LEN: usize = 260;
/// `E_ABORT`（`0x80004004`）：用户或上游主动取消虚拟文件传输。
pub const HRESULT_E_ABORT_CODE: i32 = 0x8000_4004_u32 as i32;
/// `STG_E_INVALIDFUNCTION`（`0x80030001`）：顺序流不支持的操作或非法定位请求。
pub const HRESULT_STG_E_INVALIDFUNCTION_CODE: i32 = 0x8003_0001_u32 as i32;
/// `STG_E_READFAULT`（`0x8003001E`）：远端拉流失败、超时、断链或长度校验异常。
pub const HRESULT_STG_E_READFAULT_CODE: i32 = 0x8003_001E_u32 as i32;
/// `E_INVALIDARG`（`0x80070057`）：虚拟文件参数或索引非法。
pub const HRESULT_E_INVALIDARG_CODE: i32 = 0x8007_0057_u32 as i32;

/// Windows 边缘 Drag-Out（`DoDragDrop`）的最终交互结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualFileDragOutcome {
    DroppedCopy,
    Cancelled,
    Rejected,
}

/// 非阻塞判断当前系统剪贴板是否由本进程挂载的远端虚拟文件占位（Windows 检测私有格式 + 序列号，跨平台检测自有序号与写入窗口）。
pub fn system_clipboard_has_virtual_origin_marker() -> bool {
    if is_placing_virtual_clipboard() {
        return true;
    }
    if crate::platform::clipboard_privacy::system_clipboard_change_sequence()
        .is_some_and(is_own_virtual_clipboard_sequence)
    {
        return true;
    }
    #[cfg(windows)]
    {
        if system_clipboard_has_win_virtual_origin() {
            return true;
        }
    }
    false
}

/// 将虚拟文件名编码为 Win32 `FILEDESCRIPTORW::cFileName` 所需的 260 单位 NUL 结尾 UTF-16 缓冲区。
pub fn encode_file_descriptor_utf16(name: &str) -> [u16; WIN32_FILE_DESCRIPTOR_NAME_LEN] {
    let mut buf = [0u16; WIN32_FILE_DESCRIPTOR_NAME_LEN];
    for (slot, unit) in buf
        .iter_mut()
        .take(MAX_VIRTUAL_FILE_NAME_UTF16_UNITS)
        .zip(name.encode_utf16())
    {
        *slot = unit;
    }
    buf
}

/// 将 Unix 纪元秒转换为 Win32 `FILETIME` 的 `(dwLowDateTime, dwHighDateTime)` 二元组。
pub fn unix_secs_to_win32_filetime(unix_secs: u64) -> (u32, u32) {
    let ticks = unix_secs
        .saturating_add(WINDOWS_TO_UNIX_EPOCH_SECS)
        .saturating_mul(FILETIME_TICKS_PER_SEC);
    (ticks as u32, (ticks >> 32) as u32)
}

/// 将平台无关 `VirtualFileError` 映射为 Windows COM/OLE 标准 `HRESULT` 数值码。
pub fn map_virtual_file_error_to_hresult_code(error: &VirtualFileError) -> i32 {
    match error {
        VirtualFileError::Cancelled { .. } => HRESULT_E_ABORT_CODE,
        VirtualFileError::UnsupportedSeek { .. } => HRESULT_STG_E_INVALIDFUNCTION_CODE,
        VirtualFileError::InvalidFileName { .. } | VirtualFileError::InvalidFileIndex { .. } => {
            HRESULT_E_INVALIDARG_CODE
        }
        VirtualFileError::TimedOut { .. }
        | VirtualFileError::Disconnected { .. }
        | VirtualFileError::RemoteIo { .. }
        | VirtualFileError::SizeOverflow { .. }
        | VirtualFileError::UnexpectedEof { .. }
        | VirtualFileError::LocalIo { .. } => HRESULT_STG_E_READFAULT_CODE,
    }
}

#[cfg(windows)]
mod win_sta {
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};

    use crate::error::InfraError;

    pub(super) struct OleStaGuard;

    impl OleStaGuard {
        /// 在当前交互式 STA 线程上初始化 Windows OLE 运行时。
        pub(super) fn enter() -> Result<Self, InfraError> {
            // SAFETY: 在 STA 线程上初始化 OLE 并在 `Drop` 中严格配对反初始化。
            unsafe { OleInitialize(None) }.map_err(|err| InfraError::Clipboard {
                reason: format!(
                    "初始化 Windows OLE STA 线程失败（请在 UI 主线程或专用 STA 线程调用，避免 MTA 线程）：{err}"
                ),
            })?;
            Ok(Self)
        }
    }

    impl Drop for OleStaGuard {
        /// 退出作用域时与 `OleInitialize` 严格 1:1 配对反初始化 OLE。
        fn drop(&mut self) {
            // SAFETY: 与 `OleStaGuard::enter` 中的 `OleInitialize` 严格配对。
            unsafe {
                OleUninitialize();
            }
        }
    }
}

/// Windows 剪贴板虚拟文件投放会话句柄（`!Send`，绑定至创建它的交互式 STA 线程）。
pub struct VirtualFileClipboardSession {
    #[cfg(windows)]
    data_object: windows::Win32::System::Com::IDataObject,
    #[cfg(windows)]
    cleared: bool,
    #[cfg(windows)]
    sequence_after_place: Option<u64>,
    #[cfg(windows)]
    _sta_guard: win_sta::OleStaGuard,
    _not_send: PhantomData<*const ()>,
}

impl VirtualFileClipboardSession {
    /// 返回 `OleSetClipboard` 成功后立即观测到的系统剪贴板变更序号。
    pub fn clipboard_sequence_after_place(&self) -> Option<u64> {
        #[cfg(windows)]
        {
            self.sequence_after_place
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// 判断当前虚拟文件对象是否仍为系统 OLE 剪贴板的活动所有者（精确校验 `S_OK`，避免将 `S_FALSE` 误判为当前持有）。
    pub fn is_current(&self) -> bool {
        #[cfg(windows)]
        {
            if self.cleared {
                return false;
            }
            if let (Some(our_seq), Some(cur_seq)) = (
                self.sequence_after_place,
                crate::platform::clipboard_privacy::system_clipboard_change_sequence(),
            ) && our_seq != cur_seq
            {
                return false;
            }
            // 严禁使用 `windows::Win32::System::Ole::OleIsCurrentClipboard().is_ok()`：
            // `windows-core` 对 `S_FALSE`（0x00000001）也会返回 `Ok(())`，必须直调底层 `HRESULT` 严格比对 `S_OK`。
            #[link(name = "ole32")]
            unsafe extern "system" {
                fn OleIsCurrentClipboard(
                    p_data_obj: *mut std::ffi::c_void,
                ) -> windows::core::HRESULT;
            }
            use windows::core::Interface;
            // SAFETY: 在持有 `OleStaGuard` 的同一 STA 线程查询当前 OLE 剪贴板所有者，`as_raw()` 返回有效 COM 指针。
            let hr = unsafe { OleIsCurrentClipboard(self.data_object.as_raw()) };
            hr == windows::Win32::Foundation::S_OK && system_clipboard_has_win_virtual_origin()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 主动撤销当前虚拟文件剪贴板注册（若用户已复制新内容则绝不误覆盖）。
    pub fn clear(&mut self) -> Result<(), InfraError> {
        #[cfg(windows)]
        {
            if self.cleared {
                return Ok(());
            }
            if self.is_current() {
                let _write_guard = VirtualClipboardWriteGuard::enter();
                // SAFETY: 仅在确认当前剪贴板仍由本对象持有时置空 OLE 剪贴板。
                unsafe { windows::Win32::System::Ole::OleSetClipboard(None) }.map_err(|err| {
                    InfraError::Clipboard {
                        reason: format!("清理 Windows OLE 虚拟文件剪贴板失败：{err}"),
                    }
                })?;
                if let Some(seq) =
                    crate::platform::clipboard_privacy::system_clipboard_change_sequence()
                {
                    record_virtual_clipboard_sequence(seq);
                }
            }
            self.cleared = true;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err(InfraError::Unsupported {
                feature: "win_virtual_file_clipboard",
                reason: "仅 Windows 平台支持 OLE 虚拟文件剪贴板直粘".to_string(),
            })
        }
    }

    /// 在 Windows 平台上返回内部 `IDataObject` 引用。
    #[cfg(windows)]
    pub fn data_object(&self) -> &windows::Win32::System::Com::IDataObject {
        &self.data_object
    }
}

impl Drop for VirtualFileClipboardSession {
    /// 会话句柄释放时若剪贴板仍由本虚拟文件对象持有则自动撤回。
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let _ = self.clear();
        }
    }
}

/// Windows 服务 `--worker` 进程生命周期级 COM 安全守卫：
/// 保持一次 `CoInitializeEx(COINIT_MULTITHREADED)` 存活直至进程退出，防止进程内 COM 引用计数归零导致
/// `CoInitializeSecurity` 策略被 Windows 重置。
///
/// 通过 `PhantomData<*mut ()>` 显式禁止跨线程 `Send`/`Sync`，保证 `CoUninitialize` 严格在初始化线程配对释放。
pub struct WorkerComSecurityGuard {
    #[cfg(windows)]
    should_uninit: bool,
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl Drop for WorkerComSecurityGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.should_uninit {
            // SAFETY: 与 `configure_service_worker_com_security` 中成功的 `CoInitializeEx` 严格 1:1 配对。
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

/// 为 Windows 服务拉起的交互式 `--worker` 进程初始化最小权限本地 COM 安全描述符：
#[cfg(windows)]
struct OwnedAbsoluteSecurityDescriptor {
    abs_sd_buf: Vec<u8>,
    _dacl_buf: Vec<u8>,
    _sacl_buf: Vec<u8>,
    _owner_buf: Vec<u8>,
    _group_buf: Vec<u8>,
}

#[cfg(windows)]
impl OwnedAbsoluteSecurityDescriptor {
    fn as_ptr(&mut self) -> windows::Win32::Security::PSECURITY_DESCRIPTOR {
        windows::Win32::Security::PSECURITY_DESCRIPTOR(self.abs_sd_buf.as_mut_ptr().cast())
    }
}

/// 构造并校验证明可用于 `CoInitializeSecurity` 的绝对安全描述符（`ConvertStringSecurityDescriptorToSecurityDescriptorW` + `MakeAbsoluteSD` + `IsValidSecurityDescriptor`）。
#[cfg(windows)]
fn build_worker_com_absolute_sd() -> Result<OwnedAbsoluteSecurityDescriptor, InfraError> {
    use windows::{
        Win32::{
            Foundation::{ERROR_INSUFFICIENT_BUFFER, HLOCAL, LocalFree},
            Security::{
                ACL,
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                IsValidSecurityDescriptor, MakeAbsoluteSD, PSECURITY_DESCRIPTOR, PSID,
                SECURITY_DESCRIPTOR,
            },
        },
        core::PCWSTR,
    };

    // 仅授予本地 COM 执行权限（0x3 = COM_RIGHTS_EXECUTE | COM_RIGHTS_EXECUTE_LOCAL），严禁开放远程 COM；
    // 优先绑定当前已验证交互会话用户 SID，若服务启动时尚无登录用户则回落 `IU`。
    let user_ace = crate::platform::win_session::resolve_active_console_user_identity()
        .map(|(_, sid)| sid)
        .filter(|sid| crate::platform::win_user_process::is_interactive_user_sid(sid))
        .unwrap_or_else(|| "IU".to_owned());
    let sddl = format!("O:SYG:SYD:(A;;0x3;;;SY)(A;;0x3;;;BA)(A;;0x3;;;{user_ace})\0");
    let wide: Vec<u16> = sddl.encode_utf16().collect();
    let mut self_rel_sd = PSECURITY_DESCRIPTOR::default();

    // SAFETY: `wide` 为合法 NUL 结尾 UTF-16 SDDL 字符串，`self_rel_sd` 经 `LocalFree` 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            SDDL_REVISION_1,
            &mut self_rel_sd,
            None,
        )
    }
    .map_err(|err| InfraError::Clipboard {
        reason: format!("构造 Worker COM 安全描述符失败：{err}"),
    })?;

    // `CoInitializeSecurity` 严禁传入自相对安全描述符（会报 E_INVALIDARG），必须先经 `MakeAbsoluteSD` 转换。
    let mut abs_sd_size = 0u32;
    let mut dacl_size = 0u32;
    let mut sacl_size = 0u32;
    let mut owner_size = 0u32;
    let mut group_size = 0u32;
    // SAFETY: 首次探测各缓冲区所需字节数，期望返回 `ERROR_INSUFFICIENT_BUFFER`。
    let probe_res = unsafe {
        MakeAbsoluteSD(
            self_rel_sd,
            None,
            &mut abs_sd_size,
            None,
            &mut dacl_size,
            None,
            &mut sacl_size,
            None,
            &mut owner_size,
            None,
            &mut group_size,
        )
    };
    if let Err(err) = probe_res
        && err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult()
    {
        // SAFETY: 释放自相对安全描述符。
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self_rel_sd.0)));
        }
        return Err(InfraError::Clipboard {
            reason: format!("探测绝对 COM 安全描述符缓冲区失败：{err}"),
        });
    }

    let mut abs_sd_buf =
        vec![0u8; abs_sd_size.max(std::mem::size_of::<SECURITY_DESCRIPTOR>() as u32) as usize];
    let mut dacl_buf = vec![0u8; dacl_size as usize];
    let mut sacl_buf = vec![0u8; sacl_size as usize];
    let mut owner_buf = vec![0u8; owner_size as usize];
    let mut group_buf = vec![0u8; group_size as usize];

    let abs_sd_ptr = PSECURITY_DESCRIPTOR(abs_sd_buf.as_mut_ptr().cast());
    let dacl_ptr = (!dacl_buf.is_empty()).then(|| dacl_buf.as_mut_ptr().cast::<ACL>());
    let sacl_ptr = (!sacl_buf.is_empty()).then(|| sacl_buf.as_mut_ptr().cast::<ACL>());
    let owner_ptr = (!owner_buf.is_empty()).then(|| PSID(owner_buf.as_mut_ptr().cast()));
    let group_ptr = (!group_buf.is_empty()).then(|| PSID(group_buf.as_mut_ptr().cast()));

    // SAFETY: 所有缓冲区按首次探测长度精确分配并在返回结构体内保持存活。
    let make_res = unsafe {
        MakeAbsoluteSD(
            self_rel_sd,
            Some(abs_sd_ptr),
            &mut abs_sd_size,
            dacl_ptr,
            &mut dacl_size,
            sacl_ptr,
            &mut sacl_size,
            owner_ptr,
            &mut owner_size,
            group_ptr,
            &mut group_size,
        )
    };
    // SAFETY: `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的自相对描述符已转换完毕，立即释放。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(self_rel_sd.0)));
    }
    make_res.map_err(|err| InfraError::Clipboard {
        reason: format!("转换绝对 COM 安全描述符失败：{err}"),
    })?;

    // SAFETY: `abs_sd_ptr` 及其关联子缓冲区仍在本函数栈上存活，只读校验其结构合法性。
    if !unsafe { IsValidSecurityDescriptor(abs_sd_ptr) }.as_bool() {
        return Err(InfraError::Clipboard {
            reason: "转换后的绝对 COM 安全描述符未通过 IsValidSecurityDescriptor 校验".to_owned(),
        });
    }

    Ok(OwnedAbsoluteSecurityDescriptor {
        abs_sd_buf,
        _dacl_buf: dacl_buf,
        _sacl_buf: sacl_buf,
        _owner_buf: owner_buf,
        _group_buf: group_buf,
    })
}

/// 供确定性回归测试直接验证绝对 COM 安全描述符构造与合法性（不受进程内 `RPC_E_TOO_LATE` 干扰）。
#[doc(hidden)]
pub fn validate_worker_com_absolute_security_descriptor() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        let _ = build_worker_com_absolute_sd()?;
    }
    Ok(())
}

/// 允许 `LocalSystem`（`SY`）、管理员（`BA`）与交互式登录用户（`IU`）进行本地 COM 调用（`COM_RIGHTS_EXECUTE | COM_RIGHTS_EXECUTE_LOCAL = 0x3`），
/// 解决 `SYSTEM` 权限 `--worker` 调用 `OleSetClipboard` 后普通用户权限的 `explorer.exe` 粘贴被 COM 拦截（`E_ACCESSDENIED`）的问题。
pub fn configure_service_worker_com_security() -> Result<WorkerComSecurityGuard, InfraError> {
    #[cfg(windows)]
    {
        use windows::Win32::{
            Foundation::{RPC_E_CHANGED_MODE, RPC_E_TOO_LATE},
            System::Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoInitializeSecurity, CoUninitialize,
                EOAC_NONE, RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IDENTIFY,
            },
        };

        let mut abs_sd = build_worker_com_absolute_sd()?;
        let abs_sd_ptr = abs_sd.as_ptr();

        // SAFETY: `CoInitializeSecurity` 要求当前线程已初始化 COM；显式区分成功、`RPC_E_CHANGED_MODE` 与真实错误，
        // 仅在 `CoInitializeEx` 成功时由 `WorkerComSecurityGuard` 负责配对 `CoUninitialize`。
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_init_ok = if com_hr.is_ok() {
            true
        } else if com_hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(InfraError::Clipboard {
                reason: format!("初始化 Worker COM 套件失败：{com_hr:?}"),
            });
        };

        // SAFETY: `abs_sd` 在 `CoInitializeSecurity` 完成前保持存活，重复调用返回 `RPC_E_TOO_LATE` 视为幂等成功。
        let init_res = unsafe {
            CoInitializeSecurity(
                Some(abs_sd_ptr),
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IDENTIFY,
                None,
                EOAC_NONE,
                None,
            )
        };

        match init_res {
            Ok(()) => Ok(WorkerComSecurityGuard {
                should_uninit: com_init_ok,
                _not_send_sync: std::marker::PhantomData,
            }),
            Err(err) if err.code() == RPC_E_TOO_LATE => Ok(WorkerComSecurityGuard {
                should_uninit: com_init_ok,
                _not_send_sync: std::marker::PhantomData,
            }),
            Err(err) => {
                if com_init_ok {
                    // SAFETY: 失败路径立即释放刚初始化的 COM 引用。
                    unsafe {
                        CoUninitialize();
                    }
                }
                Err(InfraError::Clipboard {
                    reason: format!("初始化 Worker COM 安全策略失败：{err}"),
                })
            }
        }
    }

    #[cfg(not(windows))]
    {
        Ok(WorkerComSecurityGuard {
            _not_send_sync: std::marker::PhantomData,
        })
    }
}

/// 将虚拟文件/文件夹清单以双虚表延迟渲染 OLE `IDataObject` 放入 Windows 系统剪贴板，
/// 同步附带 `NNDeskVirtualClipboardOrigin` 标记与序列号登记防自回环。
pub fn place_virtual_files_on_clipboard(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<VirtualFileClipboardSession, InfraError> {
    #[cfg(windows)]
    {
        let sta_guard = win_sta::OleStaGuard::enter()?;
        let data_object = create_virtual_file_clipboard_data_object(files, source)?;
        let _write_guard = VirtualClipboardWriteGuard::enter();
        // SAFETY: 当前线程已由 `sta_guard` 确认为有效 OLE STA 线程，`data_object` 为合法双虚表 COM 对象。
        unsafe { windows::Win32::System::Ole::OleSetClipboard(&data_object) }.map_err(|err| {
            InfraError::Clipboard {
                reason: format!("通过 OleSetClipboard 注册虚拟文件失败：{err}"),
            }
        })?;

        let sequence_after_place =
            crate::platform::clipboard_privacy::system_clipboard_change_sequence();
        if let Some(seq) = sequence_after_place {
            record_virtual_clipboard_sequence(seq);
        }
        Ok(VirtualFileClipboardSession {
            data_object,
            cleared: false,
            sequence_after_place,
            _sta_guard: sta_guard,
            _not_send: PhantomData,
        })
    }

    #[cfg(not(windows))]
    {
        let _ = (files, source);
        Err(InfraError::Unsupported {
            feature: "win_virtual_file_clipboard",
            reason: "仅 Windows 平台支持通过 OleSetClipboard 投放虚拟文件".to_string(),
        })
    }
}

/// 在当前 Windows STA 线程启动原生边缘 Drag-Out（`DoDragDrop`）。
pub fn begin_virtual_file_drag_out(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> Result<VirtualFileDragOutcome, InfraError> {
    #[cfg(windows)]
    {
        use windows::Win32::{
            Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP},
            System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop},
        };

        let _sta_guard = win_sta::OleStaGuard::enter()?;
        let file_count = files.len();
        let data_object = create_virtual_file_data_object(files, Arc::clone(&source))?;
        let cancelled = cancel_flag.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let drop_source = ole_async_cap::create_virtual_file_drop_source(cancelled);
        let mut final_effect = DROPEFFECT_NONE;

        // SAFETY: 当前线程已处于 OLE STA，传入有效双虚表 `IDataObject` 与 `IDropSource` 发起模态拖放循环。
        let hr = unsafe {
            DoDragDrop(
                &data_object,
                &drop_source,
                DROPEFFECT_COPY,
                &mut final_effect as *mut DROPEFFECT,
            )
        };

        if hr == DRAGDROP_S_DROP {
            return Ok(if final_effect != DROPEFFECT_NONE {
                VirtualFileDragOutcome::DroppedCopy
            } else {
                VirtualFileDragOutcome::Rejected
            });
        }
        if hr == DRAGDROP_S_CANCEL {
            for idx in 0..file_count {
                source.cancel(idx);
            }
            return Ok(VirtualFileDragOutcome::Cancelled);
        }

        Err(InfraError::Clipboard {
            reason: format!(
                "Windows DoDragDrop 虚拟文件拖出失败（HRESULT=0x{:08X}）",
                hr.0 as u32
            ),
        })
    }

    #[cfg(not(windows))]
    {
        let _ = (files, source, cancel_flag);
        Err(InfraError::Unsupported {
            feature: "win_virtual_file_drag_out",
            reason: "仅 Windows 平台支持 DoDragDrop 虚拟文件边缘拖出".to_string(),
        })
    }
}
