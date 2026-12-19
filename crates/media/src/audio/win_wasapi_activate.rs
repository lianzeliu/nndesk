//! Windows WASAPI 渲染端点解析、静默保活流（`SilentRenderKeepAlive`）与
//! Win10 Build 20348+ `ActivateAudioInterfaceAsync` 进程树排除环回激活器。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    mem,
    os::windows::ffi::OsStrExt,
    ptr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use windows::{
    Win32::{
        Foundation::{E_NOINTERFACE, E_POINTER, HANDLE, S_OK},
        Media::Audio::{
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
            AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
            IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX,
            WAVEFORMATEXTENSIBLE, eConsole, eRender,
        },
        System::Com::{CLSCTX_ALL, CoTaskMemFree},
    },
    core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR},
};

use crate::audio::{STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE};

/// `WAVE_FORMAT_IEEE_FLOAT` 标准常量（`0x0003`）。
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
/// `WAVE_FORMAT_EXTENSIBLE` 标准常量（`0xFFFE`）。
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` GUID。
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_PCM` GUID。
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
/// COM `VT_BLOB` 变体类型编码（`65`）。
const VT_BLOB_TAG: u16 = 65;
/// WASAPI 共享模式环形缓冲时长（40ms = 400,000 × 100ns）。
pub(crate) const HNS_BUFFER_DURATION_40MS: i64 = 400_000;
/// Process Loopback 异步激活有界等待上限。
const ACTIVATE_ASYNC_TIMEOUT: Duration = Duration::from_millis(800);

#[link(name = "mmdevapi")]
unsafe extern "system" {
    fn ActivateAudioInterfaceAsync(
        device_interface_path: PCWSTR,
        riid: *const GUID,
        activation_params: *const RawPropVariantBlob,
        completion_handler: *mut c_void,
        activation_operation: *mut *mut c_void,
    ) -> HRESULT;
}

/// 标准 Win32 `PROPVARIANT` 的 `VT_BLOB` 二进制兼容内存布局。
#[repr(C)]
struct RawPropVariantBlob {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    cb_size: u32,
    p_blob_data: *const u8,
}

/// WASAPI 底层样本编码格式（全面覆盖 16/24/32-bit 整型与 32-bit 浮点设备）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WasapiSampleEncoding {
    Float32,
    Pcm16,
    Pcm24Packed,
    Pcm32,
}

/// 已激活并完成 `Initialize` + `SetEventHandle` 的捕获客户端组。
pub(crate) struct ActivatedLoopbackCapture {
    pub audio_client: IAudioClient,
    pub capture_client: IAudioCaptureClient,
    pub src_rate: u32,
    pub src_channels: usize,
    pub encoding: WasapiSampleEncoding,
    /// 设备默认周期（毫秒，向上取整）；查询失败为 `None`，仅作诊断日志。
    pub device_period_ms: Option<u64>,
}

/// 查询音频客户端设备默认周期并换算为毫秒（向上取整）；失败返回 `None` 不阻断采集。
fn query_device_period_ms(audio_client: &IAudioClient) -> Option<u64> {
    let mut default_period_hns: i64 = 0;
    let mut minimum_period_hns: i64 = 0;
    unsafe {
        audio_client.GetDevicePeriod(
            Some(&raw mut default_period_hns),
            Some(&raw mut minimum_period_hns),
        )
    }
    .ok()?;
    if default_period_hns <= 0 {
        return None;
    }
    // 周期单位为 100ns，向上取整为毫秒。
    Some(((default_period_hns as u64) + 9_999) / 10_000)
}

pub(crate) use crate::audio::win_wasapi_keepalive::SilentRenderKeepAlive;

/// `ActivateAudioInterfaceAsync` 异步完成回调 COM 对象（实现 `IAgileObject` 支持跨套间自由回调）。
#[repr(C)]
struct ActivateCompletionCom {
    vtbl: *const ActivateCompletionVtbl,
    refs: AtomicU32,
    state: Arc<(Mutex<Option<HRESULT>>, Condvar)>,
}

#[repr(C)]
struct ActivateCompletionVtbl {
    base: IUnknown_Vtbl,
    activate_completed: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

const IID_ACTIVATE_COMPLETION_HANDLER: GUID =
    GUID::from_u128(0x41d949ab_9862_444a_80f6_c261334da5eb);
const IID_AGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

static ACTIVATE_COMPLETION_VTBL: ActivateCompletionVtbl = ActivateCompletionVtbl {
    base: IUnknown_Vtbl {
        QueryInterface: completion_qi,
        AddRef: completion_add_ref,
        Release: completion_release,
    },
    activate_completed: completion_activate_completed,
};

/// 实现完成处理器 `QueryInterface`：响应 `IUnknown`、`IAgileObject` 与 `IActivateAudioInterfaceCompletionHandler`。
unsafe extern "system" fn completion_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let req = unsafe { *iid };
    if req == IUnknown::IID || req == IID_ACTIVATE_COMPLETION_HANDLER || req == IID_AGILE_OBJECT {
        unsafe {
            *out = this;
            let _ = completion_add_ref(this);
        }
        S_OK
    } else {
        unsafe { *out = ptr::null_mut() };
        E_NOINTERFACE
    }
}

/// 原子递增 COM 引用计数。
unsafe extern "system" fn completion_add_ref(this: *mut c_void) -> u32 {
    let obj = unsafe { &*this.cast::<ActivateCompletionCom>() };
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

/// 原子递减 COM 引用计数，归零时安全回收堆内存。
unsafe extern "system" fn completion_release(this: *mut c_void) -> u32 {
    let prev = unsafe {
        (*this.cast::<ActivateCompletionCom>())
            .refs
            .fetch_sub(1, Ordering::Release)
    };
    let rem = prev.saturating_sub(1);
    if rem == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this.cast::<ActivateCompletionCom>())) };
    }
    rem
}

/// 接收 WASAPI 异步激活完成信号并唤醒等待者。
unsafe extern "system" fn completion_activate_completed(
    this: *mut c_void,
    _operation: *mut c_void,
) -> HRESULT {
    if !this.is_null() {
        let obj = unsafe { &*this.cast::<ActivateCompletionCom>() };
        let (lock, cvar) = &*obj.state;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some(S_OK);
        cvar.notify_all();
    }
    S_OK
}

/// 解析目标渲染端点 `IMMDevice`（严格限定 `eRender` 输出方向，绝不回退打开物理麦克风）。
pub(crate) fn resolve_wasapi_render_endpoint(
    enumerator: &IMMDeviceEnumerator,
    endpoint_id: Option<&str>,
) -> Result<IMMDevice, AppError> {
    if let Some(id) = endpoint_id {
        let wide: Vec<u16> = std::ffi::OsStr::new(id)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        return unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.map_err(|err| {
            AppError::NotFound(format!("未找到指定 WASAPI 输出端点 `{id}`：{err}"))
        });
    }
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|err| {
        AppError::NotFound(format!(
            "本机无可用默认音频播放输出端点（已拒绝回退麦克风）：{err}"
        ))
    })
}

/// 通过 `IMMDevice::Activate` 原始虚表激活 `IAudioClient`。
pub(crate) fn activate_audio_client_on_device(
    device: &IMMDevice,
) -> Result<IAudioClient, AppError> {
    let mut raw_client: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        (Interface::vtable(device).Activate)(
            Interface::as_raw(device),
            &IAudioClient::IID,
            CLSCTX_ALL,
            ptr::null(),
            &mut raw_client,
        )
    };
    hr.ok()
        .map_err(|err| AppError::Media(format!("IMMDevice::Activate(IAudioClient) 失败：{err}")))?;
    if raw_client.is_null() {
        return Err(AppError::Media(
            "Activate 返回空 IAudioClient 指针".to_owned(),
        ));
    }
    Ok(unsafe { IAudioClient::from_raw(raw_client) })
}

/// 在 Windows 10 Build 20348+ 上通过 `ActivateAudioInterfaceAsync` 创建排除当前进程树的环回流。
pub(crate) fn init_process_exclude_loopback(
    capture_event: HANDLE,
) -> Result<ActivatedLoopbackCapture, AppError> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let prop = RawPropVariantBlob {
        vt: VT_BLOB_TAG,
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        cb_size: mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        p_blob_data: (&raw const params).cast::<u8>(),
    };

    let state = Arc::new((Mutex::new(None::<HRESULT>), Condvar::new()));
    let handler_ptr = Box::into_raw(Box::new(ActivateCompletionCom {
        vtbl: &ACTIVATE_COMPLETION_VTBL,
        refs: AtomicU32::new(1),
        state: Arc::clone(&state),
    }));
    let mut op_raw: *mut c_void = ptr::null_mut();
    let async_hr = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            &raw const prop,
            handler_ptr.cast::<c_void>(),
            &mut op_raw,
        )
    };
    unsafe {
        let _ = completion_release(handler_ptr.cast::<c_void>());
    }
    async_hr.ok().map_err(|err| {
        AppError::Media(format!(
            "ActivateAudioInterfaceAsync(ProcessLoopback) 失败：{err}"
        ))
    })?;
    if op_raw.is_null() {
        return Err(AppError::Media(
            "ProcessLoopback 返回空异步操作句柄".to_owned(),
        ));
    }
    let operation = unsafe {
        windows::Win32::Media::Audio::IActivateAudioInterfaceAsyncOperation::from_raw(op_raw)
    };

    let (lock, cvar) = &*state;
    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    let deadline = Instant::now() + ACTIVATE_ASYNC_TIMEOUT;
    while guard.is_none() {
        let now = Instant::now();
        if now >= deadline {
            return Err(AppError::Timeout(
                "等待 ProcessLoopback 激活超时".to_owned(),
            ));
        }
        let (next, _) = cvar
            .wait_timeout(guard, deadline.saturating_duration_since(now))
            .unwrap_or_else(|p| p.into_inner());
        guard = next;
    }
    drop(guard);

    let mut activate_hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut activate_hr, &mut unk) }
        .map_err(|err| AppError::Media(format!("GetActivateResult 调用失败：{err}")))?;
    activate_hr
        .ok()
        .map_err(|err| AppError::Media(format!("ProcessLoopback 激活结果失败：{err}")))?;
    let audio_client: IAudioClient = unk
        .ok_or_else(|| AppError::Media("ProcessLoopback 激活接口为空".to_owned()))?
        .cast()
        .map_err(|err| AppError::Media(format!("转换 ProcessLoopback IAudioClient 失败：{err}")))?;

    let target_fmt = build_float32_48k_stereo_waveformat();
    // 不加 AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY：该标志选的是
    // 低质量采样率转换（省 CPU），端点 44.1kHz 时转 48kHz 的混叠
    // 听感即高频杂音/爆音；缺省走高品质 SRC，与端点环回本地
    // sinc 路径音质对齐。
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            HNS_BUFFER_DURATION_40MS,
            0,
            &raw const target_fmt,
            None,
        )
    }
    .map_err(|err| AppError::Media(format!("ProcessLoopback Initialize 失败：{err}")))?;
    unsafe { audio_client.SetEventHandle(capture_event) }
        .map_err(|err| AppError::Media(format!("ProcessLoopback SetEventHandle 失败：{err}")))?;
    let capture_client: IAudioCaptureClient =
        unsafe { audio_client.GetService() }.map_err(|err| {
            AppError::Media(format!(
                "ProcessLoopback GetService(IAudioCaptureClient) 失败：{err}"
            ))
        })?;
    let device_period_ms = query_device_period_ms(&audio_client);
    Ok(ActivatedLoopbackCapture {
        audio_client,
        capture_client,
        src_rate: STREAM_AUDIO_SAMPLE_RATE,
        src_channels: usize::from(STREAM_AUDIO_CHANNELS),
        encoding: WasapiSampleEncoding::Float32,
        device_period_ms,
    })
}

/// 在常规 `IMMDevice` 渲染端点上初始化 Loopback 流：原生 MixFormat 优先，
/// 本地 sinc 重采样到 48kHz 立体声；原生初始化失败才回退
/// `AUTOCONVERTPCM` 请求 48kHz F32（Windows 内置 SRC 质量不可控，
/// 设备 44.1kHz 时默认质量转换是音质发毛来源之一，不作首选）。
pub(crate) fn init_endpoint_loopback(
    endpoint: &IMMDevice,
    capture_event: HANDLE,
) -> Result<ActivatedLoopbackCapture, AppError> {
    let mut audio_client = activate_audio_client_on_device(endpoint)?;
    let mix_ptr = unsafe { audio_client.GetMixFormat() }
        .map_err(|err| AppError::Media(format!("GetMixFormat 失败：{err}")))?;
    let parsed = unsafe { parse_waveformat(mix_ptr) };
    let native_init: Result<(), AppError> = if parsed.is_ok() {
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                HNS_BUFFER_DURATION_40MS,
                0,
                mix_ptr,
                None,
            )
        }
        .map_err(|err| AppError::Media(format!("端点 Loopback 原生格式 Initialize 失败：{err}")))
    } else {
        Err(AppError::Media("MixFormat 解析失败".to_owned()))
    };
    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };

    let (src_rate, src_channels, encoding) = match (parsed, native_init) {
        (Ok(fmt), Ok(())) => fmt,
        (parsed, native_init) => {
            // Initialize 只允许调用一次：原生失败后必须释放旧 client
            // 并在端点上重新激活全新 client 再走自动转换。
            let reason = match (&parsed, &native_init) {
                (Err(err), _) => format!("{err}"),
                (_, Err(err)) => format!("{err}"),
                _ => String::new(),
            };
            tracing::warn!("端点 Loopback 原生格式不可用，回退 AUTOCONVERTPCM 48kHz：{reason}");
            drop(audio_client);
            audio_client = activate_audio_client_on_device(endpoint)?;
            let target_fmt = build_float32_48k_stereo_waveformat();
            // 同进程环回：不加 SRC_DEFAULT_QUALITY 低质量转换标志。
            let auto_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
            unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    auto_flags,
                    HNS_BUFFER_DURATION_40MS,
                    0,
                    &raw const target_fmt,
                    None,
                )
            }
            .map_err(|err| AppError::Media(format!("端点 Loopback Initialize 失败：{err}")))?;
            (
                STREAM_AUDIO_SAMPLE_RATE,
                usize::from(STREAM_AUDIO_CHANNELS),
                WasapiSampleEncoding::Float32,
            )
        }
    };

    unsafe { audio_client.SetEventHandle(capture_event) }
        .map_err(|err| AppError::Media(format!("端点 Loopback SetEventHandle 失败：{err}")))?;
    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|err| AppError::Media(format!("获取 IAudioCaptureClient 失败：{err}")))?;
    let device_period_ms = query_device_period_ms(&audio_client);
    Ok(ActivatedLoopbackCapture {
        audio_client,
        capture_client,
        src_rate,
        src_channels,
        encoding,
        device_period_ms,
    })
}

/// 构造标准 48kHz 双声道 32-bit IEEE Float `WAVEFORMATEX`。
const fn build_float32_48k_stereo_waveformat() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: STREAM_AUDIO_CHANNELS as u16,
        nSamplesPerSec: STREAM_AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: STREAM_AUDIO_SAMPLE_RATE * (STREAM_AUDIO_CHANNELS as u32) * 4,
        nBlockAlign: (STREAM_AUDIO_CHANNELS as u16) * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// 解析非对齐 packed `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` 获取采样率、声道数与样本编码。
///
/// 关键约束：样本在缓冲中的实际步长由容器字节数（`nBlockAlign / nChannels`）决定，
/// 而非有效位深 `wBitsPerSample`。常见声卡 MixFormat 为 24 有效位装在 32 位容器里
/// （`wBitsPerSample=24`、`nBlockAlign=声道×4`，左对齐），若按 24 位紧凑打包
/// （每样本 3 字节）解码，声道与样本将整体错位，输出为爆音噪声。
unsafe fn parse_waveformat(
    fmt_ptr: *const WAVEFORMATEX,
) -> Result<(u32, usize, WasapiSampleEncoding), AppError> {
    if fmt_ptr.is_null() {
        return Err(AppError::Media("MixFormat 指针为空".to_owned()));
    }
    let wf = unsafe { ptr::read_unaligned(fmt_ptr) };
    let (tag, bits, channels, rate, block_align, cb_size) = (
        wf.wFormatTag,
        wf.wBitsPerSample,
        wf.nChannels,
        wf.nSamplesPerSec,
        wf.nBlockAlign,
        wf.cbSize,
    );
    if channels == 0 || rate == 0 || block_align == 0 {
        return Err(AppError::Media(format!(
            "WASAPI MixFormat 字段非法：channels={}, rate={}, block_align={}",
            channels, rate, block_align
        )));
    }
    let container_bytes = usize::from(block_align) / usize::from(channels);
    if container_bytes == 0 || usize::from(bits) > container_bytes * 8 {
        return Err(AppError::Media(format!(
            "WASAPI MixFormat 位深与容器不一致：bits={bits}, container_bytes={container_bytes}"
        )));
    }
    let is_float = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
        true
    } else if u32::from(tag) == WAVE_FORMAT_PCM {
        false
    } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
        // WAVEFORMATEXTENSIBLE 扩展区为 22 字节；cbSize 不足时读 SubFormat 会越界。
        if cb_size < 22 {
            return Err(AppError::Media(format!(
                "WASAPI Extensible 格式 cbSize 过小：{}",
                cb_size
            )));
        }
        let sub = unsafe { ptr::read_unaligned(fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>()) }.SubFormat;
        if sub == SUBTYPE_IEEE_FLOAT {
            true
        } else if sub == SUBTYPE_PCM {
            false
        } else {
            return Err(AppError::Media(format!(
                "不支持的 WASAPI Extensible 子格式：bits={bits}"
            )));
        }
    } else {
        return Err(AppError::Media(format!(
            "不支持的 WASAPI 格式：tag={tag}, bits={bits}"
        )));
    };
    // 按容器步长选解码器：24 有效位装 32 位容器（左对齐）与 Pcm32 解码等价；
    // 只有容器恰为 3 字节时才是紧凑打包的 24 位。
    let encoding = match (is_float, container_bytes) {
        (true, 4) => WasapiSampleEncoding::Float32,
        (false, 2) => WasapiSampleEncoding::Pcm16,
        (false, 3) => WasapiSampleEncoding::Pcm24Packed,
        (false, 4) => WasapiSampleEncoding::Pcm32,
        _ => {
            return Err(AppError::Media(format!(
                "不支持的 WASAPI 样本容器：float={is_float}, bits={bits}, container_bytes={container_bytes}"
            )));
        }
    };
    Ok((rate, usize::from(channels), encoding))
}
