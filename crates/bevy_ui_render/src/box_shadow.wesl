import bevy_render::view::View;
@if(SRGB_OUTPUT)
import bevy_render::color_operations::linear_to_srgb;
import bevy_render::globals::Globals;
import package::ui::{
    select_corner_radius, sd_rounded_box
};

const PI: f32 = 3.14159265358979323846;
const SAMPLES: u32 = constants::SHADOW_SAMPLES;

@group(0) @binding(0) var<uniform> view: View;

struct BoxShadowVertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) point: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) size: vec2<f32>,
    @location(3) @interpolate(flat) radius_x: vec4<f32>,
    @location(4) @interpolate(flat) radius_y: vec4<f32>,
    @location(5) @interpolate(flat) blur: f32,
    @location(6) @interpolate(flat) inset: vec3<f32>,
    @location(7) @interpolate(flat) bounds: vec2<f32>,
    @location(8) @interpolate(flat) clip_radius_x: vec4<f32>,
    @location(9) @interpolate(flat) clip_radius_y: vec4<f32>,
}

fn gaussian(x: f32, sigma: f32) -> f32 {
    return exp(-(x * x) / (2. * sigma * sigma)) / (sqrt(2. * PI) * sigma);
}

/// Approximates the Gauss error function: https://en.wikipedia.org/wiki/Error_function
fn erf(p: vec2<f32>) -> vec2<f32> {
    let s = sign(p);
    let a = abs(p);
    // fourth degree polynomial approximation for erf
    var result = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    result = result * result;
    return s - s / (result * result);
}

fn horizontalRoundedBoxShadow(x: f32, y: f32, blur: f32, radius: vec2<f32>, half_size: vec2<f32>) -> f32 {
    var c = half_size.x;
    if 0.0 < min(radius.x, radius.y) {
        let d = min(half_size.y - radius.y - abs(y), 0.);
        c = half_size.x - radius.x + radius.x * sqrt(max(0., 1. - d * d / (radius.y * radius.y)));
    }
    let integral = 0.5 + 0.5 * erf((x + vec2(-c, c)) * (sqrt(0.5) / blur));
    return integral.y - integral.x;
}

fn roundedBoxShadow(
    lower: vec2<f32>,
    upper: vec2<f32>,
    point: vec2<f32>,
    blur: f32,
    corners_x: vec4<f32>,
    corners_y: vec4<f32>,
) -> f32 {
    let center = (lower + upper) * 0.5;
    let half_size = (upper - lower) * 0.5;
    let p = point - center;
    let low = p.y - half_size.y;
    let high = p.y + half_size.y;
    let start = clamp(-3. * blur, low, high);
    let end = clamp(3. * blur, low, high);
    let step = (end - start) / f32(SAMPLES);
    var y = start + step * 0.5;
    var value: f32 = 0.0;
    for (var i: u32 = 0; i < SAMPLES; i++) {
        let corner = select_corner_radius(p, corners_x, corners_y);
        value += horizontalRoundedBoxShadow(p.x, p.y - y, blur, corner, half_size) * gaussian(y, blur) * step;
        y += step;
    }
    return value;
}

@vertex
fn vertex(
    @location(0) vertex_position: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) vertex_color: vec4<f32>,
    @location(3) size: vec2<f32>,
    @location(4) radius_x: vec4<f32>,
    @location(5) radius_y: vec4<f32>,
    @location(6) blur: f32,
    @location(7) bounds: vec2<f32>,
    @location(8) inset: vec3<f32>,
    @location(9) clip_radius_x: vec4<f32>,
    @location(10) clip_radius_y: vec4<f32>,
) -> BoxShadowVertexOutput {
    var out: BoxShadowVertexOutput;
    out.position = view.clip_from_world * vec4(vertex_position, 1.0);
    out.point = (uv.xy - 0.5) * bounds;
    out.color = vertex_color;
    out.size = size;
    out.radius_x = radius_x;
    out.radius_y = radius_y;
    out.blur = blur;
    out.inset = inset;
    out.bounds = bounds;
    out.clip_radius_x = clip_radius_x;
    out.clip_radius_y = clip_radius_y;
    return out;
}

@fragment
fn fragment(
    in: BoxShadowVertexOutput,
) -> @location(0) vec4<f32> {
    var coverage: f32;
    if in.inset.z > 0.5 {
        let clip = clamp(0.5 - sd_rounded_box(in.point, in.bounds, in.clip_radius_x, in.clip_radius_y), 0.0, 1.0);
        let hole = in.point - in.inset.xy;
        var hole_coverage = 0.0;
        if all(in.size > vec2(0.0)) {
            if in.blur <= 0.01 {
                hole_coverage = clamp(0.5 - sd_rounded_box(hole, in.size, in.radius_x, in.radius_y), 0.0, 1.0);
            } else {
                hole_coverage = roundedBoxShadow(-0.5 * in.size, 0.5 * in.size, hole, in.blur, in.radius_x, in.radius_y);
            }
        }
        coverage = clip * (1.0 - clamp(hole_coverage, 0.0, 1.0));
    } else {
        coverage = roundedBoxShadow(-0.5 * in.size, 0.5 * in.size, in.point, max(in.blur, 0.01), in.radius_x, in.radius_y);
    }
    let g = in.color.a * coverage;
    @if(SRGB_OUTPUT)
    return vec4(linear_to_srgb(in.color.rgb), g);
    @else
    return vec4(in.color.rgb, g);
}
