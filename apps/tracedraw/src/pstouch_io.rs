//! PS Touch 图像导入/导出桥接层。
//!
//! 导入导出属于通用能力，直接复用 tracedraw 开源项目里现成的库：
//!   - PSD/PSB（电脑版 Photoshop 原生格式）：tracedraw_io::psd::parse，基于移植的
//!     rust-motion-psd 无损读写库，支持 Lr16/Lr32、全压缩方式、图层树/蒙版/混合模式
//!   - PNG/JPEG/BMP/GIF/WebP/TIFF：image crate 0.25 的 load_from_memory
//!   - 导出 PNG/JPEG/BMP/TIFF：image crate
//!   - 导出 PSD：统一走 tracedraw_io::psd::layers_to_psd（RGB 8bit、RLE、luni 名称、
//!     逐层混合模式/不透明度/可见性 + 真实合成图），可被 Photoshop 与 tracedraw 自身回读。
//!   - 导入/导出 PSDX（PS Touch 原生格式）：按反编译 TTModelImpex / TTConverterModel
//!     还原 REMX / THMB / INFO(XML) / LAYR(zlib ARGB) / SELE 块结构，v1 使用 zlib。

use std::io::{Read, Write};

use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use tracedraw_core::id::IdSource;
use tracedraw_core::ShapeKind;

/// 一个导入进来的图层
pub struct ImportedLayer {
    pub name: String,
    pub rgba: Vec<u8>,   // 直系 RGBA（非预乘）
    pub w: usize,
    pub h: usize,
    pub opacity: f32,    // 0~1
    pub visible: bool,
    /// 混合模式索引（0..=25，与 psd_composite / PSD 标准键一一对应）
    pub blend: usize,
    /// 是否剪贴到下方最近基底图层（PSD LayerRecord::clipping）
    pub clipped: bool,
    /// 图层在文档中的左上角像素坐标（PSD/PSB 为原始 bbox，其余为 0）
    pub x: i32,
    pub y: i32,
    /// 源文档画布尺寸（PSD/PSB 为原始画布，其余为图层自身尺寸）
    pub canvas_w: usize,
    pub canvas_h: usize,
    /// 非破坏图层效果（阴影/发光/描边/颜色叠加），合成时实时渲染
    pub fx: psd_composite::effects::LayerEffects,
    /// 非破坏调整图层参数（色阶/曲线/色相饱和度等），作用于其下方图层
    pub adjustment: Option<psd_composite::adjustments::AdjustmentLayerData>,
    /// 非破坏动态填充图层参数（纯色/渐变）
    pub fill: Option<psd_composite::paint::FillLayerData>,
    /// 可编辑文字参数（PSD TySh 解析得到；未编辑前仍显示原栅格像素）
    pub text: Option<psd_composite::text::TextLayerData>,
    /// 所属图层组祖先路径（外→内）
    pub groups: Vec<tracedraw_io::psd::GroupTag>,
    /// PSD/PSDX 解析出的独立非破坏图层蒙版（未烘进 rgba alpha）。
    pub layer_mask: Option<psd_composite::masks::LayerMaskData>,
}

/// 导出用的图层（直系 RGBA，整幅文档尺寸）
pub struct ExportLayer {
    pub name: String,
    pub rgba: Vec<u8>,
    pub opacity: u8,     // 0~255
    pub visible: bool,
    pub blend: usize,    // 0..=25，与 Layer::blend / Photoshop 混合模式一致
    pub clipped: bool,   // 导出 PSD 的真实 clipping 标志
    /// 非 None 时额外写入 Photoshop `TySh` 文字块（图层通道仍是当前像素缓存）
    pub text: Option<psd_composite::text::TextExportData>,
    /// 导出 `lsct` 嵌套分组用的组祖先路径（外→内）
    pub groups: Vec<tracedraw_io::psd::GroupTag>,
    /// 非破坏图层蒙版（导出 PSD 时写 -2 通道）。
    pub user_mask: Option<psd_composite::masks::LayerMaskData>,
    /// 非破坏标准调整层参数（导出 PSD 时作为独立调整层写出）
    pub adjustment: Option<psd_composite::adjustments::AdjustmentLayerData>,
    /// 非破坏动态填充层参数（导出 PSD 时写 SoCo/GdFl 块）
    pub fill: Option<psd_composite::paint::FillLayerData>,
}

/// PSDX 导出用图层（含整幅 RGBA、混合模式、透明度、显隐）
pub struct PsdxLayer {
    pub name: String,
    pub rgba: Vec<u8>,
    pub opacity: f32,
    pub visible: bool,
    pub blend: usize,
}

/// PSDX 文档解析结果（含画布尺寸、图层、选区、选中层）
pub struct PsdxDoc {
    pub w: usize,
    pub h: usize,
    pub layers: Vec<ImportedLayer>,
    pub selection: Option<Vec<u8>>,
    pub selected_layer: usize,
    /// 内嵌的 3D LUT（自定义 LUT3 块）
    pub color_lut: Option<CubeLut>,
}

/// 按扩展名/魔数自动识别并导入：PSDX 走 REMX，PSD 走 psd::parse，其余走 image crate。
pub fn import_bytes(bytes: &[u8], ext_hint: &str) -> Result<Vec<ImportedLayer>, String> {
    let ext = ext_hint.to_ascii_lowercase();
    if ext == "psdx" || bytes.starts_with(b"REMX") {
        return Ok(import_psdx_compact(bytes)?.layers);
    }
    if ext == "psd" || ext == "psb" || tracedraw_io::psd::is_psd(bytes) {
        return import_psd(bytes);
    }
    import_bitmap(bytes)
}

/// 通用位图导入（PNG/JPEG/BMP/GIF/WebP/TIFF）
fn import_bitmap(bytes: &[u8]) -> Result<Vec<ImportedLayer>, String> {
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("无法解码图片：{e}"))?;
    let rgba_img = img.to_rgba8();
    let (w, h) = rgba_img.dimensions();
    Ok(vec![ImportedLayer {
        name: "照片".into(),
        rgba: rgba_img.into_raw(),
        w: w as usize,
        h: h as usize,
        opacity: 1.0,
        visible: true,
        blend: 0,
        clipped: false,
        x: 0, y: 0, canvas_w: w as usize, canvas_h: h as usize,
        fx: psd_composite::effects::LayerEffects::default(),
        adjustment: None,
        fill: None,
        text: None,
        groups: Vec::new(),
        layer_mask: None,
    }])
}

/// PSD/PSB 导入：直接取解析器解码出的 RGBA（跳过每层 PNG 压缩+回读，大幅缩短大图打开时间）。
pub fn import_psd(bytes: &[u8]) -> Result<Vec<ImportedLayer>, String> {
    let imported = tracedraw_io::psd::parse_layers_rgba(bytes, &mut IdSource::default())
        .map_err(|e| format!("PSD 解析失败：{e}"))?;
    let mut out = Vec::with_capacity(imported.shapes.len());
    let mut raws = imported.layer_rgba.into_iter();
    for (i, shape) in imported.shapes.iter().enumerate() {
        let ShapeKind::Bitmap { width_px, height_px, .. } = &shape.kind else {
            continue;
        };
        let Some(rgba) = raws.next() else { break };
        let (x, y) = imported.layer_rects_px.get(i).map(|r| (r.0, r.1)).unwrap_or((0, 0));
        out.push(ImportedLayer {
            name: shape.name.clone().unwrap_or_else(|| "图层".into()),
            rgba,
            w: *width_px as usize,
            h: *height_px as usize,
            opacity: shape.opacity.clamp(0.0, 1.0) as f32,
            // 图层自身显隐单独存，组显隐放在 groups 的 GroupTag.visible 里；
            // 这样隐藏组再打开时，组内原本单独隐藏的层不会被错误点亮。
            visible: imported.layer_self_visible.get(i).copied().unwrap_or(shape.visible),
            blend: imported.blends.get(i).copied().unwrap_or(0),
            clipped: imported.clipped.get(i).copied().unwrap_or(false),
            x, y,
            canvas_w: imported.px_size.0 as usize,
            canvas_h: imported.px_size.1 as usize,
            fx: imported.layer_effects.get(i).cloned().unwrap_or_default(),
            adjustment: imported.layer_adjustments.get(i).cloned().unwrap_or(None),
            fill: imported.layer_fills.get(i).cloned().unwrap_or(None),
            text: imported.layer_texts.get(i).cloned().unwrap_or(None),
            groups: imported.layer_groups.get(i).cloned().unwrap_or_default(),
            layer_mask: imported.layer_masks.get(i).cloned().unwrap_or(None),
        });
    }
    if out.is_empty() {
        return Err("PSD 中没有可读取的图层位图".into());
    }
    Ok(out)
}

/// 把图层 RGBA 按 (x, y) 贴到整幅画布缓冲中（用于 PSD/PSB 原始 bbox 定位）。
/// 按行整块拷贝，只遍历源 bbox 像素；同时把全透明像素残留 RGB 清零。
pub fn place_rgba_on_canvas(
    rgba: &[u8], w: usize, h: usize, x: i32, y: i32, canvas_w: usize, canvas_h: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; canvas_w.saturating_mul(canvas_h).saturating_mul(4)];
    if w == 0 || h == 0 || canvas_w == 0 || canvas_h == 0 { return out; }
    let sx0 = (-x).clamp(0, w as i32) as usize;
    let sx1 = (canvas_w as i32 - x).clamp(0, w as i32) as usize;
    let sy0 = (-y).clamp(0, h as i32) as usize;
    let sy1 = (canvas_h as i32 - y).clamp(0, h as i32) as usize;
    if sx0 >= sx1 || sy0 >= sy1 { return out; }
    let copy_bytes = (sx1 - sx0) * 4;
    for sy in sy0..sy1 {
        let dy = (y as i64 + sy as i64) as usize;
        let s_row = (sy * w + sx0) * 4;
        if s_row + copy_bytes > rgba.len() { break; }
        let d_row = (dy * canvas_w + (x as i64 + sx0 as i64) as usize) * 4;
        out[d_row..d_row + copy_bytes].copy_from_slice(&rgba[s_row..s_row + copy_bytes]);
        for px in out[d_row..d_row + copy_bytes].chunks_exact_mut(4) {
            if px[3] == 0 { px[0] = 0; px[1] = 0; px[2] = 0; }
        }
    }
    out
}

/// 导出通用位图：返回 (字节, 推荐扩展名)
pub fn export_bitmap(
    rgba: &[u8], w: usize, h: usize, format: ExportFormat,
) -> Result<(Vec<u8>, &'static str), String> {
    use image::ImageEncoder;
    let (w, h) = (w as u32, h as u32);
    // TIFF 编码器需要 Write + Seek，统一用 Cursor
    let mut cur = std::io::Cursor::new(Vec::new());
    match format {
        ExportFormat::Png => {
            let enc = image::codecs::png::PngEncoder::new(&mut cur);
            enc.write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| format!("PNG 编码失败：{e}"))?;
            Ok((cur.into_inner(), "png"))
        }
        ExportFormat::Jpeg => {
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 92);
            enc.write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| format!("JPEG 编码失败：{e}"))?;
            // JPEG 无 alpha，白色背景已合成在 rgba 里
            Ok((cur.into_inner(), "jpg"))
        }
        ExportFormat::Bmp => {
            let enc = image::codecs::bmp::BmpEncoder::new(&mut cur);
            enc.write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| format!("BMP 编码失败：{e}"))?;
            Ok((cur.into_inner(), "bmp"))
        }
        ExportFormat::Tiff => {
            let enc = image::codecs::tiff::TiffEncoder::new(&mut cur);
            enc.write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| format!("TIFF 编码失败：{e}"))?;
            Ok((cur.into_inner(), "tif"))
        }
        ExportFormat::Psd => Ok((export_psd(&[], rgba, w as usize, h as usize, 72.0), "psd")),
        ExportFormat::Psdx => Err("PSDX 需按图层导出，请走 export_psdx".into()),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum ExportFormat {
    Png,
    Jpeg,
    Bmp,
    Tiff,
    Psd,
    Psdx,
}

impl ExportFormat {
    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Png => "PNG",
            ExportFormat::Jpeg => "JPEG",
            ExportFormat::Bmp => "BMP",
            ExportFormat::Tiff => "TIFF",
            ExportFormat::Psd => "PSD（Photoshop）",
            ExportFormat::Psdx => "PSDX（PS Touch）",
        }
    }
    pub fn all() -> &'static [ExportFormat] {
        &[ExportFormat::Png, ExportFormat::Jpeg, ExportFormat::Psd,
          ExportFormat::Psdx, ExportFormat::Bmp, ExportFormat::Tiff]
    }
    /// 文件对话框的扩展名过滤器
    pub fn ext(self) -> &'static str {
        match self {
            ExportFormat::Png => "png", ExportFormat::Jpeg => "jpg",
            ExportFormat::Bmp => "bmp", ExportFormat::Tiff => "tif",
            ExportFormat::Psd => "psd", ExportFormat::Psdx => "psdx",
        }
    }
    /// 供 Android 异步选择结果的整数编码
    pub fn to_u8(self) -> u8 {
        match self {
            ExportFormat::Png => 0, ExportFormat::Jpeg => 1, ExportFormat::Bmp => 2,
            ExportFormat::Tiff => 3, ExportFormat::Psd => 4, ExportFormat::Psdx => 5,
        }
    }
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => ExportFormat::Png, 1 => ExportFormat::Jpeg, 2 => ExportFormat::Bmp,
            3 => ExportFormat::Tiff, 4 => ExportFormat::Psd, _ => ExportFormat::Psdx,
        }
    }
}

/// Android 文件选择器异步结果（kind: 0=无 1=打开 2=保存）
#[derive(Clone)]
pub struct PickResult {
    pub kind: u8,
    /// 打开：URI；保存：URI
    pub uri: String,
    /// 打开：文件名（用于判断扩展名）
    pub name: String,
    /// 打开：文件内容
    pub bytes: Vec<u8>,
    pub format: ExportFormat,
}

#[cfg(not(target_os = "android"))]
pub fn take_android_pick() -> Option<PickResult> { None }

#[cfg(not(target_os = "android"))]
pub fn write_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

#[cfg(target_os = "android")]
pub fn write_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let s = path.to_string_lossy();
    if s.starts_with("content://") {
        crate::android::documents::write(&s, data)
    } else {
        std::fs::write(path, data)
    }
}

/// 弹出打开文件对话框（桌面用 rfd；Android 暂不支持）。
#[cfg(not(target_os = "android"))]
pub fn pick_open_file() -> Option<std::path::PathBuf> {
    // 桌面自动化测试钩子：PSTOUCH_IMPORT_FILE 指定路径可绕开原生文件对话框（对齐 PSTOUCH_TEXT）
    if let Ok(path) = std::env::var("PSTOUCH_IMPORT_FILE") {
        return Some(std::path::PathBuf::from(path));
    }
    rfd::FileDialog::new()
        .add_filter("图片 / Photoshop / PS Touch / LUT", &["psd", "psb", "psdx", "png", "jpg", "jpeg", "bmp", "gif", "webp", "tif", "tiff", "cube"])
        .pick_file()
}
#[cfg(target_os = "android")]
mod android_pick {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};

    static OPEN_REQ: AtomicI32 = AtomicI32::new(0);
    static SAVE_REQ: AtomicI32 = AtomicI32::new(0);
    static SAVE_FMT: AtomicU8 = AtomicU8::new(0);

    pub fn begin_open() {
        let req = crate::android::documents::next_request();
        OPEN_REQ.store(req, Ordering::SeqCst);
        if !crate::android::documents::open(req, false) {
            OPEN_REQ.store(0, Ordering::SeqCst);
        }
    }

    pub fn begin_save(name: &str, format: ExportFormat) {
        let req = crate::android::documents::next_request();
        SAVE_REQ.store(req, Ordering::SeqCst);
        SAVE_FMT.store(format.to_u8(), Ordering::SeqCst);
        let mime = match format {
            ExportFormat::Png => "image/png", ExportFormat::Jpeg => "image/jpeg",
            ExportFormat::Bmp => "image/bmp", ExportFormat::Tiff => "image/tiff",
            ExportFormat::Psd | ExportFormat::Psdx => "application/octet-stream",
        };
        if !crate::android::documents::create(req, mime, name) {
            SAVE_REQ.store(0, Ordering::SeqCst);
        }
    }

    pub fn begin_save_font(name: &str) {
        let req = crate::android::documents::next_request();
        SAVE_REQ.store(req, Ordering::SeqCst);
        SAVE_FMT.store(ExportFormat::Png.to_u8(), Ordering::SeqCst); // 占位；字体结果由 pending_font_export 处理
        if !crate::android::documents::create(req, "application/octet-stream", name) {
            SAVE_REQ.store(0, Ordering::SeqCst);
        }
    }

    pub fn take() -> Option<PickResult> {
        for answer in crate::android::documents::take_answers() {
            let req = OPEN_REQ.load(Ordering::SeqCst);
            if req != 0 && answer.request == req {
                OPEN_REQ.store(0, Ordering::SeqCst);
                if let Some(p) = answer.picked.first() {
                    if let Ok(bytes) = crate::android::documents::read(&p.uri) {
                        return Some(PickResult { kind: 1, uri: p.uri.clone(), name: p.name.clone(), bytes, format: ExportFormat::Png });
                    }
                }
                return Some(PickResult { kind: 1, uri: String::new(), name: String::new(), bytes: Vec::new(), format: ExportFormat::Png });
            }
            let req = SAVE_REQ.load(Ordering::SeqCst);
            if req != 0 && answer.request == req {
                SAVE_REQ.store(0, Ordering::SeqCst);
                if let Some(p) = answer.picked.first() {
                    return Some(PickResult { kind: 2, uri: p.uri.clone(), name: p.name.clone(), bytes: Vec::new(), format: ExportFormat::from_u8(SAVE_FMT.load(Ordering::SeqCst)) });
                }
                return Some(PickResult { kind: 2, uri: String::new(), name: String::new(), bytes: Vec::new(), format: ExportFormat::from_u8(SAVE_FMT.load(Ordering::SeqCst)) });
            }
        }
        None
    }
}

#[cfg(target_os = "android")]
pub fn pick_open_file() -> Option<std::path::PathBuf> {
    android_pick::begin_open();
    None
}

/// 选择本地字体文件：桌面弹 ttf/otf 过滤器对话框；安卓发起 SAF 读取并返回 None（结果走 take_android_pick）。
#[cfg(not(target_os = "android"))]
pub fn pick_open_font_file() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("PSTOUCH_IMPORT_FILE") {
        return Some(std::path::PathBuf::from(path));
    }
    rfd::FileDialog::new()
        .add_filter("字体文件 (TTF/OTF)", &["ttf", "otf", "ttc"])
        .pick_file()
}

#[cfg(target_os = "android")]
pub fn pick_open_font_file() -> Option<std::path::PathBuf> {
    pick_open_file()
}

/// 弹出保存文件对话框（桌面用 rfd；Android 暂不支持）。
#[cfg(not(target_os = "android"))]
pub fn pick_save_file(name: &str, format: ExportFormat) -> Option<std::path::PathBuf> {
    // 桌面自动化测试钩子：PSTOUCH_EXPORT_FILE 指定路径可绕开原生文件对话框
    if let Ok(path) = std::env::var("PSTOUCH_EXPORT_FILE") {
        return Some(std::path::PathBuf::from(path));
    }
    rfd::FileDialog::new()
        .set_file_name(name)
        .add_filter(format.label(), &[format.ext()])
        .save_file()
}
#[cfg(target_os = "android")]
pub fn pick_save_file(name: &str, format: ExportFormat) -> Option<std::path::PathBuf> {
    android_pick::begin_save(name, format);
    None
}

#[cfg(target_os = "android")]
pub fn take_android_pick() -> Option<PickResult> { android_pick::take() }

/// 导出字体 TTF/OTF 供其它 App 使用：Android 弹 SAF「另存为」到用户指定位置（异步返回 `take_android_pick` kind=2）；
/// 桌面直接弹系统另存对话框并立即写入，返回保存后的路径（供同步提示）。
#[cfg(not(target_os = "android"))]
pub fn export_font_to_file(name: &str, data: &[u8]) -> Option<Result<std::path::PathBuf, String>> {
    let path = if let Ok(p) = std::env::var("PSTOUCH_EXPORT_FILE") {
        std::path::PathBuf::from(p)
    } else {
        rfd::FileDialog::new().set_file_name(name).add_filter("字体文件", &["ttf", "otf"]).save_file()?
    };
    Some(std::fs::write(&path, data).map(|_| path).map_err(|e| e.to_string()))
}

#[cfg(target_os = "android")]
pub fn export_font_to_file(name: &str, _data: &[u8]) -> Option<Result<std::path::PathBuf, String>> {
    android_pick::begin_save_font(name);
    None
}

/// 导出分层 PSD：统一走 tracedraw_io::psd::layers_to_psd（RLE + luni + 混合模式）。
pub fn export_psd(
    layers: &[ExportLayer], composite: &[u8], w: usize, h: usize, dpi: f64,
) -> Vec<u8> {
    let exp: Vec<tracedraw_io::psd::PsdExportLayer<'_>> = layers.iter().map(|l| {
        tracedraw_io::psd::PsdExportLayer {
            name: &l.name,
            rgba: &l.rgba,
            opacity: l.opacity,
            visible: l.visible,
            blend: l.blend,
            clipped: l.clipped,
            text: l.text.as_ref(),
            groups: &l.groups,
            user_mask: l.user_mask.as_ref(),
            adjustment: l.adjustment.as_ref(),
            fill: l.fill.as_ref(),
        }
    }).collect();
    tracedraw_io::psd::layers_to_psd(w as u32, h as u32, dpi, &exp, composite)
        .unwrap_or_default()
}

// ─────────────────────────────────────────────────────────────────────────────
// PSDX（PS Touch 原生文档格式）
// 依据 TTModelImpex.as / TTConverterModel.as 反编译还原：
//   "REMX" + u32(16) + u32(version) + u32(width) + u32(height) + u32(1)
//   "THMB" + u32(8+tw*th*4) + u32(tw) + u32(th) + ARGB 缩略图像素
//   "INFO" + u32(len) + UTF-8 XML（<image width=...><layers><layer .../></layers><selection .../></image>）
//   "LAYR" + u32(len) + zlib(ARGB 像素，按 <layer> 的 x/y/width/height 裁剪区域)
//   "SELE" + u32(len) + zlib(ARGB 选区，alpha 通道为选区掩码)
//   "Exif" + u32(len) + EXIF（可选）
// version=1 使用 zlib，version=2 使用 LZ4（本实现写入 v1，读取仅支持 v1）。
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
fn rgba_to_argb(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    out
}

#[inline]
fn argb_to_rgba(argb: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(argb.len());
    for px in argb.chunks_exact(4) {
        out.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
    }
    out
}

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>, String> {
    zlib_compress_with(data, Compression::default())
}

fn zlib_compress_with(data: &[u8], level: Compression) -> Result<Vec<u8>, String> {
    let mut enc = ZlibEncoder::new(Vec::new(), level);
    enc.write_all(data).map_err(|e| format!("PSDX zlib 压缩失败：{e}"))?;
    enc.finish().map_err(|e| format!("PSDX zlib 压缩失败：{e}"))
}

fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut dec = ZlibDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).map_err(|e| format!("PSDX zlib 解压失败：{e}"))?;
    Ok(out)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        .replace('"', "&quot;").replace('\'', "&apos;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'")
        .replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// 导出 PSDX（PS Touch 原生格式），复刻 TTModelImpex.writeModel 的块结构。
pub fn export_psdx(
    layers: &[PsdxLayer],
    composite: &[u8],
    w: usize,
    h: usize,
    selected_layer: usize,
    selection: Option<&[u8]>,
    lut: Option<&CubeLut>,
) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || composite.len() < w * h * 4 {
        return Err("PSDX 文档尺寸或合成缓冲无效".into());
    }
    let mut out = Vec::new();
    // REMX 头（version=1 → zlib）
    out.extend_from_slice(b"REMX");
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&(w as u32).to_be_bytes());
    out.extend_from_slice(&(h as u32).to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());

    // THMB：缩放到 200×200 内（对齐 TTModelImpex 的 200x200 缩略图）
    let scale = (200.0 / w as f32).min(200.0 / h as f32).min(1.0);
    let tw = (w as f32 * scale).floor().max(1.0) as usize;
    let th = (h as f32 * scale).floor().max(1.0) as usize;
    out.extend_from_slice(b"THMB");
    out.extend_from_slice(&((8 + tw * th * 4) as u32).to_be_bytes());
    out.extend_from_slice(&(tw as u32).to_be_bytes());
    out.extend_from_slice(&(th as u32).to_be_bytes());
    for ty in 0..th {
        let sy = (ty * h / th).min(h - 1);
        for tx in 0..tw {
            let sx = (tx * w / tw).min(w - 1);
            let p = (sy * w + sx) * 4;
            let rgba = &composite[p..p + 4];
            out.extend_from_slice(&[rgba[3], rgba[0], rgba[1], rgba[2]]);
        }
    }

    // INFO：先计算每层非空像素包围盒（对应 bigDataColorBounds）
    let mut boxes: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(layers.len());
    for l in layers {
        let mut x0 = w;
        let mut y0 = h;
        let mut x1 = 0usize;
        let mut y1 = 0usize;
        if l.rgba.len() >= w * h * 4 {
            for y in 0..h {
                for x in 0..w {
                    if l.rgba[(y * w + x) * 4 + 3] > 0 {
                        x0 = x0.min(x); y0 = y0.min(y);
                        x1 = x1.max(x + 1); y1 = y1.max(y + 1);
                    }
                }
            }
        }
        if x1 > x0 && y1 > y0 { boxes.push((x0, y0, x1 - x0, y1 - y0)); }
        else { boxes.push((0, 0, 0, 0)); }
    }
    let mut xml = format!(
        "<image width=\"{w}\" height=\"{h}\" selectedLayerIndex=\"{selected_layer}\"><layers>"
    );
    for (l, (bx, by, bw, bh)) in layers.iter().zip(boxes.iter()) {
        xml.push_str(&format!(
            "<layer name=\"{}\" visible=\"{}\" alpha=\"{}\" blendmode=\"{}\" quickMask=\"false\" x=\"{bx}\" y=\"{by}\" width=\"{bw}\" height=\"{bh}\"/>",
            xml_escape(&l.name), l.visible, l.opacity,
            l.blend.min(tracedraw_io::psd::BLEND_COUNT - 1),
        ));
    }
    xml.push_str("</layers><selection empty=\"");
    xml.push_str(if selection.is_some() { "false" } else { "true" });
    xml.push_str("\"/></image>");
    out.extend_from_slice(b"INFO");
    out.extend_from_slice(&(xml.len() as u32).to_be_bytes());
    out.extend_from_slice(xml.as_bytes());

    // LAYR：逐层裁剪区域 → ARGB → zlib
    for (l, (bx, by, bw, bh)) in layers.iter().zip(boxes.iter()) {
        if *bw == 0 || *bh == 0 { continue; }
        let mut argb = Vec::with_capacity(bw * bh * 4);
        for y in *by..(*by + *bh) {
            for x in *bx..(*bx + *bw) {
                let p = (y * w + x) * 4;
                let rgba = &l.rgba[p..p + 4];
                argb.extend_from_slice(&[rgba[3], rgba[0], rgba[1], rgba[2]]);
            }
        }
        let comp = zlib_compress(&argb)?;
        out.extend_from_slice(b"LAYR");
        out.extend_from_slice(&(comp.len() as u32).to_be_bytes());
        out.extend_from_slice(&comp);
    }

    // SELE：选区掩码（alpha 通道）
    if let Some(sel) = selection {
        let mut argb = Vec::with_capacity(w * h * 4);
        for i in 0..(w * h) {
            let a = sel.get(i).copied().unwrap_or(0);
            argb.extend_from_slice(&[a, 0, 0, 0]);
        }
        let comp = zlib_compress(&argb)?;
        out.extend_from_slice(b"SELE");
        out.extend_from_slice(&(comp.len() as u32).to_be_bytes());
        out.extend_from_slice(&comp);
    }

    // LUT3：本实现自定义扩展块（PS Touch 读取时会跳过未知块，不影响图层）。
    // 结构：title_len:u32 + title + size:u32 + domain_min[3]:f32 + domain_max[3]:f32 + data[N³]:f32×3
    if let Some(lut) = lut {
        let mut body = Vec::new();
        let title = lut.title.as_bytes();
        body.extend_from_slice(&(title.len() as u32).to_be_bytes());
        body.extend_from_slice(title);
        body.extend_from_slice(&(lut.size as u32).to_be_bytes());
        for v in lut.domain_min.iter().chain(lut.domain_max.iter()) {
            body.extend_from_slice(&v.to_be_bytes());
        }
        for px in &lut.data {
            for v in px { body.extend_from_slice(&v.to_be_bytes()); }
        }
        out.extend_from_slice(b"LUT3");
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
    }
    Ok(out)
}

/// PSDX 自定义 `LMET` 扩展块（放在文件所有标准块之后）：
/// 完整保存 PSD 的非破坏图层属性（TySh 文字参数、FX 图层效果、调整层参数与蒙版、
/// 剪贴蒙版标志、图层组祖先路径），使图库内部保存重开后与直接打开原 PSD 一致。
/// 像素本身仍走标准 LAYR 块；旧读取器即便在遇到 LMET 时停止扫描，也已读完全部图层。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PsdxGroupTag {
    pub id: u32,
    pub name: String,
    pub visible: bool,
    pub pass_through: bool,
    pub blend: usize,
    pub opacity: u8,
    #[serde(default = "default_group_open")]
    pub open: bool,
}

fn default_group_open() -> bool { true }

impl Default for PsdxGroupTag {
    fn default() -> Self {
        Self { id: 0, name: String::new(), visible: true, pass_through: true, blend: 0, opacity: 255, open: true }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct PsdxLayerExtra {
    pub text: Option<psd_composite::text::TextLayerData>,
    pub fx: psd_composite::effects::LayerEffects,
    pub clipped: bool,
    pub adjustment: Option<psd_composite::adjustments::AdjustmentLayerData>,
    pub groups: Vec<PsdxGroupTag>,
    #[serde(default)]
    pub layer_mask: Option<PsdxLayerMaskExtra>,
    #[serde(default)]
    pub fill: Option<psd_composite::paint::FillLayerData>,
}

/// LMET 中单个图层蒙版的紧凑序列化（原始灰度 zlib 压缩后 base64，避免 JSON 数字数组膨胀）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PsdxLayerMaskExtra {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub default_color: u8,
    pub enabled: bool,
    pub linked: bool,
    pub density: u8,
    pub feather: f64,
    pub zdata: String,
}

impl PsdxLayerMaskExtra {
    pub fn from_mask(m: &psd_composite::masks::LayerMaskData) -> Self {
        use base64::Engine;
        use std::io::Write;
        let raw: &[u8] = if m.is_empty_plane() { &[] } else { &m.data[..(m.w as usize * m.h as usize).min(m.data.len())] };
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(3));
        let z = if enc.write_all(raw).is_ok() { enc.finish().unwrap_or_default() } else { Vec::new() };
        Self {
            x: m.x, y: m.y, w: m.w, h: m.h,
            default_color: m.default_color, enabled: m.enabled, linked: m.linked,
            density: m.density, feather: m.feather,
            zdata: base64::engine::general_purpose::STANDARD.encode(z),
        }
    }

    pub fn to_mask(&self) -> Option<psd_composite::masks::LayerMaskData> {
        use base64::Engine;
        use std::io::Read;
        let n = (self.w as u64).saturating_mul(self.h as u64);
        if n > 200_000_000 { return None; }
        let data = if n == 0 {
            Vec::new()
        } else {
            let z = base64::engine::general_purpose::STANDARD.decode(&self.zdata).ok()?;
            let dec = ZlibDecoder::new(&z[..]);
            let mut buf = Vec::with_capacity(n as usize);
            dec.take(n + 1).read_to_end(&mut buf).ok()?;
            if buf.len() != n as usize { return None; }
            buf
        };
        Some(psd_composite::masks::LayerMaskData {
            x: self.x, y: self.y, w: self.w, h: self.h,
            default_color: self.default_color,
            data: std::sync::Arc::new(data),
            enabled: self.enabled, linked: self.linked,
            density: self.density, feather: self.feather.clamp(0.0, 1000.0), rev: 1,
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PsdxLmetFile {
    v: u32,
    items: Vec<PsdxLayerExtra>,
}

fn rle_encode_mask(mask: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < mask.len() {
        let v = mask[i];
        let mut run = 1usize;
        while i + run < mask.len() && mask[i + run] == v && run < 255 { run += 1; }
        out.push(v);
        out.push(run as u8);
        i += run;
    }
    out
}

fn rle_decode_mask(data: &[u8], expected: usize) -> Option<Vec<u8>> {
    if data.len() % 2 != 0 { return None; }
    let mut out = Vec::with_capacity(expected);
    for pair in data.chunks_exact(2) {
        if out.len() + pair[1] as usize > expected { return None; }
        out.resize(out.len() + pair[1] as usize, pair[0]);
    }
    if out.len() == expected { Some(out) } else { None }
}

fn extras_to_json(extras: &[PsdxLayerExtra], canvas_pixels: usize) -> Option<Vec<u8>> {
    if extras.iter().all(|e| e.text.is_none() && e.fx.is_empty() && !e.clipped && e.adjustment.is_none() && e.groups.is_empty() && e.layer_mask.is_none() && e.fill.is_none()) {
        return None;
    }
    let items: Vec<PsdxLayerExtra> = extras.iter().map(|e| {
        let mut c = e.clone();
        if let Some(adj) = &mut c.adjustment {
            if adj.mask.is_empty() || adj.mask.iter().all(|&v| v == 255) {
                adj.mask.clear(); // 空 mask 在合成器中即代表全 255
            } else {
                adj.mask = rle_encode_mask(&adj.mask);
            }
        }
        c
    }).collect();
    serde_json::to_vec(&PsdxLmetFile { v: 1, items }).ok().map(|bytes| {
        let _ = canvas_pixels;
        bytes
    })
}

fn extras_from_json(bytes: &[u8], canvas_pixels: usize) -> Vec<PsdxLayerExtra> {
    let Ok(mut f) = serde_json::from_slice::<PsdxLmetFile>(bytes) else { return Vec::new(); };
    for item in f.items.iter_mut() {
        if let Some(adj) = &mut item.adjustment {
            if !adj.mask.is_empty() {
                if let Some(dec) = rle_decode_mask(&adj.mask, canvas_pixels) {
                    adj.mask = dec;
                }
            }
        }
    }
    f.items
}

#[derive(Clone, Debug)]
pub struct PsdxLayerMeta {
    pub name: String,
    pub opacity: f32,
    pub visible: bool,
    pub blend: usize,
}

/// 与 `export_psdx` 输出逐字节一致，但每次只向 `layer_rgba` 要一层的整幅缓冲，
/// 裁出非透明包围盒压缩后立即释放该层缓冲，避免同时持有 N 份全画布 Vec。
pub fn export_psdx_lazy(
    layers: &[PsdxLayerMeta],
    composite: &[u8],
    w: usize,
    h: usize,
    selected_layer: usize,
    selection: Option<&[u8]>,
    lut: Option<&CubeLut>,
    extras: &[PsdxLayerExtra],
    mut layer_rgba: impl FnMut(usize) -> Vec<u8>,
) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || composite.len() < w * h * 4 {
        return Err("PSDX 文档尺寸或合成缓冲无效".into());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"REMX");
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&(w as u32).to_be_bytes());
    out.extend_from_slice(&(h as u32).to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());

    let scale = (200.0 / w as f32).min(200.0 / h as f32).min(1.0);
    let tw = (w as f32 * scale).floor().max(1.0) as usize;
    let th = (h as f32 * scale).floor().max(1.0) as usize;
    out.extend_from_slice(b"THMB");
    out.extend_from_slice(&((8 + tw * th * 4) as u32).to_be_bytes());
    out.extend_from_slice(&(tw as u32).to_be_bytes());
    out.extend_from_slice(&(th as u32).to_be_bytes());
    for ty in 0..th {
        let sy = (ty * h / th).min(h - 1);
        for tx in 0..tw {
            let sx = (tx * w / tw).min(w - 1);
            let p = (sy * w + sx) * 4;
            let rgba = &composite[p..p + 4];
            out.extend_from_slice(&[rgba[3], rgba[0], rgba[1], rgba[2]]);
        }
    }

    let mut layr_blobs: Vec<Vec<u8>> = Vec::with_capacity(layers.len());
    let mut layer_tags: Vec<String> = Vec::with_capacity(layers.len());
    for (i, l) in layers.iter().enumerate() {
        let rgba = layer_rgba(i);
        let mut x0 = w; let mut y0 = h; let mut x1 = 0usize; let mut y1 = 0usize;
        if rgba.len() >= w * h * 4 {
            for y in 0..h {
                for x in 0..w {
                    if rgba[(y * w + x) * 4 + 3] > 0 {
                        x0 = x0.min(x); y0 = y0.min(y); x1 = x1.max(x + 1); y1 = y1.max(y + 1);
                    }
                }
            }
        }
        let (bx, by, bw, bh) = if x1 > x0 && y1 > y0 { (x0, y0, x1 - x0, y1 - y0) } else { (0, 0, 0, 0) };
        layer_tags.push(format!(
            "<layer name=\"{}\" visible=\"{}\" alpha=\"{}\" blendmode=\"{}\" quickMask=\"false\" x=\"{bx}\" y=\"{by}\" width=\"{bw}\" height=\"{bh}\"/>",
            xml_escape(&l.name), l.visible, l.opacity, l.blend.min(tracedraw_io::psd::BLEND_COUNT - 1),
        ));
        if bw > 0 && bh > 0 {
            let mut argb = Vec::with_capacity(bw * bh * 4);
            for y in by..(by + bh) {
                for x in bx..(bx + bw) {
                    let p = (y * w + x) * 4;
                    argb.extend_from_slice(&[rgba[p + 3], rgba[p], rgba[p + 1], rgba[p + 2]]);
                }
            }
            layr_blobs.push(zlib_compress(&argb)?);
        }
        drop(rgba);
    }

    let mut xml = format!("<image width=\"{w}\" height=\"{h}\" selectedLayerIndex=\"{selected_layer}\"><layers>");
    for tag in &layer_tags { xml.push_str(tag); }
    xml.push_str("</layers><selection empty=\"");
    xml.push_str(if selection.is_some() { "false" } else { "true" });
    xml.push_str("\"/></image>");
    out.extend_from_slice(b"INFO");
    out.extend_from_slice(&(xml.len() as u32).to_be_bytes());
    out.extend_from_slice(xml.as_bytes());
    for comp in layr_blobs {
        out.extend_from_slice(b"LAYR");
        out.extend_from_slice(&(comp.len() as u32).to_be_bytes());
        out.extend_from_slice(&comp);
    }
    if let Some(sel) = selection {
        let mut argb = Vec::with_capacity(w * h * 4);
        for i in 0..(w * h) {
            let a = sel.get(i).copied().unwrap_or(0);
            argb.extend_from_slice(&[a, 0, 0, 0]);
        }
        let comp = zlib_compress(&argb)?;
        out.extend_from_slice(b"SELE");
        out.extend_from_slice(&(comp.len() as u32).to_be_bytes());
        out.extend_from_slice(&comp);
    }
    if let Some(lut) = lut {
        let mut body = Vec::new();
        body.extend_from_slice(&(lut.title.len() as u32).to_be_bytes());
        body.extend_from_slice(lut.title.as_bytes());
        body.extend_from_slice(&(lut.size as u32).to_be_bytes());
        for v in lut.domain_min.iter().chain(lut.domain_max.iter()) {
            body.extend_from_slice(&v.to_be_bytes());
        }
        for px in &lut.data { for v in px { body.extend_from_slice(&v.to_be_bytes()); } }
        out.extend_from_slice(b"LUT3");
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
    }
    if let Some(ej) = extras_to_json(extras, w * h) {
        out.extend_from_slice(b"LMET");
        out.extend_from_slice(&(ej.len() as u32).to_be_bytes());
        out.extend_from_slice(&ej);
    }
    Ok(out)
}

/// 面向 App 内部保存的紧凑 PSDX 导出：调用方直接提供每层紧包围盒 RGBA（未改动层零拷贝借用 `packed`），
/// 不再把每层展开成整幅 134MB 缓冲再逐像素扫描 bbox；ARGB 透明像素 RGB 归零，zlib level=3 兼顾速度与体积。
/// 输出格式与 REMX v1 完全兼容（含 THMB/INFO/LAYR/SELE/LUT3/LMET 顺序）。
#[allow(clippy::too_many_arguments)]
pub fn export_psdx_compact<'a>(
    layers: &[PsdxLayerMeta],
    composite: &[u8],
    w: usize,
    h: usize,
    selected_layer: usize,
    selection: Option<&[u8]>,
    lut: Option<&CubeLut>,
    extras: &[PsdxLayerExtra],
    tight_layer: impl FnMut(usize) -> (std::borrow::Cow<'a, [u8]>, i32, i32, usize, usize),
) -> Result<Vec<u8>, String> {
    export_psdx_compact_with_workers(layers, composite, w, h, selected_layer, selection, lut, extras, 4, tight_layer)
}

#[allow(clippy::too_many_arguments)]
fn export_psdx_compact_with_workers<'a>(
    layers: &[PsdxLayerMeta],
    composite: &[u8],
    w: usize,
    h: usize,
    selected_layer: usize,
    selection: Option<&[u8]>,
    lut: Option<&CubeLut>,
    extras: &[PsdxLayerExtra],
    max_workers: usize,
    tight_layer: impl FnMut(usize) -> (std::borrow::Cow<'a, [u8]>, i32, i32, usize, usize),
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    write_psdx_compact_with_workers(&mut out, layers, composite, w, h, selected_layer, selection, lut, extras, max_workers, tight_layer)?;
    Ok(out)
}

/// 流式写入 PSDX（REMX v1）到任意 `Write`：块顺序与字节与旧版完全一致，但不再在内存里拼出整份文件 Vec。
/// 各层压缩任务完成后逐个把压缩块写给底层 writer 并立即释放，压缩过程也不再构造整层 ARGB `rows` 缓冲，
/// 而是按行复用一个 `cw*4` 小缓冲直喂 zlib（输入字节流相同、同一 Compression(3)，压缩结果逐字节不变）。
#[allow(clippy::too_many_arguments)]
fn write_psdx_compact_with_workers<'a, W: std::io::Write>(
    out: &mut W,
    layers: &[PsdxLayerMeta],
    composite: &[u8],
    w: usize,
    h: usize,
    selected_layer: usize,
    selection: Option<&[u8]>,
    lut: Option<&CubeLut>,
    extras: &[PsdxLayerExtra],
    max_workers: usize,
    mut tight_layer: impl FnMut(usize) -> (std::borrow::Cow<'a, [u8]>, i32, i32, usize, usize),
) -> Result<(), String> {
    if w == 0 || h == 0 || composite.len() < w * h * 4 {
        return Err("PSDX 文档尺寸或合成缓冲无效".into());
    }
    macro_rules! w {
        ($bytes:expr) => {
            out.write_all($bytes).map_err(|e| format!("PSDX 写入失败：{e}"))?
        };
    }
    w!(b"REMX");
    w!(&16u32.to_be_bytes());
    w!(&1u32.to_be_bytes());
    w!(&(w as u32).to_be_bytes());
    w!(&(h as u32).to_be_bytes());
    w!(&1u32.to_be_bytes());

    let scale = (200.0 / w as f32).min(200.0 / h as f32).min(1.0);
    let tw = (w as f32 * scale).floor().max(1.0) as usize;
    let th = (h as f32 * scale).floor().max(1.0) as usize;
    let mut thmb = Vec::with_capacity(tw * th * 4);
    for ty in 0..th {
        let sy = (ty * h / th).min(h - 1);
        for tx in 0..tw {
            let sx = (tx * w / tw).min(w - 1);
            let p = (sy * w + sx) * 4;
            let rgba = &composite[p..p + 4];
            thmb.extend_from_slice(&[rgba[3], rgba[0], rgba[1], rgba[2]]);
        }
    }
    w!(b"THMB");
    w!(&((8 + tw * th * 4) as u32).to_be_bytes());
    w!(&(tw as u32).to_be_bytes());
    w!(&(th as u32).to_be_bytes());
    w!(&thmb);
    drop(thmb);

    // 先串行向调用方取紧凑像素（闭包只需 FnMut），ARGB 行转换与 zlib 压缩交给最多 4 个临时线程。
    // 每个图层独立压缩且按槽位原序回收，因此输出与单线程逐字节一致，峰值也只多占压缩前的行数据。
    let jobs: Vec<_> = (0..layers.len()).map(|i| tight_layer(i)).collect();
    let process_one = |i: usize| -> Result<(String, Option<Vec<u8>>), String> {
        let (rgba, x0, y0, lw0, lh0) = &jobs[i];
        let (x0, y0, lw0, lh0) = (*x0, *y0, *lw0, *lh0);
        let l = &layers[i];
        let (cx, cy, cw, ch, ox, oy) = if rgba.len() >= lw0.saturating_mul(lh0).saturating_mul(4) && lw0 > 0 && lh0 > 0 {
            let x1 = x0.max(0) as usize;
            let y1 = y0.max(0) as usize;
            let xr = ((x0 as i64 + lw0 as i64).min(w as i64)).max(0) as usize;
            let yr = ((y0 as i64 + lh0 as i64).min(h as i64)).max(0) as usize;
            if xr > x1 && yr > y1 {
                let (cw0, ch0) = (xr - x1, yr - y1);
                ((x1), y1, cw0, ch0, (x1 as i64 - x0 as i64) as usize, (y1 as i64 - y0 as i64) as usize)
            } else { (0, 0, 0, 0, 0, 0) }
        } else { (0, 0, 0, 0, 0, 0) };
        let tag = format!(
            "<layer name=\"{}\" visible=\"{}\" alpha=\"{}\" blendmode=\"{}\" quickMask=\"false\" x=\"{cx}\" y=\"{cy}\" width=\"{cw}\" height=\"{ch}\"/>",
            xml_escape(&l.name), l.visible, l.opacity, l.blend.min(tracedraw_io::psd::BLEND_COUNT - 1),
        );
        let blob = if cw > 0 && ch > 0 {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(3));
            let mut row_buf: Vec<u8> = Vec::with_capacity(cw * 4);
            for yy in 0..ch {
                row_buf.clear();
                let src_row = ((oy + yy) * lw0 + ox) * 4;
                for px in rgba[src_row..src_row + cw * 4].chunks_exact(4) {
                    if px[3] == 0 { row_buf.extend_from_slice(&[0, 0, 0, 0]); }
                    else { row_buf.extend_from_slice(&[px[3], px[0], px[1], px[2]]); }
                }
                enc.write_all(&row_buf).map_err(|e| format!("PSDX zlib 压缩失败：{e}"))?;
            }
            Some(enc.finish().map_err(|e| format!("PSDX zlib 压缩失败：{e}"))?)
        } else { None };
        Ok((tag, blob))
    };
    type JobResult = Result<(String, Option<Vec<u8>>), String>;
    let slots: Vec<std::sync::Mutex<Option<JobResult>>> = (0..jobs.len()).map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let run_worker = || {
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= jobs.len() { break; }
            let r = process_one(i);
            *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        }
    };
    let workers = max_workers.max(1).min(jobs.len().max(1))
        .min(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1));
    if workers == 1 || jobs.len() < 2 {
        run_worker();
    } else {
        std::thread::scope(|s| {
            for _ in 0..workers { s.spawn(|| run_worker()); }
        });
    }
    // 已编辑层的临时裁剪像素（Cow::Owned）在压缩完成后立即释放，不与后续写盘缓冲共存。
    drop(jobs);
    // INFO 在前、LAYR 在后：先收集极小的 tag 字符串；slots 中的压缩块在写出时逐个取出并立即 drop，
    // 不再同时保留 layr_blobs + 整份 out 两份完整文件体量。
    let mut xml = format!("<image width=\"{w}\" height=\"{h}\" selectedLayerIndex=\"{selected_layer}\"><layers>");
    for slot in &slots {
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        let (tag, _) = guard.as_ref().expect("worker completed job").as_ref().map_err(|e| e.clone())?;
        xml.push_str(tag);
    }
    xml.push_str("</layers><selection empty=\"");
    xml.push_str(if selection.is_some() { "false" } else { "true" });
    xml.push_str("\"/></image>");
    w!(b"INFO");
    w!(&(xml.len() as u32).to_be_bytes());
    w!(xml.as_bytes());
    drop(xml);
    for slot in slots {
        let (tag, blob) = slot.into_inner().unwrap_or_else(|e| e.into_inner()).expect("worker completed job")?;
        drop(tag);
        if let Some(comp) = blob {
            w!(b"LAYR");
            w!(&(comp.len() as u32).to_be_bytes());
            w!(&comp);
            drop(comp);
        }
    }
    if let Some(sel) = selection {
        let mut argb = Vec::with_capacity(w * h * 4);
        for i in 0..(w * h) {
            let a = sel.get(i).copied().unwrap_or(0);
            argb.extend_from_slice(&[a, 0, 0, 0]);
        }
        let comp = zlib_compress(&argb)?;
        w!(b"SELE");
        w!(&(comp.len() as u32).to_be_bytes());
        w!(&comp);
    }
    if let Some(lut) = lut {
        let mut body = Vec::new();
        body.extend_from_slice(&(lut.title.len() as u32).to_be_bytes());
        body.extend_from_slice(lut.title.as_bytes());
        body.extend_from_slice(&(lut.size as u32).to_be_bytes());
        for v in lut.domain_min.iter().chain(lut.domain_max.iter()) { body.extend_from_slice(&v.to_be_bytes()); }
        for px in &lut.data { for v in px { body.extend_from_slice(&v.to_be_bytes()); } }
        w!(b"LUT3");
        w!(&(body.len() as u32).to_be_bytes());
        w!(&body);
    }
    if let Some(ej) = extras_to_json(extras, w * h) {
        w!(b"LMET");
        w!(&(ej.len() as u32).to_be_bytes());
        w!(&ej);
    }
    out.flush().map_err(|e| format!("PSDX flush 失败：{e}"))?;
    Ok(())
}

/// 流式原子保存内部 PSDX：写同目录隐藏临时文件 → flush → rename 覆盖目标。
/// 失败时清理临时文件且不触碰旧存档，避免大文件写到一半出错把原图库文档截坏。
#[allow(clippy::too_many_arguments)]
pub fn write_psdx_compact_atomic<'a>(
    path: &std::path::Path,
    layers: &[PsdxLayerMeta],
    composite: &[u8],
    w: usize,
    h: usize,
    selected_layer: usize,
    selection: Option<&[u8]>,
    lut: Option<&CubeLut>,
    extras: &[PsdxLayerExtra],
    tight_layer: impl FnMut(usize) -> (std::borrow::Cow<'a, [u8]>, i32, i32, usize, usize),
) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("doc.psdx");
    let tmp = parent.join(format!(".{fname}.tmp-{}", std::process::id()));
    let res = (|| {
        let file = std::fs::File::create(&tmp).map_err(|e| format!("无法创建临时保存文件：{e}"))?;
        let mut bw = std::io::BufWriter::with_capacity(256 * 1024, file);
        write_psdx_compact_with_workers(&mut bw, layers, composite, w, h, selected_layer, selection, lut, extras, 4, tight_layer)?;
        std::io::Write::flush(&mut bw).map_err(|e| format!("PSDX 落盘 flush 失败：{e}"))?;
        drop(bw);
        std::fs::rename(&tmp, path).map_err(|e| format!("替换目标文件失败：{e}"))?;
        Ok(())
    })();
    if res.is_err() { let _ = std::fs::remove_file(&tmp); }
    res
}

/// 从 XML 的 `<layer .../>` 标签里取属性
fn xml_attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(xml_unescape(&rest[..end]))
}

/// 读取 PSDX 文档（REMX v1），返回完整文档尺寸、图层、混合模式与选区。
fn take_bytes<'a>(bytes: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = pos.checked_add(n).ok_or("PSDX 块长度溢出")?;
    if end > bytes.len() { return Err("PSDX 文件意外结束".into()); }
    let s = &bytes[*pos..end];
    *pos = end;
    Ok(s)
}

fn read_four(bytes: &[u8], pos: &mut usize) -> Result<[u8; 4], String> {
    let s = take_bytes(bytes, pos, 4)?;
    Ok([s[0], s[1], s[2], s[3]])
}

fn read_u32be(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let s = take_bytes(bytes, pos, 4)?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub fn import_psdx(bytes: &[u8]) -> Result<PsdxDoc, String> {
    import_psdx_impl(bytes, false)
}

/// 紧凑版导入：`ImportedLayer.rgba` 只含 `(x, y, w, h)` 包围盒像素，不铺成整幅画布。
pub fn import_psdx_compact(bytes: &[u8]) -> Result<PsdxDoc, String> {
    import_psdx_impl(bytes, true)
}

fn import_psdx_impl(bytes: &[u8], compact: bool) -> Result<PsdxDoc, String> {
    let mut pos = 0usize;

    if read_four(bytes, &mut pos)? != *b"REMX" { return Err("不是 PSDX 文件（缺少 REMX 魔数）".into()); }
    let remx_len = read_u32be(bytes, &mut pos)? as usize;
    let version = read_u32be(bytes, &mut pos)?;
    let doc_w = read_u32be(bytes, &mut pos)? as usize;
    let doc_h = read_u32be(bytes, &mut pos)? as usize;
    let _flags = read_u32be(bytes, &mut pos)?;
    if remx_len < 16 || doc_w == 0 || doc_h == 0 || doc_w > 8192 || doc_h > 8192 {
        return Err("PSDX 文档头无效".into());
    }
    if version != 1 { return Err(format!("PSDX v{version}（LZ4）暂不支持，仅支持 v1（zlib）")); }
    if remx_len > 16 { pos += remx_len - 16; }

    let mut xml = String::new();
    let mut layer_chunks: Vec<Vec<u8>> = Vec::new();
    let mut sele_chunk: Option<Vec<u8>> = None;
    let mut color_lut: Option<CubeLut> = None;
    let mut lmet_chunk: Option<Vec<u8>> = None;
    while pos + 8 <= bytes.len() {
        let tag = read_four(bytes, &mut pos)?;
        let len = read_u32be(bytes, &mut pos)? as usize;
        let body = take_bytes(bytes, &mut pos, len)?.to_vec();
        match &tag {
            b"INFO" => xml = String::from_utf8(body).map_err(|_| "PSDX INFO XML 非 UTF-8".to_string())?,
            b"LAYR" => layer_chunks.push(body),
            b"SELE" => sele_chunk = Some(body),
            b"LUT3" => {
                // 自定义 LUT3 块（见 export_psdx 的结构说明）
                if body.len() < 4 { return Err("PSDX LUT3 块过短".into()); }
                let tlen = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
                if body.len() < 4 + tlen + 4 + 24 { return Err("PSDX LUT3 块截断".into()); }
                let title = String::from_utf8_lossy(&body[4..4 + tlen]).into_owned();
                let mut q = 4 + tlen;
                let size = u32::from_be_bytes([body[q], body[q+1], body[q+2], body[q+3]]) as usize;
                q += 4;
                let mut nums = [0.0f32; 6];
                for n in nums.iter_mut() {
                    *n = f32::from_be_bytes([body[q], body[q+1], body[q+2], body[q+3]]);
                    q += 4;
                }
                let want = size.checked_mul(size).and_then(|v| v.checked_mul(size)).unwrap_or(0);
                if size < 2 || size > 65 || body.len() < q + want * 12 {
                    return Err("PSDX LUT3 数据无效".into());
                }
                let mut data = Vec::with_capacity(want);
                for _ in 0..want {
                    let mut px = [0.0f32; 3];
                    for v in px.iter_mut() {
                        *v = f32::from_be_bytes([body[q], body[q+1], body[q+2], body[q+3]]);
                        q += 4;
                    }
                    data.push(px);
                }
                color_lut = Some(CubeLut {
                    title, size, data,
                    domain_min: [nums[0], nums[1], nums[2]],
                    domain_max: [nums[3], nums[4], nums[5]],
                });
            }
            b"THMB" | b"Exif" => {}
            b"LMET" => lmet_chunk = Some(body),
            _ => break, // 未知块：停止，避免误读
        }
    }
    if xml.is_empty() { return Err("PSDX 缺少 INFO 块".into()); }

    // 解析 <layer .../> 标签（按写入顺序）
    let mut metas: Vec<(String, bool, f32, usize, usize, usize, usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = xml[cursor..].find("<layer") {
        let start = cursor + rel;
        let end_rel = xml[start..].find("/>").ok_or("PSDX layer 标签未闭合")?;
        let tag = &xml[start..start + end_rel];
        let name = xml_attr(tag, "name").unwrap_or_else(|| "Layer".into());
        let visible = xml_attr(tag, "visible").as_deref().unwrap_or("true") == "true";
        let opacity: f32 = xml_attr(tag, "alpha").and_then(|v| v.parse().ok()).unwrap_or(1.0);
        let opacity = opacity.clamp(0.0, 1.0);
        let blend = xml_attr(tag, "blendmode").and_then(|v| v.parse().ok()).unwrap_or(0);
        let x = xml_attr(tag, "x").and_then(|v| v.parse().ok()).unwrap_or(0);
        let y = xml_attr(tag, "y").and_then(|v| v.parse().ok()).unwrap_or(0);
        let lw = xml_attr(tag, "width").and_then(|v| v.parse().ok()).unwrap_or(0);
        let lh = xml_attr(tag, "height").and_then(|v| v.parse().ok()).unwrap_or(0);
        metas.push((name, visible, opacity, blend, x, y, lw, lh));
        cursor = start + end_rel + 2;
    }
    let selected_layer = xml_attr(&xml, "selectedLayerIndex")
        .and_then(|v| v.parse().ok()).unwrap_or(0);

    let mut layers = Vec::with_capacity(metas.len());
    let mut ci = 0usize;
    for (name, visible, opacity, blend, x, y, lw, lh) in metas {
        let mut rgba = if compact { Vec::new() } else { vec![0u8; doc_w * doc_h * 4] };
        if lw > 0 && lh > 0 {
            if ci >= layer_chunks.len() { return Err("PSDX LAYR 块数量少于 layer 定义".into()); }
            let argb = zlib_decompress(&layer_chunks[ci])?;
            ci += 1;
            if argb.len() < lw * lh * 4 { return Err("PSDX 图层像素长度不足".into()); }
            let pixels = argb_to_rgba(&argb[..lw * lh * 4]);
            if compact {
                rgba = pixels;
            } else {
            for ly in 0..lh {
                let dy = y + ly;
                if dy >= doc_h { break; }
                for lx in 0..lw {
                    let dx = x + lx;
                    if dx >= doc_w { break; }
                    let src = (ly * lw + lx) * 4;
                    let dst = (dy * doc_w + dx) * 4;
                    rgba[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            }
        }
        layers.push(ImportedLayer {
            name, rgba,
            w: if compact { lw } else { doc_w },
            h: if compact { lh } else { doc_h },
            opacity, visible,
            blend: blend.min(tracedraw_io::psd::BLEND_COUNT - 1), clipped: false,
            x: if compact { x as i32 } else { 0 },
            y: if compact { y as i32 } else { 0 },
            canvas_w: doc_w, canvas_h: doc_h,
            fx: psd_composite::effects::LayerEffects::default(),
            adjustment: None,
            fill: None,
            text: None,
            groups: Vec::new(),
            layer_mask: None,
        });
    }
    if let Some(lb) = &lmet_chunk {
        for (idx, ex) in extras_from_json(lb, doc_w * doc_h).into_iter().enumerate() {
            if let Some(l) = layers.get_mut(idx) {
                l.text = ex.text;
                l.fx = ex.fx;
                l.clipped = ex.clipped;
                l.adjustment = ex.adjustment;
                l.fill = ex.fill;
                l.layer_mask = ex.layer_mask.as_ref().and_then(|m| m.to_mask());
                l.groups = ex.groups.into_iter().map(|g| tracedraw_io::psd::GroupTag {
                    id: g.id, name: g.name, visible: g.visible,
                    pass_through: g.pass_through, blend: g.blend, opacity: g.opacity,
                    open: g.open,
                }).collect();
            }
        }
    }

    let selection = if let Some(sel) = sele_chunk {
        let argb = zlib_decompress(&sel)?;
        if argb.len() >= doc_w * doc_h * 4 {
            let mut mask = vec![0u8; doc_w * doc_h];
            let mut nonzero = false;
            let mut full = true;
            for i in 0..doc_w * doc_h {
                let a = argb[i * 4];
                mask[i] = a;
                if a > 0 { nonzero = true; }
                if a < 255 { full = false; }
            }
            if nonzero && !full { Some(mask) } else { None }
        } else { None }
    } else { None };

    Ok(PsdxDoc { w: doc_w, h: doc_h, layers, selection, selected_layer, color_lut })
}

// ─────────────────────────────────────────────────────────────────────────────
// 本地图库（文档管理）：PS Touch 打开 App 先进入图库，文档保存在应用私有目录
// ─────────────────────────────────────────────────────────────────────────────

/// 一个图库文档条目
#[derive(Clone)]
pub struct DocInfo {
    pub name: String,
    pub path: std::path::PathBuf,
    pub w: usize,
    pub h: usize,
    /// 80×60 缩略图 RGBA（从图层合成降采样）
    pub thumb: Vec<u8>,
}

/// 图库目录：优先用 PSTOUCH_DOCS_DIR 环境变量，否则用工作目录下的 pstouch_docs
pub fn docs_dir() -> std::path::PathBuf {
    let dir = std::env::var("PSTOUCH_DOCS_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("pstouch_docs"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 跨文档通用素材库目录：优先用 PSTOUCH_MATERIALS_DIR（便于测试隔离），
/// 否则放在内部图库根目录下的 materials/ 子目录，随 App 私有数据持久保存（关 App / 换文档均保留）。
pub fn materials_dir() -> std::path::PathBuf {
    let dir = std::env::var("PSTOUCH_MATERIALS_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| docs_dir().join("materials"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 只读取 PSDX 文件头部与内嵌 THMB 块生成 80×60 RGBA 预览（白底衬底），不读取/解压任何图层像素。
/// 返回 (素材画布宽, 素材画布高, 80×60 RGBA)。
pub fn psdx_thumb_from_file(path: &std::path::Path) -> Option<(usize, usize, Vec<u8>)> {
    use std::io::{Read, Seek};
    let mut f = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 24];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"REMX" { return None; }
    let w = u32::from_be_bytes(hdr[12..16].try_into().ok()?) as usize;
    let h = u32::from_be_bytes(hdr[16..20].try_into().ok()?) as usize;
    if w == 0 || h == 0 { return None; }
    for _ in 0..4 {
        let mut ch = [0u8; 8];
        if f.read_exact(&mut ch).is_err() { return None; }
        let len = u32::from_be_bytes(ch[4..8].try_into().ok()?) as usize;
        if len > 64 * 1024 * 1024 { return None; }
        if &ch[0..4] == b"THMB" {
            if len < 8 { return None; }
            let mut body = vec![0u8; len];
            f.read_exact(&mut body).ok()?;
            let tw = u32::from_be_bytes(body[0..4].try_into().ok()?) as usize;
            let th = u32::from_be_bytes(body[4..8].try_into().ok()?) as usize;
            if tw == 0 || th == 0 || len < 8 + tw * th * 4 { return None; }
            let mut thumb = vec![255u8; 80 * 60 * 4];
            for y in 0..60 { for x in 0..80 {
                let sx = (x * tw / 80).min(tw - 1);
                let sy = (y * th / 60).min(th - 1);
                let sp = 8 + (sy * tw + sx) * 4;
                let dp = (y * 80 + x) * 4;
                let a = body[sp] as f32 / 255.0;
                for c in 0..3 { thumb[dp + c] = (body[sp + 1 + c] as f32 * a + 255.0 * (1.0 - a)).round() as u8; }
            }}
            return Some((w, h, thumb));
        }
        if f.seek(std::io::SeekFrom::Current(len as i64)).is_err() { return None; }
    }
    None
}

/// 文档名 → 安全文件名（防路径穿越）
pub fn safe_doc_name(name: &str) -> String {
    let s: String = name.chars()
        .map(|c| if c.is_alphanumeric() || c == '_' || c == '-' || c == ' ' { c } else { '_' })
        .collect();
    let s = s.trim();
    if s.is_empty() { "未命名".into() } else { s.into() }
}

/// 文档文件路径
pub fn doc_path(name: &str) -> std::path::PathBuf {
    docs_dir().join(format!("{}.psdx", safe_doc_name(name)))
}

/// 从 REMX 的 THMB 块直接生成 80×60 白底缩略图，不读取/解压任何 LAYR 块。
fn psdx_list_thumb_from_thmb(bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    if !bytes.starts_with(b"REMX") { return None; }
    let w = u32::from_be_bytes(bytes.get(12..16)?.try_into().ok()?) as usize;
    let h = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?) as usize;
    if w == 0 || h == 0 { return None; }
    let mut p = 24usize;
    while p + 8 <= bytes.len() {
        let tag = &bytes[p..p + 4];
        let len = u32::from_be_bytes(bytes[p + 4..p + 8].try_into().ok()?) as usize;
        p += 8;
        if p + len > bytes.len() { return None; }
        if tag == b"THMB" && len >= 8 {
            let tw = u32::from_be_bytes(bytes[p..p + 4].try_into().ok()?) as usize;
            let th = u32::from_be_bytes(bytes[p + 4..p + 8].try_into().ok()?) as usize;
            if tw == 0 || th == 0 || len < 8 + tw * th * 4 { return None; }
            let mut thumb = vec![255u8; 80 * 60 * 4];
            for y in 0..60 { for x in 0..80 {
                let sx = (x * tw / 80).min(tw - 1);
                let sy = (y * th / 60).min(th - 1);
                let sp = p + 8 + (sy * tw + sx) * 4;
                let dp = (y * 80 + x) * 4;
                let a = bytes[sp] as f32 / 255.0;
                for c in 0..3 { thumb[dp + c] = (bytes[sp + 1 + c] as f32 * a + 255.0 * (1.0 - a)).round() as u8; }
            }}
            return Some((w, h, thumb));
        }
        if tag != b"THMB" { break; }
        p += len;
    }
    None
}

/// 列出图库文档（只读头部，不加载图层像素）
pub fn list_documents() -> Vec<DocInfo> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(docs_dir()) else { return out; };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("psdx") { continue; }
        let Ok(bytes) = std::fs::read(&path) else { continue; };
        let (tw, th) = (80usize, 60usize);
        // 优先直接读文件内嵌的 THMB 缩略块：绝不为了画 80×60 缩略图把每层全画布像素解压出来。
        if let Some((w, h, thumb)) = psdx_list_thumb_from_thmb(&bytes) {
            out.push(DocInfo {
                name: path.file_stem().and_then(|s| s.to_str()).unwrap_or("未命名").into(),
                path, w, h, thumb,
            });
            continue;
        }
        let Ok(doc) = import_psdx_compact(&bytes) else { continue; };
        let mut thumb = vec![255u8; tw * th * 4];
        for y in 0..th { for x in 0..tw {
            let dx = (x * doc.w / tw).min(doc.w - 1) as i32;
            let dy = (y * doc.h / th).min(doc.h - 1) as i32;
            let dp = (y * tw + x) * 4;
            let mut r = 255.0f32; let mut g = 255.0f32; let mut b = 255.0f32;
            for layer in &doc.layers {
                if !layer.visible { continue; }
                let lx = dx - layer.x; let ly = dy - layer.y;
                if lx < 0 || ly < 0 || lx >= layer.w as i32 || ly >= layer.h as i32 { continue; }
                let p = (ly as usize * layer.w + lx as usize) * 4;
                let sa = layer.rgba[p + 3] as f32 / 255.0 * layer.opacity;
                r = layer.rgba[p] as f32 * sa + r * (1.0 - sa);
                g = layer.rgba[p + 1] as f32 * sa + g * (1.0 - sa);
                b = layer.rgba[p + 2] as f32 * sa + b * (1.0 - sa);
            }
            thumb[dp] = r.round().clamp(0.0, 255.0) as u8;
            thumb[dp + 1] = g.round().clamp(0.0, 255.0) as u8;
            thumb[dp + 2] = b.round().clamp(0.0, 255.0) as u8;
        }}
        out.push(DocInfo {
            name: path.file_stem().and_then(|s| s.to_str()).unwrap_or("未命名").into(),
            path, w: doc.w, h: doc.h, thumb,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 删除图库文档
pub fn delete_document(path: &std::path::Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| format!("删除失败：{e}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// .cube 3D LUT（PhotoCraft ColorLookup 的真 LUT 路径）
// 格式：TITLE / LUT_3D_SIZE N / DOMAIN_MIN..MAX / 然后 N³ 行 r g b（b 变化最快）。
// ─────────────────────────────────────────────────────────────────────────────

/// 解析后的 3D LUT（RGB 采样值 0~1）
#[derive(Clone)]
pub struct CubeLut {
    pub title: String,
    pub size: usize,
    /// 索引 = (r*N + g)*N + b
    pub data: Vec<[f32; 3]>,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
}

impl CubeLut {
    /// 三线性插值采样（输入 0~1 的 RGB，输出 0~1）
    pub fn sample(&self, r: f32, g: f32, b: f32) -> [f32; 3] {
        let n = self.size;
        if n == 0 || self.data.len() < n * n * n { return [r, g, b]; }
        let norm = |v: f32, i: usize| {
            let lo = self.domain_min[i];
            let span = self.domain_max[i] - lo;
            let t = if span.abs() < 1e-6 { 0.0 } else { (v - lo) / span };
            (t.clamp(0.0, 1.0) * (n - 1) as f32).clamp(0.0, (n - 1) as f32)
        };
        let (fr, fg, fb) = (norm(r, 0), norm(g, 1), norm(b, 2));
        let (r0, g0, b0) = (fr.floor() as usize, fg.floor() as usize, fb.floor() as usize);
        let (r1, g1, b1) = ((r0 + 1).min(n - 1), (g0 + 1).min(n - 1), (b0 + 1).min(n - 1));
        let (tr, tg, tb) = (fr - r0 as f32, fg - g0 as f32, fb - b0 as f32);
        let at = |ri: usize, gi: usize, bi: usize| self.data[(ri * n + gi) * n + bi];
        let mut out = [0.0f32; 3];
        for c in 0..3 {
            let lerp = |a: f32, bb: f32, t: f32| a + (bb - a) * t;
            let c00 = lerp(at(r0, g0, b0)[c], at(r1, g0, b0)[c], tr);
            let c10 = lerp(at(r0, g1, b0)[c], at(r1, g1, b0)[c], tr);
            let c01 = lerp(at(r0, g0, b1)[c], at(r1, g0, b1)[c], tr);
            let c11 = lerp(at(r0, g1, b1)[c], at(r1, g1, b1)[c], tr);
            out[c] = lerp(lerp(c00, c10, tg), lerp(c01, c11, tg), tb);
        }
        out
    }
}

/// 解析 .cube 文本；错误返回明确原因。
pub fn import_cube_lut(bytes: &[u8]) -> Result<CubeLut, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| ".cube 不是 UTF-8 文本".to_string())?;
    let mut title = String::new();
    let mut size = 0usize;
    let mut domain_min = [0.0f32; 3];
    let mut domain_max = [1.0f32; 3];
    let mut data = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.first().copied() {
            Some("TITLE") => title = parts[1..].join(" "),
            Some("LUT_3D_SIZE") => size = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
            Some("DOMAIN_MIN") => {
                for (i, v) in parts[1..].iter().take(3).enumerate() {
                    domain_min[i] = v.parse().map_err(|_| "DOMAIN_MIN 数值无效".to_string())?;
                }
            }
            Some("DOMAIN_MAX") => {
                for (i, v) in parts[1..].iter().take(3).enumerate() {
                    domain_max[i] = v.parse().map_err(|_| "DOMAIN_MAX 数值无效".to_string())?;
                }
            }
            Some("LUT_1D_SIZE") | Some("LUT_1D_INPUT_RANGE") => {
                return Err("仅支持 3D LUT（.cube），不支持 1D LUT".into());
            }
            _ => {
                if parts.len() >= 3 {
                    let ch = |v: &str| v.parse::<f32>().map_err(|_| ".cube 像素值无效".to_string());
                    data.push([ch(parts[0])?, ch(parts[1])?, ch(parts[2])?]);
                }
            }
        }
    }
    if size < 2 || size > 65 { return Err(format!("不支持的 LUT_3D_SIZE={size}（应为 2~65）")); }
    if data.len() < size * size * size {
        return Err(format!(".cube 数据不足：{} < {}", data.len(), size * size * size));
    }
    data.truncate(size * size * size);
    Ok(CubeLut { title, size, data, domain_min, domain_max })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_rgba_on_canvas_clips_and_cleans_alpha_zero() {
        // 源 3x2 图层放在 (-1, -1)，只有 (1,1) 处的像素落在画布 (0,0)
        let mut src = Vec::new();
        for a in [0u8, 40, 80, 120, 160, 200] {
            src.extend_from_slice(&[50, 60, 70, a]);
        }
        let out = place_rgba_on_canvas(&src, 3, 2, -1, -1, 2, 2);
        assert_eq!(out.len(), 16);
        assert_eq!(&out[0..4], &[50, 60, 70, 160]); // 画布 (0,0) ← 源 (1,1)
        assert_eq!(&out[4..8], &[50, 60, 70, 200]); // 画布 (1,0) ← 源 (2,1)
        // 画布底部两行区域超出源高度，保持全零
        assert_eq!(&out[8..16], &[0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn psd_roundtrip_reads_layers_back() {
        // 2x1 红色图层 + 合成，导出后再用 tracedraw 的 psd::parse 回读
        let layer_rgba = vec![255u8, 0, 0, 255, 0, 255, 0, 255];
        let comp = layer_rgba.clone();
        let layers = vec![ExportLayer { adjustment: None, fill: None, name: "测试层".into(), rgba: layer_rgba, opacity: 255, visible: true, blend: 0,
            clipped: false,
            text: None,
            groups: Vec::new(),
            user_mask: None }];
        let bytes = export_psd(&layers, &comp, 2, 1, 72.0);
        assert!(bytes.starts_with(b"8BPS"));
        let imported = tracedraw_io::psd::parse(&bytes, &mut IdSource::default()).unwrap();
        assert_eq!(imported.shapes.len(), 1);
        assert_eq!(imported.shapes[0].name.as_deref(), Some("测试层"));
        let ShapeKind::Bitmap { png, width_px, .. } = &imported.shapes[0].kind else { panic!(); };
        let img = image::load_from_memory(png.as_slice()).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(*width_px, 2);
    }

    #[test]
    fn psd_and_psdx_preserve_clipping_and_extended_blend() {
        let rgba = vec![[255, 0, 0, 255]; 4].concat();
        let layers = vec![
            ExportLayer { adjustment: None, fill: None, name: "基底".into(), rgba: rgba.clone(), opacity: 255,
                visible: true, blend: 0, clipped: false, text: None, groups: Vec::new(),
                user_mask: None },
            ExportLayer { adjustment: None, fill: None, name: "柔光剪贴".into(), rgba: rgba.clone(), opacity: 200,
                visible: true, blend: 14, clipped: true, text: None, groups: Vec::new(),
                user_mask: None },
        ];
        let bytes = export_psd(&layers, &rgba, 2, 2, 72.0);
        let imported = tracedraw_io::psd::parse(&bytes, &mut IdSource::default()).unwrap();
        assert_eq!(imported.clipped, vec![false, true]);
        assert_eq!(imported.blends[1], 14);
        assert_eq!(imported.shapes[1].name.as_deref(), Some("柔光剪贴"));
        let via_import = import_psd(&bytes).unwrap();
        assert_eq!(via_import[1].clipped, true);
        assert_eq!(via_import[1].blend, 14);

        // 第一项去死板化：PSDX 不再把 9..=25 的混合模式钳制为 8
        let psdx_layers = vec![
            PsdxLayer { name: "柔光".into(), rgba: rgba.clone(), opacity: 1.0, visible: true, blend: 14 },
        ];
        let psdx = export_psdx(&psdx_layers, &rgba, 2, 2, 0, None, None).unwrap();
        assert_eq!(import_psdx(&psdx).unwrap().layers[0].blend, 14);
    }

    #[test]
    fn psdx_roundtrip_preserves_layers_and_blend() {
        let w = 4usize;
        let h = 4usize;
        let mut a = vec![0u8; w * h * 4];
        let mut b = vec![0u8; w * h * 4];
        // 图层 A：左上 2x2 红；图层 B：右下 2x2 蓝，正片叠底
        for y in 0..2 { for x in 0..2 {
            let p = (y * w + x) * 4;
            a[p] = 255; a[p + 3] = 255;
        }}
        for y in 2..4 { for x in 2..4 {
            let p = (y * w + x) * 4;
            b[p + 2] = 255; b[p + 3] = 200;
        }}
        let layers = vec![
            PsdxLayer { name: "红<&>".into(), rgba: a, opacity: 1.0, visible: true, blend: 0 },
            PsdxLayer { name: "蓝".into(), rgba: b, opacity: 0.8, visible: true, blend: 2 },
        ];
        let mut sel = vec![0u8; w * h];
        sel[0] = 255;
        let bytes = export_psdx(&layers, &layers[0].rgba, w, h, 1, Some(&sel), None).unwrap();
        assert!(bytes.starts_with(b"REMX"));
        let doc = import_psdx(&bytes).unwrap();
        assert_eq!((doc.w, doc.h), (w, h));
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].name, "红<&>");
        assert_eq!(doc.layers[1].blend, 2);
        assert!((doc.layers[1].opacity - 0.8).abs() < 0.001);
        assert_eq!(doc.layers[0].rgba[(0 * w + 0) * 4], 255);
        assert_eq!(doc.layers[1].rgba[(3 * w + 3) * 4 + 2], 255);
        assert_eq!(doc.selection.unwrap()[0], 255);
    }

    #[test]
    fn psdx_embeds_cube_lut() {
        let mut s = String::from("TITLE embedded\nLUT_3D_SIZE 2\n");
        for r in 0..2 { for g in 0..2 { for b in 0..2 {
            s.push_str(&format!("{} {} {}\n", r, g, b));
        }}}
        let lut = import_cube_lut(s.as_bytes()).unwrap();
        let rgba = vec![255u8, 0, 0, 255];
        let layers = vec![PsdxLayer {
            name: "层".into(), rgba: rgba.clone(), opacity: 1.0, visible: true, blend: 0,
        }];
        let bytes = export_psdx(&layers, &rgba, 1, 1, 0, None, Some(&lut)).unwrap();
        let doc = import_psdx(&bytes).unwrap();
        let got = doc.color_lut.expect("PSDX 应回读内嵌 LUT");
        assert_eq!(got.title, "embedded");
        assert_eq!(got.size, 2);
        assert_eq!(got.data.len(), 8);
        assert_eq!(got.data[7], [1.0, 1.0, 1.0]);
    }

    #[test]
    fn cube_lut_identity_roundtrip() {
        // 2×2×2 恒等 LUT：b 变化最快
        let mut s = String::from("TITLE test\nLUT_3D_SIZE 2\n");
        for r in 0..2 { for g in 0..2 { for b in 0..2 {
            s.push_str(&format!("{} {} {}\n", r, g, b));
        }}}
        let lut = import_cube_lut(s.as_bytes()).unwrap();
        assert_eq!(lut.title, "test");
        assert_eq!(lut.size, 2);
        let out = lut.sample(0.4, 0.8, 0.2);
        assert!((out[0] - 0.4).abs() < 0.001);
        assert!((out[1] - 0.8).abs() < 0.001);
        assert!((out[2] - 0.2).abs() < 0.001);
    }

    #[test]
    fn bitmap_png_roundtrip() {
        let rgba = vec![10u8, 20, 30, 255, 40, 50, 60, 128];
        let (bytes, ext) = export_bitmap(&rgba, 2, 1, ExportFormat::Png).unwrap();
        assert_eq!(ext, "png");
        let layers = import_bytes(&bytes, "png").unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].rgba, rgba);
    }

    #[test]
    fn psdx_lazy_export_matches_eager_byte_for_byte_and_compact_roundtrip() {
        let (w, h) = (23usize, 17usize);
        let a = vec![255u8; w * h * 4];
        let mut b = vec![0u8; w * h * 4];
        for y in 3..11 { for x in 4..15 {
            let p = (y * w + x) * 4;
            b[p] = 30; b[p+1] = 200; b[p+2] = 90; b[p+3] = 180;
        }}
        let layers = vec![
            PsdxLayer { name: "底<&>".into(), rgba: a.clone(), opacity: 1.0, visible: true, blend: 0 },
            PsdxLayer { name: "空".into(), rgba: vec![0u8; w*h*4], opacity: 0.5, visible: false, blend: 3 },
            PsdxLayer { name: "斑".into(), rgba: b, opacity: 0.8, visible: true, blend: 14 },
        ];
        let eager = export_psdx(&layers, &a, w, h, 2, None, None).unwrap();
        let metas: Vec<PsdxLayerMeta> = layers.iter().map(|l| PsdxLayerMeta { name: l.name.clone(), opacity: l.opacity, visible: l.visible, blend: l.blend }).collect();
        let lazy = export_psdx_lazy(&metas, &a, w, h, 2, None, None, &[], |i| layers[i].rgba.clone()).unwrap();
        assert_eq!(eager, lazy, "懒导出必须与 eager PSDX 逐字节一致");
        let full_doc = import_psdx(&eager).unwrap();
        let compact = import_psdx_compact(&eager).unwrap();
        assert_eq!(compact.layers.len(), 3);
        for (fl, cl) in full_doc.layers.iter().zip(compact.layers.iter()) {
            let placed = place_rgba_on_canvas(&cl.rgba, cl.w, cl.h, cl.x, cl.y, compact.w, compact.h);
            if cl.w > 0 && cl.h > 0 { assert_eq!(placed, fl.rgba, "紧凑图层贴回整幅后与原图层一致"); }
        }
        // 即使文件尾部 LAYR 被损坏，THMB 直读仍不触碰图层数据。
        let mut damaged = eager.clone();
        if let Some(pos) = damaged.windows(4).position(|w| w == b"LAYR") { damaged[pos..pos+4].copy_from_slice(b"XXXX"); }
        assert!(psdx_list_thumb_from_thmb(&damaged).is_some());
    }

    #[test]
    fn compact_psdx_parallel_compression_is_byte_identical_to_single_worker() {
        let (w, h) = (640usize, 480usize);
        let composite = vec![120u8; w * h * 4];
        let metas: Vec<PsdxLayerMeta> = (0..23).map(|i| PsdxLayerMeta {
            name: format!("层 {i} <&>"), opacity: 0.35 + (i % 6) as f32 * 0.1,
            visible: i % 5 != 0, blend: (i * 3) % tracedraw_io::psd::BLEND_COUNT,
        }).collect();
        let bufs: Vec<(Vec<u8>, i32, i32, usize, usize)> = (0..23).map(|i| {
            let (bw, bh) = (80 + (i * 37) % 420, 60 + (i * 53) % 360);
            let mut v = vec![0u8; bw * bh * 4];
            for (k, px) in v.chunks_exact_mut(4).enumerate() {
                px[0] = ((k * 7 + i * 13) % 256) as u8;
                px[1] = ((k / 97 + i * 29) % 256) as u8;
                px[2] = ((k % 31 + i) % 256) as u8;
                px[3] = if k % 17 == 0 { 0 } else { ((k + i) % 255 + 1) as u8 };
            }
            (v, (i as i32 - 5) * 17 - 40, (i as i32 % 7 - 3) * 61, bw, bh)
        }).collect();
        let extras: Vec<PsdxLayerExtra> = (0..23).map(|i| PsdxLayerExtra { clipped: i % 4 == 1, ..Default::default() }).collect();
        let run = |workers: usize| {
            export_psdx_compact_with_workers(&metas, &composite, w, h, 3, None, None, &extras, workers,
                |i| (std::borrow::Cow::Borrowed(&bufs[i].0), bufs[i].1, bufs[i].2, bufs[i].3, bufs[i].4)).unwrap()
        };
        let s1 = run(1);
        let s4 = run(4);
        assert_eq!(s1, s4, "1 与 4 worker 导出的 PSDX 必须逐字节一致");

        // 单行缓冲直喂 zlib 与整块 write_all 的压缩字节必须完全一致（证明去掉 rows 大缓冲不改变 LAYR 字节）。
        let raw: Vec<u8> = (0..(130 * 97 * 4)).map(|k| ((k * 37 + (k / 131) * 11) % 251) as u8).collect();
        let full_comp = zlib_compress_with(&raw, Compression::new(3)).unwrap();
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(3));
        for row in raw.chunks_exact(130 * 4) { enc.write_all(row).unwrap(); }
        let row_comp = enc.finish().unwrap();
        assert_eq!(full_comp, row_comp, "按行喂 zlib 与整块喂入压缩结果必须逐字节一致");

        // 流式原子落盘文件与内存版 export_psdx_compact 逐字节一致；写失败时保留旧存档且不留临时文件。
        let dir = std::env::temp_dir().join(format!("pstouch_psdx_atomic_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("doc.psdx");
        write_psdx_compact_atomic(&target, &metas, &composite, w, h, 3, None, None, &extras,
            |i| (std::borrow::Cow::Borrowed(&bufs[i].0), bufs[i].1, bufs[i].2, bufs[i].3, bufs[i].4)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), s1, "流式原子保存文件必须与 export_psdx_compact 逐字节一致");
        let back = import_psdx(&std::fs::read(&target).unwrap()).expect("回读流式保存的 PSDX");
        assert_eq!(back.layers.len(), 23);
        // 目标路径所在目录不存在导致创建/重命名失败：旧目标内容不受影响，且不残留 .tmp- 文件。
        let bad_target = dir.join("missing_subdir").join("doc.psdx");
        assert!(write_psdx_compact_atomic(&bad_target, &metas, &composite, w, h, 3, None, None, &extras,
            |i| (std::borrow::Cow::Borrowed(&bufs[i].0), bufs[i].1, bufs[i].2, bufs[i].3, bufs[i].4)).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), s1);
        let leftover = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-")).count();
        assert_eq!(leftover, 0, "失败路径不得残留 .tmp- 临时文件");
        let _ = std::fs::remove_dir_all(&dir);
        let back = import_psdx_compact(&s4).expect("parallel psdx reimport");
        assert_eq!(back.layers.len(), 23);
        for i in 0..23 {
            assert_eq!(back.layers[i].clipped, i % 4 == 1);
        }
    }
}




