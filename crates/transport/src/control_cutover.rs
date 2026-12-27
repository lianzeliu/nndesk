//! 主控制流上的切换栅栏、累计确认与可恢复有界重放。
//!
//! 设计约束：
//! - `failback()` 与写失败重放期间，待重放帧始终保留在 `DirectWriter` 内，
//!   直到全部未确认帧成功写入主流或主流已确定失效/污染；
//! - 主流单帧写入中途超时时立即 `reset` 并置位 `poisoned`，禁止复用失步字节流；
//! - 每次发送升级信令与发布 `DirectWriter` 前均在锁内复核 `NegotiatedTraversal` / `RoundPermit`。
//!
//! @author kongweiguang

use crate::{
    control_plane::ControlPlane,
    negotiated_traversal::{NegotiatedTraversalState, RoundPermit},
};
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, P2pUpgradeMessage as Signal, encode_control_frame};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// 控制写单次预算：主流背压或业务锁长期被占用时必须有界返回，
/// 否则一次卡死的切换会让「10s→30s→90s→300s」维护序列彻底停摆（审计 P1-07）。
const CONTROL_STREAM_WRITE_BUDGET: Duration = Duration::from_secs(5);
/// 单帧写入中途超时后用于复位失步流的应用错误码。
const CONTROL_STREAM_TIMEOUT_RESET_CODE: u32 = 0x1009;

pub(crate) struct DirectWriter {
    nonce: u64,
    /// `Some` 表示直连写端活跃；`None` 表示已进入待重放状态，待 `pending` 清空前不得丢弃所有权。
    stream: Option<noq::SendStream>,
    connection: noq::Connection,
    acknowledged: u64,
    /// 标记 `ResumePrimary` 栅栏是否已完整写入主流，避免重试重放时重复发送。
    resume_sent: bool,
    pending: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// 保留错误原因供会话层决定是否关闭主连接。
fn failed(err: impl std::fmt::Display) -> AppError {
    AppError::Transport(err.to_string())
}

/// 向直连 `noq::SendStream` 写入完整帧；超时即 reset 失步流，绝不继续复用半帧通道。
async fn write_bounded_noq(stream: &mut noq::SendStream, frame: &[u8]) -> Result<(), AppError> {
    match tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, stream.write_all(frame)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(failed(err)),
        Err(_) => {
            let _ = stream.reset(noq::VarInt::from_u32(CONTROL_STREAM_TIMEOUT_RESET_CODE));
            Err(AppError::Timeout("直连控制流写入超时，已复位".to_owned()))
        }
    }
}

/// 向主流 `iroh::endpoint::SendStream` 写入完整帧；超时立即标记污染并复位，禁止复用失步字节流。
async fn write_bounded_primary(
    stream: &mut iroh::endpoint::SendStream,
    frame: &[u8],
    poisoned: Option<&AtomicBool>,
) -> Result<(), AppError> {
    if poisoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(failed("主控制流已因写入超时失步而关闭"));
    }
    match tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, stream.write_all(frame)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(failed(err)),
        Err(_) => {
            if let Some(flag) = poisoned {
                flag.store(true, Ordering::Release);
            }
            let _ = stream.reset(iroh::endpoint::VarInt::from_u32(
                CONTROL_STREAM_TIMEOUT_RESET_CODE,
            ));
            Err(AppError::Timeout(
                "主控制流写入超时，流已标记失步并复位".to_owned(),
            ))
        }
    }
}

/// 以统一预算获取异步锁；超时视为写端不可用而非继续排队。
async fn lock_bounded<'a, T>(
    lock: &'a tokio::sync::Mutex<T>,
) -> Result<tokio::sync::MutexGuard<'a, T>, AppError> {
    tokio::time::timeout(CONTROL_STREAM_WRITE_BUDGET, lock.lock())
        .await
        .map_err(|_| AppError::Timeout("控制写队列锁等待超出预算".to_owned()))
}

impl ControlPlane {
    /// 业务顺序锁将栅栏与路由发布连为一次操作；在写主流与发布 `DirectWriter` 前
    /// 同时复核 `CutoverPermit` 与可选的 `RoundPermit`，防止已撤销或版本变化轮次发布过时直连写端。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn cutover_checked(
        &self,
        nonce: u64,
        epoch: u32,
        stream: noq::SendStream,
        connection: noq::Connection,
        permit: &crate::p2p_upgrade_actor::CutoverPermit,
        round_permit: Option<&RoundPermit>,
        primary_poisoned: Option<&AtomicBool>,
    ) -> Result<(), AppError> {
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        let marker = ControlMessage::P2pUpgradeSignal(Signal::DirectSwitchReady {
            session_nonce: nonce,
            switch_epoch: epoch,
        });
        let encoded = encode_control_frame(&marker)?;
        {
            let mut guard = lock_bounded(&self.send).await?;
            permit
                .if_current(|| ())
                .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
            if let Some(rp) = round_permit
                && !rp.is_valid()
            {
                return Err(AppError::Cancelled("轮次许可已撤销".into()));
            }
            let primary = guard.as_mut().ok_or_else(|| failed("主流不可用"))?;
            write_bounded_primary(primary, &encoded, primary_poisoned).await?;
        }
        if let Some(rp) = round_permit
            && !rp.is_valid()
        {
            return Err(AppError::Cancelled("轮次许可已撤销".into()));
        }
        permit
            .if_current(|| {
                *direct = Some(DirectWriter {
                    nonce,
                    stream: Some(stream),
                    connection,
                    acknowledged: 0,
                    resume_sent: false,
                    pending: VecDeque::new(),
                    bytes: 0,
                });
            })
            .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
        Ok(())
    }

    /// 在下一次写入或回退前回收已确认前缀，主流读取因此无需争用业务锁。
    fn apply_receipt(&self, writer: &mut DirectWriter) {
        if let Some((nonce, delivered)) = *self.received_receipt.borrow()
            && writer.nonce == nonce
            && delivered <= writer.acknowledged + writer.pending.len() as u64
        {
            while writer.acknowledged < delivered {
                writer.bytes -= writer.pending.pop_front().expect("确认范围已校验").len();
                writer.acknowledged += 1;
            }
        }
    }

    /// 就地重放待发送队列：仅在每一帧确认写入主流后才出队，
    /// 因此超时或取消中断重放时不会丢失任何未确认帧。
    async fn replay_in_place(
        &self,
        direct: &mut Option<DirectWriter>,
        primary_poisoned: Option<&AtomicBool>,
    ) -> Result<(), AppError> {
        let Some(writer) = direct.as_mut() else {
            return Ok(());
        };
        writer.stream = None;
        self.apply_receipt(writer);
        let mut guard = lock_bounded(&self.send).await?;
        let primary = match guard.as_mut() {
            Some(primary) => primary,
            None => {
                // 主流已确定终结，不再有重放目标。
                *direct = None;
                return Err(failed("主流不可用"));
            }
        };
        if !writer.resume_sent {
            let resume = Signal::ResumePrimary {
                session_nonce: writer.nonce,
                acknowledged: writer.acknowledged,
            };
            let encoded = encode_control_frame(&ControlMessage::P2pUpgradeSignal(resume))?;
            if let Err(err) = write_bounded_primary(primary, &encoded, primary_poisoned).await {
                if primary_poisoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    *direct = None;
                }
                return Err(err);
            }
            writer.resume_sent = true;
        }
        while let Some(frame) = writer.pending.front() {
            if let Err(err) = write_bounded_primary(primary, frame, primary_poisoned).await {
                if primary_poisoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    *direct = None;
                }
                return Err(err);
            }
            let popped = writer.pending.pop_front().expect("队首已确认存在");
            writer.bytes = writer.bytes.saturating_sub(popped.len());
            writer.acknowledged += 1;
        }
        *direct = None;
        Ok(())
    }

    /// 旧轮的关闭事件不能撤销下一轮已发布的写端；重放未完成前保留 `DirectWriter` 所有权不丢帧。
    pub(crate) async fn failback_checked(
        &self,
        nonce: u64,
        primary_poisoned: Option<&AtomicBool>,
    ) -> Result<(), AppError> {
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        if direct.as_ref().is_some_and(|writer| writer.nonce == nonce) {
            self.replay_in_place(&mut direct, primary_poisoned).await?;
        }
        Ok(())
    }

    /// 主流上的完整帧不能交错，独立写锁允许直连流控期间继续发送信令；
    /// 真正写入前在锁内复核协商版本与可选 `RoundPermit`。
    async fn write_primary_checked(
        &self,
        msg: &ControlMessage,
        frame: &[u8],
        traversal: Option<&NegotiatedTraversalState>,
        round_permit: Option<&RoundPermit>,
        primary_poisoned: Option<&AtomicBool>,
    ) -> Result<(), AppError> {
        let mut guard = lock_bounded(&self.send).await?;
        if let Some(state) = traversal
            && !state.negotiated().allows_message(msg)
        {
            return Err(AppError::Cancelled(
                "当前协商版本不允许发送该升级信令".into(),
            ));
        }
        if let Some(rp) = round_permit
            && !rp.is_valid()
        {
            return Err(AppError::Cancelled("轮次许可已撤销".into()));
        }
        let primary = guard.as_mut().ok_or_else(|| failed("主流不可用"))?;
        write_bounded_primary(primary, frame, primary_poisoned).await
    }

    /// 保存完整帧后才写入可撤销的链路；写半帧或重放失败时仍保留未确认帧队列以便恢复。
    pub(crate) async fn write_checked(
        &self,
        msg: &ControlMessage,
        traversal: Option<&NegotiatedTraversalState>,
        round_permit: Option<&RoundPermit>,
        primary_poisoned: Option<&AtomicBool>,
    ) -> Result<(), AppError> {
        if !self.wait_ready().await? {
            return Err(failed("主控制流已关闭"));
        }
        if primary_poisoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(failed("主控制流已因写入超时失步而关闭"));
        }
        let encoded = encode_control_frame(msg)?;
        if matches!(msg, ControlMessage::P2pUpgradeSignal(_)) {
            return self
                .write_primary_checked(msg, &encoded, traversal, round_permit, primary_poisoned)
                .await;
        }
        let mut direct = lock_bounded(&self.business_write_lock).await?;
        if let Some(writer) = direct.as_mut() {
            // 若前一次回退/重放尚未完成，先尝试排空待重放帧，确保严格 FIFO 不丢帧。
            if writer.stream.is_none() {
                self.replay_in_place(&mut direct, primary_poisoned).await?;
            } else {
                self.apply_receipt(writer);
                if writer.pending.len() < 256 && writer.bytes + encoded.len() <= 8 * 1024 * 1024 {
                    writer.bytes += encoded.len();
                    writer.pending.push_back(encoded);
                    let write_res = {
                        let stream = writer.stream.as_mut().expect("直连写端活跃");
                        let frame = writer.pending.back().expect("完整帧已缓存");
                        write_bounded_noq(stream, frame).await
                    };
                    if write_res.is_ok() {
                        return Ok(());
                    }
                    writer.connection.close(0u32.into(), b"control write");
                    return self.replay_in_place(&mut direct, primary_poisoned).await;
                }
                writer.connection.close(0u32.into(), b"control backlog");
                self.replay_in_place(&mut direct, primary_poisoned).await?;
            }
        }
        self.write_primary_checked(msg, &encoded, traversal, round_permit, primary_poisoned)
            .await
    }
}
