//! 无头被控端（`nndesk-host`）Wave 4 C↔H 双向虚拟文件剪贴板桥接回归测试：
//! 1. 树条目 → `VirtualFileDescriptor` 映射（目录/相对路径文件/非法穿越路径过滤）与特征位宣告；
//! 2. `WindowedBulkVirtualFileSource` 跨偏移读取、二次重读、EOF 与读阻塞期并发 `cancel` `0ms` 送达 `Cancel` 帧；
//! 3. Plane 3 `FileTransferFrame::StreamRangeRequest` 首帧路由到 `VirtualClipboardShelf` 服务并拒绝未供给越权路径；
//! 4. `collect_virtual_clipboard_tree_offer` 黑名单剔除与旧版 `DownloadRequest` 白名单双轨兼容。
//!
//! @author kongweiguang

#[path = "suites/vclip_bridge_mocks.rs"]
mod mocks;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use mocks::{DuplexBulkEnd, LoopbackShelfTransport, StallingWindowTransport};
use nndesk_application::{
    AppError, AuthMethod, ControlMessage, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_host::{
    bulk_handler::dispatch_file_transfer_with_shelf,
    host_file_security::build_headless_file_access_guard,
    host_net_diag::HOST_EXT_FEATURE_BITS,
    session_vclip_bridge::{
        VirtualClipboardCollectContext, VirtualClipboardCollectOutcome,
        WindowedBulkVirtualFileSource, build_tree_virtual_descriptors,
        collect_virtual_clipboard_tree_offer, collect_virtual_clipboard_tree_offer_since,
        collect_virtual_clipboard_tree_offer_since_with_rollback, commit_file_offer_sent,
    },
};
use nndesk_infrastructure::{
    ClipboardBackend, ClipboardOutboundGuard, FileAccessOperation, InfraError, SystemClipboardPort,
    platform::{
        clipboard_files::MemoryClipboardBackend,
        virtual_file_source::{VirtualFileChunkSource, VirtualFileError},
    },
};
use nndesk_protocol::{
    BulkFrame, FEAT_BIDIR_VIRTUAL_FILE_TREE, FileTransferFrame, PeerCapabilitiesExtInfo,
    VirtualClipboardTreeEntry,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// 验证目录树条目映射：保留目录与相对路径文件、透传修改时间、剔除路径穿越与绝对路径非法项，并验证特征位已声明。
#[test]
fn tree_entries_map_to_aligned_descriptors_and_filter_unsafe_paths() {
    assert_ne!(HOST_EXT_FEATURE_BITS & FEAT_BIDIR_VIRTUAL_FILE_TREE, 0);

    let (descs, valid) = build_tree_virtual_descriptors(vec![
        VirtualClipboardTreeEntry {
            relative_path: "project/empty_dir".to_owned(),
            remote_path: String::new(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: Some(1_730_000_111),
        },
        VirtualClipboardTreeEntry {
            relative_path: "project/src/main.rs".to_owned(),
            remote_path: "/remote/project/src/main.rs".to_owned(),
            is_dir: false,
            size_bytes: 2048,
            modified_unix_secs: Some(1_730_000_222),
        },
        VirtualClipboardTreeEntry {
            relative_path: "../escape.txt".to_owned(),
            remote_path: "/remote/escape.txt".to_owned(),
            is_dir: false,
            size_bytes: 16,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "/abs/root.txt".to_owned(),
            remote_path: "/abs/root.txt".to_owned(),
            is_dir: false,
            size_bytes: 16,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "C:/drive/secret.bin".to_owned(),
            remote_path: "C:/drive/secret.bin".to_owned(),
            is_dir: false,
            size_bytes: 16,
            modified_unix_secs: None,
        },
    ]);

    assert_eq!(descs.len(), 2);
    assert_eq!(valid.len(), 2);
    assert!(descs[0].is_directory());
    assert_eq!(descs[0].name, r"project\empty_dir");
    assert_eq!(descs[0].size, 0);
    assert_eq!(descs[0].modified_unix_secs, Some(1_730_000_111));
    assert!(!descs[1].is_directory());
    assert_eq!(descs[1].name, r"project\src\main.rs");
    assert_eq!(descs[1].size, 2048);
    assert_eq!(valid[1].remote_path, "/remote/project/src/main.rs");
}

/// 验证 `WindowedBulkVirtualFileSource` 经 `dispatch_file_transfer_with_shelf` 的顺序读取、跨偏移重定位、从 0 重读、EOF，
/// 以及 `StreamRangeRequest` 对未供给路径返回 `Reject` 拒绝。
#[test]
fn windowed_bridge_reads_across_offsets_eof_and_shelf_rejects_unoffered_paths() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let temp = tempfile::tempdir().expect("tempdir");
    let offered_file = temp.path().join("payload.bin");
    let secret_file = temp.path().join("not_offered.txt");
    let payload: Vec<u8> = (0..(150 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
    std::fs::write(&offered_file, &payload).expect("write payload");
    std::fs::write(&secret_file, b"top-secret").expect("write secret");

    let shelf = Arc::new(VirtualClipboardShelf::new());
    let snapshot = shelf.offer_paths(std::slice::from_ref(&offered_file));
    assert_eq!(snapshot.entries.len(), 1);
    let file_transfer = Arc::new(FileTransferService::new());

    let transport: Arc<dyn PeerTransport> = Arc::new(LoopbackShelfTransport {
        file_transfer: Arc::clone(&file_transfer),
        shelf: Arc::clone(&shelf),
        download_dir: temp.path().to_path_buf(),
    });
    let entries = vec![
        VirtualClipboardTreeEntry {
            relative_path: "folder".to_owned(),
            remote_path: String::new(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: None,
        },
        snapshot.entries[0].clone(),
    ];
    let source =
        WindowedBulkVirtualFileSource::for_transport(rt.handle().clone(), transport, entries);

    // 1. 目录项读取应安全返回空切片。
    assert_eq!(source.read_chunk(0, 0, 4096), Ok(Vec::new()));

    // 2. 顺序读取完整 150 KiB 并校验 EOF。
    let mut full = Vec::new();
    let mut offset = 0_u64;
    loop {
        let chunk = source.read_chunk(1, offset, 32 * 1024).expect("read chunk");
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as u64;
        full.extend_from_slice(&chunk);
    }
    assert_eq!(full, payload);
    assert_eq!(
        source.read_chunk(1, payload.len() as u64, 4096),
        Ok(Vec::new())
    );

    // 3. 跨偏移随机跳读与同 offer 二次从 0 重读。
    let mid = source.read_chunk(1, 70_000, 16 * 1024).expect("seek mid");
    assert_eq!(mid, payload[70_000..70_000 + 16 * 1024]);
    let head_again = source.read_chunk(1, 0, 8 * 1024).expect("re-read from 0");
    assert_eq!(head_again, payload[..8 * 1024]);

    // 4. `StreamRangeRequest` 请求未在货架登记的本地文件必须返回 `Reject` 且报错 `PermissionDenied`。
    rt.block_on(async {
        let (client_end, server_end) = DuplexBulkEnd::pair();
        let req_id = TransferId::new();
        client_end
            .send_frame(&BulkFrame::FileTransfer(
                FileTransferFrame::StreamRangeRequest {
                    transfer_id: req_id,
                    remote_path: secret_file.to_string_lossy().into_owned(),
                    offset: 0,
                    max_bytes: 4096,
                },
            ))
            .await
            .expect("send unoffered range request");
        let err = dispatch_file_transfer_with_shelf(
            &server_end,
            temp.path(),
            None,
            &file_transfer,
            &shelf,
            CancellationToken::new(),
        )
        .await
        .expect_err("未供给路径必须拒绝");
        assert!(matches!(err, AppError::PermissionDenied(_)));
        let reply = client_end.recv_frame().await.expect("recv reject");
        assert!(matches!(
            reply,
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { transfer_id, .. }))
                if transfer_id == req_id
        ));
    });
}

/// 验证当 `WindowedBulkVirtualFileSource::read_chunk` 阻塞等待对端窗口数据时，
/// 并发线程调用 `cancel(0)` 能在毫秒级返回 `Cancelled`，向对端只发出一条匹配的取消帧并关闭子流。
/// 后台发送和关闭都可能唤醒观察者，只有关闭标志才能证明收尾完成。
#[test]
fn cancel_during_blocking_window_pull_returns_immediately_and_dispatches_cancel_frame() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (stall_tx, stall_rx) = std_mpsc::sync_channel(1);
    let cancel_observed = Arc::new(Notify::new());
    let sent_frames = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn PeerTransport> = Arc::new(StallingWindowTransport {
        entered_stall_tx: Mutex::new(Some(stall_tx)),
        cancel_observed: Arc::clone(&cancel_observed),
        sent_frames: Arc::clone(&sent_frames),
        closed: Arc::clone(&closed),
    });

    let source = Arc::new(WindowedBulkVirtualFileSource::for_transport(
        rt.handle().clone(),
        transport,
        vec![VirtualClipboardTreeEntry {
            relative_path: "archive.tar".to_owned(),
            remote_path: "/client/archive.tar".to_owned(),
            is_dir: false,
            size_bytes: 32 * 1024 * 1024,
            modified_unix_secs: None,
        }],
    ));

    let reader_src = Arc::clone(&source);
    let worker = std::thread::spawn(move || reader_src.read_chunk(0, 0, 64 * 1024));

    stall_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("worker must enter blocking recv_frame");

    let started = Instant::now();
    source.cancel(0);
    source.cancel(0);

    let res = worker.join().expect("worker join");
    assert_eq!(res, Err(VirtualFileError::Cancelled { file_index: 0 }));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "阻塞期并发取消必须立即返回，不得等待 15s 超时"
    );

    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = cancel_observed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if closed.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("cancel must close the stream");
    });

    let frames = sent_frames.lock().unwrap_or_else(|p| p.into_inner());
    let req_id = frames
        .iter()
        .find_map(|f| match f {
            BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
                transfer_id, ..
            }) => Some(*transfer_id),
            _ => None,
        })
        .expect("StreamRangeRequest sent");
    let cancel_count = frames
        .iter()
        .filter(|f| {
            matches!(
                f,
                BulkFrame::FileTransfer(FileTransferFrame::Cancel { transfer_id, .. })
                    if *transfer_id == req_id
            )
        })
        .count();
    assert_eq!(cancel_count, 1, "并发取消只能发送一次匹配的 Cancel 帧");
    assert!(closed.load(Ordering::Acquire));
}

/// 验证 `collect_virtual_clipboard_tree_offer` 经 `HostFileAccessGuard` 剔除敏感文件并同步维护旧版白名单。
#[test]
fn collect_virtual_clipboard_tree_offer_filters_vault_and_populates_legacy_whitelist() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_root = temp.path().join("cfg");
    let downloads = cfg_root.join("downloads");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&downloads).expect("mkdir downloads");
    std::fs::create_dir_all(&work).expect("mkdir work");
    let vault = cfg_root.join("vault.toml");
    let shared = work.join("notes.md");
    std::fs::write(&vault, b"secret").expect("write vault");
    std::fs::write(&shared, b"hello-tree").expect("write shared");

    let backend = Arc::new(MemoryClipboardBackend::new());
    backend
        .simulate_local_file_copy(vec![vault.clone(), shared.clone()])
        .expect("copy files");
    backend.simulate_change_sequence(10);
    let clipboard = SystemClipboardPort::with_backend(backend);
    let file_guard = build_headless_file_access_guard(
        Some(&cfg_root),
        &downloads,
        false,
        AuthMethod::TemporaryPin,
        false,
    );
    let shelf = VirtualClipboardShelf::new();
    let peer_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_BIDIR_VIRTUAL_FILE_TREE,
        hw_encode: false,
        capture_backend: String::new(),
    };

    let msg = collect_virtual_clipboard_tree_offer(&clipboard, &file_guard, &shelf, &peer_caps)
        .expect("must produce tree offer");
    match msg {
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn, entries, ..
        } => {
            assert!(!withdrawn);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].relative_path, "notes.md");
        }
        other => panic!("期望 ClipboardVirtualFilesOffer，收到 {other:?}"),
    }
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_ok(),
        "同步登记的顶层普通文件必须兼容旧 DownloadRequest 白名单"
    );
    assert!(
        file_guard
            .authorize(&vault, FileAccessOperation::ReadDownload)
            .is_err(),
        "敏感 vault.toml 必须被剔除在树形供给与白名单之外"
    );
}

/// 可注入文件读取失败与序列号变更的确定性测试剪贴板后端。
struct ConfigurableFilesBackend {
    seq: Mutex<u64>,
    files: Mutex<Vec<std::path::PathBuf>>,
    fail_files: AtomicBool,
    bump_seq_on_read: Mutex<Option<u64>>,
}

impl ConfigurableFilesBackend {
    fn new(seq: u64, files: Vec<std::path::PathBuf>) -> Self {
        Self {
            seq: Mutex::new(seq),
            files: Mutex::new(files),
            fail_files: AtomicBool::new(false),
            bump_seq_on_read: Mutex::new(None),
        }
    }

    fn set_seq(&self, seq: u64) {
        *self.seq.lock().unwrap_or_else(|p| p.into_inner()) = seq;
    }

    fn set_files(&self, files: Vec<std::path::PathBuf>) {
        *self.files.lock().unwrap_or_else(|p| p.into_inner()) = files;
    }
}

impl ClipboardBackend for ConfigurableFilesBackend {
    fn read_raw(&self) -> Result<Option<nndesk_application::ClipboardPayload>, InfraError> {
        Ok(None)
    }

    fn write_raw(&self, _payload: &nndesk_application::ClipboardPayload) -> Result<(), InfraError> {
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(*self.seq.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, InfraError> {
        if self.fail_files.load(Ordering::Acquire) {
            return Err(InfraError::Clipboard {
                reason: "模拟系统剪贴板瞬时占用".to_owned(),
            });
        }
        let files = self.files.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(next_seq) = self
            .bump_seq_on_read
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            *self.seq.lock().unwrap_or_else(|p| p.into_inner()) = next_seq;
        }
        Ok(files)
    }
}

/// 直接验证生产级 `collect_virtual_clipboard_tree_offer_since` 的成功、`RetryLater`、`Empty`、`Cancelled`、
/// 序列号漂移拦截与 `文本 A → 文件 → 文本 A` 去重重置语义。
#[test]
fn collect_virtual_clipboard_tree_offer_since_covers_outcomes_and_dedup_reset() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_root = temp.path().join("cfg");
    let downloads = cfg_root.join("downloads");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&downloads).expect("mkdir downloads");
    std::fs::create_dir_all(&work).expect("mkdir work");
    let shared = work.join("doc.txt");
    let vault = cfg_root.join("vault.toml");
    std::fs::write(&shared, b"payload").expect("write shared");
    std::fs::write(&vault, b"secret").expect("write vault");

    let backend = Arc::new(ConfigurableFilesBackend::new(1, vec![shared.clone()]));
    let clipboard = SystemClipboardPort::with_backend(backend.clone());
    let file_guard = build_headless_file_access_guard(
        Some(&cfg_root),
        &downloads,
        false,
        AuthMethod::TemporaryPin,
        false,
    );
    let shelf = VirtualClipboardShelf::new();
    let peer_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_BIDIR_VIRTUAL_FILE_TREE,
        hw_encode: false,
        capture_backend: String::new(),
    };
    let mut cursor = None;

    // 1. 瞬时读取失败返回 RetryLater，不推进游标，也不污染货架或白名单。
    backend.fail_files.store(true, Ordering::Release);
    let ctx = VirtualClipboardCollectContext {
        clipboard: &clipboard,
        file_guard: &file_guard,
        shelf: &shelf,
        peer_caps: &peer_caps,
        expected_seq: Some(1),
    };
    assert!(matches!(
        collect_virtual_clipboard_tree_offer_since(&ctx, &mut cursor, || true, |op| Some(op())),
        VirtualClipboardCollectOutcome::RetryLater
    ));
    assert_eq!(cursor, None);
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_err()
    );
    assert!(
        shelf
            .authorize_stream_source(&shared.to_string_lossy())
            .is_err()
    );

    // 2. 恢复后 `can_commit == false` 或提交锁返回 `None` 均返回 Cancelled 且回滚游标、不写入状态。
    backend.fail_files.store(false, Ordering::Release);
    assert!(matches!(
        collect_virtual_clipboard_tree_offer_since(&ctx, &mut cursor, || false, |op| Some(op())),
        VirtualClipboardCollectOutcome::Cancelled
    ));
    assert_eq!(cursor, None);
    assert!(matches!(
        collect_virtual_clipboard_tree_offer_since(&ctx, &mut cursor, || true, |_| None),
        VirtualClipboardCollectOutcome::Cancelled
    ));
    assert_eq!(cursor, None);
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_err()
    );

    // 3. 慢读期间序列号推进返回 RetryLater 且不提交旧代次。
    *backend
        .bump_seq_on_read
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(2);
    assert!(matches!(
        collect_virtual_clipboard_tree_offer_since(&ctx, &mut cursor, || true, |op| Some(op())),
        VirtualClipboardCollectOutcome::RetryLater
    ));
    assert_eq!(cursor, None);
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_err()
    );

    // 4. 正常成功返回 Offer，推进游标并登记货架与旧版白名单；随后验证 `文本 A → 文件 → 文本 A` 去重重置。
    let ctx_seq2 = VirtualClipboardCollectContext {
        expected_seq: Some(2),
        ..ctx
    };
    let outcome = collect_virtual_clipboard_tree_offer_since(
        &ctx_seq2,
        &mut cursor,
        || true,
        |op| Some(op()),
    );
    assert!(matches!(outcome, VirtualClipboardCollectOutcome::Offer(_)));
    assert_eq!(cursor, Some(2));
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_ok()
    );

    let outbound = ClipboardOutboundGuard::new();
    let text_a = blake3::hash(b"T:alpha");
    let mut last_files_seq = None;
    let mut last_polled_seq = Some(1);
    let mut last_sent = Some((outbound.generation(), text_a));
    assert!(outbound.is_duplicate(last_sent, text_a));
    commit_file_offer_sent(
        &mut last_files_seq,
        &mut last_polled_seq,
        &mut last_sent,
        cursor,
        Some(2),
    );
    assert_eq!(last_files_seq, Some(2));
    assert_eq!(last_polled_seq, Some(2));
    assert!(last_sent.is_none());
    assert!(
        !outbound.is_duplicate(last_sent, text_a),
        "成功发送文件供给后必须重置文本去重状态，使随后的文本 A 再次送达"
    );

    // 5. 复制全部被过滤的敏感文件返回 Empty、推进游标并清空旧白名单。
    backend.set_files(vec![vault]);
    backend.set_seq(3);
    let ctx_seq3 = VirtualClipboardCollectContext {
        expected_seq: Some(3),
        ..ctx
    };
    assert!(matches!(
        collect_virtual_clipboard_tree_offer_since(
            &ctx_seq3,
            &mut cursor,
            || true,
            |op| Some(op())
        ),
        VirtualClipboardCollectOutcome::Empty
    ));
    assert_eq!(cursor, Some(3));
    assert!(
        file_guard
            .authorize(&shared, FileAccessOperation::ReadDownload)
            .is_err(),
        "敏感文件批次在有效代次提交后必须清空旧白名单"
    );

    // 6. 剪贴板为空文件列表时返回 Empty 并推进游标。
    backend.set_files(Vec::new());
    backend.set_seq(4);
    let ctx_seq4 = VirtualClipboardCollectContext {
        expected_seq: Some(4),
        ..ctx
    };
    assert!(matches!(
        collect_virtual_clipboard_tree_offer_since(
            &ctx_seq4,
            &mut cursor,
            || true,
            |op| Some(op())
        ),
        VirtualClipboardCollectOutcome::Empty
    ));
    assert_eq!(cursor, Some(4));
}

/// 验证宿主目录树采集在候选 B 发送前漂移或发送失败时，仅撤销 B 的货架条目并按修订号回滚白名单，
/// 连续失败 6 次也不得误清或挤出历史有效快照 A。
#[test]
fn vclip_collect_drift_and_send_failure_revoke_only_candidate_b() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_root = temp.path().join("cfg");
    let downloads = cfg_root.join("downloads");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&downloads).expect("mkdir downloads");
    std::fs::create_dir_all(&work).expect("mkdir work");
    let file_a = work.join("a.txt");
    let file_b = work.join("b.txt");
    std::fs::write(&file_a, b"alpha").expect("write a");
    std::fs::write(&file_b, b"bravo").expect("write b");
    // `collect_virtual_clipboard_tree_offer_since_with_rollback` 内部经 `prepare_clipboard_offered_files` 规范化路径，
    // Windows 下 `canonicalize` 带 `\\?\` 前缀，货架鉴权键须与规范化后的 `remote_path` 对齐。
    let canonical_a = std::fs::canonicalize(&file_a).expect("canonical a");
    let canonical_b = std::fs::canonicalize(&file_b).expect("canonical b");

    let backend = Arc::new(ConfigurableFilesBackend::new(1, vec![file_a.clone()]));
    let clipboard = SystemClipboardPort::with_backend(backend.clone());
    let file_guard = build_headless_file_access_guard(
        Some(&cfg_root),
        &downloads,
        false,
        AuthMethod::TemporaryPin,
        false,
    );
    let shelf = VirtualClipboardShelf::new();
    let peer_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_BIDIR_VIRTUAL_FILE_TREE,
        hw_encode: false,
        capture_backend: String::new(),
    };
    let mut cursor = None;

    // 1. 成功供给 A 并提交游标。
    let ctx_a = VirtualClipboardCollectContext {
        clipboard: &clipboard,
        file_guard: &file_guard,
        shelf: &shelf,
        peer_caps: &peer_caps,
        expected_seq: Some(1),
    };
    let (outcome_a, offer_a, _rb_a) = collect_virtual_clipboard_tree_offer_since_with_rollback(
        &ctx_a,
        &mut cursor,
        || true,
        |op| Some(op()),
    );
    assert!(matches!(
        outcome_a,
        VirtualClipboardCollectOutcome::Offer(_)
    ));
    assert!(offer_a.is_some());
    assert!(
        file_guard
            .authorize(&file_a, FileAccessOperation::ReadDownload)
            .is_ok()
    );

    // 2. 连续 6 次采集候选 B 后模拟漂移/发送失败并回滚：B 被拒绝，A 仍在货架与白名单中。
    backend.set_files(vec![file_b.clone()]);
    for round in 2..8_u64 {
        backend.set_seq(round);
        let mut candidate_cursor = cursor;
        let ctx_b = VirtualClipboardCollectContext {
            clipboard: &clipboard,
            file_guard: &file_guard,
            shelf: &shelf,
            peer_caps: &peer_caps,
            expected_seq: Some(round),
        };
        let (outcome_b, offer_b, rb_b) = collect_virtual_clipboard_tree_offer_since_with_rollback(
            &ctx_b,
            &mut candidate_cursor,
            || true,
            |op| Some(op()),
        );
        assert!(matches!(
            outcome_b,
            VirtualClipboardCollectOutcome::Offer(_)
        ));
        let offer_id_b = offer_b.expect("offer id for B");
        let rollback_b = rb_b.expect("rollback token for B");
        assert!(shelf.revoke_offer(offer_id_b));
        assert!(file_guard.rollback_clipboard_offered_files(rollback_b));
        assert!(
            file_guard
                .authorize(&file_b, FileAccessOperation::ReadDownload)
                .is_err()
        );
        assert!(
            shelf
                .authorize_stream_source(&canonical_b.to_string_lossy())
                .is_err()
        );
        assert!(
            file_guard
                .authorize(&file_a, FileAccessOperation::ReadDownload)
                .is_ok()
        );
        assert!(
            shelf
                .authorize_stream_source(&canonical_a.to_string_lossy())
                .is_ok()
        );
    }
}

/// 校验宿主侧 4 槽货架满载 `[A, B, C, D]` 时，候选 E 因漂移/发送失败撤销或守卫丢弃绝不挤出 A；
/// 仅当候选 E 真正发送成功并 `confirm_offer` 后才按 FIFO 淘汰 A。
#[test]
fn host_four_slot_shelf_keeps_a_when_candidate_e_fails_or_drifts() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_root = temp.path().join("cfg");
    let downloads = cfg_root.join("downloads");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&downloads).expect("mkdir downloads");
    std::fs::create_dir_all(&work).expect("mkdir work");
    let make_file = |name: &str| {
        let p = work.join(name);
        std::fs::write(&p, format!("host-{name}")).expect("write host file");
        p
    };
    let files = [
        make_file("slot_a.bin"),
        make_file("slot_b.bin"),
        make_file("slot_c.bin"),
        make_file("slot_d.bin"),
        make_file("slot_e.bin"),
    ];
    let canonical: Vec<std::path::PathBuf> = files
        .iter()
        .map(|p| std::fs::canonicalize(p).expect("canonical file"))
        .collect();
    let backend = Arc::new(ConfigurableFilesBackend::new(1, vec![files[0].clone()]));
    let clipboard = SystemClipboardPort::with_backend(backend.clone());
    let file_guard = build_headless_file_access_guard(
        Some(&cfg_root),
        &downloads,
        false,
        AuthMethod::TemporaryPin,
        false,
    );
    let shelf = VirtualClipboardShelf::new();
    let peer_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_BIDIR_VIRTUAL_FILE_TREE,
        hw_encode: false,
        capture_backend: String::new(),
    };

    // 先填满 4 个已确认槽位 [A, B, C, D]。
    let mut cursor = None;
    for (idx, file) in files[..4].iter().enumerate() {
        let seq = (idx + 1) as u64;
        backend.set_files(vec![file.clone()]);
        backend.set_seq(seq);
        let ctx = VirtualClipboardCollectContext {
            clipboard: &clipboard,
            file_guard: &file_guard,
            shelf: &shelf,
            peer_caps: &peer_caps,
            expected_seq: Some(seq),
        };
        let (outcome, offer_id, _rb) = collect_virtual_clipboard_tree_offer_since_with_rollback(
            &ctx,
            &mut cursor,
            || true,
            |op| Some(op()),
        );
        assert!(matches!(outcome, VirtualClipboardCollectOutcome::Offer(_)));
        let id = offer_id.expect("offer id");
        assert!(shelf.confirm_offer(id));
    }

    // 候选 E 连续 3 次漂移/发送失败并撤销（含一次 RAII 守卫提前 drop）：A–D 全部仍可授权拉流。
    backend.set_files(vec![files[4].clone()]);
    for round in 5..8_u64 {
        backend.set_seq(round);
        let mut candidate_cursor = cursor;
        let ctx_e = VirtualClipboardCollectContext {
            clipboard: &clipboard,
            file_guard: &file_guard,
            shelf: &shelf,
            peer_caps: &peer_caps,
            expected_seq: Some(round),
        };
        let (outcome_e, offer_e, rb_e) = collect_virtual_clipboard_tree_offer_since_with_rollback(
            &ctx_e,
            &mut candidate_cursor,
            || true,
            |op| Some(op()),
        );
        assert!(matches!(
            outcome_e,
            VirtualClipboardCollectOutcome::Offer(_)
        ));
        let offer_id_e = offer_e.expect("offer id for E");
        let rollback_e = rb_e.expect("rollback token for E");
        if round == 7 {
            let _guard = shelf.guard_pending_offer(offer_id_e);
        } else {
            assert!(shelf.revoke_offer(offer_id_e));
        }
        assert!(file_guard.rollback_clipboard_offered_files(rollback_e));
        assert!(
            shelf
                .authorize_stream_source(&canonical[4].to_string_lossy())
                .is_err(),
            "失败候选 E 不得留在货架中"
        );
        for (slot_idx, path) in canonical[..4].iter().enumerate() {
            assert!(
                shelf
                    .authorize_stream_source(&path.to_string_lossy())
                    .is_ok(),
                "第 {round} 轮失败候选 E 不得挤出已确认槽位 {slot_idx}"
            );
        }
    }

    // 候选 E 真正发送成功并 confirm 后，A 才被淘汰，[B, C, D, E] 均可授权。
    backend.set_seq(8);
    let ctx_e_ok = VirtualClipboardCollectContext {
        clipboard: &clipboard,
        file_guard: &file_guard,
        shelf: &shelf,
        peer_caps: &peer_caps,
        expected_seq: Some(8),
    };
    let (outcome_e_ok, offer_e_ok, _rb_ok) =
        collect_virtual_clipboard_tree_offer_since_with_rollback(
            &ctx_e_ok,
            &mut cursor,
            || true,
            |op| Some(op()),
        );
    assert!(matches!(
        outcome_e_ok,
        VirtualClipboardCollectOutcome::Offer(_)
    ));
    let id_ok = offer_e_ok.expect("offer id for confirmed E");
    assert!(shelf.confirm_offer(id_ok));
    assert!(
        shelf
            .authorize_stream_source(&canonical[0].to_string_lossy())
            .is_err(),
        "候选 E 确认后最旧槽位 A 应被淘汰"
    );
    for path in &canonical[1..5] {
        assert!(
            shelf
                .authorize_stream_source(&path.to_string_lossy())
                .is_ok()
        );
    }
}
