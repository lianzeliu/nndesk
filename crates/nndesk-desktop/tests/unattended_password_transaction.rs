//! 无人值守密码事务回归：验证方式固定两者均可，密码设置/清除不再依赖偏好模式落盘。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AssistAuthMode as AppAssistAuthMode, ShutdownDeadline, ports::storage::SecretVault,
};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY},
    ui_bridge::DesktopUiBridge,
};
use nndesk_infrastructure::{DataDirLayout, UNATTENDED_PASSWORD_HASH_KEY};
use nndesk_ui::AssistAuthMode;
use tempfile::tempdir;

/// P1 补充回归：偏好事务已经落盘但尚未固化时被取消（例如截止时间与写盘完成竞态），
/// 必须精确恢复事务前不存在的文件、内存偏好与显式标记，不能留下首次设置的 Both 半态。
#[test]
fn committed_password_preference_fence_cancel_restores_absent_file_and_flags() {
    let temp = tempdir().expect("temp dir");
    let mgr = DesktopPrefsManager::load_with_isolation(temp.path(), true);
    let prefs_path = temp.path().join("ui_preferences.json");
    assert!(!prefs_path.exists());
    assert!(!mgr.has_explicit_assist_auth_mode());

    let fence = mgr.begin_preferences_fence();
    mgr.update_ui_preferences_with_fence(&fence, |prefs| {
        prefs.assist_auth_mode = AssistAuthMode::Both;
    })
    .expect("commit fenced Both preference");
    assert!(prefs_path.exists());
    assert!(mgr.has_explicit_assist_auth_mode());
    assert_eq!(mgr.ui_preferences().assist_auth_mode, AssistAuthMode::Both);

    mgr.cancel_preferences_fence(&fence)
        .expect("cancel committed fence");
    assert!(
        !prefs_path.exists(),
        "事务前不存在的偏好文件不得在取消后残留"
    );
    assert!(!mgr.has_explicit_ui_preferences());
    assert!(!mgr.has_explicit_assist_auth_mode());
    assert_eq!(
        mgr.ui_preferences().assist_auth_mode,
        AssistAuthMode::Both,
        "验证方式固定 Both，取消后仍为 Both"
    );
}

/// P1 unwind 回归：fence mutator panic 后，RAII 守卫必须把 `Writing` 清理为失败终态，
/// 随后的取消调用要立即返回，不能永久等待 `Condvar`，也不能留下可提交的半态。
#[test]
fn preference_fence_panic_unwind_releases_cancellation_without_hanging() {
    let temp = tempdir().expect("temp dir");
    let mgr = Arc::new(DesktopPrefsManager::load_with_isolation(temp.path(), true));
    let fence = mgr.begin_preferences_fence();

    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = mgr.update_ui_preferences_with_fence(&fence, |_| {
            panic!("intentional fence mutator panic");
        });
    }));
    assert!(panic_result.is_err(), "测试必须真实触发 mutator panic");

    // 在独立线程执行取消并设置硬超时：若 Writing 未被 unwind 守卫释放，这里会确定性失败而非整套测试卡死。
    let cancel_mgr = Arc::clone(&mgr);
    let cancel_fence = Arc::clone(&fence);
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
    let cancel_thread = std::thread::spawn(move || {
        let result = cancel_mgr.cancel_preferences_fence(&cancel_fence);
        cancel_tx.send(result).expect("send cancellation result");
    });
    let cancel_result = cancel_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("panic后的偏好事务取消发生死锁");
    cancel_thread.join().expect("join cancellation thread");
    cancel_result.expect("panic清理后的取消应无需回滚且成功返回");
    assert!(
        !temp.path().join("ui_preferences.json").exists(),
        "panic 的 mutator 不得落盘任何偏好"
    );
}

/// 回归：清除密码不再回退验证方式，且不依赖偏好落盘；清除后模式仍固定 Both。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unattended_clear_keeps_both_mode() {
    let temp = tempdir().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    rt.password_store
        .set_password("old-password-123")
        .await
        .expect("seed old password");
    rt.vault
        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, b"old-password-123")
        .await
        .expect("seed old challenge secret");
    rt.host_orchestrator
        .set_unattended_secret(Some(b"old-password-123".to_vec()));

    let bridge = DesktopUiBridge::new(Arc::clone(&rt));
    let op_bridge = Arc::clone(&bridge);
    tokio::task::spawn_blocking(move || {
        op_bridge.execute_unattended_password_op_with_budget(41, "", Duration::from_secs(5))
    })
    .await
    .expect("join clear operation")
    .expect("清除密码应成功");
    assert!(
        rt.vault
            .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
            .await
            .expect("load password hash")
            .is_none(),
        "清除后密码哈希必须删除"
    );
    assert!(!rt.host_orchestrator.has_unattended_secret());
    assert_eq!(
        rt.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::Both,
        "清除密码后不得回退为仅临时验证码"
    );
    assert_eq!(
        rt.prefs.ui_preferences().assist_auth_mode,
        AssistAuthMode::Both
    );
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// 回归：首次设置无人值守密码不依赖偏好文件落盘，偏好路径被占也不影响设置与 Both 生效。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_time_unattended_setup_does_not_depend_on_pref_persistence() {
    let temp = tempdir().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    let prefs_path = temp.path().join("ui_preferences.json");
    if prefs_path.is_dir() {
        std::fs::remove_dir_all(&prefs_path).expect("remove old prefs dir");
    } else if prefs_path.exists() {
        std::fs::remove_file(&prefs_path).expect("remove old prefs file");
    }
    std::fs::create_dir(&prefs_path).expect("block prefs path with directory");

    let bridge = DesktopUiBridge::new(Arc::clone(&rt));
    let op_bridge = Arc::clone(&bridge);
    tokio::task::spawn_blocking(move || {
        op_bridge.execute_unattended_password_op_with_budget(
            42,
            "brand-new-password",
            Duration::from_secs(5),
        )
    })
    .await
    .expect("join first-time setup")
    .expect("首次设置不应依赖偏好落盘");
    assert!(
        rt.vault
            .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
            .await
            .expect("load password hash")
            .is_some()
    );
    assert!(rt.host_orchestrator.has_unattended_secret());
    assert_eq!(
        rt.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::Both
    );
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}
