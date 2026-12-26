//! GPU compositing for an ordered stack of co-registered wallpaper images.

use std::fs;
use std::path::{Path, PathBuf};

use glow::HasContext;
use image::{ImageDecoder, ImageFormat, ImageReader, RgbaImage, imageops};
use serde::Deserialize;

use crate::blur::RenderTarget;
use crate::egl::EglContext;
use crate::error::{GfxError, Result};
use crate::frame::{FrameInput, TextureSlot};
use crate::math::TransitionSpec;
use crate::shaders::{SCREEN_QUAD_VERT_BODY, ShaderPrograms, TransitionSource, link_program};
use crate::visualizer::VisualizerPass;

const FRAGMENT: &str = r#"
in vec2 v_uv;
out vec4 color;

uniform vec4 u_rect;
uniform vec2 u_viewport;
uniform vec2 u_edge_fade;
uniform bool u_background;
uniform sampler2D u_layer;

void main() {
    vec2 uv = (v_uv * u_viewport - u_rect.xy) / u_rect.zw;
    // The opaque base provides the extended edges in contain mode.
    if (u_background) {
        color = texture(u_layer, clamp(uv, 0.0, 1.0));
        return;
    }
    if (any(lessThan(uv, vec2(0.0))) || any(greaterThan(uv, vec2(1.0)))) {
        discard;
    }
    vec2 edge = min(uv, 1.0 - uv);
    vec2 fade = smoothstep(vec2(0.0), max(u_edge_fade, vec2(0.000001)), edge);
    color = texture(u_layer, uv)
        * (u_edge_fade.x > 0.0 ? fade.x : 1.0)
        * (u_edge_fade.y > 0.0 ? fade.y : 1.0);
}
"#;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayeredFit {
    /// Scale the whole scene to fill the output, including horizontal travel.
    #[default]
    Cover,
    /// Fit the whole canvas and extend the opaque base's edges into the margins.
    Extend,
}

/// One source image and its maximum signed horizontal offset, as a fraction of
/// the scaled canvas width. Images are supplied from farthest to nearest.
#[derive(Debug, Clone)]
pub struct LayeredImage {
    pub path: PathBuf,
    pub travel: f32,
}

pub const MAX_LAYERS: usize = 8;
pub const MAX_TRAVEL: f32 = 0.15;

/// Optional per-scene visualizer overrides under `"visualizer"` in `scene.json`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct SceneVisualizerOverride {
    pub enabled: Option<bool>,
    pub after_layer: Option<usize>,
    pub travel: Option<f32>,
    pub orientation: Option<String>,
    pub max_height: Option<u32>,
    pub opacity: Option<f32>,
    pub bar_width: Option<f32>,
    pub bar_gap: Option<f32>,
    pub bar_radius: Option<f32>,
    pub idle_bar_height: Option<f32>,
    pub colors: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct LayeredSceneSpec {
    pub images: Vec<LayeredImage>,
    pub fit: LayeredFit,
    pub visualizer: Option<SceneVisualizerOverride>,
}

impl LayeredSceneSpec {
    /// Finds numbered layers and optional scene settings.
    pub fn from_directory(dir: &Path) -> Result<Self> {
        let error = |detail: &str| GfxError::InvalidFrame(format!("{}: {detail}", dir.display()));
        let mut layers = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| error(&e.to_string()))? {
            let path = entry.map_err(|e| error(&e.to_string()))?.path();
            if !path.is_file()
                || !path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"
                        )
                    })
            {
                continue;
            }
            let Some((prefix, _)) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split_once('-'))
            else {
                continue;
            };
            if prefix.len() == 2
                && prefix.bytes().all(|b| b.is_ascii_digit())
                && let Ok(number) = prefix.parse::<u8>()
                && number > 0
            {
                layers.push((number, path));
            }
        }
        layers.sort_unstable();
        if !(2..=MAX_LAYERS).contains(&layers.len())
            || layers
                .iter()
                .enumerate()
                .any(|(i, (number, _))| usize::from(*number) != i + 1)
        {
            return Err(error(
                "expected 2–8 image files with consecutive prefixes 01-, 02-, ...",
            ));
        }

        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Settings {
            fit: LayeredFit,
            travel: Option<Vec<f32>>,
            visualizer: Option<SceneVisualizerOverride>,
        }
        let settings = match fs::read(dir.join("scene.json")) {
            Ok(bytes) => serde_json::from_slice::<Settings>(&bytes)
                .map_err(|e| error(&format!("scene.json: {e}")))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => return Err(error(&e.to_string())),
        };
        let offsets = settings
            .travel
            .unwrap_or_else(|| Self::default_travel(layers.len()));
        if offsets.len() != layers.len() {
            return Err(error("scene.json needs one travel value per layer"));
        }
        let spec = Self {
            fit: settings.fit,
            images: layers
                .into_iter()
                .zip(offsets)
                .map(|((_, path), travel)| LayeredImage { path, travel })
                .collect(),
            visualizer: settings.visualizer,
        };
        spec.validate()?;
        spec.validate_canvas()?;
        Ok(spec)
    }

    pub fn default_travel(count: usize) -> Vec<f32> {
        (0..count)
            .map(|i| 0.018 * i as f32 / count.saturating_sub(1).max(1) as f32)
            .collect()
    }

    pub fn preview_path(&self, dir: &Path) -> PathBuf {
        for name in [
            "preview-composite.jpg",
            "preview-composite.png",
            "00-original.jpg",
            "00-original.png",
        ] {
            let path = dir.join(name);
            if path.is_file() && image::image_dimensions(&path).is_ok() {
                return path;
            }
        }
        self.images[0].path.clone()
    }

    /// Checks the canvas and the opacity of the base if it has an alpha channel.
    fn validate_canvas(&self) -> Result<()> {
        let mut size = None;
        for layer in &self.images {
            let path = &layer.path;
            let error = |err: &dyn std::fmt::Display| GfxError::ImageDecode {
                path: path.display().to_string(),
                detail: err.to_string(),
            };
            let decoder = ImageReader::open(path)
                .map_err(|e| error(&e))?
                .with_guessed_format()
                .map_err(|e| error(&e))?
                .into_decoder()
                .map_err(|e| error(&e))?;
            if let Some(expected) = size {
                if decoder.dimensions() != expected {
                    return Err(error(&"layer canvas differs from the background"));
                }
            } else {
                size = Some(decoder.dimensions());
                if decoder.color_type().has_alpha()
                    && image::DynamicImage::from_decoder(decoder)
                        .map_err(|e| error(&e))?
                        .into_rgba8()
                        .pixels()
                        .any(|p| p.0[3] != 255)
                {
                    return Err(error(&"layer 01 must be opaque"));
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if !(2..=MAX_LAYERS).contains(&self.images.len()) {
            return Err(GfxError::InvalidFrame(format!(
                "a layered scene needs 2 to {MAX_LAYERS} images"
            )));
        }
        if self
            .images
            .iter()
            .any(|layer| !layer.travel.is_finite() || layer.travel.abs() > MAX_TRAVEL)
        {
            return Err(GfxError::InvalidFrame(format!(
                "layer travel must be between -{MAX_TRAVEL} and {MAX_TRAVEL}"
            )));
        }
        Ok(())
    }
}

struct Uniforms {
    rect: Option<glow::UniformLocation>,
    viewport: Option<glow::UniformLocation>,
    edge_fade: Option<glow::UniformLocation>,
    background: Option<glow::UniformLocation>,
    layer: Option<glow::UniformLocation>,
}

/// The textures and shader belong to the renderer's GL context and are shared
/// across all outputs. Each output supplies its own animated progress.
pub(crate) struct LayeredScene {
    fit: LayeredFit,
    size: (u32, u32),
    layers: Vec<(TextureSlot, f32)>,
    max_travel: f32,
    program: glow::Program,
    vao: glow::VertexArray,
    uniforms: Uniforms,
}

impl LayeredScene {
    pub(crate) fn load(gl: &glow::Context, is_gles: bool, spec: &LayeredSceneSpec) -> Result<Self> {
        spec.validate()?;
        let header = if is_gles {
            "#version 300 es\nprecision highp float;\nprecision highp int;\n"
        } else {
            "#version 330 core\n"
        };
        let program = link_program(
            gl,
            &format!("{header}{SCREEN_QUAD_VERT_BODY}"),
            &format!("{header}{FRAGMENT}"),
            "layered-parallax",
        )?;
        let vao = unsafe {
            match gl.create_vertex_array() {
                Ok(vao) => vao,
                Err(detail) => {
                    gl.delete_program(program);
                    return Err(GfxError::Gl {
                        context: "layered create_vertex_array",
                        detail,
                    });
                }
            }
        };
        let uniforms = unsafe {
            Uniforms {
                rect: gl.get_uniform_location(program, "u_rect"),
                viewport: gl.get_uniform_location(program, "u_viewport"),
                edge_fade: gl.get_uniform_location(program, "u_edge_fade"),
                background: gl.get_uniform_location(program, "u_background"),
                layer: gl.get_uniform_location(program, "u_layer"),
            }
        };
        let max_texture = unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) }.clamp(1, 8192);
        let mut scene = Self {
            fit: spec.fit,
            size: (0, 0),
            layers: Vec::with_capacity(spec.images.len()),
            max_travel: 0.0,
            program,
            vao,
            uniforms,
        };
        for image in &spec.images {
            if let Err(err) = scene.add_layer(gl, image, max_texture as u32) {
                scene.destroy(gl);
                return Err(err);
            }
        }
        Ok(scene)
    }

    fn add_layer(
        &mut self,
        gl: &glow::Context,
        image: &LayeredImage,
        max_texture: u32,
    ) -> Result<()> {
        let path = &image.path;
        let mut pixels = image::open(path)
            .map_err(|err| GfxError::ImageDecode {
                path: path.display().to_string(),
                detail: err.to_string(),
            })?
            .into_rgba8();
        let size = pixels.dimensions();
        if self.layers.is_empty() {
            self.size = size;
            if pixels.pixels().any(|pixel| pixel.0[3] != 255) {
                return Err(GfxError::InvalidFrame(format!(
                    "background '{}' must be opaque",
                    path.display()
                )));
            }
        } else if size != self.size {
            return Err(GfxError::InvalidFrame(format!(
                "'{}' is {}x{}, expected {}x{} (the same canvas as the background)",
                path.display(),
                size.0,
                size.1,
                self.size.0,
                self.size.1
            )));
        } else {
            for pixel in pixels.pixels_mut() {
                let alpha = u16::from(pixel.0[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
        }
        if size.0.max(size.1) > max_texture {
            let scale = f64::from(max_texture) / f64::from(size.0.max(size.1));
            let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
            pixels = imageops::resize(
                &pixels,
                scaled(size.0),
                scaled(size.1),
                imageops::FilterType::Triangle,
            );
        }
        let frame = FrameInput::from_rgba(
            path.display().to_string(),
            0,
            pixels.width(),
            pixels.height(),
            None,
            pixels.into_raw(),
        )?;
        let mut slot = TextureSlot::new();
        let result = slot.upload(gl, &frame, false).and_then(|_| {
            let error = unsafe { gl.get_error() };
            if error == glow::NO_ERROR {
                Ok(())
            } else {
                Err(GfxError::Gl {
                    context: "layered texture upload",
                    detail: format!("'{}': 0x{error:x}", path.display()),
                })
            }
        });
        if let Err(err) = result {
            slot.release(gl);
            return Err(err);
        }
        self.layers.push((slot, image.travel));
        self.max_travel = self.max_travel.max(image.travel.abs());
        Ok(())
    }

    pub(crate) fn interpolated_travel_after(&self, after_layer: usize) -> f32 {
        let count = self.layers.len();
        if count == 0 {
            return 0.0;
        }
        let idx = after_layer.clamp(1, count);
        let behind = self.layers[idx - 1].1;
        if idx < count {
            0.5 * (behind + self.layers[idx].1)
        } else {
            behind
        }
    }

    pub(crate) fn draw(
        &self,
        gl: &glow::Context,
        framebuffer: Option<glow::Framebuffer>,
        viewport: (u32, u32),
        progress: f32,
    ) {
        self.draw_with_visualizer(gl, framebuffer, viewport, progress, 1.0, None);
    }

    pub(crate) fn draw_with_visualizer(
        &self,
        gl: &glow::Context,
        framebuffer: Option<glow::Framebuffer>,
        viewport: (u32, u32),
        progress: f32,
        scale: f32,
        visualizer: Option<&VisualizerPass>,
    ) {
        let (vw, vh) = (viewport.0 as f32, viewport.1 as f32);
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let scale_fit = match self.fit {
            LayeredFit::Cover => (vw / (w * (1.0 - 2.0 * self.max_travel))).max(vh / h),
            LayeredFit::Extend => (vw / w).min(vh / h),
        };
        let (cw, ch) = (w * scale_fit, h * scale_fit);
        let (x, y) = ((vw - cw) * 0.5, (vh - ch) * 0.5);
        let spread = 1.0 - 2.0 * progress.clamp(0.0, 1.0);
        let u = &self.uniforms;
        let vis_after = visualizer
            .filter(|v| v.is_enabled())
            .map(|v| v.style().after_layer.clamp(1, self.layers.len().max(1)));

        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, framebuffer);
            gl.viewport(0, 0, viewport.0 as i32, viewport.1 as i32);
            gl.disable(glow::DEPTH_TEST);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.uniform_1_i32(u.layer.as_ref(), 0);
            gl.uniform_2_f32(u.viewport.as_ref(), vw, vh);
            let edge_x = if self.fit == LayeredFit::Extend {
                0.008
            } else {
                0.0
            };
            let edge_y = if y > 0.5 { 0.008 } else { 0.0 };
            gl.uniform_2_f32(u.edge_fade.as_ref(), edge_x, edge_y);
            gl.disable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            for (index, (slot, travel)) in self.layers.iter().enumerate() {
                if index == 1 {
                    gl.enable(glow::BLEND);
                }
                gl.uniform_1_i32(u.background.as_ref(), i32::from(index == 0));
                gl.uniform_4_f32(u.rect.as_ref(), x + spread * travel * cw, y, cw, ch);
                gl.bind_texture(glow::TEXTURE_2D, slot.primary_tex);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);

                if vis_after == Some(index + 1)
                    && let Some(vis) = visualizer
                {
                    let vis_travel = vis
                        .style()
                        .travel
                        .unwrap_or_else(|| self.interpolated_travel_after(index + 1));
                    gl.enable(glow::BLEND);
                    vis.draw(gl, viewport, scale, spread * vis_travel * cw);
                    if index + 1 < self.layers.len() {
                        gl.use_program(Some(self.program));
                        gl.bind_vertex_array(Some(self.vao));
                        gl.active_texture(glow::TEXTURE0);
                        gl.uniform_1_i32(u.layer.as_ref(), 0);
                        gl.uniform_2_f32(u.viewport.as_ref(), vw, vh);
                        gl.uniform_2_f32(u.edge_fade.as_ref(), edge_x, edge_y);
                    }
                }
            }
            gl.disable(glow::BLEND);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    pub(crate) fn destroy(mut self, gl: &glow::Context) {
        for (slot, _) in &mut self.layers {
            slot.release(gl);
        }
        unsafe {
            gl.delete_program(self.program);
            gl.delete_vertex_array(self.vao);
        }
    }
}

/// Screen-sized composites used only while a transition is visible.
pub(crate) struct WallpaperTransitionTargets([RenderTarget; 2]);

impl WallpaperTransitionTargets {
    pub(crate) fn new(gl: &glow::Context, size: (u32, u32)) -> Result<Self> {
        let old = RenderTarget::new(gl, size.0, size.1)?;
        match RenderTarget::new(gl, size.0, size.1) {
            Ok(new) => Ok(Self([old, new])),
            Err(err) => {
                old.destroy(gl);
                Err(err)
            }
        }
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.0[0].width, self.0[0].height)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &self,
        gl: &glow::Context,
        programs: &ShaderPrograms,
        framebuffer: Option<glow::Framebuffer>,
        scenes: [&LayeredScene; 2],
        parallax: f32,
        spec: TransitionSpec,
        progress: f32,
    ) {
        self.draw_with_visualizer(gl, programs, framebuffer, scenes, parallax, 1.0, None, spec, progress);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_with_visualizer(
        &self,
        gl: &glow::Context,
        programs: &ShaderPrograms,
        framebuffer: Option<glow::Framebuffer>,
        scenes: [&LayeredScene; 2],
        parallax: f32,
        scale: f32,
        visualizer: Option<&VisualizerPass>,
        spec: TransitionSpec,
        progress: f32,
    ) {
        let size = self.size();
        for (idx, (scene, target)) in scenes.into_iter().zip(&self.0).enumerate() {
            let vis = (idx == 1).then_some(visualizer).flatten();
            scene.draw_with_visualizer(gl, Some(target.fbo), size, parallax, scale, vis);
        }
        self.compose(gl, programs, framebuffer, spec, progress);
    }

    pub(crate) fn framebuffer(&self, index: usize) -> glow::Framebuffer {
        self.0[index].fbo
    }

    pub(crate) fn compose(
        &self,
        gl: &glow::Context,
        programs: &ShaderPrograms,
        framebuffer: Option<glow::Framebuffer>,
        spec: TransitionSpec,
        progress: f32,
    ) {
        let size = self.size();
        let sources = self.0.each_ref().map(|target| TransitionSource {
            primary: Some(target.tex),
            secondary: None,
            mode: 3,
            rect: [0.0, 0.0, size.0 as f32, size.1 as f32],
        });
        programs.draw_transition(gl, framebuffer, size, sources, spec, progress);
    }

    pub(crate) fn destroy(self, gl: &glow::Context) {
        for target in self.0 {
            target.destroy(gl);
        }
    }
}

/// Renders the layered scene offscreen with the same shader and returns tightly packed RGBA8 pixels.
pub fn render_composite_rgba(
    spec: &LayeredSceneSpec,
    size: (u32, u32),
    progress: f32,
) -> Result<Vec<u8>> {
    let (w, h) = size;
    if w == 0 || h == 0 || w.max(h) > 8192 {
        return Err(GfxError::InvalidFrame(
            "preview size must be 1–8192 per axis".into(),
        ));
    }
    let egl = EglContext::new_headless()?;
    let gl = &egl.gl;
    let target = RenderTarget::new(gl, w, h)?;
    let scene = match LayeredScene::load(gl, egl.is_gles, spec) {
        Ok(scene) => scene,
        Err(error) => {
            target.destroy(gl);
            return Err(error);
        }
    };
    scene.draw(gl, Some(target.fbo), size, progress);
    let mut pixels = vec![0; w as usize * h as usize * 4];
    unsafe {
        gl.read_pixels(
            0,
            0,
            w as i32,
            h as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut pixels)),
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    }
    scene.destroy(gl);
    target.destroy(gl);
    let mut image = RgbaImage::from_raw(w, h, pixels).expect("buffer matches preview size");
    imageops::flip_vertical_in_place(&mut image);
    Ok(image.into_raw())
}

/// Renders the same scene shader offscreen and saves one PNG for verification
/// or for comparing framing at different focus positions.
pub fn render_preview(
    spec: &LayeredSceneSpec,
    size: (u32, u32),
    progress: f32,
    path: &Path,
) -> Result<()> {
    let pixels = render_composite_rgba(spec, size, progress)?;
    let image = RgbaImage::from_raw(size.0, size.1, pixels).expect("buffer matches preview size");
    image
        .save_with_format(path, ImageFormat::Png)
        .map_err(|err| GfxError::ImageWrite {
            path: path.display().to_string(),
            detail: err.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn layers_blend_and_move_at_different_depths() {
        let dir = std::env::temp_dir().join(format!("bgpicker-layered-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let size = (64, 32);
        let mut images = Vec::new();
        for (i, travel) in [0.0, 0.0625, 0.125].into_iter().enumerate() {
            let path = dir.join(format!("{i}.png"));
            let input = RgbaImage::from_fn(size.0, size.1, |x, y| {
                Rgba(match i {
                    0 => [0, 0, 255, 255],
                    1 if (12..20).contains(&x) && (8..16).contains(&y) => [255, 0, 0, 128],
                    2 if (36..44).contains(&x) && (8..16).contains(&y) => [0, 255, 0, 255],
                    _ => [255, 255, 255, 0],
                })
            });
            input.save(&path).unwrap();
            images.push(LayeredImage { path, travel });
        }
        let spec = LayeredSceneSpec {
            images,
            fit: LayeredFit::Extend,
            visualizer: None,
        };
        let mut endpoints = Vec::new();
        for p in [0, 1] {
            let path = dir.join(format!("preview-{p}.png"));
            render_preview(&spec, size, p as f32, &path).unwrap();
            endpoints.push(image::open(path).unwrap().into_rgba8());
        }
        std::fs::remove_dir_all(dir).unwrap();
        let first = &endpoints[0];
        let last = &endpoints[1];
        assert_eq!(first.get_pixel(20, 12).0, [128, 0, 127, 255]);
        assert_eq!(last.get_pixel(12, 12).0, [128, 0, 127, 255]);
        assert_eq!(first.get_pixel(48, 12).0, [0, 255, 0, 255]);
        assert_eq!(last.get_pixel(32, 12).0, [0, 255, 0, 255]);
        assert_eq!(last.get_pixel(48, 12).0, [0, 0, 255, 255]);
        assert_eq!(first.get_pixel(20, 20).0, [0, 0, 255, 255]);
    }

    #[test]
    fn circular_transition_opens_in_the_center_and_keeps_both_composites_upright() {
        let dir =
            std::env::temp_dir().join(format!("bgpicker-layered-grow-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let size = (64, 32);
        let overlay = dir.join("overlay.png");
        RgbaImage::new(size.0, size.1).save(&overlay).unwrap();
        let build = |name: &str, colors: [[u8; 4]; 2]| {
            let path = dir.join(name);
            RgbaImage::from_fn(size.0, size.1, |_, y| Rgba(colors[usize::from(y >= 16)]))
                .save(&path)
                .unwrap();
            LayeredSceneSpec {
                images: vec![
                    LayeredImage { path, travel: 0.0 },
                    LayeredImage {
                        path: overlay.clone(),
                        travel: 0.0,
                    },
                ],
                fit: LayeredFit::Extend,
                visualizer: None,
            }
        };
        let old_colors = [[255, 0, 0, 255], [0, 0, 255, 255]];
        let new_colors = [[0, 255, 0, 255], [255, 255, 0, 255]];
        let old_spec = build("old.png", old_colors);
        let new_spec = build("new.png", new_colors);

        let egl = EglContext::new_headless().unwrap();
        let gl = &egl.gl;
        let programs = ShaderPrograms::compile(gl, egl.is_gles).unwrap();
        let old = LayeredScene::load(gl, egl.is_gles, &old_spec).unwrap();
        let new = LayeredScene::load(gl, egl.is_gles, &new_spec).unwrap();
        let target = RenderTarget::new(gl, size.0, size.1).unwrap();
        let transition_targets = WallpaperTransitionTargets::new(gl, size).unwrap();
        let spec = TransitionSpec {
            effect: crate::math::TransitionEffect::Grow,
            ..Default::default()
        };
        transition_targets.draw(
            gl,
            &programs,
            Some(target.fbo),
            [&old, &new],
            0.5,
            spec,
            0.25,
        );
        let sample = |x, y_from_top| {
            let mut pixel = [0; 4];
            unsafe {
                gl.read_pixels(
                    x,
                    size.1 as i32 - 1 - y_from_top,
                    1,
                    1,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(&mut pixel)),
                );
            }
            pixel
        };
        let sampled = [sample(0, 0), sample(63, 31), sample(32, 14), sample(32, 18)];
        transition_targets.destroy(gl);
        target.destroy(gl);
        old.destroy(gl);
        new.destroy(gl);
        programs.destroy(gl);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(
            sampled,
            [old_colors[0], old_colors[1], new_colors[0], new_colors[1]]
        );
    }

    #[test]
    fn kawase_blur_over_layered_draw_stays_upright_and_tracks_progress() {
        use crate::blur::DualKawaseBlur;
        use crate::math::KawaseSettings;

        let dir =
            std::env::temp_dir().join(format!("bgpicker-layered-blur-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let size = (256, 128);
        let back_path = dir.join("01-back.png");
        let front_path = dir.join("02-front.png");
        // Top half blue, bottom half dark so vertical orientation is unmistakable.
        RgbaImage::from_fn(size.0, size.1, |_, y| {
            Rgba(if y < 64 { [20, 40, 220, 255] } else { [10, 10, 20, 255] })
        })
        .save(&back_path)
        .unwrap();
        // Bright red vertical stripe centered horizontally with +/-32px travel.
        RgbaImage::from_fn(size.0, size.1, |x, y| {
            if (108..148).contains(&x) && (32..96).contains(&y) {
                Rgba([240, 20, 20, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        })
        .save(&front_path)
        .unwrap();

        let spec = LayeredSceneSpec {
            images: vec![
                LayeredImage {
                    path: back_path,
                    travel: 0.0,
                },
                LayeredImage {
                    path: front_path,
                    travel: 0.125,
                },
            ],
            fit: LayeredFit::Extend,
            visualizer: None,
        };

        let egl = EglContext::new_headless().unwrap();
        let gl = &egl.gl;
        let programs = ShaderPrograms::compile(gl, egl.is_gles).unwrap();
        let scene = LayeredScene::load(gl, egl.is_gles, &spec).unwrap();
        let target = RenderTarget::new(gl, size.0, size.1).unwrap();
        let mut blur = DualKawaseBlur::new();

        let mut render_at = |progress: f32| {
            blur.render(
                gl,
                &programs,
                Some(target.fbo),
                size.0,
                size.1,
                1.0,
                KawaseSettings::default(),
                |s0_fbo, s0_w, s0_h| {
                    scene.draw(gl, s0_fbo, (s0_w, s0_h), progress);
                },
            )
            .unwrap();
            let mut pixels = vec![0u8; size.0 as usize * size.1 as usize * 4];
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                gl.read_pixels(
                    0,
                    0,
                    size.0 as i32,
                    size.1 as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(&mut pixels)),
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            }
            let mut img = RgbaImage::from_raw(size.0, size.1, pixels).unwrap();
            imageops::flip_vertical_in_place(&mut img);
            img
        };

        let left = render_at(0.0);
        let right = render_at(1.0);

        blur.destroy(gl);
        target.destroy(gl);
        scene.destroy(gl);
        programs.destroy(gl);
        fs::remove_dir_all(dir).unwrap();

        // Top band must stay blue-dominant while bottom stays dark (upright check).
        assert!(left.get_pixel(16, 12).0[2] > left.get_pixel(16, 116).0[2] + 60);
        // Red patch shifts right->left as progress goes 0.0 -> 1.0 (`spread = 1 - 2*p`).
        assert!(left.get_pixel(160, 64).0[0] > left.get_pixel(96, 64).0[0] + 40);
        assert!(right.get_pixel(96, 64).0[0] > right.get_pixel(160, 64).0[0] + 40);
    }

    #[test]
    fn visualizer_sandwiches_between_layers_and_floats_up() {
        use crate::visualizer::{VisualizerOrientation, VisualizerPass, VisualizerStyle};

        let dir =
            std::env::temp_dir().join(format!("bgpicker-layered-vis-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let size = (128, 64);
        let back_path = dir.join("01-back.png");
        let front_path = dir.join("02-front.png");
        // Solid dark blue background
        RgbaImage::from_fn(size.0, size.1, |_, _| Rgba([0, 0, 120, 255]))
            .save(&back_path)
            .unwrap();
        // Opaque red block covering the center of the canvas (x in 32..96)
        RgbaImage::from_fn(size.0, size.1, |x, _| {
            if (32..96).contains(&x) {
                Rgba([220, 20, 20, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        })
        .save(&front_path)
        .unwrap();

        let spec = LayeredSceneSpec {
            images: vec![
                LayeredImage { path: back_path, travel: 0.0 },
                LayeredImage { path: front_path, travel: 0.0 },
            ],
            fit: LayeredFit::Extend,
            visualizer: None,
        };

        let egl = EglContext::new_headless().unwrap();
        let gl = &egl.gl;
        let scene = LayeredScene::load(gl, egl.is_gles, &spec).unwrap();
        let target = RenderTarget::new(gl, size.0, size.1).unwrap();
        let mut vis = VisualizerPass::new(gl, egl.is_gles).unwrap();

        let mut style = VisualizerStyle {
            enabled: true,
            after_layer: 1,
            orientation: VisualizerOrientation::Center,
            max_height: 1.0,
            padding_x: 0.0,
            padding_y: 0.0,
            bar_width: 16.0,
            bar_gap: 0.0,
            bar_radius: 0.0,
            idle_bar_height: 0.0,
            opacity: 1.0,
            ..VisualizerStyle::default()
        };
        style.set_palette(&[[0.0, 1.0, 0.0, 1.0]]);
        vis.upload_bars(gl, &[u16::MAX; 8]);

        let sample_px = |x: i32, y_from_top: i32| -> [u8; 4] {
            let mut px = [0u8; 4];
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                gl.read_pixels(
                    x,
                    size.1 as i32 - 1 - y_from_top,
                    1,
                    1,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(&mut px)),
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            }
            px
        };

        // Depth 1: sandwiched behind red foreground -> left edge is green, center is red!
        style.after_layer = 1;
        vis.set_style(style.clone());
        scene.draw_with_visualizer(gl, Some(target.fbo), size, 0.5, 1.0, Some(&vis));
        let behind_edge = sample_px(8, 32);
        let behind_center = sample_px(64, 32);

        // Depth 2: floated on top of red foreground -> both left edge and center are green!
        style.after_layer = 2;
        vis.set_style(style);
        scene.draw_with_visualizer(gl, Some(target.fbo), size, 0.5, 1.0, Some(&vis));
        let front_center = sample_px(64, 32);

        vis.destroy(gl);
        target.destroy(gl);
        scene.destroy(gl);
        fs::remove_dir_all(dir).unwrap();

        assert!(behind_edge[1] > 200 && behind_edge[0] < 30, "expected green at open edge, got {behind_edge:?}");
        assert!(behind_center[0] > 180 && behind_center[1] < 40, "expected red foreground occluding visualizer, got {behind_center:?}");
        assert!(front_center[1] > 200 && front_center[0] < 30, "expected green visualizer floating above foreground, got {front_center:?}");
    }
}
