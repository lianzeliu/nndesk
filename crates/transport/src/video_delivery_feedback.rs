//! 视频接收端交付速率反馈（`R_b`）估计器与路径/代际失效状态机。
//!
//! 设计约束（对应冻结架构第 3 节第 6 项）：
//! - 反馈缺失、过期、乱序、未协商或样本不足时，一律回退至保守常规单屏服务速率 `R_0`；
//! - `R_b` 受策略上限、拥塞窗口速率上限与多屏聚合分配上限共同钳位；
//! - 任何显示器重启、流代际/连接代际/`route_epoch` 变化，或 **native Iroh 活跃路径身份变化**
//!   （即使 sidecar `route_epoch` 未递增），均立即失效旧 `R_b` 与历史采样窗口。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use iroh::endpoint::PathId;
use nndesk_protocol::DatagramPacket;

pub(crate) use crate::video_epoch::to_wire_epoch;

/// 接收端交付反馈过期门限（600ms）：超过该时长未收到有效样本即退回保守 `R_0`。
pub const DELIVERY_FEEDBACK_STALE_TIMEOUT: Duration = Duration::from_millis(600);
/// 接收端发送交付反馈的默认节流周期（100ms），兼顾反馈实时性与 Datagram 开销。
pub const DELIVERY_FEEDBACK_EMIT_INTERVAL: Duration = Duration::from_millis(100);
/// 有效交付速率估算窗口的最短接收端历时（40ms），过滤微秒突发包导致的虚高尖峰。
pub const DELIVERY_FEEDBACK_MIN_ELAPSED_US: u64 = 40_000;
/// 有效交付速率估算窗口的最少新增线缆字节数（4 KiB），防止极小保活帧误推高 `R_b`。
pub const DELIVERY_FEEDBACK_MIN_BYTES: u64 = 4_096;
/// 接收端实测交付速率的保守安全系数（0.85），为 TCP/QUIC 重传与协议头抖动留出余量。
const SAFETY_FACTOR_NUM: u128 = 85;
const SAFETY_FACTOR_DEN: u128 = 100;

/// 用于标识交付反馈有效域的完整路径身份。
///
/// 除 `route_epoch` 与 `display_id` 外，显式包含 `connection_generation`、`stream_incarnation`
/// 与 `native_path_id`（例如 Iroh `PathId` 底层数值），确保底层物理网卡切换或重连即使未递增
/// `route_epoch` 也能立即失效旧 `R_b` 与旧采样基线。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryPathIdentity {
    pub route_epoch: u16,
    pub connection_generation: u64,
    pub stream_incarnation: u64,
    pub native_path_id: Option<PathId>,
    pub display_id: u16,
}

impl DeliveryPathIdentity {
    /// 构造默认单流路径身份（Wave 3 可叠加真实 `connection_generation`、`stream_incarnation` 与 `native_path_id`）。
    pub const fn new(route_epoch: u16, display_id: u16) -> Self {
        Self {
            route_epoch,
            connection_generation: 0,
            stream_incarnation: 0,
            native_path_id: None,
            display_id,
        }
    }

    /// 链式附加 native Iroh 活跃路径标识。
    pub const fn with_native_path_id(mut self, native_path_id: Option<PathId>) -> Self {
        self.native_path_id = native_path_id;
        self
    }
}

/// 单条解码并校验后的视频接收端交付反馈样本。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryFeedbackSample {
    pub route_epoch: u16,
    pub display_id: u16,
    pub latest_frame_seq: u64,
    pub received_wire_bytes: u64,
    pub receiver_elapsed_us: u64,
}

impl DeliveryFeedbackSample {
    /// 转换为精确 29 字节大端线缆 Datagram；若 `route_epoch == 0` 则返回 `None`。
    pub fn into_datagram(self) -> Option<DatagramPacket> {
        (self.route_epoch > 0).then_some(DatagramPacket::VideoDeliveryFeedback {
            route_epoch: self.route_epoch,
            display_id: self.display_id,
            latest_frame_seq: self.latest_frame_seq,
            received_wire_bytes: self.received_wire_bytes,
            receiver_elapsed_us: self.receiver_elapsed_us,
        })
    }

    /// 从 `DatagramPacket::VideoDeliveryFeedback` 提取反馈样本并拒绝 `route_epoch == 0`。
    pub fn from_datagram(packet: &DatagramPacket) -> Option<Self> {
        match packet {
            DatagramPacket::VideoDeliveryFeedback {
                route_epoch,
                display_id,
                latest_frame_seq,
                received_wire_bytes,
                receiver_elapsed_us,
            } if *route_epoch > 0 => Some(Self {
                route_epoch: *route_epoch,
                display_id: *display_id,
                latest_frame_seq: *latest_frame_seq,
                received_wire_bytes: *received_wire_bytes,
                receiver_elapsed_us: *receiver_elapsed_us,
            }),
            _ => None,
        }
    }
}

/// 约束单屏突发服务速率 `R_b` 的多源上限包（全部单位：字节/秒）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryRateBounds {
    /// 保守常规单屏服务速率 `R_0`。
    pub r0_bps: u64,
    /// 当前策略上限（如 Relay cap / Direct cap）。
    pub policy_cap_bps: u64,
    /// 当前拥塞窗口速率估算上限（`cwnd / srtt`）。
    pub cwnd_cap_bps: Option<u64>,
    /// 多屏聚合分配约束的单屏上限。
    pub aggregate_display_cap_bps: Option<u64>,
}

impl DeliveryRateBounds {
    /// 计算 `R_b` 允许的联合硬上限。
    pub fn effective_upper_bound_bps(&self) -> u64 {
        let mut cap = self.policy_cap_bps.max(1);
        if let Some(cwnd) = self.cwnd_cap_bps {
            cap = cap.min(cwnd.max(1));
        }
        if let Some(agg) = self.aggregate_display_cap_bps {
            cap = cap.min(agg.max(1));
        }
        cap.max(1)
    }
}

/// 发送端单屏视频交付速率 `R_b` 估计器（纯内存状态机，支持确定性回归测试）。
#[derive(Clone, Debug, Default)]
pub struct VideoDeliveryFeedbackEstimator {
    enabled: bool,
    identity: Option<DeliveryPathIdentity>,
    last_frame_seq: u64,
    last_received_wire_bytes: u64,
    last_receiver_elapsed_us: u64,
    has_baseline: bool,
    estimated_rb_bps: Option<u64>,
    last_updated_at: Option<Instant>,
}

impl VideoDeliveryFeedbackEstimator {
    /// 创建初始未启用且无历史样本的交付速率估计器。
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    /// 更新特征位协商状态；关闭时立即清空全部缓存样本与 `R_b` 回退至 `R_0`。
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if !enabled {
                self.invalidate();
            }
        }
    }

    /// 返回当前是否已完成 `FEAT_VIDEO_DELIVERY_FEEDBACK` 双边启用。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 同步当前发送端路径身份；任意维度变化（含 native Iroh 路径身份变化）均立即失效旧 `R_b`。
    pub fn sync_identity(&mut self, identity: DeliveryPathIdentity) -> bool {
        if self.identity == Some(identity) {
            return false;
        }
        self.invalidate();
        self.identity = Some(identity);
        true
    }

    /// 主动失效当前 `R_b` 估值与基线样本（如显示器重启、流重建或路径切换）。
    pub fn invalidate(&mut self) {
        self.last_frame_seq = 0;
        self.last_received_wire_bytes = 0;
        self.last_receiver_elapsed_us = 0;
        self.has_baseline = false;
        self.estimated_rb_bps = None;
        self.last_updated_at = None;
    }

    /// 吸收一条接收端交付反馈样本。
    ///
    /// 返回 `true` 表示本次成功更新了有效 `R_b` 估值；首条基线样本、未启用、代际不匹配、
    /// 乱序倒退或窗口字节/时长不足时均返回 `false`。
    pub fn ingest(&mut self, sample: DeliveryFeedbackSample, now: Instant) -> bool {
        if !self.enabled || sample.route_epoch == 0 {
            return false;
        }
        let Some(identity) = self.identity else {
            return false;
        };
        if identity.route_epoch != sample.route_epoch || identity.display_id != sample.display_id {
            return false;
        }
        if !self.has_baseline {
            self.has_baseline = true;
            self.last_frame_seq = sample.latest_frame_seq;
            self.last_received_wire_bytes = sample.received_wire_bytes;
            self.last_receiver_elapsed_us = sample.receiver_elapsed_us;
            self.last_updated_at = Some(now);
            return false;
        }
        // 严格拒绝乱序、重复或倒退样本，绝不污染 `R_b`。
        if sample.latest_frame_seq < self.last_frame_seq
            || sample.received_wire_bytes < self.last_received_wire_bytes
            || sample.receiver_elapsed_us <= self.last_receiver_elapsed_us
        {
            return false;
        }

        let delta_bytes = sample
            .received_wire_bytes
            .saturating_sub(self.last_received_wire_bytes);
        let delta_us = sample
            .receiver_elapsed_us
            .saturating_sub(self.last_receiver_elapsed_us);
        if delta_us < DELIVERY_FEEDBACK_MIN_ELAPSED_US || delta_bytes < DELIVERY_FEEDBACK_MIN_BYTES
        {
            // 样本不足：不覆盖基线累计起点，等待后续窗口跨过最小字节与时长阈值。
            return false;
        }

        self.last_frame_seq = sample.latest_frame_seq;
        self.last_received_wire_bytes = sample.received_wire_bytes;
        self.last_receiver_elapsed_us = sample.receiver_elapsed_us;
        self.last_updated_at = Some(now);

        // 宽整数计算：delta_bytes * 1_000_000 / delta_us * 0.85，零溢出与浮点误差。
        let raw_bps = ((delta_bytes as u128) * 1_000_000u128) / (delta_us as u128);
        let safe_bps = (raw_bps * SAFETY_FACTOR_NUM) / SAFETY_FACTOR_DEN;
        let measured = safe_bps.clamp(1, u64::MAX as u128) as u64;

        let smoothed = match self.estimated_rb_bps {
            None => measured,
            Some(prev) if measured < prev => {
                // 吞吐下降快收敛（0.65 新样本 + 0.35 历史），及时收缩大帧借债上限。
                ((u128::from(measured) * 65 + u128::from(prev) * 35) / 100) as u64
            }
            Some(prev) => {
                // 吞吐上升慢收敛（0.30 新样本 + 0.70 历史），防止突发微窗口虚高。
                ((u128::from(measured) * 30 + u128::from(prev) * 70) / 100) as u64
            }
        };
        self.estimated_rb_bps = Some(smoothed.max(1));
        true
    }

    /// 计算当前生效的突发服务速率 `R_b`（字节/秒）。
    ///
    /// 若反馈关闭、无估值或已超时过期，严格回退至 `R_0`；否则同时受 `policy_cap_bps`、
    /// `cwnd_cap_bps` 与 `aggregate_display_cap_bps` 约束。
    pub fn effective_rb_bps(&self, bounds: DeliveryRateBounds, now: Instant) -> u64 {
        let r0 = bounds.r0_bps.max(1);
        if !self.enabled {
            return r0;
        }
        let Some(rb) = self.estimated_rb_bps else {
            return r0;
        };
        let Some(updated_at) = self.last_updated_at else {
            return r0;
        };
        if now.saturating_duration_since(updated_at) > DELIVERY_FEEDBACK_STALE_TIMEOUT {
            return r0;
        }
        let upper = bounds.effective_upper_bound_bps();
        let floor = r0.min(upper);
        rb.clamp(floor, upper)
    }

    /// 返回当前是否持有未过期的有效 `R_b` 估值（供诊断与测试核验）。
    pub fn has_fresh_estimate(&self, now: Instant) -> bool {
        self.enabled
            && self.estimated_rb_bps.is_some()
            && self.last_updated_at.is_some_and(|at| {
                now.saturating_duration_since(at) <= DELIVERY_FEEDBACK_STALE_TIMEOUT
            })
    }
}

/// 接收端单屏累计接收字节与历时状态。
#[derive(Clone, Debug)]
struct DisplayRxAccumulator {
    route_epoch: u16,
    latest_frame_seq: u64,
    received_wire_bytes: u64,
    started_at: Instant,
    last_emit_at: Option<Instant>,
    last_emitted_seq: u64,
    last_emitted_bytes: u64,
}

/// 接收端多屏交付反馈聚合器：按 `(display_id, route_epoch)` 累计实际收到的完整线缆字节数并周期发包。
#[derive(Clone, Debug, Default)]
pub struct VideoDeliveryFeedbackTracker {
    displays: HashMap<u16, DisplayRxAccumulator>,
}

impl VideoDeliveryFeedbackTracker {
    /// 创建空的接收端交付反馈追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一帧已完整接收的视频帧及其线缆总字节数（帧头 + 载荷）。
    ///
    /// 若 `route_epoch` 发生变化（包括 `u16::MAX -> 1` 回绕），自动重置该屏累计器，
    /// 避免跨代次混算字节速率。
    pub fn record_received_frame(
        &mut self,
        route_epoch: u16,
        display_id: u16,
        frame_seq: u64,
        wire_bytes: usize,
        now: Instant,
    ) {
        if route_epoch == 0 {
            return;
        }
        let entry = self
            .displays
            .entry(display_id)
            .or_insert_with(|| DisplayRxAccumulator {
                route_epoch,
                latest_frame_seq: 0,
                received_wire_bytes: 0,
                started_at: now,
                last_emit_at: None,
                last_emitted_seq: 0,
                last_emitted_bytes: 0,
            });
        if entry.route_epoch != route_epoch {
            *entry = DisplayRxAccumulator {
                route_epoch,
                latest_frame_seq: 0,
                received_wire_bytes: 0,
                started_at: now,
                last_emit_at: None,
                last_emitted_seq: 0,
                last_emitted_bytes: 0,
            };
        }
        entry.latest_frame_seq = entry.latest_frame_seq.max(frame_seq);
        entry.received_wire_bytes = entry.received_wire_bytes.saturating_add(wire_bytes as u64);
    }

    /// 清空指定屏幕（或全部屏幕）的接收累计状态。
    pub fn reset_display(&mut self, display_id: u16) {
        self.displays.remove(&display_id);
    }

    /// 在启用且满足节流周期、确有新增字节时，产出需要发送的 `DeliveryFeedbackSample` 列表。
    pub fn poll_ready_samples(
        &mut self,
        enabled: bool,
        emit_interval: Duration,
        now: Instant,
    ) -> Vec<DeliveryFeedbackSample> {
        if !enabled {
            return Vec::new();
        }
        let mut ready = Vec::new();
        for (&display_id, acc) in &mut self.displays {
            if acc.route_epoch == 0 {
                continue;
            }
            let has_new = acc.latest_frame_seq > acc.last_emitted_seq
                || acc.received_wire_bytes > acc.last_emitted_bytes;
            if !has_new {
                continue;
            }
            let due = acc
                .last_emit_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= emit_interval);
            if !due {
                continue;
            }
            let elapsed_us = now
                .saturating_duration_since(acc.started_at)
                .as_micros()
                .min(u64::MAX as u128) as u64;
            acc.last_emit_at = Some(now);
            acc.last_emitted_seq = acc.latest_frame_seq;
            acc.last_emitted_bytes = acc.received_wire_bytes;
            ready.push(DeliveryFeedbackSample {
                route_epoch: acc.route_epoch,
                display_id,
                latest_frame_seq: acc.latest_frame_seq,
                received_wire_bytes: acc.received_wire_bytes,
                receiver_elapsed_us: elapsed_us,
            });
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(r0: u64, policy: u64, cwnd: Option<u64>, agg: Option<u64>) -> DeliveryRateBounds {
        DeliveryRateBounds {
            r0_bps: r0,
            policy_cap_bps: policy,
            cwnd_cap_bps: cwnd,
            aggregate_display_cap_bps: agg,
        }
    }

    /// 验证 `R_b` 估计器在缺失、未协商、乱序、过期、样本不足时均安全回退 `R_0`，
    /// 并受策略/拥塞窗口/多屏聚合上限联合钳位。
    #[test]
    fn estimator_fallbacks_clamps_and_invalidates_on_native_path_change() {
        let t0 = Instant::now();
        let b = bounds(92_750, 333_000, Some(300_000), Some(280_000));
        let mut est = VideoDeliveryFeedbackEstimator::new(false);
        assert_eq!(est.effective_rb_bps(b, t0), 92_750);

        est.set_enabled(true);
        let id0 = DeliveryPathIdentity::new(1, 0).with_native_path_id(Some(PathId::from(10u32)));
        assert!(est.sync_identity(id0));
        assert!(!est.sync_identity(id0));
        assert_eq!(est.effective_rb_bps(b, t0), 92_750);

        // 首条样本仅建立基线。
        assert!(!est.ingest(
            DeliveryFeedbackSample {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: 1,
                received_wire_bytes: 1_000,
                receiver_elapsed_us: 10_000,
            },
            t0
        ));
        assert_eq!(est.effective_rb_bps(b, t0), 92_750);

        // 时长或字节不足：拒绝更新估值。
        assert!(!est.ingest(
            DeliveryFeedbackSample {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: 2,
                received_wire_bytes: 2_000,
                receiver_elapsed_us: 20_000,
            },
            t0 + Duration::from_millis(10)
        ));
        assert!(!est.has_fresh_estimate(t0 + Duration::from_millis(10)));

        // 有效窗口：100ms 收到 30_000B => 300_000 B/s * 0.85 = 255_000 B/s。
        assert!(est.ingest(
            DeliveryFeedbackSample {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: 5,
                received_wire_bytes: 31_000,
                receiver_elapsed_us: 110_000,
            },
            t0 + Duration::from_millis(100)
        ));
        assert_eq!(
            est.effective_rb_bps(b, t0 + Duration::from_millis(100)),
            255_000
        );

        // 乱序倒退样本必须被忽略。
        assert!(!est.ingest(
            DeliveryFeedbackSample {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: 4,
                received_wire_bytes: 40_000,
                receiver_elapsed_us: 210_000,
            },
            t0 + Duration::from_millis(200)
        ));
        assert_eq!(
            est.effective_rb_bps(b, t0 + Duration::from_millis(200)),
            255_000
        );

        // 受到更紧的 cwnd 上限钳位。
        let tight = bounds(92_750, 333_000, Some(180_000), Some(280_000));
        assert_eq!(
            est.effective_rb_bps(tight, t0 + Duration::from_millis(200)),
            180_000
        );

        // 过期后回退 R_0。
        assert_eq!(
            est.effective_rb_bps(b, t0 + Duration::from_millis(800)),
            92_750
        );

        // 即使 route_epoch 未变，native Iroh PathId 变化也必须立即失效旧 R_b 与基线。
        let id1 = DeliveryPathIdentity::new(1, 0).with_native_path_id(Some(PathId::from(11u32)));
        assert!(est.sync_identity(id1));
        assert!(!est.has_fresh_estimate(t0 + Duration::from_millis(150)));
        assert_eq!(
            est.effective_rb_bps(b, t0 + Duration::from_millis(150)),
            92_750
        );
    }
}
