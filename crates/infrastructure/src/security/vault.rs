//! 生产级加密凭据保险库（`SecretVault`）：使用 XChaCha20-Poly1305 与键绑定 AAD 加密落盘，
//! 配合可插拔 `MasterKeyProvider`（桌面与服务共用配置，统一本地密钥文件）与 `Zeroizing` 内存保护。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chrono::Utc;
use nndesk_application::{AppError, ports::storage::SecretVault};
use serde::{Deserialize, Serialize};
use tokio::task;
use zeroize::Zeroizing;

use crate::{
    error::InfraError,
    security::key_provider::{MASTER_KEY_BYTES, MasterKeyProvider},
    storage::{
        atomic::{atomic_write_secret_file, ensure_regular_or_missing},
        file_lock::lock_sibling,
    },
};
#[cfg(feature = "desktop")]
use crate::{
    paths::DataDirLayout,
    security::key_provider::{LocalSealedKeyFileProvider, SystemKeyringMasterKeyProvider},
};

/// 当前本地加密 Vault 文件 schema 版本号。
pub const VAULT_SCHEMA_VERSION: u32 = 1;

const VAULT_ALGORITHM: &str = "xchacha20poly1305";
const XNONCE_BYTES: usize = 24;
const MAX_SECRET_BYTES: usize = 4 * 1024 * 1024;
const MAX_VAULT_FILE_BYTES: u64 = 64 * 1024 * 1024;
const AAD_PREFIX: &str = "nndesk:vault:v1:";

/// 本地加密 Vault TOML 文档结构（故意不派生 `Debug` 防止密文与键名意外打印到日志）。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultDocumentDto {
    schema_version: u32,
    #[serde(default)]
    entries: Vec<VaultEntryDto>,
}

/// 单条加密凭据记录，绑定独立 24 字节随机 nonce 与 key 级联 AAD。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultEntryDto {
    key: String,
    algorithm: String,
    nonce_b64: String,
    ciphertext_b64: String,
    created_at: String,
    updated_at: String,
}

/// 基于 XChaCha20-Poly1305 与可插拔主密钥后端的生产级 `SecretVault` 实现。
#[derive(Clone)]
pub struct EncryptedSecretVault {
    vault_path: PathBuf,
    master_key_provider: Arc<dyn MasterKeyProvider>,
    io_lock: Arc<Mutex<()>>,
}

impl EncryptedSecretVault {
    /// 按默认数据目录构造生产级 Vault：桌面与服务共用一份配置，主密钥统一存本地文件。
    #[cfg(feature = "desktop")]
    pub fn open_default() -> Result<Self, InfraError> {
        let layout = DataDirLayout::resolve_default()?;
        Ok(Self::with_local_key_file(&layout))
    }

    /// 绑定指定数据目录，主密钥统一存 `vault.key` 文件（SYSTEM 服务读不到用户密钥环，
    /// 共用配置必须同钥）。存量桌面若主密钥只在系统密钥环、尚无 `vault.key`，
    /// 首次构造时一次性导出落文件，之后只用文件。
    #[cfg(feature = "desktop")]
    pub fn with_local_key_file(layout: &DataDirLayout) -> Self {
        let file_provider = LocalSealedKeyFileProvider::new(layout.local_vault_key_path());
        if matches!(file_provider.load_master_key(), Ok(None))
            && let Ok(Some(key)) =
                SystemKeyringMasterKeyProvider::default_nndesk().load_master_key()
        {
            let _ = file_provider.store_master_key(&key);
        }
        Self::new(layout.vault_path(), Arc::new(file_provider))
    }

    /// 使用显式指定路径与主密钥提供者构造加密保险库（适用于口令封装文件或测试隔离后端）。
    pub fn new(
        vault_path: impl Into<PathBuf>,
        master_key_provider: Arc<dyn MasterKeyProvider>,
    ) -> Self {
        Self {
            vault_path: vault_path.into(),
            master_key_provider,
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    /// 返回当前本地加密 Vault 文件路径。
    pub fn vault_path(&self) -> &Path {
        &self.vault_path
    }

    /// 列出当前保险库中所有已存储的键名（不解密密文），便于运维盘点。
    pub async fn list_keys(&self) -> Result<Vec<String>, AppError> {
        let vault = self.clone();
        task::spawn_blocking(move || {
            let _guard = vault.lock_io()?;
            let doc = vault.read_document_sync()?;
            Ok::<Vec<String>, InfraError>(doc.entries.into_iter().map(|e| e.key).collect())
        })
        .await
        .map_err(|err| InfraError::TaskJoin {
            reason: format!("列出保险库键名：{err}"),
        })?
        .map_err(AppError::from)
    }

    /// 同步加密写入单条机密字节，必要时在空 Vault 上首次生成随机 32 字节主密钥。
    fn store_secret_sync(&self, key: &str, secret: &[u8]) -> Result<(), InfraError> {
        validate_secret_key(key)?;
        if secret.len() > MAX_SECRET_BYTES {
            return Err(InfraError::invalid_input(
                "secret",
                format!("单条机密长度超过上限（{MAX_SECRET_BYTES} 字节）"),
            ));
        }

        let _guard = self.lock_io()?;
        let _cross = lock_sibling(&self.vault_path)?;
        let mut doc = self.read_document_sync()?;
        let master_key = self.load_or_init_master_key(&doc)?;

        // 若已有条目，先校验当前主密钥与历史条目兼容，防止错误主密钥混写造成局部不可解密。
        validate_master_key_against_entries(&master_key, &doc)?;

        let mut next_entry = encrypt_entry(&master_key, key, secret)?;
        if let Some(previous) = doc.entries.iter().find(|entry| entry.key == key) {
            next_entry.created_at.clone_from(&previous.created_at);
            doc.entries.retain(|entry| entry.key != key);
        }
        doc.entries.push(next_entry);
        doc.entries.sort_by(|lhs, rhs| lhs.key.cmp(&rhs.key));

        let rendered = encode_vault_document(&doc)?;
        atomic_write_secret_file(&self.vault_path, rendered.as_bytes())
    }

    /// 同步读取并解密单条机密字节；不存在返回 `Ok(None)`，密钥不匹配或密文篡改返回显式错误。
    fn load_secret_sync(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, InfraError> {
        validate_secret_key(key)?;
        let _guard = self.lock_io()?;
        let doc = self.read_document_sync()?;
        let Some(entry) = doc.entries.iter().find(|item| item.key == key) else {
            return Ok(None);
        };
        let master_key = self.master_key_provider.load_master_key()?.ok_or_else(|| {
            InfraError::VaultKeyMismatch {
                reason: "存在已加密的保险库条目，但无法找到对应的主密钥".to_owned(),
            }
        })?;
        let plaintext = decrypt_entry(&master_key, entry)?;
        Ok(Some(plaintext))
    }

    /// 同步删除指定键条目并原子落盘；键不存在时幂等返回 `Ok(())`。
    fn delete_secret_sync(&self, key: &str) -> Result<(), InfraError> {
        validate_secret_key(key)?;
        let _guard = self.lock_io()?;
        let _cross = lock_sibling(&self.vault_path)?;
        let mut doc = self.read_document_sync()?;
        let before = doc.entries.len();
        doc.entries.retain(|entry| entry.key != key);
        if doc.entries.len() == before {
            return Ok(());
        }
        let rendered = encode_vault_document(&doc)?;
        atomic_write_secret_file(&self.vault_path, rendered.as_bytes())
    }

    /// 读取主密钥；仅在保险库尚无任何条目时自动生成随机主密钥，存在旧条目而缺密钥时 fail-closed。
    fn load_or_init_master_key(
        &self,
        doc: &VaultDocumentDto,
    ) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, InfraError> {
        if let Some(existing) = self.master_key_provider.load_master_key()? {
            return Ok(existing);
        }
        if !doc.entries.is_empty() {
            return Err(InfraError::VaultKeyMismatch {
                reason: "检测到已有加密保险库条目但主密钥缺失，已拒绝自动生成新密钥以防覆盖"
                    .to_owned(),
            });
        }
        let mut fresh = Zeroizing::new([0u8; MASTER_KEY_BYTES]);
        getrandom::fill(fresh.as_mut_slice()).map_err(|err| InfraError::Crypto {
            reason: format!("生成 32 字节随机主密钥失败：{err}"),
        })?;
        self.master_key_provider.store_master_key(&fresh)?;
        Ok(fresh)
    }

    /// 读取并严格校验本地 `vault.toml`；文件缺失视为空保险库，损坏或未来版本 fail-closed。
    fn read_document_sync(&self) -> Result<VaultDocumentDto, InfraError> {
        ensure_regular_or_missing(&self.vault_path)?;
        match fs::symlink_metadata(&self.vault_path) {
            Ok(meta) if meta.len() > MAX_VAULT_FILE_BYTES => {
                return Err(InfraError::VaultCorrupt {
                    reason: format!(
                        "vault.toml 大小（{} 字节）超过安全上限（{MAX_VAULT_FILE_BYTES} 字节）",
                        meta.len()
                    ),
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(VaultDocumentDto {
                    schema_version: VAULT_SCHEMA_VERSION,
                    entries: Vec::new(),
                });
            }
            Err(err) => return Err(InfraError::storage_io("检查 vault.toml 大小", err)),
        }
        let raw = match fs::read_to_string(&self.vault_path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(VaultDocumentDto {
                    schema_version: VAULT_SCHEMA_VERSION,
                    entries: Vec::new(),
                });
            }
            Err(err) => return Err(InfraError::storage_io("读取本地加密保险库文件", err)),
        };
        parse_vault_document(&raw)
    }

    /// 获取进程内保险库写锁，串行化同一 Vault 文件的并发更新。
    fn lock_io(&self) -> Result<std::sync::MutexGuard<'_, ()>, InfraError> {
        self.io_lock.lock().map_err(|_| InfraError::VaultCorrupt {
            reason: "保险库互斥锁已中毒".to_owned(),
        })
    }
}

#[async_trait::async_trait]
impl SecretVault for EncryptedSecretVault {
    /// 加密并持久化机密字节，调用结束后立即清零中间缓冲副本。
    async fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), AppError> {
        let vault = self.clone();
        let key = key.to_owned();
        let secret = Zeroizing::new(secret.to_vec());
        task::spawn_blocking(move || vault.store_secret_sync(&key, secret.as_slice()))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("写入加密保险库：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 从本地加密保险库解密指定键对应的机密字节。
    async fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, AppError> {
        let vault = self.clone();
        let key = key.to_owned();
        let loaded = task::spawn_blocking(move || vault.load_secret_sync(&key))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("读取加密保险库：{err}"),
            })?
            .map_err(AppError::from)?;
        Ok(loaded.map(|mut secret| std::mem::take(&mut *secret)))
    }

    /// 从本地加密保险库删除指定键条目。
    async fn delete_secret(&self, key: &str) -> Result<(), AppError> {
        let vault = self.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || vault.delete_secret_sync(&key))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("删除加密保险库条目：{err}"),
            })?
            .map_err(AppError::from)
    }
}

/// 校验机密键名合法性，限制字符集与长度以防路径或 AAD 注入。
fn validate_secret_key(key: &str) -> Result<(), InfraError> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed != key || key.len() > 128 {
        return Err(InfraError::invalid_input(
            "secret_key",
            "机密键名必须为 1 到 128 字节且不含首尾空白",
        ));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'/'))
    {
        return Err(InfraError::invalid_input(
            "secret_key",
            "机密键名仅允许 ASCII 字母、数字及 . - _ : /",
        ));
    }
    Ok(())
}

/// 构造单条密文的关联认证数据（AAD），防止攻击者在磁盘上跨键调换两条密文。
fn entry_aad(key: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_PREFIX.len() + key.len());
    aad.extend_from_slice(AAD_PREFIX.as_bytes());
    aad.extend_from_slice(key.as_bytes());
    aad
}

/// 使用 XChaCha20-Poly1305 与随机 24 字节 nonce 加密单条机密。
fn encrypt_entry(
    master_key: &[u8; MASTER_KEY_BYTES],
    key: &str,
    plaintext: &[u8],
) -> Result<VaultEntryDto, InfraError> {
    let cipher = XChaCha20Poly1305::new_from_slice(master_key).map_err(|_| InfraError::Crypto {
        reason: "初始化 XChaCha20-Poly1305 密码器失败".to_owned(),
    })?;
    let mut nonce = [0u8; XNONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|err| InfraError::Crypto {
        reason: format!("生成加密 nonce 失败：{err}"),
    })?;
    let aad = entry_aad(key);
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: aad.as_slice(),
            },
        )
        .map_err(|_| InfraError::Crypto {
            reason: "加密机密条目失败".to_owned(),
        })?;
    let now = Utc::now().to_rfc3339();
    Ok(VaultEntryDto {
        key: key.to_owned(),
        algorithm: VAULT_ALGORITHM.to_owned(),
        nonce_b64: BASE64.encode(nonce),
        ciphertext_b64: BASE64.encode(ciphertext),
        created_at: now.clone(),
        updated_at: now,
    })
}

/// 使用主密钥与键绑定 AAD 解密单条密文，返回受 `Zeroizing` 保护的明文字节。
fn decrypt_entry(
    master_key: &[u8; MASTER_KEY_BYTES],
    entry: &VaultEntryDto,
) -> Result<Zeroizing<Vec<u8>>, InfraError> {
    if entry.algorithm != VAULT_ALGORITHM {
        return Err(InfraError::VaultCorrupt {
            reason: format!("条目使用了未知加密算法：{}", entry.algorithm),
        });
    }
    let nonce_bytes = BASE64
        .decode(&entry.nonce_b64)
        .map_err(|_| InfraError::VaultCorrupt {
            reason: "条目 nonce Base64 损坏".to_owned(),
        })?;
    let nonce: [u8; XNONCE_BYTES] =
        nonce_bytes
            .try_into()
            .map_err(|_| InfraError::VaultCorrupt {
                reason: "条目 nonce 长度不等于 24 字节".to_owned(),
            })?;
    let ciphertext =
        BASE64
            .decode(&entry.ciphertext_b64)
            .map_err(|_| InfraError::VaultCorrupt {
                reason: "条目密文 Base64 损坏".to_owned(),
            })?;
    let cipher = XChaCha20Poly1305::new_from_slice(master_key).map_err(|_| InfraError::Crypto {
        reason: "初始化解密密码器失败".to_owned(),
    })?;
    let aad = entry_aad(&entry.key);
    let plaintext = cipher
        .decrypt(
            &XNonce::from(nonce),
            Payload {
                msg: ciphertext.as_slice(),
                aad: aad.as_slice(),
            },
        )
        .map_err(|_| InfraError::VaultKeyMismatch {
            reason: "无法使用当前主密钥解密保险库条目（密钥不匹配或密文被篡改）".to_owned(),
        })?;
    Ok(Zeroizing::new(plaintext))
}

/// 在写入新条目前校验主密钥与既有条目一致，避免多主密钥混写。
fn validate_master_key_against_entries(
    master_key: &[u8; MASTER_KEY_BYTES],
    doc: &VaultDocumentDto,
) -> Result<(), InfraError> {
    for entry in &doc.entries {
        let _verified = decrypt_entry(master_key, entry)?;
    }
    Ok(())
}

/// 解析并校验 `vault.toml` 文档结构：拒绝未来 schema、版本 0、重复键名与非法键名。
fn parse_vault_document(raw: &str) -> Result<VaultDocumentDto, InfraError> {
    let doc: VaultDocumentDto = toml::from_str(raw).map_err(|err| InfraError::VaultCorrupt {
        reason: format!("vault.toml 解析失败：{err}"),
    })?;
    if doc.schema_version > VAULT_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "vault.toml 加密保险库",
            found: doc.schema_version,
            supported: VAULT_SCHEMA_VERSION,
        });
    }
    if doc.schema_version == 0 {
        return Err(InfraError::VaultCorrupt {
            reason: "vault.toml 的 schema_version 不能为 0".to_owned(),
        });
    }
    let mut seen = HashSet::with_capacity(doc.entries.len());
    for entry in &doc.entries {
        validate_secret_key(&entry.key)?;
        if !seen.insert(entry.key.as_str()) {
            return Err(InfraError::VaultCorrupt {
                reason: "vault.toml 包含重复的机密键名".to_owned(),
            });
        }
    }
    Ok(doc)
}

/// 将内存 Vault 文档编码为格式化 TOML。
fn encode_vault_document(doc: &VaultDocumentDto) -> Result<String, InfraError> {
    toml::to_string_pretty(doc).map_err(|err| InfraError::Crypto {
        reason: format!("序列化 vault.toml 失败：{err}"),
    })
}
