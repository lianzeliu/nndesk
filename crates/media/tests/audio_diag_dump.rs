//! 音频诊断落盘回归：默认开启写出可播 WAV 到 `.nndesk/diag/`，
//! 用户零操作；新建前自动清理旧文件只留最近几个防塞满磁盘。
//!
//! @author kongweiguang

use nndesk_media::audio::diag_dump::{DiagWavWriter, diag_dir_for_exe_dir};

/// 无任何开关/环境变量即默认开启，WAV 头与数据长度正确；
/// 旧诊断文件超过保留数时自动清理。
#[test]
fn diag_dump_default_on_writes_valid_wav_and_prunes_old() {
    let exe_dir = std::env::temp_dir().join(format!("nndesk-diag-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&exe_dir);
    std::fs::create_dir_all(&exe_dir).expect("create exe dir");

    // 默认开启：落盘目录为 .nndesk/diag，无需开关文件。
    let dir = diag_dir_for_exe_dir(&exe_dir);
    assert_eq!(dir, exe_dir.join(".nndesk/diag"));
    std::fs::create_dir_all(&dir).expect("create diag dir");
    // 预置 8 个旧文件（修改时间递增），新建后只应保留最近 5 个旧 + 1 个新。
    for i in 0..8 {
        let old = dir.join(format!("nndesk-audio-capture-old{i}.wav"));
        std::fs::write(&old, b"old").expect("write old");
    }

    {
        let mut writer = DiagWavWriter::in_dir("capture", Some(dir.clone()));
        let frame = vec![0.5f32; 960];
        for _ in 0..150 {
            writer.write_frame(&frame);
        }
    }
    let files: Vec<_> = std::fs::read_dir(&dir)
        .expect("read diag dir")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(files.len(), 6, "旧文件应清理到保留数 + 本次新建");
    let new = files
        .iter()
        .find(|f| std::fs::metadata(f.path()).is_ok_and(|m| m.len() > 44))
        .expect("new wav");
    let bytes = std::fs::read(new.path()).expect("read wav");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().expect("data len")) as usize;
    assert_eq!(data_len, 150 * 960 * 2);
    assert_eq!(bytes.len(), 44 + data_len);
    let _ = std::fs::remove_dir_all(&exe_dir);
}
