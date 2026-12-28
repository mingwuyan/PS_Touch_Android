# 图层蒙版（Layer Mask）实现方案调研与设计

> 状态：**已实现核心图层蒙版 + 顶部「调整 → 通道调节」（2026-12-28 编码落地）**。下方 §0～§9 保留调研与方案推演过程（其中“当前仓库无蒙版/尚未编码”描述均指立项前状态），最终实现范围、交互步骤与文件落点以新增的 **§10 实施定案与代码记录** 为准。  
> 编写时间：2026-12-28  
> 目标读者：在本仓库落地「非破坏图层蒙版」的开发与测试人员  
> 参考源码版本：
> - Photoshop 官方帮助文档（Adobe HelpX / Adobe Learn，见第 9 节链接）
> - `procraft`：`https://github.com/artcraft-android/procraft`，本地 `/tmp/ref-procraft`，commit `0c29d4d142b281221aaec20f8074cbd7941c7800`
> - `psd-tools`（PSD 合成与蒙版数学参照）：本地 `/tmp/psd-ref/psd-tools`，commit `ecf1721a05a1dda858281088398eb4c8fed8a2cd`
> - `rust-motion`（本仓库 `PsdBuilder` / `Layer::user_mask` 来源）：本地 `/tmp/psd-ref/rust-motion`，commit `98daef5a0017e94c4aacd98350b1f9006a84b225`

---

## 0. 结论速览

1. **当前仓库没有可继续编辑的图层蒙版**。PSD 导入时用户蒙版与矢量蒙版都被乘进图层 alpha（`crates/io/src/psd.rs::apply_layer_masks`），导出时只写烘焙后的 RGBA；界面上的「快速蒙版」只是把选区临时转成灰度缓冲涂画、退出后还原为选区，二者不是同一功能。已存在的**剪贴蒙版**（`Layer.clipped`）和**调整层蒙版**（`AdjustmentLayerData.mask`）可以复用部分代码，但不能直接充当普通图层的用户蒙版。
2. **procraft 的核心做法值得借鉴，但其「蒙版是独立子图层行」的模型不宜照搬进本仓库**：
   - procraft 把蒙版建模为 `LayerKind::Mask`、`parent = 宿主图层 id` 的子节点，紧跟宿主上方；它把 RGBA 缓冲当蒙版用，通过 `mask_grey`（Rec.601 `0.299/0.587/0.114`）转灰度，渲染器同时绑定 `mask_view` 与 `clip_mask_view`（剪贴层跟随**已被蒙版裁切后**的基底 alpha）。应用蒙版走 GPU `Op::ApplyMask` 一次性乘入图层 alpha 并删除蒙版，合并/复制/移动都成组处理。
   - 本仓库 `pstouch.rs` 的 `layers: Vec<Layer>` 是扁平数组（索引 0 为最底层），`current_layer`、撤销快照、`group_path`、多选、图层列表缩略图与大量手势都直接依赖该索引。**若把蒙版插成额外一行，会导致图层索引错位、当前层跳变、剪贴基底查找与多选逻辑大面积返工。**
   - 因此本方案采用：**数据挂在宿主 `Layer.layer_mask: Option<LayerMaskData>` 上；UI 在图层行原缩略图右侧紧邻绘制蒙版缩略图（对齐 PS 视觉与点击习惯）；编辑目标用 `active_mask_layer: Option<usize>` 表达「正在编辑某层蒙版」而不是改图层数组结构。**
3. **蒙版像素绝不预先乘死到 `baked` / `packed`**，只在合成/显示取像素阶段计算「有效蒙版权重」并乘到该层 alpha 上；PSD 导出写 `-2` 蒙版通道与原始未遮罩 RGBA，PSDX 在 `LMET` 扩展块中存 zlib 压缩蒙版（`flate2`、`base64` 均已是现有依赖）。
4. **调研发现现有代码两处必须先修的蒙版数学/坐标问题**（详见 §5.4）：
   - 现有 `apply_mask_params` 的浓度（density）公式写成了 `m * density`；PS/psd-tools 的正确语义是 `density/255 * m + (1 - density/255) * 255`（50% 浓度下白色仍为 255，只是黑色被抬成 128）。
   - `psd.rs` 普通像素层分支把「整幅画布尺寸的蒙版」直接按 0 起点乘到「图层紧包围盒尺寸 `px_w*px_h` 的 rgba」上（`multiply_alpha_by_mask` 内部线性索引），图层 `left/top != 0` 且不是满画布尺寸时会发生**蒙版错位/尺寸不匹配**。拆出独立蒙版时必须修正坐标映射。

---

## 1. 名词与边界：先把四类“蒙版”分清

| 类型 | 作用 | 本仓库现状 | 本方案是否覆盖 |
| --- | --- | --- | --- |
| **图层蒙版（用户蒙版）** | 白显示、黑隐藏、灰半透；不破坏原图层像素，可反复涂改/停用/反相/删除/应用 | 无独立对象；PSD 导入被烘进 alpha | **覆盖（本文主体）** |
| 矢量蒙版（`vmsk`/`vsms`） | 用路径轮廓控制显隐，可带羽化 | 导入时已光栅化乘入 alpha | **一期仍维持烘焙进 alpha**，与独立用户蒙版叠乘即可，不改动路径编辑 |
| 剪贴蒙版（Clipping Mask） | 上层像素只显示在下层基底 alpha 范围内 | `Layer.clipped` 已双向支持 PSD | 不改动其入口；但要求基底 alpha 计入图层蒙版 |
| 快速蒙版（Quick Mask） | 临时用红黑画笔修改**选区**，退出后变回蚂蚁线选区 | `quick_mask: Option<QuickMask>`、`paint_on_mask` 已实现 | 保留原功能；与图层蒙版编辑**互斥**，并复用其灰度印章与纹理叠加经验 |
| 调整层蒙版 | 控制调整强度作用范围 | `Layer.adjust: Option<AdjustmentLayerData>`，内含 `mask: Vec<u8>` | 不推翻现有结构；渲染时共用「有效蒙版权重」函数即可 |

**一期支持对象**：普通像素层（含 `baked`/`packed`/`ext` 来源）、由像素承载的文字层/形状位图层。  
**一期明确不做（避免范围失控）**：
- 真实「图层组节点」的组蒙版：当前图层组只是 `group_path: Vec<GroupTag>` 标签，不存在可挂蒙版的组 `Layer` 实体；需要先有真实组节点再做。
- 智能对象、蒙版与矢量路径的联合高级编辑（`real mask -3` 的精细双通道编辑）：导入含 `-3` 的文件时读取其有效用户蒙版为像素蒙版，保证画面与可编辑性，不承诺保留 `-3` 双通道原始结构。
- 蒙版独立变换框以外的「蒙版边缘调整工作区」完整版（平滑/移边/净化颜色）；一期提供**浓度、羽化、反相、启用/停用、链接/取消链接、单独查看蒙版、载入选区**。

---

## 2. Photoshop 官方图层蒙版机制（对齐目标）

依据 Adobe 官方文档（链接见 §9.1～§9.7），整理必须对齐的行为语义：

### 2.1 创建与来源

- **显示全部**：无选区时添加蒙版 → 全白（255）。
- **隐藏全部**：Alt/Option 点击添加蒙版 → 全黑（0）。手机没有 Alt 键，通过菜单项「添加隐藏蒙版」提供同等能力。
- **显示选区 / 隐藏选区**：有选区时，以选区覆盖率作为蒙版初始灰度（选区内白、选区外黑）；「隐藏选区」即取反（或 `255 - sel` 在快速蒙版语义下转换，注意 Photoshop 图层蒙版中 `m = selection`：选区权重 255 → 白 → 显示）。
- **从透明度**：以图层当前 alpha 作为蒙版初值。注意若直接把透明度转成蒙版，原图层的半透明边缘会被「平方」（alpha 先乘原 alpha，若后续导出又保留原 alpha 就会双重变暗）——见 §5.3 导出约束。
- 同一图层**最多一个用户图层蒙版**；已有蒙版时再点添加，官方行为是进入/提示或基于选区更新（本方案定为：若选中图层已有蒙版，菜单显示蒙版管理项而不是静默新建覆盖）。

### 2.2 编辑目标与画笔

- 点击**蒙版缩略图**后，蒙版缩略图出现选中框；此后画笔等像素工具写入蒙版灰度，不写图层颜色。
- 白 = 显示（向蒙版灰度 255 画），黑 = 隐藏（向 0 画），灰 = 部分显示；涂得越深越透明（黑端）。
- 蒙版激活时 PS 默认前景/背景色变为黑白；本方案手机端提供明确的 **「黑（隐藏）/ 白（显示）/ 灰度值」切换胶囊**，不强迫用户去色板调灰。
- 点击**图层缩略图**切回像素编辑，图层缩略图出现选中框。两边缩略图各自有点击热区，避免误触。
- 支持粘贴/填充进蒙版（选区限制仍然生效：有选区时涂画只影响选区内；本仓库现有画笔 `sel_snap` 机制可复用）。

### 2.3 链接与移动/变换

- 默认**图层与蒙版链接**（缩略图之间显示链条图标）：用移动工具拖动任一方，两者一起位移。
- **取消链接**后：
  - 选中蒙版缩略图移动 → 只移动蒙版；
  - 选中图层缩略图移动 → 只移动图层像素，蒙版留在画布原位。
- 自由变换作用于当前激活目标（蒙版激活则变换蒙版平面）。蒙版有自己的矩形边界与矩形外默认值 `default_color`（通常 255 或 0），平移出画布的区域**不裁掉数据**，再次移回仍可恢复（与仓库现有 `Layer.ext` 画布外像素理念一致）。

### 2.4 属性与非破坏控制

- **停用/启用（Disable/Enable）**：Shift+点击蒙版缩略图（手机改为属性开关或长按菜单）临时关闭蒙版，蒙版缩略图上显示红叉；图层内容恢复无蒙版显示，蒙版数据保留。
- **反相（Invert）**：白变黑、黑变白（`255 - v`）。
- **密度（Density，0～100%）**：降低蒙版的遮蔽强度。设密度比例 `share = D / 255`，对原始灰度 `m` 的有效权重为：
  `m_eff = round(share * m + (1 - share) * 255)`。
  即 D=100% 原样；D=50% 时 `m=0 → 128`、`m=255 → 255`；D=0% 全部变 255（不遮蔽）。先羽化还是先浓度：psd-tools `_user_mask_coverage` 是**先对通道做羽化模糊，再混入密度**（`shape = share*shape + (1-share)`）。
- **羽化（Feather）**：柔化蒙版黑白边界；现有 `masks.rs` 三次 box 近似高斯（`pass_half_width`）可复用，但其内部计算参照 `bg`（`default_color`）作为边缘延续底色，避免边缘黑/白晕。
- **单独查看蒙版（Solo / 灰度查看）**：PS 桌面 Alt+点击缩略图切换画布只显示灰度蒙版；再点一次恢复。手机用「查看蒙版」开关，并提供红色半透明叠加模式（复用 `mask_tex` 管线但数据源换成当前蒙版）。
- **载入选区**：把蒙版有效灰度转成 `selection: Vec<u8>`（阈值/灰度权重直接复用现有选区语义），方便把精修过的蒙版再次用于其他图层。
- **应用蒙版（Apply）**：把有效蒙版权重永久乘入图层像素 alpha（隐藏区域像素被移除/透明化），随后删除蒙版。对普通栅格层是不可逆的像素合并，但整个操作必须是**一次撤销步**，撤销后蒙版与原始像素完整回来。
- **删除蒙版（Delete，不应用）**：只丢弃蒙版，图层像素与原始 alpha 完全恢复显示。
- **移动/复制到其他图层**：拖到另一图层行上移动；复制则克隆 `Arc` 像素（COW），同一文档内跨层共享初始缓冲。移动端一期可用属性面板按钮「复制到当前层」代替复杂跨行拖拽。

### 2.5 与混合、FX、剪贴、合并的顺序

- 图层不透明度 `alpha`、混合模式 `blend` 作用于**已被蒙版权重乘过的图层结果**；蒙版不改变图层 RGB 色相本身，只改变 alpha。
- **剪贴到蒙版图层的上层**：剪贴组的 `base_alpha` 必须是基底应用蒙版之后的 alpha（procraft GPU 代码注释原文即 *clipping follows the base as its mask shows it*，`canvas.rs:17289-17296`）。若把蒙版只写在最终合成阶段而不改 `base_alpha`，被遮住的基底区域仍会把上层剪贴内容显示出来——这是常见 bug。
- **图层样式 FX（投影/外发光）**：桌面 PS「混合选项 → 图层蒙版隐藏效果」决定 FX 是否被蒙版一起裁切。本仓库 `styled_cache` 由图层像素生成 FX：一期明确采用「蒙版先作用于图层源 alpha，再渲染 FX 与混合」的简单一致规则，并在文档/UI 注明外阴影会随图层轮廓变化；后续若需对齐「蒙版不裁外发光」再加开关。
- **合并向下 / 合并可见 / 拼合图像 / 整组合并**：必须先把每层的蒙版应用到各自临时像素，再执行层间合并；绝不能在未应用蒙版的原始 `baked/packed` 上直接拼合，否则被隐藏像素会重新冒出来。

---

## 3. 开源项目 procraft 的图层蒙版实现（精读与取舍）

以下路径均相对 `/tmp/ref-procraft`，GitHub 固定链接基址：`https://github.com/artcraft-android/procraft/tree/0c29d4d142b281221aaec20f8074cbd7941c7800`。

### 3.1 数据模型：蒙版是一等公民子图层

- `crates/engine/src/document.rs`
  - `LayerKind` 含 `Paint / Group / Mask`（约 158～165 行）。
  - `add_mask(id)`（1921 行附近）：仅允许 `LayerKind::Paint` 且当前无蒙版（`self.mask_of(id).is_none()`）的层；调用 `blank(LayerKind::Mask, "Layer Mask", Some(id))`，插入到宿主在 `layers` 中的下一位 `at + 1`，并把 `current` 设为该蒙版。注意这里 `layers` 的顺序约定与界面行顺序需按 `at+1` 语境理解。
  - `mask_of(id)`（1808 行附近）：查找 `kind == Mask && parent == Some(id)` 的子层。
  - `mask_owner(id)` 与 `shows(id)`（1145～1152 行）：蒙版的可见性受宿主图层显隐约束（宿主隐藏，蒙版也不单独“显示”为普通层）。
  - **不变量自检 `repaired`（2349～2356 行）**：任何 `Mask` 必须满足 `parent` 存在、且数组中紧邻其下方（`ids[i-1]`）就是那唯一的宿主 Paint 层；不满足即剔除。这保证了“蒙版永远贴在宿主身上、绝不会漂移到别的图层下面”。
  - 移动/成组不变量（1290、1382、1810、1892 行附近）：`unit`（一个图层移动单元）包含宿主与它的蒙版（`Some(at..at + 1 + usize::from(self.mask_of(id).is_some()))`）；点选蒙版时变换/定位映射回宿主或按目标区分。
- **蒙版的显隐字段复用为「停用蒙版」**：
  - `crates/engine/src/psd.rs:1389` 附近导入 PSD：蒙版层 `visible: !m.hidden`（PSD `LayerMask` disabled 标志位为 1 时 `m.hidden = true`）。
  - `layers.rs` 中蒙版的 `visible` 即「蒙版是否启用」，而不是“把蒙版当黑白图片显示在画布上”。

### 3.2 像素缓冲与灰度公式

- procraft 不给蒙版另造 `Vec<u8>` 类型，而是复用画布的 RGBA 缓冲（`add_mask` 在 `layers.rs:821` 上传全 255 的白色 RGBA）。
- 导出灰度时用 `crates/engine/src/document.rs:153`：
  ```rust
  pub fn mask_grey([r, g, b, _]: [u8; 4]) -> u8 {
      let lit = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
      u8::try_from((lit + 500) / 1000).unwrap_or(u8::MAX)
  }
  ```
- 原生工程格式（`crates/engine/src/native.rs:1226-1240`）持久化时也只把蒙版按 1 通道灰度 tile 写出（`write_tiles(..., grey, w, h, 1, 255)`，最后一个参数 255 是矩形外默认值），并记录 `hidden: !ml.visible`。
- 对本仓库的启示：**持久化与渲染交换都用单通道 `u8` 即可**，没必要像 procraft 内部那样给每个蒙版常驻 4 倍 RGBA 显存；直接存 `Vec<u8>` 灰度更省内存。

### 3.3 合成与剪贴：GPU uniform + 双纹理绑定

- `crates/gpu/src/canvas.rs:17289-17325`：
  - 找当前层的 `mask_view`（仅当蒙版层存在且 `visible` 即启用）；
  - 若当前层被剪贴（`clip`），同时找**基底层的蒙版** `clip_mask_view`；
  - `LayerUniform` 设置 `masked`、`clip_masked`、`stroke_on_mask`（正在往蒙版上落笔）。
- 落笔归属：`stroke` 的 `layer` 既可以是图层 id 也可以是蒙版 id（`(s.layer == layer.id || Some(s.layer) == mask)`），实时笔迹预览在蒙版编辑时直接叠到蒙版通道上显示。
- 本仓库渲染现状（`pstouch_gpu.rs` + `masks.rs`）主要是 CPU 端把每层像素交给 `blend_onto` / 行带合成，**没有按图层绑定额外蒙版纹理的 uniform 体系**。所以照搬 shader uniform 成本较高，一期应采用“CPU 合成前生成已乘蒙版的缓存 RGBA”路线（见 §5.5），效果等价且自动兼容 GPU 普通层上传路径。

### 3.4 应用蒙版与粘贴进蒙版

- `crates/core/src/layers.rs:1065-1072`、`1548-1572`：`merge_mask` 检测某层上方紧邻的 `Mask` 子层；合并时检查两者均未锁定，克隆 `before = st.doc.clone()` 做撤销快照，调用 `canvas.apply_mask(layer, mask, before)`，删除蒙版行、选中宿主并光栅化，一次事务完成。
- `crates/gpu/src/canvas.rs:9815-9821`：`apply_mask` 先 `end_stroke()`（把未落定的笔划先结算，避免蒙版应用时漏掉正在画的一笔），再推入 `Op::ApplyMask` 并置脏。画布执行处注释为 *shown as much as the mask is light*（按亮度决定显示程度）。
- `crates/core/src/clipboard.rs:430-466`：`mask_to_paste_into` 在当前选中对象是 `Mask` 且未锁定时，把外部图像按亮度转换后写回蒙版缓冲（`canvas.write_layer`），记为一次 undo。

### 3.5 procraft PSD 导出细节与一个值得规避的坑

- `crates/core/src/project.rs:3229-3262`：`psd_layers` 遍历顶层（非 Mask）图层时，`let mask = doc.mask_of(l.id).filter(|m| doc.layer(*m).is_some_and(|m| m.visible))`——**已停用的蒙版在导出 PSD 时会被直接丢掉，而不是写成 disabled 蒙版**；图层 RGBA 用 `reader.straight(id)`（原始直线 alpha），蒙版灰度单独通过 `reader.grey(m)` 传给 `PsdPixels.mask`（2864 行）。这与 `PsdKind::Read { masked: mask.is_some() }` 配合输出标准图层 + 独立 `-2` 通道。
- **本仓库不要继承“停用蒙版导出即丢失”这一缺陷**：我们有 `MaskSpec.disabled` 字段（`rust-motion` builder 原生支持写 `LayerMask::FLAG_DISABLED`），停用的蒙版也应完整往返。

### 3.6 为什么本仓库不直接照搬“蒙版独立一行”

| 对比点 | procraft（独立 Mask 行 + parent 约束） | 本方案（`Layer.layer_mask` 字段 + 伪子目标） |
| --- | --- | --- |
| 与现有索引兼容 | 每加蒙版 `layers` 长度 +1，`current_layer`、多选 `Vec<usize>`、面板行映射、撤销索引全部要改 | 图层数组完全不变，零索引扰动 |
| 与 `group_path` 扁平组兼容 | procraft 是真实 Group 节点树；本仓库组只是路径标签，Mask 行的 `parent` 语义容易和组归属混淆 | 蒙版随 `Layer` 自然获得同一个 `group_path` |
| 与 `clipped` 查找兼容 | 找基底必须跳过相邻 Mask 行（procraft `document.rs` 多处专门处理） | 现有「向下找最近非剪贴层」代码一行不用改 |
| 撤销快照 | 同时快照整个 Document 结构 | `Layer` 已在快照内，`mask` 内部用 `Arc` 时克隆近乎零成本 |
| 移动/复制/合并耦合 | 依赖严格的数组位置不变量（`repaired` 修复） | 结构上天然绑定在 `Layer` 内，不可能错位或孤立残留 |
| 面板交互 | 列表里多一行 | 对齐 PS 的**双缩略图并排**（更像 Photoshop，而不是像 Krita 多行） |

---

## 4. PSD 与 PSDX 格式基础核查（基于仓库现有依赖）

### 4.1 `rust-motion` 已经具备的能力（无需重写 PSD 底层）

1. **读取**：
   - `Layer::user_mask()`（`crates/psd/src/pixels.rs:348` 起）：优先取真实用户蒙版通道 `-3`（`CHANNEL_REAL_USER_MASK`），否则取普通用户蒙版通道 `-2`；返回 `GrayImage { left, top, width, height, data, default_value }`，其中 `default_value` 取自 `LayerMask` 的 `default_color`（`-3` 时取 `real.background`）。
   - `rec.layer_mask() -> Option<&LayerMask>`（`crates/psd/src/layer.rs:177` 起）字段：
     - `rect`：蒙版矩形；
     - `default_color`：矩形外默认灰度（0 或 255）；
     - `flags`：bit0(`1`) 相对图层坐标（`FLAG_RELATIVE`），bit1(`2`) 停用（`FLAG_DISABLED`），bit2(`4`) 旧版反相（`FLAG_INVERT`，标记 obsolete），bit3(`8`) 用户蒙版来自矢量渲染（`user_mask_from_render`），bit4(`16`) 带参数；
     - `parameters: Option<MaskParameters>`：`user_density`、`user_feather` 等；
     - `real: Option<RealMask>`。
2. **写入**：
   - `MaskSpec`（`crates/psd/src/builder.rs:136` 起）：
     ```rust
     pub struct MaskSpec {
         pub rect: Rect,          // 文档坐标
         pub data: Vec<u8>,       // 长度必须 == rect.width * rect.height
         pub default_color: u8,   // 矩形外填充值
         pub disabled: bool,      // true → 写 FLAG_DISABLED (flags & 2)
     }
     ```
   - `LayerSpec.mask: Option<MaskSpec>`（builder.rs:175）；`PsdBuilder::push_layer` 内部（builder.rs:390-410）会自动追加 **channel id = -2** 的 RLE/ZIP 通道、构造 `MaskData::Mask(LayerMask::new(rect, default_color, flags))`。`PsdBuilder` 写的 `LayerMask` 不置 bit0 相对标志，因此 **`MaskSpec.rect` 传文档绝对坐标**即可。
   - 注意 `LayerMask::new` 不会自动写密度/羽化参数（`parameters = None`，清掉 `FLAG_PARAMETERS`）；若导出后要保留已设置的浓度/羽化，有两条路：一期导出时把浓度/羽化**烘进 `MaskSpec.data`**（并令 `disabled` 原样写标志），保证 PS 打开画面 100% 一致；二期再扩展 builder 的 `LayerMask` 参数块。推荐一期直接烘进导出蒙版数据（同时原图层 RGBA 不乘蒙版），停用状态则由 `MaskSpec.disabled` 独立保留，画面与可编辑性都不丢。

### 4.2 本仓库 PSD 导入与导出路径

- 导入：`crates/io/src/psd.rs::parse_inner` 内 `decode_one`（约 230～285 行）：
  - 普通层走 `layer.rgba8()` 得到紧包围盒 `px_w × px_h`（起点 `rec.rect.left/top`），再调 `apply_layer_masks`；
  - 填充/调整层生成全画布缓冲后也调 `apply_layer_masks`；
  - 随后返回 `DecodedJob.pixels = Some((rgba, left, top, px_w, px_h))`，由 `pstouch.rs` 回填 `packed: Option<Arc<ExtBuf>>` / `baked`。
- PSD 导出：
  - `pstouch.rs:3937` 紧包围盒导出 `tracedraw_io::psd::layers_to_psd_tight`，`3978` 全画布导出 `pstouch_io::export_psd`（内部调 `layers_to_psd`）；
  - `crates/io/src/psd.rs::PsdExportLayer`（563 行）目前字段只有 `name/rgba/opacity/visible/blend/clipped/text/groups`，无蒙版字段；`layers_to_psd` 按 `l.rgba` 非零 alpha 求紧 bbox 并 `b.push_layer(spec)`（615-672 行）。
- PSDX：
  - `apps/tracedraw/src/pstouch_io.rs` 的 `PsdxLayerExtra`（612 行）通过尾部自定义块 **`LMET`** 序列化为 JSON（`PsdxLmetFile { v: 1, items }`），读取端对无 `LMET` 的旧文件有 `Default` 兼容（`extras_from_json` 失败/缺块时回默认）。
  - 已有 `flate2`（`ZlibEncoder`/`ZlibDecoder`，`pstouch_io.rs:15`）与 `base64 = "0.22"` 依赖，压缩后字符串嵌入 `PsdxLayerExtra` 不会给 APK 增加任何新 crate。

---

## 5. 本仓库具体实现设计

### 5.1 数据结构（挂在 `Layer` 上，像素用 `Arc` COW）

在 `apps/tracedraw/src/pstouch.rs` 新增（字段类型可放 `pstouch.rs` 或独立小模块 `layer_mask.rs`，推荐独立模块便于单测）：

```rust
/// 单通道蒙版平面：只存包围盒矩形 (x, y, w, h)，矩形外一律视为 default_color。
/// data 用 Arc 共享：撤销快照克隆 Layer 时不复制大块灰度缓冲，首次写入时再 make_mut。
#[derive(Clone)]
pub struct LayerMaskPlane {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub default_color: u8,        // 通常 255（显示全部）或 0（隐藏全部）
    pub data: std::sync::Arc<Vec<u8>>, // 长度严格 = w*h；0=黑(隐藏)，255=白(显示)
}

#[derive(Clone)]
pub struct LayerMaskData {
    pub plane: LayerMaskPlane,
    pub enabled: bool,            // false = 停用（PS 红叉），合成时直接视为全 255
    pub linked: bool,             // 默认 true：移动图层时蒙版跟随
    pub density: u8,              // 0..=255，默认 255（100%）
    pub feather: f32,             // 文档像素，默认 0.0
    pub rev: u64,                 // 每次内容/参数修改 +1，用于缓存与 GPU 失效键
    /// 有效权重缓存（全画布 w*h 或行带缓存），仅运行时存在，不进文件/不参与相等比较
    pub eff_cache: Option<std::sync::Arc<Vec<u8>>>,
    pub eff_cache_key: (u64, i32, i32, u32, u32, u8, u64), // 简化：存 (rev, feather_bits, doc_gen) 即可
}
```

`Layer` 增加字段（`#[derive(Clone)]` 自动可用）：
```rust
layer_mask: Option<LayerMaskData>,
/// 会话内单调递增计数器来源：可用 App 级 next_mask_rev: u64 分配，避免快照回滚后 rev 碰撞
```

`PSTouchApp` 增加编辑态字段（**必须全部加入 `DocSnapshot` 或明确在 `capture`/`restore` 中成对保存恢复**，见 §5.8）：

```rust
/// Some(li) = 正在编辑第 li 层的蒙版；None = 正常编辑图层像素
active_mask_layer: Option<usize>,
/// 蒙版查看方式：正常画面 / 灰度单独查看 / 红色半透明叠加
mask_view: MaskViewMode,          // Normal | SoloGray | RedOverlay
/// 蒙版画笔目标灰度：0=黑(隐藏)，255=白(显示)，或 1..=254 灰
mask_brush_value: u8,             // 默认 0 还是 255？进入编辑默认 0(黑笔隐藏) 对齐 PS 默认黑前景
/// 有效权重缓存代次 / 图层原始像素代次，供 GPU 与合成缓存做 key
layer_raster_rev: u64,            // 或复用现有 thumb_dirty/raster_cache 失效钩子递增
next_mask_rev: u64,
```

**选 `x,y,w,h` 紧包围盒而非全画布的理由**：52.9MB 示例 PSD 为 4724×7087（约 3348 万像素），单个全画布蒙版 33.5MB；10 个蒙版仅撤销几步就会膨胀到数 GB。紧包围盒 + `Arc` 写时复制 + 笔画 bbox 局部扩展，内存与撤销开销可控。若 `default_color = 255` 的纯白蒙版甚至可不分配 `w*h` 数据（增加 `is_solid_white()` 快捷判断，或新建时先给 `(0,0,0,0)` 空矩形 + `default_color=255`，第一次落笔再按需扩矩形）。**推荐允许 `w=0 || h=0` 的空平面**：空平面意味着全平面都是 `default_color`，能省掉新建全白蒙版的 33MB 分配。

### 5.2 蒙版几何读写与灰度印章算法

核心函数（纯函数，方便脱离 UI 单测）：

1. **取样 `sample_raw(&self, doc_x: i32, doc_y: i32) -> u8`**：
   - 若 `(doc_x, doc_y)` 落在 `[x, x+w) × [y, y+h)` 内，返回 `data[(doc_y-y)*w + (doc_x-x)]`；
   - 否则返回 `default_color`。
2. **矩形平移 `translate(&mut self, dx: i32, dy: i32)`**：只改 `plane.x += dx; plane.y += dy`，数据零拷贝（若未链接只移它；链接时与图层同步调用）。
3. **局部写入印章 `stamp_mask_plane(&mut self, cx, cy, radius, target_grey, stroke_flow, selection)`**：
   - 采用**覆盖率 → 向目标灰度插值**，而不是 procraft 叠黑式的无上限累加：
     - 每个笔章计算像素覆盖率 `cov ∈ [0,1]`（复用 `pstouch.rs` 现有 `stamp_mask` 的圆头距离抗锯齿衰减与步长逻辑，保证手感和原画笔一致）；
     - 若 `sel`（活动选区）存在，再乘 `sel[i]/255`（有选区时只能在选区里修蒙版）；
     - `dst = round(dst * (1 - cov*flow) + target_grey * (cov*flow))`。
     - 这样同一笔画内部重叠段不会反复加深成硬块，松开手再画一笔才叠加，符合 PS 画笔不透明度手感（`flow` 可取当前笔刷不透明度 `cur` 的不透明度字段）。
   - **自动扩包围盒**：若印章外接圆超出当前 `[x,y,w,h]`（或当前是 `w=0` 空平面），先把覆盖新旧并集的新缓冲用 `default_color` 填满、拷入旧 `data`，再写新像素；写入前通过 `Arc::make_mut(&mut plane.data)` 完成 COW。整个笔画的「按需扩一次包围盒」放在 `finish_stroke` 或 `begin_stroke` 预算笔画 bbox 时做一次，避免每个印章点都 realloc。
4. **反相**：对 `plane.data` 全量 `v = 255 - v`（若 `w==0` 则把 `default_color = 255 - default_color` 翻转），`rev += 1`；禁用状态下也允许反相数据本身（与启用开关互不干扰）。**比依赖 PSD 过时的 `FLAG_INVERT` 位更可靠**，导入旧文件时先一次性把 invert 位折算进像素并清除标志即可（注意 flag bit2 在官方规范里已标 obsolete，若与 `-3` 或参数并用需对照样张测试，不可盲目双反相——见 §5.4）。

### 5.3 有效蒙版权重与合成接入（保证所有出口画面一致）

**唯一权威函数**（放在 `crates/psd-composite/src/masks.rs`，供 CPU 合成、缩略图、PSD 应用蒙版、调整层共用数学）：

```rust
/// 计算指定画布/行带范围内的有效蒙版权重（0=全隐, 255=全显）。
/// 顺序对齐 psd-tools：铺 default_color 背景 → 羽化（相对 bg）→ 浓度 → 启用开关。
pub fn effective_mask_plane(
    plane_rect: (i32, i32, u32, u32), // w==0 表示纯 default 空平面
    plane_data: &[u8],
    default_color: u8,
    density: u8,
    feather: f32,
    enabled: bool,
    doc_w: usize, doc_h: usize,
    band_y0: usize, band_y1: usize,   // 行带计算可只取与 feather 半径外扩后的交集
) -> Vec<u8> // 长度 = doc_w * (band_y1 - band_y0)
```

计算规则：
1. `!enabled` 或 `density == 0`：直接全 255（全显）。
2. 羽化：复用/抽取 `apply_mask_params` 的三次水平 + 三次垂直 box 模糊（边界参照 `bg = default_color` 延伸）。注意必须带 `band` 外扩羽化半径读取邻域，防止按行带合成时出现横向接缝；一期为了稳妥可先算整画布 `eff_cache`（33MB 临时缓冲用完即释放，仅对含羽化的少数蒙版缓存），普通无羽化蒙版直接零缓冲按行映射。
3. 浓度（**正确公式，须修正现有函数**）：
   `share = density as f32 / 255.0; v = (share * v + (1.0 - share) * 255.0).round()`。
   这与 psd-tools `_user_mask_coverage` 的 `shape = share * shape + (1 - share)` 完全一致。
4. 写入/缓存：当 `density == 255 && feather <= 0` 时走快速路径，不生成整画布缓存，直接在为图层生成的 RGBA 缓冲上按 `(x - plane.x, y - plane.y)` 乘 alpha；矩形外乘 `default_color`。
   - alpha 相乘统一用 `(a * m + 127) / 255`（四舍五入，避免与现有 `multiply_alpha_by_mask` 截断差异造成 1 LSB 抖动；一旦选定，测试以同一函数对齐）。

**在哪一步乘到图层像素？**  
放在「**获取某层用于合成的未混合 RGBA**」的统一出口（`pstouch.rs` 中构建 `LayerBandMeta` 的闭包、`compute_lazy_composite`、`composite_stack_from_bufs`、缩略图生成 `thumb` 以及 `pstouch_gpu.rs` 取层像素处），在 **FX/样式之前**还是之后需统一：
- 本方案定为：生成 `base_rgba = layer_raw_rgba()`（未乘蒙版），若有启用蒙版则对 `base_rgba` 的 alpha 乘有效权重 → 得到 `masked_base`，后续 FX（`styled_cache`）、剪贴组 `base_alpha`、普通混合、`pstouch_gpu` 全部基于 `masked_base`。
- 这样 `base_alpha` 自然来自乘过蒙版的 alpha（`masks.rs:645` 附近 `g.buf` 提取 alpha 的现有逻辑无需改），**自动满足「剪贴跟随基底蒙版」**。
- 为避免每次合成重复扫描分配，新增缓存：
  `masked_layer_cache: Option<(u64 /*source raster rev*/, u64 /*mask eff rev*/, std::sync::Arc<Vec<u8>>)>`
  放在 App 侧按图层下标的 `Vec<Option<...>>`（或放进 `Layer` 字段随 `raster_cache` 一起失效）；
  - 纯 `packed` 图层原本以 `Arc` 指针身份作为 GPU 纹理缓存键（`pstouch_gpu.rs:6` 注释）：一旦蒙版变化，`packed` 指针本身没变！**必须让 GPU 缓存键改用「已乘蒙版后的 `Arc<Vec<u8>>` 缓冲指针 + mask.rev」**，或让含活动蒙版的层走非 `packed` 快路径的 `masked_base` 上传分支（`FlatKind::Layer(i)` 的数据源指向缓存的 `masked_base`），确保画笔涂蒙版时 GPU 画面立即刷新且不污染原 `packed`。
- 画布额外叠加显示：
  - `mask_view == SoloGray`：直接在主合成之上铺一层不透明度 1 的灰度蒙版 RGB 图（不进导出、不进历史像素），蒙版停用时也应显示真实灰度方便查看（PS 查看蒙版通道同理）；
  - `mask_view == RedOverlay`：复用现有 `mask_tex` 红色叠加绘制代码，但内容来自 `(255 - eff_m)` 或 `eff_m`（统一约定：红色覆盖处 = 被隐藏处，与快速蒙版红区语义一致，用户已有肌肉记忆）；
  - `layer_mask` 面板缩略图：灰度渲染 `plane`（黑底白图，不做透明棋盘格，矩形外填 `default_color`），停用时叠加红叉矢量线。`thumb_dirty` 在蒙版笔画结束、反相、停用切换、参数应用时置 true。

### 5.4 修正现有 PSD 蒙版导入并拆分「提取蒙版」与「烘矢量蒙版」

文件：`crates/io/src/psd.rs`。

当前 `apply_layer_masks`（468～555 行）同时干了两件事：用户蒙版乘 alpha、矢量蒙版乘 alpha。改为拆成两个函数：

1. `extract_user_mask(layer: &Layer<'_>, canvas_w: usize, canvas_h: usize) -> (Option<ImportedUserMask>, Vec<String>)`
   - `lm = rec.layer_mask()`；若 `layer.user_mask()` 返回 `None` → `(None, ...)`（注意 `user_mask()` 优先选 `-3`）。
   - 解码 `GrayImage { left, top, width, height, data, default_value }`。
   - **坐标处理**：检查 `lm.flags & LayerMask::FLAG_RELATIVE != 0` 时 `left/top` 是否相对图层原点；查 `rust-motion` `channel_rect` 实现确认其是否已换算，**用一张非 (0,0) 原点图层的测试 PSD 验证**，最终把蒙版矩形统一换算成画布绝对坐标 `(gx, gy)`。若蒙版矩形完全落在画布外且 `default_value` 已知，也保留原始坐标与尺寸（支持未来移回画布），不要做破坏性裁剪。
   - 填充 `default_color`：用 `m.default_value`（优先）或 `lm.default_color`，赋给 `plane.default_color`。
   - `enabled = lm.flags & LayerMask::FLAG_DISABLED == 0`。
   - `density = params.user_density.unwrap_or(255)`，`feather = params.user_feather.unwrap_or(0.0)`（字段单位/类型以 `rust-motion::MaskParameters` 定义核对后转换）。
   - `FLAG_INVERT`（bit2，值 4）：规范标记 obsolete。一期策略：**仅当设置且不是 `user_mask_from_render` 冲突时做一次性 `255 - v` 反相并忽略该位**，并用 `psd-tools` 合成结果对拍；若实测样张出现双反相，则以 psd-tools `masks.py` 对 `invert` 的实际判断为准。
   - 若 `lm.flags & 8`（`user_mask_from_render`，即 Photoshop 为矢量蒙版自动生成的渲染缓存）：若同时存在启用的 `vmsk/vsms` 且矢量路径将另行烘焙，需要避免「同一个矢量轮廓既烘进 alpha 又作为用户蒙版再乘一次」。psd-tools 对此有专门判断（`user_mask_from_render and vector_mask` 时处理逻辑不同）。一期稳妥规则：**检测到 `user_mask_from_render` 且存在未停用矢量蒙版时，优先按矢量蒙版生成/烘焙，不把该自动渲染缓存重复挂为用户像素蒙版**（或忽略矢量蒙版烘焙、仅保留提取出的用户蒙版平面——二选一，推荐后者更简单且保住灰度信息：忽略 `vmsk` 再烘焙，因为 `user_mask_from_render` 的灰度平面本身就是该矢量蒙版的精确光栅化，羽化与浓度参数已挂在 `params` 上）。

2. `bake_vector_mask_only(layer: &Layer<'_>, rgba: &mut [u8], px_w: usize, px_h: usize, ox: i32, oy: i32, canvas_w: usize, canvas_h: usize)`
   - 把现有矢量蒙版光栅化 + `multiply_alpha_by_mask` 保留，但**传入图层的 `(px_w, px_h, ox, oy)` 局部坐标偏移**：遍历矢量画布坐标 `(cx, cy)` 命中当前图层像素局部坐标 `(cx - ox, cy - oy)` 时相乘，彻底修掉原先紧包围盒线性索引错位的问题。
   - 返回的 `DecodedJob.pixels` 是**只烘了矢量蒙版、未烘用户蒙版**的原始像素；用户蒙版结构随 `DecodedJob` 新增字段 `user_mask: Option<ImportedUserMask>` 一并带回主线程，赋给 `Layer.layer_mask`。
   - 调整层分支：调整层原本有自己的 `adjust.mask`（`psd_adjust.rs` 读取全画布权重）。为避免两个蒙版语义重叠，调整层继续沿用现有调整层蒙版逻辑（或导入时把用户蒙版赋给调整层、合成时 `adjust.mask` 与 `layer_mask` 相乘）。**一期选择**：调整层不另挂 `Layer.layer_mask`（`layer_mask` 菜单对调整层禁用或提示调整层自带蒙版），普通像素/文字层正常提取；界面后续需要再合并。

### 5.5 导出：PSD 与 PSDX 同步保真（铁律：特性同步 PSD/PSDX）

#### A. PSD 导出（`crates/io/src/psd.rs` + `pstouch.rs` + `pstouch_io.rs`）

1. `PsdExportLayer<'a>` 增加字段：
   ```rust
   pub user_mask: Option<&'a LayerMaskExport>, // { plane, enabled, density, feather }
   ```
2. `layers_to_psd` 与 `layers_to_psd_tight`（692 行起，处理紧 bbox 输入的版本）两处都改：
   - `rgba` 必须是**未乘用户蒙版的原始像素**（若 `rgba` 来自原始 `packed`/`baked` 天然满足；禁止传合成缓存 `masked_base`）。
   - 紧 bbox 计算只用 `l.rgba` 的 alpha：即使蒙版把整层遮黑，图层自身 alpha 范围仍在，保证图层记录矩形稳定。
   - `spec.mask`：把有效蒙版（先折叠 `density` 与 `feather` 进灰度数据；`enabled` 单独传给 `MaskSpec.disabled`）生成 `MaskSpec`：
     - 若平面为空（`w==0`）：`rect = Rect::from_xywh(0, 0, 1, 1)`（或宿主 bbox，取宿主 bbox 更自然）、`data = vec![default_color; rect_area]`、`default_color = plane.default_color`；
     - 否则 `rect = Rect::from_xywh(plane.x, plane.y, plane.w, plane.h)`，`data` 为该矩形灰度（与 `w*h` 等长）。注意若平面 bbox 含负数坐标，`Rect` 支持 `i32` left/top，PSD 规范允许蒙版矩形越出画布。
     - `disabled: !enabled`。
   - 合成预览 `composite`（文件 1057 合并图资源）**必须传入已应用全部图层蒙版后的画面**，否则文件缩略图/其他非分层查看器看到的合并图是错的。检查 `pstouch.rs:3937` 与 `build_export` 传入的 `comp_buf` 本来就是走统一合成管线的输出——只要 §5.3 在统一合成管线接入，合并图自动正确。
3. 文字层：若文字层光栅缓存已是当前未遮罩字形像素，`spec.mask` 照常写 `-2`，`TySh` 照常写，Photoshop 里仍是可编辑文字 + 可编辑蒙版。

#### B. PSDX 导出/导入与内部「保存」

文件：`apps/tracedraw/src/pstouch_io.rs`（`.psdx` 同时用于导出和内部「完成→保存」，二者必须同步支持）。

1. `PsdxLayerExtra` 增加（serde 默认值保证旧文件反序列化成功）：
   ```rust
   #[serde(default)]
   pub layer_mask: Option<PsdxMaskExtra>,

   // 结构：
   pub struct PsdxMaskExtra {
       pub x: i32, pub y: i32, pub w: u32, pub h: u32,
       pub default_color: u8, pub enabled: bool,
       pub density: u8, pub feather: f32,
       pub zdata_b64: String, // Zlib(原始 w*h 灰度字节) 的 base64；w==0 时为空字符串
   }
   ```
   - 用 **zlib(level 3) + base64**（复用 `pstouch_io.rs` 已有的 `ZlibEncoder/ZlibDecoder` 和 `base64` crate），比现有调整层 `rle_encode_mask` 再转 JSON 数字数组紧凑得多：摄影类蒙版通常能压到几十～几百 KB，JSON 体积只再乘 1.33。
   - 解压后**严格校验长度 == `w*h` 且 `w as u64 * h as u64` 不溢出、不超过合理上限（如 2 亿像素）**，防损坏文件撑爆内存（对齐文件内 `rle_decode_mask` 的长度防御风格）。
2. `extras_to_json`（650 行）：
   - 全空判断改为所有项 `... && e.layer_mask.is_none()` 才返回 `None`（无任何蒙版/扩展属性时仍不写 `LMET`，旧输出保持逐字节一致）；
   - 写入前对每个 `layer_mask.plane.data` 克隆裸 `Vec<u8>`（`as_ref().to_vec()`）压缩编码——不要像调整层那样直接覆写 `adj.mask` 字段再复用对象。
3. `extras_from_json`：解码 `layer_mask` → 还原 `LayerMaskData`（`rev` 重新分配新值、`eff_cache = None`），`LMET` 版本号保持 `v: 1` 或升 `2`（读取端目前不强校验 v，可选字段向后兼容）；若升 v2，确认旧版 App 忽略未知字段不会崩（serde 默认忽略未知字段，安全）。
4. 检查 `export_psdx_compact` 写入 `LAYR` 的像素源：它通过 `tight_layer` 闭包取像素（`pstouch.rs:3985` 传 `self.psdx_tight_cow(i)`）。**必须确认 `psdx_tight_cow(i)` 返回的是未乘蒙版的原始图层像素**，绝不能返回加了蒙版的 `masked_base`；导入 PSDX 时 `import_psdx_impl` 从 `LMET` 回填 `layer_mask`（1214 行附近的循环里挂到对应 `Layer`），原像素不动。这样内部「完成→保存 `.psdx`」再打开，蒙版可继续编辑、像素不乱。

### 5.6 手机 UI 入口与面板布局（严守铁律：不改原按钮位置与手势，新入口放末尾，不越屏）

#### A. 图层行视觉与点击

- 现有图层行（`layer_panel` / 列表项）左侧眼睛与图层缩略图位置**不动**。仅当 `layer.layer_mask.is_some()` 时，在**原图层缩略图右侧紧邻**画一个同高（宽可约 `thumb_w * 0.82`）的灰度蒙版缩略图；两缩略图之间上方/缝隙画链条图标（链接态）或不画（断链）。
- 宽度来源：**从名称文本的弹性宽度中扣**，绝不向右挤占「加宽后的面板按钮 / 删除 / 多选」等原有按钮；300dp 极窄屏 + 未拓宽面板时，蒙版缩略图最小宽度 clamp 为 `28px`、间距 `4px`，名称区允许省略号（参考 8.14 面板拓宽按钮，用户拓宽后蒙版缩略图与名称都更清晰）。
- 选中态边框：
  - `active_mask_layer.is_none()` 且该层为当前层 → **图层缩略图**画高亮框；
  - `active_mask_layer == Some(i)` → **蒙版缩略图**画高亮框（白框/主题色框），图层行本身保持选中背景。
- 手势（只加在新增的蒙版缩略图热区上，不改变原图层缩略图单击/拖动习惯）：
  - 单击蒙版缩略图 → 设 `current_layer = i`、`active_mask_layer = Some(i)`、打开底部蒙版工具条（见下）。
  - 长按蒙版缩略图 → 弹蒙版操作菜单（与属性面板按钮同源）。
  - 单击原图层缩略图 → 维持原选中图层逻辑，并清 `active_mask_layer = None`（切回像素编辑）。

#### B. 功能入口放哪里（新入口一律放原功能组末尾）

1. **图层属性面板**（点开图层属性后的列表）：在现有条目（含 8.11 末尾的「剪贴到下方」等）**之后追加**：
   - 无蒙版时：末尾加「添加图层蒙版」（无选区→显示全部；有选区→显示选区；弹一个小菜单含「显示选区 / 隐藏选区 / 显示全部 / 隐藏全部 / 从透明度」，全部在 `fit_window` / 最大宽约束内，`horizontal_wrapped` 或竖排按钮避免超屏宽）。
   - 已有蒙版时：末尾依次追加蒙版分组：「蒙版：启用开关」「链接图层开关」「反相」「浓度滑块（0～100%）」「羽化滑块（0～100px）」「查看蒙版（灰度/红叠加循环）」「载入选区」「复制蒙版到当前层」（复制到其他层可选一期简化为对当前多选目标批量应用）、「应用蒙版」「删除蒙版」。
2. **选区相关底栏/菜单**：在选区操作原有功能组**末尾**追加「转为图层蒙版」（等同以当前选区「显示选区」给当前层建蒙版，建后可选保留或取消选区——PS 建完保留选区但退出无影响，建议保留选区不打扰用户，仅提示一句）。
3. **底部编辑条（选中蒙版缩略图时的情境条）**：
   - 不替换掉整个图层面板，也不新建独立界面；沿用现有属性/快捷底栏模式，在底部显示一行紧凑蒙版工具条（窄屏用两行或横向 `ScrollArea` 仅限工具条内部且默认关键按钮全可见）：
     - 左：`[黑=隐藏 | 白=显示 | 灰]` 三态循环按钮（宽固定约 76～92px，点击循环 黑0→白255→50%灰128）+ 不透明度滑块；
     - 中：`画笔`（回到原画笔工具画蒙版）、`擦除/反向笔`（一键切到另一色，省得来回调色板）、`反相`、`停用`；
     - 右：`完成蒙版编辑`（只把 `active_mask_layer` 清回 `None` 切回像素，不应用不删除蒙版）+ 原有图层按钮。
   - 底部高度继续遵守 `BAR_H` 约束，不撑高底栏、不挡画布过多区域。

### 5.7 画笔、选区、移动、变换与撤销的细节接线

1. **落笔分流**：
   - 现有 `begin_stroke`（4733 行附近）构造 `Stroke { on_mask, ... }`：`on_mask` 目前专供快速蒙版。扩展语义或新增字段 `layer_mask_target: Option<usize>`：
     - 若 `active_mask_layer = Some(li)`：仅当 `li == current_layer`（选中蒙版时已强制保证）且工具为画笔类时，`layer_mask_target = Some(li)`，`on_mask = false`（避免误入快速蒙版 `paint_on_mask` 分支，4900 行 `finish_stroke` 现有 `else if cur.on_mask` 优先走快速蒙版）。
     - 在 `finish_stroke` 最前面分支：若 `cur.layer_mask_target` 为 `Some(li)` → 调 `paint_on_layer_mask(li, &cur)`，更新 `layer_mask`（`Arc::make_mut` 后写入、按需扩 bbox、`rev = alloc_rev()`、清 `eff_cache`、置 `thumb_dirty` 与画布脏标记），**完全不碰 `baked/packed/strokes/ext`**，然后 `return`。
     - 前景色处理：画蒙版时不修改用户调色板里的前景色 RGB（只使用 `mask_brush_value` 这个独立字段），退出蒙版后用户原来的颜色不丢——比 PS 强制改黑白更贴心且不破坏习惯。
     - 选区约束：`paint_on_layer_mask` 传入 `self.selection.as_deref()`，有选区时印章只写入选区内。
2. **填充 / 渐变 / 橡皮 / 滤镜**：
   - 油漆桶在蒙版激活且点击处未被选区排除时，可用现有容差 flood fill 在 `plane` 上填目标灰度（需扩 bbox 到整画布受影响区域——最简单直接扩到整画布矩形并填 `default_color` 后 flood）；
   - 滤镜/调色菜单在 `active_mask_layer.is_some()` 时：一期禁用颜色类调色（色相饱和度等对灰度无意义），开放「反相、高斯模糊（羽化笔修）」，或者统一提示「正在编辑蒙版，仅支持画笔/填充/反相」并禁用，**防止误把灰度蒙版写回彩色 `baked`**。推荐一期直接对非画笔/选区类工具做守卫：执行前若 `active_mask_layer.is_some()`，自动切回图层像素目标或弹出提示（默认「自动切回图层像素」会让用户以为在画蒙版却画了颜色，更危险；应**提示并中止本次破坏性像素操作**）。
3. **移动工具（含多选会话 `MultiSession` 与 `translate_layer_pixels`）**：
   - 单选拖动图层像素：若 `layer_mask.linked && active_mask_layer.is_none()` → 图层与 `plane.x/y` 同加 `(dx, dy)`；若 `!linked` → 只移图层像素。
   - 选中蒙版缩略图时移动 → **只移蒙版 `plane.x/y`**，图层像素不动。
   - 多选批量移动：对每个参与图层按其 `linked` 规则处理（蒙版本身不单独进 `MultiSession` 多选列表）。
4. **自由变换（`transform_enter` / 应用 / 取消）**：
   - 进入变换时记录 `transform_on_mask: Option<usize>`（取当时的 `active_mask_layer`），变换矩阵作用于该层的蒙版 `plane` 而不是图层像素：应用时把蒙版平面重采样到新 bbox（双线性或最近邻，PS 蒙版默认双三次/双线性，一期双线性即可）写回 `plane`（保持 `default_color` 为矩形外填充），`rev` 更新；取消时蒙版原样恢复。
   - 未链接状态下拖动变换框不移动另一方的中心；默认链接时若用户通过变换手柄改尺寸，PS 链接态移动图层仍同步，变换框若只针对蒙版目标就只变蒙版（规则明确写死，避免「图层变了蒙版没变」的歧义）。
5. **撤销与 8.24「待应用点撤回 = 取消当前修改」规则衔接**：
   - `DocSnapshot`（约 5613 行 `capture` 附近）当前已快照 `layers` 与 `quick_mask`。检查快照结构体里是否有 `layers: Vec<Layer>`（是）：因为 `LayerMaskData` 在 `Layer` 内且像素为 `Arc<Vec<u8>>`，`capture()` 克隆 `layers` 自动零拷贝带上蒙版。
   - 把 `active_mask_layer`、`mask_view`（以及若会影响后续笔画落点的 `mask_brush_value`）加入 `DocSnapshot` 与 `capture/restore`，同时 `restore` 里把 `mask_tex_dirty = true`、相关层 `thumb_dirty = true`（或在快照恢复后统一刷所有层缩略图脏标，量小可接受）。注意蒙版 `eff_cache` 不共享进快照，恢复后置 `None`。
   - `has_pending_apply_edit()` / `cancel_pending_apply_edit()`（8.24）：蒙版本身**不是待应用预览**（每笔实时生效、直接可撤销），所以正常涂蒙版点右上角撤回走普通 `op_undo()` 撤一笔；但若用户在蒙版目标上打开了自由变换/调整预览而未点应用，8.24 逻辑**优先取消这层预览（变换只还原蒙版平面，不碰历史）**，行为自然一致，只需确保变换取消分支识别 `transform_on_mask` 而不是去回滚图层像素。
6. **删除/复制/清空图层等现有数据操作同步**：
   - `duplicate_layer`：`Layer::clone` 自动带蒙版 `Arc`（COW 安全，两层各自编辑时 `make_mut` 分离）。
   - 图层向下合并、合并可见、拼合、整组合并、多选合并、AI 消除等直接改 `baked` 的入口：统一在合并前对参与层调用 `applied_to_alpha()`（内部走 `effective_mask` 乘 alpha）生成临时像素源，合并完成后蒙版随源图层被移除/替换；不得留下「合并了像素却漏乘蒙版」的分支。

---

## 6. 分阶段落地步骤与文件改动清单

建议按 5 个可独立编译、可单测验收的步骤推进，每步都不留「半接入导致画面时有时无」的中间态：

| 阶段 | 改动文件 | 具体内容 | 验收门槛 |
| --- | --- | --- | --- |
| **P1 数据模型 + 纯函数 + 数学修正** | `crates/psd-composite/src/masks.rs`（修正密度公式、暴露纯函数）、新建 `apps/tracedraw/src/layer_mask.rs`（或 `pstouch` 子模块）、`pstouch.rs` `Layer` 字段 | `LayerMaskPlane/LayerMaskData`、空平面、sample/translate/stamp COW、expand_bbox、effective weights（羽化+浓度+disabled） | 纯函数单测全绿：密度 50% 时 0→128、255→255；空平面不占内存；COW 改一层不动另一层快照 |
| **P2 PSD 导入提取与 PSD 导出 `-2` 通道** | `crates/io/src/psd.rs`（`PsdExportLayer` 加字段、`extract_user_mask`、`bake_vector_mask_only` 局部坐标修复、两处导出函数）、`pstouch_io.rs` 导出包装、`pstouch.rs` 导入回填与 `PsdExportLayer` 构造点 | PSD 用户蒙版不再烘死；矢量蒙版按正确局部偏移烘焙；PSD 导出 `-2` + `MaskSpec.disabled` + 原始 RGBA + 含蒙版合并图 | 构造带蒙版 PSD 往返：未乘蒙版图层 alpha 不变、`user_mask()` 数据一致、停用标志一致、PSD 合成结果与 psd-tools 对拍误差在阈值内 |
| **P3 PSDX / LMET 同步与内部保存** | `apps/tracedraw/src/pstouch_io.rs` | `PsdxLayerExtra.layer_mask`（zlib+base64、长度校验）、`psdx_tight_cow` 保持原始像素、导入回填 | PSDX 导出→导入往返蒙版逐字节一致；无蒙版旧文件逐字节输出不变；旧版 LMET 无新字段可正常读 |
| **P4 统一合成与缓存失效** | `pstouch.rs` 图层像素合成入口、`crates/psd-composite/src/masks.rs`（剪贴 `base_alpha` 验证）、`pstouch_gpu.rs` 缓存键/数据源 | `masked_base` 统一入口；FX、普通 CPU、行带 lazy、GPU 普通层、剪贴组、缩略图、合并预览、合并图层全部走它 | 涂黑蒙版后 CPU 合成与 GPU 预览一致；被遮基底上的剪贴层跟着消失；合并后无隐藏像素复活 |
| **P5 手机交互、撤销、变换与打磨** | `apps/tracedraw/src/pstouch.rs`（图层行双缩略图、属性末尾蒙版组、底部蒙版情境条、`finish_stroke` 分流、移动/变换/快照/8.24 联动、合并入口）、文档追加实现记录 | 全部 UI 与手势接线；300px 窄屏与面板拓宽检查；PSD/PSDX/内部保存三链路联调 | 全部新增单测 + 既有 `pstouch` 测试（含 `outside_canvas` 等共享 `doc_size` 测试）通过；未打包（除非用户明确说「打包」） |

> 测试运行纪律沿用本仓库既有约定：涉及全局 `doc_size()` 的测试串行跑（`--test-threads=1`），测试中途断言 panic 后注意恢复 `doc_size`，避免连带其他测试误败。

---

## 7. 必须覆盖的自动化测试清单

1. **灰度与浓度数学**
   - 全白平面 `density=128` → 全平面约 128（若平面本身是 255，`share*255+(1-share)*255 = 255`！注意：白平面在 50% 浓度下**仍是 255**，不是 128！应为 `m=0` 时变 128）。测试断言写准：`m=0 → 128`、`m=255 → 255`、`m=128 → 191`。
   - `disabled=true` → 任意输入都输出 255。
   - 羽化在黑白交界中心保持约 128，远离边界趋向 0/255，边缘外延续 `default_color`。
2. **蒙版编辑与 COW**
   - 白蒙版上用黑笔画一笔 → 落点中心变 0，笔画外不变；再叠一笔同色在同位置，第二笔（独立 stroke）平滑加深而不出现方章接缝。
   - 选中区域外涂画 → 选区外像素保持原值。
   - 复制图层后编辑副本蒙版 → 原图层蒙版不变（`Arc::make_mut` 验证）。
   - 全黑隐藏蒙版叠白笔 → 仅笔画区恢复显示；超画布负坐标处落笔再移回，像素仍在。
3. **移动、链接与变换**
   - 默认链接：移动图层 `(dx,dy)` 后 `plane.x/y` 同步加；取消链接后移图层只改图层 `ext`/像素偏移、`plane.x/y` 不变；选中蒙版移动只改 `plane.x/y`。
   - 蒙版变换应用/取消：取消后 `plane` 逐字节还原；变换未应用时点顶栏撤回 → 只取消变换、不撤前一笔蒙版历史（对齐 8.24）。
4. **合成与剪贴**
   - 红层 50% 灰蒙版叠在白底上 → 结果接近 `0.5*红 + 0.5*白`（误差 ≤1）。
   - 蒙版遮黑的基底 A + 剪贴到 A 的蓝层 B → 对应位置蓝层也不显示（`base_alpha` 已含蒙版）。
5. **PSD 往返**
   - `PsdBuilder` 手写含非零 `left/top` 图层 + 非零 `left/top` 蒙版矩形 + `default_color=0` + `disabled` 的 PSD：
     - 导入后 `layer_mask` 提取位置与数值正确；
     - 原图层紧包围盒像素 alpha **未**被蒙版修改；
     - 再导出 `layers_to_psd` / `layers_to_psd_tight`，用 `PsdFile` 读回 `user_mask()` 与 `layer_mask().flags`，并计算画布合成对比原合成。
   - 含 `vmsk` 与 `user_mask_from_render` 的样张（可参考 `psd-tools` 测试资产 `masks.psd`）不出现双重蒙版或平方变暗。
6. **PSDX 与内部保存**
   - 带羽化/浓度/停用/负坐标蒙版的文档走 `export_psdx_compact` → `import_psdx_compact` → `Layer.layer_mask` 完全一致；导出图层 RGBA 为未乘蒙版原值；无蒙版工程导出字节与改动前一致。
7. **窄屏布局**
   - 300px 与 360px 逻辑宽下，图层面板含蒙版缩略图时所有原按钮右边缘 ≤ 可用宽度；属性面板蒙版控制区滑块与按钮不溢出窗口。

---

## 8. 风险与防坑速查（给实现者）

1. **双重乘蒙版（最常见、画面变暗一倍）**：只要 `Layer.layer_mask` 已独立保存，导出 PSD/PSDX 的图层像素与合并缓冲之外的图层缓存**绝不能提前乘蒙版**；只有点「应用蒙版」才把有效权重乘进像素一次。同理「从透明度创建蒙版」若把原 alpha 原样复制成蒙版，同时又保留原图层非 255 的 alpha，半透明边缘会被乘两次而变暗；实现时若采用「从透明度」，应同步把图层像素 alpha 归一到 255（不透明处保留 RGB）后再叠这张透明度蒙版，使合成前后画面完全一致。
2. **GPU 纯 `packed` 缓存键不含蒙版代次**：蒙版更新但 `packed` 没变，若只复用原 `Arc` 键上传旧纹理，真机就会出现「涂蒙版画布不动、切图层才刷新」。必须把蒙版有效缓冲纳入缓存键（见 §5.3）。
3. **剪贴基底漏乘蒙版**：剪贴组提取 `base_alpha` 的地方必须用 `masked_base`，否则遮住的区域漏出剪贴内容。
4. **浓度公式写反或乘错**：记住「浓度越低 = 蒙版效果越弱 = 越接近白色 255」，不是越透明黑。公式 `share*m + (1-share)*255`。
5. **蒙版与快速蒙版串台**：`Stroke.on_mask` 是快速蒙版专用；图层蒙版用独立字段/分支，进入 `active_mask_layer` 前若 `quick_mask.is_some()` 先退出快速蒙版（或禁止进入并提示），退出文档/新建/导入（`reset_doc_state`）时清空 `active_mask_layer`、`mask_view = Normal`。
6. **停用蒙版导出丢失**：不学 procraft 导出时 filter `m.visible`；用 `MaskSpec.disabled` 保留。
7. **撤销快照忘存 UI 目标态**：只存 `layer_mask` 像素不存 `active_mask_layer` 会导致撤销后蒙版像素回来了但画笔去画图层了；快照字段成对维护。

---

## 9. 参考资料与可核查链接

### 9.1 Adobe 官方图层蒙版文档

- 添加图层蒙版（显示全部/隐藏全部、显示选区/隐藏选区、从透明度、跨图层移动复制）：  
  https://helpx.adobe.com/cn/photoshop/desktop/create-masks/layer-masks/add-layer-masks.chromeless.html
- 编辑图层蒙版（黑白灰涂画、蒙版与图层缩略图切换、粘贴进蒙版）：  
  https://learn.adobe.com/cn/photoshop/using/editing-layer-masks.html
- 禁用或启用图层蒙版（停用红叉、Shift 点击语义）：  
  https://helpx.adobe.com/cn/photoshop/desktop/create-masks/layer-masks/disable-or-enable-layer-masks.html
- 应用或删除图层蒙版：  
  https://learn.adobe.com/bg/photoshop/desktop/create-masks/layer-masks/apply-or-delete-layer-masks.html
- 微调图层蒙版（密度 Density、羽化 Feather、输出到图层蒙版、PSD 保留蒙版）：  
  https://helpx.adobe.com/ph_fil/photoshop/how-to/fine-tune-layer-masks.html
- 存储选区与 Alpha 通道蒙版（蒙版通道作为 Alpha 通道载入选区）：  
  https://helpx.adobe.com/cn/photoshop/using/saving-selections-alpha-channel-masks.html
- Adobe Photoshop 产品页「添加图层遮色片」（Alt 添加隐藏蒙版、蒙版移动复制说明）：  
  https://www.adobe.com/tw/products/photoshop/masking
- PSD 官方文件格式规范（Layer Mask / channel id `-2`、`-3`、flags 与 Mask Parameters）：  
  https://www.adobe.com/devnet-apps/photoshop/fileformatashtml/

### 9.2 开源代码固定引用

- **procraft**（蒙版子图层模型、`add_mask`、不变量、`mask_grey`、`apply_mask`、GPU `mask_view/clip_mask_view`、PSD 导出 `PsdKind::Read{masked}`）：  
  - `document.rs`：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/engine/src/document.rs`
  - `psd.rs`：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/engine/src/psd.rs`
  - `layers.rs`：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/core/src/layers.rs`
  - `clipboard.rs`：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/core/src/clipboard.rs`
  - `project.rs`（`psd_layers` / `grey`）：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/core/src/project.rs`
  - `native.rs`（原生格式 1 通道蒙版 tile + `hidden`）：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/engine/src/native.rs`
  - GPU `canvas.rs`（`apply_mask` 与 `mask_view`/`clip_mask_view`/`stroke_on_mask`）：`https://github.com/artcraft-android/procraft/blob/0c29d4d142b281221aaec20f8074cbd7941c7800/crates/gpu/src/canvas.rs`
- **psd-tools**（浓度公式 `share*shape + (1-share)`、`user_mask_from_render` 与矢量蒙版去重、蒙版 reach）：  
  - `composite/composite.py`（`_user_mask_coverage` 约 2555～2583 行）：`https://github.com/psd-tools/psd-tools/blob/ecf1721a05a1dda858281088398eb4c8fed8a2cd/src/psd_tools/composite/composite.py`
  - `composite/masks.py`：`https://github.com/psd-tools/psd-tools/blob/ecf1721a05a1dda858281088398eb4c8fed8a2cd/src/psd_tools/composite/masks.py`
- **rust-motion（本仓库 PSD 读写底层）**：`LayerMask` flags 与字段、`MaskSpec`/`PsdBuilder` 自动写 `-2` 通道、`Layer::user_mask()`（优先 `-3` 回退 `-2`）与 `default_value` 来源。本地源码位于 `/tmp/psd-ref/rust-motion/crates/psd/src/{layer.rs,builder.rs,pixels.rs}`。

---

## 10. 实施定案与代码记录（2026-12-28 落地版）

### 10.1 最终定案（与早期方案推演的差异）

经过讨论，用户拍板采用更贴近官方「应用图像 / 复制通道」思想、且不额外造复杂通道界面的路线：

1. **顶部「调整」列表末尾新增「通道调节」**（排在「RAW显影」之后，不改原有 23 项顺序）：
   - 功能为**直接分别调整红、绿、蓝三个颜色通道的黑场 / 白场**（对应 Photoshop「色阶」对话框里切换到单通道 R/G/B 调整输入色阶的官方逻辑）。
   - 界面为 3 行紧凑控件，每行实时显示该通道当前 `黑场-白场` 数值与左右两个滑块（左=黑场 0～254，右=白场 1～255），另附「重置三通道」按钮；底部走现有「调整：通道调节」控件条，提供 `✔ 应用 / ✕ 取消`。
   - 复用 `apply_pixel_map` 与现有调整预览/签名检测管线；每个通道公式 `clamp((v - black) / (white - black), 0, 1) * 255`（`white` 强制至少比 `black` 大 1，防止除零）。
   - 因为已接入 `adjust_item` 与 `adjust_param_sig`，**拖动滑块画布实时预览，未点「应用」时点右上角撤回只取消本次通道调整、不碰历史像素**（与 8.24 规则完全一致）。
2. **不做独立的「通道面板」或硬编码「通道抠图向导」**。要用一张图的明暗/通道抠蒙版时，按官方等价工作流操作：
   - 复制一份图层（普通图层，可直接看见画面）→ 用项目现成的「调整 → 黑白 / 色阶」或新加的「通道调节」把主体和背景反差拉大 → 在目标原图层的「从图层做蒙版」里选这个调整好的图层写入蒙版 → 手动删除临时图层。
3. **图层蒙版挂在宿主 `Layer` 上，不插入第二个图层行**：
   - 图层面板仍是 `Vec<Layer>`，索引、`group_path`、多选与排序逻辑零扰动。
   - 有蒙版的图层行在原图层缩略图右侧紧邻多一颗黑白蒙版缩略图（无蒙版的图层行布局与原坐标完全不变；有蒙版行从宽度富余中安排缩略图，名称区自动避让、不挤右边按钮），两缩略图之间画链条圆环（断链画斜线），停用的蒙版缩略图上画红叉，正在编辑的目标缩略图外框加粗发白。
4. **官方文档的密度（Density）精确公式**：本次修正 `apply_mask_params` 为「先三次 box 羽化、后混浓度」，浓度采用 8-bit 精确整数公式 `(d * m + (255 - d) * 255 + 127) / 255`（即 psd-tools `share*m + (1-share)` 的整数四舍五入；例如 `d=128/255` 时 `m=0` 精确结果为 `127`，白色 `m=255` 保持 `255`，不再把白蒙版压暗）。

### 10.2 手机端具体操作步骤（对齐已落地代码）

#### A. 添加图层蒙版
1. 选中图层 → 打开底部「图层属性」（图层信息控件条，可上下加高）。
2. 在原属性按钮组**下方新增的「蒙版」行**点「添加图层蒙版」，弹出的限宽窗口提供：
   - `显示全部（白）`、`隐藏全部（黑）`、`显示选区`、`隐藏选区`、`从图层透明度`、`取消`。
   - 无选区时点「显示选区/隐藏选区」只给文字提示，不创建错误蒙版。
   - 调整图层（`adjust` 非空）本身已有调整蒙版权重，菜单不重复提供图层蒙版以免双重叠加。

#### B. 涂画与编辑蒙版（手势习惯不变）
- **点图层行右侧的蒙版缩略图**：进入蒙版编辑态（`active_mask_layer = Some(li)`）。如果当前工具不是画笔/橡皮，会自动切到普通「画笔」子工具，保证单指落下就是涂蒙版；双指捏合缩放与两指拖动画布的手势完全不变。
- **底部蒙版工具条（两行紧凑布局）**：
  - 第一行：`蒙版` 标签、`黑`（0，隐藏）、`白`（255，显示）、`灰`（128，半透）三颗互斥高亮按钮、`反相`、`查看 / 灰度 / 红叠` 三态循环按钮、`返回图层`。
  - 第二行：`笔刷` 大小滑块（2～120），实时调画笔半径。
- **直接单指在画布涂画**：
  - 写蒙版灰度时向目标灰度插值（`paint_dabs` 先一次性扩包围盒再用 `Arc::make_mut` 局部写像素，不扩散平方黑团，也不改 `baked/packed/strokes` 原像素）。
  - 画笔不透明度（颜色 alpha）与流量 `flow` 参与覆盖率；有选区时笔迹严格受选区灰度裁剪（复用落笔时的 `sel_snap` 快照）。
  - 如果切到「橡皮擦」子工具，在蒙版编辑里等同白笔（涂白恢复显示）。
  - 画布未确认笔迹有黑色/白色圆形实时预览；松手即写进蒙版并记一次撤销（右上角撤回撤销上一笔，不动原图层像素）。
  - 选中蒙版缩略图时底部优先显示蒙版工具条；进入变换/调整/滤镜等工作模式条时按原优先级让位，结束后回到蒙版编辑（变换会切回图层像素目标；蒙版若 `linked` 会随图层变换位移同步平移）。

#### C. 查看模式（蒙版工具条或属性面板的「查看」按钮循环）
- **0 正常效果（默认）**：看所有图层正常叠加的合成画面（**不是只显示蒙版**），涂黑处图层变透明。
- **1 看灰度蒙版（纯灰度）**：用有效蒙版权重铺满画布（不透明灰度覆盖层，其他图层画面与蚂蚁线被盖住），蒙版停用时显示未加权的原始灰度方便检查形状。
- **2 红叠加（红叠）**：保留底下合成画面，在被遮住的位置叠半透明红色（复用快速蒙版风格的红色叠加视觉习惯）。以上叠加只上屏，不进导出，不写历史像素。

#### D. 图层属性「蒙版」行的管理按钮（全部追加在原功能组末尾）
- 无蒙版：`添加图层蒙版`、`从图层做蒙版`（非调整层显示）。
- 有蒙版：`✎ 编辑蒙版`、`停用/启用`、`已链接/断链`、`反相`、`浓度/羽化`（展开后出两个滑块，浓度 0～100%、羽化 0～60px，支持合并撤销）、查看三态循环、`从图层做蒙版`、`载入选区`（把有效蒙版灰度写回选区蚂蚁线）、`应用蒙版`（**两段确认**，第二次点「确认应用」才把遮挡写进像素并移除蒙版，原 packed 紧凑层在局部 bbox 内乘 alpha 不扩张整幅）、`删除蒙版`（不应用，完整恢复原像素）。
- 移动/对齐：图层 `linked` 且移动图层像素时（`translate_layer_pixels` 内）蒙版矩形同步平移；断链时只动图层像素；点图层行名称/原缩略图切回像素目标。

#### E. 「从图层写入蒙版」弹窗（用户确认的简化路线）
1. 在目标图层 B 的属性「蒙版」行点「从图层做蒙版」。
2. 弹窗限宽且垂直可滚动，内容：
   - 来源图层下拉框（默认选 B 下方一层，或 B 上方/自身）；
   - 取法 5 个可选按钮：`明暗灰度`（0.299R+0.587G+0.114B）/ `红通道` / `绿通道` / `蓝通道` / `透明轮廓`（alpha）；
   - 勾选框：`反相`、以及目标已有蒙版时的 `与原有蒙版相乘叠加`（不勾则替换原蒙版，勾选则两张灰度按像素相乘合并到新平面）；
   - `✔ 写入蒙版`（执行一次轻量属性撤销记录）/ `✕ 取消`，Android 返回键也可关闭弹窗。
3. 透明源像素（alpha=0）和来源矩形外灰度记为 0（`default_color=0`），生成的蒙版自动紧凑到有效矩形。来源图层本身的像素不做任何修改，用完可手动删除临时复制层。
4. 典型抠图流程（如白底商品/文字）：选中图片层复制一层 → 在复制层上用现成「黑白」「色阶」或顶部新加的「调整 → 通道调节」拉大反差 → 选中目标原图层 B 的「从图层做蒙版」选复制层、取「红/绿/蓝/明暗」通道并视情况勾「反相」→ 写入 → 删除复制层 → 点蒙版缩略图用黑白小笔精修边缘。

### 10.3 PSD / PSDX 导入导出行为变化（重点回应用户疑问）

- **加功能之前导入带蒙版 PSD**：蒙版遮挡效果会显示（因为旧 `apply_layer_masks` 把用户蒙版乘进了图层 alpha），但蒙版对象消失，图层面板无蒙版缩略图，无法单独反相/停用/涂改；非满画布紧包围盒图层还存在旧代码蒙版线性索引错位隐患。
- **现在导入带蒙版 PSD**：
  - 非调整层的用户蒙版（`-2`，或存在 `-3` 真实用户蒙版时优先 `-3`，与 `layer.user_mask()` 一致）由 `extract_user_mask` **独立提取成 `LayerMaskData` 挂到图层上**，`layer_mask()` 的 `default_color`（含 `-3` real background）、`FLAG_DISABLED`（转为 `enabled=false` 而不是丢弃）、`FLAG_RELATIVE`（换算成画布绝对坐标）、`FLAG_INVERT`（一次性折算进像素）、`user_density/user_feather` 全部保留。`user_mask_from_render`（flag bit3）优先用提取出的灰度平面表达矢量轮廓，跳过对 `vmsk` 的二次相乘，防双重遮罩。
  - **图层原始 RGBA alpha 不再乘用户蒙版**，所以导入后可以立刻点蒙版缩略图继续涂黑白、反相、调浓度/羽化、停用或删除恢复隐藏区域。
  - 矢量蒙版 `vmsk/vsms` 一期仍烘进图层 alpha，但已修复为按图层局部 bbox `(px_w, px_h, left, top)` 从全画布矢量蒙版精确取样（旧代码直接线性索引导致非原点图层错位的问题一并修掉）。
  - 调整层保持原有 `AdjustmentLayerData.mask` 权重管线不变，避免与调整层自带蒙版叠加两次。
- **导出 PSD**：
  - `PsdExportLayer` 与 `PsdExportTightLayer` 都新增 `user_mask` 字段；`layers_to_psd` 与 `layers_to_psd_tight` 通过 `LayerMaskData::to_psd_mask_spec()` 写出标准 `-2` 通道与 `LayerMask` 记录（`disabled` 标志保留）。浓度与羽化在导出时折叠进蒙版像素（羽化按外扩矩形计算避免边缘截断），保证 Photoshop 打开时画面一致；图层 RGBA 保持未乘用户蒙版的原始像素，合成预览图（合并图资源）走已乘蒙版的正式合成管线。
  - 含调整层的非紧凑 PSD 导出路径同样传递 `ExportLayer.user_mask`。
- **PSDX（导出与内部「完成→保存」共用）**：
  - `PsdxLayerExtra` 新增 `#[serde(default)] layer_mask: Option<PsdxLayerMaskExtra>`，放在尾部 `LMET` 扩展块里。原始灰度字节经现有 `flate2` zlib(level 3) 压缩后用 `base64` 编码存字符串；读取时严格校验 `w*h`（上限 2 亿像素）和解压后精确字节长度（`take(n+1)` 防解压炸弹）。
  - 只要任一图层有蒙版就会写 `LMET`；所有图层都无蒙版且无其它扩展属性时依旧不写 `LMET`，与旧输出保持一致。旧版无该字段文件反序列化得到 `None`。
  - `psdx_tight_cow` 继续输出未乘蒙版的 `LAYR` 原始像素，蒙版从 `LMET` 回填到 `Layer.layer_mask`。复制图层靠 `Layer::clone` + `Arc<Vec<u8>>` COW 自动共享初始蒙版缓冲。
- **跨文档素材库**：本次素材库打包导出（`PsdxLayerExtra` 临时坐标归一化分支）未附带蒙版坐标重映射，保持原素材透明像素导出行为（避免蒙版坐标偏移），后续如需素材带蒙版再单独补坐标映射。

### 10.4 性能、GPU 与合并策略说明

- `rasterize_layer` 始终返回**未乘用户蒙版的原始像素**，因此 `raster_cache` 缓存的原图在涂蒙版时无需失效重算；只有合成阶段生成乘过蒙版的临时缓冲，改动蒙版只触发 `mark_composite_dirty()`。
- 非 lazy 全量合成：对启用了蒙版的层克隆原缓冲乘有效蒙版，再渲染 FX（启用蒙版时跳过旧 `styled_cache` 键，防止 FX 缓存未含蒙版变化造成脏画面）；lazy 行带合成与另一处行带预览闭包都对每行 `band` 调 `multiply_band_alpha`（无羽化无浓度时零额外全画布分配）。FX 输入像素先乘蒙版再算投影/发光，且剪贴组 `base_alpha` 自动来自乘过蒙版的缓冲（被遮基底不会漏出剪贴内容）。
- **实验性 GPU 合成**：因 GPU 纯 `packed` 层纹理缓存键只认像素 Arc 指针、且尚无蒙版 uniform 体系，含启用中图层蒙版的文档在 `pstouch_gpu::structural_supported` 中主动回退到 CPU 精确合成（默认关闭的实验开关行为安全一致）；后续做 GPU 蒙版纹理采样时再打开。
- **合并/拼合**：向下合并、合并可见、拼合图像、多选/组合并的像素来源统一改为 `rasterize_layer_ext_masked`，先把各自蒙版权重乘进临时像素再拼合，避免合并后被隐藏像素重新冒出。
- **撤销**：`Layer.layer_mask` 内部像素为 `Arc` COW，全量快照 `DocSnapshot` 额外记录 `active_mask_layer` 与 `mask_view`（并在恢复时校验目标层是否仍有蒙版、置脏蒙版叠加与缩略图）；属性类蒙版操作（启停、链接、反相、浓度羽化滑块、写入/删除蒙版）把 `layer_mask` 加进了 `LayerProps` 走 `push_props_undo` 轻量合并撤销，不会为滑块拖动深拷贝原图层像素。

### 10.5 本次改动文件与验证

- `crates/psd-composite/src/masks.rs`：
  - 修正 `apply_mask_params` 为「先羽化（`from_vector_render` 跳过羽化）、后整数密度公式」；
  - 新增 `LayerMaskData`、`MaskSourceChannel`、`mask_from_rgba_channel`，含纯灰度/纯色空平面构造、取样、`paint_dabs` 局部扩框 COW 插值、平移、反相、`effective_canvas`、`multiply_band_alpha`、`to_psd_mask_spec`；
  - 更新密度单测并新增 COW/涂画/平移/反相/disabled/导出 MaskSpec 单测与红通道提取单测。
- `crates/io/src/psd.rs`：
  - `Imported` 新增 `layer_masks` 平行数组，`DecodedJob` 带回 `user_mask`；新增 `extract_user_mask` 与 `bake_vector_mask_local`；
  - `PsdExportLayer` / `PsdExportTightLayer` 新增 `user_mask` 并在两个写出函数中赋 `spec.mask`。
- `apps/tracedraw/src/pstouch_io.rs`：
  - `ImportedLayer.layer_mask`、`ExportLayer.user_mask` 字段与传递；`PsdxLayerExtra.layer_mask` 与 `PsdxLayerMaskExtra`（zlib+base64 编解码及长度上限校验）接入 `LMET`。
- `apps/tracedraw/src/pstouch.rs`：
  - `Layer`/`LayerProps`/`DocSnapshot` 接入蒙版字段与快照恢复；
  - lazy/全量/override 合成路径乘蒙版、合并函数使用 `rasterize_layer_ext_masked`、链接平移与变换应用联动；
  - 双缩略图绘制/点选、底部 `mask_tool_bar`、属性末尾蒙版控制组与浓度羽化滑块、两个限宽弹窗、纯灰度/红叠加画布叠加纹理、撤销与属性轻撤销；
  - 顶部「调整」末尾新增「通道调节」（菜单、默认值、`adjust_param_sig`、`apply_current_adjust` 与底栏控件）；
  - 新增 `layer_mask_feature_tests` 模块 4 个端到端测试：
    1. `layer_mask_psd_import_extracts_editable_mask_keeps_raw_alpha_and_roundtrips`（非原点 2×2 图层带 4×4 蒙版提取、原像素 alpha 未变、合成遮挡正确、黑笔涂改与撤销恢复、PSD `-2` 往返与 PSDX 往返）；
    2. `layer_mask_disabled_in_psd_is_kept_disabled_not_dropped`（PSD 停用蒙版保留对象且不遮挡）；
    3. `mask_write_from_layer_then_apply_and_undo_works`（从另一层透明轮廓写蒙版、剪出下方绿底、应用蒙版写像素与撤销恢复蒙版）；
    4. `channel_adjust_levels_three_channels_apply_and_pending_cancel`（通道调节待应用撤回不改像素，应用后 R/G/B 黑白场分别精确映射）。
- `apps/tracedraw/src/pstouch_gpu.rs`：`structural_supported` 遇到启用中的图层蒙版回退 CPU。

> 按项目约定：本次未执行「打包」，未执行 `git commit/push`。  
> **测试记录**：
> - `psd-composite --lib`：**35/35 通过**（含修正后的密度公式与新蒙版平面数学单测）；
> - `tracedraw-io --lib`：**199/199 通过**（PSD 解析与导出无回归）；
> - `tracedraw --lib` 全量串行（`--test-threads=1`）：共 2526 项，**2480 通过、43 忽略、3 失败**；3 个失败均为本次改动前就存在且与蒙版无关的基线项：
>   - `ui::welcome::tests::the_newest_release_is_this_version`（欢迎页 RELEASES 仍为 0.41.0，未更新到 0.53.0）；
>   - `raster::tests::the_web_build_never_asks_std_for_the_time`（此前已存在的未跟踪 `pstouch_gpu.rs` 在 438 等行使用 `std::time::Instant::now()`，本次只改了该文件 `structural_supported` 一行）；
>   - `android_package::tests::the_manifest_and_the_build_agree`（AndroidManifest 中 `<uses-permission>` 数量为 2，旧测试写死期望 1）。
>   所有 `pstouch` 图层/蒙版/撤销/变换/底栏/PSD 往返测试全部通过。最后加「蒙版态点彩色调整自动切回像素」守卫后又定向复跑了 `layer_mask_feature_tests`、`pending_undo_cancel_tests`、`browse_as_real_tool_tests`、面板宽度测试共 **11/11 通过**。
