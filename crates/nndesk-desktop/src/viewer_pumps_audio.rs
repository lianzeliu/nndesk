//! 主控端带 WebRTC AEC3 参考旁路的独立音频播放工作线程子模块（`viewer_pumps_control` 拆分子模块）。
//!
//! 启动可靠性约束：播放器在工作线程启动时即预创建（与建连并行打开声卡），
//! 创建/播放失败短退避重试且留日志；播放器未就绪期间到达的帧先缓存
//! （上限 1s）待就绪后按序灌入预缓冲，严禁静默丢帧造成数秒无声。
//!
//! 静默失败防线：线程 spawn 失败、启动后久无首帧、帧流停滞、播放器未就绪
//! 导致待播帧积压、声卡回调停摆（收到帧但回调帧数零增量）都必须留 warn
//! 日志，回调停摆更要主动重建播放器，禁止无声且无痕。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use crossbeam_channel::RecvTimeoutError;
use nndesk_application::ports::media::{AudioFrame, AudioPlayer};
use nndesk_media::{CpalAudioPlayer, audio::AudioRenderReferenceTap, audio_startup_retry_backoff};
use tracing::{error, info, warn};

/// 投递至独立音频播放线程的控制与音频帧指令。
pub enum ViewerAudioCommand {
    /// 播放一帧远端真 Opus / PCM 系统音频并同步最新音量。
    Frame(AudioFrame, f32),
    /// 热切换本地播放输出声卡（`None` 表示恢复跟随系统默认输出设备）。
    SelectOutputDevice(Option<String>),
}

/// 播放器未就绪期间待播帧缓存上限（100 × 10ms = 1s，超出丢最旧帧保实时性）。
const MAX_PENDING_FRAMES: usize = 100;

/// 无帧/停滞/积压告警阈值：超过该时长仍无进展即判定静默失败并留日志。
const STALL_WARN_AFTER: Duration = Duration::from_secs(3);

/// 启动独立的非 Tokio 有界音频播放线程：绑定会话专属 WebRTC AEC3 参考音频句柄（`AudioRenderReferenceTap`）
/// 与 `AdaptiveJitterBuffer`，支持播放器预创建、失败短退避重试及运行期输出声卡热切换。
/// 线程 spawn 失败必须留 error 日志（接收端随之断开，上层 try_send 会以 Disconnected 暴露），严禁吞错。
pub(crate) fn spawn_viewer_audio_worker(
    initial_device: Option<String>,
    aec_tap: Arc<AudioRenderReferenceTap>,
) -> crossbeam_channel::Sender<ViewerAudioCommand> {
    let (tx, rx) = crossbeam_channel::bounded::<ViewerAudioCommand>(32);
    let spawn_result = std::thread::Builder::new()
        .name("nndesk-viewer-audio".to_owned())
        .spawn(move || {
            // 音频工作线程与视频解码/渲染线程竞争 CPU 时若被饿死，32 包队列溢出即丢包卡顿；
            // 与媒体管线线程一致提升至高于普通优先级（Windows 上同时初始化 COM 套间）。
            nndesk_media::pipeline::elevate_current_thread_priority();
            let worker_started_at = Instant::now();
            let mut selected_device = initial_device;
            let mut player: Option<CpalAudioPlayer> = None;
            let mut consecutive_failures: u32 = 0;
            let mut next_open_at = Instant::now();
            let mut pending: VecDeque<(AudioFrame, f32)> = VecDeque::new();
            let mut first_frame_at: Option<Instant> = None;
            let mut first_played_logged = false;
            // 静默失败周期检查状态：无首帧只警告一次；停滞警告在帧恢复后重置，
            // 每次新停滞再警告一次；待播积压警告在积压清空后重置。
            let mut last_frame_at: Option<Instant> = None;
            let mut no_first_frame_warned = false;
            let mut stall_warned = false;
            let mut pending_since: Option<Instant> = None;
            let mut pending_warned = false;
            // 周期诊断：每 5 秒输出一次抖动缓冲增量计数、水位与声卡回调帧数增量，
            // 定位卡顿发生在网络丢包（late/gap）、欠载、PLC、时钟漂移还是回调停摆。
            let mut last_diag_at = Instant::now();
            let mut last_diag_stats = nndesk_media::JitterBufferStats::default();
            let mut last_diag_callback_frames: u64 = 0;
            let mut last_diag_ring_underruns: (u64, u64) = (0, 0);
            // 预创建播放器：声卡打开耗时与建连/首帧到达并行，避免首帧到达后
            // 才打开设备、失败再叠加退避造成数秒无声。
            if try_open_player(
                &mut player,
                &selected_device,
                &aec_tap,
                &mut consecutive_failures,
                &mut next_open_at,
                worker_started_at,
            ) {
                reset_diag_baseline(
                    &player,
                    &mut last_diag_at,
                    &mut last_diag_stats,
                    &mut last_diag_callback_frames,
                                &mut last_diag_ring_underruns,
                );
            }
            loop {
                // recv_timeout 周期醒来做静默失败检查：只用阻塞 recv 时，
                // 无首帧/停帧这类“什么都没发生”的故障永远等不到检查时机。
                let cmd = match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        let now = Instant::now();
                        if first_frame_at.is_none() {
                            if !no_first_frame_warned
                                && worker_started_at.elapsed() >= STALL_WARN_AFTER
                            {
                                no_first_frame_warned = true;
                                warn!(
                                    elapsed_ms = worker_started_at.elapsed().as_millis(),
                                    player_ready = player.is_some(),
                                    "音频播放线程启动 3 秒仍未收到远端音频帧：被控端未发送、音频未启用或本地音量为 0"
                                );
                            }
                        } else if let Some(last) = last_frame_at
                            && !stall_warned
                            && last.elapsed() >= STALL_WARN_AFTER
                        {
                            stall_warned = true;
                            warn!(
                                stall_ms = last.elapsed().as_millis(),
                                player_ready = player.is_some(),
                                "远端音频帧已停滞超过 3 秒：被控端停止发送、网络中断或本地静音/音量为 0"
                            );
                        }
                        warn_if_pending_stale(
                            pending.len(),
                            pending_since,
                            &mut pending_warned,
                            consecutive_failures,
                        );
                        // 无新帧到达时也要重试打开播放器并灌入积压帧，否则
                        // 播放器未就绪期间帧流恰好停住，积压帧永远等不到下包触发重开。
                        if player.is_none()
                            && !pending.is_empty()
                            && now >= next_open_at
                            && try_open_player(
                                &mut player,
                                &selected_device,
                                &aec_tap,
                                &mut consecutive_failures,
                                &mut next_open_at,
                                worker_started_at,
                            )
                        {
                            reset_diag_baseline(
                                &player,
                                &mut last_diag_at,
                                &mut last_diag_stats,
                                &mut last_diag_callback_frames,
                                &mut last_diag_ring_underruns,
                            );
                            if drain_pending(player.as_mut().expect("播放器已就绪"), &mut pending)
                            {
                                pending_since = None;
                                pending_warned = false;
                                log_first_played(
                                    &mut first_played_logged,
                                    worker_started_at,
                                    first_frame_at,
                                );
                            } else {
                                player = None;
                                consecutive_failures = consecutive_failures.saturating_add(1);
                                next_open_at = Instant::now()
                                    + audio_startup_retry_backoff(consecutive_failures);
                            }
                        }
                        continue;
                    }
                };
                match cmd {
                    ViewerAudioCommand::SelectOutputDevice(next_dev) => {
                        selected_device = next_dev;
                        if let Some(p) = player.as_mut() {
                            if let Err(err) = p.select_device(selected_device.as_deref()) {
                                warn!("热切换本地播放输出声卡失败，将在下包重建：{err}");
                                player = None;
                                consecutive_failures = 0;
                                next_open_at = Instant::now();
                            } else {
                                // 热切换换了新播放状态，回调帧计数归零，必须重置诊断基线，
                                // 否则下个诊断周期会误判回调零增量并误重建。
                                reset_diag_baseline(
                                    &player,
                                    &mut last_diag_at,
                                    &mut last_diag_stats,
                                    &mut last_diag_callback_frames,
                                &mut last_diag_ring_underruns,
                                );
                            }
                        } else {
                            consecutive_failures = 0;
                            next_open_at = Instant::now();
                        }
                    }
                    ViewerAudioCommand::Frame(frame, volume) => {
                        // 帧到达即解除停滞状态（音量为 0 的帧也证明帧流活着）。
                        last_frame_at = Some(Instant::now());
                        stall_warned = false;
                        // 本地静音或音量为 0 时直接跳过 Opus 解码与播放管线，节省空转 CPU。
                        if !volume.is_finite() || volume <= f32::EPSILON {
                            continue;
                        }
                        if first_frame_at.is_none() {
                            first_frame_at = Some(Instant::now());
                            info!(
                                elapsed_ms = worker_started_at.elapsed().as_millis(),
                                player_ready = player.is_some(),
                                "远端音频首帧已到达主控播放线程"
                            );
                        }
                        if player.is_none()
                            && Instant::now() >= next_open_at
                            && try_open_player(
                                &mut player,
                                &selected_device,
                                &aec_tap,
                                &mut consecutive_failures,
                                &mut next_open_at,
                                worker_started_at,
                            )
                        {
                            reset_diag_baseline(
                                &player,
                                &mut last_diag_at,
                                &mut last_diag_stats,
                                &mut last_diag_callback_frames,
                                &mut last_diag_ring_underruns,
                            );
                        }
                        // 当前帧先入待播队列再统一灌入：播放器未就绪时自然积压
                        // （上限 1s 丢最旧保实时性），灌入中途失败时未播帧仍留在
                        // 队列里等重建后按序播放，不静默丢帧。
                        if pending.len() >= MAX_PENDING_FRAMES {
                            pending.pop_front();
                        }
                        pending.push_back((frame, volume));
                        if pending_since.is_none() {
                            pending_since = Some(Instant::now());
                        }
                        if player.is_none() {
                            // 帧流持续到达时 recv_timeout 不会超时，积压检查必须
                            // 同时在帧路径上做，否则播放器一直打不开也无人告警。
                            warn_if_pending_stale(
                                pending.len(),
                                pending_since,
                                &mut pending_warned,
                                consecutive_failures,
                            );
                            continue;
                        }
                        if !drain_pending(player.as_mut().expect("播放器已就绪"), &mut pending) {
                            player = None;
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            next_open_at =
                                Instant::now() + audio_startup_retry_backoff(consecutive_failures);
                            continue;
                        }
                        pending_since = None;
                        pending_warned = false;
                        log_first_played(
                            &mut first_played_logged,
                            worker_started_at,
                            first_frame_at,
                        );
                        if last_diag_at.elapsed() >= Duration::from_secs(5)
                            && let Some(p) = player.as_ref()
                        {
                            let stats = p.jitter_stats();
                            let buffered_ms = p.jitter_buffered_ms();
                            let callback_frames = p.render_callback_frames();
                            let (ring_underrun_events, ring_underrun_frames) = p.ring_underruns();
                            let received_delta = stats
                                .received_packets
                                .saturating_sub(last_diag_stats.received_packets);
                            let callback_delta =
                                callback_frames.saturating_sub(last_diag_callback_frames);
                            info!(
                                received = received_delta,
                                late_dropped = stats
                                    .late_dropped_packets
                                    .saturating_sub(last_diag_stats.late_dropped_packets),
                                gap_skipped = stats
                                    .gap_skipped_packets
                                    .saturating_sub(last_diag_stats.gap_skipped_packets),
                                fec = stats
                                    .fec_recovered_frames
                                    .saturating_sub(last_diag_stats.fec_recovered_frames),
                                plc = stats
                                    .plc_concealed_frames
                                    .saturating_sub(last_diag_stats.plc_concealed_frames),
                                underruns = stats
                                    .underrun_events
                                    .saturating_sub(last_diag_stats.underrun_events),
                                trims = stats
                                    .overrun_trim_events
                                    .saturating_sub(last_diag_stats.overrun_trim_events),
                                trim_dropped_ms = stats
                                    .overrun_trim_dropped_frames
                                    .saturating_sub(last_diag_stats.overrun_trim_dropped_frames)
                                    * 1000
                                    / 48_000,
                                buffered_ms,
                                drift_ppm = stats.drift_adjust_ppm,
                                target_ms = stats.target_buffer_ms,
                                render_callback_frames = callback_delta,
                                decoded_peak_milli = stats.decoded_peak_milli,
                                decoded_clip_samples = stats.decoded_clip_samples,
                                ring_underrun_events = ring_underrun_events
                                    .saturating_sub(last_diag_ring_underruns.0),
                                ring_underrun_frames = ring_underrun_frames
                                    .saturating_sub(last_diag_ring_underruns.1),
                                "远端音频播放诊断（近 5 秒增量）"
                            );
                            last_diag_at = Instant::now();
                            last_diag_stats = stats;
                            last_diag_callback_frames = callback_frames;
                            last_diag_ring_underruns = (ring_underrun_events, ring_underrun_frames);
                            // 收到帧但声卡回调帧数零增量：播放流已停摆（设备失效/
                            // 流被暂停却无错误上报），继续灌帧只会静默无声，必须重建。
                            if received_delta > 0 && callback_delta == 0 {
                                warn!(
                                    received = received_delta,
                                    "近 5 秒收到远端音频帧但声卡回调帧数为 0，播放流可能已失效，将重建播放器"
                                );
                                player = None;
                                consecutive_failures = consecutive_failures.saturating_add(1);
                                next_open_at = Instant::now()
                                    + audio_startup_retry_backoff(consecutive_failures);
                                last_diag_stats = nndesk_media::JitterBufferStats::default();
                                last_diag_callback_frames = 0;
                            }
                        }
                    }
                }
            }
        });
    if let Err(err) = spawn_result {
        error!("启动远端音频播放线程失败，本会话将无声（上层投递会收到通道断开）：{err}");
    }
    tx
}

/// 尝试打开播放器：成功清零失败计数、留就绪日志并返回 `true`，失败记录原因并按短退避安排下次重试。
fn try_open_player(
    player: &mut Option<CpalAudioPlayer>,
    selected_device: &Option<String>,
    aec_tap: &Arc<AudioRenderReferenceTap>,
    consecutive_failures: &mut u32,
    next_open_at: &mut Instant,
    worker_started_at: Instant,
) -> bool {
    let open_started_at = Instant::now();
    match CpalAudioPlayer::new_with_reference_tap(
        selected_device.as_deref(),
        Some(Arc::clone(aec_tap)),
    ) {
        Ok(opened) => {
            *player = Some(opened);
            *consecutive_failures = 0;
            info!(
                open_elapsed_ms = open_started_at.elapsed().as_millis(),
                elapsed_ms = worker_started_at.elapsed().as_millis(),
                "远端音频播放器已就绪"
            );
            true
        }
        Err(err) => {
            *consecutive_failures = consecutive_failures.saturating_add(1);
            *next_open_at = Instant::now() + audio_startup_retry_backoff(*consecutive_failures);
            warn!(
                attempts = *consecutive_failures,
                open_elapsed_ms = open_started_at.elapsed().as_millis(),
                elapsed_ms = worker_started_at.elapsed().as_millis(),
                "打开远端音频播放器失败，短退避后重试：{err}"
            );
            false
        }
    }
}

/// 重置周期诊断基线：新播放器/热切换后抖动统计与声卡回调计数都从零起算，
/// 基线不重置会把计数归零误判为回调停摆；诊断时刻一并重置，给新流一个完整周期再判定。
fn reset_diag_baseline(
    player: &Option<CpalAudioPlayer>,
    last_diag_at: &mut Instant,
    last_diag_stats: &mut nndesk_media::JitterBufferStats,
    last_diag_callback_frames: &mut u64,
    last_diag_ring_underruns: &mut (u64, u64),
) {
    *last_diag_at = Instant::now();
    *last_diag_stats = nndesk_media::JitterBufferStats::default();
    *last_diag_callback_frames = player
        .as_ref()
        .map(|p| p.render_callback_frames())
        .unwrap_or_default();
    *last_diag_ring_underruns = player
        .as_ref()
        .map(|p| p.ring_underruns())
        .unwrap_or_default();
}

/// 待播帧积压超过阈值时警告一次（积压清空后由调用方重置标志，下次积压再警告）：
/// 播放器迟迟打不开时帧只进不出，用户只听到无声，必须点明积压量与失败次数。
fn warn_if_pending_stale(
    pending_len: usize,
    pending_since: Option<Instant>,
    pending_warned: &mut bool,
    consecutive_failures: u32,
) {
    if *pending_warned || pending_len == 0 {
        return;
    }
    if let Some(since) = pending_since
        && since.elapsed() >= STALL_WARN_AFTER
    {
        *pending_warned = true;
        warn!(
            pending_frames = pending_len,
            pending_ms = since.elapsed().as_millis(),
            open_failures = consecutive_failures,
            "播放器未就绪，远端音频待播帧已积压超过 3 秒（超出 1 秒上限的最旧帧会被丢弃）"
        );
    }
}

/// 按序灌入全部待播帧：任一帧失败即停并返回 `false` 触发播放器重建，未播帧保留在队列中。
fn drain_pending(player: &mut CpalAudioPlayer, pending: &mut VecDeque<(AudioFrame, f32)>) -> bool {
    while let Some((frame, volume)) = pending.pop_front() {
        if !play_one_frame(player, &frame, volume) {
            // 失败帧本身已确认播不出（流失效/拉取线程已死），丢弃它保实时性；
            // 其后未尝试的帧留在队列里，重建后按序灌入。
            return false;
        }
    }
    true
}

/// 首次成功灌入播放管线时留一条就绪日志（仅一次），与首帧到达日志配对定位启动延迟段。
fn log_first_played(
    first_played_logged: &mut bool,
    worker_started_at: Instant,
    first_frame_at: Option<Instant>,
) {
    if *first_played_logged {
        return;
    }
    *first_played_logged = true;
    info!(
        elapsed_ms = worker_started_at.elapsed().as_millis(),
        first_frame_to_play_ms = first_frame_at
            .map(|t| t.elapsed().as_millis())
            .unwrap_or_default(),
        "远端音频已灌入播放管线（预缓冲满后出声）"
    );
}

/// 播放单帧并同步音量；失败留日志并返回 `false` 触发播放器重建。
fn play_one_frame(player: &mut CpalAudioPlayer, frame: &AudioFrame, volume: f32) -> bool {
    player.set_volume(volume);
    match player.play(frame) {
        Ok(()) => true,
        Err(err) => {
            warn!("远端音频播放失败，将重建播放器：{err}");
            false
        }
    }
}
