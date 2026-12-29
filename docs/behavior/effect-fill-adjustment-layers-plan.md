# 效果图层（新建调整图层 / 动态填充图层 / 模糊罩层 / PSD 调整层无损导出）实施文档

> 分支：`handoff/0.53.39-wip`（0.53.39 工作台）。本文档是「图层蒙版」之后的第二块非破坏编辑拼图。
> 前置铁律：不改原按钮位置与触摸习惯、新入口追加在原功能组末尾；像素与撤销不乱；「完成→保存」只写内部 `.psdx`；只有用户明确说「打包」才出 APK；PSD 与 PSDX 双格式按各自能力同步且语义明确。

---

## 1. 背景与官方概念对照

用户期望：有一类「罩在画面上，让下面的画面整体变渐变 / 变模糊 / 变色调」的效果图层，可反复改参数、不破坏原图像素。

Photoshop 官方分类：
1. **调整图层（Adjustment Layer）**：无自身像素，对其下方图层合成结果做调色映射（官方约 19 种）。支持混合模式、不透明度、剪贴蒙版（只作用于紧邻下方基底组）与图层蒙版（控制作用范围）。
2. **填充图层（Fill Layer）**：纯色填充（`SoCo`）、渐变填充（`GdFl`）、图案填充（`PtFl`）。本质是按参数铺满画布/锚框的色彩层，配合混合模式、不透明度、蒙版做氛围渐变光。
3. **模糊**：官方 PS 没有「高斯模糊调整图层」，高斯模糊属于滤镜（或智能对象的智能滤镜）。移动端常用的「全屏柔焦 / 背景虚化保留主体」在非破坏体系里等价于「对下方合成结果做模糊 + 用蒙版权重混回原图」。我们用一层**模糊罩层**提供这一能力，并明确标注它在导出 `.psd` 时按像素烘焙、在 `.psdx` 内完全无损保留活参数。

---

## 2. 代码现状核查结论（实现前已核实）

- `crates/psd-composite/src/adjustments.rs`：
  - 已有 `AdjustmentSpec` 12 种标准变体：`Levels / Curves / HueSat / BrightnessContrast / Exposure / Invert / BlackAndWhite / ColorBalance / Vibrance / ChannelMixer / Posterize(f32) / Threshold(f32)`，参数结构体均有 `Default`（恒等参数）。
  - `apply_adjustment_rgba(rgba: &mut [u8], spec)` 对全画布 RGBA 副本原地做色彩映射；`blend_adjusted_onto(acc, adjusted, mode, opacity, mask)` 按 `opacity * mask_weight` 混回 `acc`。
  - `masks.rs` 的 `composite_stack` / `composite_range`（非懒加载路径）**原生支持 `l.adjustment`**：普通路径混回 `acc`，`l.clipped` 为 true 时只混回剪贴组缓冲 `g.buf`（只作用于下方基底）；非 PassThrough 隔离组也正确应用。
- `apps/tracedraw/src/pstouch.rs`：
  - `use_lazy_composite()` 在存在 `l.adjust.is_some()` 时返回 `false`；`pstouch_gpu.rs` 的 `structural_supported()` 同样因 `l.adjust.is_some()` 回退 CPU。因此**任何挂在 `Layer.adjust` 上的后处理效果自动走 CPU 全量合成，天然避开懒加载分带与 GPU 不支持后处理的问题**。
  - 已有 `adjust_layer_window`（`adjust_layer_open` 控制）提供全部 12 种参数的滑块 UI，带 `capture_props` + `push_props_undo("调整图层参数", before, true)` 合并撤销。
  - 导入 PSD 时：`psd_adjust::parse_adjustment_layer_data` 解析参数与 `extract_full_mask`（合并用户/矢量蒙版、密度、羽化）存进 `adj.mask`；导入的纯色/渐变/图案填充层被直接渲染成像素 `full`（丢失参数）。
  - 导出 PSD 现状（两个分支）：
    - 紧凑路径 `layers_to_psd_tight`（无调整层时）：写 `TySh`、`-2` 用户蒙版等，不支持调整层。
    - 普通路径 `pstouch_io::export_layers_psd` → `layers_to_psd`：当 `l.adjust` 存在时把调整结果**烘进下方 `below.rgba` 后 `continue` 丢弃调整图层**，导出 `.psd` 里调整层消失。
  - PSDX 内部保存（`LMET` 扩展）：`PsdxLayerExtra` 已有 `adjustment` 字段并带压缩往返逻辑，`pstouch.rs` 导入 PSDX 时回填 `l.adjust`。**新增参数结构只要进 `adjust` 或 `PsdxLayerExtra` 的 `#[serde(default)]` 字段即可随 LMET 自动无损往返**（注意 `extras.iter().all(...)` 空判断需同步纳入新字段）。
  - `Layer` 像素来源优先级（`rasterize_layer`）：`baked`（全画布 Vec）> `packed`（`Arc<ExtBuf>` 紧凑包围盒）> `strokes`。`packed` 因 `Arc` 共享在 `DocSnapshot` 克隆时是零拷贝。
  - `crates/psd` 的 `LayerSpec` 支持 `extra_blocks: Vec<TaggedBlock>`、`mask: Option<MaskSpec>`（自动写 `-2` 通道与蒙版记录）、`clipping`、`blend_mode`、`opacity`。全透明 `rgba` 在 `layers_to_psd` 中会自动压成 `1×1` 透明像素层记录（`lx=0,ty=0,bw=1,bh=1`），正好适合写 PSD 调整图层记录（PS 忽略调整层像素通道，参数全在 `extra_blocks`）。

---

## 3. 总体方案与数据模型

### 3.1 动态填充层 `FillLayerData`

放在 `crates/psd-composite/src/paint.rs`（紧邻 `GradientSpec` 与渲染函数）：

```rust
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FillLayerData {
    Solid { rgb: [f32; 3] },                       // rgb 0..=1
    Gradient(GradientSpec),                        // 多色标、不透明度色标、5种类型、角度/缩放/偏移/反向
}

impl FillLayerData {
    pub fn render_rgba(&self, w: usize, h: usize) -> Vec<u8>; // 调 render_solid_rgba / render_gradient_rgba
}
```

- 直接复用现有 `GradientSpec`（`kind: Linear/Radial/Angle/Reflected/Diamond`、`angle`、`scale`、`reverse`、`offset_x/y`、`stops`、`opacity`）与 `render_gradient_rgba`，不重复造渐变渲染器。
- `Layer` 增加字段 `fill: Option<psd_composite::paint::FillLayerData>`（`#[derive(Clone)]` 结构体自动克隆，内存极小）。
- 像素缓存策略（避免大画布 `baked: Vec<u8>` 撑爆撤销内存）：
  - 新建填充层或修改填充参数时，用 `fill.render_rgba(doc_w(), doc_h())` 生成像素并封装为 `ExtBuf::from_canvas(...)` 存入 `layer.packed = Some(Arc::new(...))`，同时 **`layer.baked = None`**（关键：`rasterize_layer` 优先读 `baked`，不清掉旧 `baked` 会遮住新填充）、`strokes.clear()`、`thumb_dirty = true`、清 `raster_cache`/`styled_cache`。
  - 因为像素来源是 `packed`，以下原功能**零改动自动生效**：`rasterize_layer`、懒加载行带合成、GPU 普通层合成（无调整层时）、图层蒙版乘 alpha（`multiply_alpha_by_mask` / `multiply_band_alpha`）、混合模式、不透明度、剪贴、图层效果 FX、导出像素与缩略图。
  - 撤销：
    - `LayerProps` 增加 `fill: Option<FillLayerData>`；`capture_props` 采集、`apply_props` 恢复 `l.fill` 并在 `fill` 发生变化时用 `render_fill_into_layer(l)` 重建 `packed`（清 `baked`），配合 `push_props_undo(..., coalesce=true)` 让拖动滑杆合并撤销。
    - 新建/删除图层、PSDX 整档恢复走 `DocSnapshot` 全量快照，`Layer.packed`（Arc）与 `Layer.fill` 一起克隆/恢复，天然一致。
  - 用户直接用画笔/像素工具在填充层上画像素时：原像素落盘逻辑会写 `baked` 或笔迹，为避免参数与像素撕裂，在像素落盘前若 `fill.is_some()` 则执行 `rasterize_fill_to_baked`（把当前填充像素固化进 `baked`、清空 `packed`）并置 `fill = None`（等价 PS「栅格化填充图层」，可在撤销中恢复填充层属性）。

### 3.2 模糊罩层 `AdjustmentSpec::GaussianBlur(BlurLayerParams)`

在 `crates/psd-composite/src/adjustments.rs` 新增：

```rust
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BlurLayerParams {
    pub radius: f32, // 模糊半径（文档像素，1.0..=200.0），新建默认 16.0
}
// AdjustmentSpec 新增变体：GaussianBlur(BlurLayerParams)
```

- **为什么放进 `AdjustmentSpec` 而不是给 `CompositeLayer` 加新字段**：
  - 全仓库 17 处 `CompositeLayer { ... }` 字面量零改动；`Layer.adjust` 字段直接承载；`LayerProps.adjust`、`PsdxLayerExtra.adjustment`（serde 自动序列化新变体）、`composite_stack` 的混合模式/不透明度/剪贴组/隔离组/CPU 回退全部直接复用。
  - `apply_adjustment_rgba` 新增分支：对传入 RGBA 缓冲做**预乘 alpha 的三次盒模糊近似高斯模糊**（或复用可分离滑窗盒模糊 `O(N)` 三通道 RGBA，半径按 `radius` 换算，避免大半径 `gaussian_blur` 的多次全图 f32 分配开销；具体实现：预乘 RGBA 转 f32 平面 → 3 次 box blur（水平+垂直滑窗）→ 反预乘回 u8）。
    - 输入是 `acc.to_vec()`（下方图层已合成结果），模糊完交给外层 `blend_adjusted_onto(acc, &adj_buf, l.mode, l.alpha, &mask)`，按**不透明度 × 蒙版权重 × 混合模式**混回——蒙版涂黑处保留原清晰图、涂白处变模糊，配合渐变蒙版（黑白渐变）即可做「上清晰下模糊」的电影景深过渡。
- PSD 导出处理：`GaussianBlur` 不是 PS 标准调整参数块，因此**导出 `.psd` 时不写假参数块**，而是沿用现有「作用于下方像素」的合并逻辑把模糊效果烘入下方图层像素（视觉 100% 一致，撤销/原 PSDX 不受影响）；内部 `.psdx` 保存仍存活的 `adjust` 参数。

### 3.3 调整图层（含模糊罩层）与图层蒙版整合

现状：PSD 导入的调整层用 `adj.mask` 做权重，但 `layer_info_bar` 的蒙版按钮对 `has_adjust` 禁用了「添加图层蒙版」，且合成时忽略宿主 `layer.layer_mask`。

方案：
1. `layer_info_bar` 蒙版行去掉 `!has_adjust` 限制，让调整图层/模糊罩层也能像普通图层一样**添加、绘制、编辑图层蒙版**（蒙版编辑底层 `Stroke.layer_mask_target` 已支持任意层）。
2. 在 `pstouch.rs` 构建 `CompositeLayer` 的两个主合成点（`pstouch.rs:2723` 附近与 `pstouch.rs:4537` 附近，以及检查是否还有遗漏的 `l.adjust.as_ref()` 传参点）：
   - 若 `l.adjust.is_some()` 且 `l.layer_mask` 存在且启用且密度>0：在局部 `Vec<AdjustmentLayerData>` 中构造克隆的 `adj`，将其 `mask` 与 `layer_mask` 的全画布有效权重逐像素相乘（权重公式复用 `LayerMaskData` 的羽化/密度/反相语义：有羽化用 `m.effective_canvas(dw,dh)`，否则用 `density_weight(sample_raw, density)` 及 `m.invert`），把 `CompositeLayer.adjustment` 指向这份合并后的 `AdjustmentLayerData`；`CompositeLayer` 生命周期仅在栈构建到 `composite_stack` 调用之间，局部 Vec 活得足够久。
   - 若无 `layer_mask` 直接借用原 `l.adjust.as_ref()` 零拷贝。
3. 导出 `.psd` 时该调整层的 `spec.mask`（写为 PSD `-2` 用户蒙版）同样取 `adj.mask` 与 `layer_mask` 的合并灰度结果（整幅或紧包围盒 `MaskSpec`，`default_color=255`），保证在 Photoshop 里重新打开时蒙版遮挡范围一致。

---

## 4. 手机端 UI 与入口设计（不改原按钮位置）

### 4.1 图层面板底部 `⊕` 加号（「添加图层」窗口）

原按钮顺序固定不变：`照片图层、空白图层、复制图层、选区图层、导出到素材库、从素材库导入、新增文本图层、完成`。

在「新增文本图层」之后、「完成」之前追加 3 个入口：
1. `新建调整图层…`：点击后**在同一窗口内切换为类型选择页**（避免手机弹窗叠弹窗），列出 13 项（每项带一句话作用说明）：
   - 12 种标准调整层：色阶、曲线、色相/饱和度、亮度/对比度、曝光度、反相、黑白、色彩平衡、自然饱和度、通道混合器、色调分离、阈值；
   - 第 13 项：`模糊罩层（柔焦/背景虚化）`（标注「非破坏模糊，配蒙版可局部虚化」）；
   - 顶部提供「← 返回添加图层」按钮。
2. `新建渐变填充图层`：立即新建一层渐变填充（默认给带透明/双色过渡的氛围预设，如「青蓝→暖橙」或「柔光紫粉」，初始混合模式为「正常」但给适中参数让用户立刻看见一条渐变层，可切柔光/叠加），并弹出填充参数面板。
3. `新建纯色填充图层`：立即新建一层纯色填充（默认柔和暖色或中性灰），并弹出填充参数面板。

- **插入位置**：插入到当前选中图层 `current_layer` 的**上方**（`idx = current_layer + 1`），选中新层，`current_layer = idx`，`push_undo` 记录完整结构快照（支持一步撤销）；若当前文档含调整层导致缩略图缓存逻辑特殊，沿用现有插入图层辅助函数或手工 `self.layers.insert(idx, nl)` + 选中/脏标记。
- **初始参数策略**：12 种标准调整层用「轻度可见的非恒等默认值」创建，避免用户加上去画布毫无反应误以为没生效（例如亮度对比度 `brightness: 12`，自然饱和度 `vibrance: 30`，色相饱和度 `saturation: 18`，色阶 gamma `1.12`，色彩平衡中间调偏暖，曲线轻微提亮，黑白/反相/色调分离/阈值本身即明显变化；滑杆拉回 0/默认即可无影响）。创建后自动设置 `self.adjust_layer_open = true` 打开参数窗并弹出轻提示「已添加调整图层：只影响下方图层，参数可撤销」。
- **调整图层在面板行内标识**：非像素调整/模糊层没有像素缩略内容（全透明），在图层名称前加 `[调整]` / `[模糊]` 文本标签（或复用现有名称前缀判断展示，检查 `layer_panel` 名称绘制处不要改动实际 `layer.name` 数据，仅绘制显示名加前缀）；填充层因有真实 `packed` 像素，缩略图直接显示渐变/纯色预览。
- 新建填充层插入同样位置、记撤销，自动打开填充参数窗。

### 4.2 图层属性底栏 `layer_info_bar` 配合

- 行 3 按钮区左侧：
  - 若 `l.fill.is_some()`：在靠前位置显示蓝底 **「填充参数」** 按钮 → 打开 `fill_window`（与调整层「调色参数」并列清晰，普通像素层不显示）。
  - 调整/模糊层原「调色参数」按钮：模糊罩层时文案显示为 **「模糊参数」**，普通调整层保持「调色参数」；调整图层保留原有「✖ 删除（红底直删）」「绿色完成」「图层效果」等按钮位置与行为。
- 蒙版行：对 `has_adjust` 同样开放「添加图层蒙版」，让模糊罩层与调整层都能局部蒙版化。

### 4.3 参数编辑弹窗（复用底部弹窗模式，不遮画布，实时预览）

1. **调整/模糊参数窗 `adjust_layer_window`**：
   - 匹配新增 `GaussianBlur(p)`：标题「模糊罩层 · 高斯模糊」，滑块「模糊半径」`2.0..=200.0`（步进 1.0），下方提示「涂黑蒙版区域保持清晰；开启图层蒙版可只模糊背景、保留人脸」。右上角「✕ 关闭」维持原样（用户本次只要求图层属性底栏的关闭改完成，参数浮窗不动原习惯）。
2. **填充参数窗 `fill_window`**（新增，字段 `fill_layer_open: bool`）：
   - 位置仿 `adjust_layer_window`（左下锚定 `BAR_H` 上方，宽度 `sw(332)`，背景深色半透明窗框，最高高度限制）。
   - 纯色模式：色块选择器 `ui.color_edit_button_srgba`（RGB）+ 8 个常用快捷色卡按钮。
   - 渐变模式：
     - 类型下拉：线性 / 径向 / 角度 / 反射 / 菱形；
     - 角度滑杆 `0..360°`、缩放松滑杆 `20%..200%`、反向开关 `Rvs`、水平/垂直偏移微调滑杆（-50%..50%）；
     - 颜色预设一排（青橙、紫粉、落日、黑白压暗、彩虹、自定义色）；
     - 首尾两色取色器（改 `stops` 首尾颜色）+ 可选「启用中间色标」（在 `0.5` 位置插入/移除中间色标，点击色块改中间色）；
     - 首尾不透明度滑杆（0..100%，写 `opacity` 色标）——可做从全透明到浓色的「渐隐氛围罩」，或者两端浓中间透明。
   - 参数有任何变化：重渲染 `packed` 像素并 `push_props_undo("填充参数", before, true)`（合并连续拖动为一步撤销），置 `mark_composite_dirty()`、`thumb_dirty` 等。底部「完成」按钮关闭窗口（纯 UI 关闭不另记撤销）。

### 4.4 填充层的像素直改保护

- 在画笔/橡皮等直接写图层像素的提交处（如 `bake_strokes` / 笔迹应用落点）检测目标层 `fill.is_some()`：先把当前填充像素固化并置 `fill = None`（转为普通像素层），再写入笔迹像素，确保填充参数和像素永远一致、撤销可恢复。或者更简单稳妥：对 `fill.is_some()` 层禁用直接落笔并轻提示「填充图层请用「填充参数」调整或用「图层蒙版」局部擦除；也可在属性里「栅格化填充」」，同时在填充参数窗提供「栅格化为像素层」按钮（走 `push_undo` 全量快照，把 `fill=None` 并保留像素）。
  - **定案采用后者（蒙版擦除 + 参数窗「栅格化填充」按钮）**：不侵入画笔落盘热路径、零像素错位风险，并且用户可以用刚做好的**图层蒙版**随时擦出局部渐变效果（PS 里也是强烈推荐用蒙版而不是涂改填充层本体）。

---

## 5. PSD 与 PSDX 双格式读写细则

### 5.1 内部保存（`.psdx` LMET）——100% 无损非破坏

- `PsdxLayerExtra` 增加 `#[serde(default)] pub fill: Option<psd_composite::paint::FillLayerData>`；
- `extras.iter().all(|e| ...)` 的空判断追加 `&& e.fill.is_none()`；
- 保存 LMET 时填 `fill: l.fill.clone()`；导入 PSDX 回填 `nl.fill = extra.fill.clone()`（像素流本身已保存图层 RGBA 到 PSD 部分，因此重开即有正确像素；一旦用户拖动填充滑杆，`render_fill_into_layer` 会用参数重算 `packed` 并清 `baked`）；
- 模糊罩层随 `PsdxLayerExtra.adjustment` 的 `serde` 自动保存/恢复 `AdjustmentSpec::GaussianBlur`。
- `reset_doc_state` 无需重置图层字段；新增 App 字段 `fill_layer_open: bool` 在 `reset_doc_state`、`dismiss_modeless_popups` / `dismiss_popups_on_outside_press` 等关闭属性类弹层的位置同步关闭（与 `adjust_layer_open` 并列处理：line 12620 `self.adjust_layer_open = false` 处加 `self.fill_layer_open = false`；`layer_info_open` 关闭连带关闭 `fill_layer_open`）。

### 5.2 导入 PSD

- `crates/io/src/psd.rs` 的 `Imported` 增加 `pub layer_fills: Vec<Option<psd_composite::paint::FillLayerData>>`（注意所有构造 `Imported` 的位置同步初始化 `Vec`）；`psd.rs` 解码 job 里当 `solid.is_some() || grad.is_some()` 时记录 `Some(FillLayerData::Solid{rgb})` 或 `Some(FillLayerData::Gradient(g))` 并照旧输出渲染后的 `rgba`（保持像素字段不变，其它消费方零影响）。图案填充 `PtFl` 本次仍按像素导入（不在新参数模型内）。
- `apps/tracedraw/src/pstouch_io.rs` 的 `ImportedLayer` 增加 `pub fill: Option<FillLayerData>`；`pstouch.rs` 两处 PSD 导入映射（`nl.adjust = il.adjustment` 附近）设 `nl.fill = il.fill.clone()`（像素 `baked`/`packed` 保留原渲染结果，参数可随时重算）。

### 5.3 导出标准 `.psd`

在 `crates/io/src/psd_adjust.rs`（将 `mod psd_adjust` 改为 `pub mod psd_adjust`）新增三个纯函数，全部用**现有解析器的精确格式反向编码**：

1. `pub fn adjustment_tag_blocks(spec: &AdjustmentSpec) -> Vec<rust_motion_psd::TaggedBlock>`（`GaussianBlur` 返回空 Vec，由导出层另作像素烘合处理）：

| 变体 | PSD 块 key | 字节布局（严格对照 `parse_adjustment`） |
|---|---|---|
| `Invert` | `nvrt` | 4 字节 `[0,0,0,0]`（parse 只查块存在性，PS 标准写 4 字节版本 0） |
| `Levels` | `levl` | `u16(2)` + 29 组 × 5×`u16`（每组：`in_lo, in_hi, out_lo, out_hi, round(gamma*100)`）。第 0 组为 master（offset 2），第 1..3 组为 R/G/B 通道（offset 12/22/32，无自定义通道时写恒等 `(0,255,0,255,100)`），其余写恒等，总长 292 字节 |
| `Curves` | `curv` | 写 version=1 点列模式：`is_map=0`（1B）、`version=u16(1)`、`channel_mask=u32`（bit0 master 恒写，bit1..3 仅当对应 `channels[c]` 有非空点列时置位）→ 按 bit 顺序逐通道写 `u16 n` + n 组 `(u16 out_y, u16 in_x)`（点列先按 x 排序、去重、限制 2..=64 点，超出用均匀抽样） |
| `HueSat` | `hue2` | `u16(2)` + `colorize u8` + `pad 0u8`（共 4 字节头，offset 2 为 colorize 标志）+ colorize 组 `(ch,cs,cl)` 三个 `i16`（offset 4..10）+ master 组 `(mh,ms,ml)` 三个 `i16`（offset 10..16，非 colorize 时写 master hue/sat/lightness，colorize 时也写同一组保证兼容）+ 6 个 `bands` 各 7 个 `i16`（`bl,tl,tr,br,hue,sat,lightness`，14B）= 100 字节 |
| `BrightnessContrast` | `CgEd` + `brit` | 同时写两块：`CgEd` 为 `[u32(1)] + VersionedDescriptor("CgEd")`（键 `Brgh` double、`Cntr` double、`useLegacy` bool），`brit` 为 4 字节 `i16 brightness, i16 contrast`（供老版 PS 读取；parse 优先读 `CgEd`） |
| `Exposure` | `expA` | 14 字节：`u16(1)`（offset 0..2）+ `f32 be exposure`（offset 2..6）+ `f32 be offset`（6..10）+ `f32 be gamma`（10..14） |
| `BlackAndWhite` | `blwh` | `[u32(1)] + VersionedDescriptor("blwh")`，键：`Rd  `、`Yllw`、`Grn `、`Cyn `、`Bl  `、`Mgnt` 各为 double（百分值原样，如 40.0），`useTint` bool，`tintColor` 为 `Descriptor("RGBC")` 带 `Rd  `、`Grn `、`Bl  ` double（0..255 数值，`color_of_key` 原样除 255） |
| `ColorBalance` | `blnc` | 20 字节：9 个 `i16`（`shadows[3]` 于 0..6、`midtones[3]` 于 6..12、`highlights[3]` 于 12..18）+ `preserve_luminosity u8`（offset 18）+ `0u8` 补齐（offset 19） |
| `Vibrance` | `vibA` | `[u32(1)] + VersionedDescriptor("vibA")`，键 `vibrance` double、`Strt` double（Strt 对应 saturation） |
| `ChannelMixer` | `mixr` | 44 字节：`u16(1)`（offset 0..2）+ `mono u16`（offset 2..4）+ 4 行 × 5 列 `i16`（row 0..3 写 R/G/B 行；每行前 3 列（col 0..2）写 `rows[r][c]`，col 3 写 0（mono 权重可写 0），col 4 写 `constant[r]`；第 4 行（row=3）写 5 个 0 补齐到 `4+20*2=44` 字节长度门槛） |
| `Posterize` | `post` | 2 字节 `u16`（`levels.round().clamp(2,255)`） |
| `Threshold` | `thrs` | 2 字节 `u16`（`level.round().clamp(1,255)`） |

2. `pub fn solid_fill_block(rgb: [f32; 3]) -> rust_motion_psd::TaggedBlock`：`SoCo` 块，`[u32(1)] + VersionedDescriptor`，根 `Descriptor::new("SoCo")` 带 `"Clr "` → `RGBC`（`Rd  `、`Grn `、`Bl  ` 为 `rgb*255.0` 的 double）。
3. `pub fn gradient_fill_block(spec: &GradientSpec) -> rust_motion_psd::TaggedBlock`：`GdFl` 块（注意 key 是 **`GdFl`**，不是 `GrdF`），`[u32(1)] + VersionedDescriptor`，根 `Descriptor::new("GdFl")`：
   - `Type`：`Value::Enumerated { type_id: Id::new("GrdF"), value: Id::new(match kind { Linear=>"Lnr ", Radial=>"Rdl ", Angle=>"Angl", Reflected=>"Rflc", Diamond=>"Dmnd" }) }`；
   - `Angl` double、`Scl ` double（`scale*100.0`）、`Rvs ` boolean、`Ofst`（Descriptor 含 `Hrzn` double=`offset_x*100`、`Vrtc` double=`offset_y*100`）；
   - `Grad` descriptor（`"Grd "`）：`Nm  ` UnicodeString 或省略（parse 不读 Nm），`Clrs` List：每项 Descriptor 含 `Lctn` Integer(`(loc*4096.0).round()`) + `Clr ` Descriptor(`RGBC` 颜色 double*255)；`Trns` List：每项 Descriptor 含 `Lctn` Integer + `Opct` Double(`op*100.0`)（`opacity` 为空时写默认 `(0,100),(1,100)`）。

- 导出结构体扩展：
  - `tracedraw_io::psd::PsdExportLayer` / `PsdExportTightLayer` 增加 `pub adjustment: Option<&'a AdjustmentSpec>` 和 `pub fill: Option<&'a FillLayerData>`；更新所有构造点（库内 2 处 + `pstouch_io.rs` 1 处 + `pstouch.rs` 测试约 5 处）补上字段（用 `None` 或实际值）。
  - `pstouch_io::ExportLayer` 增加 `pub adjustment: Option<AdjustmentLayerData>` 与 `pub fill: Option<FillLayerData>`，构造 `PsdExportLayer` 时传入引用，同时给调整层构造合并后的 `MaskSpec`（`adj.mask` 与 `user_mask` 合并）写入 `spec.mask`。
  - `layers_to_psd` 与 `layers_to_psd_tight` 在拼 `LayerSpec` 时：
    - 若 `adjustment` 为真（且非 GaussianBlur）：写入 `adjustment_tag_blocks(spec)`，像素本来就是 `rgba`（传全 0 透明缓冲 → 自动压成 1×1 透明记录），写 `spec.mask`；**不烘到其它图层，独立作为一层 push**。
    - 若 `fill` 为真：写入 `SoCo` 或 `GdFl` 块（其它 `TySh`/`user_mask` 逻辑照常，像素照常写当前渲染的 RGBA 保证任何查看器都看到正确填充效果）。
- `pstouch.rs` 导出 PSD 主逻辑：
  - 原 `if format == ExportFormat::Psd && !self.layers.iter().any(|l| l.adjust.is_some())` 紧凑分支条件扩展为同时要求**没有模糊罩层**（普通填充层可以留在紧凑路径，给 `PsdExportTightLayer` 传 `fill`；为简单稳妥也可统一在有 `fill` 时走带参数支持的分支——实施时统一让紧凑分支传 `fill` 引用，含调整层（含模糊层）才走下方通用分支）。
  - 通用分支 `for layer in &self.layers` 中 `if let Some(adj) = &layer.adjust`：
    - 若 `matches!(adj.spec, AdjustmentSpec::GaussianBlur(_))`：保持原「作用于下方像素」烘合逻辑（对下方可见像素 `apply_adjustment_rgba` + `blend_adjusted_onto` 带合并蒙版权重），并 `continue` 不单独成行，同时在导出完成的提示里附带一句「模糊罩层在 PSD 中已按像素烘合（PSDX 内保留活参数）」；
    - 其它 12 种标准调整层：**不再烘合、不再 `continue` 丢弃**，改为向 `exp_layers` push 一条独立调整层记录（`adjustment: Some(adj)`、透明像素、正确的 `opacity/blend/visible/clipped/groups/user_mask` 或合并 mask）。注意 PSD 图层顺序：确认 `exp_layers` 从底到顶 push，与 `self.layers` 索引顺序一致（原代码 `for layer in &self.layers` 且合并时下层先 push，顺序一致直接 push 在下方图层之后即可）。
  - 导出的扁平合成预览 `composite` 仍用 App 实时 `comp_buf`（已包含所有活效果层），保证 PS 缩略预览正确。

---

## 6. 边界与回归风险防护

1. **填充层 `baked` 优先级陷阱**：任何把 `fill` 参数重算进 `packed` 的地方都必须同时 `baked = None`；导入 PSDX 时若像素在 `baked`，首次改参数重算前先把像素源切干净。
2. **调整图层不可参与像素移动/栅格化/合并异常**：沿用现有 `l.adjust.is_some()` 判断。填充层有真实像素，允许移动/合并，但移动填充层后若再改填充参数会重铺全画布——因此填充层一旦做过位移/变换像素写入（`baked` 非空或 `strokes` 非空），在参数重算时以当前图层参数重新铺满（或位移后提示「填充层参数铺满画布」；默认重算铺满并清 `baked` 符合「填充参数」直觉）。
3. **分组归属与可见性**：新建调整/模糊/填充层时复制当前选中层的 `group_path`（放进同一组同一位置），保证插在组内时归属正确；删除/撤销沿用原逻辑。
4. **蒙版编辑态与参数窗**：进入蒙版编辑（`active_mask_layer`）时像素/参数滑杆走原有安全逻辑，`fill_layer_open` 关闭避免窗口重叠。
5. **性能**：`apply_adjustment_rgba` 模糊分支只在存在该调整层时执行，CPU 合成每次全量对已是大画布常规操作；模糊用 O(N) 滑窗三次盒模糊，避免半径 200 时暴力卷积卡死。填充层像素只在参数变化时重算一次并缓存在 `Arc<ExtBuf>`，静止帧零重算。

---

## 7. 测试计划（实现后逐项跑通）

1. `crates/io`（`psd_adjust.rs` 测试模块）：
   - 12 种 `AdjustmentSpec`（含非默认参数：分通道色阶、多点曲线、彩色化/分带色相、CG Ed 现代亮度、曝光、黑白 tint、色彩平衡、自然饱和度、通道混合器 mono、色调分离、阈值、反相）经 `adjustment_tag_blocks` 写入 `LayerSpec.extra_blocks` 生成真实 PSD 字节 → `PsdFile::from_bytes` + `parse_adjustment` 解析回来 → 参数逐项相等（浮点容差 <0.01 或整数精确）。
   - `SoCo` / `GdFl` 块经同样路径生成 PSD → `parse_solid_fill` / `parse_gradient_fill` 解析回颜色与渐变参数一致。
2. `crates/psd-composite`：
   - `GaussianBlur` 在带棋盘/左右黑白边界图上执行后边界梯度降低（方差变小）、全透明像素不污染 RGB；`composite_stack` 中模糊罩层配半权重 mask 与 `clipped` 只模糊目标基底组；纯透明底层模糊 alpha 正确。
3. `apps/tracedraw`（`pstouch.rs` 测试模块）：
   - 新建调整层（12 种 + 模糊罩层）：插入在 `current_layer` 上方、选中状态、自动打开 `adjust_layer_open`、撤销一步后图层数与选中恢复原样；
   - 调整层加图层蒙版：蒙版涂黑处下方像素不被调整层改变；
   - 新建渐变/纯色填充层：像素确实铺满画布且与下方底色混合出预期颜色；修改 `fill` 参数后 `packed` 更新且 `baked` 被清；撤销恢复参数与像素一致；PSDX 内部往返保留 `fill` 参数与模糊 `adjust` 参数；
   - 导出 `.psd` 含标准调整层时，导出的 PSD 字节用 `tracedraw_io` 重新 `parse`：调整层数量与类型保留（未消失、未只烘像素），图层总数包含独立调整层；
   - UI 渲染冒烟：加号弹窗含新入口、窄屏属性栏/填充窗/调整窗宽度不超屏幕（复用 `narrow_bottom_bar_regress_tests` 模式）。
4. 回归：`group_visibility_tests`、`narrow_bottom_bar_regress_tests`、`layer_reorder_tests`、`merge`、文字与字体测试、`cargo check --target aarch64-linux-android`。

## 8. 实施顺序（按此文档逐步执行）

- 阶段 A：`psd-composite`（`FillLayerData`、`BlurLayerParams` / `AdjustmentSpec::GaussianBlur` 及渲染/模糊实现）→ 跑该 crate 测试。
- 阶段 B：`tracedraw_io`（`psd_adjust` 块生成器 + round-trip 单测、`Imported.layer_fills`、`ExportLayer`/PSDX `fill` 字段）。
- 阶段 C：`pstouch.rs` 与 `pstouch_io.rs` 数据挂载（`Layer.fill`、`LayerProps.fill`、重建像素函数、撤销接入、PSD 导入映射、蒙版权重合并合成）→ 编译。
- 阶段 D：UI（加号弹窗三个新入口与类型选择子页、属性栏「填充参数/模糊参数」按钮、填充参数窗、调整窗模糊滑块、`adjust_layer_open`/`fill_layer_open` 弹层生命周期清理）+ 导出 PSD 双路径保留调整层/填充层 → 全量测试 + Android 交叉检查。
- 阶段 E：将实施结果与测试结果回写到本文档「实施记录」一节；不擅自 `git commit/push`，等用户明确说「打包」再构建 APK。

---

## 9. 实施记录（已完成代码与测试，未出 APK、未 git 提交）

### 已落地代码
- **核心效果参数（`crates/psd-composite`）**
  - `paint.rs`：新增 `FillLayerData`（`Solid` / `Gradient(GradientSpec)`），带 `render_rgba` 与默认青橙双色渐变。
  - `adjustments.rs`：新增 `AdjustmentSpec::GaussianBlur(BlurLayerParams)`（默认半径 16）；实现 `apply_blur_overlay_rgba`（预乘 alpha 的 3 次可分离滑窗盒模糊，线性 O(N)，避免透明黑边）与 `spec.apply_with_dims(rgba, w, h)` 分发入口；`masks.rs` 合成器 8 处调整调用统一改走 `apply_with_dims`，普通 12 种路径结果不变。
  - 填充层像素存入 `packed`（`Arc<ExtBuf>` 全画布，零拷贝共享），`baked` 清空；`Layer.fill` 字段同步进 `LayerProps`，`apply_props` 恢复参数时自动重算像素（undo/redo 像素严格同步），滑杆参数用 `push_props_undo` 合并撤销。
- **PSD 编码与双格式读写（`crates/io`、`pstouch_io.rs`）**
  - `psd_adjust.rs` 设为 `pub mod`，新增 `adjustment_tag_blocks`（12 种标准块 `nvrt/levl/curv/hue2/CgEd+brit/expA/blwh/blnc/vibA/mixr/post/thrs` 精确编码）、`solid_fill_block`（`SoCo`）、`gradient_fill_block`（`GdFl`，`Value::UnitFloat` 角度/百分比与 `Clrs/Trns` 色标列表）。
  - `Imported.layer_fills` 平行数组在导入 PSD 时从 `SoCo`/`GdFl` 提取活填充参数（像素照旧解码）；`PsdExportLayer`/`PsdExportTightLayer`/`ExportLayer` 增加 `adjustment`/`fill` 字段，导出时写入原生块，`merged_adjustment_mask` 把 `adj.mask` 与宿主 `user_mask` 合并写为 PSD `-2` 蒙版。
  - 导出 `.psd`：12 种标准调整层**独立成层写出**（像素自动压成 1×1 透明记录，参数在原生块中），不再烘进下方像素；`GaussianBlur` 模糊罩层因非 PS 原生调整块，导出 `.psd` 时按合成像素烘入下方并在日志说明；`.psdx` 内部保存 `LMET` 新增 `fill`（`#[serde(default)]`），模糊罩层随 `adjustment` serde 无损保留。
- **手机 UI（`apps/tracedraw/src/pstouch.rs`）**
  - 图层面板底部 `⊕`「添加图层」窗口末尾（完成上方）追加：「新建调整图层…」（进入同窗口 13 项子页：12 种调整 + 模糊罩层，带「← 返回添加图层」）、「新建渐变填充图层」、「新建纯色填充图层」。新建均插在当前层上方、继承组归属、选中并自动弹参数窗、一步撤销可删。
  - 图层属性行 3：调整层显示「调色参数」（模糊罩层显示「模糊参数」），填充层显示「填充参数」（与调色窗互斥打开）；蒙版行对调整层开放「添加图层蒙版」。
  - 图层列表显示名对调整/模糊层加 `[调整]`/`[模糊]` 前缀（仅显示用，不改数据），缩略图左上角加「调/糊」角标。
  - 新增 `fill_layer_window`：纯色取色+色卡；渐变类型/角度/缩放/反向/首尾色/可选中间色/首尾透明度/5 组快捷配色；以及「栅格化为普通像素图层（可撤销）」。调整参数窗新增模糊半径滑块（1~200）。

### 测试记录（全部通过）
- `crates/io` `psd_adjust`：12 种调整参数（含分通道色阶、多通道曲线、彩色化/非彩色化分带色相、legacy/modern 亮度对比、黑白 tint、色彩平衡、自然饱和度、通道混合器、色调分离、阈值、反相）与 `SoCo`/`GdFl` 块经真实 `PsdBuilder` 写出再 `parse` 全部 round-trip 一致；`tracedraw-io` 全量 **201 过 / 0 失败 / 1 忽略**。
- `psd-composite` 全量 **36/36**（含新增模糊边缘对比度降低与不透明 alpha 保持测试）。
- `pstouch` 新增 4 个集成测试全过：①新建反相调整层合成、全黑蒙版完全遮挡、导出 PSD 回读保留活调整层、撤销删除；②纯色/渐变填充渲染、参数撤销同步恢复像素、PSDX/PSD 回读 `fill` 参数；③模糊罩层柔化边缘+蒙版局部保护+PSDX 保留活模糊参数；④填充窗与调整子页多帧渲染冒烟。
- 回归全绿：`narrow_bottom_bar_regress_tests` 37/37、`group_visibility_tests` 23/23、`layer_reorder_tests` 1/1、`merge` 42/42、`popup_dismiss_tests` 5/5、`online_font` 8/8、`font_import` 1/1、`text_entry_split_more` 1/1、`mask` 过滤测试；Android `aarch64-linux-android` `cargo check` 通过（exit 0）。

## 10. 后续变更：移除模糊罩层（保留 12 种标准调整与填充图层）

- 按用户要求「官方没有模糊图层，把模糊图层直接去掉，省的烘入时出现错误」：完整移除 `AdjustmentSpec::GaussianBlur` / `BlurLayerParams` / `apply_with_dims` / `apply_blur_overlay_rgba` 及模糊专用测试；`masks.rs` 与 `adjustments.rs` 合成调用完全还原为 `apply_adjustment_rgba`（与分支 HEAD 零差异）。
- 新建调整图层子页恢复为 **12 项 PS 标准调整**（子页 code 匹配范围由 `(20..33)` 改为 `(20..32)`，覆盖 20..=31 共 12 项）；图层属性按钮统一回「调色参数」，缩略图角标统一「调」、名称前缀统一「[调整]」。
- PSD 导出不再存在任何像素烘合特殊分支：所有 `layer.adjust` 一律写原生调整参数块独立成层；`psd_adjust.rs` 删除 `GaussianBlur` 空块分支。调整层与宿主图层蒙版的合并 `adj_with_host_mask` 仍保留，供主合成栈 12 种调整层响应图层蒙版使用。
- 验证：`psd-composite` 35/35、`tracedraw-io` 201 过/1 忽略、`effect_layers` 4/4、`outside_canvas_tests` 12/12（串行 `adjust` 11/11）通过。
