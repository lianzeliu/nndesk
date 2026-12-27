//! 两路可靠控制流共享一个交付游标，以切换标记划分顺序。
//!
//! 并发与事务约束：
//! - 始终先 `tx.reserve().await` 预留输出容量再加锁交付游标，彻底消除持锁等待通道背压的死锁环；
//! - `DirectSwitchReady` 必须在重置交付游标前校验轮次 `session_nonce`（拒绝零值、已退役与非预期轮号）。
//!
//! @author kongweiguang

use crate::{
    bulk_stream::read_length_prefixed_frame,
    control_decode::{ControlFrameDecode, decode_control_frame_tolerant},
    control_plane::ControlPlane,
};
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, MAX_CONTROL_FRAME_BYTES, P2pUpgradeMessage as Signal};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::{Mutex, mpsc};

pub(crate) type ControlItem = Result<Option<ControlMessage>, AppError>;

const MAX_RETIRED_NONCES: usize = 64;

#[derive(Default)]
pub(crate) struct Cursor {
    nonce: Option<u64>,
    expected_nonce: Option<u64>,
    switch_epoch: Option<u32>,
    retired_nonces: VecDeque<u64>,
    delivered: u64,
    skip: u64,
}

impl Cursor {
    /// 记录已退役轮次号，避免迟到或重放的 `DirectSwitchReady` 误重置新轮游标。
    fn retire(&mut self, nonce: u64) {
        if nonce == 0 || self.retired_nonces.contains(&nonce) {
            return;
        }
        if self.retired_nonces.len() == MAX_RETIRED_NONCES {
            self.retired_nonces.pop_front();
        }
        self.retired_nonces.push_back(nonce);
        if self.expected_nonce == Some(nonce) {
            self.expected_nonce = None;
        }
    }

    /// 仅接受明确预期的新轮次；旧轮次重放尚未结算时不能覆盖交付游标。
    fn validate_switch_nonce(&self, session_nonce: u64) -> bool {
        session_nonce != 0
            && self.expected_nonce == Some(session_nonce)
            && !self.retired_nonces.contains(&session_nonce)
            && self.nonce.is_none()
            && self.skip == 0
    }

    /// 为握手设置唯一可接收的栅栏，预期不得绕过退役与回放状态。
    pub(crate) fn expect(&mut self, nonce: Option<u64>) {
        self.expected_nonce = nonce;
    }

    /// 只消费一次握手预期并绑定切换代次，重复栅栏不能重置累计交付数。
    pub(crate) fn accept_switch(&mut self, session_nonce: u64, switch_epoch: u32) -> bool {
        if !self.validate_switch_nonce(session_nonce) {
            return false;
        }
        self.expected_nonce = None;
        self.nonce = Some(session_nonce);
        self.switch_epoch = Some(switch_epoch);
        self.delivered = 0;
        self.skip = 0;
        true
    }

    /// 只有当前直连轮次可以推进累计交付，回放依据该值去重。
    pub(crate) fn record_delivery(&mut self, nonce: u64) -> Option<u64> {
        if self.nonce != Some(nonce) {
            return None;
        }
        self.delivered += 1;
        Some(self.delivered)
    }

    /// 退役轮次前固定待跳过的直连前缀，保留游标直到主流重放消费完毕。
    pub(crate) fn resume(&mut self, session_nonce: u64, acknowledged: u64) {
        if self.nonce == Some(session_nonce) {
            self.skip = self.delivered.saturating_sub(acknowledged);
            self.nonce = None;
            self.switch_epoch = None;
        }
        self.retire(session_nonce);
    }

    /// 逐帧消费主流重放前缀，不能因迟到栅栏重新开始计数。
    pub(crate) fn skip_replayed(&mut self) -> bool {
        if self.skip == 0 {
            return false;
        }
        self.skip -= 1;
        true
    }
}

pub(crate) struct ControlIngress {
    cursor: Mutex<Cursor>,
    tx: mpsc::Sender<ControlItem>,
}

/// 未知的后续协议变体可跳过，已知帧损坏保留错误。
async fn next(recv: &mut noq::RecvStream) -> ControlItem {
    while let Some(frame) = read_length_prefixed_frame(recv, MAX_CONTROL_FRAME_BYTES).await? {
        match decode_control_frame_tolerant(&frame)? {
            ControlFrameDecode::Known(msg) => return Ok(Some(msg)),
            ControlFrameDecode::UnknownVariant(tag) => tracing::warn!(tag, "跳过未知控制帧"),
        }
    }
    Ok(None)
}

impl ControlIngress {
    /// 有界交付通道把业务背压传回两条 QUIC 流。
    pub(crate) fn new() -> (Arc<Self>, mpsc::Receiver<ControlItem>) {
        let (tx, rx) = mpsc::channel(64);
        (
            Arc::new(Self {
                cursor: Mutex::default(),
                tx,
            }),
            rx,
        )
    }

    /// 绑定当前握手期望接收的 `DirectSwitchReady` 轮次号（设为 `None` 表示解除绑定）。
    pub(crate) async fn set_expected_direct_nonce(&self, nonce: Option<u64>) {
        self.cursor.lock().await.expect(nonce);
    }

    /// 将已结束或取消的轮次号加入退役集合，阻止迟到栅栏污染后续轮次。
    pub(crate) async fn retire_direct_nonce(&self, nonce: u64) {
        self.cursor.lock().await.retire(nonce);
    }

    /// 常驻主流的完整帧读取不因应用取消单次接收而丢失半帧。
    pub(crate) async fn primary(&self, control: Arc<ControlPlane>) {
        let result = async {
            if !control.wait_ready().await? {
                return Ok(None);
            }
            let mut guard = control.recv.lock().await;
            let Some(recv) = guard.as_mut() else {
                return Ok(None);
            };
            while let Some(msg) = next(recv).await? {
                match msg {
                    ControlMessage::P2pUpgradeSignal(Signal::ControlReceipt {
                        session_nonce,
                        delivered,
                    }) => {
                        control
                            .received_receipt
                            .send_replace(Some((session_nonce, delivered)));
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::ResumePrimary {
                        session_nonce,
                        acknowledged,
                    }) => {
                        self.cursor.lock().await.resume(session_nonce, acknowledged);
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
                        session_nonce,
                        switch_epoch,
                    }) => {
                        // 先预留输出通道容量再加锁，杜绝持锁 await 背压通道形成死锁环。
                        let Ok(permit) = self.tx.reserve().await else {
                            break;
                        };
                        let mut cursor = self.cursor.lock().await;
                        if !cursor.accept_switch(session_nonce, switch_epoch) {
                            tracing::warn!(
                                session_nonce,
                                active_nonce = ?cursor.nonce,
                                expected_nonce = ?cursor.expected_nonce,
                                "忽略非法或已退役的 DirectSwitchReady，保留当前交付游标"
                            );
                            continue;
                        }
                        drop(cursor);
                        permit.send(Ok(Some(msg)));
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::Abort { session_nonce, .. }) => {
                        let Ok(permit) = self.tx.reserve().await else {
                            break;
                        };
                        self.cursor.lock().await.retire(session_nonce);
                        permit.send(Ok(Some(msg)));
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(_) => {
                        let Ok(permit) = self.tx.reserve().await else {
                            break;
                        };
                        permit.send(Ok(Some(msg)));
                        continue;
                    }
                    _ => {
                        let Ok(permit) = self.tx.reserve().await else {
                            break;
                        };
                        let mut cursor = self.cursor.lock().await;
                        if cursor.skip_replayed() {
                            continue;
                        }
                        drop(cursor);
                        permit.send(Ok(Some(msg)));
                        continue;
                    }
                }
            }
            Ok(None)
        }
        .await;
        let _ = self.tx.send(result).await;
    }

    /// 收到双方栅栏后才启动直连读取：先预留输出容量再加锁校验轮次并提交游标，绝不持锁 await。
    pub(crate) async fn direct(
        &self,
        nonce: u64,
        mut recv: noq::RecvStream,
        receipts: &tokio::sync::watch::Sender<Option<(u64, u64)>>,
    ) -> Result<(), AppError> {
        while let Some(msg) = next(&mut recv).await? {
            if matches!(msg, ControlMessage::P2pUpgradeSignal(_)) {
                return Err(AppError::Transport("直连控制流收到主路径专属信令".into()));
            }
            let Ok(permit) = self.tx.reserve().await else {
                break;
            };
            let delivered = {
                let mut cursor = self.cursor.lock().await;
                if cursor.nonce != Some(nonce) {
                    break;
                }
                permit.send(Ok(Some(msg)));
                cursor.record_delivery(nonce).expect("直连轮次已校验")
            };
            receipts.send_replace(Some((nonce, delivered)));
        }
        Ok(())
    }
}
