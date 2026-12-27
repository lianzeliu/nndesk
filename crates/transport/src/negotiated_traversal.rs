//! 连接级 NAT 穿透能力协商状态、`force_relay` 分域所有权与 `RoundPermit` 事务原语。
//!
//! 设计约束：
//! - 协商版本严格由 `local_published_features & remote_received_features` 与 `!effective_force_relay` 决定；
//! - `local_published_features` 只能在 `PeerCapabilitiesExt` 实际序列化并冲刷完成后更新；
//! - `force_relay` 拆分为 `immutable` / `local` / `remote` 三域，远端 `SetForceRelay(false)` 绝不清除本机或不可变策略；
//! - 策略锁仅用于内存纯值更新，绝不跨越 `.await` 或同步回调。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, FEAT_TRAVERSAL_V2, FEAT_TRAVERSAL_V3, P2pUpgradeMessage,
};
use tokio::sync::watch;

/// 连接级协商出的带外穿透协议版本。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum NegotiatedTraversal {
    /// 未完成双边能力协商，或当前处于有效强制中转态。
    #[default]
    Disabled,
    /// 双边均仅协商 `FEAT_OOB_P2P_UPGRADE`。
    LegacyV1,
    /// 双边同时协商 `FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2`。
    V2,
    /// 双边同时协商 `FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3`。
    V3,
}

impl NegotiatedTraversal {
    /// 基于本端已冲刷能力位、对端已收到能力位与生效强制中转标志推导协商版本。
    pub const fn resolve(
        local_published_features: u64,
        remote_received_features: u64,
        effective_force_relay: bool,
    ) -> Self {
        if effective_force_relay {
            return Self::Disabled;
        }
        let mutual = local_published_features & remote_received_features;
        if (mutual & FEAT_OOB_P2P_UPGRADE) == 0 {
            return Self::Disabled;
        }
        if (mutual & FEAT_TRAVERSAL_V3) != 0 {
            Self::V3
        } else if (mutual & FEAT_TRAVERSAL_V2) != 0 {
            Self::V2
        } else {
            Self::LegacyV1
        }
    }

    /// 是否允许发起或继续带外直连升级轮次。
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    /// 判断某条 `P2pUpgradeMessage` 是否属于退役轮次清理信令（许可撤销后仍须放行以收尾）。
    pub const fn is_cleanup_signal(msg: &P2pUpgradeMessage) -> bool {
        matches!(
            msg,
            P2pUpgradeMessage::Abort { .. }
                | P2pUpgradeMessage::ControlReceipt { .. }
                | P2pUpgradeMessage::ResumePrimary { .. }
        )
    }

    /// 校验当前协商版本是否允许发送该控制消息，杜绝升级信号越过 `PeerCapabilitiesExt` 或版本降级后误发 V3 帧。
    pub const fn allows_message(self, msg: &ControlMessage) -> bool {
        let ControlMessage::P2pUpgradeSignal(signal) = msg else {
            return true;
        };
        self.allows_signal(signal)
    }

    /// 校验当前协商版本是否允许发送指定 `P2pUpgradeMessage`。
    pub const fn allows_signal(self, signal: &P2pUpgradeMessage) -> bool {
        if Self::is_cleanup_signal(signal) {
            return true;
        }
        match signal {
            P2pUpgradeMessage::Offer { .. }
            | P2pUpgradeMessage::Answer { .. }
            | P2pUpgradeMessage::Ready { .. }
            | P2pUpgradeMessage::DirectSwitchReady { .. } => self.is_enabled(),
            P2pUpgradeMessage::TraversalV2Offer { .. }
            | P2pUpgradeMessage::TraversalV2Answer { .. }
            | P2pUpgradeMessage::TraversalV2Plan { .. }
            | P2pUpgradeMessage::TraversalV2Ready { .. } => {
                matches!(self, Self::V2 | Self::V3)
            }
            P2pUpgradeMessage::TraversalV3Offer { .. }
            | P2pUpgradeMessage::TraversalV3Answer { .. }
            | P2pUpgradeMessage::TraversalV3Plan { .. }
            | P2pUpgradeMessage::TraversalV3Ready { .. } => matches!(self, Self::V3),
            P2pUpgradeMessage::Abort { .. }
            | P2pUpgradeMessage::ControlReceipt { .. }
            | P2pUpgradeMessage::ResumePrimary { .. } => true,
        }
    }
}

/// 分域强制中转状态：`effective = immutable || local || remote`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct ForceRelayState {
    immutable_force_relay: bool,
    local_force_relay: bool,
    remote_force_relay: bool,
}

impl ForceRelayState {
    /// 使用拨号期不可变强制中转约束构造初始状态。
    pub const fn new(immutable_force_relay: bool) -> Self {
        Self {
            immutable_force_relay,
            local_force_relay: false,
            remote_force_relay: false,
        }
    }

    /// 计算当前生效的强制中转策略。
    pub const fn effective(self) -> bool {
        self.immutable_force_relay || self.local_force_relay || self.remote_force_relay
    }

    /// 仅更新本机域强制中转标志；返回是否发生变更。
    pub fn set_local(&mut self, enabled: bool) -> bool {
        if self.local_force_relay == enabled {
            return false;
        }
        self.local_force_relay = enabled;
        true
    }

    /// 仅更新远端域强制中转标志；绝不触及本机域或不可变域；返回是否发生变更。
    pub fn set_remote(&mut self, enabled: bool) -> bool {
        if self.remote_force_relay == enabled {
            return false;
        }
        self.remote_force_relay = enabled;
        true
    }

    /// 单调锁定不可变强制中转标志（绝不支持从 `true` 解锁为 `false`）；返回是否发生变更。
    pub fn lock_immutable(&mut self) -> bool {
        if self.immutable_force_relay {
            return false;
        }
        self.immutable_force_relay = true;
        true
    }
}

/// 轮次许可撤销原因，用于诊断与区分普通策略变更。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum RoundRevokeReason {
    Cancel,
    Timeout,
    Error,
    NetworkChange,
    NativeTakeover,
    Closed,
}

/// 连接级协商策略不可变快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TraversalPolicySnapshot {
    pub local_published_features: u64,
    pub remote_received_features: u64,
    pub force_relay: ForceRelayState,
    pub negotiated: NegotiatedTraversal,
    /// 每次策略或能力位变化递增。
    pub policy_generation: u64,
    /// 独立于策略代次的轮次许可代次；取消、超时、错误、网络变化、原生接管或协商版本变化均递增。
    pub round_generation: u64,
}

impl TraversalPolicySnapshot {
    /// 按给定不可变强制中转标志构造初始快照。
    fn new(immutable_force_relay: bool) -> Self {
        Self {
            force_relay: ForceRelayState::new(immutable_force_relay),
            ..Self::default()
        }
    }
}

/// 连接级共享协商状态；快照发布与短暂的路由提交均由同一同步锁串行化。
pub(crate) struct NegotiatedTraversalState {
    mu: Arc<Mutex<TraversalPolicySnapshot>>,
    tx: watch::Sender<TraversalPolicySnapshot>,
}

impl NegotiatedTraversalState {
    /// 创建带指定不可变强制中转约束的新状态容器。
    pub(crate) fn new(immutable_force_relay: bool) -> Self {
        let initial = TraversalPolicySnapshot::new(immutable_force_relay);
        let (tx, _) = watch::channel(initial);
        Self {
            mu: Arc::new(Mutex::new(initial)),
            tx,
        }
    }

    /// 从权威状态读取快照，避免正在发布的旧 watch 值越过策略更新。
    pub(crate) fn snapshot(&self) -> TraversalPolicySnapshot {
        *self.mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 协商版本与策略变更使用同一把锁，保证观察顺序一致。
    pub(crate) fn negotiated(&self) -> NegotiatedTraversal {
        self.snapshot().negotiated
    }

    /// 订阅策略与轮次许可变化。
    pub(crate) fn subscribe(&self) -> watch::Receiver<TraversalPolicySnapshot> {
        self.tx.subscribe()
    }

    /// 仅在 `PeerCapabilitiesExt` 实际完成序列化与冲刷后记录本端已发布能力位。
    pub(crate) fn record_local_published_features(&self, bits: u64) -> TraversalPolicySnapshot {
        self.mutate(|snap| {
            if snap.local_published_features == bits {
                return false;
            }
            snap.local_published_features = bits;
            true
        })
    }

    /// 记录对端发来的 `PeerCapabilitiesExt.feature_bits`。
    pub(crate) fn record_remote_features(&self, bits: u64) -> TraversalPolicySnapshot {
        self.mutate(|snap| {
            if snap.remote_received_features == bits {
                return false;
            }
            snap.remote_received_features = bits;
            true
        })
    }

    /// 仅修改本机域强制中转标志。
    pub(crate) fn set_local_force_relay(&self, enabled: bool) -> TraversalPolicySnapshot {
        self.mutate(|snap| snap.force_relay.set_local(enabled))
    }

    /// 仅修改远端域强制中转标志；远端 `false` 绝不清除本机或不可变策略。
    pub(crate) fn set_remote_force_relay(&self, enabled: bool) -> TraversalPolicySnapshot {
        self.mutate(|snap| snap.force_relay.set_remote(enabled))
    }

    /// 单调锁定不可变强制中转策略，立即将协商结果降为 `Disabled` 并递增代次撤销活跃轮次。
    pub(crate) fn lock_immutable_force_relay(&self) -> TraversalPolicySnapshot {
        self.mutate(|snap| snap.force_relay.lock_immutable())
    }

    /// 原子撤销当前活跃轮次（即使策略字段未变化），返回递增后的 `round_generation`。
    pub(crate) fn revoke_active_round(&self, reason: RoundRevokeReason) -> u64 {
        let mut guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        guard.round_generation = guard.round_generation.wrapping_add(1);
        let next = *guard;
        self.tx.send_replace(next);
        drop(guard);
        tracing::debug!(
            ?reason,
            round_generation = next.round_generation,
            "撤销活跃穿透轮次许可"
        );
        next.round_generation
    }

    /// 在权威代次锁内签发许可，避免签发与并发撤销交错。
    pub(crate) fn issue_round_permit(&self, session_nonce: u64) -> Option<RoundPermit> {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        let snap = *guard;
        if session_nonce == 0 || !snap.negotiated.is_enabled() {
            return None;
        }
        let (local_revoked, _) = watch::channel(false);
        let permit = RoundPermit {
            policy: self.tx.subscribe(),
            mu: Arc::clone(&self.mu),
            local_revoked,
            round_generation: snap.round_generation,
            negotiated: snap.negotiated,
            session_nonce,
            revoked: Arc::new(AtomicBool::new(false)),
        };
        drop(guard);
        Some(permit)
    }

    /// 统一更新纯值状态：任何协商版本变化（含 V3→V2）或进入有效强制中转态均立即撤销活跃轮次。
    fn mutate(
        &self,
        f: impl FnOnce(&mut TraversalPolicySnapshot) -> bool,
    ) -> TraversalPolicySnapshot {
        let mut guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        let prev_negotiated = guard.negotiated;
        let prev_force = guard.force_relay.effective();
        if !f(&mut guard) {
            return *guard;
        }
        let next_force = guard.force_relay.effective();
        let next_negotiated = NegotiatedTraversal::resolve(
            guard.local_published_features,
            guard.remote_received_features,
            next_force,
        );
        guard.negotiated = next_negotiated;
        guard.policy_generation = guard.policy_generation.wrapping_add(1);
        if next_negotiated != prev_negotiated || (!prev_force && next_force) {
            guard.round_generation = guard.round_generation.wrapping_add(1);
        }
        let next = *guard;
        self.tx.send_replace(next);
        drop(guard);
        next
    }
}

/// 单轮穿透事务许可：独立于策略代次，任何取消、超时、错误、网络变化、原生接管或协商版本变化均使其失效。
#[derive(Clone)]
pub(crate) struct RoundPermit {
    policy: watch::Receiver<TraversalPolicySnapshot>,
    mu: Arc<Mutex<TraversalPolicySnapshot>>,
    local_revoked: watch::Sender<bool>,
    round_generation: u64,
    negotiated: NegotiatedTraversal,
    session_nonce: u64,
    revoked: Arc<AtomicBool>,
}

impl RoundPermit {
    /// 与路由提交共享权威锁，确保本轮撤销不会穿过正在提交的路由。
    pub(crate) fn revoke(&self) {
        let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if !self.revoked.swap(true, Ordering::AcqRel) {
            self.local_revoked.send_replace(true);
        }
    }

    /// 返回本许可绑定的轮次随机数。
    pub(crate) fn session_nonce(&self) -> u64 {
        self.session_nonce
    }

    /// 返回签发本许可时的协商版本。
    pub(crate) fn negotiated(&self) -> NegotiatedTraversal {
        self.negotiated
    }

    /// 在权威快照锁内核验版本和代次，供读取与原子提交共用。
    fn valid_for(&self, snap: &TraversalPolicySnapshot) -> bool {
        !self.revoked.load(Ordering::Acquire)
            && snap.negotiated.is_enabled()
            && snap.negotiated == self.negotiated
            && snap.round_generation == self.round_generation
    }

    /// 判断本轮许可当前是否仍有效，包括本轮独立撤销和协商版本变更。
    pub(crate) fn is_valid(&self) -> bool {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.valid_for(&guard)
    }

    /// 仅在轮次号和权威代次均匹配时提交同步状态；闭包不得等待网络或调用外部回调。
    pub(crate) fn commit<T>(&self, nonce: u64, publish: impl FnOnce() -> T) -> Option<T> {
        if nonce != self.session_nonce {
            return None;
        }
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if !self.valid_for(&guard) {
            return None;
        }
        Some(publish())
    }

    /// 同时监听策略代次和本轮独立撤销，确保在途异步步骤及时退出。
    pub(crate) async fn wait_revoked(&self) {
        let mut rx = self.policy.clone();
        let mut local = self.local_revoked.subscribe();
        loop {
            if !self.is_valid() {
                return;
            }
            tokio::select! {
                changed = rx.changed() => if changed.is_err() { return; },
                changed = local.changed() => if changed.is_err() { return; },
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/negotiated_traversal.rs"]
mod tests;
