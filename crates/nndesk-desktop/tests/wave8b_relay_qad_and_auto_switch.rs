//! Wave 8B 自建中继 QAD 端口/证书固定与登录不自动切中继回归测试：
//! 1. `ServerHealthResponse` 解析 `relay_quic_port`/`relay_quic_cert_pem`（含向后兼容缺省字段）与 PEM 转 DER；
//! 2. `test_server_connection` 缓存 `CustomRelayHint` 并回填 `ServerProbeResult::{relay_url, relay_quic_port}`；
//! 3. 登录返回自建 `relay_url` 时绝不自动切换/持久化中继（严格按用户配置走，通告只作
//!    QAD/STUN 提示匹配），且 `DesktopUiBridge::apply_custom_relay` 持久化递增 revision。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use nndesk_application::ports::{storage::SettingsStore, transport::RelayPolicy};
use nndesk_desktop::{
    runtime::DesktopRuntime,
    server_client::{ServerHealthResponse, parse_pem_certs_to_der},
};
use nndesk_infrastructure::DataDirLayout;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

/// 合法 PEM 块测试样例（Base64 编码的 4 字节 DER 载荷 `[0x30, 0x82, 0x01, 0x0a]`，用于确定性验证 PEM->DER 解码）。
const SAMPLE_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIBCg==\n-----END CERTIFICATE-----\n";
const ADVERTISED_RELAY_URL: &str = "https://relay.example.internal";

#[derive(Default)]
struct RelayMockState {
    users: HashMap<String, String>,
    tokens: HashMap<String, String>,
}

/// 启动带 `relay_url` / `relay_quic_port` / `relay_quic_cert_pem` 的环回模拟自建服。
async fn spawn_relay_mock_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind relay mock server");
    let addr = listener.local_addr().expect("mock local addr");
    let state = Arc::new(Mutex::new(RelayMockState::default()));

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                serve_conn(stream, st).await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

async fn serve_conn(mut stream: TcpStream, state: Arc<Mutex<RelayMockState>>) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_str.lines();
    let req_line = lines.next().unwrap_or_default();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();

    let mut content_len = 0usize;
    let mut bearer: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            } else if key == "authorization"
                && let Some(tok) = val.strip_prefix("Bearer ")
            {
                bearer = Some(tok.trim().to_owned());
            }
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body: Value =
        serde_json::from_slice(&buf[body_start..(body_start + content_len).min(buf.len())])
            .unwrap_or(Value::Null);

    let (status, resp) = route_req(&method, &path, bearer.as_deref(), &body, &state);
    let payload = serde_json::to_vec(&resp).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.shutdown().await;
}

fn route_req(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
    state: &Arc<Mutex<RelayMockState>>,
) -> (&'static str, Value) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match (method, path) {
        ("GET", "/api/v1/health") => (
            "200 OK",
            json!({
                "status": "ok",
                "version": "0.2.0-test",
                "relay_url": ADVERTISED_RELAY_URL,
                "embedded_relay_enabled": true,
                "registration_mode": "open",
                "relay_quic_port": 7842,
                "relay_quic_cert_pem": SAMPLE_CERT_PEM
            }),
        ),
        ("POST", "/api/v1/auth/register") => {
            let username = body["username"].as_str().unwrap_or_default().to_owned();
            let password = body["password"].as_str().unwrap_or_default().to_owned();
            guard.users.insert(username.clone(), password);
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.clone());
            (
                "201 Created",
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": "u-8b", "username": username }
                }),
            )
        }
        ("POST", "/api/v1/auth/login") => {
            let username = body["username"].as_str().unwrap_or_default();
            let password = body["password"].as_str().unwrap_or_default();
            if guard.users.get(username).map(String::as_str) != Some(password) {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "凭据无效" } }),
                );
            }
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.to_owned());
            (
                "200 OK",
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": "u-8b", "username": username }
                }),
            )
        }
        ("POST", "/api/v1/auth/logout") => {
            if let Some(tok) = bearer {
                guard.tokens.remove(tok);
            }
            ("200 OK", json!({ "ok": true }))
        }
        ("POST", "/api/v1/machines/report") => (
            "200 OK",
            json!({"machine": {
                "fingerprint": body["fingerprint"].as_str().unwrap_or_default(),
                "endpoint_id": body["endpoint_id"].as_str().unwrap_or_default(),
                "name": body["name"].as_str().unwrap_or("Host"),
                "os": body["os"].as_str().unwrap_or("windows"),
                "favorite": false,
                "wol_mac": null,
                "wol_broadcast": null,
                "relay_url": ADVERTISED_RELAY_URL,
                "direct_addrs": body["direct_addrs"],
                "last_seen_at": "2026-12-02T00:00:00Z",
                "online": true
            }}),
        ),
        ("POST", "/api/v1/trust/report") => ("200 OK", json!({ "ok": true })),
        ("GET", "/api/v1/machines") => (
            "200 OK",
            json!({ "machines": [], "trusted_endpoint_ids": [] }),
        ),
        _ => (
            "404 Not Found",
            json!({ "error": { "code": "not_found", "message": "未找到" } }),
        ),
    }
}

#[test]
fn server_health_parses_quic_port_and_pem_to_der() {
    let raw_full = json!({
        "status": "ok",
        "version": "0.2.0",
        "relay_url": ADVERTISED_RELAY_URL,
        "embedded_relay_enabled": true,
        "registration_mode": "open",
        "relay_quic_port": 7842,
        "relay_quic_cert_pem": SAMPLE_CERT_PEM
    });
    let parsed: ServerHealthResponse =
        serde_json::from_value(raw_full).expect("parse health with qad fields");
    assert_eq!(parsed.relay_url.as_deref(), Some(ADVERTISED_RELAY_URL));
    assert_eq!(parsed.relay_quic_port, Some(7842));
    let ders = parse_pem_certs_to_der(parsed.relay_quic_cert_pem.as_deref());
    assert_eq!(ders, vec![vec![0x30, 0x82, 0x01, 0x0A]]);

    // 旧版服务端缺少可选 QAD 字段时必须向后兼容默认 None，非法 PEM 不得 panic
    let raw_legacy = json!({
        "status": "ok",
        "version": "0.1.0",
        "relay_url": null,
        "embedded_relay_enabled": false,
        "registration_mode": "open"
    });
    let legacy: ServerHealthResponse =
        serde_json::from_value(raw_legacy).expect("parse legacy health");
    assert_eq!(legacy.relay_quic_port, None);
    assert_eq!(legacy.relay_quic_cert_pem, None);
    assert!(parse_pem_certs_to_der(None).is_empty());
    assert!(parse_pem_certs_to_der(Some("not-a-pem")).is_empty());
}

#[test]
fn login_never_switches_relay_to_advertised_and_apply_custom_relay_persists() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let (server_url, server_task) = tokio_rt.block_on(spawn_relay_mock_server());

    let dir = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop_rt = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout,
            true,
        ))
        .expect("start desktop runtime");
    let bridge = desktop_rt.ui_bridge();
    desktop_rt
        .account_sync
        .set_server_access_key(Some("test-access-key"));

    // 1. 初始默认为 默认自建服务器；探测健康接口回填 relay_url / relay_quic_port 并缓存 QAD 证书提示
    assert_eq!(bridge.settings().relay_policy, RelayPolicy::default());
    let probe = bridge
        .test_server_connection(&server_url)
        .expect("probe server");
    assert_eq!(probe.relay_url.as_deref(), Some(ADVERTISED_RELAY_URL));
    assert_eq!(probe.relay_quic_port, Some(7842));
    let hint = desktop_rt
        .account_sync
        .custom_relay_hint_for(&[ADVERTISED_RELAY_URL.to_owned()]);
    assert_eq!(
        hint.qad_state(ADVERTISED_RELAY_URL),
        nndesk_transport::QadState::Configured {
            host: ADVERTISED_RELAY_URL.to_owned(),
            port: 7842,
        }
    );
    assert_eq!(
        hint.extra_root_certs_der,
        vec![vec![0x30, 0x82, 0x01, 0x0A]]
    );

    // 2. 注册并登录：服务器通告了别的 relay，也不得自动切换/持久化中继
    let snap = bridge
        .register_account(&server_url, "bob", "secret-pass-8b")
        .expect("register account");
    assert!(snap.signed_in);
    assert_eq!(
        snap.advertised_relay_url.as_deref(),
        Some(ADVERTISED_RELAY_URL)
    );
    assert_eq!(snap.relay_quic_port, Some(7842));

    let expected_custom = RelayPolicy::Custom(vec![ADVERTISED_RELAY_URL.to_owned()]);
    assert_eq!(
        bridge.settings().relay_policy,
        RelayPolicy::default(),
        "登录后中继必须保持用户配置（默认自建服务器），不得按通告自动切换"
    );
    let persisted = tokio_rt
        .block_on(desktop_rt.settings_store.load())
        .expect("reload settings");
    assert_eq!(persisted.relay_policy, RelayPolicy::default());
    assert_eq!(persisted.revision, 0, "登录不得偷偷推进设置修订号");
    // 测试以 loopback_only 启动，端点按隔离设计固定 Disabled（不接触公网中继），
    // 与用户配置的中继策略无关；生产路径端点按 settings.relay_policy 构建。
    // 登录未改中继已由上面的缓存/磁盘断言覆盖。
    assert_eq!(desktop_rt.endpoint.relay_policy(), RelayPolicy::Disabled);

    // 3. 用户改成自己的中继后再次登录，同样不得被通告覆盖
    let mut user_draft = persisted.clone();
    let user_relay = RelayPolicy::Custom(vec!["https://my-relay.example.com".to_owned()]);
    user_draft.relay_policy = user_relay.clone();
    let saved_user = bridge
        .save_settings(user_draft, persisted.revision)
        .expect("save user relay policy");
    assert_eq!(saved_user.relay_policy, user_relay);
    bridge.logout_account().expect("logout");
    bridge
        .login_account(&server_url, "bob", "secret-pass-8b")
        .expect("re-login");
    assert_eq!(
        bridge.settings().relay_policy,
        user_relay,
        "再次登录不得按服务器通告覆盖用户中继"
    );

    // 4. 一键 apply_custom_relay 必须校验合法性、递增 revision 并持久化生效
    assert!(bridge.apply_custom_relay("not-a-url").is_err());
    let applied = bridge
        .apply_custom_relay("https://relay.example.internal/")
        .expect("apply_custom_relay succeeds");
    assert_eq!(applied.revision, saved_user.revision + 1);
    assert_eq!(applied.relay_policy, expected_custom);
    assert_eq!(bridge.settings().relay_policy, expected_custom);
    assert_eq!(desktop_rt.endpoint.relay_policy(), expected_custom);
    let disk_after_apply = tokio_rt
        .block_on(desktop_rt.settings_store.load())
        .expect("reload after apply");
    assert_eq!(disk_after_apply.revision, applied.revision);
    assert_eq!(disk_after_apply.relay_policy, expected_custom);

    tokio_rt
        .block_on(
            desktop_rt.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
                std::time::Duration::from_secs(5),
            )),
        )
        .expect("shutdown desktop runtime");
    server_task.abort();
}
