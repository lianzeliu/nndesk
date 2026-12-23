//! 桌面同步审计 6/7/23/25 回归：登录注册失败不阻断、host 行暂缺不误清本机 ID、
//! 别名接管合并旧行、空密钥自动路径统一门控与填密钥触发同步。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    DefaultHostAuthVerifier, HostSessionConfig, HostSessionOrchestrator,
    ports::storage::{AppSettings, DeviceRepository, SecretVault},
};
use nndesk_desktop::account_sync::{AccountSyncInit, AccountSyncManager};
use nndesk_domain::{AccessPolicy, Device, DeviceOs, EndpointIdentity};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, SqliteDeviceRepository,
    TomlSettingsStore,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// mock 服务端设备列表模式（测试中途切换，模拟 host 行暂缺/alias 清除/别名接管）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum DevicesMode {
    Empty,
    SelfWithAlias,
    SelfNoAlias,
    PeerTakeover,
}

/// mock 服务端共享状态：请求行记录、注册捕获的本机 endpoint、列表模式、注册状态码。
#[derive(Default)]
struct MockState {
    requests: Vec<String>,
    self_endpoint: Option<String>,
    mode: Option<DevicesMode>,
    register_status: Option<&'static str>,
}

/// 构造测试管理器，并保留 vault/device_repo 句柄供断言本地合并结果。
async fn build_manager(
    dir: &std::path::Path,
) -> (
    Arc<AccountSyncManager>,
    Arc<EncryptedSecretVault>,
    Arc<SqliteDeviceRepository>,
) {
    let layout = DataDirLayout::from_root(dir.to_path_buf()).expect("layout");
    let vault = Arc::new(EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    ));
    let device_repo =
        Arc::new(SqliteDeviceRepository::open(layout.devices_db_path()).expect("device repo"));
    let settings_store = Arc::new(TomlSettingsStore::from_layout(&layout));
    let cached_settings = Arc::new(Mutex::new(AppSettings::default()));
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback endpoint"),
    );
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "Desktop-Test".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: Default::default(),
                displays: Vec::new(),
                default_profile: nndesk_domain::StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create HostSessionOrchestrator"),
    );
    let manager = AccountSyncManager::new(AccountSyncInit {
        runtime_handle: tokio::runtime::Handle::current(),
        vault: Arc::clone(&vault),
        device_repo: Arc::clone(&device_repo),
        settings_store,
        cached_settings,
        endpoint,
        host_orchestrator: orchestrator,
        initial_policy: AccessPolicy::default(),
        allow_same_account: true,
        device_name: "Desktop-Test".to_owned(),
        service_host: None,
    })
    .expect("manager");
    (manager, vault, device_repo)
}

/// 读取完整 HTTP 请求（头+Content-Length 体），返回请求行与体文本。
async fn read_request(stream: &mut TcpStream) -> (String, String) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.expect("read req");
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let header = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = header
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut chunk).await.expect("read body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let line = header.lines().next().unwrap_or_default().trim().to_owned();
    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();
    (line, body)
}

/// 写出标准 JSON HTTP 响应。
async fn write_json(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await.expect("write resp");
}

/// 单台设备视图 JSON（alias 可空）。
fn device_json(endpoint_id: &str, name: &str, alias: Option<&str>, favorite: bool) -> String {
    let alias_json = alias.map_or_else(|| "null".to_owned(), |a| format!("\"{a}\""));
    format!(
        r#"{{"endpoint_id":"{endpoint_id}","name":"{name}","alias":{alias_json},"os":"windows","role":"host","favorite":{favorite},"wol_mac":null,"wol_broadcast":null,"relay_url":null,"direct_addrs":[],"last_seen_at":"2026-01-01T00:00:00Z","online":true}}"#
    )
}

/// 从注册请求体粗解析 endpoint_id（避免为测试引入 JSON 依赖）。
fn parse_endpoint_id(body: &str) -> Option<String> {
    let marker = "\"endpoint_id\":\"";
    let start = body.find(marker)? + marker.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// 启动可编程 mock 账号服务，返回监听地址与共享状态。
fn spawn_mock(listener: TcpListener) -> Arc<Mutex<MockState>> {
    let state = Arc::new(Mutex::new(MockState::default()));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let (line, body) = read_request(&mut stream).await;
            let (mode, register_status, self_endpoint) = {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.requests.push(line.clone());
                if line.starts_with("POST /api/v1/devices") {
                    guard.self_endpoint = parse_endpoint_id(&body);
                }
                (
                    guard.mode.unwrap_or(DevicesMode::Empty),
                    guard.register_status.unwrap_or("200 OK"),
                    guard.self_endpoint.clone(),
                )
            };
            if line.starts_with("POST /api/v1/auth/login") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"token":"tok-test","expires_at":"2099-01-01T00:00:00Z","user":{"id":"u1","username":"tester"}}"#,
                )
                .await;
            } else if line.starts_with("GET /api/v1/health") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"status":"ok","version":"0.1.29","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open"}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/devices") {
                if register_status.starts_with("200") {
                    write_json(
                        &mut stream,
                        register_status,
                        &device_json("register-http", "Desktop-Test", None, false),
                    )
                    .await;
                } else {
                    write_json(
                        &mut stream,
                        register_status,
                        r#"{"error":{"code":"register_failed","message":"注册被拒"}}"#,
                    )
                    .await;
                }
            } else if line.starts_with("GET /api/v1/devices") {
                let devices = match mode {
                    DevicesMode::Empty => String::new(),
                    DevicesMode::SelfWithAlias => device_json(
                        self_endpoint.as_deref().unwrap_or("self-missing"),
                        "Desktop-Test",
                        Some("myid1"),
                        false,
                    ),
                    DevicesMode::SelfNoAlias => device_json(
                        self_endpoint.as_deref().unwrap_or("self-missing"),
                        "Desktop-Test",
                        None,
                        false,
                    ),
                    DevicesMode::PeerTakeover => {
                        device_json(&"b".repeat(64), "Peer-New", Some("peer1"), false)
                    }
                };
                write_json(
                    &mut stream,
                    "200 OK",
                    &format!(r#"{{"devices":[{devices}],"controller_endpoint_ids":[]}}"#),
                )
                .await;
            } else {
                write_json(&mut stream, "200 OK", "{}").await;
            }
        }
    });
    state
}

/// 统计已记录请求中以指定前缀开头的条数。
fn count_requests(state: &Arc<Mutex<MockState>>, prefix: &str) -> usize {
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .requests
        .iter()
        .filter(|line| line.starts_with(prefix))
        .count()
}

/// 审计 6+25：没填密钥登录不被注册失败阻断、自动回写不发请求；
/// 事后填好密钥立即触发注册同步，同值重复保存不重复触发。
#[tokio::test]
async fn login_without_key_completes_and_filling_key_triggers_sync() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);

    let snapshot = mgr
        .login(&url, "tester", "secret-pass")
        .await
        .expect("没填密钥登录也应完成，不被注册门控阻断");
    assert!(snapshot.signed_in);
    assert_eq!(count_requests(&state, "POST /api/v1/devices"), 0);
    assert_eq!(count_requests(&state, "GET /api/v1/devices"), 0);

    // 空密钥自动路径：改名/收藏回写、删除回写、入站预检都不发请求。
    mgr.sync_device_patch_best_effort("peer-x".to_owned(), Some("新名字".to_owned()), Some(true));
    mgr.sync_device_delete_best_effort("peer-x".to_owned());
    let unknown = EndpointIdentity::parse("c".repeat(64)).expect("ep");
    mgr.refresh_trust_for_incoming_peer(&unknown).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(count_requests(&state, "PATCH"), 0);
    assert_eq!(count_requests(&state, "DELETE"), 0);
    assert_eq!(count_requests(&state, "GET /api/v1/devices"), 0);

    // 空→非空：立即触发注册+拉列表。
    mgr.set_server_access_key(Some("key-1"));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if count_requests(&state, "POST /api/v1/devices") >= 1
                && count_requests(&state, "GET /api/v1/devices") >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("填好密钥应立即触发同步");

    // 同值重复保存不重复触发。
    let registers = count_requests(&state, "POST /api/v1/devices");
    mgr.set_server_access_key(Some("key-1"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(count_requests(&state, "POST /api/v1/devices"), registers);

    // 服务端项 2：用户 UI 删除设备带 ?purge=true 真删；登出清理保持缺省降级。
    mgr.sync_device_delete_best_effort("peer-x".to_owned());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if count_requests(&state, "DELETE /api/v1/devices/peer-x?purge=true") >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("UI 删除应带 purge=true");
    mgr.logout().await.expect("logout");
    let requests = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .requests
        .clone();
    assert!(
        requests.iter().any(|line| {
            line.starts_with("DELETE /api/v1/devices/")
                && !line.contains("peer-x")
                && !line.contains("purge")
        }),
        "登出清理应保持缺省 DELETE（降级无主行），实际请求：{requests:?}"
    );
}

/// 审计 6：已填密钥但注册被服务端拒绝时，登录仍完成（心跳周期重试），不留僵尸态。
#[tokio::test]
async fn login_register_rejected_still_completes() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_status = Some("500 Internal Server Error");
    mgr.set_server_access_key(Some("key-1"));

    let snapshot = mgr
        .login(&url, "tester", "secret-pass")
        .await
        .expect("注册失败不得阻断登录完成");
    assert!(snapshot.signed_in);
    assert!(count_requests(&state, "POST /api/v1/devices") >= 1);
}

/// 审计 7：host 行暂缺保留本机 ID 回填；host 行存在且 alias 空才清除。
#[tokio::test]
async fn missing_host_row_retains_local_alias_until_row_present_without_alias() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);
    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(DevicesMode::SelfWithAlias);
    mgr.set_server_access_key(Some("key-1"));
    mgr.login(&url, "tester", "secret-pass")
        .await
        .expect("login");
    assert_eq!(mgr.snapshot().local_custom_alias.as_deref(), Some("myid1"));

    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(DevicesMode::Empty);
    mgr.sync_devices().await.expect("sync empty");
    assert_eq!(
        mgr.snapshot().local_custom_alias.as_deref(),
        Some("myid1"),
        "host 行暂缺不得误清本机 ID"
    );

    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(DevicesMode::SelfNoAlias);
    mgr.sync_devices().await.expect("sync no alias");
    assert_eq!(
        mgr.snapshot().local_custom_alias,
        None,
        "host 行存在且 alias 空应认定 ID 已清除"
    );
}

/// 审计 23：别名接管新 endpoint 时收藏/备注/保存密码迁移，旧行删除不并存。
#[tokio::test]
async fn alias_takeover_merges_old_row_and_credential() {
    let dir = tempdir().expect("tempdir");
    let (mgr, vault, repo) = build_manager(dir.path()).await;
    let old_ep = EndpointIdentity::parse("a".repeat(64)).expect("old ep");
    let mut old_dev = Device::new(
        "Peer-Old",
        old_ep.clone(),
        DeviceOs::Windows,
        chrono::Utc::now(),
    )
    .expect("old device");
    old_dev.custom_alias = Some("peer1".to_owned());
    old_dev.favorite = true;
    old_dev.notes = Some("厂里那台".to_owned());
    repo.save_device(&old_dev).await.expect("seed old");
    vault
        .store_secret(
            &format!("nndesk/device-credential/v1/{}", old_ep.as_str()),
            b"saved-pass",
        )
        .await
        .expect("seed credential");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);
    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(DevicesMode::PeerTakeover);
    mgr.set_server_access_key(Some("key-1"));
    mgr.login(&url, "tester", "secret-pass")
        .await
        .expect("login");

    let devices = repo.list_devices().await.expect("list");
    assert_eq!(devices.len(), 1, "旧行应被合并删除，不与新行并存");
    let merged = &devices[0];
    assert_eq!(merged.endpoint_id.as_str(), "b".repeat(64));
    assert_eq!(merged.custom_alias.as_deref(), Some("peer1"));
    assert!(merged.favorite, "收藏应从旧行迁移");
    assert_eq!(merged.notes.as_deref(), Some("厂里那台"), "备注应迁移");
    let new_cred = vault
        .load_secret(&format!("nndesk/device-credential/v1/{}", "b".repeat(64)))
        .await
        .expect("load new cred");
    assert_eq!(new_cred.as_deref(), Some(b"saved-pass".as_slice()));
    let old_cred = vault
        .load_secret(&format!("nndesk/device-credential/v1/{}", old_ep.as_str()))
        .await
        .expect("load old cred");
    assert_eq!(old_cred, None, "旧密码键应迁走不留孤儿");
}
