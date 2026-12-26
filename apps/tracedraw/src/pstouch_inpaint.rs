//! PS Touch「AI 消除」端侧推理桥：PhotoDirector 原版 `libclair.so`。
//! 直接调用 `CLAIR::ImageInpainting::Init` + `Apply`，加载原版 `inpaint.clalite`；
//! GetCropRegion → Resize(512×512) → TfLiteIE(GPU delegate) → PostProcess
//! 由原版库执行；外层先以涂抹区为中心裁出 256–768px 局部窗口再送入，
//! 避免整图被大幅缩小导致生成纹理发糊。引擎固定在 `clair-inpaint` 单线程独占。

use std::ffi::{c_char, c_void, CString};
use std::path::PathBuf;
use std::sync::{mpsc, Mutex, OnceLock};

#[repr(C)]
struct DlInfo {
    dli_fname: *const c_char,
    dli_fbase: *mut c_void,
    dli_sname: *const c_char,
    dli_saddr: *mut c_void,
}

extern "C" {
    fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dladdr(addr: *const c_void, info: *mut DlInfo) -> i32;
}

fn sym<T>(lib: *mut c_void, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = unsafe { dlsym(lib, c.as_ptr()) };
    if p.is_null() {
        Err(format!("原生库缺少符号 {name}"))
    } else {
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
    }
}

fn model_path(name: &str) -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("PSTOUCH_CLAIR_MODEL") {
        return Ok(PathBuf::from(p));
    }
    let dir = std::env::var("TRACEDRAW_CONFIG_DIR")
        .map_err(|_| "未找到模型目录（TRACEDRAW_CONFIG_DIR 未设置）".to_string())?;
    let primary = PathBuf::from(&dir).join(name);
    if primary.exists() {
        return Ok(primary);
    }
    let nested = PathBuf::from(dir).join("files").join(name);
    if nested.exists() {
        return Ok(nested);
    }
    Ok(primary)
}

// ───────────────── 方案 B：PhotoDirector 原版 CLAIR::ImageInpainting ─────────────────
// 直接按原版符号调用 libclair.so，完整流程：
//   ImageInpainting() → Init(ParamImageInpaint) → Apply(orig, mask, out) → ~ImageInpainting
// 原版库内部依次执行 GetCropRegion(src_mask, 1.5, 0.4) → Resize(512×512) →
// TfLiteIE::Apply（TfLiteGpuDelegateV2Create）→ WriteOutputBuffer → PostProcess。
// 所有掩码边界处理、ROI 外扩、缩放、后处理融合均由原版库完成，不遗漏任何步骤。

const CLAIR_OBJ_SIZE: usize = 0x400;
const CLAIR_OPT_GPU: i32 = 7; // IE_OPT_METHOD=7 → TfLiteIE + TFLITE_TARGET_DEVICE=2(GPU delegate)
const CLAIR_OPT_CPU: i32 = 6; // IE_OPT_METHOD=6 → TfLiteIE + TFLITE_TARGET_DEVICE=1(XNNPACK)

#[repr(C)]
#[derive(Clone, Copy)]
struct ClairBufferData {
    p_data: *mut c_void, // +0
    w: i32,              // +8
    h: i32,              // +12
    c: i32,              // +16
    fmt: i32,            // +20：4=RGBA8888，1=GRAY8
    ch: i32,             // +24：原版 Apply 校验 orig/out=0、mask=4
    _pad: [u8; 16],
}
const _: () = assert!(std::mem::size_of::<ClairBufferData>() == 48);

#[repr(C)]
struct ClairInitParam {
    _pad0: [u8; 32],
    cla_path: *const c_char,  // +32 → ReadTFLiteModel 把末尾 3 字符替换为 "clalite"
    lib_dir: *const c_char,   // +40 → TfLiteLoader 拼接 "libtensorflowlite_c.so"
    opt_method: i32,          // +48 → IEFactory::CreateIE
}
const _: () = assert!(std::mem::size_of::<ClairInitParam>() == 56);

#[repr(C)]
struct ClairApplyParam {
    _pad0: [u8; 8],
    orig: *const ClairBufferData, // +8
    mask: *const ClairBufferData, // +16
    out: *mut ClairBufferData,    // +24
}

type ClairCtor = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type ClairDtor = unsafe extern "C" fn(*mut c_void);
type ClairInitFn = unsafe extern "C" fn(*mut c_void, *const c_void) -> i32;
type ClairApplyFn = unsafe extern "C" fn(*mut c_void, *const c_void) -> i32;

struct ClairLib {
    _lib: *mut c_void,
    ctor: ClairCtor,
    dtor: ClairDtor,
    init: ClairInitFn,
    apply: ClairApplyFn,
}
unsafe impl Send for ClairLib {}
unsafe impl Sync for ClairLib {}

fn clair_lib() -> Result<&'static ClairLib, String> {
    static LIB: OnceLock<Result<ClairLib, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        let name = CString::new("libclair.so").unwrap();
        // RTLD_NOW | RTLD_GLOBAL：TfLiteLoader 需要用全局符号表解析 TFLite C API
        let mut lib = unsafe { dlopen(name.as_ptr(), 2 | 0x100) };
        if lib.is_null() {
            // 兜底：向动态链接器查询本模块所在目录，按绝对路径 dlopen
            if let Ok(dir) = native_lib_dir(clair_lib as *const () as *const c_void) {
                if let Ok(abs) = CString::new(format!("{dir}libclair.so")) {
                    lib = unsafe { dlopen(abs.as_ptr(), 2 | 0x100) };
                }
            }
        }
        if lib.is_null() {
            return Err("未能加载原版 libclair.so（需先由 ClairBridge 预加载）".into());
        }
        macro_rules! get {
            ($n:literal, $t:ty) => { sym::<$t>(lib, $n)? };
        }
        Ok(ClairLib {
            _lib: lib,
            ctor: get!("_ZN5CLAIR15ImageInpaintingC1Ev", ClairCtor),
            dtor: get!("_ZN5CLAIR15ImageInpaintingD1Ev", ClairDtor),
            init: get!("_ZN5CLAIR15ImageInpainting4InitEPKv", ClairInitFn),
            apply: get!("_ZN5CLAIR15ImageInpainting5ApplyEPKv", ClairApplyFn),
        })
    }).as_ref().map_err(|s| s.clone())
}

/// 用 dladdr 直接向动态链接器查询 `addr` 所属共享库的绝对路径，取其所在目录
/// （即 Android 的 nativeLibraryDir），传给原版 TfLiteLoader 拼接
/// libtensorflowlite_c.so。不依赖 /proc/self/maps（部分真机看不到映射路径）。
fn native_lib_dir(addr: *const c_void) -> Result<String, String> {
    let mut info = DlInfo {
        dli_fname: std::ptr::null(),
        dli_fbase: std::ptr::null_mut(),
        dli_sname: std::ptr::null(),
        dli_saddr: std::ptr::null_mut(),
    };
    if unsafe { dladdr(addr, &mut info) } != 0 && !info.dli_fname.is_null() {
        let path = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }.to_string_lossy();
        if let Some((dir, _)) = path.rsplit_once('/') {
            if !dir.is_empty() { return Ok(format!("{dir}/")); }
        }
    }
    Err("dladdr 无法解析原生库所在目录".into())
}

/// CLAIR::ImageInpainting 实例只存活于固定工作线程 `clair-inpaint`，绝不跨线程移交。
struct ClairEngine {
    lib: &'static ClairLib,
    obj: *mut c_void,
    _cla: CString,
    _dir: CString,
    orig_rgba: Vec<u8>,
    mask_gray: Vec<u8>,
    out_rgba: Vec<u8>,
}
unsafe impl Send for ClairEngine {}

impl Drop for ClairEngine {
    fn drop(&mut self) {
        unsafe {
            (self.lib.dtor)(self.obj);
            std::alloc::dealloc(
                self.obj as *mut u8,
                std::alloc::Layout::from_size_align(CLAIR_OBJ_SIZE, 16).unwrap(),
            );
        }
    }
}

impl ClairEngine {
    fn create() -> Result<Self, String> {
        let lib = clair_lib()?;
        let cla = model_path("inpaint.clalite")?;
        if !cla.exists() {
            return Err(format!("原版消除模型不存在：{}", cla.display()));
        }
        // 原版 ReadTFLiteModel：path[..len-3] + "clalite"；故传 ".cla" 路径
        let stem = cla.to_string_lossy().trim_end_matches(".clalite").to_string();
        let cla_arg = format!("{stem}.cla");
        // 优先用 libclair.so 内的符号地址定位目录；失败则用本模块（同 nativeLibraryDir）
        let lib_dir = native_lib_dir(lib.ctor as *const () as *const c_void)
            .or_else(|_| native_lib_dir(clair_lib as *const () as *const c_void))?;
        let c_cla = CString::new(cla_arg.as_bytes())
            .map_err(|_| "原版模型路径含非法字节".to_string())?;
        let c_dir = CString::new(lib_dir.as_bytes())
            .map_err(|_| "原生库路径含非法字节".to_string())?;
        let layout = std::alloc::Layout::from_size_align(CLAIR_OBJ_SIZE, 16).unwrap();
        let obj = unsafe { std::alloc::alloc_zeroed(layout) };
        if obj.is_null() { return Err("CLAIR 引擎对象分配失败".into()); }
        unsafe { (lib.ctor)(obj as *mut c_void); }
        let mut engine = Self {
            lib, obj: obj as *mut c_void, _cla: c_cla, _dir: c_dir,
            orig_rgba: Vec::new(), mask_gray: Vec::new(), out_rgba: Vec::new(),
        };
        // 优先 GPU（opt=7，原版 PhotoDirector 的 TfLiteGpuDelegateV2 路径）；
        // 仅当 GPU delegate 不可用时回退 CPU（opt=6），并记录真实档位。
        let mut last_err = String::new();
        for opt in [CLAIR_OPT_GPU, CLAIR_OPT_CPU] {
            let p = ClairInitParam {
                _pad0: [0; 32],
                cla_path: engine._cla.as_ptr(),
                lib_dir: engine._dir.as_ptr(),
                opt_method: opt,
            };
            let st = unsafe { (engine.lib.init)(engine.obj, &p as *const _ as *const c_void) };
            if st == 0 {
                log::info!("[CLAIR] ImageInpainting::Init 成功 opt_method={opt}，模型={}", cla.display());
                return Ok(engine);
            }
            last_err = format!("原版 CLAIR::ImageInpainting::Init(opt={opt}) 返回 0x{:x}", st as u32);
            log::warn!("{last_err}");
        }
        // Init 失败时不调用析构（未初始化对象调用 Uninit 可能不安全），仅释放内存
        unsafe { std::alloc::dealloc(obj, layout); }
        Err(last_err)
    }

    /// 一次 Apply 处理整张图：ROI 裁剪、缩放、单次推理与后处理全部由原版库执行。
    /// 返回与输入同尺寸的 HWC RGB 0..255。
    fn infer(&mut self, rgb: &[u8], w: usize, h: usize, mask: &[u8]) -> Result<Vec<u8>, String> {
        if rgb.len() != w * h * 3 || mask.len() != w * h || w == 0 || h == 0 {
            return Err("原版 CLAIR 输入尺寸异常".into());
        }
        let n = w * h;
        self.orig_rgba.resize(n * 4, 0);
        self.mask_gray.resize(n, 0);
        self.out_rgba.resize(n * 4, 0);
        let mask = binarize_mask(mask);
        for k in 0..n {
            let i = k * 3;
            let j = k * 4;
            self.orig_rgba[j] = rgb[i];
            self.orig_rgba[j + 1] = rgb[i + 1];
            self.orig_rgba[j + 2] = rgb[i + 2];
            self.orig_rgba[j + 3] = 255;
            self.mask_gray[k] = if mask[k] != 0 { 1 } else { 0 };
            self.out_rgba[j..j + 4].fill(0);
        }
        let bd_orig = ClairBufferData {
            p_data: self.orig_rgba.as_mut_ptr() as *mut c_void,
            w: w as i32, h: h as i32, c: 4, fmt: 4, ch: 0, _pad: [0; 16],
        };
        let bd_mask = ClairBufferData {
            p_data: self.mask_gray.as_mut_ptr() as *mut c_void,
            w: w as i32, h: h as i32, c: 1, fmt: 1, ch: 4, _pad: [0; 16],
        };
        let mut bd_out = ClairBufferData {
            p_data: self.out_rgba.as_mut_ptr() as *mut c_void,
            w: w as i32, h: h as i32, c: 4, fmt: 4, ch: 0, _pad: [0; 16],
        };
        let ap = ClairApplyParam {
            _pad0: [0; 8],
            orig: &bd_orig, mask: &bd_mask, out: &mut bd_out,
        };
        let st = unsafe { (self.lib.apply)(self.obj, &ap as *const _ as *const c_void) };
        if st != 0 {
            return Err(format!("原版 CLAIR::ImageInpainting::Apply 返回 0x{:x}", st as u32));
        }
        let mut out = vec![0u8; n * 3];
        for k in 0..n {
            let i = k * 3;
            let j = k * 4;
            out[i] = self.out_rgba[j];
            out[i + 1] = self.out_rgba[j + 1];
            out[i + 2] = self.out_rgba[j + 2];
        }
        Ok(out)
    }
}

type ClairJob = (Vec<u8>, usize, usize, Vec<u8>, mpsc::Sender<Result<Vec<u8>, String>>);

fn clair_dispatch(tx: &Mutex<mpsc::Sender<ClairJob>>,
                  rgb: Vec<u8>, w: usize, h: usize, mask: Vec<u8>) -> Result<Vec<u8>, String> {
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.lock().map_err(|_| "原版 CLAIR 调度锁失败".to_string())?
        .send((rgb, w, h, mask, reply_tx))
        .map_err(|_| "原版 CLAIR 工作线程已退出".to_string())?;
    reply_rx.recv().map_err(|_| "原版 CLAIR 推理结果读取失败".to_string())?
}

fn clair_dispatcher() -> Result<&'static Mutex<mpsc::Sender<ClairJob>>, String> {
    static DISPATCHER: OnceLock<Result<Mutex<mpsc::Sender<ClairJob>>, String>> = OnceLock::new();
    DISPATCHER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ClairJob>();
        std::thread::Builder::new()
            .name("clair-inpaint".into())
            .spawn(move || {
                let mut engine: Option<ClairEngine> = None;
                let mut fatal: Option<String> = None;
                for (rgb, w, h, mask, reply) in rx {
                    let result = if let Some(err) = &fatal {
                        Err(err.clone())
                    } else if let Some(e) = engine.as_mut() {
                        let r = e.infer(&rgb, w, h, &mask);
                        if r.is_err() { engine = None; }
                        r
                    } else {
                        match ClairEngine::create() {
                            Ok(mut e) => {
                                let r = e.infer(&rgb, w, h, &mask);
                                if r.is_ok() { engine = Some(e); }
                                r
                            }
                            Err(err) => {
                                fatal = Some(err.clone());
                                Err(err)
                            }
                        }
                    };
                    let _ = reply.send(result);
                }
            })
            .map_err(|e| format!("原版 CLAIR 线程启动失败：{e}"))?;
        Ok(Mutex::new(tx))
    }).as_ref().map_err(|s| s.clone())
}

pub fn binarize_mask(mask: &[u8]) -> Vec<u8> {
    mask.iter().map(|&v| if v > 0 { 255 } else { 0 }).collect()
}

/// 以掩码包围盒为中心向外扩展的局部窗口 (x0, y0, cw, ch)。
/// 目标边长取掩码最长边的 3 倍并夹在 [256, 768]：
/// - 太小（<256）上下文不足；太大（整图上千像素）会被原版内部
///   Resize(512×512) 大幅缩小，导致生成区域纹理发糊。
/// - 实测 1260×1692 照片：40×40 / 100×100 掩码整图直送时，掩码内高频梯度
///   只有周围的 ~55%；改送 256–300px 局部窗口后恢复到 ~100%。
fn crop_window(mask: &[u8], w: usize, h: usize) -> (usize, usize, usize, usize) {
    let mut x0 = w;
    let mut y0 = h;
    let mut x1 = 0usize;
    let mut y1 = 0usize;
    for y in 0..h {
        for x in 0..w {
            if mask[y * w + x] != 0 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    let mw = x1.saturating_sub(x0);
    let mh = y1.saturating_sub(y0);
    let ms = mw.max(mh);
    let side = ms.saturating_mul(3).clamp(256, 768);
    let cw = side.min(w);
    let ch = side.min(h);
    let cx = x0 + mw / 2;
    let cy = y0 + mh / 2;
    let wx0 = cx.saturating_sub(cw / 2).min(w.saturating_sub(cw));
    let wy0 = cy.saturating_sub(ch / 2).min(h.saturating_sub(ch));
    (wx0, wy0, cw, ch)
}

/// PhotoDirector 原版 AI 消除：先在本地按掩码中心裁出合适大小的局部区域，
/// 交给固定 `clair-inpaint` 线程的原版 libclair.so 推理（避免整图缩小丢细节），
/// 最后只把掩码内像素按原图坐标贴回原尺寸大图。
pub fn inpaint_clair_rgb(rgb: &[u8], w: usize, h: usize, mask: &[u8]) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || rgb.len() != w * h * 3 || mask.len() != w * h {
        return Err("输入图像与掩码尺寸不匹配".into());
    }
    let mask = binarize_mask(mask);
    if !mask.iter().any(|&v| v != 0) {
        return Err("请先用画笔涂抹要消除的区域".into());
    }
    let (wx0, wy0, cw, ch) = crop_window(&mask, w, h);
    let dispatcher = clair_dispatcher()?;
    if cw == w && ch == h {
        return clair_dispatch(dispatcher, rgb.to_vec(), w, h, mask);
    }
    let mut crop_rgb = vec![0u8; cw * ch * 3];
    let mut crop_mask = vec![0u8; cw * ch];
    for y in 0..ch {
        for x in 0..cw {
            let sk = (wy0 + y) * w + (wx0 + x);
            let dk = y * cw + x;
            crop_rgb[dk * 3..dk * 3 + 3].copy_from_slice(&rgb[sk * 3..sk * 3 + 3]);
            crop_mask[dk] = mask[sk];
        }
    }
    let pred = clair_dispatch(dispatcher, crop_rgb, cw, ch, crop_mask)?;
    if pred.len() != cw * ch * 3 {
        return Err("原版 CLAIR 返回图像尺寸异常".into());
    }
    let mut full = rgb.to_vec();
    for y in 0..ch {
        for x in 0..cw {
            let sk = (wy0 + y) * w + (wx0 + x);
            if mask[sk] == 0 { continue; }
            let dk = (y * cw + x) * 3;
            full[sk * 3..sk * 3 + 3].copy_from_slice(&pred[dk..dk + 3]);
        }
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binarize_removes_feather_gray_keeps_any_selected() {
        let src = [0u8, 1, 28, 85, 127, 128, 170, 255];
        assert_eq!(binarize_mask(&src), vec![0, 255, 255, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn crop_window_expands_centered_and_clamps_edges() {
        let (w, h) = (1260, 1692);
        // 40×40 小掩码在图中心：窗口应为 256×256 且完整包住掩码
        let mut m = vec![0u8; w * h];
        for y in 800..840 { for x in 600..640 { m[y * w + x] = 255; } }
        let (x0, y0, cw, ch) = crop_window(&m, w, h);
        assert_eq!((cw, ch), (256, 256));
        assert!(x0 <= 600 && x0 + cw >= 640 && y0 <= 800 && y0 + ch >= 840);
        let cx = x0 + cw / 2;
        assert!((cx as i32 - 620).abs() <= 1, "窗口应基本以涂抹中心为中心");

        // 左上角掩码：贴边 clamp 到 (0,0)，仍完整包住掩码
        let mut m2 = vec![0u8; w * h];
        for y in 4..40 { for x in 2..38 { m2[y * w + x] = 255; } }
        let (x0, y0, _, _) = crop_window(&m2, w, h);
        assert_eq!((x0, y0), (0, 0));
    }

    #[test]
    fn crop_window_scales_with_large_mask_and_small_image() {
        // 长条 300×40 → side 期望 900，被上限 768 截断
        let (w, h) = (2000, 2000);
        let mut m = vec![0u8; w * h];
        for y in 500..540 { for x in 700..1000 { m[y * w + x] = 1; } }
        let (_, _, cw, ch) = crop_window(&m, w, h);
        assert_eq!((cw, ch), (768, 768));
        // 比原图还小时退化为整图尺寸
        let mut small = vec![0u8; 200 * 150];
        small[10 * 200 + 10] = 1;
        let (x0, y0, cw, ch) = crop_window(&small, 200, 150);
        assert_eq!((x0, y0, cw, ch), (0, 0, 200, 150));
    }
}
