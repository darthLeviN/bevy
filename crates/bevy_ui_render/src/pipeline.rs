use bevy_asset::{load_embedded_asset, AssetServer, Handle};
use bevy_ecs::prelude::*;
use bevy_mesh::VertexBufferLayout;
use bevy_render::{
    render_resource::{
        binding_types::{sampler, texture_2d, uniform_buffer},
        *,
    },
    view::ViewUniform,
};
use bevy_shader::Shader;
use bevy_utils::default;

#[derive(Resource)]
pub struct UiPipeline {
    pub view_layout: BindGroupLayoutDescriptor,
    pub image_layout: BindGroupLayoutDescriptor,
    pub shader: Handle<Shader>,
}

pub fn init_ui_pipeline(mut commands: Commands, asset_server: Res<AssetServer>) {
    let view_layout = BindGroupLayoutDescriptor::new(
        "ui_view_layout",
        &BindGroupLayoutEntries::single(
            ShaderStages::VERTEX_FRAGMENT,
            uniform_buffer::<ViewUniform>(true),
        ),
    );

    let image_layout = BindGroupLayoutDescriptor::new(
        "ui_image_layout",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: true }),
                sampler(SamplerBindingType::Filtering),
            ),
        ),
    );

    commands.insert_resource(UiPipeline {
        view_layout,
        image_layout,
        shader: load_embedded_asset!(asset_server.as_ref(), "ui.wesl"),
    });
}


#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct UiPipelineKey {
    pub target_format: TextureFormat,
    pub anti_alias: bool,
    pub glyphs: bool,
    pub srgb_compositing: bool,
}

impl SpecializedRenderPipeline for UiPipeline {
    type Key = UiPipelineKey;

    fn specialize(&self, key: Self::Key) -> RenderPipelineDescriptor {
        let vertex_layout = VertexBufferLayout::from_vertex_formats(
            VertexStepMode::Vertex,
            vec![
                // position
                VertexFormat::Float32x3,
                // uv
                VertexFormat::Float32x2,
                // color
                VertexFormat::Float32x4,
                // mode
                VertexFormat::Uint32,
                // border radius x values (top left, top right, bottom right, bottom left)
                VertexFormat::Float32x4,
                // border radius y values (top left, top right, bottom right, bottom left)
                VertexFormat::Float32x4,
                // border thickness
                VertexFormat::Float32x4,
                // border size
                VertexFormat::Float32x2,
                // position relative to the center
                VertexFormat::Float32x2,
                // One screen pixel along X and Y, in quad-local coordinates.
                VertexFormat::Float32x4,

            ],
        );
        let mut shader_defs = Vec::new();
        if key.anti_alias && !key.glyphs {
            shader_defs.push("ANTI_ALIAS".into());
        }
        if key.srgb_compositing {
            shader_defs.push("SRGB_OUTPUT".into());
        }

        RenderPipelineDescriptor {
            vertex: VertexState {
                shader: self.shader.clone(),
                shader_defs: shader_defs.clone(),
                buffers: vec![vertex_layout],
                ..default()
            },
            fragment: Some(FragmentState {
                shader: self.shader.clone(),
                entry_point: Some(
                    if key.glyphs { "glyph_fragment" } else { "fragment" }.into(),
                ),
                shader_defs,
                targets: vec![Some(ColorTargetState {
                    format: key.target_format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
                ..default()
            }),
            layout: vec![self.view_layout.clone(), self.image_layout.clone()],
            label: Some("ui_pipeline".into()),
            ..default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_glyph_pipeline_excludes_shape_antialiasing() {
        let pipeline = UiPipeline {
            view_layout: BindGroupLayoutDescriptor::new("test_view", &[]),
            image_layout: BindGroupLayoutDescriptor::new("test_image", &[]),
            shader: Handle::default(),
        };
        let shape_key = UiPipelineKey {
            target_format: TextureFormat::Rgba8Unorm,
            anti_alias: true,
            glyphs: false,
            srgb_compositing: false,
        };
        let shape = pipeline.specialize(shape_key).fragment.unwrap();
        let glyphs = pipeline
            .specialize(UiPipelineKey { glyphs: true, ..shape_key })
            .fragment
            .unwrap();
        assert_eq!(shape.entry_point.as_deref(), Some("fragment"));
        assert_eq!(shape.shader_defs, ["ANTI_ALIAS".into()]);
        assert_eq!(glyphs.entry_point.as_deref(), Some("glyph_fragment"));
        assert!(glyphs.shader_defs.is_empty());
        for target_format in [TextureFormat::Rgba8Unorm, TextureFormat::Rgba8UnormSrgb] {
            for glyphs in [false, true] {
                let encoded = pipeline.specialize(UiPipelineKey {
                    target_format, glyphs, srgb_compositing: true, ..shape_key
                }).fragment.unwrap();
                assert!(encoded.shader_defs.contains(&"SRGB_OUTPUT".into()));
                assert_eq!(encoded.shader_defs.contains(&"ANTI_ALIAS".into()), !glyphs);
                let linear = pipeline.specialize(UiPipelineKey {
                    target_format, glyphs, srgb_compositing: false, ..shape_key
                }).fragment.unwrap();
                assert!(!linear.shader_defs.contains(&"SRGB_OUTPUT".into()));
            }
        }
    }
}
