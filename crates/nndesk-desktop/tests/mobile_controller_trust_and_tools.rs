//! 桌面被控端同账号移动端 `controller_endpoint_ids` 免密信任闭环、设备簿零污染隔离、
//! 退出 `DELETE` 吊销及免视频轻量工具通道回归测试夹具入口。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService,
    HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent, ShutdownDeadline,
    ViewerConnectRequest,
    ports::{
        media::{CaptureOutcome, DisplayInfo, InputInjector, ScreenCapturer},
        storage::DeviceRepository,
        system::{HostPlatformCapabilities, HostPowerControlPort},
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    port_forward_runtime::PortForwardRuntime,
    runtime::DesktopRuntime,
    server_client::{
        ServerDeviceView, ServerDevicesListResponse, ServerMeResponse, is_controller_device_view,
    },
    shared_peer::{SharedPeerTransport, current_device_os},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, PortForwardDirection, PortMappingRule, PortProtocol,
    PrivacyScreenMode, StreamProfile, VideoCodecKind,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

struct IdleCapturer;

impl ScreenCapturer for IdleCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![test_display_info()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        Ok(CaptureOutcome::Unchanged)
    }
}

struct IdleInjector;

impl InputInjector for IdleInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

fn test_display_info() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: "Primary".to_owned(),
        model_name: None,
        width: 1280,
        height: 720,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

fn test_h264_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

#[derive(Clone, Debug)]
struct MockStoredDevice {
    view: Value,
    role: String,
}

#[derive(Default)]
struct MobileAwareMockServer {
    users: HashMap<String, String>,
    tokens: HashMap<String, String>,
    devices: HashMap<String, MockStoredDevice>,
}

/// 启动严格模拟 `nndesk-server` v2（`role = host | controller` 与 `controller_endpoint_ids`）的环回 HTTP 服务。
async fn spawn_v2_mock_server() -> (
    String,
    Arc<Mutex<MobileAwareMockServer>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind v2 mock server");
    let addr = listener.local_addr().expect("local addr");
    let state = Arc::new(Mutex::new(MobileAwareMockServer::default()));
    let state_loop = Arc::clone(&state);

    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let st = Arc::clone(&state_loop);
            tokio::spawn(async move {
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
                let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or_default();
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_owned();
                let path = parts.next().unwrap_or_default().to_owned();

                let mut content_len = 0usize;
                let mut bearer: Option<String> = None;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.trim().eq_ignore_ascii_case("authorization")
                            && let Some(tok) = v.trim().strip_prefix("Bearer ")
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
                let body: Value = serde_json::from_slice(
                    &buf[body_start..(body_start + content_len).min(buf.len())],
                )
                .unwrap_or(Value::Null);

                let (status, resp) = route_v2_api(&method, &path, bearer.as_deref(), &body, &st);
                let payload = serde_json::to_vec(&resp).unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&payload).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), state, task)
}

fn route_v2_api(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
    state: &Arc<Mutex<MobileAwareMockServer>>,
) -> (&'static str, Value) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match (method, path) {
        ("GET", "/api/v1/health") => (
            "200 OK",
            json!({
                "status": "ok",
                "version": "0.2.0-test",
                "relay_url": null,
                "embedded_relay_enabled": false,
                "registration_mode": "open"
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
                    "user": { "id": "u-1", "username": username }
                }),
            )
        }
        ("GET", "/api/v1/auth/me") => {
            let Some(user) = bearer.and_then(|t| guard.tokens.get(t)).cloned() else {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            };
            let host_count = guard.devices.values().filter(|d| d.role == "host").count();
            let ctrl_count = guard
                .devices
                .values()
                .filter(|d| d.role == "controller")
                .count();
            (
                "200 OK",
                json!({
                    "id": "u-1",
                    "username": user,
                    "device_count": host_count,
                    "controller_count": ctrl_count
                }),
            )
        }
        ("POST", "/api/v1/devices/register") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            let os = body["os"].as_str().unwrap_or("windows").to_owned();
            let role = body["role"].as_str().map(str::to_owned).unwrap_or_else(|| {
                if matches!(os.as_str(), "android" | "ios") {
                    "controller".to_owned()
                } else {
                    "host".to_owned()
                }
            });
            let view = json!({
                "endpoint_id": ep,
                "name": body["name"].as_str().unwrap_or("Node"),
                "os": os,
                "role": role,
                "favorite": body["favorite"].as_bool().unwrap_or(false),
                "wol_mac": body["wol_mac"],
                "wol_broadcast": body["wol_broadcast"],
                "relay_url": body["relay_url"],
                "direct_addrs": body["direct_addrs"],
                "last_seen_at": "2026-12-05T00:00:00Z",
                "online": true
            });
            guard.devices.insert(
                ep,
                MockStoredDevice {
                    view: view.clone(),
                    role,
                },
            );
            ("200 OK", view)
        }
        ("POST", "/api/v1/devices/heartbeat") => {
            let ep = body["endpoint_id"].as_str().unwrap_or_default();
            if let Some(entry) = guard.devices.get_mut(ep) {
                entry.view["online"] = json!(true);
                return ("200 OK", entry.view.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "未注册" } }),
            )
        }
        ("GET", "/api/v1/devices") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let hosts: Vec<Value> = guard
                .devices
                .values()
                .filter(|d| d.role == "host")
                .map(|d| d.view.clone())
                .collect();
            let controllers: Vec<String> = guard
                .devices
                .iter()
                .filter(|(_, d)| d.role == "controller")
                .map(|(ep, _)| ep.clone())
                .collect();
            (
                "200 OK",
                json!({
                    "devices": hosts,
                    "controller_endpoint_ids": controllers
                }),
            )
        }
        ("DELETE", p) if p.starts_with("/api/v1/devices/") => {
            let ep = p.trim_start_matches("/api/v1/devices/");
            guard.devices.remove(ep);
            ("200 OK", json!({ "status": "ok" }))
        }
        ("POST", "/api/v1/auth/logout") => {
            if let Some(tok) = bearer {
                guard.tokens.remove(tok);
            }
            ("200 OK", json!({ "status": "ok" }))
        }
        _ => (
            "404 Not Found",
            json!({ "error": { "code": "not_found", "message": "未知接口" } }),
        ),
    }
}

/// 模拟移动端发起免视频流（`supported_codecs = []`）的 `TrustedPeerKey` 轻量握手。
async fn connect_mobile_lightweight(
    mobile_ep: &IrohTransportEndpoint,
    target: PeerAddress,
    client_name: &str,
) -> Result<Arc<dyn PeerTransport>, AppError> {
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(8));
    let peer = Arc::new(
        mobile_ep
            .connect_peer(target.clone(), deadline.as_instant())
            .await?,
    );
    let transport: Arc<dyn PeerTransport> = Arc::new(SharedPeerTransport::new(peer));

    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs.clear();
    let mut profile = StreamProfile::balanced();
    profile.audio_enabled = false;
    profile.clipboard_sync = false;

    let req = ViewerConnectRequest {
        target,
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile,
        auth_method: AuthMethod::TrustedPeerKey,
        credential: b"trusted-peer".to_vec(),
        capabilities: caps,
        client_name: client_name.to_owned(),
        client_os: DeviceOs::Unknown,
    };
    execute_viewer_auth(&transport, &req, deadline).await?;
    execute_viewer_stream_negotiation(&transport, &req, deadline).await?;
    Ok(transport)
}

#[path = "suites/mobile_trust_and_tools_cases.rs"]
mod mobile_trust_and_tools_cases;
