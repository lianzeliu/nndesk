//! Plane 0 高优控制流握手绑定状态机与入站 Bi-Stream 路由分派器。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use iroh::endpoint::{RecvStream, SendStream, VarInt};
use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_protocol::BulkChannelKind;
use tokio::sync::{Mutex, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    audio_stream::{STREAM_TAG_AUDIO, run_audio_stream_reader},
    bulk_stream::IrohBulkStream,
    multiplexer_sidecar::DatagramItem,
};

pub(crate) const STREAM_TAG_CONTROL: u8 = 0x00;
pub(crate) const CONTROL_STREAM_PRIORITY: i32 = 100;
pub(crate) const BULK_STREAM_PRIORITY: i32 = -10;

const INVALID_STREAM_TAG_ERROR_CODE: u32 = 0x1003;
const BULK_OVERLOAD_ERROR_CODE: u32 = 0x1004;
const BI_STREAM_TAG_READ_TIMEOUT: Duration = Duration::from_secs(2);
const BULK_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlState {
    Pending,
    Ready,
    Closed,
}

/// Plane 0 可靠控制流共享句柄容器。
pub(crate) struct ControlPlane {
    pub(crate) business_write_lock: Mutex<Option<crate::control_cutover::DirectWriter>>,
    pub(crate) received_receipt: watch::Sender<Option<(u64, u64)>>,
    pub(crate) send: Mutex<Option<SendStream>>,
    pub(crate) recv: Mutex<Option<RecvStream>>,
    ready_tx: watch::Sender<ControlState>,
    ready_rx: watch::Receiver<ControlState>,
}

impl ControlPlane {
    /// 构造尚未完成首条控制流绑定的被动端控制平面。
    pub(crate) fn pending() -> Arc<Self> {
        let (ready_tx, ready_rx) = watch::channel(ControlState::Pending);
        Arc::new(Self {
            business_write_lock: Mutex::new(None),
            received_receipt: watch::Sender::new(None),
            send: Mutex::new(None),
            recv: Mutex::new(None),
            ready_tx,
            ready_rx,
        })
    }

    /// 使用主动端已打开的控制流构造立即可用的控制平面。
    pub(crate) fn ready(send: SendStream, recv: RecvStream) -> Arc<Self> {
        let (ready_tx, ready_rx) = watch::channel(ControlState::Ready);
        Arc::new(Self {
            business_write_lock: Mutex::new(None),
            received_receipt: watch::Sender::new(None),
            send: Mutex::new(Some(send)),
            recv: Mutex::new(Some(recv)),
            ready_tx,
            ready_rx,
        })
    }

    /// 绑定入站首条控制流并唤醒所有等待中的控制面收发调用。
    pub(crate) async fn attach_incoming(&self, send: SendStream, recv: RecvStream) -> bool {
        if *self.ready_rx.borrow() != ControlState::Pending {
            return false;
        }
        {
            let mut send_guard = self.send.lock().await;
            let mut recv_guard = self.recv.lock().await;
            if send_guard.is_some() || recv_guard.is_some() {
                return false;
            }
            *send_guard = Some(send);
            *recv_guard = Some(recv);
        }
        let _ = self.ready_tx.send(ControlState::Ready);
        true
    }

    /// 仅当控制流尚未建立（`Pending`）时标记关闭以唤醒等待者；
    /// 已进入 `Ready` 的控制流保持可读，确保对端 `CONNECTION_CLOSE` 到达后仍能排空末条消息。
    pub(crate) fn mark_closed_if_pending(&self) {
        self.ready_tx.send_if_modified(|state| {
            if *state == ControlState::Pending {
                *state = ControlState::Closed;
                true
            } else {
                false
            }
        });
    }

    /// 等待控制流就绪；若连接在控制流建立前关闭则返回 `Ok(false)`。
    pub(crate) async fn wait_ready(&self) -> Result<bool, AppError> {
        let mut rx = self.ready_rx.clone();
        loop {
            let state = *rx.borrow_and_update();
            match state {
                ControlState::Ready => return Ok(true),
                ControlState::Closed => return Ok(false),
                ControlState::Pending => {
                    if rx.changed().await.is_err() {
                        return Ok(false);
                    }
                }
            }
        }
    }
}

/// 后台路由所有入站 Bi-Stream：首字节 `0x00` 交给 Plane 0 控制面，`1/2/3` 分发给 Plane 3 批量子流。
pub(crate) async fn run_bi_stream_router(
    conn: crate::quic_adapter::QuicConn,
    control: Arc<ControlPlane>,
    bulk_tx: mpsc::Sender<(BulkChannelKind, Box<dyn BulkStream>)>,
    audio_tx: mpsc::Sender<DatagramItem>,
    shutdown: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = conn.accept_bi() => res,
        };
        let (mut send, mut recv) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                debug!(error = %err, "Bi-Stream 接收循环退出");
                break;
            }
        };

        let mut tag = [0u8; 1];
        let read_res = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                break;
            }
            res = tokio::time::timeout(BI_STREAM_TAG_READ_TIMEOUT, recv.read_exact(&mut tag)) => res,
        };
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(error = %err, "读取入站 Bi-Stream 路由标签失败，忽略该子流");
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                let _ = recv
                    .inner()
                    .stop(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                continue;
            }
            Err(_) => {
                warn!("入站半开 Bi-Stream 读取首字节路由标签超时，立即 reset 防止阻塞");
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                let _ = recv
                    .inner()
                    .stop(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                continue;
            }
        }

        if tag[0] == STREAM_TAG_AUDIO {
            // 音频可靠流：独立读泵解帧投递 datagram 通道，不阻塞路由循环。
            tokio::spawn(run_audio_stream_reader(
                send,
                recv,
                audio_tx.clone(),
                shutdown.clone(),
            ));
            continue;
        }

        if tag[0] == STREAM_TAG_CONTROL {
            let _ = send.set_priority(CONTROL_STREAM_PRIORITY);
            if !matches!(conn, crate::quic_adapter::QuicConn::Iroh(_))
                || !control
                    .attach_incoming(send.into_inner(), recv.into_inner())
                    .await
            {
                warn!("收到重复的 Plane 0 控制流，已忽略");
            }
            continue;
        }

        match BulkChannelKind::from_byte(tag[0]) {
            Ok(kind) => {
                let _ = send.set_priority(BULK_STREAM_PRIORITY);
                let permit = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        let _ = send.reset(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                        break;
                    }
                    res = tokio::time::timeout(BULK_ENQUEUE_TIMEOUT, bulk_tx.reserve()) => match res {
                        Ok(Ok(permit)) => permit,
                        Ok(Err(_)) => {
                            let _ = send.reset(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                            break;
                        }
                        Err(_) => {
                            warn!(?kind, "Plane 3 批量子流接收队列持续满载，立即 reset 拒绝过载子流");
                            let _ = send.reset(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                            let _ = recv.inner().stop(VarInt::from_u32(BULK_OVERLOAD_ERROR_CODE));
                            continue;
                        }
                    },
                };
                permit.send((kind, Box::new(IrohBulkStream::new(send, recv))));
            }
            Err(err) => {
                warn!(tag = tag[0], error = %err, "收到未知 Bi-Stream 路由标签，立即 reset");
                let _ = send.reset(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
                let _ = recv
                    .inner()
                    .stop(VarInt::from_u32(INVALID_STREAM_TAG_ERROR_CODE));
            }
        }
    }
    control.mark_closed_if_pending();
}

/// 按 UTF-8 字符边界安全截断连接关闭原因字节切片，确保可装入单个 QUIC 关闭帧。
pub(crate) fn truncate_utf8_bytes(reason: &str, max_bytes: usize) -> &[u8] {
    if reason.len() <= max_bytes {
        return reason.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    &reason.as_bytes()[..end]
}

/// 在给定 `ShutdownDeadline` 预算内优雅等待或中止后台任务组，返回是否发生超时。
pub(crate) async fn await_or_abort_tasks(
    handles: Vec<tokio::task::JoinHandle<()>>,
    budget: nndesk_application::executor::ShutdownDeadline,
) -> bool {
    let mut timed_out = false;
    for handle in handles {
        let abort_handle = handle.abort_handle();
        let remaining = budget.remaining();
        if remaining.is_zero() || timed_out {
            abort_handle.abort();
            continue;
        }
        if tokio::time::timeout(remaining, handle).await.is_err() {
            abort_handle.abort();
            timed_out = true;
        }
    }
    timed_out
}

/// 相邻 ABR 采样周期的视频发送增量基线。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AbrMetricsCursor {
    last_regular_sent: u64,
    last_keepalive_sent: u64,
    last_resets: u64,
}

impl AbrMetricsCursor {
    /// 计算本次采样窗口相较上次的 `(delta_regular, delta_keepalive, delta_resets)` 并推进游标。
    pub(crate) fn advance(
        &mut self,
        qm: &crate::video_queue::VideoQueueMetrics,
    ) -> (u64, u64, u64) {
        let reg_now = qm.regular_sent_frames();
        let ka_now = qm.sent_keepalive_frames;
        let rst_now = qm.reset_in_flight_streams;

        let d_reg = reg_now.saturating_sub(self.last_regular_sent);
        let d_ka = ka_now.saturating_sub(self.last_keepalive_sent);
        let d_rst = rst_now.saturating_sub(self.last_resets);

        self.last_regular_sent = reg_now;
        self.last_keepalive_sent = ka_now;
        self.last_resets = rst_now;
        (d_reg, d_ka, d_rst)
    }
}

/// 组装带 `150ms` 节流合并保护的接收端 `StreamReset` 回调钩子：仅在外部回调已注册时才刷新节流时间戳，
/// 防止建链初期回调尚未挂载时吞掉首个节流窗口。
pub(crate) fn build_throttled_recv_reset_hook(
    recv_cb_slot: Arc<std::sync::RwLock<Option<crate::video_sender::IdrNeededCallback>>>,
) -> crate::video_sender::IdrNeededCallback {
    let recv_last_fire = Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
    Arc::new(move || {
        let maybe_cb = recv_cb_slot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(cb) = maybe_cb else {
            return;
        };
        let now = std::time::Instant::now();
        {
            let mut guard = recv_last_fire
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_some_and(|prev| {
                now.saturating_duration_since(prev) < crate::video_sender::IDR_CALLBACK_THROTTLE
            }) {
                return;
            }
            *guard = Some(now);
        }
        cb();
    })
}
