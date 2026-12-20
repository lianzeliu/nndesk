//! Session 0 监管器集成测试：UAC/锁屏跨桌面切换 Worker 存活、崩溃看门狗虚拟屏/默认麦克风恢复、
//! 以及用户环境块校验。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AudioEndpointPort,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::{AudioDeviceBrief, VirtualDisplayMode};
use nndesk_host::{Session0Supervisor, SupervisorConfig};
use nndesk_infrastructure::{
    DesktopKind, InfraError, ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend,
};
use tokio_util::sync::CancellationToken;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

#[derive(Default)]
struct CountingVddAndMic {
    vdd_restores: AtomicUsize,
    mic_restores: AtomicUsize,
}

impl VirtualDisplayPort for CountingVddAndMic {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            slot: 0,
            mode: VirtualDisplayMode::Extend,
            token: "vdd-m5".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.vdd_restores.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl AudioEndpointPort for CountingVddAndMic {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn activate_virtual_mic_as_default(
        &self,
        _preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        Ok(None)
    }

    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        self.mic_restores.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

struct MockProcess {
    pid: u32,
    session_id: u32,
    desktop: String,
    alive: Arc<AtomicBool>,
    terminates: Arc<AtomicUsize>,
}

impl ManagedWorkerProcess for MockProcess {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn session_id(&self) -> u32 {
        self.session_id
    }

    fn desktop(&self) -> &str {
        &self.desktop
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn terminate(&mut self, _deadline: Duration) -> Result<(), InfraError> {
        self.alive.store(false, Ordering::SeqCst);
        self.terminates.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct MockSessionBackend {
    snapshot: Mutex<SessionSnapshot>,
    next_pid: AtomicU32,
    worker_spawns: AtomicUsize,
    latest_worker_alive: Mutex<Option<Arc<AtomicBool>>>,
}

impl MockSessionBackend {
    fn new(initial: SessionSnapshot) -> Self {
        Self {
            snapshot: Mutex::new(initial),
            next_pid: AtomicU32::new(2000),
            worker_spawns: AtomicUsize::new(0),
            latest_worker_alive: Mutex::new(None),
        }
    }

    fn set_snapshot(&self, next: SessionSnapshot) {
        *self.snapshot.lock().unwrap_or_else(|p| p.into_inner()) = next;
    }

    fn crash_active_worker(&self) {
        if let Some(alive) = self
            .latest_worker_alive
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            alive.store(false, Ordering::SeqCst);
        }
    }
}

impl SessionSupervisorBackend for MockSessionBackend {
    fn query_session(&self) -> SessionSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError> {
        self.worker_spawns.fetch_add(1, Ordering::SeqCst);
        let alive = Arc::new(AtomicBool::new(true));
        *self
            .latest_worker_alive
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&alive));
        Ok(Box::new(MockProcess {
            pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
            session_id,
            desktop: desktop.to_owned(),
            alive,
            terminates: Arc::new(AtomicUsize::new(0)),
        }))
    }
}

/// 验证 `Session0Supervisor`：
/// 1) 弹 UAC/锁屏触发桌面切换时 `--worker` 保持常驻不断线、绝不被杀死重建；
/// 2) `--worker` 崩溃时同时回滚虚拟显示器与默认麦克风端点并重建 Worker。
#[tokio::test]
async fn supervisor_preserves_worker_across_uac_and_restores_guards_on_crash() -> TestResult {
    let guards = Arc::new(CountingVddAndMic::default());
    let backend = Arc::new(MockSessionBackend::new(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    }));
    let supervisor = Session0Supervisor::new(
        Arc::clone(&backend) as Arc<dyn SessionSupervisorBackend>,
        Arc::clone(&guards) as Arc<dyn VirtualDisplayPort>,
        SupervisorConfig {
            poll_interval: Duration::from_millis(25),
            worker_stop_timeout: Duration::from_millis(200),
            initial_restart_backoff: Duration::from_millis(20),
            max_restart_backoff: Duration::from_millis(80),
            shutdown_budget: Duration::from_secs(1),
        },
    )
    .with_audio_endpoint(Arc::clone(&guards) as Arc<dyn AudioEndpointPort>);

    let wake = supervisor.wake_handle();
    let cancel = CancellationToken::new();
    let sup_cancel = cancel.clone();
    let sup_task = tokio::spawn(async move { supervisor.run(sup_cancel).await });

    tokio::time::sleep(Duration::from_millis(80)).await;
    let spawns_before_uac = backend.worker_spawns.load(Ordering::SeqCst);
    assert!(spawns_before_uac >= 1);

    // 弹 UAC 安全桌面 -> 返回 Default：--worker 保持常驻不断线、绝不被杀死！
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::SecureWinlogon,
        session_locked: false,
    });
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(70)).await;
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    });
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(
        backend.worker_spawns.load(Ordering::SeqCst),
        spawns_before_uac
    );

    // 模拟 --worker 异常崩溃：监管器必须同步还原虚拟屏与默认麦克风。
    let vdd_before = guards.vdd_restores.load(Ordering::SeqCst);
    let mic_before = guards.mic_restores.load(Ordering::SeqCst);
    backend.crash_active_worker();
    wake.notify_one();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(guards.vdd_restores.load(Ordering::SeqCst) > vdd_before);
    assert!(guards.mic_restores.load(Ordering::SeqCst) > mic_before);

    cancel.cancel();
    sup_task.await??;
    Ok(())
}

/// 验证 Worker 依赖的用户环境块与工作目录诚实指向真实用户而非 `systemprofile`，
/// 且锁屏态查询失败（Unknown）不得被当成已解锁放行。
#[test]
fn worker_user_environment_rejects_systemprofile_and_unknown_lock_state() {
    use nndesk_infrastructure::platform::{
        win_session::{SessionLockState, parse_session_lock_state},
        win_user_process::{
            UserEnvironmentSnapshot, ensure_session_unlocked_for_launch,
            resolve_user_working_directory, validate_user_environment,
        },
    };

    let good = UserEnvironmentSnapshot::from_entries(vec![
        ("USERPROFILE".to_owned(), r"C:\Users\alice".to_owned()),
        (
            "APPDATA".to_owned(),
            r"C:\Users\alice\AppData\Roaming".to_owned(),
        ),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Users\alice\AppData\Local".to_owned(),
        ),
        (
            "TEMP".to_owned(),
            r"C:\Users\alice\AppData\Local\Temp".to_owned(),
        ),
    ]);
    assert!(validate_user_environment(&good).is_ok());
    assert_eq!(
        resolve_user_working_directory(
            None,
            std::path::Path::new(r"C:\Windows\System32\cmd.exe"),
            &good,
        )
        .expect("真实用户目录兜底工作目录"),
        std::path::PathBuf::from(r"C:\Users\alice")
    );

    let bad = UserEnvironmentSnapshot::from_entries(vec![
        (
            "USERPROFILE".to_owned(),
            r"C:\Windows\System32\config\systemprofile".to_owned(),
        ),
        (
            "APPDATA".to_owned(),
            r"C:\Windows\System32\config\systemprofile\AppData\Roaming".to_owned(),
        ),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Windows\System32\config\systemprofile\AppData\Local".to_owned(),
        ),
    ]);
    assert!(validate_user_environment(&bad).is_err());

    assert_eq!(parse_session_lock_state(0, 0), SessionLockState::Unknown);
    assert!(ensure_session_unlocked_for_launch(SessionLockState::Unknown).is_err());
    assert!(ensure_session_unlocked_for_launch(SessionLockState::Unlocked).is_ok());
}
