//! 双列表升级前保留一致快照。@author kongweiguang

use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{
    Connection, OpenFlags, TransactionBehavior,
    backup::{Backup, StepResult},
};
use tempfile::NamedTempFile;

use super::{CURRENT_DEVICE_DB_SCHEMA_VERSION, InfraError};

const SCHEMA_V1_DDL: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
    os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
    favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    group_name TEXT, lan_addresses_json TEXT NOT NULL, last_seen_at TEXT,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
    default_profile_json TEXT NOT NULL, notes TEXT
);
CREATE TABLE IF NOT EXISTS quick_launch_presets (
    id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
    name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
    preferred_display_id INTEGER, access_mode TEXT NOT NULL,
    FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_devices_endpoint_id ON devices(endpoint_id);
CREATE INDEX IF NOT EXISTS idx_devices_favorite_group ON devices(favorite DESC, group_name, name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_presets_device_order ON quick_launch_presets(device_id, sort_order ASC);";

const SCHEMA_V2_DDL: &str = "
CREATE TABLE IF NOT EXISTS device_quick_apps (
    id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    name TEXT NOT NULL, executable_path TEXT NOT NULL, args_json TEXT NOT NULL,
    icon_key TEXT, sort_order INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quick_apps_device_order ON device_quick_apps(device_id, sort_order ASC);";

/// 检查版本先于修改 WAL 模式，避免降级打开改写未来版本的库文件。
pub(super) fn read_schema_version(conn: &Connection) -> Result<u32, InfraError> {
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(migration_error)?;
    if version > CURRENT_DEVICE_DB_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "设备簿 SQLite 数据库",
            found: version,
            supported: CURRENT_DEVICE_DB_SCHEMA_VERSION,
        });
    }
    Ok(version)
}

/// 旧库逐版提交，写锁内复核版本，以便多进程同时首次启动也不会重复升级。
pub(super) fn migrate_schema(conn: &mut Connection, path: &Path) -> Result<(), InfraError> {
    let initial = read_schema_version(conn)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(migration_error)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
    )
    .map_err(migration_error)?;
    for (version, ddl, description) in [
        (
            1,
            SCHEMA_V1_DDL,
            "initial devices and quick_launch_presets schema with WAL and FK",
        ),
        (
            2,
            SCHEMA_V2_DDL,
            "add device_quick_apps table for remote quick-launch apps",
        ),
    ] {
        if initial >= version {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(migration_error)?;
        if read_schema_version(&tx)? >= version {
            continue;
        }
        tx.execute_batch(ddl).map_err(migration_error)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![version, description, Utc::now().to_rfc3339()],
        )
        .map_err(migration_error)?;
        tx.pragma_update(None, "user_version", version)
            .map_err(migration_error)?;
        tx.commit().map_err(migration_error)?;
    }
    if initial < 3 {
        let backup = initial != 0 && path != Path::new(":memory:");
        migrate(conn, backup.then_some(path))?;
    }
    if initial < 4 {
        migrate_v4(conn)?;
    }
    if initial < 5 {
        migrate_v5(conn)?;
    }
    if initial < 6 {
        migrate_v6(conn)?;
    }
    validate_schema_tables(conn)?;
    conn.prepare("SELECT last_app_tab, custom_alias, latency_ms, machine_fingerprint FROM devices")
        .map_err(migration_error)?;
    conn.prepare("SELECT launch_mode,app_id FROM device_quick_apps")
        .map_err(migration_error)?;
    Ok(())
}

/// 备份与主库均需具备完整的核心表，避免用损坏的快照冒充可恢复数据。
fn validate_schema_tables(conn: &Connection) -> Result<(), InfraError> {
    for table in [
        "schema_migrations",
        "devices",
        "quick_launch_presets",
        "device_quick_apps",
    ] {
        if !conn.table_exists(None, table).map_err(migration_error)? {
            return Err(InfraError::database(
                "核验数据表结构",
                format!("缺少核心表 {table}"),
            ));
        }
    }
    Ok(())
}

/// 将备份失败与 SQL 失败统一为可追踪的迁移故障。
fn migration_error(error: rusqlite::Error) -> InfraError {
    InfraError::database("设备库版本校验与升级", error.to_string())
}

/// 写锁下对每次迁移生成独立快照；重试不覆盖既有副本，且不得沿用过期内容。
fn snapshot(path: &Path) -> Result<(), InfraError> {
    let mut name = path.as_os_str().to_owned();
    name.push(".v2.bak");
    let mut target = PathBuf::from(name);
    if target.is_file() {
        let backup = Connection::open_with_flags(&target, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(migration_error)?;
        if read_schema_version(&backup)? != 2 {
            return Err(InfraError::database("校验既有快照", "备份不是 v2 数据库"));
        }
        validate_schema_tables(&backup)?;
        let mut unique = path.as_os_str().to_owned();
        unique.push(format!(".v2.{}.bak", uuid::Uuid::new_v4()));
        target = PathBuf::from(unique);
    }
    let temp = NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
        .map_err(|err| InfraError::storage_io("创建设备库临时快照", err))?;
    {
        let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(migration_error)?;
        let mut dest = Connection::open(temp.path()).map_err(migration_error)?;
        let backup = Backup::new(&source, &mut dest).map_err(migration_error)?;
        if !matches!(backup.step(-1).map_err(migration_error)?, StepResult::Done) {
            return Err(InfraError::database("备份设备库", "快照未完整写入"));
        }
    }
    temp.persist_noclobber(target)
        .map_err(|err| InfraError::storage_io("发布设备库快照", err.error))?;
    Ok(())
}

/// 将 DDL、版本和历史放在一个事务内，等待并发升级后再次核对实际版本。
fn migrate(conn: &mut Connection, path: Option<&Path>) -> Result<(), InfraError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    if read_schema_version(&tx)? == 3 {
        return Ok(());
    }
    validate_schema_tables(&tx)?;
    if let Some(path) = path {
        snapshot(path)?;
    }
    tx.execute_batch("ALTER TABLE device_quick_apps ADD COLUMN launch_mode TEXT NOT NULL DEFAULT 'desktop_quick';
        ALTER TABLE device_quick_apps ADD COLUMN app_id TEXT;
        DROP INDEX IF EXISTS idx_quick_apps_device_order;
        CREATE INDEX idx_quick_apps_device_order ON device_quick_apps(device_id, launch_mode, sort_order ASC);
        ALTER TABLE devices ADD COLUMN last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick';
        PRAGMA user_version=3;").map_err(migration_error)?;
    tx.execute("INSERT INTO schema_migrations(version, description, applied_at) VALUES (3, 'dual quick app lists', ?1)", [Utc::now().to_rfc3339()]).map_err(migration_error)?;
    tx.commit().map_err(migration_error)
}

/// 查询表是否已有指定列，供迁移幂等判断，避免重复 `ADD COLUMN` 报错。
fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, InfraError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(migration_error)?;
    let mut rows = stmt.query([]).map_err(migration_error)?;
    while let Some(row) = rows.next().map_err(migration_error)? {
        let name: String = row.get(1).map_err(migration_error)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// v4：设备表新增 `custom_alias` 列，保存经自定义 ID 连接的非本账号设备（纯本地地址簿）。
/// 幂等约束：列或迁移记录已存在（部分迁移、降级回滚后重开）时跳过重复添加，
/// 只补齐索引、版本号与历史记录，保证全新库、旧版库、已迁移库三条路径都可重开。
fn migrate_v4(conn: &mut Connection) -> Result<(), InfraError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    if read_schema_version(&tx)? >= 4 {
        return Ok(());
    }
    if !table_has_column(&tx, "devices", "custom_alias")? {
        tx.execute_batch("ALTER TABLE devices ADD COLUMN custom_alias TEXT;")
            .map_err(migration_error)?;
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_devices_custom_alias
             ON devices(custom_alias) WHERE custom_alias IS NOT NULL;
         PRAGMA user_version=4;",
    )
    .map_err(migration_error)?;
    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, description, applied_at) VALUES (4, 'add devices.custom_alias for saved custom-id peers', ?1)",
        [Utc::now().to_rfc3339()],
    )
    .map_err(migration_error)?;
    tx.commit().map_err(migration_error)
}

/// v5：设备表新增 `latency_ms` 列，缓存服务端下发的设备自测心跳延迟（毫秒）
/// 供侧栏卡片展示；纯展示数据，旧库/降级打开时列缺失不影响核心字段。
fn migrate_v5(conn: &mut Connection) -> Result<(), InfraError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    if read_schema_version(&tx)? >= 5 {
        return Ok(());
    }
    if !table_has_column(&tx, "devices", "latency_ms")? {
        tx.execute_batch("ALTER TABLE devices ADD COLUMN latency_ms INTEGER;")
            .map_err(migration_error)?;
    }
    tx.execute_batch("PRAGMA user_version=5;")
        .map_err(migration_error)?;
    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, description, applied_at) VALUES (5, 'add devices.latency_ms for server-reported heartbeat latency', ?1)",
        [Utc::now().to_rfc3339()],
    )
    .map_err(migration_error)?;
    tx.commit().map_err(migration_error)
}

/// v6：设备表新增 `machine_fingerprint` 列，账号同步机器以主板指纹为主键合并
/// （endpoint 变化仍是同一台机）；「其他设备」本地记录该列为空。
fn migrate_v6(conn: &mut Connection) -> Result<(), InfraError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    if read_schema_version(&tx)? >= 6 {
        return Ok(());
    }
    if !table_has_column(&tx, "devices", "machine_fingerprint")? {
        tx.execute_batch("ALTER TABLE devices ADD COLUMN machine_fingerprint TEXT;")
            .map_err(migration_error)?;
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_devices_machine_fingerprint
             ON devices(machine_fingerprint) WHERE machine_fingerprint IS NOT NULL;
         PRAGMA user_version=6;",
    )
    .map_err(migration_error)?;
    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, description, applied_at) VALUES (6, 'add devices.machine_fingerprint as account sync key', ?1)",
        [Utc::now().to_rfc3339()],
    )
    .map_err(migration_error)?;
    tx.commit().map_err(migration_error)
}
