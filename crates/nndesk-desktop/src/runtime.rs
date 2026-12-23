//! NNDesk 桌面端唯一组合根（`DesktopRuntime`）：
//! 统一装配存储、加密身份、账号云同步、Iroh 传输、硬件编解码探针、
//! 被控端宿主服务、主控端单连接多屏会话管理器、文件传输追踪器、端口映射与持久化 PTY 池。
//!
//! @author kongweiguang

#[path = "runtime_bootstrap.rs"]
mod bootstrap;
#[path = "runtime_hw_codec.rs"]
mod hw_codec;
#[path = "runtime_lightweight.rs"]
mod lightweight;
#[path = "service_host_codec.rs"]
pub mod service_host_codec;
#[path = "runtime_session_address.rs"]
mod session_address;
#[path = "runtime_sessions.rs"]
mod sessions;
#[path = "runtime_types.rs"]
mod types;

pub use bootstrap::{LoadedVaultServiceSecrets, load_vault_service_secrets};
pub(crate) use types::PendingSettingsSave;
pub use types::{
    WindowCommand, map_ui_assist_auth_mode, primary_local_display_spec,
    resolve_launch_auth_strategy, select_auth_method_for_challenge,
};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::{Receiver, Sender, unbounded};
use nndesk_application::{
    AppError, DefaultHostAuthVerifier, DeviceDirectoryService, FileTransferService,
    HostSessionConfig, HostSessionOrchestrator, PortForwardService, TokioTaskExecutor,
    ports::{
        media::DisplayInfo,
        storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore},
        system::{PlatformPermissionPort, WakeOnLanPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{Device, DeviceId, EndpointIdentity};
use nndesk_infrastructure::{
    DataDirLayout, DriverHealthReport, EncryptedSecretVault, LocalSealedKeyFileProvider,
    NodeIdentityStore, SqliteDeviceRepository, SystemClipboardPort, TomlSettingsStore,
    UdpWakeOnLanPort, UnattendedPasswordStore, create_permission_checker,
};
use nndesk_media::{CaptureFactory, CodecProbeReport};
use nndesk_transport::IrohTransportEndpoint;
use nndesk_ui::{HardwareCodecStatusSnapshot, HostServiceStatusSnapshot, PeripheralDriverSnapshot};
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

use bootstrap::{
    ServiceHostBootstrapArgs, build_startup_endpoint_config, connect_service_host_and_select_seed,
    init_transfer_and_port_forward, probe_drivers_and_apply_host_capabilities,
};

use crate::{
    account_sync::{AccountSyncInit, AccountSyncManager},
    desktop_prefs::DesktopPrefsManager,
    port_forward_runtime::PortForwardRuntime,
    service_host_client::ServiceHostClient,
    shared_peer::{current_device_os, display_infos_to_descriptors, resolve_effective_device_name},
    transfer_manager::TransferManager,
    viewer_session::LiveViewerSession,
};

pub(crate) const VIEWER_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";
/// 系统服务委派模式下桌面端作为独立主控端使用的持久化 Ed25519 种子键名（避免与系统服务复用同一 `EndpointId`）。
pub const VIEWER_IDENTITY_SEED_VAULT_KEY: &str = "nndesk/identity/viewer-ed25519-seed/v1";

/// 非本账号设备无人值守密码在加密 Vault 中的键名（按对方 endpoint_id 索引，
/// 密码明文只进 Vault 密文，绝不落普通 JSON/SQLite 明文字段）。
pub fn device_credential_vault_key(endpoint_id: &str) -> String {
    format!("nndesk/device-credential/v1/{endpoint_id}")
}

/// 别名接管/endpoint 变更时迁移已保存无人值守密码：新 endpoint 已有保存值则以新为准，
/// 旧键随后删除不留孤儿；新键写入失败时保留旧键不丢密码。明文只在 Vault 密文间搬运。
pub(crate) async fn migrate_device_credential(
    vault: &EncryptedSecretVault,
    old_endpoint_id: &str,
    new_endpoint_id: &str,
) {
    if old_endpoint_id == new_endpoint_id {
        return;
    }
    let old_key = device_credential_vault_key(old_endpoint_id);
    let new_key = device_credential_vault_key(new_endpoint_id);
    let Ok(Some(raw)) = vault.load_secret(&old_key).await else {
        return;
    };
    let new_exists = matches!(vault.load_secret(&new_key).await, Ok(Some(_)));
    if !new_exists && vault.store_secret(&new_key, &raw).await.is_err() {
        tracing::warn!("迁移已保存设备密码到新 endpoint 失败，保留旧键待下次同步重试");
        return;
    }
    let _ = vault.delete_secret(&old_key).await;
}

/// 未打开远程桌面窗口时按设备缓存的免视频轻量 Plane 0+3 连接句柄。
pub(crate) struct CachedFileTransport {
    pub(crate) generation: u64,
    pub(crate) device_id: DeviceId,
    pub(crate) transport: Arc<dyn PeerTransport>,
    pub(crate) cancel: CancellationToken,
}

/// 桌面端唯一组合根：持有全部六层真实适配实例、共享执行器与活跃主控会话注册表。
pub struct DesktopRuntime {
    pub layout: DataDirLayout,
    pub runtime_handle: tokio::runtime::Handle,
    pub executor: Arc<TokioTaskExecutor>,
    pub(crate) isolated_env: bool,
    pub(crate) codec_report: RwLock<CodecProbeReport>,
    pub(crate) hardware_codec_status: Mutex<HardwareCodecStatusSnapshot>,
    pub displays: RwLock<Vec<DisplayInfo>>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub vault: Arc<EncryptedSecretVault>,
    pub identity_store: NodeIdentityStore,
    pub password_store: UnattendedPasswordStore,
    pub prefs: Arc<DesktopPrefsManager>,
    pub permission_checker: Arc<dyn PlatformPermissionPort>,
    pub clipboard: Arc<SystemClipboardPort>,
    pub wol: Arc<UdpWakeOnLanPort>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub directory: Arc<DeviceDirectoryService>,
    pub file_transfer: Arc<FileTransferService>,
    pub transfer_manager: Arc<TransferManager>,
    pub port_forward: Arc<PortForwardService>,
    pub port_forward_runtime: Arc<PortForwardRuntime>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    /// 本机被控身份（由 host_seed 推导，服务未运行时供改 ID/票据使用，桌面不以此上线）。
    pub host_endpoint_id: EndpointIdentity,
    pub service_host: Option<Arc<ServiceHostClient>>,
    pub account_sync: Arc<AccountSyncManager>,
    allow_file_transfer: Arc<AtomicBool>,
    pub(super) cached_settings: Arc<Mutex<AppSettings>>,
    /// 串行化 GUI 与后台设置持久化，避免并发 `save_if_revision_matches` 乱序竞态与假冲突。
    pub(super) settings_save_lock: Arc<tokio::sync::Mutex<()>>,
    /// 按提交顺序保存待落盘草稿的 FIFO 队列，确保连续修改按提交先后逐修订落盘。
    pub(super) settings_save_queue: Arc<Mutex<VecDeque<types::PendingSettingsSave>>>,
    /// 串行化无人值守密码写入/清除与关联模式偏好更新，防止并发回执覆盖与状态撕裂。
    pub(crate) unattended_password_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) cached_driver_report: Mutex<Option<DriverHealthReport>>,
    pub(crate) cached_peripheral_drivers: Mutex<PeripheralDriverSnapshot>,
    pub(crate) cached_host_service_status: Mutex<HostServiceStatusSnapshot>,
    pub(crate) host_service_status_refreshed_at: Mutex<Instant>,
    pub(crate) cached_devices: RwLock<Vec<Device>>,
    pub(crate) device_refresh_lock: tokio::sync::Mutex<()>,
    pub(crate) devices_refreshed_at: Mutex<Instant>,
    pub(crate) port_forward_owners: Mutex<HashMap<Uuid, DeviceId>>,
    pub(crate) active_transfer_devices: Mutex<HashSet<DeviceId>>,
    pub(crate) viewer_sessions: Mutex<Vec<Arc<LiveViewerSession>>>,
    pub(crate) file_transports: Mutex<HashMap<EndpointIdentity, CachedFileTransport>>,
    pub(crate) file_transport_generation: AtomicU64,
    pub(crate) window_cmd_tx: Sender<WindowCommand>,
    pub(super) window_cmd_rx: Mutex<Option<Receiver<WindowCommand>>>,
}

impl DesktopRuntime {
    /// 启动完整桌面组合根：加载身份、设置、音频端点崩溃自愈、虚拟屏自愈、编解码探针、Iroh 与被控服务。
    pub async fn start(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
    ) -> Result<Arc<Self>, AppError> {
        let isolated_env = loopback_only
            || std::env::var_os(nndesk_infrastructure::CONFIG_ROOT_ENV_VAR)
                .is_some_and(|v| !v.is_empty());
        Self::start_with_isolation(runtime_handle, layout, loopback_only, isolated_env).await
    }

    /// 显式区分「是否仅绑定环回网卡 (`loopback_only`)」与「是否与宿主机 OS Keyring / Windows 服务 /
    /// 云端账号及更新维护隔离 (`isolated_env`)」，杜绝非环回集成测试挂载并污染开发者真实凭据与后台服务。
    pub async fn start_with_isolation(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
        isolated_env: bool,
    ) -> Result<Arc<Self>, AppError> {
        Self::start_with_options(runtime_handle, layout, loopback_only, isolated_env, None).await
    }

    /// 启动测试用桌面组合根并注入预构造的委派服务客户端；
    /// 让依赖内部弱引用的运行期装配与测试委派注入从根源上互不冲突。
    pub async fn start_with_service_host(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
        service_host: Option<Arc<ServiceHostClient>>,
    ) -> Result<Arc<Self>, AppError> {
        let isolated_env = loopback_only
            || std::env::var_os(nndesk_infrastructure::CONFIG_ROOT_ENV_VAR)
                .is_some_and(|v| !v.is_empty());
        Self::start_with_options(
            runtime_handle,
            layout,
            loopback_only,
            isolated_env,
            service_host,
        )
        .await
    }

    async fn start_with_options(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
        isolated_env: bool,
        override_service_host: Option<Arc<ServiceHostClient>>,
    ) -> Result<Arc<Self>, AppError> {
        let startup_started_at = Instant::now();
        let executor = Arc::new(TokioTaskExecutor::new(runtime_handle.clone()));
        let device_repo = Arc::new(SqliteDeviceRepository::open(layout.devices_db_path())?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&layout));
        let mut settings = settings_store.load().await?;
        let effective_name = resolve_effective_device_name(&settings.device_name);
        if settings.revision > 0 && settings.device_name != effective_name {
            let expected_rev = settings.revision;
            settings.device_name = effective_name.clone();
            if let Ok(saved) = settings_store
                .save_if_revision_matches(&settings, expected_rev)
                .await
            {
                settings = saved;
            }
        } else {
            settings.device_name = effective_name;
        }
        let vault = if isolated_env {
            let local_provider = Arc::new(LocalSealedKeyFileProvider::new(
                layout.local_vault_key_path(),
            ));
            Arc::new(EncryptedSecretVault::new(
                layout.vault_path(),
                local_provider,
            ))
        } else {
            Arc::new(EncryptedSecretVault::with_local_key_file(&layout))
        };
        let vault_port: Arc<dyn SecretVault> = vault.clone();
        let identity_store = NodeIdentityStore::new(Arc::clone(&vault_port));
        let password_store = UnattendedPasswordStore::new(Arc::clone(&vault_port));
        // 换机（主板指纹变化）时纯主控种子同步失效，避免克隆配置冒用旧主控身份；
        // 必须在 load_or_create_seed 更新指纹存档之前判定。
        if identity_store.machine_fingerprint_changed().await? {
            vault_port
                .delete_secret(VIEWER_IDENTITY_SEED_VAULT_KEY)
                .await?;
        }
        let host_seed = identity_store.load_or_create_seed().await?;
        let prefs = Arc::new(DesktopPrefsManager::load_with_isolation(
            layout.root(),
            isolated_env,
        ));
        if !isolated_env
            && let Ok(actual) = prefs.is_auto_start_enabled()
            && actual != settings.launch_on_startup
        {
            settings.launch_on_startup = actual;
        }
        let ui_prefs = prefs.ui_preferences();
        let (window_cmd_tx, window_cmd_rx) = unbounded();

        // 启动并行化：硬编解码隔离探针（跨进程子进程 + 显示器枚举）是冷启动最慢的
        // 单项之一，且只依赖 ui_prefs 与数据目录，与后续 Vault 密钥读取、系统服务
        // 管道连接、Iroh endpoint bind 互不依赖。提前 spawn 到阻塞线程池，后面
        // 装配 host_config 前才 await，把探针耗时藏进其余串行装配里。
        let codec_probe_task = {
            let probe_root = layout.root().to_path_buf();
            let hw_user_pref = ui_prefs.hardware_codec_enabled;
            tokio::task::spawn_blocking(move || {
                let outcome = hw_codec::run_runtime_codec_probe(
                    &probe_root,
                    isolated_env,
                    hw_user_pref,
                    false,
                );
                let displays = CaptureFactory::enumerate_displays().unwrap_or_default();
                (outcome, displays)
            })
        };

        let loaded_secrets = bootstrap::load_vault_service_secrets(vault.as_ref()).await;
        let startup_relay_hint = if isolated_env {
            nndesk_transport::CustomRelayHint::default()
        } else {
            crate::account_sync::extract_startup_custom_relay_hint(
                loaded_secrets.account_session_json.as_deref(),
                &settings.relay_policy,
            )
        };

        let host_endpoint_id = nndesk_infrastructure::endpoint_id_from_ed25519_seed(&host_seed)
            .unwrap_or_else(|_| EndpointIdentity::parse("unknown").expect("占位身份可解析"));
        let (detected_service_host, endpoint_seed) =
            connect_service_host_and_select_seed(ServiceHostBootstrapArgs {
                runtime_handle: &runtime_handle,
                isolated_env,
                vault: &vault,
                host_seed,
                settings: &settings,
                ui_prefs: &ui_prefs,
                has_explicit_assist_auth_mode: prefs.has_explicit_assist_auth_mode(),
                has_unattended_secret: loaded_secrets.unattended_secret.is_some(),
                unattended_secret_patch: loaded_secrets.unattended_secret_patch,
                account_session_patch: loaded_secrets.account_session_patch,
                window_cmd_tx: &window_cmd_tx,
            })
            .await?;
        let service_host = override_service_host.or(detected_service_host);

        let permission_checker = create_permission_checker();
        // 电源/虚拟屏/音频端点均归系统服务托管，主界面不再构造与还原，避免误拆服务状态。
        let clipboard = Arc::new(SystemClipboardPort::system());
        let wol = Arc::new(UdpWakeOnLanPort::new());

        let mut ep_config = build_startup_endpoint_config(
            loopback_only,
            *endpoint_seed,
            settings.relay_policy.clone(),
            startup_relay_hint,
            service_host.is_some(),
        );
        ep_config = ep_config.with_relay_auth_token(Some(ui_prefs.server_access_key.clone()));
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let repo_port: Arc<dyn DeviceRepository> = device_repo.clone();
        let wol_port: Option<Arc<dyn WakeOnLanPort>> = Some(wol.clone());
        let directory = Arc::new(DeviceDirectoryService::new(repo_port, wol_port));
        let raw_initial_devices = directory.list_merged_devices().await.unwrap_or_default();

        let bootstrap::TransferAndPortForwardServices {
            file_transfer,
            transfer_manager,
            port_forward,
            pf_owners,
            port_forward_runtime,
        } = init_transfer_and_port_forward(&prefs, &window_cmd_tx);

        // 启动瘦身：编解码探针（跨进程子进程）与显示器枚举不再阻塞窗口，
        // 先以软件编解码报告装配，探针在后台完成后回写 codec_report/状态/显示器
        // 并刷新 UI 快照；连接别人发生在探针完成前也只是先按软件解码协商。
        let codec_report = nndesk_media::software_only_codec_probe_report();
        let initial_hw_codec_status = hw_codec::map_guard_state_to_ui_snapshot(
            &nndesk_media::current_guard_state_snapshot(),
            false,
        );
        let displays: Vec<DisplayInfo> = Vec::new();
        let display_descriptors = display_infos_to_descriptors(&displays);
        // 4:4:4/HDR 需双端能力交集，日志如实记录本机双侧真值，便于定位打不开是哪一侧不支持。
        let preprobed = codec_report.preprobed_format_support.unwrap_or_default();
        info!(
            hw_encoder = codec_report.has_hardware_encoder(),
            hw_decoder = codec_report.has_hardware_decoder(),
            host_yuv444 = preprobed.host_yuv444,
            viewer_yuv444 = preprobed.viewer_yuv444,
            host_hdr10 = preprobed.host_hdr10,
            viewer_hdr10 = preprobed.viewer_hdr10,
            encoders = ?codec_report
                .encoders
                .iter()
                .map(|e| format!("{:?}/{:?}", e.codec, e.backend))
                .collect::<Vec<_>>(),
            decoders = ?codec_report
                .decoders
                .iter()
                .map(|d| format!("{:?}/{:?}", d.codec, d.backend))
                .collect::<Vec<_>>(),
            displays = displays.len(),
            "本机编解码器与显示器能力探测完成"
        );

        let host_config = HostSessionConfig {
            host_name: settings.device_name.clone(),
            host_os: current_device_os(),
            capabilities: codec_report.host_capabilities(),
            displays: display_descriptors,
            default_profile: settings.default_profile.clone(),
        };
        let host_orchestrator = Arc::new(
            HostSessionOrchestrator::new(
                settings.access_policy.clone(),
                host_config,
                Arc::new(DefaultHostAuthVerifier),
                None,
            )?
            .with_clock(Arc::new(Utc::now))
            .with_interactive_desktop(bootstrap::interactive_app_desktop),
        );
        // 驱动健康探测（虚拟屏/虚拟音频/音频端点）同样后置后台，不阻塞首帧；
        // 初始快照为空，探测完成回写缓存并刷新 UI。
        let initial_peripheral_drivers = PeripheralDriverSnapshot::default();
        let initial_driver_report = None;

        let mut has_unattended_secret = false;
        if let Some(secret) = loaded_secrets.unattended_secret {
            host_orchestrator.set_unattended_secret(Some(secret.to_vec()));
            has_unattended_secret = true;
        }
        let derived_ui_auth_mode = bootstrap::resolve_startup_assist_auth_mode(
            prefs.has_explicit_assist_auth_mode(),
            ui_prefs.assist_auth_mode,
            settings.access_policy.allow_unattended,
            has_unattended_secret,
        );
        prefs.set_startup_derived_auth_mode(derived_ui_auth_mode);
        let effective_auth_mode = map_ui_assist_auth_mode(derived_ui_auth_mode);
        host_orchestrator.set_assist_auth_mode(effective_auth_mode);
        host_orchestrator
            .set_keep_virtual_displays_on_disconnect(ui_prefs.keep_virtual_displays_on_disconnect);
        let allow_file_transfer = Arc::new(AtomicBool::new(ui_prefs.allow_assist_file_transfer));
        let cached_settings = Arc::new(Mutex::new(settings.clone()));
        let settings_save_lock = Arc::new(tokio::sync::Mutex::new(()));
        let account_sync = AccountSyncManager::new(AccountSyncInit {
            runtime_handle: runtime_handle.clone(),
            vault: Arc::clone(&vault),
            device_repo: Arc::clone(&device_repo),
            settings_store: Arc::clone(&settings_store),
            cached_settings: Arc::clone(&cached_settings),
            endpoint: Arc::clone(&endpoint),
            host_orchestrator: Arc::clone(&host_orchestrator),
            initial_policy: settings.access_policy.clone(),
            allow_same_account: ui_prefs.allow_same_account_control,
            device_name: settings.device_name.clone(),
            service_host: service_host.clone(),
        })
        .map_err(AppError::Internal)?;
        account_sync.set_server_access_key(Some(&ui_prefs.server_access_key));
        account_sync.set_preferred_server_url(Some(&ui_prefs.server_url));

        // 无论是否处于 `isolated_env`，`self.vault` 均已按当前 `layout` 严格隔离：
        // - 空临时目录中无账号记录时 `restore_saved_session` 立即返回零网络副作用；
        // - 显式登录写入当前 `layout` 加密 Vault 的会话（含测试环回服与自定义 `NNDESK_CONFIG_DIR`）重启后必须正常恢复。
        let sync_restore = Arc::clone(&account_sync);
        runtime_handle.spawn(async move {
            sync_restore.restore_saved_session().await;
            // 未登录（含删配置重开）：查服务端本机老 ID 显示，与实际可连一致。
            sync_restore.refresh_signed_out_local_alias();
        });

        let initial_host_service_status = if isolated_env {
            HostServiceStatusSnapshot::default()
        } else {
            crate::ui_bridge::probe_host_service_snapshot(service_host.is_some())
        };

        let rt = Arc::new(Self {
            layout,
            runtime_handle,
            executor,
            isolated_env,
            codec_report: RwLock::new(codec_report),
            hardware_codec_status: Mutex::new(initial_hw_codec_status),
            displays: RwLock::new(displays),
            device_repo,
            settings_store,
            vault,
            identity_store,
            password_store,
            prefs,
            permission_checker,
            clipboard,
            wol,
            endpoint,
            directory,
            file_transfer,
            transfer_manager,
            port_forward,
            port_forward_runtime,
            host_orchestrator,
            host_endpoint_id,
            service_host,
            account_sync,
            allow_file_transfer,
            cached_settings,
            settings_save_lock,
            settings_save_queue: Arc::new(Mutex::new(VecDeque::new())),
            unattended_password_lock: Arc::new(tokio::sync::Mutex::new(())),
            cached_driver_report: Mutex::new(initial_driver_report),
            cached_peripheral_drivers: Mutex::new(initial_peripheral_drivers),
            cached_host_service_status: Mutex::new(initial_host_service_status),
            host_service_status_refreshed_at: Mutex::new(Instant::now()),
            cached_devices: RwLock::new(Vec::new()),
            device_refresh_lock: tokio::sync::Mutex::new(()),
            devices_refreshed_at: Mutex::new(Instant::now()),
            port_forward_owners: Mutex::new(pf_owners),
            active_transfer_devices: Mutex::new(HashSet::new()),
            viewer_sessions: Mutex::new(Vec::new()),
            file_transports: Mutex::new(HashMap::new()),
            file_transport_generation: AtomicU64::new(1),
            window_cmd_tx,
            window_cmd_rx: Mutex::new(Some(window_cmd_rx)),
        });
        info!(
            elapsed_ms = startup_started_at.elapsed().as_millis() as u64,
            "桌面组合根装配完成（窗口打开前串行段，编解码/驱动探测已后置后台）"
        );
        // 后台回写编解码探针与显示器枚举结果，不阻塞窗口首帧。
        {
            let rt_bg = Arc::clone(&rt);
            rt.runtime_handle.spawn(async move {
                if let Ok((outcome, displays)) = codec_probe_task.await {
                    let preprobed = outcome.report.preprobed_format_support.unwrap_or_default();
                    info!(
                        hw_encoder = outcome.report.has_hardware_encoder(),
                        hw_decoder = outcome.report.has_hardware_decoder(),
                        host_yuv444 = preprobed.host_yuv444,
                        viewer_yuv444 = preprobed.viewer_yuv444,
                        displays = displays.len(),
                        "后台编解码器与显示器能力探测完成"
                    );
                    let host_caps = outcome.report.host_capabilities();
                    *rt_bg
                        .codec_report
                        .write()
                        .unwrap_or_else(|p| p.into_inner()) = outcome.report;
                    *rt_bg
                        .hardware_codec_status
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) =
                        hw_codec::map_guard_state_to_ui_snapshot(
                            &outcome.guard_state,
                            outcome.freshly_tripped_fault,
                        );
                    *rt_bg.displays.write().unwrap_or_else(|p| p.into_inner()) = displays;
                    rt_bg.host_orchestrator.update_host_capabilities(host_caps);
                    let _ = rt_bg
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
            });
        }
        // 后台驱动健康探测回写缓存，不阻塞首帧。
        if !isolated_env {
            let rt_bg = Arc::clone(&rt);
            let ui_prefs_bg = ui_prefs.clone();
            rt.runtime_handle.spawn(async move {
                let power_control = nndesk_infrastructure::create_host_power_control();
                let (drivers, report) = probe_drivers_and_apply_host_capabilities(
                    &ui_prefs_bg,
                    &power_control,
                    &rt_bg.permission_checker,
                    &rt_bg.host_orchestrator,
                )
                .await;
                *rt_bg
                    .cached_peripheral_drivers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = drivers;
                *rt_bg
                    .cached_driver_report
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = report;
                let _ = rt_bg
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
        }
        rt.set_cached_devices(raw_initial_devices);
        if !isolated_env {
            rt.spawn_other_devices_status_refresh();
        }
        Ok(rt)
    }
}
