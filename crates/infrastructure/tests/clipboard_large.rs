//! 剪贴板 >4MiB 大图压缩/无损分块及文件列表防回环集成测试。
//!
//! @author kongweiguang

use std::{error::Error, path::PathBuf, sync::Arc};

use nndesk_infrastructure::{
    ClipboardChunkAssembler, MemoryClipboardBackend, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
    SystemClipboardPort, decode_file_uri_list, encode_file_uri_list, encode_rgba_to_png,
    encode_rgba_to_png_fitting_budget, split_clipboard_image_chunks,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 验证 >4MiB 高熵大图自适应压缩、无损乱序分块重组（含篡改拦截）以及文件列表剪贴板编解码与防回环。
#[test]
fn clipboard_large_image_compression_chunking_and_file_list_sync() -> TestResult {
    // 构造伪随机高熵 RGBA 图像，使其原始 PNG 超过 4 MiB（例如 1400x1000 伪随机纹理 ≈ 5.6 MiB）
    let width = 1400u32;
    let height = 1000u32;
    let mut noisy_rgba = vec![0u8; (width * height * 4) as usize];
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for chunk in noisy_rgba.as_chunks_mut::<4>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk[0] = (state & 0xFF) as u8;
        chunk[1] = ((state >> 8) & 0xFF) as u8;
        chunk[2] = ((state >> 16) & 0xFF) as u8;
        chunk[3] = 255;
    }

    let raw_large_png = encode_rgba_to_png(width, height, &noisy_rgba)?;
    assert!(
        raw_large_png.len() > 4 * 1024 * 1024,
        "高熵原图 PNG 应大于 4 MiB，实际 {} 字节",
        raw_large_png.len()
    );

    // 1. 单帧安全预算压缩：确保压缩后严格 <= SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES (< 4 MiB)
    let fitted = encode_rgba_to_png_fitting_budget(
        width,
        height,
        &noisy_rgba,
        SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
    )?;
    assert!(fitted.len() <= SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES);

    // 2. 无损 >4MiB 分块与逆序重组 + BLAKE3 完整性校验
    let mut chunks = split_clipboard_image_chunks(42, &raw_large_png, 1024 * 1024)?;
    assert!(chunks.len() >= 5);
    chunks.reverse();
    let mut assembler = ClipboardChunkAssembler::new();
    let mut reassembled = None;
    for c in chunks {
        if let Some(done) = assembler.push_chunk(c)? {
            reassembled = Some(done);
        }
    }
    assert_eq!(reassembled.as_deref(), Some(raw_large_png.as_slice()));

    // 篡改任一字节必须在重组完成时被 BLAKE3 校验拦截
    let mut bad_chunks = split_clipboard_image_chunks(99, b"valid-bytes-payload", 8)?;
    bad_chunks[0].data[0] ^= 0xFF;
    let mut bad_asm = ClipboardChunkAssembler::new();
    let mut got_err = false;
    for bc in bad_chunks {
        if bad_asm.push_chunk(bc).is_err() {
            got_err = true;
            break;
        }
    }
    assert!(got_err, "篡改的分块必须在重组时被 BLAKE3 拒绝");

    // 3. 文件列表 URI 编解码（含空格与中文文件名）与防回环抑制
    let sample_files = vec![
        PathBuf::from("C:/Users/kong/Documents/项目报告 2026.pdf"),
        PathBuf::from("D:/Share/架构图.png"),
    ];
    let uri_text = encode_file_uri_list(&sample_files)?;
    let decoded_files = decode_file_uri_list(&uri_text)?;
    assert_eq!(decoded_files, sample_files);

    let mem_backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(mem_backend.clone());
    port.write_files(&sample_files)?;
    // 远端刚写入的文件列表在回读时必须命中防回环抑制
    assert_eq!(port.poll_changed_files()?, None);

    // 本地新复制其他文件时正常放行一次，二次轮询去重
    let local_files = vec![PathBuf::from("C:/Temp/new_archive.zip")];
    mem_backend.simulate_local_file_copy(local_files.clone())?;
    assert_eq!(port.poll_changed_files()?, Some(local_files));
    assert_eq!(port.poll_changed_files()?, None);
    Ok(())
}
