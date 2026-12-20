//! 二次深度审计（P0-5 / P0-6 / P0-7 / P0-8 / P0-9 / P1-3）根因加固外置回归测试。
//!
//! 全部测试基于 `tempfile::tempdir()` 与进程内确定性内存后端，绝不触碰真实宿主机剪贴板、窗口焦点或系统目录。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort, MobileViewportFitParams};
use nndesk_infrastructure::{
    ClipboardBackend, ClipboardLoopSuppressor, ClipboardReadDecision, DisconnectOutcome,
    FileAccessOperation, FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy,
    HostViewportFitController, InfraError, OwnerKind, SystemClipboardPort, VirtualFileDescriptor,
    VirtualFileDragOutcome, WindowFitBackend, WindowRect, WindowState, canonical_clipboard_digest,
    is_path_within_root, spawn_virtual_file_drag_with_runner,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 可模拟 `OleSetClipboard` 非文本占位的带序号内存剪贴板后端。
struct NonPayloadClipboardBackend {
    seq: AtomicU64,
    payload: Mutex<Option<ClipboardPayload>>,
    has_non_payload: AtomicBool,
}

impl NonPayloadClipboardBackend {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            payload: Mutex::new(None),
            has_non_payload: AtomicBool::new(false),
        }
    }

    fn simulate_ole_virtual_file_place(&self) -> u64 {
        *self.payload.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.has_non_payload.store(true, Ordering::SeqCst);
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn simulate_local_payload(&self, payload: ClipboardPayload) {
        self.has_non_payload.store(false, Ordering::SeqCst);
        *self.payload.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload);
        self.seq.fetch_add(1, Ordering::SeqCst);
    }
}

impl ClipboardBackend for NonPayloadClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(self
            .payload
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.has_non_payload.store(false, Ordering::SeqCst);
        *self.payload.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::SeqCst))
    }

    fn has_non_empty_non_payload_format(&self) -> bool {
        self.has_non_payload.load(Ordering::SeqCst)
    }
}

/// P1-3 回归：`OleSetClipboard` 挂载非文本虚拟文件不清空 32 条防回环指纹池，且 `peek_change_sequence` 零副作用。
#[tokio::test]
async fn p1_3_non_text_clipboard_preserves_ring_pool_and_peek_is_read_only() -> TestResult {
    let backend = Arc::new(NonPayloadClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let remote_a = ClipboardPayload::Text("remote-echo-a".to_owned());
    port.write(&remote_a).await?;
    let seq_after_write = port.peek_change_sequence();
    assert_eq!(port.peek_last_polled_sequence(), seq_after_write);

    // 1. 模拟 OleSetClipboard 挂载虚拟文件（无文本/图片，但非空格式存在），序号递增。
    let seq_after_ole = backend.simulate_ole_virtual_file_place();
    assert_eq!(port.peek_change_sequence(), Some(seq_after_ole));
    // 只读窥探绝不修改后台轮询游标。
    assert_eq!(port.peek_last_polled_sequence(), seq_after_write);

    // 2. 即使后台轮询直接读到 None（因 has_non_empty_non_payload_format == true），也绝不清空防回环池。
    assert_eq!(port.poll_changed().await?, None);
    assert_eq!(
        port.last_suppressed_digest()?,
        Some(canonical_clipboard_digest(&remote_a)?)
    );

    // 3. 显式 note_external_clipboard_write 推进游标且保留防回环池。
    let seq_after_ole_2 = backend.simulate_ole_virtual_file_place();
    port.note_external_clipboard_write(Some(seq_after_ole_2));
    assert_eq!(port.peek_last_polled_sequence(), Some(seq_after_ole_2));

    // 4. 若随后系统回弹原远端文本 A，仍被 32 条防回环池静默抑制。
    backend.simulate_local_payload(remote_a);
    assert_eq!(port.poll_changed().await?, None);

    // 纯逻辑层也验证：超过 1000ms 后调用 on_non_payload_format 仍保留环形池历史条目。
    let mut sup = ClipboardLoopSuppressor::default();
    let t0 = Instant::now();
    let d1 = canonical_clipboard_digest(&ClipboardPayload::Text("hist-1".to_owned()))?;
    let d2 = canonical_clipboard_digest(&ClipboardPayload::Text("hist-2".to_owned()))?;
    sup.record_remote_write(d1, t0);
    sup.record_remote_write(d2, t0 + Duration::from_millis(10));
    sup.on_non_payload_format();
    assert_eq!(sup.fingerprint_pool_len(), 2);
    assert_eq!(
        sup.evaluate_read(d1, true, t0 + Duration::from_secs(5)),
        ClipboardReadDecision::SuppressRemoteEcho
    );
    Ok(())
}

/// P0-5 回归：独立 STA 线程非阻塞拖出封装在独立线程运行、支持主线程随时取消与回调通知，非法文件列表同步拦截。
#[test]
fn p0_5_sta_drag_wrapper_runs_off_caller_thread_and_cancels_cleanly() -> TestResult {
    // 空文件列表必须在起线程前同步报错。
    let empty_err = spawn_virtual_file_drag_with_runner(
        Vec::new(),
        |_, _| Ok(VirtualFileDragOutcome::DroppedCopy),
        None,
    );
    assert!(empty_err.is_err());

    let caller_tid = thread::current().id();
    let worker_tid_slot: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
    let callback_called = Arc::new(AtomicBool::new(false));
    let worker_tid_clone = Arc::clone(&worker_tid_slot);
    let callback_clone = Arc::clone(&callback_called);

    let desc = VirtualFileDescriptor::new("report.pdf", 4096)?;
    let handle = spawn_virtual_file_drag_with_runner(
        vec![desc],
        move |_files, cancel_flag| {
            *worker_tid_clone.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(thread::current().id());
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cancel_flag.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if cancel_flag.load(Ordering::SeqCst) {
                Ok(VirtualFileDragOutcome::Cancelled)
            } else {
                Ok(VirtualFileDragOutcome::DroppedCopy)
            }
        },
        Some(Box::new(move |res| {
            if matches!(res, Ok(VirtualFileDragOutcome::Cancelled)) {
                callback_clone.store(true, Ordering::SeqCst);
            }
        })),
    )?;

    handle.cancel();
    assert_eq!(handle.wait_outcome()?, VirtualFileDragOutcome::Cancelled);
    assert!(callback_called.load(Ordering::SeqCst));
    assert_ne!(
        worker_tid_slot
            .lock()
            .unwrap()
            .ok_or("后台线程未记录线程 ID")?,
        caller_tid
    );
    Ok(())
}

/// P0-6 回归：文件访问边界严格拦截 NNDesk 密钥库、`..` 穿越、符号链接逃逸与 SYSTEM 服务越权，同时放行合法剪贴板 Offer。
#[test]
fn p0_6_file_access_guard_blocks_vault_traversal_and_enforces_system_and_offer_rules() -> TestResult
{
    let root = tempfile::tempdir()?;
    let (config_dir, config_sibling, sys_dir, alice_dir, bob_dir) = (
        root.path().join("nndesk_cfg"),
        root.path().join("nndesk_cfg_backup"),
        root.path().join("fake_windows"),
        root.path().join("users/alice"),
        root.path().join("users/bob"),
    );
    for d in [&config_dir, &config_sibling, &sys_dir, &alice_dir, &bob_dir] {
        fs::create_dir_all(d)?;
    }
    let (vault_file, sibling_file, sys_file, alice_doc, bob_secret) = (
        config_dir.join("vault.toml"),
        config_sibling.join("notes.txt"),
        sys_dir.join("sam.dat"),
        alice_dir.join("doc.txt"),
        bob_dir.join("private.txt"),
    );
    for f in [
        &vault_file,
        &sibling_file,
        &sys_file,
        &alice_doc,
        &bob_secret,
    ] {
        fs::write(f, b"fixture")?;
    }

    // 组件边界检查：兄弟目录前缀相似绝不误判为子目录。
    assert!(is_path_within_root(&vault_file, &config_dir));
    assert!(!is_path_within_root(&sibling_file, &config_dir));

    let owner_guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: vec![config_dir.clone(), sys_dir.clone()],
        allowed_roots: None,
        session_trust: FileSessionTrust::TrustedOwner,
        allow_assist_file_transfer: false,
    });
    let (read, write, list) = (
        FileAccessOperation::ReadDownload,
        FileAccessOperation::WriteUpload,
        FileAccessOperation::ListDir,
    );
    for blocked in [
        &vault_file,
        &sys_file,
        &alice_dir.join("..").join("alice").join("doc.txt"),
    ] {
        assert!(owner_guard.authorize(blocked, read).is_err());
    }
    assert!(
        owner_guard
            .authorize(&config_dir.join("new_evil.key"), write)
            .is_err()
    );
    assert!(owner_guard.authorize(&sibling_file, read).is_ok());
    assert!(
        owner_guard
            .authorize(&alice_dir.join("sub").join("upload.bin"), write)
            .is_ok()
    );

    let assist_guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: vec![config_dir.clone(), sys_dir.clone()],
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: false,
    });
    assert!(assist_guard.authorize(&alice_doc, read).is_err());
    assert!(assist_guard.authorize(&alice_dir, list).is_err());
    assert_eq!(
        assist_guard
            .replace_clipboard_offered_files(&[vault_file.clone(), alice_doc.clone()])
            .len(),
        1
    );
    assert!(assist_guard.authorize(&alice_doc, read).is_ok());
    assert!(assist_guard.authorize(&alice_doc, write).is_err());
    assert!(assist_guard.authorize(&vault_file, read).is_err());

    let system_guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: vec![config_dir.clone(), sys_dir.clone()],
        allowed_roots: Some(vec![alice_dir.clone()]),
        session_trust: FileSessionTrust::TrustedOwner,
        allow_assist_file_transfer: true,
    });
    assert!(system_guard.authorize(&alice_doc, read).is_ok());
    assert!(system_guard.authorize(&bob_secret, read).is_err());
    assert!(
        system_guard
            .authorize(&bob_dir.join("drop.exe"), write)
            .is_err()
    );
    system_guard.replace_clipboard_offered_files(std::slice::from_ref(&bob_secret));
    assert!(system_guard.authorize(&bob_secret, read).is_ok());

    // 4. 符号链接越界测试（在支持创建符号链接的环境中严格断言指向 vault 的软链被拦截）。
    let link_path = alice_dir.join("innocent_link.txt");
    #[cfg(unix)]
    let link_created = std::os::unix::fs::symlink(&vault_file, &link_path).is_ok();
    #[cfg(windows)]
    let link_created = std::os::windows::fs::symlink_file(&vault_file, &link_path).is_ok();
    if link_created {
        assert!(owner_guard.authorize(&link_path, read).is_err());
        assert!(owner_guard.authorize(&link_path, write).is_err());
    }
    Ok(())
}

/// 纯内存窗口后端，用于验证 `HostViewportFitController` 后台定时器、断网宽限、服务交接与冷启动自愈。
struct FakeFitBackend {
    foreground: Mutex<Option<u64>>,
    windows: Mutex<BTreeMap<u64, WindowState>>,
}

impl FakeFitBackend {
    fn with_window(id: u64, rect: WindowRect) -> Arc<Self> {
        let mut windows = BTreeMap::new();
        windows.insert(
            id,
            WindowState {
                pid: 4242,
                rect,
                maximized: false,
                minimized: false,
            },
        );
        Arc::new(Self {
            foreground: Mutex::new(Some(id)),
            windows: Mutex::new(windows),
        })
    }

    fn rect(&self, id: u64) -> WindowRect {
        self.windows.lock().unwrap().get(&id).unwrap().rect
    }
}

impl WindowFitBackend for FakeFitBackend {
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(*self.foreground.lock().unwrap())
    }

    fn window_state(&self, window_id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(self.windows.lock().unwrap().get(&window_id).copied())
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
    fn send_zoom_steps(&self, _: u64, _: i32) -> Result<(), InfraError> {
        Ok(())
    }
}

fn sample_fit_params(enabled: bool) -> MobileViewportFitParams {
    MobileViewportFitParams {
        enabled,
        canvas_width_pt: 430,
        canvas_height_pt: 932,
        device_pixel_ratio_x100: 100,
        is_tablet: false,
        font_zoom_delta: 0,
        force_restore_all: false,
    }
}

/// P0-7 / P0-8 / P0-9 回归：验证后台轮询驱动断网宽限到期自动还原、重连取消宽限、主动退出即还原、
/// `HostServiceTakeover` 无闪回交接以及硬崩溃冷启动 `startup_self_heal` 自愈还原。
#[test]
fn p0_7_8_9_viewport_controller_grace_poller_handoff_and_startup_self_heal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ledger_path = dir.path().join("viewport_ledger.json");
    let orig = WindowRect::new(100, 80, 1440, 900);
    let backend = FakeFitBackend::with_window(1, orig);

    // 1. 适配窗口 -> 非主动断网进 80ms 宽限期 -> 后台轮询线程到期自动还原至原矩形。
    let ctrl = HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::UserWorker,
        ledger_path.clone(),
        Duration::from_millis(20),
    );
    let fit_ack = ctrl.apply(sample_fit_params(true))?;
    assert!(fit_ack.active);
    assert_eq!(backend.rect(1).width, 430);

    let disc = ctrl.on_session_disconnected(false, Some(80))?;
    assert!(matches!(disc, DisconnectOutcome::Scheduled { .. }));
    assert_eq!(backend.rect(1).width, 430);

    let wait_until = Instant::now() + Duration::from_secs(2);
    while backend.rect(1) != orig && Instant::now() < wait_until {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(backend.rect(1), orig);
    assert!(ctrl.apply(sample_fit_params(true))?.active);
    assert!(matches!(
        ctrl.on_session_disconnected(false, Some(500))?,
        DisconnectOutcome::Scheduled { .. }
    ));
    ctrl.on_session_reconnected()?;
    thread::sleep(Duration::from_millis(80));
    assert_eq!(backend.rect(1).width, 430);
    assert!(matches!(
        ctrl.on_session_disconnected(true, None)?,
        DisconnectOutcome::RestoredNow(_)
    ));
    assert_eq!(backend.rect(1), orig);

    // 3. P0-8 服务态交接：用户态 begin_service_handoff 后断连不闪回，服务态启动无闪回接手。
    assert!(ctrl.apply(sample_fit_params(true))?.active);
    assert_eq!(ctrl.active_record_count(), 1);
    assert_eq!(
        ctrl.begin_service_handoff(OwnerKind::HostService, Some(10_000))?,
        Some(ledger_path.clone())
    );
    assert_eq!(
        ctrl.on_session_disconnected(true, None)?,
        DisconnectOutcome::Nothing
    );
    assert_eq!(backend.rect(1).width, 430);

    let service_ctrl = HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::HostService,
        ledger_path.clone(),
        Duration::from_millis(20),
    );
    assert_eq!(service_ctrl.startup_self_heal()?.adopted, 1);
    assert_eq!(backend.rect(1).width, 430);
    drop(ctrl);

    // 4. P0-9 硬崩溃冷启动自愈：直接丢弃控制器（无交接标记残留），新实例冷启动自动还原。
    drop(service_ctrl);
    assert!(ledger_path.exists());
    let reboot_ctrl = HostViewportFitController::with_backend_and_options(
        backend.clone(),
        OwnerKind::UserWorker,
        ledger_path.clone(),
        Duration::from_millis(20),
    );
    assert_eq!(reboot_ctrl.startup_self_heal()?.adopted, 0);
    assert_eq!(backend.rect(1), orig);
    assert!(!ledger_path.exists());
    Ok(())
}

/// 回归锁死：`HostFileAccessGuard` 语法前置拦截 UNC、DeviceNS、非磁盘 Verbatim、驱动器相对路径与 NTFS ADS，
/// 且支持运行期动态切换 `allow_assist_file_transfer`。
#[test]
fn file_guard_blocks_unc_and_ads_paths() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ok_file = tmp.path().join("ok.txt");
    std::fs::write(&ok_file, b"ok").expect("write ok");

    let toggle = Arc::new(AtomicBool::new(false));
    let guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: vec![tmp.path().join("vault.toml")],
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: true,
    })
    .with_dynamic_assist_toggle(Arc::clone(&toggle));

    assert!(
        guard
            .authorize(&ok_file, FileAccessOperation::ReadDownload)
            .is_err()
    );
    toggle.store(true, Ordering::Release);
    assert!(
        guard
            .authorize(&ok_file, FileAccessOperation::ReadDownload)
            .is_ok()
    );

    #[cfg(windows)]
    {
        use std::path::Path;
        for blocked in [
            r"\\192.0.2.99\share\secret.txt",
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\Windows\win.ini",
            r"C:relative.txt",
        ] {
            assert!(
                guard
                    .authorize(Path::new(blocked), FileAccessOperation::ReadDownload)
                    .is_err(),
                "must reject dangerous Windows path: {blocked}"
            );
        }
        let ads_path = format!("{}:evil", tmp.path().join("vault.toml").display());
        assert!(
            guard
                .authorize(Path::new(&ads_path), FileAccessOperation::WriteUpload)
                .is_err(),
            "must reject NTFS ADS bypass"
        );
    }
}
