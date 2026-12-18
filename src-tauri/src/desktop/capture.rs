//! # 抓图层（capture）
//!
//! ## 唯一可信通道：`PrintWindow(PW_RENDERFULLCONTENT = 2)`
//!
//! P0 实测（同一 hwnd / 同一隐藏桌面 / 品红 sentinel 预填充对照）：
//!
//! | 通道 | nonBlack | distinctColors | 实际画面 | 可信 |
//! |---|---|---|---|---|
//! | `PrintWindow(PW2)` | 99.4% | 861 | 完整真实界面 | ✅ |
//! | `PrintWindow(flags=0)` | 99.9% | **200** | 标题栏 + 整片纯白空体 | ❌ |
//! | `BitBlt(GetWindowDC)` | 99.9% | **200** | 同上 | ❌ |
//! | `BitBlt(隐藏桌面屏幕DC)` | sentinel 全未动 | - | 一个像素都没画 | ❌ |
//!
//! ### 为什么 `flags=0` / `BitBlt` **绝不能**作 fallback
//! 它们返回 `True`，且「非黑率 > 5%」门通过 —— 因为 Windows **经典标题栏**自带约
//! 200 种颜色且大面积非黑，把「黑屏检测」彻底污染了。于是若不看色数，就会把
//! 「纯白空体」判成抓图成功 → **假 PASS**。本模块因此：
//! 1. **只调用** PW2，不实现任何降级链（降级 = 假 PASS 的入口）；
//! 2. 统计时**跳过顶部 40px**（标题栏污染区）；
//! 3. 除 non_black_ratio 外**强制**校验 `distinct_colors >= 400`（真实 861 vs 空图 200，
//!    取 400 双向留 2x 余量）。
//!
//! ## 为什么禁止 `GetDIBits`
//! 历史坑：把同一块 `bits` 同时当作 `GetDIBits` 的源与目标缓冲区，会在部分驱动上
//! **静默全黑**（返回行数为 0 或数据被覆盖），且没有任何错误码。
//! 本模块一律用 `CreateDIBSection` 直接拿到 DIB 的可写像素指针，
//! 全程不调用 `GetDIBits`。
//!
//! ## 品红 sentinel 的意义
//! 抓图前把整块 DIB 预填充成 `0x00FF00FF`（BGRA 下的品红）。抓完统计
//! `untouched_sentinel_ratio`：
//! - 接近 1.0 → 目标窗口**根本没画**（窗口不可见/在别的桌面/句柄失效）
//! - 接近 0.0 → 画了（是否有效再看正式门禁）
//! 这样能区分「未绘制」与「绘制成黑」——两者的 non_black_ratio 都是 0，唯有 sentinel 能分辨。

#![cfg(windows)]

use std::path::Path;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};

use super::diag;

/// `PW_RENDERFULLCONTENT`：让 `PrintWindow` 走 DWM 合成路径，是抓自绘/DirectComposition
/// 内容的**唯一**可行标志。`windows` 0.61 在 `WindowsAndMessaging` 里导出了同名 `u32` 常量，
/// 但 `PrintWindow` 形参需要 `PRINT_WINDOW_FLAGS` 新类型，故此处自行构造。
const PW_RENDERFULLCONTENT: u32 = 2;

/// 品红 sentinel（BGRA 排列下的 0x00FF00FF）。选它是因为：
/// 真实 UI 里几乎不可能出现大面积纯品红，而黑/白/灰都太常见。
const SENTINEL_BGRA: [u8; 4] = [0xFF, 0x00, 0xFF, 0x00];

/// 标题栏高度跳过值（px）。经典标题栏自带约 200 种颜色且大面积非黑，是全部
/// 「非黑率」指标的污染源，因此统计区间必须从 y=40 开始（覆盖 100%~200% DPI 的常见标题栏）。
pub const TITLE_BAR_SKIP_PX: u32 = 40;

/// 有效抓图的默认门禁：非黑率 > 5% 且 色数 >= 400。
///
/// 阈值依据（实测双向留余量）：
/// - 真实界面：nonBlack 99.4%、distinct 861
/// - 空图（纯白空体）：nonBlack 99.9%（标题栏拉高）、distinct 200
/// → distinct 400 是 200 与 861 之间唯一能区分两者的量级分界；
///   nonBlack 5% 只是廉价前置过滤（防止全黑窗口）。
pub const DEFAULT_MIN_NON_BLACK_RATIO: f64 = 0.05;
pub const DEFAULT_MIN_DISTINCT_COLORS: usize = 400;

/// 一帧 BGRA 像素（32bpp，top-down，行序自上而下，无 padding）。
///
/// BGRA 而非 RGBA 的原因：Windows DIB 的原生排列就是 BGRA，
/// 保持原样可以零拷贝交给前端/编码器（前端用 `Uint8ClampedArray` + `ImageData` 时需要
/// 显式换序，这是唯一需要转换的地方，不值得在后端多一次全图遍历）。
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// 长度恒为 `width * height * 4`，通道顺序 B、G、R、A
    pub px: Vec<u8>,
}

impl Frame {
    /// 取某个像素的 BGRA（越界返回 None）
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y * self.width + x) * 4) as usize;
        self.px.get(idx..idx + 4).map(|s| [s[0], s[1], s[2], s[3]])
    }

    /// 两帧相同尺寸下的差异像素比例（0.0~1.0）。尺寸不同直接返回 1.0（视为完全不同）。
    ///
    /// 用途：注入回执判定（点击后画面变化率 vs sham 噪声底）。这里的比较是**逐字节**的，
    /// 不做容差 —— 自绘界面抗锯齿会让容差判定变得不可预测，宁可敏感也不要漏判。
    pub fn diff_ratio(&self, other: &Frame) -> f64 {
        if self.width != other.width || self.height != other.height {
            return 1.0;
        }
        let total = (self.width as usize) * (self.height as usize);
        if total == 0 {
            return 0.0;
        }
        let mut diff = 0usize;
        for i in 0..total {
            let a = &self.px[i * 4..i * 4 + 4];
            let b = &other.px[i * 4..i * 4 + 4];
            if a != b {
                diff += 1;
            }
        }
        diff as f64 / total as f64
    }
}

/// 像素统计结果（纯逻辑，可独立单测）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelStats {
    /// 统计区间内「非黑」像素占比（0.0~1.0）
    pub non_black_ratio: f64,
    /// 统计区间内的去重颜色数（RGB 三通道，忽略 A —— DIB 的 A 常为 0，不可信）
    pub distinct_colors: usize,
    /// 统计区间内仍是品红 sentinel 的像素占比（0.0~1.0），用于诊断「压根没画」
    pub untouched_sentinel_ratio: f64,
    /// 实际参与统计的行数（= height - skip_top_px，被裁剪后的有效样本行）
    pub counted_rows: u32,
}

/// 单次抓图的完整回执。
pub struct CaptureReport {
    pub frame: Frame,
    /// 固定为 `"print_window_full_content"`；保留字符串是为了上层能力矩阵能直接透出，
    /// 且未来若引入别的可信通道（如 CDP 截图）不必改动结构。
    pub channel: String,
    /// 统计区间内非黑像素比例
    pub non_black_ratio: f64,
    /// 统计区间内去重颜色数
    pub distinct_colors: usize,
    /// 统计区间内未被绘制的 sentinel 占比
    pub untouched_sentinel_ratio: f64,
}

/// 抓图失败原因。
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureError {
    /// 抓到了东西但门禁不通过（**这是最常见、也最需要警惕的情况**：
    /// 它同时覆盖「真黑屏」与「纯白空体」两类假 PASS 陷阱）
    Blank {
        non_black_ratio: f64,
        distinct_colors: usize,
        untouched_sentinel_ratio: f64,
    },
    /// Win32 调用本身失败（窗口句柄失效、GDI 资源创建失败等）
    ApiFailed(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::Blank {
                non_black_ratio,
                distinct_colors,
                untouched_sentinel_ratio,
            } => write!(
                f,
                "抓图空白（门禁不通过）：non_black_ratio={non_black_ratio:.4}（需 >{DEFAULT_MIN_NON_BLACK_RATIO}），\
                 distinct_colors={distinct_colors}（需 >={DEFAULT_MIN_DISTINCT_COLORS}），\
                 untouched_sentinel_ratio={untouched_sentinel_ratio:.4}{}",
                if *untouched_sentinel_ratio > 0.99 {
                    "；sentinel 几乎未被动过 → 目标窗口完全没有绘制（可能不在当前桌面/句柄失效）"
                } else {
                    ""
                }
            ),
            CaptureError::ApiFailed(m) => write!(f, "抓图 Win32 调用失败：{m}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// 抓图选项。
#[derive(Clone, Debug)]
pub struct CaptureOpts {
    /// 是否按窗口矩形（含标题栏/边框）抓，false = 只按客户区抓。
    ///
    /// 默认建议 `true`：自绘框架的窗口内容常常铺满整个窗口矩形，
    /// 只抓客户区会漏掉一截；而门禁已经通过 skip_top_px 排除了标题栏污染。
    pub whole_window: bool,
    /// 统计时跳过的顶部像素行数（默认 `TITLE_BAR_SKIP_PX`）
    pub skip_top_px: u32,
    /// 非黑率门禁下限
    pub min_non_black_ratio: f64,
    /// 去重颜色数门禁下限
    pub min_distinct_colors: usize,
}

impl Default for CaptureOpts {
    fn default() -> Self {
        Self {
            whole_window: true,
            skip_top_px: TITLE_BAR_SKIP_PX,
            min_non_black_ratio: DEFAULT_MIN_NON_BLACK_RATIO,
            min_distinct_colors: DEFAULT_MIN_DISTINCT_COLORS,
        }
    }
}

/// 抓一帧并做门禁校验。
///
/// 流程：取窗口尺寸 → 建 32bpp top-down DIB → 品红预填充 → `PrintWindow(PW2)`
/// → 拷贝像素 → 统计 → 门禁。
///
/// **失败时不会自动重试、也不会切到别的通道** —— 这是刻意的：任何降级都会
/// 引入假 PASS 风险（见模块文档）。
pub fn capture(hwnd: HWND, opts: &CaptureOpts) -> Result<CaptureReport, CaptureError> {
    // ── 1. 取尺寸 ──────────────────────────────────────────────
    let mut rect = RECT::default();
    // SAFETY: rect 是栈上有效 RECT；hwnd 由调用方给出（失效时 GetWindowRect 返回 Err）。
    let rect_res = unsafe {
        if opts.whole_window {
            GetWindowRect(hwnd, &mut rect)
        } else {
            GetClientRect(hwnd, &mut rect)
        }
    };
    rect_res.map_err(|e| CaptureError::ApiFailed(format!("取窗口尺寸失败: {e}")))?;

    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width == 0 || height == 0 {
        return Err(CaptureError::ApiFailed(format!(
            "窗口尺寸为 0（{width}x{height}），无法抓图"
        )));
    }
    // 上限保护：超大窗口（多显示器拼接）会让 DIB 分配爆内存，也会拖死前端
    if width > 8192 || height > 8192 {
        return Err(CaptureError::ApiFailed(format!(
            "窗口尺寸异常（{width}x{height}），超过 8192 上限，拒绝抓图"
        )));
    }

    let stride = width as usize * 4;
    let buf_len = stride * height as usize;

    // ── 2. 建 DIB ──────────────────────────────────────────────
    // biHeight 取负 → top-down（行序自上而下），与 Frame.px 布局一致，
    // 省掉一次垂直翻转；BI_RGB + 32bpp 无调色板，像素即 BGRA。
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: -(height as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: bi 已正确初始化；bits_ptr 指向局部变量，CreateDIBSection 成功后写入
    // 一块由系统管理的 DIB 像素内存（生命周期与返回的 HBITMAP 绑定）。
    let hbmp: HBITMAP = unsafe {
        CreateDIBSection(
            None,
            &bi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        )
    }
    .map_err(|e| CaptureError::ApiFailed(format!("CreateDIBSection 失败: {e}")))?;

    // 用一个兜底 guard 确保任何提前 return 都释放 GDI 资源
    let guard = GdiGuard::new(hbmp, bits_ptr);

    if guard.bits.is_null() {
        return Err(CaptureError::ApiFailed(
            "CreateDIBSection 返回空像素指针".to_string(),
        ));
    }

    // ── 3. 品红预填充（sentinel）────────────────────────────────
    // SAFETY: bits 指向 buf_len 字节的可写 DIB 内存（top-down 32bpp，无 padding）。
    unsafe {
        let slice = std::slice::from_raw_parts_mut(guard.bits as *mut u8, buf_len);
        fill_sentinel(slice);
    }

    // ── 4. PrintWindow(PW2) ────────────────────────────────────
    // SAFETY: hbmp 是有效 DIB 位图；CreateCompatibleDC(None) 返回内存 DC；
    // SelectObject 换入位图后 DC 即指向我们的 bits。PrintWindow 只读目标窗口、写 DC。
    let pw_ok = unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return Err(CaptureError::ApiFailed("CreateCompatibleDC 失败".to_string()));
        }
        let old = SelectObject(hdc, HGDIOBJ(hbmp.0));
        let ok = PrintWindow(hwnd, hdc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT));
        SelectObject(hdc, old);
        let _ = DeleteDC(hdc);
        ok.as_bool()
    };

    // ── 5. 拷贝像素 ────────────────────────────────────────────
    // SAFETY: 同 3，bits 在 buf_len 字节内有效，且 guard 保证 hbmp 尚未释放。
    let px: Vec<u8> = unsafe { std::slice::from_raw_parts(guard.bits as *const u8, buf_len) }.to_vec();

    // PrintWindow 返回 FALSE 仍要继续统计：部分框架（自绘）会返回 FALSE 但实际画上了，
    // 仅凭返回值判定会漏掉真实内容。所以返回值只记日志，最终以像素门禁为准。
    if !pw_ok {
        diag::log(
            "capture.print_window",
            format!("PrintWindow 返回 FALSE（继续按像素门禁判定）hwnd={hwnd:?} {width}x{height}"),
        );
    }

    let frame = Frame {
        width,
        height,
        px,
    };

    // ── 6. 统计 + 门禁 ─────────────────────────────────────────
    let stats = analyze_pixels(&frame.px, frame.width, frame.height, opts.skip_top_px);

    let pass = stats.non_black_ratio > opts.min_non_black_ratio
        && stats.distinct_colors >= opts.min_distinct_colors;

    diag::log(
        "capture.result",
        format!(
            "hwnd={hwnd:?} {width}x{height} channel=pw2 pw_ret={pw_ok} \
             non_black={:.4} distinct={} sentinel={:.4} counted_rows={} pass={pass}",
            stats.non_black_ratio,
            stats.distinct_colors,
            stats.untouched_sentinel_ratio,
            stats.counted_rows
        ),
    );

    if !pass {
        return Err(CaptureError::Blank {
            non_black_ratio: stats.non_black_ratio,
            distinct_colors: stats.distinct_colors,
            untouched_sentinel_ratio: stats.untouched_sentinel_ratio,
        });
    }

    Ok(CaptureReport {
        frame,
        channel: "print_window_full_content".to_string(),
        non_black_ratio: stats.non_black_ratio,
        distinct_colors: stats.distinct_colors,
        untouched_sentinel_ratio: stats.untouched_sentinel_ratio,
    })
}

/// 把整块缓冲区写成品红 sentinel。
fn fill_sentinel(buf: &mut [u8]) {
    for chunk in buf.chunks_exact_mut(4) {
        chunk.copy_from_slice(&SENTINEL_BGRA);
    }
}

/// 纯逻辑：统计 BGRA 像素。
///
/// **刻意不依赖任何 Win32**，因此可以脱离真实窗口做单元测试 ——
/// 这是门禁逻辑唯一能被穷举验证的方式（真实抓图只能覆盖「碰巧有效」的样本）。
///
/// 参数：
/// - `px`：BGRA 缓冲，长度必须 >= `width * height * 4`
/// - `skip_top`：跳过顶部多少行（标题栏污染区）
///
/// 统计口径：
/// - 「非黑」= (B,G,R) 任一通道 >= 8。为什么不是「!= 0」：DIB 未绘制区域常是近黑杂点，
///   用 0 判定会把噪声算成内容。为什么不是更高阈值：深色主题 UI 的正文区域亮度很低，
///   阈值过高会把真实内容判成黑。
/// - 「色数」= (B,G,R) 三元组的去重数（**忽略 A**，因为 DIB 的 alpha 位常为 0 而不可信）
/// - 「sentinel 占比」= 精确等于品红的像素比例
pub fn analyze_pixels(px: &[u8], width: u32, height: u32, skip_top: u32) -> PixelStats {
    let mut stats = PixelStats {
        non_black_ratio: 0.0,
        distinct_colors: 0,
        untouched_sentinel_ratio: 0.0,
        counted_rows: 0,
    };

    if width == 0 || height == 0 || px.len() < (width as usize * height as usize * 4) {
        return stats;
    }

    let start_row = skip_top.min(height);
    let rows = height - start_row;
    stats.counted_rows = rows;
    if rows == 0 {
        return stats;
    }

    let mut non_black = 0usize;
    let mut sentinel = 0usize;
    // 用 HashSet 存 u32（0x00RRGGBB）而不是 (u8,u8,u8)，避免元组哈希开销
    let mut colors: std::collections::HashSet<u32> =
        std::collections::HashSet::with_capacity(1024);

    let row_bytes = width as usize * 4;
    for row in start_row..height {
        let base = row as usize * row_bytes;
        for col in 0..width as usize {
            let i = base + col * 4;
            let b = px[i];
            let g = px[i + 1];
            let r = px[i + 2];
            // let a = px[i + 3];  // 刻意忽略：DIB 的 A 通道不可信

            if b >= 8 || g >= 8 || r >= 8 {
                non_black += 1;
            }
            if b == SENTINEL_BGRA[0] && g == SENTINEL_BGRA[1] && r == SENTINEL_BGRA[2] {
                sentinel += 1;
            }
            colors.insert(((r as u32) << 16) | ((g as u32) << 8) | (b as u32));
        }
    }

    let total = rows as usize * width as usize;
    stats.non_black_ratio = non_black as f64 / total as f64;
    stats.untouched_sentinel_ratio = sentinel as f64 / total as f64;
    stats.distinct_colors = colors.len();
    stats
}

/// 手写 54 字节 BMP 头存盘（调试存证用）。
///
/// 为什么不用 `image` crate：BMP 头是固定的 54 字节结构，手写零依赖、可离线复核；
/// 且 `image` 的 BMP 编码器对 top-down BGRA 需要额外翻转，反而多一层出错机会。
/// 注意：BMP 规定行内自下而上，所以这里**必须垂直翻转**一次。
pub fn save_bmp(frame: &Frame, path: &Path) -> std::io::Result<()> {
    use std::io::Write;

    let width = frame.width;
    let height = frame.height;
    // BMP 行必须 4 字节对齐；32bpp 天然满足（width*4 恒为 4 的倍数）
    let stride = width as usize * 4;
    let pixel_bytes = stride * height as usize;
    let file_size = 54u32 + pixel_bytes as u32;

    let mut out: Vec<u8> = Vec::with_capacity(file_size as usize);
    // ── BITMAPFILEHEADER (14 bytes) ──
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // bfReserved1
    out.extend_from_slice(&0u16.to_le_bytes()); // bfReserved2
    out.extend_from_slice(&54u32.to_le_bytes()); // bfOffBits

    // ── BITMAPINFOHEADER (40 bytes) ──
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    // 正值 = bottom-up（与下面的翻转对应）
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&2835i32.to_le_bytes()); // biXPelsPerMeter (72dpi)
    out.extend_from_slice(&2835i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    debug_assert_eq!(out.len(), 54, "BMP 头必须是 54 字节");

    // 像素：BMP 自下而上，故按行倒序写入
    for row in (0..height as usize).rev() {
        let start = row * stride;
        out.extend_from_slice(&frame.px[start..start + stride]);
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::File::create(path)?;
    f.write_all(&out)?;
    Ok(())
}

/// GDI 资源兜底释放器：无论 capture 在哪个分支提前返回，位图都会在作用域结束时删除。
struct GdiGuard {
    hbmp: HBITMAP,
    bits: *mut core::ffi::c_void,
}

impl GdiGuard {
    fn new(hbmp: HBITMAP, bits: *mut core::ffi::c_void) -> Self {
        Self { hbmp, bits }
    }
}

impl Drop for GdiGuard {
    fn drop(&mut self) {
        if !self.hbmp.is_invalid() {
            // SAFETY: hbmp 由 CreateDIBSection 获得且本 guard 为唯一持有者；
            // Drop 只执行一次，删除后不再使用 bits。
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.hbmp.0));
            }
        }
    }
}

/// 供上层做 HDC 判空（`HDC` 是 newtype，没有内置 is_invalid 之外的便利方法）
#[allow(dead_code)]
pub(crate) fn hdc_is_valid(hdc: HDC) -> bool {
    !hdc.is_invalid()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一帧纯色 BGRA
    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            v.extend_from_slice(&bgra);
        }
        v
    }

    #[test]
    fn test_analyze_all_black_fails_gate() {
        let px = solid(100, 100, [0, 0, 0, 255]);
        let s = analyze_pixels(&px, 100, 100, 0);
        assert_eq!(s.non_black_ratio, 0.0);
        assert_eq!(s.distinct_colors, 1, "纯黑只有 1 种颜色");
        // 门禁应判失败
        let pass = s.non_black_ratio > DEFAULT_MIN_NON_BLACK_RATIO
            && s.distinct_colors >= DEFAULT_MIN_DISTINCT_COLORS;
        assert!(!pass, "全黑必须门禁失败");
    }

    #[test]
    fn test_analyze_white_body_with_classic_title_bar_is_rejected() {
        // 复刻 P0 实测的假 PASS 场景：顶部 40px 标题栏多彩 + 其余整片纯白。
        // 跳过顶部 40px 后应只剩 2 种颜色（白 + 无），必须 < 400 → 门禁失败。
        let w = 200u32;
        let h = 200u32;
        let mut px = solid(w, h, [0xFF, 0xFF, 0xFF, 255]); // 纯白空体
        // 前 40 行注入 200 种不同颜色，模拟经典标题栏
        for y in 0..40u32 {
            for x in 0..w {
                let c = (y * 5 + x % 5) as u8; // 制造若干种颜色
                let i = ((y * w + x) * 4) as usize;
                px[i] = c;
                px[i + 1] = c.wrapping_mul(3);
                px[i + 2] = c.wrapping_mul(7);
            }
        }
        let s = analyze_pixels(&px, w, h, TITLE_BAR_SKIP_PX);
        assert_eq!(s.counted_rows, h - TITLE_BAR_SKIP_PX);
        assert!(
            s.non_black_ratio > 0.99,
            "白色区域非黑率高，正是假 PASS 的来源：{}",
            s.non_black_ratio
        );
        assert!(
            s.distinct_colors < DEFAULT_MIN_DISTINCT_COLORS,
            "跳过标题栏后色数必须远小于 400，实际 {}",
            s.distinct_colors
        );
    }

    #[test]
    fn test_analyze_rich_content_passes_gate() {
        // 造 500+ 种颜色的「真实界面」：每条带不同色，色数足够高
        let w = 100u32;
        let h = 100u32;
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = (y % 100) as u8 * 2;
                let g = (x % 100) as u8 * 2;
                let b = ((x + y) % 256) as u8;
                px.extend_from_slice(&[b, g, r, 255]);
            }
        }
        let s = analyze_pixels(&px, w, h, 0);
        assert!(s.distinct_colors >= 400, "色数应足够多：{}", s.distinct_colors);
        assert!(s.non_black_ratio > 0.05);
    }

    #[test]
    fn test_analyze_sentinel_untouched_detected() {
        // 全品红 sentinel → 说明 PrintWindow 一个像素都没动
        let px = solid(50, 50, SENTINEL_BGRA);
        let s = analyze_pixels(&px, 50, 50, 0);
        assert!(
            (s.untouched_sentinel_ratio - 1.0).abs() < 1e-9,
            "sentinel 应完全未动：{}",
            s.untouched_sentinel_ratio
        );
        assert_eq!(s.distinct_colors, 1);
    }

    #[test]
    fn test_analyze_skip_all_rows_is_safe() {
        // skip >= height：不能 panic，返回空统计（counted_rows = 0，比值 0）
        let px = solid(10, 10, [1, 2, 3, 255]);
        let s = analyze_pixels(&px, 10, 10, 10);
        assert_eq!(s.counted_rows, 0);
        assert_eq!(s.non_black_ratio, 0.0);
    }

    #[test]
    fn test_analyze_short_buffer_is_safe() {
        // 缓冲区不足：直接返回空统计，绝不越界读
        let px = vec![0u8; 10];
        let s = analyze_pixels(&px, 100, 100, 0);
        assert_eq!(s.distinct_colors, 0);
        assert_eq!(s.non_black_ratio, 0.0);
    }

    #[test]
    fn test_alpha_channel_ignored_in_color_count() {
        // 同一 RGB、不同 A → 只应算 1 种颜色（DIB 的 A 不可信）
        let px = vec![
            10, 20, 30, 0, //
            10, 20, 30, 255,
        ];
        let s = analyze_pixels(&px, 2, 1, 0);
        assert_eq!(s.distinct_colors, 1, "A 通道不参与配色");
    }

    #[test]
    fn test_frame_pixel_and_diff() {
        let a = Frame {
            width: 2,
            height: 1,
            px: vec![0, 0, 0, 0, 255, 255, 255, 255],
        };
        assert_eq!(a.pixel(0, 0), Some([0, 0, 0, 0]));
        assert_eq!(a.pixel(1, 0), Some([255, 255, 255, 255]));
        assert_eq!(a.pixel(2, 0), None, "越界应返回 None");

        let b = Frame {
            width: 2,
            height: 1,
            px: vec![0, 0, 0, 0, 0, 0, 0, 0],
        };
        assert!((a.diff_ratio(&b) - 0.5).abs() < 1e-9, "1/2 像素不同");

        let c = Frame {
            width: 1,
            height: 1,
            px: vec![0, 0, 0, 0],
        };
        assert_eq!(a.diff_ratio(&c), 1.0, "尺寸不同视为完全不同");
    }

    #[test]
    fn test_save_bmp_header_layout() {
        let frame = Frame {
            width: 2,
            height: 2,
            px: vec![
                // 行0（上）：红、绿（BGRA）
                0, 0, 255, 255, 0, 255, 0, 255,
                // 行1（下）：蓝、白
                255, 0, 0, 255, 255, 255, 255, 255,
            ],
        };
        let dir = std::env::temp_dir().join("harness_desktop_capture_test");
        let path = dir.join("t.bmp");
        save_bmp(&frame, &path).expect("存 BMP 应成功");

        let bytes = std::fs::read(&path).expect("应能读回 BMP");
        assert_eq!(&bytes[0..2], b"BM", "魔数必须是 BM");
        assert_eq!(bytes.len(), 54 + 2 * 2 * 4, "54 字节头 + 像素");
        assert_eq!(u32::from_le_bytes(bytes[2..6].try_into().unwrap()), bytes.len() as u32);
        assert_eq!(u32::from_le_bytes(bytes[10..14].try_into().unwrap()), 54, "bfOffBits");
        assert_eq!(i32::from_le_bytes(bytes[18..22].try_into().unwrap()), 2, "biWidth");
        // 因为 BMP 是 bottom-up，最先写出的像素行应是原图的**最后**一行（蓝）
        assert_eq!(&bytes[54..58], &[255, 0, 0, 255], "BMP 首像素应来自最底行");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Win32 集成骨架：需真实窗口，默认 ignore ──
    #[test]
    #[ignore = "Win32 集成测试：需真实窗口句柄（在隐藏桌面上起一个应用后手动传 hwnd），默认不跑"]
    fn it_capture_returns_frame_or_blank() {
        // 本测试的用途是「骨架留档」：把 hwnd 换成一个真实窗口句柄后
        // 用 `cargo test -- --ignored it_capture --nocapture` 可现场抓图并打印统计。
        // 用无效句柄时，预期得到 ApiFailed（而非 panic）。
        let fake = HWND(std::ptr::null_mut());
        let r = capture(fake, &CaptureOpts::default());
        assert!(
            matches!(r, Err(CaptureError::ApiFailed(_)) | Err(CaptureError::Blank { .. })),
            "无效句柄应返回 Err 而非 panic"
        );
    }
}
