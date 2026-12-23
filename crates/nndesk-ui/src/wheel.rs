//! 跨平台滚轮系统倍率归一化与按轴余量累积纯逻辑（零 OS/I/O 依赖）。
//!
//! 设计原因：锁定版 `gpui-pre-windows` 对 `ScrollDelta::Lines` 乘以系统
//! `SPI_GETWHEELSCROLLLINES/CHARS`（含 `0` 与 `WHEEL_PAGESCROLL = u32::MAX` 原值），
//! `gpui-pre-linux` 固定乘以 `3.0`，`gpui-pre-macos` 保持原始倍率 `1.0`。
//! 将反归一化与按轴余量累积集中在本模块，确保桌面远控画布与独立应用画布共用同一契约：
//! 整格保留离散语义（`high_resolution = false`），分数格与 `Pixels` 统一进入 `1/120` 高精度微步。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::ScrollDelta;
use nndesk_application::ReliableInputEvent;

/// 触控板/高精度像素滚动换算为 1 个标准滚轮刻度（120 微步）的逻辑像素基准。
pub const WHEEL_PIXELS_PER_NOTCH: f32 = 40.0;
/// 协议高精度滚轮模式（`high_resolution = true`）下每个标准刻度对应的微步数。
pub const WHEEL_MICRO_STEPS_PER_NOTCH: f32 = 120.0;
/// 系统滚轮倍率查询失败时的安全默认倍率（与 Windows/Linux 常见默认值一致）。
pub const DEFAULT_SYSTEM_SCROLL_LINES: f64 = 3.0;
/// 连续高精度滚动序列的空闲重置阈值（超过后清空余量与高精度模式锁定）。
pub const WHEEL_SEQUENCE_RESET_TIMEOUT: Duration = Duration::from_millis(300);

/// 浮点整数对齐容差：吸收 `u32::MAX as f32 / u32::MAX as f64`、`0.1px×10` 等微小舍入误差。
const WHEEL_EPSILON: f64 = 1e-6;

/// 单轴系统滚轮倍率语义，明确区分系统禁用（`0`）与真实倍率除法（含 `WHEEL_PAGESCROLL`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WheelAxisScale {
    /// 系统显式禁用该轴滚动（如 Windows SPI 返回 `0`），归一化输出恒为零。
    Disabled,
    /// 系统对 `ScrollDelta::Lines` 施加的正有限倍率，反归一化时除以该值。
    Scale(f64),
}

impl WheelAxisScale {
    /// 由 Windows `SPI_GETWHEELSCROLLLINES/CHARS` 查询结果构造单轴语义。
    ///
    /// 约束：`Some(0)` 显式禁用滚动；`Some(u32::MAX)`（`WHEEL_PAGESCROLL`）保留原值参与除法，
    /// 绝不回退为 `3.0` 以免反归一化算出 `~1.4e9` 格；仅查询失败（`None`）使用默认倍率 `3.0`。
    pub const fn from_windows_spi(raw: Option<u32>) -> Self {
        match raw {
            Some(0) => Self::Disabled,
            Some(value) => Self::Scale(value as f64),
            None => Self::Scale(DEFAULT_SYSTEM_SCROLL_LINES),
        }
    }

    /// 构造正有限倍率，非法值（非有限或 `<= 0`）回退 `1.0` 以避免除零或符号翻转。
    pub fn from_factor(factor: f64) -> Self {
        if factor.is_finite() && factor > 0.0 {
            Self::Scale(factor)
        } else {
            Self::Scale(1.0)
        }
    }

    /// 将该轴的 `ScrollDelta::Lines` 原始值反归一化为标准滚轮格数。
    pub fn normalize_lines(self, value: f32) -> f64 {
        let raw = f64::from(value);
        if !raw.is_finite() || raw == 0.0 {
            return 0.0;
        }
        match self {
            Self::Disabled => 0.0,
            Self::Scale(scale) if scale.is_finite() && scale > 0.0 => {
                let normalized = raw / scale;
                if normalized.is_finite() && normalized != 0.0 {
                    normalized
                } else {
                    0.0
                }
            }
            Self::Scale(_) => 0.0,
        }
    }
}

/// 跨平台系统滚轮归一化倍率配置（按水平 / 垂直双轴独立表达）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelSystemScrollScale {
    pub horizontal: WheelAxisScale,
    pub vertical: WheelAxisScale,
}

impl Default for WheelSystemScrollScale {
    fn default() -> Self {
        Self::identity()
    }
}

impl WheelSystemScrollScale {
    /// 单位倍率 `(1.0, 1.0)`：适用于 macOS 原生 `Lines` 以及默认测试桩。
    pub const fn identity() -> Self {
        Self {
            horizontal: WheelAxisScale::Scale(1.0),
            vertical: WheelAxisScale::Scale(1.0),
        }
    }

    /// Linux 锁定版 `gpui-pre-linux` 的默认倍率 `(3.0, 3.0)`（对应 `SCROLL_LINES = 3.0`）。
    pub const fn linux_default() -> Self {
        Self {
            horizontal: WheelAxisScale::Scale(DEFAULT_SYSTEM_SCROLL_LINES),
            vertical: WheelAxisScale::Scale(DEFAULT_SYSTEM_SCROLL_LINES),
        }
    }

    /// 由 Windows `SPI_GETWHEELSCROLLLINES`（垂直）与 `SPI_GETWHEELSCROLLCHARS`（水平）构造。
    pub const fn from_windows_spi(lines: Option<u32>, chars: Option<u32>) -> Self {
        Self {
            horizontal: WheelAxisScale::from_windows_spi(chars),
            vertical: WheelAxisScale::from_windows_spi(lines),
        }
    }

    /// 按显式 `(horizontal, vertical)` 倍率构造（非法值安全回退 `1.0`）。
    pub fn from_factors(horizontal: f64, vertical: f64) -> Self {
        Self {
            horizontal: WheelAxisScale::from_factor(horizontal),
            vertical: WheelAxisScale::from_factor(vertical),
        }
    }
}

/// 当前累积序列的输入源类型，用于在 `Lines` 与 `Pixels` 切换时自动清理旧余量。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WheelSource {
    Lines,
    Pixels,
}

/// 按轴维护滚轮余量与连续高精度序列状态的累加器。
///
/// 关键取舍：
/// - 统一以 `f64` 保存余量（高精度模式下单位为 `1/120` 微步），避免 `0.1px` 等小数累加漂移；
/// - 只要任一非零轴为分数格或来源为 `Pixels`，或当前仍处于未超时的连续高精度序列中，
///   双轴统一走 `high_resolution = true`，防止协议单一标志位来回抖动导致被控端反复清零余量；
/// - 单轴反转只清空发生反转的轴，零轴绝不清空另一轴正在累积的余量；
/// - 倍率变化、来源切换或空闲超过 `300ms` 自动重置余量与序列模式。
#[derive(Clone, Debug, Default)]
pub struct WheelDeltaAccumulator {
    remainder_x: f64,
    remainder_y: f64,
    last_activity: Option<Instant>,
    active_high_resolution: bool,
    last_source: Option<WheelSource>,
    last_scale: Option<WheelSystemScrollScale>,
}

impl WheelDeltaAccumulator {
    /// 创建空白的滚轮余量累加器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空双轴余量、序列模式与最近活动时间，用于失焦、切屏、换代及退出推流。
    pub fn reset(&mut self) {
        self.remainder_x = 0.0;
        self.remainder_y = 0.0;
        self.last_activity = None;
        self.active_high_resolution = false;
        self.last_source = None;
        self.last_scale = None;
    }

    /// 以当前单调时钟推入一次 GPUI 滚轮事件并尝试产出协议 `MouseWheel` 事件。
    pub fn push(
        &mut self,
        delta: ScrollDelta,
        scale: WheelSystemScrollScale,
    ) -> Option<ReliableInputEvent> {
        self.push_at(delta, scale, Instant::now())
    }

    /// 以显式时间戳 `now` 推入滚轮事件，便于测试确定性验证 `300ms` 空闲超时重置。
    pub fn push_at(
        &mut self,
        delta: ScrollDelta,
        scale: WheelSystemScrollScale,
        now: Instant,
    ) -> Option<ReliableInputEvent> {
        if let Some(last) = self.last_activity
            && now.saturating_duration_since(last) > WHEEL_SEQUENCE_RESET_TIMEOUT
        {
            self.reset();
        }
        if self.last_scale != Some(scale) {
            self.remainder_x = 0.0;
            self.remainder_y = 0.0;
            self.active_high_resolution = false;
            self.last_scale = Some(scale);
        }

        let (source, norm_x, norm_y) = match delta {
            ScrollDelta::Lines(lines) => (
                WheelSource::Lines,
                scale.horizontal.normalize_lines(lines.x),
                scale.vertical.normalize_lines(lines.y),
            ),
            ScrollDelta::Pixels(pixels) => {
                let ratio = f64::from(WHEEL_MICRO_STEPS_PER_NOTCH / WHEEL_PIXELS_PER_NOTCH);
                let x = sanitize_finite_nonzero(f64::from(f32::from(pixels.x)) * ratio);
                let y = sanitize_finite_nonzero(f64::from(f32::from(pixels.y)) * ratio);
                (WheelSource::Pixels, x, y)
            }
        };

        if norm_x == 0.0 && norm_y == 0.0 {
            return None;
        }

        if self.last_source != Some(source) {
            self.remainder_x = 0.0;
            self.remainder_y = 0.0;
            self.active_high_resolution = false;
            self.last_source = Some(source);
        }
        self.last_activity = Some(now);

        let use_high_res = match source {
            WheelSource::Pixels => {
                self.active_high_resolution = true;
                true
            }
            WheelSource::Lines => {
                let fractional = !is_whole_line(norm_x) || !is_whole_line(norm_y);
                if fractional {
                    self.active_high_resolution = true;
                }
                self.active_high_resolution
            }
        };

        let (step_x, step_y) = match (source, use_high_res) {
            (WheelSource::Pixels, _) => (norm_x, norm_y),
            (WheelSource::Lines, true) => {
                let micro = f64::from(WHEEL_MICRO_STEPS_PER_NOTCH);
                (norm_x * micro, norm_y * micro)
            }
            (WheelSource::Lines, false) => {
                let delta_x = clamp_whole_line(norm_x);
                let delta_y = clamp_whole_line(norm_y);
                self.remainder_x = 0.0;
                self.remainder_y = 0.0;
                return (delta_x != 0 || delta_y != 0).then_some(ReliableInputEvent::MouseWheel {
                    delta_x,
                    delta_y,
                    high_resolution: false,
                });
            }
        };

        apply_axis_step(&mut self.remainder_x, step_x);
        apply_axis_step(&mut self.remainder_y, step_y);

        let delta_x = extract_whole_steps(&mut self.remainder_x);
        let delta_y = extract_whole_steps(&mut self.remainder_y);
        if delta_x == 0 && delta_y == 0 {
            return None;
        }
        Some(ReliableInputEvent::MouseWheel {
            delta_x,
            delta_y,
            high_resolution: true,
        })
    }
}

/// 过滤 `NaN`、无穷大与 `-0.0`，避免污染余量或触发符号误判。
fn sanitize_finite_nonzero(value: f64) -> f64 {
    if value.is_finite() && value != 0.0 {
        value
    } else {
        0.0
    }
}

/// 判断归一化后的 `Lines` 值是否可视为整格（含容差对齐，吸收浮点除法尾差）。
fn is_whole_line(value: f64) -> bool {
    value == 0.0 || (value - value.round()).abs() <= WHEEL_EPSILON
}

/// 将已判定的整格 `Lines` 值安全钳制为协议 `i16`。
fn clamp_whole_line(value: f64) -> i16 {
    if !value.is_finite() || value == 0.0 {
        return 0;
    }
    value
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// 将单轴增量累加入余量；零值保持原余量不变，方向反转仅清空当前轴余量。
fn apply_axis_step(remainder: &mut f64, step: f64) {
    if !step.is_finite() || step == 0.0 {
        return;
    }
    if *remainder != 0.0 && (*remainder > 0.0) != (step > 0.0) {
        *remainder = 0.0;
    }
    *remainder += step;
}

/// 从单轴余量中提取可下发的整数微步，接近整数时对齐整数；溢出时钳制并清零避免遗留欠账。
fn extract_whole_steps(remainder: &mut f64) -> i16 {
    if !remainder.is_finite() {
        *remainder = 0.0;
        return 0;
    }
    let rounded = remainder.round();
    let aligned = if (*remainder - rounded).abs() <= WHEEL_EPSILON {
        rounded
    } else {
        *remainder
    };
    let whole = aligned.trunc();
    if whole == 0.0 {
        *remainder = aligned;
        return 0;
    }
    let min = f64::from(i16::MIN);
    let max = f64::from(i16::MAX);
    if whole < min || whole > max {
        // 异常大输入直接钳制输出并丢弃多余欠账，防止后续事件持续补吐滚动。
        *remainder = 0.0;
        return whole.clamp(min, max) as i16;
    }
    let next = aligned - whole;
    *remainder = if next.abs() <= WHEEL_EPSILON {
        0.0
    } else {
        next
    };
    whole as i16
}
