//! 桌面内嵌被控端可热切换系统环回声卡的 Opus 音频采集与 Plane 1 Datagram 发送泵（`host_pumps_aux` 子模块）。
//!
//! 启动可靠性约束：建连初期端点未就绪、采集器创建失败、首包发送失败均为
//! 瞬时竞态，严禁任一失败导致整场无声——端点缺失时周期复检、创建失败
//! 短退避重试、发送失败丢帧计数继续，全部失败路径留诊断日志定位卡点。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::media::AudioFrame;
use nndesk_media::{AudioCapturerFactory, audio_startup_retry_backoff, has_audio_capture_endpoint};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::IrohPeerTransport;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 生成可热切换系统环回声卡的 Opus 音频采集与 Plane 1 Datagram 发送泵（优先走活跃 WebRTC P2P `nndesk-media`）。
pub(crate) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    rebind_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let pump_started_at = Instant::now();
        let mut first_frame_sent = false;
        let mut consecutive_failures: u32 = 0;
        let mut idle_tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = rebind_notify.notified() => continue,
                    _ = idle_tick.tick() => continue,
                }
            }
            // 端点在建连瞬间可能尚未就绪（设备刚插拔/服务刚起）：复检等待，
            // 严禁直接退出泵导致整场无声且无任何日志。
            if !has_audio_capture_endpoint() {
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures == 1 || consecutive_failures % 10 == 0 {
                    warn!(
                        attempts = consecutive_failures,
                        elapsed_ms = pump_started_at.elapsed().as_millis(),
                        "系统环回音频采集端点未就绪，等待后复检"
                    );
                }
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = rebind_notify.notified() => continue,
                    _ = tokio::time::sleep(audio_startup_retry_backoff(consecutive_failures)) => continue,
                }
            }

            // 采集器创建含 WASAPI 激活等待（最长约 2s），放阻塞线程避免占用
            // Tokio 工作线程拖慢同会话的控制/视频任务。
            let selected = selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let create_started_at = Instant::now();
            let create_result = tokio::task::spawn_blocking(move || {
                let mut capturer = AudioCapturerFactory::create_system_loopback()?;
                if let Some(dev) = selected.as_deref()
                    && let Err(err) = capturer.select_device(Some(dev))
                {
                    warn!("切换至选定音频输出设备失败，沿用默认端点采集：{err}");
                }
                Ok::<_, nndesk_application::AppError>(capturer)
            })
            .await;
            let mut capturer = match create_result {
                Ok(Ok(capturer)) => capturer,
                Ok(Err(err)) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    warn!(
                        attempts = consecutive_failures,
                        create_elapsed_ms = create_started_at.elapsed().as_millis(),
                        elapsed_ms = pump_started_at.elapsed().as_millis(),
                        "创建系统环回音频采集器失败，短退避后重试：{err}"
                    );
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = rebind_notify.notified() => continue,
                        _ = tokio::time::sleep(audio_startup_retry_backoff(consecutive_failures)) => continue,
                    }
                }
                Err(join_err) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    warn!(
                        attempts = consecutive_failures,
                        "音频采集器创建任务异常结束，短退避后重试：{join_err}"
                    );
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = tokio::time::sleep(audio_startup_retry_backoff(consecutive_failures)) => continue,
                    }
                }
            };
            consecutive_failures = 0;
            debug!(
                create_elapsed_ms = create_started_at.elapsed().as_millis(),
                elapsed_ms = pump_started_at.elapsed().as_millis(),
                "系统环回音频采集器已创建"
            );
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioFrame>(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::Relaxed) {
                    match capturer.capture_next(20) {
                        Ok(Some(f)) => {
                            if tx.blocking_send(f).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!("系统环回音频采集失败，将重建采集器：{err}");
                            break;
                        }
                    }
                }
            });
            let mut consecutive_send_failures: u64 = 0;
            while audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = rebind_notify.notified() => break,
                    maybe = rx.recv() => match maybe {
                        Some(frame) => {
                            let pkt = DatagramPacket::OpusAudio {
                                seq: frame.seq,
                                timestamp_us: frame.timestamp_us,
                                channels: frame.channels,
                                frame_ms: frame.frame_ms,
                                payload: frame.payload,
                            };
                            // 首包发送失败多为通道未就绪的瞬时竞态：丢帧计数继续，
                            // 严禁退出泵导致整场无声；会话真断开由 session_cancel 收尾。
                            match webrtc_slot.send_datagram_prefer_p2p(&peer_audio, &pkt).await {
                                Ok(()) => {
                                    if !first_frame_sent {
                                        first_frame_sent = true;
                                        info!(
                                            elapsed_ms = pump_started_at.elapsed().as_millis(),
                                            "远端音频首帧已发送"
                                        );
                                    }
                                    consecutive_send_failures = 0;
                                }
                                Err(err) => {
                                    consecutive_send_failures += 1;
                                    if consecutive_send_failures == 1
                                        || consecutive_send_failures % 100 == 0
                                    {
                                        warn!(
                                            consecutive_send_failures,
                                            elapsed_ms = pump_started_at.elapsed().as_millis(),
                                            "发送远端音频帧失败，丢帧继续重试：{err}"
                                        );
                                    }
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
            audio_stop.cancel();
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            // 采集线程异常退出后短暂退避再重建，避免设备持续故障时忙等重建。
            if audio_enabled.load(Ordering::Relaxed) && !session_cancel.is_cancelled() {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = rebind_notify.notified() => continue,
                    _ = tokio::time::sleep(Duration::from_millis(150)) => continue,
                }
            }
        }
    })
}
