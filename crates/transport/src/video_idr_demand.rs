//! Plane 2 视频发送侧 GoP 参考链断裂拦截、150ms 节流合并 + 500ms 空队列催促 IDR 状态机
//! 与受控单帧时效写入守卫。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_domain::TransportPathKind;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    abr_config::AbrConfig,
    stats::{ConnectionPathSnapshot, duration_to_ceil_millis_u32},
    video_queue::VideoFrameBacklog,
};

/// 发送侧断链触发 `on_idr_needed` 回调的最小节流合并窗口（150ms），防止突发连丢时毫秒级风暴刷爆编码器。
pub const IDR_CALLBACK_THROTTLE: Duration = Duration::from_millis(150);

/// `skip_deltas_until_idr` 持续等待关键帧超时自动催促间隔（500ms），防止单次请求被重建/忙状态吞没后死锁。
pub const IDR_STALL_REMINDER_INTERVAL: Duration = Duration::from_millis(500);

/// 无耦合 IDR 请求回调签名（保持 `nndesk-transport` 与 `nndesk-media` 严格零横向依赖）。
pub type IdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// Relay / Connecting 路径队列目标滞留时长（80ms）：按耦合单槽速率换算在途字节预算，
/// 替代旧固定 192~384 KiB 字节水位，避免慢速中继出现数秒级 bufferbloat。
pub const RELAY_QUEUE_TARGET: Duration = Duration::from_millis(80);
const RELAY_DELTA_DEADLINE_MIN: Duration = Duration::from_millis(120);
const RELAY_DELTA_DEADLINE_MAX: Duration = Duration::from_millis(250);

/// 计算 Relay / Connecting 增量 P 帧最晚投递预算：`clamp(2 * queue_target, 120ms, 250ms)` = 160ms。
pub fn relay_delta_deadline() -> Duration {
    RELAY_QUEUE_TARGET
        .saturating_mul(2)
        .clamp(RELAY_DELTA_DEADLINE_MIN, RELAY_DELTA_DEADLINE_MAX)
}

/// 按链路字节速率计算出的视频发送耦合策略快照：
/// `slot_bps` 同时用于 GoP 流排空估算与增量预算等待，`budget_bytes` 为 80ms 队列目标对应的在途字节上限。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoLinkPacing {
    pub slot_bps: u64,
    pub budget_bytes: u64,
}

/// 计算 Relay / Connecting 统一速率耦合策略（字节/秒），不设 64 KiB/s 无条件速率地板。
///
/// 设计原因：旧实现按固定 RTT 档位返回固定字节预算与 64 KiB/s 排空地板，在 350~500 kbps 慢速中继上
/// 会把真实速率高估数倍导致预算等待失效、P 帧滞留 1~2.5 秒。这里统一按 `min(目标码率, cwnd/srtt)`
/// 计算聚合链路速率，再按活跃屏幕数一次均分得到单槽速率，并据此派生 80ms 字节预算。
pub fn compute_relay_link_pacing(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
    configured_target_kbps: u32,
) -> VideoLinkPacing {
    let rtt_ms = duration_to_ceil_millis_u32(rtt);
    let default_config = AbrConfig::default();
    let target_kbps = if configured_target_kbps > 0 {
        configured_target_kbps
    } else {
        default_config
            .effective_path_bitrate_cap(path, rtt_ms)
            .max(1)
    };
    let target_bps = u64::from(target_kbps).saturating_mul(1_000) / 8;
    let cwnd_bps = cwnd_bytes
        .filter(|cwnd| *cwnd > 0 && !rtt.is_zero())
        .map(|cwnd| {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            ((cwnd as f64) / srtt_secs).max(1.0) as u64
        });
    let link_bps = match (target_bps > 0, cwnd_bps) {
        (true, Some(cwnd_bps)) => target_bps.min(cwnd_bps),
        (true, None) => target_bps,
        (false, Some(cwnd_bps)) => cwnd_bps,
        (false, None) => {
            let (floor_kbps, _) = default_config.effective_path_bitrate_bounds(path, rtt_ms);
            u64::from(floor_kbps.max(1)).saturating_mul(1_000) / 8
        }
    };
    let slots = u64::try_from(active_display_slots.max(1)).unwrap_or(u64::MAX);
    let slot_bps = (link_bps / slots).max(1);
    // ceil(slot_bps * 80ms) = ceil(slot_bps * 80 / 1000)
    let budget_bytes = slot_bps.saturating_mul(80).saturating_add(999) / 1_000;
    VideoLinkPacing {
        slot_bps,
        budget_bytes: budget_bytes.max(1),
    }
}

pub(crate) const BACKPRESSURE_POLL_STEP: Duration = Duration::from_millis(5);

/// 单帧增量 P 帧准入裁决：允许写入、按字节超额等待，或超预算/超时丢弃并触发 GoP 恢复。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeltaAdmission {
    Admit,
    Wait(Duration),
    Drop,
}

/// 按“D == 0 优先 Drop”、常规帧 `U + F <= B` 与超大单帧 `U == 0 && F * 1e9 <= Rb * D_ns` 执行精确 Relay 准入。
///
/// 设计原因（对应冻结架构第 3 节第 6 项）：
/// - 必须先判 `remaining_deadline == 0 => Drop`，修复过期小帧在 `U + F <= B` 分支被误放行的缺陷；
/// - 常规帧 `F <= B` 仍使用保守常规速率 `R_0` 计算等待并受 `D` 封顶（调用方等待后须重采样）；
/// - 超大单帧 `F > B` 仅在 `U == 0` 且校验后的突发交付速率 `R_b` 足以在 `D` 内排空时放行，
///   全过程使用 `u128` 宽整数运算防止大字节数或长截止时间溢出，准入后调用方须将完整 `F` 计入 `U`。
pub fn evaluate_delta_admission_with_rb(
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    budget_bytes: u64,
    r0_bps: u64,
    rb_bps: u64,
    remaining_deadline: Duration,
) -> DeltaAdmission {
    if remaining_deadline.is_zero() {
        return DeltaAdmission::Drop;
    }
    let r0 = r0_bps.max(1);
    let rb = rb_bps.max(1);
    if frame_bytes <= budget_bytes {
        let total = estimated_unsent_bytes.saturating_add(frame_bytes);
        if total <= budget_bytes {
            return DeltaAdmission::Admit;
        }
        let excess_bytes = total.saturating_sub(budget_bytes);
        let wait_nanos = (excess_bytes as u128)
            .saturating_mul(1_000_000_000)
            .div_ceil(r0 as u128)
            .max(1);
        let wait =
            Duration::from_nanos(wait_nanos.min(u64::MAX as u128) as u64).min(remaining_deadline);
        return if wait.is_zero() {
            DeltaAdmission::Drop
        } else {
            DeltaAdmission::Wait(wait)
        };
    }
    let frame_nanos = (frame_bytes as u128).saturating_mul(1_000_000_000);
    let available_nanos = remaining_deadline.as_nanos().saturating_mul(rb as u128);
    if estimated_unsent_bytes == 0 && frame_nanos <= available_nanos {
        DeltaAdmission::Admit
    } else {
        DeltaAdmission::Drop
    }
}

/// 兼容单速率调用入口：缺省 `R_b = R_0`，直接委托 `evaluate_delta_admission_with_rb`。
pub fn evaluate_delta_admission(
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    budget_bytes: u64,
    slot_bps: u64,
    remaining_deadline: Duration,
) -> DeltaAdmission {
    evaluate_delta_admission_with_rb(
        estimated_unsent_bytes,
        frame_bytes,
        budget_bytes,
        slot_bps,
        slot_bps,
        remaining_deadline,
    )
}

/// 预算等待期间重新采样到的同源速率耦合策略与路径代次变化信号。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GopPacingSample {
    pub slot_bps: u64,
    pub budget_bytes: u64,
    pub route_changed: bool,
    /// 仅 Relay / Connecting 启用严格帧包含准入与超大单帧截止时间例外；Direct 保持既有宽松语义。
    pub strict_relay_pacing: bool,
}

/// 单步预算准入裁决：生产发送等待循环与确定性测试共用同一状态转换。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GopBudgetStep {
    /// 允许写入当前帧。
    Ready,
    /// 保持等待并按给定上限休眠后重评估。
    Wait(Duration),
    /// 丢弃当前帧并触发干净 GoP 恢复（或路径换代重置）。
    Drop,
}

/// 携带独立校验突发速率 `rb_bps` 的单步预算准入裁决。
pub fn evaluate_gop_budget_step_with_rb(
    sample: &GopPacingSample,
    rb_bps: u64,
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    remaining_deadline: Duration,
) -> GopBudgetStep {
    if sample.route_changed {
        return GopBudgetStep::Drop;
    }
    if sample.strict_relay_pacing {
        return match evaluate_delta_admission_with_rb(
            estimated_unsent_bytes,
            frame_bytes,
            sample.budget_bytes,
            sample.slot_bps,
            rb_bps,
            remaining_deadline,
        ) {
            DeltaAdmission::Admit => GopBudgetStep::Ready,
            DeltaAdmission::Wait(wait) => GopBudgetStep::Wait(wait),
            DeltaAdmission::Drop => GopBudgetStep::Drop,
        };
    }
    // Direct 同样执行帧包含准入：旧逻辑只查 unsent<=budget，unsent 贴满 2MiB 时
    // 还能再塞整帧，视频在途量可冲到预算+整帧并长期占满 cwnd，音频 datagram
    // 只能在发送队列里成串迟到。空流时单帧超预算仍放行，避免大帧永久卡死。
    if estimated_unsent_bytes == 0
        || estimated_unsent_bytes.saturating_add(frame_bytes) <= sample.budget_bytes
    {
        GopBudgetStep::Ready
    } else if remaining_deadline.is_zero() {
        GopBudgetStep::Drop
    } else {
        GopBudgetStep::Wait(remaining_deadline.min(BACKPRESSURE_POLL_STEP))
    }
}

/// 按当前注入的链路策略裁决单帧增量预算准入：
/// - Relay / Connecting 执行 `unsent + frame_bytes <= budget_bytes` 的严格帧包含准入与超大单帧例外；
/// - DirectLan / DirectWan 保持原有仅检查 `unsent <= max_bytes` 的宽松语义，绝不让单帧大小或剩余截止误触发 IDR 恢复。
pub fn evaluate_gop_budget_step(
    sample: &GopPacingSample,
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    remaining_deadline: Duration,
) -> GopBudgetStep {
    evaluate_gop_budget_step_with_rb(
        sample,
        sample.slot_bps,
        estimated_unsent_bytes,
        frame_bytes,
        remaining_deadline,
    )
}

const LAN_MIN_DRAIN_BPS: u64 = 4 * 1024 * 1024;
const LAN_MAX_DRAIN_BPS: u64 = 256 * 1024 * 1024;
const WAN_MIN_DRAIN_BPS: u64 = 512 * 1024;
const WAN_MAX_DRAIN_BPS: u64 = 32 * 1024 * 1024;
const DIRECT_MIN_DRAIN_BPS: u64 = 64 * 1024;
const DIRECT_MIN_IN_FLIGHT_BYTES: u64 = 16 * 1024;

/// 根据当前活跃路径类型、微秒精度 RTT、QUIC `cwnd` 与并发活跃屏幕数计算单条视频 GoP 流的有效排空速率（字节/秒）。
///
/// 设计原因与约束：
/// - DirectLan / DirectWan 保留既有 `cwnd / srtt` 与档位上下限调优；
/// - Relay / Connecting 统一委托速率耦合策略，按 `min(目标上限, cwnd/srtt) / 屏幕数` 计算，
///   彻底消除 `lost_bytes` 减法倒退、旧档位固定 64 KiB/s 地板高估与多屏重复均分问题。
pub fn estimate_gop_drain_rate_bps(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
) -> u64 {
    if matches!(
        path,
        TransportPathKind::Relay | TransportPathKind::Connecting
    ) {
        return compute_relay_link_pacing(path, rtt, cwnd_bytes, active_display_slots, 0).slot_bps;
    }
    let (floor_bps, ceiling_bps) = match path {
        TransportPathKind::DirectLan => (LAN_MIN_DRAIN_BPS, LAN_MAX_DRAIN_BPS),
        TransportPathKind::DirectWan => (WAN_MIN_DRAIN_BPS, WAN_MAX_DRAIN_BPS),
        TransportPathKind::Relay | TransportPathKind::Connecting => unreachable!(),
    };

    let raw_link_bps = match cwnd_bytes {
        Some(cwnd) if cwnd > 0 && !rtt.is_zero() => {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            let bdp_bps = (cwnd as f64) / srtt_secs;
            if bdp_bps >= ceiling_bps as f64 {
                ceiling_bps
            } else {
                (bdp_bps as u64).clamp(floor_bps, ceiling_bps)
            }
        }
        _ => floor_bps.saturating_mul(2).min(ceiling_bps),
    };

    let divisor = u64::try_from(active_display_slots.max(1)).unwrap_or(1);
    (raw_link_bps / divisor).max(DIRECT_MIN_DRAIN_BPS)
}

/// 单帧落盘所需的完整速率耦合解析结果：排空速率与预算等待门限必须同源，避免两套速率错配。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResolvedVideoPacing {
    pub(crate) slot_bps: u64,
    pub(crate) budget_bytes: u64,
    pub(crate) effective_kbps: u32,
    pub(crate) strict_relay_pacing: bool,
}

/// 按当前链路快照与目标码率解析统一发送策略：
/// Relay / Connecting 使用速率耦合 80ms 字节预算且不设 16 KiB 地板；DirectLan / DirectWan 保持既有字节窗口与排空调优。
pub(crate) fn resolve_video_pacing(
    link_snap: &ConnectionPathSnapshot,
    active_display_slots: usize,
    configured_target_kbps: u32,
) -> ResolvedVideoPacing {
    let slots = active_display_slots.max(1);
    let slots_u64 = u64::try_from(slots).unwrap_or(u64::MAX);
    let cwnd_bytes = link_snap.path_stats.as_ref().map(|stats| stats.cwnd);
    let is_relay_like = matches!(
        link_snap.path_kind,
        TransportPathKind::Relay | TransportPathKind::Connecting
    );
    let (slot_bps, budget_bytes) = if is_relay_like {
        let pacing = compute_relay_link_pacing(
            link_snap.path_kind,
            link_snap.rtt,
            cwnd_bytes,
            slots,
            configured_target_kbps,
        );
        (pacing.slot_bps, pacing.budget_bytes)
    } else {
        let mut slot_bps =
            estimate_gop_drain_rate_bps(link_snap.path_kind, link_snap.rtt, cwnd_bytes, slots);
        let (_, max_bytes) = in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);
        let mut budget_bytes = ((max_bytes as u64) / slots_u64).max(DIRECT_MIN_IN_FLIGHT_BYTES);
        if configured_target_kbps > 0 {
            // Direct 在途预算改时间耦合：固定 2MiB 在 30Mbps 下等于 559ms 视频量，
            // 与音频共用 cwnd/pacing 时足以把 datagram 堵到预缓冲之外。按目标码率
            // 50ms 封顶（30Mbps 约 187KiB），下限 64KiB 容纳正常帧突发。
            let target_bps = u64::from(configured_target_kbps).saturating_mul(1_000) / 8;
            let time_budget = (target_bps / slots_u64).saturating_mul(50) / 1_000;
            budget_bytes = budget_bytes.min(time_budget.clamp(64 * 1024, 512 * 1024));
            // 排空估算不得远超目标码率：裸 cwnd/srtt 在 1ms RTT 下可虚高到
            // 256MiB/s，估算 unsent 瞬间归零使预算门失效。钳到目标 2 倍。
            slot_bps = slot_bps.min((target_bps / slots_u64).saturating_mul(2).max(1));
        }
        (slot_bps, budget_bytes)
    };
    let slot_kbps = ((slot_bps.saturating_mul(8)) / 1_000).clamp(1, u64::from(u32::MAX)) as u32;
    let effective_kbps = if configured_target_kbps > 0 {
        nndesk_domain::stream::display_bitrate_kbps(configured_target_kbps, slots).min(slot_kbps)
    } else if is_relay_like || link_snap.path_stats.is_some() {
        slot_kbps
    } else {
        0
    };
    ResolvedVideoPacing {
        slot_bps,
        budget_bytes,
        effective_kbps,
        strict_relay_pacing: is_relay_like,
    }
}

/// 按当前活跃链路路径与实时 RTT 计算 Plane 2 允许的最大并发在途流数与最大未出网字节水位。
///
/// DirectLan / DirectWan 保持既有字节水位；Relay / Connecting 字节水位由默认 ABR 路径上限
/// 代入统一速率耦合策略的 80ms 窗口派生，彻底移除旧 192~384 KiB 固定字节档位。
pub fn in_flight_budget_for_link(path: TransportPathKind, rtt_ms: u32) -> (usize, usize) {
    match path {
        TransportPathKind::DirectLan => (6, 2_048 * 1024),
        TransportPathKind::DirectWan => (5, 768 * 1024),
        TransportPathKind::Relay | TransportPathKind::Connecting => {
            let streams = if rtt_ms >= 400 {
                2
            } else if rtt_ms >= 150 {
                3
            } else {
                4
            };
            let pacing = compute_relay_link_pacing(
                path,
                Duration::from_millis(u64::from(rtt_ms)),
                None,
                1,
                0,
            );
            let budget_bytes = usize::try_from(pacing.budget_bytes).unwrap_or(usize::MAX);
            (streams, budget_bytes)
        }
    }
}

/// 发送端 GoP 参考链断裂拦截与 `150ms 节流 + 500ms 催促` 纯确定性状态机。
#[derive(Clone, Debug, Default)]
pub struct SenderIdrDemandState {
    skip_deltas_until_idr: bool,
    skip_since: Option<Instant>,
    last_callback_at: Option<Instant>,
    pending_throttled_fire: bool,
    /// 首帧完整 IDR 排空保护期间抑制恢复回调，仅保留至多一个待触发恢复需求。
    recovery_suppressed: bool,
}

impl SenderIdrDemandState {
    /// 创建初始健康（不跳过 P 帧）的发送端 IDR 需求追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前是否因上一条 GoP 断裂而正在拦截丢弃孤立 P 帧、等待全新 IDR。
    pub fn is_skipping_deltas(&self) -> bool {
        self.skip_deltas_until_idr
    }

    /// 统一开关首帧完整 IDR 排空保护期间的恢复回调抑制：
    /// 保护期间 `on_gop_broken` 只合并至多一个待触发恢复需求且不回调，
    /// 同时 `poll_scheduled_callback` 与 `next_wakeup_delay` 都不再产生 0ms 紧循环。
    pub fn set_recovery_suppressed(&mut self, suppressed: bool) {
        self.recovery_suppressed = suppressed;
    }

    /// 返回当前是否处于首帧完整 IDR 排空保护的回调抑制期。
    pub fn is_recovery_suppressed(&self) -> bool {
        self.recovery_suppressed
    }

    /// 记录一次 GoP 参考链断裂事件（P 帧或关键帧超时 Reset、建流超时、或待发队列溢出/过期丢帧）：
    /// 立即置 `skip_deltas_until_idr = true`；保护抑制期间仅保留一个待触发需求并返回 `false`；
    /// 非抑制期间若距上次回调已满 `150ms` 则返回 `true` 立即执行回调，否则合并至节流尾沿。
    pub fn on_gop_broken(&mut self, now: Instant) -> bool {
        self.skip_deltas_until_idr = true;
        if self.skip_since.is_none() {
            self.skip_since = Some(now);
        }
        if self.recovery_suppressed {
            self.pending_throttled_fire = true;
            return false;
        }
        let throttle_ready = self
            .last_callback_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE);
        if throttle_ready {
            self.last_callback_at = Some(now);
            self.pending_throttled_fire = false;
            true
        } else {
            self.pending_throttled_fire = true;
            false
        }
    }

    /// 路径代次切换时彻底重置旧 epoch 的恢复计时与回调节流：
    /// 立即重新要求新链路发送干净 IDR，并把待触发回调置为可立即执行，
    /// 避免旧 epoch 的 `last_callback_at` 节流窗口或首帧排空抑制吞掉新链路的恢复请求。
    pub fn reset_for_route_epoch(&mut self, now: Instant) {
        self.skip_deltas_until_idr = true;
        self.skip_since = Some(now);
        self.last_callback_at = None;
        self.pending_throttled_fire = true;
        self.recovery_suppressed = false;
    }

    /// 当出队一帧新的 IDR 关键帧准备发送时调用：暂时解除 P 帧拦截，
    /// 但若该关键帧随后写出失败/超时 Reset，发送循环会再次调用 `on_gop_broken` 重新锁死拦截。
    pub fn on_keyframe_dequeued(&mut self) {
        self.skip_deltas_until_idr = false;
        self.pending_throttled_fire = false;
    }

    /// 当 IDR 关键帧真正完整写入 QUIC GoP 流后调用：彻底清除断链等待计时器。
    pub fn on_keyframe_sent(&mut self) {
        self.skip_deltas_until_idr = false;
        self.skip_since = None;
        self.pending_throttled_fire = false;
    }

    /// 轮询检查是否到达 `150ms` 节流合并尾沿或 `500ms` 持续未收到关键帧催促时刻。
    /// 首帧排空保护抑制期间返回 `false` 且不改写计时器，保护解除后统一重评估并触发待触发需求。
    pub fn poll_scheduled_callback(&mut self, now: Instant) -> bool {
        if !self.skip_deltas_until_idr || self.recovery_suppressed {
            return false;
        }
        if self.pending_throttled_fire
            && self
                .last_callback_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE)
        {
            self.pending_throttled_fire = false;
            self.last_callback_at = Some(now);
            return true;
        }
        let anchor = self.last_callback_at.or(self.skip_since);
        if anchor
            .is_some_and(|prev| now.saturating_duration_since(prev) >= IDR_STALL_REMINDER_INTERVAL)
        {
            self.last_callback_at = Some(now);
            return true;
        }
        false
    }

    /// 计算在队列空闲时下一次需要唤醒执行节流尾沿或 `500ms` 催促的等待时长。
    /// 首帧排空保护抑制期间返回 `None`，避免发送循环在 0ms 延迟上空转。
    pub fn next_wakeup_delay(&self, now: Instant) -> Option<Duration> {
        if !self.skip_deltas_until_idr || self.recovery_suppressed {
            return None;
        }
        if self.pending_throttled_fire {
            let elapsed = self
                .last_callback_at
                .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
            return Some(IDR_CALLBACK_THROTTLE.saturating_sub(elapsed));
        }
        let anchor = self.last_callback_at.or(self.skip_since)?;
        let elapsed = now.saturating_duration_since(anchor);
        Some(IDR_STALL_REMINDER_INTERVAL.saturating_sub(elapsed))
    }
}

/// 将 `read_exact` 错误精确判定为正常流尾（`false`）或流重置/半截截断（`true`）。
pub fn is_read_exact_stream_reset(
    err: &iroh::endpoint::ReadExactError,
    at_frame_boundary: bool,
) -> bool {
    use iroh::endpoint::{ReadError, ReadExactError};
    match err {
        ReadExactError::FinishedEarly(0) if at_frame_boundary => false,
        ReadExactError::FinishedEarly(_) => true,
        ReadExactError::ReadError(ReadError::Reset(_)) => true,
        ReadExactError::ReadError(ReadError::ConnectionLost(_)) => false,
        ReadExactError::ReadError(_) => true,
    }
}

/// 等待可选延迟：为 `None` 时挂起等待，供 `tokio::select!` 条件分支安全复用。
pub(crate) async fn wait_optional_delay(delay: Option<Duration>) {
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// 将发送端 GoP 参考链跳过标志原子同步至共享位以支持后置回调挂载，并在越过节流门限时触发 `on_idr_needed`。
pub(crate) fn sync_and_fire_idr_if_needed(
    idr_state: &SenderIdrDemandState,
    shared_skip_flag: &AtomicBool,
    should_fire: bool,
    on_idr_needed: &IdrNeededCallback,
) {
    shared_skip_flag.store(idr_state.is_skipping_deltas(), Ordering::Release);
    if should_fire {
        on_idr_needed();
    }
}

/// 单帧视频流发送阶段所需上下文，聚合抢占通知、时效预算与取消令牌避免过长参数列表。
pub struct VideoWriteGuard<'a> {
    pub budget: Duration,
    pub is_keyframe: bool,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
}

/// 单帧视频受控写入结果：用于驱动发送循环记录成功、`reset()` 弃旧或连接退出。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoWriteOutcome {
    Sent,
    Reset,
    ConnectionClosed,
}

/// 在单帧动态预算、队列抢占信号与取消令牌约束下执行任意异步视频写入 Future。
pub async fn execute_guarded_video_write<F, E>(
    write_fut: F,
    guard: VideoWriteGuard<'_>,
    is_connection_lost: impl Fn(&E) -> bool,
) -> VideoWriteOutcome
where
    F: std::future::Future<Output = Result<(), E>>,
{
    let deadline = tokio::time::sleep(guard.budget);
    tokio::pin!(deadline);
    tokio::pin!(write_fut);

    loop {
        let preempted = guard.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let already_preempted = guard
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(guard.is_keyframe);
        if already_preempted {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = guard.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut write_fut => {
                return match res {
                    Ok(()) => VideoWriteOutcome::Sent,
                    Err(ref err) if is_connection_lost(err) => {
                        VideoWriteOutcome::ConnectionClosed
                    }
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let should_preempt = guard
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(guard.is_keyframe);
                if should_preempt {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}

/// 按 `(display_id, route_epoch)` 严格隔离并合并 IDR 请求的调度器。
///
/// 设计原因：同屏同代次的突发连丢或重复流 Reset 必须在 `150ms` 窗口内合并为单次 IDR 触发，
/// 同时不同屏幕或切换至新 `route_epoch` 的恢复请求绝不互相节流或吞没。
#[derive(Clone, Debug, Default)]
pub struct DisplayEpochIdrCoalescer {
    entries: std::collections::HashMap<(u16, u64), SenderIdrDemandState>,
}

impl DisplayEpochIdrCoalescer {
    /// 创建空的 `(display_id, route_epoch)` IDR 合并调度器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录指定屏幕与代次的断链事件，返回是否应立即发出 IDR 请求。
    pub fn on_gop_broken(&mut self, display_id: u16, route_epoch: u64, now: Instant) -> bool {
        self.entries
            .entry((display_id, route_epoch))
            .or_default()
            .on_gop_broken(now)
    }

    /// 标记指定屏幕与代次已出队关键帧。
    pub fn on_keyframe_dequeued(&mut self, display_id: u16, route_epoch: u64) {
        if let Some(state) = self.entries.get_mut(&(display_id, route_epoch)) {
            state.on_keyframe_dequeued();
        }
    }

    /// 标记指定屏幕与代次已完整发送关键帧并清除等待计时。
    pub fn on_keyframe_sent(&mut self, display_id: u16, route_epoch: u64) {
        if let Some(state) = self.entries.get_mut(&(display_id, route_epoch)) {
            state.on_keyframe_sent();
        }
    }

    /// 为新代次重置该屏状态并清理严格早于 `current_epoch` 的陈旧条目，防止映射无限增长。
    pub fn reset_for_route_epoch(&mut self, display_id: u16, current_epoch: u64, now: Instant) {
        self.entries
            .retain(|&(d, epoch), _| d != display_id || epoch >= current_epoch);
        self.entries
            .entry((display_id, current_epoch))
            .or_default()
            .reset_for_route_epoch(now);
    }

    /// 轮询指定屏幕与代次的节流尾沿或 `500ms` 催促回调。
    pub fn poll_scheduled_callback(
        &mut self,
        display_id: u16,
        route_epoch: u64,
        now: Instant,
    ) -> bool {
        self.entries
            .get_mut(&(display_id, route_epoch))
            .is_some_and(|state| state.poll_scheduled_callback(now))
    }

    /// 返回当前跟踪的 `(display_id, route_epoch)` 条目数（供测试断言清理语义）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 返回是否无活跃追踪条目。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 编码前背压准入决策：区分允许编码、持续背压抑制跳过与关键帧无条件放行。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderAdmissionDecision {
    Encode,
    SkipBackpressure,
}

/// 编码分辨率自适应阶梯（百分比 × 100）：始终独立于协商显示几何与输入坐标映射。
pub const ADAPTATION_SCALE_PERCENTS: [u32; 5] = [100, 85, 75, 62, 50];
const ADAPT_DOWNSCALE_RATIO: f64 = 1.25;
const ADAPT_UPSCALE_RATIO: f64 = 0.65;
const ADAPT_DOWNSCALE_STREAK: u8 = 6;
const ADAPT_UPSCALE_STREAK: u8 = 24;
const ADAPT_COOLDOWN: Duration = Duration::from_secs(2);
const ADAPT_SUSTAINED_DEBT_TICKS: u8 = 3;
const ADAPT_MIN_WIDTH: u32 = 640;
const ADAPT_MIN_HEIGHT: u32 = 360;

/// 面向持续背压的编码端限流与带滞回分辨率自适应状态机。
///
/// 设计原因（对应冻结架构第 3 节第 7 项）：
/// 仅靠传输丢帧与降码率无法让持续 40 KB delta 适配 742 Kbps（92.75 KB/s）链路；
/// 当未偿还视频借债 `U` 持续高于队列预算 `B` 时在编码前抑制冗余帧生产，
/// 当常规帧大小反复超过可持续单帧预算时按阶梯下调**编码分辨率**，仅在持续富裕且无拥塞时带滞回回升，
/// 全程绝不修改协商显示几何尺寸 `(native_width, native_height)` 或输入坐标映射。
#[derive(Clone, Debug)]
pub struct EncoderBackpressureAdapter {
    native_width: u32,
    native_height: u32,
    scale_index: usize,
    debt_streak: u8,
    oversize_streak: u8,
    headroom_streak: u8,
    ewma_delta_bytes: Option<f64>,
    last_scale_change_at: Option<Instant>,
    pub capture_skipped_frames: u64,
    pub encoder_skipped_frames: u64,
}

impl EncoderBackpressureAdapter {
    /// 以协商的原生显示几何尺寸初始化（初始比例 `100%`）。
    pub fn new(native_width: u32, native_height: u32) -> Self {
        Self {
            native_width: native_width.max(2),
            native_height: native_height.max(2),
            scale_index: 0,
            debt_streak: 0,
            oversize_streak: 0,
            headroom_streak: 0,
            ewma_delta_bytes: None,
            last_scale_change_at: None,
            capture_skipped_frames: 0,
            encoder_skipped_frames: 0,
        }
    }

    /// 同步原生协商几何尺寸（如切换显示器或系统分辨率变化时重置缩放阶梯，绝不反向改写显示几何）。
    pub fn set_native_geometry(&mut self, native_width: u32, native_height: u32) {
        let w = native_width.max(2);
        let h = native_height.max(2);
        if self.native_width != w || self.native_height != h {
            self.native_width = w;
            self.native_height = h;
            self.scale_index = 0;
            self.oversize_streak = 0;
            self.headroom_streak = 0;
            self.ewma_delta_bytes = None;
            self.last_scale_change_at = None;
        }
    }

    /// 返回不可被自适应篡改的协商原生显示几何尺寸。
    pub fn native_geometry(&self) -> (u32, u32) {
        (self.native_width, self.native_height)
    }

    /// 返回当前生效的编码分辨率比例（百分比，例如 `100` / `85` / `75` / `62` / `50`）。
    pub fn current_scale_percent(&self) -> u32 {
        ADAPTATION_SCALE_PERCENTS[self.scale_index]
    }

    /// 计算当前阶梯对应的偶数对齐编码分辨率（不小于 `640×360` 或原生尺寸）。
    pub fn current_encode_dimensions(&self) -> (u32, u32) {
        let pct = self.current_scale_percent();
        if pct >= 100 {
            return (self.native_width, self.native_height);
        }
        let min_w = ADAPT_MIN_WIDTH.min(self.native_width);
        let min_h = ADAPT_MIN_HEIGHT.min(self.native_height);
        let raw_w = ((u64::from(self.native_width) * u64::from(pct)) / 100) as u32;
        let raw_h = ((u64::from(self.native_height) * u64::from(pct)) / 100) as u32;
        let w = (raw_w.max(min_w) & !1).max(2);
        let h = (raw_h.max(min_h) & !1).max(2);
        (w, h)
    }

    /// 评估采集/编码前是否因持续未偿还借债 `U` 而抑制冗余帧生产。
    ///
    /// 约束：关键帧永不被常规背压抑制；`U > 2*B` 立即抑制，`U > B` 连续达到阈值后抑制。
    pub fn admit_before_encode(
        &mut self,
        outstanding_debt_bytes: u64,
        queue_budget_bytes: u64,
        is_keyframe: bool,
        is_capture_stage: bool,
    ) -> EncoderAdmissionDecision {
        if is_keyframe {
            return EncoderAdmissionDecision::Encode;
        }
        let budget = queue_budget_bytes.max(1);
        if outstanding_debt_bytes > budget.saturating_mul(2) {
            self.debt_streak = self.debt_streak.saturating_add(1);
            self.record_skip(is_capture_stage);
            return EncoderAdmissionDecision::SkipBackpressure;
        }
        if outstanding_debt_bytes > budget {
            self.debt_streak = self.debt_streak.saturating_add(1);
            if self.debt_streak >= ADAPT_SUSTAINED_DEBT_TICKS {
                self.record_skip(is_capture_stage);
                return EncoderAdmissionDecision::SkipBackpressure;
            }
        } else {
            self.debt_streak = 0;
        }
        EncoderAdmissionDecision::Encode
    }

    fn record_skip(&mut self, is_capture_stage: bool) {
        if is_capture_stage {
            self.capture_skipped_frames = self.capture_skipped_frames.saturating_add(1);
        } else {
            self.encoder_skipped_frames = self.encoder_skipped_frames.saturating_add(1);
        }
    }

    /// 喂入常规编码 delta 帧平均字节数与可持续服务速率，按滞回规则返回是否需要切换编码分辨率。
    pub fn observe_encoded_delta(
        &mut self,
        avg_delta_bytes: u64,
        service_bps: u64,
        target_fps: u16,
        is_backpressured: bool,
        now: Instant,
    ) -> Option<(u32, u32)> {
        if avg_delta_bytes == 0 || service_bps == 0 {
            return None;
        }
        let fps = f64::from(target_fps.max(1));
        let sustainable_per_frame = (service_bps as f64 / fps).max(1.0);
        let sample = avg_delta_bytes as f64;
        let ewma = match self.ewma_delta_bytes {
            None => sample,
            Some(prev) => prev * 0.65 + sample * 0.35,
        };
        self.ewma_delta_bytes = Some(ewma);

        let cooldown_ready = self
            .last_scale_change_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= ADAPT_COOLDOWN);

        if ewma > sustainable_per_frame * ADAPT_DOWNSCALE_RATIO {
            self.oversize_streak = self.oversize_streak.saturating_add(1);
            self.headroom_streak = 0;
            if cooldown_ready
                && self.oversize_streak >= ADAPT_DOWNSCALE_STREAK
                && self.scale_index + 1 < ADAPTATION_SCALE_PERCENTS.len()
            {
                self.scale_index += 1;
                self.oversize_streak = 0;
                self.last_scale_change_at = Some(now);
                return Some(self.current_encode_dimensions());
            }
        } else if !is_backpressured && ewma < sustainable_per_frame * ADAPT_UPSCALE_RATIO {
            self.headroom_streak = self.headroom_streak.saturating_add(1);
            self.oversize_streak = 0;
            if cooldown_ready
                && self.headroom_streak >= ADAPT_UPSCALE_STREAK
                && self.scale_index > 0
            {
                self.scale_index -= 1;
                self.headroom_streak = 0;
                self.last_scale_change_at = Some(now);
                return Some(self.current_encode_dimensions());
            }
        } else {
            self.oversize_streak = 0;
            self.headroom_streak = 0;
        }
        None
    }
}
