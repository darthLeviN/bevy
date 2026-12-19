//! Render-only subtree isolation and alpha-mask filtering.

#[path = "ui_filter_passes.rs"]
mod passes;
use passes::*;

use core::{ops::Range, sync::atomic::{AtomicBool, Ordering::Relaxed}};
use bevy_camera::CompositingSpace;
use bevy_asset::{load_embedded_asset, AssetId, AssetServer, Handle};
use bevy_ecs::{entity::{Entity, EntityHashMap}, prelude::*};
use bevy_image::Image;
use bevy_math::{Rect, UVec2, Vec2};
use bevy_mesh::VertexBufferLayout;
use bevy_platform::collections::{HashMap, HashSet};
use bevy_render::{
    camera::ExtractedCamera,
    render_asset::RenderAssets,
    render_phase::{PhaseItem, SortedRenderPhase, ViewSortedRenderPhases},
    render_resource::{binding_types::{texture_2d, uniform_buffer}, *},
    renderer::{RenderContext, RenderDevice, RenderQueue},
    texture::{CachedTexture, GpuImage},
    view::{ExtractedView, ResolvedCompositingSpace, ViewTarget},
};
use bevy_shader::Shader;
use bevy_ui::{CalculatedClip, UiFilterOperation};
use crate::{clipping::ClipMesh, ui_filter::{ExtractedBackdropBlurs, FilterPaint}, ExtractedUiFilters, TransparentUi, UiViewTarget};

const FULLSCREEN: [[f32; 2]; 3] = [[-1.0, -1.0], [3.0, -1.0], [-1.0, 3.0]];

struct EffectVertices {
    buffer: Buffer,
    points: Vec<[f32; 2]>,
}

impl EffectVertices {
    fn count(&self) -> u32 { self.points.len() as u32 }
}

impl EffectVertices {
    fn new(device: &RenderDevice, vertices: &[[f32; 2]]) -> Self {
        Self {
            buffer: device.create_buffer_with_data(&BufferInitDescriptor {
                label: Some("ui_filter_vertices"),
                contents: bytemuck::cast_slice(vertices),
                usage: BufferUsages::VERTEX,
            }),
            points: vertices.to_vec(),
        }
    }
}

fn composite_clip(clip: &CalculatedClip, viewport_origin: Vec2, area: Rect, size: UVec2)
    -> (Rect, Vec<[f32; 2]>)
{
    let quad = [area.min, Vec2::new(area.max.x, area.min.y), area.max, Vec2::new(area.min.x, area.max.y)]
        .map(|position| (position - viewport_origin, ()));
    let mesh = ClipMesh::new(Some(clip), &quad, |(), (), _| ());
    let mut bounds = Rect::EMPTY;
    for &(local, ()) in mesh.vertices() {
        let position = local + viewport_origin;
        bounds.min = bounds.min.min(position);
        bounds.max = bounds.max.max(position);
    }
    let vertices = mesh.triangles().map(|(local, ())| {
        let ndc = (local + viewport_origin) * 2.0 / size.as_vec2() - Vec2::ONE;
        [ndc.x, -ndc.y]
    }).collect();
    (bounds, vertices)
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Draw(Range<usize>),
    BackdropBlur(Entity),
    Filter { group: usize, children: Vec<Step> },
}

/// Filters establish render-only stacking contexts. Phase items remain associated
/// with their original main-world entity; no UI or picking entities are created.
fn plan(entities: &[Entity], filters: &ExtractedUiFilters, scope: Option<usize>, is_backdrop: &impl Fn(usize) -> bool) -> Vec<Step> {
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
                steps.push(Step::Filter { group, children: plan(entities, filters, Some(group), is_backdrop) });
            }
        } else if is_backdrop(index) {
            steps.push(Step::BackdropBlur(*entity));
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
        Step::Draw(_) | Step::BackdropBlur(_) => 0,
        Step::Filter { children, .. } => 1 + depth(children),
    }).max().unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FilterPass {
    Replace,
    Blend,
    CaptureBackdrop,
}

impl FilterPass {
    fn fragment(self) -> (&'static str, usize) {
        match self {
            Self::CaptureBackdrop => ("capture_backdrop", 2),
            Self::Replace | Self::Blend => ("fragment", 1),
        }
    }
}

#[derive(Resource)]
pub(crate) struct FilterPipeline {
    shader: Handle<Shader>,
    layout: BindGroupLayoutDescriptor,
    fullscreen: EffectVertices,

    pipelines: HashMap<(TextureFormat, FilterPass), CachedRenderPipelineId>,
}

pub(crate) fn init_filter_pipeline(
    mut commands: Commands,
    assets: Res<AssetServer>,
    device: Res<RenderDevice>,
) {
    commands.insert_resource(FilterPipeline {
        shader: load_embedded_asset!(assets.as_ref(), "ui_filter.wgsl"),
        layout: BindGroupLayoutDescriptor::new("ui_filter_layout", &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (texture_2d(TextureSampleType::Float { filterable: false }),
             texture_2d(TextureSampleType::Float { filterable: false }),
                          texture_2d(TextureSampleType::Float { filterable: false }), uniform_buffer::<Params>(false)),
        )),

        fullscreen: EffectVertices::new(&device, &FULLSCREEN),
        pipelines: HashMap::default(),
    });
}

const CSS_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;

struct Layer {
    source: CachedTexture,
    other: Option<CachedTexture>,
}

struct PreparedBackdrop {
    bounds: Rect,
    passes: BackdropPasses,
    clip: EffectVertices,
}

#[derive(Default)]
struct Tasks {
    groups: HashMap<usize, Vec<ShadowPasses>>,
    image_masks: HashMap<usize, ImageMaskPass>,
    clips: HashMap<usize, Vec<[f32; 2]>>,
    mask_size: UVec2,
    chain_length: usize,
    backdrops: EntityHashMap<PreparedBackdrop>,
    backdrop_size: UVec2,
}

impl Tasks {
    fn prepare_backdrops(&mut self, steps: &[Step], blurs: &ExtractedBackdropBlurs, size: UVec2, viewport: Rect, device: &RenderDevice) {
        let area = viewport.intersect(Rect::from_corners(Vec2::ZERO, size.as_vec2()));
        if area.is_empty() { return; }
        for step in steps {
            match step {
                Step::BackdropBlur(entity) => {
                    let blur = &blurs.0[entity];
                    let (bounds, vertices) = composite_clip(&blur.clip, viewport.min, area, size);
                    if bounds.is_empty() || vertices.is_empty() { continue; }
                    let passes = backdrop_passes(blur, area, viewport.min, bounds);
                    self.backdrop_size = self.backdrop_size.max(passes.scratch_size);
                    self.backdrops.insert(*entity, PreparedBackdrop { bounds, passes, clip: EffectVertices::new(device, &vertices) });
                }
                Step::Filter { children, .. } => self.prepare_backdrops(children, blurs, size, viewport, device),
                Step::Draw(_) => {}
            }
        }
    }
    // Only retain scratch when no sibling or nested operation can overwrite
    // the last foreground or alpha mask. Mask-only groups use neither.
    fn exclusive_chain(&self) -> Option<usize> {
        let mut writers = self.groups.iter().filter(|(_, chain)| chain.iter().flatten()
            .any(|pass| matches!(pass.target, Slot::Output | Slot::Mask0 | Slot::Mask1)));
        let (&group, chain) = writers.next()?;
        (writers.next().is_none() && chain.len() >= 2
            && chain.last()?.last()?.target == Slot::Destination).then_some(group)
    }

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
        image_size: &impl Fn(AssetId<Image>) -> Option<UVec2>,
        draw_bounds: &impl Fn(usize) -> Option<Rect>,
    ) -> Rect {
        let layer = &filters.groups[group];
        let target = Rect::from_corners(Vec2::ZERO, size.as_vec2());
        let area = viewport.intersect(target);
        if area.is_empty() { return Rect::EMPTY; }
        let shape = layer.clip.as_ref().map(|clip| composite_clip(clip, viewport.min, area, size));
        let clip = shape.as_ref().map_or(area, |(bounds, _)| *bounds);
        if clip.is_empty() { return Rect::EMPTY; }
        let mask = if let Some(mask) = layer.mask {
            let Some(pass) = image_size(mask.source).and_then(|intrinsic| {
                image_size(mask.image)?;
                image_mask_pass(mask, intrinsic, layer.scale_factor, viewport, clip,
                    !layer.operations.is_empty() || space == Some(CompositingSpace::Srgb), space)
            }) else {
                // A mask that cannot yet be sampled is transparent, not absent.
                return Rect::EMPTY;
            };
            Some(pass)
        } else {
            None
        };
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
                Step::BackdropBlur(entity) => {
                    if let Some(backdrop) = self.backdrops.get(entity) {
                        bounds = bounds.union(backdrop.bounds);
                    }
                }
                Step::Filter { group, children } => {
                    // Nested layers use the same encoded representation as their parent
                    // only for the explicitly resolved sRGB UI path.
                    let nested_space = (space == Some(CompositingSpace::Srgb)).then_some(CompositingSpace::Srgb);
                    let rect = self.prepare_group(*group, children, filters, size, viewport, nested_space, image_size, draw_bounds);
                    if !rect.is_empty() { bounds = bounds.union(rect); }
                }
            }
        }
        if bounds.is_empty() { return Rect::EMPTY; }

        let mut operations = Vec::with_capacity(layer.operations.len());
        for (index, &operation) in layer.operations.iter().enumerate() {
            let output = if index + 1 == layer.operations.len() && mask.is_none() {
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
            operations.push(passes);
            if let UiFilterOperation::DropShadow { blur_radius, offset, .. } = operation {
                let sigma = css_drop_shadow_sigma(blur_radius, layer.scale_factor);
                bounds = bounds.union(shadow_rect(bounds, sigma, offset * layer.scale_factor)).intersect(target);
            }
        }
        self.chain_length = self.chain_length.max(operations.len() + usize::from(mask.is_some()));
        self.groups.insert(group, operations);
        if let Some((_, vertices)) = shape {
            self.clips.insert(group, vertices);
        }
        if let Some(mask) = mask {
            let [x, y, width, height] = mask.scissor;
            bounds = bounds.intersect(Rect::new(x as f32, y as f32, (x + width) as f32, (y + height) as f32));
            self.image_masks.insert(group, mask);
        }
        bounds.intersect(clip)
    }
}


#[derive(PartialEq, Eq)]
struct MaskPaintKey {
    root: Entity,
    draw: Entity,
    pipeline: CachedRenderPipelineId,
    scissor: [u32; 4],
}

struct CachedMaskPaint {
    key: MaskPaintKey,
    texture: CachedTexture,
    valid: AtomicBool,
}

fn single_draw(children: &[Step]) -> Option<usize> {
    let [Step::Draw(range)] = children else { return None; };
    (range.len() == 1).then_some(range.start)
}

struct CachedChain {
    group: usize,
    valid: AtomicBool,
    #[cfg(debug_assertions)]
    reused: AtomicBool,
}

/// Whether the last UI pass reused intermediate image-filter results for this root.
#[cfg(debug_assertions)]
pub fn reused_filter_image(render_world: &World, root: Entity) -> bool {
    render_world.resource::<PreparedFilters>().0.values().any(|view| {
        view.cached_chain.as_ref().is_some_and(|chain| {
            view.group_roots[chain.group] == root && chain.reused.load(Relaxed)
        })
    })
}

struct PreparedView {

    size: UVec2,
    viewport: Rect,
    format: TextureFormat,
    space: Option<CompositingSpace>,
    entities: Vec<Entity>,
    effect_members: HashSet<Entity>,
    group_roots: Vec<Entity>,
    effect_draws: Vec<(Entity, CachedRenderPipelineId)>,
    image_sizes: Vec<(AssetId<Image>, Option<UVec2>)>,
    bindings: std::sync::Mutex<EffectBindings>,
    cached_mask_paints: HashMap<usize, CachedMaskPaint>,
    cached_chain: Option<CachedChain>,
    steps: Vec<Step>,
    tasks: Tasks,
    clips: HashMap<usize, EffectVertices>,
    layers: Vec<Layer>,
    backdrop_scratch: Option<([CachedTexture; 2], CachedRenderPipelineId)>,
    masks: Option<[CachedTexture; 2]>,
    outputs: Vec<CachedTexture>,
    css_pipeline: CachedRenderPipelineId,
    target_pipeline: CachedRenderPipelineId,
    mask_pipeline: Option<CachedRenderPipelineId>,
}

#[derive(Resource, Default)]
pub(crate) struct PreparedFilters(EntityHashMap<PreparedView>);

fn effect_draws<'a>(phase: &'a SortedRenderPhase<TransparentUi>, members: &'a HashSet<Entity>)
    -> impl Iterator<Item = (Entity, CachedRenderPipelineId)> + 'a
{
    phase.items.values().filter(|item| members.contains(&item.main_entity().entity()))
        .map(|item| (item.entity(), item.pipeline))
}

pub(crate) fn prepare_filters(
    mut prepared: ResMut<PreparedFilters>,
    filters: Res<ExtractedUiFilters>,
    blurs: Res<ExtractedBackdropBlurs>,
    paint: FilterPaint,
    cacheable: Res<crate::ui_filter::CacheableFilterImages>,
    phases: Res<ViewSortedRenderPhases<TransparentUi>>,
    views: Query<(Entity, &ExtractedView, &UiViewTarget)>,
    targets: Query<(&ViewTarget, Option<&ResolvedCompositingSpace>)>,
    device: Res<RenderDevice>,
    gpu_images: Res<RenderAssets<GpuImage>>,
    cache: Res<PipelineCache>,
    mut pipeline: ResMut<FilterPipeline>,

    mut live_views: Local<HashSet<Entity>>,
) {
    use bevy_ecs::change_detection::DetectChanges;
    if filters.groups.is_empty() && blurs.0.is_empty() { prepared.0.clear(); return; }
    live_views.clear();
    for (entity, view, ui_target) in &views {
        let (Some(phase), Ok((target, space))) = (phases.get(&view.retained_view_entity), targets.get(ui_target.0)) else { continue; };
        let size = UVec2::new(target.main_texture().width(), target.main_texture().height());
        let origin = Vec2::new(view.viewport.x as f32, view.viewport.y as f32);
        let viewport = Rect::from_corners(origin, origin + Vec2::new(view.viewport.z as f32, view.viewport.w as f32));
        let space = ResolvedCompositingSpace::space(space);
        let format = target.main_texture_format();
        let image_size = |id| gpu_images.get(id).map(|image| UVec2::new(image.texture.width(), image.texture.height()));
        let phase_entities = || phase.items.values().map(|item| item.main_entity().entity());

        if let Some(previous) = prepared.0.get(&entity)
            && !filters.is_changed() && !blurs.is_changed() && !cacheable.is_changed()
            && (previous.size, previous.viewport, previous.format, previous.space) == (size, viewport, format, space)
            && phase_entities().eq(previous.entities.iter().copied())
            && effect_draws(phase, &previous.effect_members).eq(previous.effect_draws.iter().copied())
            && previous.image_sizes.iter().all(|(id, size)| image_size(*id) == *size)
        {
            live_views.insert(entity);
            continue;
        }
        let mut old = prepared.0.remove(&entity);
        let entities = phase_entities().collect::<Vec<_>>();

        let is_backdrop = |index| phase.items.get_index(index).is_some_and(|(_, item)| item.entity() == Entity::PLACEHOLDER && item.pipeline == CachedRenderPipelineId::INVALID);
        let steps = if let Some(old) = &mut old && !filters.is_changed() && !blurs.is_changed() && old.entities == entities {
            core::mem::take(&mut old.steps)
        } else {

            plan(&entities, &filters, None, &is_backdrop)
        };
        let levels = depth(&steps);
        if levels == 0 && !steps.iter().any(|step| matches!(step, Step::BackdropBlur(_))) { continue; }
        live_views.insert(entity);
        let effect_members: HashSet<_> = filters.groups.iter().flat_map(|group| group.members.iter().copied()).collect();
        let effect_draws = effect_draws(phase, &effect_members).collect();
        let image_ids: HashSet<_> = filters.groups.iter().filter_map(|group| group.mask)
            .flat_map(|mask| [mask.source, mask.image]).collect();
        let image_sizes = image_ids.into_iter().map(|id| (id, image_size(id))).collect();
        let shader = pipeline.shader.clone();
        let layout = pipeline.layout.clone();
        let mut get_pipeline = |format, pass: FilterPass| *pipeline.pipelines.entry((format, pass)).or_insert_with(|| cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("ui_subtree_filter".into()),
            layout: vec![layout.clone()],
            vertex: VertexState {
                shader: shader.clone(), entry_point: Some("vertex".into()),
                buffers: vec![VertexBufferLayout::from_vertex_formats(VertexStepMode::Vertex, vec![VertexFormat::Float32x2])],
                ..Default::default()
            },
            fragment: Some(FragmentState {
                shader: shader.clone(), entry_point: Some(pass.fragment().0.into()),
                targets: vec![Some(ColorTargetState {
                    format,
                    blend: (pass == FilterPass::Blend).then_some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                }); pass.fragment().1],
                ..Default::default()
            }),
            ..Default::default()
        }));
        let css_pipeline = get_pipeline(CSS_FORMAT, FilterPass::Replace);
        let target_pipeline = get_pipeline(format, FilterPass::Replace);
        let mut tasks = Tasks::default();
        tasks.prepare_backdrops(&steps, &blurs, size, viewport, &device);
        for step in &steps {
            if let Step::Filter { group, children } = step {
                tasks.prepare_group(*group, children, &filters, size, viewport, space, &image_size, &|index| {
                    let (_, item) = phase.items.get_index(index)?;
                    paint.bounds(item.main_entity(), item.entity())
                });
            }
        }
        // These attachments belong to this cached view. Returning them to the
        // frame-local texture pool would allow another pass to alias them.
        let mut previous_textures = Vec::new();
        let mut previous_clips = HashMap::default();
        let mut effect_bindings = EffectBindings::default();
        let mut previous_mask_paints: EntityHashMap<CachedMaskPaint> = EntityHashMap::default();
        if let Some(old) = old {
            previous_clips = old.clips;
            effect_bindings = old.bindings.into_inner().expect("view binding cache was not poisoned");
            if (old.size, old.format, old.viewport, old.space) == (size, format, viewport, space) {
                previous_mask_paints.extend(old.cached_mask_paints.into_values().map(|paint| (paint.key.root, paint)));
            }
            previous_textures.extend(old.layers.into_iter().flat_map(|layer| [Some(layer.source), layer.other].into_iter().flatten()));
            if let Some((textures, _)) = old.backdrop_scratch {
                previous_textures.extend(textures);
            }
            previous_textures.extend(old.masks.into_iter().flatten());
            previous_textures.extend(old.outputs);
        }
        let mut allocate = |format, size: UVec2| {
            if let Some(index) = previous_textures.iter().position(|entry| {
                entry.texture.format() == format && entry.texture.width() == size.x && entry.texture.height() == size.y
            }) {
                return previous_textures.swap_remove(index);
            }
            let texture = device.create_texture(&TextureDescriptor {
                label: Some("ui_filter_scratch"), size: Extent3d { width: size.x, height: size.y, depth_or_array_layers: 1 },
                mip_level_count: 1, sample_count: 1, dimension: TextureDimension::D2, format,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC,
                                view_formats: &[],
            });
            let default_view = texture.create_view(&TextureViewDescriptor::default());
            CachedTexture { texture, default_view }
        };
        let layers = (0..levels).map(|level| Layer {
            source: allocate(format, size), other: (level + 1 < levels).then(|| allocate(format, size)),
        }).collect();
        // A child is composited before its parent's filter starts. Masks and CSS
        // results can therefore be reused even across different nesting levels.
        let backdrop_scratch = (tasks.backdrop_size != UVec2::ZERO).then(|| (
            core::array::from_fn(|_| allocate(format, tasks.backdrop_size)),
            get_pipeline(format, FilterPass::CaptureBackdrop),
        ));
        let masks = (tasks.mask_size != UVec2::ZERO).then(|| core::array::from_fn(|_| allocate(CSS_FORMAT, tasks.mask_size)));
        let outputs = (0..tasks.chain_length.saturating_sub(1).min(2)).map(|_| allocate(CSS_FORMAT, size)).collect();
        let mask_pipeline = (!tasks.image_masks.is_empty()).then(|| get_pipeline(format, FilterPass::Blend));
        // Only an unchanged prepared view can reuse these pixels. Image asset
        // changes re-extract the draw even when its GPU texture is reused.
        let cached_chain = tasks.exclusive_chain().and_then(|group| {
            let root = filters.groups[group].root;
            let &image = cacheable.0.get(&root)?;
            let children = steps.iter().find_map(|step| match step {
                Step::Filter { group: id, children } if *id == group => Some(children),
                _ => None,
            })?;
            let (_, draw) = phase.items.get_index(single_draw(children)?)?;
            (draw.main_entity().entity() == root && paint.draws_image(draw.main_entity(), draw.entity(), image))
                .then(|| CachedChain {
                    group, valid: AtomicBool::new(false),
                    #[cfg(debug_assertions)]
                    reused: AtomicBool::new(false),
                })
        });
        let mut cached_mask_paints = HashMap::default();
        // A single untextured rectangle has immutable paint for its extracted
        // draw identity. Cache that capture cropped to the mask's sampling box;
        // image/material dependencies and arbitrary nested captures stay live.
        for step in &steps {
            let Step::Filter { group, children } = step else { continue; };
            if !filters.groups[*group].operations.is_empty() { continue; }
            let Some(mask) = tasks.image_masks.get(group) else { continue; };
            let Some((_, draw)) = single_draw(children).and_then(|index| phase.items.get_index(index)) else { continue; };
            if !paint.is_untextured_rect(draw.main_entity(), draw.entity()) { continue; }
            let key = MaskPaintKey { root: filters.groups[*group].root, draw: draw.entity(), pipeline: draw.pipeline, scissor: mask.scissor };
            let entry = previous_mask_paints.remove(&key.root).filter(|previous| previous.key == key)
                .unwrap_or_else(|| {
                    let [_, _, width, height] = key.scissor;
                    let texture = device.create_texture(&TextureDescriptor {
                        label: Some("ui_mask_cached_paint"), size: Extent3d { width, height, depth_or_array_layers: 1 },
                        mip_level_count: 1, sample_count: 1, dimension: TextureDimension::D2, format,
                        usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING, view_formats: &[],
                    });
                    let default_view = texture.create_view(&TextureViewDescriptor::default());
                    CachedMaskPaint { key, texture: CachedTexture { texture, default_view }, valid: false.into() }
                });
            cached_mask_paints.insert(*group, entry);
        }

        let clips: HashMap<_, _> = tasks.clips.drain().map(|(group, vertices)| {
            let buffer = previous_clips.remove(&group).filter(|buffer| buffer.points == vertices)
                .unwrap_or_else(|| EffectVertices::new(&device, &vertices));
            (group, buffer)
        }).collect();

        let group_roots: Vec<_> = filters.groups.iter().map(|group| group.root).collect();
        let prepared_groups: HashMap<_, _> = tasks.groups.keys().map(|&group| (group_roots[group], group)).collect();
        effect_bindings.0.retain(|id, _| match *id {
            EffectId::Backdrop => true,
            EffectId::Blur(root, _) => tasks.backdrops.contains_key(&root),
            EffectId::Mask(root) => prepared_groups.get(&root).is_some_and(|group| tasks.image_masks.contains_key(group)),
            EffectId::Filter(root, operation, pass) => prepared_groups.get(&root).and_then(|group| tasks.groups[group].get(operation))
                .is_some_and(|passes| pass < passes.len()),
        });
        prepared.0.insert(entity, PreparedView {
            size, viewport, format, space, entities, effect_members, group_roots, effect_draws, image_sizes,
            bindings: std::sync::Mutex::new(effect_bindings), cached_mask_paints, cached_chain, steps, tasks, clips, layers, backdrop_scratch, masks, outputs,
            css_pipeline, target_pipeline, mask_pipeline,
        });
    }
    prepared.0.retain(|entity, _| live_views.contains(entity));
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

    fn scratch(&self) -> &'a TextureView {
        match self {
            Self::View(view) => view.main_texture_other_view(),
            Self::Layer { other, .. } => other.expect("nested filter requires a second capture texture"),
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum EffectId {
    Backdrop,
    Blur(Entity, bool),
    Filter(Entity, usize, usize),
    Mask(Entity),
}

#[derive(Default)]
struct EffectBindings(HashMap<EffectId, EffectBinding>);

struct EffectBinding {
    params: Params,
    uniform: UniformBuffer<Params>,
    groups: smallvec::SmallVec<[([TextureViewId; 3], BindGroup); 2]>,
}

struct Renderer<'a> {
    world: &'a World,
    view: Entity,
    phase: &'a SortedRenderPhase<TransparentUi>,
    camera: &'a ExtractedCamera,

    prepared: &'a PreparedView,
    settings: &'a FilterPipeline,
    css_pipeline: Option<&'a RenderPipeline>,
    target_pipeline: Option<&'a RenderPipeline>,
    mask_pipeline: Option<&'a RenderPipeline>,
    images: &'a RenderAssets<GpuImage>,
    cache: &'a PipelineCache,
    device: &'a RenderDevice,
    queue: &'a RenderQueue,
}

impl Renderer<'_> {
    fn effect(&self, ctx: &mut RenderContext, inputs: [&TextureView; 3],
        target: &TextureView, original: Option<&TextureView>, size: UVec2, params: Params, pipeline: &RenderPipeline, scissor: Option<[u32; 4]>,
        clip: Option<&EffectVertices>, id: EffectId, bindings: &mut EffectBindings) {
        let mut bind = |id, params, inputs: [&TextureView; 3]| {
            let entry = bindings.0.entry(id).or_insert_with(|| {

                let mut uniform = UniformBuffer::from(params);
                uniform.write_buffer(self.device, self.queue);
                EffectBinding { params, uniform, groups: Default::default() }
            });
            if entry.params != params {
                entry.params = params;
                entry.uniform.set(params);
                entry.uniform.write_buffer(self.device, self.queue);
            }
            let views = inputs.map(TextureView::id);
            if let Some((_, group)) = entry.groups.iter().find(|(key, _)| *key == views) {
                return group.clone();
            }

            let layout = self.cache.get_bind_group_layout(&self.settings.layout);
            let group = self.device.create_bind_group("ui_filter", &layout,
                &BindGroupEntries::sequential((inputs[0], inputs[1], inputs[2], entry.uniform.binding().unwrap())));
            if entry.groups.len() == 2 { entry.groups.remove(0); }
            entry.groups.push((views, group.clone()));
            group
        };
        let bind_group = bind(id, params, inputs);
        let backdrop = (clip.is_some() && scissor.is_none())
            .then(|| bind(EffectId::Backdrop, Params::copy_backdrop(), [inputs[2]; 3]));

        let attachments = [Some(target), original].map(|view| view.map(|view| RenderPassColorAttachment {
            view, depth_slice: None, resolve_target: None,
            ops: Operations {
                load: if scissor.is_some() && !params.is_intermediate() { LoadOp::Load } else { LoadOp::Clear(bevy_color::LinearRgba::NONE.into()) },
                store: StoreOp::Store,
            },
        }));
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("ui_filter_effect"),
            color_attachments: &attachments[..1 + usize::from(original.is_some())],
            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
        });
        pass.set_render_pipeline(pipeline);
        pass.set_viewport(0., 0., size.x as f32, size.y as f32, 0., 1.);
        if let Some([x, y, width, height]) = scissor {
            pass.set_scissor_rect(x, y, width, height);
        }
        // A clipped backdrop composite writes to the alternate target. Copy the
        // old target first; the effect draw then touches only the clip geometry.
        if let Some(backdrop) = &backdrop {
            pass.set_bind_group(0, backdrop, &[]);
            pass.set_vertex_buffer(0, self.settings.fullscreen.buffer.slice(..));
            pass.draw(0..self.settings.fullscreen.count(), 0..1);
        }
        let vertices = clip.unwrap_or(&self.settings.fullscreen);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.set_vertex_buffer(0, vertices.buffer.slice(..));
        pass.draw(0..vertices.count(), 0..1);
    }

    fn clear(&self, ctx: &mut RenderContext, target: &TextureView) {
        let _pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("ui_filter_clear"),
            color_attachments: &[Some(RenderPassColorAttachment { view: target, depth_slice: None, resolve_target: None,
                ops: Operations { load: LoadOp::Clear(bevy_color::LinearRgba::NONE.into()), store: StoreOp::Store } })],
            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
        });
    }

    fn render(&self, ctx: &mut RenderContext, steps: &[Step], target: &mut Surface, level: usize,
        bindings: &mut EffectBindings) {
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
                Step::BackdropBlur(entity) => {
                    let (Some(blur), Some(scratch), Some(pipeline)) = (
                        self.prepared.tasks.backdrops.get(entity), &self.prepared.backdrop_scratch, self.target_pipeline,
                    ) else { continue; };
                    let ([horizontal, original], capture_id) = scratch;
                    let Some(capture) = self.cache.get_render_pipeline(*capture_id) else { continue; };
                    let horizontal = &horizontal.default_view;
                    let original = &original.default_view;
                    let source = target.current();
                    self.effect(ctx, [source; 3], horizontal, Some(original), blur.passes.scratch_size, blur.passes.horizontal,
                        capture, None, None, EffectId::Blur(*entity, false), bindings);
                    self.effect(ctx, [horizontal, horizontal, original], source, None, self.prepared.size, blur.passes.composite,
                        pipeline, Some(blur.passes.scissor), Some(&blur.clip), EffectId::Blur(*entity, true), bindings);
                }
                Step::Filter { group, children } => {
                    let Some(tasks) = self.prepared.tasks.groups.get(group) else { continue };
                    let mask = if let Some(mask) = self.prepared.tasks.image_masks.get(group) {
                        let (Some(image), Some(pipeline)) = (self.images.get(mask.image), self.mask_pipeline) else { continue };
                        Some((mask, image, pipeline))
                    } else {
                        None
                    };
                    if !tasks.is_empty() && (self.css_pipeline.is_none() || (mask.is_none() && self.target_pipeline.is_none())) {
                        // Keep rendering unmasked subtrees while a filter pipeline is compiling.
                        // A masked group must never flash its unmasked paint instead.
                        if mask.is_none() {
                            self.render(ctx, children, target, level + 1, bindings);
                        }
                        continue;
                    }
                    let scissor = tasks.last().and_then(|passes| passes.last())
                        .filter(|pass| pass.target == Slot::Destination).and_then(|pass| pass.scissor);
                    if matches!(scissor, Some([_, _, 0, _] | [_, _, _, 0])) { continue; }
                    let layer = &self.prepared.layers[level];
                    if let (Some(paint), Some((mask, image, pipeline))) = (self.prepared.cached_mask_paints.get(group), mask) {
                        let [x, y, width, height] = paint.key.scissor;
                        if !paint.valid.load(Relaxed) {
                            let Some(index) = single_draw(children) else { continue; };
                            if self.phase.items[index].batch_range().is_empty() { continue; }
                            let mut capture = Surface::Layer { current: &layer.source.default_view, other: None };
                            self.clear(ctx, capture.current());
                            self.render(ctx, children, &mut capture, level + 1, bindings);
                            ctx.command_encoder().copy_texture_to_texture(
                                TexelCopyTextureInfo { origin: Origin3d { x, y, z: 0 }, ..layer.source.texture.as_image_copy() },
                                paint.texture.texture.as_image_copy(),
                                Extent3d { width, height, depth_or_array_layers: 1 },
                            );
                            paint.valid.store(true, Relaxed);
                        }
                        let paint = &paint.texture.default_view;
                        self.effect(ctx, [paint, &image.texture_view, paint], target.current(), None, self.prepared.size,
                            mask.params.with_capture_origin(x, y), pipeline, Some(mask.scissor), self.prepared.clips.get(group),
                            EffectId::Mask(self.prepared.group_roots[*group]), bindings);
                        continue;
                    }
                    let mut capture = Surface::Layer {
                        current: &layer.source.default_view,
                        other: layer.other.as_ref().map(|t| &t.default_view),
                    };
                    let retained = self.prepared.cached_chain.as_ref().filter(|chain| chain.group == *group);
                    let reuse = retained.is_some_and(|chain| chain.valid.load(Relaxed));
                    #[cfg(debug_assertions)]
                    if let Some(chain) = retained { chain.reused.store(reuse, Relaxed); }
                    if !reuse {
                        self.clear(ctx, capture.current());
                        self.render(ctx, children, &mut capture, level + 1, bindings);
                    }
                    let (backdrop, destination) = if mask.is_some() {
                        // Intermediate effects don't sample a backdrop. The final mask pass
                        // blends only the masked rectangle into the existing target.
                        (capture.current(), capture.current())
                    } else if scissor.is_some() {
                        // Keep the live target (including pixels outside the clip). Only the
                        // affected backdrop needs a snapshot for exact two-step CSS blending.
                        let scratch = target.scratch();
                        self.effect(ctx, [target.current(); 3], scratch, None, self.prepared.size,
                            Params::copy_backdrop(), self.target_pipeline.unwrap(), scissor, None,
                            EffectId::Backdrop, bindings);
                        (scratch, target.current())
                    } else {
                        target.composite_views()
                    };
                    for (i, passes) in tasks.iter().enumerate() {
                        let view = |slot| match slot {
                            Slot::Source if i == 0 => capture.current(),
                            Slot::Source => &self.prepared.outputs[(i - 1) % 2].default_view,
                            Slot::Output => &self.prepared.outputs[i % 2].default_view,
                            Slot::Destination => destination,
                            Slot::Mask0 | Slot::Mask1 => &self.prepared.masks.as_ref()
                                .expect("blur tasks have mask storage")[usize::from(slot == Slot::Mask1)].default_view,
                        };
                        for (pass_index, pass) in passes.iter().enumerate() {
                            if reuse && pass.target != Slot::Destination { continue; }
                            let pipeline = if pass.target == Slot::Destination { self.target_pipeline } else { self.css_pipeline }.unwrap();
                            self.effect(ctx, [view(pass.source), view(pass.secondary), backdrop], view(pass.target), None,
                                pass.size, pass.params, pipeline, pass.scissor,
                                if pass.target == Slot::Destination { self.prepared.clips.get(group) } else { None },
                                EffectId::Filter(self.prepared.group_roots[*group], i, pass_index), bindings);
                        }
                    }
                    if !reuse && let Some(chain) = retained && let Some(index) = single_draw(children) {
                        let draw = &self.phase.items[index];
                        chain.valid.store(!draw.batch_range().is_empty() && self.cache.get_render_pipeline(draw.pipeline).is_some(), Relaxed);
                    }
                    if let Some((mask, image, pipeline)) = mask {

                        let source = if tasks.is_empty() {
                            capture.current()
                        } else {
                            &self.prepared.outputs[(tasks.len() - 1) % 2].default_view
                        };
                        self.effect(ctx, [source, &image.texture_view, source], target.current(), None, self.prepared.size,
                            mask.params, pipeline, Some(mask.scissor), self.prepared.clips.get(group),
                            EffectId::Mask(self.prepared.group_roots[*group]), bindings);
                    }
                }
            }
        }
    }
}

/// Returns whether the view uses subtree effects. All GPU resources and extra
/// passes live exclusively in the renderer.
pub(crate) fn render_filters(world: &World, view: Entity, phase: &SortedRenderPhase<TransparentUi>,
    camera: &ExtractedCamera, target: &ViewTarget, ctx: &mut RenderContext) -> bool {
    let Some(prepared) = world.get_resource::<PreparedFilters>().and_then(|prepared| prepared.0.get(&view)) else { return false; };

    let cache = world.resource::<PipelineCache>();
    let css_pipeline = cache.get_render_pipeline(prepared.css_pipeline);
    let target_pipeline = cache.get_render_pipeline(prepared.target_pipeline);
    let mask_pipeline = prepared.mask_pipeline.and_then(|id| cache.get_render_pipeline(id));
    let attachment = target.get_unsampled_color_attachment();
    if matches!(attachment.ops.load, LoadOp::Clear(_)) {
        let _clear = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("ui_filter_view_clear"), color_attachments: &[Some(attachment)],
            depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
        });
    }
    // Each render view owns its bindings and is encoded once by the UI pass.
    // Never block the browser page thread on a cache lock.
    let mut bindings = prepared.bindings.try_lock().expect("UI view bindings are only used by their render pass");
    Renderer { world, view, phase, camera, prepared,
        settings: world.resource::<FilterPipeline>(), css_pipeline, target_pipeline, mask_pipeline, cache,
        images: world.resource::<RenderAssets<GpuImage>>(),
        device: world.resource::<RenderDevice>(), queue: world.resource::<RenderQueue>(),
    }.render(ctx, &prepared.steps, &mut Surface::View(target), 0, &mut bindings);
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
            operations: vec![UiFilterOperation::default()], scale_factor: 1.0, clip: None, mask: None }
    }
    #[test]
    fn mask_raster_resolution_does_not_change_intrinsic_tile_size() {
        use crate::ui_filter::ExtractedUiMask;
        use bevy_math::Affine2;
        use bevy_ui::{BackgroundRepeat, UiMaskSize};

        let mut layer = group(1, &[1]);
        layer.operations.clear();
        layer.scale_factor = 2.0;
        let source = AssetId::default();
        let raster = bevy_asset::Assets::<Image>::default().reserve_handle().id();
        layer.mask = Some(ExtractedUiMask {
            image: raster, source, transform: Affine2::from_translation(Vec2::splat(40.0)),
            box_size: Vec2::splat(80.0), position: Vec2::splat(0.5),
            size: UiMaskSize::Auto, repeat: BackgroundRepeat::NoRepeat,
        });
        let filters = ExtractedUiFilters { groups: vec![layer] };
        let viewport = Rect::new(0.0, 0.0, 80.0, 80.0);
        let mut tasks = Tasks::default();
        tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, UVec2::splat(80), viewport, None,
            &|id| if id == source { Some(UVec2::new(9, 7)) } else { Some(UVec2::new(18, 14)) }, &|_| None);
        assert_eq!(tasks.image_masks[&0].image, raster);
        assert_eq!(tasks.image_masks[&0].scissor, [0, 0, 80, 80]);
        assert!(tasks.image_masks[&0].params.tile().abs_diff_eq(Vec2::new(18.0, 14.0), 1e-5));
    }

    #[test]
    fn filter_layers_follow_resolved_srgb_space_including_nested_groups() {
        let mut outer = group(1, &[1, 2]);
        outer.operations = vec![UiFilterOperation::default(), UiFilterOperation::default()];
        let filters = ExtractedUiFilters { groups: vec![outer, group(2, &[2])] };
        let steps = plan(&[entity(1), entity(2)], &filters, None, &|_| false);
        let [Step::Filter { group, children }] = steps.as_slice() else { panic!("missing outer group") };
        for (space, expected_source, expected_nested_backdrop) in [
            (Some(CompositingSpace::Srgb), 1, 1),
            (None, 0, 0),
            (Some(CompositingSpace::Oklab), 0, 0),
        ] {
            let mut tasks = Tasks::default();
            let viewport = Rect::new(0., 0., 100., 100.);
            tasks.prepare_group(*group, children, &filters, UVec2::splat(100), viewport, space,
                &|_| None, &|_| Some(Rect::new(10., 10., 20., 20.)));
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
    fn opacity_is_one_composite_pass_after_nested_content_and_shadow() {
        let mut outer = group(1, &[1, 2, 3]);
        outer.operations = vec![UiFilterOperation::default(), UiFilterOperation::Opacity(0.5)];
        let mut inner = group(2, &[2, 3]);
        inner.operations = vec![UiFilterOperation::Opacity(0.25)];
        let filters = ExtractedUiFilters { groups: vec![outer, inner] };
        let steps = plan(&[entity(1), entity(2), entity(3)], &filters, None, &|_| false);
        let [Step::Filter { group, children }] = steps.as_slice() else { panic!("missing outer group") };
        assert_eq!(children, &vec![Step::Draw(0..1), Step::Filter { group: 1, children: vec![Step::Draw(1..3)] }]);
        let mut tasks = Tasks::default();
        let viewport = Rect::new(0., 0., 100., 100.);
        tasks.prepare_group(*group, children, &filters, UVec2::splat(100), viewport,
            Some(CompositingSpace::Srgb), &|_| None, &|_| Some(Rect::new(10., 10., 20., 20.)));
        let inner = &tasks.groups[&1][0];
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].params.mode, 5);
        assert_eq!(inner[0].params.color.w, 0.25);
        let outer = &tasks.groups[&0];
        assert!(outer[0].last().unwrap().target == Slot::Output);
        assert_eq!(outer[1].len(), 1);
        assert!(outer[1][0].target == Slot::Destination);
        assert_eq!(outer[1][0].params.mode, 5);
        assert_eq!(outer[1][0].params.color.w, 0.5);
    }

    #[test]
    fn opacity_clamps_and_intermediate_pass_keeps_bounds() {
        for (opacity, expected) in [(-1., 0.), (0., 0.), (1., 1.), (2., 1.), (f32::NAN, 1.)] {
            let mut filter = group(1, &[1]);
            filter.operations = vec![UiFilterOperation::Opacity(opacity), UiFilterOperation::Opacity(1.)];
            let filters = ExtractedUiFilters { groups: vec![filter] };
            let mut tasks = Tasks::default();
            let bounds = Rect::new(10., 10., 20., 20.);
            let coverage = tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, UVec2::splat(100),
                Rect::new(0., 0., 100., 100.), None, &|_| None, &|_| Some(bounds));
            assert_eq!(coverage, bounds);
            let pass = &tasks.groups[&0][0][0];
            assert_eq!(pass.params.mode, 4);
            assert_eq!(pass.params.color.w, expected);
            assert!(pass.target == Slot::Output);
            assert_eq!(tasks.mask_size, UVec2::ZERO);
        }
    }

    #[test]
    fn css_drop_shadow_blur_radius_maps_to_webrender_sigma() {
        assert_eq!(css_drop_shadow_sigma(4.0, 1.0), 4.0);
        assert_eq!(css_drop_shadow_sigma(4.0, 2.0), 8.0);
        assert_eq!(css_drop_shadow_sigma(-1.0, 1.0), 0.0);
    }

    #[test]
    fn tree_glow_composites_only_paint_and_shadow_pixels() {
        let mut trace = group(1, &[1]);
        trace.operations = [1., 3.].map(|blur_radius| UiFilterOperation::DropShadow {
            offset: Vec2::ZERO, blur_radius, color: bevy_color::Color::WHITE,
        }).into();
        let filters = ExtractedUiFilters { groups: vec![trace] };
        let size = UVec2::new(1920, 1080);
        let viewport = Rect::new(10., 20., 1920., 1080.);
        let mut tasks = Tasks::default();
        tasks.prepare_group(0, &[Step::Draw(0..1)], &filters, size, viewport, None,
            &|_| None, &|_| Some(Rect::new(4.5, 35., 324., 635.25)));
        assert_eq!(tasks.exclusive_chain(), Some(0));
        let chain = &tasks.groups[&0];
        let pixels = chain.iter().map(|passes| {
            let pass = passes.last().unwrap();
            let [_, _, width, height] = pass.scissor.unwrap_or([0, 0, pass.size.x, pass.size.y]);
            width * height
        }).sum::<u32>();
        assert_eq!(pixels, 326 * 607 + 336 * 625);
        assert_eq!(chain[1].last().unwrap().scissor, Some([10, 43, 336, 625]));
        tasks.groups.insert(1, vec![]);
        assert_eq!(tasks.exclusive_chain(), Some(0), "mask-only siblings do not touch filter scratch");
        tasks.groups.insert(1, vec![shadow_passes(size, viewport, filters.groups[0].operations[0], 1., true,
            ShadowTarget::Backdrop { clip: viewport, space: None })]);
        assert_eq!(tasks.exclusive_chain(), None, "a second blur overwrites shared masks");
    }

    #[test]
    fn transparent_parent_uses_queued_paint_for_the_blur_grid() {
        let mut parent = group(1, &[1, 2]);
        parent.operations = vec![UiFilterOperation::DropShadow {
            offset: Vec2::ZERO, blur_radius: 5.01, color: bevy_color::Color::BLACK,
        }];
        let filters = ExtractedUiFilters { groups: vec![parent] };
        // Only the child paints. Its parent's layout and the viewport are larger.
        let steps = plan(&[entity(2)], &filters, None, &|_| false);
        let [Step::Filter { group, children }] = steps.as_slice() else { panic!("missing filtered child") };
        let size = UVec2::splat(500);
        let viewport = Rect::new(13., 11., 413., 411.);
        let mut tasks = Tasks::default();
        let coverage = tasks.prepare_group(*group, children, &filters, size, viewport, None, &|_| None, &|_| {
            Some(Rect::new(20., 20., 120., 120.))
        });
        assert_eq!(tasks.mask_size, UVec2::splat(66));
        assert!(coverage.min.abs_diff_eq(Vec2::new(17.97, 15.97), 0.0001));
        assert!(coverage.max.abs_diff_eq(Vec2::new(148.03, 146.03), 0.0001));

        // Only an actual draw with unknown geometry falls back to the viewport.
        let mut tasks = Tasks::default();
        assert_eq!(tasks.prepare_group(*group, children, &filters, size, viewport, None, &|_| None, &|_| None), viewport);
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
        let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module).unwrap();
        let check_webgl_selects = |function: &naga::Function, info: &naga::valid::FunctionInfo| {
            for (handle, expression) in function.expressions.iter() {
                if let naga::Expression::Select { condition, .. } = *expression {
                    assert!(
                        !matches!(info[condition].ty.inner_with(&module.types), naga::TypeInner::Vector { .. })
                            || matches!(info[handle].ty.inner_with(&module.types), naga::TypeInner::Vector { scalar, .. } if scalar.kind == naga::ScalarKind::Float),
                        "{} uses a vector select that Naga lowers to an unsupported GLSL ES 3.00 mix",
                        function.name.as_deref().unwrap_or("entry point"),
                    );
                }
            }
        };
        for (handle, function) in module.functions.iter() {
            check_webgl_selects(function, &info[handle]);
        }
        for (index, entry) in module.entry_points.iter().enumerate() {
            check_webgl_selects(&entry.function, info.get_entry_point(index));
        }
        let (_, params) = module.types.iter().find(|(_, ty)| ty.name.as_deref() == Some("Params")).unwrap();
        let naga::TypeInner::Struct { span, .. } = params.inner else { panic!("Params is not a struct") };
        assert_eq!(u64::from(span), <Params as ShaderType>::min_size().get());
    }

    #[test]
    fn nested_groups_capture_each_item_once_and_preserve_unfiltered_order() {
        let filters = ExtractedUiFilters { groups: vec![group(2, &[2, 3, 4]), group(3, &[3, 4])] };
        let items = [1, 2, 3, 4, 5].map(entity);
        let steps = plan(&items, &filters, None, &|_| false);
        assert_eq!(steps, vec![Step::Draw(0..1), Step::Filter { group: 0, children: vec![
            Step::Draw(1..2), Step::Filter { group: 1, children: vec![Step::Draw(2..4)] }]
        }, Step::Draw(4..5)]);
        assert_eq!(depth(&steps), 2);
    }
    #[test]
    fn noncontiguous_members_do_not_capture_unrelated_items() {
        let filters = ExtractedUiFilters { groups: vec![group(1, &[1, 3])] };
        assert_eq!(plan(&[1, 2, 3].map(entity), &filters, None, &|_| false), vec![
            Step::Filter { group: 0, children: vec![Step::Draw(0..1), Step::Draw(2..3)] }, Step::Draw(1..2)]);
    }
    #[test]
    fn backdrop_markers_split_draws_at_the_node_slot_even_without_node_paint() {
        let items = [1, 2, 3, 3, 4].map(entity);
        let is_backdrop = |index| matches!(index, 1 | 2);
        assert_eq!(plan(&items, &ExtractedUiFilters::default(), None, &is_backdrop), vec![
            Step::Draw(0..1), Step::BackdropBlur(entity(2)), Step::BackdropBlur(entity(3)), Step::Draw(3..5),
        ]);
        let filters = ExtractedUiFilters { groups: vec![group(1, &[1, 2, 3])] };
        assert_eq!(plan(&items, &filters, None, &is_backdrop), vec![
            Step::Filter { group: 0, children: vec![Step::Draw(0..1), Step::BackdropBlur(entity(2)),
                Step::BackdropBlur(entity(3)), Step::Draw(3..4)] }, Step::Draw(4..5),
        ]);
    }

    #[test]
    fn no_filter_is_a_single_unchanged_phase_range() {
        assert_eq!(plan(&[entity(1), entity(2)], &ExtractedUiFilters::default(), None, &|_| false), vec![Step::Draw(0..2)]);
    }
}
