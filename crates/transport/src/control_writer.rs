//! 业务和主流信令分别排队，调用方撤销等待也不会取消半帧。
//!
//! 新增约束：
//! - 仅在 `PeerCapabilitiesExt` 实际完成序列化与冲刷后才更新 `local_published_features`；
//! - 出队与实际写锁内均复核 `NegotiatedTraversal` / `RoundPermit`，阻止升级信令越过能力协商帧；
//! - 主流单帧写入超时后置位 `primary_poisoned`，拒绝继续向失步字节流写帧。
//!
//! @author kongweiguang

use crate::{
    control_plane::ControlPlane,
    negotiated_traversal::{NegotiatedTraversal, NegotiatedTraversalState, RoundPermit},
};
use nndesk_application::AppError;
use nndesk_protocol::ControlMessage;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

pub(crate) enum WriteOp {
    Message(ControlMessage),
    MessageWithPermit {
        message: ControlMessage,
        permit: RoundPermit,
    },
    Cutover {
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
        permit: crate::p2p_upgrade_actor::CutoverPermit,
    },
    CutoverWithRoundPermit {
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
        permit: crate::p2p_upgrade_actor::CutoverPermit,
        round_permit: RoundPermit,
    },
    Failback(u64),
}

type Completion = oneshot::Sender<Result<(), AppError>>;
type Request = (WriteOp, Option<Completion>);

#[derive(Clone)]
pub(crate) struct ControlWriter {
    business: mpsc::Sender<Request>,
    signals: mpsc::Sender<Request>,
    pub(crate) receipts: watch::Sender<Option<(u64, u64)>>,
    traversal: Arc<NegotiatedTraversalState>,
    primary_poisoned: Arc<AtomicBool>,
}

impl ControlWriter {
    /// 业务 FIFO 保留切换顺序，独立信令泵在直连写满时仍能刷新主流上的累计确认。
    pub(crate) fn start(
        control: Arc<ControlPlane>,
        shutdown: CancellationToken,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        Self::start_with_traversal(
            control,
            shutdown,
            Arc::new(NegotiatedTraversalState::new(false)),
        )
    }

    /// 供组合根注入带不可变 `force_relay` 约束的共享 `NegotiatedTraversalState`。
    pub(crate) fn start_with_traversal(
        control: Arc<ControlPlane>,
        shutdown: CancellationToken,
        traversal: Arc<NegotiatedTraversalState>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (business, mut requests) = mpsc::channel::<Request>(64);
        let (signals, mut signal_rx) = mpsc::channel::<Request>(64);
        let (receipts, mut receipt_rx) = watch::channel(None::<(u64, u64)>);
        let primary_poisoned = Arc::new(AtomicBool::new(false));
        let business_traversal = Arc::clone(&traversal);
        let signal_traversal = Arc::clone(&traversal);
        let business_poisoned = Arc::clone(&primary_poisoned);
        let signal_poisoned = Arc::clone(&primary_poisoned);

        let task = tokio::spawn(async move {
            let run = async {
                while let Some((op, completion)) = requests.recv().await {
                    let result = match op {
                        WriteOp::Message(message) => {
                            let cap_bits = match &message {
                                ControlMessage::PeerCapabilitiesExt { feature_bits, .. } => {
                                    Some(*feature_bits)
                                }
                                _ => None,
                            };
                            let res = control
                                .write_checked(
                                    &message,
                                    Some(&business_traversal),
                                    None,
                                    Some(&business_poisoned),
                                )
                                .await;
                            // 仅在 PeerCapabilitiesExt 实际写入并冲刷成功后发布本端能力位。
                            if res.is_ok()
                                && let Some(bits) = cap_bits
                            {
                                business_traversal.record_local_published_features(bits);
                            }
                            res
                        }
                        WriteOp::MessageWithPermit { message, permit } => {
                            if !business_traversal.negotiated().allows_message(&message)
                                || !permit.is_valid()
                            {
                                Err(AppError::Cancelled("升级信令许可已失效".into()))
                            } else {
                                control
                                    .write_checked(
                                        &message,
                                        Some(&business_traversal),
                                        Some(&permit),
                                        Some(&business_poisoned),
                                    )
                                    .await
                            }
                        }
                        WriteOp::Cutover {
                            nonce,
                            epoch,
                            stream,
                            connection,
                            permit,
                        } => {
                            control
                                .cutover_checked(
                                    nonce,
                                    epoch,
                                    stream,
                                    connection,
                                    &permit,
                                    None,
                                    Some(&business_poisoned),
                                )
                                .await
                        }
                        WriteOp::CutoverWithRoundPermit {
                            nonce,
                            epoch,
                            stream,
                            connection,
                            permit,
                            round_permit,
                        } => {
                            control
                                .cutover_checked(
                                    nonce,
                                    epoch,
                                    stream,
                                    connection,
                                    &permit,
                                    Some(&round_permit),
                                    Some(&business_poisoned),
                                )
                                .await
                        }
                        WriteOp::Failback(nonce) => {
                            control
                                .failback_checked(nonce, Some(&business_poisoned))
                                .await
                        }
                    };
                    if let Some(completion) = completion {
                        let _ = completion.send(result);
                    } else if let Err(err) = result {
                        tracing::warn!(%err, "异步控制帧写入失败");
                    }
                }
            };
            let primary = async {
                loop {
                    tokio::select! {
                        changed = receipt_rx.changed() => {
                            if changed.is_err() { return; }
                            let latest = *receipt_rx.borrow_and_update();
                            if let Some((session_nonce, delivered)) = latest {
                                let msg = nndesk_protocol::P2pUpgradeMessage::ControlReceipt { session_nonce, delivered };
                                if let Err(err) = control
                                    .write_checked(
                                        &ControlMessage::P2pUpgradeSignal(msg),
                                        Some(&signal_traversal),
                                        None,
                                        Some(&signal_poisoned),
                                    )
                                    .await
                                {
                                    tracing::warn!(%err, "主流累计确认失败");
                                    return;
                                }
                            }
                        }
                        request = signal_rx.recv() => {
                            let Some((op, completion)) = request else { return; };
                            let result = match op {
                                WriteOp::Message(msg) => {
                                    if !signal_traversal.negotiated().allows_message(&msg) {
                                        Err(AppError::Cancelled(
                                            "出队时协商版本不允许发送该升级信令".into(),
                                        ))
                                    } else {
                                        control
                                            .write_checked(
                                                &msg,
                                                Some(&signal_traversal),
                                                None,
                                                Some(&signal_poisoned),
                                            )
                                            .await
                                    }
                                }
                                WriteOp::MessageWithPermit { message, permit } => {
                                    if !signal_traversal.negotiated().allows_message(&message)
                                        || !permit.is_valid()
                                    {
                                        Err(AppError::Cancelled(
                                            "出队时轮次许可或协商版本已失效".into(),
                                        ))
                                    } else {
                                        control
                                            .write_checked(
                                                &message,
                                                Some(&signal_traversal),
                                                Some(&permit),
                                                Some(&signal_poisoned),
                                            )
                                            .await
                                    }
                                }
                                _ => Err(AppError::InvalidState("信令队列收到非法写操作".into())),
                            };
                            if let Some(completion) = completion {
                                let _ = completion.send(result);
                            } else if let Err(err) = result {
                                tracing::warn!(%err, "主流信令失败");
                            }
                        }
                    }
                }
            };
            tokio::select! { _ = run => (), _ = primary => (), _ = shutdown.cancelled() => () }
        });
        (
            Self {
                business,
                signals,
                receipts,
                traversal,
                primary_poisoned,
            },
            task,
        )
    }

    /// 返回关联的连接级协商状态句柄。
    pub(crate) fn traversal_state(&self) -> Arc<NegotiatedTraversalState> {
        Arc::clone(&self.traversal)
    }

    /// 返回当前生效的穿透协商版本。
    pub(crate) fn negotiated_traversal(&self) -> NegotiatedTraversal {
        self.traversal.negotiated()
    }

    /// 更新本机域强制中转状态。
    pub(crate) fn set_local_force_relay(&self, enabled: bool) {
        self.traversal.set_local_force_relay(enabled);
    }

    /// 更新远端域强制中转状态（远端 `false` 绝不清除本机或不可变策略）。
    pub(crate) fn set_remote_force_relay(&self, enabled: bool) {
        self.traversal.set_remote_force_relay(enabled);
    }

    /// 记录对端上报的扩展能力位。
    pub(crate) fn record_remote_features(&self, bits: u64) {
        self.traversal.record_remote_features(bits);
    }

    /// 判断主流写端是否已因超时失步而被污染。
    pub(crate) fn is_primary_poisoned(&self) -> bool {
        self.primary_poisoned.load(Ordering::Acquire)
    }

    /// 主路径信令必须绕过可能被直连流控暂停的业务队列。
    fn lane(&self, op: &WriteOp) -> &mpsc::Sender<Request> {
        match op {
            WriteOp::Message(ControlMessage::P2pUpgradeSignal(_))
            | WriteOp::MessageWithPermit {
                message: ControlMessage::P2pUpgradeSignal(_),
                ..
            } => &self.signals,
            _ => &self.business,
        }
    }

    /// 同步入队保留容量上限，调用方可立即响应过载。
    pub(crate) fn enqueue(&self, message: ControlMessage) -> bool {
        let op = WriteOp::Message(message);
        self.lane(&op).try_send((op, None)).is_ok()
    }

    /// 应答只表示完整帧写入或路由恢复完成，丢弃应答接收端不会破坏顺序。
    pub(crate) async fn submit(&self, op: WriteOp) -> Result<(), AppError> {
        let (send, recv) = oneshot::channel();
        self.lane(&op)
            .send((op, Some(send)))
            .await
            .map_err(|_| AppError::Transport("控制写队列已关闭".into()))?;
        recv.await
            .map_err(|_| AppError::Transport("控制写任务已关闭".into()))?
    }

    /// 携 `RoundPermit` 发送控制信令；出队与实际写锁内均会复核许可有效性。
    pub(crate) async fn write_with_permit(
        &self,
        message: ControlMessage,
        permit: RoundPermit,
    ) -> Result<(), AppError> {
        self.submit(WriteOp::MessageWithPermit { message, permit })
            .await
    }

    /// 信令与业务分别保序，调用方都可等到完整帧写入结束。
    pub(crate) async fn write(&self, message: ControlMessage) -> Result<(), AppError> {
        self.submit(WriteOp::Message(message)).await
    }
}
