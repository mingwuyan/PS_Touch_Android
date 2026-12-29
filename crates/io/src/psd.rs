//! PSD / PSB import and export built on `rust-motion-psd` (crates/psd).
//!
//! Reader: parses the full Adobe Photoshop File Formats Specification —
//! PSD v1 and PSB v2, 1/8/16/32-bit, all colour modes, Raw / PackBits RLE /
//! ZIP / ZIP-with-prediction channel data, `Lr16`/`Lr32`/`Layr` global layer
//! blocks, Unicode `luni` names, layer trees (`lsct`), opacity, fill opacity,
//! visibility, blend modes, layer masks and real masks. Layer groups are
//! flattened in bottom-to-top order with their effective opacity and
//! visibility folded into each child; masks are baked into layer alpha.
//!
//! Writer: `PsdBuilder` writes an 8-bit RGB layered PSD with RLE compression,
//! `luni` names, per-layer blend modes / opacity / visibility, full blending
//! ranges and a real merged composite (resource 1057).

use crate::psd_effects;
use rust_motion_psd::{
    path::VectorMaskBlock, BlendMode, Layer, LayerNode, LayerSpec, PixelData, PsdBuilder, PsdFile,
};
use tracedraw_core::{
    document::{Shape, ShapeKind},
    geometry::{Rect, Size},
    id::IdSource,
    Fill, ShapeId,
};

/// Millimetres per pixel at 72 ppi (the default when the file has no
/// resolution resource).
pub const PX_MM: f64 = 25.4 / 72.0;

/// Blend mode indices shared with the Android app (`Layer::blend`, 0..=25).
/// Indices 0..=8 keep the original PS Touch order; 9..=25 append Photoshop modes.
pub const BLEND_NORMAL: usize = psd_composite::NORMAL;
pub const BLEND_DARKEN: usize = psd_composite::DARKEN;
pub const BLEND_MULTIPLY: usize = psd_composite::MULTIPLY;
pub const BLEND_LIGHTEN: usize = psd_composite::LIGHTEN;
pub const BLEND_SCREEN: usize = psd_composite::SCREEN;
pub const BLEND_LINEAR_DODGE: usize = psd_composite::LINEAR_DODGE;
pub const BLEND_OVERLAY: usize = psd_composite::OVERLAY;
pub const BLEND_DIFFERENCE: usize = psd_composite::DIFFERENCE;
pub const BLEND_SUBTRACT: usize = psd_composite::SUBTRACT;
pub const BLEND_COUNT: usize = psd_composite::BLEND_COUNT;

/// Maps an app blend index (0..=25) to a Photoshop 4-byte blend mode.
pub fn blend_from_index(index: usize) -> BlendMode {
    match index {
        psd_composite::DARKEN => BlendMode::Darken,
        psd_composite::MULTIPLY => BlendMode::Multiply,
        psd_composite::LIGHTEN => BlendMode::Lighten,
        psd_composite::SCREEN => BlendMode::Screen,
        psd_composite::LINEAR_DODGE => BlendMode::LinearDodge,
        psd_composite::OVERLAY => BlendMode::Overlay,
        psd_composite::DIFFERENCE => BlendMode::Difference,
        psd_composite::SUBTRACT => BlendMode::Subtract,
        psd_composite::COLOR_BURN => BlendMode::ColorBurn,
        psd_composite::LINEAR_BURN => BlendMode::LinearBurn,
        psd_composite::DARKER_COLOR => BlendMode::DarkerColor,
        psd_composite::COLOR_DODGE => BlendMode::ColorDodge,
        psd_composite::LIGHTER_COLOR => BlendMode::LighterColor,
        psd_composite::SOFT_LIGHT => BlendMode::SoftLight,
        psd_composite::HARD_LIGHT => BlendMode::HardLight,
        psd_composite::VIVID_LIGHT => BlendMode::VividLight,
        psd_composite::LINEAR_LIGHT => BlendMode::LinearLight,
        psd_composite::PIN_LIGHT => BlendMode::PinLight,
        psd_composite::HARD_MIX => BlendMode::HardMix,
        psd_composite::EXCLUSION => BlendMode::Exclusion,
        psd_composite::DIVIDE => BlendMode::Divide,
        psd_composite::HUE => BlendMode::Hue,
        psd_composite::SATURATION => BlendMode::Saturation,
        psd_composite::COLOR => BlendMode::Color,
        psd_composite::LUMINOSITY => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

/// Maps a Photoshop blend mode to an app blend index (0..=25).
/// `Dissolve` and unknown modes degrade to `BLEND_NORMAL`.
pub fn blend_to_index(mode: BlendMode) -> usize {
    match mode {
        BlendMode::Darken => psd_composite::DARKEN,
        BlendMode::Multiply => psd_composite::MULTIPLY,
        BlendMode::Lighten => psd_composite::LIGHTEN,
        BlendMode::Screen => psd_composite::SCREEN,
        BlendMode::LinearDodge => psd_composite::LINEAR_DODGE,
        BlendMode::Overlay => psd_composite::OVERLAY,
        BlendMode::Difference => psd_composite::DIFFERENCE,
        BlendMode::Subtract => psd_composite::SUBTRACT,
        BlendMode::ColorBurn => psd_composite::COLOR_BURN,
        BlendMode::LinearBurn => psd_composite::LINEAR_BURN,
        BlendMode::DarkerColor => psd_composite::DARKER_COLOR,
        BlendMode::ColorDodge => psd_composite::COLOR_DODGE,
        BlendMode::LighterColor => psd_composite::LIGHTER_COLOR,
        BlendMode::SoftLight => psd_composite::SOFT_LIGHT,
        BlendMode::HardLight => psd_composite::HARD_LIGHT,
        BlendMode::VividLight => psd_composite::VIVID_LIGHT,
        BlendMode::LinearLight => psd_composite::LINEAR_LIGHT,
        BlendMode::PinLight => psd_composite::PIN_LIGHT,
        BlendMode::HardMix => psd_composite::HARD_MIX,
        BlendMode::Exclusion => psd_composite::EXCLUSION,
        BlendMode::Divide => psd_composite::DIVIDE,
        BlendMode::Hue => psd_composite::HUE,
        BlendMode::Saturation => psd_composite::SATURATION,
        BlendMode::Color => psd_composite::COLOR,
        BlendMode::Luminosity => psd_composite::LUMINOSITY,
        _ => BLEND_NORMAL,
    }
}

/// One group folder in a layer's group ancestry (outermost → innermost).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupTag {
    /// Nonzero identifier derived from the folder record index (`index + 1`).
    pub id: u32,
    pub name: String,
    pub visible: bool,
    /// `true` for PassThrough groups (children blend directly onto the backdrop),
    /// `false` for isolated groups (children composite into a separate buffer).
    pub pass_through: bool,
    /// App blend index of the group (`blend_from_index` on export).
    pub blend: usize,
    /// Group opacity 0..=255 (used for isolated groups; PassThrough groups fold
    /// their opacity into each child during import).
    pub opacity: u8,
    /// Whether the folder is expanded (`lsct` OpenFolder=true / ClosedFolder=false).
    pub open: bool,
}

#[derive(Debug, Clone)]
pub struct Imported {
    pub shapes: Vec<Shape>,
    pub size: Size,
    pub warnings: Vec<String>,
    /// App blend index for each entry in `shapes` (parallel vector).
    pub blends: Vec<usize>,
    /// Document pixel size `(width, height)` from the PSD header.
    pub px_size: (u32, u32),
    /// Layer pixel rectangles `(left, top, width, height)` in PSD top-down
    /// coordinates, parallel to `shapes`.
    pub layer_rects_px: Vec<(i32, i32, u32, u32)>,
    /// PSD `LayerRecord::clipping != 0` for each entry in `shapes`.
    pub clipped: Vec<bool>,
    /// Non-destructive Photoshop layer styles (`lfx2`) for each entry in `shapes`.
    /// Not baked into the bitmap: callers render them at composition time.
    pub layer_effects: Vec<psd_composite::effects::LayerEffects>,
    /// Non-destructive adjustment layer data (parallel to `shapes`).
    pub layer_adjustments: Vec<Option<psd_composite::adjustments::AdjustmentLayerData>>,
    /// 非破坏填充层参数（纯色 SoCo / 渐变 GdFl；图案填充仍按像素，与 shapes 平行）
    pub layer_fills: Vec<Option<psd_composite::paint::FillLayerData>>,
    /// Editable text metadata parsed from `TySh` (parallel to `shapes`).
    /// Raster pixels stay intact until the user edits the text.
    pub layer_texts: Vec<Option<psd_composite::text::TextLayerData>>,
    /// Group ancestry for each entry in `shapes`, outermost group first.
    pub layer_groups: Vec<Vec<GroupTag>>,
    /// 每个图层「自身」的 PSD visible 标志（不与祖先组显隐相乘），与 `shapes` 平行。
    /// 供支持 GroupTag.visible 分层合成的应用恢复隐藏组内子层各自的原始显隐；
    /// 旧调用方仍可用 `Shape::visible`（自身 visible && 祖先组均可见）。
    pub layer_self_visible: Vec<bool>,
    /// Raw straight-RGBA layer pixels parallel to `shapes`, populated only by
    /// [`parse_layers_rgba`] (skips the PNG encode/decode round trip for apps).
    pub layer_rgba: Vec<Vec<u8>>,
    /// 非调整层独立解析出的 PSD 用户图层蒙版（未烘焙进 layer_rgba alpha），与 shapes 平行。
    pub layer_masks: Vec<Option<psd_composite::masks::LayerMaskData>>,
}

/// Is the buffer a PSD or PSB file?
pub fn is_psd(bytes: &[u8]) -> bool {
    bytes.starts_with(b"8BPS")
}

/// Parse a Photoshop document into one bitmap shape per raster layer.
pub fn parse(bytes: &[u8], ids: &mut IdSource) -> Result<Imported, String> {
    parse_inner(bytes, ids, true)
}

/// Parse PSD/PSB layers directly into straight RGBA buffers (`Imported::layer_rgba`)
/// without encoding per-layer PNGs. `shapes` still carries metadata (names/opacity/
/// rects) with an empty `png` payload; callers that only need layers should use
/// `layer_rgba` together with the parallel metadata vectors.
pub fn parse_layers_rgba(bytes: &[u8], ids: &mut IdSource) -> Result<Imported, String> {
    parse_inner(bytes, ids, false)
}

fn parse_inner(bytes: &[u8], ids: &mut IdSource, want_png: bool) -> Result<Imported, String> {
    let file = PsdFile::from_bytes(bytes).map_err(|e| format!("PSD 解析失败：{e}"))?;
    let header = &file.header;
    let (w, h) = (header.width as f64, header.height as f64);
    let (ppi_x, ppi_y) = file
        .resolution()
        .map(|r| {
            (
                (r.h_res_fixed as f64 / 65536.0).max(1.0),
                (r.v_res_fixed as f64 / 65536.0).max(1.0),
            )
        })
        .unwrap_or((72.0, 72.0));
    let mm_x = 25.4 / ppi_x;
    let mm_y = 25.4 / ppi_y;
    let size = Size::new(w * mm_x, h * mm_y);
    let mut warnings = Vec::new();
    let mut shapes = Vec::new();
    let mut blends = Vec::new();
    let mut rects = Vec::new();
    let mut clipped = Vec::new();
    let mut layer_effects = Vec::new();
    let mut layer_adjustments = Vec::new();
    let mut layer_fills = Vec::new();
    let mut layer_texts = Vec::new();
    let mut layer_groups = Vec::new();
    let mut layer_self_visible = Vec::new();
    let mut layer_rgba = Vec::new();
    let mut layer_masks = Vec::new();
    let mut unsupported_blends = 0usize;
    let mut skipped_effects = 0usize;
    let global_angle = psd_effects::global_angle_of(&file);
    let pattern_map = crate::psd_adjust::build_pattern_map(&file);
    let canvas_w = header.width as usize;
    let canvas_h = header.height as usize;

    // Flatten the layer tree in bottom-to-top order, folding group opacity and
    // visibility into every descendant (section dividers themselves are skipped).
    let mut flat: Vec<(usize, f64, bool, Vec<GroupTag>)> = Vec::new();
    flatten_tree(&file, &file.layer_tree_max_depth(16), 1.0, true, &mut Vec::new(), &mut flat);

    struct DecodedJob {
        fx: psd_composite::effects::LayerEffects,
        skipped_fx: usize,
        adj_out: Option<psd_composite::adjustments::AdjustmentLayerData>,
        pixels: Option<(Vec<u8>, i32, i32, u32, u32)>,
        warns: Vec<String>,
        ty: Option<psd_composite::text::TextLayerData>,
        user_mask: Option<psd_composite::masks::LayerMaskData>,
    }
    // 过滤掉组分隔符/PassThrough 记录，剩余图层的重像素解码（RLE 通道解压、蒙版烘焙、FX/TySh 解析）
    // 放最多 4 线程并行；ShapeId 分配、warnings 合并与数组顺序仍在下方串行按原顺序执行，保证逐字节一致。
    let mut jobs: Vec<(usize, f64, bool, Vec<GroupTag>)> = Vec::new();
    for (idx, group_opacity, group_visible, gpath) in flat {
        let Some(layer) = file.layer(idx) else { continue };
        if layer.record.section_divider().is_some() || layer.record.blend_mode == BlendMode::PassThrough {
            continue;
        }
        jobs.push((idx, group_opacity, group_visible, gpath));
    }
    let decode_one = |j: usize| -> DecodedJob {
        let idx = jobs[j].0;
        let layer = file.layer(idx).expect("job layer index valid");
        let rec = layer.record;
        let fx = psd_effects::parse_layer_effects(rec, global_angle, &pattern_map, rec.rect.left, rec.rect.top);
        let skipped_fx = fx.skipped;
        let parsed_fx = fx.effects;
        let adj_data = crate::psd_adjust::parse_adjustment_layer_data(&layer, canvas_w, canvas_h);
        let solid = if adj_data.is_none() { crate::psd_adjust::parse_solid_fill(rec) } else { None };
        let grad = if adj_data.is_some() || solid.is_some() { None } else { crate::psd_adjust::parse_gradient_fill(rec) };
        let ptn = if adj_data.is_some() || solid.is_some() || grad.is_some() { None } else { crate::psd_adjust::parse_pattern_fill(rec, &pattern_map) };
        let mut local_warns: Vec<String> = Vec::new();
        let (rgba, left, top, px_w, px_h, adj_out) = if let Some(adj) = adj_data {
            let full = vec![0u8; canvas_w * canvas_h * 4];
            (full, 0i32, 0i32, canvas_w as u32, canvas_h as u32, Some(adj))
        } else if solid.is_some() || grad.is_some() || ptn.is_some() {
            let mut full = if let Some(c) = solid {
                psd_composite::paint::render_solid_rgba(canvas_w, canvas_h, c)
            } else if let Some(g) = grad.as_ref() {
                psd_composite::paint::render_gradient_rgba(canvas_w, canvas_h, g)
            } else if let Some(p) = ptn.as_ref() {
                psd_composite::paint::render_pattern_rgba(canvas_w, canvas_h, p)
            } else {
                vec![0u8; canvas_w * canvas_h * 4]
            };
            apply_layer_masks(&layer, &mut full, canvas_w, canvas_h, &mut local_warns);
            (full, 0i32, 0i32, canvas_w as u32, canvas_h as u32, None)
        } else {
            let rgba = match layer.rgba8() {
                Ok(img) => img.data,
                Err(e) => {
                    return DecodedJob {
                        fx: parsed_fx, skipped_fx, adj_out: None, pixels: None,
                        warns: vec![format!("图层「{}」像素解码失败：{e}", layer.name())],
                        ty: None,
                        user_mask: None,
                    };
                }
            };
            let px_w = u32::try_from(rec.rect.width()).unwrap_or(0);
            let px_h = u32::try_from(rec.rect.height()).unwrap_or(0);
            if px_w == 0 || px_h == 0 || rgba.len() != (px_w as usize) * (px_h as usize) * 4 {
                return DecodedJob { fx: parsed_fx, skipped_fx, adj_out: None, pixels: None, warns: Vec::new(), ty: None, user_mask: None };
            }
            (rgba, rec.rect.left, rec.rect.top, px_w, px_h, None)
        };
        if px_w == 0 || px_h == 0 {
            return DecodedJob { fx: parsed_fx, skipped_fx, adj_out: None, pixels: None, warns: Vec::new(), ty: None, user_mask: None };
        }
        let mut rgba = rgba;
        // 非调整像素层/填充层：用户蒙版独立提取为可编辑 LayerMaskData，不乘死进 rgba alpha；
        // 矢量蒙版一期仍烘进图层 alpha（局部坐标修正；user_mask_from_render 已由提取通道表达时不重复乘）。
        let extracted_mask = if adj_out.is_none() {
            extract_user_mask(&layer, &mut local_warns)
        } else {
            None
        };
        if adj_out.is_some() {
            apply_layer_masks(&layer, &mut rgba, canvas_w, canvas_h, &mut local_warns);
        } else {
            let skip_vector = rec.layer_mask().map_or(false, |lm| lm.flags & 8 != 0) && extracted_mask.is_some();
            bake_vector_mask_local(&layer, &mut rgba, px_w as usize, px_h as usize, left, top, canvas_w, canvas_h, skip_vector, &mut local_warns);
        }
        let ty = rec.block(b"TySh").and_then(|b| psd_composite::text::parse_tysh(&b.data, px_w));
        DecodedJob { fx: parsed_fx, skipped_fx, adj_out, pixels: Some((rgba, left, top, px_w, px_h)), warns: local_warns, ty, user_mask: extracted_mask }
    };
    let n_jobs = jobs.len();
    let n_workers = std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(1).min(n_jobs.max(1));
    let results: Vec<std::sync::Mutex<Option<DecodedJob>>> = (0..n_jobs).map(|_| std::sync::Mutex::new(None)).collect();
    if n_workers <= 1 {
        for j in 0..n_jobs { *results[j].lock().unwrap_or_else(|e| e.into_inner()) = Some(decode_one(j)); }
    } else {
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..n_workers {
                let next = &next;
                let results = &results;
                let decode_one = &decode_one;
                scope.spawn(move || loop {
                    let j = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if j >= n_jobs { break; }
                    *results[j].lock().unwrap_or_else(|e| e.into_inner()) = Some(decode_one(j));
                });
            }
        });
    }

    for (j, (idx, group_opacity, group_visible, gpath)) in jobs.into_iter().enumerate() {
        let dj = results[j].lock().unwrap_or_else(|e| e.into_inner()).take().unwrap();
        skipped_effects += dj.skipped_fx;
        warnings.extend(dj.warns);
        let Some((rgba, left, top, px_w, px_h)) = dj.pixels else { continue; };
        let layer = file.layer(idx).unwrap();
        let rec = layer.record;
        let png = if want_png { crate::svg::encode_png(px_w, px_h, &rgba) } else { Vec::new() };
        if !want_png { layer_rgba.push(rgba); }
        let rect = Rect::new(
            left as f64 * mm_x,
            size.height - (top + px_h as i32) as f64 * mm_y,
            (left + px_w as i32) as f64 * mm_x,
            size.height - top as f64 * mm_y,
        );
        let opacity = (rec.opacity as f64 / 255.0)
            * (rec.fill_opacity() as f64 / 255.0)
            * group_opacity;
        let mut s = Shape::new(
            ShapeId(ids.shape().0),
            ShapeKind::Bitmap {
                rect,
                width_px: px_w,
                height_px: px_h,
                png: png.into(),
                fx: None,
            },
        );
        s.fill = Fill::None;
        s.stroke = None;
        s.opacity = opacity.clamp(0.0, 1.0);
        s.visible = rec.is_visible() && group_visible;
        s.name = Some(layer.name());
        let b = blend_to_index(rec.blend_mode);
        if b == BLEND_NORMAL && rec.blend_mode != BlendMode::Normal {
            unsupported_blends += 1;
        }
        blends.push(b);
        rects.push((left, top, px_w, px_h));
        clipped.push(rec.clipping != 0);
        layer_effects.push(dj.fx);
        let fill_param = if dj.adj_out.is_some() {
            None
        } else if let Some(c) = crate::psd_adjust::parse_solid_fill(rec) {
            Some(psd_composite::paint::FillLayerData::Solid { rgb: c })
        } else {
            crate::psd_adjust::parse_gradient_fill(rec).map(psd_composite::paint::FillLayerData::Gradient)
        };
        layer_fills.push(fill_param);
        layer_adjustments.push(dj.adj_out);
        layer_texts.push(dj.ty);
        layer_groups.push(gpath);
        layer_self_visible.push(rec.is_visible());
        layer_masks.push(dj.user_mask);
        shapes.push(s);
    }

    if skipped_effects > 0 {
        warnings.push(format!(
            "{skipped_effects} 个图层样式子项（如引用了文档未内嵌图案的图案效果）暂未渲染；已支持的效果已作为可调图层效果载入"
        ));
    }

    if unsupported_blends > 0 {
        warnings.push(format!(
            "{unsupported_blends} 个图层使用了尚未实现的 PSD 混合模式（如溶解），已降级为「正常」"
        ));
    }

    // Only fall back to the merged composite when no raster layer could be read.
        if shapes.is_empty() {
        match file.composite_rgba8() {
            Ok(img) => {
                let png = if want_png { crate::svg::encode_png(img.width, img.height, &img.data) } else { Vec::new() };
                if !want_png { layer_rgba.push(img.data.clone()); }
                let mut s = Shape::new(
                    ShapeId(ids.shape().0),
                    ShapeKind::Bitmap {
                        rect: Rect::new(0.0, 0.0, size.width, size.height),
                        width_px: img.width,
                        height_px: img.height,
                        png: png.into(),
                        fx: None,
                    },
                );
                s.fill = Fill::None;
                s.stroke = None;
                s.name = Some("背景".into());
                shapes.push(s);
                blends.push(BLEND_NORMAL);
                rects.push((0, 0, img.width, img.height));
                clipped.push(false);
                layer_effects.push(psd_composite::effects::LayerEffects::default());
                layer_adjustments.push(None);
                layer_fills.push(None);
                layer_texts.push(None);
                layer_groups.push(Vec::new());
                layer_self_visible.push(true);
                layer_masks.push(None);
            }
            Err(e) => return Err(format!("PSD 图层与合成图均无法解码：{e}")),
        }
    }

    Ok(Imported {
        shapes,
        size,
        warnings,
        blends,
        px_size: (file.header.width, file.header.height),
        layer_rects_px: rects,
        clipped,
        layer_effects,
        layer_adjustments,
        layer_fills,
        layer_texts,
        layer_groups,
        layer_self_visible,
        layer_rgba,
        layer_masks,
    })
}

fn flatten_tree(
    file: &PsdFile,
    nodes: &[LayerNode],
    opacity: f64,
    visible: bool,
    path: &mut Vec<GroupTag>,
    out: &mut Vec<(usize, f64, bool, Vec<GroupTag>)>,
) {
    for node in nodes {
        match node {
            LayerNode::Layer { index } => out.push((*index, opacity, visible, path.clone())),
            LayerNode::Group { index, children, .. } => {
                let (child_opacity, child_visible, tag) = match file.layers().get(*index) {
                    Some(rec) => {
                        let pass_through = rec.blend_mode == BlendMode::PassThrough;
                        // Isolated groups keep their own opacity on the group
                        // record so it is applied once when the whole group is
                        // blended, not once per child.
                        let folded = if pass_through {
                            opacity * (rec.opacity as f64 / 255.0)
                        } else {
                            opacity
                        };
                        (
                            folded,
                            visible && rec.is_visible(),
                            Some(GroupTag {
                                id: *index as u32 + 1,
                                name: file.layer(*index).map(|l| l.name()).unwrap_or_else(|| "组".into()),
                                visible: rec.is_visible(),
                                pass_through,
                                blend: blend_to_index(rec.blend_mode),
                                opacity: rec.opacity,
                                open: rec.section_type() != rust_motion_psd::tagged::SectionType::ClosedFolder,
                            }),
                        )
                    }
                    None => (opacity, visible, None),
                };
                let pushed = tag.is_some();
                if let Some(t) = tag {
                    path.push(t);
                }
                flatten_tree(file, children, child_opacity, child_visible, path, out);
                if pushed {
                    path.pop();
                }
            }
        }
    }
}

/// Bakes a layer's user/real mask and vector mask into its alpha channel.
/// Handles mask flags (disabled/inverted/from-render), density and feather
/// parameters, and `vmsk`/`vsms` Bézier path rasterisation.
fn apply_layer_masks(
    layer: &Layer<'_>,
    rgba: &mut [u8],
    canvas_w: usize,
    canvas_h: usize,
    warnings: &mut Vec<String>,
) {
    let n = canvas_w * canvas_h;
    if n == 0 || rgba.len() < n * 4 {
        return;
    }
    let rec = layer.record;
    let lm = rec.layer_mask();
    let mut params = psd_composite::MaskParams {
        background: 255,
        ..Default::default()
    };
    if let Some(m) = lm {
        params.disabled = m.flags & 2 != 0;
        params.invert = m.flags & 4 != 0;
        params.background = m.default_color;
        params.from_vector_render = m.flags & 8 != 0;
        if let Some(p) = m.parameters {
            params.density = p.user_density;
            params.feather = p.user_feather;
        }
    }
    if !params.disabled {
        if let Some(user) = layer.user_mask() {
            match user {
                Ok(m) => {
                    let mut full = vec![params.background; n];
                    for my in 0..m.height as i32 {
                        let dy = m.top + my;
                        if dy < 0 || dy >= canvas_h as i32 {
                            continue;
                        }
                        for mx in 0..m.width as i32 {
                            let dx = m.left + mx;
                            if dx < 0 || dx >= canvas_w as i32 {
                                continue;
                            }
                            full[dy as usize * canvas_w + dx as usize] =
                                m.data[my as usize * m.width as usize + mx as usize];
                        }
                    }
                    psd_composite::apply_mask_params(&mut full, canvas_w, canvas_h, &params);
                    psd_composite::multiply_alpha_by_mask(rgba, &full, params.invert);
                }
                Err(e) => warnings.push(format!("图层「{}」蒙版解码失败：{e}", layer.name())),
            }
        }
    }
    if let Some(block) = rec
        .block(b"vmsk")
        .or_else(|| rec.block(b"vsms"))
    {
        match VectorMaskBlock::from_bytes(&block.data) {
            Ok(vm) if vm.flags & VectorMaskBlock::FLAG_DISABLED == 0 => {
                let subs = vm.path.subpaths();
                if subs.is_empty() && !vm.path.initial_fill() {
                    return;
                }
                let invert = vm.flags & VectorMaskBlock::FLAG_INVERT != 0;
                let mut vmask = psd_composite::rasterize_vector_mask(
                    &subs,
                    canvas_w,
                    canvas_h,
                    invert,
                    vm.path.initial_fill(),
                );
                if let Some(p) = lm.and_then(|m| m.parameters) {
                    let vp = psd_composite::MaskParams {
                        density: p.vector_density,
                        feather: p.vector_feather,
                        background: 0,
                        ..Default::default()
                    };
                    psd_composite::apply_mask_params(&mut vmask, canvas_w, canvas_h, &vp);
                }
                psd_composite::multiply_alpha_by_mask(rgba, &vmask, false);
            }
            Ok(_) => {}
            Err(e) => warnings.push(format!(
                "图层「{}」矢量蒙版解析失败：{e}",
                layer.name()
            )),
        }
    }
}

/// 从 PSD 图层记录提取用户蒙版（不烘进图层像素 alpha）。停用状态保留为 enabled=false，可后续重新启用。
fn extract_user_mask(
    layer: &Layer<'_>,
    warnings: &mut Vec<String>,
) -> Option<psd_composite::masks::LayerMaskData> {
    use psd_composite::masks::LayerMaskData;
    let rec = layer.record;
    let lm = rec.layer_mask();
    let user = layer.user_mask()?;
    let m = match user {
        Ok(m) => m,
        Err(e) => {
            warnings.push(format!("图层「{}」蒙版解码失败：{e}", layer.name()));
            return None;
        }
    };
    let (mut flags, mut density, mut feather, mut bg) = (0u8, 255u8, 0.0f64, m.default_value);
    if let Some(lm) = lm {
        flags = lm.flags;
        bg = if m.data.is_empty() { lm.default_color } else { m.default_value };
        if let Some(p) = lm.parameters {
            density = p.user_density.unwrap_or(255);
            feather = if flags & 8 != 0 {
                p.user_feather.or(p.vector_feather).unwrap_or(0.0)
            } else {
                p.user_feather.unwrap_or(0.0)
            };
        }
    }
    // FLAG_RELATIVE(bit0) 置位时蒙版矩形相对图层左上角；否则为画布绝对坐标。
    let (gx, gy) = if flags & 1 != 0 {
        (rec.rect.left.saturating_add(m.left), rec.rect.top.saturating_add(m.top))
    } else {
        (m.left, m.top)
    };
    let mut data = m.data;
    let mut default_color = bg;
    if flags & 4 != 0 {
        // 旧版 FLAG_INVERT（bit2，值 4）：一次性折算进像素，避免下游再二次反相。
        for v in data.iter_mut() { *v = 255 - *v; }
        default_color = 255 - default_color;
    }
    Some(LayerMaskData {
        x: gx,
        y: gy,
        w: m.width,
        h: m.height,
        default_color,
        data: std::sync::Arc::new(data),
        enabled: flags & 2 == 0,
        linked: true,
        density,
        feather,
        rev: 1,
    })
}

/// 仅烘焙矢量蒙版，且严格按图层局部 bbox (ox, oy, px_w, px_h) 从整幅画布蒙版索引对应像素。
fn bake_vector_mask_local(
    layer: &Layer<'_>,
    rgba: &mut [u8],
    px_w: usize,
    px_h: usize,
    ox: i32,
    oy: i32,
    canvas_w: usize,
    canvas_h: usize,
    skip_vector: bool,
    warnings: &mut Vec<String>,
) {
    if skip_vector || px_w == 0 || px_h == 0 || rgba.len() < px_w * px_h * 4 { return; }
    let rec = layer.record;
    if let Some(block) = rec.block(b"vmsk").or_else(|| rec.block(b"vsms")) {
        match VectorMaskBlock::from_bytes(&block.data) {
            Ok(vm) if vm.flags & VectorMaskBlock::FLAG_DISABLED == 0 => {
                let subs = vm.path.subpaths();
                if subs.is_empty() && !vm.path.initial_fill() { return; }
                let invert = vm.flags & VectorMaskBlock::FLAG_INVERT != 0;
                let mut vmask = psd_composite::rasterize_vector_mask(
                    &subs, canvas_w, canvas_h, invert, vm.path.initial_fill(),
                );
                if let Some(p) = rec.layer_mask().and_then(|m| m.parameters) {
                    let vp = psd_composite::MaskParams {
                        density: p.vector_density,
                        feather: p.vector_feather,
                        background: 0,
                        ..Default::default()
                    };
                    psd_composite::apply_mask_params(&mut vmask, canvas_w, canvas_h, &vp);
                }
                for ly in 0..px_h {
                    let cy = oy as i64 + ly as i64;
                    if cy < 0 || cy >= canvas_h as i64 { continue; }
                    for lx in 0..px_w {
                        let cx = ox as i64 + lx as i64;
                        if cx < 0 || cx >= canvas_w as i64 { continue; }
                        let m = vmask[cy as usize * canvas_w + cx as usize] as u32;
                        let ai = (ly * px_w + lx) * 4 + 3;
                        rgba[ai] = ((rgba[ai] as u32 * m) / 255) as u8;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => warnings.push(format!("图层「{}」矢量蒙版解析失败：{e}", layer.name())),
        }
    }
}

/// A layer to write into a PSD file (straight RGBA8, full canvas size).
fn apply_adjustment_or_fill_blocks(
    spec: &mut rust_motion_psd::LayerSpec,
    _w: u32,
    _h: u32,
    adj: Option<&psd_composite::adjustments::AdjustmentLayerData>,
    fill: Option<&psd_composite::paint::FillLayerData>,
) {
    use psd_composite::adjustments::AdjustmentSpec;
    use psd_composite::paint::FillLayerData;
    if let Some(a) = adj {
        for b in crate::psd_adjust::adjustment_tag_blocks(&a.spec) {
            spec.extra_blocks.push(b);
        }
    }
    let _ = AdjustmentSpec::Invert;
    if let Some(f) = fill {
        let block = match f {
            FillLayerData::Solid { rgb } => crate::psd_adjust::solid_fill_block(*rgb),
            FillLayerData::Gradient(g) => crate::psd_adjust::gradient_fill_block(g),
        };
        spec.extra_blocks.push(block);
    }
}

/// 把调整层自身 PSD 蒙版权重（adj.mask）与宿主用户图层蒙版（layer_mask）合并为一张 PSD `-2` 蒙版
pub fn merged_adjustment_mask(
    w: u32,
    h: u32,
    user_mask: Option<&psd_composite::masks::LayerMaskData>,
    adj: &psd_composite::adjustments::AdjustmentLayerData,
) -> Option<rust_motion_psd::MaskSpec> {
    let n = w as usize * h as usize;
    if n == 0 { return None; }
    let mut plane = match user_mask {
        Some(m) => m.effective_canvas(w as usize, h as usize),
        None => vec![255u8; n],
    };
    if !adj.mask.is_empty() {
        for i in 0..n {
            let mw = adj.mask.get(i).copied().unwrap_or(255) as u32;
            plane[i] = ((plane[i] as u32 * mw + 127) / 255) as u8;
        }
    }
    if user_mask.is_none() && plane.iter().all(|&v| v == 255) {
        return None;
    }
    Some(rust_motion_psd::MaskSpec {
        rect: rust_motion_psd::layer::Rect::from_xywh(0, 0, w, h),
        data: plane,
        default_color: 255,
        disabled: user_mask.map(|m| !m.enabled).unwrap_or(false),
    })
}

pub struct PsdExportLayer<'a> {
    pub name: &'a str,
    pub rgba: &'a [u8],
    pub opacity: u8,
    pub visible: bool,
    pub blend: usize,
    /// Write the PSD `clipping` flag (clip to the nearest base layer below).
    pub clipped: bool,
    /// Live Photoshop text metadata (`TySh`); pixels are still written as raster cache.
    pub text: Option<&'a psd_composite::text::TextExportData>,
    /// Outermost-to-innermost group ancestry (`lsct` folders written on export).
    pub groups: &'a [GroupTag],
    /// 非破坏图层蒙版（写入标准 -2 通道；layer rgba 应保持未乘用户蒙版的原始像素）。
    pub user_mask: Option<&'a psd_composite::masks::LayerMaskData>,
    /// 非破坏标准调整层数据（写入 levl/curv 等原生块，独立成层不烘像素）
    pub adjustment: Option<&'a psd_composite::adjustments::AdjustmentLayerData>,
    /// 非破坏动态填充参数（写入 SoCo / GdFl 原生块，同时保留像素画面）
    pub fill: Option<&'a psd_composite::paint::FillLayerData>,
}

/// Write layered RGBA buffers + a flattened composite as a Photoshop PSD.
/// Uses RLE compression, `luni` Unicode names and per-layer Photoshop blend
/// modes / opacity / visibility, plus a real merged composite (resource 1057).
pub fn layers_to_psd(
    w: u32,
    h: u32,
    dpi: f64,
    layers: &[PsdExportLayer<'_>],
    composite: &[u8],
) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let n = w as usize * h as usize;
    if composite.len() < n * 4 || layers.iter().any(|l| l.rgba.len() < n * 4) {
        return None;
    }
    let mut b = PsdBuilder::new(w, h)
        .resolution(dpi.clamp(1.0, 3000.0))
        .compression(rust_motion_psd::Compression::Rle);
    // PsdBuilder pushes bottom-to-top: begin_group emits the bounding divider
    // below the group and end_group emits the folder record above its children.
    // Group opacity was folded into child alpha during import, so exported
    // folders carry opacity 255 to avoid applying it twice.
    let mut open_ids: Vec<u32> = Vec::new();
    for l in layers {
        let common = open_ids
            .iter()
            .zip(l.groups.iter())
            .take_while(|(a, b)| **a == b.id)
            .count();
        while open_ids.len() > common {
            b.end_group().ok()?;
            open_ids.pop();
        }
        for g in &l.groups[common..] {
            let mut gs = rust_motion_psd::GroupSpec::new(&g.name);
            gs.opacity = if g.pass_through { 255 } else { g.opacity };
            gs.visible = g.visible;
            gs.open = g.open;
            gs.blend_mode = if g.pass_through {
                BlendMode::PassThrough
            } else {
                blend_from_index(g.blend)
            };
            b.begin_group(gs);
            open_ids.push(g.id);
        }
        // Tight alpha bbox (keeps document coordinates via left/top while
        // avoiding full-canvas transparent padding for small layers).
        let (cw_us, ch_us) = (w as usize, h as usize);
        let (mut min_x, mut min_y) = (cw_us, ch_us);
        let (mut max_x, mut max_y) = (0usize, 0usize);
        for y in 0..ch_us {
            let row = y * cw_us * 4;
            for x in 0..cw_us {
                if l.rgba[row + x * 4 + 3] != 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        let (lx, ty, bw, bh, sub) = if min_x <= max_x && min_y <= max_y {
            let bw = max_x - min_x + 1;
            let bh = max_y - min_y + 1;
            let mut sub = Vec::with_capacity(bw * bh * 4);
            for y in min_y..=max_y {
                let s = (y * cw_us + min_x) * 4;
                sub.extend_from_slice(&l.rgba[s..s + bw * 4]);
            }
            (min_x as i32, min_y as i32, bw as u32, bh as u32, sub)
        } else {
            (0, 0, 1u32, 1u32, vec![0u8; 4])
        };
        let mut spec = LayerSpec::new(l.name, lx, ty, bw, bh, PixelData::Rgba8(sub));
        spec.blend_mode = blend_from_index(l.blend);
        spec.opacity = l.opacity;
        spec.visible = l.visible;
        spec.clipping = l.clipped;
        apply_adjustment_or_fill_blocks(&mut spec, w, h, l.adjustment, l.fill);
        if let Some(m) = l.user_mask {
            spec.mask = Some(m.to_psd_mask_spec());
        }
        if let Some(adj) = l.adjustment {
            if let Some(ms) = merged_adjustment_mask(w, h, l.user_mask, adj) {
                spec.mask = Some(ms);
            }
        }
        if let Some(t) = l.text {
            spec.extra_blocks.push(rust_motion_psd::TaggedBlock::new(
                *b"TySh",
                psd_composite::text::build_tysh(t),
            ));
        }
        b.push_layer(spec);
    }
    while !open_ids.is_empty() {
        b.end_group().ok()?;
        open_ids.pop();
    }
    b.composite(PixelData::Rgba8(composite[..n * 4].to_vec()));
    b.to_bytes().ok()
}

/// Export layer whose `rgba` holds only its tight rectangle `(x, y, width, height)`
/// rather than a full-canvas buffer. Avoids expanding every layer of a large PSD
/// into a document-sized allocation just to export it again.
pub struct PsdExportTightLayer<'a> {
    pub name: &'a str,
    pub rgba: &'a [u8],
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub opacity: u8,
    pub visible: bool,
    pub blend: usize,
    pub clipped: bool,
    pub text: Option<&'a psd_composite::text::TextExportData>,
    pub groups: &'a [GroupTag],
    /// 非破坏图层蒙版（写入标准 -2 通道；layer rgba 应保持未乘用户蒙版的原始像素）。
    pub user_mask: Option<&'a psd_composite::masks::LayerMaskData>,
    /// 非破坏标准调整层数据（写入 levl/curv 等原生块，独立成层不烘像素）
    pub adjustment: Option<&'a psd_composite::adjustments::AdjustmentLayerData>,
    /// 非破坏动态填充参数（写入 SoCo / GdFl 原生块，同时保留像素画面）
    pub fill: Option<&'a psd_composite::paint::FillLayerData>,
}

pub fn layers_to_psd_tight(
    w: u32,
    h: u32,
    dpi: f64,
    layers: &[PsdExportTightLayer<'_>],
    composite: &[u8],
) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let n = w as usize * h as usize;
    if composite.len() < n * 4 || layers.iter().any(|l| {
        l.width == 0 || l.height == 0
            || (l.width as usize).checked_mul(l.height as usize)
                .and_then(|p| p.checked_mul(4)).map_or(true, |need| l.rgba.len() < need)
    }) {
        return None;
    }
    let mut b = PsdBuilder::new(w, h)
        .resolution(dpi.clamp(1.0, 3000.0))
        .compression(rust_motion_psd::Compression::Rle);
    let mut open_ids: Vec<u32> = Vec::new();
    for l in layers {
        let common = open_ids.iter().zip(l.groups.iter()).take_while(|(a, c)| **a == c.id).count();
        while open_ids.len() > common { b.end_group().ok()?; open_ids.pop(); }
        for g in &l.groups[common..] {
            let mut gs = rust_motion_psd::GroupSpec::new(&g.name);
            gs.opacity = if g.pass_through { 255 } else { g.opacity };
            gs.visible = g.visible;
            gs.open = g.open;
            gs.blend_mode = if g.pass_through { BlendMode::PassThrough } else { blend_from_index(g.blend) };
            b.begin_group(gs);
            open_ids.push(g.id);
        }
        let len = l.width as usize * l.height as usize * 4;
        let mut spec = LayerSpec::new(l.name, l.x, l.y, l.width, l.height, PixelData::Rgba8(l.rgba[..len].to_vec()));
        spec.blend_mode = blend_from_index(l.blend);
        spec.opacity = l.opacity;
        spec.visible = l.visible;
        spec.clipping = l.clipped;
        apply_adjustment_or_fill_blocks(&mut spec, w, h, l.adjustment, l.fill);
        if let Some(m) = l.user_mask {
            spec.mask = Some(m.to_psd_mask_spec());
        }
        if let Some(adj) = l.adjustment {
            if let Some(ms) = merged_adjustment_mask(w, h, l.user_mask, adj) {
                spec.mask = Some(ms);
            }
        }
        if let Some(t) = l.text {
            spec.extra_blocks.push(rust_motion_psd::TaggedBlock::new(*b"TySh", psd_composite::text::build_tysh(t)));
        }
        b.push_layer(spec);
    }
    while !open_ids.is_empty() { b.end_group().ok()?; open_ids.pop(); }
    b.composite(PixelData::Rgba8(composite[..n * 4].to_vec()));
    b.to_bytes().ok()
}

/// Largest pixel dimension written (the PSD version 1 limit is 30000).
const MAX_WRITE_PX: f64 = 30000.0;

/// Render one page and write it as a layered Photoshop PSD.
pub fn page_to_psd(doc: &tracedraw_core::Document, page_index: usize, dpi: f64) -> Option<Vec<u8>> {
    let page = doc.pages.get(page_index)?;
    let page_id = page.id;
    let max_dpi = (MAX_WRITE_PX / page.size.width.max(page.size.height) * 25.4).max(1.0);
    let dpi = dpi.clamp(1.0, max_dpi);
    let zoom = dpi / 25.4;
    let w = (page.size.width * zoom).ceil().max(1.0) as u32;
    let h = (page.size.height * zoom).ceil().max(1.0) as u32;
    let view = tracedraw_render::ViewTransform {
        zoom,
        origin_x: 0.0,
        origin_y: h as f64,
    };
    let opts = || tracedraw_render::RenderOptions {
        width: w,
        height: h,
        view,
        preview: None,
        wireframe: false,
        simulate_overprints: false,
        complex_effects: true,
        anti_alias: true,
        draft: false,
        focus: None,
    };

    // One render per visible layer, with every other layer hidden.
    let layer_ids: Vec<(tracedraw_core::id::LayerId, String)> = doc
        .layers_drawn_for_page(page_id)
        .ok()?
        .iter()
        .filter(|l| l.visible)
        .map(|l| (l.id, l.name.clone()))
        .collect();
    let mut rgba_layers: Vec<(String, Vec<u8>)> = Vec::new();
    for (id, name) in &layer_ids {
        let mut one = doc.clone();
        for l in one.master.iter_mut() {
            l.visible = l.id == *id;
        }
        for p in one.pages.iter_mut() {
            for l in p.layers.iter_mut() {
                l.visible = l.id == *id;
            }
        }
        let px = tracedraw_render::render_page(&one, page_id, &opts())?;
        rgba_layers.push((name.clone(), unpremultiply(&px)));
    }
    let composite = tracedraw_render::render_page_image_with(doc, page_id, dpi, &opts())?;
    let comp = unpremultiply(&composite);
    let exp: Vec<PsdExportLayer<'_>> = rgba_layers
        .iter()
        .map(|(name, rgba)| PsdExportLayer { adjustment: None, fill: None,
            name,
            rgba,
            opacity: 255,
            visible: true,
            blend: BLEND_NORMAL,
            clipped: false,
            text: None,
            groups: &[],
         user_mask: None })
        .collect();
    layers_to_psd(w, h, dpi, &exp, &comp)
}

fn unpremultiply(px: &tiny_skia::Pixmap) -> Vec<u8> {
    px.pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_motion_psd::{Compression, LayerSpec};

    #[test]
    fn raw_rgb_composite_becomes_one_bitmap() {
        let mut b = PsdBuilder::new(2, 1).compression(Compression::Raw);
        b.composite(PixelData::Rgba8(vec![255, 0, 0, 255, 0, 255, 0, 255]));
        let bytes = b.to_bytes().unwrap();
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).expect("parse");
        assert_eq!(imp.shapes.len(), 1);
        assert_eq!(imp.blends.len(), 1);
        let ShapeKind::Bitmap { png, width_px, .. } = &imp.shapes[0].kind else {
            panic!("expected bitmap");
        };
        assert_eq!(*width_px, 2);
        let pm = tiny_skia::Pixmap::decode_png(png).unwrap();
        assert_eq!((pm.pixels()[0].red(), pm.pixels()[1].green()), (255, 255));
        assert!((imp.size.width - 2.0 * PX_MM).abs() < 1e-9);
    }

    #[test]
    fn layer_params_roundtrip_name_opacity_visibility_blend() {
        let mut b = PsdBuilder::new(2, 2);
        let mut spec = LayerSpec::new(
            "中文图层",
            1,
            1,
            1,
            1,
            PixelData::Rgba8(vec![10, 20, 30, 255]),
        );
        spec.opacity = 200;
        spec.visible = false;
        spec.blend_mode = BlendMode::Multiply;
        b.push_layer(spec);
        b.composite(PixelData::Rgba8(vec![0; 16]));
        let bytes = b.to_bytes().unwrap();
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.shapes.len(), 1);
        assert_eq!(imp.shapes[0].name.as_deref(), Some("中文图层"));
        assert!(!imp.shapes[0].visible);
        assert!((imp.shapes[0].opacity - 200.0 / 255.0).abs() < 1e-6);
        assert_eq!(imp.blends[0], BLEND_MULTIPLY);
        assert_eq!(blend_to_index(blend_from_index(BLEND_MULTIPLY)), BLEND_MULTIPLY);
    }

    #[test]
    fn zip_prediction_and_16bit_layer_decode() {
        let mut b = PsdBuilder::new(2, 1).depth(16).compression(Compression::ZipPrediction);
        b.push_layer(LayerSpec::new(
            "L",
            0,
            0,
            2,
            1,
            PixelData::Rgba16(vec![65535, 0, 0, 65535, 0, 65535, 0, 65535]),
        ));
        b.composite(PixelData::Rgba16(vec![65535; 8]));
        let bytes = b.to_bytes().unwrap();
        assert_eq!(bytes[..4], *b"8BPS");
        let file = PsdFile::from_bytes(&bytes).unwrap();
        assert_eq!(file.header.depth, 16);
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.shapes.len(), 1);
        let ShapeKind::Bitmap { png, .. } = &imp.shapes[0].kind else { panic!(); };
        let pm = tiny_skia::Pixmap::decode_png(png).unwrap();
        assert_eq!(pm.pixels()[0].red(), 255);
        assert_eq!(pm.pixels()[1].green(), 255);
    }

    #[test]
    fn layers_to_psd_encodes_blend_and_luni() {
        let rgba = vec![[255, 0, 0, 255]; 4].concat();
        let exp = [PsdExportLayer { adjustment: None, fill: None, name: "滤色层",
            rgba: &rgba,
            opacity: 128,
            visible: true,
            blend: BLEND_SCREEN,
            clipped: false,
            text: None,
            groups: &[],
         user_mask: None }];
        let bytes = layers_to_psd(2, 2, 72.0, &exp, &rgba).unwrap();
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.shapes[0].name.as_deref(), Some("滤色层"));
        assert_eq!(imp.blends[0], BLEND_SCREEN);
        assert!((imp.shapes[0].opacity - 128.0 / 255.0).abs() < 1e-6);
    }

    #[test]
    fn written_psd_reads_back_with_its_layers_and_pixels() {
        use tracedraw_core::geometry::{Rect, Size};
        use tracedraw_core::{Color, Shape};

        let mut doc = tracedraw_core::Document::new("t", Size::new(20.0, 10.0));
        let mut ids = doc.ids().clone();
        let mut r = Shape::new(
            ids.shape(),
            ShapeKind::Rect {
                rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                radius: 0.0,
                corners: None,
            },
        );
        r.fill = Fill::Solid(Color::rgb8(255, 0, 0));
        r.stroke = None;
        doc.pages[0].layers[0].shapes.push(r);
        let second = tracedraw_core::Layer::new(ids.layer(), "Top");
        doc.pages[0].layers.push(second);
        doc.set_ids(ids);
        let bytes = page_to_psd(&doc, 0, 25.4).unwrap();
        assert!(bytes.starts_with(b"8BPS"));
        let mut rid = IdSource::default();
        let back = parse(&bytes, &mut rid).unwrap();
        assert_eq!(back.shapes.len(), 2, "one layer per document layer");
        assert!((back.size.width - 20.0).abs() < 0.5, "{:?}", back.size);
        let ShapeKind::Bitmap { png, width_px, .. } = &back.shapes[0].kind else {
            panic!("expected a bitmap layer");
        };
        // Tight bbox writes only the 10px non-transparent half at canvas x=0.
        assert_eq!(*width_px, 10);
        assert_eq!((back.layer_rects_px[0].0, back.layer_rects_px[0].2), (0, 10));
        let img = image::load_from_memory(png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(2, 5).0, [255, 0, 0, 255]);
        assert!(page_to_psd(&doc, 5, 72.0).is_none());
    }

    #[test]
    fn parse_layers_rgba_matches_png_path_pixels_without_encoding_png() {
        let mut b = PsdBuilder::new(3, 2).compression(Compression::Raw);
        let rgba = vec![
            10u8, 20, 30, 255, 0, 0, 0, 0, 40, 50, 60, 128,
            70, 80, 90, 255, 1, 2, 3, 4, 200, 100, 50, 255,
        ];
        b.composite(PixelData::Rgba8(rgba.clone()));
        let src = b.to_bytes().unwrap();
        let mut ids = IdSource::default();
        let imp = parse_layers_rgba(&src, &mut ids).unwrap();
        assert_eq!(imp.layer_rgba.len(), imp.shapes.len());
        assert_eq!(imp.layer_rgba.len(), 1);
        let ShapeKind::Bitmap { png, .. } = &imp.shapes[0].kind else { panic!() };
        assert!(png.is_empty(), "raw RGBA 模式不应编码 PNG");
        // 与既有 PNG 路径解码出的像素逐字节一致
        let png_imp = parse(&src, &mut IdSource::default()).unwrap();
        let ShapeKind::Bitmap { png, .. } = &png_imp.shapes[0].kind else { panic!() };
        let via_png = image::load_from_memory(png.as_slice()).unwrap().to_rgba8().into_raw();
        assert_eq!(imp.layer_rgba[0], via_png);
    }

    #[test]
    fn zero_layer_psd_fallback_name_survives_roundtrip() {
        let mut b = PsdBuilder::new(2, 2).compression(Compression::Raw);
        let comp = vec![[40u8, 50, 60, 255]; 4].concat();
        b.composite(PixelData::Rgba8(comp.clone()));
        let src = b.to_bytes().unwrap();
        let mut ids = IdSource::default();
        let imp1 = parse(&src, &mut ids).unwrap();
        assert_eq!(imp1.shapes.len(), 1);
        assert_eq!(imp1.shapes[0].name.as_deref(), Some("背景"));
        let exp = [PsdExportLayer { adjustment: None, fill: None, name: imp1.shapes[0].name.as_deref().unwrap(), rgba: &comp, opacity: 255,
            visible: true, blend: BLEND_NORMAL, clipped: false, text: None, groups: &[],
         user_mask: None }];
        let out = layers_to_psd(2, 2, 72.0, &exp, &comp).unwrap();
        let imp2 = parse(&out, &mut ids).unwrap();
        assert_eq!(imp2.shapes[0].name.as_deref(), Some("背景"));
    }

    #[test]
    fn tight_bbox_export_preserves_canvas_position_and_empty_layers() {
        let mut rgba = vec![0u8; 10 * 10 * 4];
        let p = (4 * 10 + 7) * 4;
        rgba[p..p + 4].copy_from_slice(&[255, 0, 0, 255]);
        let empty = vec![0u8; 10 * 10 * 4];
        let exp = [
            PsdExportLayer { adjustment: None, fill: None, name: "点", rgba: &rgba, opacity: 255, visible: true, blend: BLEND_NORMAL, clipped: false, text: None, groups: &[] , user_mask: None },
            PsdExportLayer { adjustment: None, fill: None, name: "空", rgba: &empty, opacity: 255, visible: false, blend: BLEND_NORMAL, clipped: false, text: None, groups: &[] , user_mask: None },
        ];
        let bytes = layers_to_psd(10, 10, 72.0, &exp, &rgba).unwrap();
        let file = PsdFile::from_bytes(&bytes).unwrap();
        assert_eq!((file.layer(0).unwrap().record.rect.left, file.layer(0).unwrap().record.rect.top), (7, 4));
        assert_eq!((file.layer(0).unwrap().record.rect.width(), file.layer(0).unwrap().record.rect.height()), (1, 1));
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.layer_rects_px[0], (7, 4, 1, 1));
        assert_eq!(imp.shapes.len(), 2);
        assert!(!imp.shapes[1].visible);
        let ShapeKind::Bitmap { png, .. } = &imp.shapes[0].kind else { panic!() };
        let img = image::load_from_memory(png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn nested_group_paths_export_and_reimport_as_real_folders() {
        let rgba = vec![[10u8, 20, 30, 255]; 4].concat();
        let ga = GroupTag { id: 10, name: "外层组".into(), visible: true, pass_through: true, blend: 0, opacity: 255, open: true };
        let gb = GroupTag { id: 20, name: "内层组".into(), visible: false, pass_through: true, blend: 0, opacity: 255, open: true };
        let p1 = [ga.clone(), gb.clone()];
        let p2 = [ga.clone()];
        let exp = [
            PsdExportLayer { adjustment: None, fill: None, name: "内层像素", rgba: &rgba, opacity: 128, visible: false, blend: BLEND_NORMAL, clipped: false, text: None, groups: &p1 , user_mask: None },
            PsdExportLayer { adjustment: None, fill: None, name: "外层像素", rgba: &rgba, opacity: 200, visible: true, blend: BLEND_NORMAL, clipped: false, text: None, groups: &p2 , user_mask: None },
            PsdExportLayer { adjustment: None, fill: None, name: "根层像素", rgba: &rgba, opacity: 255, visible: true, blend: BLEND_NORMAL, clipped: false, text: None, groups: &[] , user_mask: None },
        ];
        let bytes = layers_to_psd(2, 2, 72.0, &exp, &rgba).unwrap();
        let file = PsdFile::from_bytes(&bytes).unwrap();
        let tree = file.layer_tree_max_depth(16);
        assert_eq!(tree.iter().filter(|n| n.is_group()).count(), 1);
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.shapes.len(), 3);
        assert_eq!(imp.layer_groups[0].len(), 2);
        assert_eq!(imp.layer_groups[0][1].name, "内层组");
        assert_eq!(imp.layer_groups[1].len(), 1);
        assert!(imp.layer_groups[2].is_empty());
        // Group opacity stays 255 on export, so folded child alpha is not squared.
        assert!((imp.shapes[0].opacity - 128.0 / 255.0).abs() < 1e-4);
    }

    #[test]
    fn tysh_text_layer_exports_and_reimports_with_pixels_intact() {
        let rgba = vec![[200, 40, 60, 255]; 100].concat();
        let text = psd_composite::text::TextExportData {
            text: "导出文字 Test".into(),
            font_size: 24.0,
            color: [200, 40, 60],
            bold: false,
            italic: true,
            align: 0,
            line_spacing: 1.0,
            letter_spacing: 0.0,
            wrap_w: 0.0,
            pos: [5.0, 10.0],
            font_name: "NotoSansSC".into(),
            runs: Vec::new(),
        };
        let exp = [PsdExportLayer { adjustment: None, fill: None, name: "导出文字 Test",
            rgba: &rgba,
            opacity: 255,
            visible: true,
            blend: BLEND_NORMAL,
            clipped: false,
            text: Some(&text),
            groups: &[],
         user_mask: None }];
        let bytes = layers_to_psd(10, 10, 72.0, &exp, &rgba).unwrap();
        let file = PsdFile::from_bytes(&bytes).unwrap();
        assert!(file.layer(0).unwrap().record.block(b"TySh").is_some());
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        let back = imp.layer_texts[0].as_ref().expect("TySh text layer parsed");
        assert_eq!(back.text, "导出文字 Test");
        assert!((back.font_size - 24.0).abs() < 0.01);
        assert_eq!(back.color, [200, 40, 60]);
        let ShapeKind::Bitmap { png, .. } = &imp.shapes[0].kind else { panic!() };
        let img = image::load_from_memory(png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(3, 3).0, [200, 40, 60, 255]);
    }

    #[test]
    fn clipping_flag_roundtrips() {
        let base = vec![[255, 0, 0, 255]; 4].concat();
        let top = vec![[0, 0, 255, 255]; 4].concat();
        let exp = [
            PsdExportLayer { adjustment: None, fill: None, name: "基底",
                rgba: &base,
                opacity: 255,
                visible: true,
                blend: BLEND_NORMAL,
                clipped: false,
                text: None,
                groups: &[],
             user_mask: None },
            PsdExportLayer { adjustment: None, fill: None, name: "剪贴层",
                rgba: &top,
                opacity: 255,
                visible: true,
                blend: BLEND_NORMAL,
                clipped: true,
                text: None,
                groups: &[],
             user_mask: None },
        ];
        let bytes = layers_to_psd(2, 2, 72.0, &exp, &base).unwrap();
        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.shapes.len(), 2);
        assert_eq!(imp.clipped, vec![false, true]);
        assert_eq!(imp.shapes[1].name.as_deref(), Some("剪贴层"));
    }

    #[test]
    fn lfx2_drop_shadow_kept_as_non_destructive_params() {
        use rust_motion_psd::descriptor::{Descriptor, Id, Value, VersionedDescriptor};
        use rust_motion_psd::TaggedBlock;
        let uf = |unit: &[u8; 4], value: f64| Value::UnitFloat { unit: *unit, value };
        let ds = Descriptor::new("DrSh")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("Md  ", Value::Enumerated {
                type_id: Id::new("BlnM"),
                value: Id::new("Nrml"),
            })
            .with("Clr ", Value::Descriptor(
                Descriptor::new("RGBC")
                    .with("Rd  ", Value::Double(0.0))
                    .with("Grn ", Value::Double(0.0))
                    .with("Bl  ", Value::Double(0.0)),
            ))
            .with("Opct", uf(b"#Prc", 100.0))
            .with("uglg", Value::Boolean(false))
            .with("lagl", uf(b"#Ang", 180.0))
            .with("Dstn", uf(b"#Pxl", 4.0))
            .with("blur", uf(b"#Pxl", 0.0))
            .with("Ckmt", uf(b"#Prc", 0.0));
        let root = Descriptor::new("null")
            .with("masterFXSwitch", Value::Boolean(true))
            .with("DrSh", Value::Descriptor(ds));
        let mut lfx2 = 1u32.to_be_bytes().to_vec();
        lfx2.extend_from_slice(&VersionedDescriptor::new(root).to_bytes());

        let mut b = PsdBuilder::new(10, 10);
        let mut spec = LayerSpec::new(
            "阴影层",
            3,
            3,
            2,
            2,
            PixelData::Rgba8([[255u8, 0, 0, 255]; 4].concat()),
        );
        spec.extra_blocks.push(TaggedBlock::new(*b"lfx2", lfx2));
        b.push_layer(spec);
        let bytes = b.to_bytes().unwrap();

        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).expect("parse lfx2 shadow");
        assert_eq!(imp.shapes.len(), 1);
        // Original tight bbox and un-baked red pixels stay intact.
        assert_eq!(imp.layer_rects_px[0], (3, 3, 2, 2));
        assert_eq!(imp.layer_effects[0].drop_shadows.len(), 1);
        let sh = &imp.layer_effects[0].drop_shadows[0];
        assert!((sh.distance - 4.0).abs() < 0.01, "distance={}", sh.distance);

        let ShapeKind::Bitmap { png, .. } = &imp.shapes[0].kind else { panic!() };
        let pm = tiny_skia::Pixmap::decode_png(png).unwrap();
        assert!(pm.pixels()[0].red() > 240, "source pixel stays red (not pre-baked)");

        // Non-destructive render puts shadow at document (7,4) on the 10x10 canvas.
        let mut canvas = vec![0u8; 10 * 10 * 4];
        for y in 0..2 {
            for x in 0..2 {
                let si = (y * 2 + x) * 4;
                let di = ((3 + y) * 10 + (3 + x)) * 4;
                let _ = si;
                let px = pm.pixels()[y * 2 + x];
                canvas[di..di + 4].copy_from_slice(&[px.red(), px.green(), px.blue(), px.alpha()]);
            }
        }
        let styled = psd_composite::effects::render_effects_to_canvas(&canvas, 10, 10, &imp.layer_effects[0]);
        assert_eq!(styled.len(), 10 * 10 * 4);
        let px = &styled[(4 * 10 + 7) * 4..(4 * 10 + 7) * 4 + 4];
        assert!(px[3] > 200 && px[0] < 10, "shadow rendered outside red square: {px:?}");
    }

    #[test]
    fn solid_fill_and_levels_adjustment_blocks_parse() {
        use rust_motion_psd::descriptor::{Descriptor, Value, VersionedDescriptor};
        use rust_motion_psd::TaggedBlock;
        // 1. Solid fill SoCo: layer pixel content should become the fill color, not source pixels.
        let soco = Descriptor::new("SoCo").with("Clr ", Value::Descriptor(
            Descriptor::new("RGBC")
                .with("Rd  ", Value::Double(200.0))
                .with("Grn ", Value::Double(50.0))
                .with("Bl  ", Value::Double(20.0)),
        ));
        let mut soco_bytes = 1u32.to_be_bytes().to_vec();
        soco_bytes.extend_from_slice(&VersionedDescriptor::new(soco).to_bytes());
        let mut b = PsdBuilder::new(8, 8);
        let mut spec = LayerSpec::new("纯色填充", 0, 0, 8, 8, PixelData::Rgba8([[1u8, 2, 3, 255]; 64].concat()));
        spec.extra_blocks.push(TaggedBlock::new(*b"SoCo", soco_bytes));
        b.push_layer(spec);

        // 2. Levels adjustment block: master + record 1 non-identity.
        let mut levl = 2u16.to_be_bytes().to_vec();
        for ch in 0..29u16 {
            let (il, ih, ol, ou, gm): (u16, u16, u16, u16, u16) = if ch == 0 { (10, 240, 5, 250, 80) }
                else if ch == 1 { (20, 200, 0, 255, 100) }
                else { (0, 255, 0, 255, 100) };
            for v in [il, ih, ol, ou, gm] { levl.extend_from_slice(&v.to_be_bytes()); }
        }
        let mut spec2 = LayerSpec::new("色阶", 0, 0, 8, 8, PixelData::Rgba8([[255u8, 0, 0, 255]; 64].concat()));
        spec2.extra_blocks.push(TaggedBlock::new(*b"levl", levl));
        b.push_layer(spec2);
        let bytes = b.to_bytes().unwrap();

        let mut ids = IdSource::default();
        let imp = parse(&bytes, &mut ids).unwrap();
        assert_eq!(imp.shapes.len(), 2);
        let ShapeKind::Bitmap { png, .. } = &imp.shapes[0].kind else { panic!() };
        let pm = tiny_skia::Pixmap::decode_png(png).unwrap();
        let px = pm.pixels()[0];
        assert!(px.red() > 190 && px.green() > 40 && px.blue() < 35, "fill rendered solid color: {:?}", px);
        let adj = imp.layer_adjustments[1].as_ref().expect("levels adjustment");
        match &adj.spec {
            psd_composite::adjustments::AdjustmentSpec::Levels(p) => {
                assert!((p.in_lo - 10.0).abs() < 0.01 && (p.in_hi - 240.0).abs() < 0.01);
                assert!((p.gamma - 0.8).abs() < 0.01);
                assert!(p.channels[0].is_some(), "per-channel R levels preserved");
                assert!(p.channels[1].is_none());
            }
            other => panic!("expected levels, got {other:?}"),
        }
        assert!(adj.mask.iter().all(|&m| m == 255), "no mask on adjustment => full weights");
    }

    #[test]
    fn garbage_is_an_error() {
        let mut ids = IdSource::default();
        assert!(parse(b"nope", &mut ids).is_err());
        assert!(parse(b"8BPS\x00\x01", &mut ids).is_err());
    }
}
