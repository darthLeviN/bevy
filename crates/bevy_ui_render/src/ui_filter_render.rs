//! Render-only subtree isolation and alpha-mask filtering.

#[path = "ui_filter_passes.rs"]
mod passes;
use passes::*;

use core::ops::Range;
use bevy_camera::CompositingSpace;
use bevy_asset::{load_embedded_asset, AssetServer, Handle};
use bevy_ecs::{entity::{Entity, EntityHashMap}, prelude::*};
use bevy_math::{Rect, UVec2, Vec2};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_render::{
    camera::ExtractedCamera,
    render_phase::{PhaseItem, SortedRenderPhase, ViewSortedRenderPhases},
    render_resource::{binding_types::{texture_2d, uniform_buffer}, *},
    renderer::{RenderContext, RenderDevice, RenderQueue},
    texture::{CachedTexture, TextureCache},
    view::{ExtractedView, ResolvedCompositingSpace, ViewTarget},
};
use bevy_shader::Shader;
use bevy_ui::UiFilterOperation;
use crate::{ui_filter::FilterPaint, ExtractedUiFilters, TransparentUi, UiViewTarget};

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Draw(Range<usize>),
    Filter { group: usize, children: Vec<Step> },
}

/// Filters establish render-only stacking contexts. Phase items remain associated
/// with their original main-world entity; no UI or picking entities are created.
fn plan(entities: &[Entity], filters: &ExtractedUiFilters, scope: Option<usize>) -> Vec<Step> {
    let groups = &filters.groups;
    let mut steps = Vec::new();
    let mut handled = HashSet::<usize>::default();
    for (index, entity) in entities.iter().enumerate() {
        if scope.is_some_and(|scope| !groups[scope].members.contains(entity)) {
            continue;
        }
        let owner = groups.iter().enumerate()
            .filter(|(i, group)| Some(*i) != scope && group.members.contains(entity)
                && scope.is_none_or(|scope| groups[scope].members.contains(&group.root)))
            .max_by_key(|(_, group)| group.members.len())
            .map(|(i, _)| i);
        if let Some(group) = owner {
            if handled.insert(group) {
                steps.push(Step::Filter { group, children: plan(entities, filters, Some(group)) });
            }
        } else if let Some(Step::Draw(range)) = steps.last_mut()
            && range.end == index {
            range.end += 1;
        } else {
            steps.push(Step::Draw(index..index + 1));
        }
    }
    steps
}


fn depth(steps: &[Step]) -> usize {
    steps.iter().map(|step| match step {
        Step::Draw(_) => 0,
        Step::Filter { children, .. } => 1 + depth(children),
    }).max().unwrap_or(0)
}

#[derive(Resource)]
pub(crate) struct FilterPipeline {
    shader: Handle<Shader>,
    layout: BindGroupLayoutDescriptor,

    pipelines: HashMap<TextureFormat, CachedRenderPipelineId>,
}

pub(crate) fn init_filter_pipeline(
    mut commands: Commands,
    assets: Res<AssetServer>,
) {
    commands.insert_resource(FilterPipeline {
        shader: load_embedded_asset!(assets.as_ref(), "ui_filter.wgsl"),
        layout: BindGroupLayoutDescriptor::new("ui_filter_layout", &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (texture_2d(TextureSampleType::Float { filterable: false }),
             texture_2d(TextureSampleType::Float { filterable: false }),
                          texture_2d(TextureSampleType::Float { filterable: false }), uniform_buffer::<Params>(false)),
        )),

        pipelines: HashMap::default(),
    });
}

const CSS_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;

struct Layer {
    source: CachedTexture,
    other: Option<CachedTexture>,
}

#[derive(Default)]
struct Tasks {
    groups: HashMap<usize, Vec<ShadowPasses>>,
    mask_size: UVec2,
    chain_length: usize,
}

impl Tasks {
    /// The picture's raster grid is anchored to its paint, not its layout box
    /// or the window. A nested group contributes its filtered output as one draw.
    fn prepare_group(
        &mut self,
        group: usize,
        children: &[Step],
        filters: &ExtractedUiFilters,
        size: UVec2,
        viewport: Rect,
        space: Option<CompositingSpace>,
        draw_bounds: &impl Fn(usize) -> Option<Rect>,
    ) -> Rect {
        let mut bounds = Rect::EMPTY;
        for child in children {
            match child {
                Step::Draw(range) => {
                    for index in range.clone() {
                        let rect = draw_bounds(index).map_or(viewport, |local| Rect {
                            min: local.min + viewport.min,
                            max: local.max + viewport.min,
                        }.intersect(viewport));
                        if !rect.is_empty() { bounds = bounds.union(rect); }
                    }
                }
                Step::Filter { group, children } => {
                    // Nested layers use the same encoded representation as their parent
                    // only for the explicitly resolved sRGB UI path.
                    let nested_space = (space == Some(CompositingSpace::Srgb)).then_some(CompositingSpace::Srgb);
                    let rect = self.prepare_group(*group, children, filters, size, viewport, nested_space, draw_bounds);
                    if !rect.is_empty() { bounds = bounds.union(rect); }
                }
            }
        }
        if bounds.is_empty() { return Rect::EMPTY; }

        let layer = &filters.groups[group];
        let clip = layer.clip.map_or(viewport, |clip| Rect {
            min: clip.min + viewport.min, max: clip.max + viewport.min,
        }.intersect(viewport));
        let mut operations = Vec::with_capacity(layer.operations.len());
        let target = Rect::from_corners(Vec2::ZERO, size.as_vec2());
        for (index, &operation) in layer.operations.iter().enumerate() {
            let output = if index + 1 == layer.operations.len() {
                ShadowTarget::Backdrop { clip, space }
            } else {
                ShadowTarget::Intermediate
            };
            let source_is_css = index != 0 || space == Some(CompositingSpace::Srgb);
            let passes = shadow_passes(size, bounds, operation, layer.scale_factor, source_is_css, output);
            for pass in &passes {
                if matches!(pass.target, Slot::Mask0 | Slot::Mask1) {
                    self.mask_size = self.mask_size.max(pass.size);
                }
            }
            let UiFilterOperation::DropShadow { blur_radius, offset, .. } = operation;
            operations.push(passes);
            let sigma = css_drop_shadow_sigma(blur_radius, layer.scale_factor);
            bounds = bounds.union(shadow_rect(bounds, sigma, offset * layer.scale_factor)).intersect(target);
        }
        self.chain_length = self.chain_length.max(operations.len());
        self.groups.insert(group, operations);
        bounds.intersect(clip)
    }
}

struct PreparedView {
    steps: Vec<Step>,
    tasks: Tasks,
    layers: Vec<Layer>,
    masks: Option<[CachedTexture; 2]>,
    outputs: Vec<CachedTexture>,
    css_pipeline: CachedRenderPipelineId,
    target_pipeline: CachedRenderPipelineId,
}

#[derive(Resource, Default)]
pub(crate) struct PreparedFilters(EntityHashMap<PreparedView>);

pub(crate) fn prepare_filters(
    mut prepared: ResMut<PreparedFilters>,
    filters: Res<ExtractedUiFilters>,
    paint: FilterPaint,
    phases: Res<ViewSortedRenderPhases<TransparentUi>>,
    views: Query<(Entity, &ExtractedView, &UiViewTarget)>,
    targets: Query<(&ViewTarget, Option<&ResolvedCompositingSpace>)>,
    device: Res<RenderDevice>,
    cache: Res<PipelineCache>,
    mut textures: ResMut<TextureCache>,
    mut pipeline: ResMut<FilterPipeline>,
) {
    prepared.0.clear();
    if filters.groups.is_empty() { return; }
    for (entity, view, ui_target) in &views {
        let (Some(phase), Ok((target, space))) = (phases.get(&view.retained_view_entity), targets.get(ui_target.0)) else { continue; };
        let entities = phase.items.values().map(|item| item.main_entity().entity()).collect::<Vec<_>>();
        let steps = plan(&entities, &filters, None);
        let levels = depth(&steps);
        if levels == 0 { continue; }
        let format = target.main_texture_format();
        let shader = pipeline.shader.clone();
        let layout = pipeline.layout.clone();
        let mut get_pipeline = |format| *pipeline.pipelines.entry(format).or_insert_with(|| cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("ui_subtree_filter".into()),
            layout: vec![layout.clone()],
            vertex: VertexState { shader: shader.clone(), entry_point: Some("vertex".into()), ..Default::default() },
            fragment: Some(FragmentState {
                shader: shader.clone(), entry_point: Some("fragment".into()),
                targets: vec![Some(ColorTargetState { format, blend: None, write_mask: ColorWrites::ALL })],
                ..Default::default()
            }),
            ..Default::default()
        }));
        let css_pipeline = get_pipeline(CSS_FORMAT);
        let target_pipeline = get_pipeline(format);
        let size = UVec2::new(target.main_texture().width(), target.main_texture().height());
        let origin = Vec2::new(view.viewport.x as f32, view.viewport.y as f32);
        let viewport = Rect::from_corners(origin, origin + Vec2::new(view.viewport.z as f32, view.viewport.w as f32));
        let mut tasks = Tasks::default();
        for step in &steps {
            if let Step::Filter { group, children } = step {
                tasks.prepare_group(*group, children, &filters, size, viewport, ResolvedCompositingSpace::space(space), &|index| {
                    let (_, item) = phase.items.get_index(index)?;
                    paint.bounds(item.main_entity(), item.entity())
                });
            }
        }
        let mut allocate = |format, size: UVec2| textures.get(&device, TextureDescriptor {
            label: Some("ui_filter_scratch"), size: Extent3d { width: size.x, height: size.y, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1,
            dimension: TextureDimension::D2, format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let layers = (0..levels).map(|level| Layer {
            source: allocate(format, size), other: (level + 1 < levels).then(|| allocate(format, size)),
        }).collect();
        // A child is composited before its parent's filter starts. Masks and CSS
        // results can therefore be reused even across different nesting levels.
        let masks = (tasks.mask_size != UVec2::ZERO).then(|| core::array::from_fn(|_| allocate(CSS_FORMAT, tasks.mask_size)));
        let outputs = (0..tasks.chain_length.saturating_sub(1).min(2)).map(|_| allocate(CSS_FORMAT, size)).collect();
        prepared.0.insert(entity, PreparedView { steps, tasks, layers, masks, outputs, css_pipeline, target_pipeline });
    }
}

enum Surface<'a> {
    View(&'a ViewTarget),
    Layer { current: &'a TextureView, other: Option<&'a TextureView> },
}

impl<'a> Surface<'a> {
    fn current(&self) -> &'a TextureView {
        match self {
            Self::View(view) => view.main_texture_view(),
            Self::Layer { current, .. } => current,
        }
    }

    fn composite_views(&mut self) -> (&'a TextureView, &'a TextureView) {
        match self {
            Self::View(view) => {
                let write = view.post_process_write();
                (write.source, write.destination)
            }
            Self::Layer { current, other } => {
                let other = other.as_mut().expect("a layer with nested filters has two capture textures");
                core::mem::swap(current, other);
                (*other, *current)
            }
        }
    }
}

struct Renderer<'a> {
    world: &'a World,
    view: Entity,
    phase: &'a SortedRenderPhase<TransparentUi>,
    camera: &'a ExtractedCamera,

    prepared: &'a PreparedView,
    settings: &'a FilterPipeline,
    css_pipeline: &'a RenderPipeline,
    target_pipeline: &'a RenderPipeline,
    cache: &'a PipelineCache,
    device: &'a RenderDevice,
    queue: &'a RenderQueue,
}

impl Renderer<'_> {
    fn effect(&self, ctx: &mut RenderContext, inputs: [&TextureView; 3],
        target: &TextureView, size: UVec2, params: Params, pipeline: &RenderPipeline) {
        let mut uniform = UniformBuffer::from(params);
        uniform.write_buffer(self.device, self.queue);
        let bind_group = self.device.create_bind_group("ui_filter", &self.cache.get_bind_group_layout(&self.settings.layout),
            &BindGroupEntries::sequential((inputs[0], inputs[1], inputs[2], uniform.binding().unwrap())));
        let mut pass = ctx.command_encoder().begin_render_pass(&RenderPassDescriptor {
            label: Some("ui_filter_effect"),
            color_attachments: &[Some(RenderPassColorAttachment { view: target, depth_slice: None, resolve_target: None,
                ops: Operations { load: LoadOp::Clear(bevy_color::LinearRgba::NONE.into()), store: StoreOp::Store } })],
            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_viewport(0., 0., size.x as f32, size.y as f32, 0., 1.);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }

    fn clear(&self, ctx: &mut RenderContext, target: &TextureView) {
        let _pass = ctx.command_encoder().begin_render_pass(&RenderPassDescriptor {
            label: Some("ui_filter_clear"),
            color_attachments: &[Some(RenderPassColorAttachment { view: target, depth_slice: None, resolve_target: None,
                ops: Operations { load: LoadOp::Clear(bevy_color::LinearRgba::NONE.into()), store: StoreOp::Store } })],
            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
        });
    }

    fn render(&self, ctx: &mut RenderContext, steps: &[Step], target: &mut Surface, level: usize) {
        for step in steps {
            match step {
                Step::Draw(range) => {
                    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
                        label: Some("ui_filter_content"),
                        color_attachments: &[Some(RenderPassColorAttachment { view: target.current(), depth_slice: None, resolve_target: None,
                            ops: Operations { load: LoadOp::Load, store: StoreOp::Store } })],
                        depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
                    });
                    if let Some(viewport) = &self.camera.viewport { pass.set_camera_viewport(viewport); }
                    if let Err(error) = self.phase.render_range(&mut pass, self.world, self.view, range.clone()) {
                        tracing::error!("Error rendering filtered UI content: {error:?}");
                    }
                }
                Step::Filter { group, children } => {
                    let Some(tasks) = self.prepared.tasks.groups.get(group) else { continue };
                    let layer = &self.prepared.layers[level];
                    let mut capture = Surface::Layer {
                        current: &layer.source.default_view,
                        other: layer.other.as_ref().map(|t| &t.default_view),
                    };
                    self.clear(ctx, capture.current());
                    self.render(ctx, children, &mut capture, level + 1);
                    let (backdrop, destination) = target.composite_views();
                    for (i, passes) in tasks.iter().enumerate() {
                        let view = |slot| match slot {
                            Slot::Source if i == 0 => capture.current(),
                            Slot::Source => &self.prepared.outputs[(i - 1) % 2].default_view,
                            Slot::Output => &self.prepared.outputs[i % 2].default_view,
                            Slot::Destination => destination,
                            Slot::Mask0 | Slot::Mask1 => &self.prepared.masks.as_ref()
                                .expect("blur tasks have mask storage")[usize::from(slot == Slot::Mask1)].default_view,
                        };
                        for pass in passes {
                            let pipeline = if pass.target == Slot::Destination { self.target_pipeline } else { self.css_pipeline };
                            self.effect(ctx, [view(pass.source), view(pass.secondary), backdrop], view(pass.target),
                                pass.size, pass.params, pipeline);
                        }
                    }
                }
            }
        }
    }
}


/// Returns false while the filter shader is pending, leaving normal UI rendering
/// available. All GPU resources and extra passes live exclusively in the renderer.
pub(crate) fn render_filters(world: &World, view: Entity, phase: &SortedRenderPhase<TransparentUi>,
    camera: &ExtractedCamera, target: &ViewTarget, ctx: &mut RenderContext) -> bool {
    let Some(prepared) = world.get_resource::<PreparedFilters>().and_then(|prepared| prepared.0.get(&view)) else { return false; };
    let cache = world.resource::<PipelineCache>();
    let (Some(css_pipeline), Some(target_pipeline)) = (cache.get_render_pipeline(prepared.css_pipeline),
        cache.get_render_pipeline(prepared.target_pipeline)) else { return false; };
    let attachment = target.get_unsampled_color_attachment();
    if matches!(attachment.ops.load, LoadOp::Clear(_)) {
        let _clear = ctx.command_encoder().begin_render_pass(&RenderPassDescriptor {
            label: Some("ui_filter_view_clear"), color_attachments: &[Some(attachment)],
            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
        });
    }
    Renderer { world, view, phase, camera, prepared,
        settings: world.resource::<FilterPipeline>(), css_pipeline, target_pipeline, cache,
        device: world.resource::<RenderDevice>(), queue: world.resource::<RenderQueue>(),
    }.render(ctx, &prepared.steps, &mut Surface::View(target), 0);
    true
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "ui_filter_gpu_tests.rs"]
mod ui_filter_gpu_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UiFilterGroup;
    use bevy_ui::UiFilterOperation;

    fn entity(id: u32) -> Entity { Entity::from_raw_u32(id).unwrap() }
    fn group(root: u32, members: &[u32]) -> UiFilterGroup {
        UiFilterGroup { root: entity(root), members: members.iter().map(|id| entity(*id)).collect(),
            operations: vec![UiFilterOperation::default()], scale_factor: 1.0, clip: None }
    }
    #[test]
    fn filter_layers_follow_resolved_srgb_space_including_nested_groups() {
        let mut outer = group(1, &[1, 2]);
        outer.operations = vec![UiFilterOperation::default(), UiFilterOperation::default()];
        let filters = ExtractedUiFilters { groups: vec![outer, group(2, &[2])] };
        let steps = plan(&[entity(1), entity(2)], &filters, None);
        let [Step::Filter { group, children }] = steps.as_slice() else { panic!("missing outer group") };
        for (space, expected_source, expected_nested_backdrop) in [
            (Some(CompositingSpace::Srgb), 1, 1),
            (None, 0, 0),
            (Some(CompositingSpace::Oklab), 0, 0),
        ] {
            let mut tasks = Tasks::default();
            let viewport = Rect::new(0., 0., 100., 100.);
            tasks.prepare_group(*group, children, &filters, UVec2::splat(100), viewport, space,
                &|_| Some(Rect::new(10., 10., 20., 20.)));
            let outer = &tasks.groups[&0];
            assert_eq!(outer[0].last().unwrap().params.source_space, expected_source);
            assert_eq!(outer[1].last().unwrap().params.source_space, 1);
            assert_eq!(outer[1].last().unwrap().params.backdrop_space,
                match space { Some(CompositingSpace::Srgb) => 1, Some(CompositingSpace::Oklab) => 2, _ => 0 });
            let nested = &tasks.groups[&1][0];
            assert_eq!(nested.last().unwrap().params.source_space, expected_source);
            assert_eq!(nested.last().unwrap().params.backdrop_space, expected_nested_backdrop);
        }
    }

    #[test]
    fn css_drop_shadow_blur_radius_maps_to_webrender_sigma() {
        assert_eq!(css_drop_shadow_sigma(4.0, 1.0), 4.0);
        assert_eq!(css_drop_shadow_sigma(4.0, 2.0), 8.0);
        assert_eq!(css_drop_shadow_sigma(-1.0, 1.0), 0.0);
    }

    #[test]
    fn transparent_parent_uses_queued_paint_for_the_blur_grid() {
        let mut parent = group(1, &[1, 2]);
        parent.operations = vec![UiFilterOperation::DropShadow {
            offset: Vec2::ZERO, blur_radius: 5.01, color: bevy_color::Color::BLACK,
        }];
        let filters = ExtractedUiFilters { groups: vec![parent] };
        // Only the child paints. Its parent's layout and the viewport are larger.
        let steps = plan(&[entity(2)], &filters, None);
        let [Step::Filter { group, children }] = steps.as_slice() else { panic!("missing filtered child") };
        let size = UVec2::splat(500);
        let viewport = Rect::new(13., 11., 413., 411.);
        let mut tasks = Tasks::default();
        let coverage = tasks.prepare_group(*group, children, &filters, size, viewport, None, &|_| {
            Some(Rect::new(20., 20., 120., 120.))
        });
        assert_eq!(tasks.mask_size, UVec2::splat(66));
        assert!(coverage.min.abs_diff_eq(Vec2::new(17.97, 15.97), 0.0001));
        assert!(coverage.max.abs_diff_eq(Vec2::new(148.03, 146.03), 0.0001));

        // Only an actual draw with unknown geometry falls back to the viewport.
        let mut tasks = Tasks::default();
        assert_eq!(tasks.prepare_group(*group, children, &filters, size, viewport, None, &|_| None), viewport);
        assert_eq!(tasks.mask_size, UVec2::splat(216));
    }

    #[test]
    fn gaussian_support_matches_webrender_blur_support() {
        assert_eq!(gaussian_support(0.0), 0);
        assert_eq!(gaussian_support(1.0), 4);
        assert_eq!(gaussian_support(2.0), 6);
        assert_eq!(gaussian_support(4.0), 12);
    }

    #[test]
    fn filter_shader_is_valid_and_uniform_layout_matches_rust() {
        let module = naga::front::wgsl::parse_str(include_str!("ui_filter.wgsl")).unwrap();
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module).unwrap();
        let (_, params) = module.types.iter().find(|(_, ty)| ty.name.as_deref() == Some("Params")).unwrap();
        let naga::TypeInner::Struct { span, .. } = params.inner else { panic!("Params is not a struct") };
        assert_eq!(u64::from(span), <Params as ShaderType>::min_size().get());
    }

    #[test]
    fn nested_groups_capture_each_item_once_and_preserve_unfiltered_order() {
        let filters = ExtractedUiFilters { groups: vec![group(2, &[2, 3, 4]), group(3, &[3, 4])] };
        let items = [1, 2, 3, 4, 5].map(entity);
        let steps = plan(&items, &filters, None);
        assert_eq!(steps, vec![Step::Draw(0..1), Step::Filter { group: 0, children: vec![
            Step::Draw(1..2), Step::Filter { group: 1, children: vec![Step::Draw(2..4)] }]
        }, Step::Draw(4..5)]);
        assert_eq!(depth(&steps), 2);
    }
    #[test]
    fn noncontiguous_members_do_not_capture_unrelated_items() {
        let filters = ExtractedUiFilters { groups: vec![group(1, &[1, 3])] };
        assert_eq!(plan(&[1, 2, 3].map(entity), &filters, None), vec![
            Step::Filter { group: 0, children: vec![Step::Draw(0..1), Step::Draw(2..3)] }, Step::Draw(1..2)]);
    }
    #[test]
    fn no_filter_is_a_single_unchanged_phase_range() {
        assert_eq!(plan(&[entity(1), entity(2)], &ExtractedUiFilters::default(), None), vec![Step::Draw(0..2)]);
    }
}
