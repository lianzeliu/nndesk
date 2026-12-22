//! 持久化存储适配模块：SQLite 设备簿仓储、乐观 revision TOML 设置存储与原子文件写入。
//!
//! @author kongweiguang

pub mod atomic;
pub(crate) mod file_lock;
pub(crate) mod settings_dto;
pub mod settings_store;
pub(crate) mod sqlite_codec;
pub mod sqlite_devices;

pub use settings_store::{
    SettingsRecoveryState, TomlSettingsStore, supported_settings_schema_version,
};
pub use sqlite_devices::{CURRENT_DEVICE_DB_SCHEMA_VERSION, SqliteDeviceRepository};
