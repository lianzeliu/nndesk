//! 文件传输队列接收/发送路径展示格式化与内部标记判定回归测试。
//!
//! @author kongweiguang

use nndesk_ui::file_transfer::queue::{format_display_transfer_path, is_internal_transfer_marker};

#[test]
fn formats_internal_drop_and_incoming_markers() {
    assert!(is_internal_transfer_marker("/@drop/0/32604/15659"));
    assert!(is_internal_transfer_marker("/incoming/"));
    assert!(!is_internal_transfer_marker(
        "C:\\Users\\demo\\Desktop\\a.zip"
    ));

    assert_eq!(
        format_display_transfer_path("/@drop/0/32604/15659"),
        "远端落点目录（对端未回传路径）"
    );
    assert_eq!(
        format_display_transfer_path("/@drop/0/32604/15659/@rel/a/b"),
        "远端落点目录/a/b（对端未回传路径）"
    );
    assert_eq!(
        format_display_transfer_path("/incoming/"),
        "远端默认下载目录"
    );
    assert_eq!(
        format_display_transfer_path("/incoming"),
        "远端默认下载目录"
    );
    assert_eq!(
        format_display_transfer_path("/incoming/@rel/sub/dir"),
        "远端默认下载目录/sub/dir"
    );
    assert_eq!(
        format_display_transfer_path("/incoming/file.zip"),
        "远端默认下载目录/file.zip"
    );
    assert_eq!(
        format_display_transfer_path("C:\\Users\\demo\\Desktop"),
        "C:\\Users\\demo\\Desktop"
    );
    assert_eq!(
        format_display_transfer_path(r"\\?\C:\Users\demo\Desktop\a.exe"),
        r"C:\Users\demo\Desktop\a.exe"
    );
    assert_eq!(
        format_display_transfer_path(r"\\?\UNC\server\share\a.exe"),
        r"\\server\share\a.exe"
    );
}
