//! 音频诊断落盘（默认关闭）：程序目录 `.nndesk/audio_diag.txt` 存在即开启，
//! WAV 写到同目录 `.nndesk/diag/`。用文件开关而非环境变量，因为被控采集跑在
//! Windows 系统服务进程里，用户在桌面进程设的环境变量传不进去；服务与桌面
//! 同在程序目录，开关文件两边都读得到。环境变量 `NNDESK_AUDIO_DIAG_DIR`
//! 指向目录时也可开启（开发调试用，优先级更高）。
//! 被控端把送入 Opus 编码前的原始 PCM、控制端把解码后（含 PLC）PCM
//! 分别写成 48kHz 双声道 16-bit WAV。两边同开、复现后对比两个文件即可
//! 定界：采集文件已变质=采集源问题；采集干净解码变质=编解码/传输问题；
//! 两边都干净但听感变质=播放端问题。
//! 限时 5 分钟自动停写防塞满磁盘；每秒回写 WAV 头，进程被杀文件也可播。
//!
//! @author kongweiguang

use std::{
    fs::File,
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use tracing::{info, warn};

/// 诊断开关环境变量：值为落盘目录，未设置或为空则看开关文件。
pub const AUDIO_DIAG_DIR_ENV: &str = "NNDESK_AUDIO_DIAG_DIR";
/// 程序目录下诊断开关文件相对路径：存在即开启（内容不限，空文件即可）。
pub const AUDIO_DIAG_SWITCH_REL: &str = ".nndesk/audio_diag.txt";
/// 开关文件开启时的落盘目录相对路径（与开关同在 `.nndesk` 下）。
pub const AUDIO_DIAG_OUT_REL: &str = ".nndesk/diag";
/// 单文件最长落盘时长（秒），到限停写。
const MAX_DIAG_SECONDS: u64 = 300;
/// WAV 头回写间隔（帧数，10ms/帧约 1 秒）。
const HEADER_PATCH_FRAMES: u64 = 100;

/// 诊断 WAV 写出器：48kHz 双声道 16-bit，构造时按开关文件/环境变量决定是否启用。
pub struct DiagWavWriter {
    inner: Option<BufWriter<File>>,
    data_bytes: u64,
    frames_since_patch: u64,
    finished: bool,
}

impl DiagWavWriter {
    /// 按开关创建写出器；未开启返回空写出器（write 为无操作）。
    /// role 用于文件名区分（如 capture / decoded）。开关在采集/接收对象
    /// 构造时（即连接建立时）读取：连接前放好开关文件即可，服务无需重启。
    pub fn new(role: &str) -> Self {
        Self::in_dir(role, resolve_diag_dir())
    }

    /// 指定落盘目录创建写出器（None=关闭）；供开关解析与回归测试共用。
    pub fn in_dir(role: &str, dir: Option<PathBuf>) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let disabled = Self {
            inner: None,
            data_bytes: 0,
            frames_since_patch: 0,
            finished: true,
        };
        let Some(dir) = dir else {
            return disabled;
        };
        if let Err(err) = std::fs::create_dir_all(&dir) {
            warn!(dir = %dir.display(), "音频诊断目录创建失败，诊断落盘关闭：{err}");
            return disabled;
        }
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "nndesk-audio-{role}-{}-{n}.wav",
            std::process::id()
        ));
        match File::create(&path) {
            Ok(mut file) => {
                if file.write_all(&wav_header(0)).is_err() {
                    warn!(path = %path.display(), "音频诊断 WAV 头写入失败，诊断落盘关闭");
                    return disabled;
                }
                info!(path = %path.display(), "音频诊断落盘已开启（最长 {MAX_DIAG_SECONDS} 秒）");
                Self {
                    inner: Some(BufWriter::new(file)),
                    data_bytes: 0,
                    frames_since_patch: 0,
                    finished: false,
                }
            }
            Err(err) => {
                warn!(path = %path.display(), "音频诊断 WAV 创建失败，诊断落盘关闭：{err}");
                disabled
            }
        }
    }

    /// 写入一帧交错 f32 双声道样本；未开启/已到限时无操作，写失败自动关闭不影响音频链路。
    pub fn write_frame(&mut self, samples: &[f32]) {
        if self.finished {
            return;
        }
        let Some(writer) = &mut self.inner else {
            self.finished = true;
            return;
        };
        // 48kHz 双声道 16-bit = 192000 字节/秒。
        if self.data_bytes >= MAX_DIAG_SECONDS * 192_000 {
            self.finish();
            return;
        }
        let mut buf = [0u8; 4096];
        let mut used = 0usize;
        for &s in samples {
            let v = if s.is_finite() {
                (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
            } else {
                0
            };
            buf[used..used + 2].copy_from_slice(&v.to_le_bytes());
            used += 2;
            if used == buf.len() {
                if writer.write_all(&buf).is_err() {
                    self.finish();
                    return;
                }
                self.data_bytes += used as u64;
                used = 0;
            }
        }
        if used > 0 {
            if writer.write_all(&buf[..used]).is_err() {
                self.finish();
                return;
            }
            self.data_bytes += used as u64;
        }
        self.frames_since_patch += 1;
        if self.frames_since_patch >= HEADER_PATCH_FRAMES {
            self.frames_since_patch = 0;
            self.patch_header();
        }
    }

    /// 回写 WAV 头中的数据长度并刷盘，使文件随时可播。
    fn patch_header(&mut self) {
        let Some(writer) = &mut self.inner else {
            return;
        };
        let data_bytes = self.data_bytes;
        let ok = writer.flush().is_ok()
            && writer
                .get_mut()
                .seek(SeekFrom::Start(0))
                .is_ok_and(|_| writer.get_mut().write_all(&wav_header(data_bytes)).is_ok())
            && writer.get_mut().seek(SeekFrom::End(0)).is_ok();
        if !ok {
            self.finish();
        }
    }

    /// 结束落盘：回写头、刷盘、关闭。
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.patch_header();
        if let Some(mut writer) = self.inner.take() {
            let _ = writer.flush();
        }
        self.finished = true;
        info!(data_bytes = self.data_bytes, "音频诊断落盘结束");
    }
}

impl Drop for DiagWavWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// 解析诊断落盘目录：环境变量优先；否则看程序目录开关文件
/// `.nndesk/audio_diag.txt`，存在则落盘到 `.nndesk/diag/`。
fn resolve_diag_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(AUDIO_DIAG_DIR_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().ok()?;
    diag_dir_for_exe_dir(exe.parent()?)
}

/// 按程序目录判断开关：`.nndesk/audio_diag.txt` 存在才返回落盘目录。
/// 独立成纯路径函数便于回归测试不依赖真实 exe 位置。
pub fn diag_dir_for_exe_dir(exe_dir: &Path) -> Option<PathBuf> {
    exe_dir
        .join(AUDIO_DIAG_SWITCH_REL)
        .is_file()
        .then(|| exe_dir.join(AUDIO_DIAG_OUT_REL))
}

/// 构造 48kHz 双声道 16-bit PCM WAV 头（44 字节）。
fn wav_header(data_bytes: u64) -> [u8; 44] {
    let data = data_bytes.min(u64::from(u32::MAX - 36)) as u32;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&2u16.to_le_bytes()); // 双声道
    h[24..28].copy_from_slice(&48_000u32.to_le_bytes());
    h[28..32].copy_from_slice(&192_000u32.to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}
