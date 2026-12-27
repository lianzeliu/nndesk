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
struct Cursor {
    nonce: Option<u64>,
    expected_nonce: Option<u64>,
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

    /// 校验入站 `DirectSwitchReady` 的轮次号是否合法，通过前绝不改动游标状态。
    fn validate_switch_nonce(&self, session_nonce: u64) -> bool {
        if session_nonce == 0 || self.retired_nonces.contains(&session_nonce) {
            return false;
        }
        if let Some(expected) = self.expected_nonce
            && expected != session_nonce
        {
            return false;
        }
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
        self.cursor.lock().await.expected_nonce = nonce;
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
                        let mut cursor = self.cursor.lock().await;
                        if cursor.nonce == Some(session_nonce) {
                            cursor.skip = cursor.delivered.saturating_sub(acknowledged);
                            cursor.nonce = None;
                        }
                        cursor.retire(session_nonce);
                        continue;
                    }
                    ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
                        session_nonce,
                        ..
                    }) => {
                        // 先预留输出通道容量再加锁，杜绝持锁 await 背压通道形成死锁环。
                        let Ok(permit) = self.tx.reserve().await else {
                            break;
                        };
                        let mut cursor = self.cursor.lock().await;
                        if !cursor.validate_switch_nonce(session_nonce) {
                            tracing::warn!(
                                session_nonce,
                                active_nonce = ?cursor.nonce,
                                expected_nonce = ?cursor.expected_nonce,
                                "忽略非法或已退役的 DirectSwitchReady，保留当前交付游标"
                            );
                            continue;
                        }
                        cursor.nonce = Some(session_nonce);
                        cursor.delivered = 0;
                        cursor.skip = 0;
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
                        if cursor.skip > 0 {
                            cursor.skip -= 1;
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
                cursor.delivered += 1;
                cursor.delivered
            };
            receipts.send_replace(Some((nonce, delivered)));
        }
        Ok(())
    }
}
