//! 图片降采样（大模型注入用），供附件注入与桌面截图落盘共用。
//!
//! 设计目标（与既有行为逐字对齐，勿随意改动取舍）：
//! - **幂等/字节恒定**：长边不超过上限时**原样返回输入字节**（不放大、不重编码），
//!   避免历史前缀字节漂移破坏全量 KV Cache。
//! - **保 alpha**：含透明通道的图缩放后仍写 PNG，防止透明背景被填黑；
//!   否则转 JPEG（体积换保真，保持既有取舍）。
//! - **纯 CPU 密集**：调用方需自行放在 `spawn_blocking` 等异步执行环境里。

/// 大模型注入用图片降采样上限（长边像素）
pub const LLM_IMAGE_MAX_EDGE: u32 = 1536;

/// 把 `bytes` 解析成图片；长边超过 `max_edge` 时等比缩放（Lanczos3）并重新编码。
///
/// 返回 `Ok(bytes.to_vec())` 表示「无需降采样」，此时调用方可据字节相等判定跳过衍生文件落盘。
/// 错误仅来自解析/编码失败，不做任何 IO。
pub fn downsample_for_llm(bytes: &[u8], max_edge: u32) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("解析图片失败: {e}"))?;

    let (w, h) = (img.width(), img.height());
    let current_max = w.max(h);
    if current_max <= max_edge {
        // 长边在阈值内：不放大、不重编码，字节完全一致
        return Ok(bytes.to_vec());
    }

    // 等比缩放计算目标尺寸（至少 1px，防止极小比值导致零尺寸）
    let scale = max_edge as f64 / current_max as f64;
    let new_w = ((w as f64 * scale).round() as u32).max(1);
    let new_h = ((h as f64 * scale).round() as u32).max(1);
    let resized = img.resize_exact(new_w, new_h, image::imageops::FilterType::Lanczos3);

    let mut out: Vec<u8> = Vec::new();
    if resized.color().has_alpha() {
        // 含透明通道：保留 PNG，避免透明背景被填黑
        resized
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .map_err(|e| format!("编码降采样 PNG 失败: {e}"))?;
    } else {
        let rgb = resized.to_rgb8();
        rgb.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .map_err(|e| format!("编码降采样 JPEG 失败: {e}"))?;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一张纯色 RGB 图并按 PNG 编码到内存
    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb([12, 34, 56]));
        let mut out: Vec<u8> = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("编码测试图失败");
        out
    }

    #[test]
    fn downsample_shrinks_oversized_image_to_max_edge() {
        let src = png_bytes(2048, 1024);
        let out = downsample_for_llm(&src, LLM_IMAGE_MAX_EDGE).expect("降采样失败");
        assert_ne!(out, src, "超大图必须被重新编码");
        let img = image::load_from_memory(&out).expect("输出必可解析");
        assert_eq!(
            img.width().max(img.height()),
            LLM_IMAGE_MAX_EDGE,
            "长边必须等于上限，实际 {}x{}",
            img.width(),
            img.height()
        );
        // 等比：2048x1024 → 1536x768
        assert_eq!((img.width(), img.height()), (1536, 768));
    }

    #[test]
    fn downsample_keeps_small_image_bytes_identical() {
        let src = png_bytes(800, 600);
        let out = downsample_for_llm(&src, LLM_IMAGE_MAX_EDGE).expect("降采样失败");
        assert_eq!(out, src, "阈值内必须原样返回，字节恒定");
    }

    #[test]
    fn downsample_rejects_garbage_bytes() {
        let err = downsample_for_llm(b"not an image", LLM_IMAGE_MAX_EDGE).unwrap_err();
        assert!(err.contains("解析图片失败"), "实际错误: {err}");
    }
}
