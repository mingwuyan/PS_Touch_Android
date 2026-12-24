//! 点选消除区域选择器：原样照搬 IndexLettering 的 LineMaskSelector.kt。
//! 不优化、不改算法与参数，便于与参考项目行为逐项对齐。
//!
//! 输入为 RGBA 合成图（只用 RGB 三通道，等价于 Android Bitmap.getPixel）。

const MAX_REGION_PIXELS: usize = 8000;
const MAX_REGIONS: usize = 12;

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

        let core = match Self::visible_color_mask(rgba, w, h, x, y, seed, 18, 1) {
            Some(v) => v,
            None => return false,
        };
        if core.iter().filter(|&&v| v).count() > MAX_REGION_PIXELS { return false; }

        let transition = match Self::expand_transition(rgba, w, h, &core, x, y, seed, 18, 1) {
            Some(v) => v,
            None => return false,
        };
        // 无条件外扩：不看色差是否相近，直接把轮廓外几像素一并纳入消除掩码，
        // 覆盖描边/阴影/抗锯齿，避免点选只吃纯色块内沿
        let mask = match dilate_capped(&transition, w, h, 2 + 1) {
            Some(v) => v,
            None => return false,
        };
        let count = mask.iter().filter(|&&v| v).count();
        if count < 4 || count > MAX_REGION_PIXELS { return false; }

        self.regions.push(Region {
            seed_x: x, seed_y: y, tolerance: 18, expand: 1, seed_color: seed, mask,
        });
        true
    }

    /// 调整最后一个区域（对应 LineMaskSelector.adjustLast / adjustLineMask(±6, ±2)）
    pub fn adjust_last(
        &mut self, rgba: &[u8], w: usize, h: usize,
        tolerance_delta: i32, expand_delta: i32,
    ) -> bool {
        let Some(r) = self.regions.last_mut() else { return false; };
        r.tolerance = (r.tolerance + tolerance_delta).clamp(4, 100);
        r.expand = (r.expand + expand_delta).clamp(0, 8);
        let seed = r.seed_color;

        let core = match Self::visible_color_mask(rgba, w, h, r.seed_x, r.seed_y, seed, r.tolerance, r.expand) {
            Some(v) => v,
            None => return false,
        };
        if core.iter().filter(|&&v| v).count() > MAX_REGION_PIXELS { return false; }

        let transition = match Self::expand_transition(rgba, w, h, &core, r.seed_x, r.seed_y, seed, r.tolerance, r.expand) {
            Some(v) => v,
            None => return false,
        };
        let next = match dilate_capped(&transition, w, h, 2 + r.expand) {
            Some(v) => v,
            None => return false,
        };
        let count = next.iter().filter(|&&v| v).count();
        if count == 0 || count > MAX_REGION_PIXELS { return false; }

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

    /// 以点击点为起点做直线可见性检查（对应 LineMaskSelector.visibleColorMask）
    fn visible_color_mask(
        rgba: &[u8], w: usize, h: usize,
        sx: usize, sy: usize, seed: [u8; 3], tolerance: i32, expand: i32,
    ) -> Option<Vec<bool>> {
        if sx >= w || sy >= h { return None; }
        let limit = 255.min(tolerance + expand);
        let mut matched = vec![false; w * h];
        for (i, px) in rgba.chunks_exact(4).enumerate() {
            matched[i] = color_distance([px[0], px[1], px[2]], seed) <= limit;
        }
        if !matched[sy * w + sx] { return None; }

        let radius = (120 + expand * 16) as i32;
        let x1 = (sx as i32 - radius).max(0) as usize;
        let x2 = (sx as i32 + radius).min(w as i32 - 1) as usize;
        let y1 = (sy as i32 - radius).max(0) as usize;
        let y2 = (sy as i32 + radius).min(h as i32 - 1) as usize;

        let visible = |x: usize, y: usize| -> bool {
            if !matched[y * w + x] { return false; }
            let dx = x as i32 - sx as i32;
            let dy = y as i32 - sy as i32;
            let steps = dx.abs().max(dy.abs());
            if steps <= 1 { return true; }
            for i in 0..=steps {
                let px = sx as i32 + dx * i / steps;
                let py = sy as i32 + dy * i / steps;
                if !matched[py as usize * w + px as usize] { return false; }
            }
            true
        };

        let mut out = vec![false; w * h];
        for y in y1..=y2 {
            for x in x1..=x2 {
                if visible(x, y) { out[y * w + x] = true; }
            }
        }
        out[sy * w + sx] = true;
        Some(out)
    }

    /// 核心色区向外扩几像素，纳入抗锯齿过渡（对应 LineMaskSelector.expandTransition）
    fn expand_transition(
        rgba: &[u8], w: usize, h: usize, core: &[bool],
        _sx: usize, _sy: usize, seed: [u8; 3], tolerance: i32, expand: i32,
    ) -> Option<Vec<bool>> {
        let distances: Vec<i32> = rgba.chunks_exact(4)
            .map(|px| color_distance([px[0], px[1], px[2]], seed))
            .collect();

        let max_radius = 2 + expand;
        let outer = dilate_mask(core, w, h, max_radius + 3);
        let inner = dilate_mask(core, w, h, 1);
        let mut ring: Vec<i32> = Vec::new();
        for i in 0..rgba.len() / 4 {
            if outer[i] && !inner[i] { ring.push(distances[i]); }
        }
        ring.sort_unstable();
        let background = if ring.is_empty() { 255 } else { percentile_int(&ring, 0.75) as i32 };
        let limit = 255.min(tolerance + expand);
        let edge_limit = 235.min((limit + 60).max(background - 8));

        let mut radius = max_radius;
        while radius >= 1 {
            let near = dilate_mask(core, w, h, radius);
            let mut out = core.to_vec();
            for i in 0..distances.len() {
                if !near[i] || core[i] { continue; }
                if distances[i] > edge_limit { continue; }
                out[i] = true;
            }
            if out.iter().filter(|&&v| v).count() <= MAX_REGION_PIXELS {
                return Some(out);
            }
            radius -= 1;
        }
        None
    }
}

fn rgb_at(rgba: &[u8], w: usize, _h: usize, x: usize, y: usize) -> [u8; 3] {
    let i = (y * w + x) * 4;
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

fn dilate_mask(mask: &[bool], w: usize, h: usize, radius: i32) -> Vec<bool> {
    let mut out = mask.to_vec();
    for y in 0..h {
        for x in 0..w {
            if !mask[y * w + x] { continue; }
            let y1 = (y as i32 - radius).max(0) as usize;
            let y2 = (y as i32 + radius).min(h as i32 - 1) as usize;
            let x1 = (x as i32 - radius).max(0) as usize;
            let x2 = (x as i32 + radius).min(w as i32 - 1) as usize;
            for yy in y1..=y2 {
                for xx in x1..=x2 {
                    out[yy * w + xx] = true;
                }
            }
        }
    }
    out
}

/// 无条件外扩（不看颜色），超过 8000 像素上限时逐步缩小半径重试
fn dilate_capped(mask: &[bool], w: usize, h: usize, radius: i32) -> Option<Vec<bool>> {
    let mut r = radius;
    while r >= 1 {
        let out = dilate_mask(mask, w, h, r);
        if out.iter().filter(|&&v| v).count() <= MAX_REGION_PIXELS {
            return Some(out);
        }
        r -= 1;
    }
    None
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
        // 整个白色背景直线可见区域远超 8000 像素上限，应被拒绝
        assert!(!sel.add(&rgba, w, h, 10, 10), "大面积纯色背景应被 8000 上限拒绝");
        assert_eq!(sel.region_count(), 0);
    }
}
