use crate::{
    render_asset::{AssetExtractionError, PrepareAssetError, RenderAsset},
    render_resource::{Buffer, DefaultImageSampler, Sampler, Texture, TextureView},
    renderer::{RenderDevice, RenderQueue},
};
use bevy_asset::{AssetId, RenderAssetUsages};
use bevy_ecs::{prelude::Resource, system::{lifetimeless::{SRes, SResMut}, SystemParamItem}};
use bevy_image::{Image, ImageSampler};
use bevy_log::warn;
use bevy_math::{AspectRatio, UVec2};
use wgpu::{Extent3d, TexelCopyBufferLayout, TextureDimension, TextureFormat, TextureUsages};
use wgpu_types::{TextureDescriptor, TextureViewDescriptor};

const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Describes a tightly packed image's 256-byte-aligned staging layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchedImageLayout {
    pub bytes_per_row: u32,
    pub size: usize,
}

/// Returns a staging layout only for compatible, bounded, single-plane image updates.
pub fn batched_image_layout(
    image: &Image,
    previous: Option<&TextureDescriptor<Option<&'static str>, &'static [TextureFormat]>>,
    pending_bytes: usize,
) -> Option<BatchedImageLayout> {
    let desc = &image.texture_descriptor;
    if previous != Some(desc)
        || desc.dimension != TextureDimension::D2
        || desc.size.width == 0 || desc.size.height == 0
        || desc.size.depth_or_array_layers != 1
        || desc.mip_level_count != 1 || desc.sample_count != 1
        || !desc.usage.contains(TextureUsages::COPY_DST)
        || !matches!(desc.format, TextureFormat::Rgba8Unorm | TextureFormat::Rgba8UnormSrgb | TextureFormat::Bgra8Unorm | TextureFormat::Bgra8UnormSrgb)
        || !matches!(image.data_order, wgpu::util::TextureDataOrder::LayerMajor)
    {
        return None;
    }
    let row = desc.size.width.checked_mul(4)?;
    let bytes_per_row = row.checked_add(255)? & !255;
    let size = (bytes_per_row as usize).checked_mul(desc.size.height as usize)?;
    let data_size = (row as usize).checked_mul(desc.size.height as usize)?;
    if image.data.as_ref()?.len() != data_size
        || pending_bytes.checked_add(size)? > MAX_BATCH_BYTES
    {
        return None;
    }
    Some(BatchedImageLayout { bytes_per_row, size })
}

/// Appends padded rows without changing the input pixel bytes.
pub fn pack_batched_image_rows(output: &mut Vec<u8>, data: &[u8], width: u32, height: u32, layout: BatchedImageLayout) -> bool {
    let Some(row) = (width as usize).checked_mul(4) else { return false; };
    let Some(input_size) = row.checked_mul(height as usize) else { return false; };
    let stride = layout.bytes_per_row as usize;
    if row == 0 || height == 0 || output.len() % 256 != 0 || stride < row || stride % 256 != 0
        || stride.checked_mul(height as usize) != Some(layout.size)
        || data.len() != input_size || output.len().checked_add(layout.size).is_none()
    {
        return false;
    }
    let start = output.len();
    output.resize(start + layout.size, 0);
    for y in 0..height as usize {
        output[start + y * stride..start + y * stride + row]
            .copy_from_slice(&data[y * row..(y + 1) * row]);
    }
    true
}

struct PendingImageUpload {
    texture: Texture,
    offset: u64,
    layout: BatchedImageLayout,
    size: Extent3d,
}

/// Frame-local upload staging for compatible image updates.
#[derive(Resource, Default)]
pub struct GpuImageUploadBatch {
    bytes: Vec<u8>,
    uploads: Vec<PendingImageUpload>,
    buffer: Option<Buffer>,
    capacity: u64,
}

impl GpuImageUploadBatch {
    fn flush(&mut self, device: &RenderDevice, queue: &RenderQueue) {
        if self.uploads.is_empty() { return; }
        let size = self.bytes.len() as u64;
        if self.capacity < size {
            self.capacity = size.next_power_of_two();
            self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("batched_image_upload"),
                size: self.capacity,
                usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let buffer = self.buffer.as_ref().unwrap();
        queue.write_buffer(buffer, 0, &self.bytes);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("batched_image_upload") });
        for upload in self.uploads.drain(..) {
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer,
                    layout: TexelCopyBufferLayout { offset: upload.offset, bytes_per_row: Some(upload.layout.bytes_per_row), rows_per_image: Some(upload.size.height) },
                },
                upload.texture.as_image_copy(),
                upload.size,
            );
        }
        queue.submit([encoder.finish()]);
        self.bytes.clear();
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use bevy_asset::RenderAssetUsages;

    fn image() -> Image {
        Image::new_fill(
            Extent3d { width: 3, height: 2, depth_or_array_layers: 1 },
            TextureDimension::D2,
            &[1, 2, 3, 4],
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        )
    }

    #[test]
    fn packing_preserves_rows_and_padding() {
        let image = image();
        let layout = batched_image_layout(&image, Some(&image.texture_descriptor), 0).unwrap();
        assert_eq!(layout, BatchedImageLayout { bytes_per_row: 256, size: 512 });
        let data = image.data.as_ref().unwrap();
        let mut packed = vec![9; 256];
        assert!(pack_batched_image_rows(&mut packed, data, 3, 2, layout));
        assert_eq!(&packed[256..268], &data[..12]);
        assert_eq!(&packed[512..524], &data[12..]);
        assert!(packed[268..512].iter().all(|b| *b == 0));
        assert!(packed[524..].iter().all(|b| *b == 0));
        let old_len = packed.len();
        assert!(!pack_batched_image_rows(&mut packed, &data[..4], 3, 2, layout));
        assert_eq!(packed.len(), old_len);
    }

    #[test]
    fn eligibility_rejects_incompatible_images_and_capacity() {
        let mut image = image();
        let original = image.texture_descriptor.clone();
        assert!(batched_image_layout(&image, None, 0).is_none());
        assert!(batched_image_layout(&image, Some(&original), MAX_BATCH_BYTES).is_none());
        image.texture_descriptor.size.width += 1;
        assert!(batched_image_layout(&image, Some(&original), 0).is_none());
        image.texture_descriptor = original.clone();
        image.texture_descriptor.mip_level_count = 2;
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
        image.texture_descriptor = original.clone();
        image.texture_descriptor.format = TextureFormat::R8Unorm;
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
        image.texture_descriptor = original.clone();
        image.texture_descriptor.dimension = TextureDimension::D3;
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
        image.texture_descriptor = original.clone();
        image.texture_descriptor.size.depth_or_array_layers = 2;
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
        image.texture_descriptor = original.clone();
        image.texture_descriptor.usage.remove(TextureUsages::COPY_DST);
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
        image.texture_descriptor = original.clone();
        image.data_order = wgpu::util::TextureDataOrder::MipMajor;
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
        image.data_order = wgpu::util::TextureDataOrder::LayerMajor;
        image.texture_descriptor = original;
        image.data.as_mut().unwrap().pop();
        assert!(batched_image_layout(&image, Some(&image.texture_descriptor), 0).is_none());
    }
}

/// The GPU-representation of an [`Image`].
/// Consists of the [`Texture`], its [`TextureView`] and the corresponding [`Sampler`], and the texture's size.
#[derive(Debug, Clone)]
pub struct GpuImage {
    pub texture: Texture,
    pub texture_view: TextureView,
    pub sampler: Sampler,
    pub texture_descriptor: TextureDescriptor<Option<&'static str>, &'static [TextureFormat]>,
    pub texture_view_descriptor: Option<TextureViewDescriptor<Option<&'static str>>>,
    pub had_data: bool,
}

impl RenderAsset for GpuImage {
    type SourceAsset = Image;
    type Param = (
        SRes<RenderDevice>,
        SRes<RenderQueue>,
        SRes<DefaultImageSampler>,
        SResMut<GpuImageUploadBatch>,
    );

    fn finish_prepare_batch((device, queue, _, batch): &mut SystemParamItem<Self::Param>) {
        batch.flush(device, queue);
    }

    #[inline]
    fn asset_usage(image: &Self::SourceAsset) -> RenderAssetUsages {
        image.asset_usage
    }

    fn take_gpu_data(
        source: &mut Self::SourceAsset,
        previous_gpu_asset: Option<&Self>,
    ) -> Result<Self::SourceAsset, AssetExtractionError> {
        let data = source.data.take();

        // check if this image originally had data and no longer does, that implies it
        // has already been extracted
        let valid_upload = data.is_some() || previous_gpu_asset.is_none_or(|prev| !prev.had_data);

        valid_upload
            .then(|| Self::SourceAsset {
                data,
                ..source.clone()
            })
            .ok_or(AssetExtractionError::AlreadyExtracted)
    }

    #[inline]
    fn byte_len(image: &Self::SourceAsset) -> Option<usize> {
        image.data.as_ref().map(Vec::len)
    }

    /// Converts the extracted image into a [`GpuImage`].
    fn prepare_asset(
        image: Self::SourceAsset,
        _: AssetId<Self::SourceAsset>,
        (render_device, render_queue, default_sampler, batch): &mut SystemParamItem<Self::Param>,
        previous_asset: Option<&Self>,
    ) -> Result<Self, PrepareAssetError<Self::SourceAsset>> {
        let had_data = image.data.is_some();
        let layout = batched_image_layout(&image, previous_asset.map(|prev| &prev.texture_descriptor), batch.bytes.len());
        if layout.is_none() {
            batch.flush(render_device, render_queue);
        }
        let texture = if let Some(prev) = previous_asset
            && prev.texture_descriptor == image.texture_descriptor
            && (!had_data
                || prev
                    .texture_descriptor
                    .usage
                    .contains(TextureUsages::COPY_DST))
            && let Some(block_bytes) = image.texture_descriptor.format.block_copy_size(None)
        {
            if let Some(ref data) = image.data {
                let (block_width, block_height) =
                    image.texture_descriptor.format.block_dimensions();

                if let Some(layout) = layout {
                    let offset = batch.bytes.len() as u64;
                    if pack_batched_image_rows(&mut batch.bytes, data, image.width(), image.height(), layout) {
                        batch.uploads.push(PendingImageUpload {
                            texture: prev.texture.clone(), offset, layout, size: image.texture_descriptor.size,
                        });
                    } else {
                        batch.flush(render_device, render_queue);
                        render_queue.write_texture(prev.texture.as_image_copy(), data, TexelCopyBufferLayout {
                            offset: 0, bytes_per_row: Some(image.width() / block_width * block_bytes),
                            rows_per_image: Some(image.height() / block_height),
                        }, image.texture_descriptor.size);
                    }
                } else {
                render_queue.write_texture(
                    prev.texture.as_image_copy(),
                    data,
                    TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(image.width() / block_width * block_bytes),
                        rows_per_image: Some(image.height() / block_height),
                    },
                    image.texture_descriptor.size,
                );
                }
            }

            if !image.copy_on_resize {
                // TODO else could clear here? probably not necessary as textures without data are only useful as render
                // targets and will normally be overwritten immediately anyway
            }

            // reuse previous texture
            prev.texture.clone()
        } else if let Some(ref data) = image.data {
            render_device.create_texture_with_data(
                render_queue,
                &image.texture_descriptor,
                image.data_order,
                data,
            )
        } else {
            let new_texture = render_device.create_texture(&image.texture_descriptor);
            if image.copy_on_resize {
                if let Some(previous) = previous_asset {
                    let mut command_encoder =
                        render_device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("copy_image_on_resize"),
                        });
                    let copy_size = Extent3d {
                        width: image
                            .texture_descriptor
                            .size
                            .width
                            .min(previous.texture_descriptor.size.width),
                        height: image
                            .texture_descriptor
                            .size
                            .height
                            .min(previous.texture_descriptor.size.height),
                        depth_or_array_layers: image
                            .texture_descriptor
                            .size
                            .depth_or_array_layers
                            .min(previous.texture_descriptor.size.depth_or_array_layers),
                    };

                    command_encoder.copy_texture_to_texture(
                        previous.texture.as_image_copy(),
                        new_texture.as_image_copy(),
                        copy_size,
                    );
                    render_queue.submit([command_encoder.finish()]);
                } else {
                    warn!("No previous asset to copy from for image: {:?}", image);
                }
            }
            new_texture
        };

        let texture_view = if let Some(prev) = previous_asset.as_ref()
            && prev.texture_descriptor == image.texture_descriptor
            && prev
                .texture_descriptor
                .usage
                .contains(TextureUsages::COPY_DST)
            && prev.texture_view_descriptor == image.texture_view_descriptor
        {
            prev.texture_view.clone()
        } else {
            image
                .texture_view_descriptor
                .as_ref()
                .map(|desc| texture.create_view(desc))
                .unwrap_or_else(|| texture.create_view(&TextureViewDescriptor::default()))
        };
        let sampler = match image.sampler {
            ImageSampler::Default => (***default_sampler).clone(),
            ImageSampler::Descriptor(descriptor) => {
                render_device.create_sampler(&descriptor.as_wgpu())
            }
        };

        Ok(GpuImage {
            texture,
            texture_view,
            sampler,
            texture_descriptor: image.texture_descriptor,
            texture_view_descriptor: image.texture_view_descriptor,
            had_data,
        })
    }
}

impl GpuImage {
    /// Returns the aspect ratio (width / height) of a 2D image.
    #[inline]
    pub fn aspect_ratio(&self) -> AspectRatio {
        AspectRatio::try_from_pixels(
            self.texture_descriptor.size.width,
            self.texture_descriptor.size.height,
        )
        .expect(
            "Failed to calculate aspect ratio: Image dimensions must be positive, non-zero values",
        )
    }

    /// Returns the size of a 2D image.
    #[inline]
    pub fn size_2d(&self) -> UVec2 {
        UVec2::new(
            self.texture_descriptor.size.width,
            self.texture_descriptor.size.height,
        )
    }

    /// Gets the view format of this image.
    /// If the view format is not explicitly provided, falls back to the base image format
    #[inline]
    pub fn view_format(&self) -> TextureFormat {
        self.texture_view_descriptor
            .as_ref()
            .and_then(|view_desc| view_desc.format)
            .unwrap_or(self.texture_descriptor.format)
    }
}
