//! Pure-Rust Photoshop blend modes for the Android replica.
//!
//! Ported from the MIT-licensed `psd-tools/composite/blend.py` formulas.
//! Indices `0..=8` are the original PS Touch modes (unchanged order, so saved
//! PSDX documents and existing muscle memory stay intact); `9..=25` append the
//! remaining Photoshop modes. Dissolve is intentionally not exposed because
//! it needs stochastic dithering and `psd-tools` also falls back to Normal.
//!
//! All channel values are normalized to `0..=1` inside this crate.

#![forbid(unsafe_code)]

pub mod adjustments;
pub mod effects;
pub mod masks;
pub mod paint;
pub mod text;

pub use adjustments::{AdjustmentLayerData, AdjustmentSpec};
pub use masks::{
    apply_mask_params, composite_stack, multiply_alpha_by_mask, rasterize_vector_mask,
    CompositeLayer, MaskParams,
};

/// Composites a straight-alpha RGBA8 `src` (full canvas) over `acc` with
/// `alpha` (0..=1) and blend mode `mode` using W3C straight-alpha rules.
pub fn blend_onto(acc: &mut [u8], src: &[u8], alpha: f32, mode: usize) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 || acc.len() < 4 {
        return;
    }
    for i in (0..acc.len()).step_by(4) {
        if i + 3 >= src.len() {
            break;
        }
        let sa = src[i + 3] as f32 / 255.0 * alpha;
        if sa <= 0.0 {
            continue;
        }
        blend_pixel(
            &mut acc[i..i + 4],
            src[i] as f32,
            src[i + 1] as f32,
            src[i + 2] as f32,
            sa,
            mode,
        );
    }
}

/// Number of blend modes exposed in the mobile UI (0..=25).
pub const BLEND_COUNT: usize = 26;

// Original 9 PS Touch modes (indices stored in PSDX / Layer::blend).
pub const NORMAL: usize = 0;
pub const DARKEN: usize = 1;
pub const MULTIPLY: usize = 2;
pub const LIGHTEN: usize = 3;
pub const SCREEN: usize = 4;
pub const LINEAR_DODGE: usize = 5;
pub const OVERLAY: usize = 6;
pub const DIFFERENCE: usize = 7;
pub const SUBTRACT: usize = 8;

// Additional Photoshop modes appended after the original 9.
pub const COLOR_BURN: usize = 9;
pub const LINEAR_BURN: usize = 10;
pub const DARKER_COLOR: usize = 11;
pub const COLOR_DODGE: usize = 12;
pub const LIGHTER_COLOR: usize = 13;
pub const SOFT_LIGHT: usize = 14;
pub const HARD_LIGHT: usize = 15;
pub const VIVID_LIGHT: usize = 16;
pub const LINEAR_LIGHT: usize = 17;
pub const PIN_LIGHT: usize = 18;
pub const HARD_MIX: usize = 19;
pub const EXCLUSION: usize = 20;
pub const DIVIDE: usize = 21;
pub const HUE: usize = 22;
pub const SATURATION: usize = 23;
pub const COLOR: usize = 24;
pub const LUMINOSITY: usize = 25;

const EPS: f32 = 1e-9;

/// Per-channel (separable) blend function; `cb` = backdrop, `cs` = source.
/// For the non-separable modes (`DARKER_COLOR`, `LIGHTER_COLOR`, `HUE`..`LUMINOSITY`)
/// this returns `cs`; use [`blend_rgb`] for the real result.
pub fn blend_channel(mode: usize, cb: f32, cs: f32) -> f32 {
    let cb = cb.clamp(0.0, 1.0);
    let cs = cs.clamp(0.0, 1.0);
    match mode {
        DARKEN => cb.min(cs),
        MULTIPLY => cb * cs,
        LIGHTEN => cb.max(cs),
        SCREEN => cb + cs - cb * cs,
        LINEAR_DODGE => (cb + cs).min(1.0),
        OVERLAY => {
            if cb <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
        DIFFERENCE => (cb - cs).abs(),
        SUBTRACT => (cb - cs).max(0.0),
        COLOR_BURN => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / (cs + EPS)).min(1.0)
            }
        }
        LINEAR_BURN => (cb + cs - 1.0).max(0.0),
        COLOR_DODGE => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs + EPS)).min(1.0)
            }
        }
        SOFT_LIGHT => {
            let d = if cb <= 0.25 {
                ((16.0 * cb - 12.0) * cb + 4.0) * cb
            } else {
                cb.sqrt()
            };
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        HARD_LIGHT => {
            if cs <= 0.5 {
                cb * (2.0 * cs)
            } else {
                cb + (2.0 * cs - 1.0) - cb * (2.0 * cs - 1.0)
            }
        }
        VIVID_LIGHT => {
            if cs <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else if cs <= 0.5 {
                1.0 - ((1.0 - cb) / (2.0 * cs + EPS)).min(1.0)
            } else {
                (cb / (2.0 * (1.0 - cs) + EPS)).min(1.0)
            }
        }
        LINEAR_LIGHT => {
            if cs <= 0.5 {
                (cb + 2.0 * cs - 1.0).max(0.0)
            } else {
                (cb + 2.0 * cs - 1.0).min(1.0)
            }
        }
        PIN_LIGHT => {
            if cs <= 0.5 {
                cb.min(2.0 * cs)
            } else {
                cb.max(2.0 * cs - 1.0)
            }
        }
        HARD_MIX => {
            let total = cb + cs;
            if total > 1.0 || ((total - 1.0).abs() <= f32::EPSILON && cb > 0.5) {
                1.0
            } else {
                0.0
            }
        }
        EXCLUSION => cb + cs - 2.0 * cb * cs,
        DIVIDE => (cb / (cs + EPS)).min(1.0),
        _ => cs,
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let cmin = c[0].min(c[1]).min(c[2]);
    let cmax = c[0].max(c[1]).max(c[2]);
    let mut out = c;
    if cmin < 0.0 {
        for v in &mut out {
            *v = l + (*v - l) * l / (l - cmin + EPS);
        }
    }
    if cmax > 1.0 {
        for v in &mut out {
            *v = l + (*v - l) * (1.0 - l) / (cmax - l + EPS);
        }
    }
    out.map(|v| v.clamp(0.0, 1.0))
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let cmax = c[0].max(c[1]).max(c[2]);
    let cmin = c[0].min(c[1]).min(c[2]);
    if cmax <= cmin {
        return [0.0; 3];
    }
    let mut mid = 0.0;
    for &v in &c {
        if v != cmax && v != cmin {
            mid = v;
        }
    }
    c.map(|v| {
        if v == cmin {
            0.0
        } else if v == cmax {
            s
        } else {
            (mid - cmin) * s / (cmax - cmin + EPS)
        }
    })
}

/// RGB blend (0..=1 normalized). Handles both separable and non-separable modes.
pub fn blend_rgb(mode: usize, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    let cb = cb.map(|v| v.clamp(0.0, 1.0));
    let cs = cs.map(|v| v.clamp(0.0, 1.0));
    match mode {
        DARKER_COLOR => {
            if lum(cs) < lum(cb) { cs } else { cb }
        }
        LIGHTER_COLOR => {
            if lum(cs) > lum(cb) { cs } else { cb }
        }
        HUE => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        SATURATION => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        COLOR => set_lum(cs, lum(cb)),
        LUMINOSITY => set_lum(cb, lum(cs)),
        _ => [
            blend_channel(mode, cb[0], cs[0]),
            blend_channel(mode, cb[1], cs[1]),
            blend_channel(mode, cb[2], cs[2]),
        ],
    }
}

/// W3C straight-alpha per-pixel composite: blends `sr/sg/sb` (0..255) with
/// backdrop `dst[0..4]` using source alpha `sa` (0..=1) and blend `mode`.
pub fn blend_pixel(dst: &mut [u8], sr: f32, sg: f32, sb: f32, sa: f32, mode: usize) {
    if sa <= 0.0 || dst.len() < 4 {
        return;
    }
    let da = dst[3] as f32 / 255.0;
    if mode == NORMAL {
        // Normal（最常用模式）走与下方完全相同的 W3C 公式，但跳过数组构造、
        // clamp map 和 blend_rgb 模式分支；实色覆盖时零除法直接写回。
        if sa == 1.0 && da >= 1.0 {
            dst[0] = sr.round().clamp(0.0, 255.0) as u8;
            dst[1] = sg.round().clamp(0.0, 255.0) as u8;
            dst[2] = sb.round().clamp(0.0, 255.0) as u8;
            dst[3] = 255;
            return;
        }
        let oa = sa + da * (1.0 - sa);
        if oa <= 0.0 { return; }
        let keep = (1.0 - sa) * da;
        for c in 0..3 {
            let cs = [sr, sg, sb][c] / 255.0;
            let cb = dst[c] as f32 / 255.0;
            let co = (sa * cs + keep * cb) / oa;
            dst[c] = (co * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        dst[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
        return;
    }
    let oa = sa + da * (1.0 - sa);
    if oa <= 0.0 {
        return;
    }
    let cb = [dst[0] as f32 / 255.0, dst[1] as f32 / 255.0, dst[2] as f32 / 255.0];
    let cs = [sr / 255.0, sg / 255.0, sb / 255.0];
    let b = blend_rgb(mode, cb, cs);
    for c in 0..3 {
        let co = ((1.0 - da) * sa * cs[c] + sa * da * b[c] + (1.0 - sa) * da * cb[c]) / oa;
        dst[c] = (co * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_nine_modes_match_255_scale() {
        // Equivalent to the previous 0..255 blend_channel implementation.
        let cases: [(usize, f32, f32); 9] = [
            (NORMAL, 100.0, 180.0),
            (DARKEN, 100.0, 180.0),
            (MULTIPLY, 100.0, 180.0),
            (LIGHTEN, 100.0, 180.0),
            (SCREEN, 100.0, 180.0),
            (LINEAR_DODGE, 100.0, 180.0),
            (OVERLAY, 100.0, 180.0),
            (DIFFERENCE, 100.0, 180.0),
            (SUBTRACT, 100.0, 180.0),
        ];
        let expected = [180.0, 100.0, 100.0 * 180.0 / 255.0, 180.0,
            255.0 - (255.0 - 100.0) * (255.0 - 180.0) / 255.0,
            255.0, 2.0 * 100.0 * 180.0 / 255.0, 80.0, 0.0];
        for ((mode, b, s), want) in cases.iter().zip(expected) {
            let got = blend_channel(*mode, b / 255.0, s / 255.0) * 255.0;
            assert!((got - want).abs() <= 0.05, "mode {mode}: {got} vs {want}");
        }
    }

    #[test]
    fn separable_edge_cases() {
        assert_eq!(blend_channel(COLOR_DODGE, 0.0, 1.0), 0.0);
        assert_eq!(blend_channel(COLOR_DODGE, 0.5, 1.0), 1.0);
        assert_eq!(blend_channel(COLOR_BURN, 1.0, 0.0), 1.0);
        assert_eq!(blend_channel(COLOR_BURN, 0.5, 0.0), 0.0);
        assert_eq!(blend_channel(HARD_MIX, 0.5, 0.5), 0.0);
        assert_eq!(blend_channel(HARD_MIX, 0.6, 0.4), 1.0);
        assert_eq!(blend_channel(SOFT_LIGHT, 0.0, 0.5), 0.0);
        assert_eq!(blend_channel(VIVID_LIGHT, 0.5, 0.0), 0.0);
        assert_eq!(blend_channel(VIVID_LIGHT, 0.5, 1.0), 1.0);
    }

    #[test]
    fn non_separable_modes() {
        let cb = [0.8, 0.2, 0.4];
        let cs = [0.1, 0.9, 0.3];
        assert_eq!(blend_rgb(HUE, cb, cs), set_lum(set_sat(cs, sat(cb)), lum(cb)));
        assert_eq!(blend_rgb(SATURATION, cb, cs), set_lum(set_sat(cb, sat(cs)), lum(cb)));
        assert_eq!(blend_rgb(COLOR, cb, cs), set_lum(cs, lum(cb)));
        assert_eq!(blend_rgb(LUMINOSITY, cb, cs), set_lum(cb, lum(cs)));
        assert_eq!(blend_rgb(DARKER_COLOR, cb, cs), cb); // lum(cs)=0.594 > lum(cb)=0.402
        assert_eq!(blend_rgb(LIGHTER_COLOR, cb, cs), cs);
    }

    #[test]
    fn straight_alpha_pixel() {
        let mut dst = [100, 150, 200, 255];
        blend_pixel(&mut dst, 200.0, 100.0, 50.0, 0.5, MULTIPLY);
        assert!(dst[0] < 100 && dst[2] < 200);
        assert_eq!(dst[3], 255);
        let mut empty = [0, 0, 0, 0];
        blend_pixel(&mut empty, 200.0, 100.0, 50.0, 0.5, OVERLAY);
        assert_eq!(empty, [200, 100, 50, 128]);
    }
}
