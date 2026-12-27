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

    /// 返回拨号期不可变强制中转标志。
    pub const fn immutable(self) -> bool {
        self.immutable_force_relay
    }

    /// 返回本机运行时强制中转标志。
    pub const fn local(self) -> bool {
        self.local_force_relay
    }

    /// 返回远端信令请求的强制中转标志。
    pub const fn remote(self) -> bool {
        self.remote_force_relay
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
    NegotiatedChanged,
    ForceRelayEnabled,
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

/// 连接级共享协商状态容器（无异步锁，绝不跨 `.await` 或同步回调持锁）。
pub(crate) struct NegotiatedTraversalState {
    mu: Mutex<TraversalPolicySnapshot>,
    tx: watch::Sender<TraversalPolicySnapshot>,
}

impl NegotiatedTraversalState {
    /// 创建带指定不可变强制中转约束的新状态容器。
    pub(crate) fn new(immutable_force_relay: bool) -> Self {
        let initial = TraversalPolicySnapshot::new(immutable_force_relay);
        let (tx, _) = watch::channel(initial);
        Self {
            mu: Mutex::new(initial),
            tx,
        }
    }

    /// 读取当前不可变快照（仅复制纯值）。
    pub(crate) fn snapshot(&self) -> TraversalPolicySnapshot {
        *self.tx.borrow()
    }

    /// 读取当前协商出的穿透版本。
    pub(crate) fn negotiated(&self) -> NegotiatedTraversal {
        self.tx.borrow().negotiated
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
        drop(guard);
        self.tx.send_replace(next);
        tracing::debug!(
            ?reason,
            round_generation = next.round_generation,
            "撤销活跃穿透轮次许可"
        );
        next.round_generation
    }

    /// 在协商已启用时为单轮 `session_nonce` 签发独立 `RoundPermit`。
    pub(crate) fn issue_round_permit(&self, session_nonce: u64) -> Option<RoundPermit> {
        let snap = *self.tx.borrow();
        if !snap.negotiated.is_enabled() {
            return None;
        }
        Some(RoundPermit {
            policy: self.tx.subscribe(),
            round_generation: snap.round_generation,
            negotiated: snap.negotiated,
            session_nonce,
            revoked: Arc::new(AtomicBool::new(false)),
        })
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
        drop(guard);
        self.tx.send_replace(next);
        next
    }
}

/// 单轮穿透事务许可：独立于策略代次，任何取消、超时、错误、网络变化、原生接管或协商版本变化均使其失效。
#[derive(Clone)]
pub(crate) struct RoundPermit {
    policy: watch::Receiver<TraversalPolicySnapshot>,
    round_generation: u64,
    negotiated: NegotiatedTraversal,
    session_nonce: u64,
    revoked: Arc<AtomicBool>,
}

impl RoundPermit {
    /// 原子撤销本轮许可（不影响后续新签发的轮次）。
    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    /// 返回本许可绑定的轮次随机数。
    pub(crate) fn session_nonce(&self) -> u64 {
        self.session_nonce
    }

    /// 返回签发本许可时的协商版本。
    pub(crate) fn negotiated(&self) -> NegotiatedTraversal {
        self.negotiated
    }

    /// 返回签发本许可时的 `round_generation`。
    pub(crate) fn round_generation(&self) -> u64 {
        self.round_generation
    }

    /// 判断本轮许可当前是否仍有效（版本变化如 V3→V2 也会立即返回 `false`）。
    pub(crate) fn is_valid(&self) -> bool {
        if self.revoked.load(Ordering::Acquire) {
            return false;
        }
        let snap = *self.policy.borrow();
        snap.negotiated.is_enabled()
            && snap.negotiated == self.negotiated
            && snap.round_generation == self.round_generation
    }

    /// 在不持有策略锁的前提下核验有效性，仅当许可仍有效时执行 `publish`。
    pub(crate) fn if_valid<T>(&self, publish: impl FnOnce() -> T) -> Option<T> {
        if !self.is_valid() {
            return None;
        }
        Some(publish())
    }

    /// 异步等待本轮许可被撤销（用于 `select!` 中立即中止在途探测/握手/切换）。
    pub(crate) async fn wait_revoked(&self) {
        let mut rx = self.policy.clone();
        loop {
            if !self.is_valid() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiated_traversal_requires_both_sides_and_respects_split_force_relay() {
        let state = NegotiatedTraversalState::new(false);
        assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);

        // 仅远端声明不生效（避免信号越过尚未冲刷的 PeerCapabilitiesExt）
        state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
        assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);

        // 本端冲刷完成后升级至 V3（同时声明 V2 兼容位）
        state.record_local_published_features(
            FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2 | FEAT_TRAVERSAL_V3,
        );
        assert_eq!(state.negotiated(), NegotiatedTraversal::V3);

        let permit_v3 = state.issue_round_permit(42).expect("v3 permit");
        assert!(permit_v3.is_valid());

        // 协商版本从 V3 降级为 V2（OOB 仍开启）：活跃 V3 许可必须立即失效
        state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2);
        assert_eq!(state.negotiated(), NegotiatedTraversal::V2);
        assert!(!permit_v3.is_valid());

        // 远端 SetForceRelay(false) 绝不能清除本机 force_relay
        state.set_local_force_relay(true);
        assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);
        state.set_remote_force_relay(true);
        state.set_remote_force_relay(false);
        assert!(state.snapshot().force_relay.local());
        assert!(state.snapshot().force_relay.effective());
        assert_eq!(state.negotiated(), NegotiatedTraversal::Disabled);

        // 解除本机策略后恢复 V2
        state.set_local_force_relay(false);
        assert_eq!(state.negotiated(), NegotiatedTraversal::V2);

        // 不可变策略同样无法被本机或远端清除
        let immutable = NegotiatedTraversalState::new(true);
        immutable.record_local_published_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
        immutable.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
        immutable.set_local_force_relay(false);
        immutable.set_remote_force_relay(false);
        assert!(immutable.snapshot().force_relay.effective());
        assert_eq!(immutable.negotiated(), NegotiatedTraversal::Disabled);
    }

    #[test]
    fn allows_message_gates_upgrade_signals_but_permits_cleanup() {
        let abort = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Abort {
            session_nonce: 1,
            reason: "cancel".into(),
        });
        let receipt = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::ControlReceipt {
            session_nonce: 1,
            delivered: 10,
        });
        let resume = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::ResumePrimary {
            session_nonce: 1,
            acknowledged: 8,
        });
        let v3_ready = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV3Ready {
            session_nonce: 1,
            actual_sockets: 64,
        });
        let v1_ready =
            ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Ready { session_nonce: 1 });
        let caps = ControlMessage::PeerCapabilitiesExt {
            feature_bits: FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3,
            hw_encode: false,
            capture_backend: "test".into(),
        };

        assert!(NegotiatedTraversal::Disabled.allows_message(&caps));
        assert!(NegotiatedTraversal::Disabled.allows_message(&abort));
        assert!(NegotiatedTraversal::Disabled.allows_message(&receipt));
        assert!(NegotiatedTraversal::Disabled.allows_message(&resume));
        assert!(!NegotiatedTraversal::Disabled.allows_message(&v1_ready));
        assert!(!NegotiatedTraversal::Disabled.allows_message(&v3_ready));
        assert!(!NegotiatedTraversal::V2.allows_message(&v3_ready));
        assert!(NegotiatedTraversal::V3.allows_message(&v3_ready));
    }

    #[test]
    fn round_permit_revokes_without_changing_policy_and_isolates_new_rounds() {
        let state = NegotiatedTraversalState::new(false);
        state.record_local_published_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);
        state.record_remote_features(FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3);

        let p1 = state.issue_round_permit(100).unwrap();
        let policy_gen_before = state.snapshot().policy_generation;
        state.revoke_active_round(RoundRevokeReason::Timeout);
        assert!(!p1.is_valid());
        assert_eq!(state.snapshot().policy_generation, policy_gen_before);

        let p2 = state.issue_round_permit(200).unwrap();
        assert!(p2.is_valid());
        assert_eq!(p2.session_nonce(), 200);
        p2.revoke();
        assert!(!p2.is_valid());

        let p3 = state.issue_round_permit(300).unwrap();
        assert!(p3.is_valid());
    }
}
