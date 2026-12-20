//! `#118` BLOCKER-1 回归测试：跨进程共享视口账本路径决策、首次装服务镜像交接/取消清理、
//! `active_record_count` 查询与 `MacPowerControl::with_viewport_fit_controller` 对称注入。
//!
//! 全部基于 `tempfile::tempdir()` 与纯内存 `FakeBackend`，绝不触碰宿主机真实窗口或 `%ProgramData%`。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::ports::system::MobileViewportFitParams;
use nndesk_infrastructure::{
    DisconnectOutcome, HostViewportFitController, InfraError, MacPowerControl, OwnerKind,
    WindowFitBackend, WindowRect, WindowState, resolve_shared_viewport_ledger_path_with_inputs,
};

type TestResult = Result<(), Box<dyn Error>>;

struct FakeWindowBackend {
    windows: Mutex<BTreeMap<u64, WindowState>>,
}

impl FakeWindowBackend {
    fn single(id: u64, rect: WindowRect) -> Arc<Self> {
        let mut windows = BTreeMap::new();
        windows.insert(
            id,
            WindowState {
                pid: 9001,
                rect,
                maximized: false,
                minimized: false,
            },
        );
        Arc::new(Self {
            windows: Mutex::new(windows),
        })
    }

    fn rect(&self, id: u64) -> WindowRect {
        self.windows.lock().unwrap().get(&id).unwrap().rect
    }
}

impl WindowFitBackend for FakeWindowBackend {
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(self.windows.lock().unwrap().keys().next().copied())
    }

    fn window_state(&self, id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(self.windows.lock().unwrap().get(&id).copied())
    }

    fn set_rect(&self, id: u64, rect: WindowRect) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            s.rect = rect;
        }
        Ok(())
    }

    fn restore_normal(&self, id: u64) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            (s.maximized, s.minimized) = (false, false);
        }
        Ok(())
    }

    fn set_maximized(&self, id: u64) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            s.maximized = true;
        }
        Ok(())
    }

    fn set_minimized(&self, id: u64) -> Result<(), InfraError> {
        if let Some(s) = self.windows.lock().unwrap().get_mut(&id) {
            s.minimized = true;
        }
        Ok(())
    }

    fn send_zoom_steps(&self, _id: u64, _delta: i32) -> Result<(), InfraError> {
        Ok(())
    }
}

/// 验证共享账本路径解析：生产默认用户/服务目录合流 `%ProgramData%\nnDesk\host`，不可写回退，隔离目录独立。
#[test]
fn shared_viewport_ledger_path_merges_default_roots_and_isolates_custom_dirs() -> TestResult {
    let user_def = Path::new(r"C:\Users\alice\.nndesk");
    let svc_def = Path::new(r"C:\ProgramData\nnDesk\host");
    let iso_dir = Path::new(r"C:\Temp\isolated-test");

    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(Path::new("c:/users/alice/.nndesk/")),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            true,
        )?,
        svc_def.join("viewport_ledger.json")
    );
    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(svc_def),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            true,
        )?,
        svc_def.join("viewport_ledger.json")
    );
    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(user_def),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            false,
        )?,
        user_def.join("viewport_ledger.json")
    );
    assert_eq!(
        resolve_shared_viewport_ledger_path_with_inputs(
            Some(iso_dir),
            None,
            Some(user_def),
            Some(svc_def),
            true,
            true,
        )?,
        iso_dir.join("viewport_ledger.json")
    );
    Ok(())
}

/// 用子进程独立指定可写的临时 ProgramData，复现已装服务的机器上隔离账本误写真实服务目录的问题。
#[cfg(windows)]
#[test]
fn isolated_handoff_does_not_write_to_available_service_dir() -> TestResult {
    const CHILD: &str = "NNDESK_TEST_ISOLATED_HANDOFF_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir()?;
        let service = root.path().join("nnDesk").join("host");
        fs::create_dir_all(&service)?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "isolated_handoff_does_not_write_to_available_service_dir",
            ])
            .env(CHILD, "1")
            .env("ProgramData", root.path())
            .env_remove("NNDESK_CONFIG_ROOT")
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(fs::read_dir(service)?.next().is_none());
        return Ok(());
    }

    let isolated = tempfile::tempdir()?;
    let primary = isolated.path().join("viewport_ledger.json");
    let backend = FakeWindowBackend::single(7, WindowRect::new(60, 60, 1600, 960));
    let ctrl = HostViewportFitController::with_backend_and_path(backend, primary.clone());
    ctrl.apply(MobileViewportFitParams {
        enabled: true,
        canvas_width_pt: 412,
        canvas_height_pt: 915,
        device_pixel_ratio_x100: 100,
        is_tablet: false,
        font_zoom_delta: 0,
        force_restore_all: false,
    })?;
    assert_eq!(
        ctrl.begin_service_handoff(OwnerKind::HostService, None)?,
        Some(primary)
    );
    Ok(())
}

/// 验证首次装服务时的镜像交接落盘、取消交接清理镜像、服务态无闪回接手与 `MacPowerControl` 对称注入。
#[test]
fn first_time_service_handoff_mirrors_to_shared_path_and_cleans_up_on_cancel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let user_ledger = dir.path().join("user_dir").join("viewport_ledger.json");
    let shared_dir = dir.path().join("shared_service_host");
    fs::create_dir_all(&shared_dir)?;
    let mirror_path = shared_dir.join("viewport_ledger.json");

    let orig = WindowRect::new(60, 60, 1600, 960);
    let backend = FakeWindowBackend::single(7, orig);
    let user_ctrl = HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::UserWorker,
        user_ledger,
        Duration::from_millis(20),
    )
    .with_handoff_mirror_path(mirror_path.clone());

    let params = MobileViewportFitParams {
        enabled: true,
        canvas_width_pt: 412,
        canvas_height_pt: 915,
        device_pixel_ratio_x100: 100,
        is_tablet: false,
        font_zoom_delta: 0,
        force_restore_all: false,
    };
    assert!(user_ctrl.apply(params)?.active);
    assert_eq!(user_ctrl.active_record_count(), 1);
    assert_eq!(backend.rect(7).width, 412);

    // 首次交接：原子镜像落盘至共享路径，且用户态随后断连绝不闪回。
    assert_eq!(
        user_ctrl.begin_service_handoff(OwnerKind::HostService, Some(10_000))?,
        Some(mirror_path.clone())
    );
    assert!(mirror_path.exists());
    assert_eq!(
        user_ctrl.on_session_disconnected(true, None)?,
        DisconnectOutcome::Nothing
    );
    assert_eq!(backend.rect(7).width, 412);

    // 取消交接：未接手的镜像文件同步清理，重新发起交接后由服务态接手。
    user_ctrl.cancel_service_handoff()?;
    assert!(!mirror_path.exists());
    assert_eq!(
        user_ctrl.begin_service_handoff(OwnerKind::HostService, Some(10_000))?,
        Some(mirror_path.clone())
    );

    let service_ctrl = Arc::new(HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::HostService,
        mirror_path.clone(),
        Duration::from_millis(20),
    ));
    assert_eq!(service_ctrl.startup_self_heal()?.adopted, 1);
    assert_eq!(service_ctrl.active_record_count(), 1);
    assert_eq!(backend.rect(7).width, 412);

    let mac = MacPowerControl::new().with_viewport_fit_controller(Arc::clone(&service_ctrl));
    assert_eq!(mac.viewport_fit_controller().active_record_count(), 1);
    Ok(())
}
