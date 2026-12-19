# Bevy Render UI

## Fork: simple UI quads

`queue_uinodes` shares the lightweight glyph pipeline with pixel-aligned,
untransformed rectangular images and fills without borders or rounded corners.
Clipping still interpolates UVs. Solid fills skip the texture lookup; textured
quads use explicit UV gradients so mixed batches retain mip selection. Fractional
edges, transformed shapes, triangles and borders keep the shape pipeline. Border
interiors skip both coverage integrals when the maximum antialiasing footprint
fits entirely inside the inner and outer boxes.

## Fork: backdrop blur

Attach `bevy_ui::UiBackdropBlur(sigma)` to the node whose background should
show softened content. Sigma is in logical pixels, capped at 100 physical pixels;
nonpositive or nonfinite values disable the effect. Paint a translucent tint on
the node so the backdrop remains visible. The two-pass blur samples the preceding
camera color before the node's own paint, then clips to its rounded border box
and inherited clips. Inside an isolated group, only that group's backdrop is
available. This is a render effect, not a layout or picking component.

## Fork: subtree filters (experimental)

`bevy_ui::UiFilter` attaches an ordered list of operations to an existing UI node.
`UiFilterOperation::Opacity(value)` scales the already-composed subtree's
premultiplied color and alpha once, rather than changing descendant colors. Values
are clamped to `[0, 1]` (NaN is treated as 1). Nested groups compose inside out.
For independent group opacity, insert `bevy_ui::UiOpacity(0.5)` on the node.
Extraction appends it after any `UiFilter` operations, without modifying the
component; explicit filter opacity remains an ordered filter operation. The
component defaults to 1 and can be updated or removed independently. Values at or
above 1 and NaN need no separate opacity operation; values below 0 clamp to 0.
Opacity-only nodes use the same subtree composition and limitations as filters.

Each `UiFilterOperation::DropShadow` blurs the isolated subtree's
alpha, colors and offsets the mask, then draws the original content over the
shadow. A subsequent operation takes the previous result as its source. The
last operation draws the shadow onto the actual backdrop before drawing the
content. The two premultiplied sRGB blends retain their separate RGBA8 rounding
boundaries, including where the content is translucent.

The reference is Firefox WebRender's [`drop-shadow` render task](https://github.com/mozilla/gecko-dev/blob/5836a062726f715fda621338a17b51aff30d0a8c/gfx/wr/webrender/src/render_task.rs)
and [Gaussian shader](https://github.com/mozilla/gecko-dev/blob/5836a062726f715fda621338a17b51aff30d0a8c/gfx/wr/webrender/res/cs_blur.glsl).
The third CSS length is the standard deviation, not half the length. It and the
offset scale from logical to physical pixels. The renderer pads the painted
bounds by three standard deviations and halves the task while sigma exceeds
four and both dimensions are at least eight pixels. Vertical and horizontal
passes use paired Gaussian taps with support `2 * ceil(1.5 * sigma)` on each
side in the reduced grid. The shader uses the [Wrench headless runner's](https://github.com/mozilla/gecko-dev/blob/5836a062726f715fda621338a17b51aff30d0a8c/gfx/wr/wrench/script/headless.py)
llvmpipe UNORM8 sampling rules: [eight fractional coordinate bits](https://github.com/servo/osmesa-src/blob/51679b6a34c2fd98b5a4be1fa225c24ef289d8d7/mesa-src/src/gallium/auxiliary/gallivm/lp_bld_sample_aos.c#L807-L825)
and [integer interpolation per axis](https://github.com/servo/osmesa-src/blob/51679b6a34c2fd98b5a4be1fa225c24ef289d8d7/mesa-src/src/gallium/auxiliary/gallivm/lp_bld_arit.c#L1354-L1390).
It does not rely on the host GPU's linear-filter rounding.

This is strictly rendering infrastructure. It does not clone UI nodes, create
input targets, expand layout or hit rectangles, reparent entities, change focus,
or install an input adapter. A shadow outside the existing node is not clickable.
`picking_backend::tests::ui_filter_does_not_change_backend_hits_or_create_hit_targets`
in `bevy_ui` compares the actual backend's hit output with and without filters.
That test does not establish downstream hover/focus behavior.

Filtered subtrees establish render-only stacking contexts. Nested filters are
composited before their parent's operations. UI batches may not cross any filter
membership boundary. The blur grid is anchored to queued paint geometry (including
glyphs and box shadows), not transparent layout boxes. A custom draw with unknown
bounds conservatively uses the viewport. Framebuffer-sized subtree captures are
reused by nesting depth; reduced masks and intermediate filter-chain results
are shared across siblings. Intermediate draws scissor to the expanded paint
bounds but clear their scratch outside the draw. Bounded final draws snapshot
only the affected backdrop into the alternate attachment, then composite in
place without replacing pixels outside the clip. The unfiltered path is used
while the filter pipeline is unavailable.

`ui_filter::CacheUiFilterImage` opts an asset-backed `ImageNode` into reusing
intermediate results. A single-image, multi-operation chain can reuse its final
foreground and mask while the prepared view is unchanged and no other group
writes that scratch. The backdrop and final blend are always live. Update the
image through `Assets<Image>` so extraction invalidates the draw; do not opt in
render targets or textures updated directly on the GPU.

Final composition clips filtered and masked pixels to the same inherited
rectangular and polygon geometry as ordinary UI paint, including rotated clips.
The existing UI extraction still clips source geometry before filtering, so an
effect can sample differently near an ancestor's edge than it does in CSS.
The full-target scratch allocation and per-pixel Gaussian sampling have not been
profiled. No automatic camera or input setup is required beyond `UiRenderPlugin`.

### Image masks

`bevy_ui::UiMask` applies a single image's alpha to the finished subtree, after
its filters. A `None` image disables masking; a requested image that is not ready
makes the subtree transparent. The mask is positioned and clipped in the node's
transformed border box. Image RGB is ignored. The renderer blends the masked
capture into the existing target, restricted to that box, without changing
layout or picking. Vector-image providers can supply a device-resolution
`UiMaskRaster`; the authored image still determines the tile's intrinsic size,
and the renderer samples the raster without changing the tile placement. The
renderer reuses filter groups while their hierarchy and effect inputs match,
and reuses prepared plans, clip buffers, and bindings until their inputs change.
For a mask over one untextured rectangle, it retains only the cropped paint
capture keyed by the extracted draw and mask bounds, so unchanged icons need
only the final composite into the current target. Multi-draw and nested masks
still use the ordinary subtree capture.

The isolated `centered_contain_mask_composites_alpha_without_tinting_or_repeating`
regression exercises the production pass planner and shader with opaque,
translucent and transparent mask texels. It also checks that pixels outside the
centered tile and the viewport offset are preserved.

### Single-edge pixel regression

The [native wgpu test](src/ui_filter_gpu_tests.rs) runs the production pass planner
and shader and reads the final RGBA bytes. Its two independent oracles are the
published [Mozilla Wrench PNGs and input YAML](https://github.com/mozilla/gecko-dev/tree/5836a062726f715fda621338a17b51aff30d0a8c/gfx/wr/wrench/reftests/filters),
not output generated by Bevy. Each scan starts at the last source pixel and
continues across the right edge to the end of the reference image on a white
backdrop. Every channel must match, including the first background pixel.

| CSS sigma / offset | Scanline | Visible shadow (inclusive) | First white pixel |
| --- | --- | --- | --- |
| `5.01` / `(0, 0)` | `y = 70`, `x = 119…137` | `120…132` | `133` |
| `20` / `(10, 10)` | `y = 138`, `x = 265…399` | `266…335` | `336` |

Both reference rows match byte-for-byte. A separate translucent-source case
checks blend order on a gray backdrop. The reference equality applies to those
edges, not to every browser engine, GPU, or Bevy source rasterizer.

[![License](https://img.shields.io/badge/license-MIT%2FApache-blue.svg)](https://github.com/bevyengine/bevy#license)
[![Crates.io](https://img.shields.io/crates/v/bevy_ui_render.svg)](https://crates.io/crates/bevy_ui_render)
[![Downloads](https://img.shields.io/crates/d/bevy_ui_render.svg)](https://crates.io/crates/bevy_ui_render)
[![Docs](https://docs.rs/bevy_ui_render/badge.svg)](https://docs.rs/bevy_ui_render/latest/bevy_ui_render/)
[![Discord](https://img.shields.io/discord/691052431525675048.svg?label=&logo=discord&logoColor=ffffff&color=7389D8&labelColor=6A7EC2)](https://discord.gg/bevy)
