//! 统一 Windows 物理键盘捕获路由（精确 HWND 绑定的按键序列状态机）。
//!
//! 设计原因：
//! - 旧钩子只拦截 5 类系统键，`Ctrl+1` 等普通应用快捷键会泄漏到本地 GPUI/热键；
//! - 这里在捕获激活且精确前台 HWND 匹配时统一接管修饰键与 Ctrl/Alt/Win 组合键及功能键，
//!   映射为 `win_scancode_to_hid` 后按物理按下/抬起严格保序转发，未修饰文本/输入法键继续走 GPUI 以保留 IME；
//! - 每个按下的物理键记录归属会话，焦点切换不会把 KeyUp 误发给新会话，
//!   本地保留快捷键触发前先释放全部远端按住键与修饰键。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use nndesk_protocol::{
    KeyState, ModifierFlags, ReliableInputEvent,
    hid::{self, ModifierMappingPolicy, usage},
};
use nndesk_ui::{InputBridge, LocalShortcutAction};

use super::HookPhysicalModifiers;

/// 当前物理键盘捕获归属的查看器模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum KeyboardCaptureMode {
    /// 远端桌面会话画布。
    Desktop,
}

/// 单个已注册查看器窗口的精确捕获目标描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardCaptureTarget {
    pub registration_id: u64,
    pub foreground_hwnd: isize,
    pub generation: u64,
    pub mode: KeyboardCaptureMode,
    pub enabled: bool,
    pub capture_system_combos: bool,
}

impl KeyboardCaptureTarget {
    /// 判断该捕获目标是否精确绑定当前前台窗口且已启用（未知 `hwnd=0` 永不匹配）。
    pub const fn matches_foreground(&self, foreground_hwnd: isize) -> bool {
        self.enabled && self.foreground_hwnd != 0 && self.foreground_hwnd == foreground_hwnd
    }
}

/// 本地保留动作（由组合根在主线程派发到对应查看器）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookLocalAction {
    /// 桌面查看器本地保留快捷键动作。
    LocalShortcut(LocalShortcutAction),
}

/// 单个物理键的捕获策略决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookCaptureDecision {
    /// 放行给本地 OS / GPUI（未修饰文本与 IME、非接管系统组合键等）。
    PassThrough,
    /// 拦截并转发给远端。
    Remote,
    /// 命中本地保留快捷键：先释放远端按键状态再派发本地动作。
    LocalAction(HookLocalAction),
    /// 仅抑制本地投递且不转发（重复修饰键、AltGr 伪 Ctrl 等）。
    Suppress,
}

/// 单条待发送到指定注册查看器的远端事件。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookKeyDelivery {
    pub owner: u64,
    pub event: ReliableInputEvent,
}

/// 单次物理按键事件的完整路由结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HookKeyRoute {
    pub suppress_local: bool,
    pub deliveries: Vec<HookKeyDelivery>,
    pub local_action: Option<HookLocalAction>,
    pub local_action_owner: Option<u64>,
}

impl HookKeyRoute {
    /// 构造仅抑制本地且不产生远端事件的决策结果。
    fn suppressed() -> Self {
        Self {
            suppress_local: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
struct OwnedPhysicalKey {
    owner: u64,
    hid_usage: u16,
    scancode: u32,
    modifiers: ModifierFlags,
    is_modifier: bool,
    /// 是否由采样合成补发（非钩子亲眼见到的物理按下）；只有合成键可被采样兜底清理，
    /// 物理键以账本为权威、等真实抬起事件成对释放，采样失真不得误释仍按住的修饰键。
    synthesized: bool,
}

/// 跨事件持久化的物理键盘捕获状态机（只含纯内存状态，可脱离 Windows 钩子做确定性单测）。
#[derive(Debug, Default)]
pub struct HookCaptureState {
    owned_down: HashMap<u32, OwnedPhysicalKey>,
    suppressed_until_up: HashSet<u32>,
    pseudo_altgr_ctrl_vk: Option<u32>,
}

impl HookCaptureState {
    /// 规范化 `KBDLLHOOKSTRUCT` 扫描码：拼入 E0 扩展前缀并保留 Pause 等特殊前缀。
    pub fn normalize_scan_code(scan_code: u32, extended: bool) -> u32 {
        normalize_hook_scancode(scan_code, extended)
    }

    /// 由虚拟键与规范化扫描码解析 USB HID Usage ID（优先物理扫描码，虚拟键兜底）。
    pub fn resolve_hid_usage(vk_code: u32, scan_code: u32, extended: bool) -> Option<u16> {
        let normalized = normalize_hook_scancode(scan_code, extended);
        hid::win_scancode_to_hid(normalized).or_else(|| vk_code_to_hid_usage(vk_code))
    }

    /// 当前仍由本钩子持有（按下未抬起）的物理键数量。
    pub fn owned_count(&self) -> usize {
        self.owned_down.len()
    }

    /// 指定注册查看器是否仍持有尚未物理松开的按键；用于 `ReleaseOnly -> Inactive` 边界补全释放。
    pub fn has_owned_for(&self, owner: u64) -> bool {
        self.owned_down.values().any(|key| key.owner == owner)
    }

    /// 状态机是否仍持有需要物理抬起才能清理的账本（已转发按键、待抬起抑制键或 AltGr 伪 Ctrl 标记）。
    ///
    /// 设计原因：低级钩子的无锁快速通路必须在“无活跃捕获目标但账本未清”时继续处理物理抬起，
    /// 否则失焦期间松开的 Ctrl 会永久留在账本里，回到 nnDesk 后第一次 Ctrl 被静默吞掉。
    pub fn has_pending_hook_state(&self) -> bool {
        !self.owned_down.is_empty()
            || !self.suppressed_until_up.is_empty()
            || self.pseudo_altgr_ctrl_vk.is_some()
    }

    /// 回焦重臂：清除失焦释放时登记的修饰键抑制，使仍物理按住的修饰键靠自动重复
    /// 重新走按下路由补发到远端；普通键与本地保留键的抑制保留，避免重复触发本地动作。
    pub fn rearm_suppressed_modifiers(&mut self) {
        self.suppressed_until_up
            .retain(|vk| !matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5));
    }

    /// 仅释放指定 owner 仍按住的物理键并发送成对释放 + `ReleaseAllModifiers` 屏障；
    /// 账本为空时不发屏障，避免误断远端普通键与鼠标拖拽。
    pub fn release_owner(&mut self, owner: u64) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.owner == owner)
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        if keys.is_empty() {
            return Vec::new();
        }
        for (vk, _) in &keys {
            self.owned_down.remove(vk);
            self.suppressed_until_up.insert(*vk);
        }
        self.build_release_deliveries(keys, Some(owner))
    }

    /// 切换活跃查看器时仅释放其他会话遗留按键，避免旧会话卡键且保留当前会话自有状态。
    pub fn release_owners_except(&mut self, keep_owner: u64) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.owner != keep_owner)
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        for (vk, _) in &keys {
            self.owned_down.remove(vk);
            self.suppressed_until_up.insert(*vk);
        }
        let owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        self.build_release_deliveries_with_owners(keys, owners)
    }

    /// 释放全部仍按住的物理键并发送释放 + `ReleaseAllModifiers` 屏障（失活/销毁兜底）。
    pub fn release_all(&mut self) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self.owned_down.drain().collect::<Vec<_>>();
        let owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        let deliveries = self.build_release_deliveries_with_owners(keys, owners);
        self.suppressed_until_up.clear();
        self.pseudo_altgr_ctrl_vk = None;
        deliveries
    }

    /// 处理单次物理键盘事件并返回是否抑制本地投递、远端事件与本地保留动作。
    pub fn route(
        &mut self,
        target: Option<&KeyboardCaptureTarget>,
        vk_code: u32,
        scan_code_raw: u32,
        extended: bool,
        is_key_down: bool,
        phys: HookPhysicalModifiers,
    ) -> HookKeyRoute {
        // 通用修饰 VK（VK_SHIFT/VK_CONTROL/VK_MENU）与左右侧 VK 可能在按下/抬起间不一致
        // （部分键盘驱动/重映射软件混发），账本键必须按扫描码/扩展位归一到实际一侧，
        // 否则右 Shift 按下记 VK_RSHIFT、抬起报通用 VK_SHIFT 时查不到账本、释放丢失而粘滞
        // （上一版无条件归一左侧，左 Shift 正常、右 Shift 恰好漏掉）。
        // 小键盘（NumLock 关）导航键与 PrintScreen 序列注入的伪左 Shift（E0 2A/E0 AA）
        // 不是物理 Shift：捕获中仅抑制本地投递、绝不动账本，否则伪抬起会误释真按住的
        // 左 Shift、伪按下会造出幻影；未捕获时原样透传给本地应用。
        if extended && matches!(scan_code_raw & 0xFF, 0x2A | 0xAA) && matches!(vk_code, 0x10 | 0xA0)
        {
            return if target.is_some_and(|target| target.enabled) {
                HookKeyRoute::suppressed()
            } else {
                HookKeyRoute::default()
            };
        }
        let raw_vk_code = vk_code;
        let vk_code = normalize_modifier_vk(vk_code, scan_code_raw, extended);
        let normalized_scan = normalize_hook_scancode(scan_code_raw, extended);
        let resolved_hid =
            hid::win_scancode_to_hid(normalized_scan).or_else(|| vk_code_to_hid_usage(vk_code));
        if !is_key_down {
            if self.pseudo_altgr_ctrl_vk == Some(vk_code) {
                self.pseudo_altgr_ctrl_vk = None;
                return HookKeyRoute::suppressed();
            }
            if self.suppressed_until_up.remove(&vk_code) {
                return HookKeyRoute::suppressed();
            }
            if let Some(owned) = self.owned_down.remove(&vk_code) {
                let modifiers = release_modifier_flags(owned.modifiers, owned.hid_usage);
                let mut deliveries = vec![HookKeyDelivery {
                    owner: owned.owner,
                    event: ReliableInputEvent::Key {
                        scancode: owned.scancode,
                        hid_usage: Some(owned.hid_usage),
                        state: KeyState::Released,
                        modifiers,
                    },
                }];
                // 组合键结束兜底：普通键抬起时只清理采样已松开的合成补发修饰键；
                // 物理修饰键以账本为权威（抑制后采样可能恒为 false），等真实抬起成对释放，
                // 否则 Shift 按住重复按普通键时第一次抬起就误释放 Shift。
                if !owned.is_modifier {
                    deliveries.extend(self.release_stale_modifiers(phys));
                } else {
                    // 修饰键抬起时清同族另一侧的幻影账本：部分键盘/驱动在右 Shift 按下时
                    // 异步采样同时报左 Shift 按下，合成补发会造出永等不到抬起的左 Shift，
                    // 右 Shift 释放后被控端仍粘滞。另一侧真按住时采样为按下，不会误释。
                    deliveries.extend(self.release_stale_family_sibling(owned.hid_usage, phys));
                    // 账本已无修饰键时只补发同族幻影左修饰键释放，清掉 GPUI 通道可能
                    // 重复补发的通用修饰键；绝不发 ReleaseAllModifiers 屏障——被控端
                    // 会连带释放全部普通键与鼠标按钮，断掉仍按住的键与拖拽。
                    self.push_phantom_left_release(&mut deliveries, owned.owner, owned.hid_usage);
                }
                return HookKeyRoute {
                    suppress_local: true,
                    deliveries,
                    local_action: None,
                    local_action_owner: None,
                };
            }
            // 抬起查不到账本的兜底：通用修饰 VK 无扫描码时归一侧别可能与账本不一致
            // （如右 Shift 抬起只报 VK_SHIFT 且 scan=0），按同族账本合成释放；
            // 普通透传键抬起时也顺带清理采样已松开的合成补发修饰键（幻影账本）。
            // 不抑制本地投递：透传键的 KeyUp 仍须到达 GPUI 成对释放其跟踪键。
            let mut deliveries = Vec::new();
            if let Some(hid_usage) = resolved_hid.filter(|hid| is_modifier_hid(*hid)) {
                deliveries.extend(self.release_family_on_modifier_keyup(
                    raw_vk_code,
                    hid_usage,
                    phys,
                ));
            }
            deliveries.extend(self.release_stale_modifiers(phys));
            return HookKeyRoute {
                suppress_local: false,
                deliveries,
                local_action: None,
                local_action_owner: None,
            };
        }

        let Some(target) = target else {
            return HookKeyRoute::default();
        };
        if !target.enabled {
            return HookKeyRoute::default();
        }
        let Some(hid_usage) = resolved_hid else {
            return HookKeyRoute::default();
        };
        if self.suppressed_until_up.contains(&vk_code) {
            return HookKeyRoute::suppressed();
        }

        if is_modifier_hid(hid_usage) {
            if is_win_modifier(hid_usage)
                && !(target.mode == KeyboardCaptureMode::Desktop && target.capture_system_combos)
            {
                return HookKeyRoute::default();
            }
            // 修饰键按下也必须使用账本权威状态：被本钩子抑制的右 Alt 在异步采样里可能已经失真。
            let effective_phys = self.effective_modifiers_input(phys);
            // AltGr 驱动常在右 Alt 按下后注入伪左 Ctrl；若左 Ctrl 尚未由物理先按持有则抑制伪事件。
            if hid_usage == usage::CONTROL_LEFT
                && effective_phys.ralt
                && !self.owned_has_hid(usage::CONTROL_LEFT)
            {
                self.pseudo_altgr_ctrl_vk = Some(vk_code);
                return HookKeyRoute::suppressed();
            }
            if let Some(existing) = self.owned_down.get(&vk_code).cloned() {
                if existing.owner == target.registration_id {
                    // 修饰键自动重复不得重复发送按住。
                    return HookKeyRoute::suppressed();
                }
                let mut route = self.release_single_owned(vk_code, existing);
                let mut fresh =
                    self.synthesize_missing_modifiers(target, effective_phys, Some(hid_usage));
                route.deliveries.append(&mut fresh.deliveries);
                route.suppress_local = true;
                self.push_modifier_press(
                    &mut route,
                    target,
                    vk_code,
                    normalized_scan,
                    hid_usage,
                    effective_phys,
                );
                return route;
            }
            let mut route =
                self.synthesize_missing_modifiers(target, effective_phys, Some(hid_usage));
            route.suppress_local = true;
            self.push_modifier_press(
                &mut route,
                target,
                vk_code,
                normalized_scan,
                hid_usage,
                effective_phys,
            );
            return route;
        }

        if let Some(existing) = self.owned_down.get(&vk_code).cloned() {
            if existing.owner != target.registration_id {
                return HookKeyRoute::suppressed();
            }
            // 锁定键（Caps/Num/Scroll Lock）长按自动重复不得重复转发 Pressed：
            // 被控端每次 Pressed 都翻转锁定状态，重复转发会让大小写状态来回乱跳。
            if is_lock_key_hid(existing.hid_usage) {
                return HookKeyRoute::suppressed();
            }
            let modifiers = self.effective_modifiers(phys);
            return HookKeyRoute {
                suppress_local: true,
                deliveries: vec![HookKeyDelivery {
                    owner: existing.owner,
                    event: ReliableInputEvent::Key {
                        scancode: existing.scancode,
                        hid_usage: Some(existing.hid_usage),
                        state: KeyState::Pressed,
                        modifiers,
                    },
                }],
                local_action: None,
                local_action_owner: None,
            };
        }

        let effective_phys = self.effective_modifiers_input(phys);
        let decision = classify_captured_key(target, vk_code, hid_usage, &effective_phys);
        match decision {
            HookCaptureDecision::PassThrough => HookKeyRoute::default(),
            HookCaptureDecision::Suppress => HookKeyRoute::suppressed(),
            HookCaptureDecision::Remote => {
                let mut route = self.synthesize_missing_modifiers(target, effective_phys, None);
                let flags = modifier_flags_from_phys(&effective_phys);
                self.owned_down.insert(
                    vk_code,
                    OwnedPhysicalKey {
                        owner: target.registration_id,
                        hid_usage,
                        scancode: normalized_scan,
                        modifiers: flags,
                        is_modifier: false,
                        synthesized: false,
                    },
                );
                route.suppress_local = true;
                route.deliveries.push(HookKeyDelivery {
                    owner: target.registration_id,
                    event: ReliableInputEvent::Key {
                        scancode: normalized_scan,
                        hid_usage: Some(hid_usage),
                        state: KeyState::Pressed,
                        modifiers: flags,
                    },
                });
                route
            }
            HookCaptureDecision::LocalAction(action) => {
                let mut route = self.release_owned_for_local_action(target.registration_id);
                self.suppressed_until_up.insert(vk_code);
                route.suppress_local = true;
                route.local_action = Some(action);
                route.local_action_owner = Some(target.registration_id);
                route
            }
        }
    }

    /// 记录捕获的修饰键按下并生成带自身修饰位的 Pressed 事件。
    fn push_modifier_press(
        &mut self,
        route: &mut HookKeyRoute,
        target: &KeyboardCaptureTarget,
        vk_code: u32,
        scancode: u32,
        hid_usage: u16,
        effective_phys: HookPhysicalModifiers,
    ) {
        let mut flags = modifier_flags_from_phys(&effective_phys);
        let self_bit = match hid_usage {
            usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some(ModifierFlags::SHIFT),
            usage::CONTROL_LEFT | usage::CONTROL_RIGHT => Some(ModifierFlags::CTRL),
            usage::ALT_LEFT | usage::ALT_RIGHT => Some(ModifierFlags::ALT),
            usage::META_LEFT | usage::META_RIGHT => Some(ModifierFlags::META),
            _ => None,
        };
        if let Some(bit) = self_bit {
            flags = flags.with(bit);
        }
        self.owned_down.insert(
            vk_code,
            OwnedPhysicalKey {
                owner: target.registration_id,
                hid_usage,
                scancode,
                modifiers: flags,
                is_modifier: true,
                synthesized: false,
            },
        );
        route.deliveries.push(HookKeyDelivery {
            owner: target.registration_id,
            event: ReliableInputEvent::Key {
                scancode,
                hid_usage: Some(hid_usage),
                state: KeyState::Pressed,
                modifiers: flags,
            },
        });
    }

    /// 补发新捕获目标启动时仍被物理按住但尚未转发过的修饰键（如切换查看器时仍按住 Ctrl）。
    fn synthesize_missing_modifiers(
        &mut self,
        target: &KeyboardCaptureTarget,
        phys: HookPhysicalModifiers,
        exclude_hid: Option<u16>,
    ) -> HookKeyRoute {
        let effective = self.effective_modifiers_input(phys);
        let mut candidates = Vec::new();
        let allow_win = target.mode == KeyboardCaptureMode::Desktop && target.capture_system_combos;
        // 左右 Win 必须分别合成：只按住 Right Win 时绝不能凭空造出一个 Left Win（那个幻影键永远等不到抬起）。
        for (present, vk, hid) in [
            (effective.lctrl, 0xA2u32, usage::CONTROL_LEFT),
            (effective.rctrl, 0xA3, usage::CONTROL_RIGHT),
            (effective.lalt, 0xA4, usage::ALT_LEFT),
            (effective.ralt, 0xA5, usage::ALT_RIGHT),
            (effective.lshift, 0xA0, usage::SHIFT_LEFT),
            (effective.rshift, 0xA1, usage::SHIFT_RIGHT),
            (allow_win && effective.lwin, 0x5B, usage::META_LEFT),
            (allow_win && effective.rwin, 0x5C, usage::META_RIGHT),
        ] {
            if !present || exclude_hid == Some(hid) {
                continue;
            }
            if self.suppressed_until_up.contains(&vk)
                || self
                    .owned_down
                    .values()
                    .any(|key| key.owner == target.registration_id && key.hid_usage == hid)
            {
                continue;
            }
            // 同族另一侧已在账本或正是本次按下的键时不再合成：部分键盘/驱动在右 Shift
            // 按下时异步采样同时报左 Shift，按采样合成会造出永等不到抬起的幻影左 Shift，
            // 右 Shift 释放后被控端粘滞。两侧真同时按住时另一侧有自己的物理按下事件补齐。
            if let Some(family) = modifier_family(hid)
                && (exclude_hid.is_some_and(|excluded| family.contains(&excluded))
                    || self.owned_down.values().any(|key| {
                        key.owner == target.registration_id && family.contains(&key.hid_usage)
                    }))
            {
                continue;
            }
            candidates.push((vk, hid));
        }
        let mut route = HookKeyRoute::default();
        for (vk, hid) in candidates {
            let flags = modifier_flags_from_phys(&effective);
            self.owned_down.insert(
                vk,
                OwnedPhysicalKey {
                    owner: target.registration_id,
                    hid_usage: hid,
                    scancode: 0,
                    modifiers: flags,
                    is_modifier: true,
                    synthesized: true,
                },
            );
            route.deliveries.push(HookKeyDelivery {
                owner: target.registration_id,
                event: ReliableInputEvent::Key {
                    scancode: 0,
                    hid_usage: Some(hid),
                    state: KeyState::Pressed,
                    modifiers: flags,
                },
            });
        }
        route
    }

    /// 本地保留快捷键触发前释放全部已拥有按键并追加 `ReleaseAllModifiers` 屏障。
    fn release_owned_for_local_action(&mut self, active_owner: u64) -> HookKeyRoute {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self.owned_down.drain().collect();
        for (vk, _) in &keys {
            self.suppressed_until_up.insert(*vk);
        }
        let mut owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        owners.insert(active_owner);
        HookKeyRoute {
            suppress_local: true,
            deliveries: self.build_release_deliveries_with_owners(keys, owners),
            local_action: None,
            local_action_owner: None,
        }
    }

    /// 释放单个被新目标覆盖的旧归属按键。
    fn release_single_owned(&mut self, vk: u32, owned: OwnedPhysicalKey) -> HookKeyRoute {
        self.owned_down.remove(&vk);
        HookKeyRoute {
            suppress_local: true,
            deliveries: vec![HookKeyDelivery {
                owner: owned.owner,
                event: ReliableInputEvent::Key {
                    scancode: owned.scancode,
                    hid_usage: Some(owned.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(owned.modifiers, owned.hid_usage),
                },
            }],
            local_action: None,
            local_action_owner: None,
        }
    }

    /// 将待释放按键按「非修饰键先、修饰键后」排序并补齐 ReleaseAllModifiers 屏障。
    fn build_release_deliveries(
        &self,
        keys: Vec<(u32, OwnedPhysicalKey)>,
        active_owner: Option<u64>,
    ) -> Vec<HookKeyDelivery> {
        let mut owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        if let Some(owner) = active_owner {
            owners.insert(owner);
        }
        self.build_release_deliveries_with_owners(keys, owners)
    }

    fn build_release_deliveries_with_owners(
        &self,
        mut keys: Vec<(u32, OwnedPhysicalKey)>,
        owners: HashSet<u64>,
    ) -> Vec<HookKeyDelivery> {
        keys.sort_by_key(|(_, key)| (key.is_modifier, key.hid_usage));
        let mut deliveries = Vec::with_capacity(keys.len() + owners.len());
        for (_, key) in keys {
            deliveries.push(HookKeyDelivery {
                owner: key.owner,
                event: ReliableInputEvent::Key {
                    scancode: key.scancode,
                    hid_usage: Some(key.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(key.modifiers, key.hid_usage),
                },
            });
        }
        for owner in owners {
            deliveries.push(HookKeyDelivery {
                owner,
                event: ReliableInputEvent::ReleaseAllModifiers,
            });
        }
        deliveries
    }

    /// 合成释放物理采样已松开但账本仍持有的**合成补发**修饰键（幻影清理）；不登记抑制，
    /// 迟到的真实抬起查不到账本自然透传，下一次真实按下不受影响。
    ///
    /// 设计原因：钩子抑制修饰键按下后 `GetAsyncKeyState` 可能持续报 `false`
    /// （见 `effective_modifiers_input`），采样无法区分「真松开但抬起丢失」与
    /// 「仍按住但采样失真」。物理键以账本为权威、等真实抬起成对释放，
    /// 否则 Shift 按住时第一次松开普通键就误释放 Shift，后续 Shift+2 只剩 `2`。
    fn release_stale_modifiers(&mut self, phys: HookPhysicalModifiers) -> Vec<HookKeyDelivery> {
        let stale: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| {
                key.is_modifier
                    && key.synthesized
                    && !modifier_side_physically_down(key.hid_usage, phys)
            })
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        let mut deliveries = Vec::with_capacity(stale.len());
        for (vk, key) in stale {
            self.owned_down.remove(&vk);
            deliveries.push(HookKeyDelivery {
                owner: key.owner,
                event: ReliableInputEvent::Key {
                    scancode: key.scancode,
                    hid_usage: Some(key.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(key.modifiers, key.hid_usage),
                },
            });
        }
        deliveries
    }

    /// 通用修饰 VK 抬起查不到账本时的同族合成释放：抬起事件本身证明该族已有一侧松开，
    /// 账本只剩一侧时直接释放（物理采样可能因异步状态未更新仍报按下，不能等采样）；
    /// 两侧都在账本时只释放采样已松开的一侧，采样都报按下则释放抬起解析出的一侧，
    /// 仍按住的一侧会在下一次组合键时由 `synthesize_missing_modifiers` 补回。
    /// 侧别明确的抬起（如小键盘伪左 Shift 序列）不走此路，避免误释真按住的右 Shift。
    fn release_family_on_modifier_keyup(
        &mut self,
        raw_vk_code: u32,
        hid_usage: u16,
        phys: HookPhysicalModifiers,
    ) -> Vec<HookKeyDelivery> {
        if !matches!(raw_vk_code, 0x10..=0x12) {
            return Vec::new();
        }
        let Some(family) = modifier_family(hid_usage) else {
            return Vec::new();
        };
        let candidates: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.is_modifier && family.contains(&key.hid_usage))
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        let stale: Vec<(u32, OwnedPhysicalKey)> = candidates
            .iter()
            .filter(|(_, key)| !modifier_side_physically_down(key.hid_usage, phys))
            .cloned()
            .collect();
        let targets = if !stale.is_empty() {
            stale
        } else if candidates.len() == 1 {
            candidates
        } else {
            candidates
                .into_iter()
                .filter(|(_, key)| key.hid_usage == hid_usage)
                .collect()
        };
        let mut deliveries = Vec::with_capacity(targets.len());
        let mut released = Vec::with_capacity(targets.len());
        for (vk, key) in targets {
            self.owned_down.remove(&vk);
            released.push((key.owner, key.hid_usage));
            deliveries.push(HookKeyDelivery {
                owner: key.owner,
                event: ReliableInputEvent::Key {
                    scancode: key.scancode,
                    hid_usage: Some(key.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(key.modifiers, key.hid_usage),
                },
            });
        }
        for (owner, hid) in released {
            self.push_phantom_left_release(&mut deliveries, owner, hid);
        }
        deliveries
    }

    /// 最后一个修饰键正常抬起后补发同族幻影左修饰键释放：GPUI 通道按通用修饰位
    /// 可能重复补发左 Shift/Ctrl/Alt/Win 按下，钩子账本里没有它、等不到成对释放；
    /// 只补同族左侧且不重复已发释放，不触碰普通键与鼠标（与全释放屏障的区别）。
    fn push_phantom_left_release(
        &self,
        deliveries: &mut Vec<HookKeyDelivery>,
        owner: u64,
        released_hid: u16,
    ) {
        if self.owned_down.values().any(|key| key.is_modifier) {
            return;
        }
        let (left_hid, scancode) = match released_hid {
            usage::SHIFT_RIGHT => (usage::SHIFT_LEFT, 0x2A),
            usage::CONTROL_RIGHT => (usage::CONTROL_LEFT, 0x1D),
            usage::ALT_RIGHT => (usage::ALT_LEFT, 0x38),
            usage::META_RIGHT => (usage::META_LEFT, 0xE05B),
            _ => return,
        };
        let already = deliveries.iter().any(|delivery| {
            matches!(
                delivery.event,
                ReliableInputEvent::Key {
                    hid_usage: Some(hid),
                    state: KeyState::Released,
                    ..
                } if hid == left_hid
            )
        });
        if !already {
            deliveries.push(HookKeyDelivery {
                owner,
                event: ReliableInputEvent::Key {
                    scancode,
                    hid_usage: Some(left_hid),
                    state: KeyState::Released,
                    modifiers: ModifierFlags::default(),
                },
            });
        }
    }

    /// 修饰键抬起时合成释放同族另一侧物理已松开的幻影账本（见调用处注释）；
    /// 只查同族另一侧，不碰其他修饰键，避免采样失真误释真按住的 Ctrl/Alt。
    fn release_stale_family_sibling(
        &mut self,
        released_hid: u16,
        phys: HookPhysicalModifiers,
    ) -> Vec<HookKeyDelivery> {
        let Some(family) = modifier_family(released_hid) else {
            return Vec::new();
        };
        let stale: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| {
                key.is_modifier
                    && key.synthesized
                    && key.hid_usage != released_hid
                    && family.contains(&key.hid_usage)
                    && !modifier_side_physically_down(key.hid_usage, phys)
            })
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        let mut deliveries = Vec::with_capacity(stale.len());
        for (vk, key) in stale {
            self.owned_down.remove(&vk);
            deliveries.push(HookKeyDelivery {
                owner: key.owner,
                event: ReliableInputEvent::Key {
                    scancode: key.scancode,
                    hid_usage: Some(key.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(key.modifiers, key.hid_usage),
                },
            });
        }
        deliveries
    }

    fn owned_has_hid(&self, hid_usage: u16) -> bool {
        self.owned_down
            .values()
            .any(|key| key.hid_usage == hid_usage)
    }

    /// 以钩子自有物理键账本为权威重建修饰键状态，最后统一清除 AltGr 伪 Ctrl。
    ///
    /// 设计原因：`WH_KEYBOARD_LL` 在 Windows 更新异步键盘状态**之前**被调用，钩子一旦抑制修饰键按下，
    /// `GetAsyncKeyState` 可能持续报 `false`；若直接采信采样值，被抑制的 Ctrl 会让后续
    /// `1`/`C`/`V`/`M` 全部退化成普通字符输入。因此：
    /// - 已由本钩子转发（`owned_down`）的修饰键一侧一律视为按下；
    /// - 已抑制并等待物理抬起（`suppressed_until_up`）的一侧一律视为未按下；
    /// - 只有钩子从未观测过的修饰键一侧才沿用异步采样，兼容捕获激活前就已按住的修饰键。
    fn effective_modifiers_input(&self, sampled: HookPhysicalModifiers) -> HookPhysicalModifiers {
        let side = |hid_usage: u16, vk_code: u32| self.observed_modifier_side(hid_usage, vk_code);
        let mut phys = HookPhysicalModifiers {
            lctrl: side(usage::CONTROL_LEFT, 0xA2).unwrap_or(sampled.lctrl),
            rctrl: side(usage::CONTROL_RIGHT, 0xA3).unwrap_or(sampled.rctrl),
            lalt: side(usage::ALT_LEFT, 0xA4).unwrap_or(sampled.lalt),
            ralt: side(usage::ALT_RIGHT, 0xA5).unwrap_or(sampled.ralt),
            lshift: side(usage::SHIFT_LEFT, 0xA0).unwrap_or(sampled.lshift),
            rshift: side(usage::SHIFT_RIGHT, 0xA1).unwrap_or(sampled.rshift),
            lwin: side(usage::META_LEFT, 0x5B).unwrap_or(sampled.lwin),
            rwin: side(usage::META_RIGHT, 0x5C).unwrap_or(sampled.rwin),
            ..HookPhysicalModifiers::default()
        };
        // 通用位一律由左右两侧推导，不再直接采信可能陈旧的合并采样位。
        phys.ctrl = phys.lctrl || phys.rctrl;
        phys.alt = phys.lalt || phys.ralt;
        phys.shift = phys.lshift || phys.rshift;
        if self.pseudo_altgr_ctrl_vk.is_some() {
            phys.ctrl = false;
            phys.lctrl = false;
            phys.rctrl = false;
        }
        phys
    }

    /// 返回单侧修饰键的权威按下态：`Some(true)` 已转发按下，`Some(false)` 已抑制待抬起，`None` 未观测。
    fn observed_modifier_side(&self, hid_usage: u16, vk_code: u32) -> Option<bool> {
        if self.owned_has_hid(hid_usage) {
            Some(true)
        } else if self.suppressed_until_up.contains(&vk_code) {
            Some(false)
        } else {
            None
        }
    }

    /// 计算当前有效修饰键位图。
    fn effective_modifiers(&self, phys: HookPhysicalModifiers) -> ModifierFlags {
        let effective = self.effective_modifiers_input(phys);
        modifier_flags_from_phys(&effective)
    }
}

/// 规范化 Windows 钩子扫描码（E0 扩展前缀、Pause 0xE1 保留）。
pub fn normalize_hook_scancode(scan_code: u32, extended: bool) -> u32 {
    let low = scan_code & 0xFF;
    if low == 0 {
        return 0;
    }
    let prefix = (scan_code >> 8) & 0xFF;
    if prefix == 0xE1 {
        return scan_code & 0xFFFF;
    }
    if extended || prefix == 0xE0 || (scan_code & 0x0100_0000) != 0 {
        0xE000 | low
    } else {
        low
    }
}

/// 将通用修饰虚拟键按扫描码/扩展位归一到实际一侧，保证账本按下/抬起配对：
/// Shift 左扫描码 0x2A、右 0x36；Ctrl/Alt 左右同扫描码（0x1D/0x38），靠 E0 扩展位区分右侧。
/// 扫描码缺失时退回左侧，抬起侧别对不上账本的残余情形由同族兜底释放清理。
fn normalize_modifier_vk(vk_code: u32, scan_code_raw: u32, extended: bool) -> u32 {
    match vk_code {
        0x10 => {
            if scan_code_raw & 0xFF == 0x36 {
                0xA1
            } else {
                0xA0
            }
        }
        0x11 => {
            if extended {
                0xA3
            } else {
                0xA2
            }
        }
        0x12 => {
            if extended {
                0xA5
            } else {
                0xA4
            }
        }
        other => other,
    }
}

/// 返回修饰键所属左右同族（Shift/Ctrl/Alt/Win），非修饰键返回 `None`。
fn modifier_family(hid_usage: u16) -> Option<[u16; 2]> {
    match hid_usage {
        usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some([usage::SHIFT_LEFT, usage::SHIFT_RIGHT]),
        usage::CONTROL_LEFT | usage::CONTROL_RIGHT => {
            Some([usage::CONTROL_LEFT, usage::CONTROL_RIGHT])
        }
        usage::ALT_LEFT | usage::ALT_RIGHT => Some([usage::ALT_LEFT, usage::ALT_RIGHT]),
        usage::META_LEFT | usage::META_RIGHT => Some([usage::META_LEFT, usage::META_RIGHT]),
        _ => None,
    }
}

/// 按物理采样判断单侧修饰键是否仍被按住（Win 键无通用位，只看左右侧）。
///
/// 设计原因：部分键盘/驱动只更新通用 `VK_SHIFT`/`VK_CONTROL`/`VK_MENU` 异步状态，
/// 左右侧采样恒为 `false`；若抬起兜底只看侧别，Shift 按住时第一次松开普通键
/// 就会误判 Shift 已松开并合成释放，后续 Shift+2 只剩 `2`。通用位为真时必须
/// 视为该族仍有键按住，宁可等真实修饰键抬起事件成对释放，也不误释。
fn modifier_side_physically_down(hid_usage: u16, phys: HookPhysicalModifiers) -> bool {
    match hid_usage {
        usage::SHIFT_LEFT => phys.shift || phys.lshift,
        usage::SHIFT_RIGHT => phys.shift || phys.rshift,
        usage::CONTROL_LEFT => phys.ctrl || phys.lctrl,
        usage::CONTROL_RIGHT => phys.ctrl || phys.rctrl,
        usage::ALT_LEFT => phys.alt || phys.lalt,
        usage::ALT_RIGHT => phys.alt || phys.ralt,
        usage::META_LEFT => phys.lwin,
        usage::META_RIGHT => phys.rwin,
        _ => true,
    }
}

/// 依据 USB HID Usage Page 0x07 判断是否左右 8 个修饰键。
pub fn is_modifier_hid(hid_usage: u16) -> bool {
    (0xE0..=0xE7).contains(&hid_usage)
}

/// 判断 HID 是否为左右 Windows 徽标键。
pub fn is_win_modifier(hid_usage: u16) -> bool {
    matches!(hid_usage, usage::META_LEFT | usage::META_RIGHT)
}

/// 将虚拟键码兜底映射为 USB HID Usage ID（扫描码缺失或键盘布局特殊时使用）。
pub fn vk_code_to_hid_usage(vk_code: u32) -> Option<u16> {
    match vk_code {
        0x41..=0x5A => Some(0x04 + (vk_code - 0x41) as u16),
        0x31..=0x39 => Some(0x1E + (vk_code - 0x31) as u16),
        0x30 => Some(0x27),
        0x70..=0x87 => Some(0x3A + (vk_code - 0x70) as u16),
        0xA0 => Some(usage::SHIFT_LEFT),
        0xA1 => Some(usage::SHIFT_RIGHT),
        0xA2 | 0x11 => Some(usage::CONTROL_LEFT),
        0xA3 => Some(usage::CONTROL_RIGHT),
        0xA4 | 0x12 => Some(usage::ALT_LEFT),
        0xA5 => Some(usage::ALT_RIGHT),
        0x10 => Some(usage::SHIFT_LEFT),
        0x5B => Some(usage::META_LEFT),
        0x5C => Some(usage::META_RIGHT),
        0x1B => Some(usage::ESCAPE),
        0x09 => Some(usage::TAB),
        0x0D => Some(usage::ENTER),
        0x20 => Some(usage::SPACE),
        0x08 => Some(0x2A),
        0x2E => Some(0x4C),
        0x2D => Some(0x49),
        0x24 => Some(0x4A),
        0x23 => Some(0x4D),
        0x21 => Some(0x4B),
        0x22 => Some(0x4E),
        0x25 => Some(usage::ARROW_LEFT),
        0x26 => Some(usage::ARROW_UP),
        0x27 => Some(usage::ARROW_RIGHT),
        0x28 => Some(usage::ARROW_DOWN),
        0x2C => Some(0x46),
        0x13 => Some(0x48),
        0x90 => Some(0x53),
        0x91 => Some(0x47),
        0x14 => Some(0x39),
        _ => None,
    }
}

/// 有效修饰键位图（包含 Win/Meta）。
pub fn modifier_flags_from_phys(phys: &HookPhysicalModifiers) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if phys.shift || phys.lshift || phys.rshift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if phys.ctrl || phys.lctrl || phys.rctrl {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if phys.alt || phys.lalt || phys.ralt {
        flags = flags.with(ModifierFlags::ALT);
    }
    if phys.lwin || phys.rwin {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 释放按键事件中清除自身对应的修饰位，保证左右修饰键释放对称。
fn release_modifier_flags(mut flags: ModifierFlags, hid_usage: u16) -> ModifierFlags {
    let clear = match hid_usage {
        usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some(ModifierFlags::SHIFT),
        usage::CONTROL_LEFT | usage::CONTROL_RIGHT => Some(ModifierFlags::CTRL),
        usage::ALT_LEFT | usage::ALT_RIGHT => Some(ModifierFlags::ALT),
        usage::META_LEFT | usage::META_RIGHT => Some(ModifierFlags::META),
        _ => None,
    };
    if let Some(bit) = clear {
        flags = ModifierFlags(flags.0 & !bit);
    }
    flags
}

/// 纯函数判定物理键在指定查看器模式下应透传、转发远端还是触发本地保留动作。
pub fn classify_captured_key(
    target: &KeyboardCaptureTarget,
    vk_code: u32,
    hid_usage: u16,
    phys: &HookPhysicalModifiers,
) -> HookCaptureDecision {
    let ctrl = phys.ctrl || phys.lctrl || phys.rctrl;
    let alt = phys.alt || phys.lalt || phys.ralt;
    let shift = phys.shift || phys.lshift || phys.rshift;
    let meta = phys.lwin || phys.rwin;

    match target.mode {
        KeyboardCaptureMode::Desktop => {
            if ctrl
                && alt
                && !shift
                && !meta
                && let Some(action) = InputBridge::ctrl_alt_action_for_hid(hid_usage)
            {
                return HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(action));
            }
            if !ctrl && alt && shift && !meta && hid_usage == 0x19 {
                return HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(
                    LocalShortcutAction::ToggleViewOnly,
                ));
            }
            if meta {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == usage::TAB && alt {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == 0x3D && alt {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == usage::ESCAPE && (alt || ctrl) {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == 0x46 {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if ctrl || alt {
                return HookCaptureDecision::Remote;
            }
            // Shift+编辑/导航键必须与 Shift 同走钩子单通道：此前 Shift 被钩子捕获转发、
            // Del 等键放行 GPUI，双通道竞态下 Shift 释放可被后续事件覆盖造成被控端粘滞。
            // Shift+字母等文本键仍放行 GPUI 保 IME/大小写字符输入。
            if shift && matches!(hid_usage, 0x29 | 0x2A | 0x2B | 0x28 | 0x2C | 0x49..=0x52) {
                return HookCaptureDecision::Remote;
            }
        }
    }

    // 未修饰时拦截功能键与小键盘键，普通文本/编辑/导航键留给 GPUI 以保留中文 IME 与本地组合输入。
    // 小键盘必须走钩子物理扫描码：GPUI 只报字符名（`+`/`*`），与主键盘 Shift+=/Shift+8 不可区分，
    // 且别名表会把 `+`→`=`、`*`→`8` 且无 Shift 伴随，被控端打出等号/8。
    // VK 0x60..=0x6F 为小键盘数字与 * + - . /，小键盘 Enter 为 VK_RETURN 扩展键（HID 0x58）。
    // 锁定键（Caps/Num/Scroll Lock）必须走钩子：GPUI 把它们当修饰状态变化而非普通按键事件，
    // 放行后远端收不到任何事件、Caps 在远程里无效；钩子捕获同时抑制本地投递，
    // 本机锁定状态不被远程会话改动，被控端每次物理按下只翻转一次。
    if (0x70..=0x87).contains(&vk_code)
        || (0x60..=0x6F).contains(&vk_code)
        || hid_usage == 0x58
        || is_lock_key_hid(hid_usage)
    {
        HookCaptureDecision::Remote
    } else {
        HookCaptureDecision::PassThrough
    }
}

/// 判断给定 HID 是否为锁定键（Caps Lock / Scroll Lock / Num Lock）。
///
/// 设计原因：锁定键在 GPUI 通道只表现为修饰状态变化、没有普通按键事件，必须由钩子
/// 单通道捕获转发；且长按自动重复不得重复转发 Pressed，否则被控端锁定状态来回翻转。
pub const fn is_lock_key_hid(hid_usage: u16) -> bool {
    matches!(hid_usage, usage::CAPS_LOCK | 0x47 | 0x53)
}

/// 判断给定 HID 是否代表标准粘贴键 `V`（用于钩子捕获 `Ctrl+V` 时保留粘贴前剪贴板抢同步）。
pub const fn is_paste_key_hid(hid_usage: u16) -> bool {
    hid_usage == 0x19
}

/// 判断可靠输入事件是否为粘贴组合键按下（触发控制器 pre-paste 同步）。
///
/// 保持原签名向后兼容：等价于 `Identity` 映射策略，供尚不知道对端 OS 的调用方使用。
pub fn is_paste_forward_event(event: &ReliableInputEvent) -> bool {
    is_paste_forward_event_for_policy(event, ModifierMappingPolicy::Identity)
}

/// 选择性地按本机→远端修饰键映射重写单个钩子捕获事件（只改写键事件的 HID 与修饰位图）。
///
/// 设计原因：钩子产出的可靠输入直接上行到被控端，如果不在这里应用与 GPUI 同源的
/// `ModifierMappingPolicy`，Windows 主控访问 macOS 时 `Ctrl→Command` 配置会被绕过。
pub fn remap_hook_event_for_policy(
    event: ReliableInputEvent,
    policy: ModifierMappingPolicy,
) -> ReliableInputEvent {
    match event {
        ReliableInputEvent::Key {
            scancode,
            hid_usage,
            state,
            modifiers,
        } => {
            let mapped_hid = hid_usage.map(|hid| policy.remap_hid_usage(hid));
            ReliableInputEvent::Key {
                // 仅在 HID 真的被改写时才重算线上扫描码：`Identity` 必须是逐字无操作的透传。
                scancode: match (hid_usage, mapped_hid) {
                    (Some(raw), Some(mapped)) if raw != mapped => {
                        nndesk_ui::hid_to_wire_scancode(mapped)
                    }
                    _ => scancode,
                },
                hid_usage: mapped_hid,
                state,
                modifiers: policy.remap_modifier_flags(modifiers),
            }
        }
        other => other,
    }
}

/// 判断事件在指定修饰键映射策略下是否仍是“粘贴”组合键按下。
pub fn is_paste_forward_event_for_policy(
    event: &ReliableInputEvent,
    policy: ModifierMappingPolicy,
) -> bool {
    matches!(
        event,
        ReliableInputEvent::Key {
            hid_usage: Some(hid),
            state: KeyState::Pressed,
            modifiers,
            ..
        } if is_paste_key_hid(*hid)
            && {
                let mapped = policy.remap_modifier_flags(*modifiers);
                mapped.contains(ModifierFlags::CTRL) || mapped.contains(ModifierFlags::META)
            }
    )
}

/// 按会话当前 `ModifierMappingPolicy` 预处理钩子捕获事件：一次性返回改写后事件与“是否为粘贴触发键”。
///
/// 设计原因：低级键盘钩子回调必须零锁零分配，策略只能由调用方无锁读一次；
/// 若改写与粘贴判定各自读策略，`Ctrl↔Command` 切换瞬间可能出现
/// “事件已按新策略改写、粘贴抢同步却按旧策略丢失”的错位，故在单一入口内共用同一份策略。
pub fn prepare_hook_event_for_policy(
    event: ReliableInputEvent,
    policy: ModifierMappingPolicy,
) -> (ReliableInputEvent, bool) {
    let pre_paste = is_paste_forward_event_for_policy(&event, policy);
    (remap_hook_event_for_policy(event, policy), pre_paste)
}
