//! Windows 桌面输入归属仲裁：同一时刻只有一个桌面会话允许注入并持有按键/鼠标按下账本，
//! 归属切换前完整释放前任持键，避免残留按键跨会话卡住。
//!
//! @author kongweiguang

use super::{
    win_sendinput::*,
    win_sendinput_worker::{WinSendInputWorker, shared_win_sendinput_worker},
};
use nndesk_application::AppError;
use nndesk_domain::SessionId;
use nndesk_protocol::MouseButton;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

/// 当前唯一的前台输入归属；同一时刻只有该归属允许注入并持有按键/鼠标按下账本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputOwner {
    None,
    Desktop {
        session_id: SessionId,
        generation: u64,
    },
}

/// 全局串行输入归属协调器；锁只跨越单次同步状态转换/注入，绝不跨 `.await` 或会话寿命持有。
pub struct InputCoordinator {
    owner: InputOwner,
    worker: Arc<WinSendInputWorker>,
    desktop_held: Option<(InputOwner, HashSet<ResolvedWinKey>, HashSet<MouseButton>)>,
    epoch: u64,
}

impl Default for InputCoordinator {
    /// 创建独立隔离的输入归属协调器实例，供测试或隔离上下文验证状态转换。
    fn default() -> Self {
        Self {
            owner: InputOwner::None,
            worker: Arc::new(WinSendInputWorker::new()),
            desktop_held: None,
            epoch: 0,
        }
    }
}

static SHARED_INPUT: OnceLock<Mutex<InputCoordinator>> = OnceLock::new();

/// 取得全局输入归属协调器锁，锁只覆盖单次同步状态转换或注入，不跨异步边界。
fn coordinator() -> MutexGuard<'static, InputCoordinator> {
    SHARED_INPUT
        .get_or_init(|| {
            Mutex::new(InputCoordinator {
                owner: InputOwner::None,
                worker: shared_win_sendinput_worker(),
                desktop_held: None,
                epoch: 0,
            })
        })
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// 为桌面注入器分配唯一会话归属；同一进程内多个桌面连接互不冒领。
pub(super) fn desktop_input_owner() -> InputOwner {
    InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    }
}

impl InputCoordinator {
    /// 返回当前活跃输入归属引用，供跨会话隔离测试核验。
    pub fn owner(&self) -> &InputOwner {
        &self.owner
    }

    /// 从独立快照批次释放旧归属持键，部分投递后仍可幂等重试（最多 3 次）。
    fn release_snapshot(
        &self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
    ) -> Result<(), AppError> {
        if keys.is_empty() && buttons.is_empty() {
            return Ok(());
        }
        for attempt in 1..=3 {
            let worker = self.worker.clone();
            match held::release(keys, buttons, |batch| worker.dispatch_inputs(batch)) {
                Ok(()) => return Ok(()),
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error, "重试释放交接前输入"),
            }
        }
        unreachable!()
    }

    /// 切换归属前完整释放前任持键/按钮，失败则保持原归属阻塞新注入，防止残留按键跨会话卡住。
    fn transition_locked(&mut self, next: &InputOwner) -> Result<bool, AppError> {
        if self.owner == *next {
            return Ok(false);
        }
        if matches!(self.owner, InputOwner::Desktop { .. })
            && let Some((held_owner, mut keys, mut buttons)) = self.desktop_held.take()
        {
            if held_owner == self.owner
                && let Err(error) = self.release_snapshot(&mut keys, &mut buttons)
            {
                self.desktop_held = Some((held_owner, keys, buttons));
                return Err(error);
            }
        }
        self.owner = next.clone();
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 仅在当前归属仍为调用方时同步桌面持键快照，供下次切换释放。
    fn sync_desktop_held(
        &mut self,
        owner: &InputOwner,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        if self.owner != *owner {
            return;
        }
        if keys.is_empty() && buttons.is_empty() {
            self.desktop_held = None;
        } else {
            self.desktop_held = Some((owner.clone(), keys.clone(), buttons.clone()));
        }
    }
}

/// 桌面注入守卫：进入时确保当前归属并返回是否需要清理本地陈旧账本。
pub(super) struct DesktopInputGuard {
    inner: MutexGuard<'static, InputCoordinator>,
    reset: bool,
}

impl DesktopInputGuard {
    /// 当另一归属曾介入并释放旧持键后，注入器必须清空本地陈旧按下集再处理新事件。
    pub(super) fn reset_local(&self) -> bool {
        self.reset
    }

    /// 单次同步注入结束后提交当前持键快照，供归属切换时释放。
    pub(super) fn sync_held(
        &mut self,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        let owner = self.inner.owner.clone();
        self.inner.sync_desktop_held(&owner, keys, buttons);
    }
}

/// 桌面注入操作进入当前归属；释放失败时拒绝注入并保留原归属等待重试。
pub(super) fn enter_desktop_input(owner: &InputOwner) -> Result<DesktopInputGuard, AppError> {
    let mut inner = coordinator();
    let reset = inner.transition_locked(owner)?;
    Ok(DesktopInputGuard { inner, reset })
}

/// 仅在调用方已是当前归属时取得释放守卫，避免非前台桌面会话的迟到事件抢走归属。
pub(super) fn enter_desktop_input_if_owner(owner: &InputOwner) -> Option<DesktopInputGuard> {
    let inner = coordinator();
    (inner.owner == *owner).then_some(DesktopInputGuard {
        inner,
        reset: false,
    })
}

/// 桌面注入器销毁时仅释放自己持有的归属，绝不影响其他桌面会话的输入。
pub(super) fn release_desktop_input(
    owner: &InputOwner,
    keys: &HashSet<ResolvedWinKey>,
    buttons: &HashSet<MouseButton>,
) {
    let mut inner = coordinator();
    if inner.owner != *owner {
        return;
    }
    if !keys.is_empty() || !buttons.is_empty() {
        let mut keys = keys.clone();
        let mut buttons = buttons.clone();
        if let Err(error) = inner.release_snapshot(&mut keys, &mut buttons) {
            tracing::warn!(%error, "释放桌面持键失败，保留归属等待下次交接重试");
            inner.desktop_held = Some((owner.clone(), keys, buttons));
            return;
        }
    }
    inner.desktop_held = None;
    inner.owner = InputOwner::None;
    inner.epoch = inner.epoch.wrapping_add(1);
}
