//! 控制中心画质参数纯模型：`BitrateChoice`（`1~500 Mbps`）、连续滑块松手提交判定与真彩/HDR 硬件互斥仲裁。
//!
//! 拆离自 `control_center_quality.rs` 以保持单文件 `<500` 行高内聚且便于纯状态单测直接复用。
//!
//! @author kongweiguang

use nndesk_domain::{ChromaSubsampling, ColorDepth, QualityPreset, StreamProfile, VideoCodecKind};

/// 码率档位显式选择状态：与帧率、色度采样、位深解耦，确保切换其他画质项时不破坏「自动」高亮。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BitrateChoice {
    /// 自动（ABR 自适应码率，上限 45 Mbps）
    Auto,
    /// 固定档位预设（kbps：`30_000` 高码率 / `14_000` 均衡 / `8_000` 流畅）
    Preset(u32),
    /// 手动自定义码率（kbps：`1_000..=500_000`，对应 `1..=500 Mbps`）
    Custom(u32),
}

impl Default for BitrateChoice {
    /// 新会话默认高码率档位（30 Mbps），已有用户选择不覆盖。
    fn default() -> Self {
        Self::Preset(Self::ORIGINAL_KBPS)
    }
}

impl BitrateChoice {
    /// 自定义码率滑块下限（Mbps）。
    pub const MIN_CUSTOM_MBPS: u32 = 1;
    /// 自定义码率滑块上限（Mbps）。
    pub const MAX_CUSTOM_MBPS: u32 = 500;
    /// 自动档位默认码率上限（kbps），与 `StreamProfile::balanced()` 保持一致。
    pub const AUTO_MAX_KBPS: u32 = 45_000;
    /// 高码率档位（30 Mbps = 30,000 kbps）。
    pub const ORIGINAL_KBPS: u32 = 30_000;
    /// 均衡档位（14 Mbps = 14,000 kbps）。
    pub const ULTRA_HD_KBPS: u32 = 14_000;
    /// 流畅档位（8 Mbps = 8,000 kbps）。
    pub const HD_KBPS: u32 = 8_000;
    /// 步进快捷微调增量（Mbps）。
    pub const CUSTOM_STEP_MBPS: i32 = 5;

    /// 返回当前选择对应的码率上限（kbps）。
    pub const fn max_bitrate_kbps(self) -> u32 {
        match self {
            Self::Auto => Self::AUTO_MAX_KBPS,
            Self::Preset(kbps) | Self::Custom(kbps) => kbps,
        }
    }

    /// 返回与当前码率上限匹配的保底最低码率（kbps）。
    pub const fn min_bitrate_kbps(self) -> u32 {
        let max = self.max_bitrate_kbps();
        let sixth = max / 6;
        if sixth < 512 { 512 } else { sixth }
    }

    /// 返回当前档位对应的整数 Mbps 展示值（钳制在 `1..=500`）。
    pub const fn display_mbps(self) -> u32 {
        let mbps = self.max_bitrate_kbps() / 1_000;
        if mbps < Self::MIN_CUSTOM_MBPS {
            Self::MIN_CUSTOM_MBPS
        } else if mbps > Self::MAX_CUSTOM_MBPS {
            Self::MAX_CUSTOM_MBPS
        } else {
            mbps
        }
    }

    /// 按给定 Mbps 增量步进自定义码率，并安全钳制在 `1..=500 Mbps` 范围内。
    pub fn step_custom(self, delta_mbps: i32) -> Self {
        let base = self.display_mbps() as i32;
        let next = (base + delta_mbps)
            .clamp(Self::MIN_CUSTOM_MBPS as i32, Self::MAX_CUSTOM_MBPS as i32)
            as u32;
        Self::Custom(next * 1_000)
    }

    /// 将当前码率档位写入目标 `StreamProfile`。
    pub fn apply_to_profile(self, profile: &mut StreamProfile) {
        profile.max_bitrate_kbps = self.max_bitrate_kbps();
        profile.min_bitrate_kbps = self.min_bitrate_kbps();
        profile.quality_preset = match self {
            Self::Auto => QualityPreset::Balanced,
            Self::Preset(_) | Self::Custom(_) => QualityPreset::Custom,
        };
    }

    /// 从已保存的串流配置恢复码率策略高亮，确保重连沿用上次设置而非重置自动。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        match profile.max_bitrate_kbps {
            Self::ORIGINAL_KBPS => Self::Preset(Self::ORIGINAL_KBPS),
            Self::ULTRA_HD_KBPS => Self::Preset(Self::ULTRA_HD_KBPS),
            Self::HD_KBPS => Self::Preset(Self::HD_KBPS),
            _ if profile.quality_preset == QualityPreset::Balanced => Self::Auto,
            kbps => Self::Custom(kbps),
        }
    }

    /// 判断当前是否处于「自动」高亮态。
    pub const fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// 处理自定义码率滑块事件：拖动期间（`is_release = false`）仅返回预览 Mbps 不发信令，
/// 松手瞬间（`is_release = true`）且已启用自定义码率时才返回待下发的 `BitrateChoice::Custom`。
pub fn resolve_bitrate_slider_event(
    custom_enabled: bool,
    is_release: bool,
    raw_mbps: f32,
) -> (u32, Option<BitrateChoice>) {
    let clamped = if raw_mbps.is_finite() {
        (raw_mbps.round() as i64).clamp(
            i64::from(BitrateChoice::MIN_CUSTOM_MBPS),
            i64::from(BitrateChoice::MAX_CUSTOM_MBPS),
        ) as u32
    } else {
        30
    };
    let commit = (custom_enabled && is_release).then_some(BitrateChoice::Custom(clamped * 1_000));
    (clamped, commit)
}

/// 仲裁「真彩 4:4:4」与「10-bit HDR」硬件互斥联动关系，返回更新后的 `StreamProfile` 与明确中文 Toast 文案。
pub fn resolve_chroma_hdr_transition(
    current: &StreamProfile,
    target_chroma: Option<ChromaSubsampling>,
    target_hdr: Option<bool>,
    hw_mutually_exclusive: bool,
) -> (StreamProfile, String) {
    let mut next = current.clone();
    if let Some(chroma) = target_chroma {
        next.chroma = chroma;
        if chroma == ChromaSubsampling::Yuv444 {
            let mut switched_codec = false;
            let mut turned_off_hdr = false;
            if next.preferred_codec == VideoCodecKind::H264 {
                next.preferred_codec = VideoCodecKind::Hevc;
                switched_codec = true;
            }
            if hw_mutually_exclusive && next.color_depth == ColorDepth::Bit10 {
                next.color_depth = ColorDepth::Bit8;
                turned_off_hdr = true;
            }
            let note = match (turned_off_hdr, switched_codec) {
                (true, _) => "已开启锐利 4:4:4；与 10-bit HDR 硬件互斥，已自动关闭 HDR".to_owned(),
                (false, true) => "已开启锐利 4:4:4，编码器已自动切换为 HEVC".to_owned(),
                (false, false) => "已切换为锐利 4:4:4".to_owned(),
            };
            return (next, note);
        }
        return (next, "已切换为常规 4:2:0".to_owned());
    }

    if let Some(enable_hdr) = target_hdr {
        next.color_depth = if enable_hdr {
            ColorDepth::Bit10
        } else {
            ColorDepth::Bit8
        };
        if !enable_hdr {
            return (next, "已关闭 10-bit HDR".to_owned());
        }
        let mut switched_codec = false;
        let mut downgraded_chroma = false;
        if next.preferred_codec == VideoCodecKind::H264 {
            next.preferred_codec = VideoCodecKind::Hevc;
            switched_codec = true;
        }
        if hw_mutually_exclusive && next.chroma == ChromaSubsampling::Yuv444 {
            next.chroma = ChromaSubsampling::Yuv420;
            downgraded_chroma = true;
        }
        let note = match (downgraded_chroma, switched_codec) {
            (true, _) => {
                "已开启 10-bit HDR；与锐利 4:4:4 硬件互斥，已自动切回常规 4:2:0".to_owned()
            }
            (false, true) => "已开启 10-bit HDR，编码器已自动切换为 HEVC".to_owned(),
            (false, false) => "已开启 10-bit HDR".to_owned(),
        };
        return (next, note);
    }

    (next, "画质配置已生效".to_owned())
}

/// 关闭「硬件编解码加速」处于软编解码模式时的能力限制统一提示文案。
pub const SOFTWARE_CODEC_LIMIT_NOTE: &str =
    "软编解码模式仅支持 H.264 常规 4:2:0 (8-bit)，请先开启「硬件编解码加速」";

/// 校验软编解码模式（`!hardware_codec_enabled`）下对 `HEVC`/`AV1`、`真彩 4:4:4` 或 `HDR` 的请求：
/// 若当前处于软编解码模式且请求超出 H.264 + YUV420 + 8-bit 能力范围，返回明确引导文案以拦截乐观假切换。
pub fn guard_software_codec_profile_change(
    hardware_codec_enabled: bool,
    target_codec: Option<VideoCodecKind>,
    target_chroma: Option<ChromaSubsampling>,
    target_hdr: Option<bool>,
) -> Option<&'static str> {
    if hardware_codec_enabled {
        return None;
    }
    let disallowed = matches!(
        target_codec,
        Some(VideoCodecKind::Hevc | VideoCodecKind::Av1)
    ) || target_chroma == Some(ChromaSubsampling::Yuv444)
        || target_hdr == Some(true);
    disallowed.then_some(SOFTWARE_CODEC_LIMIT_NOTE)
}

/// 在途编码/色度/HDR 切换请求：仅在 `update_profile` 受理后建立，等待 `negotiation_revision` 推进后结算真实结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingQualityCodecChange {
    pub requested_codec: VideoCodecKind,
    pub requested_chroma: ChromaSubsampling,
    pub requested_depth: ColorDepth,
    pub baseline_codec: VideoCodecKind,
    pub baseline_chroma: ChromaSubsampling,
    pub baseline_depth: ColorDepth,
    pub baseline_negotiation_revision: u64,
    pub expect_h264_downgrade_note: bool,
    pub submitted_at: std::time::Instant,
}

/// 在途编码/色度/HDR 切换遇到新协商快照时的结算结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QualityCodecSettlement {
    /// 尚未收到更新的 `NegotiateStream`，继续保持单飞禁用态。
    StillPending,
    /// 协商已落到目标格式（`h264_downgraded` 标识切回 H.264 同步关闭了 4:4:4/HDR10）。
    Applied { h264_downgraded: bool },
    /// 被控端返回了不同格式且本快照已自带新的 `adjustment_reasons`，交由该横幅单次展示。
    AdjustedByHostReason,
    /// 被控端回退到请求前基线格式且未附带新原因说明。
    Failed,
    /// 被控端钳制为既非目标也非基线的其他可用格式。
    Clamped,
}

/// 计算当前会话实际生效的 `(codec, chroma, color_depth)` 三元组（优先权威 `negotiated`，缺省回退 `profile`）。
pub fn effective_quality_format(
    profile: &StreamProfile,
    negotiated: Option<&nndesk_application::StreamNegotiation>,
) -> (VideoCodecKind, ChromaSubsampling, ColorDepth) {
    match negotiated {
        Some(neg) => (neg.selected_codec, neg.chroma, neg.color_depth),
        None => (profile.preferred_codec, profile.chroma, profile.color_depth),
    }
}

/// 按协商修订号与权威 `StreamNegotiation` 结算在途切换状态；
/// 设计原因：与 `adjustment_reasons` 协同去重，避免主机说明降级原因时同时弹出两条重复横幅。
pub fn settle_pending_quality_codec_change(
    pending: &PendingQualityCodecChange,
    negotiation_revision: u64,
    negotiated: Option<&nndesk_application::StreamNegotiation>,
    has_new_host_adjustment_reason: bool,
) -> QualityCodecSettlement {
    if negotiation_revision <= pending.baseline_negotiation_revision {
        return QualityCodecSettlement::StillPending;
    }
    let Some(neg) = negotiated else {
        return QualityCodecSettlement::StillPending;
    };
    let actual = (neg.selected_codec, neg.chroma, neg.color_depth);
    let requested = (
        pending.requested_codec,
        pending.requested_chroma,
        pending.requested_depth,
    );
    if actual == requested {
        return QualityCodecSettlement::Applied {
            h264_downgraded: pending.expect_h264_downgrade_note,
        };
    }
    if has_new_host_adjustment_reason {
        return QualityCodecSettlement::AdjustedByHostReason;
    }
    let baseline = (
        pending.baseline_codec,
        pending.baseline_chroma,
        pending.baseline_depth,
    );
    if actual == baseline {
        QualityCodecSettlement::Failed
    } else {
        QualityCodecSettlement::Clamped
    }
}

/// 判定控制中心「HEVC」胶囊按钮是否应禁用并返回点击置灰项时应展示的本地化提示文案。
pub fn hevc_pill_disabled_reason(
    hw_enabled: bool,
    local_supports_hevc: bool,
    format_pending: bool,
) -> Option<&'static str> {
    if format_pending {
        return Some("正在切换编码器…");
    }
    if !hw_enabled {
        return Some("软编解码模式仅支持 H.264 常规 4:2:0 (8-bit)，请先开启「硬件编解码加速」");
    }
    if !local_supports_hevc {
        return Some("当前设备组合不支持 HEVC");
    }
    None
}
