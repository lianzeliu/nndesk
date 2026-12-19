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
use nndesk_media::{
    AudioCapturerFactory, AudioSendPacer, STREAM_AUDIO_CHANNELS, SYSTEM_AUDIO_FRAME_MS,
    audio_startup_retry_backoff, has_audio_capture_endpoint, system_silence_opus_payload,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::IrohPeerTransport;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 发送一帧已定速的音频包并维护首帧与连续失败计数。
///
/// 设计约束：首包发送失败多为通道未就绪的瞬时竞态，丢帧计数继续，
/// 严禁退出泵导致整场无声；会话真断开由取消令牌收尾。
async fn send_paced_audio_frame(
    webrtc_slot: &WebRtcSessionSlot,
    peer_audio: &Arc<IrohPeerTransport>,
    pkt: &DatagramPacket,
    first_frame_sent: &mut bool,
    consecutive_send_failures: &mut u64,
    pump_started_at: Instant,
) {
    match webrtc_slot.send_datagram_prefer_p2p(peer_audio, pkt).await {
        Ok(()) => {
            if !*first_frame_sent {
                *first_frame_sent = true;
                info!(
                    elapsed_ms = pump_started_at.elapsed().as_millis(),
                    "远端音频首帧已发送"
                );
            }
            *consecutive_send_failures = 0;
        }
        Err(err) => {
            *consecutive_send_failures += 1;
            if *consecutive_send_failures == 1 || (*consecutive_send_failures).is_multiple_of(100) {
                warn!(
                    consecutive_send_failures = *consecutive_send_failures,
                    elapsed_ms = pump_started_at.elapsed().as_millis(),
                    "发送远端音频帧失败，丢帧继续重试：{err}"
                );
            }
        }
    }
}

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
        // 发送定速：严格 20ms 节拍发包，提前帧等节拍、超时补静音（见 AudioSendPacer）。
        // 静音模板只生成一次；生成失败时降级为只定速不补帧，序号缺口留给接收端 PLC。
        let mut pacer =
            AudioSendPacer::new(Duration::from_millis(u64::from(SYSTEM_AUDIO_FRAME_MS)));
        let silence_payload = match system_silence_opus_payload() {
            Ok(payload) => Some(payload),
            Err(err) => {
                warn!("生成静音补帧模板失败，发送泵降级为只定速不补帧：{err}");
                None
            }
        };
        let mut last_channels = STREAM_AUDIO_CHANNELS;
        let mut last_frame_ms = SYSTEM_AUDIO_FRAME_MS;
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
                    match capturer.capture_next(50) {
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
            // 采集器每轮重建后节拍重新锚定，线上序号跨重建连续。
            pacer.reset_beat();
            let mut pending: Option<AudioFrame> = None;
            let mut consecutive_send_failures: u64 = 0;
            'paced: loop {
                if !audio_enabled.load(Ordering::Relaxed) {
                    break;
                }
                if pending.is_some() {
                    // 提前到达的帧持有到节拍点再发，不突发；等待期间仍响应取消与设备变更。
                    let Some(deadline) = pacer.next_deadline() else {
                        break;
                    };
                    let wait = deadline.saturating_sub(pump_started_at.elapsed());
                    tokio::select! {
                        _ = audio_stop.cancelled() => break 'paced,
                        _ = rebind_notify.notified() => break 'paced,
                        _ = tokio::time::sleep(wait) => {}
                    }
                    let frame = pending.take().expect("pending 已确认存在");
                    match pacer.take_real_frame(
                        pump_started_at.elapsed(),
                        frame.seq,
                        frame.timestamp_us,
                    ) {
                        Some(seq) => {
                            let pkt = DatagramPacket::OpusAudio {
                                seq,
                                timestamp_us: frame.timestamp_us,
                                channels: frame.channels,
                                frame_ms: frame.frame_ms,
                                payload: frame.payload,
                            };
                            send_paced_audio_frame(
                                &webrtc_slot,
                                &peer_audio,
                                &pkt,
                                &mut first_frame_sent,
                                &mut consecutive_send_failures,
                                pump_started_at,
                            )
                            .await;
                        }
                        None => pending = Some(frame),
                    }
                    continue;
                }
                match pacer.next_deadline() {
                    None => {
                        // 首帧未到不补静音：阻塞等真实帧锚定节拍，避免采集未就绪时先发静音。
                        tokio::select! {
                            _ = audio_stop.cancelled() => break 'paced,
                            _ = rebind_notify.notified() => break 'paced,
                            maybe = rx.recv() => match maybe {
                                Some(frame) => {
                                    last_channels = frame.channels;
                                    last_frame_ms = frame.frame_ms;
                                    if let Some(seq) = pacer.take_real_frame(
                                        pump_started_at.elapsed(),
                                        frame.seq,
                                        frame.timestamp_us,
                                    ) {
                                        let pkt = DatagramPacket::OpusAudio {
                                            seq,
                                            timestamp_us: frame.timestamp_us,
                                            channels: frame.channels,
                                            frame_ms: frame.frame_ms,
                                            payload: frame.payload,
                                        };
                                        send_paced_audio_frame(
                                            &webrtc_slot,
                                            &peer_audio,
                                            &pkt,
                                            &mut first_frame_sent,
                                            &mut consecutive_send_failures,
                                            pump_started_at,
                                        )
                                        .await;
                                    }
                                }
                                None => break 'paced,
                            },
                        }
                    }
                    Some(deadline) => {
                        let wait = deadline.saturating_sub(pump_started_at.elapsed());
                        tokio::select! {
                            biased;
                            _ = audio_stop.cancelled() => break 'paced,
                            _ = rebind_notify.notified() => break 'paced,
                            maybe = rx.recv() => match maybe {
                                Some(frame) => {
                                    last_channels = frame.channels;
                                    last_frame_ms = frame.frame_ms;
                                    match pacer.take_real_frame(
                                        pump_started_at.elapsed(),
                                        frame.seq,
                                        frame.timestamp_us,
                                    ) {
                                        Some(seq) => {
                                            let pkt = DatagramPacket::OpusAudio {
                                                seq,
                                                timestamp_us: frame.timestamp_us,
                                                channels: frame.channels,
                                                frame_ms: frame.frame_ms,
                                                payload: frame.payload,
                                            };
                                            send_paced_audio_frame(
                                                &webrtc_slot,
                                                &peer_audio,
                                                &pkt,
                                                &mut first_frame_sent,
                                                &mut consecutive_send_failures,
                                                pump_started_at,
                                            )
                                            .await;
                                        }
                                        None => pending = Some(frame),
                                    }
                                }
                                None => break 'paced,
                            },
                            _ = tokio::time::sleep(wait) => {
                                // 节拍点无帧补静音，保持序号与时间线连续；
                                // 模板不可用或帧格式非系统立体声时只推进节拍不消耗序号。
                                let now = pump_started_at.elapsed();
                                match silence_payload.as_ref().filter(|_| {
                                    last_channels == STREAM_AUDIO_CHANNELS
                                        && last_frame_ms == SYSTEM_AUDIO_FRAME_MS
                                }) {
                                    Some(template) => {
                                        if let Some(stamp) = pacer.take_silence_frame(now) {
                                            let pkt = DatagramPacket::OpusAudio {
                                                seq: stamp.seq,
                                                timestamp_us: stamp.timestamp_us,
                                                channels: last_channels,
                                                frame_ms: last_frame_ms,
                                                payload: template.clone(),
                                            };
                                            send_paced_audio_frame(
                                                &webrtc_slot,
                                                &peer_audio,
                                                &pkt,
                                                &mut first_frame_sent,
                                                &mut consecutive_send_failures,
                                                pump_started_at,
                                            )
                                            .await;
                                        }
                                    }
                                    None => pacer.skip_beat(now),
                                }
                            }
                        }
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
