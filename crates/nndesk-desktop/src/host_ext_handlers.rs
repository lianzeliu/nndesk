//! 被控端扩展指令执行器（`MobileViewportFitRequest` 与 `ListAppsCatalogV2`）。
//!
//! WebRTC P2P 旁路已移除：全部数据面走 Iroh QUIC 四平面。`WebRtcSessionSlot`
//! 仅保留既有调用面的 QUIC 直通垫片，旧主控发来 Offer 时回 `FallbackRelay`。
//!
//! @author kongweiguang

#[path = "host_ext_ops.rs"]
mod ext_ops;

pub(crate) use ext_ops::{
    spawn_icons, spawn_list_apps_catalog_v2_op, spawn_list_standalone_apps_op,
    spawn_mobile_viewport_fit_op,
};

use std::sync::Arc;

use nndesk_application::{AppError, ControlMessage, ports::transport::PeerTransport};
use nndesk_protocol::{DatagramPacket, WebRtcSignalKind};
use nndesk_transport::{AbrLinkActivity, AbrSample, IrohPeerTransport};
use tokio::sync::mpsc;

/// 单会话数据面槽（WebRTC 已移除，恒走 QUIC）。
#[derive(Clone)]
pub(crate) struct WebRtcSessionSlot {
    _ctrl_inject_tx: mpsc::Sender<ControlMessage>,
    _dgram_inject_tx: mpsc::Sender<DatagramPacket>,
}

impl WebRtcSessionSlot {
    /// 创建槽及注入通道接收端（无旁路注入，接收端恒空）。
    pub(crate) fn new() -> (
        Self,
        mpsc::Receiver<ControlMessage>,
        mpsc::Receiver<DatagramPacket>,
    ) {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let (dgram_tx, dgram_rx) = mpsc::channel(256);
        (
            Self {
                _ctrl_inject_tx: ctrl_tx,
                _dgram_inject_tx: dgram_tx,
            },
            ctrl_rx,
            dgram_rx,
        )
    }

    /// 非阻塞入队控制帧（QUIC Plane 0 FIFO 写队列）。
    pub(crate) fn try_enqueue_or_p2p(&self, peer: &IrohPeerTransport, msg: ControlMessage) -> bool {
        peer.try_enqueue_control(msg)
    }

    /// 异步背压发送控制帧（QUIC Plane 0）。
    pub(crate) async fn send_control_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        msg: &ControlMessage,
    ) -> Result<(), AppError> {
        peer.send_control(msg).await
    }

    /// 发送 Datagram（QUIC Plane 1）。
    pub(crate) async fn send_datagram_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        pkt: &DatagramPacket,
    ) -> Result<(), AppError> {
        peer.send_datagram(pkt).await
    }

    /// 采样 ABR 实时输入（QUIC 链路统计）。
    pub(crate) fn sample_abr_inputs(
        &self,
        peer: &IrohPeerTransport,
        is_keepalive: bool,
    ) -> (AbrSample, AbrLinkActivity) {
        peer.sample_abr_inputs(is_keepalive)
    }

    /// 关闭槽（无旁路资源，空操作）。
    pub(crate) fn shutdown(&self) {}

    /// 处理旧主控的 WebRTC 信令：Offer 直接回 `FallbackRelay`，其余忽略。
    pub(crate) fn handle_signal(
        &self,
        kind: WebRtcSignalKind,
        _payload: String,
        peer: Arc<IrohPeerTransport>,
    ) {
        if kind == WebRtcSignalKind::Offer {
            tokio::spawn(async move {
                let _ = peer
                    .send_control(&ControlMessage::WebRtcSignal {
                        kind: WebRtcSignalKind::FallbackRelay,
                        payload: "WebRTC 已移除，请走中继".to_owned(),
                        mid: None,
                        mline_index: None,
                    })
                    .await;
            });
        }
    }
}
