//! 无头被控端扩展指令后台操作（`MobileViewportFitRequest`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{ControlMessage, ports::system::HostPowerControlPort};
use nndesk_protocol::MobileViewportFitParams;
use nndesk_transport::IrohPeerTransport;
use tokio_util::sync::CancellationToken;

use crate::host_ext_handlers::WebRtcSessionSlot;

const EXT_OS_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 异步执行 `MobileViewportFitRequest`（接入 Write-Ahead 窗口账本）并经 P2P 优先控制通道回发 `MobileViewportFitAck`。
pub(crate) fn spawn_mobile_viewport_fit_op(
    peer: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    system_control: Arc<dyn HostPowerControlPort>,
    viewport_fit_touched: Arc<AtomicBool>,
    params: MobileViewportFitParams,
    cancel: CancellationToken,
) {
    if params.enabled || params.font_zoom_delta != 0 {
        viewport_fit_touched.store(true, Ordering::SeqCst);
    }
    tokio::spawn(async move {
        let task =
            tokio::task::spawn_blocking(move || system_control.apply_mobile_viewport_fit(params));
        let ack = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(EXT_OS_OP_TIMEOUT, task) => match res {
                Ok(Ok(Ok(outcome))) => outcome.into_ack_message(),
                Ok(Ok(Err(err))) => ControlMessage::MobileViewportFitAck {
                    active: false,
                    user_overridden: false,
                    detail: Some(err.to_string()),
                },
                Ok(Err(err)) => ControlMessage::MobileViewportFitAck {
                    active: false,
                    user_overridden: false,
                    detail: Some(format!("窗口视口自适应任务异常：{err}")),
                },
                Err(_) => ControlMessage::MobileViewportFitAck {
                    active: false,
                    user_overridden: false,
                    detail: Some("调整被控端活动窗口视口超时".to_owned()),
                },
            }
        };
        let _ = webrtc_slot.send_control_prefer_p2p(&peer, &ack).await;
    });
}
