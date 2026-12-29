//! Parsers for Photoshop fill-layer (`SoCo`, `GdFl`) and adjustment-layer
//! (`levl`, `curv`, `hue2`, `brit`, `expA`, `nvrt`) tagged blocks.
//!
//! Binary layouts match `psd-tools/psd/adjustments.py`; `SoCo`/`GdFl` are
//! standard ActionDescriptor blocks (`DescriptorBlock2`).

use rust_motion_psd::descriptor::{Descriptor, Value};
use rust_motion_psd::{Layer, LayerRecord, PsdFile};
use psd_composite::adjustments::{
    AdjustmentLayerData, AdjustmentSpec, BlackWhiteParams, BrightnessContrastParams,
    ChannelMixerParams, ColorBalanceParams, CurvesParams, ExposureParams, HueSatBand,
    HueSatParams, LevelChannel, LevelsParams, VibranceParams,
};
use psd_composite::paint::{GradientKind, GradientSpec, PatternTile};
use psd_composite::{apply_mask_params, MaskParams};

use crate::psd_effects::{boolean, color_of, enum_bytes, num, parse_root_descriptor};
use std::collections::HashMap;

fn be_u16(d: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([d[i], d[i + 1]])
}
fn be_i16(d: &[u8], i: usize) -> i16 {
    i16::from_be_bytes([d[i], d[i + 1]])
}
fn be_f32(d: &[u8], i: usize) -> f32 {
    f32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]])
}

pub fn parse_solid_fill(rec: &LayerRecord) -> Option<[f32; 3]> {
    let block = rec.block(b"SoCo")?;
    let d = parse_root_descriptor(&block.data)?;
    Some(color_of(&d, [0.5, 0.5, 0.5]))
}

pub fn parse_gradient_fill(rec: &LayerRecord) -> Option<GradientSpec> {
    let block = rec.block(b"GdFl")?;
    let d = parse_root_descriptor(&block.data)?;
    Some(parse_gradient_desc(&d))
}

/// Parses gradient parameters from a gradient fill / gradient overlay / gradient
/// stroke descriptor (all share `Type`, `Grad`, `Angl`, `Scl `, `Rvs `, `Ofst`).
pub(crate) fn parse_gradient_desc(d: &Descriptor) -> GradientSpec {
    let kind = match enum_bytes(d, "Type") {
        Some(b"Rdl ") | Some(b"Radl") => GradientKind::Radial,
        Some(b"Angl") => GradientKind::Angle,
        Some(b"Rflc") | Some(b"Refl") => GradientKind::Reflected,
        Some(b"Dmnd") => GradientKind::Diamond,
        _ => GradientKind::Linear,
    };
    let (offset_x, offset_y) = match d.get("Ofst") {
        Some(Value::Descriptor(o)) => ((num(o, "Hrzn", 0.0) / 100.0) as f32, (num(o, "Vrtc", 0.0) / 100.0) as f32),
        _ => (0.0, 0.0),
    };
    let mut stops = Vec::new();
    let mut opacity = Vec::new();
    if let Some(Value::Descriptor(g)) = d.get("Grad") {
        if let Some(Value::List(list)) = g.get("Clrs") {
            for item in list {
                if let Value::Descriptor(cd) = item {
                    let loc = (num(cd, "Lctn", 0.0) / 4096.0).clamp(0.0, 1.0) as f32;
                    stops.push((loc, color_of(cd, [0.0, 0.0, 0.0])));
                }
            }
        }
        if let Some(Value::List(list)) = g.get("Trns") {
            for item in list {
                if let Value::Descriptor(td) = item {
                    let loc = (num(td, "Lctn", 0.0) / 4096.0).clamp(0.0, 1.0) as f32;
                    let op = (num(td, "Opct", 100.0) / 100.0).clamp(0.0, 1.0) as f32;
                    opacity.push((loc, op));
                }
            }
        }
    }
    if stops.is_empty() {
        stops = vec![(0.0, [0.0, 0.0, 0.0]), (1.0, [1.0, 1.0, 1.0])];
    }
    GradientSpec {
        kind,
        angle: num(d, "Angl", 90.0) as f32,
        scale: (num(d, "Scl ", 100.0) / 100.0) as f32,
        reverse: boolean(d, "Rvs ", false),
        offset_x,
        offset_y,
        stops,
        opacity,
    }
}

/// Builds a `pattern id -> RGBA8 tile` lookup from the document's `Patt`/`Pat2`/`Pat3`
/// global blocks (`PsdFile::global_blocks`).
pub fn build_pattern_map(file: &PsdFile) -> HashMap<String, PatternTile> {
    let mut map = HashMap::new();
    for b in &file.global_blocks {
        if !matches!(&b.key, b"Patt" | b"Pat2" | b"Pat3") {
            continue;
        }
        if let Ok(list) = rust_motion_psd::patterns::parse_pattern_block(&b.data) {
            for p in list {
                if let Some(tile) = pattern_to_tile(&p) {
                    map.entry(p.id.trim_matches('\0').to_string()).or_insert(tile);
                }
            }
        }
    }
    map
}

fn plane_u8(plane: &[u8], samples: usize, i: usize) -> u8 {
    if plane.len() == samples {
        plane.get(i).copied().unwrap_or(0)
    } else if plane.len() >= samples * 2 {
        plane.get(i * 2 + 1).copied().unwrap_or(0)
    } else {
        plane.get(i).copied().unwrap_or(0)
    }
}

fn pattern_to_tile(p: &rust_motion_psd::patterns::PsdPattern) -> Option<PatternTile> {
    let (w, h) = (p.width as usize, p.height as usize);
    let n = w * h;
    if w == 0 || h == 0 || n > 16_777_216 || p.channels.is_empty() {
        return None;
    }
    let mut rgba = vec![0u8; n * 4];
    for i in 0..n {
        let (r, g, b) = match p.mode {
            3 if p.channels.len() >= 3 => (
                plane_u8(&p.channels[0], n, i),
                plane_u8(&p.channels[1], n, i),
                plane_u8(&p.channels[2], n, i),
            ),
            4 if p.channels.len() >= 4 => {
                let c0 = u32::from(plane_u8(&p.channels[0], n, i));
                let m0 = u32::from(plane_u8(&p.channels[1], n, i));
                let y0 = u32::from(plane_u8(&p.channels[2], n, i));
                let k = u32::from(plane_u8(&p.channels[3], n, i));
                (((c0 * k + 127) / 255) as u8, ((m0 * k + 127) / 255) as u8, ((y0 * k + 127) / 255) as u8)
            }
            2 => {
                // Indexed: palette uses the planar 3 x 256 layout as in pixels.rs.
                let idx = usize::from(plane_u8(&p.channels[0], n, i));
                let pal = p.palette.as_deref().unwrap_or(&[]);
                let pk = |ch: usize| pal.get(ch * 256 + idx).copied().unwrap_or(0);
                (pk(0), pk(1), pk(2))
            }
            _ => {
                let v = plane_u8(&p.channels[0], n, i);
                (v, v, v)
            }
        };
        rgba[i * 4] = r;
        rgba[i * 4 + 1] = g;
        rgba[i * 4 + 2] = b;
        rgba[i * 4 + 3] = match &p.alpha {
            Some(a) => plane_u8(a, n, i),
            None => 255,
        };
    }
    Some(PatternTile {
        width: w, height: h, rgba,
        scale: 1.0, angle: 0.0, offset_x: 0.0, offset_y: 0.0,
    })
}

/// Resolves a `Ptrn` reference inside a descriptor to a placed `PatternTile`.
/// `anchor` is the fallback tiling origin when linked (`Algn`/`Lnkd` true), else `(0, 0)`.
pub(crate) fn pattern_tile_of(
    d: &Descriptor,
    patterns: &HashMap<String, PatternTile>,
    link_key: &str,
    linked_fallback: (f32, f32),
) -> Option<PatternTile> {
    let id = match d.get("Ptrn") {
        Some(Value::Descriptor(pd)) => match pd.get("Idnt") {
            Some(Value::Text(t)) => t.to_string_lossy(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let base = patterns.get(id.trim_matches('\0'))?;
    let mut tile = base.clone();
    tile.scale = (num(d, "Scl ", 100.0) / 100.0).clamp(0.01, 32.0) as f32;
    tile.angle = num(d, "Angl", 0.0) as f32;
    let (mut ax, mut ay) = if boolean(d, link_key, true) { linked_fallback } else { (0.0, 0.0) };
    if let Some(Value::Descriptor(ph)) = d.get("phase") {
        ax += num(ph, "Hrzn", 0.0) as f32;
        ay += num(ph, "Vrtc", 0.0) as f32;
    }
    tile.offset_x = ax;
    tile.offset_y = ay;
    Some(tile)
}

/// Pattern fill layer (`PtFl` DescriptorBlock2).
pub fn parse_pattern_fill(
    rec: &LayerRecord,
    patterns: &HashMap<String, PatternTile>,
) -> Option<PatternTile> {
    let block = rec.block(b"PtFl")?;
    let d = parse_root_descriptor(&block.data)?;
    pattern_tile_of(&d, patterns, "Algn", (rec.rect.left as f32, rec.rect.top as f32))
}

fn color_of_key(d: &Descriptor, key: &str, default: [f32; 3]) -> [f32; 3] {
    if let Some(Value::Descriptor(cd)) = d.get(key) {
        return [
            (num(cd, "Rd  ", default[0] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
            (num(cd, "Grn ", default[1] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
            (num(cd, "Bl  ", default[2] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
        ];
    }
    default
}

pub fn parse_adjustment(rec: &LayerRecord) -> Option<AdjustmentSpec> {
    if rec.block(b"nvrt").is_some() {
        return Some(AdjustmentSpec::Invert);
    }
    if let Some(b) = rec.block(b"levl") {
        let d = &b.data;
        if d.len() >= 12 && be_u16(d, 0) == 2 {
            let mut p = LevelsParams {
                in_lo: be_u16(d, 2) as f32,
                in_hi: be_u16(d, 4) as f32,
                out_lo: be_u16(d, 6) as f32,
                out_hi: be_u16(d, 8) as f32,
                gamma: (be_u16(d, 10) as f32 / 100.0).clamp(0.1, 9.99),
                channels: [None, None, None],
            };
            for ch in 1..=3usize {
                let o = 2 + ch * 10;
                if o + 10 > d.len() { break; }
                // Order in file: in_lo, in_hi, out_lo, out_hi, gamma
                let (il, ih, ol, ou, gm) = (be_u16(d, o), be_u16(d, o+2), be_u16(d, o+4), be_u16(d, o+6), be_u16(d, o+8));
                if (il, ih, ol, ou, gm) != (0, 255, 0, 255, 100) {
                    p.channels[ch - 1] = Some(LevelChannel {
                        in_lo: il as f32, in_hi: ih as f32, out_lo: ol as f32,
                        out_hi: ou as f32, gamma: (gm as f32 / 100.0).clamp(0.1, 9.99),
                    });
                }
            }
            return Some(AdjustmentSpec::Levels(p));
        }
    }
    if let Some(b) = rec.block(b"curv") {
        if let Some(c) = parse_curves_block(&b.data) {
            return Some(AdjustmentSpec::Curves(c));
        }
    }
    if let Some(b) = rec.block(b"hue2") {
        let d = &b.data;
        // "HBx" header (4 bytes) + 3h colorization (6 bytes) + 3h master (6 bytes) = 16 bytes.
        if d.len() >= 16 && be_u16(d, 0) == 2 {
            let colorize_on = d[2] != 0;
            let (ch, cs, cl) = (be_i16(d, 4) as f32, be_i16(d, 6) as f32, be_i16(d, 8) as f32);
            let (mh, ms, ml) = (be_i16(d, 10) as f32, be_i16(d, 12) as f32, be_i16(d, 14) as f32);
            let mut bands: [HueSatBand; 6] = std::array::from_fn(|_| HueSatBand::default());
            let mut off = 16usize;
            for band in &mut bands {
                if off + 14 > d.len() {
                    break;
                }
                *band = HueSatBand {
                    bl: be_i16(d, off) as f32,
                    tl: be_i16(d, off + 2) as f32,
                    tr: be_i16(d, off + 4) as f32,
                    br: be_i16(d, off + 6) as f32,
                    hue: be_i16(d, off + 8) as f32,
                    saturation: be_i16(d, off + 10) as f32,
                    lightness: be_i16(d, off + 12) as f32,
                };
                off += 14;
            }
            return Some(AdjustmentSpec::HueSat(HueSatParams {
                hue: if colorize_on { ch } else { mh },
                saturation: if colorize_on { cs } else { ms },
                lightness: if colorize_on { cl } else { ml },
                colorize: colorize_on,
                colorize_sat: cs,
                bands,
            }));
        }
    }
    // Modern Brightness/Contrast: `CgEd` descriptor supersedes a zeroed `brit` block.
    if let Some(b) = rec.block(b"CgEd") {
        if let Some(d) = parse_root_descriptor(&b.data) {
            return Some(AdjustmentSpec::BrightnessContrast(BrightnessContrastParams {
                brightness: num(&d, "Brgh", 0.0) as f32,
                contrast: num(&d, "Cntr", 0.0) as f32,
                use_legacy: boolean(&d, "useLegacy", false),
            }));
        }
    }
    if let Some(b) = rec.block(b"brit") {
        let d = &b.data;
        if d.len() >= 4 {
            return Some(AdjustmentSpec::BrightnessContrast(BrightnessContrastParams {
                brightness: be_i16(d, 0) as f32,
                contrast: be_i16(d, 2) as f32,
                use_legacy: true,
            }));
        }
    }
    if let Some(b) = rec.block(b"expA") {
        let d = &b.data;
        if d.len() >= 14 {
            return Some(AdjustmentSpec::Exposure(ExposureParams {
                exposure: be_f32(d, 2),
                offset: be_f32(d, 6),
                gamma: be_f32(d, 10).max(0.05),
            }));
        }
    }
    if let Some(b) = rec.block(b"blwh") {
        if let Some(d) = parse_root_descriptor(&b.data) {
            let def = BlackWhiteParams::default();
            return Some(AdjustmentSpec::BlackAndWhite(BlackWhiteParams {
                red: num(&d, "Rd  ", def.red as f64) as f32,
                yellow: num(&d, "Yllw", def.yellow as f64) as f32,
                green: num(&d, "Grn ", def.green as f64) as f32,
                cyan: num(&d, "Cyn ", def.cyan as f64) as f32,
                blue: num(&d, "Bl  ", def.blue as f64) as f32,
                magenta: num(&d, "Mgnt", def.magenta as f64) as f32,
                use_tint: boolean(&d, "useTint", false),
                tint: color_of_key(&d, "tintColor", def.tint),
            }));
        }
    }
    if let Some(b) = rec.block(b"blnc") {
        let d = &b.data;
        // 3h shadows + 3h midtones + 3h highlights + B preserve_luminosity (+ pad to 4).
        if d.len() >= 19 {
            let triple = |o: usize| [be_i16(d, o) as f32, be_i16(d, o + 2) as f32, be_i16(d, o + 4) as f32];
            return Some(AdjustmentSpec::ColorBalance(ColorBalanceParams {
                shadows: triple(0),
                midtones: triple(6),
                highlights: triple(12),
                preserve_luminosity: d[18] != 0,
            }));
        }
    }
    if let Some(b) = rec.block(b"vibA") {
        if let Some(d) = parse_root_descriptor(&b.data) {
            return Some(AdjustmentSpec::Vibrance(VibranceParams {
                vibrance: num(&d, "vibrance", 0.0) as f32,
                saturation: num(&d, "Strt", 0.0) as f32,
            }));
        }
    }
    if let Some(b) = rec.block(b"mixr") {
        let d = &b.data;
        if d.len() >= 4 + 20 * 2 {
            let mono = be_u16(d, 2) != 0;
            let val = |row: usize, col: usize| -> f32 { be_i16(d, 4 + (row * 5 + col) * 2) as f32 };
            return Some(AdjustmentSpec::ChannelMixer(ChannelMixerParams {
                monochrome: mono,
                rows: [
                    [val(0, 0), val(0, 1), val(0, 2)],
                    [val(1, 0), val(1, 1), val(1, 2)],
                    [val(2, 0), val(2, 1), val(2, 2)],
                ],
                constant: [val(0, 4), val(1, 4), val(2, 4)],
            }));
        }
    }
    if let Some(b) = rec.block(b"post") {
        if b.data.len() >= 2 {
            let lv = be_u16(&b.data, 0) as f32;
            if (2.0..=255.0).contains(&lv) {
                return Some(AdjustmentSpec::Posterize(lv));
            }
        }
    }
    if let Some(b) = rec.block(b"thrs") {
        if b.data.len() >= 2 {
            return Some(AdjustmentSpec::Threshold(be_u16(&b.data, 0) as f32));
        }
    }
    None
}

/// Parses `curv` blocks of version 1 (incl. trailing `Crv ` extended channel
/// entries) and version 4 (`count` is a direct curve count rather than a bitmask).
fn parse_curves_block(d: &[u8]) -> Option<CurvesParams> {
    if d.len() < 7 {
        return None;
    }
    let is_map = d[0] != 0;
    let version = be_u16(d, 1);
    let count_map = u32::from_be_bytes([d[3], d[4], d[5], d[6]]);
    let mut master: Option<Vec<(f32, f32)>> = None;
    let mut channels: [Option<Vec<(f32, f32)>>; 3] = [None, None, None];
    let mut pos = 7usize;
    fn apply_pts(master: &mut Option<Vec<(f32, f32)>>, channels: &mut [Option<Vec<(f32, f32)>>; 3], chan_id: usize, pts: Vec<(f32, f32)>) {
        if chan_id == 0 {
            *master = Some(pts);
        } else if (1..=3).contains(&chan_id) {
            channels[chan_id - 1] = Some(pts);
        }
    }
    if version == 4 {
        let count = count_map as usize;
        if count == 0 || count > 32 {
            return None;
        }
        if is_map {
            if d.len() >= pos + count * 256 {
                for c in 0..count {
                    let table = &d[pos + c * 256..pos + (c + 1) * 256];
                    let pts: Vec<(f32, f32)> = (0..=32)
                        .map(|k| {
                            let x = (k * 8).min(255);
                            (x as f32, table[x] as f32)
                        })
                        .collect();
                    apply_pts(&mut master, &mut channels, c, pts);
                }
            }
        } else {
            for c in 0..count {
                if pos + 2 > d.len() { break; }
                let n = be_u16(d, pos) as usize;
                pos += 2;
                if !(2..=64).contains(&n) || pos + n * 4 > d.len() { break; }
                let mut pts = Vec::with_capacity(n);
                for k in 0..n {
                    let out_y = be_u16(d, pos + k * 4) as f32;
                    let in_x = be_u16(d, pos + k * 4 + 2) as f32;
                    pts.push((in_x, out_y));
                }
                pos += n * 4;
                apply_pts(&mut master, &mut channels, c, pts);
            }
        }
    } else if version == 1 && count_map != 0 {
        let channel_count = count_map.count_ones() as usize;
        let chan_ids: Vec<usize> = (0..32).filter(|c| (count_map >> c) & 1 == 1).collect();
        if is_map {
            if d.len() >= pos + channel_count * 256 {
                for (idx, &chan_id) in chan_ids.iter().enumerate() {
                    let table = &d[pos + idx * 256..pos + (idx + 1) * 256];
                    let pts: Vec<(f32, f32)> = (0..=32).map(|k| {
                        let x = (k * 8).min(255);
                        (x as f32, table[x] as f32)
                    }).collect();
                    apply_pts(&mut master, &mut channels, chan_id, pts);
                }
            }
        } else {
            for &chan_id in &chan_ids {
                if pos + 2 > d.len() { break; }
                let n = be_u16(d, pos) as usize;
                pos += 2;
                if !(2..=64).contains(&n) || pos + n * 4 > d.len() { break; }
                let mut pts = Vec::with_capacity(n);
                for k in 0..n {
                    // Stored pairs are (output_y, input_x).
                    let out_y = be_u16(d, pos + k * 4) as f32;
                    let in_x = be_u16(d, pos + k * 4 + 2) as f32;
                    pts.push((in_x, out_y));
                }
                pos += n * 4;
                apply_pts(&mut master, &mut channels, chan_id, pts);
            }
            // Optional `Crv ` extra marker carries the complete channel-id-tagged
            // curve set; psd-tools uses it in preference to the untagged main block.
            if pos + 10 <= d.len() && &d[pos..pos + 4] == b"Crv " {
                let count = u32::from_be_bytes([d[pos + 6], d[pos + 7], d[pos + 8], d[pos + 9]]) as usize;
                let mut p = pos + 10;
                master = None;
                channels = [None, None, None];
                for _ in 0..count.min(32) {
                    if p + 4 > d.len() { break; }
                    let chan_id = be_u16(d, p) as usize;
                    let n = be_u16(d, p + 2) as usize;
                    p += 4;
                    if !(2..=64).contains(&n) || p + n * 4 > d.len() { break; }
                    let pts: Vec<(f32, f32)> = (0..n).map(|k| {
                        let out_y = be_u16(d, p + k * 4) as f32;
                        let in_x = be_u16(d, p + k * 4 + 2) as f32;
                        (in_x, out_y)
                    }).collect();
                    p += n * 4;
                    apply_pts(&mut master, &mut channels, chan_id, pts);
                }
            }
        }
    } else {
        return None;
    }
    if master.is_none() && channels.iter().all(|c| c.is_none()) {
        return None;
    }
    Some(CurvesParams {
        points: master.unwrap_or_else(|| vec![(0.0, 0.0), (255.0, 255.0)]),
        channels,
    })
}

/// Extracts a full-canvas 0..=255 mask weight map for an adjustment/fill layer,
/// combining user/real mask (density/feather/invert/background) and vector mask.
pub fn extract_full_mask(
    layer: &Layer<'_>,
    canvas_w: usize,
    canvas_h: usize,
) -> Vec<u8> {
    let n = canvas_w * canvas_h;
    let mut out = vec![255u8; n];
    if n == 0 {
        return out;
    }
    let rec = layer.record;
    let lm = rec.layer_mask();
    let mut params = MaskParams { background: 255, ..Default::default() };
    if let Some(m) = lm {
        params.disabled = m.flags & 2 != 0;
        params.invert = m.flags & 4 != 0;
        params.background = m.default_color;
        if let Some(p) = m.parameters {
            params.density = p.user_density;
            params.feather = p.user_feather;
        }
    }
    if !params.disabled {
        let mut full = vec![params.background; n];
        if let Some(Ok(m)) = layer.user_mask() {
            for my in 0..m.height as i32 {
                let dy = m.top + my;
                if dy < 0 || dy >= canvas_h as i32 { continue; }
                for mx in 0..m.width as i32 {
                    let dx = m.left + mx;
                    if dx < 0 || dx >= canvas_w as i32 { continue; }
                    full[dy as usize * canvas_w + dx as usize] =
                        m.data[my as usize * m.width as usize + mx as usize];
                }
            }
        }
        apply_mask_params(&mut full, canvas_w, canvas_h, &params);
        if params.invert {
            for v in &mut full { *v = 255 - *v; }
        }
        for i in 0..n {
            out[i] = ((out[i] as u32 * full[i] as u32) / 255) as u8;
        }
    }
    if let Some(block) = rec.block(b"vmsk").or_else(|| rec.block(b"vsms")) {
        use rust_motion_psd::path::VectorMaskBlock;
        if let Ok(vm) = VectorMaskBlock::from_bytes(&block.data) {
            if vm.flags & VectorMaskBlock::FLAG_DISABLED == 0 {
                let subs = vm.path.subpaths();
                if !subs.is_empty() || vm.path.initial_fill() {
                    let invert = vm.flags & VectorMaskBlock::FLAG_INVERT != 0;
                    let mut vmask = psd_composite::rasterize_vector_mask(
                        &subs, canvas_w, canvas_h, invert, vm.path.initial_fill(),
                    );
                    if let Some(p) = lm.and_then(|m| m.parameters) {
                        let vp = MaskParams {
                            density: p.vector_density, feather: p.vector_feather,
                            background: 0, ..Default::default()
                        };
                        apply_mask_params(&mut vmask, canvas_w, canvas_h, &vp);
                    }
                    for i in 0..n {
                        out[i] = ((out[i] as u32 * vmask[i] as u32) / 255) as u8;
                    }
                }
            }
        }
    }
    out
}

pub fn parse_adjustment_layer_data(
    layer: &Layer<'_>,
    canvas_w: usize,
    canvas_h: usize,
) -> Option<AdjustmentLayerData> {
    let spec = parse_adjustment(layer.record)?;
    let mask = extract_full_mask(layer, canvas_w, canvas_h);
    Some(AdjustmentLayerData { spec, mask })
}

use rust_motion_psd::descriptor::{Id, VersionedDescriptor};
use rust_motion_psd::TaggedBlock;

fn u16be(v: u16, out: &mut Vec<u8>) { out.extend_from_slice(&v.to_be_bytes()); }
fn i16be(v: f32, out: &mut Vec<u8>) { out.extend_from_slice(&(v.round() as i32).clamp(-32768, 32767).to_be_bytes()[2..]); }

fn desc_block_bytes(type_name: &str, root: Descriptor) -> Vec<u8> {
    let _ = type_name;
    let mut out = 1u32.to_be_bytes().to_vec();
    out.extend_from_slice(&VersionedDescriptor::new(root).to_bytes());
    out
}

fn rgb_color_desc(rgb: [f32; 3]) -> Descriptor {
    Descriptor::new("RGBC")
        .with("Rd  ", Value::Double((rgb[0] as f64 * 255.0).clamp(0.0, 255.0)))
        .with("Grn ", Value::Double((rgb[1] as f64 * 255.0).clamp(0.0, 255.0)))
        .with("Bl  ", Value::Double((rgb[2] as f64 * 255.0).clamp(0.0, 255.0)))
}

fn clean_curve_pts(pts: &[(f32, f32)]) -> Vec<(f32, f32)> {
    let mut v: Vec<(f32, f32)> = pts.iter()
        .map(|&(x, y)| (x.clamp(0.0, 255.0), y.clamp(0.0, 255.0)))
        .collect();
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    v.dedup_by(|a, b| (a.0 - b.0).abs() < 0.01);
    if v.len() < 2 { v = vec![(0.0, 0.0), (255.0, 255.0)]; }
    if v.len() > 64 {
        let last = v.len() - 1;
        v = (0..64).map(|i| v[i * last / 63]).collect();
    }
    v
}

/// 把标准 12 种调整图层参数编码为 PSD 原生 TaggedBlock（可由 parse_adjustment 与 PS 解析）。
/// 仅覆盖 12 种 PS 标准调整块。
pub fn adjustment_tag_blocks(spec: &AdjustmentSpec) -> Vec<TaggedBlock> {
    match spec {
        AdjustmentSpec::Invert => vec![TaggedBlock::new(*b"nvrt", vec![0u8; 4])],
        AdjustmentSpec::Levels(p) => {
            let mut d = Vec::with_capacity(292);
            u16be(2, &mut d);
            let write_rec = |d: &mut Vec<u8>, il: f32, ih: f32, ol: f32, ou: f32, gm: f32| {
                for v in [il.round() as u16, ih.round() as u16, ol.round() as u16, ou.round() as u16, (gm * 100.0).round().clamp(10.0, 999.0) as u16] {
                    u16be(v, d);
                }
            };
            write_rec(&mut d, p.in_lo, p.in_hi, p.out_lo, p.out_hi, p.gamma);
            for ch in 0..3 {
                match &p.channels[ch] {
                    Some(c) => write_rec(&mut d, c.in_lo, c.in_hi, c.out_lo, c.out_hi, c.gamma),
                    None => write_rec(&mut d, 0.0, 255.0, 0.0, 255.0, 1.0),
                }
            }
            for _ in 4..29 { write_rec(&mut d, 0.0, 255.0, 0.0, 255.0, 1.0); }
            vec![TaggedBlock::new(*b"levl", d)]
        }
        AdjustmentSpec::Curves(p) => {
            let master = clean_curve_pts(&p.points);
            let mut chan_mask: u32 = 1; // bit0 master
            let mut list: Vec<(usize, Vec<(f32, f32)>)> = vec![(0, master)];
            for c in 0..3 {
                if let Some(pts) = &p.channels[c] {
                    if !pts.is_empty() {
                        chan_mask |= 1u32 << (c + 1);
                        list.push((c + 1, clean_curve_pts(pts)));
                    }
                }
            }
            list.sort_by_key(|(id, _)| *id);
            let mut d = vec![0u8]; // is_map = 0 (点列模式)
            u16be(1, &mut d); // version 1
            d.extend_from_slice(&chan_mask.to_be_bytes());
            for (_, pts) in &list {
                u16be(pts.len() as u16, &mut d);
                for &(x, y) in pts {
                    u16be(y.round() as u16, &mut d);
                    u16be(x.round() as u16, &mut d);
                }
            }
            vec![TaggedBlock::new(*b"curv", d)]
        }
        AdjustmentSpec::HueSat(p) => {
            let mut d = Vec::with_capacity(100);
            u16be(2, &mut d);
            d.push(if p.colorize { 1 } else { 0 });
            d.push(0u8);
            let (ch, cs, cl) = if p.colorize {
                (p.hue, p.colorize_sat, p.lightness)
            } else {
                (p.hue, p.saturation, p.lightness)
            };
            for v in [ch, cs, cl, p.hue, p.saturation, p.lightness] { i16be(v, &mut d); }
            for b in &p.bands {
                for v in [b.bl, b.tl, b.tr, b.br, b.hue, b.saturation, b.lightness] { i16be(v, &mut d); }
            }
            vec![TaggedBlock::new(*b"hue2", d)]
        }
        AdjustmentSpec::BrightnessContrast(p) => {
            let mut out = Vec::new();
            if p.use_legacy {
                let mut d = Vec::with_capacity(4);
                u16be(p.brightness.round() as i16 as u16, &mut d);
                u16be(p.contrast.round() as i16 as u16, &mut d);
                out.push(TaggedBlock::new(*b"brit", d));
            } else {
                let root = Descriptor::new("CgEd")
                    .with("Brgh", Value::Double(p.brightness as f64))
                    .with("Cntr", Value::Double(p.contrast as f64))
                    .with("useLegacy", Value::Boolean(false));
                out.push(TaggedBlock::new(*b"CgEd", desc_block_bytes("CgEd", root)));
                let mut d = Vec::with_capacity(4);
                u16be(p.brightness.round() as i16 as u16, &mut d);
                u16be(p.contrast.round() as i16 as u16, &mut d);
                out.push(TaggedBlock::new(*b"brit", d));
            }
            out
        }
        AdjustmentSpec::Exposure(p) => {
            let mut d = Vec::with_capacity(14);
            u16be(1, &mut d);
            for v in [p.exposure, p.offset, p.gamma.max(0.1)] { d.extend_from_slice(&v.to_be_bytes()); }
            vec![TaggedBlock::new(*b"expA", d)]
        }
        AdjustmentSpec::BlackAndWhite(p) => {
            let root = Descriptor::new("blwh")
                .with("Rd  ", Value::Double(p.red as f64))
                .with("Yllw", Value::Double(p.yellow as f64))
                .with("Grn ", Value::Double(p.green as f64))
                .with("Cyn ", Value::Double(p.cyan as f64))
                .with("Bl  ", Value::Double(p.blue as f64))
                .with("Mgnt", Value::Double(p.magenta as f64))
                .with("useTint", Value::Boolean(p.use_tint))
                .with("tintColor", Value::Descriptor(Descriptor::new("RGBC")
                    .with("Rd  ", Value::Double((p.tint[0] as f64 * 255.0).clamp(0.0, 255.0)))
                    .with("Grn ", Value::Double((p.tint[1] as f64 * 255.0).clamp(0.0, 255.0)))
                    .with("Bl  ", Value::Double((p.tint[2] as f64 * 255.0).clamp(0.0, 255.0)))));
            vec![TaggedBlock::new(*b"blwh", desc_block_bytes("blwh", root))]
        }
        AdjustmentSpec::ColorBalance(p) => {
            let mut d = Vec::with_capacity(20);
            for v in [p.shadows[0], p.shadows[1], p.shadows[2], p.midtones[0], p.midtones[1], p.midtones[2], p.highlights[0], p.highlights[1], p.highlights[2]] {
                i16be(v, &mut d);
            }
            d.push(if p.preserve_luminosity { 1 } else { 0 });
            d.push(0u8);
            vec![TaggedBlock::new(*b"blnc", d)]
        }
        AdjustmentSpec::Vibrance(p) => {
            let root = Descriptor::new("vibA")
                .with("vibrance", Value::Double(p.vibrance as f64))
                .with("Strt", Value::Double(p.saturation as f64));
            vec![TaggedBlock::new(*b"vibA", desc_block_bytes("vibA", root))]
        }
        AdjustmentSpec::ChannelMixer(p) => {
            let mut d = Vec::with_capacity(44);
            u16be(1, &mut d);
            u16be(if p.monochrome { 1 } else { 0 }, &mut d);
            for row in 0..4usize {
                for col in 0..5usize {
                    let v = if row >= 3 || col == 3 {
                        0.0
                    } else if col == 4 {
                        p.constant[row]
                    } else {
                        p.rows[row][col]
                    };
                    i16be(v, &mut d);
                }
            }
            vec![TaggedBlock::new(*b"mixr", d)]
        }
        AdjustmentSpec::Posterize(lv) => {
            let mut d = Vec::with_capacity(2);
            u16be(lv.round().clamp(2.0, 255.0) as u16, &mut d);
            vec![TaggedBlock::new(*b"post", d)]
        }
        AdjustmentSpec::Threshold(lv) => {
            let mut d = Vec::with_capacity(2);
            u16be(lv.round().clamp(1.0, 255.0) as u16, &mut d);
            vec![TaggedBlock::new(*b"thrs", d)]
        }
    }
}

/// 纯色填充 `SoCo` 描述符块
pub fn solid_fill_block(rgb: [f32; 3]) -> TaggedBlock {
    let root = Descriptor::new("SoCo").with("Clr ", Value::Descriptor(rgb_color_desc(rgb)));
    TaggedBlock::new(*b"SoCo", desc_block_bytes("SoCo", root))
}

/// 渐变填充 `GdFl` 描述符块（与 parse_gradient_fill / render_gradient_rgba 格式对齐）
pub fn gradient_fill_block(spec: &GradientSpec) -> TaggedBlock {
    let type_val = match spec.kind {
        GradientKind::Linear => "Lnr ",
        GradientKind::Radial => "Rdl ",
        GradientKind::Angle => "Angl",
        GradientKind::Reflected => "Rflc",
        GradientKind::Diamond => "Dmnd",
    };
    let unit = |u: &[u8; 4], v: f32| Value::UnitFloat { unit: *u, value: v as f64 };
    let clr_stops: Vec<Value> = spec.stops.iter().map(|&(loc, rgb)| {
        Value::Descriptor(Descriptor::new("Cl  ")
            .with("Lctn", Value::Integer((loc.clamp(0.0, 1.0) * 4096.0).round() as i32))
            .with("Clr ", Value::Descriptor(rgb_color_desc(rgb))))
    }).collect();
    let default_op = [(0.0f32, 1.0f32), (1.0f32, 1.0f32)];
    let ops: &[(f32, f32)] = if spec.opacity.is_empty() { &default_op } else { &spec.opacity };
    let trn_stops: Vec<Value> = ops.iter().map(|&(loc, op)| {
        Value::Descriptor(Descriptor::new("Trn ")
            .with("Lctn", Value::Integer((loc.clamp(0.0, 1.0) * 4096.0).round() as i32))
            .with("Opct", unit(b"#Prc", op.clamp(0.0, 1.0) * 100.0)))
    }).collect();
    let grad_desc = Descriptor::new("Grd ")
        .with("Clrs", Value::List(clr_stops))
        .with("Trns", Value::List(trn_stops));
    let root = Descriptor::new("GdFl")
        .with("Type", Value::Enumerated { type_id: Id::new("GrdF"), value: Id::new(type_val) })
        .with("Angl", unit(b"#Ang", spec.angle))
        .with("Scl ", unit(b"#Prc", spec.scale * 100.0))
        .with("Rvs ", Value::Boolean(spec.reverse))
        .with("Ofst", Value::Descriptor(Descriptor::new("Ofst")
            .with("Hrzn", unit(b"#Prc", spec.offset_x * 100.0))
            .with("Vrtc", unit(b"#Prc", spec.offset_y * 100.0))))
        .with("Grad", Value::Descriptor(grad_desc));
    TaggedBlock::new(*b"GdFl", desc_block_bytes("GdFl", root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_motion_psd::descriptor::{Descriptor, Value, VersionedDescriptor};
    use rust_motion_psd::{LayerSpec, PixelData, PsdBuilder, TaggedBlock};

    fn parse_with_block(key: [u8; 4], data: Vec<u8>) -> Option<AdjustmentSpec> {
        let mut spec = LayerSpec::new("adj", 0, 0, 2, 2, PixelData::Rgba8(vec![255u8; 16]));
        spec.extra_blocks.push(TaggedBlock::new(key, data));
        let mut b = PsdBuilder::new(2, 2);
        b.push_layer(spec);
        let bytes = b.to_bytes().unwrap();
        let file = rust_motion_psd::PsdFile::from_bytes(&bytes).unwrap();
        parse_adjustment(&file.layer_info.as_ref().unwrap().layers[0])
    }

    fn desc_block2(root: Descriptor) -> Vec<u8> {
        let mut out = 1u32.to_be_bytes().to_vec();
        out.extend_from_slice(&VersionedDescriptor::new(root).to_bytes());
        out
    }

    #[test]
    fn modern_bc_and_hue2_bands_parse() {
        let cged = desc_block2(Descriptor::new("null")
            .with("Brgh", Value::Integer(35))
            .with("Cntr", Value::Integer(-20))
            .with("useLegacy", Value::Boolean(false)));
        let spec = parse_with_block(*b"CgEd", cged).unwrap();
        assert!(matches!(spec, AdjustmentSpec::BrightnessContrast(
            BrightnessContrastParams { brightness, contrast, use_legacy: false }
        ) if (brightness - 35.0).abs() < 1e-3 && (contrast + 20.0).abs() < 1e-3));

        // 2-byte version + 1 enable + 3h colorization + 3h master + 6 x 14-byte bands = 100 bytes.
        let mut hue = vec![0u8; 100];
        hue[0..2].copy_from_slice(&2u16.to_be_bytes());
        hue[2] = 0;
        hue[10..12].copy_from_slice(&10i16.to_be_bytes()); // master hue
        hue[12..14].copy_from_slice(&(-15i16).to_be_bytes()); // master saturation
        // First band: angles 315/345/15/45, hue 30, sat 20, lightness 10.
        for (i, v) in [315i16, 345, 15, 45, 30, 20, 10].iter().enumerate() {
            hue[16 + i * 2..18 + i * 2].copy_from_slice(&v.to_be_bytes());
        }
        let spec = parse_with_block(*b"hue2", hue).unwrap();
        match spec {
            AdjustmentSpec::HueSat(p) => {
                assert!((p.hue - 10.0).abs() < 1e-3);
                assert!((p.saturation + 15.0).abs() < 1e-3);
                assert!(!p.colorize);
                assert_eq!(p.bands.len(), 6);
                assert!((p.bands[0].hue - 30.0).abs() < 1e-3);
                assert!((p.bands[0].saturation - 20.0).abs() < 1e-3);
                assert!((p.bands[0].lightness - 10.0).abs() < 1e-3);
                assert_eq!(p.bands[0].bl, 315.0);
                assert_eq!(p.bands[0].br, 45.0);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bw_color_balance_vibrance_mixer_posterize_threshold_parse() {
        let blwh = desc_block2(Descriptor::new("null")
            .with("Rd  ", Value::Integer(55))
            .with("useTint", Value::Boolean(true)));
        assert!(matches!(
            parse_with_block(*b"blwh", blwh),
            Some(AdjustmentSpec::BlackAndWhite(p)) if (p.red - 55.0).abs() < 1e-3 && p.use_tint
        ));

        let mut blnc = vec![0u8; 19];
        for (i, v) in [10i16, -5, 20, -10, 15, 0, 30, -20, 5].iter().enumerate() {
            blnc[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
        }
        blnc[18] = 1;
        assert!(matches!(
            parse_with_block(*b"blnc", blnc),
            Some(AdjustmentSpec::ColorBalance(p)) if p.shadows[0] == 10.0 && p.midtones[1] == 15.0 && p.highlights[2] == 5.0 && p.preserve_luminosity
        ));

        let vib = desc_block2(Descriptor::new("null")
            .with("vibrance", Value::Integer(40))
            .with("Strt", Value::Integer(-10)));
        assert!(matches!(
            parse_with_block(*b"vibA", vib),
            Some(AdjustmentSpec::Vibrance(p)) if (p.vibrance - 40.0).abs() < 1e-3 && (p.saturation + 10.0).abs() < 1e-3
        ));

        let mut mixr = vec![0u8; 44];
        mixr[0..2].copy_from_slice(&1u16.to_be_bytes());
        mixr[4..6].copy_from_slice(&70i16.to_be_bytes()); // row 0, col R
        mixr[6..8].copy_from_slice(&30i16.to_be_bytes()); // row 0, col G
        assert!(matches!(
            parse_with_block(*b"mixr", mixr),
            Some(AdjustmentSpec::ChannelMixer(p)) if !p.monochrome && (p.rows[0][0] - 70.0).abs() < 1e-3 && (p.rows[0][1] - 30.0).abs() < 1e-3
        ));

        assert!(matches!(
            parse_with_block(*b"post", 8u16.to_be_bytes().to_vec()),
            Some(AdjustmentSpec::Posterize(v)) if (v - 8.0).abs() < 1e-3
        ));
        assert!(matches!(
            parse_with_block(*b"thrs", 128u16.to_be_bytes().to_vec()),
            Some(AdjustmentSpec::Threshold(v)) if (v - 128.0).abs() < 1e-3
        ));
    }

    #[test]
    fn curves_v4_non_map_parses_channels() {
        // is_map=0, version=4, count=2 (7-byte header); master (0,0)->(255,255), red (0,0)->(128,200).
        let mut d = vec![0u8, 0, 4, 0, 0, 0, 2];
        d.extend_from_slice(&2u16.to_be_bytes());
        d.extend_from_slice(&0u16.to_be_bytes()); // out 0
        d.extend_from_slice(&0u16.to_be_bytes()); // in 0
        d.extend_from_slice(&255u16.to_be_bytes()); // out 255
        d.extend_from_slice(&255u16.to_be_bytes()); // in 255
        d.extend_from_slice(&2u16.to_be_bytes());
        d.extend_from_slice(&0u16.to_be_bytes());
        d.extend_from_slice(&0u16.to_be_bytes());
        d.extend_from_slice(&200u16.to_be_bytes());
        d.extend_from_slice(&128u16.to_be_bytes());
        let spec = parse_with_block(*b"curv", d).unwrap();
        match spec {
            AdjustmentSpec::Curves(p) => {
                assert_eq!(p.points, vec![(0.0, 0.0), (255.0, 255.0)]);
                assert_eq!(p.channels[0], Some(vec![(0.0, 0.0), (128.0, 200.0)]));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn all_twelve_adjustment_blocks_round_trip_through_psd_parse() {
        let specs = vec![
            AdjustmentSpec::Invert,
            AdjustmentSpec::Levels(LevelsParams { in_lo: 8.0, in_hi: 246.0, gamma: 1.35, out_lo: 3.0, out_hi: 250.0, channels: [Some(LevelChannel { in_lo: 10.0, in_hi: 240.0, gamma: 0.9, out_lo: 5.0, out_hi: 240.0 }), None, Some(LevelChannel { in_lo: 20.0, in_hi: 250.0, gamma: 1.1, out_lo: 0.0, out_hi: 245.0 })] }),
            AdjustmentSpec::Curves(CurvesParams { points: vec![(0.0, 0.0), (64.0, 82.0), (190.0, 200.0), (255.0, 255.0)], channels: [None, Some(vec![(0.0, 5.0), (128.0, 140.0), (255.0, 255.0)]), None] }),
            AdjustmentSpec::HueSat(HueSatParams { hue: 25.0, saturation: -15.0, lightness: 10.0, colorize: false, colorize_sat: 25.0, bands: std::array::from_fn(|i| HueSatBand { bl: 330.0, tl: 350.0, tr: 10.0, br: 30.0, hue: (i as f32 - 2.0) * 4.0, saturation: 12.0, lightness: -5.0 }) }),
            AdjustmentSpec::HueSat(HueSatParams { hue: 210.0, saturation: 0.0, lightness: -8.0, colorize: true, colorize_sat: 45.0, bands: std::array::from_fn(|_| HueSatBand::default()) }),
            AdjustmentSpec::BrightnessContrast(BrightnessContrastParams { brightness: 32.0, contrast: -18.0, use_legacy: true }),
            AdjustmentSpec::BrightnessContrast(BrightnessContrastParams { brightness: -22.0, contrast: 41.0, use_legacy: false }),
            AdjustmentSpec::Exposure(ExposureParams { exposure: 1.25, offset: -0.12, gamma: 1.4 }),
            AdjustmentSpec::BlackAndWhite(BlackWhiteParams { red: 33.0, yellow: 55.0, green: 44.0, cyan: 61.0, blue: 19.0, magenta: 72.0, use_tint: true, tint: [0.88, 0.82, 0.70] }),
            AdjustmentSpec::ColorBalance(ColorBalanceParams { shadows: [12.0, -8.0, 20.0], midtones: [-15.0, 4.0, 18.0], highlights: [5.0, 0.0, -25.0], preserve_luminosity: false }),
            AdjustmentSpec::Vibrance(VibranceParams { vibrance: 42.0, saturation: -12.0 }),
            AdjustmentSpec::ChannelMixer(ChannelMixerParams { monochrome: false, rows: [[120.0, -10.0, 5.0], [0.0, 110.0, -5.0], [10.0, 20.0, 80.0]], constant: [3.0, -4.0, 6.0] }),
            AdjustmentSpec::Posterize(6.0),
            AdjustmentSpec::Threshold(135.0),
        ];
        for (k, spec) in specs.iter().enumerate() {
            let mut b = PsdBuilder::new(4, 4);
            let mut base = LayerSpec::new("底色", 0, 0, 4, 4, PixelData::Rgba8(vec![200u8; 64]));
            b.push_layer(base);
            let mut ls = LayerSpec::new(format!("adj{k}"), 0, 0, 1, 1, PixelData::Rgba8(vec![0u8; 4]));
            ls.extra_blocks = adjustment_tag_blocks(spec);
            assert!(!ls.extra_blocks.is_empty(), "标准调整类型必须生成 PSD 参数块: {spec:?}");
            b.push_layer(ls);
            b.composite(PixelData::Rgba8(vec![200u8; 64]));
            let bytes = b.to_bytes().unwrap();
            let file = rust_motion_psd::PsdFile::from_bytes(&bytes).unwrap();
            let rec = &file.layer_info.as_ref().unwrap().layers[1];
            let got = parse_adjustment(rec).unwrap_or_else(|| panic!("解析失败 #{k}: {spec:?}"));
            assert_adj_eq(&got, spec, k);
        }
    }

    fn assert_adj_eq(a: &AdjustmentSpec, b: &AdjustmentSpec, k: usize) {
        let close = |x: f32, y: f32| (x - y).abs() < 0.02;
        match (a, b) {
            (AdjustmentSpec::Invert, AdjustmentSpec::Invert) => {}
            (AdjustmentSpec::Posterize(x), AdjustmentSpec::Posterize(y)) | (AdjustmentSpec::Threshold(x), AdjustmentSpec::Threshold(y)) => assert!(close(*x, *y), "#{k} lv {x} vs {y}"),
            (AdjustmentSpec::Levels(x), AdjustmentSpec::Levels(y)) => {
                assert!(close(x.in_lo, y.in_lo) && close(x.in_hi, y.in_hi) && close(x.gamma, y.gamma) && close(x.out_lo, y.out_lo) && close(x.out_hi, y.out_hi), "#{k} levels master mismatch {x:?} vs {y:?}");
                for c in 0..3 { assert_eq!(x.channels[c].is_some(), y.channels[c].is_some(), "#{k} levels ch {c}"); }
            }
            (AdjustmentSpec::Curves(x), AdjustmentSpec::Curves(y)) => {
                assert_eq!(x.points.len(), y.points.len(), "#{k} curves pts");
                assert_eq!(x.channels[1].is_some(), y.channels[1].is_some());
            }
            (AdjustmentSpec::HueSat(x), AdjustmentSpec::HueSat(y)) => {
                assert_eq!(x.colorize, y.colorize);
                assert!(close(x.hue, y.hue) && close(x.lightness, y.lightness), "#{k} huesat master {x:?} vs {y:?}");
                if x.colorize { assert!(close(x.colorize_sat, y.colorize_sat)); }
                else { assert!(close(x.saturation, y.saturation)); }
            }
            (AdjustmentSpec::BrightnessContrast(x), AdjustmentSpec::BrightnessContrast(y)) => {
                assert!(close(x.brightness, y.brightness) && close(x.contrast, y.contrast) && x.use_legacy == y.use_legacy);
            }
            (AdjustmentSpec::Exposure(x), AdjustmentSpec::Exposure(y)) => assert!(close(x.exposure, y.exposure) && close(x.offset, y.offset) && close(x.gamma, y.gamma)),
            (AdjustmentSpec::BlackAndWhite(x), AdjustmentSpec::BlackAndWhite(y)) => {
                assert!(close(x.red, y.red) && close(x.magenta, y.magenta) && x.use_tint == y.use_tint);
                if x.use_tint { assert!(close(x.tint[0], y.tint[0]) && close(x.tint[2], y.tint[2])); }
            }
            (AdjustmentSpec::ColorBalance(x), AdjustmentSpec::ColorBalance(y)) => {
                assert!(close(x.midtones[2], y.midtones[2]) && close(x.highlights[2], y.highlights[2]) && x.preserve_luminosity == y.preserve_luminosity);
            }
            (AdjustmentSpec::Vibrance(x), AdjustmentSpec::Vibrance(y)) => assert!(close(x.vibrance, y.vibrance) && close(x.saturation, y.saturation)),
            (AdjustmentSpec::ChannelMixer(x), AdjustmentSpec::ChannelMixer(y)) => assert!(x.monochrome == y.monochrome && close(x.rows[0][0], y.rows[0][0]) && close(x.constant[2], y.constant[2])),
            other => panic!("#{k} variant mismatch: {other:?}"),
        }
    }

    #[test]
    fn solid_and_gradient_fill_blocks_round_trip() {
        let mut b = PsdBuilder::new(4, 4);
        let mut s1 = LayerSpec::new("纯色", 0, 0, 4, 4, PixelData::Rgba8(vec![128u8; 64]));
        s1.extra_blocks.push(solid_fill_block([0.8, 0.3, 0.1]));
        b.push_layer(s1);
        let gs = GradientSpec {
            kind: GradientKind::Radial, angle: 32.0, scale: 1.5, reverse: true, offset_x: 0.1, offset_y: -0.2,
            stops: vec![(0.0, [1.0, 0.2, 0.1]), (0.5, [0.2, 0.8, 0.3]), (1.0, [0.05, 0.1, 0.4])],
            opacity: vec![(0.0, 1.0), (0.5, 0.4), (1.0, 0.0)],
        };
        let mut s2 = LayerSpec::new("渐变", 0, 0, 4, 4, PixelData::Rgba8(vec![100u8; 64]));
        s2.extra_blocks.push(gradient_fill_block(&gs));
        b.push_layer(s2);
        b.composite(PixelData::Rgba8(vec![128u8; 64]));
        let bytes = b.to_bytes().unwrap();
        let file = rust_motion_psd::PsdFile::from_bytes(&bytes).unwrap();
        let l0 = &file.layer_info.as_ref().unwrap().layers[0];
        let c = parse_solid_fill(l0).unwrap();
        assert!((c[0] - 0.8).abs() < 0.01 && (c[1] - 0.3).abs() < 0.01, "{c:?}");
        let l1 = &file.layer_info.as_ref().unwrap().layers[1];
        let g2 = parse_gradient_fill(l1).expect("GdFl 块应可解析");
        assert_eq!(g2.kind, GradientKind::Radial);
        assert!((g2.angle - 32.0).abs() < 0.01 && (g2.scale - 1.5).abs() < 0.01 && g2.reverse);
        assert_eq!(g2.stops.len(), 3);
        assert!((g2.stops[1].1[1] - 0.8).abs() < 0.01, "中间色标绿色通道保持: {:?}", g2.stops);
        assert_eq!(g2.opacity.len(), 3);
        assert!((g2.opacity[1].1 - 0.4).abs() < 0.01 && (g2.opacity[2].1 - 0.0).abs() < 0.01);
    }
}
