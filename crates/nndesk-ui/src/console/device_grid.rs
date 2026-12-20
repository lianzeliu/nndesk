//! 设备连接路径、编解码能力与硬件规格摘要纯格式化模块。
//!
//! 左侧导航栏已直接呈现全部远端设备，不再保留冗余的「全部设备」中转列表页；
//! 本模块仅保留供设备指挥卡与外置测试复用的轻量格式化纯函数。
//!
//! @author kongweiguang

use nndesk_domain::{
    ChromaSubsampling, ColorDepth, Device, DeviceOs, DeviceStatus, VideoCodecKind,
};

/// 生成设备路径状态轻徽标文本。
pub fn device_path_badge(device: &Device) -> String {
    if device.status != DeviceStatus::Online {
        return match device.last_seen_at {
            Some(ts) => format!("最后在线 {}", ts.format("%m-%d %H:%M")),
            None => "当前离线".to_owned(),
        };
    }
    if !device.lan_addresses.is_empty() {
        "Iroh Direct · LAN".to_owned()
    } else {
        "Iroh P2P · 直连优先".to_owned()
    }
}

/// 生成设备编解码能力轻徽标文本。
pub fn device_codec_badge(device: &Device) -> String {
    if device.status != DeviceStatus::Online {
        return if device.wol.is_some() {
            "支持 WoL 唤醒".to_owned()
        } else {
            "未配置 WoL".to_owned()
        };
    }
    let codec = match device.default_profile.preferred_codec {
        VideoCodecKind::Hevc => "HEVC",
        VideoCodecKind::Av1 => "AV1",
        VideoCodecKind::H264 => "H.264",
    };
    let depth = match device.default_profile.color_depth {
        ColorDepth::Bit10 => "10-bit",
        ColorDepth::Bit8 => "8-bit",
    };
    format!("{codec} {depth} · {}Hz", device.default_profile.target_fps)
}

/// 生成设备硬件/连接规格摘要，展示可读系统与串流参数而非原始十六进制节点哈希。
pub fn device_spec_summary(device: &Device) -> String {
    if device.status != DeviceStatus::Online {
        return if let Some(wol) = &device.wol {
            format!("设备离线 · WoL MAC {}", wol.mac_address)
        } else {
            "设备离线 · 请开启目标主机或配置局域网唤醒".to_owned()
        };
    }
    let os_label = match device.os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Remote Host",
    };
    let chroma = match device.default_profile.chroma {
        ChromaSubsampling::Yuv444 => "4:4:4",
        ChromaSubsampling::Yuv420 => "4:2:0",
    };
    format!(
        "{os_label} · {}Hz · {chroma} · {} Mbps",
        device.default_profile.target_fps,
        device.default_profile.max_bitrate_kbps / 1000
    )
}
