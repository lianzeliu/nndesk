//! Linux PulseAudio / PipeWire `.monitor` 系统环回音频探测与低延迟采集器。
//!
//! 根治 Linux 下误对 `cpal::default_output_device()` 调用 `build_input_stream` 100% 失败的死循环问题：
//! - 优先探测 PulseAudio / `pipewire-pulse` 的 `.monitor` 环回源，通过运行时 `dlopen("libpulse-simple.so.0")`
//!   采集 48kHz 双声道 5ms 帧（零构建期 `libpulse-dev` 依赖）；
//! - 其次扫描 `cpal` 输入设备中的显式 `.monitor` 源；
//! - 若系统无可用 `.monitor` 环回源，诚实返回不可用，不误报系统音频能力也不陷入重试死循环。
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_char, c_int, c_void},
    process::Command,
    ptr,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cpal::traits::{DeviceTrait, HostTrait};
use crossbeam_channel::{Receiver, TrySendError, bounded};
use libloading::Library;
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, info, warn};

use crate::audio::{
    OpusAudioEncoder, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, SYSTEM_AUDIO_FRAME_MS,
    devices::normalize_device_selector, samples_per_frame,
};

/// 有界音频帧队列上限（6 帧 × 10ms = 60ms），消费者滞后时丢弃旧帧防止音频延迟累积。
const MAX_QUEUED_LINUX_AUDIO_FRAMES: usize = 6;

/// `Drop` 等待后台采集线程退出的有界上限，防止 `.monitor` 源处于 `SUSPENDED` 阻塞 `pa_simple_read` 导致停机挂死。
const AUDIO_STOP_JOIN_TIMEOUT: Duration = Duration::from_millis(200);

/// PulseAudio 录制流方向常量（`PA_STREAM_RECORD`）。
const PA_STREAM_RECORD: c_int = 2;

/// PulseAudio 小端 32 位浮点采样格式常量（`PA_SAMPLE_FLOAT32LE`）。
const PA_SAMPLE_FLOAT32LE: c_int = 5;

#[repr(C)]
struct PaSimple {
    _private: [u8; 0],
}

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNewFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    c_int,
    *const c_char,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
    *const PaBufferAttr,
    *mut c_int,
) -> *mut PaSimple;
type PaSimpleReadFn = unsafe extern "C" fn(*mut PaSimple, *mut c_void, usize, *mut c_int) -> c_int;
type PaSimpleFreeFn = unsafe extern "C" fn(*mut PaSimple);

/// 动态加载的 `libpulse-simple.so.0` 函数表。
struct PulseSimpleApi {
    _lib: Library,
    pa_simple_new: PaSimpleNewFn,
    pa_simple_read: PaSimpleReadFn,
    pa_simple_free: PaSimpleFreeFn,
}

// SAFETY: `PulseSimpleApi` 仅持只读动态库句柄与 C 函数指针。
unsafe impl Send for PulseSimpleApi {}
// SAFETY: 同上，各线程独立创建/销毁各自的 `PaSimple` 句柄。
unsafe impl Sync for PulseSimpleApi {}

static PULSE_SIMPLE_API: OnceLock<Result<PulseSimpleApi, String>> = OnceLock::new();

/// 运行期动态加载 `libpulse-simple.so.0`（同时兼容 PulseAudio 与 PipeWire 的 `pipewire-pulse` 兼容层）。
fn load_pulse_simple_api() -> Result<&'static PulseSimpleApi, AppError> {
    let res = PULSE_SIMPLE_API.get_or_init(|| {
        // SAFETY: 按标准 SONAME 动态解析 PulseAudio Simple 稳定 C ABI 符号。
        unsafe {
            let lib = Library::new("libpulse-simple.so.0")
                .or_else(|_| Library::new("libpulse-simple.so"))
                .map_err(|err| format!("无法动态加载 libpulse-simple.so.0：{err}"))?;

            let pa_simple_new = *lib
                .get::<PaSimpleNewFn>(b"pa_simple_new\0")
                .map_err(|err| format!("缺少符号 pa_simple_new：{err}"))?;
            let pa_simple_read = *lib
                .get::<PaSimpleReadFn>(b"pa_simple_read\0")
                .map_err(|err| format!("缺少符号 pa_simple_read：{err}"))?;
            let pa_simple_free = *lib
                .get::<PaSimpleFreeFn>(b"pa_simple_free\0")
                .map_err(|err| format!("缺少符号 pa_simple_free：{err}"))?;

            Ok(PulseSimpleApi {
                _lib: lib,
                pa_simple_new,
                pa_simple_read,
                pa_simple_free,
            })
        }
    });
    res.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}

/// 探测本机是否存在可用的 PulseAudio / PipeWire `.monitor` 系统环回音频源名称。
///
/// 按优先级依次检测：
/// 1. `pactl get-default-sink` 对应的 `<default_sink>.monitor`（若在 `pactl list short sources` 中存在）；
/// 2. `pactl list short sources` 中任意 `.monitor` 源；
/// 3. `cpal` 输入设备列表中显式标注 `monitor` 的输入设备名。
///
/// 均不可用时返回 `None`，绝不虚报音频能力。
pub fn detect_linux_monitor_source() -> Option<String> {
    if load_pulse_simple_api().is_ok() {
        let sources = list_pactl_monitor_sources();
        if !sources.is_empty() {
            if let Some(default_sink) = query_pactl_default_sink() {
                let expected = format!("{default_sink}.monitor");
                if sources.iter().any(|src| src == &expected) {
                    return Some(expected);
                }
            }
            return sources.into_iter().next();
        }
    }

    // 兜底检查 cpal 是否直接暴露了带 monitor 标识的输入设备。
    let host = cpal::default_host();
    if let Ok(devices) = host.input_devices() {
        for dev in devices {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_owned();
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".monitor") || lower.contains("monitor of") {
                    return Some(name);
                }
            }
        }
    }

    None
}

/// 判断本机 Linux 是否具备真实的 `.monitor` 系统音频环回采集能力。
pub fn has_linux_monitor_audio_source() -> bool {
    detect_linux_monitor_source().is_some()
}

/// 基于 PulseAudio / PipeWire `.monitor` 源的 Linux 系统环回音频采集器。
pub struct LinuxMonitorAudioCapturer {
    rx: Receiver<AudioFrame>,
    stop: Arc<AtomicBool>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    source_name: String,
    sample_rate: u32,
    channels: u8,
}

impl LinuxMonitorAudioCapturer {
    /// 打开探测到的默认 `.monitor` 环回源并启动后台 10ms 真 Opus 采集线程；无 monitor 源时诚实返回错误。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        Self::new_with_source(None)
    }

    /// 按可选 `.monitor` 源名称打开 Linux 环回采集器（`None` 或 `"default"` 自动探测默认输出对应 `.monitor` 源）。
    pub fn new_with_source(source_selector: Option<&str>) -> Result<Self, AppError> {
        let source_name = match normalize_device_selector(source_selector) {
            Some(explicit) => explicit,
            None => detect_linux_monitor_source().ok_or_else(|| {
                AppError::Media(
                    "当前 Linux 主机未检测到可用的 PulseAudio/PipeWire `.monitor` 系统环回音频源，已停用系统音频采集"
                        .to_owned(),
                )
            })?,
        };
        let api = load_pulse_simple_api()?;
        let pa_handle = open_pulse_monitor_stream(api, &source_name)?;
        let mut encoder = OpusAudioEncoder::new_system_stereo()?;

        let (tx, rx) = bounded::<AudioFrame>(MAX_QUEUED_LINUX_AUDIO_FRAMES);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let worker_done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_done_clone = Arc::clone(&worker_done);
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            SYSTEM_AUDIO_FRAME_MS,
        );
        let raw_ptr = pa_handle as usize;
        let source_for_log = source_name.clone();

        let worker = thread::Builder::new()
            .name("nndesk-linux-audio".to_owned())
            .spawn(move || {
                let handle = raw_ptr as *mut PaSimple;
                let mut f32_buf = vec![0.0f32; frame_samples];
                let mut opus_bytes = Vec::with_capacity(256);
                let read_bytes = frame_samples * std::mem::size_of::<f32>();
                let mut seq: u32 = 1;

                while !stop_clone.load(Ordering::Acquire) {
                    let mut pa_err: c_int = 0;
                    // SAFETY: `handle` 为本线程独占的有效 `PaSimple` 录制流，`f32_buf` 长度严格匹配 `read_bytes`。
                    let rc = unsafe {
                        (api.pa_simple_read)(
                            handle,
                            f32_buf.as_mut_ptr().cast::<c_void>(),
                            read_bytes,
                            &mut pa_err,
                        )
                    };
                    if rc < 0 {
                        warn!(
                            source = source_for_log,
                            pa_err, "Linux .monitor 音频流读取失败，停止采集线程"
                        );
                        break;
                    }
                    if stop_clone.load(Ordering::Acquire) {
                        break;
                    }

                    if encoder
                        .encode_20ms_frame(&f32_buf, &mut opus_bytes)
                        .is_err()
                    {
                        continue;
                    }
                    let frame = AudioFrame {
                        seq,
                        timestamp_us: now_unix_micros(),
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels: STREAM_AUDIO_CHANNELS,
                        frame_ms: SYSTEM_AUDIO_FRAME_MS,
                        payload: opus_bytes.clone(),
                    };
                    seq = seq.wrapping_add(1);
                    match tx.try_send(frame) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }

                // SAFETY: 仅由独占该句柄的工作线程在 `pa_simple_read` 返回后释放，彻底杜绝并发释放/UAF。
                unsafe {
                    (api.pa_simple_free)(handle);
                }
                let (lock, cvar) = &*worker_done_clone;
                let mut finished = match lock.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                *finished = true;
                cvar.notify_all();
                debug!(source = source_for_log, "Linux .monitor 音频采集线程已退出");
            })
            .map_err(|err| {
                // SAFETY: 线程创建失败立即释放 PulseAudio 句柄。
                unsafe {
                    (api.pa_simple_free)(pa_handle);
                }
                AppError::Media(format!("创建 Linux 音频采集线程失败：{err}"))
            })?;

        info!(
            source = source_name,
            sample_rate = STREAM_AUDIO_SAMPLE_RATE,
            channels = STREAM_AUDIO_CHANNELS,
            "Linux PulseAudio/PipeWire .monitor 系统音频环回采集器已启动"
        );

        Ok(Self {
            rx,
            stop,
            worker_done,
            worker: Some(worker),
            source_name,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        })
    }

    /// 返回当前绑定的 `.monitor` 环回音频源名称。
    pub fn source_name(&self) -> &str {
        &self.source_name
    }
}

impl AudioCapturer for LinuxMonitorAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        match self
            .rx
            .recv_timeout(Duration::from_millis(u64::from(timeout_ms)))
        {
            Ok(frame) => Ok(Some(frame)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(AppError::Media(
                format!("Linux .monitor 音频源 {} 已断开", self.source_name),
            )),
        }
    }
}

impl Drop for LinuxMonitorAudioCapturer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let Some(handle) = self.worker.take() else {
            return;
        };

        // 有界等待采集线程自然退出：若 `.monitor` 源处于 `SUSPENDED` 态导致阻塞 `pa_simple_read`
        // 超过退避上限，则安全分离线程由其苏醒后自行调用 `pa_simple_free` 清理，确保会话退出不挂死且零 UAF。
        let deadline = Instant::now() + AUDIO_STOP_JOIN_TIMEOUT;
        let (lock, cvar) = &*self.worker_done;
        let mut finished = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while !*finished {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next_guard, wait_res) = match cvar.wait_timeout(finished, remaining) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            finished = next_guard;
            if wait_res.timed_out() {
                break;
            }
        }
        let exited = *finished;
        drop(finished);

        if exited {
            let _ = handle.join();
        } else {
            warn!(
                source = self.source_name,
                timeout_ms = AUDIO_STOP_JOIN_TIMEOUT.as_millis() as u64,
                "Linux .monitor 音频源可能处于 SUSPENDED 阻塞态，已放弃无限 join 并交由工作线程唤醒后自行释放句柄"
            );
        }
    }
}

/// 打开指定 `.monitor` 源的 `pa_simple` 48kHz 立体声低延迟录制流。
fn open_pulse_monitor_stream(
    api: &PulseSimpleApi,
    source_name: &str,
) -> Result<*mut PaSimple, AppError> {
    let app_name =
        CString::new("nndesk").map_err(|err| AppError::Media(format!("应用名非法：{err}")))?;
    let stream_name = CString::new("nndesk-system-audio")
        .map_err(|err| AppError::Media(format!("流名非法：{err}")))?;
    let dev_name =
        CString::new(source_name).map_err(|err| AppError::Media(format!("音频源名非法：{err}")))?;

    let spec = PaSampleSpec {
        format: PA_SAMPLE_FLOAT32LE,
        rate: STREAM_AUDIO_SAMPLE_RATE,
        channels: STREAM_AUDIO_CHANNELS,
    };
    let frag_bytes = (samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        SYSTEM_AUDIO_FRAME_MS,
    ) * std::mem::size_of::<f32>()) as u32;
    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: frag_bytes,
    };

    let mut pa_err: c_int = 0;
    // SAFETY: 所有 C 字符串与结构体指针在 `pa_simple_new` 调用期间均有效。
    let handle = unsafe {
        (api.pa_simple_new)(
            ptr::null(),
            app_name.as_ptr(),
            PA_STREAM_RECORD,
            dev_name.as_ptr(),
            stream_name.as_ptr(),
            &spec,
            ptr::null(),
            &attr,
            &mut pa_err,
        )
    };
    if handle.is_null() {
        return Err(AppError::Media(format!(
            "pa_simple_new 打开环回源 `{source_name}` 失败（PulseAudio 错误码：{pa_err}）"
        )));
    }
    Ok(handle)
}

/// 通过 `pactl list short sources` 枚举全部 PulseAudio / PipeWire `.monitor` 音频源。
fn list_pactl_monitor_sources() -> Vec<String> {
    let Ok(output) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let _index = cols.next()?;
            let name = cols.next()?.trim();
            if name.ends_with(".monitor") {
                Some(name.to_owned())
            } else {
                None
            }
        })
        .collect()
}

/// 通过 `pactl get-default-sink` 查询当前默认输出设备名，用于优先锁定对应 `.monitor` 源。
fn query_pactl_default_sink() -> Option<String> {
    let output = Command::new("pactl")
        .arg("get-default-sink")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sink = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sink.is_empty() { None } else { Some(sink) }
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
