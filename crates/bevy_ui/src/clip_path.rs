use crate::Val2;
use bevy_ecs::{component::Component, reflect::ReflectComponent};
use bevy_math::Vec2;
use bevy_reflect::{prelude::ReflectDefault, Reflect};

/// A polygon used to clip a UI node and its descendants to its border box coordinates.
#[derive(Component, Clone, Debug, Default, PartialEq, Reflect)]
// A style change replaces the polygon, rather than patching its vertex list.
#[reflect(opaque, Component, Default, Debug, PartialEq, Clone)]
pub struct UiClipPath {
    /// The polygon's vertices, relative to the upper left of the border box.
    pub points: Vec<Val2>,
    /// Use the even-odd rule rather than the default nonzero winding rule.
    pub even_odd: bool,
}

#[derive(Clone, Copy)]
struct Edge {
    min: Vec2,
    max: Vec2,
    winding: i32,
}

impl Edge {
    fn x_at(self, y: f32) -> f32 {
        let t = (y - self.min.y) / (self.max.y - self.min.y);
        self.min.x + t * (self.max.x - self.min.x)
    }
}

// Break the polygon at vertices and at edge crossings. Between two breaks,
// the edge order is fixed and each filled span is a trapezoid. The pieces do
// not overlap, so clipping translucent paint does not increase its opacity.
pub(crate) fn polygon_triangles(points: &[Vec2], even_odd: bool) -> Vec<[Vec2; 3]> {
    let mut levels = points.iter().map(|p| p.y).collect::<Vec<_>>();
    let edges = points.iter().copied().zip(points.iter().copied().cycle().skip(1))
        .filter_map(|(a, b)| {
            if a.y < b.y { Some(Edge { min: a, max: b, winding: 1 }) }
            else if a.y > b.y { Some(Edge { min: b, max: a, winding: -1 }) }
            else { None }
        }).collect::<Vec<_>>();
    for (i, a) in edges.iter().copied().enumerate() {
        for b in edges[i + 1..].iter().copied() {
            let low = a.min.y.max(b.min.y);
            let high = a.max.y.min(b.max.y);
            if low >= high { continue; }
            let start = a.x_at(low) - b.x_at(low);
            let end = a.x_at(high) - b.x_at(high);
            if (start < 0.0 && end > 0.0) || (start > 0.0 && end < 0.0) {
                levels.push(low + (high - low) * (start / (start - end)));
            }
        }
    }
    levels.sort_unstable_by(f32::total_cmp);
    levels.dedup();
    let mut triangles = Vec::new();
    let mut crossings = Vec::new();
    for band in levels.windows(2) {
        let (top, bottom) = (band[0], band[1]);
        let mid = (top + bottom) * 0.5;
        crossings.clear();
        crossings.extend(edges.iter().copied().filter(|e| e.min.y <= top && e.max.y >= bottom));
        crossings.sort_unstable_by(|a, b| a.x_at(mid).total_cmp(&b.x_at(mid)));
        let mut winding = 0;
        for pair in crossings.windows(2) {
            let (l, r) = (pair[0], pair[1]);
            winding += l.winding;
            if if even_odd { winding % 2 == 0 } else { winding == 0 } { continue; }
            let (a, b) = (Vec2::new(l.x_at(top), top), Vec2::new(r.x_at(top), top));
            let (c, d) = (Vec2::new(r.x_at(bottom), bottom), Vec2::new(l.x_at(bottom), bottom));
            if a.x < b.x { triangles.push([a, b, c]); }
            if d.x < c.x { triangles.push([a, c, d]); }
        }
    }
    triangles
}
