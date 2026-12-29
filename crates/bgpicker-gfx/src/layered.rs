//! GPU compositing for an ordered stack of co-registered wallpaper images.

use std::fs;
use std::path::{Path, PathBuf};

use glow::HasContext;
use image::{ImageDecoder, ImageFormat, ImageReader, RgbaImage, imageops};
use serde::Deserialize;

use crate::blur::RenderTarget;
use crate::egl::EglContext;
use crate::error::{GfxError, Result};
use crate::frame::{FrameInput, SlotKind, TextureSlot};
use crate::math::TransitionSpec;
use crate::shaders::{SCREEN_QUAD_VERT_BODY, ShaderPrograms, TransitionSource, link_program};
use crate::visualizer::{VisualizerPass, VisualizerStyle};

const FRAGMENT: &str = r#"
in vec2 v_uv;
out vec4 color;

uniform vec4 u_rect;
uniform vec2 u_viewport;
uniform vec2 u_edge_fade;
uniform bool u_background;
uniform int u_mode;
uniform int u_alpha_mode;
uniform sampler2D u_layer;
uniform sampler2D u_uvLayer;

vec4 sampleTex(vec2 uv) {
    if (u_mode == 2) {
        // BT.709 limited-range NV12 -> RGB
        float y = texture(u_layer, uv).r;
        vec2 cbcr = texture(u_uvLayer, uv).rg - vec2(0.5, 0.5);
        float yScaled = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float r = yScaled + 1.5748 * cbcr.y;
        float g = yScaled - 0.1873 * cbcr.x - 0.4681 * cbcr.y;
        float b = yScaled + 1.8556 * cbcr.x;
        return vec4(clamp(vec3(r, g, b), 0.0, 1.0), 1.0);
    }
    vec4 c = texture(u_layer, uv);
    if (u_mode == 1) {
        c = c.bgra;
    }
    return c;
}

float sampleAlphaLuma(vec2 uv) {
    float y = texture(u_layer, uv).r;
    if (u_mode == 2) {
        return clamp((y - 16.0 / 255.0) * (255.0 / 219.0), 0.0, 1.0);
    }
    return clamp(y, 0.0, 1.0);
}

vec4 sampleLayer(vec2 uv) {
    if (u_alpha_mode == 1) {
        float cy = clamp(uv.y, 0.0005, 0.9995);
        vec3 rgb = sampleTex(vec2(uv.x, cy * 0.5)).rgb;
        float a = sampleAlphaLuma(vec2(uv.x, 0.5 + cy * 0.5));
        return vec4(rgb * a, a);
    }
    return sampleTex(uv);
}

void main() {
    vec2 uv = (v_uv * u_viewport - u_rect.xy) / u_rect.zw;
    // The opaque base provides the extended edges in contain mode.
    if (u_background) {
        color = sampleLayer(clamp(uv, 0.0, 1.0));
        return;
    }
    if (any(lessThan(uv, vec2(0.0))) || any(greaterThan(uv, vec2(1.0)))) {
        discard;
    }
    vec2 edge = min(uv, 1.0 - uv);
    vec2 fade = smoothstep(vec2(0.0), max(u_edge_fade, vec2(0.000001)), edge);
    color = sampleLayer(uv)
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

/// Alpha encoding mode for one layer in a layered parallax scene.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LayerAlphaMode {
    /// Standard RGBA image alpha (or opaque layer 01).
    #[default]
    None,
    /// Vertical Luma Matte: top half holds RGB foreground, bottom half holds grayscale Alpha in Y.
    LumaVertical,
}

/// One source image or video and its maximum signed horizontal offset, as a fraction of
/// the scaled canvas width. Layers are supplied from farthest to nearest.
#[derive(Debug, Clone)]
pub struct LayeredImage {
    pub path: PathBuf,
    pub travel: f32,
    pub alpha: LayerAlphaMode,
    pub is_video: bool,
}

impl LayeredImage {
    pub fn is_video_path(path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "mp4" | "mkv" | "webm" | "mov" | "m4v"
                )
            })
    }

    pub fn is_image_path(path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"
                )
            })
    }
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
                || !(LayeredImage::is_image_path(&path) || LayeredImage::is_video_path(&path))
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
                "expected 2–8 image/video files with consecutive prefixes 01-, 02-, ...",
            ));
        }

        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Settings {
            fit: LayeredFit,
            travel: Option<Vec<f32>>,
            alpha: Option<Vec<LayerAlphaMode>>,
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
        let alphas = settings
            .alpha
            .unwrap_or_else(|| vec![LayerAlphaMode::None; layers.len()]);
        if alphas.len() != layers.len() {
            return Err(error("scene.json needs one alpha value per layer"));
        }
        let spec = Self {
            fit: settings.fit,
            images: layers
                .into_iter()
                .zip(offsets)
                .zip(alphas)
                .map(|(((_, path), travel), alpha)| {
                    let is_video = LayeredImage::is_video_path(&path);
                    LayeredImage {
                        path,
                        travel,
                        alpha,
                        is_video,
                    }
                })
                .collect(),
            visualizer: settings.visualizer,
        };
        spec.validate()?;
        spec.validate_canvas()?;
        Ok(spec)
    }

    pub fn has_video_layers(&self) -> bool {
        self.images.iter().any(|l| l.is_video)
    }

    pub fn video_layers(&self) -> Vec<(usize, PathBuf)> {
        self.images
            .iter()
            .enumerate()
            .filter(|(_, l)| l.is_video)
            .map(|(idx, l)| (idx, l.path.clone()))
            .collect()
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
        self.images
            .iter()
            .find(|l| !l.is_video)
            .map(|l| l.path.clone())
            .unwrap_or_else(|| self.images[0].path.clone())
    }

    /// Checks the canvas and the opacity of the base if it has an alpha channel.
    fn validate_canvas(&self) -> Result<()> {
        let mut size = None;
        for (idx, layer) in self.images.iter().enumerate() {
            let path = &layer.path;
            if layer.is_video {
                if !path.is_file() {
                    return Err(GfxError::InvalidFrame(format!(
                        "missing video layer '{}'",
                        path.display()
                    )));
                }
                continue;
            }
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
            let mut dims = decoder.dimensions();
            if layer.alpha == LayerAlphaMode::LumaVertical {
                dims.1 = (dims.1 / 2).max(1);
            }
            if let Some(expected) = size {
                if dims != expected {
                    return Err(error(&"layer canvas differs from the background"));
                }
            } else {
                size = Some(dims);
                if idx == 0
                    && layer.alpha == LayerAlphaMode::None
                    && decoder.color_type().has_alpha()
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

#[derive(Clone)]
struct Uniforms {
    rect: Option<glow::UniformLocation>,
    viewport: Option<glow::UniformLocation>,
    edge_fade: Option<glow::UniformLocation>,
    background: Option<glow::UniformLocation>,
    mode: Option<glow::UniformLocation>,
    alpha_mode: Option<glow::UniformLocation>,
    layer: Option<glow::UniformLocation>,
    uv_layer: Option<glow::UniformLocation>,
}

/// Reusable compiled GL program + VAO + uniform handles for `LayeredScene`,
/// compiled once at renderer startup to avoid shader-link stalls on wallpaper switches.
#[derive(Clone)]
pub(crate) struct LayeredProgram {
    program: glow::Program,
    vao: glow::VertexArray,
    uniforms: Uniforms,
}

impl LayeredProgram {
    pub(crate) fn compile(gl: &glow::Context, is_gles: bool) -> Result<Self> {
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
                mode: gl.get_uniform_location(program, "u_mode"),
                alpha_mode: gl.get_uniform_location(program, "u_alpha_mode"),
                layer: gl.get_uniform_location(program, "u_layer"),
                uv_layer: gl.get_uniform_location(program, "u_uvLayer"),
            }
        };
        Ok(Self {
            program,
            vao,
            uniforms,
        })
    }

    pub(crate) fn destroy(self, gl: &glow::Context) {
        unsafe {
            gl.delete_program(self.program);
            gl.delete_vertex_array(self.vao);
        }
    }
}

struct DecodedStaticLayer {
    idx: usize,
    logical_size: (u32, u32),
    frame: FrameInput,
}

/// Decodes, validates, premultiplies alpha, and downscales all static image layers of a
/// [`LayeredSceneSpec`] in parallel off the GL render thread so switching to a layered
/// wallpaper never stalls live audio visualizer or video rendering.
pub fn decode_static_layers_bounded(
    spec: &LayeredSceneSpec,
    max_dim: u32,
) -> Result<Vec<(usize, FrameInput)>> {
    spec.validate()?;
    let max_texture = max_dim.clamp(256, 8192);
    let static_indices: Vec<usize> = spec
        .images
        .iter()
        .enumerate()
        .filter(|(_, img)| !img.is_video)
        .map(|(i, _)| i)
        .collect();
    if static_indices.is_empty() {
        return Ok(Vec::new());
    }

    let decoded_results: Vec<Result<DecodedStaticLayer>> = std::thread::scope(|scope| {
        let handles: Vec<_> = static_indices
            .iter()
            .map(|&idx| {
                let layer = &spec.images[idx];
                scope.spawn(move || decode_one_static_layer(idx, layer, max_texture))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(GfxError::InvalidFrame("layer decode thread panicked".into())))
            })
            .collect()
    });

    let mut expected_canvas: Option<(u32, u32)> = None;
    let mut frames = Vec::with_capacity(decoded_results.len());
    for res in decoded_results {
        let DecodedStaticLayer {
            idx,
            logical_size,
            frame,
        } = res?;
        if let Some(expected) = expected_canvas {
            if logical_size != expected {
                return Err(GfxError::InvalidFrame(format!(
                    "'{}' is {}x{}, expected {}x{} (the same canvas as the background)",
                    spec.images[idx].path.display(),
                    logical_size.0,
                    logical_size.1,
                    expected.0,
                    expected.1
                )));
            }
        } else {
            expected_canvas = Some(logical_size);
        }
        frames.push((idx, frame));
    }
    Ok(frames)
}

fn decode_one_static_layer(
    idx: usize,
    image: &LayeredImage,
    max_texture: u32,
) -> Result<DecodedStaticLayer> {
    let path = &image.path;
    let mut pixels = image::open(path)
        .map_err(|err| GfxError::ImageDecode {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?
        .into_rgba8();
    let raw_size = pixels.dimensions();
    let logical_size = LayeredScene::logical_size_for(raw_size.0, raw_size.1, image.alpha);
    if idx == 0 {
        if image.alpha == LayerAlphaMode::None && pixels.pixels().any(|pixel| pixel.0[3] != 255) {
            return Err(GfxError::InvalidFrame(format!(
                "background '{}' must be opaque",
                path.display()
            )));
        }
    } else if image.alpha == LayerAlphaMode::None {
        for pixel in pixels.pixels_mut() {
            let alpha = u16::from(pixel.0[3]);
            for channel in &mut pixel.0[..3] {
                *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
            }
        }
    }
    if raw_size.0.max(raw_size.1) > max_texture {
        let scale = f64::from(max_texture) / f64::from(raw_size.0.max(raw_size.1));
        let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
        pixels = imageops::resize(
            &pixels,
            scaled(raw_size.0),
            scaled(raw_size.1),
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
    Ok(DecodedStaticLayer {
        idx,
        logical_size,
        frame,
    })
}

struct LayeredSlot {
    slot: TextureSlot,
    travel: f32,
    alpha: LayerAlphaMode,
}

/// The textures and shader belong to the renderer's GL context and are shared
/// across all outputs. Each output supplies its own animated progress.
pub(crate) struct LayeredScene {
    fit: LayeredFit,
    size: (u32, u32),
    layers: Vec<LayeredSlot>,
    max_travel: f32,
    program: glow::Program,
    vao: glow::VertexArray,
    uniforms: Uniforms,
    owns_program: bool,
}

impl LayeredScene {
    pub(crate) fn load(gl: &glow::Context, is_gles: bool, spec: &LayeredSceneSpec) -> Result<Self> {
        Self::load_with_frames(gl, is_gles, spec, &[], false)
    }

    pub(crate) fn load_with_frames(
        gl: &glow::Context,
        is_gles: bool,
        spec: &LayeredSceneSpec,
        initial_video_frames: &[(usize, FrameInput)],
        bgra_ext_supported: bool,
    ) -> Result<Self> {
        Self::load_with_frames_bounded(
            gl,
            is_gles,
            spec,
            initial_video_frames,
            bgra_ext_supported,
            None,
        )
    }

    pub(crate) fn load_with_frames_bounded(
        gl: &glow::Context,
        is_gles: bool,
        spec: &LayeredSceneSpec,
        initial_video_frames: &[(usize, FrameInput)],
        bgra_ext_supported: bool,
        max_dim_override: Option<u32>,
    ) -> Result<Self> {
        Self::load_with_frames_and_program(
            gl,
            is_gles,
            spec,
            initial_video_frames,
            bgra_ext_supported,
            max_dim_override,
            None,
        )
    }

    pub(crate) fn load_with_frames_and_program(
        gl: &glow::Context,
        is_gles: bool,
        spec: &LayeredSceneSpec,
        initial_frames: &[(usize, FrameInput)],
        bgra_ext_supported: bool,
        max_dim_override: Option<u32>,
        shared_program: Option<&LayeredProgram>,
    ) -> Result<Self> {
        spec.validate()?;
        let (compiled, owns_program) = match shared_program {
            Some(existing) => (existing.clone(), false),
            None => (LayeredProgram::compile(gl, is_gles)?, true),
        };
        let hw_max = unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) }.clamp(1, 8192) as u32;
        let max_texture = match max_dim_override {
            Some(cap) => cap.clamp(256, hw_max),
            None => hw_max,
        };
        let mut scene = Self {
            fit: spec.fit,
            size: (0, 0),
            layers: Vec::with_capacity(spec.images.len()),
            max_travel: 0.0,
            program: compiled.program,
            vao: compiled.vao,
            uniforms: compiled.uniforms,
            owns_program,
        };
        for (idx, image) in spec.images.iter().enumerate() {
            let init_frame = initial_frames
                .iter()
                .find(|(i, _)| *i == idx)
                .map(|(_, f)| f);
            if let Err(err) = scene.add_layer(gl, image, init_frame, max_texture, bgra_ext_supported) {
                scene.destroy(gl);
                return Err(err);
            }
        }
        if scene.size == (0, 0) {
            scene.size = (1920, 1080);
        }
        Ok(scene)
    }

    fn logical_size_for(width: u32, height: u32, alpha: LayerAlphaMode) -> (u32, u32) {
        match alpha {
            LayerAlphaMode::None => (width.max(1), height.max(1)),
            LayerAlphaMode::LumaVertical => (width.max(1), (height / 2).max(1)),
        }
    }

    fn add_layer(
        &mut self,
        gl: &glow::Context,
        image: &LayeredImage,
        initial_frame: Option<&FrameInput>,
        max_texture: u32,
        bgra_ext_supported: bool,
    ) -> Result<()> {
        if image.is_video || initial_frame.is_some() {
            let mut slot = TextureSlot::new();
            if let Some(frame) = initial_frame {
                let result = slot.upload(gl, frame, bgra_ext_supported).and_then(|_| {
                    let error = unsafe { gl.get_error() };
                    if error == glow::NO_ERROR {
                        Ok(())
                    } else {
                        Err(GfxError::Gl {
                            context: "layered predecoded texture upload",
                            detail: format!("'{}': 0x{error:x}", image.path.display()),
                        })
                    }
                });
                if let Err(err) = result {
                    slot.release(gl);
                    return Err(err);
                }
                let logical = Self::logical_size_for(frame.width, frame.height, image.alpha);
                if self.size == (0, 0) || self.layers.is_empty() {
                    self.size = logical;
                }
            }
            self.layers.push(LayeredSlot {
                slot,
                travel: image.travel,
                alpha: image.alpha,
            });
            self.max_travel = self.max_travel.max(image.travel.abs());
            return Ok(());
        }

        let path = &image.path;
        let mut pixels = image::open(path)
            .map_err(|err| GfxError::ImageDecode {
                path: path.display().to_string(),
                detail: err.to_string(),
            })?
            .into_rgba8();
        let raw_size = pixels.dimensions();
        let logical_size = Self::logical_size_for(raw_size.0, raw_size.1, image.alpha);
        if self.layers.is_empty() {
            self.size = logical_size;
            if image.alpha == LayerAlphaMode::None
                && pixels.pixels().any(|pixel| pixel.0[3] != 255)
            {
                return Err(GfxError::InvalidFrame(format!(
                    "background '{}' must be opaque",
                    path.display()
                )));
            }
        } else if self.size != (0, 0) && logical_size != self.size {
            return Err(GfxError::InvalidFrame(format!(
                "'{}' is {}x{}, expected {}x{} (the same canvas as the background)",
                path.display(),
                logical_size.0,
                logical_size.1,
                self.size.0,
                self.size.1
            )));
        } else if image.alpha == LayerAlphaMode::None {
            for pixel in pixels.pixels_mut() {
                let alpha = u16::from(pixel.0[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
        }
        if raw_size.0.max(raw_size.1) > max_texture {
            let scale = f64::from(max_texture) / f64::from(raw_size.0.max(raw_size.1));
            let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
            pixels = imageops::resize(
                &pixels,
                scaled(raw_size.0),
                scaled(raw_size.1),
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
        self.layers.push(LayeredSlot {
            slot,
            travel: image.travel,
            alpha: image.alpha,
        });
        self.max_travel = self.max_travel.max(image.travel.abs());
        Ok(())
    }

    /// Updates one video layer's GPU texture slot in place (zero texture reallocation
    /// when dimensions/format stay constant). Returns `true` if a new frame was uploaded.
    pub(crate) fn update_layer_frame(
        &mut self,
        gl: &glow::Context,
        layer_index: usize,
        frame: &FrameInput,
        bgra_ext_supported: bool,
    ) -> Result<bool> {
        let Some(entry) = self.layers.get_mut(layer_index) else {
            return Ok(false);
        };
        let uploaded = entry.slot.upload(gl, frame, bgra_ext_supported)?;
        if uploaded && (self.size == (0, 0) || layer_index == 0) {
            self.size = Self::logical_size_for(frame.width, frame.height, entry.alpha);
        }
        Ok(uploaded)
    }

    pub(crate) fn interpolated_travel_after(&self, after_layer: usize) -> f32 {
        let count = self.layers.len();
        if count == 0 {
            return 0.0;
        }
        let idx = after_layer.clamp(1, count);
        let behind = self.layers[idx - 1].travel;
        if idx < count {
            0.5 * (behind + self.layers[idx].travel)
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
        self.draw_with_visualizer_style(gl, framebuffer, viewport, progress, scale, visualizer, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_with_visualizer_style(
        &self,
        gl: &glow::Context,
        framebuffer: Option<glow::Framebuffer>,
        viewport: (u32, u32),
        progress: f32,
        scale: f32,
        visualizer: Option<&VisualizerPass>,
        style_override: Option<&VisualizerStyle>,
    ) {
        let (vw, vh) = (viewport.0 as f32, viewport.1 as f32);
        let (w, h) = (self.size.0.max(1) as f32, self.size.1.max(1) as f32);
        let scale_fit = match self.fit {
            LayeredFit::Cover => (vw / (w * (1.0 - 2.0 * self.max_travel))).max(vh / h),
            LayeredFit::Extend => (vw / w).min(vh / h),
        };
        let (cw, ch) = (w * scale_fit, h * scale_fit);
        let (x, y) = ((vw - cw) * 0.5, (vh - ch) * 0.5);
        let spread = 1.0 - 2.0 * progress.clamp(0.0, 1.0);
        let u = &self.uniforms;
        let active_vis = visualizer.and_then(|v| {
            let style = style_override.unwrap_or_else(|| v.style());
            style.enabled.then_some((v, style))
        });
        let vis_after =
            active_vis.map(|(_, style)| style.after_layer.clamp(1, self.layers.len().max(1)));

        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, framebuffer);
            gl.viewport(0, 0, viewport.0 as i32, viewport.1 as i32);
            gl.disable(glow::DEPTH_TEST);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.uniform_1_i32(u.layer.as_ref(), 0);
            gl.uniform_1_i32(u.uv_layer.as_ref(), 1);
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
            for (index, entry) in self.layers.iter().enumerate() {
                if index == 1 {
                    gl.enable(glow::BLEND);
                }
                if entry.slot.is_ready() {
                    let mode = match entry.slot.kind {
                        SlotKind::Nv12 => 2,
                        SlotKind::BgraSwizzled => 1,
                        _ => 0,
                    };
                    let alpha_mode = match entry.alpha {
                        LayerAlphaMode::None => 0,
                        LayerAlphaMode::LumaVertical => 1,
                    };
                    gl.uniform_1_i32(u.background.as_ref(), i32::from(index == 0));
                    gl.uniform_1_i32(u.mode.as_ref(), mode);
                    gl.uniform_1_i32(u.alpha_mode.as_ref(), alpha_mode);
                    gl.uniform_4_f32(u.rect.as_ref(), x + spread * entry.travel * cw, y, cw, ch);
                    gl.active_texture(glow::TEXTURE0);
                    gl.bind_texture(glow::TEXTURE_2D, entry.slot.primary_tex);
                    if mode == 2 {
                        gl.active_texture(glow::TEXTURE1);
                        gl.bind_texture(glow::TEXTURE_2D, entry.slot.uv_tex);
                    }
                    gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }

                if vis_after == Some(index + 1)
                    && let Some((vis, style)) = active_vis
                {
                    let vis_travel = style
                        .travel
                        .unwrap_or_else(|| self.interpolated_travel_after(index + 1));
                    gl.enable(glow::BLEND);
                    vis.draw_with_style(gl, viewport, scale, spread * vis_travel * cw, style);
                    if index + 1 < self.layers.len() {
                        gl.use_program(Some(self.program));
                        gl.bind_vertex_array(Some(self.vao));
                        gl.uniform_1_i32(u.layer.as_ref(), 0);
                        gl.uniform_1_i32(u.uv_layer.as_ref(), 1);
                        gl.uniform_2_f32(u.viewport.as_ref(), vw, vh);
                        gl.uniform_2_f32(u.edge_fade.as_ref(), edge_x, edge_y);
                    }
                }
            }
            gl.disable(glow::BLEND);
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    pub(crate) fn destroy(mut self, gl: &glow::Context) {
        for entry in &mut self.layers {
            entry.slot.release(gl);
        }
        if self.owns_program {
            unsafe {
                gl.delete_program(self.program);
                gl.delete_vertex_array(self.vao);
            }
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
        self.draw_with_visualizer(
            gl,
            programs,
            framebuffer,
            scenes,
            parallax,
            1.0,
            None,
            None,
            spec,
            progress,
        );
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
        from_style: Option<&VisualizerStyle>,
        spec: TransitionSpec,
        progress: f32,
    ) {
        let size = self.size();
        for (idx, (scene, target)) in scenes.into_iter().zip(&self.0).enumerate() {
            let style_override = (idx == 0).then_some(from_style).flatten();
            scene.draw_with_visualizer_style(
                gl,
                Some(target.fbo),
                size,
                parallax,
                scale,
                visualizer,
                style_override,
            );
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

/// Renders a static layered scene on the CPU with matching geometry and alpha-over
/// blending, returning tightly packed RGBA8 pixels.
///
/// Unlike [`render_composite_rgba`], this never initializes a headless Mesa/EGL context,
/// preventing `llvmpipe`/`libLLVM` from being loaded into long-lived daemon processes.
pub fn render_composite_rgba_cpu(
    spec: &LayeredSceneSpec,
    size: (u32, u32),
    progress: f32,
) -> Result<Vec<u8>> {
    let (vw_u, vh_u) = size;
    if vw_u == 0 || vh_u == 0 || vw_u.max(vh_u) > 8192 {
        return Err(GfxError::InvalidFrame(
            "preview size must be 1–8192 per axis".into(),
        ));
    }
    spec.validate()?;
    if spec.has_video_layers() {
        return Err(GfxError::InvalidFrame(
            "CPU layered composite only supports static image layers".into(),
        ));
    }

    let mut base_dims: Option<(u32, u32)> = None;
    let max_travel = spec
        .images
        .iter()
        .map(|l| l.travel.abs())
        .fold(0.0_f32, f32::max);

    let mut out = vec![0u8; (vw_u as usize) * (vh_u as usize) * 4];
    let (vw, vh) = (vw_u as f32, vh_u as f32);
    let spread = 1.0 - 2.0 * progress.clamp(0.0, 1.0);

    for (index, layer) in spec.images.iter().enumerate() {
        let decoded = image::open(&layer.path)
            .map_err(|err| GfxError::ImageDecode {
                path: layer.path.display().to_string(),
                detail: err.to_string(),
            })?
            .into_rgba8();
        let (rw, rh) = decoded.dimensions();
        let logical = LayeredScene::logical_size_for(rw, rh, layer.alpha);
        let (lw, lh) = match base_dims {
            None => {
                base_dims = Some(logical);
                logical
            }
            Some(expected) => expected,
        };

        let scale_fit = match spec.fit {
            LayeredFit::Cover => {
                (vw / (lw as f32 * (1.0 - 2.0 * max_travel))).max(vh / lh as f32)
            }
            LayeredFit::Extend => (vw / lw as f32).min(vh / lh as f32),
        };
        let cw = (lw as f32 * scale_fit).max(1.0);
        let ch = (lh as f32 * scale_fit).max(1.0);
        let cw_u = cw.round().max(1.0) as u32;
        let ch_u = ch.round().max(1.0) as u32;
        let x0 = ((vw - cw) * 0.5 + spread * layer.travel * cw).round() as i64;
        let y0 = ((vh - ch) * 0.5).round() as i64;

        let scaled = imageops::resize(&decoded, cw_u, ch_u, imageops::FilterType::Triangle);
        let src_raw = scaled.as_raw();

        if index == 0 {
            for dy in 0..vh_u {
                let sy = ((dy as i64) - y0).clamp(0, ch_u as i64 - 1) as u32;
                let src_row = (sy as usize) * (cw_u as usize) * 4;
                let dst_row = (dy as usize) * (vw_u as usize) * 4;
                for dx in 0..vw_u {
                    let sx = ((dx as i64) - x0).clamp(0, cw_u as i64 - 1) as u32;
                    let si = src_row + (sx as usize) * 4;
                    let di = dst_row + (dx as usize) * 4;
                    out[di] = src_raw[si];
                    out[di + 1] = src_raw[si + 1];
                    out[di + 2] = src_raw[si + 2];
                    out[di + 3] = 255;
                }
            }
        } else {
            let y_start = y0.max(0) as u32;
            let y_end = (y0 + ch_u as i64).min(vh_u as i64).max(0) as u32;
            let x_start = x0.max(0) as u32;
            let x_end = (x0 + cw_u as i64).min(vw_u as i64).max(0) as u32;
            for dy in y_start..y_end {
                let sy = (dy as i64 - y0) as u32;
                let src_row = (sy as usize) * (cw_u as usize) * 4;
                let dst_row = (dy as usize) * (vw_u as usize) * 4;
                for dx in x_start..x_end {
                    let sx = (dx as i64 - x0) as u32;
                    let si = src_row + (sx as usize) * 4;
                    let a = u16::from(src_raw[si + 3]);
                    if a == 0 {
                        continue;
                    }
                    let di = dst_row + (dx as usize) * 4;
                    if a == 255 {
                        out[di] = src_raw[si];
                        out[di + 1] = src_raw[si + 1];
                        out[di + 2] = src_raw[si + 2];
                        out[di + 3] = 255;
                    } else {
                        let inv = 255 - a;
                        for c in 0..3 {
                            out[di + c] =
                                ((u16::from(src_raw[si + c]) * a + u16::from(out[di + c]) * inv
                                    + 127)
                                    / 255) as u8;
                        }
                        out[di + 3] = 255;
                    }
                }
            }
        }
    }

    Ok(out)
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
            images.push(LayeredImage {
                path,
                travel,
                alpha: LayerAlphaMode::None,
                is_video: false,
            });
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
                    LayeredImage {
                        path,
                        travel: 0.0,
                        alpha: LayerAlphaMode::None,
                        is_video: false,
                    },
                    LayeredImage {
                        path: overlay.clone(),
                        travel: 0.0,
                        alpha: LayerAlphaMode::None,
                        is_video: false,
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
                    alpha: LayerAlphaMode::None,
                    is_video: false,
                },
                LayeredImage {
                    path: front_path,
                    travel: 0.125,
                    alpha: LayerAlphaMode::None,
                    is_video: false,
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
                LayeredImage {
                    path: back_path,
                    travel: 0.0,
                    alpha: LayerAlphaMode::None,
                    is_video: false,
                },
                LayeredImage {
                    path: front_path,
                    travel: 0.0,
                    alpha: LayerAlphaMode::None,
                    is_video: false,
                },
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

    #[test]
    fn nv12_luma_vertical_video_layers_composite_cleanly() {
        let w = 64u32;
        let h = 32u32;
        // Layer 0: solid dark blue NV12 (BT.709 limited-range: Y=32, U=230, V=118)
        let mut bg_nv12 = vec![32u8; (w * h) as usize];
        for _ in 0..((w / 2) * (h / 2)) {
            bg_nv12.push(230);
            bg_nv12.push(118);
        }
        let bg_frame = FrameInput::from_nv12("test://bg", 1, w, h, w, w, bg_nv12).unwrap();

        // Layer 1: vertical Luma Matte (64x64 NV12 = top 64x32 bright red RGB, bottom 64x32 alpha mask)
        // Bright red BT.709 limited-range: Y=63, U=102, V=240; alpha white Y=235 in x in 24..40, black Y=16 outside
        let h2 = h * 2;
        let mut fg_y = vec![16u8; (w * h2) as usize];
        for y in 0..h {
            for x in 0..w {
                fg_y[(y * w + x) as usize] = 63; // top half RGB luma (red)
                fg_y[((y + h) * w + x) as usize] = if (24..40).contains(&x) { 235 } else { 16 };
            }
        }
        let mut fg_nv12 = fg_y;
        for row in 0..(h2 / 2) {
            for _ in 0..(w / 2) {
                if row < h / 2 {
                    fg_nv12.push(102);
                    fg_nv12.push(240);
                } else {
                    fg_nv12.push(128);
                    fg_nv12.push(128);
                }
            }
        }
        let fg_frame = FrameInput::from_nv12("test://fg", 1, w, h2, w, w, fg_nv12).unwrap();

        let spec = LayeredSceneSpec {
            images: vec![
                LayeredImage {
                    path: PathBuf::from("01-bg.mp4"),
                    travel: 0.0,
                    alpha: LayerAlphaMode::None,
                    is_video: true,
                },
                LayeredImage {
                    path: PathBuf::from("02-fg.mp4"),
                    travel: 0.125,
                    alpha: LayerAlphaMode::LumaVertical,
                    is_video: true,
                },
            ],
            fit: LayeredFit::Extend,
            visualizer: None,
        };

        let egl = EglContext::new_headless().unwrap();
        let gl = &egl.gl;
        let mut scene = LayeredScene::load_with_frames(
            gl,
            egl.is_gles,
            &spec,
            &[(0, bg_frame), (1, fg_frame)],
            false,
        )
        .unwrap();
        let target = RenderTarget::new(gl, w, h).unwrap();

        scene.draw(gl, Some(target.fbo), (w, h), 0.5);
        let sample = |x: i32, y: i32| -> [u8; 4] {
            let mut px = [0u8; 4];
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                gl.read_pixels(
                    x,
                    h as i32 - 1 - y,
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
        let side = sample(8, 16);
        let center = sample(32, 16);

        // Verify live frame update in place succeeds
        let bg_frame2 = FrameInput::from_nv12(
            "test://bg",
            2,
            w,
            h,
            w,
            w,
            vec![128u8; (w * h + w * (h / 2)) as usize],
        )
        .unwrap();
        assert!(scene.update_layer_frame(gl, 0, &bg_frame2, false).unwrap());

        target.destroy(gl);
        scene.destroy(gl);

        assert!(side[2] > 150 && side[0] < 40, "expected blue background outside matte, got {side:?}");
        assert!(center[0] > 180 && center[2] < 40, "expected red foreground inside matte, got {center:?}");
    }

    #[test]
    fn layered_transition_keeps_live_visualizer_on_both_outgoing_and_incoming_scenes() {
        use crate::visualizer::{VisualizerOrientation, VisualizerPass, VisualizerStyle};

        let dir = std::env::temp_dir().join(format!(
            "bgpicker-layered-vis-transition-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let size = (64, 32);
        let mk = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            RgbaImage::from_fn(size.0, size.1, |_, _| Rgba(rgba))
                .save(&p)
                .unwrap();
            p
        };
        let dark_bg = mk("bg.png", [10, 10, 20, 255]);
        let transparent_fg = mk("fg.png", [0, 0, 0, 0]);
        let spec = LayeredSceneSpec {
            images: vec![
                LayeredImage {
                    path: dark_bg,
                    travel: 0.0,
                    alpha: LayerAlphaMode::None,
                    is_video: false,
                },
                LayeredImage {
                    path: transparent_fg,
                    travel: 0.0,
                    alpha: LayerAlphaMode::None,
                    is_video: false,
                },
            ],
            fit: LayeredFit::Extend,
            visualizer: None,
        };

        let egl = EglContext::new_headless().unwrap();
        let gl = &egl.gl;
        let programs = ShaderPrograms::compile(gl, egl.is_gles).unwrap();
        let old_scene = LayeredScene::load(gl, egl.is_gles, &spec).unwrap();
        let new_scene = LayeredScene::load(gl, egl.is_gles, &spec).unwrap();
        let target = RenderTarget::new(gl, size.0, size.1).unwrap();
        let trans_targets = WallpaperTransitionTargets::new(gl, size).unwrap();
        let mut vis = VisualizerPass::new(gl, egl.is_gles).unwrap();

        let base_style = VisualizerStyle {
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
        let mut old_style = base_style.clone();
        old_style.set_palette(&[[0.0, 1.0, 0.0, 1.0]]); // Green outgoing
        let mut new_style = base_style;
        new_style.set_palette(&[[1.0, 0.0, 0.0, 1.0]]); // Red incoming
        vis.set_style(new_style);
        vis.upload_bars(gl, &[u16::MAX; 4]);

        let fade = TransitionSpec {
            effect: crate::math::TransitionEffect::Fade,
            ..Default::default()
        };
        let sample_center = |progress: f32| -> [u8; 4] {
            trans_targets.draw_with_visualizer(
                gl,
                &programs,
                Some(target.fbo),
                [&old_scene, &new_scene],
                0.5,
                1.0,
                Some(&vis),
                Some(&old_style),
                fade,
                progress,
            );
            let mut px = [0u8; 4];
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                gl.read_pixels(
                    32,
                    16,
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

        let at_start = sample_center(0.0);
        let at_mid = sample_center(0.5);
        let at_end = sample_center(1.0);

        vis.destroy(gl);
        trans_targets.destroy(gl);
        target.destroy(gl);
        old_scene.destroy(gl);
        new_scene.destroy(gl);
        programs.destroy(gl);
        let _ = fs::remove_dir_all(&dir);

        assert!(at_start[1] > 200 && at_start[0] < 40, "expected green outgoing visualizer at t=0, got {at_start:?}");
        assert!(at_mid[0] > 90 && at_mid[1] > 90, "expected blended red+green visualizer at t=0.5, got {at_mid:?}");
        assert!(at_end[0] > 200 && at_end[1] < 40, "expected red incoming visualizer at t=1, got {at_end:?}");
    }

    #[test]
    fn shifted_full_width_visualizer_fills_both_edges_without_gaps() {
        use crate::visualizer::{VisualizerOrientation, VisualizerPass, VisualizerStyle};

        let size = (128u32, 64u32);
        let egl = EglContext::new_headless().unwrap();
        let gl = &egl.gl;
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
        vis.set_style(style);
        vis.upload_bars(gl, &[u16::MAX; 8]);

        let check_shift = |shift: f32| -> ([u8; 4], [u8; 4]) {
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                gl.viewport(0, 0, size.0 as i32, size.1 as i32);
                gl.clear_color(0.0, 0.0, 0.0, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
                gl.enable(glow::BLEND);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            }
            vis.draw(gl, size, 1.0, shift);
            let mut left = [0u8; 4];
            let mut right = [0u8; 4];
            unsafe {
                gl.read_pixels(4, 32, 1, 1, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut left)));
                gl.read_pixels(124, 32, 1, 1, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut right)));
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            }
            (left, right)
        };

        let (l_pos, r_pos) = check_shift(48.0);
        let (l_neg, r_neg) = check_shift(-48.0);

        vis.destroy(gl);
        target.destroy(gl);

        assert!(l_pos[1] > 200 && r_pos[1] > 200, "positive shift left empty edge: L={l_pos:?} R={r_pos:?}");
        assert!(l_neg[1] > 200 && r_neg[1] > 200, "negative shift left empty edge: L={l_neg:?} R={r_neg:?}");
    }
}
