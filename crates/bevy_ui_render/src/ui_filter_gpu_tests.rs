//! Isolated production-shader regression against Mozilla Wrench reference images.
//!
//! References are immutable PNGs at gecko-dev commit
//! 5836a062726f715fda621338a17b51aff30d0a8c, under
//! gfx/wr/wrench/reftests/filters/:
//! - filter-drop-shadow-fractional.png: SHA256
//!   7f22f3a54ea94e2faf81cbd063d5f516dcfb7e6e6f73546b04ee998445cbb138
//! - filter-drop-shadow-on-viewport-edge.png: SHA256
//!   45f564689fd99af851e5efbcfed447a56c8297fa8123f4558ed4e9d4e98ad749
//! The two golden rows encode the decoded PNG pixels, not a CPU blur.

use super::{FilterPass, Params, Slot, Step, Tasks, FULLSCREEN};
use crate::{ExtractedUiFilters, UiFilterGroup};
use bevy_color::Color;
use bevy_ecs::entity::Entity;
use bevy_math::{Affine2, Rect, UVec2, Vec2};
use bevy_ui::UiFilterOperation;
use bevy_platform::future::block_on;
use bevy_render::render_resource::encase;
use std::sync::mpsc;
use wgpu::util::DeviceExt;

fn texture(device: &wgpu::Device, format: wgpu::TextureFormat, size: UVec2) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("drop-shadow regression texture"),
        size: wgpu::Extent3d { width: size.x, height: size.y, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn upload(queue: &wgpu::Queue, target: &wgpu::Texture, pixels: &[u8]) {
    queue.write_texture(
        target.as_image_copy(),
        pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(target.width() * 4),
            rows_per_image: None,
        },
        target.size(),
    );
}

fn pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
) -> wgpu::RenderPipeline {
    effect_pipeline(device, layout, shader, format, blend, FilterPass::Replace)
}

fn effect_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    pass: FilterPass,
) -> wgpu::RenderPipeline {
    let (entry, count) = pass.fragment();
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("drop-shadow regression pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: 8,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x2],
            })],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            targets: &vec![Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            }); count],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn draw(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    layout: &wgpu::BindGroupLayout,
    pipeline: &wgpu::RenderPipeline,
    inputs: [&wgpu::TextureView; 3],
    targets: &[&wgpu::TextureView],
    size: UVec2,
    params: &Params,
    scissor: Option<[u32; 4]>,
    clip: Option<&[[f32; 2]]>,
) {
    let bind = |params: &Params| {
        let mut bytes = encase::UniformBuffer::new(Vec::new());
        bytes.write(params).expect("serialize production Params");
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("drop-shadow regression uniform"),
            contents: &bytes.into_inner(),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("drop-shadow regression bindings"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(inputs[0]) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(inputs[1]) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(inputs[2]) },
                wgpu::BindGroupEntry { binding: 3, resource: uniform.as_entire_binding() },
            ],
        })
    };
    let vertices = |points: &[[f32; 2]]| device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("effect regression vertices"),
        contents: bytemuck::cast_slice(points),
        usage: wgpu::BufferUsages::VERTEX,
    });
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("drop-shadow regression pass"),
        color_attachments: &targets.iter().map(|view| Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: if scissor.is_some() && !params.is_intermediate() { wgpu::LoadOp::Load } else { wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT) },
                store: wgpu::StoreOp::Store,
            },
        })).collect::<Vec<_>>(),
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);

    pass.set_viewport(0.0, 0.0, size.x as f32, size.y as f32, 0.0, 1.0);
    if let Some([x, y, width, height]) = scissor {
        pass.set_scissor_rect(x, y, width, height);
    }
    if clip.is_some() && scissor.is_none() {
        pass.set_bind_group(0, &bind(&Params::copy_backdrop()), &[]);
        pass.set_vertex_buffer(0, vertices(&FULLSCREEN).slice(..));
        pass.draw(0..3, 0..1);
    }
    let points = clip.unwrap_or(&FULLSCREEN);
    pass.set_bind_group(0, &bind(params), &[]);
    pass.set_vertex_buffer(0, vertices(points).slice(..));
    pass.draw(0..points.len() as u32, 0..1);
}

fn effect_fixture() -> (wgpu::Device, wgpu::Queue, wgpu::ShaderModule, wgpu::BindGroupLayout, wgpu::PipelineLayout) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        flags: Default::default(),
        memory_budget_thresholds: Default::default(),
        display: None,
        backend_options: Default::default(),
    });
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        .expect("a real wgpu adapter is required for the UI effect regression");
    assert_ne!(adapter.get_info().backend, wgpu::Backend::Noop);
    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        .expect("create UI effect regression device");
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("production ui_filter.wgsl"),
        source: wgpu::ShaderSource::Wgsl(include_str!("ui_filter.wgsl").into()),
    });
    let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("drop-shadow regression layout"),
        entries: &[
            texture_entry(0),
            texture_entry(1),
            texture_entry(2),
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,

                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("drop-shadow regression pipeline layout"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    (device, queue, shader, layout, pipeline_layout)
}

// Compile the production anti-aliased shape functions, not a test coverage model.
fn caret_shape_shader() -> String {
    let source = include_str!("ui.wesl");
    let constants = source.split_once("const TEXTURED").unwrap().1.split_once("@group").unwrap().0;
    let geometry = source.split_once("/// Returns the radius").unwrap().1.split_once("@fragment").unwrap().0;
    let geometry = geometry.replace("@if(ANTI_ALIAS)\n    return sampled_coverage", "return sampled_coverage");
    let (before, rest) = geometry.split_once("    @else {\n        let inner = sd_inset_rounded_box").unwrap();
    let (_, after) = rest.split_once("\n}\n\nfn box_hit").unwrap();
    let geometry = format!("{before}\n}}\n\nfn box_hit{after}")
        .replace("@if(ANTI_ALIAS) {", "{")
        .replace("    @else {\n        return center;\n    }", "");
    format!("const TEXTURED{constants}\n/// Returns the radius{geometry}")
}

#[test]
#[ignore = "requires a real wgpu adapter"]
fn caret_paint_thickness_matches_chromium_pixel_snapped_rect() {
    let (device, queue, _, _, _) = effect_fixture();
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("caret regression layout"), bind_group_layouts: &[], immediate_size: 0,
    });
    let shader_functions = caret_shape_shader();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let target_size = UVec2::new(64, 32);
    let vertices: [[f32; 2]; 6] = [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5],
        [-0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]];
    let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("caret normalized quad"), contents: bytemuck::cast_slice(&vertices),
        usage: wgpu::BufferUsages::VERTEX,
    });
    // Chromium ToPixelSnappedRect goldens for physical x origins 8 + these
    // fractions and nominal one-DIP widths at the four device scale factors.
    let widths = [[1, 1, 1, 1], [1, 2, 1, 1], [2, 2, 1, 1], [2, 2, 2, 2]];
    for (scale_index, scale) in [1.0, 1.25, 1.5, 2.0].into_iter().enumerate() {
        for (x_index, x_fraction) in [0.0, 0.25, 0.5, 0.75].into_iter().enumerate() {
            for y_fraction in [0.0, 0.25, 0.5, 0.75] {
                let origin = Vec2::new(8.0 + x_fraction, 4.0 + y_fraction);
                let rect = Rect::from_corners(Vec2::ZERO, Vec2::new(scale, 20.0));
                let (paint, snapped_size) = crate::text::caret_paint_geometry(rect, Affine2::from_translation(origin));
                let expected_min = UVec2::new(8 + u32::from(x_fraction >= 0.5), 4 + u32::from(y_fraction >= 0.5));
                let expected_width = widths[scale_index][x_index];
                for (name, center, size) in [
                    ("raw", origin + rect.size() * 0.5, rect.size()),
                    ("snapped", paint.translation, snapped_size),
                ] {
                    let quad = crate::border_quad_size(size, Affine2::IDENTITY, true);
                    let wrapper = format!(r#"
struct Output {{ @builtin(position) position: vec4<f32>, @location(0) point: vec2<f32> }};
@vertex fn vertex(@location(0) vertex: vec2<f32>) -> Output {{
    let point = vertex * vec2<f32>({qx}, {qy});
    let position = point + vec2<f32>({cx}, {cy});
    var out: Output;
    out.position = vec4<f32>(position.x / 32.0 - 1.0, 1.0 - position.y / 16.0, 0.0, 1.0);
    out.point = point;
    return out;
}}
@fragment fn fragment(in: Output) -> @location(0) vec4<f32> {{
    return draw_uinode(vec4<f32>(1.0), in.point, vec2<f32>({sx}, {sy}),
        vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0), 0u, vec4<f32>(1.0, 0.0, 0.0, 1.0));
}}
"#, qx = quad.x, qy = quad.y, cx = center.x, cy = center.y, sx = size.x, sy = size.y);
                    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("production caret shape shader"),
                        source: wgpu::ShaderSource::Wgsl(format!("{shader_functions}\n{wrapper}").into()),
                    });
                    let pipeline = pipeline(&device, &layout, &shader, format, Some(wgpu::BlendState::ALPHA_BLENDING));
                    let target = texture(&device, format, target_size);
                    let view = target.create_view(&Default::default());
                    let readback = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("caret regression readback"), size: (64 * 32 * 4) as u64,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
                    });
                    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("caret regression") });
                    {
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("caret regression"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &view, depth_slice: None, resolve_target: None,
                                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                            })],
                            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
                        });
                        pass.set_pipeline(&pipeline);
                        pass.set_vertex_buffer(0, vertex_buffer.slice(..));
                        pass.draw(0..6, 0..1);
                    }
                    encoder.copy_texture_to_buffer(target.as_image_copy(), wgpu::TexelCopyBufferInfo {
                        buffer: &readback, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: None },
                    }, target.size());
                    queue.submit([encoder.finish()]);
                    let slice = readback.slice(..);
                    let (sender, receiver) = mpsc::channel();
                    slice.map_async(wgpu::MapMode::Read, move |result| { sender.send(result).unwrap(); });
                    device.poll(wgpu::PollType::wait_indefinitely()).expect("poll caret readback");
                    receiver.recv().unwrap().expect("map caret readback");
                    let pixels = slice.get_mapped_range().expect("mapped caret readback");
                    let mut differing_pixels = 0;
                    for y in 0..target_size.y {
                        for x in 0..target_size.x {
                            let inside = x >= expected_min.x && x < expected_min.x + expected_width
                                && y >= expected_min.y && y < expected_min.y + 20;
                            let expected = if inside { [255; 4] } else { [0; 4] };
                            let index = ((y * target_size.x + x) * 4) as usize;
                            if pixels[index..index + 4] != expected {
                                differing_pixels += 1;
                                assert_ne!(name, "snapped", "{name} scale={scale} origin={origin:?} pixel=({x},{y}) expected={expected:?} actual={:?}", &pixels[index..index + 4]);
                            }
                        }
                    }
                    if name == "raw" && scale == 1.25 && x_fraction == 0.25 && y_fraction == 0.25 {
                        assert!(differing_pixels > 0, "raw paint must differ from the reference");
                        let row = 10 * target_size.x as usize * 4;
                        let solid_columns = (0..target_size.x as usize).filter(|&x| pixels[row + x * 4 + 3] == 255).count();
                        assert_eq!(solid_columns, 1, "raw fractional caret solid columns");
                        assert_eq!(expected_width, 2, "Chromium snapped reference columns");
                    }
                    drop(pixels);
                    readback.unmap();
                }
            }
        }
    }
}

#[test]
#[ignore = "requires a real wgpu adapter"]
fn css_drop_shadow_matches_wrench_right_edge_rgba() {
    let (device, queue, shader, layout, pipeline_layout) = effect_fixture();
    let mask_pipeline = pipeline(&device, &pipeline_layout, &shader, wgpu::TextureFormat::Rgba8Unorm, None);
    let final_pipeline = pipeline(&device, &pipeline_layout, &shader, wgpu::TextureFormat::Rgba8UnormSrgb, None);

    let fractional = [138, 158, 176, 193, 208, 220, 230, 238, 244, 248, 251, 253, 254];
    let viewport_edge = [
        83, 87, 92, 97, 102, 107, 111, 116, 121, 126, 131, 136, 141, 146, 150,
        155, 160, 165, 170, 174, 178, 182, 186, 190, 194, 198, 202, 205, 208,
        211, 215, 218, 221, 224, 226, 228, 230, 232, 234, 236, 238, 240, 242,
        243, 244, 245, 246, 247, 248, 249,
    ];
    let mut mismatches = Vec::new();
    for (name, size, rect_min, rect_max, color, bg, blur_radius, offset, row, opacity, expected) in [
        ("Wrench fractional", UVec2::new(138, 147), 20, 120, [0, 0, 0, 255], 255, 5.01, Vec2::ZERO, 70, None,
            std::iter::once([0, 0, 0, 255])
                .chain(fractional.iter().map(|&v| [255, v, v, 255]))
                .chain(std::iter::repeat_n([255, 255, 255, 255], 5)).collect::<Vec<_>>()),
        ("Wrench viewport-edge", UVec2::splat(400), 10, 266, [0, 255, 0, 255], 255, 20.0, Vec2::splat(10.0), 138, None,
            std::iter::once([0, 255, 0, 255])
                .chain(viewport_edge.iter().map(|&v| [255, v, v, 255]))
                .chain([(250, 2), (251, 2), (252, 2), (253, 2), (254, 12), (255, 64)]
                    .into_iter().flat_map(|(v, n)| std::iter::repeat_n([255, v, v, 255], n)))
                .collect::<Vec<_>>()),
        // Separate compositing contract, not a Mozilla PNG: alpha 160 black over
        // alpha 160 red over gray 125. Green/blue go 125 -> 47 -> 18. Flattening
        // the two draws onto transparent first incorrectly gives 17.
        ("translucent source", UVec2::new(122, 147), 20, 120, [0, 0, 0, 160], 125, 0.0, Vec2::X, 70, None,
            vec![[77, 18, 18, 255], [207, 47, 47, 255], [125, 125, 125, 255]]),
        // The source represents the already-composed overlapping subtree.
        ("group opacity", UVec2::new(121, 147), 20, 120, [0, 0, 0, 255], 125, 0.0, Vec2::ZERO, 70, Some(0.5),
            vec![[62, 62, 62, 255], [125, 125, 125, 255]]),
    ] {
        let start = rect_max - 1;
        assert_eq!(expected.len(), (size.x - start) as usize);
        let root = Entity::from_raw_u32(1).unwrap();
        let filters = ExtractedUiFilters { groups: vec![UiFilterGroup {
            root, members: vec![root], scale_factor: 1.0, clip: None, mask: None,
            operations: vec![opacity.map_or(UiFilterOperation::DropShadow { offset, blur_radius, color: Color::srgb(1.0, 0.0, 0.0) }, UiFilterOperation::Opacity)],
        }] };
        let bounds = Rect::from_corners(Vec2::splat(rect_min as f32), Vec2::splat(rect_max as f32));
        let mut tasks = Tasks::default();
        tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, size, Rect::from_corners(Vec2::ZERO, size.as_vec2()),
            None, &|_| None, &|_| Some(bounds));
        let source = texture(&device, wgpu::TextureFormat::Rgba8UnormSrgb, size);
        let mask_size = tasks.mask_size.max(UVec2::ONE);
        let mask0 = texture(&device, wgpu::TextureFormat::Rgba8Unorm, mask_size);
        let mask1 = texture(&device, wgpu::TextureFormat::Rgba8Unorm, mask_size);
        let backdrop = texture(&device, wgpu::TextureFormat::Rgba8UnormSrgb, size);
        let final_image = texture(&device, wgpu::TextureFormat::Rgba8UnormSrgb, size);
        let mut pixels = vec![0u8; (size.x * size.y * 4) as usize];
        for y in rect_min..rect_max {
            for x in rect_min..rect_max {
                let index = ((y * size.x + x) * 4) as usize;
                pixels[index..index + 4].copy_from_slice(&color);
            }
        }
        upload(&queue, &source, &pixels);
        upload(&queue, &final_image, &[bg, bg, bg, 255].repeat(pixels.len() / 4));
        let source_view = source.create_view(&Default::default());
        let mask0_view = mask0.create_view(&Default::default());
        let mask1_view = mask1.create_view(&Default::default());

        let backdrop_view = backdrop.create_view(&Default::default());
        let final_view = final_image.create_view(&Default::default());
        let view = |slot| match slot {
            Slot::Source => &source_view,
            Slot::Mask0 => &mask0_view,
            Slot::Mask1 => &mask1_view,
            Slot::Output => unreachable!("single-operation filter has no intermediate picture"),
            Slot::Destination => &final_view,
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("drop-shadow regression encoder"),
        });
        let passes = &tasks.groups[&0][0];
        draw(&device, &mut encoder, &layout, &final_pipeline, [&final_view; 3], &[&backdrop_view],
            size, &Params::copy_backdrop(), passes.last().unwrap().scissor, None);
        for pass in passes {
            let pipeline = if pass.target == Slot::Destination { &final_pipeline } else { &mask_pipeline };
            draw(&device, &mut encoder, &layout, pipeline, [view(pass.source), view(pass.secondary), &backdrop_view],
                &[view(pass.target)], pass.size, &pass.params, pass.scissor, None);
        }
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drop-shadow regression readback"),
            size: (expected.len() * 4) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(wgpu::TexelCopyTextureInfo {
            texture: &final_image, mip_level: 0,
            origin: wgpu::Origin3d { x: start, y: row, z: 0 }, aspect: wgpu::TextureAspect::All,
        }, wgpu::TexelCopyBufferInfo { buffer: &readback, layout: Default::default() },
            wgpu::Extent3d { width: expected.len() as u32, height: 1, depth_or_array_layers: 1 });
        queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            sender.send(result).expect("readback receiver remains alive");
        });
        device.poll(wgpu::PollType::wait_indefinitely()).expect("poll GPU readback");
        receiver.recv().expect("readback callback").expect("map GPU readback");
        let mapped = slice.get_mapped_range().expect("mapped GPU readback");
        for (i, (actual, reference)) in mapped.chunks_exact(4).zip(&expected).enumerate() {
            if actual != reference {
                let x = start as usize + i;
                mismatches.push(format!("{name} ({x}, {row}): expected {reference:?}, got {actual:?}"));
            }
        }
        drop(mapped);
        readback.unmap();
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
#[ignore = "requires a real wgpu adapter"]
fn centered_contain_mask_composites_alpha_without_tinting_or_repeating() {
    use crate::ui_filter::ExtractedUiMask;
    use bevy_math::Affine2;
    use bevy_ui::{BackgroundRepeat, UiMaskSize};

    let (device, queue, shader, layout, pipeline_layout) = effect_fixture();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let pipeline = pipeline(&device, &pipeline_layout, &shader, format,
        Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING));
    let size = UVec2::new(6, 4);
    let mask_size = UVec2::new(3, 1);
    let viewport = Rect::new(1.0, 1.0, 6.0, 4.0);
    let root = Entity::from_raw_u32(1).unwrap();
    let filters = ExtractedUiFilters { groups: vec![UiFilterGroup {
        root, members: vec![root], scale_factor: 1.0, clip: None, operations: Vec::new(),
        mask: Some(ExtractedUiMask {
            image: Default::default(), source: Default::default(),
                        transform: Affine2::from_translation(Vec2::splat(1.5)),
            box_size: Vec2::splat(3.0), position: Vec2::splat(0.5),
            size: UiMaskSize::Contain, repeat: BackgroundRepeat::NoRepeat,
        }),
    }] };
    let mut tasks = Tasks::default();
    tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, size, viewport, None,
        &|_| Some(mask_size), &|_| None);
    let pass = &tasks.image_masks[&0];
    assert_eq!(pass.scissor, [1, 1, 3, 3]);
    let capture_size = UVec2::splat(3);
    let source = texture(&device, format, capture_size);
    let mask = texture(&device, format, mask_size);
    let destination = texture(&device, format, size);
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const RED: [u8; 4] = [255, 0, 0, 255];
    upload(&queue, &source, &RED.repeat(capture_size.element_product() as usize));
    upload(&queue, &mask, &[0, 255, 0, 0, 0, 255, 0, 128, 0, 255, 0, 255]);
    upload(&queue, &destination, &BLUE.repeat(size.element_product() as usize));
    let source_view = source.create_view(&Default::default());
    let mask_view = mask.create_view(&Default::default());
    let destination_view = destination.create_view(&Default::default());
    let mut encoder = device.create_command_encoder(&Default::default());
    draw(&device, &mut encoder, &layout, &pipeline, [&source_view, &mask_view, &source_view],
        &[&destination_view], size, &pass.params.with_capture_origin(1, 1), Some(pass.scissor), None);
    let row_bytes = u64::from(size.x) * 4;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("mask regression readback"), size: row_bytes * u64::from(size.y),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
    });
    for y in 0..size.y {
        encoder.copy_texture_to_buffer(wgpu::TexelCopyTextureInfo {
            texture: &destination, mip_level: 0, origin: wgpu::Origin3d { x: 0, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        }, wgpu::TexelCopyBufferInfo { buffer: &readback, layout: wgpu::TexelCopyBufferLayout {
            offset: row_bytes * u64::from(y), ..Default::default()
        } }, wgpu::Extent3d { width: size.x, height: 1, depth_or_array_layers: 1 });
    }
    queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    let (sender, receiver) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| { sender.send(result).unwrap(); });
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    receiver.recv().unwrap().unwrap();
    let mapped = slice.get_mapped_range().unwrap();
    let mut expected = [BLUE; 24];
    expected[2 * 6 + 2] = [128, 0, 127, 255];
    expected[2 * 6 + 3] = RED;
    assert_eq!(&*mapped, expected.as_flattened());
}

#[test]
#[ignore = "requires a real wgpu adapter"]
fn backdrop_blur_samples_color_outside_its_clip_and_preserves_rounded_corners() {
    use super::{backdrop_passes, composite_clip};
    use crate::ui_filter::BackdropBlur;
    use bevy_ui::{CalculatedClip, ResolvedBorderRadius};

    let (device, queue, shader, layout, pipeline_layout) = effect_fixture();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let size = UVec2::splat(10);
    let viewport = Rect::new(1.0, 1.0, 10.0, 10.0);
    let mut clip = CalculatedClip::default();
    // Node is [1, 9) in target coordinates. An ancestor clips its right edge at x=6.
    clip.push_rect(Rect::new(0.0, 0.0, 5.0, 8.0), Affine2::IDENTITY);
    let blur = BackdropBlur {
        sigma: 2.0, size: Vec2::splat(8.0),
        radius: ResolvedBorderRadius {
            top_left: Vec2::splat(4.0), top_right: Vec2::splat(4.0),
            bottom_right: Vec2::splat(4.0), bottom_left: Vec2::splat(4.0),
        },
        inverse: Affine2::from_translation(Vec2::splat(-4.0)),
        clip, camera: Entity::PLACEHOLDER, stack_index: 0,
    };
    let (bounds, vertices) = composite_clip(&blur.clip, viewport.min, viewport, size);
    let passes = backdrop_passes(&blur, viewport, viewport.min, bounds);
    let source = texture(&device, format, size);
    let scratch = texture(&device, format, passes.scratch_size);
    let original = texture(&device, format, passes.scratch_size);
    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    let pixels: Vec<_> = (0..100).flat_map(|i| if i % 10 < 6 { RED } else { BLUE }).collect();
    upload(&queue, &source, &pixels);
    let source_view = source.create_view(&Default::default());
    let scratch_view = scratch.create_view(&Default::default());
    let original_view = original.create_view(&Default::default());
    let capture = effect_pipeline(&device, &pipeline_layout, &shader, format, None, FilterPass::CaptureBackdrop);
    let pipeline = pipeline(&device, &pipeline_layout, &shader, format, None);
    let mut encoder = device.create_command_encoder(&Default::default());
    draw(&device, &mut encoder, &layout, &capture, [&source_view; 3], &[&scratch_view, &original_view],
        passes.scratch_size, &passes.horizontal, None, None);
    draw(&device, &mut encoder, &layout, &pipeline, [&scratch_view, &scratch_view, &original_view],
        &[&source_view], size, &passes.composite, Some(passes.scissor), Some(&vertices));
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("backdrop blur regression readback"), size: 256 * 10,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(source.as_image_copy(), wgpu::TexelCopyBufferInfo {
        buffer: &readback, layout: wgpu::TexelCopyBufferLayout { bytes_per_row: Some(256), ..Default::default() },
    }, source.size());
    queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    let (sender, receiver) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| { sender.send(result).unwrap(); });
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    receiver.recv().unwrap().unwrap();
    let mapped = slice.get_mapped_range().unwrap();
    let pixel = |x: usize, y: usize| &mapped[y * 256 + x * 4..y * 256 + x * 4 + 4];
    let blurred = pixel(5, 5);
    assert!(blurred[0] < 255 && blurred[2] > 0);
    assert_eq!(blurred[3], 255);
    assert_eq!(pixel(6, 5), BLUE);
    assert_eq!(pixel(1, 1), RED);
    assert_eq!(pixel(5, 0), RED);
}

#[test]
#[ignore = "requires a real wgpu adapter"]
fn composite_respects_rotated_and_polygon_ancestor_clips() {
    use crate::ui_filter::ExtractedUiMask;
    use bevy_math::{Affine2, Mat2};
    use bevy_ui::{BackgroundRepeat, CalculatedClip, UiMaskSize};

    let (device, queue, shader, layout, pipeline_layout) = effect_fixture();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let size = UVec2::splat(8);
    let viewport = Rect::new(1.0, 1.0, 8.0, 8.0);
    let root = Entity::from_raw_u32(1).unwrap();
    let mut clip = CalculatedClip::default();
    clip.push_rect(Rect::new(-2.0, -2.0, 2.0, 2.0), Affine2::from_mat2_translation(
        Mat2::from_angle(core::f32::consts::FRAC_PI_4), Vec2::ZERO,
    ) * Affine2::from_translation(Vec2::splat(-3.0)));
    clip.push_polygon(vec![[Vec2::ZERO, Vec2::new(3.25, 0.0), Vec2::new(3.25, 7.0)]]);
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const RED: [u8; 4] = [255, 0, 0, 255];
    let source = texture(&device, format, size);
    let backdrop = texture(&device, format, size);
    let mask_image = texture(&device, format, UVec2::ONE);
    upload(&queue, &source, &RED.repeat(64));
    upload(&queue, &backdrop, &BLUE.repeat(64));
    upload(&queue, &mask_image, &[255; 4]);
    let source_view = source.create_view(&Default::default());
    let backdrop_view = backdrop.create_view(&Default::default());
    let mask_view = mask_image.create_view(&Default::default());

    for masked in [false, true] {
        let filters = ExtractedUiFilters { groups: vec![UiFilterGroup {
            root, members: vec![root], scale_factor: 1.0, clip: Some(clip.clone()),
            operations: if masked { vec![] } else { vec![UiFilterOperation::Opacity(1.0)] },
            mask: masked.then_some(ExtractedUiMask {
                image: Default::default(), source: Default::default(),
                                transform: Affine2::from_translation(Vec2::splat(3.5)),
                box_size: Vec2::splat(7.0), position: Vec2::splat(0.5),
                size: UiMaskSize::Contain, repeat: BackgroundRepeat::NoRepeat,
            }),
        }] };
        let mut tasks = Tasks::default();
        tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, size, viewport, None, &|_| Some(UVec2::ONE), &|_| None);
        let (params, scissor) = if masked {
            let pass = &tasks.image_masks[&0];
            (&pass.params, Some(pass.scissor))
        } else {
            let pass = &tasks.groups[&0][0][0];
            (&pass.params, pass.scissor)
        };
        let pipeline = pipeline(&device, &pipeline_layout, &shader, format,
            masked.then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING));
        let target = texture(&device, format, size);
        upload(&queue, &target, &BLUE.repeat(64));
        let view = target.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        draw(&device, &mut encoder, &layout, &pipeline, [&source_view, &mask_view, &backdrop_view],
            &[&view], size, params, scissor, Some(&tasks.clips[&0]));
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("composite clip regression readback"), size: 32,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(wgpu::TexelCopyTextureInfo {
            texture: &target, mip_level: 0, origin: wgpu::Origin3d { x: 0, y: 2, z: 0 },
            aspect: wgpu::TextureAspect::All,
        }, wgpu::TexelCopyBufferInfo { buffer: &readback, layout: Default::default() },
            wgpu::Extent3d { width: 8, height: 1, depth_or_array_layers: 1 });
        queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| { sender.send(result).unwrap(); });
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        receiver.recv().unwrap().unwrap();
        let mut expected = [BLUE; 8];
        expected[3] = RED;
        assert_eq!(&*slice.get_mapped_range().unwrap(), expected.as_flattened(), "masked={masked}");
    }
}
