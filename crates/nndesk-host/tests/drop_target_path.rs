//! 无头被控端拖拽落点标记解析与 Windows 扩展路径前缀剥离回归测试。
//!
//! @author kongweiguang

use std::path::Path;

use nndesk_host::file_transfer_io::{format_resolved_path, parse_drop_target_remote_path};

#[test]
fn strips_windows_verbatim_prefix_for_display_and_copy() {
    assert_eq!(
        format_resolved_path(Path::new(r"\\?\C:\Users\demo\Desktop\a.exe")),
        r"C:\Users\demo\Desktop\a.exe"
    );
    assert_eq!(
        format_resolved_path(Path::new(r"\\?\UNC\server\share\a.exe")),
        r"\\server\share\a.exe"
    );
    assert_eq!(
        format_resolved_path(Path::new(r"C:\Users\demo\Downloads\a.exe")),
        r"C:\Users\demo\Downloads\a.exe"
    );
}

#[test]
fn parses_valid_drop_target_marker_with_and_without_rel() {
    assert_eq!(
        parse_drop_target_remote_path("/@drop/0/32604/15659"),
        Some((0, 32604, 15659))
    );
    assert_eq!(
        parse_drop_target_remote_path("  /@drop/1/100/200/@rel/sub/dir  "),
        Some((1, 100, 200))
    );
}

#[test]
fn rejects_invalid_drop_target_markers() {
    assert_eq!(parse_drop_target_remote_path("/incoming/"), None);
    assert_eq!(parse_drop_target_remote_path("/@drop/0/32604"), None);
    assert_eq!(parse_drop_target_remote_path("/@drop/x/1/2"), None);
    assert_eq!(
        parse_drop_target_remote_path("C:\\Users\\demo\\Downloads"),
        None
    );
}
