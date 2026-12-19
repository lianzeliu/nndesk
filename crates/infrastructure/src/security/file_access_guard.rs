//! 被控端文件访问安全边界验证器（P0-6 根因治本）。
//!
//! 安全红线：
//! 1. **绝对黑名单（任何会话与白名单均不可绕过）**：仅拉黑 NNDesk 自身全部 `DataDirLayout` 数据/配置/密钥/日志目录
//!    （含 `vault.toml`/`vault.key`/`devices.sqlite` 所在目录、`~/.nndesk*`、`%ProgramData%\nnDesk`）；
//!    其余文件系统（含系统目录与全部盘符）均可访问，机主已明确要求文件传输全盘可达；
//! 2. **防符号链接/目录联接越界**：读与列目录直接 `fs::canonicalize`，写入时沿最近已存在祖先做
//!    `fs::canonicalize` 并逐段校验仅含 `Component::Normal`（若目标已存在则直接规范化目标本身），杜绝
//!    通过用户目录内符号链接逃逸读写 `vault` 或系统文件；
//! 3. **`SYSTEM` 服务模式不收敛**：Windows `nndesk-host`（`NT AUTHORITY\SYSTEM`）与桌面端一致，
//!    `allowed_roots = None` 不限制根目录，文件浏览器列出全部盘符；仅 nnDesk 自身目录黑名单生效；
//! 4. **会话信任分级**：区分 `TrustedOwner`（同账号 `TrustedPeerKey` / 无人值守自控）与 `AssistPin`
//!    （临时 6 位 PIN 协助）；关闭「允许远程协助传输文件」时仅放行剪贴板显式 Offer 的非敏感文件下载。
//!
//! @author kongweiguang

#[path = "file_access_guard_paths.rs"]
mod paths;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub use self::paths::is_path_within_root;
use self::paths::{
    canonical_compare_key, is_key_within_root, normalize_root_list, resolve_canonical_target,
    validate_raw_path_syntax,
};
use crate::{
    error::InfraError,
    paths::{DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME},
};

/// 剪贴板显式 Offer 文件白名单上限，防止异常批次无限增长内存。
pub const MAX_OFFERED_CLIPBOARD_FILES: usize = 512;

/// 被控端文件操作类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileAccessOperation {
    /// 列出目录内容（`ListDir`）。
    ListDir,
    /// 读取并下载文件（`DownloadRequest`）。
    ReadDownload,
    /// 写入并上传文件（`Offer` / `Chunk`）。
    WriteUpload,
}

/// 远控会话对文件系统的信任等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileSessionTrust {
    /// 同账号免密自控（`TrustedPeerKey`）或无人值守密码机主。
    TrustedOwner,
    /// 临时 6 位协助 PIN 访客。
    AssistPin,
}

/// 被控端文件访问边界策略配置。
#[derive(Clone, Debug)]
pub struct HostFileAccessPolicy {
    /// 绝对禁止访问的根目录清单（规范化前/后均支持），任何会话与白名单均不可绕过。
    pub forbidden_roots: Vec<PathBuf>,
    /// 可选允许根目录白名单；`Some(roots)` 表示必须落入其中至少一个根目录（用于 `SYSTEM` 服务态收敛）。
    pub allowed_roots: Option<Vec<PathBuf>>,
    /// 当前会话信任等级。
    pub session_trust: FileSessionTrust,
    /// 是否允许临时 PIN 协助会话执行常规文件浏览与传输。
    pub allow_assist_file_transfer: bool,
}

/// 线程安全的被控端文件访问安全边界验证器（支持动态刷新剪贴板显式 Offer 文件白名单）。
#[derive(Clone, Debug)]
pub struct HostFileAccessGuard {
    forbidden_keys: Vec<String>,
    config_root_keys: Vec<String>,
    config_listable_keys: Vec<String>,
    config_download_keys: Vec<String>,
    allowed_roots: Option<Vec<PathBuf>>,
    allowed_keys: Option<Vec<String>>,
    session_trust: FileSessionTrust,
    allow_assist_file_transfer: bool,
    dynamic_assist_toggle: Option<Arc<AtomicBool>>,
    offered_files: Arc<Mutex<BTreeSet<String>>>,
}

impl HostFileAccessGuard {
    /// 使用显式策略构造验证器（全平台零副作用，便于集成测试隔离验证全部边界）。
    pub fn with_policy(policy: HostFileAccessPolicy) -> Self {
        let forbidden_keys = normalize_root_list(&policy.forbidden_roots);
        let allowed_keys = policy.allowed_roots.as_deref().map(normalize_root_list);
        Self {
            forbidden_keys,
            config_root_keys: Vec::new(),
            config_listable_keys: Vec::new(),
            config_download_keys: Vec::new(),
            allowed_roots: policy.allowed_roots,
            allowed_keys,
            session_trust: policy.session_trust,
            allow_assist_file_transfer: policy.allow_assist_file_transfer,
            dynamic_assist_toggle: None,
            offered_files: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    /// 按当前宿主机真实运行环境构造默认安全边界验证器：
    /// - 黑名单仅含当前 `config_root` 与全部已知 NNDesk 数据/配置目录（密钥与凭证所在）；
    /// - 系统服务模式与桌面模式一致不收敛允许根（`allowed_roots = None`），全盘可访问。
    pub fn for_current_host(
        config_root: &Path,
        _is_system_service: bool,
        session_trust: FileSessionTrust,
        allow_assist_file_transfer: bool,
    ) -> Self {
        Self::with_policy(HostFileAccessPolicy {
            forbidden_roots: collect_default_forbidden_roots(config_root),
            allowed_roots: None,
            session_trust,
            allow_assist_file_transfer,
        })
    }

    /// 返回受限模式下（如 Windows `SYSTEM` 服务态）允许浏览的根目录集合；非受限模式返回 `None`。
    pub fn allowed_roots(&self) -> Option<&[PathBuf]> {
        self.allowed_roots.as_deref()
    }

    /// 仅豁免默认下载子目录；服务数据根合并保护且绝不豁免系统敏感路径。
    pub fn with_config_download_exception(mut self, root: &Path, download: &Path) -> Self {
        self.config_root_keys = normalize_root_list(&[root.to_path_buf()]);
        self.config_listable_keys = self.config_root_keys.clone();
        let default_download_keys = normalize_root_list(&[root.join("downloads")]);
        self.config_download_keys = normalize_root_list(&[download.to_path_buf()])
            .into_iter()
            .filter(|download_key| {
                default_download_keys.contains(download_key)
                    && self.config_root_keys.iter().any(|root_key| {
                        download_key != root_key && is_key_within_root(download_key, root_key)
                    })
            })
            .collect();
        #[cfg(windows)]
        if let Some(program_data) = std::env::var_os("ProgramData") {
            let parent = PathBuf::from(program_data).join("nnDesk");
            let parent_keys = normalize_root_list(&[parent]);
            let applicable: Vec<_> = parent_keys
                .into_iter()
                .filter(|parent_key| {
                    self.config_listable_keys
                        .iter()
                        .any(|root_key| is_key_within_root(root_key, parent_key))
                })
                .collect();
            self.forbidden_keys.retain(|key| !applicable.contains(key));
            self.config_root_keys.extend(applicable);
        }
        self
    }

    /// 校验当前会话是否获准枚举被控端根目录（替代脆弱的 `dirs::home_dir()` 探测，避免 `SYSTEM` 进程
    /// 因 `systemprofile` 命中绝对黑名单导致首屏文件列表误报权限不足）。
    pub fn check_list_roots_permitted(&self) -> Result<(), InfraError> {
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                    .to_owned(),
            });
        }
        if self
            .allowed_keys
            .as_ref()
            .is_some_and(|keys| keys.is_empty())
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "系统服务态未解析到活动控制台用户目录，暂不允许浏览文件系统".to_owned(),
            });
        }
        Ok(())
    }

    /// 登记本轮被控端用户剪贴板复制后通过 `RemoteFilesOffered` 显式授权下载的文件路径集合。
    ///
    /// 约束：自动规范化并剔除落入绝对黑名单或不存在的路径，返回实际获准进入白名单的规范路径列表。
    pub fn replace_clipboard_offered_files(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut accepted_paths = Vec::new();
        let mut accepted_keys = BTreeSet::new();
        for raw in paths.iter().take(MAX_OFFERED_CLIPBOARD_FILES) {
            if validate_raw_path_syntax(raw).is_err() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(raw) else {
                continue;
            };
            let key = canonical_compare_key(&canonical);
            if self.is_forbidden_key(&key) {
                continue;
            }
            if accepted_keys.insert(key) {
                accepted_paths.push(canonical);
            }
        }
        if let Ok(mut guard) = self.offered_files.lock() {
            *guard = accepted_keys;
        }
        accepted_paths
    }

    /// 清空剪贴板显式 Offer 文件白名单（当剪贴板被新文本/图片覆盖或会话断开时调用）。
    pub fn clear_clipboard_offered_files(&self) {
        if let Ok(mut guard) = self.offered_files.lock() {
            guard.clear();
        }
    }

    /// 判断给定路径规范化后是否命中剪贴板显式 Offer 白名单。
    pub fn is_offered_clipboard_file(&self, path: &Path) -> bool {
        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };
        let key = canonical_compare_key(&canonical);
        !self.is_forbidden_key(&key)
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|set| set.contains(&key))
    }

    /// 绑定运行期动态可变的协助文件传输开关（被控端在设置中切换后对活跃 `AssistPin` 会话立即生效）。
    pub fn with_dynamic_assist_toggle(mut self, toggle: Arc<AtomicBool>) -> Self {
        self.dynamic_assist_toggle = Some(toggle);
        self
    }

    /// 查询当前临时协助会话是否允许常规文件传输。
    fn is_assist_transfer_allowed(&self) -> bool {
        self.dynamic_assist_toggle
            .as_ref()
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(self.allow_assist_file_transfer)
    }

    /// 校验并授权一次文件浏览、下载或上传操作；通过后返回规范化的绝对路径，拒绝则返回明确权限错误。
    ///
    /// 安全顺序约束：
    /// 1. 在触碰任何文件系统调用（`fs::canonicalize` / `symlink_metadata`）之前，先执行纯语法层拦截
    ///    （拒绝 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、驱动器相对路径及 NTFS ADS），
    ///    并对非下载或无剪贴板白名单的未授权 `AssistPin` 会话提前拒绝，彻底杜绝 Windows SMB/NTLM 外泄；
    /// 2. 再解析规范路径并按「绝对黑名单 → 剪贴板显式 Offer 白名单 → 协助文件开关 → SYSTEM 活动用户根目录」校验。
    pub fn authorize(
        &self,
        raw_path: &Path,
        operation: FileAccessOperation,
    ) -> Result<PathBuf, InfraError> {
        if raw_path.as_os_str().is_empty() {
            return Err(InfraError::invalid_input("path", "文件路径不能为空"));
        }
        validate_raw_path_syntax(raw_path)?;

        // 0. 未开启文件传输权限的临时协助会话：对 ListDir/WriteUpload 或无剪贴板 Offer 时的 ReadDownload
        //    在触碰文件系统前直接拒绝，杜绝无权对端探测本机路径存在性或触发系统 I/O。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            let may_match_offer = operation == FileAccessOperation::ReadDownload
                && self
                    .offered_files
                    .lock()
                    .ok()
                    .is_some_and(|set| !set.is_empty());
            if !may_match_offer {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                        .to_owned(),
                });
            }
        }

        let canonical = resolve_canonical_target(raw_path, operation)?;
        let key = canonical_compare_key(&canonical);

        // 1. 绝对黑名单：严禁读取或篡改 NNDesk 自身凭据/密钥目录及操作系统敏感目录。
        if self.is_forbidden_key(&key)
            && !(operation == FileAccessOperation::ListDir
                && self.config_listable_keys.contains(&key)
                && !self.is_always_forbidden_key(&key))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "目标路径位于 NNDesk 配置密钥区，已禁止访问".to_owned(),
            });
        }

        // 2. 剪贴板显式 Offer 白名单（仅限下载，且绝不绕过上方绝对黑名单）。
        if operation == FileAccessOperation::ReadDownload
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|set| set.contains(&key))
        {
            return Ok(canonical);
        }

        // 3. 临时 PIN 协助会话文件传输开关门禁（支持运行期热切换动态生效）。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                    .to_owned(),
            });
        }

        // 4. 显式允许根白名单（仅调用方主动配置时生效；默认构造为 None 不限制）。
        if let Some(allowed) = &self.allowed_keys
            && !allowed.iter().any(|root| is_key_within_root(&key, root))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "目标路径不在允许访问的根目录范围内".to_owned(),
            });
        }

        Ok(canonical)
    }

    /// 判断规范化路径键是否命中黑名单或 Windows `systemprofile`。
    fn is_forbidden_key(&self, key: &str) -> bool {
        self.is_always_forbidden_key(key)
            || (self
                .config_root_keys
                .iter()
                .any(|root| is_key_within_root(key, root))
                && !self
                    .config_download_keys
                    .iter()
                    .any(|root| is_key_within_root(key, root)))
    }

    /// nnDesk 配置根禁止访问，不受下载目录例外影响。
    fn is_always_forbidden_key(&self, key: &str) -> bool {
        self.forbidden_keys
            .iter()
            .any(|root| is_key_within_root(key, root))
    }
}

/// 收集默认绝对黑名单根目录：仅当前 `config_root` 与 NNDesk 已知配置/数据目录（密钥凭证所在），系统目录不再拦截。
pub fn collect_default_forbidden_roots(config_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![config_root.to_path_buf()];
    if let Ok(default_layout) = DataDirLayout::resolve_default() {
        roots.push(default_layout.root().to_path_buf());
    }
    if let Ok(svc_layout) = DataDirLayout::resolve_windows_service_default() {
        roots.push(svc_layout.root().to_path_buf());
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(RELEASE_DATA_DIR_NAME));
        roots.push(home.join(DEV_DATA_DIR_NAME));
    }
    if let Some(appdata) = dirs::config_dir() {
        roots.push(appdata.join("nnDesk"));
    }
    if let Some(local_data) = dirs::data_local_dir() {
        roots.push(local_data.join("nnDesk"));
    }
    #[cfg(windows)]
    if let Some(prog_data) = std::env::var_os("ProgramData") {
        roots.push(PathBuf::from(prog_data).join("nnDesk"));
    }
    roots
}
