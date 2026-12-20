//! 音频可靠流帧格式与包分类回归测试。
use super::*;

#[test]
fn frame_roundtrip_header() {
    let mut out = Vec::new();
    encode_frame(&[1, 2, 3], &mut out);
    assert_eq!(out, vec![0, 3, 1, 2, 3]);
}

#[test]
fn audio_packet_classification() {
    let audio = DatagramPacket::OpusAudio {
        seq: 1,
        timestamp_us: 0,
        channels: 2,
        frame_ms: 10,
        discontinuity: false,
        stream_restart: false,
        payload: vec![0],
    };
    let mouse = DatagramPacket::MouseMove {
        seq: 1,
        display_id: 0,
        x_norm: 0,
        y_norm: 0,
    };
    assert!(is_audio_packet(&audio));
    assert!(!is_audio_packet(&mouse));
}
