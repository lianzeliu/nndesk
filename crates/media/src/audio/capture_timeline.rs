//! 采集端时间轴对齐与序号映射的纯逻辑层（跨平台可测，平台采集线程只负责取数与执行）：
//! - [`WasapiTimelineAligner`]：按 WASAPI `GetBuffer` 返回的 device position 与期望下一帧位置
//!   精确对齐——位置超前插入等量静音、位置滞后裁掉重叠帧、不连续标志或超限缺口重置期望。
//!   取代旧版“无包且时钟推进就按墙钟补零”的做法：迟到的数据包随后拼在假静音之后会重复
//!   计入时间轴，正是持续爆音的根源；只有拿到真实数据包时才能判定缺口大小。
//! - [`CaptureSeqMapper`]：把采集块序号（分帧时分配、丢块留缺口）映射为输出帧序号，
//!   缺口等量透传给接收端抖动缓冲做 PLC，而不是硬拼接；后端重绑导致块序号重置时
//!   输出序号只前进不回退。
//!
//! @author kongweiguang

/// 单次位置缺口允许插入静音的上限（500ms）：超过视为流重启/设备切换，重置期望而非塞半秒静音。
#[cfg(any(windows, test))]
pub(crate) const MAX_SILENCE_INSERT_MS: u64 = 500;
/// 块序号跳变被视为真实丢块缺口的上限（10 万帧 = 1000 秒）：超过视为后端重置，输出只前进一格。
const MAX_PLAUSIBLE_SEQ_GAP: u64 = 100_000;

/// WASAPI 数据包到达时的时间轴对齐动作（由采集线程执行，纯逻辑层只做判定）。
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TimelineAlignment {
    /// 位置与期望一致（或首包建立期望），整包原样进入重采样。
    Aligned,
    /// 位置超前期望：包前存在真实缺口，先插入等量静音帧再接本包。
    InsertSilence { src_frames: u64 },
    /// 位置滞后期望：包头与已发出的时间轴重叠，裁掉重叠帧后接剩余部分。
    TrimOverlap { src_frames: u64 },
    /// 整包都落在已发出的时间轴内（重复/迟到包），整包丢弃且期望不回退。
    DropFullyOverlapped,
    /// 驱动报告不连续（DATA_DISCONTINUITY / TIMESTAMP_ERROR）或缺口超限：
    /// 不插静音、不裁剪，重置期望到本包末尾，并标记下一块 discontinuity 触发淡入。
    ResetDiscontinuity,
}

/// WASAPI device position 时间轴对齐器：只保存期望下一帧位置与不连续计数，不持有任何平台句柄。
#[cfg(any(windows, test))]
pub(crate) struct WasapiTimelineAligner {
    expected_next_position: Option<u64>,
    max_silence_src_frames: u64,
    discontinuity_count: u64,
}

#[cfg(any(windows, test))]
impl WasapiTimelineAligner {
    /// 按流采样率创建对齐器；静音插入上限为 [`MAX_SILENCE_INSERT_MS`] 对应的源帧数。
    pub(crate) fn new(src_rate: u32) -> Self {
        Self {
            expected_next_position: None,
            max_silence_src_frames: u64::from(src_rate) * MAX_SILENCE_INSERT_MS / 1000,
            discontinuity_count: 0,
        }
    }

    /// 返回累计不连续次数（驱动标志或超限缺口触发的重置）。
    pub(crate) const fn discontinuity_count(&self) -> u64 {
        self.discontinuity_count
    }

    /// 对一个刚取到的数据包做位置对齐判定，并推进/重置期望下一帧位置。
    ///
    /// `device_position` 为 `GetBuffer` 返回的本包首帧设备位置（源采样帧单位），
    /// `num_frames` 为本包帧数，`discontinuity_flag` 为驱动不连续/时间戳错误标志。
    /// 判定规则：标志命中直接重置；位置超前且缺口在上限内插入等量静音，超限重置；
    /// 位置滞后裁掉重叠部分，整包重叠则整包丢弃且期望保持不变（绝不回退）。
    pub(crate) fn on_packet(
        &mut self,
        device_position: u64,
        num_frames: u64,
        discontinuity_flag: bool,
    ) -> TimelineAlignment {
        let packet_end = device_position.saturating_add(num_frames);
        if discontinuity_flag {
            self.discontinuity_count = self.discontinuity_count.saturating_add(1);
            self.expected_next_position = Some(packet_end);
            return TimelineAlignment::ResetDiscontinuity;
        }
        let Some(expected) = self.expected_next_position else {
            // 首包只建立期望基准，不对流启动前的未知时间轴做任何补偿。
            self.expected_next_position = Some(packet_end);
            return TimelineAlignment::Aligned;
        };
        if device_position > expected {
            let gap = device_position - expected;
            self.expected_next_position = Some(packet_end);
            if gap <= self.max_silence_src_frames {
                TimelineAlignment::InsertSilence { src_frames: gap }
            } else {
                // 缺口大到不可能是调度抖动（流重启/设备切换），塞静音只会拖长延迟，
                // 按不连续处理：重置期望并让下一块淡入。
                self.discontinuity_count = self.discontinuity_count.saturating_add(1);
                TimelineAlignment::ResetDiscontinuity
            }
        } else if device_position < expected {
            let overlap = expected - device_position;
            if overlap >= num_frames {
                // 整包已在发出过的时间轴内，丢弃且期望不回退，避免下一包误判缺口补静音。
                TimelineAlignment::DropFullyOverlapped
            } else {
                self.expected_next_position = Some(packet_end);
                TimelineAlignment::TrimOverlap {
                    src_frames: overlap,
                }
            }
        } else {
            self.expected_next_position = Some(packet_end);
            TimelineAlignment::Aligned
        }
    }
}

/// 采集块序号到输出帧序号的单调映射器。
///
/// 块序号在分帧时分配，队列满/池耗尽丢弃的块会留下序号缺口；映射时缺口等量透传，
/// 接收端据此知道丢了几帧并做 PLC 隐藏，而不是把前后波形硬拼接爆音。
/// 后端热重绑后块序号从头计数，调用 [`CaptureSeqMapper::note_backend_reset`] 清除
/// 上一后端基准，输出序号继续前进、绝不回退（回退会被接收端当作旧流丢弃）。
pub(crate) struct CaptureSeqMapper {
    last_chunk_seq: Option<u64>,
    next_output_seq: u32,
}

impl CaptureSeqMapper {
    /// 创建映射器，输出序号从 1 起（与既有线缆序号起点一致）。
    pub(crate) const fn new() -> Self {
        Self {
            last_chunk_seq: None,
            next_output_seq: 1,
        }
    }

    /// 后端重绑/切换后清除上一后端的块序号基准：新后端首块只让输出前进一格。
    pub(crate) fn note_backend_reset(&mut self) {
        self.last_chunk_seq = None;
    }

    /// 把一个采集块序号映射为输出帧序号并推进状态。
    ///
    /// 与上一块的差值即步进：连续块步进 1，丢了 N 块步进 N+1（缺口透传）；
    /// 差值为 0（重复）或大到不可能是真实丢块（后端未通知的序号重置）时只步进 1，
    /// 保证输出严格单调。编码失败时调用方仍应先映射再丢弃该帧，让缺口可见。
    pub(crate) fn map_chunk_seq(&mut self, chunk_seq: u64) -> u32 {
        let step = match self.last_chunk_seq {
            None => 1,
            Some(prev) => {
                let delta = chunk_seq.wrapping_sub(prev);
                if delta == 0 || delta > MAX_PLAUSIBLE_SEQ_GAP {
                    1
                } else {
                    // delta 已被上限钳制在 u32 范围内。
                    delta as u32
                }
            }
        };
        self.last_chunk_seq = Some(chunk_seq);
        let output = self.next_output_seq.wrapping_add(step - 1);
        self.next_output_seq = output.wrapping_add(1);
        output
    }
}

#[cfg(test)]
#[path = "../../tests/suites/capture_timeline.rs"]
mod capture_timeline_tests;
