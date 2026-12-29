//! 虚拟显示器三阶段短锁与零幽灵泄漏回归测试（Issue #76）。
//!
//! @author kongweiguang

#[allow(dead_code)]
#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier, HostSessionConfig,
    HostSessionOrchestrator, ReliableInputEvent, ShutdownDeadline,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::{AccessPolicy, DeviceOs, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{KeyState, MouseButton};

use crate::reconnect_harness::{
    NoopInjector, connect_pair_with_host_transport, endpoint_id, physical_display,
};
use crate::support::MemoryPeerTransport;

/// 可控闸门：在硬件 `attach` 阻塞期间允许测试线程确定性验证并发读/输入与会话退出回收。
#[derive(Default)]
struct Gate {
    state: Mutex<(bool, bool)>, // (entered, release)
    cv: Condvar,
}

impl Gate {
    /// 标记已进入阻塞硬件调用并等待外部放行（带安全超时防止回归卡死）。
    fn enter_and_wait(&self) {
        let mut guard = self.state.lock().expect("gate lock");
        guard.0 = true;
        self.cv.notify_all();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !guard.1 {
            let remain = deadline.saturating_duration_since(Instant::now());
            assert!(!remain.is_zero(), "等待虚拟屏测试闸门放行超时");
            let (next, _) = self.cv.wait_timeout(guard, remain).expect("gate wait");
            guard = next;
        }
    }

    /// 阻塞直到目标线程进入硬件 `attach`。
    fn wait_entered(&self) {
        let mut guard = self.state.lock().expect("gate lock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !guard.0 {
            let remain = deadline.saturating_duration_since(Instant::now());
            assert!(!remain.is_zero(), "等待进入虚拟屏 attach 超时");
            let (next, _) = self.cv.wait_timeout(guard, remain).expect("gate wait");
            guard = next;
        }
    }

    /// 放行正在阻塞的硬件 `attach`。
    fn release(&self) {
        let mut guard = self.state.lock().expect("gate lock");
        guard.1 = true;
        self.cv.notify_all();
    }
}

/// 屏障型模拟虚拟显示器端口：记录 `attach` / `detach` 次数及最后一次回收的令牌。
struct BarrierVirtualDisplayPort {
    gate: Arc<Gate>,
    attach_calls: AtomicUsize,
    detach_calls: AtomicUsize,
    last_detached_token: Mutex<Option<String>>,
}

impl BarrierVirtualDisplayPort {
    fn new(gate: Arc<Gate>) -> Arc<Self> {
        Arc::new(Self {
            gate,
            attach_calls: AtomicUsize::new(0),
            detach_calls: AtomicUsize::new(0),
            last_detached_token: Mutex::new(None),
        })
    }
}

impl VirtualDisplayPort for BarrierVirtualDisplayPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let seq = self.attach_calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.gate.enter_and_wait();
        Ok(VirtualDisplayHandle::with_slot_mode(
            100 + seq as u16,
            spec.slot,
            spec.mode,
            format!(r"slot={};device=\\.\DISPLAY{seq}", spec.slot),
        ))
    }

    fn detach_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.detach_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_detached_token.lock().expect("token lock") = Some(handle.token.clone());
        Ok(())
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 构造注入 `BarrierVirtualDisplayPort` 的被控端编排器。
fn build_host(vdd: Arc<BarrierVirtualDisplayPort>) -> Arc<HostSessionOrchestrator> {
    let mut caps = CodecCapabilities::baseline();
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2400;
    caps.max_fps = 144;
    Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "barrier-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(vdd),
        )
        .expect("build host")
        .with_interactive_desktop(|| true),
    )
}

/// 验证 Phase 2 驱动 `attach` 阻塞期间，`displays()`、`active_sessions()` 与 `InputReliable` 均不被阻塞。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_blocking_does_not_block_state_reads_or_input_injection() {
    let gate = Arc::new(Gate::default());
    let port = BarrierVirtualDisplayPort::new(Arc::clone(&gate));
    let host = build_host(port);
    let pin = host
        .rotate_temporary_pin([2, 4, 6, 8, 1, 3, 5, 7], Utc::now(), 600, false)
        .expect("rotate pin")
        .code()
        .to_owned();
    let (viewer_tx, host_rx) =
        MemoryPeerTransport::pair(endpoint_id("vdd_nb_viewer"), endpoint_id("vdd_nb_host"));
    let (_, rec) = connect_pair_with_host_transport(
        &host,
        endpoint_id("vdd_nb_viewer"),
        endpoint_id("vdd_nb_host"),
        Box::new(viewer_tx),
        Box::new(host_rx),
        &pin,
        CodecCapabilities::baseline(),
    )
    .await;
    let sid = rec.expect("establish session").session_id;

    let host_for_attach = Arc::clone(&host);
    let attach_task = std::thread::spawn(move || {
        host_for_attach.handle_virtual_display_control(
            sid,
            &ControlMessage::AttachVirtualDisplay {
                slot: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::SuperScreenExclusive,
            },
        )
    });

    gate.wait_entered();

    // 在 attach 仍阻塞于 Phase 2 时，状态查询与可靠输入必须立即可用。
    assert!(!host.displays().is_empty());
    assert_eq!(host.active_sessions().len(), 1);
    let mut injector = NoopInjector;
    host.handle_control_message(
        sid,
        &ControlMessage::InputReliable(ReliableInputEvent::MouseButton {
            button: MouseButton::Left,
            state: KeyState::Pressed,
            display_id: 0,
            pos: None,
        }),
        &mut injector,
    )
    .expect("InputReliable 不得被阻塞的虚拟屏驱动操作卡住");

    gate.release();
    attach_task
        .join()
        .expect("join attach")
        .expect("attach succeeds");
}

/// 验证 Phase 2 `attach` 阻塞期间若会话被移除（如 `shutdown_all`），迟到返回的新屏句柄会被自动回收（零幽灵泄漏）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_attach_after_session_removed_detaches_ghost_display() {
    let gate = Arc::new(Gate::default());
    let port = BarrierVirtualDisplayPort::new(Arc::clone(&gate));
    let host = build_host(Arc::clone(&port));
    let pin = host
        .rotate_temporary_pin([9, 7, 5, 3, 1, 2, 4, 6], Utc::now(), 600, false)
        .expect("rotate pin")
        .code()
        .to_owned();
    let (viewer_tx, host_rx) = MemoryPeerTransport::pair(
        endpoint_id("vdd_ghost_viewer"),
        endpoint_id("vdd_ghost_host"),
    );
    let (_, rec) = connect_pair_with_host_transport(
        &host,
        endpoint_id("vdd_ghost_viewer"),
        endpoint_id("vdd_ghost_host"),
        Box::new(viewer_tx),
        Box::new(host_rx),
        &pin,
        CodecCapabilities::baseline(),
    )
    .await;
    let sid = rec.expect("establish session").session_id;

    let host_for_attach = Arc::clone(&host);
    let attach_task = std::thread::spawn(move || {
        host_for_attach.handle_virtual_display_control(
            sid,
            &ControlMessage::AttachVirtualDisplay {
                slot: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                mode: VirtualDisplayMode::SuperScreenExclusive,
            },
        )
    });

    gate.wait_entered();

    // 在 Phase 2 期间发起 shutdown_all 摘除活跃会话（不占用 virtual_display_op_lock）。
    let host_for_shutdown = Arc::clone(&host);
    let shutdown_task = tokio::spawn(async move {
        host_for_shutdown
            .shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
            .await
    });

    // 等待 active_sessions 清空，确认会话已从 state 中移除后再放行驱动 attach。
    let deadline = Instant::now() + Duration::from_secs(5);
    while !host.active_sessions().is_empty() {
        assert!(Instant::now() < deadline, "等待 shutdown_all 摘除会话超时");
        tokio::task::yield_now().await;
    }

    gate.release();

    let attach_res = attach_task.join().expect("join attach");
    assert!(
        matches!(attach_res, Err(AppError::NotFound(_))),
        "会话已移除后迟到挂载必须返回 NotFound 并回收幽灵屏，实际为 {attach_res:?}"
    );
    assert_eq!(
        port.detach_calls.load(Ordering::SeqCst),
        1,
        "迟到返回的新虚拟屏句柄必须自动调用 detach_virtual_display 回收"
    );
    assert!(
        port.last_detached_token
            .lock()
            .expect("token lock")
            .as_deref()
            .is_some_and(|t| t.contains("slot=0")),
        "被回收的令牌必须匹配刚刚新建的句柄"
    );

    shutdown_task
        .await
        .expect("join shutdown")
        .expect("shutdown succeeds");
}
