//! Pure-Rust PSD mask and clipping composition.
//!
//! Ported from the MIT-licensed `psd-tools/composite/{feather,vector,composite}.py`:
//! - user-mask density and three-pass box feather (`feather.py`)
//! - vector mask Bézier flattening, even-odd scanline fill and shape operations
//!   (`vector.py` / `scanline.py`)
//! - clipping-stack composition: a base and its consecutive clipped layers form
//!   one group whose coverage is cut by the base's alpha (`composite.py`)
//!
//! All buffers are straight-alpha RGBA8 in top-down canvas order.

use rust_motion_psd::path::{PsdKnot, PsdSubpath};

use crate::blend_onto;

/// Photoshop's maximum mask feather property (pixels).
pub const MAX_FEATHER: f64 = 1000.0;

/// Parameters decoded from a PSD `LayerMask` block (`MaskParameters`) plus the
/// mask flags and its outside-rectangle default colour.
#[derive(Clone, Copy, Debug, Default)]
pub struct MaskParams {
    /// User-mask density 0..=255 (None = 255).
    pub density: Option<u8>,
    /// User-mask feather in pixels (None / <= 0 = no blur).
    pub feather: Option<f64>,
    /// `true` if the mask is disabled (ignored by Photoshop).
    pub disabled: bool,
    /// `true` if the mask is inverted before application.
    pub invert: bool,
    /// Grey value outside the stored mask rectangle (0 or 255).
    pub background: u8,
    /// `true` if the user mask channel is itself the rasterised vector mask;
    /// in that case do not blur it a second time.
    pub from_vector_render: bool,
}

impl MaskParams {
    /// Effective feather radius (clamped and sanitised).
    pub fn effective_feather(&self) -> f64 {
        match self.feather {
            Some(f) if f.is_finite() && f > 0.0 => f.min(MAX_FEATHER),
            _ => 0.0,
        }
    }
}

/// Applies density and Photoshop's three-pass box feather to a canvas-sized
/// 8-bit grey mask in place. `background` is the value outside the mask's
/// stored rectangle; subtracting it before blurring makes the plane continuous
/// at the canvas edge.
pub fn apply_mask_params(mask: &mut [u8], w: usize, h: usize, params: &MaskParams) {
    if params.disabled || w == 0 || h == 0 || mask.len() < w * h {
        return;
    }
    // 顺序对齐 psd-tools `_user_mask_coverage`：先羽化模糊，再混入浓度（density）。
    // from_vector_render 表示通道已是矢量路径的硬边渲染，只跳过羽化，不跳过浓度。
    let feather = params.effective_feather();
    if feather > 0.0 && !params.from_vector_render {
        blur_mask_three_box(mask, w, h, params.background as f64, feather);
    }
    let share = params.density.unwrap_or(255) as f64 / 255.0;
    if share < 1.0 {
        // Photoshop 浓度语义：D=50% 时黑色 0 被抬到 128，白色 255 仍为 255。
        let d = params.density.unwrap_or(255) as u32;
        let _ = share;
        for v in mask.iter_mut().take(w * h) {
            *v = ((d * (*v as u32) + (255 - d) * 255 + 127) / 255) as u8;
        }
    }
}

fn blur_mask_three_box(mask: &mut [u8], w: usize, h: usize, bg: f64, feather: f64) {
    let half = pass_half_width(feather);
    let mut rows = vec![0.0f64; w * h];
    for (i, v) in mask.iter().take(w * h).enumerate() {
        rows[i] = *v as f64 - bg;
    }
    // Three horizontal box passes followed by three vertical box passes.
    for _ in 0..3 {
        let mut tmp = vec![0.0f64; w * h];
        for y in 0..h {
            let row = &rows[y * w..(y + 1) * w];
            let cum = prefix_sum(row);
            for x in 0..w {
                let center = x.clamp(0, w - 1) as f64 + 0.5;
                tmp[y * w + x] = (integral(&cum, row, center + half)
                    - integral(&cum, row, center - half))
                    / (2.0 * half);
            }
        }
        rows = tmp;
    }
    for _ in 0..3 {
        let mut tmp = vec![0.0f64; w * h];
        for x in 0..w {
            let mut col = vec![0.0f64; h];
            for y in 0..h {
                col[y] = rows[y * w + x];
            }
            let cum = prefix_sum(&col);
            for y in 0..h {
                let center = y.clamp(0, h - 1) as f64 + 0.5;
                tmp[y * w + x] = (integral(&cum, &col, center + half)
                    - integral(&cum, &col, center - half))
                    / (2.0 * half);
            }
        }
        rows = tmp;
    }
    for (i, v) in mask.iter_mut().take(w * h).enumerate() {
        *v = (rows[i] + bg).round().clamp(0.0, 255.0) as u8;
    }
}

fn prefix_sum(values: &[f64]) -> Vec<f64> {
    let mut cum = Vec::with_capacity(values.len() + 1);
    cum.push(0.0);
    let mut sum = 0.0;
    for &v in values {
        sum += v;
        cum.push(sum);
    }
    cum
}

/// Linear integral of a unit-wide cell sequence from 0 to `position`, with
/// edge pixels extended outside `[0, count]` (Photoshop's canvas feather
/// domain: a mask that touches the canvas continues past its edge).
fn integral(cum: &[f64], values: &[f64], position: f64) -> f64 {
    let count = values.len();
    if count == 0 {
        return 0.0;
    }
    if position < 0.0 {
        return position * values[0];
    }
    if position >= count as f64 {
        return cum[count] + (position - count as f64) * values[count - 1];
    }
    let cell = position.floor() as usize;
    let frac = position - cell as f64;
    cum[cell] + frac * (cum[cell + 1] - cum[cell])
}

/// Half-width of each of the three box passes whose combined variance equals
/// `feather²`, solved by bisection as in `psd-tools/composite/feather.py`.
fn pass_half_width(feather: f64) -> f64 {
    let reach = feather.ceil() as i32;
    let cells: Vec<f64> = (-reach - 1..=reach + 1).map(|v| f64::from(v)).collect();
    let variance = |half: f64| -> f64 {
        let mut num = 0.0;
        let mut den = 0.0;
        for &c in &cells {
            let overlap = ((c + 0.5).min(half) - (c - 0.5).max(-half)).max(0.0);
            num += overlap * c * c;
            den += overlap;
        }
        if den > 0.0 { num / den } else { 0.0 }
    };
    let mut low = 0.5;
    let mut high = (reach.max(1)) as f64;
    if 3.0 * variance(low) >= feather * feather {
        return low;
    }
    for _ in 0..40 {
        let mid = (low + high) * 0.5;
        if 3.0 * variance(mid) < feather * feather {
            low = mid;
        } else {
            high = mid;
        }
    }
    high
}

/// Rasterises a PSD vector mask (`vmsk` / `vsms`) into a canvas-sized 0/255
/// grey coverage map. Knot coordinates in PSD are fractions of the document
/// width/height; closed subpaths within a shape component use the even-odd
/// fill rule, and components combine by their path operation.
pub fn rasterize_vector_mask(
    subpaths: &[PsdSubpath],
    w: usize,
    h: usize,
    invert: bool,
    initial_fill: bool,
) -> Vec<u8> {
    let n = w * h;
    if w == 0 || h == 0 {
        return Vec::new();
    }
    if subpaths.is_empty() {
        let v = if initial_fill { 255 } else { 0 };
        return vec![v ^ if invert { 255 } else { 0 }; n];
    }
    // Group consecutive `operation == -1` (merge) subpaths with the previous
    // component, as psd-tools/composite/vector.py does.
    let mut groups: Vec<Vec<&PsdSubpath>> = Vec::new();
    for sp in subpaths {
        if sp.operation == -1 {
            if let Some(last) = groups.last_mut() {
                last.push(sp);
                continue;
            }
        }
        groups.push(vec![sp]);
    }

    let mut mask = vec![0.0f32; n];
    for (gi, group) in groups.iter().enumerate() {
        let plane = fill_component(group, w, h);
        let mut op = group[0].operation;
        if op == -1 {
            op = 1;
        }
        let first = gi == 0;
        match op {
            0 => {
                // Exclude = union - intersection
                for i in 0..n {
                    mask[i] = mask[i] + plane[i] - 2.0 * mask[i] * plane[i];
                }
            }
            2 => {
                // Subtract
                for i in 0..n {
                    let base = if first { 1.0 } else { mask[i] };
                    mask[i] = (base - plane[i]).max(0.0);
                }
            }
            3 => {
                // Intersect
                for i in 0..n {
                    let base = if first { 1.0 } else { mask[i] };
                    mask[i] = base * plane[i];
                }
            }
            _ => {
                // Combine / Union
                for i in 0..n {
                    mask[i] = mask[i] + plane[i] - mask[i] * plane[i];
                }
            }
        }
    }
    let flip = if invert { 255 } else { 0 };
    mask.into_iter()
        .map(|v| ((v.clamp(0.0, 1.0) * 255.0).round() as u8) ^ flip)
        .collect()
}

/// Even-odd scanline coverage of one merged path component (4 vertical
/// subsamples per pixel for smooth diagonals).
fn fill_component(subpaths: &[&PsdSubpath], w: usize, h: usize) -> Vec<f32> {
    let mut polylines: Vec<Vec<(f64, f64)>> = Vec::new();
    for sp in subpaths {
        if !sp.closed || sp.knots.len() < 2 {
            continue;
        }
        polylines.push(flatten_subpath(sp, w as f64, h as f64));
    }
    let mut out = vec![0.0f32; w * h];
    if polylines.is_empty() {
        return out;
    }
    let samples = 4usize;
    for y in 0..h {
        for s in 0..samples {
            let sy = y as f64 + (s as f64 + 0.5) / samples as f64;
            let mut xs: Vec<f64> = Vec::new();
            for poly in &polylines {
                for win in poly.windows(2) {
                    let (x0, y0) = win[0];
                    let (x1, y1) = win[1];
                    if (y0 <= sy && y1 > sy) || (y1 <= sy && y0 > sy) {
                        let t = (sy - y0) / (y1 - y0);
                        xs.push(x0 + t * (x1 - x0));
                    }
                }
            }
            xs.sort_by(|a, b| a.total_cmp(b));
            for pair in xs.chunks_exact(2) {
                let left = pair[0].max(0.0);
                let right = pair[1].min(w as f64);
                if right <= left {
                    continue;
                }
                let x0 = left.floor() as usize;
                let x1 = (right.ceil() as usize).min(w);
                for x in x0..x1 {
                    let cov = (right.min(x as f64 + 1.0) - left.max(x as f64)).min(1.0);
                    out[y * w + x] += cov as f32 / samples as f32;
                }
            }
        }
    }
    out
}

/// Flattens the cubic Bézier segments of a closed subpath in pixel coordinates.
fn flatten_subpath(sp: &PsdSubpath, w: f64, h: f64) -> Vec<(f64, f64)> {
    let knots = &sp.knots;
    let mut pts: Vec<(f64, f64)> = Vec::with_capacity(knots.len() * 4);
    let scale = |p: (f64, f64)| -> (f64, f64) { (p.0 * w, p.1 * h) };
    for i in 0..knots.len() {
        let a: &PsdKnot = &knots[i];
        let b: &PsdKnot = &knots[(i + 1) % knots.len()];
        let p0 = scale(a.anchor);
        let c0 = scale(a.post);
        let c1 = scale(b.pre);
        let p1 = scale(b.anchor);
        let steps = cubic_steps(p0, c0, c1, p1);
        for k in 0..steps {
            let t = k as f64 / steps as f64;
            let u = 1.0 - t;
            let x = u * u * u * p0.0
                + 3.0 * u * u * t * c0.0
                + 3.0 * u * t * t * c1.0
                + t * t * t * p1.0;
            let y = u * u * u * p0.1
                + 3.0 * u * u * t * c0.1
                + 3.0 * u * t * t * c1.1
                + t * t * t * p1.1;
            pts.push((x, y));
        }
    }
    // Close the contour back to the first anchor (each segment emits its
    // start point, so the closing edge must be added explicitly).
    pts.push(scale(knots[0].anchor));
    pts
}

/// Adaptive step count from the second differences of the Bézier control
/// polygon (flatness 0.25 px, capped at 256 steps), as in `scanline.py`.
fn cubic_steps(p0: (f64, f64), c0: (f64, f64), c1: (f64, f64), p1: (f64, f64)) -> usize {
    let chord = (p1.0 - p0.0, p1.1 - p0.1);
    let span = chord.0.hypot(chord.1);
    if span <= 0.0 {
        return 1;
    }
    let away = |h: (f64, f64)| -> f64 {
        let ox = h.0 - p0.0;
        let oy = h.1 - p0.1;
        (chord.0 * oy - chord.1 * ox).abs() / span
    };
    let along = |h: (f64, f64)| -> f64 {
        let ox = h.0 - p0.0;
        let oy = h.1 - p0.1;
        (chord.0 * ox + chord.1 * oy) / (span * span)
    };
    let straight = 0.75 * away(c0).max(away(c1)) <= 0.25
        && (0.0..=1.0).contains(&along(c0))
        && (0.0..=1.0).contains(&along(c1));
    if straight {
        return 1;
    }
    let d0 = (c0.0 - p0.0, c0.1 - p0.1);
    let d1 = (c1.0 - c0.0, c1.1 - c0.1);
    let d2 = (p1.0 - c1.0, p1.1 - c1.1);
    let m = ((d1.0 - d0.0).hypot(d1.1 - d0.1))
        .max((d2.0 - d1.0).hypot(d2.1 - d1.1));
    let n = ((3.0 * m / (4.0 * 0.25)).sqrt().ceil() as usize).clamp(1, 256);
    n
}

/// Multiplies a canvas-sized RGBA layer's alpha by a 0/255 mask, respecting
/// the optional inversion flag.
pub fn multiply_alpha_by_mask(rgba: &mut [u8], mask: &[u8], invert: bool) {
    let px = rgba.len() / 4;
    for i in 0..px.min(mask.len()) {
        let m = mask[i] ^ if invert { 255 } else { 0 };
        rgba[i * 4 + 3] = ((rgba[i * 4 + 3] as u32 * m as u32) / 255) as u8;
    }
}

/// One layer in a bottom-to-top composite stack.
#[derive(Clone, Copy, Debug)]
pub struct CompositeLayer<'a> {
    /// Straight-alpha RGBA8, full canvas size.
    pub rgba: &'a [u8],
    /// Layer opacity 0..=1 (combined with fill opacity / group opacity).
    pub alpha: f32,
    /// Blend mode index (see `crate::blend_rgb`).
    pub mode: usize,
    pub visible: bool,
    /// PSD `LayerRecord::clipping != 0`: clip to the nearest base below.
    pub clipped: bool,
    /// Temporarily excluded from compositing (e.g. text being edited).
    pub skip: bool,
    /// Non-destructive adjustment layer: when `Some`, this entry post-processes
    /// the accumulated result of layers below instead of painting `rgba`.
    pub adjustment: Option<&'a crate::adjustments::AdjustmentLayerData>,
    /// Nearest enclosing isolated (non-PassThrough) group id. Consecutive layers
    /// sharing the same id are composited into a separate buffer first, then
    /// blended onto the canvas as one unit using `group_mode` / `group_alpha`.
    /// `None` means no isolation (PassThrough group or top-level layer).
    pub isolation: Option<u32>,
    /// Blend mode of the isolated group (app blend index).
    pub group_mode: usize,
    /// Opacity of the isolated group (0..=1).
    pub group_alpha: f32,
}

struct ClipGroup {
    buf: Vec<u8>,
    base_alpha: Vec<u8>,
    base_mode: usize,
    /// True only when at least one visible clipped layer above was composited
    /// into `buf`; plain pixel/fill layers never re-multiply their own alpha.
    has_clipped: bool,
}

fn flush_group(mut g: ClipGroup, acc: &mut [u8]) {
    if !g.has_clipped {
        blend_onto(acc, &g.buf, 1.0, g.base_mode);
        return;
    }
    let px = g.buf.len() / 4;
    for i in 0..px {
        g.buf[i * 4 + 3] = ((g.buf[i * 4 + 3] as u32 * g.base_alpha[i] as u32) / 255) as u8;
    }
    blend_onto(acc, &g.buf, 1.0, g.base_mode);
}

/// Composites a bottom-to-top layer stack with Photoshop clipping groups.
///
/// A run of consecutive `clipped` layers plus its nearest non-clipped base is
/// composited into one isolated group and then cut by the base's alpha before
/// being blended onto the canvas with the base's blend mode. Hiding (or
/// skipping) the base hides the whole clipping group. Non-PassThrough layer
/// groups (`isolation = Some(id)`) are composited in their own transparent
/// buffer first, then blended onto the canvas as a single unit.
pub fn composite_stack(layers: &[CompositeLayer<'_>], w: usize, h: usize) -> Vec<u8> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().min(4))
        .unwrap_or(1);
    composite_stack_with_workers(layers, w, h, workers)
}

/// Row-band parallel entry used by `composite_stack`. Every worker composites the
/// complete bottom-to-top stack into a disjoint vertical slice of `acc`; pointwise
/// blend, clip and isolated-group rules have no cross-row dependency, so the output
/// is byte-identical to sequential compositing. Adjustments carry a canvas-sized
/// mask slice, so stacks containing adjustments stay on the sequential path.
pub fn composite_stack_with_workers(
    layers: &[CompositeLayer<'_>],
    w: usize,
    h: usize,
    workers: usize,
) -> Vec<u8> {
    let mut acc = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    if w == 0 || h == 0 {
        return acc;
    }
    let can_parallel = workers > 1
        && w.saturating_mul(h) >= 900_000
        && h >= 16
        && !layers.iter().any(|l| l.adjustment.is_some());
    if !can_parallel {
        composite_stack_seq(layers, &mut acc, w, h);
        return acc;
    }
    let nw = workers.min(h).max(1);
    let rows_per_band = h.div_ceil(nw);
    std::thread::scope(|scope| {
        for (band_idx, band_acc) in acc.chunks_mut(rows_per_band * w * 4).enumerate() {
            scope.spawn(move || {
                let y0 = band_idx * rows_per_band;
                let bh = band_acc.len() / (w * 4);
                let y1 = y0 + bh;
                let sub: Vec<CompositeLayer<'_>> = layers
                    .iter()
                    .map(|l| CompositeLayer {
                        rgba: if l.rgba.len() >= y1 * w * 4 {
                            &l.rgba[y0 * w * 4..y1 * w * 4]
                        } else {
                            l.rgba
                        },
                        alpha: l.alpha,
                        mode: l.mode,
                        visible: l.visible,
                        clipped: l.clipped,
                        skip: l.skip,
                        adjustment: l.adjustment,
                        isolation: l.isolation,
                        group_mode: l.group_mode,
                        group_alpha: l.group_alpha,
                    })
                    .collect();
                composite_stack_seq(&sub, band_acc, w, bh);
            });
        }
    });
    acc
}

/// Lightweight per-layer compositing metadata for lazy band rendering. The pixel
/// buffer is produced on demand for a single horizontal band and dropped before
/// the next layer is rendered, avoiding N full-canvas RGBA buffers in RAM.
#[derive(Clone, Copy, Debug)]
pub struct LayerBandMeta {
    /// 图层非透明内容在画布坐标系中的垂直投影区间 [y0, y1)；全画布层传 (0, doc_h)。
    /// 行带与该区间不相交时，该层在此行带内像素全透明，可安全跳过渲染与混合。
    pub y_span: (usize, usize),
    pub alpha: f32,
    pub mode: usize,
    pub visible: bool,
    pub clipped: bool,
    pub skip: bool,
    pub isolation: Option<u32>,
    pub group_mode: usize,
    pub group_alpha: f32,
}

/// Streams layers through horizontal bands. `render_band(index, y0, y1)` must
/// return a `w * (y1 - y0) * 4` straight-RGBA buffer covering document rows
/// `[y0, y1)`. Adjustment layers are intentionally not part of this entry point
/// (callers with adjustments use `composite_stack`). Output is byte-identical to
/// `composite_stack` for the same pixels and metadata.
pub fn composite_stack_lazy<F>(
    metas: &[LayerBandMeta],
    w: usize,
    h: usize,
    workers: usize,
    render_band: F,
) -> Vec<u8>
where
    F: Fn(usize, usize, usize) -> Vec<u8> + Sync,
{
    let mut acc = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    if w == 0 || h == 0 || metas.is_empty() {
        return acc;
    }
    let nw = if workers > 1 && h >= 16 { workers.min(h).max(1) } else { 1 };
    let rows_per_band = h.div_ceil(nw);
    std::thread::scope(|scope| {
        for (band_idx, band_acc) in acc.chunks_mut(rows_per_band * w * 4).enumerate() {
            let render_band = &render_band;
            scope.spawn(move || {
                let y0 = band_idx * rows_per_band;
                let bh = band_acc.len() / (w * 4);
                composite_seq_lazy(metas, band_acc, w, y0, bh, render_band);
            });
        }
    });
    acc
}

fn composite_seq_lazy<F>(
    metas: &[LayerBandMeta],
    acc: &mut [u8],
    w: usize,
    y0: usize,
    bh: usize,
    render_band: &F,
) where
    F: Fn(usize, usize, usize) -> Vec<u8> + Sync,
{
    let mut start = 0usize;
    while start < metas.len() {
        if let Some(gid) = metas[start].isolation {
            let mut end = start + 1;
            while end < metas.len() && metas[end].isolation == Some(gid) { end += 1; }
            let mut buf = vec![0u8; w * bh * 4];
            composite_range_lazy(&metas[start..end], start, &mut buf, w, y0, bh, render_band);
            blend_onto(acc, &buf, metas[start].group_alpha, metas[start].group_mode);
            start = end;
        } else {
            let mut end = start + 1;
            while end < metas.len() && metas[end].isolation.is_none() { end += 1; }
            composite_range_lazy(&metas[start..end], start, acc, w, y0, bh, render_band);
            start = end;
        }
    }
}

fn composite_range_lazy<F>(
    layers: &[LayerBandMeta],
    index_offset: usize,
    acc: &mut [u8],
    w: usize,
    y0: usize,
    bh: usize,
    render_band: &F,
) where
    F: Fn(usize, usize, usize) -> Vec<u8> + Sync,
{
    let n = w * bh;
    let y1 = y0 + bh;
    if !layers.iter().any(|l| l.clipped) {
        for (li, l) in layers.iter().enumerate() {
            if l.visible && !l.skip && l.alpha > 0.0 {
                if l.y_span.1 <= l.y_span.0 || l.y_span.1 <= y0 || l.y_span.0 >= y1 { continue; }
                let px = render_band(index_offset + li, y0, y1);
                if px.len() >= n * 4 { blend_onto(acc, &px[..n * 4], l.alpha, l.mode); }
            }
        }
        return;
    }

    enum State { None, Active(ClipGroup), Suppressed }
    let mut state = State::None;
    for (li, l) in layers.iter().enumerate() {
        let gi = index_offset + li;
        if l.clipped {
            match &mut state {
                State::Active(g) => {
                    if l.y_span.1 <= l.y_span.0 || l.y_span.1 <= y0 || l.y_span.0 >= y1 {
                        // 与原分支语义逐字节等价：原代码即使像素全透明，只要可见剪贴层进入混合分支也会置 has_clipped=true，
                        // 从而影响 flush_group 是否乘 base_alpha；此处保留标志更新，仅省掉分配/渲染/blend。
                        if l.visible && !l.skip && l.alpha > 0.0 { g.has_clipped = true; }
                        continue;
                    }
                    if l.visible && !l.skip && l.alpha > 0.0 {
                        let px = render_band(gi, y0, y1);
                        if px.len() >= n * 4 {
                            blend_onto(&mut g.buf, &px[..n * 4], l.alpha, l.mode);
                            g.has_clipped = true;
                        }
                    }
                }
                State::Suppressed => {}
                State::None => {
                    if l.y_span.1 <= l.y_span.0 || l.y_span.1 <= y0 || l.y_span.0 >= y1 { continue; }
                    if l.visible && !l.skip && l.alpha > 0.0 {
                        let px = render_band(gi, y0, y1);
                        if px.len() >= n * 4 { blend_onto(acc, &px[..n * 4], l.alpha, l.mode); }
                    }
                }
            }
            continue;
        }
        if let State::Active(g) = std::mem::replace(&mut state, State::None) {
            flush_group(g, acc);
        }
        if !l.visible || l.skip || l.alpha <= 0.0 || l.y_span.1 <= l.y_span.0 || l.y_span.1 <= y0 || l.y_span.0 >= y1 {
            // 不可见或与该行带不相交的基底：对画布贡献为零，后续剪贴层剪到空 alpha 同样零贡献，统一归入 Suppressed。
            state = State::Suppressed;
            continue;
        }
        let px = render_band(gi, y0, y1);
        if px.len() < n * 4 {
            state = State::Suppressed;
            continue;
        }
        let px = &px[..n * 4];
        let mut buf = vec![0u8; n * 4];
        blend_onto(&mut buf, px, l.alpha, crate::NORMAL);
        let mut base_alpha = vec![0u8; n];
        let a_scale = l.alpha.clamp(0.0, 1.0);
        for i in 0..n {
            base_alpha[i] = ((px[i * 4 + 3] as f32 * a_scale) + 0.5).clamp(0.0, 255.0) as u8;
        }
        state = State::Active(ClipGroup { buf, base_alpha, base_mode: l.mode, has_clipped: false });
    }
    if let State::Active(g) = state { flush_group(g, acc); }
}

fn composite_stack_seq(layers: &[CompositeLayer<'_>], acc: &mut [u8], w: usize, h: usize) {
    let mut start = 0usize;
    while start < layers.len() {
        if let Some(gid) = layers[start].isolation {
            let mut end = start + 1;
            while end < layers.len() && layers[end].isolation == Some(gid) {
                end += 1;
            }
            let mut buf = vec![0u8; w * h * 4];
            composite_range(&layers[start..end], &mut buf, w, h);
            blend_onto(
                acc,
                &buf,
                layers[start].group_alpha,
                layers[start].group_mode,
            );
            start = end;
        } else {
            let mut end = start + 1;
            while end < layers.len() && layers[end].isolation.is_none() {
                end += 1;
            }
            composite_range(&layers[start..end], acc, w, h);
            start = end;
        }
    }
}

fn composite_range(layers: &[CompositeLayer<'_>], acc: &mut [u8], w: usize, h: usize) {
    let n = w * h;
    // Fast path for the overwhelmingly common case: no clipping layers in this
    // pass-through segment. Avoids allocating a full-canvas temporary layer buffer
    // and base_alpha plane for every ordinary base layer.
    if !layers.iter().any(|l| l.clipped) {
        for l in layers {
            if let Some(adj) = l.adjustment {
                if l.visible && !l.skip && l.alpha > 0.0 {
                    let mut adj_buf = acc.to_vec();
                    crate::adjustments::apply_adjustment_rgba(&mut adj_buf, &adj.spec);
                    crate::adjustments::blend_adjusted_onto(acc, &adj_buf, l.mode, l.alpha, &adj.mask);
                }
                continue;
            }
            if l.visible && !l.skip && l.alpha > 0.0 && l.rgba.len() >= n * 4 {
                blend_onto(acc, l.rgba, l.alpha, l.mode);
            }
        }
        return;
    }
    let n = w * h;
    // None = no base seen yet, Active = clipping group open, Suppressed = last
    // base was hidden, so clipped layers above it must be skipped too.
    enum State {
        None,
        Active(ClipGroup),
        Suppressed,
    }
    let mut state = State::None;

    for l in layers {
        if let Some(adj) = l.adjustment {
            if l.visible && !l.skip && l.alpha > 0.0 {
                if l.clipped {
                    if let State::Active(g) = &mut state {
                        let mut adj_buf = g.buf.clone();
                        crate::adjustments::apply_adjustment_rgba(&mut adj_buf, &adj.spec);
                        crate::adjustments::blend_adjusted_onto(&mut g.buf, &adj_buf, l.mode, l.alpha, &adj.mask);
                    } else {
                        let mut adj_buf = acc.to_vec();
                        crate::adjustments::apply_adjustment_rgba(&mut adj_buf, &adj.spec);
                        crate::adjustments::blend_adjusted_onto(acc, &adj_buf, l.mode, l.alpha, &adj.mask);
                    }
                } else {
                    if let State::Active(g) = std::mem::replace(&mut state, State::None) {
                        flush_group(g, acc);
                    }
                    let mut adj_buf = acc.to_vec();
                    crate::adjustments::apply_adjustment_rgba(&mut adj_buf, &adj.spec);
                    crate::adjustments::blend_adjusted_onto(acc, &adj_buf, l.mode, l.alpha, &adj.mask);
                    state = State::None;
                }
            }
            continue;
        }
        if l.rgba.len() < n * 4 {
            continue;
        }
        if l.clipped {
            match &mut state {
                State::Active(g) => {
                    if l.visible && !l.skip {
                        blend_onto(&mut g.buf, l.rgba, l.alpha, l.mode);
                        g.has_clipped = true;
                    }
                }
                State::Suppressed => {}
                State::None => {
                    // No base below: cannot clip, draw normally.
                    if l.visible && !l.skip {
                        blend_onto(acc, l.rgba, l.alpha, l.mode);
                    }
                }
            }
            continue;
        }
        if let State::Active(g) = std::mem::replace(&mut state, State::None) {
            flush_group(g, acc);
        }
        if !l.visible || l.skip || l.alpha <= 0.0 {
            state = State::Suppressed;
            continue;
        }
        let mut buf = vec![0u8; n * 4];
        blend_onto(&mut buf, l.rgba, l.alpha, crate::NORMAL);
        let mut base_alpha = vec![0u8; n];
        let a_scale = l.alpha.clamp(0.0, 1.0);
        for i in 0..n {
            base_alpha[i] = ((l.rgba[i * 4 + 3] as f32 * a_scale) + 0.5)
                .clamp(0.0, 255.0) as u8;
        }
        state = State::Active(ClipGroup {
            buf,
            base_alpha,
            base_mode: l.mode,
            has_clipped: false,
        });
    }
    if let State::Active(g) = state {
        flush_group(g, acc);
    }
}

/// 从图层 RGBA 提取灰度生成图层蒙版的取样方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskSourceChannel {
    Luma,
    Red,
    Green,
    Blue,
    Alpha,
}

/// 非破坏图层蒙版（挂在宿主 Layer 上，不是独立图层）。
/// 像素仅存紧包围盒矩形 (x, y, w, h)，矩形外视为 default_color；w==0 或 h==0 表示纯底色空平面。
/// data 用 Arc 共享，撤销快照与复制图层零拷贝，首次写入由 Arc::make_mut 完成 COW。
#[derive(Clone)]
pub struct LayerMaskData {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub default_color: u8,
    pub data: std::sync::Arc<Vec<u8>>,
    pub enabled: bool,
    pub linked: bool,
    pub density: u8,
    pub feather: f64,
    pub rev: u64,
}

impl std::fmt::Debug for LayerMaskData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerMaskData")
            .field("rect", &(self.x, self.y, self.w, self.h))
            .field("default_color", &self.default_color)
            .field("enabled", &self.enabled)
            .field("linked", &self.linked)
            .field("density", &self.density)
            .field("feather", &self.feather)
            .field("len", &self.data.len())
            .finish()
    }
}

impl PartialEq for LayerMaskData {
    fn eq(&self, other: &Self) -> bool {
        self.x == other.x && self.y == other.y && self.w == other.w && self.h == other.h
            && self.default_color == other.default_color && self.enabled == other.enabled
            && self.linked == other.linked && self.density == other.density
            && self.feather.to_bits() == other.feather.to_bits()
            && (std::sync::Arc::ptr_eq(&self.data, &other.data) || self.data == other.data)
    }
}
impl Eq for LayerMaskData {}

impl LayerMaskData {
    /// 全画布灰度缓冲构造（0..255），default_color 为矩形外填充值。
    pub fn from_canvas_gray(gray: Vec<u8>, doc_w: usize, doc_h: usize, default_color: u8) -> Self {
        let n = doc_w.saturating_mul(doc_h);
        let mut data = gray;
        if data.len() != n {
            data.resize(n, default_color);
        }
        Self {
            x: 0, y: 0, w: doc_w as u32, h: doc_h as u32,
            default_color, data: std::sync::Arc::new(data),
            enabled: true, linked: true, density: 255, feather: 0.0, rev: 1,
        }
    }

    /// 纯色空平面（w=h=0，不分配画布像素内存）。
    pub fn solid(default_color: u8) -> Self {
        Self {
            x: 0, y: 0, w: 0, h: 0,
            default_color, data: std::sync::Arc::new(Vec::new()),
            enabled: true, linked: true, density: 255, feather: 0.0, rev: 1,
        }
    }

    #[inline]
    pub fn is_empty_plane(&self) -> bool {
        self.w == 0 || self.h == 0 || self.data.len() < (self.w as usize).saturating_mul(self.h as usize)
    }

    #[inline]
    pub fn sample_raw(&self, x: i32, y: i32) -> u8 {
        if self.is_empty_plane() {
            return self.default_color;
        }
        let lx = x as i64 - self.x as i64;
        let ly = y as i64 - self.y as i64;
        if lx < 0 || ly < 0 || lx >= self.w as i64 || ly >= self.h as i64 {
            return self.default_color;
        }
        let idx = ly as usize * self.w as usize + lx as usize;
        self.data.get(idx).copied().unwrap_or(self.default_color)
    }

    #[inline]
    pub fn density_weight(v: u8, density: u8) -> u8 {
        if density >= 255 { return v; }
        ((density as u32 * v as u32 + (255 - density as u32) * 255 + 127) / 255) as u8
    }

    pub fn bump_rev(&mut self) {
        self.rev = self.rev.wrapping_add(1).max(1);
    }

    pub fn translate(&mut self, dx: i32, dy: i32) {
        self.x = self.x.saturating_add(dx);
        self.y = self.y.saturating_add(dy);
        self.bump_rev();
    }

    pub fn invert(&mut self) {
        let d = std::sync::Arc::make_mut(&mut self.data);
        for v in d.iter_mut() { *v = 255 - *v; }
        self.default_color = 255 - self.default_color;
        self.bump_rev();
    }

    /// 确保平面矩形包含半开区间 [rx0, rx1) × [ry0, ry1)，新扩区域填 default_color。
    fn ensure_rect(&mut self, rx0: i32, ry0: i32, rx1: i32, ry1: i32) {
        if rx1 <= rx0 || ry1 <= ry0 { return; }
        let need_expand = self.is_empty_plane()
            || rx0 < self.x || ry0 < self.y
            || (self.x as i64 + self.w as i64) < rx1 as i64
            || (self.y as i64 + self.h as i64) < ry1 as i64;
        if !need_expand { return; }
        let (nx0, ny0) = if self.is_empty_plane() { (rx0, ry0) } else { (self.x.min(rx0), self.y.min(ry0)) };
        let (nx1, ny1) = if self.is_empty_plane() {
            (rx1, ry1)
        } else {
            ((self.x as i64 + self.w as i64).max(rx1 as i64) as i32, (self.y as i64 + self.h as i64).max(ry1 as i64) as i32)
        };
        let nw = (nx1 as i64 - nx0 as i64).max(1) as u32;
        let nh = (ny1 as i64 - ny0 as i64).max(1) as u32;
        let mut buf = vec![self.default_color; nw as usize * nh as usize];
        if !self.is_empty_plane() {
            let old = &self.data[..self.w as usize * self.h as usize];
            for oy in 0..self.h as usize {
                let ny = self.y + oy as i32 - ny0;
                if ny < 0 || ny >= nh as i32 { continue; }
                let ox0 = self.x.max(nx0);
                let ox1 = ((self.x as i64 + self.w as i64).min(nx0 as i64 + nw as i64)) as i32;
                if ox1 <= ox0 { continue; }
                let sx = (ox0 - self.x) as usize;
                let dx = (ox0 - nx0) as usize;
                let len = (ox1 - ox0) as usize;
                let s = oy * self.w as usize + sx;
                let d = ny as usize * nw as usize + dx;
                if d + len <= buf.len() && s + len <= old.len() {
                    buf[d..d + len].copy_from_slice(&old[s..s + len]);
                }
            }
        }
        self.x = nx0;
        self.y = ny0;
        self.w = nw;
        self.h = nh;
        self.data = std::sync::Arc::new(buf);
    }

    /// 一组圆头软边 dab（文档像素坐标 cx, cy 与半径 r）按目标灰度插值写入。
    /// opacity 为整笔不透明度（画笔颜色 alpha），flow 为笔刷流量；sel 非空时受选区灰度约束。
    pub fn paint_dabs(
        &mut self,
        dabs: &[(f32, f32, f32)],
        target: u8,
        opacity: f32,
        flow: f32,
        sel: Option<&[u8]>,
        doc_w: usize,
        doc_h: usize,
    ) {
        if dabs.is_empty() { return; }
        let mut bx0 = i32::MAX;
        let mut by0 = i32::MAX;
        let mut bx1 = i32::MIN;
        let mut by1 = i32::MIN;
        for &(cx, cy, r) in dabs {
            let rr = r.max(0.5) as f64;
            bx0 = bx0.min((cx as f64 - rr).floor() as i32 - 2);
            by0 = by0.min((cy as f64 - rr).floor() as i32 - 2);
            bx1 = bx1.max((cx as f64 + rr).ceil() as i32 + 2);
            by1 = by1.max((cy as f64 + rr).ceil() as i32 + 2);
        }
        if sel.is_some() {
            bx0 = bx0.max(0); by0 = by0.max(0);
            bx1 = bx1.min(doc_w as i32); by1 = by1.min(doc_h as i32);
        }
        if bx1 <= bx0 || by1 <= by0 { return; }
        self.ensure_rect(bx0, by0, bx1, by1);
        let gain_base = (opacity.clamp(0.0, 1.0) * flow.clamp(0.0, 1.0)).max(0.01);
        let px0 = self.x;
        let py0 = self.y;
        let pw = self.w as usize;
        let ph = self.h as usize;
        let data = std::sync::Arc::make_mut(&mut self.data);
        if data.len() != pw * ph { data.resize(pw * ph, self.default_color); }
        for &(cx, cy, r) in dabs {
            let rad = r.max(0.4);
            let x0 = ((cx - rad - 1.0).floor() as i32).max(bx0);
            let x1 = ((cx + rad + 1.0).ceil() as i32).min(bx1 - 1);
            let y0 = ((cy - rad - 1.0).floor() as i32).max(by0);
            let y1 = ((cy + rad + 1.0).ceil() as i32).min(by1 - 1);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let lx = x - px0;
                    let ly = y - py0;
                    if lx < 0 || ly < 0 || lx >= pw as i32 || ly >= ph as i32 { continue; }
                    let dx = x as f32 + 0.5 - cx;
                    let dy = y as f32 + 0.5 - cy;
                    let cov = (rad - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
                    if cov <= 0.0 { continue; }
                    let mut a = (cov * gain_base).min(1.0);
                    if let Some(s) = sel {
                        if x >= 0 && y >= 0 && (x as usize) < doc_w && (y as usize) < doc_h {
                            a *= s[y as usize * doc_w + x as usize] as f32 / 255.0;
                        } else {
                            a = 0.0;
                        }
                    }
                    if a <= 0.0 { continue; }
                    let i = ly as usize * pw + lx as usize;
                    let old = data[i] as f32;
                    data[i] = (old * (1.0 - a) + target as f32 * a).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        self.bump_rev();
    }

    /// 计算整幅画布的有效蒙版权重（0..255，已含启用开关、羽化、浓度）。
    pub fn effective_canvas(&self, doc_w: usize, doc_h: usize) -> Vec<u8> {
        let n = doc_w.saturating_mul(doc_h);
        if !self.enabled || self.density == 0 { return vec![255u8; n]; }
        let mut full = vec![self.default_color; n];
        if !self.is_empty_plane() {
            let pw = self.w as usize;
            let ph = self.h as usize;
            let sx_start = if self.x < 0 { (-self.x) as usize } else { 0 };
            let dx_start = self.x.max(0) as usize;
            if dx_start < doc_w {
                let copy_w = (pw - sx_start).min(doc_w - dx_start);
                let y_start = self.y.max(0).min(doc_h as i32) as usize;
                let y_end = (self.y as i64 + ph as i64).max(0).min(doc_h as i64) as usize;
                for dy in y_start..y_end {
                    let src_row = (dy as i64 - self.y as i64) as usize;
                    if src_row >= ph { continue; }
                    let s = src_row * pw + sx_start;
                    let d = dy * doc_w + dx_start;
                    if s + copy_w <= self.data.len() {
                        full[d..d + copy_w].copy_from_slice(&self.data[s..s + copy_w]);
                    }
                }
            }
        }
        apply_mask_params(&mut full, doc_w, doc_h, &MaskParams {
            density: Some(self.density),
            feather: Some(self.feather),
            disabled: false,
            invert: false,
            background: self.default_color,
            from_vector_render: false,
        });
        full
    }

    /// 把有效蒙版乘到「整幅画布宽度的一整段行」RGBA 缓冲 alpha 上；y0 为起始文档行。
    pub fn multiply_band_alpha(&self, band: &mut [u8], y0: usize, doc_w: usize, doc_h: usize) {
        if !self.enabled || self.density == 0 { return; }
        let rows = band.len() / (doc_w.max(1) * 4);
        let y_end = y0.saturating_add(rows).min(doc_h);
        if self.feather > 0.0 {
            let full = self.effective_canvas(doc_w, doc_h);
            for y in y0..y_end {
                for x in 0..doc_w {
                    let m = full[y * doc_w + x] as u32;
                    let a = &mut band[((y - y0) * doc_w + x) * 4 + 3];
                    *a = ((*a as u32 * m + 127) / 255) as u8;
                }
            }
        } else {
            for y in y0..y_end {
                for x in 0..doc_w {
                    let m = Self::density_weight(self.sample_raw(x as i32, y as i32), self.density) as u32;
                    let a = &mut band[((y - y0) * doc_w + x) * 4 + 3];
                    *a = ((*a as u32 * m + 127) / 255) as u8;
                }
            }
        }
    }

    /// 转成 rust-motion PSD `-2` 用户蒙版通道；羽化/浓度烘进导出数据，停用写 disabled 标志。
    pub fn to_psd_mask_spec(&self) -> rust_motion_psd::MaskSpec {
        use rust_motion_psd::layer::Rect;
        let params = MaskParams {
            density: Some(self.density),
            feather: Some(self.feather),
            disabled: false,
            invert: false,
            background: self.default_color,
            from_vector_render: false,
        };
        if self.is_empty_plane() {
            let mut one = vec![self.default_color];
            apply_mask_params(&mut one, 1, 1, &params);
            return rust_motion_psd::MaskSpec {
                rect: Rect::from_xywh(0, 0, 1, 1),
                data: one,
                default_color: self.default_color,
                disabled: !self.enabled,
            };
        }
        let pad = if self.feather.is_finite() && self.feather > 0.0 {
            (self.feather.min(MAX_FEATHER) as f32 * 3.0).ceil() as i32 + 4
        } else { 0 };
        let pad = pad.min(1024);
        if pad == 0 && self.density >= 255 {
            return rust_motion_psd::MaskSpec {
                rect: Rect::from_xywh(self.x, self.y, self.w, self.h),
                data: self.data.as_ref().clone(),
                default_color: self.default_color,
                disabled: !self.enabled,
            };
        }
        let nx0 = self.x.saturating_sub(pad);
        let ny0 = self.y.saturating_sub(pad);
        let nw = self.w.saturating_add((2 * pad) as u32).max(1);
        let nh = self.h.saturating_add((2 * pad) as u32).max(1);
        let mut buf = vec![self.default_color; nw as usize * nh as usize];
        let sx = (self.x - nx0).max(0) as usize;
        let sy = (self.y - ny0).max(0) as usize;
        let pw = self.w as usize;
        let copy_w = pw.min(nw as usize - sx);
        for row in 0..self.h as usize {
            if sy + row >= nh as usize { break; }
            let s = row * pw;
            let d = (sy + row) * nw as usize + sx;
            buf[d..d + copy_w].copy_from_slice(&self.data[s..s + copy_w]);
        }
        apply_mask_params(&mut buf, nw as usize, nh as usize, &params);
        rust_motion_psd::MaskSpec {
            rect: Rect::from_xywh(nx0, ny0, nw, nh),
            data: buf,
            default_color: self.default_color,
            disabled: !self.enabled,
        }
    }
}

/// 从一块 RGBA 源图（左上角文档坐标 ox, oy）提取指定通道亮度作为图层蒙版。
/// 源透明（alpha=0）像素与覆盖范围外像素灰度为 0（default_color=0），返回紧凑到有效区域的平面。
pub fn mask_from_rgba_channel(
    rgba: &[u8], w: usize, h: usize, ox: i32, oy: i32,
    doc_w: usize, doc_h: usize, channel: MaskSourceChannel,
) -> LayerMaskData {
    let mut best = LayerMaskData::solid(0);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 { return best; }
    let cx0 = (0i32.max(ox)).max(0);
    let cy0 = 0i32.max(oy);
    let cx1 = ((ox as i64 + w as i64).min(doc_w as i64)) as i32;
    let cy1 = ((oy as i64 + h as i64).min(doc_h as i64)) as i32;
    if cx1 <= cx0 || cy1 <= cy0 { return best; }
    let bw = (cx1 - cx0) as usize;
    let bh = (cy1 - cy0) as usize;
    let mut gray = vec![0u8; bw * bh];
    let mut any = false;
    for yy in 0..bh {
        let sy = (cy0 - oy) as usize + yy;
        for xx in 0..bw {
            let sx = (cx0 - ox) as usize + xx;
            let s = (sy * w + sx) * 4;
            let a = rgba[s + 3];
            let v = if a == 0 { 0 } else {
                match channel {
                    MaskSourceChannel::Luma => (0.299 * rgba[s] as f32 + 0.587 * rgba[s + 1] as f32 + 0.114 * rgba[s + 2] as f32).round() as u8,
                    MaskSourceChannel::Red => rgba[s],
                    MaskSourceChannel::Green => rgba[s + 1],
                    MaskSourceChannel::Blue => rgba[s + 2],
                    MaskSourceChannel::Alpha => a,
                }
            };
            if a > 0 { any = true; }
            gray[yy * bw + xx] = v;
        }
    }
    if !any { return best; }
    best = LayerMaskData::from_canvas_gray(Vec::new(), 0, 0, 0);
    best.x = cx0; best.y = cy0; best.w = bw as u32; best.h = bh as u32;
    best.data = std::sync::Arc::new(gray);
    best.default_color = 0;
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn knot(x: f64, y: f64) -> PsdKnot {
        PsdKnot {
            linked: false,
            pre: (x, y),
            anchor: (x, y),
            post: (x, y),
        }
    }

    fn rect_subpath(x0: f64, y0: f64, x1: f64, y1: f64, operation: i16) -> PsdSubpath {
        PsdSubpath {
            closed: true,
            operation,
            knots: vec![
                knot(x0, y0),
                knot(x1, y0),
                knot(x1, y1),
                knot(x0, y1),
            ],
        }
    }

    #[test]
    fn vector_rectangle_and_invert() {
        let sp = vec![rect_subpath(0.25, 0.25, 0.75, 0.75, 1)];
        let m = rasterize_vector_mask(&sp, 4, 4, false, false);
        assert_eq!(m.len(), 16);
        assert_eq!(m[0], 0);
        assert!(m[1 * 4 + 1] > 200, "inside the rectangle: {}", m[5]);
        let inv = rasterize_vector_mask(&sp, 4, 4, true, false);
        assert_eq!(m[5] + inv[5], 255);
    }

    #[test]
    fn vector_subtract_and_even_odd_hole() {
        let outer = rect_subpath(0.0, 0.0, 1.0, 1.0, 1);
        let inner = rect_subpath(0.25, 0.25, 0.75, 0.75, 2);
        let m = rasterize_vector_mask(&[outer, inner], 4, 4, false, false);
        assert!(m[5] < 10, "subtracted hole centre is transparent: {}", m[5]);
        assert!(m[0] > 200, "outer ring remains covered: {}", m[0]);
        // Even-odd within one merged component: a `-1` merge contour cuts a hole.
        let ring = vec![
            rect_subpath(0.0, 0.0, 1.0, 1.0, 1),
            rect_subpath(0.25, 0.25, 0.75, 0.75, -1),
        ];
        let m2 = rasterize_vector_mask(&ring, 4, 4, false, false);
        assert!(m2[5] < 10, "even-odd hole centre: {}", m2[5]);
        assert!(m2[0] > 200, "even-odd ring outer corner: {}", m2[0]);
    }

    #[test]
    fn feather_smooths_a_hard_edge() {
        let mut m = vec![0u8; 16 * 16];
        for y in 0..16 {
            for x in 0..16 {
                if x >= 8 {
                    m[y * 16 + x] = 255;
                }
            }
        }
        apply_mask_params(&mut m, 16, 16, &MaskParams {
            feather: Some(2.0),
            ..Default::default()
        });
        assert!(m[7] > 0 && m[7] < 255, "edge pixel feathered: {}", m[7]);
        assert_eq!(m[0], 0);
        assert_eq!(m[15], 255);
    }

    #[test]
    fn density_scales_mask() {
        // PS 浓度 128/255：黑色 m=0 变为 255-128=127，白色保持 255（psd-tools share*m+(1-share)）。
        let mut m = vec![0u8, 0, 255, 255];
        apply_mask_params(&mut m, 2, 2, &MaskParams {
            density: Some(128),
            ..Default::default()
        });
        assert_eq!(m[0], 127);
        assert_eq!(m[1], 127);
        assert_eq!(m[2], 255);
        assert_eq!(m[3], 255);
    }

    #[test]
    fn layer_mask_plane_cow_paint_invert_translate_and_apply() {
        let mut m = LayerMaskData::solid(255);
        m.paint_dabs(&[(10.0, 10.0, 3.0)], 0, 1.0, 1.0, None, 40, 40);
        assert_eq!(m.sample_raw(10, 10), 0, "中心涂黑");
        assert_eq!(m.sample_raw(1, 1), 255, "远处保持 default 255");
        let snapshot = m.clone();
        m.translate(5, -3);
        assert_eq!(m.sample_raw(15, 7), 0);
        assert_eq!(snapshot.sample_raw(10, 10), 0, "快照 COW 不受后续平移/绘制影响");
        assert_eq!(snapshot.sample_raw(15, 7), 255);
        m.invert();
        assert_eq!(m.default_color, 0);
        assert_eq!(m.sample_raw(15, 7), 255);
        let mut rgba = vec![100u8, 50, 200, 255].repeat(40 * 40);
        m.multiply_band_alpha(&mut rgba, 0, 40, 40);
        assert_eq!(rgba[(7 * 40 + 15) * 4 + 3], 255, "反相后中心显示");
        assert_eq!(rgba[(1 * 40 + 1) * 4 + 3], 0, "反相后远处隐藏");
        m.enabled = false;
        m.multiply_band_alpha(&mut rgba, 0, 40, 40);
        assert_eq!(rgba[(1 * 40 + 1) * 4 + 3], 0, "已乘 alpha 不自动恢复，但 disabled 不改 band");
        let spec = m.to_psd_mask_spec();
        assert!(spec.disabled);
        assert_eq!(spec.data.len(), (spec.rect.width() as usize) * (spec.rect.height() as usize));
    }

    #[test]
    fn mask_from_rgba_red_channel_extracts_red_values() {
        // 2x2 红色通道 [255,0,10,20]，透明处记 0
        let rgba = vec![255, 10, 0, 255,  0, 0, 0, 0,  10, 0, 0, 255,  20, 0, 0, 128];
        let m = mask_from_rgba_channel(&rgba, 2, 2, 0, 0, 2, 2, MaskSourceChannel::Red);
        assert_eq!(m.sample_raw(0, 0), 255);
        assert_eq!(m.sample_raw(1, 0), 0);
        assert_eq!(m.sample_raw(0, 1), 10);
        assert_eq!(m.sample_raw(1, 1), 20);
    }

    #[test]
    fn clipping_group_is_cut_by_base_alpha() {
        let n = 4;
        // Base: red square covering left half.
        let mut base = vec![0u8; n * 4];
        for i in 0..n {
            if i % 2 == 0 {
                base[i * 4..i * 4 + 4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        // Clipped layer: opaque blue everywhere.
        let blue = vec![[0, 0, 255, 255]; n].concat();
        let out = composite_stack(
            &[
                CompositeLayer {
                    rgba: &base,
                    alpha: 1.0,
                    mode: crate::NORMAL,
                    visible: true,
                    clipped: false,
                    skip: false,
                    adjustment: None,
                    isolation: None, group_mode: crate::NORMAL, group_alpha: 1.0,
                },
                CompositeLayer {
                    rgba: &blue,
                    alpha: 1.0,
                    mode: crate::NORMAL,
                    visible: true,
                    clipped: true,
                    skip: false,
                    adjustment: None,
                    isolation: None, group_mode: crate::NORMAL, group_alpha: 1.0,
                },
            ],
            2,
            2,
        );
        assert_eq!(out[0..4], [0, 0, 255, 255]);
        assert_eq!(out[4..8], [0, 0, 0, 0]);
    }

    #[test]
    fn hidden_base_hides_clipped_layers() {
        let base = vec![[255, 0, 0, 255]; 4].concat();
        let blue = vec![[0, 0, 255, 255]; 4].concat();
        let out = composite_stack(
            &[
                CompositeLayer {
                    rgba: &base,
                    alpha: 1.0,
                    mode: crate::NORMAL,
                    visible: false,
                    clipped: false,
                    skip: false,
                    adjustment: None,
                    isolation: None, group_mode: crate::NORMAL, group_alpha: 1.0,
                },
                CompositeLayer {
                    rgba: &blue,
                    alpha: 1.0,
                    mode: crate::NORMAL,
                    visible: true,
                    clipped: true,
                    skip: false,
                    adjustment: None,
                    isolation: None, group_mode: crate::NORMAL, group_alpha: 1.0,
                },
            ],
            2,
            2,
        );
        assert!(out.iter().all(|&v| v == 0));
    }

    #[test]
    fn isolated_group_composites_separately_before_group_blend() {
        let blue = vec![[0, 0, 255, 255]; 4].concat();
        let red = vec![[255, 0, 0, 255]; 4].concat();
        fn layer<'a>(rgba: &'a [u8], iso: Option<u32>, mode: usize, alpha: f32) -> CompositeLayer<'a> {
            CompositeLayer {
                rgba, alpha: 1.0, mode: crate::NORMAL, visible: true, clipped: false,
                skip: false, adjustment: None, isolation: iso, group_mode: mode, group_alpha: alpha,
            }
        }
        // Isolated group with Multiply mode: the group's red buffer has no blue
        // backdrop, so multiplying it onto the blue base gives black.
        let isolated = composite_stack(
            &[layer(&blue, None, crate::NORMAL, 1.0),
              layer(&red, Some(7), crate::MULTIPLY, 1.0)],
            2, 2,
        );
        assert_eq!(&isolated[0..4], &[0, 0, 0, 255]);
        // PassThrough red layer (Normal) simply covers the blue base.
        let passthrough = composite_stack(
            &[layer(&blue, None, crate::NORMAL, 1.0),
              layer(&red, None, crate::NORMAL, 1.0)],
            2, 2,
        );
        assert_eq!(&passthrough[0..4], &[255, 0, 0, 255]);
        // Group opacity applies once to the whole isolated buffer.
        let faded = composite_stack(
            &[layer(&blue, None, crate::NORMAL, 1.0),
              layer(&red, Some(7), crate::NORMAL, 0.5)],
            2, 2,
        );
        assert!((faded[0] as i32 - 128).abs() <= 2 && (faded[2] as i32 - 128).abs() <= 2);
    }

    fn legacy_range(layers: &[CompositeLayer<'_>], acc: &mut [u8], w: usize, h: usize) {
        let n = w * h;
        enum State { None, Active(ClipGroup), Suppressed }
        let mut state = State::None;
        for l in layers {
            if let Some(adj) = l.adjustment {
                if l.visible && !l.skip && l.alpha > 0.0 {
                    if l.clipped {
                        if let State::Active(g) = &mut state {
                            let mut ab = g.buf.clone();
                            crate::adjustments::apply_adjustment_rgba(&mut ab, &adj.spec);
                            crate::adjustments::blend_adjusted_onto(&mut g.buf, &ab, l.mode, l.alpha, &adj.mask);
                        } else {
                            let mut ab = acc.to_vec();
                            crate::adjustments::apply_adjustment_rgba(&mut ab, &adj.spec);
                            crate::adjustments::blend_adjusted_onto(acc, &ab, l.mode, l.alpha, &adj.mask);
                        }
                    } else {
                        if let State::Active(g) = std::mem::replace(&mut state, State::None) { flush_group(g, acc); }
                        let mut ab = acc.to_vec();
                        crate::adjustments::apply_adjustment_rgba(&mut ab, &adj.spec);
                        crate::adjustments::blend_adjusted_onto(acc, &ab, l.mode, l.alpha, &adj.mask);
                    }
                }
                continue;
            }
            if l.rgba.len() < n * 4 { continue; }
            if l.clipped {
                match &mut state {
                    State::Active(g) => if l.visible && !l.skip { blend_onto(&mut g.buf, l.rgba, l.alpha, l.mode); g.has_clipped = true; },
                    State::Suppressed => {}
                    State::None => if l.visible && !l.skip { blend_onto(acc, l.rgba, l.alpha, l.mode); },
                }
                continue;
            }
            if let State::Active(g) = std::mem::replace(&mut state, State::None) { flush_group(g, acc); }
            if !l.visible || l.skip || l.alpha <= 0.0 { state = State::Suppressed; continue; }
            let mut buf = vec![0u8; n * 4];
            blend_onto(&mut buf, l.rgba, l.alpha, crate::NORMAL);
            let mut base_alpha = vec![0u8; n];
            let a_scale = l.alpha.clamp(0.0, 1.0);
            for i in 0..n { base_alpha[i] = ((l.rgba[i * 4 + 3] as f32 * a_scale) + 0.5).clamp(0.0, 255.0) as u8; }
            state = State::Active(ClipGroup { buf, base_alpha, base_mode: l.mode, has_clipped: false });
        }
        if let State::Active(g) = state { flush_group(g, acc); }
    }

    fn legacy_stack(layers: &[CompositeLayer<'_>], w: usize, h: usize) -> Vec<u8> {
        let mut acc = vec![0u8; w * h * 4];
        let mut start = 0;
        while start < layers.len() {
            if let Some(gid) = layers[start].isolation {
                let mut end = start + 1;
                while end < layers.len() && layers[end].isolation == Some(gid) { end += 1; }
                let mut buf = vec![0u8; w * h * 4];
                legacy_range(&layers[start..end], &mut buf, w, h);
                blend_onto(&mut acc, &buf, layers[start].group_alpha, layers[start].group_mode);
                start = end;
            } else {
                let mut end = start + 1;
                while end < layers.len() && layers[end].isolation.is_none() { end += 1; }
                legacy_range(&layers[start..end], &mut acc, w, h);
                start = end;
            }
        }
        acc
    }

    #[test]
    fn direct_and_legacy_paths_match_across_modes_and_clips() {
        let (w, h) = (17, 13);
        let mut seed = 0x1234_5678u64;
        let mut next = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); (seed >> 32) as u32 };
        for case in 0..40 {
            let count = 4 + (next() % 14) as usize;
            let raws: Vec<Vec<u8>> = (0..count).map(|_| (0..w * h * 4).map(|_| (next() % 256) as u8).collect()).collect();
            let adj = crate::adjustments::AdjustmentLayerData {
                spec: crate::adjustments::AdjustmentSpec::Invert,
                mask: vec![255u8; w * h],
            };
            let layers: Vec<CompositeLayer<'_>> = (0..count).map(|i| {
                let clipped = case % 2 == 0 && next() % 3 == 0;
                CompositeLayer {
                    rgba: &raws[i], alpha: (next() % 101) as f32 / 100.0,
                    mode: (next() % 26) as usize, visible: next() % 5 != 0,
                    clipped, skip: next() % 17 == 0,
                    adjustment: if case >= 30 && i == 3 { Some(&adj) } else { None },
                    isolation: if i % 7 == 4 { Some(9) } else { None },
                    group_mode: (next() % 26) as usize, group_alpha: 0.7,
                }
            }).collect();
            // Exercise a contiguous non-isolated range so segment semantics are tested directly.
            let range: Vec<CompositeLayer<'_>> = layers.iter().map(|l| CompositeLayer {
                rgba: l.rgba, alpha: l.alpha, mode: l.mode, visible: l.visible, clipped: l.clipped,
                skip: l.skip, adjustment: l.adjustment, isolation: None,
                group_mode: l.group_mode, group_alpha: l.group_alpha,
            }).collect();
            let mut got = vec![0u8; w * h * 4];
            composite_range(&range, &mut got, w, h);
            if range.iter().any(|l| l.clipped) {
                let mut expected = vec![0u8; w * h * 4];
                legacy_range(&range, &mut expected, w, h);
                assert_eq!(got, expected, "clipping state machine must remain byte-identical");
            } else {
                let mut expected = vec![0u8; w * h * 4];
                for l in &range {
                    if let Some(adj) = l.adjustment {
                        if l.visible && !l.skip && l.alpha > 0.0 {
                            let mut ab = expected.clone();
                            crate::adjustments::apply_adjustment_rgba(&mut ab, &adj.spec);
                            crate::adjustments::blend_adjusted_onto(&mut expected, &ab, l.mode, l.alpha, &adj.mask);
                        }
                    } else if l.visible && !l.skip && l.alpha > 0.0 {
                        blend_onto(&mut expected, l.rgba, l.alpha, l.mode);
                    }
                }
                assert_eq!(got, expected, "non-clipped canonical blend mismatch");
            }
        }
    }

    #[test]
    fn parallel_row_bands_equal_single_thread_byte_for_byte() {
        let (w, h) = (1450, 1400); // 2.03 MP, triggers parallel path, non-multiple of 4 height
        let raws: Vec<Vec<u8>> = (0..6).map(|k| {
            (0..w * h).flat_map(|i| {
                let a = if (i + k * 13) % 11 == 0 { 0 } else { ((i * 7 + k * 31) % 256) as u8 };
                [((i + k) % 256) as u8, 120, 200, a]
            }).collect()
        }).collect();
        let mut layers: Vec<CompositeLayer<'_>> = (0..6).map(|i| CompositeLayer {
            rgba: &raws[i], alpha: 0.25 + i as f32 * 0.13, mode: i * 4, visible: true,
            clipped: i == 2 || i == 5, skip: false, adjustment: None,
            isolation: if (1..=3).contains(&i) { Some(4) } else { None },
            group_mode: crate::NORMAL, group_alpha: 0.85,
        }).collect();
        layers[1].mode = crate::MULTIPLY;
        let seq = composite_stack_with_workers(&layers, w, h, 1);
        for workers in [2, 3, 4] {
            let par = composite_stack_with_workers(&layers, w, h, workers);
            assert_eq!(par, seq, "workers={workers} differs from sequential");
        }
    }

    #[test]
    fn row_band_parallel_1400x750_matches_single_thread() {
        let (w, h) = (1400usize, 750usize);
        let mk = |seed: usize, clipped: bool| {
            let mut b = vec![0u8; w * h * 4];
            for i in 0..w * h {
                if (i + seed) % 7 != 0 { continue; }
                b[i*4] = ((i + seed) % 251) as u8;
                b[i*4+1] = 90; b[i*4+2] = 180; b[i*4+3] = ((i % 255) as u8);
            }
            CompositeLayer {
                rgba: Box::leak(b.into_boxed_slice()), alpha: 0.83, mode: seed % 6, visible: true,
                clipped, skip: false, adjustment: None, isolation: None,
                group_mode: crate::NORMAL, group_alpha: 1.0,
            }
        };
        let layers = vec![mk(1, false), mk(2, false), mk(3, true), mk(4, false), mk(5, true)];
        let seq = composite_stack_with_workers(&layers, w, h, 1);
        for nw in [2, 3, 4] {
            let par = composite_stack_with_workers(&layers, w, h, nw);
            assert_eq!(seq, par, "1400x750 workers={nw} must be byte-identical");
        }
    }

    #[test]
    fn lazy_band_composite_matches_full_buffer_stack_byte_for_byte() {
        let (w, h) = (37usize, 64usize);
        let specs = [
            (true, false, 1.0, 0, None, 0.8, 0),
            (true, false, 0.8, 3, None, 1.0, 0),
            (true, true, 0.9, 5, None, 1.0, 0),
            (false, true, 0.7, 2, None, 1.0, 0), // hidden base suppresses its clipped child
            (true, true, 0.9, 4, None, 1.0, 0),
            (true, false, 0.65, 7, Some(42), 0.85, 0),
            (true, true, 0.75, 1, Some(42), 0.85, 0),
            (true, false, 0.9, 2, Some(42), 0.85, 0),
            (true, false, 0.6, 11, Some(7), 0.5, 0),
            (true, false, 0.9, 0, None, 1.0, 0),
        ];
        let bufs: Vec<Vec<u8>> = (0..specs.len()).map(|s| {
            let mut v = vec![0u8; w * h * 4];
            for i in 0..w * h {
                let k = (i * 13 + s * 29) % 31;
                if k < 9 { continue; }
                v[i*4] = ((i * 7 + s) % 256) as u8;
                v[i*4+1] = ((i * 3 + s * 11) % 256) as u8;
                v[i*4+2] = ((i * 5 + s * 17) % 256) as u8;
                v[i*4+3] = ((k * 19 + s) % 256) as u8;
            }
            v
        }).collect();
        let full: Vec<CompositeLayer<'_>> = specs.iter().enumerate().map(|(i, s)| CompositeLayer {
            rgba: &bufs[i], alpha: s.2, mode: s.3, visible: s.0, clipped: s.1,
            skip: i == 4, adjustment: None, isolation: s.4,
            group_mode: crate::MULTIPLY, group_alpha: s.5,
        }).collect();
        let expected = composite_stack(&full, w, h);
        let metas: Vec<LayerBandMeta> = specs.iter().enumerate().map(|(i, s)| LayerBandMeta {
                y_span: (0, h),
            alpha: s.2, mode: s.3, visible: s.0, clipped: s.1,
            skip: i == 4, isolation: s.4, group_mode: crate::MULTIPLY, group_alpha: s.5,
        }).collect();
        for workers in [1, 2, 3, 4] {
            let got = composite_stack_lazy(&metas, w, h, workers, |i, y0, y1| {
                bufs[i][y0 * w * 4..y1 * w * 4].to_vec()
            });
            assert_eq!(got, expected, "lazy workers={workers} must match full stack");
        }
        let rendered = std::sync::atomic::AtomicUsize::new(0);
        let _ = composite_stack_lazy(&metas, w, h, 1, |i, y0, y1| {
            rendered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_ne!(i, 3, "hidden layer pixels should never be rendered");
            bufs[i][y0 * w * 4..y1 * w * 4].to_vec()
        });
        assert!(rendered.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    #[test]
    fn lazy_y_span_skips_disjoint_bands_without_rendering_and_matches_full() {
        let (w, h) = (40usize, 64usize);
        // 构造 10 层，每层只占一条窄垂直带，夹杂剪贴与非剪贴层，覆盖多种行带交界。
        let ys = [(0,10),(2,12),(5,25),(20,30),(24,40),(30,45),(40,64),(45,50),(50,64),(58,64)];
        let cl = [false,true,false,false,true,true,false,true,false,true];
        let mut full_bufs = Vec::new();
        let mut metas = Vec::new();
        for i in 0..10 {
            let (ys0, ys1) = ys[i];
            let mut b = vec![0u8; w*h*4];
            for y in ys0..ys1 { for x in 0..w {
                let p = (y*w+x)*4;
                b[p] = (i*23) as u8; b[p+1] = (x*5) as u8; b[p+2] = (y*3) as u8;
                b[p+3] = (120 + (i*11) % 130) as u8;
            }}
            full_bufs.push(b);
            metas.push(LayerBandMeta { y_span: (ys0, ys1), alpha: 1.0, mode: i % 5, visible: true, clipped: cl[i], skip: false, isolation: None, group_mode: 0, group_alpha: 1.0 });
        }
        let full: Vec<CompositeLayer<'_>> = metas.iter().enumerate().map(|(i, m)| CompositeLayer {
            rgba: &full_bufs[i], alpha: m.alpha, mode: m.mode, visible: m.visible, clipped: m.clipped,
            skip: false, adjustment: None, isolation: None, group_mode: 0, group_alpha: 1.0,
        }).collect();
        let expected = composite_stack(&full, w, h);
        for workers in [1, 2, 3, 4] {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let got = composite_stack_lazy(&metas, w, h, workers, |i, y0, y1| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut out = vec![0u8; w*(y1-y0)*4];
                for y in y0..y1 {
                    if y < metas[i].y_span.0 || y >= metas[i].y_span.1 { continue; }
                    let s = y*w*4; let d = (y-y0)*w*4;
                    out[d..d+w*4].copy_from_slice(&full_bufs[i][s..s+w*4]);
                }
                out
            });
            if got != expected {
                let pos = got.iter().zip(&expected).position(|(a,b)| a!=b).unwrap();
                let px = pos/4; let ch = pos%4;
                panic!("workers={workers} first diff at x={} y={} ch={} got={} exp={}", px%w, px/w, ch, got[pos], expected[pos]);
            }
            assert!(calls.load(std::sync::atomic::Ordering::Relaxed) < 20, "至少一半跨行带空气层调用被跳过，实际 {}", calls.load(std::sync::atomic::Ordering::Relaxed));
        }
    }
}
