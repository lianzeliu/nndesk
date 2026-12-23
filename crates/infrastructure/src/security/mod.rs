//! 安全与凭据存储模块：系统密钥环优先的本地加密 `SecretVault`、Ed25519 节点身份种子与 Argon2id 无人值守密码管理。
//!
//! @author kongweiguang

pub mod file_access_guard;
pub mod identity;
pub mod key_provider;
pub mod passphrase_key;
pub mod vault;

pub use file_access_guard::{
    ClipboardOfferRollback, FileAccessOperation, FileSessionTrust, HostFileAccessGuard,
    HostFileAccessPolicy, MAX_OFFERED_CLIPBOARD_FILES, collect_default_forbidden_roots,
    is_path_within_root,
};
pub use identity::{
    Argon2Params, MACHINE_FINGERPRINT_FALLBACK_WARNING, MACHINE_FINGERPRINT_KEY, MachineIdentity,
    NODE_IDENTITY_SEED_KEY, NodeIdentityStore, UNATTENDED_PASSWORD_HASH_KEY,
    UnattendedPasswordStore, current_machine_fingerprint, current_machine_fingerprint_hex,
    hash_password_argon2id, local_machine_identity, parse_smbios_uuid, resolve_machine_identity,
    seed_fingerprint, verify_password_argon2id,
};
#[cfg(feature = "desktop")]
pub use key_provider::SystemKeyringMasterKeyProvider;
pub use key_provider::{
    HybridMasterKeyProvider, LocalSealedKeyFileProvider, MasterKeyProvider,
    MemoryMasterKeyProvider, PassphraseKeyFileProvider,
};
pub use vault::{EncryptedSecretVault, VAULT_SCHEMA_VERSION};
