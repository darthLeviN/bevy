use core::fmt;

use bevy_ecs::component::Component;
use bevy_platform::sync::Arc;

use crate::{LayoutContext, Node};

type ResolveLength = dyn Fn(f32, &LayoutContext) -> f32 + Send + Sync;

/// A length resolved against a containing size during UI layout.
#[derive(Clone)]
pub struct DeferredLayoutLength(Arc<ResolveLength>);

impl DeferredLayoutLength {
    /// Creates a resolver receiving the containing size on the relevant axis, in
    /// physical pixels, and the node's layout context. It returns physical pixels.
    ///
    /// The resolver must be pure: layout can evaluate it more than once with
    /// different inputs. Replace the value to change its behavior rather than
    /// mutating captured state, which would leave cached layouts stale.
    /// When Taffy does not know the containing size during intrinsic layout, it
    /// treats the override as unresolved rather than retrying layout until stable.
    pub fn new(resolve: impl Fn(f32, &LayoutContext) -> f32 + Send + Sync + 'static) -> Self {
        Self(Arc::new(resolve))
    }

    pub(crate) fn resolve(&self, basis: f32, context: &LayoutContext) -> f32 {
        (self.0)(basis, context)
    }
}

impl fmt::Debug for DeferredLayoutLength {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeferredLayoutLength")
            .finish_non_exhaustive()
    }
}

/// Optional layout-time overrides for a [`Node`]'s preferred dimensions.
/// An unset override leaves the corresponding `Node` field in control.
#[derive(Component, Clone, Debug, Default)]
#[require(Node)]
pub struct DeferredUiSize {
    /// Overrides [`Node::width`].
    pub width: Option<DeferredLayoutLength>,
    /// Overrides [`Node::height`].
    pub height: Option<DeferredLayoutLength>,
    /// Overrides [`Node::right`].
    pub right: Option<DeferredLayoutLength>,
    /// Overrides [`Node::max_width`].
    pub max_width: Option<DeferredLayoutLength>,
}
