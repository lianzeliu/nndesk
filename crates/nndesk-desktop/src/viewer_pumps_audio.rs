//! 主控端带 WebRTC AEC3 参考旁路的独立音频播放工作线程子模块（`viewer_pumps_control` 拆分子模块）。
//!
//! 启动可靠性约束：播放器在工作线程启动时即预创建（与建连并行打开声卡），
//! 创建/播放失败短退避重试且留日志；播放器未就绪期间到达的帧先缓存
//! （上限 1s）待就绪后按序灌入预缓冲，严禁静默丢帧造成数秒无声。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{AudioFrame, AudioPlayer};
use nndesk_media::{CpalAudioPlayer, audio::AudioRenderReferenceTap, audio_startup_retry_backoff};
use tracing::{info, warn};

/// 投递至独立音频播放线程的控制与音频帧指令。
pub enum ViewerAudioCommand {
    /// 播放一帧远端真 Opus / PCM 系统音频并同步最新音量。
    Frame(AudioFrame, f32),
    /// 热切换本地播放输出声卡（`None` 表示恢复跟随系统默认输出设备）。
    SelectOutputDevice(Option<String>),
}

/// 播放器未就绪期间待播帧缓存上限（100 × 10ms = 1s，超出丢最旧帧保实时性）。
const MAX_PENDING_FRAMES: usize = 100;

/// 启动独立的非 Tokio 有界音频播放线程：绑定会话专属 WebRTC AEC3 参考音频句柄（`AudioRenderReferenceTap`）
/// 与 `AdaptiveJitterBuffer`，支持播放器预创建、失败短退避重试及运行期输出声卡热切换。
pub(crate) fn spawn_viewer_audio_worker(
    initial_device: Option<String>,
    aec_tap: Arc<AudioRenderReferenceTap>,
) -> crossbeam_channel::Sender<ViewerAudioCommand> {
    let (tx, rx) = crossbeam_channel::bounded::<ViewerAudioCommand>(32);
    let _ = std::thread::Builder::new()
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
            // 预创建播放器：声卡打开耗时与建连/首帧到达并行，避免首帧到达后
            // 才打开设备、失败再叠加退避造成数秒无声。
            try_open_player(
                &mut player,
                &selected_device,
                &aec_tap,
                &mut consecutive_failures,
                &mut next_open_at,
                worker_started_at,
            );
            // 周期诊断：每 5 秒输出一次抖动缓冲增量计数与水位，定位卡顿发生在
            // 网络丢包（late/gap）、欠载、PLC 还是时钟漂移（drift_ppm 长期贴边）。
            let mut last_diag_at = Instant::now();
            let mut last_diag_stats = nndesk_media::JitterBufferStats::default();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ViewerAudioCommand::SelectOutputDevice(next_dev) => {
                        selected_device = next_dev;
                        if let Some(p) = player.as_mut() {
                            if let Err(err) = p.select_device(selected_device.as_deref()) {
                                warn!("热切换本地播放输出声卡失败，将在下包重建：{err}");
                                player = None;
                                consecutive_failures = 0;
                                next_open_at = Instant::now();
                            }
                        } else {
                            consecutive_failures = 0;
                            next_open_at = Instant::now();
                        }
                    }
                    ViewerAudioCommand::Frame(frame, volume) => {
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
                        if player.is_none() && Instant::now() >= next_open_at {
                            try_open_player(
                                &mut player,
                                &selected_device,
                                &aec_tap,
                                &mut consecutive_failures,
                                &mut next_open_at,
                                worker_started_at,
                            );
                        }
                        if player.is_none() {
                            // 播放器未就绪：缓存待播帧（上限 1s 丢最旧），就绪后
                            // 按序灌入即可立即攒满预缓冲出声，而非从零等新帧。
                            if pending.len() >= MAX_PENDING_FRAMES {
                                pending.pop_front();
                            }
                            pending.push_back((frame, volume));
                            continue;
                        }
                        // 播放器刚就绪：先按序灌入缓存帧，再处理当前帧。
                        let mut play_failed = false;
                        while let Some((pending_frame, pending_volume)) = pending.pop_front() {
                            if !play_one_frame(
                                player.as_mut().expect("播放器已就绪"),
                                &pending_frame,
                                pending_volume,
                            ) {
                                play_failed = true;
                                break;
                            }
                        }
                        if !play_failed
                            && !play_one_frame(
                                player.as_mut().expect("播放器已就绪"),
                                &frame,
                                volume,
                            )
                        {
                            play_failed = true;
                        }
                        if play_failed {
                            player = None;
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            next_open_at =
                                Instant::now() + audio_startup_retry_backoff(consecutive_failures);
                            continue;
                        }
                        if !first_played_logged {
                            first_played_logged = true;
                            info!(
                                elapsed_ms = worker_started_at.elapsed().as_millis(),
                                first_frame_to_play_ms = first_frame_at
                                    .map(|t| t.elapsed().as_millis())
                                    .unwrap_or_default(),
                                "远端音频已灌入播放管线（预缓冲满后出声）"
                            );
                        }
                        if last_diag_at.elapsed() >= Duration::from_secs(5)
                            && let Some(p) = player.as_ref()
                        {
                            let stats = p.jitter_stats();
                            let buffered_ms = p.jitter_buffered_ms();
                            info!(
                                received = stats
                                    .received_packets
                                    .saturating_sub(last_diag_stats.received_packets),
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
                                "远端音频播放诊断（近 5 秒增量）"
                            );
                            last_diag_at = Instant::now();
                            last_diag_stats = stats;
                        }
                    }
                }
            }
        });
    tx
}

/// 尝试打开播放器：成功清零失败计数并留就绪日志，失败记录原因并按短退避安排下次重试。
fn try_open_player(
    player: &mut Option<CpalAudioPlayer>,
    selected_device: &Option<String>,
    aec_tap: &Arc<AudioRenderReferenceTap>,
    consecutive_failures: &mut u32,
    next_open_at: &mut Instant,
    worker_started_at: Instant,
) {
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
        }
    }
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
