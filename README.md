# PS Touch Android — 手机版 Photoshop Touch 复刻

在 Android 手机上复刻 **Adobe Photoshop Touch 1.3.7（手机版）** 的触屏图像编辑器。当前版本 **v0.53.0**，仅支持 **arm64-v8a（64 位 ARM）**。

技术栈：Rust + egui + wgpu + Android NativeActivity。底座为开源项目 tracedraw，手机端实现在 `apps/tracedraw/src/pstouch*.rs`，交互参数取自 PS Touch 反编译产物，端侧 AI 使用 TFLite / CLAIR / Athena 模型与库，操控变形算法移植自 PhotoCraft。

**本仓库只包含安卓打包所需的源码与资源**，克隆后安装依赖即可编译出与发布版相同的 APK。

---

## 下载 APK

- **v0.53.0（arm64-v8a，debug 签名，可直接安装）**：[PSTouch-0.53.0-arm64-v8a-debug.apk](https://github.com/mingwuyan/PS_Touch_Android/releases/download/v0.53.0/PSTouch-0.53.0-arm64-v8a-debug.apk)
- 全部构建版本见 [Releases](https://github.com/mingwuyan/PS_Touch_Android/releases)。

安装：`adb install -r PSTouch-0.53.0-arm64-v8a-debug.apk`

---

## 一、编译 APK

### 依赖

1. **Rust** 稳定版 ≥ 1.89（`rustup`），并添加 Android 目标：
   ```bash
   rustup target add aarch64-linux-android
   ```
2. **Android NDK r26 或更高**（推荐 r28c），设置 `ANDROID_NDK_HOME`。
3. **Android SDK**：build-tools（`aapt2`、`zipalign`、`apksigner`、`d8`）、platform 36 的 `android.jar`（`$ANDROID_HOME/platforms/android-36`），设置 `ANDROID_HOME`。
4. **JDK**（`javac`、`keytool`、`jarsigner`）。
5. **bundletool**：构建脚本会优先用 `BUNDLETOOL_JAR` 或 PATH 中的 `bundletool`，都没有时自动下载一次到 `dist-android/tools`。

### 打包

```bash
ANDROID_NDK_HOME=/opt/android-ndk-r28c ANDROID_HOME=/opt/android-sdk \
  sh scripts/android/build.sh
```

产物：
- `dist-android/tracedraw-0.53.0-android-arm64-v8a-debug.apk`（debug 签名，可直接安装）
- `dist-android/tracedraw-0.53.0-android-debug.aab`（App Bundle）

安装：

```bash
adb install -r dist-android/tracedraw-0.53.0-android-arm64-v8a-debug.apk
```

如需在桌面快速调试手机界面：

```bash
PSTOUCH=1 PSTOUCH_WIN=412x915 cargo run -p tracedraw --bin tracedraw
```

运行单元测试：

```bash
cargo test -p tracedraw --lib
```

模型和原生库已随仓库放在 `packaging/android/assets/`（`inpaint.tflite`、`SalientObjSeg.tflite`、`SalientObjSeg.clalite`）与 `packaging/android/libs/arm64-v8a/`（8 个 `.so`），构建脚本自动打进 APK，无需额外下载。

---

## 二、手机端功能

### 图库与文档

- 图库卡片式缩略图：新建、改名、删除、导出；未保存修改在退出编辑时提示「保存 / 另存为副本 / 不保存」。
- 导入：PNG / JPEG / BMP / GIF / WebP / TIFF / PSD / PSB / PSDX（保留图层与选区）。
- 导出：PNG / JPEG / BMP / TIFF / PSD / PSDX。
- 全局撤销/重做；切换文档统一重置选区、变换、扭曲、操控变形、AI 涂抹与撤销栈，不串台。

### 顶栏与手势

- 顶栏：✓ 完成、选区 / 调整 / fx / 更多 四个九宫格面板、**日志**（完整历史与 AI 引擎诊断，可滚动/清空/复制）、撤销 / 重做。
- 单指操作当前工具；双指平移缩放并自动回滚第一指误操作；三指复位缩放；图层长按 350ms 震动后拖拽排序。
- 手机返回键 / 侧边返回逐级返回：日志 → 弹窗 → 当前工作模式取消 → 完成编辑（必要时提示保存）→ 图库退出确认；兼容 Android 15+ 预测性返回（`OnBackInvokedCallback`）。

### 四大工具组（左下角固定槽位）

| 工具组 | 子工具 |
|---|---|
| 仿制图章 | 图章、模糊、涂抹、**AI 消除** |
| 画笔 | 画笔、fx 画笔、喷雾、铅笔、橡皮擦 |
| 魔棒 | 魔棒、快速选择、画笔选择、**智能抠图** |
| 选框 | 矩形、椭圆、套索、多边形 |

- **AI 消除**：涂抹 / 橡皮 / 点选三种方式，10× 放大镜跟随手指，512×512 重叠分块 + 羽化本地推理，双指缩放不留下误涂抹。
- **智能抠图**：自动分割直接调用相片大师原版 `ClairObject` 一步到位链——`InitSalientObjectDetection` → `SetSource` → `Apply(..., SalientObjSeg.cla)`，库内一次完成 TFLite 推理、去小区域、膨胀/模糊与 `ResizeByGuidedFeather(16, 0.90, 2)`，再通过 `CImageBuffer_CopyToAndroidAlphaBitmap` 取出 0..255 软 alpha，**进入即显示抠图结果**（无红色遮罩中转，长边 ≤1280）；点「调节」才进入二级界面，叠加原版红色半透明蒙版，画笔/橡皮走原版 `CUIAthena_beginStroke / addStrokePoint / endStroke / getMask / undo` 按颜色自动推进前景/背景，支持「⇄ 切背景 / ⇄ 切主体」；「确定」才写入图层且可撤销。

### 选区、调整、滤镜与更多

- 选区为 **0–255 灰度通道**：「选择像素」直接拷贝图层 alpha 灰度；蚂蚁线只画在 **50%（128）** 交界；清除、复制合并、描边、变换、扭曲、操控变形均按 `sel/255` 比例生效。
- 「选区」面板 16 项：剪切、复制、复制已合并、粘贴、清除、全选、选择像素、取消选择、反向选择、羽化、变换、调整边缘、显示指针、提取、快速蒙版、调整大小。
- 「调整」面板 23 项：黑白、饱和度、自动调整、亮度/对比度、温度、替换颜色、阴影/高光、色彩平衡、减少杂色、反色、色阶、曲线、阈值、色调分离、曝光、自然饱和度、渐变映射、照片滤镜、色相/饱和度、通道混合器、颜色查找、选择性颜色、RAW 显影。
- 「fx」面板 5 页 45 项：基本 / 风格化 / 艺术效果 / 照片 / 扩展；带参数滤镜先调参数预览再应用，并同步绑定到 fx 画笔。
- 「更多」面板 13 项：裁切图片、图像大小、旋转、文本、变换、扭曲、**操控变形**、填充描边、渐变、淡化、镜头光晕、导入、导出。

### 操控变形（更多 → 操控变形）

轮廓贴合三角网格 + ARAP + 带状 Cholesky。点画布放锚点、拖锚点弯曲；当前选中锚点橙色高亮、其余蓝色；支持模式（常规/刚性/扭曲）、网格（疏/中/密）、显网格、实时「当前：第 N 点」+ 删除当前点、重置锚点、清锚点、单步撤销。

**多步调节**：「确定」固定本步并记撤销、清空锚点、重铺网格继续调；「完成」才退出；返回键只取消当前未确定步。

### 图层

新增 / 复制 / 删除 / 向下合并 / 选区建层 / 长按拖拽排序；不透明度、显示隐藏、缩略图、9 种混合模式（正常、变暗、正片叠底、变亮、滤色、线性减淡(添加)、叠加、差值、减去）。隐藏层禁画；画布外像素保留，移回不丢。

---

## 三、源码结构

| 路径 | 说明 |
|---|---|
| `apps/tracedraw/src/pstouch.rs` | 手机端 UI、工具与手势状态机、选区/图层/调整/滤镜/操控变形 |
| `apps/tracedraw/src/pstouch_inpaint.rs` | AI 消除 TFLite 推理、512 分块与羽化 |
| `apps/tracedraw/src/pstouch_point_select.rs` | AI 消除点选算法（LineMaskSelector 移植 + 外扩） |
| `apps/tracedraw/src/pstouch_smart_select.rs` | 智能抠图：原版 ClairObject 一步分割、软 alpha 合并、Athena GrabCut 笔画调节桥接 |
| `apps/tracedraw/src/pstouch_puppet.rs` | 操控变形：轮廓贴合网格、ARAP、带状 Cholesky |
| `apps/tracedraw/src/pstouch_io.rs` | 图片 / PSD / PSDX 导入导出与图库文档管理 |
| `apps/tracedraw/src/icon_map.rs`、`touch_modifiers.rs` | PS Touch 图标映射与触摸修饰状态 |
| `packaging/android/` | AndroidManifest、Java 入口与 JNI 桥接、模型与 `.so`、资源 |
| `scripts/android/build.sh` | Android APK / AAB 构建脚本 |
| `crates/`、`vendor/`、`assets/` | Rust 工作区依赖、补丁依赖、字体与图标资源 |
| `docs/修复进度_PSTouch功能补齐.md` | 逐轮功能补齐与修复记录 |

其余 `apps/tracedraw/src/*.rs` 与 `crates/*.rs` 为底座工程原有模块，保留以维持工作区编译与单元测试。

---

## 四、法律与合规声明

PS Touch 反编译产物仅用于**学习交互设计思路与设计参数**；本项目实现为自有代码，不复制 Adobe 的 AS3 源码。随包分发的端侧模型与原生库来自公开分发资源，仅用于本机推理与兼容研究。复刻商业界面及调用第三方模型存在授权风险，请自行评估。底座工程 tracedraw 按 MIT / Apache-2.0 许可证使用（见 `LICENSE-MIT`）。
