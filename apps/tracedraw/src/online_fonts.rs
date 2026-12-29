//! 在线开源字体库（对接 Google Fonts 国内节点与镜像，免 API Key）：
//! - 内置全量 Google Fonts 离线目录（`online_fonts_catalog.json`，含中文别名标签与可用字重），
//!   支持中英文模糊/多关键词搜索，离线即可搜到全部家族；
//! - 下载走 `fonts.googleapis.cn`（官方中国大陆节点）→ `fonts.loli.net`（公益镜像）→ 国际原站，
//!   用固定字重 `wght@<数字>` 拉取完整静态 TTF（非网页分片、非可变字体区间），二进制下载主机也按
//!   `fonts.gstatic.cn` / 原始 URL / `gstatic.loli.net` 顺序自动回退；
//! - 后台常驻单 worker 串行队列下载，不卡界面帧；字节通过 channel 交回主线程统一校验、落盘并注册。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

#[derive(Clone, Debug, serde::Deserialize)]
pub struct CatalogItem {
    pub id: String,
    pub family: String,
    pub cat: String,
    pub weights: Vec<u32>,
    pub zh: String,
    pub zh_font: bool,
}

static CATALOG: OnceLock<Vec<CatalogItem>> = OnceLock::new();

pub fn catalog() -> &'static [CatalogItem] {
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/online_fonts_catalog.json")).unwrap_or_default()
    })
}

/// 搜索在线目录：多关键词（空格分隔）需同时命中 family/id/zh/cat 之一；
/// 空查询返回目录前排精选（中文字体与热门西文已排在 JSON 前部）。
pub fn search_catalog(query: &str, zh_only: bool, limit: usize) -> Vec<&'static CatalogItem> {
    let q = query.trim().to_ascii_lowercase();
    let terms: Vec<&str> = q.split_whitespace().filter(|s| !s.is_empty()).collect();
    let mut out: Vec<&'static CatalogItem> = Vec::new();
    for it in catalog().iter() {
        if zh_only && !it.zh_font {
            continue;
        }
        if !terms.is_empty() {
            let hay = format!("{} {} {} {}", it.family, it.id, it.zh, it.cat).to_ascii_lowercase();
            if !terms.iter().all(|t| hay.contains(t)) {
                continue;
            }
        }
        out.push(it);
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// 字重中文/简短标签
pub fn weight_label(w: u32) -> String {
    let name = match w {
        100 => "Thin",
        200 => "ExtraLight",
        300 => "Light",
        400 => "Regular",
        500 => "Medium",
        600 => "SemiBold",
        700 => "Bold",
        800 => "ExtraBold",
        900 => "Black",
        _ => "",
    };
    if name.is_empty() { format!("{w}") } else { format!("{w} {name}") }
}

/// 中文字重短标签（用于字体下拉框中文展示）
pub fn weight_label_zh(w: u32) -> &'static str {
    match w {
        100 => "极细",
        200 => "特细",
        300 => "细体",
        400 => "常规",
        500 => "中等",
        600 => "半粗",
        700 => "粗体",
        800 => "超粗",
        900 => "特粗",
        _ => "常规",
    }
}

/// 按 family 规范化键查找目录项
pub fn catalog_item_for_family(family: &str) -> Option<&'static CatalogItem> {
    let key = normalize_font_key(family);
    if key.is_empty() { return None; }
    catalog().iter().find(|it| normalize_font_key(&it.family) == key)
}

/// 用户字体在字体下拉框中的中文友好显示名。
/// 中文开源字体显示「中文别名 · 中文字重」（如「思源黑体 · 粗体」）；
/// 无中文别名的西文字体显示「Family · 中文字重」（如「Inter · 粗体」）。
pub fn font_display_label_zh(family: &str, weight: u32, fallback: &str) -> String {
    let wzh = weight_label_zh(weight);
    if let Some(it) = catalog_item_for_family(family) {
        let first = it.zh.split_whitespace().next().unwrap_or("");
        // 排除目录生成时填入的通用分类词（无衬线/衬线/手写体/等宽代码），它们不是字体中文名
        let generic = matches!(first, "无衬线" | "衬线" | "手写体" | "等宽代码");
        if !first.is_empty() && !generic && !first.is_ascii() {
            return format!("{first} · {wzh}");
        }
        if !it.family.is_empty() {
            return format!("{} · {wzh}", it.family);
        }
    }
    let fam = family.trim();
    if !fam.is_empty() {
        format!("{fam} · {wzh}")
    } else {
        fallback.to_string()
    }
}

pub fn is_sfnt_bytes(bytes: &[u8]) -> bool {
    bytes.len() > 12
        && matches!(
            [bytes[0], bytes[1], bytes[2], bytes[3]],
            [0x00, 0x01, 0x00, 0x00] | [b'O', b'T', b'T', b'O'] | [b't', b'r', b'u', b'e'] | [b't', b't', b'c', b'f']
        )
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontFaceInfo {
    pub ps_name: String,
    pub family: String,
    pub weight: u16,
}

fn face_name_by_id(face: &ttf_parser::Face, id: u16) -> Option<String> {
    let mut best: Option<(bool, String)> = None;
    for n in face.names() {
        if n.name_id != id {
            continue;
        }
        let Some(text) = n.to_string() else { continue };
        let text = text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        let english = n.language_id == 0x409 || n.platform_id == ttf_parser::PlatformId::Macintosh;
        if best.as_ref().map_or(true, |(e, _)| english && !e) {
            best = Some((english, text));
        }
    }
    best.map(|(_, t)| t)
}

/// 从字体二进制读取真实 PostScript 名（name id=6）、Family 名（优先 16 其次 1）与 OS/2 字重。
pub fn font_face_info(bytes: &[u8]) -> Option<FontFaceInfo> {
    let face = ttf_parser::Face::parse(bytes, 0).ok()?;
    let ps_name = face_name_by_id(&face, 6).unwrap_or_default();
    let family = face_name_by_id(&face, 16)
        .or_else(|| face_name_by_id(&face, 1))
        .unwrap_or_else(|| ps_name.clone());
    let weight = face.weight().to_number();
    if ps_name.is_empty() && family.is_empty() {
        return None;
    }
    Some(FontFaceInfo { ps_name, family, weight })
}

/// 字体名归一化键：小写并只保留字母数字（去掉空格、`-`、`_`、`.` 等分隔符）。
pub fn normalize_font_key(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// 从 PostScript 名（如 NotoSansSC-Bold、PingFangSC-Semibold）解析字重数值。
pub fn weight_from_font_name(name: &str) -> Option<u32> {
    let n = normalize_font_key(name);
    // 先长后短，避免 ExtraBold 命中 Bold、SemiBold 命中 Bold
    for (pat, w) in [
        ("extrablack", 900), ("ultrablack", 900),
        ("semilight", 350), ("demilight", 350),
        ("semibold", 600), ("demibold", 600),
        ("extrabold", 800), ("ultrabold", 800),
        ("medium", 500), ("regular", 400), ("normal", 400), ("book", 400),
        ("extralight", 200), ("ultralight", 200), ("thin", 100), ("light", 300),
        ("black", 900), ("heavy", 800), ("bold", 700),
    ] {
        if n.ends_with(pat) || n.contains(pat) {
            // 对 "black" / "bold" 等避免把 MediumItalic 错配，长词优先顺序已覆盖组合词
            return Some(w);
        }
    }
    None
}

/// 去掉字重/斜体/样式后缀后的族名规范化键（用于同族不同字重文件互配）。
pub fn family_base_key(name: &str) -> String {
    let mut s = name.trim().to_string();
    if let Some(pos) = s.rfind('-') {
        let tail = s[pos + 1..].to_ascii_lowercase();
        let is_style_tail = [
            "regular", "normal", "book", "bold", "italic", "oblique", "light", "thin",
            "medium", "black", "heavy", "semibold", "demibold", "semibolditalic", "bolditalic",
            "mediumitalic", "lightitalic", "italicsemibold", "roman", "regularitalic",
        ].iter().any(|k| tail.replace('_', "") == *k)
            || weight_from_font_name(&tail).is_some()
            || tail.contains("italic") || tail.contains("oblique");
        if is_style_tail {
            s.truncate(pos);
        }
    }
    // 去掉尾部连写的 Italic/Regular/Bold 等（无连字符的 PostScript 名）
    let mut n = normalize_font_key(&s);
    for suf in ["italic", "oblique", "regular"] {
        if let Some(base) = n.strip_suffix(suf) {
            if !base.is_empty() {
                n = base.to_string();
            }
        }
    }
    n
}

/// PSD / PSDX 中的字体名（通常是 PostScript 名）与本地某字体是否匹配得分（越大越准，0=不匹配）。
pub fn match_font_score(target_font_name: &str, target_family: &str, info_ps: &str, info_family: &str) -> u32 {
    let want = normalize_font_key(target_font_name);
    let want_base = family_base_key(target_font_name);
    let have_ps = normalize_font_key(info_ps);
    let have_fam = normalize_font_key(if info_family.is_empty() { target_family } else { info_family });
    let have_base = family_base_key(info_ps);
    let mut score = 0u32;
    if !want.is_empty() && (want == have_ps || (!have_fam.is_empty() && want == have_fam)) {
        score = 100;
    } else if !want_base.is_empty() && !have_base.is_empty() && want_base == have_base {
        score = 70; // 同族，字重可再比对
    } else if !want.is_empty() && !have_ps.is_empty() && (have_ps.contains(&want) || want.contains(&have_ps)) {
        score = 40;
    }
    if score > 0 {
        if let Some(w) = weight_from_font_name(target_font_name) {
            let ps_w = weight_from_font_name(info_ps).unwrap_or(400);
            if w == ps_w {
                score += 15; // 字重一致优先
            }
        }
    }
    score
}

/// 解析 Google Fonts CSS2 返回文本中的 `(weight, ttf_url)` 列表（仅收 TTF，防拿到 woff2 分片）。
pub fn parse_css2_ttf_urls(css: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for block in css.split("@font-face").skip(1) {
        let block = block.split('}').next().unwrap_or(block);
        let weight = block.split("font-weight").nth(1)
            .and_then(|s| s.split_once(':'))
            .map(|(_, v)| v.trim().chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(400);
        let mut rest = block;
        while let Some(u0) = rest.find("url(") {
            let after = &rest[u0 + 4..];
            let Some(u1) = after.find(')') else { break };
            let raw = after[..u1].trim().trim_matches('\'').trim_matches('"');
            if raw.starts_with("https://") && raw.contains(".ttf") {
                out.push((weight, raw.to_string()));
            }
            rest = &after[u1 + 1..];
        }
    }
    out
}

fn url_plus(s: &str) -> String {
    s.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else if c.is_whitespace() { '+' } else { '+' }).collect()
}

fn gstatic_path(ttf_url: &str) -> Option<&str> {
    let after_scheme = ttf_url.strip_prefix("https://").or_else(|| ttf_url.strip_prefix("http://"))?;
    let slash = after_scheme.find('/')?;
    Some(&after_scheme[slash..])
}

#[cfg(not(target_arch = "wasm32"))]
fn download_ttf_from_urls(agent: &ureq::Agent, urls: &[String]) -> Result<Vec<u8>, String> {
    let mut last_err = String::from("没有可用的字体文件地址");
    for u in urls {
        let resp = agent.get(u).call();
        match resp {
            Ok(mut r) => {
                if r.status().as_u16() != 200 {
                    last_err = format!("字体下载 HTTP {}", r.status().as_u16());
                    continue;
                }
                match r.body_mut().with_config().limit(120_000_000).read_to_vec() {
                    Ok(bytes) if is_sfnt_bytes(&bytes) => return Ok(bytes),
                    Ok(_) => { last_err = "下载内容不是有效字体文件".to_string(); }
                    Err(e) => { last_err = format!("读取字体数据失败：{e}"); }
                }
            }
            Err(e) => { last_err = format!("连接字体服务器失败：{e}"); }
        }
    }
    Err(last_err)
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_font_ttf(family: &str, weight: u32) -> Result<Vec<u8>, String> {
    use std::time::Duration;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .tls_config(crate::net::tls_config())
        .build()
        .into();
    let fam = url_plus(family);
    let css_bases = [
        "https://fonts.googleapis.cn/css2",
        "https://fonts.loli.net/css2",
        "https://fonts.googleapis.com/css2",
    ];
    let mut ttf_urls: Vec<String> = Vec::new();
    let mut last_css_err = String::new();
    for base in css_bases {
        let url = format!("{base}?family={fam}:wght@{weight}");
        let mut req = agent.get(&url);
        req = req.header("User-Agent", "TraceDraw-Android/0.53").header("Accept", "text/css,*/*;q=0.1");
        match req.call() {
            Ok(mut r) => {
                if r.status().as_u16() == 200 {
                    if let Ok(css) = r.body_mut().with_config().limit(4_000_000).read_to_string() {
                        let parsed = parse_css2_ttf_urls(&css);
                        if let Some((_, u)) = parsed.iter().find(|(w, _)| *w == weight).or_else(|| parsed.first()) {
                            ttf_urls.push(u.clone());
                            break;
                        }
                        last_css_err = "样式表内未找到 TTF 字体地址".to_string();
                    }
                } else {
                    last_css_err = format!("字体源返回 HTTP {}（字体名可能不存在或该字重不提供）", r.status().as_u16());
                }
            }
            Err(e) => { last_css_err = format!("连接字体目录源失败：{e}"); }
        }
    }
    if ttf_urls.is_empty() {
        return Err(if last_css_err.is_empty() { "未找到该字体的在线下载地址".into() } else { last_css_err });
    }
    // 二进制下载同样按国内官方 CDN 优先构造镜像候选列表
    let mut dl_urls: Vec<String> = Vec::new();
    if let Some(path) = gstatic_path(&ttf_urls[0]) {
        dl_urls.push(format!("https://fonts.gstatic.cn{path}"));
        dl_urls.push(ttf_urls[0].clone());
        dl_urls.push(format!("https://gstatic.loli.net{path}"));
    } else {
        dl_urls.push(ttf_urls[0].clone());
    }
    let mut uniq: Vec<String> = Vec::new();
    for u in dl_urls {
        if !uniq.contains(&u) { uniq.push(u); }
    }
    download_ttf_from_urls(&agent, &uniq)
}

// ───────────────────────── 后台任务队列与状态 ─────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum AfterDownload {
    /// 下载入库后仅设为当前编辑器字体（不自动重排已有像素层，等用户在文字界面确认）
    SelectInEditor,
    /// 下载入库后把指定文字图层列表全部重排为该字体（一键补齐 PSD 缺失字体）
    ApplyToLayers(Vec<usize>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobState {
    Queued,
    Downloading,
    Done,
    Failed(String),
}

struct JobRecord {
    family: String,
    weight: u32,
    after: AfterDownload,
    state: JobState,
    seq: u64,
}

struct JobSpec {
    job_id: u64,
    family: String,
    weight: u32,
}

pub struct FinishedJob {
    pub job_id: u64,
    pub label: String,
    pub bytes: Result<Vec<u8>, String>,
    pub after: AfterDownload,
}

struct Registry {
    jobs: HashMap<u64, JobRecord>,
    labels: HashMap<u64, String>,
    seq: u64,
    running_count: usize,
}

static REGISTRY: OnceLock<Arc<(Mutex<Registry>, Condvar)>> = OnceLock::new();
static QUEUE: OnceLock<Arc<(Mutex<VecDeque<JobSpec>>, Condvar)>> = OnceLock::new();
static RESULT_TX: OnceLock<std::sync::mpsc::Sender<(u64, Result<Vec<u8>, String>)>> = OnceLock::new();
static RESULT_RX: OnceLock<Mutex<std::sync::mpsc::Receiver<(u64, Result<Vec<u8>, String>)>>> = OnceLock::new();

fn ensure_runtime() -> (&'static Arc<(Mutex<VecDeque<JobSpec>>, Condvar)>, &'static Arc<(Mutex<Registry>, Condvar)>) {
    let reg = REGISTRY.get_or_init(|| Arc::new((
        Mutex::new(Registry { jobs: HashMap::new(), labels: HashMap::new(), seq: 0, running_count: 0 }),
        Condvar::new(),
    )));
    let queue = QUEUE.get_or_init(|| {
        let q = Arc::new((Mutex::new(VecDeque::<JobSpec>::new()), Condvar::new()));
        let q_cl = Arc::clone(&q);
        let reg_cl = Arc::clone(reg);
        let (tx, rx) = std::sync::mpsc::channel::<(u64, Result<Vec<u8>, String>)>();
        let _ = RESULT_TX.set(tx);
        let _ = RESULT_RX.set(Mutex::new(rx));
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || loop {
            let job = {
                let mut guard = q_cl.0.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(j) = guard.pop_front() { break j; }
                    guard = q_cl.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            };
            {
                if let Ok(mut r) = reg_cl.0.lock() {
                    if let Some(rec) = r.jobs.get_mut(&job.job_id) {
                        rec.state = JobState::Downloading;
                    }
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            let result = fetch_font_ttf(&job.family, job.weight);
            let tx = RESULT_TX.get().cloned();
            if let Some(tx) = tx {
                let _ = tx.send((job.job_id, result));
            }
        });
        q
    });
    (queue, reg)
}

pub fn enqueue_download(label: String, family: String, weight: u32, after: AfterDownload) -> u64 {
    let (queue, reg) = ensure_runtime();
    let mut r = reg.0.lock().unwrap_or_else(|e| e.into_inner());
    r.seq = r.seq.wrapping_add(1).max(1);
    let id = r.seq;
    // 同 family+weight 若已在排队或下载中，直接返回已有任务 id，避免重复占带宽
    for (oid, rec) in r.jobs.iter() {
        if rec.family.eq_ignore_ascii_case(&family) && rec.weight == weight
            && matches!(rec.state, JobState::Queued | JobState::Downloading)
        {
            return *oid;
        }
    }
    r.jobs.insert(id, JobRecord { family: family.clone(), weight, after, state: JobState::Queued, seq: id });
    r.labels.insert(id, label);
    // 清理最老的历史任务，控制内存
    if r.jobs.len() > 200 {
        let mut done_ids: Vec<(u64, u64)> = r.jobs.iter()
            .filter(|(_, v)| matches!(v.state, JobState::Done | JobState::Failed(_)))
            .map(|(k, v)| (*k, v.seq)).collect();
        done_ids.sort_by_key(|(_, s)| *s);
        for (k, _) in done_ids.into_iter().take(r.jobs.len() - 200) {
            r.jobs.remove(&k);
            r.labels.remove(&k);
        }
    }
    drop(r);
    let mut g = queue.0.lock().unwrap_or_else(|e| e.into_inner());
    g.push_back(JobSpec { job_id: id, family, weight });
    queue.1.notify_one();
    id
}

pub fn job_state(family: &str, weight: u32) -> Option<JobState> {
    let reg = REGISTRY.get()?;
    let r = reg.0.lock().ok()?;
    r.jobs.values().filter(|rec| rec.family.eq_ignore_ascii_case(family) && rec.weight == weight)
        .max_by_key(|rec| rec.seq)
        .map(|rec| rec.state.clone())
}

pub fn active_job_count() -> usize {
    let Some(reg) = REGISTRY.get() else { return 0 };
    let Ok(r) = reg.0.lock() else { return 0 };
    r.jobs.values().filter(|rec| matches!(rec.state, JobState::Queued | JobState::Downloading)).count()
}

/// 主线程每帧调用：取回已下载完成的字节（尚未注册进 USER_FONTS），并把任务标为 Done/Failed。
pub fn take_finished_jobs() -> Vec<FinishedJob> {
    let mut out = Vec::new();
    ensure_runtime();
    let Some(rx) = RESULT_RX.get() else { return out };
    loop {
        let item = match rx.lock().ok().and_then(|r| r.try_recv().ok()) {
            Some(v) => v,
            None => break,
        };
        let (job_id, res) = item;
        let after = {
            let Some(reg) = REGISTRY.get() else { break };
            let mut r = reg.0.lock().unwrap_or_else(|e| e.into_inner());
            let after = r.jobs.get(&job_id).map(|rec| rec.after.clone()).unwrap_or(AfterDownload::SelectInEditor);
            if let Some(rec) = r.jobs.get_mut(&job_id) {
                rec.state = if res.is_ok() { JobState::Done } else { JobState::Failed(res.as_ref().err().cloned().unwrap_or_default()) };
            }
            after
        };
        let label = REGISTRY.get().and_then(|reg| reg.0.lock().ok().and_then(|r| r.labels.get(&job_id).cloned())).unwrap_or_default();
        out.push(FinishedJob { job_id, label, bytes: res, after });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_loads_all_google_fonts_with_chinese_first() {
        let c = catalog();
        assert!(c.len() > 1800, "内置 Google Fonts 目录应全量加载，实际 {}", c.len());
        assert_eq!(c[0].id, "noto-sans-sc", "目录首位应为常用中文字体思源黑体");
        assert!(c.iter().any(|i| i.id == "zcool-qingke-huangyou"));
    }

    #[test]
    fn search_catalog_by_chinese_alias_and_english_multi_terms() {
        let r = search_catalog("思源黑体", false, 10);
        assert!(r.iter().any(|i| i.id == "noto-sans-sc"));
        let r2 = search_catalog("站酷 黄油", false, 10);
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].id, "zcool-qingke-huangyou");
        let r3 = search_catalog("montserrat", false, 10);
        assert!(r3.iter().any(|i| i.id == "montserrat"));
        let zh_only = search_catalog("noto", true, 30);
        assert!(zh_only.iter().all(|i| i.zh_font));
        assert!(search_catalog("zzzznotexistfont999", false, 5).is_empty());
    }

    #[test]
    fn css2_parser_extracts_static_ttf_urls_and_weights() {
        let css = r#"
@font-face {
  font-family: 'Noto Sans SC';
  font-style: normal;
  font-weight: 400;
  src: url(https://fonts.gstatic.cn/s/notosanssc/v41/abc.ttf) format('truetype');
}
@font-face {
  font-family: 'Noto Sans SC';
  font-style: normal;
  font-weight: 700;
  src: url('https://gstatic.loli.net/s/notosanssc/v41/def.ttf') format('truetype');
}
@font-face {
  font-family: 'Bad';
  font-weight: 400;
  src: url(https://example.com/b.woff2) format('woff2');
}"#;
        let got = parse_css2_ttf_urls(css);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (400, "https://fonts.gstatic.cn/s/notosanssc/v41/abc.ttf".to_string()));
        assert_eq!(got[1].0, 700);
    }

    #[test]
    fn font_name_normalization_and_weight_parsing() {
        assert_eq!(normalize_font_key("Noto-Sans SC"), normalize_font_key("notosanssc"));
        assert_eq!(family_base_key("Noto Sans SC"), family_base_key("NotoSansSC-Regular"));
        assert_eq!(weight_from_font_name("NotoSansSC-Bold"), Some(700));
        assert_eq!(weight_from_font_name("PingFangSC-Semibold"), Some(600));
        assert_eq!(weight_from_font_name("NotoSerifSC-MediumItalic"), Some(500));
        assert_eq!(family_base_key("NotoSansSC-Bold"), family_base_key("Noto Sans SC"));
        assert_eq!(family_base_key("PingFangSC-Semibold"), normalize_font_key("PingFangSC"));
        let s = match_font_score("NotoSansSC-Bold", "", "NotoSansSC-Bold", "Noto Sans SC");
        assert!(s >= 115);
        assert!(match_font_score("PingFangSC-Semibold", "", "NotoSansSC-Regular", "Noto Sans SC") == 0);
    }

    #[test]
    fn zh_display_label_uses_chinese_alias_and_weight() {
        assert_eq!(font_display_label_zh("Noto Sans SC", 700, "fallback"), "思源黑体 · 粗体");
        assert_eq!(font_display_label_zh("ZCOOL XiaoWei", 400, "fallback"), "站酷小薇体 · 常规");
        let inter = font_display_label_zh("Inter", 700, "fallback");
        assert_eq!(inter, "Inter · 粗体", "西文字体无中文别名时应保留英文名但用中文字重: {inter}");
    }
}
