//! 被控端输入注入 UIPI 阻断/恢复单调序号状态追踪器（纯内存、零 I/O）。
//!
//! 设计原因与约束：
//! - 控制泵（Plane 0）与数据报泵（Plane 1）共享同一 `InputInjector`，若仅用裸 `AtomicBool` 在锁外回写，
//!   迟到的旧成功或旧失败结果都可能覆盖新近状态并造成顶缘提示条闪烁；
//! - 通过在 `injector` 锁内分配单调 `attempt_seq`，并用对称水位线 `last_blocked_seq` / `last_cleared_seq`
//!   同时挡住乱序到达的旧恢复与旧阻断（含 `blocked == false` 时暂停的旧失败）；
//! - `force_clear()` 同步推进 `last_blocked_seq` 与 `last_cleared_seq` 至当前 `next_seq`，
//!   彻底屏蔽早于权威清理的在途旧请求。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_protocol::{KeyState, ReliableInputEvent};

/// 判断一条可靠输入事件是否属于允许判定 UIPI 已恢复的真实交互候选。
///
/// 约束：抬键/抬鼠标（未按住的抬起会走 `Skip`）、`ReleaseAllModifiers`、空文本与零滚轮增量
/// 均可能不发生真实系统派发或 UIPI 探测，一律不得作为恢复依据。
pub fn is_uipi_recovery_candidate_reliable_event(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { text } => !text.is_empty(),
        ReliableInputEvent::MouseWheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

#[derive(Default)]
struct UipiBlockState {
    blocked: bool,
    next_seq: u64,
    last_blocked_seq: u64,
    /// 已确认成功恢复或权威强清的最高尝试序号，用于丢弃迟到的旧阻断结果。
    last_cleared_seq: u64,
}

/// 跨 Plane 0 / Plane 1 共享的 UIPI 阻断边沿追踪器。
#[derive(Default)]
pub struct InputUipiBlockTracker {
    state: Mutex<UipiBlockState>,
}

impl InputUipiBlockTracker {
    /// 构造初始为未阻断态的追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 在 `InputInjector` 锁内分配单调递增的尝试序号，供锁外边沿结算保序比较。
    pub fn begin_attempt(&self) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.next_seq = state.next_seq.saturating_add(1);
        state.next_seq
    }

    /// 记录指定序号的输入被 UIPI 拦截；若序号不晚于 `last_cleared_seq` 则视为陈旧失败直接忽略。
    /// 仅在 `false -> true` 上升沿返回 `true`。
    pub fn record_blocked(&self, attempt_seq: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if attempt_seq <= state.last_cleared_seq {
            return false;
        }
        state.last_blocked_seq = state.last_blocked_seq.max(attempt_seq);
        if state.blocked {
            false
        } else {
            state.blocked = true;
            true
        }
    }

    /// 当尝试序号严格晚于 `last_blocked_seq` 时推进 `last_cleared_seq`（即使当前未阻断，
    /// 也要挡住先分配但迟到的旧失败回写）；仅在 `true -> false` 下降沿返回 `true`。
    pub fn record_recovered(&self, attempt_seq: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if attempt_seq <= state.last_blocked_seq {
            return false;
        }
        state.last_cleared_seq = state.last_cleared_seq.max(attempt_seq);
        if state.blocked {
            state.blocked = false;
            true
        } else {
            false
        }
    }

    /// 在高权限系统服务接管等权威场景下强制清除阻断态，并同步推进阻断与清理基线以屏蔽早于清理的旧请求。
    pub fn force_clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.blocked = false;
        state.last_blocked_seq = state.last_blocked_seq.max(state.next_seq);
        state.last_cleared_seq = state.last_cleared_seq.max(state.next_seq);
    }

    /// 查询当前是否处于 UIPI 阻断态。
    pub fn is_blocked(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).blocked
    }
}
