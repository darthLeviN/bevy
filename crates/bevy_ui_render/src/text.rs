use bevy_asset::AssetId;
use bevy_camera::visibility::InheritedVisibility;
use bevy_color::Alpha;
use bevy_ecs::prelude::*;
use bevy_input_focus::InputFocus;
use bevy_math::{Affine2, Rect, Vec2};
use bevy_render::Extract;
use bevy_sprite::BorderRect;
use bevy_text::{EditableText, TextColor, TextCursorStyle, TextLayoutInfo, TextReadWriteMode};
use bevy_ui::{
    CalculatedClip, ComputedNode, ComputedStackIndex, ComputedUiTargetCamera, ResolvedBorderRadius,
    UiGlobalTransform,
};

use crate::{
    stack_z_offsets, ExtractedUiItem, ExtractedUiNode, ExtractedUiNodes, NodeType, UiCameraMap,
};

pub(crate) fn calculate_text_scroll_clip(
    editable_text: Option<&EditableText>,
    maybe_clip: Option<&CalculatedClip>,
    uinode: &ComputedNode,
    global_transform: &UiGlobalTransform,
) -> Option<CalculatedClip> {
    if editable_text.is_some() {
        Some(
            maybe_clip
                .cloned()
                .unwrap_or_default()
                .with_rect(uinode.content_box(), global_transform),
        )
    } else {
        maybe_clip.cloned()
    }
}

// Chromium PaintCaret adds the paint offset before ToPixelSnappedRect:
// https://github.com/chromium/chromium/blob/main/third_party/blink/renderer/core/editing/caret_display_item_client.cc
// Its LayoutUnit/SnapSizeToPixel arithmetic uses 6 fractional bits and preserves
// nonzero extents larger than 4 raw units. These are browser constants, not
// caret-thickness tuning values:
// https://github.com/chromium/chromium/blob/main/third_party/blink/renderer/platform/geometry/layout_unit.h
pub(crate) fn caret_paint_geometry(rect: Rect, transform: Affine2) -> (Affine2, Vec2) {
    if transform.matrix2 != bevy_math::Mat2::IDENTITY {
        return (transform * Affine2::from_translation(rect.center()), rect.size());
    }
    fn raw(value: f32) -> i64 { i64::from((value * 64.0) as i32) }
    fn round(value: i64) -> i64 { (value + 32).div_euclid(64) }
    fn snap_size(size: i64, location: i64) -> f32 {
        let fraction = location % 64;
        let snapped = round(fraction + size) - round(fraction);
        if snapped == 0 && size.abs() > 4 { size.signum() as f32 } else { snapped as f32 }
    }
    let origin = transform.translation + rect.min;
    let size = rect.size();
    let (x, y) = (raw(origin.x), raw(origin.y));
    let snapped_origin = Vec2::new(round(x) as f32, round(y) as f32);
    let snapped_size = Vec2::new(snap_size(raw(size.x), x), snap_size(raw(size.y), y));
    (Affine2::from_translation(snapped_origin + snapped_size * 0.5), snapped_size)
}

fn caret_stack_index(
    entity: Entity,
    parent_index: u32,
    children: &Query<&Children>,
    indices: &Query<&ComputedStackIndex>,
) -> u32 {
    // The caret paints after the editable content, including a placeholder's
    // text child, but remains below the following sibling's stacking position.
    children.iter_descendants(entity)
        .filter_map(|child| indices.get(child).ok().map(|index| index.0))
        .fold(parent_index, u32::max)
}

#[cfg(test)]
mod caret_clip_tests {
    use super::*;
    use bevy_math::Vec2;

    #[test]
    fn caret_paints_above_placeholder_descendants_but_below_following_siblings() {
        use bevy_ecs::system::SystemState;
        let mut world = World::new();
        let input = world.spawn(ComputedStackIndex(5)).id();
        let placeholder = world.spawn((ComputedStackIndex(6), ChildOf(input))).id();
        let descendant = world.spawn((ComputedStackIndex(7), ChildOf(placeholder))).id();
        let sibling = world.spawn(ComputedStackIndex(8)).id();
        let mut state = SystemState::<(Query<&Children>, Query<&ComputedStackIndex>)>::new(&mut world);
        let (children, indices) = state.get(&world).unwrap();
        let cursor_index = caret_stack_index(input, 5, &children, &indices);
        assert_eq!(cursor_index, indices.get(descendant).unwrap().0);
        let cursor_z = cursor_index as f32 + stack_z_offsets::TEXT_CURSOR;
        assert!(cursor_z > indices.get(placeholder).unwrap().0 as f32 + stack_z_offsets::TEXT);
        assert!(cursor_z < indices.get(sibling).unwrap().0 as f32);
        world.entity_mut(placeholder).despawn();
        let (children, indices) = state.get(&world).unwrap();
        assert_eq!(caret_stack_index(input, 5, &children, &indices), 5);
    }

    #[test]
    fn caret_paint_snapping_matches_chromium_fractional_origin_and_size_rules() {
        for (origin, width, expected_origin, expected_width) in [
            (0.0, 1.0, 0.0, 1.0),
            (0.0, 1.25, 0.0, 1.0),
            (0.25, 1.25, 0.0, 2.0),
            (0.5, 1.25, 1.0, 1.0),
            (0.25, 2.0, 0.0, 2.0),
            (-0.5, 1.0, 0.0, 1.0),
            (-1.5, 1.0, -1.0, 1.0),
            (0.0, 4.0 / 64.0, 0.0, 0.0),
            (0.0, 5.0 / 64.0, 0.0, 1.0),
        ] {
            let rect = Rect::new(3.0, 2.0, 3.0 + width, 22.0);
            let offset = Affine2::from_translation(Vec2::new(origin - 3.0, 8.0));
            let (paint, size) = caret_paint_geometry(rect, offset);
            assert_eq!(size, Vec2::new(expected_width, 20.0));
            assert_eq!(paint.translation - size * 0.5, Vec2::new(expected_origin, 10.0));
        }
        let rect = Rect::new(0.0, 0.0, 1.25, 20.0);
        let transformed = Affine2::from_scale_angle_translation(Vec2::splat(1.5), 0.3, Vec2::new(0.25, 0.5));
        assert_eq!(caret_paint_geometry(rect, transformed),
            (transformed * Affine2::from_translation(rect.center()), rect.size()));
    }

    #[test]
    fn caret_and_text_share_the_padded_input_content_clip() {
        let node = ComputedNode {
            size: Vec2::new(100.0, 40.0),
            border: BorderRect { min_inset: Vec2::ONE, max_inset: Vec2::ONE },
            padding: BorderRect { min_inset: Vec2::splat(8.0), max_inset: Vec2::splat(8.0) },
            ..Default::default()
        };
        let transform = UiGlobalTransform::from(Affine2::from_translation(Vec2::new(70.0, 30.0)));
        let clip = calculate_text_scroll_clip(Some(&EditableText::default()), None, &node, &transform).unwrap();
        let content = node.content_box();
        let point = |local| transform.transform_point2(local);
        assert!(clip.contains_point(point(content.center())));
        assert!(!clip.contains_point(point(content.min - Vec2::Y)));
        assert!(!clip.contains_point(point(content.max + Vec2::Y)));
        assert!(!clip.contains_point(point(content.min - Vec2::X)));
        assert!(!clip.contains_point(point(content.max + Vec2::X)));
        let ancestor = CalculatedClip::default().with_rect(Rect::new(-5.0, -5.0, 5.0, 5.0), &transform);
        let combined = calculate_text_scroll_clip(Some(&EditableText::default()), Some(&ancestor), &node, &transform).unwrap();
        assert!(combined.contains_point(point(Vec2::ZERO)));
        assert!(!combined.contains_point(point(Vec2::new(10.0, 0.0))));
    }
}

pub fn extract_text_cursor(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    text_node_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            &TextLayoutInfo,
            &TextCursorStyle,
            &TextReadWriteMode,
            Option<&EditableText>,
        )>,
    >,
    camera_map: Extract<UiCameraMap>,
    input_focus: Extract<Option<Res<InputFocus>>>,
    children: Extract<Query<&Children>>,
    stack_indices: Extract<Query<&ComputedStackIndex>>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        uinode,
        stack_index,
        global_transform,
        inherited_visibility,
        maybe_clip,
        target_camera,
        text_layout_info,
        cursor_style,
        rwmode,
        editable_text,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| text_node_query.get(main_entity.entity()).ok())
    {
        // Skip if not visible or if size is set to zero (e.g. when a parent is set to `Display::None`)
        if !inherited_visibility.get() || uinode.is_empty() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(target_camera) else {
            continue;
        };

        let transform = Affine2::from(global_transform)
            * Affine2::from_translation(
                uinode.content_box().min
                    - editable_text.map_or(Vec2::ZERO, |editor| editor.viewport.offset),
            );

        let clip = calculate_text_scroll_clip(editable_text, maybe_clip, uinode, global_transform);

        let mut focused = false;

        if let Some(input_focus) = input_focus.as_ref()
            && Some(entity) == input_focus.get()
        {
            focused = true;
        }

        let sc = if focused && *rwmode == TextReadWriteMode::Editable {
            cursor_style.selection_color
        } else {
            cursor_style.unfocused_selection_color
        };

        if !text_layout_info.selection_rects.is_empty()
            && !sc.is_fully_transparent()
            && *rwmode != TextReadWriteMode::Static
        {
            let selection_color = sc.to_linear();
            let selection_radius = cursor_style.selection_radius.clamp(0.0, 0.5);

            for (prev, selection, next) in
                text_layout_info
                    .selection_rects
                    .iter()
                    .enumerate()
                    .map(|(i, current)| {
                        (
                            i.checked_sub(1)
                                .map(|i| text_layout_info.selection_rects[i]),
                            current,
                            text_layout_info.selection_rects.get(i + 1),
                        )
                    })
            {
                let radius = selection.height() * selection_radius;
                let mut border_radius = ResolvedBorderRadius {
                    top_left: Vec2::splat(radius),
                    top_right: Vec2::splat(radius),
                    bottom_right: Vec2::splat(radius),
                    bottom_left: Vec2::splat(radius),
                };

                if let Some(prev) = prev {
                    if selection.min.x <= prev.max.x {
                        border_radius.top_left.x = (prev.min.x - selection.min.x).clamp(0., radius);
                    }
                    if prev.min.x <= selection.max.x {
                        border_radius.top_right.x =
                            (selection.max.x - prev.max.x).clamp(0., radius);
                    }
                }

                if let Some(next) = next {
                    if selection.min.x <= next.max.x {
                        border_radius.bottom_left.x =
                            (next.min.x - selection.min.x).clamp(0., radius);
                    }
                    if next.min.x <= selection.max.x {
                        border_radius.bottom_right.x =
                            (selection.max.x - next.max.x).clamp(0., radius);
                    }
                }

                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT_SELECTION,
                            clip: clip.clone(),
                            image: AssetId::default(),
                            transform: transform * Affine2::from_translation(selection.center()),
                            item: ExtractedUiItem::Node {
                                color: selection_color,
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: selection.size(),
                                },
                                atlas_scaling: None,
                                flip_x: false,
                                flip_y: false,
                                border: BorderRect::default(),
                                border_radius,
                                node_type: NodeType::Rect,
                            },
                        },
                    );
            }
        }

        if let Some((true, cursor_rect)) = text_layout_info.cursor
            && !cursor_rect.is_empty()
            && !cursor_style.color.is_fully_transparent()
            && *rwmode != TextReadWriteMode::Static
        {
            let (caret_transform, caret_size) = caret_paint_geometry(cursor_rect, transform);
            if caret_size.cmple(Vec2::ZERO).any() { continue; }
            extracted_uinodes
                .uinodes
                .entry(entity.into())
                .or_insert_with(|| (extracted_camera_entity, Default::default()))
                .1
                .insert(
                    commands.spawn_empty().id(),
                    ExtractedUiNode {
                        z_order: caret_stack_index(entity, stack_index.0, &children, &stack_indices) as f32
                                                    + stack_z_offsets::TEXT_CURSOR,
                        clip: clip.clone(),
                        image: AssetId::default(),
                        transform: caret_transform,
                        item: ExtractedUiItem::Node {
                            color: cursor_style.color.to_linear(),
                            rect: Rect {
                                min: Vec2::ZERO,
                                max: caret_size,
                            },
                            atlas_scaling: None,
                            flip_x: false,
                            flip_y: false,
                            border: BorderRect::default(),
                            border_radius: ResolvedBorderRadius::default(),
                            node_type: NodeType::Rect,
                        },
                    },
                );
        }
    }
}

pub fn extract_preedit_underlines(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    text_node_query: Extract<
        Query<
            (
                Entity,
                &ComputedNode,
                &TextColor,
                &TextLayoutInfo,
                &UiGlobalTransform,
                &InheritedVisibility,
                Option<&CalculatedClip>,
                &ComputedUiTargetCamera,
                &ComputedStackIndex,
                &EditableText,
            ),
            With<EditableText>,
        >,
    >,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        uinode,
        text_color,
        text_layout_info,
        global_transform,
        inherited_visibility,
        maybe_clip,
        target_camera,
        stack_index,
        editable_text,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| text_node_query.get(main_entity.entity()).ok())
    {
        if !inherited_visibility.get()
            || uinode.is_empty()
            || text_layout_info.preedit_underline_rects.is_empty()
        {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(target_camera) else {
            continue;
        };

        let transform = Affine2::from(global_transform)
            * Affine2::from_translation(uinode.content_box().min - editable_text.viewport.offset);

        let clip =
            calculate_text_scroll_clip(Some(editable_text), maybe_clip, uinode, global_transform);

        let color = text_color.0.to_linear();

        for rect in text_layout_info.preedit_underline_rects.iter() {
            extracted_uinodes
                .uinodes
                .entry(entity.into())
                .or_insert_with(|| (extracted_camera_entity, Default::default()))
                .1
                .insert(
                    commands.spawn_empty().id(),
                    ExtractedUiNode {
                        z_order: stack_index.0 as f32 + stack_z_offsets::TEXT_STRIKETHROUGH,
                        clip: clip.clone(),
                        image: AssetId::default(),
                        transform: transform * Affine2::from_translation(rect.center()),
                        item: ExtractedUiItem::Node {
                            color,
                            rect: Rect {
                                min: Vec2::ZERO,
                                max: rect.size(),
                            },
                            atlas_scaling: None,
                            flip_x: false,
                            flip_y: false,
                            border: BorderRect::default(),
                            border_radius: ResolvedBorderRadius::default(),
                            node_type: NodeType::Rect,
                        },
                    },
                );
        }
    }
}
