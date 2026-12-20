//! 音频诊断落盘回归：开关文件存在时写出可播 WAV 到 `.nndesk/diag/`，
//! 不存在不写文件（服务进程读不到桌面环境变量，靠程序目录开关文件）。
//!
//! @author kongweiguang

use nndesk_media::audio::diag_dump::{DiagWavWriter, diag_dir_for_exe_dir};

/// 开关文件 `.nndesk/audio_diag.txt` 存在才开启，WAV 头与数据长度正确；
/// 无开关文件时不产生落盘目录。
#[test]
fn diag_dump_writes_valid_wav_when_switch_file_present() {
    let exe_dir = std::env::temp_dir().join(format!("nndesk-diag-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&exe_dir);
    std::fs::create_dir_all(exe_dir.join(".nndesk")).expect("create .nndesk");

    // 无开关文件：关闭，不解析出落盘目录。
    assert!(diag_dir_for_exe_dir(&exe_dir).is_none());

    // 放空开关文件：开启，落盘目录为 .nndesk/diag。
    std::fs::write(exe_dir.join(".nndesk/audio_diag.txt"), "").expect("write switch");
    let dir = diag_dir_for_exe_dir(&exe_dir).expect("switch on");
    assert_eq!(dir, exe_dir.join(".nndesk/diag"));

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
    assert_eq!(files.len(), 1, "应恰好写出一个 WAV 文件");
    let bytes = std::fs::read(files[0].path()).expect("read wav");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().expect("data len")) as usize;
    assert_eq!(data_len, 150 * 960 * 2);
    assert_eq!(bytes.len(), 44 + data_len);
    let _ = std::fs::remove_dir_all(&exe_dir);
}
