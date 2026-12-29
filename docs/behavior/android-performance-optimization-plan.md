# Android 端卡顿优化方案与分批实施流程（防错乱与系统兼容专项）

> 适用仓库：`PS_Touch_Android_Test`（基于 tracedraw 的 PS Touch 复刻）  
> 主界面与图层逻辑：`apps/tracedraw/src/pstouch.rs`  
> 导入桥接：`apps/tracedraw/src/pstouch_io.rs`  
> 纯 Rust 合成与效果：`crates/psd-composite/src/{masks.rs, effects.rs, lib.rs, adjustments.rs}`  
> Android 入口与渲染配置：`apps/tracedraw/src/{android.rs, gpu.rs}`、`packaging/android/`  
> 文档性质：规划与实施约束说明（下方已追加首批实施记录）。

---

## 1. 文档目标与硬性约束

### 1.1 目标
解决当前 PSD 文档在手机上“打开后仍偶有卡顿、拖参数掉帧、特效层/文字编辑/画完一笔触发较重”的问题。优化必须**分批实施、分批出包、分批真机验收**，每批独立可回退，绝不一次性混做高风险改动。

### 1.2 原有铁律（继续无条件遵守）
1. **不改手机原按钮位置与触摸/手势习惯**：性能优化不改变底栏按钮顺序、原有面板入口与画布双指手势逻辑。
2. **以通用 PSD 规范为准**：不为临时缓存或 GPU 渲染便利牺牲 PSD 导入/导出的格式正确性；导出仍走独立的全分辨率像素合成。

### 1.3 本次新增三条“防错乱与 Android 兼容”红线
- **红线 A：正确性优先于帧率**。任何优化后的 CPU 合成结果必须与优化前参考实现对齐（无剪贴/复杂组普通路径要求位级一致，模糊等数值算法设定明确容差，见第 6 节）。GPU 路径对任一混合模式自检不达标时，**自动回退 CPU 路径**，宁可慢一点也不能显示错颜色、错透明度或漏图层。
- **红线 B：撤销与缓存状态绝不能错位**。轻量属性撤销（`LayerProps`）和完整像素撤销（`DocSnapshot`）混用时，必须保证“后退、前进、放弃更改回保存点”都按顺序回到精确状态；缓存必须有明确的归属与失效条件，禁止张冠李戴或把脏像素当新结果复用。
- **红线 C：只走 Android 真机验证过可行的路径，不硬闯系统限制**。最低系统 **Android 7.0（API 24）**，`minSdkVersion=24`、`targetSdkVersion=36`、ABI `arm64-v8a`，强制 OpenGL ES 3.0。遇到 GPU 纹理尺寸上限不足、显存预算超限或驱动能力不够，直接降级到 CPU 优化路径，**不闪退、不黑屏、不花屏**。

---

## 2. 已核实的 Android 与引擎环境事实（所有方案必须在此边界内落地）

| 项目 | 本地源码/配置中的真实事实 | 对优化的直接约束 |
|---|---|---|
| 最低安卓版本 | `packaging/android/AndroidManifest.xml`: `minSdkVersion="24"`，`targetSdkVersion="36"`，`glEsVersion="0x00030000"` required=true | 不使用 API 26/29/30 独占 API（如必须使用需 `Build.VERSION.SDK_INT` 分支并有回退）；所有着色器基于 OpenGL ES 3.0 / wgpu 向下兼容特性集 |
| 渲染后端 | `android.rs`: `renderer: eframe::Renderer::Wgpu`；`wgpu_options()` 把 `backends` 设为 `crate::gpu::ANDROID_BACKENDS`（仅 OpenGL ES） | **严禁在现有窗口上切 Vulkan**。源码注释记录：Vulkan 窗口表面先占用 Android NativeWindow 后，GLES 再 `eglCreateWindowSurface` 报 `already connected` 并闪退 |
| Rust 与编译环境 | Rust 1.99.1，NDK r27d，链接器 `aarch64-linux-android24-clang` | 支持 `std::thread::scope`（Rust 1.63 稳定，底层 pthread 兼容 API 24）；不引入未经交叉编译验证的新原生依赖 |
| egui / eframe | `egui` 0.36.2；`vendor/eframe`（本地 patch），`egui-wgpu` 0.36.2 | 自定义 GPU 绘制接口按本地 `egui-wgpu-0.36.2/src/renderer.rs` 核对（见 5.3），不能照抄新版网络示例的接口名 |
| 现有 CPU 缓冲 | `Layer.baked` 为整画布 `cw×ch×4` RGBA（非预乘 straight alpha）；`doc_tex` 由 `ColorImage::from_rgba_unmultiplied` 创建 | GPU 离屏纹理必须用 `Rgba8Unorm`（不能用 `Rgba8UnormSrgb` 自动做 gamma 转换），着色器按 straight-alpha over 公式计算，避免颜色偏亮/偏灰 |
| 线程依赖 | `Cargo.lock` 当前**无 `rayon`** | 第一批并行化不新增外部 crate，使用标准库 `std::thread::scope` 按行切分，零第三方线程池驻留开销 |
| 软键盘桥接 | Java `TraceDrawActivity.getImeBottomInset()` 读 `WindowInsets.Type.ime()`；`screen_margins::raise_bottom_for_ime` | 沉浸式 `setDecorFitsSystemWindows(false)` 下键盘遮挡修复依赖它，不能因节流导致键盘收起后底栏停在半空 |

---

## 3. 当前卡顿量化基准与根因清单

### 3.1 实测基准（`psd-composite`，`--release` opt-level=3 + thin LTO）
测试环境：沙箱 AMD EPYC（5 vCPU）单线程测试。真机绝对毫秒数会不同，但倍数与开销来源一致。

| 测试项 | 1080×2400（2.6MP，单张 RGBA 10.4MB） | 3000×4000（12MP，单张 RGBA 48MB） |
|---|---:|---:|
| 当前 `composite_stack` 合成 20 层 | **1724 ms** | **8389 ms** |
| 去掉中间临时缓冲直接顺序 `blend_onto` | 835 ms（快 2.06 倍） | 3860 ms |
| 20 层大部分透明（稀疏内容）走当前合成 | 315 ms | 873 ms |
| 单层投影 FX `render_effects_to_canvas` | 359 ms | 1630 ms |
| 单次 `gaussian_blur(sigma=18, radius=24)` | 354 ms | 1797 ms |

此外每帧合成完还要通过 `tex.set` 上传整幅 `10.4–48 MB` 纹理，并做选区纹理重建（若有选区）。

### 3.2 残余卡顿与潜在错乱根因（按优先级）

| 编号 | 位置 | 现象与根因 | 类型 |
|---|---|---|---|
| **C0（防错乱）** | `pstouch.rs` `undo_stack[ptr]`（“不保存”退出分支，约 14447 行） | `UndoEntry.before` 已改为 `UndoState`（可能是仅含部分属性的 `Props`）。`不保存` 直接执行 `apply_undo_state(undo_stack[ptr].before)` 后 `truncate(ptr)`，假设该 `before` 是完整文档快照。若保存点之后既改过像素又改过属性，中间像素修改不会被回滚，且撤销历史被清空导致无法再撤销 | 上一轮轻量撤销引入的非 LIFO 跳点隐患 |
| **C1** | `pstouch.rs` `rebuild_doc`（约 3150–3180 行）与 `composite_stack_from_bufs`（3051 行） | `rebuild_doc` 已把 FX 渲染进 `styled_arc` 存入 `styled_cache`，随后传给 `composite_stack_from_bufs`，后者检查到 `!l.fx.is_empty()` **又渲染一遍 FX**。缓存结果没被用，还多做一次；不可见层 FX 也在里面被重算 | 上一轮缓存未闭环 + 双算 |
| **C2** | `crates/psd-composite/src/masks.rs` `composite_range` | 每个可见非剪贴层（哪怕无剪贴）都创建 `ClipGroup`：分配 `w*h*4` 的 `buf` 和 `w*h` 的 `base_alpha`，先 Normal 混入 `buf`，再 `flush_group` 混回 `acc`——每层 2 次全画布遍历 + 5 字节/像素额外分配 | 原算法结构冗余（实测占总耗时约一半） |
| **C3** | `effects.rs` `gaussian_blur` / `box_pass` / `render_effects_to_canvas` | `box_pass` 注释写 O(1) 滑动模糊，实际是 `for dx in -r..=r` 逐像素重算，3 遍盒模糊产生 6 次全画布 `f32` 分配与扫描；`render_effects_to_canvas` 在整张画布尺寸（外扩 margin）上做模糊与逐像素搬移，而不是按图层有效像素 bbox | 算法复杂度与作用域过大 |
| **C4** | `pstouch.rs` `mark_composite_dirty`（1875 行）、`rebuild_doc` 末尾、`rebuild_sel_tex` | `mark_composite_dirty` 和 `rebuild_doc` 都设了 `sel_tex_dirty=true`。只要有选区，切显隐/拖透明度就全画布重算选区叠加并调用 `ctx.load_texture("sel_overlay", ...)` **新建纹理**（而非 `tex.set`），选区本身根本没变 | 上一轮优化误加的连带标脏 |
| **C5** | `pstouch.rs` `mark_dirty` 调用点：`文本` 打开（约 12902 行）、`rebuild_text_preview` 退出分支、`finish_stroke`（约 3691 行）、`retext_layer` | 进入/退出文字编辑只是切换 `composite_range` 的 `skip` 临时隐藏当前层，却调用 `mark_dirty()` 清空**所有图层** `raster_cache` 并重算全部缩略图；每画完一笔也只改了当前层却清全层缓存。而 `rasterize_layer` 重放 `strokes` 时每笔分配全画布 `cov` 并全图扫描 | 缓存失效粒度过粗 + 笔迹重放模型线性膨胀 |
| **C6** | `pstouch.rs` `layer_info_bar` / `adjust_layer_window` / `layer_fx_window` 滑块 | 按住滑块每帧 `mark_composite_dirty` → 主线程全分辨率 CPU 合成 + 10–48MB 纹理上传 | 缺少拖动中的降分辨率预览机制 |
| **C7** | `draw_checkerboard`（16671 行）、`raw_input_hook`（14662 行） | 每帧手画几百个棋盘格矩形；每帧（含画布滑动帧）做一次 JNI 查询键盘高度 | 每帧固定小开销 |

---

## 4. 总体实施流程与批次边界

```
第 0 步（前置，所有批次共用）
  └─ 加真机分阶段耗时埋点（默认静默/写日志窗，不改原界面布局）+ 备份本次涉及源文件
       ↓
第一批：CPU 合成、缓存与撤销正确性修复（不改架构、不换渲染后端）
  ├─ T1.0 修复“不保存”跨 Props/Full 跳点回滚隐患（防错乱最高优先级）
  ├─ T1.1 打通 FX 缓存、消除双算、跳过不可见层 FX
  ├─ T1.2 无剪贴普通图层直接 blend_onto（去掉 ClipGroup 套娃）
  ├─ T1.3 选区纹理不随显隐误重建 + 复用 tex.set
  ├─ T1.4 按图层标脏；进出文字编辑只切 skip 合成（不碰像素缓存）；笔画 bbox 与增量固化
  ├─ T1.5 有效像素 bbox 参与混合/效果 + box_pass 真 O(1) 滑动模糊（scratch 复用）
  └─ T1.6 标准库 std::thread::scope 行带并行（零新依赖，逐像素独立保证结果不变）
       ↓ 本批全量回归测试 + arm64 交叉编译出包 + 真机验收通过
第二批：交互预览与每帧固定开销
  ├─ T2.1 滑块拖动半分辨率/视口预览，松手防抖全分辨率重建（导出/保存绝不读预览缓冲）
  ├─ T2.2 调整层计算跳过纯透明像素 / 增加受控缓存（配像素对照）
  ├─ T2.3 棋盘格改为平铺纹理（1 次 draw，视觉格子大小不变）
  └─ T2.4 键盘 JNI 查询按聚焦状态/100ms 节流，键盘收起立即归零
       ↓ 本批全量回归测试 + 出包 + 真机对比帧率
第三批：wgpu(GLES) 离屏 GPU 合成（先原型可行性自检，再接入主路径）
  ├─ T3.0 最小可行性原型 + limits 探测 + 已知色卡 CPU/GPU 像素自检
  ├─ T3.1 按 bbox 建 GPU 图层纹理与脏子区域增量上传 + 显存预算/LRU
  ├─ T3.2 Ping-pong 离屏多 pass 精确混合（逐层 draw，不依赖多纹理大绑定）
  ├─ T3.3 调整层/隔离组/不支持模式的分段烘焙与自动 CPU 回退
  └─ T3.4 默认 Auto 可一键/自动退回 CPU；导出/保存始终走独立 CPU 全分辨率路径
```

**每批之间的硬流程（禁止跳步）：**
1. **动手前备份**：当前工作区有大量未提交改动，未经用户授权**绝不执行 `git commit/push/reset --hard/checkout --`**。每批开始修改前，把本批将触及的文件 `cp -p` 到 `/workspace/.backup-perf-b<批次>-<时间戳>/`（只复制本批涉及文件并记录原路径），同时记录当前产物哈希。
2. **小步修改 + 先写对照测试**：每个 `T` 子项先写“旧逻辑 vs 新逻辑”对照测试再改实现；单个子项测试不过，绝不叠加上一个子项的改动。
3. **本地验证 → 交叉编译 → 签名校验 → ZIP**：
   - `cargo test -p psd-composite --lib`
   - `cargo test -p tracedraw-io --lib`
   - `cargo test -p tracedraw --lib`（与已知的基线失败清单核对，不能新增失败；并行偶发项单独复跑确认）
   - 使用 `aarch64-linux-android24-clang` 交叉编译 `cdylib` → `ANDROID_HOME=/opt/android-sdk ANDROID_NDK_HOME=... ./scripts/android/build.sh`
   - `apksigner verify` + `zip -0` + `unzip -t`（保持调试签名不变，用户可直接覆盖安装不丢文档）
4. **真机验收清单全过才进入下一批**（见第 6.3 节）；若真机出现画面差异、闪屏、撤销后内容不对或帧率倒退，立即停止后续批次，用备份恢复原批文件重出包。

---

## 5. 各批次详细实施方案、参考实现与 Android 可行性

### 5.1 第 0 步（前置）：真机分阶段耗时探针
- **做法**：在 `PSTouchApp` 增加私有结构 `PerfProbe { raster_ms, fx_ms, comp_ms, upload_ms, total_ms, rebuild_count: u64 }`，用 `std::time::Instant` 在 `rebuild_doc` 内部各阶段打点。默认不画到屏幕上；在现有“日志”窗口（若已有日志展示入口，不改原按钮位置）可查看最近一次的分解耗时，同时 `log::info!` 输出。
- **目的**：真机上区分“慢在 CPU 合成”还是“慢在纹理上传/GPU 驱动提交”。不再只凭桌面测试外推。
- **防错乱**：探针只读时间，不改任何状态；关闭探针功能只是少一次 `Instant::now()`，无行为差异。

### 5.2 第一批：CPU 合成、缓存与撤销正确性修复

#### T1.0（最高优先级，防错乱）修复“不保存”跳点回滚
- **参考依据**：标准文本/图像编辑器撤销栈模型（包括原 PS Touch `CABUndoManager` 与本项目原 `DocSnapshot` 假设）中，“跳回保存点”必须等价于**连续执行 N 次撤销直到指针回到 `save_state_ptr`**，而不是只应用目标下标的 `before`。
- **具体改法**：在 `pstouch.rs` 不保存分支（约 14447 行）及今后任何跨历史点跳转的地方，统一改成一个公共函数 `fn jump_undo_to(&mut self, target_ptr: usize)`：
  ```text
  while self.undo_ptr > target_ptr:
      self.undo_ptr -= 1
      st = self.undo_stack[self.undo_ptr].before.clone()
      self.apply_undo_state(&st)   // Full 恢复快照；Props 恢复对应层属性
  ```
  这样从当前 `undo_ptr` 逐步回退到 `target_ptr`（LIFO 顺序），每一步的像素与属性都精确回到历史状态，然后再执行 `truncate(target_ptr)`。
- **防错乱测试**：构造 `保存(Full 基线) → 改像素 A(Full) → 改显隐/透明度 B(Props) → 改像素 C(Full)`，在 `save_state_ptr=1` 时触发“不保存”，断言文档像素与属性与保存时**完全一致**，`undo_stack` 与 `undo_ptr` 状态一致。

#### T1.1 打通 FX 缓存、消除双算、跳过不可见层 FX
- **参考实现**：[Photopea 1.1](https://blog.photopea.com/photopea-1-1.html)：图层样式只在“图层像素、样式参数或全局角度改变”时才重新渲染；未变化时复用样式结果。
- **具体改法**：
  1. 给 `composite_stack_from_bufs` 增加 `pre_styled: bool` 参数（或拆成 `composite_with_styled(&[Arc<Vec<u8>>], ...)`）。
  2. `rebuild_doc` 已经用 `styled_cache` 生成了最终带效果的 `styled_arc`（仅对 `l.visible && l.fx_enabled && !l.fx.is_empty() && !l.adjust.is_some()` 渲染，隐藏层直接用 `raw`），传给合成器时设 `pre_styled = true`，`composite_stack_from_bufs` 内部不再调 `render_effects_to_canvas`。
  3. 其他调用 `composite_stack_from_bufs` 的预览入口（如 `composite_layers_with`）传 `pre_styled = false`，保持原有“临时图层预览效果”语义。
- **防错乱测试**：
  - 构造 3 层：第 1 层普通像素、第 2 层带投影+描边、第 3 层带效果但 `visible=false`；分别跑 `pre_styled=true`（走缓存）与独立单次 `render_effects_to_canvas` 参考结果，断言合成输出像素完全一致（且不会出现二次叠加导致投影变深）。
  - 切换 `fx_enabled`、修改 FX 参数后再改 `alpha/visible`，验证缓存失效与命中时机正确。

#### T1.2 无剪贴普通图层直接 `blend_onto`
- **参考实现**：Krita `KisProjection` 对无剪贴普通节点直接做节点间混合；只有存在剪贴组或隔离组时才分配 group projection 缓冲（见 [Krita 组渲染邮件说明](https://mail.kde.org/pipermail/kimageshop/2006-January/003728.html)）。
- **具体改法**（`crates/psd-composite/src/masks.rs` `composite_range`）：
  - 快速判定：当区段内不存在 `l.clipped == true` 的项时（绝大多数普通 PSD 层栈），循环里对每个可见非 skip 的普通层直接 `blend_onto(acc, l.rgba, l.alpha, l.mode)`，遇到调整层再走原调整层分支。此时不需要维护 `State`/`ClipGroup`，`base_alpha` 与临时 `buf` 完全不再分配。
  - 若区段内确实存在 `clipped` 层，保留原剪贴状态机，但把临时 `buf`/`base_alpha` 改为**函数栈外预分配的 2 块复用 scratch Vec**（循环内 `.clear()+resize` 复用容量，不反复向系统申请/释放大块内存）；对 `!g.has_clipped` 的组收尾直接清掉中间过程避免二次混合（需保证剪贴语义不变，保守起见 `has_clipped` 分支先保持像素一致优先）。
- **Android 可行性**：纯 Rust 切片迭代，无任何系统依赖，API 24 原生支持。
- **防错乱测试**：
  - 随机生成 5–30 层、随机 `alpha(0..1)`、随机混合模式（全部 26 种索引）、随机显隐、随机 `clipped` 序列（包括剪贴底座隐藏、剪贴跨边界、无底座剪贴降级普通层等边角情况）、非 PassThrough 组 `isolation` + `group_alpha`/`group_mode`。
  - 把优化前的 `composite_stack` 原样保留在 `#[cfg(test)]` 里作为参考实现，**新实现输出必须与旧实现逐字节相等**（不改任何 blend_pixel 公式的前提下这是可达成的）。

#### T1.3 选区纹理不随显隐误重建 + 句柄复用
- **具体改法**：
  1. 删除 `mark_composite_dirty()` 与 `rebuild_doc()` 里的 `self.sel_tex_dirty = true;`。
  2. 审计真正改变 `selection` 或 `sel_preview_mask` 的方法（选框、套索、魔棒、羽化、反选、选区变换预览、撤销恢复选区），确认它们仍显式设 `sel_tex_dirty = true`（不缺不漏）。
  3. `rebuild_sel_tex` 中把 `self.sel_tex = Some(ctx.load_texture("sel_overlay", ...))` 改为：若 `self.sel_tex` 已存在则 `tex.set(img, TextureOptions::NEAREST)`，否则才 `load_texture`（与 `doc_tex` 的复用方式一致）。
- **防错乱测试**：
  - 有选区时调用 `mark_composite_dirty()` + `rebuild_doc()`，断言 `sel_tex_dirty` 保持 `false` 且 `sel_tex.id()` 不变；
  - 修改 `selection` 触发选区标脏后 `rebuild_sel_tex`，断言 `sel_tex.id()` 不变但纹理内容更新，且叠加层像素与选区蒙版一致（不出现切了图层显隐后选区消失或选区残留）。

#### T1.4 按图层标脏；进出文字编辑只切 `skip`；笔迹增量固化
- **关键洞察（比单纯清缓存更彻底）**：`composite_range` 本来就有 `l.skip` 参数专门用于“文字编辑期间临时隐藏该层、用预览位图替代显示”。所以：
  - 进入文字编辑（`pstouch.rs` 约 12902 行）：只需设 `self.text_edit_layer = Some(li)` 和 **`self.mark_composite_dirty()`**，**删掉 `self.mark_dirty()`**！`raster_cache`、`styled_cache`、缩略图全都不用重算。
  - 退出/取消文字编辑（`rebuild_text_preview` 中 `!self.text_open` 分支）：`self.text_edit_layer.take()` 恢复该层参与合成，同样只调 **`mark_composite_dirty()`**。只要没点“应用”，原图层像素本来就没改过，全量重画纯属浪费。
  - 点“应用”或 `retext_layer` 真正替换了该层 `baked`/`text` 时，才调用新增的 `mark_layer_pixels_dirty(li)`：只清 `layers[li].raster_cache`、`layers[li].styled_cache`，只重算这一层缩略图。
- **笔迹增量固化（避免画 N 笔后重放 O(N) 次）**：
  - `finish_stroke` 普通笔迹分支：新画一笔不再 push 进 `strokes` 后靠全量重放，而是直接在 `baked` 对应**笔画 bbox**（所有点外扩 `max_radius*1.5 + 2` 像素并裁剪到画布内）上构建小尺寸 `cov` 蒙版并做覆盖率→颜色合成，只清当前层的 `raster_cache`/`styled_cache` 和当前层缩略图。
  - `rasterize_layer` 保留兼容旧 `strokes` 数据，但正常绘制流程 `strokes` 恒为空，`rebuild_doc` 直接 `baked.clone()` 或复用 `raster_cache`，做到 **O(1) 取层像素**。
  - **撤销一致性（重点防错乱）**：`finish_stroke` 必须在修改 `baked` 之前调用 `let before = self.capture();`（现有代码已这样做），`push_undo("画笔笔迹", before)` 记的是修改前的完整 `baked` 快照，因此撤销/重做与原来完全一致；`restore` 后调 `mark_dirty()` 重建 `raster_cache` 并恢复 `baked`（需要把 `strokes` 一并恢复一致，`capture` 包含 `layers.clone()` 已涵盖）。
- **Android 可行性**：纯 CPU 内存操作；小尺寸 `cov` 让单笔画分配从 48MB（12MP 全画布）降到几十～几百 KB，显著降低手机 GC/分配器抖动。
- **防错乱测试**：
  - 进出文字编辑（不修改文字）前后，各层 `raster_cache` 指针/Arc 强引用计数不变，`baked` 字节不变，仅合成图中该层 `skip` 切换；
  - 画 50 笔后（含跨画布边缘笔、喷雾笔、低不透明度叠加笔）与旧“`strokes` 全量重放”参考算法对比，图层 `baked` 像素误差在明确容差内（`Normal` 同算法逻辑应逐字节一致或 ≤1），随后连续 10 次 undo/redo 像素准确回到对应步骤。

#### T1.5 有效像素 bbox + 真 O(1) 滑动模糊 + scratch 复用
- **参考实现**：
  - [GEGL features](https://gegl.org//features.html)：按子区域（subregion）和感兴趣边界处理像素，不为无关空白区域做运算；GEGL 盒模糊本身使用滑动累加。
  - [ProCraft](https://github.com/artcraft-android/procraft)（本地 `/tmp/ref-procraft` 已读源码）：笔刷只计算印章覆盖到的瓦片，效果与规则按 tile 列表分发。
- **具体改法**：
  1. **bbox 来源与失效**：`Layer` 增加 `bbox: Option<(i32, i32, i32, i32)>`（半开区间 `[left, top, right, bottom)`，`None` 表示未知，回退保守全画布）。
     - PSD 导入：`place_rgba_on_canvas` 直接由 `(il.x, il.y, il.w, il.h)` 与画布求交得到精确 bbox（再剔除边缘全透明像素可得到更紧 bbox）。
     - 像素编辑/变换/裁剪/文字重排/合并后：重算该层非零 alpha 的 bbox（可增量更新或扫描一次）；
     - **拿不准时一律 `bbox = None`（按全画布处理）**，绝不用过期小 bbox 把投影或位移后的像素裁掉。
  2. **混合侧 bbox**：给 `CompositeLayer` 增加 `bbox` 信息（或新增 `composite_stack_bounded` 内部接口），只循环 `bbox` 覆盖的 `(x, y)` 行区间。对 `mode == NORMAL` 且 `src_a == 255` 的不透明块直接拷贝 RGBA 快速路径（需满足 `acc` alpha 公式：Normal 源 alpha=1 时结果 alpha 也是 255，已在上轮 `blend_pixel` 验证）。注意图层 blend mode 作用于 `acc` 背景上的部分（例如 Multiply 混到全透明背景时原公式仍按 straight over 计算），逐像素公式照旧，只是不扫描 bbox 外的透明像素。若 bbox 内像素也大量透明，可在 `blend_onto` 的 `sa <= 0.0` 直接 `continue` 上保持现状（零成本跳过）。
  3. **效果侧 bbox**：新增 `render_effects_bounded(base_rgba, canvas_w, canvas_h, content_rect, fx)` 或修改 `render_effects_to_canvas` 内部先取有效 bbox 再外扩 `margin`（投影距离+大小、外发光、描边 reach 已有 `margin` 计算逻辑，直接复用），只在局部小缓冲 `(bw+2m)*(bh+2m)` 上计算 `alpha` 与高斯模糊，最后把结果贴回全画布输出时只拷 `bbox+margin` 区域。
  4. **真 O(1) 盒模糊**：把 `box_pass` 的水平循环改为携带运行和 `sum`：进入新像素时加入右边界新元素、减去左边界外元素（窗口外按 0 处理），再除以 `span`；垂直方向用每列独立的 `col_sum`（一维数组长度 `w` 复用，而不是再建整图 `tmp`），把 3 次盒模糊压缩到 **2 块复用 `f32` 缓冲**（或直接 ping-pong 2 块复用缓冲）。
- **防错乱测试与容差**：
  - 随机小图（含边缘贴边、非零非规则 alpha）跑旧 `gaussian_blur`/`box_blur_3` 与新滑动版对比：因浮点加法结合顺序改变，允许微小舍入误差，规定 **alpha/通道平均绝对误差 ≤ 0.5/255、最大绝对误差 ≤ 1/255**；不满足则定位是边界窗口计算错误还是累加精度问题（累计和用 `f32` 在长行累减可能漂移时改用每行重新累加基准值或 `f64` 运行和，成本依然 O(1)）。
  - 小 bbox 图层 + 大投影的测试：bbox 外扩 margin 后的结果必须与“整张画布做 FX”结果在像素级一致（≤1/255），证明没有裁切阴影。
- **Android 可行性**：纯标量 Rust 内存访问（不依赖 `std::simd` 不稳定特性，也不依赖手机特定汇编），任何 arm64 CPU 都可运行；内存访问局限在小 bbox 后缓存命中率反而更高。

#### T1.6 `std::thread::scope` 行带并行（零新依赖）
- **参考实现**：GEGL 多线程分块处理（[GEGL](https://gegl.org//features.html) 与 [GIMP 发行说明](https://gimp.org.cn/release-notes/gimp-2.10.html)：按区域分块并行，避免线程作业处理超出所需像素）。Krita 早期合并器线程经验也表明：必须把互不重叠的行块分给 worker，避免跨线程写同一块区域产生竞态。
- **具体改法**：
  - 在 `blend_onto` 或 `composite_stack` 的顶层（而非每层嵌套 spawn！）采用行带并行：先把背景 `acc` 算好（背景色不透明），对图层按**纵向条带（row bands）**并行处理——每个线程拿到 `&mut [u8]` 的一段连续行切片，内部对该行区间按自下而上的顺序依次混合所有层。
  - **为什么“按行带切”能保证绝不串色且位级一致**：混合 `acc` 在垂直方向没有上下邻像素依赖（普通层、非 PassThrough 隔离组、常规调整层逐像素作用；图层模糊已在前面独立生成各层 `styled` 缓冲完成），所以第 0～199 行无论交给哪个线程算，每一层的 `acc` 行内容都独立且相同。
  - **线程数上限**：`workers = min(4, std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1))`。手机多为 big.LITTLE（如 4 大核+4 小核），开 8–16 个线程反而让大小核争抢共享内存带宽导致更慢；4 条行带是安全保守起点。用 `std::thread::scope` 在主线程栈内 spawn `workers - 1` 个临时线程跑完即回收（避免长期驻留线程池在 Android 后台时占用资源），仅当 `w*h >= 2_000_000`（2MP 以上）才启用，小图直接主线程顺序跑，省去 ~0.2ms 建线程开销。
- **防错乱测试**：多线程行带结果与单线程顺序结果 `assert_eq!`（位级完全相等）。如果真机实测内存带宽成为瓶颈导致 4 线程收益 <20%，保留开关将默认 worker 调回 2 或 1。

### 5.3 第二批：交互预览与每帧固定开销

#### T2.1 滑块拖动半分辨率/视口预览（GEGL / Krita 路线）
- **参考实现**：
  - [GEGL features](https://gegl.org//features.html)：mipmap preview rendering，缩放预览只计算 25%（1/2 边长）或 6.25%（1/4 边长）像素。
  - [GIMP 2.10 发行说明](https://gimp.org.cn/release-notes/gimp-2.10.html)：图像大于视口时优先渲染视口区域即时反馈，必要时跟随输入更新预览。
  - [Krita 性能设置文档](https://docs.krita.org/Performance_Settings)：`KisPrescaledProjection` / `KisImagePyramid` 以低分辨率投影服务显示缩放。
- **具体改法与流程**：
  1. 在 `PSTouchApp` 增加 `preview_comp: Option<PreviewComp>`（含低分辨率 `doc_tex_preview: Option<TextureHandle>`、宽高 `pw, ph`、最后请求时间 `last_change: Instant`、当前输入中的 `interacting: bool`）。
  2. 滑块 `changed` 时：置 `interacting = true` 并记录参数状态；不立即触发全分辨率 `rebuild_doc`。拖动期间每帧（或按时间片 ≤16ms 一次，对齐约 60fps 上限，设备算力慢时自然降到算得动的帧率）在**长边缩到 ≤1280 或半分辨率**的低分辨率图层缓冲上跑 `composite_stack`（图层原始 RGBA 从 `raster_cache` 按固定步长抽点降采样，alpha/颜色先按像素盒滤波平均，避免文字细线断掉），合成结果写入低分辨率预览纹理 `set` 更新，画布位置仍用原来的 `doc_rect`（自动由 GPU 双线性插值放大显示）。
  3. 手指松开（或滑块不再 `changed`）且超过 **120ms 防抖期**后，执行一次全分辨率 `rebuild_doc` 替换主 `doc_tex`，回到清晰原图；松手瞬间若距离上次低清帧很近也可立即全分辨率一次。
- **防错乱硬隔离（最重要）**：
  - **预览缓冲只用于画布临时绘制**。`doc_buf` 正式字段在拖动期间保持不变或始终由正式 `rebuild_doc` 维护，绝不让导出 PNG/JPEG/PSD、保存工程、合并图层、生成最终缩略图读取 `preview_comp`。
  - 若保存/导出在预览期间被触发（用户手快），先强制 `finish_interactive_preview_now()` 同步完成一次全分辨率重建再继续，保证所见即所得。
  - 切换当前图层、关闭属性面板、进入变换、切后台/回图库时，取消预览定时器并立即清掉 `preview_comp`（纹理释放），防止旧预览图残留在新状态上。
- **Android 可行性**：低分辨率 CPU 合成（12MP → 约 1.5MP，像素量降 8 倍，耗时从几百 ms 降到几十 ms）+ 一次小纹理上传（约 5MB 内，长边限 1280 时 RGBA 最大仅 6.5MB），GLES 纹理双线性放大是硬件固有功能，不引入新接口。

#### T2.2 调整层透明像素跳过与受控缓存
- **参考实现**：GEGL 按感兴趣区域与输入边界交集处理（[GIMP 2.10 发行说明](https://gimp.org.cn/news/2020/02/24/gimp-2-10-18-released)：“当输入边界缩小时仅处理感兴趣区域”）。
- **具体改法**：
  - `apply_adjustment_rgba` 与 `blend_adjusted_onto` 的像素循环开头检查底层 `alpha == 0`（无背景）时跳过重计算，或按 `acc` 的非透明行段缩小处理区间；
  - 调整参数不变且调整层下方输入未变时（用下方图层版本代次 `below_epoch` 判断），复用上一次调整结果缓冲。第一版只做“纯透明/包围盒跳过”，跨层代次缓存只有在像素对照测试充分覆盖后才开启。
- **防错乱**：含透明度渐变的底图 + 曲线/色相/黑白调整层，结果与全量逐像素计算容差 ≤1/255。

#### T2.3 棋盘格纹理化
- **具体改法**：启动时用 32×32 像素预生成两张灰阶方块（对应现有 `Color32::from_gray(64)` 与 `from_gray(52)`，cell 在屏幕空间仍为 16 逻辑像素），用 `egui::TextureOptions::NEAREST` 并设置 sampler 地址模式为 `Repeat`（或直接用 UV 平铺在一个 `Rect` 上，`UV` 范围为 `rect.width()/cell, rect.height()/cell`），一次 `painter.image` 画完，替代 `while x { while y { rect_filled } }`。
- **防错乱与铁律 1**：棋盘格颜色值、每格屏幕大小 `16.0` 逻辑像素均保持原样，视觉完全一致，仅网格顶点从上千个降为 4 个。验证：`uv` 边缘非整数格时最后一格宽度与旧循环的 `cell.min(rect.right()-x)` 表现一致（棋盘纹理边缘若被线性采样拉出杂色，必须设 `NEAREST` 采样或对齐到整数像素）。

#### T2.4 键盘 JNI 查询节流与归零可靠性
- **具体改法**：在 `PSTouchApp` 记录 `last_ime_check: Instant` 与 `cached_ime_px: f32`：
  - 当 `self.text_open || self.layer_info_open || ctx.memory(|m| m.focused().is_some())` 时，每 **80ms** 最多调用一次 JNI `ime_bottom_inset_px()`，其余帧用缓存值；
  - 键盘正在打开动画期间（上次值非 0 或刚有点输入框事件）可缩短到 **32ms**；非输入界面直接复用缓存或每 250ms 检查一次。
  - **防卡死细节**：如果当前缓存的 `ime_px > 0`（底栏正处于抬高状态），必须持续按高优先级频率（≤80ms）轮询直到读到 `0`，**不能因为 UI 失焦或条件没命中就停在高值**，否则键盘收起后底栏会悬在半空。
- **测试**：模拟 IME 序列 `0 → 900 → 980 → 400 → 0`，断言 `raise_bottom_for_ime` 后 `content_rect.bottom()` 跟随抬升并在末态准确回落到底部安全区。

---

### 5.4 第三批：wgpu(GLES) 离屏 GPU 合成（治本，参考 Photopea 850ms→55ms）

> 第三批是消除“每次全画布 CPU 混合 + 10–48MB 上传”的根本方案，但也是风险最高的一批，必须独立完成可行性验证后再合入。

#### 已核实的本地 crate 能力（不是网络猜的）
- 依赖通过 `eframe::egui_wgpu` 与 `eframe::egui_wgpu::wgpu` 即可访问，无需新增 Cargo 依赖（`android.rs` 已在用 `eframe::egui_wgpu::{SurfaceConfig, ...}`）。
- `egui-wgpu 0.36.2` `RenderState` 公开字段：`device: wgpu::Device`、`queue: wgpu::Queue`、`renderer: Arc<RwLock<Renderer>>`（`renderer.rs` / `lib.rs`）。
- `Callback` / `CallbackTrait`（`renderer.rs` 第 29、88 行）真实签名：
  - `prepare(&self, device, queue, screen_descriptor, egui_encoder: &mut wgpu::CommandEncoder, callback_resources) -> Vec<wgpu::CommandBuffer>`：可以**直接把离屏合成 render pass 录进 `egui_encoder`**。这样离屏合成和随后 egui 主 pass 对结果的采样在同一条 `CommandEncoder` 里顺序执行，无跨编码器读写竞争。
  - `paint(...)` 用于在 egui 屏幕 pass 里直接画；本方案采用“`prepare` 里渲染离屏合成纹理 + egui 普通 `ui.painter().image` 显示该纹理”的组合，比直接在 `paint` 里管 render pass 生命周期更简单、和现有画布缩放/平移/裁剪代码完全兼容。
- `Renderer` 纹理生命周期接口（本地源码第 755–815 行已核对）：
  - `register_native_texture(&mut self, device, &view, FilterMode) -> TextureId`：**文档明确要求纹理格式为 `wgpu::TextureFormat::Rgba8Unorm`**；
  - `update_egui_texture_from_wgpu_texture(device, &view, filter, id)`：文档尺寸变化时复用原 `TextureId` 更新内部视图，避免已发出的 `TextureId` 引用失效；
  - `free_texture(&id)`：关闭文档或销毁 GPU 合成器时释放注册，配合 drop 自有 `wgpu::Texture` 释放显存。

#### 在安卓手机上的硬性边界与对策

1. **绝不切 Vulkan 窗口后端**：继续在现有 `Renderer::Wgpu`（GLES 3.0）设备内工作，不会触碰 Android NativeWindow 的 `already connected` 冲突。OpenGL ES 3.0 下 wgpu 跑 fragment shader 离屏多 pass 是标准能力。
2. **纹理尺寸上限检查（决定能不能上 GPU）**：
   - OpenGL ES 3.0 规范保证的 `MAX_TEXTURE_SIZE` 最低值仅 2048，中端机常见 4096～8192，部分低端机可能只有 4096。
   - 启动时读 `device.limits().max_texture_dimension_2d`。若 `doc_w() > limit || doc_h() > limit`（例如超宽全景 PSD 6000×1500 在 4096 上限手机上），**不启用 GPU 合成**，直接使用第一批+第二批优化后的 CPU 路径，绝不创建超限纹理触发 panic。
3. **显存预算（防 OOM 杀进程）**：
   - 12MP 整层纹理每层 48MB，若 50 层全按全画布上传就是 **2.4GB 显存**，手机必崩。
   - 对策一：**按图层有效 bbox 尺寸创建 `wgpu::Texture`**（文字层可能只有 400×100=160KB）。绘制第 i 层时用一个四边形顶点缓冲/uniform 指定该 bbox 在画布上的 UV 矩形，透明区域 GPU 光栅化时直接按 0 alpha 处理。图层移动只改顶点偏移，不重传像素。
   - 对策二：**CPU 主像素缓冲 `raster_cache` 永不因 GPU 纹理逐出而丢弃**（CPU 侧仍是权威数据源，GPU 只是显示加速缓存）；设置 GPU 图层纹理显存总预算（保守起始值 **256MB**，并在真机根据内存情况调整），超出时按 LRU 释放最久未用图层纹理，下次需要时从 CPU `Arc<Vec<u8>>` 重新上传。
   - 对策三：像素局部修改时用 `queue.write_texture` 只更新脏 bbox 子矩形（遵守 wgpu 的行对齐校验，若局部写入校验不通过则安全回退为整层上传），杜绝每次画一笔重传 48MB。
4. **为什么混合用“Ping-pong 逐层 draw”而不是固定管线混合或一次绑 20 层纹理**：
   - **固定管线混合（`wgpu::BlendState`）无法精确表达 PSD 全部 26 种混合模式**。例如正片叠底在目标像素半透明时的 straight-alpha 公式是 `sa*da*Cs*Cb + ...`，固定管线的固定 blend factor 组合算不出完全等价结果。为了防错乱，不能拿近似混合糊弄画面。
   - **一次绑 20+ 张纹理不可行**：GLES/wgpu 默认 `max_bind_groups` 为 4、每 shader stage 最大采样纹理数有限（部分移动 GPU 仅 8～16）。
   - **Ping-pong 方案（Photopea/ProCraft 同类思路）**：准备两张全画布尺寸的离屏纹理 `acc_a`、`acc_b`（另加 2 张共约 `2*w*h*4` 显存，12MP 下 96MB；若文档尺寸内存超预算同样回退 CPU）。第 1 层画入 `acc_a`（清透明）；第 i 层画入另一张（输入纹理：上一次的 `acc` + 第 i 层纹理，着色器按 W3C over + PSD blend mode 公式直接算混合后的 straight RGBA 写入输出纹理，**不启用任何硬件 BlendState**），交替直到最后一层输出到 `final_tex`（注册给 egui 的那张）。
   - 每层 draw 只需绑定 2 张纹理（前序结果 + 当前层），完全规避纹理单元数限制；10～30 个全屏三角形 draw 在移动端 GLES 驱动下通常只需几毫秒，透明度、显隐变化只改 uniform 参数或跳过该层 draw，CPU 零混合、零整图上传。
5. **颜色空间防偏色**：
   - CPU `blend_pixel` 直接在 0–255 的 sRGB 编码数值域上做 W3C 插值。因此 `final_tex` 和 ping-pong 纹理都必须是 **`Rgba8Unorm`（非 Srgb）**，着色器输出线性执行 `val / 255.0`，不让 GPU 自动做 linear↔sRGB 转换；`register_native_texture` 画到屏幕上时同样不做 sRGB 解码，保证所见与 CPU 像素值一致。
   - 输出回读/读屏测试：设置纯红 `RGB(200,30,30)` 50% alpha 覆盖深蓝背景，GPU 结果回读（`map_async` 在测试/自检时做，不在每帧正式绘制路径做）与 CPU `blend_pixel` 对比，逐模式最大通道误差必须 **≤1**。
6. **复杂图层结构的降级策略（不硬啃，保证不画错）**：
   - GPU 第一版覆盖：普通像素层（含 bbox）、可见性、不透明度、剪贴蒙版（在着色器里额外采样底座 alpha 或用剪贴遮罩纹理；实现复杂时也可先跳过 GPU）、WGSL 精确实现并通过对照的 8～10 种高频混合模式（Normal、Multiply、Screen、Overlay、Darken、Lighten、Linear Dodge、Difference 等）。
   - 遇到以下情况**自动回退 CPU 路径**（或把对应区间在 CPU 合成为一张中间纹理作为“底图段”再接着 GPU 叠）：
     - 调整图层（`adjust.is_some()`）、非 PassThrough 隔离组（`isolation.is_some()`）或 `group_mode != PassThrough`；
     - 图层效果未命中缓存/需要实时 CPU 重算且正在滑块拖动的层；
     - 未在 WGSL 精确实现或未通过自检的混合模式。
   - 推荐采用 **“分段混合（stack segments）”** 而非一刀切整文档回退：例如把连续的普通 GPU 可处理层段用 GPU 合成为段纹理，遇到调整层/特殊组时由 CPU 处理该调整段输出为下一段底图纹理。若第一版实现分段逻辑复杂，先保守做“有调整层/隔离组则整幅回退 CPU（走第一批优化后的快速合成）”，后续再扩。
7. **生命周期与界面集成（不改按钮、不改手势）**：
   - 在 `android.rs` 的 `eframe::run_native` 创建闭包里：`let mut app = PSTouchApp::new(); app.set_wgpu_render_state(cc.wgpu_render_state.clone());`（新增可选 setter，`PSTouchApp::new()` 原签名保持不变，所有现有测试和桌面环境无 `RenderState` 时自动用 CPU）。`Frame::wgpu_render_state()` 虽存在但带 `#[doc(hidden)]` 属性，不作为首选依赖。
   - `pstouch.rs` 画布绘制处（`ui.painter().image(tex.id(), doc_rect, ...)`）现在画的是 `self.doc_tex`；GPU 模式就绪时改为画 `self.gpu_comp.egui_tex_id`（同一个 `TextureId` 句柄位置、同一个 `doc_rect`、同一套 `canvas_pan/canvas_zoom`），UI 层和手势层零改动。
   - 自定义 `Callback` 对象在 `ui()` 里通过 `ui.painter().add(egui_wgpu::Callback::new_paint_callback(doc_rect, payload))` 提交，`prepare` 中用 `egui_encoder` 录制离屏 pass；若 `payload` 需要访问共享的图层纹理表，通过 `Arc<Mutex<GpuResources>>` 或 `callback_resources` TypeMap（存入 `renderer.write().callback_resources`）共享，注意锁粒度短、绝不在持锁状态下调用阻塞式 GPU map 回调，避免死锁卡死 UI。
   - **自检与开关**：`GpuCompositeMode` 分 `Auto`（默认）/`ForceCpu`。首次启用或文档首次渲染时做一次异步/小尺寸自检，或后台对比首帧 CPU `doc_buf` 与 GPU 小图回读，误差超限即永久（本次会话内）置为 `ForceCpu`，保证用户永远看到的是正确画面。导出/保存/缩略图永远调用原 CPU `composite_stack` 全分辨率独立函数，完全不经过 GPU 显示缓冲。

---

## 6. 防错乱测试矩阵与真机验收清单

### 6.1 自动化单元/集成测试矩阵（每批必须全绿）

| 测试组 | 覆盖内容 | 通过标准 |
|---|---|---|
| 26 模式混合一致性 | 全 26 种 `mode`、alpha ∈ {0, 0.25, 0.5, 0.85, 1}、背景透明/半透明/不透明、源透明/半透明/不透明 | `composite_stack` 优化前后逐字节一致（T1.2 无剪贴快速路径不改公式） |
| 剪贴与隔离组 | 单剪贴/连续多剪贴、底座隐藏（`State::Suppressed`）、无底座剪贴、非 PassThrough 组（不同 `group_mode/group_alpha`）、嵌套 `group_path` | 优化前后逐字节一致 |
| FX 单次与缓存 | 投影/外发光/描边/斜面/缎面/渐变/图案叠加，开/关 `fx_enabled`，层 `visible` 切换，连续两次 rebuild | 缓存命中路径 = 独立单次渲染参考路径；无二次叠加、隐藏层不重算 |
| 模糊与 bbox | 不同 sigma/radius（含 radius≤24 精确核与 >24 盒模糊分支）、贴边内容、全透明层、极大 margin | 与旧模糊误差均值 ≤0.5/255、最大 ≤1/255；小 bbox 结果与全画布计算在内容区域一致 |
| 选区与显示缓存 | 有选区时连续切显隐/透明度/FX；修改选区；新建/切换文档 | 切图层属性不改变选区纹理内容与 id；改选区能更新且纹理 id 复用不泄漏 |
| 撤销/重做混合序列 | Full 像素快照与 Props 属性快照交替入栈，连续 20 次 undo、15 次 redo、合并滑块记录、MAX_UNDOS 淘汰 | 每一步图层 `baked`、`visible/alpha/blend/fx`、图层数、`current_layer` 与操作时真实历史一致 |
| 保存点跳转（T1.0 专项） | `Full → Props → Full → Props` 后保存，再混合操作若干步，触发“不保存” | 恢复后文档像素与属性和保存时 100% 一致，`undo_ptr == save_state_ptr` |
| 多线程一致性（T1.6） | 不同尺寸（含非 4 整除高度、窄长图）下 `workers=1,2,3,4` | 所有 worker 配置输出与单线程逐字节相同 |
| GPU 对照自检（T3） | 在支持 wgpu 的环境（桌面或 Android 真机原型）跑 8–10 种 WGSL 模式与 CPU 对比 | 最大通道误差 ≤1/255；超差模式自动禁用 GPU 路径 |

### 6.2 现有基线失败对照（防止误判为新问题）
- `tracedraw --lib` 历史基线已知失败项：版本清单（含 VIBRATE 权限计数断言）、字体字形、Web 时间 API、RELEASES 文案相关（此前基线 4 项 + manifest 权限计数 1 项）；`objects_docker::tests::a_long_list_draws_only_the_rows_in_sight` 为并行测试偶发项，单独复跑可通过。
- `tracedraw-io` 集成测试另有 `devanagari_pdf` 1 项历史基线失败。
- 每批测试报告只统计：**除上述已确认基线项外 0 新增失败**，偶发项必须单独复跑验证。

### 6.3 每批真机验收清单（Android 7.0+ 实机）
1. **覆盖安装与数据安全**：用上批相同调试签名直接覆盖安装，旧文档/图库仍在；冷启动进入 PS Touch 编辑器正常（不闪退回桌面）。
2. **多图层压力文档**：打开 20MB 左右的真实 PSD（30+ 层、含文字层、含投影/描边 FX 层、最好含选区或先拉一个选框）：
   - 连续点击图层左侧圆点显隐 **50 次**，画面内容每次都正确切换（无残留、无闪白、无叠错），对比第 0 步埋点 `total_ms` 是否下降。
   - 拖动不透明度滑块 **0→100→0** 往复 5 次，松手后 120ms 内画面为清晰原图，图层属性面板数值与实际一致。
   - 长按拖动排序图层、跨组拖动、折叠组后，图层顺序与画布遮挡关系正确（遵循铁律 1 手势不冲突）。
3. **文字编辑与输入法**：
   - 文字图层点“图层属性”→ 点输入框：属性面板**不退出**，键盘弹出时输入框被抬到键盘上方且能看到光标和拼音候选；
   - 输入中文/英文/删除字符，文字画布预览正确；按“取消”文字恢复原样（无多余像素变化），按“应用”文字更新；再进一次普通像素图层修改属性并“不保存”退出，重开文档确认未保存像素修改确实被丢弃。
4. **撤销/重做交叉压力**：交替执行“画几笔 → 改透明度 → 隐藏某层 → 加文字 → 改混合模式”，再连续撤销到底、重做回顶，最终画面与操作序列结果一致。
5. **底栏与横屏/窄屏回归**：确认上一批改好的窄屏零越界未回退（360/393/412pt 测试仍全过）。
6. **稳定性**：连续开关图层属性面板、进出图库 10 次，无内存持续上涨导致的卡顿/闪退（第三批额外观察显存是否随关文档回落）。

---

## 7. 参考实现与资料索引

| 项目/资料 | 可借鉴机制 | 链接 |
|---|---|---|
| Photopea 1.1 | 图层样式仅在像素/样式变化时重渲染；连续 RGBA 像素缓冲 | https://blog.photopea.com/photopea-1-1.html |
| Photopea 1.3 | 图层像素常驻 GPU，混合与图层样式上 GPU；2048×1152/10 层/3 效果从 850ms 降到 55ms | http://blog.photopea.com/photopea-1-3.html |
| Photopea 1.4 | 调整图层放 GPU 管线处理 | https://blog.photopea.com/photopea-1-4.html |
| Krita 组投影与脏标记 | 分组缓存合成 projection；无脏节点的组不重算；脏标记逐层向上传播 | https://mail.kde.org/pipermail/kimageshop/2006-January/003728.html |
| Krita 画布更新分离与显示金字塔 | merger 线程与 UI 线程解耦；`KisPrescaledProjection`/`KisImagePyramid` 多分辨率缓存 | https://community.kde.org/Krita/KisCanvas2_Update_Split_Reasoning |
| Krita 显示与性能设置 | OpenGL 画布纹理加速；mipmap 纹理块更新；按可见范围与周围区域缓存 | https://docs.krita.org/Performance_Settings |
| GEGL features | 子图缓存（subgraph caches）、子区域处理、O(1) 思路盒模糊、mipmap 预览只算 25%/6.25% 像素、多线程分块 | https://gegl.org//features.html |
| GIMP 2.10 发行说明 | 大图像滤镜优先渲染视口区域即时反馈 | https://gimp.org.cn/release-notes/gimp-2.10.html |
| ProCraft（Rust + wgpu 开源绘画引擎） | 上下层合成缓存（`set_cache_composites`）与分片重建（`remake`）、纹理复用池（`spare_caches`）、脏区域、笔刷按瓦片分发、`PACED_MOST_MS` 单帧工作预算、闲置层像素移出显存（parked layers） | https://github.com/artcraft-android/procraft （本地已读 `/tmp/ref-procraft`） |
| egui-wgpu 0.36.2 本地源码 | `Callback`/`CallbackTrait`（`prepare` 录制离屏 pass）、`RenderState`、`register_native_texture`（须 `Rgba8Unorm`）、`update_egui_texture_from_wgpu_texture`、`free_texture` | `/root/.cargo/registry/src/.../egui-wgpu-0.36.2/src/renderer.rs` |

---

### 8.0 首批实施记录（第 0 步 + T1.0–T1.6，已完成，待真机验收）

- 动手前已把 18 个未提交修改文件备份到会话临时目录，未执行 `git commit/push/reset`。
- 第 0 步：`PSTouchApp.perf_probe` 记录 `raster/fx/comp/upload/total_ms` 与重建次数，`log::info!` 输出，并在原「日志」窗口顶部显示最近一次的分解耗时（不新增任何界面按钮、不改入口位置）。
- T1.0：新增 `jump_undo_to` 按 LIFO 逐步应用 `UndoState::before`，「不保存」回滚与 `truncate` 均改走该函数；混合 `Full/Props` 保存点测试通过。
- T1.1：`composite_stack_from_bufs` 增加 `pre_styled`，`rebuild_doc` 传 `true` 消除 FX 二次叠加；隐藏层不渲染 FX；`styled_cache` 在显隐/透明度/混合切换时继续命中。
- T1.2 / T1.6：`composite_range` 对无剪贴区段直接 `blend_onto`，保留剪贴状态机原逻辑；`composite_stack` 在像素量 ≥2MP 且不含调整层时用 `std::thread::scope` 按纵向行带并行（`workers ≤ min(4, available_parallelism)`），各 worker 处理完整图层的互不重叠行区间。2.03MP 多剪贴+隔离组+26 模式测试验证 `workers=1/2/3/4` 逐字节一致。
  - 说明：无剪贴直混消除了旧“先以 NORMAL 混到全透明临时层、再混回画布”的中间 u8 取整，在 `HARD_MIX` 等阈值不连续模式下可能与旧双步结果出现跳变差异；单次标准 W3C 直混在数学上更精确，已以显式单次混合参考做逐字节断言。
- T1.3：`mark_composite_dirty` 与 `rebuild_doc` 不再置 `sel_tex_dirty`；`rebuild_sel_tex` 优先 `tex.set` 复用句柄；有选区时切显隐的纹理 id 与标脏状态测试通过。
- T1.4：进入/退出文字编辑（未点应用）仅 `mark_composite_dirty` 切换 `skip`；`retext_layer` 走 `mark_layer_pixels_dirty` 只清当前层缓存与缩略图；普通笔迹 `finish_stroke` 改为把当前单笔通过共用的 `apply_stroke_pixels` 直接固化进 `baked` 并清空 `strokes`，与旧全量重放结果逐字节一致，连续 undo/redo 像素准确恢复。
- T1.5：`render_effects_to_canvas` 对非全幅内容先求有效 alpha 包围盒，裁切到小区域渲染样式后按行贴回；含渐变叠加/渐变描边时保守保留全画布锚点框。`box_pass` 改为 f64 运行和的真 O(1) 滑动窗口，三次盒模糊复用缓冲。模糊精度与投影 bbox 对照测试通过。
- 本机 release 基准（同机单轮）：小内容投影 FX 在 1080×2400 从基线约 359ms 降到 **9.3ms**、3000×4000 从约 1797ms 降到 **29.3ms**；20 层密集合成（`NORMAL`、alpha=0.8）1080×2400 为 **242.5ms**、3000×4000 为 **1097.6ms**（开启 4 行带并行）。
- 测试：`psd-composite --lib` 29/29、`tracedraw-io --lib` 199/199 通过；`tracedraw --lib` 2400 通过，失败项为已知基线（manifest 权限计数、RELEASES 文案）以及并行测试共享全局 `doc_w/doc_h` 导致的越界偶发项（单独/串行复跑全部通过，新增 5 项防错乱测试全过）。
- 第一批完成时尚未实施第二批与第三批；第二批与第三批 GPU 前置自检见下方 8.1 记录。

### 8.1 第二批实施记录与第三批 GPU 前置自检（已完成实现，待真机验收）

- 动手前再次备份本批目标文件（`backup-batch2-*` 目录），仍未执行 `git commit/push/reset`。
- **T2.1 滑块低清预览与硬隔离**：`layer_info_bar`（不透明度/混合）、`layer_fx_window`、`adjust_layer_window` 的参数变化走 `mark_interactive_dirty`（仅手指按下时启用低清预览）。`PreviewComp` 使用独立 `preview_tex`：长边 ≤1280 的整数步长、预乘 alpha 盒滤波降采样，图层 `raw_low` 与 `fx_low`（FX 半径按比例缩放）在拖动期间复用；约 33ms 节流更新，`LINEAR` 纹理双线性放大到原 `doc_rect`。**正式 `doc_buf` 在预览期间保持不变**。松手且距最后一次低清渲染满 **120ms** 自动执行正式全清 `rebuild_doc`（并主动 `request_repaint_after`，防止 UI 空闲后无人触发回刷）。关闭属性/FX/调色面板、切换预览图层、像素标脏（`mark_dirty`/`mark_layer_pixels_dirty`）均立即清预览并同步完成正式全清重建。导出 `build_export` 与选区烘焙 `op_selection_layer` 在 `preview_comp.is_some() || doc_dirty` 时调用纯函数 `compute_full_composite_now()` 现算正式结果，绝不读预览或过期 `doc_buf`。
- **T2.2 调整层透明像素跳过**：`apply_adjustment_rgba` 各循环对 `alpha==0` 像素跳过调色计算；对照测试验证所有 `alpha>0` 像素 RGB 与强制全 alpha 计算结果完全一致，且调整层 alpha 不变。
- **T2.3 棋盘格纹理化**：预生成 32×32（2×2 格，亮 64 / 暗 52）纹理，`NEAREST` + `TextureWrapMode::Repeat`，一次 `painter.image`（4 顶点）替代上千次 `rect_filled`，cell 仍为 16 逻辑像素且左上角相位与原循环一致，纹理句柄常驻复用。
- **T2.4 IME JNI 节流**：轮询间隔分级为——底栏仍抬高（缓存值 >0）32ms、输入激活（`text_open || layer_info_open || focused`）80ms、其余 250ms；非查询帧复用缓存值。测试覆盖 `0→900→980→400→0` 序列且保证末态回落到原底部安全区。
- **第三批 GPU 前置自检（不替换主画布、默认零风险）**：
  - Android 启动时把 `cc.wgpu_render_state` 注入 `PSTouchApp::set_wgpu_render_state`（只保存引用，主画布仍走 CPU 正式合成）。
  - 原「日志」窗口在原功能组末尾新增「GPU 自检」按钮与设备 GPU 信息（后端、`max_texture_dimension_2d`、设备名）。点击后执行独立 16×9 离屏 `Rgba8Unorm` 渲染：9 种基础混合模式（Normal/Darken/Multiply/Lighten/Screen/LinearDodge/Overlay/Difference/Subtract）的 WGSL W3C straight-alpha 结果回读并与 CPU `blend_onto` 对照（要求最大通道误差 **≤1/255**）；随后实测 `register_native_texture` → `update_egui_texture_from_wgpu_texture` → `free_texture` 生命周期，并在 3s 超时保护下完成 buffer 回读。
  - 自检通过后**也不会**自动切换主画布到 GPU——需先在真机确认本包第二批性能与自检结果，再按 5.4 节实现带显存预算/复杂图层回退的正式 GPU 合成器。
- 测试：`psd-composite --lib` 30/30 通过；新增 T2.1（预览隔离、松手全清逐字节一致、预览期 PNG 导出一致与选区烘焙取正式合成）、T2.3（纹理句柄复用）、T2.4（IME 间隔与归零）测试全部通过，窄屏底栏回归通过。

## 8. 建议执行顺序与决策点

1. **立即先做第 0 步 + 第一批（T1.0 → T1.5，T1.6 视多线程真机收益决定是否默认开）**。其中 T1.0 是修上一轮轻量撤销在“不保存”分支的防错乱隐患，优先级最高；T1.1/T1.3 是修上一轮 FX 缓存和选区纹理标脏未闭环的问题；T1.2/T1.4/T1.5 直接砍实测大头。
2. 第一批真机验收通过后做**第二批**（滑块拖动低清预览最能直接消除“拖滑块卡顿”体感）。
3. 第三批 GPU 合成建议在独立的验证分支/开关后开发：先把最小原型在真机上跑通（确认 `cc.wgpu_render_state` 注入、离屏纹理 `Rgba8Unorm` 注册、WGSL 色卡与 CPU 误差 ≤1/255、文档切换 `free_texture` 后显存释放正常），再逐步接入主画布。任何一步自检不通过，一键切回 CPU 路径，确保用户手里的安装包始终可用。

### 8.2 大 PSD（4724×7087 海报）导入/保存/文字回归修复记录（已用用户原文件验证）

- 根因实测：该文件 4724×7087（33.48MP）、19 个有效图层、9 个 `TySh` 文字层（字号 66–390px）。旧导入把每层摊成整幅 `baked`（单层 134MB、19 层 2.54GB），撤销 `capture()` 再深拷贝，全量合成/导出再各持有一套全画布缓冲，真机峰值超 5GB；同时「保存项目」写死导出 PSDX（只存栅格像素），`build_tysh` 字体名传空导致重开变 `ArialMT`，`op_apply_text` 先清 `text_edit_layer` 再读锚点导致文字跑位并强压字号到 ≤200px；大图解析遮罩半透明透出旧小图，图库列表还忽略 THMB 而全量解压图层。
- 修复：
  - 新增 `Layer.packed: Arc<ExtBuf>` 紧凑包围盒存储，撤销快照只共享 Arc；合成新增 `masks::composite_stack_lazy` 按行带逐层取像素、用完即释放（与全缓冲 `composite_stack` 逐字节一致测试通过）；大图不常驻 `raster_cache/styled_cache`；缩略图直接从紧凑像素采样。
  - PSD 导出新增 `layers_to_psd_tight`，导出阶段也只保留各层紧包围盒像素并写回 TySh；`export_psdx_lazy` 单层压缩完即释放，测试确认与旧导出逐字节一致；PSDX 紧凑导入；`list_documents` 优先直读 `THMB` 生成 80×60 缩略图。
  - 「保存」对 PSD 来源文档写回原 `content://` URI 或原路径且格式为标准 PSD（`8BPS`）；「另存副本」走 PSD 保存；写盘失败显示明确错误并留在编辑器、不置 `doc_saved=true`、不跳图库。回图库立即释放编辑器图层与画布像素。
  - 开始后台解析大 PSD 立即清空旧小图图层与纹理并切换不透明进度遮罩；任务代号+取消机制防止过期回调覆盖新文档；文件名、保存状态、保存目标延迟到解析成功落档时设置。
  - `op_apply_text` 先记录 `edit_layer_idx` 再退出编辑态以保留原锚点；字号上限随画布放大（普通小文档仍 200）；保留原 PSD `text_font_name`（除非用户主动改字体下拉框）；编辑已有文字层应用后原位落盘、不再额外套浮动变换。
- 真文件实测（`手机宣传海报 (9).psd`）：导入驻留 RSS 约 605MB、全清合成+19 张缩略图后约 680MB（原方案多 GB 级）；改第一个文字层后保存重导入确认仍为 19 层、9 个 TySh 文字层、修改文字与原 `SourceHanSansCN-*` 字体名完整保留。回归：psd-composite 32/32、tracedraw-io 199/199、文字过滤集 214/214、undo 过滤集 44/44 通过。

### 8.3 保存语义与内部 PSDX 全量 PSD 属性保留修正（按真机反馈更正 8.2）

- 更正 8.2 中「PSD 来源保存写回原文件」的做法：用户明确「完成 → 保存」只能保存到系统内部图库，不得覆盖原 PSD；导出才另存文件。
- `op_done_save` 恢复统一写入内部图库 `doc_path(name)`（PSDX/REMX），失败时留在编辑器并提示错误；移除写回 `source_psd_target` 逻辑。
- 原 PSDX 只存像素且导入端写死 `clipped=false`、`adjustment=None`、`fx=default`、`groups=[]`，导致彩色剪贴层（如本例第 10/18 层）、文字层、FX/调整层重开后退化成普通图像层。
- 扩展：给 `psd-composite` 参数结构体派生 serde，PSDX 末尾追加可选 `LMET` 扩展块（含 TySh 文字参数与字体名/runs、FX、调整层 spec+RLE 蒙版、clipped、group_path）。块放在文件末尾，THMB/INFO/LAYR/SELE 顺序不变；无非破坏属性时不写该块，输出与旧版逐字节一致。内部 PSDX 导入完整回填上述属性并沿用紧凑 bbox `packed` 存储。
- 验证：用户 4724×7087 原 PSD 改字后 `op_done_save` 写内部图库，原 PSD 长度与 mtime 不变；重开内部 PSDX 得 19 层、9 个可编辑文字层、2 个剪贴层，字体名与修改文字保留，重开后合成画面与保存前 **134,076,232 字节逐字节一致（diff=0）**。旧版已被拍平保存的 PSDX 无法逆向恢复已丢失的属性，需从原 PSD 重新打开再保存一次。

### 8.4 格式同步铁律补充与导入/保存/合成新一轮加速

- **长期格式同步规则（用户明确要求）**：后续任何新增或调整的参数、图层特性与非破坏属性，必须**同时支持 PSD 导出与 PSDX（内部保存）**，不允许只支持其中一种格式。现状备注：文字/剪贴/分组/混合/显隐/不透明度两边均已原生写入；PSDX 已借 LMET 非破坏保留 FX 与调整层；PSD 导出目前对 FX 图层采用效果烘焙进图层像素、对调整层采用结果烘焙进下方图层（视觉保留，但重开 PSD 后这两类暂非独立可编辑层），后续若扩展原生 PSD lfx2/调整层记录写入需两边同步推进。
- 本轮加速（均有逐字节一致性测试保障）：
  1. **PSD 图层解码并行化**：`crates/io/src/psd.rs::parse_inner` 把 `rgba8()` 通道 RLE 解压、蒙版烘焙、FX/TySh 解析放进最多 4 线程任务池（原子索引领任务、结果按槽位存放）；ShapeId 分配、warnings 合并、图层数组顺序仍串行按原顺序收尾。用户 52.9MB（4724×7087、19 层）PSD 在 debug 下后台解析从约 20s 降到 **5.04s**；tracedraw-io 199/199 通过。
  2. **行带合成跳过不相交空气层**：`LayerBandMeta` 新增 `y_span`（紧凑图层垂直投影区间）；非剪贴层与剪贴层在 `[y0,y1)` 行带完全不相交时跳过 `render_band` 分配/拷贝/blend，其中 `Active` 状态下的剪贴层保留 `g.has_clipped = true` 标志更新（原代码对全透明像素也会置位并影响 flush_group 的 base_alpha 二次乘算，测试先行抓到该细节后修正）；不相交空基底归入 `Suppressed`。psd-composite 33/33 通过，含窄区间+多组剪贴跨行带边界逐字节一致测试。
  3. **内部 PSDX 紧凑直压导出**：新增 `pstouch_io::export_psdx_compact`，未编辑图层零拷贝借用 `packed` 紧包围盒、已编辑层裁紧 bbox，裁到画布内非负坐标（兼容 PSDX usize 坐标解析），透明像素 RGB 归零后使用 zlib level=3 压缩；不碰 `export_psdx_lazy` 旧契约。用户大图 debug 下保存从约 50s 降到 **15.90s**，重开内部 PSDX 合成画面与保存前 **diff_bytes=0**。

### 8.5 画笔局部覆盖率/紧凑回写与 PSDX 并行压缩（已完成实现与测试，待真机验收）

- 本批动手前已备份 `pstouch.rs`、`pstouch_io.rs` 到会话临时备份目录，未执行 `git commit/push/reset`；按钮、面板位置、手势、完成保存回内部图库的逻辑均不变。
- **画笔落笔局部化与 packed 原地紧凑扩展**：
  - 原 `apply_stroke_pixels` 每笔都分配 `doc_w*doc_h` 全画布覆盖率图（33.48MP 约 33MB）并扫描全图；现在在保守覆盖所有笔刷头/喷雾/插值 dab 的局部 bbox 上分配 `CovMap`（对外仍按全局文档像素坐标写入），仅混合局部像素；`dab_idx` 与 PRNG seed 顺序完全不变，10 种笔刷形状、喷雾、铅笔、画布外笔迹与带选区笔迹与旧全画布参考逐字节一致。
  - `packed` 紧凑图层画普通笔迹（无历史 `strokes`/`baked`）时不再展开成整幅 134MB `baked`，而是在「原 packed bbox ∪ 局部笔画 bbox」的紧凑 `ExtBuf` 中按行拷贝原像素、局部混合、清理透明 RGB 后仍以 `packed`（`Arc<ExtBuf>`）保存。连续画多笔图层不会膨胀成整幅常驻内存，撤销快照继续共享 `Arc`；非紧凑层仍走原整幅 `baked` 路径。
- **内部 PSDX 多线程压缩**：`export_psdx_compact` 内部拆为 `export_psdx_compact_with_workers`（正式调用上限 4 线程，并结合 `available_parallelism` 收敛），先串行取得各层紧凑像素借用，再由临时 `std::thread::scope` 线程并行做 RGBA→ARGB 转换与 zlib level=3 压缩；槽位按原图层顺序回收，`INFO`/`LAYR`/`LMET` 顺序和字节与单线程完全一致。
- **PSD / PSDX 双格式同步验证**：紧凑 `packed` 笔迹修改层走现有两条导出路径时，PSD 的 `layers_to_psd_tight` 与 PSDX 的紧凑借用均直接读取更新后的 `packed`；测试对同一作画结果导出 PSD 与 PSDX 并重新导入，贴回画布的像素完全一致。
- **基准与测试**：海报级合成数据（19 个 2400×3000 图层）debug 下 1 worker 压缩 **5.01s**、4 workers **1.44s（约 3.48 倍）**，输出逐字节一致。测试通过：新增局部/双格式/撤销测试、PSDX 并行一致性测试，`narrow_bottom_bar_regress_tests` 15/15、`text_` 过滤 185/185、`undo` 过滤 44/44、`psd-composite --lib` 33/33、`tracedraw-io --lib` 199/199。

### 8.6 大图缩放下限与适应屏幕/百分比口径修正（已完成实现与测试）

- 根因：旧 `fit_zoom` 写死 `396×800` 逻辑区域并 `.max(0.1)`，1080 图因此得到 `396/1080≈36.7%`（且内部比例单位是逻辑点而非物理像素，1260 物理宽、密度 3 的屏幕逻辑宽仅约 420）；4724×7087 海报真实适应比约 8.4% 被强行抬到 10%，且 `MIN_ZOOM=0.1` 禁止双指继续缩小。
- 修复：`fit_zoom` 改用真实 `view_canvas`（留 8% 边距）并去掉 0.1 下限，下一帧拿到最新画布矩形后再校准一次；`min_zoom` 对普通图保持 0.1，对大图放宽到适应比例的 0.5 倍；双指 `update_panzoom` 与三指重置同步接入（三指重置改为物理 1:1 即角标 100%）。左上角百分比改为按物理像素显示（`canvas_zoom × pixels_per_point × 100`），100% = 1 图像像素对应 1 物理屏幕像素。同步放宽 puppet/warp 命中半径换算里的 0.1 下限。新增 `zoom_fit_tests` 2/2 及 skew/narrow/gesture 回归通过。

### 8.7 图层缩略图按需懒泵送与内部 PSDX 流式原子落盘（已完成实现与测试）

- 缩略图按需懒生成：`rebuild_doc_lazy` 与非 lazy `rebuild_doc` 不再在合成重建时一次性生成全部图层缩略图（面板未打开时零缩略图采样/纹理开销）；新增 `pump_layer_thumbnails`，`layer_panel` 仅对当前可见行（外加拖拽悬浮行）按每帧最多 4 张预算生成/更新，未补完时请求下一帧继续。采样算法抽为 `compute_layer_thumb_rgba`，与原 lazy 缩略图循环完全一致；显隐切换等仅合成标脏场景继续复用原缩略图句柄。原 3 处依赖「重建后全部缩略图已生成」的测试改为显式泵送/按预算断言，新增 `lazy_thumbnails_generate_only_requested_priority_subset` 验证只生成可见优先子集与未改层句柄复用。
- 内部 PSDX 流式原子落盘：`write_psdx_compact_with_workers` 直接写入任意 `std::io::Write`（`export_psdx_compact` 也共用该实现），保留 REMX/THMB/INFO/LAYR/SELE/LUT3/LMET 顺序与字节；去掉 `layr_blobs` + 整份输出 `Vec` 的双份文件缓冲，LAYR 压缩块写出一块立即释放，压缩后的 `jobs`（含已编辑层临时裁剪 Cow）在压缩完立即 drop；层内 ARGB 转码由整层 `rows` 改为单行缓冲直喂 zlib level=3（测试验证与整块喂入压缩字节逐字节一致）。新增 `write_psdx_compact_atomic` 写同目录 `.tmp-<pid>` 文件 flush 后 `fs::rename` 原子替换目标，失败清理临时文件且不截坏旧存档。`do_export_file` 对非 `content://` 的 PSDX 改走该流式路径（内部「完成→保存」走此路径）；SAF `content://` 导出仍走 JNI byte-array 桥接。PSD 导出编码器未改，PSD/PSDX 双格式图层像素与属性一致性测试通过。

### 8.8 大图滑块/调整/FX 预览链路减负（已完成实现与测试）

- 根因：
  1. `render_interactive_preview` 为算长边 ≤1280 的低清小图，先把每层 `rasterize_layer` 成整幅并常驻 `layer.raster_cache`；在 4724×7087 海报上一旦按住滑块就是 19×134MB≈2.5GB 常驻，抵消 `packed` 紧凑存储收益。
  2. `rebuild_adjust_preview` / `rebuild_fx_preview` 每次参数签名变化都：全层光栅化并同时持有 `bufs`（N 份整幅缓冲）→ `ctx.load_texture` 新建一张全尺寸 GPU 纹理（不复用句柄）→ `restore` 内部 `mark_dirty` 把正式 `doc_tex` 标脏并清掉光栅缓存 → 下一帧再全量重合成、再上传一次 134MB `doc_tex`。
- 修复：
  - 新增 `downsample_layer_box`：`packed`/`baked` 层直接按目标采样盒读取像素做盒滤波（笔画层才短暂光栅化并立即释放），输出与旧 `downsample_rgba_box(rasterize_layer(...))` 逐字节一致，且不写 `raster_cache`；`render_interactive_preview` 改用该函数。
  - 新增 `upload_preview_texture`：调整/FX/替换颜色预览复用已有 `TextureHandle::set` 更新纹理，不再每次新建 GPU 纹理；`composite_preview_now` 在 `use_lazy_composite()` 且无文字编辑层时走行带流式合成（测试确认与全幅 `composite_layers_with` 逐字节一致）。
  - 调整/FX 预览 `restore(before)` 后恢复预览前的 `doc_dirty/thumbs_dirty/interactive_dirty/sel_tex_dirty/mask_tex_dirty`：预览期间画布被预览纹理完整覆盖，正式 `doc_tex` 保持原样，松手应用或关闭预览时再按正常流程一次重建；不碰撤销栈与按钮/手势。
- 测试：`downsample_layer_box_matches_full_rasterize_and_never_populates_raster_cache`（含 alpha=0 RGB 非零、跨画布负坐标 packed、多步长逐字节对比）、`adjust_preview_reuses_texture_preserves_official_doc_and_lazy_matches_full`（句柄复用、正式 doc_buf 不变、undo 不变、packed Arc 保持、流式与全幅合成一致）通过；`t21_*`、preview 过滤 84 项、adjust/undo(44)/replace_color(7)、psd-composite 33/33、tracedraw-io 199/199 通过。

### 8.9 双指平移/缩放期间临时轻量显示纹理（已完成实现与测试）

- 背景：4724×7087 海报全尺寸纹理约 134MB，远超移动 GPU 片上缓存；双指 PanZoom 时直接对原尺寸纹理做低倍率 LINEAR 采样，容易缓存不命中并出现缩略闪烁。按钮、手势、缩放公式均不改。
- 实现：新增 `NavPreviewTex { tex, pw, ph, version }`、`composite_version`（`rebuild_doc_lazy` / 非 lazy `rebuild_doc` 正式写 `doc_tex` 后自增）与 `nav_preview_tex_for_display`：仅当 `Gesture::PanZoom` 激活、`!doc_dirty`（`doc_buf` 已同步且长度匹配）且画布长边 >2048（`step = ceil(max/2048)`，目标长边约 2048，如 4724×7087 降到约 1181×1772 ≈8.4MB）时返回轻量纹理；同 `version`/尺寸直接复用句柄，尺寸变化重建句柄。`canvas()` 仅在无更高优先级的智能选区/滑块预览纹理时用 `nav_tex` 垫底，非 PanZoom 当帧返回 None 立即切回原尺寸 `doc_tex`（零上传切换）。`reset_doc_state` 清空 `nav_preview` 并递增版本。
- 测试：`nav_preview_only_active_in_panzoom_reuses_handle_and_keeps_official_doc_tex` 验证非 PanZoom 为 None、`doc_dirty` 时不读旧缓冲、同版本句柄复用且 `doc_tex` 句柄不变、Idle 当帧回退、重建后版本更新且句柄复用、reset 释放；测试环境 `max_texture_side` 默认 2048，测试显式通过 `RawInput` 注入 16384 并清理 `textures_delta`。回归 `zoom_fit_tests` 7/7、`narrow_bottom_bar_regress_tests` 15/15、`gesture` 9/9 通过。

### 8.10 GPU 正式合成手动开关与同图比对门禁（已完成实现与测试，待真机验收）

- **首版真机反馈后的二次优化（取消每帧 134MB 回读 + 剪贴组纹理精确缓存）**：真机首版日志显示首次开启 `gpu_ms=1832ms / cpu_ms=1582ms`，原因是 `gpu_ms` 混入了首次全层纹理上传以及每帧为同步 `doc_buf` 强制做的 `copy_texture_to_buffer`（134MB）+ `map_async` 阻塞等待 + 逐行去填充拷贝，对比对象却只是 CPU 纯合成时间。二次优化把 `render_and_readback` 拆为 `render`（编码提交后直接同步原生纹理上屏，不做全图回读）与按需调用的 `readback_current`：新增 `gpu_doc_stale` 标记，GPU 上屏后 `doc_buf` 不逐帧更新，所有 `doc_buf` 消费点逐一兜底——吸管 `pick_layer_color` 直接走 `readback_pixel` 单像素 256B 回读、放大镜走 `readback_region` 局部几 KB 回读（拖动放大镜不触发全图重算），魔棒与 AI 点选在 `gpu_doc_stale` 时用 `compute_full_composite_now()` 现算一次，选区印章与全部 PSD/PSDX 保存导出分支在 `gpu_doc_stale` 时强制用 `compute_full_composite_now()` 取权威 CPU 全清结果（保证导出字节语义与规则不变），双指导航轻量纹理在 GPU 原生上屏时直接停用以免读旧 `doc_buf`。剪贴组 GPU 纹理改由 `clip_slots` 缓存：保留上次上传的精确 `Vec<u8>` 像素副本逐字节比对，未变只更新 uniform（不新建纹理不重传），变了且容量够则原地 `write_texture` 复用 view/bind_group。WGSL 混合公式与逐层数学完全未动，首次开启的同图比对门禁（≤1/255）保留且开启日志拆分为 `gpu_render_ms(上传+提交)`、`回读校验`、`cpu_ms` 三项便于直接对比。GPU 3/3、预览/导出相关 88 项、撤销/缩放/窄条串行 63/63 通过。

- 前置与边界：真机 GPU 自检已报告 9 种混合模式 WGSL vs CPU 最大误差 0/255、原生纹理注册/更新/释放正常。新增独立实验性「GPU 合成」手动开关（放在日志窗口原 GPU 自检按钮组下方，不改原按钮位置/手势），默认关闭且不持久化；切换文档（`reset_doc_state`）自动释放并关闭。
- 合成路径（`apps/tracedraw/src/pstouch_gpu.rs`）：
  - `flatten_cpu_stack` 严格复刻 `flush_group` 剪贴状态机：普通无剪贴段直接混合；段内出现剪贴时，普通基底以 `quantize_alpha` 在 WGSL 中复现 u8 alpha 四舍五入（`floor(src.a*layer_alpha*255+0.5)/255`）；含可见剪贴子层的组仍在 CPU 精确预合并小组缓冲（含 `alpha*base_alpha` 整数向下取整）后作为单张临时纹理叠合；隐藏基底进入 `Suppressed`，无基底剪贴层按普通层处理。调整层、非 PassThrough 隔离组、剪贴组内带 FX 的层直接返回 Err，保持开关开启但当次回退 CPU 合成。
  - 上传纹理一律裁到画布内 bbox（规避超长离画布图层超过移动 GPU 8192 纹理边长上限）；纯 `packed` 图层纹理缓存以持有 `Arc<ExtBuf>` 克隆并 `Arc::ptr_eq` 比较为安全凭据，仅改透明度不触发重传，`baked`/`strokes`/FX 层每次重传。双缓冲乒乓 render pass 输出到原生 `Rgba8Unorm` 纹理，通过 `egui_wgpu` 同一 `TextureId` 零拷贝上屏；同时 `copy_texture_to_buffer`（256 字节行对齐）回读像素同步 `doc_buf`（吸管、AI、导出等读 `doc_buf` 的逻辑完全不变）。
- 安全门禁与回退：开启开关时先跑一帧 GPU 合成并回读，与 CPU 全量合成逐字节比较；仅当最大通道误差 `max_diff <= 1/255` 才正式启用并替换画布底图纹理，否则释放资源并拒绝开启。运行期遇到不支持层结构保持开关并按 CPU 重建，GPU 校验/执行异常则自动关闭开关、释放原生纹理并落回原 CPU `doc_tex` 重建（同时 `mark_composite_dirty`），保证像素与撤销状态不受损。
- PSD / PSDX 同步规则：GPU 合成只改变屏幕显示底图与 `doc_buf` 的来源，不改动任何 `Layer.packed/baked` 像素、图层顺序或 LMET/属性数据；内部「完成→保存」流式原子 PSDX 与导出 PSD/PSDX 的编码路径完全未改，PSD/PSDX 双格式一致性规则继续成立。
- 验证：新增 3 项测试并在沙箱 Mesa `llvmpipe`（wgpu GL 后端）真实 GPU 管线跑通：`flatten_matches_cpu_lazy_composite_byte_for_byte_with_clips_groups_and_skip`（多种剪贴/混合模式/隐藏基底/`text_skip` 下与 lazy CPU 合成 0 字节差异）、`gpu_gl_pipeline_matches_cpu_and_packed_cache_reuploads_only_changed_layer`（首次合成 `max_diff=0/255`，后续缓存更新 ≤1/255，只重传变更图层）、`app_manual_gpu_toggle_verifies_falls_back_recovers_and_releases_native`（手动开关、自动回退/恢复复用 `native_texture_id`、PSDX 导出、关闭释放原生纹理并复用原 `doc_tex` 句柄全链路通过）。`psd-composite` 33/33、`tracedraw-io` 199/199 通过。

### 8.11 滑块 thumb 与数值跟手、重计算统一防抖解耦（已完成实现与测试，待真机验收）

- 根因：
  1. 图层不透明度滑块在 `layer_info` 行里显式传了 `show_value=false`，行距/字距/描边/变形强度滑块也隐藏了数值。
  2. 滑块改值本身当帧写入字段，但下一帧在 `canvas()` 画滑块之前的 `sync_document_for_frame` 会同步执行 `render_interactive_preview`（旧逻辑按住时每 ≥33ms 就重算一次，或松手 `preview_comp.is_none()` 立即全量重建）或 `finish_interactive_preview_now → rebuild_doc`（大海报 0.7～1.5s）；菜单调色/FX/替换颜色/文字滑块也在帧首参数签名变化时立刻 `capture → apply → render → restore`。这一帧 UI 画不完，egui 的 thumb 与数值就只能等计算结束后才跳到新位置。
- 修复（不改滑块/按钮行位置、不改滑块数值落盘与 coalesce 撤销语义）：
  - 不透明度左侧固定宽标签直接显示 `不透明度 xx%`（固定槽位内排版，不占用滑轨宽度也不使滑轨位置抖动，行总宽预算不变）；文字行距/字距/描边/变形强度的数值并入相邻标签。
  - `mark_interactive_dirty` 统一置 `interactive_dirty=true`、`preview_param_dirty=true` 并重置 `preview_last_change`（包含松手瞬间 down=false 的那一拍），杜绝松手后下一帧绕开防抖直接 `rebuild_doc`。
  - `update_interactive_preview`：按住拖动且数值持续变化期间绝不运行低清预览或全量重建；只有手指停在某数值上安静 ≥160ms 且参数自上次预览后确实变过（`preview_param_dirty`）才跑一次低清预览，手指静止期间不重复刷同一份预览。松手边沿（`interactive_was_down` 检测 `released_now`）强制重置计时并去掉 `preview_comp.is_none()` 立即重建旁路，必须计满 180ms 安静窗口后才 `finish_interactive_preview_now` 正式重建；期间 `request_repaint_after` 保证无输入空闲帧也能准点回刷，面板关闭打断预览仍保留立即恢复正式合成的原有逻辑与测试。
  - `canvas()` 的调色/替换颜色/FX 预览与 `rebuild_text_preview` 同样改为「签名变化先只记 `adjust_quiet_since`/`fx_quiet_since`/`text_quiet_since` 并置脏，参数安静 ≥140ms 后才执行重计算」；文字首次打开预览仍立即出图。
- 读取一致性：滑块拖动的 `alpha` 等字段仍当帧写回，`doc_dirty` 保持 true 直到正式重建完成；`build_export`、内部 PSDX 保存、选区印章等在 `doc_dirty` 时本来就调用 `compute_full_composite_now()` 现算权威全清结果，绝不读滞后画面。PSD/PSDX 导出格式与图层像素、LMET 属性未改。
- 验证：新增 `slider_drag_tracks_value_immediately_and_never_blocks_frames_with_compute`（连续拖 4 个数值只更新值不跑预览/重建 → 停住超 1s 后松手当帧仍不重建 → 安静窗口后正式重建且与干净全清逐字节一致）；滑块/预览/窄底栏/文字/FX 99 项、文字与撤销 225 项全部通过。

### 8.12 数值标签/滑块数值框宽度固定 + 图库作品直接导出（已完成实现与测试，待真机验收）

- 数值位数膨胀推动滑块/按钮：根因是 `ui.label(format!(...))` 标签宽度随文本变化，以及 egui 0.36 的 `allocate_ui_with_layout` / `scope` 在结束时会执行 `advance_cursor_after_rect(child_ui.min_rect())`（按子控件实际宽度推进父游标），Slider 的 `DragValue` 也按当前字符串宽度自适应。修复新增 `with_fixed_rect`（先在父 UI `allocate_space` 按固定尺寸推进游标，再用 `UiBuilder.max_rect` + `new_child` 在固定矩形内绘制，不二次推进父游标）与 `fixed_text_label`（Truncate 不折行）。`stepped_slider` / `_i32` / `_usize` 的数值框外槽宽度按量程端点一次性算定；不透明度、行距、字距、描边、变形幅度、羽化、缩放、选区变换、液化大小/力度等动态数值标签全部改定宽槽。不改任何按钮/滑块相对顺序，数值与滑块 thumb 仍当帧跟手。
- 图库直接导出：原卡片「导出」按钮先调用 `open_gallery_doc` 打开文档进入编辑器，再弹 `export_open`（Android SAF 回传后还会 `return_to_gallery`）。现改为 `start_gallery_export`：只记录 `gallery_export_doc` 目标存档路径/名字、设置文件名并打开导出弹窗，`screen` 保持 `Gallery`，`gallery_ui` 分支在弹窗下绘制全屏 Middle 级遮罩并调用 `export_window`。用户确认格式并选好保存位置后（本地即时路径与 Android SAF kind=2 异步回传均覆盖），`do_export_gallery_file` 才读取该 `.psdx` 用 `import_psdx_compact` 解码到独立的临时 `PSTouchApp`（复用从正常导入抽取的 `set_layers_from_psdx`），通过 RAII `RestoreDocSize` 临时设定并保证恢复全局画布宽高，PNG/PSD/PSDX 编码导出语义与打开文档后导出完全一致（内部非 content:// 的 PSDX 仍走流式原子写）。导出过程不改动 `self.layers`、当前文档名、撤销栈或全局 `doc_w/h` 的后续状态；弹窗关闭/取消会同步清理 `gallery_export_doc`，失败保留弹窗供重试。
- 验证：`numeric_slider_labels_and_value_boxes_keep_fixed_geometry_across_digit_counts`（0/1/9/42/100 下后续控件 x 坐标完全不变）、`gallery_direct_export_opens_dialog_without_opening_doc_and_exports_exact_files`（不切屏幕不替换文档名/图层/全局画布尺寸，PNG 与存档合成像素逐字节一致，PSD 8BPS 合法、PSDX 重开 2 层尺寸正确），连同窄屏与图层/文字栏布局共 19 项、导入导出与 PSDX 回归全部通过。

### 8.13 手机「浏览」模式（防默认仿制图章误触）与双色渐变（已完成实现与测试，按用户要求暂不打包）

- 背景与铁律遵守：默认 `main_tool=0`（仿制图章）导致打开文档一指碰屏即仿制/误设源点。新增独立 `browse_mode`（默认 `App::new()` 为 false，但 `reset_doc_state()` 换/开/新建文档统一进入浏览，`return_to_gallery()` 退出回 false）。原 4 个工具组槽位、`tool_picker` 行序与位置、双指 PanZoom/三指重置手势全部未改；常规底栏只在右侧原「图层」按钮的左侧（`right_to_left` 布局中放在 `layer_button` 之后，图层按钮锚定右缘位置不变）新增「浏览」按钮；浏览态下底部整体替换为同区域 `browse_bar`，点「工具」按钮或原入口即原样恢复，不新增一层叠高占用屏幕。
- 浏览手势与状态机：新增 `Gesture::Browse { id, start, last, moved }`。单指按下只建 `TouchTxn::None`（绝不进入落笔/仿制事务），移动超过 12pt 后单指拖动直接累加 `canvas_pan` 平移画布；双指落下由原有 `n==2` 分支直接接管进入 `PanZoom`；抬指时若 `phase==End && !moved` 调 `browse_pick_at` 轻点点选。文字编辑（`open_text_editor_layer`，抽取自原菜单「文本」对文字层的同一初始化逻辑）与移动/变换（`transform_enter` 完整撤销+应用/取消条）都必须点浏览栏明确按钮，执行前先 `exit_browse_mode`。
- 浏览底栏布局（窄屏 320/360/412 测试不越界）：行1 `[工具]` + 固定槽宽 Truncate 的「当前：图层名」标签 + `[上一层]` `[下一层]`；行2 四等宽按钮 `[编辑文字]`（仅文字层 enabled）`[移动/变换]` `[独显此层]` `[居中看此层]`。
- 点选命中与层栈切换：`browse_visible_layers_at` 按文档像素 alpha（`layer_sample_pixel` 快路径）从上到下（layers 索引大→小）收集实际可见层；剪贴层额外要求其下方最近非剪贴可见基底在该点 alpha 足够才可见（被基底裁掉的剪贴像素不会被误点中）。`browse_candidates` 缓存该锚点的顶→底可见栈，「上一层/下一层」优先在重叠候选栈内循环，候选不足时退化为全局相邻可见层并提示到头。选中层变化自动刷新 `browse_frame` 定位框（在图层面板点任意图层名同样自动亮框），定位框由黑衬线+青色 2pt 外框+四角方块+框角标层名组成，纯 painter 绘制，不进 `self.transform`、不改像素、不压撤销。`browse_center_selected` 按 bbox 一次性居中缩放镜头，不改图层。
- 独显此层（替代真的“置顶改图层顺序”以保证像素安全）：`compute_browse_solo_rgba` 用独立 `LayerBandMeta` 副本（非保留层 `visible=false, skip=true`；保留层强制可见；剪贴层保留自身与最近基底）调 `composite_stack_lazy` 合成独立纹理 `browse_solo_tex`，叠加在棋盘格上优先于 `doc_tex`/GPU 原生纹理显示。完全不写 `Layer.visible`、不改图层顺序、不压撤销、不写 `doc_buf`，`compute_full_composite_now()` 及 PSD/PSDX 保存导出结果与无独显逐字节一致；切层时开着独显会自动独显新层（配合上一层/下一层可像翻牌一样逐层看同大小重叠层）；切显隐经 `mark_composite_dirty` 自动标脏 `browse_solo_dirty` 同步刷新。
- 双色渐变：新增 `grad_end_color`（默认亮蓝）与 `grad_two_color`（默认 false 保持原「单色→透明」习惯）。`grad_bar` 增加「单色渐隐 / 双色」切换按钮与「起点色 / 终点色」色板（horizontal_wrapped 自动换行）；`apply_gradient` 在双色模式下对 RGB 与 alpha 分别按 `t` 线性插值后按原 source-over 公式写入当前层并清 strokes 记撤销，支持一键把新图层拉成双色渐变再配合「剪贴到下方」实现渐变彩字。
- 验证：新增 4 项测试（浏览单指平移不设图章源点/不压撤销不改像素、轻点选最上层、重叠栈循环上下层；基底外剪贴像素不可选中、独显与导出互不影响且不写 visible、隐藏层可独显；320/360/412 宽浏览栏渲染与非文字层拒开文字面板；双色渐变两端与中点颜色插值及原单色渐隐在新透明层上的 alpha 行为），连同触摸/手势/撤销/窄屏 290 项、导入/PSD/PSDX/图层面板/导出/重置 90 项全部通过。**尚未交叉编译 APK/ZIP，等用户通知统一打包**。

### 8.14 画布大小（Canvas Size）、图层面板拓宽、多选图层一起移动/独立变换与常驻组文件夹（已完成实现与测试，暂不打包）

- 画布大小 vs 图像大小：原「调整大小」是选区缩放、「图像大小」是全文档像素重采样（`op_image_size`），均保持原位不动。在「更多（More）」菜单组末尾新增「画布大小」入口（前面所有项行列位置不变），模态管线与 `imgsz_open` 同规格挂接（`cnvsz_open`）。窗口支持宽/高定宽数值滑块、「相对增减」开关（可正负增减）、9 宫格定位锚点（默认居中，控制原图在新框固定的一角）、快捷留白与「显示全部（Reveal All）」。`apply_canvas_window(nw, nh, ox, oy)` 映射旧像素坐标 `(x,y) → (x+ox, y+oy)`：先在旧 `doc_w/h` 下取 `rasterize_layer_ext` 全量像素并仅平移 `ExtBuf.x0/y0`（**零重采样**），再 `set_doc_size` 后用 `commit_ext` 按新画布写回 `baked` 与界外 `ext`；选区整数平移裁剪，文字层 `TextAttrs.pos` 同步加 `(ox, oy)`。缩小画布只裁取景窗，推到画布外的像素进 `ext` 继续保留；整次走一次 `capture` + `push_undo("画布大小", before)`（快照含 `doc_size`，一步撤销完整还原画布尺寸、图层像素与选区）。
- PSD / PSDX 同步与画布外像素保存加固：既有 `layer_tight_pixels`（PSD tight 导出）与 `psdx_tight_cow`（内部 `.psdx` 保存）在图层有 `baked` 时只截画布内像素，会导致缩小画布后画布外部分存盘丢失。已为两者补充分支：`layer.ext.is_some()`（无 FX 的 PSD tight）时基于 `rasterize_layer_ext` 计算含负坐标/超画布范围的非透明紧包围盒并导出；PSDX 导入既有 `packed` 路径原生支持负坐标，PSD 头与各层 bbox 也天然支持，无需新增格式字段。新建图层组归属走既有 `group_path`（PSD 导出真文件夹、PSDX 写 `PsdxGroupTag`）；多选勾选属会话内临时状态不写入文件（同电脑版 PS 的临时多选）。
- 图层面板拓宽与防穿透：统一 `layer_panel_width()`（默认 `110*s`，拓宽 `230*s` 且窄屏限幅，`over_layer_panel` 与 `modal_shields` 的 `panel_left` 全部改用它，杜绝拓宽后点面板延伸区穿透落笔）。原底部「◐属性 / ⊕添加」与右上「✖」位置完全不动：顶部新增工具行画在原关闭按钮下方（`⇔ 拓宽`、`☑ 多选`），多选时下方加勾选计数与 2×2 操作条（一起移动 / 一起变换 / 放进新组 / 移出组）。宽面板行布局改为「眼睛 + 靠左缩略图 + 图层名称（按剩余宽度截断）」，窄面板保持原缩略图居中习惯；多选勾选角标画在缩略图左上角，不挤压行宽。
- 常驻组头与层级缩进（按用户指定对齐规则）：`build_panel_rows` 纯虚拟显示行映射（绝不往 `self.layers` 插伪行，图层索引与撤销不变），不再只为折叠组出头。最外层组头 `depth=0` 与无组普通图层 `depth=0` **左缘对齐**（`ind = depth.min(5) * 14*s`），组内图层 `depth=1` 向右缩进一级，嵌套子组组头在父组内 `depth=1`、子组内图层 `depth=2` 层层递进，左侧配组色竖线。组头左侧小三角（`▸/▾`）折叠/展开；点组头主体自动开启多选并勾选该组全部成员，一键整组移动/变换。有组头行或多选态时禁用原长按拖拽排序（沿用原折叠组禁拖保险策略，避免跨组拖乱组归属与组树拆段）。成组统一赋 `group_path = vec![新 GroupTag]` 且固定 `pass_through=true, opacity=255`（合成只隔离 `!pass_through` 组，故**放进组前后画面像素零变化**），不重排图层顺序（遮挡零变化）；`layer_content_eq` 补入 `group_path` 比较，确保成组/移出组正常压入撤销栈可一步还原。
- 多选一起移动与逐层独立变换（对标 PS 多选自由变换 + Pixelorama `_get_affected_cels` / 多 cel 独立变换）：独立 `MultiSession`（不复用也不影响单层 `Transform`），目标为 `selected_layers` 去重升序（自底向顶，保持绘制顺序）且排除调整层。进入时一次性 `capture` 快照，按联合内容包围盒（各层非透明 bbox 并集，有选区取交集）从各层挖取 `buf` 并把 remain 写回图层（底图只重建一次）；会话期间画布只用各层独立纹理按同一矩阵画 egui Mesh 逐层叠加预览，**不做每帧整图重排与全图 GPU 重传**，跟手零重采样。单指手势走 `Gesture::MultiSess`（不落入画笔/仿制/浏览点选），角手柄热区半径随联合框短边自适应（扁框内拖动一律平移，避免热区吞掉移动；精确缩放旋转用底栏滑块），双指仍可走原 `PanZoom` 缩放画布。点「应用」：移动模式对各层 `full` 纯整数平移 `x0/y0` 写回（同步文字 `pos`）；变换模式以联合框中心旋转缩放矩阵对**每一层各自的像素**做双线性逆映射 + src-over（有选区用与单层一致的 `alpha_add_rgba` 互补还原）独立写回，文字层同步变换锚点并按比例调字号，**绝不先合并图层再变换**（半透明叠层不串色）。点「取消」或无实际变化直接 `restore(before)` 完全还原；有效变更只压一条 `push_undo` 撤销记录。多选会话激活时底栏整体切换为 `multi_session_bar`（位于 `browse_bar` 分支之前，浏览模式下同样可用）。
- 验证：新增 5 项测试（画布锚点偏移/居中扩画布像素零缩放与撤销/缩小保留负坐标 ext/`psdx_tight_cow` 与 `layer_tight_pixels` 负坐标输出/真实 PSD 与 PSDX 含画布外像素导出重导入/显示全部精确落位；多选移动真实 `on_touch` 单指拖动只移勾选层且未选层不动、一条撤销还原；多选缩放+旋转变换保持层数与 alpha 独立且取消/撤销精确复原；成组 PassThrough 前后合成像素逐字节一致、`group_path` 撤销、组头 depth=0 与无组对齐/组内 depth=1/嵌套子组 depth=2 行映射、PSDX 组归属往返；面板默认 110/拓宽 230 宽度与 `over_layer_panel` 命中及窄屏 360 下三种模式完整渲染冒烟）。窄屏回归模块 27 项、触摸 265 项、PSDX 8 项、PSD 13 项、图层面板 5 项、撤销 46 项全部串行通过。**按约定暂不交叉编译出 APK，连同 8.13 一起等用户通知「打包」再统一出包**。

### 8.15 图层面板顶栏紧凑化（拓宽移至✖左侧）与整组合并（已完成实现与测试，暂不打包）

- 顶栏重排：新增统一几何 `layer_panel_top_rects(panel, wide, s)`，关闭按钮 ✖ 由 `56×44*s` 缩小为约 `27.5~34×32*s`，「拓宽/收回」固定在 ✖ **正左侧**紧贴排列，「多选」占该行剩余左侧宽度；三者同处一行，删除原先位于 ✖ 下方的独立开关行（`top_row_h`），列表起点改为 `panel.top()+32*s`（多选操作区仅开启多选时向下延伸），✖ 与顶栏不再遮挡或下压首行图层内容。底部「◐属性 / ⊕添加」位置不动。
- 整组合并（PS「合并组」）：组头右侧新增「合并」小按钮（`merge_group_layers(gid)`），多选操作区也新增整行「合并勾选层（合成一张，可撤销）」（`merge_selected_layers` → 共用 `merge_indices_into_layer`）。规则：只把目标中**可见且非调整层**用 `rasterize_layer_ext` + `merge_layers_ext` 合成一个含画布外像素的普通图层，插回原组最底成员位置（`insert_at = vis[0]`）；**隐藏图层和调整图层保留原样与组归属**；整组可见成员全部合并后该组自然消失，嵌套子组合并后新层保留父组 `group_path`（取合并组 tag 之前的祖先前缀）；多选合并保留各层公共组路径前缀。剪贴保险：重排后若保留层原本的剪贴基底已被合并移除，则解除其悬空 `clipped`，避免错绑新邻层。清理已不存在的 `collapsed_groups` 折叠残留，整次操作一次 `capture` + 一条 `push_undo`（「合并图层组」/「合并图层」），可一步撤销完整还原各原图层。文字层合并后按 PS 合并组语义栅格化为像素。
- 验证：新增 `merge_group_combines_visible_keeps_hidden_nested_and_undo`（可见合并、隐藏保留且组归属保留、合并前后合成像素 max_diff≤1、一步撤销恢复 4 层、嵌套子组合并保留父组）与 `layer_panel_top_row_places_widen_left_of_smaller_close`（窄/宽面板下拓宽紧贴 ✖ 左侧、✖ 宽度缩小、按钮互不重叠且列表起点在顶栏下方）通过；`layer_panel_` 6 项、撤销回归 48 项串行全部通过。未打包。

### 8.16 图片置入对齐电脑版 PS 官方规则（小图不放大 + 自动变换框 + PNG 透明保留，暂不打包）

- 规则对齐：原先 `fit_rgba_to_doc` 的 `scale = min(doc_w/w, doc_h/h)` 未封顶，导致小图（如 100×100 图标放进 2000×2000 画布）被强行放大铺满画布，与电脑版 PS「置入嵌入对象」官方规则（大图缩小适配、小图保持 100% 原像素、居中、不改画布）不符。现改为 `scale = min(..., 1.0)`：小图严格 100% 原像素 Lanczos 不触发 resize、逐像素 RGBA 原样拷贝居中；大图仍等比 contain 缩小居中；画布尺寸保持不变。
- 自动进入变换框：`do_import_bytes` 普通位图分支在 `capture()` 之后清除当前 `selection`（避免 `transform_enter` 按旧选区交集只取出一部分新图，且撤销「导入图片」时原选区随快照恢复），插入图层并压入「导入图片」撤销后调用既有 `transform_enter()` 对整张新图层自动弹出变换四方框（浏览模式下变换底栏与变换触摸本就优先于 browse_bar/browse 手势），用户可直接单指拖动位置、拖角或底栏缩放旋转后点 ✔ 应用；若已有 quick_mask / transform / sel_transform 冲突则只导入不强行进框。取消变换只把图像退回导入位置，不删新层。
- PNG 透明链路核实：解码 `import_bitmap` 使用 `img.to_rgba8()` 保留 alpha；`fit_rgba_to_doc` 在 1:1 时逐字节拷贝 RGBA（含全透明像素与半透明 alpha）；`transform_enter` 按非透明像素 bbox 提取；`transform_finish` 无选区时走标准 src-over 半透明合成写回扩展缓冲（画布外也保留），不会把 PNG 透明底填成实色。新增 2 项测试覆盖小图 1:1 原像素居中及透明字节不变、大图 contain 尺寸、真实编码半透明 PNG 经 `do_import_bytes` 后自动进入 6×5 原尺寸变换框且平移应用后图层缓冲仍保留 alpha≈120 半透明像素与透明区；导入回归 20 项、transform 相关回归全部串行通过。未打包。

### 8.17 跨文档通用「素材库」（导出图层/多选/整组为素材 + 从素材库导入，暂不打包）

- 调研对照：Photoshop「库（Libraries）」强调持久化与跨文档复用；GIMP「命名缓冲区（Copy Named / Paste Named）」提供全局缓冲池按名粘贴，但其命名缓冲区默认不跨会话保留；Krita「资源包（.bundle）」采用自包含包结构管理资源。本实现结合三者：以**持久化目录**（`pstouch_io::materials_dir()`：优先 `PSTOUCH_MATERIALS_DIR` 环境变量，默认 `docs_dir()/materials`）存每份素材为一个**自包含 `.psdx` 文件**，直接复用现有 PSDX 多图层容器与 `THMB` 缩略图块，不发明新格式、不丢透明与图层结构。
- 入口：`add_layer_window`（加号弹窗）在原「照片图层 / 空白图层 / 复制图层 / 选区图层」之后、「完成」之前新增「导出到素材库」（action 6）与「从素材库导入」（action 7），原按钮顺序与底部属性/添加位置不动。目标解析 `material_export_targets()`：有 `selected_layers`（多选勾选或点组头选中整组）则取其去重升序集合，否则取 `current_layer`；跳过调整图层（非独立像素素材）。默认命名：同组取「组名 素材」、单层取图层名、否则「组合素材」，重名自动追加 `_2` 不覆盖旧素材。
- 导出与坐标归一化：`save_material_to_library` 对每个目标层调用 `psdx_tight_cow` 取紧包围盒 RGBA（含透明 alpha、ext 画布外像素），求并集 `(ux0,uy0,uw,uh)` 后把所有图层坐标归一化为相对素材左上角的非负坐标（避免 PSDX 写入器把负坐标部分裁到画布外），文字 `TextLayerData.anchor` 同步减 `(ux0,uy0)`；用 `blend_ext_onto` 在透明底上合成素材预览传给 `export_psdx_compact` 生成内嵌 THMB 与全部层数据（含 name/opacity/visible/blend/fx/groups/text/clipped）。写盘采用同目录 `.tmp_` 临时文件后 `rename` 原子替换，防半截损坏文件。
- 素材库窗口与列表性能：`pstouch_io::psdx_thumb_from_file` 用 `File` 顺序读取 24 字节头 + 块头，找到第一个 `THMB` 即返回，不解压任何图层像素，返回 `(素材w,素材h,80×60 RGBA 白底衬底缩略图)`；列表按文件修改时间新→旧排序。`material_lib_window`（`material_lib_open`）提供选中素材预览图与尺寸、列表单击选中/双击直接导入、重命名输入框+「改名」（`fs::rename` 并处理重名）、「✔ 导入」「删除」「关闭」（删除只删素材库文件，不影响已导入到各文档的图层）。
- 导入逻辑 `import_material_from_path`：解析素材 PSDX，按目标当前画布计算居中偏移 `dx=(doc_w-mw)/2, dy=(doc_h-mh)/2`；逐层构建真实 `Layer`（`packed` 用偏移后的 `ExtBuf` 小包围盒存储，不分配整块目标画布 RGBA，保留原始相对位置、组路径、透明度、混合、FX、文字属性并把文字 `anchor` 加 `(dx,dy)`；剪贴仅在与前一层同素材相邻时保留 `clipped`），统一插到当前层上方。整次一次 `capture`（在清选区之前）+ 一条 `push_undo("导入素材", before)`，一步撤销完整移除导入的所有层并恢复原选区。单层素材导入后自动 `transform_enter()` 弹变换框方便直接摆位；多层素材保留分层与组结构，配合既有「一起移动/一起变换」。导入结果即普通图层，自然兼容 PSD 与 PSDX 保存导出。
- 模态管线：`material_lib_open` 接入 `App::new` 初始化、`reset_doc_state`、`close_top_modal`（返回键优先关）、`any_modal_open`、`dismiss_modeless_popups`/遮罩关闭、`close_stack_top`（编号 13）、`modal_shields` 栈顶与压暗及主 UI 渲染调用，防穿透落笔与返回键行为同其它模态窗口一致。
- 验证：新增 `material_library_cross_doc_roundtrip_preserves_alpha_group_and_undo`（使用独立临时目录环境变量隔离，2 层带组与半透明 alpha 的素材导出后 THMB 尺寸 38×28 精确，换到 400×300 文档导入后居中、相对间距 30/20 不变、组归属保留、半透明 alpha≈120 保留、一步撤销恢复单层；改名/删除文件闭环通过），并清理了测试代码中叠放的重复 `#[test]` 属性使该测试仅登记 1 次；窄屏回归 35 项、PSDX 8 项、图层面板 6 项串行全部通过。未打包。

### 8.18 组头眼睛与多选批量显隐/独显（对齐 PS/Krita/GIMP 的组显隐语义，暂不打包）

- 显隐模型分层（借鉴 PS「组眼睛不篡改子层自身显隐」与 GIMP「组内被动隐藏标记」）：`l.visible` 只表示**图层自身眼睛状态**，组文件夹眼睛存 `group_path` 中对应 `GroupTag.visible`（同一 gid 的所有成员祖先 tag 同步修改）；新增统一有效可见性 `layer_eff_visible(l) = l.visible && 所有祖先组 g.visible`。CPU 常规/低清交互/懒分带合成（含 FX 跳过判断）、`pstouch_gpu::flatten_cpu_stack`、浏览模式点选与上下层循环、合并可见/拼合、合并勾选/组内可合并计数以及调整层导出烘焙均改用 `layer_eff_visible`；PSD 导出的子层记录仍写自身 `visible`、文件夹记录写 `GroupTag.visible`（原生 PSD 分层结构，文件内嵌合成预览由已按有效可见性生成的 `doc_buf`/`compute_full_composite_now` 提供）。
- 组头眼睛与折叠分工：组头左侧第一格新增与图层行同缩进起点的眼睛（`◉` 蓝亮 / `◯` 灰），点击调 `set_group_visible(gid, next_vis)` 整组切换**含嵌套子组全部成员**的有效显隐；重新显示后，组内原本单独隐藏的图层仍保持隐藏、原本单独关闭的内层子组也保持关闭。折叠三角 `▾/▸` 紧挪到眼睛右侧（宽 `22s`），继续只管面板列表展开/收起、不改画布显隐；右侧「合并」（窄面板紧凑显示「并」）与「点组头主体选中整组并进入多选」习惯不变，组头与无组图层左缘对齐规则保持。子层自身 `visible=true` 但因祖先组隐藏而未显示时，图层行眼睛上叠画橙色斜杠提示「受组影响」。底部原容易被误认成纯标签的 `📁 组名` 按钮改明确文案「隐藏本组 / 显示本组」，并改调 `set_group_visible`（顺带修掉旧实现只看 `group_path.last()` 导致嵌套成员漏切、直接覆盖子层 `l.visible` 导致恢复时把原本隐藏层全点亮的问题）。
- 撤销扩展：`LayerProps` 增加 `group_path` 字段，`capture_props`/`apply_props` 同步读写组祖先链，`push_props_undo` 的 Props 快照判等与恢复因此完整覆盖组可见性变更；`set_group_visible` 只捕获含该 gid 的成员层属性索引并只压**一条**撤销（`push_props_undo(..., false)` 不合并滑块连续拖动）。`reset_doc_state` 同步清空多选勾选与独显备份，避免跨文档串状态。
- 多选区扩展（仅 `layer_multi_select=true` 时显示，原「一起移动/一起变换/放进新组/移出组/合并勾选层」按钮位置语义保留，多选操作区高 `multi_h` 由 `146s` 增至 `206s`，列表起点同步下移且底部原属性/添加按钮不动）：合并行下新增一行三等分短文案「显示 / 隐藏 / 独显」（窄 `110s` 面板也不溢出；窄屏合并行标签精简为「合并勾选层」），再下一行二等分「全选图层 / 清空勾选」。
  - **显示勾选 / 隐藏勾选**（`multi_set_selected_visible`）：显示勾选时把勾选层自身 `visible=true`，并同步点亮其所有祖先组 tag（确保画布上真的出现，未勾选的兄弟组若自身组 tag 关闭则不受影响）；隐藏勾选只改勾选层自身 `visible=false` 不误伤同组兄弟层。每次操作只压一条撤销。
  - **独显 / 恢复**（`toggle_multi_solo`，触屏替代 PS 的 Alt+点眼睛）：无独显备份时记录全部层 `(l.visible, group_path)` 快照（`vis_solo_backup`），临时把未勾选层自身 `visible=false` 并点亮勾选层的祖先组（不强行改勾选层自身的 `visible`）；第三钮变「恢复」，再点完整还原所有层显隐与组 tag，该操作本身也可通过普通「撤销」一步回退。手动切单层眼睛、整组眼睛或批量显示/隐藏会清除旧独显备份，避免过期快照覆盖新手动状态。
  - **全选图层 / 清空勾选**：分别把 `selected_layers` 设为全部合法图层索引或清空，方便随后一键批量显隐/移动/导出素材。
- PSD 导入保留「子层自身显隐」：`crates/io/src/psd.rs` 的 `Imported` 新增平行向量 `layer_self_visible`（记录每层 `rec.is_visible()` 自身标志），`Shape.visible` 维持原 `rec.is_visible() && group_visible` 不变以兼容桌面端等不读 GroupTag 的旧调用方；`pstouch_io::import_psd` 改用 `layer_self_visible` 填 `ImportedLayer.visible`，`nl.group_path` 的 `GroupTag.visible` 仍由 PSD 文件夹记录写入。这样 PSD 隐藏组重开后，打开组眼睛即可恢复子层各自原显隐；PSDX 的 `PsdxLayerMeta.visible`（自身）与 `PsdxGroupTag.visible`（组）原本分字段存储，天然一致。
- 验证：新增 5 项测试全部通过——`group_eye_hides_nested_keeps_child_flags_and_undo_redo`（嵌套整组隐藏不改子层自身 flag、合成像素消失、撤销/重做、重开后原子隐藏层仍隐藏、内外组独立记忆）；`multi_visibility_solo_restore_and_undo_work`（显示勾选连带打开隐藏祖先组且可撤销、隐藏勾选不伤同组未选层、独显/恢复与独显撤销完整还原）；`psd_hidden_group_roundtrip_keeps_child_self_visible_and_group_flag`（PSD 导出重导入后 A 自身可见/组不可见、B 自身仍隐藏，同时 `Shape.visible` 旧语义不变）；`group_head_eye_and_multi_vis_buttons_render_and_click_in_narrow_panel`（窄面板渲染全部新文案与按钮、模拟真实指针点击组头眼睛两次与独显/恢复、全选/清空闭环、新增行不压列表区、宽面板渲染冒烟）；GPU 侧 `flatten_skips_group_hidden_layers_even_when_layer_own_visible`。回归：`layer_panel` 6 项、`group` 55 项、`merge` 40 项、`undo` 50 项、`psd` 14 项、`psdx` 8 项、`transform` 46 项、`composite` 8 项、`pstouch_gpu` 4 项、`tracedraw-io --lib psd` 20 项全部串行通过。**按约定未交叉编译 APK，等用户通知「打包」统一出包**。

### 8.19 第二批批量工具（复制/删除/属性/对齐分布/组内顺序，按用户要求不含批量重命名，暂不打包）

- 入口与布局约束：只在多选操作区**原全部按钮末尾**（「全选图层 / 清空勾选」下方）追加一行「更多批量 ▾」（窄面板短标签、宽面板「更多批量：复制 / 属性 / 对齐 / 排序 ▾」），点击打开独立弹窗 `batch_more_window`，避免在面板顶部堆叠十几颗按钮把图层列表挤没；`multi_h` 由 `206s` 增至 `238s`，`list_top` 同步下移，原「多选/拓宽/✖」顶栏、原多选按钮位置与底部属性/添加按钮均不变。弹窗内中部功能走自适应高度 `ScrollArea`，底部「完成（返回图层列表）」固定在滚动区外常显；已接入 `any_modal_open`、系统返回/关闭栈（`close_stack_top(14)`）、`reset_doc_state` 和画布遮罩（独显打开弹窗时优先于图层面板遮罩，`Order::Foreground` 盖于上方）。
- **批量复制勾选层**（`multi_duplicate_selected`，对齐 PS 原位复制图层）：先固定源层 `sources` 快照再逐个插回各原层正上方（测试阶段修掉连续插入导致后一个源下标被前一副本挤占、误复制副本的真实 bug），完整克隆文字、像素、`packed`/`ext` 画布外像素、不透明度、混合模式、剪贴、FX 与 `group_path`；副本名「原名 副本」，清掉缩略图/光栅缓存后重建；勾选自动切到副本集合。每次只压一条 Full 撤销（含 `next_layer_id` 回退）。
- **批量删除勾选层**（`multi_delete_selected`，UI 两步确认）：第一下点「删除勾选层」变红提示「再点一次确认删除 N 层」，第二下才执行；与单层删除一致强制**至少保留 1 层**（全选删除直接拒绝并提示）。删除后 `current_layer` 落在原当前层之后最近存活层，`selected_layers` 清空；一次操作只压一条 Full 撤销。
- **批量不透明度 / 混合模式**（`apply_multi_props`）：滑条（0..=100%）与 26 种混合模式下拉即时应用到全部勾选层（对齐 PS 多选统一改属性），连续滑条变化通过 `push_props_undo(..., coalesce=true)` 合并成**一条**轻量 `LayerProps` 撤销（不改像素数据）。
- **对齐 / 等距分布**（`align_selected_layers`）：左/水平居中/右、顶/垂直居中/底六向对齐 + 水平/垂直按中心等距（需 ≥3 个非空非调整图层；对齐需 ≥2）。参考框对齐官方 PS「Layer→Align」：**有活动选区取选区非零像素包围盒，否则取勾选内容非透明联合包围盒**；分布以首尾中心不动、中间中心均匀插值计算整数位移。位移复用纯整数 `translate_layer_pixels`（平移 `ExtBuf.x0/y0` 与文字 `attrs.pos`，`commit_ext` 不缩放不重采样，画布外像素完整保留）。调整图层与全透明空层自动跳过并给提示。
- **叠放顺序微调**（`reorder_selected_layers`）：上移一层 / 下移一层（选中连续块整体越过相邻未选层一格）、组内置顶 / 组内置底（保持选中项相互相对顺序）。安全约束：仅允许勾选的图层**同属一个精确 `group_path` 组链**（同为无组也算同一组链），并只在该组链的连续索引槽位区间内做排列置换——任何情况下都不会跨组移动、不会把同一个 PSD 组拆成两段；跨组勾选给出明确提示且不产生撤销。`current_layer` 与 `selected_layers` 随置换表精确重映射，一次操作一条撤销；以上复制/删除/排序等结构变更均清除可能过期的 `vis_solo_backup` 防长度错位。
- 验证：新增 `batch_tools_tests` 3 项全部通过——`batch_duplicate_and_delete_keep_attrs_min_one_and_undo`（连续多源副本不串源、继承 alpha/blend/clipped/group_path、一步撤销与重做、全选拒绝删光与删至 1 层后撤销恢复）；`batch_props_coalesce_align_distribute_and_group_safe_order`（属性合并一条撤销、联合框与选区参考对齐、中心等距坐标精确、同组排序与跨组拒绝保护组连续）；`more_batch_entry_renders_and_opens_modal_without_rename_button`（窄 `110s` 面板渲染并真实点击「更多批量 ▾」打开窗口、多帧渲染关键按钮、无「批量重命名」按钮、编号 14 关闭栈复位）。回归串行 0 失败：`group_visibility_tests` 4、`layer_panel` 6、`group` 56、`merge` 40、`undo` 51、`psd` 14、`psdx` 8、`transform` 46、`modal` 3、`multi_session` 2、`tracedraw-io --lib psd` 20 项。未执行 `git commit/push/reset`，**未打包 APK**。

## 8.20 浏览独显忽略剪贴蒙版与 APK 体积差异核查

- **独显此层显示完整原图**：`compute_browse_solo_rgba` 原先对剪贴层额外 `keep` 基底索引并把 `LayerBandMeta.clipped` 原样传给合成器，导致彩色渐变剪贴层在「独显此层」下仍被下方文字基底 alpha 裁切（只能看到文字轮廓内部分）。现改为 `keep` 仅保留当前目标层，且所有 meta 的 `clipped` 传 `false`（`skip` 仍按 `!kept` 跳过其他层），独显层直接按自身完整像素范围、`alpha` 与 `blend` 混合到透明底——与变换状态下看到的整张原图一致。只影响浏览模式的显示纹理，不修改 `Layer.clipped`、`Layer.visible`，不触碰选区/撤销栈，正式合成与导出完全不变。
- 测试：更新 `browse_clipping_hit_and_solo_is_display_only_and_export_safe`，断言基底外的像素在独显时也输出完整 `[255,0,0,255]` 且目标层 `clipped=true` 保持不变；`browse_clipping`、`browse_mode`、`clipping`、`transform`（46 项）回归全部通过。
- **上次 80M 与本次 72M 差异核查**：两份外层 zip 均为 `method=0`（STORE 未压缩）；差异来自内部 APK 从 83,883,920 B 降至 74,942,352 B。APK 内模型与其他 `.so` 完全相同，仅 `libtracedraw.so` 压缩后从 44.09 MB 降至 35.56 MB：其 `.rodata` 中内嵌的 `NotoSansSC-subset.ttf`（11,147,548 B ≈ 10.63 MiB）在旧包中被放置了两份完整副本，新包经 ThinLTO 常量合并只保留一份（已用文件头指纹验证新包仍完整含有一份字体），`.text` 代码段未缩小。属于编译器去重收益，非功能/字体缺失或压缩方式变化。

## 8.21 剪贴图层变换预览默认对齐官方遮罩显示并支持一键切换

- **调研依据**：Adobe 剪贴蒙版官方说明「剪贴图层的内容仅在基底图层的内容中可见」，自由变换实践规则为「移动或自由变换上层图层，内容始终被约束在基底轮廓内」；Krita 对应的「继承透明度（Inherit alpha）」同样以同组下方图层 alpha 限制显示范围，并在 5.0 提供 Transform Tool 的 in-stack preview（在图层栈原位预览）选项。即官方/开源默认都是在栈内按遮罩关系预览，把整张未遮罩图直接浮在最上面属于另一种辅助对齐视图。
- **默认行为**：`transform_show_full` 默认 `false`，每次 `transform_enter` 重置为 `false`。仅当当前图层 `clipped=true` 且 `!transform_show_full` 时，浮动预览改走 `compute_transform_masked_preview()` + `transform_mask_tex`：把变换四角逆映射（复用 `tri_contains` / `inv_affine` / `bilinear_sample`）到画布可见像素范围，采样未裁切 `t.buf` 后**乘以固定文档坐标下的基底 alpha**（基底取 `browse_base_index`，与正式合成一致；无有效基底时不裁），生成贴回画布对应文档矩形的 RGBA 纹理。遮罩固定在画布基底轮廓上，移动/缩放渐变时看到的是「在文字轮廓里变换填充图」；非剪贴图层仍走原四角 Mesh 路径，性能与外观零变化。
- **底栏切换按钮**：`transform_bar` 在原有「－ ＋ 1:1 应用 取消 更多」主行与「更多」菜单之后**追加独立一行**，仅剪贴图层变换时显示；按钮文案「预览：按遮罩（官方默认）」↔「预览：完整原图（点按切回遮罩）」，点击只翻转 `transform_show_full` 并置 `transform_tex_dirty`，原按钮位置尺寸不变，非剪贴图层底栏完全不变。变换框线、手柄与触摸手势两种预览下完全一致；应用/取消写回与撤销逻辑不变。
- 验证：新增 `clipped_transform_defaults_to_base_mask_and_bottom_button_toggles_full`（默认轮廓内红、轮廓外 alpha=0；`dx=-5` 后遮罩仍固定在基底不溢出；真实指针点击切换按钮往返切换并更新文案；取消变换像素/clipped 无损恢复；非剪贴层无新按钮且原按钮齐全）；`transform`、`clipping`、`group_visibility_tests`、`batch_tools_tests` 回归全部通过。**按约定未打包 APK**。

## 8.22 图层面板窄态去多选、宽态加宽、30·s 瘦状态条与竖排批量菜单、列表滑动解耦

- **窄面板（未拓宽，`110·s`）**：顶栏改为 `[图层（纯文字标识，无点击）｜ 拓宽（宽 52·s）｜ ✖（宽 26·s）]`，彻底不绘制也不注册多选热区；窄组头中间改画金色小文件夹图标避免与右侧「并」重叠；窄态点组名主体只把该组顶层成员设为 `current_layer`，不再自动进入多选。宽态开着多选/菜单时点「收回」，自动退出多选、清空 `selected_layers` 并关闭菜单；`layer_panel` 顶部对窄态多选做防御性清理。
- **宽面板加宽**：`layer_panel_width` 宽态由 230·s/62% 改为 `min(300·s, 画布可视宽×72%)`（下限不低于 110·s），`over_layer_panel` 防穿透矩形共用同一宽度。未开多选时列表上方仍只有 32·s 顶栏，净高约 5.8 个图层行。
- **多选瘦状态条（30·s，替代原 238·s 按钮堆）**：左侧 `已勾 N 层`，右侧 `[全选] [清空] [批量 ▾]`（全选/清空直接执行，可撤销/不影响原逻辑）。列表上方总占用由 270·s 降为 62·s，净高约 5.4 行。勾选角标位置与点行勾选/点眼睛显隐手势不变。
- **竖排批量菜单浮层**：点「批量」开关菜单（`multi_menu_open`）；菜单盖在 `list` 上方（`list_top` 起、高度不超过面板高 70%，超高支持滚轮/拖动滚动 `multi_menu_scroll`），内含整宽竖排大按钮：一起移动、一起变换、放进新组、移出组、合并勾选层、显示勾选、隐藏勾选、独显勾选（独显中显示「恢复显隐（退出独显）」），末项「更多批量：复制 / 属性 / 对齐 / 排序」打开既有 `batch_more_window` 并收起菜单。点菜单项执行立即动作后自动收起菜单回列表；全选/清空状态条在菜单开着时点按不强制关菜单以便继续点选。
  - 关闭路径全部只关菜单、不退出多选、不连带关面板：再点「批量」、菜单「收起」、列表内遮罩点外部、画布/面板外按下（`dismiss_popups_on_outside_press` 返回 `true` 拦截本次按压，防止收菜单同时误落笔或关闭整个面板）、画布遮罩点击、`on_back` 返回键、执行菜单动作、收回/关闭面板。
- **列表上下滑动解耦（修复真实 bug）**：原 `can_reorder = !has_heads && !layer_multi_select && collapsed_groups.is_empty()` 把滚动也绑死，导致开多选、或有文件夹组/折叠组时只能滚轮不能手滑，组头主体又只有 `Sense::click()`。现改为：
  - 图层行 `layer_drag` 在所有模式允许按下创建与 `scrolling` 位移跟踪（≥14·s 进入滚动），但 `armed` 长按拖序仅在 `can_reorder` 下允许；松手 `d.scrolling` 时记入 `scrolled_row` 抑制点击勾选。滚动超出可视行时由循环外指针释放兜底清理。
  - 组头主体改为 `Sense::click_and_drag()`，新增独立 `group_scroll_drag(start_y,last_y,active)`，位移 ≥14·s 更新 `layer_list_scroll`，活跃滚动松手时不触发 `group_select`。
- 验证：更新 3 项原测试适配新入口（宽宽断言 300、72% 限幅、窄组眼/宽瘦条与菜单独显恢复往返点击、瘦条「批量」→「更多批量」打开弹窗）；新增 3 项测试（收回自动退出多选清勾选关菜单与 72% 宽度上限、返回键/点画布外只收菜单不关面板不改勾选、模拟真实 PointerMoved/按下/移动/松开验证多选列表拖动滚动且不误勾不换序、滚动后轻点仍能勾选、组头主体拖动滚动不折叠不全选）。回归串行全绿：`layer_panel` 6、`group_visibility_tests` 7、`batch_tools_tests` 4、`group` 59、`merge` 40、`undo` 51、`psd` 14、`psdx` 8、`transform` 47、`modal` 3、`multi_session` 2、`tracedraw-io --lib psd` 20 项。**按约定未打包 APK**。

## 8.23 对齐桌面 PS 首批视图辅助（标尺/参考线/网格/吸附/对齐画布）与选区交叉（已实现，暂不打包）

- **入口与窄竖屏宽度约束**：原按钮位置与手势零改动。`PanelKind::More` 在「画布大小」之后继续追加 `("参考线网格", "#")`；点击收起九宫格并打开独立窗口 `view_aux_window`（`fit_window` constrain 到安全区 `content_rect`、最大宽 `屏宽-8`）。弹窗内所有 3 列按钮（标尺/参考线/吸附、画布网格/网格吸附/完成、对齐画布 6 向）均按 `ui.available_width()` 动态计算 `b3=(可用宽-12)/3`，网格间距与参考线标签用 `horizontal_wrapped` 自动换行，长提示用 `Label.wrap()`，300px 窄竖屏实测窗口外框完全在屏幕内。
- **标尺与参考线**：`show_rulers`（默认关）、`show_guides`（默认开）、`guides: Vec<(bool, f32)>`（true=竖线存文档 x，false=横线存文档 y，范围 0..doc_w/h）。标尺厚度 `clamp(20·s, 18, 28)`，刻度主步长按屏幕像素 ≥52px 从 1/2/5/10/20/25/50/100… 序列自适应选取并细分 1/2/5 级。在 `raw_input_hook` 主循环前由 `handle_guide_input` 提前消费参考线事件：按住上/左标尺拖出横/竖参考线（未落定前画黄色预览线）、按住已有参考线（屏幕 7px 内）移动、拖回标尺松手删除；单击标尺不拖出画布不生成参考线。纯 painter 覆盖层（青色参考线），不写像素、不进撤销、不影响导出；另支持弹窗一键「+ 水平中线 / + 垂直中线」、逐条「删」按钮与清空。
- **画布网格**：`show_grid`（默认关）、`grid_step`（8/16/32/64px，默认 32）只铺在文档页 `doc_rect` 内；缩小时自动倍增步长保证屏幕线距 ≥8px 防摩尔纹与过量绘制。
- **移动/变换吸附**：`view_snap` **默认 false**（守住「不改原自由拖动像素手感」铁律，避免多选精确拖动被吸偏）；开启后同时作用于自由变换整体移动（`transform handle==0`）与多选会话移动（`MultiSess resize=false`）。吸附目标为画布四边/水平垂直中心、所有参考线，开启 `grid_snap` 后额外包含附近网格线；阈值固定 8 屏幕像素（全在屏幕空间计算，与缩放无关），命中时画品红智能参考线（`snap_lines`）。`grid_snap` 开启时联动打开 `show_grid`。
- **对齐当前图层到画布**：弹窗底部 6 向（左/水平居中/右、顶/垂直居中/底）调用 `align_current_to_canvas`：以 `(0,0,doc_w,doc_h)` 为参考框计算整数位移，复用 `translate_layer_pixels` 纯平移（不缩放不重采样、保留画布外像素与文字锚点），跳过调整层与全空层并提示；每次执行压一条撤销并自动收起窗口以便立即查看效果。多选图层间的对齐仍在原批量工具中，不混淆。
- **选区交叉模式**：新增 `SEL_MODE_INTERSECT = 3`，`sel_apply` 走 `min(o, n)`（无旧选区时按新选区处理）；底栏原「模式」图标格循环改为 `新选区→添加→减少→交叉→新选区`（交叉无内置 PNG 图标，自绘两方框交叠+品青交集示意），「减少/交叉」且无选区自动回「新选区」；选区设置弹窗按钮同步加「交叉」并收窄单键宽配合自动换行。`marquee_apply` 提示数组扩到 4 项避免下标 panic。画笔选择交叉由 `sel_intersect_base` 暂存原选区、笔迹写临时全空选区、抬指与原选区逐像素取 min（中途取消回滚清空暂存），一次笔画一条撤销。
- **窗口栈接入**：`view_aux_open` 纳入 `any_modal_open`、`on_back`、`dismiss_all_children`、`dismiss_popups_on_outside_press` 外部点按关闭与 `modal_shields`（编号 15）/`close_stack_top`；`reset_doc_state` 清空参考线、吸附线与进行中的参考线拖动。
- **验证**：新增 `view_aux_tests` 6 项（交叉选框/撤销与画笔交集、标尺拖出/移动/拖回删除/单击不误建、参考线与中心及网格吸附/关闭总开关失效、六向对齐画布与单步撤销、More 组末尾顺序与 300px 窄屏弹窗不横向越界）全部通过；串行回归全绿：`view_aux_tests` 6、`transform` 47、`clipping` 2、`selection` 101、`marquee` 12、`wand` 4、`narrow_bottom_bar_regress_tests` 32、`batch_tools_tests` 4、`layer_panel` 6、`undo` 53、`modal` 3、`multi_session` 2、`outside_canvas` 14、`group` 59、`merge` 40。未执行 `git commit/push/reset`，**按约定未打包 APK**。

## 8.24 未应用修改状态下点右上角「撤回」改为取消当前修改（已实现，暂不打包）

- **问题**：在「更多→变换」等带「应用 / 取消」的功能里调好参数但未点应用时，点右上角撤回按钮会直接 `op_undo()` 回退已落盘的历史记录，而当前变换界面仍保留；连点几次后再点「应用」会把变换叠在已回退的旧状态上，画面与历史错乱。
- **修复**：顶栏撤回按钮点击时先调 `cancel_pending_apply_edit()`：若存在未落盘的工作状态，则**完全等同该控制条的「取消」按钮**只取消当前这一层修改、立即返回，绝不触碰 `undo_ptr` 或历史栈；没有未应用修改时才走原 `op_undo()`。同时撤回按钮可点条件改为 `undo_ptr > 0 || has_pending_apply_edit()`，即使新文档尚无历史记录，也能通过点撤回退出未应用的变换。
- **覆盖的未应用状态**（按优先级每次只取消一个，防一次点击穿透连撤多层）：自由变换（`transform_finish(false)`）、多选移动/变换会话（`finish_multi_session(false)`）、选区变换（`cancel_sel_transform`）、扭曲（`warp_cancel`）、操控变形（`puppet_cancel`）、图像调整/替换颜色预览（清 `adjust_item` 及调整/替换预览纹理与脏标记、吸管态）、滤镜参数预览（清 `fx_param_open`/`adjust_preview_tex`/脏标记）、羽化/调整边缘/选区缩放预览（清 `sel_preview_mask` 并标记选区纹理重传，关闭对应条）。重做按钮不在本次需求内，保持原逻辑。
- **验证**：新增 `pending_undo_cancel_tests` 4 项（未应用变换取消不动历史与已落盘像素、再次撤正常回退历史；调整/滤镜/羽化/缩放/边缘预览逐层取消并清预览状态；多选会话按取消结束；模拟真实点击右上角撤回按钮在 `undo_ptr==0` 下成功取消变换且不崩溃）全部通过；串行回归全绿：`transform` 49、`narrow_bottom_bar_regress_tests` 32、`selection` 101、`undo` 57、`batch_tools_tests` 4、`multi_session` 3、`view_aux_tests` 6。未执行 `git commit/push/reset`，按约定未打包 APK。

## 8.25 减轻移动/变换吸附力度与「吸住拖不走」修复（已实现，暂不打包）

- **手感根因**：原拖动每帧先把原始位移加到已吸附坐标上，再用当前框测距吸附回目标——慢拖时单帧位移只有 1~3px，下一帧又被拉回目标，**累积位移被反复清零**，除非单帧猛跳超过 8px 阈值否则一直粘住。
- **修复**：新增 `snap_cum_corr` 记录上一帧已叠加到对象上的屏幕空间总修正，`move_snap_step` 先用 `r.translate(-prev_corr)` 还原出未吸附的「虚拟自由位置」，在自由位置上做吸附判定后只把**增量修正 `total - prev`** 叠回图层。这样手指慢慢累计拖离超过阈值即立即脱开、且落在真实自由位置不往回拽；每次新按压（Touch Start / PointerButton pressed）及重置文档时清零 `snap_cum_corr`。
- **力度调轻**：吸附判定半径由 8 屏幕像素下调为 **4 屏幕像素**（`move_snap_screen` 纯函数不变，保留供直接单帧判断与测试）；品红智能提示线仍在吸住时显示、脱开即消失。移动变换（handle 0）与多选移动两处调用均切到 `move_snap_step`。
- **验证**：新增 `snap_feel_tests`（6px 不吸、3px 吸；每帧 2px 慢拖在 4px 内保持轻吸、累计超 4px 即脱开并在 5 帧后精确停在自由位置 gx+10 且亮线消失）通过；`view_aux_tests` 6、`transform` 49、`multi_session` 回归通过。未打包 APK、未 git 提交。

## 8.26 「浏览」移入工具选择器首行（图章上方）与快速选择笔迹预览对齐画笔选择（已实现，暂不打包）

- **「浏览」位置调整（按用户明确要求移动该按钮）**：移除底栏右侧图层按钮左边的原「浏览」按钮（消除原位误点），改放进左下角工具选择器 `tool_picker` 的**第 0 行（首行，位于仿制图章那一排正上方）**，配矢量小眼睛图标（椭圆轮廓+瞳孔，随选中黑白反色）与「浏览」文字。选择器总高度由 4 行改为 5 行（`MAIN_TOOLS.len()+1`），原 4 个工具组内部相对顺序不变整体下移一行，上方悬浮提示标签位置同步按 5 行与 `pick_h()` 计算。
- **与工具切换互斥**：点「浏览」行调 `enter_browse_mode()` 并收起工具选择器与工具选项弹层；浏览模式下底栏仍为原有 `browse_bar`（带「返回」退出）。若在工具选择器里点击原 4 个工具组的任意组槽或子工具，先自动 `exit_browse_mode()` 再执行原切换逻辑，保证选工具即可直接恢复绘画/选区手势。`main_tool` 0..3 索引完全未改动，原工具逻辑零波及。
- **快速选择拖动轨迹**：把原 `canvas` 中的快速选择/画笔选择预览抽成 `draw_select_brush_preview`，删掉仅对 `sub==1` 绘制的蓝色宽半透明轨迹带（`r*2` 宽 alpha 48）与 2px 深蓝中心实线；保留与画笔选择完全一致的笔刷范围圈（浅蓝薄填充+白色外圈+细蓝圈）与选区自身的圆形边缘蚂蚁线。`sel_quick_path` 数组仍正常采集/清空，因为 `quick_select_finish` 依赖它做快速选择区域合成，只不再画它的蓝色轨迹。
- **验证**：新增 `browse_tool_and_quick_preview_tests` 2 项（几何定位点选择器第 0 行进入浏览且收起弹层、点第 2 行画笔自动退出浏览并 `main_tool==1`、常规底栏无「浏览」文字按钮；构造 `sel_quick_path` 轨迹后 `draw_select_brush_preview` 输出 0 条折线且与画笔选择图形计数完全一致）通过；串行回归全绿：`browse` 28、`quick` 15、`narrow_bottom_bar_regress_tests` 32、`popup_exclusive_tests` 3、`tool_picker` 2、`bottom_bar` 35。未执行 `git commit/push/reset`，未打包 APK。

## 8.27 「浏览」彻底改为与图章同级的正式工具（去除独立浏览底栏与取消变换跳图章）（已实现，暂不打包）

- **纠正上一版理解偏差**：8.26 仅把入口挪进工具选择器，底层仍靠 `browse_mode` 把 `bottom_bar` 替换成两行 `browse_bar`（左下第一颗按钮文字为「工具」，点了调 `exit_browse_mode` 退回默认图章），选「浏览」后还要多点一步且左下角显示「工具」。
- **正式工具化**：
  - 删除 `bottom_bar` 里把底栏整体替换为 `browse_bar` 的分支，原 `browse_bar` 改为单行 `browse_tool_bar`（放在变换/调整/文字等覆盖态控制条之后、AI消除/液化/智能抠图工具态底栏之前调用）。
  - `browse_tool_bar` 与其他工具完全同一套结构：左下角当前工具按钮直接写「浏览」（`pick_w × 64·s`，选中器弹出时白底），**单击它直接 `toggle_popup(Popup::ToolPicker)` 弹出工具选择器**，不退出浏览、不经过「工具」按钮中转；右侧仍是最右端原「图层」按钮；中间按剩余宽度均分 5 个参数格（上层/下层/独显(取消)/居中/变换，按 `ui.available_width()` 扣掉图层按钮预留宽后计算，窄至 300px 不越界），无第二行。原来的独显、居中看层、上下层切换、移动/变换能力全部保留在同一行内。
  - 工具选择器中 `let active = !self.browse_mode && i == self.main_tool`：浏览选中时仅「浏览」首行白底，下方原选中组不再同时白底或展开子工具；点其他组/子工具仍先 `exit_browse_mode` 再正常选中。
- **修复「浏览中点变换，取消后左下角变图章」根因**：原 `browse_bar` 的「移动/变换」先执行 `exit_browse_mode()` 把浏览状态清掉，再 `transform_enter()`，故取消后 `browse_mode=false` 露出 `main_tool=0` 的图章。现浏览底栏「变换」格直接 `transform_enter()`（更多面板进入亦同）**保留 `browse_mode=true`**；变换结束（取消或应用）后自动回到左下角为「浏览」的单行工具底栏。
- **手势优先级配套**：新增 `browse_pan_allowed() = browse_mode && !overlay_mode_active()`，画布单指落下只有在纯浏览态才生成 `Gesture::Browse`；保留 `browse_mode` 进入变换/调整/文字等覆盖态后，单指手势自动让位给变换手柄、绘制等原有逻辑，关闭覆盖态后恢复浏览平移。
- **验证**：新增 `browse_as_real_tool_tests` 2 项（含模拟真实点击左下角「浏览」一次打开选择器且保持浏览态、360/320/300px 文本不越界、浏览态 `transform_enter`+修改后 `transform_finish(false)` 取消回「浏览」且 `browse_pan_allowed` 先 false 后 true）；串行回归覆盖浏览、底栏、窄屏回归、工具选择器、弹层互斥、变换，全部 0 失败。未打包 APK、未 git 提交。

## 8.28 变换 More 区重排为大方向键 + 按住每秒 20px 连发（已实现并打包）

- **共用范围**：项目内所有带 `←↑↓→` 像素微移的两处控制条——自由变换（`transform_bar`）与选区变换（`sel_transform_bar`）的「更多」展开区。主行（缩放%、－、＋、1:1、应用、取消、更多/收起）位置与顺序保持不变。图层面板上下调层属叠放顺序调整，不混入像素微移。
- **More 展开区两行总高不变（≤BAR_H=100px）**：改为左右分栏单横带（带高约 54·s，clamp 50~60，外层行距 4），不再把微移单独垫底拉长、也不额外把底栏撑高挤压画布：
  - 左半（普通层占剩余宽前 37%、剪贴层占 44%，内部用 `allocate_ui_with_layout` 精确限定宽）：
    - 非剪贴 3 列两行小按钮：`↺15° ↻15° 扭曲` / `斜X 斜Y 归零`（每格 `add_sized` 固定宽，旋转标签 10.5pt，其余 11pt）。
    - 剪贴层左半改 4 列两行：`左旋 右旋 斜X 斜Y` / `扭曲 归零 [预览:遮罩↔预览:原图]`（预览钮横跨 2 列紧凑宽，字号 10.5，不再单独横拉底部一整行）；点按仍在 `transform_show_full` 间切换并置 `transform_tex_dirty`。
  - 右半 `draw_nudge_arrow_buttons`：4 颗大方向键 `← ↑ ↓ →` 按当前剩余可用宽度精确均分（扣去 3 个 6px 间距），每颗高度铺满带高（54px 左右），字号 22pt；右半吃掉原先微移行右侧大片空白。窄至 300px 仍不越出屏幕，实测方向键高 ≥45px、More 展开底栏总高 ≤101px。
- **微移手感与 20px/s 连发**：`update_nudge_button` 自维护 `nudge_hold: Option<(scope, dir, start_time, next_step_time)>`，**不依赖 egui `is_pointer_button_down_on` 瞬时标志**（实测该标志受 egui 内部点击/拖拽裁决影响会提前掉 false），改以真实 `pointer.primary_down()` + 触点是否落在按钮矩形（含 3px 抖动余量）为准，并用 `pointer.button_pressed(Primary)` 按下沿启动（仅当前无其它按住会话时响应，防其它按钮抢走状态）：
  - 轻点：按下沿立即走 **1px**，0.25s 内松手不再加步（净移精确 1px）；
  - 按住：满 0.25s 缓冲后，首次步进时刻 `start+0.30s`，此后每 `0.05s` 步进 1px（严格 **20px/秒**，按 `ctx.input(i.time)` 绝对时钟时间点结算，不受 `stable_dt` 预测值和帧率影响）；卡顿帧每帧最多补 4px 且 `next_step` 顺延防猛跳；
  - 松手、滑出按钮或收起「更多」/切换控制条时立即清 `nudge_hold` 停止（`bottom_bar` 顶部另有 `!control_extra_open || !primary_down()` 全局兜底清理）；按住期间 `request_repaint_after(16ms)` 持续驱动画面刷新。
- **测试适配**：原 `clipped_transform_defaults_to_base_mask_and_bottom_button_toggles_full` 改为先展开 `control_extra_open=true` 再查找并真实点击紧凑文案「预览:遮罩」↔「预览:原图」（测试内断言顺序与 `control_extra_open` 状态对应，避免中途 panic 未恢复全局 `doc_size` 连带后续 `outside_canvas` 用例失败）。新增 `nudge_big_buttons_tests` 2 项（模拟时钟逐帧验证轻点=1px、按住 ~1.2s 移动约 20px 且速率吻合、松手/滑出后位移不再增长；普通层与剪贴层在 300/320/360/412px 宽下 More 展开底栏高 ≤BAR_H+1、全部文本横向不越界、方向键按钮高 ≥45px）。串行回归全绿：`transform` 50、`clipped` 5、`sel_transform` 6、`narrow_bottom_bar_regress_tests` 32、`selection` 102、`bottom_bar` 35、`view_aux_tests` 6、`browse_as_real_tool_tests` 2、`pending_undo_cancel_tests` 4、`nudge_big_buttons_tests` 2。本版连同 8.27 按用户「你先修改吧，最后打包」要求出 APK。未执行 `git commit/push/reset`。

## 8.29 「显示在前面」默认完整不裁切与浏览独显进变换恢复全图（已实现，暂不打包）

- **问题根因**：浏览「独显」（`compute_browse_solo_rgba`）跳过其他所有层、忽略剪贴遮罩；而变换「显示在前面」（`transform_lift_front=true`）只是在其他图层照常合成的底图上把当前层浮到最上面，且 `use_mask` 分支在置前模式下默认仍对剪贴层乘基底 alpha，所以既没有独显的干净背景，剪贴层也没能完整出来。另外开着独显进变换时 `browse_solo` 仍为 true，底图与「按图层效果」全栈预览叠加错乱。
- **修改（按钮位置全部不变）**：①点击底栏主行「显示在前面」切到 `transform_lift_front=true` 时同步置 `transform_show_full=true`，当前层直接以完整未裁切原图 mesh 浮在其他图层之上；剪贴层若需要遮罩预览，仍可在「更多」里点「预览:原图」切回「预览:遮罩」。②`transform_enter` 进入变换时统一清 `browse_solo/browse_solo_tex/browse_solo_dirty`（保留 `browse_mode`），开着独显点变换即恢复全部图层正常预览，取消变换仍回到浏览底栏。
- **验证**：新增 `browse_solo_enter_transform_restores_all_and_lift_front_unclipped`（独显进变换清空独显、点击「显示在前面」走 `transform_tex` 而非 `transform_mask_tex`、手动切遮罩与切回按图层效果均正常）；`transform` 52、`clipping` 2、`browse` 34 回归全部通过。按约定未打包 APK、未 git 提交。
