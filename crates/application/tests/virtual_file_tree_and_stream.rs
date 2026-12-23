//! Wave 4 应用层双向虚拟文件目录树枚举（防符号链接逃逸 + 1.5s 预算 + 路径净化）与 8 MiB 窗口流取消回归测试。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, BulkFrame, FileTransferService,
    ports::transport::BulkStream,
    tools::{
        MAX_VIRTUAL_CLIP_SHELF_SLOTS, StreamRangeServeParams, VIRTUAL_STREAM_WINDOW_BYTES,
        VirtualClipboardShelf, VirtualStreamOpener, WindowedVirtualStreamReader,
        enumerate_virtual_clipboard_tree_until, sanitize_virtual_relative_path,
        serve_virtual_stream_range,
    },
};
use nndesk_domain::TransferId;
use nndesk_protocol::{
    ControlMessage, FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_REMOTE_FILE_OFFER, FileTransferFrame,
    PeerCapabilitiesExtInfo,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use uuid::Uuid;

/// 零外部依赖的临时测试目录守卫，析构时自动递归清理。
struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nndesk-vclip-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create scoped temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 容量受限的背压模拟 `BulkStream`（单方向发送队列容量仅 1 帧），
/// 用于精确复现“发送端阻塞在满载套接字/流控窗口中写出 `Chunk` 时，接收端发来 `Cancel`”的并发场景。
struct BackpressuredBulkStream {
    tx: mpsc::Sender<BulkFrame>,
    rx: AsyncMutex<mpsc::Receiver<BulkFrame>>,
}

impl BackpressuredBulkStream {
    fn pair(capacity: usize) -> (Arc<Self>, Arc<Self>) {
        let (a_tx, b_rx) = mpsc::channel(capacity);
        let (b_tx, a_rx) = mpsc::channel(capacity);
        (
            Arc::new(Self {
                tx: a_tx,
                rx: AsyncMutex::new(a_rx),
            }),
            Arc::new(Self {
                tx: b_tx,
                rx: AsyncMutex::new(b_rx),
            }),
        )
    }
}

#[async_trait::async_trait]
impl BulkStream for BackpressuredBulkStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(frame.clone())
            .await
            .map_err(|_| AppError::Transport("backpressured stream peer dropped".to_owned()))
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut guard = self.rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

#[test]
fn sanitize_virtual_relative_path_rejects_traversal_drives_and_windows_reserved_devices() {
    for bad in [
        "",
        ".",
        "..",
        "...",
        "../secret.txt",
        "dir/../escape.bin",
        "dir/./file.txt",
        "/etc/passwd",
        "\\Windows\\System32",
        "C:\\Windows\\notepad.exe",
        "D:/secret.key",
        "file.txt:Zone.Identifier",
        "dir//double.txt",
        "CON",
        "con.txt",
        "sub/PRN.log",
        "sub/NUL.tar.gz",
        "COM1",
        "dir/lpt9.dat",
        "bad?name.txt",
        "bad*name.txt",
        "bad\0name.txt",
    ] {
        assert!(
            matches!(
                sanitize_virtual_relative_path(bad),
                Err(AppError::PermissionDenied(_))
            ),
            "必须严格拦截非法或危险路径: {bad:?}"
        );
    }

    assert_eq!(
        sanitize_virtual_relative_path("project\\src\\main.rs").expect("valid win sep"),
        "project/src/main.rs"
    );
    assert_eq!(
        sanitize_virtual_relative_path("中文目录/报告 (1).pdf").expect("valid unicode"),
        "中文目录/报告 (1).pdf"
    );
    // "COMPUTER" 首段并非保留设备名 COM1..9，必须正常放行
    assert_eq!(
        sanitize_virtual_relative_path("COMPUTER/config.toml").expect("valid prefix"),
        "COMPUTER/config.toml"
    );
}

#[test]
fn tree_enumerator_preserves_empty_dirs_skips_symlinks_enforces_budget_and_shelf_auth() {
    let tmp = ScopedTempDir::new("tree");
    let project = tmp.path().join("project");
    fs::create_dir_all(project.join("empty_sub")).expect("empty_sub");
    fs::create_dir_all(project.join("src")).expect("src");
    fs::write(project.join("src/lib.rs"), b"pub fn ok() {}").expect("lib.rs");
    let top_doc = tmp.path().join("notes.txt");
    fs::write(&top_doc, b"hello-bidir").expect("notes.txt");

    // 构造指向目录外的越界目录联接/符号链接，验证递归遍历严格跳过重解析点
    let outside = ScopedTempDir::new("outside");
    fs::write(outside.path().join(" leaked.key"), b"TOP_SECRET").expect("outside secret");
    let link_created = create_dir_link_or_junction(outside.path(), &project.join("escape_link"));

    let shelf = VirtualClipboardShelf::new();
    let snap = shelf.offer_paths(&[project.clone(), top_doc.clone()]);

    assert!(!snap.budget_exhausted);
    assert_eq!(snap.top_items.len(), 2);
    assert_eq!(snap.total_file_count, Some(2));
    assert_eq!(snap.total_bytes, Some(14 + 11));
    if link_created {
        assert!(
            snap.skipped_symlinks >= 1,
            "必须跳过目录内的符号链接/重解析点"
        );
    }

    let rels: Vec<(&str, bool)> = snap
        .entries
        .iter()
        .map(|e| (e.relative_path.as_str(), e.is_dir))
        .collect();
    assert_eq!(
        rels,
        vec![
            ("project", true),
            ("project/empty_sub", true),
            ("project/src", true),
            ("project/src/lib.rs", false),
            ("notes.txt", false),
        ]
    );

    // 验证向新旧对端协商导出的控制消息
    let modern_msg = snap
        .to_control_message_for_peer(
            &PeerCapabilitiesExtInfo {
                feature_bits: FEAT_BIDIR_VIRTUAL_FILE_TREE | FEAT_REMOTE_FILE_OFFER,
                ..Default::default()
            },
            false,
        )
        .expect("modern offer");
    assert!(matches!(
        modern_msg,
        ControlMessage::ClipboardVirtualFilesOffer { .. }
    ));

    let legacy_msg = snap
        .to_control_message_for_peer(
            &PeerCapabilitiesExtInfo {
                feature_bits: FEAT_REMOTE_FILE_OFFER,
                ..Default::default()
            },
            true,
        )
        .expect("legacy downgrade");
    match legacy_msg {
        ControlMessage::RemoteFilesOffered { files, .. } => {
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_name, "notes.txt");
        }
        other => panic!("unexpected downgraded message: {other:?}"),
    }

    // 货架鉴权：已供给文件允许打开，未供给的宿主机敏感文件严格拒绝
    assert!(
        shelf
            .authorize_stream_source(&top_doc.to_string_lossy())
            .is_ok()
    );
    let unoffered = outside.path().join(" leaked.key");
    assert!(matches!(
        shelf.authorize_stream_source(&unoffered.to_string_lossy()),
        Err(AppError::PermissionDenied(_))
    ));

    // 轮转超过 MAX_VIRTUAL_CLIP_SHELF_SLOTS (4) 次后，最早批次自动淘汰失效
    for _ in 0..MAX_VIRTUAL_CLIP_SHELF_SLOTS {
        shelf.offer_paths(std::slice::from_ref(&project));
    }
    assert!(
        shelf
            .authorize_stream_source(&top_doc.to_string_lossy())
            .is_err()
    );

    // 模拟 1.5s 时间预算耗尽：顶层摘要完整保留，统计总数诚实置为 None 不阻塞调用方
    let mut step = 0usize;
    let partial = enumerate_virtual_clipboard_tree_until(99, &[project, top_doc], || {
        step += 1;
        step > 2
    });
    assert!(partial.budget_exhausted);
    assert_eq!(partial.top_items.len(), 2);
    assert_eq!(partial.total_file_count, None);
    assert_eq!(partial.total_bytes, None);
}

#[tokio::test]
async fn windowed_8mib_stream_reads_across_three_windows_with_per_window_blake3() {
    let tmp = ScopedTempDir::new("stream8m");
    let big_path = tmp.path().join("large_17mib.bin");
    // 17 MiB + 321 字节 -> 跨越 8 MiB + 8 MiB + ~1 MiB 三个滑动窗口
    let total_len = (VIRTUAL_STREAM_WINDOW_BYTES as usize) * 2 + (1024 * 1024) + 321;
    let expected: Vec<u8> = (0..total_len)
        .map(|i| ((i.wrapping_mul(17) ^ (i >> 9)) & 0xFF) as u8)
        .collect();
    fs::write(&big_path, &expected).expect("write 17 MiB file");

    let shelf = Arc::new(VirtualClipboardShelf::new());
    shelf.offer_paths(std::slice::from_ref(&big_path));
    let svc = Arc::new(FileTransferService::new());
    let window_opens = Arc::new(AtomicUsize::new(0));

    let shelf_for_opener = Arc::clone(&shelf);
    let svc_for_opener = Arc::clone(&svc);
    let opens_counter = Arc::clone(&window_opens);
    let opener: VirtualStreamOpener = Arc::new(move || {
        let shelf = Arc::clone(&shelf_for_opener);
        let svc = Arc::clone(&svc_for_opener);
        let opens = Arc::clone(&opens_counter);
        Box::pin(async move {
            opens.fetch_add(1, Ordering::AcqRel);
            let (client_half, server_half) = BackpressuredBulkStream::pair(256);
            tokio::spawn(async move {
                if let Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
                    transfer_id,
                    remote_path,
                    offset,
                    max_bytes,
                }))) = server_half.recv_frame().await
                {
                    assert!(
                        max_bytes <= VIRTUAL_STREAM_WINDOW_BYTES,
                        "单窗口请求不得超过 8 MiB"
                    );
                    let _ = svc
                        .serve_shelf_stream_range_request(
                            &shelf,
                            server_half.as_ref(),
                            transfer_id,
                            remote_path,
                            (offset, max_bytes),
                            None,
                        )
                        .await;
                }
            });
            let stream: Arc<dyn BulkStream> = client_half;
            Ok(stream)
        })
    });

    let (mut reader, _cancel) = WindowedVirtualStreamReader::new(
        opener,
        big_path.to_string_lossy().into_owned(),
        expected.len() as u64,
        VIRTUAL_STREAM_WINDOW_BYTES,
        Some(tokio::runtime::Handle::current()),
    );

    let mut received = Vec::with_capacity(expected.len());
    loop {
        let chunk = reader.read_chunk(128 * 1024).await.expect("read chunk");
        if chunk.is_empty() {
            break;
        }
        received.extend_from_slice(&chunk);
    }

    assert_eq!(window_opens.load(Ordering::Acquire), 3);
    assert_eq!(received.len(), expected.len());
    assert_eq!(received, expected);
}

#[tokio::test]
async fn blocked_sender_aborts_and_closes_file_handle_immediately_on_cancel_frame() {
    let tmp = ScopedTempDir::new("cancel0ms");
    let src_path = tmp.path().join("locked_during_send.bin");
    fs::write(&src_path, vec![0x5A_u8; 4 * 1024 * 1024]).expect("write 4 MiB");

    // 容量仅 1 的背压流：发送端发出 Offer + 第 1 块 Chunk 后即在 send_frame 内阻塞等待流控窗口
    let (client_stream, server_stream) = BackpressuredBulkStream::pair(1);
    let src_for_server = src_path.clone();
    let tid = TransferId::new();

    let server_task = tokio::spawn(async move {
        serve_virtual_stream_range(
            server_stream.as_ref(),
            StreamRangeServeParams {
                transfer_id: tid,
                authorized_local_path: &src_for_server,
                remote_path_label: src_for_server.to_string_lossy().into_owned(),
                offset: 0,
                max_bytes: VIRTUAL_STREAM_WINDOW_BYTES,
            },
            None,
        )
        .await
    });

    // 接收端只取走首帧 Offer，故意不再消费后续 Chunk 让发送端阻塞在 send_frame(Chunk)
    let first = client_stream
        .recv_frame()
        .await
        .expect("recv")
        .expect("offer");
    assert!(matches!(
        first,
        BulkFrame::FileTransfer(FileTransferFrame::Offer { .. })
    ));
    tokio::task::yield_now().await;

    // 此时通过独立反向流发送 Cancel，验证发送端 tokio::select! 在毫秒级唤醒并立即释放文件句柄
    let cancel_sent_at = Instant::now();
    client_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
            transfer_id: tid,
            reason: "Explorer 用户点击取消".to_owned(),
        }))
        .await
        .expect("send cancel");

    let server_res = tokio::time::timeout(Duration::from_millis(500), server_task)
        .await
        .expect("sender must wake immediately on Cancel without waiting for blocked send")
        .expect("join sender");
    assert!(matches!(server_res, Err(AppError::Cancelled(_))));
    assert!(cancel_sent_at.elapsed() < Duration::from_millis(250));

    // Windows 下若 File 句柄未释放，remove_file 或重命名会被共享锁拦截；此处立即删除验证句柄已 0ms 关闭
    fs::remove_file(&src_path).expect("local source File handle must already be closed");
}

/// 单线程运行时中，Offer 腾出队列槽后读任务会一直运行到挂起；此时仍持有接收锁才说明它已在等 Chunk。
/// 占住反向写队列后从同步线程重复取消，要求本地先返回，放行后对端也只能收到一帧。
#[tokio::test(flavor = "current_thread")]
async fn decoupled_cancel_handle_wakes_blocked_reader_without_waiting_for_read_mutex() {
    let (client_stream, server_stream) = BackpressuredBulkStream::pair(1);
    let client_for_opener: Arc<dyn BulkStream> = client_stream.clone();
    let opener: VirtualStreamOpener = Arc::new(move || {
        let s = Arc::clone(&client_for_opener);
        Box::pin(async move { Ok(s) })
    });

    let (mut reader, cancel_handle) = WindowedVirtualStreamReader::new(
        opener,
        "/remote/stalled.bin".to_owned(),
        1024 * 1024,
        VIRTUAL_STREAM_WINDOW_BYTES,
        None,
    );

    let read_task = tokio::spawn(async move { reader.read_chunk(65536).await });
    let transfer_id = tokio::time::timeout(Duration::from_secs(2), async {
        let req = server_stream
            .recv_frame()
            .await
            .expect("req")
            .expect("frame");
        let tid = match req {
            BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
                transfer_id, ..
            }) => transfer_id,
            other => panic!("unexpected {other:?}"),
        };
        server_stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: tid,
                file_name: "stalled.bin".to_owned(),
                remote_path: "/remote/stalled.bin".to_owned(),
                total_bytes: 1024 * 1024,
                chunk_size: 65536,
                blake3_hash: [0; 32],
            }))
            .await
            .expect("offer");
        let _slot = server_stream.tx.reserve().await.expect("client alive");
        assert!(client_stream.rx.try_lock().is_err(), "pending chunk recv");
        tid
    })
    .await
    .expect("reader must consume Offer and block on Chunk");

    let t0 = Instant::now();
    let blocked_write = client_stream
        .tx
        .reserve()
        .await
        .expect("hold write capacity");
    std::thread::spawn(move || {
        cancel_handle.cancel();
        cancel_handle.cancel();
    })
    .join()
    .expect("cancel thread");

    let read_res = tokio::time::timeout(Duration::from_millis(500), read_task)
        .await
        .expect("cancelled read must return even while Cancel cannot be written");
    assert!(matches!(
        read_res.expect("join read"),
        Err(AppError::Cancelled(_))
    ));
    assert!(t0.elapsed() < Duration::from_millis(500));

    drop(blocked_write);
    drop(client_stream);
    let peer_frame = tokio::time::timeout(Duration::from_millis(500), server_stream.recv_frame())
        .await
        .expect("Cancel must drain");
    assert!(matches!(
        peer_frame.expect("recv ok"),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { transfer_id: id, .. })) if id == transfer_id
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(500), server_stream.recv_frame())
            .await
            .expect("sender must close")
            .expect("recv ok")
            .is_none()
    );
}

/// 请求写入被背压阻塞时取消读取，要求放行后对端也不会收到脱离请求的 Cancel 帧。
#[tokio::test]
async fn cancelling_a_blocked_request_does_not_append_a_cancel_frame() {
    let (client, server) = BackpressuredBulkStream::pair(1);
    let permit = client
        .tx
        .clone()
        .reserve_owned()
        .await
        .expect("hold request");
    let opener: VirtualStreamOpener = Arc::new(move || {
        let stream: Arc<dyn BulkStream> = client.clone();
        Box::pin(async move { Ok(stream) })
    });
    let (mut reader, cancel) =
        WindowedVirtualStreamReader::new(opener, "stalled".into(), 1024, 1024, None);
    {
        let read = reader.read_chunk(1024);
        tokio::pin!(read);
        tokio::select! {
            biased;
            result = &mut read => panic!("request must be pending: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        cancel.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(500), read)
                .await
                .expect("local cancel"),
            Err(AppError::Cancelled(_))
        ));
    }
    drop(permit);
    drop(reader);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), server.recv_frame())
            .await
            .expect("peer EOF")
            .expect("recv ok")
            .is_none()
    );
}

/// 校验 `revoke_offer` 只移除目标候选快照而不误清或挤出 4 槽货架中的历史有效快照。
#[test]
fn revoke_offer_removes_only_target_candidate_and_preserves_historical_offer() {
    let tmp = ScopedTempDir::new("revoke");
    let file_a = tmp.path().join("alpha.bin");
    let file_b = tmp.path().join("bravo.bin");
    fs::write(&file_a, b"alpha-data").expect("write alpha");
    fs::write(&file_b, b"bravo-data").expect("write bravo");

    let shelf = VirtualClipboardShelf::new();
    let snap_a = shelf.offer_paths(std::slice::from_ref(&file_a));
    assert!(
        shelf
            .authorize_stream_source(&file_a.to_string_lossy())
            .is_ok()
    );

    // 供给 A → 提交 B → 剪贴板漂移至 C → 仅撤销 B：B 必须失效，A 仍保持可授权读取。
    let snap_b = shelf.offer_paths(std::slice::from_ref(&file_b));
    assert_ne!(snap_a.offer_id, snap_b.offer_id);
    assert!(shelf.revoke_offer(snap_b.offer_id));
    assert!(!shelf.revoke_offer(snap_b.offer_id));
    assert!(!shelf.revoke_offer(0));
    assert!(
        shelf
            .authorize_stream_source(&file_b.to_string_lossy())
            .is_err(),
        "被撤销的候选 B 不得继续授权拉流"
    );
    assert!(
        shelf
            .authorize_stream_source(&file_a.to_string_lossy())
            .is_ok(),
        "撤销候选 B 时不得误清仍在读取的历史快照 A"
    );

    // 连续 6 次“提交失败候选并 revoke_offer”，绝不能挤出 4 槽货架中的 A。
    for idx in 0..6 {
        let retry_path = tmp.path().join(format!("retry_{idx}.bin"));
        fs::write(&retry_path, format!("retry-{idx}")).expect("write retry");
        let candidate = shelf.offer_paths(std::slice::from_ref(&retry_path));
        assert!(shelf.revoke_offer(candidate.offer_id));
        assert!(
            shelf
                .authorize_stream_source(&retry_path.to_string_lossy())
                .is_err()
        );
        assert!(
            shelf
                .authorize_stream_source(&file_a.to_string_lossy())
                .is_ok(),
            "第 {idx} 次撤销候选后历史快照 A 仍必须留在货架中"
        );
    }
}

/// 校验双区货架在 4 个已确认槽位满载时：
/// 1. 失败/撤销候选 E 不淘汰历史 A；
/// 2. 在途候选 E2 在 `confirm_offer` 前即可授权拉流，确认后才淘汰 A；
/// 3. `clear_and_withdraw` 之后的晚到 `confirm_offer(F)` 返回 `false` 且不复活任何条目；
/// 4. 未确认 `PendingOfferGuard` 丢弃时自动回收在途候选。
#[test]
fn shelf_pending_zone_preserves_full_committed_slots_and_blocks_resurrection() {
    let tmp = ScopedTempDir::new("dual_zone");
    let make_file = |name: &str| {
        let path = tmp.path().join(name);
        fs::write(&path, format!("data-{name}")).expect("write test file");
        path
    };
    let [a, b, c, d, e, e2, f, g] = [
        make_file("a.bin"),
        make_file("b.bin"),
        make_file("c.bin"),
        make_file("d.bin"),
        make_file("e.bin"),
        make_file("e2.bin"),
        make_file("f.bin"),
        make_file("g.bin"),
    ];
    let shelf = VirtualClipboardShelf::new();
    for path in [&a, &b, &c, &d] {
        let _ = shelf.offer_paths(std::slice::from_ref(path));
    }
    let assert_all_ok = |paths: &[&Path], label: &str| {
        for p in paths {
            assert!(
                shelf.authorize_stream_source(&p.to_string_lossy()).is_ok(),
                "{label}: 期望 {} 仍可授权拉流",
                p.display()
            );
        }
    };
    assert_all_ok(&[&a, &b, &c, &d], "初始满载 4 槽");

    // 1. 暂存候选 E → revoke_offer(E)：[A, B, C, D] 全部保持可授权，E 被拒。
    let snap_e = shelf.commit_prepared_offer(shelf.prepare_offer_paths(std::slice::from_ref(&e)));
    assert!(shelf.revoke_offer(snap_e.offer_id));
    assert!(!shelf.confirm_offer(snap_e.offer_id));
    assert!(shelf.authorize_stream_source(&e.to_string_lossy()).is_err());
    assert_all_ok(&[&a, &b, &c, &d], "撤销候选 E 后");

    // 1b. RAII guard 提前丢弃（模拟发送被 abort）同样回收在途候选 G，不影响 [A, B, C, D]。
    let snap_g = shelf.commit_prepared_offer(shelf.prepare_offer_paths(std::slice::from_ref(&g)));
    {
        let _guard = shelf.guard_pending_offer(snap_g.offer_id);
        assert!(shelf.authorize_stream_source(&g.to_string_lossy()).is_ok());
    }
    assert!(shelf.authorize_stream_source(&g.to_string_lossy()).is_err());
    assert_all_ok(&[&a, &b, &c, &d], "RAII 丢弃候选 G 后");

    // 2. 暂存候选 E2 → confirm 前即可授权拉流 → confirm 后仅淘汰 A，[B, C, D, E2] 均可授权。
    let snap_e2 = shelf.commit_prepared_offer(shelf.prepare_offer_paths(std::slice::from_ref(&e2)));
    assert!(
        shelf.authorize_stream_source(&e2.to_string_lossy()).is_ok(),
        "极速对端在 confirm_offer 完成前必须能拉取 pending 区中的 E2"
    );
    assert_all_ok(&[&a, &b, &c, &d], "E2 尚在 pending 区时");
    assert!(shelf.confirm_offer(snap_e2.offer_id));
    assert!(
        shelf.authorize_stream_source(&a.to_string_lossy()).is_err(),
        "E2 确认后最旧槽位 A 应被淘汰"
    );
    assert_all_ok(&[&b, &c, &d, &e2], "E2 确认后");

    // 3. 暂存候选 F → clear_and_withdraw() → 晚到 confirm_offer(F) 返回 false 且不复活任何条目。
    let snap_f = shelf.commit_prepared_offer(shelf.prepare_offer_paths(std::slice::from_ref(&f)));
    let withdraw_id = shelf.clear_and_withdraw();
    assert!(withdraw_id > snap_f.offer_id);
    assert!(!shelf.confirm_offer(snap_f.offer_id));
    for p in [&a, &b, &c, &d, &e, &e2, &f, &g] {
        assert!(
            shelf.authorize_stream_source(&p.to_string_lossy()).is_err(),
            "清空撤回后 {} 不得复活",
            p.display()
        );
    }
}

/// 在测试目录下构造目录符号链接（Unix）或无需管理员权限的 NTFS 目录联接（Windows `mklink /J`）。
fn create_dir_link_or_junction(target_dir: &Path, link_path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target_dir, link_path).is_ok()
    }
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_path.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .output()
            .is_ok_and(|out| out.status.success())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target_dir, link_path);
        false
    }
}
