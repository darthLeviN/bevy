//! Extraction and ordering plans for subtree UI filters.

use bevy_asset::AssetId;
use bevy_camera::visibility::InheritedVisibility;
use bevy_ecs::{
    entity::{EntityHashMap, EntityHashSet},
    prelude::{Changed, ChildOf, Component, Entity, Local, Or, Query, RemovedComponents, Res, ResMut, Resource, With},
    system::SystemParam,
};
use bevy_image::Image;
use bevy_math::{Affine2, FloatOrd, Rect, Vec2};

use bevy_render::{
    render_phase::{DrawFunctions, PhaseItemExtraIndex, ViewSortedRenderPhases},
    render_resource::CachedRenderPipelineId,
    sync_world::MainEntity,
    view::ExtractedView,
    Extract,
};
use bevy_ui::{
    BackgroundRepeat, CalculatedClip, ComputedNode, ComputedStackIndex, ComputedUiTargetCamera,
    Display, Node, ResolvedBorderRadius, UiBackdropBlur, UiFilter, UiFilterOperation,
    UiGlobalTransform, UiMask, UiMaskRaster, UiMaskSize, UiOpacity, UiStack,
};

use crate::{
    box_shadow::ExtractedBoxShadows, clipping::ClipMesh, gradient::ExtractedGradients,
    ui_material::UiMaterial, ui_material_pipeline::ExtractedUiMaterialNodes,
    ui_texture_slice_pipeline::ExtractedUiTextureSlices, ExtractedUiItem, ExtractedUiNode,
    stack_z_offsets, DrawUi, ExtractedUiNodes, TransparentUi, UiCameraMap, UiCameraView,
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BackdropBlur {
    pub sigma: f32,
    pub size: Vec2,
    pub radius: ResolvedBorderRadius,
    pub inverse: Affine2,
    pub clip: CalculatedClip,
    pub(super) camera: Entity,
    pub(super) stack_index: u32,
}

#[derive(Resource, Default)]
pub(crate) struct ExtractedBackdropBlurs(pub EntityHashMap<BackdropBlur>);

fn backdrop_sigma(value: f32, scale: f32) -> Option<f32> {
    if !value.is_finite() || !scale.is_finite() || scale <= 0.0 { return None; }
    let sigma = (value * scale).min(100.0);
    (sigma > 0.0).then_some(sigma)
}

pub(crate) fn extract_backdrop_blurs(
    mut extracted: ResMut<ExtractedBackdropBlurs>,
    mut next: Local<EntityHashMap<BackdropBlur>>,
    cameras: Extract<UiCameraMap>,
    nodes: Extract<Query<(
        Entity, &UiBackdropBlur, &ComputedNode, &ComputedStackIndex, &UiGlobalTransform,
        &ComputedUiTargetCamera, &InheritedVisibility, &Node, Option<&CalculatedClip>,
    )>>,
) {
    let mut mapper = cameras.get_mapper();
    next.clear();
    for (entity, blur, computed, stack, transform, camera, visibility, node, clip) in &nodes {
        if !filter_group_is_renderable(true, Some(computed), Some(visibility), Some(node), clip) { continue; }
        let size = computed.size();
        if !size.is_finite() || size.min_element() <= 0.0 { continue; }
        let Some(sigma) = backdrop_sigma(blur.0, computed.inverse_scale_factor().recip()) else { continue; };
        let Some(inverse) = transform.try_inverse().filter(|inverse| inverse.is_finite()) else { continue; };
        let Some(camera) = mapper.map(camera) else { continue; };
        let clip = clip.cloned().unwrap_or_default().with_rect(Rect::from_center_size(Vec2::ZERO, size), transform);
        next.insert(entity, BackdropBlur {
            sigma, size, radius: computed.border_radius(), inverse, clip, camera, stack_index: stack.0,
        });
    }
    if extracted.0 != *next { core::mem::swap(&mut extracted.0, &mut *next); }
}

pub(crate) fn queue_backdrop_blurs(
    blurs: Res<ExtractedBackdropBlurs>,
    cameras: Query<&UiCameraView>,
    views: Query<&ExtractedView>,
    draw_functions: Res<DrawFunctions<TransparentUi>>,
    mut phases: ResMut<ViewSortedRenderPhases<TransparentUi>>,
) {
    if blurs.0.is_empty() { return; }
    let draw_function = draw_functions.read().id::<DrawUi>();
    for (&entity, blur) in &blurs.0 {
        let Ok(camera) = cameras.get(blur.camera) else { continue; };
        let Ok(view) = views.get(camera.0) else { continue; };
        let Some(phase) = phases.get_mut(&view.retained_view_entity) else { continue; };
        // A paint-free phase item is also a batching barrier. The phase key
        // includes the main entity, so no render entity allocation is needed.
        phase.add_transient(TransparentUi {
            entity: (Entity::PLACEHOLDER, entity.into()),
            sort_key: FloatOrd(blur.stack_index as f32 + stack_z_offsets::BACKDROP_BLUR),
            pipeline: CachedRenderPipelineId::INVALID,
            draw_function,
            batch_range: 0..0,
            extra_index: PhaseItemExtraIndex::None,
            indexed: false,
        });
    }
}

/// Render-world description of one filtered UI subtree.
///
/// `members` are existing UI entities in back-to-front stack order. The plan is
/// render-only: it does not create or modify entities in either ECS world.
#[derive(Clone, Debug, PartialEq)]
pub struct UiFilterGroup {
    /// Existing node carrying the filter.
    pub root: Entity,
    /// Existing subtree members, in UI render-stack order.
    pub members: Vec<Entity>,
    /// Ordered operations to apply to the rendered group.
    pub operations: Vec<UiFilterOperation>,
    /// Logical-to-physical scale for resolving filter lengths.
    pub scale_factor: f32,
    /// Inherited ancestor clip geometry in camera-local physical coordinates.
    /// The root's own overflow clip is not included.
    pub clip: Option<CalculatedClip>,
    /// Image mask applied after the composited operations, if specified.
    pub mask: Option<ExtractedUiMask>,
}

/// A mask image and its positioning box in camera-local physical coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExtractedUiMask {
    pub(crate) image: AssetId<Image>,
    pub(crate) source: AssetId<Image>,
    pub(crate) transform: Affine2,
    pub(crate) box_size: Vec2,
    pub(crate) position: Vec2,
    pub(crate) size: UiMaskSize,
    pub(crate) repeat: BackgroundRepeat,
}

impl ExtractedUiMask {
    pub(crate) fn bounds(self) -> Option<Rect> {
        if self.box_size.is_finite() && self.box_size.min_element() > 0.0 {
            quad_bounds(self.transform, Rect::from_center_size(Vec2::ZERO, self.box_size), None)
        } else {
            None
        }
    }
}

#[cfg(debug_assertions)]
pub use crate::ui_filter_render::reused_filter_image;

/// Allow retaining intermediate filter results for an asset-backed `ImageNode`.
/// Only use for images updated through `Assets<Image>`, never a camera target
/// or an image whose pixels are written directly by the GPU.
#[derive(Component)]
pub struct CacheUiFilterImage;

#[derive(Resource, Default)]
pub(crate) struct CacheableFilterImages(pub EntityHashMap<AssetId<Image>>);

/// Per-frame UI filter groups extracted from the existing UI hierarchy.
#[derive(Resource, Default)]
pub struct ExtractedUiFilters {
    /// Groups sorted by their root's position in the UI stack.
    pub groups: Vec<UiFilterGroup>,
}

impl ExtractedUiFilters {
    /// Returns whether two UI entities have identical membership in every
    /// extracted filter group. This is the batching equivalence relation: a
    /// change in any ancestor or nested-filter membership is a barrier.
    pub fn same_group(&self, a: Entity, b: Entity) -> bool {
        self.groups.iter().all(|group| {
            group.members.contains(&a) == group.members.contains(&b)
        })
    }
}

#[derive(Clone, PartialEq)]
struct FilterNode {
    entity: Entity,
    parent: Option<Entity>,
    operations: Vec<UiFilterOperation>,
    scale_factor: f32,
    clip: Option<CalculatedClip>,
    mask: Option<ExtractedUiMask>,
    eligible: bool,
}


/// Builds subtree membership without changing the source stack or hierarchy.
fn build_filter_groups_from_parents(
    stack: &[Entity], nodes: &[FilterNode], parents: &EntityHashMap<Option<Entity>>,
) -> Vec<UiFilterGroup> {
    let mut groups = Vec::new();
    for node in nodes.iter().filter(|node| node.eligible && (!node.operations.is_empty() || node.mask.is_some())) {
        let root = node.entity;

        let mut members = Vec::new();
        for &entity in stack {
            let mut current = Some(entity);
            while let Some(candidate) = current {

                if candidate == root {
                    members.push(entity);
                    break;
                }
                current = parents.get(&candidate).copied().flatten();
            }
        }
        if !members.is_empty() {
            groups.push(UiFilterGroup {
                root,
                members,
                operations: node.operations.clone(),
                scale_factor: node.scale_factor,
                clip: node.clip.clone(),
                mask: node.mask,
            });
        }
    }

    groups.sort_by_key(|group| {
        stack
            .iter()
            .position(|entity| *entity == group.root)
            .unwrap_or(usize::MAX)
    });
    groups
}

#[cfg(test)]
fn build_filter_groups(stack: &[Entity], nodes: &[FilterNode]) -> Vec<UiFilterGroup> {
    let parents = nodes.iter().map(|node| (node.entity, node.parent)).collect();
    build_filter_groups_from_parents(stack, nodes, &parents)
}

#[derive(Default)]
pub(crate) struct FilterExtractionCache {
    stack: Vec<Entity>,
    ancestry: EntityHashSet,
    effects: Vec<FilterNode>,
    next_effects: Vec<FilterNode>,
}

impl FilterExtractionCache {
    fn reusable(&self, stack: &[Entity], hierarchy_changed: bool) -> bool {
        !hierarchy_changed && self.stack == stack && self.effects == self.next_effects
    }
}

#[derive(Resource, Default)]
pub(crate) struct ExtractedMaterialBounds(EntityHashMap<(MainEntity, Option<Rect>)>);

pub(crate) fn clear_material_bounds(mut bounds: ResMut<ExtractedMaterialBounds>) {
    bounds.0.clear();
}

pub(crate) fn extract_material_bounds<M: UiMaterial>(
    filters: Extract<Query<&UiFilter>>,
    opacities: Extract<Query<&UiOpacity>>,
    masks: Extract<Query<&UiMask>>,
    materials: Res<ExtractedUiMaterialNodes<M>>,
    mut bounds: ResMut<ExtractedMaterialBounds>,
) {
    if !filters.iter().any(|filter| !filter.is_empty())
        && !opacities.iter().any(opacity_is_active)
        && !masks.iter().any(|mask| mask.image.is_some())
    {
        return;
    }
    for (main, (_, items)) in &materials.uinodes {
        for (render, item) in items.iter() {
            bounds.0.insert(*render, (*main, quad_bounds(
                item.transform, Rect::from_center_size(Vec2::ZERO, item.rect.size()), item.clip.as_ref(),
            )));
        }
    }
}

/// Extracts filter membership from the existing UI hierarchy.
pub(crate) fn extract_ui_filters(
    mut extracted: ResMut<ExtractedUiFilters>,
    mut images: ResMut<CacheableFilterImages>,
    cacheable: Extract<Query<(Entity, &bevy_ui::widget::ImageNode), With<CacheUiFilterImage>>>,
    stack: Extract<Res<UiStack>>,
    parents: Extract<Query<(Entity, &ChildOf)>>,
    changed_parents: Extract<Query<Entity, Changed<ChildOf>>>,
    mut removed_parents: Extract<RemovedComponents<ChildOf>>,
    nodes: Extract<
        Query<(
            Entity,
            Option<&ChildOf>,
            Option<&UiFilter>,
            Option<&UiOpacity>,
            Option<&UiMask>,
            Option<&UiMaskRaster>,
            Option<&UiGlobalTransform>,
            Option<&ComputedNode>,
            Option<&InheritedVisibility>,
            Option<&Node>,
            Option<&CalculatedClip>,
        ), Or<(With<UiFilter>, With<UiOpacity>, With<UiMask>)>>,
    >,

    mut cache: Local<FilterExtractionCache>,
) {
    if cacheable.iter().count() != images.0.len()
        || cacheable.iter().any(|(entity, image)| images.0.get(&entity) != Some(&image.image.id()))
    {
        images.0.clear();
        images.0.extend(cacheable.iter().map(|(entity, image)| (entity, image.image.id())));
    }
    let cache = &mut *cache;
    let removals = removed_parents.read().fold(false, |changed, entity| changed | cache.ancestry.contains(&entity));
    let hierarchy_changed = removals || changed_parents.iter().any(|entity| cache.ancestry.contains(&entity));
    cache.next_effects.clear();
    cache.next_effects.extend(nodes.iter().filter_map(
            |(entity, parent, filter, opacity, mask, raster, transform, computed, visibility, node, clip)| {
                let operations = filter_operations(filter, opacity);
                let mask = mask.and_then(|mask| {
                    let source = mask.image.as_ref()?.id();
                    let image = raster.filter(|raster| raster.source.id() == source)
                        .map_or(source, |raster| raster.image.id());
                    Some(ExtractedUiMask {
                        image, source,
                        transform: transform?.into(),
                        box_size: computed?.size(),
                        position: mask.position.0,
                        size: mask.size,
                        repeat: mask.repeat,
                    })
                });
                if operations.is_empty() && mask.is_none() { return None; }
                let scale_factor = computed.map_or(1.0, |computed| computed.inverse_scale_factor.recip());

                Some(FilterNode {
                    entity,
                    parent: parent.map(ChildOf::parent),
                    operations,
                    scale_factor,
                    clip: clip.cloned(),
                    mask,
                    eligible: filter_group_is_renderable(
                        true,
                        computed,
                        visibility,
                        node,
                        clip,
                    ),
                })
            },
        ));
    if cache.next_effects.is_empty() {
        if !extracted.groups.is_empty() { extracted.groups.clear(); }
        cache.effects.clear();
        return;
    }
    cache.next_effects.sort_unstable_by_key(|node| node.entity);
    if cache.reusable(&stack.uinodes, hierarchy_changed) { return; }
    cache.stack.clone_from(&stack.uinodes);
    core::mem::swap(&mut cache.effects, &mut cache.next_effects);
    cache.ancestry.clear();
    let mut hierarchy = EntityHashMap::default();
    for &entity in &cache.stack {
        let mut current = Some(entity);
        while let Some(entity) = current.filter(|&entity| cache.ancestry.insert(entity)) {
            current = parents.get(entity).ok().map(|(_, parent)| parent.parent());
            hierarchy.insert(entity, current);
        }
    }
    let groups = build_filter_groups_from_parents(&stack.uinodes, &cache.effects, &hierarchy);
    if extracted.groups != groups { extracted.groups = groups; }
}

#[derive(SystemParam)]
pub(crate) struct FilterPaint<'w> {
    nodes: Option<Res<'w, ExtractedUiNodes>>,
    shadows: Option<Res<'w, ExtractedBoxShadows>>,
    gradients: Option<Res<'w, ExtractedGradients>>,
    slices: Option<Res<'w, ExtractedUiTextureSlices>>,
    materials: Option<Res<'w, ExtractedMaterialBounds>>,
}

impl FilterPaint<'_> {
    pub(crate) fn draws_image(&self, main: MainEntity, render: Entity, image: AssetId<Image>) -> bool {
        self.nodes.as_ref().and_then(|nodes| nodes.uinodes.get(&main))
            .and_then(|(_, items)| items.get(&render)).is_some_and(|item| {
                item.image == image && matches!(item.item, ExtractedUiItem::Node { node_type: crate::NodeType::Rect, .. })
            })
    }

    /// True when the queued paint has no image dependencies beyond its geometry and color.
    pub(crate) fn is_untextured_rect(&self, main: MainEntity, render: Entity) -> bool {
        self.draws_image(main, render, AssetId::default())
    }

    /// Bounds of one queued draw, in camera-local physical pixels. Unknown draws return `None`.
    pub(crate) fn bounds(&self, main: MainEntity, render: Entity) -> Option<Rect> {
        if let Some(item) = self.nodes.as_ref().and_then(|nodes| nodes.uinodes.get(&main)).and_then(|(_, items)| items.get(&render)) {
            return extracted_node_bounds(item);
        }
        if let Some(item) = self.shadows.as_ref().and_then(|shadows| shadows.box_shadows.get(&main)).and_then(|(_, items)| items.get(&render)) {
            return quad_bounds(item.transform, Rect::from_center_size(Vec2::ZERO, item.bounds), item.clip.as_ref());
        }
        if let Some(item) = self.gradients.as_ref().and_then(|gradients| gradients.items.get(&main)).and_then(|(_, items)| items.get(&render)) {
            return quad_bounds(item.transform, Rect::from_center_size(Vec2::ZERO, item.rect.size()), item.clip.as_ref());
        }
        if let Some(item) = self.slices.as_ref().and_then(|slices| slices.slices.get(&main)).and_then(|(_, items)| items.get(&render)) {
            return quad_bounds(item.transform, Rect::from_center_size(Vec2::ZERO, item.rect.size()), item.clip.as_ref());
        }
        self.materials.as_ref().and_then(|materials| materials.0.get(&render))
            .and_then(|(owner, bounds)| (*owner == main).then_some(*bounds).flatten())
    }
}

fn extracted_node_bounds(node: &ExtractedUiNode) -> Option<Rect> {
    match &node.item {
        ExtractedUiItem::Node { rect, .. } => quad_bounds(
            node.transform, Rect::from_center_size(Vec2::ZERO, rect.size()), node.clip.as_ref(),
        ),
        ExtractedUiItem::Glyphs { glyphs } => {
            let mut bounds: Option<Rect> = None;
            for glyph in glyphs {
                let rect = quad_bounds(
                    glyph.quad_transform(node.transform),
                    Rect::from_center_size(glyph.translation, glyph.rect.size()),
                    node.clip.as_ref(),
                )?;
                if !rect.is_empty() {
                    bounds = Some(bounds.map_or(rect, |previous| previous.union(rect)));
                }
            }
            Some(bounds.unwrap_or(Rect::from_corners(Vec2::ZERO, Vec2::ZERO)))
        }
    }
}

fn quad_bounds(transform: Affine2, rect: Rect, clip: Option<&CalculatedClip>) -> Option<Rect> {
    if !rect.min.is_finite() || !rect.max.is_finite() || rect.size().min_element() < 0.0 {
        return None;
    }
    let corners = [rect.min, Vec2::new(rect.max.x, rect.min.y), rect.max, Vec2::new(rect.min.x, rect.max.y)]
        .map(|point| transform.transform_point2(point));
    if corners.iter().any(|point| !point.is_finite()) {
        return None;
    }
    if let Some(rects) = clip.and_then(CalculatedClip::rects) {
        for region in rects {
            if !region.rect.min.is_finite() || !region.rect.max.is_finite() || !region.world_to_clip_local.is_finite() {
                return None;
            }
        }
    }
    let vertices = corners.map(|point| (point, ()));
    let clipped = ClipMesh::new(clip, &vertices, |(), (), _| ());
    if clipped.is_empty() {
        return Some(Rect::from_corners(Vec2::ZERO, Vec2::ZERO));
    }
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for &(point, ()) in clipped.vertices() {
        if !point.is_finite() { return None; }
        min = min.min(point);
        max = max.max(point);
    }
    Some(Rect { min, max })
}

fn opacity_is_active(opacity: &UiOpacity) -> bool {
    opacity.0 < 1.0
}

fn filter_operations(filter: Option<&UiFilter>, opacity: Option<&UiOpacity>) -> Vec<UiFilterOperation> {
    let mut operations = filter.map_or_else(Vec::new, |filter| filter.0.clone());
    if let Some(opacity) = opacity.filter(|opacity| opacity_is_active(opacity)) {
        operations.push(UiFilterOperation::Opacity(opacity.0));
    }
    operations
}

fn filter_group_is_renderable(
    active: bool,
    computed: Option<&ComputedNode>,
    visibility: Option<&InheritedVisibility>,
    node: Option<&Node>,
    clip: Option<&CalculatedClip>,
) -> bool {
    active
        && computed.is_some()
        && visibility.is_some_and(|visibility| visibility.get())
        && node.is_some_and(|node| node.display != Display::None)
        && !clip.is_some_and(CalculatedClip::is_fully_clipped)
}


#[cfg(test)]
mod tests {
    use super::*;
    use bevy_color::Color;
    use bevy_math::{Affine2, Rect, Vec2};
    use bevy_ui::CalculatedClip;

    fn shadow() -> UiFilterOperation {
        UiFilterOperation::DropShadow {
            offset: Vec2::new(3.0, 5.0),
            blur_radius: 4.0,
            color: Color::BLACK,
        }
    }

    fn test_node(
        entity: Entity,
        parent: Option<Entity>,
        operations: Vec<UiFilterOperation>,
    ) -> FilterNode {
        FilterNode {
            entity,
            parent,
            eligible: true,
            operations,
            scale_factor: 1.0,
            clip: None,
            mask: None,
        }
    }

    #[test]
    fn independent_opacity_appends_after_filters_and_preserves_them() {
        let filter = UiFilter(vec![shadow(), UiFilterOperation::Opacity(0.75)]);
        assert_eq!(UiOpacity::default().0, 1.0);
        assert_eq!(filter_operations(Some(&filter), Some(&UiOpacity(0.5))),
            vec![shadow(), UiFilterOperation::Opacity(0.75), UiFilterOperation::Opacity(0.5)]);
        assert_eq!(filter.0, vec![shadow(), UiFilterOperation::Opacity(0.75)]);
        assert_eq!(filter_operations(None, Some(&UiOpacity(0.0))), vec![UiFilterOperation::Opacity(0.0)]);
        for value in [1.0, 2.0, f32::INFINITY, f32::NAN] {
            assert!(filter_operations(None, Some(&UiOpacity(value))).is_empty());
        }
        assert_eq!(filter_operations(Some(&filter), None), filter.0);
        let root = Entity::from_raw_u32(1).unwrap();
        let child = Entity::from_raw_u32(2).unwrap();
        let nested = Entity::from_raw_u32(3).unwrap();
        let nodes = vec![
            test_node(root, None, filter_operations(None, Some(&UiOpacity(0.5)))),
            test_node(child, Some(root), Vec::new()),
            test_node(nested, Some(child), filter_operations(None, Some(&UiOpacity(0.25)))),
        ];
        let groups = build_filter_groups(&[root, child, nested], &nodes);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].members, vec![root, child, nested]);
        assert_eq!(groups[1].members, vec![nested]);
        assert_eq!(groups[0].operations, vec![UiFilterOperation::Opacity(0.5)]);
        assert_eq!(groups[1].operations, vec![UiFilterOperation::Opacity(0.25)]);
    }

    #[test]
    fn filter_paint_looks_up_the_queued_glyph_and_respects_its_clip() {
        use bevy_ecs::{entity::EntityIndexMap, prelude::World, system::SystemState};
        use crate::ExtractedGlyph;
        let main = Entity::from_raw_u32(301).unwrap();
        let render = Entity::from_raw_u32(302).unwrap();
        let other = Entity::from_raw_u32(303).unwrap();
        let mut clip = CalculatedClip::default();
        clip.push_rect(Rect::from_corners(Vec2::new(37.0, 0.0), Vec2::new(100.0, 100.0)), Affine2::IDENTITY);
        let mut items = EntityIndexMap::default();
        items.insert(render, ExtractedUiNode {
            z_order: 0.0,
            image: Default::default(),
            clip: Some(clip),
            transform: Affine2::from_translation(Vec2::new(40.0, 30.0)),
            item: ExtractedUiItem::Glyphs { glyphs: vec![ExtractedGlyph {
                color: Color::WHITE.into(),
                translation: Vec2::ZERO,
                screen_aligned: false,
                is_alpha_mask: true,
                rect: Rect::from_corners(Vec2::ZERO, Vec2::new(12.0, 8.0)),
            }] },
        });
        let mut nodes = ExtractedUiNodes::default();
        nodes.uinodes.insert(main.into(), (render, items));
        let mut world = World::new();
        world.insert_resource(nodes);
        let mut materials = ExtractedMaterialBounds::default();
        materials.0.insert(other, (main.into(), Some(Rect::from_corners(Vec2::ONE, Vec2::splat(5.0)))));
        world.insert_resource(materials);
        let mut state: SystemState<FilterPaint> = SystemState::new(&mut world);
        let paint = state.get(&world).unwrap();
        assert_eq!(paint.bounds(main.into(), render), Some(Rect::from_corners(
            Vec2::new(37.0, 26.0), Vec2::new(46.0, 34.0),
        )));
        assert_eq!(paint.bounds(main.into(), other), Some(Rect::from_corners(Vec2::ONE, Vec2::splat(5.0))));
        assert_eq!(paint.bounds(other.into(), render), None);
        assert_eq!(paint.bounds(other.into(), other), None);
    }

    #[test]
    fn invisible_or_display_none_filters_are_not_renderable() {
        let filter = UiFilter(vec![shadow()]);
        let computed = ComputedNode::default();
        let visible = InheritedVisibility::VISIBLE;
        let hidden = InheritedVisibility::HIDDEN;
        let node = Node::default();

        assert!(!filter_group_is_renderable(
            !filter.is_empty(),
            Some(&computed),
            Some(&hidden),
            Some(&node),
            None,
        ));

        let mut display_none = node.clone();
        display_none.display = Display::None;
        assert!(!filter_group_is_renderable(
            !filter.is_empty(),
            Some(&computed),
            Some(&visible),
            Some(&display_none),
            None,
        ));
    }


    #[test]
    fn filter_groups_follow_existing_ui_stack_order() {
        let root = Entity::from_raw_u32(1).unwrap();
        let child = Entity::from_raw_u32(2).unwrap();
        let sibling = Entity::from_raw_u32(3).unwrap();
        let nodes = [
            test_node(root, None, vec![shadow()]),
            test_node(child, Some(root), Vec::new()),
            test_node(sibling, None, Vec::new()),
        ];

        let groups = build_filter_groups(&[sibling, root, child], &nodes);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].root, root);
        assert_eq!(groups[0].members, vec![root, child]);
        assert_eq!(groups[0].operations, vec![shadow()]);
        assert_eq!(groups[0].scale_factor, 1.0);
        assert_eq!(groups[0].clip, None);
    }

    #[test]
    fn unchanged_effects_and_hierarchy_reuse_groups() {
        let root = Entity::from_raw_u32(8).unwrap();
        let child = Entity::from_raw_u32(9).unwrap();
        let effect = test_node(root, None, vec![shadow()]);
        let stack = vec![root, child];
        let mut cache = FilterExtractionCache { stack: stack.clone(), effects: vec![effect.clone()],
            next_effects: vec![effect], ..Default::default() };
        assert!(cache.reusable(&stack, false));
        assert!(!cache.reusable(&stack, true));
        assert!(!cache.reusable(&[child, root], false));
        cache.next_effects[0].scale_factor = 2.0;
        assert!(!cache.reusable(&stack, false));
    }

    #[test]
    fn group_metadata_preserves_scale_factor_and_ancestor_clip() {
        let root = Entity::from_raw_u32(8).unwrap();
        let mut root_node = test_node(root, None, vec![shadow()]);
        root_node.scale_factor = 2.0;
        let mut clip = CalculatedClip::default();
        clip.push_rect(Rect::from_corners(Vec2::ZERO, Vec2::splat(40.0)), Affine2::IDENTITY);
        clip.push_polygon(vec![[Vec2::ZERO, Vec2::X, Vec2::Y]]);
        root_node.clip = Some(clip.clone());

        let groups = build_filter_groups(&[root], &[root_node]);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].scale_factor, 2.0);
        assert_eq!(groups[0].clip, Some(clip));
    }

    #[test]
    fn nested_filters_keep_independent_ordered_subtree_membership() {
        let outer = Entity::from_raw_u32(11).unwrap();
        let inner = Entity::from_raw_u32(12).unwrap();
        let leaf = Entity::from_raw_u32(13).unwrap();
        let nodes = [
            test_node(outer, None, vec![shadow()]),
            test_node(inner, Some(outer), vec![shadow(), shadow()]),
            test_node(leaf, Some(inner), Vec::new()),
        ];

        let groups = build_filter_groups(&[outer, inner, leaf], &nodes);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].root, outer);
        assert_eq!(groups[0].members, vec![outer, inner, leaf]);
        assert_eq!(groups[1].root, inner);
        assert_eq!(groups[1].members, vec![inner, leaf]);
        assert_eq!(groups[1].operations, vec![shadow(), shadow()]);
    }

    #[test]
    fn same_group_compares_complete_nested_membership_signatures() {
        let outer = Entity::from_raw_u32(31).unwrap();
        let inner = Entity::from_raw_u32(32).unwrap();
        let leaf = Entity::from_raw_u32(33).unwrap();
        let sibling = Entity::from_raw_u32(34).unwrap();
        let outside = Entity::from_raw_u32(35).unwrap();
        let filters = ExtractedUiFilters {
            groups: vec![
                UiFilterGroup {
                    root: outer,
                    members: vec![outer, inner, leaf],
                    operations: vec![shadow()],
                    scale_factor: 1.0,
                    clip: None,
                    mask: None,
                },
                UiFilterGroup {
                    root: inner,
                    members: vec![inner, leaf],
                    operations: vec![shadow()],
                    scale_factor: 1.0,
                    clip: None,
                    mask: None,
                },
            ],
        };
        let entities = [outer, inner, leaf, sibling, outside];
        let membership = [
            [true, false],
            [true, true],
            [true, true],
            [false, false],
            [false, false],
        ];

        for (a_index, a) in entities.iter().enumerate() {
            for (b_index, b) in entities.iter().enumerate() {
                let expected = membership[a_index] == membership[b_index];
                assert_eq!(filters.same_group(*a, *b), expected);
            }
        }
    }

    #[test]
    fn backdrop_sigma_scales_and_disables_invalid_inputs() {
        assert_eq!(backdrop_sigma(8.0, 1.5), Some(12.0));
        assert_eq!(backdrop_sigma(75.0, 2.0), Some(100.0));
        for value in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(backdrop_sigma(value, 1.0), None);
        }
        assert_eq!(backdrop_sigma(8.0, f32::NAN), None);
    }

    #[test]
    fn no_filter_produces_no_capture_groups() {
        let root = Entity::from_raw_u32(21).unwrap();
        let nodes = [test_node(root, None, Vec::new())];

        assert!(build_filter_groups(&[root], &nodes).is_empty());
    }
}
