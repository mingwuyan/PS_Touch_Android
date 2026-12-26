//! 点选消除区域选择器：以 IndexLettering 的 LineMaskSelector 为基础，
//! 放宽外延与过渡带，解决「抗锯齿/渐变边缘被硬直线可见性整条截断、消除留残边」的问题。
//! 纯本地算法，不依赖任何额外模型或网络服务。
//!
//! 输入为 RGBA 合成图（只用 RGB 三通道，等价于 Android Bitmap.getPixel）。

const MAX_REGIONS: usize = 12;
/// 单区域像素上限：小图保持原版 8000，大图按面积放宽到 40000，
/// 避免物体稍大就被上限拒绝、或外扩被反复压缩到 0。
fn region_limit(w: usize, h: usize) -> usize {
    (w * h / 12).clamp(8000, 80000)
}

#[derive(Clone)]
struct Region {
    seed_x: usize,
    seed_y: usize,
    tolerance: i32,
    expand: i32,
    seed_color: [u8; 3],
    mask: Vec<bool>,
}

pub struct LineMaskSelector {
    regions: Vec<Region>,
}

impl Default for LineMaskSelector {
    fn default() -> Self {
        Self { regions: Vec::new() }
    }
}

impl LineMaskSelector {
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    pub fn clear(&mut self) {
        self.regions.clear();
    }

    pub fn undo(&mut self) {
        if !self.regions.is_empty() {
            self.regions.pop();
        }
    }

    /// 新增一个点击区域（对应 LineMaskSelector.add）
    pub fn add(&mut self, rgba: &[u8], w: usize, h: usize, x: usize, y: usize) -> bool {
        if self.regions.len() >= MAX_REGIONS { return false; }
        if x >= w || y >= h { return false; }
        let seed = rgb_at(rgba, w, h, x, y);
        let limit = region_limit(w, h);
        let (tolerance, expand) = (24, 1);

        let core = match Self::visible_color_mask(rgba, w, h, x, y, seed, tolerance, expand, limit) {
            Some(v) => v,
            None => return false,
        };

        let transition = match Self::expand_transition(rgba, w, h, &core, seed, tolerance, expand, limit) {
            Some(v) => v,
            None => return false,
        };
        // 无条件外扩：把轮廓外若干像素的抗锯齿、细阴影一并纳入消除掩码，
        // 送进修复模型时不会留一圈残边
        let mask = match dilate_capped(&transition, w, h, 4 + expand, limit) {
            Some(v) => v,
            None => return false,
        };
        let count = mask.iter().filter(|&&v| v).count();
        if count < 4 { return false; }

        self.regions.push(Region {
            seed_x: x, seed_y: y, tolerance, expand, seed_color: seed, mask,
        });
        true
    }

    /// 纯几何扩大/缩小最后一个区域，不看像素颜色是否接近。
    /// 「＋」按圆形向外扩 6px，「－」按圆形向内收 6px，可反复按到满意为止。
    pub fn adjust_last(
        &mut self, _rgba: &[u8], w: usize, h: usize,
        _tolerance_delta: i32, expand_delta: i32,
    ) -> bool {
        let Some(r) = self.regions.last_mut() else { return false; };
        let limit = region_limit(w, h);
        let step = 6;
        let next = if expand_delta > 0 {
            let out = dilate_mask(&r.mask, w, h, step);
            if out.iter().filter(|&&v| v).count() > limit { return false; }
            out
        } else if expand_delta < 0 {
            erode_mask(&r.mask, w, h, step)
        } else {
            return true;
        };
        if next.iter().filter(|&&v| v).count() < 4 { return false; }
        r.expand = (r.expand + expand_delta).clamp(0, 8);
        r.mask = next;
        true
    }

    /// 所有区域 OR 合并（对应 LineMaskSelector.combined）
    pub fn combined(&self, w: usize, h: usize) -> Vec<bool> {
        let mut out = vec![false; w * h];
        for r in &self.regions {
            if r.mask.len() != out.len() { continue; }
            for (i, &v) in r.mask.iter().enumerate() {
                if v { out[i] = true; }
            }
        }
        out
    }

    /// 以点击点为起点做「软」直线可见性检查。
    /// 原版要求路径上每个像素都同色，一像素抗锯齿/阴影就砍掉整个方向；
    /// 现在允许穿过窄的过渡带（连续异色 ≤4px、异色占比 ≤25%），
    /// 大块异色区域仍会挡住；若核心超上限则逐级收紧，最后退回原版硬判定。
    fn visible_color_mask(
        rgba: &[u8], w: usize, h: usize,
        sx: usize, sy: usize, seed: [u8; 3], tolerance: i32, expand: i32,
        max_pixels: usize,
    ) -> Option<Vec<bool>> {
        if sx >= w || sy >= h { return None; }
        let color_limit = 255.min(tolerance + expand);
        let mut matched = vec![false; w * h];
        for (i, px) in rgba.chunks_exact(4).enumerate() {
            matched[i] = color_distance([px[0], px[1], px[2]], seed) <= color_limit;
        }
        if !matched[sy * w + sx] { return None; }

        let radius = (160 + expand * 16) as i32;
        let x1 = (sx as i32 - radius).max(0) as usize;
        let x2 = (sx as i32 + radius).min(w as i32 - 1) as usize;
        let y1 = (sy as i32 - radius).max(0) as usize;
        let y2 = (sy as i32 + radius).min(h as i32 - 1) as usize;

        let visible = |x: usize, y: usize, max_run: i32, max_bad_pct: i32| -> bool {
            if !matched[y * w + x] { return false; }
            let dx = x as i32 - sx as i32;
            let dy = y as i32 - sy as i32;
            let steps = dx.abs().max(dy.abs());
            if steps <= 1 { return true; }
            let mut bad = 0;
            let mut run = 0;
            let mut worst_run = 0;
            for i in 0..=steps {
                let px = sx as i32 + dx * i / steps;
                let py = sy as i32 + dy * i / steps;
                if matched[py as usize * w + px as usize] {
                    run = 0;
                } else {
                    bad += 1;
                    run += 1;
                    if run > worst_run { worst_run = run; }
                    if worst_run > max_run { return false; }
                }
            }
            bad * 100 <= (steps + 1) * max_bad_pct
        };

        for (max_run, max_bad_pct) in [(4, 25), (2, 12), (0, 0)] {
            let mut out = vec![false; w * h];
            for y in y1..=y2 {
                for x in x1..=x2 {
                    if visible(x, y, max_run, max_bad_pct) { out[y * w + x] = true; }
                }
            }
            out[sy * w + sx] = true;
            if out.iter().filter(|&&v| v).count() <= max_pixels { return Some(out); }
        }
        None
    }

    /// 核心色区向外扩，纳入抗锯齿过渡与渐变边缘（对应 LineMaskSelector.expandTransition）
    fn expand_transition(
        rgba: &[u8], w: usize, h: usize, core: &[bool],
        seed: [u8; 3], tolerance: i32, expand: i32, max_pixels: usize,
    ) -> Option<Vec<bool>> {
        let distances: Vec<i32> = rgba.chunks_exact(4)
            .map(|px| color_distance([px[0], px[1], px[2]], seed))
            .collect();

        let color_limit = 255.min(tolerance + expand);
        let max_radius = 4 + expand;
        let outer = dilate_mask(core, w, h, max_radius + 4);
        let inner = dilate_mask(core, w, h, 1);
        let mut ring: Vec<i32> = Vec::new();
        for i in 0..rgba.len() / 4 {
            if outer[i] && !inner[i] { ring.push(distances[i]); }
        }
        ring.sort_unstable();
        let background = if ring.is_empty() { 255 } else { percentile_int(&ring, 0.75) as i32 };
        // 让渐变/阴影色顺着色边延伸，但不允许把纯背景色直接判成过渡带
        let edge_limit = 200.min((color_limit + 70).max(background / 2));

        let mut radius = max_radius;
        while radius >= 1 {
            let near = dilate_mask(core, w, h, radius);
            let mut out = core.to_vec();
            for i in 0..distances.len() {
                if !near[i] || core[i] { continue; }
                if distances[i] > edge_limit { continue; }
                out[i] = true;
            }
            if out.iter().filter(|&&v| v).count() <= max_pixels {
                return Some(out);
            }
            radius -= 1;
        }
        Some(core.to_vec())
    }
}

fn rgb_at(rgba: &[u8], w: usize, _h: usize, x: usize, y: usize) -> [u8; 3] {
    let i = (y * w + x) * 4;
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

/// 圆形外扩（避免扩大后选区变方块）
fn dilate_mask(mask: &[bool], w: usize, h: usize, radius: i32) -> Vec<bool> {
    let mut out = mask.to_vec();
    let r2 = radius * radius;
    for y in 0..h {
        for x in 0..w {
            if !mask[y * w + x] { continue; }
            let y1 = (y as i32 - radius).max(0) as usize;
            let y2 = (y as i32 + radius).min(h as i32 - 1) as usize;
            let x1 = (x as i32 - radius).max(0) as usize;
            let x2 = (x as i32 + radius).min(w as i32 - 1) as usize;
            for yy in y1..=y2 {
                let dy = yy as i32 - y as i32;
                for xx in x1..=x2 {
                    let dx = xx as i32 - x as i32;
                    if dx * dx + dy * dy <= r2 { out[yy * w + xx] = true; }
                }
            }
        }
    }
    out
}

/// 圆形内收（与外扩对称）
fn erode_mask(mask: &[bool], w: usize, h: usize, radius: i32) -> Vec<bool> {
    let mut out = vec![false; w * h];
    let r2 = radius * radius;
    for y in 0..h {
        for x in 0..w {
            if !mask[y * w + x] { continue; }
            let y1 = (y as i32 - radius).max(0);
            let y2 = (y as i32 + radius).min(h as i32 - 1);
            let x1 = (x as i32 - radius).max(0);
            let x2 = (x as i32 + radius).min(w as i32 - 1);
            let mut keep = true;
            'scan: for yy in y1..=y2 {
                let dy = yy - y as i32;
                for xx in x1..=x2 {
                    let dx = xx - x as i32;
                    if dx * dx + dy * dy <= r2 && !mask[yy as usize * w + xx as usize] {
                        keep = false;
                        break 'scan;
                    }
                }
            }
            if keep { out[y * w + x] = true; }
        }
    }
    out
}

/// 无条件外扩（不看颜色），超过区域上限时逐步缩小半径重试
fn dilate_capped(mask: &[bool], w: usize, h: usize, radius: i32, max_pixels: usize) -> Option<Vec<bool>> {
    let mut r = radius;
    while r >= 1 {
        let out = dilate_mask(mask, w, h, r);
        if out.iter().filter(|&&v| v).count() <= max_pixels {
            return Some(out);
        }
        r -= 1;
    }
    // 上限很紧时至少保住原掩码，不要让整个点选失败
    Some(mask.to_vec())
}

/// 圆形最大滤波扩张软 alpha（圈选抠图外延扩大，保留羽化软边）
pub fn dilate_alpha_circle(alpha: &[u8], w: usize, h: usize, radius: i32) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    let r2 = radius * radius;
    for y in 0..h {
        for x in 0..w {
            let y1 = (y as i32 - radius).max(0) as usize;
            let y2 = (y as i32 + radius).min(h as i32 - 1) as usize;
            let x1 = (x as i32 - radius).max(0) as usize;
            let x2 = (x as i32 + radius).min(w as i32 - 1) as usize;
            let mut best = alpha[y * w + x];
            for yy in y1..=y2 {
                let dy = yy as i32 - y as i32;
                for xx in x1..=x2 {
                    let dx = xx as i32 - x as i32;
                    if dx * dx + dy * dy > r2 { continue; }
                    let v = alpha[yy * w + xx];
                    if v > best { best = v; }
                }
            }
            out[y * w + x] = best;
        }
    }
    out
}

/// 圆形最小滤波收缩软 alpha
pub fn erode_alpha_circle(alpha: &[u8], w: usize, h: usize, radius: i32) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    let r2 = radius * radius;
    for y in 0..h {
        for x in 0..w {
            let y1 = (y as i32 - radius).max(0) as usize;
            let y2 = (y as i32 + radius).min(h as i32 - 1) as usize;
            let x1 = (x as i32 - radius).max(0) as usize;
            let x2 = (x as i32 + radius).min(w as i32 - 1) as usize;
            let mut worst = alpha[y * w + x];
            for yy in y1..=y2 {
                let dy = yy as i32 - y as i32;
                for xx in x1..=x2 {
                    let dx = xx as i32 - x as i32;
                    if dx * dx + dy * dy > r2 { continue; }
                    let v = alpha[yy * w + xx];
                    if v < worst { worst = v; }
                }
            }
            out[y * w + x] = worst;
        }
    }
    out
}

fn percentile_int(sorted: &[i32], q: f32) -> f32 {
    if sorted.is_empty() { return 0.0; }
    let pos = (sorted.len() - 1) as f32 * q;
    let lo = pos as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let t = pos - lo as f32;
    sorted[lo] as f32 * (1.0 - t) + sorted[hi] as f32 * t
}

fn color_distance(color: [u8; 3], seed: [u8; 3]) -> i32 {
    let dr = (color[0] as i32 - seed[0] as i32).abs();
    let dg = (color[1] as i32 - seed[1] as i32).abs();
    let db = (color[2] as i32 - seed[2] as i32).abs();
    dr.max(dg).max(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_image(w: usize, h: usize) -> Vec<u8> {
        let mut rgba = vec![255u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                // 背景白色，中间一条黑色横线 y = h/2
                if y == h / 2 {
                    rgba[i] = 10; rgba[i + 1] = 10; rgba[i + 2] = 10;
                }
            }
        }
        rgba
    }

    #[test]
    fn point_select_line_and_range_adjust() {
        let (w, h) = (160, 160);
        let rgba = make_image(w, h);
        let mut sel = LineMaskSelector::default();
        assert!(sel.add(&rgba, w, h, 80, h / 2), "点中黑线应生成选区");
        let combined = sel.combined(w, h);
        assert_eq!(combined[(h / 2) * w + 80], true, "点击点应被选中");
        assert_eq!(combined[(h / 2 - 2) * w + 80], true, "不同色边界像素应被无条件外扩纳入");
        assert_eq!(combined[0], false, "远处背景不应被选中");
        assert!(sel.adjust_last(&rgba, w, h, 6, 2), "范围+ 应成功");
        assert!(sel.adjust_last(&rgba, w, h, -6, -2), "范围- 应成功");
        assert_eq!(sel.region_count(), 1);
        sel.undo();
        assert_eq!(sel.region_count(), 0);
    }

    #[test]
    fn point_select_rejects_background_seed() {
        let (w, h) = (160, 160);
        let rgba = make_image(w, h);
        let mut sel = LineMaskSelector::default();
        // 整个白色背景直线可见区域远超上限，应被拒绝
        assert!(!sel.add(&rgba, w, h, 10, 10), "大面积纯色背景应被上限拒绝");
        assert_eq!(sel.region_count(), 0);
    }

    /// 带 6px 抗锯齿过渡带的圆形物体：点中心应把整个过渡带一并纳入，
    /// 而远处背景不被选中（避免消除后留一圈残边）。
    #[test]
    fn point_select_covers_antialiased_transition() {
        let (w, h) = (600, 600);
        let mut rgba = vec![255u8; w * h * 4];
        let (cx, cy, r_in, r_out) = (300.0f32, 300.0f32, 48.0f32, 54.0f32);
        for y in 0..h {
            for x in 0..w {
                let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                let v = if d <= r_in { 30u8 } else if d >= r_out { 255u8 }
                    else { 30 + ((d - r_in) / (r_out - r_in) * 225.0) as u8 };
                let i = (y * w + x) * 4;
                rgba[i] = v; rgba[i + 1] = v; rgba[i + 2] = v;
            }
        }
        let mut sel = LineMaskSelector::default();
        assert!(sel.add(&rgba, w, h, 300, 300), "点中物体中心应生成选区");
        let m = sel.combined(w, h);
        assert!(m[cy as usize * w + cx as usize], "中心应被选中");
        for (dx, dy) in [(51i32, 0i32), (0, 51), (-51, 0), (0, -51), (36, 36)] {
            assert!(m[(cy as i32 + dy) as usize * w + (cx as i32 + dx) as usize],
                "过渡带 ({dx},{dy}) 应被纳入，避免消除留残边");
        }
        assert!(!m[10 * w + 10], "远处背景不应被选中");
        assert!(!m[300 * w + 10], "远处背景不应被选中");
    }

    /// 「＋／－」纯几何扩缩：不看颜色，能把与种子色完全不同的背景像素也纳入，
    /// 再按「－」可以收回来。
    #[test]
    fn adjust_last_is_pure_geometric() {
        let (w, h) = (160, 160);
        let rgba = make_image(w, h);
        let mut sel = LineMaskSelector::default();
        assert!(sel.add(&rgba, w, h, 80, h / 2));
        let before = sel.combined(w, h).iter().filter(|&&v| v).count();
        let y0 = h / 2;
        assert!(!sel.combined(w, h)[(y0 - 10) * w + 80], "初始扩 5px 时 10px 外应是背景");

        assert!(sel.adjust_last(&rgba, w, h, 6, 2), "范围+ 应成功");
        let after_plus = sel.combined(w, h);
        assert!(after_plus[(y0 - 10) * w + 80], "纯扩大后应纳入色差极大的白色背景像素");
        assert!(after_plus.iter().filter(|&&v| v).count() > before);

        assert!(sel.adjust_last(&rgba, w, h, -6, -2), "范围- 应成功");
        let after_minus = sel.combined(w, h);
        assert!(!after_minus[(y0 - 10) * w + 80], "缩小后应退回背景");
        assert_eq!(after_minus.iter().filter(|&&v| v).count(), before);
    }
}
