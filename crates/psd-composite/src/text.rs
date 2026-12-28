//! Photoshop text layer (`TySh` + PostScript-like `EngineData`) decoding/encoding.
//!
//! Decoding follows `ag-psd` (`text.ts` / `engineData.ts`): `TySh` stores version 1,
//! a 6-double affine transform, text version 50, a versioned text descriptor,
//! version 1 warp descriptor and 4 box floats. `Editor.Text` / `Txt ` hold the
//! string; `EngineData` holds font/size/fill/tracking/leading and justification.
//!
//! Encoding writes a Photoshop-compatible `TySh` block (fresh EngineData with a
//! trailing CR and one style/paragraph run) that is embedded alongside the
//! layer's rasterized pixel cache, so Photoshop recognizes a live text layer
//! while always having pixels ready to display.

use rust_motion_psd::descriptor::{Descriptor, Id, UnicodeString, Value, VersionedDescriptor};
use std::collections::BTreeMap;

/// One styled character span within a text layer. Offsets are UTF-16 code unit
/// positions into `TextLayerData::text` / `TextExportData::text` (Photoshop's
/// `RunLengthArray` uses UTF-16 units).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TextStyleRun {
    pub start: usize,
    pub end: usize,
    pub font_size: f32,
    pub color: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub letter_spacing: f32,
    pub line_spacing: f32,
}

/// Uniform (first-run) text parameters in document pixel units.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TextLayerData {
    /// Line breaks normalized to `\n` (Photoshop trailing CR removed).
    pub text: String,
    pub font_name: String,
    /// Effective font size in document pixels (local FontSize × transform scale).
    pub font_size: f32,
    pub color: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    /// App alignment: 0 = left, 1 = center, 2 = right.
    pub align: u8,
    pub line_spacing: f32,
    /// Em multiple (PSD Tracking / 1000).
    pub letter_spacing: f32,
    /// Paragraph box wrap width in document px (0 for point text).
    pub wrap_w: f32,
    /// Estimated top-left anchor of the app's re-rasterized text bitmap.
    pub anchor: [f32; 2],
    /// Additional styled spans when the layer has multiple `StyleRun` entries.
    /// Empty means one uniform style described by the fields above.
    pub runs: Vec<TextStyleRun>,
}

/// Parameters for writing a `TySh` block on export.
#[derive(Debug, Clone, PartialEq)]
pub struct TextExportData {
    pub text: String,
    pub font_size: f32,
    pub color: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub align: u8,
    pub line_spacing: f32,
    pub letter_spacing: f32,
    pub wrap_w: f32,
    /// Top-left anchor of the text bitmap in document pixels.
    pub pos: [f32; 2],
    pub font_name: String,
    /// Per-span styles to write into multiple `StyleRun.RunArray` entries.
    /// Empty means one uniform style described by the fields above.
    pub runs: Vec<TextStyleRun>,
}

// ───────────────────────────── EngineData parser ─────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum EngineValue {
    Dict(BTreeMap<String, EngineValue>),
    Array(Vec<EngineValue>),
    Str(String),
    Num(f64),
    Bool(bool),
    Name(String),
    Null,
}

impl EngineValue {
    pub fn get(&self, key: &str) -> Option<&EngineValue> {
        match self {
            EngineValue::Dict(m) => m.get(key),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&[EngineValue]> {
        match self {
            EngineValue::Array(v) => Some(v),
            _ => None,
        }
    }
    pub fn as_num(&self) -> Option<f64> {
        match self {
            EngineValue::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            EngineValue::Bool(b) => Some(*b),
            EngineValue::Num(n) => Some(*n != 0.0),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            EngineValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\n' | b'\r' | b'\t')
}

fn is_delim(b: u8) -> bool {
    matches!(b, b'[' | b']' | b'<' | b'>' | b'(' | b')' | b'/')
}

fn is_num_byte(b: u8) -> bool {
    b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+')
}

struct EngineParser<'a> {
    data: &'a [u8],
    pos: usize,
    nodes: usize,
}

impl<'a> EngineParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.data.len() && is_ws(self.data[self.pos]) {
            self.pos += 1;
        }
    }

    fn bump_node(&mut self) -> Result<(), ()> {
        self.nodes += 1;
        if self.nodes > 300_000 { Err(()) } else { Ok(()) }
    }

    fn read_name(&mut self) -> String {
        let start = self.pos;
        while self.pos < self.data.len()
            && !is_ws(self.data[self.pos])
            && !is_delim(self.data[self.pos])
        {
            self.pos += 1;
        }
        self.data[start..self.pos].iter().map(|&b| b as char).collect()
    }

    fn parse_string(&mut self) -> Result<String, ()> {
        // self.data[self.pos] == '('
        self.pos += 1;
        let mut bytes = Vec::new();
        while self.pos < self.data.len() {
            let mut b = self.data[self.pos];
            self.pos += 1;
            if b == b')' {
                break;
            }
            if b == b'\\' {
                if self.pos >= self.data.len() {
                    break;
                }
                b = self.data[self.pos];
                self.pos += 1;
            }
            bytes.push(b);
        }
        if bytes.starts_with(&[0xFE, 0xFF]) {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|p| u16::from_be_bytes([p[0], p[1]]))
                .collect();
            Ok(String::from_utf16_lossy(&units))
        } else {
            Ok(bytes.iter().map(|&b| b as char).collect())
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<EngineValue, ()> {
        if depth > 64 {
            return Err(());
        }
        self.bump_node()?;
        self.skip_ws();
        // Photoshop EngineData sometimes separates array items with commas.
        if self.data.get(self.pos) == Some(&b',') {
            self.pos += 1;
            self.skip_ws();
        }
        if self.pos >= self.data.len() {
            return Err(());
        }
        let b = self.data[self.pos];
        match b {
            b'<' if self.data.get(self.pos + 1) == Some(&b'<') => self.parse_dict(depth + 1),
            b'[' => {
                self.pos += 1;
                let mut arr = Vec::new();
                loop {
                    self.skip_ws();
                    if self.pos >= self.data.len() {
                        return Err(());
                    }
                    if self.data[self.pos] == b']' {
                        self.pos += 1;
                        return Ok(EngineValue::Array(arr));
                    }
                    arr.push(self.parse_value(depth + 1)?);
                }
            }
            b'(' => Ok(EngineValue::Str(self.parse_string()?)),
            b'/' => {
                self.pos += 1;
                let name = self.read_name();
                if name == "nil" {
                    Ok(EngineValue::Null)
                } else {
                    Ok(EngineValue::Name(name))
                }
            }
            b't' if self.data[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(EngineValue::Bool(true))
            }
            b'f' if self.data[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(EngineValue::Bool(false))
            }
            b'n' if self.data[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(EngineValue::Null)
            }
            _ if is_num_byte(b) => {
                let start = self.pos;
                while self.pos < self.data.len() && is_num_byte(self.data[self.pos]) {
                    self.pos += 1;
                }
                let s: String = self.data[start..self.pos].iter().map(|&c| c as char).collect();
                s.parse::<f64>().map(EngineValue::Num).map_err(|_| ())
            }
            _ => Err(()),
        }
    }

    fn parse_dict(&mut self, depth: usize) -> Result<EngineValue, ()> {
        if depth > 64 {
            return Err(());
        }
        self.pos += 2; // <<
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.pos + 1 < self.data.len()
                && self.data[self.pos] == b'>'
                && self.data[self.pos + 1] == b'>'
            {
                self.pos += 2;
                return Ok(EngineValue::Dict(map));
            }
            if self.pos >= self.data.len() {
                return Err(());
            }
            if self.data[self.pos] != b'/' {
                // Tolerate stray tokens by skipping one byte.
                self.pos += 1;
                continue;
            }
            self.pos += 1;
            let key = self.read_name();
            if key.is_empty() {
                return Err(());
            }
            self.skip_ws();
            let val = self.parse_value(depth + 1)?;
            map.insert(key, val);
        }
    }

    fn parse_root(&mut self) -> Result<EngineValue, ()> {
        let mut end = self.data.len();
        while end > 0 && self.data[end - 1] == 0 {
            end -= 1;
        }
        self.data = &self.data[..end];
        self.skip_ws();
        if self.data[self.pos..].starts_with(b"<<") {
            return self.parse_dict(0);
        }
        // Condensed EngineData is a bare `/Key value` sequence without outer `<< >>`.
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.pos >= self.data.len() {
                break;
            }
            if self.data[self.pos] != b'/' {
                self.pos += 1;
                continue;
            }
            self.pos += 1;
            let key = self.read_name();
            self.skip_ws();
            let val = self.parse_value(1)?;
            map.insert(key, val);
        }
        Ok(EngineValue::Dict(map))
    }
}

pub fn parse_engine_data(bytes: &[u8]) -> Result<EngineValue, ()> {
    EngineParser { data: bytes, pos: 0, nodes: 0 }.parse_root()
}

fn decode_engine_color(v: &EngineValue) -> Option<[u8; 3]> {
    let t = v.get("Type")?.as_num()? as i64;
    let vals = v.get("Values")?.as_array()?;
    let f = |i: usize| vals.get(i).and_then(|x| x.as_num()).unwrap_or(0.0).clamp(0.0, 1.0);
    let byte = |x: f64| (x * 255.0).round().clamp(0.0, 255.0) as u8;
    match t {
        0 => {
            let g = byte(f(1));
            Some([g, g, g])
        }
        1 => Some([byte(f(1)), byte(f(2)), byte(f(3))]),
        2 => {
            let (c, m, y, k) = (f(1), f(2), f(3), f(4));
            Some([
                byte((1.0 - c) * (1.0 - k)),
                byte((1.0 - m) * (1.0 - k)),
                byte((1.0 - y) * (1.0 - k)),
            ])
        }
        _ => None,
    }
}

struct FirstRunStyle {
    text: String,
    font_name: String,
    font_size_local: f64,
    color: [u8; 3],
    bold: bool,
    italic: bool,
    tracking: f64,
    auto_leading: bool,
    leading: f64,
    para_auto_leading: f64,
    justification: i64,
    box_w_local: f64,
}

fn extract_first_run(ed: &EngineValue) -> Option<FirstRunStyle> {
    let eng = ed.get("EngineDict")?;
    let res = ed.get("ResourceDict")?;
    let raw_text = eng.get("Editor")?.get("Text")?.as_str()?.to_string();

    let fonts: Vec<&str> = res
        .get("FontSet")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|f| f.get("Name").and_then(|n| n.as_str())).collect())
        .unwrap_or_default();

    let normal_style = res
        .get("TheNormalStyleSheet")
        .and_then(|v| v.as_num())
        .unwrap_or(0.0) as usize;
    let normal_ssd = res
        .get("StyleSheetSet")
        .and_then(|v| v.as_array())
        .and_then(|a| a.get(normal_style))
        .and_then(|s| s.get("StyleSheetData"));

    let style_runs = eng
        .get("StyleRun")
        .and_then(|v| v.get("RunArray"))
        .and_then(|v| v.as_array());
    let ssd = style_runs
        .and_then(|runs| runs.iter().find_map(|r| r.get("StyleSheet")?.get("StyleSheetData")))
        .or(normal_ssd)?;

    let font_idx = ssd
        .get("Font")
        .and_then(|v| v.as_num())
        .or_else(|| normal_ssd.and_then(|n| n.get("Font")?.as_num()))
        .unwrap_or(0.0) as usize;
    let font_name = fonts.get(font_idx).copied().unwrap_or("").to_string();

    let font_size_local = ssd
        .get("FontSize")
        .and_then(|v| v.as_num())
        .or_else(|| normal_ssd.and_then(|n| n.get("FontSize")?.as_num()))
        .unwrap_or(12.0);
    let lower_font = font_name.to_ascii_lowercase();
    let bold = ssd.get("FauxBold").and_then(|v| v.as_bool()).unwrap_or(false)
        || lower_font.contains("bold") || lower_font.contains("black") || lower_font.contains("heavy");
    let italic = ssd.get("FauxItalic").and_then(|v| v.as_bool()).unwrap_or(false)
        || lower_font.contains("italic") || lower_font.contains("oblique");
    let color = ssd.get("FillColor").and_then(decode_engine_color).unwrap_or([0, 0, 0]);
    let tracking = ssd.get("Tracking").and_then(|v| v.as_num()).unwrap_or(0.0);
    let auto_leading = ssd.get("AutoLeading").and_then(|v| v.as_bool()).unwrap_or(true);
    let leading = ssd.get("Leading").and_then(|v| v.as_num()).unwrap_or(0.0);

    let para_props = eng
        .get("ParagraphRun")
        .and_then(|v| v.get("RunArray"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|r| r.get("ParagraphSheet")?.get("Properties"));
    let justification = para_props
        .and_then(|p| p.get("Justification")?.as_num())
        .unwrap_or(0.0) as i64;
    let para_auto_leading = para_props
        .and_then(|p| p.get("AutoLeading")?.as_num())
        .unwrap_or(1.2);

    // Rendered.Shapes.Children[0].Cookie.Photoshop.BoxBounds for paragraph text.
    let photoshop = eng
        .get("Rendered")
        .and_then(|r| r.get("Shapes"))
        .and_then(|s| s.get("Children"))
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("Cookie"))
        .and_then(|c| c.get("Photoshop"));
    let shape_type = photoshop
        .and_then(|p| p.get("ShapeType")?.as_num())
        .unwrap_or(0.0) as i64;
    let box_w_local = if shape_type == 1 {
        photoshop
            .and_then(|p| p.get("BoxBounds")?.as_array())
            .and_then(|b| {
                if b.len() >= 4 {
                    Some(b[2].as_num()? - b[0].as_num()?)
                } else {
                    None
                }
            })
            .unwrap_or(0.0)
    } else {
        0.0
    };

    // Photoshop appends exactly one trailing CR as paragraph terminator.
    let mut trimmed = raw_text.as_str();
    if trimmed.ends_with('\r') {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let text = trimmed.replace('\r', "\n");
    Some(FirstRunStyle {
        text,
        font_name,
        font_size_local,
        color,
        bold,
        italic,
        tracking,
        auto_leading,
        leading,
        para_auto_leading,
        justification,
        box_w_local,
    })
}

/// Parses all `StyleRun.RunArray` / `RunLengthArray` entries, splitting the
/// editor text by UTF-16 code units and resolving each run's style sheet with
/// `TheNormalStyleSheet` as the fallback. Returns `None` for a missing or
/// inconsistent run table so callers can fall back to `extract_first_run`.
fn extract_all_runs(ed: &EngineValue) -> Option<(String, Vec<FirstRunStyle>)> {
    let eng = ed.get("EngineDict")?;
    let res = ed.get("ResourceDict")?;
    let raw_text = eng.get("Editor")?.get("Text")?.as_str()?.to_string();
    let fonts: Vec<&str> = res
        .get("FontSet")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|f| f.get("Name").and_then(|n| n.as_str())).collect())
        .unwrap_or_default();
    let normal_style = res.get("TheNormalStyleSheet").and_then(|v| v.as_num()).unwrap_or(0.0) as usize;
    let normal_ssd = res
        .get("StyleSheetSet")
        .and_then(|v| v.as_array())
        .and_then(|a| a.get(normal_style))
        .and_then(|s| s.get("StyleSheetData"));

    let style_run = eng.get("StyleRun")?;
    let runs = style_run.get("RunArray")?.as_array()?;
    let lengths: Vec<usize> = style_run
        .get("RunLengthArray")?
        .as_array()?
        .iter()
        .map(|v| v.as_num().unwrap_or(0.0).max(0.0) as usize)
        .collect();
    if runs.is_empty() || runs.len() != lengths.len() {
        return None;
    }
    let total: usize = lengths.iter().sum();
    let units: Vec<u16> = raw_text.encode_utf16().collect();
    if total > units.len() {
        return None;
    }

    let para_props = eng
        .get("ParagraphRun")
        .and_then(|v| v.get("RunArray"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|r| r.get("ParagraphSheet")?.get("Properties"));
    let justification = para_props.and_then(|p| p.get("Justification")?.as_num()).unwrap_or(0.0) as i64;
    let para_auto_leading = para_props.and_then(|p| p.get("AutoLeading")?.as_num()).unwrap_or(1.2);
    let photoshop = eng
        .get("Rendered")
        .and_then(|r| r.get("Shapes"))
        .and_then(|s| s.get("Children"))
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("Cookie"))
        .and_then(|c| c.get("Photoshop"));
    let box_w_local = if photoshop.and_then(|p| p.get("ShapeType")?.as_num()).unwrap_or(0.0) == 1.0 {
        photoshop
            .and_then(|p| p.get("BoxBounds")?.as_array())
            .and_then(|b| if b.len() >= 4 { Some(b[2].as_num()? - b[0].as_num()?) } else { None })
            .unwrap_or(0.0)
    } else {
        0.0
    };

    let mut out = Vec::with_capacity(runs.len());
    let mut off = 0usize;
    for (i, &raw_len) in lengths.iter().enumerate() {
        let len = raw_len;
        let mut seg = String::from_utf16_lossy(&units[off..off + len]);
        off += len;
        // Photoshop appends one trailing CR as a paragraph terminator; keep the
        // run offsets aligned with the normalized text (without that CR).
        if i + 1 == runs.len() && seg.ends_with('\r') {
            seg.pop();
        }
        let ssd = runs[i].get("StyleSheet").and_then(|s| s.get("StyleSheetData"));
        let get_num = |key: &str, default: f64| -> f64 {
            ssd.and_then(|v| v.get(key)?.as_num())
                .or_else(|| normal_ssd.and_then(|v| v.get(key)?.as_num()))
                .unwrap_or(default)
        };
        let font_idx = get_num("Font", 0.0) as usize;
        let font_name = fonts.get(font_idx).copied().unwrap_or("").to_string();
        let lower_font = font_name.to_ascii_lowercase();
        let bold = ssd.and_then(|v| v.get("FauxBold")?.as_bool()).unwrap_or(false)
            || lower_font.contains("bold") || lower_font.contains("black") || lower_font.contains("heavy");
        let italic = ssd.and_then(|v| v.get("FauxItalic")?.as_bool()).unwrap_or(false)
            || lower_font.contains("italic") || lower_font.contains("oblique");
        let color = ssd.and_then(|v| v.get("FillColor").and_then(decode_engine_color))
            .or_else(|| normal_ssd.and_then(|v| v.get("FillColor").and_then(decode_engine_color)))
            .unwrap_or([0, 0, 0]);
        out.push(FirstRunStyle {
            text: seg,
            font_name,
            font_size_local: get_num("FontSize", 12.0),
            color,
            bold,
            italic,
            tracking: get_num("Tracking", 0.0),
            auto_leading: ssd.and_then(|v| v.get("AutoLeading")?.as_bool())
                .or_else(|| normal_ssd.and_then(|v| v.get("AutoLeading")?.as_bool()))
                .unwrap_or(true),
            leading: get_num("Leading", 0.0),
            para_auto_leading,
            justification,
            box_w_local,
        });
    }
    let mut trimmed = raw_text.as_str();
    if trimmed.ends_with('\r') {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    Some((trimmed.replace('\r', "\n"), out))
}

// ───────────────────────────── TySh decode ─────────────────────────────

/// Parses a `TySh` tagged-block payload. `layer_w` is the raster bbox width in px
/// (used only to estimate the anchor of centered/right-aligned point text).
pub fn parse_tysh(data: &[u8], layer_w: u32) -> Option<TextLayerData> {
    if data.len() < 54 {
        return None;
    }
    let ver = i16::from_be_bytes([data[0], data[1]]);
    if ver != 1 {
        return None;
    }
    let mut tr = [0.0f64; 6];
    for (i, slot) in tr.iter_mut().enumerate() {
        let s = 2 + i * 8;
        *slot = f64::from_be_bytes(data[s..s + 8].try_into().ok()?);
    }
    let text_ver = i16::from_be_bytes([data[50], data[51]]);
    if text_ver != 50 {
        return None;
    }
    let (vd, used) = VersionedDescriptor::parse_prefix(&data[52..]).ok()?;
    let desc = &vd.descriptor;

    let t_txt = desc.get("Txt ").and_then(|v| match v {
        Value::Text(u) => Some(u.to_string_lossy().replace('\r', "\n")),
        _ => None,
    });

    let mut style = None;
    let mut all_runs: Vec<FirstRunStyle> = Vec::new();
    if let Some(Value::RawData(bytes)) = desc.get("EngineData") {
        if let Ok(ed) = parse_engine_data(bytes) {
            if let Some((_, rs)) = extract_all_runs(&ed) {
                all_runs = rs;
            }
            style = extract_first_run(&ed);
        }
    }

    let text = if let Some(s) = &style {
        if s.text.trim_matches('\0').is_empty() {
            t_txt.clone().unwrap_or_else(|| s.text.clone())
        } else {
            s.text.clone()
        }
    } else {
        t_txt?
    };
    if text.trim_matches('\0').is_empty() {
        return None;
    }

    // Optional warp + trailing box floats (failure here must not drop the text).
    let mut after_warp = 52 + used;
    if let Some(vw) = data.get(after_warp..after_warp + 2) {
        let _ = i16::from_be_bytes([vw[0], vw[1]]);
        if let Ok((_, wused)) = VersionedDescriptor::parse_prefix(&data[after_warp + 2..]) {
            after_warp += 2 + wused;
        } else {
            after_warp = data.len();
        }
    }
    let _ltrb: [f32; 4] = if after_warp + 16 <= data.len() {
        let mut out = [0.0f32; 4];
        for (i, slot) in out.iter_mut().enumerate() {
            let s = after_warp + i * 4;
            *slot = f32::from_be_bytes(data[s..s + 4].try_into().unwrap());
        }
        out
    } else {
        [0.0; 4]
    };

    let scale_x = (tr[0] * tr[0] + tr[1] * tr[1]).sqrt();
    let scale_y = (tr[2] * tr[2] + tr[3] * tr[3]).sqrt();
    let scale = if scale_x > 1e-4 { scale_x } else if scale_y > 1e-4 { scale_y } else { 1.0 };

    let fallback = FirstRunStyle {
        text: text.clone(),
        font_name: String::new(),
        font_size_local: 12.0,
        color: [0, 0, 0],
        bold: false,
        italic: false,
        tracking: 0.0,
        auto_leading: true,
        leading: 0.0,
        para_auto_leading: 1.2,
        justification: 0,
        box_w_local: 0.0,
    };
    let s = style.take().unwrap_or(fallback);
    let px = (s.font_size_local * scale).clamp(1.0, 1000.0) as f32;
    let align: u8 = match s.justification {
        2 => 1,
        1 => 2,
        _ => 0,
    };
    let line_spacing = (if s.auto_leading {
        (s.para_auto_leading / 1.2).clamp(0.5, 4.0)
    } else if s.leading > 0.0 && s.font_size_local > 0.0 {
        (s.leading / (s.font_size_local * 1.2)).clamp(0.5, 4.0)
    } else {
        1.0
    }) as f32;
    let letter_spacing = (s.tracking / 1000.0).clamp(-0.5, 1.0) as f32;
    let wrap_w = if s.box_w_local > 1.0 { (s.box_w_local * scale) as f32 } else { 0.0 };
    let tx = tr[4] as f32;
    let ty = tr[5] as f32;
    let anchor_x = if wrap_w > 0.0 {
        tx
    } else {
        match align {
            1 => tx - layer_w as f32 * 0.5,
            2 => tx - layer_w as f32,
            _ => tx,
        }
    };
    let anchor_y = ty - px * 0.8;

    let mut off = 0usize;
    let runs: Vec<TextStyleRun> = if all_runs.len() > 1 {
        all_runs
            .iter()
            .map(|r| {
                let start = off;
                off += r.text.encode_utf16().count();
                let rpx = (r.font_size_local * scale).clamp(1.0, 1000.0) as f32;
                let rls = (if r.auto_leading {
                    (r.para_auto_leading / 1.2).clamp(0.5, 4.0)
                } else if r.leading > 0.0 && r.font_size_local > 0.0 {
                    (r.leading / (r.font_size_local * 1.2)).clamp(0.5, 4.0)
                } else {
                    1.0
                }) as f32;
                TextStyleRun {
                    start,
                    end: off,
                    font_size: (rpx * 100.0).round() / 100.0,
                    color: r.color,
                    bold: r.bold,
                    italic: r.italic,
                    letter_spacing: (((r.tracking / 1000.0).clamp(-0.5, 1.0) as f32) * 10000.0).round() / 10000.0,
                    line_spacing: (rls * 100.0).round() / 100.0,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    Some(TextLayerData {
        text,
        font_name: s.font_name,
        font_size: px,
        color: s.color,
        bold: s.bold,
        italic: s.italic,
        align,
        line_spacing: (line_spacing * 100.0).round() / 100.0,
        letter_spacing: (letter_spacing * 10000.0).round() / 10000.0,
        wrap_w,
        anchor: [anchor_x, anchor_y],
        runs,
    })
}

// ───────────────────────────── TySh encode ─────────────────────────────

fn fmt_num(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    if (v - v.round()).abs() < 1e-5 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.5}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        s.to_string()
    }
}

fn push_ed_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'(');
    out.extend_from_slice(&[0xFE, 0xFF]);
    for unit in s.encode_utf16() {
        for byte in [(unit >> 8) as u8, (unit & 0xFF) as u8] {
            if matches!(byte, b'(' | b')' | b'\\') {
                out.push(b'\\');
            }
            out.push(byte);
        }
    }
    out.push(b')');
}

fn build_engine_data(t: &TextExportData) -> Vec<u8> {
    let ps_text = format!("{}\r", t.text.replace("\r\n", "\n").replace('\r', "\n")).replace("\n", "\r");
    let run_len = ps_text.encode_utf16().count();
    let font_name = if t.font_name.trim().is_empty() { "ArialMT" } else { t.font_name.trim() };
    let just = match t.align {
        1 => 2,
        2 => 1,
        _ => 0,
    };
    let tracking = t.letter_spacing * 1000.0;
    let leading = (t.font_size * 1.2 * t.line_spacing).max(1.0);
    let auto_leading = (t.line_spacing - 1.0).abs() < 0.02;
    let para_auto_leading = (t.line_spacing * 1.2).max(0.6);
    let shape_type = if t.wrap_w > 1.0 { 1 } else { 0 };
    let shape_box = if shape_type == 1 {
        format!("[ 0 0 {} {} ]", fmt_num(t.wrap_w as f64), fmt_num((t.font_size * 3.0) as f64))
    } else {
        "[ 0 0 0 0 ]".into()
    };

    let mut out = Vec::with_capacity(2048);
    out.extend_from_slice(b"\n\n<<\n/EngineDict <<\n");
    out.extend_from_slice(b"/Editor << /Text ");
    push_ed_string(&mut out, &ps_text);
    out.extend_from_slice(b" >>\n");

    let adjustments = b" /Adjustments << /Axis [ 1 0 1 ] /XY [ 0 0 ] >> ";
    out.extend_from_slice(b"/ParagraphRun <<\n/DefaultRunData << /ParagraphSheet << /DefaultStyleSheet 0 /Properties << >> >> ");
    out.extend_from_slice(adjustments);
    out.extend_from_slice(b">>\n/RunArray [ << /ParagraphSheet << /DefaultStyleSheet 0 /Properties << ");
    out.extend_from_slice(format!("/Justification {just} /AutoLeading {} /LeadingType 0 >> >>", fmt_num(para_auto_leading as f64)).as_bytes());
    out.extend_from_slice(adjustments);
    out.extend_from_slice(format!(">> ] /RunLengthArray [ {run_len} ] /IsJoinable 0 >>\n").as_bytes());

    // Each style run carries a font index, UTF-16 length and its own style sheet.
    // Each entry: (font_idx, len, size, bold, italic, auto_leading, leading, tracking, color).
    let mut fonts: Vec<String> = vec![font_name.to_string()];
    let mut specs: Vec<(usize, usize, f32, bool, bool, bool, f32, f32, [u8; 3])> = Vec::new();
    if t.runs.len() >= 2 {
        let mut cursor = 0usize;
        for (i, rr) in t.runs.iter().enumerate() {
            let target = if i + 1 == t.runs.len() { run_len } else { rr.end.min(run_len) };
            let start = cursor.min(target);
            let len = target - start;
            cursor = target;
            if len == 0 && i + 1 != t.runs.len() {
                continue;
            }
            let fnm = if t.font_name.trim().is_empty() { "ArialMT" } else { t.font_name.trim() };
            let fi = if let Some(p) = fonts.iter().position(|n| n == fnm) {
                p
            } else {
                fonts.push(fnm.to_string());
                fonts.len() - 1
            };
            let rleading = (rr.font_size * 1.2 * rr.line_spacing).max(1.0);
            let rauto = (rr.line_spacing - 1.0).abs() < 0.02;
            specs.push((fi, len, rr.font_size, rr.bold, rr.italic, rauto,
                rleading, rr.letter_spacing * 1000.0, rr.color));
        }
    } else {
        specs.push((0, run_len, t.font_size, t.bold, t.italic, auto_leading,
            leading, tracking, t.color));
    }
    let sum: usize = specs.iter().map(|s| s.1).sum();
    if let Some(last) = specs.last_mut() {
        last.1 += run_len.saturating_sub(sum);
    }

    out.extend_from_slice(b"/StyleRun <<\n/DefaultRunData << /StyleSheet << /StyleSheetData << >> >> >>\n/RunArray [ ");
    for (i, (fi, _, sz, bd, it, al, ld, trk, col)) in specs.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b", ");
        }
        out.extend_from_slice(b"<< /StyleSheet << /StyleSheetData <<\n");
        out.extend_from_slice(
            format!(
                "/Font {} /FontSize {} /FauxBold {} /FauxItalic {} /AutoLeading {} /Leading {} /HorizontalScale 1 /VerticalScale 1 /Tracking {}\n",
                fi,
                fmt_num(*sz as f64),
                bd,
                it,
                al,
                fmt_num(*ld as f64),
                fmt_num(*trk as f64),
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "/FillColor << /Type 1 /Values [ 1 {} {} {} ] >> /FillFlag true /StrokeFlag false /Language 0\n",
                fmt_num(col[0] as f64 / 255.0),
                fmt_num(col[1] as f64 / 255.0),
                fmt_num(col[2] as f64 / 255.0),
            )
            .as_bytes(),
        );
        out.extend_from_slice(b">> >> >>");
    }
    out.extend_from_slice(b" ] /RunLengthArray [ ");
    for (i, (_, len, _, _, _, _, _, _, _)) in specs.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(len.to_string().as_bytes());
    }
    out.extend_from_slice(b" ] /IsJoinable 0 >>\n");

    out.extend_from_slice(b"/AntiAlias 3\n/UseFractionalGlyphWidths true\n");
    out.extend_from_slice(
        format!(
            "/Rendered << /Version 1 /Shapes << /WritingDirection 0 /Children [ << /ShapeType {shape_type} /Procession 0 /Lines << /WritingDirection 0 /Children [ ] >> /Cookie << /Photoshop << /ShapeType {shape_type} /PointBase [ 0 0 ] /BoxBounds {shape_box} /Base << /ShapeType {shape_type} /TransformPoint0 [ 1 0 ] /TransformPoint1 [ 0 1 ] /TransformPoint2 [ 0 0 ] >> >> >> >> ] >> >>\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(b">> /ResourceDict <<\n/FontSet [ ");
    for (i, f) in fonts.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b", ");
        }
        out.extend_from_slice(b"<< /Name ");
        push_ed_string(&mut out, f);
        out.extend_from_slice(b" /Script 0 /FontType 0 /Synthetic 0 >>");
    }
    out.extend_from_slice(b" ]\n/ParagraphSheetSet [ << /Name ");
    push_ed_string(&mut out, "Normal RGB");
    out.extend_from_slice(format!(" /DefaultStyleSheet 0 /Properties << /AutoLeading {} >> >> ] /StyleSheetSet [ << /Name ", fmt_num(para_auto_leading as f64)).as_bytes());
    push_ed_string(&mut out, "Normal RGB");
    out.extend_from_slice(format!(" /StyleSheetData << /Font 0 /FontSize {} >> >> ] /TheNormalStyleSheet 0 /TheNormalParagraphSheet 0 >> >>\n", fmt_num(t.font_size as f64)).as_bytes());
    out
}


/// Builds a complete `TySh` block payload (ag-psd compatible layout).
pub fn build_tysh(t: &TextExportData) -> Vec<u8> {
    let px = t.font_size.clamp(1.0, 1000.0);
    let tx = t.pos[0] as f64;
    let ty = (t.pos[1] + px * 0.8) as f64;
    let transform = [1.0f64, 0.0, 0.0, 1.0, tx, ty];

    let engine_bytes = build_engine_data(t);
    let text_desc = Descriptor::new("TxLr")
        .with(
            "Txt ",
            Value::Text(UnicodeString::new_nul(&t.text.replace("\r\n", "\n").replace('\n', "\r"))),
        )
        .with(
            "textGridding",
            Value::Enumerated { type_id: Id::new("textGridding"), value: Id::new("None") },
        )
        .with(
            "Ornt",
            Value::Enumerated { type_id: Id::new("Ornt"), value: Id::new("Hrzn") },
        )
        .with(
            "AntA",
            Value::Enumerated { type_id: Id::new("Annt"), value: Id::new("AnSm") },
        )
        .with("TextIndex", Value::Integer(0))
        .with("EngineData", Value::RawData(engine_bytes));
    let warp_desc = Descriptor::new("warp")
        .with(
            "warpStyle",
            Value::Enumerated { type_id: Id::new("warpStyle"), value: Id::new("warpNone") },
        )
        .with("warpValue", Value::Double(0.0))
        .with("warpPerspective", Value::Double(0.0))
        .with("warpPerspectiveOther", Value::Double(0.0))
        .with(
            "warpRotate",
            Value::Enumerated { type_id: Id::new("Ornt"), value: Id::new("Hrzn") },
        );

    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(&1i16.to_be_bytes());
    for v in transform {
        out.extend_from_slice(&v.to_be_bytes());
    }
    out.extend_from_slice(&50i16.to_be_bytes());
    out.extend_from_slice(&VersionedDescriptor::new(text_desc).to_bytes());
    out.extend_from_slice(&1i16.to_be_bytes());
    out.extend_from_slice(&VersionedDescriptor::new(warp_desc).to_bytes());
    for f in [0.0f32, 0.0, 0.0, 0.0] {
        out.extend_from_slice(&f.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_data_roundtrip_unicode_and_escaped_parens() {
        let src = "Hi (中) \\ test";
        let mut s = Vec::new();
        push_ed_string(&mut s, src);
        let wrapped = format!("<< /Text {} /Num 1.25 /Arr [ 1 2 3 ] /Ok true >>", String::from_utf8_lossy(&s));
        // Build via raw bytes because UTF-16 payload is not UTF-8.
        let mut raw = Vec::from(&b"<< /Text "[..]);
        raw.extend_from_slice(&s);
        raw.extend_from_slice(b" /Num 1.25 /Arr [ 1 2 3 ] /Ok true >>");
        let v = parse_engine_data(&raw).unwrap();
        assert_eq!(v.get("Text").unwrap().as_str(), Some(src));
        assert_eq!(v.get("Num").unwrap().as_num(), Some(1.25));
        assert_eq!(v.get("Arr").unwrap().as_array().unwrap().len(), 3);
        assert_eq!(v.get("Ok").unwrap().as_bool(), Some(true));
        let _ = wrapped;
    }

    #[test]
    fn tysh_build_and_parse_roundtrip() {
        let t = TextExportData {
            text: "你好\nWorld (A)".into(),
            font_size: 36.0,
            color: [220, 30, 40],
            bold: true,
            italic: false,
            align: 1,
            line_spacing: 1.1,
            letter_spacing: 0.05,
            wrap_w: 300.0,
            pos: [40.0, 55.0],
            font_name: "NotoSansSC".into(),
            runs: Vec::new(),
        };
        let bytes = build_tysh(&t);
        let parsed = parse_tysh(&bytes, 200).expect("TySh should parse back");
        assert_eq!(parsed.text, "你好\nWorld (A)");
        assert!((parsed.font_size - 36.0).abs() < 0.01, "parsed={parsed:?}");
        assert_eq!(parsed.color, [220, 30, 40]);
        assert!(parsed.bold);
        assert_eq!(parsed.align, 1);
        assert!((parsed.letter_spacing - 0.05).abs() < 1e-3);
        assert!((parsed.wrap_w - 300.0).abs() < 0.1);
        assert_eq!(parsed.anchor[0] as i32, 40);
        // Near baseline = pos.y + 0.8*px -> anchor_y = baseline - 0.8*px = pos.y.
        assert!((parsed.anchor[1] - 55.0).abs() < 0.2);
    }

    #[test]
    fn multi_style_runs_roundtrip_through_tysh() {
        let t = TextExportData {
            text: "AB文字".into(),
            font_size: 24.0,
            color: [0, 0, 0],
            bold: false,
            italic: false,
            align: 0,
            line_spacing: 1.0,
            letter_spacing: 0.0,
            wrap_w: 0.0,
            pos: [10.0, 20.0],
            font_name: "ArialMT".into(),
            runs: vec![
                TextStyleRun {
                    start: 0, end: 2, font_size: 18.0, color: [255, 0, 0],
                    bold: true, italic: false, letter_spacing: 0.0, line_spacing: 1.0,
                },
                TextStyleRun {
                    start: 2, end: 4, font_size: 42.0, color: [0, 0, 255],
                    bold: false, italic: true, letter_spacing: 0.02, line_spacing: 1.2,
                },
            ],
        };
        let bytes = build_tysh(&t);
        let parsed = parse_tysh(&bytes, 100).expect("multi-run TySh should parse back");
        assert_eq!(parsed.text, "AB文字");
        assert_eq!(parsed.runs.len(), 2, "runs={:?}", parsed.runs);
        assert_eq!((parsed.runs[0].start, parsed.runs[0].end), (0, 2));
        assert_eq!((parsed.runs[1].start, parsed.runs[1].end), (2, 4));
        assert!((parsed.runs[0].font_size - 18.0).abs() < 0.1);
        assert_eq!(parsed.runs[0].color, [255, 0, 0]);
        assert!(parsed.runs[0].bold);
        assert!((parsed.runs[1].font_size - 42.0).abs() < 0.1);
        assert_eq!(parsed.runs[1].color, [0, 0, 255]);
        assert!(parsed.runs[1].italic);
    }

    #[test]
    fn condensed_engine_data_without_outer_dict_parses() {
        let raw = b"/EngineDict << /Editor << /Text (abc\\)def\\r) >> >>";
        let v = parse_engine_data(raw).unwrap();
        assert_eq!(v.get("EngineDict").unwrap().get("Editor").unwrap().get("Text").unwrap().as_str(), Some("abc)defr"));
    }
}
