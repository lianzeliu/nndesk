//! 原生 NVENC 硬件编码器的 CPU 上传纹理创建、原地码率/帧率热重配与 BGRA8 输入边界校验辅助子模块。
//!
//! @author kongweiguang

use nndesk_application::{AppError, ports::media::EncoderConfig};
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
    },
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
};

use crate::codec::{
    win_nvenc_config::{NvencSessionHandle, compute_canonical_rate_control_budget},
    win_nvenc_ffi::{NV_ENC_RECONFIGURE_PARAMS_VER, NV_ENC_SUCCESS, NvEncBuf, nvenc_err},
};

/// 在所属 NVIDIA D3D11 设备上创建用于 CPU `CapturedFrame` `UpdateSubresource` 上传的 BGRA8 默认纹理。
pub(crate) fn create_upload_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, AppError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut created = None;
    // SAFETY: 在所属 NVIDIA 设备创建标准 BGRA8 默认纹理用于 `UpdateSubresource`。
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut created))
            .map_err(|err| AppError::Media(format!("创建 NVENC CPU 上传纹理失败：{err}")))?;
    }
    created.ok_or_else(|| AppError::Media("创建上传纹理返回空句柄".to_owned()))
}

/// 同分辨率/色度/位深下原地热更新 NVENC 码率与目标帧率（零重建会话、零更换 D3D11 设备）。
pub(crate) fn reconfigure_nvenc_rate_control_in_place(
    handle: &NvencSessionHandle,
    enc_cfg: &mut NvEncBuf<3584>,
    init_params: &mut NvEncBuf<1808>,
    caps_custom_vbv: bool,
    cfg: &EncoderConfig,
) -> Result<(), AppError> {
    let (mean_bps, max_bps, vbv_bits) = compute_canonical_rate_control_budget(cfg);
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    enc_cfg.write_u32(60, mean_bps);
    enc_cfg.write_u32(64, max_bps);
    if caps_custom_vbv {
        enc_cfg.write_u32(68, vbv_bits);
        enc_cfg.write_u32(72, vbv_bits);
    }
    init_params.write_u32(52, fps);
    init_params.write_ptr(88, enc_cfg.as_ptr());

    let mut reconf = NvEncBuf::<1824>::with_version(NV_ENC_RECONFIGURE_PARAMS_VER);
    reconf.as_bytes_mut()[8..8 + 1808].copy_from_slice(init_params.as_bytes());
    reconf.update_bits_u32(1816, 0x3, 0x0);
    // SAFETY: 热更新当前活跃 NVENC 会话码率与帧率参数；被驱动拒绝时置位 resetEncoder+forceIDR 重试。
    let mut status =
        unsafe { (handle.api.reconfigure_encoder)(handle.session, reconf.as_mut_ptr()) };
    if status != NV_ENC_SUCCESS {
        reconf.update_bits_u32(1816, 0x3, 0x3);
        status = unsafe { (handle.api.reconfigure_encoder)(handle.session, reconf.as_mut_ptr()) };
    }
    if status != NV_ENC_SUCCESS {
        return Err(nvenc_err(
            handle.api,
            handle.session,
            "nvEncReconfigureEncoder",
            status,
        ));
    }
    Ok(())
}

/// 严格校验 CPU BGRA8 输入帧的行步长与缓冲字节长度，杜绝 `UpdateSubresource` 越界内存读 UB。
pub(crate) fn validate_bgra_input_bounds(
    w: u32,
    h: u32,
    stride: u32,
    bytes: &[u8],
) -> Result<(), AppError> {
    if w == 0 || h == 0 {
        return Err(AppError::Media(format!("BGRA8 输入帧尺寸非法：{w}x{h}")));
    }
    let row = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("行字节溢出".to_owned()))?;
    let st = stride as usize;
    if st < row {
        return Err(AppError::Media(format!(
            "BGRA8 stride ({stride}) < 最小行宽 ({row})"
        )));
    }
    let req = (h as usize)
        .saturating_sub(1)
        .checked_mul(st)
        .and_then(|v| v.checked_add(row))
        .ok_or_else(|| AppError::Media("总字节溢出".to_owned()))?;
    if bytes.len() < req {
        return Err(AppError::Media(format!(
            "BGRA8 缓冲不足：actual={}, req={req}",
            bytes.len()
        )));
    }
    Ok(())
}
