//! 液化（向前变形 / 瘦脸瘦身）：基于累积位移场的局部像素推动。
//!
//! 与「逐次双线性重采样」不同，这里把每笔每段产生的偏移累加到一张浮点位移场
//! `field`（每像素 dx,dy），最后从原始基准图 `base` 只做一次反向采样，
//! 因此连续推拉不会累积模糊，边缘也不会出现黑边/锯齿。
//!
//! 语义：`out(p) = base(p - D(p))`，`D` 为输出点相对源点的采样偏移。
//! `Push` 沿手指移动方向累加 `D`，于是源像素被"推"到手指去的位置，1:1 跟手。

use egui::Pos2;

/// 液化笔触模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiquifyMode {
    /// 向前变形：沿手指方向推/拉像素（瘦脸、瘦身、丰唇都靠它）
    Push,
    /// 膨胀：笔刷内像素向外鼓起
    Bloat,
    /// 收缩：笔刷内像素向内收拢
    Shrink,
}

/// 一段液化笔画（文档中心原点坐标，与 AI 消除涂抹笔画一致）
#[derive(Debug, Clone)]
pub struct LiquifyStroke {
    pub radius: f32,
    pub strength: f32,
    pub mode: LiquifyMode,
    pub points: Vec<Pos2>,
}

/// 双线性采样（预乘 alpha，避免半透明边缘插值发黑）
fn sample_bilinear(base: &[u8], w: usize, h: usize, sx: f32, sy: f32) -> [u8; 4] {
    let sx = sx.clamp(0.0, w as f32 - 1.0);
    let sy = sy.clamp(0.0, h as f32 - 1.0);
    let x0 = sx.floor() as usize;
    let y0 = sy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = sx - x0 as f32;
    let fy = sy - y0 as f32;
    let i00 = (y0 * w + x0) * 4;
    let i10 = (y0 * w + x1) * 4;
    let i01 = (y1 * w + x0) * 4;
    let i11 = (y1 * w + x1) * 4;
    let a00 = base[i00 + 3] as f32 / 255.0;
    let a10 = base[i10 + 3] as f32 / 255.0;
    let a01 = base[i01 + 3] as f32 / 255.0;
    let a11 = base[i11 + 3] as f32 / 255.0;
    let a = ((a00 + (a10 - a00) * fx) * (1.0 - fy)
        + (a01 + (a11 - a01) * fx) * fy).clamp(0.0, 1.0);
    let mut out = [0u8; 4];
    out[3] = (a * 255.0).round() as u8;
    if a > 0.0001 {
        // 预乘 alpha 的 RGB 也在 0..255 空间，插值后按 a 归一化还原直通色
        for c in 0..3 {
            let p00 = base[i00 + c] as f32 * a00;
            let p10 = base[i10 + c] as f32 * a10;
            let p01 = base[i01 + c] as f32 * a01;
            let p11 = base[i11 + c] as f32 * a11;
            let premul = (p00 + (p10 - p00) * fx) * (1.0 - fy)
                + (p01 + (p11 - p01) * fx) * fy;
            out[c] = (premul / a).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// 从 `base` 按位移场重采样矩形区域到 `out`
fn resample_region(
    field: &[f32],
    base: &[u8],
    out: &mut [u8],
    w: usize,
    h: usize,
    mask: Option<&[u8]>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) {
    for y in y0..y1 {
        for x in x0..x1 {
            let p = y * w + x;
            if let Some(m) = mask {
                if m[p] == 0 {
                    let i = p * 4;
                    out[i..i + 4].copy_from_slice(&base[i..i + 4]);
                    continue;
                }
            }
            let k = p * 2;
            let rgba = sample_bilinear(base, w, h, x as f32 + 0.5 - field[k], y as f32 + 0.5 - field[k + 1]);
            let i = p * 4;
            out[i..i + 4].copy_from_slice(&rgba);
        }
    }
}

/// 将笔画中 `from` 号点（与 from-1 之间的一段）累加到位移场，并重采样受影响区域。
/// 返回受影响的矩形 `(x0, y0, x1, y1)`（左上原点，右/下开区间）。
pub fn append_segment(
    field: &mut [f32],
    base: &[u8],
    out: &mut [u8],
    stroke: &LiquifyStroke,
    from: usize,
    w: usize,
    h: usize,
    mask: Option<&[u8]>,
) -> Option<(usize, usize, usize, usize)> {
    if base.len() != w * h * 4 || out.len() != w * h * 4 || field.len() != w * h * 2 {
        return None;
    }
    if from == 0 || from >= stroke.points.len() { return None; }
    let radius = stroke.radius.max(1.0);
    let strength = stroke.strength.clamp(0.05, 4.0);
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    let a = Pos2::new(stroke.points[from - 1].x + hw, stroke.points[from - 1].y + hh);
    let b = Pos2::new(stroke.points[from].x + hw, stroke.points[from].y + hh);
    let dist = a.distance(b);
    if dist < 0.05 { return None; }

    let step = (radius * 0.25).max(1.0);
    let n = (dist / step).ceil().max(1.0) as usize;
    let nf = n as f32;
    let delta_x = (b.x - a.x) / nf * strength;
    let delta_y = (b.y - a.y) / nf * strength;
    let r2 = radius * radius;
    // 膨胀/收缩的每步径向位移量（按半径缩放，手感与推模式一致）
    let radial_amt = radius * 0.20 * strength / nf;

    // 所有 dab 的公共包围盒
    let pad = radius + 2.0;
    let x0 = ((a.x.min(b.x) - pad).floor().max(0.0) as usize).min(w);
    let y0 = ((a.y.min(b.y) - pad).floor().max(0.0) as usize).min(h);
    let x1 = ((a.x.max(b.x) + pad).ceil().min(w as f32) as usize).max(x0);
    let y1 = ((a.y.max(b.y) + pad).ceil().min(h as f32) as usize).max(y0);
    if x0 >= x1 || y0 >= y1 { return None; }

    for i in 0..n {
        let t = (i as f32 + 0.5) / nf;
        let cx = a.x + (b.x - a.x) * t;
        let cy = a.y + (b.y - a.y) * t;
        let by0 = ((cy - radius).floor().max(0.0) as usize).min(h);
        let by1 = ((cy + radius).ceil().min(h as f32) as usize).max(by0);
        let bx0 = ((cx - radius).floor().max(0.0) as usize).min(w);
        let bx1 = ((cx + radius).ceil().min(w as f32) as usize).max(bx0);
        for y in by0..by1 {
            let dy = y as f32 + 0.5 - cy;
            for x in bx0..bx1 {
                let p = y * w + x;
                if let Some(m) = mask { if m[p] == 0 { continue; } }
                let dx = x as f32 + 0.5 - cx;
                let d2 = dx * dx + dy * dy;
                if d2 >= r2 { continue; }
                let u = 1.0 - d2 / r2;
                let falloff = u * u;
                let k = p * 2;
                match stroke.mode {
                    LiquifyMode::Push => {
                        field[k] += delta_x * falloff;
                        field[k + 1] += delta_y * falloff;
                    }
                    LiquifyMode::Bloat | LiquifyMode::Shrink => {
                        let d = d2.sqrt();
                        if d > 0.001 {
                            // out(p) = base(p - D)：正径向偏移 = 从更靠近中心处取样
                            // = 内容向外鼓起（膨胀），负径向则把外侧内容拉向中心（收缩）
                            let sign = if stroke.mode == LiquifyMode::Bloat { 1.0 } else { -1.0 };
                            // 径向用线性衰减（u）而非 u²，保证笔刷边缘附近也有可见推力
                            let amt = radial_amt * u * sign / d;
                            field[k] += dx * amt;
                            field[k + 1] += dy * amt;
                        }
                    }
                }
            }
        }
    }

    // 位移可能让 bbox 外几个像素也受影响，外扩采样范围
    let margin = (radius * 0.35 + 6.0).ceil() as usize;
    let sx0 = x0.saturating_sub(margin);
    let sy0 = y0.saturating_sub(margin);
    let sx1 = (x1 + margin).min(w);
    let sy1 = (y1 + margin).min(h);
    resample_region(field, base, out, w, h, mask, sx0, sy0, sx1, sy1);
    Some((sx0, sy0, sx1, sy1))
}

/// 清空位移场并从 `base` 复位预览缓冲
pub fn reset(field: &mut [f32], base: &[u8], out: &mut [u8], _w: usize, _h: usize) {
    field.fill(0.0);
    out.copy_from_slice(base);
}

/// 从头重建整组笔画（撤销一笔/清空/一致性校验用），结果与逐段追加等价
pub fn rebuild(
    field: &mut [f32],
    base: &[u8],
    out: &mut [u8],
    strokes: &[LiquifyStroke],
    w: usize,
    h: usize,
    mask: Option<&[u8]>,
) {
    reset(field, base, out, w, h);
    for s in strokes {
        for from in 1..s.points.len() {
            append_segment(field, base, out, s, from, w, h, mask);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一张 64×64 左半红右半蓝的测试图
    fn test_base(w: usize, h: usize) -> Vec<u8> {
        let mut b = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                if x < w / 2 { b[i] = 255; } else { b[i + 2] = 255; }
                b[i + 3] = 255;
            }
        }
        b
    }

    #[test]
    fn midtone_pixel_never_saturates_to_white() {
        let (w, h) = (32, 32);
        let mut base = vec![0u8; w * h * 4];
        for p in 0..w * h {
            let i = p * 4;
            base[i] = 180; base[i + 1] = 140; base[i + 2] = 120; base[i + 3] = 255;
        }
        let got = sample_bilinear(&base, w, h, 16.5, 16.5);
        assert_eq!(got, [180, 140, 120, 255], "中间色采样不得饱和成纯白");

        let mut semi = base.clone();
        semi[(16 * w + 16) * 4 + 3] = 128;
        let got2 = sample_bilinear(&semi, w, h, 16.0, 16.0);
        assert_eq!(got2, [180, 140, 120, 128], "半透明像素颜色不应被压黑或漂成纯白");

        let mut out = base.clone();
        let mut field = vec![0.0f32; w * h * 2];
        let stroke = LiquifyStroke {
            radius: 10.0, strength: 1.0, mode: LiquifyMode::Push,
            points: vec![Pos2::new(-8.0, 0.0), Pos2::new(0.0, 0.0)],
        };
        append_segment(&mut field, &base, &mut out, &stroke, 1, w, h, None);
        assert!(out.iter().step_by(4).all(|&r| (150..=200).contains(&r)),
            "液化后不应出现纯白块");
    }

    #[test]
    fn push_moves_pixels_along_finger() {
        let (w, h) = (64, 64);
        let base = test_base(w, h);
        let mut out = base.clone();
        let mut field = vec![0.0f32; w * h * 2];
        let stroke = LiquifyStroke {
            radius: 12.0, strength: 1.0, mode: LiquifyMode::Push,
            points: vec![Pos2::new(-12.0, 0.0), Pos2::new(-2.0, 0.0)],
        };
        append_segment(&mut field, &base, &mut out, &stroke, 1, w, h, None);
        // 分界线原本在 x=32，向右推后红色区域应向右扩张
        let red_max = (0..w).filter(|&x| out[(32 * w + x) * 4] > 128).max().unwrap_or(0);
        assert!(red_max >= 33, "手指右推后红色边界应右移，实际最右红色 x={red_max}");
        // 远处不受影响
        let j = (32 * w + 60) * 4;
        assert_eq!(out[j], 0, "笔刷范围外应保持不变");
    }

    #[test]
    fn bloat_and_shrink_are_inverse_direction() {
        let (w, h) = (64, 64);
        let base = test_base(w, h);
        let mut fb = vec![0.0f32; w * h * 2];
        let mut ob = base.clone();
        let mut fs = vec![0.0f32; w * h * 2];
        let mut os = base.clone();
        let pts = vec![Pos2::new(-16.0, 0.0), Pos2::new(-16.0, 0.0), Pos2::new(-15.0, 0.0)];
        let b = LiquifyStroke { radius: 20.0, strength: 1.0, mode: LiquifyMode::Bloat, points: pts.clone() };
        let s = LiquifyStroke { radius: 20.0, strength: 1.0, mode: LiquifyMode::Shrink, points: pts };
        append_segment(&mut fb, &base, &mut ob, &b, 2, w, h, None);
        append_segment(&mut fs, &base, &mut os, &s, 2, w, h, None);
        let k = (32 * w + 24) * 2; // 中心左侧
        assert!(fb[k] > 0.01, "膨胀应产生正径向偏移（内容向外鼓起）");
        assert!(fs[k] < -0.01, "收缩应产生负径向偏移（内容向内收拢）");
        let red_max = |out: &[u8]| (0..w).filter(|&x| out[(32 * w + x) * 4] > 128).max().unwrap_or(0);
        assert!(red_max(&ob) >= 32, "膨胀应把左侧红色向右扩张，实际 {}", red_max(&ob));
        assert!(red_max(&os) <= 31, "收缩应把右侧蓝色向左拉入，实际 {}", red_max(&os));
    }

    #[test]
    fn incremental_equals_rebuild() {
        let (w, h) = (48, 48);
        let base = test_base(w, h);
        let stroke = LiquifyStroke {
            radius: 10.0, strength: 1.2, mode: LiquifyMode::Push,
            points: vec![Pos2::new(-14.0, -4.0), Pos2::new(-10.0, -2.0), Pos2::new(-4.0, 1.0)],
        };
        let mut f1 = vec![0.0f32; w * h * 2];
        let mut o1 = base.clone();
        for from in 1..stroke.points.len() {
            append_segment(&mut f1, &base, &mut o1, &stroke, from, w, h, None);
        }
        let mut f2 = vec![0.0f32; w * h * 2];
        let mut o2 = base.clone();
        rebuild(&mut f2, &base, &mut o2, &[stroke], w, h, None);
        assert_eq!(o1, o2, "逐段追加与整体重建应完全一致");
    }

    #[test]
    fn selection_mask_limits_warp() {
        let (w, h) = (48, 48);
        let base = test_base(w, h);
        let mut mask = vec![0u8; w * h];
        for y in 0..h { for x in 0..24 { mask[y * w + x] = 255; } }
        let mut out = base.clone();
        let mut field = vec![0.0f32; w * h * 2];
        let stroke = LiquifyStroke {
            radius: 10.0, strength: 1.0, mode: LiquifyMode::Push,
            points: vec![Pos2::new(-14.0, 0.0), Pos2::new(-4.0, 0.0)],
        };
        append_segment(&mut field, &base, &mut out, &stroke, 1, w, h, Some(&mask));
        let i = (24 * w + 30) * 4;
        assert_eq!(out[i], 0, "选区右侧像素不应被液化推动");
    }
}
