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
const DASHED_OUTLINE: u32 = 65536u;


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
    @location(8) @interpolate(flat) pixel_steps: vec4<f32>,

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
    @location(9) pixel_steps: vec4<f32>,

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
    out.pixel_steps = pixel_steps;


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
struct RoundedBoxSample {
    distance: f32,
    normal: vec2<f32>,
};

fn sample_rounded_box(
    point: vec2<f32>,
    size: vec2<f32>,
    corner_radii_x: vec4<f32>,
    corner_radii_y: vec4<f32>,
) -> RoundedBoxSample {
    let radius = select_corner_radius(point, corner_radii_x, corner_radii_y);
    // Vector from the corner closest to the point, to the point.
    let corner_to_point = abs(point) - 0.5 * size;
    let straight_distance = max(corner_to_point.x, corner_to_point.y);
    let quadrant = select(vec2(-1.0), vec2(1.0), point >= vec2(0.0));
    let straight_normal = quadrant * select(vec2(0.0, 1.0), vec2(1.0, 0.0), corner_to_point.x >= corner_to_point.y);
    let straight = RoundedBoxSample(straight_distance, straight_normal);
    if min(radius.x, radius.y) <= 0.0 {
        return straight;
    }
    // Vector from the center of the corner ellipse to the point.
    let q = corner_to_point + radius;
    if q.x <= 0.0 || q.y <= 0.0 {
        return straight;
    }

    let scaled = q / radius;
    let k = length(scaled);
    let g = scaled / radius;
    let h = length(g);
    // Distance is exact for circles; for ellipses this is the existing approximation.
    let corner_distance = (k - 1.0) * (k / h);
    if corner_distance <= straight_distance {
        return straight;
    }
    let gradient = ((2.0 * k - 1.0) / k) * g
        - ((k - 1.0) * k / (h * h)) * (g / (radius * radius));
    return RoundedBoxSample(corner_distance, quadrant * normalize(gradient));
}

fn sd_rounded_box(point: vec2<f32>, size: vec2<f32>,
                  radius_x: vec4<f32>, radius_y: vec4<f32>) -> f32 {
    return sample_rounded_box(point, size, radius_x, radius_y).distance;
}

struct RoundedBoxGeometry {
    size: vec2<f32>,
    center: vec2<f32>,
    radius_x: vec4<f32>,
    radius_y: vec4<f32>,
};

fn inset_rounded_box(
    size: vec2<f32>,
    radius_x: vec4<f32>,
    radius_y: vec4<f32>,
    inset: vec4<f32>,
) -> RoundedBoxGeometry {
    let inner_size = size - inset.xy - inset.zw;
    let inner_center = 0.5 * (inset.xy - inset.zw);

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

    return RoundedBoxGeometry(inner_size, inner_center, rx, ry);
}

fn sd_inset_rounded_box(point: vec2<f32>, size: vec2<f32>, radius_x: vec4<f32>,
                        radius_y: vec4<f32>, inset: vec4<f32>) -> f32 {
    let inner = inset_rounded_box(size, radius_x, radius_y, inset);
    return sd_rounded_box(point - inner.center, inner.size, inner.radius_x, inner.radius_y);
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


fn sampled_coverage(point: vec2<f32>, size: vec2<f32>, radius_x: vec4<f32>,
                radius_y: vec4<f32>, border: vec4<f32>, flags: u32,
                pixel_steps: vec4<f32>) -> vec2<f32> {
    let inner = inset_rounded_box(size, radius_x, radius_y, border);
    if enabled(flags, BORDER_ANY) {
        let outer = RoundedBoxGeometry(size, vec2(0.0), radius_x, radius_y);
        return border_and_fill_coverage(point, outer, inner, pixel_steps);
    }
    let inverted = enabled(flags, INVERT);
    // Fill coverage is the maximum of a binary center hit and the bounded
    // pixel integral. Only a miss can benefit from integrating the AA fringe.
    if box_hit(point, inner, inverted) == 1.0 {
        return vec2(1.0);
    }
    return vec2(box_samples(point, inner, pixel_steps, inverted));
}

fn ui_node_coverages(
    point: vec2<f32>,
    size: vec2<f32>,
    radius_x: vec4<f32>,
    radius_y: vec4<f32>,
    border: vec4<f32>,
    flags: u32,
    pixel_steps: vec4<f32>,
) -> vec2<f32> {
    @if(ANTI_ALIAS)
    return sampled_coverage(point, size, radius_x, radius_y, border, flags, pixel_steps);
    @else {
        let inner = sd_inset_rounded_box(point, size, radius_x, radius_y, border);
        let is_border = enabled(flags, BORDER_ANY);
        let outer = select(inner * select(1.0, -1.0, enabled(flags, INVERT)),
                           sd_rounded_box(point, size, radius_x, radius_y), is_border);
        let coverage = 1.0 - step(0.0, select(outer, max(outer, -inner), is_border));
        return vec2(1.0 - step(0.0, outer), coverage);
    }
}

fn box_hit(point: vec2<f32>, shape: RoundedBoxGeometry, inverted: bool) -> f32 {
    if any(shape.size <= vec2(0.0)) { return select(0.0, 1.0, inverted); }
    let p = point - shape.center;
    let radius = select_corner_radius(p, shape.radius_x, shape.radius_y);
    let edge = abs(p) - 0.5 * shape.size;
    let corner = edge + radius;
    var test = max(edge.x, edge.y);
    if all(radius > vec2(0.0)) && all(corner > vec2(0.0)) {
        let ellipse = corner / radius;
        test = dot(ellipse, ellipse) - 1.0;
    }
    return 1.0 - step(0.0, select(test, -test, inverted));
}

fn arc_inset(depth: f32, rx: f32, ry: f32) -> f32 {
    if depth >= ry || ry <= 0.0 { return 0.0; }
    let t = depth / ry;
    return rx * (1.0 - sqrt(max(0.0, t * (2.0 - t))));
}

fn slice_edge(bounds: vec2<f32>, a: vec2<f32>, b: vec2<f32>, y: f32) -> vec2<f32> {
    if y >= min(a.y, b.y) && y < max(a.y, b.y) {
        let x = mix(a.x, b.x, (y - a.y) / (b.y - a.y));
        return vec2(min(bounds.x, x), max(bounds.y, x));
    }
    return bounds;
}

// Integrate the overlap of pixel and rounded-box chords in local space.
// Pixel basis vectors come from the inverse quad transform, not neighboring fragments.
fn box_samples(point: vec2<f32>, shape: RoundedBoxGeometry, pixel_steps: vec4<f32>, inverted: bool) -> f32 {
    return box_samples_clipped(point, shape, pixel_steps, inverted, vec4(-1e30, -1e30, 1e30, 1e30));
}

// Bounds clip non-repeating background images without clipping the border paint.
fn box_samples_clipped(point: vec2<f32>, shape: RoundedBoxGeometry, pixel_steps: vec4<f32>,
                       inverted: bool, bounds: vec4<f32>) -> f32 {
    let clip_min = bounds.xy - point;
    let clip_max = bounds.zw - point;
    let center_in_clip = all(clip_min <= vec2(0.0)) && all(clip_max > vec2(0.0));
    let center = select(select(0.0, 1.0, inverted), box_hit(point, shape, inverted), center_in_clip);
    @if(ANTI_ALIAS) {
        let p = point - shape.center;
        let half_size = 0.5 * shape.size;
        let edge = abs(p) - half_size;
        let radius = select_corner_radius(p, shape.radius_x, shape.radius_y);
        let corner = edge + radius;
        var direction = select(vec2(0.0, 1.0), vec2(1.0, 0.0), edge.x >= edge.y);
        if all(radius > vec2(0.0)) && all(corner > vec2(0.0)) {
            direction = corner / (radius * radius);
        }
        direction *= select(vec2(-1.0), vec2(1.0), p >= vec2(0.0));
        let axes = abs(vec2(dot(direction, pixel_steps.xy), dot(direction, pixel_steps.zw)));
        let tilt = saturate(sqrt(2.0) * min(axes.x, axes.y) / max(length(axes), 1e-20));
        let half_spread_px = 0.5 + 0.175 * tilt;
        let a = -half_spread_px * (pixel_steps.xy + pixel_steps.zw);
        let b = half_spread_px * (pixel_steps.xy - pixel_steps.zw);
        let extent = max(abs(a), abs(b));
        if any(half_size <= vec2(0.0)) || any(abs(p) - extent >= half_size)
            || any(clip_min >= extent) || any(clip_max <= -extent) || any(clip_max <= clip_min) {
            return select(0.0, 1.0, inverted);
        }

        if all(clip_min <= -extent) && all(clip_max >= extent)
            && box_hit(point+a, shape, false) * box_hit(point+b, shape, false) *
            box_hit(point-a, shape, false) * box_hit(point-b, shape, false) > 0.0 {
            return select(1.0, 0.0, inverted);
        }
        var area = 0.0;
        var pixel_area = 0.0;
        for (var i = 0; i < 16; i++) {
            let y = extent.y * ((f32(i) + 0.5) / 8.0 - 1.0);
            var span = slice_edge(vec2(extent.x, -extent.x), a, b, y);
            span = slice_edge(span, b, -a, y);
            span = slice_edge(span, -a, -b, y);
            span = slice_edge(span, -b, a, y);
            pixel_area += max(0.0, span.y - span.x);
            let local_y = p.y + y;
            let depth = half_size.y - abs(local_y);
            if depth >= 0.0 && y >= clip_min.y && y < clip_max.y {
                let rx = select(shape.radius_x.xy, shape.radius_x.wz, local_y > 0.0);
                let ry = select(shape.radius_y.xy, shape.radius_y.wz, local_y > 0.0);
                let left = -half_size.x + arc_inset(depth, rx.x, ry.x) - p.x;
                let right = half_size.x - arc_inset(depth, rx.y, ry.y) - p.x;
                area += max(0.0, min(min(right, span.y), clip_max.x) - max(max(left, span.x), clip_min.x));
            }
        }
        if pixel_area <= 0.0 { return center; }
        let fraction = saturate(area / pixel_area);
        return select(fraction, 1.0 - fraction, inverted);
    }
    @else {
        return center;
    }
}

fn inside_box_core(point: vec2<f32>, box_shape: RoundedBoxGeometry, extent: vec2<f32>) -> bool {
    let clearance = box_shape.size * 0.5 - abs(point - box_shape.center) - extent;
    return all(clearance > vec2(0.0)) &&
        (all(box_shape.radius_x < vec4(clearance.x)) || all(box_shape.radius_y < vec4(clearance.y)));
}

fn border_and_fill_coverage(point: vec2<f32>, outer_box: RoundedBoxGeometry,
                            inner_box: RoundedBoxGeometry, pixel_steps: vec4<f32>) -> vec2<f32> {
    // The border quad spans the entire panel. A pixel wholly inside both
    // boxes has full fill and zero stroke, even at the maximum AA spread.
    let extent = 0.675 * (abs(pixel_steps.xy) + abs(pixel_steps.zw));
    if inside_box_core(point, inner_box, extent) && inside_box_core(point, outer_box, extent) {
        return vec2(1.0, 0.0);
    }
    let outer = box_samples(point, outer_box, pixel_steps, false);
    let outside_inner = box_samples(point, inner_box, pixel_steps, true);
    return vec2(outer, max(outer + outside_inner - 1.0, 0.0));
}

// Approximate each elliptical quarter arc by its mean-radius length. The phase
// is continuous across corners and straight sides, including nonuniform radii.
fn outline_perimeter_position(point: vec2<f32>, size: vec2<f32>, rx: vec4<f32>, ry: vec4<f32>, width: f32) -> f32 {
    let half_size = max(size * 0.5 - vec2(width * 0.5), vec2(0.0));
    let x = max(rx - vec4(width * 0.5), vec4(0.0));
    let y = max(ry - vec4(width * 0.5), vec4(0.0));
    let arc = 0.78539816339 * (x + y);
    let top = max(0.0, 2.0 * half_size.x - x.x - x.y);
    let right = max(0.0, 2.0 * half_size.y - y.y - y.z);
    let bottom = max(0.0, 2.0 * half_size.x - x.z - x.w);
    let p = clamp(point, -half_size, half_size);
    if p.x >= half_size.x - x.y && p.y <= -half_size.y + y.y && x.y > 0.0 && y.y > 0.0 {
        let q = (p - vec2(half_size.x - x.y, -half_size.y + y.y)) / vec2(x.y, y.y);
        return top + arc.y * clamp(atan2(q.x, -q.y) / 1.57079632679, 0.0, 1.0);
    }
    if p.x >= half_size.x - x.z && p.y >= half_size.y - y.z && x.z > 0.0 && y.z > 0.0 {
        let q = (p - vec2(half_size.x - x.z, half_size.y - y.z)) / vec2(x.z, y.z);
        return top + arc.y + right + arc.z * clamp(atan2(q.y, q.x) / 1.57079632679, 0.0, 1.0);
    }
    if p.x <= -half_size.x + x.w && p.y >= half_size.y - y.w && x.w > 0.0 && y.w > 0.0 {
        let q = (p - vec2(-half_size.x + x.w, half_size.y - y.w)) / vec2(x.w, y.w);
        return top + arc.y + right + arc.z + bottom + arc.w * clamp(atan2(-q.x, q.y) / 1.57079632679, 0.0, 1.0);
    }
    if p.x <= -half_size.x + x.x && p.y <= -half_size.y + y.x && x.x > 0.0 && y.x > 0.0 {
        let q = (p - vec2(-half_size.x + x.x, -half_size.y + y.x)) / vec2(x.x, y.x);
        return top + arc.y + right + arc.z + bottom + arc.w + max(0.0, 2.0 * half_size.y - y.w - y.x) + arc.x * clamp(atan2(-q.y, -q.x) / 1.57079632679, 0.0, 1.0);
    }
    let edge = half_size - abs(p);
    if edge.y <= edge.x {
        if p.y < 0.0 { return clamp(p.x + half_size.x - x.x, 0.0, top); }
        return top + arc.y + right + arc.z + clamp(half_size.x - x.z - p.x, 0.0, bottom);
    }
    if p.x > 0.0 { return top + arc.y + clamp(p.y + half_size.y - y.y, 0.0, right); }
    return top + arc.y + right + arc.z + bottom + arc.w + clamp(half_size.y - y.w - p.y, 0.0, max(0.0, 2.0 * half_size.y - y.w - y.x));
}

fn draw_uinode(color: vec4<f32>, point: vec2<f32>, size: vec2<f32>, radius_x: vec4<f32>,
               radius_y: vec4<f32>, border: vec4<f32>, flags: u32, pixel_steps: vec4<f32>) -> vec4<f32> {
    let coverage = ui_node_coverages(point, size, radius_x, radius_y, border, flags, pixel_steps).y;
    var masked = enabled(flags, BORDER_ANY) && !nearest_border_active(point, size, border, flags);
    if enabled(flags, DASHED_OUTLINE) && border.x > 0.0 {
        let phase = outline_perimeter_position(point, size, radius_x, radius_y, border.x);
        masked = masked || (phase % (6.0 * border.x) >= 3.0 * border.x);
    }
    return vec4(color.rgb, select(saturate(color.a * coverage), 0.0, masked));
}

@fragment
fn fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    let color = sampled_color(in);

    if !enabled(in.flags, TRIANGLE) {
        return ui_output(draw_uinode(color, in.point, in.size, in.radius_x, in.radius_y, in.border, in.flags, in.pixel_steps));
    }
    let p = vec2(in.point.x, select(in.point.y, -in.point.y, enabled(in.flags, TRIANGLE_DOWN)));
    let half_size = max(in.size * 0.5 - vec2<f32>(1.0), vec2<f32>(0.001));
    let side = (abs(p.x) * half_size.y * 2.0 - (p.y + half_size.y) * half_size.x)
        / length(vec2(half_size.y * 2.0, half_size.x));
    let base = p.y - half_size.y;
    let side_normal = normalize(vec2(select(-1.0, 1.0, p.x >= 0.0) * half_size.y * 2.0,
        select(-half_size.x, half_size.x, enabled(in.flags, TRIANGLE_DOWN))));
    let side_width = max(abs(dot(side_normal, in.pixel_steps.xy)) + abs(dot(side_normal, in.pixel_steps.zw)), 1e-4);
    let base_width = max(abs(in.pixel_steps.y) + abs(in.pixel_steps.w), 1e-4);
    let triangle_coverage = saturate(0.5 - side / side_width) * saturate(0.5 - base / base_width);
    return ui_output(vec4(color.rgb, color.a * triangle_coverage));
}

fn ui_output(color: vec4<f32>) -> vec4<f32> {
    @if(SRGB_OUTPUT)
    return vec4(linear_to_srgb(color.rgb), color.a);
    @else
    return color;
}


fn sampled_color(in: VertexOutput) -> vec4<f32> {
    // Compute gradients before branching: one batch may mix fills and images.
    let dx = dpdx(in.uv);
    let dy = dpdy(in.uv);
    if !enabled(in.flags, TEXTURED) { return in.color; }
    let texel = textureSampleGrad(sprite_texture, sprite_sampler, in.uv, dx, dy);
    // Only color glyphs supply RGB; atlas padding must not darken mask ink.
    let rgb = select(in.color.rgb * texel.rgb, in.color.rgb, enabled(in.flags, GLYPH_ALPHA_MASK));
    return vec4(rgb, in.color.a * texel.a);
}

// Glyphs and pixel-aligned rectangular images/fills need no shape evaluation.
@fragment
fn glyph_fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    let color = sampled_color(in);
    return ui_output(vec4(color.rgb, saturate(color.a)));
}

