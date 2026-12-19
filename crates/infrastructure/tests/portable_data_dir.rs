//! 便携化数据根目录迁移回归：旧位置有配置、新位置为空时复制迁移且不覆盖已有文件。
//!
//! @author kongweiguang

use std::{fs, path::PathBuf};

use nndesk_infrastructure::DataDirLayout;

/// 构造唯一临时目录，避免并行测试互相污染。
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nndesk-portable-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn env_override_still_wins_over_portable_default() {
    let layout = DataDirLayout::resolve_with_inputs(
        Some("D:/portable-config"),
        Some(PathBuf::from("C:/Users/test")),
        false,
    )
    .expect("resolve env override");
    assert_eq!(layout.root(), PathBuf::from("D:/portable-config").as_path());
}

#[test]
fn legacy_home_layout_unchanged_for_fallback() {
    let home = PathBuf::from("C:/Users/test");
    let release = DataDirLayout::resolve_with_inputs(None, Some(home.clone()), false)
        .expect("resolve legacy release");
    assert_eq!(release.root(), home.join(".nndesk").as_path());
    let service = DataDirLayout::resolve_windows_service_with_inputs(None, Some("C:/ProgramData"))
        .expect("resolve legacy service");
    assert_eq!(
        service.root(),
        PathBuf::from("C:/ProgramData/nnDesk/host").as_path()
    );
}

#[test]
fn migrates_legacy_config_into_empty_portable_root() {
    let base = temp_dir("migrate");
    let legacy = base.join("home/.nndesk");
    fs::create_dir_all(legacy.join("host")).expect("legacy dirs");
    fs::write(legacy.join("settings.toml"), "legacy-settings").expect("write settings");
    fs::write(legacy.join("vault.toml"), "legacy-vault").expect("write vault");
    fs::write(legacy.join("host/identity"), "host-seed").expect("write host file");
    let portable = base.join("exe/.nndesk");

    let layout = DataDirLayout::adopt_portable_root_for_test(portable.clone(), &legacy);
    assert_eq!(layout.root(), portable.as_path());
    assert_eq!(
        fs::read_to_string(portable.join("settings.toml")).expect("migrated settings"),
        "legacy-settings"
    );
    assert_eq!(
        fs::read_to_string(portable.join("host/identity")).expect("migrated host file"),
        "host-seed"
    );
    // 旧数据保留不删。
    assert!(legacy.join("vault.toml").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn non_empty_portable_root_is_not_overwritten() {
    let base = temp_dir("keep");
    let legacy = base.join("home/.nndesk");
    fs::create_dir_all(&legacy).expect("legacy dir");
    fs::write(legacy.join("settings.toml"), "legacy").expect("write legacy");
    let portable = base.join("exe/.nndesk");
    fs::create_dir_all(&portable).expect("portable dir");
    fs::write(portable.join("settings.toml"), "portable").expect("write portable");

    let layout = DataDirLayout::adopt_portable_root_for_test(portable.clone(), &legacy);
    assert_eq!(layout.root(), portable.as_path());
    assert_eq!(
        fs::read_to_string(portable.join("settings.toml")).expect("kept settings"),
        "portable"
    );
    let _ = fs::remove_dir_all(&base);
}
