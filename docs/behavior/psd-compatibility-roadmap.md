# PSD 兼容性分阶段移植规划

> 目标：让 Android 复刻版尽可能接近 Photoshop 的 PSD 显示与编辑体验——**能看到的尽量看到、能编辑的尽量可编辑、导出的 PSD 在 Photoshop 中能正常打开并保留图层语义**。
> 配套文档：[`psd-layer-parameters.md`](psd-layer-parameters.md)（参数清单）、[`psd-import.md`](psd-import.md)（当前实现说明）。
> 原则：不追求复刻 Photoshop 全部专业功能，按「画面一致性 → 图层可编辑性 → 导出保真度」递进；每阶段独立可编译、可测试、可回滚。
> **两条铁律**：
> 1. **界面位置与触控逻辑合理（允许新增调节面板）**：不改手机版原有按钮位置与触摸/手势习惯；已支持的参数应当提供可正常调节的界面。新调节入口优先在**底栏图层属性条原按钮组末尾**追加按钮，参数窗**贴在底栏上缘弹出**（复用画笔设置的移动端弹窗形态），用大号触控滑块/开关实时预览，并接入合并式撤销；不照搬桌面版停靠面板，不把功能塞进不合适的位置。
> 2. **以通用 PSD 标准为主**：内部参数、混合模式、剪贴/蒙版标志、导出方式一律以真实 Photoshop PSD 规范为准；手机版原先为私有格式（PSDX）做的钳制、简化或错误写法可以直接替换或去除，不为了死板兼容旧版牺牲通用格式正确性。

## 1. 开源资产与能力盘点

### 1.1 已移植进项目：`crates/psd`（rust-motion-psd 1.3.0，14K SLoC）

| 模块 | 已具备能力（可直接使用） | 当前是否已接入应用 |
|---|---

### Stage 4 · 文字层可编辑化（✅ 已完成，TySh / EngineData）

**画面收益**：★★★★☆（从「死像素文字」升级为「能改字、能换字号」的复刻版文字图层）

| 项 | 内容 |
|---|---|
| **来源** | `rust-motion-psd/src/descriptor.rs` + `tagged.rs`（`TySh` 块）；`ag-psd/src/text.ts` + `engineData.ts`（EngineData 二进制字典解析） |
| **落地位置** | `crates/psd-composite/src/text.rs`；`crates/io/src/psd_text.rs`；`pstouch_io.rs` 把文本填入 `ImportedLayer::text`；`pstouch.rs` 填充 `Layer::text`（**应用已有此字段**） |
| **操作步骤** | ① 解析 `TySh` 描述符：字体名、字号、颜色、字距、行距、对齐、变换矩阵；② 解析 `Txt2` 的 EngineData 得到实际字符串与逐段样式；③ 映射到应用 `TextAttrs`（color/bold/italic/align）+ 字号 + 内容；④ 位置按 `TySh` 变换矩阵与图层 bbox 换算；⑤ 若解析失败仍保留栅格缓存作为像素层（不丢画面）；⑥ 导出：把 `Layer::text` 写入 `TySh`（可先用 ag-psd 的写法，Photoshop 打开会提示「更新文字」并重绘，或同时写入栅格缓存保证不提示） |
| **数据结构** | `ImportedLayer` 增 `text: Option<ImportedText>`；`ExportLayer` 增 `text: Option<...>` |
| **验收** | 导入含中文/英文文字层的 PSD 后，「文本」入口可直接编辑；导出后 Photoshop 识别为文字层 |
| **落地与验收结果** | 新增 `psd-composite/src/text.rs`：安全深度/节点上限的 EngineData 解析器（兼容 UTF-16BE BOM、字节转义、转义括号、无外层 `<< >>` 的 condensed 字典）、`TySh` 解码与 `TySh`+新 EngineData 编码器。解析 `Txt ` 与 `Editor.Text`（去掉 Photoshop 固定末尾单个 `\r`、`\r`→`\n`）、首个样式段的 FontSize/FauxBold/FauxItalic/FillColor（RGB/灰度/CMYK）/Tracking（÷1000 为 em 字距）/AutoLeading 与 Leading、段落 Justification（PS 0左/1右/2中 → 应用 0左/1中/2右）和段落框 `BoxBounds` 宽度。导出写入标准 `TySh`（version 1、6×f64 变换、50、`TxLr` 描述符、warp 描述符、4×f32 框坐标）。**显示策略**：导入时 `Layer::text` 写入文字元数据，但 `Layer::baked` 保留原栅格像素（未重排前画面 100% 不变）；点原「文本」入口走现有文字面板实时预览与「应用」，或直接改属性条名称框触发 `retext_layer`。原按钮布局零改动，图层面板自动显示既有 `T` 角标。真实样本（`text.psd` 含俄文层、`pen-text.psd`、`text-simple.psd`、`text-box/src.psd`）全部解析正确；导出文件被第三方 `psd-tools` 回读为 `kind='type'`、文本/换行/字号/颜色正确且像素缓存不变 |
| **多段样式分段编辑（本轮补全）** | `extract_all_runs` 按 `StyleRun.RunArray` + `RunLengthArray`（UTF-16 码元长度）切分文本并逐段继承 `TheNormalStyleSheet` 解析样式，`TextLayerData`/`TextExportData` 新增 `runs: Vec<TextStyleRun>`；`build_engine_data` 写出多段 `/RunArray` 与 `/RunLengthArray`、多字体 `/FontSet`（并兼容数组逗号）。`Layer` 增平行字段 `text_runs` 不破坏原 `Layer::text` 元组；文字条原按钮组末尾追加「分段样式」按钮，底部弹窗提供区间/字号/颜色/粗斜/行距/字距编辑与合并撤销，导出 `TySh` 保留多段样式（画布预览沿用主样式，Photoshop 打开按分段重绘） |

---

### Stage 5 · 填充层与调整层渲染（✅ 主流项已完成）

**画面收益**：★★★☆☆（纯色/渐变填充不再丢失，调整层不再被当成 0 尺寸空层跳过，且调整参数可在手机端实时调节）

| 项 | 落地结果 |
|---|---|
| **落地位置** | 算法：`crates/psd-composite/src/paint.rs`（纯色、线性/径向/角度/反射/菱形渐变 + 色标与透明度标插值）与 `adjustments.rs`（色阶/曲线/色相饱和度/旧版亮度对比度/曝光/反相 LUT 与 RGB 变换、`blend_adjusted_onto` 按图层不透明度×蒙版权重混回）；解析：`crates/io/src/psd_adjust.rs`；识别与全画布生成在 `crates/io/src/psd.rs`；合成栈支持 `CompositeLayer::adjustment` |
| **关键坑（已解决）** | 纯调整层和填充层在 PSD 里常常是 `rect=(0,0,0,0)`、通道仅 2 字节空数据：旧代码在 `px_w==0` 时直接 `continue`，导致调整层消失。现在先识别 `SoCo`/`GdFl`/`levl`/`curv`/`hue2`/`brit`/`expA`/`nvrt` 再决定是否解码像素；调整层携带全画布蒙版权重（用户蒙版含密度/羽化/反转 + 矢量蒙版）进入 `Layer::adjust` |
| **支持参数与手机调节界面** | 色阶 `levl`（主通道 + R/G/B 单通道记录 1..3，先单通道后主通道 LUT）、曲线 `curv` v1（位掩码通道 0 主曲线 + R/G/B 单通道；点对按 `(output_y, input_x)` 还原；`is_map` 表转 33 采样点）、色相/饱和度 `hue2`（区分 `enable` 着色开关与普通 master 参数，着色保留原明度规则）、旧版亮度/对比度 `brit`（精确 127 支点斜率公式）、曝光 `expA`（sRGB 2.2 解码→线性曝光→gamma→编码 LUT）、反相 `nvrt`。调整层选中时，原图层属性条第 3 行出现**「调色参数」**按钮，在底栏上缘弹出对应参数滑块窗口（色阶 5 项、曲线暗/中/亮输出点、色相/饱和度/明度与着色开关、亮度/对比度、曝光/位移/灰度系数），实时作用于下方图层合成结果并支持合并撤销 |
| **填充与导出策略** | 纯色/渐变填充层渲染为整幅画布像素并应用其蒙版（用户可在图层上用原「调整」「替换颜色」等修改），图层不透明度/混合模式/剪贴保留。导出 PSD 时，调整层**不导出占位像素层**，而是把调整结果按不透明度与蒙版权重烘焙进下方已收集的图层像素，避免二次调色 |
| **与 Photoshop 官方内嵌合成图逐像素对照（平均 RGB 误差）** | 色阶 `levels_rgb.psd`（9 个变体含单通道）：**0.309/255**（0% 像素 >16）；曝光 `exposure_rgb.psd`：**0.013/255**（0% >16）；旧版亮度/对比度 `brightnesscontrast_legacy_rgb.psd`：**0.046/255**（0% >16）；着色色相 `huesaturation_colorize_rgb.psd`：**0.473/255**（0% >16）；反相 `invert_rgb.psd`：**0.000**；纯色填充 `solidcolorfill_rgb.psd`：**0.000**；单色透明渐变 `layers/gradient-fill.psd`：平均 **5.458/255**、0% 像素误差 >16 |
| **本轮补全（已落地）** | 现代亮度/对比度 `CgEd`（自然三次样条 + 亮度多项式，修正 `0.5` 系数，对比度范围随 `useLegacy` 切换 -50..=100 / -100..=100）；`hue2` 六色带精确梯形色域蒙版 + 21×21 饱和度组合网格 + HSV/HSL 切换；`blwh` 黑白（六色滑块 + 色调）、`blnc` 色彩平衡、`vibA` 自然饱和度、`mixr` 通道混合器、`post` 色调分离、`thrs` 阈值；`curv` v4 与 `Crv ` 扩展曲线（自然三次样条 LUT，替代原分段线性）；`PtFl` 图案填充层（解码全局 `Patt`/`Pat2`/`Pat3`，RGB/CMYK/Indexed/灰度 + 独立 alpha，按图案锚点/相位平铺并应用图层蒙版）。以上均在原「调色参数」弹窗内以触控滑块可调（色相/饱和度增加主参数 + 6 色带切换），接入合并撤销 |
| **近似与边界（文档明示）** | 色彩平衡 `blnc`、自然饱和度 `vibA` 采用平滑亮度/饱和度响应近似（psd-tools 本身也不渲染这两项）；斜面浮雕 `ebbl`、缎面 `ChFX`、内阴影/内发光为几何近似；渐变叠加/描边的插值方法（`classic`/`perceptual`/`smoothness`）与图案旋转缩放重采样采用近似，真实样本平均 RGB 误差约 2.7~5.9/255；PassThrough 组与组不透明度/调整层交叉、矢量渐变细节仍有残余误差；等高线与噪点仍不绘制。与此相对，现代亮度对比度 `brightnesscontrast_rgb.psd` **0.472/255**、六色带 `huesaturation_bands_rgb.psd` **0.000/255**、曲线 `curves_rgb.psd` **0.783/255**、海报化 `posterize_rgb.psd` **0.454/255**、阈值 `threshold_rgb.psd` **0.006/255**，均达到或优于 psd-tools 对 Photoshop 官方 PNG 的误差 |

---

### Stage 6 · 图层组结构（✅ 主流项已完成）

**画面收益**：★★★☆☆（画面已由 Stage 1/2 改进，此处主要提升「可编辑性」和导出结构保真）

| 项 | 内容 |
|---|---|
| **来源** | `rust-motion-psd/src/tree.rs`（`LayerNode`）+ `builder.rs`（`begin_group`/`end_group`） |
| **落地位置** | `apps/tracedraw/src/pstouch.rs` 的 `Layer` 与图层面板；`pstouch_io.rs` 导入/导出 |
| **操作步骤** | ① `Layer` 增 `group_id: Option<u32>` 与 `is_group: bool`；② 导入时遍历 `layer_tree()`，为组创建分组条目，子层记录父组 ID；③ `rebuild_doc` 按组应用组混合模式（PassThrough / Normal）、组不透明度与组可见性（不再只折叠数值）；④ 图层列表 UI 支持缩进/折叠/展开；⑤ 导出时用 `PsdBuilder::begin_group(GroupSpec)` / `end_group()` 写出真实 `lsct` 分组 |
| **验收** | `group.psd/psb`、`hidden-groups.psd/psb`、`broken-groups.psd/psb`、`artboard-duplicate.psd` 导入后组结构正确、导出后被 psd-tools 识别为嵌套组 |
| **落地与边界** | 不往扁平 `Layer` 列表插入虚拟组伪行（避免破坏既有长按拖动排序、撤销索引与手势命中），而是给 `Layer` 增加 `group_path: Vec<GroupTag>`（外→内记录 `id/name/visible`），导入仍把组不透明度与显隐折算到子层保证合成一致；`Imported`/`ImportedLayer`/`ExportLayer`/`PsdExportLayer` 平行透传组路径。手机端：图层面板缩略图左缘绘制组色条、左下显示嵌套层数角标（不改眼睛和行体触控区）；属性条第 3 行原按钮组末尾追加「📁 组名」按钮，一键切换当前所属内层组全部成员的显隐（合并为一条撤销）。导出 `layers_to_psd` 按相邻图层公共组前缀调用 `PsdBuilder::begin_group`/`end_group` 写出真实 `lsct` 嵌套文件夹（组不透明度已折入子层故文件夹写 255、混合模式写 PassThrough、组自身显隐保留）。真实 `group.psd` 与 `hidden-groups.psd` 经导入→导出后，`psd-tools` 回读组名、组显隐、子层数、总图层数与源文件完全一致。跨组拖层时同一组可能被拆成两段同名文件夹 |
| **本轮补全（已落地）** | ① `GroupTag` 增加 `pass_through` / `blend` / `opacity`，`flatten_tree` 对非 PassThrough 组不再把组不透明度折进子层；`CompositeLayer` 增 `isolation`/`group_mode`/`group_alpha`，`composite_stack` 将连续同组层先合入独立透明缓冲再按组混合模式与组不透明度叠到画布，PassThrough 组保持原穿透行为；② `layers_to_psd` 对非 PassThrough 组写出真实组混合模式与组不透明度；③ 非侵入式虚拟折叠组头：图层面板以显示行映射 `vis` 生成折叠组头行（不往 `self.layers` 插伪行，撤销索引与拖拽命中不变），属性条原「📁 组名」按钮组末尾追加「折叠组 / 展开组」按钮，点击组头行可展开；④ `op_sort_layer` 跨组拖动时按落点邻层公共组路径同步更新 `group_path`，避免导出时同名组被拆成两段文件夹。真实 `group.psd` 0.239/255、`hidden-groups.psd` 0.004/255、`broken-groups.psd` 0.000/255、`clipping-mask.psd` 0.226/255、`passthrough_blendmodes1~3.psd` 0.16~0.51/255 |

---

### Stage 7 · 导出保真增强与无损 round-trip（✅ 主流项已完成）

**画面收益**：★★★★☆（让 Photoshop 打开导出的文件时尽可能保留可编辑语义）

| 项 | 内容 |
|---|---|
| **来源** | `rust-motion-psd/src/file.rs`（`to_bytes` 无损保留未知块/资源）、`builder.rs`（`LayerSpec::extra_blocks`）、`ag-psd/src/psdWriter.ts` |
| **落地位置** | `crates/io/src/psd.rs` 的 `layers_to_psd`；`pstouch_io.rs` `export_psd` |
| **操作步骤** | ① 导入时把每个图层的原始 tagged blocks（`lfx2`、`TySh`、`vmsk`、`SoCo` 等）与资源挂在内存模型中；② 导出时若对应图层未被编辑，通过 `LayerSpec::extra_blocks` 原样写回；③ 已编辑的内容按 Stage 1–6 的结构重建对应块；④ 对无法表达的对象至少写入合成后像素，保证「打开看到的画面一致」；⑤ 增加 round-trip 测试：导入→导出→由 psd-tools 与 Photoshop 回读，检查图层数/名称/混合模式/效果/文字 |
| **验收** | 选择 20 个代表性真实 PSD 做「导入→导出→回读」像素与结构双重对照 |
| **落地与验收结果** | ① 导出 PSD 不再跳过隐藏图层（`visible=false` 照常写入，修复隐藏子层在导出后丢结构的问题；隐藏调整层仍只作为视觉后处理跳过）。② `layers_to_psd` 对每个导出缓冲计算非零 alpha 紧凑 bbox，以 `(left, top)` 放置裁剪后的图层像素（全透明层写 1×1 透明像素），消除整幅透明边距并保持画布坐标；文本基线仍按文档坐标写入 `TySh`。③ 不盲目原样回写已烘焙进像素的 `vmsk`/`lfx2` 块（会二次加蒙版/二次阴影）；`TySh` 按当前编辑内容重建，同时保留当前像素缓存；0 图层回退合成位图固定命名「背景」保证往返名称稳定。④ **20 个真实 PSD 对照**（`group`、`hidden-groups`、`broken-groups`、`clipping-mask`、`text`、`pen-text`、`gradient-fill`、`masks`、`effects`、`stroke`、`adjustments` 及 0 图层等）：18 个非空图层文件在图层数、名称、显隐、26 混合索引、剪贴、组祖先路径、文字标记与回贴整幅画布的 RGBA 像素上全部一致；2 个零图层文件通过固定回退名「背景」后同样往返一致（已单测覆盖）。`psd-composite` 20/20、`tracedraw-io` PSD 15/15、应用 `layer_` 33 项与 `cargo check --workspace` 全部通过 |

---

## 4. 执行顺序与优先级总览

| 阶段 | 目标 | 新增代码量估计 | 画面收益 | 可编辑性收益 |
|---|---|---:|---:|---:|
| Stage 0 | 格式层（已完成） | — | ★★★★★ | ★★★☆☆ |
| **Stage 1** | 26 种混合模式（✅ 已完成） | ~350 行 | ★★★★★ | ★★★☆☆ |
| **Stage 2** | 剪贴/矢量蒙版（✅ 已完成） | ~800 行 | ★★★★☆ | ★★★☆☆ |
| **Stage 3**（✅） | 图层效果（含阴影） | ~1100 行 | ★★★★★ | ★☆☆☆☆（烘焙为像素） |
| **Stage 4**（✅ 已完成） | 可编辑文字层 | ~700 行 | ★★★★☆ | ★★★★★ |
| **Stage 5**（✅ 主流项） | 填充/调整层（含调色参数面板） | ~1500 行 | ★★★☆☆ | ★★★☆☆（调整层非破坏可调） |
| **Stage 6**（✅ 主流项） | 图层组（路径保留+真实 `lsct` 导出） | ~250 行 | ★★☆☆☆ | ★★★★☆ |
| **Stage 7**（✅ 主流项） | 导出保真（隐藏层+紧凑 bbox+往返对照） | ~120 行 | ★★★★☆ | ★★★★☆ |

**本轮补全已完成**：上述「后续可选增强」全部落地（渐变叠加/图案叠加/渐变与图案描边/斜面浮雕/缎面、`PtFl` 图案填充、`CgEd` 现代亮度对比度、`hue2` 六色带、`blwh`/`blnc`/`vibA`/`mixr`/`post`/`thrs`、`curv` v4 与 `Crv `、文字多段样式分段编辑、非 PassThrough 组隔离合成、虚拟折叠组头、跨组拖动归属修复）。剩余未覆盖项见 Stage 3/5/6 的「近似与边界」与第 5 节「不变的边界」。

## 5. 不变的边界

即使完成全部阶段，以下仍属于「 PSD 专业功能、复刻版不做」：3D 图层、动画帧时间轴、智能滤镜参数、动作/批处理、颜色配置文件转换引擎、非破坏性智能对象源文档编辑、画笔/图案资源库同步。这些不影响「显示和编辑图层」的核心目标，导入时按可见结果烘焙或原样保留块数据即可。
