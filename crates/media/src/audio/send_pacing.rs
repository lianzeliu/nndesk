//! 被控端系统音频发送定速状态机（Moonlight 式发送节拍，纯逻辑、跨平台可单测）。
//!
//! 背景：采集端（WASAPI 事件唤醒、编码、跨线程通道）天然突发投递——一次唤醒
//! 可能连出数帧、随后数十毫秒无帧。旧泵收到即转发，突发与空洞原样上网，
//! 接收端抖动缓冲只能靠深缓冲硬扛，空洞处 PLC 拼接爆音。本模块把时间线
//! 所有权收归发送泵：严格按帧长（系统音频 20ms）节拍发包。
//!
//! 约束与取舍：
//! - 帧提前到达只等到节拍点再发，节拍是固定网格而非「上次发送 + 帧长」，
//!   否则每次发送迟到都会把相位整体后滑、延迟单调累积永不回收；
//! - 节拍点无帧则补一帧静音（载荷模板见 `opus_codec`），序号连续，
//!   接收端无需 PLC 猜测空洞；采集层因此不再补静音，避免同一段空洞
//!   被补两次、时间线被拉长（见 `win_wasapi_loopback`）；
//! - 迟到超过一拍（发送阻塞、任务被长时饿死）不追赶突发：只发当前一帧，
//!   节拍网格以当前时刻重新对齐，放弃已过期的历史节拍；
//! - 序号以「采集序号 + 偏移」重分配：补静音帧递增偏移，采集层内部丢帧
//!   留下的序号缺口原样保留给接收端 PLC；采集器重建导致序号归零时
//!   重新锚定偏移，使线上序号跨重建保持连续，不触发接收端流重置。
//!
//! 时间以调用方提供的单调 `Duration`（泵启动后流逝时长）表达，
//! 状态机本身不读时钟，便于虚拟时间单测。
//!
//! @author kongweiguang

use std::time::Duration;

/// 采集序号前跳超过此值视为采集器重建/序号重置而非真实丢帧。
///
/// 设计意图：真实丢帧缺口至多是队列深度量级（个位数）；重建后序号从 1
/// 重新开始，与上一序号的回绕差是接近 2^32 的巨值。取 100 万帧
/// （20ms 帧约 5.5 小时）为界，两类情形不会混淆。
const SEQ_RESET_JUMP_THRESHOLD: u32 = 1_000_000;

/// 一次补静音决策：线上序号与合成时间戳（上一已发帧时间戳 + 一帧长）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SilenceFrameStamp {
    /// 补静音帧的线上序号，与前后真实帧严格连续。
    pub seq: u32,
    /// 补静音帧的合成时间戳（微秒），保持单调递增一帧长。
    pub timestamp_us: u64,
}

/// 发送定速状态机：固定节拍网格 + 序号偏移重分配。
///
/// 调用协议：泵每轮先查 [`Self::next_deadline`]；有真实帧时调
/// [`Self::take_real_frame`]，返回 `None` 表示帧提前到达、须持有到节拍点
/// 再调；节拍点仍无帧时调 [`Self::take_silence_frame`] 补静音。
#[derive(Clone, Debug)]
pub struct AudioSendPacer {
    interval: Duration,
    next_beat: Option<Duration>,
    seq_offset: u32,
    last_capturer_seq: Option<u32>,
    last_sent_seq: Option<u32>,
    last_sent_timestamp_us: Option<u64>,
}

impl AudioSendPacer {
    /// 以帧长节拍创建定速器（系统音频传 20ms）；节拍未锚定前不补静音。
    pub fn new(interval: Duration) -> Self {
        Self {
            interval: interval.max(Duration::from_millis(1)),
            next_beat: None,
            seq_offset: 0,
            last_capturer_seq: None,
            last_sent_seq: None,
            last_sent_timestamp_us: None,
        }
    }

    /// 返回下一节拍点；首帧未发（节拍未锚定）时为 `None`，泵应阻塞等首帧。
    pub const fn next_deadline(&self) -> Option<Duration> {
        self.next_beat
    }

    /// 采集器重建/音频开关切换时解除节拍锚定：下一真实帧立即发送并重新
    /// 对齐网格；序号状态保留，线上序号跨重建连续。
    pub fn reset_beat(&mut self) {
        self.next_beat = None;
    }

    /// 尝试在 `now` 发送一帧真实帧，成功返回重分配后的线上序号。
    ///
    /// 帧提前到达（`now` 早于节拍点）返回 `None` 且不消耗任何状态，
    /// 调用方持有该帧到节拍点重试；首帧与迟到帧立即放行。
    /// 迟到超过一拍时节拍网格以 `now` 重新对齐，绝不连发追赶。
    pub fn take_real_frame(
        &mut self,
        now: Duration,
        capturer_seq: u32,
        timestamp_us: u64,
    ) -> Option<u32> {
        if let Some(beat) = self.next_beat
            && now < beat
        {
            return None;
        }
        let sent_seq = self.assign_real_seq(capturer_seq);
        self.last_capturer_seq = Some(capturer_seq);
        self.last_sent_seq = Some(sent_seq);
        self.last_sent_timestamp_us = Some(timestamp_us);
        self.advance_beat(now);
        Some(sent_seq)
    }

    /// 节拍点无真实帧时补一帧静音，返回其序号与合成时间戳。
    ///
    /// 首帧未发或尚未到节拍点时返回 `None`；一次调用至多补一帧，
    /// 泵被长时饿死后醒来也只补一帧并重新对齐，不倾泻静音突发。
    pub fn take_silence_frame(&mut self, now: Duration) -> Option<SilenceFrameStamp> {
        let beat = self.next_beat?;
        if now < beat {
            return None;
        }
        let seq = self.last_sent_seq?.wrapping_add(1);
        // 静音帧占用一个线上序号，后续真实帧整体后移一位保持连续；
        // 采集序号本身不推进，采集层丢帧缺口仍会原样暴露。
        self.seq_offset = self.seq_offset.wrapping_add(1);
        let timestamp_us = self
            .last_sent_timestamp_us
            .unwrap_or(0)
            .saturating_add(self.interval.as_micros() as u64);
        self.last_sent_seq = Some(seq);
        self.last_sent_timestamp_us = Some(timestamp_us);
        self.advance_beat(now);
        Some(SilenceFrameStamp { seq, timestamp_us })
    }

    /// 静音载荷模板不可用时跳过本节拍：只推进网格、不消耗序号。
    ///
    /// 约束：这是编码器初始化失败的降级路径，序号缺口留给接收端 PLC，
    /// 但节拍网格必须照常推进，否则泵会忙等在已过期的节拍点上。
    pub fn skip_beat(&mut self, now: Duration) {
        if self.next_beat.is_some_and(|beat| now >= beat) {
            self.advance_beat(now);
        }
    }

    /// 按「采集序号 + 偏移」分配线上序号，采集器重建时重新锚定偏移。
    ///
    /// 首帧直接沿用采集序号；后续帧与上一采集序号的回绕差为 0（重复）或
    /// 超过重置阈值（重建归零）时，把本帧锚定到上一线上序号的下一位。
    fn assign_real_seq(&mut self, capturer_seq: u32) -> u32 {
        if let (Some(last_capturer), Some(last_sent)) = (self.last_capturer_seq, self.last_sent_seq)
        {
            let delta = capturer_seq.wrapping_sub(last_capturer);
            if delta == 0 || delta > SEQ_RESET_JUMP_THRESHOLD {
                self.seq_offset = last_sent.wrapping_add(1).wrapping_sub(capturer_seq);
            }
        }
        capturer_seq.wrapping_add(self.seq_offset)
    }

    /// 发送一帧后推进节拍网格：正常推进一拍，迟到超过一拍则重新对齐。
    ///
    /// 取舍：迟到在一拍以内仍回网格（下一拍可能不足一帧长后到达），
    /// 保长期平均速率严格等于帧率；超过一拍说明历史节拍已无意义，
    /// 以当前时刻为新相位，杜绝为追赶网格而突发连发。
    fn advance_beat(&mut self, now: Duration) {
        self.next_beat = Some(match self.next_beat {
            Some(beat) if now < beat + self.interval => beat + self.interval,
            _ => now + self.interval,
        });
    }
}
