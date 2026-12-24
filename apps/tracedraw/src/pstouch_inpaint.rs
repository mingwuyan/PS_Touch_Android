//! PS Touch「AI 消除」的端侧推理桥（A 方案：复用 PhotoDirector 自带的
//! arm64 `libtensorflowlite_c.so`，内含 LaMa 傅里叶卷积所需的 Complex / IRFFT2D
//! 自定义算子）。模型是 512×512 固定输入的 TFLite FlatBuffer：
//!   Input0 [1,512,512,3] f32 = 0..255 RGB
//!   Input1 [1,512,512,1] f32 = 0..255 涂鸦掩码（白=要消除）
//!   Output [1,512,512,3] f32 = 0..1 RGB（乘 255 得 0..255）
//!
//! 运行时通过 `dlopen` 按需加载，桌面编译不依赖该库；模型缺失或库不可用时
//! 返回可读错误，由界面提示用户，不影响其它功能。

use std::ffi::{c_char, c_void, CString};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const TILE: usize = 512;
const STEP: usize = 448; // 64px 重叠
const FEATHER: usize = 32;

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

extern "C" {
    fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

struct Engine {
    _lib: *mut c_void,
    _model: *mut TfLiteModel,
    _options: *mut TfLiteOptions,
    interp: *mut TfLiteInterpreter,
    in_rgb: *mut TfLiteTensor,
    in_mask: *mut TfLiteTensor,
    out: *const TfLiteTensor,
    copy_from: CopyFrom,
    copy_to: CopyTo,
    invoke: Invoke,
    buf_rgb: Vec<f32>,
    buf_mask: Vec<f32>,
    buf_out: Vec<f32>,
}

// 解释器只在 Mutex 保护的单一线程上使用；裸指针仅为 FFI 句柄。
unsafe impl Send for Engine {}

fn sym<T>(lib: *mut c_void, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = unsafe { dlsym(lib, c.as_ptr()) };
    if p.is_null() {
        Err(format!("libtensorflowlite_c.so 缺少符号 {name}"))
    } else {
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
    }
}

fn model_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("PSTOUCH_INPAINT_MODEL") {
        return Ok(PathBuf::from(p));
    }
    let dir = std::env::var("TRACEDRAW_CONFIG_DIR")
        .map_err(|_| "未找到模型目录（TRACEDRAW_CONFIG_DIR 未设置）".to_string())?;
    let primary = PathBuf::from(&dir).join("inpaint.tflite");
    if primary.exists() {
        return Ok(primary);
    }
    let nested = PathBuf::from(dir).join("files").join("inpaint.tflite");
    if nested.exists() {
        return Ok(nested);
    }
    Ok(primary)
}

fn load_engine() -> Result<Engine, String> {
    let path = model_path()?;
    if !path.exists() {
        return Err(format!("AI 消除模型不存在：{}", path.display()));
    }
    let lib_name = CString::new("libtensorflowlite_c.so").unwrap();
    let lib = unsafe { dlopen(lib_name.as_ptr(), 2 /* RTLD_NOW */) };
    if lib.is_null() {
        return Err("未能加载 libtensorflowlite_c.so（仅 arm64 Android 支持）".into());
    }
    macro_rules! get {
        ($n:literal, $t:ty) => { sym::<$t>(lib, $n)? };
    }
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

    let cp = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "模型路径含非法字节".to_string())?;
    let model = unsafe { create_model(cp.as_ptr()) };
    if model.is_null() { return Err("模型加载失败".into()); }
    let options = unsafe { create_options() };
    if options.is_null() { return Err("解释器选项创建失败".into()); }
    unsafe { set_threads(options, 4) };
    let interp = unsafe { create_interp(model, options) };
    if interp.is_null() { return Err("解释器创建失败".into()); }
    if unsafe { allocate(interp) } != 0 { return Err("张量分配失败".into()); }
    let in_rgb = unsafe { get_input(interp, 0) };
    let in_mask = unsafe { get_input(interp, 1) };
    let out = unsafe { get_output(interp, 0) };
    if in_rgb.is_null() || in_mask.is_null() || out.is_null() {
        return Err("模型输入输出张量异常".into());
    }
    Ok(Engine {
        _lib: lib, _model: model, _options: options, interp,
        in_rgb, in_mask, out, copy_from, copy_to, invoke,
        buf_rgb: vec![0.0; TILE * TILE * 3],
        buf_mask: vec![0.0; TILE * TILE],
        buf_out: vec![0.0; TILE * TILE * 3],
    })
}

static ENGINE: OnceLock<Result<Mutex<Engine>, String>> = OnceLock::new();

fn engine() -> Result<&'static Mutex<Engine>, String> {
    ENGINE.get_or_init(|| load_engine().map(Mutex::new)).as_ref().map_err(|s| s.clone())
}

fn tile_offsets(total: usize) -> Vec<usize> {
    if total <= TILE { return vec![0]; }
    let mut out = Vec::new();
    let mut v = 0;
    loop {
        out.push(v);
        if v + TILE >= total { break; }
        v += STEP;
    }
    out
}

fn edge_weight(i: usize, len: usize, at_start: bool, at_end: bool) -> f32 {
    let mut w = 1.0f32;
    if i < FEATHER && !at_start {
        w = w.min(i as f32 / FEATHER as f32);
    }
    if i >= len.saturating_sub(FEATHER) && !at_end {
        w = w.min((len - 1 - i) as f32 / FEATHER as f32);
    }
    w
}

/// 大图按 512×512 重叠分块推理，按掩码与块边缘羽化权重融合回原图。
/// `rgb` 与 `mask` 分别为 w*h*3 与 w*h 的 0..255 字节；返回同尺寸 RGB。
pub fn inpaint_rgb(rgb: &[u8], w: usize, h: usize, mask: &[u8]) -> Result<Vec<u8>, String> {
    if rgb.len() != w * h * 3 || mask.len() != w * h {
        return Err("输入图像与掩码尺寸不匹配".into());
    }
    let mut result = rgb.to_vec();
    let mut any = false;
    for y0 in tile_offsets(h) {
        for x0 in tile_offsets(w) {
            let bw = (w - x0).min(TILE);
            let bh = (h - y0).min(TILE);
            let mut has_mask = false;
            for yy in 0..bh {
                let row = (y0 + yy) * w + x0;
                for xx in 0..bw {
                    if mask[row + xx] > 8 { has_mask = true; break; }
                }
                if has_mask { break; }
            }
            if !has_mask { continue; }
            any = true;
            let pred = {
                let eng = engine()?;
                let mut e = eng.lock().map_err(|_| "推理引擎锁失败".to_string())?;
                for yy in 0..TILE {
                    let sy = (y0 + yy).min(h - 1);
                    for xx in 0..TILE {
                        let sx = (x0 + xx).min(w - 1);
                        let i = yy * TILE + xx;
                        let s = (sy * w + sx) * 3;
                        let d = i * 3;
                        e.buf_rgb[d] = rgb[s] as f32;
                        e.buf_rgb[d + 1] = rgb[s + 1] as f32;
                        e.buf_rgb[d + 2] = rgb[s + 2] as f32;
                        e.buf_mask[i] = if yy < bh && xx < bw { mask[sy * w + sx] as f32 } else { 0.0 };
                    }
                }
                unsafe {
                    if (e.copy_from)(e.in_rgb, e.buf_rgb.as_ptr() as *const c_void, e.buf_rgb.len() * 4) != 0
                        || (e.copy_from)(e.in_mask, e.buf_mask.as_ptr() as *const c_void, e.buf_mask.len() * 4) != 0 {
                        return Err("输入张量写入失败".into());
                    }
                    if (e.invoke)(e.interp) != 0 {
                        return Err("模型推理失败".into());
                    }
                    if (e.copy_to)(e.out, e.buf_out.as_mut_ptr() as *mut c_void, e.buf_out.len() * 4) != 0 {
                        return Err("输出张量读取失败".into());
                    }
                }
                e.buf_out.clone()
            };
            // 融合：块边缘羽化 × 掩码强度，掩码外像素完全不动
            for yy in 0..bh {
                let wy = edge_weight(yy, bh, y0 == 0, y0 + bh == h);
                for xx in 0..bw {
                    let m = mask[(y0 + yy) * w + x0 + xx] as f32 / 255.0;
                    if m <= 0.0 { continue; }
                    let wx = edge_weight(xx, bw, x0 == 0, x0 + bw == w);
                    let a = (m * wy * wx).min(1.0);
                    if a <= 0.0 { continue; }
                    let i = (yy * TILE + xx) * 3;
                    let d = ((y0 + yy) * w + x0 + xx) * 3;
                    for c in 0..3 {
                        let v = (pred[i + c] * 255.0).clamp(0.0, 255.0) as u8;
                        result[d + c] = ((result[d + c] as f32) * (1.0 - a) + (v as f32) * a).round() as u8;
                    }
                }
            }
        }
    }
    if !any {
        return Err("请先用画笔涂抹要消除的区域".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edge_weight_helpers() {
        assert_eq!(edge_weight(0, 512, true, false), 1.0);
        assert_eq!(edge_weight(0, 512, false, false), 0.0);
        assert_eq!(edge_weight(16, 512, false, false), 0.5);
        assert_eq!(edge_weight(256, 512, false, false), 1.0);
        assert_eq!(edge_weight(511, 512, false, true), 1.0);
        assert_eq!(edge_weight(511, 512, false, false), 0.0);
    }
    #[test]
    fn tile_offsets_cover() {
        assert_eq!(tile_offsets(100), vec![0]);
        assert_eq!(tile_offsets(512), vec![0]);
        assert_eq!(tile_offsets(1000), vec![0, 448, 896]);
    }
}
