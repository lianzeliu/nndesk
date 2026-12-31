//! 双栏文件传输可编辑路径栏归一化、编辑态生命周期与远端服务隔离提示判定回归测试。
//!
//! @author kongweiguang

use chrono::Utc;
use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    bridge::{FsDirectoryListing, InMemoryUiBridge, RemoteFsEntry, RemoteFsEntryKind, UiAppBridge},
    file_transfer::state::{
        FilePaneSide, FilePaneState, is_restricted_service_root_listing,
        normalize_manual_path_input,
    },
};

/// 构造带一台 Windows 测试设备的内存桥接实例，用于路径归一化与目录列举往返验证。
fn make_bridge() -> InMemoryUiBridge {
    let local_ep = EndpointIdentity::parse("nnd1local00001").expect("valid local endpoint");
    let remote_ep = EndpointIdentity::parse("nnd1remote0001").expect("valid remote endpoint");
    let device =
        Device::new("办公台式机", remote_ep, DeviceOs::Windows, Utc::now()).expect("valid device");
    InMemoryUiBridge::new(local_ep, vec![device], Vec::new(), AppSettings::default())
}

/// 构造测试用目录/盘符条目，避免在各用例中重复填满字段。
fn entry(name: &str, path: &str, kind: RemoteFsEntryKind) -> RemoteFsEntry {
    RemoteFsEntry {
        name: name.to_owned(),
        path: path.to_owned(),
        kind,
        size_bytes: 0,
        modified_unix_secs: 0,
    }
}

#[test]
fn normalizes_manual_path_input_without_ui_security_filtering() {
    assert_eq!(normalize_manual_path_input(""), "");
    assert_eq!(normalize_manual_path_input("   \t  "), "");
    assert_eq!(normalize_manual_path_input("\"\""), "");
    assert_eq!(normalize_manual_path_input("  \"   \"  "), "");

    assert_eq!(normalize_manual_path_input("D:"), r"D:\");
    assert_eq!(normalize_manual_path_input("c:"), r"c:\");
    assert_eq!(normalize_manual_path_input("  \"d:\"  "), r"d:\");
    assert_eq!(
        normalize_manual_path_input("  \"C:\\Users\\demo\\Desktop\"  "),
        r"C:\Users\demo\Desktop"
    );

    // 非对称单边引号与单字符引号不得误剥离，嵌套双引号仅剥离最外层。
    assert_eq!(
        normalize_manual_path_input("\"C:\\Users\\demo"),
        "\"C:\\Users\\demo"
    );
    assert_eq!(
        normalize_manual_path_input("C:\\Users\\demo\""),
        "C:\\Users\\demo\""
    );
    assert_eq!(normalize_manual_path_input("\""), "\"");
    assert_eq!(normalize_manual_path_input("\"\"C:\\\"\""), "\"C:\\\"");

    // 相对路径、UNC 与 POSIX 路径必须原样透传给后端校验。
    assert_eq!(normalize_manual_path_input("  ..  "), "..");
    assert_eq!(
        normalize_manual_path_input(r"  \\server\share\dir  "),
        r"\\server\share\dir"
    );
    assert_eq!(normalize_manual_path_input("  /var/log  "), "/var/log");
}

#[test]
fn pane_editing_flag_resets_on_listing_and_keeps_cache_on_error() {
    let mut pane = FilePaneState::new();
    assert!(!pane.editing_path);

    let root_entries = vec![entry(
        "Desktop",
        r"C:\Users\demo\Desktop",
        RemoteFsEntryKind::Directory,
    )];
    pane.apply_listing(
        FsDirectoryListing {
            path: String::new(),
            parent: None,
            entries: root_entries.clone(),
        },
        false,
    );

    // 从根视图手动输入失败路径时，应保留缓存根列表供「返回当前目录」恢复。
    pane.editing_path = true;
    let req_gen = pane.begin_navigation();
    assert!(pane.apply_error_for_generation(req_gen, "路径不存在".to_owned()));
    assert!(pane.is_at_root());
    assert_eq!(pane.entries, root_entries);
    assert_eq!(pane.error.as_deref(), Some("路径不存在"));

    // 导航成功（包括同路径刷新）必须干净退出编辑态。
    pane.editing_path = true;
    pane.apply_listing(
        FsDirectoryListing {
            path: r"C:\Users\demo\Desktop".to_owned(),
            parent: Some(r"C:\Users\demo".to_owned()),
            entries: Vec::new(),
        },
        true,
    );
    assert!(!pane.editing_path);
    assert_eq!(pane.current_path, r"C:\Users\demo\Desktop");

    pane.editing_path = true;
    pane.apply_listing(
        FsDirectoryListing {
            path: r"C:\Users\demo\Desktop".to_owned(),
            parent: Some(r"C:\Users\demo".to_owned()),
            entries: Vec::new(),
        },
        true,
    );
    assert!(!pane.editing_path);
}

#[test]
fn detects_restricted_service_root_listing_strictly() {
    let mut pane = FilePaneState::new();
    let folders_only = vec![
        entry("用户目录", r"C:\Users\demo", RemoteFsEntryKind::Directory),
        entry("公共目录", r"C:\Users\Public", RemoteFsEntryKind::Directory),
    ];
    pane.apply_listing(
        FsDirectoryListing {
            path: String::new(),
            parent: None,
            entries: folders_only.clone(),
        },
        false,
    );

    assert!(is_restricted_service_root_listing(
        FilePaneSide::Remote,
        &pane
    ));
    assert!(!is_restricted_service_root_listing(
        FilePaneSide::Local,
        &pane
    ));

    // 加载中、存在错误、空列表、非根目录或含任意盘符时均不得显示隔离提示。
    pane.loading = true;
    assert!(!is_restricted_service_root_listing(
        FilePaneSide::Remote,
        &pane
    ));
    pane.loading = false;

    pane.error = Some("读取失败".to_owned());
    assert!(!is_restricted_service_root_listing(
        FilePaneSide::Remote,
        &pane
    ));
    pane.error = None;

    pane.entries.clear();
    assert!(!is_restricted_service_root_listing(
        FilePaneSide::Remote,
        &pane
    ));

    pane.entries = folders_only.clone();
    pane.current_path = r"C:\Users\demo".to_owned();
    assert!(!is_restricted_service_root_listing(
        FilePaneSide::Remote,
        &pane
    ));

    pane.current_path.clear();
    pane.entries
        .push(entry("本地磁盘 (C:)", r"C:\", RemoteFsEntryKind::Drive));
    assert!(!is_restricted_service_root_listing(
        FilePaneSide::Remote,
        &pane
    ));
}

#[test]
fn normalized_manual_path_round_trips_with_in_memory_bridge() {
    let bridge = make_bridge();

    let empty = normalize_manual_path_input("  \"\"  ");
    assert!(empty.is_empty());
    let roots = bridge
        .list_local_roots()
        .expect("empty normalized path should map to local roots");
    assert!(!roots.entries.is_empty());

    let drive = normalize_manual_path_input("  \"C:\"  ");
    assert_eq!(drive, r"C:\");
    let drive_listing = bridge
        .list_local_dir(&drive)
        .expect("normalized drive path should list C:\\");
    assert!(drive_listing.entries.iter().any(|e| e.name == "Users"));

    let desktop = normalize_manual_path_input("  \"C:\\Users\\Local\\Desktop\"  ");
    let desktop_listing = bridge
        .list_local_dir(&desktop)
        .expect("quoted desktop path should list entries");
    assert!(
        desktop_listing
            .entries
            .iter()
            .any(|e| e.name == "release-notes.md")
    );

    // 确认相对路径不会被 UI 归一化改写成空根路径，而是原样交给桥接层校验。
    let relative = normalize_manual_path_input("  ..  ");
    assert_eq!(relative, "..");
    assert!(bridge.list_local_dir(&relative).is_err());
}
