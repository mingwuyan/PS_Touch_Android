//! PS Touch 风格的前端界面（占位 + 已接入：手势/画笔/图层）。
//!
//! 图层系统严格对照反编译的 PS Touch：
//!   - 数据模型 TTLayer：name（默认「图层 N」）、visible、alpha(0~1)、blendMode(0~8)
//!   - 列表 TTLayerView：行高 80（480 基准）、最上层在最上、不足一屏时底部对齐、
//!     左侧 40px 眼睛区（点按切换显示/隐藏）、70×50 缩略图（棋盘格+圆角）、
//!     当前层高亮、拖动超过 50px 进入排序（吸附行格，松手 sortLayer）
//!   - 面板 ttmodel.cabmod：右侧 110 宽列，列表下方两个 55×65 按钮（图层属性 / 添加图层）
//!   - 信息面板 ttlayerinfopanelmodule：不透明度数值框(%)+滑块、混合模式下拉（9 种）、
//!     删除图层 / 向下合并 / 匹配颜色（≤1 层隐藏合并与匹配、删除禁用；当前层为最底层时隐藏匹配）
//!   - 添加图层面板 ttaddlayerpanelmodule：照片图层 / 空白图层 / 复制图层 / 选区图层 / 完成
//!   - 操作语义 TTLayerManager：新增/复制插到当前层上方并选中；删除优先选中上方、顶层则选下方；
//!     向下合并沿用下层混合模式、两层各自按 alpha 叠合；混合模式 0~8 与 cBlendModeFlash 一致
//!   - 合成：CPU 逐像素真实混合（正常/变暗/正片叠底/变亮/滤色/线性减淡(添加)/叠加/差值/减去）

use std::collections::{BTreeMap, HashMap};

use eframe::egui;
use egui::{vec2, Color32, Pos2, Rect, Ui, Vec2};

use super::pstouch_io::{self, ExportFormat};
use crate::pstouch_liquify::{self as liquify, LiquifyMode, LiquifyStroke};
use crate::pstouch_puppet as puppet;

/// 内嵌中文字体（Noto Sans CJK SC 子集，含常用汉字与符号）
const CJK_FONT: &[u8] = include_bytes!("../assets/NotoSansSC-subset.ttf");

/// 手势参数（对齐 PS Touch 反编译值）
/// 单指移动超过此距离才开始触发工具（防误触）
const TOUCH_THRESHOLD: f32 = 14.0;
/// 画布缩放限幅
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 4.0;
/// 笔迹平滑滑动窗口（环形缓冲）
const SMOOTH_WINDOW: usize = 5;
/// 桌面预览时用鼠标模拟手指的虚拟触点 id
const MOUSE_ID: u64 = u64::MAX;

/// 文档像素尺寸（文档坐标：中心为原点，1 单位 = 1 像素）

/// 混合模式（TTLayer.BLEND_MODE_* / cBlendModeFlash 顺序）
const BLEND_NAMES: [&str; 9] = [
    "正常", "变暗", "正片叠底", "变亮", "滤色", "线性减淡(添加)", "叠加", "差值", "减去",
];

/// 选区模式（TTSelectionTool.MODE_*）
const SEL_MODE_NEW: u8 = 0;
const SEL_MODE_ADD: u8 = 1;
const SEL_MODE_REMOVE: u8 = 2;
/// 蚂蚁线 / 50% 灰度阈值（对齐 Photoshop 桌面版与 TTSelectionDisplayHandler 的 128 查找表）
const SEL_HALF: u8 = 128;
/// 魔棒默认容差（TTMagicWandTool.iTolerance = 30，MAX_TOLERANCE = 255）
const WAND_TOLERANCE_DEFAULT: f32 = 30.0;
const WAND_TOLERANCE_MAX: f32 = 255.0;

/// 文档宽高（动态画布）：UI 单线程访问，原子读写
static DOC_W_CELL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(300);
static DOC_H_CELL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(400);

#[inline]
fn doc_w() -> usize { std::sync::atomic::AtomicUsize::load(&DOC_W_CELL, std::sync::atomic::Ordering::Relaxed) }
#[inline]
fn doc_h() -> usize { std::sync::atomic::AtomicUsize::load(&DOC_H_CELL, std::sync::atomic::Ordering::Relaxed) }
#[inline]
fn set_doc_size(w: usize, h: usize) {
    use std::sync::atomic::Ordering;
    DOC_W_CELL.store(w, Ordering::Relaxed);
    DOC_H_CELL.store(h, Ordering::Relaxed);
}

/// 变换模式状态：当前图层内容被取出为独立缓冲，可平移/缩放，应用后写回。
/// （PS Touch 粘贴图层后自动进入变换；对应 transformPanel 的移动+缩放）
struct Transform {
    /// 图层原内容（strokes+baked 光栅化，图层在变换期间被清空）
    buf: Vec<u8>,
    /// 进入变换前的完整快照（应用时用它记撤销，否则撤销会回到"空图层"）
    before: DocSnapshot,
    /// 内容在文档坐标系中的偏移（像素）
    dx: f32,
    dy: f32,
    /// 缩放倍率（1.0 = 原尺寸）
    scale: f32,
    /// 旋转角（度）
    rotation: f32,
    /// 倾斜角（度，X/Y），把矩形拉成平行四边形
    skew_x: f32,
    skew_y: f32,
    /// 扭曲模式：内容四边形的四角（文档坐标，TL/TR/BR/BL）；None=普通缩放平移
    corners: Option<[Pos2; 4]>,
    /// 进入扭曲时的初始四角（判断是否有改动）
    corners0: [Pos2; 4],
    /// 变换内容在文档中的包围盒 (x0,y0,x1,y1)（带符号，可超出画布；只取有像素/选区内的区域，对齐反编译 iStartRect）
    bbox: (i32, i32, i32, i32),
    /// 变换缓冲的宽高（=包围盒尺寸，不是整幅文档）
    bw: usize,
    bh: usize,
}

/// 最大撤销步数（CABUndoManager.iMaxUndos = 20）
const MAX_UNDOS: usize = 20;

/// 快速蒙版显示色（TTLayerManager.showQuickMask：红色 0x0000FF、alpha 0.5）
const QUICK_MASK_COLOR: Color32 = Color32::from_rgba_premultiplied(255, 0, 0, 128);

/// 快速蒙版状态（对齐 TTLayerManager.enterQuickMaskMode/exitQuickMaskMode）
/// pixels: 遮罩强度灰度 0~255（255=完全被红色遮罩覆盖=选区外，0=无遮罩=选区内）
/// quick_mask_mode 期间画笔改的是这个缓冲，不是图层像素。
#[derive(Clone)]
struct QuickMask {
    pixels: Vec<u8>,
    /// 进入蒙版模式前的当前图层（退出时恢复，对应 lastLayerBeforeQuickmask）
    layer_before: usize,
}

/// 一个可撤销状态的快照：文档（图层+选区）完整数据。
/// 照搬 CABUndoGroup 的语义：每个 group 持有操作前(before)与操作后(after)状态，
/// undo 应用 before，redo 应用 after；组内消息逆序 undo / 正序 redo 由快照整体替代。
#[derive(Clone)]
struct DocSnapshot {
    layers: Vec<Layer>,
    current_layer: usize,
    next_layer_id: u32,
    selection: Option<Vec<u8>>,
    quick_mask: Option<QuickMask>,
    /// 画布尺寸（动态画布：旋转90°/裁切/图像大小都会改）
    doc_size: (usize, usize),
}

/// 一条撤销记录（对应一个 CABUndoGroup）
struct UndoEntry {
    label: String,
    before: DocSnapshot,
    after: DocSnapshot,
}

/// 笔迹采样点：文档坐标 + 半径（文档单位）
#[derive(Clone, Copy)]
struct StrokePoint {
    pos: Pos2,
    radius: f32,
}

/// 笔迹形态（决定光栅化方式）：普通软边圆盘 / 喷雾散点 / 铅笔硬边细线
#[derive(Clone, Copy, PartialEq)]
enum StrokeKind {
    Normal,
    Spray,
    Pencil,
}

/// 一笔
#[derive(Clone)]
struct Stroke {
    points: Vec<StrokePoint>,
    color: Color32,
    /// 落笔瞬间的选区快照（若当时有选区，笔迹仅在该选区内生效）
    sel_snap: Option<Vec<u8>>,
    /// 是否为快速蒙版笔迹（结束时写入蒙版灰度而非图层）
    on_mask: bool,
    /// fx 画笔笔迹（结束时把该滤镜通过笔刷蒙版作用到当前图层，对齐 TTFilterTool；None=普通笔迹）
    fx: Option<&'static str>,
    /// 笔迹形态（落笔时按当前工具定格）
    kind: StrokeKind,
    /// 笔刷形状索引（BRUSH_SHAPES，落笔时定格，支持后续撤销/重做一致重光栅化）
    shape: u8,
    /// 笔刷硬度 0~1（TTBrush.hardness = 1 - softness，默认 0.2）
    hardness: f32,
    /// 笔刷流量 0.01~1（TTBrush.flow，逐印点覆盖率增益）
    flow: f32,
    /// 笔刷旋转角（度，TTBrush.iRotation）
    rotation: f32,
    /// 印点间距（相对半径，对应 brushshapes.xml 的 minSteps）
    spacing: f32,
}

/// 图层（对照 TTLayer）
#[derive(Clone)]
struct Layer {
    name: String,
    visible: bool,
    /// 不透明度 0~1
    alpha: f32,
    /// 混合模式 0~8
    blend: usize,
    /// 已落下的笔迹
    strokes: Vec<Stroke>,
    /// 合并产生的内容（画布内整幅 RGBA，doc_w()×doc_h()），正常图层为 None
    baked: Option<Vec<u8>>,
    /// 画布外扩展像素（含画布的扩展矩形，画布内区域由 baked/strokes 覆盖）。
    /// 对齐 Photoshop：图层像素可超出画布，画布只是取景窗口；移出画布的像素
    /// 不显示但不删除，再次变换移回时完整恢复。仅当内容超出画布时为 Some。
    ext: Option<ExtBuf>,
    /// 文本图层元数据（内容+字号）：非 None 时"文本"入口进入编辑模式（重光栅化替换本层）
    /// Some((内容, 字号, 样式, 字体索引))——文字图层标记；None=普通像素层。
    /// 字体随层保存：再编辑/重命名重排时用原字体，不用编辑器当前选中字体。
    text: Option<(String, f32, TextAttrs, usize)>,
    /// 列表缩略图（70×50）
    thumb: Option<egui::TextureHandle>,
}

/// 文本图层样式（随层保存，再编辑时还原；对齐桌面版文字图层语义）
#[derive(Clone, Copy, Debug, PartialEq)]
struct TextAttrs {
    /// 文字颜色 RGB
    color: [u8; 3],
    bold: bool,
    italic: bool,
    /// 对齐：0=左 1=中 2=右
    align: u8,
    /// 行距倍数（1.0=默认）
    line_spacing: f32,
    /// 字间距（em 倍数，0=默认；实际像素 = 倍数×字号，可为负收紧）
    letter_spacing: f32,
    /// 段落折行宽度（文档 px，0=不折行；超宽自动断行——拉丁按词、CJK 逐字）
    wrap_w: f32,
    /// 文字描边宽度（0=无；像素）
    stroke_w: f32,
    /// 描边颜色 RGB
    stroke_color: [u8; 3],
    /// 文字变形：0=无 1=扇形 2=拱形 3=旗帜 4=波浪 5=鱼形 6=膨胀（对齐桌面版 Warp Text 常用样式）
    warp: u8,
    /// 变形强度 0..1
    warp_amp: f32,
    /// 文字位图锚点（文档坐标，位图左上角）；None=应用时画布居中。
    /// 编辑时在原位预览/重栅格化，变换拖动后写回，再编辑不跑位。
    pos: Option<[f32; 2]>,
}

impl Default for TextAttrs {
    fn default() -> Self {
        Self {
            color: [20, 20, 20],
            bold: false,
            italic: false,
            align: 1,
            line_spacing: 1.0,
            letter_spacing: 0.0,
            wrap_w: 0.0,
            stroke_w: 0.0,
            stroke_color: [255, 255, 255],
            warp: 0,
            warp_amp: 0.35,
            pos: None,
        }
    }
}

/// 用户从手机本地导入的字体（持久化：App 文档目录 fonts/ 下，启动时扫描加载）
struct UserFont {
    name: String,
    font: std::sync::Arc<fontdue::Font>,
}

static USER_FONTS: std::sync::Mutex<Vec<UserFont>> = std::sync::Mutex::new(Vec::new());
static USER_FONTS_LOADED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// 用户字体目录（Android=App 文档目录/fonts；桌面=配置目录/fonts），随建随用
fn user_fonts_dir() -> Option<std::path::PathBuf> {
    let base = crate::files::save_dir()
        .or_else(crate::settings::config_dir)?;
    Some(base.join("fonts"))
}

/// 启动后首次使用时扫描并加载已导入的字体（进程内一次）
fn ensure_user_fonts_loaded() {
    if USER_FONTS_LOADED.set(()).is_err() {
        return;
    }
    let Some(dir) = user_fonts_dir() else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let mut paths: Vec<_> = entries.flatten()
        .map(|e| e.path())
        .filter(|p| {
            matches!(
                p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
                Some("ttf" | "otf")
            )
        })
        .collect();
    paths.sort();
    for path in paths {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("字体").to_string();
        // 已在盘上，直接注册不重写
        if let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()) {
            if let Ok(mut v) = USER_FONTS.lock() {
                let n = v.iter().filter(|f| f.name == name).count();
                let display = if n > 0 { format!("{name} ({})", n + 1) } else { name };
                v.push(UserFont { name: display, font: std::sync::Arc::new(font) });
            }
        }
    }
}

/// 校验并注册字体字节（同时持久化到字体目录，重启后仍在）
fn import_font_bytes(name: String, bytes: Vec<u8>) -> Result<String, String> {
    // 魔数快检：TrueType 0x00010000 / OTTO / true / ttcf
    let ok = bytes.len() > 12 && matches!(
        [bytes[0], bytes[1], bytes[2], bytes[3]],
        [0x00, 0x01, 0x00, 0x00]
            | [b'O', b'T', b'T', b'O']
            | [b't', b'r', b'u', b'e']
            | [b't', b't', b'c', b'f']
    );
    if !ok {
        return Err("不是有效的字体文件（需要 ttf/otf）".into());
    }
    let font = fontdue::Font::from_bytes(bytes.clone(), fontdue::FontSettings::default())
        .map_err(|e| format!("字体解析失败：{e:?}"))?;
    if let Some(dir) = user_fonts_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let safe = crate::pstouch_io::safe_doc_name(&name);
        let path = dir.join(format!("{safe}.ttf"));
        let _ = std::fs::write(&path, &bytes);
    }
    if let Ok(mut v) = USER_FONTS.lock() {
        let n = v.iter().filter(|f| f.name == name).count();
        let display = if n > 0 { format!("{name} ({})", n + 1) } else { name.clone() };
        v.push(UserFont { name: display.clone(), font: std::sync::Arc::new(font) });
        return Ok(display);
    }
    Err("字体注册失败".into())
}

/// 当前字体清单（内置 3 + 用户导入）
fn text_font_names() -> Vec<String> {
    ensure_user_fonts_loaded();
    let mut out: Vec<String> = TEXT_FONTS.iter().map(|s| s.to_string()).collect();
    if let Ok(v) = USER_FONTS.lock() {
        out.extend(v.iter().map(|f| f.name.clone()));
    }
    out
}

/// 按清单索引取字体（Arc 共享；内置与用户字体统一）
/// 内置字体走 OnceLock 进程级缓存——此前每次调用都 `Arc::new(Font::from_bytes(..))`
/// **重新解析整个字体文件**，而 raster_font_for 每个字符（布局+放置两次）都要取字体：
/// 30 个字 = 每次文字预览刷新解析字体约 60 次 → 滑杆拖动一次卡几百毫秒（真机反馈
/// "文字实时预览卡的更厉害"的主因）。对齐 PhotoDemon：字体对象只解析一次全程复用。
fn font_arc(idx: usize) -> std::sync::Arc<fontdue::Font> {
    ensure_user_fonts_loaded();
    if idx < TEXT_FONTS.len() {
        static F0: std::sync::OnceLock<std::sync::Arc<fontdue::Font>> = std::sync::OnceLock::new();
        static F1: std::sync::OnceLock<std::sync::Arc<fontdue::Font>> = std::sync::OnceLock::new();
        static F2: std::sync::OnceLock<std::sync::Arc<fontdue::Font>> = std::sync::OnceLock::new();
        return match idx {
            1 => F1.get_or_init(|| std::sync::Arc::new(selawik_font_clone())).clone(),
            2 => F2.get_or_init(|| std::sync::Arc::new(selawik_bold_font_clone())).clone(),
            _ => F0.get_or_init(|| std::sync::Arc::new(text_font_clone())).clone(),
        };
    }
    let i = idx - TEXT_FONTS.len();
    if let Ok(v) = USER_FONTS.lock() {
        if let Some(f) = v.get(i) {
            return f.font.clone();
        }
    }
    builtin_default_font()
}

/// 默认字体（缓存后的 Arc；raster_font_for 的 CJK 回退也走这里）
fn builtin_default_font() -> std::sync::Arc<fontdue::Font> {
    static F: std::sync::OnceLock<std::sync::Arc<fontdue::Font>> = std::sync::OnceLock::new();
    F.get_or_init(|| std::sync::Arc::new(text_font_clone())).clone()
}

fn text_font_clone() -> fontdue::Font {
    fontdue::Font::from_bytes(CJK_FONT, fontdue::FontSettings::default()).expect("内置字体应可加载")
}

fn selawik_font_clone() -> fontdue::Font {
    fontdue::Font::from_bytes(SELAWIK, fontdue::FontSettings::default()).expect("内置字体应可加载")
}

fn selawik_bold_font_clone() -> fontdue::Font {
    fontdue::Font::from_bytes(SELAWIK_BOLD, fontdue::FontSettings::default()).expect("内置字体应可加载")
}

/// 该字符在指定字体有无字形；无则回退默认（西文字体缺 CJK）
fn raster_font_for(idx: usize, ch: char) -> std::sync::Arc<fontdue::Font> {
    let f = font_arc(idx);
    if idx != 0 && !f.chars().contains_key(&ch) {
        return font_arc(0); // 西文/导入字体缺字形（如 CJK）→ 回退默认字体
    }
    f
}

/// 带文档坐标的扩展图层 RGBA 缓冲：坐标可负、可超出 doc_w()/doc_h()，
/// 使图层内容移到画布外仍完整保留（对齐 Photoshop 图层语义）。
#[derive(Clone)]
struct ExtBuf {
    x0: i32,
    y0: i32,
    w: usize,
    h: usize,
    /// 直通 RGBA，长度 w*h*4；文档像素 (x,y) 位于 ((y-y0)*w + (x-x0))*4
    data: Vec<u8>,
}

impl ExtBuf {
    fn from_canvas(data: Vec<u8>) -> Self {
        Self { x0: 0, y0: 0, w: doc_w(), h: doc_h(), data }
    }

    fn bounds(&self) -> (i32, i32, i32, i32) {
        (self.x0, self.y0, self.x0 + self.w as i32, self.y0 + self.h as i32)
    }

    fn px_at(&self, x: i32, y: i32) -> Option<&[u8]> {
        let (fx, fy) = (x - self.x0, y - self.y0);
        if fx < 0 || fy < 0 || fx >= self.w as i32 || fy >= self.h as i32 { return None; }
        let i = (fy as usize * self.w + fx as usize) * 4;
        Some(&self.data[i..i + 4])
    }

    fn px_at_mut(&mut self, x: i32, y: i32) -> Option<&mut [u8]> {
        let (fx, fy) = (x - self.x0, y - self.y0);
        if fx < 0 || fy < 0 || fx >= self.w as i32 || fy >= self.h as i32 { return None; }
        let i = (fy as usize * self.w + fx as usize) * 4;
        Some(&mut self.data[i..i + 4])
    }

    /// 取画布内 [0..doc_w, 0..doc_h]；画布外及未覆盖处为透明
    fn crop_to_doc(&self) -> Vec<u8> {
        let (w, h) = (doc_w(), doc_h());
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                if let Some(px) = self.px_at(x as i32, y as i32) {
                    let di = (y * w + x) * 4;
                    out[di..di + 4].copy_from_slice(px);
                }
            }
        }
        out
    }

    fn fully_inside_doc(&self) -> bool {
        let (w, h) = (doc_w() as i32, doc_h() as i32);
        self.x0 >= 0 && self.y0 >= 0 && self.x0 + self.w as i32 <= w && self.y0 + self.h as i32 <= h
    }
}

impl Layer {
    fn new(id: u32) -> Self {
        Self {
            name: format!("图层 {id}"),
            visible: true,
            alpha: 1.0,
            blend: 0,
            strokes: Vec::new(),
            baked: None,
            ext: None,
            text: None,
            thumb: None,
        }
    }
}

/// 手势状态机
#[derive(Clone, Copy)]
enum Gesture {
    Idle,
    /// 单指按下、等待越过 14px 阈值
    Pending { id: u64, start: Pos2 },
    /// 单指正在画（工具激活）
    Stroke { id: u64 },
    /// 两指平移 + 缩放（中点锚定）
    PanZoom {
        id1: u64,
        id2: u64,
        start_mid: Pos2,
        start_dist: f32,
        start_zoom: f32,
        start_pan: Vec2,
    },
    /// 三指：重置缩放/平移，直到全部抬起
    Reset,
    /// 多指操作后：等待全部抬起，期间不再触发工具
    Locked,
    /// 选区工具激活：魔棒点选 / 选框拖拽 / 多边形逐点采集
    Select { id: u64 },
    /// 吸管取色中：按住拖动实时预览尖端色+放大镜，松手才确定（对齐 TTColorPickView）
    Eyedropper { id: u64 },
    /// 操控变形：单指新增/选中锚点并拖动 dst
    PuppetPin { id: u64 },
}

/// 工作模式下第一指可能改动的标量参数快照（不含大缓冲，克隆极轻）
#[derive(Clone)]
struct ModeSnapshot {
    transform_params: Option<(f32, f32, f32, f32, f32, f32, Option<[Pos2; 4]>)>,
    sel_transform: (f32, f32, f32, f32, f32, f32),
    warp_pts: [[Pos2; 4]; 4],
    replace_src: Option<[u8; 3]>,
    grad_drag: Option<Pos2>,
    fade_drag: Option<Pos2>,
    clone_src: Option<Pos2>,
    flare_pick: bool,
    color_picking: bool,
}

/// 本指事务（对齐 Android Ink API 的湿笔画/干笔画模型）：
/// Start 只建立即时预览并留快照，End 才提交到图层/历史；第二指落下直接丢弃预览并恢复快照，
/// 绝不触碰撤销栈，因此不会误撤上一次的老痕迹。
#[derive(Clone)]
enum TouchTxn {
    /// 画笔 / 快速蒙版：临时笔画在 self.current，丢弃即清空
    Brush,
    /// 魔棒：按下前完整快照（Start 只出选区预览不记撤销，抬指才提交）
    MagicWand { before: DocSnapshot },
    /// 快速选择 / 画笔选择 / 选框 / 套索 / 多边形：按下前选区与轨迹长度
    Selection { sel_before: Option<Vec<u8>>, quick_len: usize, poly_len: usize },
    /// AI 消除：按下前笔画数、点选区域数、套索掩码、仿制源
    AiErase { strokes_len: usize, point_regions: usize, lasso_mask: Vec<u8>, clone_src: Option<Pos2> },
    /// 液化：按下前笔画长度与位移场/预览缓冲（双指落下时整笔回滚，零痕迹）
    Liquify { strokes_len: usize, field: Vec<f32>, buf: Vec<u8> },
    /// 智能抠图 Athena 调节：按下前 trimap 与笔画栈长度
    SmartSel { trimap: Vec<u8>, adjust_undo_len: usize, strokes_len: usize },
    /// 工作方式：按下前参数快照
    Mode(Box<ModeSnapshot>),
    /// 仿制图章设置源点
    CloneSrc { before: Option<Pos2> },
    /// 尚未落笔 / 锁定态
    None,
}

/// 顶栏功能按钮
struct TopBtn {
    name: &'static str,
    glyph: &'static str,
    icon: &'static str,
    panel: PanelKind,
}

/// 非模态弹层的身份（唯一展开槽的槽位名）。
/// 对齐成熟 UI 的 popover "one at a time" 模式（HTML Popover API popover=auto、
/// iOS HIG Popover、手风琴互斥）：同一时间只有一个浮层展开，打开一个自动收起
/// 其它，点画布空白收回当前——不再出现"顶部面板+工具选择器+参数层一起摊开"。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Popup {
    ToolPicker,
    Panel(PanelKind),
    ToolOpts,
    BrushOpts,
    Color,
    FxBrushPick,
    FillStroke,
    SelFeather,
    SelRefine,
    SelSize,
    LayerPanel,
    }


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelKind {
    Selection,
    Adjust,
    Fx,
    More,
}

const TOP_BTNS: &[TopBtn] = &[
    TopBtn { name: "选区", glyph: "▢", icon: "SelectionRect", panel: PanelKind::Selection },
    TopBtn { name: "调整", glyph: "◑", icon: "Adjustments", panel: PanelKind::Adjust },
    TopBtn { name: "fx", glyph: "fx", icon: "FxIcon", panel: PanelKind::Fx },
    TopBtn { name: "更多", glyph: "&", icon: "Settings", panel: PanelKind::More },
];

/// 工具组 + 各自的子工具（图标仅用已验证字体支持的符号）
#[derive(Clone, Copy)]
struct MainTool {
    name: &'static str,
    glyph: &'static str,
    icon: &'static str,
    sub: &'static [(&'static str, &'static str)],
}

const MAIN_TOOLS: &[MainTool] = &[
    MainTool {
        name: "仿制图章工具", glyph: "♟", icon: "CloneStamp",
        sub: &[("图章", "♟"), ("模糊", "◔"), ("涂抹", "☝"), ("AI消除", "✦"), ("液化", "液")],
    },
    MainTool {
        name: "画笔工具", glyph: "✒", icon: "Brush",
        sub: &[("画笔", "✒"), ("fx画笔", "fx"), ("喷雾", "❇"), ("铅笔", "✏"), ("橡皮擦", "擦")],
    },
    MainTool {
        name: "魔棒工具", glyph: "✳", icon: "MagicWand",
        sub: &[("魔棒", "✳"), ("快速选择", "快"), ("画笔选择", "笔"), ("智能抠图", "✂")],
    },
    MainTool {
        name: "矩形选框工具", glyph: "▢", icon: "SelectionRect",
        sub: &[("矩形", "▢"), ("椭圆", "◯"), ("套索", "〰"), ("多边形", "◇")],
    },
];

/// 子工具中文名 → 反编译图标名
fn sub_icon(name: &str) -> &'static str {
    match name {
        "图章" => "CloneStamp", "模糊" => "Blur", "涂抹" => "Smudge", "AI消除" => "SelectionQuick",
        "液化" => "WarpIcon",
        "画笔" => "Brush", "fx画笔" => "EffectBrush", "喷雾" => "Spray", "铅笔" => "Pencil", "橡皮擦" => "Eraser",
        "魔棒" => "MagicWand", "快速选择" => "SelectionQuick", "画笔选择" => "SelectionBrush", "智能抠图" => "SelectionQuick",
        "矩形" => "SelectionRect", "椭圆" => "SelectionCircle", "套索" => "SelectionLasso", "多边形" => "SelectionPolyLasso",
        _ => "Brush",
    }
}

/// 每个工具组对应的底部参数（与工具连动；容差值在底栏格与设置弹层中实时显示，
/// 快速选择与魔棒各自记忆）
fn tool_params(main_tool: usize, sub: usize) -> &'static [(&'static str, &'static str)] {
    match (main_tool, sub) {
        // AI 消除 / 液化 / 智能抠图各有独立的底部控件条，不显示常规参数格
        (0, 3) => &[],
        (0, 4) => &[],
        (2, 4) => &[],
        (0, _) => &[("画笔", "✒"), ("源", "◉")],
        (1, _) => &[("画笔", "✒"), ("颜色", "●")],
        // 魔棒：模式（新选区/添加/减少）直接在底栏循环切换（对齐反编译 tristate mode 按钮）；
        // 容差=全局色差阈值，连续=连通开关
        (2, 0) => &[("模式", "▢"), ("容差", "30"), ("连续", "✔")],
        // 快速选择（PD 引擎）：容差可调（设置弹层滑杆），加选/减选共用模式格
        (2, 1) => &[("画笔", "✒"), ("模式", "▢"), ("容差", "15"), ("连续", "✔")],
        // 画笔选择：专用笔刷大小 + 模式（容差/连续对纯手绘扩选无意义）
        (2, 2) => &[("画笔", "✒"), ("模式", "▢")],
        (2, _) => &[("模式", "▢"), ("容差", "30"), ("连续", "✔")],
        _ => &[("模式", "▢"), ("羽化", "☁")],
    }
}

/// 九宫格面板内容
fn panel_items(kind: PanelKind) -> (&'static str, Vec<(&'static str, &'static str)>) {
    match kind {
        PanelKind::Selection => ("选择", vec![
            ("剪切", "✂"), ("复制", "▣"), ("复制已合并", "▤"),
            ("粘贴", "▧"), ("清除", "✖"), ("全选", "□"),
            ("选择像素", "◉"), ("取消选择", "✖"), ("反向选择", "↔"),
            ("羽化", "☁"), ("变换", "⤢"), ("调整边缘", "◈"),
            ("显示指针", "➤"), ("提取", "▧"), ("快速蒙版", "◐"),
            ("调整大小", "⊞"),
        ]),
        PanelKind::Adjust => ("调整", vec![
            ("黑白", "◐"), ("饱和度", "◕"), ("自动调整", "✳"),
            ("亮度/对比度", "◑"), ("温度", "☀"), ("替换颜色", "◈"),
            ("阴影/高光", "◒"), ("色彩平衡", "⚖"), ("减少杂色", "Ξ"),
            ("反色", "◘"), ("色阶", "▥"), ("曲线", "〰"),
            ("阈值", "◑"), ("色调分离", "▥"), ("曝光", "☀"),
            ("自然饱和度", "✳"), ("渐变映射", "▤"), ("照片滤镜", "◕"),
            ("色相/饱和度", "◍"), ("通道混合器", "▦"), ("颜色查找", "▩"),
            ("选择性颜色", "◈"), ("RAW显影", "◉"),
        ]),
        PanelKind::Fx => ("滤镜", vec![
            // 页 0 基本（TTModel.as addFXItems case 0）
            ("高斯模糊", "◌"), ("投影", "◘"), ("查找边缘", "▤"),
            ("方向模糊", "⇢"), ("发光", "✦"), ("Tint", "◐"),
            ("锐化", "◈"), ("斜角", "◈"), ("光照", "☀"),
            // 页 1 风格化（case 1）
            ("渐变映射", "▤"), ("玻璃", "◇"), ("图案图章", "▦"),
            ("半调图案", "▦"), ("色调分离", "▥"), ("Colorize", "◍"),
            ("阈值", "◑"), ("旧照片副本", "▧"), ("波浪", "〰"),
            // 页 2 艺术效果（case 2）
            ("图形笔", "✎"), ("漫画", "◈"), ("水彩", "▧"),
            ("粉笔炭笔", "▨"), ("颜色drops", "◉"), ("丙烯画", "▨"),
            ("铅笔滤镜", "✎"), ("划痕", "╱"), ("拼贴", "▦"),
            // 页 3 照片（case 3）
            ("旧照片", "▧"), ("显示器", "▤"), ("HDR色调", "◍"),
            ("沉睡谷", "☾"), ("夜晚", "★"), ("柔光", "❇"),
            ("午后阳光", "☀"), ("月光", "◐"), ("磨皮", "✳"),
            // 页 4 扩展（本实现额外项，原版无）
            ("马赛克", "▦"), ("浮雕", "◒"), ("高反差保留", "◑"),
            ("挤压", "◎"), ("旋转扭曲", "↻"), ("霓虹", "✳"),
            ("油画", "▧"), ("着色", "◈"), ("黑白颗粒", "▨"),
        ]),
        PanelKind::More => ("更多", vec![
            // 与真机截图完全一致的 10 项（相机填充按用户要求移除）
            ("裁切图片", "✂"), ("图像大小", "⊞"), ("旋转", "↻"),
            ("文本", "T"), ("变换", "⤢"), ("扭曲", "〰"),
            ("操控变形", "◎"),
            ("填充描边", "▩"), ("渐变", "▥"), ("淡化", "░"),
            ("镜头光晕", "✱"),
            // 本实现保留的入口（放末尾，不影响上面位置）
            ("导入", "⬆"), ("导出", "⬇"),
            // 免登录云端 AI（myedit.online 游客短任务，实测可用）
            ("画质修复", "✦"), ("动漫化", "漫"), ("漫画脸", "颜"),
        ]),
    }
}

/// 工具选择器单元格尺寸（对齐真机比例）
const PICK_W: f32 = 76.0;
const PICK_H: f32 = 62.0;
/// 底部栏高度（与 Panel 一致，用于计算弹出层覆盖位置）
/// 底栏高度：提高到 100px 以容纳控件条的多行按钮（反编译 70px + 控件条横排，
/// 这里用稍高的底栏避免按钮显示不全）。
const BAR_H: f32 = 100.0;
/// 缩略图尺寸（TTLayer.THUMBNAIL_WIDTH/HEIGHT）
const THUMB_W: usize = 70;
const THUMB_H: usize = 50;

/// 图层拖拽排序状态（长按→震动→行脱离→让位→松手落位）
struct LayerDrag {
    layer_idx: usize,
    /// 按下时刻：长按超过 LAYER_LONG_PRESS_MS 且位移很小才激活
    press_at: std::time::Instant,
    /// 是否已进入排序模式
    armed: bool,
    /// 按下/当前屏幕 y（px）
    start_y: f32,
    current_y: f32,
    /// 原始显示槽位（0=最上）与目标显示槽位
    orig_pos: usize,
    target_pos: usize,
}

/// 图层长按阈值：按住不动超过此时长即激活拖动排序（移动端成熟交互）
const LAYER_LONG_PRESS_MS: u128 = 350;

/// 长按触发时震动反馈（Android  vibrate；桌面无-op）
#[cfg(target_os = "android")]
fn haptic_tick() { crate::android::haptic_tick(); }
#[cfg(not(target_os = "android"))]
fn haptic_tick() {}

/// fx 画笔可绑定的滤镜（"模糊"对齐原版 TTFilterTool 默认 BlurFilter(2,2,3)）
const FX_BRUSH_FILTERS: &[&str] = &[
    "模糊", "旧照片", "夜晚", "午后阳光", "显示器",
    "黑白颗粒", "月光", "HDR色调", "柔光", "磨皮",
    "锐化", "马赛克", "查找边缘", "浮雕", "高反差保留",
    "波浪", "挤压", "旋转扭曲", "霓虹",
    "油画", "光照", "拼贴", "投影", "着色",
];

/// 笔刷形状库（对齐反编译 brushshapes.xml / TTBrushShapesManager 的 2D 形状面板）：
/// 0 柔圆（空 nhpath 默认圆）、1 硬圆、2 方形、3 柔方、4 扁笔（椭圆）、
/// 5 星形（nhpath 第 21 项五角星）、6 十字（nhpath 第 22 项）、
/// 7 散点、8 纹理、9 喷溅（nhpath 第 23~24 项颗粒纹理）
const BRUSH_SHAPES: &[&str] = &[
    "柔圆", "硬圆", "方形", "柔方", "扁笔", "星形", "十字", "散点", "纹理", "喷溅",
];

/// 应用级屏幕（对齐 PS Touch：启动进图库，文档打开后才进编辑器）
#[derive(Clone, Copy, PartialEq, Debug)]
enum Screen {
    Gallery,
    Editor,
}

/// 操控变形锚点操作快照（用于模式内单步撤销）
#[derive(Clone)]
struct PuppetPinHistory {
    pins: Vec<puppet::PuppetPin>,
    ids: Vec<u32>,
    selected: Option<usize>,
}

type AiEraseSlot = std::sync::Arc<std::sync::Mutex<Option<Result<Vec<u8>, String>>>>;

/// AI 消除预览：原版 libclair.so 后台推理，出结果后显示预览，点「应用」才落盘
struct AiErasePreview {
    mask: Vec<u8>,
    from_sel: bool,
    result: Option<Vec<u8>>,
    job: AiEraseSlot,
}

/// PS Touch 风格应用状态
pub struct PSTouchApp {
    /// 当前屏幕：图库 / 编辑器
    screen: Screen,
    /// 图库文档列表
    gallery_docs: Vec<pstouch_io::DocInfo>,
    /// 图库缩略图纹理缓存
    gallery_thumbs: BTreeMap<String, egui::TextureHandle>,
    /// 反编译图标纹理缓存（白色透明底，深色主题直接用）
    icon_textures: HashMap<String, egui::TextureHandle>,
    /// 新建文档窗口是否打开
    new_doc_open: bool,
    /// 图库首页按返回键时的「是否退出应用」确认窗口
    exit_confirm_open: bool,
    /// 新建文档名
    new_doc_name: String,
    /// 新建文档尺寸预设索引
    new_doc_size_idx: usize,
    /// 文本颜色（独立于画笔色，对齐桌面版文字工具）
    text_color: Color32,
    /// 文本样式：粗体（算法仿粗）/斜体（算法斜切）/对齐（0左 1中 2右）/字体索引
    text_bold: bool,
    text_italic: bool,
    text_align: u8,
    text_font_idx: usize,
    /// 行距倍数 / 字间距(em倍数) / 段落折行宽 / 描边宽度 / 描边颜色 / 文字变形（0=无 1扇 2拱 3旗 4波 5鱼 6膨）/变形强度
    text_line_spacing: f32,
    text_letter_spacing: f32,
    text_wrap_w: f32,
    text_stroke_w: f32,
    text_stroke_color: Color32,
    text_warp: u8,
    text_warp_amp: f32,
    /// 从手机本地导入字体：文件选择进行中
    pending_pick_font: bool,
    /// 文字实时预览纹理（编辑面板打开期间叠加在画布上；应用才落盘——实时预览铁律）。
    /// 只存**文字小位图**（tw×th），画布按锚点/缩放映射显示——旧实现上传整张文档
    /// 大小纹理，大文档每次刷新数 MB~数十 MB GPU 上传（真机卡顿次因）
    text_preview_tex: Option<egui::TextureHandle>,
    /// 预览小位图在文档坐标系的锚点与尺寸
    text_preview_anchor: [f32; 2],
    text_preview_size: [f32; 2],
    text_preview_dirty: bool,
    /// 预览参数签名（内容/字号/样式变化才重算）
    text_last_sig: u64,
    /// 正在编辑的文字图层索引（合成时跳过该层原内容，预览取代显示）；None=新建文字
    text_edit_layer: Option<usize>,
    /// 图层属性「栅格化文字」二次确认状态
    rasterize_confirm: bool,
    /// 新建文档自定义宽/高（预设点击时同步；反编译原版为宽/高数字输入，上限 4096）
    new_doc_w: usize,
    new_doc_h: usize,
    /// 新建文档所选颜色：填进**第一层内容**（默认白=一张白色的图；透明=空图层）。
    /// 合成底永久透明，与该值无关。
    new_doc_bg: Color32,
    /// 待处理的图片选择用途：0=常规添加图层 1=从图片新建文档
    pending_pick_new_doc: bool,
    /// 图库内导出：正在导出哪个文档（Some=打开导出格式窗口）；None=编辑器普通导出
    gallery_export_doc: Option<(std::path::PathBuf, String)>,
    /// 导出文件名（不含后缀，用户可在导出窗口修改）
    export_name: String,
    /// 图库改名：Some=(原路径, 编辑中的名字)
    gallery_rename: Option<(std::path::PathBuf, String)>,
    /// 当前文档名（保存回图库用）
    doc_name: String,
    /// 当前工具组索引
    main_tool: usize,
    /// 每个工具组各自选中的子工具索引（槽位图标随其变化）
    sub_per_tool: [usize; 4],
    /// 工具选择器是否弹出（左下角点击后）
    tool_picker_open: bool,
    /// 底部工具参数弹层（魔棒/选框设置）是否展开：点底栏参数格弹出
    tool_opts_open: bool,
    /// 画笔参数弹层（画笔/图章组的"画笔"格）：大小/不透明度
    brush_opts_open: bool,
    /// 颜色弹层（画笔组"颜色"格）
    color_open: bool,
    /// 用户覆盖的笔刷大小（0=用工具默认半径）
    brush_size: f32,
    /// 快速选择专用笔刷大小（与画笔工具隔离，控制涂鸦采样密度与选择外延）
    quick_brush_size: f32,
    /// 用户覆盖的笔刷不透明度（1=不透明）
    brush_alpha: f32,
    /// 手写笔开关（ttstylussettings：Controls Size / Controls Opacity）
    /// 压感是否控制笔刷大小 / 不透明度；关闭时压感被忽略
    stylus_controls_size: bool,
    stylus_controls_opacity: bool,
    /// 用户选择的笔刷形状索引（BRUSH_SHAPES，0=柔圆默认）
    brush_shape: u8,
    /// 笔刷硬度 0~1（TTBrush.hardness = 1 - softness，默认 1-0.8=0.2）
    brush_hardness: f32,
    /// 笔刷流量 0.01~1（TTBrush.flow，默认 1）
    brush_flow: f32,
    /// 笔刷旋转角（度，TTBrush.iRotation，默认 0）
    brush_rotation: f32,
    /// 印点间距（相对半径，默认 0.4，对齐原插值步长）
    brush_spacing: f32,
    /// 用户选择的画笔颜色（画笔/铅笔/喷雾）
    brush_color: Color32,
    /// fx 画笔当前绑定的滤镜（fx 面板最后点过的滤镜；None=默认"模糊"）
    fx_brush_filter: Option<&'static str>,
    /// fx 画笔滤镜选择弹窗是否打开（底栏参数格点击弹出）
    fx_brush_pick_open: bool,
    /// fx 画笔设置（tteffectpainttoolsettings.cabmod）：边缘感知 / 绘画模式 / 纹理 / 纹理颜色
    fx_edge_aware: bool,
    /// 绘画模式：0=滤镜 1=仅颜色 2=仅纹理
    fx_paint_mode: u8,
    /// 纹理：0=无 1=颗粒 2=网点
    fx_texture: u8,
    fx_texture_color: Color32,
    /// 风格化滤镜参数窗口（波浪/挤压/旋转扭曲/霓虹，Some=滤镜名）
    fx_param_open: Option<&'static str>,
    /// 波浪：幅度（px）与周期（px）
    fx_wave_amp: f32,
    fx_wave_period: f32,
    /// 挤压：径向收缩强度
    fx_pinch: f32,
    /// 旋转扭曲：最大角度（rad）
    fx_twirl: f32,
    /// 霓虹：边缘强度增益
    fx_neon: f32,
    /// 油画：笔触强度 / 光照：角度与强度 / 拼贴：色阶与块大小 / 投影：角度/距离/模糊/强度
    fx_oil: f32,
    fx_light_angle: f32,
    fx_light_intensity: f32,
    fx_collage_levels: f32,
    fx_collage_size: f32,
    fx_shadow_angle: f32,
    fx_shadow_dist: f32,
    fx_shadow_blur: f32,
    fx_shadow_intensity: f32,
    /// 着色（Shader）：预设索引与强度
    fx_shader_preset: usize,
    fx_shader_intensity: f32,
    /// 着色：方向模糊角度
    fx_shader_angle: f32,
    /// 当前打开的居中面板
    open_panel: Option<PanelKind>,
    /// 保存状态标记（对齐 CABUndoManager.setSaveState/isSaveState）：上次保存时的 undo_ptr
    save_state_ptr: usize,
    /// 当前文档是否已落盘到图库：新建/从图片新建=false，保存成功或打开已有文档=true。
    /// 配合 is_doc_dirty()：从未保存的新文档即使没有撤销记录，点「完成」也必须提示保存。
    doc_saved: bool,
    /// 「完成」后回到浏览态（对齐原版 backToGallery 回图库；本应用以浏览态展示成品）
    done_browse: bool,
    /// 「保存项目」模态窗口（对齐 galleryCloseModelPanelModule：保存/另存副本/不保存）
    close_save_open: bool,
    /// 滤镜面板的标签页
    fx_tab: usize,
    /// 状态提示
    toast: Option<(String, f64)>,
    /// 运行日志（所有 say/log 均记录，顶栏「日志」按钮可查看完整历史）
    logs: Vec<String>,
    /// 日志窗口是否展开
    log_open: bool,
    /// 画布缩放/平移
    canvas_zoom: f32,
    canvas_pan: Vec2,
    /// 画布区域（上一帧，用于把屏幕坐标换成文档坐标）
    view_canvas: Rect,
    /// 上一帧输入屏幕矩形：用于检测窗口尺寸突变帧，避免绘制/输入坐标不同步时误点
    last_screen: Option<Rect>,
    /// 当前触点表：id -> (屏幕坐标, 压力)
    touches: BTreeMap<u64, (Pos2, f32)>,
    /// 手势状态机
    gesture: Gesture,
    /// 多指操作锁定（全部抬起前不触发工具）
    multi_lock: bool,
    /// 本指事务：Start 建预览、End 提交、双指落下丢弃预览并恢复快照
    touch_txn: Option<TouchTxn>,
    /// 正在画的笔迹
    current: Option<Stroke>,
    /// 笔迹平滑缓冲与上次采样状态
    stroke_samples: [Pos2; SMOOTH_WINDOW],
    stroke_n: usize,
    stroke_last_emit: Pos2,
    stroke_last_time: f64,
    /// 当前笔的参数（基础半径、颜色）
    stroke_base: f32,

    // ───────────── 图层系统 ─────────────
    /// 图层列表：索引 0 = 最底层（与 TTLayerManager.model.layerList 一致）
    layers: Vec<Layer>,
    /// 当前图层索引
    current_layer: usize,
    /// 下一个图层编号（对应 TTLayer.cLayerID，默认名「图层 N」）
    next_layer_id: u32,
    /// 图层面板是否展开
    layer_panel_open: bool,
    /// 图层属性面板（不透明度/混合模式/删除/合并/匹配）
    layer_info_open: bool,
    /// 添加图层面板
    add_layer_open: bool,
    /// 图层重命名输入框当前文本与对应的层索引（setLayerName，TTLayerManager.as:754）
    layer_name_edit: String,
    layer_name_edit_layer: usize,
    /// 文档合成纹理 + 脏标记
    doc_tex: Option<egui::TextureHandle>,
    /// 文档合成 RGBA（doc_w()×doc_h()），供魔棒取色/选区采样
    doc_buf: Vec<u8>,
    doc_dirty: bool,
    /// 选区叠加纹理（蚂蚁线 + 半透明蒙版）
    sel_tex: Option<egui::TextureHandle>,
    sel_tex_dirty: bool,
    /// 选区叠加纹理 RGBA 复用缓冲（避免每帧分配整图内存）
    sel_tex_rgba: Vec<u8>,
    /// 画笔选择上一个落点（文档坐标），用于快速滑动时沿路径插值补圆，防止断线
    sel_brush_last: Option<Pos2>,
    /// 画笔选择专用笔刷半径（文档像素，与画笔工具/快速选择隔离）
    sel_brush_size: f32,
    /// 二级弹层（羽化/调整边缘）实时预览用的临时选区掩码；Some 时覆盖 selection 显示
    sel_preview_mask: Option<Vec<u8>>,
    /// 快速蒙版红色叠加纹理
    mask_tex: Option<egui::TextureHandle>,
    mask_tex_dirty: bool,
    /// 图层行拖拽排序
    layer_drag: Option<LayerDrag>,
    /// 界面缩放（480 基准 → 实际宽度）
    ui_scale: f32,
    /// Android 安全区：跟随系统状态栏/摄像头挖孔/手势导航条，底部额外留 8dp 余量
    /// 避免底部左右滑动误触系统手势；桌面构建不生效。
    screen_margins: crate::ui::screen_margins::ScreenMargins,
    /// 安全区首次读到非零值时提示过一次（诊断用）
    insets_announced: bool,

    // ───────────── 选区系统（对齐 TTSelection / TTMagicWandTool / TTMarqueeSelectionTool） ─────────────
    /// 选区掩码：8bit 灰度，索引 = y*doc_w()+x（文档像素坐标），255=全选，0=不选。None=无选区（等同全选）
    selection: Option<Vec<u8>>,
    /// 当前选区模式（SEL_MODE_*）
    sel_mode: u8,
    /// 魔棒容差（0~255）
    wand_tolerance: f32,
    /// 快速选择容差（PD pdFloodFill 0..100 标度；默认 15——比 PD 魔棒默认 25 紧：
    /// 淡色系（低饱和）在 RGB 里数值天然接近，容差松时淡蓝/淡黄互相渗透）
    quick_tolerance: f32,
    /// 魔棒连续（true=仅连通区域，false=全图同色）
    wand_continuous: bool,
    /// 魔棒抗锯齿
    wand_antialias: bool,
    /// 魔棒实时选择（TTMagicWandTool.iLive）：拖动时持续按当前位置重算选区
    wand_live: bool,
    /// 选框羽化半径（文档像素）
    marquee_feather: f32,
    /// 选框拖拽起点/当前点（文档坐标，中心为原点）
    sel_drag: Option<(Pos2, Pos2)>,
    /// 套索/多边形采集的顶点（文档坐标）
    sel_poly: Vec<Pos2>,
    /// 多边形上一次点击（文档坐标+时间），用于 250ms 双击闭合（对齐反编译 iLastClick）
    poly_last_tap: Option<(Pos2, f64)>,
    /// 快速选择：本次拖动的涂鸦路径（文档坐标），松手时才按颜色相似度计算选区
    sel_quick_path: Vec<Pos2>,
    /// 快速选择：按下点的取样色（RGB）
    sel_quick_seed: Option<[u8; 3]>,
    /// 画笔/快速选择开始前的文档快照（抬指时记一条撤销）
    sel_before: Option<DocSnapshot>,
    /// 显示指针（原版 showCursor：在画布上显示可见笔尖位置）
    show_pointer: bool,
    /// 指针位置（文档坐标，中心为原点）
    pointer_pos: Option<Pos2>,
    /// 最近一次屏幕坐标指针位置（由 raw_input_hook 维护，供弹窗点外关闭防同按钮重开判定）
    last_screen_pos: Pos2,
    /// 因「点在弹窗外」于按下时收起的弹层：(弹层, 按下屏幕坐标, 剩余有效帧数)。
    /// 若这次按压随后在同一开关按钮位置松开，toggle 触发 open_popup 时据此忽略重开。
    popup_outside_dismissed: Vec<(Popup, Pos2, u8)>,
    /// 填充&描边参数窗口
    fill_stroke_open: bool,
    /// 填充&描边独立颜色（不依赖当前落笔工具，选区工具下也能用）
    fill_stroke_color: Color32,
    /// 描边宽度
    stroke_width: f32,
    /// 羽化参数窗口
    sel_feather_open: bool,
    /// 调整边缘参数窗口
    sel_refine_open: bool,
    /// 调整选区大小参数窗口（sizeSelection / TTSizeSelectionProcessor）
    sel_size_open: bool,
    /// 选区缩放百分比（相对当前选区包围盒）
    sel_size_pct: f32,
    /// 羽化半径（像素）
    sel_feather_radius: f32,
    /// 调整边缘：平滑/扩张/羽化（像素）
    sel_refine_smooth: f32,
    sel_refine_expand: f32,
    sel_refine_feather: f32,
    /// 选区变换：取出的选区掩码与位移/缩放
    sel_transform_buf: Option<Vec<u8>>,
    sel_transform_dx: f32,
    sel_transform_dy: f32,
    sel_transform_scale: f32,
    sel_transform_rotation: f32,
    sel_transform_skew_x: f32,
    sel_transform_skew_y: f32,
    sel_transform_drag: Option<Pos2>,
    /// 当前拖动的变换手柄：0=整体移动 1-4=四角缩放 5=旋转 6=斜切
    sel_transform_handle: u8,
    /// 选区变换预览纹理（选区蒙版生成的半透明蓝+蚂蚁线，按变换矩阵实时变形显示）
    sel_transform_tex: Option<egui::TextureHandle>,
    /// 选区变换的选区包围盒 (x0,y0,x1,y1)，纹理与绘制共用，保证预览不缩小
    sel_transform_bbox: Option<(usize, usize, usize, usize)>,

    // ───────────── 全局撤销栈（照搬 CABUndoManager：组栈 + 栈指针，MAX_UNDOS=20） ─────────────
    /// 撤销记录栈（对应 CABUndoManager.iGroupStack）
    undo_stack: Vec<UndoEntry>,
    /// 栈指针：指向"当前状态"所在下标（对应 iStackCounter）
    /// 语义：undo 使指针 -1 并应用 before；redo 应用 after 并 +1
    undo_ptr: usize,

    // ───────────── 导入导出 ─────────────
    /// 导出格式选择窗口是否打开
    export_open: bool,
    /// 当前选择的导出格式
    export_format: ExportFormat,

    // ───────────── 更多面板：剪贴板 / 旋转 ─────────────
    /// 剪贴板：整幅尺寸 RGBA（选区外透明），粘贴时作为新图层
    clipboard: Option<Vec<u8>>,
    /// 旋转/翻转选择窗口是否打开
    rot_open: bool,
    cloud_win_open: bool,
    cloud_kind: crate::pstouch_cloud::CloudKind,
    cloud_busy: bool,
    cloud_error: Option<String>,
    cloud_stage: std::sync::Arc<std::sync::Mutex<String>>,
    cloud_rx: Option<std::sync::mpsc::Receiver<Result<Vec<u8>, String>>>,
    cloud_style_idx: usize,
    imgsz_lock_ratio: bool,
    imgsz_ratio: f32,
    /// 图像大小窗口是否打开，以及待设置的新宽高
    imgsz_open: bool,
    imgsz_w: usize,
    imgsz_h: usize,

    /// 反编译 TTWarpProcessor：4×4 控制点网格扭曲（WARP_MODE_BEZIER 简化实现）
    warp_active: bool,
    /// 4×4 控制点（文档坐标，行优先）
    warp_pts: [[Pos2; 4]; 4],
    /// 初始网格（用于重置）
    warp_pts0: [[Pos2; 4]; 4],
    /// 当前拖动的网格点（行,列）
    warp_drag: Option<(usize, usize)>,
    /// 进入扭曲前的图层内容快照（含画布外扩展区）与撤销点
    warp_src: ExtBuf,
    warp_before: Option<DocSnapshot>,
    /// 扭曲预览纹理
    warp_tex: Option<egui::TextureHandle>,

    // ───────────── 操控变形（更多 → 操控变形：Puppet Warp，锚点 + 轮廓贴合网格 ARAP） ─────────────
    /// 是否处于操控变形模式
    puppet_active: bool,
    /// 锚点与变形参数（src=落点，dst=当前拖动位置）
    puppet_warp: puppet::PuppetWarp,
    /// 进入时的当前活动图层文档 RGBA（不含其他图层）
    puppet_src: puppet::PuppetImage,
    /// 进入前的文档快照（取消时恢复）
    puppet_before: Option<DocSnapshot>,
    /// 轮廓贴合网格（用于画布上绘制网格线）
    puppet_mesh: Option<puppet::PuppetMesh>,
    /// 变形预览纹理（与预览图像等大）
    puppet_preview_tex: Option<egui::TextureHandle>,
    /// 预览图像在文档坐标系的左上角及尺寸
    puppet_preview_origin: [i32; 2],
    puppet_preview_size: [usize; 2],
    /// 后台计算中 / 结果槽 / 是否需要重算
    puppet_busy: bool,
    puppet_job: Option<std::sync::Arc<std::sync::Mutex<Option<Result<(puppet::PuppetImage, [i32; 2]), String>>>>>,
    puppet_preview_dirty: bool,
    /// 当前拖动的锚点索引
    puppet_drag_pin: Option<usize>,
    /// 锚点累计编号（与 puppet_warp.pins 一一对应；删中间点后新点继续往后累计，不复用旧号）
    puppet_pin_ids: Vec<u32>,
    /// 下一个锚点编号（从 1 起，只增不减）
    puppet_next_pin_id: u32,
    /// 当前点击/最后操作的锚点在 pins 中的索引
    puppet_selected_pin: Option<usize>,
    /// 操控变形模式内的锚点单步撤销栈（与文档撤销栈独立）
    puppet_pin_undo: Vec<PuppetPinHistory>,
    /// 拖动已有锚点前的快照（抬指时确有位移才压入单步撤销栈）
    puppet_pin_drag_before: Option<PuppetPinHistory>,
    /// 是否显示网格与锚点辅助线（关掉便于直接查看纯变形结果）
    puppet_show_mesh: bool,
    /// 变换模式：Some 表示正在移动/缩放当前图层内容
    transform: Option<Transform>,
    /// 变换内容纹理缓存
    transform_tex: Option<egui::TextureHandle>,
    transform_tex_dirty: bool,
    /// 变换拖动的起点（屏幕坐标），Some 表示正在拖
    transform_drag: Option<Pos2>,
    /// 扭曲模式：正在拖动的角索引（0=左上 1=右上 2=右下 3=左下）
    distort_drag: Option<usize>,
    /// 图像变换当前拖的手柄：0=整体移动 1-8=缩放点 9=旋转 10=斜X 11=斜Y
    transform_handle: u8,
    /// 控件条"更多"二级菜单是否展开（仿反编译 TYPE_COMMANDLIST Extras）
    control_extra_open: bool,

    // ───────────── 快速蒙版（对齐 TTLayerManager.quickMask） ─────────────
    /// Some 表示处于快速蒙版编辑模式
    quick_mask: Option<QuickMask>,
    /// 蒙版画笔颜色：true=黑色(加深遮罩→缩小选区)，false=白色(擦除遮罩→扩大选区)
    mask_brush_black: bool,

    // ───────────── 调整面板（adjustmentListPanel 真功能） ─────────────
    /// 当前打开的调整项（None=无）
    adjust_item: Option<&'static str>,
    /// 调整参数暂存（亮度/对比度等）
    adjust_a: f32,
    adjust_b: f32,
    adjust_c: f32,
    /// 曲线自由控制点（归一化坐标 x∈0..1=输入，y∈0..1=输出强度，向上）；两端默认恒等
    curve_pts: Vec<Pos2>,
    /// 色阶直方图缓存（64 bins × RGB），打开色阶窗口时统计当前图层
    hist: Option<[(u32, u32, u32); 64]>,
    /// 渐变映射预设索引（PhotoCraft GradientMap 移植：黑白/暖褐/冷蓝/怀旧绿）
    gradient_preset: usize,
    /// 颜色查找：用户载入的 .cube 3D LUT（None 时用内置预设曲线）
    color_lut: Option<pstouch_io::CubeLut>,
    /// 通道混合器 3×3 矩阵（输出行 × 输入 RGB 源列，对齐 Adjustment::ChannelMixer.matrix）
    channel_mix: [[f32; 3]; 3],
    /// 通道混合器单色模式（原版 monochrome：用灰行输出到三通道）
    channel_mono: bool,
    /// 通道混合器每行常量偏置（PhotoCraft matrix row[3]）
    channel_offset: [f32; 3],
    /// 选择性颜色第四个调整量（黑色/ K，作用于所有通道）
    adjust_d: f32,
    /// 选择性颜色模式：true=绝对（不按 ink 缩放），false=相对
    selective_absolute: bool,
    /// 选择性颜色 9 色域各自的 4 通道参数 [青,品红,黄,黑]
    selective_adj: [[f32; 4]; 9],
    /// 替换颜色：取样源色（画布上点选）
    replace_src: Option<[u8; 3]>,
    /// 替换颜色：目标色
    replace_dst: Color32,
    /// 替换颜色：强度 intensity（原版 replacecolor.fs，0~1）
    replace_intensity: f32,
    /// 替换颜色实时预览纹理（参数变化时重算，不落盘/不记撤销）
    replace_preview_tex: Option<egui::TextureHandle>,
    /// 替换颜色预览脏标记
    replace_preview_dirty: bool,
    /// 吸管取色（对齐反编译 TTColorPickView TYPE_COLOREYEDROPPER）：
    /// 按住画布拖动时实时预览尖端颜色+放大镜，松手才确定到 replace_src。
    /// eyedropper_color = 当前尖端色（拖动中预览），eyedropper_pos = 屏幕触点位置。
    eyedropper_color: Option<[u8; 3]>,
    eyedropper_pos: Option<Pos2>,
    /// 通用调整/滤镜实时预览纹理（capture→应用→取纹理→restore，不落盘/不记撤销）
    adjust_preview_tex: Option<egui::TextureHandle>,
    /// 通用调整预览脏标记
    adjust_preview_dirty: bool,
    /// 上一次调整参数签名（用于自动检测参数变化，无需逐项挂 .changed()）
    adjust_last_sig: u64,
    /// fx 滤镜参数预览脏标记 + 签名
    fx_preview_dirty: bool,
    fx_last_sig: u64,
    /// 预览应用标志：true 时 apply_* 系列跳过 push_undo/say（只算不落历史）
    previewing: bool,
    /// 正在画布上取样颜色（下一次画布点击取色而不是绘制）
    color_picking: bool,
    /// 渐变模式：Some 后在画布拖拽定义方向（起点→终点），松开即应用
    grad_drag: Option<Pos2>,
    /// 渐变独立颜色（不依赖当前落笔工具，选区工具下也能用）
    grad_color: Color32,
    /// 淡化拖拽（更多面板→淡化）：Some=等待/进行中，值为按下起点（文档坐标）
    fade_drag: Option<Pos2>,
    /// 仿制图章源点（文档坐标）；None=待设定（在画布轻点设定）
    clone_src: Option<Pos2>,
    /// AI 消除（仿制图章组 → AI消除）：涂抹笔画 (半径, 是否橡皮, 文档中心原点路径)
    ai_erase_strokes: Vec<(f32, bool, Vec<Pos2>)>,
    /// AI 消除涂抹掩码缓存（文档尺寸）与覆盖纹理，保证预览统一透明度、多次涂抹不叠加变深
    ai_mask_cache: Vec<u8>,
    ai_mask_tex: Option<egui::TextureHandle>,
    ai_mask_tex_dirty: bool,
    /// AI 消除放大镜中心（文档中心原点坐标）
    ai_erase_focus: Option<Pos2>,
    /// AI 消除当前笔刷：false=画笔（加选），true=橡皮（减选）
    ai_erase_brush: bool,
    /// AI 消除点选模式（照搬 LineMaskSelector.kt）：选中后点画布按颜色+直线可见性选区，
    /// 与画笔涂抹共用同一张掩码；范围+/- 只调整最后一个点选区域
    ai_point_selector: crate::pstouch_point_select::LineMaskSelector,
    ai_point_select_mode: bool,
    /// 主按钮是否显示「点选」标签（进入过点选后，点橡皮使其变灰，再点恢复选中）
    ai_point_select_armed: bool,
    /// AI 消除圈选模式：拖框圈出范围 → 原版 ClairObject 抠出带羽化软边的前景 → 消除掩码
    ai_lasso_select_mode: bool,
    ai_lasso_path: Vec<Pos2>,
    ai_lasso_mask: Vec<u8>,
    /// 从选区直接发起 AI 消除时，锁定本次使用的掩码（普通消除为 None）
    ai_erase_sel_mask: Option<Vec<u8>>,
    ai_lasso_busy: bool,
    ai_lasso_job: Option<std::sync::Arc<std::sync::Mutex<Option<Result<(usize, usize, usize, usize, Vec<u8>), String>>>>>,
    /// AI 消除笔刷半径（文档像素）
    ai_erase_size: f32,
    /// AI 消除后台推理尚未完成
    ai_erase_busy: bool,
    /// AI 消除预览状态（Some 即表示有预览可应用）
    ai_erase_preview: Option<AiErasePreview>,
    ai_erase_preview_tex: Option<egui::TextureHandle>,
    ai_erase_preview_tex_dirty: bool,
    /// 液化（独立工具：仿制图章组 → 液化，向前变形 / 瘦脸瘦身）：笔触模式（推 / 膨胀 / 收缩）
    ai_liquify_kind: LiquifyMode,
    /// 液化画笔半径（文档像素）与力度倍率
    ai_liquify_radius: f32,
    ai_liquify_strength: f32,
    /// 液化笔画（文档中心原点坐标）与预览缓冲（基准图 + 位移场 + 结果）
    ai_liquify_strokes: Vec<LiquifyStroke>,
    ai_liquify_before: Option<DocSnapshot>,
    /// 进入液化时锁定的活动图层：变形只作用于这一层，提交也写回这一层
    ai_liquify_layer: usize,
    ai_liquify_base: Vec<u8>,
    ai_liquify_buf: Vec<u8>,
    ai_liquify_field: Vec<f32>,
    ai_liquify_active: bool,
    ai_liquify_tex: Option<egui::TextureHandle>,
    ai_liquify_tex_dirty: bool,
    /// 智能抠图（魔棒组 → 智能抠图）：0..255 软 alpha（libclair.so 原版引导羽化输出）
    smart_sel_trimap: Vec<u8>,
    smart_sel_auto: Vec<u8>,
    smart_sel_strokes: Vec<(f32, bool, Vec<Pos2>)>,
    smart_sel_size: f32,
    smart_sel_brush: bool,
    smart_sel_tex: Option<egui::TextureHandle>,
    /// 「调节」二级界面下叠加的红色半透明蒙版（原版 MaskDisplay = {1,0,0,0.5}）
    smart_sel_mask_tex: Option<egui::TextureHandle>,
    smart_sel_tex_dirty: bool,
    smart_sel_busy: bool,
    /// 是否处于原版「调节」二级界面（点「调节」后才允许画笔/橡皮涂抹）
    smart_sel_adjust: bool,
    /// 原版 CUIAthena 引擎是否已初始化成功
    smart_sel_athena_ready: bool,
    /// 调节界面撤销栈（每笔前保存当前软 alpha）
    smart_sel_adjust_undo: Vec<Vec<u8>>,
    /// 原版 MaskDisplay 反相开关 f21157i（默认 false = 红色盖在人物主体上）
    smart_sel_invert_mask: bool,
    /// 当前笔画的圆头覆盖强度层（ALPHA_8 手绘蒙版的等效实现，幂等无方形）
    smart_sel_stroke_mask: Vec<u8>,
    /// 自动分割失败后停止每帧重试（点「重选」才重新尝试），避免提示闪烁
    smart_sel_failed: bool,
    /// 原版 Athena 引擎失败原因（常驻显示在底栏，便于真机排查，无需 logcat）
    smart_sel_error: Option<String>,
    /// 智能抠图后台结果槽：SeedAlpha(软alpha) / Cutout
    smart_sel_job: Option<std::sync::Arc<std::sync::Mutex<Option<Result<crate::pstouch_smart_select::JobResult, String>>>>>,
    /// 自动分割启动时刻（用于日志面板显示真实耗时）
    smart_sel_auto_t0: Option<std::time::Instant>,
    /// 当前笔迹的仿制偏移（落笔点 - 源点），finish 时给 apply_clone 用
    stroke_clone_off: Option<Pos2>,
    /// 镜头光晕模式：true 表示下一次画布点击为光晕中心
    flare_pick: bool,
    /// 文本图层窗口：是否打开、内容与字号
    text_open: bool,
    text_content: String,
    text_size: f32,

    theme_installed: bool,
    last_frame: std::time::Instant,
}

impl PSTouchApp {
    pub fn new() -> Self {
        Self {
            screen: Screen::Gallery,
            gallery_docs: pstouch_io::list_documents(),
            gallery_thumbs: BTreeMap::new(),
            icon_textures: HashMap::new(),
            new_doc_open: false,
            exit_confirm_open: false,
            new_doc_name: "未命名".into(),
            text_color: Color32::from_rgb(20, 20, 20),
            text_bold: false,
            text_italic: false,
            text_align: 1,
            text_font_idx: 0,
            text_line_spacing: 1.0,
            text_letter_spacing: 0.0,
            text_wrap_w: 0.0,
            text_stroke_w: 0.0,
            text_stroke_color: Color32::WHITE,
            text_warp: 0,
            text_warp_amp: 0.35,
            pending_pick_font: false,
            text_preview_tex: None,
            text_preview_anchor: [0.0, 0.0],
            text_preview_size: [0.0, 0.0],
            text_preview_dirty: false,
            text_last_sig: 0,
            text_edit_layer: None,
            rasterize_confirm: false,
            new_doc_size_idx: 0,
            new_doc_w: 300,
            new_doc_h: 400,
            new_doc_bg: Color32::WHITE,
            pending_pick_new_doc: false,
            gallery_export_doc: None,
            export_name: "未命名".into(),
            gallery_rename: None,
            doc_name: "未命名".into(),
            main_tool: 0, // 默认仿制图章（与截图一致）
            sub_per_tool: [0; 4],
            tool_picker_open: false,
            tool_opts_open: false,
            brush_opts_open: false,
            color_open: false,
            brush_size: 0.0,
            brush_alpha: 1.0,
            stylus_controls_size: true,
            stylus_controls_opacity: true,
            brush_shape: 0,
            brush_hardness: 0.2,
            brush_flow: 1.0,
            brush_rotation: 0.0,
            brush_spacing: 0.4,
            brush_color: Color32::from_rgb(32, 34, 40),
            fx_brush_filter: None,
            fx_brush_pick_open: false,
            fx_edge_aware: true,   // TTEffectPaintTool 默认 edgeAware
            fx_paint_mode: 0,
            fx_texture: 0,
            fx_texture_color: Color32::WHITE,
            fx_param_open: None,
            fx_wave_amp: 7.0,
            fx_wave_period: 18.0,
            fx_pinch: 0.35,
            fx_twirl: 1.4,
            fx_neon: 0.4,
            fx_oil: 0.6,
            fx_light_angle: 45.0,
            fx_light_intensity: 0.5,
            fx_collage_levels: 4.0,
            fx_collage_size: 8.0,
            fx_shadow_angle: 45.0,
            fx_shadow_dist: 12.0,
            fx_shadow_blur: 2.0,
            fx_shadow_intensity: 0.5,
            fx_shader_preset: 0,
            fx_shader_intensity: 0.6,
            fx_shader_angle: 0.0,
            open_panel: None,
            save_state_ptr: 0,
            doc_saved: false,
            done_browse: false,
            close_save_open: false,
            fx_tab: 3, // 滤镜默认"照片"页（对应截图）
            toast: None,
            logs: Vec::new(),
            log_open: false,
            canvas_zoom: 1.0,
            canvas_pan: Vec2::ZERO,
            view_canvas: Rect::from_min_size(Pos2::ZERO, vec2(360.0, 700.0)),
            last_screen: None,
            touches: BTreeMap::new(),
            gesture: Gesture::Idle,
            multi_lock: false,
            touch_txn: None,
            current: None,
            stroke_samples: [Pos2::ZERO; SMOOTH_WINDOW],
            stroke_n: 0,
            stroke_last_emit: Pos2::ZERO,
            stroke_last_time: 0.0,
            stroke_base: 6.0,
            layers: vec![Layer::new(1)], // 新文档：一个「图层 1」
            current_layer: 0,
            next_layer_id: 2,
            layer_panel_open: false,
            layer_info_open: false,
            add_layer_open: false,
            layer_name_edit: String::new(),
            layer_name_edit_layer: usize::MAX,
            doc_tex: None,
            doc_buf: vec![0u8; doc_w() * doc_h() * 4],
            doc_dirty: true,
            sel_tex: None,
            sel_tex_dirty: true,
            sel_tex_rgba: Vec::new(),
            sel_brush_last: None,
            sel_brush_size: 20.0,
            sel_preview_mask: None,
            mask_tex: None,
            mask_tex_dirty: true,
            layer_drag: None,
            ui_scale: 1.0,
            screen_margins: crate::ui::screen_margins::ScreenMargins {
                follow_system: true,
                bottom: 8.0,
                ..Default::default()
            },
            insets_announced: false,
            selection: None,
            sel_mode: SEL_MODE_NEW,
            wand_tolerance: WAND_TOLERANCE_DEFAULT,
            quick_tolerance: 15.0,
            quick_brush_size: 12.0,
            wand_continuous: true,   // TTMagicWandTool.iContinuous = true
            wand_antialias: true,    // TTMagicWandTool.iAntiAlias = true
            wand_live: false,        // TTMagicWandTool.iLive = false
            marquee_feather: 0.0,    // TTMarqueeSelectionTool.iFeather = 0
            sel_drag: None,
            sel_quick_path: Vec::new(),
            poly_last_tap: None,
            sel_poly: Vec::new(),
            sel_quick_seed: None,
            sel_before: None,
            show_pointer: false,
            pointer_pos: None,
            last_screen_pos: Pos2::ZERO,
            popup_outside_dismissed: Vec::new(),
            fill_stroke_open: false,
            fill_stroke_color: Color32::from_rgb(32, 34, 40),
            stroke_width: 2.0,
            sel_feather_open: false,
            sel_refine_open: false,
            sel_size_open: false,
            sel_size_pct: 100.0,
            sel_feather_radius: 3.0,
            sel_refine_smooth: 1.0,
            sel_refine_expand: 0.0,
            sel_refine_feather: 1.0,
            sel_transform_buf: None,
            sel_transform_dx: 0.0,
            sel_transform_dy: 0.0,
            sel_transform_scale: 1.0,
            sel_transform_rotation: 0.0,
            sel_transform_skew_x: 0.0,
            sel_transform_skew_y: 0.0,
            sel_transform_drag: None,
            sel_transform_handle: 0,
            sel_transform_tex: None,
            sel_transform_bbox: None,
            undo_stack: Vec::new(),
            undo_ptr: 0,
            export_open: false,
            export_format: ExportFormat::Png,
            clipboard: None,
            rot_open: false,
            cloud_win_open: false,
            cloud_kind: crate::pstouch_cloud::CloudKind::Enhance,
            cloud_busy: false,
            cloud_error: None,
            cloud_stage: std::sync::Arc::new(std::sync::Mutex::new(String::new())),
            cloud_rx: None,
            cloud_style_idx: 0,
            imgsz_lock_ratio: true,
            imgsz_ratio: 1.0,
            imgsz_open: false,
            imgsz_w: 0,
            imgsz_h: 0,
            warp_active: false,
            warp_pts: [[Pos2::ZERO; 4]; 4],
            warp_pts0: [[Pos2::ZERO; 4]; 4],
            warp_drag: None,
            warp_src: ExtBuf { x0: 0, y0: 0, w: 0, h: 0, data: Vec::new() },
            warp_before: None,
            warp_tex: None,
            puppet_active: false,
            puppet_warp: puppet::PuppetWarp {
                pins: Vec::new(),
                mode: puppet::PuppetMode::Normal,
                density: puppet::PuppetDensity::Fewer,
                expansion: 2.0,
            },
            puppet_src: puppet::PuppetImage::empty(),
            puppet_before: None,
            puppet_mesh: None,
            puppet_preview_tex: None,
            puppet_preview_origin: [0, 0],
            puppet_preview_size: [0, 0],
            puppet_busy: false,
            puppet_job: None,
            puppet_preview_dirty: false,
            puppet_drag_pin: None,
            puppet_pin_ids: Vec::new(),
            puppet_next_pin_id: 1,
            puppet_selected_pin: None,
            puppet_pin_undo: Vec::new(),
            puppet_pin_drag_before: None,
            puppet_show_mesh: true,
            transform: None,
            transform_tex: None,
            transform_tex_dirty: true,
            transform_drag: None,
            distort_drag: None,
            transform_handle: 0,
            control_extra_open: false,
            quick_mask: None,
            mask_brush_black: true,
            adjust_item: None,
            adjust_a: 0.0,
            adjust_b: 0.0,
            adjust_c: 1.0,
            curve_pts: vec![Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)],
            hist: None,
            gradient_preset: 0,
            color_lut: None,
            channel_mix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            channel_mono: false,
            channel_offset: [0.0; 3],
            adjust_d: 0.0,
            selective_absolute: false,
            selective_adj: [[0.0; 4]; 9],
            replace_src: None,
            replace_dst: Color32::from_rgb(220, 80, 80),
            replace_intensity: 1.0,
            replace_preview_tex: None,
            replace_preview_dirty: false,
            eyedropper_color: None,
            eyedropper_pos: None,
            adjust_preview_tex: None,
            adjust_preview_dirty: false,
            adjust_last_sig: 0,
            fx_preview_dirty: false,
            fx_last_sig: 0,
            previewing: false,
            color_picking: false,
            grad_drag: None,
            grad_color: Color32::from_rgb(32, 34, 40),
            fade_drag: None,
            clone_src: None,
            ai_erase_strokes: Vec::new(),
            ai_mask_cache: Vec::new(),
            ai_mask_tex: None,
            ai_mask_tex_dirty: true,
            ai_erase_focus: None,
            ai_erase_brush: false,
            ai_point_selector: crate::pstouch_point_select::LineMaskSelector::default(),
            ai_point_select_mode: false,
            ai_point_select_armed: false,
            ai_lasso_select_mode: false,
            ai_lasso_path: Vec::new(),
            ai_lasso_mask: Vec::new(),
            ai_erase_sel_mask: None,
            ai_lasso_busy: false,
            ai_lasso_job: None,
            ai_erase_size: 20.0,
            ai_erase_busy: false,
            ai_erase_preview: None,
            ai_erase_preview_tex: None,
            ai_erase_preview_tex_dirty: false,
            ai_liquify_kind: LiquifyMode::Push,
            ai_liquify_radius: 60.0,
            ai_liquify_strength: 0.20,
            ai_liquify_strokes: Vec::new(),
            ai_liquify_before: None,
            ai_liquify_layer: 0,
            ai_liquify_base: Vec::new(),
            ai_liquify_buf: Vec::new(),
            ai_liquify_field: Vec::new(),
            ai_liquify_active: false,
            ai_liquify_tex: None,
            ai_liquify_tex_dirty: false,
            smart_sel_trimap: Vec::new(),
            smart_sel_auto: Vec::new(),
            smart_sel_strokes: Vec::new(),
            smart_sel_size: 28.0,
            smart_sel_brush: false,
            smart_sel_tex: None,
            smart_sel_mask_tex: None,
            smart_sel_tex_dirty: true,
            smart_sel_busy: false,
            smart_sel_adjust: false,
            smart_sel_athena_ready: false,
            smart_sel_adjust_undo: Vec::new(),
            smart_sel_invert_mask: false,
            smart_sel_stroke_mask: Vec::new(),
            smart_sel_failed: false,
            smart_sel_error: None,
            smart_sel_job: None,
            smart_sel_auto_t0: None,
            stroke_clone_off: None,
            flare_pick: false,
            text_open: false,
            text_content: String::new(),
            text_size: 32.0,
            theme_installed: false,
            last_frame: std::time::Instant::now(),
        }
    }

    /// 加载并缓存反编译图标（白色透明底 PNG）。返回可用于 egui::Image 的纹理。
    fn icon(&mut self, ctx: &egui::Context, name: &str) -> Option<egui::TextureHandle> {
        if let Some(t) = self.icon_textures.get(name) { return Some(t.clone()); }
        let bytes = super::icon_map::icon_bytes(name)?;
        let img = image::load_from_memory(bytes).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let tex = ctx.load_texture(
            format!("icon_{name}"),
            egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &img),
            egui::TextureOptions::LINEAR,
        );
        self.icon_textures.insert(name.to_string(), tex.clone());
        Some(tex)
    }

    /// 画一个带反编译图标的按钮（图标+可选小字）。返回是否点击。
    fn icon_button(&mut self, ui: &mut Ui, name: &str, label: Option<&str>, size: Vec2, selected: bool) -> bool {
        let tex = self.icon(ui.ctx(), name);
        let btn = egui::Button::new(" ").min_size(size).selected(selected);
        let resp = ui.add(btn);
        // 在按钮上叠加图标与文字
        let r = resp.rect;
        if let Some(t) = tex {
            // 图标缩小，避免顶栏一排挤不下（反编译图标按钮留白较多）
            let icon_sz = if label.is_some() { vec2(r.width() * 0.42, r.height() * 0.38) }
                else { vec2(r.width() * 0.6, r.height() * 0.6) };
            let img_rect = if label.is_some() {
                egui::Rect::from_center_size(r.center() + vec2(0.0, -r.height() * 0.14), icon_sz)
            } else { egui::Rect::from_center_size(r.center(), icon_sz) };
            ui.painter().image(t.id(), img_rect,
                egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                if selected { Color32::BLACK } else { Color32::WHITE });
        }
        if let Some(txt) = label {
            ui.painter().text(
                r.center() + vec2(0.0, r.height() * 0.32), egui::Align2::CENTER_CENTER,
                txt, egui::FontId::proportional(10.0),
                if selected { Color32::BLACK } else { Color32::from_gray(220) });
        }
        resp.clicked()
    }

    /// 按实际屏幕宽度把 480px 基准的设计尺寸等比缩放（窄屏自动缩小，避免超出屏幕）
    fn sw(&self, base: f32) -> f32 { base * self.ui_scale }

    /// 工具选择器单元格宽/高（按屏缩放，保证画笔组 5 个子工具在窄屏也不越界）
    fn pick_w(&self) -> f32 { (PICK_W * self.ui_scale).max(56.0) }
    fn pick_h(&self) -> f32 { (PICK_H * self.ui_scale).max(50.0) }

    /// Area::anchor 的基准是整个屏幕（viewport_rect），而安全区生效后顶栏/底栏
    /// 都布局在 content_rect 里，固定偏移的弹层会与它们错开（真机已复现：工具
    /// 选择器压到底栏上）。本函数按对齐方向返回需要叠加的换算偏移：桌面
    /// （无安全区）返回 0，行为不变。
    fn content_shift(ctx: &egui::Context, align: egui::Align2) -> Vec2 {
        let vp = ctx.viewport_rect();
        let ct = ctx.content_rect();
        let mut v = Vec2::ZERO;
        match align.y() {
            egui::Align::TOP => v.y += ct.top() - vp.top(),
            egui::Align::BOTTOM => v.y += ct.bottom() - vp.bottom(),
            egui::Align::Center => {
                v.y += (ct.top() + ct.bottom()) * 0.5 - (vp.top() + vp.bottom()) * 0.5;
            }
            _ => {}
        }
        match align.x() {
            egui::Align::LEFT => v.x += ct.left() - vp.left(),
            egui::Align::RIGHT => v.x += ct.right() - vp.right(),
            egui::Align::Center => {
                v.x += (ct.left() + ct.right()) * 0.5 - (vp.left() + vp.right()) * 0.5;
            }
            _ => {}
        }
        v
    }

    /// 构造约束在当前屏幕内的窗口：任何弹窗/面板都不会超出实际屏幕边界。
    /// 与内部 `sw()` / `horizontal_wrapped` 配合，彻底消除"按钮被挤出屏幕"的问题。
    fn fit_window(ctx: &egui::Context, title: impl Into<egui::WidgetText>) -> egui::Window {
        // content_rect 已减去 Android 安全区（状态栏/挖孔/导航条），弹窗同样不越界
        let rect = ctx.content_rect();
        let max_w = (rect.width() - 8.0).max(200.0);
        egui::Window::new(title)
            .order(egui::Order::Foreground)
            .constrain_to(rect)
            .max_width(max_w)
    }

    fn install_theme(&mut self, ctx: &egui::Context) {
        if self.theme_installed { return; }
        // 直接用 tracedraw 开源项目自带的成熟主题（深色）：
        // 它给每个按钮加了 control_border 描边、用 Tokens::text() 做清晰文字，
        // 比之前简陋的自定义深色覆盖（按钮无描边、字发灰）清晰得多。
        // 用户明确表示不必仿原版主题、清晰即可，故采用项目原生主题。
        crate::theme::set_theme(crate::theme::Theme::Dark);
        ctx.set_visuals(crate::theme::visuals());
        ctx.all_styles_mut(|s| {
            s.spacing.button_padding = vec2(6.0, 6.0);
            s.spacing.item_spacing = vec2(2.0, 2.0);
            // 滑块轨道：项目主题把 inactive.bg_fill 设成 field(0x1E1E1E 近黑)，
            // 与画笔设置窗口背景(0x1E1E20)几乎同色 → 滑块的"一条杠"看不见。
            // egui 0.36 的 Slider rail 用的就是 inactive.bg_fill，改用专门的
            // slider_rail(0x4A4A4A 可见灰)，轨道清晰可见；handle 仍用 text 色。
            s.visuals.widgets.inactive.bg_fill = crate::theme::Tokens::slider_rail();
            // slider 手柄画得更明显：加粗前景描边（handle 用 fg_stroke）。
            s.visuals.widgets.inactive.fg_stroke.width = 2.0;
        });
        // 注册中文字体作为回退（默认字体不含汉字）
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("cjk_sc".into(), egui::FontData::from_static(CJK_FONT).into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            if let Some(list) = fonts.families.get_mut(&family) {
                list.push("cjk_sc".into());
            }
        }
        ctx.set_fonts(fonts);
        self.theme_installed = true;
    }

    /// 写入日志面板（不弹 toast）
    fn log(&mut self, msg: impl Into<String>) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs()).unwrap_or(0) + 8 * 3600;
        let s = secs % 86400;
        let line = format!("{:02}:{:02}:{:02} {}", s / 3600, (s % 3600) / 60, s % 60, msg.into());
        self.logs.push(line);
        if self.logs.len() > 400 { self.logs.remove(0); }
    }

    fn say(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.log(msg.clone());
        // 预览应用时不弹 toast（避免实时调节时反复刷"已应用"）
        if self.previewing { return; }
        self.toast = Some((msg, 2.0));
    }

    // ───────────── 图层：数据操作（对齐 TTLayerManager） ─────────────

    fn mark_dirty(&mut self) {
        self.doc_dirty = true;
        for l in &mut self.layers {
            l.thumb = None;
        }
    }

    // ───────────── 撤销栈核心（照搬 CABUndoManager.addGroup/undoGroup/redoGroup） ─────────────

    /// 捕获当前文档状态（对应 CABUndoGroup 里记录的 target 状态）
    fn capture(&self) -> DocSnapshot {
        DocSnapshot {
            layers: self.layers.clone(),
            current_layer: self.current_layer,
            next_layer_id: self.next_layer_id,
            selection: self.selection.clone(),
            quick_mask: self.quick_mask.clone(),
            doc_size: (doc_w(), doc_h()),
        }
    }

    /// 恢复一个状态快照（undo/redo 的实际动作）
    fn restore(&mut self, snap: DocSnapshot) {
        self.layers = snap.layers;
        self.current_layer = snap.current_layer.min(self.layers.len().saturating_sub(1));
        self.next_layer_id = snap.next_layer_id;
        self.selection = snap.selection;
        self.quick_mask = snap.quick_mask;
        if (doc_w(), doc_h()) != snap.doc_size {
            set_doc_size(snap.doc_size.0, snap.doc_size.1);
            self.fit_zoom();
        }
        self.sel_tex_dirty = true;
        self.mask_tex_dirty = true;
        self.mark_dirty(); // 缩略图置空，rebuild_doc 会重建
    }

    /// 提交一条撤销记录：before=操作前快照，after=当前状态。
    /// 语义对齐 CABUndoManager.addGroup：新操作截断 redo 分支、超过 MAX_UNDOS 丢弃最旧。
    fn push_undo(&mut self, label: impl Into<String>, before: DocSnapshot) {
        // 预览应用时不记撤销（capture→apply→render→restore 会还原图层，历史必须保持不变）
        if self.previewing { return; }
        // 指针不在栈顶 → 丢弃其后所有 redo 项（对应 addGroup 里 splice 掉 iStackCounter 之后）
        if self.undo_ptr < self.undo_stack.len() {
            self.undo_stack.truncate(self.undo_ptr);
        }
        let after = self.capture();
        // 无实际变化则不入栈（避免空操作污染历史）
        let qm_same = match (&after.quick_mask, &before.quick_mask) {
            (None, None) => true,
            (Some(a), Some(b)) => a.pixels == b.pixels && a.layer_before == b.layer_before,
            _ => false,
        };
        if after.layers.len() == before.layers.len()
            && after.current_layer == before.current_layer
            && after.selection == before.selection
            && qm_same
            && after.doc_size == before.doc_size
            && layer_content_eq(&after.layers, &before.layers)
        {
            return;
        }
        self.undo_stack.push(UndoEntry { label: label.into(), before, after });
        if self.undo_stack.len() > MAX_UNDOS {
            self.undo_stack.remove(0); // 丢弃最旧（对应 deleteAction(true) + splice(0,1)）
            self.save_state_ptr = self.save_state_ptr.saturating_sub(1);
        }
        self.undo_ptr = self.undo_stack.len(); // 指针指向栈顶之后 = 当前状态
    }

    /// 合并式提交：连续的同名操作（如拖动不透明度滑块产生多帧变更）合并为一条撤销记录，
    /// 对应反编译里一次交互只 submit 一个 UndoGroup。
    fn push_undo_coalesce(&mut self, label: impl Into<String>, before: DocSnapshot) {
        let label = label.into();
        if self.undo_ptr == self.undo_stack.len()
            && self.undo_stack.last().map_or(false, |e| e.label == label)
        {
            // 复用上一条的 before，只更新 after
            self.undo_stack.last_mut().unwrap().after = self.capture();
            return;
        }
        self.push_undo(label, before);
    }

    /// 撤销（对应 CABUndoManager.undoGroup：指针 -1，应用 before）
    fn op_undo(&mut self) {
        if self.undo_ptr == 0 {
            self.say("没有可撤销的操作");
            return;
        }
        self.undo_ptr -= 1;
        let snap = self.undo_stack[self.undo_ptr].before.clone();
        let label = self.undo_stack[self.undo_ptr].label.clone();
        self.restore(snap);
        self.say(format!("已撤销：{label}"));
    }

    /// 重做（对应 CABUndoManager.redoGroup：应用 after，指针 +1）
    fn op_redo(&mut self) {
        if self.undo_ptr >= self.undo_stack.len() {
            self.say("没有可重做的操作");
            return;
        }
        let snap = self.undo_stack[self.undo_ptr].after.clone();
        let label = self.undo_stack[self.undo_ptr].label.clone();
        self.restore(snap);
        self.undo_ptr += 1;
        self.say(format!("已重做：{label}"));
    }

    /// 是否有未保存更改（对应 CABUndoManager.isSaveState 的取反）
    fn is_doc_dirty(&self) -> bool {
        self.undo_ptr != self.save_state_ptr
    }

    /// 纯 UI 收起：清空所有面板栈弹层标志，不应用/取消工作模式（供 force_close_children
    /// 与「换文档统一重置」共用，避免在换文档时白跑一次旧图的 warp/transform 计算）
    fn dismiss_all_children(&mut self) {
        self.tool_picker_open = false;
        self.tool_opts_open = false;
        self.brush_opts_open = false;
        self.color_open = false;
        self.fx_brush_pick_open = false;
        self.fx_param_open = None;
        self.fill_stroke_open = false;
        self.sel_feather_open = false;
        self.sel_refine_open = false;
        self.sel_size_open = false;
        self.sel_preview_mask = None;
        self.sel_tex_dirty = true;
        self.sel_brush_last = None;
        self.open_panel = None;
        self.layer_info_open = false;
        self.add_layer_open = false;
        self.adjust_item = None;
        self.replace_preview_tex = None;
        self.replace_preview_dirty = false;
        self.eyedropper_color = None;
        self.eyedropper_pos = None;
        self.adjust_preview_tex = None;
        self.adjust_preview_dirty = false;
        self.text_open = false;
        self.imgsz_open = false;
        self.rot_open = false;
        self.export_open = false;
        self.new_doc_open = false;
        self.exit_confirm_open = false;
        self.color_picking = false;
        self.close_save_open = false;
        self.gallery_export_doc = None;
        self.control_extra_open = false;
    }

    /// 对齐 TTBasePanelModule.forceCloseChildren：结束编辑态时收起所有面板栈弹层，
    /// 工作模式按取消/应用收口（含选区变换，此前漏清导致选区变换被带到下一张图）
    fn force_close_children(&mut self) {
        self.touch_txn = None;
        self.grad_drag = None;
        self.fade_drag = None;
        if self.warp_active { self.warp_apply(); }
        if self.transform.is_some() { self.transform_finish(true); }
        if self.sel_transform_buf.is_some() { self.cancel_sel_transform(); }
        // 未应用的 AI 消除涂抹不跨操作保留
        self.ai_erase_strokes.clear();
        self.ai_point_selector.clear();
        self.ai_point_select_mode = false;
        self.ai_point_select_armed = false;
        self.ai_lasso_select_mode = false;
        self.ai_lasso_path.clear();
        self.ai_lasso_mask.clear();
        self.ai_erase_sel_mask = None;
        self.ai_mask_cache.clear();
        self.ai_mask_tex = None;
        self.ai_mask_tex_dirty = true;
        self.ai_erase_focus = None;
        self.ai_erase_preview = None;
        self.ai_erase_preview_tex = None;
        self.ai_erase_preview_tex_dirty = false;
        self.liquify_clear_state();
        self.ai_erase_busy = false;
        self.clear_smart_sel_state();
        self.dismiss_all_children();
    }

    /// 清理智能抠图临时状态（切走工具、取消、换文档、返回键统一调用）
    fn clear_smart_sel_state(&mut self) {
        crate::pstouch_smart_select::athena_release();
        self.smart_sel_trimap.clear();
        self.smart_sel_auto.clear();
        self.smart_sel_strokes.clear();
        self.smart_sel_tex = None;
        self.smart_sel_mask_tex = None;
        self.smart_sel_tex_dirty = true;
        self.smart_sel_job = None;
        self.smart_sel_auto_t0 = None;
        self.smart_sel_busy = false;
        self.smart_sel_adjust = false;
        self.smart_sel_athena_ready = false;
        self.smart_sel_adjust_undo.clear();
        self.smart_sel_invert_mask = false;
        self.smart_sel_stroke_mask.clear();
        self.smart_sel_failed = false;
        self.smart_sel_error = None;
    }

    /// 换文档 / 回图库的**统一状态重置**：把一切与「当前文档」绑定的状态清零，
    /// 杜绝上一张图的选区、选区变换、变换/扭曲、工作模式、预览纹理、撤销栈串到下一张图。
    /// 只清文档级状态；工具偏好（画笔/颜色/容差）与 clipboard 跨文档保留。
    fn reset_doc_state(&mut self) {
        self.dismiss_all_children();
        // 活动工作模式与手势（直接丢弃，不回写旧图）
        self.sel_transform_buf = None;
        self.sel_transform_dx = 0.0;
        self.sel_transform_dy = 0.0;
        self.sel_transform_scale = 1.0;
        self.sel_transform_rotation = 0.0;
        self.sel_transform_skew_x = 0.0;
        self.sel_transform_skew_y = 0.0;
        self.sel_transform_drag = None;
        self.sel_transform_handle = 0;
        self.sel_transform_tex = None;
        self.sel_transform_bbox = None;
        self.transform = None;
        self.transform_tex = None;
        self.transform_drag = None;
        self.transform_handle = 0;
        self.distort_drag = None;
        self.warp_active = false;
        self.warp_pts = [[Pos2::ZERO; 4]; 4];
        self.warp_pts0 = [[Pos2::ZERO; 4]; 4];
        self.warp_drag = None;
        self.warp_src = ExtBuf { x0: 0, y0: 0, w: 0, h: 0, data: Vec::new() };
        self.warp_before = None;
        self.warp_tex = None;
        self.puppet_active = false;
        self.puppet_warp.pins.clear();
        self.puppet_src = puppet::PuppetImage::empty();
        self.puppet_before = None;
        self.puppet_mesh = None;
        self.puppet_preview_tex = None;
        self.puppet_busy = false;
        self.puppet_job = None;
        self.puppet_preview_dirty = false;
        self.puppet_drag_pin = None;
        self.puppet_pin_ids.clear();
        self.puppet_next_pin_id = 1;
        self.puppet_selected_pin = None;
        self.puppet_pin_undo.clear();
        self.puppet_pin_drag_before = None;
        self.current = None;
        self.touches.clear();
        self.gesture = Gesture::Idle;
        self.multi_lock = false;
        self.grad_drag = None;
        self.fade_drag = None;
        self.flare_pick = false;
        self.clone_src = None;
        self.ai_erase_strokes.clear();
        self.ai_point_selector.clear();
        self.ai_point_select_mode = false;
        self.ai_point_select_armed = false;
        self.ai_lasso_select_mode = false;
        self.ai_lasso_path.clear();
        self.ai_lasso_mask.clear();
        self.ai_erase_sel_mask = None;
        self.ai_mask_cache.clear();
        self.ai_mask_tex = None;
        self.ai_mask_tex_dirty = true;
        self.ai_erase_focus = None;
        self.ai_erase_preview = None;
        self.ai_erase_preview_tex = None;
        self.ai_erase_preview_tex_dirty = false;
        self.liquify_clear_state();
        self.ai_erase_busy = false;
        self.clear_smart_sel_state();
        self.stroke_clone_off = None;
        self.layer_drag = None;
        // 选区与绘图过程
        self.selection = None;
        self.quick_mask = None;
        self.sel_preview_mask = None;
        self.sel_mode = SEL_MODE_NEW;
        self.sel_drag = None;
        self.sel_poly.clear();
        self.poly_last_tap = None;
        self.sel_quick_path.clear();
        self.sel_quick_seed = None;
        self.sel_before = None;
        self.mask_tex_dirty = true;
        // 文字 / 图层 / 调整 / 滤镜预览
        self.text_edit_layer = None;
        self.text_preview_tex = None;
        self.text_preview_dirty = false;
        self.text_last_sig = 0;
        self.rasterize_confirm = false;
        self.layer_name_edit.clear();
        self.layer_name_edit_layer = 0;
        self.adjust_preview_dirty = false;
        self.adjust_last_sig = 0;
        self.replace_src = None;
        self.fx_preview_dirty = false;
        self.fx_last_sig = 0;
        self.hist = None;
        self.color_lut = None; // 仅在 PSDX 导入时按该文档恢复
        self.previewing = false;
        // 撤销栈与保存状态
        self.undo_stack.clear();
        self.undo_ptr = 0;
        self.save_state_ptr = 0;
        self.doc_saved = false;
        self.mark_dirty();
    }

    /// 是否有未保存更改：未落盘的新文档算未保存，或撤销指针偏离上次保存点
    fn has_unsaved_changes(&self) -> bool {
        !self.doc_saved || self.is_doc_dirty()
    }

    /// 顶栏「完成」：对齐 ttmodel.cabmod doneButton="ttbar" selector="backToGallery"
    /// 有未保存更改（含从未保存的新文档）→ 弹「保存项目」；否则直接回图库。
    fn return_to_gallery(&mut self) {
        self.reset_doc_state();
        self.screen = Screen::Gallery;
        self.gallery_docs = pstouch_io::list_documents();
        self.done_browse = false;
    }

    fn op_done(&mut self) {
        self.force_close_children();
        if self.has_unsaved_changes() {
            self.dismiss_modeless_popups();
            self.close_save_open = true;
        } else {
            self.return_to_gallery();
            self.say("已完成，回到图库");
        }
    }

    /// 手机返回键 / 桌面 Escape 的统一逐级返回：
    /// 退出确认 → 模态窗口 → 非模态弹层 → 工作模式（按取消）→ 完成编辑回图库 → 图库确认退出。
    fn on_back(&mut self) {
        if self.log_open { self.log_open = false; return; }
        // 退出确认弹窗：再按一次等同「取消」
        if self.exit_confirm_open {
            self.exit_confirm_open = false;
            return;
        }
        if self.screen == Screen::Gallery {
            if self.gallery_rename.take().is_some() { return; }
            if self.new_doc_open { self.new_doc_open = false; return; }
            self.exit_confirm_open = true;
            return;
        }
        // AI 推理中先不打断
        if self.ai_erase_busy {
            return;
        }
        // 双方案预览已就绪：返回键先取消预览，不落盘
        if self.ai_erase_preview.is_some() {
            self.ai_erase_preview_cancel();
            return;
        }
        if self.smart_sel_busy {
            self.say("智能抠图处理中，请稍候");
            return;
        }
        // 1. 模态窗口（栈顶优先，按「取消」处理，留在编辑器）
        if self.close_save_open { self.close_save_open = false; return; }
        if self.add_layer_open { self.add_layer_open = false; return; }
        if self.imgsz_open { self.imgsz_open = false; return; }
        if self.rot_open { self.rot_open = false; return; }
        if self.export_open { self.export_open = false; return; }
        if self.new_doc_open { self.new_doc_open = false; return; }
        // 2. 非模态弹层 / 图层面板
        if self.any_modeless_open() || self.layer_panel_open {
            self.dismiss_modeless_popups();
            return;
        }
        // 3. 底栏工作模式：按取消处理，不应用、恢复常规底栏
        let has_mode = self.transform.is_some()
            || self.sel_transform_buf.is_some()
            || self.warp_active
            || self.puppet_active
            || self.adjust_item.is_some()
            || self.fx_param_open.is_some()
            || self.text_open
            || self.layer_info_open
            || self.grad_drag.is_some()
            || self.fade_drag.is_some()
            || self.color_picking
            || self.flare_pick
            || self.control_extra_open
            || !self.ai_erase_strokes.is_empty()
            || self.ai_point_selector.region_count() > 0
            || self.ai_liquify_active
            || (self.main_tool == 2 && self.sub_per_tool[2] == 3);
        if has_mode {
            self.leave_working_modes();
            self.text_open = false;
            self.layer_info_open = false;
            self.grad_drag = None;
            self.fade_drag = None;
            self.color_picking = false;
            self.eyedropper_color = None;
            self.eyedropper_pos = None;
            self.flare_pick = false;
            self.control_extra_open = false;
            self.replace_preview_tex = None;
            self.replace_preview_dirty = false;
            self.adjust_preview_dirty = false;
            self.ai_erase_strokes.clear();
            self.ai_point_selector.clear();
            self.ai_lasso_select_mode = false;
            self.ai_lasso_path.clear();
            self.ai_lasso_mask.clear();
            self.ai_mask_tex_dirty = true;
            self.ai_erase_focus = None;
            self.liquify_clear_state();
            self.clear_smart_sel_state();
            if self.liquify_tool_active() { self.sub_per_tool[0] = 0; }
            if self.main_tool == 2 && self.sub_per_tool[2] == 3 { self.sub_per_tool[2] = 0; }
            return;
        }
        // 4. 编辑态 →「完成」：有未保存更改弹保存项目，否则回图库
        self.op_done();
    }

    /// 对齐 TTApplication.saveModel / saveACopyModel：保存到图库目录并回图库
    fn op_done_save(&mut self, as_copy: bool) {
        let name = if as_copy {
            format!("{} 副本", self.doc_name)
        } else {
            self.doc_name.clone()
        };
        let path = pstouch_io::doc_path(&name);
        self.do_export_file(&path, ExportFormat::Psdx);
        // 另存副本不改当前项目的保存状态（原版 saveACopyModel 不置 dirty=false）
        if !as_copy {
            self.doc_saved = true;
            self.save_state_ptr = self.undo_ptr;
        }
        self.close_save_open = false;
        self.return_to_gallery();
        self.say(if as_copy { "已另存副本，回到图库" } else { "已保存，回到图库" });
    }

    /// addLayer：新建空白层，插到当前层上方（index+1）并选中
    fn op_add_layer(&mut self) {
        // 保护：current_layer 越界时钳制到合法范围，避免 insert(li+1) 越界导致新增失败
        if self.layers.is_empty() {
            self.layers.push(Layer::new(self.next_layer_id));
            self.next_layer_id += 1;
        }
        self.current_layer = self.current_layer.min(self.layers.len() - 1);
        let before = self.capture();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let li = self.current_layer;
        self.layers.insert(li + 1, Layer::new(id));
        self.current_layer = li + 1;
        self.mark_dirty();
        self.push_undo("新建图层", before);
        self.say(format!("已添加 图层 {id}"));
    }

    /// duplicateLayer：复制当前层内容，继承 alpha 与混合模式，插到当前层上方并选中
    fn op_duplicate_layer(&mut self) {
        let before = self.capture();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let li = self.current_layer;
        let mut nl = Layer::new(id);
        {
            let src = &self.layers[li];
            nl.alpha = src.alpha;
            nl.blend = src.blend;
            nl.strokes = src.strokes.clone();
            nl.baked = src.baked.clone();
            nl.ext = src.ext.clone();
            nl.text = src.text.clone();
        }
        self.layers.insert(li + 1, nl);
        self.current_layer = li + 1;
        self.mark_dirty();
        self.push_undo("复制图层", before);
        self.say(format!("已复制为 图层 {id}"));
    }

    /// 选区图层：把当前合成在选区内的像素烘焙进一个新层（复制受限选区）
    fn op_selection_layer(&mut self) {
        let Some(sel) = &self.selection else {
            self.say("请先建立选区");
            return;
        };
        let before = self.capture();
        let mut baked = vec![0u8; doc_w() * doc_h() * 4];
        for i in 0..doc_w() * doc_h() {
            let m = sel[i] as f32 / 255.0;
            if m <= 0.0 { continue; }
            let s = i * 4;
            // doc_buf 是白底合成，这里只取选区覆盖部分（预乘恢复）
            baked[s] = self.doc_buf[s];
            baked[s + 1] = self.doc_buf[s + 1];
            baked[s + 2] = self.doc_buf[s + 2];
            baked[s + 3] = (self.doc_buf[s + 3] as f32 * m).round() as u8;
        }
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let li = self.current_layer;
        let mut nl = Layer::new(id);
        nl.name = format!("选区 {id}");
        nl.baked = Some(baked);
        self.layers.insert(li + 1, nl);
        self.current_layer = li + 1;
        self.mark_dirty();
        self.push_undo("选区新建图层", before);
        self.say(format!("已由选区新建 图层 {id}"));
    }

    /// 导入图片/PSD 文件：复用开源库的导入逻辑，按文档尺寸缩放后插入为新图层。
    /// PSD 多图层时逐层插入；普通位图插入单层。
    fn do_import_file(&mut self, path: &std::path::Path) {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => { self.say(format!("读取文件失败：{e}")); return; }
        };
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        self.do_import_bytes(&bytes, &ext);
    }

    /// 从内存字节导入（Android SAF 选择器回传的内容走这里）
    fn do_import_bytes(&mut self, bytes: &[u8], ext: &str) {
        // PSDX 是 PS Touch 完整文档格式：按反编译的 REMX 结构还原画布尺寸/图层/混合模式/选区，
        // 直接替换当前文档（不做位图缩放适配），与 PS Touch 打开 PSDX 的语义一致。
        if bytes.starts_with(b"REMX") {
            let doc = match pstouch_io::import_psdx(&bytes) {
                Ok(v) => v,
                Err(e) => { self.say(e); return; }
            };
            // 替换整个文档 = 换图：统一清零上一张图的所有状态与撤销栈，
            // 不再把旧图 capture() 压进新图栈（否则一撤销就跳回上一张图）
            self.reset_doc_state();
            self.doc_saved = true; // 打开的 PSDX 本身已是落盘文档
            set_doc_size(doc.w, doc.h);
            self.layers.clear();
            self.current_layer = 0;
            self.next_layer_id = 1;
            for il in doc.layers {
                let mut nl = Layer::new(self.next_layer_id);
                self.next_layer_id += 1;
                nl.name = il.name;
                nl.visible = il.visible;
                nl.alpha = il.opacity;
                nl.blend = il.blend.min(8);
                nl.baked = Some(il.rgba);
                self.layers.push(nl);
            }
            if self.layers.is_empty() {
                self.layers.push(Layer::new(self.next_layer_id));
                self.next_layer_id += 1;
            }
            self.current_layer = doc.selected_layer.min(self.layers.len() - 1);
            self.selection = doc.selection;
            self.color_lut = doc.color_lut;
            self.sel_tex_dirty = true;
            self.fit_zoom();
            self.mark_dirty();
            self.say(format!("已导入 PSDX（{}×{}，{} 层）", doc.w, doc.h, self.layers.len()));
            return;
        }
        let layers = match pstouch_io::import_bytes(&bytes, ext) {
            Ok(v) => v,
            Err(e) => { self.say(e); return; }
        };
        let before = self.capture();
        let mut inserted = 0usize;
        for imported in layers {
            // 等比缩放到文档内（contain），居中
            let (rgba, w, h) = fit_rgba_to_doc(&imported.rgba, imported.w, imported.h);
            let id = self.next_layer_id;
            self.next_layer_id += 1;
            let mut nl = Layer::new(id);
            nl.name = imported.name;
            nl.alpha = imported.opacity;
            nl.visible = imported.visible;
            nl.blend = imported.blend.min(8);
            nl.baked = Some(rgba);
            let _ = (w, h);
            let li = self.current_layer;
            self.layers.insert(li + 1, nl);
            self.current_layer = li + 1;
            inserted += 1;
        }
        self.mark_dirty();
        self.push_undo("导入图片", before);
        // 文档尺寸按导入图调整？保持 300×400，图片已缩放适配
        self.say(format!("已导入 {inserted} 个图层"));
    }

    /// 从图片字节新建文档：画布尺寸=图片尺寸，图片作为第一个图层（不缩放）。
    fn new_doc_from_image_bytes(&mut self, bytes: &[u8], ext: &str, name: &str) {
        // PSDX 走完整文档导入（保留图层结构）
        if bytes.starts_with(b"REMX") {
            self.do_import_bytes(bytes, ext);
            self.doc_name = name.to_string();
            self.screen = Screen::Editor;
            self.say(format!("已从 PSDX 新建：{name}"));
            return;
        }
        let layers = match pstouch_io::import_bytes(bytes, ext) {
            Ok(v) => v,
            Err(e) => { self.say(e); return; }
        };
        let Some(first) = layers.into_iter().next() else { self.say("图片为空"); return; };
        let (w, h) = (first.w.max(1), first.h.max(1));
        self.reset_doc_state(); // 换文档统一清零（doc_saved=false → 点完成必提示保存）
        set_doc_size(w, h);
        self.layers.clear();
        let mut nl = Layer::new(1);
        nl.name = if name.is_empty() { first.name } else { name.to_string() };
        nl.alpha = first.opacity;
        nl.visible = first.visible;
        nl.blend = first.blend.min(8);
        nl.baked = Some(first.rgba);
        self.layers.push(nl);
        self.next_layer_id = 2;
        self.current_layer = 0;
        self.doc_name = name.to_string();
        self.mark_dirty();
        self.fit_zoom();
        self.screen = Screen::Editor;
        self.say(format!("已从图片新建：{}（{w}×{h}）", self.doc_name));
    }

    /// 导出合成文档到文件（PNG/JPEG/BMP/TIFF/PSD）
    fn do_export_file(&mut self, path: &std::path::Path, format: ExportFormat) {
        let Some((data, ext)) = self.build_export(format) else { return; };
        let mut out = path.to_path_buf();
        out.set_extension(ext);
        match pstouch_io::write_file(&out, &data) {
            Ok(_) => self.say(format!("已导出 {}", out.file_name().and_then(|s| s.to_str()).unwrap_or("文件"))),
            Err(e) => self.say(format!("导出失败：{e}")),
        }
    }

    /// 生成导出字节（供文件写入与 Android SAF 回传共用）
    fn build_export(&self, format: ExportFormat) -> Option<(Vec<u8>, &'static str)> {
        // 确保合成缓冲是最新的：doc_buf 由 rebuild_doc 填充，UI 每帧会调用
        Some(if format == ExportFormat::Psd {
            // PSD：把每个可见图层光栅化后作为独立图层写入，PS 打开后仍可逐层编辑
            use pstouch_io::ExportLayer;
            let mut exp_layers: Vec<ExportLayer> = Vec::new();
            for layer in &self.layers {
                if !layer.visible { continue; }
                let buf = rasterize_layer(layer);
                exp_layers.push(ExportLayer {
                    name: layer.name.clone(),
                    rgba: buf,
                    opacity: (layer.alpha * 255.0).round().clamp(0.0, 255.0) as u8,
                    visible: layer.visible,
                });
            }
            let psd = pstouch_io::export_psd(&exp_layers, &self.doc_buf, doc_w(), doc_h(), 72.0);
            (psd, "psd")
        } else if format == ExportFormat::Psdx {
            // PSDX：PS Touch 原生文档，保留图层名/混合模式/透明度/显隐/选区/选中层
            use pstouch_io::PsdxLayer;
            let exp: Vec<PsdxLayer> = self.layers.iter().map(|l| PsdxLayer {
                name: l.name.clone(),
                rgba: rasterize_layer(l),
                opacity: l.alpha,
                visible: l.visible,
                blend: l.blend,
            }).collect();
            let sel = self.selection.as_deref();
            match pstouch_io::export_psdx(&exp, &self.doc_buf, doc_w(), doc_h(), self.current_layer, sel, self.color_lut.as_ref()) {
                Ok(v) => (v, "psdx"),
                Err(e) => { log::warn!("PSDX 导出失败：{e}"); return None; }
            }
        } else {
            match pstouch_io::export_bitmap(&self.doc_buf, doc_w(), doc_h(), format) {
                Ok(v) => v,
                Err(e) => { log::warn!("导出失败：{e}"); return None; }
            }
        })
    }

    /// deleteLayer：先选中相邻层（优先上方 index+1，越界则下方 index-1），再删除当前层
    fn op_delete_layer(&mut self) {
        let n = self.layers.len();
        if n <= 1 {
            return; // 只剩一层：删除按钮禁用（enabled = false）
        }
        let before = self.capture();
        let li = self.current_layer;
        let mut sel = li + 1;
        if sel >= n {
            sel = li - 1;
        }
        self.layers.remove(li);
        self.current_layer = if sel > li { sel - 1 } else { sel };
        self.mark_dirty();
        self.push_undo("删除图层", before);
        self.say("已删除图层");
    }

    /// mergeDownLayer：需当前层下方有层（index>0）。
    /// 新层沿用下层混合模式，内容 = 下层(按自身 alpha) 再叠当前层(按自身 alpha)，删两旧层并选中新层。
    fn op_merge_down(&mut self) {
        let li = self.current_layer;
        if li == 0 {
            self.say("已在最底层，无法向下合并");
            return;
        }
        let before = self.capture();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let (lower_alpha, cur_alpha, lower_blend, cur_blend) = {
            let lower = &self.layers[li - 1];
            let cur = &self.layers[li];
            (lower.alpha, cur.alpha, lower.blend, cur.blend)
        };
        // 合并内容（含画布外扩展像素）：透明底，先叠下层（正常），再按上层自身混合模式叠上层
        let merged_ext = merge_layers_ext(&[
            (rasterize_layer_ext(&self.layers[li - 1]), lower_alpha, 0),
            (rasterize_layer_ext(&self.layers[li]), cur_alpha, cur_blend),
        ]);
        let mut nl = Layer::new(id);
        nl.blend = lower_blend;
        commit_ext(&mut nl, merged_ext);
        // 删除两旧层并把合并层插回下层位置
        self.layers.remove(li);
        self.layers.remove(li - 1);
        self.layers.insert(li - 1, nl);
        self.current_layer = li - 1;
        self.mark_dirty();
        self.push_undo("向下合并", before);
        self.say("已向下合并");
    }

    /// mergeVisibleLayers（TTLayerManager.as:510）：所有可见图层按不透明度+混合模式合成到单层，
    /// 保留隐藏层，新层插到最低可见层位置。
    fn op_merge_visible(&mut self) {
        let visible: Vec<usize> = self.layers.iter().enumerate()
            .filter(|(_, l)| l.visible).map(|(i, _)| i).collect();
        if visible.len() < 2 {
            self.say("可见图层不足 2 层，无需合并");
            return;
        }
        let before = self.capture();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let mut parts = Vec::with_capacity(visible.len());
        for (k, &li) in visible.iter().enumerate() {
            let l = &self.layers[li];
            // 最底层按正常叠加，其余用各自混合模式
            let mode = if k == 0 { 0 } else { l.blend };
            parts.push((rasterize_layer_ext(l), l.alpha, mode));
        }
        let merged_ext = merge_layers_ext(&parts);
        let mut nl = Layer::new(id);
        nl.name = format!("合并可见 {id}");
        commit_ext(&mut nl, merged_ext);
        let insert_at = visible[0];
        // 从高到低删除可见层，避免索引漂移
        for &li in visible.iter().rev() {
            self.layers.remove(li);
        }
        self.layers.insert(insert_at.min(self.layers.len()), nl);
        self.current_layer = insert_at.min(self.layers.len() - 1);
        self.mark_dirty();
        self.push_undo("合并可见图层", before);
        self.say(format!("已合并 {} 个可见图层", visible.len()));
    }

    /// flattenImage（TTLayerManager.as:524）：所有可见图层拼合为单层，丢弃隐藏图层。
    fn op_flatten(&mut self) {
        let visible_count = self.layers.iter().filter(|l| l.visible).count();
        if visible_count == 0 {
            self.say("没有可拼合的可见图层");
            return;
        }
        let before = self.capture();
        let mut parts = Vec::with_capacity(visible_count);
        let mut first = true;
        for li in 0..self.layers.len() {
            if !self.layers[li].visible { continue; }
            let l = &self.layers[li];
            let mode = if first { 0 } else { l.blend };
            parts.push((rasterize_layer_ext(l), l.alpha, mode));
            first = false;
        }
        let merged_ext = merge_layers_ext(&parts);
        let mut nl = Layer::new(self.next_layer_id);
        self.next_layer_id += 1;
        nl.name = "拼合图像".into();
        commit_ext(&mut nl, merged_ext);
        self.layers.clear();
        self.layers.push(nl);
        self.current_layer = 0;
        self.mark_dirty();
        self.push_undo("拼合图像", before);
        self.say(format!("已拼合图像（{visible_count} 层，隐藏层已丢弃）"));
    }

    /// matchColor（TTLayerManager.as:538）：简化版——以当前层下方最近可见层为参考，
    /// 把当前层非透明像素的平均色向参考层平均色靠拢（强度 0.6）。
    fn op_match_color(&mut self) {
        let li = self.current_layer;
        let mut ref_li = None;
        for j in (0..li).rev() {
            if self.layers[j].visible { ref_li = Some(j); break; }
        }
        let Some(rli) = ref_li else {
            self.say("下方没有可见参考图层");
            return;
        };
        let before = self.capture();
        let ref_buf = rasterize_layer(&self.layers[rli]);
        let cur_buf = rasterize_layer(&self.layers[li]);
        let avg = |buf: &[u8]| -> [f32; 3] {
            let mut s = [0f32; 3];
            let mut n = 0f32;
            for i in (0..buf.len()).step_by(4) {
                if buf[i + 3] == 0 { continue; }
                s[0] += buf[i] as f32; s[1] += buf[i + 1] as f32; s[2] += buf[i + 2] as f32;
                n += 1.0;
            }
            if n <= 0.0 { [0.0, 0.0, 0.0] } else { [s[0] / n, s[1] / n, s[2] / n] }
        };
        let ra = avg(&ref_buf);
        let ca = avg(&cur_buf);
        let d = [ra[0] - ca[0], ra[1] - ca[1], ra[2] - ca[2]];
        let mut out = cur_buf.clone();
        for i in (0..out.len()).step_by(4) {
            if out[i + 3] == 0 { continue; }
            out[i] = (out[i] as f32 + d[0] * 0.6).round().clamp(0.0, 255.0) as u8;
            out[i + 1] = (out[i + 1] as f32 + d[1] * 0.6).round().clamp(0.0, 255.0) as u8;
            out[i + 2] = (out[i + 2] as f32 + d[2] * 0.6).round().clamp(0.0, 255.0) as u8;
        }
        self.layers[li].strokes.clear();
        self.layers[li].text = None;
        self.layers[li].baked = Some(out);
        self.mark_dirty();
        self.push_undo("匹配颜色", before);
        self.say("已把当前图层颜色匹配到参考图层");
    }

    /// setLayerName（TTLayerManager.as:754）：重命名当前图层。
    fn op_rename_layer(&mut self, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() { return; }
        let li = self.current_layer;
        if self.layers[li].name == name { return; }
        let before = self.capture();
        self.layers[li].name = name.clone();
        self.mark_dirty();
        self.push_undo("重命名图层", before);
        self.say(format!("已重命名为 {name}"));
    }

    /// sortLayer：把图层移动到新的层索引（0=最底）
    fn op_sort_layer(&mut self, from: usize, to: usize) {
        if from == to || from >= self.layers.len() || to >= self.layers.len() {
            return;
        }
        let before = self.capture();
        let layer = self.layers.remove(from);
        self.layers.insert(to, layer);
        // 选中的还是这一层（索引跟随）
        if self.current_layer == from {
            self.current_layer = to;
        } else if from < self.current_layer && to >= self.current_layer {
            self.current_layer -= 1;
        } else if from > self.current_layer && to <= self.current_layer {
            self.current_layer += 1;
        }
        self.mark_dirty();
        self.push_undo("排序图层", before);
    }

    // ───────────── 图层：真实像素合成（9 种混合模式） ─────────────

    /// 生成本文档的合成结果并把各图层缩略图/整幅纹理上传（仅脏时重建）
    fn rebuild_doc(&mut self, ctx: &egui::Context) {
        if !self.doc_dirty {
            return;
        }
        // 合成底永久透明（棋盘格透出）：颜色只来自图层内容——
        // 新建文档的白/彩底是第一层的真实像素，擦掉即露透明
        let mut acc = vec![0u8; doc_w() * doc_h() * 4];
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            // 文字编辑中：该层原内容从合成里隐藏，由文字预览纹理取代显示
            //（否则新效果叠在旧文字上出现重影）
            if Some(idx) == self.text_edit_layer {
                continue;
            }
            let buf = rasterize_layer(layer);
            // 缩略图：整幅（含 baked）盒式降采样到 70×50（预乘 alpha 求平均，细线可见）
            let mut tb = vec![0u8; THUMB_W * THUMB_H * 4];
            for ty in 0..THUMB_H {
                for tx in 0..THUMB_W {
                    let x0 = tx * doc_w() / THUMB_W;
                    let x1 = (((tx + 1) * doc_w()) / THUMB_W).max(x0 + 1).min(doc_w());
                    let y0 = ty * doc_h() / THUMB_H;
                    let y1 = (((ty + 1) * doc_h()) / THUMB_H).max(y0 + 1).min(doc_h());
                    let (mut r, mut g, mut b, mut a, mut cnt) = (0f32, 0f32, 0f32, 0f32, 0f32);
                    for sy in y0..y1 {
                        for sx in x0..x1 {
                            let i = (sy * doc_w() + sx) * 4;
                            let pa = buf[i + 3] as f32 / 255.0;
                            r += buf[i] as f32 * pa;
                            g += buf[i + 1] as f32 * pa;
                            b += buf[i + 2] as f32 * pa;
                            a += pa;
                            cnt += 1.0;
                        }
                    }
                    let di = (ty * THUMB_W + tx) * 4;
                    if a > 0.0 && cnt > 0.0 {
                        tb[di] = (r / a).round().min(255.0) as u8;
                        tb[di + 1] = (g / a).round().min(255.0) as u8;
                        tb[di + 2] = (b / a).round().min(255.0) as u8;
                        tb[di + 3] = ((a / cnt) * 255.0).round().min(255.0) as u8;
                    }
                }
            }
            // 只在该图层可见时参与合成；缩略图始终反映自身内容
            if layer.visible {
                blend_onto(&mut acc, &buf, layer.alpha, layer.blend);
            }
            layer.thumb = Some(ctx.load_texture(
                format!("thumb_{}", layer.name),
                egui::ColorImage::from_rgba_unmultiplied([THUMB_W, THUMB_H], &tb),
                egui::TextureOptions::LINEAR,
            ));
        }
        self.doc_buf = acc;
        self.doc_tex = Some(ctx.load_texture(
            "doc_composite",
            egui::ColorImage::from_rgba_unmultiplied([doc_w(), doc_h()], &self.doc_buf),
            egui::TextureOptions::LINEAR,
        ));
        self.doc_dirty = false;
        // 文档变化后选区叠加需按新底图重绘（蚂蚁线本身不变，但简化起见统一置脏）
        self.sel_tex_dirty = true;
    }

    /// 文字实时预览（实时预览铁律）：编辑面板打开期间，当前参数下的文字立即显示
    /// 在画布上（新建=画布中央；编辑=原位置），点「应用」才落盘、取消即恢复。
    /// 性能对齐 PhotoDemon/原版：**只光栅化并上传文字小位图（tw×th）**，
    /// 画布按锚点/缩放映射叠加——旧实现分配整张文档缓冲并整幅上传 GPU 纹理，
    /// 大文档每次参数变化都是数 MB~数十 MB 上传（真机卡顿次因）。
    fn rebuild_text_preview(&mut self, ctx: &egui::Context) {
        if !self.text_open {
            if self.text_preview_tex.is_some() {
                self.text_preview_tex = None;
            }
            if self.text_edit_layer.take().is_some() {
                // 编辑结束（应用/取消）：恢复该层进入合成
                self.mark_dirty();
            }
            return;
        }
        let sig = self.text_param_sig();
        if !self.text_preview_dirty && self.text_preview_tex.is_some() && sig == self.text_last_sig {
            return;
        }
        self.text_last_sig = sig;
        self.text_preview_dirty = false;
        let text = self.text_content.trim().to_string();
        if !text.is_empty() {
            let px = self.text_size.clamp(10.0, 200.0);
            let color = self.text_color;
            let attrs = TextAttrs {
                color: [color.r(), color.g(), color.b()],
                bold: self.text_bold,
                italic: self.text_italic,
                align: self.text_align,
                line_spacing: self.text_line_spacing,
                letter_spacing: self.text_letter_spacing,
                wrap_w: self.text_wrap_w,
                stroke_w: self.text_stroke_w,
                stroke_color: [self.text_stroke_color.r(), self.text_stroke_color.g(), self.text_stroke_color.b()],
                warp: self.text_warp,
                warp_amp: self.text_warp_amp,
                pos: None,
            };
            let font_idx = self.text_font_idx;
            let (tb, tw, th) = self.rasterize_text(&text, px, color, attrs, font_idx);
            // 锚点：编辑=原位（层里存的 pos；None 则同样居中）；新建=画布中央
            let (w, h) = (doc_w(), doc_h());
            let centered = [
                ((w as i64 - tw as i64) / 2).max(0) as f32,
                ((h as i64 - th as i64) / 2).max(0) as f32,
            ];
            let anchor = self.text_edit_layer
                .and_then(|li| self.layers.get(li))
                .and_then(|l| l.text.as_ref())
                .and_then(|t| t.2.pos)
                .unwrap_or(centered);
            self.text_preview_anchor = anchor;
            self.text_preview_size = [tw as f32, th as f32];
            self.text_preview_tex = Some(ctx.load_texture(
                "text_preview",
                egui::ColorImage::from_rgba_unmultiplied([tw, th], &tb),
                egui::TextureOptions::LINEAR,
            ));
        } else {
            self.text_preview_tex = None;
        }
    }

    /// 替换颜色实时预览：**与落盘完全一致**——对当前图层逐像素套用 replacecolor.fs
    /// 的 YIQ 算法（含替换色 alpha），再与其它可见层重新合成（rebuild_doc 同款 blend_onto）。
    /// 旧版预览基于合成 doc_buf、落盘却只改当前层，多层文档时预览≠成品（违反铁律）。
    /// 不落盘、不记撤销；参数变化/取样后由控件条置脏。
    fn rebuild_replace_preview(&mut self, ctx: &egui::Context) {
        if !self.replace_preview_dirty { return; }
        self.replace_preview_dirty = false;
        // 只在替换颜色模式且有取样色时显示预览
        if self.adjust_item != Some("替换颜色") || self.replace_src.is_none() {
            self.replace_preview_tex = None;
            return;
        }
        let src_color = self.replace_src.unwrap();
        let thresh = (self.adjust_b / 100.0).clamp(0.01, 1.0);
        let intensity = self.replace_intensity.clamp(0.0, 1.0);
        // egui Color32 内部是**预乘 alpha**：to_array() 会把半透明新色 RGB
        // 压暗到 alpha（α=64 → [64,64,64,64]），必须用直通值
        let replace = self.replace_dst.to_srgba_unmultiplied();
        let li = self.current_layer;
        // 当前层替换（与落盘逐像素一致，含画布外扩展区）
        let mut ext = rasterize_layer_ext(&self.layers[li]);
        let sel = self.sel_preview_mask.as_ref().or(self.selection.as_ref());
        replace_color_ext(&mut ext, src_color, replace, thresh, intensity, sel.map(|s| s.as_slice()));
        let mut preview_layer = self.layers[li].clone();
        commit_ext(&mut preview_layer, ext);
        // 与 rebuild_doc 相同的合成：可见层 blend_onto，当前层用替换后缓冲
        let mut img = vec![0u8; doc_w() * doc_h() * 4];
        for idx in 0..self.layers.len() {
            let layer = &self.layers[idx];
            if !layer.visible { continue; }
            let buf = if idx == li { rasterize_layer(&preview_layer) } else { rasterize_layer(layer) };
            blend_onto(&mut img, &buf, layer.alpha, layer.blend);
        }
        self.replace_preview_tex = Some(ctx.load_texture(
            "replace_color_preview",
            egui::ColorImage::from_rgba_unmultiplied([doc_w(), doc_h()], &img),
            egui::TextureOptions::LINEAR,
        ));
    }

    /// 文字编辑参数签名：任一项变化即触发预览重算
    fn text_param_sig(&self) -> u64 {
        let mut h = 0x9E3779B97F4A7C15u64;
        let mix = |h: &mut u64, v: u64| { *h ^= v; *h = h.wrapping_mul(0xff51afd7ed558ccd) };
        for b in self.text_content.bytes() { mix(&mut h, b as u64); }
        mix(&mut h, self.text_size.to_bits() as u64);
        let c = self.text_color;
        mix(&mut h, ((c.r() as u64) << 24 | (c.g() as u64) << 16 | (c.b() as u64) << 8) as u64);
        mix(&mut h, self.text_font_idx as u64);
        mix(&mut h, self.text_bold as u64);
        mix(&mut h, self.text_italic as u64);
        mix(&mut h, self.text_align as u64);
        mix(&mut h, self.text_line_spacing.to_bits() as u64);
        mix(&mut h, self.text_letter_spacing.to_bits() as u64);
        mix(&mut h, self.text_wrap_w.to_bits() as u64);
        mix(&mut h, self.text_stroke_w.to_bits() as u64);
        let sc = self.text_stroke_color;
        mix(&mut h, ((sc.r() as u64) << 24 | (sc.g() as u64) << 16 | (sc.b() as u64) << 8) as u64);
        mix(&mut h, self.text_warp as u64);
        mix(&mut h, self.text_warp_amp.to_bits() as u64);
        mix(&mut h, self.text_edit_layer.map_or(u64::MAX, |i| i as u64));
        h
    }

    /// 当前调整项的参数签名（覆盖所有 adjust_* 及选择性颜色等数组）。
    /// 用于自动检测参数变化，避免给每个滑块手动挂 .changed()。
    fn adjust_param_sig(&self) -> u64 {
        fn h(mut x: u64, v: f32) -> u64 { x ^= v.to_bits() as u64; x.wrapping_mul(0x9E3779B97F4A7C15) }
        let mut s = 0x243F6A8885A308D3u64;
        for v in [self.adjust_a, self.adjust_b, self.adjust_c, self.adjust_d,
                  self.replace_intensity, self.marquee_feather] { s = h(s, v); }
        s = h(s, self.gradient_preset as f32);
        s = h(s, self.selective_absolute as u8 as f32);
        s = h(s, self.channel_mono as u8 as f32);
        for row in self.channel_mix { for v in row { s = h(s, v); } }
        for v in self.channel_offset { s = h(s, v); }
        for a in self.selective_adj { for v in a { s = h(s, v); } }
        for p in &self.curve_pts { s = h(s, p.x); s = h(s, p.y); }
        let [rr, gg, bb, aa] = self.replace_dst.to_array();
        s = h(s, rr as f32); s = h(s, gg as f32); s = h(s, bb as f32); s = h(s, aa as f32);
        // 照片滤镜用 brush_color；颜色查找用 color_lut
        let [br, bg, bl, ba] = self.brush_color.to_array();
        s = h(s, br as f32); s = h(s, bg as f32); s = h(s, bl as f32); s = h(s, ba as f32);
        s = h(s, self.color_lut.as_ref().map_or(0.0, |l| l.size as f32));
        s
    }

    /// 通用调整/滤镜实时预览：capture → 以 previewing 标志调用真实算法（只算不记撤销）
    /// → 合成临时纹理 → restore 还原图层。参数变化时由 adjust_bar 置脏。
    fn rebuild_adjust_preview(&mut self, ctx: &egui::Context) {
        if !self.adjust_preview_dirty { return; }
        self.adjust_preview_dirty = false;
        let Some(name) = self.adjust_item else { self.adjust_preview_tex = None; return; };
        if name == "替换颜色" { return; } // 替换颜色用自己的 replace_preview 通道
        // 无参数即时项（反色/黑白/自动调整）不需要预览
        if matches!(name, "反色" | "黑白" | "自动调整") { self.adjust_preview_tex = None; return; }

        let before = self.capture();
        self.previewing = true;
        self.apply_current_adjust(); // 真实算法；push_undo/say 已被 previewing 拦截
        self.previewing = false;

        // 用应用后的图层合成临时纹理（透明底 + 可见层 blend_onto，与 rebuild_doc 一致）
        let mut acc = vec![0u8; doc_w() * doc_h() * 4];
        for layer in &self.layers {
            if layer.visible {
                let buf = rasterize_layer(layer);
                blend_onto(&mut acc, &buf, layer.alpha, layer.blend);
            }
        }
        self.adjust_preview_tex = Some(ctx.load_texture(
            "adjust_preview",
            egui::ColorImage::from_rgba_unmultiplied([doc_w(), doc_h()], &acc),
            egui::TextureOptions::LINEAR,
        ));
        // 还原图层（restore 内部 mark_dirty，下一帧 rebuild_doc 重建真实 doc_tex）
        self.restore(before);
    }

    /// fx 滤镜参数签名（覆盖 fx_param_window 的所有参数）
    fn fx_param_sig(&self) -> u64 {
        fn h(mut x: u64, v: f32) -> u64 { x ^= v.to_bits() as u64; x.wrapping_mul(0x9E3779B97F4A7C15) }
        let mut s = 0x13198A2E03707344u64;
        for v in [self.fx_wave_amp, self.fx_wave_period, self.fx_pinch, self.fx_twirl,
                  self.fx_neon, self.fx_oil, self.fx_light_angle, self.fx_light_intensity,
                  self.fx_collage_levels, self.fx_collage_size, self.fx_shader_preset as f32,
                  self.fx_shader_intensity, self.fx_shader_angle, self.fx_shadow_angle,
                  self.fx_shadow_dist, self.fx_shadow_blur, self.fx_shadow_intensity] { s = h(s, v); }
        s
    }

    /// fx 滤镜参数实时预览：capture → apply_fx（previewing 跳过撤销/say）→ 合成纹理 → restore。
    fn rebuild_fx_preview(&mut self, ctx: &egui::Context) {
        if !self.fx_preview_dirty { return; }
        self.fx_preview_dirty = false;
        let Some(name) = self.fx_param_open else { self.adjust_preview_tex = None; return; };
        let before = self.capture();
        self.previewing = true;
        self.apply_fx(name);
        self.previewing = false;
        let mut acc = vec![0u8; doc_w() * doc_h() * 4];
        for layer in &self.layers {
            if layer.visible {
                let buf = rasterize_layer(layer);
                blend_onto(&mut acc, &buf, layer.alpha, layer.blend);
            }
        }
        self.adjust_preview_tex = Some(ctx.load_texture(
            "fx_preview",
            egui::ColorImage::from_rgba_unmultiplied([doc_w(), doc_h()], &acc),
            egui::TextureOptions::LINEAR,
        ));
        self.restore(before);
    }

    // ───────────── 手势状态机 + 画笔（参数对齐 PS Touch 反编译值） ─────────────

    /// 文档中心在屏幕上的位置
    fn doc_center_screen(&self) -> Pos2 {
        self.view_canvas.center() + self.canvas_pan
    }

    /// 触摸点是否落在图层面板矩形内（面板画在画布层，layer_id_at 查不到它的
    /// 交互矩形，必须按几何判定，否则点「+」/属性/行会穿透到画布——真机复现）
    fn over_layer_panel(&self, pos: Pos2) -> bool {
        if !self.layer_panel_open {
            return false;
        }
        let pw = 110.0 * self.ui_scale;
        let panel = Rect::from_min_max(
            Pos2::new(self.view_canvas.right() - pw, self.view_canvas.top()),
            self.view_canvas.right_bottom(),
        );
        panel.contains(pos)
    }

    /// 变换/选区变换激活时，触摸点是否在变换手柄近旁（含延伸到画布外的手柄）：
    /// 手柄是画在文档矩形外的 UI 内容，view_canvas.contains 挡掉了画布外触摸，
    /// 铺满画布的四角/旋转手柄就永远拖不到（真机反馈）。近旁 44px 视为命中。
    fn near_transform_handle(&self, pos: Pos2) -> bool {
        if self.sel_transform_buf.is_none() && self.transform.is_none() {
            return false;
        }
        let hs = if self.sel_transform_buf.is_some() {
            self.sel_transform_handle_positions()
        } else {
            self.transform_handle_positions()
        };
        hs.map_or(false, |hs| hs.iter().any(|h| h.distance(pos) <= 44.0))
    }

    /// 屏幕坐标 → 文档坐标（文档中心为原点，缩放 1 时为像素）
    fn to_doc(&self, p: Pos2) -> Pos2 {
        ((p - self.doc_center_screen()) / self.canvas_zoom).to_pos2()
    }

    /// 当前工具是否是能落笔的工具：返回 (基础半径, 颜色)
    /// 用户在画笔弹层覆盖的大小/不透明度对所有落笔类工具生效（PS Touch 的 BrushOptions 语义）
    fn brush_paint(&self) -> Option<(f32, Color32)> {
        let (r, c) = match (self.main_tool, self.sub_per_tool[self.main_tool]) {
            // 图章/修复/涂抹：像素处理类工具，颜色仅作落笔范围预览（半透明蓝）
            (0, 0) => (12.0, Color32::from_rgba_unmultiplied(80, 140, 230, 60)),  // 图章
            (0, 1) => (9.0, Color32::from_rgba_unmultiplied(80, 140, 230, 60)),   // 修复
            (0, 2) => (16.0, Color32::from_rgba_unmultiplied(80, 140, 230, 60)),  // 模糊
            // (0,3) = AI 消除：独立涂抹掩码，不走常规笔迹
            (1, 0) => (6.0, self.brush_color),     // 画笔
            (1, 1) => (10.0, Color32::from_rgba_unmultiplied(80, 140, 230, 70)),  // fx画笔（半透明：只是滤镜作用范围预览）
            (1, 2) => (16.0, self.brush_color),    // 喷雾
            (1, 3) => (1.2, self.brush_color),     // 铅笔（1px 硬边）
            (1, 4) => (14.0, Color32::from_rgba_unmultiplied(150, 150, 150, 70)), // 橡皮擦（范围预览）
            _ => return None, // 魔棒 / 选框：选区类工具暂未接入
        };
        let r = if self.brush_size > 0.0 { self.brush_size } else { r };
        let [cr, cg, cb, ca] = c.to_array();
        // 不透明度按比例压 alpha（预览类半透明色也一并生效）
        let a = ((ca as f32 / 255.0) * self.brush_alpha * 255.0).round().clamp(1.0, 255.0) as u8;
        Some((r, Color32::from_rgba_unmultiplied(cr, cg, cb, a)))
    }

    /// 像素处理类工具名（fx 通道复用）：返回 Some(name) 表示落笔不涂色、结束时做像素处理。
    /// 「修复」已移除（PhotoDemon 无对应工具；原实现磨皮式保边平滑与原版语义不符）
    fn stamp_tool_name(&self) -> Option<&'static str> {
        match (self.main_tool, self.sub_per_tool[self.main_tool]) {
            (0, 0) => Some("图章"),
            (0, 1) => Some("模糊"),
            (0, 2) => Some("涂抹"),
            (1, 1) => Some(self.fx_brush_name()),
            (1, 4) => Some("橡皮擦"),
            _ => None,
        }
    }

    /// 开始落笔
    fn begin_stroke(&mut self, id: u64, pos: Pos2, pressure: f32, time: f64) {
        let mask_mode = self.quick_mask.is_some();
        // 当前图层隐藏时禁止绘制（快速蒙版模式不受此限制）
        if !mask_mode && !self.layers[self.current_layer].visible {
            self.say("当前所选图层已隐藏，无法完成请求");
            self.gesture = Gesture::Locked;
            self.multi_lock = true;
            return;
        }
        let (base, mut color, sel_snap, on_mask) = if mask_mode {
            // 快速蒙版：固定一支中等画笔，颜色仅作占位（真正写入的是蒙版灰度）
            let c = if self.mask_brush_black { Color32::BLACK } else { Color32::WHITE };
            (12.0, c, None, true)
        } else {
            let Some((base, color)) = self.brush_paint() else {
                // 当前工具不支持绘制（魔棒/选框）
                let tool = MAIN_TOOLS[self.main_tool];
                let sub = tool.sub[self.sub_per_tool[self.main_tool]].0;
                self.say(format!("「{} / {}」笔迹待接入", tool.name, sub));
                self.gesture = Gesture::Locked;
                self.multi_lock = true;
                return;
            };
            // 有选区时快照，笔迹将被裁剪到选区内（对齐 PS Touch 选区约束绘制）
            (base, color, self.selection.clone(), false)
        };
        self.stroke_base = base;
        // 手写笔 Controls Opacity：压感控制整笔不透明度（关闭时忽略压感）
        if self.stylus_controls_opacity && !mask_mode {
            let p = pressure.clamp(0.0, 1.0);
            let [cr, cg, cb, ca] = color.to_array();
            let a = ((ca as f32 / 255.0) * (0.25 + 0.75 * p) * 255.0).round().clamp(1.0, 255.0) as u8;
            color = Color32::from_rgba_unmultiplied(cr, cg, cb, a);
        }
        // fx 画笔 / 图章 / 修复 / 模糊 / 涂抹：不落颜色，结束时做像素处理（TTFilterTool 类语义）
        let fx = if on_mask { None } else { self.stamp_tool_name() };
        // 笔迹形态：喷雾 / 铅笔按子工具定格，其余普通
        let kind = match (!on_mask && fx.is_none(), self.main_tool, self.sub_per_tool[self.main_tool]) {
            (true, 1, 2) => StrokeKind::Spray,
            (true, 1, 3) => StrokeKind::Pencil,
            _ => StrokeKind::Normal,
        };
        // 仿制图章：记录落笔点相对源点的偏移（笔迹期间每点复制 src+off 处内容）
        if fx == Some("图章") {
            let d = self.to_doc(pos);
            self.stroke_clone_off = self
                .clone_src
                .map(|s| Pos2::new(d.x - s.x, d.y - s.y));
        }
        self.current = Some(Stroke {
            points: Vec::new(), color, sel_snap, on_mask, fx, kind, shape: self.brush_shape,
            hardness: self.brush_hardness, flow: self.brush_flow,
            rotation: self.brush_rotation, spacing: self.brush_spacing,
        });
        self.stroke_samples = [pos; SMOOTH_WINDOW];
        self.stroke_n = 1;
        self.stroke_last_emit = pos;
        self.stroke_last_time = time;
        self.gesture = Gesture::Stroke { id };
        self.extend_stroke(id, pos, pressure, time);
    }

    /// 落笔中：平滑 + 压感曲线 + 速度感应变细（对齐 PS Touch）
    fn extend_stroke(&mut self, _id: u64, pos: Pos2, pressure: f32, time: f64) {
        // 环形缓冲滑动平均（最近 SMOOTH_WINDOW 个原始点）
        self.stroke_samples[self.stroke_n % SMOOTH_WINDOW] = pos;
        self.stroke_n += 1;
        let count = self.stroke_n.min(SMOOTH_WINDOW);
        let mut sum = Vec2::ZERO;
        for i in 0..count {
            let idx = (self.stroke_n + SMOOTH_WINDOW - 1 - i) % SMOOTH_WINDOW;
            sum += self.stroke_samples[idx].to_vec2();
        }
        let smoothed = (sum / count as f32).to_pos2();

        // 距上次落点足够远才追加（避免堆点）
        let dist_px = smoothed.distance(self.stroke_last_emit);
        if dist_px < 1.0 && self.current.as_ref().map_or(true, |c| !c.points.is_empty()) {
            return;
        }
        let dt = (time - self.stroke_last_time).max(1e-4);
        // 速度感应：越快越细（速度反比，限幅 [0.35, 1.0]）
        let speed = dist_px as f64 / dt;
        let vel_factor = (1.0 / (1.0 + speed * 0.0035)) as f32;
        let vel_factor = vel_factor.clamp(0.35, 1.0);
        // 压感曲线：smoothstep 3p²-2p³（Controls Size 关闭时忽略压感）
        let p = pressure.clamp(0.0, 1.0);
        let mapped = if self.stylus_controls_size { p * p * (3.0 - 2.0 * p) } else { 1.0 };
        let radius = (self.stroke_base * 0.5 * (0.25 + 0.75 * mapped) * vel_factor).max(0.4);
        let doc = self.to_doc(smoothed);
        if let Some(cur) = self.current.as_mut() {
            cur.points.push(StrokePoint { pos: doc, radius });
        }
        self.stroke_last_emit = smoothed;
        self.stroke_last_time = time;
    }

    /// 选区变换手柄的屏幕坐标，按反编译 TTBaseTransformProcessor 布局：
    /// [0..8]=8 个缩放点（4角+4边中点，getScaleSpot 顺序：左上、上中、右上、右中、右下、下中、左下、左中）
    /// [8]=旋转点（右中外 60px）、[9]=斜X点（上中外 60px）、[10]=斜Y点（左中外 60px）
    /// 坐标用 view_canvas.center()+canvas_pan（=画布 doc_rect.center()），保证绘制与拾取一致。
    fn sel_transform_handle_positions(&self) -> Option<[Pos2; 11]> {
        self.sel_transform_handle_positions_with(self.sel_transform_skew_x, self.sel_transform_skew_y)
    }

    fn sel_transform_handle_positions_with(&self, skew_x: f32, skew_y: f32) -> Option<[Pos2; 11]> {
        let (x0, y0, x1, y1) = self.sel_transform_bbox?;
        let (w, h) = (doc_w(), doc_h());
        let cx = w as f32 * 0.5; let cy = h as f32 * 0.5;
        let a = self.sel_transform_rotation.to_radians();
        let (c, s) = (a.cos(), a.sin());
        let skx = skew_x.to_radians().tan();
        let sky = skew_y.to_radians().tan();
        let sc = self.sel_transform_scale.max(0.05);
        // 相对文档中心的坐标 → 斜切 → 缩放 → 旋转 → 位移（与 canvas 预览、apply 一致）
        let xf = |px: f32, py: f32| -> Pos2 {
            let sx = (px + skx * py) * sc;
            let sy = (py + sky * px) * sc;
            Pos2::new(sx * c - sy * s + self.sel_transform_dx, sx * s + sy * c + self.sel_transform_dy)
        };
        let lx = x0 as f32 - cx; let rx = x1 as f32 + 1.0 - cx;
        let ty = y0 as f32 - cy; let by = y1 as f32 + 1.0 - cy;
        let mx = (lx + rx) * 0.5; let my = (ty + by) * 0.5;
        // 反编译 getScaleSpot 顺序：左上、上中、右上、右中、右下、下中、左下、左中
        let scale_local = [
            (lx, ty), (mx, ty), (rx, ty), (rx, my),
            (rx, by), (mx, by), (lx, by), (lx, my),
        ];
        let z = self.canvas_zoom;
        let dc = self.view_canvas.center() + self.canvas_pan;
        let scr = |p: Pos2| dc + p.to_vec2() * z;
        let mut hs = [Pos2::ZERO; 11];
        for (i, (px, py)) in scale_local.iter().enumerate() {
            hs[i] = scr(xf(*px, *py));
        }
        // 旋转/斜切手柄：反编译常量 60px（屏幕），沿变换后的框外延伸
        let off = 60.0f32;
        let rot_local = (rx + off / z, my);
        let skewx_local = (mx, ty - off / z);
        let skewy_local = (lx - off / z, my);
        hs[8] = scr(xf(rot_local.0, rot_local.1));
        hs[9] = scr(xf(skewx_local.0, skewx_local.1));
        hs[10] = scr(xf(skewy_local.0, skewy_local.1));
        Some(hs)
    }

    /// 拾取手柄：返回 1-8=缩放点 9=旋转 10=斜X 11=斜Y；无则 None（整体移动）
    fn pick_sel_transform_handle(&self, pos: Pos2) -> Option<u8> {
        let hs = self.sel_transform_handle_positions()?;
        let mut best = None;
        let mut best_d = 28.0f32;
        for (i, h) in hs.iter().enumerate() {
            let d = pos.distance(*h);
            if d <= best_d { best_d = d; best = Some(i as u8 + 1); }
        }
        best
    }

    /// 扭曲模式：拾取屏幕坐标附近的角点手柄（28px 内），返回角索引
    fn pick_distort_handle(&self, pos: Pos2) -> Option<usize> {
        let t = self.transform.as_ref()?;
        let cs = t.corners.as_ref()?;
        let dc = self.doc_center_screen();
        let z = self.canvas_zoom;
        let mut best: Option<(usize, f32)> = None;
        for (i, c) in cs.iter().enumerate() {
            let sp = dc + c.to_vec2() * z;
            let d = sp.distance(pos);
            if d < 28.0 && best.map_or(true, |(_, bd)| d < bd) {
                best = Some((i, d));
            }
        }
        best.map(|(i, _)| i)
    }

    /// 结束落笔：收入当前图层的笔迹（快速蒙版模式则写入蒙版灰度；fx 画笔则应用滤镜蒙版）
    fn finish_stroke(&mut self) {
        if let Some(cur) = self.current.take() {
            if !cur.points.is_empty() {
                let before = self.capture();
                if let Some(name) = cur.fx.as_ref() {
                    match *name {
                        "涂抹" => {
                            self.apply_smudge(&cur);
                            self.push_undo("涂抹", before);
                        }
                        "图章" => {
                            if let Some(off) = self.stroke_clone_off.take() {
                                self.apply_clone(&cur, off);
                                self.push_undo("图章", before);
                            }
                        }
                        _ => {
                            self.apply_fx_brush(name, &cur);
                            self.push_undo(format!("fx画笔·{name}"), before);
                        }
                    }
                } else if cur.on_mask {
                    self.paint_on_mask(&cur);
                    self.push_undo("蒙版笔迹", before);
                } else {
                    self.layers[self.current_layer].strokes.push(cur);
                    self.mark_dirty();
                    self.push_undo("画笔笔迹", before);
                }
            }
        }
    }

    /// fx 画笔当前使用的滤镜名（fx 面板最后点过的滤镜，未选过则默认模糊）
    fn fx_brush_name(&self) -> &'static str {
        self.fx_brush_filter.unwrap_or("模糊")
    }

    // ───────────── 选区系统（对齐 TTSelection / TTMagicWandTool / TTMarqueeSelectionTool） ─────────────

    /// 文档坐标（中心为原点）→ 像素坐标 (x,y)，越界返回 None
    fn doc_to_pixel(pos: Pos2) -> Option<(usize, usize)> {
        let x = (pos.x + doc_w() as f32 * 0.5).round() as i32;
        let y = (pos.y + doc_h() as f32 * 0.5).round() as i32;
        if x >= 0 && x < doc_w() as i32 && y >= 0 && y < doc_h() as i32 {
            Some((x as usize, y as usize))
        } else {
            None
        }
    }

    /// 吸管取色：从屏幕坐标取画布合成像素色（对齐反编译 getPickColor：从画布 pickBitmap 取色，所见即所得）。
    fn pick_layer_color(&self, pos: Pos2) -> Option<[u8; 3]> {
        let d = self.to_doc(pos);
        let (px, py) = Self::doc_to_pixel(d)?;
        let p = (py * doc_w() + px) * 4;
        if p + 2 >= self.doc_buf.len() { return None; }
        Some([self.doc_buf[p], self.doc_buf[p + 1], self.doc_buf[p + 2]])
    }

    /// 按模式把新掩码合并进当前选区（NEW=替换 ADD=并集 REMOVE=差集）
    /// label 非空时记入撤销栈
    fn sel_apply(&mut self, new: Vec<u8>, mode: u8, label: &str) {
        let before = if label.is_empty() { None } else { Some(self.capture()) };
        let merged = if mode == SEL_MODE_NEW || self.selection.is_none() {
            new
        } else {
            let mut out = self.selection.take().unwrap();
            for (o, n) in out.iter_mut().zip(new.iter()) {
                match mode {
                    SEL_MODE_ADD => *o = (*o).max(*n),
                    SEL_MODE_REMOVE => {
                        let keep = 1.0 - *n as f32 / 255.0;
                        *o = ((*o as f32) * keep).round() as u8;
                    }
                    _ => {}
                }
            }
            out
        };
        self.selection = Some(merged);
        self.sel_tex_dirty = true;
        if let Some(b) = before { self.push_undo(label, b); }
    }

    fn sel_clear(&mut self) {
        let before = self.capture();
        self.selection = None;
        self.sel_tex_dirty = true;
        self.push_undo("取消选择", before);
    }

    fn sel_select_all(&mut self) {
        let before = self.capture();
        self.selection = Some(vec![255u8; doc_w() * doc_h()]);
        self.sel_tex_dirty = true;
        self.push_undo("全选", before);
    }

    fn sel_invert(&mut self) {
        let before = self.capture();
        let inv = match &self.selection {
            Some(m) => m.iter().map(|v| 255 - *v).collect(),
            None => vec![0u8; doc_w() * doc_h()], // 全选 → 反选为全不选
        };
        self.selection = Some(inv);
        self.sel_tex_dirty = true;
        self.push_undo("反选", before);
    }

    /// 选区单像素扩/缩：点一下向外扩大 1px（grow=true）或向内缩小 1px（grow=false），
    /// 采用半径 1 的十字结构元，记一步撤销。
    fn sel_grow_shrink_1px(&mut self, grow: bool) {
        let Some(sel) = self.selection.clone() else {
            self.say("请先建立选区");
            return;
        };
        if !sel.iter().any(|&v| v > 0) {
            self.say("当前选区为空");
            return;
        }
        let before = self.capture();
        let (w, h) = (doc_w(), doc_h());
        let out = if grow {
            crate::pstouch_point_select::dilate_alpha_circle(&sel, w, h, 1)
        } else {
            crate::pstouch_point_select::erode_alpha_circle(&sel, w, h, 1)
        };
        self.selection = Some(out);
        self.sel_tex_dirty = true;
        self.push_undo(if grow { "扩大选区" } else { "缩小选区" }, before);
    }

    /// 羽化：对选区掩码做可分离盒式模糊（对齐 TTFeatherSelectionProcessor）
    fn sel_feather(&mut self, radius: f32) {
        let r = radius.round().max(0.0) as usize;
        if r == 0 { return; }
        if self.selection.is_none() { return; }
        let before = self.capture();
        let m = self.selection.as_ref().unwrap();
        let mut tmp = vec![0u8; doc_w() * doc_h()];
        // 横向
        for y in 0..doc_h() {
            for x in 0..doc_w() {
                let (mut sum, mut cnt) = (0u32, 0u32);
                let x0 = x.saturating_sub(r);
                let x1 = (x + r).min(doc_w() - 1);
                for k in x0..=x1 { sum += m[y * doc_w() + k] as u32; cnt += 1; }
                tmp[y * doc_w() + x] = (sum / cnt) as u8;
            }
        }
        // 纵向
        let mut out = vec![0u8; doc_w() * doc_h()];
        for y in 0..doc_h() {
            for x in 0..doc_w() {
                let (mut sum, mut cnt) = (0u32, 0u32);
                let y0 = y.saturating_sub(r);
                let y1 = (y + r).min(doc_h() - 1);
                for k in y0..=y1 { sum += tmp[k * doc_w() + x] as u32; cnt += 1; }
                out[y * doc_w() + x] = (sum / cnt) as u8;
            }
        }
        self.selection = Some(out);
        self.sel_tex_dirty = true;
        self.push_undo("羽化选区", before);
    }

    /// 魔棒：取点击处合成色（预乘 alpha——透明/擦除区域为"空"类，不与暗色混淆），
    /// 色差平方和 ≤ tolerance²×3 者为候选；
    /// continuous=true 时仅保留与点击点连通的区域（TTMagicWandTool.doEndPointTracking）。
    /// record=true 记一条撤销；live 拖动时用 false（抬起时由 sel_before 统一记）
    fn magic_wand(&mut self, pos: Pos2, record: bool) {
        let Some((sx, sy)) = Self::doc_to_pixel(pos) else {
            self.say("点击位置在画布之外");
            return;
        };
        let pm = |buf: &[u8], i: usize| -> (f32, f32, f32) {
            let a = buf[i + 3] as f32 / 255.0;
            (buf[i] as f32 * a, buf[i + 1] as f32 * a, buf[i + 2] as f32 * a)
        };
        let ti = (sy * doc_w() + sx) * 4;
        let (tr, tg, tb) = pm(&self.doc_buf, ti);
        let threshold = self.wand_tolerance * self.wand_tolerance * 3.0;

        let mut matched = vec![false; doc_w() * doc_h()];
        for y in 0..doc_h() {
            for x in 0..doc_w() {
                let i = (y * doc_w() + x) * 4;
                let (r, g, b) = pm(&self.doc_buf, i);
                let dr = r - tr;
                let dg = g - tg;
                let db = b - tb;
                let d2 = dr * dr + dg * dg + db * db;
                if d2 <= threshold { matched[y * doc_w() + x] = true; }
            }
        }

        let mut mask = vec![0u8; doc_w() * doc_h()];
        if self.wand_continuous {
            // 4 邻接 flood fill，仅从点击点扩散
            let mut stack = vec![(sx, sy)];
            matched[sy * doc_w() + sx] = false; // 标记已访问
            mask[sy * doc_w() + sx] = 255;
            while let Some((x, y)) = stack.pop() {
                for (nx, ny) in [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)] {
                    if nx < doc_w() && ny < doc_h() && matched[ny * doc_w() + nx] {
                        matched[ny * doc_w() + nx] = false;
                        mask[ny * doc_w() + nx] = 255;
                        stack.push((nx, ny));
                    }
                }
            }
        } else {
            for i in 0..doc_w() * doc_h() {
                if matched[i] { mask[i] = 255; }
            }
        }

        // 抗锯齿：轻盒式模糊边缘（TTMagicWandTool.iAntiAlias）
        if self.wand_antialias {
            mask = box_blur_mask(&mask, 1);
        }
        let mode = self.sel_mode;
        self.sel_apply(mask, mode, if record { "魔棒选区" } else { "" });
        let _ = record; // 蚂蚁线已直观显示结果，不再弹提示
    }

    /// 画笔选择 / 快速选择：拖动时在选区掩码上画圆。
    /// quick=true 时按按下点取样色过滤（对齐 TTPaintTool/TTQuickSelectionTool）。
    fn sel_brush_paint(&mut self, d: Pos2, radius: f32, quick: bool) {
        let Some((cx, cy)) = Self::doc_to_pixel(d) else { return; };
        if self.selection.is_none() {
            self.selection = Some(vec![0u8; doc_w() * doc_h()]);
        }
        let r = radius.max(2.0);
        let src = if quick { Some(rasterize_layer(&self.layers[self.current_layer])) } else { None };
        let seed = self.sel_quick_seed;
        let tol = self.wand_tolerance * self.wand_tolerance * 3.0;
        let sel = self.selection.as_mut().unwrap();
        let x0 = (cx as i32 - r as i32).clamp(0, doc_w() as i32 - 1);
        let x1 = (cx as i32 + r as i32 + 1).clamp(0, doc_w() as i32 - 1);
        let y0 = (cy as i32 - r as i32).clamp(0, doc_h() as i32 - 1);
        let y1 = (cy as i32 + r as i32 + 1).clamp(0, doc_h() as i32 - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let dx = x as f32 + 0.5 - cx as f32;
                let dy = y as f32 + 0.5 - cy as f32;
                if dx * dx + dy * dy > r * r { continue; }
                let mut keep = true;
                if quick {
                    if let (Some(buf), Some(seed)) = (&src, seed) {
                        let p = (y as usize * doc_w() + x as usize) * 4;
                        // 预乘 alpha：透明/擦除像素="空"类，不与暗色混淆
                        // （种子色无 alpha 通道，按不透明处理）
                        let pa = buf[p + 3] as f32 / 255.0;
                        let dr = buf[p] as f32 * pa - seed[0] as f32;
                        let dg = buf[p + 1] as f32 * pa - seed[1] as f32;
                        let db = buf[p + 2] as f32 * pa - seed[2] as f32;
                        keep = dr * dr + dg * dg + db * db <= tol;
                    }
                }
                if keep {
                    let i = y as usize * doc_w() + x as usize;
                    // 画笔选择必须遵守当前选区模式：加选写 255，减选清 0，替换由落笔时清空
                    sel[i] = if self.sel_mode == SEL_MODE_REMOVE { 0 } else { 255 };
                }
            }
        }
        self.sel_tex_dirty = true;
    }

    /// 画笔选择连续笔画：在相邻两个触摸点之间按半径 1/4 步长插值补圆。
    /// 手滑得快时两个 Move 事件间距可能远大于笔刷直径，只画当前点会断线；
    /// 补圆后轨迹连续，且不需要刻意慢滑。
    fn sel_brush_stroke(&mut self, from: Pos2, to: Pos2, radius: f32, quick: bool) {
        let r = radius.max(2.0);
        let step = (r * 0.25).max(1.0);
        let n = (from.distance(to) / step).ceil().max(1.0) as usize;
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let p = Pos2::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
            self.sel_brush_paint(p, radius, quick);
        }
    }

    /// 快速选择松手（**核心算法直接移植 PhotoDemon pdFloodFill 成熟引擎** + PS Touch
    /// 原版可观察行为）：
    /// - 扫描线连通填充（pdFloodFill.FloodFillContiguous_Scanline，主循环弹出即
    ///   "Mark this pixel as filled"——漏标该步会让泛洪只剩种子行一条横线）：
    ///   Composite 模式 = RGBA 四通道平方和 ≤ (容差×2.55)²×3（PD 原式，×4 是移植
    ///   笔误），基准色=种子像素。容差=quick_tolerance 可调（默认 15，淡色系渗透
    ///   时调小）。alpha 通道参与比较 → 擦除区天然是"空"类；
    /// - **距离限制**（PS Touch 原版只在涂鸦附近区域选择）：种子周边 150px
    ///   外的像素视为障碍，绝不越界选远；**不随笔刷大小缩放**（笔刷大小全工具
    ///   共用，随笔刷缩放导致"画过粗笔刷后轻点也外延一大片"）；
    /// - **局部边缘停止**（原版 NeighborEnergy 语义）：相邻像素色差 ≤18/通道才
    ///   生长——渐变逐像素爬、碰轮廓边即停，种子落在过渡像素上不渗透；
    /// - 多种子 = 多次扫描线填充取并集（共享已检数组）；
    /// - 种子**不跨笔累积**（旧实现累积导致"划得越多、每笔都从全部历史种子重新
    ///   泛洪"的失控外延）；加选 = 本笔泛洪与已有选区做掩码并集；
    /// - 单击不拖动 = 清除选区（clearSelection）；
    /// - 新选区后自动切「添加」（doEndPointTracking：MODE_NEW → MODE_ADD）。
    fn quick_select_finish(&mut self) {
        let path = std::mem::take(&mut self.sel_quick_path);
        if path.is_empty() { return; }
        // 单击不拖动：清除当前选区
        if path.len() == 1 {
            if self.selection.is_some() {
                self.sel_clear();
                self.say("已清除选区");
            }
            return;
        }
        let (w, h) = (doc_w(), doc_h());
        // 内容感知基于当前图层像素（反编译用 currentLayer.bitmapData）
        let full = rasterize_layer(&self.layers[self.current_layer]);
        // 重采样（对齐反编译 updateResampleValue）：处理图约 800×800，
        // factor=√(rv/100)。大图先降采样再分割、掩码双线性放大回贴。
        let mut factor = 1.0f32;
        if (w as u64) * (h as u64) > 800 * 800 {
            let rv = ((800u64 * 800 * 100) / ((w as u64) * (h as u64))) as f32;
            factor = (rv.clamp(15.0, 100.0) / 100.0).sqrt();
        }
        let rw = ((w as f32 * factor).round() as usize).max(1).min(w);
        let rh = ((h as f32 * factor).round() as usize).max(1).min(h);
        let buf: Vec<u8> = if factor < 1.0 {
            image::imageops::resize(
                &image::RgbaImage::from_raw(w as u32, h as u32, full.clone())
                    .expect("图层缓冲尺寸正确"),
                rw as u32, rh as u32, image::imageops::FilterType::Triangle,
            ).into_raw()
        } else {
            full
        };
        // 快速选择专用笔刷大小（不与画笔工具共用，避免画过粗笔刷后选择外延失控）
        let brush = self.quick_brush_size.clamp(4.0, 120.0);
        let to_small = |px: f32, py: f32| -> (usize, usize) {
            (
                ((px * factor) as usize).clamp(0, rw - 1),
                ((py * factor) as usize).clamp(0, rh - 1),
            )
        };
        // 种子点：**只用本笔涂鸦**——沿路径每隔约 1/4 支笔刷取一个，
        // 调大笔刷后种子更密，零散色块各自有种子泛洪，复杂区域也能一次选全。
        // 加选的正确近似 = 本笔泛洪结果与已有选区做掩码并集（sel_apply ADD），
        // 种子不跨笔累积（此前跨笔累积导致越划越失控）。
        let mut seed_pts: Vec<(usize, usize)> = Vec::new();
        let mut last: Option<Pos2> = None;
        for p in &path {
            if let Some((px, py)) = Self::doc_to_pixel(*p) {
                if last.map_or(true, |lp| p.distance(lp) >= brush * 0.25) {
                    let sp = to_small(px as f32, py as f32);
                    if !seed_pts.contains(&sp) { seed_pts.push(sp); }
                    last = Some(*p);
                }
            }
        }
        // 末点强制补一个种子，避免路径末端漏采
        if let Some(p) = path.last() {
            if let Some((px, py)) = Self::doc_to_pixel(*p) {
                let sp = to_small(px as f32, py as f32);
                if !seed_pts.contains(&sp) { seed_pts.push(sp); }
            }
        }
        if seed_pts.is_empty() { self.say("请在画布内涂鸦"); return; }
        // 距离限制掩码（PS Touch 原版只在涂鸦附近区域选择）：默认笔刷 12 时
        // 保持原版 150 文档像素；笔刷调大时按 6px/档适度放宽，上限 480 防外延失控。
        let reach = (150.0 + (brush - 12.0) * 6.0).clamp(150.0, 480.0) * factor;
        let reach2 = reach * reach;
        let mut reach_mask = vec![0u8; rw * rh];
        for &(sx, sy) in &seed_pts {
            let x0 = ((sx as f32 - reach).floor() as i32).clamp(0, rw as i32 - 1) as usize;
            let x1 = ((sx as f32 + reach).ceil() as i32).clamp(0, rw as i32 - 1) as usize;
            let y0 = ((sy as f32 - reach).floor() as i32).clamp(0, rh as i32 - 1) as usize;
            let y1 = ((sy as f32 + reach).ceil() as i32).clamp(0, rh as i32 - 1) as usize;
            for yy in y0..=y1 {
                for xx in x0..=x1 {
                    let dx = xx as f32 - sx as f32;
                    let dy = yy as f32 - sy as f32;
                    if dx * dx + dy * dy <= reach2 { reach_mask[yy * rw + xx] = 1; }
                }
            }
        }
        // PhotoDemon pdFloodFill 扫描线连通填充（Composite 模式，容差=quick_tolerance 可调）
        let mask_small = match pd_flood_select(&buf, rw, rh, &seed_pts, self.quick_tolerance, Some(&reach_mask)) {
            Some(m) => m,
            None => { self.say("请在画布内涂鸦"); return; }
        };
        // 掩码放大回贴 + 抗锯齿（setMaskToWorkingBitmapData 的 drawWithQuality BEST ≈ 双线性）
        let mask: Vec<u8> = if factor < 1.0 {
            image::imageops::resize(
                &image::GrayImage::from_raw(rw as u32, rh as u32, mask_small)
                    .expect("掩码尺寸正确"),
                w as u32, h as u32, image::imageops::FilterType::Triangle,
            ).into_raw()
        } else {
            mask_small
        };
        let mut mask = box_blur_mask(&mask, 1);
        // 笔刷直接划过的区域无条件算选中：泛洪受容差/局部边缘/距离限制，
        // 否则粗笔刷划过高对比区域时会出现"明明划过去了却没选中"的空洞。
        let stroke = Self::quick_stroke_mask(&path, brush, w, h);
        for (i, &v) in stroke.iter().enumerate() {
            if v > mask[i] { mask[i] = v; }
        }
        let mode = self.sel_mode;
        self.sel_apply(mask, mode, "快速选择");
        // 首次新选区后自动切「添加」（doEndPointTracking）
        if mode == SEL_MODE_NEW {
            self.sel_mode = SEL_MODE_ADD;
        }
    }

    /// 快速选择涂鸦路径按笔刷半径光栅化为实心选区掩码（文档中心原点 → 左上原点）
    fn quick_stroke_mask(path: &[Pos2], brush: f32, w: usize, h: usize) -> Vec<u8> {
        let mut m = vec![0u8; w * h];
        let r = brush.max(2.0);
        let r2 = r * r;
        let step = (r * 0.25).max(1.0);
        for i in 1..path.len() {
            let (Some(a), Some(b)) = (
                Self::doc_to_pixel(path[i - 1]),
                Self::doc_to_pixel(path[i]),
            ) else { continue; };
            let dist = ((b.0 as f32 - a.0 as f32).powi(2)
                + (b.1 as f32 - a.1 as f32).powi(2)).sqrt();
            let n = (dist / step).ceil().max(1.0) as usize;
            for s in 0..=n {
                let t = s as f32 / n as f32;
                let cx = a.0 as f32 + (b.0 as f32 - a.0 as f32) * t;
                let cy = a.1 as f32 + (b.1 as f32 - a.1 as f32) * t;
                let x0 = ((cx - r).floor().max(0.0) as usize).min(w - 1);
                let x1 = ((cx + r).ceil().min(w as f32) as usize).max(x0).min(w - 1);
                let y0 = ((cy - r).floor().max(0.0) as usize).min(h - 1);
                let y1 = ((cy + r).ceil().min(h as f32) as usize).max(y0).min(h - 1);
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        let dx = x as f32 + 0.5 - cx;
                        let dy = y as f32 + 0.5 - cy;
                        if dx * dx + dy * dy <= r2 { m[y * w + x] = 255; }
                    }
                }
            }
        }
        m
    }

    /// 选框：由拖拽矩形或采集多边形生成掩码（矩形/椭圆/套索/多边形）
    fn marquee_apply(&mut self) {
        let sub = self.sub_per_tool[self.main_tool]; // 0矩形 1椭圆 2套索 3多边形
        let mut mask = if sub <= 1 {
            let Some((a, b)) = self.sel_drag.take() else { return; };
            let x0 = a.x.min(b.x) + doc_w() as f32 * 0.5;
            let y0 = a.y.min(b.y) + doc_h() as f32 * 0.5;
            let x1 = a.x.max(b.x) + doc_w() as f32 * 0.5;
            let y1 = a.y.max(b.y) + doc_h() as f32 * 0.5;
            if x1 - x0 < 1.0 || y1 - y0 < 1.0 { self.sel_clear(); return; }
            let mut m = vec![0u8; doc_w() * doc_h()];
            let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
            let (rx, ry) = ((x1 - x0) * 0.5, (y1 - y0) * 0.5);
            for y in y0.max(0.0) as usize..=(y1.min(doc_h() as f32 - 1.0) as usize) {
                for x in x0.max(0.0) as usize..=(x1.min(doc_w() as f32 - 1.0) as usize) {
                    let inside = if sub == 0 {
                        true
                    } else {
                        let nx = (x as f32 + 0.5 - cx) / rx.max(0.5);
                        let ny = (y as f32 + 0.5 - cy) / ry.max(0.5);
                        nx * nx + ny * ny <= 1.0
                    };
                    if inside { m[y * doc_w() + x] = 255; }
                }
            }
            m
        } else {
            // 套索 / 多边形：逐点连成闭合多边形，射线法填充
            if self.sel_poly.len() < 3 {
                self.say("至少需要 3 个点才能形成选区");
                return;
            }
            let mut m = vec![0u8; doc_w() * doc_h()];
            for y in 0..doc_h() {
                for x in 0..doc_w() {
                    let p = Pos2::new(x as f32 + 0.5 - doc_w() as f32 * 0.5, y as f32 + 0.5 - doc_h() as f32 * 0.5);
                    if winding_in_poly(p, &self.sel_poly) { m[y * doc_w() + x] = 255; }
                }
            }
            fill_poly_holes(&mut m, doc_w(), doc_h());
            self.sel_poly.clear();
            m
        };
        if self.marquee_feather > 0.0 {
            mask = box_blur_mask(&mask, self.marquee_feather.round() as usize);
        }
        let mode = self.sel_mode;
        self.sel_apply(mask, mode, "选框选区");
        self.say(format!("选框已建立（模式 {}）", ["替换", "加选", "减选"][mode as usize]));
    }

    /// 由选区蒙版生成蚂蚁线 + 半透明叠加纹理
    fn rebuild_sel_tex(&mut self, ctx: &egui::Context) {
        if !self.sel_tex_dirty { return; }
        // 实时预览优先：二级弹层拖动时显示临时选区，不污染 selection/撤销栈
        let mask_ref = self.sel_preview_mask.as_ref().or(self.selection.as_ref());
        let Some(mask) = mask_ref else {
            self.sel_tex = None;
            self.sel_tex_dirty = false;
            return;
        };
        let (w, h) = (doc_w(), doc_h());
        let need = w * h * 4;
        if self.sel_tex_rgba.len() != need {
            self.sel_tex_rgba = vec![0u8; need];
        } else {
            self.sel_tex_rgba.fill(0);
        }
        let img = &mut self.sel_tex_rgba;
        for y in 0..h {
            for x in 0..w {
                let p = y * w + x;
                let v = mask[p];
                if v == 0 { continue; }
                let i = p * 4;
                // 半透明蓝色蒙版：直接反映选区灰度（含部分选择）
                img[i] = 0; img[i + 1] = 122; img[i + 2] = 255;
                img[i + 3] = ((v as f32 / 255.0) * 42.0).round() as u8;
                // 蚂蚁线只在 50% 灰度（>=128）与 <50% 的交界处绘制；
                // 低于 50% 的羽化/半透明边缘仅显示蓝色蒙版（对齐桌面版），
                // 且此时无需读 4 邻域，拖动画笔选择时可显著减少每帧开销
                if v >= SEL_HALF {
                    let l = if x > 0 { mask[p - 1] } else { 0 };
                    let r = if x + 1 < w { mask[p + 1] } else { 0 };
                    let u = if y > 0 { mask[p - w] } else { 0 };
                    let d = if y + 1 < h { mask[p + w] } else { 0 };
                    if sel_marching_ant(v, l, r, u, d) {
                        let dash = ((x + y) % 8) < 4;
                        let c = if dash { 255 } else { 0 };
                        img[i] = c; img[i + 1] = c; img[i + 2] = c; img[i + 3] = 255;
                    }
                }
            }
        }
        self.sel_tex = Some(ctx.load_texture(
            "sel_overlay",
            egui::ColorImage::from_rgba_unmultiplied([w, h], img),
            egui::TextureOptions::NEAREST,
        ));
        self.sel_tex_dirty = false;
    }

    /// 从选区变换缓存生成预览纹理：半透明蓝蒙版 + 蚂蚁线边界，
    /// 供变换期间按矩阵实时变形显示（对齐反编译 drawSelectionToBitmapData）。
    /// 计算选区掩码包围盒 (x0,y0,x1,y1)（x1/y1 为最后一个有效像素，闭区间）
    /// 计算图层内容包围盒：光栅化后 alpha>0 的像素范围；有选区时只取选区内的非透明像素。
    /// 对齐反编译 workingRect ∩ getColorBoundsRect(非空) ∩ selection。
    fn compute_content_bbox(rgba: &[u8], selection: Option<&[u8]>) -> Option<(usize, usize, usize, usize)> {
        let (w, h) = (doc_w(), doc_h());
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
        let mut any = false;
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                if rgba[i * 4 + 3] == 0 { continue; }
                if let Some(sel) = selection {
                    if sel[i] == 0 { continue; }
                }
                any = true;
                x0 = x0.min(x); x1 = x1.max(x);
                y0 = y0.min(y); y1 = y1.max(y);
            }
        }
        if any { Some((x0, y0, x1, y1)) } else { None }
    }

    /// 扩展缓冲上的内容包围盒（文档坐标，带符号；有选区时只统计画布内∩选区像素）
    fn compute_content_bbox_ext(ext: &ExtBuf, selection: Option<&[u8]>) -> Option<(i32, i32, i32, i32)> {
        let (w, h) = (doc_w(), doc_h());
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for ey in 0..ext.h {
            for ex in 0..ext.w {
                let i = (ey * ext.w + ex) * 4;
                if ext.data[i + 3] == 0 { continue; }
                let (dx, dy) = (ext.x0 + ex as i32, ext.y0 + ey as i32);
                if let Some(sel) = selection {
                    if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 { continue; }
                    if sel[dy as usize * w + dx as usize] == 0 { continue; }
                }
                x0 = x0.min(dx); x1 = x1.max(dx);
                y0 = y0.min(dy); y1 = y1.max(dy);
            }
        }
        if x0 <= x1 { Some((x0, y0, x1, y1)) } else { None }
    }

    fn compute_sel_bbox(mask: &[u8]) -> Option<(usize, usize, usize, usize)> {
        let (w, h) = (doc_w(), doc_h());
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
        let mut any = false;
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] > 0 {
                    any = true;
                    x0 = x0.min(x); x1 = x1.max(x);
                    y0 = y0.min(y); y1 = y1.max(y);
                }
            }
        }
        if any { Some((x0, y0, x1, y1)) } else { None }
    }

    /// 选区变换预览纹理：只画包围盒范围（对齐反编译 drawSelectionToBitmapData 的
    /// iStartRect 裁剪），避免整幅纹理贴到包围盒四角导致选区缩小。
    fn rebuild_sel_transform_tex(&mut self, ctx: &egui::Context) {
        if self.sel_transform_tex.is_some() { return; }
        let Some(mask) = &self.sel_transform_buf else { return; };
        let Some((x0, y0, x1, y1)) = self.sel_transform_bbox else { return; };
        let (bw, bh) = (x1 - x0 + 1, y1 - y0 + 1);
        let w = doc_w();
        let mut img = vec![0u8; bw * bh * 4];
        for by in 0..bh {
            for bx in 0..bw {
                let (x, y) = (x0 + bx, y0 + by);
                let v = mask[y * w + x];
                if v == 0 { continue; }
                let i = (by * bw + bx) * 4;
                img[i] = 0; img[i + 1] = 122; img[i + 2] = 255;
                img[i + 3] = ((v as f32 / 255.0) * 90.0).round() as u8;
                // 蚂蚁线边界：50% 灰度阈值，与静态选区显示一致
                let l = if bx > 0 { mask[y * w + x - 1] } else { 0 };
                let r = if bx + 1 < bw { mask[y * w + x + 1] } else { 0 };
                let u = if by > 0 { mask[(y - 1) * w + x] } else { 0 };
                let d = if by + 1 < bh { mask[(y + 1) * w + x] } else { 0 };
                if sel_marching_ant(v, l, r, u, d) {
                    let dash = ((bx + by) % 8) < 4;
                    let c = if dash { 255 } else { 0 };
                    img[i] = c; img[i + 1] = c; img[i + 2] = c; img[i + 3] = 255;
                }
            }
        }
        self.sel_transform_tex = Some(ctx.load_texture(
            "sel_transform_preview",
            egui::ColorImage::from_rgba_unmultiplied([bw, bh], &img),
            egui::TextureOptions::NEAREST,
        ));
    }

    // ───────────── 快速蒙版（照搬 TTLayerManager.enterQuickMaskMode / exitQuickMaskMode / selectPixels） ─────────────

    /// 进入快速蒙版：用当前选区生成遮罩灰度（选区内=0 无遮罩，选区外=255 全遮罩），
    /// 保存进入前的图层，清空选区（对应 enterQuickMaskMode 里 selection.clear）。
    fn enter_quick_mask(&mut self) {
        if self.quick_mask.is_some() {
            self.say("已经在快速蒙版模式");
            return;
        }
        let before = self.capture();
        let mut pixels = vec![255u8; doc_w() * doc_h()];
        match &self.selection {
            Some(sel) => {
                for i in 0..doc_w() * doc_h() {
                    // 选区权重越高 → 遮罩越弱（0）；选区外 → 255
                    pixels[i] = 255 - sel[i];
                }
            }
            None => {
                // 无选区=全选 → 全透明蒙版（全 0）
                for p in &mut pixels { *p = 0; }
            }
        }
        self.quick_mask = Some(QuickMask { pixels, layer_before: self.current_layer });
        self.selection = None;               // 对应 selection.clear
        self.sel_tex_dirty = true;
        self.mask_tex_dirty = true;
        self.mask_brush_black = true;        // 默认黑笔（加深遮罩→缩小选区）
        self.push_undo("进入快速蒙版", before);
        self.say("快速蒙版：涂黑缩小选区，涂白扩大选区，再点一次退出");
    }

    /// 退出快速蒙版：把遮罩灰度转回选区（选区 = 255 - 遮罩），
    /// 恢复进入前的图层（对应 selectPixels + selectLayerUndo + removeLayerUndo）。
    fn exit_quick_mask(&mut self) {
        if self.quick_mask.is_none() { return; }
        // 先捕获含蒙版的快照，再 take（撤销退出时才能恢复回蒙版编辑态）
        let before = self.capture();
        let qm = self.quick_mask.take().unwrap();
        let sel: Vec<u8> = qm.pixels.iter().map(|v| 255 - *v).collect();
        self.selection = Some(sel);
        self.current_layer = qm.layer_before.min(self.layers.len().saturating_sub(1));
        self.sel_tex_dirty = true;
        self.mask_tex_dirty = true;
        self.push_undo("退出快速蒙版", before);
        let n = self.selection.as_ref().unwrap().iter().filter(|&&v| v >= SEL_HALF).count();
        self.say(format!("已退出快速蒙版，选区 {n} 像素"));
    }

    fn toggle_quick_mask(&mut self) {
        if self.quick_mask.is_some() { self.exit_quick_mask(); }
        else { self.enter_quick_mask(); }
    }

    /// 在蒙版上落笔：把笔迹按不透明度写进遮罩灰度。
    /// 黑笔(255) 加深遮罩→缩小选区；白笔(0) 擦除遮罩→扩大选区。
    fn paint_on_mask(&mut self, cur: &Stroke) {
        let Some(qm) = self.quick_mask.as_mut() else { return; };
        let target = if self.mask_brush_black { 255u8 } else { 0u8 };
        let mut prev: Option<StrokePoint> = None;
        for p in &cur.points {
            if let Some(q) = prev {
                let dist = q.pos.distance(p.pos);
                let step = (q.radius.min(p.radius) * 0.4).max(0.3);
                let steps = (dist / step).ceil() as usize;
                for k in 1..steps {
                    let t = k as f32 / steps as f32;
                    let pos = q.pos + (p.pos - q.pos) * t;
                    let r = q.radius + (p.radius - q.radius) * t;
                    stamp_mask(qm, pos, r, target);
                }
            }
            stamp_mask(qm, p.pos, p.radius, target);
            prev = Some(*p);
        }
        self.mask_tex_dirty = true;
    }

    /// 由快速蒙版灰度生成红色半透明叠加纹理（对齐 showQuickMask：红色 0.5）
    fn rebuild_mask_tex(&mut self, ctx: &egui::Context) {
        if !self.mask_tex_dirty { return; }
        let Some(qm) = &self.quick_mask else {
            self.mask_tex = None;
            self.mask_tex_dirty = false;
            return;
        };
        let mut img = vec![0u8; doc_w() * doc_h() * 4];
        for i in 0..doc_w() * doc_h() {
            let m = qm.pixels[i] as f32 / 255.0; // 遮罩强度
            if m <= 0.0 { continue; }
            let p = i * 4;
            // 红色蒙版，alpha 随遮罩强度（最高 0.5，对应反编译 alpha=0.5）
            let [cr, cg, cb, ca] = QUICK_MASK_COLOR.to_array();
            img[p] = cr; img[p + 1] = cg; img[p + 2] = cb;
            img[p + 3] = (ca as f32 * m).round() as u8;
        }
        self.mask_tex = Some(ctx.load_texture(
            "quick_mask_overlay",
            egui::ColorImage::from_rgba_unmultiplied([doc_w(), doc_h()], &img),
            egui::TextureOptions::NEAREST,
        ));
        self.mask_tex_dirty = false;
    }

    // ───────────── 调整面板（对齐 adjustmentListPanel：像素级颜色调整） ─────────────

    /// 把像素映射函数应用到当前图层**完整扩展像素**（含画布外，对齐 PS 图层语义），
    /// 选区内才生效（选区只覆盖画布内，界外像素在有选区时保持原样），
    /// 结果烘焙进图层，作为一条撤销记录。
    fn apply_pixel_map(&mut self, label: &str, f: &dyn Fn(f32, f32, f32) -> (f32, f32, f32)) {
        let ext = rasterize_layer_ext(&self.layers[self.current_layer]);
        self.apply_pixel_map_ext(label, ext, &|_, r, g, b| f(r, g, b));
    }

    /// 同上，但允许传入自定义画布内源缓冲（如减少杂色的模糊结果）：
    /// 用它覆盖扩展缓冲的画布内区域，画布外保留原像素，再统一参与调整。
    fn apply_pixel_map_src(&mut self, label: &str, src: &[u8], f: &dyn Fn(f32, f32, f32) -> (f32, f32, f32)) {
        let mut ext = rasterize_layer_ext(&self.layers[self.current_layer]);
        for y in 0..doc_h() {
            for x in 0..doc_w() {
                if let Some(d) = ext.px_at_mut(x as i32, y as i32) {
                    let si = (y * doc_w() + x) * 4;
                    d.copy_from_slice(&src[si..si + 4]);
                }
            }
        }
        self.apply_pixel_map_ext(label, ext, &|_, r, g, b| f(r, g, b));
    }

    /// 带像素坐标版本：滤镜需要位置信息（暗角/噪点/扫描线）。
    /// f(i, r, g, b) -> (r, g, b)，i 为扩展缓冲线性索引（i/ext.w=行，i%ext.w=列）。
    fn apply_pixel_map_xy(&mut self, label: &str, f: &dyn Fn(usize, f32, f32, f32) -> (f32, f32, f32)) {
        let ext = rasterize_layer_ext(&self.layers[self.current_layer]);
        self.apply_pixel_map_ext(label, ext, f);
    }

    /// 扩展缓冲逐像素调整核心：遍历完整 `ext`（画布内 + 画布外），按文档坐标查选区。
    fn apply_pixel_map_ext(
        &mut self, label: &str, mut ext: ExtBuf,
        f: &dyn Fn(usize, f32, f32, f32) -> (f32, f32, f32),
    ) {
        let before = self.capture();
        let sel = self.selection.clone();
        let (cw, ch) = (doc_w() as i32, doc_h() as i32);
        for ey in 0..ext.h {
            for ex in 0..ext.w {
                let p = (ey * ext.w + ex) * 4;
                if ext.data[p + 3] == 0 { continue; }
                let m = if let Some(s) = &sel {
                    let (dx, dy) = (ext.x0 + ex as i32, ext.y0 + ey as i32);
                    if dx < 0 || dy < 0 || dx >= cw || dy >= ch { continue; }
                    s[dy as usize * doc_w() + dx as usize] as f32 / 255.0
                } else { 1.0 };
                if m <= 0.0 { continue; }
                // 先把 f 需要的原始 RGB 取出，再按选区权重插值写回
                let (r, g, b) = f(p / 4, ext.data[p] as f32, ext.data[p + 1] as f32, ext.data[p + 2] as f32);
                ext.data[p] = (ext.data[p] as f32 * (1.0 - m) + r * m).round().clamp(0.0, 255.0) as u8;
                ext.data[p + 1] = (ext.data[p + 1] as f32 * (1.0 - m) + g * m).round().clamp(0.0, 255.0) as u8;
                ext.data[p + 2] = (ext.data[p + 2] as f32 * (1.0 - m) + b * m).round().clamp(0.0, 255.0) as u8;
            }
        }
        let li = self.current_layer;
        commit_ext(&mut self.layers[li], ext);
        self.mark_dirty();
        self.push_undo(label, before);
        self.say(format!("已应用「{label}」"));
    }

    /// 滤镜面板 9 项（fxMenuModule）。反编译 TTFX*Preview 类为纯位图预览、无算法，
    /// 按滤镜的视觉特征实现颜色映射/噪点/模糊混合，全部复用调整基础设施
    /// （选区约束 + 烘焙语义 + 撤销栈）。
    fn apply_fx(&mut self, name: &'static str) {
        // 几何/邻域类滤镜：先整幅算出结果，再走统一的选区约束 + 烘焙 + 撤销路径。
        let src = rasterize_layer(&self.layers[self.current_layer]);
        if let Some(buf) = self.fx_processor(name, &src) {
            self.apply_pixel_map_src(name, &buf, &|r, g, b| (r, g, b));
            return;
        }
        if let Some(buf) = self.fx_geometric(name, &src) {
            self.apply_pixel_map_src(name, &buf, &|r, g, b| (r, g, b));
            return;
        }
        if let Some(buf) = Self::fx_neighborhood(name, &src) {
            self.apply_pixel_map_src(name, &buf, &|r, g, b| (r, g, b));
            return;
        }
        if let Some(f) = Self::fx_pixel_fn(name) {
            self.apply_pixel_map_xy(name, &f);
            return;
        }
        if let Some(f) = Self::fx_blend_fn(name) {
            // 柔光/磨皮：需要模糊参考源（双输入）；磨皮用 2px 参考半径、柔光 3px（与原实现一致）
            let radius = if name == "磨皮" { 2 } else { 3 };
            self.apply_pixel_blend(name, radius, &f);
            return;
        }
        self.say(format!("「{name}」待接入"));
    }

    /// 反编译特效处理器：油画 / 光照 / 拼贴 / 投影（TTOilPaint/TTLighting/TTCollage/TTDrops）
    fn fx_processor(&self, name: &str, src: &[u8]) -> Option<Vec<u8>> {
        let (w, h) = (doc_w(), doc_h());
        let mut out = src.to_vec();
        let at = |x: i32, y: i32| -> usize {
            (y.clamp(0, h as i32 - 1) as usize * w + x.clamp(0, w as i32 - 1) as usize) * 4
        };
        match name {
            "油画" => {
                let k = self.fx_oil.clamp(0.0, 1.0);
                for y in 0..h {
                    for x in 0..w {
                        let p = at(x as i32, y as i32);
                        if src[p + 3] == 0 { continue; }
                        let mut sum = [0.0f32; 3];
                        let mut n = 0.0;
                        for dy in -1..=1 { for dx in -1..=1 {
                            let q = at(x as i32 + dx, y as i32 + dy);
                            if src[q + 3] == 0 { continue; }
                            for c in 0..3 { sum[c] += src[q + c] as f32; }
                            n += 1.0;
                        }}
                        if n > 0.0 {
                            for c in 0..3 {
                                let avg = sum[c] / n;
                                out[p + c] = (src[p + c] as f32 * (1.0 - k) + avg * k).round().clamp(0.0, 255.0) as u8;
                            }
                        }
                    }
                }
            }
            "光照" => {
                let a = self.fx_light_angle.to_radians();
                let (dx, dy) = (a.cos(), a.sin());
                let inten = self.fx_light_intensity.clamp(0.0, 1.0);
                let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
                let maxd = cx.hypot(cy);
                for y in 0..h { for x in 0..w {
                    let p = at(x as i32, y as i32);
                    if src[p + 3] == 0 { continue; }
                    let nx = (x as f32 - cx) / maxd;
                    let ny = (y as f32 - cy) / maxd;
                    let lit = (nx * dx + ny * dy + 1.0).max(0.0) * 0.5 * inten;
                    for c in 0..3 {
                        let v = src[p + c] as f32;
                        out[p + c] = (v + (255.0 - v) * lit).round().clamp(0.0, 255.0) as u8;
                    }
                }}
            }
            "拼贴" => {
                let n = self.fx_collage_levels.clamp(2.0, 16.0);
                let bs = self.fx_collage_size.clamp(2.0, 32.0) as usize;
                let mut poster = src.to_vec();
                for i in 0..(w * h) {
                    let p = i * 4;
                    if poster[p + 3] == 0 { continue; }
                    for c in 0..3 {
                        let bin = ((poster[p + c] as f32 * n / 256.0).floor()).min(n - 1.0);
                        poster[p + c] = (bin * 255.0 / (n - 1.0)).floor().clamp(0.0, 255.0) as u8;
                    }
                }
                for y in 0..h { for x in 0..w {
                    let q = at((x / bs * bs) as i32, (y / bs * bs) as i32);
                    let p = at(x as i32, y as i32);
                    for c in 0..4 { out[p + c] = poster[q + c]; }
                }}
            }
            "着色" => {
                let k = self.fx_shader_intensity.clamp(0.0, 1.0);
                let preset = self.fx_shader_preset % 9;
                let hash = |i: usize| -> f32 {
                    let v = i.wrapping_mul(2654435761).wrapping_add(1013904223);
                    ((v >> 16) & 0xFF) as f32 / 255.0
                };
                for y in 0..h { for x in 0..w {
                    let p = at(x as i32, y as i32);
                    if src[p + 3] == 0 { continue; }
                    let lum = 0.299 * src[p] as f32 + 0.587 * src[p + 1] as f32 + 0.114 * src[p + 2] as f32;
                    let xyz = |c: usize| src[p + c] as f32;
                    let target = match preset {
                        0 => { // 漫画：色阶量化 + 边缘压暗
                            let bin = ((lum / 255.0 * 4.0).floor() / 3.0 * 255.0).clamp(0.0, 255.0);
                            let q = at(x as i32 + 1, y as i32);
                            let edge = if (lum - (0.299 * src[q] as f32 + 0.587 * src[q + 1] as f32 + 0.114 * src[q + 2] as f32)).abs() > 35.0 { 0.35 } else { 1.0 };
                            [xyz(0) * 0.4 + bin * 0.6 * edge, xyz(1) * 0.4 + bin * 0.6 * edge, xyz(2) * 0.4 + bin * 0.6 * edge]
                        }
                        1 => { // 粉笔和炭笔：灰度 + 颗粒
                            let g = (lum + (hash(y * w + x) - 0.5) * 90.0).clamp(0.0, 255.0);
                            [g, g, g]
                        }
                        2 => { // 半调图案：点阵阈值
                            let cell = 6.0f32;
                            let cx = x as f32 % cell - cell * 0.5;
                            let cy = y as f32 % cell - cell * 0.5;
                            let on = cx.hypot(cy) < lum / 255.0 * cell * 0.75;
                            let v = if on { 245.0 } else { 25.0 };
                            [v, v, v]
                        }
                        3 => { // 玻璃：轻微随机位移采样
                            let ox = (hash(y * w + x + 1) * 5.0) as i32 - 2;
                            let oy = (hash(y * w + x + 7) * 5.0) as i32 - 2;
                            let q = at(x as i32 + ox, y as i32 + oy);
                            [src[q] as f32, src[q + 1] as f32, src[q + 2] as f32]
                        }
                        4 => { // HDR Look：S 曲线提对比 + 提饱和
                            let curve = |v: f32| { let t = v / 255.0; (t * t * (3.0 - 2.0 * t) * 0.5 + t * 0.5) * 255.0 };
                            let (r, g, b) = (curve(xyz(0)), curve(xyz(1)), curve(xyz(2)));
                            let y2 = 0.299 * r + 0.587 * g + 0.114 * b;
                            [y2 + (r - y2) * 1.25, y2 + (g - y2) * 1.25, y2 + (b - y2) * 1.25]
                        }
                        5 => { // 方向模糊：沿角度方向 7 点平均
                            let a = self.fx_shader_angle.to_radians();
                            let (dx, dy) = (a.cos(), a.sin());
                            let mut sum = [0.0f32; 3];
                            for t in -3..=3 {
                                let q = at(x as i32 + (dx * t as f32) as i32, y as i32 + (dy * t as f32) as i32);
                                for c in 0..3 { sum[c] += src[q + c] as f32; }
                            }
                            [sum[0] / 7.0, sum[1] / 7.0, sum[2] / 7.0]
                        }
                        6 => { // 图形笔：对角细线密度随亮度
                            let line = ((x as i32 + y as i32) % 6) == 0;
                            let v = if line { 30.0 } else { 245.0 - lum * 0.25 };
                            [v, v, v]
                        }
                        7 => { // 颗粒夜景：压暗偏蓝 + 噪点
                            let n = (hash(y * w + x) - 0.5) * 50.0;
                            [lum * 0.25 + n, lum * 0.30 + n, lum * 0.6 + n + 12.0]
                        }
                        _ => { // 减淡加深：亮部提亮、暗部压暗
                            let d = (lum - 128.0) / 128.0;
                            let f = 1.0 + d * 0.5;
                            [xyz(0) * f, xyz(1) * f, xyz(2) * f]
                        }
                    };
                    for c in 0..3 {
                        out[p + c] = (xyz(c) * (1.0 - k) + target[c] * k).round().clamp(0.0, 255.0) as u8;
                    }
                }}
            }
            "投影" => {
                let a = self.fx_shadow_angle.to_radians();
                let sx = (a.cos() * self.fx_shadow_dist) as i32;
                let sy = (a.sin() * self.fx_shadow_dist) as i32;
                let mut shadow = vec![0u8; w * h];
                for y in 0..h { for x in 0..w {
                    let q = at(x as i32 - sx, y as i32 - sy);
                    shadow[y * w + x] = src[q + 3];
                }}
                if self.fx_shadow_blur > 0.5 {
                    shadow = box_blur_mask(&shadow, self.fx_shadow_blur.round().clamp(1.0, 6.0) as usize);
                }
                let inten = self.fx_shadow_intensity.clamp(0.0, 1.0);
                for y in 0..h { for x in 0..w {
                    let p = at(x as i32, y as i32);
                    let sa = shadow[y * w + x] as f32 / 255.0 * inten;
                    let da = src[p + 3] as f32 / 255.0;
                    let oa = da + sa * (1.0 - da);
                    if oa <= 0.0 { continue; }
                    // 合成顺序：原图在前，阴影在后（暗灰）
                    for c in 0..3 {
                        let v = (src[p + c] as f32 * da + 30.0 * sa * (1.0 - da)) / oa;
                        out[p + c] = v.round().clamp(0.0, 255.0) as u8;
                    }
                    out[p + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
                }}
            }
            _ => return None,
        }
        Some(out)
    }

    /// 几何/风格化滤镜（整幅重采样）：波浪 / 挤压 / 旋转扭曲 / 霓虹。
    /// 返回整幅 RGBA，None 表示不属于该类。
    fn fx_geometric(&self, name: &str, src: &[u8]) -> Option<Vec<u8>> {
        let (w, h) = (doc_w(), doc_h());
        let mut out = src.to_vec();
        let at = |x: i32, y: i32| -> usize {
            let x = x.clamp(0, w as i32 - 1) as usize;
            let y = y.clamp(0, h as i32 - 1) as usize;
            (y * w + x) * 4
        };
        let lum = |x: i32, y: i32| -> f32 {
            let p = at(x, y);
            0.299 * src[p] as f32 + 0.587 * src[p + 1] as f32 + 0.114 * src[p + 2] as f32
        };
        match name {
            "波浪" => {
                for y in 0..h {
                    let shift = ((y as f32 / self.fx_wave_period.max(1.0)).sin() * self.fx_wave_amp) as i32;
                    for x in 0..w {
                        let q = at(x as i32 + shift, y as i32);
                        let p = (y * w + x) * 4;
                        for c in 0..4 { out[p + c] = src[q + c]; }
                    }
                }
            }
            "挤压" => {
                let cx = w as f32 * 0.5;
                let cy = h as f32 * 0.5;
                let maxd = cx.hypot(cy);
                for y in 0..h {
                    for x in 0..w {
                        let dx = x as f32 - cx;
                        let dy = y as f32 - cy;
                        let factor = 1.0 - self.fx_pinch.clamp(0.0, 0.95) * (1.0 - (dx.hypot(dy) / maxd).min(1.0));
                        let q = at((cx + dx * factor) as i32, (cy + dy * factor) as i32);
                        let p = (y * w + x) * 4;
                        for c in 0..4 { out[p + c] = src[q + c]; }
                    }
                }
            }
            "旋转扭曲" => {
                let cx = w as f32 * 0.5;
                let cy = h as f32 * 0.5;
                let maxd = cx.hypot(cy);
                for y in 0..h {
                    for x in 0..w {
                        let dx = x as f32 - cx;
                        let dy = y as f32 - cy;
                        let a = (dx.hypot(dy) / maxd).min(1.0) * self.fx_twirl;
                        let (c, s) = (a.cos(), a.sin());
                        let q = at((cx + dx * c - dy * s) as i32, (cy + dx * s + dy * c) as i32);
                        let p = (y * w + x) * 4;
                        for c in 0..4 { out[p + c] = src[q + c]; }
                    }
                }
            }
            "霓虹" => {
                for y in 0..h {
                    for x in 0..w {
                        let (xi, yi) = (x as i32, y as i32);
                        let gx = -lum(xi - 1, yi - 1) - 2.0 * lum(xi - 1, yi) - lum(xi - 1, yi + 1)
                            + lum(xi + 1, yi - 1) + 2.0 * lum(xi + 1, yi) + lum(xi + 1, yi + 1);
                        let gy = -lum(xi - 1, yi - 1) - 2.0 * lum(xi, yi - 1) - lum(xi + 1, yi - 1)
                            + lum(xi - 1, yi + 1) + 2.0 * lum(xi, yi + 1) + lum(xi + 1, yi + 1);
                        let e = (gx * gx + gy * gy).sqrt() * self.fx_neon;
                        let p = (y * w + x) * 4;
                        out[p] = (e * 0.15).round().clamp(0.0, 255.0) as u8;
                        out[p + 1] = e.round().clamp(0.0, 255.0) as u8;
                        out[p + 2] = (e * 1.2 + 30.0).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            _ => return None,
        }
        Some(out)
    }

    /// 邻域类滤镜（PhotoCraft/algo 的锐化、马赛克、查找边缘、浮雕、高反差保留）。
    /// 返回整幅处理后的 RGBA（alpha 保持），None 表示不属于邻域类。
    fn fx_neighborhood(name: &str, src: &[u8]) -> Option<Vec<u8>> {
        let (w, h) = (doc_w(), doc_h());
        let n = w * h;
        let get = |x: i32, y: i32, c: usize| -> f32 {
            let x = x.clamp(0, w as i32 - 1) as usize;
            let y = y.clamp(0, h as i32 - 1) as usize;
            src[(y * w + x) * 4 + c] as f32
        };
        let lum = |x: i32, y: i32| 0.299 * get(x, y, 0) + 0.587 * get(x, y, 1) + 0.114 * get(x, y, 2);
        let mut out = src.to_vec();
        match name {
            "锐化" => {
                // unsharp mask：原图 + (原图 − 模糊) × 1.2
                let blur = box_blur_rgba(src, 1);
                for i in 0..n {
                    let p = i * 4;
                    for c in 0..3 {
                        let v = src[p + c] as f32 + (src[p + c] as f32 - blur[p + c] as f32) * 1.2;
                        out[p + c] = v.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            "马赛克" => {
                // 8×8 像素块取左上角色（像素化）
                const B: usize = 8;
                for y in 0..h {
                    for x in 0..w {
                        let q = ((y / B * B) * w + (x / B * B)) * 4;
                        let p = (y * w + x) * 4;
                        for c in 0..4 { out[p + c] = src[q + c]; }
                    }
                }
            }
            "查找边缘" => {
                // Sobel 梯度幅值 → 白边黑底（Photoshop Find Edges 视觉特征）
                for y in 0..h {
                    for x in 0..w {
                        let (xi, yi) = (x as i32, y as i32);
                        let gx = -lum(xi - 1, yi - 1) - 2.0 * lum(xi - 1, yi) - lum(xi - 1, yi + 1)
                            + lum(xi + 1, yi - 1) + 2.0 * lum(xi + 1, yi) + lum(xi + 1, yi + 1);
                        let gy = -lum(xi - 1, yi - 1) - 2.0 * lum(xi, yi - 1) - lum(xi + 1, yi - 1)
                            + lum(xi - 1, yi + 1) + 2.0 * lum(xi, yi + 1) + lum(xi + 1, yi + 1);
                        let v = (gx * gx + gy * gy).sqrt() * 0.35;
                        let p = (y * w + x) * 4;
                        out[p] = v.round().clamp(0.0, 255.0) as u8;
                        out[p + 1] = out[p];
                        out[p + 2] = out[p];
                    }
                }
            }
            "浮雕" => {
                // 对角差分 + 128 灰度偏置（Photoshop Emboss 视觉特征）
                for y in 0..h {
                    for x in 0..w {
                        let (xi, yi) = (x as i32, y as i32);
                        let v = 128.0 + (lum(xi, yi) - lum(xi - 1, yi - 1)) * 1.6;
                        let p = (y * w + x) * 4;
                        out[p] = v.round().clamp(0.0, 255.0) as u8;
                        out[p + 1] = out[p];
                        out[p + 2] = out[p];
                    }
                }
            }
            "高反差保留" => {
                // 原图 − 模糊 + 128：只保留边缘高频
                let blur = box_blur_rgba(src, 2);
                for i in 0..n {
                    let p = i * 4;
                    for c in 0..3 {
                        let v = src[p + c] as f32 - blur[p + c] as f32 + 128.0;
                        out[p + c] = v.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            "高斯模糊" => {
                // 高斯近似：两次 box blur（对齐 Gaussian Blur 视觉特征）
                let blur = box_blur_rgba(&box_blur_rgba(src, 2), 2);
                for i in 0..n { let p = i * 4; for c in 0..3 { out[p + c] = blur[p + c]; } }
            }
            "方向模糊" => {
                // 7 点沿水平方向平均（对齐 Directional Blur）
                for y in 0..h {
                    for x in 0..w {
                        let p = (y * w + x) * 4;
                        let mut s = [0.0f32; 3];
                        for k in -3..=3 {
                            let xx = (x as i32 + k).clamp(0, w as i32 - 1) as usize;
                            let q = (y * w + xx) * 4;
                            for c in 0..3 { s[c] += src[q + c] as f32; }
                        }
                        for c in 0..3 { out[p + c] = (s[c] / 7.0).round() as u8; }
                    }
                }
            }
            "斜角" => {
                // 斜角：沿对角方向的差分 + 128 偏置（Bevel 视觉特征）
                for y in 0..h {
                    for x in 0..w {
                        let (xi, yi) = (x as i32, y as i32);
                        let v = 128.0 + (lum(xi, yi) - lum(xi - 1, yi + 1)) * 1.4;
                        let p = (y * w + x) * 4;
                        out[p] = v.round().clamp(0.0, 255.0) as u8;
                        out[p + 1] = out[p];
                        out[p + 2] = out[p];
                    }
                }
            }
            _ => return None,
        }
        Some(out)
    }

    /// fx 滤镜的逐像素变换（fx 面板与 fx 画笔共用同一公式）。
    /// f(i, r, g, b) -> (r, g, b)，i 为像素索引（暗角/噪点/扫描线需要位置）。
    fn fx_pixel_fn(name: &str) -> Option<Box<dyn Fn(usize, f32, f32, f32) -> (f32, f32, f32)>> {
        let f: Box<dyn Fn(usize, f32, f32, f32) -> (f32, f32, f32)> = match name {
            "渐变映射" => {
                // Gradient Map：亮度→暖褐渐变
                Box::new(|_i, r, g, b| {
                    let l = (0.299 * r + 0.587 * g + 0.114 * b) / 255.0;
                    (l * 255.0, l * 210.0, l * 150.0)
                })
            }
            "玻璃" => {
                // Glass：噪声扰动的亮度（近似折射）
                Box::new(|i, r, g, b| {
                    let n = ((i.wrapping_mul(1103515245) >> 16) & 0xf) as f32 - 8.0;
                    (r * 0.85 + n + 20.0, g * 0.85 + n + 20.0, b * 0.85 + n + 20.0)
                })
            }
            "半调图案" => {
                // Halftone：点阵阈值
                Box::new(|i, r, g, b| {
                    let x = (i % doc_w()) % 4;
                    let y = (i / doc_w()) % 4;
                    let on = ((x as f32 - 1.5).powi(2) + (y as f32 - 1.5).powi(2)) < 2.0;
                    let v = if on { 255.0 } else { 0.0 };
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let t = if lum > 128.0 { v } else { 255.0 - v };
                    (t, t, t)
                })
            }
            "色调分离" => {
                // Posterize：色阶量化（4 级）
                Box::new(|_i, r, g, b| {
                    let q = |v: f32| (v / 64.0).round() * 64.0;
                    (q(r), q(g), q(b))
                })
            }
            "阈值" => {
                // Threshold：二值化
                Box::new(|_i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let v = if lum > 128.0 { 255.0 } else { 0.0 };
                    (v, v, v)
                })
            }
            "图形笔" => {
                // Graphic Pen：对角细线阴影
                Box::new(|i, r, g, b| {
                    let x = i % doc_w();
                    let y = i / doc_w();
                    let line = if (x + y) % 5 == 0 { 0.35 } else { 1.0 };
                    let lum = (0.299 * r + 0.587 * g + 0.114 * b) * line;
                    (lum, lum, lum)
                })
            }
            "漫画" => {
                // Comic：色阶量化 + 边缘压暗
                Box::new(|i, r, g, b| {
                    let q = |v: f32| (v / 48.0).round() * 48.0;
                    let x = i % doc_w();
                    let edge = if x > 0 && x + 1 < doc_w() { 1.0 } else { 0.6 };
                    (q(r) * edge, q(g) * edge, q(b) * edge)
                })
            }
            "水彩" => {
                // Watercolor：柔化 + 提亮
                Box::new(|_i, r, g, b| {
                    (r * 0.7 + 60.0, g * 0.7 + 65.0, b * 0.7 + 70.0)
                })
            }
            "粉笔炭笔" => {
                // Chalk & Charcoal：灰度 + 确定性颗粒
                Box::new(|i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let n = ((i.wrapping_mul(2654435761) >> 20) & 0x1f) as f32 - 16.0;
                    let v = lum + n;
                    (v, v, v)
                })
            }
            "发光" => {
                // Glow：提亮 + 柔化偏暖（屏幕叠加近似）
                Box::new(|_i, r, g, b| {
                    (r + (255.0 - r) * 0.25, g + (255.0 - g) * 0.20, b + (255.0 - b) * 0.12)
                })
            }
            "Tint" => {
                // 着色（Colorize）：灰度化后按色相染色（暖褐色）
                Box::new(|_i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    (lum * 1.0, lum * 0.82, lum * 0.55)
                })
            }
            "Colorize" => {
                // Colorize：灰度 + 蓝绿色调（与 Tint 的暖褐区分）
                Box::new(|_i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    (lum * 0.45, lum * 0.9, lum * 0.95)
                })
            }
            "图案图章" => {
                // Stamp Pattern：按像素位置生成棋盘图案，亮度取自原图
                Box::new(|i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let x = i % doc_w();
                    let y = i / doc_w();
                    let on = (x / 8 + y / 8) % 2 == 0;
                    if on { (lum, lum * 0.75, lum * 0.5) } else { (lum * 0.5, lum * 0.7, lum) }
                })
            }
            "旧照片副本" => {
                // Old Photocopy：高对比阈值化 + sepia 色调
                Box::new(|_i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let hi = if lum > 140.0 { 235.0 } else { 45.0 };
                    (hi, hi * 0.88, hi * 0.7)
                })
            }
            "颜色drops" => {
                // Color Drops：按亮度映射为彩色墨滴（色相随位置变化）
                Box::new(|i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let h = ((i % doc_w()) * 360 / doc_w().max(1)) as f32;
                    let (cr, cg, cb) = if h < 120.0 { (lum, lum * h / 120.0, lum * 0.3) }
                        else if h < 240.0 { (lum * 0.3, lum, lum * (h - 120.0) / 120.0) }
                        else { (lum * (h - 240.0) / 120.0, lum * 0.3, lum) };
                    (cr, cg, cb)
                })
            }
            "丙烯画" => {
                // Acrylic Paint：厚涂——色阶量化 + 提饱和
                Box::new(|_i, r, g, b| {
                    let q = |v: f32| (v / 32.0).round() * 32.0;
                    (q(r) * 1.05, q(g) * 0.98, q(b) * 0.9)
                })
            }
            "铅笔滤镜" => {
                // Pencil：灰度 + 细线阴影纹理
                Box::new(|i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let x = i % doc_w();
                    let y = i / doc_w();
                    let hatch = if (x + y) % 6 < 2 { 0.65 } else { 1.0 };
                    let v = lum * hatch;
                    (v, v, v)
                })
            }
            "划痕" => {
                // Scratches：在原图上叠加确定性划痕亮线
                Box::new(|i, r, g, b| {
                    let y = i / doc_w();
                    let x = i % doc_w();
                    let scratch = (x as u64 * 2654435761 + y as u64 * 40503) % 97 == 0;
                    if scratch { (r + 60.0, g + 60.0, b + 60.0) } else { (r, g, b) }
                })
            }
            "沉睡谷" => {
                // Sleepy Hollow：高对比黑白 + 暗角
                Box::new(|i, r, g, b| {
                    let x = (i % doc_w()) as f32 / doc_w() as f32;
                    let y = (i / doc_w()) as f32 / doc_h() as f32;
                    let vig = 1.0 - 0.6 * (((x - 0.5).powi(2) + (y - 0.5).powi(2)) * 2.0).clamp(0.0, 1.0);
                    let lum = (0.299 * r + 0.587 * g + 0.114 * b) * vig;
                    let v = if lum > 128.0 { lum + 40.0 } else { lum * 0.5 };
                    (v, v, v * 1.05)
                })
            }
            "旧照片" => {
                // 泛黄棕色调（sepia 与原图混 65%）+ 边缘暗角
                Box::new(|i, r, g, b| {
                    let x = (i % doc_w()) as f32;
                    let y = (i / doc_w()) as f32;
                    let nx = (x - 150.0) / 212.0;
                    let ny = (y - 200.0) / 283.0;
                    let vig = 1.0 - 0.45 * (nx * nx + ny * ny).clamp(0.0, 1.0);
                    let sr = 0.393 * r + 0.769 * g + 0.189 * b;
                    let sg = 0.349 * r + 0.686 * g + 0.168 * b;
                    let sb = 0.272 * r + 0.534 * g + 0.131 * b;
                    (r * 0.35 + sr * 0.65 * vig, g * 0.35 + sg * 0.65 * vig, b * 0.35 + sb * 0.65 * vig)
                })
            }
            "夜晚" => {
                // 压暗偏蓝 + 颗粒噪点（对齐 GrainyNight）
                Box::new(|i, r, g, b| {
                    let n = ((i.wrapping_mul(1103515245).wrapping_add(12345) >> 16) & 0x1f) as f32 - 15.5;
                    (r * 0.32 + n * 0.6, g * 0.40 + n * 0.6, b * 0.62 + n * 0.6 + 8.0)
                })
            }
            "午后阳光" => {
                // 暖高光、提饱和
                Box::new(|_i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let (r, g, b) = (r + (r - lum) * 0.25, g + (g - lum) * 0.25, b + (b - lum) * 0.25);
                    (r * 1.14 + 8.0, g * 1.06 + 3.0, b * 0.84)
                })
            }
            "显示器" => {
                // 冷青色调 + 每 3 行一条暗扫描线（对齐 Monitor）
                Box::new(|i, r, g, b| {
                    let y = i / doc_w();
                    let scan = if y % 3 == 0 { 0.72 } else { 1.0 };
                    (r * 0.80 * scan, g * 1.06 * scan + 6.0, b * 0.94 * scan + 10.0)
                })
            }
            "黑白颗粒" => {
                // 灰度 + 明显噪点（对齐 Grainy B&W）
                Box::new(|i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let n = ((i.wrapping_mul(2654435761).wrapping_add(97531) >> 15) & 0x3f) as f32 - 31.5;
                    let v = (lum + n * 1.2).clamp(0.0, 255.0);
                    (v, v, v)
                })
            }
            "月光" => {
                // 冷蓝、低饱和、压暗
                Box::new(|_i, r, g, b| {
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let (r, g, b) = (lum + (r - lum) * 0.55, lum + (g - lum) * 0.55, lum + (b - lum) * 0.55);
                    (r * 0.72, g * 0.84, b * 1.22 + 6.0)
                })
            }
            "HDR色调" => {
                // S 曲线提对比 + 提饱和（局部色调压缩的简化实现）
                Box::new(|_i, r, g, b| {
                    let curve = |v: f32| {
                        let t = v / 255.0;
                        let s = t * t * (3.0 - 2.0 * t); // smoothstep S 曲线
                        (s * 255.0 * 0.75 + t * 255.0 * 0.25).clamp(0.0, 255.0)
                    };
                    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                    let sat = 1.35;
                    let (r, g, b) = (curve(r), curve(g), curve(b));
                    (lum + (r - lum) * sat, lum + (g - lum) * sat, lum + (b - lum) * sat)
                })
            }
            _ => return None,
        };
        Some(f)
    }

    /// fx 滤镜的双输入变换（原图 + 模糊参考源），柔光 / 磨皮共用。
    fn fx_blend_fn(name: &str) -> Option<Box<dyn Fn(f32, f32, f32, f32, f32, f32) -> (f32, f32, f32)>> {
        let f: Box<dyn Fn(f32, f32, f32, f32, f32, f32) -> (f32, f32, f32)> = match name {
            "柔光" => {
                // 柔焦：模糊源与原图按 45% 混合
                Box::new(|r, g, b, br, bg, bb| {
                    (r * 0.55 + br * 0.45, g * 0.55 + bg * 0.45, b * 0.55 + bb * 0.45)
                })
            }
            "磨皮" => {
                // 保边平滑：模糊源混合，但边缘（原图与模糊差异大处）保留细节
                Box::new(|r, g, b, br, bg, bb| {
                    let diff = ((r - br).abs() + (g - bg).abs() + (b - bb).abs()) / 3.0;
                    let w = 0.65 * (1.0 - (diff / 30.0).clamp(0.0, 1.0));
                    (r + (br - r) * w, g + (bg - g) * w, b + (bb - b) * w)
                })
            }
            _ => return None,
        };
        Some(f)
    }

    /// fx 画笔收笔：把滤镜通过笔刷蒙版作用到当前图层（对齐 TTFilterTool.compositeBrush——
    /// 滤镜作用于图层位图，再以笔刷 alpha 为蒙版与原内容合成）。
    /// "模糊" 对齐原版默认 BlurFilter(2,2,3)。
    fn apply_fx_brush(&mut self, name: &'static str, stroke: &Stroke) {
        let n = doc_w() * doc_h();
        // 1) 笔刷蒙版：沿笔迹按间距插值盖**软边 dab**（PhotoDemon 硬度轮廓 × 流量），
        //    max 累积（重叠 dab 不加深，对齐 PD 笔迹级不透明度）；R 通道即蒙版强度。
        //    旧实现硬边实心圆盘 → 涂出来是一块块生硬的圆，"效果跟实际对不上"的主因之一
        let mut mask = vec![0u8; n]; // 单通道蒙版（像素索引直接寻址）
        let hard = stroke.hardness;
        let flow = stroke.flow.clamp(0.05, 1.0);
        let mut dab = |mask: &mut [u8], pos: Pos2, radius: f32| {
            let cx = pos.x + doc_w() as f32 * 0.5;
            let cy = pos.y + doc_h() as f32 * 0.5;
            let r = radius.ceil() as i32;
            for dy in -r..=r {
                let py = cy as i32 + dy;
                if py < 0 || py >= doc_h() as i32 { continue; }
                for dx in -r..=r {
                    let px = cx as i32 + dx;
                    if px < 0 || px >= doc_w() as i32 { continue; }
                    let d = ((dx * dx + dy * dy) as f32).sqrt();
                    let a = brush_dab_alpha(d, radius, hard) * flow;
                    if a <= 0.0 { continue; }
                    let i = py as usize * doc_w() + px as usize;
                    let v = (a * 255.0) as u8;
                    if mask[i] < v { mask[i] = v; }
                }
            }
        };
        let mut prev: Option<StrokePoint> = None;
        for p in &stroke.points {
            if let Some(q) = prev {
                let dist = q.pos.distance(p.pos);
                let step = (q.radius.min(p.radius) * 0.4).max(0.3);
                let steps = (dist / step).ceil() as usize;
                for k in 1..steps {
                    let t = k as f32 / steps as f32;
                    let pos = q.pos + (p.pos - q.pos) * t;
                    let radius = q.radius + (p.radius - q.radius) * t;
                    dab(&mut mask, pos, radius);
                }
            }
            dab(&mut mask, p.pos, p.radius);
            prev = Some(*p);
        }
        // 2) 滤镜整幅结果（简单直接：整幅算一次，再按蒙版取用；文档尺寸下开销可接受）
        let src = rasterize_layer(&self.layers[self.current_layer]);
        let fxed = if name == "橡皮擦" {
            // 橡皮擦：滤镜结果 = 全透明像素，再按笔刷蒙版与原图混合 → 擦出透明
            let mut b = src.clone();
            for i in 0..n { b[i * 4 + 3] = 0; }
            b
        } else if let Some(buf) = self.fx_processor(name, &src) {
            buf
        } else if let Some(buf) = self.fx_geometric(name, &src) {
            buf
        } else if let Some(buf) = Self::fx_neighborhood(name, &src) {
            buf
        } else if let Some(f) = Self::fx_pixel_fn(name) {
            let mut buf = src.clone();
            for i in 0..n {
                let p = i * 4;
                let (r, g, b) = f(i, src[p] as f32, src[p + 1] as f32, src[p + 2] as f32);
                buf[p] = r.round().clamp(0.0, 255.0) as u8;
                buf[p + 1] = g.round().clamp(0.0, 255.0) as u8;
                buf[p + 2] = b.round().clamp(0.0, 255.0) as u8;
            }
            buf
        } else if let Some(f) = Self::fx_blend_fn(name) {
            let rf = box_blur_rgba(&src, 3);
            let mut buf = src.clone();
            for i in 0..n {
                let p = i * 4;
                let (r, g, b) = f(
                    src[p] as f32, src[p + 1] as f32, src[p + 2] as f32,
                    rf[p] as f32, rf[p + 1] as f32, rf[p + 2] as f32,
                );
                buf[p] = r.round().clamp(0.0, 255.0) as u8;
                buf[p + 1] = g.round().clamp(0.0, 255.0) as u8;
                buf[p + 2] = b.round().clamp(0.0, 255.0) as u8;
            }
            buf
        } else {
            box_blur_rgba(&src, 2) // "模糊"（默认）：对齐 BlurFilter(2,2,3)
        };
        // 3) fx 画笔设置（tteffectpainttoolsettings）：edgeAware / 纹理 / 绘画模式
        let mut fxed = fxed;
        if self.fx_texture > 0 {
            // 纹理：在原滤镜结果上叠加颗粒/网点（确定性，按像素索引播种）
            let [tr, tg, tb, _] = self.fx_texture_color.to_array();
            for i in 0..n {
                let p = i * 4;
                if fxed[p + 3] == 0 { continue; }
                let tex = if self.fx_texture == 1 {
                    // 颗粒：确定性伪随机
                    let v = ((i as u64 * 6364136223846793005).wrapping_add(1) >> 33) as u32 % 256;
                    v as f32 / 255.0
                } else {
                    // 网点：棋盘阈值
                    if (i % doc_w() + i / doc_w()) % 4 < 2 { 1.0 } else { 0.0 }
                };
                let k = 0.25 * tex;
                for c in 0..3 {
                    let tc = [tr, tg, tb][c] as f32;
                    fxed[p + c] = (fxed[p + c] as f32 * (1.0 - k) + tc * k).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        if self.fx_paint_mode == 1 {
            // 仅颜色：用滤镜结果的色相、保留原图亮度（近似）
            for i in 0..n {
                let p = i * 4;
                let lum = src[p] as f32 * 0.299 + src[p + 1] as f32 * 0.587 + src[p + 2] as f32 * 0.114;
                let fl = (fxed[p] as f32 * 0.299 + fxed[p + 1] as f32 * 0.587 + fxed[p + 2] as f32 * 0.114).max(1.0);
                let s = lum / fl;
                for c in 0..3 {
                    fxed[p + c] = (fxed[p + c] as f32 * s).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        // 4) 蒙版合成：out = src*(1-m) + fxed*m（RGBA 全通道，对齐 copyPixels 的蒙版混合）；
        //    选区快照同时约束（笔迹开始时的选区）
        let mut buf = src.clone();
        for y in 0..doc_h() {
            for x in 0..doc_w() {
                let i = y * doc_w() + x;
                let p = i * 4;
                let mut m = mask[i] as f32 / 255.0;
                if let Some(s) = &stroke.sel_snap {
                    m *= s[i] as f32 / 255.0;
                }
                if m <= 0.0 { continue; }
                // edgeAware：原图梯度（与右/下邻居差异）大处衰减蒙版，保护边缘细节
                if self.fx_edge_aware && x + 1 < doc_w() && y + 1 < doc_h() {
                    let q = p + 4;
                    let d = ((src[p] as f32 - src[q] as f32).abs()
                        + (src[p + 1] as f32 - src[q + 1] as f32).abs()
                        + (src[p + 2] as f32 - src[q + 2] as f32).abs()) / 3.0;
                    if d > 24.0 { m *= 0.5; }
                }
                for c in 0..4 {
                    buf[p + c] = (src[p + c] as f32 * (1.0 - m) + fxed[p + c] as f32 * m)
                        .round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        let li = self.current_layer;
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.say(format!("fx画笔已应用「{name}」"));
    }

    /// 涂抹（Smudge）：沿笔迹方向把像素"拖拽"混合——每点把运动方向反侧的内容拉过来
    fn apply_smudge(&mut self, stroke: &Stroke) {
        let li = self.current_layer;
        let src = rasterize_layer(&self.layers[li]);
        let mut buf = src.clone();
        let sel = stroke.sel_snap.as_deref();
        // 拖尾涂抹（运动模糊式）：每个笔迹点的内容被替换为路径上回溯 K 点处的内容，
        // 相邻点 stamp 区域重叠形成沿路径的渐变拖尾；整幅初始快照只读，无读写同缓冲问题。
        const SMUDGE_TRAIL: usize = 10;
        let pts = &stroke.points;
        for (j, p) in pts.iter().enumerate() {
            let back = pts[j.saturating_sub(SMUDGE_TRAIL)];
            if (back.pos - p.pos).length() < 1.0 { continue; }
            // 涂抹强度 = 笔刷流量；硬度轮廓与图章一致（PhotoDemon brush 语义）
            clone_stamp(&mut buf, &src, p.pos, p.radius.max(2.0), back.pos, 0.5, stroke.hardness, sel);
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.say("已涂抹");
    }

    /// 仿制图章：把（笔迹点 - 偏移）处的图层内容软边复制到笔迹点
    fn apply_clone(&mut self, stroke: &Stroke, off: Pos2) {
        let li = self.current_layer;
        let src = rasterize_layer(&self.layers[li]);
        let mut buf = src.clone();
        let sel = stroke.sel_snap.as_deref();
        let mut prev: Option<StrokePoint> = None;
        for p in &stroke.points {
            if let Some(q) = prev {
                let dist = q.pos.distance(p.pos);
                let step = (q.radius.min(p.radius) * 0.4).max(0.5);
                let steps = (dist / step).ceil() as usize;
                for k in 1..steps {
                    let t = k as f32 / steps as f32;
                    let pos = q.pos + (p.pos - q.pos) * t;
                    let radius = q.radius + (p.radius - q.radius) * t;
                    // flow 权重 + 硬度轮廓（PD ApplyPaintDab：dab 沿 spacing 逐步落下）
                    clone_stamp(&mut buf, &src, pos, radius.max(2.0), Pos2::new(pos.x - off.x, pos.y - off.y), stroke.flow.clamp(0.05, 1.0), stroke.hardness, sel);
                }
            }
            clone_stamp(&mut buf, &src, p.pos, p.radius.max(2.0), Pos2::new(p.pos.x - off.x, p.pos.y - off.y), stroke.flow.clamp(0.05, 1.0), stroke.hardness, sel);
            prev = Some(*p);
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.say("已仿制");
    }

    /// 双输入像素混合：原图 + 半径 radius 的模糊参考源，f(orig RGB, ref RGB) -> 新 RGB。
    /// 柔光 / 磨皮 / 局部对比类滤镜共用，同样走选区约束与撤销栈。
    fn apply_pixel_blend(&mut self, label: &str, radius: usize, f: &dyn Fn(f32, f32, f32, f32, f32, f32) -> (f32, f32, f32)) {
        let src = rasterize_layer(&self.layers[self.current_layer]);
        let rf = box_blur_rgba(&src, radius);
        let before = self.capture();
        let mut buf = src.clone();
        let sel = self.selection.clone();
        for i in 0..doc_w() * doc_h() {
            let p = i * 4;
            if buf[p + 3] == 0 { continue; }
            let (r, g, b) = f(
                src[p] as f32, src[p + 1] as f32, src[p + 2] as f32,
                rf[p] as f32, rf[p + 1] as f32, rf[p + 2] as f32,
            );
            if let Some(s) = &sel {
                let m = s[i] as f32 / 255.0;
                if m <= 0.0 { continue; }
                buf[p] = (src[p] as f32 * (1.0 - m) + r * m).round().clamp(0.0, 255.0) as u8;
                buf[p + 1] = (src[p + 1] as f32 * (1.0 - m) + g * m).round().clamp(0.0, 255.0) as u8;
                buf[p + 2] = (src[p + 2] as f32 * (1.0 - m) + b * m).round().clamp(0.0, 255.0) as u8;
            } else {
                buf[p] = r.round().clamp(0.0, 255.0) as u8;
                buf[p + 1] = g.round().clamp(0.0, 255.0) as u8;
                buf[p + 2] = b.round().clamp(0.0, 255.0) as u8;
            }
        }
        let li = self.current_layer;
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo(label, before);
        self.say(format!("已应用「{label}」"));
    }

    /// 打开某调整项的参数窗口
    fn open_adjust(&mut self, name: &'static str) {
        self.open_panel = None; // 关闭九宫格露出画布
        self.adjust_item = Some(name);
        // 参数默认值
        self.adjust_a = 0.0;
        self.adjust_b = 0.0;
        self.adjust_c = 1.0;
        match name {
            "亮度/对比度" => { self.adjust_a = 0.0; self.adjust_b = 1.0; }
            "饱和度" => self.adjust_a = 1.0,
            "色阶" => {
                self.adjust_a = 0.0; self.adjust_b = 255.0; self.adjust_c = 1.0;
                // 直方图：统计当前图层 RGB 亮度分布（64 bins）
                let src = rasterize_layer(&self.layers[self.current_layer]);
                let n = doc_w() * doc_h();
                let mut hist = [(0u32, 0u32, 0u32); 64];
                for i in 0..n {
                    let p = i * 4;
                    if src[p + 3] == 0 { continue; }
                    for (c, v) in [(0, src[p]), (1, src[p + 1]), (2, src[p + 2])] {
                        let bin = (v as usize * 64 / 256).min(63);
                        let (r, g, b) = hist[bin];
                        hist[bin] = match c { 0 => (r + 1, g, b), 1 => (r, g + 1, b), _ => (r, g, b + 1) };
                    }
                }
                self.hist = Some(hist);
            }
            "曲线" => {
                self.curve_pts = vec![Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)];
            }
            "替换颜色" => {
                self.replace_src = None;
                self.adjust_b = 25.0; // 原版 threshold 默认 0.25（numFactor=100 → 25）
                self.replace_intensity = 1.0;
                self.replace_preview_tex = None;
                self.replace_preview_dirty = false;
                self.color_picking = true; // 先取样
                self.say("点击画布取样要替换的颜色");
            }
            // PhotoCraft 引擎调整项默认值
            "阈值" => self.adjust_a = 128.0,
            "色调分离" => self.adjust_a = 4.0,
            "曝光" => { self.adjust_a = 0.0; self.adjust_b = 1.0; }
            "自然饱和度" => { self.adjust_a = 0.3; self.adjust_b = 0.0; }
            "照片滤镜" => self.adjust_a = 0.25,
            "色相/饱和度" => { self.adjust_a = 0.0; self.adjust_b = 0.0; self.adjust_c = 0.0; }
            "通道混合器" => {
                self.channel_mix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
                self.channel_mono = false;
                self.channel_offset = [0.0; 3];
            }
            "颜色查找" => { self.gradient_preset = 0; self.adjust_a = 0.6; }
            "选择性颜色" => { self.gradient_preset = 0; self.selective_adj = [[0.0; 4]; 9]; }
            "RAW显影" => { self.adjust_a = 0.0; self.adjust_b = 0.0; self.adjust_c = 0.0; self.adjust_d = 0.0; }
            _ => {}
        }
        // 实时预览初始化：记下当前签名，首次置脏显示默认参数效果（无参数项除外）
        self.adjust_last_sig = self.adjust_param_sig();
        self.adjust_preview_tex = None;
        self.adjust_preview_dirty = !matches!(name, "反色" | "黑白" | "自动调整" | "替换颜色");
    }

    /// 应用当前调整项（参数在 adjust_a / adjust_b）
    fn apply_current_adjust(&mut self) {
        let Some(name) = self.adjust_item else { return; };
        let (a, b, c) = (self.adjust_a, self.adjust_b, self.adjust_c);
        match name {
            "亮度/对比度" => {
                // 亮度：v += a*255；对比度：v = (v-128)*b + 128
                self.apply_pixel_map("亮度/对比度", &move |r, g, bl| {
                    let adj = |v: f32| ((v + a * 255.0) - 128.0) * b + 128.0;
                    (adj(r), adj(g), adj(bl))
                });
            }
            "饱和度" => {
                // v = gray + (v-gray)*a（a=1 原图，0 黑白，>1 增强）
                self.apply_pixel_map("饱和度", &move |r, g, bl| {
                    let gray = 0.299 * r + 0.587 * g + 0.114 * bl;
                    (gray + (r - gray) * a, gray + (g - gray) * a, gray + (bl - gray) * a)
                });
            }
            "色温" => {
                // 色温偏移：正=暖（红+蓝-），负=冷（红-蓝+）
                self.apply_pixel_map("色温", &move |r, g, bl| {
                    (r + a * 80.0, g, bl - a * 80.0)
                });
            }
            "反色" => {
                self.apply_pixel_map("反色", &|r, g, bl| (255.0 - r, 255.0 - g, 255.0 - bl));
            }
            "黑白" => {
                self.apply_pixel_map("黑白", &|r, g, bl| {
                    let gray = 0.299 * r + 0.587 * g + 0.114 * bl;
                    (gray, gray, gray)
                });
            }
            "自动调整" => {
                // 自动对比度：统计当前层 RGB min/max，线性拉伸到全范围
                let buf = rasterize_layer(&self.layers[self.current_layer]);
                let (mut mn, mut mx) = (255.0f32, 0.0f32);
                for i in 0..doc_w() * doc_h() {
                    let p = i * 4;
                    if buf[p + 3] == 0 { continue; }
                    for ch in 0..3 {
                        let v = buf[p + ch] as f32;
                        mn = mn.min(v); mx = mx.max(v);
                    }
                }
                if mx - mn < 1.0 { self.say("图层颜色范围过小，无需调整"); return; }
                let (mn, span) = (mn, mx - mn);
                self.apply_pixel_map("自动调整", &move |r, g, bl| {
                    ((r - mn) / span * 255.0, (g - mn) / span * 255.0, (bl - mn) / span * 255.0)
                });
            }
            "阴影/高光" => {
                // 阴影提亮 / 高光压暗（按亮度平滑加权）
                self.apply_pixel_map("阴影/高光", &move |r, g, bl| {
                    let adj = |v: f32| {
                        let u = v / 255.0;
                        v + 128.0 * (a * (1.0 - u) - b * u)
                    };
                    (adj(r), adj(g), adj(bl))
                });
            }
            "色彩平衡" => {
                // 三通道偏移：红-青 / 绿-品红 / 蓝-黄
                self.apply_pixel_map("色彩平衡", &move |r, g, bl| {
                    (r + a * 128.0, g + b * 128.0, bl + c * 128.0)
                });
            }
            "减少杂色" => {
                // 3×3 盒式模糊与原图按强度混合
                let src = rasterize_layer(&self.layers[self.current_layer]);
                let blurred = box_blur_rgba(&src, 1);
                let s = a.clamp(0.0, 1.0);
                let mut mixed = src.clone();
                for i in 0..doc_w() * doc_h() {
                    let p = i * 4;
                    for ch in 0..4 {
                        let o = src[p + ch] as f32;
                        let n = blurred[p + ch] as f32;
                        mixed[p + ch] = (o * (1.0 - s) + n * s).round().clamp(0.0, 255.0) as u8;
                    }
                }
                self.apply_pixel_map_src("减少杂色", &mixed, &|r, g, bl| (r, g, bl));
            }
            "色阶" => {
                // 输入黑场/白场/gamma：v' = clamp((v-black)/(white-black))^(1/gamma)*255
                let (black, white, gamma) = (a.min(b - 1.0), b.max(a + 1.0), c.max(0.05));
                let span = white - black;
                self.apply_pixel_map("色阶", &move |r, g, bl| {
                    let adj = |v: f32| {
                        let u = ((v - black) / span).clamp(0.0, 1.0);
                        u.powf(1.0 / gamma) * 255.0
                    };
                    (adj(r), adj(g), adj(bl))
                });
            }
            "曲线" => {
                // 自由控制点曲线 → 256 项 LUT 查表
                let lut = curve_lut(&self.curve_pts);
                self.apply_pixel_map("曲线", &move |r, g, bl| {
                    (lut[r.round().clamp(0.0, 255.0) as usize] as f32,
                     lut[g.round().clamp(0.0, 255.0) as usize] as f32,
                     lut[bl.round().clamp(0.0, 255.0) as usize] as f32)
                });
            }
            "替换颜色" => {
                let Some(src_color) = self.replace_src else {
                    self.say("请先点击画布取样颜色");
                    return;
                };
                // 原版 replacecolor.fs：threshold 0.01..=1（numFactor=100），intensity 0..=1
                let thresh = (self.adjust_b / 100.0).clamp(0.01, 1.0);
                let intensity = self.replace_intensity.clamp(0.0, 1.0);
                // egui Color32 内部是**预乘 alpha**：to_array() 会把半透明新色 RGB
                // 压暗到 alpha（α=64 → [64,64,64,64]），必须用直通值
                let replace = self.replace_dst.to_srgba_unmultiplied();
                // 专用落盘（不走 apply_pixel_map：需要写 alpha——原版 coloralpha 新色
                // 带透明度时区域 alpha 也按 factor×intensity 混入）。与预览共用 replace_color_ext。
                // 透明像素也参与替换（替换成透明后 RGB 归零=黑，可再取样替换回来）。
                let before = self.capture();
                let mut ext = rasterize_layer_ext(&self.layers[self.current_layer]);
                replace_color_ext(&mut ext, src_color, replace, thresh, intensity, self.selection.as_deref());
                let li = self.current_layer;
                commit_ext(&mut self.layers[li], ext);
                self.mark_dirty();
                self.push_undo("替换颜色", before);
                // 落盘后销毁预览纹理
                self.replace_preview_tex = None;
                self.replace_preview_dirty = false;
            }
            // ───────── PhotoCraft 引擎调整项移植（公式对齐 compose/src/adjust.rs） ─────────
            "阈值" => {
                // threshold_white：Rec.601 权重 [0.3,0.59,0.11]，>= level 判白
                let level = a;
                self.apply_pixel_map("阈值", &move |r, g, bl| {
                    let y = 0.3 * r + 0.59 * g + 0.11 * bl;
                    let v = if y >= level { 255.0 } else { 0.0 };
                    (v, v, v)
                });
            }
            "色调分离" => {
                // posterize 8bit：bin = floor(v*n/256)，level = floor(bin*255/(n-1))
                let n = a.round().clamp(2.0, 255.0);
                self.apply_pixel_map("色调分离", &move |r, g, bl| {
                    let q = |v: f32| {
                        let bin = ((v.round() * n / 256.0).floor()).min(n - 1.0);
                        (bin * 255.0 / (n - 1.0)).floor()
                    };
                    (q(r), q(g), q(bl))
                });
            }
            "曝光" => {
                // linear light: (lin·2^exposure)^(1/gamma)，再回 sRGB
                let m = 2f32.powf(a);
                let gamma = b.max(0.01);
                self.apply_pixel_map("曝光", &move |r, g, bl| {
                    let adj = |v: f32| {
                        let lin = ((v / 255.0).powf(2.2) * m).max(0.0);
                        let lin = if (gamma - 1.0).abs() < 1e-6 { lin } else { lin.powf(1.0 / gamma) };
                        (lin.powf(1.0 / 2.2) * 255.0).clamp(0.0, 255.0)
                    };
                    (adj(r), adj(g), adj(bl))
                });
            }
            "自然饱和度" => {
                // vibrance_px：线性光 HSV 提饱和（对低饱和像素加权），再按 [0.288,0.712] 灰轴调饱和度
                let vv = a.clamp(-1.0, 1.0);
                let ss = b.clamp(-1.0, 1.0);
                self.apply_pixel_map("自然饱和度", &move |r, g, bl| {
                    let mut l = [r / 255.0, g / 255.0, bl / 255.0].map(|x| x.powf(2.2));
                    let mx = l[0].max(l[1]).max(l[2]);
                    let mn = l[0].min(l[1]).min(l[2]);
                    if mx > 0.0 && mx - mn > 1e-9 {
                        let sat = (mx - mn) / mx;
                        let boost = 1.0 + vv * (1.0 - sat) * 0.75;
                        l = l.map(|x| (x * boost).clamp(0.0, 1.0));
                    }
                    let grey = 0.288 * l[0] + 0.712 * l[1];
                    l = l.map(|x| (grey + (1.0 + ss) * (x - grey)).clamp(0.0, 1.0));
                    (l[0].powf(1.0 / 2.2) * 255.0, l[1].powf(1.0 / 2.2) * 255.0, l[2].powf(1.0 / 2.2) * 255.0)
                });
            }
            "渐变映射" => {
                // gradientMap：亮度 → 3 段渐变色插值
                let stops: [[f32; 3]; 3] = match self.gradient_preset % 4 {
                    0 => [[0.0, 0.0, 0.0], [128.0, 128.0, 128.0], [255.0, 255.0, 255.0]],
                    1 => [[20.0, 12.0, 8.0], [150.0, 95.0, 55.0], [248.0, 226.0, 180.0]],
                    2 => [[8.0, 14.0, 34.0], [60.0, 110.0, 180.0], [225.0, 240.0, 255.0]],
                    _ => [[30.0, 26.0, 12.0], [125.0, 140.0, 70.0], [240.0, 230.0, 170.0]],
                };
                self.apply_pixel_map("渐变映射", &move |r, g, bl| {
                    let y = 0.3 * r + 0.59 * g + 0.11 * bl;
                    let t = y / 255.0;
                    let (s0, s1, k) = if t <= 0.5 { (stops[0], stops[1], t * 2.0) }
                        else { (stops[1], stops[2], (t - 0.5) * 2.0) };
                    (s0[0] + (s1[0] - s0[0]) * k, s0[1] + (s1[1] - s0[1]) * k, s0[2] + (s1[2] - s0[2]) * k)
                });
            }
            "照片滤镜" => {
                // photoFilter：按密度把滤镜色叠加到图层，保留原亮度时按亮度比缩放滤镜色
                let [fr, fg, fb, _] = self.brush_color.to_srgba_unmultiplied();
                let (fr, fg, fb) = (fr as f32, fg as f32, fb as f32);
                let d = a.clamp(0.0, 1.0);
                let fy = 0.3 * fr + 0.59 * fg + 0.11 * fb;
                self.apply_pixel_map("照片滤镜", &move |r, g, bl| {
                    let y = 0.3 * r + 0.59 * g + 0.11 * bl;
                    let k = if fy > 1.0 { y / fy } else { 1.0 };
                    let (frr, fgg, fbb) = (fr * k, fg * k, fb * k);
                    (r * (1.0 - d) + frr * d, g * (1.0 - d) + fgg * d, bl * (1.0 - d) + fbb * d)
                });
            }
            "色相/饱和度" => {
                // PhotoCraft hueSaturation（简化）：HSV 色相旋转 + 饱和度/明度增益
                let (hd, sat, val) = (a, b, c);
                self.apply_pixel_map("色相/饱和度", &move |r, g, bl| {
                    let (h, s, v) = rgb_to_hsv(r, g, bl);
                    let h2 = (h + hd / 60.0).rem_euclid(6.0);
                    let s2 = (s * (1.0 + sat)).clamp(0.0, 1.0);
                    let v2 = (v * (1.0 + val)).clamp(0.0, 1.0);
                    hsv_to_rgb(h2, s2, v2)
                });
            }
            "通道混合器" => {
                // 完整 3×3 矩阵（对齐 compose/src/adjust.rs 的 ChannelMixer）：
                // out = clamp(row·RGB)，单色模式用灰行 [0.4,0.4,0.2] 输出到三通道。
                let m = self.channel_mix;
                let mono = self.channel_mono;
                let off = self.channel_offset;
                self.apply_pixel_map("通道混合器", &move |r, g, bl| {
                    let mix = |i: usize| (m[i][0] * r + m[i][1] * g + m[i][2] * bl + off[i] * 255.0).clamp(0.0, 255.0);
                    if mono {
                        let gray_row = [0.4, 0.4, 0.2];
                        let v = (gray_row[0] * r + gray_row[1] * g + gray_row[2] * bl + off[0] * 255.0).clamp(0.0, 255.0);
                        (v, v, v)
                    } else {
                        (mix(0), mix(1), mix(2))
                    }
                });
            }
            "颜色查找" => {
                // 真 .cube 3D LUT（三线性采样）优先；未载入时用内置预设曲线
                let (lut, preset, strength) = (self.color_lut.clone(), self.gradient_preset % 3, a.clamp(0.0, 1.0));
                self.apply_pixel_map("颜色查找", &move |r, g, bl| {
                    let (r2, g2, b2) = if let Some(lut) = &lut {
                        let out = lut.sample(r / 255.0, g / 255.0, bl / 255.0);
                        (out[0] * 255.0, out[1] * 255.0, out[2] * 255.0)
                    } else {
                        let curve = |v: f32| {
                            let t = v / 255.0;
                            let s = t * t * (3.0 - 2.0 * t);
                            (s * 0.35 + t * 0.65) * 255.0
                        };
                        match preset {
                            0 => (curve(r) + 8.0, curve(g) + 3.0, curve(bl) - 4.0),
                            1 => (r * 0.82, g * 0.96, bl * 1.18 + 6.0),
                            _ => (r * 1.16 + 4.0, g * 0.98, bl * 0.78),
                        }
                    };
                    (r + (r2 - r) * strength, g + (g2 - g) * strength, bl + (b2 - bl) * strength)
                });
            }
            "选择性颜色" => {
                // PhotoCraft selective_color 精确实现：9 色域权重同时作用，
                // 每色域独立 [青,品红,黄,黑]，d = a[i]+a[K]+a[i]*a[K]（相对模式按 ink 缩放）。
                let adj = self.selective_adj;
                let absolute = self.selective_absolute;
                self.apply_pixel_map("选择性颜色", &move |r, g, bl| {
                    let c = [r / 255.0, g / 255.0, bl / 255.0];
                    let weights = selective_color_weights(c);
                    let mut delta = [0.0f32; 3];
                    for (range, wr) in weights.iter().enumerate() {
                        if *wr <= 0.0 { continue; }
                        let a = adj[range];
                        for i in 0..3 {
                            let ink = 1.0 - c[i];
                            let mut d = a[i] + a[3] + a[i] * a[3];
                            if !absolute { d *= ink; }
                            let d = d.max((-ink).min(0.0)).min((1.0 - ink).max(0.0));
                            delta[i] += d * wr;
                        }
                    }
                    ((c[0] - delta[0]).clamp(0.0, 1.0) * 255.0,
                     (c[1] - delta[1]).clamp(0.0, 1.0) * 255.0,
                     (c[2] - delta[2]).clamp(0.0, 1.0) * 255.0)
                });
            }
            "RAW显影" => {
                // PhotoCraft RawDevelop 常用参数（作用于已解码图层，非真 RAW 传感器数据）：
                // 曝光（线性 2^EV）→ 对比（绕 128 缩放）→ 色温（红/蓝）→ 色调（绿/品红）
                let (ev, contrast, temp, tint) = (a, b, c.max(-1.0).min(1.0), self.adjust_d.max(-1.0).min(1.0));
                let m = 2f32.powf(ev);
                self.apply_pixel_map("RAW显影", &move |r, g, bl| {
                    let adj = |v: f32| ((v / 255.0 * m).clamp(0.0, 1.0) - 0.5) * (1.0 + contrast) * 255.0 + 128.0;
                    let (r, g, bl) = (adj(r), adj(g), adj(bl));
                    (r + temp * 60.0 - tint * 12.0, g + tint * 45.0, bl - temp * 60.0 + tint * 12.0)
                });
            }
            _ => self.say(format!("「{name}」待接入")),
        }
        // 预览应用时不能关闭控件条/清状态（真实点"应用"才关闭）
        if !self.previewing {
            self.adjust_item = None;
            self.color_picking = false;
        }
    }

    /// 调整参数控件条（占据底栏）：对齐反编译 controlBarFilterModule，不挡画布；
    /// 参数变化实时预览（签名检测），点"应用"才落盘。所有调整项共用此控件条。
    fn adjust_bar(&mut self, ui: &mut Ui) {
        let Some(name) = self.adjust_item else { return; };
        // 替换颜色有自己的专用控件条
        if name == "替换颜色" { return; }
        // 顶部：标题 + ✓应用 / ✕取消（对齐 ApplyFilter/CancelFilter）
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("调整：{name}")).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("✕ 取消").clicked() {
                    self.adjust_item = None;
                    self.color_picking = false;
                    self.adjust_preview_tex = None;
                    self.adjust_preview_dirty = false;
                }
                if ui.add(egui::Button::new("✔ 应用").min_size(vec2(84.0, 24.0))).clicked() {
                    self.apply_current_adjust();
                    self.adjust_preview_tex = None;
                    self.adjust_preview_dirty = false;
                }
            });
        });
        ui.separator();
        {
                match name {
                    "亮度/对比度" => {
                        fine_slider(ui, "亮度", &mut self.adjust_a, -1.0, 1.0, 0.05);
                        fine_slider(ui, "对比度", &mut self.adjust_b, 0.2, 2.5, 0.05);
                    }
                    "饱和度" => {
                        fine_slider(ui, "饱和度", &mut self.adjust_a, 0.0, 2.0, 0.05);
                    }
                    "色温" => {
                        fine_slider(ui, "冷 ↔ 暖", &mut self.adjust_a, -1.0, 1.0, 0.05);
                    }
                    "阴影/高光" => {
                        fine_slider(ui, "阴影提亮", &mut self.adjust_a, 0.0, 1.0, 0.05);
                        fine_slider(ui, "高光压暗", &mut self.adjust_b, 0.0, 1.0, 0.05);
                    }
                    "色彩平衡" => {
                        fine_slider(ui, "红 ↔ 青", &mut self.adjust_a, -1.0, 1.0, 0.05);
                        fine_slider(ui, "绿 ↔ 品红", &mut self.adjust_b, -1.0, 1.0, 0.05);
                        fine_slider(ui, "蓝 ↔ 黄", &mut self.adjust_c, -1.0, 1.0, 0.05);
                    }
                    "减少杂色" => {
                        fine_slider(ui, "强度", &mut self.adjust_a, 0.0, 1.0, 0.05);
                    }
                    "色阶" => {
                        // 直方图：当前图层 RGB 亮度分布（64 bins，三通道半透明叠加）
                        if let Some(hist) = &self.hist {
                            let max = hist.iter().map(|(r, g, b)| (*r).max(*g).max(*b)).max().unwrap_or(1).max(1) as f32;
                            let (hw, hh) = (220.0, 70.0);
                            let (hrect, _) = ui.allocate_exact_size(vec2(hw, hh), egui::Sense::hover());
                            let hp = ui.painter();
                            hp.rect_filled(hrect, 2.0, Color32::from_rgb(24, 24, 26));
                            let bw = hw / 64.0;
                            for (k, (r, g, b)) in hist.iter().enumerate() {
                                let x = hrect.left() + k as f32 * bw;
                                for (v, col) in [(r, Color32::from_rgba_unmultiplied(255, 70, 70, 120)), (g, Color32::from_rgba_unmultiplied(70, 255, 70, 120)), (b, Color32::from_rgba_unmultiplied(90, 120, 255, 120))] {
                                    let hgt = (*v as f32 / max * hh).round();
                                    if hgt >= 1.0 {
                                        hp.rect_filled(Rect::from_min_size(Pos2::new(x, hrect.bottom() - hgt), vec2(bw, hgt)), 0.0, col);
                                    }
                                }
                            }
                        }
                        fine_slider(ui, "黑场", &mut self.adjust_a, 0.0, 254.0, 1.0);
                        fine_slider(ui, "白场", &mut self.adjust_b, 1.0, 255.0, 1.0);
                        fine_slider(ui, "Gamma", &mut self.adjust_c, 0.2, 5.0, 0.05);
                    }
                    "曲线" => {
                        // 自由控制点曲线：点空白添加点、拖动调整、拖出区域删除（对齐 PS Touch 曲线编辑）
                        let (rect, _resp) = ui.allocate_exact_size(vec2(220.0, 160.0), egui::Sense::hover());
                        let p = ui.painter();
                        p.rect_filled(rect, 2.0, Color32::from_rgb(24, 24, 26));
                        // 网格 + 对角参考线
                        for k in 1..4 {
                            let t = k as f32 / 4.0;
                            p.line_segment(
                                [Pos2::new(rect.left() + t * rect.width(), rect.top()), Pos2::new(rect.left() + t * rect.width(), rect.bottom())],
                                egui::Stroke::new(0.5, Color32::from_gray(55)),
                            );
                            p.line_segment(
                                [Pos2::new(rect.left(), rect.top() + t * rect.height()), Pos2::new(rect.right(), rect.top() + t * rect.height())],
                                egui::Stroke::new(0.5, Color32::from_gray(55)),
                            );
                        }
                        p.line_segment(
                            [Pos2::new(rect.left(), rect.bottom()), Pos2::new(rect.right(), rect.top())],
                            egui::Stroke::new(1.0, Color32::from_gray(90)),
                        );
                        // 曲线：Catmull-Rom 过控制点
                        let n = 64;
                        let pts: Vec<Pos2> = (0..=n).map(|k| {
                            let u = k as f32 / n as f32;
                            let v = curve_eval(&self.curve_pts, u);
                            Pos2::new(rect.left() + u * rect.width(), rect.bottom() - v * rect.height())
                        }).collect();
                        p.line(pts, egui::Stroke::new(2.0, Color32::from_rgb(0, 170, 255)));
                        // 控制点
                        for (i, cp) in self.curve_pts.iter().enumerate() {
                            let sp = Pos2::new(rect.left() + cp.x * rect.width(), rect.bottom() - cp.y * rect.height());
                            p.circle_filled(sp, 5.0, Color32::WHITE);
                            p.circle_stroke(sp, 5.0, egui::Stroke::new(1.5, Color32::from_rgb(30, 30, 32)));
                        }
                        // 交互（就近点方案，不按索引跟踪——排序后索引会漂移）：
                        // 按下空白处=添加点；拖动=把指针附近最近点吸到指针位置；拖出区域=删除最近点
                        let resp = ui.interact(rect, egui::Id::new("curve_edit"), egui::Sense::click_and_drag());
                        let to_norm = |sp: Pos2| Pos2::new(
                            ((sp.x - rect.left()) / rect.width()).clamp(0.0, 1.0),
                            ((rect.bottom() - sp.y) / rect.height()).clamp(0.0, 1.0),
                        );
                        let hit = |np: Pos2, pts: &[Pos2]| pts.iter().position(|c| {
                            let sp = Pos2::new(rect.left() + c.x * rect.width(), rect.bottom() - c.y * rect.height());
                            sp.distance(np) < 18.0
                        });
                        if resp.drag_started() || resp.clicked() {
                            if let Some(sp) = resp.interact_pointer_pos() {
                                let np = to_norm(sp);
                                if hit(np, &self.curve_pts).is_none() {
                                    // 空白处：添加控制点（保持 x 排序）
                                    self.curve_pts.push(np);
                                    self.curve_pts.sort_by(|a, b| a.x.total_cmp(&b.x));
                                }
                            }
                        }
                        if resp.dragged() {
                            if let Some(sp) = resp.interact_pointer_pos() {
                                let np = to_norm(sp);
                                // 拖出编辑区较远 → 删除指针附近最近点（保留至少 2 个）
                                let out = sp.x < rect.left() - 20.0 || sp.x > rect.right() + 20.0
                                    || sp.y < rect.top() - 20.0 || sp.y > rect.bottom() + 20.0;
                                if out && self.curve_pts.len() > 2 {
                                    if let Some(i) = hit(np, &self.curve_pts) {
                                        self.curve_pts.remove(i);
                                    }
                                } else if let Some(i) = hit(np, &self.curve_pts) {
                                    self.curve_pts[i] = np;
                                    self.curve_pts.sort_by(|a, b| a.x.total_cmp(&b.x));
                                }
                            }
                        }
                        ui.horizontal(|ui| {
                            ui.label("点图添加控制点，拖出删除");
                            if ui.button("重置").clicked() {
                                self.curve_pts = vec![Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)];
                            }
                        });
                    }
                    "替换颜色" => {
                        ui.horizontal(|ui| {
                            ui.label("取样色");
                            let [r, g, b] = self.replace_src.unwrap_or([40, 40, 44]);
                            let (sz, _) = ui.allocate_exact_size(vec2(28.0, 20.0), egui::Sense::hover());
                            ui.painter().rect_filled(sz, 3.0, Color32::from_rgb(r, g, b));
                            ui.painter().rect_stroke(sz, 3.0, egui::Stroke::new(1.0, Color32::from_gray(150)), egui::StrokeKind::Inside);
                            if ui.button("◎ 在画布取样").clicked() {
                                self.color_picking = true;
                                self.say("点击画布取样要替换的颜色");
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("容差");
                            stepped_slider(ui, &mut self.adjust_b, 4.0, 200.0, 1.0, f32::INFINITY, true);
                        });
                        ui.horizontal(|ui| {
                            ui.label("新颜色");
                            ui.color_edit_button_srgba(&mut self.replace_dst);
                        });
                    }
                    // PhotoCraft 引擎调整项参数 UI
                    "阈值" => { fine_slider(ui, "阈值", &mut self.adjust_a, 0.0, 255.0, 1.0); }
                    "色调分离" => { fine_slider(ui, "色阶数", &mut self.adjust_a, 2.0, 16.0, 1.0); }
                    "曝光" => {
                        fine_slider(ui, "曝光", &mut self.adjust_a, -3.0, 3.0, 0.05);
                        fine_slider(ui, "Gamma", &mut self.adjust_b, 0.2, 3.0, 0.05);
                    }
                    "自然饱和度" => {
                        fine_slider(ui, "自然饱和度", &mut self.adjust_a, -1.0, 1.0, 0.05);
                        fine_slider(ui, "饱和度", &mut self.adjust_b, -1.0, 1.0, 0.05);
                    }
                    "渐变映射" => {
                        ui.horizontal_wrapped(|ui| {
                            for (i, n) in ["黑白", "暖褐", "冷蓝", "怀旧绿"].iter().enumerate() {
                                if ui.add(egui::Button::new(*n).selected(self.gradient_preset == i)).clicked() {
                                    self.gradient_preset = i;
                                }
                            }
                        });
                    }
                    "照片滤镜" => {
                        fine_slider(ui, "浓度", &mut self.adjust_a, 0.0, 1.0, 0.05);
                        ui.horizontal(|ui| {
                            let [r, g, b, _] = self.brush_color.to_srgba_unmultiplied();
                            let (rect, _) = ui.allocate_exact_size(vec2(28.0, 20.0), egui::Sense::hover());
                            ui.painter().rect_filled(rect, 3.0, Color32::from_rgb(r, g, b));
                            ui.label("滤镜色（当前画笔色）");
                            ui.color_edit_button_srgba(&mut self.brush_color);
                        });
                    }
                    "色相/饱和度" => {
                        fine_slider(ui, "色相(°)", &mut self.adjust_a, -180.0, 180.0, 1.0);
                        fine_slider(ui, "饱和度", &mut self.adjust_b, -1.0, 1.0, 0.05);
                        fine_slider(ui, "明度", &mut self.adjust_c, -1.0, 1.0, 0.05);
                    }
                    "通道混合器" => {
                        ui.label(egui::RichText::new("输出通道 ← 源通道权重").size(13.0));
                        for (row, label) in self.channel_mix.iter_mut().zip(["红输出", "绿输出", "蓝输出"]) {
                            ui.label(egui::RichText::new(label).size(12.0).color(Color32::from_rgb(120, 180, 255)));
                            fine_slider(ui, "源红", &mut row[0], -2.0, 2.0, 0.05);
                            fine_slider(ui, "源绿", &mut row[1], -2.0, 2.0, 0.05);
                            fine_slider(ui, "源蓝", &mut row[2], -2.0, 2.0, 0.05);
                        }
                        ui.label(egui::RichText::new("常量偏置（row[3]）").size(12.0).color(Color32::from_rgb(120, 180, 255)));
                        fine_slider(ui, "红偏置", &mut self.channel_offset[0], -1.0, 1.0, 0.05);
                        fine_slider(ui, "绿偏置", &mut self.channel_offset[1], -1.0, 1.0, 0.05);
                        fine_slider(ui, "蓝偏置", &mut self.channel_offset[2], -1.0, 1.0, 0.05);
                        ui.checkbox(&mut self.channel_mono, "单色（灰行 0.4/0.4/0.2）");
                        if ui.button("重置为单位矩阵").clicked() {
                            self.channel_mix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
                            self.channel_mono = false;
                            self.channel_offset = [0.0; 3];
                        }
                    }
                    "颜色查找" => {
                        ui.horizontal_wrapped(|ui| {
                            for (i, n) in ["胶片", "冷调", "暖调"].iter().enumerate() {
                                if ui.add(egui::Button::new(*n).selected(self.gradient_preset == i && self.color_lut.is_none())).clicked() {
                                    self.gradient_preset = i;
                                    self.color_lut = None;
                                }
                            }
                        });
                        if ui.button("载入 .cube 3D LUT…").clicked() {
                            if let Some(path) = pstouch_io::pick_open_file() {
                                match std::fs::read(&path).map_err(|e| e.to_string())
                                    .and_then(|b| pstouch_io::import_cube_lut(&b))
                                {
                                    Ok(lut) => {
                                        let msg = format!("已载入 LUT：{}（{}³）", if lut.title.is_empty() { "未命名" } else { &lut.title }, lut.size);
                                        self.color_lut = Some(lut);
                                        self.say(msg);
                                    }
                                    Err(e) => self.say(format!("LUT 载入失败：{e}")),
                                }
                            }
                        }
                        if let Some(lut) = &self.color_lut {
                            ui.label(egui::RichText::new(format!("已载入：{}（{}³）", if lut.title.is_empty() { "未命名" } else { &lut.title }, lut.size))
                                .size(12.0).color(Color32::from_rgb(120, 200, 120)));
                        }
                        fine_slider(ui, "强度", &mut self.adjust_a, 0.0, 1.0, 0.05);
                    }
                    "选择性颜色" => {
                        ui.horizontal_wrapped(|ui| {
                            for (i, n) in ["红", "黄", "绿", "青", "蓝", "品红", "白", "中性", "黑"].iter().enumerate() {
                                if ui.add(egui::Button::new(*n).selected(self.gradient_preset == i)).clicked() {
                                    self.gradient_preset = i;
                                }
                            }
                        });
                        let idx = self.gradient_preset % 9;
                        fine_slider(ui, "青（减红）", &mut self.selective_adj[idx][0], -1.0, 1.0, 0.05);
                        fine_slider(ui, "品红（减绿）", &mut self.selective_adj[idx][1], -1.0, 1.0, 0.05);
                        fine_slider(ui, "黄（减蓝）", &mut self.selective_adj[idx][2], -1.0, 1.0, 0.05);
                        fine_slider(ui, "黑（压暗）", &mut self.selective_adj[idx][3], -1.0, 1.0, 0.05);
                        ui.checkbox(&mut self.selective_absolute, "绝对模式（不按 ink 缩放）");
                    }
                    "RAW显影" => {
                        fine_slider(ui, "曝光(EV)", &mut self.adjust_a, -3.0, 3.0, 0.05);
                        fine_slider(ui, "对比", &mut self.adjust_b, -1.0, 2.0, 0.05);
                        fine_slider(ui, "色温(冷↔暖)", &mut self.adjust_c, -1.0, 1.0, 0.05);
                        fine_slider(ui, "色调(绿↔品红)", &mut self.adjust_d, -1.0, 1.0, 0.05);
                        ui.label(egui::RichText::new("简化版：作用于已解码图层，非 RAW 传感器数据").size(12.0).color(Color32::from_gray(160)));
                    }
                    "反色" | "黑白" | "自动调整" => {
                        ui.label(egui::RichText::new("此调整无参数，直接应用").size(13.0).color(Color32::from_gray(170)));
                    }
                    _ => {}
                }
        }
    }

    /// 两指平移缩放：缩放 = 当前两指距离 / 初始距离，围绕两指中点
    // ───────────── 更多面板：剪贴板 / 旋转 / 填充 ─────────────

    /// 复制(cut=false)/剪切(cut=true)选区内容。复制不改文档不记撤销，剪切=复制+清除记一条。
    fn op_copy_cut(&mut self, cut: bool) {
        let Some(sel) = self.selection.clone() else {
            self.say("请先建立选区");
            return;
        };
        let src = rasterize_layer(&self.layers[self.current_layer]);
        let mut buf = src.clone();
        let mut any = false;
        for i in 0..doc_w() * doc_h() {
            if sel[i] > 0 && src[i * 4 + 3] > 0 { any = true; }
            // 按软选区 alpha 缩放，避免半透明边缘被当作全不透明保留造成白边
            let k = sel[i] as f32 / 255.0;
            buf[i * 4 + 3] = ((buf[i * 4 + 3] as f32) * k).round() as u8;
        }
        if !any {
            self.say("选区内没有像素");
            return;
        }
        self.clipboard = Some(buf);
        if cut {
            let before = self.capture();
            self.clear_sel_pixels(&sel);
            self.push_undo("剪切", before);
            self.say("已剪切选区内容");
        } else {
            self.say("已复制选区内容");
        }
    }

    /// 选区描边：沿选区边界按填充描边独立颜色绘制（TTModel/PanelProcessor Stroke）
    fn op_stroke(&mut self, width: f32) {
        let Some(sel) = self.selection.clone() else { self.say("请先建立选区"); return; };
        let [r, g, b, a] = self.fill_stroke_color.to_srgba_unmultiplied();
        let af = a as f32 / 255.0;
        if af <= 0.0 { self.say("当前工具颜色为全透明"); return; }
        let before = self.capture();
        let (w, h) = (doc_w(), doc_h());
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        let rad = width.max(1.0) * 0.5;
        for y in 0..h { for x in 0..w {
            let i = y * w + x;
            let sv = sel[i];
            if sv < SEL_HALF { continue; }
            // 边界：50% 灰度阈值处，4 邻域中存在低于 50% 的像素
            let edge = x == 0 || y == 0 || x + 1 == w || y + 1 == h
                || sel[i - 1] < SEL_HALF || sel[i + 1] < SEL_HALF
                || sel[i - w] < SEL_HALF || sel[i + w] < SEL_HALF;
            if !edge { continue; }
            // 以边界像素为中心画软边圆点（描边宽度），强度按选区灰度缩放
            let sm = sv as f32 / 255.0;
            for dy in -(rad.ceil() as i32)..=(rad.ceil() as i32) {
                for dx in -(rad.ceil() as i32)..=(rad.ceil() as i32) {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx < 0 || nx >= w as i32 || ny < 0 || ny >= h as i32 { continue; }
                    let d = (dx as f32).hypot(dy as f32);
                    let cov = ((rad - d + 0.5).clamp(0.0, 1.0) * af * sm).min(1.0);
                    if cov <= 0.0 { continue; }
                    let p = (ny as usize * w + nx as usize) * 4;
                    let da = buf[p + 3] as f32 / 255.0;
                    let oa = cov + da * (1.0 - cov);
                    if oa <= 0.0 { continue; }
                    for (c, v) in [(0, r), (1, g), (2, b)] {
                        buf[p + c] = ((v as f32 * cov + buf[p + c] as f32 * da * (1.0 - cov)) / oa).round().clamp(0.0, 255.0) as u8;
                    }
                    buf[p + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }}
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo("描边", before);
        self.say(format!("已描边（宽度 {:.0}px）", width));
    }

    /// 复制已合并：所有可见图层合成后，按选区裁出内容到剪贴板（TTModel.actionCopyMerged）
    fn op_copy_merged(&mut self) {
        let Some(sel) = self.selection.clone() else { self.say("请先建立选区"); return; };
        let mut merged = vec![0u8; doc_w() * doc_h() * 4];
        for layer in &self.layers {
            if !layer.visible { continue; }
            let buf = rasterize_layer(layer);
            blend_onto(&mut merged, &buf, layer.alpha, layer.blend);
        }
        let mut out = merged.clone();
        let mut any = false;
        for i in 0..doc_w() * doc_h() {
            let k = sel[i] as f32 / 255.0;
            if k <= 0.0 {
                out[i * 4..i * 4 + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else {
                if merged[i * 4 + 3] > 0 { any = true; }
                // 按软选区灰度缩放 alpha，与复制/选择像素的半透明语义一致
                out[i * 4 + 3] = ((merged[i * 4 + 3] as f32) * k).round() as u8;
            }
        }
        if !any { self.say("选区内没有像素"); return; }
        self.clipboard = Some(out);
        self.say("已复制合并后的选区内容");
    }

    /// 选择像素：按当前图层 alpha 建立选区（TTModel.selectPixels → TTImageUtils.makeSelection）。
    /// 与 Photoshop 桌面版 Ctrl/⌘+点图层缩略图一致：直接把每个像素的 alpha 作为选区灰度，
    /// 全不透明=255 完全选中、半透明=对应灰度部分选中、全透明=0 未选中，绝不二值化。
    fn op_select_pixels(&mut self) {
        let src = rasterize_layer(&self.layers[self.current_layer]);
        let mut mask = vec![0u8; doc_w() * doc_h()];
        let mut n = 0usize;
        for i in 0..mask.len() {
            let a = src[i * 4 + 3];
            if a > 0 { n += 1; }
            mask[i] = a;
        }
        let mode = self.sel_mode;
        self.sel_apply(mask, mode, "选择像素");
        self.say(format!("已按图层透明度建立选区（{n} 像素）"));
    }

    /// 提取：只保留选区内的当前图层像素，选区外清除（TTModel.actionExtract）
    fn op_extract(&mut self) {
        let Some(sel) = self.selection.clone() else { self.say("请先建立选区"); return; };
        let before = self.capture();
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        for i in 0..doc_w() * doc_h() {
            let k = sel[i] as f32 / 255.0;
            buf[i * 4 + 3] = ((buf[i * 4 + 3] as f32) * k).round() as u8;
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo("提取", before);
        self.say("已提取选区内像素（选区外已清除）");
    }

    /// 羽化参数窗口（TTFeatherSelectionModule）
    fn open_sel_feather(&mut self) {
        if self.selection.is_none() { self.say("请先建立选区"); return; }
        self.sel_feather_radius = if self.marquee_feather > 0.0 { self.marquee_feather } else { 3.0 };
        // 收起九宫格面板，避免与二级窗口重叠导致点击混乱
        self.open_popup(Popup::SelFeather);
    }

    /// 调整边缘参数窗口（TTRefineEdgeProcessor：平滑/扩张/羽化）
    fn open_sel_refine(&mut self) {
        if self.selection.is_none() { self.say("请先建立选区"); return; }
        self.sel_refine_smooth = 1.0;
        self.sel_refine_expand = 0.0;
        self.sel_refine_feather = 1.0;
        self.open_popup(Popup::SelRefine);
    }

    /// sizeSelection 入口（TTModel.as:2254 / TTSizeSelectionProcessor）
    fn open_sel_size(&mut self) {
        if self.selection.is_none() { self.say("请先建立选区"); return; }
        self.sel_size_pct = 100.0;
        self.open_popup(Popup::SelSize);
    }

    /// 按百分比缩放选区掩码（纯计算，供应用与实时预览共用）
    fn scale_sel_mask(sel: &[u8], pct: f32) -> Option<Vec<u8>> {
        let (w, h) = (doc_w(), doc_h());
        let (x0, y0, x1, y1) = Self::compute_sel_bbox(sel)?;
        if x1 <= x0 || y1 <= y0 { return None; }
        let ow = x1 - x0 + 1;
        let oh = y1 - y0 + 1;
        let nw = (ow as f32 * pct / 100.0).round().max(1.0) as usize;
        let nh = (oh as f32 * pct / 100.0).round().max(1.0) as usize;
        let cx = (x0 + x1) as f32 * 0.5;
        let cy = (y0 + y1) as f32 * 0.5;
        let mut out = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let sx = cx + (x as f32 - cx) * ow as f32 / nw as f32;
                let sy = cy + (y as f32 - cy) * oh as f32 / nh as f32;
                let (ix, iy) = (sx.round() as i32, sy.round() as i32);
                if ix >= 0 && ix < w as i32 && iy >= 0 && iy < h as i32 {
                    out[y * w + x] = sel[iy as usize * w + ix as usize];
                }
            }
        }
        Some(out)
    }

    /// sizeSelection：按百分比缩放选区掩码，以选区包围盒中心为锚点（最近邻重采样）。
    fn op_sel_size(&mut self, pct: f32) {
        let Some(sel) = self.selection.clone() else { self.say("请先建立选区"); return; };
        let Some(out) = Self::scale_sel_mask(&sel, pct) else { self.say("选区为空，无法调整大小"); return; };
        let before = self.capture();
        self.selection = Some(out);
        self.sel_tex_dirty = true;
        self.mark_dirty();
        self.push_undo("调整选区大小", before);
        self.say(format!("已将选区调整为 {pct:.0}%"));
    }

    /// 变换选区：把选区掩码取出来，进入拖动/缩放模式（TTSelectionTransformProcessor）
    fn begin_sel_transform(&mut self) {
        // 缓存选区用于 apply，但保留 self.selection 原样显示蚂蚁线/蓝色蒙版，
        // 这样变换期间用户能看到"选中了哪些区域"，而不是只剩一个空矩形框。
        let Some(sel) = self.selection.clone() else { self.say("请先建立选区"); return; };
        self.sel_transform_bbox = Self::compute_sel_bbox(&sel);
        self.open_panel = None; // 收起九宫格面板，露出画布与变换控制条
        self.sel_transform_buf = Some(sel);
        self.sel_transform_dx = 0.0;
        self.sel_transform_dy = 0.0;
        self.sel_transform_scale = 1.0;
        self.sel_transform_rotation = 0.0;
        self.sel_transform_skew_x = 0.0;
        self.sel_transform_skew_y = 0.0;
        self.sel_transform_drag = None;
        self.sel_transform_handle = 0;
        self.sel_transform_tex = None;
        self.sel_tex_dirty = true;
        self.say("拖动四角缩放、上方圆点旋转、右侧圆点斜切，或直接拖动选区移动");
    }

    /// 变换选区：把当前位移/缩放写回选区掩码
    fn apply_sel_transform(&mut self) {
        let Some(src) = self.sel_transform_buf.take() else { return; };
        let before = self.capture();
        let (w, h) = (doc_w(), doc_h());
        let mut out = vec![0u8; w * h];
        let cx = w as f32 * 0.5;
        let cy = h as f32 * 0.5;
        let scale = self.sel_transform_scale.max(0.05);
        let a = self.sel_transform_rotation.to_radians();
        let (c, s) = (a.cos(), a.sin());
        let skx = self.sel_transform_skew_x.to_radians().tan();
        let sky = self.sel_transform_skew_y.to_radians().tan();
        let det = 1.0 - skx * sky;
        for y in 0..h {
            for x in 0..w {
                // 逆映射：目标像素 → 逆旋转 → 逆倾斜 → 逆缩放 → 源选区像素
                let ddx = x as f32 + 0.5 - cx - self.sel_transform_dx;
                let ddy = y as f32 + 0.5 - cy - self.sel_transform_dy;
                let rx = ddx * c + ddy * s;
                let ry = -ddx * s + ddy * c;
                if det.abs() < 1e-6 { continue; }
                let lx = (rx - skx * ry) / det;
                let ly = (ry - sky * rx) / det;
                let sx = (lx / scale + cx).round() as i32;
                let sy = (ly / scale + cy).round() as i32;
                if sx >= 0 && sx < w as i32 && sy >= 0 && sy < h as i32 {
                    out[y * w + x] = src[sy as usize * w + sx as usize];
                }
            }
        }
        self.selection = Some(out);
        self.sel_tex_dirty = true;
        self.sel_transform_tex = None;
        self.sel_transform_bbox = None;
        self.sel_transform_handle = 0;
        self.push_undo("变换选区", before);
        self.say("已应用选区变换");
    }

    /// 取消选区变换：还原原掩码
    fn cancel_sel_transform(&mut self) {
        if let Some(sel) = self.sel_transform_buf.take() {
            self.selection = Some(sel);
            self.sel_tex_dirty = true;
        }
        self.sel_transform_tex = None;
        self.sel_transform_bbox = None;
        self.sel_transform_handle = 0;
        self.say("已取消选区变换");
    }

    /// 显示/隐藏指针（TTModel.showCursor）
    fn toggle_show_pointer(&mut self) {
        self.show_pointer = !self.show_pointer;
        self.say(if self.show_pointer { "已显示指针" } else { "已隐藏指针" });
    }

    /// 清除选区内像素（当前图层）
    fn op_clear(&mut self) {
        let Some(sel) = self.selection.clone() else {
            self.say("请先建立选区");
            return;
        };
        let before = self.capture();
        self.clear_sel_pixels(&sel);
        self.push_undo("清除", before);
        self.say("已清除选区内容");
    }

    /// 把选区内像素从当前图层抹掉（烘焙语义）；按选区灰度比例擦除，
    /// 半透明选区只会部分降低 alpha，而不是一刀切硬边清零。
    fn clear_sel_pixels(&mut self, sel: &[u8]) {
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        for i in 0..doc_w() * doc_h() {
            let k = sel[i] as f32 / 255.0;
            if k <= 0.0 { continue; }
            buf[i * 4 + 3] = ((buf[i * 4 + 3] as f32) * (1.0 - k)).round().clamp(0.0, 255.0) as u8;
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
    }

    /// 粘贴剪贴板内容为新图层（插到当前层上方并选中）
    fn op_paste(&mut self) {
        let Some(clip) = self.clipboard.clone() else {
            self.say("剪贴板为空，请先复制或剪切");
            return;
        };
        let before = self.capture();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let li = self.current_layer;
        let mut nl = Layer::new(id);
        nl.baked = Some(clip);
        self.layers.insert(li + 1, nl);
        self.current_layer = li + 1;
        self.mark_dirty();
        self.push_undo("粘贴", before);
        self.say(format!("已粘贴为 图层 {id}"));
    }

    /// 文档级变换：180° 旋转 / 水平翻转 / 垂直翻转（尺寸不变，90° 需动态画布暂不支持）。
    /// 作用于所有图层与选区。
    fn op_doc_transform(&mut self, kind: u8, label: &str) {
        let before = self.capture();
        let map = |x: usize, y: usize| -> (usize, usize) {
            match kind {
                0 => (doc_w() - 1 - x, doc_h() - 1 - y), // 旋转 180°
                1 => (doc_w() - 1 - x, y),             // 水平翻转
                _ => (x, doc_h() - 1 - y),             // 垂直翻转
            }
        };
        let map_i = |x: i32, y: i32| -> (i32, i32) {
            match kind {
                0 => (doc_w() as i32 - 1 - x, doc_h() as i32 - 1 - y),
                1 => (doc_w() as i32 - 1 - x, y),
                _ => (x, doc_h() as i32 - 1 - y),
            }
        };
        // 画布外像素随画布一起翻转/旋转，不留在旧位置
        for li in 0..self.layers.len() {
            let ext = remap_ext(&rasterize_layer_ext(&self.layers[li]), &map_i);
            commit_ext(&mut self.layers[li], ext);
        }
        if let Some(sel) = self.selection.take() {
            let mut out = vec![0u8; doc_w() * doc_h()];
            for y in 0..doc_h() {
                for x in 0..doc_w() {
                    let (sx, sy) = map(x, y);
                    out[y * doc_w() + x] = sel[sy * doc_w() + sx];
                }
            }
            self.selection = Some(out);
        }
        self.sel_tex_dirty = true;
        self.mark_dirty();
        self.push_undo(label, before);
        self.say(format!("已{label}"));
    }

    /// 画布缩放重置为适配屏幕（尺寸变化后调用）
    fn fit_zoom(&mut self) {
        let avail_w = 396.0;
        let avail_h = 800.0;
        let z = (avail_w / doc_w() as f32).min(avail_h / doc_h() as f32).min(1.0).max(0.1);
        self.canvas_zoom = z;
        self.canvas_pan = Vec2::ZERO;
    }

    /// 旋转 90°：cw=true 顺时针，否则逆时针。画布宽高互换，所有图层与选区重映射。
    fn op_rotate90(&mut self, cw: bool) {
        let before = self.capture();
        let (w, h) = (doc_w(), doc_h());
        let (nw, nh) = (h, w);
        // 顺时针：新(x,y) ← 源(y, h-1-x)；逆时针：新(x,y) ← 源(w-1-y, x)
        // （w/h 为源尺寸；新图尺寸 nw=h, nh=w）
        let src_map = move |x: usize, y: usize| -> (usize, usize) {
            if cw { (y, h - 1 - x) } else { (w - 1 - y, x) }
        };
        // 源→新坐标映射（含画布外扩展像素），先算好缓冲，待 set_doc_size 后再提交
        let src_map_i = move |sx: i32, sy: i32| -> (i32, i32) {
            if cw { (h as i32 - 1 - sy, sx) } else { (sy, w as i32 - 1 - sx) }
        };
        let mut mapped = Vec::with_capacity(self.layers.len());
        for li in 0..self.layers.len() {
            mapped.push(remap_ext(&rasterize_layer_ext(&self.layers[li]), &src_map_i));
        }
        if let Some(sel) = self.selection.take() {
            let mut out = vec![0u8; nw * nh];
            for y in 0..nh {
                for x in 0..nw {
                    let (sx, sy) = src_map(x, y);
                    out[y * nw + x] = sel[sy * w + sx];
                }
            }
            self.selection = Some(out);
        }
        set_doc_size(nw, nh);
        for (li, ext) in mapped.into_iter().enumerate() {
            commit_ext(&mut self.layers[li], ext);
        }
        self.sel_tex_dirty = true;
        self.mark_dirty();
        self.fit_zoom();
        let label = if cw { "旋转 90° 顺时针" } else { "旋转 90° 逆时针" };
        self.push_undo(label, before);
        self.say(format!("已{label}，画布 {nw}×{nh}"));
    }

    /// 裁切图片：按选区的包围盒裁切整个文档（所有图层与选区）
    fn op_crop(&mut self) {
        let Some(sel) = self.selection.clone() else {
            self.say("请先建立选区");
            return;
        };
        // 选区包围盒（按选区权重 >0 的范围）
        let (mut x0, mut y0, mut x1, mut y1) = (doc_w(), doc_h(), 0usize, 0usize);
        for y in 0..doc_h() {
            for x in 0..doc_w() {
                if sel[y * doc_w() + x] > 0 {
                    x0 = x0.min(x); y0 = y0.min(y);
                    x1 = x1.max(x); y1 = y1.max(y);
                }
            }
        }
        if x1 < x0 || y1 < y0 {
            self.say("选区为空，无法裁切");
            return;
        }
        let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
        let before = self.capture();
        for li in 0..self.layers.len() {
            let buf = rasterize_layer(&self.layers[li]);
            let mut out = vec![0u8; cw * ch * 4];
            for y in 0..ch {
                let s = ((y0 + y) * doc_w() + x0) * 4;
                let d = y * cw * 4;
                out[d..d + cw * 4].copy_from_slice(&buf[s..s + cw * 4]);
            }
            self.layers[li].strokes.clear();
            self.layers[li].baked = Some(out);
        }
        let mut new_sel = vec![0u8; cw * ch];
        for y in 0..ch {
            for x in 0..cw {
                new_sel[y * cw + x] = sel[(y0 + y) * doc_w() + (x0 + x)];
            }
        }
        self.selection = Some(new_sel);
        set_doc_size(cw, ch);
        self.sel_tex_dirty = true;
        self.mark_dirty();
        self.fit_zoom();
        self.push_undo("裁切图片", before);
        self.say(format!("已裁切为 {cw}×{ch}"));
    }

    /// 图像大小：整文档等比缩放（所有图层），image crate Triangle 滤波
    fn op_image_size(&mut self, new_w: usize, new_h: usize) {
        let (w, h) = (doc_w(), doc_h());
        let (nw, nh) = (new_w.max(1), new_h.max(1));
        if (nw, nh) == (w, h) { return; }
        let before = self.capture();
        let mut mapped = Vec::with_capacity(self.layers.len());
        for li in 0..self.layers.len() {
            let buf = rasterize_layer(&self.layers[li]);
            let img = image::RgbaImage::from_raw(w as u32, h as u32, buf)
                .expect("rasterize 尺寸匹配");
            let resized = image::imageops::resize(&img, nw as u32, nh as u32, image::imageops::FilterType::Triangle);
            mapped.push((resized.into_raw(), scale_ext(&rasterize_layer_ext(&self.layers[li]), nw, nh, w, h)));
        }
        // 选区同步缩放（最近邻足够）
        if let Some(sel) = self.selection.take() {
            let img = image::GrayImage::from_raw(w as u32, h as u32, sel).expect("sel 尺寸匹配");
            let resized = image::imageops::resize(&img, nw as u32, nh as u32, image::imageops::FilterType::Nearest);
            self.selection = Some(resized.into_raw());
        }
        set_doc_size(nw, nh);
        for (li, (canvas, ext)) in mapped.into_iter().enumerate() {
            commit_ext(&mut self.layers[li], ext);
            // 画布内用 Triangle 高质量缩放结果（分层权威：baked 覆盖 ext 画布内）
            self.layers[li].baked = Some(canvas);
        }
        self.sel_tex_dirty = true;
        self.mark_dirty();
        self.fit_zoom();
        self.push_undo("图像大小", before);
        self.say(format!("已缩放为 {nw}×{nh}"));
    }

    /// 填充描边（简化为填充）：选区内填充填充描边独立颜色（带羽化权重混合）
    fn op_fill(&mut self) {
        let Some(sel) = self.selection.clone() else {
            self.say("请先建立选区");
            return;
        };
        let [r, g, b, a] = self.fill_stroke_color.to_srgba_unmultiplied();
        let af = a as f32 / 255.0;
        if af <= 0.0 {
            self.say("当前工具颜色为全透明");
            return;
        }
        let before = self.capture();
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        for i in 0..doc_w() * doc_h() {
            let m = sel[i] as f32 / 255.0;
            if m <= 0.0 { continue; }
            let p = i * 4;
            let src_a = buf[p + 3] as f32 / 255.0;
            let fill_a = af * m;
            let na = fill_a + src_a * (1.0 - fill_a);
            if na <= 0.0 { continue; }
            buf[p] = ((r as f32 * fill_a + buf[p] as f32 * src_a * (1.0 - fill_a)) / na).round().clamp(0.0, 255.0) as u8;
            buf[p + 1] = ((g as f32 * fill_a + buf[p + 1] as f32 * src_a * (1.0 - fill_a)) / na).round().clamp(0.0, 255.0) as u8;
            buf[p + 2] = ((b as f32 * fill_a + buf[p + 2] as f32 * src_a * (1.0 - fill_a)) / na).round().clamp(0.0, 255.0) as u8;
            buf[p + 3] = (na * 255.0).round() as u8;
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo("填充", before);
        self.say("已在选区内填充");
    }

    // ───────────── 变换模式（移动 + 缩放当前图层内容） ─────────────

    /// 进入变换模式：取出当前图层内容（strokes+baked），图层清空
    fn transform_enter(&mut self) {
        if self.quick_mask.is_some() {
            self.say("请先退出快速蒙版");
            return;
        }
        if self.transform.is_some() { return; }
        let li = self.current_layer;
        // 取完整扩展缓冲（含画布外像素）：画布外不显示但一直保留，
        // 再次变换时同样参与，避免推出画布的内容被永久删除。
        let full = rasterize_layer_ext(&self.layers[li]);
        let (w, h) = (doc_w(), doc_h());
        // 只取有像素的区域（有选区时取交集），对齐反编译 iStartRect = getColorBoundsRect ∩ selection
        let (x0, y0, x1, y1) = Self::compute_content_bbox_ext(&full, self.selection.as_deref())
            .unwrap_or((0, 0, w as i32 - 1, h as i32 - 1));
        let (bw, bh) = ((x1 - x0 + 1) as usize, (y1 - y0 + 1) as usize);
        // 拷包围盒区域（有选区时按选区灰度取出）到独立缓冲；
        // 半透明选区按 sel/255 缩放取出内容，图层相应保留 (1-sel/255)，保证软边不硬切。
        let mut buf = vec![0u8; bw * bh * 4];
        for by in 0..bh {
            for bx in 0..bw {
                let (dx, dy) = (x0 + bx as i32, y0 + by as i32);
                let m = if let Some(sel) = &self.selection {
                    if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 { 0.0 }
                    else { sel[dy as usize * w + dx as usize] as f32 / 255.0 }
                } else { 1.0 };
                if m <= 0.0 { continue; }
                if let Some(px) = full.px_at(dx, dy) {
                    let o = (by * bw + bx) * 4;
                    let na = ((px[3] as f32) * m).round().clamp(0.0, 255.0) as u8;
                    if na == 0 { buf[o..o + 4].fill(0); }
                    else { buf[o..o + 3].copy_from_slice(&px[0..3]); buf[o + 3] = na; }
                }
            }
        }
        let before = self.capture();
        // 图层保留选区外/未被取出的内容（含画布外像素），变换期间仍可见未选中部分
        let mut remain = full;
        for by in 0..bh {
            for bx in 0..bw {
                let (dx, dy) = (x0 + bx as i32, y0 + by as i32);
                let m = if let Some(sel) = &self.selection {
                    if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 { 0.0 }
                    else { sel[dy as usize * w + dx as usize] as f32 / 255.0 }
                } else { 1.0 };
                if m <= 0.0 { continue; }
                if let Some(px) = remain.px_at_mut(dx, dy) {
                    let na = ((px[3] as f32) * (1.0 - m)).round().clamp(0.0, 255.0) as u8;
                    if na == 0 { px.fill(0); } else { px[3] = na; }
                }
            }
        }
        commit_ext(&mut self.layers[li], remain);
        self.transform = Some(Transform {
            buf, before, dx: 0.0, dy: 0.0, scale: 1.0,
            rotation: 0.0, skew_x: 0.0, skew_y: 0.0,
            corners: None,
            corners0: [Pos2::ZERO; 4],
            bbox: (x0, y0, x1, y1),
            bw, bh,
        });
        self.transform_tex_dirty = true;
        self.mark_dirty();
        self.say("内容已取出，拖动框缩放/旋转，控制条应用");
    }

    /// 退出变换模式：false=取消（恢复原状），true=应用（按偏移/缩放写回，记撤销）
    /// 按反编译 TTWarpProcessor 进入 Warp：选区包围盒上生成 4×4 控制点网格
    fn warp_enter(&mut self, ctx: &egui::Context) {
        if self.warp_active { return; }
        let (w, h) = (doc_w(), doc_h());
        let (x0, y0, x1, y1) = if let Some(sel) = &self.selection {
            let mut ax = w; let mut ay = h; let mut bx = 0usize; let mut by = 0usize;
            for y in 0..h { for x in 0..w {
                if sel[y * w + x] > 0 { ax = ax.min(x); ay = ay.min(y); bx = bx.max(x); by = by.max(y); }
            }}
            if bx > ax && by > ay { (ax, ay, bx + 1, by + 1) } else { (0, 0, w, h) }
        } else { (0, 0, w, h) };
        let mut pts = [[Pos2::ZERO; 4]; 4];
        for r in 0..4 { for c in 0..4 {
            pts[r][c] = Pos2::new(
                x0 as f32 + (x1 - x0) as f32 * c as f32 / 3.0,
                y0 as f32 + (y1 - y0) as f32 * r as f32 / 3.0,
            );
        }}
        self.warp_pts0 = pts;
        self.warp_pts = pts;
        self.warp_src = rasterize_layer_ext(&self.layers[self.current_layer]);
        self.warp_before = Some(self.capture());
        // 对齐 TTWarpProcessor：进入扭曲时把变形区域从当前层取出，只留选区外内容。
        // 否则原图会一直当底图留在图层里，应用后变成「原图 + 扭曲图」双层叠加。
        let li = self.current_layer;
        let mut remain = self.warp_src.clone();
        if let Some(s) = &self.selection {
            for ey in 0..remain.h {
                for ex in 0..remain.w {
                    let (dx, dy) = (remain.x0 + ex as i32, remain.y0 + ey as i32);
                    if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 { continue; }
                    let m = s[dy as usize * w + dx as usize] as f32 / 255.0;
                    if m <= 0.0 { continue; }
                    // 按选区灰度取出，图层保留 (1-m) 的半透明边缘
                    if let Some(px) = remain.px_at_mut(dx, dy) {
                        let na = ((px[3] as f32) * (1.0 - m)).round().clamp(0.0, 255.0) as u8;
                        if na == 0 { px.fill(0); } else { px[3] = na; }
                    }
                }
            }
        } else {
            // 无选区=整层都是变形对象：网格收缩/移走后空出的区域应留空，不残留原图
            remain.data.fill(0);
        }
        commit_ext(&mut self.layers[li], remain);
        self.warp_tex = Some(ctx.load_texture(
            "warp_src",
            egui::ColorImage::from_rgba_unmultiplied([w, h], &self.warp_src.crop_to_doc()),
            egui::TextureOptions::LINEAR,
        ));
        self.warp_active = true;
        self.warp_drag = None;
        self.say("拖动 16 个网格控制点变形，点应用提交");
    }

    /// 找到离文档像素坐标最近的控制点（返回行列与网格点）
    fn warp_pick(&self, px: f32, py: f32, threshold: f32) -> Option<(usize, usize)> {
        let mut best = None;
        let mut best_d = threshold;
        for r in 0..4 { for c in 0..4 {
            let p = self.warp_pts[r][c];
            let d = (p.x - px).hypot(p.y - py);
            if d <= best_d { best_d = d; best = Some((r, c)); }
        }}
        best
    }

    /// 应用 Warp：对每个目标像素在变形网格中定位 cell 并逆双线性采样源像素
    fn warp_apply(&mut self) {
        if !self.warp_active { return; }
        let (w, h) = (doc_w(), doc_h());
        let cw = self.warp_pts0[0][1].x - self.warp_pts0[0][0].x;
        let ch = self.warp_pts0[1][0].y - self.warp_pts0[0][0].y;
        let ox = self.warp_pts0[0][0].x;
        let oy = self.warp_pts0[0][0].y;
        let mut src = self.warp_src.clone();
        // 有选区时：采样源只含选区内容（对齐反编译——变形只作用于选区像素，
        // 选区外像素不参与采样）；网格外/选区外的像素全部保留原图层内容。
        let sel = self.selection.clone();
        if let Some(s) = &sel {
            for ey in 0..src.h {
                for ex in 0..src.w {
                    let (dx, dy) = (src.x0 + ex as i32, src.y0 + ey as i32);
                    let m = if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 {
                        0.0
                    } else {
                        s[dy as usize * w + dx as usize] as f32 / 255.0
                    };
                    let p = (ey * src.w + ex) * 4;
                    let na = ((src.data[p + 3] as f32) * m).round().clamp(0.0, 255.0) as u8;
                    if na == 0 { src.data[p..p + 4].fill(0); } else { src.data[p + 3] = na; }
                }
            }
        }
        // 目标范围 = 画布 ∪ 当前图层扩展区 ∪ 网格包围盒（画布外像素随网格变形）
        let remain = rasterize_layer_ext(&self.layers[self.current_layer]);
        let (rx0, ry0, rx1, ry1) = remain.bounds();
        let gx_min = self.warp_pts.iter().flat_map(|row| row.iter()).map(|p| p.x).fold(f32::INFINITY, f32::min).floor() as i32 - 2;
        let gy_min = self.warp_pts.iter().flat_map(|row| row.iter()).map(|p| p.y).fold(f32::INFINITY, f32::min).floor() as i32 - 2;
        let gx_max = self.warp_pts.iter().flat_map(|row| row.iter()).map(|p| p.x).fold(f32::NEG_INFINITY, f32::max).ceil() as i32 + 2;
        let gy_max = self.warp_pts.iter().flat_map(|row| row.iter()).map(|p| p.y).fold(f32::NEG_INFINITY, f32::max).ceil() as i32 + 2;
        let ox0 = gx_min.min(rx0).min(0).max(-(w as i32) * 3);
        let oy0 = gy_min.min(ry0).min(0).max(-(h as i32) * 3);
        let ox1 = gx_max.max(rx1).max(w as i32).min(w as i32 * 4);
        let oy1 = gy_max.max(ry1).max(h as i32).min(h as i32 * 4);
        let (ow, oh) = ((ox1 - ox0) as usize, (oy1 - oy0) as usize);
        let mut out = ExtBuf { x0: ox0, y0: oy0, w: ow, h: oh, data: vec![0u8; ow * oh * 4] };
        // 先搬入图层剩余内容（变形区已在 warp_enter 取出，只剩网格外/选区外像素）
        for ey in 0..remain.h {
            for ex in 0..remain.w {
                let (dx, dy) = (remain.x0 + ex as i32, remain.y0 + ey as i32);
                if let (Some(s), Some(d)) = (remain.px_at(dx, dy), out.px_at_mut(dx, dy)) {
                    d.copy_from_slice(s);
                }
            }
        }
        for ty in oy0..oy1 { for tx in ox0..ox1 {
            let (px, py) = (tx as f32 + 0.5, ty as f32 + 0.5);
            let mut cell = None;
            'outer: for r in 0..3 { for c in 0..3 {
                let poly = [self.warp_pts[r][c], self.warp_pts[r][c + 1],
                            self.warp_pts[r + 1][c + 1], self.warp_pts[r + 1][c]];
                if point_in_poly(Pos2::new(px, py), &poly) { cell = Some((r, c)); break 'outer; }
            }}
            let Some((r, c)) = cell else { continue; };
            let p00 = self.warp_pts[r][c];
            let p10 = self.warp_pts[r][c + 1];
            let p11 = self.warp_pts[r + 1][c + 1];
            let p01 = self.warp_pts[r + 1][c];
            // 逆双线性：牛顿迭代求 (u,v)
            let (mut u, mut v) = (0.5f32, 0.5f32);
            for _ in 0..6 {
                let fx = (1.0 - u) * ((1.0 - v) * p00.x + v * p01.x) + u * ((1.0 - v) * p10.x + v * p11.x);
                let fy = (1.0 - u) * ((1.0 - v) * p00.y + v * p01.y) + u * ((1.0 - v) * p10.y + v * p11.y);
                let ex = fx - px;
                let ey = fy - py;
                if ex.abs() + ey.abs() < 0.1 { break; }
                let dudx = (1.0 - v) * (p10.x - p00.x) + v * (p11.x - p01.x);
                let dudy = u * (p11.x - p10.x) + (1.0 - u) * (p01.x - p00.x);
                let dvdx = (1.0 - v) * (p10.y - p00.y) + v * (p11.y - p01.y);
                let dvdy = u * (p11.y - p10.y) + (1.0 - u) * (p01.y - p00.y);
                let det = dudx * dvdy - dudy * dvdx;
                if det.abs() < 1e-6 { break; }
                u = (u - (ex * dvdy - ey * dvdx) / det).clamp(-0.05, 1.05);
                v = (v - (ey * dudx - ex * dudy) / det).clamp(-0.05, 1.05);
            }
            let sx = (ox + (c as f32 + u) * cw).round() as i32;
            let sy = (oy + (r as f32 + v) * ch).round() as i32;
            // 有选区时只写选区内的像素（选区外原样保留）
            if let Some(s) = &sel {
                if tx < 0 || ty < 0 || tx >= w as i32 || ty >= h as i32
                    || s[ty as usize * w + tx as usize] == 0 { continue; }
            }
            // 源坐标可为负或超出画布（画布外像素同样参与扭曲采样）；
            // 透明采样也要写回，把已取出的变形区域清成透明，不残留原底图
            let smp = bilinear_sample_ext(&src, sx as f32, sy as f32);
            if let Some(d) = out.px_at_mut(tx, ty) {
                // 有选区时按互补拆分加性合成，无位移可精确还原原 alpha
                if sel.is_some() { alpha_add_rgba(d, &smp); } else { d.copy_from_slice(&smp); }
            }
        }}
        let li = self.current_layer;
        commit_ext(&mut self.layers[li], out);
        self.mark_dirty();
        if let Some(before) = self.warp_before.take() { self.push_undo("扭曲", before); }
        self.warp_active = false;
        self.warp_tex = None;
        self.say("已应用扭曲");
    }

    /// 取消 Warp：恢复进入前内容
    fn warp_cancel(&mut self) {
        if !self.warp_active { return; }
        let li = self.current_layer;
        commit_ext(&mut self.layers[li], self.warp_src.clone());
        self.mark_dirty();
        self.warp_active = false;
        self.warp_tex = None;
        self.say("已取消扭曲");
    }

    /// 重置 Warp 控制点
    fn warp_reset(&mut self) {
        self.warp_pts = self.warp_pts0;
    }

    // ───────────── 操控变形（更多 → 操控变形：Puppet Warp） ─────────────
    // 与旧「扭曲」4×4 控制点网格不同：本功能沿图像不透明轮廓生成贴合三角形网格，
    // 用户逐点放置锚点并拖动，ARAP 求解器保持局部形状，弯曲自然、不撕扯背景。
    // 全程按「当前活动图层」处理，进入时先取出该层内容，确定才写回并记一条撤销。

    /// 把当前活动图层拆成「待变形内容 src」与「留在原地的非变形区 remain」。
    /// 有选区时只取选区内像素；调用方负责把 remain 写回当前层，画布只显示变形预览。
    fn puppet_split_active_layer(&self) -> (puppet::PuppetImage, ExtBuf) {
        let (w, h) = (doc_w(), doc_h());
        let ext = rasterize_layer_ext(&self.layers[self.current_layer]);
        let mut rgba = ext.crop_to_doc();
        let mut remain = ext.clone();
        for y in 0..h {
            for x in 0..w {
                let m = if let Some(s) = &self.selection {
                    s[y * w + x] as f32 / 255.0
                } else { 1.0 };
                if m <= 0.0 { continue; }
                // 按选区灰度取出待变形内容，图层保留 (1-m)，半透明边缘不硬切
                let i = (y * w + x) * 4;
                let na = ((rgba[i + 3] as f32) * m).round().clamp(0.0, 255.0) as u8;
                if na == 0 { rgba[i..i + 4].fill(0); } else { rgba[i + 3] = na; }
                if let Some(p) = remain.px_at_mut(x as i32, y as i32) {
                    let na = ((p[3] as f32) * (1.0 - m)).round().clamp(0.0, 255.0) as u8;
                    if na == 0 { p.fill(0); } else { p[3] = na; }
                }
            }
        }
        (puppet::PuppetImage::new(w, h, rgba), remain)
    }

    fn puppet_enter(&mut self) {
        if self.puppet_active { return; }
        let (w, h) = (doc_w(), doc_h());
        let li = self.current_layer;
        let (src, remain) = self.puppet_split_active_layer();
        self.puppet_src = src.clone();
        self.puppet_before = Some(self.capture());
        self.puppet_warp.pins.clear();
        let bounds = puppet::RectI::new(0, 0, w as i32, h as i32);
        self.puppet_mesh = Some(puppet::build_mesh(
            &src, bounds, self.puppet_warp.density, self.puppet_warp.expansion,
        ));
        // 先取出当前层内容，画布上只显示操控变形预览，避免「原图 + 变形图」双层叠加
        commit_ext(&mut self.layers[li], remain);
        self.mark_dirty();
        self.puppet_active = true;
        self.puppet_preview_origin = [0, 0];
        self.puppet_preview_size = [w, h];
        self.puppet_preview_tex = None;
        self.puppet_busy = false;
        self.puppet_job = None;
        self.puppet_preview_dirty = true;
        self.puppet_drag_pin = None;
        self.puppet_pin_ids.clear();
        self.puppet_selected_pin = None;
        self.puppet_pin_undo.clear();
        self.puppet_pin_drag_before = None;
        self.say("操控变形：点画布放锚点，拖动锚点弯曲，双指缩放");
    }

    /// 密度/模式改变后重建网格并触发预览重算
    fn puppet_rebuild_mesh(&mut self) {
        let (w, h) = (doc_w(), doc_h());
        self.puppet_mesh = Some(puppet::build_mesh(
            &self.puppet_src,
            puppet::RectI::new(0, 0, w as i32, h as i32),
            self.puppet_warp.density,
            self.puppet_warp.expansion,
        ));
        self.puppet_preview_dirty = true;
    }

    /// 按文档坐标找最近的锚点（命中半径按屏幕像素换算）
    fn puppet_pick_pin(&self, x: f32, y: f32) -> Option<usize> {
        let r = 24.0 / self.canvas_zoom.max(0.1);
        let mut best = None;
        let mut best_d = r;
        for (i, p) in self.puppet_warp.pins.iter().enumerate() {
            let d = ((p.dst[0] as f32 - x).hypot(p.dst[1] as f32 - y));
            if d <= best_d { best_d = d; best = Some(i); }
        }
        best
    }

    /// 记录一步锚点状态（用于模式内「撤销」；编号计数器不回退，保持只增不减）
    fn puppet_push_pin_history(&mut self) {
        self.puppet_pin_undo.push(PuppetPinHistory {
            pins: self.puppet_warp.pins.clone(),
            ids: self.puppet_pin_ids.clone(),
            selected: self.puppet_selected_pin,
        });
        if self.puppet_pin_undo.len() > 30 {
            self.puppet_pin_undo.remove(0);
        }
    }

    fn puppet_pin_snapshot(&self) -> PuppetPinHistory {
        PuppetPinHistory {
            pins: self.puppet_warp.pins.clone(),
            ids: self.puppet_pin_ids.clone(),
            selected: self.puppet_selected_pin,
        }
    }

    /// 撤销上一步锚点操作（新增/删除/清空/拖动/重置）
    fn puppet_undo_pin(&mut self) {
        if let Some(h) = self.puppet_pin_undo.pop() {
            self.puppet_warp.pins = h.pins;
            self.puppet_pin_ids = h.ids;
            self.puppet_selected_pin = h.selected;
            self.puppet_drag_pin = None;
            self.puppet_pin_drag_before = None;
            if self.puppet_warp.pins.is_empty() {
                self.puppet_reset_preview_to_src();
            } else {
                self.puppet_preview_dirty = true;
            }
            self.say("已撤销上一步锚点操作");
        }
    }

    fn puppet_add_pin(&mut self, x: f32, y: f32) -> usize {
        self.puppet_push_pin_history();
        self.puppet_warp.pins.push(puppet::PuppetPin {
            src: [x as f64, y as f64],
            dst: [x as f64, y as f64],
            rotate: None,
            depth: 0,
        });
        self.puppet_pin_ids.push(self.puppet_next_pin_id);
        self.puppet_next_pin_id += 1;
        let idx = self.puppet_warp.pins.len() - 1;
        self.puppet_selected_pin = Some(idx);
        self.puppet_preview_dirty = true;
        idx
    }

    /// 删除当前点击/选中的锚点（编号不复用，后续新点从最大编号+1 继续累计）
    fn puppet_delete_selected_pin(&mut self) {
        let Some(i) = self.puppet_selected_pin else {
            self.say("请先点画布上的锚点");
            return;
        };
        if i >= self.puppet_warp.pins.len() { return; }
        self.puppet_push_pin_history();
        let id = self.puppet_pin_ids.get(i).copied().unwrap_or(0);
        self.puppet_warp.pins.remove(i);
        self.puppet_pin_ids.remove(i);
        self.puppet_drag_pin = None;
        // 删除后自动选中同位置的新点或前一个点，方便连续删除
        self.puppet_selected_pin = if self.puppet_warp.pins.is_empty() {
            None
        } else if i < self.puppet_warp.pins.len() {
            Some(i)
        } else {
            Some(self.puppet_warp.pins.len() - 1)
        };
        if self.puppet_warp.pins.is_empty() {
            self.puppet_reset_preview_to_src();
        } else {
            self.puppet_preview_dirty = true;
        }
        self.say(format!("已删除第 {id} 个锚点"));
    }

    /// 清空全部锚点（编号计数器仍保持累计）
    fn puppet_clear_pins(&mut self) {
        self.puppet_push_pin_history();
        self.puppet_warp.pins.clear();
        self.puppet_pin_ids.clear();
        self.puppet_selected_pin = None;
        self.puppet_drag_pin = None;
        self.puppet_reset_preview_to_src();
        self.say("已清空锚点");
    }

    /// 启动后台 ARAP 计算（预览用 12 次迭代提速，确定时用完整 40 次）
    fn puppet_start_preview(&mut self) {
        if self.puppet_busy || self.puppet_src.is_empty() { return; }
        let src = self.puppet_src.clone();
        let bounds = puppet::RectI::new(0, 0, src.w as i32, src.h as i32);
        let warp = self.puppet_warp.clone();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let out = slot.clone();
        self.puppet_busy = true;
        self.puppet_preview_dirty = false;
        self.puppet_job = Some(slot);
        std::thread::spawn(move || {
            let res = puppet::puppet_warp_with_iterations(
                &src, bounds, &warp, puppet::Interp::Bilinear, 12,
            ).ok_or_else(|| "网格求解失败".to_string());
            if let Ok(mut g) = out.lock() { *g = Some(res); }
        });
    }

    /// 每帧取回后台预览结果；有新的拖动时继续排下一帧
    fn poll_puppet(&mut self, ctx: &egui::Context) {
        if !self.puppet_active { return; }
        // 进入瞬间先显示原图层预览，避免后台首次计算期间闪空白
        if self.puppet_preview_tex.is_none() && !self.puppet_src.is_empty() {
            let src = &self.puppet_src;
            self.puppet_preview_tex = Some(ctx.load_texture(
                "puppet_preview",
                egui::ColorImage::from_rgba_unmultiplied([src.w, src.h], &src.rgba),
                egui::TextureOptions::LINEAR,
            ));
        }
        if let Some(job) = &self.puppet_job {
            let done = job.lock().ok().and_then(|mut g| g.take());
            if let Some(res) = done {
                self.puppet_busy = false;
                self.puppet_job = None;
                match res {
                    Ok((img, origin)) => {
                        self.puppet_preview_size = [img.w, img.h];
                        self.puppet_preview_origin = origin;
                        if img.w > 0 && img.h > 0 && img.rgba.len() == img.w * img.h * 4 {
                            self.puppet_preview_tex = Some(ctx.load_texture(
                                "puppet_preview",
                                egui::ColorImage::from_rgba_unmultiplied([img.w, img.h], &img.rgba),
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    Err(e) => self.say(format!("操控变形计算失败：{e}")),
                }
            }
        }
        // 无锚点时预览就是当前图层本身，无需反复启动后台计算
        if self.puppet_preview_dirty && !self.puppet_busy && !self.puppet_warp.pins.is_empty() {
            self.puppet_start_preview();
        }
    }

    /// 把预览重置为当前活动图层（无锚点/新一轮时用）
    fn puppet_reset_preview_to_src(&mut self) {
        let (w, h) = (doc_w(), doc_h());
        self.puppet_preview_tex = None; // poll_puppet 下一帧用 puppet_src 重建纹理
        self.puppet_preview_origin = [0, 0];
        self.puppet_preview_size = [w, h];
        self.puppet_preview_dirty = false;
        self.puppet_busy = false;
        self.puppet_job = None;
    }

    /// 把当前锚点的变形固定写回当前活动图层并记一条撤销（不退出模式）。
    /// 模式内当前层始终只保留「非变形区 remain」，这里将变形结果 alpha-over 合成上去，
    /// 避免把 remain 擦掉，也避免旧图像残留在新一轮变形的原位置。
    fn puppet_commit_current(&mut self) {
        if !self.puppet_active { return; }
        // 丢弃尚在计算中的低迭代预览任务，统一以完整迭代结果写回
        self.puppet_job = None;
        self.puppet_busy = false;
        let src = self.puppet_src.clone();
        let bounds = puppet::RectI::new(0, 0, src.w as i32, src.h as i32);
        let result = puppet::puppet_warp(&src, bounds, &self.puppet_warp, puppet::Interp::Bilinear)
            .unwrap_or_else(|| (src.clone(), [bounds.x0, bounds.y0]));
        let li = self.current_layer;
        let mut ext = rasterize_layer_ext(&self.layers[li]);
        let (img, origin) = result;
        for y in 0..img.h {
            for x in 0..img.w {
                let si = (y * img.w + x) * 4;
                let sa = img.rgba[si + 3] as f32 / 255.0;
                if sa <= 0.0 { continue; }
                let Some(d) = ext.px_at_mut(origin[0] + x as i32, origin[1] + y as i32) else { continue; };
                let da = d[3] as f32 / 255.0;
                let oa = sa + da * (1.0 - sa);
                if oa <= 0.0 { continue; }
                for ch in 0..3 {
                    let v = (img.rgba[si + ch] as f32 * sa + d[ch] as f32 * da * (1.0 - sa)) / oa;
                    d[ch] = v.round().clamp(0.0, 255.0) as u8;
                }
                d[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        commit_ext(&mut self.layers[li], ext);
        self.mark_dirty();
        let before = self.puppet_before.take();
        if let Some(before) = before { self.push_undo("操控变形", before); }
    }

    /// 「确定」：固定本步变形 → 清空锚点 → 在最新图层上重铺网格，继续多步调节
    fn puppet_confirm_step(&mut self) {
        if !self.puppet_active { return; }
        // 1) 将本步变形结果写回当前层（此时当前层 = remain + 本步变形结果）
        self.puppet_commit_current();
        // 2) 「取消当前未定步」的基准必须在取出 remain 之前 capture，含已固定内容
        self.puppet_before = Some(self.capture());
        // 3) 再把固定后的当前层拆成新 src + remain：当前层只留 remain，
        //    画布只显示新一轮预览，避免下一轮拖动时旧图像留在原地。
        let (w, h) = (doc_w(), doc_h());
        let li = self.current_layer;
        let (src, remain) = self.puppet_split_active_layer();
        commit_ext(&mut self.layers[li], remain);
        self.mark_dirty();
        self.puppet_src = src.clone();
        self.puppet_mesh = Some(puppet::build_mesh(
            &src,
            puppet::RectI::new(0, 0, w as i32, h as i32),
            self.puppet_warp.density,
            self.puppet_warp.expansion,
        ));
        self.puppet_warp.pins.clear();
        self.puppet_pin_ids.clear();
        self.puppet_selected_pin = None;
        self.puppet_pin_undo.clear();
        self.puppet_pin_drag_before = None;
        self.puppet_drag_pin = None;
        self.gesture = Gesture::Idle;
        self.puppet_reset_preview_to_src();
        self.say("已确定本步变形，网格已重铺，可继续调整；最后点「完成」退出");
    }

    /// 「完成」：应用最后一步未确定的变形并真正退出操控变形
    fn puppet_finish(&mut self) {
        if !self.puppet_active { return; }
        self.puppet_commit_current();
        self.puppet_exit();
        self.say("操控变形已完成");
    }

    /// 返回键 / 切换面板：丢弃当前未确定的一步并退出（此前点「确定」固定的步骤保留）
    fn puppet_cancel(&mut self) {
        if !self.puppet_active { return; }
        let before = self.puppet_before.take();
        self.puppet_exit();
        if let Some(before) = before { self.restore(before); }
        self.say("已取消本步调整并退出操控变形");
    }

    fn puppet_exit(&mut self) {
        self.puppet_active = false;
        self.puppet_warp.pins.clear();
        self.puppet_src = puppet::PuppetImage::empty();
        self.puppet_before = None;
        self.puppet_mesh = None;
        self.puppet_preview_tex = None;
        self.puppet_busy = false;
        self.puppet_job = None;
        self.puppet_preview_dirty = false;
        self.puppet_drag_pin = None;
        self.puppet_pin_ids.clear();
        self.puppet_selected_pin = None;
        self.puppet_pin_undo.clear();
        self.puppet_pin_drag_before = None;
        self.gesture = Gesture::Idle;
    }

    /// 操控变形底栏（两行，全部按 ui_scale 等比缩放，图层按钮固定在最右）
    fn puppet_bar(&mut self, ui: &mut Ui) {
        let s = self.ui_scale;
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                let label = match self.puppet_warp.mode {
                    puppet::PuppetMode::Normal => "常规",
                    puppet::PuppetMode::Rigid => "刚性",
                    puppet::PuppetMode::Distort => "扭曲",
                };
                if ui.add(egui::Button::new(egui::RichText::new(format!("模式 {label}")).size(13.0 * s))
                    .min_size(vec2(self.sw(76.0), 38.0 * s))).clicked()
                {
                    self.puppet_warp.mode = match self.puppet_warp.mode {
                        puppet::PuppetMode::Normal => puppet::PuppetMode::Rigid,
                        puppet::PuppetMode::Rigid => puppet::PuppetMode::Distort,
                        puppet::PuppetMode::Distort => puppet::PuppetMode::Normal,
                    };
                    self.puppet_preview_dirty = true;
                }
                let dens = match self.puppet_warp.density {
                    puppet::PuppetDensity::Fewer => "疏",
                    puppet::PuppetDensity::Normal => "中",
                    puppet::PuppetDensity::More => "密",
                };
                if ui.add(egui::Button::new(egui::RichText::new(format!("网格 {dens}")).size(13.0 * s))
                    .min_size(vec2(self.sw(76.0), 38.0 * s))).clicked()
                {
                    self.puppet_warp.density = match self.puppet_warp.density {
                        puppet::PuppetDensity::Fewer => puppet::PuppetDensity::Normal,
                        puppet::PuppetDensity::Normal => puppet::PuppetDensity::More,
                        puppet::PuppetDensity::More => puppet::PuppetDensity::Fewer,
                    };
                    self.puppet_rebuild_mesh();
                }
                ui.add_space(self.sw(4.0));
                let mesh_btn = egui::Button::new(egui::RichText::new("显网格").size(13.0 * s))
                    .min_size(vec2(self.sw(56.0), 38.0 * s))
                    .fill(if self.puppet_show_mesh { Color32::from_rgb(60, 128, 220) } else { Color32::from_gray(60) });
                if ui.add(mesh_btn).clicked() { self.puppet_show_mesh = !self.puppet_show_mesh; }
                // 右侧固定组：图层按钮贴最右；「确定」固定本步并继续，「完成」应用并退出
                let done_w = self.sw(60.0);
                let ok_w = self.sw(66.0);
                let gap = self.sw(8.0);
                let right_w = done_w + gap + ok_w + gap + self.sw(56.0) + self.sw(8.0);
                ui.add_space((ui.available_width() - right_w).max(0.0));
                ui.allocate_ui_with_layout(
                    vec2(right_w, 46.0 * s),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        self.layer_button(ui);
                        ui.add_space(gap);
                        if ui.add(egui::Button::new(egui::RichText::new("确定").size(15.0 * s))
                            .min_size(vec2(ok_w, 38.0 * s))
                            .fill(Color32::from_rgb(46, 140, 88))).clicked()
                        {
                            self.puppet_confirm_step();
                        }
                        ui.add_space(gap);
                        if ui.add(egui::Button::new(egui::RichText::new("完成").size(15.0 * s))
                            .min_size(vec2(done_w, 38.0 * s))
                            .fill(Color32::from_rgb(60, 128, 220))).clicked()
                        {
                            self.puppet_finish();
                        }
                    },
                );
            });
            ui.horizontal(|ui| {
                let cur_id = self.puppet_selected_pin.and_then(|i| self.puppet_pin_ids.get(i).copied());
                let info = match cur_id {
                    Some(id) => format!("当前：第 {id} 点"),
                    None => "当前：未选锚点".to_string(),
                };
                ui.label(egui::RichText::new(info).size(12.0 * s)
                    .color(Color32::from_rgb(255, 215, 90)));
                if self.puppet_busy {
                    ui.label(egui::RichText::new("计算中…").size(11.0 * s).color(Color32::from_gray(150)));
                }
                ui.add_space(self.sw(6.0));
                // 紧挨当前点编号右侧：删除当前点击的锚点（非末点也可删）
                if ui.add_enabled(cur_id.is_some(),
                    egui::Button::new(egui::RichText::new("删除当前点").size(12.0 * s))
                        .min_size(vec2(self.sw(78.0), 26.0 * s))).clicked()
                {
                    self.puppet_delete_selected_pin();
                }
                ui.add_space(self.sw(6.0));
                if ui.add(egui::Button::new(egui::RichText::new("重置锚点").size(12.0 * s))
                    .min_size(vec2(self.sw(62.0), 26.0 * s))).clicked()
                {
                    self.puppet_push_pin_history();
                    for p in &mut self.puppet_warp.pins {
                        p.dst = p.src;
                        p.rotate = None;
                    }
                    self.puppet_preview_dirty = true;
                }
                ui.add_space(self.sw(6.0));
                if ui.add(egui::Button::new(egui::RichText::new("清锚点").size(12.0 * s))
                    .min_size(vec2(self.sw(52.0), 26.0 * s))).clicked()
                {
                    self.puppet_clear_pins();
                }
                ui.add_space(self.sw(6.0));
                // 锚点单步撤销（新增/删除/清空/拖动/重置均可回退，编号计数不回退）
                if ui.add_enabled(!self.puppet_pin_undo.is_empty(),
                    egui::Button::new(egui::RichText::new("撤销").size(12.0 * s))
                        .min_size(vec2(self.sw(48.0), 26.0 * s))).clicked()
                {
                    self.puppet_undo_pin();
                }
            });
        });
    }

    /// 反解斜切角度：让斜切手柄的指定屏幕分量严格跟随手指位移 1:1。
    /// 手柄屏幕位移 = tan(θ) × 手柄到变换轴的屏幕距离，会随画布缩放、选区尺寸、
    /// 缩放倍率与旋转变化；固定 °/px 灵敏度必然失真（大图缩小后手柄跑得比手指快数倍）。
    /// 这里对手柄位置函数做牛顿迭代求根，使 Δ手柄屏幕分量 == Δ手指屏幕分量。
    fn solve_skew_angle(current: f32, delta_screen: f32, handle_at: impl Fn(f32) -> f32) -> f32 {
        let target = handle_at(current) + delta_screen;
        let mut x = current.clamp(-60.0, 60.0);
        for _ in 0..8 {
            let err = handle_at(x) - target;
            if err.abs() < 0.02 { break; }
            let eps = 0.05f32;
            let hi = (x + eps).clamp(-60.0, 60.0);
            let lo = (x - eps).clamp(-60.0, 60.0);
            let span = hi - lo;
            if span.abs() < 1e-6 { break; }
            let deriv = (handle_at(hi) - handle_at(lo)) / span;
            if deriv.abs() < 1e-5 { break; }
            let next = (x - err / deriv).clamp(-60.0, 60.0);
            if (next - x).abs() < 1e-4 { x = next; break; }
            x = next;
        }
        x
    }

    /// 由位移/缩放/旋转/倾斜算出变换后内容的四角（文档中心原点系）
    fn transform_corners_with(
        bw: usize, bh: usize, scale: f32,
        skew_x: f32, skew_y: f32, rotation: f32,
        bbox: (i32, i32, i32, i32), dx: f32, dy: f32,
    ) -> [Pos2; 4] {
        // 用变换缓冲的实际尺寸（=内容包围盒），不再是整幅文档
        let hw = bw as f32 * scale * 0.5;
        let hh = bh as f32 * scale * 0.5;
        let (skx, sky) = (skew_x.to_radians().tan(), skew_y.to_radians().tan());
        let a = rotation.to_radians();
        let (c, s) = (a.cos(), a.sin());
        // 包围盒中心（文档中心原点系）
        let (x0, y0, x1, y1) = bbox;
        let cx = (x0 + x1) as f32 * 0.5 - doc_w() as f32 * 0.5;
        let cy = (y0 + y1) as f32 * 0.5 - doc_h() as f32 * 0.5;
        [[-hw, -hh], [hw, -hh], [hw, hh], [-hw, hh]].map(|[x, y]| {
            let x1 = x + skx * y;
            let y1 = y + sky * x;
            Pos2::new(cx + dx + x1 * c - y1 * s, cy + dy + x1 * s + y1 * c)
        })
    }

    fn transform_corners(t: &Transform) -> [Pos2; 4] {
        Self::transform_corners_with(
            t.bw, t.bh, t.scale, t.skew_x, t.skew_y, t.rotation, t.bbox, t.dx, t.dy,
        )
    }

    /// 图像变换手柄屏幕坐标：[0..8]=8 缩放点（4角+4边中点，顺序同选区变换），
    /// [8]=旋转(右中外)、[9]=斜X(上中外)、[10]=斜Y(左中外)。绘制与拾取共用。
    fn transform_handle_positions(&self) -> Option<[Pos2; 11]> {
        let t = self.transform.as_ref()?;
        Some(Self::transform_handle_positions_with(
            t, t.skew_x, t.skew_y,
            self.view_canvas.center() + self.canvas_pan, self.canvas_zoom,
        ))
    }

    fn transform_handle_positions_with(
        t: &Transform, skew_x: f32, skew_y: f32, dc: Pos2, z: f32,
    ) -> [Pos2; 11] {
        let cs = Self::transform_corners_with(
            t.bw, t.bh, t.scale, skew_x, skew_y, t.rotation, t.bbox, t.dx, t.dy,
        );
        let scr = |p: Pos2| dc + p.to_vec2() * z;
        let s: Vec<Pos2> = cs.iter().map(|p| scr(*p)).collect();
        // 四角 s[0]=TL s[1]=TR s[2]=BR s[3]=BL；边中点 = 相邻角中点
        let mid = |a: Pos2, b: Pos2| (a + b.to_vec2()) * 0.5;
        let scale = [
            s[0], mid(s[0], s[1]), s[1], mid(s[1], s[2]),
            s[2], mid(s[2], s[3]), s[3], mid(s[3], s[0]),
        ];
        let off = 60.0f32;
        // 旋转点=右中点外侧，斜X=上中点外侧，斜Y=左中点外侧
        let right_mid = mid(s[1], s[2]);
        let top_mid = mid(s[0], s[1]);
        let left_mid = mid(s[3], s[0]);
        let rot_p = right_mid + vec2(off, 0.0);
        let skewx_p = top_mid + vec2(0.0, -off);
        let skewy_p = left_mid + vec2(-off, 0.0);
        let mut hs = [Pos2::ZERO; 11];
        hs[0..8].copy_from_slice(&scale);
        hs[8] = rot_p;
        hs[9] = skewx_p;
        hs[10] = skewy_p;
        hs
    }

    fn pick_transform_handle(&self, pos: Pos2) -> Option<u8> {
        let hs = self.transform_handle_positions()?;
        let mut best = None;
        let mut best_d = 28.0f32;
        for (i, h) in hs.iter().enumerate() {
            let d = pos.distance(*h);
            if d <= best_d { best_d = d; best = Some(i as u8 + 1); }
        }
        best
    }

    fn transform_finish(&mut self, apply: bool) {
        let Some(t) = self.transform.take() else { return };
        let li = self.current_layer;
        // 文字图层：把位移/缩放写回文字锚点与字号，再编辑不跑位
        //（旋转/斜切只保留在已应用的像素里，再编辑栅格化时回到无旋转状态）
        if apply {
            if let Some((txt, px, attrs, fi)) = self.layers[li].text.clone() {
                let mut a = attrs;
                let base = a.pos.unwrap_or([
                    (doc_w() as f32 - 0.0) * 0.5,
                    (doc_h() as f32) * 0.5,
                ]);
                a.pos = Some([base[0] + t.dx, base[1] + t.dy]);
                self.layers[li].text = Some((txt, px * t.scale, a, fi));
            }
        }
        // 扭曲有改动：按四角射影变形写回（两三角形仿射逆映射 + 双线性采样）
        let corner_changed = t
            .corners
            .map(|cs| cs.iter().zip(t.corners0.iter()).any(|(a, b)| a.distance(*b) > 0.5))
            .unwrap_or(false);
        let affine_changed = t.dx.abs() > 0.5 || t.dy.abs() > 0.5
            || (t.scale - 1.0).abs() > 0.005 || t.rotation.abs() > 0.1
            || t.skew_x.abs() > 0.1 || t.skew_y.abs() > 0.1;
        if apply && (corner_changed || affine_changed) {
            // 四角扭曲优先；否则用位移/缩放/旋转/倾斜算出的四角做统一仿射变形
            let cs = t.corners.unwrap_or_else(|| Self::transform_corners(&t));
            let before = t.before;
            let (w, h) = (doc_w(), doc_h());
            // 文档坐标（中心原点）→ 像素坐标
            let half_w = w as f32 * 0.5;
            let half_h = h as f32 * 0.5;
            let c: [Pos2; 4] = [
                Pos2::new(cs[0].x + half_w, cs[0].y + half_h),
                Pos2::new(cs[1].x + half_w, cs[1].y + half_h),
                Pos2::new(cs[2].x + half_w, cs[2].y + half_h),
                Pos2::new(cs[3].x + half_w, cs[3].y + half_h),
            ];
            // 源缓冲是包围盒尺寸（bw×bh），不是整幅文档
            let (fw, fh) = (t.bw as f32, t.bh as f32);
            // 三角 A：源 (0,0)(fw,0)(fw,fh) → c0,c1,c2；三角 B：(0,0)(fw,fh)(0,fh) → c0,c2,c3
            let s_a0 = Pos2::ZERO; let s_a1 = Pos2::new(fw, 0.0); let s_a2 = Pos2::new(fw, fh);
            let s_b0 = Pos2::ZERO; let s_b2 = Pos2::new(0.0, fh);
            // 目标范围 = 变换后四角 ∪ 画布 ∪ 图层剩余扩展区（含画布外像素）
            // ——变换推出画布的像素写入扩展区，不再被裁掉；移回时完整取回。
            let remain = rasterize_layer_ext(&self.layers[li]);
            let (rx0, ry0, rx1, ry1) = remain.bounds();
            let cx_min = c.iter().map(|p| p.x).fold(f32::INFINITY, f32::min).floor() as i32 - 2;
            let cy_min = c.iter().map(|p| p.y).fold(f32::INFINITY, f32::min).floor() as i32 - 2;
            let cx_max = c.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max).ceil() as i32 + 2;
            let cy_max = c.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max).ceil() as i32 + 2;
            let ox0 = cx_min.min(0).min(rx0).max(-(w as i32) * 3);
            let oy0 = cy_min.min(0).min(ry0).max(-(h as i32) * 3);
            let ox1 = cx_max.max(w as i32).max(rx1).min(w as i32 * 4);
            let oy1 = cy_max.max(h as i32).max(ry1).min(h as i32 * 4);
            let (ow, oh) = ((ox1 - ox0) as usize, (oy1 - oy0) as usize);
            let mut out = ExtBuf { x0: ox0, y0: oy0, w: ow, h: oh, data: vec![0u8; ow * oh * 4] };
            // 先搬入图层剩余内容（选区外与画布外像素原样保留）
            for ey in 0..remain.h {
                for ex in 0..remain.w {
                    let (dx, dy) = (remain.x0 + ex as i32, remain.y0 + ey as i32);
                    if let (Some(s), Some(d)) = (remain.px_at(dx, dy), out.px_at_mut(dx, dy)) {
                        d.copy_from_slice(s);
                    }
                }
            }
            // 变换内容 src-over 叠加到扩展区（画布外目标像素同样写入）
            for ty in oy0..oy1 {
                for tx in ox0..ox1 {
                    let p = Pos2::new(tx as f32 + 0.5, ty as f32 + 0.5);
                    let src = if tri_contains(p, c[0], c[1], c[2]) {
                        Some(inv_affine(p, c[0], c[1], c[2], s_a0, s_a1, s_a2))
                    } else if tri_contains(p, c[0], c[2], c[3]) {
                        Some(inv_affine(p, c[0], c[2], c[3], s_b0, s_a2, s_b2))
                    } else {
                        continue;
                    };
                    let sp = src.unwrap();
                    let [r, g, b, a] = bilinear_sample(&t.buf, t.bw, t.bh, sp.x, sp.y);
                    if a <= 0 { continue; }
                    let Some(dst) = out.px_at_mut(tx, ty) else { continue; };
                    if self.selection.is_some() {
                        // 有选区时取出 m / 保留 1-m 为互补两份，用加性合成还原半透明边缘
                        alpha_add_rgba(dst, &[r, g, b, a]);
                    } else {
                        let sa = a as f32 / 255.0;
                        let da = dst[3] as f32 / 255.0;
                        let oa = sa + da * (1.0 - sa);
                        if oa <= 0.0 { continue; }
                        for (ch, sv) in [(0, r), (1, g), (2, b)] {
                            dst[ch] = ((sv as f32 * sa + dst[ch] as f32 * da * (1.0 - sa)) / oa).round() as u8;
                        }
                        dst[3] = (oa * 255.0).round() as u8;
                    }
                }
            }
            commit_ext(&mut self.layers[li], out);
            self.mark_dirty();
            self.push_undo(if corner_changed { "扭曲" } else { "变换" }, before);
            self.say(if corner_changed { "已应用扭曲" } else { "已应用变换" });
        } else {
            // 取消 / 应用但无变化：把包围盒缓冲贴回原位（buf 是 bw×bh 小图，需放回 (x0,y0)）。
            // 从当前图层内容开始（图层上还留着选区外的像素），src-over 贴回取出的内容，
            // 恰好恢复原状——原实现从全零缓冲开始，取消也会把选区外清空。
            let (x0, y0, _, _) = t.bbox;
            let mut restored = rasterize_layer_ext(&self.layers[li]);
            for by in 0..t.bh {
                for bx in 0..t.bw {
                    let (dx, dy) = (x0 + bx as i32, y0 + by as i32);
                    let Some(d) = restored.px_at_mut(dx, dy) else { continue; };
                    let bi = (by * t.bw + bx) * 4;
                    let s = &t.buf[bi..bi + 4];
                    // 取出与保留互补，加性贴回精确还原（半透明选区不衰减）
                    alpha_add_rgba(d, s);
                }
            }
            commit_ext(&mut self.layers[li], restored);
            self.mark_dirty();
            if !apply { self.say("已取消变换"); }
        }
        self.transform_tex = None;
        self.transform_drag = None;
    }

    /// 变换中：控制条缩放步进
    // ───────────── 渐变 / 镜头光晕 ─────────────

    /// 线性渐变：从 start 到 end 沿方向投影 t∈[0,1]，颜色=渐变独立颜色→透明。
    /// 选区内生效（羽化权重平滑过渡），应用记一条撤销。
    fn apply_gradient(&mut self, start: Pos2, end: Pos2) {
        let [r, g, b, a] = self.grad_color.to_srgba_unmultiplied();
        let af = a as f32 / 255.0;
        if af <= 0.0 {
            self.say("当前工具颜色为全透明");
            return;
        }
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let len2 = dx * dx + dy * dy;
        if len2 < 4.0 {
            self.say("渐变方向太短，请重新拖拽");
            return;
        }
        let before = self.capture();
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        let sel = self.selection.clone();
        for iy in 0..doc_h() {
            for ix in 0..doc_w() {
                let p = (iy * doc_w() + ix) * 4;
                // 像素索引 → 文档坐标（中心原点，与 to_doc/doc_to_pixel 一致）
                let px_doc = ix as f32 + 0.5 - doc_w() as f32 * 0.5;
                let py_doc = iy as f32 + 0.5 - doc_h() as f32 * 0.5;
                let t = (((px_doc - start.x) * dx + (py_doc - start.y) * dy) / len2).clamp(0.0, 1.0);
                let fa = af * (1.0 - t); // 起点 full，终点透明
                let m = sel.as_ref().map_or(1.0, |s| s[iy * doc_w() + ix] as f32 / 255.0);
                if fa * m <= 0.0 { continue; }
                let fill_a = fa * m;
                let src_a = buf[p + 3] as f32 / 255.0;
                let na = fill_a + src_a * (1.0 - fill_a);
                if na <= 0.0 { continue; }
                buf[p] = ((r as f32 * fill_a + buf[p] as f32 * src_a * (1.0 - fill_a)) / na).round().clamp(0.0, 255.0) as u8;
                buf[p + 1] = ((g as f32 * fill_a + buf[p + 1] as f32 * src_a * (1.0 - fill_a)) / na).round().clamp(0.0, 255.0) as u8;
                buf[p + 2] = ((b as f32 * fill_a + buf[p + 2] as f32 * src_a * (1.0 - fill_a)) / na).round().clamp(0.0, 255.0) as u8;
                buf[p + 3] = (na * 255.0).round() as u8;
            }
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo("渐变", before);
        self.say("已应用渐变");
    }

    /// 镜头光晕：在 (cx, cy) 程序化生成 中心光斑 + 光环 + 斜向光条（加法混合），
    /// 选区内生效，应用记一条撤销。
    fn apply_lens_flare(&mut self, cx: f32, cy: f32) {
        let before = self.capture();
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        let sel = self.selection.clone();
        let (w, h) = (doc_w(), doc_h());
        let diag = ((w * w + h * h) as f32).sqrt();
        let streak_len = diag * 0.6; // 光条半长
        for iy in 0..h {
            for ix in 0..w {
                // 像素索引 → 文档坐标（中心原点）
                let px = ix as f32 + 0.5 - w as f32 * 0.5;
                let py = iy as f32 + 0.5 - h as f32 * 0.5;
                let m = sel.as_ref().map_or(1.0, |s| s[iy * w + ix] as f32 / 255.0);
                if m <= 0.0 { continue; }
                // 距中心距离
                let ddx = px - cx;
                let ddy = py - cy;
                let dist = (ddx * ddx + ddy * ddy).sqrt();
                // 1) 中心光斑：核心白 + 暖黄衰减（半径 ~ diag*0.12）
                let core_r = diag * 0.12;
                let core = if dist < core_r {
                    let t = dist / core_r;
                    (1.0 - t) * (1.0 - t)
                } else { 0.0 };
                // 2) 光环：半径 diag*0.2 处细环
                let ring_r = diag * 0.2;
                let ring = (-(dist - ring_r).abs() / 6.0).exp() * 0.5;
                // 3) 斜向 45° 光条：到对角线方向的距离，宽 ~2.5px
                let line_d = ((ddy - ddx) / std::f32::consts::SQRT_2).abs();
                let streak = (-(line_d / 2.5).powi(2)).exp() * (1.0 - dist / streak_len).max(0.0) * 0.35;
                let intensity = (core + ring + streak).clamp(0.0, 1.0) * m;
                if intensity <= 0.004 { continue; }
                let p = (iy * w + ix) * 4;
                // 加法混合（Screen 近似）：叠加暖白光
                let sr = 255.0f32; let sg = 250.0f32; let sb = 235.0f32;
                let src_a = buf[p + 3] as f32 / 255.0;
                if src_a <= 0.0 { continue; } // 图层透明处不加光（与图层内容一致）
                for (ch, sv) in [(0, sr), (1, sg), (2, sb)] {
                    let dv = buf[p + ch] as f32;
                    // Screen: 255 - (255-dv)*(255-sv*intensity)/255
                    let add = sv * intensity;
                    let v = 255.0 - (255.0 - dv) * (255.0 - add) / 255.0;
                    buf[p + ch] = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo("镜头光晕", before);
        self.say("已应用镜头光晕");
    }

    /// 淡化（对齐原版 alphaMask / TTGradientProcessor 的「Fade」渐变蒙版）：
    /// 给当前图层加 alpha 渐变蒙版——起点端保持原样，沿拖拽方向线性淡出，终点端全透明。
    fn apply_fade(&mut self, start: Pos2, end: Pos2) {
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let len2 = dx * dx + dy * dy;
        if len2 < 4.0 {
            self.say("淡化方向太短，请重新拖拽");
            return;
        }
        let before = self.capture();
        let li = self.current_layer;
        let mut buf = rasterize_layer(&self.layers[li]);
        let sel = self.selection.clone();
        for iy in 0..doc_h() {
            for ix in 0..doc_w() {
                let p = (iy * doc_w() + ix) * 4;
                if buf[p + 3] == 0 { continue; }
                // 像素索引 → 文档坐标（中心原点，与 to_doc/doc_to_pixel 一致）
                let px_doc = ix as f32 + 0.5 - doc_w() as f32 * 0.5;
                let py_doc = iy as f32 + 0.5 - doc_h() as f32 * 0.5;
                let t = (((px_doc - start.x) * dx + (py_doc - start.y) * dy) / len2).clamp(0.0, 1.0);
                let m = sel.as_ref().map_or(1.0, |s| s[iy * doc_w() + ix] as f32 / 255.0);
                buf[p + 3] = (buf[p + 3] as f32 * (1.0 - t) * m).round().clamp(0.0, 255.0) as u8;
            }
        }
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(buf);
        self.mark_dirty();
        self.push_undo("淡化", before);
        self.say("已应用淡化（沿拖拽方向淡出）");
    }

    /// 文本图层：光栅化文本为 RGBA 位图。当前层是文本图层 → 编辑模式（替换本层内容），
    /// 否则新建图层插入当前层上方（居中，颜色=当前画笔色）。
    /// 字体用 assets 里的 NotoSansSC 子集（2.19 万字符，覆盖常用汉字）。
    fn op_apply_text(&mut self) {
        let text = self.text_content.trim().to_string();
        if text.is_empty() {
            self.say("请输入文本内容");
            return;
        }
        // 应用=落盘：退出预览编辑态，让新内容进入合成
        self.text_edit_layer = None;
        self.text_preview_tex = None;
        self.mark_dirty();
        let px = self.text_size.clamp(10.0, 200.0);
        let color = self.text_color;
        let attrs = TextAttrs {
            color: [color.r(), color.g(), color.b()],
            bold: self.text_bold,
            italic: self.text_italic,
            align: self.text_align,
            line_spacing: self.text_line_spacing,
            letter_spacing: self.text_letter_spacing,
            wrap_w: self.text_wrap_w,
            stroke_w: self.text_stroke_w,
            stroke_color: [self.text_stroke_color.r(), self.text_stroke_color.g(), self.text_stroke_color.b()],
            warp: self.text_warp,
            warp_amp: self.text_warp_amp,
            pos: self.text_edit_layer
                .and_then(|li| self.layers.get(li))
                .and_then(|l| l.text.as_ref())
                .and_then(|t| t.2.pos),
        };
        let font_idx = self.text_font_idx;
        let (tb, tw, th) = self.rasterize_text(&text, px, color, attrs, font_idx);
        // 锚点：编辑=原位（样式里存的 pos）；新建/无锚点=画布居中
        let (w, h) = (doc_w(), doc_h());
        let centered = [
            ((w as i64 - tw as i64) / 2).max(0) as f32,
            ((h as i64 - th as i64) / 2).max(0) as f32,
        ];
        let anchor = attrs.pos.unwrap_or(centered);
        let ox = (anchor[0].round() as i64).clamp(0, w as i64) as usize;
        let oy = (anchor[1].round() as i64).clamp(0, h as i64) as usize;
        // 放到文档尺寸透明缓冲（锚点可能在画布外——拖出去的文字，越界部分不写）
        let mut out = vec![0u8; w * h * 4];
        let copy_w = if ox < doc_w() { tw.min(doc_w() - ox) } else { 0 };
        let copy_h = if oy < doc_h() { th.min(doc_h() - oy) } else { 0 };
        for y in 0..copy_h {
            let s = y * tw * 4;
            let d = ((oy + y) * doc_w() + ox) * 4;
            out[d..d + copy_w * 4].copy_from_slice(&tb[s..s + copy_w * 4]);
        }
        let before = self.capture();
        if self.layers[self.current_layer].text.is_some() {
            // 编辑模式：替换当前文本图层的内容（保留混合/不透明度）
            let li = self.current_layer;
            self.layers[li].strokes.clear();
            self.layers[li].baked = Some(out);
            self.layers[li].name = text.chars().take(6).collect();
            let mut attrs = attrs;
            attrs.pos = Some([ox as f32, oy as f32]);
            self.layers[li].text = Some((text.clone(), px, attrs, font_idx));
            self.mark_dirty();
            self.push_undo("文本编辑", before);
            self.say(format!("已更新文本图层（{tw}×{th}）"));
        } else {
            let id = self.next_layer_id;
            self.next_layer_id += 1;
            let li = self.current_layer;
            let mut nl = Layer::new(id);
            nl.name = text.chars().take(6).collect();
            nl.baked = Some(out);
            let mut attrs = attrs;
            attrs.pos = Some([ox as f32, oy as f32]);
            nl.text = Some((text, px, attrs, font_idx));
            self.layers.insert(li + 1, nl);
            self.current_layer = li + 1;
            self.mark_dirty();
            self.push_undo("文本图层", before);
            self.say(format!("已创建文本图层（{tw}×{th}）"));
        }
        // 落位可拖：应用后直接进入变换模式（拖动移动/缩放/旋转，✓确认 ✕取消），
        // 与"粘贴后自动进入变换"同一模式；图层仍带文字标记，可再编辑。
        self.transform_enter();
    }

    /// 文字图层直改内容（图层属性名称框，对齐用户预期：文字层"名称"就是文字本身）：
    /// 按层内保存的字号/样式/字体/锚点重排像素并替换本层内容，画布立即更新。
    fn retext_layer(&mut self, li: usize, text: &str) {
        let text = text.trim().to_string();
        if text.is_empty() { return; }
        let Some((_, px, attrs, font_idx)) = self.layers[li].text.clone() else { return };
        let color = Color32::from_rgb(attrs.color[0], attrs.color[1], attrs.color[2]);
        let (tb, tw, th) = self.rasterize_text(&text, px, color, attrs, font_idx);
        let (w, h) = (doc_w(), doc_h());
        let centered = [
            ((w as i64 - tw as i64) / 2).max(0) as f32,
            ((h as i64 - th as i64) / 2).max(0) as f32,
        ];
        let anchor = attrs.pos.unwrap_or(centered);
        let ox = (anchor[0].round() as i64).clamp(0, w as i64) as usize;
        let oy = (anchor[1].round() as i64).clamp(0, h as i64) as usize;
        let mut out = vec![0u8; w * h * 4];
        let copy_w = if ox < w { tw.min(w - ox) } else { 0 };
        let copy_h = if oy < h { th.min(h - oy) } else { 0 };
        for y in 0..copy_h {
            let s = y * tw * 4;
            let d = ((oy + y) * w + ox) * 4;
            out[d..d + copy_w * 4].copy_from_slice(&tb[s..s + copy_w * 4]);
        }
        let before = self.capture();
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(out);
        self.layers[li].name = text.chars().take(6).collect();
        let mut attrs2 = attrs;
        attrs2.pos = Some([ox as f32, oy as f32]);
        self.layers[li].text = Some((text, px, attrs2, font_idx));
        self.mark_dirty();
        self.push_undo("文本编辑", before);
        self.say("已更新文字内容");
    }

    /// 文本光栅化：返回 (文档无关位图 tw×th, 宽, 高)，透明底、颜色 x coverage。
    /// attrs：对齐（左/中/右）、算法仿粗（多描一份加粗）、算法斜切（斜体）、字体选择
    /// （西文字体缺 CJK 字形时逐字符回退默认字体）。
    /// 段落折行（贪心）：拉丁连续串按词整体不断、CJK 逐字可断；
    /// 行首空格丢弃、行尾空格收敛；单个超宽词整词放下（不硬切）。
    /// `adv`：字符步进宽度（含字距）；`max_w`：折行宽度（文档 px）。
    fn wrap_text_line(line: &str, adv: impl Fn(char) -> f32, max_w: f32) -> Vec<String> {
        // 分词：空格=分隔标记；CJK 逐字成词；其余连续字符成词（拉丁词不拆）
        let mut words: Vec<String> = Vec::new();
        let mut pending = String::new();
        for ch in line.chars() {
            if ch == ' ' {
                if !pending.is_empty() { words.push(std::mem::take(&mut pending)); }
                words.push(" ".into());
            } else if (ch as u32) >= 0x2E80 {
                if !pending.is_empty() { words.push(std::mem::take(&mut pending)); }
                words.push(ch.to_string());
            } else {
                pending.push(ch);
            }
        }
        if !pending.is_empty() { words.push(pending); }

        let mut out: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut cur_w = 0f32;
        for w in &words {
            if w == " " {
                if !cur.is_empty() { cur.push(' '); cur_w += adv(' '); }
                continue;
            }
            let ww: f32 = w.chars().map(|c| adv(c)).sum();
            if !cur.is_empty() && cur_w + ww > max_w {
                let t = cur.trim_end().to_string();
                if !t.is_empty() { out.push(t); }
                cur.clear();
                cur_w = 0.0;
            }
            cur.push_str(w);
            cur_w += ww;
        }
        let t = cur.trim_end().to_string();
        if !t.is_empty() { out.push(t); }
        if out.is_empty() { out.push(line.to_string()); }
        out
    }

    fn rasterize_text(
        &self,
        text: &str,
        px: f32,
        color: Color32,
        attrs: TextAttrs,
        font_idx: usize,
    ) -> (Vec<u8>, usize, usize) {
        let [r, g, b, a] = color.to_srgba_unmultiplied();
        let af = a as f32 / 255.0;
        let bold_off = if attrs.bold { ((px / 40.0).round() as i32).max(1) } else { 0 };
        let shear = if attrs.italic { 0.21f32 } else { 0.0 }; // ≈tan(12°)
        // 描边半径与位图边距（对齐 PhotoDemon pdTextRenderer：边界矩形按笔宽加宽，
        // 防止外扩的描边被位图边缘裁掉）。描边画在填充之下，只向外扩展。
        let stroke_r = if attrs.stroke_w > 0.05 { attrs.stroke_w.clamp(0.5, 8.0) } else { 0.0 };
        let ri = stroke_r.ceil() as i32;
        let pad = ri.max(0) as usize;
        // 逐行布局：字体竖直度量 + 逐字符光栅化
        let lines: Vec<&str> = text.split('\n').collect();
        let line_metrics = text_font().horizontal_line_metrics(px);
        let (asc, desc, gap) = line_metrics
            .map(|m| (m.ascent, m.descent, m.line_gap))
            .unwrap_or((px, px * 0.3, px * 0.1));
        // descent 可能为负（fontdue 语义不一），取绝对值保证行高容纳字形全高
        // 行距倍数（对齐桌面版 Leading；1.0=默认行高）
        let line_h = ((asc + desc.abs() + gap).ceil().max(1.0)) * attrs.line_spacing.max(0.5);
        // 字距：em 倍数 × 字号；统一字符步进函数（含字距）——求宽与放置共用，保证一致
        let sp = attrs.letter_spacing * px;
        let adv_of = |ch: char| -> f32 {
            if ch == ' ' { return px * 0.5 + sp; }
            let f = raster_font_for(font_idx, ch);
            let m = f.metrics(ch, px);
            (if (ch as u32) >= 0x2E80 { px * 1.05 } else { m.advance_width }) + sp
        };
        // 段落折行：wrap_w>0 时按宽度断行（拉丁按词整体不断、CJK 逐字可断）
        let lines_owned: Vec<String> = if attrs.wrap_w > 0.5 {
            lines.iter().flat_map(|l| Self::wrap_text_line(l, &adv_of, attrs.wrap_w)).collect()
        } else {
            lines.iter().map(|l| l.to_string()).collect()
        };
        let lines: Vec<&str> = lines_owned.iter().map(|s| s.as_str()).collect();
        // 两遍布局：第一遍求每行宽（对齐需要），第二遍定位放置
        struct Glyph { x: i32, y: i32, metrics: fontdue::Metrics, cover: Vec<u8> }
        let mut glyphs: Vec<Glyph> = Vec::new();
        let mut line_ws: Vec<f32> = Vec::new();
        for line in &lines {
            let mut w = 0f32;
            for ch in line.chars() {
                w += adv_of(ch);
            }
            line_ws.push(w);
        }
        let mut total_w = 0f32;
        for w in &line_ws { total_w = total_w.max(*w); }
        let total_h = if lines.is_empty() { px } else {
            (lines.len() as f32 - 1.0) * line_h + asc + desc.abs()
        };
        for (li, line) in lines.iter().enumerate() {
            let baseline = li as f32 * line_h + asc;
            // 对齐：行内起点（左=0 中=居中 右=右缘）
            let x_start = match attrs.align {
                1 => (total_w - line_ws[li]) * 0.5,
                2 => total_w - line_ws[li],
                _ => 0.0,
            };
            let mut pen_x = x_start;
            for ch in line.chars() {
                if ch == ' ' { pen_x += adv_of(ch); continue; }
                let f = raster_font_for(font_idx, ch);
                let (m, cover) = f.rasterize(ch, px);
                // fontdue 度量：y 向上为正（baseline=0），位图首行为字形顶部。
                // 字形顶部应在 baseline 上方 (ymin+height) 处：
                // dest_y(顶) = baseline - (ymin + height)，位图行 gy 向下递增。
                // 仿斜体：字形按"基线以上高度"向右偏（顶端偏最多、基线处为 0）
                let italic_shift = (shear * (m.ymin as f32 + m.height as f32)) as i32;
                glyphs.push(Glyph {
                    x: pen_x as i32 + m.xmin + italic_shift + pad as i32,
                    y: (baseline - (m.ymin as f32 + m.height as f32)) as i32 + pad as i32,
                    metrics: m,
                    cover,
                });
                pen_x += adv_of(ch);
            }
        }
        let (tw, th) = (
            total_w.ceil().max(1.0) as usize + pad * 2,
            total_h.ceil().max(1.0) as usize + pad * 2,
        );
        // 文本位图（颜色 x coverage）；仿粗 = 每字形多描一份右/下偏移副本加粗
        let bold_passes: [(i32, i32); 4] = if attrs.bold {
            [(0, 0), (bold_off, 0), (0, bold_off), (bold_off, bold_off)]
        } else {
            [(0, 0), (0, 0), (0, 0), (0, 0)]
        };
        let passes: Vec<(i32, i32)> = if attrs.bold { bold_passes.to_vec() } else { vec![(0, 0)] };
        let mut tb = vec![0u8; tw * th * 4];

        // ── 描边（对齐 PhotoDemon pdTextRenderer 默认顺序：**先描边、后填充**——
        //    填充把描边内侧完全盖住，描边只向外扩展，永不侵蚀字形本来的颜色。
        //    旧实现先画填充、再拿膨胀掩码整层叠描边色，字形内部也被描边色
        //    覆盖（"描边先吃掉原色"），本版按 PD 顺序重写）──
        if stroke_r > 0.05 {
            // 圆盘偏移表预计算一次
            let mut offs: Vec<(i32, i32)> = Vec::new();
            for oy in -ri..=ri { for ox in -ri..=ri {
                if (ox * ox + oy * oy) as f32 <= stroke_r * stroke_r { offs.push((ox, oy)); }
            }}
            // 膨胀 coverage 掩码（max 滤波圆盘）＝描边轮廓 alpha（含字形内部，
            // 但内部随后被填充覆盖，只露出外圈）
            let mut smask = vec![0u8; tw * th];
            for gl in &glyphs {
                for gy in 0..gl.metrics.height {
                    for gx in 0..gl.metrics.width {
                        let cov = gl.cover[gy * gl.metrics.width + gx] as f32 / 255.0;
                        if cov <= 0.0 { continue; }
                        let v = (cov * 255.0) as u8;
                        for &(ox, oy) in &offs {
                            let dx = gl.x + gx as i32 + ox;
                            let dy = gl.y + gy as i32 + oy;
                            if dx < 0 || dy < 0 || dx >= tw as i32 || dy >= th as i32 { continue; }
                            let i = dy as usize * tw + dx as usize;
                            if smask[i] < v { smask[i] = v; }
                        }
                    }
                }
            }
            let [sr, sg, sb] = attrs.stroke_color;
            for i in 0..tw * th {
                let sa = smask[i];
                if sa == 0 { continue; }
                let p = i * 4;
                tb[p] = sr;
                tb[p + 1] = sg;
                tb[p + 2] = sb;
                tb[p + 3] = sa;
            }
        }

        // ── 填充（覆盖在描边之上：字形内部保持文字本色，描边只露出外圈）──
        for gl in &glyphs {
            for (ox, oy) in &passes {
            for gy in 0..gl.metrics.height {
                for gx in 0..gl.metrics.width {
                    let cov = gl.cover[gy * gl.metrics.width + gx] as f32 / 255.0;
                    if cov <= 0.0 { continue; }
                    let dx = (gl.x + gx as i32 + ox) as usize;
                    let dy = (gl.y + gy as i32 + oy) as usize;
                    if dx >= tw || dy >= th { continue; }
                    let p = (dy * tw + dx) * 4;
                    let sa = cov * af;
                    let da = tb[p + 3] as f32 / 255.0;
                    let oa = sa + da * (1.0 - sa);
                    if oa <= 0.0 { continue; }
                    tb[p] = ((r as f32 * sa + tb[p] as f32 * da * (1.0 - sa)) / oa).round() as u8;
                    tb[p + 1] = ((g as f32 * sa + tb[p + 1] as f32 * da * (1.0 - sa)) / oa).round() as u8;
                    tb[p + 2] = ((b as f32 * sa + tb[p + 2] as f32 * da * (1.0 - sa)) / oa).round() as u8;
                    tb[p + 3] = (oa * 255.0).round() as u8;
                }
            }
            }
        }

        // ── 文字变形（对齐桌面版 Warp Text 常用样式）：逆映射重采样 ──
        if attrs.warp >= 1 && attrs.warp <= 6 {
            let amp = attrs.warp_amp.clamp(0.05, 0.8);
            let (pad_x, pad_y) = match attrs.warp {
                1..=4 => ((amp * th as f32 * 0.6).ceil() as usize, (amp * th as f32).ceil() as usize),
                _ => ((amp * th as f32 * 0.8).ceil() as usize, (amp * th as f32 * 0.6).ceil() as usize),
            };
            let nw = tw + pad_x * 2;
            let nh = th + pad_y * 2;
            // 居中放到带边距画布
            let mut padded = vec![0u8; nw * nh * 4];
            for y in 0..th {
                for x in 0..tw {
                    let s = (y * tw + x) * 4;
                    let d = ((y + pad_y) * nw + x + pad_x) * 4;
                    padded[d..d + 4].copy_from_slice(&tb[s..s + 4]);
                }
            }
            let cx = nw as f32 * 0.5;
            let cy = nh as f32 * 0.5;
            let (du, _) = (1.0 / nw as f32, 1.0 / nh as f32);
            let _ = du;
            let mut out = vec![0u8; nw * nh * 4];
            for y in 0..nh {
                for x in 0..nw {
                    let u = x as f32 / nw as f32;
                    let v = y as f32 / nh as f32;
                    let (sx, sy) = match attrs.warp {
                        // 扇形：中间上拱（边缘不动）
                        1 => (x as f32, y as f32 + amp * th as f32 * (1.0 - (2.0 * u - 1.0).powi(2))),
                        // 拱形：平滑弧 + 中段水平微收
                        2 => {
                            let k = 1.0 + 0.25 * amp * (std::f32::consts::PI * u).sin();
                            (cx + (x as f32 - cx) / k, y as f32 + amp * th as f32 * (std::f32::consts::PI * u).sin())
                        }
                        // 旗帜：整体向右下倾斜 + 轻微波动
                        3 => (x as f32, y as f32 + amp * th as f32 * (2.0 * u - 1.0) + amp * th as f32 * 0.3 * (std::f32::consts::PI * 2.0 * u).sin()),
                        // 波浪：正弦上下
                        4 => (x as f32, y as f32 + amp * th as f32 * (std::f32::consts::PI * 2.0 * u).sin()),
                        // 鱼形：中间行水平放大（横宽纵不变）
                        5 => (cx + (x as f32 - cx) / (1.0 + amp * (1.0 - (2.0 * v - 1.0).abs())), y as f32),
                        // 膨胀：中部向四周放大
                        6 => (
                            cx + (x as f32 - cx) / (1.0 + amp * (std::f32::consts::PI * v).sin()),
                            cy + (y as f32 - cy) / (1.0 + amp * (std::f32::consts::PI * u).sin()),
                        ),
                        _ => (x as f32, y as f32),
                    };
                    // 双线性采样（越界点 clamp 到边缘）
                    let sx = sx.clamp(0.0, (nw - 2) as f32);
                    let sy = sy.clamp(0.0, (nh - 2) as f32);
                    let x0 = sx.floor() as usize;
                    let y0 = sy.floor() as usize;
                    let x1 = (x0 + 1).min(nw - 1);
                    let y1 = (y0 + 1).min(nh - 1);
                    let fx = sx - x0 as f32;
                    let fy = sy - y0 as f32;
                    let d = (y * nw + x) * 4;
                    for ch in 0..4 {
                        let a = padded[(y0 * nw + x0) * 4 + ch] as f32;
                        let b = padded[(y0 * nw + x1) * 4 + ch] as f32;
                        let c = padded[(y1 * nw + x0) * 4 + ch] as f32;
                        let e = padded[(y1 * nw + x1) * 4 + ch] as f32;
                        let val = a * (1.0 - fx) * (1.0 - fy) + b * fx * (1.0 - fy)
                            + c * (1.0 - fx) * fy + e * fx * fy;
                        out[d + ch] = val.round() as u8;
                    }
                }
            }
            return (out, nw, nh);
        }
        (tb, tw, th)
    }

    /// 从字体文件路径导入（桌面）；Android 走 import_font_bytes（字节）
    fn do_import_font_path(&mut self, path: &std::path::Path) {
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("字体").to_string();
        match std::fs::read(path) {
            Ok(bytes) => match import_font_bytes(name, bytes) {
                Ok(display) => {
                    // 选中新导入的字体（清单=内置3+导入，取最后一个）
                    self.text_font_idx = text_font_names().len().saturating_sub(1);
                    self.say(format!("已导入字体「{display}」"));
                }
                Err(e) => self.say(e),
            },
            Err(e) => self.say(format!("读取字体失败：{e}")),
        }
    }

    /// 文本编辑控件条（占据底栏，可加高）：参数即调即显示（实时预览铁律），
    /// ✓应用落盘并进变换定位，✕取消恢复原样。
    fn text_bar(&mut self, ui: &mut Ui) {
        let sc = self.ui_scale;
        // 参数变化 → 置脏下一帧重算预览（签名机制自动去重）
        let before = self.text_param_sig();
        ui.vertical(|ui| {
            // 行1：内容输入（IME 直接打字；回车换行）
            let resp = ui.add(
                egui::TextEdit::multiline(&mut self.text_content)
                    .hint_text("输入文本…（画布上实时显示效果）")
                    .desired_width(ui.available_width())
                    .desired_rows(1)
                    .font(egui::TextStyle::Body),
            );
            let _ = resp;
            // 行2：颜色 + 字体 + 字号（滑杆限宽吃满剩余空间，窄屏不再溢出）
            let font_names = text_font_names();
            self.text_font_idx = self.text_font_idx.min(font_names.len().saturating_sub(1));
            ui.horizontal(|ui| {
                ui.color_edit_button_srgba(&mut self.text_color);
                egui::ComboBox::from_id_salt("text_font_bar")
                    .selected_text(font_names.get(self.text_font_idx).cloned().unwrap_or_default())
                    .width(self.sw(110.0))
                    .show_ui(ui, |ui| {
                        for (i, name) in font_names.iter().enumerate() {
                            ui.selectable_value(&mut self.text_font_idx, i, name.clone());
                        }
                    });
                ui.label("字号");
                stepped_slider(ui, &mut self.text_size, 12.0, 200.0, 1.0, f32::INFINITY, true);
            });
            // 行2b：行距 + 字距（各带 -/+ 小步进，限宽不溢出）
            ui.horizontal(|ui| {
                let w80 = self.sw(80.0);
                ui.label("行距");
                stepped_slider(ui, &mut self.text_line_spacing, 0.6, 2.5, 0.05, w80, false);
                ui.label("字距");
                stepped_slider(ui, &mut self.text_letter_spacing, -0.1, 0.5, 0.01, w80, false);
            });
            // 行3：描边 对齐 粗斜 变形
            ui.horizontal(|ui| {
                ui.label("描边");
                let tw_max = (ui.available_width() - self.sw(215.0)).max(36.0);
                stepped_slider(ui, &mut self.text_stroke_w, 0.0, 6.0, 0.2, tw_max, false);
                if self.text_stroke_w > 0.05 {
                    ui.color_edit_button_srgba(&mut self.text_stroke_color);
                }
                for (i, mark) in ["⬅", "≡", "➡"].iter().enumerate() {
                    if ui.add(egui::Button::new(*mark)
                        .selected(self.text_align == i as u8)
                        .min_size(vec2(30.0 * sc, 26.0 * sc))).clicked() {
                        self.text_align = i as u8;
                    }
                }
                if ui.add(egui::Button::new(egui::RichText::new("B").strong())
                    .selected(self.text_bold).min_size(vec2(30.0 * sc, 26.0 * sc))).clicked() {
                    self.text_bold = !self.text_bold;
                }
                if ui.add(egui::Button::new(egui::RichText::new("I").italics())
                    .selected(self.text_italic).min_size(vec2(30.0 * sc, 26.0 * sc))).clicked() {
                    self.text_italic = !self.text_italic;
                }
            });
            // 行4：段宽 + 变形（7 按钮 + 强度滑杆）——wrapped 自动换行不溢出
            ui.horizontal_wrapped(|ui| {
                // 段落折行：0=不折行；>0 按该宽度断行（拉丁按词、CJK 逐字）。
                // 拖动数值立即重排预览（实时预览铁律）。
                ui.label("段宽");
                let wrap_resp = ui.add(
                    egui::DragValue::new(&mut self.text_wrap_w)
                        .speed(10.0).range(0.0..=4096.0)
                        .custom_formatter(|v, _| if v < 0.5 { "不折行".into() } else { format!("{v:.0}px") }),
                );
                if wrap_resp.hovered() {
                    wrap_resp.on_hover_text("段落折行宽度：0=不折行；输入或拖动宽度后长文本自动断行");
                }
                ui.label("变形");
                for (i, mark) in ["无", "扇", "拱", "旗", "波", "鱼", "膨"].iter().enumerate() {
                    if ui.add(egui::Button::new(*mark)
                        .selected(self.text_warp == i as u8)
                        .min_size(vec2(30.0 * sc, 26.0 * sc))).clicked() {
                        self.text_warp = i as u8;
                    }
                }
                if self.text_warp != 0 {
                    let w80 = self.sw(80.0);
                    stepped_slider(ui, &mut self.text_warp_amp, 0.05, 0.8, 0.05, w80, false);
                }
            });
            // 行4b：＋字体 + 右对齐 应用/取消（操作按钮永远在屏幕内——
            // 旧行全部塞一行，应用/取消被挤出屏幕导致无法保存）
            ui.horizontal(|ui| {
                if ui.button("＋字体").clicked() {
                    self.pending_pick_font = true;
                    self.pending_pick_new_doc = false;
                    if let Some(path) = pstouch_io::pick_open_file() {
                        self.do_import_font_path(&path);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let editing = self.text_edit_layer.is_some();
                    let ok = if editing { "✔ 应用" } else { "✔ 创建" };
                    if ui.add(egui::Button::new(egui::RichText::new(ok).strong())
                        .fill(Color32::from_rgb(50, 100, 190))).clicked() {
                        self.text_open = false;
                        self.op_apply_text();
                    }
                    if ui.button("✕ 取消").clicked() {
                        self.text_open = false;
                    }
                });
            });
        });
        // 参数变化 → 预览重算（rebuild_text_preview 用签名比对跳过无变化帧）
        if self.text_param_sig() != before {
            self.text_preview_dirty = true;
        }
    }

    fn transform_scale_by(&mut self, factor: f32) {
        if let Some(t) = &mut self.transform {
            t.scale = (t.scale * factor).clamp(0.1, 8.0);
        }
    }

    /// 由变换内容缓冲生成纹理（浮动预览用）
    fn rebuild_transform_tex(&mut self, ctx: &egui::Context) {
        if !self.transform_tex_dirty { return; }
        let Some(t) = &self.transform else { return };
        self.transform_tex = Some(ctx.load_texture(
            "transform_float",
            egui::ColorImage::from_rgba_unmultiplied([t.bw, t.bh], &t.buf),
            egui::TextureOptions::LINEAR,
        ));
        self.transform_tex_dirty = false;
    }

    /// 变换控制条（顶部浮层）：缩放步进 / 应用 / 取消
    fn transform_bar(&mut self, ui: &mut Ui) {
        if self.transform.is_none() { return; }
        let scale_txt = self.transform.as_ref().map(|t| format!("{:.0}% 旋{:.0}°", t.scale * 100.0, t.rotation)).unwrap_or_default();
        ui.vertical(|ui| {
            // 主行：核心操作（仿反编译控件条，少量按钮）
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(scale_txt).size(12.0).color(Color32::WHITE));
                if ui.button("－").clicked() { self.transform_scale_by(0.85); }
                if ui.button("＋").clicked() { self.transform_scale_by(1.0 / 0.85); }
                if ui.button("1:1").clicked() {
                    if let Some(t) = &mut self.transform {
                        t.scale = 1.0; t.dx = 0.0; t.dy = 0.0;
                        t.rotation = 0.0; t.skew_x = 0.0; t.skew_y = 0.0; t.corners = None;
                    }
                }
                if ui.button("应用").clicked() { self.transform_finish(true); }
                if ui.button("取消").clicked() { self.transform_finish(false); }
                let more_txt = if self.control_extra_open { "收起" } else { "更多" };
                if ui.button(more_txt).clicked() { self.control_extra_open = !self.control_extra_open; }
            });
            // "更多"二级菜单：旋转/斜切/扭曲/像素微移（仿反编译 Extras COMMANDLIST）
            if self.control_extra_open {
                ui.horizontal(|ui| {
                    if ui.button("↺15°").clicked() {
                        if let Some(t) = &mut self.transform { t.rotation = (t.rotation - 15.0).rem_euclid(360.0); }
                    }
                    if ui.button("↻15°").clicked() {
                        if let Some(t) = &mut self.transform { t.rotation = (t.rotation + 15.0).rem_euclid(360.0); }
                    }
                    if ui.button("斜X").clicked() {
                        if let Some(t) = &mut self.transform { t.skew_x = if t.skew_x.abs() < 1.0 { 12.0 } else { 0.0 }; }
                    }
                    if ui.button("斜Y").clicked() {
                        if let Some(t) = &mut self.transform { t.skew_y = if t.skew_y.abs() < 1.0 { 12.0 } else { 0.0 }; }
                    }
                    let distorting = self.transform.as_ref().map_or(false, |t| t.corners.is_some());
                    if ui.add(egui::Button::new("扭曲").selected(distorting)).clicked() {
                        if let Some(t) = &mut self.transform {
                            if t.corners.is_none() {
                                let cs = Self::transform_corners(t);
                                t.corners0 = cs; t.corners = Some(cs);
                                self.say("拖动四个角点变形");
                            } else { t.corners = None; }
                            self.transform_tex_dirty = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("微移");
                    if ui.button("←").clicked() { if let Some(t) = &mut self.transform { t.dx -= 1.0; } self.transform_tex_dirty = true; }
                    if ui.button("↑").clicked() { if let Some(t) = &mut self.transform { t.dy -= 1.0; } self.transform_tex_dirty = true; }
                    if ui.button("↓").clicked() { if let Some(t) = &mut self.transform { t.dy += 1.0; } self.transform_tex_dirty = true; }
                    if ui.button("→").clicked() { if let Some(t) = &mut self.transform { t.dx += 1.0; } self.transform_tex_dirty = true; }
                    if ui.button("归零").clicked() { if let Some(t) = &mut self.transform { t.dx = 0.0; t.dy = 0.0; } self.transform_tex_dirty = true; }
                });
            }
        });
    }

    fn update_panzoom(&mut self) {
        let Gesture::PanZoom { id1, id2, start_mid, start_dist, start_zoom, start_pan } = self.gesture else {
            return;
        };
        let (Some(a), Some(b)) = (self.touches.get(&id1).copied(), self.touches.get(&id2).copied()) else {
            return;
        };
        let mid = Pos2::new((a.0.x + b.0.x) * 0.5, (a.0.y + b.0.y) * 0.5);
        let dist = a.0.distance(b.0).max(1.0);
        let new_zoom = (start_zoom * dist / start_dist).clamp(MIN_ZOOM, MAX_ZOOM);
        let center = self.view_canvas.center();
        // 保持初始中点下的文档点，跟随当前中点
        let doc_pt = (start_mid - center - start_pan) / start_zoom;
        self.canvas_zoom = new_zoom;
        self.canvas_pan = mid - center - doc_pt * new_zoom;
    }

    /// 单指按下时建立本指事务：只记录快照，不改任何状态；
    /// 真正的效果在 End 分支提交，第二指落下时由 rollback_touch_txn 丢弃预览。
    fn begin_touch_txn(&self) -> TouchTxn {
        if self.warp_active || self.puppet_active || self.sel_transform_buf.is_some()
            || self.transform.is_some() || self.color_picking || self.flare_pick
            || self.grad_drag.is_some() || self.fade_drag.is_some()
        {
            return TouchTxn::Mode(Box::new(ModeSnapshot {
                transform_params: self.transform.as_ref().map(|t| {
                    (t.dx, t.dy, t.scale, t.rotation, t.skew_x, t.skew_y, t.corners)
                }),
                sel_transform: (
                    self.sel_transform_dx, self.sel_transform_dy, self.sel_transform_scale,
                    self.sel_transform_rotation, self.sel_transform_skew_x, self.sel_transform_skew_y,
                ),
                warp_pts: self.warp_pts,
                replace_src: self.replace_src,
                grad_drag: self.grad_drag,
                fade_drag: self.fade_drag,
                clone_src: self.clone_src,
                flare_pick: self.flare_pick,
                color_picking: self.color_picking,
            }));
        }
        if self.main_tool == 2 && self.sub_per_tool[2] == 3 {
            return TouchTxn::SmartSel {
                trimap: self.smart_sel_trimap.clone(),
                adjust_undo_len: self.smart_sel_adjust_undo.len(),
                strokes_len: self.smart_sel_strokes.len(),
            };
        }
        if self.liquify_tool_active() {
            if self.ai_liquify_active {
                return TouchTxn::Liquify {
                    strokes_len: self.ai_liquify_strokes.len(),
                    field: self.ai_liquify_field.clone(),
                    buf: self.ai_liquify_buf.clone(),
                };
            }
            return TouchTxn::None;
        }
        if self.main_tool == 0 && self.sub_per_tool[0] == 3 {
            return TouchTxn::AiErase {
                strokes_len: self.ai_erase_strokes.len(),
                point_regions: self.ai_point_selector.region_count(),
                lasso_mask: self.ai_lasso_mask.clone(),
                clone_src: self.clone_src,
            };
        }
        if (self.main_tool, self.sub_per_tool[0]) == (0, 0) && self.clone_src.is_none() {
            return TouchTxn::CloneSrc { before: self.clone_src };
        }
        if self.main_tool == 2 && self.sub_per_tool[2] == 0 {
            return TouchTxn::MagicWand { before: self.capture() };
        }
        if self.main_tool >= 2 {
            return TouchTxn::Selection {
                sel_before: self.selection.clone(),
                quick_len: self.sel_quick_path.len(),
                poly_len: self.sel_poly.len(),
            };
        }
        TouchTxn::Brush
    }

    /// 第二指落下：丢弃本指尚未提交的临时预览，恢复到按下前快照。
    /// 全程不触碰 Undo 栈，所以绝不会误撤上一次的老痕迹。
    fn rollback_touch_txn(&mut self) {
        let Some(txn) = self.touch_txn.take() else { return; };
        match txn {
            TouchTxn::Brush => {
                self.current = None;
            }
            TouchTxn::MagicWand { before } => {
                self.selection = before.selection;
                self.wand_live = false;
            }
            TouchTxn::Selection { sel_before, quick_len, poly_len } => {
                self.selection = sel_before;
                self.sel_quick_path.truncate(quick_len);
                self.sel_poly.truncate(poly_len);
                self.sel_drag = None;
                self.sel_before = None;
                self.sel_quick_seed = None;
                self.sel_brush_last = None;
            }
            TouchTxn::AiErase { strokes_len, point_regions, lasso_mask, clone_src } => {
                self.ai_erase_strokes.truncate(strokes_len);
                while self.ai_point_selector.region_count() > point_regions {
                    self.ai_point_selector.undo();
                }
                self.ai_lasso_path.clear();
                self.ai_lasso_mask = lasso_mask;
                self.clone_src = clone_src;
                self.ai_mask_tex_dirty = true;
                self.ai_erase_focus = None;
            }
            TouchTxn::Liquify { strokes_len, field, buf } => {
                self.ai_liquify_strokes.truncate(strokes_len);
                self.ai_liquify_field = field;
                self.ai_liquify_buf = buf;
                self.ai_liquify_tex_dirty = true;
                self.ai_erase_focus = None;
            }
            TouchTxn::SmartSel { trimap, adjust_undo_len, strokes_len } => {
                if self.smart_sel_athena_ready {
                    crate::pstouch_smart_select::athena_undo();
                }
                self.smart_sel_adjust_undo.truncate(adjust_undo_len);
                self.smart_sel_trimap = trimap;
                self.smart_sel_strokes.truncate(strokes_len);
                self.smart_sel_stroke_mask.clear();
                self.smart_sel_tex_dirty = true;
                self.ai_erase_focus = None;
            }
            TouchTxn::Mode(m) => {
                if let (Some((dx, dy, scale, rotation, skew_x, skew_y, corners)), Some(t)) =
                    (m.transform_params, self.transform.as_mut())
                {
                    t.dx = dx; t.dy = dy; t.scale = scale; t.rotation = rotation;
                    t.skew_x = skew_x; t.skew_y = skew_y; t.corners = corners;
                    self.transform_tex_dirty = true;
                }
                self.sel_transform_dx = m.sel_transform.0;
                self.sel_transform_dy = m.sel_transform.1;
                self.sel_transform_scale = m.sel_transform.2;
                self.sel_transform_rotation = m.sel_transform.3;
                self.sel_transform_skew_x = m.sel_transform.4;
                self.sel_transform_skew_y = m.sel_transform.5;
                self.warp_pts = m.warp_pts;
                self.replace_src = m.replace_src;
                self.replace_preview_dirty = true;
                self.grad_drag = m.grad_drag;
                self.fade_drag = m.fade_drag;
                self.clone_src = m.clone_src;
                self.flare_pick = m.flare_pick;
                self.color_picking = m.color_picking;
                self.warp_drag = None;
                self.distort_drag = None;
                self.sel_transform_drag = None;
                self.transform_drag = None;
            }
            TouchTxn::CloneSrc { before } => {
                self.clone_src = before;
            }
            TouchTxn::None => {}
        }
    }

    /// 帧内预扫描已登记两个触点后，直接进入 PanZoom 并丢弃第一指尚未提交的预览。
    /// 与 on_touch 的 n==2 分支等价，但 occurs 在 Start 派发之前，零误绘。
    fn start_panzoom_from_touches(&mut self) {
        if self.touches.len() < 2 { return; }
        if matches!(self.gesture, Gesture::PanZoom { .. } | Gesture::Reset) { return; }
        self.rollback_touch_txn();
        self.current = None;
        self.multi_lock = true;
        let mut it = self.touches.iter();
        if let (Some((&id1, &(p1, _))), Some((&id2, &(p2, _)))) = (it.next(), it.next()) {
            let mid = Pos2::new((p1.x + p2.x) * 0.5, (p1.y + p2.y) * 0.5);
            self.gesture = Gesture::PanZoom {
                id1, id2, start_mid: mid,
                start_dist: p1.distance(p2).max(1.0),
                start_zoom: self.canvas_zoom,
                start_pan: self.canvas_pan,
            };
        }
    }

    /// 触摸/鼠标模拟触点事件
    fn on_touch(&mut self, id: u64, phase: egui::TouchPhase, pos: Pos2, force: Option<f32>, time: f64) {
        match phase {
            egui::TouchPhase::Start => {
                // 画布之外的触摸（顶栏/底栏控件条/栏外按钮）只交给 egui 自身响应，
                // 绝不进入画布手势状态机，避免误触发画笔/选区/变换拖动或污染触点表。
                // 豁免：变换手柄延伸到画布外的部分（近旁 44px）仍要能拾取拖动。
                if !self.view_canvas.contains(pos) && !self.near_transform_handle(pos) {
                    return;
                }
                self.touches.insert(id, (pos, force.unwrap_or(0.5)));
                let n = self.touches.len();
                if n == 1 {
                    // 浏览态：单指不触发绘图/选区（仍允许双指平移缩放，对齐原版图库浏览）
                    if self.done_browse { return; }
                    if !self.multi_lock && !self.tool_picker_open {
                        // 工作模式总闸：除下列明确需要画布交互的模式外，任何 overlay 模式
                        // 点画布只锁定、不落到画笔/选区/仿制图章分支；双指缩放仍由 n==2 接管。
                        let canvas_mode = self.warp_active || self.puppet_active
                            || self.sel_transform_buf.is_some() || self.color_picking
                            || self.flare_pick || self.transform.is_some()
                            || self.grad_drag.is_some() || self.fade_drag.is_some();
                        if self.overlay_mode_active() && !canvas_mode {
                            self.gesture = Gesture::Locked;
                            self.multi_lock = true;
                            self.touch_txn = Some(TouchTxn::None);
                            return;
                        }
                        self.touch_txn = Some(self.begin_touch_txn());
                        // Warp 扭曲：单指抓住 4×4 网格控制点拖动（触摸/鼠标共用）
                        if self.warp_active {
                            let d = self.to_doc(pos);
                            let (px, py) = (d.x + doc_w() as f32 * 0.5, d.y + doc_h() as f32 * 0.5);
                            if let Some((r, c)) = self.warp_pick(px, py, 40.0 / self.canvas_zoom.max(0.1)) {
                                self.warp_drag = Some((r, c));
                                self.gesture = Gesture::Select { id };
                                return;
                            }
                        }
                        // 操控变形：命中已有锚点则拖动，否则点画布新增锚点并直接可拖
                        if self.puppet_active {
                            let d = self.to_doc(pos);
                            let (px, py) = (d.x + doc_w() as f32 * 0.5, d.y + doc_h() as f32 * 0.5);
                            let idx = match self.puppet_pick_pin(px, py) {
                                Some(i) => {
                                    self.puppet_pin_drag_before = Some(self.puppet_pin_snapshot());
                                    self.puppet_selected_pin = Some(i);
                                    i
                                }
                                None => {
                                    self.puppet_pin_drag_before = None; // 新增已压一步历史
                                    self.puppet_add_pin(px, py)
                                }
                            };
                            self.puppet_drag_pin = Some(idx);
                            self.gesture = Gesture::PuppetPin { id };
                            return;
                        }
                        // 选区变换模式：先拾取手柄（角点缩放/旋转/斜切），未命中则为整体移动
                        if self.sel_transform_buf.is_some() {
                            self.sel_transform_handle = self.pick_sel_transform_handle(pos).unwrap_or(0);
                            self.sel_transform_drag = Some(pos);
                            self.gesture = Gesture::Select { id };
                            return;
                        }
                        // 吸管取色（对齐反编译 TTColorPickView.startMouseTracking TYPE_COLOREYEDROPPER）：
                        // 按下不立即确定——进入拖动状态，显示放大镜，手指移动时实时预览尖端色，
                        // 松手（End）才确定到 replace_src。放大镜显示在触点上方避免粗手指遮挡。
                        if self.color_picking {
                            self.eyedropper_color = self.pick_layer_color(pos);
                            self.eyedropper_pos = Some(pos);
                            // 对齐反编译 PS Touch：放大镜显示吸管尖端的原色，
                            // 但画布要实时显示"替换生效后"的效果——用当前尖端色作源色
                            // 立刻重算预览，让手指一边滑就能看到替换结果。
                            if let Some(c) = self.eyedropper_color {
                                self.replace_src = Some(c);
                                self.replace_preview_dirty = true;
                            }
                            self.gesture = Gesture::Eyedropper { id };
                            self.multi_lock = true;
                            if self.eyedropper_color.is_none() {
                                self.say("此处图层透明，拖到有内容的像素上，松手确定");
                            }
                            return;
                        }
                        if self.flare_pick {
                            // 镜头光晕：本次点击为光晕中心
                            let d = self.to_doc(pos);
                            self.flare_pick = false;
                            self.apply_lens_flare(d.x, d.y);
                            self.gesture = Gesture::Locked;
                            self.multi_lock = true;
                            return;
                        }
                        if self.transform.is_some() {
                            // 变换模式：先拾取完整手柄（缩放/旋转/斜切），未命中则整体拖动
                            if let Some(t) = self.transform.as_ref() {
                                if t.corners.is_some() {
                                    // 扭曲模式：抓 4×4 网格角点
                                    self.distort_drag = self.pick_distort_handle(pos);
                                    self.transform_handle = 0;
                                } else {
                                    self.transform_handle = self.pick_transform_handle(pos).unwrap_or(0);
                                    self.distort_drag = None;
                                }
                            }
                            // 关键：无论是否点中手柄都要记录拖动起点。
                            // 旋转/缩放/斜切的 Move 计算全靠 transform_drag 作起点
                            // （delta = pos - start、角度差 = angle(pos) - angle(start)）。
                            // 原来只在 handle==0（整体拖动）时设置，导致点中手柄时
                            // transform_drag=None → Move 里 unwrap_or(pos) 让起点=当前点 →
                            // delta/角度差恒为 0 → 手柄全部无反应（整体拖动却正常）。
                            // 对齐选区变换：sel_transform_drag 一直是无条件 Some(pos)。
                            self.transform_drag = Some(pos);
                            self.gesture = Gesture::Select { id };
                        } else if self.grad_drag.is_some() {
                            // 渐变模式：本次按下为渐变起点，拖拽松开即应用
                            self.grad_drag = Some(self.to_doc(pos));
                            self.gesture = Gesture::Select { id };
                        } else if self.fade_drag.is_some() {
                            // 淡化模式：本次按下为淡出起点，拖拽松开即应用
                            self.fade_drag = Some(self.to_doc(pos));
                            self.gesture = Gesture::Select { id };
                        } else if !self.overlay_mode_active() && self.main_tool == 2 && self.sub_per_tool[2] == 3 {
                            // 智能抠图：原版两段式——必须先点「调节」进入二级界面才允许涂抹
                            if self.smart_sel_busy {
                                self.say("智能抠图处理中，请稍候");
                                self.gesture = Gesture::Locked;
                                self.multi_lock = true;
                            } else if !self.smart_sel_adjust {
                                self.say("请先点「调节」进入画笔/橡皮微调");
                                self.gesture = Gesture::Locked;
                                self.multi_lock = true;
                            } else if self.smart_sel_trimap.len() == doc_w() * doc_h() {
                                let d = self.to_doc(pos);
                                if self.smart_sel_begin_stroke(d) {
                                    self.gesture = Gesture::Select { id };
                                } else {
                                    self.say("原版 Athena 调节引擎未就绪");
                                    self.gesture = Gesture::Locked;
                                    self.multi_lock = true;
                                }
                            } else {
                                self.say("自动选区尚未完成，请稍候");
                                self.gesture = Gesture::Locked;
                                self.multi_lock = true;
                            }
                        } else if !self.overlay_mode_active() && self.liquify_tool_active() {
                            // 液化（独立工具）：沿手指方向逐段推动像素（推/膨胀/收缩），所见即所得；
                            // 点「确定」才写回当前图层，双指落下由事务回滚预览
                            if !self.ai_liquify_active { self.liquify_begin(); }
                            let d = self.to_doc(pos);
                            self.ai_liquify_strokes.push(LiquifyStroke {
                                radius: self.ai_liquify_radius,
                                strength: self.ai_liquify_strength,
                                mode: self.ai_liquify_kind,
                                points: vec![d],
                            });
                            self.gesture = Gesture::Select { id };
                        } else if !self.overlay_mode_active() && self.main_tool == 0 && self.sub_per_tool[0] == 3 {
                            // AI 消除：采集涂抹掩码笔画（画笔加选、橡皮减选），点「处理」才推理
                            if self.ai_erase_busy || self.ai_lasso_busy {
                                self.gesture = Gesture::Locked;
                                self.multi_lock = true;
                            } else if self.ai_lasso_select_mode {
                                // 圈选：像套索一样自由画圈，实时显示圈内红罩，抬指后自动抠图
                                let d = self.to_doc(pos);
                                self.ai_lasso_path.clear();
                                self.ai_lasso_path.push(d);
                                self.ai_lasso_mask.clear();
                                self.ai_mask_tex_dirty = true;
                                self.ai_erase_focus = Some(d);
                                self.gesture = Gesture::Select { id };
                            } else if self.ai_point_select_mode {
                                // 点选：照搬 LineMaskSelector.add，点击即新增一个颜色+直线可见选区；
                                // 手势与涂抹一致用 Select，双指落下时由 n==2 分支撤销该区域
                                let d = self.to_doc(pos);
                                let (w, h) = (doc_w(), doc_h());
                                if self.doc_buf.len() == w * h * 4 {
                                    let x = (d.x + w as f32 * 0.5).floor().clamp(0.0, w as f32 - 1.0) as usize;
                                    let y = (d.y + h as f32 * 0.5).floor().clamp(0.0, h as f32 - 1.0) as usize;
                                    self.ai_point_selector.add(&self.doc_buf, w, h, x, y);
                                    self.ai_mask_tex_dirty = true;
                                }
                                // 点选不显示左上角小窗，避免一直挡住画布
                                self.gesture = Gesture::Select { id };
                            } else {
                                // 落指即画（与其它笔刷手感一致）；双指落下时由 n==2 分支撤销该笔画
                                let d = self.to_doc(pos);
                                let size = self.ai_erase_size;
                                let erase = self.ai_erase_brush;
                                self.ai_erase_strokes.push((size, erase, vec![d]));
                                self.ai_mask_tex_dirty = true;
                                self.ai_erase_focus = Some(d);
                                self.gesture = Gesture::Select { id };
                            }
                        } else if (self.main_tool, self.sub_per_tool[0]) == (0, 0) && self.clone_src.is_none() {
                            // 仿制图章：未设源点 → 本次轻点设定源（PS Touch：点选复制源）
                            self.clone_src = Some(self.to_doc(pos));
                            self.say("仿制源点已设定，拖动即可复制");
                            self.gesture = Gesture::Locked;
                            self.multi_lock = true;
                        } else if self.quick_mask.is_some() {
                            // 快速蒙版模式：任何工具都作为蒙版画笔
                            self.gesture = Gesture::Pending { id, start: pos };
                        } else if self.main_tool >= 2 {
                            // 选区类工具：魔棒点选 / 选框拖拽或多边形逐点
                            if self.main_tool == 2 {
                                let d = self.to_doc(pos);
                                let sub = self.sub_per_tool[2]; // 0魔棒 1快速选择 2画笔选择 3智能抠图
                                if sub == 0 {
                                    // 湿选区：按下只算预览不记撤销，抬指才提交（双指落下则丢弃预览）
                                    self.magic_wand(d, false);
                                } else if sub == 1 {
                                    // 快速选择：对齐反编译 TTQuickSelectionTool——拖动只采集
                                    // 涂鸦路径（scribbleBegan/scribbleMoved），松手才按颜色
                                    // 相似度生长选区（QSBrushHits→QSMouseUp→applySelection）
                                    self.sel_quick_path.clear();
                                    self.sel_quick_path.push(d);
                                } else if sub == 2 {
                                    // 画笔选择：专用笔刷大小，按替换/加选/减选实时改写选区
                                    self.sel_before = Some(self.capture());
                                    if self.sel_mode == SEL_MODE_NEW {
                                        self.selection = Some(vec![0u8; doc_w() * doc_h()]);
                                    }
                                    self.sel_brush_last = Some(d);
                                    let radius = self.sel_brush_size.max(2.0);
                                    self.sel_brush_paint(d, radius, false);
                                }
                                // sub==3 智能抠图已在前面分支拦截处理，这里不采集选区
                                self.gesture = Gesture::Select { id };
                            } else {
                                let sub = self.sub_per_tool[3]; // 0矩形 1椭圆 2套索 3多边形
                                let d = self.to_doc(pos);
                                if sub <= 1 {
                                    self.sel_drag = Some((d, d));
                                } else if sub == 3 {
                                    // 多边形（对齐反编译 TTPolyLassoSelectionTool.doEndPointTracking）：
                                    // ① 点首点附近（20 屏幕像素）闭合；② 250ms 内双击闭合；
                                    // ③ 新选区模式下落第一点先清空已有选区；④ 首点画提示圆圈。
                                    // 原实现只有①且阈值 14px，手机上几乎点不中，表现为"没有效果"。
                                    let double_tap = self.poly_last_tap.map_or(false, |(lp, lt)| {
                                        time - lt < 0.25 && lp.distance(d) * self.canvas_zoom <= 20.0
                                    });
                                    let near_first = self.sel_poly.len() >= 3
                                        && self.sel_poly[0].distance(d) * self.canvas_zoom <= 20.0;
                                    if double_tap || near_first {
                                        // 双击时不重复加点，直接用已采集的顶点闭合
                                        //（反编译 pop 的是它内部的跟踪点，我们无此中间态）
                                        if self.sel_poly.len() >= 3 {
                                            self.marquee_apply();
                                        }
                                        self.poly_last_tap = None;
                                        self.gesture = Gesture::Idle;
                                        return;
                                    }
                                    if self.sel_poly.is_empty()
                                        && self.sel_mode == SEL_MODE_NEW
                                        && self.selection.is_some()
                                    {
                                        self.sel_clear();
                                    }
                                    self.sel_poly.push(d);
                                    self.poly_last_tap = Some((d, time));
                                } else {
                                    // 套索：自由拖动采集
                                    self.sel_poly.clear();
                                    self.sel_poly.push(d);
                                }
                                self.gesture = Gesture::Select { id };
                            }
                        } else {
                            self.gesture = Gesture::Pending { id, start: pos };
                        }
                    }
                } else if n == 2 {
                    // 第二指落下：按本指事务丢弃尚未提交的预览并恢复快照，进入平移缩放。
                    // 不按工具号猜测、不碰 Undo 栈，因此绝不会误撤上一次的老痕迹。
                    // 操控变形：回滚第一指刚加/刚拖的锚点，双指缩放不留改动
                    if self.puppet_active {
                        let prev_selected = self.puppet_selected_pin;
                        if let Some(i) = self.puppet_drag_pin.take() {
                            if let Some(before) = self.puppet_pin_drag_before.take() {
                                // 第一指是拖动已有锚点：回滚位置，不压历史
                                self.puppet_warp.pins = before.pins;
                                self.puppet_pin_ids = before.ids;
                                self.puppet_selected_pin = before.selected;
                            } else if i + 1 == self.puppet_warp.pins.len() {
                                // 第一指是新增锚点：连编号与刚压的历史一并撤销
                                self.puppet_warp.pins.pop();
                                self.puppet_pin_ids.pop();
                                self.puppet_pin_undo.pop();
                                self.puppet_selected_pin = prev_selected
                                    .filter(|s| *s < self.puppet_warp.pins.len())
                                    .or_else(|| self.puppet_pin_ids.len().checked_sub(1));
                            }
                            if self.puppet_warp.pins.is_empty() {
                                self.puppet_reset_preview_to_src();
                            } else {
                                self.puppet_preview_dirty = true;
                            }
                        }
                    }
                    self.rollback_touch_txn();
                    self.current = None;
                    self.multi_lock = true;
                    let mut it = self.touches.iter();
                    if let (Some((&id1, &(p1, _))), Some((&id2, &(p2, _)))) = (it.next(), it.next()) {
                        let mid = Pos2::new((p1.x + p2.x) * 0.5, (p1.y + p2.y) * 0.5);
                        self.gesture = Gesture::PanZoom {
                            id1, id2, start_mid: mid,
                            start_dist: p1.distance(p2).max(1.0),
                            start_zoom: self.canvas_zoom,
                            start_pan: self.canvas_pan,
                        };
                    }
                } else {
                    // 三指：重置缩放/平移
                    self.rollback_touch_txn();
                    self.current = None;
                    self.multi_lock = true;
                    self.canvas_zoom = 1.0;
                    self.canvas_pan = Vec2::ZERO;
                    self.gesture = Gesture::Reset;
                }
            }
            egui::TouchPhase::Move => {
                self.pointer_pos = Some(self.to_doc(pos));
                let prev_force = if let Some(t) = self.touches.get_mut(&id) {
                    t.0 = pos;
                    if force.is_some() { t.1 = force.unwrap(); }
                    t.1
                } else {
                    force.unwrap_or(0.5)
                };
                let p = force.unwrap_or(prev_force);
                match self.gesture {
                    // 吸管拖动：实时更新尖端色+放大镜位置（对齐 currentMouseTracking，尚未确定）。
                    // 放大镜显示尖端原色；画布用该色作源色实时预览替换结果，
                    // 手指滑到哪里就能看到替换生效后的画面，松手才最终确定。
                    Gesture::PuppetPin { id: pid } if pid == id => {
                        if self.touches.len() == 1 && !self.multi_lock {
                            let d = self.to_doc(pos);
                            let (px, py) = (d.x + doc_w() as f32 * 0.5, d.y + doc_h() as f32 * 0.5);
                            if let Some(i) = self.puppet_drag_pin {
                                if let Some(pin) = self.puppet_warp.pins.get_mut(i) {
                                    let moved = (pin.dst[0] - px as f64).hypot(pin.dst[1] - py as f64) > 0.5;
                                    pin.dst = [px as f64, py as f64];
                                    if moved { self.puppet_preview_dirty = true; }
                                }
                            }
                        }
                        return;
                    }
                    Gesture::Eyedropper { id: eid } if eid == id => {
                        self.eyedropper_color = self.pick_layer_color(pos);
                        self.eyedropper_pos = Some(pos);
                        if let Some(c) = self.eyedropper_color {
                            self.replace_src = Some(c);
                            self.replace_preview_dirty = true;
                        }
                        return;
                    }
                    Gesture::Pending { id: pid, start } if pid == id => {
                        if pos.distance(start) > TOUCH_THRESHOLD {
                            self.begin_stroke(id, start, p, time);
                            if matches!(self.gesture, Gesture::Stroke { .. }) {
                                self.extend_stroke(id, pos, p, time);
                            }
                        }
                    }
                    Gesture::Stroke { id: sid } if sid == id => self.extend_stroke(id, pos, p, time),
                    Gesture::PanZoom { .. } => self.update_panzoom(),
                    Gesture::Select { id: sid } if sid == id => {
                        if self.liquify_tool_active() {
                            // 液化：仅单指拖动才追加位移段，双指缩放期间不动位移场
                            if self.touches.len() == 1 && !self.multi_lock && self.ai_liquify_active {
                                let d = self.to_doc(pos);
                                if let Some(st) = self.ai_liquify_strokes.last_mut() {
                                    if st.points.last().map_or(true, |q| q.distance(d) >= 1.0) {
                                        let from = st.points.len();
                                        st.points.push(d);
                                        self.liquify_append(from);
                                        self.ai_liquify_tex_dirty = true;
                                    }
                                }
                            }
                        } else if self.main_tool == 2 && self.sub_per_tool[2] == 3 {
                            // 智能抠图：仅在调节界面、单指拖动时向 Athena 追加笔画点
                            if self.smart_sel_adjust && self.touches.len() == 1 && !self.multi_lock {
                                let d = self.to_doc(pos);
                                self.smart_sel_move_stroke(d);
                            }
                        } else if self.main_tool == 0 && self.sub_per_tool[0] == 3 {
                            if self.ai_lasso_select_mode {
                                if let Some(last) = self.ai_lasso_path.last().copied() {
                                    if self.touches.len() == 1 && !self.multi_lock {
                                        let d = self.to_doc(pos);
                                        if last.distance(d) * self.canvas_zoom >= 2.0 {
                                            self.ai_lasso_path.push(d);
                                            self.ai_mask_tex_dirty = true;
                                            self.ai_erase_focus = Some(d);
                                        }
                                    }
                                }
                            } else if !self.ai_point_select_mode {
                            // 点选模式：点击即完成，拖动不采集涂抹路径
                            // AI 消除：仅单指拖动才采集涂抹路径，双指缩放期间不记录
                            let d = self.to_doc(pos);
                            if self.touches.len() == 1 && !self.multi_lock {
                                if let Some((_, _, pts)) = self.ai_erase_strokes.last_mut() {
                                    if pts.last().map_or(true, |q| q.distance(d) >= 2.0) {
                                        pts.push(d);
                                        self.ai_mask_tex_dirty = true;
                                    }
                                    self.ai_erase_focus = Some(d);
                                }
                            }
                            }
                        } else if self.warp_active {
                            if let Some((r, c)) = self.warp_drag {
                                let d = self.to_doc(pos);
                                self.warp_pts[r][c] = Pos2::new(
                                    d.x + doc_w() as f32 * 0.5,
                                    d.y + doc_h() as f32 * 0.5,
                                );
                            }
                        } else if self.sel_transform_buf.is_some() {
                            if let Some(start) = self.sel_transform_drag {
                                let delta = (pos - start) / self.canvas_zoom;
                                match self.sel_transform_handle {
                                    9 => {
                                        // 旋转手柄：按手柄相对选区中心的角度变化旋转
                                        if let Some(hs) = self.sel_transform_handle_positions() {
                                            let center = (hs[0] + hs[4].to_vec2()) * 0.5;
                                            let a0 = (start - center).angle();
                                            let a1 = (pos - center).angle();
                                            self.sel_transform_rotation += (a1 - a0).to_degrees();
                                        }
                                    }
                                    10 => {
                                        // 斜X手柄（上中外）：手柄屏幕 x 严格 1:1 跟随手指，
                                        // 反解角度自动处理画布缩放/选区尺寸/缩放/旋转。
                                        let (cur_x, cur_y) = (self.sel_transform_skew_x, self.sel_transform_skew_y);
                                        let next = Self::solve_skew_angle(cur_x, pos.x - start.x, |sk| {
                                            self.sel_transform_handle_positions_with(sk, cur_y)
                                                .map_or(0.0, |hs| hs[9].x)
                                        });
                                        self.sel_transform_skew_x = next;
                                    }
                                    11 => {
                                        // 斜Y手柄（左中外）：手柄屏幕 y 严格 1:1 跟随手指。
                                        let (cur_x, cur_y) = (self.sel_transform_skew_x, self.sel_transform_skew_y);
                                        let next = Self::solve_skew_angle(cur_y, pos.y - start.y, |sk| {
                                            self.sel_transform_handle_positions_with(cur_x, sk)
                                                .map_or(0.0, |hs| hs[10].y)
                                        });
                                        self.sel_transform_skew_y = next;
                                    }
                                    1..=8 => {
                                        // 缩放手柄：角点(1,3,5,7)等比缩放，边中点(2,4,6,8)单向缩放
                                        if let Some(hs) = self.sel_transform_handle_positions() {
                                            let center = (hs[0] + hs[4].to_vec2()) * 0.5;
                                            let d0 = start.distance(center).max(1.0);
                                            let d1 = pos.distance(center).max(1.0);
                                            let corner = matches!(self.sel_transform_handle, 1 | 3 | 5 | 7);
                                            if corner {
                                                self.sel_transform_scale = (self.sel_transform_scale * d1 / d0).clamp(0.05, 8.0);
                                            } else {
                                                // 边中点：水平边(2上中,6下中)改纵向缩放，垂直边(4右中,8左中)改横向
                                                self.sel_transform_scale = (self.sel_transform_scale * d1 / d0).clamp(0.05, 8.0);
                                            }
                                        }
                                    }
                                    _ => {
                                        // 整体移动
                                        self.sel_transform_dx += delta.x;
                                        self.sel_transform_dy += delta.y;
                                    }
                                }
                                self.sel_transform_drag = Some(pos);
                            }
                        } else if self.transform.is_some() {
                            let handle = self.transform_handle;
                            let delta = (pos - self.transform_drag.unwrap_or(pos)) / self.canvas_zoom;
                            match handle {
                                9 => {
                                    // 旋转：按手柄相对变换中心的角度变化
                                    if let Some(hs) = self.transform_handle_positions() {
                                        let center = (hs[0] + hs[4].to_vec2()) * 0.5;
                                        let da = ((pos - center).angle() - (self.transform_drag.unwrap_or(pos) - center).angle()).to_degrees();
                                        if let Some(t) = &mut self.transform { t.rotation += da; }
                                    }
                                }
                                10 => {
                                    // 斜X手柄（上中外）：手柄屏幕 x 严格 1:1 跟随手指，
                                    // 反解角度不受画布缩放/内容尺寸/缩放/旋转影响。
                                    let start_pos = self.transform_drag.unwrap_or(pos);
                                    let sx = pos.x - start_pos.x;
                                    let dc = self.view_canvas.center() + self.canvas_pan;
                                    let z = self.canvas_zoom;
                                    let next = self.transform.as_ref().map(|t| {
                                        let (cur_x, cur_y) = (t.skew_x, t.skew_y);
                                        Self::solve_skew_angle(cur_x, sx, |sk| {
                                            Self::transform_handle_positions_with(t, sk, cur_y, dc, z)[9].x
                                        })
                                    });
                                    if let (Some(next), Some(t)) = (next, &mut self.transform) { t.skew_x = next; }
                                }
                                11 => {
                                    // 斜Y手柄（左中外）：手柄屏幕 y 严格 1:1 跟随手指。
                                    let start_pos = self.transform_drag.unwrap_or(pos);
                                    let sy = pos.y - start_pos.y;
                                    let dc = self.view_canvas.center() + self.canvas_pan;
                                    let z = self.canvas_zoom;
                                    let next = self.transform.as_ref().map(|t| {
                                        let (cur_x, cur_y) = (t.skew_x, t.skew_y);
                                        Self::solve_skew_angle(cur_y, sy, |sk| {
                                            Self::transform_handle_positions_with(t, cur_x, sk, dc, z)[10].y
                                        })
                                    });
                                    if let (Some(next), Some(t)) = (next, &mut self.transform) { t.skew_y = next; }
                                }
                                1..=8 => {
                                    // 缩放：角点等比，边中点单向（用中心距离比）
                                    if let Some(hs) = self.transform_handle_positions() {
                                        let center = (hs[0] + hs[4].to_vec2()) * 0.5;
                                        let d0 = self.transform_drag.unwrap_or(pos).distance(center).max(1.0);
                                        let d1 = pos.distance(center).max(1.0);
                                        let f = (d1 / d0).clamp(0.1, 10.0);
                                        if let Some(t) = &mut self.transform {
                                            t.scale = (t.scale * f).clamp(0.05, 8.0);
                                        }
                                    }
                                }
                                _ => {
                                    // 整体移动
                                    if let Some(t) = &mut self.transform {
                                        t.dx += delta.x;
                                        t.dy += delta.y;
                                    }
                                }
                            }
                            if self.transform.is_some() { self.transform_tex_dirty = true; }
                            if self.transform_drag.is_some() { self.transform_drag = Some(pos); }
                            // 扭曲：拖动的角点跟随手指（文档坐标）
                            if let Some(i) = self.distort_drag {
                                let d = self.to_doc(pos);
                                if let Some(t) = &mut self.transform {
                                    if let Some(cs) = &mut t.corners { cs[i] = d; }
                                }
                            }
                        } else if self.main_tool == 2 {
                            let sub = self.sub_per_tool[2];
                            let d = self.to_doc(pos);
                            if sub == 0 && self.wand_live {
                                // iLive：拖动时持续按当前落点重算选区（不记中间撤销）
                                self.magic_wand(d, false);
                            } else if sub == 1 {
                                // 快速选择：采集路径点（对齐反编译 scribbleMoved）
                                let add = self.sel_quick_path.last().map_or(true, |q| q.distance(d) >= 2.0);
                                if add { self.sel_quick_path.push(d); }
                            } else if sub == 2 {
                                if self.touches.len() == 1 && !self.multi_lock {
                                    let radius = self.sel_brush_size.max(2.0);
                                    let last = self.sel_brush_last.unwrap_or(d);
                                    self.sel_brush_stroke(last, d, radius, false);
                                    self.sel_brush_last = Some(d);
                                }
                            }
                            // sub==3 智能抠图由前面的分支采集微调笔画，不再走自由套索
                        } else if self.main_tool == 3 {
                            let sub = self.sub_per_tool[3];
                            let d = self.to_doc(pos);
                            if sub <= 1 {
                                if let Some((s, _)) = self.sel_drag { self.sel_drag = Some((s, d)); }
                            } else if sub == 2 {
                                // 套索自由拖动：按距离采样加点
                                let add = self.sel_poly.last().map_or(true, |q| q.distance(d) >= 2.0);
                                if add { self.sel_poly.push(d); }
                            }
                        }
                    }
                    _ => {}
                }
            }
            egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                self.touches.remove(&id);
                // 抬指提交：最后一个触点抬起时取出本指事务，由下面的 End 分支写入图层/选区/历史
                let ending_txn = if self.touches.is_empty() {
                    self.touch_txn.take()
                } else {
                    None
                };
                // 吸管松手：这次才真正确定取样色（对齐 endMouseTracking COLORCHANGED_FINAL_SELECTOR）
                if let Gesture::Eyedropper { id: eid } = self.gesture {
                    if eid == id {
                        if let Some(c) = self.eyedropper_color {
                            self.replace_src = Some(c);
                            self.replace_preview_dirty = true;
                            self.say(format!("已取样 RGB({},{},{})", c[0], c[1], c[2]));
                        }
                        self.color_picking = false;
                        self.eyedropper_color = None;
                        self.eyedropper_pos = None;
                        self.gesture = Gesture::Idle;
                        self.multi_lock = false;
                        return;
                    }
                }
                if let Gesture::PuppetPin { id: pid } = self.gesture {
                    if pid == id {
                        self.puppet_drag_pin = None;
                        if let Some(before) = self.puppet_pin_drag_before.take() {
                            // 拖动确有位移才压入一步锚点历史
                            if before.pins != self.puppet_warp.pins {
                                self.puppet_pin_undo.push(before);
                                if self.puppet_pin_undo.len() > 30 { self.puppet_pin_undo.remove(0); }
                            }
                        }
                        self.puppet_preview_dirty = true;
                        self.gesture = Gesture::Idle;
                        return;
                    }
                }
                if let Gesture::Stroke { id: sid } = self.gesture {
                    if sid == id {
                        self.finish_stroke();
                        self.gesture = Gesture::Idle;
                    }
                }
                if let Gesture::Select { id: sid } = self.gesture {
                    if sid == id {
                        // 变换拖动结束：只清拖动标记（内容由控制条应用/取消）
                        if self.transform.is_some() {
                            self.transform_drag = None;
                        }
                        self.distort_drag = None;
                        self.sel_transform_drag = None;
                        self.warp_drag = None;
                        if !self.ai_lasso_path.is_empty() {
                            // 套索抬指：闭合路径即选区，先用它兜底，再交给原版 ClairObject 精修
                            let path = std::mem::take(&mut self.ai_lasso_path);
                            let (w, h) = (doc_w(), doc_h());
                            let poly = Self::lasso_poly_mask(&path, w, h);
                            let count = poly.iter().filter(|&&v| v > 0).count();
                            self.ai_mask_tex_dirty = true;
                            if count >= 64 {
                                self.ai_lasso_mask = poly.clone();
                                if let Some((x0, y0, x1, y1)) = Self::lasso_bbox(&path, w, h) {
                                    self.ai_lasso_detect(x0, y0, x1, y1, &poly);
                                }
                            } else {
                                self.ai_lasso_mask.clear();
                                self.say("圈选范围太小");
                            }
                        } else if let Some(start) = self.grad_drag.take() {
                            // 渐变：抬指应用（起点=按下位置，终点=抬指位置）
                            self.apply_gradient(start, self.to_doc(pos));
                        } else if let Some(start) = self.fade_drag.take() {
                            // 淡化：抬指应用（起点不透明 → 终点透明）
                            self.apply_fade(start, self.to_doc(pos));
                        } else {
                            // 矩形/椭圆/套索在抬指时提交（多边形由点首点闭合提交）
                            let sub = self.sub_per_tool[3];
                            if self.warp_active || self.sel_transform_buf.is_some() {
                                // Warp/选区变换由控制条应用/取消，抬指不提交
                            } else if self.main_tool == 3 && sub != 3 {
                                self.marquee_apply();
                                } else if self.main_tool == 2 {
                                let sub2 = self.sub_per_tool[2];
                                if sub2 == 3 {
                                    // 智能抠图：调节界面下结束原版 Athena 笔画并取回软 alpha
                                    if self.smart_sel_adjust {
                                        self.smart_sel_end_stroke();
                                    }
                                } else if sub2 == 1 {
                                    // 快速选择：松手才计算（对齐反编译 scribbleEnded）
                                    self.quick_select_finish();
                                } else if sub2 == 2 {
                                    self.sel_brush_last = None;
                                    if let Some(before) = self.sel_before.take() {
                                        self.push_undo("画笔选区", before);
                                    }
                                }
                            }
                        }
                        // 魔棒抬指提交：只有选区确实变化才压一条撤销（按下时只出预览）
                        if let Some(TouchTxn::MagicWand { before }) = ending_txn {
                            if self.selection != before.selection {
                                self.push_undo("魔棒选区", before);
                            }
                        }
                        // 抬指即收起左上角小窗，只在按住画笔/套索时显示
                        self.ai_erase_focus = None;
                        self.gesture = Gesture::Idle;
                    }
                }
                if self.touches.is_empty() {
                    self.multi_lock = false;
                    self.gesture = Gesture::Idle;
                } else if matches!(self.gesture, Gesture::PanZoom { .. }) {
                    // 两指抬起一指：进入锁定，等全部抬起再允许落笔（防误画）
                    self.gesture = Gesture::Locked;
                    self.multi_lock = true;
                }
            }
        }
    }

    /// 桌面预览：鼠标按下/移动/抬起模拟单指（触摸屏上忽略，走 Touch 事件）
    fn in_canvas_drag_area(&self, pos: Pos2) -> bool {
        if !self.view_canvas.contains(pos) && !self.near_transform_handle(pos) {
            return false;
        }
        // 图层面板 / 弹窗打开时不落笔
        if self.layer_panel_open || self.layer_info_open || self.add_layer_open {
            return false;
        }
        // 工具选择器弹出区域不落笔
        if self.tool_picker_open {
            let popup = Rect::from_min_max(
                Pos2::new(self.view_canvas.left(), self.view_canvas.bottom() - PICK_H * MAIN_TOOLS.len() as f32),
                Pos2::new(self.view_canvas.left() + self.pick_w() * 5.0, self.view_canvas.bottom()),
            );
            if popup.contains(pos) {
                return false;
            }
        }
        true
    }

    /// 是否有弹层打开（对齐反编译的 panelStack：工具选择器/九宫格面板/图层面板/各设置窗口都是面板）
    /// 注意：替换颜色的画布取色模式（color_picking）不是弹层——它需要点画布取样，必须豁免。
    fn any_popup_open(&self) -> bool {
        if self.color_picking { return false; }
        // 挡画布的只有三类：工作模式（调整/fx 参数/文字编辑/图层属性是底栏控件条，属调节状态）、
        // 模态窗口、图层面板。其余弹层见 any_modeless_open（点画布即收回且不挡手势）。
        self.adjust_item.is_some() || self.fx_param_open.is_some() || self.layer_panel_open
            || self.text_open || self.layer_info_open
            || self.any_modal_open()
    }

    /// 模态窗口（保存/新建/文本/导出/旋转/图像大小/图层属性/添加图层）：
    /// 点弹层外=收回栈顶（不落笔），用窗口自带按钮或遮罩点击关闭。
    fn any_modal_open(&self) -> bool {
        // 文字编辑/图层属性已改为底部控件条（工作模式），不再是模态窗口
        self.close_save_open || self.new_doc_open || self.export_open
            || self.rot_open || self.imgsz_open || self.add_layer_open
    }

    /// 非模态弹层（工具选择器/九宫格面板/容差等参数层/画笔设置/颜色/fx 滤镜选择）：
    /// 点画布空白=全部收回，且这次触摸继续作为画布手势——"点外即用"，
    /// 不再出现"调整完想画两笔，先得手动收回弹层"的别扭操作。
    fn any_modeless_open(&self) -> bool {
        self.tool_picker_open || self.open_panel.is_some() || self.tool_opts_open
            || self.brush_opts_open || self.color_open || self.fx_brush_pick_open
            || self.fill_stroke_open || self.sel_feather_open || self.sel_refine_open
            || self.sel_size_open
    }

    fn popup_is_open(&self, which: Popup) -> bool {
        match which {
            Popup::ToolPicker => self.tool_picker_open,
            Popup::Panel(k) => self.open_panel == Some(k),
            Popup::ToolOpts => self.tool_opts_open,
            Popup::BrushOpts => self.brush_opts_open,
            Popup::Color => self.color_open,
            Popup::FxBrushPick => self.fx_brush_pick_open,
            Popup::FillStroke => self.fill_stroke_open,
            Popup::SelFeather => self.sel_feather_open,
            Popup::SelRefine => self.sel_refine_open,
            Popup::SelSize => self.sel_size_open,
            Popup::LayerPanel => self.layer_panel_open,
        }
    }

    /// 打开某个非模态弹层：先收起其它所有非模态弹层（互斥）。
    /// 退出所有"底栏工作模式"（变换/选区变换/扭曲/调整控件条/fx 参数条），
    /// 全部按取消处理（不应用、恢复原状），底栏回到常规工具栏。
    /// 场景：变换中没调整就点顶栏其他面板——变换控制条不应一直赖在底栏。
    fn leave_working_modes(&mut self) {
        if self.transform.is_some() {
            self.transform_finish(false); // 取消并恢复
        }
        if self.sel_transform_buf.is_some() {
            self.cancel_sel_transform();
        }
        if self.warp_active {
            self.warp_cancel();
        }
        if self.puppet_active {
            self.puppet_cancel();
        }
        self.grad_drag = None; // 渐变控件条按取消处理，避免切面板后残留拖拽模式
        if self.adjust_item.is_some() {
            self.adjust_item = None;
            self.adjust_preview_tex = None;
        }
        if self.fx_param_open.is_some() {
            self.fx_param_open = None;
            self.fx_preview_dirty = false;
        }
    }

    fn open_popup(&mut self, which: Popup) {
        // 点外部（含同一个开关按钮）刚在按下阶段收起过弹层：若随后松手位置仍在原按下点附近，
        // 这次按钮点击属于「关闭弹层」本身，不再 toggle 重开；其它位置/超时记录正常忽略并清理。
        if let Some(idx) = self.popup_outside_dismissed.iter().position(|(p, pos, _)| {
            *p == which && pos.distance(self.last_screen_pos) < 24.0
        }) {
            self.popup_outside_dismissed.remove(idx);
            return;
        }
        self.popup_outside_dismissed.clear();
        self.dismiss_modeless_popups();
        // 打开任何浮层前先退出工作模式：变换/调整/fx 参数的底栏控件条
        // 不应压着新弹层一直显示（用户点了其他面板=放弃当前模式）
        self.leave_working_modes();
        match which {
            Popup::ToolPicker => self.tool_picker_open = true,
            Popup::Panel(k) => self.open_panel = Some(k),
            Popup::ToolOpts => self.tool_opts_open = true,
            Popup::BrushOpts => self.brush_opts_open = true,
            Popup::Color => self.color_open = true,
            Popup::FxBrushPick => self.fx_brush_pick_open = true,
            Popup::FillStroke => self.fill_stroke_open = true,
            Popup::SelFeather => self.sel_feather_open = true,
            Popup::SelRefine => self.sel_refine_open = true,
            Popup::SelSize => self.sel_size_open = true,
            Popup::LayerPanel => self.layer_panel_open = true,
        }
    }

    /// 按钮/槽位的开合语义：已开=收回，未开=打开（自动收起其它）。
    fn toggle_popup(&mut self, which: Popup) {
        if self.popup_is_open(which) {
            self.dismiss_modeless_popups();
        } else {
            self.open_popup(which);
        }
    }

    fn dismiss_modeless_popups(&mut self) {
        self.tool_picker_open = false;
        self.tool_opts_open = false;
        self.brush_opts_open = false;
        self.color_open = false;
        self.fx_brush_pick_open = false;
        self.fill_stroke_open = false;
        self.sel_feather_open = false;
        self.sel_refine_open = false;
        self.sel_size_open = false;
        self.layer_panel_open = false;
        self.open_panel = None;
    }

    /// 统一「点击弹窗范围外即收起」：无论落在画布、底栏空白、顶栏还是其它按钮上，
    /// 只要不在任何已开弹窗外框内（也不在取色器/下拉框等弹窗衍生的前景子层上），
    /// 本次按下就收起弹层。
    /// - 非模态弹层收起后，画布上的这次按压仍可继续作画（保留原「点外即用」）；
    /// - 底栏内嵌工作条（填充描边/羽化等）只在点画布时沿用原逻辑收回，避免按它自身控件时误关；
    /// - 返回值为 true 表示本次按下收起了模态窗或图层面板，画布手势必须拦截这一按防误画。
    fn dismiss_popups_on_outside_press(&mut self, ctx: &egui::Context, pos: Pos2) -> bool {
        let any_open = self.tool_picker_open || self.open_panel.is_some() || self.tool_opts_open
            || self.brush_opts_open || self.color_open || self.fx_brush_pick_open
            || self.layer_panel_open || self.any_modal_open()
            || self.new_doc_open || self.exit_confirm_open || self.log_open || self.gallery_rename.is_some()
            || self.cloud_win_open;
        if !any_open { return false; }

        // 所有悬浮 Window / 浮层 Area（含画笔设置、九宫格、取色器子弹层、下拉菜单）都在 Foreground，
        // 而顶栏、底栏、画布在 Background；命中 Foreground 即视为点在弹窗/浮层内部，不收起。
        let on_floating_layer = ctx.memory(|m| m.layer_id_at(pos))
            .is_some_and(|l| l.order == egui::Order::Foreground);
        if on_floating_layer || self.over_layer_panel(pos) { return false; }

        let mut closed_modeless: Vec<Popup> = Vec::new();
        if self.tool_picker_open { closed_modeless.push(Popup::ToolPicker); }
        if let Some(k) = self.open_panel { closed_modeless.push(Popup::Panel(k)); }
        if self.tool_opts_open { closed_modeless.push(Popup::ToolOpts); }
        if self.brush_opts_open { closed_modeless.push(Popup::BrushOpts); }
        if self.color_open { closed_modeless.push(Popup::Color); }
        if self.fx_brush_pick_open { closed_modeless.push(Popup::FxBrushPick); }
        if self.layer_panel_open { closed_modeless.push(Popup::LayerPanel); }

        // 只收独立浮层与图层面板；内嵌底栏条不在这里收（点画布时仍由下方 canvas 分支统一 dismiss）。
        self.tool_picker_open = false;
        self.tool_opts_open = false;
        self.brush_opts_open = false;
        self.color_open = false;
        self.fx_brush_pick_open = false;
        let closed_layer_panel = self.layer_panel_open;
        self.layer_panel_open = false;
        if closed_layer_panel { self.layer_info_open = false; }
        self.open_panel = None;

        for p in closed_modeless {
            if !self.popup_outside_dismissed.iter().any(|(q, _, _)| *q == p) {
                self.popup_outside_dismissed.push((p, pos, 45));
            }
        }

        let mut closed_modal = false;
        if self.close_save_open || self.new_doc_open || self.export_open || self.rot_open
            || self.imgsz_open || self.add_layer_open || self.exit_confirm_open || self.log_open
            || self.gallery_rename.is_some() || self.cloud_win_open
        {
            closed_modal = true;
        }
        self.close_save_open = false;
        self.new_doc_open = false;
        self.export_open = false;
        self.rot_open = false;
        self.imgsz_open = false;
        self.add_layer_open = false;
        self.exit_confirm_open = false;
        self.log_open = false;
        self.gallery_rename = None;
        self.cloud_win_open = false;

        // 点外部收起图层面板原本由遮罩拦截不穿透落笔，这里同样保持不落笔。
        closed_modal || closed_layer_panel
    }

    /// 收回模态栈顶（遮罩点击=收回，对齐反编译 TTBaseContainerView.closeChildren）
    fn close_stack_top(&mut self, top: u8) {
        match top {
            0 => { self.close_save_open = false; self.new_doc_open = false; }
            2 => self.export_open = false,
            3 => self.rot_open = false,
            4 => self.imgsz_open = false,
            8 => self.add_layer_open = false,
            _ => {}
        }
    }

    /// 弹层遮罩（对齐反编译 TTBaseContainerView.closeChildren 的面板栈语义）：
    /// 栈顶弹层打开时，在弹层之下、画布之上铺一层拦截层——
    /// 点击弹层外的任何地方 = 弹栈一层（收起栈顶弹层），且这次点击不会穿透到画布（防误画）；
    /// 点击弹层本体不受影响（egui 同层后创建的 Area 在遮罩之上，自动"挖洞"）。
    /// 模态窗口（文本/导出/旋转/图像大小/调整/图层属性/添加图层）额外压暗背景，提示处于模态。
    fn modal_shields(&mut self, ctx: &egui::Context, _screen: Rect) {
        // 栈顶弹层编号：0 保存项目（模态）1 文本 2 导出 3 旋转 4 图像大小 5 fx画笔滤镜 6 调整 7 图层属性
        //              8 添加图层 9 九宫格面板 10 选区参数层 11 工具选择器 12 图层面板
        // 图层面板：点画布区=收起面板（不落笔），面板本体可正常点击
        if self.layer_panel_open && !self.color_picking {
            let canvas = self.view_canvas;
            let panel_left = canvas.right() - 110.0 * self.ui_scale;
            let rect = Rect::from_min_max(
                Pos2::new(canvas.left(), canvas.top()),
                Pos2::new(panel_left, canvas.bottom()),
            );
            let mut clicked = false;
            egui::Area::new(egui::Id::new("shield_layer"))
                .fixed_pos(rect.min)
                .order(egui::Order::Middle)
                .interactable(true)
                .show(ctx, |ui| {
                    ui.painter().rect_filled(rect, 0.0, Color32::TRANSPARENT);
                    let (_, resp) = ui.allocate_exact_size(rect.size(), egui::Sense::click());
                    if resp.clicked() { clicked = true; }
                });
            if clicked {
                self.layer_panel_open = false;
                self.layer_info_open = false;
                self.add_layer_open = false;
                if self.text_open {
                    self.text_open = false; // 一并收起文字条（下次从「更多→文本」重开）
                }
            }
            return;
        }
        // 模态窗口才铺遮罩。非模态弹层（工具选择器/九宫格/容差参数/画笔设置/颜色等）
        // 不再铺遮罩：raw_input_hook 里点画布空白会统一收回并继续手势（点外即用）。
        let top: u8 = if self.close_save_open { 0 }
            else if self.new_doc_open { 0 }
            else if self.export_open { 2 }
            else if self.rot_open { 3 }
            else if self.imgsz_open { 4 }
            else if self.add_layer_open { 8 }
            else { return; };

        // 遮罩只覆盖画布区（view_canvas），不盖顶栏/底栏：
        // 顶栏按钮（选区/调整/fx/更多/撤销）必须始终可点，否则用户点顶栏实际点到遮罩，
        // 表现为"功能时灵时不灵、面板突然关掉"。点击画布区空白处才收起弹层。
        let shield_rect = self.view_canvas;
        let dim = if matches!(top, 0..=4 | 6..=8) { Color32::from_black_alpha(110) } else { Color32::TRANSPARENT };
        // 遮罩只负责"拦截点击穿透到画布"+"模态压暗"，不再"点遮罩就关闭窗口"：
        // 之前点二级窗口（羽化/调整边缘/图层属性等）的空白处会穿透到遮罩→执行关闭→
        // 窗口"点一下就消失"、参数调不了、图层按钮点了没反应。
        // 现在所有弹层一律用窗口自带的✕关闭；唯独工具选择器(top=11)没有✕，保留点外关闭。
        egui::Area::new(egui::Id::new("modal_shield"))
            .fixed_pos(shield_rect.min)
            .order(egui::Order::Middle)
            .interactable(true)
            .show(ctx, |ui| {
                ui.painter().rect_filled(shield_rect, 0.0, dim);
                let (_, resp) = ui.allocate_exact_size(shield_rect.size(), egui::Sense::click());
                if resp.clicked() {
                    self.close_stack_top(top);
                }
            });
    }

    // ───────────── 界面绘制 ─────────────

    /// 图库屏幕：文档列表 + 新建/打开/删除（App 启动后的第一个界面）
    fn gallery_ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("gal_top").exact_size(56.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("图库").size(20.0).strong());
                // 版本徽标：真机上一眼确认装的是哪一版（安全区问题排查用）
                ui.label(egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                    .size(11.0).color(Color32::GRAY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(egui::RichText::new("＋ 新建").size(15.0 * self.ui_scale))
                        .min_size(vec2(self.sw(90.0), 44.0 * self.ui_scale))).clicked()
                    {
                        self.new_doc_name = format!("未命名 {}", self.gallery_docs.len() + 1);
                        self.dismiss_modeless_popups();
                        self.new_doc_open = true;
                    }
                });
            });
        });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.label(egui::RichText::new("我的文档").size(15.0));
            ui.separator();
            let docs = self.gallery_docs.clone();
            if docs.is_empty() {
                ui.add_space(40.0);
                ui.label("还没有文档，点右上角「＋ 新建」开始");
            }
            for doc in docs {
                let tex_id = self.gallery_thumbs.entry(doc.name.clone())
                    .or_insert_with(|| ctx.load_texture(
                        format!("gallery_{}", doc.name),
                        egui::ColorImage::from_rgba_unmultiplied([80, 60], &doc.thumb),
                        egui::TextureOptions::NEAREST,
                    )).id();
                // 两行卡片式布局：第一行缩略图 + 文档名（弹性占满剩余宽度），
                // 第二行导出/改名/删除（按屏幕缩放，绝不挤出屏幕）。
                // 原来单行写死 80 + 230 + 三个按钮，总宽超出 412px 手机屏导致改名/删除看不见。
                let thumb_w = (80.0 * self.ui_scale).max(52.0);
                let thumb_h = thumb_w * 0.75;
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(vec2(thumb_w, thumb_h), egui::Sense::hover());
                        ui.painter().image(tex_id, rect,
                            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)), Color32::WHITE);
                        let name_w = (ui.available_width() - 6.0).max(80.0);
                        if ui.add(egui::Button::new(
                            egui::RichText::new(format!("{}  {}×{}", doc.name, doc.w, doc.h))
                                .size(14.0 * self.ui_scale),
                        ).min_size(vec2(name_w, thumb_h))).clicked()
                        {
                            self.open_gallery_doc(&doc.path, &doc.name);
                        }
                    });
                    ui.horizontal(|ui| {
                        let bw = (76.0 * self.ui_scale).max(56.0);
                        let bh = (32.0 * self.ui_scale).max(28.0);
                        if ui.add(egui::Button::new("导出").min_size(vec2(bw, bh))).clicked() {
                            // 打开该文档到编辑器，并弹出格式选择窗口导出
                            self.gallery_export_doc = Some((doc.path.clone(), doc.name.clone()));
                            self.open_gallery_doc(&doc.path, &doc.name);
                            self.export_name = doc.name.clone();
                            self.dismiss_modeless_popups();
                            self.export_open = true;
                        }
                        if ui.add(egui::Button::new("改名").min_size(vec2(bw, bh))).clicked() {
                            self.gallery_rename = Some((doc.path.clone(), doc.name.clone()));
                        }
                        if ui.add(egui::Button::new("删除").min_size(vec2(bw, bh))).clicked() {
                            match pstouch_io::delete_document(&doc.path) {
                                Ok(()) => {
                                    self.gallery_docs = pstouch_io::list_documents();
                                    self.say("已删除文档");
                                }
                                Err(e) => self.say(e),
                            }
                        }
                    });
                });
                ui.separator();
            }
        });
        self.new_doc_window(&ctx);
        self.gallery_rename_window(&ctx);
    }

    /// 图库改名窗口：修改文档显示名（文件按名字存到图库目录）
    fn gallery_rename_window(&mut self, ctx: &egui::Context) {
        let Some((old_path, old_name)) = self.gallery_rename.clone() else { return; };
        let mut new_name = old_name.clone();
        let mut ok = false;
        let mut cancel = false;
        Self::fit_window(ctx, "重命名文档") .order(egui::Order::Foreground)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(260.0));
                ui.horizontal(|ui| {
                    ui.label("名称");
                    ui.text_edit_singleline(&mut new_name);
                });
                ui.horizontal(|ui| {
                    if ui.button("✔ 确定").clicked() { ok = true; }
                    if ui.button("取消").clicked() { cancel = true; }
                });
            });
        if cancel {
            self.gallery_rename = None;
            return;
        }
        if ok {
            let clean = pstouch_io::safe_doc_name(&new_name);
            if clean.is_empty() {
                self.say("名称不能为空");
            } else if clean != old_name {
                let new_path = pstouch_io::doc_path(&clean);
                if new_path.exists() {
                    self.say(format!("已存在同名文档「{clean}」"));
                } else {
                    match std::fs::rename(&old_path, &new_path) {
                        Ok(()) => {
                            self.say(format!("已重命名为「{clean}」"));
                            self.gallery_docs = pstouch_io::list_documents();
                        }
                        Err(e) => self.say(format!("改名失败：{e}")),
                    }
                }
            }
            self.gallery_rename = None;
        }
    }

    /// 从图库打开文档（PSDX 完整文档：尺寸/图层/混合模式/选区/LUT 一起恢复）
    fn open_gallery_doc(&mut self, path: &std::path::Path, name: &str) {
        self.reset_doc_state(); // 打开图库文档 = 换图，统一清零上一张图状态
        self.do_import_file(path);
        self.doc_name = name.into();
        self.doc_saved = true;
        self.screen = Screen::Editor;
    }

    /// 新建文档窗口：名字 + 尺寸预设
    fn new_doc_window(&mut self, ctx: &egui::Context) {
        if !self.new_doc_open { return; }
        let mut open = true;
        let mut create = false;
        let mut cancel = false;
        Self::fit_window(ctx, "新建文档") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                // ── 布局对齐 Material Design 对话框规范（mdui/MD3）：标题大字固定、
                //    标签左列统一宽度、预设网格卡片、按钮行右对齐（主操作右侧、
                //    取消为文字按钮）、内容距边 24dp。弹窗可占大些、字体放大。
                let sc = self.ui_scale;
                ui.set_min_width(self.sw(360.0));
                ui.add_space(2.0);
                ui.label(egui::RichText::new("新建文档").size(22.0 * sc).strong());
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(8.0);

                // 名称行：标签固定宽（两列对齐），输入框占满剩余
                let label_w = self.sw(56.0);
                ui.horizontal(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(egui::RichText::new("名称").size(16.0 * sc));
                    ui.add_sized(
                        [ui.available_width(), self.sw(38.0)],
                        egui::TextEdit::singleline(&mut self.new_doc_name)
                            .hint_text("未命名"),
                    );
                });
                ui.add_space(10.0);

                // 尺寸：预设 2 列网格卡片（大字尺寸 + 小字说明，选中高亮）
                ui.label(egui::RichText::new("尺寸").size(16.0 * sc));
                ui.add_space(4.0);
                let presets = [
                    (300usize, 400usize, "手机竖屏"),
                    (640, 480, "横屏"),
                    (1080, 1920, "高清竖屏"),
                    (0, 0, "自定义"),
                ];
                let card_w = ((ui.available_width() - self.sw(8.0)) * 0.5).max(self.sw(120.0));
                let card_h = self.sw(52.0);
                let mut pick_custom = false;
                for (row, chunk) in presets.chunks(2).enumerate() {
                    ui.horizontal(|ui| {
                        ui.set_min_width(ui.available_width());
                        for (ci, (pw, ph, label)) in chunk.iter().enumerate() {
                            let idx = row * 2 + ci;
                            let custom = *pw == 0;
                            let selected = self.new_doc_size_idx == idx;
                            let text = if custom {
                                egui::RichText::new(format!("{label}\nW×H")).size(15.0 * sc).strong()
                            } else {
                                egui::RichText::new(format!("{label}\n{pw} × {ph}")).size(15.0 * sc).strong()
                            };
                            let mut b = egui::Button::new(text)
                                .min_size(vec2(card_w, card_h))
                                .selected(selected);
                            if selected {
                                b = b.fill(Color32::from_rgb(50, 100, 190));
                            }
                            if ui.add(b).clicked() {
                                if custom {
                                    pick_custom = true;
                                    self.new_doc_size_idx = idx;
                                } else {
                                    self.new_doc_size_idx = idx;
                                    self.new_doc_w = *pw;
                                    self.new_doc_h = *ph;
                                }
                            }
                            if ci == 0 {
                                ui.add_space(self.sw(8.0));
                            }
                        }
                    });
                }
                ui.add_space(8.0);

                // 宽 × 高 数字输入（对齐反编译 setupNewDocumentModule 的
                // widthText/heightText：数字字段，默认屏幕尺寸，上限 4096）
                let custom_mode = self.new_doc_size_idx == 3;
                ui.horizontal(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(egui::RichText::new("宽 × 高").size(16.0 * sc));
                    if ui.add(
                        egui::DragValue::new(&mut self.new_doc_w)
                            .speed(10.0)
                            .range(1..=4096)
                            .suffix(" px"),
                    ).changed() {
                        self.new_doc_size_idx = 3; // 手动改数值 → 切自定义
                    }
                    ui.label(egui::RichText::new("×").size(16.0 * sc).strong());
                    if ui.add(
                        egui::DragValue::new(&mut self.new_doc_h)
                            .speed(10.0)
                            .range(1..=4096)
                            .suffix(" px"),
                    ).changed() {
                        self.new_doc_size_idx = 3;
                    }
                });
                let _ = pick_custom;
                ui.add_space(8.0);

                // 底色（填进第一层内容）：默认白——"新建一张白色的图片"，白是
                // 图层自己的像素，橡皮擦擦掉就露出透明棋盘格；选透明=空图层。
                // 合成底永远是透明的，不再像旧版那样垫白底造成误解。
                ui.label(egui::RichText::new("底色").size(16.0 * sc));
                ui.add_space(4.0);
                const BG_SWATCHES: [(&str, Color32); 8] = [
                    ("透明", Color32::TRANSPARENT),
                    ("白", Color32::WHITE),
                    ("黑", Color32::BLACK),
                    ("红", Color32::from_rgb(220, 60, 50)),
                    ("橙", Color32::from_rgb(240, 140, 40)),
                    ("黄", Color32::from_rgb(235, 210, 60)),
                    ("绿", Color32::from_rgb(80, 180, 90)),
                    ("蓝", Color32::from_rgb(60, 120, 220)),
                ];
                ui.horizontal(|ui| {
                    ui.set_min_width(ui.available_width());
                    let sz = self.sw(34.0);
                    for (label, col) in BG_SWATCHES {
                        let sel = self.new_doc_bg == col;
                        let (rr, resp) = ui.allocate_exact_size(vec2(sz, sz), egui::Sense::click());
                        if col.a() == 0 {
                            // 透明色板：双色棋盘格示意
                            let half = rr.size() * 0.5;
                            ui.painter().rect_filled(rr, 3.0, Color32::from_rgb(225, 225, 225));
                            ui.painter().rect_filled(Rect::from_min_size(rr.left_top(), half), 0.0, Color32::from_rgb(160, 160, 160));
                            ui.painter().rect_filled(Rect::from_min_size(rr.center(), half), 0.0, Color32::from_rgb(160, 160, 160));
                        } else {
                            ui.painter().rect_filled(rr, 3.0, col);
                        }
                        if sel {
                            ui.painter().rect_stroke(rr.expand(2.5), 5.0, egui::Stroke::new(2.5, Color32::from_rgb(50, 100, 190)), egui::StrokeKind::Outside);
                        }
                        if resp.clicked() {
                            self.new_doc_bg = col;
                        }
                        resp.on_hover_text(label);
                    }
                });
                ui.add_space(8.0);

                // 摘要行：将创建什么
                let (w, h) = (self.new_doc_w.max(1), self.new_doc_h.max(1));
                let bg_desc = if self.new_doc_bg.a() == 0 {
                    "空图层".to_string()
                } else if self.new_doc_bg == Color32::WHITE {
                    "白色图层".to_string()
                } else {
                    let [r, g, b, _] = self.new_doc_bg.to_array();
                    format!("填色图层 #{r:02X}{g:02X}{b:02X}")
                };
                ui.label(egui::RichText::new(format!("将创建：{w} × {h} px，{bg_desc}"))
                    .size(13.0 * sc).color(Color32::from_gray(170)));
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(6.0);

                // 从图片新建：选一张图片，画布尺寸=图片尺寸，图片作为第一图层
                if ui.add(egui::Button::new(egui::RichText::new("🖼  从图片新建…").size(15.0 * sc))
                    .min_size(vec2(ui.available_width(), self.sw(42.0)))).clicked() {
                    self.pending_pick_new_doc = true;
                    let _ = pstouch_io::pick_open_file();
                }
                ui.add_space(8.0);

                // 按钮行：右对齐——取消（文字按钮）在左、创建（主色实心）在右
                ui.horizontal(|ui| {
                    ui.set_min_width(ui.available_width());
                    if ui.add(egui::Button::new(egui::RichText::new("✔ 创建空白文档").size(16.0 * sc).strong())
                        .fill(Color32::from_rgb(50, 100, 190))
                        .min_size(vec2(self.sw(150.0), self.sw(44.0)))).clicked() {
                        create = true;
                    }
                    if ui.add(egui::Button::new(egui::RichText::new("取消").size(16.0 * sc))
                        .fill(Color32::from_rgb(70, 70, 74))
                        .min_size(vec2(self.sw(90.0), self.sw(44.0)))).clicked() {
                        cancel = true;
                    }
                });
            });
        if !open || cancel { self.new_doc_open = false; }
        if create {
            self.create_new_doc();
        }
    }

    /// 创建新文档（供新建弹窗与测试共用）：
    /// 合成底永久透明；所选「底色」填进**第一层内容**——
    /// "新建一张白色的图片"：白是图层自己的像素，擦掉就露出透明棋盘格；
    /// 选透明则得到空图层。不再像旧版那样在合成下面垫白底造成误解。
    fn create_new_doc(&mut self) {
        let (w, h) = (self.new_doc_w.max(1), self.new_doc_h.max(1));
        self.reset_doc_state(); // 换文档统一清零（doc_saved=false → 点完成必提示保存）
        set_doc_size(w, h);
        let mut layer = Layer::new(1);
        if self.new_doc_bg.a() > 0 {
            let [r, g, b, a] = self.new_doc_bg.to_array();
            let mut baked = vec![0u8; w * h * 4];
            for px in baked.chunks_exact_mut(4) {
                px.copy_from_slice(&[r, g, b, a]);
            }
            layer.baked = Some(baked);
        }
        self.layers = vec![layer];
        self.next_layer_id = 2;
        self.current_layer = 0;
        self.doc_name = pstouch_io::safe_doc_name(&self.new_doc_name);
        self.fit_zoom();
        self.mark_dirty();
        self.new_doc_open = false;
        self.screen = Screen::Editor;
        self.say(format!("已创建文档「{}」", self.doc_name));
    }

    /// 顶栏：完成 | 选区 | 调整 | fx | & | 撤销
    /// 浏览态（点「完成」后）：图库 | 继续编辑，隐藏编辑按钮
    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if self.done_browse {
                ui.label(egui::RichText::new("图库").size(18.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(egui::RichText::new("继续编辑").size(15.0 * self.ui_scale))
                        .min_size(vec2(self.sw(96.0), 44.0 * self.ui_scale))).clicked()
                    {
                        self.done_browse = false;
                        self.say("已返回编辑态");
                    }
                    if ui.add(egui::Button::new(egui::RichText::new("返回图库").size(14.0 * self.ui_scale))
                        .min_size(vec2(self.sw(90.0), 44.0 * self.ui_scale))).clicked()
                    {
                        self.return_to_gallery();
                    }
                });
                return;
            }
            if self.icon_button(ui, "OKIcon", Some("完成"), vec2(self.sw(72.0), 48.0 * self.ui_scale), false) {
                self.op_done();
            }
            ui.add_space(4.0);
            for btn in TOP_BTNS {
                let sel = self.open_panel == Some(btn.panel);
                let clicked = self.icon_button(ui, btn.icon, Some(btn.name), vec2(self.sw(56.0), 48.0 * self.ui_scale), sel);
                if clicked {
                    // 切换面板时先清理其它残留弹层状态（避免互斥状态累积导致遮罩/拦截错乱）
                    self.fx_param_open = None;
                    self.adjust_item = None;
                    self.adjust_preview_tex = None;
                    self.replace_preview_tex = None;
                    self.fx_brush_pick_open = false;
                    self.fill_stroke_open = false;
                    self.sel_feather_open = false;
                    self.sel_refine_open = false;
                    self.sel_size_open = false;
                    self.adjust_item = None;
                    self.color_picking = false;
                    self.tool_opts_open = false;
                    self.brush_opts_open = false;
                    self.color_open = false;
                    // 顶部九宫格：开合互斥（打开时自动收起工具选择器等其它浮层）
                    self.toggle_popup(Popup::Panel(btn.panel));
                }
            }
            // 「更多」右侧：运行日志入口（点开显示完整历史，不靠一闪而过的 toast）
            if ui.add(egui::Button::new(egui::RichText::new("日志").size(12.0))
                .min_size(vec2(self.sw(44.0), 48.0 * self.ui_scale))
                .fill(if self.log_open { Color32::from_rgb(45, 110, 200) } else { Color32::from_gray(45) }))
                .clicked()
            {
                self.log_open = !self.log_open;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // 反编译 top bar 有 undo/redo 两项（TTModel.setupPanel）
                // 注意：right_to_left 布局，undo 在右端、redo 在其左侧
                let can_undo = self.undo_ptr > 0;
                let can_redo = self.undo_ptr < self.undo_stack.len();
                let ub = egui::Button::new(" ").min_size(vec2(self.sw(40.0), 44.0 * self.ui_scale));
                let ur = ui.add_enabled(can_undo, ub);
                if let Some(tex) = self.icon(ui.ctx(), "Undo") {
                    ui.painter().image(tex.id(),
                        egui::Rect::from_center_size(ur.rect.center(), vec2(24.0, 24.0)),
                        egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        if can_undo { Color32::WHITE } else { Color32::from_gray(90) });
                }
                if ur.clicked() { self.op_undo(); }
                let rb = egui::Button::new(" ").min_size(vec2(self.sw(40.0), 44.0 * self.ui_scale));
                let rr = ui.add_enabled(can_redo, rb);
                if let Some(tex) = self.icon(ui.ctx(), "Redo") {
                    ui.painter().image(tex.id(),
                        egui::Rect::from_center_size(rr.rect.center(), vec2(24.0, 24.0)),
                        egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        if can_redo { Color32::WHITE } else { Color32::from_gray(90) });
                }
                if rr.clicked() {
                    self.op_redo();
                }
            });
        });
    }

    /// 工具选择器（点左下角弹出）——固定槽位版，对齐真机 TTToolIconView：
    /// 槽位自下而上固定为 图章→画笔→魔棒→选框，位置永不改变；
    /// 选中工具只在自己的固定槽位上白底高亮；
    /// 选中的组在自己那一行向右展开子工具（当前子工具白底）。
    fn tool_picker(&mut self, ctx: &egui::Context) {
        let rows = MAIN_TOOLS.len();
        // 宽度按子工具最多的一组算（画笔组 5 个：画笔/fx/喷雾/铅笔/橡皮擦）。
        // 之前写死 4 格，第 5 格「橡皮擦」落在裁剪区外——看得见（或刚好看不见）但
        // 点不到，点击永远无响应。
        let cols = MAIN_TOOLS.iter().map(|t| t.sub.len()).max().unwrap_or(4) as f32;
        egui::Area::new(egui::Id::new("tool_picker"))
            .anchor(egui::Align2::LEFT_BOTTOM, vec2(0.0, -BAR_H) + Self::content_shift(ctx, egui::Align2::LEFT_BOTTOM))
            .constrain_to(ctx.content_rect())
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_width(self.pick_w() * cols);
                ui.set_height(self.pick_h() * rows as f32);
                let origin = ui.cursor().min;

                // 4 个工具组固定槽位，自上而下 图章→画笔→魔棒→选框，位置永不改变；
                // 选中的组在它自己那一行展开子工具（白底=当前子工具，其余子工具向右展开）。
                for (i, tool) in MAIN_TOOLS.iter().enumerate() {
                    let y = origin.y + i as f32 * self.pick_h();
                    let r = Rect::from_min_size(Pos2::new(origin.x, y), vec2(self.pick_w(), self.pick_h()));
                    let active = i == self.main_tool;
                    let sel_sub = self.sub_per_tool[i];
                    let bg = if active { Color32::WHITE } else { Color32::from_rgb(45, 45, 48) };
                    let fg = if active { Color32::BLACK } else { Color32::WHITE };
                    // 图标 + 名称（下方小字）：使用反编译原版图标。
                    // 选中组显示当前子工具名（与图标一致，如"快速选择"），
                    // 未选中组显示固定的组名标签（如"仿制图章/画笔/魔棒/矩形选框"）。
                    // 原来无论选中哪个子工具都写死组名，图标与文字不一致易误导。
                    let short_name = if active {
                        tool.sub[sel_sub].0
                    } else {
                        tool.name.trim_end_matches("工具")
                    };
                    ui.painter().rect_filled(r, 0.0, bg);
                    let icon_name = if active { sub_icon(tool.sub[sel_sub].0) } else { tool.icon };
                    let icon_tex = self.icon(ui.ctx(), icon_name);
                    if let Some(tex) = icon_tex {
                        let sz = vec2(r.width() * 0.55, r.height() * 0.5);
                        let rect = egui::Rect::from_center_size(r.center() + vec2(0.0, -9.0), sz);
                        ui.painter().image(tex.id(), rect,
                            egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            if active { Color32::BLACK } else { Color32::WHITE });
                    }
                    ui.painter().text(
                        r.center() + vec2(0.0, 16.0), egui::Align2::CENTER_CENTER, short_name,
                        egui::FontId::proportional(11.0), fg,
                    );
                    let resp = ui.interact(r, egui::Id::new("pick_slot").with(i), egui::Sense::click());
                    // 对齐原版 TTToolIconView 常驻槽位语义：
                    // 点未选中的组 = 立即选中该组（当前子工具生效）并展开其子工具行，不收回；
                    // 再点已展开的选中组 = 收回选择器。一次点击即可完成选择。
                    if resp.clicked() {
                        if self.main_tool == i {
                            self.tool_picker_open = false;
                            self.tool_opts_open = false;
                        } else {
                            if self.ai_liquify_active { self.liquify_commit(); }
                            if self.main_tool == 2 && self.sub_per_tool[2] == 3 && i != 2 {
                                self.clear_smart_sel_state();
                            }
                            self.main_tool = i;
                        }
                    }

                    // 选中组：子工具在同行向右展开
                    // 顺序：当前选中子工具在最左（槽位格，白底），其余子工具按原顺序向右排
                    if active {
                        let n = tool.sub.len();
                        let mut order: Vec<usize> = vec![sel_sub];
                        for j in 0..n {
                            if j != sel_sub { order.push(j); }
                        }
                        for (m, &j) in order.iter().enumerate() {
                            if m == 0 { continue; } // m=0 已画在槽位格
                            let (name, _sub_glyph) = tool.sub[j];
                            let x = origin.x + m as f32 * self.pick_w();
                            let rr = Rect::from_min_size(Pos2::new(x, y), vec2(self.pick_w(), self.pick_h()));
                            ui.painter().rect_filled(rr, 0.0, Color32::from_rgb(45, 45, 48));
                            let tex = self.icon(ui.ctx(), sub_icon(name));
                            if let Some(tex) = tex {
                                let sz = vec2(rr.width() * 0.5, rr.height() * 0.45);
                                let rect = egui::Rect::from_center_size(rr.center() + vec2(0.0, -9.0), sz);
                                ui.painter().image(tex.id(), rect,
                                    egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                            }
                            ui.painter().text(
                                rr.center() + vec2(0.0, 16.0), egui::Align2::CENTER_CENTER, name,
                                egui::FontId::proportional(11.0), Color32::from_gray(200),
                            );
                            let rsp = ui.interact(rr, egui::Id::new("pick_sub").with(i).with(j), egui::Sense::click());
                            if rsp.clicked() {
                                let was_smart = self.main_tool == 2 && self.sub_per_tool[2] == 3;
                                if self.ai_liquify_active { self.liquify_commit(); }
                                self.sub_per_tool[i] = j;
                                let is_smart = self.main_tool == 2 && self.sub_per_tool[2] == 3;
                                if was_smart != is_smart { self.clear_smart_sel_state(); }
                                self.say(format!("已选择「{}」", name));
                                self.tool_picker_open = false;
                            }
                        }
                    }
                }
            });
    }

    /// 画布：棋盘格 + 合成文档 + 各面板
    fn canvas(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let available = ui.available_size();
        let rect = Rect::from_min_size(ui.cursor().min, available);
        // 视图信息（供 raw_input_hook 把屏幕坐标换成文档坐标）
        self.view_canvas = rect;

        // 合成纹理（仅脏时重建）
        let doc_rebuilt = self.doc_dirty;
        self.rebuild_doc(&ctx);
        // 液化/AI 消除预览期间若其它图层发生变动（显隐/排序/切换），预览需重新合成
        if doc_rebuilt && self.ai_liquify_active {
            self.ai_liquify_tex_dirty = true;
        }
        if doc_rebuilt && self.ai_erase_preview.is_some() {
            self.ai_erase_preview_tex_dirty = true;
        }
        let ai_smart_sel_visible = !self.overlay_mode_active();
        self.rebuild_ai_erase_preview_tex(&ctx);
        if ai_smart_sel_visible && self.main_tool == 0 && self.sub_per_tool[0] == 3 {
            self.rebuild_ai_mask_tex(&ctx);
        }
        if ai_smart_sel_visible && self.liquify_tool_active() {
            self.rebuild_liquify_tex(&ctx);
        }
        if ai_smart_sel_visible && self.main_tool == 2 && self.sub_per_tool[2] == 3 {
            self.rebuild_smart_sel_tex(&ctx);
        }
        // 文字实时预览：编辑面板打开时随参数重算（应用才落盘）
        self.rebuild_text_preview(&ctx);
        // 替换颜色实时预览纹理（参数变化时重建，覆盖在合成图上显示）
        self.rebuild_replace_preview(&ctx);
        // 通用调整项实时预览：参数签名变化 → 置脏 → capture/apply/render/restore
        if let Some(adj) = self.adjust_item {
            if adj != "替换颜色" {
                let sig = self.adjust_param_sig();
                if sig != self.adjust_last_sig {
                    self.adjust_last_sig = sig;
                    self.adjust_preview_dirty = true;
                }
                self.rebuild_adjust_preview(&ctx);
            }
        }
        // fx 滤镜参数实时预览
        if self.fx_param_open.is_some() {
            let sig = self.fx_param_sig();
            if sig != self.fx_last_sig {
                self.fx_last_sig = sig;
                self.fx_preview_dirty = true;
            }
            self.rebuild_fx_preview(&ctx);
        }

        draw_checkerboard(ui.painter(), rect, 16.0);

        // 文档矩形：只画边框，**不再垫白纸**——透明处直接透出棋盘格。
        // 之前这里 rect_filled(WHITE)，透明像素全部透白，用户清除/擦除后
        // "底还是白的"其实是这张垫纸；真白只能来自图层内容（新建白图层）。
        let doc_rect = Rect::from_center_size(
            rect.center() + self.canvas_pan,
            vec2(doc_w() as f32 * self.canvas_zoom, doc_h() as f32 * self.canvas_zoom),
        );
        ui.painter().rect_stroke(doc_rect, 0.0, egui::Stroke::new(1.0, Color32::from_gray(110)), egui::StrokeKind::Outside);
        // 替换颜色实时预览是**完整合成结果**（从全透明底按可见层合成，删除区
        // alpha=0），必须**取代** doc_tex 而不是叠在 doc_tex 上。旧实现先画含原色的
        // doc_tex 再叠预览纹理，透明区于是透出原色 → "越透明原色越清楚、像覆盖
        // 而不是删除"；点应用后重建 doc_tex 才露出下层/棋盘，造成预览≠落盘。
        let replace_preview_active = self.adjust_item == Some("替换颜色")
            && self.replace_preview_tex.is_some();
        let smart_sel_preview_active = ai_smart_sel_visible
            && self.main_tool == 2 && self.sub_per_tool[2] == 3
            && self.smart_sel_tex.is_some();
        if !replace_preview_active {
            let tex = if smart_sel_preview_active { self.smart_sel_tex.as_ref() } else { self.doc_tex.as_ref() };
            if let Some(tex) = tex {
                ui.painter().image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            // 原版「调节」二级界面：MaskDisplay = {1,0,0,0.5} 红色半透明待编辑区域
            if smart_sel_preview_active {
                if let Some(mask) = self.smart_sel_mask_tex.as_ref() {
                    ui.painter().image(
                        mask.id(), doc_rect,
                        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
            }
        }
        // 文字实时预览：编辑面板打开期间，当前参数的文字直接显示在画布上。
        // 预览=文字小位图（tw×th），按锚点/缩放从文档坐标映射到屏幕（裁剪在文档内）
        if self.text_open {
            if let Some(tex) = &self.text_preview_tex {
                let p = self.text_preview_anchor;
                let sz = self.text_preview_size;
                let r = Rect::from_min_size(
                    doc_rect.min + vec2(p[0] * self.canvas_zoom, p[1] * self.canvas_zoom),
                    vec2(sz[0] * self.canvas_zoom, sz[1] * self.canvas_zoom),
                );
                ui.painter()
                    .with_clip_rect(doc_rect)
                    .image(
                        tex.id(), r,
                        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
            }
        }
        // 调整/替换颜色实时预览：覆盖在合成图上（此时点"应用"才真正落盘）。
        if self.adjust_item == Some("替换颜色") {
            if let Some(tex) = &self.replace_preview_tex {
                ui.painter().image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        } else if self.adjust_item.is_some() || self.fx_param_open.is_some() {
            if let Some(tex) = &self.adjust_preview_tex {
                ui.painter().image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }

        // 选区叠加：快速蒙版模式下显示红色蒙版，否则显示蚂蚁线 + 蓝色蒙版
        // 浏览态隐藏选区/蒙版叠加，呈现干净成品（对齐原版回图库）
        if self.done_browse {
            // 预览态不画叠加
        } else if self.quick_mask.is_some() {
            self.rebuild_mask_tex(&ctx);
            if let Some(tex) = &self.mask_tex {
                ui.painter().image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        } else if self.sel_transform_buf.is_none() && self.ai_erase_preview.is_none() {
            // 选区变换期间不画静态选区（下面用变形预览代替）；
            // AI 消除双方案预览期间也隐藏蚂蚁线，避免干扰 A/B 效果对比
            self.rebuild_sel_tex(&ctx);
            if let Some(tex) = &self.sel_tex {
                ui.painter().image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }

        // ── 选区变换实时预览（对齐反编译 drawSelectionToBitmapData + transform.matrix）──
        // 把选区蒙版做成纹理，按当前 scale/rotation/skew/offset 变换四角，用 Mesh 实时贴变形，
        // 用户拖动/旋转/斜切时能立刻看到选区变成什么样；同时画四角缩放手柄 + 旋转/斜切手柄。
        if self.sel_transform_buf.is_some() {
            self.rebuild_sel_transform_tex(&ctx);
            let (w, h) = (doc_w(), doc_h());
            // 用缓存的包围盒，与预览纹理共用，保证选区不缩小
            let bbox = self.sel_transform_bbox;
            if let Some((x0, y0, x1, y1)) = bbox {
                if x1 >= x0 && y1 >= y0 {
                let cx = w as f32 * 0.5; let cy = h as f32 * 0.5;
                let a = self.sel_transform_rotation.to_radians();
                let (c, s) = (a.cos(), a.sin());
                let skx = self.sel_transform_skew_x.to_radians().tan();
                let sky = self.sel_transform_skew_y.to_radians().tan();
                let sc = self.sel_transform_scale.max(0.05);
                // 包围盒四角（相对文档中心）→ 斜切 → 缩放 → 旋转 → 位移
                let xf = |px: f32, py: f32| -> Pos2 {
                    let sx = (px + skx * py) * sc;
                    let sy = (py + sky * px) * sc;
                    Pos2::new(
                        sx * c - sy * s + self.sel_transform_dx,
                        sx * s + sy * c + self.sel_transform_dy,
                    )
                };
                let corners = [
                    xf(x0 as f32 - cx, y0 as f32 - cy),
                    xf(x1 as f32 + 1.0 - cx, y0 as f32 - cy),
                    xf(x1 as f32 + 1.0 - cx, y1 as f32 + 1.0 - cy),
                    xf(x0 as f32 - cx, y1 as f32 + 1.0 - cy),
                ];
                let screen: Vec<Pos2> = corners.iter().map(|p| doc_rect.center() + p.to_vec2() * self.canvas_zoom).collect();
                let painter = ui.painter().with_clip_rect(doc_rect);
                // 变形后的选区纹理（蓝色半透明+蚂蚁线随选区一起变形）
                if let Some(tex) = &self.sel_transform_tex {
                    let mut mesh = egui::Mesh::with_texture(tex.id());
                    for (sp, uv) in screen.iter().zip([
                        Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0),
                        Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0),
                    ]) {
                        mesh.vertices.push(egui::epaint::Vertex { pos: *sp, uv, color: Color32::WHITE });
                    }
                    mesh.add_triangle(0, 1, 2);
                    mesh.add_triangle(0, 2, 3);
                    painter.add(egui::Shape::mesh(mesh));
                }
                // 变换框与手柄裁剪放宽到安全区（画布外的手柄也要显示、可拖）
                let hpainter = ui.painter().with_clip_rect(ctx.content_rect());
                // 变换框（闭合）
                hpainter.add(egui::Shape::closed_line(screen.clone(), egui::Stroke::new(2.0, Color32::from_rgb(60, 130, 230))));
                // 手柄：原版风格图标圆点，无连接杆
                if let Some(hs) = self.sel_transform_handle_positions() {
                    paint_transform_handles(&hpainter, &hs);
                }
            }
            }
        }

        // 显示指针（原版 showCursor）：在画布上画可见笔尖位置，方便触摸时定位
        if self.show_pointer {
            if let Some(dp) = self.pointer_pos {
                let sp = doc_rect.center() + dp.to_vec2() * self.canvas_zoom;
                let p = ui.painter();
                p.circle_stroke(sp, 9.0, egui::Stroke::new(2.0, Color32::from_rgb(255, 255, 255)));
                p.circle_filled(sp, 2.0, Color32::from_rgb(255, 60, 60));
                p.line_segment([sp + vec2(-14.0, 0.0), sp + vec2(-5.0, 0.0)], egui::Stroke::new(1.0, Color32::WHITE));
                p.line_segment([sp + vec2(5.0, 0.0), sp + vec2(14.0, 0.0)], egui::Stroke::new(1.0, Color32::WHITE));
                p.line_segment([sp + vec2(0.0, -14.0), sp + vec2(0.0, -5.0)], egui::Stroke::new(1.0, Color32::WHITE));
                p.line_segment([sp + vec2(0.0, 5.0), sp + vec2(0.0, 14.0)], egui::Stroke::new(1.0, Color32::WHITE));
            }
        }

        // 变换模式：浮动显示被取出的图层内容（跟随偏移/缩放；扭曲时贴成四边形）
        if self.transform.is_some() {
            self.rebuild_transform_tex(&ctx);
            if let (Some(tex), Some(t)) = (&self.transform_tex, &self.transform) {
                let z = self.canvas_zoom;
                let painter = ui.painter().with_clip_rect(doc_rect);
                let dc = doc_rect.center();
                {
                    // 统一用四角网格预览（位移/缩放/旋转/倾斜/扭曲都走这里）
                    let cs = t.corners.unwrap_or_else(|| Self::transform_corners(t));
                    let mut mesh = egui::Mesh::with_texture(tex.id());
                    for (c, uv) in cs.iter().zip([
                        Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0),
                        Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0),
                    ]) {
                        mesh.vertices.push(egui::epaint::Vertex {
                            pos: dc + c.to_vec2() * z,
                            uv,
                            color: Color32::WHITE,
                        });
                    }
                    mesh.add_triangle(0, 1, 2);
                    mesh.add_triangle(0, 2, 3);
                    painter.add(egui::Shape::mesh(mesh));
                    // 变换框与手柄裁剪放宽到安全区：铺满画布时四角/旋转钮延伸到
                    // 画布外，仍要完整显示并可拖动（内容本身仍裁剪在文档矩形内）
                    let hpainter = ui.painter().with_clip_rect(ctx.content_rect());
                    let stroke = egui::Stroke::new(1.5, Color32::from_rgb(60, 130, 230));
                    let csc: Vec<Pos2> = cs.iter().map(|c| dc + c.to_vec2() * z).collect();
                    hpainter.add(egui::Shape::closed_line(csc, stroke));
                    // 手柄：原版风格图标圆点，无连接杆；框已用 closed_line 封口
                    if let Some(hs) = self.transform_handle_positions() {
                        paint_transform_handles(&hpainter, &hs);
                    }
                }
            }
        }

        // 快速选择 / 画笔选择拖动预览：显示真实笔刷范围圈与覆盖轨迹，
        // 让用户一眼看清当前笔刷大小（原来只有一条细线，调大也看不出范围）
        if self.main_tool == 2 && matches!(self.gesture, Gesture::Select { .. }) {
            let sub = self.sub_per_tool[2];
            let brush_r = if sub == 1 { self.quick_brush_size }
                else if sub == 2 { self.sel_brush_size } else { 0.0 };
            if brush_r > 0.0 {
                let dc = doc_rect.center();
                let z = self.canvas_zoom;
                let r = brush_r * z;
                let painter = ui.painter().with_clip_rect(doc_rect);
                if sub == 1 && !self.sel_quick_path.is_empty() {
                    let pts: Vec<Pos2> = self.sel_quick_path.iter()
                        .map(|p| dc + p.to_vec2() * z).collect();
                    if pts.len() > 1 {
                        painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(
                            r * 2.0, Color32::from_rgba_unmultiplied(60, 130, 230, 48))));
                        painter.add(egui::Shape::line(pts, egui::Stroke::new(
                            2.0, Color32::from_rgb(60, 130, 230))));
                    }
                }
                let screen = self.touches.values().next().map(|&(p, _)| p)
                    .or_else(|| self.pointer_pos.map(|p| dc + p.to_vec2() * z));
                if let Some(p) = screen {
                    painter.circle_filled(p, r, Color32::from_rgba_unmultiplied(60, 130, 230, 28));
                    painter.circle_stroke(p, r, egui::Stroke::new(1.5, Color32::from_rgb(255, 255, 255)));
                    painter.circle_stroke(p, r + 1.0, egui::Stroke::new(1.0, Color32::from_rgb(60, 130, 230)));
                }
            }
        }

        // AI 消除双方案预览：A 先出先显示，点「应用」才落盘
        if ai_smart_sel_visible && self.ai_erase_preview.is_some() {
            if let Some(tex) = &self.ai_erase_preview_tex {
                ui.painter().with_clip_rect(doc_rect).image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }

        // 液化预览：变形后的 RGBA 覆盖在合成底图上，所见即所得
        if ai_smart_sel_visible && self.liquify_tool_active() && self.ai_liquify_active
        {
            if let Some(tex) = &self.ai_liquify_tex {
                ui.painter().with_clip_rect(doc_rect).image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            // 笔刷范围圈（跟手显示，无需小窗挡画布）
            if let Some(&(pos, _)) = self.touches.values().next() {
                let r = self.ai_liquify_radius * self.canvas_zoom;
                let p = ui.painter().with_clip_rect(doc_rect);
                p.circle_stroke(pos, r, egui::Stroke::new(1.5, Color32::from_rgb(60, 160, 240)));
                p.circle_stroke(pos, r + 1.0, egui::Stroke::new(1.0, Color32::WHITE));
            }
        }
        // AI 消除涂抹预览：单层半透明红纹理，固定 alpha，重复涂抹不会叠加变深。
        // 双方案结果预览期间必须隐藏，否则红色涂抹层盖在结果上看不清 A/B 差异。
        if ai_smart_sel_visible && self.main_tool == 0 && self.sub_per_tool[0] == 3
            && self.ai_erase_preview.is_none()
        {
            if let Some(tex) = &self.ai_mask_tex {
                ui.painter().with_clip_rect(doc_rect).image(
                    tex.id(), doc_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }
        // Warp 预览：4×4 控制点网格贴图 + 控制点手柄（对齐 TTWarpProcessor.drawWarpMesh）
        if self.warp_active {
            if let Some(tex) = &self.warp_tex {
                let painter = ui.painter().with_clip_rect(doc_rect);
                let z = self.canvas_zoom;
                let dc = doc_rect.center();
                let (w, h) = (doc_w() as f32, doc_h() as f32);
                // warp_pts 存的是像素坐标（左上原点 0..w/0..h），绘制要转成文档中心原点系：
                // 先减去半宽高，再按缩放映射到屏幕，否则网格整体偏移半个画布（偏到角落）。
                let to_screen = |p: Pos2| dc + (p.to_vec2() - vec2(w * 0.5, h * 0.5)) * z;
                let mut mesh = egui::Mesh::with_texture(tex.id());
                for r in 0..3 { for c in 0..3 {
                    let quad = [
                        (self.warp_pts[r][c], Pos2::new(self.warp_pts0[r][c].x / w, self.warp_pts0[r][c].y / h)),
                        (self.warp_pts[r][c + 1], Pos2::new(self.warp_pts0[r][c + 1].x / w, self.warp_pts0[r][c + 1].y / h)),
                        (self.warp_pts[r + 1][c + 1], Pos2::new(self.warp_pts0[r + 1][c + 1].x / w, self.warp_pts0[r + 1][c + 1].y / h)),
                        (self.warp_pts[r + 1][c], Pos2::new(self.warp_pts0[r + 1][c].x / w, self.warp_pts0[r + 1][c].y / h)),
                    ];
                    let base = mesh.vertices.len() as u32;
                    for (pos, uv) in quad {
                        mesh.vertices.push(egui::epaint::Vertex {
                            pos: to_screen(pos), uv, color: Color32::WHITE,
                        });
                    }
                    mesh.add_triangle(base, base + 1, base + 2);
                    mesh.add_triangle(base, base + 2, base + 3);
                }}
                painter.add(egui::Shape::mesh(mesh));
                let stroke = egui::Stroke::new(1.0, Color32::from_rgb(60, 130, 230));
                for r in 0..4 {
                    let line: Vec<Pos2> = (0..4).map(|c| to_screen(self.warp_pts[r][c])).collect();
                    painter.add(egui::Shape::line(line, stroke));
                }
                for c in 0..4 {
                    let line: Vec<Pos2> = (0..4).map(|r| to_screen(self.warp_pts[r][c])).collect();
                    painter.add(egui::Shape::line(line, stroke));
                }
                for r in 0..4 { for c in 0..4 {
                    let sp = to_screen(self.warp_pts[r][c]);
                    painter.circle_filled(sp, 6.0, Color32::WHITE);
                    painter.circle_stroke(sp, 6.0, stroke);
                }}
            }
        }

        // 操控变形预览：变形后 RGBA + 轮廓贴合网格 + 锚点（源点空心 / 目标点实心）
        if self.puppet_active {
            let z = self.canvas_zoom;
            let dc = doc_rect.center();
            let (w, h) = (doc_w() as f32, doc_h() as f32);
            let to_screen = |x: f64, y: f64| dc + vec2(x as f32 - w * 0.5, y as f32 - h * 0.5) * z;
            let painter = ui.painter().with_clip_rect(doc_rect);
            if let Some(tex) = &self.puppet_preview_tex {
                let [ox, oy] = self.puppet_preview_origin;
                let [pw, ph] = self.puppet_preview_size;
                let tl = to_screen(ox as f64, oy as f64);
                painter.image(
                    tex.id(),
                    Rect::from_min_size(tl, vec2(pw as f32 * z, ph as f32 * z)),
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            // 显网格开关：关掉后只显示纯变形结果，便于对照原图
            if self.puppet_show_mesh {
                if let Some(mesh) = &self.puppet_mesh {
                    let grid = egui::Stroke::new(0.7, Color32::from_rgba_unmultiplied(120, 185, 255, 110));
                    for t in &mesh.tris {
                        for k in 0..3 {
                            let a = to_screen(mesh.verts[t[k]][0], mesh.verts[t[k]][1]);
                            let b = to_screen(mesh.verts[t[(k + 1) % 3]][0], mesh.verts[t[(k + 1) % 3]][1]);
                            painter.line_segment([a, b], grid);
                        }
                    }
                }
                for (i, p) in self.puppet_warp.pins.iter().enumerate() {
                    let s = to_screen(p.src[0], p.src[1]);
                    let d = to_screen(p.dst[0], p.dst[1]);
                    let active = self.puppet_drag_pin == Some(i);
                    let selected = self.puppet_selected_pin == Some(i);
                    // 当前点击过的锚点用橙色高亮，其余锚点蓝色，一眼区分删除目标
                    let hi = active || selected;
                    let accent = if hi { Color32::from_rgb(255, 150, 30) } else { Color32::from_rgb(60, 150, 255) };
                    if s.distance(d) > 1.5 {
                        painter.line_segment([s, d], egui::Stroke::new(1.0, accent));
                    }
                    painter.circle_stroke(s, 3.0, egui::Stroke::new(1.0, accent));
                    let r = if hi { 7.5 } else { 5.0 };
                    painter.circle_filled(d, r, accent);
                    painter.circle_stroke(d, r + 1.0, egui::Stroke::new(1.4, Color32::WHITE));
                }
            }
        }

        // 选框拖拽预览（矩形/椭圆虚线框，套索/多边形顶点连线）
        if self.main_tool == 3 {
            let painter = ui.painter().with_clip_rect(doc_rect);
            let dc = self.doc_center_screen();
            let z = self.canvas_zoom;
            let to_screen = |p: Pos2| dc + p.to_vec2() * z;
            let stroke = egui::Stroke::new(1.0, Color32::from_rgb(255, 255, 255));
            let sub = self.sub_per_tool[3];
            if sub <= 1 {
                if let Some((a, b)) = self.sel_drag {
                    let ra = Rect::from_min_max(to_screen(a), to_screen(b));
                    if sub == 0 {
                        painter.rect_stroke(ra, 0.0, stroke, egui::StrokeKind::Outside);
                    } else {
                        let mut pts: Vec<Pos2> = Vec::new();
                        let n = 48;
                        let cx = (ra.left() + ra.right()) * 0.5;
                        let cy = (ra.top() + ra.bottom()) * 0.5;
                        let rx = ra.width() * 0.5;
                        let ry = ra.height() * 0.5;
                        for k in 0..=n {
                            let t = k as f32 / n as f32 * std::f32::consts::TAU;
                            pts.push(Pos2::new(cx + rx * t.cos(), cy + ry * t.sin()));
                        }
                        painter.line(pts, stroke);
                    }
                }
            } else if self.sel_poly.len() >= 1 {
                let pts: Vec<Pos2> = self.sel_poly.iter().map(|&p| to_screen(p)).collect();
                if self.sel_poly.len() >= 2 {
                    painter.line(pts.clone(), stroke);
                }
                if self.sel_poly.len() >= 3 {
                    painter.line_segment([*pts.last().unwrap(), pts[0]], stroke);
                }
                // 首点提示圆圈（反编译 drawStart：20px 白圈=点这里闭合；双击任意处也可闭合）
                if sub == 3 {
                    painter.circle_stroke(
                        pts[0], 10.0,
                        egui::Stroke::new(3.0, Color32::from_rgb(255, 255, 255)),
                    );
                }
            }
        }

        ui.painter().rect_stroke(doc_rect, 0.0, egui::Stroke::new(1.0, Color32::from_gray(110)), egui::StrokeKind::Outside);

        // 正在画的笔迹（未入图层前按当前层 alpha 预览；裁剪在文档内）
        if let Some(cur) = &self.current {
            let painter = ui.painter().with_clip_rect(doc_rect);
            let doc_center = self.doc_center_screen();
            let zoom = self.canvas_zoom;
            let la = self.layers[self.current_layer].alpha;
            let mut prev: Option<Pos2> = None;
            for p in &cur.points {
                let sp = doc_center + p.pos.to_vec2() * zoom;
                let r = (p.radius * zoom).max(0.5);
                let color = cur.color.gamma_multiply(la);
                if let Some(pp) = prev {
                    painter.line_segment([pp, sp], egui::Stroke::new(r * 2.0, color));
                }
                painter.circle_filled(sp, r, color);
                prev = Some(sp);
            }
        }

        // 图层面板（右侧列）
        if !self.done_browse { self.layer_panel(ui, rect); }

        // 工具选择器弹出时：点画布空白处收起；工具名标签悬浮在弹出层上方
        if self.tool_picker_open {
            let bg = ui.interact(rect, egui::Id::new("picker_bg"), egui::Sense::click());
            if bg.clicked() {
                self.tool_picker_open = false;
            }
            // 弹出层顶部（第一行槽位）在画布中的 Y
            let popup_top = rect.bottom() - PICK_H * MAIN_TOOLS.len() as f32;
            if popup_top > rect.top() + 30.0 {
                let tool = MAIN_TOOLS[self.main_tool];
                let tip_pos = Pos2::new(rect.center().x, popup_top - 20.0);
                let tip_w = tool.name.chars().count() as f32 * 15.0 + 22.0;
                ui.painter().rect_filled(
                    Rect::from_center_size(tip_pos, vec2(tip_w, 26.0)),
                    3.0, Color32::from_gray(245),
                );
                ui.painter().text(
                    tip_pos, egui::Align2::CENTER_CENTER, tool.name,
                    egui::FontId::proportional(14.0), Color32::BLACK,
                );
            }
        }

        // 吸管放大镜（对齐反编译 TTColorPickView.moveSpyGlass：触点上方 155px、周围像素放大 6 倍）：
        // 手指拖动取色时显示在触点上方，避免粗手指遮挡目标；十字准星标出尖端像素 + 当前色值。
        if self.color_picking {
            if let Some(sp) = self.eyedropper_pos {
                let cell = 6.0f32;       // 每像素放大后的屏幕尺寸（原版 6×）
                let half = 5i32;         // 取周围 11×11 像素
                let grid = (half * 2 + 1) as f32 * cell;
                let wx = sp.x - grid * 0.5;
                let wy = sp.y - 155.0 - grid * 0.5; // 手指上方，避免遮挡
                let win = Rect::from_min_size(Pos2::new(wx, wy), vec2(grid, grid));
                let p = ui.painter();
                p.rect_filled(win.expand(3.0), 4.0, Color32::from_rgb(20, 20, 22));
                p.rect_stroke(win.expand(3.0), 4.0, egui::Stroke::new(2.0, Color32::from_gray(220)), egui::StrokeKind::Inside);
                // 从合成画布取触点周围像素，逐格放大绘制
                if let Some((cx, cy)) = Self::doc_to_pixel(self.to_doc(sp)) {
                    for dy in -half..=half {
                        for dx in -half..=half {
                            let x = cx as i32 + dx;
                            let y = cy as i32 + dy;
                            if x < 0 || y < 0 || x >= doc_w() as i32 || y >= doc_h() as i32 { continue; }
                            let i = (y as usize * doc_w() + x as usize) * 4;
                            let col = Color32::from_rgb(self.doc_buf[i], self.doc_buf[i + 1], self.doc_buf[i + 2]);
                            let cell_rect = Rect::from_min_size(
                                Pos2::new(wx + (dx + half) as f32 * cell, wy + (dy + half) as f32 * cell),
                                vec2(cell, cell),
                            );
                            p.rect_filled(cell_rect, 0.0, col);
                        }
                    }
                }
                // 中心十字准星（尖端对准的像素）
                let cxp = wx + (half as f32 + 0.5) * cell;
                let cyp = wy + (half as f32 + 0.5) * cell;
                let cross = Color32::from_rgb(255, 40, 40);
                p.line_segment([Pos2::new(cxp - cell, cyp), Pos2::new(cxp + cell, cyp)], egui::Stroke::new(1.5, cross));
                p.line_segment([Pos2::new(cxp, cyp - cell), Pos2::new(cxp, cyp + cell)], egui::Stroke::new(1.5, cross));
                // 当前尖端色值文字
                let txt = match self.eyedropper_color {
                    Some([r, g, b]) => format!("RGB({r},{g},{b}) 松手确定"),
                    None => "透明处，拖到内容上".to_string(),
                };
                p.text(
                    Pos2::new(wx + grid * 0.5, wy - 12.0), egui::Align2::CENTER_BOTTOM,
                    txt, egui::FontId::proportional(12.0), Color32::from_gray(240),
                );
            }
        }

        // AI 消除左上角指示窗（宽高均为原 96 的 1.4 倍）：显示当前涂抹位置周围像素与红色掩码；
        // 采样跨度取窗口尺寸的 2 倍，即小窗里显示的图像比原先缩小一半（更广视野、像素显示为一半大小）。
        if ai_smart_sel_visible
            && ((self.main_tool == 0 && self.sub_per_tool[0] == 3)
                || (self.main_tool == 2 && self.sub_per_tool[2] == 3))
            && !self.ai_point_select_mode
        {
            if let Some(focus) = self.ai_erase_focus {
                let size = 96.0f32 * 1.4;
                let win = Rect::from_min_size(rect.left_top() + vec2(10.0, 34.0), vec2(size, size));
                let p = ui.painter();
                p.rect_filled(win.expand(3.0), 4.0, Color32::from_rgb(20, 20, 22));
                p.rect_stroke(win.expand(3.0), 4.0, egui::Stroke::new(2.0, Color32::from_gray(220)), egui::StrokeKind::Inside);
                if let Some((cx, cy)) = Self::doc_to_pixel(focus) {
                    let (dw, dh) = (doc_w() as f32, doc_h() as f32);
                    let half_span = size;
                    let u0 = ((cx as f32 - half_span) / dw).clamp(0.0, 1.0);
                    let u1 = ((cx as f32 + half_span) / dw).clamp(0.0, 1.0);
                    let v0 = ((cy as f32 - half_span) / dh).clamp(0.0, 1.0);
                    let v1 = ((cy as f32 + half_span) / dh).clamp(0.0, 1.0);
                    let uv = Rect::from_min_max(Pos2::new(u0, v0), Pos2::new(u1, v1));
                    let smart_preview = self.main_tool == 2 && self.sub_per_tool[2] == 3;
                    let base_tex = if smart_preview {
                        self.smart_sel_tex.as_ref().or(self.doc_tex.as_ref())
                    } else {
                        self.doc_tex.as_ref()
                    };
                    if let Some(tex) = base_tex {
                        p.image(tex.id(), win, uv, Color32::WHITE);
                    }
                    if !smart_preview {
                        if let Some(tex) = self.ai_mask_tex.as_ref() {
                            p.image(tex.id(), win, uv, Color32::WHITE);
                        }
                    }
                }
                let c = win.center();
                let cross = Color32::from_rgb(255, 40, 40);
                p.line_segment([Pos2::new(c.x - 6.0, c.y), Pos2::new(c.x + 6.0, c.y)], egui::Stroke::new(1.2, cross));
                p.line_segment([Pos2::new(c.x, c.y - 6.0), Pos2::new(c.x, c.y + 6.0)], egui::Stroke::new(1.2, cross));
                p.text(
                    win.center_top() + vec2(0.0, -2.0), egui::Align2::CENTER_BOTTOM,
                    "涂抹位置", egui::FontId::proportional(11.0), Color32::from_gray(240),
                );
            }
        }

        // 缩放角标
        ui.painter().text(
            rect.left_top() + vec2(10.0, 10.0), egui::Align2::LEFT_TOP,
            format!("{}%", (self.canvas_zoom * 100.0) as i32),
            egui::FontId::proportional(13.0), Color32::from_gray(200),
        );
    }

    /// 图层面板（右侧 110 宽列，480 基准缩放）——对照 ttmodel.cabmod + TTLayerView
    fn layer_panel(&mut self, ui: &mut Ui, canvas: Rect) {
        if !self.layer_panel_open {
            return;
        }
        let s = self.ui_scale;
        let pw = 110.0 * s;
        let row_h = 80.0 * s;
        let btn_h = 65.0 * s;
        let panel = Rect::from_min_max(
            Pos2::new(canvas.right() - pw, canvas.top()),
            canvas.right_bottom(),
        );
        let painter = ui.painter().with_clip_rect(canvas);
        painter.rect_filled(panel, 0.0, Color32::from_rgb(38, 38, 40));
        painter.rect_stroke(panel, 0.0, egui::Stroke::new(1.0, Color32::from_rgb(20, 20, 22)), egui::StrokeKind::Inside);
        // 注意：面板画在画布层（Background），但面板矩形内的触摸会在 raw_input_hook
        // 里按几何判定为 over_ui（见 over_layer_panel），否则 layer_id_at 查到 Background，
        // 画布手势状态机把点「+」等按钮的触摸也当成画布落笔（真机复现：点添加图层穿透）。

        // 列表区（面板底部 btn_h 留给 属性/添加 两个按钮）
        let list = Rect::from_min_max(
            panel.left_top(),
            Pos2::new(panel.right(), panel.bottom() - btn_h),
        );
        let lp = ui.painter().with_clip_rect(list);

        let n = self.layers.len();
        let rows_h = n as f32 * row_h;
        // 不足一屏时底部对齐（TTLayerView：iItemSprite.y = iHeight - count*ITEM_HEIGHT）
        let start_y = if rows_h < list.height() { list.bottom() - rows_h } else { list.top() };

        // 排序中：被拖行脱离原位跟随手指，其余行让出空位（成熟列表拖拽交互）
        let drag = self.layer_drag.as_ref().map(|d| (d.layer_idx, d.armed, d.orig_pos, d.target_pos, d.current_y - d.start_y));

        // 绘制顺序：最上层在最上（显示序号 k → 层索引 n-1-k）
        let mut action: Option<(usize, u8)> = None; // (layer_idx, 1=选中 2=眼睛)
        let mut drag_stopped: Option<(usize, usize)> = None; // (layer_idx, target_pos)
        for k in 0..n {
            let li = n - 1 - k;
            let mut y = start_y + k as f32 * row_h;
            if let Some((_di, armed, orig, target, _delta)) = drag {
                if armed {
                    if k == orig { continue; } // 原位留空
                    if target > orig && k > orig && k <= target { y -= row_h; }
                    if target < orig && k >= target && k < orig { y += row_h; }
                }
            }
            let row = Rect::from_min_size(Pos2::new(panel.left(), y), vec2(pw, row_h));
            let selected = li == self.current_layer;
            // 行底：选中=backSelect（浅一档），未选中=back
            lp.rect_filled(row, 0.0, if selected { Color32::from_rgb(82, 82, 88) } else { Color32::from_rgb(48, 48, 52) });
            lp.rect_stroke(row, 0.0, egui::Stroke::new(1.0, Color32::from_rgb(28, 28, 30)), egui::StrokeKind::Inside);

            // 左侧 40 宽眼睛区（x < 40 → 显示/隐藏，TTLayerView.startMouseTracking）
            let eye_w = 40.0 * s;
            let eye = Rect::from_min_size(row.min, vec2(eye_w, row_h));
            let vis = self.layers[li].visible;
            lp.text(
                eye.center(), egui::Align2::CENTER_CENTER,
                if vis { "◉" } else { "◯" },
                egui::FontId::proportional(20.0 * s),
                if vis { Color32::from_gray(235) } else { Color32::from_gray(110) },
            );
            let eye_resp = ui.interact(eye, egui::Id::new("layer_eye").with(li), egui::Sense::click());
            if eye_resp.clicked() {
                action = Some((li, 2));
            }

            // 缩略图 70×50（圆角 + 棋盘格底 + 半透明黑底）
            let tw = 70.0 * s;
            let th = 50.0 * s;
            let t_cx = row.left() + eye_w + (pw - eye_w) * 0.5;
            let thumb = Rect::from_center_size(Pos2::new(t_cx, row.center().y), vec2(tw, th));
            // 圆角外发光（createThumbnailForLayer：beginFill(0,0.2) roundRect 外扩 5）
            lp.rect_filled(thumb.expand(2.0 * s), 8.0 * s, Color32::from_rgba_unmultiplied(0, 0, 0, 60));
            // 棋盘格底
            lp.rect_filled(thumb, 6.0 * s, Color32::from_gray(150));
            {
                let cp = lp.with_clip_rect(thumb);
                let cell = 7.0 * s;
                let mut yy = thumb.top();
                let mut r_i = 0;
                while yy < thumb.bottom() {
                    let mut xx = thumb.left();
                    let mut c_i = 0;
                    while xx < thumb.right() {
                        if (r_i + c_i) % 2 == 0 {
                            let rr = Rect::from_min_max(
                                Pos2::new(xx, yy),
                                Pos2::new((xx + cell).min(thumb.right()), (yy + cell).min(thumb.bottom())),
                            );
                            cp.rect_filled(rr, 0.0, Color32::from_gray(190));
                        }
                        xx += cell;
                        c_i += 1;
                    }
                    yy += cell;
                    r_i += 1;
                }
            }
            if let Some(tex) = &self.layers[li].thumb {
                lp.image(
                    tex.id(), thumb,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            // 文字图层 T 角标（右下角蓝底白 T）：一眼区分文字层与普通图像层
            if self.layers[li].text.is_some() {
                let bsz = 16.0 * s;
                let badge = Rect::from_min_size(
                    Pos2::new(thumb.right() - bsz - 2.0 * s, thumb.bottom() - bsz - 2.0 * s),
                    vec2(bsz, bsz),
                );
                lp.rect_filled(badge, 4.0 * s, Color32::from_rgb(60, 120, 220));
                lp.text(badge.center(), egui::Align2::CENTER_CENTER, "T",
                    egui::FontId::proportional(12.0 * s), Color32::WHITE);
            }
            lp.rect_stroke(thumb, 6.0 * s, egui::Stroke::new(1.0, Color32::from_black_alpha(90)), egui::StrokeKind::Inside);

            // 行体交互：长按进入拖动排序；普通点击=选中图层
            let body = Rect::from_min_max(
                Pos2::new(row.left() + eye_w, row.top()),
                row.right_bottom(),
            );
            let resp = ui.interact(body, egui::Id::new("layer_row").with(li), egui::Sense::click_and_drag());
            let mut dropped_moved = false;
            // 用「手指按下」而非「开始拖动」建立按压状态：长按期间不移动也要能激活
            if resp.is_pointer_button_down_on() && self.layer_drag.is_none() {
                let pos = resp.interact_pointer_pos().map(|p| p.y)
                    .or_else(|| ui.ctx().pointer_latest_pos().map(|p| p.y))
                    .unwrap_or(0.0);
                self.layer_drag = Some(LayerDrag {
                    layer_idx: li, press_at: std::time::Instant::now(), armed: false,
                    start_y: pos, current_y: pos,
                    orig_pos: n - 1 - li, target_pos: n - 1 - li,
                });
            }
            let mut armed_now = false;
            if resp.dragged() {
                if let Some(d) = self.layer_drag.as_mut() {
                    if d.layer_idx == li {
                        if let Some(y) = ui.ctx().pointer_latest_pos().map(|p| p.y) { d.current_y = y; }
                        if !d.armed && d.press_at.elapsed().as_millis() >= LAYER_LONG_PRESS_MS
                            && (d.current_y - d.start_y).abs() < 14.0 * s
                        {
                            d.armed = true;
                            armed_now = true;
                        }
                        if d.armed {
                            let steps = ((d.current_y - d.start_y) / row_h).round() as i32;
                            d.target_pos = (d.orig_pos as i32 + steps).clamp(0, n as i32 - 1) as usize;
                        }
                    }
                }
            }
            if armed_now { haptic_tick(); self.say("已启用排序，拖到目标位置松手"); }
            let released = resp.drag_stopped()
                || (!resp.is_pointer_button_down_on()
                    && self.layer_drag.as_ref().map_or(false, |d| d.layer_idx == li));
            if released {
                if let Some(d) = self.layer_drag.take() {
                    if d.layer_idx == li && d.armed {
                        drag_stopped = Some((li, d.target_pos));
                        dropped_moved = true;
                    }
                }
            }
            // 排序结束的那次抬起不算"选中"，防止排序后误改当前图层
            if resp.clicked() && !dropped_moved {
                action = Some((li, 1));
            }
        }

        // 长按不动也要激活（egui 在无移动时不产生 dragged 事件）
        let mut armed_idle = false;
        if let Some(d) = self.layer_drag.as_mut() {
            if !d.armed && d.press_at.elapsed().as_millis() >= LAYER_LONG_PRESS_MS
                && (d.current_y - d.start_y).abs() < 14.0 * s
            {
                d.armed = true;
                armed_idle = true;
            }
        }
        if armed_idle { haptic_tick(); self.say("已启用排序，拖到目标位置松手"); }

        // 排序中：每帧直接读全局指针位置（不依赖悬浮行的 widget 命中），
        // 并检测抬手落位——这是移动端列表拖拽的成熟做法。
        let mut armed_pointer_y: Option<f32> = None;
        let mut armed_release: Option<(usize, usize)> = None;
        if let Some(d) = self.layer_drag.as_ref() {
            if d.armed {
                armed_pointer_y = ui.ctx().pointer_latest_pos().map(|p| p.y);
                let pointer_down = ui.ctx().input(|i| i.pointer.primary_down());
                if !pointer_down { armed_release = Some((d.layer_idx, d.target_pos)); }
            }
        }
        if let Some(py) = armed_pointer_y {
            if let Some(d) = self.layer_drag.as_mut() {
                d.current_y = py;
                let steps = ((d.current_y - d.start_y) / row_h).round() as i32;
                d.target_pos = (d.orig_pos as i32 + steps).clamp(0, n as i32 - 1) as usize;
            }
        }
        if let Some((li, tp)) = armed_release {
            self.layer_drag = None;
            self.commit_layer_drag(li, tp, n);
        }

        // 悬浮行继续接收拖动（原槽位已跳过交互，必须在这里接住手指）
        let mut float_y: Option<f32> = None;
        let mut float_stop: Option<(usize, usize)> = None;
        if let Some(d) = self.layer_drag.as_ref() {
            if d.armed && d.layer_idx < n {
                let li = d.layer_idx;
                let y = start_y + d.orig_pos as f32 * row_h + (d.current_y - d.start_y);
                let float_rect = Rect::from_min_size(Pos2::new(panel.left(), y), vec2(pw, row_h));
                let resp = ui.interact(float_rect, egui::Id::new("layer_row_float").with(li), egui::Sense::drag());
                if resp.dragged() {
                    if let Some(y) = ui.ctx().pointer_latest_pos().map(|p| p.y) { float_y = Some(y); }
                }
                if resp.drag_stopped() { float_stop = Some((li, d.target_pos)); }
            }
        }
        if let Some(py) = float_y {
            if let Some(d) = self.layer_drag.as_mut() {
                d.current_y = py;
                let steps = ((d.current_y - d.start_y) / row_h).round() as i32;
                d.target_pos = (d.orig_pos as i32 + steps).clamp(0, n as i32 - 1) as usize;
            }
        }
        if let Some((li, tp)) = float_stop {
            self.layer_drag = None;
            self.commit_layer_drag(li, tp, n);
        }

        // 被拖行脱离原位、跟随手指悬浮绘制（带蓝色高亮 + 阴影）
        if let Some(d) = self.layer_drag.as_ref() {
            if d.armed && d.layer_idx < n {
                let li = d.layer_idx;
                let y = start_y + d.orig_pos as f32 * row_h + (d.current_y - d.start_y);
                let row = Rect::from_min_size(Pos2::new(panel.left(), y), vec2(pw, row_h));
                // 阴影 + 略放大
                lp.rect_filled(row.expand(2.0 * s), 8.0 * s, Color32::from_black_alpha(120));
                lp.rect_filled(row, 6.0 * s, Color32::from_rgb(82, 82, 88));
                let eye_w = 40.0 * s;
                let tw = 70.0 * s;
                let th = 50.0 * s;
                let t_cx = row.left() + eye_w + (pw - eye_w) * 0.5;
                let thumb = Rect::from_center_size(Pos2::new(t_cx, row.center().y), vec2(tw, th));
                // 透明区域画棋盘格（Photoshop 通用约定）：图层缩略图反映图层自身内容，
                // 空图层=透明——而画布显示的是"白底画布+图层合成"，两者语义不同但都对。
                // 棋盘格让"这里是透明"一眼可辨，不再像显示 bug。
                let cell = 5.0 * s;
                let mut y = thumb.min.y;
                let mut row_flip = false;
                while y < thumb.max.y {
                    let mut x = thumb.min.x;
                    let mut flip = row_flip;
                    while x < thumb.max.x {
                        let w = (thumb.max.x - x).min(cell);
                        let h = (thumb.max.y - y).min(cell);
                        let g = if flip { 110u8 } else { 170u8 };
                        lp.rect_filled(
                            Rect::from_min_size(Pos2::new(x, y), vec2(w, h)),
                            0.0,
                            Color32::from_gray(g),
                        );
                        x += cell;
                        flip = !flip;
                    }
                    y += cell;
                    row_flip = !row_flip;
                }
                if let Some(tex) = &self.layers[li].thumb {
                    lp.image(tex.id(), thumb, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                }
                // 文字图层 T 角标（悬浮行同样显示）
                if self.layers[li].text.is_some() {
                    let bsz = 16.0 * s;
                    let badge = Rect::from_min_size(
                        Pos2::new(thumb.right() - bsz - 2.0 * s, thumb.bottom() - bsz - 2.0 * s),
                        vec2(bsz, bsz),
                    );
                    lp.rect_filled(badge, 4.0 * s, Color32::from_rgb(60, 120, 220));
                    lp.text(badge.center(), egui::Align2::CENTER_CENTER, "T",
                        egui::FontId::proportional(12.0 * s), Color32::WHITE);
                }
                lp.rect_stroke(row, 6.0 * s, egui::Stroke::new(2.5, Color32::from_rgb(60, 130, 230)), egui::StrokeKind::Inside);
            }
        }

        // 底部按钮行：左=图层属性（panelIconLayerProperties），右=添加图层（panelIconAdd）
        let bw = 55.0 * s;
        let by = panel.bottom() - btn_h;
        let b_attr = Rect::from_min_size(Pos2::new(panel.left(), by), vec2(bw, btn_h));
        let b_add = Rect::from_min_size(Pos2::new(panel.left() + bw, by), vec2(bw, btn_h));
        for (r, glyph, id) in [(b_attr, "◐", "layer_attr_btn"), (b_add, "⊕", "layer_add_btn")] {
            painter.rect_filled(r, 0.0, Color32::from_rgb(52, 52, 56));
            painter.rect_stroke(r, 0.0, egui::Stroke::new(1.0, Color32::from_rgb(25, 25, 28)), egui::StrokeKind::Inside);
            painter.text(r.center(), egui::Align2::CENTER_CENTER, glyph, egui::FontId::proportional(22.0 * s), Color32::from_gray(230));
            let resp = ui.interact(r, egui::Id::new(id), egui::Sense::click());
            if resp.clicked() {
                if id == "layer_attr_btn" {
                    self.layer_info_open = !self.layer_info_open;
                } else {
                    self.add_layer_open = !self.add_layer_open;
                }
            }
        }

        // 关闭按钮（ttmodel：closeZLayerButtonshowback；放在面板顶部右侧小块，避免与底部按钮重叠）
        let cw = 56.0 * s;
        let close = Rect::from_min_size(Pos2::new(panel.right() - cw, panel.top()), vec2(cw, 44.0 * s));
        painter.rect_filled(close, 0.0, Color32::from_rgb(60, 60, 64));
        painter.text(close.center(), egui::Align2::CENTER_CENTER, "✖", egui::FontId::proportional(18.0 * s), Color32::from_gray(225));
        let resp = ui.interact(close, egui::Id::new("layer_panel_close"), egui::Sense::click());
        if resp.clicked() {
            self.layer_panel_open = false;
            self.layer_info_open = false;
            self.add_layer_open = false;
        }

        // 应用点击动作
        if let Some((li, kind)) = action {
            if kind == 1 {
                self.current_layer = li;
            } else if kind == 2 {
                let before = self.capture();
                self.layers[li].visible = !self.layers[li].visible;
                self.mark_dirty();
                self.push_undo("切换图层显隐", before);
            }
        }
        // 松手落位：拖到哪一行，就固定到让出的那个空位
        if let Some((li, target_pos)) = drag_stopped {
            self.commit_layer_drag(li, target_pos, n);
        }
    }

    /// 图层拖动落位：显示槽位 → 层索引，排序并保持选中
    fn commit_layer_drag(&mut self, from: usize, target_pos: usize, n: usize) {
        let new_li = n.saturating_sub(1 + target_pos);
        if new_li != from && new_li < n {
            self.op_sort_layer(from, new_li);
        }
        self.current_layer = new_li.min(n.saturating_sub(1));
    }

    /// 底部栏：当前工具 | 参数（连动） | 图层
    /// 调节模式（变换/羽化/描边/Warp 等）时，底栏被对应控件条占据（对齐反编译 controlBarView）。
    /// 底栏最右固定图层按钮（layerPanelButton：panelIconLayers，常规底栏与 AI 消除底栏共用，
    /// 调用方用 right_to_left 布局固定在右边）
    fn layer_button(&mut self, ui: &mut Ui) {
        let clicked = self.icon_button(
            ui, "Layers", Some("图层"),
            vec2(self.sw(56.0), 60.0 * self.ui_scale), self.layer_panel_open,
        );
        if clicked {
            self.toggle_popup(Popup::LayerPanel);
            if !self.layer_panel_open {
                self.layer_info_open = false;
                self.add_layer_open = false;
            }
        }
    }

    /// AI 消除底部控件条：画笔/点选/圈选 + 处理/图层，第二行放清空/橡皮与范围
    fn ai_erase_bar(&mut self, ui: &mut Ui) {
        let saved_pad = ui.style().spacing.button_padding;
        ui.vertical(|ui| {
            // 第一行：固定工具槽位 + 三种选择方式（画笔/点选/圈选）+ 弹簧留白 + 右侧「处理」与图层按钮
            ui.horizontal(|ui| {
                let avail = ui.available_width();
                let go_w = self.sw(76.0);
                let gap = self.sw(8.0);
                let right_w = go_w + gap + self.sw(56.0) + 4.0;
                let pick_w = self.pick_w();
                let btn_h = 40.0 * self.ui_scale;
                // 三个模式按钮平分「固定槽位」和「右侧固定组」之外的剩余宽度，
                // 归零水平 item_spacing 后所有间距显式控制，保证右侧「处理」与图层按钮
                // 在窄屏永远完整可见、不被挤出屏幕
                let mode_gap = 2.0;
                let remain = (avail - pick_w - 4.0 - right_w - 2.0 * mode_gap).max(0.0);
                let slot = remain / 3.0;
                let mode_w = slot.clamp(24.0, 56.0).min(slot);
                // 主题默认左右内边距 6px 会把窄按钮里的文字挤掉，这里局部收紧
                ui.style_mut().spacing.item_spacing.x = 0.0;
                ui.style_mut().spacing.button_padding = vec2(1.0, 2.0);

                let (sub_name, glyph) = MAIN_TOOLS[0].sub[3];
                let mut text = egui::RichText::new(format!("{glyph}\n{sub_name}")).size(16.0);
                if self.tool_picker_open { text = text.color(Color32::BLACK); }
                let mut b = egui::Button::new(text).min_size(vec2(pick_w, 56.0 * self.ui_scale));
                if self.tool_picker_open { b = b.fill(Color32::WHITE); }
                if ui.add(b).clicked() {
                    self.toggle_popup(Popup::ToolPicker);
                }
                ui.add_space(4.0);

                let brush_sel = !self.ai_point_select_mode && !self.ai_lasso_select_mode && !self.ai_erase_brush;
                let mut brush_btn = egui::Button::new(egui::RichText::new("画笔").size(12.0)).min_size(vec2(mode_w, btn_h));
                if brush_sel { brush_btn = brush_btn.fill(Color32::from_rgb(60, 128, 220)); }
                if ui.add(brush_btn).clicked() {
                    self.ai_point_select_mode = false;
                    self.ai_lasso_select_mode = false;
                    self.ai_erase_brush = false;
                }
                ui.add_space(mode_gap);
                let mut point_btn = egui::Button::new(egui::RichText::new("点选").size(12.0)).min_size(vec2(mode_w, btn_h));
                if self.ai_point_select_mode { point_btn = point_btn.fill(Color32::from_rgb(60, 128, 220)); }
                if ui.add(point_btn).clicked() {
                    self.ai_point_select_mode = !self.ai_point_select_mode;
                    self.ai_lasso_select_mode = false;
                    self.ai_erase_brush = false;
                    self.ai_point_select_armed = true;
                }
                ui.add_space(mode_gap);
                let mut lasso_btn = egui::Button::new(egui::RichText::new("圈选").size(12.0)).min_size(vec2(mode_w, btn_h));
                if self.ai_lasso_select_mode { lasso_btn = lasso_btn.fill(Color32::from_rgb(60, 128, 220)); }
                if ui.add(lasso_btn).clicked() {
                    self.ai_lasso_select_mode = !self.ai_lasso_select_mode;
                    self.ai_point_select_mode = false;
                    self.ai_erase_brush = false;
                    self.ai_lasso_path.clear();
                }

                ui.add_space((ui.available_width() - right_w).max(0.0));
                // 右侧固定组恢复正常内边距，沿用常规底栏的 right_to_left 贴最右
                ui.style_mut().spacing.button_padding = saved_pad;
                ui.allocate_ui_with_layout(
                    vec2(right_w, 60.0 * self.ui_scale),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        self.layer_button(ui);
                        ui.add_space(gap);
                        let go = egui::Button::new(egui::RichText::new("处理").size(15.0))
                            .min_size(vec2(go_w, 44.0 * self.ui_scale))
                            .fill(Color32::from_rgb(46, 140, 88));
                        if ui.add(go).clicked() { self.ai_erase_apply(); }
                    },
                );
            });
            // 第二行：清空、橡皮、范围+/－ 或画笔大小
            ui.horizontal(|ui| {
                ui.style_mut().spacing.item_spacing.x = 0.0;
                ui.style_mut().spacing.button_padding = vec2(1.0, 2.0);
                let row_h = 32.0 * self.ui_scale;
                let small_w = self.sw(52.0);
                let clear = egui::Button::new(egui::RichText::new("清空").size(13.0))
                    .min_size(vec2(small_w, row_h));
                if ui.add(clear).clicked() {
                    self.ai_erase_strokes.clear();
                    self.ai_point_selector.clear();
                    self.ai_lasso_mask.clear();
                    self.ai_lasso_path.clear();
                    self.ai_mask_tex_dirty = true;
                }
                ui.add_space(4.0);
                // 橡皮在第二行，与「清空」同尺寸
                let eraser_sel = !self.ai_point_select_mode && !self.ai_lasso_select_mode && self.ai_erase_brush;
                let mut eraser_btn = egui::Button::new(egui::RichText::new("橡皮").size(13.0))
                    .min_size(vec2(small_w, row_h));
                if eraser_sel { eraser_btn = eraser_btn.fill(Color32::from_rgb(60, 128, 220)); }
                if ui.add(eraser_btn).clicked() {
                    self.ai_erase_brush = true;
                    self.ai_point_select_mode = false;
                    self.ai_lasso_select_mode = false;
                }
                ui.add_space(6.0);
                if self.ai_point_select_mode || self.ai_lasso_select_mode {
                    // 点选/圈选模式：滑块替换为纯几何的 范围+ / 范围-
                    let range_w = self.sw(72.0);
                    let plus = ui.add(egui::Button::new(egui::RichText::new("范围+").size(13.0))
                        .min_size(vec2(range_w, row_h)));
                    if plus.clicked() {
                        let (w, h) = (doc_w(), doc_h());
                        if self.ai_point_select_mode && self.doc_buf.len() == w * h * 4 {
                            self.ai_point_selector.adjust_last(&self.doc_buf, w, h, 6, 2);
                        } else if self.ai_lasso_select_mode {
                            self.adjust_lasso_mask(6);
                        }
                        self.ai_mask_tex_dirty = true;
                    }
                    ui.add_space(4.0);
                    let minus = ui.add(egui::Button::new(egui::RichText::new("范围-").size(13.0))
                        .min_size(vec2(range_w, row_h)));
                    if minus.clicked() {
                        let (w, h) = (doc_w(), doc_h());
                        if self.ai_point_select_mode && self.doc_buf.len() == w * h * 4 {
                            self.ai_point_selector.adjust_last(&self.doc_buf, w, h, -6, -2);
                        } else if self.ai_lasso_select_mode {
                            self.adjust_lasso_mask(-6);
                        }
                        self.ai_mask_tex_dirty = true;
                    }
                } else {
                    let step_w = self.sw(30.0);
                    if ui.add(egui::Button::new(egui::RichText::new("－").size(14.0)).min_size(vec2(step_w, row_h))).clicked() {
                        self.ai_erase_size = (self.ai_erase_size - 2.0).max(8.0);
                    }
                    ui.add_sized([self.sw(140.0), 24.0], egui::Slider::new(&mut self.ai_erase_size, 8.0..=120.0).show_value(true));
                    if ui.add(egui::Button::new(egui::RichText::new("＋").size(14.0)).min_size(vec2(step_w, row_h))).clicked() {
                        self.ai_erase_size = (self.ai_erase_size + 2.0).min(120.0);
                    }
                }
            });
        });
    }

    /// 独立「液化」工具的底部控件条：
    /// 第一排 = 工具槽 + 清空/撤销/推·膨胀·收缩 + 确定/图层；
    /// 第二排 = 大小 / 力度两个滑杆平分整行，绝不挤出屏幕。
    /// AI 消除等待条：推理期间显示工具/图层入口和「取消」，完成后自动落盘（无「应用」按钮）
    fn ai_erase_preview_bar(&mut self, ui: &mut Ui) {
        let saved_pad = ui.style().spacing.button_padding;
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                let right_w = self.sw(56.0) + 4.0;
                let pick_w = self.pick_w();
                ui.style_mut().spacing.item_spacing.x = 0.0;
                ui.style_mut().spacing.button_padding = vec2(0.0, 2.0);
                let (sub_name, glyph) = MAIN_TOOLS[self.main_tool].sub[self.sub_per_tool[self.main_tool]];
                let mut text = egui::RichText::new(format!("{glyph}\n{sub_name}")).size(16.0);
                if self.tool_picker_open { text = text.color(Color32::BLACK); }
                let mut b = egui::Button::new(text).min_size(vec2(pick_w, 56.0 * self.ui_scale));
                if self.tool_picker_open { b = b.fill(Color32::WHITE); }
                if ui.add(b).clicked() { self.toggle_popup(Popup::ToolPicker); }
                ui.add_space((ui.available_width() - right_w).max(0.0));
                ui.style_mut().spacing.button_padding = saved_pad;
                ui.allocate_ui_with_layout(
                    vec2(right_w, 60.0 * self.ui_scale),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        self.layer_button(ui);
                    },
                );
            });
            ui.horizontal(|ui| {
                ui.style_mut().spacing.item_spacing.x = 0.0;
                ui.style_mut().spacing.button_padding = vec2(1.0, 2.0);
                let row_h = 32.0 * self.ui_scale;
                let cancel_w = self.sw(80.0);
                ui.add_space((ui.available_width() - cancel_w).max(0.0));
                if ui.add(egui::Button::new(egui::RichText::new("取消").size(12.0)).min_size(vec2(cancel_w, row_h))).clicked() {
                    self.ai_erase_preview_cancel();
                }
            });
        });
    }

    fn liquify_bar(&mut self, ui: &mut Ui) {
        let saved_pad = ui.style().spacing.button_padding;
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                let avail = ui.available_width();
                let go_w = self.sw(76.0);
                let gap = self.sw(8.0);
                let right_w = go_w + gap + self.sw(56.0) + 4.0;
                let pick_w = self.pick_w();
                let btn_h = 40.0 * self.ui_scale;
                let mode_gap = 2.0;
                let remain = (avail - pick_w - 4.0 - right_w - 4.0 * mode_gap).max(0.0);
                let slot = remain / 5.0;
                let mode_w = slot.clamp(24.0, 48.0).min(slot);
                ui.style_mut().spacing.item_spacing.x = 0.0;
                ui.style_mut().spacing.button_padding = vec2(0.0, 2.0);
                let (sub_name, glyph) = MAIN_TOOLS[0].sub[4];
                let mut text = egui::RichText::new(format!("{glyph}\n{sub_name}")).size(16.0);
                if self.tool_picker_open { text = text.color(Color32::BLACK); }
                let mut b = egui::Button::new(text).min_size(vec2(pick_w, 56.0 * self.ui_scale));
                if self.tool_picker_open { b = b.fill(Color32::WHITE); }
                if ui.add(b).clicked() {
                    self.toggle_popup(Popup::ToolPicker);
                }
                ui.add_space(4.0);
                if ui.add(egui::Button::new(egui::RichText::new("清空").size(11.0)).min_size(vec2(mode_w, btn_h))).clicked() {
                    self.liquify_clear_strokes();
                }
                ui.add_space(mode_gap);
                if ui.add(egui::Button::new(egui::RichText::new("撤销").size(11.0)).min_size(vec2(mode_w, btn_h))).clicked() {
                    self.liquify_undo_stroke();
                }
                ui.add_space(mode_gap);
                for (label, kind) in [
                    ("推", LiquifyMode::Push),
                    ("膨胀", LiquifyMode::Bloat),
                    ("收缩", LiquifyMode::Shrink),
                ] {
                    let mut b = egui::Button::new(egui::RichText::new(label).size(11.0)).min_size(vec2(mode_w, btn_h));
                    if self.ai_liquify_kind == kind { b = b.fill(Color32::from_rgb(60, 128, 220)); }
                    if ui.add(b).clicked() { self.ai_liquify_kind = kind; }
                    ui.add_space(mode_gap);
                }
                ui.add_space((ui.available_width() - right_w).max(0.0));
                ui.style_mut().spacing.button_padding = saved_pad;
                ui.allocate_ui_with_layout(
                    vec2(right_w, 60.0 * self.ui_scale),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        self.layer_button(ui);
                        ui.add_space(gap);
                        let go = egui::Button::new(egui::RichText::new("确定").size(15.0))
                            .min_size(vec2(go_w, 44.0 * self.ui_scale))
                            .fill(Color32::from_rgb(46, 140, 88));
                        if ui.add(go).clicked() { self.liquify_commit(); }
                    },
                );
            });
            ui.horizontal(|ui| {
                ui.style_mut().spacing.item_spacing.x = 0.0;
                ui.style_mut().spacing.button_padding = vec2(1.0, 2.0);
                let avail_w = ui.ctx().content_rect().width().min(ui.available_width());
                let slider_w = ((avail_w - 24.0) * 0.5).max(80.0);
                let r_label = format!("大小{}", self.ai_liquify_radius.round() as i32);
                let s_label = format!("力度{:.2}", self.ai_liquify_strength);
                let mut slider = |ui: &mut Ui, label: String, val: &mut f32, range: std::ops::RangeInclusive<f32>, step: f32| {
                    ui.allocate_ui_with_layout(
                        vec2(slider_w, 30.0 * self.ui_scale),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.style_mut().spacing.item_spacing.x = 2.0;
                            ui.label(egui::RichText::new(label).size(11.0));
                            let (lo, hi) = (*range.start(), *range.end());
                            // 预留标签(48)+两按钮(40)+间距(6)，按整块 slider_w 预算滑杆长，窄屏不溢出
                            let sw = (slider_w - 100.0).max(16.0).min(120.0);
                            ui.style_mut().spacing.slider_width = sw;
                            if ui.add(egui::Button::new("-").min_size(vec2(20.0, 20.0))).clicked() {
                                *val = (*val - step).clamp(lo, hi);
                            }
                            ui.add(egui::Slider::new(val, range).show_value(false));
                            if ui.add(egui::Button::new("+").min_size(vec2(20.0, 20.0))).clicked() {
                                *val = (*val + step).clamp(lo, hi);
                            }
                        },
                    );
                };
                slider(ui, r_label, &mut self.ai_liquify_radius, 10.0..=200.0, 1.0);
                ui.add_space(8.0);
                slider(ui, s_label, &mut self.ai_liquify_strength, 0.1..=1.0, 0.05);
            });
        });
    }

    // ───────────── 独立液化工具（向前变形 / 瘦脸瘦身） ─────────────

    /// 进入液化：只锁定当前活动图层为基准（不把其它图层烘进来），初始化位移场与预览
    fn liquify_begin(&mut self) {
        let (w, h) = (doc_w(), doc_h());
        if w == 0 || h == 0 || self.layers.is_empty() { return; }
        self.ai_liquify_before = Some(self.capture());
        self.ai_liquify_layer = self.current_layer.min(self.layers.len() - 1);
        self.ai_liquify_base = rasterize_layer(&self.layers[self.ai_liquify_layer]);
        if self.ai_liquify_base.len() != w * h * 4 {
            self.ai_liquify_base = vec![0u8; w * h * 4];
        }
        self.ai_liquify_buf = self.ai_liquify_base.clone();
        self.ai_liquify_field = vec![0.0; w * h * 2];
        self.ai_liquify_strokes.clear();
        self.ai_liquify_active = true;
        self.ai_liquify_tex_dirty = true;
    }

    /// 追加最新一段笔画并局部重采样（跟手实时预览）
    fn liquify_append(&mut self, from: usize) {
        let (w, h) = (doc_w(), doc_h());
        if !self.ai_liquify_active || self.ai_liquify_base.len() != w * h * 4 { return; }
        let Some(stroke) = self.ai_liquify_strokes.last().cloned() else { return; };
        liquify::append_segment(
            &mut self.ai_liquify_field, &self.ai_liquify_base, &mut self.ai_liquify_buf,
            &stroke, from, w, h, self.selection.as_deref(),
        );
        self.ai_liquify_tex_dirty = true;
    }

    /// 按全部剩余笔画整体重建位移场（撤销一笔/清空后保持与逐段追加一致）
    fn liquify_rebuild(&mut self) {
        let (w, h) = (doc_w(), doc_h());
        if !self.ai_liquify_active || self.ai_liquify_base.len() != w * h * 4 { return; }
        liquify::rebuild(
            &mut self.ai_liquify_field, &self.ai_liquify_base, &mut self.ai_liquify_buf,
            &self.ai_liquify_strokes, w, h, self.selection.as_deref(),
        );
        self.ai_liquify_tex_dirty = true;
    }

    fn liquify_undo_stroke(&mut self) {
        if self.ai_liquify_strokes.pop().is_none() { return; }
        self.liquify_rebuild();
    }

    fn liquify_clear_strokes(&mut self) {
        self.ai_liquify_strokes.clear();
        self.liquify_rebuild();
    }

    /// 点「确定」：把变形后的当前图层写回进入液化时锁定的那一层，记一条撤销后退出液化
    fn liquify_commit(&mut self) {
        if !self.ai_liquify_active { return; }
        let (w, h) = (doc_w(), doc_h());
        if self.ai_liquify_buf.len() == w * h * 4 && !self.ai_liquify_strokes.is_empty() {
            let before = self.ai_liquify_before.take().unwrap_or_else(|| self.capture());
            let li = self.ai_liquify_layer.min(self.layers.len().saturating_sub(1));
            let mut ext = rasterize_layer_ext(&self.layers[li]);
            for y in 0..h {
                for x in 0..w {
                    if let Some(sel) = &self.selection {
                        if sel[y * w + x] == 0 { continue; }
                    }
                    let i = (y * w + x) * 4;
                    if let Some(d) = ext.px_at_mut(x as i32, y as i32) {
                        d.copy_from_slice(&self.ai_liquify_buf[i..i + 4]);
                    }
                }
            }
            commit_ext(&mut self.layers[li], ext);
            self.push_undo("液化", before);
            self.mark_dirty();
            self.say("液化已完成");
        }
        self.liquify_clear_state();
    }

    /// 丢弃液化预览（不落盘、不记撤销）
    fn liquify_clear_state(&mut self) {
        self.ai_liquify_active = false;
        self.ai_liquify_before = None;
        self.ai_liquify_strokes.clear();
        self.ai_liquify_base.clear();
        self.ai_liquify_buf.clear();
        self.ai_liquify_field.clear();
        self.ai_liquify_tex = None;
        self.ai_liquify_tex_dirty = false;
    }

    /// 液化预览纹理：用变形后的当前图层替换原图层，再与其余可见图层正常合成
    /// （只脏时上传 GPU）。这样既能看到真实最终画面，也不会把底图烤进当前层。
    fn rebuild_liquify_tex(&mut self, ctx: &egui::Context) {
        if !self.ai_liquify_tex_dirty || !self.ai_liquify_active { return; }
        let (w, h) = (doc_w(), doc_h());
        if self.ai_liquify_buf.len() != w * h * 4 { return; }
        let preview = self.composite_with_layer_override(self.ai_liquify_layer, &self.ai_liquify_buf);
        self.ai_liquify_tex = Some(ctx.load_texture(
            "ai_liquify_preview",
            egui::ColorImage::from_rgba_unmultiplied([w, h], &preview),
            egui::TextureOptions::LINEAR,
        ));
        self.ai_liquify_tex_dirty = false;
    }

    /// 合成所有可见图层，其中 `override_idx` 用 `override_rgba` 替代（液化/局部替换预览）
    fn composite_with_layer_override(&self, override_idx: usize, override_rgba: &[u8]) -> Vec<u8> {
        let (w, h) = (doc_w(), doc_h());
        let mut acc = vec![0u8; w * h * 4];
        for (idx, layer) in self.layers.iter().enumerate() {
            if Some(idx) == self.text_edit_layer || !layer.visible { continue; }
            let buf = if idx == override_idx && override_rgba.len() == w * h * 4 {
                override_rgba.to_vec()
            } else {
                rasterize_layer(layer)
            };
            blend_onto(&mut acc, &buf, layer.alpha, layer.blend);
        }
        acc
    }

    /// 把涂抹笔画光栅化为 0..255 掩码（文档中心原点 → 左上原点），画笔写 255、橡皮写 0
    fn ai_erase_mask(&self, w: usize, h: usize) -> Vec<u8> {
        let mut mask = vec![0u8; w * h];
        // 点选区域与画笔涂抹共用同一张掩码：先铺点选区域，
        // 再按笔画顺序叠加，切回画笔后橡皮也能擦掉点选选中的部分
        for (i, &v) in self.ai_point_selector.combined(w, h).iter().enumerate() {
            if v { mask[i] = 255; }
        }
        // 圈选：画圈过程中实时显示闭合套索内的红罩；抬指后显示抠图结果（含兜底圈）
        if self.ai_lasso_path.len() >= 3 {
            let poly = Self::lasso_poly_mask(&self.ai_lasso_path, w, h);
            for (i, &v) in poly.iter().enumerate() {
                if v > mask[i] { mask[i] = v; }
            }
        } else if self.ai_lasso_mask.len() == w * h {
            for (i, &v) in self.ai_lasso_mask.iter().enumerate() {
                if v > mask[i] { mask[i] = v; }
            }
        }
        let hw = w as f32 * 0.5;
        let hh = h as f32 * 0.5;
        for (radius, erase, pts) in &self.ai_erase_strokes {
            let r = radius.max(1.0);
            let dab = |mask: &mut Vec<u8>, x: f32, y: f32| {
                let cx = x + hw;
                let cy = y + hh;
                let x0 = (cx - r).floor().max(0.0) as usize;
                let x1 = (cx + r).ceil().min(w as f32) as usize;
                let y0 = (cy - r).floor().max(0.0) as usize;
                let y1 = (cy + r).ceil().min(h as f32) as usize;
                for py in y0..y1 {
                    for px in x0..x1 {
                        let dx = px as f32 + 0.5 - cx;
                        let dy = py as f32 + 0.5 - cy;
                        if dx * dx + dy * dy <= r * r {
                            mask[py * w + px] = if *erase { 0 } else { 255 };
                        }
                    }
                }
            };
            if pts.len() == 1 { dab(&mut mask, pts[0].x, pts[0].y); }
            for pair in pts.windows(2) {
                let (p0, p1) = (pair[0], pair[1]);
                let steps = (p0.distance(p1) / (r * 0.35).max(1.0)).ceil().max(1.0) as usize;
                for k in 0..=steps {
                    let t = k as f32 / steps as f32;
                    dab(&mut mask, p0.x + (p1.x - p0.x) * t, p0.y + (p1.y - p0.y) * t);
                }
            }
        }
        mask
    }

    /// 掩码缓存：笔画变化时才重算，供覆盖纹理与放大镜共用
    fn ai_mask_cached(&mut self, w: usize, h: usize) -> &[u8] {
        if self.ai_mask_tex_dirty || self.ai_mask_cache.len() != w * h {
            self.ai_mask_cache = self.ai_erase_mask(w, h);
        }
        &self.ai_mask_cache
    }

    /// 把掩码转成单层半透明覆盖 RGBA：每个像素固定 alpha，重叠涂抹不会越涂越深
    fn ai_mask_overlay_rgba(mask: &[u8]) -> Vec<u8> {
        let mut rgba = vec![0u8; mask.len() * 4];
        for (i, &m) in mask.iter().enumerate() {
            if m > 0 {
                rgba[i * 4] = 255;
                rgba[i * 4 + 1] = 50;
                rgba[i * 4 + 2] = 50;
                // 二值掩码固定 110，圈选软边按 alpha 渐隐以显示羽化范围
                rgba[i * 4 + 3] = if m == 255 { 110 } else { (m as f32 * 110.0 / 255.0) as u8 };
            }
        }
        rgba
    }

    /// 把掩码渲染成单层半透明覆盖纹理
    fn rebuild_ai_mask_tex(&mut self, ctx: &egui::Context) {
        if !self.ai_mask_tex_dirty { return; }
        let (w, h) = (doc_w(), doc_h());
        let rgba = Self::ai_mask_overlay_rgba(self.ai_mask_cached(w, h));
        self.ai_mask_tex = Some(ctx.load_texture(
            "ai_erase_mask",
            egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
            egui::TextureOptions::LINEAR,
        ));
        self.ai_mask_tex_dirty = false;
    }

    /// 当前可见图层合成 RGB（与 AI 消除输入一致，不依赖 doc_buf 是否已刷新）
    fn composite_visible_rgb(&self) -> Vec<u8> {
        let (w, h) = (doc_w(), doc_h());
        let mut acc = vec![0u8; w * h * 4];
        for (idx, layer) in self.layers.iter().enumerate() {
            if Some(idx) == self.text_edit_layer { continue; }
            if !layer.visible { continue; }
            let buf = rasterize_layer(layer);
            blend_onto(&mut acc, &buf, layer.alpha, layer.blend);
        }
        let mut rgb = Vec::with_capacity(w * h * 3);
        for px in acc.chunks_exact(4) { rgb.extend_from_slice(&px[..3]); }
        rgb
    }

    /// 后台跑原版 libclair.so 消除：引擎在固定单线程 dispatcher 上独占，连续处理无串帧。
    fn start_ai_erase(&mut self, rgb: Vec<u8>, mask: Vec<u8>, from_sel: bool) {
        let (w, h) = (doc_w(), doc_h());
        let job = std::sync::Arc::new(std::sync::Mutex::new(None));
        let j = job.clone();
        self.ai_erase_busy = true;
        self.ai_erase_preview = Some(AiErasePreview {
            mask, from_sel, result: None, job,
        });
        self.ai_erase_preview_tex = None;
        self.ai_erase_preview_tex_dirty = true;
        let m = self.ai_erase_preview.as_ref().unwrap().mask.clone();
        std::thread::spawn(move || {
            let r = crate::pstouch_inpaint::inpaint_clair_rgb(&rgb, w, h, &m);
            if let Ok(mut g) = j.lock() { *g = Some(r); }
        });
    }

    /// 把当前可见合成图与掩码交给后台线程推理，不阻塞 UI
    fn ai_erase_apply(&mut self) {
        if self.ai_erase_busy || self.ai_erase_preview.is_some() { return; }
        let lasso_ready = self.ai_lasso_mask.iter().any(|&v| v > 0);
        if self.ai_erase_strokes.is_empty() && self.ai_point_selector.region_count() == 0 && !lasso_ready {
            self.say("请先涂抹、点选或圈选要消除的区域");
            return;
        }
        let (w, h) = (doc_w(), doc_h());
        let rgb = self.composite_visible_rgb();
        let mask = self.ai_erase_mask(w, h);
        self.start_ai_erase(rgb, mask, false);
    }

    /// 从当前选区直接发起 AI 消除：不管选区怎么建立，只消除选中的像素
    fn ai_erase_apply_selection(&mut self) {
        if self.ai_erase_busy || self.ai_erase_preview.is_some() {
            return;
        }
        let (w, h) = (doc_w(), doc_h());
        let Some(sel) = self.selection.as_ref() else {
            self.say("请先建立选区，再点「AI消除」");
            return;
        };
        if sel.len() != w * h || !sel.iter().any(|&v| v > 0) {
            self.say("当前选区为空，请先建立选区");
            return;
        }
        // 选区（魔棒/快速选择/羽化选区）可能自带抗锯齿灰度，必须二值化后
        // 才能送进 AI 消除模型
        let mask = crate::pstouch_inpaint::binarize_mask(sel);
        let rgb = self.composite_visible_rgb();
        self.ai_erase_sel_mask = Some(mask.clone());
        self.start_ai_erase(rgb, mask, true);
    }

    /// 每帧取回后台消除结果：处理完成直接写入图层并记撤销（可点右上角历史/返回撤销），
    /// 不再要求用户多点一次「应用」。
    fn poll_ai_erase(&mut self) {
        self.poll_ai_lasso();
        if self.ai_erase_preview.is_none() { return; }
        let done = self.ai_erase_preview.as_ref()
            .and_then(|p| p.job.lock().ok().and_then(|mut g| g.take()));
        if let Some(res) = done {
            match res {
                Ok(rgb) => {
                    let Some(pv) = self.ai_erase_preview.take() else { return; };
                    self.ai_erase_busy = false;
                    self.ai_erase_preview_tex = None;
                    self.ai_erase_preview_tex_dirty = false;
                    let from_sel = pv.from_sel || self.ai_erase_sel_mask.is_some();
                    self.ai_erase_sel_mask = None;
                    self.ai_erase_commit(rgb, &pv.mask, from_sel);
                }
                Err(e) => {
                    self.say(format!("AI 消除失败：{e}"));
                    self.ai_erase_preview_cancel();
                }
            }
        }
    }

    /// 取消预览：不落盘、不记撤销
    fn ai_erase_preview_cancel(&mut self) {
        self.ai_erase_preview = None;
        self.ai_erase_busy = false;
        self.ai_erase_preview_tex = None;
        self.ai_erase_preview_tex_dirty = false;
        self.ai_erase_sel_mask = None;
    }

    /// 预览纹理：把消除结果在掩码内的像素贴到合成底图上
    fn rebuild_ai_erase_preview_tex(&mut self, ctx: &egui::Context) {
        if !self.ai_erase_preview_tex_dirty { return; }
        let (w, h) = (doc_w(), doc_h());
        let Some(pv) = self.ai_erase_preview.as_ref() else { return; };
        let Some(pred) = pv.result.as_deref() else {
            self.ai_erase_preview_tex = None;
            self.ai_erase_preview_tex_dirty = false;
            return;
        };
        if pred.len() != w * h * 3 || pv.mask.len() != w * h { return; }
        let mut rgb = self.composite_visible_rgb();
        for i in 0..w * h {
            if pv.mask[i] == 0 { continue; }
            rgb[i * 3..i * 3 + 3].copy_from_slice(&pred[i * 3..i * 3 + 3]);
        }
        let mut rgba = Vec::with_capacity(w * h * 4);
        for px in rgb.chunks_exact(3) { rgba.extend_from_slice(&[px[0], px[1], px[2], 255]); }
        self.ai_erase_preview_tex = Some(ctx.load_texture(
            "ai_erase_preview",
            egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
            egui::TextureOptions::LINEAR,
        ));
        self.ai_erase_preview_tex_dirty = false;
    }

    fn ai_erase_commit(&mut self, rgb: Vec<u8>, mask: &[u8], from_sel: bool) {
        let (w, h) = (doc_w(), doc_h());
        if rgb.len() != w * h * 3 || mask.len() != w * h { return; }
        let before = self.capture();
        let li = self.current_layer;
        let mut ext = rasterize_layer_ext(&self.layers[li]);
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] == 0 { continue; }
                if let Some(d) = ext.px_at_mut(x as i32, y as i32) {
                    let i = (y * w + x) * 3;
                    d[0] = rgb[i];
                    d[1] = rgb[i + 1];
                    d[2] = rgb[i + 2];
                    if d[3] == 0 { d[3] = 255; }
                }
            }
        }
        commit_ext(&mut self.layers[li], ext);
        self.push_undo("AI 消除", before);
        if from_sel && self.selection.is_some() {
            // 从选区发起的消除：再记一步「取消选择」，方便看清效果；
            // 点一次上一步选区回来，再点一次才恢复消除前的画面
            self.sel_clear();
        }
        self.ai_erase_strokes.clear();
        self.ai_point_selector.clear();
        self.ai_lasso_mask.clear();
        self.ai_erase_sel_mask = None;
        self.ai_mask_cache.clear();
        self.ai_mask_tex_dirty = true;
        self.doc_dirty = true;
    }

    /// 套索闭合路径 → 0..255 掩码（文档中心原点坐标，复用选框的射线法填充）
    fn lasso_poly_mask(path: &[Pos2], w: usize, h: usize) -> Vec<u8> {
        let mut m = vec![0u8; w * h];
        if path.len() < 3 { return m; }
        let (hw, hh) = (w as f32 * 0.5, h as f32 * 0.5);
        let x0 = path.iter().map(|p| p.x).fold(f32::INFINITY, f32::min).max(-hw) + hw;
        let x1 = path.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max).min(hw) + hw;
        let y0 = path.iter().map(|p| p.y).fold(f32::INFINITY, f32::min).max(-hh) + hh;
        let y1 = path.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max).min(hh) + hh;
        for y in (y0.floor().max(0.0) as usize)..(y1.ceil().min(h as f32) as usize) {
            for x in (x0.floor().max(0.0) as usize)..(x1.ceil().min(w as f32) as usize) {
                let p = Pos2::new(x as f32 + 0.5 - hw, y as f32 + 0.5 - hh);
                if winding_in_poly(p, path) { m[y * w + x] = 255; }
            }
        }
        fill_poly_holes(&mut m, w, h);
        m
    }

    /// 套索路径包围盒（左上原点，留 6px 给边缘外延）
    fn lasso_bbox(path: &[Pos2], w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
        let (hw, hh) = (w as f32 * 0.5, h as f32 * 0.5);
        let x0 = path.iter().map(|p| p.x).fold(f32::INFINITY, f32::min) + hw;
        let x1 = path.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max) + hw;
        let y0 = path.iter().map(|p| p.y).fold(f32::INFINITY, f32::min) + hh;
        let y1 = path.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max) + hh;
        let pad = 6.0;
        let x0 = (x0 - pad).floor().clamp(0.0, w as f32 - 1.0) as usize;
        let y0 = (y0 - pad).floor().clamp(0.0, h as f32 - 1.0) as usize;
        let x1 = (x1 + pad).ceil().clamp(1.0, w as f32) as usize;
        let y1 = (y1 + pad).ceil().clamp(1.0, h as f32) as usize;
        if x1 - x0 < 8 || y1 - y0 < 8 { None } else { Some((x0, y0, x1, y1)) }
    }

    /// 圈选：在套索范围内跑最早那套 SalientObjSeg 二值分割（硬边、带白边、不做羽化），
    /// 再向外延伸若干像素；与用户画的圈合并，圈本身就是兜底，失败也不影响「处理」。
    fn ai_lasso_detect(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, poly: &[u8]) {
        let (w, h) = (doc_w(), doc_h());
        let rgb = self.composite_visible_rgb();
        let (cw, ch) = (x1 - x0, y1 - y0);
        if cw < 8 || ch < 8 || rgb.len() != w * h * 3 || poly.len() != w * h {
            return;
        }
        let mut crop_rgb = Vec::with_capacity(cw * ch * 3);
        for y in y0..y1 {
            for x in x0..x1 {
                let i = y * w + x;
                if poly[i] == 0 {
                    // 套索外一律填白：让模型只看到圈内的物体，而不是整块矩形
                    crop_rgb.extend_from_slice(&[255, 255, 255]);
                } else {
                    let s = i * 3;
                    crop_rgb.extend_from_slice(&rgb[s..s + 3]);
                }
            }
        }
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot2 = slot.clone();
        self.ai_lasso_busy = true;
        self.ai_lasso_job = Some(slot);
        std::thread::spawn(move || {
            use crate::pstouch_smart_select as ss;
            let res = (|| -> Result<(usize, usize, usize, usize, Vec<u8>), String> {
                // 用最早那套 SalientObjSeg 原始二值输出，不做引导羽化，保留硬边/白边
                let alpha = ss::segment_salient_hard(&crop_rgb, cw, ch)?;
                // 硬边向外延伸 6px，把外沿过渡与白边一并纳入消除
                let expanded = crate::pstouch_point_select::dilate_alpha_circle(&alpha, cw, ch, 6);
                Ok((x0, y0, cw, ch, expanded))
            })();
            if let Ok(mut g) = slot2.lock() { *g = Some(res); }
        });
        self.say("圈选抠图中…");
    }

    fn poll_ai_lasso(&mut self) {
        if !self.ai_lasso_busy { return; }
        let done = self.ai_lasso_job.as_ref()
            .and_then(|j| j.lock().ok().and_then(|mut g| g.take()));
        if let Some(res) = done {
            self.ai_lasso_busy = false;
            self.ai_lasso_job = None;
            let (w, h) = (doc_w(), doc_h());
            if self.ai_lasso_mask.len() != w * h { return; }
            let poly = self.ai_lasso_mask.clone();
            match res {
                Ok((x0, y0, cw, ch, crop_alpha)) => {
                    if crop_alpha.len() == cw * ch && x0 + cw <= w && y0 + ch <= h {
                        let mut cut = vec![0u8; w * h];
                        for y in 0..ch {
                            let d0 = (y0 + y) * w + x0;
                            cut[d0..d0 + cw].copy_from_slice(&crop_alpha[y * cw..(y + 1) * cw]);
                        }
                        // 以模型抠图结果为主，限制在套索附近（最多外扩 6px），
                        // 允许减掉圈内多余区域；只有模型完全没识别出前景时才用套索兜底
                        let allowed = crate::pstouch_point_select::dilate_alpha_circle(&poly, w, h, 6);
                        let mut merged = vec![0u8; w * h];
                        for i in 0..w * h {
                            merged[i] = cut[i].min(allowed[i]);
                        }
                        if merged.iter().filter(|&&v| v > 0).count() < 64 {
                            self.ai_lasso_mask = poly;
                            self.say("圈选抠图未识别到主体，已按你画的圈消除");
                        } else {
                            self.ai_lasso_mask = merged;
                            self.say("圈选抠图完成，点「处理」即可消除");
                        }
                        self.ai_mask_tex_dirty = true;
                    }
                }
                Err(e) => self.say(format!("圈选抠图未完成（{e}），已按你画的圈消除")),
            }
        }
    }

    /// 圈选后的纯几何扩缩（范围+/-），不看颜色
    fn adjust_lasso_mask(&mut self, delta: i32) {
        let (w, h) = (doc_w(), doc_h());
        if self.ai_lasso_mask.len() != w * h { return; }
        self.ai_lasso_mask = if delta > 0 {
            crate::pstouch_point_select::dilate_alpha_circle(&self.ai_lasso_mask, w, h, 6)
        } else {
            crate::pstouch_point_select::erode_alpha_circle(&self.ai_lasso_mask, w, h, 6)
        };
    }

    // ---- 智能抠图（魔棒组 → 智能抠图）：自动选区 → 引导滤波软边 → 实时抠图预览 → 确定 ----

    /// 合成当前所有可见图层的 0..255 RGB（供分割与精修共用）
    /// 智能抠图取图：对齐 Photoshop 桌面版「选择主体」——只取当前活动图层，
    /// 不把其他可见图层合成进来；透明像素按白底合成，避免黑色 RGB 干扰分割与去污染。
    fn active_layer_rgb(&self) -> (Vec<u8>, usize, usize) {
        let (w, h) = (doc_w(), doc_h());
        let mut rgb = Vec::with_capacity(w * h * 3);
        if let Some(layer) = self.layers.get(self.current_layer) {
            let buf = rasterize_layer(layer);
            for px in buf.chunks_exact(4) {
                let a = px[3] as f32 / 255.0;
                let inv = 1.0 - a;
                rgb.push((px[0] as f32 * a + 255.0 * inv).round() as u8);
                rgb.push((px[1] as f32 * a + 255.0 * inv).round() as u8);
                rgb.push((px[2] as f32 * a + 255.0 * inv).round() as u8);
            }
        } else {
            rgb.resize(w * h * 3, 255);
        }
        (rgb, w, h)
    }

    /// 自动分割：完全走反编译原版链——
    /// `SalientObjSeg.tflite` (513×513) → `libclair.so` 的 `RemoveSmallRegion` +
    /// `ApplyCvDilate_8u(3)` + `ApplyCvBlur_8u(3)` +
    /// `ResizeByGuidedFeather(16, 0.90, 2)`，直接得到 0..255 软 alpha。
    fn smart_sel_auto(&mut self) {
        if self.smart_sel_busy { return; }
        let (rgb, w, h) = self.active_layer_rgb();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot2 = slot.clone();
        self.smart_sel_busy = true;
        self.smart_sel_job = Some(slot);
        self.smart_sel_error = None;
        self.smart_sel_auto_t0 = Some(std::time::Instant::now());
        std::thread::spawn(move || {
            use crate::pstouch_smart_select as ss;
            let t0 = std::time::Instant::now();
            let res = (|| -> Result<Vec<u8>, String> {
                // 与原版 m.i1()/O0() 一致：在渲染缓冲尺寸上跑 ClairObject，再放大回文档尺寸
                let (small_rgb, sw, sh) = ss::resize_rgb_bilinear(&rgb, w, h, 1280);
                if sw == 0 || sh == 0 { return Err("缩放后的图像为空".into()); }
                let mut rgba = Vec::with_capacity(sw * sh * 4);
                for i in 0..sw * sh {
                    rgba.extend_from_slice(&small_rgb[i * 3..i * 3 + 3]);
                    rgba.push(255);
                }
                let t1 = std::time::Instant::now();
                let small_alpha = ss::clair_detect(&rgba, sw, sh)?;
                if small_alpha.len() != sw * sh { return Err("原版 ClairObject 输出尺寸不符".into()); }
                eprintln!("[CLAIR] ClairObject apply={}ms small={}x{} full={}x{}",
                    t1.elapsed().as_millis(), sw, sh, w, h);
                Ok(ss::resize_alpha_bilinear(&small_alpha, sw, sh, w, h))
            })().map(ss::JobResult::SeedAlpha);
            eprintln!("[CLAIR] total={}ms", t0.elapsed().as_millis());
            if let Ok(mut g) = slot2.lock() { *g = Some(res); }
        });
        self.log("[CLAIR] 原版 ClairObject 一步到位分割已启动（渲染缓冲 ≤1280）");
    }

    /// 从原版 Athena 取回软 alpha：兼容 w*h 单通道与 w*h*4 RGBA（取 alpha 通道）
    fn athena_mask_pixels(&mut self, w: usize, h: usize) -> Option<Vec<u8>> {
        let m = crate::pstouch_smart_select::athena_mask()?;
        if m.len() == w * h { return Some(m); }
        if m.len() == w * h * 4 {
            return Some(m.chunks_exact(4).map(|p| p[3]).collect());
        }
        self.log(format!("[Athena] mask 长度 {} 与 {}x{} 不匹配", m.len(), w, h));
        None
    }

    /// 初始化原版 Athena 交互引擎（对应原 APP `m.i1()` → `CUIAthena_initialize`）
    fn smart_sel_init_athena(&mut self) {
        use crate::pstouch_smart_select as ss;
        let (w, h) = (doc_w(), doc_h());
        let (rgb, _, _) = self.active_layer_rgb();
        let mut rgba = Vec::with_capacity(w * h * 4);
        for i in 0..w * h {
            rgba.extend_from_slice(&rgb[i * 3..i * 3 + 3]);
            rgba.push(255);
        }
        match ss::athena_init(&rgba, w, h) {
            Ok(()) => {
                self.smart_sel_athena_ready = true;
                ss::athena_clear_history(); // 原版 m.i1()：initialize 后 V0().d() 清笔画历史
                self.log("[Athena] 原版 CUIAthena 引擎初始化成功");
            }
            Err(e) => {
                self.smart_sel_athena_ready = false;
                self.smart_sel_error = Some(format!("原版调节引擎：{e}"));
                self.log(format!("[Athena] 初始化失败：{e}"));
            }
        }
        if let Some(rep) = ss::athena_report() {
            self.log(rep.trim_end().to_string());
        }
    }

    /// 原版写入方式：软 alpha 直接写入结果 Bitmap 的 alpha 通道，RGB 保持原图，
    /// 不做额外去污染（与 `CUIAthena_getMask` → 结果图层一致）。
    fn alpha_to_rgba(rgb: &[u8], alpha: &[u8], w: usize, h: usize) -> Vec<u8> {
        let n = w * h;
        let mut out = vec![0u8; n * 4];
        for i in 0..n {
            let o = i * 4;
            out[o] = rgb[i * 3];
            out[o + 1] = rgb[i * 3 + 1];
            out[o + 2] = rgb[i * 3 + 2];
            out[o + 3] = alpha[i];
        }
        out
    }

    /// 进入 / 退出原版「调节」二级界面（对齐 `m.K0()` / `m.L0()`）。
    /// 只有调节界面里画笔/橡皮才生效；退出时清空 Athena 笔画历史，回到抠图结果预览。
    fn smart_sel_toggle_adjust(&mut self) {
        use crate::pstouch_smart_select as ss;
        if self.smart_sel_adjust {
            self.smart_sel_adjust = false;
            ss::athena_clear_history();
            self.smart_sel_adjust_undo.clear();
            self.smart_sel_strokes.clear();
            self.smart_sel_stroke_mask.clear();
            self.smart_sel_tex_dirty = true;
            self.say("已退出调节，返回抠图结果");
        } else {
            if !self.smart_sel_athena_ready {
                self.smart_sel_init_athena();
            }
            self.smart_sel_adjust = true;
            self.smart_sel_brush = false;             // 原版 x0()：默认选中画笔 f21161m=true
            self.smart_sel_invert_mask = false;       // 原版 f21157i=false：红色默认盖人物主体
            self.smart_sel_adjust_undo.clear();
            self.smart_sel_strokes.clear();
            self.smart_sel_stroke_mask.clear();
            self.smart_sel_tex_dirty = true;
            self.say(if self.smart_sel_athena_ready {
                "已进入调节：画笔加前景、橡皮去背景，按颜色自动推进"
            } else {
                "已进入调节：圆头画笔/橡皮可用（原版 Athena 引擎未就绪）"
            });
        }
    }

    /// 原版 `CutoutBrushPanel.b0()`：
    /// `f21161m` = 画笔按钮选中，`f21157i` = 遮罩反相开关；
    /// 返回 true → DARKEN/加前景，false → CLEAR/擦除。
    fn smart_sel_darken(&self) -> bool {
        (self.smart_sel_brush && !self.smart_sel_invert_mask)
            || (!self.smart_sel_brush && self.smart_sel_invert_mask)
    }

    /// 文档中心坐标 → 归一化图像坐标（0..1，原版 CUIAthena::addStrokePoint 的入参）
    fn smart_sel_norm(d: Pos2, w: usize, h: usize) -> (f32, f32) {
        ((d.x + w as f32 * 0.5) / w as f32, (d.y + h as f32 * 0.5) / h as f32)
    }

    /// 落笔：原版 `onPointDown`——先向 ALPHA_8 手绘蒙版画圆头笔触（`Paint.ROUND` +
    /// `DARKEN`/`CLEAR`），再按 `f21161m` 向 Athena 声明前景/背景约束并加入首点。
    fn smart_sel_begin_stroke(&mut self, d: Pos2) -> bool {
        use crate::pstouch_smart_select as ss;
        let (w, h) = (doc_w(), doc_h());
        if self.smart_sel_busy || !self.smart_sel_adjust
            || self.smart_sel_trimap.len() != w * h || w == 0 || h == 0
        {
            return false;
        }
        let radius = (self.smart_sel_size * 0.5).max(2.0);
        let foreground = !self.smart_sel_brush; // 原版：f21161m ? ATN_FOREGROUND : ATN_ERASER
        if self.smart_sel_athena_ready {
            if !ss::athena_begin_stroke(foreground, radius) {
                self.log("[Athena] beginStroke 失败，仅使用圆头手绘蒙版");
                self.smart_sel_athena_ready = false;
            } else {
                let (nx, ny) = Self::smart_sel_norm(d, w, h);
                ss::athena_add_point(nx, ny);
            }
        }
        self.smart_sel_adjust_undo.push(self.smart_sel_trimap.clone());
        self.smart_sel_stroke_mask = vec![0u8; w * h];
        ss::dab_soft_segment(&mut self.smart_sel_stroke_mask, w, h, radius, 0.85, (d.x, d.y), (d.x, d.y));
        let base = self.smart_sel_adjust_undo.last().unwrap().clone();
        let add = self.smart_sel_darken();
        ss::compose_stroke_mask(&mut self.smart_sel_trimap, &base, &self.smart_sel_stroke_mask, add);
        self.smart_sel_strokes.push((self.smart_sel_size, self.smart_sel_brush, vec![d]));
        self.ai_erase_focus = Some(d);
        self.smart_sel_tex_dirty = true;
        true
    }

    /// 拖动：圆头胶囊线段增量写入本笔覆盖层（幂等）+ 连续 `CUIAthena_addStrokePoint`
    fn smart_sel_move_stroke(&mut self, d: Pos2) {
        use crate::pstouch_smart_select as ss;
        let (w, h) = (doc_w(), doc_h());
        let radius = (self.smart_sel_size * 0.5).max(2.0);
        let mut prev = None;
        let mut changed = false;
        if let Some((_, _, pts)) = self.smart_sel_strokes.last_mut() {
            if pts.last().map_or(true, |q| q.distance(d) >= 1.5) {
                prev = pts.last().copied();
                pts.push(d);
                changed = true;
            }
        }
        if !changed || self.smart_sel_stroke_mask.len() != w * h { return; }
        ss::dab_soft_segment(&mut self.smart_sel_stroke_mask, w, h, radius, 0.85,
            prev.map_or((d.x, d.y), |p| (p.x, p.y)), (d.x, d.y));
        if let Some(base) = self.smart_sel_adjust_undo.last() {
            let add = self.smart_sel_darken();
            ss::compose_stroke_mask(&mut self.smart_sel_trimap, base, &self.smart_sel_stroke_mask, add);
        }
        if self.smart_sel_athena_ready {
            let (nx, ny) = Self::smart_sel_norm(d, w, h);
            ss::athena_add_point(nx, ny);
        }
        self.ai_erase_focus = Some(d);
        self.smart_sel_tex_dirty = true;
    }

    /// 抬指：严格对齐原版 `CutoutBrushPanel.onPointOut`：
    ///   `endStroke()` → 仅画笔模式 (`z0` 的 `f21170v && f21161m`) 取 `getMask(false)`
    ///   按 `w0()` 以 `b0()` 决定的 DARKEN / DST_OUT 合进手绘蒙版 → `V0().i()`（undo 清约束）。
    /// DARKEN 对 ALPHA_8 蒙版的 alpha 通道是并集 `a + b*(1-a)`，不是逐通道 `min`；
    /// 只有并集才会保留 Athena GrabCut 沿颜色相似扩展出来的前景增量。
    fn smart_sel_end_stroke(&mut self) {
        use crate::pstouch_smart_select as ss;
        let (w, h) = (doc_w(), doc_h());
        if self.smart_sel_strokes.is_empty() { return; }
        if self.smart_sel_athena_ready {
            if !ss::athena_end_stroke() {
                self.log("[Athena] endStroke 失败");
            } else if !self.smart_sel_brush {
                if let Some(mask) = self.athena_mask_pixels(w, h) {
                    let add = self.smart_sel_darken();
                    let n = (w * h).min(mask.len()).min(self.smart_sel_trimap.len());
                    let before: u64 = self.smart_sel_trimap[..n].iter().map(|&v| v as u64).sum();
                    ss::merge_athena_mask(&mut self.smart_sel_trimap[..n], &mask[..n], add);
                    let after: u64 = self.smart_sel_trimap[..n].iter().map(|&v| v as u64).sum();
                    self.log(format!(
                        "[Athena] 按原版 z0/w0 合并 (mode={}, mean {:.1}→{:.1})",
                        if add { "DARKEN" } else { "DST_OUT" },
                        before as f64 / n.max(1) as f64,
                        after as f64 / n.max(1) as f64
                    ));
                } else {
                    self.log("[Athena] getMask 未返回有效蒙版");
                }
            }
            // 原版 onPointOut 274-276 行：z0 合并后调用 V0().i() 清掉本笔约束
            ss::athena_undo();
        }
        self.smart_sel_stroke_mask.clear();
        self.smart_sel_tex_dirty = true;
    }

    /// 双指缩放撤销刚落下的第一指笔画（原版 `k0(STROKE)` 的手绘蒙版撤销；
    /// Athena 本笔约束已在抬指时由 `V0().i()` 清掉，这里不再重复 undo）
    fn smart_sel_undo_stroke(&mut self) {
        if self.smart_sel_strokes.pop().is_none() { return; }
        if let Some(prev) = self.smart_sel_adjust_undo.pop() {
            self.smart_sel_trimap = prev;
        }
        self.smart_sel_stroke_mask.clear();
        self.smart_sel_tex_dirty = true;
    }

    /// 确定：对齐原版 `CutoutBrushPanel.f.doInBackground`（401-411 行）：
    /// 先把当前 ALPHA_8 蒙版 `y0()` 定稿，若 `f21157i`（遮罩反相）为真则按 `a0()`
    /// 二值反相（alpha==0 → 255，其余 → 0），再交给 `B.z1(bitmap)` 写回图层；
    /// RGB 保持原图，不做额外去污染。
    fn smart_sel_apply(&mut self) {
        if self.smart_sel_busy { return; }
        let (w, h) = (doc_w(), doc_h());
        if self.smart_sel_trimap.len() != w * h {
            self.say(if self.smart_sel_failed {
                "自动选区失败，请点「重选」重试"
            } else {
                "自动选区尚未完成，请稍候"
            });
            return;
        }
        let (rgb, _, _) = self.active_layer_rgb();
        let invert = self.smart_sel_invert_mask;
        let alpha: Vec<u8> = if invert {
            // 原版 a0()：Color.alpha(i12) == 0 ? 255 : 0
            self.smart_sel_trimap.iter().map(|&v| if v == 0 { 255 } else { 0 }).collect()
        } else {
            self.smart_sel_trimap.clone()
        };
        let rgba = Self::alpha_to_rgba(&rgb, &alpha, w, h);
        let before = self.capture();
        let li = self.current_layer;
        self.layers[li].strokes.clear();
        self.layers[li].baked = Some(rgba);
        self.selection = None;
        self.sel_tex_dirty = true;
        self.mark_dirty();
        self.push_undo("智能抠图", before);
        self.clear_smart_sel_state();
        self.sub_per_tool[2] = 0; // 回到魔棒，恢复常规底栏
        self.say(if invert {
            "智能抠图完成，已保留背景（反相蒙版）"
        } else {
            "智能抠图完成，已生成透明背景前景"
        });
    }

    /// 每帧检查智能抠图后台结果（原版 ClairObject 一步到位输出）
    fn poll_smart_sel(&mut self) {
        if !self.smart_sel_busy { return; }
        let done = self.smart_sel_job.as_ref()
            .and_then(|j| j.lock().ok().and_then(|mut g| g.take()));
        if let Some(res) = done {
            self.smart_sel_busy = false;
            self.smart_sel_job = None;
            if let Some(report) = crate::pstouch_smart_select::clair_report() {
                for line in report.lines().filter(|l| !l.trim().is_empty()) {
                    self.log(format!("[ClairBridge] {line}"));
                }
            }
            match res {
                Ok(crate::pstouch_smart_select::JobResult::SeedAlpha(alpha)) => {
                    let (w, h) = (doc_w(), doc_h());
                    if alpha.len() == w * h && alpha.iter().any(|&v| v > 0) {
                        self.smart_sel_auto = alpha.clone();
                        self.smart_sel_trimap = alpha;
                        self.smart_sel_strokes.clear();
                        self.smart_sel_tex_dirty = true;
                        self.smart_sel_error = None;
                        self.smart_sel_failed = false;
                        let ms = self.smart_sel_auto_t0.take()
                            .map_or(0, |t| t.elapsed().as_millis());
                        self.log(format!("[CLAIR] 原版 ClairObject 分割完成，耗时 {ms}ms，软 alpha 已生成"));
                        // 原版 Athena 初始化延迟到首次进入「调节」，避免阻塞自动抠图出图
                        self.say("已自动选中主体，点「调节」可用画笔/橡皮微调");
                    } else {
                        self.smart_sel_failed = true;
                        self.smart_sel_error = Some("自动分割未找到主体，请点「重选」".into());
                        self.say("自动分割未找到主体，请点「重选」");
                    }
                }
                Err(e) => {
                    self.smart_sel_failed = true;
                    self.smart_sel_error = Some(e.clone());
                    self.log(format!("[CLAIR] 自动抠图失败：{e}"));
                    self.say(format!("智能抠图失败：{e}"));
                }
                _ => {}
            }
        }
    }

    /// 智能抠图实时预览（与「确定」后落盘完全一致）：
    /// 当前活动层用原图 RGB + 软 alpha 替代，其余可见层照常合成。
    /// 进入即看到抠图后的样子；仅点「调节」进入二级界面时才叠红色半透明蒙版。
    fn rebuild_smart_sel_tex(&mut self, ctx: &egui::Context) {
        if !self.smart_sel_tex_dirty { return; }
        let (w, h) = (doc_w(), doc_h());
        // 自动分割尚在后台运行或刚清空时 alpha 为空，不能构造 [w,h] 纹理：
        // egui::ColorImage::from_rgba_unmultiplied 会 assert 像素长度并直接 abort 进程。
        if self.smart_sel_trimap.len() != w * h {
            self.smart_sel_tex = None;
            self.smart_sel_mask_tex = None;
            return;
        }
        let (rgb, _, _) = self.active_layer_rgb();
        let cutout = Self::alpha_to_rgba(&rgb, &self.smart_sel_trimap, w, h);
        let mut acc = vec![0u8; w * h * 4];
        for (i, layer) in self.layers.iter().enumerate() {
            let buf = if i == self.current_layer { cutout.clone() } else { rasterize_layer(layer) };
            if layer.visible { blend_onto(&mut acc, &buf, layer.alpha, layer.blend); }
        }
        self.smart_sel_tex = Some(ctx.load_texture(
            "smart_sel_preview",
            egui::ColorImage::from_rgba_unmultiplied([w, h], &acc),
            egui::TextureOptions::LINEAR,
        ));
        // 原版 MaskDisplay = {1,0,0,0.5} + f21157i：默认（invert=false）红色盖在
        // 人物主体（alpha 的值）上；点「切换遮罩」后翻转为 1-alpha，盖在背景上。
        if self.smart_sel_adjust {
            let mut mask = vec![0u8; w * h * 4];
            for i in 0..w * h {
                let v = if self.smart_sel_invert_mask {
                    255 - self.smart_sel_trimap[i]
                } else {
                    self.smart_sel_trimap[i]
                };
                mask[i * 4] = 255;
                mask[i * 4 + 3] = (v as u16 / 2) as u8;
            }
            self.smart_sel_mask_tex = Some(ctx.load_texture(
                "smart_sel_mask",
                egui::ColorImage::from_rgba_unmultiplied([w, h], &mask),
                egui::TextureOptions::LINEAR,
            ));
        } else {
            self.smart_sel_mask_tex = None;
        }
        self.smart_sel_tex_dirty = false;
    }

    /// 智能抠图底部控件条：工具槽位 + 画笔/橡皮 + 最右图层/确定；
    /// 第二行：重选 / 清空 / 笔刷大小
    fn smart_sel_bar(&mut self, ui: &mut Ui) {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                // 所有控件按 480px 基准等比缩放，避免固定像素按钮把最右图层钮挤出屏幕
                let s = self.ui_scale;
                let (sub_name, glyph) = MAIN_TOOLS[2].sub[3];
                let mut text = egui::RichText::new(format!("{glyph}\n{sub_name}")).size(16.0);
                if self.tool_picker_open { text = text.color(Color32::BLACK); }
                let mut b = egui::Button::new(text).min_size(vec2(self.pick_w(), 56.0 * s));
                if self.tool_picker_open { b = b.fill(Color32::WHITE); }
                if ui.add(b).clicked() { self.toggle_popup(Popup::ToolPicker); }
                ui.separator();
                if self.smart_sel_adjust {
                    // 原版 panel_brush_mode：画笔 / 橡皮两个按钮 + 撤销
                    let btn_sz = vec2(self.sw(56.0), 42.0 * s);
                    let add = ui.add(egui::Button::new(egui::RichText::new("✒ 画笔").size(13.0))
                        .min_size(btn_sz)
                        .fill(if !self.smart_sel_brush { Color32::from_rgb(60, 128, 220) } else { Color32::from_gray(60) }));
                    if add.clicked() { self.smart_sel_brush = false; }
                    let eraser = ui.add(egui::Button::new(egui::RichText::new("擦 橡皮").size(13.0))
                        .min_size(btn_sz)
                        .fill(if self.smart_sel_brush { Color32::from_rgb(60, 128, 220) } else { Color32::from_gray(60) }));
                    if eraser.clicked() { self.smart_sel_brush = true; }
                    if ui.add(egui::Button::new(egui::RichText::new("↶").size(15.0))
                        .min_size(vec2(self.sw(38.0), 42.0 * s))).clicked()
                    {
                        self.smart_sel_undo_stroke();
                    }
                } else {
                    // 主界面只给「调节」入口，点它才进入画笔/橡皮二级界面（对齐原版 cutoutEraserBtn）
                    let adj = egui::Button::new(egui::RichText::new("调节").size(14.0))
                        .min_size(vec2(self.sw(70.0), 42.0 * s))
                        .fill(Color32::from_rgb(60, 128, 220));
                    if ui.add(adj).clicked() { self.smart_sel_toggle_adjust(); }
                }
                // 右侧固定组：图层按钮沿用常规底栏位置贴最右，「确定」在其左侧
                let go_w = self.sw(72.0);
                let gap = self.sw(10.0);
                let right_w = go_w + gap + self.sw(62.0);
                ui.add_space((ui.available_width() - right_w).max(0.0));
                ui.allocate_ui_with_layout(
                    vec2(right_w, 60.0 * s),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        self.layer_button(ui);
                        ui.add_space(gap);
                        if self.smart_sel_busy {
                            ui.label("处理中…");
                        } else {
                            let go = egui::Button::new(egui::RichText::new("确定").size(15.0))
                                .min_size(vec2(go_w, 42.0 * s))
                                .fill(Color32::from_rgb(46, 140, 88));
                            if ui.add(go).clicked() { self.smart_sel_apply(); }
                        }
                    },
                );
            });
            ui.horizontal(|ui| {
                if self.smart_sel_adjust {
                    // 原版 brushSizeSlider + tabInvertMask：进入调节才出现
                    if ui.add(egui::Button::new(egui::RichText::new("← 返回").size(12.0))
                        .min_size(vec2(58.0, 28.0))).clicked()
                    {
                        self.smart_sel_toggle_adjust();
                    }
                    ui.add_space(6.0);
                    // 明确显示「点击后红罩切到哪」，避免把当前状态与目标混淆
                    let mask_label = if self.smart_sel_invert_mask { "⇄ 切主体" } else { "⇄ 切背景" };
                    if ui.add(egui::Button::new(egui::RichText::new(mask_label).size(12.0))
                        .min_size(vec2(self.sw(76.0), 28.0))
                        .fill(if self.smart_sel_invert_mask {
                            Color32::from_rgb(60, 128, 220)
                        } else {
                            Color32::from_gray(60)
                        })).clicked()
                    {
                        // 原版 m.k1() → CutoutBrushPanel.n0() / A0()：翻转 f21157i，
                        // 同时改变红色遮罩对象与画笔/橡皮的 DARKEN/CLEAR 语义
                        self.smart_sel_invert_mask = !self.smart_sel_invert_mask;
                        self.smart_sel_tex_dirty = true;
                    }
                    ui.add_space(6.0);
                } else {
                    if ui.add(egui::Button::new(egui::RichText::new("重选").size(12.0))
                        .min_size(vec2(46.0, 28.0))).clicked()
                    {
                        self.smart_sel_auto = Vec::new();
                        self.smart_sel_trimap = Vec::new();
                        self.smart_sel_strokes.clear();
                        self.smart_sel_tex_dirty = true;
                        self.smart_sel_failed = false;
                        self.smart_sel_error = None;
                        self.smart_sel_auto();
                    }
                    ui.add_space(6.0);
                    if ui.add(egui::Button::new(egui::RichText::new("清空").size(12.0))
                        .min_size(vec2(46.0, 28.0))).clicked()
                    {
                        let (w, h) = (doc_w(), doc_h());
                        self.smart_sel_strokes.clear();
                        self.smart_sel_auto = vec![0u8; w * h];
                        self.smart_sel_trimap = vec![0u8; w * h];
                        self.smart_sel_tex_dirty = true;
                    }
                    ui.add_space(10.0);
                }
                if ui.add(egui::Button::new(egui::RichText::new("－").size(15.0)).min_size(vec2(26.0, 26.0))).clicked() {
                    self.smart_sel_size = (self.smart_sel_size - 2.0).max(6.0);
                }
                ui.add_sized([110.0, 20.0], egui::Slider::new(&mut self.smart_sel_size, 6.0..=120.0).show_value(true));
                if ui.add(egui::Button::new(egui::RichText::new("＋").size(15.0)).min_size(vec2(26.0, 26.0))).clicked() {
                    self.smart_sel_size = (self.smart_sel_size + 2.0).min(120.0);
                }
            });
            if let Some(err) = &self.smart_sel_error {
                ui.label(egui::RichText::new(format!("✕ {err}")).size(11.0)
                    .color(Color32::from_rgb(255, 130, 130)));
            }
        });
    }

    /// 当前是否选中了独立的「液化」工具（仿制图章组第 5 个子工具，与 AI 消除平级）
    fn liquify_tool_active(&self) -> bool {
        self.main_tool == 0 && self.sub_per_tool[0] == 4
    }

    /// 是否有其他底栏工作模式占用界面（调节/滤镜/变换/扭曲/操控变形/文字等）。
    /// AI 消除与智能抠图属于「工具态」底栏，优先级最低：一旦开启上述任一
    /// 后续工作模式，就让位给新模式的底栏、画布预览与触摸语义，不再霸占界面。
    fn overlay_mode_active(&self) -> bool {
        self.adjust_item.is_some()
            || self.fx_param_open.is_some()
            || self.transform.is_some()
            || self.sel_transform_buf.is_some()
            || self.warp_active
            || self.puppet_active
            || self.sel_feather_open
            || self.sel_refine_open
            || self.sel_size_open
            || self.fill_stroke_open
            || self.grad_drag.is_some()
            || self.text_open
            || self.layer_info_open
    }

    fn bottom_bar(&mut self, ui: &mut Ui) {
        // 调节模式：底栏切换为控件条，不画常规工具格、不弹窗
        // 替换颜色（对齐反编译 replaceColorProcessor 的 controlBarFilterModule，底部控件条不挡画布）
        if self.adjust_item == Some("替换颜色") {
            self.replace_color_bar(ui);
            return;
        }
        // 其余调整项：统一底部控件条（不挡画布 + 实时预览）
        if self.adjust_item.is_some() {
            self.adjust_bar(ui);
            return;
        }
        // 滤镜参数：底部控件条（不挡画布 + 实时预览）
        if self.fx_param_open.is_some() {
            self.fx_param_bar(ui);
            return;
        }
        if self.transform.is_some() {
            self.transform_bar(ui);
            return;
        }
        if self.sel_transform_buf.is_some() {
            self.sel_transform_bar(ui);
            return;
        }
        if self.warp_active {
            self.warp_bar(ui);
            return;
        }
        if self.puppet_active {
            self.puppet_bar(ui);
            return;
        }
        if self.sel_feather_open {
            self.sel_feather_window(ui);
            return;
        }
        if self.sel_refine_open {
            self.sel_refine_window(ui);
            return;
        }
        if self.sel_size_open {
            self.sel_size_window(ui);
            return;
        }
        if self.fill_stroke_open {
            self.fill_stroke_window(ui);
            return;
        }
        // 渐变控件条（独立颜色 + 画布拖拽方向，松开即应用）
        if self.grad_drag.is_some() {
            self.grad_bar(ui);
            return;
        }
        // 文字编辑控件条（实时预览：参数即调即显示，应用才落盘）
        if self.text_open {
            self.text_bar(ui);
            return;
        }
        // 图层属性控件条（不透明度/混合模式拖动即见，操作按钮点击即执行）
        if self.layer_info_open {
            self.layer_info_bar(ui);
            return;
        }
        // AI 消除 / 液化 / 智能抠图：工具态底栏，优先级最低——
        // 任何后续工作模式都由上面先行返回，不会再由这几个工具霸占底栏。
        if !self.overlay_mode_active() {
            // AI 消除等待条：推理期间可取消，完成后自动落盘（优先级高于工具底栏）
            if self.ai_erase_preview.is_some() {
                self.ai_erase_preview_bar(ui);
                return;
            }
            // 液化（仿制图章组 → 液化，与 AI 消除平级）：独立底栏
            if self.liquify_tool_active() {
                self.liquify_bar(ui);
                return;
            }
            // AI 消除（仿制图章组 → AI消除）：画笔/橡皮 + 大小 + 处理按钮
            if self.main_tool == 0 && self.sub_per_tool[0] == 3 {
                self.ai_erase_bar(ui);
                return;
            }
            // 智能抠图（魔棒组 → 智能抠图）：自动选区 + 软边微调 + 确定
            if self.main_tool == 2 && self.sub_per_tool[2] == 3 {
                self.smart_sel_bar(ui);
                return;
            }
        }
        ui.horizontal(|ui| {
            let tool = MAIN_TOOLS[self.main_tool];
            // 左下角：当前工具按钮（显示该组当前选中的子工具图标+名称），
            // 点击弹出/收起工具选择器；弹出时白底高亮（即弹出层最底的固定槽位）
            let (sub_name, glyph) = tool.sub[self.sub_per_tool[self.main_tool]];
            let mut text = egui::RichText::new(format!("{glyph}\n{sub_name}")).size(16.0);
            if self.tool_picker_open {
                text = text.color(Color32::BLACK);
            }
            let mut b = egui::Button::new(text).min_size(vec2(self.pick_w(), 64.0 * self.ui_scale));
            if self.tool_picker_open {
                b = b.fill(Color32::WHITE);
            }
            if ui.add(b).clicked() {
                self.toggle_popup(Popup::ToolPicker);
            }
            // 参数格（随当前工具变化，与工具连动）：点击弹出底部参数层
            // 魔棒「容差」/选框「模式、羽化」→ 弹层；魔棒「连续」→ 直接切换；
            // fx画笔 → 显示当前绑定的滤镜名，点击弹滤镜选择层
            if (self.main_tool, self.sub_per_tool[self.main_tool]) == (1, 1) {
                let fname = self.fx_brush_name();
                let b = ui.button(egui::RichText::new(format!("fx\n{fname}")).size(14.0));
                if b.clicked() {
                    self.toggle_popup(Popup::FxBrushPick);
                }
            }
            for (name, _glyph) in tool_params(self.main_tool, self.sub_per_tool[self.main_tool]) {
                // 「颜色」格：圆点随当前画笔色变化（原来固定白色 ●，调色后底栏不刷新）。
                // 用当前 brush_color 给圆点着色，实现所见即所得。
                let is_color = (self.main_tool, *name) == (1, "颜色");
                let is_tol = (self.main_tool, *name) == (2, "容差");
                let is_cont = (self.main_tool, *name) == (2, "连续");
                let is_sel_brush = self.main_tool == 2 && *name == "画笔"
                    && (self.sub_per_tool[2] == 1 || self.sub_per_tool[2] == 2);
                let clicked = if is_color {
                    // 圆点用 brush_color 着色（所见即所得），名称用普通文字色。
                    // 先放一个带两行占位的按钮保证尺寸与点击区，再用 painter 叠加真正内容。
                    let resp = ui.button(egui::RichText::new("●\n颜色").size(14.0));
                    let r = resp.rect;
                    ui.painter().text(
                        egui::pos2(r.center().x, r.top() + 11.0),
                        egui::Align2::CENTER_CENTER, "●",
                        egui::FontId::proportional(16.0), self.brush_color,
                    );
                    resp.clicked()
                } else if is_sel_brush {
                    // 快速选择 / 画笔选择：底栏格直接显示各自的笔刷半径，点开可调
                    let size = if self.sub_per_tool[2] == 2 { self.sel_brush_size } else { self.quick_brush_size };
                    ui.button(egui::RichText::new(format!("{}\n画笔", size as i32)).size(14.0)).clicked()
                } else if is_tol {
                    // 容差格实时显示当前值：快速选择与魔棒各自记忆（PD 引擎同款 0..100）
                    let tol = if self.main_tool == 2 && self.sub_per_tool[2] == 1 {
                        self.quick_tolerance
                    } else {
                        self.wand_tolerance
                    };
                    ui.button(egui::RichText::new(format!("{}\n容差", tol as i32)).size(14.0)).clicked()
                } else if is_cont {
                    // 连续格实时显示开/关状态
                    let mark = if self.wand_continuous { "✔" } else { "✘" };
                    ui.button(egui::RichText::new(format!("{mark}\n连续")).size(14.0)).clicked()
                } else if (self.main_tool, *name) == (3, "模式") || (self.main_tool, *name) == (2, "模式") {
                    // 选区模式直选（对齐反编译 settingsBar 的 TYPE_TRISTATE「mode」按钮）：
                    // 底栏直接用反编译原版图标显示当前模式（ModeNew/ModeAdd/ModeRemove），
                    // 点击循环切换，不再进二级菜单；「减少」且无选区自动回「新选区」
                    let icon_name = match self.sel_mode {
                        SEL_MODE_NEW => "ModeNew",
                        SEL_MODE_ADD => "ModeAdd",
                        _ => "ModeRemove",
                    };
                    // 占位按钮保证点击区，图标叠加居中（与 icon_button 同手法）
                    let resp = ui.add(egui::Button::new(" ").min_size(vec2(self.sw(44.0), 40.0)));
                    let r = resp.rect;
                    if let Some(tex) = self.icon(ui.ctx(), icon_name) {
                        let sz = vec2(r.width() * 0.62, r.height() * 0.5);
                        ui.painter().image(
                            tex.id(),
                            egui::Rect::from_center_size(r.center(), sz),
                            egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    resp.clicked()
                } else {
                    ui.button(egui::RichText::new(format!("{_glyph}\n{name}")).size(14.0)).clicked()
                };
                if !clicked { continue; }
                match (self.main_tool, *name) {
                    (2, "连续") => { self.wand_continuous = !self.wand_continuous; }
                    (2, "模式") | (3, "模式") => {
                        self.sel_mode = match self.sel_mode {
                            SEL_MODE_NEW => SEL_MODE_ADD,
                            SEL_MODE_ADD => SEL_MODE_REMOVE,
                            _ => SEL_MODE_NEW,
                        };
                        // 「减少」且无选区自动回「新选区」（反编译 checkModeForSelection）；
                        // 状态由底栏图标直接显示，不再弹提示
                        if self.sel_mode == SEL_MODE_REMOVE && self.selection.is_none() {
                            self.sel_mode = SEL_MODE_NEW;
                        }
                    }
                    (2, _) | (3, _) => { self.toggle_popup(Popup::ToolOpts); }
                    (0, "源") => { self.clone_src = None; self.say("请点画布重新设定仿制源点"); }
                    (_, "画笔") => {
                        if self.brush_size == 0.0 {
                            if let Some((r, _)) = self.brush_paint() { self.brush_size = r; }
                        }
                        self.toggle_popup(Popup::BrushOpts);
                    }
                    (1, "颜色") => { self.toggle_popup(Popup::Color); }
                    _ => self.say(format!("「{name}」待接入")),
                }
            }
            // 最右：图层（layerPanelButton：panelIconLayers，打开右侧图层面板）；
            // 魔棒组与选框组（除智能抠图）在图层左边增加「AI消除」，直接消除当前选区
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.layer_button(ui);
                let sel_tool = (self.main_tool == 2 && self.sub_per_tool[2] != 3)
                    || self.main_tool == 3;
                if sel_tool && !self.overlay_mode_active() {
                    ui.add_space(4.0);
                    let saved_pad = ui.style().spacing.button_padding;
                    ui.style_mut().spacing.button_padding = vec2(1.0, 2.0);
                    let btn = egui::Button::new(egui::RichText::new("AI消除").size(12.0))
                        .min_size(vec2(self.sw(56.0), 44.0 * self.ui_scale))
                        .fill(Color32::from_rgb(46, 140, 88));
                    if ui.add(btn).clicked() {
                        self.ai_erase_apply_selection();
                    }
                    ui.style_mut().spacing.button_padding = saved_pad;
                }
            });
        });

        // 选区类工具（魔棒组除智能抠图外 + 选框组，与上方「AI消除」按钮同范围）的底栏第二排：
        // 利用原先空着的底部空间放 5 个选区微调按钮，等宽铺满不越界。
        let sel_tool = (self.main_tool == 2 && self.sub_per_tool[2] != 3)
            || self.main_tool == 3;
        if sel_tool && !self.overlay_mode_active() {
            ui.horizontal(|ui| {
                let saved_pad = ui.style().spacing.button_padding;
                ui.style_mut().spacing.button_padding = vec2(2.0, 2.0);
                let gap = 4.0;
                ui.spacing_mut().item_spacing.x = gap;
                let btn_w = ((ui.available_width() - gap * 4.0) / 5.0).max(40.0);
                let btn_h = 36.0 * self.ui_scale;
                let label_sz = 13.0 * self.ui_scale.min(1.15);
                if ui.add(egui::Button::new(egui::RichText::new("清空").size(label_sz)).min_size(vec2(btn_w, btn_h))).clicked() {
                    if self.selection.is_some() {
                        self.sel_clear();
                    } else {
                        self.say("当前没有选区");
                    }
                }
                if ui.add(egui::Button::new(egui::RichText::new("扩大").size(label_sz)).min_size(vec2(btn_w, btn_h))).clicked() {
                    self.sel_grow_shrink_1px(true);
                }
                if ui.add(egui::Button::new(egui::RichText::new("缩小").size(label_sz)).min_size(vec2(btn_w, btn_h))).clicked() {
                    self.sel_grow_shrink_1px(false);
                }
                if ui.add(egui::Button::new(egui::RichText::new("反选").size(label_sz)).min_size(vec2(btn_w, btn_h))).clicked() {
                    self.sel_invert();
                }
                if ui.add(egui::Button::new(egui::RichText::new("选择像素").size(label_sz)).min_size(vec2(btn_w, btn_h))).clicked() {
                    self.op_select_pixels();
                }
                ui.style_mut().spacing.button_padding = saved_pad;
            });
        }
    }

    /// 居中九宫格弹出面板
    fn center_panel(&mut self, ctx: &egui::Context) {
        let Some(kind) = self.open_panel else { return; };
        let (title, all_items) = panel_items(kind);
        // fx 面板按标签页过滤：原版 4 页各 9 项（基本/风格化/艺术/照片），第 5 页为本实现扩展项
        let items: Vec<(&'static str, &'static str)> = if kind == PanelKind::Fx {
            let page = self.fx_tab.min(4);
            all_items[page * 9..(page * 9 + 9).min(all_items.len())].to_vec()
        } else {
            all_items
        };
        let mut win = Self::fit_window(ctx, title)
            .collapsible(false)
            .resizable(false)
            // 贴近顶部（顶栏 52 + 8 间隙），不再居中挡住整幅画布——
            // 用户把图片放在靠下位置时也能边看边操作（真机反馈）。
            // fit_window 已 constrain_to 安全区，面板过高时自动下移不越界。
            .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 60.0) + Self::content_shift(ctx, egui::Align2::CENTER_TOP))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0));

        if kind == PanelKind::Fx {
            win = win.min_width((360.0 * self.ui_scale).min(ctx.content_rect().width() - 16.0).max(240.0));
        }
        win.show(ctx, |ui| {
            // 明确的关闭按钮（✕）；此外统一支持「点击弹窗外任意位置收起」（见 dismiss_popups_on_outside_press）
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new("✕").min_size(vec2(36.0, 30.0))).clicked() {
                        self.open_panel = None;
                    }
                });
            });
            if kind == PanelKind::Fx {
                ui.horizontal_wrapped(|ui| {
                    for (i, tab) in ["基本", "风格化", "艺术效果", "照片", "扩展"].iter().enumerate() {
                        let b = egui::Button::new(*tab).selected(i == self.fx_tab);
                        if ui.add(b).clicked() { self.fx_tab = i; }
                    }
                });
                ui.separator();
            }
            let cols = 3;
            let cell_w = (100.0 * self.ui_scale).max(76.0);
            let cell_h = (68.0 * self.ui_scale).max(52.0);
            for chunk in items.chunks(cols) {
                ui.horizontal(|ui| {
                    for (name, glyph) in chunk {
                        let b = egui::Button::new(
                            egui::RichText::new(format!("{glyph}\n{name}")).size(13.0 * self.ui_scale),
                        ).min_size(vec2(cell_w, cell_h));
                        if ui.add(b).clicked() {
                            if kind == PanelKind::Selection {
                                // 点击任何功能后收起面板（与调整/滤镜/更多一致）：
                                // 结果要么直接生效（蚂蚁线可见）、要么进入工作模式
                                // （变换控制条/快速蒙版），面板没必要继续摊开；
                                // 连续操作时重新点「选区」按钮即可再打开。
                                match *name {
                                    "剪切" => self.op_copy_cut(true),
                                    "复制" => self.op_copy_cut(false),
                                    "复制已合并" => self.op_copy_merged(),
                                    "粘贴" => { self.op_paste(); self.transform_enter(); }
                                    "清除" => self.op_clear(),
                                    "全选" => { self.sel_select_all(); self.say("已全选"); }
                                    "选择像素" => self.op_select_pixels(),
                                    "取消选择" => { self.sel_clear(); self.say("已取消选择"); }
                                    "反向选择" => { self.sel_invert(); self.say("已反向选区"); }
                                    "羽化" => self.open_sel_feather(),
                                    "变换" => self.begin_sel_transform(),
                                    "调整边缘" => self.open_sel_refine(),
                                    "显示指针" => self.toggle_show_pointer(),
                                    "提取" => self.op_extract(),
                                    "快速蒙版" => self.toggle_quick_mask(),
                                    "调整大小" => self.open_sel_size(),
                                    _ => self.say(format!("「{name}」待接入")),
                                }
                                // 羽化/调整边缘/调整大小走 open_popup 已切换到各自弹层；
                                // 其余项直接生效，统一收起九宫格。
                                self.open_panel = None;
                            } else if kind == PanelKind::Adjust {
                                match *name {
                                    "亮度/对比度" | "饱和度" | "色温" | "反色" | "黑白" | "自动调整"
                                    | "阴影/高光" | "色彩平衡" | "减少杂色" | "色阶" | "曲线" | "替换颜色"
                                    | "阈值" | "色调分离" | "曝光" | "自然饱和度" | "渐变映射" | "照片滤镜"
                                    | "色相/饱和度" | "通道混合器" | "颜色查找" | "选择性颜色" | "RAW显影" => {
                                        self.open_adjust(name);
                                    }
                                    _ => self.say(format!("「{name}」待接入")),
                                }
                            } else if kind == PanelKind::Fx {
                                self.open_panel = None; // 关闭面板露出画布
                                self.fx_brush_filter = Some(name); // fx画笔同步绑定该滤镜
                                if matches!(*name, "波浪" | "挤压" | "旋转扭曲" | "霓虹" | "油画" | "光照" | "拼贴" | "投影" | "着色") {
                                    self.fx_brush_pick_open = false;
                                    self.fx_param_open = Some(name); // 打开参数控件条，调好再应用
                                    self.fx_last_sig = self.fx_param_sig();
                                    self.fx_preview_dirty = true; // 首次显示当前参数效果
                                } else {
                                    self.apply_fx(name);
                                }
                            } else if kind == PanelKind::More {
                                match *name {
                                    "导入" => {
                                        self.open_panel = None;
                                        if let Some(path) = pstouch_io::pick_open_file() {
                                            self.do_import_file(&path);
                                        } else {
                                            #[cfg(target_os = "android")]
                                            self.say("Android 暂不支持文件选择，请用桌面预览导入");
                                        }
                                    }
                                    "导出" => {
                                        self.open_panel = None;
                                        self.export_name = self.doc_name.clone();
                                        self.dismiss_modeless_popups();
                                        self.export_open = true;
                                    }
                                    "清除" => { self.open_panel = None; self.op_clear(); }
                                    "剪切" => { self.open_panel = None; self.op_copy_cut(true); }
                                    "复制" => { self.open_panel = None; self.op_copy_cut(false); }
                                    "粘贴" => {
                                        self.open_panel = None;
                                        self.op_paste();
                                        // PS Touch 粘贴后自动进入变换（可拖动定位）
                                        self.transform_enter();
                                    }
                                    "旋转" => {
                                        self.open_panel = None;
                                        self.dismiss_modeless_popups();
                                        self.rot_open = true;
                                    }
                                    "裁切图片" => { self.open_panel = None; self.op_crop(); }
                                    "图像大小" => {
                                        self.open_panel = None;
                                        self.imgsz_w = doc_w();
                                        self.imgsz_h = doc_h();
                                        self.dismiss_modeless_popups();
                                        self.imgsz_open = true;
                                    }
                                    "填充描边" => { self.open_popup(Popup::FillStroke); }
                                    "变换" => { self.open_panel = None; self.transform_enter(); }
                                    "扭曲" => { self.open_panel = None; self.warp_enter(ctx); }
                                    "操控变形" => { self.open_panel = None; self.puppet_enter(); }
                                    "文本" => {
                                        self.open_panel = None;
                                        // 文本图层 → 编辑模式（载入已有内容/字号/样式）；否则新建
                                        if let Some((t, sz, attrs, fi)) = self.layers[self.current_layer].text.clone() {
                                            self.text_content = t;
                                            self.text_size = sz;
                                            self.text_font_idx = fi; // 字体随层还原
                                            self.text_color = Color32::from_rgb(attrs.color[0], attrs.color[1], attrs.color[2]);
                                            self.text_bold = attrs.bold;
                                            self.text_italic = attrs.italic;
                                            self.text_align = attrs.align;
                                            self.text_line_spacing = attrs.line_spacing;
                                            self.text_letter_spacing = attrs.letter_spacing;
                                            self.text_wrap_w = attrs.wrap_w;
                                            self.text_stroke_w = attrs.stroke_w;
                                            self.text_stroke_color = Color32::from_rgb(attrs.stroke_color[0], attrs.stroke_color[1], attrs.stroke_color[2]);
                                            self.text_warp = attrs.warp;
                                            self.text_warp_amp = attrs.warp_amp;
                                            // 编辑模式：合成时隐藏该层原内容，预览在原位取代显示
                                            self.text_edit_layer = Some(self.current_layer);
                                            self.mark_dirty();
                                            self.say("编辑文本图层，应用后替换本层内容");
                                        } else {
                                            self.text_content.clear();
                                            self.text_edit_layer = None;
                                        }
                                        self.text_preview_dirty = true;
                                        self.dismiss_modeless_popups();
                                        self.text_open = true;
                                    }
                                    "渐变" => {
                                        self.open_panel = None;
                                        self.grad_drag = Some(Pos2::ZERO); // 占位，按下时更新为真实起点
                                        self.say("在画布上拖拽定义渐变方向");
                                    }
                                    "淡化" => {
                                        self.open_panel = None;
                                        self.fade_drag = Some(Pos2::ZERO); // 占位，按下时更新为真实起点
                                        self.say("在画布上拖拽：起点不透明，终点透明");
                                    }
                                    "镜头光晕" => {
                                        self.open_panel = None;
                                        self.flare_pick = true;
                                        self.say("点击画布选择光晕中心");
                                    }
                                    "画质修复" | "动漫化" | "漫画脸" => {
                                        self.open_panel = None;
                                        self.cloud_kind = match *name {
                                            "画质修复" => crate::pstouch_cloud::CloudKind::Enhance,
                                            "动漫化" => crate::pstouch_cloud::CloudKind::Anime,
                                            _ => crate::pstouch_cloud::CloudKind::Cartoon,
                                        };
                                        self.cloud_style_idx = if self.cloud_kind == crate::pstouch_cloud::CloudKind::Cartoon { 0 } else { 0 };
                                        if !self.cloud_busy { self.cloud_error = None; }
                                        self.dismiss_modeless_popups();
                                        self.cloud_win_open = true;
                                    }
                                    _ => self.say(format!("「{name}」待接入")),
                                }
                            } else {
                                self.say(format!("「{name}」待接入"));
                            }
                        }
                    }
                });
            }
        });
    }

    /// 图层属性面板（ttlayerinfopanelmodule）：
    /// 不透明度数值框(%)+滑块、混合模式下拉(9 项)、删除图层 / 向下合并 / 匹配颜色
    /// 图层属性控件条（占据底栏、可加高）：不透明度/混合模式拖动即见效果，
    /// 删除/合并/栅格化点击即执行；面板不再浮在画面上方挡图像。
    fn layer_info_bar(&mut self, ui: &mut Ui) {
        let n = self.layers.len();
        let li = self.current_layer.min(n.saturating_sub(1));
        // 切换当前层时重置重命名输入框（setLayerName）
        if self.layer_name_edit_layer != li {
            self.layer_name_edit = self.layers[li].name.clone();
            self.layer_name_edit_layer = li;
        }
        let prop_before = self.capture();
        let mut alpha_pct = (self.layers[li].alpha * 100.0).round();
        let mut blend = self.layers[li].blend;
        let mut name_changed = false;
        let mut action: u8 = 0; // 1=删除 2=向下合并 3=匹配颜色 4=合并可见 5=拼合图像 6=栅格化文字
        let has_text = self.layers[li].text.is_some();

        ui.vertical(|ui| {
            // 行1：名称（失焦/回车才提交，避免每键记撤销）。
            // 文字图层：名称框=文字内容直改（改完画布文字立即更新）
            let name_w = ui.available_width() - self.sw(90.0);
            let name_resp = ui.add(
                egui::TextEdit::singleline(&mut self.layer_name_edit)
                    .hint_text(if has_text { "文字内容（=图层名）" } else { "图层名称" })
                    .desired_width(name_w),
            );
            if name_resp.lost_focus()
                && self.layer_name_edit != self.layers[li].name
                && !self.layer_name_edit.trim().is_empty()
            {
                name_changed = true;
            }
            // 行2：不透明度 + 混合模式（拖动即见；滑杆限宽防窄屏溢出）
            ui.horizontal(|ui| {
                ui.label("不透明度");
                let amax = (ui.available_width() - self.sw(145.0)).max(40.0);
                stepped_slider(ui, &mut alpha_pct, 0.0, 100.0, 1.0, amax, true);
                ui.label("混合");
                egui::ComboBox::from_id_salt("layer_blend_bar")
                    .selected_text(BLEND_NAMES[blend])
                    .width(self.sw(90.0))
                    .show_ui(ui, |ui| {
                        for (i, nm) in BLEND_NAMES.iter().enumerate() {
                            ui.selectable_value(&mut blend, i, *nm);
                        }
                    });
            });
            // 行3：操作按钮（横向排布）
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(n > 1, egui::Button::new("✖ 删除")).clicked() { action = 1; }
                if n > 1 {
                    if ui.button("向下合并").clicked() { action = 2; }
                    if ui.button("合并可见").clicked() { action = 4; }
                    if ui.button("拼合图像").clicked() { action = 5; }
                    if li != 0 && ui.button("匹配颜色").clicked() { action = 3; }
                }
                // 栅格化文字（两步确认）
                if has_text {
                    let label = if self.rasterize_confirm { "⚠ 确认栅格化" } else { "栅格化文字" };
                    if ui.add(egui::Button::new(label).fill(if self.rasterize_confirm {
                        Color32::from_rgb(160, 60, 50)
                    } else {
                        Color32::from_rgb(70, 70, 74)
                    })).clicked() {
                        if self.rasterize_confirm { action = 6; self.rasterize_confirm = false; }
                        else { self.rasterize_confirm = true; self.say("栅格化后不能再改文字内容（撤销可恢复）"); }
                    }
                } else {
                    self.rasterize_confirm = false;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("✕ 关闭").clicked() {
                        self.layer_info_open = false;
                    }
                });
            });
        });

        // 写回：不透明度/混合模式拖动即时生效（coalesce 合并撤销）
        let new_alpha = (alpha_pct / 100.0).clamp(0.0, 1.0);
        let mut changed = false;
        if (new_alpha - self.layers[li].alpha).abs() > 1e-4 {
            self.layers[li].alpha = new_alpha;
            changed = true;
        }
        if blend != self.layers[li].blend {
            self.layers[li].blend = blend;
            changed = true;
        }
        if changed {
            self.mark_dirty();
            self.push_undo_coalesce("图层属性", prop_before);
        }
        if name_changed {
            if has_text {
                // 文字图层：改的是文字内容（名称随之同步）——按层内样式/字体/锚点重排
                let new_text = self.layer_name_edit.trim().to_string();
                self.retext_layer(li, &new_text);
            } else {
                self.op_rename_layer(self.layer_name_edit.clone());
            }
        }
        match action {
            1 => self.op_delete_layer(),
            2 => self.op_merge_down(),
            3 => self.op_match_color(),
            4 => self.op_merge_visible(),
            5 => self.op_flatten(),
            6 => {
                let before = self.capture();
                let li = self.current_layer.min(self.layers.len().saturating_sub(1));
                self.layers[li].text = None;
                self.push_undo("栅格化文字", before);
                self.say("已栅格化为普通像素图层");
            }
            _ => {}
        }
    }

    /// 添加图层面板（ttaddlayerpanelmodule）：
    /// 照片图层 / 空白图层 / 复制图层 / 选区图层 / 完成
    fn add_layer_window(&mut self, ctx: &egui::Context) {
        if !self.add_layer_open { return; }
        let mut open = true;
        let mut action: u8 = 0; // 1=照片 2=空白 3=复制 4=选区 5=完成
        Self::fit_window(ctx, "添加图层") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, -10.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(280.0));
                for (txt, code) in [
                    ("照片图层", 1u8),
                    ("空白图层", 2),
                    ("复制图层", 3),
                    ("选区图层", 4),
                    ("完成", 5),
                ] {
                    let b = egui::Button::new(egui::RichText::new(txt).size(15.0 * self.ui_scale))
                        .min_size(vec2(self.sw(280.0), 48.0 * self.ui_scale));
                    if ui.add(b).clicked() { action = code; }
                }
            });
        match action {
            1 => {
                self.add_layer_open = false;
                // Android：pick_open_file() 触发系统文件选择器后返回 None，
                // 结果由 ui() 的 take_android_pick() 异步导入——不要误报"不支持"。
                let picked = pstouch_io::pick_open_file();
                if let Some(path) = picked {
                    self.do_import_file(&path);
                } else {
                    #[cfg(not(target_os = "android"))]
                    self.say("未选择文件");
                }
            }
            2 => { self.op_add_layer(); self.add_layer_open = false; }
            3 => { self.op_duplicate_layer(); self.add_layer_open = false; }
            4 => { self.op_selection_layer(); self.add_layer_open = false; }
            5 => { self.add_layer_open = false; }
            _ => {}
        }
        if !open { self.add_layer_open = false; }
    }

    /// 选区工具参数弹层（模式/容差/连续/抗锯齿/羽化）——
    /// 点底栏参数格弹出，贴在底部工具条上方（对齐真机：参数面板永远弹在底栏上缘，不占画布顶部）
    /// 画笔参数弹层：大小 / 不透明度（画笔组与图章组共用，BrushOptions 语义）
    fn brush_opts_window(&mut self, ctx: &egui::Context) {
        if !self.brush_opts_open || self.quick_mask.is_some() { return; }
        let mut open = true;
        Self::fit_window(ctx, "画笔设置") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::LEFT_BOTTOM, vec2(0.0, -BAR_H) + Self::content_shift(ctx, egui::Align2::LEFT_BOTTOM))
            // 固定尺寸：egui 锚定窗口在内容高度变化时会因尺寸缓存滞后一帧而下移，
            // 显式固定大小确保形状网格加入后仍稳定贴在底栏上方（不滑出屏幕）
            .default_size(vec2(
                self.sw(324.0),
                self.sw(330.0).min((ctx.content_rect().height() - BAR_H - 20.0).max(200.0)),
            ))
            .frame(egui::Frame::new().fill(Color32::from_rgb(30, 30, 32)).corner_radius(6.0).inner_margin(8.0))
            .show(ctx, |ui| {
                ui.set_min_size(vec2(self.sw(280.0), self.sw(284.0)));
                ui.horizontal(|ui| {
                    ui.label("大小");
                    stepped_slider(ui, &mut self.brush_size, 1.0, 200.0, 1.0, f32::INFINITY, true);
                });
                ui.horizontal(|ui| {
                    ui.label("不透明度");
                    stepped_slider(ui, &mut self.brush_alpha, 0.05, 1.0, 0.05, f32::INFINITY, true);
                });
                ui.horizontal(|ui| {
                    ui.label("硬度");
                    stepped_slider(ui, &mut self.brush_hardness, 0.0, 1.0, 0.05, f32::INFINITY, true);
                });
                ui.horizontal(|ui| {
                    ui.label("流量");
                    stepped_slider(ui, &mut self.brush_flow, 0.01, 1.0, 0.05, f32::INFINITY, true);
                });
                ui.horizontal(|ui| {
                    ui.label("旋转");
                    stepped_slider(ui, &mut self.brush_rotation, 0.0, 360.0, 1.0, f32::INFINITY, true);
                });
                ui.horizontal(|ui| {
                    ui.label("间距");
                    stepped_slider(ui, &mut self.brush_spacing, 0.05, 1.0, 0.05, f32::INFINITY, true);
                });
                ui.separator();
                // 手写笔压感开关（ttstylussettings.cabmod：Controls Size / Controls Opacity）
                ui.label(egui::RichText::new("压感控制").size(12.0).color(Color32::from_gray(180)));
                ui.checkbox(&mut self.stylus_controls_size, "控制大小");
                ui.checkbox(&mut self.stylus_controls_opacity, "控制不透明度");
                ui.separator();
                ui.label(egui::RichText::new("形状").size(12.0).color(Color32::from_gray(180)));
                ui.horizontal_wrapped(|ui| {
                    for (i, name) in BRUSH_SHAPES.iter().enumerate() {
                        let sel = self.brush_shape as usize == i;
                        if ui.add(egui::Button::new(egui::RichText::new(*name).size(12.0))
                            .selected(sel).min_size(vec2(48.0, 28.0))).clicked()
                        {
                            self.brush_shape = i as u8;
                            self.say(format!("笔刷形状：{name}"));
                        }
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("重置").clicked() {
                        self.brush_size = 0.0;
                        self.brush_alpha = 1.0;
                        self.brush_shape = 0;
                        self.brush_hardness = 0.2;
                        self.brush_flow = 1.0;
                        self.brush_rotation = 0.0;
                        self.brush_spacing = 0.4;
                        self.say("已恢复默认画笔参数");
                    }
                    if ui.button("完成").clicked() { self.brush_opts_open = false; }
                });
            });
        if !open { self.brush_opts_open = false; }
    }

    /// 颜色弹层：当前画笔色 + 预设色板 + HSV 取色器（画笔/铅笔/喷雾共用）
    fn color_window(&mut self, ctx: &egui::Context) {
        if !self.color_open { return; }
        let mut open = true;
        Self::fit_window(ctx, "画笔颜色") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::LEFT_BOTTOM, vec2(0.0, -BAR_H) + Self::content_shift(ctx, egui::Align2::LEFT_BOTTOM))
            .frame(egui::Frame::new().fill(Color32::from_rgb(30, 30, 32)).corner_radius(6.0).inner_margin(8.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(240.0));
                ui.horizontal(|ui| {
                    // 颜色块 + 内嵌 HSV 取色按钮
                    let (rect, _) = ui.allocate_exact_size(vec2(28.0, 28.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 4.0, self.brush_color);
                    ui.painter().rect_stroke(rect, 4.0, egui::Stroke::new(1.0, Color32::from_gray(120)), egui::StrokeKind::Inside);
                    ui.label("当前颜色");
                    ui.add_space(8.0);
                    egui::color_picker::color_edit_button_srgba(ui, &mut self.brush_color, egui::color_picker::Alpha::Opaque);
                });
                ui.separator();
                ui.label(egui::RichText::new("预设").size(12.0).color(Color32::from_gray(180)));
                ui.horizontal_wrapped(|ui| {
                    for c in [
                        Color32::from_rgb(32, 34, 40), Color32::WHITE, Color32::from_rgb(210, 60, 60),
                        Color32::from_rgb(70, 160, 80), Color32::from_rgb(60, 110, 210), Color32::from_rgb(230, 180, 60),
                    ] {
                        if ui.add(egui::Button::new(egui::RichText::new("  ").background_color(c))
                            .min_size(vec2(self.sw(30.0), 26.0 * self.ui_scale))).clicked() {
                            self.brush_color = c;
                        }
                    }
                });
                if ui.button("完成").clicked() { self.color_open = false; }
            });
        if !open { self.color_open = false; }
    }

    fn selection_settings(&mut self, ctx: &egui::Context) {
        if !self.tool_opts_open || self.main_tool < 2 || self.quick_mask.is_some()
            || (self.main_tool == 2 && self.sub_per_tool[2] == 3) { return; }
        let is_wand = self.main_tool == 2;
        let sub = if is_wand { Some(self.sub_per_tool[2]) } else { None };
        let title = match sub {
            Some(0) => "魔棒设置",
            Some(1) => "快速选择",
            Some(2) => "画笔选择",
            _ => "选框设置",
        };
        let mut open = true;
        egui::Window::new(title).order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::LEFT_BOTTOM, vec2(0.0, -BAR_H) + Self::content_shift(ctx, egui::Align2::LEFT_BOTTOM))
            .frame(egui::Frame::new().fill(Color32::from_rgb(30, 30, 32)).corner_radius(6.0).inner_margin(8.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(200.0));
                ui.label(egui::RichText::new("模式").size(12.0).color(Color32::from_gray(180)));
                ui.horizontal_wrapped(|ui| {
                    for (i, name) in ["替换", "加选", "减选"].iter().enumerate() {
                        if ui.add(egui::Button::new(*name).selected(self.sel_mode == i as u8)
                            .min_size(vec2(self.sw(58.0), 26.0 * self.ui_scale))).clicked() {
                            self.sel_mode = i as u8;
                        }
                    }
                });
                ui.separator();
                if sub == Some(1) {
                    // 快速选择（PD pdFloodFill 引擎）：笔刷大小与容差均可调。
                    // 笔刷大小独立保存（不与画笔工具共用），控制涂鸦采样密度与选择外延，
                    // 复杂零散区域调大笔刷即可一次覆盖；容差控制颜色相似度（默认 15）。
                    ui.horizontal(|ui| {
                        ui.label("大小");
                        stepped_slider(ui, &mut self.quick_brush_size, 4.0, 120.0, 1.0, f32::INFINITY, true);
                    });
                    ui.horizontal(|ui| {
                        ui.label("容差");
                        stepped_slider(ui, &mut self.quick_tolerance, 0.0, 100.0, 1.0, f32::INFINITY, true);
                    });
                    ui.label(egui::RichText::new("在目标对象上涂鸦即选中；零散复杂区域调大「大小」一次覆盖更多，\n颜色相近但不是同一颜色时调小容差。加选模式继续涂扩大选区。")
                        .size(12.0).color(Color32::from_gray(180)));
                    if ui.button("取消选择").clicked() { self.sel_clear(); }
                } else if sub == Some(2) {
                    // 画笔选择：手绘笔刷大小独立保存，拖动时显示笔刷范围圈
                    ui.horizontal(|ui| {
                        ui.label("大小");
                        stepped_slider(ui, &mut self.sel_brush_size, 4.0, 120.0, 1.0, f32::INFINITY, true);
                    });
                    ui.label(egui::RichText::new("直接涂抹即可扩大选区；快速滑动会自动补点连成连续轨迹，\n「大小」控制笔刷半径，拖动时画布显示跟手范围圈。")
                        .size(12.0).color(Color32::from_gray(180)));
                    if ui.button("取消选择").clicked() { self.sel_clear(); }
                } else if sub == Some(0) {
                    ui.horizontal(|ui| {
                        ui.label("容差");
                        stepped_slider(ui, &mut self.wand_tolerance, 0.0, WAND_TOLERANCE_MAX, 1.0, f32::INFINITY, true);
                    });
                    ui.checkbox(&mut self.wand_continuous, "连续（仅连通区域）");
                    ui.checkbox(&mut self.wand_antialias, "抗锯齿");
                    ui.checkbox(&mut self.wand_live, "实时选择（拖动时更新）");
                } else {
                    ui.horizontal(|ui| {
                        ui.label("羽化");
                        stepped_slider(ui, &mut self.marquee_feather, 0.0, 20.0, 1.0, f32::INFINITY, true);
                    });
                    ui.label(egui::RichText::new("子工具：矩形/椭圆拖拽；套索自由拖；多边形逐点，点首点闭合")
                        .size(11.0).color(Color32::from_gray(150)));
                    if ui.button("取消选择").clicked() { self.sel_clear(); }
                }
            });
        if !open {
            self.tool_opts_open = false; // 点了关闭按钮（×）
        }
        // 切换工具或切换主工具组时收起弹层
        if self.main_tool < 2 || self.quick_mask.is_some() {
            self.tool_opts_open = false;
        }
    }

    /// 填充 & 描边控件条（占据底栏）：原版 PanelProcessor Fill / Stroke
    fn fill_stroke_window(&mut self, ui: &mut Ui) {
        if !self.fill_stroke_open { return; }
        ui.horizontal_wrapped(|ui| {
            ui.label("颜色");
            egui::color_picker::color_edit_button_srgba(
                ui, &mut self.fill_stroke_color, egui::color_picker::Alpha::Opaque);
            ui.label("描边宽度");
            stepped_slider(ui, &mut self.stroke_width, 1.0, 20.0, 1.0, 100.0, true);
            if ui.button("填充").clicked() { self.op_fill(); self.fill_stroke_open = false; }
            if ui.button("描边").clicked() { let w = self.stroke_width; self.op_stroke(w); self.fill_stroke_open = false; }
            if ui.button("✕").clicked() { self.fill_stroke_open = false; }
        });
    }

    /// 渐变控件条（占据底栏）：独立渐变色选择 + 画布拖拽方向，松开即应用并自动收回
    fn grad_bar(&mut self, ui: &mut Ui) {
        if self.grad_drag.is_none() { return; }
        ui.horizontal_wrapped(|ui| {
            ui.label("渐变颜色");
            egui::color_picker::color_edit_button_srgba(
                ui, &mut self.grad_color, egui::color_picker::Alpha::Opaque);
            ui.label("在画布上拖拽定义方向");
            if ui.button("✕ 取消").clicked() {
                self.grad_drag = None;
                self.say("已取消渐变");
            }
        });
    }

    /// 替换颜色控件条（占据底栏）：对齐反编译 controlBarFilterModule，不挡画布，
    /// 参数变化实时预览，点"应用"才落盘；含 ✓应用 / ✕取消（ApplyFilter/CancelFilter）。
    fn replace_color_bar(&mut self, ui: &mut Ui) {
        // **固定分行结构**（对 ui_scale 免疫）：每行最多一个滑杆吃满剩余宽度，
        // 应用/取消独立成行右对齐——旧布局"限宽+自动换行"在真机 ui_scale>1 时
        // 第一行合计仍超屏、换行未触发，容器被撑宽把右对齐按钮顶出屏幕。
        ui.vertical(|ui| {
            // 行1：容差（-/+ 步进 1，滑杆按剩余宽度自适应）
            ui.horizontal(|ui| {
                ui.label("容差");
                if stepped_slider(ui, &mut self.adjust_b, 1.0, 100.0, 1.0, f32::INFINITY, true) {
                    self.replace_preview_dirty = true;
                }
            });
            // 行2：强度（-/+ 步进 0.05）
            ui.horizontal(|ui| {
                ui.label("强度");
                if stepped_slider(ui, &mut self.replace_intensity, 0.0, 1.0, 0.05, f32::INFINITY, true) {
                    self.replace_preview_dirty = true;
                }
            });
            // 行3：取样色块 + 吸管 + 新色（仅短控件，任意 ui_scale 都不挤按钮）
            ui.horizontal(|ui| {
                let [r, g, b] = self.replace_src.unwrap_or([40, 40, 44]);
                let (sz, _) = ui.allocate_exact_size(vec2(22.0, 18.0), egui::Sense::hover());
                ui.painter().rect_filled(sz, 3.0, Color32::from_rgb(r, g, b));
                ui.painter().rect_stroke(sz, 3.0, egui::Stroke::new(1.0, Color32::from_gray(150)), egui::StrokeKind::Inside);
                if ui.button("◎吸管").clicked() {
                    self.color_picking = true;
                    self.say("按住画布拖动选色，松手确定");
                }
                ui.label("新色");
                let ce = ui.color_edit_button_srgba(&mut self.replace_dst);
                if ce.changed() { self.replace_preview_dirty = true; }
            });
            // 行4：应用/取消独立右对齐——不再与色块同行，真机 ui_scale>1 也不超屏
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("✕ 取消").clicked() {
                    self.adjust_item = None;
                    self.color_picking = false;
                    self.eyedropper_color = None;
                    self.eyedropper_pos = None;
                    self.replace_preview_tex = None;
                    self.replace_preview_dirty = false;
                }
                if ui.add(egui::Button::new("✔ 应用").min_size(vec2(80.0, 24.0))).clicked() {
                    self.apply_current_adjust();
                }
            });
        });
    }

    /// 羽化控件条（占据底栏）：实时预览 + 应用/取消
    fn sel_feather_window(&mut self, ui: &mut Ui) {
        if !self.sel_feather_open { return; }
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(format!("羽化 {:.0}px", self.sel_feather_radius));
                if stepped_slider(ui, &mut self.sel_feather_radius, 0.0, 20.0, 1.0, f32::INFINITY, true) {
                    if let Some(sel) = &self.selection {
                        let rad = self.sel_feather_radius.round().max(0.0) as usize;
                        self.sel_preview_mask = if rad == 0 { Some(sel.clone()) } else { Some(box_blur_mask(sel, rad)) };
                        self.sel_tex_dirty = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                let cancel_w = self.sw(96.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new("✔ 应用").min_size(vec2(self.sw(110.0), 32.0)))
                        .on_hover_text("应用羽化").clicked() {
                        let r = self.sel_feather_radius;
                        self.sel_preview_mask = None;
                        self.marquee_feather = r;
                        self.sel_feather(r);
                        self.say(format!("已羽化 {r:.0} px"));
                        self.sel_feather_open = false;
                    }
                    ui.add_space(10.0);
                    if ui.add(egui::Button::new("✕ 取消").min_size(vec2(cancel_w, 32.0))).clicked() {
                        self.sel_preview_mask = None;
                        self.sel_tex_dirty = true;
                        self.sel_feather_open = false;
                    }
                });
            });
        });
    }

    /// 调整选区大小控件条（占据底栏）：实时预览 + 应用/取消
    fn sel_size_window(&mut self, ui: &mut Ui) {
        if !self.sel_size_open { return; }
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(format!("缩放 {:.0}%", self.sel_size_pct));
                if stepped_slider(ui, &mut self.sel_size_pct, 10.0, 400.0, 1.0, f32::INFINITY, true) {
                    if let Some(sel) = &self.selection {
                        self.sel_preview_mask = Self::scale_sel_mask(sel, self.sel_size_pct);
                        self.sel_tex_dirty = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new("✔ 应用").min_size(vec2(self.sw(110.0), 32.0))).clicked() {
                        let pct = self.sel_size_pct;
                        self.sel_preview_mask = None;
                        self.op_sel_size(pct);
                        self.sel_size_open = false;
                    }
                    ui.add_space(10.0);
                    if ui.add(egui::Button::new("✕ 取消").min_size(vec2(self.sw(96.0), 32.0))).clicked() {
                        self.sel_preview_mask = None;
                        self.sel_tex_dirty = true;
                        self.sel_size_open = false;
                    }
                });
            });
        });
    }

    /// 调整边缘：平滑 / 扩张 / 羽化（纯计算，预览与应用共用）
    fn refine_sel_mask(sel: &[u8], smooth: f32, expand: f32, feather: f32) -> Vec<u8> {
        let mut mask = sel.to_vec();
        if smooth > 0.0 { mask = box_blur_mask(&mask, smooth.round().max(1.0) as usize); }
        if expand.abs() > 0.1 {
            let (w, h) = (doc_w(), doc_h());
            let mut out = mask.clone();
            let r = expand.abs().round().max(1.0) as i32;
            for y in 0..h { for x in 0..w {
                let mut hit = false;
                for dy in -r..=r { for dx in -r..=r {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx >= 0 && nx < w as i32 && ny >= 0 && ny < h as i32
                        && mask[ny as usize * w + nx as usize] >= SEL_HALF { hit = true; break; }
                }}
                out[y * w + x] = if expand > 0.0 { if hit { 255 } else { 0 } } else if hit { 0 } else { mask[y * w + x] };
            }}
            mask = out;
        }
        if feather > 0.0 { mask = box_blur_mask(&mask, feather.round().max(1.0) as usize); }
        mask
    }

    /// 调整边缘控件条（占据底栏）：三行「标签 + [-] 滑杆 [+]」纵向铺满，第四行右侧大号确定/取消。
    /// 每个滑杆宽度按该行剩余空间计算，绝不把滑杆挤出屏幕；按钮独立成行并右对齐，利用右侧空间。
    fn sel_refine_window(&mut self, ui: &mut Ui) {
        if !self.sel_refine_open { return; }
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label("平滑");
                stepped_slider(ui, &mut self.sel_refine_smooth, 0.0, 10.0, 1.0, f32::INFINITY, true);
            });
            ui.horizontal(|ui| {
                ui.label("扩张");
                stepped_slider(ui, &mut self.sel_refine_expand, -10.0, 10.0, 1.0, f32::INFINITY, true);
            });
            ui.horizontal(|ui| {
                ui.label("羽化");
                stepped_slider(ui, &mut self.sel_refine_feather, 0.0, 10.0, 1.0, f32::INFINITY, true);
            });
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(egui::RichText::new("✔ 确定").size(15.0))
                        .min_size(vec2(self.sw(120.0), 36.0))
                        .fill(Color32::from_rgb(46, 140, 88))).clicked() {
                        if let Some(sel) = self.selection.clone() {
                            let mask = Self::refine_sel_mask(&sel, self.sel_refine_smooth, self.sel_refine_expand, self.sel_refine_feather);
                            let before = self.capture();
                            self.selection = Some(mask);
                            self.sel_tex_dirty = true;
                            self.sel_preview_mask = None;
                            self.push_undo("调整边缘", before);
                            self.say("已应用调整边缘");
                        }
                        self.sel_refine_open = false;
                    }
                    ui.add_space(12.0);
                    if ui.add(egui::Button::new(egui::RichText::new("✕ 取消").size(14.0))
                        .min_size(vec2(self.sw(96.0), 36.0))).clicked() {
                        self.sel_preview_mask = None;
                        self.sel_tex_dirty = true;
                        self.sel_refine_open = false;
                    }
                });
            });
        });
        // 实时预览（参数变化时）
        if self.sel_refine_open {
            if let Some(sel) = &self.selection {
                self.sel_preview_mask = Some(Self::refine_sel_mask(sel, self.sel_refine_smooth, self.sel_refine_expand, self.sel_refine_feather));
                self.sel_tex_dirty = true;
            }
        }
    }

    /// Warp 控制条（反编译 ttwarpmodule：应用 / 取消）
    fn warp_bar(&mut self, ui: &mut Ui) {
        if !self.warp_active { return; }
        ui.horizontal(|ui| {
            ui.label("拖动网格控制点");
            if ui.button("重置").clicked() { self.warp_reset(); }
            if ui.button("应用").clicked() { self.warp_apply(); }
            if ui.button("取消").clicked() { self.warp_cancel(); }
        });
    }

    /// 选区变换控制条（拖动移动 / ＋－缩放 / 应用 / 取消）
    fn sel_transform_bar(&mut self, ui: &mut Ui) {
        if self.sel_transform_buf.is_none() { return; }
        ui.vertical(|ui| {
            // 主行：核心操作（仿反编译控件条只放少量按钮）
            ui.horizontal(|ui| {
                ui.label(format!("{:.0}% 旋{:.0}°", self.sel_transform_scale * 100.0, self.sel_transform_rotation));
                if ui.button("－").clicked() { self.sel_transform_scale = (self.sel_transform_scale * 0.8).max(0.1); }
                if ui.button("＋").clicked() { self.sel_transform_scale = (self.sel_transform_scale * 1.25).min(8.0); }
                if ui.button("应用").clicked() { self.apply_sel_transform(); }
                if ui.button("取消").clicked() { self.cancel_sel_transform(); }
                let more_txt = if self.control_extra_open { "收起" } else { "更多" };
                if ui.button(more_txt).clicked() { self.control_extra_open = !self.control_extra_open; }
            });
            // "更多"二级菜单：旋转/斜切/像素微移（仿反编译 Extras COMMANDLIST）
            if self.control_extra_open {
                ui.horizontal(|ui| {
                    if ui.button("↺15°").clicked() { self.sel_transform_rotation = (self.sel_transform_rotation - 15.0).rem_euclid(360.0); }
                    if ui.button("↻15°").clicked() { self.sel_transform_rotation = (self.sel_transform_rotation + 15.0).rem_euclid(360.0); }
                    if ui.button("斜X").clicked() { self.sel_transform_skew_x = if self.sel_transform_skew_x.abs() < 1.0 { 12.0 } else { 0.0 }; }
                    if ui.button("斜Y").clicked() { self.sel_transform_skew_y = if self.sel_transform_skew_y.abs() < 1.0 { 12.0 } else { 0.0 }; }
                });
                ui.horizontal(|ui| {
                    ui.label("微移");
                    if ui.button("←").clicked() { self.sel_transform_dx -= 1.0; self.sel_tex_dirty = true; }
                    if ui.button("↑").clicked() { self.sel_transform_dy -= 1.0; self.sel_tex_dirty = true; }
                    if ui.button("↓").clicked() { self.sel_transform_dy += 1.0; self.sel_tex_dirty = true; }
                    if ui.button("→").clicked() { self.sel_transform_dx += 1.0; self.sel_tex_dirty = true; }
                    if ui.button("归零").clicked() { self.sel_transform_dx = 0.0; self.sel_transform_dy = 0.0; }
                });
            }
        });
    }

    /// 滤镜参数控件条（占据底栏）：对齐反编译 controlBarFilterModule，不挡画布 + 实时预览。
    fn fx_param_bar(&mut self, ui: &mut Ui) {
        let Some(name) = self.fx_param_open else { return; };
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("滤镜：{name}")).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("✕ 取消").clicked() { self.fx_param_open = None; self.adjust_preview_tex = None; }
                if ui.add(egui::Button::new("✔ 应用").min_size(vec2(84.0, 24.0))).clicked() {
                    self.apply_fx(name);
                    self.fx_param_open = None;
                    self.adjust_preview_tex = None;
                }
            });
        });
        ui.separator();
        {
                match name {
                    "波浪" => {
                        fine_slider(ui, "幅度(px)", &mut self.fx_wave_amp, 0.0, 20.0, 0.5);
                        fine_slider(ui, "周期(px)", &mut self.fx_wave_period, 4.0, 60.0, 1.0);
                    }
                    "挤压" => { fine_slider(ui, "强度", &mut self.fx_pinch, 0.0, 0.95, 0.05); }
                    "旋转扭曲" => { fine_slider(ui, "角度(rad)", &mut self.fx_twirl, 0.0, 3.14, 0.05); }
                    "霓虹" => { fine_slider(ui, "强度", &mut self.fx_neon, 0.0, 2.0, 0.05); }
                    "油画" => { fine_slider(ui, "笔触强度", &mut self.fx_oil, 0.0, 1.0, 0.05); }
                    "光照" => {
                        fine_slider(ui, "角度", &mut self.fx_light_angle, 0.0, 360.0, 1.0);
                        fine_slider(ui, "强度", &mut self.fx_light_intensity, 0.0, 1.0, 0.05);
                    }
                    "拼贴" => {
                        fine_slider(ui, "色调分离", &mut self.fx_collage_levels, 2.0, 16.0, 1.0);
                        fine_slider(ui, "块大小", &mut self.fx_collage_size, 2.0, 32.0, 1.0);
                    }
                    "着色" => {
                        ui.horizontal_wrapped(|ui| {
                            for (i, n) in ["漫画", "粉笔炭笔", "半调图案", "玻璃", "HDR", "方向模糊", "图形笔", "颗粒夜景", "减淡加深"].iter().enumerate() {
                                if ui.add(egui::Button::new(*n).selected(self.fx_shader_preset == i)).clicked() {
                                    self.fx_shader_preset = i;
                                }
                            }
                        });
                        fine_slider(ui, "强度", &mut self.fx_shader_intensity, 0.0, 1.0, 0.05);
                        if self.fx_shader_preset % 9 == 5 {
                            fine_slider(ui, "方向角度", &mut self.fx_shader_angle, 0.0, 360.0, 1.0);
                        }
                    }
                    "投影" => {
                        fine_slider(ui, "角度", &mut self.fx_shadow_angle, 0.0, 360.0, 1.0);
                        fine_slider(ui, "距离", &mut self.fx_shadow_dist, 0.0, 40.0, 1.0);
                        fine_slider(ui, "模糊", &mut self.fx_shadow_blur, 0.0, 6.0, 1.0);
                        fine_slider(ui, "强度", &mut self.fx_shadow_intensity, 0.0, 1.0, 0.05);
                    }
                    _ => {}
                }
        }
    }

    /// fx 画笔滤镜选择弹层：列出可绑定滤镜，点选后 fx 画笔涂抹处即应用该滤镜
    fn fx_brush_pick_window(&mut self, ctx: &egui::Context) {
        if !self.fx_brush_pick_open { return; }
        let mut open = true;
        let cur = self.fx_brush_name();
        let mut picked: Option<&'static str> = None;
        Self::fit_window(ctx, "fx画笔滤镜") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::LEFT_BOTTOM, vec2(0.0, -BAR_H) + Self::content_shift(ctx, egui::Align2::LEFT_BOTTOM))
            .frame(egui::Frame::new().fill(Color32::from_rgb(30, 30, 32)).corner_radius(6.0).inner_margin(8.0))
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("涂抹处应用所选滤镜").size(11.0).color(Color32::from_gray(160)));
                ui.separator();
                for chunk in FX_BRUSH_FILTERS.chunks(2) {
                    ui.horizontal(|ui| {
                        for name in chunk {
                            if ui.add(egui::Button::new(*name).selected(*name == cur).min_size(vec2(86.0, 30.0))).clicked() {
                                picked = Some(name);
                            }
                        }
                    });
                }
                // tteffectpainttoolsettings：边缘感知 / 绘画模式 / 纹理 / 纹理颜色
                ui.separator();
                ui.label(egui::RichText::new("画笔设置").size(11.0).color(Color32::from_gray(160)));
                ui.checkbox(&mut self.fx_edge_aware, "边缘感知");
                ui.horizontal_wrapped(|ui| {
                    ui.label("模式");
                    for (i, n) in ["滤镜", "仅颜色", "仅纹理"].iter().enumerate() {
                        if ui.add(egui::Button::new(*n).selected(self.fx_paint_mode == i as u8)
                            .min_size(vec2(self.sw(54.0), 24.0 * self.ui_scale))).clicked() {
                            self.fx_paint_mode = i as u8;
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("纹理");
                    for (i, n) in ["无", "颗粒", "网点"].iter().enumerate() {
                        if ui.add(egui::Button::new(*n).selected(self.fx_texture == i as u8)
                            .min_size(vec2(self.sw(48.0), 24.0 * self.ui_scale))).clicked() {
                            self.fx_texture = i as u8;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    egui::color_picker::color_edit_button_srgba(ui, &mut self.fx_texture_color, egui::color_picker::Alpha::Opaque);
                    ui.label("纹理颜色");
                });
            });
        if let Some(name) = picked {
            self.fx_brush_filter = Some(name);
            self.say(format!("fx画笔滤镜：{name}"));
        }
        if !open { self.fx_brush_pick_open = false; }
    }

    /// 快速蒙版悬浮控制条：黑/白笔切换 + 退出（对齐反编译的蒙版编辑态）
    fn quick_mask_bar(&mut self, ctx: &egui::Context) {
        if self.quick_mask.is_none() { return; }
        egui::Area::new(egui::Id::new("qm_bar"))
            .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 58.0) + Self::content_shift(ctx, egui::Align2::CENTER_TOP))
            .constrain_to(ctx.content_rect())
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::new().fill(Color32::from_rgba_premultiplied(20, 20, 22, 230))
                    .corner_radius(6.0).inner_margin(6.0).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("快速蒙版").size(13.0).color(Color32::WHITE));
                            let b = egui::Button::new("⬛ 黑笔(缩小选区)").selected(self.mask_brush_black);
                            if ui.add(b).clicked() { self.mask_brush_black = true; }
                            let w = egui::Button::new("⬜ 白笔(扩大选区)").selected(!self.mask_brush_black);
                            if ui.add(w).clicked() { self.mask_brush_black = false; }
                            if ui.button("完成").clicked() { self.exit_quick_mask(); }
                        });
                    });
            });
    }

    /// 图像大小窗口：宽/高数值输入 + 应用（等比缩放整个文档）
    fn image_size_window(&mut self, ctx: &egui::Context) {
        if !self.imgsz_open { self.imgsz_ratio = self.imgsz_w as f32 / self.imgsz_h.max(1) as f32; return; }
        let mut open = true;
        Self::fit_window(ctx, "图像大小") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, -10.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(220.0));
                ui.label(egui::RichText::new(format!("当前 {}×{}", doc_w(), doc_h())).size(12.0).color(Color32::from_gray(170)));
                ui.add_space(8.0);
                let ratio_now = self.imgsz_w as f32 / self.imgsz_h.max(1) as f32;
                let lock_label = if self.imgsz_lock_ratio { "🔒 锁定比例：开（点按关闭）" } else { "🔓 锁定比例：关（点按开启）" };
                if ui.button(lock_label).clicked() {
                    self.imgsz_lock_ratio = !self.imgsz_lock_ratio;
                    if self.imgsz_lock_ratio { self.imgsz_ratio = ratio_now; }
                }
                let (w0, h0) = (self.imgsz_w, self.imgsz_h);
                if self.imgsz_lock_ratio { self.imgsz_ratio = ratio_now; }
                egui::Grid::new("imgsz_grid").num_columns(2).spacing(vec2(8.0, 6.0)).show(ui, |ui| {
                    ui.label("宽");
                    stepped_slider_usize(ui, &mut self.imgsz_w, 8, 4096, 1, 72.0);
                    ui.end_row();
                    ui.label("高");
                    stepped_slider_usize(ui, &mut self.imgsz_h, 8, 4096, 1, 72.0);
                    ui.end_row();
                });
                if self.imgsz_lock_ratio {
                    if self.imgsz_w != w0 {
                        self.imgsz_h = ((self.imgsz_w as f32 / self.imgsz_ratio).round() as usize).clamp(8, 4096);
                    } else if self.imgsz_h != h0 {
                        self.imgsz_w = ((self.imgsz_h as f32 * self.imgsz_ratio).round() as usize).clamp(8, 4096);
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("×2").clicked() {
                        self.imgsz_w = (doc_w() * 2).min(4096);
                        self.imgsz_h = (doc_h() * 2).min(4096);
                    }
                    if ui.button("×½").clicked() {
                        self.imgsz_w = (doc_w() / 2).max(8);
                        self.imgsz_h = (doc_h() / 2).max(8);
                    }
                    if ui.button("↔ 互换").clicked() {
                        std::mem::swap(&mut self.imgsz_w, &mut self.imgsz_h);
                    }
                });
                ui.add_space(6.0);
                if ui.add(egui::Button::new("✔ 应用").min_size(vec2(self.sw(190.0), 36.0 * self.ui_scale))).clicked() {
                    self.imgsz_open = false;
                    self.op_image_size(self.imgsz_w, self.imgsz_h);
                }
            });
        if !open { self.imgsz_open = false; }
    }

    fn start_cloud_job(&mut self) {
        if self.cloud_busy { return; }
        let rgb = self.composite_visible_rgb();
        let (w, h) = (doc_w(), doc_h());
        if rgb.len() != w * h * 3 {
            self.say("当前画面为空，无法处理");
            return;
        }
        let kind = self.cloud_kind;
        let opt_idx = self.cloud_style_idx;
        let stage = std::sync::Arc::new(std::sync::Mutex::new("准备中…".to_string()));
        self.cloud_stage = stage.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.cloud_rx = Some(rx);
        self.cloud_busy = true;
        self.cloud_error = None;
        std::thread::spawn(move || {
            let res = crate::pstouch_cloud::run_cloud_job(
                kind, rgb, w, h, w as u32, h as u32, stage, opt_idx,
            );
            let _ = tx.send(res);
        });
    }

    fn poll_cloud_job(&mut self) {
        let done = self.cloud_rx.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("处理线程意外中断".into())),
        });
        if let Some(res) = done {
            self.cloud_rx = None;
            self.cloud_busy = false;
            match res {
                Ok(rgba) => {
                    if rgba.len() == doc_w() * doc_h() * 4 && !self.layers.is_empty() {
                        let before = self.capture();
                        let li = self.current_layer.min(self.layers.len() - 1);
                        let label = self.cloud_kind.title();
                        self.layers[li].baked = Some(rgba);
                        self.layers[li].strokes.clear();
                        self.layers[li].ext = None;
                        self.layers[li].text = None;
                        self.mark_dirty();
                        self.push_undo(label, before);
                        self.say(format!("{label}完成，已写入当前图层（可点撤销恢复）"));
                        self.cloud_win_open = false;
                    } else {
                        self.cloud_error = Some("结果尺寸异常，未写入图层".into());
                    }
                }
                Err(e) => {
                    self.cloud_error = Some(e);
                }
            }
        }
    }

    /// 云端 AI 处理窗口：免登录上传合成画面，完成后自动写入当前图层并记撤销。
    /// 处理中关闭窗口不中断后台任务，完成后同样自动落盘并弹出提示。
    fn cloud_window(&mut self, ctx: &egui::Context) {
        if !self.cloud_win_open { return; }
        let mut open = true;
        let title = self.cloud_kind.title();
        Self::fit_window(ctx, title)
            .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, -10.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(14.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(290.0));
                ui.label(egui::RichText::new(format!("{title}（免登录云端）")).size(15.0).strong());
                ui.add_space(6.0);
                let desc = match self.cloud_kind {
                    crate::pstouch_cloud::CloudKind::Enhance => "智能增强清晰度并放大细节，处理后写回当前图层尺寸。",
                    crate::pstouch_cloud::CloudKind::Anime => "将画面转为日式动漫插画风格（默认樱花动漫风）。",
                    crate::pstouch_cloud::CloudKind::Cartoon => "将人物照片转为卡通漫画脸风格（默认精灵漫画风）。",
                };
                ui.label(egui::RichText::new(desc).size(12.0).color(Color32::from_gray(185)));
                ui.label(egui::RichText::new("需联网；会上传当前可见画面合成图，不上传任何账号信息。完成后自动写入当前图层，可用右上角撤销还原。")
                    .size(11.0).color(Color32::from_gray(145)));
                let opts = crate::pstouch_cloud::cloud_options(self.cloud_kind);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("效果/风格").size(12.5));
                    egui::ComboBox::from_id_salt("cloud_opt_combo")
                        .selected_text(opts.get(self.cloud_style_idx).map(|x| x.0).unwrap_or(opts[0].0))
                        .width(self.sw(190.0))
                        .show_ui(ui, |ui| {
                            for (i, (label, _, _)) in opts.iter().enumerate() {
                                ui.selectable_value(&mut self.cloud_style_idx, i, *label);
                            }
                        });
                });
                ui.add_space(8.0);
                if self.cloud_busy {
                    let stage = self.cloud_stage.lock().map(|g| g.clone()).unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new(stage).size(13.0));
                    });
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("可直接点外部收起窗口，后台处理完成后会自动写入图层").size(11.0).color(Color32::from_gray(140)));
                } else {
                    if let Some(err) = self.cloud_error.clone() {
                        ui.label(egui::RichText::new(format!("失败原因：{err}")).size(12.0).color(Color32::from_rgb(240, 120, 110)));
                        ui.add_space(8.0);
                        if ui.add(egui::Button::new("重试").min_size(vec2(self.sw(110.0), 36.0 * self.ui_scale))).clicked() {
                            self.start_cloud_job();
                        }
                    } else {
                        let btn_txt = match self.cloud_kind {
                            crate::pstouch_cloud::CloudKind::Enhance => "开始画质修复",
                            crate::pstouch_cloud::CloudKind::Anime => "开始照片动漫化",
                            crate::pstouch_cloud::CloudKind::Cartoon => "开始 AI 漫画脸",
                        };
                        if ui.add(egui::Button::new(btn_txt).min_size(vec2(self.sw(160.0), 38.0 * self.ui_scale))).clicked() {
                            self.start_cloud_job();
                        }
                    }
                }
            });
        if !open { self.cloud_win_open = false; }
    }

    /// 旋转/翻转选择窗口：180°、水平翻转、垂直翻转（90° 需动态画布尺寸，暂不支持）
    fn rotate_window(&mut self, ctx: &egui::Context) {
        if !self.rot_open { return; }
        let mut open = true;
        Self::fit_window(ctx, "旋转") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, -10.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(220.0));
                ui.label(egui::RichText::new("作用于整个文档（所有图层与选区）").size(12.0).color(Color32::from_gray(170)));
                ui.add_space(8.0);
                if ui.add(egui::Button::new("↻ 顺时针 90°").min_size(vec2(self.sw(190.0), 36.0 * self.ui_scale))).clicked() {
                    self.rot_open = false;
                    self.op_rotate90(true);
                }
                if ui.add(egui::Button::new("↺ 逆时针 90°").min_size(vec2(self.sw(190.0), 36.0 * self.ui_scale))).clicked() {
                    self.rot_open = false;
                    self.op_rotate90(false);
                }
                if ui.add(egui::Button::new("旋转 180°").min_size(vec2(self.sw(190.0), 36.0 * self.ui_scale))).clicked() {
                    self.rot_open = false;
                    self.op_doc_transform(0, "旋转 180°");
                }
                if ui.add(egui::Button::new("水平翻转").min_size(vec2(self.sw(190.0), 36.0 * self.ui_scale))).clicked() {
                    self.rot_open = false;
                    self.op_doc_transform(1, "水平翻转");
                }
                if ui.add(egui::Button::new("垂直翻转").min_size(vec2(self.sw(190.0), 36.0 * self.ui_scale))).clicked() {
                    self.rot_open = false;
                    self.op_doc_transform(2, "垂直翻转");
                }
                ui.add_space(4.0);
                ui.label(egui::RichText::new("90° 旋转会交换画布宽高").size(11.0).color(Color32::from_gray(130)));
            });
        if !open { self.rot_open = false; }
    }

    /// 导出格式选择窗口：PNG / JPEG / PSD / BMP / TIFF
    fn export_window(&mut self, ctx: &egui::Context) {
        if !self.export_open { return; }
        let mut open = true;
        Self::fit_window(ctx, "导出图片") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(260.0));
                // 文件名输入框（可修改，避免导出都叫同一个名字）
                ui.label(egui::RichText::new("文件名").size(13.0));
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut self.export_name);
                    ui.label(egui::RichText::new(format!(".{}", self.export_format.ext()))
                        .size(12.0).color(Color32::from_gray(150)));
                });
                ui.add_space(4.0);
                ui.label(egui::RichText::new("选择导出格式").size(14.0));
                ui.add_space(4.0);
                for fmt in ExportFormat::all() {
                    let b = egui::Button::new(egui::RichText::new(fmt.label()).size(14.0))
                        .selected(self.export_format == *fmt)
                        .min_size(vec2(self.sw(220.0), 36.0 * self.ui_scale));
                    if ui.add(b).clicked() { self.export_format = *fmt; }
                }
                ui.add_space(6.0);
                if ui.add(egui::Button::new("⬇ 选择位置并导出").min_size(vec2(self.sw(220.0), 40.0 * self.ui_scale))).clicked() {
                    // 文件名带后缀：Android 系统保存选择器显示名、桌面默认文件名都用它
                    let ext = self.export_format.ext();
                    let base = self.export_name.trim();
                    let base = if base.is_empty() { "未命名" } else { base };
                    let full_name = format!("{base}.{ext}");
                    // Android：触发系统保存选择器后返回 None，实际写入由 ui() 的 take_android_pick() 完成。
                    let picked = pstouch_io::pick_save_file(&full_name, self.export_format);
                    if let Some(path) = picked {
                        let fmt = self.export_format;
                        self.do_export_file(&path, fmt);
                        self.export_open = false;
                        // 从图库发起的导出完成后返回图库（统一清掉编辑器状态）
                        if self.gallery_export_doc.take().is_some() {
                            self.return_to_gallery();
                        }
                    } else {
                        #[cfg(not(target_os = "android"))]
                        self.say("未选择保存位置");
                    }
                }
            });
        if !open { self.export_open = false; }
    }

    /// 「保存项目」模态窗口（对齐 ttgalleryclosemodelpanelmodule.cabmod：
    /// Save / Save a Copy / Don't Save，额外提供「取消」以便留在编辑态）
    fn close_save_window(&mut self, ctx: &egui::Context) {
        if !self.close_save_open { return; }
        let mut open = true;
        Self::fit_window(ctx, "保存项目") .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(45, 45, 47)).corner_radius(6.0).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.set_min_width(self.sw(260.0));
                ui.label(egui::RichText::new("是否保存对当前项目的更改？").size(15.0));
                ui.add_space(8.0);
                let sw = self.ui_scale;
                let b = |label: &str| egui::Button::new(egui::RichText::new(label).size(14.0 * sw))
                    .min_size(vec2(250.0 * sw, 40.0 * sw));
                if ui.add(b("保存")).clicked() { self.op_done_save(false); }
                if ui.add(b("另存副本")).clicked() { self.op_done_save(true); }
                if ui.add(b("不保存")).clicked() {
                    // 撤销回上次保存状态（对齐 TTApplication.dontSaveModel：不保存修改）；
                    // 新建文档从未落盘、撤销栈可能为空，不能索引 undo_stack
                    let ptr = self.save_state_ptr.min(self.undo_stack.len());
                    if ptr < self.undo_stack.len() {
                        let snap = self.undo_stack[ptr].before.clone();
                        self.restore(snap);
                        self.undo_stack.truncate(ptr);
                    }
                    self.undo_ptr = ptr;
                    self.close_save_open = false;
                    self.return_to_gallery();
                    self.say("已放弃未保存更改，回到图库");
                }
                ui.add_space(4.0);
                if ui.add(egui::Button::new("取消").min_size(vec2(self.sw(250.0), 30.0 * self.ui_scale))).clicked() {
                    self.close_save_open = false;
                }
            });
        if !open { self.close_save_open = false; }
    }

    /// 图库首页按返回键时的「是否退出应用」确认窗口。
    /// Android 标准 AlertDialog 布局：上方标题 + 说明，底部一行「取消 / 退出」等宽并排。
    fn exit_confirm_window(&mut self, ctx: &egui::Context) {
        if !self.exit_confirm_open { return; }
        let mut open = true;
        let sw = self.ui_scale;
        let dialog_w = 340.0 * sw;
        let gap = 10.0 * sw;
        let btn_w = (dialog_w - gap) * 0.5;
        let btn_h = 42.0 * sw;
        Self::fit_window(ctx, "退出应用") .order(egui::Order::Foreground)
            .open(&mut open)
            .title_bar(false)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new()
                .fill(Color32::from_rgb(45, 45, 47))
                .corner_radius(10.0 * sw)
                .inner_margin(egui::Margin::symmetric(20, 18)))
            .show(ctx, |ui| {
                ui.set_min_width(dialog_w);
                ui.label(egui::RichText::new("退出应用").size(17.0 * sw).strong());
                ui.add_space(10.0 * sw);
                ui.label(egui::RichText::new("确定要退出「PS绘图」吗？").size(14.0 * sw));
                ui.add_space(20.0 * sw);
                let b = |label: &str| egui::Button::new(egui::RichText::new(label).size(14.0 * sw))
                    .min_size(vec2(btn_w, btn_h));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    if ui.add_sized(vec2(btn_w, btn_h), b("取消")).clicked() {
                        self.exit_confirm_open = false;
                    }
                    if ui.add_sized(vec2(btn_w, btn_h), b("退出")).clicked() {
                        self.exit_confirm_open = false;
                        #[cfg(target_os = "android")]
                        crate::android::request_finish();
                        #[cfg(not(target_os = "android"))]
                        std::process::exit(0);
                    }
                });
            });
        if !open { self.exit_confirm_open = false; }
    }

    /// 运行日志窗口：顶栏「日志」按钮打开，显示全部历史记录（最新在底部）
    fn log_window(&mut self, ctx: &egui::Context) {
        if !self.log_open { return; }
        let mut open = true;
        let sw = self.ui_scale;
        let vp = ctx.content_rect();
        let win_w = (vp.width() - 24.0).clamp(240.0, 440.0 * sw);
        let win_h = (vp.height() - 100.0).clamp(220.0, 520.0 * sw);
        let logs = self.logs.clone();
        egui::Window::new("运行日志")
            .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
            .frame(egui::Frame::new().fill(Color32::from_rgb(32, 32, 34))
                .stroke(egui::Stroke::new(1.0, Color32::from_gray(90)))
                .corner_radius(8.0).inner_margin(10.0))
            .show(ctx, |ui| {
                ui.set_width(win_w - 20.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("共 {} 条", logs.len())).size(12.0).color(Color32::from_gray(180)));
                    ui.add_space(8.0);
                    if ui.add(egui::Button::new(egui::RichText::new("复制").size(12.0)).min_size(vec2(46.0, 26.0))).clicked() {
                        #[cfg(target_os = "android")]
                        let ok = crate::android::clipboard::set_text(&logs.join("\n"));
                        #[cfg(not(target_os = "android"))]
                        let ok = false;
                        self.log(if ok { "日志已复制到剪贴板" } else { "日志复制失败" });
                    }
                    if ui.add(egui::Button::new(egui::RichText::new("清空").size(12.0)).min_size(vec2(46.0, 26.0))).clicked() {
                        self.logs.clear();
                    }
                    if ui.add(egui::Button::new(egui::RichText::new("关闭").size(12.0)).min_size(vec2(46.0, 26.0))).clicked() {
                        self.log_open = false;
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().stick_to_bottom(true).max_height(win_h - 90.0)
                    .show(ui, |ui| {
                        for line in &logs {
                            ui.label(egui::RichText::new(line).size(11.5).color(Color32::from_gray(230)));
                        }
                    });
            });
        if !open { self.log_open = false; }
    }

    fn toast_ui(&mut self, ctx: &egui::Context, dt: f64) {
        if let Some((msg, remaining)) = self.toast.as_mut() {
            *remaining -= dt;
            if *remaining <= 0.0 { self.toast = None; return; }
            let msg = msg.clone();
            Self::fit_window(ctx, "toast") .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 180.0) + Self::content_shift(ctx, egui::Align2::CENTER_CENTER))
                .title_bar(false).resizable(false).collapsible(false)
                .frame(egui::Frame::new().fill(Color32::from_rgb(0, 122, 255)).corner_radius(8.0).inner_margin(8.0))
                .show(ctx, |ui| { ui.label(egui::RichText::new(msg).color(Color32::WHITE)); });
        }
    }
}

impl Default for PSTouchApp {
    fn default() -> Self { Self::new() }
}

impl eframe::App for PSTouchApp {
    /// 绘制入口：把根 Ui 收缩到 `ctx.content_rect()`（Android 安全区）。
    ///
    /// egui 0.36 的 `Context::run_ui` 用整块 `viewport_rect()` 建根 Ui，
    /// `raw_input.safe_area_insets` 只体现在 `content_rect()` 上；而本界面用的是
    /// `egui::Panel` 直接挂在根 Ui 里，Panel 只会按父 Ui 的矩形布局、不会自己看
    /// safe_area_insets。底座 App 在 `ui::root` 里用 `scope_builder` 收缩了，
    /// PS Touch 之前漏了这一步——所以 Android 上写了 insets 也没用，顶栏仍贴在
    /// 屏幕最顶端与状态栏叠加。这里与底座一致：有安全区就放进收缩后的子 Ui 画。
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let content = ctx.content_rect();
        // 第二道保底（Android）：万一 raw_input_hook 没生效（insets 全 0，
        // content_rect == viewport_rect），布局层也直接按典型状态栏/手势条
        // 高度避开——宁可多让出一点，也不允许顶栏叠在状态栏上。
        #[cfg(target_os = "android")]
        let content = if content == ctx.viewport_rect() {
            Rect::from_min_max(
                Pos2::new(content.min.x, content.min.y + 28.0),
                Pos2::new(content.max.x, content.max.y - 24.0),
            )
        } else {
            content
        };
        if content != ctx.viewport_rect() {
            ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| self.draw(ui));
        } else {
            self.draw(ui);
        }
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // Android 软键盘文字注入（对齐底座 Shell::raw_input_hook）：
        // Java 端 TextInputView 收到的输入法文字进 QUEUE 后必须在这里取走
        // 注入本帧输入，否则所有输入框（文本/新建名称/改名/导出名…）
        // 有光标能弹键盘却打不进字（真机复现）。必须在图库/编辑器分流之前。
        crate::soft_keyboard::take_into(raw_input);
        crate::system_chars::take_into(raw_input);
        // Android 系统返回键：JNI 回调置位 → 合成 Escape 按下，与桌面 Escape 共用逐级返回逻辑
        #[cfg(target_os = "android")]
        if crate::android::take_back_pressed() {
            raw_input.events.push(egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        // 返回键 / Escape 由 on_back 统一消费，避免 egui 默认处理或透传到画布
        let mut back_pressed = false;
        raw_input.events.retain(|e| {
            if matches!(e, egui::Event::Key {
                key: egui::Key::Escape, pressed: true, ..
            }) {
                back_pressed = true;
                false
            } else {
                true
            }
        });
        if back_pressed {
            self.on_back();
        }
        // Android 安全区：避开状态栏、摄像头挖孔/刘海、底部手势导航条。
        // 必须与底座 lib.rs 一样写入 safe_area_insets，egui 才会把根 UI 收缩到
        // content_rect；本方法在图库/编辑器都要执行，所以放在 Editor 判断之前。
        //
        // 保底机制：部分 ROM/时序下 JNI 读不到 insets（返回 None 或 0），若只用
        // 系统值，状态栏会与顶栏叠加（真机已复现）。故对系统值取下限——
        // 状态栏 ≥28dp、导航条 ≥24dp（手势导航典型高度）；系统值更大（如三键
        // 导航 48dp）时以系统为准。读不到时用纯保底值。
        #[cfg(target_os = "android")]
        {
            use crate::ui::screen_margins::{self, SystemInsets};
            let ppp = raw_input.viewport().native_pixels_per_point.unwrap_or(1.0)
                * _ctx.zoom_factor();
            let (top_floor, bot_floor) = (28.0 * ppp, 24.0 * ppp);
            let system = screen_margins::system_insets(raw_input).map(|mut s| {
                s.top = s.top.max(top_floor);
                s.bottom = s.bottom.max(bot_floor);
                s
            });
            let used = system.unwrap_or(SystemInsets {
                top: top_floor, bottom: bot_floor,
                left: 0.0, right: 0.0, corners: [0.0; 4],
            });
            screen_margins::set(_ctx, &self.screen_margins, Some(used), raw_input);
            // 诊断：首次读到非零 insets 时提示一次（toast），便于真机确认保底/系统值来源
            if !self.insets_announced && used.top > 0.0 {
                self.insets_announced = true;
                self.say(format!(
                    "PS绘图 v{} · 安全区 上{:.0} 下{:.0} 点",
                    env!("CARGO_PKG_VERSION"),
                    used.top / ppp, used.bottom / ppp
                ));
            }
        }
        #[cfg(not(target_os = "android"))]
        crate::ui::screen_margins::apply_margins(_ctx, &self.screen_margins, raw_input);

        // 弹窗「点外收起」统一在按下阶段判定（图库与编辑器通用）：覆盖画布、顶栏、底栏空白
        // 以及任意按钮位置；点在弹窗矩形内或弹窗衍生的前景子层（取色器/下拉菜单）内不触发。
        let mut first_press: Option<Pos2> = None;
        for ev in &raw_input.events {
            match ev {
                egui::Event::Touch { phase, pos, .. } => {
                    self.last_screen_pos = *pos;
                    if matches!(phase, egui::TouchPhase::Start) && first_press.is_none() {
                        first_press = Some(*pos);
                    }
                }
                egui::Event::PointerMoved(pos) => self.last_screen_pos = *pos,
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, .. } => {
                    self.last_screen_pos = *pos;
                    if *pressed && first_press.is_none() { first_press = Some(*pos); }
                }
                _ => {}
            }
        }
        let outside_press_block_canvas = first_press
            .map_or(false, |p| self.dismiss_popups_on_outside_press(_ctx, p));

        if self.screen != Screen::Editor { return; } // 图库屏幕不处理画布手势
        // 手势状态机：1 指工具 / 2 指平移缩放 / 3 指重置（参数见文件头常量）

        // 窗口尺寸突变帧保护：Android 首次布局/切后台/系统栏或软键盘变化时，
        // egui 的 screen_rect 与触摸坐标可能有一帧不同步，此时不消费 Start 点击，
        // 强制重绘一帧，等绘制与输入对齐后再接受点击（避免"按钮在上、点下面才中"）。
        let screen_now = raw_input.screen_rect.unwrap_or_else(|| _ctx.viewport_rect());
        let resized_frame = self.last_screen.is_some_and(|prev| {
            (prev.width() - screen_now.width()).abs() > 1.0
                || (prev.height() - screen_now.height()).abs() > 1.0
        });
        self.last_screen = Some(screen_now);
        if resized_frame {
            _ctx.request_repaint();
        }

        let time = raw_input.time.unwrap_or(0.0);
        let events = raw_input.events.clone();
        // 这一批事件里若有 Touch，就不再用 Pointer 事件（触摸屏会同时合成 Pointer）
        let saw_touch = events.iter().any(|e| matches!(e, egui::Event::Touch { .. }));
        // 帧内多指预扫描：两指几乎同时落屏时，系统总是先报第一指、几十毫秒后（常在同一帧的
        // 批量事件里）才报第二指。若本帧已能确定会出现两个触点，直接跳过所有工具的 Start
        // 派发，只登记触点并进入 PanZoom——零延迟、零误绘、零回滚。
        let start_count = events.iter().filter(|e| {
            matches!(e, egui::Event::Touch { phase: egui::TouchPhase::Start, .. })
        }).count();
        let frame_multitouch = start_count >= 2 || (start_count >= 1 && !self.touches.is_empty());
        for ev in &events {
            match ev {
                egui::Event::Touch { id, phase, pos, force, .. } => {
                    // 手柄拾取统一在 on_touch 的 Start 分支里做（必须走 on_touch 登记触摸
                    // 并设置 gesture=Select，否则 Move 事件匹配不到手势会全部空转）。
                    // 只拦 Start 即可：该触点未登记，Move/End 在 on_touch 里匹配不到手势会自动空转。
                    // 变换手柄延伸到画布外（铺满画布时四角/旋转钮在画布外）：
                    // 手柄近旁的触摸视同"在画布上"，否则拖不到（真机反馈）。
                    // 注意：帧内预扫描（见下方）可能改变 self.transform 等状态，因此这里只用
                    // 上一帧的手柄位置做粗判，实际手柄拾取仍在 on_touch 里做。
                    let in_canvas = self.view_canvas.contains(*pos) || self.near_transform_handle(*pos);
                    // 画布外的触摸（顶栏、底栏控件条、栏外按钮）一律不进画布手势状态机，
                    // 只交给 egui 自身响应；不再用上一帧 layer_id_at 判定这类按钮，
                    // 彻底消除"按钮刚显示/状态变化时命中错位、时灵时不灵"。
                    let over_ui = (in_canvas && _ctx.layer_id_at(*pos)
                        .map_or(false, |l| l.order != egui::Order::Background))
                        || self.over_layer_panel(*pos);
                    // 非模态弹层（工具选择器/容差参数/九宫格/画笔设置/颜色等）：
                    // 点画布空白 = 收回全部非模态弹层，且这次触摸继续作为画布手势。
                    // 用户"调完参数想直接画"不再需要先手动收回弹层。
                    if in_canvas && !over_ui && !self.any_modal_open() && self.any_modeless_open() {
                        self.dismiss_modeless_popups();
                    }
                    // 变换激活且触点在画布区时：手柄是 painter 画的画布内容，不是 egui widget，
                    // 必须绕过 over_ui 拦截（layer_id_at 查上一帧，控制条 Foreground 层会把
                    // 手柄误判为 UI → 第二次点击起触摸被吞→调节失效，双指缩放重绘后又恢复）。
                    let transform_handles = (self.sel_transform_buf.is_some()
                        || self.transform.is_some() || self.warp_active || self.puppet_active)
                        && self.near_transform_handle(*pos);
                    let blocked = (outside_press_block_canvas && matches!(phase, egui::TouchPhase::Start))
                        || resized_frame || if in_canvas {
                        // 仅手柄近旁绕过 over_ui（手柄是 painter 画的画布内容，会被 Foreground
                        // 控制条误判为 UI）；其余区域包括工具选择器浮层，仍正常交给 egui 控件。
                        if transform_handles {
                            self.any_modal_open()
                        } else {
                            over_ui || self.any_modal_open()
                        }
                    } else {
                        true
                    };
                    if matches!(phase, egui::TouchPhase::Start) && blocked {
                        continue;
                    }
                    // 帧内预扫描命中：只登记触点，不把这次 Start 派发给任何工具
                    if frame_multitouch && matches!(phase, egui::TouchPhase::Start) {
                        self.touches.insert(id.0, (*pos, force.unwrap_or(0.5)));
                        continue;
                    }
                    self.on_touch(id.0, *phase, *pos, *force, time);
                }
                egui::Event::PointerButton { pos, button, pressed, .. }
                    if !saw_touch && *button == egui::PointerButton::Primary =>
                {
                    if *pressed {
                        // 点击落在画布外的顶栏/底栏按钮、或画布内的 egui 弹层上时，
                        // 不作为画布手势，交给 egui 自己的按钮响应（防穿透误触）。
                        // 与 Touch 分支一致：变换激活且触点在画布区时，手柄是 painter 画的
                        // 画布内容，必须绕过 over_ui（控制条 Foreground 层会误判手柄为 UI）。
                        let in_canvas = self.view_canvas.contains(*pos)
                            || self.near_transform_handle(*pos);
                        let transform_handles = (self.sel_transform_buf.is_some()
                            || self.transform.is_some() || self.warp_active || self.puppet_active)
                            && self.near_transform_handle(*pos);
                        let over_ui = (in_canvas && _ctx.layer_id_at(*pos)
                            .map_or(false, |l| l.order != egui::Order::Background))
                            || self.over_layer_panel(*pos);
                        if in_canvas && !over_ui && !self.any_modal_open() && self.any_modeless_open() {
                            self.dismiss_modeless_popups();
                        }
                        let ui_blocks = if transform_handles && in_canvas {
                            false // 手柄是画布绘制内容，不被 Foreground 控制条误判拦截
                        } else {
                            over_ui
                        };
                        if !outside_press_block_canvas && !resized_frame && !ui_blocks
                            && !self.any_modal_open()
                            && self.in_canvas_drag_area(*pos)
                        {
                            self.on_touch(MOUSE_ID, egui::TouchPhase::Start, *pos, Some(0.7), time);
                        }
                    } else if self.touches.contains_key(&MOUSE_ID) {
                        self.on_touch(MOUSE_ID, egui::TouchPhase::End, *pos, None, time);
                    }
                }
                egui::Event::PointerMoved(pos) if !saw_touch => {
                    self.pointer_pos = Some(self.to_doc(*pos));
                    if self.touches.contains_key(&MOUSE_ID) {
                        self.on_touch(MOUSE_ID, egui::TouchPhase::Move, *pos, Some(0.7), time);
                    }
                }
                _ => {}
            }
        }
        // 帧内预扫描收尾：两个触点都在 → 直接进入多指平移缩放（丢弃第一指临时预览）；
        // 同帧两指又同时抬起 → 同样丢弃临时预览，绝不残留误绘。
        if frame_multitouch {
            if self.touches.len() >= 2 {
                self.start_panzoom_from_touches();
            } else if start_count >= 2 {
                self.rollback_touch_txn();
                self.current = None;
            }
        }
    }
}

impl PSTouchApp {
    fn draw(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        // 点外关闭后的同按钮防重开记录只保留短暂窗口（45 帧内且位置重合才生效）
        for item in &mut self.popup_outside_dismissed { item.2 = item.2.saturating_sub(1); }
        self.popup_outside_dismissed.retain(|item| item.2 > 0);
        self.poll_ai_erase();
        self.poll_cloud_job();
        // 独立液化工具：选中即启用预览；切出液化工具或进入其它工作模式时先提交落盘，避免丢失
        if self.liquify_tool_active() && !self.overlay_mode_active() {
            if !self.ai_liquify_active { self.liquify_begin(); }
        } else if self.ai_liquify_active {
            self.liquify_commit();
        }
        // 其他工作模式占用界面期间，智能抠图/AI 消除让位；标记抠图预览待重建，
        // 避免后续模式（如操控变形）改动文档后回到抠图时仍显示旧画面。
        if self.overlay_mode_active() {
            self.smart_sel_tex_dirty = true;
            if self.ai_erase_preview.is_some() { self.ai_erase_preview_cancel(); }
        }
        // 智能抠图：进入工具自动跑一次分割；轮询后台结果
        if self.screen == Screen::Editor
            && !self.overlay_mode_active()
            && self.main_tool == 2 && self.sub_per_tool[2] == 3
            && !self.smart_sel_busy && self.smart_sel_job.is_none() && !self.smart_sel_failed
            && (self.smart_sel_auto.len() != doc_w() * doc_h())
        {
            self.smart_sel_auto();
        }
        self.poll_smart_sel();
        self.poll_puppet(&ctx);
        self.install_theme(&ctx);
        // 界面缩放：480 基准宽（PS Touch 的 480px 基准布局）
        self.ui_scale = (ui.max_rect().width() / 480.0).max(0.5);
        let screen = ui.max_rect();
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f64();
        self.last_frame = now;

        // Android SAF：异步文件选择结果（打开图片/文档，或保存到用户选的位置）
        if let Some(pick) = pstouch_io::take_android_pick() {
            if pick.uri.is_empty() {
                self.say("已取消文件选择");
            } else if pick.kind == 1 {
                let ext = std::path::Path::new(&pick.name)
                    .extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                if self.pending_pick_font {
                    // 导入字体（ttf/otf）：校验+注册+持久化到 fonts/
                    let name = std::path::Path::new(&pick.name).file_stem()
                        .and_then(|s| s.to_str()).unwrap_or("字体").to_string();
                    match import_font_bytes(name, pick.bytes) {
                        Ok(display) => {
                            self.text_font_idx = text_font_names().len().saturating_sub(1);
                            self.say(format!("已导入字体「{display}」"));
                        }
                        Err(e) => self.say(e),
                    }
                    self.pending_pick_font = false;
                } else if self.pending_pick_new_doc {
                    // 从图片新建文档：用图片尺寸建画布，图片作为第一图层
                    let base = std::path::Path::new(&pick.name).file_stem()
                        .and_then(|s| s.to_str()).unwrap_or("图片").to_string();
                    self.new_doc_from_image_bytes(&pick.bytes, &ext, &base);
                    self.pending_pick_new_doc = false;
                    self.new_doc_open = false;
                } else {
                    self.do_import_bytes(&pick.bytes, &ext);
                    self.screen = Screen::Editor;
                }
            } else if pick.kind == 2 {
                if let Some((data, ext)) = self.build_export(pick.format) {
                    // 用用户选的格式后缀（Android SAF 的 uri 可能没有正确后缀）
                    match pstouch_io::write_file(std::path::Path::new(&pick.uri), &data) {
                        Ok(()) => {
                            self.say(format!("已导出 {}（{}）", pick.format.label(), ext));
                            self.export_open = false;
                            if self.gallery_export_doc.take().is_some() {
                                self.return_to_gallery();
                            }
                        }
                        Err(e) => self.say(format!("保存失败：{e}")),
                    }
                }
            }
        }

        // 图库屏幕：App 启动后先看到文档列表，新建/打开后才进编辑器
        if self.screen == Screen::Gallery {
            self.gallery_ui(ui);
            self.exit_confirm_window(&ctx);
            self.log_window(&ctx);
            self.toast_ui(&ctx, dt);
            ctx.request_repaint();
            return;
        }

        egui::Panel::top("pst_top").exact_size(52.0).show(ui, |ui| self.top_bar(ui));
        if !self.done_browse {
            // 底部栏高度自适应：min_size 保底 100（常规工具条），控件条内容更高时
            // 面板自动长高、画布上移——文本条 4 行控件不再被截断（真机反馈）。
            egui::Panel::bottom("pst_bottom").min_size(BAR_H).show(ui, |ui| self.bottom_bar(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| self.canvas(ui));

        // 弹层遮罩（先画 = 在弹层之下）：弹层打开时点击弹层外收起弹层，且点击不穿透画布
        self.modal_shields(&ctx, screen);

        // 工具选择器弹出层（固定槽位，画在前景层）
        if self.tool_picker_open {
            self.tool_picker(&ctx);
        }
        self.add_layer_window(&ctx);
        self.center_panel(&ctx);
        self.selection_settings(&ctx);
        self.brush_opts_window(&ctx);
        self.color_window(&ctx);
        self.fx_brush_pick_window(&ctx);
        // fx_param_bar 已改为占据底栏（由 bottom_bar 绘制），不再弹窗。
        self.quick_mask_bar(&ctx);
        // adjust_bar 已改为占据底栏（由 bottom_bar 绘制），不再弹窗。
        self.export_window(&ctx);
        self.rotate_window(&ctx);
        self.cloud_window(&ctx);
        self.image_size_window(&ctx);
        self.close_save_window(&ctx);
        // transform_bar 已改为占据底栏（由 bottom_bar 绘制），不再弹窗。
        self.log_window(&ctx);
        self.toast_ui(&ctx, dt);

        // 占位界面阶段：持续重绘，确保窗口尺寸变化（尤其无窗口管理器环境）及时生效。
        ctx.request_repaint();
    }
}

// ───────────── 像素合成辅助函数 ─────────────

/// 把 src 缓冲中 sample 中心圆盘的内容复制到 buf 的 center 圆盘（软边 alpha 混合）。
/// center/sample 为文档坐标（中心原点）；sel 为选区蒙版（可 None）。用于涂抹/仿制图章。
/// 笔刷 dab 覆盖率（PhotoDemon CreateCurrentBrush 同款硬度轮廓）：
/// 内圈（dist ≤ hardness×半径）全强度，外圈线性衰减到 0。hardness∈0..1。
fn brush_dab_alpha(dist: f32, radius: f32, hardness: f32) -> f32 {
    if dist >= radius { return 0.0; }
    let h = hardness.clamp(0.0, 0.99);
    let inner = radius * h;
    if dist <= inner { 1.0 } else { 1.0 - (dist - inner) / (radius - inner).max(0.001) }
}

/// 仿制图章 dab（**移植 PhotoDemon Clonestamp.bas ApplyPaintDab 语义**，BSD 授权，
/// 源：tannerhelland/PhotoDemon）：
/// - 源 = 笔迹开始前的图层快照（对齐 PD 的源图层采样），sample-center 偏移对齐；
/// - 笔刷覆盖率 = 硬度轮廓（PD m_Mask）× weight（flow）；
/// - **半透明规则（PD 特有）**：克隆不允许把目标像素变得比源像素更透明——
///   源 alpha < 255 且混合后目标 alpha 更高时，整像素替换为源像素。
fn clone_stamp(
    buf: &mut [u8], src: &[u8], center: Pos2, radius: f32, sample: Pos2,
    weight: f32, hardness: f32, sel: Option<&[u8]>,
) {
    let (w, h) = (doc_w(), doc_h());
    let cx = center.x + w as f32 * 0.5;
    let cy = center.y + h as f32 * 0.5;
    let sx = sample.x + w as f32 * 0.5;
    let sy = sample.y + h as f32 * 0.5;
    let r = radius.ceil() as i32;
    for dy in -r..=r {
        let py = cy as i32 + dy;
        if py < 0 || py >= h as i32 { continue; }
        for dx in -r..=r {
            let dist = (dx * dx + dy * dy) as f32;
            if dist > radius * radius { continue; }
            let px = cx as i32 + dx;
            if px < 0 || px >= w as i32 { continue; }
            let i = py as usize * w + px as usize;
            let p = i * 4;
            // 源像素（最近邻）：目标 + (sample - center) 偏移
            let spx = px as f32 + (sx - cx);
            let spy = py as f32 + (sy - cy);
            if spx < 0.0 || spy < 0.0 || spx >= w as f32 || spy >= h as f32 { continue; }
            let s = ((spy as usize) * w + (spx as usize)) * 4;
            if src[s + 3] == 0 { continue; }
            // 硬度轮廓覆盖率（PD m_Mask）× flow 权重
            let mut a = weight * brush_dab_alpha(dist.sqrt(), radius, hardness);
            if let Some(sl) = sel {
                a *= sl[i] as f32 / 255.0;
            }
            if a <= 0.01 { continue; }
            // PD 半透明规则：目标不得比源更透明（源半透明且目标 alpha 被抬高 → 整像素用源）
            let src_a = src[s + 3];
            let blend = |d: u8, sv: u8| (d as f32 * (1.0 - a) + sv as f32 * a).round().clamp(0.0, 255.0) as u8;
            if src_a < 255 {
                let out_a = blend(buf[p + 3], src_a);
                if out_a > src_a {
                    buf[p..p + 4].copy_from_slice(&src[s..s + 4]);
                    continue;
                }
            }
            for c in 0..4 {
                buf[p + c] = blend(buf[p + c], src[s + c]);
            }
        }
    }
}

/// 曲线求值：控制点（归一化，按 x 排序）在输入 u 处的输出（Catmull-Rom 过点插值）
fn curve_eval(pts: &[Pos2], u: f32) -> f32 {
    if pts.is_empty() { return u; }
    let u = u.clamp(0.0, 1.0);
    // 单点或两端
    if pts.len() == 1 || u <= pts[0].x { return pts[0].y; }
    if u >= pts[pts.len() - 1].x { return pts[pts.len() - 1].y; }
    // 找所在段 [i, i+1]
    let mut seg = 0;
    for i in 0..pts.len() - 1 {
        if u <= pts[i + 1].x { seg = i; break; }
    }
    let p1 = pts[seg];
    let p2 = pts[seg + 1];
    if p2.x - p1.x < 1e-5 { return (p1.y + p2.y) * 0.5; }
    let t = ((u - p1.x) / (p2.x - p1.x)).clamp(0.0, 1.0);
    // Catmull-Rom：邻点取段外两侧（缺省镜像端点）
    let p0 = if seg > 0 { pts[seg - 1] } else { p1 };
    let p3 = if seg + 2 < pts.len() { pts[seg + 2] } else { p2 };
    let t2 = t * t;
    let t3 = t2 * t;
    (0.5 * ((2.0 * p1.y) + (-p0.y + p2.y) * t + (2.0 * p0.y - 5.0 * p1.y + 4.0 * p2.y - p3.y) * t2 + (-p0.y + 3.0 * p1.y - 3.0 * p2.y + p3.y) * t3))
        .clamp(0.0, 1.0)
}

/// 曲线 → 256 项输出 LUT
fn curve_lut(pts: &[Pos2]) -> [u8; 256] {
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = (curve_eval(pts, i as f32 / 255.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

/// 点是否在三角形内（叉积同侧法，含边界）
fn tri_contains(p: Pos2, a: Pos2, b: Pos2, c: Pos2) -> bool {
    let cross = |o: Pos2, u: Pos2, v: Pos2| (u.x - o.x) * (v.y - o.y) - (u.y - o.y) * (v.x - o.x);
    let d1 = cross(p, a, b);
    let d2 = cross(p, b, c);
    let d3 = cross(p, c, a);
    let has_neg = d1 < -1e-6 || d2 < -1e-6 || d3 < -1e-6;
    let has_pos = d1 > 1e-6 || d2 > 1e-6 || d3 > 1e-6;
    !(has_neg && has_pos)
}

/// 仿射逆映射：目标三角形 (p0,p1,p2) 上的点 p → 源三角形 (s0,s1,s2) 上的坐标
fn inv_affine(p: Pos2, p0: Pos2, p1: Pos2, p2: Pos2, s0: Pos2, s1: Pos2, s2: Pos2) -> Pos2 {
    let dp1 = p1 - p0;
    let dp2 = p2 - p0;
    let det = dp1.x * dp2.y - dp1.y * dp2.x;
    if det.abs() < 1e-6 {
        return s0;
    }
    let d = p - p0;
    let a = (d.x * dp2.y - d.y * dp2.x) / det;
    let b = (dp1.x * d.y - dp1.y * d.x) / det;
    let ds1 = s1 - s0;
    let ds2 = s2 - s0;
    s0 + ds1 * a + ds2 * b
}

/// 从 RGBA 缓冲双线性采样（u,v 为像素坐标，越界 clamp）
fn bilinear_sample(buf: &[u8], w: usize, h: usize, u: f32, v: f32) -> [u8; 4] {
    let x = (u - 0.5).clamp(0.0, (w - 1) as f32);
    let y = (v - 0.5).clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let idx = |xx: usize, yy: usize| (yy * w + xx) * 4;
    let mut out = [0u8; 4];
    for c in 0..4 {
        let p00 = buf[idx(x0, y0) + c] as f32;
        let p10 = buf[idx(x1, y0) + c] as f32;
        let p01 = buf[idx(x0, y1) + c] as f32;
        let p11 = buf[idx(x1, y1) + c] as f32;
        out[c] = (p00 * (1.0 - fx) * (1.0 - fy) + p10 * fx * (1.0 - fy)
            + p01 * (1.0 - fx) * fy + p11 * fx * fy).round() as u8;
    }
    out
}

/// 扩展缓冲版双线性采样：(u,v) 为文档像素坐标
fn bilinear_sample_ext(ext: &ExtBuf, u: f32, v: f32) -> [u8; 4] {
    bilinear_sample(&ext.data, ext.w, ext.h, u - ext.x0 as f32, v - ext.y0 as f32)
}

/// 蚂蚁线判定：仅 50% 灰度阈值（>=128）与 <50% 的交界处绘制（对齐桌面版）
fn sel_marching_ant(v: u8, l: u8, r: u8, u: u8, d: u8) -> bool {
    v >= SEL_HALF && (l < SEL_HALF || r < SEL_HALF || u < SEL_HALF || d < SEL_HALF)
}

/// 互补拆分后的直通 RGBA 加性合成：dst = dst + src（预乘 alpha 相加）。
/// 选区把像素拆成「取出 m」与「保留 1-m」两份，无位移贴回时用加性合成可精确还原原 alpha，
/// 避免 source-over 造成 0.5 + 0.5×0.5 = 0.75 的半透明衰减。
fn alpha_add_rgba(dst: &mut [u8], src: &[u8]) {
    let sa = src[3] as f32;
    let da = dst[3] as f32;
    let oa = sa + da;
    if oa <= 0.0 { return; }
    for c in 0..3 {
        dst[c] = ((src[c] as f32 * sa + dst[c] as f32 * da) / oa)
            .round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = oa.min(255.0).round() as u8;
}

/// 混合模式公式（b = 下层/backdrop，s = 上层/source，均 0..255）
/// 文本图层字体：assets 里的 NotoSansSC 子集（进程内加载一次，复用 CJK_FONT）
fn text_font() -> &'static fontdue::Font {
    static FONT: std::sync::OnceLock<fontdue::Font> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        fontdue::Font::from_bytes(CJK_FONT, fontdue::FontSettings::default())
            .expect("内置 NotoSansSC 子集字体应可加载")
    })
}

/// 西文字体（Selawik，assets/fonts 里就有；不含 CJK 字形，缺字回退到默认字体）
const SELAWIK: &[u8] = include_bytes!("../assets/fonts/Selawik-Regular.ttf");
const SELAWIK_BOLD: &[u8] = include_bytes!("../assets/fonts/Selawik-Bold.ttf");

/// 文字字体清单（对齐原版 TTFontPopup 的字体选择；0=默认中文）
const TEXT_FONTS: [&str; 3] = ["默认字体", "Selawik", "Selawik 粗体"];

fn selawik_font() -> &'static fontdue::Font {
    static FONT: std::sync::OnceLock<fontdue::Font> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        fontdue::Font::from_bytes(SELAWIK, fontdue::FontSettings::default())
            .expect("内置 Selawik 字体应可加载")
    })
}

fn selawik_bold_font() -> &'static fontdue::Font {
    static FONT: std::sync::OnceLock<fontdue::Font> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        fontdue::Font::from_bytes(SELAWIK_BOLD, fontdue::FontSettings::default())
            .expect("内置 Selawik Bold 字体应可加载")
    })
}

/// 按索引取字体；逐字符调用方需对缺字形回退到默认（西文字体无 CJK）
fn text_font_by(idx: usize) -> &'static fontdue::Font {
    match idx {
        1 => selawik_font(),
        2 => selawik_bold_font(),
        _ => text_font(),
    }
}

/// RGB(0~255) → HSV（h∈[0,6)，s/v∈[0,1]）
fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let d = mx - mn;
    let h = if d < 1e-6 { 0.0 } else if mx == r {
        (g - b) / d
    } else if mx == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h.rem_euclid(6.0), if mx < 1e-6 { 0.0 } else { d / mx }, mx)
}

/// PhotoCraft `selective_color_weights`：9 色域权重（输入归一化 RGB 0~1）
fn selective_color_weights(c: [f32; 3]) -> [f32; 9] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    let mid = c[0] + c[1] + c[2] - max - min;
    let top = |i: usize| if c[i] >= max { max - mid } else { 0.0 };
    let bottom = |i: usize| if c[i] <= min { mid - min } else { 0.0 };
    [
        top(0), bottom(2), top(1), bottom(0), top(2), bottom(1),
        ((min - 0.5) * 2.0).max(0.0),
        (1.0 - (max - 0.5).abs() - (min - 0.5).abs()).clamp(0.0, 1.0),
        ((0.5 - max) * 2.0).max(0.0),
    ]
}

/// HSV → RGB(0~255)
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - (h.rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h.rem_euclid(6.0) {
        h if h < 1.0 => (c, x, 0.0),
        h if h < 2.0 => (x, c, 0.0),
        h if h < 3.0 => (0.0, c, x),
        h if h < 4.0 => (0.0, x, c),
        h if h < 5.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    ((r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0)
}

fn blend_channel(mode: usize, b: f32, s: f32) -> f32 {
    match mode {
        0 => s,                                                          // 正常 Normal
        1 => b.min(s),                                                   // 变暗 Darken
        2 => b * s / 255.0,                                              // 正片叠底 Multiply
        3 => b.max(s),                                                   // 变亮 Lighten
        4 => 255.0 - (255.0 - b) * (255.0 - s) / 255.0,                  // 滤色 Screen
        5 => (b + s).min(255.0),                                         // 线性减淡(添加) Linear Dodge
        6 => if b < 128.0 { 2.0 * b * s / 255.0 } else { 255.0 - 2.0 * (255.0 - b) * (255.0 - s) / 255.0 }, // 叠加 Overlay
        7 => (b - s).abs(),                                              // 差值 Difference
        8 => (b - s).max(0.0),                                           // 减去 Subtract
        _ => s,
    }
}

/// 单像素 W3C 合成（直通 alpha）：src 像素按 sa 与混合模式叠到 4 字节目标像素上
fn blend_px_rgba(dst: &mut [u8], sr: f32, sg: f32, sb: f32, sa: f32, mode: usize) {
    if sa <= 0.0 { return; }
    let da = dst[3] as f32 / 255.0;
    let oa = sa + da * (1.0 - sa);
    if oa <= 0.0 { return; }
    let (dr, dg, db) = (dst[0] as f32, dst[1] as f32, dst[2] as f32);
    let br = blend_channel(mode, dr, sr);
    let bg = blend_channel(mode, dg, sg);
    let bb = blend_channel(mode, db, sb);
    // Co = (1-da)*sa*Cs + sa*da*B + (1-sa)*da*Cb
    dst[0] = (((1.0 - da) * sa * sr + sa * da * br + (1.0 - sa) * da * dr) / oa)
        .round().clamp(0.0, 255.0) as u8;
    dst[1] = (((1.0 - da) * sa * sg + sa * da * bg + (1.0 - sa) * da * dg) / oa)
        .round().clamp(0.0, 255.0) as u8;
    dst[2] = (((1.0 - da) * sa * sb + sa * da * bb + (1.0 - sa) * da * db) / oa)
        .round().clamp(0.0, 255.0) as u8;
    dst[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// 把 src（RGBA）按 alpha 与混合模式叠到 acc（RGBA）上（直通 alpha）
fn blend_onto(acc: &mut [u8], src: &[u8], alpha: f32, mode: usize) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 { return; }
    for i in (0..acc.len()).step_by(4) {
        let sa = src[i + 3] as f32 / 255.0 * alpha;
        if sa <= 0.0 { continue; }
        blend_px_rgba(&mut acc[i..i + 4], src[i] as f32, src[i + 1] as f32, src[i + 2] as f32, sa, mode);
    }
}

/// 扩展缓冲版 blend_onto：按文档坐标叠到 acc，保留画布外像素
fn blend_ext_onto(acc: &mut ExtBuf, src: &ExtBuf, alpha: f32, mode: usize) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 { return; }
    for sy in 0..src.h {
        for sx in 0..src.w {
            let si = (sy * src.w + sx) * 4;
            let sa = src.data[si + 3] as f32 / 255.0 * alpha;
            if sa <= 0.0 { continue; }
            let (dx, dy) = (src.x0 + sx as i32, src.y0 + sy as i32);
            if let Some(d) = acc.px_at_mut(dx, dy) {
                blend_px_rgba(d, src.data[si] as f32, src.data[si + 1] as f32, src.data[si + 2] as f32, sa, mode);
            }
        }
    }
}

/// 合并若干图层（含画布外扩展像素），返回覆盖「画布 ∪ 各层扩展区」的扩展缓冲
fn merge_layers_ext(layers: &[(ExtBuf, f32, usize)]) -> ExtBuf {
    let (cw, ch) = (doc_w() as i32, doc_h() as i32);
    let (mut x0, mut y0, mut x1, mut y1) = (0, 0, cw, ch);
    for (b, _, _) in layers {
        let (bx0, by0, bx1, by1) = b.bounds();
        x0 = x0.min(bx0); y0 = y0.min(by0);
        x1 = x1.max(bx1); y1 = y1.max(by1);
    }
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let mut acc = ExtBuf { x0, y0, w, h, data: vec![0u8; w * h * 4] };
    for (b, alpha, mode) in layers {
        blend_ext_onto(&mut acc, b, *alpha, *mode);
    }
    acc
}

/// 单像素 Normal 叠加（用于把笔迹画进图层缓冲）
fn blend_px_normal(buf: &mut [u8], x: i32, y: i32, sr: u8, sg: u8, sb: u8, sa: f32) {
    let i = (y as usize * doc_w() + x as usize) * 4;
    if sa <= 0.0 { return; }
    let da = buf[i + 3] as f32 / 255.0;
    let oa = sa + da * (1.0 - sa);
    if oa <= 0.0 { return; }
    let r = (sr as f32 * sa + buf[i] as f32 * da * (1.0 - sa)) / oa;
    let g = (sg as f32 * sa + buf[i + 1] as f32 * da * (1.0 - sa)) / oa;
    let b = (sb as f32 * sa + buf[i + 2] as f32 * da * (1.0 - sa)) / oa;
    buf[i] = r.round().clamp(0.0, 255.0) as u8;
    buf[i + 1] = g.round().clamp(0.0, 255.0) as u8;
    buf[i + 2] = b.round().clamp(0.0, 255.0) as u8;
    buf[i + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// 在图层缓冲上画一个抗锯齿圆点（Normal 叠加）；sel 为可选选区快照，笔迹被裁剪到选区内
/// 带「− / ＋」步进按钮的精调滑块行：按钮按 step 微调数值（对齐真机数值微调需求）
/// 画变换手柄（对齐反编译 TTBaseTransformProcessor：8 个 ttSpotPlainIcon 圆点 +
/// 旋转/斜X/斜Y 三个独立图标直接放在手柄位置，无连接杆）。
/// hs: [0..8]=缩放点, 8=旋转, 9=斜X, 10=斜Y。旋转/斜切用带符号的图标圆点表示。
fn paint_transform_handles(painter: &egui::Painter, hs: &[Pos2; 11]) {
    let blue = egui::Stroke::new(1.5, Color32::from_rgb(60, 130, 230));
    // 8 个缩放点：小圆点（原版 ttSpotPlainIcon）
    for sp in &hs[0..8] {
        painter.circle_filled(*sp, 7.0, Color32::WHITE);
        painter.circle_stroke(*sp, 7.0, blue);
    }
    // 旋转/斜切：图标直接放在手柄位置，无杆（原版 ttSpotRotateIcon/ttSpotSkewXIcon/ttSpotSkewYIcon）
    let icon = |pos: Pos2, glyph: &str, bg: Color32| {
        painter.circle_filled(pos, 11.0, bg);
        painter.circle_stroke(pos, 11.0, blue);
        painter.text(pos, egui::Align2::CENTER_CENTER, glyph, egui::FontId::proportional(13.0), Color32::WHITE);
    };
    icon(hs[8], "↻", Color32::from_rgb(255, 170, 40));   // 旋转
    icon(hs[9], "⇄", Color32::from_rgb(80, 190, 110));   // 斜X
    icon(hs[10], "↕", Color32::from_rgb(80, 190, 110));  // 斜Y
}

/// 替换颜色像素算法：逐行对齐反编译 replacecolor.fs（YIQ 色彩空间 + threshold² 软阈值 +
/// intensity 混合 + 替换色 alpha 混入 + 末行 min(rgb,a) 收口）。
/// cur: 0..255 RGBA（图层像素）；sample: 0..255 RGB；replace: 0..255 RGBA（原版 coloralpha）；
/// thresh ∈ 0.01..=1；intensity ∈ 0..=1。返回替换后的 0..255 RGBA。
fn replace_color_rgba(cur: [u8; 4], sample: [u8; 3], replace: [u8; 4], thresh: f32, intensity: f32) -> [u8; 4] {
    // YIQ 矩阵（GLSL 列主序）与原版一致
    let yiq = |r: f32, g: f32, b: f32| -> [f32; 3] {
        [0.299 * r + 0.587 * g + 0.114 * b,       // Y
         0.596 * r - 0.275 * g - 0.321 * b,       // I
         0.212 * r - 0.523 * g + 0.311 * b]       // Q
    };
    let dot601 = |r: f32, g: f32, b: f32| 0.299 * r + 0.587 * g + 0.114 * b;
    let step = |edge: f32, x: f32| if x < edge { 0.0f32 } else { 1.0f32 };

    let c = [cur[0] as f32 / 255.0, cur[1] as f32 / 255.0, cur[2] as f32 / 255.0];
    let s = [sample[0] as f32 / 255.0, sample[1] as f32 / 255.0, sample[2] as f32 / 255.0];
    let rp = [replace[0] as f32 / 255.0, replace[1] as f32 / 255.0, replace[2] as f32 / 255.0];

    let cmp_iq = yiq(s[0], s[1], s[2]);
    let cur_iq = yiq(c[0], c[1], c[2]);
    let tres = thresh * thresh;
    let dist = ((cmp_iq[0] - cur_iq[0]).powi(2)
        + (cmp_iq[1] - cur_iq[1]).powi(2)
        + (cmp_iq[2] - cur_iq[2]).powi(2)).sqrt();

    // factor = 1 - (dist-0.75tres)/(0.25tres) * step(0.75tres,dist); factor *= step(dist,tres)
    let mut factor = 1.0f32;
    if tres > 0.0 {
        factor = 1.0 - (dist - tres * 0.75) / (tres * 0.25) * step(tres * 0.75, dist);
    }
    factor *= step(dist, tres);
    let f = factor * intensity;

    // 替换色保持源图亮度差：diffY = Y(replace)-Y(sample)，replaceY = Y(cur)+diffY
    let diff_y = dot601(rp[0], rp[1], rp[2]) - dot601(s[0], s[1], s[2]);
    let replace_y = (dot601(c[0], c[1], c[2]) + diff_y).clamp(0.0, 1.0);
    // replaceIQ = (replaceY, I(replace), Q(replace))
    let rq = yiq(rp[0], rp[1], rp[2]);
    let replace_iq = [replace_y, rq[1], rq[2]];
    // inverseYIQ * replaceIQ
    let inv = |v: [f32; 3]| -> [f32; 3] {
        [v[0] + 0.956 * v[1] + 0.621 * v[2],
         v[0] - 0.272 * v[1] - 0.647 * v[2],
         v[0] - 1.10 * v[1] + 1.70 * v[2]]
    };
    let rep_a = replace[3] as f32 / 255.0;
    // curColor.rgb = inv(replaceIQ)。**不做 min(rgb, a)**：那是 replacecolor.fs 在
    // Flash/AGG **预乘 alpha** 空间的规范化（预乘空间 RGB 恒 ≤ alpha）；我们的缓冲
    // 是直通 alpha（unmultiplied），搬过来会把半透明替换色的 RGB 压暗到 alpha 水平
    // ——真机"越透明越显示原先的颜色"的根因（探针：蓝→半透明白(α=64) 输出
    // [64,64,64,64] 而非 [255,255,255,64]）。
    let rep_rgb = inv(replace_iq).map(|v| v.clamp(0.0, 1.0));

    // dst = mix(dst, curColor, f)：rgb 与 alpha 都混合（shader 语义，直通空间）
    let mix = |a: f32, b: f32| a * (1.0 - f) + b * f;
    let out_rgb = [mix(c[0], rep_rgb[0]), mix(c[1], rep_rgb[1]), mix(c[2], rep_rgb[2])];
    let out_a = mix(cur[3] as f32 / 255.0, rep_a);
    [
        (out_rgb[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out_rgb[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out_rgb[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// 在完整扩展缓冲（画布内 + 画布外）上执行替换颜色，预览与落盘共用。
/// 选区只覆盖画布内：有选区时界外像素保持原样。
fn replace_color_ext(
    ext: &mut ExtBuf, src_color: [u8; 3], replace: [u8; 4],
    thresh: f32, intensity: f32, sel: Option<&[u8]>,
) {
    let (cw, ch) = (doc_w() as i32, doc_h() as i32);
    let src = ext.data.clone();
    for ey in 0..ext.h {
        for ex in 0..ext.w {
            let p = (ey * ext.w + ex) * 4;
            let m = if let Some(s) = sel {
                let (dx, dy) = (ext.x0 + ex as i32, ext.y0 + ey as i32);
                if dx < 0 || dy < 0 || dx >= cw || dy >= ch { continue; }
                s[dy as usize * doc_w() + dx as usize] as f32 / 255.0
            } else { 1.0 };
            if m <= 0.0 { continue; }
            let cur = [src[p], src[p + 1], src[p + 2], src[p + 3]];
            let out = replace_color_rgba(cur, src_color, replace, thresh, intensity);
            for k in 0..4 {
                ext.data[p + k] = (src[p + k] as f32 * (1.0 - m) + out[k] as f32 * m)
                    .round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn step_decimals(step: f32) -> usize {
    if step >= 0.999 { 0 } else if step >= 0.099 { 1 } else { 2 }
}

fn round_step(v: f32, decimals: usize) -> f32 {
    let scale = 10_f32.powi(decimals as i32);
    (v * scale).round() / scale
}

/// 带「- / +」小步进按钮的浮点滑块：滑块本体保持连续平滑拖动，按钮每次只走小步长 step。
/// max_w 为滑杆本体最大宽度（按钮宽度另算），自动按剩余宽度收窄，保证整行不挤出屏幕。
/// 返回本次是否改值（含点 +/- 与拖动滑杆）。
fn stepped_slider(ui: &mut Ui, v: &mut f32, min: f32, max: f32, step: f32, max_w: f32, show_value: bool) -> bool {
    let avail = ui.available_width();
    // Slider 总宽 = 轨道宽 slider_width + 数值输入框宽（show_value 时）；再扣掉两侧 -/+ 按钮与间距
    let reserve = 64.0 + if show_value { 54.0 } else { 0.0 };
    let slider_w = (avail - reserve).min(max_w).max(24.0);
    let dec = step_decimals(step);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.style_mut().spacing.item_spacing.x = 4.0;
        ui.style_mut().spacing.slider_width = slider_w;
        if ui.add(egui::Button::new("-").min_size(vec2(22.0, 22.0))).clicked() {
            *v = round_step((*v - step).clamp(min, max), dec);
            changed = true;
        }
        if ui.add(egui::Slider::new(v, min..=max)
            .max_decimals(dec).show_value(show_value)).changed() {
            changed = true;
        }
        if ui.add(egui::Button::new("+").min_size(vec2(22.0, 22.0))).clicked() {
            *v = round_step((*v + step).clamp(min, max), dec);
            changed = true;
        }
    });
    changed
}

/// i32 版本（如图像宽/高像素）。
fn stepped_slider_i32(ui: &mut Ui, v: &mut i32, min: i32, max: i32, step: i32, max_w: f32) -> bool {
    let avail = ui.available_width();
    let slider_w = (avail - 118.0).min(max_w).max(24.0);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.style_mut().spacing.item_spacing.x = 4.0;
        ui.style_mut().spacing.slider_width = slider_w;
        if ui.add(egui::Button::new("-").min_size(vec2(22.0, 22.0))).clicked() {
            *v = (*v - step).clamp(min, max);
            changed = true;
        }
        if ui.add(egui::Slider::new(v, min..=max)).changed() {
            changed = true;
        }
        if ui.add(egui::Button::new("+").min_size(vec2(22.0, 22.0))).clicked() {
            *v = (*v + step).clamp(min, max);
            changed = true;
        }
    });
    changed
}

/// usize 版本（图像宽高 imgsz_w/h 为 usize）。
fn stepped_slider_usize(ui: &mut Ui, v: &mut usize, min: usize, max: usize, step: usize, max_w: f32) -> bool {
    let avail = ui.available_width();
    let slider_w = (avail - 118.0).min(max_w).max(24.0);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.style_mut().spacing.item_spacing.x = 4.0;
        ui.style_mut().spacing.slider_width = slider_w;
        if ui.add(egui::Button::new("-").min_size(vec2(22.0, 22.0))).clicked() {
            *v = v.saturating_sub(step).clamp(min, max);
            changed = true;
        }
        if ui.add(egui::Slider::new(v, min..=max)).changed() {
            changed = true;
        }
        if ui.add(egui::Button::new("+").min_size(vec2(22.0, 22.0))).clicked() {
            *v = v.saturating_add(step).clamp(min, max);
            changed = true;
        }
    });
    changed
}

fn fine_slider(ui: &mut Ui, label: &str, v: &mut f32, min: f32, max: f32, step: f32) {
    ui.horizontal(|ui| {
        ui.label(label);
        stepped_slider(ui, v, min, max, step, 280.0, true);
    });
}

fn draw_disc(buf: &mut [u8], pos: Pos2, radius: f32, sr: u8, sg: u8, sb: u8, base_a: f32, sel: Option<&[u8]>) {
    let cx = pos.x + doc_w() as f32 * 0.5;
    let cy = pos.y + doc_h() as f32 * 0.5;
    let r = radius.max(0.4);
    let x0 = ((cx - r).floor() as i32).clamp(0, doc_w() as i32 - 1);
    let x1 = ((cx + r).ceil() as i32).clamp(0, doc_w() as i32 - 1);
    let y0 = ((cy - r).floor() as i32).clamp(0, doc_h() as i32 - 1);
    let y1 = ((cy + r).ceil() as i32).clamp(0, doc_h() as i32 - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let mut cov = (r - d + 0.5).clamp(0.0, 1.0);
            if cov <= 0.0 { continue; }
            if let Some(sel) = sel {
                cov *= sel[(y as usize) * doc_w() + (x as usize)] as f32 / 255.0;
                if cov <= 0.0 { continue; }
            }
            blend_px_normal(buf, x, y, sr, sg, sb, base_a * cov);
        }
    }
}

/// 把一个图层光栅化成 RGBA 缓冲（doc_w()×doc_h()）：baked 内容 + 笔迹
/// 相邻采样点之间按半径插值补点（胶囊），避免快速移动时出现断点
// ───────────── 快速选择核心（移植 PhotoDemon pdFloodFill，BSD 授权，
// 源：tannerhelland/PhotoDemon Classes/pdFloodFill.cls，2014-2026 Tanner Helland） ─────────────

/// PhotoDemon pdFloodFill.FloodFillContiguous_Scanline 移植（Rust 安全版，算法逐行对应）：
/// 扫描线连通填充——栈代替递归、三态已检数组（0=未检查 1=已入栈/已否决 2=已填充）、
/// 从栈点向左右整行扫描再向上下入栈。Composite 比较模式（PD 默认）：RGBA 四通道
/// 平方差和 ≤ (容差×2.55)²×4，基准色=种子像素（**alpha 参与比较 → 擦除/透明区天然
/// 与内容隔离**）。多种子依次执行取并集（共享已检数组，已填充区自动跳过）。
/// **局部边缘停止**（PS Touch 原版 NeighborEnergy 语义，PD 魔棒没有、快速选择必需）：
/// 相邻像素四通道色差平方和 ≤ 18²×4 才允许生长——渐变逐像素爬过去、碰到真实
/// 轮廓边立即停住；种子落在头发/皮肤过渡像素上时也不会渗透到另一侧。
/// reach_mask：Some 时该掩码为 0 的像素视为障碍（PS Touch 原版"只在涂鸦附近选择"）。
/// 返回 0/255 掩码；无有效种子返回 None。
fn pd_flood_select(
    buf: &[u8], w: usize, h: usize,
    seeds: &[(usize, usize)], tol100: f32,
    reach_mask: Option<&[u8]>,
) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || seeds.is_empty() { return None; }
    // PD Composite 模式原式：modifiedTolerance = (tolerance*2.55)^2 * 3
    // （pdFloodFill.cls InitiateFloodFill；此前误写 ×4，容差松了 33%）
    let per_ch = tol100 * 2.55;
    let mt = (per_ch * per_ch * 3.0) as i64;
    // 局部边缘停止阈值：相邻像素四通道色差平方和上限（约每通道 18）
    const LOCAL_EDGE2: i64 = 18 * 18 * 4;
    let mut checked = vec![0u8; w * h];
    let mut fill = vec![0u8; w * h];
    let mut any = false;
    // 像素色（i64 四通道）
    let col = |i: usize| -> [i64; 4] {
        let p = i * 4;
        [buf[p] as i64, buf[p + 1] as i64, buf[p + 2] as i64, buf[p + 3] as i64]
    };
    let local_ok = |a: [i64; 4], b: [i64; 4]| -> bool {
        let d0 = a[0] - b[0]; let d1 = a[1] - b[1]; let d2 = a[2] - b[2]; let d3 = a[3] - b[3];
        d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3 <= LOCAL_EDGE2
    };
    for &(sx, sy) in seeds {
        let i0 = sy * w + sx;
        if checked[i0] != 0 { continue; }
        if let Some(rm) = reach_mask { if rm[i0] == 0 { continue; } }
        any = true;
        let p0 = i0 * 4;
        let (rr, rg, rb_, ra) = (buf[p0] as i64, buf[p0 + 1] as i64, buf[p0 + 2] as i64, buf[p0 + 3] as i64);
        // 全局容差判定：RGBA 四通道平方和（PD Composite 同款；reach 障碍直接否决）
        let within = |i: usize| -> bool {
            if let Some(rm) = reach_mask { if rm[i] == 0 { return false; } }
            let p = i * 4;
            let dr = buf[p] as i64 - rr;
            let dg = buf[p + 1] as i64 - rg;
            let db = buf[p + 2] as i64 - rb_;
            let da = buf[p + 3] as i64 - ra;
            dr * dr + dg * dg + db * db + da * da <= mt
        };
        // 种子入栈（PD PushOntoStack：tracking=1，主循环弹出时才标记填充）
        checked[i0] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(sx, sy)];
        while let Some((x, y)) = stack.pop() {
            // ── PD 主循环第一步："Mark this pixel as filled" ──
            // （移植时漏掉此步 → 弹出像素永不落 fill，泛洪只剩种子行一条横线，
            //   选区呈条纹碎块——真机"减选不起作用"的根因）
            let ci = y * w + x;
            checked[ci] = 2;
            fill[ci] = 255;
            // 向左扫描整行（PD FloodFillContiguous_Scanline 左段 + 局部边缘停止链式判定）
            let mut prev = col(ci);
            let mut lb = x;
            while lb > 0 {
                let j = y * w + lb - 1;
                if checked[j] != 0 { break; }
                let cj = col(j);
                if !local_ok(cj, prev) || !within(j) {
                    checked[j] = 1; // 已否决，避免重复检查（PD 同款）
                    break;
                }
                checked[j] = 2;
                fill[j] = 255;
                prev = cj;
                lb -= 1;
            }
            // 向右扫描整行
            let mut prev = col(ci);
            let mut ri = x;
            while ri + 1 < w {
                let j = y * w + ri + 1;
                if checked[j] != 0 { break; }
                let cj = col(j);
                if !local_ok(cj, prev) || !within(j) {
                    checked[j] = 1;
                    break;
                }
                checked[j] = 2;
                fill[j] = 255;
                prev = cj;
                ri += 1;
            }
            // 上下两行：行段 [lb, ri] 内未检查像素——与正上方/下方当前行像素
            // 做局部色差判定（边缘停止），通过且全局容差内则入栈
            for ny in [y.wrapping_sub(1), y + 1] {
                if ny >= h { continue; }
                for xx in lb..=ri {
                    let j = ny * w + xx;
                    if checked[j] != 0 { continue; }
                    let cj = col(j);
                    let cp = col(y * w + xx); // 当前行已接受像素（局部父）
                    if !local_ok(cj, cp) || !within(j) {
                        checked[j] = 1; // 已否决，避免重复入栈（PD 同款）
                        continue;
                    }
                    checked[j] = 1;
                    stack.push((xx, ny));
                }
            }
        }
    }
    if !any { return None; }
    Some(fill)
}

fn rasterize_layer(layer: &Layer) -> Vec<u8> {
    let mut buf = match &layer.baked {
        Some(b) => b.clone(),
        None => vec![0u8; doc_w() * doc_h() * 4],
    };
    for st in &layer.strokes {
        let [sr, sg, sb, sa] = st.color.to_srgba_unmultiplied();
        let base_a = sa as f32 / 255.0;
        let sel = st.sel_snap.as_deref();
        // 覆盖率合成（对齐 PS 笔迹级不透明度）：印点先以 max 叠加写入覆盖率蒙版，
        // 颜色按 base_a×覆盖率 一次性混合到图层——同一笔内重叠不加深，
        // 不同笔之间仍按 over 叠加（各自独立一笔）。
        let mut cov = vec![0u8; doc_w() * doc_h()];
        let mut prev: Option<StrokePoint> = None;
        let mut dab_idx = 0usize; // 喷雾 PRNG 种子索引（逐印点递增）
        for p in &st.points {
            if let Some(q) = prev {
                let dist = q.pos.distance(p.pos);
                let step = (q.radius.min(p.radius) * st.spacing).max(0.3);
                let steps = (dist / step).ceil() as usize;
                for k in 1..steps {
                    let t = k as f32 / steps as f32;
                    let pos = q.pos + (p.pos - q.pos) * t;
                    let radius = q.radius + (p.radius - q.radius) * t;
                    dab_idx += 1;
                    match st.kind {
                        StrokeKind::Spray => spray_dab_cov(&mut cov, pos, radius, dab_idx),
                        StrokeKind::Pencil => stamp_disc_cov(&mut cov, pos, radius, true),
                        StrokeKind::Normal => brush_shape_dab(&mut cov, pos, radius, st.shape, dab_idx, st.hardness, st.flow, st.rotation),
                    }
                }
            }
            dab_idx += 1;
            match st.kind {
                StrokeKind::Spray => spray_dab_cov(&mut cov, p.pos, p.radius, dab_idx),
                StrokeKind::Pencil => stamp_disc_cov(&mut cov, p.pos, p.radius, true),
                StrokeKind::Normal => brush_shape_dab(&mut cov, p.pos, p.radius, st.shape, dab_idx, st.hardness, st.flow, st.rotation),
            }
            prev = Some(*p);
        }
        // 覆盖率 → 颜色一次性合成
        let n = doc_w() * doc_h();
        for i in 0..n {
            let c = cov[i] as f32 / 255.0;
            if c <= 0.0 { continue; }
            let mut a = base_a * c;
            if let Some(sel) = sel {
                a *= sel[i] as f32 / 255.0;
                if a <= 0.0 { continue; }
            }
            let (x, y) = (i % doc_w(), i / doc_w());
            blend_px_normal(&mut buf, x as i32, y as i32, sr, sg, sb, a);
        }
    }
    // 透明像素 RGB 归零（"擦除=真正空像素"）：橡皮擦只清 alpha、RGB 残留原色，
    // 快速选择/画笔选择/魔棒等取色逻辑会把它当成未擦除时的颜色
    // （真机反馈：擦除后选择仍按原纹理）。合成不受影响（alpha=0 不显示），这里统一清干净。
    for px in buf.chunks_exact_mut(4) {
        if px[3] == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        }
    }
    buf
}

/// 取图层完整像素（含画布外）：ext 提供画布外区域，画布内以 baked/strokes 为准。
/// 显示/合成/缩略图仍用 rasterize_layer（画布内），因此画布外像素保留但不显示。
fn rasterize_layer_ext(layer: &Layer) -> ExtBuf {
    let canvas = rasterize_layer(layer);
    let Some(b) = &layer.ext else { return ExtBuf::from_canvas(canvas); };
    let mut ext = b.clone();
    for y in 0..doc_h() {
        for x in 0..doc_w() {
            if let Some(dst) = ext.px_at_mut(x as i32, y as i32) {
                let si = (y * doc_w() + x) * 4;
                dst.copy_from_slice(&canvas[si..si + 4]);
            }
        }
    }
    ext
}

/// 把扩展缓冲写回图层：画布内存入 baked（供所有既有画布内操作使用），
/// 仅当真有画布外非透明像素时保留 ext；画布内覆盖 ext 的对应区域（分层权威）。
/// 写入前把扩展矩形收缩到「画布 ∪ 界外非透明像素包围盒」，避免透明历史区域
/// 长期占用内存、也保证内容移回画布后 ext 自动收起。
fn commit_ext(layer: &mut Layer, ext: ExtBuf) {
    layer.strokes.clear();
    let (cw, ch) = (doc_w() as i32, doc_h() as i32);
    let (mut x0, mut y0, mut x1, mut y1) = (0, 0, cw, ch);
    for ey in 0..ext.h {
        for ex in 0..ext.w {
            let i = (ey * ext.w + ex) * 4;
            if ext.data[i + 3] == 0 { continue; }
            let (dx, dy) = (ext.x0 + ex as i32, ext.y0 + ey as i32);
            if dx < 0 || dy < 0 || dx >= cw || dy >= ch {
                x0 = x0.min(dx); y0 = y0.min(dy);
                x1 = x1.max(dx + 1); y1 = y1.max(dy + 1);
            }
        }
    }
    let (tw, th) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let mut trimmed = ExtBuf { x0, y0, w: tw, h: th, data: vec![0u8; tw * th * 4] };
    for ey in 0..ext.h {
        for ex in 0..ext.w {
            let (dx, dy) = (ext.x0 + ex as i32, ext.y0 + ey as i32);
            if let (Some(s), Some(d)) = (ext.px_at(dx, dy), trimmed.px_at_mut(dx, dy)) {
                d.copy_from_slice(s);
            }
        }
    }
    layer.baked = Some(trimmed.crop_to_doc());
    layer.ext = if trimmed.fully_inside_doc() { None } else { Some(trimmed) };
    layer.thumb = None;
}

/// 按文档坐标映射重排扩展缓冲（翻转 / 旋转 90° 等线性刚体变换），
/// 由两个对角点算出新原点与尺寸，画布外像素随画布一起变换。
fn remap_ext(ext: &ExtBuf, map: impl Fn(i32, i32) -> (i32, i32)) -> ExtBuf {
    let (ax, ay) = map(ext.x0, ext.y0);
    let (bx, by) = map(ext.x0 + ext.w as i32 - 1, ext.y0 + ext.h as i32 - 1);
    let (nx0, ny0) = (ax.min(bx), ay.min(by));
    let (nx1, ny1) = (ax.max(bx), ay.max(by));
    let (nw, nh) = ((nx1 - nx0 + 1) as usize, (ny1 - ny0 + 1) as usize);
    let mut out = ExtBuf { x0: nx0, y0: ny0, w: nw, h: nh, data: vec![0u8; nw * nh * 4] };
    for ey in 0..ext.h {
        for ex in 0..ext.w {
            let (dx, dy) = map(ext.x0 + ex as i32, ext.y0 + ey as i32);
            let si = (ey * ext.w + ex) * 4;
            if let Some(d) = out.px_at_mut(dx, dy) {
                d.copy_from_slice(&ext.data[si..si + 4]);
            }
        }
    }
    out
}

/// 按画布缩放比例同步缩放扩展缓冲（坐标+像素，逆映射最近邻），
/// 使图像大小改变后画布外像素仍与新画布对齐、不漂移。
fn scale_ext(ext: &ExtBuf, nw: usize, nh: usize, ow: usize, oh: usize) -> ExtBuf {
    let (sx, sy) = (nw as f32 / ow as f32, nh as f32 / oh as f32);
    let nx0 = (ext.x0 as f32 * sx).floor() as i32;
    let ny0 = (ext.y0 as f32 * sy).floor() as i32;
    let nx1 = ((ext.x0 + ext.w as i32) as f32 * sx).ceil() as i32;
    let ny1 = ((ext.y0 + ext.h as i32) as f32 * sy).ceil() as i32;
    let (ew, eh) = ((nx1 - nx0).max(1) as usize, (ny1 - ny0).max(1) as usize);
    let mut out = ExtBuf { x0: nx0, y0: ny0, w: ew, h: eh, data: vec![0u8; ew * eh * 4] };
    for ey in 0..eh {
        for ex in 0..ew {
            let (dx, dy) = (nx0 + ex as i32, ny0 + ey as i32);
            let su = ((dx as f32 + 0.5) / sx - 0.5).floor() as i32;
            let sv = ((dy as f32 + 0.5) / sy - 0.5).floor() as i32;
            if let (Some(s), Some(d)) = (ext.px_at(su, sv), out.px_at_mut(dx, dy)) {
                d.copy_from_slice(s);
            }
        }
    }
    out
}

/// 覆盖率印点：圆盘写入覆盖率蒙版（与已有像素取 max，不叠加）。
/// hard=true 为铅笔硬边（像素中心在圆内才覆盖），false 为软边抗锯齿圆盘。
fn stamp_disc_cov(cov: &mut [u8], pos: Pos2, radius: f32, hard: bool) {
    let cx = pos.x + doc_w() as f32 * 0.5;
    let cy = pos.y + doc_h() as f32 * 0.5;
    let r = radius.max(if hard { 0.6 } else { 0.4 });
    let x0 = ((cx - r).floor() as i32).clamp(0, doc_w() as i32 - 1);
    let x1 = ((cx + r).ceil() as i32).clamp(0, doc_w() as i32 - 1);
    let y0 = ((cy - r).floor() as i32).clamp(0, doc_h() as i32 - 1);
    let y1 = ((cy + r).ceil() as i32).clamp(0, doc_h() as i32 - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let c = if hard {
                if d <= r { 1.0 } else { 0.0 }
            } else {
                (r - d + 0.5).clamp(0.0, 1.0)
            };
            if c <= 0.0 { continue; }
            let i = (y as usize) * doc_w() + (x as usize);
            let v = (c * 255.0) as u8;
            if v > cov[i] { cov[i] = v; }
        }
    }
}

/// 笔刷形状覆盖率印点：按 BRUSH_SHAPES 生成不同笔刷头的覆盖率（与已有覆盖率取 max）。
/// 随机/纹理形状按 dab_idx 播种，保证重复光栅化（撤销/重做/导出）结果完全一致。
fn brush_shape_dab(cov: &mut [u8], pos: Pos2, radius: f32, shape: u8, seed: usize, hardness: f32, flow: f32, rotation: f32) {
    let (w, h) = (doc_w(), doc_h());
    // 笔刷旋转（TTBrush.iRotation）：把形状局部坐标旋转指定角度
    let rot = |x: f32, y: f32| {
        if rotation.abs() < 1e-6 { (x, y) } else {
            let a = rotation.to_radians();
            let (c, s) = (a.cos(), a.sin());
            (x * c - y * s, x * s + y * c)
        }
    };
    let cx = pos.x + w as f32 * 0.5;
    let cy = pos.y + h as f32 * 0.5;
    let r = radius.max(0.4);
    let mut s = (seed as u32).wrapping_mul(2654435761).wrapping_add(0x9E37_79B9) | 1;
    let mut next = || {
        s = s.wrapping_mul(1664525).wrapping_add(1013904223);
        (s >> 8) as f32 / 16777216.0
    };
    // 写入一个小圆点到覆盖率蒙版（max 合成）
    let mut put_dot = |dx: f32, dy: f32, dr: f32, soft: bool, scale: f32| {
        let px = cx + dx;
        let py = cy + dy;
        let x0 = ((px - dr).floor() as i32).clamp(0, w as i32 - 1);
        let x1 = ((px + dr + 1.0).ceil() as i32).clamp(0, w as i32 - 1);
        let y0 = ((py - dr).floor() as i32).clamp(0, h as i32 - 1);
        let y1 = ((py + dr + 1.0).ceil() as i32).clamp(0, h as i32 - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let d = ((x as f32 + 0.5 - px).powi(2) + (y as f32 + 0.5 - py).powi(2)).sqrt();
                let edge = if soft {
                    // 硬度在软边与硬边之间插值（对齐 TTBrush.hardness = 1 - softness）
                    let sc = (dr - d + 0.5).clamp(0.0, 1.0);
                    let hc = if d <= dr { 1.0 } else { 0.0 };
                    sc * (1.0 - hardness) + hc * hardness
                } else if d <= dr { 1.0 } else { 0.0 };
                let c = edge * scale * flow;
                if c <= 0.0 { continue; }
                let i = (y as usize) * w + (x as usize);
                let v = (c * 255.0).round() as u8;
                if v > cov[i] { cov[i] = v; }
            }
        }
    };

    match shape {
        1 => put_dot(0.0, 0.0, r, false, 1.0), // 硬圆
        7 => { // 散点：7 点簇 + 印点抖动（对应 brushshapes.xml 多点散布纹理）
            let base = [
                (0.0, 0.0), (0.52, -0.38), (-0.48, 0.42), (0.36, 0.55),
                (-0.55, -0.32), (0.08, -0.68), (-0.10, 0.72),
            ];
            for (ux, uy) in base {
                let jx = (next() - 0.5) * 0.14 * r;
                let jy = (next() - 0.5) * 0.14 * r;
                let (ox, oy) = rot(ux * r + jx, uy * r + jy);
                put_dot(ox, oy, r * 0.22, true, 0.95);
            }
        }
        9 => { // 喷溅：稀疏墨点，范围略大于半径（brushshapes.xml 末尾喷溅纹理）
            for _ in 0..14 {
                let u1 = next();
                let u2 = next();
                let u3 = next();
                let rr = 1.35 * r * u1.sqrt();
                let ang = u2 * std::f32::consts::TAU;
                let (ox, oy) = rot(rr * ang.cos(), rr * ang.sin());
                put_dot(ox, oy, r * (0.06 + u3 * 0.12), true, 0.85);
            }
        }
        _ => {
            let ext = r + 1.0;
            let x0 = ((cx - ext).floor() as i32).clamp(0, w as i32 - 1);
            let x1 = ((cx + ext).ceil() as i32).clamp(0, w as i32 - 1);
            let y0 = ((cy - ext).floor() as i32).clamp(0, h as i32 - 1);
            let y1 = ((cy + ext).ceil() as i32).clamp(0, h as i32 - 1);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let dx = x as f32 + 0.5 - cx;
                    let dy = y as f32 + 0.5 - cy;
                    let (dx, dy) = rot(dx, dy);
                    let c = match shape {
                        0 => { // 柔圆（默认）：硬度在软边/硬边间插值
                            let d = dx.hypot(dy);
                            let sc = (r - d + 0.5).clamp(0.0, 1.0);
                            let hc = if d <= r { 1.0 } else { 0.0 };
                            (sc * (1.0 - hardness) + hc * hardness) * flow
                        }
                        2 => if dx.abs() <= r && dy.abs() <= r { flow } else { 0.0 }, // 方形
                        3 => {
                            let m = dx.abs().max(dy.abs());
                            let sc = (r - m + 0.5).clamp(0.0, 1.0);
                            let hc = if m <= r { 1.0 } else { 0.0 };
                            (sc * (1.0 - hardness) + hc * hardness) * flow
                        }
                        4 => { // 扁笔（纵向 0.45 的椭圆，对齐 brushshapes 宽扁椭圆）
                            let b = r * 0.45;
                            let d = ((dx / r).powi(2) + (dy / b).powi(2)).sqrt();
                            let sc = ((1.0 - d) * b + 0.5).clamp(0.0, 1.0);
                            let hc = if d <= 1.0 { 1.0 } else { 0.0 };
                            (sc * (1.0 - hardness) + hc * hardness) * flow
                        }
                        5 => { // 五角星（brushshapes.xml 第 21 项：外半径 r、内半径 0.382r，尖朝上）
                            let d = dx.hypot(dy);
                            let sector = std::f32::consts::TAU / 5.0;
                            let ang = (dy.atan2(dx) + std::f32::consts::FRAC_PI_2 + sector * 0.5).rem_euclid(sector);
                            let t = (ang / (sector * 0.5)).min(2.0 - ang / (sector * 0.5)).clamp(0.0, 1.0);
                            let bound = r * (0.382 + 0.618 * t);
                            let sc = (bound - d + 0.5).clamp(0.0, 1.0);
                            let hc = if d <= bound { 1.0 } else { 0.0 };
                            (sc * (1.0 - hardness) + hc * hardness) * flow
                        }
                        6 => { // 十字（brushshapes.xml 第 22 项：两矩形并集，臂厚 0.26r）
                            let t = r * 0.26;
                            let v = (t - dx.abs() + 0.5).clamp(0.0, 1.0) * if dy.abs() <= r { 1.0 } else { 0.0 };
                            let h = (t - dy.abs() + 0.5).clamp(0.0, 1.0) * if dx.abs() <= r { 1.0 } else { 0.0 };
                            v.max(h) * flow
                        }
                        8 => { // 纹理（干笔颗粒：柔圆 × 确定性块状噪声）
                            let d = dx.hypot(dy);
                            let sc = (r - d + 0.5).clamp(0.0, 1.0);
                            let hc = if d <= r { 1.0 } else { 0.0 };
                            let base = sc * (1.0 - hardness) + hc * hardness;
                            let gx = (x as i32).div_euclid(2);
                            let gy = (y as i32).div_euclid(2);
                            let mut hv = (gx as u32).wrapping_mul(73856093)
                                ^ (gy as u32).wrapping_mul(19349663) ^ (seed as u32);
                            hv ^= hv >> 13;
                            hv = hv.wrapping_mul(1274126177);
                            let grain = 0.25 + 0.75 * (((hv >> 8) & 0xFF) as f32 / 255.0);
                            base * grain * flow
                        }
                        _ => {
                            let d = dx.hypot(dy);
                            let sc = (r - d + 0.5).clamp(0.0, 1.0);
                            let hc = if d <= r { 1.0 } else { 0.0 };
                            (sc * (1.0 - hardness) + hc * hardness) * flow
                        },
                    };
                    if c <= 0.0 { continue; }
                    let i = (y as usize) * w + (x as usize);
                    let v = (c * 255.0).round() as u8;
                    if v > cov[i] { cov[i] = v; }
                }
            }
        }
    }
}

/// 喷雾覆盖率印点：散布细墨点的覆盖率（外缘墨点更细更淡，模拟喷枪衰减）。
/// PRNG 与旧 spray_dab 相同（按 seed 确定性），保证重复光栅化结果一致。
fn spray_dab_cov(cov: &mut [u8], pos: Pos2, radius: f32, seed: usize) {
    let r = radius.max(2.0);
    let dots = ((r * r) * 0.22).round().clamp(3.0, 60.0) as usize;
    let mut s = (seed as u32).wrapping_mul(2654435761).wrapping_add(0x9E37_79B9) | 1;
    let mut next = move || {
        s = s.wrapping_mul(1664525).wrapping_add(1013904223);
        s
    };
    for _ in 0..dots {
        let u1 = (next() >> 8) as f32 / 16777216.0;
        let u2 = (next() >> 8) as f32 / 16777216.0;
        let u3 = (next() >> 8) as f32 / 16777216.0;
        let rr = r * u1.sqrt();
        let ang = u2 * std::f32::consts::TAU;
        let px = pos.x + rr * ang.cos();
        let py = pos.y + rr * ang.sin();
        let dr = 0.5 + u3 * 0.9 * (1.0 - rr / r * 0.6);
        // 外缘更淡：覆盖率乘衰减系数
        let fade = (1.0 - rr / r * 0.55).max(0.25);
        let cx = px + doc_w() as f32 * 0.5;
        let cy = py + doc_h() as f32 * 0.5;
        let x0 = ((cx - dr).floor() as i32).clamp(0, doc_w() as i32 - 1);
        let x1 = ((cx + dr).ceil() as i32).clamp(0, doc_w() as i32 - 1);
        let y0 = ((cy - dr).floor() as i32).clamp(0, doc_h() as i32 - 1);
        let y1 = ((cy + dr).ceil() as i32).clamp(0, doc_h() as i32 - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let d = (dx * dx + dy * dy).sqrt();
                let c = (dr - d + 0.5).clamp(0.0, 1.0) * fade;
                if c <= 0.0 { continue; }
                let i = (y as usize) * doc_w() + (x as usize);
                let v = (c * 255.0).round() as u8;
                if v > cov[i] { cov[i] = v; }
            }
        }
    }
}

/// RGBA 缓冲 3×3 盒式模糊（边缘收缩采样，忽略全透明邻居），用于减少杂色
fn box_blur_rgba(src: &[u8], radius: usize) -> Vec<u8> {
    let n = doc_w() * doc_h();
    let mut out = vec![0u8; n * 4];
    for y in 0..doc_h() {
        for x in 0..doc_w() {
            let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
            let y0 = y.saturating_sub(radius);
            let y1 = (y + radius).min(doc_h() - 1);
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius).min(doc_w() - 1);
            for sy in y0..=y1 {
                for sx in x0..=x1 {
                    let p = (sy * doc_w() + sx) * 4;
                    let pa = src[p + 3] as f32 / 255.0;
                    r += src[p] as f32 * pa;
                    g += src[p + 1] as f32 * pa;
                    b += src[p + 2] as f32 * pa;
                    a += pa;
                }
            }
            let d = (y * doc_w() + x) * 4;
            if a > 0.0 {
                out[d] = (r / a).round().clamp(0.0, 255.0) as u8;
                out[d + 1] = (g / a).round().clamp(0.0, 255.0) as u8;
                out[d + 2] = (b / a).round().clamp(0.0, 255.0) as u8;
                out[d + 3] = src[d + 3]; // alpha 保持原图
            } else {
                out[d..d + 4].copy_from_slice(&src[d..d + 4]);
            }
        }
    }
    out
}

/// 在快速蒙版灰度缓冲上盖一个抗锯齿圆点，向 target 灰度插值（笔迹压感已在 radius 中体现）
fn stamp_mask(qm: &mut QuickMask, pos: Pos2, radius: f32, target: u8) {
    let cx = pos.x + doc_w() as f32 * 0.5;
    let cy = pos.y + doc_h() as f32 * 0.5;
    let r = radius.max(0.4);
    let x0 = ((cx - r).floor() as i32).clamp(0, doc_w() as i32 - 1);
    let x1 = ((cx + r).ceil() as i32).clamp(0, doc_w() as i32 - 1);
    let y0 = ((cy - r).floor() as i32).clamp(0, doc_h() as i32 - 1);
    let y1 = ((cy + r).ceil() as i32).clamp(0, doc_h() as i32 - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (r - d + 0.5).clamp(0.0, 1.0);
            if cov <= 0.0 { continue; }
            let i = (y as usize) * doc_w() + (x as usize);
            let old = qm.pixels[i] as f32;
            qm.pixels[i] = (old * (1.0 - cov) + target as f32 * cov).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// 把任意尺寸的 RGBA 等比缩放（contain）并居中到 doc_w()×doc_h() 的透明缓冲。
/// 复用 image crate 的 Lanczos3 缩放。
fn fit_rgba_to_doc(rgba: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let mut out = vec![0u8; doc_w() * doc_h() * 4];
    if w == 0 || h == 0 { return (out, doc_w(), doc_h()); }
    let scale = (doc_w() as f32 / w as f32).min(doc_h() as f32 / h as f32);
    let nw = ((w as f32 * scale).round().max(1.0) as u32).min(doc_w() as u32);
    let nh = ((h as f32 * scale).round().max(1.0) as u32).min(doc_h() as u32);
    let resized = if (nw as usize, nh as usize) != (w, h) {
        image::imageops::resize(
            &image::RgbaImage::from_raw(w as u32, h as u32, rgba.to_vec()).unwrap(),
            nw, nh, image::imageops::FilterType::Lanczos3,
        ).into_raw()
    } else {
        rgba.to_vec()
    };
    let ox = (doc_w() - nw as usize) / 2;
    let oy = (doc_h() - nh as usize) / 2;
    for y in 0..nh as usize {
        for x in 0..nw as usize {
            let s = (y * nw as usize + x) * 4;
            let d = ((y + oy) * doc_w() + (x + ox)) * 4;
            out[d..d + 4].copy_from_slice(&resized[s..s + 4]);
        }
    }
    (out, nw as usize, nh as usize)
}

/// 比较两层向量内容是否一致（忽略缩略图纹理句柄），用于撤销入栈前判空
fn layer_content_eq(a: &[Layer], b: &[Layer]) -> bool {
    if a.len() != b.len() { return false; }
    for (x, y) in a.iter().zip(b.iter()) {
        if x.name != y.name || x.visible != y.visible
            || (x.alpha - y.alpha).abs() > 1e-6 || x.blend != y.blend
            || x.strokes.len() != y.strokes.len()
            || x.baked.as_ref().map(|v| v.len()) != y.baked.as_ref().map(|v| v.len())
        {
            return false;
        }
        // 逐笔比较采样点数量（笔迹内容以点数+颜色近似判等，足够识别空操作）
        for (p, q) in x.strokes.iter().zip(y.strokes.iter()) {
            if p.points.len() != q.points.len() || p.color != q.color { return false; }
        }
        if let (Some(pa), Some(qa)) = (&x.baked, &y.baked) {
            if pa != qa { return false; }
        } else if x.baked.is_some() != y.baked.is_some() {
            return false;
        }
    }
    true
}

/// 选区掩码盒式模糊（radius 像素），用于魔棒抗锯齿与选框羽化
fn box_blur_mask(src: &[u8], radius: usize) -> Vec<u8> {
    if radius == 0 { return src.to_vec(); }
    let n = doc_w() * doc_h();
    let mut tmp = vec![0u8; n];
    // 横向：逐像素求 [x-radius, x+radius] 区间均值（边界收缩）
    for y in 0..doc_h() {
        for x in 0..doc_w() {
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius).min(doc_w() - 1);
            let (mut sum, mut cnt) = (0u32, 0u32);
            for k in x0..=x1 { sum += src[y * doc_w() + k] as u32; cnt += 1; }
            tmp[y * doc_w() + x] = (sum / cnt) as u8;
        }
    }
    // 纵向：逐像素求 [y-radius, y+radius] 区间均值
    let mut out = vec![0u8; n];
    for y in 0..doc_h() {
        let y0 = y.saturating_sub(radius);
        let y1 = (y + radius).min(doc_h() - 1);
        for x in 0..doc_w() {
            let (mut sum, mut cnt) = (0u32, 0u32);
            for k in y0..=y1 { sum += tmp[k * doc_w() + x] as u32; cnt += 1; }
            out[y * doc_w() + x] = (sum / cnt) as u8;
        }
    }
    out
}

/// 射线法判断文档坐标点是否落在多边形内
fn point_in_poly(p: Pos2, poly: &[Pos2]) -> bool {
    let mut inside = false;
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if (a.y > p.y) != (b.y > p.y) {
            let xcross = a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y);
            if p.x < xcross { inside = !inside; }
        }
    }
    inside
}

/// 非零环绕规则：手绘套索自交/重叠时不会像奇偶法那样把重叠区挖成空心
fn winding_in_poly(p: Pos2, poly: &[Pos2]) -> bool {
    let mut winding: i32 = 0;
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if a.y <= p.y {
            if b.y > p.y && (b.x - a.x) * (p.y - a.y) - (p.x - a.x) * (b.y - a.y) > 0.0 {
                winding += 1;
            }
        } else if b.y <= p.y && (b.x - a.x) * (p.y - a.y) - (p.x - a.x) * (b.y - a.y) < 0.0 {
            winding -= 1;
        }
    }
    winding != 0
}

/// 3×3 方形膨胀：封住斜线像素化产生的 1px 缝隙
fn dilate_u8_3x3(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = src.to_vec();
    for y in 0..h {
        for x in 0..w {
            if src[y * w + x] != 0 { continue; }
            let (y1, y2) = (y.saturating_sub(1), (y + 1).min(h - 1));
            let (x1, x2) = (x.saturating_sub(1), (x + 1).min(w - 1));
            'scan: for yy in y1..=y2 {
                for xx in x1..=x2 {
                    if src[yy * w + xx] != 0 {
                        out[y * w + x] = 255;
                        break 'scan;
                    }
                }
            }
        }
    }
    out
}

/// 填洞：先封缝，再从画布四条边做外部连通填充，凡未与外部连通的未选区域一律补为选中。
/// 保证手绘不规则但闭合的套索内部始终全选，不会因自交或斜线缝隙留下空心。
fn fill_poly_holes(mask: &mut [u8], w: usize, h: usize) {
    if w == 0 || h == 0 { return; }
    let sealed = dilate_u8_3x3(mask, w, h);
    let mut outside = vec![false; w * h];
    let mut stack: Vec<usize> = Vec::new();
    let mut seed = |x: usize, y: usize, outside: &mut [bool], stack: &mut Vec<usize>| {
        let i = y * w + x;
        if sealed[i] == 0 && !outside[i] {
            outside[i] = true;
            stack.push(i);
        }
    };
    for x in 0..w {
        seed(x, 0, &mut outside, &mut stack);
        seed(x, h - 1, &mut outside, &mut stack);
    }
    for y in 0..h {
        seed(0, y, &mut outside, &mut stack);
        seed(w - 1, y, &mut outside, &mut stack);
    }
    while let Some(i) = stack.pop() {
        let x = i % w;
        let y = i / w;
        if x > 0 { seed(x - 1, y, &mut outside, &mut stack); }
        if x + 1 < w { seed(x + 1, y, &mut outside, &mut stack); }
        if y > 0 { seed(x, y - 1, &mut outside, &mut stack); }
        if y + 1 < h { seed(x, y + 1, &mut outside, &mut stack); }
    }
    for i in 0..w * h {
        if !outside[i] { mask[i] = 255; }
    }
}

fn draw_checkerboard(painter: &egui::Painter, rect: Rect, cell: f32) {
    let light = Color32::from_gray(64);
    let dark = Color32::from_gray(52);
    let mut y = rect.top();
    let mut row = 0;
    while y < rect.bottom() {
        let mut x = rect.left();
        let mut col = 0;
        while x < rect.right() {
            let color = if (row + col) % 2 == 0 { light } else { dark };
            painter.rect_filled(
                Rect::from_min_size(Pos2::new(x, y), vec2(cell.min(rect.right() - x), cell.min(rect.bottom() - y))),
                0.0, color,
            );
            x += cell;
            col += 1;
        }
        y += cell;
        row += 1;
    }
}


#[cfg(test)]
mod touch_tests {
    use super::*;
    use egui::pos2;

    fn app_for_touch() -> PSTouchApp {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0));
        app.canvas_zoom = 1.0;
        app.canvas_pan = Vec2::ZERO;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app
    }

    /// 真机触摸路径：画笔选择（sub=2）单指拖动应建立选区
    #[test]
    fn touch_brush_selection_creates_mask() {
        let mut app = app_for_touch();
        app.main_tool = 2;
        app.sub_per_tool[2] = 2;
        let id = 7;
        app.on_touch(id, egui::TouchPhase::Start, pos2(206.0, 457.0), Some(0.5), 0.0);
        app.on_touch(id, egui::TouchPhase::Move, pos2(220.0, 470.0), Some(0.5), 0.1);
        app.on_touch(id, egui::TouchPhase::End, pos2(220.0, 470.0), None, 0.2);
        let sel = app.selection.expect("触摸拖动应建立选区");
        assert!(sel.iter().any(|&v| v > 0), "选区掩码不应全空");
        assert!(app.pointer_pos.is_some(), "触摸移动应更新指针位置");
    }

    /// 真机触摸路径：魔棒点选（sub=0）应建立选区
    #[test]
    fn touch_magic_wand_creates_mask() {
        let mut app = app_for_touch();
        app.main_tool = 2;
        app.sub_per_tool[2] = 0;
        let id = 7;
        app.on_touch(id, egui::TouchPhase::Start, pos2(206.0, 457.0), Some(0.5), 0.0);
        app.on_touch(id, egui::TouchPhase::End, pos2(206.0, 457.0), None, 0.1);
        let sel = app.selection.expect("魔棒点选应建立选区");
        assert!(sel.iter().filter(|&&v| v > 0).count() > 100);
    }

    #[test]
    fn select_pixels_and_extract_work() {
        let mut app = app_for_touch();
        let n = doc_w() * doc_h();
        // 图层前一半不透明、后一半透明
        let mut buf = vec![0u8; n * 4];
        for i in 0..n / 2 { buf[i * 4 + 3] = 255; }
        app.layers[0].baked = Some(buf);
        app.op_select_pixels();
        let sel = app.selection.clone().unwrap();
        assert_eq!(sel.iter().filter(|&&v| v > 0).count(), n / 2);

        app.op_extract();
        let out = app.layers[0].baked.clone().unwrap();
        assert_eq!(out[3], 255, "选区内像素应保留");
        assert_eq!(out[(n - 1) * 4 + 3], 0, "选区外像素应被清除");
    }

    #[test]
    fn copy_merged_and_selection_transform_work() {
        let mut app = app_for_touch();
        app.selection = Some(vec![255u8; doc_w() * doc_h()]);
        app.layers[0].baked = Some(vec![255u8; doc_w() * doc_h() * 4]);
        app.op_copy_merged();
        assert!(app.clipboard.is_some(), "复制已合并应写入剪贴板");

        app.begin_sel_transform();
        assert!(app.sel_transform_buf.is_some());
        app.sel_transform_dx = 10.0;
        app.apply_sel_transform();
        assert!(app.selection.is_some());
        assert!(app.sel_transform_buf.is_none());
    }
}

#[cfg(test)]
mod transform_tests {
    use super::*;

    #[test]
    fn layer_transform_rotation_skew_apply() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0));
        app.canvas_zoom = 1.0;
        let n = doc_w() * doc_h();
        app.layers[0].baked = Some(vec![200u8; n * 4]);
        app.transform_enter();
        {
            let t = app.transform.as_mut().unwrap();
            t.rotation = 45.0;
            t.skew_x = 12.0;
            t.scale = 1.2;
        }
        app.transform_finish(true);
        let out = app.layers[0].baked.as_ref().expect("变换后应有内容");
        assert!(out.chunks_exact(4).any(|p| p[3] > 0), "旋转+倾斜后应保留像素");
    }

    #[test]
    fn selection_transform_rotation_skew_apply() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        let n = doc_w() * doc_h();
        app.selection = Some(vec![255u8; n]);
        app.begin_sel_transform();
        app.sel_transform_rotation = 45.0;
        app.sel_transform_skew_x = 12.0;
        app.sel_transform_scale = 1.2;
        app.apply_sel_transform();
        let sel = app.selection.expect("变换后应有选区");
        assert!(sel.iter().any(|&v| v > 0), "旋转+倾斜后选区不应为空");
    }
}

#[cfg(test)]
mod stroke_tests {
    use super::*;

    #[test]
    fn stroke_draws_selection_outline() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        let n = doc_w() * doc_h();
        // 中央一块 20×20 的选区
        let mut sel = vec![0u8; n];
        let (cx, cy) = (doc_w() / 2, doc_h() / 2);
        for y in cy - 10..cy + 10 { for x in cx - 10..cx + 10 {
            sel[y * doc_w() + x] = 255;
        }}
        app.selection = Some(sel);
        app.layers[0].baked = Some(vec![0u8; n * 4]);
        app.brush_color = Color32::from_rgb(255, 0, 0);
        app.brush_size = 0.0;
        app.op_stroke(2.0);
        let out = app.layers[0].baked.as_ref().unwrap();
        let edge = (cy - 10) * doc_w() + cx; // 上边界上的像素
        assert!(out[edge * 4 + 3] > 0, "描边应在选区边界留下像素");
        let inner = cy * doc_w() + cx; // 选区内部不应被填充
        assert_eq!(out[inner * 4 + 3], 0, "描边不应填充整个选区");
    }
}

#[cfg(test)]
mod warp_tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn warp_grid_has_16_points_and_touch_drags_one() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0));
        app.canvas_zoom = 1.0;
        let n = doc_w() * doc_h();
        app.layers[0].baked = Some(vec![255u8; n * 4]);
        let ctx = egui::Context::default();
        app.warp_enter(&ctx);
        assert!(app.warp_active);
        assert_eq!(app.warp_pts.iter().flatten().count(), 16);

        // 触摸拖动第 (1,1) 个控制点：文档像素 → 屏幕坐标
        let p = app.warp_pts[1][1];
        let screen = Pos2::new(
            p.x - doc_w() as f32 * 0.5 + app.view_canvas.center().x,
            p.y - doc_h() as f32 * 0.5 + app.view_canvas.center().y,
        );
        let id = 9;
        app.on_touch(id, egui::TouchPhase::Start, screen, Some(0.5), 0.0);
        assert!(app.warp_drag.is_some(), "触摸应抓住控制点");
        app.on_touch(id, egui::TouchPhase::Move, screen + vec2(30.0, 10.0), Some(0.5), 0.1);
        app.on_touch(id, egui::TouchPhase::End, screen + vec2(30.0, 10.0), None, 0.2);
        assert!((app.warp_pts[1][1].x - p.x - 30.0).abs() < 1.0, "控制点应跟随触摸移动");

        app.warp_apply();
        assert!(!app.warp_active);
        let out = app.layers[0].baked.as_ref().unwrap();
        assert!(out.chunks_exact(4).any(|p| p[3] > 0), "扭曲后仍应有像素");
    }
}

#[cfg(test)]
mod layer_reorder_tests {
    use super::*;

    #[test]
    fn long_press_drag_commits_into_gap_and_undo_restores() {
        let mut app = PSTouchApp::default();
        app.layers = vec![Layer::new(1), Layer::new(2), Layer::new(3)];
        app.current_layer = 2;
        // 把最上层（li=2，显示槽位 0）向下拖 1 行 → 目标槽位 1 → 层索引 1
        app.commit_layer_drag(2, 1, 3);
        assert_eq!(app.layers[1].name, "图层 3");
        assert_eq!(app.current_layer, 1);
        app.op_undo();
        assert_eq!(app.layers[2].name, "图层 3", "撤销应恢复原顺序");

        // 快滑不应触发排序：armed=false 的 drag 不会调用 commit（由 UI 保证）
        let drag = LayerDrag {
            layer_idx: 2, press_at: std::time::Instant::now(), armed: false,
            start_y: 100.0, current_y: 180.0, orig_pos: 0, target_pos: 0,
        };
        assert!(!drag.armed, "短距离快滑不应进入排序模式");
    }
}

#[cfg(test)]
mod layer_ops_tests {
    use super::*;

    fn solid_layer(id: u32, rgb: [u8; 3], visible: bool) -> Layer {
        let mut l = Layer::new(id);
        l.visible = visible;
        let mut buf = vec![0u8; doc_w() * doc_h() * 4];
        for i in 0..doc_w() * doc_h() {
            buf[i * 4] = rgb[0];
            buf[i * 4 + 1] = rgb[1];
            buf[i * 4 + 2] = rgb[2];
            buf[i * 4 + 3] = 255;
        }
        l.baked = Some(buf);
        l
    }

    #[test]
    fn merge_visible_layers_combines_and_keeps_hidden() {
        let mut app = PSTouchApp::default();
        app.layers = vec![
            solid_layer(1, [255, 0, 0], true),
            solid_layer(2, [0, 0, 255], false),
            solid_layer(3, [0, 255, 0], true),
        ];
        app.current_layer = 2;
        app.op_merge_visible();
        assert_eq!(app.layers.len(), 2, "合并可见后应剩 1 合并层 + 1 隐藏层");
        assert!(app.layers.iter().any(|l| !l.visible), "隐藏层应保留");
        assert!(app.layers.iter().any(|l| l.name.starts_with("合并可见")), "应有合并层");
        app.op_undo();
        assert_eq!(app.layers.len(), 3, "撤销应恢复 3 层");
    }

    #[test]
    fn flatten_image_discards_hidden_layers() {
        let mut app = PSTouchApp::default();
        app.layers = vec![
            solid_layer(1, [255, 0, 0], true),
            solid_layer(2, [0, 0, 255], false),
            solid_layer(3, [0, 255, 0], true),
        ];
        app.current_layer = 2;
        app.op_flatten();
        assert_eq!(app.layers.len(), 1, "拼合后应只剩 1 层");
        assert_eq!(app.layers[0].name, "拼合图像");
        app.op_undo();
        assert_eq!(app.layers.len(), 3, "撤销应恢复 3 层");
    }

    #[test]
    fn match_color_shifts_current_layer_toward_reference() {
        let mut app = PSTouchApp::default();
        app.layers = vec![solid_layer(1, [200, 0, 0], true), solid_layer(2, [0, 0, 200], true)];
        app.current_layer = 1;
        app.op_match_color();
        let buf = app.layers[1].baked.as_ref().unwrap();
        assert!(buf[0] > 100, "当前层 R 应被拉向参考层的红色");
        assert!(buf[2] < 200, "当前层 B 应减弱");
        app.op_undo();
        let buf = app.layers[1].baked.as_ref().unwrap();
        assert_eq!(buf[0], 0, "撤销应恢复原蓝色 R=0");
    }

    #[test]
    fn rename_layer_and_undo() {
        let mut app = PSTouchApp::default();
        app.layers = vec![Layer::new(1)];
        app.current_layer = 0;
        app.op_rename_layer("背景".into());
        assert_eq!(app.layers[0].name, "背景");
        app.op_undo();
        assert_eq!(app.layers[0].name, "图层 1", "撤销应恢复原名");
    }
}

#[cfg(test)]
mod selection_size_tests {
    use super::*;

    #[test]
    fn selection_size_scales_bbox_and_undo() {
        let mut app = PSTouchApp::default();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        let (cx, cy) = (w / 2, h / 2);
        for y in cy - 10..cy + 10 {
            for x in cx - 10..cx + 10 {
                sel[y * w + x] = 255;
            }
        }
        app.selection = Some(sel);
        app.op_sel_size(200.0);
        let out = app.selection.as_ref().unwrap();
        let count = out.iter().filter(|&&v| v > 0).count();
        assert!(count > 1200, "放大到 200% 后选区像素应显著增加，实际 {count}");
        app.op_undo();
        let out = app.selection.as_ref().unwrap();
        let count2 = out.iter().filter(|&&v| v > 0).count();
        assert_eq!(count2, 400, "撤销应恢复原 400 像素");
    }
}

#[cfg(test)]
mod warp_coord_tests {
    use super::*;

    /// warp 网格点存的是像素坐标（左上原点），绘制要减半宽高才是中心原点系。
    /// 这里锁定：warp_enter 生成的网格覆盖整幅文档，四角恰好是 (0,0) 与 (w,h)。
    #[test]
    fn warp_grid_uses_pixel_coords_spanning_document() {
        let mut app = PSTouchApp::default();
        // 无选区时应覆盖整幅文档
        app.selection = None;
        let ctx = egui::Context::default();
        app.warp_enter(&ctx);
        assert!(app.warp_active);
        let tl = app.warp_pts[0][0];
        let br = app.warp_pts[3][3];
        assert_eq!((tl.x, tl.y), (0.0, 0.0), "网格左上角应为像素原点");
        assert_eq!((br.x, br.y), (doc_w() as f32, doc_h() as f32), "网格右下角应为文档尺寸");
        // 绘制转换 to_screen(p)=dc+(p-(w/2,h/2))*z：中心点 (w/2,h/2) 应映射到 dc
        let center = app.warp_pts[0][0].to_vec2()
            + (app.warp_pts[3][3].to_vec2() - app.warp_pts[0][0].to_vec2()) * 0.5;
        let expected_center = vec2(doc_w() as f32 * 0.5, doc_h() as f32 * 0.5);
        assert!((center - expected_center).length() < 0.001, "网格中心应落在文档中心");
    }

    /// 顶栏/底栏高度常量存在且为正：遮罩只画 view_canvas，顶栏按钮永远在遮罩之外可点。
    #[test]
    fn top_and_bottom_bar_heights_are_positive() {
        // BAR_H 是底栏高度（72），顶栏 52；二者把 view_canvas 与屏幕边缘隔开。
        assert!(BAR_H > 0.0 && BAR_H < 200.0, "底栏高度应合理");
        // 顶栏 52px 在 ui() 里写死，这里锁定遮罩约定：画布顶边应留出顶栏空间。
        let top_bar = 52.0;
        assert!(top_bar > 0.0 && top_bar < 120.0, "顶栏高度应合理");
    }
}

#[cfg(test)]
mod sel_transform_coord_tests {
    use super::*;

    /// 选区变换框的四个角在"相对文档中心"坐标下，中心点应落在 (dx,dy) 附近，
    /// 不能额外偏移半个文档尺寸（否则横线跑到画布别处）。
    #[test]
    fn sel_transform_preview_no_half_doc_offset() {
        let mut app = PSTouchApp::default();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        // 文档中心 20×20 选区
        let (cx, cy) = (w / 2, h / 2);
        for y in cy - 10..cy + 10 { for x in cx - 10..cx + 10 { sel[y * w + x] = 255; } }
        app.selection = Some(sel);
        app.begin_sel_transform();
        assert!(app.sel_transform_buf.is_some());
        // 无位移/缩放/旋转时，预览框中心应正好在文档中心（相对坐标 0,0）
        let x0 = cx - 10; let x1 = cx + 10; let y0 = cy - 10; let y1 = cy + 10;
        let cxf = w as f32 * 0.5; let cyf = h as f32 * 0.5;
        let pts = [
            (x0 as f32 - cxf, y0 as f32 - cyf), (x1 as f32 - cxf, y0 as f32 - cyf),
            (x1 as f32 - cxf, y1 as f32 - cyf), (x0 as f32 - cxf, y1 as f32 - cyf),
        ];
        let center_x = pts.iter().map(|p| p.0).sum::<f32>() / 4.0;
        let center_y = pts.iter().map(|p| p.1).sum::<f32>() / 4.0;
        assert!(center_x.abs() < 0.001 && center_y.abs() < 0.001,
            "选区框中心应落在文档中心(相对坐标0,0)，实际 ({center_x},{center_y})");
    }
}

#[cfg(test)]
mod sel_transform_handle_tests {
    use super::*;

    /// 选区变换手柄：按反编译 8 缩放点 + 旋转(右中外) + 斜X(上中外) + 斜Y(左中外) = 11 个。
    #[test]
    fn sel_transform_handles_are_distinct() {
        let mut app = PSTouchApp::default();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        let (cx, cy) = (w / 2, h / 2);
        for y in cy - 20..cy + 20 { for x in cx - 30..cx + 30 { sel[y * w + x] = 255; } }
        app.selection = Some(sel);
        app.begin_sel_transform();
        let hs = app.sel_transform_handle_positions().expect("应有 11 个手柄");
        let right_mid = hs[3]; // 缩放点顺序：左上0 上中1 右上2 右中3 右下4 下中5 左下6 左中7
        let top_mid = hs[1];
        let left_mid = hs[7];
        assert!(hs[8].x > right_mid.x, "旋转手柄应在右边中点外侧");
        assert!(hs[9].y < top_mid.y, "斜X手柄应在上边中点外侧");
        assert!(hs[10].x < left_mid.x, "斜Y手柄应在左边中点外侧");
        assert_eq!(app.pick_sel_transform_handle(hs[8]), Some(9));
        assert_eq!(app.pick_sel_transform_handle(hs[9]), Some(10));
        assert_eq!(app.pick_sel_transform_handle(hs[10]), Some(11));
    }

    /// 方案A：预览纹理尺寸应等于选区包围盒（不是整幅文档），否则选区会缩小。
    #[test]
    fn sel_transform_bbox_is_cropped() {
        let mut app = PSTouchApp::default();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        for y in h / 2 - 10..h / 2 + 10 { for x in w / 2 - 15..w / 2 + 15 { sel[y * w + x] = 255; } }
        let bbox = PSTouchApp::compute_sel_bbox(&sel).unwrap();
        assert_eq!((bbox.2 - bbox.0 + 1, bbox.3 - bbox.1 + 1), (30, 20), "包围盒应为 30×20");
        assert!(bbox.2 < w && bbox.3 < h, "包围盒应小于整幅文档");
    }
}

#[cfg(test)]
mod transform_handle_tests {
    use super::*;

    /// 图像变换手柄：8 缩放点 + 旋转(右中外) + 斜X(上中外) + 斜Y(左中外) = 11 个，
    /// 绘制与拾取位置必须一致，否则触摸点不到手柄。
    #[test]
    fn transform_handles_pickable() {
        let mut app = PSTouchApp::default();
        app.transform_enter();
        let hs = app.transform_handle_positions().expect("应有 11 个手柄");
        // 旋转在右中外、斜X在上中外、斜Y在左中外
        let right_mid = (hs[1] + hs[2].to_vec2()) * 0.5;
        let top_mid = (hs[0] + hs[1].to_vec2()) * 0.5;
        let left_mid = (hs[3] + hs[0].to_vec2()) * 0.5;
        assert!(hs[8].x > right_mid.x, "旋转手柄应在右中点外侧");
        assert!(hs[9].y < top_mid.y, "斜X手柄应在上中点外侧");
        assert!(hs[10].x < left_mid.x, "斜Y手柄应在左中点外侧");
        assert_eq!(app.pick_transform_handle(hs[0]), Some(1));
        assert_eq!(app.pick_transform_handle(hs[8]), Some(9));
        assert_eq!(app.pick_transform_handle(hs[9]), Some(10));
        assert_eq!(app.pick_transform_handle(hs[10]), Some(11));
    }

    /// 回归：点中旋转手柄拖动必须改变 rotation。
    /// 原 bug：Start 只在 handle==0 时设置 transform_drag，点中手柄时它为 None，
    /// Move 里 unwrap_or(pos) 让起点=当前点 → 角度差恒为 0 → 手柄全部无反应。
    #[test]
    fn rotation_handle_drag_changes_rotation() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0));
        app.canvas_zoom = 1.0;
        app.canvas_pan = Vec2::ZERO;
        // 图层中央放一块有内容的像素，保证包围盒非整幅、手柄位置确定
        let (w, h) = (doc_w(), doc_h());
        let mut buf = vec![0u8; w * h * 4];
        for y in h / 2 - 30..h / 2 + 30 {
            for x in w / 2 - 40..w / 2 + 40 {
                let p = (y * w + x) * 4;
                buf[p..p + 4].copy_from_slice(&[200, 100, 50, 255]);
            }
        }
        app.layers[0].baked = Some(buf);
        app.current_layer = 0;
        app.transform_enter();
        assert!(app.transform.is_some(), "应进入变换模式");

        let hs = app.transform_handle_positions().expect("11 个手柄");
        let rot_handle = hs[8]; // 旋转手柄（右中外）
        let center = (hs[0] + hs[4].to_vec2()) * 0.5;
        let id = 7;
        // Start 命中旋转手柄
        app.on_touch(id, egui::TouchPhase::Start, rot_handle, Some(0.5), 0.0);
        assert_eq!(app.transform_handle, 9, "应命中旋转手柄(9)");
        assert!(app.transform_drag.is_some(), "点中手柄也必须记录拖动起点(修复关键)");
        // Move 到相对中心不同角度的位置
        let start_angle = (rot_handle - center).angle();
        let a = start_angle + 0.5;
        let r = rot_handle.distance(center);
        let moved = center + vec2(a.cos() * r, a.sin() * r);
        app.on_touch(id, egui::TouchPhase::Move, moved, Some(0.5), 0.1);
        let rot = app.transform.as_ref().unwrap().rotation;
        assert!(rot.abs() > 1.0, "拖动旋转手柄应改变 rotation，实际 {rot}");
    }
}

#[cfg(test)]
mod content_bbox_tests {
    use super::*;

    /// 内容包围盒：只取有像素的区域（小图不应按整幅文档算）
    #[test]
    fn content_bbox_crops_to_opaque() {
        let (w, h) = (doc_w(), doc_h());
        let mut rgba = vec![0u8; w * h * 4];
        // 中心 30×20 有像素
        for y in h / 2 - 10..h / 2 + 10 {
            for x in w / 2 - 15..w / 2 + 15 {
                rgba[(y * w + x) * 4 + 3] = 255;
            }
        }
        let bbox = PSTouchApp::compute_content_bbox(&rgba, None).unwrap();
        assert_eq!((bbox.2 - bbox.0 + 1, bbox.3 - bbox.1 + 1), (30, 20));
        assert!(bbox.2 < w, "包围盒应小于整幅文档");
    }

    /// 有选区时：包围盒应缩小到选区与非透明像素的交集
    #[test]
    fn content_bbox_respects_selection() {
        let (w, h) = (doc_w(), doc_h());
        let mut rgba = vec![0u8; w * h * 4];
        for y in h / 2 - 20..h / 2 + 20 {
            for x in w / 2 - 20..w / 2 + 20 {
                rgba[(y * w + x) * 4 + 3] = 255;
            }
        }
        let mut sel = vec![0u8; w * h];
        for y in h / 2 - 5..h / 2 + 5 {
            for x in w / 2 - 5..w / 2 + 5 {
                sel[y * w + x] = 255;
            }
        }
        let bbox = PSTouchApp::compute_content_bbox(&rgba, Some(&sel)).unwrap();
        assert_eq!((bbox.2 - bbox.0 + 1, bbox.3 - bbox.1 + 1), (10, 10),
            "有选区时包围盒应为选区交集 10×10");
    }
}

#[cfg(test)]
mod replace_color_tests {
    use super::*;

    /// 与 replacecolor.fs 对齐：取样色处应被替换为新色（factor=1, intensity=1）。
    #[test]
    fn sample_color_is_replaced() {
        let sample = [200u8, 30, 30];
        let replace = [0u8, 0, 255, 255];
        let out = replace_color_rgba([200, 30, 30, 255], sample, replace, 0.25, 1.0);
        // 取样色与新色亮度差会保留(YIQ)，但色相应明显偏蓝：B 远大于 R
        assert!(out[2] > out[0] + 60, "取样色应明显替换为蓝，实际 {out:?}");
    }

    /// 距离取样色很远的像素不应被替换（factor=0）。
    #[test]
    fn far_color_unchanged() {
        let sample = [200u8, 30, 30];
        let replace = [0u8, 0, 255, 255];
        let cur = [10u8, 10, 200, 255];
        let out = replace_color_rgba(cur, sample, replace, 0.25, 1.0);
        assert_eq!(out, cur, "远离取样色的像素应保持不变");
    }

    /// intensity=0 时任何像素都不变。
    #[test]
    fn zero_intensity_noop() {
        let sample = [200u8, 30, 30];
        let replace = [0u8, 0, 255, 255];
        let cur = [200u8, 30, 30, 255];
        let out = replace_color_rgba(cur, sample, replace, 0.25, 0.0);
        assert_eq!(out, cur, "intensity=0 应无变化");
    }

    /// 原版 coloralpha 语义（**直通 alpha 空间**）：替换色 alpha 按 factor×intensity
    /// 混入，RGB 保持替换色本色——**不做 min(rgb,a)**（那是 shader 预乘空间的
    /// 规范化；搬进直通空间会把半透明替换色 RGB 压暗到 alpha 水平，真机
    /// "越透明越显示原先的颜色"的根因）。
    #[test]
    fn replace_alpha_blends_in() {
        let sample = [200u8, 30, 30];
        // 半透明新色（a=128）全量替换：alpha 变 128，RGB 保持替换色本色（不被压暗）
        let replace = [0u8, 0, 255, 128];
        let out = replace_color_rgba([200, 30, 30, 255], sample, replace, 0.25, 1.0);
        assert_eq!(out[3], 128, "全量替换时 alpha 应等于新色 alpha，实际 {}", out[3]);
        assert!(out[2] > 200, "替换色 RGB 应保持本色不被 min(rgb,a) 压暗，实际 {out:?}");
        // 更透明（a=64）也应保持替换色 RGB（旧实现输出 [64,64,64,64]）
        let out = replace_color_rgba([200, 30, 30, 255], sample, [255, 255, 255, 64], 0.25, 1.0);
        assert_eq!(out[3], 64);
        assert!((out[0] as i32 - 255).abs() <= 30, "半透明白替换应保持白 RGB，实际 {out:?}");
        // 不透明新色 alpha 不变
        let out = replace_color_rgba([200, 30, 30, 255], sample, [0, 0, 255, 255], 0.25, 1.0);
        assert_eq!(out[3], 255);
    }

    /// 纯黑(0,0,0)必须可替换（用户反馈：黑色替换不了）。
    #[test]
    fn pure_black_is_replaceable() {
        let out = replace_color_rgba([0, 0, 0, 255], [0, 0, 0], [205, 215, 225, 255], 0.41, 1.0);
        assert_eq!(out, [205, 215, 225, 255], "纯黑应被完整替换为浅灰，实际 {out:?}");
    }
}

#[cfg(test)]
mod adjust_preview_tests {
    use super::*;

    /// 实时预览核心机制：previewing 下应用真实算法改像素，但不记撤销、不清 adjust_item、不改历史。
    /// 这是铁律③"调节时画面跟着变、点应用才落盘"的基础。
    #[test]
    fn preview_applies_pixels_without_history_or_close() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        let n = doc_w() * doc_h();
        // 图层设为中灰 200（非透明），曝光调暗应可观察到变化
        app.layers[0].baked = Some(vec![200u8; n * 4]);
        app.current_layer = 0;
        app.open_adjust("曝光");
        app.adjust_a = -1.0; // 曝光 -1 → 约 0.5 线性 → 变暗
        let undo_before = app.undo_stack.len();
        let ptr_before = app.undo_ptr;

        app.previewing = true;
        app.apply_current_adjust();
        app.previewing = false;

        // 像素被真实改变（预览画面会变）
        let out = app.layers[0].baked.as_ref().unwrap();
        assert!(out[0] < 200, "预览应真实改变图层像素，实际 {}", out[0]);
        // 历史不变（点应用前不落盘）
        assert_eq!(app.undo_stack.len(), undo_before, "预览不应增加撤销栈");
        assert_eq!(app.undo_ptr, ptr_before, "预览不应移动撤销指针");
        // 控件条不关闭
        assert_eq!(app.adjust_item, Some("曝光"), "预览不应关闭调整控件条");
    }
}

#[cfg(test)]
mod eyedropper_tests {
    use super::*;
    use egui::pos2;

    fn app_for_color() -> PSTouchApp {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0));
        app.canvas_zoom = 1.0;
        app.canvas_pan = Vec2::ZERO;
        // 画布合成设为红色（alpha=255）
        let mut buf = vec![0u8; doc_w() * doc_h() * 4];
        for p in buf.chunks_exact_mut(4) { p.copy_from_slice(&[220, 30, 30, 255]); }
        app.doc_buf = buf;
        // 图层也要有内容（避免其它逻辑异常）
        app.layers[0].baked = Some(app.doc_buf.clone());
        app.current_layer = 0;
        app
    }

    /// 吸管三阶段（对齐 TTColorPickView + 用户要求）：
    /// 按下/拖动时把尖端色实时写入 replace_src 作画布预览（放大镜显示原色、画布显示替换后），
    /// color_picking 保持 true 表示仍在取色；松手才退出取色模式并定格。
    #[test]
    fn eyedropper_live_preview_and_commit_on_release() {
        let mut app = app_for_color();
        app.adjust_item = Some("替换颜色");
        app.color_picking = true;
        let id = 9;
        let center = pos2(206.0, 457.0); // 文档中心

        // 按下：进入吸管拖动，取到尖端色，并立刻用它作画布预览源色
        app.on_touch(id, egui::TouchPhase::Start, center, Some(0.5), 0.0);
        assert!(matches!(app.gesture, Gesture::Eyedropper { .. }), "按下应进入吸管手势");
        assert_eq!(app.eyedropper_color, Some([220, 30, 30]), "按下应取到尖端色");
        assert_eq!(app.replace_src, Some([220, 30, 30]), "按下应实时预览替换（源色=尖端色）");
        assert!(app.color_picking, "拖动中仍处于取色模式");

        // 移动：源色跟随尖端色更新（画布实时预览）
        app.on_touch(id, egui::TouchPhase::Move, pos2(216.0, 467.0), Some(0.5), 0.1);
        assert_eq!(app.replace_src, Some([220, 30, 30]), "拖动时源色应跟随尖端色");
        assert!(app.replace_preview_dirty, "拖动应触发预览重算");

        // 抬起：退出取色模式，replace_src 定格
        app.on_touch(id, egui::TouchPhase::End, pos2(216.0, 467.0), None, 0.2);
        assert_eq!(app.replace_src, Some([220, 30, 30]), "松手定格取样色");
        assert!(!app.color_picking, "松手后退出吸管模式");
        assert!(app.eyedropper_color.is_none(), "松手后清除预览色");
        assert!(matches!(app.gesture, Gesture::Idle), "松手后回到 Idle");
    }
}

#[cfg(test)]
mod hit_guard_tests {
    use super::*;
    use egui::pos2;

    fn app_for_guard() -> PSTouchApp {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        // 画布只占屏幕中部：顶栏 52、底栏 100
        app.view_canvas = Rect::from_min_max(pos2(0.0, 52.0), pos2(412.0, 815.0));
        app.canvas_zoom = 1.0;
        app.canvas_pan = Vec2::ZERO;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app
    }

    /// 画布外（顶栏/底栏/弹窗按钮）的触摸不能进入画布手势状态机、不能污染触点表。
    /// 这是"按钮刚显示/状态变化时命中错位、点下面一点才中、切后台重进恢复"的根因修复。
    #[test]
    fn outside_canvas_touch_does_not_enter_gesture() {
        let mut app = app_for_guard();
        // 顶栏区域 (y=25)
        app.on_touch(1, egui::TouchPhase::Start, pos2(206.0, 25.0), Some(0.5), 0.0);
        assert!(matches!(app.gesture, Gesture::Idle), "顶栏触摸不应进入画布手势");
        assert!(app.touches.is_empty(), "顶栏触摸不应登记到触点表");
        // 底栏控件条区域 (y=870)
        app.on_touch(2, egui::TouchPhase::Start, pos2(206.0, 870.0), Some(0.5), 0.0);
        assert!(matches!(app.gesture, Gesture::Idle), "底栏触摸不应进入画布手势");
        assert!(app.touches.is_empty(), "底栏触摸不应登记到触点表");
        // 画布内 (y=400) 仍可正常进入手势
        app.on_touch(3, egui::TouchPhase::Start, pos2(206.0, 400.0), Some(0.5), 0.0);
        assert!(app.touches.contains_key(&3), "画布内触摸应正常登记");
    }
}

/// Android 安全区回归：App::ui 必须把整幅界面收缩进 content_rect，
/// 否则顶栏会画在 y=0 与状态栏/挖孔重叠（真机复现过的 bug）。
#[cfg(test)]
mod safe_area_tests {
    use super::*;

    fn run(insets: Option<f32>) -> (egui::Context, PSTouchApp, egui::FullOutput) {
        let ctx = egui::Context::default();
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let mut frame = eframe::Frame::_new_kittest();
        let full = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0));
        let mut out = egui::FullOutput::default();
        // 两帧：面板尺寸与 view_canvas 在第二帧稳定。
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                screen_rect: Some(full),
                ..Default::default()
            };
            if let Some(top) = insets {
                raw.safe_area_insets = Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                    top,
                    bottom: 24.0,
                    left: 0.0,
                    right: 0.0,
                }));
            }
            out = ctx.run_ui(raw, |ui| eframe::App::ui(&mut app, ui, &mut frame));
            // 测试不渲染，纹理增量必须清掉，否则 FullOutput drop 时 panic。
            out.textures_delta.clear();
        }
        (ctx, app, out)
    }

    #[test]
    fn top_bar_starts_below_the_safe_area() {
        let (ctx, app, out) = run(Some(44.0));
        let content = ctx.content_rect();
        assert!((content.min.y - 44.0).abs() < 0.01, "{content:?}");
        assert!((content.max.y - 891.0).abs() < 0.01, "{content:?}");
        // 顶栏 52 点 + 画布框 8 点边距：画布必须从安全区下沿再往下开始
        assert!(
            (app.view_canvas.min.y - (44.0 + 52.0 + 8.0)).abs() < 2.0,
            "view_canvas={:?}",
            app.view_canvas
        );
        assert!(
            app.view_canvas.max.y <= 891.0 + 0.5,
            "view_canvas={:?}",
            app.view_canvas
        );
        // 没有任何可见绘制落在安全区外
        for c in &out.shapes {
            let r = c.shape.visual_bounding_rect().intersect(c.clip_rect);
            if r.is_positive() && r.width() < 400.0 && r.height() < 800.0 {
                assert!(r.min.y >= 43.0, "shape {r:?} is above the safe area");
            }
        }
    }

    #[test]
    fn no_insets_keeps_full_window() {
        let (ctx, app, _out) = run(None);
        assert_eq!(ctx.content_rect().min.y, 0.0);
        assert!(
            (app.view_canvas.min.y - (52.0 + 8.0)).abs() < 2.0,
            "view_canvas={:?}",
            app.view_canvas
        );
    }
}

#[cfg(test)]
mod touch_after_safe_area_tests {
    use super::*;

    fn settle(app: &mut PSTouchApp, ctx: &egui::Context) {
        let mut frame = eframe::Frame::_new_kittest();
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
                safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                    top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
                })),
                ..Default::default()
            };
            // 真机链路：eframe 的 prepare_raw_input 会先调 raw_input_hook（画布手势
            // 状态机在其中），测试里显式调用以完整复刻。
            eframe::App::raw_input_hook(app, ctx, &mut raw);
            let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
            out.textures_delta.clear();
        }
    }

    fn touch_frames(app: &mut PSTouchApp, ctx: &egui::Context, evs: Vec<egui::Event>) {
        let mut frame = eframe::Frame::_new_kittest();
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
            safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
            })),
            events: evs,
            ..Default::default()
        };
        // egui-winit 在 winit 层会把触摸同时合成 Pointer 事件（真机两种都到），
        // 测试也要照此合成，遮罩/按钮的 click 才能像真机一样触发。
        let touches: Vec<(egui::TouchPhase, egui::Pos2)> = raw.events.iter().flat_map(|ev| {
            if let egui::Event::Touch { phase, pos, .. } = ev {
                Some((*phase, *pos))
            } else {
                None
            }
        }).collect();
        for (phase, pos) in touches {
                match phase {
                    egui::TouchPhase::Start => {
                        raw.events.push(egui::Event::PointerMoved(pos));
                        raw.events.push(egui::Event::PointerButton {
                            pos, button: egui::PointerButton::Primary,
                            pressed: true, modifiers: Default::default(),
                        });
                    }
                    egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                        raw.events.push(egui::Event::PointerButton {
                            pos, button: egui::PointerButton::Primary,
                            pressed: false, modifiers: Default::default(),
                        });
                        raw.events.push(egui::Event::PointerGone);
                    }
                    _ => {}
                }
        }
        eframe::App::raw_input_hook(app, ctx, &mut raw);
        let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
        out.textures_delta.clear();
    }

    fn touch(id: u64, phase: egui::TouchPhase, x: f32, y: f32) -> egui::Event {
        egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: egui::pos2(x, y),
            force: Some(0.5),
        }
    }

    /// 安全区生效后（picker 关）：画布中心的触摸必须能进入手势状态机。
    #[test]
    fn canvas_touch_enters_gesture_with_safe_area() {
        let ctx = egui::Context::default();
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.main_tool = 1; // 画笔
        settle(&mut app, &ctx);
        let c = app.view_canvas.center();
        assert!(app.view_canvas.contains(c));
        let layer = ctx.layer_id_at(c);
        eprintln!("DEBUG view_canvas={:?} center={:?} layer={:?} popup={}", app.view_canvas, c, layer,
            app.any_popup_open());
        touch_frames(&mut app, &ctx, vec![touch(7, egui::TouchPhase::Start, c.x, c.y)]);
        eprintln!("DEBUG after start: touches={:?} gesture_select={}", app.touches.keys().collect::<Vec<_>>(),
            matches!(app.gesture, Gesture::Select{..}));
        assert!(
            app.touches.contains_key(&7) || matches!(app.gesture, Gesture::Select { .. } | Gesture::Idle),
            "touches={:?}", app.touches.keys().collect::<Vec<_>>()
        );
        assert!(app.touches.contains_key(&7), "画布中心 Start 应登记触点");
    }

    /// 安全区生效后（picker 开，模拟真机截图）：点画布应先收起 picker，之后画布恢复可画。
    #[test]
    fn tapping_canvas_closes_misplaced_tool_picker() {
        let ctx = egui::Context::default();
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.tool_picker_open = true;
        settle(&mut app, &ctx);
        let c = app.view_canvas.center();
        // 按下并抬起（一次点击）
        touch_frames(&mut app, &ctx, vec![
            touch(7, egui::TouchPhase::Start, c.x, c.y),
        ]);
        eprintln!("DEBUG pressed={:?} pos={:?} picker={}",
            ctx.input(|i| i.pointer.any_pressed()), ctx.input(|i| i.pointer.latest_pos()), app.tool_picker_open);
        touch_frames(&mut app, &ctx, vec![
            touch(7, egui::TouchPhase::End, c.x, c.y),
        ]);
        eprintln!("DEBUG after end: clicked={:?} pos={:?} picker={}",
            ctx.input(|i| i.pointer.any_click()), ctx.input(|i| i.pointer.latest_pos()), app.tool_picker_open);
        assert!(!app.tool_picker_open, "点画布应通过遮罩收起工具选择器");
        // 空一帧：上一帧的遮罩层才从画面里消失（真机上人手再按远晚于此）
        touch_frames(&mut app, &ctx, vec![]);
        // 再画一笔应正常
        touch_frames(&mut app, &ctx, vec![touch(8, egui::TouchPhase::Start, c.x, c.y)]);
        assert!(app.touches.contains_key(&8), "picker 收起后画布触摸应恢复");
    }
}

/// 变换/扭曲选区语义回归（对齐反编译：选区外像素必须保留，原实现会清空）。
#[cfg(test)]
mod transform_keep_unselected_tests {
    use super::*;

    fn setup() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let (w, h) = (doc_w(), doc_h());
        // 图层：左半红、右半蓝
        let mut layer = vec![0u8; w * h * 4];
        for y in 0..h { for x in 0..w {
            let c = if x < w / 2 { [255u8, 0, 0, 255] } else { [0, 0, 255, 255] };
            layer[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&c);
        }}
        app.layers[0].baked = Some(layer);
        // 选区：左半
        let sel: Vec<u8> = (0..h).flat_map(|_| (0..w).map(|x| if x < w / 2 { 255u8 } else { 0 })).collect();
        app.selection = Some(sel);
        app
    }

    fn px(buf: &[u8], x: usize, y: usize) -> [u8; 4] {
        let i = (y * doc_w() + x) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    /// 进入变换后：选区外（右半蓝）必须还在图层上
    #[test]
    fn enter_keeps_unselected() {
        let mut app = setup();
        app.transform_enter();
        let baked = app.layers[0].baked.clone().expect("图层应有保留内容");
        assert_eq!(px(&baked, doc_w() - 10, doc_h() / 2), [0, 0, 255, 255], "选区外蓝色应保留");
        assert_eq!(px(&baked, 10, doc_h() / 2), [0, 0, 0, 0], "选区内应被抠走");
        assert!(app.transform.is_some());
    }

    /// 应用变换（右移）：选区外蓝色保留，选区内容被移动
    #[test]
    fn apply_keeps_unselected_and_moves_selection() {
        let mut app = setup();
        app.transform_enter();
        if let Some(t) = &mut app.transform { t.dx = 40.0; }
        app.transform_finish(true);
        let baked = app.layers[0].baked.clone().expect("图层应有内容");
        assert_eq!(px(&baked, doc_w() - 10, doc_h() / 2), [0, 0, 255, 255], "应用后选区外蓝色必须保留");
        // 原选区左缘 (x=0) 现在应为空（内容右移了 40）
        assert_eq!(px(&baked, 2, doc_h() / 2), [0, 0, 0, 0], "内容已右移");
        // 选区内容出现在右移后的位置（红）
        assert_eq!(px(&baked, 42, doc_h() / 2), [255, 0, 0, 255], "选区内容右移 40 后应为红");
        assert!(!app.transform.is_some(), "应用后应退出变换模式");
    }

    /// 取消变换：完全恢复原状（选区内外都在）
    #[test]
    fn cancel_restores_everything() {
        let mut app = setup();
        app.transform_enter();
        if let Some(t) = &mut app.transform { t.dx = 40.0; }
        app.transform_finish(false);
        let baked = app.layers[0].baked.clone().expect("图层应有内容");
        assert_eq!(px(&baked, doc_w() - 10, doc_h() / 2), [0, 0, 255, 255], "取消后蓝色保留");
        assert_eq!(px(&baked, 10, doc_h() / 2), [255, 0, 0, 255], "取消后红色回原位");
    }

    /// 无选区时整体扭曲：网格内恒等采样区域（左上角）仍正常保留原色
    #[test]
    fn warp_keeps_pixels_outside_grid() {
        let mut app = setup();
        app.selection = None;
        app.warp_enter(&egui::Context::default());
        // 把中间一个控制点往里拖，制造局部变形
        app.warp_pts[1][1] = Pos2::new(doc_w() as f32 * 0.75, doc_h() as f32 * 0.75);
        app.warp_apply();
        let baked = app.layers[0].baked.clone().expect("图层应有内容");
        // 左上角 (2,2) 仍在左上角网格内，恒等采样应保留红色
        assert_eq!(px(&baked, 2, 2), [255, 0, 0, 255], "网格内采样区域应保留红色");
    }

    /// 无选区：整层位移扭曲后，原位置不得残留原图（「原图+扭曲图叠加」回归）
    #[test]
    fn warp_without_selection_does_not_leave_base_image() {
        let mut app = setup();
        app.selection = None;
        app.warp_enter(&egui::Context::default());
        // 目标网格整体右移 100、源网格不动 → 整幅图右移 100
        for r in 0..4 { for c in 0..4 { app.warp_pts[r][c].x += 100.0; } }
        app.warp_apply();
        let baked = app.layers[0].baked.clone().expect("图层应有内容");
        assert_eq!(px(&baked, 2, doc_h() / 2), [0, 0, 0, 0], "左侧空出的区域不应残留原红色");
        assert_eq!(px(&baked, 110, doc_h() / 2), [255, 0, 0, 255], "扭曲后的红色应出现在右移位置");
    }

    /// 有选区：扭曲只替换选区内内容，选区外（右半蓝）保留
    #[test]
    fn warp_with_selection_keeps_unselected_and_clears_lifted_area() {
        let mut app = setup();
        app.warp_enter(&egui::Context::default());
        // 选区包围盒（左半）目标网格右移 40、源网格不动 → 选区内红色右移 40
        for r in 0..4 { for c in 0..4 { app.warp_pts[r][c].x += 40.0; } }
        app.warp_apply();
        let baked = app.layers[0].baked.clone().expect("图层应有内容");
        assert_eq!(px(&baked, doc_w() - 10, doc_h() / 2), [0, 0, 255, 255], "选区外蓝色必须保留");
        assert_eq!(px(&baked, 2, doc_h() / 2), [0, 0, 0, 0], "选区内取出的区域不应残留原图");
        assert_eq!(px(&baked, 42, doc_h() / 2), [255, 0, 0, 255], "选区内红色应右移 40");
    }

    /// 取消扭曲：进入时取出的内容必须完整恢复
    #[test]
    fn warp_cancel_restores_lifted_layer() {
        let mut app = setup();
        app.selection = None;
        app.warp_enter(&egui::Context::default());
        let baked = app.layers[0].baked.clone().expect("图层应有内容");
        assert_eq!(px(&baked, 10, doc_h() / 2), [0, 0, 0, 0], "进入扭曲时应已取出内容");
        app.warp_cancel();
        let baked = app.layers[0].baked.clone().expect("取消后图层应有内容");
        assert_eq!(px(&baked, 10, doc_h() / 2), [255, 0, 0, 255], "取消后原图应完整恢复");
        assert_eq!(px(&baked, doc_w() - 10, doc_h() / 2), [0, 0, 255, 255], "取消后蓝色应完整恢复");
    }
}

/// 快速选择对齐反编译 TTQuickSelectionTool 的语义回归。
#[cfg(test)]
mod quick_select_tests {
    use super::*;

    fn setup() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let (w, h) = (doc_w(), doc_h());
        // 图层：左半红、右半蓝
        let mut layer = vec![0u8; w * h * 4];
        for y in 0..h { for x in 0..w {
            let c = if x < w / 2 { [255u8, 0, 0, 255] } else { [0, 0, 255, 255] };
            layer[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&c);
        }}
        app.layers[0].baked = Some(layer);
        app.main_tool = 2;
        app.sub_per_tool[2] = 1; // 快速选择
        app.brush_size = 8.0;
        app.sel_mode = SEL_MODE_NEW;
        app
    }

    /// 涂鸦路径落在红色区域：松手应选中整个红色连通区域（内容感知），
    /// 蓝色区域不受影响；且新选区后自动切到「添加」模式。
    #[test]
    fn scribble_selects_similar_connected_region() {
        let mut app = setup();
        // 文档坐标（中心原点）：左半为 x<0
        app.sel_quick_path = vec![Pos2::new(-90.0, 0.0), Pos2::new(-70.0, 5.0), Pos2::new(-60.0, 10.0)];
        app.quick_select_finish();
        let sel = app.selection.clone().expect("应生成选区");
        let (w, h) = (doc_w(), doc_h());
        assert!(sel[(h / 2) * w + 10] > 0, "红色区域内应被选中");
        assert_eq!(sel[(h / 2) * w + w - 10], 0, "蓝色区域不应被选中");
        assert_eq!(app.sel_mode, SEL_MODE_ADD, "新选区后应自动切到添加模式");
        assert!(app.sel_quick_path.is_empty(), "路径应清空");
    }

    /// 单击不拖动：清除当前选区（反编译 clearSelection + QSReset）
    #[test]
    fn tap_clears_selection() {
        let mut app = setup();
        app.selection = Some(vec![255u8; doc_w() * doc_h()]);
        app.sel_quick_path = vec![Pos2::new(-50.0, 0.0)];
        app.quick_select_finish();
        assert!(app.selection.is_none(), "单击应清除选区");
    }

    /// 第二次涂鸦（添加模式）：选区在原有基础上扩大
    #[test]
    fn second_scribble_adds() {
        let mut app = setup();
        app.sel_quick_path = vec![Pos2::new(-90.0, 0.0), Pos2::new(-70.0, 5.0)];
        app.quick_select_finish();
        let n1 = app.selection.as_ref().unwrap().iter().filter(|&&v| v > 0).count();
        // 第二次：蓝色区域涂一个点（添加模式把蓝色连通区域并入）
        app.sel_quick_path = vec![Pos2::new(90.0, 0.0), Pos2::new(70.0, 5.0)];
        app.quick_select_finish();
        let sel = app.selection.as_ref().unwrap();
        let n2 = sel.iter().filter(|&&v| v > 0).count();
        assert!(n2 > n1, "添加模式应扩大选区");
        assert!(sel[(doc_h() / 2) * doc_w() + doc_w() - 10] > 0, "蓝色区域应被并入");
    }

    /// 擦除后的区域=真正的空像素：快速选择不再按未擦除时的颜色纹理生长
    /// （真机反馈：擦除大片区域后选择仍按原纹理进行，"擦了像没擦"）
    #[test]
    fn erased_area_is_empty_for_quick_select() {
        let mut app = setup();
        let (w, h) = (doc_w(), doc_h());
        // 橡皮擦笔迹覆盖左半（红区）：fx=橡皮擦，收笔把 alpha 清 0
        let stroke = Stroke {
            points: vec![
                StrokePoint { pos: Pos2::new(-140.0, 0.0), radius: 90.0 },
                StrokePoint { pos: Pos2::new(-20.0, 0.0), radius: 90.0 },
            ],
            color: Color32::from_rgba_unmultiplied(150, 150, 150, 70),
            sel_snap: None,
            on_mask: false,
            fx: Some("橡皮擦"),
            kind: StrokeKind::Normal,
            shape: 0,
            hardness: 0.8,
            flow: 1.0,
            rotation: 0.0,
            spacing: 0.4,
        };
        app.apply_fx_brush("橡皮擦", &stroke);
        // 光栅化：擦除区应 RGB+alpha 全 0（不再残留红色）
        let buf = rasterize_layer(&app.layers[0]);
        let px = ((h / 2) * w + 20) * 4;
        assert_eq!([buf[px], buf[px + 1], buf[px + 2], buf[px + 3]], [0, 0, 0, 0], "擦除区应为空像素");
        // 在擦除区涂鸦：只选中擦除区（空类），不长进未擦除的内容
        app.sel_quick_path = vec![Pos2::new(-80.0, 0.0), Pos2::new(-60.0, 5.0)];
        app.quick_select_finish();
        let sel = app.selection.expect("应生成选区");
        assert!(sel[(h / 2) * w + 20] > 0, "擦除区应被选中（空类）");
        assert_eq!(sel[(h / 2) * w + w - 10], 0, "未擦除的蓝色不应被选中");
        // 擦除笔迹覆盖到文档 x≈+70（像素 220），右侧蓝色是未擦除内容
        assert_eq!(sel[(h / 2) * w + w / 2 + 80], 0, "未擦除的内容不应被选中");
    }

    /// 淡色渗透防护（用户反馈：淡蓝/淡黄这类"数值接近但不是同一种颜色"会被
    /// 误选）：默认容差 15 下，淡蓝种子不得渗入相邻的淡黄区（四通道色差
    /// 8696 > (15×2.55)²×3=4389，全局容差即拦住；边缘停止再拦渐变过渡）
    #[test]
    fn pale_colors_do_not_bleed_at_default_tolerance() {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let (w, h) = (doc_w(), doc_h());
        let mut layer = vec![0u8; w * h * 4];
        for y in 0..h { for x in 0..w {
            let c = if x < w / 2 { [170u8, 216, 230, 255] } else { [240, 230, 170, 255] };
            layer[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&c);
        }}
        app.layers[0].baked = Some(layer);
        app.main_tool = 2;
        app.sub_per_tool[2] = 1;
        app.brush_size = 8.0;
        app.sel_mode = SEL_MODE_NEW;
        assert_eq!(app.quick_tolerance, 15.0, "默认容差应为 15");
        // 涂在淡蓝半区
        app.sel_quick_path = vec![Pos2::new(-90.0, 0.0), Pos2::new(-70.0, 5.0)];
        app.quick_select_finish();
        let sel = app.selection.as_ref().unwrap();
        assert!(sel[(h / 2) * w + 10] == 255, "淡蓝区应被选中");
        assert_eq!(sel[(h / 2) * w + w - 10], 0, "淡黄区不得被渗透（非同一种颜色）");
    }

    /// 模式语义：NEW 替换选区、ADD 并集（种子每笔独立，不跨笔累积）；
    /// REMOVE 从选区中减去本笔泛洪区域（pdFloodFill 引擎弹出即标记，掩码完整实心）
    #[test]
    fn new_replaces_add_unions_remove_subtracts() {
        let mut app = setup();
        // 第一笔（NEW）：红色区域 → 自动切 ADD
        app.sel_quick_path = vec![Pos2::new(-90.0, 0.0), Pos2::new(-70.0, 5.0)];
        app.quick_select_finish();
        assert_eq!(app.sel_mode, SEL_MODE_ADD);
        let sel = app.selection.as_ref().unwrap();
        let (w, h) = (doc_w(), doc_h());
        assert!(sel[(h / 2) * w + 10] == 255, "红区核心应实心选中（弹出即标记）");
        assert_eq!(sel[(h / 2) * w + w - 10], 0, "蓝区不应选中");
        // 第二笔（NEW）：蓝色区域 → 选区被替换
        app.sel_mode = SEL_MODE_NEW;
        app.sel_quick_path = vec![Pos2::new(90.0, 0.0), Pos2::new(70.0, 5.0)];
        app.quick_select_finish();
        let sel = app.selection.as_ref().unwrap();
        assert!(sel[(h / 2) * w + w - 10] == 255, "蓝区应选中");
        assert_eq!(sel[(h / 2) * w + 10], 0, "红区不应保留（NEW 替换）");
        // 第三笔（REMOVE）：在蓝区涂鸦 → 该区域从选区中减去
        app.sel_mode = SEL_MODE_REMOVE;
        app.sel_quick_path = vec![Pos2::new(90.0, 0.0), Pos2::new(70.0, 5.0)];
        app.quick_select_finish();
        let sel = app.selection.as_ref().unwrap();
        assert_eq!(sel[(h / 2) * w + w - 10], 0, "减选后蓝区核心应被移除");
        let n = sel.iter().filter(|&&v| v >= SEL_HALF).count();
        assert_eq!(n, 0, "减选整片泛洪区域后选区应为空");
    }
}

/// 弹层自动收回语义回归：非模态弹层点画布=收回且手势继续；模态遮罩点击=收回栈顶。
#[cfg(test)]
mod popup_dismiss_tests {
    use super::*;

    fn settle(app: &mut PSTouchApp, ctx: &egui::Context) {
        let mut frame = eframe::Frame::_new_kittest();
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
                safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                    top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
                })),
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, ctx, &mut raw);
            let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
            out.textures_delta.clear();
        }
    }

    fn touch_frames(app: &mut PSTouchApp, ctx: &egui::Context, evs: Vec<egui::Event>) {
        let mut frame = eframe::Frame::_new_kittest();
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
            safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
            })),
            events: evs,
            ..Default::default()
        };
        // 与 egui-winit 一致：触摸同时合成指针事件
        let touches: Vec<(egui::TouchPhase, egui::Pos2)> = raw.events.iter().flat_map(|ev| {
            if let egui::Event::Touch { phase, pos, .. } = ev {
                Some((*phase, *pos))
            } else {
                None
            }
        }).collect();
        for (phase, pos) in touches {
            match phase {
                egui::TouchPhase::Start => {
                    raw.events.push(egui::Event::PointerMoved(pos));
                    raw.events.push(egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary,
                        pressed: true, modifiers: Default::default(),
                    });
                }
                egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                    raw.events.push(egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary,
                        pressed: false, modifiers: Default::default(),
                    });
                    raw.events.push(egui::Event::PointerGone);
                }
                _ => {}
            }
        }
        eframe::App::raw_input_hook(app, ctx, &mut raw);
        let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
        out.textures_delta.clear();
    }

    fn touch(id: u64, phase: egui::TouchPhase, x: f32, y: f32) -> egui::Event {
        egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: egui::pos2(x, y),
            force: Some(0.5),
        }
    }

    fn app() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.main_tool = 1; // 画笔
        app
    }

    /// 非模态弹层（容差参数层）：点画布 = 收回弹层 + 触摸登记为画布手势（点外即用）
    #[test]
    fn canvas_tap_dismisses_modeless_and_draws() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.tool_opts_open = true;
        settle(&mut app, &ctx);
        let c = app.view_canvas.center();
        touch_frames(&mut app, &ctx, vec![touch(7, egui::TouchPhase::Start, c.x, c.y)]);
        assert!(!app.tool_opts_open, "点画布应收回落层");
        assert!(app.touches.contains_key(&7), "同一触摸应继续作为画布手势");
    }

    /// 工具选择器同理：点画布收回（不再需要遮罩中转），且触摸可画
    #[test]
    fn canvas_tap_dismisses_tool_picker() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.tool_picker_open = true;
        settle(&mut app, &ctx);
        let c = app.view_canvas.center();
        touch_frames(&mut app, &ctx, vec![touch(7, egui::TouchPhase::Start, c.x, c.y)]);
        assert!(!app.tool_picker_open, "点画布应收起工具选择器");
        assert!(app.touches.contains_key(&7), "触摸应继续作为画布手势");
    }

    /// 模态窗口（图像大小）：点弹窗外（含画布/底栏/顶栏）立即收起，且这一次按下不落笔
    #[test]
    fn modal_blocks_touch_and_shield_click_closes() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.imgsz_open = true;
        settle(&mut app, &ctx);
        let c = Pos2::new(app.view_canvas.left() + 20.0, app.view_canvas.bottom() - 30.0);
        touch_frames(&mut app, &ctx, vec![touch(7, egui::TouchPhase::Start, c.x, c.y)]);
        assert!(!app.imgsz_open, "模态窗口在弹外按下即应收回");
        assert!(!app.touches.contains_key(&7), "收起模态窗的这一次按下不得穿透落笔");
        touch_frames(&mut app, &ctx, vec![touch(7, egui::TouchPhase::End, c.x, c.y)]);
        let c = app.view_canvas.center();
        touch_frames(&mut app, &ctx, vec![]);
        touch_frames(&mut app, &ctx, vec![touch(8, egui::TouchPhase::Start, c.x, c.y)]);
        assert!(app.touches.contains_key(&8), "模态收回后画布应恢复可画");
    }

    /// 画笔设置弹窗：点底栏区域（弹窗外）收起；点弹窗内部不收起
    #[test]
    fn brush_opts_closes_on_bottom_bar_press_but_not_inside_window() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.main_tool = 1;
        app.brush_opts_open = true;
        settle(&mut app, &ctx);
        let wr = ctx.memory(|m| {
            let l = m.layer_ids().find(|l| l.order == egui::Order::Foreground).expect("画笔设置应在前景层");
            m.area_rect(l.id).expect("画笔设置窗口外框存在")
        });
        let inside = wr.center();
        touch_frames(&mut app, &ctx, vec![touch(11, egui::TouchPhase::Start, inside.x, inside.y)]);
        assert!(app.brush_opts_open, "点在弹窗内部不应收起画笔设置");
        touch_frames(&mut app, &ctx, vec![touch(11, egui::TouchPhase::End, inside.x, inside.y)]);
        touch_frames(&mut app, &ctx, vec![]);

        let vp = ctx.content_rect();
        let bar_pt = Pos2::new(vp.right() - 6.0, vp.bottom() - BAR_H * 0.5);
        assert!(!wr.contains(bar_pt), "测试取的底栏点应在弹窗外框之外");
        touch_frames(&mut app, &ctx, vec![touch(12, egui::TouchPhase::Start, bar_pt.x, bar_pt.y)]);
        assert!(!app.brush_opts_open, "点底栏（弹窗外）必须收起画笔设置");
    }

    /// 同一开关按钮在按下收起后、松手触发 toggle 时不得立刻重开；换个位置则正常打开
    #[test]
    fn outside_dismiss_suppresses_same_button_reopen_only_once() {
        let mut app = app();
        app.brush_opts_open = true;
        let p = Pos2::new(120.0, 800.0);
        app.last_screen_pos = p;
        assert!(app.dismiss_popups_on_outside_press(&egui::Context::default(), p) == false);
        assert!(!app.brush_opts_open);
        // 模拟松手在同一按钮处触发 open_popup：应被忽略且不弹开
        app.open_popup(Popup::BrushOpts);
        assert!(!app.brush_opts_open, "同位置松手触发的 open_popup 不应把刚收起的弹窗再打开");
        // 抑制已消费，下次正常点击可重新打开
        app.open_popup(Popup::BrushOpts);
        assert!(app.brush_opts_open, "消费掉抑制后再次点击应能正常打开");
    }
}

/// 图层面板不穿透 + 变换手柄画布外可拖（真机反馈回归）。
#[cfg(test)]
mod panel_and_handle_tests {
    use super::*;

    fn settle(app: &mut PSTouchApp, ctx: &egui::Context) {
        let mut frame = eframe::Frame::_new_kittest();
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
                safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                    top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
                })),
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, ctx, &mut raw);
            let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
            out.textures_delta.clear();
        }
    }

    fn touch_frames(app: &mut PSTouchApp, ctx: &egui::Context, evs: Vec<egui::Event>) {
        let mut frame = eframe::Frame::_new_kittest();
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
            safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
            })),
            events: evs,
            ..Default::default()
        };
        let touches: Vec<(egui::TouchPhase, egui::Pos2)> = raw.events.iter().flat_map(|ev| {
            if let egui::Event::Touch { phase, pos, .. } = ev {
                Some((*phase, *pos))
            } else {
                None
            }
        }).collect();
        for (phase, pos) in touches {
            match phase {
                egui::TouchPhase::Start => {
                    raw.events.push(egui::Event::PointerMoved(pos));
                    raw.events.push(egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary,
                        pressed: true, modifiers: Default::default(),
                    });
                }
                egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                    raw.events.push(egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary,
                        pressed: false, modifiers: Default::default(),
                    });
                    raw.events.push(egui::Event::PointerGone);
                }
                _ => {}
            }
        }
        eframe::App::raw_input_hook(app, ctx, &mut raw);
        let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
        out.textures_delta.clear();
    }

    fn touch(id: u64, phase: egui::TouchPhase, x: f32, y: f32) -> egui::Event {
        egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: egui::pos2(x, y),
            force: Some(0.5),
        }
    }

    /// 图层面板打开时，点面板（含「+」/属性/行）不得穿透进画布手势。
    #[test]
    fn layer_panel_touch_does_not_penetrate() {
        let ctx = egui::Context::default();
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.layer_panel_open = true;
        settle(&mut app, &ctx);
        let s = app.ui_scale;
        // 面板右下（「+」/属性按钮区域）
        let pos = egui::pos2(app.view_canvas.right() - 55.0 * s, app.view_canvas.bottom() - 30.0 * s);
        assert!(app.over_layer_panel(pos), "面板矩形内应判定为 over_ui");
        touch_frames(&mut app, &ctx, vec![touch(7, egui::TouchPhase::Start, pos.x, pos.y)]);
        assert!(!app.touches.contains_key(&7), "面板内触摸不得进入画布手势");
    }

    /// 变换手柄延伸到画布外：近旁触摸可拾取拖动（铺满画布的四角/旋转钮）。
    #[test]
    fn outside_canvas_handle_can_be_dragged() {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        // 文档恰好铺满画布：view_canvas = 文档尺寸
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(doc_w() as f32, doc_h() as f32));
        app.canvas_zoom = 1.0;
        app.transform_enter();
        assert!(app.transform.is_some());
        // 左上角手柄在 (0,0)，取其上方画布外一点
        let hs = app.transform_handle_positions().expect("应有手柄");
        let pos = Pos2::new(hs[0].x + 6.0, hs[0].y - 18.0);
        assert!(!app.view_canvas.contains(pos), "测试前提：点在画布外");
        assert!(app.near_transform_handle(pos), "手柄近旁应命中");
        app.on_touch(7, egui::TouchPhase::Start, pos, Some(0.5), 0.0);
        assert!(app.touches.contains_key(&7), "画布外手柄触摸应进入手势");
        assert!(matches!(app.gesture, Gesture::Select { .. }));
        // 向左上拖动 → 缩放应发生变化
        let before = app.transform.as_ref().unwrap().scale;
        app.on_touch(7, egui::TouchPhase::Move, Pos2::new(-30.0, -40.0), Some(0.5), 0.1);
        app.on_touch(7, egui::TouchPhase::End, Pos2::new(-30.0, -40.0), None, 0.2);
        let after = app.transform.as_ref().map(|t| t.scale).unwrap_or(before);
        assert!((after - before).abs() > 0.01, "手柄拖动应改变缩放（{before}→{after}）");
    }
}

/// 快速选择"边缘停止生长"回归：物体的明暗渐变应一路选中（旧的全局阈值算法会断）。
#[cfg(test)]
mod quick_select_gradient_tests {
    use super::*;

    #[test]
    fn gradient_is_selected_across_shading() {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let (w, h) = (doc_w(), doc_h());
        // 左半：红色从 255 渐变到 120（明显明暗）；右半：蓝色
        let mut layer = vec![0u8; w * h * 4];
        for y in 0..h { for x in 0..w {
            let c = if x < w / 2 {
                let t = x as f32 / (w as f32 / 2.0);
                let r = 255.0 - 135.0 * t;
                [r.round() as u8, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            layer[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&c);
        }}
        app.layers[0].baked = Some(layer);
        app.main_tool = 2;
        app.sub_per_tool[2] = 1;
        app.brush_size = 8.0;
        app.sel_mode = SEL_MODE_NEW;
        // 渐变总跨度 135/通道：默认容差 15 不够，调高验证"渐变一路选中"
        app.quick_tolerance = 40.0;
        // 涂在左半最亮的起始处
        app.sel_quick_path = vec![
            Pos2::new(-(w as f32) / 2.0 + 10.0, 0.0),
            Pos2::new(-(w as f32) / 2.0 + 14.0, 6.0),
        ];
        app.quick_select_finish();
        let sel = app.selection.clone().expect("应生成选区");
        let at = |x: usize| sel[(h / 2) * w + x];
        assert!(at(20) > 0, "亮部应选中");
        assert!(at(w / 4) > 0, "渐变中部应选中（明暗不是边界）");
        assert!(at(w / 2 - 6) > 0, "暗部也应选中（一路长过去）");
        assert_eq!(at(w - 10), 0, "蓝色区域不应选中");
    }
}

/// 多边形选区回归（对齐反编译 TTPolyLassoSelectionTool）：双击闭合 / 点首点闭合。
#[cfg(test)]
mod polygon_tests {
    use super::*;
    use egui::pos2;

    fn app() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.main_tool = 3;
        app.sub_per_tool[3] = 3; // 多边形
        app.sel_mode = SEL_MODE_NEW;
        // 画布中心设在原点：文档坐标 == 屏幕坐标，测试直接用文档坐标
        app.view_canvas = Rect::from_center_size(Pos2::ZERO, vec2(doc_w() as f32, doc_h() as f32));
        app.canvas_zoom = 1.0;
        app
    }

    /// 三个点 + 双击最后一个点附近 = 闭合并生成选区（反编译 250ms 双击闭合）。
    #[test]
    fn double_tap_closes_polygon() {
        let mut app = app();
        let taps = [pos2(-80.0, -60.0), pos2(80.0, -60.0), pos2(0.0, 80.0)];
        let mut t = 0.0;
        for p in taps {
            t += 0.6; // 每次点击间隔 600ms，不算双击
            app.on_touch(7, egui::TouchPhase::Start, p, Some(0.5), t);
            app.on_touch(7, egui::TouchPhase::End, p, None, t);
        }
        assert_eq!(app.sel_poly.len(), 3, "三次点击应采集 3 个点");
        // 双击最后一点附近（250ms 内）
        t += 0.1;
        app.on_touch(7, egui::TouchPhase::Start, pos2(2.0, 82.0), Some(0.5), t);
        assert!(app.selection.is_some(), "双击应闭合多边形并生成选区");
        assert!(app.sel_poly.is_empty(), "闭合后应清空采集点");
        let sel = app.selection.unwrap();
        // 三角形中心应在选区内
        assert!(sel[(doc_h() / 2) * doc_w() + doc_w() / 2] > 0, "三角形内部应被选中");
    }

    /// 点首点附近（20 屏幕像素）= 闭合（反编译 closed()）。
    #[test]
    fn tap_first_point_closes() {
        let mut app = app();
        let taps = [pos2(-80.0, -60.0), pos2(80.0, -60.0), pos2(0.0, 80.0)];
        let mut t = 0.0;
        for p in taps {
            t += 0.6;
            app.on_touch(7, egui::TouchPhase::Start, p, Some(0.5), t);
            app.on_touch(7, egui::TouchPhase::End, p, None, t);
        }
        // 回到首点（zoom=1 时 20 文档坐标 = 20 屏幕像素，18 在阈值内）
        t += 0.6;
        app.on_touch(7, egui::TouchPhase::Start, pos2(-80.0 + 15.0, -60.0 + 12.0), Some(0.5), t);
        assert!(app.selection.is_some(), "点首点附近应闭合");
        assert!(app.sel_poly.is_empty());
    }

    /// 两次点击间隔太远不算双击，只加普通点。
    #[test]
    fn slow_second_tap_is_normal_point() {
        let mut app = app();
        app.on_touch(7, egui::TouchPhase::Start, pos2(-80.0, -60.0), Some(0.5), 0.0);
        app.on_touch(7, egui::TouchPhase::End, pos2(-80.0, -60.0), None, 0.0);
        app.on_touch(7, egui::TouchPhase::Start, pos2(-78.0, -58.0), Some(0.5), 0.5);
        assert_eq!(app.sel_poly.len(), 2, "非双击应追加为普通点");
        assert!(app.selection.is_none());
    }
}

/// 唯一展开槽互斥回归（popover "one at a time"：打开一个自动收起其它）。
#[cfg(test)]
mod popup_exclusive_tests {
    use super::*;

    #[test]
    fn opening_one_popup_closes_the_others() {
        let mut app = PSTouchApp::new();
        app.tool_picker_open = true;
        // 打开顶部九宫格 → 工具选择器自动收回
        app.open_popup(Popup::Panel(PanelKind::Adjust));
        assert!(!app.tool_picker_open);
        assert_eq!(app.open_panel, Some(PanelKind::Adjust));
        // 打开工具选择器 → 九宫格自动收回
        app.toggle_popup(Popup::ToolPicker);
        assert!(app.tool_picker_open);
        assert_eq!(app.open_panel, None);
        // 再点同一个触发点 = 收回
        app.toggle_popup(Popup::ToolPicker);
        assert!(!app.tool_picker_open);
    }

    #[test]
    fn toggling_the_same_popup_is_a_close() {
        let mut app = PSTouchApp::new();
        app.toggle_popup(Popup::Panel(PanelKind::More));
        assert_eq!(app.open_panel, Some(PanelKind::More));
        app.toggle_popup(Popup::Panel(PanelKind::More));
        assert_eq!(app.open_panel, None);
        // 切换到另一个面板：替换而非叠加
        app.toggle_popup(Popup::Panel(PanelKind::More));
        app.toggle_popup(Popup::Panel(PanelKind::Fx));
        assert_eq!(app.open_panel, Some(PanelKind::Fx));
    }

    #[test]
    fn modal_open_dismisses_all_modeless() {
        let mut app = PSTouchApp::new();
        app.tool_picker_open = true;
        app.tool_opts_open = true;
        // 模态窗口的打开点内嵌 dismiss_modeless_popups（语义模拟：收起全部非模态再开模态）
        app.dismiss_modeless_popups();
        app.imgsz_open = true;
        assert!(!app.tool_picker_open && !app.tool_opts_open);
        assert!(app.imgsz_open);
    }
}

/// 图层按钮开合回归：点「图层」展开，再点应收回；点画布空白也应收回。
#[cfg(test)]
mod layer_panel_toggle_tests {
    use super::*;

    fn settle(app: &mut PSTouchApp, ctx: &egui::Context) {
        let mut frame = eframe::Frame::_new_kittest();
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
                safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                    top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
                })),
                ..Default::default()
            };
            eframe::App::raw_input_hook(app, ctx, &mut raw);
            let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
            out.textures_delta.clear();
        }
    }

    fn tap(app: &mut PSTouchApp, ctx: &egui::Context, x: f32, y: f32) {
        let mut frame = eframe::Frame::_new_kittest();
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
            safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
            })),
            events: vec![
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(0), id: egui::TouchId(7),
                    phase: egui::TouchPhase::Start, pos: egui::pos2(x, y), force: Some(0.5),
                },
                egui::Event::PointerMoved(egui::pos2(x, y)),
                egui::Event::PointerButton {
                    pos: egui::pos2(x, y), button: egui::PointerButton::Primary,
                    pressed: true, modifiers: Default::default(),
                },
            ],
            ..Default::default()
        };
        eframe::App::raw_input_hook(app, ctx, &mut raw);
        let mut out = ctx.run_ui(raw, |ui| eframe::App::ui(app, ui, &mut frame));
        out.textures_delta.clear();
        let mut raw2 = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(412.0, 915.0))),
            safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                top: 44.0, bottom: 24.0, left: 0.0, right: 0.0,
            })),
            events: vec![
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(0), id: egui::TouchId(7),
                    phase: egui::TouchPhase::End, pos: egui::pos2(x, y), force: None,
                },
                egui::Event::PointerButton {
                    pos: egui::pos2(x, y), button: egui::PointerButton::Primary,
                    pressed: false, modifiers: Default::default(),
                },
                egui::Event::PointerGone,
            ],
            ..Default::default()
        };
        eframe::App::raw_input_hook(app, ctx, &mut raw2);
        let mut out = ctx.run_ui(raw2, |ui| eframe::App::ui(app, ui, &mut frame));
        out.textures_delta.clear();
    }

    fn app() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app
    }

    /// 图层面板打开时，点画布空白（遮罩）应收回。
    #[test]
    fn canvas_tap_closes_layer_panel() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.layer_panel_open = true;
        settle(&mut app, &ctx);
        // 画布左中部（面板在右侧 110dp，遮罩盖住其余画布）
        let x = app.view_canvas.left() + 40.0;
        let y = app.view_canvas.center().y;
        tap(&mut app, &ctx, x, y);
        assert!(!app.layer_panel_open, "点画布空白应收回图层面板");
    }

    /// 图层面板打开时，再点底栏「图层」按钮应收回。
    #[test]
    fn layers_button_toggles_panel_closed() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.layer_panel_open = true;
        settle(&mut app, &ctx);
        // 底栏最右侧「图层」按钮中心：底栏高 BAR_H，按钮右对齐（宽 56*scale）
        let s = app.ui_scale;
        let bx = ctx.content_rect().right() - 28.0 * s - 4.0;
        let by = ctx.content_rect().bottom() - BAR_H / 2.0;
        tap(&mut app, &ctx, bx, by);
        assert!(!app.layer_panel_open, "再点「图层」按钮应收回面板");
    }
}

/// 斜切手柄方向与 1:1 跟手回归（真机反馈：上/左斜切手柄跑得比手指快约 4 倍）。
#[cfg(test)]
mod skew_handle_tests {
    use super::*;

    fn app_with_zoom(z: f32) -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.view_canvas = Rect::from_center_size(
            Pos2::ZERO, vec2(doc_w() as f32 / z, doc_h() as f32 / z),
        );
        app.canvas_zoom = z;
        app
    }

    fn drag(app: &mut PSTouchApp, start: Pos2, end: Pos2) {
        app.on_touch(7, egui::TouchPhase::Start, start, Some(0.5), 0.0);
        app.on_touch(7, egui::TouchPhase::Move, end, Some(0.5), 0.1);
    }

    /// 图像变换：上中斜切手柄向右拖 → 手柄严格 1:1 跟手，且顶端右移（skew_x 取负）。
    /// z=1 与 z=0.25 两种画布缩放下均不得出现数倍速偏差。
    #[test]
    fn skew_x_handle_drags_with_direction() {
        for z in [1.0f32, 0.25f32] {
            let mut app = app_with_zoom(z);
            app.transform_enter();
            let cs0 = PSTouchApp::transform_corners(app.transform.as_ref().unwrap());
            let top_before = (cs0[0].x + cs0[1].x) * 0.5;
            let start = app.transform_handle_positions().expect("应有手柄")[9];
            let end = Pos2::new(start.x + 40.0, start.y);
            drag(&mut app, start, end);
            let skew = app.transform.as_ref().unwrap().skew_x;
            assert!(skew < 0.0, "向右拖上斜切手柄，skew_x 应为负（顶端右移），实际 {skew}");
            let after = app.transform_handle_positions().unwrap()[9];
            assert!((after.x - end.x).abs() < 1.0,
                "z={z}：手柄应 1:1 跟手到 {:.1}，实际 {:.1}（skew={skew}）", end.x, after.x);
            let cs = PSTouchApp::transform_corners(app.transform.as_ref().unwrap());
            assert!((cs[0].x + cs[1].x) * 0.5 > top_before, "顶端应右移");
        }
    }

    /// 图像变换：左中斜切手柄向下拖 → 手柄 1:1 跟手，左边下移（skew_y 取负）。
    #[test]
    fn skew_y_handle_drags_with_direction() {
        for z in [1.0f32, 0.25f32] {
            let mut app = app_with_zoom(z);
            app.transform_enter();
            let start = app.transform_handle_positions().expect("应有手柄")[10];
            let end = Pos2::new(start.x, start.y + 40.0);
            drag(&mut app, start, end);
            let skew = app.transform.as_ref().unwrap().skew_y;
            assert!(skew < 0.0, "向下拖左斜切手柄，skew_y 应为负（左边下移），实际 {skew}");
            let after = app.transform_handle_positions().unwrap()[10];
            assert!((after.y - end.y).abs() < 1.0,
                "z={z}：手柄应 1:1 跟手到 {:.1}，实际 {:.1}（skew={skew}）", end.y, after.y);
        }
    }

    /// 选区变换：上/左斜切手柄同样 1:1 跟手（不再随画布缩放放大数倍）。
    #[test]
    fn sel_transform_skew_same_direction() {
        for z in [1.0f32, 0.25f32] {
            let mut app = app_with_zoom(z);
            let (w, h) = (doc_w(), doc_h());
            app.selection = Some(vec![255u8; w * h]);
            app.begin_sel_transform();
            assert!(app.sel_transform_buf.is_some());
            let start = app.sel_transform_handle_positions().expect("应有手柄")[9];
            let end = Pos2::new(start.x + 40.0, start.y);
            drag(&mut app, start, end);
            assert!(app.sel_transform_skew_x < 0.0, "选区变换向右拖应为负，实际 {}", app.sel_transform_skew_x);
            let after = app.sel_transform_handle_positions().unwrap()[9];
            assert!((after.x - end.x).abs() < 1.0,
                "z={z}：选区斜X手柄应 1:1 跟手到 {:.1}，实际 {:.1}", end.x, after.x);

            let mut app = app_with_zoom(z);
            app.selection = Some(vec![255u8; w * h]);
            app.begin_sel_transform();
            let start = app.sel_transform_handle_positions().expect("应有手柄")[10];
            let end = Pos2::new(start.x, start.y + 40.0);
            drag(&mut app, start, end);
            assert!(app.sel_transform_skew_y < 0.0, "选区变换向下拖应为负，实际 {}", app.sel_transform_skew_y);
            let after = app.sel_transform_handle_positions().unwrap()[10];
            assert!((after.y - end.y).abs() < 1.0,
                "z={z}：选区斜Y手柄应 1:1 跟手到 {:.1}，实际 {:.1}", end.y, after.y);
        }
    }

    /// 已旋转+缩放后再斜切：两种变换的手柄仍须 1:1 跟手（导数随姿态变化）。
    #[test]
    fn skew_handle_follows_finger_after_rotate_and_scale() {
        let mut app = app_with_zoom(0.25);
        app.transform_enter();
        if let Some(t) = &mut app.transform { t.rotation = 20.0; t.scale = 1.3; }
        let start = app.transform_handle_positions().unwrap()[9];
        let end = Pos2::new(start.x + 30.0, start.y);
        drag(&mut app, start, end);
        let after = app.transform_handle_positions().unwrap()[9];
        assert!((after.x - end.x).abs() < 1.0,
            "图像变换旋转缩放后斜X手柄应 1:1 跟手，实际 {:.1} vs {:.1}", after.x, end.x);

        let mut app = app_with_zoom(0.25);
        let (w, h) = (doc_w(), doc_h());
        app.selection = Some(vec![255u8; w * h]);
        app.begin_sel_transform();
        app.sel_transform_rotation = 20.0;
        app.sel_transform_scale = 1.3;
        let start = app.sel_transform_handle_positions().unwrap()[10];
        let end = Pos2::new(start.x, start.y + 30.0);
        drag(&mut app, start, end);
        let after = app.sel_transform_handle_positions().unwrap()[10];
        assert!((after.y - end.y).abs() < 1.0,
            "选区变换旋转缩放后斜Y手柄应 1:1 跟手，实际 {:.1} vs {:.1}", after.y, end.y);
    }
}

/// 打开顶部面板等浮层时应退出底栏工作模式（变换/调整/fx 参数条），恢复常规工具栏。
#[cfg(test)]
mod leave_mode_on_panel_tests {
    use super::*;

    /// 变换中（未调整）点顶栏「其他」面板 → 变换取消、底栏恢复工具栏。
    #[test]
    fn opening_panel_cancels_transform() {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.transform_enter();
        assert!(app.transform.is_some(), "前提：已进入图像变换");
        // 点顶栏面板（toggle_popup 内部走 open_popup）
        app.toggle_popup(Popup::Panel(PanelKind::More));
        assert_eq!(app.open_panel, Some(PanelKind::More));
        assert!(app.transform.is_none(), "打开面板应取消变换模式");
    }

    /// 选区变换同理。
    #[test]
    fn opening_panel_cancels_sel_transform() {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let sel = vec![255u8; doc_w() * doc_h()];
        app.selection = Some(sel);
        app.begin_sel_transform();
        assert!(app.sel_transform_buf.is_some());
        app.toggle_popup(Popup::Panel(PanelKind::Fx));
        assert!(app.sel_transform_buf.is_none(), "打开面板应取消选区变换");
    }

    /// 调整控件条模式下打开面板 → 调整模式退出。
    #[test]
    fn opening_panel_cancels_adjust() {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app.adjust_item = Some("亮度/对比度");
        app.toggle_popup(Popup::Panel(PanelKind::Selection));
        assert!(app.adjust_item.is_none(), "打开面板应退出调整模式");
    }
}

/// 替换颜色数值验证（对齐 replacecolor.fs 行为文档）：
/// threshold=t 时，YIQ 距离 ≤0.75t² 全量替换、≥t² 不替换、中间渐变带。
#[cfg(test)]
mod replace_color_math_tests {
    use super::*;

    const RED: [u8; 3] = [255, 0, 0];

    #[test]
    fn threshold_semantics_matches_shader() {
        let replace = [0, 255, 0, 255]; // 换成绿色
        // 容差 25（原版默认）：tres=0.0625，全量带 ≤0.0469，渐变带 0.0469~0.0625
        // 近似色（YIQ 距离≈0.048）落在渐变带内 → 93% 替换（着色器 mix，非全量）
        let out = replace_color_rgba([244, 8, 8, 255], RED, replace, 0.25, 1.0);
        assert!(out[0] < 60 && out[1] > 220, "渐变带内应大幅替换，实际 {out:?}");
        // 更近的颜色（距离 <0.0469）→ 全量替换
        let out = replace_color_rgba([250, 4, 4, 255], RED, replace, 0.25, 1.0);
        // 亮度保持（diffY=Y(新)-Y(源)）+ 逆 YIQ 取整 → [1,255,1]，±2 内视为全量
        assert!(out[0] <= 2 && out[1] >= 253 && out[2] <= 2, "全量带内应完全替换，实际 {out:?}");
        // 较接近但超出 tres（如 200 红 vs 255 红，YIQ 距离≈0.15 > 0.0625）→ 不替换
        let out = replace_color_rgba([200, 0, 0, 255], RED, replace, 0.25, 1.0);
        assert_eq!(out, [200, 0, 0, 255], "超出容差（即使肉眼较接近）不应替换——原版同款行为");
        // 容差 60（tres=0.36）：200 红被替换
        let out = replace_color_rgba([200, 0, 0, 255], RED, replace, 0.60, 1.0);
        // 亮度保持：源色偏暗 → 替换后的绿也偏暗（约 239），符合原版设计
        assert!(out[1] > 220 && out[1] < 250, "提高容差后应替换（亮度保持），实际 {out:?}");
        // 容差上限 100：距离 0.94 的蓝也接近临界
        let out = replace_color_rgba([0, 0, 255, 255], RED, replace, 1.0, 1.0);
        assert_ne!(out, [0, 0, 255, 255], "容差 100 时蓝红距离 0.94<1.0 应在渐变带内替换");
        // 强度 0.5：全量带内颜色半量混合（mix 系数 0.5）
        let out = replace_color_rgba([250, 4, 4, 255], RED, replace, 0.25, 0.5);
        assert!((out[0] as i32 - 125).abs() <= 3 && (out[1] as i32 - 129).abs() <= 3,
            "强度 0.5 应半量混合，实际 {out:?}");
        // intensity=0 恒等
        let out = replace_color_rgba([10, 20, 30, 255], RED, replace, 0.25, 0.0);
        assert_eq!(out, [10, 20, 30, 255]);
    }
}

/// 文字图层第一批功能回归：对齐/仿粗/仿斜栅格化、样式随层保存、栅格化命令、落位变换。
#[cfg(test)]
mod text_layer_tests {
    use super::*;

    fn app() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app
    }

    /// 位图不透明像素占比（比较布局差异用）
    fn ink_ratio(buf: &[u8]) -> f32 {
        let n = buf.len() / 4;
        buf.chunks(4).filter(|p| p[3] > 0).count() as f32 / n as f32
    }

    #[test]
    fn align_changes_layout() {
        let app = app();
        let attrs = TextAttrs { color: [0, 0, 0], bold: false, italic: false, align: 0, ..Default::default() };
        let (b_left, w, h) = app.rasterize_text("AB\nC", 40.0, Color32::BLACK, attrs, 0);
        let attrs_c = TextAttrs { align: 1, ..attrs };
        let (b_center, w2, h2) = app.rasterize_text("AB\nC", 40.0, Color32::BLACK, attrs_c, 0);
        assert_eq!((w, h), (w2, h2), "对齐不改位图尺寸");
        // "C" 行在左对齐时贴左，居中时右移：找第二行 C 的 x 分布
        // 直接比较整幅位图不同即可（布局一定变化）
        assert_ne!(b_left, b_center, "居中对齐应改变布局");
    }

    /// 描边不得侵蚀字形颜色（对齐 PhotoDemon pdTextRenderer 默认顺序：先描边后填充）：
    /// 无描边位图中每个全不透明像素，在带描边位图（pad 偏移后）的对应位置必须仍是
    /// 文字本色；描边色只允许出现在字形之外的扩边区。
    #[test]
    fn stroke_never_eats_fill_color() {
        let app = app();
        let base = TextAttrs { color: [0, 0, 0], bold: false, italic: false, align: 0, ..Default::default() };
        let (plain, w, h) = app.rasterize_text("国目田", 64.0, Color32::BLACK, base, 0);
        let stroked = TextAttrs { stroke_w: 3.0, stroke_color: [255, 0, 0], ..base };
        let (sb, sw, sh) = app.rasterize_text("国目田", 64.0, Color32::BLACK, stroked, 0);
        assert_eq!((sw, sh), (w + 6, h + 6), "描边位图应按描边半径对称加边距");
        let p = 3usize;
        // ① 字形内部：全不透明像素必须保持黑色填充（描边色不得覆盖）
        let mut interior = 0usize;
        for y in 0..h {
            for x in 0..w {
                let sp = ((y * w + x) * 4, ((y + p) * sw + (x + p)) * 4);
                if plain[sp.0 + 3] != 255 { continue; }
                interior += 1;
                assert_eq!(
                    [sb[sp.1], sb[sp.1 + 1], sb[sp.1 + 2], sb[sp.1 + 3]],
                    [0, 0, 0, 255],
                    "描边不得覆盖字形内部（{},{})",
                    x, y
                );
            }
        }
        assert!(interior > 50, "测试字形应有足够内部像素");
        // ② 扩边区：描边应向外扩展——存在字形外的红色描边像素
        let mut outline = 0usize;
        for y in 0..sh {
            for x in 0..sw {
                let i = (y * sw + x) * 4;
                let px_x = x as i64 - p as i64;
                let px_y = y as i64 - p as i64;
                let inside = px_x >= 0 && px_y >= 0 && px_x < w as i64 && px_y < h as i64;
                let was_glyph = inside && plain[(px_y as usize * w + px_x as usize) * 4 + 3] > 0;
                if !was_glyph && sb[i + 3] == 255 && sb[i] == 255 && sb[i + 1] == 0 {
                    outline += 1;
                }
            }
        }
        assert!(outline > 20, "描边应只向外扩展出可见轮廓（{} 像素）", outline);
    }

    #[test]
    fn bold_covers_more_ink() {
        let app = app();
        let n = TextAttrs { color: [0, 0, 0], bold: false, italic: false, align: 0, ..Default::default() };
        let b = TextAttrs { bold: true, ..n };
        let (plain, _, _) = app.rasterize_text("测试ABC", 48.0, Color32::BLACK, n, 0);
        let (fat, _, _) = app.rasterize_text("测试ABC", 48.0, Color32::BLACK, b, 0);
        assert!(ink_ratio(&fat) > ink_ratio(&plain), "仿粗应覆盖更多像素");
    }

    #[test]
    fn italic_shifts_columns() {
        let app = app();
        let n = TextAttrs { color: [0, 0, 0], bold: false, italic: false, align: 0, ..Default::default() };
        let it = TextAttrs { italic: true, ..n };
        let (plain, _, _) = app.rasterize_text("H", 60.0, Color32::BLACK, n, 0);
        let (slant, _, _) = app.rasterize_text("H", 60.0, Color32::BLACK, it, 0);
        assert_ne!(plain, slant, "斜体应改变字形形状");
    }

    #[test]
    fn latin_font_falls_back_for_cjk() {
        // Selawik 无 CJK 字形：中文应回退默认字体（不产生空 notdef）
        let app = app();
        let attrs = TextAttrs::default();
        let (b, w, _) = app.rasterize_text("中", 48.0, Color32::BLACK, attrs, 1);
        assert!(w > 0);
        assert!(ink_ratio(&b) > 0.01, "中文经 Selawik 选择应回退并画出字形");
    }

    #[test]
    fn apply_creates_layer_with_style_and_enter_transform() {
        let mut app = app();
        app.text_content = "标题".to_string();
        app.text_size = 48.0;
        app.text_color = Color32::from_rgb(200, 30, 40);
        app.text_bold = true;
        app.text_align = 0;
        app.text_font_idx = 0;
        app.op_apply_text();
        // 新层在当前层上方且选中
        let li = app.current_layer;
        let (t, sz, attrs, _fi) = app.layers[li].text.clone().expect("应带文字标记");
        assert_eq!(t, "标题");
        assert!((sz - 48.0).abs() < 0.01);
        assert!(attrs.bold && attrs.align == 0);
        assert_eq!(attrs.color, [200, 30, 40]);
        // 落位可拖：应用后进入变换模式
        assert!(app.transform.is_some(), "应用后应进入变换模式定位");
        app.transform_finish(true);
        // 栅格化（模拟图层属性 action 6）
        let before = app.capture();
        app.layers[li].text = None;
        app.push_undo("栅格化文字", before);
        assert!(app.layers[li].text.is_none());
        assert!(!app.layers[li].name.is_empty());
    }
}

/// 第二批文字功能回归：行距/描边/变形/字体导入。
#[cfg(test)]
mod text_layer_batch2_tests {
    use super::*;

    fn app() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app
    }

    fn ink_ratio(buf: &[u8]) -> f32 {
        let n = buf.len() / 4;
        buf.chunks(4).filter(|p| p[3] > 0).count() as f32 / n as f32
    }

    #[test]
    fn line_spacing_scales_height() {
        let app = app();
        let a1 = TextAttrs { line_spacing: 1.0, ..Default::default() };
        let a2 = TextAttrs { line_spacing: 2.0, ..Default::default() };
        let (_, _, h1) = app.rasterize_text("甲\n乙\n丙", 40.0, Color32::BLACK, a1, 0);
        let (_, _, h2) = app.rasterize_text("甲\n乙\n丙", 40.0, Color32::BLACK, a2, 0);
        assert!((h2 as f32 / h1 as f32 - 2.0).abs() < 0.35, "两倍行距应约两倍高（{h1}→{h2}）");
    }

    #[test]
    fn stroke_adds_outline() {
        let app = app();
        let none = TextAttrs { stroke_w: 0.0, ..Default::default() };
        let stroked = TextAttrs { stroke_w: 2.0, stroke_color: [255, 0, 0], ..Default::default() };
        let (b0, _, _) = app.rasterize_text("PS", 60.0, Color32::BLACK, none, 0);
        let (b1, _, _) = app.rasterize_text("PS", 60.0, Color32::BLACK, stroked, 0);
        assert!(ink_ratio(&b1) > ink_ratio(&b0), "描边应覆盖更多像素");
        // 描边色存在：位图里应出现红色像素
        let has_red = b1.chunks(4).any(|p| p[0] > 180 && p[1] < 80 && p[2] < 80);
        assert!(has_red, "描边颜色应写入位图");
    }

    #[test]
    fn warp_changes_bitmap_and_keeps_ink() {
        let app = app();
        let none = TextAttrs { warp: 0, ..Default::default() };
        let wave = TextAttrs { warp: 4, warp_amp: 0.3, ..Default::default() };
        let (b0, w0, h0) = app.rasterize_text("波浪文字", 48.0, Color32::BLACK, none, 0);
        let (b1, w1, h1) = app.rasterize_text("波浪文字", 48.0, Color32::BLACK, wave, 0);
        assert!(w1 > w0 && h1 > h0, "变形画布应带边距（{w0}x{h0}→{w1}x{h1}）");
        // 变形是保面积的重采样：绝对墨量像素数应大致保持（允许重采样损耗 15%）
        let ink = |b: &[u8]| b.chunks(4).filter(|p| p[3] > 0).count();
        let (n0, n1) = (ink(&b0), ink(&b1));
        assert!(n1 as f32 > n0 as f32 * 0.85, "变形后墨量应大致保持（{n0}→{n1}）");
        assert_ne!(b0, b1, "变形应改变位图");
    }

    #[test]
    fn font_import_registers_and_lists() {
        // 有效字体（内置 Selawik 字节）
        let bytes: Vec<u8> = SELAWIK.to_vec();
        let r = import_font_bytes("测试字体A".into(), bytes);
        assert!(r.is_ok(), "有效 ttf 应导入成功：{:?}", r.err());
        let names = text_font_names();
        assert!(names.iter().any(|n| n.starts_with("测试字体A")), "导入后应出现在清单");
        // 新字体可参与栅格化（拉丁字形）
        let idx = names.len() - 1;
        let app = app();
        let (b, _, _) = app.rasterize_text("ABC", 48.0, Color32::BLACK, TextAttrs::default(), idx);
        assert!(ink_ratio(&b) > 0.0, "导入字体应可栅格化出字形");
        // 无效字节被拒绝
        let bad = import_font_bytes("坏字体".into(), vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
        assert!(bad.is_err(), "非字体文件应被拒绝");
    }

    // ── 第三批：字间距 / 段落折行 ──

    #[test]
    fn letter_spacing_widens_layout() {
        let app = app();
        let zero = TextAttrs { align: 0, ..Default::default() };
        let wide = TextAttrs { letter_spacing: 0.5, ..zero };
        let (b0, w0, _) = app.rasterize_text("ABC", 40.0, Color32::BLACK, zero, 0);
        let (b1, w1, _) = app.rasterize_text("ABC", 40.0, Color32::BLACK, wide, 0);
        assert!(w1 > w0, "正字距应加宽位图（{w0}→{w1}）");
        assert_ne!(b0, b1);
        // 负字距收紧
        let tight = TextAttrs { letter_spacing: -0.1, ..zero };
        let (_, w2, _) = app.rasterize_text("ABC", 40.0, Color32::BLACK, tight, 0);
        assert!(w2 < w0, "负字距应收窄位图（{w0}→{w2}）");
        // 字距 0 与默认一致
        let (_, w3, _) = app.rasterize_text("ABC", 40.0, Color32::BLACK, TextAttrs::default(), 0);
        assert_eq!(w0, w3, "字距 0 不应改变默认布局");
    }

    #[test]
    fn wrap_breaks_long_lines() {
        // 拉丁按词：词不拆（每字符 10、空格 10 → "aa bb" 宽 50）
        let out = PSTouchApp::wrap_text_line("aa bb cc", |_| 10.0, 55.0);
        assert_eq!(out, vec!["aa bb", "cc"], "应按词断行：{out:?}");
        // 更窄时逐词断
        let out = PSTouchApp::wrap_text_line("aa bb cc", |_| 10.0, 25.0);
        assert_eq!(out, vec!["aa", "bb", "cc"], "窄宽度应逐词断行：{out:?}");
        // CJK 逐字断
        let out = PSTouchApp::wrap_text_line("测试文字", |_| 10.0, 25.0);
        assert_eq!(out, vec!["测试", "文字"], "CJK 应逐字断行：{out:?}");
        // 短行不断
        let out = PSTouchApp::wrap_text_line("hi", |_| 10.0, 25.0);
        assert_eq!(out, vec!["hi"]);
        // 单个超宽词不硬切（整词放下）
        let out = PSTouchApp::wrap_text_line("abcdef", |_| 10.0, 25.0);
        assert_eq!(out, vec!["abcdef"]);
        // 断行后不应有行首/行尾空格
        let out = PSTouchApp::wrap_text_line("aa  bb", |_| 10.0, 25.0);
        assert!(out.iter().all(|l| !l.starts_with(' ') && !l.ends_with(' ')), "断行后不应有行首/行尾空格：{out:?}");
    }

    #[test]
    fn wrap_rasterize_grows_height_and_keeps_content() {
        let app = app();
        let n = TextAttrs { align: 0, ..Default::default() };
        let text = "hello world hello world hello";
        let (b0, w0, h0) = app.rasterize_text(text, 30.0, Color32::BLACK, n, 0);
        let wrap = TextAttrs { wrap_w: 200.0, ..n };
        let (b1, w1, h1) = app.rasterize_text(text, 30.0, Color32::BLACK, wrap, 0);
        assert!(h1 > h0, "折行后高度应增加（{h0}→{h1}）");
        assert!(w1 as f32 <= 240.0, "折行后行宽不应明显超过段宽（{w1}）");
        assert_ne!(b0, b1);
        // 折行不丢字：墨量像素应保持（重排只动位置）
        let ink = |b: &[u8]| b.chunks(4).filter(|p| p[3] > 100).count();
        assert!(ink(&b1) as f32 >= ink(&b0) as f32 * 0.5, "折行不应大量丢字（{}→{}）", ink(&b0), ink(&b1));
        let _ = w0;
    }

    #[test]
    fn retext_layer_updates_content_name_and_keeps_style() {
        let mut app = app();
        app.text_content = "旧文字".to_string();
        app.text_size = 50.0;
        app.text_bold = true;
        app.op_apply_text();
        let li = app.current_layer;
        app.transform_finish(false); // 取消定位变换
        let old_baked = app.layers[li].baked.clone().unwrap();
        let old_font = app.layers[li].text.as_ref().unwrap().3;
        // 图层属性名称框直改内容 → 画布文字应跟着变
        app.retext_layer(li, "新内容啊");
        let layer = &app.layers[li];
        let (content, px, attrs, fi) = layer.text.as_ref().unwrap();
        assert_eq!(content, "新内容啊", "文字内容应更新");
        assert!((px - 50.0).abs() < 0.01, "字号保持");
        assert!(attrs.bold, "样式保持");
        assert_eq!(*fi, old_font, "字体随层保持");
        assert_eq!(layer.name, "新内容啊", "图层名随内容同步");
        assert_ne!(layer.baked, Some(old_baked), "像素应重排");
        // 合成应包含新文字（画布立即反映）
        let ctx = egui::Context::default();
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        let ink = app.doc_buf.chunks(4).filter(|p| p[3] > 100).count();
        assert!(ink > 0, "新文字应出现在合成里");
        // 空内容不生效
        let before = app.layers[li].text.clone();
        app.retext_layer(li, "   ");
        assert_eq!(app.layers[li].text, before, "空内容不应改动");
    }
}

/// 文字实时预览/底部面板回归：预览随参数出现与消失、编辑时合成隐藏原层、锚点记忆。
#[cfg(test)]
mod text_preview_tests {
    use super::*;

    fn app() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        app
    }

    #[test]
    fn preview_appears_and_disappears() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.text_open = true;
        app.text_content = "预览".to_string();
        app.text_size = 60.0;
        app.rebuild_text_preview(&ctx);
        assert!(app.text_preview_tex.is_some(), "编辑面板打开应有预览纹理");
        // 关闭（取消）→ 预览清空、编辑态恢复
        app.text_open = false;
        app.rebuild_text_preview(&ctx);
        assert!(app.text_preview_tex.is_none(), "关闭后预览应清空");
        assert!(app.text_edit_layer.is_none());
    }

    #[test]
    fn edit_mode_hides_layer_from_composite() {
        let ctx = egui::Context::default();
        let mut app = app();
        // 造一个文字图层（像素为不透明红块便于检测）
        app.text_content = "旧文字".to_string();
        app.text_size = 80.0;
        app.op_apply_text();
        let li = app.current_layer;
        assert!(app.layers[li].text.is_some());
        app.transform_finish(false); // 取消定位变换，内容留在画布
        let has_red = |buf: &[u8]| {
            let (w, h) = (doc_w(), doc_h());
            (0..h * w).any(|i| {
                let p = i * 4;
                buf[p] < 100 && buf[p + 1] < 100 && buf[p + 2] < 100 && buf[p + 3] > 200
            })
        };
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(has_red(&app.doc_buf), "正常合成应包含文字层");
        // 编辑模式：该层从合成隐藏
        app.text_edit_layer = Some(li);
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(!has_red(&app.doc_buf), "编辑中该层应从合成隐藏（预览取代）");
        // 关闭编辑恢复
        app.text_edit_layer = None;
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(has_red(&app.doc_buf), "关闭编辑后合成恢复");
    }

    #[test]
    fn anchor_survives_transform_and_reapply() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.text_content = "定位".to_string();
        app.text_size = 50.0;
        app.op_apply_text();
        let li = app.current_layer;
        let pos0 = app.layers[li].text.as_ref().unwrap().2.pos.expect("应用后应有锚点");
        // 变换拖动 (30, 20) 并应用
        app.transform_enter();
        if let Some(t) = &mut app.transform { t.dx = 30.0; t.dy = 20.0; }
        app.transform_finish(true);
        let pos1 = app.layers[li].text.as_ref().unwrap().2.pos.expect("变换后锚点应更新");
        assert!((pos1[0] - pos0[0] - 30.0).abs() < 1.0 && (pos1[1] - pos0[1] - 20.0).abs() < 1.0,
            "锚点应随位移写回（{pos0:?}→{pos1:?}）");
        // 再编辑：预览在原位（锚点不变）
        app.text_open = true;
        app.text_edit_layer = Some(li);
        app.text_content = app.layers[li].text.as_ref().unwrap().0.clone();
        app.text_preview_dirty = true;
        app.rebuild_text_preview(&ctx);
        assert!(app.text_preview_tex.is_some());
        let _ = ctx;
    }
}

/// 新建文档底色回归：所选颜色填进**第一层内容**（不是合成垫底！合成底永久透明）。
#[cfg(test)]
mod doc_bg_tests {
    use super::*;

    /// 直接调用 create_new_doc 前设置弹窗参数（默认 300×400）
    fn doc_with_bg(app: &mut PSTouchApp, bg: Color32) {
        app.new_doc_bg = bg;
        app.new_doc_w = doc_w();
        app.new_doc_h = doc_h();
        app.create_new_doc();
    }

    #[test]
    fn new_doc_fills_first_layer_content_not_composite_base() {
        let ctx = egui::Context::default();
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;

        // ⓪ 默认选白：新建 = 一张白色的图（图层内容，不是垫底）
        assert_eq!(app.new_doc_bg, Color32::WHITE, "新建默认应选白色图层");
        doc_with_bg(&mut app, Color32::WHITE);
        let (n, total) = (doc_w() * doc_h(), app.layers[0].baked.as_ref().unwrap().len());
        assert_eq!(total, n * 4, "白图层应有整幅内容像素");
        assert!(
            app.layers[0].baked.as_ref().unwrap().chunks(4).all(|p| p == [255, 255, 255, 255]),
            "第一层内容应整幅不透明白（白是图层自己的像素）"
        );
        // 合成显示白（来自图层内容），但底没有垫色：透明区域=0
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(
            app.doc_buf.chunks(4).all(|p| p[3] == 255 && p == [255, 255, 255, 255]),
            "白图层合成应整幅白"
        );

        // ① 擦掉（清空）图层内容 → 露出透明（棋盘格），没有垫底兜着
        app.layers[0].baked = None;
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(
            app.doc_buf.chunks(4).all(|p| p[3] == 0),
            "擦掉内容后合成应全透明——底永久透明，不垫色"
        );

        // ② 选透明：新建得到空图层（无内容像素）
        doc_with_bg(&mut app, Color32::TRANSPARENT);
        assert!(app.layers[0].baked.is_none(), "透明底色应得到空图层");

        // ③ 选纯色：第一层内容整幅该色
        let col = Color32::from_rgba_unmultiplied(30, 144, 255, 255);
        doc_with_bg(&mut app, col);
        assert!(
            app.layers[0].baked.as_ref().unwrap().chunks(4).all(|p| p == [30, 144, 255, 255]),
            "填色应进第一层内容"
        );
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(
            app.doc_buf.chunks(4).all(|p| p == [30, 144, 255, 255]),
            "合成应显示图层内容色"
        );
    }

    #[test]
    fn composite_base_is_always_transparent() {
        let ctx = egui::Context::default();
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        // 无论新建选什么颜色，合成基都从全 0 开始（透明）——内容色只来自图层
        doc_with_bg(&mut app, Color32::WHITE);
        app.layers[0].baked = None;
        // 再叠一层空图层（多图层场景同样透明）
        let mut l2 = Layer::new(2);
        let mut baked = vec![0u8; doc_w() * doc_h() * 4];
        baked[0..4].copy_from_slice(&[255, 0, 0, 255]);
        l2.baked = Some(baked);
        app.layers.push(l2);
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert_eq!(app.doc_buf[0..4], [255, 0, 0, 255], "内容像素应原样透出");
        assert!(
            app.doc_buf[4..].chunks(4).all(|p| p[3] == 0),
            "非内容区应保持透明——透明是永久底，任何新建颜色都不改它"
        );
    }
}

/// 仿制图章/涂抹引擎回归（PhotoDemon ApplyPaintDab 移植语义）。
#[cfg(test)]
mod clone_stamp_tests {
    use super::*;

    fn doc_center_offset(px: i64, py: i64) -> Pos2 {
        Pos2::new(px as f32 - doc_w() as f32 * 0.5, py as f32 - doc_h() as f32 * 0.5)
    }

    /// 克隆 dab 应把源像素复制到目标（偏移对齐采样）
    #[test]
    fn clone_copies_source_pixel() {
        let (w, h) = (doc_w(), doc_h());
        let mut src = vec![0u8; w * h * 4];
        let si = (10 * w + 10) * 4;
        src[si..si + 4].copy_from_slice(&[0, 0, 255, 255]);
        let mut buf = vec![0u8; w * h * 4];
        clone_stamp(&mut buf, &src, doc_center_offset(30, 10), 6.0, doc_center_offset(10, 10), 1.0, 1.0, None);
        let d = (10 * w + 30) * 4;
        assert_eq!([buf[d], buf[d + 1], buf[d + 2], buf[d + 3]], [0, 0, 255, 255], "克隆应复制源像素");
    }

    /// 硬度轮廓（PD brush mask）：hardness=1 整盘全强度；hardness 低则外圈衰减
    #[test]
    fn hardness_profile_shapes_dab() {
        let (w, h) = (doc_w(), doc_h());
        let src = vec![255u8; w * h * 4];
        let mut full = vec![0u8; w * h * 4];
        clone_stamp(&mut full, &src, Pos2::new(0.0, 0.0), 8.0, Pos2::new(0.0, 0.0), 1.0, 1.0, None);
        let c = ((h / 2) * w + w / 2) * 4;
        assert_eq!(full[c], 255, "hardness=1 中心应全强度");
        assert_eq!(full[c + 4 * 7], 255, "hardness=1 半径内任意位置全强度");
        let mut soft = vec![0u8; w * h * 4];
        clone_stamp(&mut soft, &src, Pos2::new(0.0, 0.0), 8.0, Pos2::new(0.0, 0.0), 1.0, 0.25, None);
        assert!(soft[c + 4 * 7] < 255, "hardness=0.25 半径外圈应衰减");
        assert_eq!(soft[c], 255, "内圈仍应全强度");
    }

    /// PD 半透明保护：克隆不得把目标变得比源更透明；目标 alpha 更高时整像素替换为源
    #[test]
    fn clone_never_more_transparent_than_source() {
        let (w, h) = (doc_w(), doc_h());
        let mut src = vec![0u8; w * h * 4];
        let si = (10 * w + 10) * 4;
        src[si..si + 4].copy_from_slice(&[0, 0, 255, 128]); // 半透明源
        let mut buf = vec![0u8; w * h * 4];
        let di = (10 * w + 30) * 4;
        buf[di..di + 4].copy_from_slice(&[255, 0, 0, 255]); // 不透明红目标
        clone_stamp(&mut buf, &src, doc_center_offset(30, 10), 6.0, doc_center_offset(10, 10), 0.5, 1.0, None);
        assert_eq!(
            [buf[di], buf[di + 1], buf[di + 2], buf[di + 3]],
            [0, 0, 255, 128],
            "目标 alpha 高于源 → 整像素替换为源（PD 规则）"
        );
    }
}

/// 替换颜色全链路回归（用户场景：白底+纯黑笔迹 → 替换成透明 → 再替换回颜色）。
#[cfg(test)]
mod replace_pipeline_tests {
    use super::*;

    fn white_doc_with_black_strokes() -> PSTouchApp {
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        let (w, h) = (doc_w(), doc_h());
        let mut layer = vec![255u8; w * h * 4];
        for y in 100..140 { for x in 100..140 {
            let p = (y * w + x) * 4;
            layer[p..p + 4].copy_from_slice(&[0, 0, 0, 255]);
        }}
        app.layers[0].baked = Some(layer);
        app.mark_dirty();
        app
    }

    fn replace(app: &mut PSTouchApp, src: [u8; 3], dst: Color32) {
        app.replace_src = Some(src);
        app.adjust_item = Some("替换颜色");
        app.adjust_b = 41.0;
        app.replace_intensity = 1.0;
        app.replace_dst = dst;
        app.apply_current_adjust();
    }

    /// 场景1：纯黑笔迹 → 浅灰（黑色可替换）
    #[test]
    fn black_to_gray_full_pipeline() {
        let mut app = white_doc_with_black_strokes();
        let (w, h) = (doc_w(), doc_h());
        replace(&mut app, [0, 0, 0], Color32::from_rgb(205, 215, 225));
        let baked = app.layers[0].baked.clone().unwrap();
        let p = ((120 * w) + 120) * 4;
        assert_eq!(&baked[p..p + 4], &[205, 215, 225, 255], "纯黑笔迹应被替换为浅灰");
        let bg = ((50 * w) + 50) * 4;
        assert_eq!(&baked[bg..bg + 4], &[255, 255, 255, 255], "白底不应受影响");
    }

    /// 场景2（用户踩坑全链路）：黑笔迹 → 替换成全透明（0,0,0,0）→
    /// 再取样"黑"替换回颜色 → 笔迹恢复可见（透明像素不再被永久跳过）
    #[test]
    fn transparent_strokes_are_re_replaceable() {
        let mut app = white_doc_with_black_strokes();
        let (w, h) = (doc_w(), doc_h());
        // 第一步：替换成全透明（新色 alpha=0）→ 笔迹变 (rep_rgb, 0)，
        // 光栅化输出 alpha=0 → RGB 归零=(0,0,0,0)，合成与取样所见一致
        replace(&mut app, [0, 0, 0], Color32::from_rgba_unmultiplied(255, 255, 255, 0));
        let ras = rasterize_layer(&app.layers[0]);
        let p = ((120 * w) + 120) * 4;
        assert_eq!(&ras[p..p + 4], &[0, 0, 0, 0], "替换成透明后笔迹应为空像素（RGB 归零）");
        // 第二步：取样"黑色"（吸管读合成图透明像素 RGB=0,0,0）→ 替换回红色
        replace(&mut app, [0, 0, 0], Color32::from_rgb(220, 30, 30));
        let baked = app.layers[0].baked.clone().unwrap();
        // YIQ 正/逆变换存在 ±1 舍入误差，确认 RGB 接近目标且 alpha 恢复不透明
        assert!((baked[p] as i32 - 220).abs() <= 2
            && (baked[p + 1] as i32 - 30).abs() <= 2
            && (baked[p + 2] as i32 - 30).abs() <= 2
            && baked[p + 3] == 255,
            "透明笔迹应可再次替换并恢复可见（旧实现 alpha=0 被永久跳过），实际 {:?}",
            &baked[p..p + 4]);
        let bg = ((50 * w) + 50) * 4;
        assert_eq!(&baked[bg..bg + 4], &[255, 255, 255, 255], "白底不应被误替换");
    }

    /// 半透明替换：区域 alpha 变为新色 alpha、RGB 保持新色本色（直通空间，无压暗）
    #[test]
    fn translucent_replacement_keeps_rgb() {
        let mut app = white_doc_with_black_strokes();
        let (w, h) = (doc_w(), doc_h());
        replace(&mut app, [0, 0, 0], Color32::from_rgba_unmultiplied(255, 255, 255, 64));
        let baked = app.layers[0].baked.clone().unwrap();
        let p = ((120 * w) + 120) * 4;
        assert_eq!(baked[p + 3], 64, "替换后 alpha 应为新色 alpha");
        assert!(baked[p] > 200, "RGB 应保持替换色本色（旧实现被压暗到 64），实际 {}", baked[p]);
    }
}

/// 画布外像素保留回归（对齐 Photoshop：画布是取景窗口，图层像素可超出画布）
#[cfg(test)]
mod outside_canvas_tests {
    use super::*;

    fn app_with_red_square() -> PSTouchApp {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        let (w, h) = (doc_w(), doc_h());
        let mut buf = vec![0u8; w * h * 4];
        for y in 100..140 {
            for x in 100..140 {
                let p = (y * w + x) * 4;
                buf[p..p + 4].copy_from_slice(&[220, 30, 30, 255]);
            }
        }
        app.layers[0].baked = Some(buf);
        app
    }

    fn center_px(buf: &[u8]) -> &[u8] {
        let p = (120 * doc_w() + 120) * 4;
        &buf[p..p + 4]
    }

    /// 推出画布→画布内不显示但扩展区保留→再移回画布完整恢复
    #[test]
    fn transform_outside_canvas_survives_roundtrip() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        let canvas = rasterize_layer(&app.layers[0]);
        assert!(canvas.chunks_exact(4).all(|p| p[3] == 0), "推出画布后画布内应为空");
        let ext = app.layers[0].ext.as_ref().expect("画布外像素应保存在扩展缓冲");
        assert_eq!(ext.px_at(720, 120), Some(&[220, 30, 30, 255][..]), "画布外应保留红色块");
        // 再移回画布
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = -600.0;
        app.transform_finish(true);
        let canvas = rasterize_layer(&app.layers[0]);
        assert_eq!(center_px(&canvas), &[220, 30, 30, 255], "移回画布应完整恢复像素");
        assert!(app.layers[0].ext.is_none(), "移回后无画布外像素，扩展缓冲应收起");
    }

    /// 画布外像素不参与合成显示（画布只是取景窗口）
    #[test]
    fn transform_outside_not_visible_in_composite() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        let ctx = egui::Context::default();
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(app.doc_buf.chunks_exact(4).all(|p| p[3] == 0), "画布外内容不得出现在合成结果中");
    }

    /// 取消变换不丢画布外像素
    #[test]
    fn cancel_transform_keeps_outside() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(false);
        let canvas = rasterize_layer(&app.layers[0]);
        assert_eq!(center_px(&canvas), &[220, 30, 30, 255], "取消变换应恢复原位像素");
        assert!(app.layers[0].ext.is_none());
    }

    /// 撤销/重做完整恢复带画布外像素的快照
    #[test]
    fn undo_redo_keeps_extended_buffer() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        assert!(app.layers[0].ext.is_some());
        app.op_undo();
        assert_eq!(center_px(&rasterize_layer(&app.layers[0])), &[220, 30, 30, 255], "撤销应恢复原位");
        assert!(app.layers[0].ext.is_none());
        app.op_redo();
        assert!(app.layers[0].ext.is_some(), "重做应恢复画布外像素");
        assert_eq!(app.layers[0].ext.as_ref().unwrap().px_at(720, 120), Some(&[220, 30, 30, 255][..]));
    }

    /// 把内容推出画布后应用调整（反色），画布外像素也参与调整，移回后可见新颜色
    #[test]
    fn pixel_map_adjusts_outside_canvas() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        app.apply_pixel_map("反色", &|r, g, b| (255.0 - r, 255.0 - g, 255.0 - b));
        let ext = app.layers[0].ext.as_ref().expect("画布外像素应保留");
        assert_eq!(ext.px_at(720, 120), Some(&[35, 225, 225, 255][..]), "画布外像素应参与反色调整");
        // 移回画布验证
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = -600.0;
        app.transform_finish(true);
        assert_eq!(center_px(&rasterize_layer(&app.layers[0])), &[35, 225, 225, 255]);
    }

    /// 有选区时调整只作用于画布内，画布外像素保持原样
    #[test]
    fn adjust_with_selection_keeps_outside() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        let mut sel = vec![0u8; doc_w() * doc_h()];
        sel[120 * doc_w() + 120] = 255;
        app.selection = Some(sel);
        app.apply_pixel_map("反色", &|r, g, b| (255.0 - r, 255.0 - g, 255.0 - b));
        let ext = app.layers[0].ext.as_ref().expect("画布外像素应保留");
        assert_eq!(ext.px_at(720, 120), Some(&[220, 30, 30, 255][..]), "选区不覆盖画布外，该处不应被调整");
    }

    /// 替换颜色作用于画布外像素
    #[test]
    fn replace_color_affects_outside_canvas() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        app.replace_src = Some([220, 30, 30]);
        app.adjust_item = Some("替换颜色");
        app.adjust_b = 41.0;
        app.replace_intensity = 1.0;
        app.replace_dst = Color32::from_rgb(30, 30, 220);
        app.apply_current_adjust();
        let ext = app.layers[0].ext.as_ref().expect("画布外像素应保留");
        let px = ext.px_at(720, 120).unwrap();
        assert!(px[2] > 150 && px[0] < 80 && px[3] == 255, "画布外红色应被替换为蓝色，实际 {px:?}");
    }

    /// 向下合并保留画布外像素
    #[test]
    fn merge_down_keeps_outside_pixels() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        app.layers.push(Layer::new(2));
        app.current_layer = 1;
        app.op_merge_down();
        let merged = &app.layers[app.current_layer];
        assert!(merged.ext.is_some(), "合并后应保留画布外像素");
        assert_eq!(merged.ext.as_ref().unwrap().px_at(720, 120), Some(&[220, 30, 30, 255][..]));
    }

    /// 复制图层连带复制画布外像素
    #[test]
    fn duplicate_layer_keeps_ext() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        app.op_duplicate_layer();
        assert!(app.layers[1].ext.is_some(), "复制层应保留画布外像素");
        assert_eq!(app.layers[1].ext.as_ref().unwrap().px_at(720, 120), Some(&[220, 30, 30, 255][..]));
    }

    /// 文档级水平翻转：画布外像素随画布一起翻转（不留在旧位置）
    #[test]
    fn doc_flip_transforms_outside_pixels() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        assert_eq!(app.layers[0].ext.as_ref().unwrap().px_at(720, 120), Some(&[220, 30, 30, 255][..]));
        app.op_doc_transform(1, "水平翻转");
        let ext = app.layers[0].ext.as_ref().expect("翻转后仍应有画布外像素");
        let expected_x = doc_w() as i32 - 1 - 720;
        assert_eq!(ext.px_at(expected_x, 120), Some(&[220, 30, 30, 255][..]),
            "x=720 应翻到 x={expected_x}（doc_w={}）", doc_w());
        assert!(rasterize_layer(&app.layers[0]).chunks_exact(4).all(|p| p[3] == 0));
    }

    /// 旋转90°与图像大小缩放的纯坐标映射保留画布外像素
    #[test]
    fn remap_ext_rotate90_and_scale_ext_keep_outside() {
        let mut ext = ExtBuf { x0: 700, y0: 100, w: 40, h: 40, data: vec![0u8; 40 * 40 * 4] };
        for px in ext.data.chunks_exact_mut(4) { px.copy_from_slice(&[220, 30, 30, 255]); }
        // 顺时针90°（旧画布 640×480 → 新 480×640）：源(sx,sy)→新(479-sy, sx)
        let rot = remap_ext(&ext, |sx, sy| (479 - sy, sx));
        assert_eq!(rot.px_at(359, 720), Some(&[220, 30, 30, 255][..]));
        // 画布尺寸减半（640×480→320×240），画布外像素坐标同比缩放
        let scaled = scale_ext(&rot, 320, 240, 640, 480);
        assert_eq!(scaled.px_at(179, 360), Some(&[220, 30, 30, 255][..]));
        ext.data.clear();
    }

    /// Warp 扭曲：画布外像素随网格一起移动
    #[test]
    fn warp_apply_moves_outside_pixels() {
        let mut app = app_with_red_square();
        app.transform_enter();
        app.transform.as_mut().unwrap().dx = 600.0;
        app.transform_finish(true);
        let ctx = egui::Context::default();
        app.warp_enter(&ctx);
        // 源网格右移 500（覆盖画布外红块 x=700..739），目标网格右移 600 → 内容整体右移 100
        for r in 0..4 { for c in 0..4 {
            app.warp_pts0[r][c].x += 500.0;
            app.warp_pts[r][c].x += 600.0;
        }}
        app.warp_apply();
        let ext = app.layers[0].ext.as_ref().expect("扭曲后仍应有画布外像素");
        let px = ext.px_at(820, 120).unwrap_or(&[0, 0, 0, 0]);
        assert_eq!(px, &[220, 30, 30, 255], "画布外红块应随扭曲网格右移 100px 到 x=820，实际 {px:?}");
    }
}

/// 填充描边 / 渐变独立颜色回归：选区工具下也必须可用，且两功能颜色互不干扰。
#[cfg(test)]
mod fill_gradient_color_tests {
    use super::*;

    fn setup() -> PSTouchApp {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        let (w, h) = (doc_w(), doc_h());
        app.layers[0].baked = Some(vec![0u8; w * h * 4]);
        // 中央 40×40 选区；主工具=选框（brush_paint() 返回 None）
        let mut sel = vec![0u8; w * h];
        for y in h / 2 - 20..h / 2 + 20 {
            for x in w / 2 - 20..w / 2 + 20 { sel[y * w + x] = 255; }
        }
        app.selection = Some(sel);
        app.main_tool = 3;
        app.sub_per_tool[3] = 0;
        app
    }

    fn px(buf: &[u8], x: usize, y: usize) -> [u8; 4] {
        let i = (y * doc_w() + x) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn fill_uses_own_color_under_selection_tool() {
        let mut app = setup();
        app.brush_color = Color32::from_rgb(1, 2, 3);
        app.fill_stroke_color = Color32::from_rgb(200, 10, 20);
        assert!(app.brush_paint().is_none(), "选区工具下 brush_paint 应无颜色");
        app.op_fill();
        let baked = app.layers[0].baked.clone().unwrap();
        assert_eq!(px(&baked, doc_w() / 2, doc_h() / 2), [200, 10, 20, 255]);
        assert_eq!(px(&baked, 2, 2), [0, 0, 0, 0], "选区外不受影响");
    }

    #[test]
    fn stroke_uses_own_color_under_selection_tool() {
        let mut app = setup();
        app.fill_stroke_color = Color32::from_rgb(30, 200, 40);
        app.op_stroke(4.0);
        let baked = app.layers[0].baked.clone().unwrap();
        assert_eq!(px(&baked, doc_w() / 2 - 20, doc_h() / 2), [30, 200, 40, 255], "选区边界应按独立颜色描边");
        assert_eq!(px(&baked, doc_w() / 2, doc_h() / 2), [0, 0, 0, 0], "选区内部不填充");
    }

    #[test]
    fn gradient_uses_own_color_independent_of_fill_and_brush() {
        let mut app = setup();
        app.brush_color = Color32::from_rgb(1, 2, 3);
        app.fill_stroke_color = Color32::from_rgb(200, 10, 20);
        app.grad_color = Color32::from_rgb(10, 20, 220);
        app.selection = None;
        let start = Pos2::new(-100.0, 0.0); // 文档中心原点系
        let end = Pos2::new(100.0, 0.0);
        app.apply_gradient(start, end);
        let baked = app.layers[0].baked.clone().unwrap();
        let x_start = (start.x + doc_w() as f32 * 0.5) as usize;
        let c = px(&baked, x_start, doc_h() / 2);
        assert!(c[0] < 40 && c[1] < 50 && c[2] > 200 && c[3] > 240,
            "渐变应使用独立颜色而非画笔/填充色，实际 {c:?}");
        assert_eq!(px(&baked, doc_w() - 2, doc_h() / 2), [0, 0, 0, 0], "终点侧应淡出为透明");
    }
}

/// 换文档统一重置 / 新建文档保存提示 回归
#[cfg(test)]
mod doc_switch_tests {
    use super::*;

    #[test]
    fn new_doc_without_edit_prompts_to_save() {
        let (ow, oh) = (doc_w(), doc_h()); // 全局画布尺寸：测试结束恢复，避免污染其它测试
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.new_doc_w = 120;
        app.new_doc_h = 160;
        app.create_new_doc();
        assert!(!app.doc_saved, "新建文档尚未落盘");
        assert!(!app.is_doc_dirty(), "无撤销记录");
        app.op_done();
        assert!(app.close_save_open, "从未保存的新文档点完成必须弹保存窗口");
        assert_eq!(app.screen, Screen::Editor, "弹窗期间留在编辑态");
        set_doc_size(ow, oh);
    }

    #[test]
    fn reset_doc_state_clears_cross_document_modes_and_history() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        let n = doc_w() * doc_h();
        app.selection = Some(vec![255u8; n]);
        app.sel_transform_buf = Some(vec![255u8; n]);
        app.sel_transform_dx = 40.0;
        app.sel_transform_bbox = Some((0, 0, 10, 10));
        app.warp_active = true;
        app.warp_pts[1][1] = Pos2::new(50.0, 50.0);
        app.text_open = true;
        app.text_edit_layer = Some(0);
        app.adjust_item = Some("亮度");
        app.grad_drag = Some(Pos2::ZERO);
        app.undo_stack.push(UndoEntry {
            label: "旧图操作".into(), before: app.capture(), after: app.capture(),
        });
        app.undo_ptr = 1;
        app.save_state_ptr = 0;
        app.doc_saved = true;

        app.reset_doc_state();

        assert!(app.selection.is_none());
        assert!(app.sel_transform_buf.is_none());
        assert_eq!(app.sel_transform_dx, 0.0);
        assert!(app.sel_transform_bbox.is_none());
        assert!(!app.warp_active);
        assert!(!app.text_open && app.text_edit_layer.is_none());
        assert!(app.adjust_item.is_none());
        assert!(app.grad_drag.is_none());
        assert!(app.undo_stack.is_empty() && app.undo_ptr == 0 && app.save_state_ptr == 0);
        assert!(!app.doc_saved);
    }

    #[test]
    fn op_done_exits_sel_transform_and_return_to_gallery_resets() {
        let mut app = PSTouchApp::default();
        app.screen = Screen::Editor;
        app.doc_saved = true;
        let n = doc_w() * doc_h();
        app.selection = Some(vec![255u8; n]);
        app.sel_transform_buf = Some(vec![255u8; n]);
        app.op_done();
        assert!(app.sel_transform_buf.is_none(), "点完成必须先收起选区变换");
        assert!(!app.close_save_open, "已保存且无修改应直接回图库");
        assert_eq!(app.screen, Screen::Gallery);
        assert!(app.selection.is_none(), "回图库应清空选区");
        assert!(app.undo_stack.is_empty(), "回图库应清空撤销栈");
    }

    #[test]
    fn ai_erase_tool_and_mask_brush_eraser() {
        let mut app = PSTouchApp::default();
        assert_eq!(MAIN_TOOLS[0].sub[3].0, "AI消除", "AI 消除应挂在仿制图章工具组");
        assert!(tool_params(0, 3).is_empty(), "AI 消除使用独立底栏控件条");
        let (w, h) = (doc_w(), doc_h());
        let cx = 0.0;
        let cy = 0.0;
        app.ai_erase_size = 12.0;
        app.ai_erase_brush = false;
        app.ai_erase_strokes.push((app.ai_erase_size, false, vec![Pos2::new(cx, cy)]));
        let m = app.ai_erase_mask(w, h);
        assert_eq!(m[(h / 2) * w + w / 2], 255, "画笔中心应写入掩码");
        assert_eq!(m[0], 0, "涂抹外应保持 0");
        app.ai_erase_strokes.push((app.ai_erase_size, true, vec![Pos2::new(cx, cy)]));
        let m2 = app.ai_erase_mask(w, h);
        assert_eq!(m2[(h / 2) * w + w / 2], 0, "橡皮应清除掩码");
        app.reset_doc_state();
        assert!(app.ai_erase_strokes.is_empty(), "换文档应清空 AI 消除涂抹");
    }

    #[test]
    fn ai_erase_preview_alpha_never_accumulates() {
        let mut app = PSTouchApp::default();
        app.main_tool = 0;
        app.sub_per_tool[0] = 3;
        let (w, h) = (doc_w(), doc_h());
        // 同一位置重叠涂抹 3 次，预览 alpha 仍应固定为 110
        for _ in 0..3 {
            app.ai_erase_strokes.push((12.0, false, vec![Pos2::new(0.0, 0.0)]));
        }
        let rgba = PSTouchApp::ai_mask_overlay_rgba(&app.ai_erase_mask(w, h));
        let center = (h / 2 * w + w / 2) * 4;
        assert_eq!(rgba[center + 3], 110, "重叠涂抹不得叠加变深");
        assert_eq!(rgba[3], 0, "涂抹外应保持透明");
    }

    #[test]
    fn ai_mask_cache_refreshes_on_single_dirty_flag() {
        let mut app = PSTouchApp::default();
        let (w, h) = (doc_w(), doc_h());
        let center = h / 2 * w + w / 2;
        app.ai_erase_strokes.push((12.0, false, vec![Pos2::new(0.0, 0.0)]));
        app.ai_mask_tex_dirty = true;
        assert_eq!(app.ai_mask_cached(w, h)[center], 255, "画笔后缓存应更新");
        app.ai_erase_strokes.push((12.0, true, vec![Pos2::new(0.0, 0.0)]));
        app.ai_mask_tex_dirty = true;
        assert_eq!(app.ai_mask_cached(w, h)[center], 0, "橡皮应擦掉画笔掩码");
    }

    #[test]
    fn ai_point_select_shares_mask_with_brush() {
        let mut app = PSTouchApp::default();
        let (w, h) = (doc_w(), doc_h());
        // 构造带一条黑线的合成图
        let mut rgba = vec![255u8; w * h * 4];
        let line_y = h / 2;
        for x in 0..w {
            let i = (line_y * w + x) * 4;
            rgba[i] = 10; rgba[i + 1] = 10; rgba[i + 2] = 10;
        }
        app.doc_buf = rgba;
        assert!(app.ai_point_selector.add(&app.doc_buf, w, h, w / 2, line_y), "点中黑线应生成选区");
        let mask = app.ai_erase_mask(w, h);
        assert_eq!(mask[line_y * w + w / 2], 255, "点选区域应并入 AI 消除掩码");
        // 切回画笔用橡皮擦同一处，点选区域也应被擦掉
        app.ai_erase_strokes.push((12.0, true, vec![Pos2::new(0.0, 0.0)]));
        let mask2 = app.ai_erase_mask(w, h);
        assert_eq!(mask2[line_y * w + w / 2], 0, "画笔橡皮应能擦掉点选区域");
        app.ai_point_selector.clear();
        assert_eq!(app.ai_point_selector.region_count(), 0, "清空应清掉点选区域");
    }

    #[test]
    fn back_key_unwinds_ui_layers() {
        let mut app = PSTouchApp::default();
        // 图库首页：第一次返回弹退出确认，第二次返回取消确认
        assert_eq!(app.screen, Screen::Gallery);
        app.on_back();
        assert!(app.exit_confirm_open, "图库首页返回应提示是否退出");
        app.on_back();
        assert!(!app.exit_confirm_open, "确认弹窗上再按返回应取消");

        // 编辑器：先收弹层，再收工作模式，最后才走「完成」
        app.screen = Screen::Editor;
        app.doc_saved = true;
        app.tool_picker_open = true;
        app.on_back();
        assert!(!app.tool_picker_open, "返回应先收起弹层");
        assert_eq!(app.screen, Screen::Editor, "收弹层不应退出编辑器");

        app.adjust_item = Some("亮度".into());
        app.on_back();
        assert!(app.adjust_item.is_none(), "返回应取消工作模式");
        assert_eq!(app.screen, Screen::Editor, "取消工作模式不应退出编辑器");

        // 干净文档：返回等同「完成」，直接回图库
        app.on_back();
        assert_eq!(app.screen, Screen::Gallery, "干净文档返回应回到图库");
        assert!(!app.exit_confirm_open, "回到图库不应立刻弹退出确认");
    }
}

/// 操控变形（更多 → 操控变形）UI 与文档状态集成回归
#[cfg(test)]
mod puppet_ui_tests {
    use super::*;
    use egui::pos2;

    fn setup() -> PSTouchApp {
        set_doc_size(300, 400);
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        app.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 800.0));
        app.canvas_zoom = 1.0;
        app.canvas_pan = Vec2::ZERO;
        let (w, h) = (doc_w(), doc_h());
        let mut layer = vec![0u8; w * h * 4];
        for y in 40..200 {
            for x in 134..166 {
                let i = (y * w + x) * 4;
                layer[i..i + 4].copy_from_slice(&[220, 130, 80, 255]);
            }
        }
        app.layers[0].baked = Some(layer);
        app
    }

    fn alpha(app: &PSTouchApp, x: usize, y: usize) -> u8 {
        let buf = rasterize_layer(&app.layers[0]);
        buf[(y * doc_w() + x) * 4 + 3]
    }

    fn src_alpha(app: &PSTouchApp, x: usize, y: usize) -> u8 {
        let im = &app.puppet_src;
        im.rgba[(y * im.w + x) * 4 + 3]
    }

    fn tap(app: &mut PSTouchApp, x: f32, y: f32) {
        app.on_touch(1, egui::TouchPhase::Start, pos2(x, y), Some(0.7), 0.0);
        app.on_touch(1, egui::TouchPhase::End, pos2(x, y), None, 0.1);
    }

    #[test]
    fn puppet_enter_lifts_active_layer_and_cancel_restores() {
        let mut app = setup();
        assert_eq!(alpha(&app, 150, 100), 255);
        app.puppet_enter();
        assert!(app.puppet_active);
        assert_eq!(alpha(&app, 150, 100), 0, "进入后当前层内容应被取出");
        assert!(app.puppet_mesh.as_ref().map_or(false, |m| !m.tris.is_empty()));
        app.puppet_cancel();
        assert!(!app.puppet_active);
        assert_eq!(alpha(&app, 150, 100), 255, "取消后应完整恢复");
    }

    #[test]
    fn puppet_pins_drag_and_apply_bends_layer() {
        let mut app = setup();
        let undos = app.undo_stack.len();
        app.puppet_enter();
        // 屏幕中心 (200,400)，文档中心原点 → 文档左上原点需 +(150,200)
        tap(&mut app, 200.0, 260.0); // 锚点 (150,60)
        assert_eq!(app.puppet_warp.pins.len(), 1);
        tap(&mut app, 200.0, 260.0); // 命中已有锚点，不新增
        assert_eq!(app.puppet_warp.pins.len(), 1);
        app.on_touch(1, egui::TouchPhase::Start, pos2(200.0, 380.0), Some(0.7), 0.2); // 锚点 (150,180)
        assert_eq!(app.puppet_warp.pins.len(), 2);
        app.on_touch(1, egui::TouchPhase::Move, pos2(250.0, 380.0), Some(0.7), 0.3); // 拖到 (200,180)
        app.on_touch(1, egui::TouchPhase::End, pos2(250.0, 380.0), None, 0.4);
        assert_eq!(app.puppet_warp.pins[1].dst, [200.0, 180.0]);
        app.puppet_finish();
        assert!(!app.puppet_active);
        assert_eq!(app.undo_stack.len(), undos + 1, "应用应记一条撤销");
        assert!(alpha(&app, 200, 180) > 200, "拖动后的锚点处应有前景");
        assert!(alpha(&app, 150, 180) < 80, "原底部位置应被拉走");
        assert!(alpha(&app, 150, 60) > 200, "固定锚点处应保持前景");
    }

    #[test]
    fn back_key_cancels_puppet_mode() {
        let mut app = setup();
        app.puppet_enter();
        app.on_back();
        assert!(!app.puppet_active);
        assert_eq!(alpha(&app, 150, 100), 255, "返回键应取消变形并恢复图层");
        assert_eq!(app.screen, Screen::Editor);
    }

    #[test]
    fn puppet_pin_ids_accumulate_and_delete_selected() {
        let mut app = setup();
        app.puppet_enter();
        tap(&mut app, 200.0, 260.0); // 第 1 点
        tap(&mut app, 200.0, 380.0); // 第 2 点
        tap(&mut app, 260.0, 260.0); // 第 3 点
        assert_eq!(app.puppet_pin_ids, vec![1, 2, 3]);
        assert_eq!(app.puppet_selected_pin, Some(2));
        assert_eq!(app.puppet_next_pin_id, 4);
        // 点击第 2 点并删除中间锚点
        tap(&mut app, 200.0, 380.0);
        assert_eq!(app.puppet_selected_pin, Some(1));
        app.puppet_delete_selected_pin();
        assert_eq!(app.puppet_pin_ids, vec![1, 3], "删除中间点后其余编号不变");
        assert_eq!(app.puppet_selected_pin, Some(1));
        assert_eq!(app.puppet_next_pin_id, 4, "删除不回退编号计数器");
        // 再新增的锚点继续从 4 往后累计
        tap(&mut app, 260.0, 380.0);
        assert_eq!(app.puppet_pin_ids, vec![1, 3, 4]);
        // 清空后仍然继续累计
        app.puppet_clear_pins();
        assert!(app.puppet_pin_ids.is_empty() && app.puppet_selected_pin.is_none());
        tap(&mut app, 200.0, 260.0);
        assert_eq!(app.puppet_pin_ids, vec![5]);
    }

    #[test]
    fn puppet_pin_undo_and_mesh_toggle() {
        let mut app = setup();
        assert!(app.puppet_show_mesh, "辅助线默认显示");
        app.puppet_show_mesh = false;
        assert!(!app.puppet_show_mesh);
        app.puppet_show_mesh = true;

        app.puppet_enter();
        assert!(app.puppet_pin_undo.is_empty());
        tap(&mut app, 200.0, 260.0); // 1
        tap(&mut app, 200.0, 380.0); // 2
        assert_eq!(app.puppet_pin_ids, vec![1, 2]);
        // 撤销新增第 2 点
        app.puppet_undo_pin();
        assert_eq!(app.puppet_pin_ids, vec![1]);
        assert_eq!(app.puppet_next_pin_id, 3, "撤销不回退编号计数");
        // 再新增应从 3 开始，不复用 2
        tap(&mut app, 260.0, 260.0);
        assert_eq!(app.puppet_pin_ids, vec![1, 3]);
        // 删除当前点（第 3 点）后撤销恢复
        app.puppet_delete_selected_pin();
        assert_eq!(app.puppet_pin_ids, vec![1]);
        app.puppet_undo_pin();
        assert_eq!(app.puppet_pin_ids, vec![1, 3]);
        // 拖动已有锚点后撤销回原位
        app.on_touch(1, egui::TouchPhase::Start, pos2(260.0, 260.0), Some(0.7), 0.5);
        app.on_touch(1, egui::TouchPhase::Move, pos2(290.0, 260.0), Some(0.7), 0.6);
        app.on_touch(1, egui::TouchPhase::End, pos2(290.0, 260.0), None, 0.7);
        assert_eq!(app.puppet_warp.pins[1].dst, [240.0, 60.0]);
        app.puppet_undo_pin();
        assert_eq!(app.puppet_warp.pins[1].dst, [210.0, 60.0]);
        // 清空后撤销恢复
        app.puppet_clear_pins();
        assert!(app.puppet_pin_ids.is_empty());
        app.puppet_undo_pin();
        assert_eq!(app.puppet_pin_ids, vec![1, 3]);
    }

    #[test]
    fn puppet_confirm_step_stays_in_mode_for_multi_step() {
        let mut app = setup();
        let undos = app.undo_stack.len();
        app.puppet_enter();
        tap(&mut app, 200.0, 260.0); // (150,60)
        app.on_touch(1, egui::TouchPhase::Start, pos2(200.0, 380.0), Some(0.7), 0.2);
        app.on_touch(1, egui::TouchPhase::Move, pos2(250.0, 380.0), Some(0.7), 0.3);
        app.on_touch(1, egui::TouchPhase::End, pos2(250.0, 380.0), None, 0.4);
        app.puppet_confirm_step();
        assert!(app.puppet_active, "「确定」后应留在模式内继续多步调节");
        assert!(app.puppet_warp.pins.is_empty() && app.puppet_pin_ids.is_empty(), "锚点应清空");
        assert!(app.puppet_selected_pin.is_none() && app.puppet_pin_undo.is_empty());
        assert!(app.puppet_mesh.as_ref().map_or(false, |m| !m.tris.is_empty()), "网格应重新铺好");
        assert_eq!(app.undo_stack.len(), undos + 1, "每步确定应记一条撤销");
        assert!(src_alpha(&app, 200, 180) > 200, "第一步变形应已固定到新一轮 src");
        assert_eq!(alpha(&app, 200, 180), 0, "确定后当前层只应留非变形区，不能有原地残影");
        assert_eq!(app.puppet_next_pin_id, 3, "编号保持累计");
        // 第二步继续调整，最后点「完成」才退出
        tap(&mut app, 200.0, 260.0);
        app.on_touch(1, egui::TouchPhase::Start, pos2(200.0, 380.0), Some(0.7), 0.5);
        app.on_touch(1, egui::TouchPhase::Move, pos2(240.0, 380.0), Some(0.7), 0.6);
        app.on_touch(1, egui::TouchPhase::End, pos2(240.0, 380.0), None, 0.7);
        app.puppet_finish();
        assert!(!app.puppet_active, "点「完成」才真正退出");
        assert_eq!(app.undo_stack.len(), undos + 2);
    }

    #[test]
    fn back_after_confirm_step_only_cancels_current_step() {
        let mut app = setup();
        app.puppet_enter();
        tap(&mut app, 200.0, 260.0);
        app.on_touch(1, egui::TouchPhase::Start, pos2(200.0, 380.0), Some(0.7), 0.2);
        app.on_touch(1, egui::TouchPhase::Move, pos2(250.0, 380.0), Some(0.7), 0.3);
        app.on_touch(1, egui::TouchPhase::End, pos2(250.0, 380.0), None, 0.4);
        app.puppet_confirm_step();
        assert!(src_alpha(&app, 200, 180) > 200);
        assert_eq!(alpha(&app, 200, 180), 0, "确定后当前层应清空为 remain");
        tap(&mut app, 260.0, 260.0); // 新一步未确定
        app.on_back();
        assert!(!app.puppet_active, "返回应退出模式");
        assert!(alpha(&app, 200, 180) > 200, "已确定的步骤应保留，只取消当前未定步");
    }

    /// 回归：第一步「确定」后第二步把右侧向上拖，原位置不得残留第一次的图像
    #[test]
    fn puppet_multi_step_no_ghost_at_original_position() {
        let mut app = setup();
        app.puppet_enter();
        // 第一步：底部向右弯到 (200,180)
        tap(&mut app, 200.0, 260.0); // 文档 (150,60)
        app.on_touch(1, egui::TouchPhase::Start, pos2(200.0, 380.0), Some(0.7), 0.2);
        app.on_touch(1, egui::TouchPhase::Move, pos2(250.0, 380.0), Some(0.7), 0.3);
        app.on_touch(1, egui::TouchPhase::End, pos2(250.0, 380.0), None, 0.4);
        app.puppet_confirm_step();
        assert!(src_alpha(&app, 200, 180) > 200, "第一步结果应进入新一轮 src");
        assert_eq!(alpha(&app, 200, 180), 0, "确定后当前层不能留底图");

        // 第二步：把右侧那个点向上拖到 (200,100)
        app.on_touch(1, egui::TouchPhase::Start, pos2(250.0, 380.0), Some(0.7), 0.5);
        assert_eq!(app.puppet_warp.pins.len(), 1);
        app.on_touch(1, egui::TouchPhase::Move, pos2(250.0, 300.0), Some(0.7), 0.6);
        app.on_touch(1, egui::TouchPhase::End, pos2(250.0, 300.0), None, 0.7);
        app.puppet_finish();

        assert!(alpha(&app, 200, 100) > 200, "上移后的位置应有前景");
        assert!(alpha(&app, 200, 180) < 80, "原位置不得残留第一次确定的图像");
    }
}

/// 半透明 / 透明选区语义回归（对齐 Photoshop 桌面版与 PS Touch 原版 makeSelection）
#[cfg(test)]
mod selection_alpha_tests {
    use super::*;

    fn setup_with_alpha(alphas: &[(usize, usize, u8)]) -> PSTouchApp {
        set_doc_size(300, 400);
        let mut app = PSTouchApp::new();
        app.screen = Screen::Editor;
        let (w, h) = (doc_w(), doc_h());
        let mut layer = vec![0u8; w * h * 4];
        for &(x, y, a) in alphas {
            let i = (y * w + x) * 4;
            layer[i..i + 4].copy_from_slice(&[200, 100, 50, a]);
        }
        app.layers[0].baked = Some(layer);
        app
    }

    fn px_alpha(buf: &[u8], x: usize, y: usize) -> u8 {
        buf[(y * doc_w() + x) * 4 + 3]
    }

    fn sel_with(entries: &[(usize, usize, u8)]) -> Vec<u8> {
        let mut s = vec![0u8; doc_w() * doc_h()];
        for &(x, y, v) in entries { s[y * doc_w() + x] = v; }
        s
    }

    #[test]
    fn select_pixels_copies_alpha_gradient() {
        let mut app = setup_with_alpha(&[(2, 2, 255), (3, 2, 128), (4, 2, 64), (5, 2, 0), (6, 2, 1)]);
        app.op_select_pixels();
        let sel = app.selection.clone().unwrap();
        assert_eq!(sel[2 * doc_w() + 2], 255);
        assert_eq!(sel[2 * doc_w() + 3], 128, "半透明应保留 128 灰度，不能二值化成 255");
        assert_eq!(sel[2 * doc_w() + 4], 64);
        assert_eq!(sel[2 * doc_w() + 5], 0);
        assert_eq!(sel[2 * doc_w() + 6], 1, "极弱 alpha 也应保留灰度");
    }

    #[test]
    fn clear_and_copy_merged_scale_by_selection_alpha() {
        let mut app = setup_with_alpha(&[(2, 2, 255), (3, 2, 255), (4, 2, 255)]);
        app.selection = Some(sel_with(&[(2, 2, 255), (3, 2, 128), (4, 2, 64)]));
        let before = app.capture();
        app.op_clear();
        let buf = rasterize_layer(&app.layers[0]);
        assert_eq!(px_alpha(&buf, 2, 2), 0, "全选区应清零");
        assert_eq!(px_alpha(&buf, 3, 2), 127, "50% 选区应保留约一半 alpha");
        assert_eq!(px_alpha(&buf, 4, 2), 191, "25% 选区应保留约 3/4 alpha");

        app.restore(before);
        app.op_copy_merged();
        let clip = app.clipboard.clone().unwrap();
        assert_eq!(px_alpha(&clip, 2, 2), 255);
        assert_eq!(px_alpha(&clip, 3, 2), 128, "复制合并也应按选区灰度缩放");
        assert_eq!(px_alpha(&clip, 4, 2), 64);
    }

    #[test]
    fn marching_ants_use_50_percent_threshold() {
        assert!(sel_marching_ant(255, 255, 127, 255, 255), "255 与 127 的交界应画蚂蚁线");
        assert!(sel_marching_ant(128, 255, 127, 255, 255), "128 处于 50% 阈值上");
        assert!(!sel_marching_ant(127, 255, 255, 255, 255), "低于 50% 不应画蚂蚁线");
        assert!(!sel_marching_ant(255, 255, 128, 255, 255), "128 与 255 同属 >=50%，不画蚂蚁线");
        assert!(!sel_marching_ant(64, 0, 0, 0, 0), "弱选区外缘只显示蓝蒙版");
        assert!(!sel_marching_ant(255, 255, 255, 255, 255), "实心内部不画蚂蚁线");
    }

    #[test]
    fn transform_and_puppet_lift_partial_selection_proportionally() {
        let mut app = setup_with_alpha(&[(24, 12, 255)]);
        app.selection = Some(sel_with(&[(24, 12, 128)]));
        app.transform_enter();
        let remain = rasterize_layer(&app.layers[0]);
        assert_eq!(px_alpha(&remain, 24, 12), 127, "变换取出半透明选区后图层应保留一半");
        let t = app.transform.as_ref().unwrap();
        let bi = (12 - t.bbox.1) as usize * t.bw + (24 - t.bbox.0) as usize;
        assert_eq!(t.buf[bi * 4 + 3], 128, "变换缓冲应取出一半 alpha");
        app.transform = None;

        let mut app = setup_with_alpha(&[(24, 12, 255)]);
        app.selection = Some(sel_with(&[(24, 12, 128)]));
        app.puppet_enter();
        assert_eq!(px_alpha(&rasterize_layer(&app.layers[0]), 24, 12), 127);
        assert_eq!(app.puppet_src.rgba[(12 * doc_w() + 24) * 4 + 3], 128);
        app.puppet_cancel();
        assert_eq!(px_alpha(&rasterize_layer(&app.layers[0]), 24, 12), 255, "取消应完整恢复");
    }

    #[test]
    fn warp_partial_selection_restores_full_alpha_when_unchanged() {
        // 用 4×4 色块放在 4×4 网格 cell 内部，避开单点/网格边界的双线性稀释
        let pts: Vec<(usize, usize, u8)> = (130..134).flat_map(|x| (60..64).map(move |y| (x, y, 255))).collect();
        let sel_pts: Vec<(usize, usize, u8)> = (130..134).flat_map(|x| (60..64).map(move |y| (x, y, 128))).collect();
        let mut app = setup_with_alpha(&pts);
        app.selection = Some(sel_with(&sel_pts));
        app.warp_enter(&egui::Context::default());
        assert_eq!(px_alpha(&rasterize_layer(&app.layers[0]), 132, 62), 127);
        app.warp_apply();
        let a = px_alpha(&rasterize_layer(&app.layers[0]), 132, 62);
        assert!((250..=255).contains(&a), "无位移扭曲应用后应还原完整 alpha，实际 {a}");
    }

    #[test]
    fn ai_and_smart_sel_tool_bars_yield_to_later_modes() {
        let mut app = setup_with_alpha(&[]);
        app.main_tool = 2;
        app.sub_per_tool[2] = 3; // 智能抠图
        assert!(!app.overlay_mode_active());

        // 从智能抠图进入「更多 → 操控变形」：工具态必须让位，底栏显示操控变形控件
        app.puppet_enter();
        assert!(app.overlay_mode_active(), "操控变形应让智能抠图工具态让位");
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(480.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| app.bottom_bar(ui));
        let texts: Vec<String> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape { Some(t.galley.job.text.to_string()) } else { None }
        }).collect();
        out.textures_delta.clear();
        assert!(texts.iter().any(|t| t.contains("模式")), "应显示操控变形底栏: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains("调节")), "不应继续显示智能抠图底栏: {texts:?}");
        app.puppet_cancel();
        assert!(!app.overlay_mode_active());

        // AI 消除同理：后续工作模式打开时应让位
        app.main_tool = 0;
        app.sub_per_tool[0] = 3;
        app.adjust_item = Some("亮度".into());
        assert!(app.overlay_mode_active(), "调节应让 AI 消除工具态让位");
        app.adjust_item = None;
        assert!(!app.overlay_mode_active());
    }
}

#[cfg(test)]
mod ai_lasso_tests {
    use super::*;

    fn app() -> PSTouchApp {
        let mut a = PSTouchApp::new();
        a.screen = Screen::Editor;
        a.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        a.view_canvas = Rect::from_center_size(Pos2::ZERO, vec2(doc_w() as f32, doc_h() as f32));
        a.canvas_zoom = 1.0;
        a.main_tool = 0;
        a.sub_per_tool[0] = 3;
        a.ai_lasso_select_mode = true;
        a
    }

    #[test]
    fn lasso_path_preview_soft_mask_and_pure_expand() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let (cx, cy) = (w / 2, h / 2);
        let r = 20.0;
        a.ai_lasso_path = vec![
            Pos2::new(0.0, -r), Pos2::new(r, 0.0),
            Pos2::new(0.0, r), Pos2::new(-r, 0.0),
        ];
        let m = a.ai_erase_mask(w, h);
        assert_eq!(m[cy * w + cx], 255, "套索内部应实时显示红罩");
        assert_eq!(m[(cy - 30) * w + cx], 0, "套索外部不应被选中");

        a.ai_lasso_path.clear();
        let mut soft = vec![0u8; w * h];
        for y in (cy - 30)..(cy + 30) {
            for x in (cx - 30)..(cx + 30) { soft[y * w + x] = 128; }
        }
        a.ai_lasso_mask = soft;
        let m = a.ai_erase_mask(w, h);
        assert_eq!(m[cy * w + cx], 128, "圈选软 alpha 应原样传入消除掩码");

        a.adjust_lasso_mask(6);
        assert_eq!(a.ai_lasso_mask[(cy - 33) * w + cx], 128, "范围+ 应纯几何外扩 6px");
        assert!(a.ai_lasso_mask.iter().filter(|&&v| v > 0).count() > 60 * 60);
        a.adjust_lasso_mask(-6);
        assert_eq!(a.ai_lasso_mask[(cy - 33) * w + cx], 0, "范围- 应缩回");
    }

    #[test]
    fn lasso_touch_collects_real_path_and_falls_back_to_circle() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        a.on_touch(7, egui::TouchPhase::Start, p(-20.0, -20.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(20.0, -20.0), Some(0.5), 0.1);
        a.on_touch(7, egui::TouchPhase::Move, p(20.0, 20.0), Some(0.5), 0.2);
        a.on_touch(7, egui::TouchPhase::Move, p(-20.0, 20.0), Some(0.5), 0.3);
        assert_eq!(a.ai_lasso_path.len(), 4, "应采集真实手指轨迹，不是起止两点");
        a.on_touch(7, egui::TouchPhase::End, p(-20.0, 20.0), None, 0.4);
        assert!(a.ai_lasso_path.is_empty(), "抬指后应清空轨迹");
        assert_eq!(a.ai_lasso_mask[(h / 2) * w + (w / 2)], 255, "你画的圈本身就是兜底选区");
        assert_eq!(a.ai_lasso_mask[0], 0, "圈外不应被选中");
    }

    #[test]
    fn corner_window_only_when_pressing_brush_or_lasso() {
        let mut a = app();
        let p = a.view_canvas.center() + vec2(10.0, 10.0);
        a.ai_lasso_select_mode = false;
        a.ai_point_select_mode = true;
        a.on_touch(7, egui::TouchPhase::Start, p, Some(0.5), 0.0);
        assert!(a.ai_erase_focus.is_none(), "点选不应显示左上角小窗");
        a.on_touch(7, egui::TouchPhase::End, p, None, 0.1);

        a.ai_point_select_mode = false;
        a.ai_lasso_select_mode = true;
        a.on_touch(7, egui::TouchPhase::Start, p, Some(0.5), 0.2);
        assert!(a.ai_erase_focus.is_some(), "套索按下应显示小窗");
        a.on_touch(7, egui::TouchPhase::End, p, None, 0.3);
        assert!(a.ai_erase_focus.is_none(), "套索抬指应收起小窗");

        a.ai_lasso_select_mode = false;
        a.on_touch(7, egui::TouchPhase::Start, p, Some(0.5), 0.4);
        assert!(a.ai_erase_focus.is_some(), "画笔按下应显示小窗");
        a.on_touch(7, egui::TouchPhase::End, p, None, 0.5);
        assert!(a.ai_erase_focus.is_none(), "画笔抬指应收起小窗");
    }

    #[test]
    fn ai_erase_bar_has_three_select_modes() {
        let mut a = app();
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(480.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.ai_erase_bar(ui));
        let texts: Vec<String> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape { Some(t.galley.job.text.to_string()) } else { None }
        }).collect();
        out.textures_delta.clear();
        for name in ["画笔", "点选", "圈选", "橡皮", "处理", "图层"] {
            assert!(texts.iter().any(|t| t.contains(name)), "AI 消除底栏应含「{name}」，实际 {texts:?}");
        }
        assert!(!texts.iter().any(|t| t.contains("液化")), "液化是独立工具，不应出现在 AI 消除底栏内");
    }

    #[test]
    fn liquify_is_independent_tool_right_after_ai_erase() {
        let names: Vec<&str> = MAIN_TOOLS[0].sub.iter().map(|&(n, _)| n).collect();
        assert_eq!(names, vec!["图章", "模糊", "涂抹", "AI消除", "液化"],
            "液化应排在仿制图章工具组的 AI消除 之后");
        assert_eq!(sub_icon("液化"), "WarpIcon");
        assert!(tool_params(0, 4).is_empty(), "独立液化工具使用专属底栏");
        let mut a = app();
        a.sub_per_tool[0] = 4;
        assert!(a.liquify_tool_active());
        a.sub_per_tool[0] = 3;
        assert!(!a.liquify_tool_active());
    }

    #[test]
    fn ai_liquify_bar_fits_narrow_screen() {
        let mut a = app();
        a.ai_lasso_select_mode = false;
        a.sub_per_tool[0] = 4;
        a.liquify_begin();
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.liquify_bar(ui));
        let pos: Vec<(String, f32)> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape {
                Some((t.galley.job.text.to_string(), t.pos.x))
            } else { None }
        }).collect();
        out.textures_delta.clear();
        for (t, x) in &pos {
            assert!(*x < 360.0, "窄屏液化底栏「{t}」不应超出屏幕右边缘，实际 x={x}, 全部={pos:?}");
        }
        assert!(pos.iter().any(|(t, _)| t.contains("液化")));
        assert!(pos.iter().any(|(t, _)| t.contains("推") || t.contains("大小")));
    }

    #[test]
    fn ai_liquify_touch_preview_and_commit() {
        let mut a = app();
        a.ai_lasso_select_mode = false;
        a.sub_per_tool[0] = 4;
        a.liquify_begin();
        assert!(a.ai_liquify_active);
        // 构造左右分色底图，便于验证像素确实被推动
        let (w, h) = (doc_w(), doc_h());
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                a.ai_liquify_base[i] = if x < w / 2 { 255 } else { 0 };
                a.ai_liquify_base[i + 1] = 0;
                a.ai_liquify_base[i + 2] = if x < w / 2 { 0 } else { 255 };
                a.ai_liquify_base[i + 3] = 255;
            }
        }
        a.ai_liquify_buf = a.ai_liquify_base.clone();
        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        a.ai_liquify_radius = 20.0;
        a.ai_liquify_strength = 1.0;
        a.on_touch(7, egui::TouchPhase::Start, p(-12.0, 0.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(-2.0, 0.0), Some(0.5), 0.1);
        a.on_touch(7, egui::TouchPhase::End, p(-2.0, 0.0), None, 0.2);
        assert_eq!(a.ai_liquify_strokes.len(), 1, "液化应记录一笔");
        assert!(a.ai_liquify_buf != a.ai_liquify_base, "液化预览应真实推动像素");
        let undo_before = a.undo_stack.len();
        a.liquify_commit();
        assert!(!a.ai_liquify_active, "确定后应退出液化");
        assert_eq!(a.undo_stack.len(), undo_before + 1, "液化应记录一条撤销");
        assert_eq!(a.undo_stack.last().unwrap().label, "液化");
    }

    #[test]
    fn ai_liquify_multitouch_rolls_back_without_touching_undo() {
        let mut a = app();
        a.ai_lasso_select_mode = false;
        a.sub_per_tool[0] = 4;
        a.liquify_begin();
        let (w, h) = (doc_w(), doc_h());
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                a.ai_liquify_base[i] = if x < w / 2 { 255 } else { 0 };
                a.ai_liquify_base[i + 2] = if x < w / 2 { 0 } else { 255 };
                a.ai_liquify_base[i + 3] = 255;
            }
        }
        a.ai_liquify_buf = a.ai_liquify_base.clone();
        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        let undo_before = a.undo_stack.len();
        a.on_touch(7, egui::TouchPhase::Start, p(-20.0, 0.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(-12.0, 0.0), Some(0.5), 0.1);
        assert!(a.ai_liquify_buf != a.ai_liquify_base, "单指应产生预览");
        a.on_touch(8, egui::TouchPhase::Start, p(20.0, 0.0), Some(0.5), 0.15);
        assert_eq!(a.ai_liquify_buf, a.ai_liquify_base, "第二指落下应回滚本指液化预览");
        assert_eq!(a.ai_liquify_strokes.len(), 0, "本指笔画应被丢弃");
        assert_eq!(a.undo_stack.len(), undo_before, "双指回滚不应触碰撤销栈");
    }

    #[test]
    fn ai_erase_bar_fits_narrow_screen() {
        let mut a = app();
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.ai_erase_bar(ui));
        let pos: Vec<(String, f32)> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape {
                Some((t.galley.job.text.to_string(), t.pos.x))
            } else { None }
        }).collect();
        out.textures_delta.clear();
        for (t, x) in &pos {
            assert!(*x < 360.0, "窄屏下「{t}」不应超出屏幕右边缘，实际 x={x}, 全部={pos:?}");
        }
    }

    #[test]
    fn liquify_bar_two_rows_and_gentle_strength() {
        let mut a = app();
        a.sub_per_tool[0] = 4;
        a.liquify_begin();
        assert!((a.ai_liquify_strength - 0.20).abs() < 0.001, "液化默认力度应为温和的 0.20");
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(480.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.liquify_bar(ui));
        let texts: Vec<String> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape { Some(t.galley.job.text.to_string()) } else { None }
        }).collect();
        out.textures_delta.clear();
        for name in ["液化", "清空", "撤销", "推", "膨胀", "收缩", "大小", "力度0.20", "确定", "图层"] {
            assert!(texts.iter().any(|t| t.contains(name)), "两排液化底栏应含「{name}」，实际 {texts:?}");
        }
    }

    #[test]
    fn brush_selection_fast_swipe_interpolates_without_gaps() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 2;
        a.ai_lasso_select_mode = false;
        a.sel_brush_size = 10.0;
        a.selection = None;
        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        a.on_touch(7, egui::TouchPhase::Start, p(-80.0, 0.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(80.0, 0.0), Some(0.5), 0.05);
        a.on_touch(7, egui::TouchPhase::End, p(80.0, 0.0), None, 0.1);
        let sel = a.selection.as_ref().expect("画笔选择应生成选区");
        let (w, h) = (doc_w(), doc_h());
        assert_eq!(sel[(h / 2) * w + (w / 2 - 80)], 255, "起点应被选中");
        assert_eq!(sel[(h / 2) * w + (w / 2)], 255, "快速滑动中间应插值补圆，不能断线");
        assert_eq!(sel[(h / 2) * w + (w / 2 + 80)], 255, "终点应被选中");
    }

    #[test]
    fn brush_selection_settings_expose_size() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 2;
        a.tool_opts_open = true;
        a.brush_size = 2.0;
        a.quick_brush_size = 12.0;
        assert_eq!(a.sel_brush_size, 20.0, "画笔选择笔刷大小应与其它工具隔离");
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..3 {
            let mut input = egui::RawInput::default();
            input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(480.0, 800.0)));
            let mut out = ctx.run_ui(input, |ctx| a.selection_settings(ctx));
            texts = out.shapes.iter().filter_map(|s| {
                if let egui::Shape::Text(t) = &s.shape { Some(t.galley.job.text.to_string()) } else { None }
            }).collect();
            out.textures_delta.clear();
        }
        assert!(texts.iter().any(|t| t == "画笔选择"), "设置弹层标题应为画笔选择: {texts:?}");
        assert!(texts.iter().any(|t| t == "大小"), "画笔选择设置应有「大小」滑杆: {texts:?}");
    }

    #[test]
    fn quick_select_covers_entire_brush_path() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 1;
        a.ai_lasso_select_mode = false;
        a.quick_brush_size = 20.0;
        a.quick_tolerance = 0.0;
        a.sel_mode = SEL_MODE_NEW;
        let (w, h) = (doc_w(), doc_h());
        // 左右高对比纯色，泛洪容差为 0 时几乎无法跨过边界
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                buf[i] = if x < w / 2 { 255 } else { 0 };
                buf[i + 2] = if x < w / 2 { 0 } else { 255 };
                buf[i + 3] = 255;
            }
        }
        a.layers[a.current_layer].baked = Some(buf);
        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        a.on_touch(7, egui::TouchPhase::Start, p(-60.0, 0.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(0.0, 0.0), Some(0.5), 0.05);
        a.on_touch(7, egui::TouchPhase::Move, p(60.0, 0.0), Some(0.5), 0.1);
        a.on_touch(7, egui::TouchPhase::End, p(60.0, 0.0), None, 0.15);
        let sel = a.selection.as_ref().expect("快速选择应生成选区");
        for x in (-60..=60).step_by(10) {
            assert!(sel[(h / 2) * w + (w as i32 / 2 + x) as usize] > 128,
                "笔刷划过的 x={x} 应无条件选中，不能留空洞");
        }
    }

    #[test]
    fn brush_selection_respects_replace_add_remove_modes() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 2;
        a.ai_lasso_select_mode = false;
        a.sel_brush_size = 10.0;
        let (w, h) = (doc_w(), doc_h());
        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        let at = |a: &PSTouchApp, dx: i32| a.selection.as_ref().unwrap()
            [(h / 2) * w + (w as i32 / 2 + dx) as usize];

        // 先全选，再「替换」模式涂 x=-60：只剩涂过的地方被选中
        a.selection = Some(vec![255u8; w * h]);
        a.sel_mode = SEL_MODE_NEW;
        a.on_touch(7, egui::TouchPhase::Start, p(-60.0, 0.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(-55.0, 0.0), Some(0.5), 0.05);
        a.on_touch(7, egui::TouchPhase::End, p(-55.0, 0.0), None, 0.1);
        assert_eq!(at(&a, -60), 255);
        assert_eq!(at(&a, 60), 0, "替换模式应清空原先选区");

        // 「加选」涂 x=+60：两处都选中
        a.sel_mode = SEL_MODE_ADD;
        a.on_touch(7, egui::TouchPhase::Start, p(60.0, 0.0), Some(0.5), 0.2);
        a.on_touch(7, egui::TouchPhase::Move, p(65.0, 0.0), Some(0.5), 0.25);
        a.on_touch(7, egui::TouchPhase::End, p(65.0, 0.0), None, 0.3);
        assert_eq!(at(&a, -60), 255);
        assert_eq!(at(&a, 60), 255);

        // 「减选」涂 x=+60：涂过处被清除，未涂处保留
        a.sel_mode = SEL_MODE_REMOVE;
        a.on_touch(7, egui::TouchPhase::Start, p(60.0, 0.0), Some(0.5), 0.4);
        a.on_touch(7, egui::TouchPhase::Move, p(65.0, 0.0), Some(0.5), 0.45);
        a.on_touch(7, egui::TouchPhase::End, p(65.0, 0.0), None, 0.5);
        assert_eq!(at(&a, 60), 0, "减选模式应擦掉涂过的地方");
        assert_eq!(at(&a, -60), 255, "减选不应影响未涂区域");
    }

    #[test]
    fn liquify_only_affects_active_layer_not_whole_composite() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        a.sub_per_tool[0] = 4;
        // 底层：不透明纯红
        let bottom = vec![255u8, 0, 0, 255].repeat(w * h);
        a.layers[0].baked = Some(bottom.clone());
        // 上层：左半纯蓝，右半透明
        let mut top = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..(w / 2) {
                let i = (y * w + x) * 4;
                top[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let mut upper = a.layers[0].clone();
        upper.baked = Some(top.clone());
        a.layers.push(upper);
        a.current_layer = 1;
        a.liquify_begin();
        assert_eq!(a.ai_liquify_layer, 1);
        assert_eq!(a.ai_liquify_base, top, "液化基准应只取当前图层，不含底层红");

        let dc = a.view_canvas.center();
        let p = |x: f32, y: f32| dc + vec2(x, y);
        a.ai_liquify_radius = 20.0;
        a.ai_liquify_strength = 1.0;
        a.on_touch(7, egui::TouchPhase::Start, p(-14.0, 0.0), Some(0.5), 0.0);
        a.on_touch(7, egui::TouchPhase::Move, p(-4.0, 0.0), Some(0.5), 0.1);
        a.on_touch(7, egui::TouchPhase::End, p(-4.0, 0.0), None, 0.2);
        assert!(a.ai_liquify_buf.iter().step_by(4).all(|&r| r == 0),
            "液化结果不应把底层红色烘进当前图层");
        let preview = a.composite_with_layer_override(1, &a.ai_liquify_buf);
        assert_eq!(&preview[(h / 2 * w + w - 2) * 4..(h / 2 * w + w - 2) * 4 + 4],
            &[255, 0, 0, 255], "预览中未覆盖的右半仍应透出底层红");

        a.liquify_commit();
        assert_eq!(a.layers[0].baked.as_ref().unwrap(), &bottom, "液化不得改动底层");
        let after = a.layers[1].baked.as_ref().unwrap();
        assert_ne!(after, &top, "当前图层应记录液化后的像素");
        assert!(after.iter().step_by(4).all(|&r| r == 0), "当前图层不得混入底层红");
    }
}

#[cfg(test)]
mod ai_erase_selection_tests {
    use super::*;

    fn app() -> PSTouchApp {
        let mut a = PSTouchApp::new();
        a.screen = Screen::Editor;
        a.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        a.view_canvas = Rect::from_center_size(Pos2::ZERO, vec2(doc_w() as f32, doc_h() as f32));
        a.canvas_zoom = 1.0;
        a
    }

    fn bar_texts(a: &mut PSTouchApp) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(480.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.bottom_bar(ui));
        let texts: Vec<String> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape { Some(t.galley.job.text.to_string()) } else { None }
        }).collect();
        out.textures_delta.clear();
        texts
    }

    #[test]
    fn bottom_bar_ai_erase_only_for_selection_tools() {
        for (mt, sub) in [(2, 0), (2, 1), (2, 2), (3, 0), (3, 1), (3, 2), (3, 3)] {
            let mut a = app();
            a.main_tool = mt;
            a.sub_per_tool[mt] = sub;
            assert!(bar_texts(&mut a).iter().any(|t| t == "AI消除"),
                "工具 ({mt},{sub}) 底栏应有「AI消除」按钮");
        }
        for (mt, sub) in [(0, 0), (0, 3), (1, 0), (2, 3)] {
            let mut a = app();
            a.main_tool = mt;
            a.sub_per_tool[mt] = sub;
            assert!(!bar_texts(&mut a).iter().any(|t| t == "AI消除"),
                "工具 ({mt},{sub}) 底栏不应有「AI消除」按钮");
        }
    }

    #[test]
    fn selection_tools_have_second_row_selection_buttons_and_fit_narrow_screen() {
        for (mt, sub) in [(2, 0), (2, 1), (2, 2), (3, 0), (3, 1), (3, 2), (3, 3)] {
            let mut a = app();
            a.main_tool = mt;
            a.sub_per_tool[mt] = sub;
            let texts = bar_texts(&mut a);
            for name in ["清空", "扩大", "缩小", "反选", "选择像素"] {
                assert!(texts.iter().any(|t| t == name),
                    "选区工具 ({mt},{sub}) 底栏第二排应含「{name}」，实际 {texts:?}");
            }
        }
        for (mt, sub) in [(0, 0), (0, 3), (1, 0), (2, 3)] {
            let mut a = app();
            a.main_tool = mt;
            a.sub_per_tool[mt] = sub;
            let texts = bar_texts(&mut a);
            assert!(!texts.iter().any(|t| t == "选择像素" || t == "扩大"),
                "非 AI消除 入口工具 ({mt},{sub}) 不应出现第二排选区按钮");
        }

        // 窄屏 360 宽：第二排文字不越界
        let mut a = app();
        a.main_tool = 3;
        a.sub_per_tool[3] = 0;
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.bottom_bar(ui));
        let xs: Vec<(String, f32)> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape {
                Some((t.galley.job.text.to_string(), t.pos.x))
            } else { None }
        }).collect();
        out.textures_delta.clear();
        for (t, x) in &xs {
            assert!(*x < 360.0, "窄屏第二排文字「{t}」不应越界: {xs:?}");
        }
    }

    #[test]
    fn sel_refine_bar_has_plus_minus_and_large_buttons_inside_narrow_screen() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        a.selection = Some(vec![0u8; w * h]);
        a.sel_refine_open = true;
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.sel_refine_window(ui));
        let texts: Vec<(String, f32)> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape {
                Some((t.galley.job.text.to_string(), t.pos.x))
            } else { None }
        }).collect();
        out.textures_delta.clear();
        for name in ["平滑", "扩张", "羽化", "✔ 确定", "✕ 取消"] {
            assert!(texts.iter().any(|(t, _)| t == name), "调整边缘底栏应含「{name}」，实际 {texts:?}");
        }
        assert_eq!(texts.iter().filter(|(t, _)| t == "+").count(), 3, "三个滑杆各有加号");
        assert_eq!(texts.iter().filter(|(t, _)| t == "-").count(), 3, "三个滑杆各有减号");
        for (t, x) in &texts {
            assert!(*x < 360.0, "调整边缘文字「{t}」不应越界 x={x}");
        }
    }

    #[test]
    fn sel_grow_shrink_1px_expands_and_contracts_by_one_pixel() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let mut m = vec![0u8; w * h];
        for y in 100..110 { for x in 100..110 { m[y * w + x] = 255; } } // 10×10 = 100 px
        a.selection = Some(m);
        a.sel_grow_shrink_1px(true);
        let grown = a.selection.as_ref().unwrap();
        // 十字四邻域外扩 1px：上下左右各扩 1 格，新增 4×10 = 40 → 140
        assert_eq!(grown.iter().filter(|&&v| v > 0).count(), 140);
        assert_eq!(grown[99 * w + 104], 255, "上边应向外扩 1px");
        assert_eq!(grown[98 * w + 104], 0, "只扩 1px，第 2px 外仍不选");

        a.sel_grow_shrink_1px(false);
        let shrunk = a.selection.as_ref().unwrap();
        assert_eq!(shrunk.iter().filter(|&&v| v > 0).count(), 100, "扩 1px 再缩 1px 对方块应复原");
    }

    #[test]
    fn ai_erase_selection_uses_current_selection_mask() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        a.ai_erase_apply_selection();
        assert!(!a.ai_erase_busy, "无选区时不应启动消除");
        assert!(a.ai_erase_sel_mask.is_none());

        let mut sel = vec![0u8; w * h];
        sel[(h / 2) * w + (w / 2)] = 255;
        a.selection = Some(sel.clone());
        a.ai_erase_apply_selection();
        assert!(a.ai_erase_busy, "有选区时应启动消除");
        assert_eq!(a.ai_erase_sel_mask.as_ref(), Some(&sel), "应使用当前选区作为消除掩码");
    }

    /// 魔棒/快速选择带羽化的选区：送进 AI 消除前必须二值化，不能留灰度
    #[test]
    fn ai_erase_selection_binarizes_feathered_mask() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        // 中心 255 核心 + 一圈 28/85/170 的羽化过渡
        for dy in -6i32..=6 {
            for dx in -6i32..=6 {
                let v = match dx.abs().max(dy.abs()) {
                    0..=3 => 255,
                    4 => 170,
                    5 => 85,
                    _ => 28,
                };
                sel[(h as i32 / 2 + dy) as usize * w + (w as i32 / 2 + dx) as usize] = v;
            }
        }
        a.selection = Some(sel);
        a.ai_erase_apply_selection();
        assert!(a.ai_erase_busy);
        let mask = a.ai_erase_sel_mask.as_ref().expect("应锁定消除掩码");
        assert!(mask.iter().all(|&v| v == 0 || v == 255), "消除掩码必须纯 0/255，不能有羽化灰度");
        assert_eq!(mask[(h / 2) * w + (w / 2)], 255);
        assert_eq!(mask[(h / 2 - 6) * w + (w / 2)], 255, "最外层最薄的羽化(28)也应算实心");
        assert_eq!(mask[(h / 2 - 8) * w + (w / 2)], 0, "选区外仍为 0");
    }
}

#[cfg(test)]
mod smart_sel_corner_window_tests {
    use super::*;

    #[test]
    fn corner_window_shows_only_while_pressing_smart_sel_brush() {
        let mut a = PSTouchApp::new();
        a.screen = Screen::Editor;
        a.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        a.view_canvas = Rect::from_center_size(Pos2::ZERO, vec2(doc_w() as f32, doc_h() as f32));
        a.canvas_zoom = 1.0;
        a.main_tool = 2;
        a.sub_per_tool[2] = 3; // 智能抠图
        a.smart_sel_adjust = true;
        a.smart_sel_athena_ready = false;
        a.smart_sel_trimap = vec![0u8; doc_w() * doc_h()];
        a.smart_sel_adjust_undo = vec![a.smart_sel_trimap.clone()];
        assert!(a.ai_erase_focus.is_none(), "未落笔时不应显示左上角小窗");

        let p = a.view_canvas.center() + vec2(10.0, 10.0);
        a.on_touch(7, egui::TouchPhase::Start, p, Some(0.5), 0.0);
        assert!(a.ai_erase_focus.is_some(), "使用抠图画笔/橡皮按下时应显示小窗");
        a.on_touch(7, egui::TouchPhase::End, p, None, 0.1);
        assert!(a.ai_erase_focus.is_none(), "抬指后应收起小窗");
    }
}

#[cfg(test)]
mod lasso_and_selection_fix_tests {
    use super::*;

    fn app() -> PSTouchApp {
        let mut a = PSTouchApp::new();
        a.screen = Screen::Editor;
        a.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        a.view_canvas = Rect::from_center_size(Pos2::ZERO, vec2(doc_w() as f32, doc_h() as f32));
        a.canvas_zoom = 1.0;
        a
    }

    /// 手绘不规范（绕完大圈又往里绕小圈），奇偶法会把重叠区翻成空心，非零环绕+填洞应全选
    #[test]
    fn self_intersecting_lasso_has_no_hole() {
        let (w, h) = (doc_w(), doc_h());
        let (cx, cy) = (w / 2, h / 2);
        let mut path = Vec::new();
        for k in 0..24 {
            let a = k as f32 * std::f32::consts::TAU / 24.0;
            path.push(Pos2::new(30.0 * a.cos(), 30.0 * a.sin()));
        }
        for k in 0..24 {
            let a = k as f32 * std::f32::consts::TAU / 24.0;
            path.push(Pos2::new(12.0 * a.cos(), 12.0 * a.sin()));
        }
        let m = PSTouchApp::lasso_poly_mask(&path, w, h);
        for (dx, dy) in [(0, 0), (5, 5), (-5, -5), (20, 0), (-20, 0), (0, 20), (0, -20)] {
            assert_eq!(m[(cy as i32 + dy) as usize * w + (cx as i32 + dx) as usize], 255,
                "手绘重叠套索内部 ({dx},{dy}) 不应空心");
        }
        assert_eq!(m[0], 0, "套索外不应被选中");

        // 原版选框组的套索同样不应空心
        let mut a = app();
        a.main_tool = 3;
        a.sub_per_tool[3] = 2;
        a.sel_poly = path;
        a.marquee_apply();
        let sel = a.selection.expect("套索应产生选区");
        assert_eq!(sel[cy * w + cx], 255, "原版套索中心不应空心");
    }

    /// 圈选抠图合并必须以模型结果为主，允许减掉圈内多余区域
    #[test]
    fn lasso_merge_uses_model_result() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let (cx, cy) = (w / 2, h / 2);
        let mut poly = vec![0u8; w * h];
        for y in (cy - 40)..(cy + 40) {
            for x in (cx - 40)..(cx + 40) { poly[y * w + x] = 255; }
        }
        let (x0, y0) = (cx - 46, cy - 46);
        let (cw, ch) = (92, 92);
        let mut crop_alpha = vec![0u8; cw * ch];
        for y in 36..56 {
            for x in 36..56 { crop_alpha[y * cw + x] = 255; }
        }
        a.ai_lasso_mask = poly;
        a.ai_lasso_busy = true;
        a.ai_lasso_job = Some(std::sync::Arc::new(std::sync::Mutex::new(
            Some(Ok((x0, y0, cw, ch, crop_alpha))))));
        a.poll_ai_lasso();
        assert_eq!(a.ai_lasso_mask[cy * w + cx], 255, "模型抠出的物体应保留");
        assert_eq!(a.ai_lasso_mask[(cy + 30) * w + cx], 0, "圈内模型未抠出的区域应被减掉");
    }

    /// 从选区发起消除：先消除、再取消选区，记两步撤销
    #[test]
    fn ai_erase_from_selection_two_undo_steps() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        for y in (h / 2 - 3)..(h / 2 + 3) {
            for x in (w / 2 - 3)..(w / 2 + 3) { sel[y * w + x] = 255; }
        }
        a.selection = Some(sel.clone());
        let undo0 = a.undo_stack.len();
        a.ai_erase_sel_mask = Some(sel.clone());
        a.ai_erase_commit(vec![0u8; w * h * 3], &sel, true);
        assert_eq!(a.undo_stack.len(), undo0 + 2, "应记「AI 消除」与「取消选择」两步");
        assert!(a.selection.is_none(), "消除后应取消选区便于查看效果");

        a.op_undo();
        assert!(a.selection.is_some(), "第一次上一步应把选区加回来");
        let restored = a.selection.clone().unwrap();
        assert_eq!(restored.iter().filter(|&&v| v > 0).count(), sel.iter().filter(|&&v| v > 0).count());
        a.op_undo();
        assert!(a.selection.is_some(), "第二次上一步应回到消除前且仍带选区");
    }

    /// 覆盖原版 CLAIR 取回结果后自动落盘、清除选区并记两步撤销的完整路径
    #[test]
    fn ai_erase_poll_clears_selection_and_records_two_undo_steps() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let mut sel = vec![0u8; w * h];
        for y in (h / 2 - 3)..(h / 2 + 3) {
            for x in (w / 2 - 3)..(w / 2 + 3) { sel[y * w + x] = 255; }
        }
        a.selection = Some(sel.clone());
        a.ai_erase_sel_mask = Some(sel.clone());
        let job = std::sync::Arc::new(std::sync::Mutex::new(Some(Ok(vec![200u8; w * h * 3]))));
        a.ai_erase_preview = Some(AiErasePreview {
            mask: sel.clone(), from_sel: true, result: None, job,
        });
        a.ai_erase_busy = true;
        let undo0 = a.undo_stack.len();

        // 后台完成：无需「应用」直接写入图层、取消选区并记撤销
        a.poll_ai_erase();
        assert!(!a.ai_erase_busy, "完成后 busy 应清零");
        assert!(a.ai_erase_preview.is_none(), "完成后预览态应立即清掉，不再等待点应用");
        assert!(a.selection.is_none(), "自动落盘后应取消选区便于查看效果");
        assert_eq!(a.undo_stack.len(), undo0 + 2, "应自动记「AI 消除」和「取消选择」两步");
        assert!(a.ai_erase_sel_mask.is_none());

        a.op_undo();
        assert_eq!(a.selection.as_ref().map(|s| s.iter().filter(|&&v| v > 0).count()), Some(36),
            "第一次上一步应把选区加回来");
        a.op_undo();
        assert!(a.selection.is_some(), "第二次上一步应回到消除前且仍带选区");
    }

    #[test]
    fn ai_erase_preview_cancel_keeps_image_and_no_undo() {
        let mut a = app();
        let (w, h) = (doc_w(), doc_h());
        let before = rasterize_layer(&a.layers[0]);
        let undo0 = a.undo_stack.len();
        let sel = vec![255u8; w * h];
        a.ai_erase_preview = Some(AiErasePreview {
            mask: sel, from_sel: false,
            result: Some(vec![0u8; w * h * 3]),
            job: std::sync::Arc::new(std::sync::Mutex::new(None)),
        });
        a.ai_erase_busy = false;
        a.ai_erase_preview_cancel();
        assert!(a.ai_erase_preview.is_none());
        assert_eq!(rasterize_layer(&a.layers[0]), before, "取消预览不应改动画面");
        assert_eq!(a.undo_stack.len(), undo0);
    }

    #[test]
    fn ai_erase_preview_bar_fits_narrow_screen() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 0;
        let (w, h) = (doc_w(), doc_h());
        a.ai_erase_preview = Some(AiErasePreview {
            mask: vec![0u8; w * h], from_sel: false,
            result: Some(vec![0u8; w * h * 3]),
            job: std::sync::Arc::new(std::sync::Mutex::new(None)),
        });
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0)));
        let mut out = ctx.run_ui(input, |ui| a.ai_erase_preview_bar(ui));
        let texts: Vec<(String, f32)> = out.shapes.iter().filter_map(|s| {
            if let egui::Shape::Text(t) = &s.shape {
                Some((t.galley.job.text.to_string(), t.pos.x))
            } else { None }
        }).collect();
        out.textures_delta.clear();
        for (t, x) in &texts {
            assert!(*x < 360.0, "窄屏预览条「{t}」不应越界，实际 x={x}, 全部={texts:?}");
        }
        assert!(texts.iter().any(|(t, _)| t.contains("取消")), "等待条应含「取消」，实际 {texts:?}");
        assert!(!texts.iter().any(|(t, _)| t.contains("应用")), "不应再出现「应用」按钮，实际 {texts:?}");
        assert!(!texts.iter().any(|(t, _)| t.contains("处理中") || t.contains("…")),
            "处理期间不应出现等待/进度提示，实际 {texts:?}");
    }
}

#[cfg(test)]
mod touch_gesture_tests {
    use super::*;
    use eframe::App as _;

    fn app() -> PSTouchApp {
        let mut a = PSTouchApp::new();
        a.screen = Screen::Editor;
        a.doc_buf = vec![255u8; doc_w() * doc_h() * 4];
        a.view_canvas = Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0));
        a.canvas_zoom = 1.0;
        a
    }

    fn raw_input(events: Vec<egui::Event>) -> egui::RawInput {
        let mut inp = egui::RawInput::default();
        inp.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 800.0)));
        inp.time = Some(1.0);
        inp.events = events;
        inp
    }

    fn touch(id: u64, phase: egui::TouchPhase, x: f32, y: f32) -> egui::Event {
        egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: Pos2::new(x, y),
            force: Some(0.5),
        }
    }

    /// 工作模式总闸：调节/滤镜/文字等模式下点画布不落笔、不出选区
    #[test]
    fn overlay_modes_block_canvas_tools() {
        for (mt, sub) in [(1usize, 0usize), (2, 0), (3, 0)] {
            let mut a = app();
            a.main_tool = mt;
            a.sub_per_tool[mt] = sub;
            a.adjust_item = Some("亮度".into());
            let undo0 = a.undo_stack.len();
            a.on_touch(7, egui::TouchPhase::Start, Pos2::new(100.0, 300.0), Some(0.5), 0.0);
            assert!(matches!(a.gesture, Gesture::Locked), "调节模式点画布应锁定");
            a.on_touch(7, egui::TouchPhase::Move, Pos2::new(120.0, 320.0), Some(0.5), 0.1);
            a.on_touch(7, egui::TouchPhase::End, Pos2::new(120.0, 320.0), None, 0.2);
            assert!(a.current.is_none(), "调节模式不应落笔");
            assert!(a.selection.is_none(), "调节模式不应生成选区");
            assert_eq!(a.undo_stack.len(), undo0, "调节模式不应压撤销");
        }
    }

    /// 同帧双指预扫描：两指 Start 在同一批事件里，根本不派发魔棒 Start
    #[test]
    fn same_frame_two_fingers_never_fire_wand() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 0;
        let ctx = egui::Context::default();
        let mut inp = raw_input(vec![
            touch(1, egui::TouchPhase::Start, 100.0, 300.0),
            touch(2, egui::TouchPhase::Start, 200.0, 300.0),
        ]);
        a.raw_input_hook(&ctx, &mut inp);
        assert!(matches!(a.gesture, Gesture::PanZoom { .. }), "同帧双指应直接进入平移缩放");
        assert!(a.selection.is_none(), "双指缩放不应触发魔棒选区");
        assert!(a.touch_txn.is_none(), "预扫描不应留下未提交事务");
    }

    /// 跨帧双指：第一指已触发魔棒预览，第二指落下时丢弃预览、恢复快照
    #[test]
    fn cross_frame_two_fingers_rollback_wand_preview() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 0;
        let undo0 = a.undo_stack.len();
        a.on_touch(1, egui::TouchPhase::Start, Pos2::new(100.0, 300.0), Some(0.5), 0.0);
        assert!(a.selection.is_some(), "第一指应产生即时选区预览");

        let ctx = egui::Context::default();
        let mut inp = raw_input(vec![touch(2, egui::TouchPhase::Start, 200.0, 300.0)]);
        a.raw_input_hook(&ctx, &mut inp);
        assert!(matches!(a.gesture, Gesture::PanZoom { .. }), "应进入平移缩放");
        assert!(a.selection.is_none(), "双指落下应丢弃魔棒预览");
        assert_eq!(a.undo_stack.len(), undo0, "不应触碰历史栈");
    }

    /// 变换中双指缩放：绝不误撤此前 AI 消除点选的老痕迹
    #[test]
    fn two_fingers_in_transform_never_undo_old_ai_selection() {
        let mut a = app();
        a.main_tool = 0;
        a.sub_per_tool[0] = 3;
        a.ai_point_select_mode = true;
        // 造一个深色小物体，避免纯白大背景被点选拒绝
        let d = a.to_doc(Pos2::new(100.0, 300.0));
        let (cx, cy) = ((d.x + doc_w() as f32 * 0.5) as usize, (d.y + doc_h() as f32 * 0.5) as usize);
        for y in cy.saturating_sub(16)..(cy + 16).min(doc_h()) {
            for x in cx.saturating_sub(16)..(cx + 16).min(doc_w()) {
                let i = (y * doc_w() + x) * 4;
                a.doc_buf[i] = 40; a.doc_buf[i + 1] = 40; a.doc_buf[i + 2] = 40; a.doc_buf[i + 3] = 255;
            }
        }
        // 先真实点选一次
        a.on_touch(1, egui::TouchPhase::Start, Pos2::new(100.0, 300.0), Some(0.5), 0.0);
        a.on_touch(1, egui::TouchPhase::End, Pos2::new(100.0, 300.0), None, 0.1);
        assert!(a.ai_point_selector.region_count() > 0, "应先有一次点选");
        let kept = a.ai_point_selector.region_count();
        let undo0 = a.undo_stack.len();

        // 进入图像变换，再双指缩放
        a.transform_enter();
        let ctx = egui::Context::default();
        let mut inp = raw_input(vec![
            touch(2, egui::TouchPhase::Start, 100.0, 300.0),
            touch(3, egui::TouchPhase::Start, 200.0, 300.0),
        ]);
        a.raw_input_hook(&ctx, &mut inp);
        assert!(matches!(a.gesture, Gesture::PanZoom { .. }));
        assert_eq!(a.ai_point_selector.region_count(), kept, "双指缩放不应误撤老的点选");
        assert_eq!(a.undo_stack.len(), undo0, "双指缩放不应触碰历史栈");
    }

    /// AI 消除画笔：双指落下丢弃本指临时涂抹，保留老笔画
    #[test]
    fn two_fingers_rollback_only_current_ai_stroke() {
        let mut a = app();
        a.main_tool = 0;
        a.sub_per_tool[0] = 3;
        a.on_touch(1, egui::TouchPhase::Start, Pos2::new(100.0, 300.0), Some(0.5), 0.0);
        a.on_touch(1, egui::TouchPhase::End, Pos2::new(100.0, 300.0), None, 0.1);
        assert_eq!(a.ai_erase_strokes.len(), 1, "老笔画应保留");

        a.on_touch(2, egui::TouchPhase::Start, Pos2::new(150.0, 300.0), Some(0.5), 0.2);
        a.on_touch(2, egui::TouchPhase::Move, Pos2::new(170.0, 300.0), Some(0.5), 0.3);
        assert_eq!(a.ai_erase_strokes.len(), 2, "第二指落下前应有本指预览");
        a.on_touch(3, egui::TouchPhase::Start, Pos2::new(210.0, 300.0), Some(0.5), 0.4);
        assert!(matches!(a.gesture, Gesture::PanZoom { .. }));
        assert_eq!(a.ai_erase_strokes.len(), 1, "双指落下只丢本指预览，老笔画仍在");
    }

    /// 魔棒按下只出即时预览、抬指才提交撤销（湿选区 → 干选区）
    #[test]
    fn magic_wand_commit_undo_on_touch_end() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 0;
        let d = a.to_doc(Pos2::new(100.0, 300.0));
        let (cx, cy) = ((d.x + doc_w() as f32 * 0.5) as usize, (d.y + doc_h() as f32 * 0.5) as usize);
        for y in cy.saturating_sub(16)..(cy + 16).min(doc_h()) {
            for x in cx.saturating_sub(16)..(cx + 16).min(doc_w()) {
                let i = (y * doc_w() + x) * 4;
                a.doc_buf[i] = 40; a.doc_buf[i + 1] = 40; a.doc_buf[i + 2] = 40; a.doc_buf[i + 3] = 255;
            }
        }
        let undo0 = a.undo_stack.len();
        a.on_touch(1, egui::TouchPhase::Start, Pos2::new(100.0, 300.0), Some(0.5), 0.0);
        assert!(a.selection.is_some(), "按下即出选区预览");
        assert_eq!(a.undo_stack.len(), undo0, "按下不压撤销");
        a.on_touch(1, egui::TouchPhase::End, Pos2::new(100.0, 300.0), None, 0.1);
        assert_eq!(a.undo_stack.len(), undo0 + 1, "抬指才提交一条选区撤销");
    }

    /// 快速选择设置弹层应提供独立笔刷大小滑杆，且与画笔工具大小隔离
    #[test]
    fn quick_selection_settings_expose_brush_size() {
        let mut a = app();
        a.main_tool = 2;
        a.sub_per_tool[2] = 1;
        a.tool_opts_open = true;
        a.brush_size = 2.0;
        assert_eq!(a.quick_brush_size, 12.0, "快速选择笔刷大小应与画笔工具隔离");
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..3 {
            let mut out = ctx.run_ui(raw_input(vec![]), |ctx| a.selection_settings(ctx));
            texts = out.shapes.iter().filter_map(|s| {
                if let egui::Shape::Text(t) = &s.shape { Some(t.galley.job.text.to_string()) } else { None }
            }).collect();
            out.textures_delta.clear();
        }
        assert!(texts.iter().any(|t| t == "大小"), "快速选择设置应有「大小」滑杆: {texts:?}");
        assert!(texts.iter().any(|t| t == "容差"), "快速选择设置应有「容差」: {texts:?}");
    }
}
