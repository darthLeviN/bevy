struct Params {
    color: vec4<f32>,
    shadow_clip: vec4<f32>,
    output_clip: vec4<f32>,
    origin: vec2<f32>,
    scale: vec2<f32>,
    sample_size: vec2<f32>,
    direction: vec2<f32>,
    coefficients: vec2<f32>,
    offset: vec2<f32>,
    support: u32,
    mode: u32,
    source_space: u32,
    backdrop_space: u32,
    mask_local_x: vec3<f32>,
    mask_local_y: vec3<f32>,
    mask_box_size: vec2<f32>,
    capture_origin: vec2<f32>,
    mask_repeat: u32,
    radius_x: vec4<f32>,
    radius_y: vec4<f32>,
};

@group(0) @binding(0) var source_texture: texture_2d<f32>;
@group(0) @binding(1) var secondary_texture: texture_2d<f32>;
@group(0) @binding(2) var backdrop_texture: texture_2d<f32>;
@group(0) @binding(3) var<uniform> params: Params;

@vertex
fn vertex(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

// Wrench's headless WebRender reference uses llvmpipe. Its RGBA8 texture
// filter rounds positions to 8 fractional bits and shifts the integer lerp
// after *each axis* (lp_bld_sample_aos.c and lp_build_lerp_2d). A hardware
// linear sampler need not use that precision or rounding.
fn lerp_byte(a: i32, b: i32, fraction: i32) -> i32 {
    return a + (((b - a) * fraction) >> 8u);
}

fn alpha_byte(t: texture_2d<f32>, pixel: vec2<i32>) -> i32 {
    // The padded source task may extend outside the capture texture.
    if any(pixel < vec2(0)) || any(pixel >= vec2<i32>(textureDimensions(t))) { return 0; }
    return i32(round(clamp(textureLoad(t, pixel, 0).a, 0.0, 1.0) * 255.0));
}

fn alpha_row(t: texture_2d<f32>, pixel: vec2<i32>, fraction: i32) -> i32 {
    let left = alpha_byte(t, pixel);
    if fraction == 0 { return left; }
    return lerp_byte(left, alpha_byte(t, pixel + vec2(1, 0)), fraction);
}

fn sample_alpha(t: texture_2d<f32>, p: vec2<f32>, storage_origin: vec2<i32>) -> f32 {
    // Clamp to the task, not the backing allocation. This also duplicates the
    // last reduced texel up to the edge of the shadow's compositing rectangle.
    let center = clamp(p, vec2(0.5), params.sample_size - 0.5);
    let fixed = vec2<i32>(round(center * 256.0)) - vec2(128);
    let pixel = (fixed >> vec2(8u)) + storage_origin;
    let fraction = fixed & vec2(255);
    var value = alpha_row(t, pixel, fraction.x);
    if fraction.y != 0 {
        value = lerp_byte(value, alpha_row(t, pixel + vec2(0, 1), fraction.x), fraction.y);
    }
    return f32(value) / 255.0;
}

// Paired, bilinearly sampled incremental Gaussian from WebRender's cs_blur.glsl.
// The initial coefficient is already normalized over the *whole* finite kernel.
fn blur(p: vec2<f32>) -> f32 {
    var weight = params.coefficients.x;
    var ratio = params.coefficients.y;
    let ratio_step = ratio * ratio;
    let origin = vec2<i32>(params.origin);
    var alpha = sample_alpha(source_texture, p, origin) * weight;
    for (var i = 1u; i <= params.support; i += 2u) {
        weight *= ratio;
        ratio *= ratio_step;
        let first = weight;
        weight *= ratio;
        ratio *= ratio_step;
        let pair = first + weight;
        if pair == 0.0 { break; }
        let d = (f32(i) + weight / pair) * params.direction;
        alpha += (sample_alpha(source_texture, p - d, origin) + sample_alpha(source_texture, p + d, origin)) * pair;
    }
    return alpha;
}

fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return select(1.055 * pow(max(rgb, vec3(0.0)), vec3(1.0 / 2.4)) - 0.055,
                  rgb * 12.92, rgb <= vec3(0.0031308));
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return select(pow(max((rgb + 0.055) / 1.055, vec3(0.0)), vec3(2.4)),
                  rgb / 12.92, rgb <= vec3(0.04045));
}

// The view can explicitly request Oklab instead of linear or encoded sRGB.
fn oklab_to_linear(c: vec3<f32>) -> vec3<f32> {
    let roots = vec3(dot(c, vec3(1.0, 0.39633778, 0.21580376)),
                     dot(c, vec3(1.0, -0.105561346, -0.06385417)),
                     dot(c, vec3(1.0, -0.08948418, -1.2914855)));
    let lms = roots * roots * roots;
    return vec3(dot(lms, vec3(4.0767417, -3.3077116, 0.23096994)),
                dot(lms, vec3(-1.268438, 2.6097574, -0.34131938)),
                dot(lms, vec3(-0.0041960863, -0.7034186, 1.7076147)));
}

fn linear_to_oklab(c: vec3<f32>) -> vec3<f32> {
    let lms = vec3(dot(c, vec3(0.4122214708, 0.5363325363, 0.0514459929)),
                   dot(c, vec3(0.2119034982, 0.6806995451, 0.1073969566)),
                   dot(c, vec3(0.0883024619, 0.2817188376, 0.6299787005)));
    let roots = sign(lms) * pow(abs(lms), vec3(1.0 / 3.0));
    return vec3(dot(roots, vec3(0.2104542553, 0.7936177850, -0.0040720468)),
                dot(roots, vec3(1.9779984951, -2.4285922050, 0.4505937099)),
                dot(roots, vec3(0.0259040371, 0.7827717662, -0.8086757660)));
}

// Transfer functions apply to straight RGB, never to premultiplied RGB or alpha.
fn to_css(p: vec4<f32>, space: u32) -> vec4<f32> {
    if space == 1u || p.a == 0.0 { return p; }
    var rgb = p.rgb / p.a;
    if space == 2u { rgb = oklab_to_linear(rgb); }
    return vec4(linear_to_srgb(rgb) * p.a, p.a);
}

fn from_css(p: vec4<f32>, space: u32) -> vec4<f32> {
    if space == 1u || p.a == 0.0 { return p; }
    var rgb = srgb_to_linear(p.rgb / p.a);
    if space == 2u { rgb = linear_to_oklab(rgb); }
    return vec4(rgb * p.a, p.a);
}

fn bytes(p: vec4<f32>) -> vec4<u32> {
    return vec4<u32>(round(clamp(p, vec4(0.0), vec4(1.0)) * 255.0));
}

// Premultiplied ONE / ONE_MINUS_SRC_ALPHA on the reference RGBA8 target.
// lp_build_mul_norm scales the destination by the complement of source alpha.
fn over(fg: vec4<u32>, bg: vec4<u32>) -> vec4<u32> {
    let product = bg * (255u - fg.a);
    return min(fg + ((product + (product >> vec4(8u)) + vec4(128u)) >> vec4(8u)), vec4(255u));
}

fn mask_texel(pixel: vec2<i32>, size: vec2<i32>) -> f32 {
    let wrapped = (pixel + size) % size;
    let clamped = clamp(pixel, vec2(0), size - 1);
    // GLSL ES 3.00 has no integer-vector mix, which Naga emits for a vector select.
    let address = vec2(
        select(clamped.x, wrapped.x, (params.mask_repeat & 1u) != 0u),
        select(clamped.y, wrapped.y, (params.mask_repeat & 2u) != 0u),
    );
    return textureLoad(secondary_texture, address, 0).a;
}

fn image_mask_alpha(p: vec2<f32>) -> f32 {
    let position = vec3(p, 1.0);
    let local = vec2(dot(params.mask_local_x, position), dot(params.mask_local_y, position));
    if any(local < vec2(0.0)) || any(local >= params.mask_box_size) { return 0.0; }
    let tile = (local - params.origin) * params.scale;
    if ((params.mask_repeat & 1u) == 0u && (tile.x < 0.0 || tile.x >= 1.0))
        || ((params.mask_repeat & 2u) == 0u && (tile.y < 0.0 || tile.y >= 1.0)) {
        return 0.0;
    }
    let size = vec2<i32>(textureDimensions(secondary_texture));
    let texel = fract(tile) * vec2<f32>(size) - 0.5;
    let i = vec2<i32>(floor(texel));
    let t = fract(texel);
    let top = mix(mask_texel(i, size), mask_texel(i + vec2(1, 0), size), t.x);
    let bottom = mix(mask_texel(i + vec2(0, 1), size), mask_texel(i + vec2(1, 1), size), t.x);
    return mix(top, bottom, t.y);
}

// Backdrop tasks convolve premultiplied RGBA in the surface's own format and
// compositing space. Integer taps preserve HDR and avoid filterable-format requirements.
fn color_tap(pixel: vec2<i32>, lo: vec2<i32>, hi: vec2<i32>) -> vec4<f32> {
    return textureLoad(source_texture, clamp(pixel, lo, hi), 0);
}

fn blur_color(center: vec4<f32>, pixel: vec2<i32>, lo: vec2<i32>, hi: vec2<i32>) -> vec4<f32> {
    var weight = params.coefficients.x;
    var ratio = params.coefficients.y;
    let ratio_step = ratio * ratio;
    var result = center * weight;
    for (var i = 1u; i <= params.support; i++) {
        weight *= ratio;
        if weight == 0.0 { break; }
        ratio *= ratio_step;
        let delta = i32(i) * vec2<i32>(params.direction);
        result += (color_tap(pixel - delta, lo, hi) + color_tap(pixel + delta, lo, hi)) * weight;
    }
    return result;
}

// Same corner order and local elliptical geometry as the UI node shader.
fn rounded_backdrop_coverage(p: vec2<f32>) -> f32 {
    let position = vec3(p, 1.0);
    let local = vec2(dot(params.mask_local_x, position), dot(params.mask_local_y, position));
    let rx = select(params.radius_x.xy, params.radius_x.wz, local.y > 0.0);
    let ry = select(params.radius_y.xy, params.radius_y.wz, local.y > 0.0);
    let radius = select(vec2(rx.x, ry.x), vec2(rx.y, ry.y), local.x > 0.0);
    let q = abs(local) - 0.5 * params.mask_box_size + radius;
    if min(radius.x, radius.y) <= 0.0 || min(q.x, q.y) <= 0.0 { return 1.0; }
    let scaled = q / radius;
    let gradient = scaled / radius * sign(local);
    let world_gradient = gradient.x * params.mask_local_x.xy + gradient.y * params.mask_local_y.xy;
    let width = max(length(world_gradient), 1e-6);
    return clamp(0.5 + (1.0 - dot(scaled, scaled)) / (2.0 * width), 0.0, 1.0);
}

struct BackdropCapture {
    @location(0) horizontal: vec4<f32>,
    @location(1) original: vec4<f32>,
};

// Keep the unfiltered center tap for rounded-edge coverage. Both outputs are
// cropped to the blur task, so the vertical pass can update the view in place.
@fragment
fn capture_backdrop(@builtin(position) frag: vec4<f32>) -> BackdropCapture {
    let pixel = vec2<i32>(frag.xy) + vec2<i32>(params.origin);
    let lo = vec2<i32>(params.output_clip.xy);
    let hi = vec2<i32>(params.output_clip.zw) - 1;
    let center = color_tap(pixel, lo, hi);
    return BackdropCapture(blur_color(center, pixel, lo, hi), center);
}

@fragment
fn fragment(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let p = frag.xy;
    if params.mode == 0u {
        return vec4(sample_alpha(source_texture, p * params.scale, vec2<i32>(params.origin)));
    }
    if params.mode == 1u {
        return vec4(blur(p));
    }
    let pixel = vec2<i32>(p);
    if params.mode == 9u {
        let local_pixel = pixel - vec2<i32>(params.origin);
        let coverage = rounded_backdrop_coverage(p);
        let center = textureLoad(source_texture, local_pixel, 0);
        let blurred = blur_color(center, local_pixel, vec2(0), vec2<i32>(params.sample_size) - 1);
        if coverage >= 1.0 { return blurred; }
        return mix(textureLoad(backdrop_texture, local_pixel, 0), blurred, coverage);
    }
    if params.mode == 7u {
        return textureLoad(backdrop_texture, pixel, 0);
    }
    if params.mode == 6u {
        if any(p < params.output_clip.xy) || any(p >= params.output_clip.zw) { return vec4(0.0); }
        let source = textureLoad(source_texture, pixel - vec2<i32>(params.capture_origin), 0);
        let paint = select(source, from_css(source, params.backdrop_space), params.source_space == 1u);
        return paint * image_mask_alpha(p);
    }
    let on_backdrop = params.mode == 3u || params.mode == 5u;
    var backdrop = vec4(0.0);
    if on_backdrop {
        backdrop = textureLoad(backdrop_texture, pixel, 0);
        if any(p < params.output_clip.xy) || any(p >= params.output_clip.zw) { return backdrop; }
    }
    let source = textureLoad(source_texture, pixel, 0);
    if params.mode == 4u || params.mode == 5u {
        let fg = bytes(to_css(source, params.source_space) * params.color.a);
        if on_backdrop {
            let bg = bytes(to_css(backdrop, params.backdrop_space));
            return from_css(vec4<f32>(over(fg, bg)) / 255.0, params.backdrop_space);
        }
        return vec4<f32>(fg) / 255.0;
    }
    if source.a == 1.0 {
        if on_backdrop && params.source_space == params.backdrop_space { return source; }
        let fg = to_css(source, params.source_space);
        if on_backdrop { return from_css(fg, params.backdrop_space); }
        return fg;
    }
    var alpha = 0.0;
    if all(p >= params.shadow_clip.xy) && all(p < params.shadow_clip.zw) {
        let pos = (p - params.offset - params.origin) * params.scale;
        alpha = sample_alpha(secondary_texture, pos, vec2(0)) * params.color.a;
    }
    if source.a == 0.0 && alpha == 0.0 { return backdrop; }

    // WebRender draws the shadow onto the destination *first*, then the
    // content. Reassociating these draws changes bytes on translucent edges.
    let bg = bytes(to_css(backdrop, params.backdrop_space));
    let shadow = bytes(vec4(params.color.rgb, 1.0) * alpha);
    let fg = bytes(to_css(source, params.source_space));
    let result = vec4<f32>(over(fg, over(shadow, bg))) / 255.0;
    if on_backdrop { return from_css(result, params.backdrop_space); }
    return result;
}
