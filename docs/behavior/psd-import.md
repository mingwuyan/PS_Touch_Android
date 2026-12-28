# PSD import / export

Photoshop documents (`.psd`, and `.psb` large documents) are read and written
through the ported `rust-motion-psd` crate (`crates/psd`). See
[`psd-layer-parameters.md`](psd-layer-parameters.md) for the full layer
parameter matrix, blend-mode mapping, and replica-specific limitations.

## Import

- Full Photoshop File Formats Specification: PSD v1 / PSB v2, 1/8/16/32-bit,
  Bitmap, Grayscale, Indexed, RGB, CMYK, Duotone and Lab modes, resolution
  resource `0x03ED`, ICC profile lookup, and Raw / PackBits RLE / ZIP /
  ZIP-with-prediction channel codecs.
- Layer records are read from the main Layer Info section or from the global
  `Lr16` / `Lr32` / `Layr` tagged block. `lsct` / `lsdk` groups are flattened
  in bottom-to-top order with visibility folded into each child; section
  dividers themselves are skipped. PassThrough groups keep their opacity
  folded into children, while isolated (non-PassThrough) groups retain their
  own `pass_through` / `blend` / `opacity` on `GroupTag` and composite in a
  separate buffer first.
- Per layer: legacy Pascal name + Unicode `luni` (preferred), opacity, fill
  opacity (`iOpa`), visibility, blend mode (26 Photoshop keys), pixel bounds,
  colour channels + transparency (-1), `clipping` flag, user/real masks
  (-2/-3, with density, three-pass box feather, inversion and disabled flags)
  and vector masks (`vmsk`/`vsms`, Bézier flattening + even-odd scanline fill
  with path operations). Masks are baked into pixel-layer alpha. Layer styles
  (`lfx2`/`lfxs`/`lmfx`) are kept **non-destructive** on `Layer::fx` (plus
  `fx_enabled` master switch) and rendered onto the canvas at composition
  time: drop shadows (incl. `dropShadowMulti`, global angle resource 1037,
  `Scl ` scale, spread, blend mode and knockout), outer glows (Softer and
  Precise, range), solid / gradient / pattern strokes (`FrFX` `PntT` =
  `SClr` / `GrFl` / `Ptrn`, outside/center/inside with split inner/outer
  compositing), solid color overlays, pattern overlays (`patternFill` /
  `patternFillMulti`), gradient overlays (`GrFl` / `gradientFillMulti`),
  and approximate inner shadows / inner glows, bevel/emboss (`ebbl`) and
  satin (`ChFX`). Pattern pixels come from global `Patt` / `Pat2` / `Pat3`
  blocks (RGB/CMYK/Indexed/gray + separate alpha). Gradient interpolation
  methods, pattern rotation/resampling and the four approximate effects
  above are geometric approximations; contour/noise textures and Artboard
  background fills are not rendered.
- Solid-color (`SoCo`), gradient (`GdFl`: linear, radial, angle, reflected,
  diamond with colour/opacity stops; `Rdl ` / `Rflc` type keys) and pattern
  (`PtFl`) fill layers often have a `(0,0,0,0)` pixel bbox and empty channels;
  they are rendered onto a full-canvas buffer and multiplied by their layer
  mask instead of being skipped. Adjustment layers (`levl`, `curv` v1/v4 +
  `Crv ` extra with natural cubic spline LUTs, `hue2` master / colorize / six
  hue bands, legacy `brit` and modern `CgEd`, `expA`, `nvrt`, `blwh`, `blnc`,
  `vibA`, `mixr`, `post`, `thrs`) are also detected before pixel decoding and
  stored as non-destructive `Layer::adjust` (spec + full-canvas mask weights)
  rather than painted as dummy pixels. `blnc` and `vibA` use smooth
  approximations (psd-tools does not render them either).
- Mobile UI (all anchored to the existing bottom bar, touch sliders, live
  preview and coalesced undo): the layer property bar row 3 gains **「图层效果」**
  (effect groups: shadow, outer glow, stroke with solid/gradient/pattern fill,
  colour / pattern / gradient overlays, inner shadow, inner glow, bevel/emboss
  and satin; colour, blend mode, opacity, distance, size, spread, angle,
  stroke position, glow source, gradient type/scale/reverse, pattern
  scale/angle/offset) and, for adjustment layers, **「调色参数」**
  (levels / curves / hue-saturation with master + 6 bands / brightness-contrast
  with legacy-or-modern contrast range / exposure / black-and-white / color
  balance / vibrance / channel mixer / posterize / threshold sliders).
  The text bar appends a 「分段样式」 button for multi-run style editing, and
  the layer property bar appends 「折叠组 / 展开组」 next to the 「📁」 group
  button. The existing 26-mode blend dropdown and 「剪贴到下方」 toggle remain
  in place.
- Android app (`pstouch.rs`): PSD/PSB imports rebuild the document at the
  PSD's original pixel size and place each baked layer at its original pixel
  bounds, preserving blend mode and clipping. All canvas compositions
  (`rebuild_doc` and every preview path) go through
  `psd_composite::composite_stack`, which implements Photoshop clipping groups
  (base + consecutive clipped layers composited in isolation, then cut by the
  base alpha) plus isolated group compositing (`CompositeLayer::isolation` /
  `group_mode` / `group_alpha`). The layer property bar exposes a "clip to
  layer below" toggle. Collapsed groups use a display-row map so no dummy
  group rows are inserted into `self.layers` (undo indices and long-press drag
  hit-testing stay intact); cross-group dragging updates `group_path` to the
  drop location's shared ancestor group.

## Export

- `tracedraw_io::psd::layers_to_psd` (also used by `page_to_psd` and
  `pstouch_io::export_psd`) writes an 8-bit RGB layered PSD with RLE
  compression, `luni` Unicode names, per-layer blend mode / opacity /
  visibility / `clipping`, full blending ranges, resolution resource and a
  real merged composite (resource 1057).
- Layer styles are rendered into exported layer pixels (applied once), so
  other Photoshop installations display shadows/strokes/glows directly from
  channel data. `lfx2` is intentionally **not** written back, which would
  otherwise cause Photoshop to draw shadows a second time. Adjustment layers
  are not written as placeholder pixel layers: their adjustment is baked
  (weighted by opacity and mask) into the already-collected pixel layers
  below them to avoid double-grading.
- Hidden layers are also exported with `visible=false` (so hidden children
  and group structures survive round-trips); exported layers use a tight
  non-transparent alpha bounding box at `(left, top)` rather than full-canvas
  transparent padding (empty layers become 1×1 transparent).
- Editable text layers (`TySh`): import decodes `TySh` + `EngineData` (text,
  font size × transform scale, fill color, faux bold/italic, tracking,
  leading, alignment and paragraph box width) into `Layer::text` while keeping
  the original raster pixels in `Layer::baked` until the user edits through
  the existing text panel or renames the layer. Export writes a fresh standard
  `TySh` block (with EngineData) alongside the current layer pixels, so
  `psd-tools` / Photoshop read it back as `kind = type`. Multi-style runs are
  parsed from `StyleRun.RunArray` + `RunLengthArray` (UTF-16 lengths) into
  `TextStyleRun` spans, edited via the 「分段样式」 popup, and written back as
  multiple `RunArray` / `RunLengthArray` entries with a multi-font `FontSet`
  (the canvas preview keeps using the main style until Photoshop re-renders).
- Layer groups: import records each layer's outermost→innermost `group_path`
  with `pass_through`, `blend` and `opacity`. PassThrough group opacity is
  folded into children as before; isolated groups keep their own blend mode
  and opacity on the exported `lsct` folder. The layer info bar appends a
  `📁` group button to toggle group visibility plus a 「折叠组 / 展开组」
  button; thumbnails draw a group color bar and depth badge, and collapsed
  groups render a virtual header row via a display-row map without touching
  touch targets. Export reconstructs real `lsct` folders via
  `begin_group`/`end_group` from shared path prefixes, and cross-group drag
  updates `group_path` so a folder is never split in two. Verified with
  `psd-tools` on `group.psd` and `hidden-groups.psd` (identical group names,
  visibility, child and layer counts).
- PSDX import/export also preserves all 26 blend indices (no legacy `0..=8`
  clamping), so the mobile app's own document format does not lose modes.

## Checks

- `crates/psd-composite` 25 unit tests passing (blend, masks, isolated group compositing, effects, paint/adjustments and 4 `TySh`/EngineData tests incl. multi-style runs): 26 blend modes (verified against 1560
  `psd-tools` vectors, max error 5.1e-7), vector mask rasterisation, density
  and feather, clipping-group cut and hidden-base propagation, plus drop
  shadow bounds/pixels, color overlay alpha preservation, outset stroke and
  no-effect pass-through.
- Unit tests in `crates/io/src/psd.rs` and `psd_effects.rs` (15+ PSD tests passing, including `SoCo` + `levl` parsing, non-destructive `lfx2` retention, `TySh` round-trip with pixels intact, nested `lsct` group round-trip, tight bbox placement and 0-layer fallback stability): raw
  composite, Unicode names, opacity/visibility/blend round-trip, 16-bit + ZIP
  prediction, `layers_to_psd` round-trip, clipping round-trip, page export,
  malformed input, `DescriptorBlock2` header + 200% `Scl ` scale + master
  switch, and an end-to-end `lfx2` drop-shadow import/bounds-expansion test.
- Photoshop embedded composite comparison: `stroke-outer.psd` and
  `stroke-center.psd` mean RGB error **0.00/255**, `stroke.psd` **1.55/255**
  (p95 = 0), and shadow-carrying `masks.psd` **1.37/255**.
- Real-file regressions: 100 PSD/PSB fixtures (8/16/32-bit, CMYK, RLE/ZIP,
  groups, masks, clipping, Unicode names) parse without errors (only files
  referencing pattern IDs not embedded in the document emit a summary
  warning), and exported files re-open in `psd-tools` with layer names, blend
  modes, opacity and clipping intact. `clipping-mask.psd` composited through
  `psd_composite::composite_stack` matches `psd-tools` within 0.20/255 mean
  absolute RGB error. Against `psd-tools` reference composites:
  `brightnesscontrast_rgb.psd` 0.472, `huesaturation_bands_rgb.psd` 0.000,
  `curves_rgb.psd` 0.783, `posterize_rgb.psd` 0.454, `threshold_rgb.psd`
  0.006, `group.psd` 0.239, `hidden-groups.psd` 0.004, `broken-groups.psd`
  0.000, and effect fixtures (gradient/pattern overlays, gradient/pattern
  strokes) 2.7–5.9/255 (approximation). PassThrough opacity/adjustment
  cross-cases remain approximate.
- 20-file PSD round-trip audit (import → `layers_to_psd` with groups/text →
  re-import): all 18 non-empty layer fixtures match layer count, names,
  visibility, blend index, clipping flag, group ancestry, text-layer presence
  and placed canvas RGBA pixels; the 2 zero-layer fixtures match too once the
  merged-composite fallback layer is consistently named 「背景」. Exported
  text layers also re-open in `psd-tools` as `kind='type'`.
