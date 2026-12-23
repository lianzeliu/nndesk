//! TOML 设置存储集成测试：验证乐观 `revision` 并发门禁、原子替换、损坏与未来版本保护及目录解析规则。
//!
//! @author kongweiguang

use std::{error::Error, fs, path::PathBuf};

use chrono::{SubsecRound, Utc};
use nndesk_application::{
    AppError,
    ports::{
        storage::{AppSettings, SettingsStore, ThemePreference},
        transport::RelayPolicy,
    },
};
use nndesk_domain::{AccessMode, EndpointIdentity, PinRotationPolicy, StreamProfile, TrustRecord};
use nndesk_infrastructure::{
    DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME, SettingsRecoveryState,
    TomlSettingsStore, supported_settings_schema_version,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

/// 验证首次加载返回默认值、保存按 `revision` 递增且所有 DTO 字段无损往返。
#[tokio::test]
async fn settings_roundtrip_and_revision_increment() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;

    assert_eq!(
        store.inspect_recovery_state().await?,
        SettingsRecoveryState::NotInitialized
    );

    let initial = store.load().await?;
    assert_eq!(initial, AppSettings::default());
    assert_eq!(initial.revision, 0);

    let mut updated = initial.clone();
    updated.theme = ThemePreference::Dark;
    updated.device_name = "Studio-PC".to_owned();
    updated.relay_policy = RelayPolicy::Custom(vec!["https://relay.example.internal".to_owned()]);
    updated.default_profile = StreamProfile::office_true_color();
    updated.launch_on_startup = true;
    updated.access_policy.allow_unattended = true;
    updated.access_policy.pin_rotation = PinRotationPolicy::EveryMinutes(15);
    updated.access_policy.upsert_trust(TrustRecord {
        peer_endpoint: EndpointIdentity::parse("trusted-peer-001122")?,
        display_name: "MacBook Pro".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now().trunc_subsecs(3),
        expires_at: None,
        revoked: false,
    });

    let saved = store
        .save_merged(
            &nndesk_application::ports::storage::AppSettings::default(),
            &updated,
        )
        .await?;
    assert_eq!(saved.revision, 1);

    let reloaded = store.load().await?;
    assert_eq!(reloaded, saved);
    assert_eq!(
        store.inspect_recovery_state().await?,
        SettingsRecoveryState::Healthy { revision: 1 }
    );

    // 确认原子写入后目录内未残留临时文件。
    let leftovers: Vec<_> = fs::read_dir(dir.path())?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
    Ok(())
}

/// 验证两进程共用配置时合并保存：磁盘已被另一进程推进，旧基线草稿只盖自己改过的字段，
/// 不报版本冲突、不覆盖对方字段。
#[tokio::test]
async fn settings_merge_save_preserves_other_writer_fields() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;

    let base = store.load().await?;
    let mut first = base.clone();
    first.device_name = "Revision-1-Host".to_owned();
    let v1 = store.save_merged(&base, &first).await?;
    assert_eq!(v1.revision, 1);

    // 另一进程改主题推进磁盘；本进程仍拿旧基线改设备名。
    let mut other = v1.clone();
    other.theme = nndesk_application::ports::storage::ThemePreference::Dark;
    let v2 = store.save_merged(&v1, &other).await?;
    assert_eq!(v2.revision, 2);

    let mut stale_writer = base.clone();
    stale_writer.device_name = "Merged-Host".to_owned();
    let merged = store.save_merged(&base, &stale_writer).await?;
    assert_eq!(merged.revision, 3);
    assert_eq!(merged.device_name, "Merged-Host");
    assert_eq!(
        merged.theme,
        nndesk_application::ports::storage::ThemePreference::Dark,
        "对方改过的主题不得被旧基线草稿覆盖"
    );

    // 无实际变更的合并保存不写盘、不递增内部序号。
    let noop = store.save_merged(&merged, &merged).await?;
    assert_eq!(noop.revision, 3);
    Ok(())
}

/// 验证损坏的 `settings.toml` 进入只读恢复态且读写均绝不覆盖用户原文件。
#[tokio::test]
async fn settings_corrupt_file_enters_recovery_and_preserves_original() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;
    let broken_content = "schema_version = 1\n[broken_toml ===\n";
    fs::write(store.settings_path(), broken_content)?;

    let recovery = store.inspect_recovery_state().await?;
    assert!(matches!(
        recovery,
        SettingsRecoveryState::Corrupt {
            original_preserved: true,
            ..
        }
    ));

    assert!(store.load().await.is_err());
    assert!(
        store
            .save_merged(&AppSettings::default(), &AppSettings::default())
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(store.settings_path())?, broken_content);
    Ok(())
}

/// 验证未知未来 `schema_version` 被明确识别为不支持的未来版本，拒绝覆盖原配置文件。
#[tokio::test]
async fn settings_future_schema_version_fails_closed_without_overwrite() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;
    let future_toml = "schema_version = 99\nrevision = 42\nfuture_only_field = \"keep-me\"\n";
    fs::write(store.settings_path(), future_toml)?;

    let recovery = store.inspect_recovery_state().await?;
    assert_eq!(
        recovery,
        SettingsRecoveryState::UnsupportedFutureVersion {
            path: store.settings_path().to_path_buf(),
            found_version: 99,
            supported_version: supported_settings_schema_version(),
            original_preserved: true,
        }
    );

    let load_err = store
        .load()
        .await
        .err()
        .ok_or("未来 schema 版本加载必须报错")?;
    assert!(load_err.to_string().contains("v99"));

    assert!(
        store
            .save_merged(&AppSettings::default(), &AppSettings::default())
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(store.settings_path())?, future_toml);
    Ok(())
}

/// 验证 `NNDESK_CONFIG_ROOT` 覆写优先于正式 `~/.nndesk` 与开发 `~/.nndesk-dev` 默认目录解析。
#[test]
fn data_dir_layout_resolves_env_override_and_build_defaults() -> TestResult {
    let home = PathBuf::from("C:/Users/tester");
    let custom = DataDirLayout::resolve_with_inputs(
        Some("C:/isolated/nndesk-test"),
        Some(home.clone()),
        true,
    )?;
    assert_eq!(
        custom.root(),
        PathBuf::from("C:/isolated/nndesk-test").as_path()
    );

    let dev = DataDirLayout::resolve_with_inputs(None, Some(home.clone()), true)?;
    assert_eq!(dev.root(), home.join(DEV_DATA_DIR_NAME).as_path());

    let release = DataDirLayout::resolve_with_inputs(Some("   "), Some(home.clone()), false)?;
    assert_eq!(release.root(), home.join(RELEASE_DATA_DIR_NAME).as_path());
    Ok(())
}

/// 验证旧配置的「仅直连」`disabled` 中继读入时迁移为默认自建服务器，且不再写回。
#[tokio::test]
async fn legacy_disabled_relay_migrates_to_default_server() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;
    let saved = store
        .save_merged(&AppSettings::default(), &AppSettings::default())
        .await?;
    assert_eq!(saved.relay_policy, RelayPolicy::default());

    // 把落盘的 custom 中继改写成旧版「仅直连」形态，模拟旧配置升级。
    let settings_path = dir.path().join("settings.toml");
    let raw = fs::read_to_string(&settings_path)?;
    let legacy = raw
        .replace("mode = \"custom\"", "mode = \"disabled\"")
        .lines()
        .filter(|line| !line.trim_start().starts_with("urls ="))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        legacy.contains("mode = \"disabled\""),
        "改写旧配置失败：{raw}"
    );
    fs::write(&settings_path, legacy)?;

    let migrated = store.load().await?;
    assert_eq!(
        migrated.relay_policy,
        RelayPolicy::default(),
        "旧「仅直连」配置必须迁移为默认自建服务器中继"
    );

    // 再次落盘后不得写回 disabled。
    let resaved = store
        .save_merged(
            &nndesk_application::ports::storage::AppSettings::default(),
            &migrated,
        )
        .await?;
    assert_eq!(resaved.relay_policy, RelayPolicy::default());
    let raw_after = fs::read_to_string(&settings_path)?;
    assert!(!raw_after.contains("mode = \"disabled\""));
    Ok(())
}
