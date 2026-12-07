use bevy_color::{
    palettes::tailwind::{SKY_300, SKY_400, SLATE_700},
    Color,
};
use bevy_ecs::{component::Component, reflect::ReflectComponent};
use bevy_reflect::{std_traits::ReflectDefault, Reflect};

/// Controls text cursor appearance.
///
/// When this component on the same entity as an [`EditableText`](`crate::EditableText`) ,
/// and the [`UiRenderPlugin`](https://docs.rs/bevy/latest/bevy/ui_render/struct.UiRenderPlugin.html)
/// is active, a simple rectangle will be drawn for the cursor.
/// This is an optional component, to allow for stylistic cursors.
#[derive(Component, Clone, Copy, Debug, PartialEq, Reflect)]
#[reflect(Component, Default, Clone, PartialEq)]
pub struct TextCursorStyle {
    /// Color of the cursor
    pub color: Color,
    /// Cursor width in device-independent pixels, independent of font size and [`UiScale`](https://docs.rs/bevy_ui/latest/bevy_ui/struct.UiScale.html).
    /// Nonzero widths use Chromium's one-physical-pixel minimum and 1/64-pixel layout quantization.
    /// `None` uses [`EditableText::cursor_width`](crate::EditableText::cursor_width), relative to font size and UI scale.
    /// Zero, non-finite or negative widths do not paint a cursor.
    pub caret_width: Option<f32>,
    /// Background color of selected text
    pub selection_color: Color,
    /// Background color of unfocused selected text
    ///
    /// In many applications, this is completely transparent.
    /// This reduces visual clutter of de-emphasized text inputs.
    pub unfocused_selection_color: Color,
    /// If some, overrides the color of selected text
    pub selected_text_color: Option<Color>,
    /// Corner radius of selection highlight rectangles, normalized relative to the selection height.
    ///
    /// Values are clamped between `0.0` and `0.5`.
    pub selection_radius: f32,
}

impl Default for TextCursorStyle {
    fn default() -> Self {
        Self {
            color: Color::from(SLATE_700),
            // Blink's LocalFrameView::BarCaretWidth uses a nominal one-DIP bar:
            // https://github.com/chromium/chromium/blob/156.0.8078.80/third_party/blink/renderer/core/frame/local_frame_view.cc
            caret_width: Some(1.0),
            selection_color: Color::from(SKY_300),
            unfocused_selection_color: Color::from(SKY_400),
            selected_text_color: None,
            selection_radius: 0.,
        }
    }
}
