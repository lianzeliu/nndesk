//! 无人值守密码写入/清除的服务强确认、本地可回滚持久化与最终操作回执。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::storage::SecretVault;
use nndesk_infrastructure::UNATTENDED_PASSWORD_HASH_KEY;
use tracing::warn;
use zeroize::Zeroizing;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, WindowCommand},
    session_bridge::is_real_gui_thread,
};

/// 本地两类凭据的原始密文快照；恢复时无需重新计算 Argon2，也不接触明文旧密码。
struct LocalCredentialCheckpoint {
    password_hash: Option<Zeroizing<Vec<u8>>>,
    challenge_secret: Option<Zeroizing<Vec<u8>>>,
}

/// 从本地凭据检查点推导服务侧回滚补丁（非空挑战密钥转为 `Set`，无密钥或空密钥转为 `Clear`），
/// 防止启动期 Vault 读取异常使 `ServiceHostClient` 记忆为 `Unchanged` 时在失败回滚后残留新密码。
fn checkpoint_secret_patch(
    checkpoint: &LocalCredentialCheckpoint,
) -> nndesk_infrastructure::PatchValue<String> {
    match checkpoint
        .challenge_secret
        .as_ref()
        .filter(|sec| !sec.is_empty())
    {
        Some(sec) => nndesk_infrastructure::PatchValue::Set(
            nndesk_infrastructure::encode_host_secret_b64(sec.as_slice()),
        ),
        None => nndesk_infrastructure::PatchValue::Clear,
    }
}

/// 在任何写入前读取旧凭据，读取失败即中止事务，避免无法回滚的盲写。
async fn capture_local_checkpoint(
    runtime: &DesktopRuntime,
) -> Result<LocalCredentialCheckpoint, String> {
    let password_hash = runtime
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .map_err(|err| format!("读取旧无人值守密码哈希失败：{err}"))?
        .map(Zeroizing::new);
    let challenge_secret = runtime
        .vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
        .map_err(|err| format!("读取旧无人值守挑战密钥失败：{err}"))?
        .map(Zeroizing::new);
    Ok(LocalCredentialCheckpoint {
        password_hash,
        challenge_secret,
    })
}

/// 按原样恢复一个 Vault 键；None 表示该键在事务前不存在。
async fn restore_vault_value(
    runtime: &DesktopRuntime,
    key: &str,
    value: Option<&[u8]>,
) -> Result<(), String> {
    match value {
        Some(value) => runtime.vault.store_secret(key, value).await,
        None => runtime.vault.delete_secret(key).await,
    }
    .map_err(|err| err.to_string())
}

/// 尽力恢复两个本地键，即使第一项失败也继续恢复另一项，错误中明确保留恢复失败事实。
async fn restore_local_checkpoint(
    runtime: &DesktopRuntime,
    checkpoint: &LocalCredentialCheckpoint,
) -> Result<(), String> {
    let hash_result = restore_vault_value(
        runtime,
        UNATTENDED_PASSWORD_HASH_KEY,
        checkpoint
            .password_hash
            .as_ref()
            .map(|value| value.as_slice()),
    )
    .await;
    let challenge_result = restore_vault_value(
        runtime,
        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
        checkpoint
            .challenge_secret
            .as_ref()
            .map(|value| value.as_slice()),
    )
    .await;
    match (hash_result, challenge_result) {
        (Ok(()), Ok(())) => Ok(()),
        (hash, challenge) => {
            let mut errors = Vec::new();
            if let Err(err) = hash {
                errors.push(format!("密码哈希：{err}"));
            }
            if let Err(err) = challenge {
                errors.push(format!("挑战密钥：{err}"));
            }
            Err(errors.join("；"))
        }
    }
}

/// 在原始错误后追加恢复结果，绝不把恢复失败包装成成功或丢失原始原因。
fn with_restore_result(operation: &str, error: String, restore: Result<(), String>) -> String {
    match restore {
        Ok(()) => format!("{operation}：{error}"),
        Err(restore_error) => format!(
            "{operation}：{error}；旧凭据恢复失败（{restore_error}），请先重试此项，暂勿修改其他设置"
        ),
    }
}

impl DesktopUiBridge {
    /// 兼容旧同步调用入口；GUI 场景由带操作 ID 的新入口接收最终回执。
    pub(super) fn set_unattended_password_impl(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_tracked_impl(0, password)
            .map(|_| ())
    }

    /// 带操作 ID 执行密码写入/清除；全流程受 `unattended_password_lock` 串行保护，服务强确认后提交状态。
    pub(super) fn set_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.execute_unattended_password_op(operation_id, password)
    }

    /// 带操作 ID 清除无人值守密码；验证方式固定两者均可，临时验证码仍可用。
    pub(super) fn clear_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
    ) -> Result<bool, String> {
        self.execute_unattended_password_op(operation_id, "")
    }

    /// 统一执行无人值守密码设置与清除（验证方式固定两者均可）：
    /// 1. 持 `unattended_password_lock` 串行保护全部 Vault 与服务 IPC 读写；
    /// 2. 本地凭据先可回滚暂存，服务强确认成功后才提交运行期状态；
    /// 3. 本地 Vault 修改由独立 Task 拥有，正向超时必须先等待该 Task settle 再恢复检查点；
    /// 4. 仅对正向操作施加 `tokio::time::timeout_at` 截止时间，回滚放在截止包裹之外，
    ///    确保任何正向超时或失败时旧状态回滚都能完整执行完毕而不会中途被丢弃。
    fn execute_unattended_password_op(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);
        self.execute_unattended_password_op_with_budget(operation_id, password, OPERATION_TIMEOUT)
    }

    /// 带显式正向操作超时预算的无人值守密码事务执行器（供生产默认 20s 预算与超时回滚回归测试共用）。
    pub fn execute_unattended_password_op_with_budget(
        &self,
        operation_id: u64,
        password: &str,
        operation_timeout: Duration,
    ) -> Result<bool, String> {
        let trimmed = password.trim().to_owned();
        if !trimmed.is_empty() && trimmed.chars().count() < 6 {
            return Err("无人值守密码长度至少需要 6 位".to_owned());
        }
        let cleared = trimmed.is_empty();
        let rt = Arc::clone(&self.runtime);
        let fut = async move {
            let forward_deadline = tokio::time::Instant::now() + operation_timeout;
            let _op_guard =
                tokio::time::timeout_at(forward_deadline, rt.unattended_password_lock.lock())
                    .await
                    .map_err(|_| "无人值守密码操作超时，请稍后重试".to_owned())?;
            let checkpoint =
                tokio::time::timeout_at(forward_deadline, capture_local_checkpoint(&rt))
                    .await
                    .map_err(|_| "读取旧无人值守凭据超时，请稍后重试".to_owned())??;

            // 本地 Vault 修改交给独立拥有的 Task：超时只停止等待，绝不 drop 正在执行写入的 Future。
            let local_rt = Arc::clone(&rt);
            let local_password = trimmed.clone();
            let mut local_handle = tokio::spawn(async move {
                if cleared {
                    local_rt
                        .password_store
                        .clear_password()
                        .await
                        .map_err(|err| err.to_string())?;
                    local_rt
                        .vault
                        .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                        .await
                        .map_err(|err| err.to_string())?;
                } else {
                    let secret = Zeroizing::new(local_password.as_bytes().to_vec());
                    local_rt
                        .password_store
                        .set_password(&local_password)
                        .await
                        .map_err(|err| err.to_string())?;
                    local_rt
                        .vault
                        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, secret.as_slice())
                        .await
                        .map_err(|err| err.to_string())?;
                }
                Ok::<(), String>(())
            });
            let local_outcome = match tokio::time::timeout_at(forward_deadline, &mut local_handle)
                .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    // 截止外部必须先等本地任务彻底结束，再恢复旧凭据，遏制延迟 Vault 写覆盖回滚。
                    let settled = local_handle.await;
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    let error = match settled {
                        Ok(Ok(())) => "本地安全存储未在限时内响应".to_owned(),
                        Ok(Err(err)) => {
                            format!("本地安全存储未在限时内响应；延迟任务结束时返回：{err}")
                        }
                        Err(err) => format!("本地安全存储未在限时内响应；延迟任务异常结束：{err}"),
                    };
                    return Err(with_restore_result("本地凭据写入超时", error, restore));
                }
            };
            match local_outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    // Task 已正常返回，其内部 Vault 写入均已 settle，可以安全恢复检查点。
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    return Err(with_restore_result("本地凭据写入失败", error, restore));
                }
                Err(join_err) => {
                    // panic/取消同样先取得 Task 最终回执，再执行回滚并显式透传任务失败。
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    return Err(with_restore_result(
                        "本地凭据写入任务异常",
                        format!("本地安全存储任务 panic 或被取消：{join_err}"),
                        restore,
                    ));
                }
            }

            let rollback_secret = checkpoint_secret_patch(&checkpoint);
            if let Some(ref svc) = rt.service_host {
                let patch = if cleared {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
                        assist_auth_mode: Some(nndesk_infrastructure::HostAssistAuthModeDto::Both),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    }
                } else {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(
                            nndesk_infrastructure::encode_host_secret_b64(trimmed.as_bytes()),
                        ),
                        assist_auth_mode: Some(nndesk_infrastructure::HostAssistAuthModeDto::Both),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    }
                };
                let service_result = tokio::time::timeout_at(
                    forward_deadline,
                    svc.update_unattended_config_strong_with_rollback(
                        patch,
                        Some(rollback_secret.clone()),
                    ),
                )
                .await;
                match service_result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result("服务确认失败", error, restore));
                    }
                    Err(_) => {
                        // 超时会取消强确认 Future 并触发其 desired RAII 回滚，再在截止外部完整恢复本地旧值。
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result(
                            "服务确认超时",
                            "后台系统服务未在限时内响应".to_owned(),
                            restore,
                        ));
                    }
                }
            }

            // 只有本地与服务（若存在）均确认后才提交运行期状态；验证方式固定 Both，
            // 清除密码后临时验证码仍可用，未设密码时自然只有临时验证码。
            if cleared {
                rt.host_orchestrator.set_unattended_secret(None);
            } else {
                rt.host_orchestrator
                    .set_unattended_secret(Some(trimmed.as_bytes().to_vec()));
            }
            rt.host_orchestrator
                .set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
            Ok(())
        };
        if is_real_gui_thread() {
            let rt_notify = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let result = fut.await;
                if let Err(err) = &result {
                    warn!("后台保存无人值守密码失败：{err}");
                }
                let _ = rt_notify
                    .window_cmd_tx
                    .send(WindowCommand::UnattendedPasswordResult {
                        operation_id,
                        cleared,
                        result,
                    });
                let _ = rt_notify
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            Ok(false)
        } else {
            let result = await_off_gui(
                &self.runtime.runtime_handle,
                operation_timeout + Duration::from_secs(5),
                fut,
            );
            if operation_id != 0 {
                let _ = self
                    .runtime
                    .window_cmd_tx
                    .send(WindowCommand::UnattendedPasswordResult {
                        operation_id,
                        cleared,
                        result: result.clone(),
                    });
            }
            result.map(|_| true)
        }
    }

    /// 返回本机当前是否已配置无人值守访问密码：委派模式优先读取系统服务快照确认位，否则回退本地编排器密钥状态。
    pub(super) fn unattended_password_configured_impl(&self) -> bool {
        if let Some(ref svc) = self.runtime.service_host
            && let Some(configured) = svc.snapshot().unattended_password_configured
        {
            return configured;
        }
        self.runtime.host_orchestrator.has_unattended_secret()
    }
}
