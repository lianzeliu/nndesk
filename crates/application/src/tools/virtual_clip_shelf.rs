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

/// 发送端本地虚拟剪贴板授权货架：记录最近 4 次复制快照，防止对端伪造未供给路径越权读取本地文件。
pub struct VirtualClipboardShelf {
    next_offer_id: AtomicU64,
    snapshots: StdMutex<VecDeque<(Vec<PathBuf>, VirtualClipboardTreeSnapshot)>>,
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
            snapshots: StdMutex::new(VecDeque::with_capacity(MAX_VIRTUAL_CLIP_SHELF_SLOTS)),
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

    /// 在纯内存短临界区内为已准备快照分配单调唯一 `offer_id` 并写入活跃货架。
    ///
    /// 并发约束：与 `clear_and_withdraw` 共享同一把 `snapshots` 互斥锁分配编号，确保提交编号与
    /// 撤回编号构成严格全序，避免锁外准备完成较晚时把旧编号压在撤回事件之后。
    pub fn commit_prepared_offer(
        &self,
        mut prepared: PreparedVirtualClipboardOffer,
    ) -> VirtualClipboardTreeSnapshot {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let offer_id = self.next_offer_id.fetch_add(1, Ordering::Relaxed);
        prepared.snapshot.offer_id = offer_id;
        guard.push_back((prepared.paths, prepared.snapshot.clone()));
        while guard.len() > MAX_VIRTUAL_CLIP_SHELF_SLOTS {
            guard.pop_front();
        }
        prepared.snapshot
    }

    /// 按默认 `1.5s` 时间预算枚举并登记一批本地复制路径，返回可供广播的目录树快照。
    pub fn offer_paths(&self, paths: &[PathBuf]) -> VirtualClipboardTreeSnapshot {
        self.offer_paths_with_budget(paths, VIRTUAL_CLIP_ENUM_BUDGET)
    }

    /// 使用指定时间预算枚举并登记本地复制路径（复用两阶段准备与提交实现）。
    pub fn offer_paths_with_budget(
        &self,
        paths: &[PathBuf],
        budget: Duration,
    ) -> VirtualClipboardTreeSnapshot {
        let prepared = self.prepare_offer_paths_with_budget(paths, budget);
        self.commit_prepared_offer(prepared)
    }

    /// 仅按 `offer_id` 精确撤销单条未发出或已失效的候选快照，保留货架中仍被远端分段读取的历史快照。
    ///
    /// 设计约束：
    /// - 仅在 `snapshots` 短锁内按 `snap.offer_id == offer_id` 移除对应条目，不递增也不回退 `next_offer_id`；
    /// - 避免候选批次因序列号漂移或发送失败而误清历史有效快照，或重试重复占位挤出 4 槽货架中的有效条目。
    pub fn revoke_offer(&self, offer_id: u64) -> bool {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        let before = guard.len();
        guard.retain(|(_, snap)| snap.offer_id != offer_id);
        guard.len() != before
    }

    /// 清空本地货架并返回新一代撤回 `offer_id`（用于发送 `withdrawn = true` 控制消息）。
    ///
    /// 并发约束：与 `commit_prepared_offer` 在同一把 `snapshots` 锁内递增编号，保证撤回与新供给全序一致。
    pub fn clear_and_withdraw(&self) -> u64 {
        let mut guard = self.snapshots.lock().unwrap_or_else(|p| p.into_inner());
        guard.clear();
        self.next_offer_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 校验对端请求拉流的 `remote_path` 确属已供给的普通文件，且打开前再次核验非符号链接（防 TOCTOU 替换）。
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
            guard.iter().rev().find_map(|(_, snap)| {
                snap.entries
                    .iter()
                    .find(|e| !e.is_dir && e.remote_path == trimmed)
                    .map(|e| PathBuf::from(&e.remote_path))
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
