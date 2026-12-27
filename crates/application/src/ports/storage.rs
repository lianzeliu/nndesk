//! 持久化与密钥保险库端口 Trait：设备簿仓储、乐观 revision 设置存储与加密 SecretVault。
//!
//! @author kongweiguang

use nndesk_domain::{AccessPolicy, Device, DeviceId, DeviceOs, EndpointIdentity, StreamProfile};
use serde::{Deserialize, Serialize};

use crate::{error::AppError, ports::transport::RelayPolicy};

/// 默认公共中继 N0 的标称码率上限（kbps），始终独立于自建私有中继最小值并严格维持 4 Mbps 保护线。
pub const PUBLIC_RELAY_CAP_BITRATE_KBPS: u32 = 4_000;
/// 自建中继码率上限默认值（kbps），兼顾 2K/4K 桌面清晰度与常规家庭宽带上行余量。
pub const DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS: u32 = 16_000;
/// 自建中继码率上限允许配置的最小值（kbps），支持对 1–3 Mbps 受限带宽 VPS 显式封顶；不影响公共默认 N0 的 4 Mbps 保护线。
pub const MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS: u32 = 1_000;
/// 自建中继码率上限允许配置的最大值（kbps）。
pub const MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS: u32 = 50_000;

/// 应用外观主题偏好，对应 `design.md` 浅色/深色/跟随系统三态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ThemePreference {
    Light,
    Dark,
    #[default]
    System,
}

/// 应用全局可持久化设置模型，携带单调 `revision` 用于并发写门禁与异常保留草稿。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    pub revision: u64,
    pub theme: ThemePreference,
    pub device_name: String,
    pub relay_policy: RelayPolicy,
    pub default_profile: StreamProfile,
    pub access_policy: AccessPolicy,
    pub launch_on_startup: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            revision: 0,
            theme: ThemePreference::System,
            device_name: "NNDesk-Host".to_owned(),
            relay_policy: RelayPolicy::default(),
            default_profile: StreamProfile::balanced(),
            access_policy: AccessPolicy::default(),
            launch_on_startup: false,
        }
    }
}

/// 根据远端设备操作系统返回人类可读的友好占位展示名（绝不把裸 UUID 或截断公钥哈希当设备名）。
///
/// 该名称会被 `is_placeholder_device_name` 识别为占位值：一旦设备上线通过云端注册
/// 或 `HostInfo` 握手通告真实计算机名，系统会自动无感自愈替换为真实主机名。
pub const fn default_device_display_name(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "Windows 设备",
        DeviceOs::MacOs => "macOS 设备",
        DeviceOs::Linux => "Linux 设备",
        DeviceOs::Unknown => "未命名设备",
    }
}

/// 判断给定设备名称是否为空白、默认未自定义占位值、截断哈希短码、裸长十六进制 ID / UUID
/// 或按系统生成的友好未命名占位名。
///
/// 用于启动配置自迁移、`HostInfo` 远端真实主机名自愈及云同步防占位名倒退覆盖，绝不误判用户主动设置的真实备注名。
pub fn is_placeholder_device_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("NNDesk-Host")
        || trimmed.eq_ignore_ascii_case("nnDesk")
        || matches!(
            trimmed,
            "Windows 设备" | "macOS 设备" | "Linux 设备" | "未命名设备"
        )
    {
        return true;
    }
    // 识别 EndpointIdentity::short_label() 生成的形如 `16552b…2ae7` 或 ASCII `16552b...2ae7` 的截断短码占位名。
    let split_short = trimmed
        .split_once('…')
        .or_else(|| trimmed.split_once("..."));
    if let Some((head, tail)) = split_short
        && !head.is_empty()
        && !tail.is_empty()
        && head.chars().count() <= 16
        && tail.chars().count() <= 8
        && head.chars().all(|c| c.is_ascii_alphanumeric())
        && tail.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return true;
    }
    // 识别裸 36 位标准 UUID（xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx）或 >=32 位纯十六进制节点 ID。
    if is_raw_uuid_or_hex_id(trimmed) {
        return true;
    }
    false
}

/// 判断文本是否为裸 UUID 或长十六进制公钥/节点 ID，防止技术标识误作可读设备名称。
fn is_raw_uuid_or_hex_id(trimmed: &str) -> bool {
    if trimmed.len() >= 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if trimmed.len() == 36 {
        let bytes = trimmed.as_bytes();
        let dashes_ok =
            bytes[8] == b'-' && bytes[13] == b'-' && bytes[18] == b'-' && bytes[23] == b'-';
        if dashes_ok
            && bytes
                .iter()
                .enumerate()
                .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        {
            return true;
        }
    }
    false
}

/// 按操作系统清洗入站或远端通告的对端展示名称：有效真实主机名裁剪空白并限长 64 字符，
/// 占位名/UUID/哈希短码统一回退为可读的系统友好占位名，彻底杜绝设备列表出现 UUID 乱码。
pub fn clean_peer_display_name_for_os(raw: &str, os: DeviceOs) -> String {
    let trimmed = raw.trim();
    if is_placeholder_device_name(trimmed) {
        default_device_display_name(os).to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// 清洗入站或远端通告的对端展示名称（未知操作系统兼容入口）：有效真实主机名限长 64 字符，
/// 占位名统一回退为可读默认名称（不再回退为截断十六进制短码）。
pub fn clean_peer_display_name(raw: &str, _fallback_endpoint: &EndpointIdentity) -> String {
    clean_peer_display_name_for_os(raw, DeviceOs::Unknown)
}

/// 设备簿持久化仓储端口（SQLite 实现位于 `nndesk-infrastructure`）。
#[async_trait::async_trait]
pub trait DeviceRepository: Send + Sync {
    /// 列出全部已保存设备。
    async fn list_devices(&self) -> Result<Vec<Device>, AppError>;

    /// 按主键读取单个设备。
    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError>;

    /// 按 `EndpointIdentity` 查找已保存设备，用于去重与信任匹配。
    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError>;

    /// 新增或覆盖保存设备聚合。
    async fn save_device(&self, device: &Device) -> Result<(), AppError>;

    /// 普通资料编辑入口；无独立子表的实现可复用聚合保存。
    async fn save_device_details(&self, device: &Device) -> Result<(), AppError> {
        self.save_device(device).await
    }

    /// 按节点幂等认领临时设备，禁止用发现快照覆盖已保存设备。
    async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        if let Some(saved) = self.find_by_endpoint(&device.endpoint_id).await? {
            return Ok(saved.id);
        }
        self.save_device(device).await?;
        Ok(device.id)
    }

    /// 按主键删除设备；不存在时返回 `Ok(false)`。
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError>;
}

/// 三方合并设置变更：以磁盘最新值为底，仅把 `draft` 相对 `base` 改过的字段盖上去。
///
/// 桌面与服务共用同一份本地配置、两进程都可能写；合并保证一方保存不覆盖另一方
/// 刚写入的字段，本地配置不再有版本冲突报错。`revision` 仅作内部单调序号保留。
pub fn merge_settings_changes(
    base: &AppSettings,
    draft: &AppSettings,
    disk: &AppSettings,
) -> AppSettings {
    let mut merged = disk.clone();
    if draft.theme != base.theme {
        merged.theme = draft.theme;
    }
    if draft.device_name != base.device_name {
        merged.device_name = draft.device_name.clone();
    }
    if draft.relay_policy != base.relay_policy {
        merged.relay_policy = draft.relay_policy.clone();
    }
    if draft.default_profile != base.default_profile {
        merged.default_profile = draft.default_profile.clone();
    }
    if draft.access_policy != base.access_policy {
        merged.access_policy = draft.access_policy.clone();
    }
    if draft.launch_on_startup != base.launch_on_startup {
        merged.launch_on_startup = draft.launch_on_startup;
    }
    merged
}

/// 原子配置存储端口（TOML 原子替换 + 跨进程文件锁内读-合并-写）。
#[async_trait::async_trait]
pub trait SettingsStore: Send + Sync {
    /// 加载当前已持久化设置，首次运行不存在文件时返回默认值。
    async fn load(&self) -> Result<AppSettings, AppError>;

    /// 在跨进程锁内读磁盘最新值，把 `draft` 相对 `base` 的变更合并后原子写回；
    /// 无实际变更时不写盘、不递增内部序号。永不因版本不一致报错。
    async fn save_merged(
        &self,
        base: &AppSettings,
        draft: &AppSettings,
    ) -> Result<AppSettings, AppError>;
}

/// 敏感凭据加密保险库端口（用于安全保存节点 Ed25519 私钥与无人值守密码哈希，严禁明文落盘）。
#[async_trait::async_trait]
pub trait SecretVault: Send + Sync {
    /// 安全写入指定键对应的机密字节。
    async fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), AppError>;

    /// 读取指定键对应的机密字节；不存在返回 `Ok(None)`。
    async fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, AppError>;

    /// 删除指定键对应的机密条目。
    async fn delete_secret(&self, key: &str) -> Result<(), AppError>;
}
