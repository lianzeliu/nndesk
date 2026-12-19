//! 被控端系统音频发送定速状态机（相位跟踪节拍，纯逻辑、跨平台可单测）。
//!
//! 背景：采集端（WASAPI 事件唤醒、编码、跨线程通道）天然突发投递——一次唤醒
//! 可能连出数帧、随后数十毫秒无帧。旧泵收到即转发，突发与空洞原样上网，
//! 接收端抖动缓冲只能靠深缓冲硬扛，空洞处 PLC 拼接爆音。本模块把时间线
//! 所有权收归发送泵：按帧长（系统音频 20ms）节拍发包。
//!
//! 关键修正（偶发爆音根因）：采集声卡晶振与泵的单调时钟是两个时钟，
//! 固定 20.000ms 网格下 ±100ppm 漂移每约 200 秒就积满/欠一帧——
//! 慢则节拍点无帧、硬插入一帧静音模板（真实波形→全零→真实波形，
//! 一声咔哒），快则积压单调增长直至队列溢出静默丢帧硬拼接。
//! 调度抖动让真实帧晚几毫秒到达也会触发同样的静音插入。
//! 因此节拍网格必须跟踪采集时钟而非与之对抗：
//! - 泵在帧到达时调 [`AudioSendPacer::note_arrival`] 记录到达相位误差
//!   （到达时刻 − 应发节拍，钳位 ±一帧长）；发送后下一节拍按误差的
//!   1/8 修正（慢速 PLL），长期平均发包率收敛到采集帧率，
//!   漂移被相位微调连续吸收，永不积满/欠帧；
//! - 提前 5ms 内到达的帧立即放行（相位容差），不为等节拍点人为
//!   引入相位敏感性；提前更多的突发帧仍逐拍摊平；
//! - 静音补帧只在真停滞时触发：节拍点后宽限两拍（40ms）仍无帧
//!   才补一帧，单次抖动/迟到绝不插入静音硬拼接；
//! - 迟到超过宽限（发送阻塞、任务被长时饿死）不追赶突发：只发
//!   当前一帧，节拍网格以当前时刻重新对齐，放弃已过期的历史节拍；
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
/// 相位容差：帧提前不超过此值到达即立即放行，不等节拍点。
/// 采集唤醒相位与节拍相位天然差数毫秒，硬等节拍点只增加延迟与
/// 相位敏感性；5ms 内的提前量由接收端 NetEq 水位无声吸收。
const EARLY_RELEASE_TOLERANCE: Duration = Duration::from_millis(5);
/// 静音补帧宽限拍数：节拍点后额外等两拍仍无帧才判定真停滞补静音。
/// 单次调度抖动/编码迟到（数毫秒至一拍量级）绝不插入静音硬拼接；
/// 真停滞时接收端先以 Expand 外推约 60ms，静音帧随后接续，
/// 拼接点落在已被 PLC 衰减的波形上而非响段正中。
const SILENCE_GRACE_BEATS: u32 = 2;
/// 相位 PLL 修正分母：每帧按到达相位误差的 1/8 修正下一节拍。
/// ±1000ppm 漂移下稳态相位误差约 16µs（远小于容差），随机抖动
/// ±5ms 只引起 ±0.6ms 节拍游走，接收端无感；积压突发时误差钳位
/// 一帧长，节拍每帧最多提前 2.5ms 加速排空积压而非连发突发。
const PHASE_CORRECTION_DIVISOR: i64 = 8;

/// 一次补静音决策：线上序号与合成时间戳（上一已发帧时间戳 + 一帧长）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SilenceFrameStamp {
    /// 补静音帧的线上序号，与前后真实帧严格连续。
    pub seq: u32,
    /// 补静音帧的合成时间戳（微秒），保持单调递增一帧长。
    pub timestamp_us: u64,
}

/// 发送定速状态机：相位跟踪节拍网格 + 序号偏移重分配。
///
/// 调用协议：帧从采集通道到达时先调 [`Self::note_arrival`] 记录相位，
/// 再调 [`Self::take_real_frame`]；返回 `None` 表示帧提前到达、须持有到
/// [`Self::next_deadline`] 再调。无帧时等到 [`Self::silence_deadline`]
/// 仍无帧才调 [`Self::take_silence_frame`] 补静音。
#[derive(Clone, Debug)]
pub struct AudioSendPacer {
    interval: Duration,
    next_beat: Option<Duration>,
    seq_offset: u32,
    last_capturer_seq: Option<u32>,
    last_sent_seq: Option<u32>,
    last_sent_timestamp_us: Option<u64>,
    /// 最近一帧到达相位误差（微秒，正=迟到），发送时用于修正下一节拍。
    arrival_phase_error_us: i64,
    /// 累计静音补帧次数（偶发爆音定位计数，泵层限频日志用）。
    silence_inserted: u64,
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
            arrival_phase_error_us: 0,
            silence_inserted: 0,
        }
    }

    /// 返回下一节拍点（提前帧持有到此时刻再发）；首帧未发时为 `None`。
    pub const fn next_deadline(&self) -> Option<Duration> {
        self.next_beat
    }

    /// 返回静音补帧判定时刻：节拍点后宽限两拍。
    /// 泵无帧时应等到此时刻再判定停滞，宽限内到达的真实帧直接发送，
    /// 绝不先补静音再把真实帧推迟一拍（旧行为是偶发咔哒主因）。
    pub fn silence_deadline(&self) -> Option<Duration> {
        self.next_beat
            .map(|beat| beat + self.interval * SILENCE_GRACE_BEATS)
    }

    /// 返回累计静音补帧次数，供泵层计数日志定位停滞拼接。
    pub const fn silence_inserted(&self) -> u64 {
        self.silence_inserted
    }

    /// 采集器重建/音频开关切换时解除节拍锚定：下一真实帧立即发送并重新
    /// 对齐网格；序号状态保留，线上序号跨重建连续。
    pub fn reset_beat(&mut self) {
        self.next_beat = None;
        self.arrival_phase_error_us = 0;
    }

    /// 记录一帧真实帧的到达时刻，换算相对应发节拍的相位误差。
    ///
    /// 约束：泵每收到一帧调用一次（含将被持有到节拍点的提前帧）；
    /// 误差钳位 ±一帧长，积压突发时多帧同相位到达只保留最近一帧的
    /// 误差，避免修正量被突发帧数放大。节拍未锚定时无相位可言，忽略。
    pub fn note_arrival(&mut self, now: Duration) {
        let Some(beat) = self.next_beat else {
            return;
        };
        let interval_us = self.interval.as_micros() as i64;
        let error_us = now.as_micros() as i64 - beat.as_micros() as i64;
        self.arrival_phase_error_us = error_us.clamp(-interval_us, interval_us);
    }

    /// 尝试在 `now` 发送一帧真实帧，成功返回重分配后的线上序号。
    ///
    /// 帧提前超过相位容差到达返回 `None` 且不消耗序号状态，调用方
    /// 持有该帧到节拍点重试；容差内提前、准时与迟到帧立即放行。
    /// 发送后下一节拍 = 本节拍 + 帧长 + 相位误差/8（PLL 跟踪采集
    /// 时钟）；迟到超过静音宽限说明历史节拍已无意义，网格以当前
    /// 时刻重新对齐，绝不连发追赶。
    pub fn take_real_frame(
        &mut self,
        now: Duration,
        capturer_seq: u32,
        timestamp_us: u64,
    ) -> Option<u32> {
        if let Some(beat) = self.next_beat
            && now + EARLY_RELEASE_TOLERANCE < beat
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

    /// 真停滞（超过静音宽限仍无真实帧）时补一帧静音，返回序号与合成时间戳。
    ///
    /// 首帧未发或宽限未到时返回 `None`；一次调用至多补一帧，泵被
    /// 长时饿死后醒来也只补一帧并重新对齐，不倾泻静音突发。
    /// 补帧计数累加供泵层日志——静音插入是波形拼接点，必须可观测。
    pub fn take_silence_frame(&mut self, now: Duration) -> Option<SilenceFrameStamp> {
        let deadline = self.silence_deadline()?;
        if now < deadline {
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
        self.silence_inserted = self.silence_inserted.saturating_add(1);
        self.arrival_phase_error_us = 0;
        self.advance_beat(now);
        Some(SilenceFrameStamp { seq, timestamp_us })
    }

    /// 静音模板不可用时跳过本节拍：只推进网格、不消耗序号。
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

    /// 发送一帧后推进节拍网格：正常推进一拍并按相位误差做 PLL 修正，
    /// 迟到超过静音宽限则以当前时刻重新对齐。
    ///
    /// 取舍：修正量为误差的 1/8，单帧抖动不引起节拍跳变，持续漂移
    /// 则被连续吸收、稳态相位误差收敛到微秒量级；超过宽限说明泵曾
    /// 长时停滞，旧网格相位已无参考价值，重新对齐杜绝追赶突发。
    fn advance_beat(&mut self, now: Duration) {
        self.next_beat = Some(match self.next_beat {
            Some(beat) if now < beat + self.interval * (SILENCE_GRACE_BEATS + 1) => {
                let correction_us = self.arrival_phase_error_us / PHASE_CORRECTION_DIVISOR;
                let next_us =
                    beat.as_micros() as i64 + self.interval.as_micros() as i64 + correction_us;
                Duration::from_micros(next_us.max(0) as u64)
            }
            _ => now + self.interval,
        });
        self.arrival_phase_error_us = 0;
    }
}
