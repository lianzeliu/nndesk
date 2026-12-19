//! PCM 诊断落盘：默认开启，三路对照写 exe 同目录 `.nndesk/`：
//! 被控端编码前 `audio-dump-capture.wav`、主控端解码后 NetEq 前
//! `audio-dump.wav`、NetEq 后 `audio-dump-out.wav`，用于离线区分
//! 「采集已坏 / 编码坏 / 接收端时间伸缩拼接坏」三类音质问题——
//! 爆音时所有缓冲计数完美，必须靠这份录音定界。环境变量
//! `NNDESK_AUDIO_DUMP_WAV` 可覆盖：`0`/`false`/空关闭，`1`/`true`
//! 默认路径，其他非空值按显式路径。单文件数据区上限 64MB
//! （48kHz 立体声约 5.8 分钟），满后轮转为 `audio-dump.1.wav`
//! 再开新文件，磁盘占用有界。写盘失败静默停用并只警告一次，
//! 绝不影响播放链路；缓冲满 64KB 才落盘并回填 WAV 头尺寸。
//! 本模块同时提供电平表（峰值/削波计数），供主控解码后与被控
//! 采集编码前两侧诊断日志共用。
//!
//! @author kongweiguang

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tracing::warn;

/// 诊断落盘开关环境变量名。
const DUMP_ENV_VAR: &str = "NNDESK_AUDIO_DUMP_WAV";
/// WAV 头固定长度（PCM16 标准 44 字节头）。
const WAV_HEADER_BYTES: u64 = 44;
/// 落盘缓冲阈值：攒满才写文件并回填头，避免逐包系统调用。
const FLUSH_THRESHOLD_BYTES: usize = 64 * 1024;
/// 单文件数据区上限：满后轮转，当前+上一份合计约 128MB 有界。
const MAX_DUMP_DATA_BYTES: u64 = 64 * 1024 * 1024;
/// 削波判定阈值：样本绝对值达到满幅 99.9% 记为削波样本。
const CLIP_THRESHOLD: f32 = 0.999;

/// 电平表：无锁累计峰值与削波样本数，诊断周期快照后清零。
/// 峰值用 AtomicU32 存 f32 位模式并以 CAS 取大，回调/解码线程
/// 只做原子操作不加锁；非有限样本按削波计（源头已坏的证据）。
pub(crate) struct LevelMeter {
    peak_bits: AtomicU32,
    clip_samples: AtomicU64,
    total_samples: AtomicU64,
}

/// 共享电平表句柄（解码适配层与抖动缓冲统计共用同一份）。
pub(crate) type SharedLevelMeter = Arc<LevelMeter>;

impl LevelMeter {
    /// 创建清零的电平表。
    pub(crate) fn new() -> Self {
        Self {
            peak_bits: AtomicU32::new(0),
            clip_samples: AtomicU64::new(0),
            total_samples: AtomicU64::new(0),
        }
    }

    /// 观测一段交错 PCM：更新窗口峰值与削波/总样本计数。
    pub(crate) fn observe(&self, pcm: &[f32]) {
        let mut peak = 0.0f32;
        let mut clips = 0u64;
        for &sample in pcm {
            let abs = sample.abs();
            if !abs.is_finite() || abs >= CLIP_THRESHOLD {
                clips += 1;
            }
            if abs.is_finite() && abs > peak {
                peak = abs;
            }
        }
        if clips > 0 {
            self.clip_samples.fetch_add(clips, Ordering::Relaxed);
        }
        self.total_samples
            .fetch_add(pcm.len() as u64, Ordering::Relaxed);
        // CAS 取大：正浮点位模式与数值同序，可直接按 u32 比较。
        let mut current = self.peak_bits.load(Ordering::Relaxed);
        while peak.to_bits() > current {
            match self.peak_bits.compare_exchange_weak(
                current,
                peak.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// 取窗口快照（峰值、削波样本数、总样本数）并清零重新累计。
    pub(crate) fn snapshot_and_reset(&self) -> (f32, u64, u64) {
        (
            f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed)),
            self.clip_samples.swap(0, Ordering::Relaxed),
            self.total_samples.swap(0, Ordering::Relaxed),
        )
    }
}

/// 共享的 WAV 追加写句柄；`None` 表示未开启或已因失败停用。
pub(crate) type SharedAudioDump = Arc<Mutex<Option<WavDump>>>;

/// 落盘位置：三路对照定位爆音段（采集 / 解码 / NetEq 输出）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DumpKind {
    /// 被控端编码前 PCM（采集+重采样后、Opus 前）。
    Capture,
    /// 主控端解码后、NetEq 前 PCM。
    Decoded,
    /// 主控端 NetEq 输出 PCM（进播放环之前）。
    Output,
}

impl DumpKind {
    /// 默认文件名（exe 同目录 `.nndesk/` 下）。
    const fn file_name(self) -> &'static str {
        match self {
            Self::Capture => "audio-dump-capture.wav",
            Self::Decoded => "audio-dump.wav",
            Self::Output => "audio-dump-out.wav",
        }
    }

    /// 显式路径派生后缀：解码路用原路径，其余在扩展名前插入标记，
    /// 三路同开不互相覆盖（测试与手动指定路径时对照用）。
    const fn explicit_suffix(self) -> &'static str {
        match self {
            Self::Capture => "-capture",
            Self::Decoded => "",
            Self::Output => "-out",
        }
    }
}

/// 默认路径落盘的进程级单例（每路一份）：多会话/重连新建播放器
/// 共用同一写句柄，避免多实例并发追加同一文件写坏 WAV。
static DEFAULT_DUMPS: [OnceLock<SharedAudioDump>; 3] =
    [OnceLock::new(), OnceLock::new(), OnceLock::new()];

/// 创建诊断落盘句柄：环境变量未设置时默认开启写默认路径；
/// 显式路径各自独立（测试用），`0`/`false`/空关闭返回空句柄。
pub(crate) fn audio_dump_from_env(
    sample_rate: u32,
    channels: usize,
    kind: DumpKind,
) -> SharedAudioDump {
    match std::env::var(DUMP_ENV_VAR) {
        Err(_) => default_dump(sample_rate, channels, kind),
        Ok(value) => match dump_path_from_value(&value, kind) {
            Some(path) if is_default_dump_path(&path, kind) => {
                default_dump(sample_rate, channels, kind)
            }
            Some(path) => Arc::new(Mutex::new(WavDump::open(path, sample_rate, channels))),
            None => Arc::new(Mutex::new(None)),
        },
    }
}

/// 返回默认路径落盘单例（首次调用时打开文件）。
fn default_dump(sample_rate: u32, channels: usize, kind: DumpKind) -> SharedAudioDump {
    let slot = &DEFAULT_DUMPS[kind as usize];
    Arc::clone(slot.get_or_init(|| {
        let dump =
            default_dump_path(kind).and_then(|path| WavDump::open(path, sample_rate, channels));
        Arc::new(Mutex::new(dump))
    }))
}

/// 默认落盘路径：exe 同目录 `.nndesk/<kind 文件名>`。
fn default_dump_path(kind: DumpKind) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(".nndesk").join(kind.file_name()))
}

/// 判断路径是否为该路默认落盘路径（走单例而非独立句柄）。
fn is_default_dump_path(path: &PathBuf, kind: DumpKind) -> bool {
    default_dump_path(kind).is_some_and(|default| &default == path)
}

/// 解析环境变量取值：`1`/`true` 用 exe 同目录默认路径，其余非空值
/// 按显式路径（非解码路插入后缀派生），空/`0`/`false` 关闭。
/// 取舍：诊断开关必须一眼可开，又不能让误设的空值在工作目录乱写。
fn dump_path_from_value(value: &str, kind: DumpKind) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false") {
        return None;
    }
    if value == "1" || value.eq_ignore_ascii_case("true") {
        return default_dump_path(kind);
    }
    let path = PathBuf::from(value);
    let suffix = kind.explicit_suffix();
    if suffix.is_empty() {
        return Some(path);
    }
    let stem = path.file_stem().map_or_else(
        || "audio-dump".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let ext = path
        .extension()
        .map_or_else(|| "wav".to_owned(), |e| e.to_string_lossy().into_owned());
    Some(path.with_file_name(format!("{stem}{suffix}.{ext}")))
}

/// WAV 追加写器：已有合法 WAV 时在数据区末尾续写（重连新建播放器
/// 不截断上一会话的诊断录音），否则新建并写头。
pub(crate) struct WavDump {
    path: PathBuf,
    file: Option<File>,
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
            path,
            file: Some(file),
            sample_rate,
            channels: channels.max(1),
            data_bytes,
            pending: Vec::with_capacity(FLUSH_THRESHOLD_BYTES),
            warned: false,
        };
        if dump.data_bytes == 0 {
            // 新建或旧文件不合法：截断重写标准头。
            let header = dump.header_bytes();
            let file = dump.file.as_mut().expect("刚打开的文件句柄存在");
            if file.set_len(0).is_err()
                || file.seek(SeekFrom::Start(0)).is_err()
                || file.write_all(&header).is_err()
            {
                warn!("音频诊断落盘写头失败，已停用");
                return None;
            }
        } else if dump
            .file
            .as_mut()
            .expect("刚打开的文件句柄存在")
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
        header_bytes_for(self.sample_rate, self.channels, self.data_bytes)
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
        let pending_len = self.pending.len() as u64;
        let result = (|| -> std::io::Result<()> {
            let file = self
                .file
                .as_mut()
                .ok_or_else(|| std::io::Error::other("落盘句柄已关闭"))?;
            file.seek(SeekFrom::Start(WAV_HEADER_BYTES + self.data_bytes))?;
            file.write_all(&self.pending)?;
            self.data_bytes += pending_len;
            let header = header_bytes_for(self.sample_rate, self.channels, self.data_bytes);
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&header)?;
            file.flush()
        })();
        self.pending.clear();
        match result {
            Ok(()) => {
                if self.data_bytes >= MAX_DUMP_DATA_BYTES {
                    self.rotate();
                }
                true
            }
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

impl WavDump {
    /// 轮转：关句柄后把当前文件改名为 `.1.wav`（覆盖上一份），
    /// 再新建空文件写头续录；任一步失败只警告并尝试原地截断，
    /// 保证落盘不因轮转永久停用。Windows 下必须先关句柄才能改名。
    fn rotate(&mut self) {
        self.file = None;
        let rotated = self.path.with_extension("1.wav");
        let _ = std::fs::remove_file(&rotated);
        if let Err(err) = std::fs::rename(&self.path, &rotated) {
            warn!("音频诊断落盘轮转改名失败，将原地截断续录：{err}");
        }
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.path)
        {
            Ok(mut file) => {
                self.data_bytes = 0;
                let header = self.header_bytes();
                if file.write_all(&header).is_err() {
                    warn!("音频诊断落盘轮转后写头失败，已停用");
                    return;
                }
                self.file = Some(file);
            }
            Err(err) => warn!("音频诊断落盘轮转后重开失败，已停用：{err}"),
        }
    }
}

impl Drop for WavDump {
    /// 析构时刷出残余缓冲并回填头，保证文件随时可播。
    fn drop(&mut self) {
        let _ = self.flush_pending();
    }
}

/// 把一段 PCM 写入共享落盘句柄（未开启时仅一次锁检查）。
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

/// 生成 44 字节 PCM16 WAV 头（自由函数版，供持文件句柄借用时调用）。
fn header_bytes_for(sample_rate: u32, channels: usize, data_bytes: u64) -> [u8; 44] {
    let channels = channels as u16;
    let byte_rate = sample_rate * u32::from(channels) * 2;
    let block_align = channels * 2;
    let data_len = u32::try_from(data_bytes).unwrap_or(u32::MAX);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&data_len.saturating_add(36).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}
