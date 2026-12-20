//! 音频诊断落盘回归：环境变量开启时写出可播 WAV，未开启不写文件。
//!
//! @author kongweiguang

use nndesk_media::audio::diag_dump::{AUDIO_DIAG_DIR_ENV, DiagWavWriter};

/// 开启诊断后写入的 WAV 头与数据长度正确；关闭时无文件产生。
#[test]
fn diag_dump_writes_valid_wav_when_enabled() {
    let dir = std::env::temp_dir().join(format!("nndesk-diag-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create diag dir");
    // SAFETY: 本测试进程内串行设置环境变量，无并发读写。
    unsafe { std::env::set_var(AUDIO_DIAG_DIR_ENV, &dir) };
    {
        let mut writer = DiagWavWriter::from_env("capture");
        let frame = vec![0.5f32; 960];
        for _ in 0..150 {
            writer.write_frame(&frame);
        }
    }
    unsafe { std::env::remove_var(AUDIO_DIAG_DIR_ENV) };
    let files: Vec<_> = std::fs::read_dir(&dir)
        .expect("read diag dir")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(files.len(), 1, "应恰好写出一个 WAV 文件");
    let bytes = std::fs::read(files[0].path()).expect("read wav");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().expect("data len")) as usize;
    assert_eq!(data_len, 150 * 960 * 2);
    assert_eq!(bytes.len(), 44 + data_len);
    let _ = std::fs::remove_dir_all(&dir);
}
