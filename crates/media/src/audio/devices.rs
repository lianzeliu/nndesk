//! 跨平台音频输出（播放/环回）与输入（麦克风）端点枚举、保序去重、中英文虚拟声卡识别及按 ID/名称精确选择器。
//!
//! 根因设计说明：
//! 1. **输出与输入严格隔离**：无输出设备时绝不跨流向回退打开物理麦克风；
//! 2. **多 Pin / 多宿主重复端点保序去重**：Windows NVIDIA High Definition Audio 等显卡音频驱动在多路 DP/HDMI
//!    或同型号双显示器场景下会注册多个 `FriendlyName` 完全相同的活跃 `IMMDevice`（如两个 `PHL 279P1 (NVIDIA High Definition Audio)`），
//!    且部分平台后端可能返回同 ID 重复项。`deduplicate_audio_devices` 在数据源头按稳定端点 `id` 与归一化名称做保序去重，
//!    同名冲突时优先保留当前系统活跃默认端点（`is_default == true`）的真实 GUID；
//! 3. **中英文虚拟声卡识别**：同时覆盖英文（`VB-Audio` / `CABLE Input` / `Virtual Audio`）与中文（`虚拟音频` / `UU远程虚拟音频设备` / `虚拟声卡`）。
//!
//! @author kongweiguang

use cpal::{
    Device, Host,
    traits::{DeviceTrait, HostTrait},
};
use nndesk_application::AppError;
pub use nndesk_domain::AudioDeviceBrief;

/// 常见虚拟音频线/虚拟麦克风渲染端点名称特征表（小写子串与中文关键字匹配）。
const VIRTUAL_MIC_RENDER_PATTERNS: &[&str] = &[
    "cable input",
    "vb-audio",
    "virtual audio",
    "virtual cable",
    "blackhole",
    "voicemeeter",
    "nndesk virtual",
    "nndesk mic",
    "virtual mic",
    "steam streaming microphone",
    "gameviewer",
    "uuremote",
    "uu remote",
    "oray virtual",
    "虚拟音频",
    "虚拟声卡",
    "虚拟麦克风",
];

/// 常见虚拟扬声器/无头虚拟音频渲染端点名称特征表（小写子串与中文关键字匹配）。
const VIRTUAL_SPEAKER_PATTERNS: &[&str] = &[
    "virtual speaker",
    "nndesk virtual speaker",
    "steam streaming speakers",
    "virtual audio",
    "vb-audio",
    "cable input",
    "blackhole",
    "voicemeeter",
    "虚拟音频",
    "虚拟声卡",
    "虚拟扬声器",
];

/// 音频端点描述信息类型别名：直接对齐领域契约 `nndesk_domain::AudioDeviceBrief`，
/// 供 `CodecCapabilities` 能力上报、控制中心「声音 / 外设」下拉菜单与端口热切换零转换共享。
pub type AudioDeviceInfo = AudioDeviceBrief;

/// 虚拟声卡驱动家族分类，用于确保虚拟麦克风注入渲染端与录音端严格落在同一声卡家族，根治多虚拟声卡错配哑麦 Bug。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VirtualAudioFamily {
    Nndesk,
    VbCable,
    SteamStreaming,
    Voicemeeter,
    UuRemote,
    ToDesk,
    GenericVirtual,
}

impl VirtualAudioFamily {
    /// 返回虚拟声卡家族自动选择优先级（数值越小优先级越高）。
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::Nndesk => 0,
            Self::VbCable => 1,
            Self::SteamStreaming => 2,
            Self::Voicemeeter => 3,
            Self::UuRemote => 4,
            Self::ToDesk => 5,
            Self::GenericVirtual => 6,
        }
    }

    /// 返回面向用户界面与诊断提示的中文驱动家族名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nndesk => "NNDesk 虚拟音频",
            Self::VbCable => "VB-Cable 虚拟声卡",
            Self::SteamStreaming => "Steam 虚拟声卡",
            Self::Voicemeeter => "VoiceMeeter 虚拟声卡",
            Self::UuRemote => "UU 远程虚拟音频",
            Self::ToDesk => "ToDesk 虚拟音频",
            Self::GenericVirtual => "通用虚拟声卡",
        }
    }
}

/// 严格同家族成对绑定的虚拟麦克风路由方案（渲染注入端 + 系统默认录音端）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PairedVirtualMicRoute {
    /// 所属虚拟声卡家族。
    pub family: VirtualAudioFamily,
    /// 虚拟声卡音频注入目标渲染设备 ID。
    pub render_device_id: String,
    /// 虚拟声卡音频注入目标渲染设备名称。
    pub render_device_name: String,
    /// 虚拟声卡被控端系统默认录音设备 ID。
    pub capture_device_id: String,
    /// 虚拟声卡被控端系统默认录音设备名称。
    pub capture_device_name: String,
}

/// 纯函数：将中英文音频端点友好名称归类到对应虚拟声卡家族；普通物理扬声器/耳机/麦克风返回 `None`。
///
/// 排序约束：`VoiceMeeter` 必须在 `VB-Audio` 之前识别，避免 `VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)`
/// 被误归入 `VbCable` 而与真正的 `CABLE Output` 错配。
pub fn classify_virtual_audio_family(device_name: &str) -> Option<VirtualAudioFamily> {
    let lower = device_name.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("nndesk")
        && (lower.contains("virtual")
            || lower.contains("mic")
            || lower.contains("audio")
            || lower.contains("speaker")
            || lower.contains("虚拟"))
    {
        return Some(VirtualAudioFamily::Nndesk);
    }
    if lower.contains("voicemeeter") {
        return Some(VirtualAudioFamily::Voicemeeter);
    }
    if lower.contains("vb-audio") || lower.contains("cable input") || lower.contains("cable output")
    {
        return Some(VirtualAudioFamily::VbCable);
    }
    if lower.contains("steam streaming") {
        return Some(VirtualAudioFamily::SteamStreaming);
    }
    if lower.contains("uu远程虚拟")
        || lower.contains("uuremote")
        || lower.contains("uu remote")
        || lower.contains("gameviewer")
    {
        return Some(VirtualAudioFamily::UuRemote);
    }
    if lower.contains("todesk virtual audio")
        || lower.contains("oray virtual")
        || (lower.contains("todesk")
            && (lower.contains("virtual") || lower.contains("audio") || lower.contains("虚拟")))
    {
        return Some(VirtualAudioFamily::ToDesk);
    }
    if lower.contains("virtual audio")
        || lower.contains("virtual cable")
        || lower.contains("virtual mic")
        || lower.contains("virtual microphone")
        || lower.contains("virtual speaker")
        || lower.contains("blackhole")
        || lower.contains("scream")
        || lower.contains("虚拟音频")
        || lower.contains("虚拟声卡")
        || lower.contains("虚拟麦克风")
        || lower.contains("虚拟扬声器")
    {
        return Some(VirtualAudioFamily::GenericVirtual);
    }
    None
}

/// 纯函数：从在线渲染与录音设备列表中枚举全部严格同家族成对可用的虚拟麦克风路由（按家族优先级稳定排序并去重）。
///
/// 对齐约束：与 `nndesk-infrastructure::platform::win_audio_state::enumerate_paired_virtual_mic_devices` 逐项一致。
pub fn enumerate_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
) -> Vec<PairedVirtualMicRoute> {
    let virtual_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = render_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();
    let virtual_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = capture_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();

    if virtual_renders.is_empty() || virtual_captures.is_empty() {
        return Vec::new();
    }

    let mut ranked_captures: Vec<(usize, &AudioDeviceBrief, VirtualAudioFamily)> = virtual_captures
        .iter()
        .enumerate()
        .map(|(idx, &(dev, fam))| (idx, dev, fam))
        .collect();
    ranked_captures.sort_by_key(|(idx, dev, fam)| {
        (
            fam.priority_rank(),
            capture_role_penalty(*fam, &dev.name),
            *idx,
        )
    });

    let mut routes = Vec::new();
    for (_, cap_dev, family) in ranked_captures {
        let Some(render_dev) = pick_best_render_for_family(&virtual_renders, family, Some(cap_dev))
        else {
            continue;
        };
        let duplicate = routes.iter().any(|existing: &PairedVirtualMicRoute| {
            existing.family == family
                && (existing.capture_device_id.eq_ignore_ascii_case(&cap_dev.id)
                    || existing
                        .capture_device_name
                        .eq_ignore_ascii_case(&cap_dev.name))
        });
        if !duplicate {
            routes.push(build_paired_route(family, render_dev, cap_dev));
        }
    }
    routes
}

/// 计算同家族录音端角色惩罚值（供单选与全量枚举共用）。
fn capture_role_penalty(family: VirtualAudioFamily, friendly_name: &str) -> u8 {
    let lower = friendly_name.to_lowercase();
    match family {
        VirtualAudioFamily::SteamStreaming => u8::from(!lower.contains("microphone")),
        VirtualAudioFamily::VbCable | VirtualAudioFamily::Voicemeeter => {
            u8::from(!(lower.contains("output") || lower.contains("out")))
        }
        _ => 0,
    }
}

/// 纯函数：从在线渲染与录音设备列表中解析严格同家族成对的虚拟麦克风路由。
///
/// 根因保障：
/// - 渲染端（注入音频）与录音端（切换系统默认麦）必须归属同一 `VirtualAudioFamily`，绝不跨声卡混配；
/// - 若指定 `preferred` 命中了某个成对虚拟声卡家族的渲染或录音端点（按 ID 或名称子串），优先选中该家族并精确跟随；
/// - 若某虚拟声卡仅存在单边（如只有虚拟扬声器但无同家族录音端），不判为可用虚拟麦克风；
/// - 若不存在任何成对虚拟声卡，返回 `None`，绝不回退物理扬声器或物理麦克风。
pub fn resolve_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
    preferred: Option<&str>,
) -> Option<PairedVirtualMicRoute> {
    let pref = normalize_device_selector(preferred);

    let virtual_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = render_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();
    let virtual_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = capture_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();

    if virtual_renders.is_empty() || virtual_captures.is_empty() {
        return None;
    }

    if let Some(pref_selector) = pref.as_deref() {
        let matched_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = virtual_captures
            .iter()
            .copied()
            .filter(|(dev, _)| device_matches_selector(dev, pref_selector))
            .collect();
        let matched_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = virtual_renders
            .iter()
            .copied()
            .filter(|(dev, _)| device_matches_selector(dev, pref_selector))
            .collect();

        // 依次尝试所有命中录音端所属家族，避免首个命中单边残缺设备时漏掉后续已命中的成对偏好声卡。
        let mut tried_capture_families = Vec::new();
        for &(_, family) in &matched_captures {
            if tried_capture_families.contains(&family) {
                continue;
            }
            tried_capture_families.push(family);
            if let Some(cap_dev) = pick_best_capture_for_family(&matched_captures, family, None)
                && let Some(render_dev) =
                    pick_best_render_for_family(&matched_renders, family, Some(cap_dev)).or_else(
                        || pick_best_render_for_family(&virtual_renders, family, Some(cap_dev)),
                    )
            {
                return Some(build_paired_route(family, render_dev, cap_dev));
            }
        }

        // 若命中录音端均无配对渲染端，再依次尝试所有命中渲染端所属家族。
        let mut tried_render_families = Vec::new();
        for &(_, family) in &matched_renders {
            if tried_render_families.contains(&family) {
                continue;
            }
            tried_render_families.push(family);
            if let Some(render_dev) = pick_best_render_for_family(&matched_renders, family, None)
                && let Some(cap_dev) =
                    pick_best_capture_for_family(&virtual_captures, family, Some(render_dev))
            {
                return Some(build_paired_route(family, render_dev, cap_dev));
            }
        }
    }

    const PRIORITY_ORDER: [VirtualAudioFamily; 7] = [
        VirtualAudioFamily::Nndesk,
        VirtualAudioFamily::VbCable,
        VirtualAudioFamily::SteamStreaming,
        VirtualAudioFamily::Voicemeeter,
        VirtualAudioFamily::UuRemote,
        VirtualAudioFamily::ToDesk,
        VirtualAudioFamily::GenericVirtual,
    ];

    for family in PRIORITY_ORDER {
        if let Some(cap_dev) = pick_best_capture_for_family(&virtual_captures, family, None)
            && let Some(render_dev) =
                pick_best_render_for_family(&virtual_renders, family, Some(cap_dev))
        {
            return Some(build_paired_route(family, render_dev, cap_dev));
        }
    }
    None
}

/// 构造 `PairedVirtualMicRoute` 结果结构体。
fn build_paired_route(
    family: VirtualAudioFamily,
    render_dev: &AudioDeviceBrief,
    capture_dev: &AudioDeviceBrief,
) -> PairedVirtualMicRoute {
    PairedVirtualMicRoute {
        family,
        render_device_id: render_dev.id.clone(),
        render_device_name: render_dev.name.clone(),
        capture_device_id: capture_dev.id.clone(),
        capture_device_name: capture_dev.name.clone(),
    }
}

/// 剥离 `cpal` 端点 ID 可能携带的宿主前缀（如 `wasapi:` / `coreaudio:` / `alsa:`），与原生 COM Endpoint ID 对齐。
fn strip_audio_host_prefix(selector: &str) -> &str {
    for prefix in ["wasapi:", "coreaudio:", "alsa:", "pipewire:", "jack:"] {
        if let Some(rest) = selector
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .and_then(|_| selector.get(prefix.len()..))
        {
            return rest.trim();
        }
    }
    selector
}

/// 判断给定音频设备是否按精确 ID（兼容 `wasapi:` 等宿主前缀双向对齐）或非空大小写不敏感名称子串命中选择器。
fn device_matches_selector(dev: &AudioDeviceBrief, selector: &str) -> bool {
    let trimmed_sel = selector.trim();
    if trimmed_sel.is_empty() {
        return false;
    }
    let stripped_sel = strip_audio_host_prefix(trimmed_sel);
    let dev_id = dev.id.trim();
    if !dev_id.is_empty() {
        let stripped_dev_id = strip_audio_host_prefix(dev_id);
        if dev_id.eq_ignore_ascii_case(trimmed_sel)
            || dev_id.eq_ignore_ascii_case(stripped_sel)
            || stripped_dev_id.eq_ignore_ascii_case(trimmed_sel)
            || stripped_dev_id.eq_ignore_ascii_case(stripped_sel)
        {
            return true;
        }
    }
    let lower_sel = stripped_sel.to_lowercase();
    let dev_name_lower = dev.name.trim().to_lowercase();
    if dev_name_lower.is_empty() {
        return false;
    }
    dev_name_lower.contains(&lower_sel) || lower_sel.contains(&dev_name_lower)
}

/// 在同一虚拟声卡家族中挑选最匹配的渲染注入端点（优先真实麦克风注入端与同类子通道名）。
///
/// 对齐约束：与 `nndesk-infrastructure::platform::win_audio_state::pick_best_render_for_family` 保持逐项一致，
/// 严禁基础设施层与媒体层出现选端漂移。
fn pick_best_render_for_family<'a>(
    virtual_renders: &[(&'a AudioDeviceBrief, VirtualAudioFamily)],
    family: VirtualAudioFamily,
    counterpart_capture: Option<&AudioDeviceBrief>,
) -> Option<&'a AudioDeviceBrief> {
    virtual_renders
        .iter()
        .enumerate()
        .filter(|(_, (_, fam))| *fam == family)
        .min_by_key(|(idx, (dev, _))| {
            let lower = dev.name.to_lowercase();
            let role_penalty: u8 = match family {
                VirtualAudioFamily::SteamStreaming => u8::from(!lower.contains("microphone")),
                VirtualAudioFamily::VbCable | VirtualAudioFamily::Voicemeeter => {
                    u8::from(!lower.contains("input"))
                }
                _ => u8::from(!is_virtual_mic_render_endpoint_name(&dev.name)),
            };
            let overlap_bonus = counterpart_capture
                .map(|cap| shared_subchannel_score(&dev.name, &cap.name))
                .unwrap_or(0);
            (role_penalty, std::cmp::Reverse(overlap_bonus), *idx)
        })
        .map(|(_, (dev, _))| *dev)
}

/// 在同一虚拟声卡家族中挑选最匹配的录音端点（优先输出口/麦克风端与同类子通道名）。
fn pick_best_capture_for_family<'a>(
    virtual_captures: &[(&'a AudioDeviceBrief, VirtualAudioFamily)],
    family: VirtualAudioFamily,
    counterpart_render: Option<&AudioDeviceBrief>,
) -> Option<&'a AudioDeviceBrief> {
    virtual_captures
        .iter()
        .enumerate()
        .filter(|(_, (_, fam))| *fam == family)
        .min_by_key(|(idx, (dev, _))| {
            let role_penalty = capture_role_penalty(family, &dev.name);
            let overlap_bonus = counterpart_render
                .map(|ren| shared_subchannel_score(&ren.name, &dev.name))
                .unwrap_or(0);
            (role_penalty, std::cmp::Reverse(overlap_bonus), *idx)
        })
        .map(|(_, (dev, _))| *dev)
}

/// 计算两个同家族端点名称的共有特征词得分（用于多通道如 `CABLE-A` / `CABLE-B`、`VAIO` / `AUX` 精确配对）。
fn shared_subchannel_score(render_name: &str, capture_name: &str) -> usize {
    let tokenize = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| {
                !c.is_alphanumeric() && c != '-' && !('\u{4e00}'..='\u{9fff}').contains(&c)
            })
            .filter(|tok| {
                !tok.is_empty()
                    && !matches!(
                        *tok,
                        "input" | "output" | "in" | "out" | "speakers" | "microphone" | "mic"
                    )
            })
            .map(str::to_owned)
            .collect()
    };
    let a = tokenize(render_name);
    let b = tokenize(capture_name);
    a.iter().filter(|tok| b.contains(tok)).count()
}

/// 默认设备的后端身份快照（优先按唯一后端端点 `id` 精确匹配，仅在无 `id` 时回退按名称匹配）。
struct DefaultEndpointIdentity {
    id: Option<String>,
    name: Option<String>,
}

impl DefaultEndpointIdentity {
    /// 从默认 `cpal::Device` 提取唯一端点 ID 与友好名称。
    fn from_device(dev: &Device) -> Self {
        let id = dev
            .id()
            .ok()
            .map(|d| d.id().trim().to_owned())
            .filter(|s| !s.is_empty());
        let name = dev
            .description()
            .ok()
            .map(|d| d.name().trim().to_owned())
            .filter(|s| !s.is_empty());
        Self { id, name }
    }

    /// 判断给定候选设备是否命中系统默认端点：当双方均具备后端唯一 `id` 时严格比较 `id`，
    /// 防止同名非默认 HDMI/DP 端口被误标为默认设备。
    fn matches(&self, candidate_id: &str, candidate_name: &str) -> bool {
        if let Some(def_id) = &self.id
            && !candidate_id.is_empty()
        {
            return def_id.eq_ignore_ascii_case(candidate_id);
        }
        self.name.as_deref().is_some_and(|def_name| {
            normalize_display_name_key(def_name) == normalize_display_name_key(candidate_name)
        })
    }
}

/// 判断音频输出端点名称是否属于虚拟音频线/虚拟麦克风渲染端点（支持中英文且不区分大小写）。
///
/// 设计原因：供被控端自动探测虚拟麦克风注入通道（含 `CABLE Input`、`UU远程虚拟音频设备` 等），
/// 严格排除物理扬声器与耳机端点，避免主控端麦克风语音在宿主机物理外放产生回声。
pub fn is_virtual_mic_render_endpoint_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    VIRTUAL_MIC_RENDER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 判断音频输出端点名称是否属于虚拟扬声器/虚拟音频端点（供无物理音箱的无头被控端绑定环回渲染源）。
pub fn is_virtual_speaker_endpoint_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    VIRTUAL_SPEAKER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 扫描本机全部 `cpal` 音频输出设备，返回首个命中虚拟麦克风渲染端点特征的设备名称。
///
/// 约束说明：只读枚举不打开音频流；未安装虚拟声卡驱动时返回 `None`，绝不回退默认物理扬声器。
pub fn probe_virtual_mic_render_device() -> Option<String> {
    enumerate_audio_output_devices()
        .into_iter()
        .find(|dev| is_virtual_mic_render_endpoint_name(&dev.name))
        .map(|dev| dev.name)
}

/// 扫描本机渲染与录音端点，解析严格同家族成对可用的虚拟麦克风路由（注入渲染端 + 默认录音端）。
///
/// 根因约束：仅当同一虚拟声卡同时具备在线渲染端与录音端时返回 `Some`，杜绝单边虚拟扬声器误报或跨声卡错配哑麦。
pub fn probe_paired_virtual_mic(preferred: Option<&str>) -> Option<PairedVirtualMicRoute> {
    let renders = enumerate_audio_output_devices();
    let captures = enumerate_audio_input_devices();
    resolve_paired_virtual_mic_devices(&renders, &captures, preferred)
}

/// 只读探测本机是否存在严格成对可用的虚拟麦克风端点（同时存在同家族渲染端与录音端）。
///
/// 设计原因：替代旧版 `probe_virtual_mic_render_device().is_some() || has_audio_playback_endpoint()`，
/// 确保 `supports_mic_passthrough` 仅反映真实虚拟麦克风直通能力，绝不将物理音箱误报为虚拟麦克风。
pub fn has_paired_virtual_mic_endpoint() -> bool {
    probe_paired_virtual_mic(None).is_some()
}

/// 扫描本机输出设备中可用的虚拟扬声器端点信息（用于无默认物理播放设备时安全兜底环回）。
///
/// 安全约束：仅在 `output_devices()` 渲染流向中检索虚拟扬声器，严禁访问任何 `input_devices()`。
pub fn probe_virtual_speaker_output_device() -> Option<AudioDeviceInfo> {
    enumerate_audio_output_devices()
        .into_iter()
        .find(|dev| is_virtual_speaker_endpoint_name(&dev.name))
}

/// 归一化设备选择器文本：`None`、空串、`"default"` 或 `"auto"` 均视为自动选择/跟随系统默认设备。
pub fn normalize_device_selector(selector: Option<&str>) -> Option<String> {
    let trimmed = selector?.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 对原始音频设备列表按稳定端点 `id` 与归一化展示名称执行保序去重，并将默认设备稳定置顶。
///
/// 去重与冲突消解规则：
/// - 过滤空白名称项，规范化首尾及连续多余空白；
/// - 若存在重复 `id` 或重复归一化名称（例如 NVIDIA HDA 为多路 DP 注册的两个同名显示器音频端点），
///   仅保留单个条目：当后续重复项为当前活跃默认端点（`is_default == true`）而既有项非默认时，
///   原地替换为该活跃默认端点的真实 `id` 与标记，确保用户点击时绑定到活跃发声端点；
/// - 最后按 `is_default` 执行稳定排序（默认设备排第 0 位，其余严格维持原始硬件枚举顺序）。
pub fn deduplicate_audio_devices<I>(raw_devices: I) -> Vec<AudioDeviceInfo>
where
    I: IntoIterator<Item = AudioDeviceInfo>,
{
    let mut deduped: Vec<AudioDeviceInfo> = Vec::new();
    for mut candidate in raw_devices {
        let collapsed_name = collapse_whitespace(&candidate.name);
        if collapsed_name.is_empty() {
            continue;
        }
        candidate.name = collapsed_name;
        let trimmed_id = candidate.id.trim();
        candidate.id = if trimmed_id.is_empty() {
            candidate.name.clone()
        } else {
            trimmed_id.to_owned()
        };

        let cand_id_key = candidate.id.to_lowercase();
        let cand_name_key = normalize_display_name_key(&candidate.name);

        if let Some(existing) = deduped.iter_mut().find(|item| {
            item.id.to_lowercase() == cand_id_key
                || normalize_display_name_key(&item.name) == cand_name_key
        }) {
            if candidate.is_default && !existing.is_default {
                *existing = candidate;
            } else if candidate.is_virtual {
                existing.is_virtual = true;
            }
            continue;
        }
        deduped.push(candidate);
    }

    deduped.sort_by_key(|info| !info.is_default);
    deduped
}

/// 枚举当前主机全部可用的音频播放（输出）设备列表（已保序去重，默认设备排在首位）。
pub fn enumerate_audio_output_devices() -> Vec<AudioDeviceInfo> {
    let host = super::default_cpal_host();
    let default_id = host
        .default_output_device()
        .map(|dev| DefaultEndpointIdentity::from_device(&dev));
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    collect_device_infos(devices, default_id.as_ref())
}

/// 枚举当前主机全部可用的麦克风（输入）设备列表（已保序去重，默认设备排在首位）。
pub fn enumerate_audio_input_devices() -> Vec<AudioDeviceInfo> {
    let host = super::default_cpal_host();
    let default_id = host
        .default_input_device()
        .map(|dev| DefaultEndpointIdentity::from_device(&dev));
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    collect_device_infos(devices, default_id.as_ref())
}

/// 按选择器（设备后端 ID、`host:id` 或友好名称）解析目标音频输出设备。
///
/// 设计约束与取舍：
/// - `selector = Some(target)`：严格在输出流向匹配（优先精确匹配唯一端点 ID；按名称匹配遇到同名多端点时优先选活跃默认端点），
///   找不到立即返回 `AppError::NotFound`，绝不静默回退到其他扬声器；
/// - `selector = None`：优先系统默认输出设备；无默认物理播放设备时仅尝试输出列表中的虚拟扬声器，**严禁回退打开物理麦克风**。
pub fn resolve_output_device(host: &Host, selector: Option<&str>) -> Result<Device, AppError> {
    if let Some(target) = selector {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("音频输出设备标识符不能为空".to_owned()));
        }
        let default_id = host
            .default_output_device()
            .map(|dev| DefaultEndpointIdentity::from_device(&dev));
        return find_device_in_iter(
            host.output_devices(),
            trimmed,
            default_id.as_ref(),
            "音频输出设备",
        );
    }

    if let Some(default_out) = host.default_output_device() {
        return Ok(default_out);
    }

    if let Ok(outputs) = host.output_devices() {
        for dev in outputs {
            if let Ok(desc) = dev.description()
                && is_virtual_speaker_endpoint_name(desc.name())
            {
                return Ok(dev);
            }
        }
    }

    Err(AppError::NotFound(
        "本机未检测到可用的音频播放输出设备（已拒绝回退物理麦克风）".to_owned(),
    ))
}

/// 按选择器（设备后端 ID、`host:id` 或友好名称）解析目标麦克风输入设备（绝不回退输出环回端点）。
pub fn resolve_input_device(host: &Host, selector: Option<&str>) -> Result<Device, AppError> {
    if let Some(target) = selector {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("麦克风输入设备标识符不能为空".to_owned()));
        }
        let default_id = host
            .default_input_device()
            .map(|dev| DefaultEndpointIdentity::from_device(&dev));
        return find_device_in_iter(
            host.input_devices(),
            trimmed,
            default_id.as_ref(),
            "麦克风输入设备",
        );
    }

    host.default_input_device()
        .ok_or_else(|| AppError::NotFound("本机未检测到可用的默认麦克风输入设备".to_owned()))
}

/// 将 `cpal` 设备迭代器采集为原始列表并交由 `deduplicate_audio_devices` 统一保序去重与置顶排序。
fn collect_device_infos<I>(
    devices: I,
    default_identity: Option<&DefaultEndpointIdentity>,
) -> Vec<AudioDeviceInfo>
where
    I: Iterator<Item = Device>,
{
    let raw = devices.filter_map(|dev| {
        let desc = dev.description().ok()?;
        let name = collapse_whitespace(desc.name());
        if name.is_empty() {
            return None;
        }
        let raw_id = dev.id().ok().map(|d| d.id().trim().to_owned());
        let is_default =
            default_identity.is_some_and(|def| def.matches(raw_id.as_deref().unwrap_or(""), &name));
        let id = raw_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name.clone());
        let is_virtual = classify_virtual_audio_family(&name).is_some()
            || is_virtual_mic_render_endpoint_name(&name)
            || is_virtual_speaker_endpoint_name(&name);
        Some(AudioDeviceInfo {
            id,
            name,
            is_default,
            is_virtual,
        })
    });
    deduplicate_audio_devices(raw)
}

/// 在给定方向的 `cpal` 设备迭代器中按后端 ID、`host:id` 或友好名称查找目标设备；同名多端点优先命中默认活跃端点。
fn find_device_in_iter<I>(
    iter_res: Result<I, cpal::Error>,
    target: &str,
    default_identity: Option<&DefaultEndpointIdentity>,
    kind_label: &'static str,
) -> Result<Device, AppError>
where
    I: Iterator<Item = Device>,
{
    let devices =
        iter_res.map_err(|err| AppError::Media(format!("枚举{kind_label}失败：{err}")))?;
    let stripped_target = strip_audio_host_prefix(target);
    let target_name_key = normalize_display_name_key(target);
    let mut name_fallback: Option<Device> = None;

    for dev in devices {
        let raw_id = dev.id().ok();
        if let Some(dev_id) = &raw_id
            && (dev_id.id().eq_ignore_ascii_case(target)
                || dev_id.id().eq_ignore_ascii_case(stripped_target)
                || strip_audio_host_prefix(dev_id.id()).eq_ignore_ascii_case(stripped_target)
                || dev_id.to_string().eq_ignore_ascii_case(target))
        {
            return Ok(dev);
        }
        if let Ok(desc) = dev.description() {
            let dev_name = desc.name();
            if normalize_display_name_key(dev_name) == target_name_key {
                let id_str = raw_id.as_ref().map_or("", |d| d.id());
                if default_identity.is_some_and(|def| def.matches(id_str, dev_name)) {
                    return Ok(dev);
                }
                if name_fallback.is_none() {
                    name_fallback = Some(dev);
                }
            }
        }
    }

    name_fallback.ok_or_else(|| AppError::NotFound(format!("未找到指定{kind_label}：{target}")))
}

/// 带选定设备离线优雅回退的音频流打开策略：
/// - 若 `selected_device` 为 `Some(dev)` 且 `allow_default_fallback == true`（常规播放/环回/麦克风），
///   当选定 USB 耳机/外置声卡中途拔出导致打开失败时，自动回退打开系统默认端点（`None`）并返回 `(opened, true)`；
/// - 若 `allow_default_fallback == false`（如被控端固定虚拟麦克风 `CABLE Input` 注入器），严禁回退默认物理扬声器。
pub fn try_open_with_default_fallback<T, F>(
    selected_device: Option<&str>,
    allow_default_fallback: bool,
    mut opener: F,
) -> Result<(T, bool), AppError>
where
    F: FnMut(Option<&str>) -> Result<T, AppError>,
{
    match opener(selected_device) {
        Ok(opened) => Ok((opened, false)),
        Err(primary_err) => {
            if selected_device.is_some()
                && allow_default_fallback
                && let Ok(fallback_opened) = opener(None)
            {
                return Ok((fallback_opened, true));
            }
            Err(primary_err)
        }
    }
}

/// 压缩首尾及连续内部空白字符，统一不同驱动返回的名称空格格式。
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 生成用于去重与大小写不敏感名称匹配的规范化键。
fn normalize_display_name_key(name: &str) -> String {
    collapse_whitespace(name).to_lowercase()
}
