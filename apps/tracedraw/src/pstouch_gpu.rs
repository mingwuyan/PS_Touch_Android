//! 实验性 GPU 正式合成器（默认关闭的手动开关专用）。
//!
//! 安全原则：
//! - 默认关闭、不接管主路径；仅当用户手动开启且「当前真实文档 GPU vs CPU 同图比对通过」后启用。
//! - 剪贴组只在基底画布内紧包围盒内用原 CPU `blend_onto` + `flush_group` 规则精确预合成，避免多缓冲剪贴 WGSL。
//! - 纯 `packed` 图层以持有 `Arc` 的指针身份做缓存（保持 Arc 存活杜绝地址复用），像素不变绝不重复上传；
//!   `baked`/`strokes` 图层每次重传，绝不使用可能过期的缓存。
//! - 输出原生 wgpu 纹理直接注册给 egui 显示（零拷贝上屏），同时把结果回读写入 `doc_buf` 供取色/AI/导出读取。

use std::sync::Arc;

use eframe::egui;
use eframe::egui_wgpu::{wgpu, RenderState};

use super::{layer_band_pixels, layer_sample_pixel, rasterize_layer, ExtBuf, Layer};
use psd_composite::{blend_onto, NORMAL};

pub(crate) const SUPPORTED_MODES: usize = 9; // 0..=8（自检已验证这 9 种模式 WGSL vs CPU 误差 0/255）

pub(crate) enum FlatKind {
    /// 直接取第 i 层的画布内紧包围盒（纯 packed 可走 GPU 纹理缓存）。
    Layer(usize),
    /// CPU 预合并好的剪贴组（按 alpha=1、base_mode 叠合）。
    ClipGroup { x0: i32, y0: i32, w: usize, h: usize, rgba: Vec<u8> },
}

pub(crate) struct FlatOp {
    pub kind: FlatKind,
    pub alpha: f32,
    pub mode: usize,
    /// 模拟 CPU 非快路径 `g.buf` 的 alpha 预量化到 u8：sa = floor(a*alpha*255+0.5)/255 后再按 alpha=1 混合。
    pub quantize_alpha: bool,
}

pub(crate) fn structural_supported(layers: &[Layer]) -> bool {
    !layers.iter().any(|l| l.adjust.is_some() || l.group_path.iter().any(|g| !g.pass_through) || l.layer_mask.as_ref().map_or(false, |m| m.enabled))
}

/// 与 `compute_lazy_composite` 的普通非 FX 层 y_span 一致（纯 packed 用紧凑 bbox 与画布交集）。
fn layer_canvas_bbox(l: &Layer, dw: usize, dh: usize) -> (i32, i32, usize, usize) {
    if l.baked.is_none() && l.strokes.is_empty() {
        if let Some(p) = &l.packed {
            let x0 = p.x0.max(0);
            let y0 = p.y0.max(0);
            let x1 = (p.x0 as i64 + p.w as i64).min(dw as i64).max(x0 as i64) as i32;
            let y1 = (p.y0 as i64 + p.h as i64).min(dh as i64).max(y0 as i64) as i32;
            return (x0, y0, (x1 - x0).max(0) as usize, (y1 - y0).max(0) as usize);
        }
    }
    (0, 0, dw, dh)
}

/// 严格对齐 `masks::composite_range_lazy` 的非隔离段语义：
/// 段内无剪贴层走直接 blend 快路径；有剪贴层走 None/Active/Suppressed 状态机，仅在真正出现可见剪贴子层时做 CPU 预合并。
pub(crate) fn flatten_cpu_stack(
    layers: &[Layer],
    dw: usize,
    dh: usize,
    text_skip: Option<usize>,
) -> Result<Vec<FlatOp>, String> {
    if !structural_supported(layers) {
        return Err("含调整层或隔离组，保持 CPU 合成".into());
    }
    let has_clipped_any = layers.iter().any(|l| l.clipped);
    let mut ops: Vec<FlatOp> = Vec::new();

    // 与原非隔离段快路径完全一致：无剪贴层时直接逐层混合，不做中间 u8 alpha 量化。
    if !has_clipped_any {
        for (i, l) in layers.iter().enumerate() {
            if !super::layer_eff_visible(l) || text_skip == Some(i) || l.alpha <= 0.0 { continue; }
            if l.blend >= SUPPORTED_MODES { return Err(format!("不支持混合模式 {}", l.blend)); }
            if l.fx_enabled && !l.fx.is_empty() {
                // FX 层上传前已渲染 FX 像素，走普通 Layer 混合即可。
            }
            ops.push(FlatOp { kind: FlatKind::Layer(i), alpha: l.alpha, mode: l.blend, quantize_alpha: false });
        }
        return Ok(ops);
    }

    struct ActiveClip {
        base_idx: usize, layer_alpha: f32,
        x0: i32, y0: i32, w: usize, h: usize,
        buf: Vec<u8>, base_alpha: Vec<u8>,
        base_mode: usize, has_clipped: bool,
    }
    enum ClipState { None, Active(ActiveClip), Suppressed }

    let flush = |st: ClipState, ops: &mut Vec<FlatOp>| -> Result<(), String> {
        if let ClipState::Active(mut g) = st {
            if g.base_mode >= SUPPORTED_MODES { return Err(format!("不支持基底混合模式 {}", g.base_mode)); }
            if !g.has_clipped {
                // flush_group !has_clipped：blend_onto(acc, g.buf, 1.0, base_mode)，等价于对原层量化 alpha 后按 alpha=1 混合。
                ops.push(FlatOp { kind: FlatKind::Layer(g.base_idx), alpha: g.layer_alpha, mode: g.base_mode, quantize_alpha: true });
            } else if g.w > 0 && g.h > 0 {
                // 与 flush_group 完全一致：最后才把组内 alpha 乘回基底 base_alpha（整数除法向下取整）。
                if g.base_alpha.len() == g.w * g.h {
                    for i in 0..(g.w * g.h) {
                        g.buf[i * 4 + 3] = ((g.buf[i * 4 + 3] as u32 * g.base_alpha[i] as u32) / 255) as u8;
                    }
                }
                ops.push(FlatOp {
                    kind: FlatKind::ClipGroup { x0: g.x0, y0: g.y0, w: g.w, h: g.h, rgba: g.buf },
                    alpha: 1.0, mode: g.base_mode, quantize_alpha: false,
                });
            }
        }
        Ok(())
    };

    let mut state = ClipState::None;
    for i in 0..layers.len() {
        let l = &layers[i];
        let active_draw = super::layer_eff_visible(l) && text_skip != Some(i) && l.alpha > 0.0;
        if l.clipped {
            match &mut state {
                ClipState::Active(g) => {
                    if active_draw {
                        if l.fx_enabled && !l.fx.is_empty() { return Err("剪贴组内暂不支持非破坏 FX".into()); }
                        if g.buf.len() != g.w * g.h * 4 && g.w > 0 && g.h > 0 {
                            g.buf = vec![0u8; g.w * g.h * 4];
                            let base = &layers[g.base_idx];
                            let base_crop = layer_crop_rgba(base, g.x0, g.y0, g.w, g.h, dw, dh);
                            blend_onto(&mut g.buf, &base_crop, g.layer_alpha, NORMAL);
                            let a_scale = g.layer_alpha.clamp(0.0, 1.0);
                            g.base_alpha = (0..g.w * g.h)
                                .map(|p| ((base_crop[p * 4 + 3] as f32 * a_scale) + 0.5).clamp(0.0, 255.0) as u8)
                                .collect();
                        }
                        if g.buf.len() == g.w * g.h * 4 && !g.buf.is_empty() {
                            let crop = layer_crop_rgba(l, g.x0, g.y0, g.w, g.h, dw, dh);
                            blend_onto(&mut g.buf, &crop, l.alpha, l.blend);
                        }
                        g.has_clipped = true;
                    }
                }
                ClipState::None => {
                    if active_draw {
                        if l.blend >= SUPPORTED_MODES { return Err(format!("不支持混合模式 {}", l.blend)); }
                        ops.push(FlatOp { kind: FlatKind::Layer(i), alpha: l.alpha, mode: l.blend, quantize_alpha: false });
                    }
                }
                ClipState::Suppressed => {}
            }
            continue;
        }

        flush(std::mem::replace(&mut state, ClipState::None), &mut ops)?;
        if !active_draw { state = ClipState::Suppressed; continue; }
        if l.blend >= SUPPORTED_MODES { return Err(format!("不支持混合模式 {}", l.blend)); }
        let (x0, y0, w, h) = layer_canvas_bbox(l, dw, dh);
        // 注意：CPU 判定「不相交基底」按 y_span（垂直区间）判 Suppressed；这里 y 区间不相交同样处理。
        let y_disjoint = h == 0;
        if y_disjoint { state = ClipState::Suppressed; continue; }
        state = ClipState::Active(ActiveClip {
            base_idx: i, layer_alpha: l.alpha, x0, y0, w, h,
            buf: Vec::new(), base_alpha: Vec::new(), base_mode: l.blend, has_clipped: false,
        });
    }
    flush(state, &mut ops)?;
    Ok(ops)
}

/// 提取画布坐标矩形 `[bx, by, bx+bw, by+bh)` 的图层像素，不分配整幅（调用方保证矩形在画布内）。
fn layer_crop_rgba(l: &Layer, bx: i32, by: i32, bw: usize, bh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; bw * bh * 4];
    if bw == 0 || bh == 0 { return out; }
    if !l.strokes.is_empty() {
        let y0c = by.clamp(0, dh as i32) as usize;
        let y1c = (by + bh as i32).clamp(0, dh as i32) as usize;
        let band = layer_band_pixels(l, y0c, y1c.max(y0c));
        for y in 0..bh {
            let yy = by + y as i32;
            if yy < y0c as i32 || yy >= y1c as i32 { continue; }
            for x in 0..bw {
                let xx = bx + x as i32;
                if xx < 0 || xx >= dw as i32 { continue; }
                let s = ((yy as usize - y0c) * dw + xx as usize) * 4;
                let d = (y * bw + x) * 4;
                if s + 4 <= band.len() { out[d..d + 4].copy_from_slice(&band[s..s + 4]); }
            }
        }
        return out;
    }
    for y in 0..bh {
        for x in 0..bw {
            let (xx, yy) = (bx + x as i32, by + y as i32);
            let px = if xx >= 0 && yy >= 0 { layer_sample_pixel(l, xx as usize, yy as usize) } else { [0, 0, 0, 0] };
            let d = (y * bw + x) * 4;
            out[d..d + 4].copy_from_slice(&px);
        }
    }
    out
}

/// 缓存 miss 或非纯 packed 层上传像素：FX 层先渲染 FX 再取非零 alpha 包围盒；其余层按给定紧包围盒。
pub(crate) fn layer_upload_pixels(
    l: &Layer, dw: usize, dh: usize,
) -> (Vec<u8>, i32, i32, usize, usize) {
    if l.baked.is_none() && l.strokes.is_empty() && !(l.fx_enabled && !l.fx.is_empty()) {
        let (x0, y0, w, h) = layer_canvas_bbox(l, dw, dh);
        if w == 0 || h == 0 { return (Vec::new(), x0, y0, 0, 0); }
        return (layer_crop_rgba(l, x0, y0, w, h, dw, dh), x0, y0, w, h);
    }
    let full = if l.fx_enabled && !l.fx.is_empty() {
        let raw = rasterize_layer(l);
        psd_composite::effects::render_effects_to_canvas(&raw, dw, dh, &l.fx)
    } else {
        rasterize_layer(l)
    };
    let (mut x0, mut y0, mut x1, mut y1) = (dw, dh, 0usize, 0usize);
    for (i, px) in full.chunks_exact(4).enumerate() {
        if px[3] != 0 {
            let (xx, yy) = (i % dw, i / dw);
            x0 = x0.min(xx); y0 = y0.min(yy); x1 = x1.max(xx + 1); y1 = y1.max(yy + 1);
        }
    }
    if x1 <= x0 || y1 <= y0 { return (Vec::new(), 0, 0, 0, 0); }
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut tight = Vec::with_capacity(cw * ch * 4);
    for y in y0..y1 {
        let s = (y * dw + x0) * 4;
        tight.extend_from_slice(&full[s..s + cw * 4]);
    }
    (tight, x0 as i32, y0 as i32, cw, ch)
}

/// 测试与自检用：纯 CPU 执行扁平化后的 FlatOp 列表。
pub(crate) fn apply_flat_ops_cpu(ops: &[FlatOp], layers: &[Layer], dw: usize, dh: usize) -> Vec<u8> {
    let mut acc = vec![0u8; dw * dh * 4];
    for op in ops {
        match &op.kind {
            FlatKind::Layer(i) => {
                let (mut rgba, x0, y0, w, h) = layer_upload_pixels(&layers[*i], dw, dh);
                if op.quantize_alpha {
                    for px in rgba.chunks_exact_mut(4) {
                        px[3] = (((px[3] as f32 / 255.0 * op.alpha) * 255.0).round()).clamp(0.0, 255.0) as u8;
                    }
                    blend_bbox_onto(&mut acc, &rgba, x0, y0, w, h, dw, dh, 1.0, op.mode);
                } else {
                    blend_bbox_onto(&mut acc, &rgba, x0, y0, w, h, dw, dh, op.alpha, op.mode);
                }
            }
            FlatKind::ClipGroup { x0, y0, w, h, rgba } => {
                blend_bbox_onto(&mut acc, rgba, *x0, *y0, *w, *h, dw, dh, op.alpha, op.mode);
            }
        }
    }
    acc
}

fn blend_bbox_onto(acc: &mut [u8], rgba: &[u8], x0: i32, y0: i32, w: usize, h: usize, dw: usize, dh: usize, alpha: f32, mode: usize) {
    if w == 0 || h == 0 || rgba.len() < w * h * 4 { return; }
    let cx0 = x0.max(0) as usize;
    let cx1 = (x0 as i64 + w as i64).min(dw as i64).max(0) as usize;
    if cx1 <= cx0 { return; }
    for y in 0..h {
        let yy = y0 + y as i32;
        if yy < 0 || yy >= dh as i32 { continue; }
        let s_off = y * w * 4 + (cx0 as i32 - x0) as usize * 4;
        let src_row = &rgba[s_off..s_off + (cx1 - cx0) * 4];
        let dst_start = (yy as usize * dw + cx0) * 4;
        blend_onto(&mut acc[dst_start..dst_start + (cx1 - cx0) * 4], src_row, alpha, mode);
    }
}

// ───────────────────────── wgpu 运行时管线与纹理缓存 ─────────────────────────

struct Slot {
    tex: wgpu::Texture,
    tex_w: usize, tex_h: usize,
    gx: i32, gy: i32, gw: usize, gh: usize,
    ubo: wgpu::Buffer,
    bgs: [wgpu::BindGroup; 2], // 下标：本次基准来自 A(0) 还是 B(1)
    cached_packed: Option<Arc<ExtBuf>>,
}

struct ClipSlot {
    tex: wgpu::Texture,
    tex_w: usize, tex_h: usize,
    ubo: wgpu::Buffer,
    bgs: [wgpu::BindGroup; 2],
    /// 保留上一次已上传的精确像素副本；`Vec<u8>` 逐字节相等才复用，绝不靠哈希猜测。
    cached_rgba: Vec<u8>,
}

pub(crate) struct RenderStats {
    /// CPU 扁平结果转像素、纹理缓存命中检查与 write_texture 上传耗时。
    pub upload_ms: f64,
    /// 编码 render passes、queue.submit 与校验作用域确认耗时（不含全图回读）。
    pub submit_ms: f64,
}

pub(crate) struct GpuCompositor {
    pipeline: wgpu::RenderPipeline,
    tex_a: wgpu::Texture, tex_b: wgpu::Texture,
    view_a: wgpu::TextureView, view_b: wgpu::TextureView,
    result_is_a: bool,
    read_buf: wgpu::Buffer, read_bpr: usize,
    pixel_read_buf: wgpu::Buffer,
    w: usize, h: usize,
    /// 以原图层索引 `li` 为槽位键，图层顺序里插入/合并剪贴组不会错位缓存。
    slots: Vec<Option<Slot>>,
    clip_slots: Vec<ClipSlot>,
    native_id: Option<egui::TextureId>,
    pub upload_count: u64,
    pub clip_upload_count: u64,
}

fn mk_full_tex(device: &wgpu::Device, w: usize, h: usize, label: &str) -> (wgpu::Texture, wgpu::TextureView) {
    let t = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label), size: wgpu::Extent3d { width: w as u32, height: h as u32, depth_or_array_layers: 1 },
        mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let v = t.create_view(&wgpu::TextureViewDescriptor::default());
    (t, v)
}

fn mk_layer_tex(device: &wgpu::Device, w: usize, h: usize, label: &str) -> (wgpu::Texture, wgpu::TextureView) {
    let t = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label), size: wgpu::Extent3d { width: w.max(1) as u32, height: h.max(1) as u32, depth_or_array_layers: 1 },
        mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, view_formats: &[],
    });
    let v = t.create_view(&wgpu::TextureViewDescriptor::default());
    (t, v)
}

fn write_layer_rows(queue: &wgpu::Queue, tex: &wgpu::Texture, w: usize, h: usize, rgba: &[u8]) {
    if w == 0 || h == 0 || rgba.len() < w * h * 4 { return; }
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture: tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        &rgba[..w * h * 4],
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some((w * 4) as u32), rows_per_image: Some(h as u32) },
        wgpu::Extent3d { width: w as u32, height: h as u32, depth_or_array_layers: 1 },
    );
}

fn pack_params(mode: usize, alpha: f32, ox: i32, oy: i32, sw: usize, sh: usize, quantize: bool) -> [u8; 32] {
    let mut raw = [0u8; 32];
    raw[0..4].copy_from_slice(&(mode as u32).to_ne_bytes());
    raw[4..8].copy_from_slice(&alpha.to_ne_bytes());
    raw[8..12].copy_from_slice(&ox.to_ne_bytes());
    raw[12..16].copy_from_slice(&oy.to_ne_bytes());
    raw[16..20].copy_from_slice(&(sw as i32).to_ne_bytes());
    raw[20..24].copy_from_slice(&(sh as i32).to_ne_bytes());
    raw[24..28].copy_from_slice(&(quantize as u32).to_ne_bytes());
    raw
}

impl GpuCompositor {
    pub fn new(device: &wgpu::Device, w: usize, h: usize) -> Result<Self, String> {
        if w == 0 || h == 0 || w.max(h) as u32 > device.limits().max_texture_dimension_2d {
            return Err(format!("画布 {w}×{h} 超出 GPU 最大纹理边长 {}", device.limits().max_texture_dimension_2d));
        }
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pstouch_gpu_comp_shader"), source: wgpu::ShaderSource::Wgsl(GPU_COMP_WGSL.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pstouch_gpu_comp_pipeline"), layout: None,
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[] },
            fragment: Some(wgpu::FragmentState {
                module: &shader, entry_point: Some("fs_main"), compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Rgba8Unorm, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None, multisample: wgpu::MultisampleState::default(), multiview_mask: None, cache: None,
        });
        let (tex_a, view_a) = mk_full_tex(device, w, h, "pstouch_gpu_comp_a");
        let (tex_b, view_b) = mk_full_tex(device, w, h, "pstouch_gpu_comp_b");
        let read_bpr = (w * 4).div_ceil(256) * 256;
        let read_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pstouch_gpu_comp_read"), size: (read_bpr * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
        });
        Ok(Self {
            pipeline, tex_a, tex_b, view_a, view_b, result_is_a: true,
            pixel_read_buf: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pstouch_gpu_pixel_read"), size: 256,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
            }),
            read_buf, read_bpr, w, h, slots: Vec::new(), clip_slots: Vec::new(),
            native_id: None, upload_count: 0, clip_upload_count: 0,
        })
    }

    pub fn native_texture_id(&self) -> Option<egui::TextureId> { self.native_id }

    pub fn size(&self) -> (usize, usize) { (self.w, self.h) }

    pub fn release_native(&mut self, rs: &RenderState) {
        if let Some(id) = self.native_id.take() { rs.renderer.write().free_texture(&id); }
    }

    /// 用当前结果视图注册/更新原生 egui 纹理句柄（上屏零拷贝，不经过 CPU→GPU 重复上传）。
    pub fn sync_display_texture(&mut self, rs: &RenderState) {
        let view = if self.result_is_a { &self.view_a } else { &self.view_b };
        let mut r = rs.renderer.write();
        match self.native_id {
            Some(id) => r.update_egui_texture_from_wgpu_texture(&rs.device, view, wgpu::FilterMode::Linear, id),
            None => {
                let id = r.register_native_texture(&rs.device, view, wgpu::FilterMode::Linear);
                self.native_id = Some(id);
            }
        }
    }

    fn bind_slot_bgs(&self, device: &wgpu::Device, ubo: &wgpu::Buffer, src_view: &wgpu::TextureView) -> [wgpu::BindGroup; 2] {
        let bgl = self.pipeline.get_bind_group_layout(0);
        let mk = |base_view: &wgpu::TextureView| device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pstouch_gpu_slot_bg"), layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ubo.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(base_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(src_view) },
            ],
        });
        [mk(&self.view_a), mk(&self.view_b)]
    }

    /// 只执行 GPU 合成与上屏纹理同步，不做 134MB 级全图回读（供主界面高频显示路径）。
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layers: &[Layer],
        ops: &[FlatOp],
    ) -> Result<RenderStats, String> {
        self.slots.resize_with(layers.len(), || None);
        self.slots.truncate(layers.len());

        struct Pass { bgs: [wgpu::BindGroup; 2] }
        let mut passes: Vec<Pass> = Vec::with_capacity(ops.len());
        let mut clip_idx = 0usize;
        let t_up = std::time::Instant::now();

        for op in ops {
            if op.mode >= SUPPORTED_MODES { return Err(format!("GPU 不支持混合模式 {}", op.mode)); }
            match &op.kind {
                FlatKind::Layer(li) => {
                    let l = &layers[*li];
                    let pure_packed = l.baked.is_none() && l.strokes.is_empty() && !(l.fx_enabled && !l.fx.is_empty());
                    let pk = if pure_packed { l.packed.as_ref() } else { None };
                    let hit = if let Some(slot) = self.slots.get(*li).and_then(|s| s.as_ref()) {
                        let ptr_ok = match (&slot.cached_packed, pk) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            _ => false,
                        };
                        ptr_ok && slot.gw > 0 && slot.gh > 0
                    } else { false };

                    if !hit {
                        let (rgba, gx, gy, gw, gh) = layer_upload_pixels(l, self.w, self.h);
                        let (gx, gy, gw, gh) = if gw == 0 || gh == 0 { (0, 0, 0, 0) } else { (gx, gy, gw, gh) };
                        let (tw, th) = (gw.max(1), gh.max(1));
                        let existing = self.slots[*li].as_ref();
                        if let Some(s) = existing.filter(|s| s.tex_w >= tw && s.tex_h >= th) {
                            write_layer_rows(queue, &s.tex, gw, gh, &rgba);
                            let ns = Slot { tex: s.tex.clone(), tex_w: s.tex_w, tex_h: s.tex_h, gx, gy, gw, gh,
                                ubo: s.ubo.clone(), bgs: s.bgs.clone(), cached_packed: pk.cloned() };
                            queue.write_buffer(&ns.ubo, 0, &pack_params(op.mode, op.alpha, gx, gy, gw, gh, op.quantize_alpha));
                            self.slots[*li] = Some(ns);
                        } else {
                            let (tex, view) = mk_layer_tex(device, tw, th, "pstouch_gpu_layer_src");
                            write_layer_rows(queue, &tex, gw, gh, &rgba);
                            let ubo = device.create_buffer(&wgpu::BufferDescriptor {
                                label: Some("pstouch_gpu_slot_ubo"), size: 32,
                                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
                            });
                            queue.write_buffer(&ubo, 0, &pack_params(op.mode, op.alpha, gx, gy, gw, gh, op.quantize_alpha));
                            let bgs = self.bind_slot_bgs(device, &ubo, &view);
                            self.slots[*li] = Some(Slot { tex, tex_w: tw, tex_h: th, gx, gy, gw, gh, ubo, bgs, cached_packed: pk.cloned() });
                        }
                        self.upload_count += 1;
                    } else {
                        let s = self.slots[*li].as_ref().unwrap();
                        queue.write_buffer(&s.ubo, 0, &pack_params(op.mode, op.alpha, s.gx, s.gy, s.gw, s.gh, op.quantize_alpha));
                    }
                    let s = self.slots[*li].as_ref().unwrap();
                    passes.push(Pass { bgs: s.bgs.clone() });
                }
                FlatKind::ClipGroup { x0, y0, w, h, rgba } => {
                    if *w == 0 || *h == 0 { continue; }
                    // 精确逐字节比对剪贴组像素：内容不变只更新 ubo，不新建纹理也不重传；
                    // 纹理容量足够时原地复用 view/ubo/bind_group，像素变化才 write_texture。
                    let reuse = self.clip_slots.get(clip_idx).map_or(false, |s| s.tex_w >= *w && s.tex_h >= *h);
                    if reuse {
                        let s = &mut self.clip_slots[clip_idx];
                        if s.cached_rgba != *rgba {
                            write_layer_rows(queue, &s.tex, *w, *h, rgba);
                            s.cached_rgba.clear();
                            s.cached_rgba.extend_from_slice(rgba);
                            self.clip_upload_count += 1;
                        }
                        queue.write_buffer(&s.ubo, 0, &pack_params(op.mode, op.alpha, *x0, *y0, *w, *h, op.quantize_alpha));
                        passes.push(Pass { bgs: s.bgs.clone() });
                    } else {
                        let (tex, view) = mk_layer_tex(device, *w, *h, "pstouch_gpu_clip_src");
                        write_layer_rows(queue, &tex, *w, *h, rgba);
                        let ubo = device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("pstouch_gpu_clip_ubo"), size: 32,
                            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
                        });
                        queue.write_buffer(&ubo, 0, &pack_params(op.mode, op.alpha, *x0, *y0, *w, *h, op.quantize_alpha));
                        let bgs = self.bind_slot_bgs(device, &ubo, &view);
                        self.clip_slots.push(ClipSlot { tex, tex_w: *w, tex_h: *h, ubo, bgs, cached_rgba: rgba.clone() });
                        passes.push(Pass { bgs: self.clip_slots[clip_idx].bgs.clone() });
                        self.clip_upload_count += 1;
                    }
                    clip_idx += 1;
                }
            }
        }
        self.clip_slots.truncate(clip_idx);
        let upload_ms = t_up.elapsed().as_secs_f64() * 1000.0;

        let t_sub = std::time::Instant::now();
        let err_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("pstouch_gpu_comp_enc") });
        {
            let _pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pstouch_gpu_clear_a"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view_a, resolve_target: None, depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
            });
        }
        let mut cur_is_a = true;
        for p in &passes {
            let target_view = if cur_is_a { &self.view_b } else { &self.view_a };
            let bg_idx = if cur_is_a { 0 } else { 1 };
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pstouch_gpu_blend_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target_view, resolve_target: None, depth_slice: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
                });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &p.bgs[bg_idx], &[]);
                pass.draw(0..3, 0..1);
            }
            cur_is_a = !cur_is_a;
        }
        queue.submit(Some(enc.finish()));
        if let Some(err) = pollster::block_on(err_scope.pop()) {
            return Err(format!("GPU 校验错误：{err}"));
        }
        self.result_is_a = cur_is_a;
        let submit_ms = t_sub.elapsed().as_secs_f64() * 1000.0;
        Ok(RenderStats { upload_ms, submit_ms })
    }

    /// 按需回读当前 GPU 结果纹理（仅首次开启同图比对或测试使用；正常显示/改透明度绝不调用）。
    pub fn readback_current(&self, device: &wgpu::Device, queue: &wgpu::Queue) -> Result<Vec<u8>, String> {
        let err_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let result_tex = if self.result_is_a { &self.tex_a } else { &self.tex_b };
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("pstouch_gpu_read_enc") });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: result_tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &self.read_buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(self.read_bpr as u32), rows_per_image: Some(self.h as u32) } },
            wgpu::Extent3d { width: self.w as u32, height: self.h as u32, depth_or_array_layers: 1 },
        );
        queue.submit(Some(enc.finish()));

        let (tx, rx) = std::sync::mpsc::channel();
        self.read_buf.slice(..).map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(std::time::Duration::from_millis(100)) });
            match rx.try_recv() {
                Ok(Ok(())) => break,
                Ok(Err(e)) => { self.read_buf.unmap(); return Err(format!("GPU 回读失败：{e}")); }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if std::time::Instant::now() > deadline {
                        self.read_buf.unmap();
                        return Err("GPU 回读超时（>10s）".into());
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err("GPU 回读通道断开".into());
                }
            }
        }
        let mut out = vec![0u8; self.w * self.h * 4];
        {
            let mapped = self.read_buf.slice(..).get_mapped_range().map_err(|e| {
                let _ = self.read_buf.unmap();
                format!("GPU mapped_range 失败：{e}")
            })?;
            for y in 0..self.h {
                out[y * self.w * 4..(y + 1) * self.w * 4].copy_from_slice(&mapped[y * self.read_bpr..y * self.read_bpr + self.w * 4]);
            }
        }
        self.read_buf.unmap();
        if let Some(err) = pollster::block_on(err_scope.pop()) {
            return Err(format!("GPU 回读校验错误：{err}"));
        }
        Ok(out)
    }

    /// 只回读画布内单个像素（256B 对齐读缓冲），供吸管按住拖动时实时取色。
    pub fn readback_pixel(&self, device: &wgpu::Device, queue: &wgpu::Queue, x: usize, y: usize) -> Result<[u8; 4], String> {
        if x >= self.w || y >= self.h { return Err("取色坐标越界".into()); }
        let result_tex = if self.result_is_a { &self.tex_a } else { &self.tex_b };
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("pstouch_gpu_px_enc") });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: result_tex, mip_level: 0, origin: wgpu::Origin3d { x: x as u32, y: y as u32, z: 0 }, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &self.pixel_read_buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(1) } },
            wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        );
        queue.submit(Some(enc.finish()));
        let (tx, rx) = std::sync::mpsc::channel();
        self.pixel_read_buf.slice(..).map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(std::time::Duration::from_millis(20)) });
            match rx.try_recv() {
                Ok(Ok(())) => break,
                Ok(Err(e)) => { self.pixel_read_buf.unmap(); return Err(format!("单像素回读失败：{e}")); }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if std::time::Instant::now() > deadline { self.pixel_read_buf.unmap(); return Err("单像素回读超时".into()); }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { return Err("单像素回读通道断开".into()); }
            }
        }
        let mut out = [0u8; 4];
        {
            let mapped = self.pixel_read_buf.slice(..).get_mapped_range().map_err(|e| {
                let _ = self.pixel_read_buf.unmap();
                format!("单像素映射失败：{e}")
            })?;
            out.copy_from_slice(&mapped[..4]);
        }
        self.pixel_read_buf.unmap();
        Ok(out)
    }

    /// 回读画布内 `[x0, x1) × [y0, y1)` 的小块区域（紧排 RGBA），供吸管放大镜 11×11 邻域显示。
    pub fn readback_region(&self, device: &wgpu::Device, queue: &wgpu::Queue, x0: usize, y0: usize, rw: usize, rh: usize) -> Result<Vec<u8>, String> {
        if rw == 0 || rh == 0 || x0 + rw > self.w || y0 + rh > self.h { return Err("区域回读越界".into()); }
        let bpr = (rw * 4).div_ceil(256) * 256;
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pstouch_gpu_patch_read"), size: (bpr * rh) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
        });
        let result_tex = if self.result_is_a { &self.tex_a } else { &self.tex_b };
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("pstouch_gpu_reg_enc") });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: result_tex, mip_level: 0, origin: wgpu::Origin3d { x: x0 as u32, y: y0 as u32, z: 0 }, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(bpr as u32), rows_per_image: Some(rh as u32) } },
            wgpu::Extent3d { width: rw as u32, height: rh as u32, depth_or_array_layers: 1 },
        );
        queue.submit(Some(enc.finish()));
        let (tx, rx) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(std::time::Duration::from_millis(20)) });
            match rx.try_recv() {
                Ok(Ok(())) => break,
                Ok(Err(e)) => { buf.unmap(); return Err(format!("区域回读失败：{e}")); }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if std::time::Instant::now() > deadline { buf.unmap(); return Err("区域回读超时".into()); }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { return Err("区域回读通道断开".into()); }
            }
        }
        let mut out = vec![0u8; rw * rh * 4];
        {
            let mapped = buf.slice(..).get_mapped_range().map_err(|e| { let _ = buf.unmap(); format!("区域映射失败：{e}") })?;
            for y in 0..rh {
                out[y * rw * 4..(y + 1) * rw * 4].copy_from_slice(&mapped[y * bpr..y * bpr + rw * 4]);
            }
        }
        buf.unmap();
        Ok(out)
    }

    #[cfg(test)]
    pub fn render_and_readback(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layers: &[Layer],
        ops: &[FlatOp],
    ) -> Result<Vec<u8>, String> {
        self.render(device, queue, layers, ops)?;
        self.readback_current(device, queue)
    }
}

const GPU_COMP_WGSL: &str = r#"
struct Params { mode: u32, layer_alpha: f32, ox: i32, oy: i32, sw: i32, sh: i32, quantize: u32, pad1: u32 };
@group(0) @binding(0) var<uniform> u: Params;
@group(0) @binding(1) var base_tex: texture_2d<f32>;
@group(0) @binding(2) var src_tex: texture_2d<f32>;

struct VOut { @builtin(position) pos: vec4<f32> };

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VOut {
    var p = array<vec2<f32>, 3>(vec2<f32>(-1.0, -3.0), vec2<f32>(-1.0, 1.0), vec2<f32>(3.0, 1.0));
    var out: VOut;
    out.pos = vec4<f32>(p[vi], 0.0, 1.0);
    return out;
}

fn bc(m: u32, cb0: f32, cs0: f32) -> f32 {
    let cb = clamp(cb0, 0.0, 1.0);
    let cs = clamp(cs0, 0.0, 1.0);
    switch m {
        case 1u: { return min(cb, cs); }
        case 2u: { return cb * cs; }
        case 3u: { return max(cb, cs); }
        case 4u: { return cb + cs - cb * cs; }
        case 5u: { return min(cb + cs, 1.0); }
        case 6u: {
            if cb <= 0.5 { return 2.0 * cb * cs; }
            return 1.0 - 2.0 * (1.0 - cb) * (1.0 - cs);
        }
        case 7u: { return abs(cb - cs); }
        case 8u: { return max(cb - cs, 0.0); }
        default: { return cs; }
    }
}

@fragment
fn fs_main(in: VOut) -> @location(0) vec4<f32> {
    let xy = vec2<i32>(i32(in.pos.x), i32(in.pos.y));
    let dst = textureLoad(base_tex, xy, 0);
    let lx = xy.x - u.ox;
    let ly = xy.y - u.oy;
    if lx < 0 || ly < 0 || lx >= u.sw || ly >= u.sh {
        return dst;
    }
    let src = textureLoad(src_tex, vec2<i32>(lx, ly), 0);
    var sa = src.a * u.layer_alpha;
    if u.quantize != 0u {
        sa = floor(src.a * u.layer_alpha * 255.0 + 0.5) / 255.0;
    }
    let da = dst.a;
    let oa = sa + da * (1.0 - sa);
    if sa <= 0.0 || oa <= 0.0 { return dst; }
    let cb = dst.rgb;
    let cs = src.rgb;
    let b = vec3<f32>(bc(u.mode, cb.r, cs.r), bc(u.mode, cb.g, cs.g), bc(u.mode, cb.b, cs.b));
    let co = ((1.0 - da) * sa * cs + sa * da * b + (1.0 - sa) * da * cb) / oa;
    return vec4<f32>(clamp(co, vec3<f32>(0.0), vec3<f32>(1.0)), oa);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pstouch::{doc_h, doc_w, set_doc_size, ExtBuf, Layer, PSTouchApp, DOC_SIZE_TEST_LOCK};
    use std::sync::Arc;

    fn mk_packed(id: u32, x0: i32, y0: i32, w: usize, h: usize, seed: u32) -> Layer {
        let mut l = Layer::new(id);
        let mut data = vec![0u8; w * h * 4];
        for (k, px) in data.chunks_exact_mut(4).enumerate() {
            let a = match (k as u32 + seed) % 7 { 0 => 0, 1 => 64, 2 => 128, 3 => 200, _ => 255 };
            px[0] = ((k * 13 + seed as usize * 7) % 256) as u8;
            px[1] = ((k * 29 + seed as usize * 3) % 256) as u8;
            px[2] = ((k * 47 + seed as usize * 11) % 256) as u8;
            px[3] = a;
        }
        l.packed = Some(Arc::new(ExtBuf { x0, y0, w, h, data }));
        l
    }

    fn rich_layers() -> Vec<Layer> {
        let mut ls = Vec::new();
        ls.push(mk_packed(1, 0, 0, 131, 97, 1)); // 背景
        let mut l1 = mk_packed(2, -30, 5, 120, 70, 2); l1.alpha = 0.72; l1.blend = 2; ls.push(l1); // Multiply 半透明
        let mut g = tracedraw_io::psd::GroupTag { id: 1, name: "穿透组".into(), visible: true, pass_through: true, blend: 0, opacity: 255, open: true };
        let mut l2 = mk_packed(3, 20, 15, 70, 50, 3); l2.alpha = 0.8; l2.group_path = vec![g.clone()]; ls.push(l2); // 非隔离组
        // 剪贴组 A：基底（有 alpha 变化）+ 2 个剪贴层（Multiply / 不同混合）
        let mut b1 = mk_packed(4, 35, 20, 45, 38, 4); b1.alpha = 0.85; b1.blend = 6; ls.push(b1); // Overlay 基底
        let mut c1 = mk_packed(5, 10, 10, 90, 60, 5); c1.clipped = true; c1.blend = 2; c1.alpha = 0.7; ls.push(c1);
        let mut c2 = mk_packed(6, 40, 18, 50, 30, 6); c2.clipped = true; c2.blend = 4; ls.push(c2); // Screen 剪贴层（在 CPU 预合成支持）
        // 隐藏基底 + 上方剪贴层（应被 Suppressed）
        let mut hb = mk_packed(7, 0, 60, 50, 30, 7); hb.visible = false; ls.push(hb);
        let mut hc = mk_packed(8, 0, 60, 50, 30, 8); hc.clipped = true; ls.push(hc);
        // 无基底直接出现的剪贴层（State::None -> 普通绘制）
        let mut nb = mk_packed(9, 80, 5, 30, 25, 9); nb.clipped = true; nb.alpha = 0.6; ls.push(nb);
        let mut t = mk_packed(10, 50, 40, 40, 25, 10); t.alpha = 0.9; ls.push(t); // index 9 可作为 text_skip
        g.id = 2; let _ = g;
        ls
    }

    #[test]
    fn flatten_matches_cpu_lazy_composite_byte_for_byte_with_clips_groups_and_skip() {
        let _guard = DOC_SIZE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = (doc_w(), doc_h());
        set_doc_size(131, 97);
        let layers = rich_layers();
        for skip in [None, Some(0usize), Some(3usize), Some(9usize)] {
            let mut app = PSTouchApp::new();
            app.layers = layers.clone();
            app.text_edit_layer = skip;
            let expected = app.compute_lazy_composite();
            let ops = flatten_cpu_stack(&layers, 131, 97, skip).expect("该场景扁平化应受支持");
            let got = apply_flat_ops_cpu(&ops, &layers, 131, 97);
            let diffs = got.iter().zip(&expected).filter(|(a, b)| a != b).count();
            assert_eq!(diffs, 0, "skip={skip:?} 扁平化后 CPU 执行与原 lazy 合成应 0 字节差异");
        }
        // 不支持特性返回 Err
        let mut adj = rich_layers();
        adj[2].adjust = Some(psd_composite::adjustments::AdjustmentLayerData {
            spec: psd_composite::adjustments::AdjustmentSpec::Invert,
            mask: Vec::new(),
        });
        assert!(flatten_cpu_stack(&adj, 131, 97, None).is_err(), "调整层应拒绝 GPU 扁平化并回退 CPU");
        let mut iso = rich_layers();
        iso[2].group_path[0].pass_through = false;
        assert!(flatten_cpu_stack(&iso, 131, 97, None).is_err(), "隔离组应拒绝");
        set_doc_size(prev.0, prev.1);
    }

    fn try_gl_device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::GL;
        let inst = wgpu::Instance::new(desc);
        let mut adapters = pollster::block_on(inst.enumerate_adapters(wgpu::Backends::GL));
        let ad = adapters.pop()?;
        let (d, q) = pollster::block_on(ad.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        Some((d, q))
    }

    #[test]
    fn gpu_gl_pipeline_matches_cpu_and_packed_cache_reuploads_only_changed_layer() {
        let _guard = DOC_SIZE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((device, queue)) = try_gl_device() else {
            eprintln!("无头 GL 适配器不可用，跳过 GPU 实机管线测试");
            return;
        };
        let prev = (doc_w(), doc_h());
        set_doc_size(131, 97);
        let mut layers = rich_layers();
        let mut app = PSTouchApp::new();
        app.layers = layers.clone();
        let cpu_ref = app.compute_lazy_composite();
        let ops = flatten_cpu_stack(&layers, 131, 97, None).unwrap();

        let mut comp = GpuCompositor::new(&device, 131, 97).expect("创建 GPU 合成器");
        let gpu_out = comp.render_and_readback(&device, &queue, &layers, &ops).expect("GPU 合成与回读");
        let max_diff = gpu_out.iter().zip(&cpu_ref).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap_or(0);
        println!("GPU_GL_TEST 首次合成最大通道误差 max_diff={max_diff}/255 uploads={}", comp.upload_count);
        assert!(max_diff <= 1, "GPU 合成结果与 CPU 最大误差 {max_diff} 超过 1/255");

        // 第二次渲染仅改第 0 层 opacity：纯 packed 层缓存应命中，upload_count 不变
        let uploads_after_first = comp.upload_count;
        layers[0].alpha = 0.42;
        app.layers = layers.clone();
        let cpu_after_alpha = app.compute_lazy_composite();
        let ops2 = flatten_cpu_stack(&layers, 131, 97, None).unwrap();
        let out2 = comp.render_and_readback(&device, &queue, &layers, &ops2).unwrap();
        assert_eq!(comp.upload_count, uploads_after_first, "只改不透明度不应重传任何纯 packed 图层纹理");
        let max_diff2 = out2.iter().zip(&cpu_after_alpha).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap_or(0);
        assert!(max_diff2 <= 1, "改不透明度后 GPU 与 CPU 误差 {max_diff2}");

        // 替换其中一层 packed Arc（模拟像素修改）：只应重传该层（upload_count +1）
        layers[1] = mk_packed(44, -30, 5, 120, 70, 99);
        layers[1].alpha = 0.72; layers[1].blend = 2;
        app.layers = layers.clone();
        let cpu_after_px = app.compute_lazy_composite();
        let ops3 = flatten_cpu_stack(&layers, 131, 97, None).unwrap();
        let out3 = comp.render_and_readback(&device, &queue, &layers, &ops3).unwrap();
        assert_eq!(comp.upload_count, uploads_after_first + 1, "单层 packed 更换后只应重传 1 张图层纹理（其余含基底缓存）");
        let max_diff3 = out3.iter().zip(&cpu_after_px).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap_or(0);
        println!("GPU_GL_TEST 第三次最大通道误差 max_diff={max_diff3}/255");
        assert!(max_diff3 <= 1, "更换像素后 GPU 与 CPU 误差 {max_diff3}");
        // 相同输入重复提交：普通层与剪贴组纹理都必须缓存命中，upload_count / clip_upload_count 均不再增加
        let up_l0 = comp.upload_count;
        let up_c0 = comp.clip_upload_count;
        comp.render(&device, &queue, &layers, &ops3).unwrap();
        assert_eq!(comp.upload_count, up_l0, "未改图层不应重传普通层纹理");
        assert_eq!(comp.clip_upload_count, up_c0, "剪贴组像素未变不应重传剪贴组纹理");
        // 再改剪贴组基底像素：剪贴组每次现场重算，绝不读旧缓存
        layers[3] = mk_packed(45, 35, 20, 45, 38, 123);
        layers[3].alpha = 0.85; layers[3].blend = 6;
        let ops4 = flatten_cpu_stack(&layers, 131, 97, None).unwrap();
        let out4 = comp.render_and_readback(&device, &queue, &layers, &ops4).unwrap();
        app.layers = layers.clone();
        let cpu4 = app.compute_lazy_composite();
        let max_diff4 = out4.iter().zip(&cpu4).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap_or(0);
        assert!(max_diff4 <= 1, "更换剪贴基底后 GPU 不得使用旧像素，max_diff={max_diff4}");
        assert!(comp.clip_upload_count > up_c0, "剪贴基底变化后对应剪贴组纹理必须重传");
        set_doc_size(prev.0, prev.1);
    }

    #[test]
    fn app_manual_gpu_toggle_verifies_falls_back_recovers_and_releases_native() {
        let _guard = DOC_SIZE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((device, queue)) = try_gl_device() else { return; };
        // try_gl_device 只给了 device/queue，这里单独拿完整 instance/adapter 构造 RenderState
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::GL;
        let inst = wgpu::Instance::new(desc);
        let ad = pollster::block_on(inst.enumerate_adapters(wgpu::Backends::GL)).pop().unwrap();
        let _ = (device, queue); // 使用下方独立请求的 RenderState 设备保持一致
        let (d, q) = pollster::block_on(ad.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
        let renderer = eframe::egui_wgpu::Renderer::new(&d, wgpu::TextureFormat::Rgba8Unorm, eframe::egui_wgpu::RendererOptions::default());
        let rs = eframe::egui_wgpu::RenderState {
            adapter: ad, available_adapters: Vec::new(), instance: inst, device: d, queue: q,
            target_format: wgpu::TextureFormat::Rgba8Unorm,
            renderer: std::sync::Arc::new(eframe::egui::epaint::mutex::RwLock::new(renderer)),
            surface_config: eframe::egui_wgpu::SurfaceConfig::LOW_LATENCY,
        };

        let prev = (doc_w(), doc_h());
        set_doc_size(131, 97);
        let ctx = eframe::egui::Context::default();
        let mut app = PSTouchApp::new();
        app.layers = rich_layers();
        app.set_wgpu_render_state(Some(rs));
        assert!(!app.gpu_comp_enabled, "默认必须关闭");
        app.mark_dirty();
        app.rebuild_doc(&ctx);
        assert!(app.doc_tex.is_some() && !app.doc_dirty);

        app.op_toggle_gpu_composite();
        assert!(app.gpu_comp_enabled && app.gpu_comp_frame_ok, "自检误差≤1时应开启成功：{}", app.gpu_comp_info);
        let gpu_tex_id = app.gpu_comp.as_ref().and_then(|c| c.native_texture_id()).expect("原生上屏纹理已注册");
        let cpu_ref1 = app.compute_full_composite_now();
        assert!(app.gpu_doc_stale, "GPU 上屏后 doc_buf 标记为待同步，不做每帧回读");
        let gpu_px1 = app.gpu_comp.as_ref().unwrap().readback_current(&app.wgpu_state.as_ref().unwrap().device, &app.wgpu_state.as_ref().unwrap().queue).unwrap();
        let diff1 = gpu_px1.iter().zip(&cpu_ref1).map(|(a,b)| (*a as i32-*b as i32).abs()).max().unwrap_or(0);
        assert!(diff1 <= 1);
        // 吸管单像素与放大镜局部邻域回读必须与全图回读逐字节一致
        let px1 = app.gpu_comp.as_ref().unwrap().readback_pixel(&app.wgpu_state.as_ref().unwrap().device, &app.wgpu_state.as_ref().unwrap().queue, 10, 11).unwrap();
        let off = (11 * 131 + 10) * 4;
        assert_eq!(px1.as_slice(), &gpu_px1[off..off + 4]);
        let reg = app.gpu_comp.as_ref().unwrap().readback_region(&app.wgpu_state.as_ref().unwrap().device, &app.wgpu_state.as_ref().unwrap().queue, 8, 9, 11, 7).unwrap();
        for yy in 0..7 { assert_eq!(&reg[yy * 44..(yy + 1) * 44], &gpu_px1[((9 + yy) * 131 + 8) * 4..((9 + yy) * 131 + 19) * 4]); }

        // 改纯 packed 层不透明度 → GPU 正式重建且不重传缓存层纹理
        let up0 = app.gpu_comp.as_ref().unwrap().upload_count;
        app.layers[0].alpha = 0.4;
        app.mark_composite_dirty();
        app.rebuild_doc(&ctx);
        assert!(app.gpu_comp_enabled && app.gpu_comp_frame_ok && !app.doc_dirty);
        assert_eq!(app.gpu_comp.as_ref().unwrap().upload_count, up0, "不透明度改变不应重传 packed 纹理");
        let cpu_ref2 = app.compute_full_composite_now();
        assert!(app.gpu_doc_stale, "改透明度走 GPU 后仍保持无回读提交");
        let gpu_px2 = app.gpu_comp.as_ref().unwrap().readback_current(&app.wgpu_state.as_ref().unwrap().device, &app.wgpu_state.as_ref().unwrap().queue).unwrap();
        let diff2 = gpu_px2.iter().zip(&cpu_ref2).map(|(a,b)| (*a as i32-*b as i32).abs()).max().unwrap_or(0);
        assert!(diff2 <= 1, "改透明度后 GPU 结果与 CPU 误差 {diff2}");

        // 切成未支持的混合模式 ColorDodge(12) → 当次自动走 CPU，开关保持开启，画面与 CPU 逐字节一致
        app.layers[2].blend = 12;
        app.mark_composite_dirty();
        app.rebuild_doc(&ctx);
        assert!(app.gpu_comp_enabled, "临时不支持特性不应关掉用户手动开关");
        assert!(!app.gpu_comp_frame_ok, "回退 CPU 时不得继续展示旧 GPU 纹理");
        assert!(!app.doc_dirty);
        let cpu_ref3 = app.compute_full_composite_now();
        assert!(!app.gpu_doc_stale, "回退 CPU 后 doc_buf 已同步");
        assert_eq!(app.doc_buf, cpu_ref3, "回退 CPU 时正式 doc_buf 必须与 CPU 合成逐字节一致");
        let doc_tex_id_before_gpu = app.doc_tex.as_ref().unwrap().id();

        // 切回支持的 Normal → 自动恢复 GPU
        app.layers[2].blend = 0;
        app.mark_composite_dirty();
        app.rebuild_doc(&ctx);
        assert!(app.gpu_comp_frame_ok && app.gpu_comp_enabled);
        assert_eq!(app.gpu_comp.as_ref().and_then(|c| c.native_texture_id()), Some(gpu_tex_id), "恢复 GPU 时复用已注册原生纹理句柄");

        // 导出 PSD/PSDX 与手动开关无冲突（图层像素/属性不被 GPU 路径改写）
        assert!(app.build_export(super::super::ExportFormat::Psdx).is_some());

        // 关闭开关 → 释放原生纹理与 GPU 合成器，下一帧 CPU 重建正式 doc_tex
        app.op_toggle_gpu_composite();
        assert!(!app.gpu_comp_enabled && app.gpu_comp.is_none() && !app.gpu_comp_frame_ok);
        assert!(app.doc_dirty, "关闭后标脏以便重建 CPU doc_tex");
        app.rebuild_doc(&ctx);
        assert!(!app.doc_dirty && app.doc_tex.is_some());
        assert_eq!(app.doc_tex.as_ref().unwrap().id(), doc_tex_id_before_gpu, "CPU 正式纹理句柄保持复用");
        set_doc_size(prev.0, prev.1);
    }

    #[test]
    fn flatten_skips_group_hidden_layers_even_when_layer_own_visible() {
        let mut g = tracedraw_io::psd::GroupTag {
            id: 9, name: "隐藏组".into(), visible: false,
            pass_through: true, blend: 0, opacity: 255,
            open: true,
        };
        let mut a = mk_packed(1, 0, 0, 40, 30, 3);
        a.group_path = vec![g.clone()];
        assert!(a.visible, "子层自身可见标记不应被组隐藏改写");
        let b = mk_packed(2, 0, 0, 40, 30, 5);
        let mut layers = vec![a, b];
        let ops = flatten_cpu_stack(&layers, 131, 97, None).unwrap();
        assert!(!ops.iter().any(|op| matches!(&op.kind, FlatKind::Layer(0))));
        assert!(ops.iter().any(|op| matches!(&op.kind, FlatKind::Layer(1))));
        for l in &mut layers {
            for t in &mut l.group_path {
                if t.id == 9 { t.visible = true; g.visible = true; }
            }
        }
        let ops2 = flatten_cpu_stack(&layers, 131, 97, None).unwrap();
        assert!(ops2.iter().any(|op| matches!(&op.kind, FlatKind::Layer(0))));
    }
}
