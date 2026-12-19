//! Windows 原生 WASAPI Loopback 实时采集工作线程：
//! 协调 `win_wasapi_activate` 完成进程排除环回或端点环回初始化，运行事件驱动循环，
//! 执行 `AUDCLNT_BUFFERFLAGS_SILENT` 脏样本强制清零与静默保活泵送。
//!
//! 节奏约束（见 `send_pacing`）：时间线所有权在发送泵——泵严格按 20ms 节拍
//! 发包、无帧补静音。采集层严禁再补静音（真静音补帧或设备位置间隙补帧），
//! 否则同一段空洞被补两次、时间线被拉长、延迟单调累积；采集层只交付
//! 真实包。采集线程以 MMCSS「Pro Audio」高优先级
//! 运行，避免被视频编码等负载延迟唤醒超过 40ms 环形缓冲导致驱动覆盖数据。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
            AUDCLNT_E_DEVICE_INVALIDATED, IMMDeviceEnumerator, MMDeviceEnumerator,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{
                AVRT_PRIORITY_HIGH, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
                AvSetMmThreadPriority, CreateEventW, SetEvent, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

use crate::audio::{
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, SYSTEM_AUDIO_FRAME_MS,
    resampler::StatefulResampler,
    samples_per_frame,
    win_wasapi_activate::{
        SilentRenderKeepAlive, WasapiSampleEncoding, init_endpoint_loopback,
        init_process_exclude_loopback, resolve_wasapi_render_endpoint,
    },
};

/// 采集工作线程有界停机等待上限。
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(500);
/// 采集侧已分帧 PCM 块队列上限（16 × 20ms = 320ms）。
/// 队列只在消费端（编码+发送）停滞时才积压；容量须能吸收发送侧
/// 数十毫秒抖动，否则满队列丢弃的真实帧在序号上不留缺口、接收端
/// 无法用 FEC/PLC 救援，波形硬拼接即爆音。320ms 上界防停滞时
/// 无限堆延迟。
const MAX_QUEUED_PCM_CHUNKS: usize = 16;
/// 零包看门狗周期：采集流已就绪却 10 秒无包是保活失效的直接证据，
/// 必须 warn，不得静默（无周期诊断日志）。
const ZERO_PACKET_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);

/// 采集线程向编码器交付的 10ms 48kHz 双声道浮点块。
pub(crate) struct CapturedPcmChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
    /// 采集序号：分帧时分配，队列满丢弃与驱动不连续缺失的帧都
    /// 消耗序号，使丢帧在发送线上留缺口供接收端 PLC 平滑隐藏，
    /// 而非前后帧硬拼接（旧行为序号连续、接收端无从救援）。
    pub seq: u32,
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

/// MMCSS「Pro Audio」线程特性守卫：采集线程以高优先级运行并在退出时还原。
///
/// 设计意图：WASAPI 环形缓冲仅 40ms，采集线程若以普通优先级被视频编码等负载
/// 延迟唤醒超过缓冲时长，驱动将覆盖未读数据（置 DATA_DISCONTINUITY），
/// 表现为与网络无关的卡顿拼接。注册失败不阻断采集，仅失去优先级保障。
struct MmcssGuard(Option<HANDLE>);

impl MmcssGuard {
    /// 为当前线程注册 MMCSS「Pro Audio」特性并提升至高优先级。
    fn register_pro_audio() -> Self {
        let task_name: Vec<u16> = "Pro Audio"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut task_index: u32 = 0;
        match unsafe {
            AvSetMmThreadCharacteristicsW(PCWSTR(task_name.as_ptr()), &raw mut task_index)
        } {
            Ok(handle) => {
                if let Err(err) = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) } {
                    debug!("设置 WASAPI 采集线程 MMCSS 高优先级失败：{err}");
                }
                Self(Some(handle))
            }
            Err(err) => {
                debug!("注册 WASAPI 采集线程 MMCSS 特性失败，继续以普通优先级运行：{err}");
                Self(None)
            }
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(handle);
            }
        }
    }
}

/// 零包看门狗计数（按区间统计，周期核对后清零）。
#[derive(Clone, Copy, Default)]
struct ZeroPacketWatchdog {
    /// 收到的数据包数（为零即触发 warn）。
    packets: u64,
    /// 事件唤醒但无包可读的次数（零包 warn 的附带定位字段）。
    spurious_wakeups: u64,
    /// 等待事件超时的次数（零包 warn 的附带定位字段）。
    wait_timeouts: u64,
}

/// Windows 原生 WASAPI Loopback 会话句柄。
pub(crate) struct WasapiLoopbackStream {
    rx: Receiver<CapturedPcmChunk>,
    stop: Arc<AtomicBool>,
    stop_event_raw: isize,
    worker: Option<JoinHandle<()>>,
    mode: WasapiLoopbackMode,
}

impl WasapiLoopbackStream {
    /// 启动指向默认渲染端点（`endpoint_id = None`）或指定 WASAPI Endpoint ID 的环回采集线程。
    ///
    /// 约束：初始化等待上限 2 秒；超时后只再有界等待采集线程退出
    /// （`WORKER_STOP_TIMEOUT`），仍未退出则分离（detach）该线程并返回
    /// `Timeout` 让上层重试——无界 `join` 会把调用方（发送泵）一并卡死。
    /// 分离的线程已收到 stop 置位，初始化一旦返回便会在进入采集循环前退出。
    pub fn start(
        endpoint_id: Option<&str>,
        invalidated: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|err| AppError::Media(format!("创建 WASAPI 停止事件失败：{err}")))?;
        let stop_event_raw = stop_event.0 as isize;
        let (tx, rx) = bounded::<CapturedPcmChunk>(MAX_QUEUED_PCM_CHUNKS);
        let (init_tx, init_rx) = bounded::<Result<WasapiLoopbackMode, AppError>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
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
                    tx,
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
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                warn!("初始化 Windows WASAPI Loopback 超时（2 秒），有界等待采集线程退出");
                stop.store(true, Ordering::Release);
                if !worker.is_finished() {
                    unsafe {
                        let _ = SetEvent(HANDLE(stop_event_raw as *mut c_void));
                    }
                }
                if !join_worker_bounded(worker, WORKER_STOP_TIMEOUT) {
                    warn!(
                        "WASAPI Loopback 采集线程初始化超时后未在有界时间内退出，已分离（detach）并返回超时让上层重试"
                    );
                }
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

/// 有界等待采集线程退出：期限内退出则 `join` 回收并返回 `true`，
/// 超时则 drop 句柄分离（detach）线程并返回 `false`，绝不无界阻塞调用方。
///
/// 约束：调用前须已置位 stop 并触发停止事件，分离的线程在当前阻塞点
/// 返回后会自行退出并关闭其独占的停止事件句柄，不泄漏句柄所有权。
fn join_worker_bounded(worker: JoinHandle<()>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    if worker.is_finished() {
        let _ = worker.join();
        true
    } else {
        // 不 join、任 JoinHandle 在函数返回时被 drop 即 detach：
        // 线程继续运行至 stop 生效后自行退出。
        false
    }
}

/// 独立 MTA 线程执行 WASAPI Loopback 初始化、静默保活与 10ms 连续采集循环。
///
/// 失败可见性约束：保活建立失败、保活泵送失败（限频）、`GetBuffer` 失败、
/// 看门狗周期零包都必须留 `warn`，不得静默吞错——保活死或采集零包时
/// 静音段无包可发，整场无声且无日志将无从定位。循环退出以 `info`
/// 记录原因（stop / device_invalidated / 具体错误）。
fn run_wasapi_loopback_worker(
    target_endpoint_id: Option<String>,
    stop_event: OwnedHandle,
    stop: Arc<AtomicBool>,
    invalidated: Arc<AtomicBool>,
    tx: Sender<CapturedPcmChunk>,
    init_tx: Sender<Result<WasapiLoopbackMode, AppError>>,
) {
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

    let keep_alive = match SilentRenderKeepAlive::start(&render_endpoint) {
        Ok(ka) => Some(ka),
        Err(err) => {
            warn!(
                "未能建立 WASAPI 静默保活渲染流：静音段环回可能零包、整场无声（发送泵补静音只能兜底时间线）：{err}"
            );
            None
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

    let initialized = if target_endpoint_id.is_none() {
        match init_process_exclude_loopback(capture_event.0) {
            Ok(cap) => Ok((WasapiLoopbackMode::ProcessExcludeSelf, cap)),
            Err(proc_err) => {
                info!("ProcessExclude Loopback 不可用，回退 EndpointLoopback 采集路径：{proc_err}");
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
        device_period_ms = cap.device_period_ms,
        "Windows 原生 WASAPI Loopback 采集流已就绪"
    );
    let _ = init_tx.send(Ok(mode));

    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        SYSTEM_AUDIO_FRAME_MS,
    );
    let mut resampler = StatefulResampler::new(
        cap.src_rate,
        cap.src_channels,
        STREAM_AUDIO_SAMPLE_RATE,
        usize::from(STREAM_AUDIO_CHANNELS),
    );
    let mut raw_f32 = Vec::with_capacity(frame_samples * 2);
    let mut resampled = Vec::with_capacity(frame_samples * 2);
    let mut pending = Vec::with_capacity(frame_samples * 4);
    let mut watchdog = ZeroPacketWatchdog::default();
    // 采集序号与驱动位置跟踪：丢帧/不连续必须在序号上留缺口。
    let mut next_chunk_seq: u32 = 1;
    let mut expected_device_position: Option<u64> = None;
    let mut dropped_chunks_total: u64 = 0;
    let mut discontinuity_total: u64 = 0;
    let mut watchdog_deadline = Instant::now() + ZERO_PACKET_WATCHDOG_INTERVAL;
    // 循环退出原因：默认外部 stop，失效/错误路径在 break 前覆盖，退出时 info 记录。
    let mut exit_reason = "stop";
    // 静默保活泵送失败限频状态：每 10 秒最多一条 warn，期间失败次数累计上报。
    let mut keep_alive_last_warn: Option<Instant> = None;
    let mut keep_alive_suppressed_errors: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let wait_rc = unsafe { WaitForSingleObject(capture_event.0, 10) };
        if stop.load(Ordering::Acquire)
            || unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0
        {
            break;
        }
        if wait_rc != WAIT_OBJECT_0 {
            watchdog.wait_timeouts += 1;
        }

        if let Some(ka) = &keep_alive
            && let Err(err) = ka.pump_silence()
        {
            if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                invalidated.store(true, Ordering::Release);
                exit_reason = "device_invalidated";
                break;
            }
            // 非失效错误不得静默忽略：保活泵送持续失败 = 静音段环回零包 =
            // 整场无声。限频 warn（10 秒一条）并累计被抑制的失败次数。
            keep_alive_suppressed_errors += 1;
            let now = Instant::now();
            if keep_alive_last_warn
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(10))
            {
                warn!(
                    hresult = format!("{:#010x}", err.code().0 as u32),
                    suppressed_errors = keep_alive_suppressed_errors,
                    "WASAPI 静默保活 pump_silence 失败（限频输出）：保活失效时静音段可能零包、整场无声：{err}"
                );
                keep_alive_last_warn = Some(now);
                keep_alive_suppressed_errors = 0;
            }
        }

        let mut captured_any = false;
        loop {
            let packet_frames = match unsafe { cap.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) => {
                    let device_invalidated = err.code() == AUDCLNT_E_DEVICE_INVALIDATED;
                    if device_invalidated {
                        invalidated.store(true, Ordering::Release);
                        exit_reason = "device_invalidated";
                    } else {
                        exit_reason = "get_next_packet_size_error";
                    }
                    warn!(
                        hresult = format!("{:#010x}", err.code().0 as u32),
                        device_invalidated, "WASAPI GetNextPacketSize 异常，触发热重绑：{err}"
                    );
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
                    Some(&raw mut device_position),
                    None,
                )
            } {
                let device_invalidated = err.code() == AUDCLNT_E_DEVICE_INVALIDATED;
                if device_invalidated {
                    invalidated.store(true, Ordering::Release);
                    exit_reason = "device_invalidated";
                } else {
                    exit_reason = "get_buffer_error";
                }
                warn!(
                    hresult = format!("{:#010x}", err.code().0 as u32),
                    device_invalidated,
                    packet_frames,
                    "WASAPI GetBuffer 失败，停止采集并触发热重绑：{err}"
                );
                stop.store(true, Ordering::Release);
                break;
            }

            if num_frames > 0 {
                captured_any = true;
                watchdog.packets += 1;
                // 数据不连续（驱动覆盖/时间线断裂）：按设备位置差估算
                // 缺失帧数并跳过对应采集序号，接收端以 PLC 外推波形
                // 平滑隐藏；旧行为忽略标志与位置，缺口被硬拼接爆音。
                let discontinuity =
                    (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0;
                if let Some(expected) = expected_device_position
                    && (discontinuity || device_position > expected)
                {
                    let gap_frames = device_position.saturating_sub(expected);
                    let frames_per_chunk =
                        (u64::from(cap.src_rate) * u64::from(SYSTEM_AUDIO_FRAME_MS) / 1000).max(1);
                    let missing_chunks = if discontinuity {
                        (gap_frames / frames_per_chunk).max(1)
                    } else {
                        gap_frames / frames_per_chunk
                    };
                    if missing_chunks > 0 {
                        discontinuity_total = discontinuity_total.saturating_add(1);
                        next_chunk_seq =
                            next_chunk_seq.wrapping_add(missing_chunks.min(250) as u32);
                        warn!(
                            missing_chunks,
                            discontinuity_total,
                            "WASAPI 环回数据不连续，采集序号跳过缺失帧供接收端 PLC 隐藏"
                        );
                    }
                }
                expected_device_position =
                    Some(device_position.saturating_add(u64::from(num_frames)));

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

                resampler.process(&raw_f32, &mut resampled);
                pending.extend_from_slice(&resampled);
                if !drain_pending_chunks(
                    &mut pending,
                    frame_samples,
                    &tx,
                    &mut next_chunk_seq,
                    &mut dropped_chunks_total,
                ) {
                    exit_reason = "receiver_disconnected";
                    stop.store(true, Ordering::Release);
                    break;
                }
            } else {
                let _ = unsafe { cap.capture_client.ReleaseBuffer(0) };
            }
        }

        // 无包时不补静音：真静音空洞由发送泵按 20ms 节拍补帧，
        // 采集层补帧会与泵层重复、把时间线拉长。
        if !captured_any && wait_rc == WAIT_OBJECT_0 {
            watchdog.spurious_wakeups += 1;
        }

        if Instant::now() >= watchdog_deadline {
            if watchdog.packets == 0 {
                warn!(
                    wait_timeouts = watchdog.wait_timeouts,
                    spurious_wakeups = watchdog.spurious_wakeups,
                    keep_alive_present = keep_alive.is_some(),
                    "WASAPI 环回采集最近 10 秒零包：采集流已就绪但无数据包（静默保活可能已失效或端点无渲染活动），静音段将整场无声"
                );
            }
            watchdog = ZeroPacketWatchdog::default();
            watchdog_deadline = Instant::now() + ZERO_PACKET_WATCHDOG_INTERVAL;
        }
    }

    info!(
        exit_reason,
        device_invalidated = invalidated.load(Ordering::Acquire),
        ?mode,
        "WASAPI 环回采集循环退出"
    );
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
        WasapiSampleEncoding::Pcm32 => {
            let i_ptr = data_ptr.cast::<i32>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(((s as f64) / f64::from(i32::MAX)).clamp(-1.0, 1.0) as f32);
            }
        }
    }
}

/// 从暂存缓冲按 `10ms` 定长切片发送到有界通道；消费端断开时返回 `false`。
///
/// 约束：
/// - 队列满时丢弃新块以保低延迟；
/// - 一次排空多块时按积压帧数回溯时间戳，避免整簇帧共用同一时刻戳。
fn drain_pending_chunks(
    pending: &mut Vec<f32>,
    frame_samples: usize,
    tx: &Sender<CapturedPcmChunk>,
    next_seq: &mut u32,
    dropped_total: &mut u64,
) -> bool {
    while pending.len() >= frame_samples {
        let samples: Vec<f32> = pending.drain(..frame_samples).collect();
        let queued_behind = (pending.len() / frame_samples) as u64;
        let chunk = CapturedPcmChunk {
            samples,
            timestamp_us: now_unix_micros()
                .saturating_sub(queued_behind * u64::from(SYSTEM_AUDIO_FRAME_MS) * 1000),
            seq: *next_seq,
        };
        *next_seq = next_seq.wrapping_add(1);
        match tx.try_send(chunk) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                // 丢弃块已消耗序号，线上留缺口供 PLC；计数限频日志，
                // 静默丢帧曾让偶发爆音在日志里完全不可见。
                *dropped_total = dropped_total.saturating_add(1);
                if *dropped_total == 1 || (*dropped_total).is_multiple_of(50) {
                    warn!(
                        dropped_chunks_total = *dropped_total,
                        "WASAPI 环回采集队列满丢弃真实帧（序号已留缺口供 PLC）"
                    );
                }
            }
            Err(TrySendError::Disconnected(_)) => return false,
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
