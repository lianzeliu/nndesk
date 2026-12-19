//! 跨回调相位连续的有状态线性重采样与声道混音器（`StatefulResampler`）。
//!
//! 根因设计说明：
//! 旧版无状态 `resample_and_remix_f32` 在每次 5~10ms 回调内独立对 `dst_frames` 取整重算步长，
//! 且末尾采用 `.min(src_frames - 1)` 截断并在下次回调清零相位，导致 `44.1kHz -> 48kHz`
//! 每秒约 100 次回调边界产生周期性相位跳变（100Hz 谐波底噪）。
//! 本模块通过 `f64` 精确比率步长、跨块保留小数相位余数与上一块末帧历史样本，使任意切块序列的输出
//! 与整段连续重采样保持数学等价。
//!
//! @author kongweiguang

/// 跨回调有状态窗函数 sinc 重采样与声道混音器。
///
/// 音质约束：线性插值在 44.1k↔48k 时镜像/混叠失真仅约 -30dB 量级，
/// 高频成分听感发毛、发刺（用户实测「音质差」主因之一）；此处用
/// Blackman 窗 sinc（半核宽 32 个源样本，降采样按截止频率展宽核并
/// 抗混叠），失真压到 -80dB 以下。历史样本与绝对输出相位跨块保留，
/// 任意切块与整段处理逐样本一致；代价约 32 个源样本（<1ms）群延迟。
#[derive(Clone, Debug)]
pub struct StatefulResampler {
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    /// 精确源/目标采样率步长 `src_rate / dst_rate`。
    step: f64,
    /// 抗混叠截止（源采样率归一化）：升采样 1.0，降采样 dst/src。
    cutoff: f64,
    /// sinc 半核宽（源样本数）。
    half_kernel: f64,
    /// 已混音到目标声道的源帧历史（交错），首帧绝对索引 `history_start`。
    history: std::collections::VecDeque<f32>,
    history_start: i64,
    /// 已接收源帧总数（绝对坐标右界）。
    total_in: i64,
    /// 下一个输出帧的源坐标位置。
    next_out_pos: f64,
}

impl StatefulResampler {
    /// 创建指定源格式到目标格式的有状态重采样器。
    pub fn new(src_rate: u32, src_channels: usize, dst_rate: u32, dst_channels: usize) -> Self {
        let safe_src = f64::from(src_rate.max(1));
        let safe_dst = f64::from(dst_rate.max(1));
        let cutoff = (safe_dst / safe_src).min(1.0);
        Self {
            src_rate,
            src_channels,
            dst_rate,
            dst_channels,
            step: safe_src / safe_dst,
            cutoff,
            half_kernel: 32.0 / cutoff,
            history: std::collections::VecDeque::new(),
            history_start: 0,
            total_in: 0,
            next_out_pos: 0.0,
        }
    }

    /// 返回当前配置的源采样率与声道数。
    pub const fn source_format(&self) -> (u32, usize) {
        (self.src_rate, self.src_channels)
    }

    /// 返回当前配置的目标采样率与声道数。
    pub const fn target_format(&self) -> (u32, usize) {
        (self.dst_rate, self.dst_channels)
    }

    /// 格式变化时原地更新并重置历史；格式未变保留连续相位。
    pub fn ensure_format(
        &mut self,
        src_rate: u32,
        src_channels: usize,
        dst_rate: u32,
        dst_channels: usize,
    ) {
        if self.src_rate != src_rate
            || self.src_channels != src_channels
            || self.dst_rate != dst_rate
            || self.dst_channels != dst_channels
        {
            *self = Self::new(src_rate, src_channels, dst_rate, dst_channels);
        }
    }

    /// 清空历史与相位（流中断重连或显式 flush）。
    pub fn reset(&mut self) {
        self.history.clear();
        self.history_start = 0;
        self.total_in = 0;
        self.next_out_pos = 0.0;
    }

    /// 处理一批交错 `f32` 输入，写入 `out`（先清空），更新跨块状态。
    /// 仅输出 sinc 核支撑完整的样本，保证切块方式不影响结果。
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty()
            || self.src_channels == 0
            || self.dst_channels == 0
            || self.src_rate == 0
            || self.dst_rate == 0
        {
            return;
        }
        let src_frames = input.len() / self.src_channels;
        if src_frames == 0 {
            return;
        }
        // 同采样率快路径：直通或纯声道混音，零相位损耗。
        if self.src_rate == self.dst_rate {
            if self.src_channels == self.dst_channels {
                out.extend_from_slice(&input[..src_frames * self.src_channels]);
            } else {
                out.reserve(src_frames * self.dst_channels);
                for frame_idx in 0..src_frames {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            frame_idx,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                }
            }
            return;
        }
        // 源帧先混音到目标声道进历史，sinc 只做时间轴变换。
        for frame_idx in 0..src_frames {
            for ch in 0..self.dst_channels {
                self.history.push_back(remix_channel_sample(
                    input,
                    frame_idx,
                    self.src_channels,
                    self.dst_channels,
                    ch,
                ));
            }
        }
        self.total_in += src_frames as i64;
        let ch = self.dst_channels;
        // 输出位置须满足右核支撑完整：pos + half_kernel < total_in。
        while self.next_out_pos + self.half_kernel < self.total_in as f64 {
            let pos = self.next_out_pos;
            let center = pos.floor() as i64;
            let lo = (pos - self.half_kernel).ceil() as i64;
            let hi = (pos + self.half_kernel).floor() as i64;
            let mut acc = vec![0.0f64; ch];
            let mut weight_sum = 0.0f64;
            for idx in lo..=hi {
                let x = (pos - idx as f64) * self.cutoff;
                let w = sinc(x) * blackman((pos - idx as f64) / self.half_kernel);
                weight_sum += w;
                let hist_idx = idx - self.history_start;
                if hist_idx >= 0 && (hist_idx as usize) * ch + ch <= self.history.len() {
                    let base = (hist_idx as usize) * ch;
                    for c in 0..ch {
                        acc[c] += w * f64::from(self.history[base + c]);
                    }
                }
                // 历史左界之外（流起始）按零处理，与整段处理一致。
            }
            let _ = center;
            let norm = if weight_sum.abs() > 1e-12 {
                1.0 / weight_sum
            } else {
                1.0
            };
            for c in 0..ch {
                out.push(((acc[c] * norm) as f32).clamp(-1.0, 1.0));
            }
            self.next_out_pos += self.step;
        }
        // 修剪不再需要的历史（保留左核支撑）。
        let keep_from = (self.next_out_pos - self.half_kernel).floor() as i64;
        while self.history_start < keep_from && self.history.len() >= ch {
            for _ in 0..ch {
                self.history.pop_front();
            }
            self.history_start += 1;
        }
    }
}

/// 归一化 sinc 函数 `sin(pi x)/(pi x)`。
fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

/// Blackman 窗，`t` 为归一化位置 `[-1, 1]`。
fn blackman(t: f64) -> f64 {
    if t.abs() >= 1.0 {
        0.0
    } else {
        let a = std::f64::consts::PI * t;
        0.42 + 0.5 * a.cos() + 0.08 * (2.0 * a).cos()
    }
}

/// 单次完整缓冲区的重采样与声道混音辅助函数（离线帧转换与单块兼容测试；
/// 流式回调请使用 `StatefulResampler`）。内部走同一窗函数 sinc 内核，
/// 尾部补零刷出核延迟并定长到精确目标帧数。
pub fn resample_and_remix_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || dst_channels == 0 || src_rate == 0 || dst_rate == 0
    {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }
    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    let mut resampler = StatefulResampler::new(src_rate, src_channels, dst_rate, dst_channels);
    resampler.process(input, out);
    // 补零刷出 sinc 核延迟尾巴，直到攒满目标帧数。
    let flush = vec![0.0f32; src_channels * 256];
    let mut scratch = Vec::new();
    while out.len() < dst_frames * dst_channels {
        resampler.process(&flush, &mut scratch);
        if scratch.is_empty() {
            break;
        }
        out.extend_from_slice(&scratch);
    }
    out.truncate(dst_frames * dst_channels);
    out.resize(dst_frames * dst_channels, 0.0);
}

use std::f32::consts::FRAC_1_SQRT_2;

/// 按源声道与目标声道拓扑提取或混音单个样本（符合 ITU-R BS.775 环绕声标准矩阵）：
/// - `5.1 (6ch)` / `7.1 (8ch)` / `4.0` 下混至双声道：保留前置左右主声道，并将中置 `FC`（`-3 dB`）与
///   后/侧环绕 `BL/BR/SL/SR`（`-3 dB`）混入对应声道（跳过 `LFE` 防止次低频相消），根治 5.1/7.1 电影人声丢失；
/// - 单/双声道上混至 `5.1 (6ch)` / `7.1 (8ch)` 播放端点：仅驱动前置 `FL (ch0)` 与 `FR (ch1)`，
///   其余 `FC / LFE / 环绕` 严格置 `0.0`，杜绝左声道串入低音炮轰头与声像偏斜；
/// - 多声道下混至单声道（Opus 麦克风 / AEC3 参考）：融合全部有效声道求均值，杜绝单边麦或中置人声哑音。
#[inline]
pub(crate) fn remix_channel_sample(
    input: &[f32],
    frame: usize,
    src_channels: usize,
    dst_channels: usize,
    dst_ch: usize,
) -> f32 {
    let base = frame * src_channels;
    if dst_channels == 1 {
        return downmix_frame_to_mono(&input[base..base + src_channels]);
    }
    if dst_channels == 2 {
        let (left, right) = downmix_or_upmix_frame_to_stereo(&input[base..base + src_channels]);
        return if dst_ch == 0 { left } else { right };
    }
    // 目标为多声道（4ch / 5.1 6ch / 7.1 8ch 等）：
    if src_channels == dst_channels {
        return input[base + dst_ch];
    }
    if src_channels <= 2 {
        return match dst_ch {
            0 => input[base],
            1 => {
                if src_channels == 2 {
                    input[base + 1]
                } else {
                    input[base]
                }
            }
            _ => 0.0,
        };
    }
    if dst_ch < src_channels {
        input[base + dst_ch]
    } else {
        0.0
    }
}

/// 将单帧任意声道切片按 ITU-R BS.775 规范转换为立体声 `(L, R)` 并做防削波限幅。
#[inline]
fn downmix_or_upmix_frame_to_stereo(frame_samples: &[f32]) -> (f32, f32) {
    match frame_samples.len() {
        0 => (0.0, 0.0),
        1 => (frame_samples[0], frame_samples[0]),
        2 => (frame_samples[0], frame_samples[1]),
        3 => {
            // 3.0: [FL, FR, FC]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c).clamp(-1.0, 1.0),
                (frame_samples[1] + c).clamp(-1.0, 1.0),
            )
        }
        4 => {
            // 4.0 Quad: [FL, FR, BL, BR]
            (
                (frame_samples[0] + frame_samples[2] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + frame_samples[3] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        5 => {
            // 5.0: [FL, FR, FC, BL, BR]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c + frame_samples[3] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + c + frame_samples[4] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        6 => {
            // 5.1 Surround (WAVEFORMATEXTENSIBLE): [FL, FR, FC, LFE, BL, BR]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c + frame_samples[4] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + c + frame_samples[5] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        7 => {
            // 6.1 Surround: [FL, FR, FC, LFE, BC, SL, SR]
            let mid = (frame_samples[2] + frame_samples[4] * FRAC_1_SQRT_2) * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + mid + frame_samples[5] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + mid + frame_samples[6] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        _ => {
            // 7.1 Surround 及更高阶: [FL, FR, FC, LFE, BL, BR, SL, SR, ...]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            let l = frame_samples[0] + c + (frame_samples[4] + frame_samples[6]) * FRAC_1_SQRT_2;
            let r = frame_samples[1] + c + (frame_samples[5] + frame_samples[7]) * FRAC_1_SQRT_2;
            (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0))
        }
    }
}

/// 将单帧任意声道切片下混为单声道样本（保留立体声与 5.1/7.1 中置及环绕声能量）。
#[inline]
pub(crate) fn downmix_frame_to_mono(frame_samples: &[f32]) -> f32 {
    match frame_samples.len() {
        0 => 0.0,
        1 => frame_samples[0],
        2 => 0.5 * (frame_samples[0] + frame_samples[1]),
        _ => {
            let (l, r) = downmix_or_upmix_frame_to_stereo(frame_samples);
            (0.5 * (l + r)).clamp(-1.0, 1.0)
        }
    }
}

/// 变比率 sinc 拉取式重采样器（播放端时钟差吸收专用）。
///
/// 与 WSOLA 删/插音高周期不同：音乐多声部时 WSOLA 拼接点相位无法
/// 同时对齐各声部，每约半秒一次拼接即爆音（用户真机日志 drift
/// 1500~3000ppm）。此处用 Blackman 窗 sinc（半核宽 32 源样本）按
/// 近乎恒定的比率连续取样，跨块相位连续，比率由上层慢速学习时钟差
/// 后保持恒定，波形无拼接、无调制。比率恰为 1 且相位为整数时直通
/// 拷贝，等速稳态逐样本原样输出。
#[derive(Clone, Debug)]
pub struct VariableRatioSincResampler {
    channels: usize,
    /// 源帧步长（>1 加速消费吸收生产过快，<1 减速）。
    step: f64,
    half_kernel: f64,
    history: std::collections::VecDeque<f32>,
    history_start: i64,
    total_in: i64,
    next_out_pos: f64,
}

impl VariableRatioSincResampler {
    /// 创建指定声道数的变比率 sinc 重采样器，初始比率 1。
    pub fn new(channels: usize) -> Self {
        Self {
            channels: channels.max(1),
            step: 1.0,
            half_kernel: 32.0,
            history: std::collections::VecDeque::new(),
            history_start: 0,
            total_in: 0,
            next_out_pos: 0.0,
        }
    }

    /// 设置源帧步长（钳制 ±1% 内，防异常比率飞车）。
    pub fn set_step(&mut self, step: f64) {
        self.step = step.clamp(0.99, 1.01);
    }

    /// 返回当前源帧步长。
    pub const fn step(&self) -> f64 {
        self.step
    }

    /// 推入交错源 PCM。
    pub fn push(&mut self, input: &[f32]) {
        let frames = input.len() / self.channels;
        self.history
            .extend(input[..frames * self.channels].iter().copied());
        self.total_in += frames as i64;
    }

    /// 返回尚未消费的源帧数（水位）。
    pub fn buffered_frames(&self) -> usize {
        (self.total_in as f64 - self.next_out_pos).max(0.0) as usize
    }

    /// 当前可完整拉取的输出帧数（sinc 右核支撑完整才计）。
    pub fn available_output_frames(&self) -> usize {
        let span = self.total_in as f64 - self.half_kernel - self.next_out_pos;
        if span <= 0.0 {
            0
        } else {
            (span / self.step) as usize
        }
    }

    /// 丢弃最旧 `frames` 源帧（积压硬上限回落）：推进读位置，
    /// 拼接淡化由调用方负责。
    pub fn drop_oldest(&mut self, frames: usize) {
        self.next_out_pos = (self.next_out_pos + frames as f64).min(self.total_in as f64);
        self.prune_history();
    }

    /// 拉取恰好 `dst.len()/channels` 输出帧；调用方须先用
    /// `available_output_frames` 确认足够，不足部分填零。
    pub fn pull(&mut self, dst: &mut [f32]) {
        let ch = self.channels;
        let frames = dst.len() / ch;
        let avail = self.available_output_frames().min(frames);
        // 等速直通快路径：比率 1 且整数相位逐样本原样拷贝。
        if self.step == 1.0 && self.next_out_pos.fract() == 0.0 {
            let start = (self.next_out_pos as i64 - self.history_start).max(0) as usize;
            for f in 0..avail {
                let base = (start + f) * ch;
                if base + ch <= self.history.len() {
                    for c in 0..ch {
                        dst[f * ch + c] = self.history[base + c];
                    }
                }
            }
            self.next_out_pos += avail as f64;
        } else {
            for f in 0..avail {
                let pos = self.next_out_pos;
                let lo = (pos - self.half_kernel).ceil() as i64;
                let hi = (pos + self.half_kernel).floor() as i64;
                let mut acc = [0.0f64; 8];
                let mut weight_sum = 0.0f64;
                for idx in lo..=hi {
                    let d = pos - idx as f64;
                    let w = sinc(d) * blackman(d / self.half_kernel);
                    weight_sum += w;
                    let hist_idx = idx - self.history_start;
                    if hist_idx >= 0 && (hist_idx as usize) * ch + ch <= self.history.len() {
                        let base = (hist_idx as usize) * ch;
                        for c in 0..ch.min(8) {
                            acc[c] += w * f64::from(self.history[base + c]);
                        }
                    }
                }
                let norm = if weight_sum.abs() > 1e-12 {
                    1.0 / weight_sum
                } else {
                    1.0
                };
                for c in 0..ch {
                    dst[f * ch + c] = ((acc[c.min(7)] * norm) as f32).clamp(-1.0, 1.0);
                }
                self.next_out_pos += self.step;
            }
        }
        for v in &mut dst[avail * ch..frames * ch] {
            *v = 0.0;
        }
        self.prune_history();
    }

    /// 修剪 sinc 左核不再需要的历史。
    fn prune_history(&mut self) {
        let keep_from = (self.next_out_pos - self.half_kernel - 1.0).floor() as i64;
        while self.history_start < keep_from && self.history.len() >= self.channels {
            for _ in 0..self.channels {
                self.history.pop_front();
            }
            self.history_start += 1;
        }
    }
}
