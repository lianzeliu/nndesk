//! 新机器同步协议契约回归：空密钥门控、填密钥立即同步、alias 回填、
//! 按指纹合并/PATCH/DELETE、登出只删 trust、设 ID 409 强抢、resolve 直连地址。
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

/// mock 机器列表模式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Empty,
    SelfWithAlias,
    SelfNoAlias,
    Peer,
}

#[derive(Default)]
struct MockState {
    requests: Vec<String>,
    bodies: Vec<String>,
    self_fingerprint: Option<String>,
    self_endpoint: Option<String>,
    mode: Option<Mode>,
    report_status: Option<&'static str>,
}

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
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback"),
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
        .expect("orchestrator"),
    );
    let manager = AccountSyncManager::new(AccountSyncInit {
        runtime_handle: tokio::runtime::Handle::current(),
        vault: Arc::clone(&vault),
        device_repo: Arc::clone(&device_repo),
        settings_store: Arc::new(TomlSettingsStore::from_layout(&layout)),
        cached_settings: Arc::new(Mutex::new(AppSettings::default())),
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
    (
        header.lines().next().unwrap_or_default().trim().to_owned(),
        String::from_utf8_lossy(&buf[header_end..]).into_owned(),
    )
}

async fn write_json(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await.expect("write resp");
}

/// 单台机器 JSON。
fn machine_json(fingerprint: &str, endpoint_id: &str, name: &str, alias: Option<&str>) -> String {
    let alias_json = alias.map_or_else(|| "null".to_owned(), |a| format!("\"{a}\""));
    format!(
        r#"{{"fingerprint":"{fingerprint}","endpoint_id":"{endpoint_id}","name":"{name}","os":"windows","alias":{alias_json},"favorite":true,"wol_mac":"AA:BB:CC:DD:EE:FF","wol_broadcast":"192.168.1.255","relay_url":"https://relay.example","direct_addrs":["192.168.1.20:5000"],"latency_ms":12,"last_seen_at":"2026-01-01T00:00:00Z","online":true}}"#
    )
}

fn parse_field(body: &str, field: &str) -> Option<String> {
    let marker = format!("\"{field}\":\"");
    let start = body.find(&marker)? + marker.len();
    let rest = &body[start..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn spawn_mock(listener: TcpListener) -> Arc<Mutex<MockState>> {
    let state = Arc::new(Mutex::new(MockState::default()));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let (line, body) = read_request(&mut stream).await;
            let (mode, report_status, self_fp, self_ep) = {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.requests.push(line.clone());
                guard.bodies.push(body.clone());
                if line.starts_with("POST /api/v1/machines/report") {
                    guard.self_fingerprint = parse_field(&body, "fingerprint");
                    guard.self_endpoint = parse_field(&body, "endpoint_id");
                }
                (
                    guard.mode.unwrap_or(Mode::Empty),
                    guard.report_status.unwrap_or("200 OK"),
                    guard.self_fingerprint.clone(),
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
                    r#"{"status":"ok","version":"1","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open"}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/trust/report")
                || line.starts_with("DELETE /api/v1/trust/")
                || line.starts_with("PATCH /api/v1/machines/")
                || line.starts_with("DELETE /api/v1/machines/")
                || line.starts_with("POST /api/v1/auth/logout")
            {
                write_json(&mut stream, "200 OK", "{}").await;
            } else if line.starts_with("POST /api/v1/machines/report") {
                if report_status.starts_with("200") {
                    let alias = match mode {
                        Mode::SelfWithAlias => Some("myid1"),
                        _ => None,
                    };
                    let machine = machine_json(
                        self_fp.as_deref().unwrap_or("fp-self"),
                        self_ep.as_deref().unwrap_or("self-ep"),
                        "Desktop-Test",
                        alias,
                    );
                    write_json(
                        &mut stream,
                        report_status,
                        &format!(r#"{{"machine":{machine}}}"#),
                    )
                    .await;
                } else {
                    write_json(
                        &mut stream,
                        report_status,
                        r#"{"error":{"code":"report_failed","message":"上报被拒"}}"#,
                    )
                    .await;
                }
            } else if line.starts_with("PUT /api/v1/machines/") && line.contains("/alias") {
                if body.contains("\"alias\":\"taken\"") && !body.contains("\"force\":true") {
                    write_json(
                        &mut stream,
                        "409 Conflict",
                        r#"{"error":{"code":"alias_conflict","message":"该 ID 已被占用"}}"#,
                    )
                    .await;
                } else {
                    let alias = parse_field(&body, "alias");
                    let machine = machine_json(
                        self_fp.as_deref().unwrap_or("fp-self"),
                        self_ep.as_deref().unwrap_or("self-ep"),
                        "Desktop-Test",
                        alias.as_deref(),
                    );
                    write_json(
                        &mut stream,
                        "200 OK",
                        &format!(r#"{{"machine":{machine}}}"#),
                    )
                    .await;
                }
            } else if line.starts_with("GET /api/v1/machines") {
                let machines = match mode {
                    Mode::Empty => String::new(),
                    Mode::SelfWithAlias => machine_json(
                        self_fp.as_deref().unwrap_or("fp-self"),
                        self_ep.as_deref().unwrap_or("self-ep"),
                        "Desktop-Test",
                        Some("myid1"),
                    ),
                    Mode::SelfNoAlias => machine_json(
                        self_fp.as_deref().unwrap_or("fp-self"),
                        self_ep.as_deref().unwrap_or("self-ep"),
                        "Desktop-Test",
                        None,
                    ),
                    Mode::Peer => {
                        machine_json("fp-peer", &"b".repeat(64), "Peer-New", Some("peer1"))
                    }
                };
                write_json(
                    &mut stream,
                    "200 OK",
                    &format!(r#"{{"machines":[{machines}],"trusted_endpoint_ids":[]}}"#),
                )
                .await;
            } else if line.starts_with("GET /api/v1/resolve/") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &format!(
                        r#"{{"alias":"peer1","endpoint_id":"{}","name":"Peer","os":"windows","relay_url":"https://relay.example","direct_addrs":["10.0.0.9:6000"],"online":true,"last_seen_at":"2026-01-01T00:00:00Z"}}"#,
                        "b".repeat(64)
                    ),
                )
                .await;
            } else {
                write_json(&mut stream, "404 Not Found", "{}").await;
            }
        }
    });
    state
}

fn count_requests(state: &Arc<Mutex<MockState>>, prefix: &str) -> usize {
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .requests
        .iter()
        .filter(|line| line.starts_with(prefix))
        .count()
}

async fn wait_until<F: Fn() -> bool>(what: &str, check: F) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if check() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待超时：{what}"));
}

/// 空密钥：登录完成但自动路径零请求且界面报错；填好立即 trust+report+list；同值不重复。
#[tokio::test]
async fn empty_key_gates_auto_paths_and_filling_key_syncs_immediately() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);

    let snapshot = mgr
        .login(&url, "tester", "secret-pass")
        .await
        .expect("login");
    assert!(snapshot.signed_in);
    assert!(
        snapshot.sync_error.is_some(),
        "空密钥同步失败必须界面报错不吞"
    );
    assert_eq!(count_requests(&state, "POST /api/v1/trust/report"), 0);
    assert_eq!(count_requests(&state, "POST /api/v1/machines/report"), 0);
    assert_eq!(count_requests(&state, "GET /api/v1/machines"), 0);

    mgr.sync_device_patch_best_effort(
        "peer-x".to_owned(),
        Some("新名字".to_owned()),
        Some(true),
        None,
        None,
    );
    mgr.sync_device_delete_best_effort("peer-x".to_owned());
    let unknown = EndpointIdentity::parse("c".repeat(64)).expect("ep");
    mgr.refresh_trust_for_incoming_peer(&unknown).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(count_requests(&state, "PATCH"), 0);
    assert_eq!(count_requests(&state, "DELETE"), 0);
    assert_eq!(count_requests(&state, "GET /api/v1/machines"), 0);

    mgr.set_server_access_key(Some("key-1"));
    wait_until("填密钥立即同步", || {
        count_requests(&state, "POST /api/v1/trust/report") >= 1
            && count_requests(&state, "POST /api/v1/machines/report") >= 1
            && count_requests(&state, "GET /api/v1/machines") >= 1
    })
    .await;
    assert_eq!(mgr.snapshot().sync_error, None);

    let reports = count_requests(&state, "POST /api/v1/machines/report");
    mgr.set_server_access_key(Some("key-1"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        count_requests(&state, "POST /api/v1/machines/report"),
        reports
    );
    mgr.shutdown().await;
}

/// report 被拒不阻断登录，但 sync_error 必须可见。
#[tokio::test]
async fn report_rejected_login_completes_with_visible_sync_error() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .report_status = Some("500 Internal Server Error");
    mgr.set_server_access_key(Some("key-1"));
    let snapshot = mgr
        .login(&url, "tester", "secret-pass")
        .await
        .expect("login");
    assert!(snapshot.signed_in);
    assert!(snapshot.sync_error.is_some());
    mgr.shutdown().await;
}

/// alias 回填：report/列表本机 alias 显示；列表暂缺保留；本机行 alias 空清除。
#[tokio::test]
async fn local_alias_backfilled_from_report_and_list() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = spawn_mock(listener);
    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(Mode::SelfWithAlias);
    mgr.set_server_access_key(Some("key-1"));
    mgr.login(&url, "tester", "secret-pass")
        .await
        .expect("login");
    assert_eq!(mgr.snapshot().local_custom_alias.as_deref(), Some("myid1"));

    // 列表为空但 report 仍回 alias（mock 按 mode）：切 Empty 后 report alias 变空，
    // 本机行暂缺时保留上一轮回填，不误清。
    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(Mode::Empty);
    mgr.sync_devices().await.expect("sync empty");
    assert_eq!(mgr.snapshot().local_custom_alias.as_deref(), Some("myid1"));

    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(Mode::SelfNoAlias);
    mgr.sync_devices().await.expect("sync no alias");
    assert_eq!(mgr.snapshot().local_custom_alias, None);
    mgr.shutdown().await;
}

/// 按指纹合并：endpoint 变化同机，备注/保存密码迁移，旧行不并存；
/// 改名 PATCH 与删除 DELETE 都按指纹寻址；登出只删 trust 不删机器。
#[tokio::test]
async fn fingerprint_merge_patch_delete_and_logout_trust_only() {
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
    old_dev.machine_fingerprint = Some("fp-peer".to_owned());
    old_dev.custom_alias = Some("peer1".to_owned());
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
    state.lock().unwrap_or_else(|p| p.into_inner()).mode = Some(Mode::Peer);
    mgr.set_server_access_key(Some("key-1"));
    mgr.login(&url, "tester", "secret-pass")
        .await
        .expect("login");

    let devices = repo.list_devices().await.expect("list");
    assert_eq!(devices.len(), 1, "同指纹旧行应合并，不并存");
    assert_eq!(devices[0].endpoint_id.as_str(), "b".repeat(64));
    assert_eq!(devices[0].machine_fingerprint.as_deref(), Some("fp-peer"));
    assert_eq!(devices[0].notes.as_deref(), Some("厂里那台"));
    assert!(devices[0].wol.is_some(), "WoL 应随列表同步");
    let cred = vault
        .load_secret(&format!("nndesk/device-credential/v1/{}", "b".repeat(64)))
        .await
        .expect("load cred");
    assert_eq!(cred.as_deref(), Some(b"saved-pass".as_slice()));

    // 改名/收藏/WoL PATCH 按指纹。
    mgr.sync_device_patch_best_effort(
        "b".repeat(64),
        Some("新名字".to_owned()),
        Some(false),
        Some(Some("11:22:33:44:55:66".to_owned())),
        Some(Some("192.168.1.255".to_owned())),
    );
    wait_until("PATCH 按指纹", || {
        count_requests(&state, "PATCH /api/v1/machines/fp-peer") >= 1
    })
    .await;

    // 删除 DELETE 按指纹真删。
    mgr.sync_device_delete_best_effort("b".repeat(64));
    wait_until("DELETE 按指纹", || {
        count_requests(&state, "DELETE /api/v1/machines/fp-peer") >= 1
    })
    .await;

    // 登出：DELETE trust 本机主控，不删本机机器行。
    mgr.logout().await.expect("logout");
    let requests = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .requests
        .clone();
    assert!(
        requests
            .iter()
            .any(|line| line.starts_with("DELETE /api/v1/trust/")),
        "登出应删 trust，实际：{requests:?}"
    );
    let self_fp = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .self_fingerprint
        .clone()
        .expect("self fp captured");
    assert!(
        !requests
            .iter()
            .any(|line| line.starts_with(&format!("DELETE /api/v1/machines/{self_fp}"))),
        "登出不得删本机机器行，实际：{requests:?}"
    );
    mgr.shutdown().await;
}

/// 设 ID：相同 ID 成功、被占 409、验证码强抢成功；resolve 带直连地址进 hint。
#[tokio::test]
async fn set_alias_conflict_force_and_resolve_direct_addrs() {
    let dir = tempdir().expect("tempdir");
    let (mgr, _vault, _repo) = build_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let _state = spawn_mock(listener);
    mgr.set_server_access_key(Some("key-1"));
    mgr.login(&url, "tester", "secret-pass")
        .await
        .expect("login");
    let host_ep = EndpointIdentity::parse("d".repeat(64)).expect("host ep");

    mgr.set_custom_alias(&url, &host_ep, "myid1")
        .await
        .expect("set alias");
    mgr.set_custom_alias(&url, &host_ep, "myid1")
        .await
        .expect("手动设相同 ID 应成功");
    let conflict = mgr.set_custom_alias(&url, &host_ep, "taken").await;
    assert!(
        matches!(conflict, Err(nndesk_ui::SetCustomAliasError::Conflict(_))),
        "被占应返回 Conflict 供 UI 弹强抢：{conflict:?}"
    );
    mgr.force_set_custom_alias(&url, &host_ep, "taken", "key-1")
        .await
        .expect("验证码强抢应成功");
    assert_eq!(mgr.snapshot().local_custom_alias.as_deref(), Some("taken"));

    let resolved = mgr.resolve_custom_id(&url, "peer1").await.expect("resolve");
    assert_eq!(resolved.direct_addrs, vec!["10.0.0.9:6000".to_owned()]);
    let hint = mgr
        .peer_address_hint(&"b".repeat(64))
        .expect("resolve 应记入 peer hint");
    assert_eq!(hint.direct_addrs, vec!["10.0.0.9:6000".to_owned()]);
    assert_eq!(hint.relay_url.as_deref(), Some("https://relay.example"));
    mgr.shutdown().await;
}
