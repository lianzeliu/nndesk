//! 本机长期 Ed25519 节点身份密钥（32 字节种子）与无人值守访问密码 Argon2id 哈希管理。
//!
//! 关键安全约束：
//! - 32 字节 Ed25519 种子仅在 `Zeroizing<[u8; 32]>` 中驻留并经 `SecretVault` 加密持久化；
//! - 无人值守密码严禁明文落盘，仅以带独立随机盐的 Argon2id v19 PHC 哈希串密文保存；
//! - 密码核验全程采用恒定时间字节比较，防止时序侧信道泄露。
//!
//! @author kongweiguang

use std::sync::Arc;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use nndesk_application::{AppError, ports::storage::SecretVault};
use tokio::task;
use zeroize::Zeroizing;

use crate::error::InfraError;

/// 本机长期 Ed25519 节点身份密钥（32 字节种子）在 `SecretVault` 中的标准键名。
pub const NODE_IDENTITY_SEED_KEY: &str = "node.ed25519.seed";

/// 无人值守访问密码 Argon2id PHC 哈希在 `SecretVault` 中的标准键名。
pub const UNATTENDED_PASSWORD_HASH_KEY: &str = "auth.unattended.argon2id";

/// 本机主板 SMBIOS UUID 指纹哈希在 `SecretVault` 中的标准键名（防整目录拷贝克隆身份）。
pub const MACHINE_FINGERPRINT_KEY: &str = "node.machine.fingerprint";

/// Ed25519 节点身份种子固定字节长度。
pub const ED25519_SEED_BYTES: usize = 32;

const ARGON2_SALT_BYTES: usize = 16;
const ARGON2_OUTPUT_BYTES: usize = 32;
const MAX_PASSWORD_BYTES: usize = 4096;
/// 校验阶段对 PHC 参数施加合理内存上限（256 MiB），防止恶意篡改哈希引发 OOM DoS。
const MAX_VERIFY_MEMORY_KIB: u32 = 256 * 1024;
const MAX_VERIFY_ITERATIONS: u32 = 32;
const MAX_VERIFY_PARALLELISM: u32 = 16;

/// Argon2id 抗暴力破解代价参数配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Argon2Params {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

impl Argon2Params {
    /// OWASP 推荐的桌面端生产级 Argon2id 基线参数（19 MiB 内存、2 轮迭代、1 并行度）。
    pub const fn production_default() -> Self {
        Self {
            memory_kib: 19_456,
            iterations: 2,
            parallelism: 1,
        }
    }

    /// 构造并校验自定义 Argon2id 参数，拒绝低于算法最低要求或过大的代价配置。
    pub fn new(memory_kib: u32, iterations: u32, parallelism: u32) -> Result<Self, InfraError> {
        if memory_kib > MAX_VERIFY_MEMORY_KIB
            || iterations > MAX_VERIFY_ITERATIONS
            || parallelism > MAX_VERIFY_PARALLELISM
        {
            return Err(InfraError::invalid_input(
                "argon2_params",
                "Argon2id 代价参数超出安全运行上限",
            ));
        }
        Params::new(
            memory_kib,
            iterations,
            parallelism,
            Some(ARGON2_OUTPUT_BYTES),
        )
        .map_err(|err| {
            InfraError::invalid_input("argon2_params", format!("Argon2id 参数无效：{err}"))
        })?;
        Ok(Self {
            memory_kib,
            iterations,
            parallelism,
        })
    }
}

impl Default for Argon2Params {
    fn default() -> Self {
        Self::production_default()
    }
}

/// 使用 Argon2id v19 与 16 字节密码学随机盐计算标准 PHC 哈希字符串（`$argon2id$v=19$...`）。
pub fn hash_password_argon2id(
    password: &str,
    params: Argon2Params,
) -> Result<Zeroizing<String>, InfraError> {
    validate_password_input(password)?;
    let validated = Argon2Params::new(params.memory_kib, params.iterations, params.parallelism)?;
    let mut salt = [0u8; ARGON2_SALT_BYTES];
    getrandom::fill(&mut salt).map_err(|err| InfraError::Crypto {
        reason: format!("生成密码盐值失败：{err}"),
    })?;

    let derived = compute_argon2id(password.as_bytes(), &salt, validated)?;
    let salt_b64 = STANDARD_NO_PAD.encode(salt);
    let hash_b64 = STANDARD_NO_PAD.encode(derived.as_slice());
    let phc = format!(
        "$argon2id$v=19$m={},t={},p={}${salt_b64}${hash_b64}",
        validated.memory_kib, validated.iterations, validated.parallelism
    );
    Ok(Zeroizing::new(phc))
}

/// 按存储的 Argon2id v19 PHC 哈希字符串重新派生并以恒定时间比较候选密码。
pub fn verify_password_argon2id(password: &str, phc_hash: &str) -> Result<bool, InfraError> {
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let parsed = parse_phc_argon2id(phc_hash)?;
    let computed = compute_argon2id(password.as_bytes(), &parsed.salt, parsed.params)?;
    Ok(constant_time_eq(
        computed.as_slice(),
        parsed.expected_hash.as_slice(),
    ))
}

/// 基于 BLAKE3 为 32 字节 Ed25519 种子生成不可逆公开诊断指纹（绝不暴露原始种子字节）。
pub fn seed_fingerprint(seed: &[u8; ED25519_SEED_BYTES]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk:ed25519-seed-fingerprint:v1:");
    hasher.update(seed);
    let digest = hasher.finalize();
    let hex = digest.to_hex();
    hex.as_str()[..16].to_owned()
}

/// 本机长期 Ed25519 节点身份种子管理器，依托 `SecretVault` 实现加密持久化与轮换。
#[derive(Clone)]
pub struct NodeIdentityStore {
    vault: Arc<dyn SecretVault>,
}

impl NodeIdentityStore {
    /// 绑定底层加密保险库构造节点身份管理器。
    pub fn new(vault: Arc<dyn SecretVault>) -> Self {
        Self { vault }
    }

    /// 判断当前主板指纹与存档是否不一致（换机/整目录拷贝到另一台机）。
    ///
    /// 读不到 SMBIOS UUID、或旧配置尚无指纹时返回 `false` 不误判；
    /// 本函数不更新存档，供组合根在轮换主身份前同步处理其他身份种子。
    pub async fn machine_fingerprint_changed(&self) -> Result<bool, AppError> {
        let Some(current) = current_machine_fingerprint() else {
            return Ok(false);
        };
        let Some(stored) = self.vault.load_secret(MACHINE_FINGERPRINT_KEY).await? else {
            return Ok(false);
        };
        Ok(stored.as_slice() != current.as_slice())
    }

    /// 读取已保存的 32 字节 Ed25519 种子；首次启动不存在时生成密码学随机种子并加密落盘。
    ///
    /// 主板指纹与存档不一致时判定换机：轮换新身份种子并更新指纹，
    /// 账号令牌与保存的密码等其他 Vault 内容保留，不冒用旧设备 ID。
    /// 旧配置无指纹时写入当前指纹、不重置身份；读不到 UUID 时保持现状。
    pub async fn load_or_create_seed(
        &self,
    ) -> Result<Zeroizing<[u8; ED25519_SEED_BYTES]>, AppError> {
        let current = current_machine_fingerprint();
        let stored = self.vault.load_secret(MACHINE_FINGERPRINT_KEY).await?;
        let machine_changed = match (&current, &stored) {
            (Some(current), Some(stored)) => stored.as_slice() != current.as_slice(),
            _ => false,
        };
        if machine_changed {
            tracing::warn!("检测到主板指纹变化（换机或配置拷贝），生成新设备身份");
            let seed = self.rotate_seed().await?;
            if let Some(current) = current {
                self.vault
                    .store_secret(MACHINE_FINGERPRINT_KEY, &current)
                    .await?;
            }
            return Ok(seed);
        }
        if stored.is_none()
            && let Some(current) = current
        {
            self.vault
                .store_secret(MACHINE_FINGERPRINT_KEY, &current)
                .await?;
        }
        if let Some(existing) = self.load_seed().await? {
            return Ok(existing);
        }
        let seed = generate_random_seed()?;
        self.vault
            .store_secret(NODE_IDENTITY_SEED_KEY, seed.as_slice())
            .await?;
        Ok(seed)
    }

    /// 仅读取已存在的 32 字节 Ed25519 种子；不存在返回 `Ok(None)`，长度异常则 fail-closed。
    pub async fn load_seed(&self) -> Result<Option<Zeroizing<[u8; ED25519_SEED_BYTES]>>, AppError> {
        let Some(raw) = self.vault.load_secret(NODE_IDENTITY_SEED_KEY).await? else {
            return Ok(None);
        };
        let raw = Zeroizing::new(raw);
        let seed: [u8; ED25519_SEED_BYTES] = raw.as_slice().try_into().map_err(|_| {
            AppError::from(InfraError::VaultCorrupt {
                reason: format!(
                    "节点 Ed25519 种子长度无效：期望 {ED25519_SEED_BYTES} 字节，实际 {} 字节",
                    raw.len()
                ),
            })
        })?;
        Ok(Some(Zeroizing::new(seed)))
    }

    /// 强制生成并覆盖保存新的 32 字节节点身份种子（用于显式重置本机节点身份）。
    pub async fn rotate_seed(&self) -> Result<Zeroizing<[u8; ED25519_SEED_BYTES]>, AppError> {
        let seed = generate_random_seed()?;
        self.vault
            .store_secret(NODE_IDENTITY_SEED_KEY, seed.as_slice())
            .await?;
        Ok(seed)
    }

    /// 删除已持久化的节点身份种子。
    pub async fn delete_seed(&self) -> Result<(), AppError> {
        self.vault.delete_secret(NODE_IDENTITY_SEED_KEY).await
    }
}

/// 无人值守访问密码管理器：所有 Argon2id CPU 密集计算调度至 Tokio 阻塞池，仅在 `SecretVault` 中密文存储哈希。
#[derive(Clone)]
pub struct UnattendedPasswordStore {
    vault: Arc<dyn SecretVault>,
    params: Argon2Params,
}

impl UnattendedPasswordStore {
    /// 使用生产级默认 Argon2id 参数构造无人值守密码管理器。
    pub fn new(vault: Arc<dyn SecretVault>) -> Self {
        Self {
            vault,
            params: Argon2Params::production_default(),
        }
    }

    /// 使用显式校验后的 Argon2id 参数构造管理器（便于按设备性能调优或加速隔离测试）。
    pub fn with_params(vault: Arc<dyn SecretVault>, params: Argon2Params) -> Self {
        Self { vault, params }
    }

    /// 设置或更新无人值守访问密码：计算 Argon2id 哈希并加密落盘，绝不持久化明文密码。
    pub async fn set_password(&self, plaintext_password: &str) -> Result<(), AppError> {
        let password = Zeroizing::new(plaintext_password.to_owned());
        let params = self.params;
        let phc = task::spawn_blocking(move || hash_password_argon2id(&password, params))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("计算无人值守密码 Argon2id 哈希：{err}"),
            })?
            .map_err(AppError::from)?;
        self.vault
            .store_secret(UNATTENDED_PASSWORD_HASH_KEY, phc.as_bytes())
            .await
    }

    /// 校验候选密码是否匹配已保存的 Argon2id 哈希；尚未设置无人值守密码时返回 `Ok(false)`。
    pub async fn verify_password(&self, candidate: &str) -> Result<bool, AppError> {
        let Some(raw_hash) = self.vault.load_secret(UNATTENDED_PASSWORD_HASH_KEY).await? else {
            return Ok(false);
        };
        let mut raw_hash = Zeroizing::new(raw_hash);
        let phc = Zeroizing::new(String::from_utf8(std::mem::take(&mut *raw_hash)).map_err(
            |_| {
                AppError::from(InfraError::VaultCorrupt {
                    reason: "无人值守密码哈希不是有效的 UTF-8 PHC 文本".to_owned(),
                })
            },
        )?);
        let candidate = Zeroizing::new(candidate.to_owned());
        task::spawn_blocking(move || verify_password_argon2id(&candidate, &phc))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("校验无人值守密码 Argon2id 哈希：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 判断本机是否已配置无人值守访问密码。
    pub async fn is_configured(&self) -> Result<bool, AppError> {
        Ok(self
            .vault
            .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
            .await?
            .is_some())
    }

    /// 清除无人值守访问密码哈希。
    pub async fn clear_password(&self) -> Result<(), AppError> {
        self.vault.delete_secret(UNATTENDED_PASSWORD_HASH_KEY).await
    }
}

/// 解析后的标准 Argon2id PHC 结构。
struct ParsedPhc {
    params: Argon2Params,
    salt: Vec<u8>,
    expected_hash: Zeroizing<Vec<u8>>,
}

/// 校验用户输入的无人值守密码非空且在长度上限内。
fn validate_password_input(password: &str) -> Result<(), InfraError> {
    if password.is_empty() {
        return Err(InfraError::invalid_input(
            "password",
            "无人值守访问密码不能为空",
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(InfraError::invalid_input(
            "password",
            format!("无人值守访问密码长度不能超过 {MAX_PASSWORD_BYTES} 字节"),
        ));
    }
    Ok(())
}

/// 执行 Argon2id v19 哈希派生，并将输出装入自动零化数组。
fn compute_argon2id(
    password: &[u8],
    salt: &[u8],
    params: Argon2Params,
) -> Result<Zeroizing<[u8; ARGON2_OUTPUT_BYTES]>, InfraError> {
    let argon_params = Params::new(
        params.memory_kib,
        params.iterations,
        params.parallelism,
        Some(ARGON2_OUTPUT_BYTES),
    )
    .map_err(|err| InfraError::Crypto {
        reason: format!("构造 Argon2id 参数失败：{err}"),
    })?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params);
    let mut output = Zeroizing::new([0u8; ARGON2_OUTPUT_BYTES]);
    argon2
        .hash_password_into(password, salt, output.as_mut_slice())
        .map_err(|err| InfraError::Crypto {
            reason: format!("执行 Argon2id 计算失败：{err}"),
        })?;
    Ok(output)
}

/// 严格解析 `$argon2id$v=19$m=<m>,t=<t>,p=<p>$<salt>$<hash>` 格式字符串。
fn parse_phc_argon2id(phc: &str) -> Result<ParsedPhc, InfraError> {
    let parts: Vec<&str> = phc.split('$').collect();
    if parts.len() != 6 || !parts[0].is_empty() || parts[1] != "argon2id" || parts[2] != "v=19" {
        return Err(InfraError::VaultCorrupt {
            reason: "无人值守密码哈希格式无效（必须为 Argon2id v=19 PHC 字符串）".to_owned(),
        });
    }

    let mut memory_kib = None;
    let mut iterations = None;
    let mut parallelism = None;
    for pair in parts[3].split(',') {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(InfraError::VaultCorrupt {
                reason: "Argon2id PHC 参数段语法无效".to_owned(),
            });
        };
        let parsed_value = value.parse::<u32>().map_err(|_| InfraError::VaultCorrupt {
            reason: "Argon2id PHC 参数包含非法整数".to_owned(),
        })?;
        match key {
            "m" => memory_kib = Some(parsed_value),
            "t" => iterations = Some(parsed_value),
            "p" => parallelism = Some(parsed_value),
            _ => {
                return Err(InfraError::VaultCorrupt {
                    reason: format!("Argon2id PHC 包含未知参数：{key}"),
                });
            }
        }
    }

    let params = Argon2Params::new(
        memory_kib.ok_or_else(|| InfraError::VaultCorrupt {
            reason: "Argon2id PHC 缺少 m 参数".to_owned(),
        })?,
        iterations.ok_or_else(|| InfraError::VaultCorrupt {
            reason: "Argon2id PHC 缺少 t 参数".to_owned(),
        })?,
        parallelism.ok_or_else(|| InfraError::VaultCorrupt {
            reason: "Argon2id PHC 缺少 p 参数".to_owned(),
        })?,
    )?;

    let salt = STANDARD_NO_PAD
        .decode(parts[4])
        .map_err(|_| InfraError::VaultCorrupt {
            reason: "Argon2id PHC 盐值 Base64 无效".to_owned(),
        })?;
    if salt.len() < 8 {
        return Err(InfraError::VaultCorrupt {
            reason: "Argon2id PHC 盐值长度不足 8 字节".to_owned(),
        });
    }
    let expected_hash =
        Zeroizing::new(
            STANDARD_NO_PAD
                .decode(parts[5])
                .map_err(|_| InfraError::VaultCorrupt {
                    reason: "Argon2id PHC 摘要 Base64 无效".to_owned(),
                })?,
        );
    if expected_hash.len() != ARGON2_OUTPUT_BYTES {
        return Err(InfraError::VaultCorrupt {
            reason: format!(
                "Argon2id PHC 摘要长度无效：期望 {ARGON2_OUTPUT_BYTES} 字节，实际 {} 字节",
                expected_hash.len()
            ),
        });
    }

    Ok(ParsedPhc {
        params,
        salt,
        expected_hash,
    })
}

/// 读取当前主板 SMBIOS UUID 并哈希为机器指纹；读不到或非 Windows 返回 `None`。
///
/// 只存哈希不存原始 UUID。重装系统指纹不变，换主板才变。
pub fn current_machine_fingerprint() -> Option<[u8; 32]> {
    let uuid = read_smbios_uuid()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk:smbios-uuid-fingerprint:v1:");
    hasher.update(&uuid);
    Some(*hasher.finalize().as_bytes())
}

/// Windows 经 `GetSystemFirmwareTable('RSMB')` 读取原始 SMBIOS 表并解析 Type 1 UUID。
#[cfg(windows)]
fn read_smbios_uuid() -> Option<[u8; 16]> {
    unsafe extern "system" {
        fn GetSystemFirmwareTable(
            firmware_table_provider_signature: u32,
            firmware_table_id: u32,
            firmware_table_buffer: *mut u8,
            buffer_size: u32,
        ) -> u32;
    }
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: 先以空缓冲查询所需大小，再按大小分配并填充；两次调用参数均合法。
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if size == 0 || size > 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: buf 长度为上一步返回的所需大小。
    let written = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), size) };
    if written == 0 || written > size {
        return None;
    }
    buf.truncate(written as usize);
    parse_smbios_uuid(&buf)
}

/// 非 Windows 暂不读取主板 UUID，返回 `None` 保持现有身份行为。
#[cfg(not(windows))]
fn read_smbios_uuid() -> Option<[u8; 16]> {
    None
}

/// 解析 RawSMBIOSData：8 字节头后逐结构扫描 Type 1（System Information）的 UUID 字段。
///
/// 全 0 / 全 FF 视为固件未写入有效 UUID，返回 `None` 防误判换机。
pub fn parse_smbios_uuid(raw: &[u8]) -> Option<[u8; 16]> {
    let table = raw.get(8..)?;
    let mut offset = 0usize;
    while offset + 4 <= table.len() {
        let kind = table[offset];
        let length = table[offset + 1] as usize;
        if length < 4 || offset + length > table.len() {
            return None;
        }
        if kind == 1 {
            if length < 24 {
                return None;
            }
            let uuid: [u8; 16] = table[offset + 8..offset + 24].try_into().ok()?;
            if uuid.iter().all(|&b| b == 0) || uuid.iter().all(|&b| b == 0xFF) {
                return None;
            }
            return Some(uuid);
        }
        if kind == 127 {
            return None;
        }
        // 跳过格式化区与字符串集（双 NUL 结尾）。
        let mut next = offset + length;
        loop {
            if next + 1 >= table.len() {
                return None;
            }
            if table[next] == 0 && table[next + 1] == 0 {
                next += 2;
                break;
            }
            next += 1;
        }
        offset = next;
    }
    None
}

/// 生成 32 字节密码学随机 Ed25519 种子并封装为 `Zeroizing`。
fn generate_random_seed() -> Result<Zeroizing<[u8; ED25519_SEED_BYTES]>, InfraError> {
    let mut seed = Zeroizing::new([0u8; ED25519_SEED_BYTES]);
    getrandom::fill(seed.as_mut_slice()).map_err(|err| InfraError::Crypto {
        reason: format!("生成 Ed25519 随机种子失败：{err}"),
    })?;
    Ok(seed)
}

/// 恒定时间字节比较，避免认证核验暴露时序侧信道。
fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 主板指纹哈希的十六进制形式，供上报服务端识别同机旧身份；只报哈希不报原始 UUID。
pub fn current_machine_fingerprint_hex() -> Option<String> {
    current_machine_fingerprint()
        .map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// 主板指纹读取失败时界面与日志共用的明确提示（不静默回退）。
pub const MACHINE_FINGERPRINT_FALLBACK_WARNING: &str = "主板指纹读取失败，删配置后将视为新机";

/// 本机同步身份：主板指纹为主键；SMBIOS 读不到/空/全零时回退 `ep:{endpoint_id}`，
/// `smbios_ok=false` 供界面提示与日志告警，绝不静默冒充稳定指纹。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachineIdentity {
    pub fingerprint: String,
    pub smbios_ok: bool,
}

/// 纯函数：由 SMBIOS 指纹十六进制（可空）与本机 endpoint 合成本机同步身份，供契约测试锁定。
pub fn resolve_machine_identity(
    smbios_fingerprint_hex: Option<String>,
    endpoint_id: &str,
) -> MachineIdentity {
    match smbios_fingerprint_hex
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty() && value.bytes().any(|byte| byte != b'0'))
    {
        Some(fingerprint) => MachineIdentity {
            fingerprint,
            smbios_ok: true,
        },
        None => MachineIdentity {
            fingerprint: format!("ep:{}", endpoint_id.trim().to_ascii_lowercase()),
            smbios_ok: false,
        },
    }
}

/// 读取本机同步身份；回退时每进程只打一条明确告警日志，避免心跳刷屏又不静默。
pub fn local_machine_identity(endpoint_id: &str) -> MachineIdentity {
    let identity = resolve_machine_identity(current_machine_fingerprint_hex(), endpoint_id);
    if !identity.smbios_ok {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "{}：SMBIOS UUID 读不到/为空/全零，本机同步指纹回退为 ep:{{endpoint_id}}，删配置重生成后服务端将视为新机",
                MACHINE_FINGERPRINT_FALLBACK_WARNING
            );
        });
    }
    identity
}
