//! V3 打洞资源预算管理与进程级 FD / 速率配额协调器（Desktop 160/240，Mobile 64/120）。
//!
//! 设计约束：
//! - IPv4 打洞 socket 池（`actual_sockets`，含主 IPv4 socket）与 IPv6/辅助 socket
//!   分开记账，但统一受进程级描述符余量预算约束；
//! - 任一绑定失败或取消时立即释放已申请的描述符预留与多余 socket，绝不泄漏；
//! - 向 `p2p_upgrade_round` 与 Wave 3 组合根提供 Desktop/Mobile 默认档案与自定义覆盖入口。
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use nndesk_domain::{
    MAX_V3_PPS, MAX_V3_SOCKETS, MOBILE_DEFAULT_MAX_PPS, MOBILE_DEFAULT_MAX_SOCKETS,
    TraversalResourceLimit,
};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

use crate::udp_socket::bind_resilient_udp_socket;

/// 进程级额外打洞描述符默认上限：允许多个并发会话安全共享而不耗尽系统 FD。
pub const DEFAULT_PROCESS_DESCRIPTOR_BUDGET: usize = 512;

/// 单端打洞资源档案，用于区分桌面端与移动端默认预算。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TraversalResourceProfile {
    /// 桌面端默认档案（160 sockets / 240 pps）。
    #[default]
    Desktop,
    /// 移动端默认档案（64 sockets / 120 pps）。
    Mobile,
    /// 显式自定义资源上限（始终裁剪至协议硬上限以内）。
    Custom(TraversalResourceLimit),
}

impl TraversalResourceProfile {
    /// 将档案转换为协议层 `TraversalResourceLimit`。
    pub const fn limit(self) -> TraversalResourceLimit {
        match self {
            Self::Desktop => TraversalResourceLimit {
                max_sockets: MAX_V3_SOCKETS,
                max_pps: MAX_V3_PPS,
            },
            Self::Mobile => TraversalResourceLimit {
                max_sockets: MOBILE_DEFAULT_MAX_SOCKETS,
                max_pps: MOBILE_DEFAULT_MAX_PPS,
            },
            Self::Custom(limit) => limit.clamped_to_protocol_max(),
        }
    }
}

/// 进程级打洞描述符使用量记账器：IPv4 打洞池、IPv6 与辅助 socket 独立统计但共享总额。
#[derive(Debug)]
pub struct ProcessDescriptorPool {
    budget: usize,
    in_use_total: AtomicUsize,
    in_use_ipv4_pool: AtomicUsize,
    in_use_ipv6: AtomicUsize,
    in_use_aux: AtomicUsize,
}

impl ProcessDescriptorPool {
    /// 以给定进程级描述符预算创建记账池。
    pub const fn new(budget: usize) -> Self {
        Self {
            budget,
            in_use_total: AtomicUsize::new(0),
            in_use_ipv4_pool: AtomicUsize::new(0),
            in_use_ipv6: AtomicUsize::new(0),
            in_use_aux: AtomicUsize::new(0),
        }
    }

    /// 返回当前配置的总预算。
    pub const fn budget(&self) -> usize {
        self.budget
    }

    /// 返回当前仍可分配的描述符余量。
    pub fn headroom(&self) -> usize {
        self.budget
            .saturating_sub(self.in_use_total.load(Ordering::Acquire))
    }

    /// 返回当前分项占用快照 `(ipv4_pool, ipv6, aux, total)`。
    pub fn snapshot(&self) -> (usize, usize, usize, usize) {
        (
            self.in_use_ipv4_pool.load(Ordering::Acquire),
            self.in_use_ipv6.load(Ordering::Acquire),
            self.in_use_aux.load(Ordering::Acquire),
            self.in_use_total.load(Ordering::Acquire),
        )
    }

    /// 按分类原子预留至多 `desired` 个描述符；余量不足时优雅降级返回实际获批数量。
    fn reserve(self: &Arc<Self>, desired: usize, kind: DescriptorKind) -> DescriptorReservation {
        let mut granted = 0usize;
        let _ = self
            .in_use_total
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                let avail = self.budget.saturating_sub(current);
                let take = desired.min(avail);
                granted = take;
                Some(current + take)
            });
        if granted > 0 {
            kind.counter(self).fetch_add(granted, Ordering::Release);
        }
        DescriptorReservation {
            pool: Arc::clone(self),
            kind,
            count: granted,
        }
    }
}

/// 返回全局默认进程级描述符记账池。
pub fn default_process_descriptor_pool() -> Arc<ProcessDescriptorPool> {
    static POOL: std::sync::OnceLock<Arc<ProcessDescriptorPool>> = std::sync::OnceLock::new();
    Arc::clone(POOL.get_or_init(|| {
        Arc::new(ProcessDescriptorPool::new(
            DEFAULT_PROCESS_DESCRIPTOR_BUDGET,
        ))
    }))
}

/// 描述符分类，确保 IPv4 打洞池、IPv6 与辅助 socket 严格分账。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DescriptorKind {
    Ipv4Pool,
    Ipv6,
    Aux,
}

impl DescriptorKind {
    fn counter(self, pool: &ProcessDescriptorPool) -> &AtomicUsize {
        match self {
            Self::Ipv4Pool => &pool.in_use_ipv4_pool,
            Self::Ipv6 => &pool.in_use_ipv6,
            Self::Aux => &pool.in_use_aux,
        }
    }
}

/// 描述符预留 RAII 凭证：缩减或丢弃时自动归还配额，消除异常路径泄漏。
#[derive(Debug)]
pub struct DescriptorReservation {
    pool: Arc<ProcessDescriptorPool>,
    kind: DescriptorKind,
    count: usize,
}

impl DescriptorReservation {
    /// 返回当前实际持有的描述符数量。
    pub const fn count(&self) -> usize {
        self.count
    }

    /// 绑定部分失败时立即归还未使用的描述符配额。
    pub fn shrink_to(&mut self, actual: usize) {
        if actual >= self.count {
            return;
        }
        let release = self.count - actual;
        self.count = actual;
        self.kind
            .counter(&self.pool)
            .fetch_sub(release, Ordering::Release);
        self.pool.in_use_total.fetch_sub(release, Ordering::Release);
    }
}

impl Drop for DescriptorReservation {
    fn drop(&mut self) {
        if self.count > 0 {
            self.kind
                .counter(&self.pool)
                .fetch_sub(self.count, Ordering::Release);
            self.pool
                .in_use_total
                .fetch_sub(self.count, Ordering::Release);
            self.count = 0;
        }
    }
}

/// 单轮打洞资源预算，同时持有策略上限与进程级描述符池引用。
#[derive(Clone, Debug)]
pub struct TraversalResourceBudget {
    limit: TraversalResourceLimit,
    descriptor_pool: Arc<ProcessDescriptorPool>,
}

impl Default for TraversalResourceBudget {
    fn default() -> Self {
        Self::for_profile(TraversalResourceProfile::Desktop)
    }
}

impl TraversalResourceBudget {
    /// 按桌面/移动/自定义档案构造预算，共用默认进程级描述符池。
    pub fn for_profile(profile: TraversalResourceProfile) -> Self {
        Self {
            limit: profile.limit(),
            descriptor_pool: default_process_descriptor_pool(),
        }
    }

    /// 使用显式 `TraversalResourceLimit` 与独立描述符池（供隔离测试与自定义宿主使用）。
    pub fn with_pool(
        limit: TraversalResourceLimit,
        descriptor_pool: Arc<ProcessDescriptorPool>,
    ) -> Self {
        Self {
            limit: limit.clamped_to_protocol_max(),
            descriptor_pool,
        }
    }

    /// 返回当前协议资源上限。
    pub const fn limit(&self) -> TraversalResourceLimit {
        self.limit
    }

    /// 返回共享的进程级描述符记账池。
    pub fn descriptor_pool(&self) -> &Arc<ProcessDescriptorPool> {
        &self.descriptor_pool
    }

    /// 为单轮打洞分配有界 IPv4 套接字池（含传入的 `primary`）与可选 IPv6/辅助套接字。
    ///
    /// 返回值保证 `actual_ipv4_sockets >= 1` 且与 `primary` + 额外 IPv4 池精确一致；
    /// IPv6 与 `aux_ipv4` 单独记账且不计入 `actual_ipv4_sockets`（对应协议 `Ready.actual_sockets` 语义）。
    pub async fn allocate_round_sockets(
        &self,
        primary: UdpSocket,
        desired_ipv4_total: usize,
        need_ipv4_aux: bool,
        ipv6: Option<UdpSocket>,
        cancel: &CancellationToken,
    ) -> AllocatedRoundSockets {
        let clamped_total = desired_ipv4_total.clamp(1, usize::from(self.limit.max_sockets));
        let desired_extra = clamped_total.saturating_sub(1);
        let mut pool_reservation = self
            .descriptor_pool
            .reserve(desired_extra, DescriptorKind::Ipv4Pool);

        let mut ipv4_sockets = Vec::with_capacity(1 + pool_reservation.count());
        ipv4_sockets.push(primary);
        let bind_v4 = SocketAddr::from(([0u8; 4], 0));
        let mut bound_extra = 0usize;
        for _ in 0..pool_reservation.count() {
            if cancel.is_cancelled() {
                break;
            }
            match bind_resilient_udp_socket(bind_v4).await {
                Ok(sock) => {
                    ipv4_sockets.push(sock);
                    bound_extra += 1;
                }
                Err(err) => {
                    tracing::warn!(
                        desired = clamped_total,
                        actual = 1 + bound_extra,
                        %err,
                        "V3 IPv4 打洞套接字池受系统限制已降级"
                    );
                    break;
                }
            }
        }
        pool_reservation.shrink_to(bound_extra);

        let mut aux_reservation = if need_ipv4_aux && !cancel.is_cancelled() {
            self.descriptor_pool.reserve(1, DescriptorKind::Aux)
        } else {
            self.descriptor_pool.reserve(0, DescriptorKind::Aux)
        };
        let aux_socket = if aux_reservation.count() == 1 {
            match bind_resilient_udp_socket(bind_v4).await {
                Ok(sock) => Some(sock),
                Err(err) => {
                    tracing::debug!(%err, "V3 辅助 IPv4 套接字绑定失败，降级继续");
                    aux_reservation.shrink_to(0);
                    None
                }
            }
        } else {
            None
        };

        let ipv6_reservation = if ipv6.is_some() {
            self.descriptor_pool.reserve(1, DescriptorKind::Ipv6)
        } else {
            self.descriptor_pool.reserve(0, DescriptorKind::Ipv6)
        };

        let actual_ipv4_sockets = ipv4_sockets.len();
        let mut sockets = ipv4_sockets;
        if let Some(aux) = aux_socket {
            sockets.push(aux);
        }
        if let Some(v6) = ipv6 {
            sockets.push(v6);
        }

        AllocatedRoundSockets {
            sockets,
            actual_ipv4_sockets,
            has_aux: aux_reservation.count() > 0,
            has_ipv6: ipv6_reservation.count() > 0,
            _pool_reservation: pool_reservation,
            _aux_reservation: aux_reservation,
            _ipv6_reservation: ipv6_reservation,
        }
    }
}

/// 一轮打洞完成后的有界套接字分配结果；随 struct 析构自动归还所有描述符配额。
pub struct AllocatedRoundSockets {
    pub sockets: Vec<UdpSocket>,
    /// 可用 IPv4 打洞池总数（含主 IPv4 socket；不含 aux 与 IPv6）。
    pub actual_ipv4_sockets: usize,
    pub has_aux: bool,
    pub has_ipv6: bool,
    _pool_reservation: DescriptorReservation,
    _aux_reservation: DescriptorReservation,
    _ipv6_reservation: DescriptorReservation,
}

impl AllocatedRoundSockets {
    /// 拆出套接字列表及对应的 RAII 描述符配额句柄，供打洞结束后持续持有至全部释放。
    pub fn into_parts(self) -> (Vec<UdpSocket>, usize, RoundDescriptorGuard) {
        (
            self.sockets,
            self.actual_ipv4_sockets,
            RoundDescriptorGuard {
                _pool: self._pool_reservation,
                _aux: self._aux_reservation,
                _ipv6: self._ipv6_reservation,
            },
        )
    }
}

/// 持有单轮所有额外描述符预留的 RAII 守卫，确保退出/取消/异常时零泄漏归还。
pub struct RoundDescriptorGuard {
    _pool: DescriptorReservation,
    _aux: DescriptorReservation,
    _ipv6: DescriptorReservation,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_and_mobile_profiles_match_frozen_limits() {
        let desktop = TraversalResourceProfile::Desktop.limit();
        assert_eq!(desktop.max_sockets, 160);
        assert_eq!(desktop.max_pps, 240);

        let mobile = TraversalResourceProfile::Mobile.limit();
        assert_eq!(mobile.max_sockets, 64);
        assert_eq!(mobile.max_pps, 120);
    }

    #[tokio::test]
    async fn pool_accounts_separately_and_releases_on_drop_or_cancel() {
        let pool = Arc::new(ProcessDescriptorPool::new(5));
        let budget = TraversalResourceBudget::with_pool(
            TraversalResourceProfile::Desktop.limit(),
            pool.clone(),
        );
        let primary = bind_resilient_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let v6 = bind_resilient_udp_socket(SocketAddr::from(([0u16; 8], 0)))
            .await
            .ok();
        let has_v6 = v6.is_some();

        let allocated = budget
            .allocate_round_sockets(primary, 6, true, v6, &CancellationToken::new())
            .await;
        // extra desired = 5, pool budget = 5 -> all 5 extra granted, aux=0, ipv6=0
        assert_eq!(allocated.actual_ipv4_sockets, 6);
        assert!(!allocated.has_aux);
        assert_eq!(pool.snapshot(), (5, 0, 0, 5));
        assert_eq!(pool.headroom(), 0);
        drop(allocated);
        assert_eq!(pool.snapshot(), (0, 0, 0, 0));
        assert_eq!(pool.headroom(), 5);

        // Cancel stops extra allocation immediately and leaks nothing.
        let primary2 = bind_resilient_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let allocated_cancelled = budget
            .allocate_round_sockets(primary2, 10, true, None, &cancel)
            .await;
        assert_eq!(allocated_cancelled.actual_ipv4_sockets, 1);
        assert!(!allocated_cancelled.has_aux);
        assert_eq!(pool.snapshot(), (0, 0, 0, 0));
        drop(allocated_cancelled);
        let _ = has_v6;
    }
}
