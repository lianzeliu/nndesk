//! 全窗口主题广播编排（`windowing` 子模块）：主题偏好变化时刷新会话/副屏/文件传输/被控横幅窗口。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{AnyWindowHandle, App, WeakEntity};
use nndesk_application::ports::storage::ThemePreference;
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{
    ActiveThemePreferences, FileTransferView, RemoteSessionView, theme::apply_theme_preference,
};

use super::WindowRegistry;

pub(super) fn refresh_all_window_themes(
    registry: &Rc<RefCell<WindowRegistry>>,
    preference: ThemePreference,
    reduce_motion: bool,
    cx: &mut App,
) {
    let sessions: Vec<(SessionId, AnyWindowHandle, WeakEntity<RemoteSessionView>)> = registry
        .borrow()
        .sessions
        .iter()
        .map(|(sid, (handle, weak))| (*sid, *handle, weak.clone()))
        .collect();
    let mut dead_ids = Vec::new();
    for (sid, handle, weak) in sessions {
        let updated = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = weak.update(cx, |_, cx| {
                apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_ids.push(sid);
        }
    }
    if !dead_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for sid in dead_ids {
            guard.sessions.remove(&sid);
        }
    }

    let secondary: Vec<(
        (SessionId, u16),
        AnyWindowHandle,
        WeakEntity<RemoteSessionView>,
    )> = registry
        .borrow()
        .secondary_sessions
        .iter()
        .map(|(key, (handle, weak))| (*key, *handle, weak.clone()))
        .collect();
    let mut dead_sec = Vec::new();
    for (key, handle, weak) in secondary {
        let updated = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = weak.update(cx, |_, cx| {
                apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_sec.push(key);
        }
    }
    if !dead_sec.is_empty() {
        let mut guard = registry.borrow_mut();
        for key in dead_sec {
            guard.secondary_sessions.remove(&key);
        }
    }

    let transfer_windows: Vec<(DeviceId, AnyWindowHandle, WeakEntity<FileTransferView>)> = registry
        .borrow()
        .file_transfer_windows
        .iter()
        .map(|(did, (handle, weak))| (*did, *handle, weak.clone()))
        .collect();
    let prefs = ActiveThemePreferences {
        preference,
        reduce_motion,
    };
    let mut dead_transfer_ids = Vec::new();
    for (did, handle, weak) in transfer_windows {
        let updated = handle.update(cx, |_, window, cx| {
            let _ = weak.update(cx, |view, cx| {
                view.sync_theme(prefs, window, cx);
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_transfer_ids.push(did);
        }
    }
    if !dead_transfer_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for did in dead_transfer_ids {
            guard.file_transfer_windows.remove(&did);
        }
    }

    if let Some((banner_handle, weak_banner)) = registry.borrow().controlled_banner.clone()
        && banner_handle
            .update(cx, |_, window, cx| {
                let _ = weak_banner.update(cx, |view, cx| {
                    view.apply_theme(preference, reduce_motion, window, cx);
                });
                window.refresh();
            })
            .is_err()
    {
        registry.borrow_mut().controlled_banner = None;
    }
}
