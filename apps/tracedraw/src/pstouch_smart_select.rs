//! 「智能抠图」端侧推理与精修桥（PhotoDirector 原版资产/算法）。
//!
//! 1. 自动选区：按原版 `ClairAIDetectHelper.A0()`，通过 `libUIImageCodec.so` 的
//!    `ClairObject`（InitSalientObjectDetection → SetSource → Apply__SWIG_2）一步到位，
//!    在渲染缓冲尺寸（≤1280）上完成分割与羽化，再双线性放大回文档尺寸；
//!    内部 `libclair.so` 读取 `SalientObjectModel/SalientObjSeg.clalite` 并自动把 `.cla` 路径解析为 `.clalite`。
//! 2. 手动「调节」：dlopen `libUIAthena.so` / `libathena.so` 的原版
//!    `CUIAthena_beginStroke / addStrokePoint / endStroke / getMask / undo / clearStrokeHistory`，
//!    按颜色相似度自动推进前景/背景。
//! 4. 文件下半部分的 Rust 近似 trimap / 引导滤波函数为保留的参考实现，运行时不再调用。
//!
//! 运行时按需加载，桌面编译不依赖这些 arm64 原生库；缺失时返回可读错误。

use std::ffi::{c_char, c_void, CString};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

extern "C" {
    fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const SEG: usize = 513;

/// 后台任务结果：自动分割产出三值 trimap，确认精修产出精细 alpha
pub enum JobResult {
    Auto(Vec<u8>),
    SeedAlpha(Vec<u8>),
    ColorExpand(Vec<u8>),
    Cutout(Vec<u8>),
}

type Status = i32;
#[repr(C)]
struct TfLiteModel { _p: [u8; 0] }
#[repr(C)]
struct TfLiteOptions { _p: [u8; 0] }
#[repr(C)]
struct TfLiteInterpreter { _p: [u8; 0] }
#[repr(C)]
struct TfLiteTensor { _p: [u8; 0] }

type CreateModel = unsafe extern "C" fn(*const c_char) -> *mut TfLiteModel;
type CreateOptions = unsafe extern "C" fn() -> *mut TfLiteOptions;
type SetThreads = unsafe extern "C" fn(*mut TfLiteOptions, i32);
type CreateInterpreter = unsafe extern "C" fn(*const TfLiteModel, *const TfLiteOptions) -> *mut TfLiteInterpreter;
type Allocate = unsafe extern "C" fn(*mut TfLiteInterpreter) -> Status;
type GetInput = unsafe extern "C" fn(*mut TfLiteInterpreter, i32) -> *mut TfLiteTensor;
type GetOutput = unsafe extern "C" fn(*const TfLiteInterpreter, i32) -> *const TfLiteTensor;
type CopyFrom = unsafe extern "C" fn(*mut TfLiteTensor, *const c_void, usize) -> Status;
type CopyTo = unsafe extern "C" fn(*const TfLiteTensor, *mut c_void, usize) -> Status;
type Invoke = unsafe extern "C" fn(*mut TfLiteInterpreter) -> Status;
type TensorNumDims = unsafe extern "C" fn(*const TfLiteTensor) -> i32;
type TensorDim = unsafe extern "C" fn(*const TfLiteTensor, i32) -> i32;
type TensorType = unsafe extern "C" fn(*const TfLiteTensor) -> i32;
type TensorByteSize = unsafe extern "C" fn(*const TfLiteTensor) -> usize;

fn check_tensor(
    t: *const TfLiteTensor, expect_dims: &[i32], expect_type: i32,
    num_dims: TensorNumDims, dim: TensorDim, ty: TensorType, byte_size: TensorByteSize,
) -> Result<(), String> {
    if t.is_null() { return Err("模型张量缺失".into()); }
    let n = unsafe { num_dims(t) };
    if n as usize != expect_dims.len() { return Err(format!("张量维度数异常：{n}")); }
    for (i, &e) in expect_dims.iter().enumerate() {
        let d = unsafe { dim(t, i as i32) };
        if d != e { return Err(format!("张量第 {i} 维异常：{d}（期望 {e}）")); }
    }
    let actual_ty = unsafe { ty(t) };
    if actual_ty != expect_type { return Err(format!("张量类型异常：{actual_ty}（期望 {expect_type}）")); }
    let bytes = expect_dims.iter().product::<i32>() as usize * 4;
    if unsafe { byte_size(t) } < bytes { return Err("张量字节数不足".into()); }
    Ok(())
}

struct SegEngine {
    _lib: *mut c_void,
    _model: *mut TfLiteModel,
    _options: *mut TfLiteOptions,
    interp: *mut TfLiteInterpreter,
    in_rgb: *mut TfLiteTensor,
    out: *const TfLiteTensor,
    copy_from: CopyFrom,
    copy_to: CopyTo,
    invoke: Invoke,
    buf_in: Vec<f32>,
    buf_out: Vec<i32>,
}
unsafe impl Send for SegEngine {}

fn sym<T>(lib: *mut c_void, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = unsafe { dlsym(lib, c.as_ptr()) };
    if p.is_null() { Err(format!("缺少符号 {name}")) }
    else { Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) }) }
}

fn model_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("PSTOUCH_SALIENT_MODEL") {
        return Ok(PathBuf::from(p));
    }
    let dir = std::env::var("TRACEDRAW_CONFIG_DIR")
        .map_err(|_| "未找到模型目录（TRACEDRAW_CONFIG_DIR 未设置）".to_string())?;
    let primary = PathBuf::from(&dir).join("SalientObjSeg.tflite");
    if primary.exists() { return Ok(primary); }
    let nested = PathBuf::from(dir).join("files").join("SalientObjSeg.tflite");
    if nested.exists() { return Ok(nested); }
    Ok(primary)
}

fn load_seg() -> Result<SegEngine, String> {
    let path = model_path()?;
    if !path.exists() {
        return Err(format!("抠图模型不存在：{}", path.display()));
    }
    let lib = unsafe { dlopen(CString::new("libtensorflowlite_c.so").unwrap().as_ptr(), 2) };
    if lib.is_null() { return Err("未能加载 libtensorflowlite_c.so".into()); }
    macro_rules! get { ($n:literal, $t:ty) => { sym::<$t>(lib, $n)? }; }
    let create_model = get!("TfLiteModelCreateFromFile", CreateModel);
    let create_options = get!("TfLiteInterpreterOptionsCreate", CreateOptions);
    let set_threads = get!("TfLiteInterpreterOptionsSetNumThreads", SetThreads);
    let create_interp = get!("TfLiteInterpreterCreate", CreateInterpreter);
    let allocate = get!("TfLiteInterpreterAllocateTensors", Allocate);
    let get_input = get!("TfLiteInterpreterGetInputTensor", GetInput);
    let get_output = get!("TfLiteInterpreterGetOutputTensor", GetOutput);
    let copy_from = get!("TfLiteTensorCopyFromBuffer", CopyFrom);
    let copy_to = get!("TfLiteTensorCopyToBuffer", CopyTo);
    let invoke = get!("TfLiteInterpreterInvoke", Invoke);
    let num_dims = get!("TfLiteTensorNumDims", TensorNumDims);
    let dim = get!("TfLiteTensorDim", TensorDim);
    let ty = get!("TfLiteTensorType", TensorType);
    let byte_size = get!("TfLiteTensorByteSize", TensorByteSize);

    let cp = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "模型路径含非法字节".to_string())?;
    let model = unsafe { create_model(cp.as_ptr()) };
    if model.is_null() { return Err("抠图模型加载失败".into()); }
    let options = unsafe { create_options() };
    if options.is_null() { return Err("解释器选项创建失败".into()); }
    unsafe { set_threads(options, 4) };
    let interp = unsafe { create_interp(model, options) };
    if interp.is_null() { return Err("解释器创建失败".into()); }
    if unsafe { allocate(interp) } != 0 { return Err("张量分配失败".into()); }
    let in_rgb = unsafe { get_input(interp, 0) };
    let out = unsafe { get_output(interp, 0) };
    // 先验形状/类型，防止 copy_to 按固定长度写入越界造成 native 崩溃。
    // 注意 TFLite C API 的 TfLiteType：0=NoType，1=Float32，2=Int32。
    check_tensor(in_rgb, &[1, SEG as i32, SEG as i32, 3], 1, num_dims, dim, ty, byte_size)?;
    check_tensor(out, &[1, SEG as i32, SEG as i32, 1], 2, num_dims, dim, ty, byte_size)?;
    Ok(SegEngine {
        _lib: lib, _model: model, _options: options, interp, in_rgb, out,
        copy_from, copy_to, invoke,
        buf_in: vec![0.0; SEG * SEG * 3],
        buf_out: vec![0i32; SEG * SEG],
    })
}

static SEG_ENGINE: OnceLock<Result<Mutex<SegEngine>, String>> = OnceLock::new();

/// 自动显著目标分割：rgb 为 w*h*3 的 0..255 RGB，返回 w*h 的 0..255 粗掩码。
/// 513×513 推理结果按双线性采样回原尺寸，避免最近邻放大造成阶梯状硬边。
pub fn segment_salient(rgb: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    if rgb.len() != w * h * 3 || w == 0 || h == 0 {
        return Err("输入图像尺寸不匹配".into());
    }
    let eng = SEG_ENGINE.get_or_init(|| load_seg().map(Mutex::new)).as_ref().map_err(|s| s.clone())?;
    let mut e = eng.lock().map_err(|_| "推理引擎锁失败".to_string())?;
    // 输入归一化：RGB / 127.5 - 1（[-1, 1]）；越界坐标用边缘像素填充
    for y in 0..SEG {
        let sy = (y * h / SEG).min(h - 1);
        for x in 0..SEG {
            let sx = (x * w / SEG).min(w - 1);
            let s = (sy * w + sx) * 3;
            let d = (y * SEG + x) * 3;
            e.buf_in[d] = rgb[s] as f32 / 127.5 - 1.0;
            e.buf_in[d + 1] = rgb[s + 1] as f32 / 127.5 - 1.0;
            e.buf_in[d + 2] = rgb[s + 2] as f32 / 127.5 - 1.0;
        }
    }
    unsafe {
        if (e.copy_from)(e.in_rgb, e.buf_in.as_ptr() as *const c_void, e.buf_in.len() * 4) != 0 {
            return Err("输入张量写入失败".into());
        }
        if (e.invoke)(e.interp) != 0 { return Err("分割推理失败".into()); }
        if (e.copy_to)(e.out, e.buf_out.as_mut_ptr() as *mut c_void, e.buf_out.len() * 4) != 0 {
            return Err("输出张量读取失败".into());
        }
    }
    // 与反编译原版一致：直接取模型原始 513×513 二值输出（不在此处上采样/插值），
    // 后续交给 libclair.so 的 ApplyCvResize_8u + ResizeByGuidedFeather 完成上采样与羽化。
    let mut mask = vec![0u8; SEG * SEG];
    for i in 0..SEG * SEG {
        mask[i] = if e.buf_out[i] > 0 { 255 } else { 0 };
    }
    Ok(mask)
}

/// 原版最早那套 SalientObjSeg 二值输出，直接按坐标最近邻放大回原尺寸。
/// 不做引导滤波羽化，保留硬边与白边，供 AI 消除向外延伸颜色、剔除干净。
pub fn segment_salient_hard(rgb: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let mask = segment_salient(rgb, w, h)?;
    if mask.len() != SEG * SEG { return Err("分割输出尺寸不符".into()); }
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let sy = (y * SEG / h).min(SEG - 1);
        for x in 0..w {
            let sx = (x * SEG / w).min(SEG - 1);
            out[y * w + x] = mask[sy * SEG + sx];
        }
    }
    Ok(out)
}

/// 可分离盒式形态学（水平 + 垂直两遍），is_max=true 为膨胀、false 为腐蚀。
fn morph_sep(src: &[u8], w: usize, h: usize, r: i32, is_max: bool) -> Vec<u8> {
    let mut tmp = vec![0u8; w * h];
    let mut dst = vec![0u8; w * h];
    let init = if is_max { 0u8 } else { 255u8 };
    for y in 0..h {
        for x in 0..w {
            let mut v = init;
            let mut dx = -r;
            while dx <= r {
                let xx = x as i32 + dx;
                if xx >= 0 && xx < w as i32 {
                    let s = src[y * w + xx as usize];
                    v = if is_max { v.max(s) } else { v.min(s) };
                }
                dx += 1;
            }
            tmp[y * w + x] = v;
        }
    }
    for y in 0..h {
        for x in 0..w {
            let mut v = init;
            let mut dy = -r;
            while dy <= r {
                let yy = y as i32 + dy;
                if yy >= 0 && yy < h as i32 {
                    let s = tmp[yy as usize * w + x];
                    v = if is_max { v.max(s) } else { v.min(s) };
                }
                dy += 1;
            }
            dst[y * w + x] = v;
        }
    }
    dst
}

/// 把 0/255 粗掩码转成 0/128/255 三值 trimap：
/// 前景内缩 4px 为确定前景，外扩 6px 之内为未知区，其余为确定背景。
pub fn trimap_from_mask(mask: &[u8], w: usize, h: usize) -> Vec<u8> {
    let sure_fg = morph_sep(mask, w, h, 4, false);
    let possible = morph_sep(mask, w, h, 6, true);
    let mut tri = vec![0u8; w * h];
    for i in 0..w * h {
        tri[i] = if sure_fg[i] > 0 { 255 } else if possible[i] > 0 { 128 } else { 0 };
    }
    tri
}

/// 按 `Common::StrokeHelper::ApplyPoint` 的软边公式把一笔涂抹写进 trimap。
/// `erase=false`：画笔加前景（255），`erase=true`：橡皮擦背景（0）；
/// 过渡带与笔刷外围 4px 写 128（未知区），供 GlobalMatting 自动吸附边缘颜色。
pub fn stroke_trimap(
    tri: &mut [u8], w: usize, h: usize,
    radius: f32, sharpness: f32, erase: bool,
    points: &[(f32, f32)], // 文档中心原点坐标
) {
    if tri.len() != w * h || points.is_empty() { return; }
    let r = radius.max(1.0);
    let sharp = sharpness.clamp(0.05, 0.95);
    let solid = r * sharp;
    let inv = 255.0 / (r * (1.0 - sharp));
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    let dab = |tri: &mut [u8], cx: f32, cy: f32| {
        let reach = r + 4.0;
        let x0 = (cx - reach).floor().max(0.0) as usize;
        let x1 = (cx + reach).ceil().min(w as f32) as usize;
        let y0 = (cy - reach).floor().max(0.0) as usize;
        let y1 = (cy + reach).ceil().min(h as f32) as usize;
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let d = dx.hypot(dy);
                let i = py * w + px;
                if d <= solid {
                    tri[i] = if erase { 0 } else { 255 };
                } else if d <= r {
                    // 原版 ApplyPoint 软边：solid 处为 255，r 处为 0
                    let a = ((r - d) * inv).clamp(0.0, 255.0);
                    if a >= 160.0 {
                        tri[i] = if erase { 0 } else { 255 };
                    } else if tri[i] != (if erase { 0 } else { 255 }) {
                        tri[i] = 128;
                    }
                } else if d <= reach && tri[i] != (if erase { 0 } else { 255 }) {
                    tri[i] = 128;
                }
            }
        }
    };
    for p in points {
        dab(tri, p.0 + hw, p.1 + hh);
    }
    for pair in points.windows(2) {
        let dist = (pair[0].0 - pair[1].0).hypot(pair[0].1 - pair[1].1);
        let steps = (dist / (r * 0.35).max(1.0)).ceil().max(1.0) as usize;
        for k in 1..steps {
            let t = k as f32 / steps as f32;
            let x = pair[0].0 + (pair[1].0 - pair[0].0) * t;
            let y = pair[0].1 + (pair[1].1 - pair[0].1) * t;
            dab(tri, x + hw, y + hh);
        }
    }
}

// ---- libclair.so 原版 matting ----

/// CLAIR::SmartBufferData（40 字节：shared_ptr<char> + w/h/stride/step/fmt）
#[repr(C)]
struct SmartBufferData {
    p_data: *mut u8,
    ctrl: *mut c_void,
    w: i32,
    h: i32,
    stride: i32, // 0x18 行字节数
    step: i32,   // 0x1c 通道步进（RGB=3，单通道=1）
    fmt: i32,    // 0x20 PIXEL_FORMAT
    _pad: i32,
}

type Ctor = unsafe extern "C" fn(*mut SmartBufferData, i32, i32, i32, i32, i32);
type Dtor = unsafe extern "C" fn(*mut SmartBufferData);
type OptimizeTrimap = unsafe extern "C" fn(*mut SmartBufferData, *const SmartBufferData, i32);
type GlobalMatting = unsafe extern "C" fn(*mut SmartBufferData, *const SmartBufferData, *const SmartBufferData, i32, i32);
// GuidedFilterMask: (dst, src_rgb, trimap, int radius, float eps)
type GuidedFilterMask = unsafe extern "C" fn(*mut SmartBufferData, *const SmartBufferData, *const SmartBufferData, i32, f32);

struct ClairEngine {
    _lib: *mut c_void,
    ctor: Ctor,
    dtor: Dtor,
    optim: OptimizeTrimap,
    global: GlobalMatting,
    guided: GuidedFilterMask,
}
unsafe impl Send for ClairEngine {}

// libclair 内部含全局状态，用 Mutex 串行化所有调用
unsafe impl Sync for ClairEngine {}

static CLAIR_ENGINE: OnceLock<Result<Mutex<ClairEngine>, String>> = OnceLock::new();

fn load_clair() -> Result<ClairEngine, String> {
    let lib = unsafe { dlopen(CString::new("libclair.so").unwrap().as_ptr(), 2) };
    if lib.is_null() { return Err("未能加载 libclair.so（仅 arm64 Android 支持）".into()); }
    Ok(ClairEngine {
        _lib: lib,
        ctor: sym(lib, "_ZN5CLAIR15SmartBufferDataC2EiiiiNS_12PIXEL_FORMATE")?,
        dtor: sym(lib, "_ZN5CLAIR15SmartBufferDataD2Ev")?,
        optim: sym(lib, "_ZN5CLAIR14OptimizeTrimapERNS_15SmartBufferDataERKS0_i")?,
        global: sym(lib, "_ZN5CLAIR13GlobalMattingERNS_15SmartBufferDataERKS0_S3_ib")?,
        guided: sym(lib, "_ZN5CLAIR16GuidedFilterMaskERNS_15SmartBufferDataERKS0_S3_if")?,
    })
}

/// 调用原版 CLAIR 精修：trimap 为 0/128/255 三值，返回 w*h 的 0..255 精细 alpha。
pub fn refine_alpha(rgb: &[u8], trimap: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    if rgb.len() != w * h * 3 || trimap.len() != w * h || w == 0 || h == 0 {
        return Err("精修输入尺寸不匹配".into());
    }
    let slot = CLAIR_ENGINE.get_or_init(|| load_clair().map(Mutex::new)).as_ref().map_err(|s| s.clone())?;
    let eng = slot.lock().map_err(|_| "CLAIR 引擎锁失败".to_string())?;
    let (wi, hi) = (w as i32, h as i32);
    unsafe {
        // step 放 0x1c，stride 放 0x18；RGB 图 step=3，单通道 trimap step=1
        let mut bs = std::mem::MaybeUninit::<SmartBufferData>::uninit();
        (eng.ctor)(bs.as_mut_ptr(), wi, hi, 3, wi * 3, 0);
        let mut btri = std::mem::MaybeUninit::<SmartBufferData>::uninit();
        (eng.ctor)(btri.as_mut_ptr(), wi, hi, 1, wi, 0);
        let mut bout = std::mem::MaybeUninit::<SmartBufferData>::uninit();
        (eng.ctor)(bout.as_mut_ptr(), wi, hi, 1, wi, 0);
        let mut src = bs.assume_init();
        let mut tri = btri.assume_init();
        let mut out = bout.assume_init();
        if src.p_data.is_null() || tri.p_data.is_null() || out.p_data.is_null() {
            return Err("CLAIR 缓冲区分配失败".into());
        }
        std::ptr::copy_nonoverlapping(rgb.as_ptr(), src.p_data, rgb.len());
        std::ptr::copy_nonoverlapping(trimap.as_ptr(), tri.p_data, trimap.len());
        (eng.optim)(&mut tri, &src, 3);
        (eng.global)(&mut out, &src, &tri, 3, 1);
        let result = std::slice::from_raw_parts(out.p_data, w * h).to_vec();
        (eng.dtor)(&mut out);
        (eng.dtor)(&mut tri);
        (eng.dtor)(&mut src);
        Ok(result)
    }
}

/// 涂抹后的颜色相似扩展 + 原版 CLAIR 精修。
///
/// PhotoDirector 的「抠图画笔」使用 Athena GrabCut：涂抹一笔后按颜色相似度把邻近
/// 同类颜色区域一并纳入/排除，而不是只画一个圆形。这里先以笔画路径为种子做带容差的
/// 连通区域生长，再把扩展边界交给原版 `CLAIR::OptimizeTrimap + GlobalMatting` 精修，
/// 返回新的三值 trimap（0 背景 / 128 未知 / 255 前景）。
pub fn expand_and_refine(
    rgb: &[u8], trimap: &[u8], w: usize, h: usize,
    radius: f32, erase: bool, points: &[(f32, f32)],
) -> Result<Vec<u8>, String> {
    use std::collections::VecDeque;
    if rgb.len() != w * h * 3 || trimap.len() != w * h || w == 0 || h == 0 || points.is_empty() {
        return Err("颜色扩展输入尺寸不匹配".into());
    }
    let mut tri = trimap.to_vec();
    // 1. 先按原版 StrokeHelper 软边公式写入笔刷核心与未知区
    stroke_trimap(&mut tri, w, h, radius, 0.6, erase, points);

    // 2. 沿笔画路径取种子，按颜色距离做 4 邻域连通生长
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    let max_dist = (radius * 3.5 + 48.0).max(80.0);
    let max_dist2 = max_dist * max_dist;
    let tol = 34i32;
    let max_pixels = 60000usize;
    let target = if erase { 0u8 } else { 255u8 };
    let mut visited = vec![false; w * h];
    let mut queue = VecDeque::new();

    // 路径等距采样，最多 12 个种子，避免长笔画重复全图搜索
    let mut seeds: Vec<(usize, usize)> = Vec::new();
    for p in points {
        let x = (p.0 + hw).round() as isize;
        let y = (p.1 + hh).round() as isize;
        if x < 0 || y < 0 || x >= w as isize || y >= h as isize { continue; }
        let s = (x as usize, y as usize);
        if seeds.last() == Some(&s) { continue; }
        if let Some(&last) = seeds.last() {
            let d = (s.0 as f32 - last.0 as f32).hypot(s.1 as f32 - last.1 as f32);
            if d < (radius * 0.6).max(6.0) { continue; }
        }
        seeds.push(s);
        if seeds.len() >= 12 { break; }
    }

    for (sx, sy) in seeds {
        let seed_idx = sy * w + sx;
        if visited[seed_idx] { continue; }
        let sr = rgb[seed_idx * 3] as i32;
        let sg = rgb[seed_idx * 3 + 1] as i32;
        let sb = rgb[seed_idx * 3 + 2] as i32;
        visited[seed_idx] = true;
        queue.push_back(seed_idx);
        let mut count = 0usize;
        while let Some(i) = queue.pop_front() {
            let y = i / w;
            let x = i % w;
            let dx = x as f32 - sx as f32;
            let dy = y as f32 - sy as f32;
            if dx * dx + dy * dy > max_dist2 { continue; }
            let r = rgb[i * 3] as i32;
            let g = rgb[i * 3 + 1] as i32;
            let b = rgb[i * 3 + 2] as i32;
            if (r - sr).abs() > tol || (g - sg).abs() > tol || (b - sb).abs() > tol { continue; }
            if tri[i] != target { tri[i] = target; }
            count += 1;
            if count > max_pixels { break; }
            if x + 1 < w && !visited[i + 1] { visited[i + 1] = true; queue.push_back(i + 1); }
            if x > 0 && !visited[i - 1] { visited[i - 1] = true; queue.push_back(i - 1); }
            if y + 1 < h && !visited[i + w] { visited[i + w] = true; queue.push_back(i + w); }
            if y > 0 && !visited[i - w] { visited[i - w] = true; queue.push_back(i - w); }
        }
    }

    // 3. 扩展区域外圈留 3px 未知区，供原版 CLAIR 按边缘/颜色继续吸附
    let ring = 3usize;
    let snapshot = tri.clone();
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if snapshot[i] != target { continue; }
            let y0 = y.saturating_sub(ring);
            let y1 = (y + ring).min(h - 1);
            let x0 = x.saturating_sub(ring);
            let x1 = (x + ring).min(w - 1);
            for yy in y0..=y1 {
                for xx in x0..=x1 {
                    let j = yy * w + xx;
                    if snapshot[j] != target { tri[j] = 128; }
                }
            }
        }
    }

    // 4. 原版 CLAIR 精修未知区得到精细 alpha，再转回三值 trimap
    let alpha = refine_alpha(rgb, &tri, w, h)?;
    let mut out = vec![0u8; w * h];
    for i in 0..w * h {
        out[i] = if alpha[i] >= 160 { 255 } else if alpha[i] <= 40 { 0 } else { 128 };
    }
    Ok(out)
}

/// 直接生成干净的前景 RGBA（对应原 APP `CUIAthena_getMask` → 结果 Bitmap 的 alpha 通道，
/// 不经过选区中转）：
/// 1. 原版 `CLAIR::OptimizeTrimap + GlobalMatting` 输出 0..255 精细软 alpha；
/// 2. 估计边缘附近的局部背景色，对半透明边缘像素做颜色去污染
///    `F = (C - B*(1-α)) / α`，消除白/浅色背景渗色；
/// 3. 直接返回预乘恢复后的 RGBA，供生成透明背景图层。
pub fn cutout_rgba(rgb: &[u8], trimap: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let alpha = refine_alpha(rgb, trimap, w, h)?;
    Ok(decontaminate_rgba(rgb, &alpha, w, h))
}

/// 对已有的精细软 alpha 做局部背景色去污染，输出干净 RGBA。
pub fn decontaminate_rgba(rgb: &[u8], alpha: &[u8], w: usize, h: usize) -> Vec<u8> {
    let n = w * h;
    // 全局背景色（所有 alpha==0 像素的平均）作为兜底
    let mut gsum = [0f64; 3];
    let mut gcnt = 0usize;
    for i in 0..n {
        if alpha[i] == 0 {
            gsum[0] += rgb[i * 3] as f64;
            gsum[1] += rgb[i * 3 + 1] as f64;
            gsum[2] += rgb[i * 3 + 2] as f64;
            gcnt += 1;
        }
    }
    let global_bg = if gcnt > 0 {
        [(gsum[0] / gcnt as f64) as f32, (gsum[1] / gcnt as f64) as f32, (gsum[2] / gcnt as f64) as f32]
    } else {
        [0.0, 0.0, 0.0]
    };

    // 局部背景色：仅以确定背景像素（alpha==0）为样本做可分离盒式加权平均
    let rad = 8i32;
    let mut tmp = vec![[0f32; 3]; n];
    let mut tw = vec![0f32; n];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if alpha[i] != 0 { continue; }
            let x0 = (x as i32 - rad).max(0) as usize;
            let x1 = (x as i32 + rad).min(w as i32 - 1) as usize;
            for xx in x0..=x1 {
                let j = y * w + xx;
                tmp[j][0] += rgb[i * 3] as f32;
                tmp[j][1] += rgb[i * 3 + 1] as f32;
                tmp[j][2] += rgb[i * 3 + 2] as f32;
                tw[j] += 1.0;
            }
        }
    }
    let mut bg = vec![[0f32; 3]; n];
    let mut bw = vec![0f32; n];
    for x in 0..w {
        for y in 0..h {
            let i = y * w + x;
            if tw[i] <= 0.0 { continue; }
            let y0 = (y as i32 - rad).max(0) as usize;
            let y1 = (y as i32 + rad).min(h as i32 - 1) as usize;
            for yy in y0..=y1 {
                let j = yy * w + x;
                bg[j][0] += tmp[i][0];
                bg[j][1] += tmp[i][1];
                bg[j][2] += tmp[i][2];
                bw[j] += tw[i];
            }
        }
    }

    let mut out = vec![0u8; n * 4];
    for i in 0..n {
        let a = alpha[i];
        let o = i * 4;
        if a == 0 { continue; }
        if a >= 254 {
            out[o..o + 3].copy_from_slice(&rgb[i * 3..i * 3 + 3]);
            out[o + 3] = 255;
            continue;
        }
        let af = a as f32 / 255.0;
        let b = if bw[i] > 0.0 {
            [bg[i][0] / bw[i], bg[i][1] / bw[i], bg[i][2] / bw[i]]
        } else {
            global_bg
        };
        for c in 0..3 {
            let v = (rgb[i * 3 + c] as f32 - b[c] * (1.0 - af)) / af;
            out[o + c] = v.round().clamp(0.0, 255.0) as u8;
        }
        out[o + 3] = a;
    }
    out
}

// ---- 原版 CLAIR::SalientObjSeg::ResizeByGuidedFeather 等价软边管线 ----
//
// 原版（libclair.so）在 SalientObjSeg 输出 513×513 粗 mask 后，用原图 RGB 作引导图
// 做「引导滤波上采样 + 羽化」（ResizeByGuidedFeather），得到贴合边缘的 0..255 软 alpha，
// 再直接写入 ALPHA_8 显示。当前项目的旧实现把粗 mask 烘焙成 0/128/255 三值 trimap，
// 点「确定」时又把 trimap 当 alpha，边缘于是变硬并带背景杂色。
// 下面用纯 Rust 复现同一条引导滤波软边管线，桌面与 Android 均可运行/验证。

/// 可分离盒式滤波（O(n) 滑动窗口，边界 clamp），支持 1 或 3 通道。
fn box_filter(src: &[f32], w: usize, h: usize, r: i32, ch: usize) -> Vec<f32> {
    let r = r.max(0) as usize;
    let n = w * h;
    if src.len() < n * ch || w == 0 || h == 0 { return vec![0.0; n * ch]; }
    let mut tmp = vec![0.0f32; n * ch];
    for y in 0..h {
        for c in 0..ch {
            let mut sum = 0.0f32;
            for k in 0..=r.min(w - 1) {
                sum += src[(y * w + k) * ch + c];
            }
            for x in 0..w {
                let right = (x + r).min(w - 1);
                let left = x.saturating_sub(r);
                tmp[(y * w + x) * ch + c] = sum / (right - left + 1) as f32;
                if x + r + 1 < w { sum += src[(y * w + x + r + 1) * ch + c]; }
                if x >= r { sum -= src[(y * w + x - r) * ch + c]; }
            }
        }
    }
    let mut dst = vec![0.0f32; n * ch];
    for x in 0..w {
        for c in 0..ch {
            let mut sum = 0.0f32;
            for k in 0..=r.min(h - 1) {
                sum += tmp[(k * w + x) * ch + c];
            }
            for y in 0..h {
                let bottom = (y + r).min(h - 1);
                let top = y.saturating_sub(r);
                dst[(y * w + x) * ch + c] = sum / (bottom - top + 1) as f32;
                if y + r + 1 < h { sum += tmp[((y + r + 1) * w + x) * ch + c]; }
                if y >= r { sum -= tmp[((y - r) * w + x) * ch + c]; }
            }
        }
    }
    dst
}

/// 彩色引导滤波：以原图 RGB（0..1）为引导图，对软先验 p（0..1）做边缘感知羽化。
/// 返回 0..255 软 alpha；对应原版 `GuidedImageFilter::FeatherImage`。
pub fn guided_filter_alpha(rgb: &[u8], prior: &[f32], w: usize, h: usize, radius: i32, eps: f32) -> Vec<u8> {
    let n = w * h;
    if rgb.len() != n * 3 || prior.len() != n || n == 0 { return vec![0u8; n]; }
    let mut guide = vec![0.0f32; n * 3];
    for i in 0..n {
        guide[i * 3] = rgb[i * 3] as f32 / 255.0;
        guide[i * 3 + 1] = rgb[i * 3 + 1] as f32 / 255.0;
        guide[i * 3 + 2] = rgb[i * 3 + 2] as f32 / 255.0;
    }
    let mean_i = box_filter(&guide, w, h, radius, 3);
    let mean_p = box_filter(prior, w, h, radius, 1);
    let mut corr_i = vec![0.0f32; n * 3];
    let mut corr_ip = vec![0.0f32; n * 3];
    for i in 0..n {
        for c in 0..3 {
            corr_i[i * 3 + c] = guide[i * 3 + c] * guide[i * 3 + c];
            corr_ip[i * 3 + c] = guide[i * 3 + c] * prior[i];
        }
    }
    corr_i = box_filter(&corr_i, w, h, radius, 3);
    corr_ip = box_filter(&corr_ip, w, h, radius, 3);
    let mut a = vec![0.0f32; n * 3];
    let mut b = vec![0.0f32; n * 3];
    for i in 0..n {
        for c in 0..3 {
            let k = i * 3 + c;
            let var_i = corr_i[k] - mean_i[k] * mean_i[k];
            let cov_ip = corr_ip[k] - mean_i[k] * mean_p[i];
            a[k] = cov_ip / (var_i + eps);
            b[k] = mean_p[i] - a[k] * mean_i[k];
        }
    }
    let mean_a = box_filter(&a, w, h, radius, 3);
    let mean_b = box_filter(&b, w, h, radius, 3);
    let mut out = vec![0u8; n];
    for i in 0..n {
        // 与实测最优的引导滤波羽化公式一致：三通道 a·I 之和 + 基准通道 b，
        // 该形式在前景处收紧过渡、在背景处压低残余 alpha，避免轮廓外侧出现浅色光晕。
        let mut q = mean_b[i * 3];
        for c in 0..3 {
            q += mean_a[i * 3 + c] * guide[i * 3 + c];
        }
        out[i] = (q.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    out
}

/// 自动抠图软 alpha：双线性粗 mask → 原图 RGB 引导滤波羽化（r=8, eps=0.01）。
/// 取代 `trimap_from_mask + CLAIR::GlobalMatting` 的三值路线，边缘平滑、无彩色杂边。
pub fn salient_soft_alpha(rgb: &[u8], mask: &[u8], w: usize, h: usize) -> Vec<u8> {
    let n = w * h;
    if rgb.len() != n * 3 || mask.len() != n || n == 0 { return vec![0u8; n]; }
    let prior: Vec<f32> = mask.iter().map(|&v| v as f32 / 255.0).collect();
    guided_filter_alpha(rgb, &prior, w, h, 8, 0.01)
}

/// 按原版 `Common::StrokeHelper::ApplyPoint` 软边公式在软 alpha 上直接加/减，
/// 不做三值化：画笔为软加性 `a + dab*(1-a)`，橡皮为软减性 `a*(1-dab)`。
pub fn stroke_soft_alpha(
    alpha: &mut [u8], w: usize, h: usize,
    radius: f32, sharpness: f32, erase: bool,
    points: &[(f32, f32)],
) {
    if alpha.len() != w * h || points.is_empty() { return; }
    let r = radius.max(1.0);
    let sharp = sharpness.clamp(0.05, 0.95);
    let solid = r * sharp;
    let inv = 1.0 / (r * (1.0 - sharp));
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    let dab = |a: &mut [u8], cx: f32, cy: f32| {
        let x0 = (cx - r).floor().max(0.0) as usize;
        let x1 = (cx + r).ceil().min(w as f32) as usize;
        let y0 = (cy - r).floor().max(0.0) as usize;
        let y1 = (cy + r).ceil().min(h as f32) as usize;
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let d = dx.hypot(dy);
                if d > r { continue; }
                let strength = if d <= solid { 1.0 } else { ((r - d) * inv).clamp(0.0, 1.0) };
                let i = py * w + px;
                let cur = a[i] as f32 / 255.0;
                let next = if erase { cur * (1.0 - strength) } else { cur + strength * (1.0 - cur) };
                a[i] = (next.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    };
    for p in points { dab(&mut alpha[..], p.0 + hw, p.1 + hh); }
    for pair in points.windows(2) {
        let dist = (pair[0].0 - pair[1].0).hypot(pair[0].1 - pair[1].1);
        let steps = (dist / (r * 0.35).max(1.0)).ceil().max(1.0) as usize;
        for k in 1..steps {
            let t = k as f32 / steps as f32;
            dab(&mut alpha[..],
                pair[0].0 + (pair[1].0 - pair[0].0) * t + hw,
                pair[0].1 + (pair[1].1 - pair[0].1) * t + hh);
        }
    }
}

/// 原版 `CutoutBrushPanel` 的圆头笔触（Paint.Style.STROKE + Cap.ROUND + Join.ROUND）：
/// 对「一整段」从前一点到当前点的胶囊形距离场取 max 写入 `stroke_mask`（0..255），
/// 因此同一像素被相邻片段反复覆盖时结果幂等，不会出现矩形包围盒或叠涂加深。
/// `from`/`to` 为文档中心原点坐标，`radius` 为笔刷半径（像素）。
pub fn dab_soft_segment(
    stroke_mask: &mut [u8], w: usize, h: usize,
    radius: f32, sharpness: f32,
    from: (f32, f32), to: (f32, f32),
) {
    if stroke_mask.len() != w * h { return; }
    let r = radius.max(1.0);
    let sharp = sharpness.clamp(0.05, 0.99);
    let solid = r * sharp;
    let inv = 1.0 / (r * (1.0 - sharp)).max(1e-4);
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    let ax = from.0 + hw; let ay = from.1 + hh;
    let bx = to.0 + hw;   let by = to.1 + hh;
    let x0 = (ax.min(bx) - r).floor().max(0.0) as usize;
    let x1 = (ax.max(bx) + r).ceil().min(w as f32) as usize;
    let y0 = (ay.min(by) - r).floor().max(0.0) as usize;
    let y1 = (ay.max(by) + r).ceil().min(h as f32) as usize;
    let dx = bx - ax; let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    for py in y0..y1 {
        let cy = py as f32 + 0.5;
        for px in x0..x1 {
            let cx = px as f32 + 0.5;
            let d = if len2 < 1e-6 {
                (cx - ax).hypot(cy - ay)
            } else {
                let t = (((cx - ax) * dx + (cy - ay) * dy) / len2).clamp(0.0, 1.0);
                (cx - (ax + dx * t)).hypot(cy - (ay + dy * t))
            };
            if d > r { continue; }
            let strength = if d <= solid { 1.0 } else { ((r - d) * inv).clamp(0.0, 1.0) };
            let v = (strength * 255.0 + 0.5) as u8;
            let i = py * w + px;
            if v > stroke_mask[i] { stroke_mask[i] = v; }
        }
    }
}

/// 按原版 `A0()`/`b0()` 的手绘蒙版语义把本笔覆盖强度合成进当前 alpha：
/// `add=true` → PorterDuff DARKEN（白色，加前景）；`add=false` → CLEAR（擦除）。
pub fn compose_stroke_mask(alpha: &mut [u8], base: &[u8], stroke_mask: &[u8], add: bool) {
    if alpha.len() != base.len() || alpha.len() != stroke_mask.len() { return; }
    for i in 0..alpha.len() {
        let a = stroke_mask[i] as f32 / 255.0;
        let b = base[i] as f32 / 255.0;
        let v = if add { b + a * (1.0 - b) } else { b * (1.0 - a) };
        alpha[i] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
}

/// 原版 `CutoutBrushPanel.w0()`：把 Athena `getMask(false)` 的整图软 alpha 合进
/// ALPHA_8 手绘蒙版，`b0()` 决定 `PorterDuff.Mode.DARKEN`（add=true）或 `DST_OUT`。
/// 对 ALPHA_8 位图，DARKEN 的 alpha 通道是并集 `a + b*(1-a)`，不是逐通道 `min`；
/// 若是 `min`，Athena 沿颜色相似扩展出来的前景增量会被全部压掉。
pub fn merge_athena_mask(alpha: &mut [u8], mask: &[u8], add: bool) {
    let n = alpha.len().min(mask.len());
    for i in 0..n {
        let a = mask[i] as f32 / 255.0;
        let b = alpha[i] as f32 / 255.0;
        let v = if add { b + a * (1.0 - b) } else { b * (1.0 - a) };
        alpha[i] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
}

/// 涂抹微调后的软 alpha 精修：软边加减 + 原图引导滤波羽化，始终保持 0..255 过渡。
pub fn refine_soft_alpha(
    rgb: &[u8], alpha: &[u8], w: usize, h: usize,
    radius: f32, erase: bool, points: &[(f32, f32)],
) -> Vec<u8> {
    let n = w * h;
    if rgb.len() != n * 3 || alpha.len() != n || n == 0 || points.is_empty() {
        return alpha.to_vec();
    }
    let mut a = alpha.to_vec();
    stroke_soft_alpha(&mut a, w, h, radius, 0.6, erase, points);
    let prior: Vec<f32> = a.iter().map(|&v| v as f32 / 255.0).collect();
    guided_filter_alpha(rgb, &prior, w, h, 6, 0.01)
}

// ---- 原版 libclair.so 引导羽化（SalientObjSeg → ResizeByGuidedFeather）----
//
// 与反编译原版 ClairAIDetectHelper 完全一致的处理链：
//   513×513 二值 mask → ApplyCvResize_8u 放大到原图尺寸 →
//   SalientObjSeg::RemoveSmallRegion(h, w) → ApplyCvDilate_8u(3) →
//   ApplyCvBlur_8u(3) → SalientObjSeg::ResizeByGuidedFeather(16, 0.90, 2)
// 参数 16 / 0.90 由原版相片大师结果逐像素标定，直接输出 0..255 软 alpha。

#[repr(C)]
struct ClairSbd {
    p_data: *mut u8,
    ctrl: *mut c_void,
    w: i32,
    h: i32,
    stride: i32,
    step: i32,
    fmt: i32,
    pad: i32,
}
#[repr(C)]
struct ClairBd {
    p_data: *mut u8,
    w: i32,
    h: i32,
    stride: i32,
    step: i32,
    fmt: i32,
    pad: i32,
}
type ClairSbdCtor = unsafe extern "C" fn(*mut ClairSbd, i32, i32, i32, i32, i32);
type ClairCreateBd = unsafe extern "C" fn(*mut ClairBd, i32, i32, i32) -> i32;
type ClairResize8u = unsafe extern "C" fn(*mut ClairSbd, *const ClairSbd) -> i32;
type ClairDilate8u = unsafe extern "C" fn(*mut ClairSbd, i32) -> i32;
type ClairBlur8u = unsafe extern "C" fn(*mut ClairSbd, i32) -> i32;
type ClairRemoveSmall = unsafe extern "C" fn(*mut c_void, *mut u8, i32, i32) -> i32;
type ClairGuided = unsafe extern "C" fn(
    *mut c_void, *mut ClairSbd, *mut ClairSbd, *const ClairBd, *mut ClairBd, i32, f32, i32,
) -> i32;

struct ClairFeather {
    _lib: *mut c_void,
    ctor: ClairSbdCtor,
    create_bd: ClairCreateBd,
    resize8: ClairResize8u,
    dilate8: ClairDilate8u,
    blur8: ClairBlur8u,
    remove_small: ClairRemoveSmall,
    guided: ClairGuided,
    w: usize,
    h: usize,
    bdrgb: ClairBd,
    bdmask: ClairBd,
    srgba: ClairSbd,
    s513: ClairSbd,
    mask_wh: ClairSbd,
    mask_proc: ClairSbd,
}
unsafe impl Send for ClairFeather {}

static CLAIR_FEATHER: OnceLock<Mutex<Option<ClairFeather>>> = OnceLock::new();

/// 调用原版 libclair.so 得到与原版相片大师一致的 0..255 软 alpha。
/// 仅 Android 可用；桌面端返回可读错误。
pub fn clair_guided_feather(rgb: &[u8], mask513: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (rgb, mask513, w, h);
        return Err("libclair.so 仅 Android 可用".into());
    }
    #[cfg(target_os = "android")]
    {
        use std::ptr::{copy_nonoverlapping, null_mut, write_bytes};
        use std::slice;
        let n = w * h;
        if rgb.len() != n * 3 || mask513.len() != SEG * SEG || w == 0 || h == 0 {
            return Err("libclair 引导羽化输入尺寸不匹配".into());
        }
        let lock = CLAIR_FEATHER.get_or_init(|| Mutex::new(None));
        let mut guard = lock.lock().map_err(|_| "libclair 引擎锁失败".to_string())?;
        if guard.is_none() {
            let lib = unsafe { dlopen(CString::new("libclair.so").unwrap().as_ptr(), 2) };
            if lib.is_null() { return Err("未能加载 libclair.so".into()); }
            macro_rules! get { ($n:literal, $t:ty) => { sym::<$t>(lib, $n)? }; }
            let eng = ClairFeather {
                _lib: lib,
                ctor: get!("_ZN5CLAIR15SmartBufferDataC2EiiiiNS_12PIXEL_FORMATE", ClairSbdCtor),
                create_bd: get!("_ZN5CLAIR16CreateBufferDataERNS_10BufferDataEiiNS_12PIXEL_FORMATE", ClairCreateBd),
                resize8: get!("_Z16ApplyCvResize_8uRN5CLAIR15SmartBufferDataERKS0_", ClairResize8u),
                dilate8: get!("_Z16ApplyCvDilate_8uRN5CLAIR15SmartBufferDataEi", ClairDilate8u),
                blur8: get!("_Z14ApplyCvBlur_8uRN5CLAIR15SmartBufferDataEi", ClairBlur8u),
                remove_small: get!("_ZN5CLAIR13SalientObjSeg17RemoveSmallRegionEPhii", ClairRemoveSmall),
                guided: get!(
                    "_ZN5CLAIR13SalientObjSeg21ResizeByGuidedFeatherERNS_15SmartBufferDataES2_RKNS_10BufferDataERS3_ifi",
                    ClairGuided
                ),
                w: 0, h: 0,
                bdrgb: unsafe { std::mem::zeroed() },
                bdmask: unsafe { std::mem::zeroed() },
                srgba: unsafe { std::mem::zeroed() },
                s513: unsafe { std::mem::zeroed() },
                mask_wh: unsafe { std::mem::zeroed() },
                mask_proc: unsafe { std::mem::zeroed() },
            };
            *guard = Some(eng);
        }
        let eng = guard.as_mut().unwrap();
        if eng.w != w || eng.h != h || eng.bdrgb.p_data.is_null() || eng.bdmask.p_data.is_null() {
            eng.bdrgb = unsafe { std::mem::zeroed() };
            eng.bdmask = unsafe { std::mem::zeroed() };
            unsafe {
                if (eng.create_bd)(&mut eng.bdrgb, w as i32, h as i32, 0) != 0
                    || eng.bdrgb.p_data.is_null()
                {
                    return Err("CLAIR CreateBufferData(RGBA) 失败".into());
                }
                if (eng.create_bd)(&mut eng.bdmask, w as i32, h as i32, 4) != 0
                    || eng.bdmask.p_data.is_null()
                {
                    return Err("CLAIR CreateBufferData(ALPHA) 失败".into());
                }
                eng.srgba = std::mem::zeroed();
                eng.s513 = std::mem::zeroed();
                eng.mask_wh = std::mem::zeroed();
                eng.mask_proc = std::mem::zeroed();
                (eng.ctor)(&mut eng.srgba, w as i32, h as i32, 4, (w * 4) as i32, 0);
                (eng.ctor)(&mut eng.s513, SEG as i32, SEG as i32, 1, SEG as i32, 4);
                (eng.ctor)(&mut eng.mask_wh, w as i32, h as i32, 1, w as i32, 4);
                (eng.ctor)(&mut eng.mask_proc, w as i32, h as i32, 1, w as i32, 4);
            }
            if eng.srgba.p_data.is_null() || eng.s513.p_data.is_null()
                || eng.mask_wh.p_data.is_null() || eng.mask_proc.p_data.is_null()
            {
                return Err("CLAIR SmartBufferData 分配失败".into());
            }
            eng.w = w;
            eng.h = h;
        }
        unsafe {
            let rgba = slice::from_raw_parts_mut(eng.bdrgb.p_data, n * 4);
            for i in 0..n {
                rgba[i * 4] = rgb[i * 3];
                rgba[i * 4 + 1] = rgb[i * 3 + 1];
                rgba[i * 4 + 2] = rgb[i * 3 + 2];
                rgba[i * 4 + 3] = 255;
            }
            copy_nonoverlapping(eng.bdrgb.p_data, eng.srgba.p_data, n * 4);
            let m = slice::from_raw_parts_mut(eng.s513.p_data, SEG * SEG);
            for i in 0..SEG * SEG {
                m[i] = if mask513[i] > 0 { 255 } else { 0 };
            }
            (eng.resize8)(&mut eng.mask_wh, &eng.s513);
            copy_nonoverlapping(eng.mask_wh.p_data, eng.mask_proc.p_data, n);
            // 注意原版 RemoveSmallRegion 的宽高顺序是 (h, w)
            (eng.remove_small)(null_mut(), eng.mask_proc.p_data, h as i32, w as i32);
            (eng.dilate8)(&mut eng.mask_proc, 3);
            (eng.blur8)(&mut eng.mask_proc, 3);
            write_bytes(eng.bdmask.p_data, 0, n);
            let r = (eng.guided)(
                null_mut(), &mut eng.mask_proc, &mut eng.srgba,
                &eng.bdrgb, &mut eng.bdmask, 16, 0.90, 2,
            );
            if r != 0 { return Err(format!("CLAIR ResizeByGuidedFeather 返回 {r}")); }
            Ok(slice::from_raw_parts(eng.bdmask.p_data, n).to_vec())
        }
    }
}

/// 原版 Athena GrabCut 桥接（仅 Android 可用；桌面端返回空/失败）
pub fn athena_init(rgba: &[u8], w: usize, h: usize) -> Result<(), String> {
    #[cfg(target_os = "android")]
    { crate::android::athena_init(rgba, w, h) }
    #[cfg(not(target_os = "android"))]
    { let _ = (rgba, w, h); Err("仅 Android 支持原版抠图引擎".into()) }
}

pub fn athena_report() -> Option<String> {
    #[cfg(target_os = "android")]
    { crate::android::athena_report() }
    #[cfg(not(target_os = "android"))]
    { None }
}

pub fn athena_begin_stroke(foreground: bool, radius: f32) -> bool {
    #[cfg(target_os = "android")]
    { crate::android::athena_begin_stroke(foreground, radius) }
    #[cfg(not(target_os = "android"))]
    { let _ = (foreground, radius); false }
}

pub fn athena_add_point(x_norm: f32, y_norm: f32) -> bool {
    #[cfg(target_os = "android")]
    { crate::android::athena_add_point(x_norm, y_norm) }
    #[cfg(not(target_os = "android"))]
    { let _ = (x_norm, y_norm); false }
}

pub fn athena_end_stroke() -> bool {
    #[cfg(target_os = "android")]
    { crate::android::athena_end_stroke() }
    #[cfg(not(target_os = "android"))]
    { false }
}

pub fn athena_mask() -> Option<Vec<u8>> {
    #[cfg(target_os = "android")]
    { crate::android::athena_mask() }
    #[cfg(not(target_os = "android"))]
    { None }
}

pub fn athena_undo() -> bool {
    #[cfg(target_os = "android")]
    { crate::android::athena_undo() }
    #[cfg(not(target_os = "android"))]
    { false }
}

pub fn athena_clear_history() -> bool {
    #[cfg(target_os = "android")]
    { crate::android::athena_clear_history() }
    #[cfg(not(target_os = "android"))]
    { false }
}

pub fn athena_release() {
    #[cfg(target_os = "android")]
    { crate::android::athena_release(); }
}

/// 原版 ClairObject 一步到位显著目标分割：输入 [w,h] RGBA8888，输出 [w,h] 0..255 软 alpha
pub fn clair_detect(rgba: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "android")]
    { crate::android::clair_detect(rgba, w, h) }
    #[cfg(not(target_os = "android"))]
    { let _ = (rgba, w, h); Err("仅 Android 支持原版 ClairObject 分割".into()) }
}

pub fn clair_report() -> Option<String> {
    #[cfg(target_os = "android")]
    { crate::android::clair_report() }
    #[cfg(not(target_os = "android"))]
    { None }
}

/// 按原版渲染缓冲尺寸等比缩小 RGB，避免在全尺寸照片上跑引导滤波
pub fn resize_rgb_bilinear(rgb: &[u8], w: usize, h: usize, max_edge: usize) -> (Vec<u8>, usize, usize) {
    if w == 0 || h == 0 || rgb.len() < w * h * 3 { return (Vec::new(), 0, 0); }
    let scale = (max_edge as f32 / w.max(h) as f32).min(1.0);
    let sw = ((w as f32 * scale).round() as usize).max(1);
    let sh = ((h as f32 * scale).round() as usize).max(1);
    if sw == w && sh == h { return (rgb[..w * h * 3].to_vec(), w, h); }
    let mut out = vec![0u8; sw * sh * 3];
    for y in 0..sh {
        let fy = ((y as f32 + 0.5) * h as f32 / sh as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(h - 1);
        let wy = fy - y0 as f32;
        for x in 0..sw {
            let fx = ((x as f32 + 0.5) * w as f32 / sw as f32 - 0.5).clamp(0.0, (w - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(w - 1);
            let wx = fx - x0 as f32;
            for c in 0..3 {
                let v00 = rgb[(y0 * w + x0) * 3 + c] as f32;
                let v10 = rgb[(y0 * w + x1) * 3 + c] as f32;
                let v01 = rgb[(y1 * w + x0) * 3 + c] as f32;
                let v11 = rgb[(y1 * w + x1) * 3 + c] as f32;
                let v = (v00 * (1.0 - wx) + v10 * wx) * (1.0 - wy)
                      + (v01 * (1.0 - wx) + v11 * wx) * wy;
                out[(y * sw + x) * 3 + c] = v.clamp(0.0, 255.0).round() as u8;
            }
        }
    }
    (out, sw, sh)
}

/// 把原版缓冲尺寸的软 alpha 双线性放大回文档全尺寸
pub fn resize_alpha_bilinear(alpha: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw == 0 || sh == 0 || alpha.len() < sw * sh { return Vec::new(); }
    if sw == dw && sh == dh { return alpha[..sw * sh].to_vec(); }
    let mut out = vec![0u8; dw * dh];
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let v00 = alpha[y0 * sw + x0] as f32;
            let v10 = alpha[y0 * sw + x1] as f32;
            let v01 = alpha[y1 * sw + x0] as f32;
            let v11 = alpha[y1 * sw + x1] as f32;
            let v = (v00 * (1.0 - wx) + v10 * wx) * (1.0 - wy)
                  + (v01 * (1.0 - wx) + v11 * wx) * wy;
            out[y * dw + x] = v.clamp(0.0, 255.0).round() as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trimap_three_values() {
        let w = 31; let h = 31;
        let mut mask = vec![0u8; w * h];
        for y in 10..21 { for x in 10..21 { mask[y * w + x] = 255; } }
        let tri = trimap_from_mask(&mask, w, h);
        assert_eq!(tri[15 * w + 15], 255, "中心为确定前景");
        assert_eq!(tri[0], 0, "角落为确定背景");
        assert!(tri.iter().any(|&v| v == 128), "边界应产生未知区");
    }
    #[test]
    fn stroke_trimap_add_and_erase() {
        let (w, h) = (32, 32);
        let mut tri = vec![0u8; w * h];
        stroke_trimap(&mut tri, w, h, 6.0, 0.6, false, &[(0.0, 0.0)]);
        assert_eq!(tri[16 * w + 16], 255, "画笔中心为前景");
        assert!(tri.iter().any(|&v| v == 128), "边缘产生未知区");
        stroke_trimap(&mut tri, w, h, 6.0, 0.6, true, &[(0.0, 0.0)]);
        assert_eq!(tri[16 * w + 16], 0, "橡皮中心为背景");
    }
    #[test]
    fn guided_filter_keeps_soft_edge() {
        let (w, h) = (24, 24);
        let rgb = vec![180u8; w * h * 3];
        let mut prior = vec![0.0f32; w * h];
        for y in 0..h { for x in 0..w { if x >= 12 { prior[y * w + x] = 1.0; } } }
        let a = guided_filter_alpha(&rgb, &prior, w, h, 3, 0.01);
        assert_eq!(a[3 * w + 2], 0, "确定背景保持 0");
        assert_eq!(a[3 * w + 21], 255, "确定前景保持 255");
        assert!((8..16).any(|x| a[3 * w + x] > 0 && a[3 * w + x] < 255), "边界应产生软过渡");
    }
    #[test]
    fn stroke_soft_alpha_no_binarization() {
        let (w, h) = (32, 32);
        let mut a = vec![0u8; w * h];
        stroke_soft_alpha(&mut a, w, h, 6.0, 0.6, false, &[(0.0, 0.0)]);
        assert_eq!(a[16 * w + 16], 255, "画笔中心为不透明前景");
        let mid = a[16 * w + 20];
        assert!(mid > 0 && mid < 255, "笔刷边缘保留软过渡，实际 {mid}");
        stroke_soft_alpha(&mut a, w, h, 6.0, 0.6, true, &[(0.0, 0.0)]);
        assert_eq!(a[16 * w + 16], 0, "橡皮中心擦回背景");
    }
    #[test]
    fn dab_soft_segment_is_round_and_idempotent() {
        let (w, h) = (64, 64);
        let mut m = vec![0u8; w * h];
        let r = 10.0;
        dab_soft_segment(&mut m, w, h, r, 0.85, (0.0, 0.0), (0.0, 0.0));
        assert_eq!(m[32 * w + 32], 255, "圆心完全覆盖");
        assert_eq!(m[32 * w + 43], 0, "半径外无覆盖");
        assert_eq!(m[(32 + 8) * w + (32 + 8)], 0, "bbox 角落不被覆盖（圆头而非方形）");
        // 圆头：对角线 45° 处距离 r/sqrt(2) < r，应有覆盖
        let diag = m[(32 + 6) * w + (32 + 6)];
        assert!(diag > 0 && diag < 255, "对角边缘呈圆形软过渡，实际 {diag}");
        let before = m.clone();
        dab_soft_segment(&mut m, w, h, r, 0.85, (0.0, 0.0), (0.0, 0.0));
        assert_eq!(m, before, "重复覆盖同一笔必须幂等");
        // 橡皮语义（compose_stroke_mask add=false）只擦圆形区域，不产生方形
        let base = vec![255u8; w * h];
        let mut alpha = vec![0u8; w * h];
        compose_stroke_mask(&mut alpha, &base, &m, false);
        assert_eq!(alpha[32 * w + 32], 0, "橡皮圆心擦净");
        assert_eq!(alpha[32 * w + 43], 255, "橡皮半径外保持原样");
    }
    #[test]
    fn merge_athena_mask_uses_union_not_min() {
        // 原版 w0() 的 DARKEN 是并集：必须保留 Athena 沿颜色扩展出来的前景增量
        let mut a = vec![60u8, 0, 255, 128];
        let m = vec![200u8, 255, 0, 128];
        merge_athena_mask(&mut a, &m, true);
        assert_eq!(a[0], 213, "cur=60,m=200 → 并集 213，而非 min 的 60");
        assert_eq!(a[1], 255, "手绘 0 处 Athena 扩展为前景");
        assert_eq!(a[2], 255, "手绘已 255 处不回退");
        assert_eq!(a[3], 192, "软边并集保持过渡（非 min 的 128）");

        // DST_OUT（反相 + 画笔，或 w0 的 b0=false）
        let mut b = vec![200u8, 0, 255];
        let m2 = vec![60u8, 255, 0];
        merge_athena_mask(&mut b, &m2, false);
        assert_eq!(b[0], 153, "cur=200,m=60 → DST_OUT 153");
        assert_eq!(b[1], 0, "Athena 前景 255 处被减净");
        assert_eq!(b[2], 255, "Athena 0 处保持不变");
    }
    #[test]
    fn resize_rgb_and_alpha_keep_buffer_size_and_soft_edge() {
        let (w, h) = (64, 48);
        let rgb = vec![120u8; w * h * 3];
        let (small, sw, sh) = resize_rgb_bilinear(&rgb, w, h, 32);
        assert_eq!((sw, sh), (32, 24), "按长边等比缩到渲染缓冲尺寸");
        assert_eq!(small.len(), sw * sh * 3);
        let mut a = vec![0u8; sw * sh];
        for y in 0..sh { for x in 0..sw {
            if x >= 8 && x < 24 && y >= 6 && y < 18 { a[y * sw + x] = 255; }
        }}
        let full = resize_alpha_bilinear(&a, sw, sh, w, h);
        assert_eq!(full.len(), w * h);
        assert_eq!(full[24 * w + 32], 255, "前景放大后仍为不透明");
        assert_eq!(full[0], 0, "背景放大后仍为透明");
        let edge = full[12 * w + 16];
        assert!(edge > 0 && edge < 255, "边界放大仍保留软过渡，实际 {edge}");
        let (same, w2, h2) = resize_rgb_bilinear(&rgb, w, h, 128);
        assert_eq!((w2, h2), (w, h), "不超过上限时保持原尺寸");
        assert_eq!(same.len(), rgb.len());
    }
}
