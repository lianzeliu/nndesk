//! 无头被控端平台显存零拷贝媒体管线两阶段准备与启动器（Windows NVENC/MF 与 macOS SCK+VT，作为 `session_pumps_media` 子模块）。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::Arc;

#[cfg(windows)]
use nndesk_application::AppError;
use nndesk_application::ports::media::{EncoderConfig, H264ProfileHint};
use nndesk_domain::VideoCodecKind;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_media::EffectiveVideoFormat;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_media::HostMediaRunner;
use nndesk_media::{FrameBufferPool, HostMediaConfig};
#[cfg(any(windows, target_os = "macos"))]
use tracing::info;
#[cfg(windows)]
use tracing::warn;

use super::StartedHostMedia;

/// 预构造的平台显存零拷贝候选编码器，用于在暂停旧采集租约之前完成编码器初始化验证。
pub(super) enum PreparedZeroCopyEncoder {
    #[cfg(windows)]
    NativeNvenc(Box<nndesk_media::NvencNativeEncoder>),
    #[cfg(windows)]
    MfVram(Box<nndesk_media::MfHardwareEncoder>),
    #[cfg(target_os = "macos")]
    MacZeroCopy { h264_profile_hint: H264ProfileHint },
}

/// 由零拷贝硬件编码器实际 `negotiated_config()` 推导权威生效格式（缺省时回退请求配置），并保留硬件加速标识。
#[cfg(any(windows, target_os = "macos"))]
fn hardware_effective_format(
    codec: VideoCodecKind,
    requested_cfg: &EncoderConfig,
    negotiated_cfg: Option<&EncoderConfig>,
) -> EffectiveVideoFormat {
    let actual_cfg = negotiated_cfg.unwrap_or(requested_cfg);
    let mut effective = EffectiveVideoFormat::baseline_for(codec, actual_cfg);
    effective.hw_accelerated = true;
    effective
}

/// Stage 1：预构造当前平台零拷贝硬件编码器，失败时返回 `None` 供上层回退标准编码工厂（期间不接触 DXGI 采集租约）。
pub(super) fn prepare_zero_copy_host_encoder(
    prefer_vram: bool,
    prefer_hw: bool,
    codec: VideoCodecKind,
    enc_cfg: &EncoderConfig,
    h264_hint: H264ProfileHint,
) -> Option<PreparedZeroCopyEncoder> {
    if !prefer_vram || !prefer_hw || !nndesk_media::is_hardware_codec_allowed() {
        return None;
    }

    #[cfg(windows)]
    if !nndesk_media::is_windows_remote_session() {
        // 先检验全局护盾与编码标准准入，通过后才惰性加载 NVENC DLL 并构造编码器。
        if let Some(created) = nndesk_media::try_native_nvenc_if_admitted(
            codec,
            nndesk_media::is_native_nvenc_dll_available,
            || {
                nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_hint,
                )
            },
        ) {
            match created {
                Ok(native_encoder) => {
                    return Some(PreparedZeroCopyEncoder::NativeNvenc(Box::new(
                        native_encoder,
                    )));
                }
                Err(err) => warn!("原生 NVENC 初始化失败，回退 MF 硬件零拷贝：{err}"),
            }
        }

        match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
            codec,
            enc_cfg.clone(),
            h264_hint,
        ) {
            Ok(hw_encoder) => return Some(PreparedZeroCopyEncoder::MfVram(Box::new(hw_encoder))),
            Err(err) => warn!("Media Foundation 硬件编码器初始化失败，回退标准编码工厂：{err}"),
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = (codec, enc_cfg);
        return Some(PreparedZeroCopyEncoder::MacZeroCopy {
            h264_profile_hint: h264_hint,
        });
    }

    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(not(windows))]
        let _ = (codec, enc_cfg, h264_hint);
        None
    }
}

/// Stage 3 启动结果：区分成功启动、确定性 DXGI 不支持（允许在非强制硬编准入下回退标准路径）与硬错误。
#[cfg(windows)]
pub(super) enum ZeroCopySpawnOutcome {
    Started(StartedHostMedia),
    DxgiUnsupported(AppError),
    Failed(AppError),
}

#[cfg(not(windows))]
pub(super) enum ZeroCopySpawnOutcome {
    Started(StartedHostMedia),
    Failed(nndesk_application::AppError),
}

/// Stage 3：消费 Stage 1 预构造的零拷贝候选编码器，打开采集句柄并返回实际 `negotiated_config()` 推导的生效格式。
pub(super) fn spawn_prepared_zero_copy_host_runner(
    prepared: PreparedZeroCopyEncoder,
    codec: VideoCodecKind,
    requested_cfg: &EncoderConfig,
    effective_hw_allowed: bool,
    media_config: &HostMediaConfig,
    pool: &FrameBufferPool,
) -> ZeroCopySpawnOutcome {
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (
            prepared,
            codec,
            requested_cfg,
            effective_hw_allowed,
            media_config,
            pool,
        );
        match prepared {}
    }

    #[cfg(windows)]
    match prepared {
        PreparedZeroCopyEncoder::NativeNvenc(native_encoder) => {
            let negotiated_cfg = nndesk_application::ports::media::VideoEncoder::negotiated_config(
                native_encoder.as_ref(),
            );
            let actual_cfg = negotiated_cfg
                .clone()
                .unwrap_or_else(|| requested_cfg.clone());
            match HostMediaRunner::spawn_native_nvenc_zero_copy(
                *native_encoder,
                media_config.clone(),
                pool.clone(),
            ) {
                Ok(runner) => {
                    info!(
                        ?codec,
                        width = actual_cfg.width,
                        height = actual_cfg.height,
                        fps = actual_cfg.target_fps,
                        chroma = ?actual_cfg.chroma,
                        depth = ?actual_cfg.color_depth,
                        "无头被控端已启用原生 NVIDIA NVENC 显存零拷贝编码管线"
                    );
                    ZeroCopySpawnOutcome::Started(StartedHostMedia {
                        runner,
                        effective: hardware_effective_format(
                            codec,
                            requested_cfg,
                            negotiated_cfg.as_ref(),
                        ),
                        encoder_config: actual_cfg,
                        hw_encode: true,
                        effective_hw_allowed,
                        capture_backend: "DXGI",
                    })
                }
                Err(err) if nndesk_media::is_dxgi_capture_unsupported_error(&err) => {
                    ZeroCopySpawnOutcome::DxgiUnsupported(err)
                }
                Err(err) => ZeroCopySpawnOutcome::Failed(err),
            }
        }
        PreparedZeroCopyEncoder::MfVram(hw_encoder) => {
            let negotiated_cfg = nndesk_application::ports::media::VideoEncoder::negotiated_config(
                hw_encoder.as_ref(),
            );
            let actual_cfg = negotiated_cfg
                .clone()
                .unwrap_or_else(|| requested_cfg.clone());
            match HostMediaRunner::spawn_vram_zero_copy(
                *hw_encoder,
                media_config.clone(),
                pool.clone(),
            ) {
                Ok(runner) => {
                    info!(
                        ?codec,
                        width = actual_cfg.width,
                        height = actual_cfg.height,
                        fps = actual_cfg.target_fps,
                        chroma = ?actual_cfg.chroma,
                        depth = ?actual_cfg.color_depth,
                        "无头被控端已启用 Windows MF 硬件 MFT 显存零拷贝编码管线"
                    );
                    ZeroCopySpawnOutcome::Started(StartedHostMedia {
                        runner,
                        effective: hardware_effective_format(
                            codec,
                            requested_cfg,
                            negotiated_cfg.as_ref(),
                        ),
                        encoder_config: actual_cfg,
                        hw_encode: true,
                        effective_hw_allowed,
                        capture_backend: "DXGI",
                    })
                }
                Err(err) if nndesk_media::is_dxgi_capture_unsupported_error(&err) => {
                    ZeroCopySpawnOutcome::DxgiUnsupported(err)
                }
                Err(err) => ZeroCopySpawnOutcome::Failed(err),
            }
        }
    }

    #[cfg(target_os = "macos")]
    match prepared {
        PreparedZeroCopyEncoder::MacZeroCopy { h264_profile_hint } => {
            let bp_probe: Option<nndesk_media::MacEncodeBackpressureProbe> =
                media_config.backpressure_hook.clone().map(|hook| {
                    Arc::new(move || hook.is_backpressured())
                        as nndesk_media::MacEncodeBackpressureProbe
                });
            match HostMediaRunner::spawn_mac_zero_copy_with_backpressure(
                codec,
                requested_cfg.clone(),
                h264_profile_hint,
                media_config.clone(),
                pool.clone(),
                bp_probe,
            ) {
                Ok(runner) => {
                    info!(
                        ?codec,
                        width = requested_cfg.width,
                        height = requested_cfg.height,
                        fps = requested_cfg.target_fps,
                        "无头被控端已启用 macOS ScreenCaptureKit + VideoToolbox IOSurface 零拷贝硬编管线"
                    );
                    ZeroCopySpawnOutcome::Started(StartedHostMedia {
                        runner,
                        effective: hardware_effective_format(codec, requested_cfg, None),
                        encoder_config: requested_cfg.clone(),
                        hw_encode: true,
                        effective_hw_allowed,
                        capture_backend: "SCK",
                    })
                }
                Err(err) => ZeroCopySpawnOutcome::Failed(err),
            }
        }
    }
}
