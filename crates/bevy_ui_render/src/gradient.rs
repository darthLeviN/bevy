use core::{
    f32::consts::{FRAC_PI_2, TAU},
    hash::Hash,
    ops::Range,
};

use super::shader_flags::BORDER_ALL;
use crate::clipping::clip_polygon;
use crate::*;
use bevy_asset::*;
use bevy_color::{ColorToComponents, Hsla, Hsva, LinearRgba, Okhsla, Oklaba, Oklcha, Srgba};
use bevy_ecs::{
    prelude::Component,
    system::{
        lifetimeless::{Read, SRes},
        *,
    },
};
use bevy_math::{
    ops::{cos, sin},
    FloatOrd, Rect, Vec2,
};
use bevy_math::{Affine2, Vec2Swizzles};
use bevy_mesh::VertexBufferLayout;
use bevy_render::{
    render_phase::*,
    render_resource::{binding_types::uniform_buffer, *},
    renderer::{RenderDevice, RenderQueue},
    view::*,
    Extract, ExtractSchedule, Render, RenderSystems,
};
use bevy_render::{GpuResourceAppExt, RenderStartup};
use bevy_shader::Shader;
use bevy_sprite::BorderRect;
use bevy_text::{EmSize, RemSize};
use bevy_ui::{
    BackgroundGradient, BackgroundRepeat, BorderGradient, ColorStop, ComputedStackIndex,
    ComputedUiRenderTargetInfo, ConicGradient, Gradient, InterpolationColorSpace, LinearGradient,
    RadialGradient, ResolvedBorderRadius, Val,
};
use bevy_utils::default;
use bytemuck::{Pod, Zeroable};

pub struct GradientPlugin;

impl Plugin for GradientPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "gradient.wesl");

        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app
                .add_render_command::<TransparentUi, DrawGradientFns>()
                .init_resource::<ExtractedGradients>()
                .init_gpu_resource::<GradientMeta>()
                .init_gpu_resource::<SpecializedRenderPipelines<GradientPipeline>>()
                .add_systems(RenderStartup, init_gradient_pipeline)
                .add_systems(
                    ExtractSchedule,
                    extract_gradients
                        .in_set(RenderUiSystems::ExtractGradient)
                        .after(extract_uinode_background_colors),
                )
                .add_systems(
                    Render,
                    (
                        queue_gradient.in_set(RenderSystems::Queue),
                        prepare_gradient.in_set(RenderSystems::PrepareBindGroups),
                    ),
                );
        }
    }
}

#[derive(Component)]
pub struct GradientBatch {
    pub range: Range<u32>,
}

#[derive(Resource)]
pub struct GradientMeta {
    vertices: RawBufferVec<UiGradientVertex>,
    indices: RawBufferVec<u32>,
    view_bind_group: Option<BindGroup>,
}

impl Default for GradientMeta {
    fn default() -> Self {
        Self {
            vertices: RawBufferVec::new(BufferUsages::VERTEX),
            indices: RawBufferVec::new(BufferUsages::INDEX),
            view_bind_group: None,
        }
    }
}

#[derive(Resource)]
pub struct GradientPipeline {
    pub view_layout: BindGroupLayoutDescriptor,
    pub shader: Handle<Shader>,
}

pub fn init_gradient_pipeline(mut commands: Commands, asset_server: Res<AssetServer>) {
    let view_layout = BindGroupLayoutDescriptor::new(
        "ui_gradient_view_layout",
        &BindGroupLayoutEntries::single(
            ShaderStages::VERTEX_FRAGMENT,
            uniform_buffer::<ViewUniform>(true),
        ),
    );

    commands.insert_resource(GradientPipeline {
        view_layout,
        shader: load_embedded_asset!(asset_server.as_ref(), "gradient.wesl"),
    });
}

#[cfg(test)]
#[test]
fn gradient_pipeline_specializes_encoded_output() {
    let pipeline = GradientPipeline {
        view_layout: BindGroupLayoutDescriptor::new("test", &[]),
        shader: Handle::default(),
    };
    for srgb_compositing in [false, true] {
        for combined_border in [false, true] {
            let descriptor = pipeline.specialize(UiGradientPipelineKey {
                anti_alias: true, color_space: InterpolationColorSpace::Srgba,
                target_format: TextureFormat::Rgba8Unorm, srgb_compositing, combined_border,
            });
            let attributes = &descriptor.vertex.buffers[0].attributes;
            assert_eq!(attributes.len(), 15);
            assert_eq!(attributes[13].format, VertexFormat::Float32x4);
            assert_eq!(attributes[14].format, VertexFormat::Float32x4);
            assert_eq!(descriptor.vertex.buffers[0].array_stride, size_of::<UiGradientVertex>() as u64);
            let fragment = descriptor.fragment.unwrap();
            assert_eq!(fragment.shader_defs.contains(&"SRGB_OUTPUT".into()), srgb_compositing);
            assert_eq!(fragment.shader_defs.contains(&"COMBINED_BORDER_PIPELINE".into()), combined_border);
            assert!(fragment.shader_defs.contains(&"ANTI_ALIAS".into()));
        }
    }
}

#[test]
fn gradient_background_resolves_positioning_separately_from_clip() {
    let node = ComputedNode {
        size: Vec2::new(92.0, 76.0),
        border: BorderRect { min_inset: Vec2::ONE, max_inset: Vec2::ONE },
        padding: BorderRect { min_inset: Vec2::new(4.0, 6.0), max_inset: Vec2::new(9.0, 2.0) },
        ..Default::default()
    };
    let default = GradientBackground::resolve(&node, &BackgroundPaint::default());
    assert_eq!(default.tile.min, Vec2::new(-45.0, -37.0));
    assert_eq!(default.tile_size(), Vec2::new(90.0, 74.0));
    assert_eq!(default.clip_inset, BorderRect::ZERO);
    assert_eq!(default.flags(), BACKGROUND_IMAGE | REPEAT_X | REPEAT_Y);

    let clipped = GradientBackground::resolve(&node, &BackgroundPaint {
        origin: VisualBox::BorderBox,
        clip: VisualBox::ContentBox,
        repeat: BackgroundRepeat::RepeatY,
    });
    assert_eq!(clipped.tile, node.border_box());
    assert_eq!(clipped.clip_inset, node.content_inset());
    assert_eq!(clipped.flags(), BACKGROUND_IMAGE | REPEAT_Y);
}

#[test]
fn gradient_background_shader_variants_validate() {
    use bevy_shader::{ShaderCache, ShaderCacheError, ShaderCacheSource};

    let mut cache = ShaderCache::new((), |_, source, _| {
        let ShaderCacheSource::Wgsl(wgsl) = source else { unreachable!() };
        let module = naga::front::wgsl::parse_str(&wgsl)
            .map_err(|err| ShaderCacheError::CreateShaderModule(err.emit_to_string(&wgsl)))?;
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module)
            .map_err(|err| ShaderCacheError::CreateShaderModule(err.emit_to_string(&wgsl)))?;
        Ok(())
    });
    let sources = [
        ("embedded://bevy_render/view.wesl", include_str!("../../bevy_render/src/view.wesl")),
        ("embedded://bevy_render/color_operations.wesl", include_str!("../../bevy_render/src/color_operations.wesl")),
        ("embedded://bevy_render/maths.wesl", include_str!("../../bevy_render/src/maths.wesl")),
        ("embedded://bevy_ui_render/ui.wesl", include_str!("ui.wesl")),
        ("embedded://bevy_ui_render/gradient.wesl", include_str!("gradient.wesl")),
    ];
    let id = |i| AssetId::Uuid { uuid: uuid::Uuid::from_u128(i) };
    for (i, (path, source)) in sources.into_iter().enumerate() {
        cache.set_shader(id(i as u128 + 1), Shader::from_wesl(source, path));
    }
    for anti_alias in [false, true] {
        for combined_border in [false, true] {
            for srgb in [false, true] {
                let defs = [
                    "IN_SRGB".into(),
                    bevy_shader::ShaderDefVal::Bool("ANTI_ALIAS".into(), anti_alias),
                    bevy_shader::ShaderDefVal::Bool("COMBINED_BORDER_PIPELINE".into(), combined_border),
                    bevy_shader::ShaderDefVal::Bool("SRGB_OUTPUT".into(), srgb),
                ];
                cache.get(0, id(sources.len() as u128), &defs).unwrap();
            }
        }
    }
}

pub fn compute_gradient_line_length(angle: f32, size: Vec2) -> f32 {
    let center = 0.5 * size;
    let v = Vec2::new(sin(angle), -cos(angle));

    let (pos_corner, neg_corner) = if v.x >= 0.0 && v.y <= 0.0 {
        (size.with_y(0.), size.with_x(0.))
    } else if v.x >= 0.0 && v.y > 0.0 {
        (size, Vec2::ZERO)
    } else if v.x < 0.0 && v.y <= 0.0 {
        (Vec2::ZERO, size)
    } else {
        (size.with_x(0.), size.with_y(0.))
    };

    let t_pos = (pos_corner - center).dot(v);
    let t_neg = (neg_corner - center).dot(v);

    (t_pos - t_neg).abs()
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct UiGradientPipelineKey {
    anti_alias: bool,
    color_space: InterpolationColorSpace,
    pub target_format: TextureFormat,
    srgb_compositing: bool,
    combined_border: bool,
}

impl SpecializedRenderPipeline for GradientPipeline {
    type Key = UiGradientPipelineKey;

    fn specialize(&self, key: Self::Key) -> RenderPipelineDescriptor {
        let vertex_layout = VertexBufferLayout::from_vertex_formats(
            VertexStepMode::Vertex,
            vec![
                // position
                VertexFormat::Float32x3,
                // One screen pixel along X and Y, in quad-local coordinates.
                VertexFormat::Float32x4,
                // flags
                VertexFormat::Uint32,
                // border radius x values (top left, top right, bottom right, bottom left)
                VertexFormat::Float32x4,
                // border radius y values (top left, top right, bottom right, bottom left)
                VertexFormat::Float32x4,
                // border
                VertexFormat::Float32x4,
                // size
                VertexFormat::Float32x2,
                // point
                VertexFormat::Float32x2,
                // Gradient origin and axes.
                VertexFormat::Float32x4,
                // Start and end colors.
                VertexFormat::Float32x4,
                VertexFormat::Float32x4,
                // Start length, end length and midpoint hint.
                VertexFormat::Float32x3,
                // Uniform solid border color.
                VertexFormat::Float32x4,
                // CSS gradient tile minimum and size, and background clip insets.
                VertexFormat::Float32x4,
                VertexFormat::Float32x4,
            ],
        );
        let color_space = match key.color_space {
            InterpolationColorSpace::Oklaba => "IN_OKLAB",
            InterpolationColorSpace::Oklcha => "IN_OKLCH",
            InterpolationColorSpace::OklchaLong => "IN_OKLCH_LONG",
            InterpolationColorSpace::Okhsla => "IN_OKHSL",
            InterpolationColorSpace::OkhslaLong => "IN_OKHSL_LONG",
            InterpolationColorSpace::Srgba => "IN_SRGB",
            InterpolationColorSpace::LinearRgba => "IN_LINEAR_RGB",
            InterpolationColorSpace::Hsla => "IN_HSL",
            InterpolationColorSpace::HslaLong => "IN_HSL_LONG",
            InterpolationColorSpace::Hsva => "IN_HSV",
            InterpolationColorSpace::HsvaLong => "IN_HSV_LONG",
        };

        let mut shader_defs = if key.anti_alias {
            vec![color_space.into(), "ANTI_ALIAS".into()]
        } else {
            vec![color_space.into()]
        };
        if key.srgb_compositing { shader_defs.push("SRGB_OUTPUT".into()); }
        if key.combined_border { shader_defs.push("COMBINED_BORDER_PIPELINE".into()); }

        RenderPipelineDescriptor {
            vertex: VertexState {
                shader: self.shader.clone(),
                shader_defs: shader_defs.clone(),
                buffers: vec![vertex_layout],
                ..default()
            },
            fragment: Some(FragmentState {
                shader: self.shader.clone(),
                shader_defs,
                targets: vec![Some(ColorTargetState {
                    format: key.target_format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
                ..default()
            }),
            layout: vec![self.view_layout.clone()],
            label: Some("ui_gradient_pipeline".into()),
            ..default()
        }
    }
}

pub enum ResolvedGradient {
    Linear { angle: f32 },
    Conic { center: Vec2, start: f32 },
    Radial { center: Vec2, size: Vec2 },
}

// Must agree with the background flags in gradient.wesl.
const BACKGROUND_IMAGE: u32 = 1 << 16;
const REPEAT_X: u32 = 1 << 17;
const REPEAT_Y: u32 = 1 << 18;

#[derive(Clone, Copy)]
pub struct GradientBackground {
    tile: Rect,
    clip_inset: BorderRect,
    repeat: BackgroundRepeat,
}

impl GradientBackground {
    fn resolve(node: &ComputedNode, paint: &BackgroundPaint) -> Self {
        let origin = node.visual_box_inset(paint.origin);
        let border_box = node.border_box();
        Self {
            tile: Rect {
                min: border_box.min + origin.min_inset,
                max: border_box.max - origin.max_inset,
            },
            clip_inset: node.visual_box_inset(paint.clip),
            repeat: paint.repeat,
        }
    }

    fn tile_size(self) -> Vec2 {
        self.tile.size().max(Vec2::ZERO)
    }

    fn flags(self) -> u32 {
        BACKGROUND_IMAGE
            | match self.repeat {
                BackgroundRepeat::Repeat => REPEAT_X | REPEAT_Y,
                BackgroundRepeat::RepeatX => REPEAT_X,
                BackgroundRepeat::RepeatY => REPEAT_Y,
                BackgroundRepeat::NoRepeat => 0,
            }
    }
}

pub struct ExtractedGradient {
    pub combined_border: Option<LinearRgba>,
    pub background: Option<GradientBackground>,
    pub stack_index: u32,
    pub transform: Affine2,
    pub rect: Rect,
    pub clip: Option<CalculatedClip>,
    pub stops: Vec<(LinearRgba, f32, f32)>,
    pub node_type: NodeType,
    /// Border radius of the UI node.
    /// Ordering: top left, top right, bottom right, bottom left.
    pub border_radius: ResolvedBorderRadius,
    /// Border thickness of the UI node.
    /// Ordering: left, top, right, bottom.
    pub border: BorderRect,
    pub resolved_gradient: ResolvedGradient,
    pub color_space: InterpolationColorSpace,
}

/// A render-world resource that stores all gradients in the scene.
#[derive(Resource, Default)]
pub struct ExtractedGradients {
    /// The list of gradients grouped by their main-world entity, along with each group's target camera entity.
    ///
    /// This is a two-level data structure so that we can quickly remove all
    /// gradients associated with a main-world entity when it changes.
    pub items: MainEntityHashMap<(Entity, EntityIndexMap<ExtractedGradient>)>,
}

// Interpolate implicit stops (where position is `f32::NAN`)
// If the first and last stops are implicit set them to the `min` and `max` values
// so that we always have explicit start and end points to interpolate between.
fn interpolate_color_stops(stops: &mut [(LinearRgba, f32, f32)], min: f32, max: f32) {
    if stops[0].1.is_nan() {
        stops[0].1 = min;
    }
    if stops.last().unwrap().1.is_nan() {
        stops.last_mut().unwrap().1 = max;
    }

    let mut i = 1;

    while i < stops.len() - 1 {
        let point = stops[i].1;
        if point.is_nan() {
            let start = i;
            let mut end = i + 1;
            while end < stops.len() - 1 && stops[end].1.is_nan() {
                end += 1;
            }
            let start_point = stops[start - 1].1;
            let end_point = stops[end].1;
            let steps = end - start;
            let step = (end_point - start_point) / (steps + 1) as f32;
            for j in 0..steps {
                stops[i + j].1 = start_point + step * (j + 1) as f32;
            }
            i = end;
        }
        i += 1;
    }
}

fn compute_color_stops(
    stops: &[ColorStop],
    scale_factor: f32,
    length: f32,
    target_size: Vec2,
    scratch: &mut Vec<(LinearRgba, f32, f32)>,
    em_size: EmSize,
    rem_size: RemSize,
) -> Vec<(LinearRgba, f32, f32)> {
    let mut extracted_color_stops = vec![];

    // resolve the physical distances of explicit stops and sort them
    scratch.extend(stops.iter().filter_map(|stop| {
        stop.point
            .resolve(scale_factor, length, target_size, em_size, rem_size)
            .ok()
            .map(|physical_point| (stop.color.to_linear(), physical_point, stop.hint))
    }));
    scratch.sort_by_key(|(_, point, _)| FloatOrd(*point));

    let min = scratch
        .first()
        .map(|(_, min, _)| *min)
        .unwrap_or(0.)
        .min(0.);

    // get the position of the last explicit stop and use the full length of the gradient if no explicit stops
    let max = scratch
        .last()
        .map(|(_, max, _)| *max)
        .unwrap_or(length)
        .max(length);

    let mut sorted_stops_drain = scratch.drain(..);

    // Fill the extracted color stops buffer
    extracted_color_stops.extend(stops.iter().map(|stop| {
        if stop.point == Val::Auto {
            (stop.color.to_linear(), f32::NAN, stop.hint)
        } else {
            sorted_stops_drain.next().unwrap()
        }
    }));

    interpolate_color_stops(&mut extracted_color_stops, min, max);

    extracted_color_stops
}

#[cfg(test)]
#[test]
fn combined_border_eligibility() {
    use bevy_color::Color;
    let node = ComputedNode { border: BorderRect::all(2.0), ..default() };
    let gradient = BackgroundGradient(vec![Gradient::Linear(LinearGradient {
        stops: vec![Color::WHITE.into(), Color::BLACK.into()], ..default()
    })]);
    let border = BorderColor::all(Color::WHITE);
    let eligible = |g, bg, image, border_gradient, border| {
        combined_gradient_border(&node, g, border_gradient, border, bg, image, None).is_some()
    };
    assert!(eligible(Some(&gradient), None, None, None, Some(&border)));
    assert!(!eligible(None, None, None, None, Some(&border)));
    let image = ImageNode::default();
    let visible_image = ImageNode::solid_color(Color::WHITE);
    let border_gradient = BorderGradient(gradient.0.clone());
    let background = BackgroundColor(Color::WHITE);
    assert!(eligible(Some(&gradient), None, Some(&image), None, Some(&border)));
    assert!(!eligible(Some(&gradient), None, Some(&visible_image), None, Some(&border)));
    assert!(!eligible(Some(&gradient), None, None, Some(&border_gradient), Some(&border)));
    assert!(!eligible(Some(&gradient), Some(&background), None, None, Some(&border)));
    let mut uneven = border;
    uneven.left = Color::BLACK;
    assert!(!eligible(Some(&gradient), None, None, None, Some(&uneven)));
    let mut multiple = gradient.clone();
    multiple.0.push(multiple.0[0].clone());
    assert!(!eligible(Some(&multiple), None, None, None, Some(&border)));
    let mut translucent = gradient.clone();
    if let Gradient::Linear(g) = &mut translucent.0[0] {
        g.stops[0].color = Color::NONE;
    }
    assert!(!eligible(Some(&translucent), None, None, None, Some(&border)));
}

pub(crate) fn combined_gradient_border(
    node: &ComputedNode,
    background: Option<&BackgroundGradient>,
    border_gradient: Option<&BorderGradient>,
    border: Option<&BorderColor>,
    background_color: Option<&BackgroundColor>,
    image: Option<&ImageNode>,
    triangle: Option<&UiTriangle>,
) -> Option<LinearRgba> {
    if node.border() == BorderRect::ZERO
        || border_gradient.is_some_and(|gradient| !gradient.0.is_empty())
        || image.is_some_and(ui_image_has_paint)
        || triangle.is_some()
        || background_color.is_some_and(|color| !color.0.is_fully_transparent())
    {
        return None;
    }
    let [gradient] = background?.0.as_slice() else { return None };
    let opaque = match gradient {
        Gradient::Linear(g) => !g.stops.is_empty() && g.stops.iter().all(|s| s.color.is_fully_opaque()),
        Gradient::Radial(g) => !g.stops.is_empty() && g.stops.iter().all(|s| s.color.is_fully_opaque()),
        Gradient::Conic(g) => !g.stops.is_empty() && g.stops.iter().all(|s| s.color.is_fully_opaque()),
    };
    let border = border?;
    let color = border.left.to_linear();
    (opaque && !color.is_fully_transparent() && color == border.top.to_linear()
        && color == border.right.to_linear() && color == border.bottom.to_linear()).then_some(color)
}

pub fn extract_gradients(
    mut commands: Commands,
    mut extracted_gradients: ResMut<ExtractedGradients>,
    gradients_query: Extract<
        Query<
            (
                Entity,
                &ComputedNode,
                &ComputedStackIndex,
                &ComputedUiTargetCamera,
                &ComputedUiRenderTargetInfo,
                &UiGlobalTransform,
                &InheritedVisibility,
                Option<&CalculatedClip>,
                AnyOf<(&BackgroundGradient, &BorderGradient)>,
                Option<&BorderColor>,
                Option<&BackgroundColor>,
                Option<&BackgroundPaint>,
                Option<&ImageNode>,
                Option<&UiTriangle>,
            ),
            Or<(
                Changed<ComputedNode>,
                Changed<ComputedStackIndex>,
                Changed<ComputedUiTargetCamera>,
                Changed<ComputedUiRenderTargetInfo>,
                Changed<UiGlobalTransform>,
                Changed<InheritedVisibility>,
                Changed<CalculatedClip>,
                Changed<BackgroundGradient>,
                Changed<BorderGradient>,
                Changed<BorderColor>,
                Changed<BackgroundColor>,
                Changed<BackgroundPaint>,
                Changed<ImageNode>,
                Changed<UiTriangle>,
            )>,
        >,
    >,
    unfilitered_gradients_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &ComputedUiTargetCamera,
            &ComputedUiRenderTargetInfo,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            AnyOf<(&BackgroundGradient, &BorderGradient)>,
            Option<&BorderColor>,
            Option<&BackgroundColor>,
            Option<&BackgroundPaint>,
            Option<&ImageNode>,
            Option<&UiTriangle>,
        )>,
    >,
    (
        mut removed_computed_node_query,
        mut removed_computed_stack_index_query,
        mut removed_computed_ui_target_camera_query,
        mut removed_computed_ui_render_target_info_query,
        mut removed_ui_global_transform_query,
        mut removed_inherited_visibility_query,
        mut removed_calculated_clip_query,
        mut removed_background_gradient_query,
        mut removed_border_gradient_query,
        mut removed_border_color_query,
        mut removed_background_color_query,
        mut removed_background_paint_query,
        mut removed_image_node_query,
        mut removed_triangle_query,
    ): (
        Extract<RemovedComponents<ComputedNode>>,
        Extract<RemovedComponents<ComputedStackIndex>>,
        Extract<RemovedComponents<ComputedUiTargetCamera>>,
        Extract<RemovedComponents<ComputedUiRenderTargetInfo>>,
        Extract<RemovedComponents<UiGlobalTransform>>,
        Extract<RemovedComponents<InheritedVisibility>>,
        Extract<RemovedComponents<CalculatedClip>>,
        Extract<RemovedComponents<BackgroundGradient>>,
        Extract<RemovedComponents<BorderGradient>>,
        Extract<RemovedComponents<BorderColor>>,
        Extract<RemovedComponents<BackgroundColor>>,
        Extract<RemovedComponents<BackgroundPaint>>,
        Extract<RemovedComponents<ImageNode>>,
        Extract<RemovedComponents<UiTriangle>>,
    ),
    camera_map: Extract<UiCameraMap>,
    mut nodes_processed_this_frame: Local<MainEntityHashSet>,
) {
    nodes_processed_this_frame.clear();
    let mut camera_mapper = camera_map.get_mapper();
    let mut sorted_stops = vec![];
    let removed_background_gradients: Vec<_> = removed_background_gradient_query.read().collect();
    let removed_border_gradients: Vec<_> = removed_border_gradient_query.read().collect();

    for (
        entity,
        uinode,
        stack_index,
        camera,
        target,
        transform,
        inherited_visibility,
        clip,
        (gradient, gradient_border),
        border_color,
        background_color,
        background_paint,
        image,
        triangle,
    ) in gradients_query.iter().chain(
        removed_calculated_clip_query.read()
            .chain(removed_border_color_query.read())
            .chain(removed_background_color_query.read())
            .chain(removed_background_paint_query.read())
            .chain(removed_image_node_query.read())
            .chain(removed_triangle_query.read())
            .chain(removed_background_gradients.iter().copied())
            .chain(removed_border_gradients.iter().copied())
            .filter_map(|entity| unfilitered_gradients_query.get(entity).ok()),
    ) {
        let main_entity = MainEntity::from(entity);

        // If there were any previous gradients for this entity, despawn them.
        for (render_entity, _) in extracted_gradients
            .items
            .get_mut(&main_entity)
            .iter_mut()
            .flat_map(|(_, gradients)| gradients.drain(..))
        {
            commands.entity(render_entity).despawn();
        }

        // Skip invisible images
        if !inherited_visibility.get() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };
        if let Some((camera_entity, _)) = extracted_gradients.items.get_mut(&main_entity) {
            *camera_entity = extracted_camera_entity;
        }

        let combined_border = combined_gradient_border(
            uinode, gradient, gradient_border, border_color, background_color, image, triangle,
        );
        for (gradients, node_type) in [
            (gradient.map(|g| &g.0), NodeType::Rect),
            (gradient_border.map(|g| &g.0), NodeType::Border(BORDER_ALL)),
        ]
        .iter()
        .filter_map(|(g, n)| g.map(|g| (g, *n)))
        {
            let is_background = matches!(node_type, NodeType::Rect);
            let background = background_paint
                .filter(|_| is_background)
                .map(|paint| GradientBackground::resolve(uinode, paint));
            let paint_size = background.map_or(uinode.size, GradientBackground::tile_size);
            let combined_border = combined_border.filter(|_| is_background);
            // The combined draw needs the true border widths as well as the background clip.
            let paint_inset = if !is_background || combined_border.is_some() {
                uinode.border
            } else {
                background.map_or(BorderRect::ZERO, |background| background.clip_inset)
            };
            for gradient in gradients.iter() {
                if gradient.is_empty() {
                    continue;
                }

                nodes_processed_this_frame.insert(main_entity);

                if let Some(color) = gradient.get_single() {
                    // With a single color stop there's no gradient, fill the node with the color
                    let length = compute_gradient_line_length(0.0, paint_size);
                    let extracted_stops = compute_color_stops(
                        &[
                            ColorStop::new(color, Val::Percent(0.0)),
                            ColorStop::new(color, Val::Percent(100.0)),
                        ],
                        target.scale_factor(),
                        length,
                        target.physical_size().as_vec2(),
                        &mut sorted_stops,
                        uinode.em_size,
                        uinode.rem_size,
                    );
                    extracted_gradients
                        .items
                        .entry(main_entity)
                        .or_insert_with(|| (extracted_camera_entity, Default::default()))
                        .1
                        .insert(
                            commands.spawn_empty().id(),
                            ExtractedGradient {
                                combined_border,
                                background,
                                stack_index: stack_index.0,
                                transform: transform.into(),
                                stops: extracted_stops,
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: uinode.size,
                                },
                                clip: clip.cloned(),
                                node_type,
                                border_radius: uinode.border_radius,
                                border: paint_inset,
                                resolved_gradient: ResolvedGradient::Linear { angle: 0.0 },
                                color_space: gradient.get_color_space(),
                            },
                        );
                    continue;
                }
                match gradient {
                    Gradient::Linear(LinearGradient {
                        color_space,
                        angle,
                        stops,
                    }) => {
                        let length = compute_gradient_line_length(*angle, paint_size);

                        let extracted_stops = compute_color_stops(
                            stops,
                            target.scale_factor(),
                            length,
                            target.physical_size().as_vec2(),
                            &mut sorted_stops,
                            uinode.em_size,
                            uinode.rem_size,
                        );

                        extracted_gradients
                            .items
                            .entry(main_entity)
                            .or_insert_with(|| (extracted_camera_entity, Default::default()))
                            .1
                            .insert(
                                commands.spawn_empty().id(),
                                ExtractedGradient {
                                    combined_border,
                                    background,
                                    stack_index: stack_index.0,
                                    transform: transform.into(),
                                    stops: extracted_stops,
                                    rect: Rect {
                                        min: Vec2::ZERO,
                                        max: uinode.size,
                                    },
                                    clip: clip.cloned(),
                                    node_type,
                                    border_radius: uinode.border_radius,
                                    border: paint_inset,
                                    resolved_gradient: ResolvedGradient::Linear { angle: *angle },
                                    color_space: *color_space,
                                },
                            );
                    }
                    Gradient::Radial(RadialGradient {
                        color_space,
                        position: center,
                        shape,
                        stops,
                    }) => {
                        let c = center.resolve(
                            target.scale_factor(),
                            paint_size,
                            target.physical_size().as_vec2(),
                            uinode.em_size,
                            uinode.rem_size,
                        );

                        let size = shape.resolve(
                            c,
                            target.scale_factor(),
                            paint_size,
                            target.physical_size().as_vec2(),
                            uinode.em_size,
                            uinode.rem_size,
                        );

                        let length = size.x;

                        let computed_stops = compute_color_stops(
                            stops,
                            target.scale_factor(),
                            length,
                            target.physical_size().as_vec2(),
                            &mut sorted_stops,
                            uinode.em_size,
                            uinode.rem_size,
                        );

                        extracted_gradients
                            .items
                            .entry(main_entity)
                            .or_insert_with(|| (extracted_camera_entity, Default::default()))
                            .1
                            .insert(
                                commands.spawn_empty().id(),
                                ExtractedGradient {
                                    combined_border,
                                    background,
                                    stack_index: stack_index.0,
                                    transform: transform.into(),
                                    stops: computed_stops,
                                    rect: Rect {
                                        min: Vec2::ZERO,
                                        max: uinode.size,
                                    },
                                    clip: clip.cloned(),
                                    node_type,
                                    border_radius: uinode.border_radius,
                                    border: paint_inset,
                                    resolved_gradient: ResolvedGradient::Radial { center: c, size },
                                    color_space: *color_space,
                                },
                            );
                    }
                    Gradient::Conic(ConicGradient {
                        color_space,
                        start,
                        position: center,
                        stops,
                    }) => {
                        let g_start = center.resolve(
                            target.scale_factor(),
                            paint_size,
                            target.physical_size().as_vec2(),
                            uinode.em_size,
                            uinode.rem_size,
                        );

                        // sort the explicit stops
                        sorted_stops.extend(stops.iter().filter_map(|stop| {
                            stop.angle.map(|angle| {
                                (stop.color.to_linear(), angle.clamp(0., TAU), stop.hint)
                            })
                        }));
                        sorted_stops.sort_by_key(|(_, angle, _)| FloatOrd(*angle));
                        let mut sorted_stops_drain = sorted_stops.drain(..);

                        // fill the extracted stops buffer
                        let mut extracted_color_stops: Vec<_> = stops
                            .iter()
                            .map(|stop| {
                                if stop.angle.is_none() {
                                    (stop.color.to_linear(), f32::NAN, stop.hint)
                                } else {
                                    sorted_stops_drain.next().unwrap()
                                }
                            })
                            .collect();

                        interpolate_color_stops(&mut extracted_color_stops, 0., TAU);

                        extracted_gradients
                            .items
                            .entry(main_entity)
                            .or_insert_with(|| (extracted_camera_entity, Default::default()))
                            .1
                            .insert(
                                commands.spawn_empty().id(),
                                ExtractedGradient {
                                    combined_border,
                                    background,
                                    stack_index: stack_index.0,
                                    transform: transform.into(),
                                    stops: extracted_color_stops,
                                    rect: Rect {
                                        min: Vec2::ZERO,
                                        max: uinode.size,
                                    },
                                    clip: clip.cloned(),
                                    node_type,
                                    border_radius: uinode.border_radius,
                                    border: paint_inset,
                                    resolved_gradient: ResolvedGradient::Conic {
                                        start: *start,
                                        center: g_start,
                                    },
                                    color_space: *color_space,
                                },
                            );
                    }
                }
            }
        }
    }

    // Only remove the render-world data if we didn't handle the node above.
    // It's possible that a relevant component was removed and added in the same
    // frame.
    for main_entity in removed_computed_node_query
        .read()
        .chain(removed_computed_stack_index_query.read())
        .chain(removed_computed_ui_target_camera_query.read())
        .chain(removed_computed_ui_render_target_info_query.read())
        .chain(removed_ui_global_transform_query.read())
        .chain(removed_inherited_visibility_query.read())
        .chain(removed_background_gradients)
        .chain(removed_border_gradients)
    {
        let main_entity = MainEntity::from(main_entity);
        if nodes_processed_this_frame.contains(&main_entity) {
            continue;
        }
        let Some((_, mut extracted_nodes)) = extracted_gradients.items.remove(&main_entity) else {
            continue;
        };
        for (render_entity, _) in extracted_nodes.drain(..) {
            commands.entity(render_entity).despawn();
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "it's a system that needs a lot of them"
)]
pub fn queue_gradient(
    extracted_gradients: ResMut<ExtractedGradients>,
    gradients_pipeline: Res<GradientPipeline>,
    mut pipelines: ResMut<SpecializedRenderPipelines<GradientPipeline>>,
    mut transparent_render_phases: ResMut<ViewSortedRenderPhases<TransparentUi>>,
    render_views: Query<(&UiCameraView, Option<&UiAntiAlias>, Option<&ResolvedCompositingSpace>), With<ExtractedView>>,
    camera_views: Query<&ExtractedView>,
    pipeline_cache: Res<PipelineCache>,
    draw_functions: Res<DrawFunctions<TransparentUi>>,
) {
    let draw_function = draw_functions.read().id::<DrawGradientFns>();
    let mut current_camera_entity = Entity::PLACEHOLDER;
    let mut current_phase = None;

    for (main_entity, (extracted_camera_entity, sub_gradients)) in extracted_gradients.items.iter()
    {
        if current_camera_entity != *extracted_camera_entity {
            current_phase = render_views.get(*extracted_camera_entity).ok().and_then(
                |(default_camera_view, ui_anti_alias, space)| {
                    camera_views
                        .get(default_camera_view.0)
                        .ok()
                        .and_then(|view| {
                            transparent_render_phases
                                .get_mut(&view.retained_view_entity)
                                .map(|transparent_phase| {
                                    (view.target_format, ui_anti_alias, ResolvedCompositingSpace::space(space) == Some(CompositingSpace::Srgb), transparent_phase)
                                })
                        })
                },
            );
            current_camera_entity = *extracted_camera_entity;
        }

        let Some((target_format, ui_anti_alias, srgb_compositing, transparent_phase)) = current_phase.as_mut() else {
            continue;
        };
        for (render_entity, gradient) in sub_gradients.iter() {
            let pipeline = pipelines.specialize(
                &pipeline_cache,
                &gradients_pipeline,
                UiGradientPipelineKey {
                    anti_alias: matches!(ui_anti_alias, None | Some(UiAntiAlias::On)),
                    color_space: gradient.color_space,
                    target_format: *target_format,
                    srgb_compositing: *srgb_compositing,
                    combined_border: gradient.combined_border.is_some(),
                },
            );

            transparent_phase.add_transient(TransparentUi {
                draw_function,
                pipeline,
                entity: (*render_entity, *main_entity),
                sort_key: FloatOrd(
                    gradient.stack_index as f32
                        + match gradient.node_type {
                            NodeType::Rect | NodeType::Inverted | NodeType::Triangle(_) => stack_z_offsets::GRADIENT,
                            NodeType::Border(_) => stack_z_offsets::BORDER_GRADIENT,
                        },
                ),
                batch_range: 0..0,
                extra_index: PhaseItemExtraIndex::None,
                indexed: true,
            });
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct UiGradientVertex {
    position: [f32; 3],
    pixel_steps: [f32; 4],
    flags: u32,
    radius: [[f32; 4]; 2],
    border: [f32; 4],
    size: [f32; 2],
    point: [f32; 2],
    gradient_axes: [f32; 4],
    start_color: [f32; 4],
    end_color: [f32; 4],
    stop_data: [f32; 3],
    border_color: [f32; 4],
    tile: [f32; 4],
    clip_inset: [f32; 4],
}

fn convert_color_to_space(color: LinearRgba, space: InterpolationColorSpace) -> [f32; 4] {
    match space {
        InterpolationColorSpace::Oklaba => {
            let oklaba: Oklaba = color.into();
            [oklaba.lightness, oklaba.a, oklaba.b, oklaba.alpha]
        }
        InterpolationColorSpace::Oklcha | InterpolationColorSpace::OklchaLong => {
            let oklcha: Oklcha = color.into();
            [
                oklcha.lightness,
                oklcha.chroma,
                // The shader expects normalized hues
                oklcha.hue / 360.,
                oklcha.alpha,
            ]
        }
        InterpolationColorSpace::Okhsla | InterpolationColorSpace::OkhslaLong => {
            let okhsla: Okhsla = color.into();
            [
                okhsla.hue / 360.,
                okhsla.saturation,
                okhsla.lightness,
                okhsla.alpha,
            ]
        }
        InterpolationColorSpace::Srgba => {
            let srgba: Srgba = color.into();
            [srgba.red, srgba.green, srgba.blue, srgba.alpha]
        }
        InterpolationColorSpace::LinearRgba => color.to_f32_array(),
        InterpolationColorSpace::Hsla | InterpolationColorSpace::HslaLong => {
            let hsla: Hsla = color.into();
            // The shader expects normalized hues
            [hsla.hue / 360., hsla.saturation, hsla.lightness, hsla.alpha]
        }
        InterpolationColorSpace::Hsva | InterpolationColorSpace::HsvaLong => {
            let hsva: Hsva = color.into();
            // The shader expects normalized hues
            [hsva.hue / 360., hsva.saturation, hsva.value, hsva.alpha]
        }
    }
}

pub fn prepare_gradient(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    pipeline_cache: Res<PipelineCache>,
    mut ui_meta: ResMut<GradientMeta>,
    extracted_gradients: Res<ExtractedGradients>,
    view_uniforms: Res<ViewUniforms>,
    gradients_pipeline: Res<GradientPipeline>,
    mut phases: ResMut<ViewSortedRenderPhases<TransparentUi>>,
    ui_anti_alias: Query<&UiAntiAlias>,
    mut previous_len: Local<usize>,
) {
    if let Some(view_binding) = view_uniforms.uniforms.binding() {
        let mut batches: Vec<(Entity, GradientBatch)> = Vec::with_capacity(*previous_len);

        ui_meta.vertices.clear();
        ui_meta.indices.clear();
        ui_meta.view_bind_group = Some(render_device.create_bind_group(
            "gradient_view_bind_group",
            &pipeline_cache.get_bind_group_layout(&gradients_pipeline.view_layout),
            &BindGroupEntries::single(view_binding),
        ));

        // Buffer indexes
        let mut vertices_index = 0;
        let mut indices_index = 0;

        for ui_phase in phases.values_mut() {
            for item_index in 0..ui_phase.items.len() {
                let item = &mut ui_phase.items[item_index];
                if let Some((camera, gradient)) = extracted_gradients
                    .items
                    .get(&item.main_entity())
                    .and_then(|(camera, gradients)| {
                        gradients.get(&item.entity()).map(|gradient| (*camera, gradient))
                    })
                {
                    // Gradient vertices are stored per node and rendered as a single-item draw;
                    // retain that hard boundary regardless of filter membership.
                    *item.batch_range_mut() = item_index as u32..item_index as u32 + 1;
                    let uinode_rect = gradient.rect;

                    let rect_size = uinode_rect.size();

                    let quad_size = if matches!(gradient.node_type, NodeType::Border(_)) || gradient.combined_border.is_some() {
                        border_quad_size(
                            rect_size,
                            gradient.transform,
                            !matches!(ui_anti_alias.get(camera), Ok(UiAntiAlias::Off)),
                        )
                    } else {
                        rect_size
                    };
                    let points = QUAD_VERTEX_POSITIONS.map(|pos| pos * quad_size);
                    let positions = points.map(|pos| gradient.transform.transform_point2(pos));

                    let uvs = { [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y] };

                    let mut flags = if let NodeType::Border(borders) = gradient.node_type {
                        borders
                    } else {
                        0
                    };

                    let tile_size = gradient.background.map_or(rect_size, GradientBackground::tile_size);
                    flags |= gradient.background.map_or(0, GradientBackground::flags);
                    let tile = gradient.background.map_or([0.0; 4], |background| {
                        [background.tile.min.x, background.tile.min.y, tile_size.x, tile_size.y]
                    });
                    let (g_start, g_dir, g_flags): ([f32; 2], [f32; 2], u32) = match gradient.resolved_gradient {
                        ResolvedGradient::Linear { angle } => {
                            let corner_index = (angle - FRAC_PI_2).rem_euclid(TAU) / FRAC_PI_2;
                            (
                                (QUAD_VERTEX_POSITIONS[corner_index as usize] * tile_size).into(),
                                // CSS angles increase in a clockwise direction
                                [sin(angle), -cos(angle)],
                                0,
                            )
                        }
                        ResolvedGradient::Conic { center, start } => {
                            (center.into(), [start, 0.], shader_flags::CONIC)
                        }
                        ResolvedGradient::Radial { center, size } => (
                            center.into(),
                            Vec2::splat(if size.y != 0. { size.x / size.y } else { 1. }).into(),
                            shader_flags::RADIAL,
                        ),
                    };

                    flags |= g_flags;

                    let vertices = clip_polygon(
                        gradient.clip.as_ref(),
                        &[
                            (positions[0], (uvs[0], points[0])),
                            (positions[1], (uvs[1], points[1])),
                            (positions[2], (uvs[2], points[2])),
                            (positions[3], (uvs[3], points[3])),
                        ],
                        |a, b, t| (a.0.lerp(b.0, t), a.1.lerp(b.1, t)),
                    );
                    if vertices.is_empty() {
                        continue;
                    }
                    let segment_index_count = 3 * (vertices.len() as u32 - 2);

                    let range = 0..gradient.stops.len() - 1;
                    let mut segment_count = 0;

                    for stop_index in range {
                        let mut start_stop = gradient.stops[stop_index];
                        let end_stop = gradient.stops[stop_index + 1];
                        if start_stop.1 == end_stop.1 {
                            if stop_index == gradient.stops.len() - 2 {
                                if 0 < segment_count {
                                    start_stop.0 = LinearRgba::NONE;
                                }
                            } else {
                                continue;
                            }
                        }
                        let start_color =
                            convert_color_to_space(start_stop.0, gradient.color_space);
                        let end_color = convert_color_to_space(end_stop.0, gradient.color_space);
                        let mut stop_flags = flags;
                        // Padded border quads need paint on both sides of the gradient domain;
                        // the shape coverage, not the first stop, clips the AA fringe.
                        if segment_count == 0
                            && (matches!(gradient.node_type, NodeType::Border(_))
                                || gradient.combined_border.is_some()
                                || gradient.background.is_some()
                                || 0. < start_stop.1)
                        {
                            stop_flags |= shader_flags::FILL_START;
                        }
                        if stop_index == gradient.stops.len() - 2 {
                            stop_flags |= shader_flags::FILL_END;
                        }

                        let pixel_steps = local_pixel_steps(gradient.transform);
                        for &(position, (_, point)) in &vertices {
                            ui_meta.vertices.push(UiGradientVertex {
                                position: position.extend(0.).into(),
                                pixel_steps,
                                flags: stop_flags,
                                radius: gradient.border_radius.into(),
                                border: [
                                    gradient.border.min_inset.x,
                                    gradient.border.min_inset.y,
                                    gradient.border.max_inset.x,
                                    gradient.border.max_inset.y,
                                ],
                                size: rect_size.xy().into(),
                                point: point.into(),
                                gradient_axes: [g_start[0], g_start[1], g_dir[0], g_dir[1]],
                                start_color,
                                end_color,
                                stop_data: [start_stop.1, end_stop.1, start_stop.2],
                                border_color: gradient.combined_border.unwrap_or(LinearRgba::NONE).to_f32_array(),
                                tile,
                                clip_inset: gradient.background.map_or([0.0; 4], |background| [
                                    background.clip_inset.min_inset.x,
                                    background.clip_inset.min_inset.y,
                                    background.clip_inset.max_inset.x,
                                    background.clip_inset.max_inset.y,
                                ]),
                            });
                        }

                        for i in 1..vertices.len() as u32 - 1 {
                            ui_meta.indices.push(indices_index);
                            ui_meta.indices.push(indices_index + i);
                            ui_meta.indices.push(indices_index + i + 1);
                        }
                        indices_index += vertices.len() as u32;
                        segment_count += 1;
                    }

                    if 0 < segment_count {
                        let vertices_count = segment_index_count * segment_count;

                        batches.push((
                            item.entity(),
                            GradientBatch {
                                range: vertices_index..(vertices_index + vertices_count),
                            },
                        ));

                        vertices_index += vertices_count;
                    }
                }
            }
        }
        ui_meta.vertices.write_buffer(&render_device, &render_queue);
        ui_meta.indices.write_buffer(&render_device, &render_queue);
        *previous_len = batches.len();
        commands.try_insert_batch(batches);
    }
}

pub type DrawGradientFns = (SetItemPipeline, SetGradientViewBindGroup<0>, DrawGradient);

pub struct SetGradientViewBindGroup<const I: usize>;
impl<P: PhaseItem, const I: usize> RenderCommand<P> for SetGradientViewBindGroup<I> {
    type Param = SRes<GradientMeta>;
    type ViewQuery = Read<ViewUniformOffset>;
    type ItemQuery = ();

    fn render<'w>(
        _item: &P,
        view_uniform: &'w ViewUniformOffset,
        _entity: Option<()>,
        ui_meta: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some(view_bind_group) = ui_meta.into_inner().view_bind_group.as_ref() else {
            return RenderCommandResult::Failure("view_bind_group not available");
        };
        pass.set_bind_group(I, view_bind_group, &[view_uniform.offset]);
        RenderCommandResult::Success
    }
}

pub struct DrawGradient;
impl<P: PhaseItem> RenderCommand<P> for DrawGradient {
    type Param = SRes<GradientMeta>;
    type ViewQuery = ();
    type ItemQuery = Read<GradientBatch>;

    #[inline]
    fn render<'w>(
        _item: &P,
        _view: (),
        batch: Option<&'w GradientBatch>,
        ui_meta: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some(batch) = batch else {
            return RenderCommandResult::Skip;
        };
        let ui_meta = ui_meta.into_inner();
        let Some(vertices) = ui_meta.vertices.buffer() else {
            return RenderCommandResult::Failure("missing vertices to draw ui");
        };
        let Some(indices) = ui_meta.indices.buffer() else {
            return RenderCommandResult::Failure("missing indices to draw ui");
        };

        // Store the vertices
        pass.set_vertex_buffer(0, vertices.slice(..));
        // Define how to "connect" the vertices
        pass.set_index_buffer(indices.slice(..), IndexFormat::Uint32);
        // Draw the vertices
        pass.draw_indexed(batch.range.clone(), 0, 0..1);
        RenderCommandResult::Success
    }
}
