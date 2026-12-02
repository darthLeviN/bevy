import bevy_render::view::View;
@if(SRGB_OUTPUT)
import bevy_render::color_operations::linear_to_srgb;

const TEXTURED = 1u;
const RIGHT_VERTEX = 2u;
const BOTTOM_VERTEX = 4u;
// must align with BORDER_* shader_flags from bevy_ui/render/mod.rs
const BORDER_LEFT: u32 = 256u;
const BORDER_TOP: u32 = 512u;
const BORDER_RIGHT: u32 = 1024u;
const BORDER_BOTTOM: u32 = 2048u;
const BORDER_ANY: u32 = BORDER_LEFT + BORDER_TOP + BORDER_RIGHT + BORDER_BOTTOM;
const INVERT: u32 = 4096u;
const GLYPH_ALPHA_MASK: u32 = 8192u;
const TRIANGLE: u32 = 16384u;
const TRIANGLE_DOWN: u32 = 32768u;


fn enabled(flags: u32, mask: u32) -> bool {
    return (flags & mask) != 0u;
}

@group(0) @binding(0) var<uniform> view: View;

struct VertexOutput {
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,

    @location(2) @interpolate(flat) size: vec2<f32>,
    @location(3) @interpolate(flat) flags: u32,
    @location(4) @interpolate(flat) radius_x: vec4<f32>,
    @location(5) @interpolate(flat) radius_y: vec4<f32>,
    @location(6) @interpolate(flat) border: vec4<f32>,

    /// Position relative to the center of the rectangle.
    @location(7) point: vec2<f32>,
    @builtin(position) position: vec4<f32>,
};

@vertex
fn vertex(
    @location(0) vertex_position: vec3<f32>,
    @location(1) vertex_uv: vec2<f32>,
    @location(2) vertex_color: vec4<f32>,
    @location(3) flags: u32,

    /// x: top left, y: top right, z: bottom right, w: bottom left.
    @location(4) radius_x: vec4<f32>,
    @location(5) radius_y: vec4<f32>,

    /// x: left, y: top, z: right, w: bottom.
    @location(6) border: vec4<f32>,
    @location(7) size: vec2<f32>,
    @location(8) point: vec2<f32>,
) -> VertexOutput {
    var out: VertexOutput;
    out.uv = vertex_uv;
    out.position = view.clip_from_world * vec4(vertex_position, 1.0);
    out.color = vertex_color;
    out.flags = flags;
    out.radius_x = radius_x;
    out.radius_y = radius_y;
    out.size = size;
    out.border = border;
    out.point = point;

    return out;
}

@group(1) @binding(0) var sprite_texture: texture_2d<f32>;
@group(1) @binding(1) var sprite_sampler: sampler;


/// Returns the radius of the corner closest to the given point.
///
/// Arguments:
///  - `point`          -> The point used to choose the closest corner.
///  - `corner_radii_x` -> The horizontal radius of each rounded corner.
///  - `corner_radii_y` -> The vertical radius of each rounded corner.
///                        Both ordered x: top left, y: top right, z: bottom right, w: bottom left.
fn select_corner_radius(
    point: vec2<f32>,
    corner_radii_x: vec4<f32>,
    corner_radii_y: vec4<f32>,
) -> vec2<f32> {
    // If 0.0 < y then select bottom left (w) and bottom right corner radius (z).
    // Else select top left (x) and top right corner radius (y).
    let rxs = select(corner_radii_x.xy, corner_radii_x.wz, 0.0 < point.y);
    let rys = select(corner_radii_y.xy, corner_radii_y.wz, 0.0 < point.y);
    // w and z are swapped above so that both pairs are in left to right order, otherwise this second
    // select statement would return the incorrect value for the bottom pair.
    return vec2(select(rxs.x, rxs.y, 0.0 < point.x), select(rys.x, rys.y, 0.0 < point.x));
}

/// The returned value is the shortest distance from the given point to the boundary of the rounded
/// box.
///
/// Negative values indicate that the point is inside the rounded box, positive values that the point
/// is outside, and zero is exactly on the boundary.
///
/// Arguments:
///  - `point`           -> The function will return the distance from this point to the closest point on
///                          the boundary.
///  - `size`            -> The maximum width and height of the box.
///  - `corner_radii_x`   -> The horizontal semi-axis of each rounded corner. Ordered counter clockwise starting top left.
///  - `corner_radii_y`   -> The vertical semi-axis of each rounded corner. Ordered counter clockwise starting top left.
fn sd_rounded_box(
    point: vec2<f32>,
    size: vec2<f32>,
    corner_radii_x: vec4<f32>,
    corner_radii_y: vec4<f32>,
) -> f32 {
    let radius = select_corner_radius(point, corner_radii_x, corner_radii_y);
    // Vector from the corner closest to the point, to the point.
    let corner_to_point = abs(point) - 0.5 * size;
    let straight_distance = max(corner_to_point.x, corner_to_point.y);
    if min(radius.x, radius.y) <= 0.0 {
        return straight_distance;
    }
    // Vector from the center of the corner ellipse to the point.
    let q = corner_to_point + radius;
    if q.x <= 0.0 || q.y <= 0.0 {
        return straight_distance;
    }

    let scaled = q / radius;
    let k = length(scaled);
    // Use the gradient of length(q / radius), not its square. The resulting
    // distance is exact for circles and does not diverge near the corner center.
    let corner_distance = (k - 1.0) * (k / length(scaled / radius));
    // The rounded box is contained in the straight box. Enforce that lower
    // bound so the inside distance meets the straight segments continuously.
    return max(straight_distance, corner_distance);
}

fn sd_inset_rounded_box(
    point: vec2<f32>,
    size: vec2<f32>,
    radius_x: vec4<f32>,
    radius_y: vec4<f32>,
    inset: vec4<f32>,
) -> f32 {
    let inner_size = size - inset.xy - inset.zw;
    let inner_center = inset.xy + 0.5 * inner_size - 0.5 * size;
    let inner_point = point - inner_center;

    var rx = radius_x;
    var ry = radius_y;

    // Top left corner.
    rx.x = rx.x - inset.x;
    ry.x = ry.x - inset.y;

    // Top right corner.
    rx.y = rx.y - inset.z;
    ry.y = ry.y - inset.y;

    // Bottom right corner.
    rx.z = rx.z - inset.z;
    ry.z = ry.z - inset.w;

    // Bottom left corner.
    rx.w = rx.w - inset.x;
    ry.w = ry.w - inset.w;

    let half_size = inner_size * 0.5;

    rx = min(max(rx, vec4(0.0)), vec4<f32>(half_size.x));
    ry = min(max(ry, vec4(0.0)), vec4<f32>(half_size.y));
    let is_zero_radius = min(rx, ry) <= vec4(0.0);
    rx = select(rx, vec4(0.0), is_zero_radius);
    ry = select(ry, vec4(0.0), is_zero_radius);

    return sd_rounded_box(inner_point, inner_size, rx, ry);
}

fn nearest_border_active(point_vs_mid: vec2<f32>, size: vec2<f32>, width: vec4<f32>, flags: u32) -> bool {
    if (flags & BORDER_ANY) == BORDER_ANY {
        return true;
    }

    // get point vs top left
    let point = clamp(point_vs_mid + size * 0.49999, vec2(0.0), size);

    // The AA fringe can reach the box boundary, where a zero-width side
    // must not participate in the nearest-side comparison (including 0/0).
    let has_width = width > vec4(0.0);
    let distance = select(
        vec4(1e30),
        vec4(point, size - point) / select(vec4(1.0), width, has_width),
        has_width,
    );
    let min_dist = min(min(distance.x, distance.y), min(distance.z, distance.w));

    return (has_width.x && enabled(flags, BORDER_LEFT) && min_dist == distance.x) ||
        (has_width.y && enabled(flags, BORDER_TOP) && min_dist == distance.y) ||
        (has_width.z && enabled(flags, BORDER_RIGHT) && min_dist == distance.z) ||
        (has_width.w && enabled(flags, BORDER_BOTTOM) && min_dist == distance.w);
}


/// Coverage of the pixel square by the local tangent of the SDF edge.
fn antialias_fill(distance: f32) -> f32 {
    let dx = abs(dpdx(distance));
    let dy = abs(dpdy(distance));
    let major = max(max(dx, dy), 1e-4);
    let minor = min(dx, dy);
    let t = max(0.5 * (major + minor) - abs(distance), 0.0);
    let tail = t * t / (2.0 * major * max(minor, 1e-4));
    let middle = (t - 0.5 * minor) / major;
    let outside = saturate(select(middle, tail, t < minor));
    return select(outside, 1.0 - outside, distance < 0.0);
}

fn rounded_box_hits(point: vec2<f32>, pixel_x: vec2<f32>, pixel_y: vec2<f32>,
                    size: vec2<f32>, radius_x: vec4<f32>, radius_y: vec4<f32>,
                    border: vec4<f32>) -> vec2<f32> {
    let has_hole = all(size > border.xy + border.zw);
    var outer_hits = 0.0;
    for (var y = 0u; y < 4u; y++) {
        for (var x = 0u; x < 4u; x++) {
            let offset = (vec2<f32>(f32(x), f32(y)) + 0.5) * 0.25 - 0.5;
            let p = point + offset.x * pixel_x + offset.y * pixel_y;
            if sd_rounded_box(p, size, radius_x, radius_y) < 0.0 {
                outer_hits += 1.0;
            }
        }
    }
    let outer = outer_hits / 16.0;
    if !has_hole || outer == 0.0 {
        return vec2<f32>(outer, 0.0);
    }

    // Only the opening side of the inner edge fades. Leave the outer curve
    // on its original subpixel coverage so this can't square off the corners.
    let depth = -sd_inset_rounded_box(point, size, radius_x, radius_y, border);
    if depth <= 0.0 {
        return vec2<f32>(outer, 0.0);
    }
    let dx = sd_inset_rounded_box(point + 0.5 * pixel_x, size, radius_x, radius_y, border)
           - sd_inset_rounded_box(point - 0.5 * pixel_x, size, radius_x, radius_y, border);
    let dy = sd_inset_rounded_box(point + 0.5 * pixel_y, size, radius_x, radius_y, border)
           - sd_inset_rounded_box(point - 0.5 * pixel_y, size, radius_x, radius_y, border);
    // Keep a fractional-pixel transition at curved edges without restoring
    // the half-opacity spill into the first pixel of an aligned opening.
    let width = max(0.8 * length(vec2<f32>(dx, dy)), 1e-4);
    return vec2<f32>(outer, outer * smoothstep(0.0, width, depth));
}

fn draw_uinode(
    color: vec4<f32>,
    point: vec2<f32>,
    size: vec2<f32>,
    radius_x: vec4<f32>,
    radius_y: vec4<f32>,
    border: vec4<f32>,
    flags: u32,
) -> vec4<f32> {
    let inner = sd_inset_rounded_box(point, size, radius_x, radius_y, border);
    let is_border = enabled(flags, BORDER_ANY);
    var outer = inner * select(1.0, -1.0, enabled(flags, INVERT));
    var mask = 1.0;
    if is_border {
        outer = sd_rounded_box(point, size, radius_x, radius_y);
        mask = select(0.0, 1.0, nearest_border_active(point, size, border, flags));
    }

    // Derivatives must be evaluated before branching on the node shape.
    @if(ANTI_ALIAS)
    let axis_width = max(fwidth(point), vec2<f32>(1e-4));
    @if(ANTI_ALIAS)
    // Differentiate each straight edge before taking the intersection. At a
    // square corner fwidth(max(dx, dy)) can count both one-pixel gradients.
    let square_edges = saturate(vec2<f32>(0.5) - (abs(point) - 0.5 * size) / axis_width);
    @if(ANTI_ALIAS)
    let square_fill = !is_border && !enabled(flags, INVERT) && all(border == vec4<f32>(0.0))
        && all(min(radius_x, radius_y) == vec4<f32>(0.0));
    @if(ANTI_ALIAS)
    let pixel_x = dpdx(point);
    @if(ANTI_ALIAS)
    let pixel_y = dpdy(point);
    @if(ANTI_ALIAS)
    var coverage = select(antialias_fill(outer), square_edges.x * square_edges.y, square_fill);
    @if(ANTI_ALIAS)
    if is_border {
        let hits = rounded_box_hits(point, pixel_x, pixel_y, size, radius_x, radius_y, border);
        coverage = hits.x - hits.y;
    }
    @else
    let coverage = 1.0 - step(0.0, select(outer, max(outer, -inner), is_border));
    return vec4(color.rgb, saturate(color.a * coverage * mask));
}

@fragment
fn fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    let texture_color = textureSample(sprite_texture, sprite_sampler, in.uv);

    // Only use the color sampled from the texture if the `TEXTURED` flag is enabled.
    // This allows us to draw both textured and untextured shapes together in the same batch.
    let color = select(in.color, in.color * texture_color, enabled(in.flags, TEXTURED));

    // Compute derivatives before branching on the per-node shape flag.
    let p = vec2(in.point.x, select(in.point.y, -in.point.y, enabled(in.flags, TRIANGLE_DOWN)));
    let half_size = max(in.size * 0.5 - vec2<f32>(1.0), vec2<f32>(0.001));
    let side = (abs(p.x) * half_size.y * 2.0 - (p.y + half_size.y) * half_size.x)
        / length(vec2(half_size.y * 2.0, half_size.x));
    let base = p.y - half_size.y;
    let side_width = max(fwidth(side), 1e-4);
    let base_width = max(fwidth(base), 1e-4);
    let triangle_coverage = saturate(0.5 - side / side_width) * saturate(0.5 - base / base_width);
    let rectangular = draw_uinode(color, in.point, in.size, in.radius_x, in.radius_y, in.border, in.flags);
    return ui_output(select(rectangular, vec4(color.rgb, color.a * triangle_coverage), enabled(in.flags, TRIANGLE)));
}

fn ui_output(color: vec4<f32>) -> vec4<f32> {
    @if(SRGB_OUTPUT)
    return vec4(linear_to_srgb(color.rgb), color.a);
    @else
    return color;
}

@fragment
fn glyph_fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    let texel = textureSample(sprite_texture, sprite_sampler, in.uv);
    // The pipeline blends straight alpha. Only color glyphs supply RGB;
    // interpolating the atlas's black padding must not change mask ink.
    let mask = enabled(in.flags, GLYPH_ALPHA_MASK);
    let rgb = select(in.color.rgb * texel.rgb, in.color.rgb, mask);
    let alpha = saturate(in.color.a * texel.a);
    return ui_output(vec4(rgb, alpha));
}

