//! Windows Session 0 交互式 Worker 进程监管器：
//! - 监控控制台会话切换、UAC/锁屏安全桌面（`DesktopKind::SecureWinlogon`）与崩溃看门狗；
//! - Worker 异常退出或会话切换时自动执行**虚拟显示器拓扑还原 + 系统默认麦克风兜底还原**。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AudioEndpointPort, ShutdownDeadline, ports::media::VirtualDisplayPort,
};
use nndesk_infrastructure::{
    ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend, WINDOWS_DEFAULT_DESKTOP,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Session 0 监管器调优参数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SupervisorConfig {
    pub poll_interval: Duration,
    pub worker_stop_timeout: Duration,
    pub initial_restart_backoff: Duration,
    pub max_restart_backoff: Duration,
    pub shutdown_budget: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(500),
            worker_stop_timeout: Duration::from_secs(3),
            initial_restart_backoff: Duration::from_millis(250),
            max_restart_backoff: Duration::from_secs(5),
            shutdown_budget: Duration::from_secs(5),
        }
    }
}

/// Session 0 监管器运行指标快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SupervisorMetricsSnapshot {
    pub worker_spawns: u64,
    pub crash_restarts: u64,
    pub session_switches: u64,
    pub secure_desktop_transitions: u64,
    pub virtual_display_restores: u64,
    pub audio_endpoint_restores: u64,
}

#[derive(Default)]
struct SupervisorMetrics {
    worker_spawns: AtomicU64,
    crash_restarts: AtomicU64,
    session_switches: AtomicU64,
    secure_desktop_transitions: AtomicU64,
    virtual_display_restores: AtomicU64,
    audio_endpoint_restores: AtomicU64,
}

impl SupervisorMetrics {
    fn snapshot(&self) -> SupervisorMetricsSnapshot {
        SupervisorMetricsSnapshot {
            worker_spawns: self.worker_spawns.load(Ordering::Relaxed),
            crash_restarts: self.crash_restarts.load(Ordering::Relaxed),
            session_switches: self.session_switches.load(Ordering::Relaxed),
            secure_desktop_transitions: self.secure_desktop_transitions.load(Ordering::Relaxed),
            virtual_display_restores: self.virtual_display_restores.load(Ordering::Relaxed),
            audio_endpoint_restores: self.audio_endpoint_restores.load(Ordering::Relaxed),
        }
    }
}

/// Session 0 守护监管器，跨用户会话托管交互式 `--worker` 与虚拟屏/默认麦看门狗回滚。
pub struct Session0Supervisor {
    backend: Arc<dyn SessionSupervisorBackend>,
    virtual_display: Arc<dyn VirtualDisplayPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    config: SupervisorConfig,
    wake_notify: Arc<Notify>,
    metrics: Arc<SupervisorMetrics>,
}

impl Session0Supervisor {
    /// 构造 Session 0 监管器（可通过链式方法挂载默认麦还原）。
    pub fn new(
        backend: Arc<dyn SessionSupervisorBackend>,
        virtual_display: Arc<dyn VirtualDisplayPort>,
        config: SupervisorConfig,
    ) -> Self {
        Self {
            backend,
            virtual_display,
            audio_endpoint: None,
            config,
            wake_notify: Arc::new(Notify::new()),
            metrics: Arc::new(SupervisorMetrics::default()),
        }
    }

    /// 挂载系统默认麦克风端点还原端口（Worker 异常退出或停机时自动兜底还原用户原物理默认麦）。
    pub fn with_audio_endpoint(mut self, audio_endpoint: Arc<dyn AudioEndpointPort>) -> Self {
        self.audio_endpoint = Some(audio_endpoint);
        self
    }

    /// 返回外部事件唤醒器（供 SCM `SERVICE_CONTROL_SESSIONCHANGE` 立即触发一次对账）。
    pub fn wake_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.wake_notify)
    }

    /// 读取当前累计运行指标快照。
    pub fn metrics(&self) -> SupervisorMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// 运行监管主循环直到 `cancel` 触发；退出前严格在 `ShutdownDeadline` 内终止子进程并还原虚拟屏与默认麦克风。
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), AppError> {
        let mut active_worker: Option<Box<dyn ManagedWorkerProcess>> = None;
        let mut last_snapshot: Option<SessionSnapshot> = None;
        let mut current_backoff = self.config.initial_restart_backoff;

        loop {
            if cancel.is_cancelled() {
                break;
            }

            let snapshot = self.backend.query_session();
            let step_wait = self
                .reconcile_once(
                    &snapshot,
                    &mut last_snapshot,
                    &mut active_worker,
                    &mut current_backoff,
                )
                .await;

            let notified = self.wake_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = &mut notified => {}
                _ = tokio::time::sleep(step_wait) => {}
            }
        }

        info!("监管主循环收到停止信号，开始终止 Worker 并还原虚拟屏/麦克风");
        let deadline = ShutdownDeadline::from_timeout(self.config.shutdown_budget);
        if let Some(mut worker) = active_worker.take() {
            let stop_budget = deadline.remaining().min(self.config.worker_stop_timeout);
            if let Err(err) = worker.terminate(stop_budget) {
                warn!(pid = worker.pid(), "停止交互式 Worker 进程失败：{err}");
            }
        }
        self.restore_host_safety_guards("服务停止");
        Ok(())
    }

    async fn reconcile_once(
        &self,
        snapshot: &SessionSnapshot,
        last_snapshot: &mut Option<SessionSnapshot>,
        active_worker: &mut Option<Box<dyn ManagedWorkerProcess>>,
        current_backoff: &mut Duration,
    ) -> Duration {
        let prev_secure = last_snapshot
            .as_ref()
            .is_some_and(|prev| prev.desktop.is_secure() || prev.session_locked);
        let curr_secure = snapshot.desktop.is_secure() || snapshot.session_locked;
        if last_snapshot.is_some() && prev_secure != curr_secure {
            self.metrics
                .secure_desktop_transitions
                .fetch_add(1, Ordering::Relaxed);
            info!(
                session_id = ?snapshot.active_console_session_id,
                desktop = ?snapshot.desktop,
                locked = snapshot.session_locked,
                "检测到 Windows 安全桌面（UAC/锁屏）状态变化"
            );
        }

        let prev_session = last_snapshot
            .as_ref()
            .and_then(|prev| prev.active_console_session_id);
        *last_snapshot = Some(snapshot.clone());

        let Some(target_session_id) = snapshot.active_console_session_id else {
            if let Some(mut worker) = active_worker.take() {
                let _ = worker.terminate(self.config.worker_stop_timeout);
                self.restore_host_safety_guards("控制台会话断开");
            }
            return self.config.poll_interval;
        };

        if let Some(worker) = active_worker.as_ref()
            && worker.session_id() != target_session_id
        {
            self.metrics
                .session_switches
                .fetch_add(1, Ordering::Relaxed);
            if let Some(mut old) = active_worker.take() {
                let _ = old.terminate(self.config.worker_stop_timeout);
            }
            self.restore_host_safety_guards("控制台会话切换");
            *current_backoff = self.config.initial_restart_backoff;
        } else if prev_session.is_some() && prev_session != Some(target_session_id) {
            self.metrics
                .session_switches
                .fetch_add(1, Ordering::Relaxed);
        }

        // 同一物理控制台会话内的 `Default` ↔ `Winlogon`（锁屏/解锁/UAC）跃迁不再杀死并重启 Worker：
        // 常驻 `LocalSystem + TokenUIAccess=1` Worker 的采集线程、输入线程、剪贴板线程与防窥幕均在自身线程内
        // 动态执行 `OpenInputDesktop + SetThreadDesktop` 原地跟随，确保锁屏输入密码解锁进入桌面全程不断连。
        if let Some(worker) = active_worker.as_ref() {
            if worker.is_alive() {
                *current_backoff = self.config.initial_restart_backoff;
                return self.config.poll_interval;
            }
            warn!(
                pid = worker.pid(),
                session_id = worker.session_id(),
                "交互式 Worker 异常退出，触发虚拟屏与默认麦克风兜底还原并重建"
            );
            let _ = active_worker.take();
            self.metrics.crash_restarts.fetch_add(1, Ordering::Relaxed);
            self.restore_host_safety_guards("Worker 异常退出");
        }

        match self
            .backend
            .spawn_worker(target_session_id, WINDOWS_DEFAULT_DESKTOP)
        {
            Ok(spawned) => {
                self.metrics.worker_spawns.fetch_add(1, Ordering::Relaxed);
                *active_worker = Some(spawned);
                *current_backoff = self.config.initial_restart_backoff;
                self.config.poll_interval
            }
            Err(err) => {
                warn!(
                    session_id = target_session_id,
                    backoff_ms = current_backoff.as_millis(),
                    "派生交互式 Worker 失败，将按指数退避重试：{err}"
                );
                let wait = *current_backoff;
                let doubled = current_backoff
                    .checked_mul(2)
                    .unwrap_or(self.config.max_restart_backoff);
                *current_backoff = doubled.min(self.config.max_restart_backoff);
                wait
            }
        }
    }

    /// 幂等还原虚拟显示器物理拓扑与系统默认麦克风端点。
    fn restore_host_safety_guards(&self, reason: &'static str) {
        self.metrics
            .virtual_display_restores
            .fetch_add(1, Ordering::Relaxed);
        if let Err(err) = self.virtual_display.restore_all() {
            warn!(reason, "执行虚拟显示器物理拓扑还原失败：{err}");
        }
        if let Some(ref audio_ep) = self.audio_endpoint {
            self.metrics
                .audio_endpoint_restores
                .fetch_add(1, Ordering::Relaxed);
            if let Err(err) = audio_ep.restore_original_default_mic() {
                warn!(reason, "兜底还原系统原默认麦克风失败：{err}");
            }
        }
    }
}
