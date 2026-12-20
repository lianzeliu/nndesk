//! 主控端会话目标地址动态刷新、显示名推导与端口映射归属维护（`DesktopRuntime` 子模块）。
//!
//! 拆离自 `runtime_sessions.rs` 以保持单模块职责收敛且单文件 `<= 500` 行。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{DeviceId, EndpointIdentity};
use uuid::Uuid;

use super::DesktopRuntime;
use crate::viewer_session::PeerAddressRefresher;

impl DesktopRuntime {
    /// 构造重连前按最新云端心跳与本地系统服务快照动态刷新直连地址与中继提示的回调。
    pub(super) fn build_peer_address_refresher(&self) -> PeerAddressRefresher {
        let account_sync_for_refresh = Arc::clone(&self.account_sync);
        let service_host_for_refresh = self.service_host.clone();
        Arc::new(move |current| {
            let mut refreshed = PeerAddress {
                endpoint_id: current.endpoint_id.clone(),
                relay_url: None,
                direct_addrs: Vec::new(),
            };
            if let Some(ref svc) = service_host_for_refresh
                && current.endpoint_id == svc.endpoint_id()
            {
                let svc_addr = svc.peer_address();
                crate::shared_peer::enrich_peer_address_with_hints(&mut refreshed, Some(&svc_addr));
            }
            let cloud_hint =
                account_sync_for_refresh.peer_address_hint(current.endpoint_id.as_str());
            crate::shared_peer::enrich_peer_address_with_hints(&mut refreshed, cloud_hint.as_ref());
            // 仅当云端未返回新地址时（如纯离线静态票据直连），才回退保留旧直连地址。
            if refreshed.direct_addrs.is_empty() {
                refreshed.direct_addrs = current.direct_addrs.clone();
            }
            if refreshed
                .relay_url
                .as_deref()
                .is_none_or(|raw| raw.trim().is_empty())
            {
                refreshed.relay_url = current.relay_url.clone();
            }
            refreshed
        })
    }

    /// 依次按内存设备簿缓存、票据名称、默认友好设备名推导会话窗口展示标题（零 `block_on`）。
    pub(super) fn resolve_display_name(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: &EndpointIdentity,
        ticket_name: Option<String>,
    ) -> String {
        if let Some(id) = device_id
            && let Some(dev) = self.cached_devices().into_iter().find(|d| d.id == id)
        {
            return dev.name;
        }
        if let Some(found) = self
            .cached_devices()
            .into_iter()
            .find(|d| &d.endpoint_id == endpoint_id)
        {
            return found.name;
        }
        ticket_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !nndesk_application::is_placeholder_device_name(n))
            .map(|n| n.chars().take(64).collect())
            .unwrap_or_else(|| {
                nndesk_application::default_device_display_name(nndesk_domain::DeviceOs::Unknown)
                    .to_owned()
            })
    }

    /// 记录指定端口映射规则的归属设备 ID。
    pub fn set_port_forward_rule_owner(&self, rule_id: Uuid, device_id: DeviceId) {
        self.port_forward_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(rule_id, device_id);
    }

    /// 查询指定端口映射规则的归属设备 ID。
    pub fn port_forward_rule_owner(&self, rule_id: Uuid) -> Option<DeviceId> {
        self.port_forward_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&rule_id)
            .copied()
    }

    /// 移除指定端口映射规则的归属记录。
    pub fn remove_port_forward_rule_owner(&self, rule_id: Uuid) {
        self.port_forward_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&rule_id);
    }
}
