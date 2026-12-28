//! Layer style (Photoshop `lfx2`) rasterisation in pure Rust.
//!
//! Ported/adapted from `psd-tools/composite/effects.py` and the compositor's
//! outer/inner effect ordering:
//! - Drop shadow & outer glow: silhouette spread (multi-level Euclidean disc
//!   dilation), Gaussian blur (`sigma = 0.45 * radius`), bilinear offset and
//!   optional knockout beneath the layer silhouette. Outer glow also supports
//!   the linear-ramp "Precise" technique and `range` gain.
//! - Stroke: signed Euclidean distance field band (`OutF` / `CtrF` / `InsF`)
//!   with antialiased `_distance_band` ramps. The outer half is drawn on the
//!   backdrop and the inner half over the layer, matching `psd-tools`.
//! - Inner shadow, inner glow and solid color overlay: painted over the
//!   layer's interior with their own blend modes and opacities. (Inner shadow
//!   and inner glow are approximations; `psd-tools` itself does not render them.)
//!
//! Everything is baked into a single straight-alpha RGBA bitmap whose bounds
//! are expanded (and then cropped to non-zero alpha) so outer shadows, glows and
//! strokes outside the original layer rectangle survive. Layer opacity is NOT
//! applied here: callers already apply `Layer.opacity` to the whole styled
//! result, which is how Photoshop fades a layer and its styles together.

use crate::paint::{
    render_gradient_rgba_box, render_pattern_rgba, GradientSpec, PatternTile,
};
use crate::{blend_pixel, blend_rgb, blend_onto, NORMAL};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ShadowSpec {
    pub color: [f32; 3], // 0..=1 RGB
    pub mode: usize,
    pub opacity: f32, // 0..=1
    pub distance: f32,
    pub angle: f32, // degrees, direction the light comes from
    pub size: f32,  // blur size in px
    pub spread: f32, // 0..=100 (% of size)
    pub layer_conceals: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GlowSpec {
    pub color: [f32; 3],
    pub mode: usize,
    pub opacity: f32,
    pub size: f32,
    pub spread: f32, // 0..=100
    pub range: f32,  // percent, default 50
    pub precise: bool,
    pub from_center: bool, // inner glow: center source vs edge source
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StrokePosition {
    Outside,
    Center,
    Inside,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum StrokeFill {
    Solid,
    Gradient(GradientSpec),
    Pattern(PatternTile),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StrokeSpec {
    pub color: [f32; 3],
    pub mode: usize,
    pub opacity: f32,
    pub size: f32,
    pub position: StrokePosition,
    pub fill: StrokeFill,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ColorOverlaySpec {
    pub color: [f32; 3],
    pub mode: usize,
    pub opacity: f32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GradientOverlaySpec {
    pub gradient: GradientSpec,
    pub mode: usize,
    pub opacity: f32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PatternOverlaySpec {
    pub pattern: PatternTile,
    pub mode: usize,
    pub opacity: f32,
}

/// Bevel & emboss lighting approximation (`ebbl`); psd-tools has no reference
/// painter for this effect, so parameters are interpreted geometrically.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BevelSpec {
    /// Light angle in degrees (0 = from right, 90 = from above).
    pub angle: f32,
    /// Light altitude in degrees (1..=90).
    pub altitude: f32,
    /// Bevel width in pixels.
    pub size: f32,
    /// Edge softening in pixels.
    pub soften: f32,
    /// Relief strength multiplier (1.0 = 100%).
    pub depth: f32,
    pub highlight_color: [f32; 3],
    pub highlight_mode: usize,
    pub highlight_opacity: f32,
    pub shadow_color: [f32; 3],
    pub shadow_mode: usize,
    pub shadow_opacity: f32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SatinSpec {
    pub color: [f32; 3],
    pub mode: usize,
    pub opacity: f32,
    pub angle: f32,
    pub distance: f32,
    pub size: f32,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LayerEffects {
    pub drop_shadows: Vec<ShadowSpec>,
    pub inner_shadows: Vec<ShadowSpec>,
    pub outer_glows: Vec<GlowSpec>,
    pub inner_glows: Vec<GlowSpec>,
    pub strokes: Vec<StrokeSpec>,
    pub color_overlays: Vec<ColorOverlaySpec>,
    pub gradient_overlays: Vec<GradientOverlaySpec>,
    pub pattern_overlays: Vec<PatternOverlaySpec>,
    pub bevels: Vec<BevelSpec>,
    pub satins: Vec<SatinSpec>,
}

impl LayerEffects {
    pub fn is_empty(&self) -> bool {
        self.drop_shadows.is_empty()
            && self.inner_shadows.is_empty()
            && self.outer_glows.is_empty()
            && self.inner_glows.is_empty()
            && self.strokes.is_empty()
            && self.color_overlays.is_empty()
            && self.gradient_overlays.is_empty()
            && self.pattern_overlays.is_empty()
            && self.bevels.is_empty()
            && self.satins.is_empty()
    }
}

/// Styled layer pixels and their new top-left position on the document canvas.
pub struct StyledBitmap {
    pub left: i32,
    pub top: i32,
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

const MAX_SHADOW_SIZE: f32 = 250.0;

/// How far a shadow is cast: light at `angle` (counter-clockwise from +x,
/// rows pointing down) casts the shadow the opposite way.
pub fn shadow_offset(distance: f32, angle: f32) -> (f32, f32) {
    let t = angle.to_radians();
    (
        (-distance * t.cos()).round_milli(),
        (distance * t.sin()).round_milli(),
    )
}

trait RoundMilli {
    fn round_milli(self) -> f32;
}
impl RoundMilli for f32 {
    fn round_milli(self) -> f32 {
        (self * 1e6).round() / 1e6
    }
}

/// Renders layer effects and crops/offsets the result back onto the original
/// `width` x `height` canvas whose top-left is `(0, 0)`. Useful for non-destructive
/// layer-style composition where `CompositeLayer` expects canvas-sized buffers.
pub fn render_effects_to_canvas(
    base_rgba: &[u8],
    width: usize,
    height: usize,
    fx: &LayerEffects,
) -> Vec<u8> {
    if fx.is_empty() || width == 0 || height == 0 || base_rgba.len() < width * height * 4 {
        return base_rgba.to_vec();
    }
    // Gradient fills are anchored to the layer's render box. When the historical
    // entry point renders the full canvas, that box is the full canvas, so keep
    // the full-box path for gradient overlays / gradient strokes to avoid moving
    // gradient stops when cropping. Solid/shadow/glow effects are translation
    // invariant once shifted with their document-space origin.
    let fixed_box = !fx.gradient_overlays.is_empty()
        || fx.strokes.iter().any(|s| matches!(s.fill, StrokeFill::Gradient(_)));
    let mut tight = None;
    if !fixed_box {
        let (mut x0, mut y0, mut x1, mut y1) = (width, height, 0usize, 0usize);
        for y in 0..height {
            let row = &base_rgba[y * width * 4..(y + 1) * width * 4];
            for x in 0..width {
                if row[x * 4 + 3] != 0 {
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x + 1);
                    y1 = y1.max(y + 1);
                }
            }
        }
        if x1 > x0 && y1 > y0 && (x1 - x0 < width || y1 - y0 < height) {
            tight = Some((x0, y0, x1, y1));
        }
    }
    let (src, left, top, bw, bh) = if let Some((x0, y0, x1, y1)) = tight {
        let (bw, bh) = (x1 - x0, y1 - y0);
        let mut crop = vec![0u8; bw * bh * 4];
        for y in 0..bh {
            let s = ((y0 + y) * width + x0) * 4;
            crop[y * bw * 4..(y + 1) * bw * 4].copy_from_slice(&base_rgba[s..s + bw * 4]);
        }
        (crop, x0 as i32, y0 as i32, bw, bh)
    } else {
        (base_rgba.to_vec(), 0, 0, width, height)
    };
    let styled = render_effects(&src, left, top, bw, bh, fx);
    let mut out = vec![0u8; width * height * 4];
    // Row-slice copy of the styled bitmap into canvas coordinates.
    let dst_x0 = styled.left.max(0).min(width as i32) as usize;
    let dst_x1 = (styled.left + styled.width as i32).max(0).min(width as i32) as usize;
    if dst_x1 > dst_x0 {
        let copy_px = dst_x1 - dst_x0;
        for y in 0..height {
            let sy = y as i32 - styled.top;
            if sy < 0 || sy >= styled.height as i32 {
                continue;
            }
            let sx0 = dst_x0 as i32 - styled.left;
            let si = (sy as usize * styled.width + sx0 as usize) * 4;
            let di = (y * width + dst_x0) * 4;
            out[di..di + copy_px * 4].copy_from_slice(&styled.rgba[si..si + copy_px * 4]);
        }
    }
    out
}

/// Renders enabled effects into a single styled RGBA layer bitmap.
pub fn render_effects(
    base_rgba: &[u8],
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    fx: &LayerEffects,
) -> StyledBitmap {
    let unchanged = || StyledBitmap {
        left,
        top,
        width,
        height,
        rgba: base_rgba.to_vec(),
    };
    if fx.is_empty() || width == 0 || height == 0 || base_rgba.len() < width * height * 4 {
        return unchanged();
    }

    // 1. Margin that comfortably holds every outer effect's reach.
    let mut margin = 2i32;
    for s in &fx.drop_shadows {
        let size = s.size.clamp(0.0, MAX_SHADOW_SIZE);
        let (dx, dy) = shadow_offset(s.distance.max(0.0), s.angle);
        margin = margin.max(dx.abs().ceil() as i32 + size.ceil() as i32 + 4);
        margin = margin.max(dy.abs().ceil() as i32 + size.ceil() as i32 + 4);
    }
    for g in &fx.outer_glows {
        margin = margin.max(g.size.clamp(0.0, MAX_SHADOW_SIZE).ceil() as i32 + 4);
    }
    for st in &fx.strokes {
        let reach = match st.position {
            StrokePosition::Outside => st.size,
            StrokePosition::Center => st.size * 0.5,
            StrokePosition::Inside => 0.0,
        };
        margin = margin.max(reach.max(0.0).ceil() as i32 + 2);
    }
    margin = margin.clamp(2, 512);
    // Guard absurd allocation sizes on malformed descriptors.
    let m = margin as usize;
    if width + 2 * m > 16384 || height + 2 * m > 16384 {
        return unchanged();
    }

    let cw = width + 2 * m;
    let ch = height + 2 * m;
    let ox = left - margin;
    let oy = top - margin;
    let n = cw * ch;

    let mut src = vec![0u8; n * 4];
    for y in 0..height {
        let dst_row = (y + m) * cw + m;
        let src_off = y * width * 4;
        src[dst_row * 4..(dst_row + width) * 4]
            .copy_from_slice(&base_rgba[src_off..src_off + width * 4]);
    }
    let alpha: Vec<f32> = (0..n).map(|i| src[i * 4 + 3] as f32 / 255.0).collect();

    let mut canvas = vec![0u8; n * 4];

    // 2. Beneath everything: drop shadows then solid outer glows (psd-tools order).
    for s in &fx.drop_shadows {
        if s.opacity <= 0.0 {
            continue;
        }
        let mut cov = shadow_coverage(&alpha, cw, ch, s.distance, s.angle, s.size, s.spread);
        for i in 0..n {
            if s.layer_conceals {
                cov[i] *= 1.0 - alpha[i];
            }
            if cov[i] > 1e-4 {
                blend_pixel(
                    &mut canvas[i * 4..i * 4 + 4],
                    s.color[0] * 255.0,
                    s.color[1] * 255.0,
                    s.color[2] * 255.0,
                    (cov[i] * s.opacity).clamp(0.0, 1.0),
                    s.mode,
                );
            }
        }
    }
    for g in &fx.outer_glows {
        if g.opacity <= 0.0 {
            continue;
        }
        let cov = outer_glow_coverage(&alpha, cw, ch, g);
        for i in 0..n {
            // Outer glow knocks out beneath the layer silhouette (psd-tools).
            let a = (cov[i] * (1.0 - alpha[i]) * g.opacity).clamp(0.0, 1.0);
            if a > 1e-4 {
                blend_pixel(
                    &mut canvas[i * 4..i * 4 + 4],
                    g.color[0] * 255.0,
                    g.color[1] * 255.0,
                    g.color[2] * 255.0,
                    a,
                    g.mode,
                );
            }
        }
    }

    // Signed distance for strokes (positive outside, negative inside).
    let strokes: Vec<&StrokeSpec> = fx.strokes.iter().filter(|s| s.size > 0.0 && s.opacity > 0.0).collect();
    let signed_d = if strokes.is_empty() && fx.bevels.iter().all(|b| b.size <= 0.0 || b.highlight_opacity <= 0.0 && b.shadow_opacity <= 0.0) {
        Vec::new()
    } else {
        signed_distance(&alpha, cw, ch)
    };
    for st in &strokes {
        let (lo, hi) = stroke_limits(st);
        let mut cov = Vec::with_capacity(n);
        for i in 0..n {
            cov.push(stroke_split(signed_d[i], lo, hi).0);
        }
        match &st.fill {
            StrokeFill::Solid => {
                paint_colored_mask(&mut canvas, &cov, st.color, st.opacity, st.mode);
            }
            fill => {
                let paint = stroke_paint(fill, cw, ch, width, height, m, st.position, ox, oy);
                paint_textured_mask(&mut canvas, &paint, &cov, st.opacity, st.mode);
            }
        }
    }

    // 3. Inner effects on the layer's own canvas (region stays the layer's alpha).
    // psd-tools `_OVERLAY_DRAWS` order: Color -> Pattern -> Gradient.
    let mut layer_img = src.clone();
    for ov in &fx.color_overlays {
        if ov.opacity <= 0.0 {
            continue;
        }
        for i in 0..n {
            if alpha[i] <= 0.0 {
                continue;
            }
            paint_inner(&mut layer_img[i * 4..i * 4 + 4], ov.color, ov.opacity, ov.mode);
        }
    }
    let ox = left - margin;
    let oy = top - margin;
    for ov in &fx.pattern_overlays {
        if ov.opacity <= 0.0 {
            continue;
        }
        let pat = render_pattern_rgba(cw, ch, &shift_pattern_origin(&ov.pattern, ox, oy));
        for i in 0..n {
            if alpha[i] <= 0.0 || pat[i * 4 + 3] == 0 {
                continue;
            }
            let pa = pat[i * 4 + 3] as f32 / 255.0;
            paint_inner(
                &mut layer_img[i * 4..i * 4 + 4],
                [
                    pat[i * 4] as f32 / 255.0,
                    pat[i * 4 + 1] as f32 / 255.0,
                    pat[i * 4 + 2] as f32 / 255.0,
                ],
                (ov.opacity * pa).clamp(0.0, 1.0),
                ov.mode,
            );
        }
    }
    for ov in &fx.gradient_overlays {
        if ov.opacity <= 0.0 {
            continue;
        }
        let grad = render_gradient_rgba_box(
            cw, ch, &ov.gradient,
            m as f32, m as f32, width as f32, height as f32,
        );
        for i in 0..n {
            if alpha[i] <= 0.0 || grad[i * 4 + 3] == 0 {
                continue;
            }
            let ga = grad[i * 4 + 3] as f32 / 255.0;
            paint_inner(
                &mut layer_img[i * 4..i * 4 + 4],
                [
                    grad[i * 4] as f32 / 255.0,
                    grad[i * 4 + 1] as f32 / 255.0,
                    grad[i * 4 + 2] as f32 / 255.0,
                ],
                (ov.opacity * ga).clamp(0.0, 1.0),
                ov.mode,
            );
        }
    }
    for s in fx.inner_shadows.iter().filter(|s| s.opacity > 0.0) {
        let size = s.size.clamp(0.0, MAX_SHADOW_SIZE);
        let spread_gain = size * s.spread.clamp(0.0, 100.0) / 100.0;
        // Blurred silhouette shifted along the cast direction; inner shadow is
        // where that shifted silhouette does NOT reach, clipped to the shape.
        let mut b = if size > 0.0 {
            gaussian_blur(&alpha, size * 0.45, size, cw, ch)
        } else {
            alpha.clone()
        };
        let (dx, dy) = shadow_offset(s.distance, s.angle);
        if dx != 0.0 || dy != 0.0 {
            b = shift_bilinear(&b, cw, ch, dx, dy);
        }
        let mut cov = vec![0.0f32; n];
        let choke = 1.0 + spread_gain / 25.0;
        for i in 0..n {
            cov[i] = ((1.0 - b[i]).max(0.0) * choke * alpha[i]).clamp(0.0, 1.0);
        }
        for i in 0..n {
            if cov[i] > 1e-4 {
                paint_inner(
                    &mut layer_img[i * 4..i * 4 + 4],
                    s.color,
                    (cov[i] * s.opacity).clamp(0.0, 1.0),
                    s.mode,
                );
            }
        }
    }
    for g in fx.inner_glows.iter().filter(|s| s.opacity > 0.0) {
        let size = g.size.clamp(0.0, MAX_SHADOW_SIZE);
        let gain = 100.0 / g.range.clamp(1.0, 100.0);
        let cov = if size <= 0.0 {
            vec![0.0f32; n]
        } else if g.from_center {
            let b = gaussian_blur(&alpha, size * 0.45, size, cw, ch);
            b.iter().map(|v| (v * gain).min(1.0)).collect()
        } else {
            let outside: Vec<bool> = alpha.iter().map(|&a| a < 0.5).collect();
            let d_edge = edt_to_seeds(&outside, cw, ch);
            let grow = size * g.spread.clamp(0.0, 100.0) / 100.0;
            d_edge
                .iter()
                .map(|&d| {
                    let ramp = (1.0 - (d - grow).max(0.0) / (size - grow + 1.0)).clamp(0.0, 1.0);
                    (ramp * gain).min(1.0)
                })
                .collect()
        };
        for i in 0..n {
            if alpha[i] > 0.0 && cov[i] > 1e-4 {
                paint_inner(
                    &mut layer_img[i * 4..i * 4 + 4],
                    g.color,
                    (cov[i] * g.opacity).clamp(0.0, 1.0),
                    g.mode,
                );
            }
        }
    }
    for b in fx.bevels.iter().filter(|b| b.size > 0.0) {
        let size = b.size.clamp(1.0, 250.0);
        let mut hmap: Vec<f32> = alpha.iter().map(|&a| a).collect();
        let sigma = (size * 0.25).max(0.4);
        hmap = gaussian_blur(&hmap, sigma, size, cw, ch);
        let alt = b.altitude.clamp(5.0, 85.0).to_radians();
        let az = (b.angle - 90.0).to_radians();
        let lx = az.cos() * alt.cos();
        let ly = -az.sin() * alt.cos();
        let lz = alt.sin().max(0.2);
        for y in 1..ch.saturating_sub(1) {
            for x in 1..cw.saturating_sub(1) {
                let i = y * cw + x;
                if alpha[i] <= 0.0 {
                    continue;
                }
                let inside = signed_d_for_bevel(&signed_d, i, -size, 0.0);
                if !inside {
                    continue;
                }
                let gx = hmap[i + 1] - hmap[i - 1];
                let gy = hmap[i + cw] - hmap[i - cw];
                let norm = (gx * gx + gy * gy).sqrt();
                if norm < 1e-5 {
                    continue;
                }
                let strength = (b.depth / 100.0).clamp(0.0, 10.0) * (norm * 4.0).min(1.5);
                let diff = (gx / norm) * lx + (gy / norm) * ly;
                let soften = if b.soften > 0.0 { (b.soften / size).min(0.8) } else { 0.0 };
                let scale_t = (1.0 - soften).max(0.2);
                let lit = (diff * strength * scale_t * (lz + 0.5)).clamp(-1.0, 1.0);
                if lit > 0.0 {
                    paint_inner(
                        &mut layer_img[i * 4..i * 4 + 4],
                        b.highlight_color,
                        (lit * b.highlight_opacity).clamp(0.0, 1.0),
                        b.highlight_mode,
                    );
                } else if lit < 0.0 {
                    paint_inner(
                        &mut layer_img[i * 4..i * 4 + 4],
                        b.shadow_color,
                        ((-lit) * b.shadow_opacity).clamp(0.0, 1.0),
                        b.shadow_mode,
                    );
                }
            }
        }
    }
    for s in fx.satins.iter().filter(|s| s.opacity > 0.0) {
        let size = s.size.clamp(1.0, 250.0);
        let (dx, dy) = shadow_offset(s.distance, s.angle);
        let b = gaussian_blur(&alpha, size * 0.45, size, cw, ch);
        let p1 = shift_bilinear(&b, cw, ch, dx, dy);
        let p2 = shift_bilinear(&b, cw, ch, -dx, -dy);
        for i in 0..n {
            if alpha[i] <= 0.0 {
                continue;
            }
            let contour = (p1[i].min(p2[i]) * 2.0 - p1[i] * p2[i]).clamp(0.0, 1.0);
            paint_inner(
                &mut layer_img[i * 4..i * 4 + 4],
                s.color,
                (contour * s.opacity).clamp(0.0, 1.0),
                s.mode,
            );
        }
    }
    for st in &strokes {
        let (lo, hi) = stroke_limits(st);
        let inner_cov: Vec<f32> = if hi <= 0.0 {
            signed_d.iter().map(|&d| distance_band(d, lo, hi)).collect()
        } else if lo < 0.0 {
            signed_d.iter().map(|&d| stroke_split(d, lo, hi).1).collect()
        } else {
            Vec::new()
        };
        if inner_cov.is_empty() {
            continue;
        }
        match &st.fill {
            StrokeFill::Solid => {
                for i in 0..n {
                    if inner_cov[i] > 1e-4 && alpha[i] > 0.0 {
                        paint_inner(
                            &mut layer_img[i * 4..i * 4 + 4],
                            st.color,
                            (inner_cov[i] * st.opacity).clamp(0.0, 1.0),
                            st.mode,
                        );
                    }
                }
            }
            fill => {
                let paint = stroke_paint(fill, cw, ch, width, height, m, st.position, ox, oy);
                for i in 0..n {
                    let a = (inner_cov[i] * st.opacity * (paint[i * 4 + 3] as f32 / 255.0)).clamp(0.0, 1.0);
                    if a > 1e-4 && alpha[i] > 0.0 {
                        paint_inner(
                            &mut layer_img[i * 4..i * 4 + 4],
                            [
                                paint[i * 4] as f32 / 255.0,
                                paint[i * 4 + 1] as f32 / 255.0,
                                paint[i * 4 + 2] as f32 / 255.0,
                            ],
                            a,
                            st.mode,
                        );
                    }
                }
            }
        }
    }

    // 4. Layer (with its inner effects) composited over outer effects.
    blend_onto(&mut canvas, &layer_img, 1.0, NORMAL);

    // 5. Crop to non-zero alpha so every shadow/glow fringe survives with no waste.
    let (mut x0, mut y0, mut x1, mut y1) = (cw, ch, 0usize, 0usize);
    for y in 0..ch {
        for x in 0..cw {
            if canvas[(y * cw + x) * 4 + 3] > 0 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x0 >= x1 || y0 >= y1 {
        return unchanged();
    }
    let ow = x1 - x0;
    let oh = y1 - y0;
    let mut rgba = vec![0u8; ow * oh * 4];
    for y in 0..oh {
        let src_off = ((y0 + y) * cw + x0) * 4;
        rgba[y * ow * 4..(y + 1) * ow * 4].copy_from_slice(&canvas[src_off..src_off + ow * 4]);
    }
    StyledBitmap {
        left: ox + x0 as i32,
        top: oy + y0 as i32,
        width: ow,
        height: oh,
        rgba,
    }
}

/// Splits a stroke band at the layer boundary into complementary
/// `(outside_share, inside_share)` summing to the band coverage
/// (`effects.py::draw_stroke_effect_split`).
pub fn stroke_split(d: f32, lo: f32, hi: f32) -> (f32, f32) {
    let band = distance_band(d, lo, hi);
    if band <= 0.0 {
        return (0.0, 0.0);
    }
    if hi <= 0.0 {
        return (0.0, band);
    }
    if lo >= 0.0 {
        return (band, 0.0);
    }
    let within = distance_band(d, lo, 0.0);
    let beyond = distance_band(d, 0.0, hi);
    let sum = within + beyond;
    let inner = if sum > 1e-9 { band * (within / sum) } else { 0.0 };
    ((band - inner).max(0.0), inner)
}

fn stroke_limits(st: &StrokeSpec) -> (f32, f32) {
    let size = st.size.min(MAX_SHADOW_SIZE).max(0.0);
    match st.position {
        StrokePosition::Outside => (0.0, size),
        StrokePosition::Center => (-0.5 * size, 0.5 * size),
        StrokePosition::Inside => (-size, 0.0),
    }
}

fn inside_band(d: f32, lo: f32, hi: f32) -> f32 {
    distance_band(d, lo, hi)
}

fn signed_d_for_bevel(signed_d: &[f32], i: usize, lo: f32, hi: f32) -> bool {
    // Avoid indexing panics by checking slice bounds defensively.
    signed_d.get(i).is_some_and(|&d| inside_band(d, lo, hi) > 0.0)
}

/// PatternTile offsets are in document canvas coordinates; map them into the
/// expanded effects buffer whose (0, 0) sits at document coordinate (ox, oy).
fn shift_pattern_origin(tile: &PatternTile, ox: i32, oy: i32) -> PatternTile {
    let mut t = tile.clone();
    t.offset_x -= ox as f32;
    t.offset_y -= oy as f32;
    t
}

fn stroke_paint(
    fill: &StrokeFill,
    cw: usize,
    ch: usize,
    width: usize,
    height: usize,
    m: usize,
    position: StrokePosition,
    ox: i32,
    oy: i32,
) -> Vec<u8> {
    match fill {
        StrokeFill::Solid => Vec::new(),
        StrokeFill::Gradient(g) => {
            // psd-tools draw_stroke_effect_split: ramp spans the stroke's own box,
            // inset strokes take the extra pixel of the viewport.
            let spare = if position == StrokePosition::Inside { 0.0 } else { 1.0 };
            let bl = m as f32 + spare;
            let bt = m as f32 + spare;
            let bw = (width as f32 - 2.0 * spare).max(1.0);
            let bh = (height as f32 - 2.0 * spare).max(1.0);
            render_gradient_rgba_box(cw, ch, g, bl, bt, bw, bh)
        }
        StrokeFill::Pattern(p) => render_pattern_rgba(cw, ch, &shift_pattern_origin(p, ox, oy)),
    }
}

fn paint_textured_mask(dst: &mut [u8], paint: &[u8], cov: &[f32], opacity: f32, mode: usize) {
    for (i, &c) in cov.iter().enumerate() {
        let di = i * 4;
        if di + 4 > dst.len() || di + 4 > paint.len() {
            break;
        }
        let pa = paint[di + 3] as f32 / 255.0;
        let a = (c * opacity * pa).clamp(0.0, 1.0);
        if a > 1e-4 {
            blend_pixel(
                &mut dst[di..di + 4],
                paint[di] as f32,
                paint[di + 1] as f32,
                paint[di + 2] as f32,
                a,
                mode,
            );
        }
    }
}

fn paint_colored_mask(dst: &mut [u8], cov: &[f32], color: [f32; 3], opacity: f32, mode: usize) {
    for (i, &c) in cov.iter().enumerate() {
        let a = (c * opacity).clamp(0.0, 1.0);
        if a > 1e-4 {
            blend_pixel(
                &mut dst[i * 4..i * 4 + 4],
                color[0] * 255.0,
                color[1] * 255.0,
                color[2] * 255.0,
                a,
                mode,
            );
        }
    }
}

/// Paints an inner effect over a layer pixel: blends the color with the layer's
/// own color using `mode` and `t` coverage, without eroding the layer's alpha.
fn paint_inner(px: &mut [u8], color: [f32; 3], t: f32, mode: usize) {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return;
    }
    let cb = [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0];
    let b = blend_rgb(mode, cb, color);
    for c in 0..3 {
        px[c] = ((cb[c] * (1.0 - t) + b[c] * t) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// `psd-tools/composite/effects.py::_distance_band`.
pub fn distance_band(d: f32, lo: f32, hi: f32) -> f32 {
    ((hi - d + 0.5).clamp(0.0, 1.0)) * ((d - lo + 0.5).clamp(0.0, 1.0))
}

/// Drop-shadow coverage (`draw_drop_shadow`): spread dilation, Gaussian blur
/// with `sigma = 0.45 * remaining_size`, and bilinear offset.
pub fn shadow_coverage(
    alpha: &[f32],
    w: usize,
    h: usize,
    distance: f32,
    angle: f32,
    size: f32,
    spread: f32,
) -> Vec<f32> {
    let size = size.clamp(0.0, MAX_SHADOW_SIZE);
    let grow = size * spread.clamp(0.0, 100.0) / 100.0;
    let mut a = alpha.to_vec();
    if grow > 0.0 {
        let lifted: Vec<f32> = a.iter().map(|&v| (v * 128.0).min(1.0)).collect();
        a = spread_alpha(&lifted, grow, w, h);
    }
    let radius = (size - grow).max(0.0);
    let sigma = radius * 0.45;
    if sigma > 1e-3 {
        a = gaussian_blur(&a, sigma, radius, w, h);
    }
    let (dx, dy) = shadow_offset(distance, angle);
    if dx != 0.0 || dy != 0.0 {
        a = shift_bilinear(&a, w, h, dx, dy);
    }
    for v in &mut a {
        *v = v.clamp(0.0, 1.0);
    }
    a
}

pub fn outer_glow_coverage(alpha: &[f32], w: usize, h: usize, g: &GlowSpec) -> Vec<f32> {
    let size = g.size.clamp(0.0, MAX_SHADOW_SIZE);
    let grow = size * g.spread.clamp(0.0, 100.0) / 100.0;
    let gain = 100.0 / g.range.clamp(1.0, 100.0);
    if g.precise {
        let seeds: Vec<bool> = alpha.iter().map(|&a| a > 0.0).collect();
        let dist = edt_to_seeds(&seeds, w, h);
        dist.iter()
            .map(|&d| {
                let ramp = 1.0 - (d - grow).max(0.0) / (size - grow + 1.0);
                (ramp.clamp(0.0, 1.0) * 0.5 * gain).min(1.0)
            })
            .collect()
    } else {
        shadow_coverage(alpha, w, h, 0.0, 0.0, size, g.spread)
            .into_iter()
            .map(|v| (v * gain).min(1.0))
            .collect()
    }
}

/// Signed Euclidean distance to the alpha boundary, negative inside and
/// positive outside (`effects.py::_signed_distance` hard-step base).
pub fn signed_distance(alpha: &[f32], w: usize, h: usize) -> Vec<f32> {
    let inside: Vec<bool> = alpha.iter().map(|&a| a >= 0.5).collect();
    if inside.iter().all(|&v| v) {
        return vec![-1e4; w * h];
    }
    if inside.iter().all(|&v| !v) {
        return vec![1e4; w * h];
    }
    let outside: Vec<bool> = inside.iter().map(|&v| !v).collect();
    let d_out = edt_to_seeds(&inside, w, h);
    let d_in = edt_to_seeds(&outside, w, h);
    (0..w * h)
        .map(|i| {
            let v = d_out[i] - d_in[i];
            v.signum() * (v.abs() - 0.5).max(0.0)
        })
        .collect()
}

/// Grey dilation (`effects.py::_spread`) by a disc of radius `grow`.
pub fn spread_alpha(alpha: &[f32], grow: f32, w: usize, h: usize) -> Vec<f32> {
    if grow <= 0.0 {
        return alpha.to_vec();
    }
    let mut levels: Vec<f32> = alpha.iter().copied().filter(|&v| v > 0.0).collect();
    levels.sort_by(|a, b| a.total_cmp(b));
    levels.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    const MAX_LEVELS: usize = 12;
    if levels.len() > MAX_LEVELS {
        let orig = levels.clone();
        levels = (0..MAX_LEVELS)
            .map(|i| orig[i * (orig.len() - 1) / (MAX_LEVELS - 1)])
            .collect();
        levels.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    }
    let mut grown = vec![0.0f32; w * h];
    let mut below = 0.0f32;
    for level in levels {
        let inside: Vec<bool> = alpha.iter().map(|&a| a >= level).collect();
        let reach: Vec<f32> = if inside.iter().all(|&v| v) {
            vec![1.0; w * h]
        } else {
            let d = edt_to_seeds(&inside, w, h);
            d.iter().map(|&dist| (grow + 1.0 - dist).clamp(0.0, 1.0)).collect()
        };
        let step = level - below;
        for i in 0..w * h {
            grown[i] += step * reach[i];
        }
        below = level;
    }
    (0..w * h).map(|i| alpha[i].max(grown[i])).collect()
}

/// Separable Gaussian blur truncated at `radius` pixels (zero outside canvas).
/// For large radii uses a 3-pass variance-matched box blur (O(1) per pixel).
pub fn gaussian_blur(src: &[f32], sigma: f32, radius: f32, w: usize, h: usize) -> Vec<f32> {
    if sigma <= 1e-3 || radius <= 0.0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    if radius > 24.0 {
        return box_blur_3(src, sigma, w, h);
    }
    let half = radius.ceil() as i32;
    let mut kernel = Vec::with_capacity((half * 2 + 1) as usize);
    let mut sum = 0.0f32;
    for x in -half..=half {
        let v = (-0.5 * (x as f32 / sigma).powi(2)).exp();
        kernel.push(v);
        sum += v;
    }
    for k in &mut kernel {
        *k /= sum;
    }
    let mut tmp = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f32;
            for kx in -half..=half {
                let xx = x as i32 + kx;
                if xx >= 0 && xx < w as i32 {
                    acc += src[y * w + xx as usize] * kernel[(kx + half) as usize];
                }
            }
            tmp[y * w + x] = acc;
        }
    }
    let mut out = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f32;
            for ky in -half..=half {
                let yy = y as i32 + ky;
                if yy >= 0 && yy < h as i32 {
                    acc += tmp[yy as usize * w + x] * kernel[(ky + half) as usize];
                }
            }
            out[y * w + x] = acc;
        }
    }
    out
}

/// Three-pass sliding box blur matching total variance `sigma^2`.
fn box_blur_3(src: &[f32], sigma: f32, w: usize, h: usize) -> Vec<f32> {
    let ideal = ((12.0 * sigma * sigma / 3.0 + 1.0).sqrt()).max(1.0);
    let mut r = ((ideal.floor() as i32) - 1) / 2;
    if r < 0 {
        r = 0;
    }
    // Choose box width w0 = 2r+1 so 3 boxes best approximate sigma^2.
    let mut r_eff = r;
    let var = 3.0 * ((2 * r + 1).pow(2) as f32 - 1.0) / 12.0;
    if var < sigma * sigma {
        r_eff = r + 1;
    }
    let mut cur = src.to_vec();
    let mut horiz = vec![0.0f32; w * h];
    let mut next = vec![0.0f32; w * h];
    for _ in 0..3 {
        box_pass_into(&cur, &mut horiz, &mut next, r_eff, w, h);
        std::mem::swap(&mut cur, &mut next);
    }
    cur
}

/// True O(1) sliding box pass: window pixels outside `[0, w)` / `[0, h)` are zero
/// and the divisor stays `2r+1`, matching the previous direct window sum. Running
/// sums use `f64` to prevent long-row cancellation drift; buffers are reused.
fn box_pass_into(src: &[f32], horiz: &mut [f32], out: &mut [f32], r: i32, w: usize, h: usize) {
    if r <= 0 || w == 0 || h == 0 {
        out[..w * h].copy_from_slice(&src[..w * h]);
        return;
    }
    let r = r as usize;
    let inv_span = 1.0 / (2 * r + 1) as f64;
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let dst = &mut horiz[y * w..(y + 1) * w];
        let mut sum = 0.0f64;
        for v in &row[..r.min(w.saturating_sub(1)) + 1] {
            sum += *v as f64;
        }
        for x in 0..w {
            dst[x] = (sum * inv_span) as f32;
            if x >= r {
                sum -= row[x - r] as f64;
            }
            let add = x + r + 1;
            if add < w {
                sum += row[add] as f64;
            }
        }
    }
    let mut col_sum = vec![0.0f64; w];
    for y in 0..r.min(h.saturating_sub(1)) + 1 {
        for x in 0..w {
            col_sum[x] += horiz[y * w + x] as f64;
        }
    }
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = (col_sum[x] * inv_span) as f32;
        }
        if y >= r {
            let rem = (y - r) * w;
            for x in 0..w {
                col_sum[x] -= horiz[rem + x] as f32 as f64;
            }
        }
        let add = y + r + 1;
        if add < h {
            let add_off = add * w;
            for x in 0..w {
                col_sum[x] += horiz[add_off + x] as f32 as f64;
            }
        }
    }
}

/// Bilinear shift by fractional `(dx, dy)` with constant 0 outside (`ndimage.shift`).
pub fn shift_bilinear(src: &[f32], w: usize, h: usize, dx: f32, dy: f32) -> Vec<f32> {
    let sample = |x: i32, y: i32| -> f32 {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            0.0
        } else {
            src[y as usize * w + x as usize]
        }
    };
    let mut out = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let sx = x as f32 - dx;
            let sy = y as f32 - dy;
            let x0 = sx.floor() as i32;
            let y0 = sy.floor() as i32;
            let fx = sx - x0 as f32;
            let fy = sy - y0 as f32;
            out[y * w + x] = sample(x0, y0) * (1.0 - fx) * (1.0 - fy)
                + sample(x0 + 1, y0) * fx * (1.0 - fy)
                + sample(x0, y0 + 1) * (1.0 - fx) * fy
                + sample(x0 + 1, y0 + 1) * fx * fy;
        }
    }
    out
}

/// Euclidean distance (in pixels) from every pixel to the nearest `seed == true`
/// pixel (0 on seed pixels themselves), via Felzenszwalb-Huttenlocher squared EDT.
pub fn edt_to_seeds(seeds: &[bool], w: usize, h: usize) -> Vec<f32> {
    const BIG: f64 = 1e18;
    let mut grid = vec![BIG; w * h];
    for i in 0..w * h {
        if seeds[i] {
            grid[i] = 0.0;
        }
    }
    for y in 0..h {
        edt_1d(&mut grid[y * w..(y + 1) * w]);
    }
    let mut col = vec![0.0f64; h];
    for x in 0..w {
        for y in 0..h {
            col[y] = grid[y * w + x];
        }
        edt_1d(&mut col);
        for y in 0..h {
            grid[y * w + x] = col[y];
        }
    }
    grid.into_iter().map(|v| v.max(0.0).sqrt() as f32).collect()
}

fn edt_1d(f: &mut [f64]) {
    let n = f.len();
    if n == 0 {
        return;
    }
    let mut v = vec![0usize; n];
    let mut z = vec![0.0f64; n + 1];
    let mut k = 0usize;
    v[0] = 0;
    z[0] = -1e30;
    z[1] = 1e30;
    let sep = |fi: f64, qi: usize, fj: f64, qj: usize| -> f64 {
        ((fi + (qi * qi) as f64) - (fj + (qj * qj) as f64)) / (2.0 * (qi as f64 - qj as f64))
    };
    for q in 1..n {
        let mut s = sep(f[q], q, f[v[k]], v[k]);
        while s <= z[k] && k > 0 {
            k -= 1;
            s = sep(f[q], q, f[v[k]], v[k]);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = 1e30;
    }
    k = 0;
    for q in 0..n {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let dq = q as f64 - v[k] as f64;
        f[q] = dq * dq + f[v[k]];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rect(w: usize, h: usize, color: [u8; 4]) -> Vec<u8> {
        color.into_iter().cycle().take(w * h * 4).collect()
    }

    #[test]
    fn drop_shadow_extends_bounds_and_paints_behind() {
        // 4x4 red square, hard black shadow offset +6 in x (angle 180 -> dx=+6).
        let base = solid_rect(4, 4, [255, 0, 0, 255]);
        let fx = LayerEffects {
            drop_shadows: vec![ShadowSpec {
                color: [0.0, 0.0, 0.0],
                mode: NORMAL,
                opacity: 1.0,
                distance: 6.0,
                angle: 180.0,
                size: 0.0,
                spread: 0.0,
                layer_conceals: true,
            }],
            ..Default::default()
        };
        let out = render_effects(&base, 0, 0, 4, 4, &fx);
        assert!(out.left <= 0 && out.width >= 10, "expanded width={} left={}", out.width, out.left);
        // Pixel inside the shadow-only strip (document x = 6, y = 1).
        let px = (1 - out.top) as usize * out.width + (6 - out.left) as usize;
        assert_eq!(out.rgba[px * 4 + 3], 255);
        assert!(out.rgba[px * 4] < 10, "shadow pixel is black: {:?}", &out.rgba[px * 4..px * 4 + 4]);
        // Original layer pixel stays red and opaque.
        let o = (1 - out.top) as usize * out.width + (1 - out.left) as usize;
        assert_eq!(&out.rgba[o * 4..o * 4 + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn color_overlay_replaces_color_keeps_alpha_and_bounds() {
        let base = solid_rect(5, 5, [200, 10, 10, 128]);
        let fx = LayerEffects {
            color_overlays: vec![ColorOverlaySpec {
                color: [0.0, 0.0, 1.0],
                mode: NORMAL,
                opacity: 1.0,
            }],
            ..Default::default()
        };
        let out = render_effects(&base, 10, 20, 5, 5, &fx);
        assert_eq!((out.left, out.top, out.width, out.height), (10, 20, 5, 5));
        assert_eq!(out.rgba[0], 0);
        assert_eq!(out.rgba[2], 255);
        assert_eq!(out.rgba[3], 128, "alpha preserved under overlay");
    }

    #[test]
    fn gradient_overlay_paints_interior_and_keeps_alpha() {
        let base = solid_rect(8, 8, [100, 100, 100, 255]);
        let mut fx = LayerEffects::default();
        fx.gradient_overlays.push(GradientOverlaySpec {
            gradient: GradientSpec {
                kind: crate::paint::GradientKind::Linear,
                angle: 90.0, scale: 1.0, reverse: false, offset_x: 0.0, offset_y: 0.0,
                stops: vec![(0.0, [1.0, 0.0, 0.0]), (1.0, [0.0, 0.0, 1.0])],
                opacity: vec![(0.0, 1.0)],
            },
            mode: NORMAL,
            opacity: 1.0,
        });
        let out = render_effects(&base, 0, 0, 8, 8, &fx);
        assert_eq!((out.width, out.height), (8, 8), "gradient overlay adds no outer margin");
        assert_eq!(out.rgba[3], 255);
        let top_r = out.rgba[0];
        let bot_r = out.rgba[7 * 8 * 4];
        assert!(bot_r > top_r, "90-degree ramp runs bottom(red)->top(blue): bot_r={bot_r} vs top_r={top_r}");
    }

    #[test]
    fn outset_stroke_draws_ring_outside_and_center_stroke_inside() {
        let base = solid_rect(8, 8, [200, 0, 0, 255]);
        let mut fx = LayerEffects::default();
        fx.strokes.push(StrokeSpec {
            color: [0.0, 0.0, 1.0],
            mode: NORMAL,
            opacity: 1.0,
            size: 2.0,
            position: StrokePosition::Outside,
            fill: StrokeFill::Solid,
        });
        let out = render_effects(&base, 0, 0, 8, 8, &fx);
        assert!(out.left < 0, "outset stroke grows left: {}", out.left);
        // Just outside original left edge (boundary is halfway between x=-1 and x=0, so x=-1 is outer band).
        let p = (4 - out.top) as usize * out.width + (-1 - out.left) as usize;
        assert!(out.rgba[p * 4 + 2] > 200, "outer ring blue: {:?}", &out.rgba[p * 4..p * 4 + 4]);
    }

    #[test]
    fn no_effects_is_zero_copy_shape() {
        let base = solid_rect(4, 4, [1, 2, 3, 255]);
        let out = render_effects(&base, 5, 6, 4, 4, &LayerEffects::default());
        assert_eq!((out.left, out.top, out.width, out.height), (5, 6, 4, 4));
        assert_eq!(out.rgba, base);
    }

    #[test]
    fn sliding_box_blur_matches_direct_window_sum() {
        let (w, h) = (97, 43);
        let src: Vec<f32> = (0..w * h).map(|i| ((i * 37 % 251) as f32) / 255.0).collect();
        let sigma = 18.0;
        let got = gaussian_blur(&src, sigma, 50.0, w, h);
        // Reference: three H+V passes with literal window sums and zero padding.
        let ideal = ((12.0 * sigma * sigma / 3.0 + 1.0).sqrt()).max(1.0);
        let r0 = ((ideal.floor() as i32) - 1) / 2;
        let var = 3.0 * ((2 * r0 + 1).pow(2) as f32 - 1.0) / 12.0;
        let r = if var < sigma * sigma { r0 + 1 } else { r0 };
        let span = (2 * r + 1) as f32;
        let mut cur = src.clone();
        for _ in 0..3 {
            let mut tmp = vec![0.0f32; w * h];
            for y in 0..h { for x in 0..w {
                let mut s = 0.0;
                for dx in -r..=r { if x as i32 + dx >= 0 && (x as i32 + dx) < w as i32 { s += cur[y * w + (x as i32 + dx) as usize]; } }
                tmp[y * w + x] = s / span;
            }}
            let mut next = vec![0.0f32; w * h];
            for y in 0..h { for x in 0..w {
                let mut s = 0.0;
                for dy in -r..=r { if y as i32 + dy >= 0 && (y as i32 + dy) < h as i32 { s += tmp[(y as i32 + dy) as usize * w + x]; } }
                next[y * w + x] = s / span;
            }}
            cur = next;
        }
        let max_err = got.iter().zip(&cur).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_err < 2e-4, "sliding vs direct f32 max error {max_err}");
    }

    #[test]
    fn bounded_effects_match_full_canvas_shadow_and_stroke() {
        let (w, h) = (180, 140);
        let mut base = vec![0u8; w * h * 4];
        for y in 30..65 { for x in 50..85 {
            let i = (y * w + x) * 4;
            base[i..i + 4].copy_from_slice(&[220, 90, 40, 255]);
        }}
        let mut fx = LayerEffects::default();
        fx.drop_shadows.push(ShadowSpec {
            color: [0.1, 0.2, 0.4], mode: NORMAL, opacity: 0.85, distance: 14.0,
            angle: 35.0, size: 38.0, spread: 12.0, layer_conceals: true,
        });
        fx.strokes.push(StrokeSpec {
            color: [0.0, 0.8, 0.3], mode: NORMAL, opacity: 0.9, size: 3.0,
            position: StrokePosition::Outside, fill: StrokeFill::Solid,
        });
        let bounded = render_effects_to_canvas(&base, w, h, &fx);
        let full = render_effects(&base, 0, 0, w, h, &fx);
        let mut reference = vec![0u8; w * h * 4];
        for y in 0..h { for x in 0..w {
            let (sx, sy) = (x as i32 - full.left, y as i32 - full.top);
            if sx >= 0 && sy >= 0 && sx < full.width as i32 && sy < full.height as i32 {
                let si = (sy as usize * full.width + sx as usize) * 4;
                let di = (y * w + x) * 4;
                reference[di..di + 4].copy_from_slice(&full.rgba[si..si + 4]);
            }
        }}
        assert_eq!(bounded.len(), reference.len());
        for (a, b) in bounded.iter().zip(&reference) {
            assert!((*a as i32 - *b as i32).abs() <= 1, "bounded vs full fx byte diff: {a} vs {b}");
        }
    }
}
