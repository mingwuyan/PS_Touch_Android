//! `lfx2` / `lfxs` / `lmfx` ActionDescriptor -> `psd_composite::LayerEffects`.
//!
//! Layout of the block payload follows Photoshop's `DescriptorBlock2`:
//! `u32 version` + `u32 data_version (16)` + descriptor body (padded).
//! Keys and defaults mirror `psd-tools/api/effects.py`.

use rust_motion_psd::descriptor::{Descriptor, Value, VersionedDescriptor};
use rust_motion_psd::{BlendMode, LayerRecord};
use rust_motion_psd::resources::ResourceData;

use psd_composite::effects::{
    BevelSpec, ColorOverlaySpec, GradientOverlaySpec, GlowSpec, LayerEffects, PatternOverlaySpec,
    SatinSpec, ShadowSpec, StrokeFill, StrokePosition, StrokeSpec,
};
use psd_composite::paint::PatternTile;
use std::collections::HashMap;

pub struct ParsedEffects {
    pub effects: LayerEffects,
    /// Enabled sub-effects that could not be resolved (e.g. missing pattern
    /// definition in the document).
    pub skipped: usize,
}

pub fn global_angle_of(file: &rust_motion_psd::PsdFile) -> f32 {
    file.resource(1037)
        .and_then(|r| r.parsed())
        .and_then(|r| r.ok())
        .and_then(|data| match data {
            ResourceData::GlobalAngle(a) => Some(a as f32),
            _ => None,
        })
        .unwrap_or(120.0)
}

pub fn parse_layer_effects(
    rec: &LayerRecord,
    global_angle: f32,
    patterns: &HashMap<String, PatternTile>,
    layer_left: i32,
    layer_top: i32,
) -> ParsedEffects {
    let mut out = ParsedEffects {
        effects: LayerEffects::default(),
        skipped: 0,
    };
    let block = rec
        .block(b"lfx2")
        .or_else(|| rec.block(b"lfxs"))
        .or_else(|| rec.block(b"lmfx"));
    let Some(block) = block else {
        return out;
    };
    let Some(root) = parse_root_descriptor(&block.data) else {
        return out;
    };
    if !boolean(&root, "masterFXSwitch", true) {
        return out;
    }

    let scale = (num(&root, "Scl ", 100.0) / 100.0).clamp(0.0, 100.0) as f32;
    let angle_of = |d: &Descriptor| -> f32 {
        if boolean(d, "uglg", false) {
            global_angle
        } else {
            num(d, "lagl", global_angle as f64) as f32
        }
    };

    for d in active_items(&root, "DrSh", "dropShadowMulti") {
        out.effects.drop_shadows.push(ShadowSpec {
            color: color_of(d, [0.0, 0.0, 0.0]),
            mode: blend_of(d, psd_composite::MULTIPLY),
            opacity: opacity_of(d),
            distance: (num(d, "Dstn", 0.0) as f32) * scale,
            angle: angle_of(d),
            size: (blur_size(d) as f32) * scale,
            spread: num(d, "Ckmt", 0.0) as f32,
            layer_conceals: boolean(d, "layerConceals", true),
        });
    }

    for d in active_items(&root, "IrSh", "innerShadowMulti") {
        out.effects.inner_shadows.push(ShadowSpec {
            color: color_of(d, [0.0, 0.0, 0.0]),
            mode: blend_of(d, psd_composite::MULTIPLY),
            opacity: opacity_of(d),
            distance: (num(d, "Dstn", 0.0) as f32) * scale,
            angle: angle_of(d),
            size: (blur_size(d) as f32) * scale,
            spread: num(d, "Ckmt", 0.0) as f32,
            layer_conceals: false,
        });
    }

    for d in single_items(&root, "OrGl") {
        out.effects.outer_glows.push(GlowSpec {
            color: color_of(d, [1.0, 1.0, 1.0]),
            mode: blend_of(d, psd_composite::SCREEN),
            opacity: opacity_of(d),
            size: (blur_size(d) as f32) * scale,
            spread: num(d, "Ckmt", 0.0) as f32,
            range: range_of(d),
            precise: enum_is(d, "GlwT", b"PrBL"),
            from_center: false,
        });
    }

    for d in single_items(&root, "IrGl") {
        out.effects.inner_glows.push(GlowSpec {
            color: color_of(d, [1.0, 1.0, 1.0]),
            mode: blend_of(d, psd_composite::SCREEN),
            opacity: opacity_of(d),
            size: (blur_size(d) as f32) * scale,
            spread: num(d, "Ckmt", 0.0) as f32,
            range: range_of(d),
            precise: enum_is(d, "GlwT", b"PrBL"),
            from_center: enum_is(d, "glwS", b"SrcC"),
        });
    }

    for d in active_items(&root, "SoFi", "solidFillMulti") {
        out.effects.color_overlays.push(ColorOverlaySpec {
            color: color_of(d, [0.0, 0.0, 0.0]),
            mode: blend_of(d, psd_composite::NORMAL),
            opacity: opacity_of(d),
        });
    }

    for d in active_items(&root, "FrFX", "frameFXMulti") {
        let paint = enum_bytes(d, "PntT");
        let position = match enum_bytes(d, "Styl") {
            Some(b"InsF") => StrokePosition::Inside,
            Some(b"CtrF") => StrokePosition::Center,
            _ => StrokePosition::Outside,
        };
        let size = num(d, "Sz  ", num(d, "Size", 0.0)) as f32 * scale;
        let fill = match paint {
            None | Some(b"SClr") => StrokeFill::Solid,
            Some(b"GrFl") => StrokeFill::Gradient(crate::psd_adjust::parse_gradient_desc(d)),
            Some(b"Ptrn") => {
                let linked = if boolean(d, "Lnkd", boolean(d, "Algn", true)) {
                    (layer_left as f32, layer_top as f32)
                } else {
                    (0.0, 0.0)
                };
                match crate::psd_adjust::pattern_tile_of(d, patterns, "Lnkd", linked) {
                    Some(p) => StrokeFill::Pattern(p),
                    None => {
                        out.skipped += 1;
                        continue;
                    }
                }
            }
            Some(_) => {
                out.skipped += 1;
                continue;
            }
        };
        out.effects.strokes.push(StrokeSpec {
            color: color_of(d, [0.0, 0.0, 0.0]),
            mode: blend_of(d, psd_composite::NORMAL),
            opacity: opacity_of(d),
            size,
            position,
            fill,
        });
    }

    for d in active_items(&root, "GrFl", "gradientFillMulti") {
        out.effects.gradient_overlays.push(GradientOverlaySpec {
            gradient: crate::psd_adjust::parse_gradient_desc(d),
            mode: blend_of(d, psd_composite::NORMAL),
            opacity: opacity_of(d),
        });
    }
    // Pattern overlay uses the single `patternFill` key (also accept a list or multi key).
    for d in pattern_overlay_items(&root) {
        match crate::psd_adjust::pattern_tile_of(d, patterns, "Algn", (layer_left as f32, layer_top as f32)) {
            Some(p) => out.effects.pattern_overlays.push(PatternOverlaySpec {
                pattern: p,
                mode: blend_of(d, psd_composite::NORMAL),
                opacity: opacity_of(d),
            }),
            None => out.skipped += 1,
        }
    }
    // Bevel & emboss (`ebbl`) and Satin (`ChFX`) — rendered with geometric
    // approximations (psd-tools itself does not paint these two).
    for d in single_items(&root, "ebbl") {
        let angle = if boolean(d, "uglg", false) {
            global_angle
        } else {
            num(d, "lagl", 120.0) as f32
        };
        out.effects.bevels.push(BevelSpec {
            angle,
            altitude: num(d, "Lald", 30.0) as f32,
            size: (blur_size(d) as f32 * scale).max(0.0),
            soften: num(d, "Sftn", 0.0) as f32 * scale,
            depth: {
                let s = num(d, "srgR", 100.0) as f32;
                if s <= 0.0 { 100.0 } else { s }
            },
            highlight_color: color_in(d, "hglC", [1.0, 1.0, 1.0]),
            highlight_mode: enum_bytes(d, "hglM").map(desc_blend_index).unwrap_or(psd_composite::NORMAL),
            highlight_opacity: (num(d, "hglO", 50.0) / 100.0).clamp(0.0, 1.0) as f32,
            shadow_color: color_in(d, "sdwC", [0.0, 0.0, 0.0]),
            shadow_mode: enum_bytes(d, "sdwM").map(desc_blend_index).unwrap_or(psd_composite::MULTIPLY),
            shadow_opacity: (num(d, "sdwO", 50.0) / 100.0).clamp(0.0, 1.0) as f32,
        });
    }
    for d in single_items(&root, "ChFX") {
        out.effects.satins.push(SatinSpec {
            color: color_of(d, [0.5, 0.5, 0.5]),
            mode: blend_of(d, psd_composite::MULTIPLY),
            opacity: opacity_of(d),
            angle: num(d, "lagl", num(d, "Angl", 120.0)) as f32,
            distance: num(d, "Dstn", 10.0) as f32 * scale,
            size: (blur_size(d) as f32 * scale).max(1.0),
        });
    }

    out
}

fn pattern_overlay_items<'a>(root: &'a Descriptor) -> Vec<&'a Descriptor> {
    if let Some(Value::List(list)) = root.get("patternFillMulti") {
        let v: Vec<&Descriptor> = list.iter().filter_map(active_desc).collect();
        if !v.is_empty() {
            return v;
        }
    }
    single_items(root, "patternFill")
}

fn color_in(d: &Descriptor, key: &str, default: [f32; 3]) -> [f32; 3] {
    if let Some(Value::Descriptor(cd)) = d.get(key) {
        return [
            (num(cd, "Rd  ", default[0] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
            (num(cd, "Grn ", default[1] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
            (num(cd, "Bl  ", default[2] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
        ];
    }
    default
}

pub(crate) fn parse_root_descriptor(data: &[u8]) -> Option<Descriptor> {
    // Standard DescriptorBlock2: [u32 version][u32 data_version=16][body...].
    if data.len() > 8 {
        if let Ok((v, _)) = VersionedDescriptor::parse_prefix(&data[4..]) {
            return Some(v.descriptor);
        }
        if let Ok(d) = Descriptor::from_bytes(&data[8..]) {
            return Some(d);
        }
    }
    // Fallback: single u32 version header (DescriptorBlock style).
    if let Ok((v, _)) = VersionedDescriptor::parse_prefix(data) {
        return Some(v.descriptor);
    }
    Descriptor::from_bytes(data).ok()
}

fn active_desc(v: &Value) -> Option<&Descriptor> {
    let Value::Descriptor(d) = v else {
        return None;
    };
    // psd-tools: an item is listed when present or enabled; Photoshop draws it
    // when enabled (`enab`). Some files omit `enab` and rely on `present`.
    let listed = boolean(d, "present", false) || boolean(d, "enab", false);
    let enabled = boolean(d, "enab", boolean(d, "present", false));
    if listed && enabled {
        Some(d)
    } else {
        None
    }
}

fn active_items<'a>(d: &'a Descriptor, single: &str, multi: &str) -> Vec<&'a Descriptor> {
    if !multi.is_empty() {
        if let Some(Value::List(list)) = d.get(multi) {
            // A multi list (even empty) supersedes the legacy single key.
            return list.iter().filter_map(active_desc).collect();
        }
    }
    single_items(d, single)
}

fn single_items<'a>(d: &'a Descriptor, key: &str) -> Vec<&'a Descriptor> {
    match d.get(key) {
        Some(Value::List(list)) => list.iter().filter_map(active_desc).collect(),
        Some(v) => active_desc(v).into_iter().collect(),
        None => Vec::new(),
    }
}

pub(crate) fn num(d: &Descriptor, key: &str, default: f64) -> f64 {
    match d.get(key) {
        Some(Value::Double(v)) => *v,
        Some(Value::UnitFloat { value, .. }) => *value,
        Some(Value::Integer(v)) => f64::from(*v),
        Some(Value::LargeInteger(v)) => *v as f64,
        _ => default,
    }
}

fn blur_size(d: &Descriptor) -> f64 {
    if d.get("blur").is_some() {
        num(d, "blur", 0.0)
    } else {
        num(d, "Blr ", 0.0)
    }
}

fn range_of(d: &Descriptor) -> f32 {
    let v = num(d, "Inpr", 50.0);
    (if v <= 0.0 { 50.0 } else { v }) as f32
}

pub(crate) fn boolean(d: &Descriptor, key: &str, default: bool) -> bool {
    match d.get(key) {
        Some(Value::Boolean(b)) => *b,
        _ => default,
    }
}

fn opacity_of(d: &Descriptor) -> f32 {
    (num(d, "Opct", 100.0) / 100.0).clamp(0.0, 1.0) as f32
}

pub(crate) fn enum_bytes<'a>(d: &'a Descriptor, key: &str) -> Option<&'a [u8]> {
    match d.get(key) {
        Some(Value::Enumerated { value, .. }) => Some(value.as_bytes()),
        _ => None,
    }
}

fn enum_is(d: &Descriptor, key: &str, want: &[u8]) -> bool {
    enum_bytes(d, key) == Some(want)
}

pub(crate) fn color_of(d: &Descriptor, default: [f32; 3]) -> [f32; 3] {
    if let Some(Value::Descriptor(cd)) = d.get("Clr ") {
        return [
            (num(cd, "Rd  ", default[0] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
            (num(cd, "Grn ", default[1] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
            (num(cd, "Bl  ", default[2] as f64 * 255.0) / 255.0).clamp(0.0, 1.0) as f32,
        ];
    }
    default
}

/// Maps a descriptor `Md  ` enum value (`Nrml`, `Mltp`, `Scrn`, ...) or a raw
/// 4-byte PSD blend key to `psd-composite` blend indices.
pub fn desc_blend_index(code: &[u8]) -> usize {
    use psd_composite as pc;
    match code {
        b"Nrml" | b"norm" | b"normal" => pc::NORMAL,
        b"Dslv" => pc::NORMAL, // Dissolve falls back to Normal (as in psd-tools).
        b"Drkn" | b"dark" => pc::DARKEN,
        b"Mltp" | b"mul " => pc::MULTIPLY,
        b"Lghn" | b"lite" => pc::LIGHTEN,
        b"Scrn" | b"scrn" => pc::SCREEN,
        b"Add " | b"lddg" | b"linearDodge" => pc::LINEAR_DODGE,
        b"Ovrl" | b"over" => pc::OVERLAY,
        b"Dfrn" | b"diff" => pc::DIFFERENCE,
        b"Sbtr" | b"blendSubtraction" => pc::SUBTRACT,
        b"CBrn" => pc::COLOR_BURN,
        b"CDdg" => pc::COLOR_DODGE,
        b"SftL" => pc::SOFT_LIGHT,
        b"HrdL" => pc::HARD_LIGHT,
        b"vividLight" => pc::VIVID_LIGHT,
        b"linearLight" => pc::LINEAR_LIGHT,
        b"pinLight" => pc::PIN_LIGHT,
        b"hardMix" => pc::HARD_MIX,
        b"linearBurn" => pc::LINEAR_BURN,
        b"darkerColor" => pc::DARKER_COLOR,
        b"lighterColor" => pc::LIGHTER_COLOR,
        b"Xclu" => pc::EXCLUSION,
        b"blendDivide" => pc::DIVIDE,
        b"H   " => pc::HUE,
        b"Strt" => pc::SATURATION,
        b"Clr " => pc::COLOR,
        b"Lmns" => pc::LUMINOSITY,
        [a, b, c, e] => crate::psd::blend_to_index(BlendMode::from_key([*a, *b, *c, *e])),
        _ => pc::NORMAL,
    }
}

fn blend_of(d: &Descriptor, default: usize) -> usize {
    enum_bytes(d, "Md  ")
        .map(desc_blend_index)
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(v: f64) -> Value {
        Value::UnitFloat { unit: *b"#Pxl", value: v }
    }
    fn percent(v: f64) -> Value {
        Value::UnitFloat { unit: *b"#Prc", value: v }
    }
    fn en(s: &str) -> Value {
        Value::Enumerated {
            type_id: rust_motion_psd::descriptor::Id::new("enum"),
            value: rust_motion_psd::descriptor::Id::new(s),
        }
    }
    fn rgb(r: f64, g: f64, b: f64) -> Value {
        Value::Descriptor(
            Descriptor::new("RGBC")
                .with("Rd  ", Value::Double(r))
                .with("Grn ", Value::Double(g))
                .with("Bl  ", Value::Double(b)),
        )
    }

    #[test]
    fn descriptor_block2_header_and_effect_keys_parse() {
        let ds = Descriptor::new("DrSh")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("Md  ", en("Mltp"))
            .with("Clr ", rgb(10.0, 20.0, 30.0))
            .with("Opct", percent(75.0))
            .with("Dstn", unit(12.0))
            .with("lagl", unit(180.0))
            .with("blur", unit(8.0))
            .with("Ckmt", percent(10.0));
        // Also include a disabled inner shadow: must not be emitted.
        let irs = Descriptor::new("IrSh")
            .with("enab", Value::Boolean(false))
            .with("present", Value::Boolean(false));
        let root = Descriptor::new("null")
            .with("Scl ", percent(200.0))
            .with("masterFXSwitch", Value::Boolean(true))
            .with("dropShadowMulti", Value::List(vec![Value::Descriptor(ds)]))
            .with("IrSh", Value::Descriptor(irs))
            .with("OrGl", Value::Descriptor(
                Descriptor::new("OrGl")
                    .with("enab", Value::Boolean(true))
                    .with("Md  ", en("Scrn"))
                    .with("blur", unit(10.0))
                    .with("Inpr", percent(60.0)),
            ));
        let mut bytes = 1u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&VersionedDescriptor::new(root).to_bytes());
        let rec = make_record_with_lfx2(bytes);
        let parsed = parse_layer_effects(&rec, 120.0, &std::collections::HashMap::new(), 0, 0);
        assert_eq!(parsed.effects.drop_shadows.len(), 1);
        assert!(parsed.effects.inner_shadows.is_empty());
        let s = &parsed.effects.drop_shadows[0];
        assert_eq!(s.mode, psd_composite::MULTIPLY);
        assert!((s.opacity - 0.75).abs() < 1e-6);
        assert!((s.distance - 24.0).abs() < 1e-4, "distance scaled by 200%: {}", s.distance);
        assert!((s.size - 16.0).abs() < 1e-4, "blur size scaled by 200%: {}", s.size);
        assert_eq!(s.angle, 180.0, "local lagl used when uglg is false/absent");
    }

    #[test]
    fn master_switch_off_disables_all() {
        let ds = Descriptor::new("DrSh").with("enab", Value::Boolean(true));
        let root = Descriptor::new("null")
            .with("masterFXSwitch", Value::Boolean(false))
            .with("DrSh", Value::Descriptor(ds));
        let mut bytes = 1u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&VersionedDescriptor::new(root).to_bytes());
        let rec = make_record_with_lfx2(bytes);
        assert!(parse_layer_effects(&rec, 90.0, &std::collections::HashMap::new(), 0, 0).effects.is_empty());
    }

    #[test]
    fn new_effect_keys_parse_gradient_pattern_bevel_satin() {
        use rust_motion_psd::descriptor::UnicodeString;
        use psd_composite::effects::StrokeFill;
        let gradient = Descriptor::new("GrFl")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("Type", en("Rdl "))
            .with("Angl", unit(45.0))
            .with("Scl ", percent(150.0))
            .with("Rvs ", Value::Boolean(true))
            .with("Grad", Value::Descriptor(
                Descriptor::new("Grdn")
                    .with("Clrs", Value::List(vec![
                        Value::Descriptor(Descriptor::new("Clrt")
                            .with("Lctn", Value::Integer(0))
                            .with("Clr ", rgb(255.0, 0.0, 0.0))),
                        Value::Descriptor(Descriptor::new("Clrt")
                            .with("Lctn", Value::Integer(4096))
                            .with("Clr ", rgb(0.0, 0.0, 255.0))),
                    ])),
            ));
        let pattern_ref = Descriptor::new("Ptrn")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("Ptrn", Value::Descriptor(
                Descriptor::new("Ptrn").with("Idnt", Value::Text(UnicodeString::new_nul("pat1")))))
            .with("Scl ", percent(200.0))
            .with("Algn", Value::Boolean(true));
        let stroke_grad = Descriptor::new("FrFX")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("PntT", en("GrFl"))
            .with("Type", en("Rdl "))
            .with("Angl", unit(45.0))
            .with("Sz  ", unit(5.0))
            .with("Styl", en("OutF"));
        let stroke_pat = Descriptor::new("FrFX")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("PntT", en("Ptrn"))
            .with("Ptrn", Value::Descriptor(
                Descriptor::new("Ptrn").with("Idnt", Value::Text(UnicodeString::new_nul("pat1")))))
            .with("Lnkd", Value::Boolean(true))
            .with("Sz  ", unit(3.0));
        let bevel = Descriptor::new("ebbl")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("lagl", unit(120.0))
            .with("Lald", unit(30.0))
            .with("blur", unit(6.0))
            .with("hglO", percent(80.0))
            .with("sdwO", percent(60.0));
        let satin = Descriptor::new("ChFX")
            .with("enab", Value::Boolean(true))
            .with("present", Value::Boolean(true))
            .with("Clr ", rgb(255.0, 255.0, 255.0))
            .with("Opct", percent(40.0))
            .with("lagl", unit(45.0))
            .with("Dstn", unit(12.0));
        let root = Descriptor::new("null")
            .with("GrFl", Value::Descriptor(gradient))
            .with("patternFill", Value::Descriptor(pattern_ref.clone()))
            .with("frameFXMulti", Value::List(vec![
                Value::Descriptor(stroke_grad),
                Value::Descriptor(stroke_pat),
            ]))
            .with("ebbl", Value::Descriptor(bevel))
            .with("ChFX", Value::Descriptor(satin));
        let mut bytes = 1u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&VersionedDescriptor::new(root).to_bytes());
        let rec = make_record_with_lfx2(bytes);
        let mut patterns = std::collections::HashMap::new();
        patterns.insert("pat1".into(), psd_composite::paint::PatternTile {
            width: 2, height: 2, rgba: vec![255u8; 16], scale: 1.0,
            angle: 0.0, offset_x: 0.0, offset_y: 0.0,
        });
        let parsed = parse_layer_effects(&rec, 90.0, &patterns, 10, 20);
        assert_eq!(parsed.skipped, 0, "{:?}", parsed.effects);
        let fx = parsed.effects;
        assert_eq!(fx.gradient_overlays.len(), 1);
        let g = &fx.gradient_overlays[0];
        assert_eq!(g.gradient.kind, psd_composite::paint::GradientKind::Radial);
        assert!((g.gradient.angle - 45.0).abs() < 1e-3);
        assert!((g.gradient.scale - 1.5).abs() < 1e-3);
        assert!(g.gradient.reverse);
        assert_eq!(g.gradient.stops.len(), 2);
        assert_eq!(fx.pattern_overlays.len(), 1);
        assert!((fx.pattern_overlays[0].pattern.scale - 2.0).abs() < 1e-3);
        assert_eq!(fx.strokes.len(), 2);
        assert!(matches!(fx.strokes[0].fill, StrokeFill::Gradient(_)));
        assert!(matches!(fx.strokes[1].fill, StrokeFill::Pattern(_)));
        if let StrokeFill::Pattern(ref p) = fx.strokes[1].fill {
            assert!((p.offset_x - 10.0).abs() < 1e-3, "linked pattern anchored at layer bbox");
        }
        assert_eq!(fx.bevels.len(), 1);
        assert!((fx.bevels[0].highlight_opacity - 0.8).abs() < 1e-3);
        assert_eq!(fx.satins.len(), 1);
        assert!((fx.satins[0].opacity - 0.4).abs() < 1e-3);
    }

    fn make_record_with_lfx2(data: Vec<u8>) -> LayerRecord {
        // Build a tiny valid PSD via PsdBuilder and re-parse it to obtain a
        // real LayerRecord carrying our lfx2 block.
        use rust_motion_psd::{LayerSpec, PixelData, PsdBuilder, TaggedBlock};
        let mut spec = LayerSpec::new("fx", 0, 0, 2, 2, PixelData::Rgba8(vec![255u8; 16]));
        let blk = TaggedBlock::new(*b"lfx2", data);
        spec.extra_blocks.push(blk);
        let mut b = PsdBuilder::new(2, 2);
        b.push_layer(spec);
        let bytes = b.to_bytes().unwrap();
        // Leak-free lifetime is unnecessary in tests if we extract raw block
        // through a helper that returns owned record clone; LayerRecord: Clone.
        let file = rust_motion_psd::PsdFile::from_bytes(&bytes).unwrap();
        file.layer_info.as_ref().unwrap().layers[0].clone()
    }

}
