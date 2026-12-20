//! 音频可靠流（重写版，替代 QUIC Datagram 传音频）：
//! - 系统音频/麦克风走一条高优先级（90，仅次于控制 100）可靠有序 Bi-Stream，
//!   QUIC 重传保证不丢包、不乱序，接收端不再靠 PLC 合成顶替迟到包；
//! - 帧格式 `[u16 BE 长度][DatagramPacket 编码]`，与旧 datagram 载荷完全一致，
//!   接收端解出后走原有 datagram 通道，上层零改动；
//! - 反向半流回累计字节 ack，发送端未确认积压超上限即 reset 整流重开，
//!   丢弃陈旧音频追赶实时，杜绝可靠流把数秒旧声音排队播完；
//! - 路由代次（直连升级/回退）变化同样 reset 重开新路径。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::endpoint::VarInt;
use nndesk_application::AppError;
use nndesk_protocol::DatagramPacket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    multiplexer_sidecar::{DatagramItem, MediaRoute},
    quic_adapter::{QuicRecvStream, QuicSendStream},
};

/// 入站 Bi-Stream 路由标签：音频可靠流。
pub(crate) const STREAM_TAG_AUDIO: u8 = 0x05;
/// 音频流优先级：仅次于控制流（100），高于视频关键帧（50）。
pub(crate) const AUDIO_STREAM_PRIORITY: i32 = 90;
/// 单帧上限（Opus 10ms 256kbps 约 340B，留足余量防畸形帧撑爆缓冲）。
const MAX_AUDIO_FRAME_BYTES: usize = 4096;
/// 未确认积压上限：256kbps 约 1 秒音频量。超限说明链路已堵死，
/// reset 丢陈旧重开比排队播旧声音好。
const MAX_UNACKED_BYTES: u64 = 32 * 1024;
/// 单帧写入超时兜底（流控堵死时不无限挂住发送泵）。
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// 打开音频流超时兜底。
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
/// 接收端每收满该帧数回一次累计 ack。
const ACK_EVERY_FRAMES: u64 = 16;
const AUDIO_RESET_CODE: u32 = 0x1005;

/// 是否走音频可靠流的包（系统音频 + 麦克风）。
pub(crate) fn is_audio_packet(packet: &DatagramPacket) -> bool {
    matches!(
        packet,
        DatagramPacket::OpusAudio { .. } | DatagramPacket::MicAudio { .. }
    )
}

/// 编码一帧：`[u16 BE 长度][载荷]`。
fn encode_frame(payload: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

/// 发送端状态：一条懒打开的音频流 + ack 积压账本。
pub(crate) struct AudioStreamSender {
    stream: Option<(u64, QuicSendStream)>,
    written: u64,
    /// 每条流独占的 ack 账本：重开时换新 Arc，旧流迟到 ack 写不进新账本。
    acked: Arc<AtomicU64>,
    ack_task: Option<tokio::task::JoinHandle<()>>,
    frame_buf: Vec<u8>,
}

impl AudioStreamSender {
    pub(crate) fn new() -> Self {
        Self {
            stream: None,
            written: 0,
            acked: Arc::new(AtomicU64::new(0)),
            ack_task: None,
            frame_buf: Vec::with_capacity(MAX_AUDIO_FRAME_BYTES),
        }
    }

    fn reset_stream(&mut self, reason: &str) {
        if let Some((_, mut send)) = self.stream.take() {
            let _ = send.reset(VarInt::from_u32(AUDIO_RESET_CODE));
            debug!(reason, "音频可靠流已重置重开（丢陈旧追赶实时）");
        }
        self.written = 0;
        // 换新账本并取消旧 ack 任务：旧流迟到 ack 不得污染新流积压判断。
        self.acked = Arc::new(AtomicU64::new(0));
        if let Some(task) = self.ack_task.take() {
            task.abort();
        }
    }

    /// 发送一包已编码音频。失败返回 Err 由发送泵计数跳过，下一包自动重开流。
    pub(crate) async fn send(
        &mut self,
        route: &MediaRoute,
        encoded: &[u8],
    ) -> Result<(), AppError> {
        if encoded.len() > MAX_AUDIO_FRAME_BYTES {
            return Err(AppError::Transport(format!(
                "音频帧 {} 字节超过可靠流上限",
                encoded.len()
            )));
        }
        let (epoch, conn) = route.snapshot();
        let stale_epoch = self.stream.as_ref().is_some_and(|(e, _)| *e != epoch);
        if stale_epoch {
            self.reset_stream("路由代次变化");
        }
        let unacked = self
            .written
            .saturating_sub(self.acked.load(Ordering::Relaxed));
        if self.stream.is_some() && unacked > MAX_UNACKED_BYTES {
            self.reset_stream("未确认积压超限");
        }
        if self.stream.is_none() {
            let (mut send, mut recv) = tokio::time::timeout(OPEN_TIMEOUT, conn.open_bi())
                .await
                .map_err(|_| AppError::Transport("打开音频可靠流超时".to_owned()))?
                .map_err(|err| AppError::Transport(format!("打开音频可靠流失败：{err}")))?;
            let _ = send.set_priority(AUDIO_STREAM_PRIORITY);
            tokio::time::timeout(WRITE_TIMEOUT, send.write_all(&[STREAM_TAG_AUDIO]))
                .await
                .map_err(|_| AppError::Transport("写入音频流标签超时".to_owned()))?
                .map_err(|err| AppError::Transport(format!("写入音频流标签失败：{err}")))?;
            // ack 读取任务：反向半流回累计已收字节（u64 BE）。每条流新建账本，
            // 任务句柄留存以便 reset 时取消，杜绝跨代次 ack 竞态。
            self.acked = Arc::new(AtomicU64::new(0));
            let acked = Arc::clone(&self.acked);
            self.ack_task = Some(tokio::spawn(async move {
                let mut buf = [0u8; 8];
                while recv.read_exact(&mut buf).await.is_ok() {
                    acked.store(u64::from_be_bytes(buf), Ordering::Relaxed);
                }
            }));
            self.stream = Some((epoch, send));
            self.written = 0;
        }
        encode_frame(encoded, &mut self.frame_buf);
        let frame_len = self.frame_buf.len() as u64;
        let (_, send) = self.stream.as_mut().expect("音频流刚打开");
        let result = tokio::time::timeout(WRITE_TIMEOUT, send.write_all(&self.frame_buf)).await;
        match result {
            Ok(Ok(())) => {
                self.written += frame_len;
                Ok(())
            }
            Ok(Err(err)) => {
                self.reset_stream("写入失败");
                Err(AppError::Transport(format!("音频可靠流写入失败：{err}")))
            }
            Err(_) => {
                self.reset_stream("写入超时");
                Err(AppError::Transport("音频可靠流写入超时".to_owned()))
            }
        }
    }
}

/// 接收端读泵：解帧后投递原有 datagram 通道，定期回累计 ack。
/// 流被对端 reset（丢陈旧）时静默结束，等新流进来。
pub(crate) async fn run_audio_stream_reader(
    mut send: QuicSendStream,
    mut recv: QuicRecvStream,
    tx: mpsc::Sender<DatagramItem>,
    shutdown: CancellationToken,
) {
    let mut received_bytes: u64 = 0;
    let mut frames_since_ack: u64 = 0;
    // 本流首帧（系统音频/麦克风各一）打 stream_restart，同步给接收缓冲做干净重置，
    // 序号断层不再被当大缺口 PLC 硬补。
    let mut seen_system_audio = false;
    let mut seen_mic_audio = false;
    let mut len_buf = [0u8; 2];
    let mut payload = vec![0u8; MAX_AUDIO_FRAME_BYTES];
    loop {
        let read_len = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = recv.read_exact(&mut len_buf) => res,
        };
        if read_len.is_err() {
            break;
        }
        let len = usize::from(u16::from_be_bytes(len_buf));
        if len == 0 || len > MAX_AUDIO_FRAME_BYTES {
            warn!(len, "音频可靠流帧长非法，关闭该流");
            let _ = send.reset(VarInt::from_u32(AUDIO_RESET_CODE));
            break;
        }
        let read_payload = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = recv.read_exact(&mut payload[..len]) => res,
        };
        if read_payload.is_err() {
            break;
        }
        received_bytes += (2 + len) as u64;
        frames_since_ack += 1;
        if frames_since_ack >= ACK_EVERY_FRAMES {
            frames_since_ack = 0;
            if send.write_all(&received_bytes.to_be_bytes()).await.is_err() {
                break;
            }
        }
        let item = DatagramPacket::decode(&payload[..len])
            .map(|mut packet| {
                match &mut packet {
                    DatagramPacket::OpusAudio { stream_restart, .. } if !seen_system_audio => {
                        seen_system_audio = true;
                        *stream_restart = true;
                    }
                    DatagramPacket::MicAudio { stream_restart, .. } if !seen_mic_audio => {
                        seen_mic_audio = true;
                        *stream_restart = true;
                    }
                    _ => {}
                }
                Some(packet)
            })
            .map_err(AppError::from);
        if tx.send(item).await.is_err() {
            break;
        }
    }
    debug!("音频可靠流读泵结束");
}

#[cfg(test)]
#[path = "../tests/unit/audio_stream.rs"]
mod tests;
