//! 主控端与被控端虚拟麦注入共用的 NetEq 抗抖动音频播放器（`CpalAudioPlayer`）：
//! 1. 内置 `AdaptiveJitterBuffer`（WebRTC NetEq：相对延迟直方图自适应目标水位、
//!    最低 140ms，Accelerate/PreemptiveExpand/Expand/Merge 决策）+ 真 Opus 解码器；
//! 2. 时间伸缩与丢包隐藏的拼接由 NetEq 相关性对齐重叠相加处理，根除网络抖动噼啪爆音；
//! 3. 实时输出回调无锁旁路投递扬声器真实输出波形至 `AudioRenderReferenceTap`，驱动本地麦克风 WebRTC AEC3；
//! 4. 支持耳机/蓝牙热插拔自动无缝重建及按设备 ID/名称运行时热切换（保持静音与音量状态不丢失）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use cpal::{Stream, StreamConfig, traits::DeviceTrait};
use nndesk_application::{
    AppError,
    ports::media::{AudioFrame, AudioPlayer},
};
use tracing::{debug, info, warn};

pub use crate::audio::devices::{
    is_virtual_mic_render_endpoint_name, probe_virtual_mic_render_device,
};
use crate::audio::{
    AdaptiveJitterBuffer, AudioDeviceBrief, AudioHotRebindTracker, AudioRenderReferenceTap,
    DEFAULT_AUDIO_REBIND_BACKOFF, LockFreeAudioRingBuffer, STREAM_AUDIO_CHANNELS,
    STREAM_AUDIO_SAMPLE_RATE, StatefulResampler,
    cpal_stream::build_f32_output_stream_from_device,
    default_playback_reference_tap,
    devices::{
        enumerate_audio_output_devices, normalize_device_selector, resolve_output_device,
        try_open_with_default_fallback,
    },
    opus_codec::PlayerPacketDecoder,
};

/// 48kHz 到非标准声卡采样率重采样每次拉取的步进帧数（5ms = 240 frames/ch @ 48kHz）。
const RESAMPLE_PULL_FRAMES_48K: usize = 240;

/// 受互斥锁保护的 NetEq 抗抖动解码与固定采样率转换核心（解码器所有权在抖动缓冲内）。
struct PlaybackPipeline {
    jitter: AdaptiveJitterBuffer,
    resampler: StatefulResampler,
    pull_48k_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
    device_fifo: VecDeque<f32>,
    direct_48k_stereo: bool,
    /// `pop_samples` 解码错误累计次数（填零保活的同时限频留日志，避免静默无声无从定位）。
    decode_error_count: u64,
    /// 上次输出解码错误警告的时刻（限频用，拉取线程约 5ms 一拉，逐次打日志会刷屏）。
    last_decode_error_warn_at: Option<Instant>,
}

impl PlaybackPipeline {
    /// 构建适配目标输出声卡采样率与声道数的解码抗抖动流水线。
    fn new(dst_rate: u32, dst_channels: usize) -> Result<Self, AppError> {
        let safe_ch = dst_channels.max(1);
        let direct_48k_stereo =
            dst_rate == STREAM_AUDIO_SAMPLE_RATE && safe_ch == usize::from(STREAM_AUDIO_CHANNELS);
        Ok(Self {
            jitter: AdaptiveJitterBuffer::new(
                STREAM_AUDIO_SAMPLE_RATE,
                usize::from(STREAM_AUDIO_CHANNELS),
                Box::new(PlayerPacketDecoder::new_stereo()?),
            ),
            resampler: StatefulResampler::new(
                STREAM_AUDIO_SAMPLE_RATE,
                usize::from(STREAM_AUDIO_CHANNELS),
                dst_rate,
                safe_ch,
            ),
            pull_48k_scratch: vec![
                0.0;
                RESAMPLE_PULL_FRAMES_48K * usize::from(STREAM_AUDIO_CHANNELS)
            ],
            resampled_scratch: Vec::with_capacity(RESAMPLE_PULL_FRAMES_48K * safe_ch * 2),
            device_fifo: VecDeque::with_capacity(RESAMPLE_PULL_FRAMES_48K * safe_ch * 4),
            direct_48k_stereo,
            decode_error_count: 0,
            last_decode_error_warn_at: None,
        })
    }

    /// 推入到达的网络音频包（NetEq 包缓冲重排、按决策解码，积压靠 Accelerate 渐进回落）。
    fn push_frame(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        self.jitter
            .push_packet(frame.seq, frame.frame_ms, &frame.payload)
    }

    /// 记录一次拉取解码错误：填零保活不变，但累计计数并限频（至多每 5 秒一条）警告，
    /// 避免解码器持续报错时静默输出全零样本、日志却毫无痕迹。
    fn note_decode_error(&mut self, err: &AppError) {
        self.decode_error_count = self.decode_error_count.saturating_add(1);
        let now = Instant::now();
        let due = self
            .last_decode_error_warn_at
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(5));
        if due {
            self.last_decode_error_warn_at = Some(now);
            warn!(
                decode_errors = self.decode_error_count,
                "音频拉取解码失败，已填零样本保活（累计计数，限频提示）：{err}"
            );
        }
    }

    /// 弹出已对齐到声卡原生采样率与声道的平滑无爆音浮点样本写入 `dst`。
    fn pop_device_samples(&mut self, dst: &mut [f32]) {
        if self.direct_48k_stereo {
            if let Err(err) = self.jitter.pop_samples(dst) {
                self.note_decode_error(&err);
                dst.fill(0.0);
            }
            return;
        }

        while self.device_fifo.len() < dst.len() {
            if let Err(err) = self.jitter.pop_samples(&mut self.pull_48k_scratch) {
                self.note_decode_error(&err);
                self.pull_48k_scratch.fill(0.0);
            }
            self.resampler
                .process(&self.pull_48k_scratch, &mut self.resampled_scratch);
            if self.resampled_scratch.is_empty() {
                break;
            }
            self.device_fifo
                .extend(self.resampled_scratch.iter().copied());
        }

        for slot in dst.iter_mut() {
            *slot = self.device_fifo.pop_front().unwrap_or(0.0);
        }
    }
}

/// 播放引擎共享状态（重写版解耦模型）：
/// - 网络线程 `play()` 只锁 pipeline 做重排/解码入抖动缓冲；
/// - 专用音频线程每 5ms 从抖动缓冲拉样本（PLC/淡化/重采样都在此线程），
///   写入无锁 SPSC 环形缓冲，保持环内约 30ms 水位；
/// - 声卡回调只从环形缓冲取样 + 增益，零锁、零解码、零分配，
///   绝不被网络/解码抖动堵住——旧版回调直接锁 pipeline 解码，
///   推包线程持锁解码/PLC 时回调等待，是爆音的直接来源之一。
struct SharedPlaybackState {
    pipeline: Arc<Mutex<PlaybackPipeline>>,
    ring: Arc<LockFreeAudioRingBuffer>,
    dst_rate: u32,
    dst_channels: usize,
    muted: AtomicBool,
    volume_bits: AtomicU32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    stop_audio_thread: Arc<AtomicBool>,
    audio_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// 声卡回调已渲染的帧数（每声道一帧计一）：回调停摆时该计数冻结，
    /// 上层据此区分“没收到帧”与“收到帧但声卡没在播”的静默失败。
    render_callback_frames: AtomicU64,
    /// 回调欠载淡出状态（仅回调线程访问，经 Mutex 仅为满足 Sync，实际无竞争）。
    callback_fade: Mutex<PlaybackDeclicker>,
}

/// 声卡回调去咔哒状态机：环欠载淡出、恢复淡入与增益斜坡。
///
/// 旧实现三处拼接：持续欠载时每回调从旧样本重新淡出一遍（周期脉冲
/// 永不归零）；部分欠载时淡出起点取上一回调末样本而非本回调刚写出
/// 的样本（先跳回旧值再淡出）；数据恢复时满幅硬接入无淡入。
/// 本状态机保证：淡出只触发一次、起点为实际最后输出样本、淡完保持
/// 零直至数据回来、恢复 5ms 淡入、音量/静音变化 10ms 斜坡防 zipper。
pub struct PlaybackDeclicker {
    channels: usize,
    fade_frames: usize,
    last_frame: Vec<f32>,
    fade_start: Vec<f32>,
    fade_pos: usize,
    fading_out: bool,
    fade_in_pos: Option<usize>,
    current_gain: f32,
    gain_step_per_frame: f32,
}

impl PlaybackDeclicker {
    /// 按声道数与采样率创建去咔哒状态机（淡化 5ms、增益斜坡约 10ms）。
    pub fn new(channels: usize, sample_rate: u32) -> Self {
        let channels = channels.max(1);
        let fade_frames = ((sample_rate as usize * 5) / 1000).max(1);
        Self {
            channels,
            fade_frames,
            last_frame: vec![0.0; channels],
            fade_start: vec![0.0; channels],
            fade_pos: fade_frames,
            fading_out: false,
            fade_in_pos: None,
            current_gain: 1.0,
            gain_step_per_frame: 1.0 / ((sample_rate as f32 * 0.010).max(1.0)),
        }
    }

    /// 处理一回调样本：`got` 为环实际读出样本数（不足部分在本函数内
    /// 淡出/归零），随后逐帧斜坡应用目标增益并限幅。
    pub fn process(&mut self, dst: &mut [f32], got: usize, target_gain: f32) {
        let ch = self.channels;
        let frames = dst.len() / ch;
        let got_frames = (got.min(dst.len())) / ch;
        if got_frames < frames {
            if !self.fading_out {
                // 淡出起点必须是实际最后输出样本：本回调已写出的
                // 末帧优先，否则上一回调末帧。
                if got_frames > 0 {
                    self.fade_start
                        .copy_from_slice(&dst[(got_frames - 1) * ch..got_frames * ch]);
                } else {
                    self.fade_start.copy_from_slice(&self.last_frame);
                }
                self.fade_pos = 0;
                self.fading_out = true;
                self.fade_in_pos = None;
            }
            for f in got_frames..frames {
                if self.fade_pos < self.fade_frames {
                    let gain = 1.0 - (self.fade_pos + 1) as f32 / self.fade_frames as f32;
                    self.fade_pos += 1;
                    for c in 0..ch {
                        dst[f * ch + c] = self.fade_start[c] * gain;
                    }
                } else {
                    // 淡完保持零，绝不每回调重复淡出脉冲。
                    for c in 0..ch {
                        dst[f * ch + c] = 0.0;
                    }
                }
            }
        } else if self.fading_out {
            // 数据恢复：5ms 淡入，避免从零满幅硬接入。
            self.fading_out = false;
            self.fade_in_pos = Some(0);
        }
        for rem in &mut dst[frames * ch..] {
            *rem = 0.0;
        }
        // 逐帧增益斜坡 + 淡入增益，末帧记录为下次淡出起点。
        let target = target_gain.clamp(0.0, 1.0);
        for f in 0..frames {
            if self.current_gain < target {
                self.current_gain = (self.current_gain + self.gain_step_per_frame).min(target);
            } else if self.current_gain > target {
                self.current_gain = (self.current_gain - self.gain_step_per_frame).max(target);
            }
            let fade_in_gain = match self.fade_in_pos {
                Some(pos) if pos < self.fade_frames => {
                    self.fade_in_pos = Some(pos + 1);
                    (pos + 1) as f32 / self.fade_frames as f32
                }
                _ => {
                    self.fade_in_pos = None;
                    1.0
                }
            };
            let gain = self.current_gain * fade_in_gain;
            for c in 0..ch {
                dst[f * ch + c] = (dst[f * ch + c] * gain).clamp(-1.0, 1.0);
            }
        }
        if frames > 0 {
            self.last_frame
                .copy_from_slice(&dst[(frames - 1) * ch..frames * ch]);
        }
    }
}

impl SharedPlaybackState {
    /// 创建共享播放状态并启动专用音频拉取线程。
    fn new(
        dst_rate: u32,
        dst_channels: usize,
        muted: bool,
        volume: f32,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Self, AppError> {
        let dst_channels = dst_channels.max(1);
        let pipeline = Arc::new(Mutex::new(PlaybackPipeline::new(dst_rate, dst_channels)?));
        // 环容量 1 秒设备样本（仅内存上界），水位目标 30ms：只吸收
        // 拉取线程与声卡回调间的调度抖动。环是 NetEq 之外的第二水位，
        // 预取过深会让 NetEq 提前向未来要音频、把本可被环吸收的抖动
        // 转化成 Expand/Merge 拼接，故与 NetEq min_delay 合并计账
        // （110+30=140ms 总目标），环只留一至两回调周期余量。
        let ring = Arc::new(LockFreeAudioRingBuffer::with_min_capacity(
            dst_rate as usize * dst_channels,
        ));
        let stop_audio_thread = Arc::new(AtomicBool::new(false));
        let audio_thread = {
            let pipeline = Arc::clone(&pipeline);
            let ring = Arc::clone(&ring);
            let stop = Arc::clone(&stop_audio_thread);
            std::thread::Builder::new()
                .name("nndesk-audio-pull".to_owned())
                .spawn(move || audio_pull_loop(pipeline, ring, dst_rate, dst_channels, stop))
                .map_err(|err| AppError::Media(format!("启动音频拉取线程失败：{err}")))?
        };
        Ok(Self {
            pipeline,
            ring,
            dst_rate,
            dst_channels,
            muted: AtomicBool::new(muted),
            volume_bits: AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()),
            reference_tap,
            stop_audio_thread,
            audio_thread: Mutex::new(Some(audio_thread)),
            render_callback_frames: AtomicU64::new(0),
            callback_fade: Mutex::new(PlaybackDeclicker::new(dst_channels, dst_rate)),
        })
    }

    /// 声卡回调填充：只从无锁环取样，欠载 5ms 淡出归零，应用增益并旁路 AEC 参考。
    /// 每次回调先累计渲染帧数供上层检测回调是否停摆（无锁原子自增，不阻塞实时回调）。
    fn render_into_f32(&self, dst: &mut [f32]) {
        self.render_callback_frames.fetch_add(
            (dst.len() / self.dst_channels.max(1)) as u64,
            Ordering::Relaxed,
        );
        let muted = self.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let got = self.ring.pop_slice(dst);
        let target_gain = if muted { 0.0 } else { volume };
        // 去咔哒：欠载淡出只触发一次、恢复淡入、增益斜坡（见 PlaybackDeclicker）。
        let mut declicker = self.callback_fade.lock().unwrap_or_else(|p| p.into_inner());
        declicker.process(dst, got, target_gain);
        drop(declicker);
        if let Some(tap) = &self.reference_tap {
            tap.push_rendered_interleaved(dst, self.dst_rate, self.dst_channels);
        }
    }

    /// 音频拉取线程是否已结束：正常运行期它只在 `Drop` 置停止标志后退出，
    /// 存活期间已结束即线程异常死亡（panic 等），样本再也送不到声卡，必须上报而非静默吞帧。
    fn audio_pull_thread_finished(&self) -> bool {
        self.audio_thread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
    }
}

impl Drop for SharedPlaybackState {
    /// 停止音频拉取线程并回收，避免设备热重绑后旧线程残留抢占 pipeline。
    fn drop(&mut self) {
        self.stop_audio_thread.store(true, Ordering::Release);
        if let Ok(mut handle) = self.audio_thread.lock()
            && let Some(handle) = handle.take()
        {
            let _ = handle.join();
        }
    }
}

/// 专用音频拉取线程：每 10ms（与 NetEq tick 对齐）把抖动缓冲样本
/// 搬入环形缓冲并维持约 30ms 环水位。解码/PLC/重采样全部在此线程
/// （与网络推包线程短暂互斥），声卡回调永不等待。
///
/// 节奏约束：禁止裸 `sleep(5ms)`——Windows 默认定时器粒度约 15.6ms，
/// 拉取会变成「突发连拉数块 + 长睡」，NetEq get_audio 节奏被扭曲
/// （决策按 10ms 实时 tick 设计）、环水位锯齿到欠载淡出。改为固定
/// 截止网格 + 混合等待（睡到截止前 1ms 再自旋），相位不漂移。
fn audio_pull_loop(
    pipeline: Arc<Mutex<PlaybackPipeline>>,
    ring: Arc<LockFreeAudioRingBuffer>,
    dst_rate: u32,
    dst_channels: usize,
    stop: Arc<AtomicBool>,
) {
    // 拉取线程决定 NetEq get_audio 节奏：提升优先级并启用 1ms 定时器
    // 精度，避免视频解码抢 CPU 或 Windows 15.6ms 定时器粒度把拉取
    // 扭曲成突发+长睡、环水位锯齿欠载。
    crate::pipeline::elevate_current_thread_priority();
    let _timer_guard = crate::pipeline::HighResTimerGuard::acquire();
    let chunk_frames = ((dst_rate as usize * 10) / 1000).max(1);
    let target_ring_samples = ((dst_rate as usize * 30) / 1000) * dst_channels;
    let mut scratch = vec![0.0_f32; chunk_frames * dst_channels];
    let period = Duration::from_millis(10);
    let mut next_deadline = Instant::now() + period;
    while !stop.load(Ordering::Acquire) {
        // 环水位未达目标时立即续拉（起播攒水位），达标后等下一截止点。
        while ring.available_read() < target_ring_samples && !stop.load(Ordering::Acquire) {
            {
                let mut guard = pipeline.lock().unwrap_or_else(|p| p.into_inner());
                guard.pop_device_samples(&mut scratch);
            }
            ring.push_slice(&scratch);
        }
        wait_until_deadline(next_deadline);
        // 迟到超过一周期则网格重新对齐，绝不突发追赶。
        let now = Instant::now();
        next_deadline = if now >= next_deadline + period {
            now + period
        } else {
            next_deadline + period
        };
    }
}

/// 混合等待到截止时刻：远期用 sleep 省 CPU，最后 1ms 自旋保精度，
/// 绕开 Windows 定时器粒度把 10ms 节奏拉成 15.6ms 锯齿。
fn wait_until_deadline(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        if remaining > Duration::from_millis(2) {
            std::thread::sleep(remaining - Duration::from_millis(1));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// 基于 `cpal`、真 Opus NetEq JitterBuffer 与设备热切换监听的固定比率音频播放器。
pub struct CpalAudioPlayer {
    stream: Option<Stream>,
    state: Arc<SharedPlaybackState>,
    rebind: AudioHotRebindTracker,
    selected_device: Option<String>,
    strict_fixed_endpoint: bool,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
}

// SAFETY: `CpalAudioPlayer` 封装已启动的后台 `cpal::Stream`、`Arc<SharedPlaybackState>` 与受管 MTA 监听器。
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    /// 打开系统默认音频输出设备并启动实时播放流，自动绑定进程默认 AEC3 参考旁路句柄与默认设备热切换监听。
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_reference_tap(None, Some(default_playback_reference_tap()))
    }

    /// 按可选输出设备 ID/名称（`None` 或 `"default"` 跟随系统默认输出）打开播放器并挂接默认 AEC3 参考流。
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        Self::new_with_reference_tap(device_selector, Some(default_playback_reference_tap()))
    }

    /// 按可选输出设备选择器与显式 AEC3 参考音频句柄打开播放器（供多会话隔离或确定性测试使用）。
    pub fn new_with_reference_tap(
        device_selector: Option<&str>,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Self, AppError> {
        let normalized = normalize_device_selector(device_selector);
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_render_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 播放设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let (stream, state) = build_playback_stream(
            normalized.as_deref(),
            false,
            1.0,
            reference_tap,
            rebind.invalidated_flag(),
        )?;

        Ok(Self {
            stream: Some(stream),
            state,
            rebind,
            selected_device: normalized,
            strict_fixed_endpoint: false,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
        })
    }

    /// 按设备名精确打开指定音频输出端点（如被控端虚拟麦克风渲染端点 `CABLE Input`）。
    ///
    /// 安全铁律：
    /// - 名称为空或目标设备不存在时立即报错，**严禁回退至系统默认物理扬声器**；
    /// - 不订阅默认播放设备切换通知，也不向主控端 AEC 参考流写入样本。
    pub fn new_for_device_name(device_name: &str) -> Result<Self, AppError> {
        let trimmed = device_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("音频输出设备名称不能为空".to_owned()));
        }
        let rebind =
            AudioHotRebindTracker::new(Arc::new(AtomicU64::new(0)), DEFAULT_AUDIO_REBIND_BACKOFF);
        let (stream, state) =
            build_playback_stream(Some(trimmed), false, 1.0, None, rebind.invalidated_flag())?;

        Ok(Self {
            stream: Some(stream),
            state,
            rebind,
            selected_device: Some(trimmed.to_owned()),
            strict_fixed_endpoint: true,
            #[cfg(windows)]
            _wasapi_watcher: None,
        })
    }

    /// 运行时无缝热切换本地播放输出设备：
    /// 先只读验证目标设备存在（无效时不打断原流），随后显式先释放旧流句柄再启动新流（内置新重采样器与 5ms 淡入斜坡），
    /// 并递增 `AudioRenderReferenceTap` 代数通知本地麦克风 AEC3 重置声学参考延迟状态。
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        if self.strict_fixed_endpoint && device_selector.is_none_or(|s| s.trim().is_empty()) {
            return Err(AppError::Media(
                "虚拟麦克风专用播放器禁止切回默认物理扬声器".to_owned(),
            ));
        }
        let normalized = normalize_device_selector(device_selector);
        {
            let host = cpal::default_host();
            let _ = resolve_output_device(&host, normalized.as_deref())?;
        }
        let muted = self.state.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.state.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let tap = self.state.reference_tap.clone();

        // 先显式停止并关闭旧播放流句柄，防止同一声卡子端点句柄独占冲突。
        self.stream = None;
        let (new_stream, new_state) = build_playback_stream(
            normalized.as_deref(),
            muted,
            volume,
            tap.clone(),
            self.rebind.invalidated_flag(),
        )?;
        if let Some(t) = &tap {
            t.notify_render_device_changed(new_state.dst_rate);
        }
        self.stream = Some(new_stream);
        self.state = new_state;
        self.selected_device = normalized;
        self.rebind.record_rebind_success(Instant::now());
        Ok(())
    }

    /// 返回当前显式选定的输出设备标识符（`None` 表示跟随系统默认输出设备）。
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// 返回当前播放器绑定的远端播放参考流句柄（供麦克风 AEC3 显式挂接）。
    pub fn reference_tap(&self) -> Option<Arc<AudioRenderReferenceTap>> {
        self.state.reference_tap.clone()
    }

    /// 返回声卡回调自本播放状态创建以来已渲染的帧数（供回调停摆检测；
    /// 热切换/热重绑换新状态后计数归零，调用方须同步重置看门狗基线）。
    pub fn render_callback_frames(&self) -> u64 {
        self.state.render_callback_frames.load(Ordering::Relaxed)
    }

    /// 主动触发一次播放设备热重绑检查。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功完成的热重绑次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 若检测到默认设备切换或旧流失效，释放旧流并按原目标无缝重建且继承静音/音量设置。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.stream.is_none(), now)
        {
            return;
        }
        let muted = self.state.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.state.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let tap = self.state.reference_tap.clone();
        self.stream = None;

        let allow_fallback = !self.strict_fixed_endpoint;
        let flag = self.rebind.invalidated_flag();
        match try_open_with_default_fallback(
            self.selected_device.as_deref(),
            allow_fallback,
            |target| build_playback_stream(target, muted, volume, tap.clone(), Arc::clone(&flag)),
        ) {
            Ok(((new_stream, new_state), fell_back_to_default)) => {
                if fell_back_to_default {
                    info!(
                        previous = self.selected_device.as_deref().unwrap_or(""),
                        "已选定的播放输出设备已拔出离线，播放器已优雅回退至系统默认输出设备"
                    );
                    self.selected_device = None;
                }
                if let Some(t) = &tap {
                    t.notify_render_device_changed(new_state.dst_rate);
                }
                self.stream = Some(new_stream);
                self.state = new_state;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    rate = self.state.dst_rate,
                    channels = self.state.dst_channels,
                    target = self.selected_device.as_deref().unwrap_or("<default>"),
                    "音频播放流已无缝热重绑至目标输出设备"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("音频播放流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl AudioPlayer for CpalAudioPlayer {
    /// 推入一帧远端音频：播放流不存在（失效且热重绑未成功）或音频拉取线程已结束时
    /// 必须返回 `Err` 触发上层重建播放器，严禁静默 `Ok` 吞帧造成无声且无日志；
    /// 仅空载荷/零声道/零采样率的无效帧按丢弃处理返回 `Ok`，避免单帧异常引发重建风暴。
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        self.maybe_rebind_stream();
        if self.stream.is_none() {
            return Err(AppError::Media(
                "音频播放流不存在（设备失效且热重绑未成功），需重建播放器".to_owned(),
            ));
        }
        if self.state.audio_pull_thread_finished() {
            return Err(AppError::Media(
                "音频拉取线程已结束，样本无法送达声卡，需重建播放器".to_owned(),
            ));
        }
        if frame.payload.is_empty() || frame.channels == 0 || frame.sample_rate == 0 {
            return Ok(());
        }
        let mut guard = self
            .state
            .pipeline
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.push_frame(frame)
    }

    fn set_muted(&mut self, muted: bool) {
        self.state.muted.store(muted, Ordering::Relaxed);
    }

    fn set_volume(&mut self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.state
            .volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(enumerate_audio_output_devices())
    }

    fn select_device(&mut self, device_id: Option<&str>) -> Result<(), AppError> {
        Self::select_device(self, device_id)
    }
}

/// 在目标输出设备上构建并启动 `cpal` 实时播放流（支持 `F32`/`I16`/`U16`/`I32` 及 `1ch/2ch/5.1/7.1` 格式）。
fn build_playback_stream(
    target_device: Option<&str>,
    muted: bool,
    volume: f32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, Arc<SharedPlaybackState>), AppError> {
    let host = cpal::default_host();
    let device = resolve_output_device(&host, target_device)?;
    let supported = device
        .default_output_config()
        .map_err(|err| AppError::Media(format!("获取音频输出设备配置失败：{err}")))?;
    // 优先 48kHz 输出免重采样：设备默认常为 44.1kHz，48k 解码再重采样
    // 回 44.1k 是音质损失与爆音来源之一；同声道数、F32 优先。
    let supported = prefer_48k_output_config(&device, supported);
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    info!(
        rate = stream_config.sample_rate,
        channels = stream_config.channels,
        format = ?sample_format,
        target = target_device.unwrap_or("<default>"),
        "远端音频播放流已构建（实际声卡格式）"
    );
    let state = Arc::new(SharedPlaybackState::new(
        stream_config.sample_rate,
        usize::from(stream_config.channels),
        muted,
        volume,
        reference_tap,
    )?);
    let state_for_cb = Arc::clone(&state);
    let stream = build_f32_output_stream_from_device(
        &device,
        sample_format,
        stream_config,
        invalidated,
        move |data| state_for_cb.render_into_f32(data),
    )?;
    Ok((stream, state))
}

/// 在设备支持范围内优先选 48kHz 输出配置（同声道数优先、F32 优先），
/// 无 48kHz 时沿用默认配置走高质量 sinc 重采样。
fn prefer_48k_output_config(
    device: &cpal::Device,
    default: cpal::SupportedStreamConfig,
) -> cpal::SupportedStreamConfig {
    if default.sample_rate() == STREAM_AUDIO_SAMPLE_RATE {
        return default;
    }
    let Ok(configs) = device.supported_output_configs() else {
        return default;
    };
    let default_channels = default.channels();
    let mut best: Option<cpal::SupportedStreamConfigRange> = None;
    let mut best_score = -1i32;
    for range in configs {
        if range.min_sample_rate() > STREAM_AUDIO_SAMPLE_RATE
            || range.max_sample_rate() < STREAM_AUDIO_SAMPLE_RATE
        {
            continue;
        }
        let mut score = 0i32;
        if range.channels() == default_channels {
            score += 4;
        }
        if range.sample_format() == cpal::SampleFormat::F32 {
            score += 2;
        }
        if range.channels() == STREAM_AUDIO_CHANNELS as u16 {
            score += 1;
        }
        if score > best_score {
            best_score = score;
            best = Some(range);
        }
    }
    match best {
        Some(range) => range.with_sample_rate(STREAM_AUDIO_SAMPLE_RATE),
        None => default,
    }
}
