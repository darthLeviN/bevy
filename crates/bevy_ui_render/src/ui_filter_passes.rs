//! Raster tasks for UI subtree effects. Geometry is in physical pixels.

use bevy_asset::AssetId;
use bevy_camera::CompositingSpace;
use bevy_image::Image;
use bevy_math::{Rect, UVec2, Vec2, Vec3, Vec4};
use bevy_render::render_resource::ShaderType;
use bevy_ui::{BackgroundRepeat, UiFilterOperation};

use crate::ui_filter::{BackdropBlur, ExtractedUiMask};
use smallvec::SmallVec;

pub(super) fn css_drop_shadow_sigma(length: f32, scale: f32) -> f32 {
    // The third filter length *is* the standard deviation, unlike box-shadow.
    (length * scale).clamp(0., 100.)
}

pub(super) fn gaussian_support(sigma: f32) -> u32 {
    (1.5 * sigma).ceil() as u32 * 2
}

// WebRender cs_blur.glsl: normalize paired incremental Gaussian coefficients once per task.
fn gaussian_coefficients(sigma: f32, support: u32) -> Vec2 {
    let ratio = (-0.5 / (sigma * sigma)).exp();
    if ratio == 0. {
        return Vec2::X;
    }
    let center = 1. / (core::f32::consts::TAU.sqrt() * sigma);
    let mut weight = center;
    let mut step = ratio;
    let mut sum = center;
    for _ in (0..support).step_by(2) {
        weight *= step;
        step *= ratio * ratio;
        let first = weight;
        weight *= step;
        step *= ratio * ratio;
        sum += 2. * (first + weight);
    }
    Vec2::new(center / sum, ratio)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Source,
    Mask0,
    Mask1,
    Output,
    Destination,
}

impl Slot {
    fn next_mask(self) -> Self {
        if self == Self::Mask0 { Self::Mask1 } else { Self::Mask0 }
    }
}

#[derive(Clone, Copy, PartialEq, ShaderType, Default)]
pub(super) struct Params {
    pub(super) color: Vec4,
    shadow_clip: Vec4,
    output_clip: Vec4,
    origin: Vec2,
    scale: Vec2,
    sample_size: Vec2,
    direction: Vec2,
    coefficients: Vec2,
    offset: Vec2,
    support: u32,
    pub(super) mode: u32,
    pub(super) source_space: u32,
    pub(super) backdrop_space: u32,
    mask_local_x: Vec3,
    mask_local_y: Vec3,
    mask_box_size: Vec2,
    capture_origin: Vec2,
    mask_repeat: u32,
    radius_x: Vec4,
    radius_y: Vec4,
}

pub(super) struct BackdropPasses {
    pub scratch_size: UVec2,
    pub scissor: [u32; 4],
    pub horizontal: Params,
    pub composite: Params,
}

pub(super) fn backdrop_passes(blur: &BackdropBlur, area: Rect, view_origin: Vec2, bounds: Rect) -> BackdropPasses {
    let support = gaussian_support(blur.sigma);
    // Vertical taps require a halo of horizontal results above/below the
    // destination. Horizontal taps read directly from the unclipped backdrop.
    let min = bounds.min.floor().max(area.min);
    let max = bounds.max.ceil().min(area.max);
    let lo = (min - Vec2::Y * support as f32).max(area.min);
    let hi = (max + Vec2::Y * support as f32).min(area.max);
    let scratch_size = (hi - lo).as_uvec2();
    let coefficients = gaussian_coefficients(blur.sigma, support);
    let inverse = blur.inverse;
    let local_origin = inverse.transform_point2(-view_origin);
    let [rx, ry] = blur.radius.into();
    BackdropPasses {
        scratch_size,
        scissor: [min.x as u32, min.y as u32, (max.x - min.x) as u32, (max.y - min.y) as u32],
        horizontal: Params {
            origin: lo, direction: Vec2::X, coefficients, support,
            output_clip: Vec4::new(area.min.x, area.min.y, area.max.x, area.max.y),
            ..Default::default()
        },
        composite: Params {
            mode: 9, origin: lo, direction: Vec2::Y, coefficients, support,
            sample_size: scratch_size.as_vec2(),
            mask_local_x: Vec3::new(inverse.matrix2.x_axis.x, inverse.matrix2.y_axis.x, local_origin.x),
            mask_local_y: Vec3::new(inverse.matrix2.x_axis.y, inverse.matrix2.y_axis.y, local_origin.y),
            mask_box_size: blur.size, radius_x: Vec4::from_array(rx), radius_y: Vec4::from_array(ry),
            ..Default::default()
        },
    }
}

impl Params {
    #[cfg(test)]
    pub(super) fn tile(&self) -> Vec2 {
        self.scale.recip()
    }

    pub(super) fn with_capture_origin(mut self, x: u32, y: u32) -> Self {
        self.capture_origin = Vec2::new(x as f32, y as f32);
        self
    }

    // A scissored intermediate must still clear the entire scratch surface:
    // later blur taps can read beyond the previous operation's coverage.
    pub(super) fn is_intermediate(&self) -> bool {
        matches!(self.mode, 2 | 4)
    }

    pub(super) fn copy_backdrop() -> Self {
        Self { mode: 7, ..Default::default() }
    }
}

#[cfg(test)]
#[test]
fn backdrop_tasks_crop_to_ancestor_clip_but_sample_past_node_edges() {
    use bevy_math::Affine2;
    let blur = BackdropBlur {
        sigma: 2.0,
        size: Vec2::splat(20.0),
        radius: Default::default(),
        inverse: Affine2::from_translation(Vec2::new(-20.0, -25.0)),
        clip: Default::default(),
        camera: bevy_ecs::entity::Entity::PLACEHOLDER,
        stack_index: 0,
    };
    let area = Rect::new(8.0, 10.0, 64.0, 64.0);
    let bounds = Rect::new(20.25, 12.0, 30.0, 40.5);
    let tasks = backdrop_passes(&blur, area, area.min, bounds);
    assert_eq!(tasks.scratch_size, UVec2::new(10, 37));
    assert_eq!(tasks.scissor, [20, 12, 10, 29]);
    assert_eq!(tasks.horizontal.origin, Vec2::new(20.0, 10.0));
    assert_eq!(tasks.horizontal.output_clip, Vec4::new(8.0, 10.0, 64.0, 64.0));
    assert_eq!(tasks.horizontal.direction, Vec2::X);
    assert_eq!(tasks.composite.direction, Vec2::Y);
    let screen_center = Vec3::new(28.0, 35.0, 1.0);
    assert_eq!(tasks.composite.mask_local_x.dot(screen_center), 0.0);
    assert_eq!(tasks.composite.mask_local_y.dot(screen_center), 0.0);
}

pub(super) struct ImageMaskPass {
    pub image: AssetId<Image>,
    pub scissor: [u32; 4],
    pub params: Params,
}

pub(super) fn image_mask_pass(
    mask: ExtractedUiMask,
    intrinsic_size: UVec2,
    scale_factor: f32,
    viewport: Rect,
    paint_clip: Rect,
    source_is_css: bool,
    space: Option<CompositingSpace>,
) -> Option<ImageMaskPass> {
    let bounds = mask.bounds()?;
    let clip = Rect {
        min: bounds.min + viewport.min,
        max: bounds.max + viewport.min,
    }.intersect(paint_clip);
    if clip.is_empty() || !mask.position.is_finite() || intrinsic_size.min_element() == 0 {
        return None;
    }

    let tile = mask.size.physical_tile_size(intrinsic_size.as_vec2(), mask.box_size, scale_factor);
    let inverse = mask.transform.inverse();
    if !inverse.is_finite() || !tile.is_finite() || tile.min_element() <= 0.0 {
        return None;
    }

    let local_origin = inverse.transform_point2(-viewport.min) + mask.box_size * 0.5;
    let min = clip.min.floor().as_uvec2();
    let size = clip.max.ceil().as_uvec2() - min;
    Some(ImageMaskPass {
        image: mask.image,
        scissor: [min.x, min.y, size.x, size.y],
        params: Params {
            mode: 6,
            origin: (mask.box_size - tile) * mask.position,
            scale: tile.recip(),
            output_clip: Vec4::new(paint_clip.min.x, paint_clip.min.y, paint_clip.max.x, paint_clip.max.y),
            mask_local_x: Vec3::new(inverse.matrix2.x_axis.x, inverse.matrix2.y_axis.x, local_origin.x),
            mask_local_y: Vec3::new(inverse.matrix2.x_axis.y, inverse.matrix2.y_axis.y, local_origin.y),
            mask_box_size: mask.box_size,
            mask_repeat: match mask.repeat {
                BackgroundRepeat::NoRepeat => 0,
                BackgroundRepeat::RepeatX => 1,
                BackgroundRepeat::RepeatY => 2,
                BackgroundRepeat::Repeat => 3,
            },
            source_space: u32::from(source_is_css),
            backdrop_space: compositing_space_id(space),
            ..Default::default()
        },
    })
}

fn compositing_space_id(space: Option<CompositingSpace>) -> u32 {
    match space {
        Some(CompositingSpace::Srgb) => 1,
        Some(CompositingSpace::Oklab) => 2,
        None | Some(CompositingSpace::Linear) => 0,
    }
}

pub(super) enum ShadowTarget {
    Intermediate,
    Backdrop { clip: Rect, space: Option<CompositingSpace> },
}

pub(super) struct EffectPass {
    pub source: Slot,
    pub secondary: Slot,
    pub target: Slot,
    pub size: UVec2,
    pub scissor: Option<[u32; 4]>,
    pub params: Params,
}

pub(super) type ShadowPasses = SmallVec<[EffectPass; 6]>;

pub(super) fn shadow_rect(bounds: Rect, sigma: f32, offset: Vec2) -> Rect {
    let padded = bounds.inflate(3. * sigma);
    Rect { min: padded.min + offset, max: padded.max + offset }
}

pub(super) fn shadow_passes(
    size: UVec2,
    bounds: Rect,
    operation: UiFilterOperation,
    scale_factor: f32,
    source_is_css: bool,
    target: ShadowTarget,
) -> ShadowPasses {
    let composite = |secondary, bounds: Rect, mut params: Params| {
        let (target, bounds) = match target {
            ShadowTarget::Intermediate => (Slot::Output, bounds),
            ShadowTarget::Backdrop { clip, space } => {
                params.mode += 1;
                params.output_clip = Vec4::new(clip.min.x, clip.min.y, clip.max.x, clip.max.y);
                params.backdrop_space = compositing_space_id(space);
                (Slot::Destination, bounds.intersect(clip))
            }
        };
        let lo = bounds.min.floor().as_uvec2().min(size);
        let hi = bounds.max.ceil().as_uvec2().min(size).max(lo);
        let extent = hi - lo;
        let scissor = (extent != size).then_some([lo.x, lo.y, extent.x, extent.y]);
        EffectPass { source: Slot::Source, secondary, target, size, scissor, params }
    };
    let (offset, blur_radius, color) = match operation {
        UiFilterOperation::DropShadow { offset, blur_radius, color } => (offset, blur_radius, color),
        UiFilterOperation::Opacity(opacity) => {
            let params = Params {
                mode: 4,
                color: Vec4::splat(if opacity.is_nan() { 1.0 } else { opacity.clamp(0.0, 1.0) }),
                source_space: u32::from(source_is_css),
                ..Default::default()
            };
            return smallvec::smallvec![composite(Slot::Source, bounds, params)];
        }
    };
    let sigma = css_drop_shadow_sigma(blur_radius, scale_factor);
    let offset = offset * scale_factor;
    let shadow = shadow_rect(bounds, sigma, offset);
    let padded = bounds.inflate(3. * sigma);
    let origin = padded.min.floor();
    let extent = (padded.max.ceil() - origin).as_uvec2().max(UVec2::ONE);
    let mut work = extent;
    let mut deviation = sigma;
    let mut read = Slot::Source;
    let mut passes = ShadowPasses::new();
    let mut sample_origin = origin;
    let mut sample_size = extent.as_vec2();

    // WebRender's RenderTask::new_blur divides the task (not the screen) by two
    // until sigma <= 4 or the input is too small. Retain the task's texel phase.
    while deviation > 4. && work.min_element() >= 8 {
        let next = work / 2;
        let write = read.next_mask();
        passes.push(EffectPass {
            source: read, secondary: read, target: write, size: next, scissor: None,
            params: Params { mode: 0, origin: sample_origin, scale: work.as_vec2() / next.as_vec2(),
                sample_size, ..Default::default() },
        });
        sample_origin = Vec2::ZERO;
        sample_size = next.as_vec2();
        deviation *= 0.5;
        work = next;
        read = write;
    }
    if deviation > 0. {
        let support = gaussian_support(deviation);
        let coefficients = gaussian_coefficients(deviation, support);
        for direction in [Vec2::Y, Vec2::X] {
            let write = read.next_mask();
            passes.push(EffectPass {
                source: read, secondary: read, target: write, size: work, scissor: None,
                params: Params { mode: 1, origin: sample_origin, sample_size, direction,
                    support, coefficients, ..Default::default() },
            });
            read = write;
            sample_origin = Vec2::ZERO;
            sample_size = work.as_vec2();
        }
    }
    let color = color.to_srgba();
    let (origin, scale, sample_size) = if read == Slot::Source {
        (Vec2::ZERO, Vec2::ONE, size.as_vec2())
    } else {
        (origin, work.as_vec2() / extent.as_vec2(), sample_size)
    };
    let params = Params {
        mode: 2, origin, scale, offset, sample_size, source_space: u32::from(source_is_css),
        shadow_clip: Vec4::new(shadow.min.x, shadow.min.y, shadow.max.x, shadow.max.y),
        color: Vec4::new(color.red, color.green, color.blue, color.alpha),
        ..Default::default()
    };
    passes.push(composite(read, bounds.union(shadow), params));
    passes
}
