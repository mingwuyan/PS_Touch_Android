# PSD 图层参数：导入 / 导出对照与修复计划

> 适用范围：Android 复刻版与电脑版 Photoshop 之间的 `.psd` / `.psb` 互通。
> 关注重点：**影响画面呈现的图层参数**。钢笔路径、选区、参考线、切片、历史记录等不影响复刻版画面的数据不在本次范围。
> 实现基线：原手写解析器 `crates/io/src/psd.rs`（1113 行）+ `apps/tracedraw/src/pstouch_io.rs`；
> 移植库：`crates/psd`（`rust-motion-psd` 1.3.0，源自 sjkim1127/rust-motion，已剥离 `adjust_map` 及其 color 依赖）。

## 1. 为什么必须换掉手写解析器

原有 `crates/io/src/psd.rs` 只按「主 layer info + 简单 Raw/RLE 平面」这一种布局解析，且遇到不认识的结构时静默回退到合成图：

| 失效场景 | 手写解析器行为 | 实际后果 |
|---|---|---|
| 16/32 位 Photoshop 分层文件，图层清单在全局 `Lr16`/`Lr32` tagged block，主 layer info 长度为 0 | `parse_layers()` 直接返回空 → 读合成图 | 丢掉全部图层；若合成图缺失或为白色占位，只剩**一张纯白底图** |
| ZIP+预测压缩（compression=3） | 按单通道单独做 delta，32 位不做逆预测 | 色彩错乱、偏白 |
| CMYK 色彩模式 | 用 `c*k, m*k, y*k` 而非 `(1-c)(1-k)` | 白变黑、黑变白（实测 `cmyk-spot.psd` 输出纯白，正确为纯黑） |
| 通道解码失败 | 跳过通道、补 0/255，不报错 | 损坏图层变成不透明纯色块 |
| 图层混合模式、组、蒙版、剪贴、调整层、效果 | 全部忽略 | 画面与 Photoshop 不一致；顶层白色遮罩/效果层按 Normal 100% 绘制会盖住全部内容 |

移植后的 `rust-motion-psd` 提供字节级无损读写、PSD v1/PSB v2、1/8/16/32 位、Raw/PackBits RLE/ZIP/ZIP+预测、`Lr16`/`Lr32`/`Layr`、图层树、27 种混合模式、蒙版（-2/-3）、tagged block 与 ActionDescriptor 原样保留。

## 2. 图层参数总表（按对画面的影响排序）

符号：`✓` 已支持　`◐` 部分支持　`✗` 缺失　`—` 本次范围外

### 2.1 图层核心参数（直接决定画面）

| # | 参数 | PSD 中的位置 | 旧导入 | 旧导出 | 复刻版应用侧 | 修复目标 |
|---|---|---|:-:|:-:|---|---|
| L1 | **图层边界 / 位置** `top,left,bottom,right` | Layer record 前 16 字节 | ◐ | ◐ | 导入按 bbox 放置；导出按紧凑 alpha bbox 写 | 导入保留 bbox 位置并按 PSD 画布建文档；导出按非零 alpha 紧凑 bbox 裁剪并以 `(left, top)` 保留文档坐标（全透明层写 1×1） |
| L2 | **像素通道** R/G/B + 透明度(-1)，16/32 位 | Channel image data | ◐ | ◐ | `Layer::baked` 直系 RGBA8 | 全部压缩方式与位深统一解码到 RGBA8 |
| L3 | **不透明度** `opacity` 0..255 | Layer record（blend mode 后 1 字节） | ✓ | ✓ | `Layer::alpha: f32` | 双向无损 |
| L4 | **可见性** `flags & 0x02` | Layer record flags | ✓ | ✓ | `Layer::visible: bool` | 导入保留显隐（含组可见性折算）；导出同样写入隐藏图层（`visible=false`），不再丢弃隐藏子层结构 |
| L5 | **混合模式** `blend mode key`（4 字节） | Layer record `8BIM` + 4 字节 key | ✗ | ✗ | `Layer::blend: usize`（26 种，见 2.3） | ✅ 双向映射 26 种，手机版原下拉入口追加、布局不变 |
| L6 | **图层顺序**（bottom → top） | Layer records 顺序 | ✓ | ✓ | `self.layers` 顺序 | 双向一致，不反转 |
| L7 | **图层名称**（含 Unicode `luni`） | Pascal name + `luni` tagged block | ◐ | ✗ | `Layer::name: String` | 导入优先 `luni`；导出同时写 Pascal + `luni`（中文不乱码） |
| L8 | **图层组 / 组不透明度 / Pass-Through** | `lsct`/`lsdk` 分隔块 + `iOpa` | ✗ | ✗ | `Layer::group_path: Vec<GroupTag>`（含 `pass_through`/`blend`/`opacity`），`CompositeLayer::isolation` 隔离合成 | ✅ PassThrough 组按原穿透方式把不透明度折进子层；非 PassThrough 组在独立透明缓冲先合成组内层，再按组混合模式与不透明度整体叠入画布；导出按 `GroupTag` 写真实 `lsct` 组混合模式与组不透明度。属性条原「📁 组名」按钮组末尾追加「折叠组/展开组」，图层面板用非侵入显示行映射展示虚拟折叠组头；跨组拖动同步更新 `group_path` 避免同名组被拆成两段 |
| L9 | **图层蒙版** 用户蒙版(-2) / 真实蒙版(-3)、蒙版密度/羽化/反转、矢量蒙版 `vmsk`/`vsms` | Channel -2/-3 + LayerMask + `vmsk`/`vsms` | ◐ | ✗ | 无独立蒙版对象，蒙版烘焙进 `baked` alpha | 导入：灰度 × 密度 → 三次 box 羽化（边缘延续）→ 与贝塞尔 even-odd 光栅化的矢量蒙版相乘 → 乘入 alpha；导出：以烘焙 alpha 表示，保证 Photoshop 看到一致画面 |
| L10 | **填充不透明度** `iOpa` 0..255 | Additional layer info `iOpa` | ✗ | ✗ | 无独立填充不透明度 | 导入：与图层不透明度相乘烘焙；导出：写 255 |
| L11 | **剪贴蒙版** `clipping = 1` | Layer record clipping 字节 | ✗ | ✗ | `Layer::clipped: bool` + 属性条「剪贴到下方」开关 | ✅ 双向：导入读 `clipping`、合成按基底 alpha 裁切、导出 `LayerSpec::clipping` 写真实 Photoshop 剪贴标志；隐藏/跳过基底连带隐藏剪贴组 |
| L12 | **混合范围** blending ranges | Layer record blending ranges | ✗ | ✗ | 无 | 导入忽略（仅影响极端色阶）；导出写 Photoshop 默认范围 |

### 2.2 图层内容类型（决定"能不能看到内容"）

| # | 类型 | PSD 标记 | 旧导入 | 新库能力 / 复刻版处理 |
|---|---|---|:-:|---|
| C1 | 像素层 | 普通 layer record + 通道 | ◐ | 全支持；这是复刻版唯一可编辑的图层类型 |
| C2 | 16/32 位图层 | `Lr16` / `Lr32` 全局块 | ✗ | 新库读取全局块并解码到 RGBA8 |
| C3 | 调整层 | `levl`/`curv`/`hue2`/`CgEd`/`blwh`/`blnc`/`vibA`/`mixr`/`post`/`thrs` 等 | ✗ | 非破坏可调：`composite_stack` 中作为后处理作用于下方图像并带蒙版权重，覆盖色阶/曲线（v1/v4/`Crv ` 自然三次样条）、色相/饱和度（主参数 + 6 色带）、旧版与现代亮度对比度、曝光、反相、黑白、色彩平衡、自然饱和度、通道混合器、色调分离、阈值；「调色参数」弹窗实时滑块调节 |
| C4 | 填充层（纯色/渐变/图案） | `SoCo`/`GdFl`/`PtFl` | ◐ | 三类全部渲染为整幅画布像素并乘入图层蒙版；`PtFl` 解码全局 `Patt`/`Pat2`/`Pat3` 图案（RGB/CMYK/Indexed/灰度 + 独立 alpha）按锚点/相位平铺 |
| C5 | 文字层 / 智能对象 | `TySh`（`TySh`+EngineData）/ `SoLd`/`PlLd` | ✓（文字可编辑）/ ◐（智能对象按像素） | 文字层解析 `TySh` 与 EngineData（文本去末尾 `\r`、字号×变换缩放、颜色、粗斜体、Tracking÷1000 字距、行距、对齐、段落框宽），存入 `Layer::text` 并带 `T` 角标；未编辑前保留原栅格像素保证画面不变，打开原「文本」面板或改图层名才重排。导出写标准 `TySh`（含新 EngineData 的 `Txt `/`Ornt`/`AntA`/样式与段落 Run）同时写当前像素缓存，第三方 `psd-tools` 回读为 `type` 文字层。智能对象源文档/变换仍按栅格缓存烘焙；多段混排样式按 `StyleRun.RunArray`+`RunLengthArray` 解析为 `TextStyleRun` 并通过「分段样式」弹窗编辑，导出 `TySh` 写回多个 `StyleRun`（画布预览沿用主样式） |
| C6 | 图层效果（投影/描边/发光/叠加/斜面/缎面） | `lfx2`/`lfxs`/`lmfx` | ✓（非破坏可调） | 导入解析参数存入 `Layer::fx`（含 `fx_enabled` 总开关），合成时实时渲染；底部效果面板可调投影/外发光/描边（纯色/渐变/图案填充）/颜色叠加/图案叠加/渐变叠加/内阴影/内发光/斜面浮雕(`ebbl`)/缎面(`ChFX`)。图案来自全局 `Patt`/`Pat2`/`Pat3`。斜面/缎面/内阴影/内发光为几何近似，等高线与噪点不绘制；导出把效果像素写进通道、不写 `lfx2` 以免双重阴影 |
| C7 | 纯色/渐变/图案填充层 | `SoCo` / `GdFl` / `PtFl` 描述符 | ✓（烘焙为像素） | 渲染纯色、线性/径向/角度/反射/菱形渐变（修正 `Rdl `/`Rflc` 枚举）或内嵌图案平铺到整幅画布并乘入图层蒙版，替代空占位像素；可用原调整/替换颜色工具再改色 |
| C8 | 调整图层 | `levl`/`curv`/`hue2`/`brit`/`CgEd`/`expA`/`nvrt`/`blwh`/`blnc`/`vibA`/`mixr`/`post`/`thrs` | ✓（非破坏+可调） | 在 `composite_stack` 中作为后处理作用于下方已合成图像（带蒙版权重与图层不透明度/混合模式），支持色阶/曲线（含 v4 与 `Crv `）、色相饱和度（主参数 + 6 色带 + 着色）、旧版与现代亮度对比度、曝光、反相、黑白、色彩平衡、自然饱和度、通道混合器、色调分离、阈值；「调色参数」弹窗实时滑块调节。色彩平衡/自然饱和度为近似算法。导出时把调整烘焙进下方图层，不导出占位像素层 |

### 2.3 混合模式映射表

应用侧 `Layer::blend`（0..8）来自原 PS Touch `cBlendModeFlash` 顺序，与 Photoshop 4 字节键的对应关系：

| `Layer::blend` | 应用名称 | Photoshop key | 说明 |
|:-:|---|---|---|
前 9 项与原 PS Touch 顺序完全一致（PSDX 兼容、手机版操作习惯不变），9..25 为追加的 Photoshop 模式：

| `Layer::blend` | 应用名称 | Photoshop key | 说明 |
|:-:|---|---|---|
| 0 | 正常 | `norm` | 原 PS Touch |
| 1 | 变暗 | `dark` | 原 PS Touch |
| 2 | 正片叠底 | `mul ` | 原 PS Touch |
| 3 | 变亮 | `lite` | 原 PS Touch |
| 4 | 滤色 | `scrn` | 原 PS Touch |
| 5 | 线性减淡(添加) | `lddg` | 原 PS Touch |
| 6 | 叠加 | `over` | 原 PS Touch |
| 7 | 差值 | `diff` | 原 PS Touch |
| 8 | 减去 | `fsub` | 原 PS Touch |
| 9 | 颜色加深 | `idiv` | 扩展 |
| 10 | 线性加深 | `lbrn` | 扩展 |
| 11 | 深色 | `dkCl` | 扩展（不可分） |
| 12 | 颜色减淡 | `div ` | 扩展 |
| 13 | 浅色 | `lgCl` | 扩展（不可分） |
| 14 | 柔光 | `sLit` | 扩展 |
| 15 | 强光 | `hLit` | 扩展 |
| 16 | 亮光 | `vLit` | 扩展 |
| 17 | 线性光 | `lLit` | 扩展 |
| 18 | 点光 | `pLit` | 扩展 |
| 19 | 实色混合 | `hMix` | 扩展 |
| 20 | 排除 | `smud` | 扩展 |
| 21 | 划分 | `fdiv` | 扩展 |
| 22 | 色相 | `hue ` | 扩展（不可分） |
| 23 | 饱和度 | `sat ` | 扩展（不可分） |
| 24 | 颜色 | `colr` | 扩展（不可分） |
| 25 | 明度 | `lum ` | 扩展（不可分） |

算法在 `crates/psd-composite`，移植自 `psd-tools/composite/blend.py`（1560 组随机向量对照最大误差 5.1e-7）。未实现的 `Dissolve`（`diss`，需随机抖动，psd-tools 亦降级为 Normal）导入时降级为正常并提示；`PassThrough` 组保持穿透合成，非 PassThrough 组按 `CompositeLayer::isolation` 独立缓冲合成；PSD 与 PSDX 导出均写回全部 26 种（去除了原先 PSDX 对 0..8 的钳制），PSD 侧一律使用真实 Photoshop 4 字节 key。

### 2.4 文档级参数（影响画面尺寸与色彩）

| # | 参数 | 旧导入 | 旧导出 | 修复目标 |
|---|---|:-:|:-:|---|
| D1 | 画布尺寸 `width × height` | ◐（按 ppi 转物理尺寸） | ✓ | 导入保留像素尺寸；导出按 dpi 写尺寸与分辨率资源 `0x03ED` |
| D2 | 分辨率 `0x03ED` | ✓ | ✓ | 保留 |
| D3 | 色彩模式与位深 | ◐（CMYK 错误、Lab/Indexed 粗略） | 固定 RGB 8-bit | 导入统一正确转换到 RGBA8（含 ICC/CMYK 逆相修正）；导出 RGB 8-bit |
| D4 | ICC 色彩配置 `0x040F` | ✗ | ✗ | 导入读取并提示；导出暂不嵌入（可由 Photoshop 按 sRGB 打开） |
| D5 | 合成图（merged image） | ◐（回退用） | ◐（raw planar） | 导入：图层存在时优先图层、合成图仅兜底；导出：写 RLE 合成图并设资源 `1057` 标记真实合成数据 |
| D6 | 全局图层蒙版 | ✗ | ✗ | 不影响复刻版常规文件，暂不处理 |
| D7 | 容器格式 PSD v1 / PSB v2 | ◐ | 仅 PSD v1 | 新库全支持读写 |

### 2.5 明确忽略（不影响复刻版画面）

选区 / quick mask / 工作路径与钢笔路径（**不含已用于矢量蒙版的路径**）/ 参考线 / 网格 / 切片 / 图层样式中可编辑参数 / 3D / 视频 / 动画 / 历史记录 / 图层锁定与颜色标签 / 图层 ID / 缩略图资源。

## 3. 分步骤修复计划与当前状态

| 步骤 | 内容 | 状态 |
|---|---|---|
| **S1** | 移植 `rust-motion-psd` 到 `crates/psd`，接入 workspace，剥离 `adjust_map` 外部依赖，验证 `cargo check` | ✅ 完成 |
| **S2** | 用新库重写 `crates/io/src/psd.rs`：`parse()` 支持 `Lr16`/`Lr32`、全部压缩、图层树展平、蒙版/不透明度/可见性/Unicode 名称/混合模式；`page_to_psd()` 改用 `PsdBuilder` 输出标准分层 PSD | ✅ 完成 |
| **S3** | 应用桥接 `pstouch_io.rs`：`ImportedLayer` / `ExportLayer` 增加 `blend`、`x/y`、`canvas_w/h`，`export_psd` 复用 `tracedraw_io::psd::layers_to_psd` 统一写路径，不再维护第二套手写 writer | ✅ 完成 |
| **S4** | `pstouch.rs` 导入流程：PSD/PSB 多图层按原始画布尺寸与 bbox 定位重建文档，避免逐层 `fit_rgba_to_doc` 造成画面错位；导出时传入每层 blend | ✅ 完成 |
| **S5** | 回归验证：6 个 PSD 单元测试 + psd-tools 真实样本集 80 个 PSD/PSB 全部解析成功（262 个图层，0 错误 0 警告），导出文件经 psd-tools 回读验证中文层名/混合模式/不透明度 | ✅ 完成 |
| **S6** | 混合模式扩展到 26 种（Stage 1）：`crates/psd-composite` 移植 psd-tools 公式，手机版原下拉入口追加、导出写真实 key，解除 PSDX 0..8 钳制 | ✅ 完成 |
| **S7** | 剪贴蒙版与蒙版体系（Stage 2）：`crates/psd-composite/src/masks.rs` 移植羽化/矢量蒙版/剪贴组算法，`Layer::clipped` 双向打通，原属性条末尾增加「剪贴到下方」开关，所有预览合成统一走 `composite_stack` | ✅ 完成 |

**回归结果对比（旧手写解析器 → 新库）**：

| 样本 | 旧解析 | 新解析 |
|---|---|---|
| `16bit5x5.psd` / `16bit5x5.psb` | 1 张扁平合成图（`Lr16` 未读） | 3 个独立图层 |
| `32bit5x5.psd` / `32bit5x5.psb` | 1 张扁平合成图（`Lr32` 未读） | 3 个独立图层 |
| `cmyk-spot.psd` | 警告 `layers not read (truncated)`，合成图 RGB 全白 | 0 警告，正确色彩模式解码 |
| `0layers.psd` | 警告 `layers not read (truncated)` | 0 警告，直接读合成图 |
| 导出后由 psd-tools 回读 | 中文层名丢失、混合模式固定 `norm` | `luni` 中文名、`MULTIPLY`、不透明度 200 均正确 |

## 4. 仍然无法在复刻版中"完美还原"的部分

即使完成 Stage 0–7，复刻版底层仍是**扁平 RGBA8 位图层栈**（组路径与文字元数据为附加信息），以下内容仍存在近似或导出边界：

1. 图层组：导出已按 `GroupTag` 写真实嵌套 `lsct` 文件夹与组混合模式/不透明度；PassThrough 组不透明度仍折进子层，非 PassThrough 组已实现独立缓冲隔离合成；跨组拖动已同步 `group_path`。PassThrough 组与组不透明度/调整层交叉、组内特殊混合模式仍有残余误差；
2. 调整层：13 类（含 `CgEd`、六色带、`blwh`/`blnc`/`vibA`/`mixr`/`post`/`thrs`）在应用内为非破坏可调参数，导出时为避免二次调色把调整烘焙进下方图层像素；填充层（含 `PtFl`）为烘焙像素；
3. 文字层：导入后可编辑内容/字号/颜色/粗斜体/对齐/行距字距及多段 `StyleRun` 样式，导出为活 `TySh` 文字层（含多个 `StyleRun`）；字体回退到手机现有内置/已导入字体，故在 App 内重排后的字形宽度与原 Photoshop 字体可能略有差异（未编辑前仍显示原像素；分段样式在画布预览沿用主样式，导出后由 Photoshop 按分段重绘）；智能对象的源文档与变换仍按像素烘焙；
4. 图层效果保存在 `Layer::fx` 非破坏参数中，可在「图层效果」面板实时调节（投影/发光/纯色·渐变·图案描边/颜色·图案·渐变叠加/内阴影/内发光/斜面浮雕/缎面）；斜面浮雕、缎面、内阴影、内发光为几何近似，等高线与噪点不绘制；渐变插值方法与图案旋转缩放为近似。导出时写入像素、不写回 `lfx2`，因此导出后样式在 Photoshop 中是像素而非活样式；
5. 16/32 位浮点精度与 ICC 色彩管理——导入导出统一按 8-bit sRGB 处理。

这不是文件读写库的缺陷，而是复刻版自身编辑模型的边界；把上述对象按可见结果烘焙成像素层，是当前功能集下能保证"打开看到的内容一致、导出的 PSD 在 Photoshop 中逐层可用"的最佳方式。
