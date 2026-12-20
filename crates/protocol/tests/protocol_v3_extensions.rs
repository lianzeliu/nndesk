//! `nndesk-protocol` v3 末尾追加控制变体向后兼容铁律、`xorshift64` 测速填充、鉴权摘要外置测试。
//!
//! @author kongweiguang

use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_protocol::{
    AppCatalogEntryV2, ControlMessage, FEAT_APPS_CATALOG_V2, FEAT_DIAG_PROBE,
    FEAT_MOBILE_VIEWPORT_FIT, FEAT_REMOTE_FILE_OFFER, FEAT_WEBRTC_SIGNAL, FrameFlags,
    InstalledAppDescriptor, KNOWN_FEATURE_BITS, MAX_DIAG_PROBE_PAYLOAD_BYTES,
    MobileViewportFitParams, OfferedRemoteFile, PeerCapabilitiesExtInfo, ProtocolError,
    VIDEO_FRAME_HEADER_SIZE, WebRtcSignalKind, compute_auth_proof_digest, decode_control_frame,
    encode_control_frame, try_decode_control_frame_tolerant, xorshift64_payload,
};

/// 逐个解码零值载荷并核对旧标签，防止中间交换两个变体却保持末尾编号不变。
#[test]
fn legacy_control_tags_are_frozen() {
    let names = "Hello AuthChallenge AuthResponse AuthResult NegotiateStream UpdateProfile RequestIdr DisplayTopology SwitchDisplay RequestVirtualDisplay AttachVirtualDisplay DetachVirtualDisplay RestoreDisplays SubscribeDisplay UnsubscribeDisplay CursorShape InputReliable ClipboardUpdate PrivacyScreen LockRemoteInput PowerAction SessionClosing Ping Pong MuteHostAudio HostInfo SystemControlAck SetPrivacyMode SetRestoreHostAudio SetMicPassthrough SetHardwareCodec ListDisplayModes DisplayModesList SetDisplayMode SetDisplayScale SetDisplayDpiScale SetForceRelay SelectAudioOutputDevice SelectAudioInputDevice AudioDevicesUpdated ListInstalledApps InstalledAppsList LaunchRemoteApp SetVoiceIntercom RequestInputElevation PeerCapabilitiesExt DiagProbeRequest DiagProbeResponse RemoteFilesOffered MobileViewportFitRequest MobileViewportFitAck ListAppsCatalogV2 AppsCatalogV2 WebRtcSignal ClipboardVirtualFilesOffer P2pUpgradeSignal";
    assert_eq!(names.split_whitespace().count(), 56);
    for (tag, name) in names.split_whitespace().enumerate() {
        let mut payload = [0u8; 512];
        payload[0] = tag as u8;
        let message: ControlMessage =
            postcard::from_bytes(&payload).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(format!("{message:?}").split([' ', '(']).next(), Some(name));
        assert_eq!(postcard::to_allocvec(&message).unwrap()[0], tag as u8);
    }
}

/// 用固定字节锁住旧标签，后续新增变体时仍可识别错误插入。
#[test]
fn existing_variant_wire_indices_and_frame_flags_remain_100_percent_frozen() {
    assert_eq!(VIDEO_FRAME_HEADER_SIZE, 28);
    assert_eq!(FrameFlags::KEY_FRAME, 1 << 0);
    assert_eq!(FrameFlags::HDR10, 1 << 1);
    assert_eq!(FrameFlags::CHROMA_444, 1 << 2);
    assert_eq!(FrameFlags::END_OF_ACCESS_UNIT, 1 << 3);
    assert_eq!(FrameFlags::STILL_KEEPALIVE, 1 << 4);

    // `RequestInputElevation` 是追加前的最后一个既有变体（0-based 判别子序号 = 44）。
    // 任何在前部插入/删除变体的误操作都会改变该字节，此断言将其永久锁死！
    let elevation_wire =
        encode_control_frame(&ControlMessage::RequestInputElevation).expect("encode elevation");
    assert_eq!(
        elevation_wire,
        vec![0, 0, 0, 1, 44],
        "既有末尾变体 RequestInputElevation 的 postcard 判别子必须严格保持 44"
    );

    let webrtc_wire = encode_control_frame(&ControlMessage::WebRtcSignal {
        kind: WebRtcSignalKind::FallbackRelay,
        payload: String::new(),
        mid: None,
        mline_index: None,
    })
    .expect("encode webrtc variant");
    assert_eq!(u32::from(webrtc_wire[4]), 53);

    let last_wire = encode_control_frame(&ControlMessage::ClipboardVirtualFilesOffer {
        offer_id: 0,
        withdrawn: true,
        top_items: Vec::new(),
        entries: Vec::new(),
        total_file_count: None,
        total_bytes: None,
    })
    .expect("encode last variant");
    assert_eq!(last_wire[4], 54);

    // `InstalledAppDescriptor` 既有 3 字段线缆字节保持冻结
    let legacy_apps = ControlMessage::InstalledAppsList {
        apps: vec![InstalledAppDescriptor {
            name: "WeChat".to_owned(),
            executable_path: "C:\\WeChat.exe".to_owned(),
            icon_key: Some("wechat".to_owned()),
        }],
    };
    let encoded = encode_control_frame(&legacy_apps).expect("encode legacy apps");
    assert_eq!(
        decode_control_frame(&encoded).expect("decode legacy apps"),
        legacy_apps
    );
}

#[test]
fn tolerant_control_decoder_skips_future_unknown_enum_variant_without_dropping_stream() {
    // 模拟未来版本发来未知变体 tag = 120（单字节 varint 120 + 3 字节载荷），紧跟一条合法 Ping
    let unknown_payload = [120_u8, 0xAA, 0xBB, 0xCC];
    let mut stream = Vec::new();
    stream.extend_from_slice(&(unknown_payload.len() as u32).to_be_bytes());
    stream.extend_from_slice(&unknown_payload);
    let ping = ControlMessage::Ping {
        seq: 7,
        client_ts_us: 99_000,
    };
    let ping_bytes = encode_control_frame(&ping).expect("encode ping");
    stream.extend_from_slice(&ping_bytes);

    let (first, consumed_1) = try_decode_control_frame_tolerant(&stream)
        .expect("tolerant decode must not error on unknown enum tag")
        .expect("complete unknown frame");
    assert_eq!(first, None);
    assert_eq!(consumed_1, 4 + unknown_payload.len());

    let (second, consumed_2) = try_decode_control_frame_tolerant(&stream[consumed_1..])
        .expect("decode next valid frame")
        .expect("complete ping frame");
    assert_eq!(second, Some(ping));
    assert_eq!(consumed_2, ping_bytes.len());

    // 已知变体（tag = 0 = Hello）若内部载荷被截断损坏，绝不能被误判为未知变体静默吞掉
    let corrupted_hello = [0_u8, 0, 0, 1, 0];
    assert!(matches!(
        try_decode_control_frame_tolerant(&corrupted_hello),
        Err(ProtocolError::Codec(_))
    ));
}

#[test]
fn all_appended_v3_extension_variants_roundtrip_and_report_feature_bits() {
    let probe_payload = xorshift64_payload(42, 4096);
    let host_env = PeerNetEnvSnapshot {
        nat_kind: NatTopologyKind::Symmetric,
        has_global_ipv6: true,
        tun_interface: Some("Mihomo".to_owned()),
        proxy_detected: true,
        hw_encode: true,
        capture_backend: "DXGI".to_owned(),
        missing_permissions: vec!["辅助功能".to_owned()],
    };
    let fit_params = MobileViewportFitParams {
        enabled: true,
        canvas_width_pt: 393,
        canvas_height_pt: 852,
        device_pixel_ratio_x100: 300,
        is_tablet: false,
        font_zoom_delta: 2,
        force_restore_all: false,
    };
    assert_eq!(fit_params.canvas_pixels(), (1179, 2556));

    let messages = vec![
        (
            0,
            PeerCapabilitiesExtInfo {
                feature_bits: KNOWN_FEATURE_BITS,
                hw_encode: true,
                capture_backend: "SCK".to_owned(),
            }
            .to_message(),
        ),
        (
            FEAT_DIAG_PROBE,
            ControlMessage::DiagProbeRequest {
                probe_id: 1,
                client_send_us: 123_456,
                echo_bytes: 8192,
                uplink_payload: probe_payload.clone(),
            },
        ),
        (
            FEAT_DIAG_PROBE,
            ControlMessage::DiagProbeResponse {
                probe_id: 1,
                client_send_us: 123_456,
                host_env,
                downlink_payload: probe_payload,
            },
        ),
        (
            FEAT_REMOTE_FILE_OFFER,
            ControlMessage::RemoteFilesOffered {
                offer_id: 9,
                files: vec![OfferedRemoteFile {
                    file_name: "report.pdf".to_owned(),
                    remote_path: "D:\\work\\report.pdf".to_owned(),
                    size_bytes: 1_048_576,
                }],
            },
        ),
        (FEAT_MOBILE_VIEWPORT_FIT, fit_params.to_message()),
        (
            FEAT_MOBILE_VIEWPORT_FIT,
            ControlMessage::MobileViewportFitAck {
                active: true,
                user_overridden: false,
                detail: Some("已适配前台窗口".to_owned()),
            },
        ),
        (FEAT_APPS_CATALOG_V2, ControlMessage::ListAppsCatalogV2),
        (
            FEAT_APPS_CATALOG_V2,
            ControlMessage::AppsCatalogV2 {
                apps: vec![AppCatalogEntryV2 {
                    name: "微信".to_owned(),
                    english_name: Some("WeChat".to_owned()),
                    executable_path: "/Applications/WeChat.app".to_owned(),
                    icon_key: Some("wechat".to_owned()),
                    is_running: true,
                    window_titles: vec!["微信 - 文件传输助手".to_owned()],
                }],
            },
        ),
        (
            FEAT_WEBRTC_SIGNAL,
            ControlMessage::WebRtcSignal {
                kind: WebRtcSignalKind::IceCandidate,
                payload: "candidate:1 1 UDP 2122252543 192.168.1.8 51234 typ host".to_owned(),
                mid: Some("0".to_owned()),
                mline_index: Some(0),
            },
        ),
    ];

    for (expected_bit, msg) in messages {
        assert_eq!(msg.required_feature_bit(), expected_bit);
        let bytes = encode_control_frame(&msg).expect("encode ext message");
        let decoded = decode_control_frame(&bytes).expect("decode ext message");
        assert_eq!(decoded, msg);
    }
}

#[test]
fn xorshift64_payload_caps_at_512_kib_and_diag_probe_rejects_oversized_fields() {
    let p1 = xorshift64_payload(0, 64);
    let p2 = xorshift64_payload(0, 64);
    assert_eq!(p1, p2);
    assert!(p1.iter().any(|&b| b != 0), "seed=0 不得退化为全零填充");

    let capped = xorshift64_payload(99, MAX_DIAG_PROBE_PAYLOAD_BYTES + 1024);
    assert_eq!(capped.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES);

    let bad_echo = ControlMessage::DiagProbeRequest {
        probe_id: 2,
        client_send_us: 1,
        echo_bytes: (MAX_DIAG_PROBE_PAYLOAD_BYTES as u32) + 1,
        uplink_payload: Vec::new(),
    };
    assert!(matches!(
        encode_control_frame(&bad_echo),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));

    let bad_uplink = ControlMessage::DiagProbeRequest {
        probe_id: 3,
        client_send_us: 1,
        echo_bytes: 0,
        uplink_payload: vec![0x5A; MAX_DIAG_PROBE_PAYLOAD_BYTES + 1],
    };
    assert!(matches!(
        encode_control_frame(&bad_uplink),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
}

#[test]
fn auth_proof_digest_is_deterministic_and_domain_separated() {
    let server_nonce = [0x11_u8; 32];
    let client_nonce = [0x22_u8; 16];
    let d1 = compute_auth_proof_digest(&server_nonce, &client_nonce, b"123456");
    let d2 = compute_auth_proof_digest(&server_nonce, &client_nonce, b"123456");
    let d3 = compute_auth_proof_digest(&server_nonce, &client_nonce, b"654321");
    assert_eq!(d1.len(), 32);
    assert_eq!(d1, d2);
    assert_ne!(d1, d3);
}
