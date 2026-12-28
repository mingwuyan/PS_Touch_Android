# PS Touch Android — 主工程（手机版图像编辑器）

本目录是 **Android 版 Photoshop Touch 1.3.7 复刻** 的主工程：以开源项目 tracedraw 为底座，手机端全部功能由 `apps/tracedraw/src/pstouch*.rs` 实现，通过 `packaging/android/` 打包为 Android NativeActivity 应用。当前版本 **v0.53.0**，仅提供 **arm64-v8a** 安装包。

> 项目总览、功能截图说明与 AI 模型移植见上一级 [`../README.md`](../README.md) 与 [`../AI_Erase_Model/`](../AI_Erase_Model/)。


---

## 下载 APK

- **v0.53.35（arm64-v8a，debug 签名，可直接安装）**：[PSTouch-0.53.35-arm64-v8a-debug.apk](https://github.com/mingwuyan/PS_Touch_Android/releases/download/v0.53.35/PSTouch-0.53.35-arm64-v8a-debug.apk)
- 全部构建版本见 [Releases](https://github.com/mingwuyan/PS_Touch_Android/releases)。

安装：`adb install -r PSTouch-0.53.35-arm64-v8a-debug.apk`

---

## 手机端功能速查

### 界面结构

- **图库页**：顶部版本号与「＋ 新建」；文档卡片含缩略图、名称、导出/改名/删除；返回键在图库页弹出标准 Android 退出确认（取消 / 退出横排）。
- **编辑页**：顶栏「✓ 完成 + 选区 / 调整 / fx / 更多 + 日志 + 撤销 / 重做」；左下角固定四行工具选择器；底部为当前工具参数栏（图层按钮固定最右）；画布支持双指缩放平移、三指复位。
- **日志窗口**：显示所有运行日志与 AI 引擎诊断，可滚动、清空、复制、关闭；返回键优先收起日志，不在界面上闪提示。

### 四大工具组

| 工具组 | 子工具 | 说明 |
|---|---|---|
| 仿制图章 | 图章、模糊、涂抹、**AI 消除** | 图章支持取样源；AI 消除为端侧 TFLite 推理 |
| 画笔 | 画笔、fx 画笔、喷雾、铅笔、橡皮擦 | 压感、大小、不透明度、硬度、独立取色；fx 画笔绑定所选滤镜 |
| 魔棒 | 魔棒、快速选择、画笔选择、**智能抠图** | 快速选择用 PD 引擎；智能抠图用 SalientObjSeg + Athena/CLAIR |
| 选框 | 矩形、椭圆、套索、多边形 | 模式（新/加/减）、羽化、选区变换 |

### 端侧 AI

- **AI 消除**：涂抹 / 橡皮 / 点选三种方式，10× 放大镜跟随手指，512×512 分块 + 羽化推理；双指缩放回滚第一指误操作，不记撤销。模型 `inpaint.tflite` + `libtensorflowlite_c.so`。
- **智能抠图**：对齐原版 `ResizeByGuidedFeather`，进入即直接显示抠图后的样子（无红色遮罩中转）；SalientObjSeg 双线性上采样 + 原图 RGB 引导滤波羽化出 0..255 软 alpha，画笔/橡皮软边微调 + 局部去污染，全程保持软边；「确定」才写入图层且可撤销。模型 `SalientObjSeg.tflite` + `libtensorflowlite_c.so`（原版 `libclair.so` 等库保留随包）。

### 选区与编辑

- 选区为 **0–255 灰度通道**：「选择像素」直接拷贝图层 alpha 灰度；蚂蚁线只画在 **50%（128）** 交界；清除、复制合并、描边、变换、扭曲、操控变形均按 `sel/255` 比例生效。
- 「选区」面板 16 项：剪切、复制、复制已合并、粘贴、清除、全选、选择像素、取消选择、反向选择、羽化、变换、调整边缘、显示指针、提取、快速蒙版、调整大小。
- 「调整」面板 23 项：黑白、饱和度、自动调整、亮度/对比度、温度、替换颜色、阴影/高光、色彩平衡、减少杂色、反色、色阶、曲线、阈值、色调分离、曝光、自然饱和度、渐变映射、照片滤镜、色相/饱和度、通道混合器、颜色查找、选择性颜色、RAW 显影。
- 「fx」面板 5 页 45 项：基本 / 风格化 / 艺术效果 / 照片 / 扩展；带参数的滤镜先调参数预览再应用。
- 「更多」面板 13 项：裁切图片、图像大小、旋转、文本、变换、**扭曲**、**操控变形**、填充描边、渐变、淡化、镜头光晕、导入、导出。
- 全局撤销/重做；切换文档统一重置所有状态，不跨文档串台；未保存修改在「完成」/切换时提示保存。

### 操控变形（更多 → 操控变形）

- 轮廓贴合三角网格 + ARAP + 带状 Cholesky；点画布加锚点、拖锚点弯曲；当前选中锚点橙色高亮、其余蓝色。
- 第一行：模式（常规/刚性/扭曲）、网格（疏/中/密）、显网格，右侧固定「完成 / 确定 / 图层」。
- 第二行：「当前：第 N 点」+「删除当前点」+「重置锚点 / 清锚点 / 撤销」（模式内单步撤销最多 30 步）。
- **多步调节**：「确定」固定本步并记撤销、清空锚点、重铺网格继续调；「完成」才退出；返回键仅取消当前未确定步。

### 图层

新增 / 复制 / 删除 / 向下合并 / 选区建层 / 长按拖拽排序；不透明度、显示隐藏、缩略图、26 种混合模式（原 9 种 PS Touch 模式顺序不变，末尾追加 17 种 Photoshop 模式）。隐藏层禁画；画布外像素保留，移回不丢。

### 导入导出

- 导入：PNG / JPEG / BMP / GIF / WebP / TIFF / PSD / PSB / PSDX
- 导出：PNG / JPEG / BMP / TIFF / PSD / PSDX

---

## 手机手势与返回逻辑

| 手势 | 行为 |
|---|---|
| 单指 | 绘制 / 涂抹 / 选区 / 拖动锚点 |
| 双指 | 平移缩放，并回滚第一指刚产生的 AI 涂抹、抠图微调或锚点操作 |
| 三指 | 复位缩放和平移 |
| 图层长按 350ms | 震动并进入拖拽排序 |
| 返回键 / 侧边返回 | 日志 → 弹窗 → 当前工作模式取消 → 完成编辑（必要时提示保存）→ 图库退出确认 |

Android 15+ 预测性返回由 `TraceDrawActivity` 注册 `OnBackInvokedCallback` 处理，并兼容软键盘收起。

---

## 源码模块

| 文件 | 行数 | 职责 |
|---|---|---|
| `apps/tracedraw/src/pstouch.rs` | ~16600 | 手机端 UI、工具与手势状态机、选区/图层/调整/滤镜/操控变形 |
| `apps/tracedraw/src/pstouch_inpaint.rs` | 264 | AI 消除 TFLite C API 推理、512 分块与羽化 |
| `apps/tracedraw/src/pstouch_point_select.rs` | 297 | AI 消除点选（LineMaskSelector 移植 + 外扩） |
| `apps/tracedraw/src/pstouch_smart_select.rs` | ~870 | SalientObjSeg 分割、引导滤波软边羽化、软 alpha 微调与去污染 |
| `apps/tracedraw/src/pstouch_puppet.rs` | 1642 | 操控变形：网格、ARAP、带状 Cholesky |
| `apps/tracedraw/src/pstouch_io.rs` | 1067 | 图片/PSD/PSDX 导入导出、图库文档管理 |
| `apps/tracedraw/src/icon_map.rs`、`touch_modifiers.rs` | — | PS Touch 图标映射与触摸修饰状态 |
| `packaging/android/java/dev/tracedraw/app/` | — | `TraceDrawActivity`、`AthenaBridge`、`CommonJNI`、`UIAthenaJNI` |
| `packaging/android/assets/`、`packaging/android/libs/arm64-v8a/` | — | 端侧模型与原生库 |

其余 `apps/tracedraw/src/*.rs` 为上游 tracedraw 桌面矢量编辑器模块，手机端入口不调用它们（保留以维持底座编译与单元测试）。

---

## 构建与测试

```bash
# 桌面手机壳预览（412×915 竖屏）
PSTOUCH=1 PSTOUCH_WIN=412x915 cargo run -p tracedraw --bin tracedraw

# 单元测试
cargo test -p tracedraw --lib

# Android arm64-v8a 调试包（含模型与 .so）
ANDROID_NDK_HOME=/opt/android-ndk-r28c ANDROID_HOME=/opt/android-sdk sh scripts/android/build.sh
# 产物：dist-android/tracedraw-0.53.0-android-arm64-v8a-debug.apk
# 安装：adb install -r dist-android/tracedraw-0.53.0-android-arm64-v8a-debug.apk
```

`build.sh` 会将 `packaging/android/assets`（`inpaint.tflite`、`SalientObjSeg.tflite`）与 `packaging/android/libs/arm64-v8a` 下的 7 个原生库随 APK 打包。

---

## 文档

- [`../README.md`](../README.md) — 项目总览与手机端功能介绍
- [`../docs/项目开发文档_PS_Touch安卓复刻.md`](../docs/项目开发文档_PS_Touch安卓复刻.md) — 开发目标、技术路线与接手索引
- [`../docs/修复进度_PSTouch功能补齐.md`](../docs/修复进度_PSTouch功能补齐.md) — 逐轮修复与功能补齐记录
- [`../AI_Erase_Model/README.md`](../AI_Erase_Model/README.md)、[`../AI_Erase_Model/SMART_CUTOUT.md`](../AI_Erase_Model/SMART_CUTOUT.md) — AI 消除与智能抠图移植文档
