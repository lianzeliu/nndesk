//! 主控端带 WebRTC AEC3 参考旁路的独立音频播放工作线程子模块（`viewer_pumps_control` 拆分子模块）。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{AudioFrame, AudioPlayer};
use nndesk_media::{CpalAudioPlayer, audio::AudioRenderReferenceTap};
use tracing::{info, warn};

/// 投递至独立音频播放线程的控制与音频帧指令。
pub enum ViewerAudioCommand {
    /// 播放一帧远端真 Opus / PCM 系统音频并同步最新音量。
    Frame(AudioFrame, f32),
    /// 热切换本地播放输出声卡（`None` 表示恢复跟随系统默认输出设备）。
    SelectOutputDevice(Option<String>),
}

/// 启动独立的非 Tokio 有界音频播放线程：绑定会话专属 WebRTC AEC3 参考音频句柄（`AudioRenderReferenceTap`）
/// 与 `AdaptiveJitterBuffer`，支持设备打开失败 2s 退避及运行期输出声卡热切换。
pub(crate) fn spawn_viewer_audio_worker(
    initial_device: Option<String>,
    aec_tap: Arc<AudioRenderReferenceTap>,
) -> crossbeam_channel::Sender<ViewerAudioCommand> {
    const AUDIO_REOPEN_BACKOFF: Duration = Duration::from_secs(2);
    let (tx, rx) = crossbeam_channel::bounded::<ViewerAudioCommand>(32);
    let _ = std::thread::Builder::new()
        .name("nndesk-viewer-audio".to_owned())
        .spawn(move || {
            // 音频工作线程与视频解码/渲染线程竞争 CPU 时若被饿死，32 包队列溢出即丢包卡顿；
            // 与媒体管线线程一致提升至高于普通优先级（Windows 上同时初始化 COM 套间）。
            nndesk_media::pipeline::elevate_current_thread_priority();
            let mut selected_device = initial_device;
            let mut player: Option<CpalAudioPlayer> = None;
            let mut last_open_attempt: Option<Instant> = None;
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
                                last_open_attempt = None;
                            }
                        } else {
                            last_open_attempt = None;
                        }
                    }
                    ViewerAudioCommand::Frame(frame, volume) => {
                        // 本地静音或音量为 0 时直接跳过 Opus 解码与播放管线，节省空转 CPU。
                        if !volume.is_finite() || volume <= f32::EPSILON {
                            continue;
                        }
                        if player.is_none()
                            && last_open_attempt
                                .is_none_or(|prev| prev.elapsed() >= AUDIO_REOPEN_BACKOFF)
                        {
                            last_open_attempt = Some(Instant::now());
                            player = CpalAudioPlayer::new_with_reference_tap(
                                selected_device.as_deref(),
                                Some(Arc::clone(&aec_tap)),
                            )
                            .ok();
                        }
                        if let Some(p) = player.as_mut() {
                            p.set_volume(volume);
                            if p.play(&frame).is_err() {
                                player = None;
                                last_open_attempt = Some(Instant::now());
                            } else if last_diag_at.elapsed() >= Duration::from_secs(5) {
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
                                    buffered_ms,
                                    drift_ppm = stats.drift_adjust_ppm,
                                    "远端音频播放诊断（近 5 秒增量）"
                                );
                                last_diag_at = Instant::now();
                                last_diag_stats = stats;
                            }
                        }
                    }
                }
            }
        });
    tx
}
