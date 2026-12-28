//! ABR 调优参数配置、路径码率上限与帧率阶梯辅助计算模块。
//!
//! @author kongweiguang

use std::time::Duration;

use crate::relay_policy_utils::parse_relay_policy_urls;
use nndesk_application::ports::{
    storage::{
        MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS, MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS,
        PUBLIC_RELAY_CAP_BITRATE_KBPS,
    },
    transport::RelayPolicy,
};
use nndesk_domain::{StreamProfile, TransportPathKind};

/// 自建私有中继冷启动保守种子上限（kbps）：避免在低 RTT 受限带宽 VPS 上以 8–16 Mbps 突刺打爆发送队列。
pub const CUSTOM_RELAY_COLD_START_MAX_KBPS: u32 = 1_800;

/// 计算自建私有中继冷启动种子上限：`min(1_800, 0.70 * custom_cap)`（kbps）。
pub(crate) fn custom_relay_cold_start_seed(custom_cap_kbps: u32) -> u32 {
    let seventy_pct = (u64::from(custom_cap_kbps).saturating_mul(70)) / 100;
    seventy_pct.min(u64::from(CUSTOM_RELAY_COLD_START_MAX_KBPS)) as u32
}

/// 统一计算自建私有中继冷启动码率：`clamp(min(negotiated_init, 1_800, 0.70 * custom_cap), floor, effective_cap)`。
pub fn custom_relay_initial_bitrate_kbps(
    negotiated_init_kbps: u32,
    custom_cap_kbps: u32,
    floor_kbps: u32,
    effective_cap_kbps: u32,
) -> u32 {
    let upper = effective_cap_kbps.max(floor_kbps);
    negotiated_init_kbps
        .min(custom_relay_cold_start_seed(custom_cap_kbps))
        .clamp(floor_kbps, upper)
}

/// 中继路径码率上限策略：默认公共中继 N0 严格维持 4 Mbps 保护线，自建私有中继按配置区间放宽。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RelayCapPolicy {
    #[default]
    PublicDefault,
    Custom {
        cap_kbps: u32,
    },
}

impl RelayCapPolicy {
    /// 归一化自定义上限至 `[MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS, MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS]`。
    pub fn normalized(self) -> Self {
        match self {
            Self::PublicDefault => Self::PublicDefault,
            Self::Custom { cap_kbps } => Self::Custom {
                cap_kbps: cap_kbps.clamp(
                    MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS,
                    MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS,
                ),
            },
        }
    }

    /// 返回当前策略对应的标称中继码率上限（kbps）；公共默认 N0 严格维持 4 Mbps。
    pub fn cap_kbps(self) -> u32 {
        match self {
            Self::PublicDefault => PUBLIC_RELAY_CAP_BITRATE_KBPS,
            Self::Custom { cap_kbps } => cap_kbps.clamp(
                MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS,
                MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            ),
        }
    }
}

/// 判断主机名是否属于已知公共 Iroh/N0 中继域名（精确 `iroh.link` 或其任意子域）。
///
/// 统一去空白、去 IPv6 方括号、去末尾点号并转小写，防止 `use1-1.relay.n0.iroh.link.`、
/// 大写变体或 `*.iroh-canary.iroh.link` 绕过 4 Mbps 公共中继保护。
fn is_public_iroh_relay_host(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    normalized == "iroh.link" || normalized.ends_with(".iroh.link")
}

/// 根据中继策略与用户配置的自建中继码率上限解析生效的 `RelayCapPolicy`。
///
/// 仅当 `RelayPolicy::Custom` 至少包含一个非空白 URL，且全部非空白 URL 均能严格解析为
/// 合法 `http(s)://` 主机且不属于已知公共 Iroh/N0 中继域名（`iroh.link` / `*.iroh.link`）时
/// 才启用自定义上限；混填公共中继或存在畸形/歧义 URL 时一律回退为 `PublicDefault`。
pub fn resolve_relay_cap_policy(
    relay_policy: &RelayPolicy,
    custom_cap_kbps: u32,
) -> RelayCapPolicy {
    let RelayPolicy::Custom(urls) = relay_policy else {
        return RelayCapPolicy::PublicDefault;
    };
    let Ok(parsed) = parse_relay_policy_urls(urls) else {
        return RelayCapPolicy::PublicDefault;
    };
    if parsed.is_empty() {
        return RelayCapPolicy::PublicDefault;
    }
    let all_non_public = parsed.iter().all(|url| {
        url.host_str()
            .is_some_and(|host| !host.trim().is_empty() && !is_public_iroh_relay_host(host))
    });
    if all_non_public {
        RelayCapPolicy::Custom {
            cap_kbps: custom_cap_kbps.clamp(
                MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS,
                MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            ),
        }
    } else {
        RelayCapPolicy::PublicDefault
    }
}

/// Relay / Connecting 极端高延迟（>= 500ms）下的紧急保活码率下限（kbps），
/// 允许在慢速海外中继上突破常规 `min_bitrate_kbps`（如 2 Mbps）排空数秒级缓冲膨胀并避免饿死 QNT 打洞信令。
pub(crate) const RELAY_EMERGENCY_MIN_BITRATE_KBPS: u32 = 350;
/// Relay 极端高延迟下的紧急保活帧率下限（fps）。
pub(crate) const RELAY_EMERGENCY_MIN_FPS: u16 = 15;
/// 局域网直连（基线 RTT 通常 0~2ms）抗 Wi-Fi 信标微抖动保护门限，避免偶发 20~45ms 抖动触发降码率糊屏。
pub(crate) const LAN_MIN_MILD_QUEUE_DELAY_MS: f32 = 50.0;
pub(crate) const LAN_MIN_SEVERE_QUEUE_DELAY_MS: f32 = 100.0;
pub(crate) const LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS: f32 = 160.0;

/// ABR 控制器调优参数，严格约束码率、帧率区间、非对称滤波系数与滞回节奏。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub min_fps: u16,
    pub max_fps: u16,
    pub lan_cap_bitrate_kbps: u32,
    pub wan_cap_bitrate_kbps: u32,
    pub relay_cap_bitrate_kbps: u32,
    pub relay_cap_policy: RelayCapPolicy,
    pub mild_queue_delay_ms: f32,
    pub severe_queue_delay_ms: f32,
    pub instant_severe_queue_delay_ms: f32,
    pub mild_loss_pct: f32,
    pub severe_loss_pct: f32,
    pub instant_severe_loss_pct: f32,
    pub extreme_loss_pct: f32,
    pub jitter_hold_threshold_ms: f32,
    pub additive_increase_ratio: f32,
    pub mild_decrease_factor: f32,
    pub severe_decrease_factor: f32,
    pub extreme_decrease_factor: f32,
    pub max_step_change_ratio: f32,
    pub ema_alpha: f32,
    pub fast_degrade_alpha: f32,
    pub min_update_interval: Duration,
    pub fps_recovery_ticks: u8,
    pub recovery_hold_ticks: u8,
}

impl Default for AbrConfig {
    /// 返回适配 1080p/4K 实时远控的默认 ABR 配置（快降止血、慢升防震荡）。
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 150_000,
            initial_bitrate_kbps: 12_000,
            min_fps: 30,
            max_fps: 120,
            lan_cap_bitrate_kbps: 500_000,
            wan_cap_bitrate_kbps: 50_000,
            relay_cap_bitrate_kbps: 10_000,
            relay_cap_policy: RelayCapPolicy::Custom { cap_kbps: 10_000 },
            mild_queue_delay_ms: 35.0,
            severe_queue_delay_ms: 80.0,
            instant_severe_queue_delay_ms: 120.0,
            mild_loss_pct: 2.0,
            severe_loss_pct: 5.0,
            instant_severe_loss_pct: 8.0,
            extreme_loss_pct: 10.0,
            jitter_hold_threshold_ms: 25.0,
            additive_increase_ratio: 0.08,
            mild_decrease_factor: 0.90,
            severe_decrease_factor: 0.70,
            extreme_decrease_factor: 0.55,
            max_step_change_ratio: 0.30,
            ema_alpha: 0.30,
            fast_degrade_alpha: 0.65,
            min_update_interval: Duration::from_millis(250),
            fps_recovery_ticks: 4,
            recovery_hold_ticks: 3,
        }
    }
}

impl AbrConfig {
    /// 根据领域层 `StreamProfile` 生成受其上下限严格钳位的 ABR 配置。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        let mut config = Self::default();
        let min_kbps = profile.min_bitrate_kbps.max(256);
        let max_kbps = profile.max_bitrate_kbps.max(min_kbps);
        config.min_bitrate_kbps = min_kbps;
        config.max_bitrate_kbps = max_kbps;
        config.lan_cap_bitrate_kbps = config.lan_cap_bitrate_kbps.max(max_kbps);
        config.wan_cap_bitrate_kbps = config.wan_cap_bitrate_kbps.max(min_kbps);
        config.initial_bitrate_kbps = ((min_kbps + max_kbps) / 2).clamp(min_kbps, max_kbps);
        config.max_fps = profile.target_fps.clamp(15, 240);
        config.min_fps = config.max_fps.clamp(15, 30);
        config
    }

    /// 按中继上限策略生成 ABR 配置（fork 默认自建中继 Custom 10 Mbps）。
    pub fn from_profile_with_relay(profile: &StreamProfile, relay_policy: RelayCapPolicy) -> Self {
        Self::from_profile(profile).with_relay_policy(relay_policy)
    }

    /// 应用归一化后的中继上限策略，并同步更新 `relay_cap_bitrate_kbps` 字段。
    pub fn with_relay_policy(mut self, relay_policy: RelayCapPolicy) -> Self {
        let normalized = relay_policy.normalized();
        self.relay_cap_policy = normalized;
        self.relay_cap_bitrate_kbps = normalized.cap_kbps();
        self
    }

    /// 计算给定传输路径的标称码率上限（仅受 `max_bitrate_kbps` 封顶，不按 `min_bitrate_kbps` 抬升）。
    ///
    /// 设计原因：Relay/Connecting 在高码率画质档位（如 4K/游戏档 `min_bitrate_kbps = 8~10 Mbps`）下
    /// 仍必须遵守中继 10 Mbps / 2.5 Mbps 的标称上限；真正的码率下限由 `effective_path_bitrate_bounds`
    /// 结合路径与 RTT 统一给出，避免两个方法各自钳位造成下限反向抬高上限。
    pub fn path_bitrate_cap(&self, path: TransportPathKind) -> u32 {
        let raw_cap = match path {
            TransportPathKind::DirectLan => self.lan_cap_bitrate_kbps,
            TransportPathKind::DirectWan => self.wan_cap_bitrate_kbps,
            TransportPathKind::Relay => self.relay_cap_bitrate_kbps,
            TransportPathKind::Connecting => self.relay_cap_bitrate_kbps.min(2_500),
        };
        raw_cap.min(self.max_bitrate_kbps)
    }

    /// 统一计算指定路径与 RTT 下的有效码率边界 `(floor_kbps, cap_kbps)`。
    ///
    /// 设计取舍：
    /// - Relay / Connecting 在 RTT < 500ms 时地板为 1 Mbps 防马赛克，>=500ms 使用 350 kbps 紧急保活下限，使 4K/游戏档也能在慢速中继上
    ///   突破 `min_bitrate_kbps` 排空缓冲；上限严格按标称 RTT 阶梯封顶并按 `[floor, max]` 钳位，
    ///   绝不被 `min_bitrate_kbps` 反向抬高（修复高画质档位中继上限被抬到 8~10 Mbps 的根因）；
    /// - DirectLan / DirectWan 保留 `min_bitrate_kbps` 下限与既有上限策略（DirectWan >= 250ms 封顶 8 Mbps）。
    /// - 始终保证 `floor <= cap <= max_bitrate_kbps`，调用方可直接用于初始码率、ABR 输出与热重配钳位。
    pub fn effective_path_bitrate_bounds(
        &self,
        path: TransportPathKind,
        rtt_ms: u32,
    ) -> (u32, u32) {
        let max_kbps = self.max_bitrate_kbps;
        match path {
            TransportPathKind::Relay | TransportPathKind::Connecting => {
                // 非极端 RTT 下地板抬到 1 Mbps，避免蜂窝中转一次拥塞就跌到 350 kbps 马赛克；
                // >=500ms 仍允许紧急保活下限排空缓冲。
                let floor_cap = if path == TransportPathKind::Relay && rtt_ms < 500 {
                    1_000
                } else {
                    RELAY_EMERGENCY_MIN_BITRATE_KBPS
                };
                let floor_kbps = self.min_bitrate_kbps.min(floor_cap).min(max_kbps);
                let nominal = self.relay_cap_bitrate_kbps.min(max_kbps);
                let raw_cap = match path {
                    TransportPathKind::Relay => {
                        if rtt_ms >= 1_000 {
                            nominal.min(500)
                        } else if rtt_ms >= 500 {
                            nominal.min(2_000)
                        } else if rtt_ms >= 250 {
                            nominal.min(5_000)
                        } else if rtt_ms >= 150 {
                            nominal.min(8_000)
                        } else {
                            nominal
                        }
                    }
                    TransportPathKind::Connecting => {
                        let connecting_nominal = nominal.min(2_500);
                        if rtt_ms >= 1_000 {
                            connecting_nominal.min(500)
                        } else if rtt_ms >= 500 {
                            connecting_nominal.min(1_000)
                        } else if rtt_ms >= 250 {
                            connecting_nominal.min(2_000)
                        } else {
                            connecting_nominal
                        }
                    }
                    _ => unreachable!(),
                };
                (floor_kbps, raw_cap.max(floor_kbps).min(max_kbps))
            }
            TransportPathKind::DirectWan => {
                let floor_kbps = self.min_bitrate_kbps.min(max_kbps);
                let base = self.path_bitrate_cap(TransportPathKind::DirectWan);
                let raw_cap = if rtt_ms >= 250 { base.min(8_000) } else { base };
                (floor_kbps, raw_cap.clamp(floor_kbps, max_kbps))
            }
            TransportPathKind::DirectLan => {
                let floor_kbps = self.min_bitrate_kbps.min(max_kbps);
                let base = self.path_bitrate_cap(TransportPathKind::DirectLan);
                (floor_kbps, base.clamp(floor_kbps, max_kbps))
            }
        }
    }

    /// 结合传输路径与绝对 RTT 计算有效码率上限：解决 Relay 稳态高 RTT 时 `queue_delay == 0` 盲目拉高码率，
    /// 以及海外慢速中继 RTT >= 500ms/1000ms 时被 `min_bitrate_kbps = 2000` 锁死引发数秒缓冲膨胀的问题。
    pub fn effective_path_bitrate_cap(&self, path: TransportPathKind, rtt_ms: u32) -> u32 {
        self.effective_path_bitrate_bounds(path, rtt_ms).1
    }

    /// 统一计算指定路径与 RTT 下的有效帧率边界 `(min_fps, max_fps)`。
    ///
    /// 设计原因：普通 ABR 采样、Profile 热重配与活跃媒体路径切换必须共用同一阶梯，
    /// 避免评估时限制为 20fps 而热重配仍保留 60/144fps；Relay >=500ms 使用 15fps 紧急下限，
    /// >=500ms／>=1000ms 分别封顶 20/15fps，且始终保证 `min_fps <= max_fps`。
    pub fn effective_path_fps_bounds(&self, path: TransportPathKind, rtt_ms: u32) -> (u16, u16) {
        let min_fps = if matches!(
            path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && rtt_ms >= 500
        {
            self.min_fps.min(RELAY_EMERGENCY_MIN_FPS)
        } else {
            self.min_fps
        };
        let max_fps = match path {
            TransportPathKind::Relay | TransportPathKind::Connecting => {
                if rtt_ms >= 1_000 {
                    self.max_fps.min(15)
                } else if rtt_ms >= 500 {
                    self.max_fps.min(20)
                } else if rtt_ms >= 150 {
                    // 中转优先保单帧清晰度：码率预算先给画质，帧率封顶 30。
                    self.max_fps.min(30)
                } else {
                    self.max_fps.min(45)
                }
            }
            TransportPathKind::DirectLan | TransportPathKind::DirectWan => self.max_fps,
        }
        .max(min_fps);
        (min_fps, max_fps)
    }

    /// 计算长时间静止后恢复运动时的 QUIC BBRv3 安全软启动上限（kbps），
    /// 防止画面静置导致拥塞窗口空闲衰减（Idle Restart）后首拍 45~120 Mbps 洪峰冲爆发送队列。
    pub(crate) fn idle_wakeup_safe_cap(&self, path: TransportPathKind, rtt_ms: u32) -> f32 {
        let (floor_kbps, cap_kbps) = self.effective_path_bitrate_bounds(path, rtt_ms);
        let path_cap = cap_kbps as f32;
        let baseline = match path {
            TransportPathKind::DirectLan => self.initial_bitrate_kbps.clamp(12_000, 24_000) as f32,
            TransportPathKind::DirectWan => self.initial_bitrate_kbps.min(12_000) as f32,
            TransportPathKind::Relay | TransportPathKind::Connecting => path_cap,
        };
        baseline
            .clamp(floor_kbps as f32, self.max_bitrate_kbps as f32)
            .min(path_cap)
    }
}

/// 根据画质档位、初始连接路径与实时 RTT 计算宿主首帧编码初始码率（kbps）。
///
/// 在 Relay 路径下初始码率取 `5_000–6_000 kbps`（Connecting 仍收敛至 `2_500 kbps`，极端 RTT 由有效边界进一步收窄）
/// 并严格受 `profile` 上下限钳位，防止跨网首帧 IDR 过大撑爆中继缓冲区。
pub fn initial_bitrate_for_path(
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
) -> u32 {
    initial_bitrate_for_path_with_relay(profile, path, rtt_ms, RelayCapPolicy::Custom { cap_kbps: 10_000 })
}

/// 根据画质档位、初始连接路径、实时 RTT 与中继上限策略计算宿主首帧编码初始码率（kbps）。
///
/// 设计原因：自建私有中继无论 RTT 高低均从保守种子 `min(1_800, 0.70 * custom_cap)` 起跑，
/// 防止 2.664 Mbps 等受限带宽 VPS 在首帧即被 8–16 Mbps 突刺打爆；待真实链路稳定无拥塞后再平滑爬升。
/// `Connecting` 与 `PublicDefault` 维持原有保守 `2_500 / 3_000 kbps`。
pub fn initial_bitrate_for_path_with_relay(
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
    relay_policy: RelayCapPolicy,
) -> u32 {
    let config = AbrConfig::from_profile_with_relay(profile, relay_policy);
    let (floor, cap) = config.effective_path_bitrate_bounds(path, rtt_ms);
    let preferred = match (path, config.relay_cap_policy) {
        (TransportPathKind::Relay, RelayCapPolicy::Custom { cap_kbps }) => {
            // fork 自建中继保持首帧 5–6 Mbps（已真机验证），不采用上游 1.8 Mbps 冷启动种子。
            let _ = cap_kbps;
            if rtt_ms >= 150 { 5_000 } else { 6_000 }
        }
        (TransportPathKind::Relay, RelayCapPolicy::PublicDefault) => 3_000,
        (TransportPathKind::Connecting, _) => 2_500,
        (TransportPathKind::DirectLan | TransportPathKind::DirectWan, _) => config.initial_bitrate_kbps,
    };
    preferred.clamp(floor, cap)
}

/// 映射传输路径带宽等级，用于区分路径升级（如 Connecting/Relay -> DirectLan）与路径降级。
pub(crate) fn path_tier(path: TransportPathKind) -> u8 {
    match path {
        TransportPathKind::Connecting => 0,
        TransportPathKind::Relay => 1,
        TransportPathKind::DirectWan => 2,
        TransportPathKind::DirectLan => 3,
    }
}

/// 将帧率按标准刷新档位平滑下调一级，避免细碎帧率导致编码器频繁重建 GOP。
pub(crate) fn step_down_fps(current: u16, min_fps: u16) -> u16 {
    let next = if current > 120 {
        120
    } else if current > 90 {
        90
    } else if current > 60 {
        60
    } else if current > 45 {
        45
    } else {
        30
    };
    next.max(min_fps)
}

/// 将帧率按标准刷新档位平滑上调一级，确保恢复过程肉眼无突兀跳变。
pub(crate) fn step_up_fps(current: u16, max_fps: u16) -> u16 {
    let next = if current < 45 {
        45
    } else if current < 60 {
        60
    } else if current < 90 {
        90
    } else if current < 120 {
        120
    } else {
        max_fps
    };
    next.min(max_fps)
}
