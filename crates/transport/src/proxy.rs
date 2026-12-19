//! 公网 N0 中继与 Pkarr 发现的 HTTP/HTTPS 代理自动探测模块：
//! - 优先读取标准环境变量 `HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy`；
//! - 在 Windows 平台无环境变量时自动回退读取系统代理注册表
//!   `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`（`ProxyEnable == 1` 与 `ProxyServer`）；
//! - 仅接受 HTTP CONNECT 兼容的 `http://` / `https://` 代理，跳过 `socks*` 协议以匹配 `iroh-relay` 客户端能力。
//!
//! @author kongweiguang

use std::{env, str::FromStr};

use iroh::RelayUrl;

/// 按“环境变量优先 → Windows 系统代理回退”顺序解析可用的 HTTP/HTTPS 代理 `RelayUrl`（可无损转换为 `url::Url`）。
///
/// 读取系统 HTTP/HTTPS 代理供网络环境诊断使用；自建中继连接不自动套用系统代理。
pub fn resolve_system_http_proxy() -> Option<RelayUrl> {
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(raw) = env::var(key)
            && let Some(url) = normalize_http_proxy_url(&raw)
        {
            return Some(url);
        }
    }
    #[cfg(windows)]
    {
        if let Some(raw) = windows_registry::read_system_proxy_server()
            && let Some(url) = parse_windows_proxy_server(&raw)
        {
            return Some(url);
        }
    }
    None
}

/// 将单条代理字符串规范化为受 `iroh-relay` 支持的 `http://` 或 `https://` 代理 URL。
///
/// 裸 `host:port` 会自动补全 `http://` 前缀；`socks*`、空字符串或缺少主机名的输入返回 `None`。
pub fn normalize_http_proxy_url(raw: &str) -> Option<RelayUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        let lower = trimmed.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return None;
        }
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = RelayUrl::from_str(&candidate).ok()?;
    let scheme = parsed.scheme();
    if (scheme == "http" || scheme == "https") && parsed.host_str().is_some() {
        Some(parsed)
    } else {
        None
    }
}

/// 解析 Windows `ProxyServer` 注册表值：支持 `127.0.0.1:7890` 与 `http=...;https=...;socks=...` 分协议格式。
///
/// 当存在分协议映射时优先选择 `https=`（匹配 N0 中继与 Pkarr HTTPS），其次 `http=`，自动忽略 `socks=` 与 `ftp=`。
pub fn parse_windows_proxy_server(raw: &str) -> Option<RelayUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return normalize_http_proxy_url(trimmed);
    }

    let mut https_candidate: Option<&str> = None;
    let mut http_candidate: Option<&str> = None;
    for entry in trimmed.split(';') {
        let piece = entry.trim();
        let Some((scheme, target)) = piece.split_once('=') else {
            continue;
        };
        let scheme = scheme.trim().to_ascii_lowercase();
        let target = target.trim();
        if target.is_empty() {
            continue;
        }
        if scheme == "https" && https_candidate.is_none() {
            https_candidate = Some(target);
        } else if scheme == "http" && http_candidate.is_none() {
            http_candidate = Some(target);
        }
    }

    https_candidate
        .and_then(normalize_http_proxy_url)
        .or_else(|| http_candidate.and_then(normalize_http_proxy_url))
}

#[cfg(windows)]
mod windows_registry {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(h_key: isize) -> i32;
    }

    /// RAII 注册表句柄守卫，确保任意退出路径均精确释放句柄。
    struct RegKeyGuard(isize);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` 由 `RegOpenKeyExW` 成功返回且仅在此处关闭一次。
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }

    /// 读取 Windows 当前用户 WinINET 系统代理配置；仅当 `ProxyEnable == 1` 时返回 `ProxyServer`。
    pub(super) fn read_system_proxy_server() -> Option<String> {
        let sub_key = to_wide("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings");
        let mut raw_hkey: isize = 0;
        // SAFETY: `sub_key` 为 NUL 结尾 UTF-16，`raw_hkey` 成功后由 `RegKeyGuard` 托管。
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut raw_hkey,
            )
        };
        if open_rc != ERROR_SUCCESS {
            return None;
        }
        let hkey = RegKeyGuard(raw_hkey);

        if read_dword(hkey.0, "ProxyEnable").unwrap_or(0) == 0 {
            return None;
        }
        read_string(hkey.0, "ProxyServer")
    }

    /// 读取指定注册表键下的 32 位 `REG_DWORD` 值。
    fn read_dword(hkey: isize, name: &str) -> Option<u32> {
        let wide_name = to_wide(name);
        let mut value_type: u32 = 0;
        let mut data: u32 = 0;
        let mut byte_len: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: `data` 缓冲区大小与 `byte_len` 严格匹配 4 字节，指针有效且对齐。
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                (&mut data as *mut u32).cast::<u8>(),
                &mut byte_len,
            )
        };
        if rc == ERROR_SUCCESS && value_type == REG_DWORD && byte_len == 4 {
            Some(data)
        } else {
            None
        }
    }

    /// 读取指定注册表键下的 UTF-16 `REG_SZ` / `REG_EXPAND_SZ` 字符串值。
    fn read_string(hkey: isize, name: &str) -> Option<String> {
        let wide_name = to_wide(name);
        let mut value_type: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: 首次传入空指针查询所需字节长度，只读无越界写入。
        let probe_rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if probe_rc != ERROR_SUCCESS
            || (value_type != REG_SZ && value_type != REG_EXPAND_SZ)
            || byte_len == 0
            || byte_len > 8192
        {
            return None;
        }

        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let mut actual_bytes = (buf.len() * 2) as u32;
        // SAFETY: `buf` 字节容量与 `actual_bytes` 精确一致，`wide_name` 以 NUL 结尾。
        let read_rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if read_rc != ERROR_SUCCESS {
            return None;
        }
        let valid_u16s = (actual_bytes as usize / 2).min(buf.len());
        let slice = &buf[..valid_u16s];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..end]).trim().to_owned();
        if text.is_empty() { None } else { Some(text) }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
