//! Image alpha masking for an isolated UI subtree.

use bevy_asset::Handle;
use bevy_ecs::{prelude::Component, reflect::ReflectComponent};
use bevy_image::Image;
use bevy_math::Vec2;
use bevy_reflect::{std_traits::ReflectDefault, Reflect};
#[cfg(feature = "serialize")]
use bevy_reflect::{ReflectDeserialize, ReflectSerialize};

use crate::BackgroundRepeat;

/// Sizes one tile of a UI image mask against the masking node's border box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Reflect)]
#[reflect(Default, Debug, PartialEq, Clone)]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize),
    reflect(Serialize, Deserialize)
)]
pub enum UiMaskSize {
    /// Use the image's intrinsic size in logical pixels.
    #[default]
    Auto,
    /// Fit the entire image inside the box without changing its aspect ratio.
    Contain,
    /// Fill the box without changing the image's aspect ratio.
    Cover,
}

/// Fraction of the space left after subtracting the mask tile from its box.
/// `(0, 0)` is top-left and `(0.5, 0.5)` centers the tile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Reflect)]
#[reflect(opaque, Default, Debug, PartialEq, Clone)]
pub struct UiMaskPosition(pub Vec2);

/// Applies the alpha of an image to the already-composited node and its UI
/// descendants. This affects paint, not layout or picking. The node's border box
/// is both the positioning and clipping box.
#[derive(Component, Clone, Debug, Default, PartialEq, Reflect)]
#[reflect(Component, Default, Debug, PartialEq, Clone)]
pub struct UiMask {
    /// None disables masking. An image that is not ready is fully transparent.
    pub image: Option<Handle<Image>>,
    /// Where to place the mask tile in its box.
    pub position: UiMaskPosition,
    /// How the image is sized.
    pub size: UiMaskSize,
    /// How the image tile repeats inside the border box.
    pub repeat: BackgroundRepeat,
}
