//! Single-pass OpenGL ES 3.0 / Desktop GL 3.3 Core audio spectrum visualizer
//! designed to be sandwiched at any depth inside [`crate::layered::LayeredScene`].

use glow::HasContext;

use crate::error::{GfxError, Result};
use crate::shaders::{SCREEN_QUAD_VERT_BODY, link_program};

pub const MAX_VISUALIZER_BARS: usize = 512;
pub const MAX_VISUALIZER_COLORS: usize = 8;

/// Vertical growth direction of the audio spectrum bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisualizerOrientation {
    #[default]
    Center = 0,
    Bottom = 1,
    Top = 2,
}

impl VisualizerOrientation {
    pub fn from_name(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bottom" => Self::Bottom,
            "top" => Self::Top,
            _ => Self::Center,
        }
    }
}

/// Complete resolved visual style for the layered audio spectrum pass.
#[derive(Debug, Clone, PartialEq)]
pub struct VisualizerStyle {
    pub enabled: bool,
    /// 1-based depth slot: `1` inserts right after `01-background` (behind `02-...`).
    pub after_layer: usize,
    /// Optional explicit horizontal parallax travel override; when `None`, interpolated
    /// automatically between the layers immediately behind and in front of `after_layer`.
    pub travel: Option<f32>,
    pub orientation: VisualizerOrientation,
    /// Peak height fraction of usable container height (`0.10..=1.0`).
    pub max_height: f32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub bar_width: f32,
    pub bar_gap: f32,
    pub bar_radius: f32,
    pub idle_bar_height: f32,
    pub opacity: f32,
    pub colors: [[f32; 4]; MAX_VISUALIZER_COLORS],
    pub color_count: usize,
}

impl Default for VisualizerStyle {
    fn default() -> Self {
        let mut colors = [[1.0, 1.0, 1.0, 1.0]; MAX_VISUALIZER_COLORS];
        let defaults = bgpicker_core::default_visualizer_palette();
        let count = defaults.len().clamp(1, MAX_VISUALIZER_COLORS);
        for (dst, src) in colors.iter_mut().zip(defaults) {
            *dst = src;
        }
        Self {
            enabled: false,
            after_layer: 1,
            travel: None,
            orientation: VisualizerOrientation::Center,
            max_height: 0.80,
            padding_x: 8.0,
            padding_y: 24.0,
            bar_width: 3.0,
            bar_gap: 5.0,
            bar_radius: 1.5,
            idle_bar_height: 2.0,
            opacity: 0.95,
            colors,
            color_count: count,
        }
    }
}

impl VisualizerStyle {
    pub fn set_palette(&mut self, palette: &[[f32; 4]]) {
        if palette.is_empty() {
            return;
        }
        let n = palette.len().min(MAX_VISUALIZER_COLORS);
        for (i, c) in palette.iter().take(n).enumerate() {
            self.colors[i] = *c;
        }
        self.color_count = n;
    }
}

const VISUALIZER_FRAG_BODY: &str = r#"
in vec2 v_uv;
out vec4 fragColor;

uniform vec2 u_viewport;
uniform float u_scale;
uniform float u_x_shift;
uniform int u_bar_count;
uniform int u_orientation;
uniform float u_max_height;
uniform vec2 u_padding;
uniform vec4 u_bar_geom; // (bar_width, bar_gap, bar_radius, idle_bar_height) in logical px
uniform float u_opacity;
uniform int u_color_count;
uniform vec4 u_colors[8];
uniform sampler2D u_bars;

float sdRoundedBox(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

vec4 sampleGradient(float t) {
    float tc = clamp(t, 0.0, 1.0);
    if (u_color_count <= 1) {
        return u_colors[0];
    }
    float scaled = tc * float(u_color_count - 1);
    int idx = int(floor(scaled));
    if (idx >= u_color_count - 1) {
        return u_colors[u_color_count - 1];
    }
    float frac = scaled - float(idx);
    return mix(u_colors[idx], u_colors[idx + 1], frac);
}

void main() {
    if (u_bar_count <= 0 || u_opacity <= 0.001) {
        discard;
    }

    vec2 px = v_uv * u_viewport;
    float s = max(u_scale, 1.0);
    vec2 pad = u_padding * s;
    float usable_w = max(u_viewport.x - 2.0 * pad.x, 1.0);
    float usable_h = max(u_viewport.y - 2.0 * pad.y, 1.0);
    float max_span = max(usable_h * u_max_height, 1.0);

    float bar_w = max(u_bar_geom.x * s, 1.0);
    float gap = max(u_bar_geom.y * s, 0.0);
    float total_w = float(u_bar_count) * bar_w + float(u_bar_count - 1) * gap;
    if (total_w > usable_w) {
        float shrink = usable_w / total_w;
        bar_w = max(bar_w * shrink, 1.0);
        gap = max(gap * shrink, 0.0);
        total_w = float(u_bar_count) * bar_w + float(u_bar_count - 1) * gap;
    }

    float pitch = max(bar_w + gap, 1.0);
    float start_x = (u_viewport.x - total_w) * 0.5 + u_x_shift;
    float rel_x = px.x - start_x;
    int idx = int(floor((rel_x + gap * 0.5) / pitch));

    // Full-width spectrums mirror-extend smoothly beyond [0, u_bar_count) when shifted
    // horizontally by layered parallax so neither screen edge ever shows an empty gap.
    bool full_width = (total_w >= usable_w - 2.0 * pitch);
    int sample_idx = idx;
    if (full_width) {
        if (px.x < pad.x || px.x > u_viewport.x - pad.x) {
            discard;
        }
        if (idx < 0 || idx >= u_bar_count) {
            if (u_bar_count > 1) {
                int period = 2 * (u_bar_count - 1);
                int m = ((idx % period) + period) % period;
                sample_idx = (m >= u_bar_count) ? (period - m) : m;
            } else {
                sample_idx = 0;
            }
        }
    } else if (idx < 0 || idx >= u_bar_count) {
        discard;
    }

    vec2 rg = texelFetch(u_bars, ivec2(sample_idx, 0), 0).rg;
    float v = clamp((rg.r * 65280.0 + rg.g * 255.0) / 65535.0, 0.0, 1.0);
    float idle_h = max(u_bar_geom.w * s, 0.0);
    float bh = clamp(max(v * max_span, idle_h), 0.0, usable_h);
    if (bh <= 0.1) {
        discard;
    }

    float y0;
    float y1;
    if (u_orientation == 1) {
        // Bottom
        y1 = u_viewport.y - pad.y;
        y0 = y1 - bh;
    } else if (u_orientation == 2) {
        // Top
        y0 = pad.y;
        y1 = pad.y + bh;
    } else {
        // Center (vertically symmetric)
        float mid = u_viewport.y * 0.5;
        y0 = mid - bh * 0.5;
        y1 = mid + bh * 0.5;
    }

    float cx = start_x + float(idx) * pitch + bar_w * 0.5;
    float cy = (y0 + y1) * 0.5;
    float hx = bar_w * 0.5;
    float hy = bh * 0.5;
    float rad = clamp(u_bar_geom.z * s, 0.0, min(hx, hy));

    float d = sdRoundedBox(px - vec2(cx, cy), vec2(hx, hy), rad);
    float cov = clamp(0.5 - d, 0.0, 1.0);
    if (cov <= 0.001) {
        discard;
    }

    float t;
    if (u_orientation == 1) {
        t = (u_viewport.y - pad.y - px.y) / max_span;
    } else if (u_orientation == 2) {
        t = (px.y - pad.y) / max_span;
    } else {
        t = abs(px.y - u_viewport.y * 0.5) / max(max_span * 0.5, 1.0);
    }

    vec4 col = sampleGradient(t);
    float a = clamp(col.a * u_opacity * cov, 0.0, 1.0);
    fragColor = vec4(col.rgb * a, a);
}
"#;

/// GPU resources and live audio bar texture for the layered spectrum pass.
pub(crate) struct VisualizerPass {
    program: glow::Program,
    vao: glow::VertexArray,
    bars_tex: glow::Texture,
    bar_count: usize,
    upload_buf: Vec<u8>,
    style: VisualizerStyle,

    u_viewport: Option<glow::UniformLocation>,
    u_scale: Option<glow::UniformLocation>,
    u_x_shift: Option<glow::UniformLocation>,
    u_bar_count: Option<glow::UniformLocation>,
    u_orientation: Option<glow::UniformLocation>,
    u_max_height: Option<glow::UniformLocation>,
    u_padding: Option<glow::UniformLocation>,
    u_bar_geom: Option<glow::UniformLocation>,
    u_opacity: Option<glow::UniformLocation>,
    u_color_count: Option<glow::UniformLocation>,
    u_colors: Option<glow::UniformLocation>,
    u_bars: Option<glow::UniformLocation>,
}

impl VisualizerPass {
    pub(crate) fn new(gl: &glow::Context, is_gles: bool) -> Result<Self> {
        let header = if is_gles {
            "#version 300 es\nprecision highp float;\nprecision highp int;\n"
        } else {
            "#version 330 core\n"
        };
        let vert = format!("{header}{SCREEN_QUAD_VERT_BODY}");
        let frag = format!("{header}{VISUALIZER_FRAG_BODY}");
        let program = link_program(gl, &vert, &frag, "layered-visualizer")?;

        unsafe {
            let vao = match gl.create_vertex_array() {
                Ok(v) => v,
                Err(detail) => {
                    gl.delete_program(program);
                    return Err(GfxError::Gl {
                        context: "visualizer create_vertex_array",
                        detail,
                    });
                }
            };
            let bars_tex = match gl.create_texture() {
                Ok(t) => t,
                Err(detail) => {
                    gl.delete_vertex_array(vao);
                    gl.delete_program(program);
                    return Err(GfxError::Gl {
                        context: "visualizer create_texture",
                        detail,
                    });
                }
            };

            gl.bind_texture(glow::TEXTURE_2D, Some(bars_tex));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::NEAREST as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::NEAREST as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            let zeros = vec![0u8; MAX_VISUALIZER_BARS * 2];
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RG8 as i32,
                MAX_VISUALIZER_BARS as i32,
                1,
                0,
                glow::RG,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&zeros)),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);

            let u_viewport = gl.get_uniform_location(program, "u_viewport");
            let u_scale = gl.get_uniform_location(program, "u_scale");
            let u_x_shift = gl.get_uniform_location(program, "u_x_shift");
            let u_bar_count = gl.get_uniform_location(program, "u_bar_count");
            let u_orientation = gl.get_uniform_location(program, "u_orientation");
            let u_max_height = gl.get_uniform_location(program, "u_max_height");
            let u_padding = gl.get_uniform_location(program, "u_padding");
            let u_bar_geom = gl.get_uniform_location(program, "u_bar_geom");
            let u_opacity = gl.get_uniform_location(program, "u_opacity");
            let u_color_count = gl.get_uniform_location(program, "u_color_count");
            let u_colors = gl.get_uniform_location(program, "u_colors");
            let u_bars = gl.get_uniform_location(program, "u_bars");

            Ok(Self {
                program,
                vao,
                bars_tex,
                bar_count: 0,
                upload_buf: Vec::with_capacity(MAX_VISUALIZER_BARS * 2),
                style: VisualizerStyle::default(),
                u_viewport,
                u_scale,
                u_x_shift,
                u_bar_count,
                u_orientation,
                u_max_height,
                u_padding,
                u_bar_geom,
                u_opacity,
                u_color_count,
                u_colors,
                u_bars,
            })
        }
    }

    #[inline]
    pub(crate) fn style(&self) -> &VisualizerStyle {
        &self.style
    }

    pub(crate) fn set_style(&mut self, style: VisualizerStyle) {
        self.style = style;
    }

    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.style.enabled
    }

    pub(crate) fn upload_bars(&mut self, gl: &glow::Context, bars: &[u16]) {
        let count = bars.len().min(MAX_VISUALIZER_BARS);
        self.bar_count = count;
        if count == 0 {
            return;
        }
        self.upload_buf.clear();
        self.upload_buf.reserve(count * 2);
        for &v in &bars[..count] {
            self.upload_buf.push((v >> 8) as u8);
            self.upload_buf.push((v & 0xff) as u8);
        }
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.bars_tex));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                count as i32,
                1,
                glow::RG,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&self.upload_buf)),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Draws the audio spectrum into the currently bound framebuffer (assumes premultiplied
    /// `GL_ONE, GL_ONE_MINUS_SRC_ALPHA` blending is enabled).
    pub(crate) fn draw(
        &self,
        gl: &glow::Context,
        viewport: (u32, u32),
        scale: f32,
        x_shift: f32,
    ) {
        self.draw_with_style(gl, viewport, scale, x_shift, &self.style);
    }

    /// Draws the live audio spectrum bars using an explicit style snapshot (e.g. for an
    /// outgoing scene during a wallpaper transition while the incoming scene uses the new style).
    pub(crate) fn draw_with_style(
        &self,
        gl: &glow::Context,
        viewport: (u32, u32),
        scale: f32,
        x_shift: f32,
        style: &VisualizerStyle,
    ) {
        if !style.enabled || self.bar_count == 0 || style.opacity <= 0.001 {
            return;
        }
        let mut flat_colors = [0.0_f32; MAX_VISUALIZER_COLORS * 4];
        for (i, c) in style.colors.iter().enumerate() {
            flat_colors[i * 4..i * 4 + 4].copy_from_slice(c);
        }

        unsafe {
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.bars_tex));

            gl.uniform_1_i32(self.u_bars.as_ref(), 0);
            gl.uniform_2_f32(
                self.u_viewport.as_ref(),
                viewport.0 as f32,
                viewport.1 as f32,
            );
            gl.uniform_1_f32(self.u_scale.as_ref(), scale.max(1.0));
            gl.uniform_1_f32(self.u_x_shift.as_ref(), x_shift);
            gl.uniform_1_i32(self.u_bar_count.as_ref(), self.bar_count as i32);
            gl.uniform_1_i32(self.u_orientation.as_ref(), style.orientation as i32);
            gl.uniform_1_f32(
                self.u_max_height.as_ref(),
                style.max_height.clamp(0.1, 1.0),
            );
            gl.uniform_2_f32(
                self.u_padding.as_ref(),
                style.padding_x,
                style.padding_y,
            );
            gl.uniform_4_f32(
                self.u_bar_geom.as_ref(),
                style.bar_width,
                style.bar_gap,
                style.bar_radius,
                style.idle_bar_height,
            );
            gl.uniform_1_f32(self.u_opacity.as_ref(), style.opacity.clamp(0.0, 1.0));
            gl.uniform_1_i32(
                self.u_color_count.as_ref(),
                style.color_count.clamp(1, MAX_VISUALIZER_COLORS) as i32,
            );
            gl.uniform_4_f32_slice(self.u_colors.as_ref(), &flat_colors);

            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    pub(crate) fn destroy(self, gl: &glow::Context) {
        unsafe {
            gl.delete_texture(self.bars_tex);
            gl.delete_vertex_array(self.vao);
            gl.delete_program(self.program);
        }
    }
}
