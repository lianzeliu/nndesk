//! 发送端本地虚拟文件剪贴板授权货架（`VirtualClipboardShelf`）。
//!
//! 设计原因与约束：
//! - 保留最近 `MAX_VIRTUAL_CLIP_SHELF_SLOTS`（4 次）复制产生的目录树快照，既防止粘贴大文件途中用户再次复制导致前次流中断，
//!   又严格限制对端仅能拉取本机明确供给过的普通文件路径；
//! - 对端发起 `StreamRangeRequest` 时打开源文件前再次通过 `symlink_metadata` 核验非符号链接与普通文件身份，杜绝 TOCTOU 符号链接替换越权。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::{
    error::AppError,
    tools::virtual_clip_tree::{
        VIRTUAL_CLIP_ENUM_BUDGET, VirtualClipboardTreeSnapshot,
        enumerate_virtual_clipboard_tree_with_budget,
    },
};

/// 本地剪贴板货架保留的历史批次上限（保留最近 4 次复制，避免粘贴途中再次复制导致前次流中断）。
pub const MAX_VIRTUAL_CLIP_SHELF_SLOTS: usize = 4;

/// 锁外完成目录树枚举后的待提交快照；尚未分配正式 `offer_id`，也未写入活跃货架。
///
/// 设计原因：将最长 `1.5s` 的目录遍历与 `ClipGate` 提交临界区解耦，同时把 `offer_id` 分配延后至
/// `commit_prepared_offer` 锁内执行，杜绝枚举期被 `clear_and_withdraw` 抢先后发生编号回退。
#[derive(Clone, Debug)]
pub struct PreparedVirtualClipboardOffer {
    paths: Vec<PathBuf>,
    snapshot: VirtualClipboardTreeSnapshot,
}

impl PreparedVirtualClipboardOffer {
    /// 判断锁外枚举结果是否为空（无顶层项且无目录树条目）。
    pub fn is_empty(&self) -> bool {
        self.snapshot.top_items.is_empty() && self.snapshot.entries.is_empty()
    }
}

/// 货架内部双区状态：已确认快照与在途候选快照共享同一把锁，保证淘汰、确认、撤销与撤回严格全序。
struct ShelfEntries {
    committed: VecDeque<(Vec<PathBuf>, VirtualClipboardTreeSnapshot)>,
    pending: Vec<(Vec<PathBuf>, VirtualClipboardTreeSnapshot)>,
}

/// 绑定单条 `pending` 候选快照的 RAII 自动撤销守卫。
///
/// 设计原因：异步路径在等待发送仲裁锁或投递控制帧期间可能被 `tokio::select!` 取消或任务 `abort`，
/// 若未显式确认或撤销，候选快照会滞留于 `pending` 区；本守卫在 `Drop` 时幂等调用 `revoke_offer`。
pub struct PendingOfferGuard<'a> {
    shelf: &'a VirtualClipboardShelf,
    offer_id: u64,
    active: bool,
}

impl PendingOfferGuard<'_> {
    /// 确认控制帧已成功发送并解除守卫；返回是否成功从 `pending` 晋升至 `committed`。
    #[must_use = "仅在 confirm 返回 true 时才可提交游标与 last_offered_file_seq"]
    pub fn confirm(mut self) -> bool {
        self.active = false;
        self.shelf.confirm_offer(self.offer_id)
    }

    /// 显式撤销本批候选快照并解除守卫。
    pub fn revoke(mut self) -> bool {
        self.active = false;
        self.shelf.revoke_offer(self.offer_id)
    }

    /// 在调用方已执行 `clear_and_withdraw()` 等全量清空操作后解除守卫，避免多余加锁。
    pub fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PendingOfferGuard<'_> {
    /// 未显式确认或解除时自动撤销在途候选，防止 `pending` 区泄漏。
    fn drop(&mut self) {
        if self.active {
            let _ = self.shelf.revoke_offer(self.offer_id);
        }
    }
}

/// 发送端本地虚拟剪贴板授权货架：记录最近 4 次已确认复制快照，防止对端伪造未供给路径越权读取本地文件，
/// 并将尚未确认送达的在途候选隔离在 `pending` 区，杜绝失败/漂移候选提前淘汰历史有效快照。
pub struct VirtualClipboardShelf {
    next_offer_id: AtomicU64,
    snapshots: StdMutex<ShelfEntries>,
}

impl Default for VirtualClipboardShelf {
    /// 构造默认单调递增 `offer_id` 虚拟剪贴板授权货架。
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualClipboardShelf {
    /// 创建单调递增 `offer_id` 的虚拟剪贴板货架。
    pub fn new() -> Self {
        Self {
            next_offer_id: AtomicU64::new(1),
            snapshots: StdMutex::new(ShelfEntries {
                committed: VecDeque::with_capacity(MAX_VIRTUAL_CLIP_SHELF_SLOTS),
                pending: Vec::new(),
            }),
        }
    }

    /// 在不持有货架锁且不修改活跃快照的前提下，按默认 `1.5s` 时间预算准备待提交目录树。
    pub fn prepare_offer_paths(&self, paths: &[PathBuf]) -> PreparedVirtualClipboardOffer {
        self.prepare_offer_paths_with_budget(paths, VIRTUAL_CLIP_ENUM_BUDGET)
    }

    /// 使用指定时间预算在锁外枚举目录树并生成待提交快照（不消费 `offer_id`，不触碰活跃货架）。
    pub fn prepare_offer_paths_with_budget(
        &self,
        paths: &[PathBuf],
        budget: Duration,
    ) -> PreparedVirtualClipboardOffer {
        // 使用占位编号 0 枚举；若该批次在提交前被取消或代次过期，不会污染货架或浪费单调编号。
        let snapshot = enumerate_virtual_clipboard_tree_with_budget(0, paths, budget);
        PreparedVirtualClipboardOffer {
            paths: paths.to_vec(),
            snapshot,
        }
    }

    /// 在纯内存短临界区内为已准备快照分配单调唯一 `offer_id` 并暂存至 `pending` 区。
    ///
    /// 并发约束：
    /// - 与 `clear_and_withdraw` 共享同一把 `snapshots` 互斥锁分配编号，确保提交编号与撤回编号构成严格全序；
    /// - 绝不在此阶段淘汰 `committed` 区中的历史快照，仅在 `confirm_offer` 确认送达后才受 4 槽上限约束。
    pub fn commit_prepared_offer(
        &self,
        mut prepared: PreparedVirtualClipboardOffer,
    ) -> VirtualClipboardTreeSnapshot {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let offer_id = self.next_offer_id.fetch_add(1, Ordering::Relaxed);
        prepared.snapshot.offer_id = offer_id;
        guard
            .pending
            .push((prepared.paths, prepared.snapshot.clone()));
        prepared.snapshot
    }

    /// 将指定在途候选快照从 `pending` 晋升至 `committed`，仅此时按 4 槽上限淘汰最旧已确认条目。
    ///
    /// 设计约束：若该候选已被 `revoke_offer` 或 `clear_and_withdraw` 移除，返回 `false` 且绝不复活旧快照。
    #[must_use = "必须检查 confirm_offer 返回值，失败时不得提交游标或将候选视为已生效"]
    pub fn confirm_offer(&self, offer_id: u64) -> bool {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let Some(pos) = guard
            .pending
            .iter()
            .position(|(_, snap)| snap.offer_id == offer_id)
        else {
            return false;
        };
        let entry = guard.pending.remove(pos);
        guard.committed.push_back(entry);
        while guard.committed.len() > MAX_VIRTUAL_CLIP_SHELF_SLOTS {
            guard.committed.pop_front();
        }
        true
    }

    /// 为已暂存至 `pending` 区的候选 `offer_id` 构造 RAII 自动撤销守卫。
    pub fn guard_pending_offer(&self, offer_id: u64) -> PendingOfferGuard<'_> {
        PendingOfferGuard {
            shelf: self,
            offer_id,
            active: true,
        }
    }

    /// 按默认 `1.5s` 时间预算枚举并登记一批本地复制路径，返回可供广播的目录树快照。
    pub fn offer_paths(&self, paths: &[PathBuf]) -> VirtualClipboardTreeSnapshot {
        self.offer_paths_with_budget(paths, VIRTUAL_CLIP_ENUM_BUDGET)
    }

    /// 使用指定时间预算枚举并登记本地复制路径（一次性同步辅助：准备 → 暂存 → 立即确认）。
    pub fn offer_paths_with_budget(
        &self,
        paths: &[PathBuf],
        budget: Duration,
    ) -> VirtualClipboardTreeSnapshot {
        let prepared = self.prepare_offer_paths_with_budget(paths, budget);
        let snapshot = self.commit_prepared_offer(prepared);
        let _ = self.confirm_offer(snapshot.offer_id);
        snapshot
    }

    /// 仅按 `offer_id` 精确撤销单条未发出或已失效的候选快照，保留货架中仍被远端分段读取的历史快照。
    ///
    /// 设计约束：
    /// - 仅在 `snapshots` 短锁内从 `pending`（或 `committed`）按 `snap.offer_id == offer_id` 移除对应条目；
    /// - 不递增也不回退 `next_offer_id`，确保 `[A, B, C, D]` 历史已确认条目不被候选失败或漂移波及。
    pub fn revoke_offer(&self, offer_id: u64) -> bool {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let pending_before = guard.pending.len();
        guard.pending.retain(|(_, snap)| snap.offer_id != offer_id);
        let committed_before = guard.committed.len();
        guard
            .committed
            .retain(|(_, snap)| snap.offer_id != offer_id);
        guard.pending.len() != pending_before || guard.committed.len() != committed_before
    }

    /// 清空本地货架（含 `pending` 与 `committed`）并返回新一代撤回 `offer_id`（用于发送 `withdrawn = true` 控制消息）。
    ///
    /// 并发约束：与 `commit_prepared_offer` 在同一把 `snapshots` 锁内递增编号，保证撤回与新供给全序一致。
    pub fn clear_and_withdraw(&self) -> u64 {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending.clear();
        guard.committed.clear();
        self.next_offer_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 校验对端请求拉流的 `remote_path` 确属已供给的普通文件，且打开前再次核验非符号链接（防 TOCTOU 替换）。
    ///
    /// 查找顺序：先查 `pending.iter().rev()` 再查 `committed.iter().rev()`，保证极速对端在控制帧刚离网、
    /// `confirm_offer` 尚未完成前即可拉流。
    pub fn authorize_stream_source(
        &self,
        requested_remote_path: &str,
    ) -> Result<PathBuf, AppError> {
        let trimmed = requested_remote_path.trim();
        if trimmed.is_empty() {
            return Err(AppError::PermissionDenied(
                "虚拟剪贴板拉流请求路径不能为空".to_owned(),
            ));
        }
        let matched = {
            let guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            let find_in = |snap: &VirtualClipboardTreeSnapshot| {
                snap.entries
                    .iter()
                    .find(|e| !e.is_dir && e.remote_path == trimmed)
                    .map(|e| PathBuf::from(&e.remote_path))
            };
            guard
                .pending
                .iter()
                .rev()
                .find_map(|(_, snap)| find_in(snap))
                .or_else(|| {
                    guard
                        .committed
                        .iter()
                        .rev()
                        .find_map(|(_, snap)| find_in(snap))
                })
        }
        .ok_or_else(|| {
            AppError::PermissionDenied(format!("请求的文件不在当前已供给的剪贴板范围内：{trimmed}"))
        })?;

        let meta = fs::symlink_metadata(&matched).map_err(|err| {
            AppError::NotFound(format!("无法访问已供给的剪贴板源文件 {trimmed}：{err}"))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(AppError::PermissionDenied(format!(
                "拒绝拉取符号链接或非普通文件：{trimmed}"
            )));
        }
        Ok(matched)
    }
}
