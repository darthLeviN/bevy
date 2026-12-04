import bevy_render::view::View;
import package::ui::{RoundedBoxGeometry, border_and_fill_coverage, box_samples_clipped, draw_uinode, inset_rounded_box, ui_output};

import bevy_render::color_operations::{
    mix_oklch,
    mix_oklch_long,
    mix_hsv,
    mix_hsv_long,
    mix_hsl,
    mix_hsl_long,
    mix_okhsl,
    mix_okhsl_long,
    oklch_to_linear_rgb,
    hsv_to_linear_rgb,
    hsl_to_linear_rgb,
    oklab_to_linear_rgb,
    okhsl_to_linear_rgb,
    srgb_to_linear,
};

import bevy_render::maths::PI;

const TAU: f32 = 2. * PI;

const RIGHT_VERTEX = 2u;
const BOTTOM_VERTEX = 4u;
// must align with BORDER_* shader_flags from bevy_ui/render/mod.rs
const RADIAL: u32 = 16u;
const FILL_START: u32 = 32u;
const FILL_END: u32 = 64u;
const CONIC: u32 = 128u;
const BORDER_LEFT: u32 = 256u;
const BORDER_TOP: u32 = 512u;
const BORDER_RIGHT: u32 = 1024u;
const BORDER_BOTTOM: u32 = 2048u;
const BORDER_ANY: u32 = BORDER_LEFT + BORDER_TOP + BORDER_RIGHT + BORDER_BOTTOM;
// Background image flags from gradient.rs.
const BACKGROUND_IMAGE: u32 = 65536u;
const REPEAT_X: u32 = 131072u;
const REPEAT_Y: u32 = 262144u;


fn enabled(flags: u32, mask: u32) -> bool {
    return (flags & mask) != 0u;
}

@group(0) @binding(0) var<uniform> view: View;

struct GradientVertexOutput {
    @location(0) @interpolate(flat) pixel_steps: vec4<f32>,
    @location(1) @interpolate(flat) size: vec2<f32>,
    @location(2) @interpolate(flat) flags: u32,
    @location(3) @interpolate(flat) radius_x: vec4<f32>,
    @location(4) @interpolate(flat) radius_y: vec4<f32>,
    @if(!COMBINED_BORDER_PIPELINE) @location(5) @interpolate(flat) border: vec4<f32>,
    @if(COMBINED_BORDER_PIPELINE) @location(5) @interpolate(flat) inner_box: vec4<f32>,

    /// Position relative to the center of the rectangle.
    @location(6) point: vec2<f32>,
    @location(7) @interpolate(flat) gradient_axes: vec4<f32>,
    @location(8) @interpolate(flat) start_color: vec4<f32>,
    @location(9) @interpolate(flat) end_color: vec4<f32>,
    @location(10) @interpolate(flat) stop_data: vec3<f32>,
    @location(11) @interpolate(flat) border_color: vec4<f32>,
    @location(12) @interpolate(flat) tile: vec4<f32>,
    @location(13) @interpolate(flat) clip_inset: vec4<f32>,
    @if(COMBINED_BORDER_PIPELINE) @location(14) @interpolate(flat) inner_radius_x: vec4<f32>,
    @if(COMBINED_BORDER_PIPELINE) @location(15) @interpolate(flat) inner_radius_y: vec4<f32>,
    @builtin(position) position: vec4<f32>,
};

@vertex
fn vertex(
    @location(0) vertex_position: vec3<f32>,
    @location(1) pixel_steps: vec4<f32>,
    @location(2) flags: u32,

    /// x: top left, y: top right, z: bottom right, w: bottom left.
    @location(3) radius_x: vec4<f32>,
    @location(4) radius_y: vec4<f32>,

    /// x: left, y: top, z: right, w: bottom.
    @location(5) border: vec4<f32>,
    @location(6) size: vec2<f32>,
    @location(7) point: vec2<f32>,
    @location(8) gradient_axes: vec4<f32>,
    @location(9) start_color: vec4<f32>,
    @location(10) end_color: vec4<f32>,
    @location(11) stop_data: vec3<f32>,
    @location(12) border_color: vec4<f32>,
    @location(13) tile: vec4<f32>,
    @location(14) clip_inset: vec4<f32>,
) -> GradientVertexOutput {
    var out: GradientVertexOutput;
    out.position = view.clip_from_world * vec4(vertex_position, 1.0);
    out.pixel_steps = pixel_steps;
    out.size = size;
    out.flags = flags;
    out.radius_x = radius_x;
    out.radius_y = radius_y;
    out.point = point;
    out.gradient_axes = gradient_axes;
    out.start_color = start_color;
    out.end_color = end_color;
    out.stop_data = stop_data;
    out.border_color = border_color;
    out.tile = tile;
    out.clip_inset = clip_inset;
    @if(!COMBINED_BORDER_PIPELINE) {
        out.border = border;
    }
    @if(COMBINED_BORDER_PIPELINE) {
        let inner = inset_rounded_box(size, radius_x, radius_y, border);
        out.inner_box = vec4(inner.size, inner.center);
        out.inner_radius_x = inner.radius_x;
        out.inner_radius_y = inner.radius_y;
    }

    return out;
}

@fragment
fn fragment(in: GradientVertexOutput) -> @location(0) vec4<f32> {
    let g_start = in.gradient_axes.xy;
    let dir = in.gradient_axes.zw;
    let start_len = in.stop_data.x;
    let end_len = in.stop_data.y;
    var gradient_point = in.point;
    var tile_bounds = vec4(-1e30, -1e30, 1e30, 1e30);
    var clips_tile = false;
    if enabled(in.flags, BACKGROUND_IMAGE) {
        let origin = in.tile.xy;
        let size = in.tile.zw;
        let repeats = vec2(enabled(in.flags, REPEAT_X), enabled(in.flags, REPEAT_Y));
        clips_tile = !all(repeats);
        if all(size > vec2(0.0)) {
            let local = in.point - origin;
            let wrapped = local - size * floor(local / size);
            gradient_point = select(clamp(local, vec2(0.0), size), wrapped, repeats) - 0.5 * size;
            tile_bounds = vec4(select(origin, vec2(-1e30), repeats),
                               select(origin + size, vec2(1e30), repeats));
        } else {
            clips_tile = true;
            tile_bounds = vec4(0.0);
            gradient_point = vec2(0.0);
        }
    }

    var g_distance: f32;
    if enabled(in.flags, RADIAL) {
        g_distance = radial_distance(gradient_point, g_start, dir.x);
    } else if enabled(in.flags, CONIC) {
        g_distance = conic_distance(dir.x, gradient_point, g_start);
    } else {
        g_distance = linear_distance(gradient_point, g_start, dir);
    }

    let gradient_color = interpolate_gradient(
        g_distance,
        in.start_color,
        start_len,
        in.end_color,
        end_len,
        in.stop_data.z,
        in.flags
    );

    @if(COMBINED_BORDER_PIPELINE) {
        let outer_box = RoundedBoxGeometry(in.size, vec2(0.0), in.radius_x, in.radius_y);
        let inner_box = RoundedBoxGeometry(in.inner_box.xy, in.inner_box.zw, in.inner_radius_x, in.inner_radius_y);
        let coverage = border_and_fill_coverage(in.point, outer_box, inner_box, in.pixel_steps);
        let outer = coverage.x;
        let stroke = coverage.y;
        let owns = (g_distance >= start_len || enabled(in.flags, FILL_START))
            && (g_distance < end_len || enabled(in.flags, FILL_END));
        var fill = gradient_color;
        if start_len == end_len {
            fill = select(convert_to_linear_rgba(in.start_color), convert_to_linear_rgba(in.end_color), g_distance >= end_len);
        }
        let clips_background = any(in.clip_inset > vec4(0.0));
        var fill_coverage = outer;
        var fill_under_border = stroke;
        if clips_background || clips_tile {
            let fill_box = inset_rounded_box(in.size, in.radius_x, in.radius_y, in.clip_inset);
            fill_coverage = box_samples_clipped(in.point, fill_box, in.pixel_steps, false, tile_bounds);
            if clips_background {
                // Padding- and content-box backgrounds do not underpaint the border.
                fill_coverage = min(fill_coverage, outer - stroke);
                fill_under_border = 0.0;
            } else {
                let inner_fill = box_samples_clipped(in.point, inner_box, in.pixel_steps, false, tile_bounds);
                fill_under_border = clamp(fill_coverage - inner_fill, 0.0, stroke);
            }
        }

        // Compose the clipped fill and the border once, in the target blend space.
        let background = ui_output(fill);
        let border = ui_output(in.border_color);
        let border_alpha = border.a * stroke;
        let fill_alpha = background.a * (fill_coverage - border.a * fill_under_border);
        let alpha = border_alpha + fill_alpha;
        let rgb = (border.rgb * border_alpha + background.rgb * fill_alpha) / max(alpha, 1e-6);
        return vec4(rgb, select(0.0, alpha, owns));
    }
    @if(!COMBINED_BORDER_PIPELINE) {
        if clips_tile {
            let fill_box = inset_rounded_box(in.size, in.radius_x, in.radius_y, in.clip_inset);
            let coverage = box_samples_clipped(in.point, fill_box, in.pixel_steps, false, tile_bounds);
            return ui_output(vec4(gradient_color.rgb, gradient_color.a * coverage));
        }
        return ui_output(draw_uinode(gradient_color, in.point, in.size, in.radius_x, in.radius_y, in.border, in.flags, in.pixel_steps));
    }
}

fn rem_euclid(a: f32, b: f32) -> f32 {
    return ((a % b) + b) % b;
}

// These functions are used to calculate the distance in gradient space from the start of the gradient to the point.
// The distance in gradient space is then used to interpolate between the start and end colors.

fn linear_distance(
    point: vec2<f32>,
    g_start: vec2<f32>,
    g_dir: vec2<f32>,
) -> f32 {
    return dot(point - g_start, g_dir);
}

fn radial_distance(
    point: vec2<f32>,
    center: vec2<f32>,
    ratio: f32,
) -> f32 {
    let d = point - center;
    return length(vec2(d.x, d.y * ratio));
}

fn conic_distance(
    start: f32,
    point: vec2<f32>,
    center: vec2<f32>,
) -> f32 {
    let d = point - center;
    let angle = atan2(-d.x, d.y) + PI;
    return (((angle - start) % TAU) + TAU) % TAU;
}

/// Mix the colors, choosing the appropriate interpolation method for the given color space
fn mix_colors(
    start_color: vec3<f32>,
    end_color: vec3<f32>,
    t: f32,
) -> vec3<f32> {
@if(IN_OKLCH)
    return mix_oklch(start_color, end_color, t);
@elif(IN_OKLCH_LONG)
    return mix_oklch_long(start_color, end_color, t);
@elif(IN_HSV)
    return mix_hsv(start_color, end_color, t);
@elif(IN_HSV_LONG)
    return mix_hsv_long(start_color, end_color, t);
@elif(IN_HSL)
    return mix_hsl(start_color, end_color, t);
@elif(IN_HSL_LONG)
    return mix_hsl_long(start_color, end_color, t);
@elif(IN_OKHSL)
    return mix_okhsl(start_color, end_color, t);
@elif(IN_OKHSL_LONG)
    return mix_okhsl_long(start_color, end_color, t);
@else
    // Just lerp in linear RGBA, OkLab and SRGBA spaces
    return mix(start_color, end_color, t);
}

/// Convert a color from the interpolation color space to linear rgba
fn convert_to_linear_rgba(
    color: vec4<f32>,
) -> vec4<f32> {
@if(IN_OKLCH)
    let rgb = oklch_to_linear_rgb(color.xyz);
@elif(IN_OKLCH_LONG)
    let rgb = oklch_to_linear_rgb(color.xyz);
@elif(IN_OKHSL)
    let rgb = okhsl_to_linear_rgb(color.xyz);
@elif(IN_OKHSL_LONG)
    let rgb = okhsl_to_linear_rgb(color.xyz);
@elif(IN_HSV)
    let rgb = hsv_to_linear_rgb(color.xyz);
@elif(IN_HSV_LONG)
    let rgb = hsv_to_linear_rgb(color.xyz);
@elif(IN_HSL)
    let rgb = hsl_to_linear_rgb(color.xyz);
@elif(IN_HSL_LONG)
    let rgb = hsl_to_linear_rgb(color.xyz);
@elif(IN_OKLAB)
    let rgb = oklab_to_linear_rgb(color.xyz);
@elif(IN_SRGB)
    let rgb = srgb_to_linear(color.xyz);
@else
    // Color is already in linear rgba space
    let rgb = color.rgb;
    return vec4(rgb, color.a);
}

fn interpolate_gradient(
    distance: f32,
    start_color: vec4<f32>,
    start_distance: f32,
    end_color: vec4<f32>,
    end_distance: f32,
    hint: f32,
    flags: u32,
) -> vec4<f32> {
    if start_distance == end_distance {
        if distance <= start_distance && enabled(flags, FILL_START) {
            return convert_to_linear_rgba(start_color);
        }
        if start_distance <= distance && enabled(flags, FILL_END) {
            return convert_to_linear_rgba(end_color);
        }
        return vec4(0.);
    }

    if distance < start_distance {
        if enabled(flags, FILL_START) {
            return convert_to_linear_rgba(start_color);
        }
        return vec4(0.0);
    }

    // The next segment owns a shared stop, so translucent paint is drawn once.
    if distance >= end_distance {
        if enabled(flags, FILL_END) {
            return convert_to_linear_rgba(end_color);
        }
        return vec4(0.0);
    }

    var t = (distance - start_distance) / (end_distance - start_distance);
    if t < hint {
        t = 0.5 * t / hint;
    } else {
        t = 0.5 * (1 + (t - hint) / (1.0 - hint));
    }

    return convert_to_linear_rgba(vec4(mix_colors(start_color.xyz, end_color.xyz, t), mix(start_color.a, end_color.a, t)));
}
