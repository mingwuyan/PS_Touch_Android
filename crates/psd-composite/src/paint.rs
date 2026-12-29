//! Solid-color and gradient fill rendering, adapted from MIT-licensed
//! `psd-tools/composite/paint.py` (`draw_solid_color_fill`, `draw_gradient_fill`).

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GradientKind {
    Linear,
    Radial,
    Angle,
    Reflected,
    Diamond,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GradientSpec {
    pub kind: GradientKind,
    pub angle: f32,
    pub scale: f32,
    pub reverse: bool,
    pub offset_x: f32,
    pub offset_y: f32,
    /// `(location 0..=1, RGB 0..=1)`, sorted by location.
    pub stops: Vec<(f32, [f32; 3])>,
    /// `(location 0..=1, opacity 0..=1)`, sorted by location.
    pub opacity: Vec<(f32, f32)>,
}

/// 非破坏动态填充图层参数（纯色 / 多色标渐变），可直接渲染为全画布 RGBA。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FillLayerData {
    Solid { rgb: [f32; 3] },
    Gradient(GradientSpec),
}

impl FillLayerData {
    pub fn render_rgba(&self, w: usize, h: usize) -> Vec<u8> {
        match self {
            FillLayerData::Solid { rgb } => render_solid_rgba(w, h, *rgb),
            FillLayerData::Gradient(spec) => render_gradient_rgba(w, h, spec),
        }
    }

    /// 预设的默认双色调渐变（线性、微透明尾部，方便叠加或直接看效果）
    pub fn default_gradient() -> Self {
        FillLayerData::Gradient(GradientSpec {
            kind: GradientKind::Linear,
            angle: 45.0,
            scale: 1.0,
            reverse: false,
            offset_x: 0.0,
            offset_y: 0.0,
            stops: vec![(0.0, [0.12, 0.55, 0.95]), (1.0, [1.0, 0.45, 0.2])],
            opacity: vec![(0.0, 1.0), (1.0, 1.0)],
        })
    }
}

pub fn render_solid_rgba(w: usize, h: usize, rgb: [f32; 3]) -> Vec<u8> {
    let px = [
        (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        255,
    ];
    let mut out = vec![0u8; w * h * 4];
    for chunk in out.chunks_exact_mut(4) {
        chunk.copy_from_slice(&px);
    }
    out
}

fn sample_ramp(stops: &[(f32, [f32; 3])], z: f32) -> [f32; 3] {
    if stops.is_empty() {
        return [0.0, 0.0, 0.0];
    }
    if z <= stops[0].0 {
        return stops[0].1;
    }
    for w in stops.windows(2) {
        let (p0, c0) = w[0];
        let (p1, c1) = w[1];
        if z <= p1 {
            let t = if (p1 - p0).abs() > 1e-6 { (z - p0) / (p1 - p0) } else { 1.0 };
            return [
                c0[0] + (c1[0] - c0[0]) * t,
                c0[1] + (c1[1] - c0[1]) * t,
                c0[2] + (c1[2] - c0[2]) * t,
            ];
        }
    }
    stops[stops.len() - 1].1
}

fn sample_opacity(stops: &[(f32, f32)], z: f32) -> f32 {
    if stops.is_empty() {
        return 1.0;
    }
    if z <= stops[0].0 {
        return stops[0].1;
    }
    for w in stops.windows(2) {
        let (p0, a0) = w[0];
        let (p1, a1) = w[1];
        if z <= p1 {
            let t = if (p1 - p0).abs() > 1e-6 { (z - p0) / (p1 - p0) } else { 1.0 };
            return a0 + (a1 - a0) * t;
        }
    }
    stops[stops.len() - 1].1
}

pub fn render_gradient_rgba(w: usize, h: usize, spec: &GradientSpec) -> Vec<u8> {
    render_gradient_rgba_box(w, h, spec, 0.0, 0.0, w as f32, h as f32)
}

/// Like [`render_gradient_rgba`], but lays the gradient line across the anchor
/// box `(box_left, box_top, box_w, box_h)` expressed in the output canvas's
/// pixel coordinates (`draw_gradient_fill` anchor semantics).
pub fn render_gradient_rgba_box(
    w: usize,
    h: usize,
    spec: &GradientSpec,
    box_left: f32,
    box_top: f32,
    box_w: f32,
    box_h: f32,
) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    if w == 0 || h == 0 {
        return out;
    }
    let (wf, hf) = (box_w.max(1.0), box_h.max(1.0));
    let a = spec.angle.to_radians();
    let mut dx = a.cos();
    let mut dy = -a.sin();
    let half = 0.5 / (dx.abs() / wf).max(dy.abs() / hf).max(1e-6);
    dx *= half;
    dy *= half;
    let cx = box_left + wf * (0.5 + spec.offset_x);
    let cy = box_top + hf * (0.5 + spec.offset_y);
    let whole = |x: f32, y: f32| ((x + 1e-3).floor(), (y + 1e-3).floor());
    let middle = whole(cx, cy);
    let mut start = whole(cx - dx, cy - dy);
    let mut end = whole(cx + dx, cy + dy);
    let scale = spec.scale.clamp(0.05, 20.0);
    if (scale - 1.0).abs() > 1e-6 {
        let across = (dx * scale + if dx >= 0.0 { 1e-3 } else { -1e-3 }) as i32 as f32;
        let along = (dy * scale + if dy >= 0.0 { 1e-3 } else { -1e-3 }) as i32 as f32;
        start = (middle.0 - across, middle.1 - along);
        end = (middle.0 + across, middle.1 + along);
    }
    let centered = spec.kind != GradientKind::Linear;
    let origin = if centered { middle } else { start };
    if origin == end {
        end = (origin.0 + dx * scale, origin.1 + dy * scale);
    }
    let ldx = end.0 - origin.0;
    let ldy = end.1 - origin.1;
    let unit = 1.0 / (ldx * ldx + ldy * ldy).max(1e-6);
    let mut sorted_stops = spec.stops.clone();
    sorted_stops.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut sorted_op = spec.opacity.clone();
    sorted_op.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    for y in 0..h {
        for x in 0..w {
            let px = x as f32 - origin.0;
            let py = y as f32 - origin.1;
            let along = px * (ldx * unit) + py * (ldy * unit);
            let beside = py * (ldx * unit) - px * (ldy * unit);
            let mut z = match spec.kind {
                GradientKind::Linear => along,
                GradientKind::Radial => (along * along + beside * beside).sqrt(),
                GradientKind::Angle => ((py * ldx - px * ldy).atan2(px * ldx + py * ldy) / (2.0 * std::f32::consts::PI)).rem_euclid(1.0),
                GradientKind::Reflected => along.abs(),
                GradientKind::Diamond => along.abs().max(beside.abs()),
            };
            z = z.clamp(0.0, 1.0);
            if spec.reverse {
                z = 1.0 - z;
            }
            let c = sample_ramp(&sorted_stops, z);
            let op = sample_opacity(&sorted_op, z).clamp(0.0, 1.0);
            let i = (y * w + x) * 4;
            out[i] = (c[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            out[i + 1] = (c[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            out[i + 2] = (c[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            out[i + 3] = (op * 255.0).round() as u8;
        }
    }
    out
}

/// Decoded straight-alpha RGBA8 pattern tile plus placement parameters
/// (`Patt` tile and the `Ptrn` / `PtFl` placement fields).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PatternTile {
    pub width: usize,
    pub height: usize,
    /// `width * height * 4` straight RGBA8 pixels.
    pub rgba: Vec<u8>,
    /// Scale factor (1.0 = 100%).
    pub scale: f32,
    /// Counter-clockwise rotation in degrees around the offset point.
    pub angle: f32,
    /// Tiling anchor offset in canvas pixels (horizontal, vertical).
    pub offset_x: f32,
    pub offset_y: f32,
}

impl PatternTile {
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.rgba.len() >= self.width * self.height * 4
            && self.width <= 4096
            && self.height <= 4096
    }
}

/// Renders a repeating pattern across `w` x `h` with nearest/bilinear sampling.
pub fn render_pattern_rgba(w: usize, h: usize, tile: &PatternTile) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    if w == 0 || h == 0 || !tile.is_valid() {
        return out;
    }
    let tw = tile.width as f32;
    let scale = tile.scale.clamp(1.0 / tw.max(1.0), 32.0).max(0.01);
    let a = tile.angle.rem_euclid(360.0).to_radians();
    let (sin_a, cos_a) = a.sin_cos();
    for y in 0..h {
        for x in 0..w {
            // Offset from the anchor (sampling at pixel centres x + 0.5), rotate
            // counter-clockwise on screen, then unscale.
            let dx = x as f32 + 0.5 - tile.offset_x;
            let dy = y as f32 + 0.5 - tile.offset_y;
            let ux = (dx * cos_a + dy * sin_a) / scale;
            let uy = (-dx * sin_a + dy * cos_a) / scale;
            // Sample with pixel centres at integer + 0.5.
            let fx = ux - 0.5;
            let fy = uy - 0.5;
            let x0 = fx.floor();
            let y0 = fy.floor();
            let tx = (fx - x0) as f32;
            let ty = (fy - y0) as f32;
            let ix0 = (x0 as i64).rem_euclid(tile.width as i64);
            let iy0 = (y0 as i64).rem_euclid(tile.height as i64);
            let ix1 = (ix0 + 1).rem_euclid(tile.width as i64);
            let iy1 = (iy0 + 1).rem_euclid(tile.height as i64);
            let p00 = (iy0 as usize * tile.width + ix0 as usize) * 4;
            let p10 = (iy0 as usize * tile.width + ix1 as usize) * 4;
            let p01 = (iy1 as usize * tile.width + ix0 as usize) * 4;
            let p11 = (iy1 as usize * tile.width + ix1 as usize) * 4;
            let o = (y * w + x) * 4;
            for c in 0..4 {
                let top = tile.rgba[p00 + c] as f32 * (1.0 - tx) + tile.rgba[p10 + c] as f32 * tx;
                let bot = tile.rgba[p01 + c] as f32 * (1.0 - tx) + tile.rgba[p11 + c] as f32 * tx;
                out[o + c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_gradient_endpoints_match_stops() {
        let spec = GradientSpec {
            kind: GradientKind::Linear, angle: 90.0, scale: 1.0, reverse: false,
            offset_x: 0.0, offset_y: 0.0,
            stops: vec![(0.0, [1.0, 0.0, 0.0]), (1.0, [0.0, 0.0, 1.0])],
            opacity: vec![(0.0, 1.0)],
        };
        let buf = render_gradient_rgba(4, 20, &spec);
        let top_r = buf[0];
        let bot_i = 19 * 4 * 4;
        let bot_b = buf[bot_i + 2];
        let _ = top_r;
        assert!(bot_i > 0);
        let top_b = buf[2];
        let bot_r = buf[bot_i];
        assert!(top_b > top_r && bot_r > bot_b, "90-degree gradient runs bottom(red)->top(blue): top_b={top_b}, bot_r={bot_r}");
        assert_eq!(render_solid_rgba(2, 2, [1.0, 0.0, 0.0])[0], 255);
    }

    #[test]
    fn pattern_tiles_and_repeats_with_wrap() {
        // 2x1 tile: red then blue, repeat horizontally.
        let tile = PatternTile {
            width: 2, height: 1, scale: 1.0, angle: 0.0, offset_x: 0.0, offset_y: 0.0,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        let out = render_pattern_rgba(4, 1, &tile);
        assert_eq!(&out[0..4], &[255, 0, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 255, 255]);
        assert_eq!(&out[8..12], &[255, 0, 0, 255]);
        assert_eq!(&out[12..16], &[0, 0, 255, 255]);
    }
}
