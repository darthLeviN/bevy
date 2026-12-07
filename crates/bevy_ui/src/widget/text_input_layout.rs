use core::hash::BuildHasher;
use core::time::Duration;

use crate::{ComputedNode, ComputedUiRenderTargetInfo, ComputedUiTargetCamera, ContentSize, NodeMeasure};
use bevy_asset::Assets;

use bevy_ecs::{
    change_detection::{DetectChanges, DetectChangesMut},
    component::Component,
    entity::Entity,
    system::{Local, Query, Res, ResMut},
    world::Ref,
};
use bevy_image::prelude::*;
use bevy_input_focus::InputFocus;
use bevy_math::{Rect, Vec2};
use bevy_platform::hash::FixedHasher;

use bevy_text::{
    add_glyph_to_atlas, cursor_reveal_rect, get_glyph_atlas_info, scrollable_text_layout_width,
    EditableText, EditableTextGeneration, Font, FontAtlasKey, FontAtlasSet, FontCx, FontHinting,
    FontSize, GlyphCacheKey, LayoutCx, LineBreak, LineHeight, PositionedGlyph, RemSize,
    RunGeometry, ScaleCx, TextBrush, TextCursorStyle, TextFont, TextLayout, TextLayoutInfo,
    TextLineYBounds,
};
use bevy_time::{Real, Time};
use parley::{BoundingBox, PositionedLayoutItem, StyleProperty};
use smallvec::SmallVec;
use swash::FontRef;
use taffy::MaybeMath;

// Blink paints the text fragment's font height, not the CSS line box:
// core/layout/inline/caret_rect.cc and platform/fonts/font_metrics.h.
fn text_fragment_caret_rect(
    editor: &parley::PlainEditor<TextBrush>,
    width: f32,
    viewport_width: f32,
    align_right: bool,
) -> Option<Rect> {
    let mut rect = bounding_box_to_rect(editor.cursor_geometry(width)?);
    let layout = editor.try_layout()?;
    let line = layout.lines().find(|line| {
        line.metrics().block_min_coord == rect.min.y
            && line.metrics().block_max_coord == rect.max.y
    })?;
    let line_metrics = line.metrics();
    let cluster = editor.raw_selection().focus().visual_clusters(layout)
        .into_iter().flatten()
        .filter(|cluster| cluster.line().metrics().block_min_coord == rect.min.y)
        .min_by(|a, b| {
            let distance = |cluster: &parley::Cluster<'_, TextBrush>| {
                let x = cluster.visual_offset().unwrap_or_default();
                (rect.min.x - x).abs().min((rect.min.x - x - cluster.advance()).abs())
            };
            distance(a).total_cmp(&distance(b))
        });
    let is_line_break = cluster.as_ref().is_some_and(|cluster| cluster.is_hard_line_break());
    let line_end = line_metrics.offset + line_metrics.advance;
    let min_x = if align_right { line_metrics.inline_min_coord.min(0.0) } else { line_metrics.inline_min_coord };
    let max_x = if align_right { line_end } else { viewport_width.max(line_end) } - width;
    rect.min.x = caret_inline_position(rect.min.x, width, is_line_break, min_x, max_x);
    rect.max.x = rect.min.x + width;
    let (ascent, descent) = cluster.map(|cluster| {
        let run = cluster.run();
        (run.metrics().ascent, run.metrics().descent)
    }).unwrap_or((line_metrics.ascent, line_metrics.descent));
    // InlineBoxState::ComputeTextMetrics adds half-leading to the rounded
    // font height. Parley's baseline rounds earlier, losing half a pixel when
    // the CSS line box and the font height have different parity.
    let line_ascent = line_metrics.ascent.round();
    let line_descent = line_metrics.descent.round();
    let baseline = line_metrics.block_min_coord
        + (line_metrics.line_height - line_ascent - line_descent) * 0.5
        + line_ascent;
    rect.min.y = baseline - ascent.round();
    rect.max.y = baseline + descent.round();
    Some(rect)
}

// Blink ComputeLocalCaretRectAtTextOffset centers the bar at the shaped text
// offset, then ClampAndRound snaps its inline location before paint snapping.
// Keep this separate from paint snapping: typing changes the shaped offset.
fn caret_inline_position(shaped_x: f32, width: f32, is_line_break: bool, min: f32, max: f32) -> f32 {
    // Blink LayoutUnit stores six fractional bits; this is not a cursor-size override.
    let layout_unit = |value: f32| ((value * 64.0) as i32) as f32 / 64.0;
    let min = layout_unit(min).ceil();
    let max = layout_unit(max).floor();
    if min >= max {
        return max;
    }
    let centered = layout_unit(shaped_x)
        - if is_line_break { 0.0 } else { layout_unit(width * 0.5) };
    (centered.clamp(min, max) + 0.5).floor()
}

struct TextInputMeasure {
    width: Option<f32>,
    height: Option<f32>,
}

/// Cached inputs that determine an editable text node's intrinsic size.
#[derive(Component, Default)]
pub struct EditableTextContentSizeState {
    visible_width: Option<f32>,
    visible_lines: Option<f32>,
}

impl crate::Measure for TextInputMeasure {
    fn measure(&mut self, measure_args: crate::MeasureArgs<'_>) -> Vec2 {
        let width = measure_args.resolve_width();
        let height = measure_args.resolve_height();

        let x = width
            .effective
            .unwrap_or(self.width.unwrap_or(match measure_args.available_width {
                crate::AvailableSpace::Definite(x) => x,
                crate::AvailableSpace::MinContent | crate::AvailableSpace::MaxContent => 0.0,
            }))
            .maybe_clamp(width.min, width.max);
        let y = height
            .effective
            .unwrap_or(self.height.unwrap_or(match measure_args.available_height {
                crate::AvailableSpace::Definite(y) => y,
                crate::AvailableSpace::MinContent | crate::AvailableSpace::MaxContent => 0.0,
            }))
            .maybe_clamp(height.min, height.max);

        Vec2::new(x, y).ceil()
    }
}

#[cfg(test)]
mod tests {
    use super::{caret_inline_position, caret_width_physical, TextInputMeasure};
    use crate::{AvailableSpace, Measure, MeasureArgs};
    use bevy_math::Vec2;
    use bevy_text::FontCx;
    use taffy::style::LengthPercentageAuto;

    #[test]
    fn typing_cursor_centers_and_rounds_shaped_offsets_before_paint() {
        for (shaped_x, width, line_break, min, max, expected) in [
            (0.0, 1.25, false, 0.0, 98.75, 0.0),
            (10.25, 1.25, false, 0.0, 98.75, 10.0),
            (10.75, 1.25, false, 0.0, 98.75, 10.0),
            (11.25, 1.25, false, 0.0, 98.75, 11.0),
            (99.75, 1.25, false, 0.0, 98.75, 98.0),
            (10.75, 1.25, true, 0.0, 98.75, 11.0),
            (-0.5, 0.0, true, -10.0, 10.0, 0.0),
            (0.0, 1.25, false, 0.75, 0.5, 0.0),
        ] {
            assert_eq!(caret_inline_position(shaped_x, width, line_break, min, max), expected);
        }
    }

    #[test]
    fn caret_width_matches_chromium_bar_caret_width() {
        // Chromium 156.0.8078.80: LocalFrameView::BarCaretWidth converts
        // max(1, WidgetBase::DIPsToBlinkSpace(1)) to a 6-bit LayoutUnit.
        for (device_scale, expected) in [
            (0.75, 1.0), (1.0, 1.0), (1.2, 76.0 / 64.0),
            (1.25, 1.25), (1.5, 1.5), (2.0, 2.0),
        ] {
            for ui_scale in [0.5, 1.0, 1.5, 2.0] {
                assert_eq!(caret_width_physical(Some(1.0), 0.1, 13.0,
                    device_scale * ui_scale, device_scale), expected,
                    "browser cursor width must not shrink with UI/font scaling");
            }
        }
    }

    #[test]
    fn caret_width_uses_device_independent_pixels_or_scaled_font_fallback() {
        for font_size in [10.0, 24.0] {
            assert_eq!(caret_width_physical(Some(1.0), 0.2, font_size, 1.0, 1.0), 1.0);
            assert_eq!(caret_width_physical(Some(1.0), 0.2, font_size, 2.0, 2.0), 2.0);
            assert_eq!(caret_width_physical(Some(2.5), 0.2, font_size, 2.0, 2.0), 5.0);
            assert_eq!(caret_width_physical(None, 0.2, font_size, 2.0, 2.0), 0.2 * font_size * 2.0);
            assert_eq!(caret_width_physical(None, 0.2, font_size, 1.0, 2.0), 0.2 * font_size);
        }
    }

    #[test]
    fn invalid_caret_width_inputs_produce_zero_geometry_width() {
        for invalid in [-1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(caret_width_physical(Some(invalid), 0.2, 10.0, 1.0, 1.0), 0.0);
            assert_eq!(caret_width_physical(None, invalid, 10.0, 1.0, 1.0), 0.0);
            assert_eq!(caret_width_physical(None, 0.2, invalid, 1.0, 1.0), 0.0);
            assert_eq!(caret_width_physical(Some(1.0), 0.2, 10.0, 1.0, invalid), 0.0);
        }
        assert_eq!(caret_width_physical(Some(0.0), 0.2, 10.0, 1.0, 1.0), 0.0);
        assert_eq!(caret_width_physical(Some(f32::MAX), 0.2, 10.0, 2.0, 2.0), 0.0);
    }

    #[test]
    fn auto_size_with_zero_minimum_preserves_intrinsic_input_size() {
        let mut style = taffy::Style::default();
        style.min_size.width = LengthPercentageAuto::length(0.0);
        style.min_size.height = LengthPercentageAuto::length(0.0);
        let mut font_system = FontCx::default();
        let mut measure = TextInputMeasure {
            width: Some(73.25),
            height: Some(18.5),
        };
        let size = measure.measure(MeasureArgs {
            known_width: None,
            known_height: None,
            available_width: AvailableSpace::MaxContent,
            available_height: AvailableSpace::MaxContent,
            font_system: &mut font_system,
            buffer: None,
            style: &style,
        });
        assert_eq!(size, Vec2::new(74.0, 19.0));
    }
}

fn query_family<'a, 'b>(
    family: &'a parley::FontFamilyName<'b>,
) -> parley::fontique::QueryFamily<'a> {
    match family {
        parley::FontFamilyName::Named(name) => parley::fontique::QueryFamily::Named(name.as_ref()),
        parley::FontFamilyName::Generic(generic) => {
            parley::fontique::QueryFamily::Generic(*generic)
        }
    }
}

/// If `visible_lines` or `visible_width` are `Some`, sets a `ContentSize` that determines:
/// - node height as `line_height * visible_lines`, using the resolved font line height.
/// - node width as `advance('0') * visible_width`, where `advance('0')` is looked up from font metrics.
pub fn update_editable_text_content_size(
    mut text_input_query: Query<(
        &EditableText,
        Ref<TextFont>,
        Ref<LineHeight>,
        Ref<ComputedUiRenderTargetInfo>,
        &mut ContentSize,
        &mut EditableTextContentSizeState,
    )>,
    fonts: Res<Assets<Font>>,
    mut font_cx: ResMut<FontCx>,
    rem_size: Res<RemSize>,
) {
    for (editable_text, text_font, line_height, target, mut content_size, mut size_state) in
        &mut text_input_query
    {
        let sizing_changed = size_state.visible_width != editable_text.visible_width
            || size_state.visible_lines != editable_text.visible_lines;
        if !(sizing_changed
            || text_font.is_changed()
            || line_height.is_changed()
            || target.is_changed()
            || rem_size.is_changed())
        {
            continue;
        }

        size_state.visible_width = editable_text.visible_width;
        size_state.visible_lines = editable_text.visible_lines;

        let font_size = text_font.font_size.eval(target.logical_size(), *rem_size);

        let width = editable_text.visible_width.and_then(|visible_width| {
            let font_context = &mut font_cx.context;
            let mut query = font_context
                .collection
                .query(&mut font_context.source_cache);

            match text_font.font.resolve_font_family_for(fonts.as_ref(), text_font.style, text_font.weight).ok()? {
                parley::FontFamily::Source(source) => {
                    query.set_families(
                        parley::FontFamilyName::parse_css_list(&source)
                            .map_while(Result::ok)
                            .collect::<SmallVec<[_; 4]>>()
                            .iter()
                            .map(query_family),
                    );
                }
                parley::FontFamily::Single(family) => {
                    query.set_families([query_family(&family)]);
                }
                parley::FontFamily::List(families) => {
                    query.set_families(families.iter().map(query_family));
                }
            }
            query.set_attributes(parley::fontique::Attributes::new(
                text_font.width.into(),
                text_font.style.into(),
                text_font.weight.into(),
            ));

            let mut width = None;
            query.matches_with(|query_font| {
                let Some((glyph_id, font_ref)) = query_font
                    .charmap()
                    .and_then(|char_map| char_map.map('0'))
                    .and_then(|glyph_id| u16::try_from(glyph_id).ok())
                    .zip(FontRef::from_index(
                        query_font.blob.as_ref(),
                        query_font.index as usize,
                    ))
                else {
                    return parley::fontique::QueryStatus::Continue;
                };

                let advance = font_ref
                    .glyph_metrics(&[])
                    .scale(font_size)
                    .advance_width(glyph_id);
                if advance.is_finite() {
                    width = Some(advance.max(0.0));
                    parley::fontique::QueryStatus::Stop
                } else {
                    parley::fontique::QueryStatus::Continue
                }
            });

            width.map(|width| width * visible_width * target.scale_factor())
        });

        let height = editable_text.visible_lines.map(|visible_lines| {
            let logical_line_height = match *line_height {
                LineHeight::Px(px) => px,
                LineHeight::RelativeToFont(scale) => scale * font_size,
            };
            visible_lines * logical_line_height * target.scale_factor()
        });

        if width.is_some() || height.is_some() {
            content_size.set(NodeMeasure::Custom(Box::new(TextInputMeasure {
                width,
                height,
            })));
        } else {
            content_size.clear();
        }
    }
}

/// Syncs each [`EditableText`] entity's [`PlainEditor`](parley::PlainEditor)
/// style properties to match its [`TextFont`], [`LineHeight`], and [`TextLayout`] components.
pub fn update_editable_text_styles(
    fonts: Res<Assets<Font>>,
    mut editable_text_query: Query<(
        &mut EditableText,
        Ref<TextFont>,
        Ref<LineHeight>,
        Ref<ComputedUiRenderTargetInfo>,
        Ref<TextLayout>,
    )>,
    rem_size: Res<RemSize>,
) {
    for (mut editable_text, text_font, line_height, target, text_layout) in
        editable_text_query.iter_mut()
    {
        if f32::EPSILON < (target.scale_factor() - editable_text.editor.get_scale()).abs() {
            editable_text.editor.set_scale(target.scale_factor());
        }

        if text_font.is_changed()
            || matches!(text_font.font_size, FontSize::Rem(_)) && rem_size.is_changed()
            || matches!(
                text_font.font_size,
                FontSize::Vw(_) | FontSize::Vh(_) | FontSize::VMin(_) | FontSize::VMax(_)
            ) && target.is_changed()
        {
            editable_text
                .editor
                .edit_styles()
                .insert(StyleProperty::FontSize(
                    text_font.font_size.eval(target.logical_size(), *rem_size),
                ));
        }

        if text_font.is_changed()
            && let Ok(resolved_family) = text_font.font.resolve_font_family_for(fonts.as_ref(), text_font.style, text_font.weight)
        {
            let family = resolved_family.into_owned();
            let style_set = editable_text.editor.edit_styles();
            style_set.insert(StyleProperty::FontFamily(family));
        }

        if text_font.is_changed() {
            let style_set = editable_text.editor.edit_styles();
            style_set.insert(StyleProperty::FontWeight(text_font.weight.into()));
            style_set.insert(StyleProperty::FontWidth(text_font.width.into()));
            style_set.insert(StyleProperty::FontStyle(text_font.style.into()));
            style_set.insert(StyleProperty::FontFeatures(
                (&text_font.font_features).into(),
            ));
            style_set.insert(StyleProperty::FontVariations(
                (&text_font.font_variations).into(),
            ));
            style_set.insert(StyleProperty::Brush(TextBrush::new(
                0,
                text_font.font_smoothing,
            )));
        }

        if line_height.is_changed() {
            let style_set = editable_text.editor.edit_styles();
            style_set.insert(StyleProperty::LineHeight(line_height.eval()));
        }

        if text_layout.is_changed() {
            let style_set = editable_text.editor.edit_styles();
            match text_layout.linebreak {
                LineBreak::AnyCharacter => {
                    style_set.insert(StyleProperty::WordBreak(parley::WordBreak::BreakAll));
                    style_set.insert(StyleProperty::OverflowWrap(parley::OverflowWrap::Normal));
                    style_set.insert(StyleProperty::TextWrapMode(parley::TextWrapMode::Wrap));
                }
                LineBreak::WordOrCharacter => {
                    style_set.insert(StyleProperty::WordBreak(parley::WordBreak::Normal));
                    style_set.insert(StyleProperty::OverflowWrap(parley::OverflowWrap::Anywhere));
                    style_set.insert(StyleProperty::TextWrapMode(parley::TextWrapMode::Wrap));
                }
                LineBreak::NoWrap => {
                    style_set.insert(StyleProperty::WordBreak(parley::WordBreak::Normal));
                    style_set.insert(StyleProperty::OverflowWrap(parley::OverflowWrap::Normal));
                    style_set.insert(StyleProperty::TextWrapMode(parley::TextWrapMode::NoWrap));
                }
                LineBreak::WordBoundary => {
                    style_set.insert(StyleProperty::WordBreak(parley::WordBreak::Normal));
                    style_set.insert(StyleProperty::OverflowWrap(parley::OverflowWrap::Normal));
                    style_set.insert(StyleProperty::TextWrapMode(parley::TextWrapMode::Wrap));
                }
            }

            editable_text
                .editor
                .set_alignment(text_layout.justify.into());
        }
    }
}

/// Syncs each [`EditableText`]'s viewport size with their `ComputedNode`'s content size before text edits are applied.
pub fn sync_editable_text_viewports(mut query: Query<(&mut EditableText, &ComputedNode)>) {
    for (mut editable_text, computed_node) in &mut query {
        let size = computed_node.content_box().size();
        if editable_text.viewport.size != size {
            editable_text.viewport.size = size;
            editable_text.editor.set_width(Some(size.x));
        }
    }
}

/// Refreshes the [`EditableText`]'s layout if stale and then writes it
/// it to [`TextLayoutInfo`] for rendering and picking.
/// Adds required glyphs to the texture atlas
pub fn update_editable_text_layout(
    mut font_cx: ResMut<FontCx>,
    mut layout_cx: ResMut<LayoutCx>,
    mut scale_cx: ResMut<ScaleCx>,
    mut font_atlas_set: ResMut<FontAtlasSet>,
    mut textures: ResMut<Assets<Image>>,
    mut input_field_query: Query<(
        Entity,
        &TextFont,
        &TextLayout,
        Ref<FontHinting>,
        Ref<ComputedUiRenderTargetInfo>,
        &ComputedUiTargetCamera,
        Option<&TextCursorStyle>,
        &mut EditableText,
        &mut TextLayoutInfo,
        &mut EditableTextGeneration,
    )>,
    rem_size: Res<RemSize>,
    cameras: Query<&bevy_camera::Camera>,
    input_focus: Option<Res<InputFocus>>,
    mut cursor_timer: Local<Duration>,
    mut previous_focus: Local<Option<Entity>>,
    time: Res<Time<Real>>,
) {
    *cursor_timer += time.delta();
    let current_focus = input_focus
        .as_ref()
        .and_then(|input_focus| input_focus.get());
    let focus_changed = *previous_focus != current_focus;

    for (
        entity,
        text_font,
        text_layout,
        hinting,
        target,
        target_camera,
        cursor_style,
        mut editable_text,
        mut info,
        mut generation,
    ) in input_field_query.iter_mut()
    {
        let cursor_width = editable_text.cursor_width;
        let cursor_blink_period = editable_text.cursor_blink_period;
        let cursor_margin = editable_text.cursor_margin;
        let viewport_before = editable_text.viewport;

        // Bypass change detection, we will mark editable_text as changed
        // at the bottom if genuinely changed, however editor.driver requires
        // a mut ref.
        let inner = editable_text.bypass_change_detection();
        let (editor, viewport) = (&mut inner.editor, &mut inner.viewport);

        let mut driver = editor.driver(font_cx.as_mut(), layout_cx.as_mut());

        driver.refresh_layout();

        let compose_range = driver.editor.raw_compose().clone();

        let layout_changed = driver.editor.generation() != **generation;
        if layout_changed {
            **generation = driver.editor.generation();
        }

        if layout_changed || hinting.is_changed() {
            let layout = driver.layout();

            info.scale_factor = layout.scale();
            info.size = (layout.full_width(), layout.height()).into();

            info.preedit_underline_rects.clear();
            info.glyphs.clear();
            info.run_geometry.clear();

            for (line_index, line) in layout.lines().enumerate() {
                for item in line.items() {
                    match item {
                        PositionedLayoutItem::GlyphRun(glyph_run) => {
                            let brush = glyph_run.style().brush;

                            let run = glyph_run.run();

                            let font_data = run.font();
                            let font_size = run.font_size();
                            let coords = run.normalized_coords();

                            let font_atlas_key = FontAtlasKey {
                                id: font_data.data.id() as u32,
                                index: font_data.index,
                                font_size_bits: font_size.to_bits(),
                                variations_hash: FixedHasher.hash_one(coords),
                                hinting: *hinting,
                                font_smoothing: brush.font_smoothing,
                            };

                            for glyph in glyph_run.positioned_glyphs() {
                                let font_atlases =
                                    font_atlas_set.entry(font_atlas_key).or_default();
                                let Ok(atlas_info) = get_glyph_atlas_info(
                                    font_atlases,
                                    GlyphCacheKey::new(glyph.id as u16),
                                )
                                .map(Ok)
                                .unwrap_or_else(|| {
                                    let font_ref = FontRef::from_index(
                                        font_data.data.as_ref(),
                                        font_data.index as usize,
                                    )
                                    .unwrap();
                                    let font_id = [font_data.data.id(), font_data.index.into()];

                                    let mut scaler = scale_cx
                                        .builder_with_id(font_ref, font_id)
                                        .size(font_size)
                                        .hint(matches!(*hinting, FontHinting::Enabled))
                                        .normalized_coords(coords)
                                        .build();
                                    add_glyph_to_atlas(
                                        font_atlases,
                                        textures.as_mut(),
                                        &mut scaler,
                                        text_font.font_smoothing,
                                        glyph.id as u16,
                                    )
                                }) else {
                                    continue;
                                };

                                info.glyphs.push(PositionedGlyph {
                                    position: Vec2::new(glyph.x, glyph.y)
                                        + atlas_info.rect.size() / 2.
                                        + atlas_info.offset,
                                    screen_position: None,
                                    atlas_info,
                                    section_index: brush.section_index,
                                    line_index: line_index as u32,
                                });
                            }

                            let metrics = run.metrics();
                            let underline_y = glyph_run.baseline() - metrics.underline_offset;
                            let underline_thickness = metrics.underline_size;

                            let run_text_range = run.text_range();
                            if let Some(cr) = &compose_range
                                && run_text_range.start < cr.end
                                && run_text_range.end > cr.start
                            {
                                let mut x = glyph_run.offset();
                                let mut underline_start_x = None;
                                let mut underline_end_x = x;

                                for cluster in run.visual_clusters() {
                                    let ct = cluster.text_range();
                                    if ct.start < cr.end && ct.end > cr.start {
                                        underline_start_x.get_or_insert(x);
                                        underline_end_x = x + cluster.advance();
                                    }
                                    x += cluster.advance();
                                }

                                if let Some(start_x) = underline_start_x {
                                    info.preedit_underline_rects.push(Rect {
                                        min: Vec2::new(start_x, underline_y),
                                        max: Vec2::new(
                                            underline_end_x,
                                            underline_y + underline_thickness,
                                        ),
                                    });
                                }
                            }

                            info.run_geometry.push(RunGeometry {
                                section_index: brush.section_index,
                                bounds: Rect {
                                    min: Vec2::new(
                                        glyph_run.offset(),
                                        line.metrics().block_min_coord,
                                    ),
                                    max: Vec2::new(
                                        glyph_run.offset() + glyph_run.advance(),
                                        line.metrics().block_max_coord,
                                    ),
                                },
                                strikethrough_y: glyph_run.baseline()
                                    - metrics.strikethrough_offset,
                                strikethrough_thickness: metrics.strikethrough_size,
                                underline_y,
                                underline_thickness,
                            });
                        }
                        PositionedLayoutItem::InlineBox(_inline) => {
                            // TODO: handle inline boxes
                        }
                    }
                }
            }

            info.selection_rects = driver
                .editor
                .selection_geometry()
                .iter()
                .map(|&b| bounding_box_to_rect(b.0))
                .collect();

            for i in 0..info.selection_rects.len().saturating_sub(1) {
                let [a, b] = &mut info.selection_rects[i..i + 2] else {
                    unreachable!();
                };
                if a.max.y < b.min.y {
                    a.max.y = b.min.y;
                }
            }
        }

        let full_layout_size = {
            let layout = driver.layout();
            Vec2::new(layout.full_width(), layout.height())
        };
        let is_focused = Some(entity) == current_focus;
        let cursor_reveal = is_focused
            .then(|| cursor_reveal_rect(&mut driver))
            .flatten();

        if is_focused {
            if focus_changed || layout_changed || *cursor_timer >= cursor_blink_period {
                *cursor_timer = Duration::ZERO;
            }

            let device_scale = target_camera.get()
                .and_then(|entity| cameras.get(entity).ok()?.target_scaling_factor())
                .unwrap_or(1.0);
            let width = caret_width_physical(
                cursor_style.and_then(|style| style.caret_width),
                cursor_width,
                text_font.font_size.eval(target.logical_size(), *rem_size),
                target.scale_factor(),
                device_scale,
            );
            info.cursor = text_fragment_caret_rect(driver.editor, width, viewport.size.x,
                            text_layout.justify == bevy_text::Justify::Right)
                .map(|rect| (width > 0.0 && *cursor_timer < cursor_blink_period / 2, rect));
        } else {
            info.cursor = driver
                .editor
                .cursor_geometry(0.)
                .map(bounding_box_to_rect)
                .map(|rect| (false, rect));
        }

        if focus_changed && let Some(cursor) = cursor_reveal {
            let line_bounds = driver
                .layout()
                .lines()
                .map(|line| TextLineYBounds::from_line(&line));
            viewport.reveal_caret(cursor, full_layout_size, cursor_margin, line_bounds);
        }
        let viewport_width = viewport.size.x;
        viewport.clamp_inside(Vec2::new(
            scrollable_text_layout_width(
                text_layout.linebreak,
                full_layout_size.x,
                viewport_width,
                cursor_reveal,
            ),
            full_layout_size.y,
        ));

        // Mark editable_text as changed if it has been, since we bypassed
        // change detection when taking a mut ref at the top
        if layout_changed || *viewport != viewport_before {
            editable_text.set_changed();
        }
    }

    *previous_focus = current_focus;
}

fn caret_width_physical(
    width: Option<f32>, relative_width: f32, font_size: f32,
    layout_scale: f32, device_scale: f32,
) -> f32 {
    fn valid(value: f32) -> bool {
        value.is_finite() && value >= 0.0
    }
    match width {
        Some(width) if valid(width) && valid(device_scale) => {
            let physical = width * device_scale;
            if !valid(physical) || physical == 0.0 { return 0.0; }
            // Chromium 156.0.8078.80: LocalFrameView::BarCaretWidth uses
            // max(1, WindowToViewportScalar(1)), not font/layout zoom. Its
            // LayoutUnit constructor then truncates to six fractional bits.
            ((physical.max(1.0) * 64.0) as i32) as f32 / 64.0
        }
        None if valid(relative_width) && valid(font_size) && valid(layout_scale) => {
            let physical = relative_width * font_size * layout_scale;
            if valid(physical) { physical } else { 0.0 }
        }
        _ => 0.0,
    }
}

fn bounding_box_to_rect(geom: BoundingBox) -> Rect {
    Rect {
        min: Vec2 {
            x: geom.x0 as f32,
            y: geom.y0 as f32,
        },
        max: Vec2 {
            x: geom.x1 as f32,
            y: geom.y1 as f32,
        },
    }
}
