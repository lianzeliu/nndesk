//! 无人值守密码异步最终回执及内存桥接校验/清除事务外置回归测试。
//!
//! @author kongweiguang

use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::EndpointIdentity;
use nndesk_ui::{
    AssistAuthMode, InMemoryUiBridge, UiAppBridge,
    console::{
        NoticeKind,
        settings_view::security_tab::{
            should_apply_unattended_password_result, unattended_password_result_notice,
        },
    },
};

/// 构造用于验证无人值守密码校验与清除事务的最小内存桥接夹具。
fn make_bridge() -> InMemoryUiBridge {
    let local = EndpointIdentity::parse("nnd1local00001").expect("valid local endpoint");
    InMemoryUiBridge::new(local, Vec::new(), AppSettings::default())
}

#[test]
fn only_matching_pending_operation_can_apply_result() {
    assert!(should_apply_unattended_password_result(Some(7), 7));
    assert!(!should_apply_unattended_password_result(Some(8), 7));
    assert!(!should_apply_unattended_password_result(None, 7));
}

/// 验证保存成功与清除成功各自返回语义明确的完成轻提示。
#[test]
fn successful_write_and_clear_have_distinct_final_notices() {
    let (kind, text) = unattended_password_result_notice(false, &Ok(()));
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "无人值守密码已保存");

    let (kind, text) = unattended_password_result_notice(true, &Ok(()));
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "无人值守密码已清除");
}

/// 验证保存失败保留重试提示，而清除失败仅展示原因且不附带输入保留文案。
#[test]
fn failed_write_and_clear_preserve_actionable_error_and_retry_copy() {
    let (kind, text) = unattended_password_result_notice(false, &Err("Vault 拒绝写入".to_owned()));
    assert_eq!(kind, NoticeKind::Error);
    assert!(text.contains("保存无人值守密码失败"));
    assert!(text.contains("Vault 拒绝写入"));
    assert!(text.contains("保留输入后重试"));

    let (kind, text) = unattended_password_result_notice(true, &Err("旧凭据仍存在".to_owned()));
    assert_eq!(kind, NoticeKind::Error);
    assert_eq!(text, "清除无人值守密码失败：旧凭据仍存在");
    assert!(!text.contains("保留输入后重试"));
}

#[test]
fn timeout_notice_does_not_duplicate_retry_prompt() {
    let (kind, text) = unattended_password_result_notice(
        false,
        &Err("服务确认超时：后台系统服务未在限时内响应".to_owned()),
    );
    assert_eq!(kind, NoticeKind::Error);
    assert_eq!(
        text,
        "保存无人值守密码失败：服务确认超时：后台系统服务未在限时内响应，请保留输入后重试"
    );
    assert_eq!(text.matches("请保留输入后重试").count(), 1);
}

/// 验证内存桥接写入无人值守密码时先裁剪首尾空白再按 Unicode 字符数校验至少 6 位，且空白输入执行清空。
#[test]
fn in_memory_bridge_validates_unattended_password_with_trim_and_char_count() {
    let bridge = make_bridge();
    assert!(!bridge.unattended_password_configured());

    // 不足 6 个 ASCII 字符（含前后空白）必须被裁剪后拒绝
    for invalid in ["12345", "  12345  ", "密码一二三"] {
        let err = bridge
            .set_unattended_password(invalid)
            .expect_err("不足 6 位字符（含多字节字符与空白填充）应被拒绝");
        assert!(err.contains("至少需要 6 位"), "unexpected error: {err}");
        assert!(!bridge.unattended_password_configured());
    }

    // 6 个多字节中文字符按字符数应合法通过
    bridge
        .set_unattended_password("密码一二三四")
        .expect("6 个 Unicode 字符应视为合法密码");
    assert!(bridge.unattended_password_configured());

    // 写入过短密码失败时不得覆盖既有已配置状态
    bridge
        .set_unattended_password("abc")
        .expect_err("过短更新应失败");
    assert!(bridge.unattended_password_configured());

    // 仅含空白的输入视为清空配置
    bridge
        .set_unattended_password("   ")
        .expect("纯空白输入应清空配置");
    assert!(!bridge.unattended_password_configured());

    // 首尾带空白但有效主体满足 6 位仍可保存，空串再次清空
    bridge
        .set_unattended_password("  secret  ")
        .expect("裁剪后满足 6 位应保存成功");
    assert!(bridge.unattended_password_configured());
    bridge.set_unattended_password("").expect("空串应清空配置");
    assert!(!bridge.unattended_password_configured());
}

/// 验证清除无人值守密码后验证方式仍固定两者均可，旧单模式值一律归一化为 Both。
#[test]
fn clear_unattended_password_keeps_both_auth_mode() {
    let bridge = make_bridge();

    for legacy_mode in [
        AssistAuthMode::PinOnly,
        AssistAuthMode::UnattendedOnly,
        AssistAuthMode::Both,
    ] {
        let mut prefs = bridge.ui_preferences();
        prefs.assist_auth_mode = legacy_mode;
        bridge.save_ui_preferences(prefs).expect("保存旧验证模式");
        assert_eq!(
            bridge.ui_preferences().assist_auth_mode,
            AssistAuthMode::Both,
            "旧模式 {legacy_mode:?} 应归一化为 Both"
        );
        assert!(
            bridge
                .set_unattended_password_with_operation(1, "secret12")
                .expect("带操作 ID 写入应成功")
        );
        assert!(bridge.unattended_password_configured());
        assert!(
            bridge
                .clear_unattended_password_with_operation(2)
                .expect("清除事务应同步成功")
        );
        assert!(!bridge.unattended_password_configured());
        assert_eq!(
            bridge.ui_preferences().assist_auth_mode,
            AssistAuthMode::Both,
            "清除密码后不得回退为仅临时验证码"
        );
    }
}
