//! 回归测试：验证 `SuspendCaptureLease` 调用方超时放弃等待后，媒体线程能经零缓冲交汇通道
//! 检测到接收端断开并立即自动恢复采集租约、武装 IDR，绝不静默永久挂起。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig, PixelFormat,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{HostMediaConfig, HostMediaRunner};

/// 构造最小合法 BGRA 帧，驱动 `HostMediaRunner` 正常完成编码循环。
fn sample_frame() -> CapturedFrame {
    CapturedFrame {
        display_id: 0,
        width: 4,
        height: 4,
        stride: 16,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1_000,
        dirty_rects: Vec::new(),
        data: vec![0x7fu8; 4 * 4 * 4],
        cursor: None,
    }
}

/// 使用栅栏阻塞 `suspend_capture_lease` 直至调用方确认超时，从而确定性复现超时交错窗口。
struct BarrierSuspendCapturer {
    suspend_entered: Mutex<Option<mpsc::SyncSender<()>>>,
    allow_suspend_return: Mutex<Option<mpsc::Receiver<()>>>,
    post_resume_frame_tx: Mutex<Option<mpsc::SyncSender<()>>>,
    suspended: Arc<AtomicBool>,
    resume_count: Arc<AtomicUsize>,
    next_ts: u64,
}

impl ScreenCapturer for BarrierSuspendCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        assert!(
            !self.suspended.load(Ordering::Acquire),
            "媒体线程不得在租约仍标记为已暂停时继续采集"
        );
        if self.resume_count.load(Ordering::Acquire) > 0
            && let Some(tx) = self
                .post_resume_frame_tx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
        {
            let _ = tx.send(());
        }
        self.next_ts += 16_667;
        let mut frame = sample_frame();
        frame.capture_timestamp_us = self.next_ts;
        Ok(CaptureOutcome::Frame(frame))
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("DXGI")
    }

    fn suspend_capture_lease(&mut self) -> Result<(), AppError> {
        self.suspended.store(true, Ordering::Release);
        if let Some(tx) = self
            .suspend_entered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        if let Some(rx) = self
            .allow_suspend_return
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
        Ok(())
    }

    fn resume_capture_lease(&mut self) -> Result<(), AppError> {
        self.suspended.store(false, Ordering::Release);
        self.resume_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// 记录关键帧请求次数并输出最小 Annex-B 载荷，避免测试依赖真实硬件编码器。
struct CountingEncoder {
    keyframe_pending: bool,
    keyframe_requests: Arc<AtomicUsize>,
}

impl VideoEncoder for CountingEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.keyframe_requests.fetch_add(1, Ordering::AcqRel);
    }

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.keyframe_pending;
        self.keyframe_pending = false;
        out.clear();
        out.extend_from_slice(if is_keyframe {
            &[0, 0, 0, 1, 0x65]
        } else {
            &[0, 0, 0, 1, 0x41]
        });
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 10,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

fn default_host_config() -> HostMediaConfig {
    HostMediaConfig {
        target_fps: 30,
        capture_timeout_ms: 16,
        encoded_queue_depth: 16,
        cursor_queue_depth: 8,
        keepalive_interval: Duration::from_millis(500),
        ..HostMediaConfig::default()
    }
}

#[test]
/// 调用方在 `suspend_capture_lease` 执行期间超时并丢弃接收端后，媒体线程必须自动恢复租约并武装 IDR 继续出帧。
fn suspend_timeout_auto_resumes_capture_lease_and_arms_idr() {
    let (suspend_entered_tx, suspend_entered_rx) = mpsc::sync_channel(1);
    let (allow_return_tx, allow_return_rx) = mpsc::sync_channel(1);
    let (post_resume_frame_tx, post_resume_frame_rx) = mpsc::sync_channel(1);
    let suspended = Arc::new(AtomicBool::new(false));
    let resume_count = Arc::new(AtomicUsize::new(0));
    let keyframe_requests = Arc::new(AtomicUsize::new(0));

    let suspended_cap = Arc::clone(&suspended);
    let resume_cap = Arc::clone(&resume_count);
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        move || {
            Ok(Box::new(BarrierSuspendCapturer {
                suspend_entered: Mutex::new(Some(suspend_entered_tx)),
                allow_suspend_return: Mutex::new(Some(allow_return_rx)),
                post_resume_frame_tx: Mutex::new(Some(post_resume_frame_tx)),
                suspended: suspended_cap,
                resume_count: resume_cap,
                next_ts: 0,
            }))
        },
        Box::new(CountingEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::clone(&keyframe_requests),
        }),
        default_host_config(),
        None,
    )
    .expect("spawn runner");

    // 至少收到首帧，确保媒体线程已稳定进入主循环。
    let _first = runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("first frame");
    let keyframe_requests_before = keyframe_requests.load(Ordering::Acquire);

    let lease = runner.capture_lease_handle();
    let caller = thread::spawn(move || lease.suspend_capture_lease(Duration::from_millis(30)));
    suspend_entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("media thread entered suspend_capture_lease");
    let suspend_res = caller.join().expect("caller thread");
    assert!(
        matches!(suspend_res, Err(AppError::Timeout(_))),
        "expected timeout while barrier blocks suspend, got: {suspend_res:?}"
    );

    // 确认调用方已经超时退出并丢弃接收端后，再放行底层 suspend 返回。
    allow_return_tx.send(()).expect("release suspend barrier");

    post_resume_frame_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("media thread must auto-resume and capture frames after suspend timeout");

    assert_eq!(resume_count.load(Ordering::Acquire), 1);
    assert!(!suspended.load(Ordering::Acquire));
    assert!(
        keyframe_requests.load(Ordering::Acquire) > keyframe_requests_before,
        "auto-resume must arm IDR re-encoding"
    );
    assert!(runner.fatal_exit_receiver().borrow().is_none());

    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean shutdown");
}
