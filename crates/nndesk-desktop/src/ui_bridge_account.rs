//! 账号云同步桥接实现（`ui_bridge` 子模块）：
//! - GPUI 主线程不等待 I/O；
//! - 在后台执行器或无头测试线程执行时通过 `sync_channel` 有界等待完成（全文件零 `block_on`）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::storage::DeviceRepository as _;
use nndesk_domain::Device;
use nndesk_ui::{AccountSessionSnapshot, ResolvedCustomId, ServerProbeResult};

use super::{DesktopUiBridge, await_off_gui};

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
            latency_ms: resolved.latency_ms,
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
                // 别名接管新 endpoint 时先记旧 endpoint，落盘后迁已保存密码。
                let previous_endpoint = existing
                    .as_ref()
                    .map(|dev| dev.endpoint_id.as_str().to_owned())
                    .filter(|old| old != ep.as_str());
                let mut dev = match existing {
                    Some(mut dev) => {
                        dev.endpoint_id = ep.clone();
                        dev.os = os;
                        dev
                    }
                    None => {
                        let name = if resolved.name.trim().is_empty() {
                            resolved.alias.clone()
                        } else {
                            resolved.name.clone()
                        };
                        Device::new(name, ep.clone(), os, now).map_err(|err| err.to_string())?
                    }
                };
                dev.custom_alias = Some(resolved.alias.clone());
                if resolved.online {
                    dev.mark_online(dev.lan_addresses.clone(), now);
                    dev.latency_ms = resolved.latency_ms;
                } else {
                    dev.mark_offline(now);
                }
                rt.device_repo
                    .save_device_details(&dev)
                    .await
                    .map_err(|err| format!("保存自定义 ID 设备失败：{err}"))?;
                if let Some(old_endpoint) = previous_endpoint {
                    crate::runtime::migrate_device_credential(
                        &rt.vault,
                        &old_endpoint,
                        ep.as_str(),
                    )
                    .await;
                }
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
}
