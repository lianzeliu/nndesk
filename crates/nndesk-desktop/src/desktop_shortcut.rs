//! 桌面快捷方式创建（Windows `.lnk`）：右键主机「创建桌面快捷方式」经桥接层落到这里，
//! 生成目标为当前 exe、参数 `--connect <自定义 ID 或 EndpointId>` 的快捷方式，双击即快速连接。
//!
//! 设计取舍：使用 `windows` crate 的正式 COM 绑定（`IShellLinkW`/`IPersistFile`），
//! 不手写 vtable——`IShellLinkW` 直接继承 `IUnknown`（不经 `IPersist`），手写布局极易
//! 错位一格导致调用落到相邻方法上崩溃；非 Windows 平台返回明确不支持错误。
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
    };

    use windows::{
        Win32::{
            Foundation::RPC_E_CHANGED_MODE,
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IPersistFile,
            },
            UI::Shell::{
                FOLDERID_Desktop, IShellLinkW, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath, ShellLink,
            },
        },
        core::{Interface, PCWSTR},
    };

    /// 字符串转 NUL 结尾 UTF-16，供 COM 接口入参（调用期间保持存活）。
    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// `windows_core::Error` 转中文错误（附 HRESULT 码便于排查）。
    fn map_err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
        move |err| format!("{what}失败（HRESULT 0x{:08X}）", err.code().0 as u32)
    }

    /// 解析当前用户桌面目录：优先 `SHGetKnownFolderPath(FOLDERID_Desktop)`（含 OneDrive 重定向），
    /// 失败回退 `%USERPROFILE%\Desktop`。
    fn desktop_dir() -> Result<PathBuf, String> {
        // SAFETY: FOLDERID_Desktop 为静态 GUID；成功返回的 PWSTR 由 CoTaskMem 分配，读完即释放。
        let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KNOWN_FOLDER_FLAG(0), None) };
        if let Ok(raw) = raw {
            if !raw.is_null() {
                let mut len = 0usize;
                while unsafe { *raw.0.add(len) } != 0 {
                    len += 1;
                }
                let path = PathBuf::from(OsString::from_wide(unsafe {
                    std::slice::from_raw_parts(raw.0, len)
                }));
                unsafe { CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void)) };
                return Ok(path);
            }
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

        // COM 套间：本函数在后台线程执行，单线程套间与 ShellLink 对象匹配；
        // 已初始化为其他模式（RPC_E_CHANGED_MODE）时沿用现有套间且不配对 Uninitialize。
        // SAFETY: reserved 必须为 NULL；返回值按 HRESULT 语义处理。
        let init_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let need_uninit = init_hr.is_ok();
        if init_hr.is_err() && init_hr != RPC_E_CHANGED_MODE {
            return Err(format!(
                "初始化 COM 失败（HRESULT 0x{:08X}）",
                init_hr.0 as u32
            ));
        }
        let result = create_link(&exe, &link_path, name, target);
        if need_uninit {
            // SAFETY: 与上面成功的 CoInitializeEx 配对，且所有 COM 对象已在 create_link 内释放。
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
        // SAFETY: CLSID_ShellLink 为进程内服务器，IID 由目标类型 IShellLinkW 推导。
        let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
            .map_err(map_err("创建快捷方式对象"))?;
        let exe_wide = wide(&exe.to_string_lossy());
        // 目标为 alias/EndpointId（无空格），仍按需加引号防未来目标含空格时参数被拆。
        let args = if target.contains(char::is_whitespace) {
            format!("--connect \"{target}\"")
        } else {
            format!("--connect {target}")
        };
        let args_wide = wide(&args);
        // SAFETY: 各 wide 缓冲在调用期间存活且 NUL 结尾。
        unsafe { link.SetPath(PCWSTR(exe_wide.as_ptr())) }.map_err(map_err("设置快捷方式目标"))?;
        unsafe { link.SetArguments(PCWSTR(args_wide.as_ptr())) }
            .map_err(map_err("设置快捷方式参数"))?;
        if let Some(dir) = exe.parent() {
            let dir_wide = wide(&dir.to_string_lossy());
            let _ = unsafe { link.SetWorkingDirectory(PCWSTR(dir_wide.as_ptr())) };
        }
        let _ = unsafe { link.SetIconLocation(PCWSTR(exe_wide.as_ptr()), 0) };
        let desc_wide = wide(&format!("nnDesk 连接 {name}"));
        let _ = unsafe { link.SetDescription(PCWSTR(desc_wide.as_ptr())) };

        let persist: IPersistFile = link.cast().map_err(map_err("获取快捷方式保存接口"))?;
        let link_wide = wide(&link_path.to_string_lossy());
        // SAFETY: link_wide 调用期间存活且 NUL 结尾；fRemember=true 使对象记住保存路径。
        unsafe { persist.Save(PCWSTR(link_wide.as_ptr()), true) }
            .map_err(map_err("保存桌面快捷方式"))
    }
}
