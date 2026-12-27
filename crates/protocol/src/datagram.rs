//! Plane 1 超低延迟 QUIC Datagram 紧凑二进制编解码：鼠标移动、真 Opus 双向音频与遥测 RTT/编码耗时探测。
//!
//! @author kongweiguang

use crate::{error::ProtocolError, frame::MAX_DATAGRAM_BYTES};

const TAG_MOUSE_MOVE: u8 = 0x01;
const TAG_MOUSE_RELATIVE: u8 = 0x02;
const TAG_OPUS_AUDIO: u8 = 0x03;
const TAG_TELEMETRY_PING: u8 = 0x04;
const TAG_TELEMETRY_PONG: u8 = 0x05;
const TAG_MIC_AUDIO: u8 = 0x06;
const TAG_VIDEO_DELIVERY_FEEDBACK: u8 = 0x07;
/// `VideoDeliveryFeedback` 固定大端线缆长度（1 + 2 + 2 + 8 + 8 + 8 = 29 字节）。
pub const VIDEO_DELIVERY_FEEDBACK_WIRE_LEN: usize = 29;

/// Plane 1 超低延迟 QUIC Datagram 线缆包：承载合并鼠标移动、相对游戏位移、真 Opus 音频与 RTT/帧耗时探测。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DatagramPacket {
    MouseMove {
        seq: u32,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    },
    MouseRelative {
        seq: u32,
        dx: i16,
        dy: i16,
    },
    OpusAudio {
        seq: u32,
        timestamp_us: u64,
        channels: u8,
        frame_ms: u8,
        payload: Vec<u8>,
    },
    TelemetryPing {
        seq: u64,
        client_ts_us: u64,
    },
    /// v3 遥测响应包：除 RTT 时间戳外，同步捎带被控端最新单帧编码耗时 `host_encode_us` 以兜底刷新 HUD `ms frm.`。
    TelemetryPong {
        seq: u64,
        client_ts_us: u64,
        host_rx_us: u64,
        host_encode_us: u32,
    },
    /// 控制端采集（经 AEC3 回声消除 + 真 Opus 编码）推送至被控端的低延迟麦克风音频包。
    MicAudio {
        seq: u32,
        timestamp_us: u64,
        channels: u8,
        frame_ms: u8,
        payload: Vec<u8>,
    },
    /// 视频接收端交付速率反馈（精确 29 字节大端）：仅在双边独立协商 `FEAT_VIDEO_DELIVERY_FEEDBACK` 后发送。
    VideoDeliveryFeedback {
        route_epoch: u16,
        display_id: u16,
        latest_frame_seq: u64,
        received_wire_bytes: u64,
        receiver_elapsed_us: u64,
    },
}

impl DatagramPacket {
    /// 将 Datagram 以定长紧凑大端二进制格式写入复用缓冲区，避免高频音频与鼠标移动产生额外分配。
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        out.clear();
        match self {
            Self::MouseMove {
                seq,
                display_id,
                x_norm,
                y_norm,
            } => {
                out.reserve(11);
                out.push(TAG_MOUSE_MOVE);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&display_id.to_be_bytes());
                out.extend_from_slice(&x_norm.to_be_bytes());
                out.extend_from_slice(&y_norm.to_be_bytes());
            }
            Self::MouseRelative { seq, dx, dy } => {
                out.reserve(9);
                out.push(TAG_MOUSE_RELATIVE);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&dx.to_be_bytes());
                out.extend_from_slice(&dy.to_be_bytes());
            }
            Self::OpusAudio {
                seq,
                timestamp_us,
                channels,
                frame_ms,
                payload,
            } => {
                encode_audio_datagram(
                    out,
                    TAG_OPUS_AUDIO,
                    *seq,
                    *timestamp_us,
                    *channels,
                    *frame_ms,
                    payload,
                )?;
            }
            Self::TelemetryPing { seq, client_ts_us } => {
                out.reserve(17);
                out.push(TAG_TELEMETRY_PING);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&client_ts_us.to_be_bytes());
            }
            Self::TelemetryPong {
                seq,
                client_ts_us,
                host_rx_us,
                host_encode_us,
            } => {
                out.reserve(29);
                out.push(TAG_TELEMETRY_PONG);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&client_ts_us.to_be_bytes());
                out.extend_from_slice(&host_rx_us.to_be_bytes());
                out.extend_from_slice(&host_encode_us.to_be_bytes());
            }
            Self::MicAudio {
                seq,
                timestamp_us,
                channels,
                frame_ms,
                payload,
            } => {
                encode_audio_datagram(
                    out,
                    TAG_MIC_AUDIO,
                    *seq,
                    *timestamp_us,
                    *channels,
                    *frame_ms,
                    payload,
                )?;
            }
            Self::VideoDeliveryFeedback {
                route_epoch,
                display_id,
                latest_frame_seq,
                received_wire_bytes,
                receiver_elapsed_us,
            } => {
                if *route_epoch == 0 {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "VideoDeliveryFeedback route_epoch 不能为 0".to_owned(),
                    });
                }
                out.reserve(VIDEO_DELIVERY_FEEDBACK_WIRE_LEN);
                out.push(TAG_VIDEO_DELIVERY_FEEDBACK);
                out.extend_from_slice(&route_epoch.to_be_bytes());
                out.extend_from_slice(&display_id.to_be_bytes());
                out.extend_from_slice(&latest_frame_seq.to_be_bytes());
                out.extend_from_slice(&received_wire_bytes.to_be_bytes());
                out.extend_from_slice(&receiver_elapsed_us.to_be_bytes());
            }
        }
        Ok(())
    }

    /// 便捷编码为新字节向量，适用于测试与非极端热路径。
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// 解析单个 QUIC Datagram 字节切片，严格校验包长、标签与音频负载边界。
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.is_empty() {
            return Err(ProtocolError::BufferTooShort {
                expected: 1,
                actual: 0,
            });
        }
        if bytes.len() > MAX_DATAGRAM_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_DATAGRAM_BYTES,
                actual: bytes.len(),
            });
        }
        match bytes[0] {
            TAG_MOUSE_MOVE => {
                require_exact_len(bytes, 11)?;
                Ok(Self::MouseMove {
                    seq: u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")),
                    display_id: u16::from_be_bytes(bytes[5..7].try_into().expect("2 bytes")),
                    x_norm: u16::from_be_bytes(bytes[7..9].try_into().expect("2 bytes")),
                    y_norm: u16::from_be_bytes(bytes[9..11].try_into().expect("2 bytes")),
                })
            }
            TAG_MOUSE_RELATIVE => {
                require_exact_len(bytes, 9)?;
                Ok(Self::MouseRelative {
                    seq: u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")),
                    dx: i16::from_be_bytes(bytes[5..7].try_into().expect("2 bytes")),
                    dy: i16::from_be_bytes(bytes[7..9].try_into().expect("2 bytes")),
                })
            }
            TAG_OPUS_AUDIO => {
                let (seq, timestamp_us, channels, frame_ms, payload) =
                    decode_audio_datagram(bytes)?;
                Ok(Self::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                })
            }
            TAG_TELEMETRY_PING => {
                require_exact_len(bytes, 17)?;
                Ok(Self::TelemetryPing {
                    seq: u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes")),
                    client_ts_us: u64::from_be_bytes(bytes[9..17].try_into().expect("8 bytes")),
                })
            }
            TAG_TELEMETRY_PONG => {
                require_exact_len(bytes, 29)?;
                Ok(Self::TelemetryPong {
                    seq: u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes")),
                    client_ts_us: u64::from_be_bytes(bytes[9..17].try_into().expect("8 bytes")),
                    host_rx_us: u64::from_be_bytes(bytes[17..25].try_into().expect("8 bytes")),
                    host_encode_us: u32::from_be_bytes(bytes[25..29].try_into().expect("4 bytes")),
                })
            }
            TAG_MIC_AUDIO => {
                let (seq, timestamp_us, channels, frame_ms, payload) =
                    decode_audio_datagram(bytes)?;
                Ok(Self::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                })
            }
            TAG_VIDEO_DELIVERY_FEEDBACK => {
                require_exact_len(bytes, VIDEO_DELIVERY_FEEDBACK_WIRE_LEN)?;
                let route_epoch = u16::from_be_bytes(bytes[1..3].try_into().expect("2 bytes"));
                if route_epoch == 0 {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "VideoDeliveryFeedback route_epoch 不能为 0".to_owned(),
                    });
                }
                Ok(Self::VideoDeliveryFeedback {
                    route_epoch,
                    display_id: u16::from_be_bytes(bytes[3..5].try_into().expect("2 bytes")),
                    latest_frame_seq: u64::from_be_bytes(bytes[5..13].try_into().expect("8 bytes")),
                    received_wire_bytes: u64::from_be_bytes(
                        bytes[13..21].try_into().expect("8 bytes"),
                    ),
                    receiver_elapsed_us: u64::from_be_bytes(
                        bytes[21..29].try_into().expect("8 bytes"),
                    ),
                })
            }
            unknown => Err(ProtocolError::InvalidTag {
                kind: "datagram",
                tag: unknown,
            }),
        }
    }
}

/// 将系统音频或麦克风音频 Datagram 编码至复用缓冲，共享声道与帧长上限校验（支持 2.5ms 整数倍及标准 5/10/20/40/60ms）。
fn encode_audio_datagram(
    out: &mut Vec<u8>,
    tag: u8,
    seq: u32,
    timestamp_us: u64,
    channels: u8,
    frame_ms: u8,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    if channels == 0 || channels > 8 {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频声道数必须在 1 到 8 之间".to_owned(),
        });
    }
    if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频帧长仅支持 5/10/20/40/60ms".to_owned(),
        });
    }
    let total_len = 17 + payload.len();
    if total_len > MAX_DATAGRAM_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_DATAGRAM_BYTES,
            actual: total_len,
        });
    }
    let payload_len = u16::try_from(payload.len()).map_err(|_| ProtocolError::PayloadTooLarge {
        max: MAX_DATAGRAM_BYTES,
        actual: total_len,
    })?;
    out.reserve(total_len);
    out.push(tag);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&timestamp_us.to_be_bytes());
    out.push(channels);
    out.push(frame_ms);
    out.extend_from_slice(&payload_len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// 解码系统音频或麦克风音频 Datagram，严格校验头长、声道、帧长与载荷精确边界。
fn decode_audio_datagram(bytes: &[u8]) -> Result<(u32, u64, u8, u8, Vec<u8>), ProtocolError> {
    if bytes.len() < 17 {
        return Err(ProtocolError::BufferTooShort {
            expected: 17,
            actual: bytes.len(),
        });
    }
    let seq = u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes"));
    let timestamp_us = u64::from_be_bytes(bytes[5..13].try_into().expect("8 bytes"));
    let channels = bytes[13];
    let frame_ms = bytes[14];
    let payload_len = u16::from_be_bytes(bytes[15..17].try_into().expect("2 bytes")) as usize;
    if channels == 0 || channels > 8 {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频声道数必须在 1 到 8 之间".to_owned(),
        });
    }
    if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频帧长仅支持 5/10/20/40/60ms".to_owned(),
        });
    }
    require_exact_len(bytes, 17 + payload_len)?;
    Ok((seq, timestamp_us, channels, frame_ms, bytes[17..].to_vec()))
}

/// 强制校验定长 Datagram 精确长度，防止尾随垃圾字节隐藏协议错误。
fn require_exact_len(bytes: &[u8], expected: usize) -> Result<(), ProtocolError> {
    if bytes.len() < expected {
        return Err(ProtocolError::BufferTooShort {
            expected,
            actual: bytes.len(),
        });
    }
    if bytes.len() > expected {
        return Err(ProtocolError::InvalidPayload {
            reason: format!(
                "Datagram 包含多余尾随字节：期望 {expected}，实际 {}",
                bytes.len()
            ),
        });
    }
    Ok(())
}
