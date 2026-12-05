use bevy_math::{Affine2, Vec2};
use bevy_ui::CalculatedClip;
use smallvec::SmallVec;

const INLINE_CAPACITY: usize = 16;

type Fan<T> = SmallVec<[(Vec2, T); INLINE_CAPACITY]>;

pub(crate) struct ClipMesh<T>(SmallVec<[Fan<T>; 1]>);

impl<T: Copy> ClipMesh<T> {
    pub(crate) fn new(
        clip: Option<&CalculatedClip>, vertices: &[(Vec2, T)],
        interpolate: impl Fn(T, T, f32) -> T + Copy,
    ) -> Self {
        Self(clip_fans(clip, vertices, interpolate))
    }

    pub(crate) fn is_empty(&self) -> bool { self.0.is_empty() }
    pub(crate) fn vertices(&self) -> impl Iterator<Item = &(Vec2, T)> { self.0.iter().flatten() }
    pub(crate) fn vertex_count(&self) -> u32 { self.0.iter().map(|fan| fan.len() as u32).sum() }
    pub(crate) fn index_count(&self) -> u32 { self.0.iter().map(|fan| 3 * (fan.len() as u32 - 2)).sum() }
    pub(crate) fn indices(&self, base: u32) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().scan(base, |start, fan| {
            let base = *start;
            *start += fan.len() as u32;
            Some((1..fan.len() as u32 - 1).flat_map(move |i| [base, base + i, base + i + 1]))
        }).flatten()
    }
    pub(crate) fn triangles(&self) -> impl Iterator<Item = (Vec2, T)> + '_ {
        self.0.iter().flat_map(|fan| (1..fan.len() - 1).flat_map(|i| [fan[0], fan[i], fan[i + 1]]))
    }
}

/// Intersects a convex primitive with all rectangular and polygon clips.
/// Every returned fan covers a separate area of the original primitive.
pub(crate) fn clip_fans<T: Copy>(
    clip: Option<&CalculatedClip>,
    vertices: &[(Vec2, T)],
    interpolate: impl Fn(T, T, f32) -> T + Copy,
) -> SmallVec<[Fan<T>; 1]> {
    let fan = clip_polygon(clip, vertices, interpolate);
    if fan.is_empty() { return SmallVec::new(); }
    let mut fans: SmallVec<[Fan<T>; 1]> = smallvec::smallvec![fan];
    for shape in clip.map_or(&[][..], CalculatedClip::polygons) {
        let mut next = SmallVec::new();
        for fan in &fans {
            for &[a, b, c] in shape {
                let orientation = (b - a).perp_dot(c - a).signum();
                let mut visible = fan.clone();
                let mut scratch = SmallVec::new();
                for (start, end) in [(a, b), (b, c), (c, a)] {
                    let normal = (end - start).perp() * orientation;
                    edge_clip(&visible, &mut scratch, Affine2::IDENTITY, -start.dot(normal), normal, interpolate);
                    core::mem::swap(&mut visible, &mut scratch);
                    if visible.len() < 3 { break; }
                }
                if visible.len() >= 3 { next.push(visible); }
            }
        }
        fans = next;
    }
    fans
}

/// Clips a polygon using the [Sutherland-Hodgman](https://en.wikipedia.org/wiki/Sutherland-Hodgman_algorithm)
/// algorithm and interpolates the attribute values.
///
/// # Arguments
/// * `clip` - The clipping regions to apply. If `None`, the input polygon is returned unchanged.
/// * `vertices` - The polygon vertices and associated attribute values. The vertices should be in boundary order (either direction), forming a convex polygon.
/// * `interpolate` - Interpolates attribute values for new vertices at clip intersections.
///
/// Returns the resulting clipped polygon as a list of vertices forming a triangle fan.
pub fn clip_polygon<T: Copy>(
    clip: Option<&CalculatedClip>,
    vertices: &[(Vec2, T)],
    interpolate: impl Fn(T, T, f32) -> T + Copy,
) -> SmallVec<[(Vec2, T); INLINE_CAPACITY]> {
    // If less than 3 vertices, there's no visible region to clip.
    if vertices.len() < 3 {
        return SmallVec::new();
    }

    let Some(clip) = clip else {
        return SmallVec::from_slice(vertices);
    };
    let Some(rects) = clip.rects() else {
        return SmallVec::new();
    };

    let mut visible_region = SmallVec::from_slice(vertices);
    let mut scratch = SmallVec::new();

    for region in rects {
        if visible_region.len() < 3 {
            break;
        }

        for (edge, distance_normal) in [
            (-region.rect.min.x, Vec2::X),
            (region.rect.max.x, Vec2::NEG_X),
            (region.rect.max.y, Vec2::NEG_Y),
            (-region.rect.min.y, Vec2::Y),
        ] {
            if edge.is_finite() {
                edge_clip(
                    &visible_region,
                    &mut scratch,
                    region.world_to_clip_local,
                    edge,
                    distance_normal,
                    interpolate,
                );
                core::mem::swap(&mut visible_region, &mut scratch);
            }
        }
    }

    if visible_region.len() < 3 {
        visible_region.clear();
    }

    visible_region
}

fn edge_clip<T: Copy>(
    input: &[(Vec2, T)],
    output: &mut SmallVec<[(Vec2, T); INLINE_CAPACITY]>,
    world_to_clip: Affine2,
    edge: f32,
    distance_normal: Vec2,
    interpolate: impl Fn(T, T, f32) -> T + Copy,
) {
    output.clear();

    let Some(mut previous) = input.last().copied() else {
        return;
    };
    let mut previous_distance = world_to_clip
        .transform_point2(previous.0)
        .dot(distance_normal)
        + edge;
    let mut is_previous_visible = 0. <= previous_distance;

    for &vertex in input {
        let distance = world_to_clip
            .transform_point2(vertex.0)
            .dot(distance_normal)
            + edge;
        let is_visible = 0. <= distance;
        // If inside != previous_inside, the previous -> vertex edge crossed the clip rect edge and we
        // add a new vertex at the intersection.
        if is_visible != is_previous_visible {
            let t = previous_distance / (previous_distance - distance);
            output.push((
                previous.0.lerp(vertex.0, t),
                interpolate(previous.1, vertex.1, t),
            ));
        }
        if is_visible {
            output.push(vertex);
        }
        previous = vertex;
        previous_distance = distance;
        is_previous_visible = is_visible;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_math::{vec2, Affine2, Mat2, Rect, Rot2};
    use bevy_ui::{CalculatedClip, CalculatedClipRect};

    fn calculated_clip(regions: impl IntoIterator<Item = CalculatedClipRect>) -> CalculatedClip {
        CalculatedClip::Rects(regions.into_iter().collect())
    }

    fn quad() -> [(Vec2, Vec2); 4] {
        [
            (vec2(-1., -1.), vec2(-1., -1.)),
            (vec2(1., -1.), vec2(1., -1.)),
            (vec2(1., 1.), vec2(1., 1.)),
            (vec2(-1., 1.), vec2(-1., 1.)),
        ]
    }

    #[test]
    fn polygon_paint_keeps_separate_fans_and_interpolates_uvs() {
        let mut clip = CalculatedClip::default();
        clip.push_polygon(vec![
            [vec2(-1., -1.), vec2(-0.5, -1.), vec2(-1., 1.)],
            [vec2(0.5, -1.), vec2(1., -1.), vec2(1., 1.)],
        ]);
        clip.push_rect(Rect::from_corners(vec2(-1., -0.5), vec2(1., 0.5)), Affine2::IDENTITY);
        let mesh = ClipMesh::new(Some(&clip), &quad(), Vec2::lerp);
        let vertices = mesh.vertices().copied().collect::<Vec<_>>();
        let indices = mesh.indices(0).collect::<Vec<_>>();
        assert_eq!(mesh.index_count() as usize, indices.len());
        assert!(!indices.is_empty());
        assert!(vertices.iter().all(|(p, uv)| p.abs_diff_eq(*uv, 1e-5)));
        let mut area = 0.;
        for triangle in indices.chunks_exact(3) {
            let [a, b, c] = [triangle[0], triangle[1], triangle[2]].map(|i| vertices[i as usize].0);
            assert!(a.x.signum() == b.x.signum() && b.x.signum() == c.x.signum());
            area += (b - a).perp_dot(c - a).abs() * 0.5;
        }
        assert!((area - 0.5).abs() < 1e-5);
    }

    #[test]
    fn unclipped_quad_returns_all_vertices() {
        assert_eq!(clip_polygon(None, &quad(), Vec2::lerp).len(), 4);
    }

    #[test]
    fn fully_clipped_returns_empty_vertices_list() {
        assert!(clip_polygon(Some(&CalculatedClip::FullyClipped), &quad(), Vec2::lerp).is_empty());
    }

    #[test]
    fn trim_quad_with_axis_aligned_clip() {
        let clip = calculated_clip([CalculatedClipRect {
            rect: Rect {
                min: vec2(0., -0.5),
                max: vec2(0.5, 0.5),
            },
            world_to_clip_local: Affine2::IDENTITY,
        }]);
        let clipped = clip_polygon(Some(&clip), &quad(), Vec2::lerp);

        assert_eq!(clipped.len(), 4);
        assert!(clipped.iter().all(|(v, _)| 0. <= v.x && v.x <= 0.5));
        assert!(clipped.iter().all(|(v, _)| -0.5 <= v.y && v.y <= 0.5));
    }

    #[test]
    fn nested_clip_rects_compose() {
        let vertices = clip_polygon(
            Some(&calculated_clip([
                CalculatedClipRect {
                    rect: Rect {
                        min: vec2(-0.75, -0.75),
                        max: vec2(0.75, 0.75),
                    },
                    world_to_clip_local: Affine2::IDENTITY,
                },
                CalculatedClipRect {
                    rect: Rect {
                        min: vec2(-0.25, -1.),
                        max: vec2(0.25, 1.),
                    },
                    world_to_clip_local: Affine2::from_mat2(Mat2::from(Rot2::radians(0.3)))
                        .inverse(),
                },
            ])),
            &quad(),
            Vec2::lerp,
        );

        assert!(!vertices.is_empty());
        assert!(vertices.iter().all(|(v, _)| -0.75 <= v.x && v.x <= 0.75));
    }

    #[test]
    fn quad_outside_clip_rect_returns_empty_vertices_list() {
        assert!(clip_polygon(
            Some(&calculated_clip([CalculatedClipRect {
                rect: Rect {
                    min: vec2(2., 2.),
                    max: vec2(3., 3.),
                },
                world_to_clip_local: Affine2::IDENTITY,
            }])),
            &quad(),
            Vec2::lerp
        )
        .is_empty());
    }
}
