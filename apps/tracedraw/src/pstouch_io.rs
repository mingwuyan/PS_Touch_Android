//! PS Touch 图像导入/导出桥接层。
//!
//! 导入导出属于通用能力，直接复用 tracedraw 开源项目里现成的库：
//!   - PSD/PSB（电脑版 Photoshop 原生格式）：tracedraw_io::psd::parse，逐层 PNG → RGBA
//!   - PNG/JPEG/BMP/GIF/WebP/TIFF：image crate 0.25 的 load_from_memory
//!   - 导出 PNG/JPEG/BMP/TIFF：image crate
//!   - 导出 PSD：精简标准写入器（RGB 8bit、raw planar、图层 + 合成），
//!     格式与 tracedraw_io::psd::page_to_psd 一致，可被 Photoshop 与 tracedraw 自身回读。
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
    /// 混合模式索引（PSDX 从 blendmode 属性还原，其余格式为 0=正常）
    pub blend: usize,
}

/// 导出用的图层（直系 RGBA，整幅文档尺寸）
pub struct ExportLayer {
    pub name: String,
    pub rgba: Vec<u8>,
    pub opacity: u8,     // 0~255
    pub visible: bool,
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
        return Ok(import_psdx(bytes)?.layers);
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
    }])
}

/// PSD/PSB 导入：复用 tracedraw_io::psd::parse，把每个图层 Shape 的 PNG 解成 RGBA。
fn import_psd(bytes: &[u8]) -> Result<Vec<ImportedLayer>, String> {
    let imported = tracedraw_io::psd::parse(bytes, &mut IdSource::default())
        .map_err(|e| format!("PSD 解析失败：{e}"))?;
    let mut out = Vec::new();
    for shape in imported.shapes {
        let ShapeKind::Bitmap { png, width_px, height_px, .. } = &shape.kind else {
            continue;
        };
        let img = match image::load_from_memory(png.as_slice()) {
            Ok(v) => v.to_rgba8(),
            Err(_) => continue,
        };
        out.push(ImportedLayer {
            name: shape.name.clone().unwrap_or_else(|| "图层".into()),
            rgba: img.into_raw(),
            w: *width_px as usize,
            h: *height_px as usize,
            opacity: shape.opacity.clamp(0.0, 1.0) as f32,
            visible: shape.visible,
            blend: 0,
        });
    }
    if out.is_empty() {
        return Err("PSD 中没有可读取的图层位图".into());
    }
    Ok(out)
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

/// 精简 PSD 写入器：RGB 8bit、raw planar、图层（可选）+ 合成。
/// 结构与 tracedraw_io::psd::page_to_psd 的写路径一致，Photoshop 可直接打开。
pub fn export_psd(
    layers: &[ExportLayer], composite: &[u8], w: usize, h: usize, dpi: f64,
) -> Vec<u8> {
    let n = w * h;
    let mut out = Vec::with_capacity(n * 3 + layers.len() * n * 4 + 512);

    // ---- File Header (26 bytes) ----
    out.extend_from_slice(b"8BPS");
    out.extend_from_slice(&1u16.to_be_bytes()); // version 1
    out.extend_from_slice(&[0u8; 6]);           // reserved
    out.extend_from_slice(&3u16.to_be_bytes()); // channels = R,G,B
    out.extend_from_slice(&(h as u32).to_be_bytes());
    out.extend_from_slice(&(w as u32).to_be_bytes());
    out.extend_from_slice(&8u16.to_be_bytes()); // depth 8
    out.extend_from_slice(&3u16.to_be_bytes()); // color mode RGB

    // ---- Color Mode Data (empty) ----
    out.extend_from_slice(&0u32.to_be_bytes());

    // ---- Image Resources: resolution 0x03ED ----
    let mut res = Vec::new();
    res.extend_from_slice(b"8BIM");
    res.extend_from_slice(&0x03EDu16.to_be_bytes());
    res.extend_from_slice(&[0, 0]); // empty pascal name, padded to 4
    res.extend_from_slice(&16u32.to_be_bytes());
    let fixed = ((dpi * 65536.0).round() as u32).to_be_bytes();
    res.extend_from_slice(&fixed);   // horizontal resolution
    res.extend_from_slice(&1u16.to_be_bytes()); // inches
    res.extend_from_slice(&2u16.to_be_bytes()); // cm
    res.extend_from_slice(&fixed);   // vertical resolution
    res.extend_from_slice(&1u16.to_be_bytes());
    res.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&(res.len() as u32).to_be_bytes());
    out.extend_from_slice(&res);

    // ---- Layer & Mask Information ----
    let mut layer_info = Vec::new();
    layer_info.extend_from_slice(&(layers.len() as i16).to_be_bytes());
    let channel_len = (2 + n) as u32; // 2 bytes compression marker + n pixels
    for l in layers {
        layer_info.extend_from_slice(&0u32.to_be_bytes());        // top
        layer_info.extend_from_slice(&0u32.to_be_bytes());        // left
        layer_info.extend_from_slice(&(h as u32).to_be_bytes());  // bottom
        layer_info.extend_from_slice(&(w as u32).to_be_bytes());  // right
        layer_info.extend_from_slice(&4u16.to_be_bytes());        // 4 channels: -1,0,1,2
        for ch in [-1i16, 0, 1, 2] {
            layer_info.extend_from_slice(&ch.to_be_bytes());
            layer_info.extend_from_slice(&channel_len.to_be_bytes());
        }
        layer_info.extend_from_slice(b"8BIMnorm");                // blend mode normal
        layer_info.push(l.opacity);
        layer_info.push(0); // clipping: base
        layer_info.push(if l.visible { 0 } else { 2 }); // flags: visible/hidden
        layer_info.push(0);
        let mut extra = Vec::new();
        extra.extend_from_slice(&0u32.to_be_bytes()); // mask data
        extra.extend_from_slice(&0u32.to_be_bytes()); // blending ranges
        put_pascal(&mut extra, &l.name, 4);
        layer_info.extend_from_slice(&(extra.len() as u32).to_be_bytes());
        layer_info.extend_from_slice(&extra);
    }
    // Channel image data (planar): alpha(-1), R, G, B; raw (compression=0)
    for l in layers {
        for ch in [3usize, 0, 1, 2] { // 3 = alpha index in our [r,g,b,a] layout
            layer_info.extend_from_slice(&0u16.to_be_bytes()); // raw
            for i in 0..n {
                let v = if ch == 3 {
                    l.rgba.get(i * 4 + 3).copied().unwrap_or(255)
                } else {
                    l.rgba.get(i * 4 + ch).copied().unwrap_or(0)
                };
                layer_info.push(v);
            }
        }
    }
    if layer_info.len() % 2 == 1 { layer_info.push(0); }
    let mut lm = Vec::new();
    if !layers.is_empty() {
        lm.extend_from_slice(&(layer_info.len() as u32).to_be_bytes());
        lm.extend_from_slice(&layer_info);
        lm.extend_from_slice(&0u32.to_be_bytes()); // global layer mask: none
    } else {
        lm.extend_from_slice(&0u32.to_be_bytes());
    }
    out.extend_from_slice(&(lm.len() as u32).to_be_bytes());
    out.extend_from_slice(&lm);

    // ---- Composite image data: raw, planar RGB ----
    out.extend_from_slice(&0u16.to_be_bytes());
    for ch in 0..3usize {
        for i in 0..n {
            out.push(composite.get(i * 4 + ch).copied().unwrap_or(255));
        }
    }
    out
}

/// Pascal 字符串（长度字节 + 内容），补足到 4 的倍数（PSD 惯例）
fn put_pascal(out: &mut Vec<u8>, s: &str, pad: usize) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(255);
    out.push(len as u8);
    out.extend_from_slice(&bytes[..len]);
    while (out.len()) % pad != 0 { out.push(0); }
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
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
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
            xml_escape(&l.name), l.visible, l.opacity, l.blend,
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
        let mut rgba = vec![0u8; doc_w * doc_h * 4];
        if lw > 0 && lh > 0 {
            if ci >= layer_chunks.len() { return Err("PSDX LAYR 块数量少于 layer 定义".into()); }
            let argb = zlib_decompress(&layer_chunks[ci])?;
            ci += 1;
            if argb.len() < lw * lh * 4 { return Err("PSDX 图层像素长度不足".into()); }
            let pixels = argb_to_rgba(&argb[..lw * lh * 4]);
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
        layers.push(ImportedLayer {
            name, rgba, w: doc_w, h: doc_h, opacity, visible, blend: blend.min(8),
        });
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

/// 列出图库文档（只读头部，不加载图层像素）
pub fn list_documents() -> Vec<DocInfo> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(docs_dir()) else { return out; };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("psdx") { continue; }
        let Ok(bytes) = std::fs::read(&path) else { continue; };
        let Ok(doc) = import_psdx(&bytes) else { continue; };
        // 合成图层 → 80×60 缩略图（白底）
        let mut comp = vec![0u8; doc.w * doc.h * 4];
        for layer in &doc.layers {
            if !layer.visible { continue; }
            let a = layer.opacity;
            for i in 0..doc.w * doc.h {
                let p = i * 4;
                let sa = layer.rgba[p + 3] as f32 / 255.0 * a;
                if sa <= 0.0 { continue; }
                let da = comp[p + 3] as f32 / 255.0;
                let oa = sa + da * (1.0 - sa);
                if oa <= 0.0 { continue; }
                for c in 0..3 {
                    comp[p + c] = ((layer.rgba[p + c] as f32 * sa
                        + comp[p + c] as f32 * da * (1.0 - sa)) / oa).round().clamp(0.0, 255.0) as u8;
                }
                comp[p + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        let (tw, th) = (80usize, 60usize);
        let mut thumb = vec![255u8; tw * th * 4];
        for y in 0..th { for x in 0..tw {
            let sx = (x * doc.w / tw).min(doc.w - 1);
            let sy = (y * doc.h / th).min(doc.h - 1);
            let sp = (sy * doc.w + sx) * 4;
            let dp = (y * tw + x) * 4;
            let sa = comp[sp + 3] as f32 / 255.0;
            for c in 0..3 {
                thumb[dp + c] = (comp[sp + c] as f32 * sa + 255.0 * (1.0 - sa)).round().clamp(0.0, 255.0) as u8;
            }
        }}
        out.push(DocInfo {
            name: path.file_stem().and_then(|s| s.to_str()).unwrap_or("未命名").into(),
            path,
            w: doc.w,
            h: doc.h,
            thumb,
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
    fn psd_roundtrip_reads_layers_back() {
        // 2x1 红色图层 + 合成，导出后再用 tracedraw 的 psd::parse 回读
        let layer_rgba = vec![255u8, 0, 0, 255, 0, 255, 0, 255];
        let comp = layer_rgba.clone();
        let layers = vec![ExportLayer {
            name: "测试层".into(), rgba: layer_rgba, opacity: 255, visible: true,
        }];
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
}



