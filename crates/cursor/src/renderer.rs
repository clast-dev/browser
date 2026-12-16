//! Draws the cursor with wgpu: one pass of `glass.wgsl` over a transparent
//! target, premultiplied, so the system blends it over the page below.

use std::future::Future;
use std::task::{Context, Poll, Waker};

use crate::motion::{Point, Pose, Rect};
use crate::{Settings, shape};

/// What the app hands [`Renderer::attach`]: its transparent surface.
pub use wgpu::SurfaceTargetUnsafe;

/// The target's pixel format. The shader writes sRGB-encoded values itself,
/// since that is the space the system blends the surface in.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// The path's tip and centroid, in cursor units (`HOT`, `CENTROID` in
/// `glass.wgsl`).
const HOT: Point = [2.6625, 2.8625];
const CENTROID: Point = [11.418, 11.45];
/// The circle the click's ring starts from (`RING_R0` in `glass.wgsl`), and
/// how many of its widths from its middle the band is still drawn.
const RING_R0: f32 = 12.6;
const RING_TAIL: f32 = 1.7;
/// The backdrop eases in and out over about this many seconds, and the
/// page's measured tone follows it as slowly.
const EASE: f64 = 0.08;

/// The page's pixels around the cursor.
pub struct Backdrop {
    /// Where the pixels are on the target, in its pixels.
    pub rect: Rect,
    pub width: u32,
    pub height: u32,
    /// `width * height` sRGB pixels, rows from the top.
    pub rgba: Vec<u8>,
}

impl Backdrop {
    /// The page's colour (linear) at a target position, if it is covered.
    fn at(&self, [x, y]: Point) -> Option<[f32; 3]> {
        let [left, top, width, height] = self.rect;
        let u = (x - left) / width * self.width as f32;
        let v = (y - top) / height * self.height as f32;
        if !(0.0..self.width as f32).contains(&u) || !(0.0..self.height as f32).contains(&v) {
            return None;
        }
        let i = (v as usize * self.width as usize + u as usize) * 4;
        let pixel = self.rgba.get(i..i + 3)?;
        Some([0, 1, 2].map(|c| to_linear(f32::from(pixel[c]) / 255.0)))
    }

    /// Whether these are pixels at all: a full image with a size.
    fn usable(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.rgba.len() == self.width as usize * self.height as usize * 4
    }

    /// Whether the pixels cover everything the glass at `hot` can bend
    /// (`bends`), as far as the page (`clip`) reaches.
    fn covers(&self, hot: Point, ppu: f32, clip: Rect, bends: [[f32; 2]; 2]) -> bool {
        (0..2).all(|axis| {
            let [low, high] = bends[axis].map(|u| hot[axis] + u * ppu);
            let low = low.max(clip[axis]);
            let high = high.min(clip[axis] + clip[axis + 2]);
            low >= self.rect[axis] - 1.0 && high <= self.rect[axis] + self.rect[axis + 2] + 1.0
        })
    }

    /// The page under the cursor: its mean perceptual lightness, the
    /// saturation of its mean colour, and that colour (linear).
    fn tone(&self, hot: Point, ppu: f32) -> Option<Tone> {
        const TAPS: [Point; 9] = [
            [4.5, 4.5],
            [11.4, 11.4],
            [8.0, 15.0],
            [15.0, 8.0],
            [10.5, 20.5],
            [20.5, 10.5],
            [6.5, 10.0],
            [10.0, 6.5],
            [13.5, 14.5],
        ];
        let mut light = 0.0;
        let mut sum = [0.0; 3];
        for tap in TAPS {
            let colour = self.at([0, 1].map(|i| hot[i] + (tap[i] - HOT[i]) * ppu))?;
            light += to_srgb(0.2126 * colour[0] + 0.7152 * colour[1] + 0.0722 * colour[2]);
            sum = [0, 1, 2].map(|c| sum[c] + colour[c]);
        }
        let mean = sum.map(|c| c / 9.0);
        let encoded = mean.map(to_srgb);
        let saturation = encoded.iter().copied().fold(0.0, f32::max)
            - encoded.iter().copied().fold(1.0, f32::min);
        Some(Tone {
            light: light / 9.0,
            saturation,
            mean,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Tone {
    light: f32,
    saturation: f32,
    mean: [f32; 3],
}

impl Tone {
    /// A share `k` of the way to `aim`, and there once the eye cannot tell.
    fn toward(self, aim: Tone, k: f32) -> Tone {
        let ease = |from: f32, to: f32| {
            let next = from + (to - from) * k;
            if (to - next).abs() < 0.004 { to } else { next }
        };
        Tone {
            light: ease(self.light, aim.light),
            saturation: ease(self.saturation, aim.saturation),
            mean: [0, 1, 2].map(|c| ease(self.mean[c], aim.mean[c])),
        }
    }
}

/// How the picture follows its backdrop: how much the glass refracts (0
/// lighting only, 1 the backdrop), the page's tone as last drawn, and when.
#[derive(Default)]
struct Follow {
    mix: f32,
    tone: Tone,
    drawn: Option<f64>,
}

impl Follow {
    /// Eases toward the tone the backdrop shows at `time`, or toward
    /// lighting alone. Returns whether it is still on its way.
    fn ease(&mut self, seen: Option<Tone>, time: f64) -> bool {
        let step = self.drawn.map_or(1.0, |drawn| {
            1.0 - (-(time - drawn).max(0.0) / EASE).exp() as f32
        });
        self.drawn = Some(time);
        if let Some(seen) = seen {
            // Out of lighting alone, the page's tone is taken as it is.
            let follow = if self.mix <= 0.0 { 1.0 } else { step };
            self.tone = self.tone.toward(seen, follow);
        }
        let aim = if seen.is_some() { 1.0 } else { 0.0 };
        self.mix += (aim - self.mix) * step;
        if (aim - self.mix).abs() < 0.01 {
            self.mix = aim;
        }
        self.mix != aim || seen.is_some_and(|seen| seen != self.tone)
    }
}

/// The click ring's centre from the tip and how far around it the ring is
/// drawn, in cursor units.
fn ring(settings: &Settings) -> (Point, f32) {
    let motion = &settings.motion;
    let centre = [0, 1].map(|i| (CENTROID[i] - HOT[i]) * (1.0 - motion.ripple_center));
    let radius = RING_R0 + motion.ripple_size + RING_TAIL * motion.ripple_width;
    (centre, radius)
}

/// How far from the body's centroid anything is drawn, in cursor units: the
/// body with its shadow, or the ring.
fn reach(settings: &Settings) -> f32 {
    let (centre, radius) = ring(settings);
    let off = [0, 1].map(|i| centre[i] - (CENTROID[i] - HOT[i]));
    // The shadow's wide layer (`glass` in `glass.wgsl`): the body, which
    // fits in the ring's first circle, 1.4 offsets away from the light,
    // fading over 1.7 of that layer's blur, which is 1.7 of the setting and
    // a quarter more over a light page. The contact layer ends inside it.
    let look = &settings.visibility;
    let shadow = RING_R0 + 1.4 * look.shadow_offset + 1.7 * 1.7 * 1.25 * look.shadow_blur;
    (settings.motion.ripple_size + 22.0)
        .max(off[0].hypot(off[1]) + radius)
        .max(shadow)
}

/// The box around the tip whose page pixels the glass can bend, per axis
/// `[low, high]` in cursor units: the body with the reach of its
/// refraction and, `with_ring`, the click's ring with what it bends.
fn bends(settings: &Settings, with_ring: bool) -> [[f32; 2]; 2] {
    let (centre, radius) = ring(settings);
    let radius = radius + settings.motion.ripple_bend * settings.motion.ripple_width;
    [0, 1].map(|i| {
        let body = [-6.0 - HOT[i], 32.0 - HOT[i]];
        if with_ring {
            [
                body[0].min(centre[i] - radius),
                body[1].max(centre[i] + radius),
            ]
        } else {
            body
        }
    })
}

/// The side, in points, of the square around the body's centroid that a
/// [`Backdrop`] has to cover for the glass and its ring to bend the page.
pub fn backdrop_side(settings: &Settings) -> f32 {
    let bends = bends(settings, true);
    let far = (0..2)
        .flat_map(|i| bends[i].map(|u| (u + HOT[i] - CENTROID[i]).abs()))
        .fold(0.0, f32::max);
    2.0 * far * settings.visibility.size_px / 26.0
}

fn to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// One frame.
pub struct Scene {
    /// Seconds on a steady clock: the idle breath's phase.
    pub time: f64,
    /// The cursor, with its tip and outline in the target's pixels.
    pub pose: Pose,
    /// Target pixels per point.
    pub scale: f32,
    /// The part of the target the page covers; nothing is drawn outside.
    pub clip: Rect,
}

/// The cursor's GPU state and, once attached, the surface it presents to.
pub struct Renderer {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    frame: wgpu::Buffer,
    params: wgpu::Buffer,
    sdf: wgpu::Texture,
    bind: wgpu::BindGroup,
    backdrop: Option<Backdrop>,
    /// The backdrop's texture.
    pixels: wgpu::Texture,
    surface: Option<(wgpu::Surface<'static>, wgpu::SurfaceConfiguration)>,
    follow: Follow,
}

impl Renderer {
    /// Bakes the cursor's shape and compiles its shader on a GPU device.
    /// This takes a moment: call it off the UI thread.
    pub fn new() -> Result<Self, String> {
        // Only the Metal backend is built (see the workspace's wgpu
        // features); elsewhere `Instance::new` would panic.
        if wgpu::Instance::enabled_backend_features().is_empty() {
            return Err("no wgpu backend is built for this platform".into());
        }
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            ..Default::default()
        }))
        .map_err(|e| format!("no GPU adapter: {e}"))?;
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("agent cursor"),
            ..Default::default()
        }))
        .map_err(|e| format!("no GPU device: {e}"))?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("glass.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("glass.wgsl").into()),
        });
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let uniform = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: fragment,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let sampled = |binding, filterable| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: fragment,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                uniform(0),
                uniform(1),
                sampled(2, false),
                sampled(3, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: fragment,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("glass"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let buffer = |label, floats: u64| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: floats * 4,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let (frame, params) = (buffer("frame", 32), buffer("params", 40));
        let field: Vec<f32> = shape::bake().into_iter().flatten().collect();
        let n = shape::N as u32;
        let sdf = texture(&device, wgpu::TextureFormat::Rgba32Float, (n, n));
        write(&queue, &sdf, &bytes(&field));
        // Until the first backdrop arrives nothing samples this texel.
        let pixels = texture(&device, BACKDROP_FORMAT, (1, 1));
        let bind = bind(&device, &layout, &frame, &params, &sdf, &pixels, &sampler);
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            pipeline,
            layout,
            sampler,
            frame,
            params,
            sdf,
            bind,
            backdrop: None,
            pixels,
            surface: None,
            follow: Follow::default(),
        })
    }

    /// Presents to `target` from now on.
    ///
    /// # Safety
    ///
    /// `target` must be valid and stay so for as long as this renderer
    /// lives, as [`wgpu::Instance::create_surface_unsafe`] asks.
    pub unsafe fn attach(&mut self, target: SurfaceTargetUnsafe) -> Result<(), String> {
        // SAFETY: the caller keeps the target alive for this renderer.
        let surface = unsafe { self.instance.create_surface_unsafe(target) }
            .map_err(|e| format!("no surface: {e}"))?;
        let capabilities = surface.get_capabilities(&self.adapter);
        // Metal calls its premultiplied blending `PostMultiplied`.
        let alpha_mode = [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
        ]
        .into_iter()
        .find(|mode| capabilities.alpha_modes.contains(mode))
        .ok_or("the surface cannot be transparent")?;
        if !capabilities.formats.contains(&FORMAT) {
            return Err(format!("the surface has no {FORMAT:?} format"));
        }
        let mut config = surface
            .get_default_config(&self.adapter, 1, 1)
            .ok_or("the surface has no configuration")?;
        config.format = FORMAT;
        config.alpha_mode = alpha_mode;
        // Never wait for the display on the UI thread.
        config.present_mode = wgpu::PresentMode::AutoNoVsync;
        surface.configure(&self.device, &config);
        self.surface = Some((surface, config));
        Ok(())
    }

    /// Sizes the surface, in pixels. One pixel square releases its memory
    /// while the cursor is hidden.
    pub fn resize(&mut self, width: u32, height: u32) {
        if let Some((surface, config)) = &mut self.surface
            && (config.width, config.height) != (width.max(1), height.max(1))
        {
            (config.width, config.height) = (width.max(1), height.max(1));
            surface.configure(&self.device, config);
        }
    }

    /// The page's pixels around the cursor, or none: the glass is then
    /// drawn from its lighting alone, at once.
    pub fn set_backdrop(&mut self, backdrop: Option<Backdrop>) {
        self.backdrop = backdrop.filter(Backdrop::usable);
        let Some(backdrop) = &self.backdrop else {
            // Nothing says where the old pixels were: no fade out of them.
            self.follow.mix = 0.0;
            return;
        };
        let size = (backdrop.width, backdrop.height);
        if size != (self.pixels.width(), self.pixels.height()) {
            self.pixels = texture(&self.device, BACKDROP_FORMAT, size);
            self.bind = bind(
                &self.device,
                &self.layout,
                &self.frame,
                &self.params,
                &self.sdf,
                &self.pixels,
                &self.sampler,
            );
        }
        write(&self.queue, &self.pixels, &backdrop.rgba);
    }

    /// The backdrop's pixels are at `rect` on the target now: the page
    /// moved under it. Returns whether that changes the picture.
    pub fn move_backdrop(&mut self, rect: Rect) -> bool {
        match &mut self.backdrop {
            Some(backdrop) if backdrop.rect != rect => {
                backdrop.rect = rect;
                true
            }
            _ => false,
        }
    }

    /// Draws `scene` to the attached surface. Returns whether the picture
    /// is still settling on its backdrop, so another frame should follow.
    pub fn present(&mut self, scene: &Scene, settings: &Settings) -> bool {
        let Some((surface, config)) = &self.surface else {
            return false;
        };
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                surface.configure(&self.device, config);
                return true;
            }
            // Nothing was presented: ask for another frame, or a still
            // cursor would keep its old picture.
            wgpu::CurrentSurfaceTexture::Timeout => return true,
            _ => return false,
        };
        let size = (config.width, config.height);
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let settling = self.draw(&view, size, scene, settings);
        self.queue.present(frame);
        settling
    }

    /// Render a single still with the backdrop fully adapted at its new position.
    /// Unlike an animation, a cached still has no later frames to settle on.
    pub fn still_image(
        &mut self,
        width: u32,
        height: u32,
        scene: &Scene,
        settings: &Settings,
    ) -> Vec<u8> {
        self.follow = Follow::default();
        self.image(width, height, scene, settings)
    }

    /// Draws `scene` offscreen and returns its `width * height`
    /// premultiplied sRGB pixels, rows from the top: for tests and captures.
    pub fn image(
        &mut self,
        width: u32,
        height: u32,
        scene: &Scene,
        settings: &Settings,
    ) -> Vec<u8> {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        self.draw(&view, (width, height), scene, settings);
        let row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row * height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(height),
                },
            },
            size,
        );
        self.queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |result| result.expect("map readback"));
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("wait for the readback");
        let mapped = slice.get_mapped_range().expect("mapped readback");
        mapped
            .chunks(row as usize)
            .flat_map(|line| line[..width as usize * 4].chunks(4))
            .flat_map(|bgra| [bgra[2], bgra[1], bgra[0], bgra[3]])
            .collect()
    }

    fn draw(
        &mut self,
        target: &wgpu::TextureView,
        (width, height): (u32, u32),
        scene: &Scene,
        settings: &Settings,
    ) -> bool {
        let pose = &scene.pose;
        let ppu = settings.visibility.size_px / 26.0 * scale(scene);
        // Ease toward what the backdrop says, or toward lighting alone.
        let bends = bends(settings, pose.click >= 0.0);
        let seen = self
            .backdrop
            .as_ref()
            .filter(|backdrop| backdrop.covers(pose.at, ppu, scene.clip, bends))
            .and_then(|backdrop| backdrop.tone(pose.at, ppu));
        let settling = self.follow.ease(seen, scene.time);
        let Follow { mix, tone, .. } = self.follow;

        let rect = self
            .backdrop
            .as_ref()
            .map_or([0.0, 0.0, 1.0, 1.0], |b| b.rect);
        let (outline, outline_k) = pose.outline.unwrap_or(([0.0; 4], 0.0));
        let frame: [[f32; 4]; 8] = [
            [width as f32, height as f32, scene.time as f32, mix],
            [pose.at[0], pose.at[1], ppu, reach(settings)],
            [pose.press, pose.click, pose.idle, 0.0],
            rect,
            [tone.light, tone.saturation, 0.0, 0.0],
            [tone.mean[0], tone.mean[1], tone.mean[2], 0.0],
            outline,
            [outline_k, scale(scene), 0.0, 0.0],
        ];
        self.queue
            .write_buffer(&self.frame, 0, &bytes(frame.as_flattened()));
        self.queue.write_buffer(
            &self.params,
            0,
            &bytes(settings.pack(pose.opacity).as_flattened()),
        );

        // Only the pixels the cursor, its ring and the outline can reach.
        let reach = reach(settings) * ppu * 1.05;
        let centre = [0, 1].map(|i| pose.at[i] + (CENTROID[i] - HOT[i]) * ppu);
        let mut low = centre.map(|c| c - reach);
        let mut high = centre.map(|c| c + reach);
        if outline_k > 0.0 {
            low = [0, 1].map(|i| low[i].min(outline[i] - 1.0));
            high = [0, 1].map(|i| high[i].max(outline[i] + outline[i + 2] + 1.0));
        }
        let bounds = [width as f32, height as f32];
        let low = [0, 1].map(|i| low[i].max(scene.clip[i]).clamp(0.0, bounds[i]).floor() as u32);
        let high = [0, 1].map(|i| {
            high[i]
                .min(scene.clip[i] + scene.clip[i + 2])
                .clamp(0.0, bounds[i])
                .ceil() as u32
        });

        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if high[0] > low[0] && high[1] > low[1] {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind, &[]);
                pass.set_scissor_rect(low[0], low[1], high[0] - low[0], high[1] - low[1]);
                pass.draw(0..3, 0..1);
            }
        }
        self.queue.submit([encoder.finish()]);
        settling
    }
}

fn scale(scene: &Scene) -> f32 {
    scene.scale.max(0.1)
}

const BACKDROP_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

fn texture(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// Fills the whole texture.
fn write(queue: &wgpu::Queue, texture: &wgpu::Texture, data: &[u8]) {
    queue.write_texture(
        texture.as_image_copy(),
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(data.len() as u32 / texture.height()),
            rows_per_image: Some(texture.height()),
        },
        texture.size(),
    );
}

fn bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    frame: &wgpu::Buffer,
    params: &wgpu::Buffer,
    sdf: &wgpu::Texture,
    backdrop: &wgpu::Texture,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    let view = |texture: &wgpu::Texture| texture.create_view(&Default::default());
    let (sdf, backdrop) = (view(sdf), view(backdrop));
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: frame.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: params.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&sdf),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(&backdrop),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

fn bytes(floats: &[f32]) -> Vec<u8> {
    floats.iter().flat_map(|f| f.to_ne_bytes()).collect()
}

/// wgpu's native futures are ready when first polled.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backdrop of `side` target pixels around the centroid of a cursor
    /// whose tip is at `hot`.
    fn around(hot: Point, ppu: f32, side: f32) -> Backdrop {
        let [x, y] = [0, 1].map(|i| hot[i] + (CENTROID[i] - HOT[i]) * ppu - side / 2.0);
        Backdrop {
            rect: [x, y, side, side],
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }
    }

    #[test]
    fn a_backdrop_without_rows_or_columns_is_none() {
        let sized = |width, height| Backdrop {
            rect: [0.0; 4],
            width,
            height,
            rgba: vec![0; (width * height * 4) as usize],
        };
        assert!(sized(2, 3).usable());
        assert!(!sized(1, 0).usable(), "no rows");
        assert!(!sized(0, 1).usable(), "no columns");
        let mut short = sized(2, 3);
        short.rgba.pop();
        assert!(!short.usable(), "a row is incomplete");
    }

    #[test]
    fn a_still_cursor_settles_on_a_new_tone() {
        let tone = |light| Tone {
            light,
            saturation: 1.0 - light,
            mean: [light; 3],
        };
        let mut follow = Follow::default();
        // Out of lighting alone the page is taken as it is, at once.
        assert!(!follow.ease(Some(tone(0.2)), 0.0));
        assert_eq!((follow.mix, follow.tone), (1.0, tone(0.2)));
        // The page changes under the cursor: frames follow until the
        // picture shows the new tone, with the mix long at rest.
        let mut frames = 0;
        while follow.ease(Some(tone(0.9)), f64::from(frames + 1) / 60.0) {
            frames += 1;
            assert_ne!(follow.tone, tone(0.9));
            assert!(frames < 60, "never settles: {:?}", follow.tone);
        }
        assert!(frames > 3, "eased, not jumped: {frames}");
        assert_eq!((follow.mix, follow.tone), (1.0, tone(0.9)));
    }

    #[test]
    fn the_backdrop_has_to_cover_the_ring_the_settings_ask_for() {
        let clip = [0.0, 0.0, 2000.0, 2000.0];
        let hot = [1000.0, 1000.0];
        let covers = |settings: &Settings, side: f32, ringing: bool| {
            let ppu = settings.visibility.size_px / 26.0;
            around(hot, ppu, side).covers(hot, ppu, clip, bends(settings, ringing))
        };
        let settings = Settings::default();
        assert!(backdrop_side(&settings) < 96.0);
        assert!(covers(&settings, 96.0, true));

        // A large cursor with a wide ring from its tip.
        let mut wide = settings;
        wide.visibility.size_px = 48.0;
        wide.motion.ripple_size = 20.0;
        wide.motion.ripple_center = 1.0;
        assert!(covers(&wide, 96.0, false), "the body alone still fits");
        assert!(!covers(&wide, 96.0, true), "the ring leaves 96 points");
        assert!(covers(&wide, backdrop_side(&wide), true));
        assert!(!covers(&wide, backdrop_side(&wide) - 4.0, true));
        // Everything the ring bends is drawn at all.
        let (_, radius) = ring(&wide);
        assert!(reach(&wide) >= radius + (CENTROID[0] - HOT[0]).hypot(CENTROID[1] - HOT[1]) - 1e-3);
    }
}
