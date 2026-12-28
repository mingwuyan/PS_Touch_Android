//! Non-destructive adjustment layer parameters and RGBA transforms.
//!
//! Ported/adapted from the MIT-licensed `psd-tools/composite/adjustments.py`
//! formulas (master channel of Levels / Curves / HueSat / Exposure, legacy
//! BrightnessContrast, Invert). All buffers are straight-alpha RGBA8; alpha is
//! preserved. Adjustment layers composite their result back onto the running
//! stack using layer opacity, blend mode and the layer-mask weights.

/// One Levels setting (0..=255 domain).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LevelChannel {
    pub in_lo: f32,
    pub in_hi: f32,
    pub gamma: f32,
    pub out_lo: f32,
    pub out_hi: f32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LevelsParams {
    pub in_lo: f32,
    pub in_hi: f32,
    pub gamma: f32,
    pub out_lo: f32,
    pub out_hi: f32,
    /// Optional per-channel (R, G, B) records 1..=3; applied before master.
    pub channels: [Option<LevelChannel>; 3],
}

impl Default for LevelsParams {
    fn default() -> Self {
        Self { in_lo: 0.0, in_hi: 255.0, gamma: 1.0, out_lo: 0.0, out_hi: 255.0, channels: [None, None, None] }
    }
}

/// Curves control points `(input, output)` on the 0..=255 scale.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CurvesParams {
    pub points: Vec<(f32, f32)>,
    /// Optional per-channel (R, G, B) control points; applied before master.
    pub channels: [Option<Vec<(f32, f32)>>; 3],
}

impl Default for CurvesParams {
    fn default() -> Self {
        Self { points: vec![(0.0, 0.0), (255.0, 255.0)], channels: [None, None, None] }
    }
}

/// Hue/Saturation master adjustment: `hue` in degrees (-180..=180),
/// `saturation` and `lightness` in percent (-100..=100).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HueSatBand {
    /// Four hue control angles in degrees: bottom-left, top-left, top-right, bottom-right.
    pub bl: f32,
    pub tl: f32,
    pub tr: f32,
    pub br: f32,
    pub hue: f32,
    pub saturation: f32,
    pub lightness: f32,
}

impl HueSatBand {
    pub fn is_zero(&self) -> bool {
        self.hue == 0.0 && self.saturation == 0.0 && self.lightness == 0.0
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HueSatParams {
    pub hue: f32,
    pub saturation: f32,
    pub lightness: f32,
    pub colorize: bool,
    /// Colorize saturation (0..=100, only used when `colorize` is true).
    pub colorize_sat: f32,
    /// Six per-band settings (Red, Yellow, Green, Cyan, Blue, Magenta).
    pub bands: [HueSatBand; 6],
}

impl Default for HueSatParams {
    fn default() -> Self {
        Self {
            hue: 0.0, saturation: 0.0, lightness: 0.0, colorize: false, colorize_sat: 25.0,
            bands: std::array::from_fn(|_| HueSatBand::default()),
        }
    }
}

/// Brightness/Contrast: brightness -150..=150, contrast -100..=100 (legacy)
/// or -50..=100 (modern `CgEd` / non-legacy).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BrightnessContrastParams {
    pub brightness: f32,
    pub contrast: f32,
    /// `true` for the legacy `brit` slope model; `false` for the modern spline model.
    pub use_legacy: bool,
}

impl Default for BrightnessContrastParams {
    fn default() -> Self {
        Self { brightness: 0.0, contrast: 0.0, use_legacy: true }
    }
}

/// Exposure (`expA`): exposure in EV (-3..=3), offset (-1..=1), gamma (0.1..=9.9).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExposureParams {
    pub exposure: f32,
    pub offset: f32,
    pub gamma: f32,
}

impl Default for ExposureParams {
    fn default() -> Self {
        Self { exposure: 0.0, offset: 0.0, gamma: 1.0 }
    }
}

/// Black & White (`blwh`) channel mixer parameters (each 0..=100 percent base).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BlackWhiteParams {
    pub red: f32,
    pub yellow: f32,
    pub green: f32,
    pub cyan: f32,
    pub blue: f32,
    pub magenta: f32,
    pub use_tint: bool,
    pub tint: [f32; 3],
}

impl Default for BlackWhiteParams {
    fn default() -> Self {
        Self {
            red: 40.0, yellow: 60.0, green: 40.0, cyan: 60.0, blue: 20.0, magenta: 80.0,
            use_tint: false, tint: [225.0 / 255.0, 211.0 / 255.0, 179.0 / 255.0],
        }
    }
}

/// Color balance (`blnc`): shadow / midtone / highlight CMY-RGB triples (-100..=100).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ColorBalanceParams {
    pub shadows: [f32; 3],
    pub midtones: [f32; 3],
    pub highlights: [f32; 3],
    pub preserve_luminosity: bool,
}

impl Default for ColorBalanceParams {
    fn default() -> Self {
        Self {
            shadows: [0.0; 3], midtones: [0.0; 3], highlights: [0.0; 3],
            preserve_luminosity: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VibranceParams {
    pub vibrance: f32,
    pub saturation: f32,
}

/// Channel mixer (`mixr`): output row coefficients in percent (-200..=200) plus constant (-200..=200).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ChannelMixerParams {
    pub monochrome: bool,
    pub rows: [[f32; 3]; 3],
    pub constant: [f32; 3],
}

impl Default for ChannelMixerParams {
    fn default() -> Self {
        Self {
            monochrome: false,
            rows: [[100.0, 0.0, 0.0], [0.0, 100.0, 0.0], [0.0, 0.0, 100.0]],
            constant: [0.0; 3],
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AdjustmentSpec {
    Levels(LevelsParams),
    Curves(CurvesParams),
    HueSat(HueSatParams),
    BrightnessContrast(BrightnessContrastParams),
    Exposure(ExposureParams),
    Invert,
    BlackAndWhite(BlackWhiteParams),
    ColorBalance(ColorBalanceParams),
    Vibrance(VibranceParams),
    ChannelMixer(ChannelMixerParams),
    Posterize(f32),
    Threshold(f32),
}

/// A non-destructive adjustment layer carried on a document `Layer`.
/// `mask` holds full-canvas 0..=255 weights (empty slice means all 255).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AdjustmentLayerData {
    pub spec: AdjustmentSpec,
    pub mask: Vec<u8>,
}

fn level_band_lut(in_lo: f32, in_hi: f32, gamma: f32, out_lo: f32, out_hi: f32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let span = (in_hi - in_lo).max(1e-4);
    let g = gamma.clamp(0.1, 9.99);
    for (i, slot) in lut.iter_mut().enumerate() {
        let t = ((i as f32 - in_lo) / span).clamp(0.0, 1.0).powf(1.0 / g);
        *slot = (out_lo + t * (out_hi - out_lo)).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

/// Builds a 256-entry curve LUT with a natural cubic spline, matching Photoshop
/// and psd-tools (linear interpolation would visibly deviate on curved ramps).
fn curves_lut(p: &[(f32, f32)]) -> [u8; 256] {
    let pts: Vec<(f32, f32)> = p
        .iter()
        .map(|(x, y)| (x.clamp(0.0, 255.0), y.clamp(0.0, 255.0)))
        .collect();
    if pts.len() < 2 {
        return std::array::from_fn(|i| i as u8);
    }
    let n = pts.len();
    let mut h = vec![0.0f64; n - 1];
    for i in 0..n - 1 {
        h[i] = (pts[i + 1].0 - pts[i].0).max(1e-6) as f64;
    }
    // Natural cubic spline: M[0] = M[n-1] = 0, solve the tridiagonal system
    // for interior second derivatives by Gaussian elimination.
    let m = n - 2;
    let mut a = vec![vec![0.0f64; m + 1]; m];
    if m > 0 {
        for i in 0..m {
            let k = i + 1;
            a[i][i] = 2.0 * (h[k - 1] + h[k]);
            let rhs = 6.0 * ((pts[k + 1].1 - pts[k].1) as f64 / h[k]
                - (pts[k].1 - pts[k - 1].1) as f64 / h[k - 1]);
            a[i][m] = rhs;
            if i > 0 {
                a[i][i - 1] = h[k - 1];
            }
            if i + 1 < m {
                a[i][i + 1] = h[k];
            }
        }
        for i in 0..m {
            let pivot = (i..m)
                .max_by(|r, s| a[*r][i].abs().total_cmp(&a[*s][i].abs()))
                .unwrap_or(i);
            if pivot != i {
                a.swap(i, pivot);
            }
            let d = a[i][i];
            if d.abs() < 1e-12 {
                break;
            }
            for j in i..=m {
                a[i][j] /= d;
            }
            for r in 0..m {
                if r == i {
                    continue;
                }
                let f = a[r][i];
                if f.abs() < 1e-15 {
                    continue;
                }
                for j in i..=m {
                    a[r][j] -= f * a[i][j];
                }
            }
        }
    }
    let mut mm = vec![0.0f64; n];
    for i in 0..m {
        mm[i + 1] = a[i][m];
    }
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let x = (i as f32).clamp(pts[0].0, pts[n - 1].0) as f64;
        let j = (0..n - 1)
            .find(|&k| x <= pts[k + 1].0 as f64 + 1e-9)
            .unwrap_or(n - 2);
        let hj = h[j];
        let aa = (pts[j + 1].0 as f64 - x) / hj;
        let bb = (x - pts[j].0 as f64) / hj;
        let y = aa * pts[j].1 as f64
            + bb * pts[j + 1].1 as f64
            + ((aa * aa * aa - aa) * mm[j] + (bb * bb * bb - bb) * mm[j + 1]) * hj * hj / 6.0;
        *slot = y.clamp(0.0, 255.0).round() as u8;
    }
    lut
}

fn exposure_lut(p: &ExposureParams) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let gain = p.exposure.exp2();
    let g = p.gamma.clamp(0.1, 9.99);
    for (i, slot) in lut.iter_mut().enumerate() {
        let u = i as f32 / 255.0;
        // psd-tools: decode sRGB approx TRC 2.2 -> linear gain -> +offset -> gamma -> encode 2.2
        let lin = u.powf(2.2) * gain + p.offset;
        let mapped = lin.clamp(0.0, 1.0).powf(1.0 / g).powf(1.0 / 2.2);
        *slot = (mapped * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 { d / (2.0 - 2.0 * l) } else { d / (2.0 * l) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    ((h / 6.0).rem_euclid(1.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hue_to_rgb(p: f32, q: f32, t: f32) -> f32 {
    let t = t.rem_euclid(1.0);
    if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t }
    else if t < 0.5 { q }
    else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 }
    else { p }
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s < 1e-6 {
        return (l, l, l);
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    (
        hue_to_rgb(p, q, h + 1.0 / 3.0),
        hue_to_rgb(p, q, h),
        hue_to_rgb(p, q, h - 1.0 / 3.0),
    )
}

fn apply_sat(s: f32, sat: f32) -> f32 {
    let out = if sat > 0.0 { s / (1.0 - sat + 1e-2) } else { s * (1.0 + sat) };
    out.clamp(0.0, 1.0)
}

/// Applies a master adjustment to a straight-alpha RGBA8 buffer in place.
/// Alpha is never modified. Uses per-channel LUTs for Levels/Curves/Exposure.
pub fn apply_adjustment_rgba(rgba: &mut [u8], spec: &AdjustmentSpec) {
    match spec {
        AdjustmentSpec::Levels(p) => {
            let master = level_band_lut(p.in_lo, p.in_hi, p.gamma, p.out_lo, p.out_hi);
            let ch_luts: [Option<[u8; 256]>; 3] = std::array::from_fn(|c| {
                p.channels[c].as_ref().map(|q| level_band_lut(q.in_lo, q.in_hi, q.gamma, q.out_lo, q.out_hi))
            });
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                for c in 0..3 {
                    let v = if let Some(l) = &ch_luts[c] { l[px[c] as usize] } else { px[c] };
                    px[c] = master[v as usize];
                }
            }
        }
        AdjustmentSpec::Curves(p) => {
            let master = curves_lut(&p.points);
            let ch_luts: [Option<[u8; 256]>; 3] = std::array::from_fn(|c| {
                p.channels[c].as_ref().map(|pts| curves_lut(pts))
            });
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                for c in 0..3 {
                    let v = if let Some(l) = &ch_luts[c] { l[px[c] as usize] } else { px[c] };
                    px[c] = master[v as usize];
                }
            }
        }
        AdjustmentSpec::Exposure(p) => {
            let lut = exposure_lut(p);
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                px[0] = lut[px[0] as usize];
                px[1] = lut[px[1] as usize];
                px[2] = lut[px[2] as usize];
            }
        }
        AdjustmentSpec::BrightnessContrast(p) => {
            let lut = brightness_contrast_lut(p);
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                px[0] = lut[px[0] as usize];
                px[1] = lut[px[1] as usize];
                px[2] = lut[px[2] as usize];
            }
        }
        AdjustmentSpec::BlackAndWhite(p) => {
            let sliders = [p.red, p.yellow, p.green, p.cyan, p.blue, p.magenta].map(|v| v / 100.0);
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                let r = px[0] as f32 / 255.0;
                let g = px[1] as f32 / 255.0;
                let b = px[2] as f32 / 255.0;
                let top = r.max(g).max(b);
                let bottom = r.min(g).min(b);
                let span = top - bottom;
                let safe = if span > 0.0 { span } else { 1.0 };
                let hue = if top == r { ((g - b) / safe).rem_euclid(6.0) }
                    else if top == g { (b - r) / safe + 2.0 }
                    else { (r - g) / safe + 4.0 };
                let sextant = hue.floor();
                let frac = hue - sextant;
                let idx = (sextant as i32).rem_euclid(6) as usize;
                let w = sliders[idx] * (1.0 - frac) + sliders[(idx + 1) % 6] * frac;
                let grey = (bottom + span * w).clamp(0.0, 1.0);
                if p.use_tint {
                    let out = set_lum_keep(p.tint, grey);
                    px[0] = (out[0] * 255.0).round().clamp(0.0, 255.0) as u8;
                    px[1] = (out[1] * 255.0).round().clamp(0.0, 255.0) as u8;
                    px[2] = (out[2] * 255.0).round().clamp(0.0, 255.0) as u8;
                } else {
                    let v = (grey * 255.0).round().clamp(0.0, 255.0) as u8;
                    px[0] = v; px[1] = v; px[2] = v;
                }
            }
        }
        AdjustmentSpec::ColorBalance(p) => {
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                let orig = [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0];
                let l = 0.3 * orig[0] + 0.59 * orig[1] + 0.11 * orig[2];
                let ws = (1.0 - 2.0 * l).max(0.0);
                let wh = (2.0 * l - 1.0).max(0.0);
                let wm = (1.0 - ws - wh).max(0.0);
                let mut c = [0.0; 3];
                for k in 0..3 {
                    let delta = (p.shadows[k] * ws + p.midtones[k] * wm + p.highlights[k] * wh) / 100.0 * 0.5;
                    c[k] = (orig[k] + delta).clamp(0.0, 1.0);
                }
                if p.preserve_luminosity {
                    let nl = 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
                    c = set_lum_keep([c[0], c[1], c[2]], nl);
                }
                for k in 0..3 {
                    px[k] = (c[k] * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        AdjustmentSpec::Vibrance(p) => {
            let vib = p.vibrance.clamp(-100.0, 100.0) / 100.0;
            let sat = p.saturation.clamp(-100.0, 100.0) / 100.0;
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                let r = px[0] as f32 / 255.0;
                let g = px[1] as f32 / 255.0;
                let b = px[2] as f32 / 255.0;
                let mx = r.max(g).max(b);
                let mn = r.min(g).min(b);
                let l = 0.3 * r + 0.59 * g + 0.11 * b;
                let cur_sat = mx - mn;
                // Lower-saturation pixels respond more strongly to Vibrance.
                let response = (1.0 - cur_sat).clamp(0.0, 1.0);
                let factor = (1.0 + vib * response * 1.5 + sat).clamp(0.0, 3.0);
                for (k, v) in [r, g, b].iter().enumerate() {
                    px[k] = ((l + (v - l) * factor).clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
        }
        AdjustmentSpec::ChannelMixer(p) => {
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                let src = [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0];
                if p.monochrome {
                    let v = (src[0] * p.rows[0][0] / 100.0 + src[1] * p.rows[0][1] / 100.0
                        + src[2] * p.rows[0][2] / 100.0 + p.constant[0] / 100.0).clamp(0.0, 1.0);
                    let b = (v * 255.0).round() as u8;
                    px[0] = b; px[1] = b; px[2] = b;
                } else {
                    for k in 0..3 {
                        let v = (src[0] * p.rows[k][0] / 100.0 + src[1] * p.rows[k][1] / 100.0
                            + src[2] * p.rows[k][2] / 100.0 + p.constant[k] / 100.0).clamp(0.0, 1.0);
                        px[k] = (v * 255.0).round() as u8;
                    }
                }
            }
        }
        AdjustmentSpec::Posterize(levels) => {
            let lv = levels.clamp(2.0, 255.0);
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                for k in 0..3 {
                    let u = px[k] as f32 / 255.0;
                    let out = ((255.0 / 256.0 * u * lv).floor() / (lv - 1.0)).clamp(0.0, 1.0);
                    px[k] = (out * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        AdjustmentSpec::Threshold(level) => {
            let thr = (level - 1.0 / 255.0).clamp(0.0, 255.0);
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                let lum = 0.3 * px[0] as f32 + 0.59 * px[1] as f32 + 0.11 * px[2] as f32;
                let v = if lum.round() > thr { 255 } else { 0 };
                px[0] = v; px[1] = v; px[2] = v;
            }
        }
        AdjustmentSpec::Invert => {
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                px[0] = 255 - px[0];
                px[1] = 255 - px[1];
                px[2] = 255 - px[2];
            }
        }
        AdjustmentSpec::HueSat(p) => {
            if p.bands.iter().any(|b| !b.is_zero()) {
                apply_huesat_bands(rgba, p);
                return;
            }
            let hue_shift = p.hue / 360.0;
            let sat = p.saturation.clamp(-100.0, 100.0) / 100.0;
            let light = p.lightness.clamp(-100.0, 100.0) / 100.0;
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 { continue; } // T2.2: 全透明像素 RGB 不参与后续不透明合成
                let mut r = px[0] as f32 / 255.0;
                let mut g = px[1] as f32 / 255.0;
                let mut b = px[2] as f32 / 255.0;
                if p.colorize {
                    // psd-tools colorize: set hue & saturation in HSL, apply lightness to original L.
                    let (_, _, orig_l) = rgb_to_hsl(r, g, b);
                    let nl = if light > 0.0 { orig_l * (1.0 - light) + light } else { orig_l * (1.0 + light) };
                    let (nr, ng, nb) = hsl_to_rgb(p.hue.rem_euclid(360.0) / 360.0, (p.colorize_sat / 100.0).clamp(0.0, 1.0), nl.clamp(0.0, 1.0));
                    r = nr; g = ng; b = nb;
                } else {
                    if light.abs() > 1e-6 {
                        let f = |v: f32| if light > 0.0 { v * (1.0 - light) + light } else { v * (1.0 + light) };
                        r = f(r).clamp(0.0, 1.0);
                        g = f(g).clamp(0.0, 1.0);
                        b = f(b).clamp(0.0, 1.0);
                    }
                    let (h, s, l) = rgb_to_hsl(r, g, b);
                    let (nr, ng, nb) = hsl_to_rgb(
                        (h + hue_shift).rem_euclid(1.0),
                        apply_sat(s, sat),
                        l,
                    );
                    r = nr; g = ng; b = nb;
                }
                px[0] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
                px[1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
                px[2] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Composites an already-adjusted stack copy back onto `acc`, preserving `acc`'s
/// alpha channel and weighting by `opacity` (layer alpha) and per-pixel mask.
pub fn blend_adjusted_onto(
    acc: &mut [u8],
    adjusted: &[u8],
    mode: usize,
    opacity: f32,
    mask: &[u8],
) {
    let n = acc.len() / 4;
    for i in 0..n {
        let mw = if mask.is_empty() { 1.0 } else { mask.get(i).copied().unwrap_or(255) as f32 / 255.0 };
        let w = (opacity.clamp(0.0, 1.0) * mw).clamp(0.0, 1.0);
        if w <= 0.0 {
            continue;
        }
        let di = i * 4;
        let cb = [acc[di] as f32 / 255.0, acc[di + 1] as f32 / 255.0, acc[di + 2] as f32 / 255.0];
        let cs = [adjusted[di] as f32 / 255.0, adjusted[di + 1] as f32 / 255.0, adjusted[di + 2] as f32 / 255.0];
        let blended = crate::blend_rgb(mode, cb, cs);
        for c in 0..3 {
            let v = cb[c] + (blended[c] - cb[c]) * w;
            acc[di + c] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

fn set_lum_keep(c: [f32; 3], target_l: f32) -> [f32; 3] {
    let cl = 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
    let d = target_l - cl;
    let mut out = [c[0] + d, c[1] + d, c[2] + d];
    let l = 0.3 * out[0] + 0.59 * out[1] + 0.11 * out[2];
    let mn = out[0].min(out[1]).min(out[2]);
    let mx = out[0].max(out[1]).max(out[2]);
    if mn < 0.0 {
        for v in &mut out { *v = l + (*v - l) * l / (l - mn + 1e-9); }
    }
    if mx > 1.0 {
        for v in &mut out { *v = l + (*v - l) * (1.0 - l) / (mx - l + 1e-9); }
    }
    out.map(|v| v.clamp(0.0, 1.0))
}

/// Modern (non-legacy) brightness/contrast LUT from psd-tools `apply_brightnesscontrast`.
fn brightness_contrast_lut(p: &BrightnessContrastParams) -> [u8; 256] {
    let mut lut = [0u8; 256];
    if p.use_legacy {
        let shift = p.brightness.clamp(-150.0, 150.0) / 255.0;
        let pivot = 127.0 / 255.0;
        for (i, slot) in lut.iter_mut().enumerate() {
            let t = i as f32 / 255.0;
            let u = if p.contrast > 0.0 {
                let slope = 100.0 / (100.0 - p.contrast.min(100.0)).max(1e-6);
                (t + shift - pivot) * slope + pivot
            } else {
                let slope = (100.0 + p.contrast.clamp(-100.0, 0.0)) / 100.0;
                (t - pivot) * slope + pivot + shift
            };
            *slot = (u * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        return lut;
    }
    let b = (p.brightness.clamp(-150.0, 150.0) / 150.0) as f64;
    let c = (p.contrast.clamp(-50.0, 100.0) / 100.0) as f64;
    let xs = [0.0f64, 63.0 / 255.0, 191.0 / 255.0, 1.0];
    let ys = [0.0, xs[1] - c * (25.0 / 255.0), xs[2] + c * (25.0 / 255.0), 1.0];
    // Natural cubic spline second derivatives at interior knots (M0 = M3 = 0).
    let h = [xs[1] - xs[0], xs[2] - xs[1], xs[3] - xs[2]];
    let r1 = 6.0 * ((ys[2] - ys[1]) / h[1] - (ys[1] - ys[0]) / h[0]);
    let r2 = 6.0 * ((ys[3] - ys[2]) / h[2] - (ys[2] - ys[1]) / h[1]);
    let a11 = 2.0 * (h[0] + h[1]);
    let a12 = h[1];
    let a21 = h[1];
    let a22 = 2.0 * (h[1] + h[2]);
    let det = a11 * a22 - a12 * a21;
    let m1 = (r1 * a22 - r2 * a12) / det;
    let m2 = (a11 * r2 - a21 * r1) / det;
    let ms = [0.0, m1, m2, 0.0];
    let eval_cs = |t: f64| -> f64 {
        let j = if t <= xs[1] { 0 } else if t <= xs[2] { 1 } else { 2 };
        let hj = h[j];
        let a = (xs[j + 1] - t) / hj;
        let bb = (t - xs[j]) / hj;
        a * ys[j] + bb * ys[j + 1] + ((a * a * a - a) * ms[j] + (bb * bb * bb - bb) * ms[j + 1]) * hj * hj / 6.0
    };
    let (a1, a2, a3, a4, a5) = (1.65, -1.0, 1.96, 1.0, 1.0);
    let (r1p, r2p, r3p, r4p, r5p) = (0.35, 10.0, 0.4, 4.0, 1.25);
    let b_abs = b.abs();
    let bs = |t: f64| -> f64 {
        let poly = |a: f64, x: f64, r: f64| a * x.powf(r);
        0.5 * (b_abs * (poly(a1, t, r1p) + poly(a2, t, r2p))
            + (1.0 - b_abs) * (poly(a3, t, r3p) + poly(a4, t, r4p))
            + poly(a5, t, r5p))
    };
    let n = 256usize;
    let mut xr = Vec::with_capacity(n);
    let mut yr = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / 255.0;
        let bv = b * t * (1.0 - t) * bs(t);
        xr.push(t - bv);
        yr.push(eval_cs(t) + bv);
    }
    for i in 0..n {
        let t = i as f64 / 255.0;
        // np.interp: piecewise linear on (xr, yr), clamped at ends.
        let mut u = yr[n - 1];
        if t <= xr[0] {
            u = yr[0];
        } else {
            for k in 0..n - 1 {
                if t >= xr[k] && t <= xr[k + 1] && xr[k + 1] > xr[k] {
                    let f = (t - xr[k]) / (xr[k + 1] - xr[k]);
                    u = yr[k] + f * (yr[k + 1] - yr[k]);
                    break;
                }
            }
        }
        lut[i] = (u.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    lut
}

/// Empirical saturation combination grid from psd-tools `adjustments.py`
/// (already in the `[::-1, ::-1]`-reversed orientation, normalised to -1..=1).
const SAT_GRID: [[f32; 21]; 21] = [
    [-1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -0.89, -0.76, -0.58, -0.35, -0.01, 0.32, 0.56, 0.74, 0.88, 1.00],
    [-1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -0.99, -0.90, -0.79, -0.66, -0.48, -0.25, 0.09, 0.36, 0.58, 0.75, 0.88, 1.00],
    [-1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -0.99, -0.89, -0.80, -0.69, -0.56, -0.38, -0.15, 0.17, 0.41, 0.59, 0.76, 0.88, 1.00],
    [-1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -0.99, -0.90, -0.79, -0.70, -0.59, -0.46, -0.28, -0.05, 0.22, 0.44, 0.61, 0.76, 0.89, 1.00],
    [-1.00, -1.00, -1.00, -1.00, -1.00, -1.00, -0.99, -0.89, -0.79, -0.70, -0.60, -0.49, -0.36, -0.18, 0.05, 0.28, 0.47, 0.62, 0.77, 0.89, 1.00],
    [-1.00, -1.00, -1.00, -1.00, -1.00, -0.99, -0.90, -0.79, -0.70, -0.60, -0.49, -0.39, -0.26, -0.08, 0.13, 0.33, 0.49, 0.64, 0.77, 0.89, 1.00],
    [-1.00, -1.00, -1.00, -1.00, -0.99, -0.90, -0.79, -0.70, -0.60, -0.50, -0.40, -0.29, -0.16, 0.02, 0.21, 0.37, 0.52, 0.65, 0.78, 0.89, 1.00],
    [-1.00, -1.00, -1.00, -0.99, -0.89, -0.79, -0.70, -0.59, -0.50, -0.40, -0.30, -0.19, -0.06, 0.11, 0.26, 0.41, 0.54, 0.66, 0.78, 0.89, 1.00],
    [-1.00, -1.00, -0.99, -0.90, -0.79, -0.70, -0.60, -0.50, -0.40, -0.30, -0.20, -0.09, 0.04, 0.19, 0.31, 0.44, 0.56, 0.67, 0.79, 0.89, 1.00],
    [-1.00, -0.99, -0.89, -0.79, -0.70, -0.60, -0.50, -0.40, -0.30, -0.19, -0.10, 0.01, 0.13, 0.24, 0.36, 0.47, 0.58, 0.68, 0.79, 0.89, 1.00],
    [-1.00, -0.90, -0.80, -0.70, -0.60, -0.49, -0.40, -0.30, -0.20, -0.10, 0.00, 0.10, 0.20, 0.30, 0.40, 0.50, 0.60, 0.70, 0.80, 0.90, 1.00],
    [-0.89, -0.79, -0.69, -0.59, -0.49, -0.39, -0.29, -0.19, -0.09, 0.01, 0.10, 0.17, 0.26, 0.35, 0.43, 0.52, 0.61, 0.70, 0.80, 0.90, 1.00],
    [-0.76, -0.66, -0.56, -0.46, -0.36, -0.26, -0.16, -0.06, 0.04, 0.13, 0.20, 0.26, 0.33, 0.39, 0.47, 0.55, 0.63, 0.71, 0.81, 0.90, 1.00],
    [-0.58, -0.48, -0.38, -0.28, -0.18, -0.08, 0.02, 0.11, 0.19, 0.24, 0.30, 0.35, 0.39, 0.46, 0.52, 0.59, 0.65, 0.73, 0.81, 0.90, 1.00],
    [-0.35, -0.25, -0.15, -0.05, 0.05, 0.13, 0.21, 0.26, 0.31, 0.36, 0.40, 0.43, 0.47, 0.52, 0.57, 0.62, 0.68, 0.74, 0.82, 0.90, 1.00],
    [-0.01, 0.09, 0.17, 0.22, 0.28, 0.33, 0.37, 0.41, 0.44, 0.47, 0.50, 0.52, 0.55, 0.59, 0.62, 0.66, 0.71, 0.77, 0.83, 0.90, 1.00],
    [0.32, 0.36, 0.41, 0.44, 0.47, 0.49, 0.52, 0.54, 0.56, 0.58, 0.60, 0.61, 0.63, 0.65, 0.68, 0.71, 0.75, 0.79, 0.84, 0.91, 1.00],
    [0.56, 0.58, 0.59, 0.61, 0.62, 0.64, 0.65, 0.66, 0.67, 0.68, 0.70, 0.70, 0.71, 0.73, 0.74, 0.77, 0.79, 0.82, 0.86, 0.91, 1.00],
    [0.74, 0.75, 0.76, 0.76, 0.77, 0.77, 0.78, 0.78, 0.79, 0.79, 0.80, 0.80, 0.81, 0.81, 0.82, 0.83, 0.84, 0.86, 0.89, 0.92, 1.00],
    [0.88, 0.88, 0.88, 0.89, 0.89, 0.89, 0.89, 0.89, 0.89, 0.89, 0.90, 0.90, 0.90, 0.90, 0.90, 0.90, 0.91, 0.91, 0.92, 0.94, 1.00],
    [1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00, 1.00],
];

fn interp_sat_grid(x: f32, y: f32) -> f32 {
    let fx = ((x.clamp(-1.0, 1.0) + 1.0) * 10.0).clamp(0.0, 20.0);
    let fy = ((y.clamp(-1.0, 1.0) + 1.0) * 10.0).clamp(0.0, 20.0);
    let ix = (fx.floor() as usize).min(19);
    let iy = (fy.floor() as usize).min(19);
    let tx = fx - ix as f32;
    let ty = fy - iy as f32;
    let a = SAT_GRID[ix][iy] * (1.0 - tx) + SAT_GRID[ix + 1][iy] * tx;
    let b = SAT_GRID[ix][iy + 1] * (1.0 - tx) + SAT_GRID[ix + 1][iy + 1] * tx;
    a * (1.0 - ty) + b * ty
}

fn hue_range_mask(hue: f32, b: &HueSatBand) -> f32 {
    let ch = (hue - b.bl / 360.0).rem_euclid(1.0);
    let left_supp = ((b.tl - b.bl) / 360.0).rem_euclid(1.0);
    let center_supp = ((b.tr - b.bl) / 360.0).rem_euclid(1.0);
    let right_supp = ((b.br - b.bl) / 360.0).rem_euclid(1.0);
    if ch >= left_supp && ch <= center_supp {
        1.0
    } else if ch < left_supp {
        if left_supp > 1e-9 { ch / left_supp } else { 0.0 }
    } else if ch > center_supp && ch <= right_supp {
        let span = right_supp - center_supp;
        if span > 1e-9 { (right_supp - ch) / span } else { 0.0 }
    } else {
        0.0
    }
}

fn hsl_to_hsv(h: f32, sl: f32, l: f32) -> (f32, f32, f32) {
    let v = l + sl * l.min(1.0 - l);
    let sv = if v > 1e-9 { 2.0 * (1.0 - l / v) } else { 0.0 };
    (h, sv, v)
}

fn hsv_to_hsl(h: f32, sv: f32, v: f32) -> (f32, f32, f32) {
    let l = v * (1.0 - sv * 0.5);
    let denom = l.min(1.0 - l);
    let sl = if denom > 1e-9 { (v - l) / denom } else { 0.0 };
    (h, sl, l)
}

/// Full six-band Hue/Saturation formula (`adjustments.py::_huesaturation`).
fn apply_huesat_bands(rgba: &mut [u8], p: &HueSatParams) {
    let ml = p.lightness.clamp(-100.0, 100.0) / 100.0;
    let mh = p.hue / 360.0;
    let ms = p.saturation.clamp(-100.0, 100.0) / 100.0;
    for px in rgba.chunks_exact_mut(4) {
        let mut r = px[0] as f32 / 255.0;
        let mut g = px[1] as f32 / 255.0;
        let mut b = px[2] as f32 / 255.0;
        if ml > 0.0 {
            r = (r * (1.0 - ml) + ml).min(1.0);
            g = (g * (1.0 - ml) + ml).min(1.0);
            b = (b * (1.0 - ml) + ml).min(1.0);
        } else if ml < 0.0 {
            r = (r * (1.0 + ml)).max(0.0);
            g = (g * (1.0 + ml)).max(0.0);
            b = (b * (1.0 + ml)).max(0.0);
        }
        let (base_h, _, _) = rgb_to_hsl(r, g, b);
        let mut cr_h = 0.0f32;
        let mut cr_s = 0.0f32;
        let mut cr_l = 0.0f32;
        for band in &p.bands {
            if band.is_zero() {
                continue;
            }
            let rm = hue_range_mask(base_h, band);
            cr_h += (band.hue / 360.0) * rm;
            cr_l = (cr_l + (band.lightness / 100.0) * rm).clamp(-1.0, 1.0);
            let sat = band.saturation / 100.0;
            let sat_contrib = if sat > 0.0 {
                sat * (1.0 - (1.0 - rm).powf(1.5 / (1.0 - sat.powi(4) + 0.05)))
            } else {
                sat * rm
            };
            cr_s = interp_sat_grid(cr_s, sat_contrib);
        }
        let (h0, s0, l0) = rgb_to_hsl(r, g, b);
        let (_, sv, v) = hsl_to_hsv(h0, s0, l0);
        let nv = if cr_l >= 0.0 { v } else { v * (1.0 + cr_l * sv) }.clamp(0.0, 1.0);
        let nsv = if cr_l >= 0.0 {
            (sv * (1.0 - cr_l)).clamp(0.0, 1.0)
        } else {
            (1.0 + (1.0 / (sv + 1e-3) - 1.0) / (cr_l.abs() - 1.0 / (sv + 1e-3) + 1e-3)).clamp(0.0, 1.0)
        };
        // Keep HSL hue/sat in step with the HSV-adjusted value/saturation.
        let _ = nv;
        let (h, s, l) = hsv_to_hsl(h0, nsv, nv);
        let nh = (h + cr_h + mh).rem_euclid(1.0);
        let ns1 = apply_sat(s, ms);
        let ns = apply_sat(ns1, cr_s);
        let (nr, ng, nb) = hsl_to_rgb(nh, ns.clamp(0.0, 1.0), l.clamp(0.0, 1.0));
        px[0] = (nr * 255.0).round().clamp(0.0, 255.0) as u8;
        px[1] = (ng * 255.0).round().clamp(0.0, 255.0) as u8;
        px[2] = (nb * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_adjustments_leave_pixels_unchanged() {
        let src = [10, 20, 30, 255, 200, 100, 50, 128, 255, 0, 128, 0];
        let cases = [
            AdjustmentSpec::Levels(LevelsParams::default()),
            AdjustmentSpec::Curves(CurvesParams::default()),
            AdjustmentSpec::Exposure(ExposureParams::default()),
            AdjustmentSpec::HueSat(HueSatParams::default()),
        ];
        for c in cases {
            let mut buf = src.to_vec();
            apply_adjustment_rgba(&mut buf, &c);
            assert_eq!(buf, src, "{c:?} should be identity");
        }
    }

    #[test]
    fn modern_bc_and_new_adjustments_behave() {
        // Identity at zero.
        let src: Vec<u8> = vec![0, 32, 64, 255, 40, 128, 90, 255, 128, 150, 170, 255, 210, 180, 100, 255, 255, 230, 210, 255];
        let mut buf = src.clone();
        apply_adjustment_rgba(&mut buf, &AdjustmentSpec::BrightnessContrast(BrightnessContrastParams {
            brightness: 0.0, contrast: 0.0, use_legacy: false,
        }));
        assert_eq!(buf, src, "modern BC zero should be identity");
        // Positive modern brightness brightens midtones, negative darkens.
        let mut bright = src.clone();
        apply_adjustment_rgba(&mut bright, &AdjustmentSpec::BrightnessContrast(BrightnessContrastParams {
            brightness: 60.0, contrast: 0.0, use_legacy: false,
        }));
        assert!(bright[1] > src[1]);
        let mut dark = src.clone();
        apply_adjustment_rgba(&mut dark, &AdjustmentSpec::BrightnessContrast(BrightnessContrastParams {
            brightness: -60.0, contrast: 0.0, use_legacy: false,
        }));
        assert!(dark[1] < src[1]);
        // HueSat bands: identity when only band range geometry is present with zero adjustments.
        let mut hs = src.clone();
        apply_adjustment_rgba(&mut hs, &AdjustmentSpec::HueSat(HueSatParams::default()));
        assert_eq!(hs, src);
        // Black & white default yields grey (r == g == b) with alpha untouched.
        let mut bw = vec![200u8, 40, 20, 128];
        apply_adjustment_rgba(&mut bw, &AdjustmentSpec::BlackAndWhite(BlackWhiteParams::default()));
        assert_eq!(bw[0], bw[1]);
        assert_eq!(bw[1], bw[2]);
        assert_eq!(bw[3], 128);
        // Posterize / threshold reduce levels or binarize.
        let mut post = src.clone();
        apply_adjustment_rgba(&mut post, &AdjustmentSpec::Posterize(4.0));
        assert!(post.chunks_exact(4).all(|w| [0, 85, 170, 255].iter().any(|&t| (w[0] as i32 - t).abs() <= 2)), "posterize(4) buckets: {post:?}");
        let mut thr = src.clone();
        apply_adjustment_rgba(&mut thr, &AdjustmentSpec::Threshold(128.0));
        assert!(thr.chunks_exact(4).all(|w| w[0] == 0 || w[0] == 255));
    }

    #[test]
    fn invert_and_mask_weight_preserve_alpha() {
        let mut acc = vec![100u8, 150, 200, 120, 50, 60, 70, 255];
        let mut adj = acc.clone();
        apply_adjustment_rgba(&mut adj, &AdjustmentSpec::Invert);
        let mask = vec![255u8, 0];
        blend_adjusted_onto(&mut acc, &adj, 0, 1.0, &mask);
        assert_eq!(&acc[0..4], &[155, 105, 55, 120]);
        assert_eq!(&acc[4..8], &[50, 60, 70, 255]);
    }

}

#[cfg(test)]
mod t22_transparent_skip_tests {
    use super::*;

    #[test]
    fn transparent_skip_preserves_visible_adjustment_pixels() {
        let (w, h) = (32usize, 8usize);
        let mut acc = vec![0u8; w * h * 4];
        for y in 0..h { for x in 0..w {
            let i = (y * w + x) * 4;
            let a = ((x * 255) / (w - 1)) as u8;
            acc[i..i+4].copy_from_slice(&[180, 90, 40, a]);
        }}
        let specs = [
            AdjustmentSpec::BrightnessContrast(BrightnessContrastParams { brightness: 30.0, contrast: 25.0, use_legacy: false }),
            AdjustmentSpec::HueSat(HueSatParams { saturation: 45.0, ..HueSatParams::default() }),
            AdjustmentSpec::Invert,
        ];
        for spec in &specs {
            // Reference forces alpha=255 so production skip guard cannot trigger.
            let mut forced = acc.clone();
            for px in forced.chunks_exact_mut(4) { px[3] = 255; }
            apply_adjustment_rgba(&mut forced, spec);
            let mut got_adj = acc.clone();
            apply_adjustment_rgba(&mut got_adj, spec);
            for i in 0..w*h {
                assert_eq!(got_adj[i*4+3], acc[i*4+3]);
                if acc[i*4+3] > 0 {
                    assert_eq!(&got_adj[i*4..i*4+3], &forced[i*4..i*4+3], "visible pixel {i} with {spec:?} must match");
                }
            }
        }
    }
}
