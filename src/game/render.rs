//! Triangles to pixels, on the GPU.

use std::sync::mpsc;

use super::glyphs::Atlas;
use super::paint::{triangles, Vertex, View};
use super::scene::{Color, Scene};
use crate::gpu::device::draw_with;
use crate::interp::pool::blocking;

/// Pixels of a picture that is read back. Not one of the `Srgb` formats:
/// those mix see-through colors in another way than web pages and most
/// drawing programs.
const PICTURE: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// Each pixel is drawn in this many places, for smooth edges. Every GPU can.
const SAMPLES: u32 = 4;

const SHADER: &str = "
struct Corner {
    @builtin(position) at: vec4f,
    @location(0) uv: vec2f,
    @location(1) mode: f32,
    @location(2) color: vec4f,
}

@vertex
fn corner(
    @location(0) at: vec2f,
    @location(1) uv: vec2f,
    @location(2) mode: f32,
    @location(3) color: vec4f,
) -> Corner {
    return Corner(vec4f(at, 0.0, 1.0), uv, mode, color);
}

@group(0) @binding(0) var characters: texture_2d<f32>;
@group(0) @binding(1) var smooth_: sampler;

@fragment
fn pixel(c: Corner) -> @location(0) vec4f {
    var a = c.color.a;
    if (c.mode < 0.0) {
        a *= textureSampleLevel(characters, smooth_, c.uv, 0.0).r;
    } else if (c.mode > 0.0) {
        a *= clamp(c.mode - length(c.uv) + 0.5, 0.0, 1.0);
    }
    return vec4f(c.color.rgb * a, a);
}
";

/// What stays on the GPU between pictures. It's kept inside the `Gpu`, so it
/// goes when that is lost.
pub struct Painter {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    atlas: Atlas,
    /// The atlas on the GPU, and its side.
    characters: Option<(wgpu::BindGroup, wgpu::Texture, u32)>,
}

impl Painter {
    fn new(device: &wgpu::Device) -> Painter {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("game"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let over = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("game"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("corner"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: Vertex::BYTES as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x2, 1 => Float32x2, 2 => Float32, 3 => Unorm8x4
                    ],
                })],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: SAMPLES,
                ..Default::default()
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("pixel"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: PICTURE,
                    blend: Some(over),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Painter {
            pipeline,
            sampler,
            atlas: Atlas::new(512, device.limits().max_texture_dimension_2d.min(4096)),
            characters: None,
        }
    }

    /// Copies the characters to the GPU if there are new ones.
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> wgpu::BindGroup {
        let side = self.atlas.side;
        let extent = extent([side; 2]);
        if self.characters.as_ref().is_none_or(|(_, _, s)| *s != side) {
            let texture = texture(
                device,
                [side; 2],
                1,
                wgpu::TextureFormat::R8Unorm,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            let view = texture.create_view(&Default::default());
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.characters = Some((group, texture, side));
            self.atlas.changed = true;
        }
        let (group, texture, _) = self.characters.as_ref().expect("just made");
        if std::mem::take(&mut self.atlas.changed) {
            queue.write_texture(
                texture.as_image_copy(),
                &self.atlas.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(side),
                    rows_per_image: None,
                },
                extent,
            );
        }
        group.clone()
    }

    /// Draws the scene into `target`.
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &Scene,
        view: View,
        target: &wgpu::TextureView,
        enc: &mut wgpu::CommandEncoder,
    ) -> Result<(), String> {
        let triangles = triangles(scene, view, &mut self.atlas)?;
        let characters = self.upload(device, queue);
        let smooth = texture(
            device,
            view.picture,
            SAMPLES,
            PICTURE,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let bytes = triangles.len() * Vertex::BYTES;
        let most = device.limits().max_buffer_size;
        if bytes as u64 > most {
            return Err(format!(
                "too many shapes for one picture: they need {bytes} bytes on the GPU, \
                 which allows {most}"
            ));
        }
        let corners = (bytes > 0).then(|| {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("triangles"),
                size: bytes as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let data: Vec<u8> = triangles.iter().flat_map(Vertex::bytes).collect();
            queue.write_buffer(&buffer, 0, &data);
            buffer
        });
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("game"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &smooth.create_view(&Default::default()),
                depth_slice: None,
                resolve_target: Some(target),
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(background(scene.background)),
                    store: wgpu::StoreOp::Discard,
                },
            })],
            ..Default::default()
        });
        if let Some(corners) = &corners {
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &characters, &[]);
            pass.set_vertex_buffer(0, corners.slice(..));
            pass.draw(0..triangles.len() as u32, 0..1);
        }
        Ok(())
    }
}

fn extent([width, height]: [u32; 2]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn texture(
    device: &wgpu::Device,
    size: [u32; 2],
    samples: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("game"),
        size: extent(size),
        mip_level_count: 1,
        sample_count: samples,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

/// Times its alpha, like everything that is drawn.
fn background(c: Color) -> wgpu::Color {
    let [r, g, b, a] = c.map(|n| f64::from(n) / 255.0);
    wgpu::Color {
        r: r * a,
        g: g * a,
        b: b * a,
        a,
    }
}

/// The scene's pixels, row by row: red, green, blue and alpha.
pub fn picture(scene: &Scene) -> Result<Vec<u8>, String> {
    draw_with(|device, queue, painter| {
        let painter = painter.get_or_insert_with(|| Painter::new(device));
        let size = [scene.width, scene.height];
        let texture = texture(
            device,
            size,
            1,
            PICTURE,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let view = View {
            scale: 1.0,
            offset: [0.0; 2],
            picture: size,
        };
        let mut enc = device.create_command_encoder(&Default::default());
        let target = texture.create_view(&Default::default());
        painter.draw(device, queue, scene, view, &target, &mut enc)?;
        // The GPU wants rows of a multiple of 256 bytes.
        let row = scene.width * 4;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("picture"),
            size: u64::from(padded) * u64::from(scene.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: None,
                },
            },
            extent(size),
        );
        queue.submit([enc.finish()]);
        let failed = |e: String| format!("reading the picture back from the GPU failed: {e}");
        let (tx, rx) = mpsc::channel();
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        blocking(|| device.poll(wgpu::PollType::wait_indefinitely()))
            .map_err(|e| failed(e.to_string()))?;
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(failed(e.to_string())),
            Err(e) => return Err(failed(e.to_string())),
        }
        let data = slice
            .get_mapped_range()
            .map_err(|e| failed(e.to_string()))?;
        let mut pixels = Vec::with_capacity((row * scene.height) as usize);
        for line in data.chunks_exact(padded as usize) {
            pixels.extend_from_slice(&line[..row as usize]);
        }
        Ok(pixels)
    })
}
