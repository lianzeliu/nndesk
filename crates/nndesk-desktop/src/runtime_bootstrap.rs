//! 桌面端组合根冷启动辅助模块：系统服务委派接管与主控身份种子选择、
//! 外设驱动/宿主能力矩阵初始化（`runtime` 子模块）。主界面只管设置与连接，
//! 被控只走系统服务，本模块不再装配任何内嵌被控运行时。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;
use nndesk_application::{
    AppError, FileTransferService, HostSessionOrchestrator, PortForwardService,
    ports::{
        storage::{AppSettings, SecretVault},
        system::{HostPowerControlPort, PlatformPermissionPort},
    },
};
use nndesk_domain::{DeviceId, PortMappingRule};
use nndesk_infrastructure::{
    DriverHealthReport, EncryptedSecretVault, HostServiceConfigPatch, NNDESK_SERVICE_NAME,
    encode_host_secret_b64, probe_driver_health, query_windows_service_status,
};
use nndesk_media::{
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{CustomRelayHint, EndpointConfig};
use nndesk_ui::{PeripheralDriverSnapshot, UiExtraPreferences};
use tracing::warn;
use uuid::Uuid;

use super::{UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, VIEWER_IDENTITY_SEED_VAULT_KEY, WindowCommand};
use crate::{
    account_sync::{ACCOUNT_SESSION_VAULT_KEY, decode_stored_account_session_json},
    desktop_prefs::DesktopPrefsManager,
    port_forward_runtime::PortForwardRuntime,
    service_host_client::{ServiceHostClient, map_ui_auth_mode_to_dto},
    transfer_manager::TransferManager,
};

/// 从本地加密 Vault 加载的被控服务敏感凭据快照与三态补丁；
/// 读取异常时保持 `PatchValue::Unchanged` 并记录告警，绝不折叠为 `Clear` 误抹除服务密钥。
pub struct LoadedVaultServiceSecrets {
    pub unattended_secret: Option<zeroize::Zeroizing<Vec<u8>>>,
    pub unattended_secret_patch: nndesk_infrastructure::PatchValue<String>,
    pub account_session_json: Option<String>,
    pub account_session_patch: nndesk_infrastructure::PatchValue<String>,
}

/// 统一读取本地 Vault 中的无人值守密钥与云端账号会话并映射为精确三态补丁。
///
/// 设计原因（A-07 根治）：`load_secret(...).ok().flatten()` 会把 Vault 临时读取或解密异常
/// 折叠成 `None`，再经 `PatchValue::from_clearable` 变成 `Clear` 抹除系统服务密钥；
/// 必须显式区分 `Ok(None)`（`Clear`）与 `Err`（`Unchanged`）。
/// 账号会话复用 `decode_stored_account_session_json`，因此空值与注销墓碑均只产生明确 `Clear`，解码失败则保留服务现值。
pub async fn load_vault_service_secrets(vault: &dyn SecretVault) -> LoadedVaultServiceSecrets {
    let (unattended_secret, unattended_secret_patch) = match vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
    {
        Ok(Some(raw)) if !raw.is_empty() => {
            let sec = zeroize::Zeroizing::new(raw);
            let patch =
                nndesk_infrastructure::PatchValue::Set(encode_host_secret_b64(sec.as_slice()));
            (Some(sec), patch)
        }
        Ok(_) => (None, nndesk_infrastructure::PatchValue::Clear),
        Err(err) => {
            warn!("读取加密 Vault 无人值守密钥失败，保留服务现有密钥不变：{err}");
            (None, nndesk_infrastructure::PatchValue::Unchanged)
        }
    };
    let (account_session_json, account_session_patch) =
        match vault.load_secret(ACCOUNT_SESSION_VAULT_KEY).await {
            Ok(Some(raw)) => match decode_stored_account_session_json(&raw) {
                Ok(Some(text)) => (
                    Some(text.clone()),
                    nndesk_infrastructure::PatchValue::Set(text),
                ),
                Ok(None) => (None, nndesk_infrastructure::PatchValue::Clear),
                Err(err) => {
                    warn!("解码加密 Vault 云端会话失败，保留服务现有会话不变：{err}");
                    (None, nndesk_infrastructure::PatchValue::Unchanged)
                }
            },
            Ok(None) => (None, nndesk_infrastructure::PatchValue::Clear),
            Err(err) => {
                warn!("读取加密 Vault 云端会话失败，保留服务现有会话不变：{err}");
                (None, nndesk_infrastructure::PatchValue::Unchanged)
            }
        };
    LoadedVaultServiceSecrets {
        unattended_secret,
        unattended_secret_patch,
        account_session_json,
        account_session_patch,
    }
}

/// 启动期有效远程协助鉴权模式固定为两者均可（临时验证码 + 无人值守密码）。
///
/// 设计原因：验证方式已取消选择，旧配置的 `pin_only`/`unattended_only` 一律忽略；
/// 未设无人值守密码时自然只有临时验证码可用。入参保留仅为兼容现有调用点签名。
pub(crate) fn resolve_startup_assist_auth_mode(
    _has_explicit_assist_auth_mode: bool,
    _ui_mode: nndesk_ui::AssistAuthMode,
    _allow_unattended: bool,
    _has_unattended_secret: bool,
) -> nndesk_ui::AssistAuthMode {
    nndesk_ui::AssistAuthMode::Both
}

/// 冷启动阶段探测并按需移交后台系统服务身份所需的只读输入上下文。
pub(super) struct ServiceHostBootstrapArgs<'a> {
    pub(super) runtime_handle: &'a tokio::runtime::Handle,
    pub(super) isolated_env: bool,
    pub(super) vault: &'a EncryptedSecretVault,
    pub(super) host_seed: zeroize::Zeroizing<[u8; 32]>,
    pub(super) settings: &'a AppSettings,
    pub(super) ui_prefs: &'a UiExtraPreferences,
    pub(super) has_explicit_assist_auth_mode: bool,
    pub(super) has_unattended_secret: bool,
    pub(super) unattended_secret_patch: nndesk_infrastructure::PatchValue<String>,
    pub(super) account_session_patch: nndesk_infrastructure::PatchValue<String>,
    pub(super) window_cmd_tx: &'a Sender<WindowCommand>,
}

/// Windows 生产环境下探测后台系统服务运行态，按需连接命名管道移交 `host_seed` 并选择当前桌面实例的 P2P 端点种子。
///
/// 设计原因、约束与取舍：
/// - 若 `NNDeskHostService` 已处于 `Running | StartPending`，先平滑移交 `host_seed` 与全套配置给服务（老设备 ID 零变化），
///   桌面端改用独立持久化 `viewer_seed` 绑定纯主控端点，彻底杜绝双监听脑裂；
/// - 隔离目录环境（`isolated_env == true`）下始终使用内嵌 `host_seed` 单进程形态，避免污染宿主机全局服务。
pub(super) async fn connect_service_host_and_select_seed(
    args: ServiceHostBootstrapArgs<'_>,
) -> Result<(Option<Arc<ServiceHostClient>>, zeroize::Zeroizing<[u8; 32]>), AppError> {
    let service_host = if cfg!(windows) && !args.isolated_env {
        let service_active = query_windows_service_status(NNDESK_SERVICE_NAME)
            .map(|state| state.is_active_or_starting())
            .unwrap_or(false);
        if service_active {
            let startup_auth_mode = resolve_startup_assist_auth_mode(
                args.has_explicit_assist_auth_mode,
                args.ui_prefs.assist_auth_mode,
                args.settings.access_policy.allow_unattended,
                args.has_unattended_secret,
            );
            let initial_patch = HostServiceConfigPatch {
                device_name: Some(args.settings.device_name.clone()),
                relay_policy: Some(args.settings.relay_policy.clone()),
                access_policy: Some(args.settings.access_policy.clone()),
                assist_auth_mode: Some(map_ui_auth_mode_to_dto(startup_auth_mode)),
                allow_file_transfer: Some(args.ui_prefs.allow_assist_file_transfer),
                allow_same_account: Some(args.ui_prefs.allow_same_account_control),
                unattended_secret_b64: args.unattended_secret_patch,
                account_session_json: args.account_session_patch,
                server_url: nndesk_infrastructure::PatchValue::from_clearable(
                    Some(args.ui_prefs.server_url.clone()).filter(|url| !url.trim().is_empty()),
                ),
                server_access_key: match Some(args.ui_prefs.server_access_key.clone())
                    .filter(|key| !key.trim().is_empty())
                {
                    // 空密钥不下发 Clear，避免抹掉服务已同步的正确密钥后空连中继刷 denied。
                    Some(key) => nndesk_infrastructure::PatchValue::Set(key),
                    None => nndesk_infrastructure::PatchValue::Unchanged,
                },
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    args.ui_prefs.preferred_virtual_display_driver.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    args.ui_prefs.preferred_virtual_audio_driver.clone(),
                ),
                hardware_codec_enabled: Some(args.ui_prefs.hardware_codec_enabled),
                keep_virtual_displays_on_disconnect: Some(
                    args.ui_prefs.keep_virtual_displays_on_disconnect,
                ),
                config_revision: None,
            };
            Some(
                ServiceHostClient::connect_and_adopt(
                    args.runtime_handle.clone(),
                    *args.host_seed,
                    args.settings.device_name.clone(),
                    initial_patch,
                    args.window_cmd_tx.clone(),
                )
                .await,
            )
        } else {
            None
        }
    } else {
        None
    };

    // 主界面永远使用纯主控种子；host_seed 只移交服务或推导本机被控身份，
    // 服务未运行时桌面也不冒用被控身份上线。
    let endpoint_seed = load_or_create_viewer_seed(args.vault).await?;
    Ok((service_host, endpoint_seed))
}

/// 冷启动仅探测一次外设驱动健康状态，并复用同一份报告同时构建 UI 快照与 `HostSessionOrchestrator` 平台能力矩阵，
/// 消除重复探测与 `PermissionRestricted` 场景下的冷启动/刷新能力位漂移。
pub(super) async fn probe_drivers_and_apply_host_capabilities(
    ui_prefs: &UiExtraPreferences,
    power_control: &Arc<dyn HostPowerControlPort>,
    permission_checker: &Arc<dyn PlatformPermissionPort>,
    host_orchestrator: &HostSessionOrchestrator,
) -> (PeripheralDriverSnapshot, Option<DriverHealthReport>) {
    let init_pref_display = ui_prefs.preferred_virtual_display_driver.clone();
    let init_pref_audio = ui_prefs.preferred_virtual_audio_driver.clone();
    let (initial_peripheral_drivers, initial_driver_report, media_mic_ok, playback_ok, capture_ok) =
        tokio::task::spawn_blocking(move || {
            let report = probe_driver_health();
            let snapshot = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                init_pref_display.as_deref(),
                init_pref_audio.as_deref(),
            );
            (
                snapshot,
                Some(report),
                has_paired_virtual_mic_endpoint(),
                has_audio_playback_endpoint(),
                has_audio_capture_endpoint(),
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                PeripheralDriverSnapshot::default(),
                None,
                false,
                false,
                false,
            )
        });

    let mut platform_caps = power_control.capabilities();
    if let Some(ref report) = initial_driver_report {
        crate::ui_bridge::sync_host_capabilities_from_driver_report(
            &mut platform_caps,
            report,
            media_mic_ok,
            playback_ok,
            capture_ok,
        );
    } else {
        platform_caps.supports_system_audio = capture_ok;
        platform_caps.supports_mic_passthrough = media_mic_ok;
        platform_caps.supports_voice_intercom = playback_ok;
    }
    platform_caps.supports_clipboard = true;
    platform_caps.supports_remote_terminal = false;
    if platform_caps.missing_permissions.is_empty() {
        platform_caps.missing_permissions =
            permission_checker.check_permissions().missing_permissions;
    }
    host_orchestrator.set_platform_capabilities(platform_caps);

    (initial_peripheral_drivers, initial_driver_report)
}

/// 当前进程是否处于 Windows 交互桌面（供编排器交互桌面判定垫片，独立应用已删除）。
pub(super) fn interactive_app_desktop() -> bool {
    cfg!(windows) && crate::virtual_clip_bridge::is_interactive_desktop_session()
}

/// 构造桌面端 Iroh P2P 端点启动配置（服务委派模式下关闭本进程入站监听防双监听脑裂）。
pub(super) fn build_startup_endpoint_config(
    loopback_only: bool,
    endpoint_seed: [u8; 32],
    relay_policy: nndesk_application::ports::transport::RelayPolicy,
    startup_relay_hint: CustomRelayHint,
    is_service_delegated: bool,
) -> EndpointConfig {
    let mut ep_config = if loopback_only {
        EndpointConfig::loopback().with_secret_key(endpoint_seed)
    } else {
        EndpointConfig::default()
            .with_secret_key(endpoint_seed)
            .with_relay_policy(relay_policy)
            .with_custom_relay_hint(startup_relay_hint)
            .with_online_timeout(Duration::from_secs(4))
    };
    // 主界面只做主控：永远不监听入站，被控只走系统服务。
    let _ = is_service_delegated;
    ep_config.accept_incoming = false;
    ep_config
}

/// 冷启动初始化完成的文件传输服务、节流进度追踪器及恢复后的端口映射状态集合。
pub(super) struct TransferAndPortForwardServices {
    pub(super) file_transfer: Arc<FileTransferService>,
    pub(super) transfer_manager: Arc<TransferManager>,
    pub(super) port_forward: Arc<PortForwardService>,
    pub(super) pf_owners: HashMap<Uuid, DeviceId>,
    pub(super) port_forward_runtime: Arc<PortForwardRuntime>,
}

/// 初始化带 80ms 进度节流通知的文件传输管理器，并恢复持久化的端口映射规则与归属表。
pub(super) fn init_transfer_and_port_forward(
    prefs: &DesktopPrefsManager,
    window_cmd_tx: &Sender<WindowCommand>,
) -> TransferAndPortForwardServices {
    let file_transfer = Arc::new(FileTransferService::new());
    let transfer_manager = TransferManager::new(Arc::clone(&file_transfer));
    {
        let tx_transfer = window_cmd_tx.clone();
        let last_notified = Mutex::new(Instant::now() - Duration::from_millis(200));
        transfer_manager.set_on_progress_change(Arc::new(move || {
            let mut guard = last_notified.lock().unwrap_or_else(|p| p.into_inner());
            if guard.elapsed() >= Duration::from_millis(80) {
                *guard = Instant::now();
                let _ = tx_transfer.send(WindowCommand::RefreshTransferSnapshots);
            }
        }));
    }

    let port_forward = Arc::new(PortForwardService::new());
    let mut pf_owners = HashMap::new();
    for persisted in prefs.persisted_port_forward_rules() {
        if let Some(dev_id) = persisted.device_id {
            pf_owners.insert(persisted.rule.id, dev_id);
        }
        let restored = PortMappingRule {
            enabled: false,
            ..persisted.rule
        };
        if let Err(err) = port_forward.upsert_rule(restored) {
            warn!("恢复持久化端口映射规则失败，已跳过：{err}");
        }
    }
    TransferAndPortForwardServices {
        file_transfer,
        transfer_manager,
        port_forward,
        pf_owners,
        port_forward_runtime: Arc::new(PortForwardRuntime::new()),
    }
}

/// 加载或创建桌面端在系统服务委派模式下专用的 32 字节纯主控 Ed25519 种子（独立于被控端 `host_seed`）。
async fn load_or_create_viewer_seed(
    vault: &EncryptedSecretVault,
) -> Result<zeroize::Zeroizing<[u8; 32]>, AppError> {
    if let Ok(Some(raw)) = vault.load_secret(VIEWER_IDENTITY_SEED_VAULT_KEY).await
        && let Ok(existing) = <[u8; 32]>::try_from(raw.as_slice())
    {
        return Ok(zeroize::Zeroizing::new(existing));
    }
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut_slice())
        .map_err(|err| AppError::Internal(format!("生成桌面主控端随机身份种子失败：{err}")))?;
    vault
        .store_secret(VIEWER_IDENTITY_SEED_VAULT_KEY, seed.as_slice())
        .await?;
    Ok(seed)
}
