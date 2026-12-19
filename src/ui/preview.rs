use crate::recorder::{PreviewFormat, PREVIEW_HEIGHT as H, PREVIEW_WIDTH as W};
use eframe::{egui, egui_wgpu};
use std::sync::Arc;

pub(super) struct Previews {
    gpu: Option<[Arc<VideoSurface>; 2]>,
    fallback: [Option<egui::TextureHandle>; 2],
    ready: [bool; 2],
}

impl Previews {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let gpu = cc.wgpu_render_state.as_ref().map(|state| {
            let pipeline = Arc::new(pipeline(&state.device, state.target_format));
            std::array::from_fn(|_| {
                Arc::new(VideoSurface::new(
                    &state.device,
                    state.queue.clone(),
                    pipeline.clone(),
                ))
            })
        });
        Self {
            gpu,
            fallback: Default::default(),
            ready: [false; 2],
        }
    }

    pub fn format(&self) -> PreviewFormat {
        if self.gpu.is_some() {
            PreviewFormat::Nv12
        } else {
            PreviewFormat::Rgba
        }
    }

    pub fn reset(&mut self) {
        self.ready = [false; 2];
    }

    pub fn upload(&mut self, index: usize, ctx: &egui::Context, bytes: &[u8]) {
        debug_assert_eq!(bytes.len(), self.format().frame_size());
        if let Some(surfaces) = &self.gpu {
            surfaces[index].upload(bytes);
        } else {
            let image = egui::ColorImage::from_rgba_premultiplied([W, H], bytes);
            if let Some(tex) = &mut self.fallback[index] {
                tex.set(image, egui::TextureOptions::LINEAR);
            } else {
                self.fallback[index] = Some(ctx.load_texture(
                    format!("preview_{index}"),
                    image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        self.ready[index] = true;
    }

    pub fn paint(&self, index: usize, painter: &egui::Painter, rect: egui::Rect) -> bool {
        if !self.ready[index] {
            return false;
        }
        if let Some(surfaces) = &self.gpu {
            painter.add(egui_wgpu::Callback::new_paint_callback(
                rect,
                Draw(surfaces[index].clone()),
            ));
        } else if let Some(tex) = &self.fallback[index] {
            painter.image(
                tex.id(),
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                egui::Color32::WHITE,
            );
        }
        true
    }
}

fn pipeline(device: &wgpu::Device, target: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::include_wgsl!("preview.wgsl"));
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("NV12 preview"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: "triangle",
            buffers: &[],
            compilation_options: Default::default(),
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: if target.is_srgb() { "linear" } else { "gamma" },
            targets: &[Some(target.into())],
            compilation_options: Default::default(),
        }),
        multiview: None,
        cache: None,
    })
}

struct VideoSurface {
    queue: Arc<wgpu::Queue>,
    pipeline: Arc<wgpu::RenderPipeline>,
    planes: [wgpu::Texture; 2],
    bindings: wgpu::BindGroup,
}

impl VideoSurface {
    fn new(
        device: &wgpu::Device,
        queue: Arc<wgpu::Queue>,
        pipeline: Arc<wgpu::RenderPipeline>,
    ) -> Self {
        let make_plane = |format, divisor| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Preview plane"),
                size: wgpu::Extent3d {
                    width: W as u32 / divisor,
                    height: H as u32 / divisor,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let planes = [
            make_plane(wgpu::TextureFormat::R8Unorm, 1),
            make_plane(wgpu::TextureFormat::Rg8Unorm, 2),
        ];
        let views = planes
            .each_ref()
            .map(|plane| plane.create_view(&Default::default()));
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Preview Y and UV"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        Self {
            queue,
            pipeline,
            planes,
            bindings,
        }
    }

    fn upload(&self, bytes: &[u8]) {
        let (y, uv) = bytes.split_at(W * H);
        // UV has half the width and two bytes per texel, so both rows have the same stride.
        for (plane, data) in self.planes.iter().zip([y, uv]) {
            self.queue.write_texture(
                plane.as_image_copy(),
                data,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(W as u32),
                    rows_per_image: None,
                },
                plane.size(),
            );
        }
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bindings, &[]);
        pass.draw(0..3, 0..1);
    }
}

struct Draw(Arc<VideoSurface>);

impl egui_wgpu::CallbackTrait for Draw {
    fn paint(
        &self,
        _: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        _: &egui_wgpu::CallbackResources,
    ) {
        self.0.draw(pass);
    }
}

// Ignore startup fluctuations. Restore full cadence only after sustained recovery.
#[derive(Default)]
pub(super) struct LoadGuard {
    pub throttled: bool,
    since: Option<std::time::Instant>,
}

impl LoadGuard {
    pub fn update(&mut self, lagging: bool, now: std::time::Instant) {
        if lagging == self.throttled {
            self.since = None;
            return;
        }
        let since = self.since.get_or_insert(now);
        let seconds = if lagging { 2 } else { 5 };
        if now.duration_since(*since).as_secs() >= seconds {
            self.throttled = lagging;
            self.since = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn throttle_requires_sustained_lag_and_recovery() {
        let mut guard = LoadGuard::default();
        let t = Instant::now();
        let mut update = |seconds, lag, expected| {
            guard.update(lag, t + Duration::from_secs(seconds));
            assert_eq!(guard.throttled, expected);
        };
        update(0, true, false);
        update(1, false, false);
        update(2, true, false);
        update(4, true, true);
        update(5, false, true);
        update(9, false, true);
        update(10, false, false);
    }

    #[tokio::test]
    async fn nv12_gpu_readback() {
        let instance = wgpu::Instance::default();
        let Some(adapter) = instance.request_adapter(&Default::default()).await else {
            eprintln!("No GPU adapter available for preview readback");
            return;
        };
        eprintln!("Preview test adapter: {:?}", adapter.get_info());
        let (device, queue) = adapter
            .request_device(&Default::default(), None)
            .await
            .unwrap();
        let queue = Arc::new(queue);
        // Black, white, red, blue quadrants catch flipped UVs and incorrect range.
        let mut frame = vec![0; PreviewFormat::Nv12.frame_size()];
        for y in 0..H {
            for x in 0..W {
                let index = usize::from(x >= W / 2) + 2 * usize::from(y >= H / 2);
                frame[y * W + x] = [16, 235, 81, 41][index];
                if x % 2 == 0 && y % 2 == 0 {
                    let offset = W * H + y / 2 * W + x;
                    frame[offset..offset + 2]
                        .copy_from_slice(&[[128, 128], [128, 128], [90, 240], [240, 110]][index]);
                }
            }
        }
        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let surface =
                VideoSurface::new(&device, queue.clone(), Arc::new(pipeline(&device, format)));
            surface.upload(&frame);
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                format,
                size: wgpu::Extent3d {
                    width: 2,
                    height: 2,
                    depth_or_array_layers: 1,
                },
                dimension: wgpu::TextureDimension::D2,
                sample_count: 1,
                mip_level_count: 1,
                view_formats: &[],
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            });
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 512,
                mapped_at_creation: false,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let view = target.create_view(&Default::default());
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: Default::default(),
                    })],
                    ..Default::default()
                });
                surface.draw(&mut pass);
            }
            encoder.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::ImageCopyBuffer {
                    buffer: &readback,
                    layout: wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(256),
                        rows_per_image: None,
                    },
                },
                target.size(),
            );
            queue.submit([encoder.finish()]);
            readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, |status| status.unwrap());
            device.poll(wgpu::Maintain::Wait);
            let bytes = readback.slice(..).get_mapped_range();
            for (i, expected) in [
                (0, [0, 0, 0]),
                (4, [255, 255, 255]),
                (256, [255, 0, 0]),
                (260, [0, 0, 255]),
            ] {
                let rgb = &bytes[i..i + 3];
                assert!(
                    rgb.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
                    "{rgb:?} versus {expected:?}"
                );
            }
        }
    }
}
