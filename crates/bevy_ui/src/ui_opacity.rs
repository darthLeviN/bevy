//! Render-only opacity for an isolated UI subtree.

use bevy_ecs::{prelude::Component, reflect::ReflectComponent};
use bevy_reflect::{std_traits::ReflectDefault, Reflect};
#[cfg(feature = "serialize")]
use bevy_reflect::{ReflectDeserialize, ReflectSerialize};

/// Opacity applied once to this node and its composed UI descendants, after
/// its [`crate::UiFilter`] operations. It does not affect layout or picking.
///
/// Values are clamped to `0..=1`; NaN is treated as fully opaque. A value of
/// one does not establish an additional render group by itself.
#[derive(Component, Clone, Copy, Debug, PartialEq, Reflect)]
#[reflect(Component, PartialEq, Default, Clone)]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize),
    reflect(Serialize, Deserialize)
)]
pub struct UiOpacity(pub f32);

impl Default for UiOpacity {
    fn default() -> Self {
        Self(1.0)
    }
}
