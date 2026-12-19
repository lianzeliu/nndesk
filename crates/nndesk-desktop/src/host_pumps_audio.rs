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

/// 首个真实帧看门狗时限：采集器创建后超过该时长仍无真实帧即判定采集死亡并重建。
const FIRST_REAL_FRAME_WATCHDOG: Duration = Duration::from_secs(3);
/// 真实帧停滞看门狗时限：已有真实帧后连续超过该时长无真实帧即判定采集死亡并重建。
///
/// 设计约束：合法静音时 WASAPI 保活应持续产帧，无真实帧即采集异常；
/// 静音补帧会掩盖采集死亡，故以真实帧而非已发送帧为判据。
const REAL_FRAME_STALL_WATCHDOG: Duration = Duration::from_secs(5);
/// 静音补帧连续超过该时长时告警一次，提示采集可能已停滞（看门狗重建前先留痕）。
const SILENCE_FILL_WARN_AFTER: Duration = Duration::from_secs(1);
/// 单帧发送超时：防 QUIC/WebRTC 发送阻塞卡死整个音频泵，超时按发送失败丢帧计数。
const AUDIO_SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// 冗余重发上一帧的发送超时：只给补包一次短机会，绝不拖延当前帧节拍。
const AUDIO_REDUNDANCY_SEND_TIMEOUT: Duration = Duration::from_millis(20);

/// 单轮采集器的真实帧看门狗状态：跟踪首帧、最近真实帧与静音补帧计数。
///
/// 设计约束：每轮重建采集器时新建；静音补帧只计数、不刷新真实帧时间，
/// 避免补帧掩盖采集死亡；真实帧恢复时清零计数并解除静音告警锁存。
struct CaptureWatchdog {
    capturer_started_at: Instant,
    last_real_frame_at: Option<Instant>,
    silence_frames_since_real: u64,
    silence_warned: bool,
}

impl CaptureWatchdog {
    /// 以采集线程启动时刻为起点新建看门狗，首帧时限从该时刻起算。
    fn new(capturer_started_at: Instant) -> Self {
        Self {
            capturer_started_at,
            last_real_frame_at: None,
            silence_frames_since_real: 0,
            silence_warned: false,
        }
    }

    /// 记录一帧真实采集帧：首帧到达与静音告警后的恢复均留 info 日志，并清零静音计数。
    fn on_real_frame(&mut self, pump_started_at: Instant) {
        let now = Instant::now();
        match self.last_real_frame_at {
            None => info!(
                elapsed_ms = pump_started_at.elapsed().as_millis(),
                since_capturer_ms = now.duration_since(self.capturer_started_at).as_millis(),
                "系统环回音频采集器首个真实帧已到达"
            ),
            Some(last) if self.silence_warned => info!(
                elapsed_ms = pump_started_at.elapsed().as_millis(),
                since_last_real_ms = now.duration_since(last).as_millis(),
                silence_frames = self.silence_frames_since_real,
                "系统环回音频真实帧已恢复，结束静音补帧"
            ),
            Some(_) => {}
        }
        self.last_real_frame_at = Some(now);
        self.silence_frames_since_real = 0;
        self.silence_warned = false;
    }

    /// 记录一帧静音补帧：距上次真实帧超过阈值时 warn 一次，真实帧恢复前不重复刷屏。
    fn on_silence_frame(&mut self, pump_started_at: Instant) {
        self.silence_frames_since_real += 1;
        if !self.silence_warned
            && let Some(last) = self.last_real_frame_at
            && last.elapsed() >= SILENCE_FILL_WARN_AFTER
        {
            self.silence_warned = true;
            warn!(
                elapsed_ms = pump_started_at.elapsed().as_millis(),
                since_last_real_ms = last.elapsed().as_millis(),
                silence_frames = self.silence_frames_since_real,
                "系统环回音频连续静音补帧超过 1 秒，采集可能停滞"
            );
        }
    }

    /// 检查看门狗是否触发：首帧超时或真实帧停滞超时均 warn 留痕并返回 true 要求重建采集器。
    fn check_tripped(&self, pump_started_at: Instant) -> bool {
        let (limit, since) = match self.last_real_frame_at {
            None => (
                FIRST_REAL_FRAME_WATCHDOG,
                self.capturer_started_at.elapsed(),
            ),
            Some(last) => (REAL_FRAME_STALL_WATCHDOG, last.elapsed()),
        };
        if since < limit {
            return false;
        }
        warn!(
            elapsed_ms = pump_started_at.elapsed().as_millis(),
            since_last_real_ms = ?self.last_real_frame_at.map(|last| last.elapsed().as_millis()),
            silence_frames = self.silence_frames_since_real,
            watchdog_limit_ms = limit.as_millis(),
            "系统环回音频采集看门狗触发：无真实帧超时，重建采集器"
        );
        true
    }
}

/// 发送一帧已定速的音频包并维护首帧与连续失败计数。
///
/// 设计约束：首包发送失败多为通道未就绪的瞬时竞态，丢帧计数继续，
/// 严禁退出泵导致整场无声；会话真断开由取消令牌收尾。单帧发送加
/// 1 秒超时，防 QUIC/WebRTC 发送阻塞卡死泵，超时计入连续失败并 warn。
/// 每拍先以普通 OpusAudio 包重发紧邻上一帧（AirHand 式一份冗余）：
/// 原包单丢时副本在 NetEq 播放前补齐免 PLC 拼接；原包已达时新旧
/// 接收端都按重复序号丢弃，无需新协议标签，旧端不会因未知包断开。
/// 冗余发送失败/超时不计数、不拖延当前帧，带宽由 256k 增至约 512k。
async fn send_paced_audio_frame(
    webrtc_slot: &WebRtcSessionSlot,
    peer_audio: &Arc<IrohPeerTransport>,
    pkt: &DatagramPacket,
    previous_packet: &mut Option<DatagramPacket>,
    first_frame_sent: &mut bool,
    consecutive_send_failures: &mut u64,
    pump_started_at: Instant,
) {
    if let (
        Some(previous @ DatagramPacket::OpusAudio { seq: prev_seq, .. }),
        DatagramPacket::OpusAudio { seq, .. },
    ) = (previous_packet.as_ref(), pkt)
        && *prev_seq == seq.wrapping_sub(1)
    {
        let _ = tokio::time::timeout(
            AUDIO_REDUNDANCY_SEND_TIMEOUT,
            webrtc_slot.send_datagram_prefer_p2p(peer_audio, previous),
        )
        .await;
    }
    match tokio::time::timeout(
        AUDIO_SEND_TIMEOUT,
        webrtc_slot.send_datagram_prefer_p2p(peer_audio, pkt),
    )
    .await
    {
        Ok(Ok(())) => {
            if !*first_frame_sent {
                *first_frame_sent = true;
                info!(
                    elapsed_ms = pump_started_at.elapsed().as_millis(),
                    "远端音频首帧已发送"
                );
            }
            *consecutive_send_failures = 0;
        }
        Ok(Err(err)) => {
            *consecutive_send_failures += 1;
            if *consecutive_send_failures == 1 || (*consecutive_send_failures).is_multiple_of(100) {
                warn!(
                    consecutive_send_failures = *consecutive_send_failures,
                    elapsed_ms = pump_started_at.elapsed().as_millis(),
                    "发送远端音频帧失败，丢帧继续重试：{err}"
                );
            }
        }
        Err(_elapsed) => {
            *consecutive_send_failures += 1;
            warn!(
                consecutive_send_failures = *consecutive_send_failures,
                elapsed_ms = pump_started_at.elapsed().as_millis(),
                timeout_ms = AUDIO_SEND_TIMEOUT.as_millis(),
                "发送远端音频帧超时，丢帧继续重试"
            );
        }
    }
    // 无论当前帧本地发送成败都留作下一拍冗余：发送失败时副本正好补救。
    *previous_packet = Some(pkt.clone());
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
        info!(
            audio_enabled = audio_enabled.load(Ordering::Relaxed),
            "被控端音频发送泵已启动"
        );
        let mut first_frame_sent = false;
        let mut previous_audio_packet: Option<DatagramPacket>;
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
        let mut watchdog_rebuilds: u32 = 0;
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
            let applied_selected = selected.clone();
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
            previous_audio_packet = None;
            let mut pending: Option<AudioFrame> = None;
            let mut consecutive_send_failures: u64 = 0;
            let mut watchdog = CaptureWatchdog::new(Instant::now());
            let mut watchdog_tripped = false;
            'paced: loop {
                if !audio_enabled.load(Ordering::Relaxed) {
                    break;
                }
                if watchdog.check_tripped(pump_started_at) {
                    watchdog_tripped = true;
                    break;
                }
                // 发送停滞后积压陈旧帧不逐帧播完：队列深度超 4 帧时
                // 丢最旧只留最新 2 帧，序号缺口留给接收端 PLC 平滑隐藏，
                // 避免延迟永久抬升且丢帧拼接原样上网。
                if rx.len() > 4 {
                    while rx.len() > 2 {
                        match rx.try_recv() {
                            Ok(stale) => {
                                debug!(stale_seq = stale.seq, "音频发送积压丢弃陈旧帧保低延迟");
                            }
                            Err(_) => break,
                        }
                    }
                }
                // 设备变更 notify_waiters 可能在创建采集器期间丢失（无订阅者时不留存）：
                // 周期复检选定设备与创建时应用值，不一致即重建兜底。
                if *selected_output_device
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    != applied_selected
                {
                    info!(
                        elapsed_ms = pump_started_at.elapsed().as_millis(),
                        "选定音频输出设备已变更，重建采集器应用新设备"
                    );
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
                                &mut previous_audio_packet,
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
                        // 首帧未到不补静音：等真实帧锚定节拍，避免采集未就绪时先发静音；
                        // 500ms 超时回循环顶复检 audio_enabled/设备变更/看门狗，防无限阻塞。
                        tokio::select! {
                            _ = audio_stop.cancelled() => break 'paced,
                            _ = rebind_notify.notified() => break 'paced,
                            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                            maybe = rx.recv() => match maybe {
                                Some(frame) => {
                                    pacer.note_arrival(pump_started_at.elapsed());
                                    last_channels = frame.channels;
                                    last_frame_ms = frame.frame_ms;
                                    watchdog.on_real_frame(pump_started_at);
                                    watchdog_rebuilds = 0;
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
                                            &mut previous_audio_packet,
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
                    Some(_deadline) => {
                        // 无帧时等到静音宽限（节拍后两拍）再判定停滞：
                        // 宽限内到达的真实帧直接发送，绝不先补静音硬拼接。
                        let wait = pacer
                            .silence_deadline()
                            .unwrap_or_default()
                            .saturating_sub(pump_started_at.elapsed());
                        tokio::select! {
                            biased;
                            _ = audio_stop.cancelled() => break 'paced,
                            _ = rebind_notify.notified() => break 'paced,
                            maybe = rx.recv() => match maybe {
                                Some(frame) => {
                                    pacer.note_arrival(pump_started_at.elapsed());
                                    last_channels = frame.channels;
                                    last_frame_ms = frame.frame_ms;
                                    watchdog.on_real_frame(pump_started_at);
                                    watchdog_rebuilds = 0;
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
                                                &mut previous_audio_packet,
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
                                            watchdog.on_silence_frame(pump_started_at);
                                            send_paced_audio_frame(
                                                &webrtc_slot,
                                                &peer_audio,
                                                &pkt,
                                                &mut previous_audio_packet,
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
            // 回收采集线程结果必须留痕：panic 与超时未退出都是采集死亡的直接证据，
            // 严禁 let _ 吞掉；超时后任务被分离，旧采集器可能仍占用设备。
            match tokio::time::timeout(Duration::from_millis(500), cap_handle).await {
                Ok(Ok(())) => {}
                Ok(Err(join_err)) => warn!(
                    is_panic = join_err.is_panic(),
                    elapsed_ms = pump_started_at.elapsed().as_millis(),
                    "系统环回音频采集线程异常结束：{join_err}"
                ),
                Err(_) => warn!(
                    elapsed_ms = pump_started_at.elapsed().as_millis(),
                    "系统环回音频采集线程 500ms 内未退出，分离后继续重建"
                ),
            }
            // 看门狗连续重建走退避防忙等（真实帧恢复后计数清零）；
            // 其余退出（设备变更/开关切换）只短暂退避，设备变更通知可立即打断。
            let rebuild_backoff = if watchdog_tripped {
                watchdog_rebuilds = watchdog_rebuilds.saturating_add(1);
                audio_startup_retry_backoff(watchdog_rebuilds)
            } else {
                Duration::from_millis(150)
            };
            if audio_enabled.load(Ordering::Relaxed) && !session_cancel.is_cancelled() {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = rebind_notify.notified() => continue,
                    _ = tokio::time::sleep(rebuild_backoff) => continue,
                }
            }
        }
    })
}
