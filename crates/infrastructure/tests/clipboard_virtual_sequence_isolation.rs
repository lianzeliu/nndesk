//! 剪贴板虚拟文件序列号隔离与 `SystemClipboardPort::read()` 守卫回归测试。
//!
//! @author kongweiguang

#![cfg(feature = "desktop")]

use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::{
    ClipboardBackend, InfraError, MemoryClipboardBackend, SystemClipboardPort,
    record_virtual_clipboard_sequence,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 显式开启 `is_own_virtual_sequence` 的隔离测试后端，用于模拟真实 OS 后端报告自有虚拟文件序列。
struct OwnVirtualSeqBackend {
    inner: MemoryClipboardBackend,
    own_virtual_seq: AtomicU64,
}

impl OwnVirtualSeqBackend {
    fn new(own_seq: u64) -> Self {
        Self {
            inner: MemoryClipboardBackend::new(),
            own_virtual_seq: AtomicU64::new(own_seq),
        }
    }
}

impl ClipboardBackend for OwnVirtualSeqBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.inner.read_raw()
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.inner.write_raw(payload)
    }

    fn change_sequence(&self) -> Option<u64> {
        self.inner.change_sequence()
    }

    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        self.inner.read_files_raw()
    }

    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        self.inner.write_files_raw(paths)
    }

    fn is_privacy_marked(&self) -> bool {
        self.inner.is_privacy_marked()
    }

    fn has_non_empty_non_payload_format(&self) -> bool {
        self.inner.has_non_empty_non_payload_format()
    }

    fn is_virtual_clipboard_origin(&self) -> bool {
        self.inner.is_virtual_clipboard_origin()
    }

    fn is_own_virtual_sequence(&self, seq: u64) -> bool {
        seq == self.own_virtual_seq.load(Ordering::Acquire)
    }
}

/// 验证默认 `ClipboardBackend`（如 `MemoryClipboardBackend`）不会被进程全局真实 OS 虚拟序列历史污染。
#[tokio::test]
async fn isolated_mock_backend_ignores_global_virtual_sequence_history() -> TestResult {
    const GLOBAL_SEQ_TEXT: u64 = 0x55AA_0000_0001;
    const GLOBAL_SEQ_FILES: u64 = 0x55AA_0000_0002;

    record_virtual_clipboard_sequence(GLOBAL_SEQ_TEXT);
    record_virtual_clipboard_sequence(GLOBAL_SEQ_FILES);

    let backend = Arc::new(MemoryClipboardBackend::new());
    assert!(!backend.is_own_virtual_sequence(GLOBAL_SEQ_TEXT));
    assert!(!backend.is_own_virtual_sequence(GLOBAL_SEQ_FILES));

    let port = SystemClipboardPort::with_backend(Arc::clone(&backend) as Arc<dyn ClipboardBackend>);

    // 文本轮询不得被全局历史误跳过。
    backend.simulate_change_sequence(GLOBAL_SEQ_TEXT);
    backend.simulate_local_copy(Some(ClipboardPayload::Text("local-text".to_owned())))?;
    let polled = port.poll_changed().await?;
    assert_eq!(
        polled,
        Some(ClipboardPayload::Text("local-text".to_owned()))
    );

    // 文件列表轮询同样不得被全局历史误跳过。
    let files = vec![PathBuf::from("C:/tmp/demo.txt")];
    backend.simulate_change_sequence(GLOBAL_SEQ_FILES);
    backend.simulate_local_file_copy(files.clone())?;
    let polled_files = port.poll_changed_files()?;
    assert_eq!(polled_files, Some(files));
    Ok(())
}

/// 验证 `SystemClipboardPort::read()`（`deduplicate_local = false`）仍严格遵守
/// per-port `note_external_clipboard_write(Some(seq))` 与显式开启的 `is_own_virtual_sequence(seq)`，
/// 且不消费共享 `last_polled_seq` 游标。
#[tokio::test]
async fn read_without_dedup_still_honors_per_port_and_backend_virtual_guards() -> TestResult {
    const PER_PORT_SEQ: u64 = 0x55AA_0000_0100;
    const BACKEND_OWN_SEQ: u64 = 0x55AA_0000_0200;

    // 1. per-port `note_external_clipboard_write(Some(seq))` 在 `read()` 下必须拦截同代内容。
    let mem_backend = Arc::new(MemoryClipboardBackend::new());
    let mem_port =
        SystemClipboardPort::with_backend(Arc::clone(&mem_backend) as Arc<dyn ClipboardBackend>);
    mem_port.note_external_clipboard_write(Some(PER_PORT_SEQ));
    mem_backend.simulate_change_sequence(PER_PORT_SEQ);
    mem_backend.simulate_local_copy(Some(ClipboardPayload::Text("virtual-echo".to_owned())))?;
    assert_eq!(mem_port.read().await?, None);

    // 序列推进到真实新复制后，`read()` 正常产出且不得修改共享轮询游标。
    mem_backend.simulate_change_sequence(PER_PORT_SEQ + 1);
    mem_backend.simulate_local_copy(Some(ClipboardPayload::Text("real-copy".to_owned())))?;
    assert_eq!(
        mem_port.read().await?,
        Some(ClipboardPayload::Text("real-copy".to_owned()))
    );
    assert_eq!(mem_port.peek_last_polled_sequence(), Some(PER_PORT_SEQ));

    // 2. 后端显式覆盖 `is_own_virtual_sequence(seq)` 时，`read()` 未经 `note_external_clipboard_write` 也必须拦截。
    let own_backend = Arc::new(OwnVirtualSeqBackend::new(BACKEND_OWN_SEQ));
    let own_port =
        SystemClipboardPort::with_backend(Arc::clone(&own_backend) as Arc<dyn ClipboardBackend>);
    own_backend.inner.simulate_change_sequence(BACKEND_OWN_SEQ);
    own_backend
        .inner
        .simulate_local_copy(Some(ClipboardPayload::Text("backend-virtual".to_owned())))?;
    assert_eq!(own_port.read().await?, None);
    assert_eq!(own_port.peek_last_polled_sequence(), None);

    own_backend
        .inner
        .simulate_change_sequence(BACKEND_OWN_SEQ + 1);
    own_backend
        .inner
        .simulate_local_copy(Some(ClipboardPayload::Text("next-real-copy".to_owned())))?;
    assert_eq!(
        own_port.read().await?,
        Some(ClipboardPayload::Text("next-real-copy".to_owned()))
    );
    assert_eq!(own_port.peek_last_polled_sequence(), None);
    Ok(())
}
