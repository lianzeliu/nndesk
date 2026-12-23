//! Windows 文件剪贴板 OLE 错误分类、混合格式分流、管道名校验、有界 JSON 编码与命名管道端到端回归测试。
//!
//! @author kongweiguang

use std::path::PathBuf;

use nndesk_infrastructure::platform::clipboard_files::{
    ClipboardFileFallback, HRESULT_CLIPBRD_E_BAD_DATA, HRESULT_CLIPBRD_E_CANT_OPEN,
    HRESULT_DV_E_DVASPECT, HRESULT_DV_E_FORMATETC, HRESULT_DV_E_LINDEX, HRESULT_DV_E_TYMED,
    HRESULT_RPC_E_CHANGED_MODE, MAX_PROBE_RESPONSE_BYTES, OleGetDataDisposition, PROBE_PIPE_PREFIX,
    classify_ole_getdata_hresult, decide_clipboard_file_fallback, encode_probe_paths_bounded,
    validate_probe_pipe_name,
};

#[test]
fn validate_probe_pipe_name_enforces_exact_prefix_and_32_hex_chars() {
    let valid_lower = format!("{PROBE_PIPE_PREFIX}0123456789abcdef0123456789abcdef");
    let valid_upper = format!("{PROBE_PIPE_PREFIX}0123456789ABCDEF0123456789ABCDEF");
    assert!(validate_probe_pipe_name(&valid_lower));
    assert!(validate_probe_pipe_name(&valid_upper));

    let rejected = [
        "",
        r"C:\temp\a.json",
        "0123456789abcdef0123456789abcdef",
        r"\\.\pipe\other-0123456789abcdef0123456789abcdef",
        r"\\.\PIPE\nndesk-vclip-probe-0123456789abcdef0123456789abcdef",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcde",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdef0",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdeg",
        r"\\.\pipe\nndesk-vclip-probe-01234567-89ab-cdef-0123-456789abcdef",
        r"\\.\pipe\nndesk-vclip-probe-../0123456789abcdef0123456789abcde",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdef\extra",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdef ",
        "\\\\.\\pipe\\nndesk-vclip-probe-0123456789abcdef0123456789abcdef\n",
        "\\\\.\\pipe\\nndesk-vclip-probe-0123456789abcdef0123456789abcdef\r",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcde０",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdeé",
        "\\\\.\\pipe\\nndesk-vclip-probe-0123456789abcdef0123456789abcde\0",
    ];
    for candidate in rejected {
        assert!(
            !validate_probe_pipe_name(candidate),
            "非法管道名必须被拒绝：{candidate:?}"
        );
    }
}

#[test]
fn classify_ole_getdata_hresult_distinguishes_confirmed_empty_from_retryable_errors() {
    let unsupported_codes = [
        HRESULT_DV_E_FORMATETC,
        HRESULT_DV_E_TYMED,
        HRESULT_DV_E_DVASPECT,
        HRESULT_DV_E_LINDEX,
    ];
    for code in unsupported_codes {
        assert_eq!(
            classify_ole_getdata_hresult(code, false),
            OleGetDataDisposition::EmptyConfirmed,
            "未宣告 CF_HDROP 且 HRESULT=0x{:08X} 时应确认为空",
            code as u32
        );
        assert_eq!(
            classify_ole_getdata_hresult(code, true),
            OleGetDataDisposition::RetryableError { hr_code: code },
            "系统已宣告 CF_HDROP 却返回 HRESULT=0x{:08X} 时必须报错重试",
            code as u32
        );
    }

    let always_retryable = [
        HRESULT_CLIPBRD_E_CANT_OPEN,
        HRESULT_CLIPBRD_E_BAD_DATA,
        HRESULT_RPC_E_CHANGED_MODE,
        0x8000_4005_u32 as i32,
        0x8007_0005_u32 as i32,
    ];
    for code in always_retryable {
        for hdrop_available in [false, true] {
            assert_eq!(
                classify_ole_getdata_hresult(code, hdrop_available),
                OleGetDataDisposition::RetryableError { hr_code: code },
                "HRESULT=0x{:08X} (avail={hdrop_available}) 必须判定为可重试错误",
                code as u32
            );
        }
    }
}

#[test]
fn encode_probe_paths_bounded_keeps_valid_json_within_limit() {
    assert_eq!(
        encode_probe_paths_bounded(&[], MAX_PROBE_RESPONSE_BYTES),
        b"[]"
    );
    assert!(encode_probe_paths_bounded(&[PathBuf::from("a")], 1).is_empty());
    assert_eq!(
        encode_probe_paths_bounded(&[PathBuf::from("long-path")], 2),
        b"[]"
    );

    let normal = vec![
        PathBuf::from(r#"C:\Users\Alice\Desktop\报告 "最终版"\a\n.pdf"#),
        PathBuf::from(r"D:\Projects\nndesk\README.md"),
    ];
    let encoded_normal = encode_probe_paths_bounded(&normal, MAX_PROBE_RESPONSE_BYTES);
    assert_eq!(
        serde_json::from_slice::<Vec<PathBuf>>(&encoded_normal).expect("valid normal json"),
        normal
    );

    // 精确边界：单条转义后 JSON 恰好占满预算时保留，少 1 字节时回退为空数组 `[]`。
    let escaped = vec![PathBuf::from("a\"\\中\n")];
    let exact_bytes = serde_json::to_vec(&escaped).expect("exact json").len();
    assert_eq!(
        serde_json::from_slice::<Vec<PathBuf>>(&encode_probe_paths_bounded(&escaped, exact_bytes))
            .expect("exact fit"),
        escaped
    );
    assert_eq!(encode_probe_paths_bounded(&escaped, exact_bytes - 1), b"[]");

    let long_segment = "a".repeat(220);
    let huge: Vec<PathBuf> = (0..2000)
        .map(|i| PathBuf::from(format!(r"C:\data\{long_segment}\file_{i:04}.bin")))
        .collect();
    let encoded_huge = encode_probe_paths_bounded(&huge, MAX_PROBE_RESPONSE_BYTES);
    assert!(encoded_huge.len() <= MAX_PROBE_RESPONSE_BYTES);
    let decoded: Vec<PathBuf> =
        serde_json::from_slice(&encoded_huge).expect("截断后仍必须是合法 JSON 数组");
    assert!(!decoded.is_empty());
    assert!(decoded.len() < huge.len());
    assert_eq!(decoded.as_slice(), &huge[..decoded.len()]);
}

#[test]
fn decide_clipboard_file_fallback_handles_mixed_and_plain_text_cases() {
    assert_eq!(
        decide_clipboard_file_fallback(true, false, true),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: true
        }
    );
    assert_eq!(
        decide_clipboard_file_fallback(true, true, true),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: true
        }
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, true, false),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: false
        }
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, true, true),
        ClipboardFileFallback::Skip
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, false, false),
        ClipboardFileFallback::Skip
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, false, true),
        ClipboardFileFallback::Skip
    );
}

#[cfg(windows)]
mod win_probe_tests {
    use std::{
        fs::OpenOptions,
        io::Write,
        path::PathBuf,
        process::{Child, Command},
        thread,
        time::{Duration, Instant},
    };

    use nndesk_infrastructure::platform::clipboard_files::{
        MAX_PROBE_RESPONSE_BYTES, is_clipboard_probe_eligible_for_test,
        run_probe_pipe_exchange_for_test,
    };

    const ENV_PIPE: &str = "NNDESK_VCLIP_TEST_PIPE";
    const ENV_SCENARIO: &str = "NNDESK_VCLIP_TEST_SCENARIO";

    /// 通过重入当前测试二进制执行受控管道客户端场景，避免依赖外部脚本解释器并保持毫秒级时延。
    fn spawn_pipe_child(pipe_name: &str, scenario: &str) -> Child {
        let exe = std::env::current_exe().expect("current test exe");
        Command::new(exe)
            .args([
                "--ignored",
                "--exact",
                "win_probe_tests::probe_pipe_child_entry",
            ])
            .env(ENV_PIPE, pipe_name)
            .env(ENV_SCENARIO, scenario)
            .spawn()
            .expect("spawn pipe child")
    }

    /// 供父测试按环境变量驱动的真实命名管道客户端入口。
    #[test]
    #[ignore = "仅供同文件命名管道端到端测试作为子进程入口调用"]
    fn probe_pipe_child_entry() {
        let scenario = std::env::var(ENV_SCENARIO).expect("scenario env");
        if scenario == "early_exit" {
            std::process::exit(3);
        }
        let pipe_name = std::env::var(ENV_PIPE).expect("pipe env");
        let mut pipe = OpenOptions::new()
            .write(true)
            .open(&pipe_name)
            .expect("open probe pipe");
        match scenario.as_str() {
            "chunked_ok" => {
                let paths = expected_chunked_paths();
                let payload = serde_json::to_vec(&paths).expect("serialize paths");
                assert!(payload.len() > 10 * 1024);
                for chunk in payload.chunks(1024) {
                    pipe.write_all(chunk).expect("write chunk");
                    pipe.flush().expect("flush chunk");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            "nonzero_exit" => {
                let payload = br#"["C:\\ok.txt"]"#;
                pipe.write_all(payload).expect("write payload");
                pipe.flush().expect("flush payload");
                drop(pipe);
                std::process::exit(7);
            }
            "empty" => {
                drop(pipe);
            }
            "fast_ok_exit" => {
                let payload = serde_json::to_vec(&[PathBuf::from(r"C:\fast\ok.txt")])
                    .expect("serialize fast payload");
                pipe.write_all(&payload).expect("write fast payload");
                pipe.flush().expect("flush fast payload");
                drop(pipe);
                std::process::exit(0);
            }
            "invalid_json" => {
                pipe.write_all(b"{not-json").expect("write invalid json");
                pipe.flush().expect("flush invalid json");
            }
            "oversized" => {
                let big = vec![b'a'; MAX_PROBE_RESPONSE_BYTES + 1];
                let _ = pipe.write_all(&big);
                let _ = pipe.flush();
            }
            other => panic!("未知测试场景：{other}"),
        }
    }

    fn expected_chunked_paths() -> Vec<PathBuf> {
        (0..220)
            .map(|i| {
                PathBuf::from(format!(
                    r"C:\Users\Tester\Documents\chunk_dir\item_{i:04}.dat"
                ))
            })
            .collect()
    }

    #[test]
    fn normal_process_is_not_eligible_for_user_token_probe_without_service_flag() {
        assert!(!is_clipboard_probe_eligible_for_test());
    }

    #[test]
    fn pipe_exchange_reads_chunked_valid_json() {
        let result = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "chunked_ok"))
        })
        .expect("chunked json should succeed");
        assert_eq!(result, expected_chunked_paths());
    }

    #[test]
    fn pipe_exchange_returns_fast_when_child_exits_before_connecting() {
        let start = Instant::now();
        let err = run_probe_pipe_exchange_for_test("", Duration::from_millis(2500), |pipe| {
            Ok(spawn_pipe_child(pipe, "early_exit"))
        })
        .expect_err("early exit child must fail");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1200),
            "子进程提前退出不应等满 2500ms，实际耗时 {elapsed:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("连接管道前已退出"),
            "错误原因不符合预期：{msg}"
        );
    }

    #[test]
    fn pipe_exchange_rejects_nonzero_exit_code() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "nonzero_exit"))
        })
        .expect_err("nonzero exit must fail");
        assert!(err.to_string().contains("退出码 7"), "错误原因：{err}");
    }

    #[test]
    fn pipe_exchange_rejects_empty_response() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "empty"))
        })
        .expect_err("empty response must fail");
        assert!(
            err.to_string().contains("未返回有效载荷"),
            "错误原因：{err}"
        );
    }

    #[test]
    fn pipe_exchange_rejects_invalid_json() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "invalid_json"))
        })
        .expect_err("invalid json must fail");
        assert!(err.to_string().contains("JSON"), "错误原因：{err}");
    }

    #[test]
    fn pipe_exchange_reads_fast_write_and_immediate_exit() {
        let result = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "fast_ok_exit"))
        })
        .expect("fast write and immediate exit should succeed");
        assert_eq!(result, vec![PathBuf::from(r"C:\fast\ok.txt")]);
    }

    #[test]
    fn pipe_exchange_rejects_oversized_response() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "oversized"))
        })
        .expect_err("oversized response must fail");
        assert!(err.to_string().contains("256 KiB"), "错误原因：{err}");
    }
}
