//! Extraction and ordering plans for subtree UI filters.

use bevy_camera::visibility::InheritedVisibility;
use bevy_ecs::{
    entity::EntityHashMap,
    prelude::{ChildOf, Entity, Query, Res, ResMut, Resource},
    system::SystemParam,
};
use bevy_math::{Affine2, Rect, Vec2};
use bevy_render::{sync_world::MainEntity, Extract};
use bevy_ui::{CalculatedClip, ComputedNode, Display, Node, UiFilter, UiFilterOperation, UiStack};

use crate::{
    box_shadow::ExtractedBoxShadows, clipping::clip_polygon, gradient::ExtractedGradients,
    ui_material::UiMaterial, ui_material_pipeline::ExtractedUiMaterialNodes,
    ui_texture_slice_pipeline::ExtractedUiTextureSlices, ExtractedUiItem, ExtractedUiNode,
    ExtractedUiNodes,
};

/// Render-world description of one filtered UI subtree.
///
/// `members` are existing UI entities in back-to-front stack order. The plan is
/// render-only: it does not create or modify entities in either ECS world.
#[derive(Clone, Debug)]
pub struct UiFilterGroup {
    /// Existing node carrying the filter.
    pub root: Entity,
    /// Existing subtree members, in UI render-stack order.
    pub members: Vec<Entity>,
    /// Ordered operations to apply to the rendered group.
    pub operations: Vec<UiFilterOperation>,
    /// Logical-to-physical scale for resolving filter lengths.
    pub scale_factor: f32,
    /// Intersection of inherited ancestor clips in camera-local physical
    /// coordinates. The root's own overflow clip is not included.
    pub clip: Option<Rect>,
}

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

#[derive(Clone)]
struct FilterNode {
    entity: Entity,
    parent: Option<Entity>,
    operations: Vec<UiFilterOperation>,
    scale_factor: f32,
    clip: Option<Rect>,
    eligible: bool,
}

/// Builds subtree membership without changing the source stack or hierarchy.
fn build_filter_groups(stack: &[Entity], nodes: &[FilterNode]) -> Vec<UiFilterGroup> {
    let mut parents = EntityHashMap::default();
    let mut filters = Vec::new();
    for node in nodes {
        parents.insert(node.entity, node.parent);

        if node.eligible && !node.operations.is_empty() {
            filters.push((
                node.entity,
                node.operations.clone(),
                node.scale_factor,
                node.clip,
            ));
        }
    }

    let mut groups = Vec::new();
    for (root, operations, scale_factor, clip) in filters {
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
                operations,
                scale_factor,
                clip,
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

#[derive(Resource, Default)]
pub(crate) struct ExtractedMaterialBounds(EntityHashMap<(MainEntity, Option<Rect>)>);

pub(crate) fn clear_material_bounds(mut bounds: ResMut<ExtractedMaterialBounds>) {
    bounds.0.clear();
}

pub(crate) fn extract_material_bounds<M: UiMaterial>(
    filters: Extract<Query<&UiFilter>>,
    materials: Res<ExtractedUiMaterialNodes<M>>,
    mut bounds: ResMut<ExtractedMaterialBounds>,
) {
    if !filters.iter().any(|filter| !filter.is_empty()) {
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
    stack: Extract<Res<UiStack>>,
    filters: Extract<Query<&UiFilter>>,
    nodes: Extract<
        Query<(
            Entity,
            Option<&ChildOf>,
            Option<&UiFilter>,
            Option<&ComputedNode>,
            Option<&InheritedVisibility>,
            Option<&Node>,
            Option<&CalculatedClip>,
        )>,
    >,
) {
    if !filters.iter().any(|filter| !filter.is_empty()) {
        extracted.groups.clear();
        return;
    }
    let nodes = nodes
        .iter()
        .map(
            |(entity, parent, filter, computed, visibility, node, clip)| {
                let active_filter = filter.filter(|filter| !filter.is_empty());
                let scale_factor = if active_filter.is_some() {
                    computed.map_or(1.0, |computed| computed.inverse_scale_factor.recip())
                } else {
                    1.0
                };
                let clip_bounds = active_filter.and_then(|_| clip.and_then(ancestor_clip_bounds));
                let clip_is_empty = clip_bounds.is_some_and(|bounds| {
                    bounds.min.x >= bounds.max.x || bounds.min.y >= bounds.max.y
                });
                FilterNode {
                    entity,
                    parent: parent.map(ChildOf::parent),
                    operations: active_filter.map_or_else(Vec::new, |filter| filter.0.clone()),
                    scale_factor,
                    clip: clip_bounds,
                    eligible: filter_group_is_renderable(
                        filter,
                        computed,
                        visibility,
                        node,
                        clip,
                        clip_is_empty,
                    ),
                }
            },
        )
        .collect::<Vec<_>>();
    extracted.groups = build_filter_groups(&stack.uinodes, &nodes);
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
    let clipped = clip_polygon(clip, &vertices, |(), (), _| ());
    if clipped.is_empty() {
        return Some(Rect::from_corners(Vec2::ZERO, Vec2::ZERO));
    }
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for (point, ()) in clipped {
        if !point.is_finite() { return None; }
        min = min.min(point);
        max = max.max(point);
    }
    Some(Rect { min, max })
}

fn filter_group_is_renderable(
    filter: Option<&UiFilter>,
    computed: Option<&ComputedNode>,
    visibility: Option<&InheritedVisibility>,
    node: Option<&Node>,
    clip: Option<&CalculatedClip>,
    clip_is_empty: bool,
) -> bool {
    filter.is_some_and(|filter| !filter.is_empty())
        && computed.is_some()
        && visibility.is_some_and(|visibility| visibility.get())
        && node.is_some_and(|node| node.display != Display::None)
        && !clip.is_some_and(CalculatedClip::is_fully_clipped)
        && !clip_is_empty
}

/// Converts inherited local-space clip rectangles to their camera-local physical
/// bounds. `CalculatedClip` contains ancestor clipping only; the node's own
/// overflow clip is intentionally left to its ordinary UI rendering.
fn ancestor_clip_bounds(clip: &CalculatedClip) -> Option<Rect> {
    let clip_rects = clip.rects()?;
    let mut bounds: Option<Rect> = None;

    for clip_rect in clip_rects {
        let clip_to_camera = clip_rect.world_to_clip_local.inverse();
        let rect = clip_rect.rect;
        let corners = [
            rect.min,
            Vec2::new(rect.max.x, rect.min.y),
            rect.max,
            Vec2::new(rect.min.x, rect.max.y),
        ];
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = Vec2::splat(f32::NEG_INFINITY);
        for corner in corners {
            let point = clip_to_camera.transform_point2(corner);
            min = min.min(point);
            max = max.max(point);
        }

        let rect_bounds = Rect { min, max };
        bounds = Some(match bounds {
            Some(bounds) => Rect {
                min: bounds.min.max(rect_bounds.min),
                max: bounds.max.min(rect_bounds.max),
            },
            None => rect_bounds,
        });
    }

    bounds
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
        }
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
            Some(&filter),
            Some(&computed),
            Some(&hidden),
            Some(&node),
            None,
            false,
        ));

        let mut display_none = node.clone();
        display_none.display = Display::None;
        assert!(!filter_group_is_renderable(
            Some(&filter),
            Some(&computed),
            Some(&visible),
            Some(&display_none),
            None,
            false,
        ));
    }

    #[test]
    fn inherited_clip_bounds_are_transformed_and_intersected_in_camera_space() {
        let mut clip = CalculatedClip::default();
        clip.push_rect(
            Rect::from_corners(Vec2::new(0.0, 0.0), Vec2::new(20.0, 20.0)),
            Affine2::from_translation(Vec2::new(-10.0, -5.0)),
        );
        clip.push_rect(
            Rect::from_corners(Vec2::new(0.0, 0.0), Vec2::new(20.0, 20.0)),
            Affine2::from_translation(Vec2::new(-15.0, -12.0)),
        );

        assert_eq!(
            ancestor_clip_bounds(&clip),
            Some(Rect::from_corners(
                Vec2::new(15.0, 12.0),
                Vec2::new(30.0, 25.0),
            )),
        );
    }

    #[test]
    fn fully_clipped_nodes_have_no_ancestor_clip_bounds() {
        assert_eq!(
            ancestor_clip_bounds(&CalculatedClip::FullyClipped),
            None,
        );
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
    fn group_metadata_preserves_scale_factor_and_ancestor_clip() {
        let root = Entity::from_raw_u32(8).unwrap();
        let mut root_node = test_node(root, None, vec![shadow()]);
        root_node.scale_factor = 2.0;
        root_node.clip = Some(Rect::from_corners(Vec2::ZERO, Vec2::splat(40.0)));

        let groups = build_filter_groups(&[root], &[root_node]);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].scale_factor, 2.0);
        assert_eq!(
            groups[0].clip,
            Some(Rect::from_corners(Vec2::ZERO, Vec2::splat(40.0))),
        );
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
                },
                UiFilterGroup {
                    root: inner,
                    members: vec![inner, leaf],
                    operations: vec![shadow()],
                    scale_factor: 1.0,
                    clip: None,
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
    fn no_filter_produces_no_capture_groups() {
        let root = Entity::from_raw_u32(21).unwrap();
        let nodes = [test_node(root, None, Vec::new())];

        assert!(build_filter_groups(&[root], &nodes).is_empty());
    }
}
