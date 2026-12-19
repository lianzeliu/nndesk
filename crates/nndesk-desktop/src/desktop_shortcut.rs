//! 桌面快捷方式创建（Windows `.lnk`）：右键主机「创建桌面快捷方式」经桥接层落到这里，
//! 生成目标为当前 exe、参数 `--connect <自定义 ID 或 EndpointId>` 的快捷方式，双击即快速连接。
//!
//! 设计取舍：不依赖 `windows-sys` 的 COM 接口生成层（本机 Linux 无法校验其形态），
//! 直接以自声明 vtable + `extern "system"` 调 `ole32`/`shell32` 的 `IShellLinkW`/`IPersistFile`，
//! 布局与 Windows SDK 头文件一致；非 Windows 平台返回明确不支持错误。
//!
//! @author kongweiguang

/// 清理快捷方式文件名：替换 Windows 非法字符、去首尾空格与点、限长，空名回退 `nnDesk`。
#[cfg(windows)]
pub(crate) fn sanitize_shortcut_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    let capped: String = trimmed.chars().take(80).collect();
    let capped = capped.trim().trim_matches('.').trim().to_owned();
    if capped.is_empty() {
        "nnDesk".to_owned()
    } else {
        capped
    }
}

/// 在系统桌面创建连接指定主机的快捷方式，返回生成的 `.lnk` 完整路径。
#[cfg(windows)]
pub(crate) fn create_desktop_shortcut(name: &str, target: &str) -> Result<String, String> {
    windows_impl::create(name, target)
}

/// 非 Windows 平台暂不支持桌面快捷方式，明确报错供 UI 提示。
#[cfg(not(windows))]
pub(crate) fn create_desktop_shortcut(_name: &str, _target: &str) -> Result<String, String> {
    Err("当前平台不支持创建桌面快捷方式".to_owned())
}

#[cfg(windows)]
mod windows_impl {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::PathBuf,
        ptr,
    };

    /// COM GUID 布局（与 Windows SDK `GUID` 一致）。
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const CLSID_SHELL_LINK: Guid = Guid {
        data1: 0x0002_1401,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_ISHELL_LINK_W: Guid = Guid {
        data1: 0x0002_14F9,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_IPERSIST_FILE: Guid = Guid {
        data1: 0x0000_010B,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const FOLDERID_DESKTOP: Guid = Guid {
        data1: 0xB4BF_CC3A,
        data2: 0xDB2C,
        data3: 0x424C,
        data4: [0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41],
    };

    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;

    type Hresult = i32;
    type WidePtr = *const u16;

    /// `IUnknown` vtable 前三项（所有 COM 接口共享）。
    #[repr(C)]
    struct IUnknownVtbl {
        query_interface: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *const Guid,
            *mut *mut core::ffi::c_void,
        ) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
        release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    }

    /// `IShellLinkW` vtable：IUnknown(3) + IPersist::GetClassID(1) + 本接口方法（顺序同 SDK）。
    #[repr(C)]
    struct IShellLinkWVtbl {
        unknown: IUnknownVtbl,
        get_class_id: usize,
        get_path: usize,
        get_id_list: usize,
        set_id_list: usize,
        get_description: usize,
        set_description: unsafe extern "system" fn(*mut core::ffi::c_void, WidePtr) -> Hresult,
        get_working_directory: usize,
        set_working_directory:
            unsafe extern "system" fn(*mut core::ffi::c_void, WidePtr) -> Hresult,
        get_arguments: usize,
        set_arguments: unsafe extern "system" fn(*mut core::ffi::c_void, WidePtr) -> Hresult,
        get_hotkey: usize,
        set_hotkey: usize,
        get_show_cmd: usize,
        set_show_cmd: usize,
        get_icon_location: usize,
        set_icon_location:
            unsafe extern "system" fn(*mut core::ffi::c_void, WidePtr, i32) -> Hresult,
        set_relative_path: usize,
        resolve: usize,
        set_path: unsafe extern "system" fn(*mut core::ffi::c_void, WidePtr) -> Hresult,
    }

    /// `IPersistFile` vtable：IUnknown(3) + IPersist::GetClassID(1) + IsDirty/Load/Save/…。
    #[repr(C)]
    struct IPersistFileVtbl {
        unknown: IUnknownVtbl,
        get_class_id: usize,
        is_dirty: usize,
        load: usize,
        save: unsafe extern "system" fn(*mut core::ffi::c_void, WidePtr, i32) -> Hresult,
        save_completed: usize,
        get_cur_file: usize,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut core::ffi::c_void, co_init: u32) -> Hresult;
        fn CoUninitialize();
        fn CoCreateInstance(
            clsid: *const Guid,
            outer: *mut core::ffi::c_void,
            cls_context: u32,
            iid: *const Guid,
            ppv: *mut *mut core::ffi::c_void,
        ) -> Hresult;
        fn CoTaskMemFree(ptr: *mut core::ffi::c_void);
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            flags: u32,
            token: *mut core::ffi::c_void,
            path: *mut *mut u16,
        ) -> Hresult;
    }

    /// COM 接口 RAII 包装：析构时 `Release`，避免任何错误路径泄漏引用计数。
    struct ComPtr<V> {
        ptr: *mut core::ffi::c_void,
        _marker: std::marker::PhantomData<*const V>,
    }

    impl<V> ComPtr<V> {
        /// 取 vtable 引用（调用方保证 `ptr` 为对应接口指针）。
        unsafe fn vtbl(&self) -> &V {
            unsafe { &**(self.ptr as *const *const V) }
        }
    }

    impl<V> Drop for ComPtr<V> {
        /// 释放 COM 引用计数。
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                let unknown = unsafe { &**(self.ptr as *const *const IUnknownVtbl) };
                unsafe { (unknown.release)(self.ptr) };
            }
        }
    }

    /// 字符串转 NUL 结尾 UTF-16，供 COM 接口入参。
    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// HRESULT 转中文错误（附十六进制码便于排查）。
    fn check(hr: Hresult, what: &str) -> Result<(), String> {
        if hr >= 0 {
            Ok(())
        } else {
            Err(format!("{what}失败（HRESULT 0x{:08X}）", hr as u32))
        }
    }

    /// 解析当前用户桌面目录：优先 `SHGetKnownFolderPath(FOLDERID_Desktop)`（含 OneDrive 重定向），
    /// 失败回退 `%USERPROFILE%\Desktop`。
    fn desktop_dir() -> Result<PathBuf, String> {
        let mut raw: *mut u16 = ptr::null_mut();
        let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_DESKTOP, 0, ptr::null_mut(), &mut raw) };
        if hr >= 0 && !raw.is_null() {
            let mut len = 0usize;
            while unsafe { *raw.add(len) } != 0 {
                len += 1;
            }
            let path = PathBuf::from(OsString::from_wide(unsafe {
                std::slice::from_raw_parts(raw, len)
            }));
            unsafe { CoTaskMemFree(raw as *mut core::ffi::c_void) };
            return Ok(path);
        }
        std::env::var_os("USERPROFILE")
            .map(|home| PathBuf::from(home).join("Desktop"))
            .ok_or_else(|| "无法定位桌面目录".to_owned())
    }

    /// 创建 `.lnk`：目标当前 exe、参数 `--connect <target>`、图标取 exe 自带图标（索引 0）；
    /// 同名已存在时自动加序号后缀，绝不覆盖用户已有快捷方式。
    pub(super) fn create(name: &str, target: &str) -> Result<String, String> {
        let exe = std::env::current_exe().map_err(|err| format!("无法定位程序路径：{err}"))?;
        let desktop = desktop_dir()?;
        let base = super::sanitize_shortcut_name(name);
        let mut link_path = desktop.join(format!("{base}.lnk"));
        let mut suffix = 2u32;
        while link_path.exists() {
            link_path = desktop.join(format!("{base} ({suffix}).lnk"));
            suffix += 1;
        }

        // COM 套间：已初始化为其他模式（RPC_E_CHANGED_MODE）时沿用现有套间且不配对 Uninitialize。
        let init_hr = unsafe { CoInitializeEx(ptr::null_mut(), COINIT_APARTMENTTHREADED) };
        let need_uninit = init_hr >= 0;
        if init_hr < 0 && init_hr != RPC_E_CHANGED_MODE {
            return Err(format!(
                "初始化 COM 失败（HRESULT 0x{:08X}）",
                init_hr as u32
            ));
        }
        let result = create_link(&exe, &link_path, name, target);
        if need_uninit {
            unsafe { CoUninitialize() };
        }
        result.map(|()| link_path.to_string_lossy().into_owned())
    }

    /// 经 `IShellLinkW` 组装并以 `IPersistFile::Save` 落盘快捷方式。
    fn create_link(
        exe: &std::path::Path,
        link_path: &std::path::Path,
        name: &str,
        target: &str,
    ) -> Result<(), String> {
        let mut raw_link: *mut core::ffi::c_void = ptr::null_mut();
        check(
            unsafe {
                CoCreateInstance(
                    &CLSID_SHELL_LINK,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_ISHELL_LINK_W,
                    &mut raw_link,
                )
            },
            "创建快捷方式对象",
        )?;
        let link = ComPtr::<IShellLinkWVtbl> {
            ptr: raw_link,
            _marker: std::marker::PhantomData,
        };
        let vtbl = unsafe { link.vtbl() };
        let exe_wide = wide(&exe.to_string_lossy());
        // 目标为 alias/EndpointId（无空格），仍按需加引号防未来目标含空格时参数被拆。
        let args = if target.contains(char::is_whitespace) {
            format!("--connect \"{target}\"")
        } else {
            format!("--connect {target}")
        };
        check(
            unsafe { (vtbl.set_path)(link.ptr, exe_wide.as_ptr()) },
            "设置快捷方式目标",
        )?;
        check(
            unsafe { (vtbl.set_arguments)(link.ptr, wide(&args).as_ptr()) },
            "设置快捷方式参数",
        )?;
        if let Some(dir) = exe.parent() {
            let _ = unsafe {
                (vtbl.set_working_directory)(link.ptr, wide(&dir.to_string_lossy()).as_ptr())
            };
        }
        let _ = unsafe { (vtbl.set_icon_location)(link.ptr, exe_wide.as_ptr(), 0) };
        let _ = unsafe {
            (vtbl.set_description)(link.ptr, wide(&format!("nnDesk 连接 {name}")).as_ptr())
        };

        let mut raw_persist: *mut core::ffi::c_void = ptr::null_mut();
        check(
            unsafe {
                (vtbl.unknown.query_interface)(link.ptr, &IID_IPERSIST_FILE, &mut raw_persist)
            },
            "获取快捷方式保存接口",
        )?;
        let persist = ComPtr::<IPersistFileVtbl> {
            ptr: raw_persist,
            _marker: std::marker::PhantomData,
        };
        check(
            unsafe {
                (persist.vtbl().save)(persist.ptr, wide(&link_path.to_string_lossy()).as_ptr(), 1)
            },
            "保存桌面快捷方式",
        )
    }
}
