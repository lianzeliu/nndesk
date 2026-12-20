//! Windows 原生 WASAPI Loopback 实时采集工作线程：
//! 协调 `win_wasapi_activate` 完成进程排除环回或端点环回初始化，运行事件驱动采集循环，
//! 执行 `AUDCLNT_BUFFERFLAGS_SILENT` 脏样本强制清零，并按 `GetBuffer` 返回的 device
//! position 与期望下一帧位置对齐时间轴（缺口插等量静音、不连续重置）。但进程环回/
//! 部分驱动的 device position 恒为 0 或造假，据此丢包曾导致彻底无声：对齐器一旦
//! 判定位置不可信即停用对齐整包直通，绝不丢弃/裁剪真实音频，宁可不精确也要出声。
//! 采集线程注册 MMCSS `Pro Audio`；静默保活两种模式都启动——保活渲染流让音频引擎
//! 持续运行、环回持续出包（静音段也有帧流向接收端），停掉它进程环回在无其他应用
//! 播放时一包都不出，接收端整段无帧。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::AppError;
use tracing::{debug, info, warn};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, S_FALSE, S_OK, WAIT_OBJECT_0},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, IMMDeviceEnumerator,
            MMDeviceEnumerator,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{
                AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
                SetEvent, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

use crate::audio::{
    OPUS_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    capture_timeline::{TimelineAlignment, WasapiTimelineAligner},
    resampler::StatefulResampler,
    samples_per_frame,
    win_wasapi_activate::{
        SilentRenderKeepAlive, WasapiSampleEncoding, init_endpoint_loopback,
        init_process_exclude_loopback, resolve_wasapi_render_endpoint,
    },
};

/// 采集工作线程有界停机等待上限。
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(500);
/// 采集侧已分帧 PCM 块队列上限（200 × 10ms = 2s）：多级小队列各自丢旧制造序号
/// 缺口是爆音主因之一，这里一次吸收数秒级编码线程抢占，宁可延迟由播放端裁剪追赶。
const MAX_QUEUED_PCM_CHUNKS: usize = 200;
/// 采集事件等待超时（10ms，与帧长同拍）：无包时醒来泵静默保活并检查停止，
/// 绝不按超时猜测补零；50ms 等待会让保活泵送与出包节奏变稀，恢复 cb445b4 前节拍。
const CAPTURE_WAIT_TIMEOUT_MS: u32 = OPUS_AUDIO_FRAME_MS as u32;

/// 采集线程向编码器交付的 10ms 48kHz 双声道浮点块。
/// `seq` 分帧时分配，丢块留缺口；`discontinuity` 表示本块前时间轴断裂，编码侧触发淡入。
pub(crate) struct CapturedPcmChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
    pub seq: u64,
    pub discontinuity: bool,
}

/// 分帧暂存状态：48kHz 双声道暂存样本、待标记的不连续、下一块序号与时间戳帧计数。
struct ChunkFramer {
    pending: Vec<f32>,
    discontinuity_pending: bool,
    next_seq: u64,
    emitted_frames_48k: u64,
    stream_epoch_us: u64,
}

/// 采集工作线程独占的 PCM 块队列及其丢弃计数，避免工作线程函数参数膨胀。
struct WasapiChunkQueue {
    tx: Sender<CapturedPcmChunk>,
    rx_for_drop: Receiver<CapturedPcmChunk>,
    dropped_chunks: Arc<AtomicU64>,
}

/// 当前生效的 WASAPI Loopback 工作模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasapiLoopbackMode {
    /// Win10 20348+ 进程树排除环回（排除当前 NNDesk 进程树音频，消除虚拟麦自激回声）。
    ProcessExcludeSelf,
    /// 常规渲染端点环回（用于指定具体输出设备或低版本系统平滑回退）。
    EndpointLoopback,
}

/// Win32 `HANDLE` 自动关闭守卫。
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 专用线程 MTA COM 守卫。
struct MtaGuard(bool);

impl Drop for MtaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// MMCSS `Pro Audio` 任务注册守卫：采集线程存活期持有，退出时 revert。
/// 注册失败只降级为普通优先级继续采集，不阻断音频链路。
struct MmcssGuard(Option<HANDLE>);

impl MmcssGuard {
    /// 把当前线程注册为 MMCSS `Pro Audio` 任务，避免被视频线程持续抢占丢包。
    fn register_pro_audio() -> Self {
        // "Pro Audio\0" 的 UTF-16 字面量，避免运行时分配。
        const PRO_AUDIO_WIDE: [u16; 10] = [
            b'P' as u16,
            b'r' as u16,
            b'o' as u16,
            b' ' as u16,
            b'A' as u16,
            b'u' as u16,
            b'd' as u16,
            b'i' as u16,
            b'o' as u16,
            0,
        ];
        let mut task_index = 0u32;
        // SAFETY: 任务名指向静态 UTF-16 字面量，task_index 为有效栈上输出参数。
        match unsafe {
            AvSetMmThreadCharacteristicsW(PCWSTR(PRO_AUDIO_WIDE.as_ptr()), &mut task_index)
        } {
            Ok(handle) => Self(Some(handle)),
            Err(err) => {
                debug!("WASAPI 采集线程注册 MMCSS Pro Audio 失败，降级普通优先级：{err}");
                Self(None)
            }
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: handle 来自本线程成功的 AvSetMmThreadCharacteristicsW 注册。
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(handle);
            }
        }
    }
}

/// Windows 原生 WASAPI Loopback 会话句柄。
pub(crate) struct WasapiLoopbackStream {
    rx: Receiver<CapturedPcmChunk>,
    stop: Arc<AtomicBool>,
    stop_event_raw: isize,
    worker: Option<JoinHandle<()>>,
    mode: WasapiLoopbackMode,
    dropped_chunks: Arc<AtomicU64>,
}

impl WasapiLoopbackStream {
    /// 启动指向默认渲染端点（`endpoint_id = None`）或指定 WASAPI Endpoint ID 的环回采集线程。
    pub fn start(
        endpoint_id: Option<&str>,
        invalidated: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|err| AppError::Media(format!("创建 WASAPI 停止事件失败：{err}")))?;
        let stop_event_raw = stop_event.0 as isize;
        let (tx, rx) = bounded::<CapturedPcmChunk>(MAX_QUEUED_PCM_CHUNKS);
        let rx_for_drop = rx.clone();
        let (init_tx, init_rx) = bounded::<Result<WasapiLoopbackMode, AppError>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let worker_queue = WasapiChunkQueue {
            tx,
            rx_for_drop,
            dropped_chunks: Arc::clone(&dropped_chunks),
        };
        let target_id = endpoint_id.map(str::to_owned);

        let worker = thread::Builder::new()
            .name("nndesk-wasapi-loopback".to_owned())
            .spawn(move || {
                // SAFETY: `stop_event_raw` 为上方新创建的手动重置事件句柄，移交工作线程独占生命周期并在退出时关闭。
                let owned_stop = OwnedHandle(HANDLE(stop_event_raw as *mut c_void));
                run_wasapi_loopback_worker(
                    target_id,
                    owned_stop,
                    stop_clone,
                    invalidated,
                    worker_queue,
                    init_tx,
                );
            })
            .map_err(|err| AppError::Media(format!("启动 WASAPI Loopback 线程失败：{err}")))?;

        match init_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(mode)) => Ok(Self {
                rx,
                stop,
                stop_event_raw,
                worker: Some(worker),
                mode,
                dropped_chunks,
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                unsafe {
                    let _ = SetEvent(HANDLE(stop_event_raw as *mut c_void));
                }
                let _ = worker.join();
                Err(AppError::Timeout(
                    "初始化 Windows WASAPI Loopback 超时".to_owned(),
                ))
            }
        }
    }

    /// 返回当前生效的环回模式。
    pub const fn mode(&self) -> WasapiLoopbackMode {
        self.mode
    }

    /// 返回 10ms PCM 块接收通道。
    pub fn receiver(&self) -> &Receiver<CapturedPcmChunk> {
        &self.rx
    }

    /// 返回采集队列满载时为保留最新音频而丢弃的旧 PCM 块累计数。
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }
}

impl Drop for WasapiLoopbackStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if !worker.is_finished() {
                unsafe {
                    let _ = SetEvent(HANDLE(self.stop_event_raw as *mut c_void));
                }
            }
            let deadline = Instant::now() + WORKER_STOP_TIMEOUT;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                warn!("WASAPI Loopback 采集线程未在有界时间内退出，已分离回收");
            }
        }
    }
}

/// 独立 MTA 线程执行 WASAPI Loopback 初始化与事件驱动采集循环（MMCSS Pro Audio 优先级）。
fn run_wasapi_loopback_worker(
    target_endpoint_id: Option<String>,
    stop_event: OwnedHandle,
    stop: Arc<AtomicBool>,
    invalidated: Arc<AtomicBool>,
    queue: WasapiChunkQueue,
    init_tx: Sender<Result<WasapiLoopbackMode, AppError>>,
) {
    // 先注册 MMCSS 再做 COM 初始化与采集循环，整个线程存活期保持 Pro Audio 优先级。
    let _mmcss = MmcssGuard::register_pro_audio();
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _mta = MtaGuard(hr == S_OK || hr == S_FALSE);
    if hr != S_OK && hr != S_FALSE {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "WASAPI Loopback 线程 CoInitializeEx(MTA) 失败：{hr:?}"
        ))));
        return;
    }

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(err) => {
                let _ = init_tx.send(Err(AppError::Media(format!(
                    "创建 IMMDeviceEnumerator 失败：{err}"
                ))));
                return;
            }
        };

    let render_endpoint =
        match resolve_wasapi_render_endpoint(&enumerator, target_endpoint_id.as_deref()) {
            Ok(dev) => dev,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };

    let capture_event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
        Ok(ev) => OwnedHandle(ev),
        Err(err) => {
            let _ = init_tx.send(Err(AppError::Media(format!(
                "创建 WASAPI 采集事件失败：{err}"
            ))));
            return;
        }
    };

    // 默认端点环回原生格式：进程排除环回实测采集 PCM 本身变质（capture wav
    // 结尾杂音），其虚拟时钟域/AUTOCONVERT SRC 再同步是头号嫌疑。
    // NNDESK_AUDIO_PROCESS_LOOPBACK=1 可切回进程排除环回做 A/B 对比；
    // 旧 NNDESK_AUDIO_FORCE_ENDPOINT_LOOPBACK 保留兼容（现为默认行为）。
    let use_process_loopback = std::env::var_os("NNDESK_AUDIO_PROCESS_LOOPBACK")
        .is_some_and(|v| v != "0" && !v.is_empty());
    let initialized = if target_endpoint_id.is_none() && use_process_loopback {
        match init_process_exclude_loopback(capture_event.0) {
            Ok(cap) => Ok((WasapiLoopbackMode::ProcessExcludeSelf, cap)),
            Err(proc_err) => {
                debug!("Process Loopback 不可用，平滑回退常规端点 Loopback：{proc_err}");
                init_endpoint_loopback(&render_endpoint, capture_event.0)
                    .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
            }
        }
    } else {
        init_endpoint_loopback(&render_endpoint, capture_event.0)
            .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
    };

    let (mode, cap) = match initialized {
        Ok(v) => v,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    // 静默保活两种模式都启动（恢复 cb445b4 前行为）：保活渲染流虽被进程排除环回
    // 排除在采集内容之外，但它让音频引擎持续运行、环回持续出包；停掉它后进程
    // 环回在无其他应用播放时一包都不出，接收端整段无帧、表现为彻底无声。
    // 保活失败不阻断采集。
    let keep_alive = match SilentRenderKeepAlive::start(&render_endpoint) {
        Ok(ka) => Some(ka),
        Err(err) => {
            debug!("未能建立 WASAPI 静默保活渲染流，静音段可能无包到达：{err}");
            None
        }
    };

    if let Err(err) = unsafe { cap.audio_client.Start() } {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "启动 WASAPI Loopback 流失败：{err}"
        ))));
        return;
    }

    info!(
        ?mode,
        src_rate = cap.src_rate,
        src_channels = cap.src_channels,
        encoding = ?cap.encoding,
        "Windows 原生 WASAPI Loopback 采集流已就绪"
    );
    let _ = init_tx.send(Ok(mode));

    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        OPUS_AUDIO_FRAME_MS,
    );
    let mut resampler = StatefulResampler::new(
        cap.src_rate,
        cap.src_channels,
        STREAM_AUDIO_SAMPLE_RATE,
        usize::from(STREAM_AUDIO_CHANNELS),
    );
    let mut raw_f32 = Vec::with_capacity(frame_samples * 2);
    let mut resampled = Vec::with_capacity(frame_samples * 2);
    let mut framer = ChunkFramer {
        pending: Vec::with_capacity(frame_samples * 4),
        discontinuity_pending: false,
        next_seq: 0,
        emitted_frames_48k: 0,
        stream_epoch_us: now_unix_micros(),
    };
    // 时间轴对齐只认 GetBuffer 返回的 device position，不再用时钟/墙钟猜测缺口。
    let mut aligner = WasapiTimelineAligner::new(cap.src_rate);
    let mut position_untrusted_logged = false;

    while !stop.load(Ordering::Acquire) {
        // 无包时最多等一帧时长（10ms）醒来泵保活/检查停止；超时绝不补零——
        // 迟到包拼在假静音之后会重复计入时间轴，正是旧版持续爆音的根源。
        let _wait_rc = unsafe { WaitForSingleObject(capture_event.0, CAPTURE_WAIT_TIMEOUT_MS) };
        if stop.load(Ordering::Acquire)
            || unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0
        {
            break;
        }

        if let Some(ka) = &keep_alive
            && let Err(err) = ka.pump_silence()
            && err.code() == AUDCLNT_E_DEVICE_INVALIDATED
        {
            invalidated.store(true, Ordering::Release);
            break;
        }

        loop {
            let packet_frames = match unsafe { cap.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) => {
                    if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        invalidated.store(true, Ordering::Release);
                    }
                    warn!("WASAPI GetNextPacketSize 异常，触发热重绑：{err}");
                    stop.store(true, Ordering::Release);
                    break;
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            let mut device_position: u64 = 0;
            if let Err(err) = unsafe {
                cap.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    Some(&mut device_position),
                    None,
                )
            } {
                if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    invalidated.store(true, Ordering::Release);
                }
                stop.store(true, Ordering::Release);
                break;
            }

            let discontinuity_flag = (flags
                & ((AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)
                    | (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)))
                != 0;
            let alignment =
                aligner.on_packet(device_position, u64::from(num_frames), discontinuity_flag);
            if aligner.position_untrusted() && !position_untrusted_logged {
                position_untrusted_logged = true;
                warn!(
                    device_position,
                    num_frames,
                    "WASAPI device position 不可信（恒零/倒退/推进不符），已停用时间轴对齐整包直通"
                );
            }
            match alignment {
                TimelineAlignment::ResetDiscontinuity => {
                    framer.discontinuity_pending = true;
                    let count = aligner.discontinuity_count();
                    if count == 1 || count.is_multiple_of(100) {
                        warn!(
                            discontinuity_count = count,
                            "WASAPI 时间轴不连续（驱动标志或超限缺口），已重置期望并标记淡入"
                        );
                    }
                }
                TimelineAlignment::InsertSilence { src_frames } => {
                    // 包前存在真实缺口：在本包样本之前插入等量静音（换算到 48kHz 双声道），
                    // 时间轴精确对齐，不多不少。
                    let silence_frames_48k = (src_frames
                        .saturating_mul(u64::from(STREAM_AUDIO_SAMPLE_RATE))
                        + u64::from(cap.src_rate) / 2)
                        / u64::from(cap.src_rate.max(1));
                    let silence_samples =
                        (silence_frames_48k as usize) * usize::from(STREAM_AUDIO_CHANNELS);
                    framer
                        .pending
                        .resize(framer.pending.len() + silence_samples, 0.0);
                }
                TimelineAlignment::Aligned => {}
            }

            if num_frames > 0 {
                let total_src_samples = (num_frames as usize) * cap.src_channels;
                raw_f32.clear();
                let is_silent =
                    (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                if is_silent {
                    // 命中 AUDCLNT_BUFFERFLAGS_SILENT 时驱动缓冲可能残留陈旧音频，强制写精确 0.0。
                    raw_f32.resize(total_src_samples, 0.0);
                } else {
                    decode_wasapi_buffer_to_f32(
                        data_ptr,
                        total_src_samples,
                        cap.encoding,
                        &mut raw_f32,
                    );
                }
                let _ = unsafe { cap.capture_client.ReleaseBuffer(num_frames) };

                if raw_f32.is_empty() {
                    continue;
                }
                resampler.process(&raw_f32, &mut resampled);
                framer.pending.extend_from_slice(&resampled);
                if !drain_pending_chunks(&mut framer, frame_samples, &queue) {
                    stop.store(true, Ordering::Release);
                    break;
                }
            } else {
                let _ = unsafe { cap.capture_client.ReleaseBuffer(0) };
                // 0 帧包也可能刚插入了缺口静音，顺手分帧发出。
                if !drain_pending_chunks(&mut framer, frame_samples, &queue) {
                    stop.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }

    let dropped = queue.dropped_chunks.load(Ordering::Relaxed);
    let discontinuities = aligner.discontinuity_count();
    if dropped > 0 || discontinuities > 0 {
        info!(
            dropped_chunks = dropped,
            discontinuity_count = discontinuities,
            "WASAPI Loopback 采集结束统计（队列满丢块 / 时间轴不连续）"
        );
    }
    unsafe {
        let _ = cap.audio_client.Stop();
    }
}

/// 将 WASAPI 原始字节缓冲安全解码为 `f32` 样本并清零异常非有限浮点数。
fn decode_wasapi_buffer_to_f32(
    data_ptr: *const u8,
    total_samples: usize,
    encoding: WasapiSampleEncoding,
    out: &mut Vec<f32>,
) {
    out.reserve(total_samples);
    match encoding {
        WasapiSampleEncoding::Float32 => {
            let f_ptr = data_ptr.cast::<f32>();
            for i in 0..total_samples {
                let v = unsafe { ptr::read_unaligned(f_ptr.add(i)) };
                out.push(if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        }
        WasapiSampleEncoding::Pcm16 => {
            let i_ptr = data_ptr.cast::<i16>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(f32::from(s) / f32::from(i16::MAX));
            }
        }
        WasapiSampleEncoding::Pcm24Packed => {
            // 24-bit 小端紧凑有符号整数：符号扩展至 32-bit 后按 `2^23 - 1` 归一化。
            for i in 0..total_samples {
                let off = i * 3;
                let b0 = unsafe { *data_ptr.add(off) };
                let b1 = unsafe { *data_ptr.add(off + 1) };
                let b2 = unsafe { *data_ptr.add(off + 2) };
                let raw = ((i32::from(b2 as i8)) << 16) | (i32::from(b1) << 8) | i32::from(b0);
                out.push(((raw as f64) / 8_388_607.0).clamp(-1.0, 1.0) as f32);
            }
        }
        WasapiSampleEncoding::Pcm32 | WasapiSampleEncoding::Pcm24In32 => {
            let i_ptr = data_ptr.cast::<i32>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(((s as f64) / f64::from(i32::MAX)).clamp(-1.0, 1.0) as f32);
            }
        }
    }
}

/// 丢块计数并限频告警：每累计丢 100 块 warn 一次，避免刷屏又不让丢块隐形。
fn note_dropped_chunk(dropped_chunks: &AtomicU64) {
    let total = dropped_chunks.fetch_add(1, Ordering::Relaxed) + 1;
    if total.is_multiple_of(100) {
        warn!(
            dropped_chunks = total,
            "WASAPI 采集队列满丢块累计（序号缺口已透传，接收端 PLC 隐藏）"
        );
    }
}

/// 从暂存缓冲按 `10ms` 定长切片发送到有界通道；时间戳由单调采样帧计数线性推进，
/// 消除调度唤醒抖动导致的突发墙钟时间戳；消费端断开时返回 `false`。
/// 块序号在分帧时分配，丢弃的最旧块与投递失败的新块都留下序号缺口。
fn drain_pending_chunks(
    framer: &mut ChunkFramer,
    frame_samples: usize,
    queue: &WasapiChunkQueue,
) -> bool {
    let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
    while framer.pending.len() >= frame_samples {
        let samples: Vec<f32> = framer.pending.drain(..frame_samples).collect();
        let delta_us = framer.emitted_frames_48k.saturating_mul(1_000_000)
            / u64::from(STREAM_AUDIO_SAMPLE_RATE);
        let timestamp_us = framer.stream_epoch_us.saturating_add(delta_us);
        framer.emitted_frames_48k = framer
            .emitted_frames_48k
            .saturating_add(frames_per_chunk as u64);
        let seq = framer.next_seq;
        framer.next_seq = framer.next_seq.wrapping_add(1);
        let discontinuity = framer.discontinuity_pending;
        framer.discontinuity_pending = false;
        let mut chunk = CapturedPcmChunk {
            samples,
            timestamp_us,
            seq,
            discontinuity,
        };
        let mut delivered = false;
        // 队列满时丢弃最旧块并重试当前新鲜块；极端并发仍无法投递时显式计数，
        // 绝不静默丢新块或把队列积压转嫁给编码器。被丢块的序号缺口透传到接收端。
        for _ in 0..(MAX_QUEUED_PCM_CHUNKS + 2) {
            match queue.tx.try_send(chunk) {
                Ok(()) => {
                    delivered = true;
                    break;
                }
                Err(TrySendError::Full(returned)) => {
                    chunk = returned;
                    if queue.rx_for_drop.try_recv().is_ok() {
                        note_dropped_chunk(&queue.dropped_chunks);
                    }
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        if !delivered {
            note_dropped_chunk(&queue.dropped_chunks);
            if discontinuity {
                // 不连续标记随块被丢弃时保留到下一块，淡入不丢失。
                framer.discontinuity_pending = true;
            }
        }
    }
    true
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
