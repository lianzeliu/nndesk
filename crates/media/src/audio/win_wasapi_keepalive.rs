//! Windows WASAPI 静默渲染保活流（`SilentRenderKeepAlive`）：
//! 向目标渲染端点持续提交携带 `AUDCLNT_BUFFERFLAGS_SILENT` 标志的静默缓冲，
//! 阻止声卡省电休眠导致的首字吞音与常规 Loopback 时钟中断停止。
//!
//! @author kongweiguang

use nndesk_application::AppError;
use tracing::info;
use windows::Win32::{
    Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient,
        IMMDevice,
    },
    System::Com::CoTaskMemFree,
};

use crate::audio::win_wasapi_activate::{
    HNS_BUFFER_DURATION_100MS, activate_audio_client_on_device,
};

/// 静默渲染保活流句柄。
pub(crate) struct SilentRenderKeepAlive {
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    buffer_frames: u32,
}

impl SilentRenderKeepAlive {
    /// 在给定渲染 `IMMDevice` 上启动共享模式静默保活流。
    pub fn start(endpoint: &IMMDevice) -> Result<Self, AppError> {
        let audio_client = activate_audio_client_on_device(endpoint)?;
        // SAFETY: `GetMixFormat` 分配的内存由 `CoTaskMemFree` 立即配对释放。
        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .map_err(|err| AppError::Media(format!("保活流 GetMixFormat 失败：{err}")))?;
        // 诊断：端点真实 mix 格式（进程环回请求 48k 时引擎 SRC 是否 engaged 靠它判断）。
        if !mix_ptr.is_null() {
            // WAVEFORMATEX 是 packed(1) 结构，字段必须先按值拷到局部变量，
            // 直接把字段喂给 tracing 宏会生成未对齐引用（E0793）。
            let wf = unsafe { std::ptr::read_unaligned(mix_ptr) };
            let mix_rate = wf.nSamplesPerSec;
            let mix_channels = wf.nChannels;
            let mix_bits = wf.wBitsPerSample;
            let mix_block_align = wf.nBlockAlign;
            let mix_format_tag = wf.wFormatTag;
            info!(
                mix_rate,
                mix_channels, mix_bits, mix_block_align, mix_format_tag, "WASAPI 渲染端点 mix 格式"
            );
        }
        let init_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                HNS_BUFFER_DURATION_100MS,
                0,
                mix_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        init_res.map_err(|err| AppError::Media(format!("保活流 Initialize 失败：{err}")))?;

        let buffer_frames = unsafe { audio_client.GetBufferSize() }
            .map_err(|err| AppError::Media(format!("保活流 GetBufferSize 失败：{err}")))?;
        let render_client: IAudioRenderClient = unsafe { audio_client.GetService() }
            .map_err(|err| AppError::Media(format!("保活流获取 IAudioRenderClient 失败：{err}")))?;

        if buffer_frames > 0
            && let Ok(_buf) = unsafe { render_client.GetBuffer(buffer_frames) }
        {
            let _ = unsafe {
                render_client.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
        }
        unsafe { audio_client.Start() }
            .map_err(|err| AppError::Media(format!("启动静默保活渲染流失败：{err}")))?;

        Ok(Self {
            audio_client,
            render_client,
            buffer_frames,
        })
    }

    /// 补充静默帧填充，维持渲染时钟连续运转；若端点失效返回底层 COM 错误供上层触发热重绑。
    pub fn pump_silence(&self) -> Result<(), windows::core::Error> {
        let padding = unsafe { self.audio_client.GetCurrentPadding() }?;
        let avail = self.buffer_frames.saturating_sub(padding);
        if avail > 0 {
            let _ = unsafe { self.render_client.GetBuffer(avail) }?;
            unsafe {
                self.render_client
                    .ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
        }
        Ok(())
    }
}

impl Drop for SilentRenderKeepAlive {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}
