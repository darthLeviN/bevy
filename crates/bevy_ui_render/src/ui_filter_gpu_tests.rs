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

use super::{Params, Slot, Step, Tasks};
use crate::{ExtractedUiFilters, UiFilterGroup};
use bevy_color::Color;
use bevy_ecs::entity::Entity;
use bevy_math::{Rect, UVec2, Vec2};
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
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("drop-shadow regression pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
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
    target: &wgpu::TextureView,
    size: UVec2,
    params: &Params,
) {

    let mut bytes = encase::UniformBuffer::new(Vec::new());
    bytes.write(params).expect("serialize production Params");
    let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("drop-shadow regression uniform"),
        contents: &bytes.into_inner(),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("drop-shadow regression bindings"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(inputs[0]) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(inputs[1]) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(inputs[2]) },
            wgpu::BindGroupEntry { binding: 3, resource: uniform.as_entire_binding() },
        ],
    });
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("drop-shadow regression pass"),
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
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &bind_group, &[]);
    pass.set_viewport(0.0, 0.0, size.x as f32, size.y as f32, 0.0, 1.0);
    pass.draw(0..3, 0..1);
}

#[test]
#[ignore = "requires a real wgpu adapter"]
fn css_drop_shadow_matches_wrench_right_edge_rgba() {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        flags: Default::default(),
        memory_budget_thresholds: Default::default(),
        display: None,
        backend_options: Default::default(),
    });
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        .expect("a real wgpu adapter is required for the drop-shadow regression");
    assert_ne!(adapter.get_info().backend, wgpu::Backend::Noop);
    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        .expect("create drop-shadow regression device");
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
    let mask_pipeline = pipeline(&device, &pipeline_layout, &shader, wgpu::TextureFormat::Rgba8Unorm);
    let final_pipeline = pipeline(&device, &pipeline_layout, &shader, wgpu::TextureFormat::Rgba8UnormSrgb);

    let fractional = [138, 158, 176, 193, 208, 220, 230, 238, 244, 248, 251, 253, 254];
    let viewport_edge = [
        83, 87, 92, 97, 102, 107, 111, 116, 121, 126, 131, 136, 141, 146, 150,
        155, 160, 165, 170, 174, 178, 182, 186, 190, 194, 198, 202, 205, 208,
        211, 215, 218, 221, 224, 226, 228, 230, 232, 234, 236, 238, 240, 242,
        243, 244, 245, 246, 247, 248, 249,
    ];
    let mut mismatches = Vec::new();
    for (name, size, rect_min, rect_max, color, bg, blur_radius, offset, row, expected) in [
        ("Wrench fractional", UVec2::new(138, 147), 20, 120, [0, 0, 0, 255], 255, 5.01, Vec2::ZERO, 70,
            std::iter::once([0, 0, 0, 255])
                .chain(fractional.iter().map(|&v| [255, v, v, 255]))
                .chain(std::iter::repeat_n([255, 255, 255, 255], 5)).collect::<Vec<_>>()),
        ("Wrench viewport-edge", UVec2::splat(400), 10, 266, [0, 255, 0, 255], 255, 20.0, Vec2::splat(10.0), 138,
            std::iter::once([0, 255, 0, 255])
                .chain(viewport_edge.iter().map(|&v| [255, v, v, 255]))
                .chain([(250, 2), (251, 2), (252, 2), (253, 2), (254, 12), (255, 64)]
                    .into_iter().flat_map(|(v, n)| std::iter::repeat_n([255, v, v, 255], n)))
                .collect::<Vec<_>>()),
        // Separate compositing contract, not a Mozilla PNG: alpha 160 black over
        // alpha 160 red over gray 125. Green/blue go 125 -> 47 -> 18. Flattening
        // the two draws onto transparent first incorrectly gives 17.
        ("translucent source", UVec2::new(122, 147), 20, 120, [0, 0, 0, 160], 125, 0.0, Vec2::X, 70,
            vec![[77, 18, 18, 255], [207, 47, 47, 255], [125, 125, 125, 255]]),
    ] {
        let start = rect_max - 1;
        assert_eq!(expected.len(), (size.x - start) as usize);
        let root = Entity::from_raw_u32(1).unwrap();
        let filters = ExtractedUiFilters { groups: vec![UiFilterGroup {
            root, members: vec![root], scale_factor: 1.0, clip: None,
            operations: vec![UiFilterOperation::DropShadow { offset, blur_radius, color: Color::srgb(1.0, 0.0, 0.0) }],
        }] };
        let bounds = Rect::from_corners(Vec2::splat(rect_min as f32), Vec2::splat(rect_max as f32));
        let mut tasks = Tasks::default();
        tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, size, Rect::from_corners(Vec2::ZERO, size.as_vec2()),
            None, &|_| Some(bounds));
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
        upload(&queue, &backdrop, &[bg, bg, bg, 255].repeat(pixels.len() / 4));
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
        for pass in &tasks.groups[&0][0] {
            let pipeline = if pass.target == Slot::Destination { &final_pipeline } else { &mask_pipeline };
            draw(&device, &mut encoder, &layout, pipeline, [view(pass.source), view(pass.secondary), &backdrop_view],
                view(pass.target), pass.size, &pass.params);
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
