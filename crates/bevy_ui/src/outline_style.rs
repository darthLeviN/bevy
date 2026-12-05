use bevy_ecs::{prelude::Component, reflect::ReflectComponent};
use bevy_reflect::{std_traits::ReflectDefault, Reflect};

/// Paint style for an [`Outline`](crate::Outline). Without this component outlines are solid.
///
/// Dashed outlines use a fixed dash and gap of three outline widths each.
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default, Debug)]
pub enum OutlineStyle {
    /// Paint a continuous outline.
    #[default]
    Solid,
    /// Paint dashes around the outline perimeter.
    Dashed,
}
