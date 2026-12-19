//! 被控端采集侧静音补帧节奏与 WASAPI 设备位置间隙的纯逻辑状态机（跨平台可单测）。
//!
//! 根因背景：旧版 WASAPI 环回循环以「距上次采集满 10ms（恰为一帧）」为阈值主动补零帧。
//! 只要端点/进程环回的实际包周期大于 10ms、事件唤醒与包就绪存在竞态、或采集线程被
//! 视频编码等负载延迟唤醒，真实音频流中间就会被拼入 10~20ms 静音；产出速率随之超过
//! 实时消费速率，有界队列填满后又静默丢弃真实帧（且序号在消费端才分配，丢帧不留序号
//! 缺口，接收端 FEC/PLC 无从救援），表现为与网络无关的卡顿与爆音拼接。
//!
//! 本模块的约束：
//! - 只有持续无包达到 `min_gap`（至少数个设备周期）才判定为真静音并开始补帧；
//! - 一旦开始补帧，按帧长连续补齐以保持时间线速率，直到真实包到达为止，
//!   避免「每 40ms 补一簇 4 帧」的突发式投递；
//! - 单次补帧设上限，线程长时停滞后直接与单调时钟重新对齐，不向队列倾泻静音突发；
//! - 设备位置（`GetBuffer` 的 device position）出现间隙时，按间隙帧数补静音保持
//!   时间线，但扣除静音补帧已覆盖的部分，严禁双重补帧把时间线拉长。
//!
//! @author kongweiguang

use std::time::Duration;

/// 静音补帧判定间隙下限（40ms = WASAPI 共享模式缓冲时长，覆盖默认 10ms 设备周期数倍余量）。
pub const SILENCE_FILL_MIN_GAP_FLOOR_MS: u64 = 40;
/// 静音补帧判定间隙上限（设备周期异常大时也不让真静音断流超过此值才开始补帧）。
pub const SILENCE_FILL_MIN_GAP_CEIL_MS: u64 = 120;
/// 单次静音补帧上限（8 帧 = 80ms；超出说明采集线程曾长时停滞，直接重新对齐时钟）。
pub const SILENCE_FILL_MAX_CATCHUP_FRAMES: usize = 8;
/// 设备位置间隙补静音上限（100ms；更长间隙视为流重启/长静音，不回填历史时间线）。
pub const POSITION_GAP_FILL_MAX_MS: u64 = 100;

/// 由设备周期推导静音补帧判定间隙：`2 × 设备周期 + 一帧`，并钳位到
/// [`SILENCE_FILL_MIN_GAP_FLOOR_MS`]..=[`SILENCE_FILL_MIN_GAP_CEIL_MS`]。
///
/// 设计意图：包周期为 `P` 时，相邻包到达间隔恒为 `P`；判定间隙必须显著大于 `P`
/// 才能保证正常播放期间永不误补。设备周期未知时按默认 10ms 处理（间隙取下限 40ms）。
pub fn silence_fill_min_gap(device_period_ms: Option<u64>, frame_ms: u64) -> Duration {
    let period_ms = device_period_ms.unwrap_or(frame_ms).max(1);
    let gap_ms = (period_ms.saturating_mul(2).saturating_add(frame_ms))
        .clamp(SILENCE_FILL_MIN_GAP_FLOOR_MS, SILENCE_FILL_MIN_GAP_CEIL_MS);
    Duration::from_millis(gap_ms)
}

/// 一次静音补帧决策：应补的帧数，以及是否因超出追赶上限需要与单调时钟重新对齐。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SilenceFillPlan {
    /// 本次应补入时间线的静音帧数。
    pub frames: usize,
    /// 为 `true` 时调用方应把「上次活动时刻」直接重置为当前时刻，
    /// 而不是仅按 `frames × 帧长` 推进（放弃追赶已过期的历史静音）。
    pub resync_clock: bool,
}

/// 静音补帧状态机：真静音判定带迟滞，进入补帧状态后按帧长连续补齐。
#[derive(Clone, Debug)]
pub struct SilenceFillPlanner {
    frame_interval: Duration,
    min_gap: Duration,
    max_catchup_frames: usize,
    filling: bool,
}

impl SilenceFillPlanner {
    /// 以帧长与判定间隙创建补帧规划器（单次追赶上限取 [`SILENCE_FILL_MAX_CATCHUP_FRAMES`]）。
    pub fn new(frame_interval: Duration, min_gap: Duration) -> Self {
        Self {
            frame_interval: frame_interval.max(Duration::from_millis(1)),
            min_gap: min_gap.max(frame_interval),
            max_catchup_frames: SILENCE_FILL_MAX_CATCHUP_FRAMES,
            filling: false,
        }
    }

    /// 返回当前是否处于持续补帧状态（已判定真静音且尚未收到真实包）。
    pub const fn is_filling(&self) -> bool {
        self.filling
    }

    /// 收到真实采集包时调用：退出补帧状态，后续无包须重新跨过判定间隙才补帧。
    pub fn on_captured_packet(&mut self) {
        self.filling = false;
    }

    /// 按「距上次活动（真实包或已补静音帧对应时刻）的时长」规划本次补帧。
    ///
    /// 约束：未进入补帧状态且间隔小于判定间隙时恒返回 0 帧——这是防止把静音
    /// 拼进真实音频流的核心不变量，设备周期与唤醒抖动都不得突破。
    pub fn plan(&mut self, since_last_activity: Duration) -> SilenceFillPlan {
        if !self.filling && since_last_activity < self.min_gap {
            return SilenceFillPlan::default();
        }
        let due_frames = (since_last_activity.as_micros() / self.frame_interval.as_micros())
            .try_into()
            .unwrap_or(usize::MAX);
        if due_frames == 0 {
            return SilenceFillPlan::default();
        }
        self.filling = true;
        if due_frames > self.max_catchup_frames {
            SilenceFillPlan {
                frames: self.max_catchup_frames,
                resync_clock: true,
            }
        } else {
            SilenceFillPlan {
                frames: due_frames,
                resync_clock: false,
            }
        }
    }
}

/// WASAPI 设备位置间隙跟踪器：由相邻包的 device position 推导被驱动丢弃的帧数。
///
/// 典型触发：采集线程被延迟超过 40ms 环形缓冲，驱动覆盖旧数据并置
/// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`；此时按间隙补静音可保持接收端
/// 时间线速率，避免波形硬拼接爆音。
#[derive(Clone, Debug, Default)]
pub struct DevicePositionTracker {
    prev_end: Option<u64>,
}

impl DevicePositionTracker {
    /// 创建空跟踪器（首包只建立基线，不产生间隙）。
    pub fn new() -> Self {
        Self { prev_end: None }
    }

    /// 观测一个采集包的起始设备位置与帧数，返回其之前缺失的帧数（未钳位）。
    ///
    /// 边界处理：
    /// - 驱动恒报位置 0（部分进程环回/虚拟设备不提供位置）时不更新基线、恒返回 0；
    /// - 位置回退（流重启/位置重置）时只重建基线，不把回退误判为间隙；
    /// - 位置与上一包末尾严丝合缝时返回 0（正常连续流）。
    pub fn observe(&mut self, position: u64, frames: u64) -> u64 {
        if position == 0 && self.prev_end.is_some_and(|end| end > 0) {
            return 0;
        }
        let gap = match self.prev_end {
            Some(prev_end) if position > prev_end => position - prev_end,
            _ => 0,
        };
        self.prev_end = Some(position.saturating_add(frames));
        gap
    }
}

/// 计算设备位置间隙实际应补的静音帧数：扣除静音补帧已覆盖帧数并钳位到上限。
///
/// 约束：静音补帧与位置间隙描述的是同一段无声时间线，两者相加会把时间线
/// 拉长并最终挤爆有界队列丢真实帧，故必须先扣减已补部分。
pub fn position_gap_fill_frames(
    gap_frames: u64,
    already_filled_frames: u64,
    max_fill_frames: u64,
) -> u64 {
    gap_frames
        .saturating_sub(already_filled_frames)
        .min(max_fill_frames)
}
