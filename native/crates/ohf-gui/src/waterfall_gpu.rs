//! GPU ring-buffer waterfall renderer (`wgpu` custom paint callback inside `egui`).
//!
//! Stores waterfall history in a single `R8Unorm` GPU texture (`n_bins x history_rows`, ~315 KB VRAM).
//! Each frame uploads ONLY newly arrived FFT rows via `queue.write_texture`, then maps dBFS -> RGB
//! in the fragment shader for zero-copy 60/120/144+ Hz scrolling and instant Ref/Range/Colormap updates.

use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use eframe::egui;
use eframe::egui_wgpu;
use eframe::wgpu;
use ohf_app::{AppState, ColormapKind, WATERFALL_BINS, WATERFALL_HISTORY_ROWS};

const WATERFALL_WGSL: &str = r#"
struct Uniforms {
    head_v: f32,
    visible_v: f32,
    ref_db: f32,
    dyn_range_db: f32,
    colormap_id: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var wf_tex: texture_2d<f32>;
@group(0) @binding(2) var wf_samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0, -1.0),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

fn colormap_classic_sdr(t: f32) -> vec3<f32> {
    let x = clamp(t, 0.0, 1.0);
    if (x < 0.22) {
        return mix(vec3<f32>(0.02, 0.04, 0.11), vec3<f32>(0.04, 0.15, 0.42), x / 0.22);
    } else if (x < 0.48) {
        return mix(vec3<f32>(0.04, 0.15, 0.42), vec3<f32>(0.02, 0.68, 0.80), (x - 0.22) / 0.26);
    } else if (x < 0.72) {
        return mix(vec3<f32>(0.02, 0.68, 0.80), vec3<f32>(0.96, 0.84, 0.14), (x - 0.48) / 0.24);
    } else if (x < 0.90) {
        return mix(vec3<f32>(0.96, 0.84, 0.14), vec3<f32>(0.98, 0.28, 0.08), (x - 0.72) / 0.18);
    } else {
        return mix(vec3<f32>(0.98, 0.28, 0.08), vec3<f32>(1.0, 1.0, 1.0), (x - 0.90) / 0.10);
    }
}

fn colormap_viridis(t: f32) -> vec3<f32> {
    let x = clamp(t, 0.0, 1.0);
    if (x < 0.33) {
        return mix(vec3<f32>(0.267, 0.005, 0.329), vec3<f32>(0.190, 0.407, 0.556), x / 0.33);
    } else if (x < 0.66) {
        return mix(vec3<f32>(0.190, 0.407, 0.556), vec3<f32>(0.208, 0.718, 0.472), (x - 0.33) / 0.33);
    } else {
        return mix(vec3<f32>(0.208, 0.718, 0.472), vec3<f32>(0.993, 0.906, 0.144), (x - 0.66) / 0.34);
    }
}

fn colormap_inferno(t: f32) -> vec3<f32> {
    let x = clamp(t, 0.0, 1.0);
    if (x < 0.28) {
        return mix(vec3<f32>(0.01, 0.01, 0.05), vec3<f32>(0.34, 0.06, 0.43), x / 0.28);
    } else if (x < 0.60) {
        return mix(vec3<f32>(0.34, 0.06, 0.43), vec3<f32>(0.85, 0.28, 0.16), (x - 0.28) / 0.32);
    } else if (x < 0.88) {
        return mix(vec3<f32>(0.85, 0.28, 0.16), vec3<f32>(0.99, 0.78, 0.18), (x - 0.60) / 0.28);
    } else {
        return mix(vec3<f32>(0.99, 0.78, 0.18), vec3<f32>(0.99, 1.00, 0.85), (x - 0.88) / 0.12);
    }
}

fn colormap_amber(t: f32) -> vec3<f32> {
    let x = clamp(t, 0.0, 1.0);
    return mix(vec3<f32>(0.03, 0.02, 0.01), vec3<f32>(1.0, 0.74, 0.18), pow(x, 0.9));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Newest row at the top (uv.y == 0), scrolling downward into history.
    let v = fract(u.head_v - in.uv.y * u.visible_v + 1.0);
    let r_norm = textureSample(wf_tex, wf_samp, vec2<f32>(in.uv.x, v)).r;
    // R8Unorm [0..1] encodes u8 [0..255] -> dBFS = -120.0 + 0.5 * (r_norm * 255.0)
    let dbfs = -120.0 + 127.5 * r_norm;
    let floor_db = u.ref_db - max(u.dyn_range_db, 10.0);
    let norm = clamp((dbfs - floor_db) / max(u.dyn_range_db, 10.0), 0.0, 1.0);

    var rgb: vec3<f32>;
    if (u.colormap_id == 1u) {
        rgb = colormap_viridis(norm);
    } else if (u.colormap_id == 2u) {
        rgb = colormap_inferno(norm);
    } else if (u.colormap_id == 3u) {
        rgb = colormap_amber(norm);
    } else {
        rgb = colormap_classic_sdr(norm);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct WaterfallUniforms {
    head_v: f32,
    visible_v: f32,
    ref_db: f32,
    dyn_range_db: f32,
    colormap_id: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

pub struct WaterfallGpuResources {
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buf: wgpu::Buffer,
    texture: wgpu::Texture,
    width: u32,
    height: u32,
    last_uploaded_total: u64,
}

impl WaterfallGpuResources {
    pub fn init(render_state: &egui_wgpu::RenderState) {
        let device = &render_state.device;
        let width = WATERFALL_BINS as u32;
        let height = WATERFALL_HISTORY_ROWS as u32;

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ohf-waterfall-ring"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let tex_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("ohf-waterfall-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ohf-waterfall-uniforms"),
            size: std::mem::size_of::<WaterfallUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ohf-waterfall-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ohf-waterfall-bg"),
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&tex_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ohf-waterfall-shader"),
            source: wgpu::ShaderSource::Wgsl(WATERFALL_WGSL.into()),
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ohf-waterfall-pipeline-layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("ohf-waterfall-pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: render_state.target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        render_state
            .renderer
            .write()
            .callback_resources
            .insert(Self {
                pipeline,
                bind_group,
                uniform_buf,
                texture,
                width,
                height,
                last_uploaded_total: 0,
            });
    }
}

pub struct WaterfallPaintCallback {
    pub state: Arc<Mutex<AppState>>,
    pub rect_height_px: f32,
}

impl egui_wgpu::CallbackTrait for WaterfallPaintCallback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(res) = callback_resources.get_mut::<WaterfallGpuResources>() else {
            return Vec::new();
        };
        let Ok(st) = self.state.lock() else {
            return Vec::new();
        };
        let wf = &st.waterfall;

        // Upload only new delta rows (typically 1..2 rows per VSync frame!)
        if wf.n_bins as u32 == res.width && wf.history_rows as u32 == res.height {
            let delta = wf.total_rows.saturating_sub(res.last_uploaded_total);
            if delta > 0 {
                let rows_to_upload = (delta as usize).min(wf.history_rows);
                // Walk backwards from most recent row to upload each changed row in place
                let start_row = (wf.write_row + wf.history_rows - rows_to_upload) % wf.history_rows;
                for i in 0..rows_to_upload {
                    let row_idx = (start_row + i) % wf.history_rows;
                    let slice = wf.row_slice(row_idx);
                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &res.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d {
                                x: 0,
                                y: row_idx as u32,
                                z: 0,
                            },
                            aspect: wgpu::TextureAspect::All,
                        },
                        slice,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(res.width),
                            rows_per_image: Some(1),
                        },
                        wgpu::Extent3d {
                            width: res.width,
                            height: 1,
                            depth_or_array_layers: 1,
                        },
                    );
                }
                res.last_uploaded_total = wf.total_rows;
            }
        }

        let head_row = if wf.write_row == 0 {
            wf.history_rows - 1
        } else {
            wf.write_row - 1
        };
        let head_v = (head_row as f32 + 0.5) / (res.height as f32);
        let visible_v = (self.rect_height_px.max(64.0) / (res.height as f32)).clamp(0.08, 1.0);
        let cmap_id = match st.config.colormap {
            ColormapKind::ClassicSdr => 0,
            ColormapKind::Viridis => 1,
            ColormapKind::Inferno => 2,
            ColormapKind::AmberMono => 3,
        };
        let uniforms = WaterfallUniforms {
            head_v,
            visible_v,
            ref_db: st.config.ref_level_db,
            dyn_range_db: st.config.dyn_range_db,
            colormap_id: cmap_id,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        queue.write_buffer(&res.uniform_buf, 0, bytemuck::bytes_of(&uniforms));
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        if let Some(res) = callback_resources.get::<WaterfallGpuResources>() {
            render_pass.set_pipeline(&res.pipeline);
            render_pass.set_bind_group(0, &res.bind_group, &[]);
            render_pass.draw(0..6, 0..1);
        }
    }
}
