//! 解码后 PCM 诊断落盘：环境变量 `NNDESK_AUDIO_DUMP_WAV` 开启时，
//! 把抖动缓冲（NetEq）之前的解码 PCM 追加写成 WAV，用于离线区分
//! 「源头/解码已坏」与「接收端时间伸缩/拼接坏」两类音质问题。
//! 取值规则：`1`/`true` 写 exe 同目录 `.nndesk/audio-dump.wav`，
//! 其他非空值按路径使用，空/`0`/`false` 关闭。写盘失败静默停用
//! 并只警告一次，绝不影响播放链路；缓冲满 64KB 才落盘并回填
//! WAV 头尺寸，单包路径只做内存拷贝不阻塞声卡回调。
//!
//! @author kongweiguang

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing::warn;

/// 诊断落盘开关环境变量名。
const DUMP_ENV_VAR: &str = "NNDESK_AUDIO_DUMP_WAV";
/// WAV 头固定长度（PCM16 标准 44 字节头）。
const WAV_HEADER_BYTES: u64 = 44;
/// 落盘缓冲阈值：攒满才写文件并回填头，避免逐包系统调用。
const FLUSH_THRESHOLD_BYTES: usize = 64 * 1024;

/// 共享的 WAV 追加写句柄；`None` 表示未开启或已因失败停用。
pub(crate) type SharedAudioDump = Arc<Mutex<Option<WavDump>>>;

/// 按环境变量创建诊断落盘句柄（未开启返回空句柄，零开销）。
pub(crate) fn audio_dump_from_env(sample_rate: u32, channels: usize) -> SharedAudioDump {
    let dump = std::env::var(DUMP_ENV_VAR)
        .ok()
        .and_then(|value| dump_path_from_value(&value))
        .and_then(|path| WavDump::open(path, sample_rate, channels));
    Arc::new(Mutex::new(dump))
}

/// 解析环境变量取值：`1`/`true` 用 exe 同目录默认路径，其余非空值
/// 按显式路径，空/`0`/`false` 关闭。取舍：诊断开关必须一眼可开，
/// 又不能让误设的空值在工作目录乱写文件。
fn dump_path_from_value(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false") {
        return None;
    }
    if value == "1" || value.eq_ignore_ascii_case("true") {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        return Some(dir.join(".nndesk").join("audio-dump.wav"));
    }
    Some(PathBuf::from(value))
}

/// WAV 追加写器：已有合法 WAV 时在数据区末尾续写（重连新建播放器
/// 不截断上一会话的诊断录音），否则新建并写头。
pub(crate) struct WavDump {
    file: File,
    sample_rate: u32,
    channels: usize,
    /// 已落盘数据区字节数（不含内存缓冲）。
    data_bytes: u64,
    /// 待落盘的 PCM16 字节缓冲。
    pending: Vec<u8>,
    /// 是否已警告过写失败（只警告一次防刷屏）。
    warned: bool,
}

impl WavDump {
    /// 打开或创建 WAV 文件；任何失败都警告一次并返回 `None` 静默停用。
    fn open(path: PathBuf, sample_rate: u32, channels: usize) -> Option<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            warn!("音频诊断落盘目录创建失败，已停用：{err}");
            return None;
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) => {
                warn!("音频诊断落盘打开失败，已停用：{err}");
                return None;
            }
        };
        let existing = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut data_bytes = 0u64;
        if existing >= WAV_HEADER_BYTES {
            // 续写模式：校验 RIFF 头并读出已有数据区长度，定位到末尾。
            let mut header = [0u8; 44];
            let valid = file.read_exact(&mut header).is_ok()
                && &header[0..4] == b"RIFF"
                && &header[8..12] == b"WAVE"
                && &header[36..40] == b"data";
            if valid {
                data_bytes = u64::from(u32::from_le_bytes([
                    header[40], header[41], header[42], header[43],
                ]))
                .min(existing - WAV_HEADER_BYTES);
            }
        }
        let mut dump = Self {
            file,
            sample_rate,
            channels: channels.max(1),
            data_bytes,
            pending: Vec::with_capacity(FLUSH_THRESHOLD_BYTES),
            warned: false,
        };
        if dump.data_bytes == 0 {
            // 新建或旧文件不合法：截断重写标准头。
            if dump.file.set_len(0).is_err()
                || dump.file.seek(SeekFrom::Start(0)).is_err()
                || dump.file.write_all(&dump.header_bytes()).is_err()
            {
                warn!("音频诊断落盘写头失败，已停用");
                return None;
            }
        } else if dump
            .file
            .seek(SeekFrom::Start(WAV_HEADER_BYTES + dump.data_bytes))
            .is_err()
        {
            warn!("音频诊断落盘定位失败，已停用");
            return None;
        }
        Some(dump)
    }

    /// 生成 44 字节 PCM16 WAV 头（尺寸字段按当前数据区长度回填）。
    fn header_bytes(&self) -> [u8; 44] {
        let channels = self.channels as u16;
        let byte_rate = self.sample_rate * u32::from(channels) * 2;
        let block_align = channels * 2;
        let data_len = u32::try_from(self.data_bytes).unwrap_or(u32::MAX);
        let mut h = [0u8; 44];
        h[0..4].copy_from_slice(b"RIFF");
        h[4..8].copy_from_slice(&data_len.saturating_add(36).to_le_bytes());
        h[8..12].copy_from_slice(b"WAVE");
        h[12..16].copy_from_slice(b"fmt ");
        h[16..20].copy_from_slice(&16u32.to_le_bytes());
        h[20..22].copy_from_slice(&1u16.to_le_bytes());
        h[22..24].copy_from_slice(&channels.to_le_bytes());
        h[24..28].copy_from_slice(&self.sample_rate.to_le_bytes());
        h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
        h[32..34].copy_from_slice(&block_align.to_le_bytes());
        h[34..36].copy_from_slice(&16u16.to_le_bytes());
        h[36..40].copy_from_slice(b"data");
        h[40..44].copy_from_slice(&data_len.to_le_bytes());
        h
    }

    /// 追加一帧解码后交错 f32 PCM（转 PCM16 入缓冲，满阈值才落盘）。
    /// 返回 `false` 表示写盘已失败，调用方应停用本句柄。
    pub(crate) fn append_pcm_f32(&mut self, pcm: &[f32]) -> bool {
        for &sample in pcm {
            let quantized = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            self.pending.extend_from_slice(&quantized.to_le_bytes());
        }
        if self.pending.len() < FLUSH_THRESHOLD_BYTES {
            return true;
        }
        self.flush_pending()
    }

    /// 把缓冲写入数据区末尾并回填头尺寸；失败警告一次并返回 `false`。
    fn flush_pending(&mut self) -> bool {
        if self.pending.is_empty() {
            return true;
        }
        let result = (|| -> std::io::Result<()> {
            self.file
                .seek(SeekFrom::Start(WAV_HEADER_BYTES + self.data_bytes))?;
            self.file.write_all(&self.pending)?;
            self.data_bytes += self.pending.len() as u64;
            let header = self.header_bytes();
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&header)?;
            self.file.flush()
        })();
        self.pending.clear();
        match result {
            Ok(()) => true,
            Err(err) => {
                if !self.warned {
                    self.warned = true;
                    warn!("音频诊断落盘写入失败，已停用：{err}");
                }
                false
            }
        }
    }
}

impl Drop for WavDump {
    /// 析构时刷出残余缓冲并回填头，保证文件随时可播。
    fn drop(&mut self) {
        let _ = self.flush_pending();
    }
}

/// 把解码 PCM 写入共享落盘句柄（未开启时仅一次锁检查）。
pub(crate) fn dump_decoded_pcm(dump: &SharedAudioDump, pcm: &[f32]) {
    if pcm.is_empty() {
        return;
    }
    let Ok(mut guard) = dump.lock() else {
        return;
    };
    if let Some(writer) = guard.as_mut()
        && !writer.append_pcm_f32(pcm)
    {
        *guard = None;
    }
}
