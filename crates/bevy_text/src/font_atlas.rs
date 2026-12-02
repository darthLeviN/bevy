use bevy_asset::{Assets, Handle, RenderAssetUsages};
use bevy_image::{prelude::*, ImageSampler, ToExtents};
use bevy_math::{Mat2, UVec2, Vec2};
use bevy_platform::collections::HashMap;
use swash::scale::Scaler;
use wgpu_types::{Extent3d, TextureDimension, TextureFormat};

use crate::{FontSmoothing, GlyphAtlasInfo, GlyphAtlasLocation, TextError};

/// Padding in pixels between glyph textures and the font atlas edges.
const GLYPH_ATLAS_PADDING: u32 = 2;

/// Key identifying a glyph
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct GlyphCacheKey {
    /// Id used to look up the glyph
    pub glyph_id: u16,
    phase: [u8; 2],
    matrix_bits: Option<[u32; 4]>,
}

impl GlyphCacheKey {
    /// Selects the glyph rasterized at an integer pixel origin.
    pub const fn new(glyph_id: u16) -> Self {
        Self { glyph_id, phase: [0; 2], matrix_bits: None }
    }

    /// Returns the mask key and integer anchor for a quarter-pixel position.
    pub(crate) fn positioned(glyph_id: u16, position: Vec2) -> (Self, Vec2) {
        let steps = (position * 4.0).round();
        let anchor = (steps * 0.25).floor();
        let phase = steps - anchor * 4.0;
        (Self { phase: [phase.x as u8, phase.y as u8], ..Self::new(glyph_id) }, anchor)
    }

    pub(crate) fn with_transform(mut self, matrix: Mat2) -> Self {
        if matrix != Mat2::IDENTITY {
            self.matrix_bits = Some(matrix.to_cols_array().map(f32::to_bits));
        }
        self
    }

    fn outline_transform(self) -> Option<swash::zeno::Transform> {
        let [xx, xy, yx, yy] = self.matrix_bits?.map(f32::from_bits);
        // Swash outlines are Y-up; Bevy's UI transform is in Y-down pixels.
        Some(swash::zeno::Transform::new(xx, -xy, -yx, yy, 0.0, 0.0))
    }

    fn offset(self) -> swash::zeno::Vector {
        swash::zeno::Vector::new(self.phase[0] as f32 * 0.25, -(self.phase[1] as f32) * 0.25)
    }
}

/// Rasterized glyphs are cached, stored in, and retrieved from, a `FontAtlas`.
///
/// A `FontAtlas` contains one or more textures, each of which contains one or more glyphs packed into them.
///
/// A [`FontAtlasSet`](crate::FontAtlasSet) contains a `FontAtlas` for each font size in the same font face.
///
/// For the same font face and font size, a glyph will be rasterized differently for different subpixel offsets.
/// In practice, ranges of subpixel offsets are grouped into subpixel bins to limit the number of rasterized glyphs,
/// providing a trade-off between visual quality and performance.
///
/// A [`GlyphCacheKey`] encodes all of the information of a subpixel-offset glyph and is used to
/// find that glyphs raster in a [`TextureAtlas`] through its corresponding [`GlyphAtlasLocation`].
pub struct FontAtlas {
    /// Used to update the [`TextureAtlasLayout`].
    pub dynamic_texture_atlas_builder: DynamicTextureAtlasBuilder,
    /// A mapping between subpixel-offset glyphs and their [`GlyphAtlasLocation`].
    pub glyph_to_atlas_index: HashMap<GlyphCacheKey, GlyphAtlasLocation>,
    /// The layout for the font atlas.
    pub texture_atlas: TextureAtlasLayout,
    /// The texture where this font atlas is located
    pub texture: Handle<Image>,
}

impl FontAtlas {
    /// Create a new [`FontAtlas`] with the given size, adding it to the appropriate asset collections.
    pub fn new(
        textures: &mut Assets<Image>,
        size: UVec2,
        font_smoothing: FontSmoothing,
    ) -> FontAtlas {
        let mut image = Image::new_fill(
            size.to_extents(),
            TextureDimension::D2,
            &[0, 0, 0, 0],
            TextureFormat::Rgba8UnormSrgb,
            // Need to keep this image CPU persistent in order to add additional glyphs later on
            RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
        );
        if font_smoothing == FontSmoothing::None {
            image.sampler = ImageSampler::nearest();
        }
        let texture = textures.add(image);
        Self {
            texture_atlas: TextureAtlasLayout::new_empty(size),
            glyph_to_atlas_index: HashMap::default(),
            dynamic_texture_atlas_builder: DynamicTextureAtlasBuilder::new(
                size,
                GLYPH_ATLAS_PADDING,
            ),
            texture,
        }
    }

    /// Get the [`GlyphAtlasLocation`] for a subpixel-offset glyph.
    pub fn get_glyph_index(&self, cache_key: GlyphCacheKey) -> Option<GlyphAtlasLocation> {
        self.glyph_to_atlas_index.get(&cache_key).copied()
    }

    /// Checks if the given subpixel-offset glyph is contained in this [`FontAtlas`].
    pub fn has_glyph(&self, cache_key: GlyphCacheKey) -> bool {
        self.glyph_to_atlas_index.contains_key(&cache_key)
    }

    /// Add a glyph to the atlas, updating both its texture and layout.
    ///
    /// The glyph is represented by `glyph`, and its image content is `glyph_texture`.
    /// This content is copied into the atlas texture, and the atlas layout is updated
    /// to store the location of that glyph into the atlas.
    ///
    /// # Returns
    ///
    /// Returns `()` if the glyph is successfully added, or [`TextError::FailedToAddGlyph`] otherwise.
    /// In that case, neither the atlas texture nor the atlas layout are
    /// modified.
    pub fn add_glyph(
        &mut self,
        textures: &mut Assets<Image>,
        key: GlyphCacheKey,
        texture: &Image,
        offset: Vec2,
        is_alpha_mask: bool,
    ) -> Result<(), TextError> {
        let mut atlas_texture = textures
            .get_mut(&self.texture)
            .ok_or(TextError::MissingAtlasTexture)?;

        if let Ok(glyph_index) = self.dynamic_texture_atlas_builder.add_texture(
            &mut self.texture_atlas,
            texture,
            &mut atlas_texture,
        ) {
            self.glyph_to_atlas_index.insert(
                key,
                GlyphAtlasLocation {
                    glyph_index,
                    offset,
                    is_alpha_mask,
                },
            );
            Ok(())
        } else {
            Err(TextError::FailedToAddGlyph(key.glyph_id))
        }
    }
}

impl core::fmt::Debug for FontAtlas {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FontAtlas")
            .field("glyph_to_atlas_index", &self.glyph_to_atlas_index)
            .field("texture_atlas", &self.texture_atlas)
            .field("texture", &self.texture)
            .field("dynamic_texture_atlas_builder", &"[...]")
            .finish()
    }
}

/// Adds a glyph rasterized at an integer pixel origin to the font atlases.
pub fn add_glyph_to_atlas(
    font_atlases: &mut Vec<FontAtlas>,
    textures: &mut Assets<Image>,
    scaler: &mut Scaler,
    font_smoothing: FontSmoothing,
    glyph_id: u16,
) -> Result<GlyphAtlasInfo, TextError> {
    add_positioned_glyph_to_atlas(font_atlases, textures, scaler, font_smoothing, GlyphCacheKey::new(glyph_id))
}

pub(crate) fn add_positioned_glyph_to_atlas(
    font_atlases: &mut Vec<FontAtlas>,
    textures: &mut Assets<Image>,
    scaler: &mut Scaler,
    font_smoothing: FontSmoothing,
    key: GlyphCacheKey,
) -> Result<GlyphAtlasInfo, TextError> {
    let (glyph_texture, offset, is_alpha_mask) = rasterize_glyph(scaler, key, font_smoothing)?;
    let mut add_char_to_font_atlas = |atlas: &mut FontAtlas| -> Result<(), TextError> {
        atlas.add_glyph(
            textures,
            key,
            &glyph_texture,
            offset,
            is_alpha_mask,
        )
    };
    if !font_atlases
        .iter_mut()
        .any(|atlas| add_char_to_font_atlas(atlas).is_ok())
    {
        // Find the largest dimension of the glyph, either its width or its height
        let glyph_max_size: u32 = glyph_texture
            .texture_descriptor
            .size
            .height
            .max(glyph_texture.width());
        // Returns the smallest power-of-two atlas size that fits the glyph and its
        // required padding, with a minimum size of 512 pixels.
        let containing = glyph_max_size
            .saturating_add(GLYPH_ATLAS_PADDING * 2)
            .next_power_of_two()
            .max(512);

        let mut new_atlas = FontAtlas::new(textures, UVec2::splat(containing), font_smoothing);

        new_atlas.add_glyph(
            textures,
            key,
            &glyph_texture,
            offset,
            is_alpha_mask,
        )?;

        font_atlases.push(new_atlas);
    }

    get_glyph_atlas_info(font_atlases, key)
        .ok_or(TextError::InconsistentAtlasState)
}

/// Get the rasterized glyph at an integer pixel origin and its bearing.
pub fn get_outlined_glyph_texture(
    scaler: &mut Scaler,
    glyph_id: u16,
    font_smoothing: FontSmoothing,
) -> Result<(Image, Vec2, bool), TextError> {
    rasterize_glyph(scaler, GlyphCacheKey::new(glyph_id), font_smoothing)
}

#[expect(
    clippy::identity_op,
    reason = "Alignment improves clarity during RGBA operations."
)]
fn rasterize_glyph(
    scaler: &mut Scaler,
    key: GlyphCacheKey,
    font_smoothing: FontSmoothing,
) -> Result<(Image, Vec2, bool), TextError> {
    let image = swash::scale::Render::new(&[
        swash::scale::Source::ColorOutline(0),
        swash::scale::Source::ColorBitmap(swash::scale::StrikeWith::BestFit),
        swash::scale::Source::Outline,
    ])
    .format(swash::zeno::Format::Alpha)
    .transform(key.outline_transform())
    .offset(key.offset())
    .render(scaler, key.glyph_id)
    .ok_or(TextError::FailedToGetGlyphImage(key.glyph_id))?;

    // Embedded bitmaps do not receive the outline transform. Leave those on
    // the existing textured-quad path rather than silently drawing them upright.
    if key.matrix_bits.is_some() && !matches!(image.source, swash::scale::Source::Outline) {
        return Err(TextError::FailedToGetGlyphImage(key.glyph_id));
    }

    let left = image.placement.left;
    let top = image.placement.top;
    let width = image.placement.width;
    let height = image.placement.height;

    let px = (width * height) as usize;
    let rgba = match image.content {
        swash::scale::image::Content::Mask => {
            let mut rgba = vec![0u8; px * 4];
            match font_smoothing {
                FontSmoothing::AntiAliased => {
                    for i in 0..px {
                        let a = image.data[i];
                        rgba[i * 4 + 0] = 255; // R
                        rgba[i * 4 + 1] = 255; // G
                        rgba[i * 4 + 2] = 255; // B
                        rgba[i * 4 + 3] = a; // A from swash
                    }
                }
                FontSmoothing::None => {
                    for i in 0..px {
                        let a = image.data[i];
                        rgba[i * 4 + 0] = 255; // R
                        rgba[i * 4 + 1] = 255; // G
                        rgba[i * 4 + 2] = 255; // B
                        rgba[i * 4 + 3] = if 127 < a { 255 } else { 0 }; // A from swash
                    }
                }
            }
            rgba
        }
        swash::scale::image::Content::Color | swash::scale::image::Content::SubpixelMask => {
            image.data
        }
    };

    Ok((
        Image::new(
            Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            rgba,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::MAIN_WORLD,
        ),
        Vec2::new(left as f32, -top as f32),
        image.content == swash::scale::image::Content::Mask,
    ))
}

/// Generates the [`GlyphAtlasInfo`] for the given subpixel-offset glyph.
pub fn get_glyph_atlas_info(
    font_atlases: &mut [FontAtlas],
    cache_key: GlyphCacheKey,
) -> Option<GlyphAtlasInfo> {
    font_atlases.iter().find_map(|atlas| {
        atlas
            .get_glyph_index(cache_key)
            .map(|location| GlyphAtlasInfo {
                offset: location.offset,
                rect: atlas.texture_atlas.textures[location.glyph_index].as_rect(),
                texture: atlas.texture.id(),
                is_alpha_mask: location.is_alpha_mask,
            })
    })
}

#[cfg(test)]
mod allocation_regression_tests {
    use super::*;
    use swash::{scale::ScaleContext, FontRef};

    #[test]
    fn fractional_phases_rasterize_distinct_masks_and_wrap_at_pixel_boundaries() {
        let font = FontRef::from_index(include_bytes!("FiraMono-subset.ttf"), 0).unwrap();
        let glyph = font.charmap().map('M');
        let origin = GlyphCacheKey::new(glyph);
        let (half, anchor) = GlyphCacheKey::positioned(glyph, Vec2::new(11.5, -1.0));
        assert_eq!(anchor, Vec2::new(11.0, -1.0));
        assert_eq!(half.offset().x, 0.5);
        assert_eq!(
            GlyphCacheKey::positioned(glyph, Vec2::new(-0.06, 2.94)),
            (origin, Vec2::new(0.0, 3.0)),
        );

        let mut scale_context = ScaleContext::new();
        let mut scaler = scale_context.builder(font).size(14.0).hint(true).build();
        let (a, _, _) = rasterize_glyph(&mut scaler, origin, FontSmoothing::AntiAliased).unwrap();
        let (b, _, _) = rasterize_glyph(&mut scaler, half, FontSmoothing::AntiAliased).unwrap();
        assert_ne!(a.data, b.data);

        let mut textures = Assets::default();
        let mut atlases = Vec::new();
        let a = add_positioned_glyph_to_atlas(
            &mut atlases, &mut textures, &mut scaler, FontSmoothing::AntiAliased, origin,
        ).unwrap();
        let b = add_positioned_glyph_to_atlas(
            &mut atlases, &mut textures, &mut scaler, FontSmoothing::AntiAliased, half,
        ).unwrap();
        assert_ne!(a.rect, b.rect);
        assert_eq!(get_glyph_atlas_info(&mut atlases, half).unwrap().rect, b.rect);
    }

    #[test]
    fn rotated_masks_apply_the_screen_angle_to_the_outline() {
        let font = FontRef::from_index(include_bytes!("FiraMono-subset.ttf"), 0).unwrap();
        let glyph = font.charmap().map('M');
        let (key, _) = GlyphCacheKey::positioned(glyph, Vec2::splat(0.25));
        assert_eq!(key.offset().y, -0.25);
        let rotation = Mat2::from_angle(0.4);
        let rotated = key.with_transform(rotation);
        assert_ne!(rotated, key);
        assert_ne!(rotated, key.with_transform(Mat2::from_angle(-0.4)));
        let point = Vec2::new(2.0, -5.0);
        let expected = rotation * point;
        let result = rotated.outline_transform().unwrap()
            .transform_point(swash::zeno::Point::new(point.x, -point.y));
        assert!(Vec2::new(result.x, -result.y).abs_diff_eq(expected, 1e-5));

        let mut context = ScaleContext::new();
        let mut scaler = context.builder(font).size(14.0).build();
        let (upright, _, _) = rasterize_glyph(&mut scaler, key, FontSmoothing::AntiAliased).unwrap();
        let (rotated, _, _) = rasterize_glyph(&mut scaler, rotated, FontSmoothing::AntiAliased).unwrap();
        assert_ne!(rotated.data, upright.data);
    }

    // Regression test for https://github.com/bevyengine/bevy/issues/25224.
    // Atlas sizing must account for the padding used when constructing the atlas.
    #[test]
    fn new_atlas_fits_boundary_sized_glyph_with_padding() {
        let font =
            FontRef::from_index(include_bytes!("FiraMono-subset.ttf"), 0).expect("valid test font");
        let glyph_id = font.charmap().map('M');
        let mut scale_context = ScaleContext::new();
        let mut measurement_scaler = scale_context.builder(font).size(1479.0).build();
        let (glyph_texture, _, _) = get_outlined_glyph_texture(
            &mut measurement_scaler,
            glyph_id,
            FontSmoothing::AntiAliased,
        )
        .expect("glyph should rasterize");
        assert_eq!(
            glyph_texture.width().max(glyph_texture.height()),
            1021,
            "test font no longer reproduces the atlas boundary"
        );

        let mut scaler = scale_context.builder(font).size(1479.0).build();
        let mut font_atlases = Vec::new();
        let mut textures = Assets::default();

        add_glyph_to_atlas(
            &mut font_atlases,
            &mut textures,
            &mut scaler,
            FontSmoothing::AntiAliased,
            glyph_id,
        )
        .expect("a newly created atlas should fit the glyph that requested it");
    }
}
