//! 共用配置后服务 prefs 回退：根目录无 prefs 时读旧 host 目录与桌面 ui_preferences，
//! 确保覆盖安装重启服务后中继鉴权/心跳带得上访问密钥。

use nndesk_host::host_prefs::HostRuntimePrefs;

#[test]
fn falls_back_to_ui_preferences_access_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("ui_preferences.json"),
        r#"{"server_url":"http://example.test:21116","server_access_key":"k1"}"#,
    )
    .expect("write ui prefs");
    let prefs = HostRuntimePrefs::load_from_root(dir.path());
    assert_eq!(prefs.server_access_key.as_deref(), Some("k1"));
    assert_eq!(
        prefs.server_url.as_deref(),
        Some("http://example.test:21116")
    );
}

#[test]
fn falls_back_to_legacy_host_prefs_without_revision() {
    let dir = tempfile::tempdir().expect("tempdir");
    let host = dir.path().join("host");
    std::fs::create_dir_all(&host).expect("mkdir host");
    std::fs::write(
        host.join("host_runtime_prefs.json"),
        r#"{"server_url":"http://example.test:21116","server_access_key":"k2","config_revision":9}"#,
    )
    .expect("write legacy prefs");
    let prefs = HostRuntimePrefs::load_from_root(dir.path());
    assert_eq!(prefs.server_access_key.as_deref(), Some("k2"));
    assert_eq!(prefs.config_revision, 0);
}
