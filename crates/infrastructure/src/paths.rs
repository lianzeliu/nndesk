//! NNDesk 本地数据根目录解析与标准文件布局：默认便携化落于 exe 同目录 `.nndesk` 子文件夹，
//! exe 目录不可写时回退旧位置（桌面 `~/.nndesk`、Windows 服务 `%ProgramData%\nnDesk\host`），
//! 旧位置已有配置且新位置为空时自动复制迁移；`NNDESK_CONFIG_ROOT` 优先级最高。
//!
//! @author kongweiguang

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use crate::error::InfraError;

/// 允许通过环境变量覆写配置与数据根目录，用于隔离集成测试、便携模式与多实例运行。
pub const CONFIG_ROOT_ENV_VAR: &str = "NNDESK_CONFIG_ROOT";

/// 正式发行版默认根目录名称（位于用户主目录下）。
pub const RELEASE_DATA_DIR_NAME: &str = ".nndesk";

/// 开发构建默认根目录名称（位于用户主目录下），避免调试写入污染正式配置。
pub const DEV_DATA_DIR_NAME: &str = ".nndesk-dev";

/// NNDesk 基础设施层统一文件布局，确保 SQLite、TOML 设置与 Vault 共享同一可预测目录结构。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataDirLayout {
    root: PathBuf,
}

impl DataDirLayout {
    /// 解析桌面端默认根目录：`NNDESK_CONFIG_ROOT` 最高优先；其次 exe 同目录 `.nndesk`
    /// （便携化，旧 `~/.nndesk` 有配置且新位置为空时自动复制迁移）；exe 目录不可写
    /// （如装在 Program Files 普通用户运行）回退旧位置 `~/.nndesk`，不阻断启动。
    pub fn resolve_default() -> Result<Self, InfraError> {
        let env_override = env::var_os(CONFIG_ROOT_ENV_VAR);
        if let Some(raw) = env_override.as_deref().and_then(|value| value.to_str())
            && !raw.trim().is_empty()
        {
            return Self::from_root(PathBuf::from(raw.trim()));
        }
        let legacy = Self::resolve_with_inputs(None, dirs::home_dir(), cfg!(debug_assertions))?;
        if let Some(portable) = Self::portable_root() {
            return Ok(Self::adopt_portable_root(portable, legacy.root()));
        }
        Ok(legacy)
    }

    /// exe 同目录便携根 `<exe_dir>/.nndesk`；拿不到 exe 路径时返回 None 走旧位置。
    fn portable_root() -> Option<PathBuf> {
        let exe = env::current_exe().ok()?;
        let dir = exe.parent()?;
        let folder = if cfg!(debug_assertions) {
            DEV_DATA_DIR_NAME
        } else {
            RELEASE_DATA_DIR_NAME
        };
        Some(dir.join(folder))
    }

    /// 供集成测试核验便携根采用/迁移/回退策略的薄封装。
    #[doc(hidden)]
    pub fn adopt_portable_root_for_test(portable: PathBuf, legacy_root: &Path) -> Self {
        Self::adopt_portable_root(portable, legacy_root)
    }

    /// 采用便携根：可写才用（不可写回退旧根）；新位置为空且旧位置有文件时先复制迁移，
    /// 迁移失败不阻断启动、保留旧数据并回退旧根，避免身份/设备丢失。
    fn adopt_portable_root(portable: PathBuf, legacy_root: &Path) -> Self {
        if portable == legacy_root {
            return Self { root: portable };
        }
        if !dir_is_writable(&portable) {
            return Self {
                root: legacy_root.to_path_buf(),
            };
        }
        if dir_is_empty(&portable)
            && legacy_root.is_dir()
            && !dir_is_empty(legacy_root)
            && copy_dir_contents(legacy_root, &portable).is_err()
        {
            return Self {
                root: legacy_root.to_path_buf(),
            };
        }
        Self { root: portable }
    }

    /// 解析 Windows 后台系统服务默认数据根目录：`NNDESK_CONFIG_ROOT` 最高优先；其次
    /// exe 同目录 `.nndesk/host`（与桌面端 `.nndesk` 同树、身份仍分离不分裂，旧
    /// `%ProgramData%\nnDesk\host` 有配置且新位置为空时自动复制迁移）；不可写回退旧位置。
    pub fn resolve_windows_service_default() -> Result<Self, InfraError> {
        let env_override = env::var_os(CONFIG_ROOT_ENV_VAR);
        if let Some(raw) = env_override.as_deref().and_then(|v| v.to_str())
            && !raw.trim().is_empty()
        {
            return Self::from_root(PathBuf::from(raw.trim()));
        }
        let program_data = env::var_os("ProgramData");
        let legacy = Self::resolve_windows_service_with_inputs(
            None,
            program_data.as_deref().and_then(|v| v.to_str()),
        )?;
        if let Some(portable) = Self::portable_root() {
            return Ok(Self::adopt_portable_root(
                portable.join("host"),
                legacy.root(),
            ));
        }
        Ok(legacy)
    }

    /// 纯函数式 Windows 系统服务默认根目录解析，便于跨平台零副作用单测校验优先级。
    pub fn resolve_windows_service_with_inputs(
        env_override: Option<&str>,
        program_data: Option<&str>,
    ) -> Result<Self, InfraError> {
        if let Some(raw) = env_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Self::from_root(PathBuf::from(trimmed));
            }
        }
        let base = program_data
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(r"C:\ProgramData");
        Self::from_root(PathBuf::from(base).join("nnDesk").join("host"))
    }

    /// 显式绑定指定根目录，供依赖注入与 `tempfile` 隔离测试使用，绝不触碰用户真实主目录。
    pub fn from_root(root: impl Into<PathBuf>) -> Result<Self, InfraError> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            return Err(InfraError::invalid_input("root", "数据根目录路径不能为空"));
        }
        Ok(Self { root })
    }

    /// 纯函数式根目录解析入口：显式注入环境变量值、主目录与开发态标记，便于无全局副作用地验证解析优先级。
    pub fn resolve_with_inputs(
        env_override: Option<&str>,
        home_dir: Option<PathBuf>,
        is_debug_build: bool,
    ) -> Result<Self, InfraError> {
        if let Some(raw) = env_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Self::from_root(PathBuf::from(trimmed));
            }
        }
        let home = home_dir.ok_or_else(|| {
            InfraError::invalid_input(
                "home_dir",
                "无法解析当前用户主目录，请通过 NNDESK_CONFIG_ROOT 显式指定数据根目录",
            )
        })?;
        let folder = if is_debug_build {
            DEV_DATA_DIR_NAME
        } else {
            RELEASE_DATA_DIR_NAME
        };
        Self::from_root(home.join(folder))
    }

    /// 返回数据根目录路径。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 返回 SQLite 设备簿文件路径（`devices.sqlite`）。
    pub fn devices_db_path(&self) -> PathBuf {
        self.root.join("devices.sqlite")
    }

    /// 返回全局 TOML 设置文件路径（`settings.toml`）。
    pub fn settings_path(&self) -> PathBuf {
        self.root.join("settings.toml")
    }

    /// 返回本地加密 Vault 密文文件路径（`vault.toml`）。
    pub fn vault_path(&self) -> PathBuf {
        self.root.join("vault.toml")
    }

    /// 返回本地主密钥降级存储文件路径（`vault.key`），仅在系统密钥环不可用或显式文件模式时使用。
    pub fn local_vault_key_path(&self) -> PathBuf {
        self.root.join("vault.key")
    }

    /// 返回虚拟显示器跨进程拓扑恢复状态文件路径（`virtual_display_state.json`）。
    pub fn virtual_display_state_path(&self) -> PathBuf {
        self.root.join("virtual_display_state.json")
    }

    /// 返回崩溃安全的默认麦克风录音端点备份文件路径（`audio_endpoint_state.json`）。
    pub fn audio_endpoint_state_path(&self) -> PathBuf {
        self.root.join("audio_endpoint_state.json")
    }

    /// 返回按每档分辨率记忆最适系统 DPI 缩放比例的持久化文件路径（`display_dpi_memory.json`）。
    pub fn display_dpi_memory_path(&self) -> PathBuf {
        self.root.join("display_dpi_memory.json")
    }

    /// 返回物理屏系统 DPI 缩放崩溃恢复状态文件路径（与 `virtual_display_state.json` 同级）。
    pub fn physical_display_dpi_state_path(&self) -> PathBuf {
        self.root.join("physical_display_dpi_state.json")
    }

    /// 返回原物理屏活动窗口就地自适应 Write-Ahead 账本文件路径（`viewport_ledger.json`）。
    pub fn viewport_ledger_path(&self) -> PathBuf {
        self.root.join("viewport_ledger.json")
    }
}

/// 探测目录可写：创建目录并写删探针文件；任一步失败视为不可写（调用方回退旧位置）。
fn dir_is_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".nndesk-write-probe");
    match fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 目录不存在或无任何条目视为为空（迁移前判定新位置是否已有配置）。
fn dir_is_empty(dir: &Path) -> bool {
    match fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => true,
    }
}

/// 递归复制旧根全部内容到新根（身份密钥、设置、设备库、偏好一并迁移）；
/// 目标已有同名文件不覆盖，符号链接跳过防逃逸，任一文件失败返回 Err 由调用方回退旧根。
fn copy_dir_contents(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_contents(&entry.path(), &target)?;
        } else if file_type.is_file() && !target.exists() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
