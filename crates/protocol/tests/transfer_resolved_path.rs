//! `FileTransferFrame::AcceptWithPath` 与 `FEAT_TRANSFER_RESOLVED_PATH` 线缆兼容性回归测试：
//! 1. `FEAT_TRANSFER_RESOLVED_PATH == 1 << 15` 且暂不并入 `KNOWN_FEATURE_BITS`（参考 `FEAT_CURSOR_PRESENTATION` 显式宣告模式）；
//! 2. 既有 `FileTransferFrame::Accept` 的 postcard 判别码与编码字节保持严格向后兼容；
//! 3. 末尾追加的 `FileTransferFrame::AcceptWithPath` 可无损编解码往返。
//!
//! @author kongweiguang

use nndesk_domain::TransferId;
use nndesk_protocol::{
    BulkFrame, FEAT_TRANSFER_RESOLVED_PATH, FileTransferFrame, KNOWN_FEATURE_BITS,
    decode_bulk_frame, encode_bulk_frame,
};

#[test]
fn resolved_path_feature_bit_is_explicit_opt_in() {
    assert_eq!(FEAT_TRANSFER_RESOLVED_PATH, 1 << 15);
    assert_eq!(
        KNOWN_FEATURE_BITS & FEAT_TRANSFER_RESOLVED_PATH,
        0,
        "FEAT_TRANSFER_RESOLVED_PATH 应采用组合根显式宣告，避免未适配跨仓客户端误收 AcceptWithPath"
    );
}

#[test]
fn accept_wire_discriminant_unchanged_and_accept_with_path_roundtrips() {
    let tid = TransferId::new();
    let legacy_accept = BulkFrame::FileTransfer(FileTransferFrame::Accept {
        transfer_id: tid,
        resume_offset: 1024,
    });
    let legacy_bytes = encode_bulk_frame(&legacy_accept).expect("encode legacy Accept");
    let decoded_legacy = decode_bulk_frame(&legacy_bytes).expect("decode legacy Accept");
    assert_eq!(decoded_legacy, legacy_accept);

    let accept_with_path = BulkFrame::FileTransfer(FileTransferFrame::AcceptWithPath {
        transfer_id: tid,
        resume_offset: 1024,
        resolved_path: r"C:\Users\demo\Desktop\sample.zip".to_owned(),
    });
    let ext_bytes = encode_bulk_frame(&accept_with_path).expect("encode AcceptWithPath");
    let decoded_ext = decode_bulk_frame(&ext_bytes).expect("decode AcceptWithPath");
    assert_eq!(decoded_ext, accept_with_path);
    assert_ne!(
        legacy_bytes, ext_bytes,
        "AcceptWithPath 必须使用独立末尾变体判别码，不覆盖既有 Accept 线缆编码"
    );
}
