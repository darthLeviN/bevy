use crate::{
    experimental::{UiChildren, UiRootNodes},
    ui_transform::UiGlobalTransform,
    CalculatedClip, ComputedNode, ComputedUiRenderTargetInfo, Display, FixedNode, Node,
    OverrideClip, UiClipPath, clip_path::polygon_triangles,
};
use bevy_ecs::{
    entity::Entity,
    query::Has,
    system::{Commands, Query, Res},
};
use bevy_math::Vec2;
use bevy_text::{EmSize, RemSize};

type ClipNodeQuery = (
    &'static Node,
    &'static ComputedNode,
    &'static UiGlobalTransform,
    Option<&'static mut CalculatedClip>,
    Has<OverrideClip>,
    Has<FixedNode>,
    Option<(&'static UiClipPath, &'static ComputedUiRenderTargetInfo, Option<&'static EmSize>)>,
);

/// Updates clipping for all nodes
pub fn update_clipping_system(
    mut commands: Commands,
    root_nodes: UiRootNodes,
    mut node_query: Query<ClipNodeQuery>,
    rem_size: Option<Res<RemSize>>,
    ui_children: UiChildren,
) {
    let rem_size = rem_size.as_deref().copied().unwrap_or_default();
    for root_node in root_nodes.iter() {
        update_clipping(
            &mut commands,
            &ui_children,
            &mut node_query,
            root_node,
            None,
            rem_size,
        );
    }
}

fn update_clipping(
    commands: &mut Commands,
    ui_children: &UiChildren,
    node_query: &mut Query<ClipNodeQuery>,
    entity: Entity,
    mut maybe_inherited_clip: Option<CalculatedClip>,
    rem_size: RemSize,
) {
    let Ok((
        node,
        computed_node,
        transform,
        maybe_calculated_clip,
        has_override_clip,
        has_fixed_node,
        clip_path,
    )) = node_query.get_mut(entity)
    else {
        return;
    };

    // If the UI node entity has an `OverrideClip` or `FixedNode` component, discard any inherited clip rect
    if has_override_clip || has_fixed_node {
        maybe_inherited_clip = None;
    }

    // If `display` is None, clip the entire node and all its descendants.
    if node.display == Display::None {
        maybe_inherited_clip = Some(CalculatedClip::FullyClipped);
    }

    if let Some((path, target, em_size)) = clip_path
        && !path.points.is_empty()
        && !maybe_inherited_clip.as_ref().is_some_and(CalculatedClip::is_fully_clipped)
    {
        let size = computed_node.size();
        let physical_size = target.physical_size.as_vec2();
        let em_size = em_size.copied().unwrap_or_default();
        let points = path.points.iter().map(|p| {
            let x = p.x.resolve(target.scale_factor, size.x, physical_size, em_size, rem_size).ok()?;
            let y = p.y.resolve(target.scale_factor, size.y, physical_size, em_size, rem_size).ok()?;
            let point = Vec2::new(x, y) - size * 0.5;
            point.is_finite().then_some(point)
        }).collect::<Option<Vec<_>>>();
        let mut triangles = points.map_or_else(Vec::new, |points| polygon_triangles(&points, path.even_odd));
        for triangle in &mut triangles {
            *triangle = triangle.map(|point| transform.transform_point2(point));
        }
        triangles.retain(|[a, b, c]| {
            let area = (*b - *a).perp_dot(*c - *a);
            area.is_finite() && area != 0.0
        });
        maybe_inherited_clip.get_or_insert_with(CalculatedClip::default).push_polygon(triangles);
    }

    // Update this node's CalculatedClip component
    if let Some(mut calculated_clip) = maybe_calculated_clip {
        if let Some(inherited_clip) = maybe_inherited_clip.as_ref() {
            // Replace the previous calculated clip with the inherited clipping rect
            if *calculated_clip != *inherited_clip {
                *calculated_clip = inherited_clip.clone();
            }
        } else {
            // No inherited clipping rect, remove the component
            commands.entity(entity).remove::<CalculatedClip>();
        }
    } else if let Some(inherited_clip) = maybe_inherited_clip.as_ref() {
        // No previous calculated clip, add a new CalculatedClip component with the inherited clipping rect
        commands.entity(entity).try_insert(inherited_clip.clone());
    }

    // Calculate new clip rectangle for children nodes
    let children_clip = if maybe_inherited_clip
        .as_ref()
        .is_some_and(CalculatedClip::is_fully_clipped)
        || node.overflow.is_visible()
    {
        // The current node doesn't clip, propagate the optional inherited clipping rect to any children
        maybe_inherited_clip
    } else if let Some(clip_from_world) = transform.try_inverse() {
        let mut clip = maybe_inherited_clip.unwrap_or_default();
        clip.push_rect(
            computed_node.resolve_clip_rect(node.overflow, node.overflow_clip_margin),
            clip_from_world,
        );
        Some(clip)
    } else {
        Some(CalculatedClip::FullyClipped)
    };

    for child in ui_children.iter_ui_children(entity) {
        update_clipping(
            commands,
            ui_children,
            node_query,
            child,
            children_clip.clone(),
            rem_size,
        );
    }
}
