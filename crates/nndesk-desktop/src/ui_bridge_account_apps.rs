//! 账号云同步、快速启动远端应用与自更新桥接实现（`ui_bridge` 子模块）：
//! - GPUI 主线程不等待 I/O，应用编辑只发布已提交的设备快照；
//! - 在后台执行器或无头测试线程执行时通过 `sync_channel` 有界等待完成（全文件零 `block_on`）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    ControlMessage, InstalledAppDescriptor,
    ports::{storage::DeviceRepository as _, system::RemoteAppCatalogEntry},
};
use nndesk_domain::{
    AccessMode, Device, DeviceDiscoverySource, DeviceId, QuickAppLaunchMode, QuickLaunchApp,
};
use nndesk_ui::{
    AccountSessionSnapshot, ResolvedCustomId, ServerProbeResult, SessionLaunchRequest,
};
use tracing::warn;
use uuid::Uuid;

#[path = "ui_bridge_app_edit_wait.rs"]
mod app_edit_wait;

use super::{DesktopUiBridge, await_off_gui};
use crate::{runtime::WindowCommand, session_bridge::is_real_gui_thread};

impl DesktopUiBridge {
    pub(super) fn login_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.login(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn register_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.register(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn logout_account_impl(&self) -> Result<(), String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move { sync.logout().await },
        )
    }

    pub(super) fn sync_account_devices_impl(&self) -> Result<usize, String> {
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move {
                let count = rt.account_sync.sync_devices().await?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(count)
            },
        )
    }

    pub(super) fn test_server_connection_impl(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.test_server_connection(&url).await },
        )
    }

    /// 按自定义 ID 向自建服务器解析对端（无需登录，访问密钥由 API 客户端统一带头）。
    pub(super) fn resolve_custom_id_impl(&self, alias: &str) -> Result<ResolvedCustomId, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let server_url = self.runtime.prefs.ui_preferences().server_url;
        let alias = alias.trim().to_owned();
        let resolved = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.resolve_custom_id(&server_url, &alias).await },
        )?;
        Ok(ResolvedCustomId {
            endpoint_id: resolved.endpoint_id,
            name: resolved.name,
            os: resolved.os,
            online: resolved.online,
            relay_url: resolved.relay_url,
            alias: resolved.alias,
        })
    }

    /// 设置本机自定义 ID：登录态 PATCH 服务端，未登录走 bind 接口凭访问密钥绑定。
    pub(super) fn set_custom_alias_impl(
        &self,
        alias: &str,
    ) -> Result<(), nndesk_ui::SetCustomAliasError> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let server_url = self.runtime.prefs.ui_preferences().server_url;
        let alias = alias.trim().to_owned();
        // 服务端登记的是被控端身份（委派模式为系统服务 H），必须传 effective host id，
        // 传桌面主控身份 V 会 PATCH 404、alias 存不进去。
        let host_endpoint_id = self.runtime.effective_host_endpoint_id();
        // await_off_gui 外层错误是 String，内层保留 409 结构化区分。
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move {
                Ok(sync
                    .set_custom_alias(&server_url, &host_endpoint_id, &alias)
                    .await)
            },
        )
        .unwrap_or_else(|err| Err(nndesk_ui::SetCustomAliasError::Other(err)))
    }

    /// 自定义 ID 被占用时凭服务器验证码强制更改，身份同样用被控端 effective host id。
    pub(super) fn force_set_custom_alias_impl(
        &self,
        alias: &str,
        access_key: &str,
    ) -> Result<(), String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let server_url = self.runtime.prefs.ui_preferences().server_url;
        let alias = alias.trim().to_owned();
        let access_key = access_key.trim().to_owned();
        let host_endpoint_id = self.runtime.effective_host_endpoint_id();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move {
                sync.force_set_custom_alias(&server_url, &host_endpoint_id, &alias, &access_key)
                    .await
            },
        )
    }

    /// 把经自定义 ID 连接的对端存入本地「其他设备」地址簿：同 alias（不区分大小写）只留一条，
    /// 已有备注名/收藏保留，仅刷新 endpoint/os/在线态；纯本地保存，不要求同账号、不回写云端。
    pub(super) fn save_custom_alias_device_impl(
        &self,
        resolved: &ResolvedCustomId,
    ) -> Result<(), String> {
        let rt = Arc::clone(&self.runtime);
        let resolved = resolved.clone();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move {
                let ep = nndesk_domain::EndpointIdentity::parse(&resolved.endpoint_id)
                    .map_err(|err| format!("服务端返回的 EndpointId 非法：{err}"))?;
                // 本账号同步集已有该设备：不写入「其他设备」地址簿（不给它打 custom_alias
                // 标记、不改分组），静默跳过；手动保存的提示由 UI 层拦截负责。
                if rt
                    .account_sync
                    .snapshot()
                    .synced_endpoint_ids
                    .iter()
                    .any(|synced| synced == ep.as_str())
                {
                    return Ok(());
                }
                let now = chrono::Utc::now();
                let existing = rt.cached_devices().into_iter().find(|dev| {
                    dev.custom_alias
                        .as_deref()
                        .is_some_and(|alias| alias.eq_ignore_ascii_case(&resolved.alias))
                        || dev.endpoint_id == ep
                });
                let os = crate::server_client::api_to_device_os(&resolved.os);
                let mut dev = match existing {
                    Some(mut dev) => {
                        dev.endpoint_id = ep;
                        dev.os = os;
                        dev
                    }
                    None => {
                        let name = if resolved.name.trim().is_empty() {
                            resolved.alias.clone()
                        } else {
                            resolved.name.clone()
                        };
                        Device::new(name, ep, os, now).map_err(|err| err.to_string())?
                    }
                };
                dev.custom_alias = Some(resolved.alias.clone());
                if resolved.online {
                    dev.mark_online(dev.lan_addresses.clone(), now);
                } else {
                    dev.mark_offline(now);
                }
                rt.device_repo
                    .save_device_details(&dev)
                    .await
                    .map_err(|err| format!("保存自定义 ID 设备失败：{err}"))?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(())
            },
        )
    }

    /// 从本地加密 Vault 读取已保存的非本账号设备无人值守密码（连接成功时由运行时写入）。
    pub(super) fn saved_device_credential_impl(&self, endpoint_id: &str) -> Option<String> {
        let vault = Arc::clone(&self.runtime.vault);
        let key = crate::runtime::device_credential_vault_key(endpoint_id);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                use nndesk_application::ports::storage::SecretVault as _;
                Ok(match vault.load_secret(&key).await {
                    Ok(Some(raw)) => String::from_utf8(raw)
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    _ => None,
                })
            },
        )
        .ok()
        .flatten()
    }

    /// 单选和多选共享认领与提交逻辑，避免 LAN 条目因缺少父行而消失。
    pub(super) fn upsert_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, String> {
        self.batch_add_quick_apps(device_id, app.launch_mode, vec![app])
    }

    /// 没有该行时向调用者返回真实错误，不把缓存中的缺失当作删除成功。
    pub(super) fn remove_quick_app_impl(
        &self,
        device_id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.remove_quick_launch_app(id, app_id).await
        })
    }

    /// 多选按一笔事务处理，非法参数在投递前同步返回，避免无效输入触发设备认领。
    pub fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        for app in &apps {
            if app.launch_mode != mode
                || (mode == QuickAppLaunchMode::StandaloneApp
                    && app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()))
            {
                return Err("应用模式不匹配或缺少远端目录标识".into());
            }
            app.validate().map_err(|err| err.to_string())?;
        }
        self.persist_apps(device_id, async move |directory, id| {
            directory.batch_add_quick_apps(id, apps).await
        })
    }

    /// 拖动只传目标模式及其有序行号，避免搬运旧设备快照。
    pub fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.reorder_quick_apps(id, mode, &ordered_ids).await
        })
    }

    /// 页签切换单独提交，不依赖任何一页已有条目。
    pub fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<(), String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.set_device_last_app_tab(id, tab).await
        })
        .map(|_| ())
    }

    /// 等待锁时允许取消，开始写入后等待实际结果，避免超时后仍悄悄提交。
    fn persist_apps<F, Fut>(&self, device_id: DeviceId, apply: F) -> Result<Device, String>
    where
        F: FnOnce(Arc<nndesk_application::DeviceDirectoryService>, DeviceId) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = Result<Device, nndesk_application::AppError>> + Send + 'static,
    {
        if is_real_gui_thread() {
            return Err("内部安全拦截：禁止在 GPUI 主渲染线程同步等待网络或磁盘 I/O".into());
        }
        let discovered = self
            .runtime
            .resolve_device_record(device_id)
            .filter(|dev| dev.discovery_source == DeviceDiscoverySource::LanMdns);
        let rt = Arc::clone(&self.runtime);
        let work = move |state: Arc<std::sync::atomic::AtomicU8>| async move {
            let _guard = rt.app_edit_lock.lock().await;
            if !app_edit_wait::begin_edit(&state) {
                return Err("等待后台异步操作响应超时".into());
            }
            let id = match discovered {
                Some(device) => rt
                    .directory
                    .ensure_device_persisted(&device)
                    .await
                    .map_err(|err| err.to_string())?,
                None => device_id,
            };
            let updated = apply(rt.directory.clone(), id)
                .await
                .map_err(|err| err.to_string())?;
            let mut cache = rt
                .cached_devices
                .write()
                .unwrap_or_else(|err| err.into_inner());
            if let Some(entry) = cache
                .iter_mut()
                .find(|entry| entry.endpoint_id == updated.endpoint_id)
            {
                entry.id = updated.id;
                entry.discovery_source = updated.discovery_source;
                entry.quick_apps.clone_from(&updated.quick_apps);
                entry.last_app_tab = updated.last_app_tab;
                entry.updated_at = updated.updated_at;
            } else {
                cache.push(updated.clone());
            }
            Ok(updated)
        };
        app_edit_wait::wait_for_edit(&self.runtime.runtime_handle, Duration::from_secs(12), work)
    }

    /// 旧界面继续使用基础描述符，底层仍优先请求增强目录。
    pub(super) fn list_remote_installed_apps_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(self
            .list_remote_apps_v2(device_id)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// 后台执行器负责建链和协议回退，GUI 仅可读取已发布的目录。
    pub fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        if is_real_gui_thread() {
            if let Some(session) = self
                .runtime
                .find_viewer_session_for_effective_device(device_id)
            {
                let cached = session.cached_apps_catalog_v2();
                if !cached.is_empty() {
                    return Ok(cached);
                }
            }
            let light_cached = self.runtime.cached_lightweight_apps_v2(device_id);
            if !light_cached.is_empty() {
                return Ok(light_cached);
            }
            return Err("内部安全拦截：请通过后台异步执行器扫描远端已安装应用列表".to_owned());
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { rt.query_apps_v2(device_id).await },
        )
    }

    /// 网络查询必须离开 GUI 线程，失败不能回退到普通应用目录。
    pub fn list_remote_standalone_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        if is_real_gui_thread() {
            return Err("内部安全拦截：请通过后台异步执行器扫描远端单应用目录".to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { rt.query_standalone_apps(device_id).await },
        )
    }

    /// 设备级注册表串行复用连接，避免重复点击并发创建多个鉴权会话；
    /// 同一已验证对端的桌面远控与单应用连接按用途独立并存，由被控端输入归属协调器仲裁前台输入。
    pub fn launch_standalone_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        if app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
            return Err("应用缺少稳定标识，请重新添加应用".into());
        }
        let mut sessions = self
            .runtime
            .standalone_sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(session) = sessions.get(&device_id) {
            return session.launch(app);
        }
        let session =
            crate::standalone_viewer::Session::start(Arc::clone(&self.runtime), device_id, app);
        sessions.insert(device_id, session);
        Ok(())
    }
    /// 图标属于可选资源，网络等待与批量缓存命中都只在后台执行。
    pub fn fetch_remote_app_icons(
        &self,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, String> {
        let runtime = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { runtime.query_app_icons(device_id, paths).await },
        )
    }

    pub(super) fn launch_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        if let Some(session) = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .rev()
            .find(|s| {
                s.snapshot().access_mode == AccessMode::FullControl
                    && s.active_transport().is_some()
            })
            && let Some(transport) = session.active_transport()
        {
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::FocusSessionWindow {
                    session_id: session.session_id(),
                });
            self.runtime.runtime_handle.spawn(async move {
                if let Err(err) = transport
                    .send_control(&ControlMessage::LaunchRemoteApp {
                        name: app.name,
                        executable_path: app.executable_path,
                        args: app.args,
                    })
                    .await
                {
                    warn!("向活跃远控会话发送快速启动应用指令失败：{err}");
                }
            });
            return Ok(());
        }

        let device = self
            .runtime
            .resolve_device_record(device_id)
            .ok_or_else(|| "未找到目标设备记录，无法启动远端应用".to_owned())?;
        let request = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: device.default_profile,
            preferred_display_id: None,
        };
        self.runtime
            .launch_viewer_session_with_app(request, Some(app))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}
