//! 无头被控端媒体运行器启动（三级显存零拷贝回退）、帧桥接、静止感知 ABR 与音频环回发送任务（`session_pumps` 子模块）。
//!
//! @author kongweiguang

#[path = "session_pumps_vram.rs"]
mod vram;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, HostSessionOrchestrator, SessionTopologySyncState,
    StreamNegotiation,
    ports::media::{AudioFrame, DisplayInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::{SessionId, StreamProfile, VideoCodecKind};
use nndesk_media::{
    AudioCapturerFactory, AudioSendPacer, CaptureFactory, EffectiveVideoFormat, FrameBufferPool,
    HostMediaConfig, HostMediaRunner, STREAM_AUDIO_CHANNELS, SYSTEM_AUDIO_FRAME_MS,
    audio_startup_retry_backoff, capture::is_display_resolution_drifted,
    has_audio_capture_endpoint, system_silence_opus_payload,
};
use nndesk_protocol::{DatagramPacket, DisplayDescriptor};
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    SessionPumpDeps,
    session_cursor::{CursorPublisher, CursorTransport},
    subordinate::SubordinateDisplayMap,
};
use crate::{
    host_ext_handlers::WebRtcSessionSlot, host_net_diag::default_platform_capture_backend_label,
};

/// 启动无头会话唯一的光标 FIFO 消费者，与桌面宿主共用有界确认语义。
pub(super) fn spawn_cursor_publisher(
    peer: Arc<IrohPeerTransport>,
    slot: WebRtcSessionSlot,
    cancel: CancellationToken,
) -> (CursorPublisher, JoinHandle<()>) {
    let transport: CursorTransport = Arc::new(move |message| {
        let peer = Arc::clone(&peer);
        let slot = slot.clone();
        Box::pin(async move { slot.send_control_prefer_p2p(&peer, &message).await.is_ok() })
    });
    CursorPublisher::spawn(transport, 64, cancel)
}

/// 根据宿主机基础 `StreamProfile` 与真实协商出的 `StreamNegotiation` 合成会话初始有效配置。
pub fn build_negotiated_stream_profile(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> StreamProfile {
    let mut profile = base.clone();
    profile.preferred_codec = negotiated.selected_codec;
    profile.chroma = negotiated.chroma;
    profile.color_depth = negotiated.color_depth;
    profile.target_fps = negotiated.target_fps.clamp(1, 240);
    profile.audio_enabled = negotiated.audio_enabled;
    let init_kbps = negotiated.initial_bitrate_kbps.max(256);
    profile.min_bitrate_kbps = base.min_bitrate_kbps.min(init_kbps).max(256);
    profile.max_bitrate_kbps = base
        .max_bitrate_kbps
        .max(init_kbps)
        .max(profile.min_bitrate_kbps);
    profile
}

/// 使用协商后的真实 `StreamProfile` 与初始码率构造 `AbrController`。
pub fn build_negotiated_abr_controller(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> AbrController {
    let negotiated_profile = build_negotiated_stream_profile(base, negotiated);
    let mut cfg = AbrConfig::from_profile(&negotiated_profile);
    cfg.initial_bitrate_kbps = negotiated
        .initial_bitrate_kbps
        .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
    AbrController::new(cfg)
}

/// 无头被控端媒体运行器启动结果：同时携带权威生效编码格式、归一化配置与采集后端短标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub effective: EffectiveVideoFormat,
    pub encoder_config: EncoderConfig,
    pub hw_encode: bool,
    pub capture_backend: &'static str,
}

/// 在后台阻塞线程拉起无头被控端媒体运行器并返回权威生效格式与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<StartedHostMedia, AppError> {
    let h264_hint = resolve_h264_profile_hint(peer_capabilities);
    let request = nndesk_media::EncoderSelectionRequest::new(
        codec,
        enc_cfg,
        deps.prefer_hardware_encoder,
        peer_capabilities.supported_codecs.clone(),
        h264_hint,
    );
    start_host_media_runner_with_request(deps, request, media_config, pool).await
}

/// 按候选选择请求（含运行期 `resume_after` 恢复）启动无头被控端媒体运行器。
pub(crate) async fn start_host_media_runner_with_request(
    deps: &SessionPumpDeps,
    request: nndesk_media::EncoderSelectionRequest,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
) -> Result<StartedHostMedia, AppError> {
    let prefer_hw = request.prefer_hardware;
    let prefer_vram = deps.prefer_vram_zero_copy && request.resume_after.is_none();
    let capturer_factory = Arc::clone(&deps.capturer_factory);
    let encoder_override = deps.encoder_override.clone();
    let h264_hint = request.h264_profile_hint;

    tokio::task::spawn_blocking(move || {
        if prefer_vram
            && let Some(started) = vram::try_spawn_zero_copy_host_runner(
                prefer_vram,
                prefer_hw,
                request.codec,
                &request.config,
                h264_hint,
                &media_config,
                &pool,
            )
        {
            return Ok(started);
        }

        let selected = nndesk_media::select_encoder(&request, encoder_override.as_ref(), None)?;
        let effective = selected.effective;
        let encoder_config = selected.config;
        let hw_encode = effective.hw_accelerated;
        let encoder = selected.encoder;
        let display_id = media_config.initial_display_id;
        let requested_cursor_mode = media_config.cursor_capture_mode;
        let pool_for_cap = pool.clone();
        let runner = HostMediaRunner::spawn_validated_with_capturer_builder(
            move || {
                let mut capturer = (capturer_factory)(display_id, pool_for_cap.clone())?;
                match capturer.set_cursor_capture_mode(requested_cursor_mode) {
                    Ok(_) => Ok(capturer),
                    Err(AppError::InvalidState(_))
                        if capturer.backend_label() == Some("PipeWire") =>
                    {
                        // 默认 Wayland 工厂可能已按 Excluded 完成 Portal 协商；先销毁旧会话再按新形态重建，避免二次授权串台。
                        drop(capturer);
                        CaptureFactory::create_with_cursor_mode(
                            Some(display_id),
                            pool_for_cap,
                            requested_cursor_mode,
                        )
                        .map(|(_, capturer)| capturer)
                    }
                    Err(err) => Err(err),
                }
            },
            encoder,
            media_config,
            Some(pool),
        )?;
        let capture_backend = runner
            .capture_backend_label()
            .unwrap_or_else(default_platform_capture_backend_label);
        Ok(StartedHostMedia {
            runner,
            effective,
            encoder_config,
            hw_encode,
            capture_backend,
        })
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动无头被控端媒体管线异常：{err}")))?
}

/// 为单个 `HostMediaRunner` 挂载零拷贝直连视频入队任务；光标由共享邮箱泵驱动。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    peer: Arc<IrohPeerTransport>,
    subordinate_runners: SubordinateDisplayMap,
    bridge_cancel: CancellationToken,
    runner_generation: u64,
) -> JoinHandle<()> {
    let encoded_rx = runner.encoded_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    tokio::task::spawn_blocking(move || {
        while !video_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if let Err(err) = subordinate_runners.send_sequenced_video_frame_owned(
                        &peer,
                        frame.header,
                        frame.payload,
                        runner_generation,
                    ) {
                        debug!("无头被控端视频发送流结束：{err}");
                        break;
                    }
                }
                Err(err) if err.is_timeout() => {}
                Err(_) => break,
            }
        }
    })
}

/// 将协议层 `DisplayDescriptor` 还原为注入器所需的 `DisplayInfo` 快照，供多会话同步输入边界。
fn descriptors_to_display_infos(descriptors: &[DisplayDescriptor]) -> Vec<DisplayInfo> {
    descriptors
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect()
}

/// 运行期采集分辨率漂移自愈同步上下文：按会话追踪已送达的拓扑代际、核对代际防过期覆盖并重试失败发送。
pub(super) struct TopologyDriftSync {
    pub session_id: SessionId,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub allow_live_enumerate: bool,
}

/// 同一目标连续下发切屏命令的上限；达到上限后仍以实际采集 ID 为准，不再刷无效重试。
pub(super) const MAX_DISPLAY_SWITCH_RETRIES: u8 = 8;

/// 切屏待办的单步决策，将“已确认”“可重发”和“停止无效重试”显式分开。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DisplaySwitchAction {
    Send,
    Confirmed,
    Exhausted,
}

/// 优先确认实际采集 ID；只有尚未达到目标且重试未耗尽时才允许继续下发命令。
pub(super) const fn display_switch_action(
    active_display_id: u16,
    target_display_id: u16,
    retries: u8,
) -> DisplaySwitchAction {
    if active_display_id == target_display_id {
        DisplaySwitchAction::Confirmed
    } else if retries >= MAX_DISPLAY_SWITCH_RETRIES {
        DisplaySwitchAction::Exhausted
    } else {
        DisplaySwitchAction::Send
    }
}

/// 收敛切屏决策：确认只清待办而不补满预算，真实帧纠偏可继续使用剩余额度；耗尽状态保持锁存。
pub(super) fn settle_display_switch(
    action: DisplaySwitchAction,
    pending_display_switch: &mut Option<u16>,
    _display_switch_retries: &mut u8,
) {
    if action != DisplaySwitchAction::Send {
        *pending_display_switch = None;
    }
}

/// 将 pending 切屏状态绑定到当前 runner 实例；新实例获得独立重试预算，同实例耗尽不会被重置。
/// runner 缺失时只清除待办，保留实例身份和耗尽锁存，避免同一实例短暂离开后重新获得预算。
pub(super) fn sync_runner_switch_state(
    last_runner_instance_id: &mut Option<u64>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    current_runner: Option<(u64, u16)>,
    desired_display_id: Option<u16>,
) {
    match current_runner {
        Some((instance_id, active_display_id)) if *last_runner_instance_id != Some(instance_id) => {
            *last_runner_instance_id = Some(instance_id);
            *display_switch_retries = 0;
            *pending_display_switch =
                desired_display_id.filter(|target| *target != active_display_id);
        }
        Some((_, active_display_id)) => {
            if *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && let Some(target) = desired_display_id
                && (active_display_id != target || pending_display_switch.is_some())
            {
                *pending_display_switch = Some(target);
            }
        }
        None => {
            *pending_display_switch = None;
        }
    }
}

/// 读取权威主屏 ID：有 runner 时只信采集线程确认值；fallback 惰性求值，仅无 runner 时读取编排器。
pub(super) fn effective_primary_display_id(
    runner: &Mutex<Option<HostMediaRunner>>,
    fallback: impl FnOnce() -> Option<u16>,
) -> u16 {
    runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or_else(
            || fallback().unwrap_or(0),
            HostMediaRunner::active_display_id,
        )
}

/// 无头被控端 250ms ABR 循环与运行期拓扑漂移同步参数包。
pub(super) struct AbrTaskArgs {
    pub peer: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub streams: SubordinateDisplayMap,
    pub media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub abr: Arc<Mutex<AbrController>>,
    pub active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub drift_sync: TopologyDriftSync,
    pub cancel: CancellationToken,
}

/// 复用 250ms ABR 循环重试拓扑探测，保留漂移设备身份，避免旧帧阻塞拔屏后的输入恢复。
///
/// 设计约束：启动、切屏及每次码率决策落地后，均通过 `rebalance_with_peer` 将编码端
/// 本轮权威分配快照同步到传输层，不再另用旧主屏约定独立调整发送槽位。
/// 切屏命令入队不视为完成；只有实际 ID 确认才换白名单，同一目标最多重试 8 次。
pub(super) fn spawn_abr_task(args: AbrTaskArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let AbrTaskArgs {
            peer,
            webrtc_slot,
            streams,
            media_runner,
            abr,
            active_enc_cfg,
            drift_sync,
            cancel,
        } = args;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        let mut sync_state = SessionTopologySyncState::for_startup();
        let mut last_active_display = drift_sync
            .orchestrator
            .active_display_id(drift_sync.session_id);
        streams.bind_peer(&peer);
        let initial_primary_id = effective_primary_display_id(&media_runner, || {
            drift_sync
                .orchestrator
                .active_display_id(drift_sync.session_id)
        });
        streams.rebalance_with_peer(initial_primary_id, &peer);
        let mut pending_display_switch: Option<u16> = None;
        let mut display_switch_retries = 0u8;
        let mut last_runner_instance_id: Option<u64> = None;
        let mut request_primary_idr_next_tick = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    // 每拍只持有一次主运行器锁：采集统计、切屏状态转换和命令调用共用同一短作用域。
                    let current_active = drift_sync
                        .orchestrator
                        .active_display_id(drift_sync.session_id);
                    if current_active != last_active_display {
                        last_active_display = current_active;
                        if pending_display_switch != current_active {
                            pending_display_switch = current_active;
                        }
                    }
                    let mut switch_to_confirm = None;
                    let (is_deferred_recovery, captured_dims, effective_primary_id) = {
                        let runner_guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
                        let current_runner = runner_guard
                            .as_ref()
                            .map(|runner| (runner.instance_id(), runner.active_display_id()));
                        sync_runner_switch_state(
                            &mut last_runner_instance_id,
                            &mut pending_display_switch,
                            &mut display_switch_retries,
                            current_runner,
                            current_active,
                        );
                        let cursor_route_diverged = current_active.is_some_and(|target| {
                            streams.primary_cursor_route_needs_recovery(target)
                        });
                        if cursor_route_diverged
                            && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                            && pending_display_switch.is_none()
                            && let Some(target) = current_active
                        {
                            pending_display_switch = Some(target);
                        }
                        if let Some(target_display) = pending_display_switch
                            && let Some(runner) = runner_guard.as_ref()
                        {
                            let action = if cursor_route_diverged
                                && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                            {
                                // 真实采集已到目标但光标仍绑定旧屏时必须重新确认并建立新待办，
                                // 不能按 display_switch_action 的 Confirmed 分支只请求 IDR 后清待办。
                                DisplaySwitchAction::Send
                            } else {
                                display_switch_action(
                                    runner.active_display_id(),
                                    target_display,
                                    display_switch_retries,
                                )
                            };
                            match action {
                                DisplaySwitchAction::Confirmed => runner.request_idr(),
                                DisplaySwitchAction::Exhausted => {
                                    tracing::warn!(
                                        session_id = %drift_sync.session_id,
                                        display_id = target_display,
                                        actual_display_id = runner.active_display_id(),
                                        max_retries = MAX_DISPLAY_SWITCH_RETRIES,
                                        "无头被控端切屏重试耗尽仍未确认，保留实际主屏并停止重发"
                                    );
                                }
                                DisplaySwitchAction::Send => {
                                    switch_to_confirm = Some(target_display);
                                }
                            }
                            settle_display_switch(
                                action,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                            );
                        }
                        if request_primary_idr_next_tick {
                            if let Some(runner) = runner_guard.as_ref() {
                                runner.request_idr();
                            }
                            request_primary_idr_next_tick = false;
                        }
                        let effective_primary_id = runner_guard.as_ref().map_or_else(
                            || current_active.unwrap_or(0),
                            HostMediaRunner::active_display_id,
                        );
                        let (is_deferred_recovery, captured_dims) = runner_guard
                            .as_ref()
                            .map_or((false, None), |runner| {
                                (
                                    runner.is_in_deferred_recovery(),
                                    runner.captured_display_dimensions(),
                                )
                            });
                        (is_deferred_recovery, captured_dims, effective_primary_id)
                    };
                    if let Some(target_display) = switch_to_confirm {
                        display_switch_retries = display_switch_retries.saturating_add(1);
                        match streams
                            .confirm_primary_display_switch(target_display, "")
                            .await
                        {
                            Ok(_) => settle_display_switch(
                                DisplaySwitchAction::Confirmed,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                            ),
                            Err(err) => tracing::warn!(
                                session_id = %drift_sync.session_id,
                                display_id = target_display,
                                attempt = display_switch_retries,
                                max_retries = MAX_DISPLAY_SWITCH_RETRIES,
                                "无头被控端确认切屏失败，保留待确认状态：{err}"
                            ),
                        }
                    }
                    let resync_requested = drift_sync
                        .injector
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take_topology_resync_requested();
                    let (base_gen, cached_displays) =
                        drift_sync.orchestrator.displays_with_generation();
                    let drifted = captured_dims.and_then(|(cap_id, cap_w, cap_h)| {
                        cached_displays
                            .iter()
                            .find(|d| d.id == cap_id)
                            .filter(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                            .map(|display| (display, cap_w, cap_h))
                    });
                    let now = Instant::now();
                    if drift_sync.allow_live_enumerate
                        && sync_state.should_probe_drift(
                            now,
                            Duration::from_secs(1),
                            resync_requested,
                            drifted.is_some(),
                        )
                    {
                        sync_state.mark_probed(now);
                        let refreshed = tokio::task::spawn_blocking(|| {
                            CaptureFactory::enumerate_displays().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
                        if !cancel.is_cancelled() && drifted.is_none_or(|(previous, cap_w, cap_h)| {
                            sync_state.accepts_drift_probe(previous, &descriptors, |display| {
                                !is_display_resolution_drifted(display.width, display.height, cap_w, cap_h)
                            })
                        }) {
                            let _ = sync_state.commit_probe(
                                &drift_sync.orchestrator,
                                drift_sync.session_id,
                                base_gen,
                                descriptors,
                            );
                        }
                    }
                    if let Some((cur_gen, need_inj_sync, descriptors)) =
                        sync_state.pending_delivery(&drift_sync.orchestrator, drift_sync.session_id)
                    {
                        if need_inj_sync {
                            let mut injector = drift_sync.injector.lock().unwrap_or_else(|p| p.into_inner());
                            if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) {
                                injector.update_displays(descriptors_to_display_infos(&descriptors));
                                sync_state.mark_injector_synced(cur_gen);
                            }
                        }
                        if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) && webrtc_slot
                            .send_control_prefer_p2p(
                                &peer,
                                &ControlMessage::DisplayTopology(descriptors),
                            )
                            .await
                            .is_ok()
                        {
                            sync_state.mark_delivered(cur_gen);
                        }
                    }
                    if is_deferred_recovery {
                        // 锁屏/息屏延迟恢复期没有真实采集帧，暂停 ABR 采样避免把过渡态零吞吐误判为拥塞降码率。
                        streams.rebalance_with_peer(effective_primary_id, &peer);
                        continue;
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer, is_keepalive);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe_with_activity(&sample, activity)
                    };
                    {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(250, 1_500);
                        if decision.recommended_bitrate_kbps < cfg.bitrate_kbps || diff >= min_diff || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                        }
                    }
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    streams.rebalance_with_peer(effective_primary_id, &peer);
                    if trigger_idr {
                        last_abr_idr_at = Some(Instant::now());
                        streams.request_idr_all();
                        request_primary_idr_next_tick = true;
                    }
                }
            }
        }
    })
}

/// 先订阅广播再取设备快照，使快照之后的改动在本轮采集器的整个生命周期内都可观察。
fn observe_output_device<'a>(
    selected: &Mutex<Option<String>>,
    changes: &'a Notify,
) -> (Option<String>, tokio::sync::futures::Notified<'a>) {
    let changed = changes.notified();
    let device = selected.lock().unwrap_or_else(|p| p.into_inner()).clone();
    (device, changed)
}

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

/// 每轮采集共用同一设备变更订阅，以覆盖配置采集器及异步发送数据报期间的热切换。
///
/// 启动可靠性约束：建连初期端点未就绪、采集器创建失败、首包发送失败均为
/// 瞬时竞态，严禁任一失败导致整场无声——端点缺失时周期复检、创建失败
/// 短退避重试、发送失败丢帧计数继续，全部失败路径留诊断日志定位卡点。
pub(super) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    audio_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let pump_started_at = Instant::now();
        info!(
            audio_enabled = audio_enabled.load(Ordering::SeqCst),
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
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::SeqCst) {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = notified => continue,
                    }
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
                    _ = audio_notify.notified() => continue,
                    _ = tokio::time::sleep(audio_startup_retry_backoff(consecutive_failures)) => continue,
                }
            }

            // 设备变更订阅须在创建采集器前注册，覆盖创建与发送期间的热切换通知。
            let (target_dev, changed) =
                observe_output_device(&selected_output_device, &audio_notify);
            tokio::pin!(changed);
            // 采集器创建含 WASAPI 激活等待（最长约 2s），放阻塞线程避免占用
            // Tokio 工作线程拖慢同会话的控制/视频任务。
            let create_started_at = Instant::now();
            let create_result = tokio::task::spawn_blocking(move || {
                let mut capturer = AudioCapturerFactory::create_system_loopback()?;
                if let Some(dev) = target_dev.as_deref()
                    && let Err(err) = capturer.select_device(Some(dev))
                {
                    warn!("切换至选定音频输出设备失败，沿用默认端点采集：{err}");
                }
                Ok::<_, AppError>(capturer)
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
                        _ = audio_notify.notified() => continue,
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
            let (tx, mut rx) = mpsc::channel(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(50) {
                        Ok(Some(frame)) => {
                            if tx.blocking_send(frame).is_err() {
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
                if !audio_enabled.load(Ordering::SeqCst) {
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
                if pending.is_some() {
                    // 提前到达的帧持有到节拍点再发，不突发；等待期间仍响应取消与设备变更。
                    let Some(deadline) = pacer.next_deadline() else {
                        break;
                    };
                    let wait = deadline.saturating_sub(pump_started_at.elapsed());
                    tokio::select! {
                        _ = audio_stop.cancelled() => break 'paced,
                        _ = &mut changed => break 'paced,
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
                        // 500ms 超时回循环顶复检 audio_enabled/看门狗，防无限阻塞。
                        tokio::select! {
                            _ = audio_stop.cancelled() => break 'paced,
                            _ = &mut changed => break 'paced,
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
                            _ = &mut changed => break 'paced,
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
            if audio_enabled.load(Ordering::SeqCst) && !session_cancel.is_cancelled() {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = audio_notify.notified() => continue,
                    _ = tokio::time::sleep(rebuild_backoff) => continue,
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "../tests/suites/audio_device_change.rs"]
mod audio_device_change;
