//! 无头/系统服务被控端运行时安全与驱动偏好持久化（`host_runtime_prefs.json`）：
//! 负责将不在 `settings.toml` 中的关键安全开关（`assist_auth_mode`、`allow_file_transfer`、
//! `allow_same_account`）、自建服务器地址/访问密钥与首选虚拟外设驱动偏好原子持久化于服务数据目录，
//! 确保 `AdoptAndSync` 重启、服务单独重启或远端电脑重启停留在锁屏界面时，
//! 安全策略与服务器鉴权配置 100% 保留不回退（访问密钥沿用现有明文配置方式，不做加密存储）。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use nndesk_application::{AssistAuthMode, ports::transport::DEFAULT_SERVER_URL};
use nndesk_infrastructure::HostAssistAuthModeDto;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// 将已写入临时文件的新内容原子替换到目标路径，任何失败都保留原有效文件。
///
/// P1-10 安全约束：Windows 使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
/// 做真正的原子覆盖替换；非 Windows 使用同目录 `fs::rename` + 父目录 `sync_all`。
/// **严禁在失败路径先 `remove_file` 删除原有效文件**（旧版先删后 rename 会丢毁原配置）。
fn atomic_replace_file(tmp_path: &Path, target_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };

        let wide_from: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let wide_to: Vec<u16> = target_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: 两个宽字符串均以 null 结尾且在调用期间保持存活；flags 为合法组合。
        let result = unsafe {
            MoveFileExW(
                wide_from.as_ptr(),
                wide_to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp_path, target_path)?;
        if let Some(parent) = target_path.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// 服务目录内持久化运行时安全与驱动偏好的文件名。
pub const HOST_RUNTIME_PREFS_FILENAME: &str = "host_runtime_prefs.json";

fn default_true() -> bool {
    true
}

fn default_server_url() -> Option<String> {
    Some(DEFAULT_SERVER_URL.to_owned())
}

/// 规范化可选文本配置：去首尾空白，空白折叠为 `None`。
pub fn normalize_optional_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// 持久化于服务数据目录的安全策略与外设驱动偏好快照。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostRuntimePrefs {
    #[serde(default)]
    pub assist_auth_mode: Option<HostAssistAuthModeDto>,
    #[serde(default = "default_true")]
    pub allow_file_transfer: bool,
    #[serde(default = "default_true")]
    pub allow_same_account: bool,
    #[serde(default)]
    pub preferred_virtual_display: Option<String>,
    #[serde(default)]
    pub preferred_virtual_audio: Option<String>,
    #[serde(default = "default_true")]
    pub hardware_codec_enabled: bool,
    #[serde(default)]
    pub keep_virtual_displays_on_disconnect: bool,
    /// 桌面端下发的自建服务器地址；旧偏好文件缺字段时回退默认自建服务器，
    /// 桌面端显式清空后保存为 `null`，服务重启后不再发送免登录心跳。
    #[serde(default = "default_server_url")]
    pub server_url: Option<String>,
    /// 桌面端下发的自建服务器访问密钥（明文，沿用桌面端现有存储方式）；
    /// 服务启动时注入云同步 API 的 `X-Access-Key` 与中继 `auth_token`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_access_key: Option<String>,
    /// 最近一次完整配置同步已确认的单调修订号，重启后仍用于拒绝旧请求。
    #[serde(default)]
    pub config_revision: u64,
}

impl Default for HostRuntimePrefs {
    fn default() -> Self {
        Self {
            assist_auth_mode: None,
            allow_file_transfer: true,
            allow_same_account: true,
            preferred_virtual_display: None,
            preferred_virtual_audio: None,
            hardware_codec_enabled: true,
            keep_virtual_displays_on_disconnect: false,
            server_url: default_server_url(),
            server_access_key: None,
            config_revision: 0,
        }
    }
}

impl std::fmt::Debug for HostRuntimePrefs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRuntimePrefs")
            .field("assist_auth_mode", &self.assist_auth_mode)
            .field("allow_file_transfer", &self.allow_file_transfer)
            .field("allow_same_account", &self.allow_same_account)
            .field("preferred_virtual_display", &self.preferred_virtual_display)
            .field("preferred_virtual_audio", &self.preferred_virtual_audio)
            .field("hardware_codec_enabled", &self.hardware_codec_enabled)
            .field(
                "keep_virtual_displays_on_disconnect",
                &self.keep_virtual_displays_on_disconnect,
            )
            .field("server_url", &self.server_url)
            .field(
                "server_access_key_configured",
                &self.server_access_key.is_some(),
            )
            .field("config_revision", &self.config_revision)
            .finish()
    }
}

impl HostRuntimePrefs {
    /// 返回指定配置根目录下的 `host_runtime_prefs.json` 绝对路径。
    pub fn file_path(root: &Path) -> PathBuf {
        root.join(HOST_RUNTIME_PREFS_FILENAME)
    }

    /// 从配置根目录加载持久化偏好；文件不存在或损坏时安全回退默认值。
    ///
    /// 共用配置后服务根目录即 `.nndesk`，旧版 prefs 在 `.nndesk/host/` 下、
    /// 服务器地址/访问密钥在桌面 `ui_preferences.json` 里。根目录 prefs 缺失
    /// 或密钥为空时依次回退这两处，否则覆盖安装重启服务后、桌面打开前
    /// 中继鉴权与心跳都带不上密钥，移动端无法经中继协调直连。
    pub fn load_from_root(root: &Path) -> Self {
        let path = Self::file_path(root);
        let mut prefs = match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<Self>(&raw) {
                Ok(mut prefs) => {
                    prefs.server_url = normalize_optional_text(prefs.server_url.as_deref());
                    prefs.server_access_key =
                        normalize_optional_text(prefs.server_access_key.as_deref());
                    prefs
                }
                Err(err) => {
                    warn!(path = %path.display(), "解析服务运行时偏好文件失败，使用默认值：{err}");
                    Self::default()
                }
            },
            Err(_) => Self::load_legacy_host_prefs(root).unwrap_or_default(),
        };
        if prefs.server_access_key.is_none() {
            let (url, key) = Self::load_ui_prefs_server_config(root);
            if key.is_some() {
                // 密钥取自桌面配置时地址一并以桌面为准，避免密钥配错服务器。
                if url.is_some() {
                    prefs.server_url = url;
                }
                prefs.server_access_key = key;
            }
        }
        prefs
    }

    /// 旧版独立服务目录 `.nndesk/host/host_runtime_prefs.json` 回退读取。
    fn load_legacy_host_prefs(root: &Path) -> Option<Self> {
        let raw =
            std::fs::read_to_string(root.join("host").join(HOST_RUNTIME_PREFS_FILENAME)).ok()?;
        let mut prefs = serde_json::from_str::<Self>(&raw).ok()?;
        prefs.server_url = normalize_optional_text(prefs.server_url.as_deref());
        prefs.server_access_key = normalize_optional_text(prefs.server_access_key.as_deref());
        // 旧目录修订号不带入共用目录，避免桌面 desired 修订被旧值挡住。
        prefs.config_revision = 0;
        Some(prefs)
    }

    /// 桌面 `ui_preferences.json` 中的服务器地址与访问密钥（共用目录同根）。
    fn load_ui_prefs_server_config(root: &Path) -> (Option<String>, Option<String>) {
        #[derive(Deserialize)]
        struct UiPrefsServerConfig {
            #[serde(default)]
            server_url: String,
            #[serde(default)]
            server_access_key: String,
        }
        let Ok(raw) = std::fs::read_to_string(root.join("ui_preferences.json")) else {
            return (None, None);
        };
        match serde_json::from_str::<UiPrefsServerConfig>(&raw) {
            Ok(cfg) => (
                normalize_optional_text(Some(&cfg.server_url)),
                normalize_optional_text(Some(&cfg.server_access_key)),
            ),
            Err(_) => (None, None),
        }
    }

    /// 通过同目录唯一临时文件写入再原子替换的方式落盘偏好，防止掉电、重启截断与并发写入争用。
    ///
    /// P1-10 安全约束：Windows 上使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
    /// 做真正的原子覆盖替换；非 Windows 使用同目录 `fs::rename`。**严禁在失败路径先 `remove_file`
    /// 删除原有效文件**（旧版先删后 rename 的二次失败会直接丢毁原有有效配置）。
    pub fn save_atomic(&self, root: &Path) -> Result<(), String> {
        static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
        let path = Self::file_path(root);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|err| format!("创建服务偏好目录失败：{err}"))?;
        let json = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("编码服务运行时偏好失败：{err}"))?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(HOST_RUNTIME_PREFS_FILENAME);
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        if let Err(err) = std::fs::write(&tmp, &json) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("写入服务偏好临时文件失败：{err}"));
        }
        // 原子替换：任何失败都保留原有效文件并清理临时文件，绝不先删除原文件。
        if let Err(err) = atomic_replace_file(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("原子替换服务偏好文件失败（原文件已保留）：{err}"));
        }
        Ok(())
    }
}

/// 将控制面鉴权模式 DTO 映射为应用层 `AssistAuthMode`：固定两者均可，旧值一律按 `Both`。
pub fn map_dto_auth_mode(_mode: HostAssistAuthModeDto) -> AssistAuthMode {
    AssistAuthMode::Both
}

/// 将应用层 `AssistAuthMode` 映射为控制面 DTO：固定回读 `Both`。
pub fn map_app_auth_mode_to_dto(_mode: AssistAuthMode) -> HostAssistAuthModeDto {
    HostAssistAuthModeDto::Both
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_access_key_roundtrips_and_debug_redacts_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prefs = HostRuntimePrefs {
            server_url: Some("http://127.0.0.1:21116".to_owned()),
            server_access_key: Some("test-access-key".to_owned()),
            ..HostRuntimePrefs::default()
        };
        prefs.save_atomic(dir.path()).expect("save prefs");

        let loaded = HostRuntimePrefs::load_from_root(dir.path());
        assert_eq!(loaded.server_url.as_deref(), Some("http://127.0.0.1:21116"));
        assert_eq!(loaded.server_access_key.as_deref(), Some("test-access-key"));
        let debug = format!("{loaded:?}");
        assert!(debug.contains("server_access_key_configured: true"));
        assert!(!debug.contains("test-access-key"));
    }

    #[test]
    fn legacy_prefs_without_server_fields_use_default_url_and_no_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            HostRuntimePrefs::file_path(dir.path()),
            r#"{"allow_file_transfer":false}"#,
        )
        .expect("write legacy prefs");

        let loaded = HostRuntimePrefs::load_from_root(dir.path());
        assert_eq!(loaded.server_url.as_deref(), Some(DEFAULT_SERVER_URL));
        assert_eq!(loaded.server_access_key, None);
    }

    #[test]
    fn explicitly_cleared_server_url_stays_cleared() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prefs = HostRuntimePrefs {
            server_url: None,
            server_access_key: None,
            ..HostRuntimePrefs::default()
        };
        prefs.save_atomic(dir.path()).expect("save prefs");
        assert_eq!(
            HostRuntimePrefs::load_from_root(dir.path()).server_url,
            None
        );
    }
}
