//! 免登录云端 AI（接口来自 myedit.online 匿名会话，与相片大师游客短任务一致）：
//! - 画质修复：/fres/effect（PhotoEnhance，2 倍增强后缩放回画布尺寸）
//! - 照片动漫化：/ani/effect（AIAnime，Style_002_Sakura）
//! - AI 漫画脸：/ani/effect（AICartoon，Style_002_Elf）
//! 三个功能均在海外节点实测免登录建会话、上传、出图、下载成功；不发送任何账号信息。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use num_bigint::BigUint;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const BASE: &str = "https://myedit.online";
const UA: &str = "okhttp/4.12.0";

/// 服务端 RSA-2048 公钥（模数 big-endian 的 Base64，e=65537）
const MODULUS_B64: &str = "tvujIyahk6iftVcwDe/N2IN6f6YDebIE/y9HlOe78HjywtLB4f39MkBJyQItum8IaoPn+cS2JHTDG9oGgSuE47kLqVQH51rZ7Aw+L19Sv8B+8p7CsDDtOM2QjR7ypa/cAugt0ao0t9eH+vMkiMhsYkZ6uvUDgod+KskwjyDTaGXlAlSc8Orztn44xsGSCxUz86lgsuzRE0VHPYdVHYYMV8xT3qhExvtNobu2z2wxRUM4TLN397CkANGQLScnQlbG92MMVsFoSBrycSCjv6zUlBFMmnVR4l5m5CHGbe/2/iNXjhf1aA7XpJVZ/2HybuDUUDSjnsTNDqXU/p2++GT8WQ==";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudKind {
    Enhance,
    Anime,
    Cartoon,
}

impl CloudKind {
    pub fn title(self) -> &'static str {
        match self {
            CloudKind::Enhance => "画质修复",
            CloudKind::Anime => "照片动漫化",
            CloudKind::Cartoon => "AI 漫画脸",
        }
    }
    fn path(self) -> &'static str {
        match self {
            CloudKind::Enhance => "/fres/effect",
            CloudKind::Anime | CloudKind::Cartoon => "/ani/effect",
        }
    }
}

fn rng_bytes(n: usize) -> Result<Vec<u8>, String> {
    let mut v = vec![0u8; n];
    SystemRandom::new()
        .fill(&mut v)
        .map_err(|_| "随机数生成失败".to_string())?;
    Ok(v)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64
}

fn iv12(ts_ms: i64, sid: i32) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[..8].copy_from_slice(&ts_ms.to_be_bytes());
    iv[8..].copy_from_slice(&sid.to_be_bytes());
    iv
}

fn aes_enc(key: &[u8; 32], iv: &[u8; 12], plain: &[u8]) -> Result<Vec<u8>, String> {
    let uk = UnboundKey::new(&AES_256_GCM, key).map_err(|_| "AES 初始化失败".to_string())?;
    let lk = LessSafeKey::new(uk);
    let mut buf = plain.to_vec();
    lk.seal_in_place_append_tag(Nonce::assume_unique_for_key(*iv), Aad::empty(), &mut buf)
        .map_err(|_| "AES 加密失败".to_string())?;
    Ok(buf)
}

fn aes_dec(key: &[u8; 32], iv: &[u8; 12], cipher: &[u8]) -> Result<Vec<u8>, String> {
    let uk = UnboundKey::new(&AES_256_GCM, key).map_err(|_| "AES 初始化失败".to_string())?;
    let lk = LessSafeKey::new(uk);
    let mut buf = cipher.to_vec();
    let plain = lk
        .open_in_place(Nonce::assume_unique_for_key(*iv), Aad::empty(), &mut buf)
        .map_err(|_| "会话令牌解密失败".to_string())?;
    Ok(plain.to_vec())
}

fn mgf1(seed: &[u8], out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len + 32);
    let mut counter: u32 = 0;
    while out.len() < out_len {
        let mut h = Sha256::new();
        h.update(seed);
        h.update(counter.to_be_bytes());
        out.extend_from_slice(&h.finalize());
        counter += 1;
    }
    out.truncate(out_len);
    out
}

/// RSA-OAEP(SHA-256, MGF1-SHA256, 空 label) 公钥加密，输出 256 字节大端密文。
fn rsa_oaep_encrypt(data: &[u8]) -> Result<Vec<u8>, String> {
    let n_bytes = base64::engine::general_purpose::STANDARD
        .decode(MODULUS_B64)
        .map_err(|e| format!("公钥解析失败: {e}"))?;
    let k = n_bytes.len(); // 256
    let h_len = 32;
    if data.len() + 2 * h_len + 2 > k {
        return Err("RSA 明文过长".into());
    }
    let lhash = Sha256::digest(b"");
    let ps_len = k - data.len() - 2 * h_len - 2;
    let mut db = Vec::with_capacity(k - h_len - 1);
    db.extend_from_slice(&lhash);
    db.resize(db.len() + ps_len, 0u8);
    db.push(0x01);
    db.extend_from_slice(data);

    let seed = rng_bytes(h_len)?;
    let db_mask = mgf1(&seed, db.len());
    let mut masked_db: Vec<u8> = db.iter().zip(&db_mask).map(|(a, b)| a ^ b).collect();
    let seed_mask = mgf1(&masked_db, h_len);
    let mut masked_seed: Vec<u8> = seed.iter().zip(&seed_mask).map(|(a, b)| a ^ b).collect();

    let mut em = Vec::with_capacity(k);
    em.push(0x00);
    em.append(&mut masked_seed);
    em.append(&mut masked_db);

    let n = BigUint::from_bytes_be(&n_bytes);
    let e = BigUint::from(65537u32);
    let m = BigUint::from_bytes_be(&em);
    let c = m.modpow(&e, &n).to_bytes_be();
    let mut out = vec![0u8; k.saturating_sub(c.len())];
    out.extend_from_slice(&c);
    Ok(out)
}

fn b64e(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn b64d(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| format!("Base64 解码失败: {e}"))
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn form_body(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", pct_encode(k), pct_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .http_status_as_error(false)
        .tls_config(crate::net::tls_config())
        .build()
        .into()
}

fn http_text(a: &ureq::Agent, method: &str, url: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let mut resp = match method {
        "POST" => a.post(url)
            .header("User-Agent", UA)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.unwrap_or(""))
            .map_err(|e| format!("网络请求失败: {e}"))?,
        "PATCH" => a.patch(url)
            .header("User-Agent", UA)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.unwrap_or(""))
            .map_err(|e| format!("网络请求失败: {e}"))?,
        _ => a.get(url)
            .header("User-Agent", UA)
            .call()
            .map_err(|e| format!("网络请求失败: {e}"))?,
    };
    let status = resp.status().as_u16();
    let text = resp.body_mut().with_config().limit(4 * 1024 * 1024).read_to_string()
        .map_err(|e| format!("读取响应失败: {e}"))?;
    Ok((status, text))
}

fn put_s3(a: &ureq::Agent, url: &str, jpg: &[u8]) -> Result<(), String> {
    let resp = a.put(url)
        .header("User-Agent", UA)
        .header("Content-Type", "image/jpeg")
        .send(&jpg[..])
        .map_err(|e| format!("上传图片失败: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 { return Err(format!("上传图片被拒绝 (HTTP {status})")); }
    Ok(())
}

fn download_bytes(a: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut resp = a.get(url)
        .header("User-Agent", UA)
        .call()
        .map_err(|e| format!("下载结果失败: {e}"))?;
    let status = resp.status().as_u16();
    if status != 200 { return Err(format!("下载结果返回 HTTP {status}")); }
    resp.body_mut().with_config().limit(64 * 1024 * 1024).read_to_vec()
        .map_err(|e| format!("保存结果数据失败: {e}"))
}

fn set_stage(stage: &Arc<Mutex<String>>, text: &str) {
    if let Ok(mut g) = stage.lock() {
        *g = text.to_string();
    }
}

struct Session {
    key: [u8; 32],
    ts: i64,
    sid_int: i32,
    s_token: Vec<u8>,
    media_id: Value,
}

impl Session {
    fn frag(&self) -> String {
        let ts = now_ms();
        let iv = iv12(ts, self.sid_int);
        let es = aes_enc(&self.key, &iv, &self.s_token)
            .unwrap_or_default();
        format!("{}-{}-{}", hex_lower(&es), self.sid_int, ts)
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn cloud_options(kind: CloudKind) -> Vec<(&'static str, &'static str, &'static str)> {
    match kind {
        CloudKind::Enhance => vec![
            ("画质修复增强 (PhotoEnhance)", "PhotoEnhance", ""),
            ("高清放大超分 (ImageUpscaler)", "ImageUpscaler", ""),
        ],
        CloudKind::Anime => vec![
            ("樱花动漫 (Style_002_Sakura)", "AIAnime", "Style_002_Sakura"),
            ("精灵漫画 (Style_002_Elf)", "AICartoon", "Style_002_Elf"),
        ],
        CloudKind::Cartoon => vec![
            ("精灵漫画 (Style_002_Elf)", "AICartoon", "Style_002_Elf"),
            ("樱花动漫 (Style_002_Sakura)", "AIAnime", "Style_002_Sakura"),
        ],
    }
}

/// 执行云端任务，返回处理后的 RGBA 像素（已缩放到 target_w×target_h）。
/// 后台线程调用；`stage` 用于向界面汇报当前阶段。
pub fn run_cloud_job(
    kind: CloudKind,
    rgb: Vec<u8>,
    w: usize,
    h: usize,
    target_w: u32,
    target_h: u32,
    stage: Arc<Mutex<String>>,
    opt_idx: usize,
) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || rgb.len() != w * h * 3 {
        return Err("当前画面为空，无法处理".into());
    }

    let http = agent();

    set_stage(&stage, "正在压缩准备图片…");
    // 上传前把最长边限制在 1536 内，避免大图超时；画质修复云端再放大 2 倍，最终写回画布尺寸
    let mut up_w = w as u32;
    let mut up_h = h as u32;
    let mut img = image::RgbImage::from_raw(w as u32, h as u32, rgb)
        .ok_or("图像缓冲尺寸异常")?;
    let max_side = 1536u32;
    if w.max(h) as u32 > max_side {
        let scale = max_side as f32 / w.max(h) as f32;
        up_w = (w as f32 * scale).round().max(1.0) as u32;
        up_h = (h as f32 * scale).round().max(1.0) as u32;
        img = image::imageops::resize(&img, up_w, up_h, image::imageops::FilterType::Triangle);
    }
    let mut jpg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 92)
        .encode_image(&image::DynamicImage::ImageRgb8(img))
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;

    set_stage(&stage, "正在创建云端会话…");
    let key_vec = rng_bytes(32)?;
    let key: [u8; 32] = key_vec.try_into().unwrap();
    let ts = now_ms();
    let receipt = json!({
        "platform": "android",
        "product": "PhotoDirector Mobile for Android",
        "version": "1.0",
        "versiontype": "Deluxe",
    })
    .to_string();
    let enc_receipt = aes_enc(&key, &iv12(ts, 0), receipt.as_bytes())?;
    let enc_key = rsa_oaep_encrypt(&key)?;
    let form = form_body(&[
        ("key", b64e(&enc_key)),
        ("timestamp", ts.to_string()),
        ("receipt", b64e(&enc_receipt)),
        ("filename", "input.jpg".into()),
        ("filesize", jpg.len().to_string()),
    ]);
    let path = kind.path();
    let (st, body) = http_text(&http, "POST", &format!("{BASE}{path}"), Some(&form))?;
    if st != 200 {
        return Err(format!("创建云端会话失败 (HTTP {st}): {}", short_err(&body)));
    }
    let j: Value = serde_json::from_str(&body).map_err(|e| format!("会话响应解析失败: {e}"))?;
    let s_id = j["s_id"]
        .as_str()
        .map(|s| s.to_string())
        .or_else(|| j["s_id"].as_u64().map(|u| u.to_string()))
        .ok_or("会话缺少 s_id")?;
    let sid_int: i32 = s_id.parse().map_err(|_| "s_id 格式异常")?;
    let s_tok_enc = b64d(j["s_token"].as_str().ok_or("会话缺少 s_token")?)?;
    let s_token = aes_dec(&key, &iv12(ts, 0), &s_tok_enc)?;
    let media_id = j.get("mediaId").cloned().unwrap_or(json!(1));
    let sess = Session { key, ts, sid_int, s_token, media_id };

    set_stage(&stage, "正在获取上传通道…");
    let mid_str = sess.media_id.as_u64()
        .map(|u| u.to_string())
        .unwrap_or_else(|| sess.media_id.as_str().unwrap_or("1").to_string());
    let (st, body) = http_text(
        &http,
        "GET",
        &format!("{BASE}{path}/{}/storage/{}", sess.frag(), mid_str),
        None,
    )?;
    if st != 200 {
        return Err(format!("获取上传地址失败 (HTTP {st})"));
    }
    let sj: Value = serde_json::from_str(&body).map_err(|e| format!("上传地址解析失败: {e}"))?;
    let s3_url = sj["storage"].as_str().ok_or("响应中缺少上传地址")?;

    set_stage(&stage, "正在上传图片…");
    put_s3(&http, s3_url, &jpg)?;

    set_stage(&stage, "正在提交云端任务…");
    let opts = cloud_options(kind);
    let (_, effect_name, style_id) = opts.get(opt_idx).copied().unwrap_or(opts[0]);
    let mut pairs = vec![
        ("effect", effect_name.to_string()),
        ("source", mid_str.clone()),
        ("width", up_w.to_string()),
        ("height", up_h.to_string()),
    ];
    if kind == CloudKind::Enhance {
        if effect_name == "PhotoEnhance" {
            pairs.push(("scale_enable", "true".into()));
            pairs.push(("scale_ratio", "2".into()));
        }
    } else {
        pairs.push(("style_id", style_id.into()));
        pairs.push(("need_translate", "true".into()));
        pairs.push(("need_bad_word_check", "true".into()));
        pairs.push(("polling", "false".into()));
    }
    let apply_body = form_body(&pairs);
    let (st, body) = http_text(
        &http,
        "PATCH",
        &format!("{BASE}{path}/{}", sess.frag()),
        Some(&apply_body),
    )?;
    if st != 200 {
        return Err(format!("提交任务失败 (HTTP {st}): {}", short_err(&body)));
    }
    let aj: Value = serde_json::from_str(&body).map_err(|e| format!("任务响应解析失败: {e}"))?;
    let task_id = aj["task_id"]
        .as_u64()
        .map(|u| u.to_string())
        .or_else(|| aj["task_id"].as_str().map(|s| s.to_string()))
        .ok_or("响应缺少 task_id")?;
    let delay = aj["polling"]["delay"]
        .as_f64()
        .unwrap_or(2.5)
        .clamp(1.0, 8.0);

    let start = Instant::now();
    let mut result_url: Option<String> = None;
    let mut poll_idx = 0;
    while start.elapsed() < Duration::from_secs(150) {
        std::thread::sleep(Duration::from_secs_f64(if poll_idx == 0 { 1.0 } else { delay }));
        poll_idx += 1;
        set_stage(&stage, &format!("云端处理中…（已等待 {} 秒）", start.elapsed().as_secs()));
        let (pst, pbody) = http_text(
            &http,
            "GET",
            &format!("{BASE}{path}/{}/{}", sess.frag(), task_id),
            None,
        )?;
        if pst != 200 {
            continue;
        }
        let pj: Value = match serde_json::from_str(&pbody) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if pj["status"].as_str() == Some("Done") {
            if let Some(files) = pj["files"].as_array() {
                result_url = files.iter().find_map(|f| f["url"].as_str().map(|s| s.to_string()));
            }
            break;
        }
        if let Some(err_msg) = pj.get("error").and_then(|e| e.as_str()) {
            return Err(format!("云端处理失败: {err_msg}"));
        }
    }
    let url = result_url.ok_or("云端处理超时，请稍后重试")?;

    set_stage(&stage, "正在下载处理结果…");
    let out_bytes = download_bytes(&http, &url)?;
    let dyn_img = image::load_from_memory_with_format(&out_bytes, image::ImageFormat::Jpeg)
        .or_else(|_| image::load_from_memory(&out_bytes))
        .map_err(|e| format!("结果图片解码失败: {e}"))?;
    let rgba = dyn_img.to_rgba8();
    let resized = if rgba.width() != target_w || rgba.height() != target_h {
        image::imageops::resize(&rgba, target_w, target_h, image::imageops::FilterType::Triangle)
    } else {
        rgba
    };
    Ok(resized.into_raw())
}

fn short_err(body: &str) -> String {
    body.chars().take(120).collect()
}



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_gcm_roundtrip() {
        let key = [7u8; 32];
        let iv = iv12(1_700_000_000_123, 42);
        let plain = b"{\"platform\":\"android\"}";
        let enc = aes_enc(&key, &iv, plain).unwrap();
        assert_eq!(enc.len(), plain.len() + 16);
        let dec = aes_dec(&key, &iv, &enc).unwrap();
        assert_eq!(dec, plain);
    }

    #[test]
    fn rsa_oaep_produces_256_byte_cipher() {
        let key = [9u8; 32];
        let c1 = rsa_oaep_encrypt(&key).unwrap();
        let c2 = rsa_oaep_encrypt(&key).unwrap();
        assert_eq!(c1.len(), 256);
        assert_ne!(c1, c2); // OAEP 随机填充，两次密文不同
    }

}
