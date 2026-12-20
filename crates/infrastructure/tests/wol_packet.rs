//! Wake-on-LAN 集成测试：验证 102 字节 IEEE 802.3 魔术包构造、真实 UDP 收发与配置边界校验。
//!
//! @author kongweiguang

use std::{error::Error, sync::Arc, time::Duration};

use nndesk_application::{DeviceDirectoryService, ports::system::WakeOnLanPort};
use nndesk_domain::{DeviceOs, EndpointIdentity, MacAddress, WakeOnLanConfig};
use nndesk_infrastructure::{
    MAGIC_PACKET_LEN, SqliteDeviceRepository, UdpWakeOnLanPort, build_magic_packet,
};
use tempfile::tempdir;
use tokio::{net::UdpSocket, time::timeout};

type TestResult = Result<(), Box<dyn Error>>;

/// 验证魔术包严格符合 `6 × 0xFF` 同步头 + `16 × MAC`（总计 102 字节）。
#[test]
fn wol_magic_packet_matches_ieee_802_3_layout() -> TestResult {
    let mac = MacAddress::parse("00:11:22:33:44:55")?;
    let packet = build_magic_packet(mac);

    assert_eq!(packet.len(), MAGIC_PACKET_LEN);
    assert_eq!(&packet[..6], &[0xFF; 6]);
    for index in 0..16 {
        let start = 6 + index * 6;
        assert_eq!(
            &packet[start..start + 6],
            &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]
        );
    }
    Ok(())
}

/// 验证 `UdpWakeOnLanPort` 能通过真实 UDP 套接字完整发出 102 字节魔术包并被接收端无损捕获。
#[tokio::test]
async fn wol_sends_real_102_byte_udp_packet() -> TestResult {
    let receiver = UdpSocket::bind("127.0.0.1:0").await?;
    let listen_addr = receiver.local_addr()?;

    let mac = MacAddress::parse("DE-AD-BE-EF-12-34")?;
    let config = WakeOnLanConfig {
        mac_address: mac,
        broadcast_addr: "127.0.0.1".to_owned(),
        port: listen_addr.port(),
    };
    let port = UdpWakeOnLanPort::new();
    port.send_magic_packet(&config).await?;

    let mut buffer = [0u8; 256];
    let (len, _from) = timeout(Duration::from_secs(2), receiver.recv_from(&mut buffer)).await??;
    assert_eq!(len, MAGIC_PACKET_LEN);
    assert_eq!(&buffer[..len], &build_magic_packet(mac));
    Ok(())
}

/// 验证非法广播地址或 0 端口在发送前即被拦截，返回明确错误。
#[tokio::test]
async fn wol_rejects_invalid_broadcast_or_zero_port() -> TestResult {
    let port = UdpWakeOnLanPort::new();
    let mac = MacAddress::parse("AA:BB:CC:DD:EE:FF")?;

    let bad_ip = WakeOnLanConfig {
        mac_address: mac,
        broadcast_addr: "not-an-ip".to_owned(),
        port: 9,
    };
    assert!(port.send_magic_packet(&bad_ip).await.is_err());

    let zero_port = WakeOnLanConfig {
        mac_address: mac,
        broadcast_addr: "255.255.255.255".to_owned(),
        port: 0,
    };
    assert!(port.send_magic_packet(&zero_port).await.is_err());
    Ok(())
}

/// 验证 `UdpWakeOnLanPort` 与 `SqliteDeviceRepository` + `DeviceDirectoryService::wake_device` 联动。
#[tokio::test]
async fn wol_integrates_with_device_directory_wake_device() -> TestResult {
    let dir = tempdir()?;
    let receiver = UdpSocket::bind("127.0.0.1:0").await?;
    let listen_port = receiver.local_addr()?.port();

    let repo = Arc::new(SqliteDeviceRepository::open(dir.path().join("wol.sqlite"))?);
    let wol = Arc::new(UdpWakeOnLanPort::new());
    let service = DeviceDirectoryService::new(repo, Some(wol));

    let mac = MacAddress::parse("12:34:56:78:9A:BC")?;
    let device = service
        .add_device(
            "离线主机",
            EndpointIdentity::parse("node-offline-wol-01")?,
            DeviceOs::Windows,
        )
        .await?;
    service
        .configure_wol(
            device.id,
            Some(WakeOnLanConfig {
                mac_address: mac,
                broadcast_addr: "127.0.0.1".to_owned(),
                port: listen_port,
            }),
        )
        .await?;

    service.wake_device(device.id).await?;

    let mut buffer = [0u8; 256];
    let (len, _) = timeout(Duration::from_secs(2), receiver.recv_from(&mut buffer)).await??;
    assert_eq!(len, MAGIC_PACKET_LEN);
    assert_eq!(&buffer[..len], &build_magic_packet(mac));
    Ok(())
}
