//! Global TOML configuration (`~/.config/bgpicker/config.toml`), legacy `settings.json`
//! fallback, Config-vs-State transition separation, and validation/template helpers.

use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::config::{
    normalize_parallax, normalize_transition, read_settings_json,
    resolve_transition_settings_with_rng, with_preference_lock, BgPickerConfig, ConfigError,
    ParallaxSettings, ResolvedTransition, TransitionSettings, TransitionType,
};
use crate::paths::{
    atomic_write_text, expand_user_path, BackdropParallax, BgPickerPaths, PersistedState,
};

/// Origin from which [`GlobalConfig`] was loaded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConfigSource {
    Toml(PathBuf),
    LegacyJson(PathBuf),
    #[default]
    Default,
}

impl ConfigSource {
    pub fn as_label(&self) -> String {
        match self {
            Self::Toml(p) => format!("toml: {}", p.display()),
            Self::LegacyJson(p) => format!("legacy-json: {}", p.display()),
            Self::Default => "defaults".to_string(),
        }
    }
}

/// Optional custom media directories under `[paths]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsSettings {
    pub wallpapers_dir: Option<PathBuf>,
    pub videos_dir: Option<PathBuf>,
    pub layered_dir: Option<PathBuf>,
}

/// Resolved concrete media directories with `~` / `$HOME` expanded and project defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMediaDirs {
    pub wallpapers_dir: PathBuf,
    pub videos_dir: PathBuf,
    pub layered_dir: PathBuf,
}

impl PathsSettings {
    pub fn resolve(&self, project_dir: &Path, home_dir: &Path) -> ResolvedMediaDirs {
        let resolve_one = |opt: &Option<PathBuf>, default_subdir: &str| {
            opt.as_deref()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| expand_user_path(p, home_dir))
                .unwrap_or_else(|| project_dir.join(default_subdir))
        };
        ResolvedMediaDirs {
            wallpapers_dir: resolve_one(&self.wallpapers_dir, "wallpapers"),
            videos_dir: resolve_one(&self.videos_dir, "dynamic"),
            layered_dir: resolve_one(&self.layered_dir, "layered"),
        }
    }
}

/// Dual-Kawase backdrop blur + compatibility lockscreen blur settings under `[blur]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlurSettings {
    pub passes: u32,
    pub offset: f32,
    pub saturation: f32,
    pub brightness: f32,
    pub compat_size: String,
    pub compat_sigma: f32,
}

impl Default for BlurSettings {
    fn default() -> Self {
        Self {
            passes: 3,
            offset: 1.25,
            saturation: 1.12,
            brightness: -0.04,
            compat_size: "1920x1080".to_string(),
            compat_sigma: 20.0,
        }
    }
}

impl BlurSettings {
    pub fn normalized(mut self) -> Self {
        self.passes = self.passes.clamp(1, 8);
        self.offset = clamp_f32(self.offset, 1.25, 0.1, 8.0);
        self.saturation = clamp_f32(self.saturation, 1.12, 0.0, 2.5);
        self.brightness = clamp_f32(self.brightness, -0.04, -0.5, 0.5);
        let trimmed = self.compat_size.trim().to_string();
        self.compat_size = if valid_compat_size(&trimmed) {
            trimmed
        } else {
            "1920x1080".to_string()
        };
        self.compat_sigma = clamp_f32(self.compat_sigma, 20.0, 0.0, 200.0);
        self
    }
}

/// Picker overlay geometry & interaction preferences under `[picker]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PickerSettings {
    pub carousel_mode: String,
    pub overlay_opacity: f32,
    pub corner_radius: f32,
    pub item_width: f32,
    pub item_height: f32,
    pub border_width: f32,
    pub skew_factor: f32,
    pub selected_scale: f32,
    pub base_scale: f32,
    pub expand_selected: bool,
    pub expand_multiplier: f32,
    pub enable_hold_expand: bool,
    pub hold_expand_ratio: f32,
    pub hold_delay_s: f32,
    pub page_travel: f32,
    pub wheel_threshold: f32,
}

impl Default for PickerSettings {
    fn default() -> Self {
        Self {
            carousel_mode: "wrap".to_string(),
            overlay_opacity: 0.80,
            corner_radius: 12.0,
            item_width: 300.0,
            item_height: 420.0,
            border_width: 0.0,
            skew_factor: -0.35,
            selected_scale: 1.08,
            base_scale: 0.75,
            expand_selected: false,
            expand_multiplier: 1.20,
            enable_hold_expand: true,
            hold_expand_ratio: 0.35,
            hold_delay_s: 1.5,
            page_travel: 180.0,
            wheel_threshold: 40.0,
        }
    }
}

impl PickerSettings {
    pub fn normalized(mut self) -> Self {
        self.carousel_mode = match self.carousel_mode.trim().to_ascii_lowercase().as_str() {
            "standard" | "linear" => "standard".to_string(),
            _ => "wrap".to_string(),
        };
        self.overlay_opacity = clamp_f32(self.overlay_opacity, 0.80, 0.0, 1.0);
        self.corner_radius = clamp_f32(self.corner_radius, 12.0, 0.0, 64.0);
        self.item_width = clamp_f32(self.item_width, 300.0, 100.0, 1200.0);
        self.item_height = clamp_f32(self.item_height, 420.0, 80.0, 1200.0);
        self.border_width = clamp_f32(self.border_width, 0.0, 0.0, 20.0);
        self.skew_factor = clamp_f32(self.skew_factor, -0.35, -0.8, 0.8);
        self.selected_scale = clamp_f32(self.selected_scale, 1.08, 0.5, 2.5);
        self.base_scale = clamp_f32(self.base_scale, 0.75, 0.2, 1.5);
        self.expand_multiplier = clamp_f32(self.expand_multiplier, 1.20, 1.0, 4.0);
        self.hold_expand_ratio = clamp_f32(self.hold_expand_ratio, 0.35, 0.0, 2.0);
        self.hold_delay_s = clamp_f32(self.hold_delay_s, 1.5, 0.1, 5.0);
        self.page_travel = clamp_f32(self.page_travel, 180.0, 40.0, 1000.0);
        self.wheel_threshold = clamp_f32(self.wheel_threshold, 40.0, 5.0, 500.0);
        self
    }
}

/// Hardware decode preference under `[video]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoHwAccelPref {
    #[default]
    Auto,
    CudaFirst,
    #[serde(alias = "cuda-only")]
    Cuda,
    #[serde(alias = "vaapi-only")]
    Vaapi,
    #[serde(alias = "software-only")]
    Software,
}

impl VideoHwAccelPref {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CudaFirst => "cuda-first",
            Self::Cuda => "cuda",
            Self::Vaapi => "vaapi",
            Self::Software => "software",
        }
    }
}

impl FromStr for VideoHwAccelPref {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "cuda-first" => Ok(Self::CudaFirst),
            "cuda" | "cuda-only" => Ok(Self::Cuda),
            "vaapi" | "vaapi-only" => Ok(Self::Vaapi),
            "software" | "software-only" => Ok(Self::Software),
            other => Err(format!("unknown video hw_accel: {other}")),
        }
    }
}

/// Default list of commonly translucent Wayland `app_id` patterns that should never
/// pause the wallpaper when fullscreen.
pub fn default_transparent_apps() -> Vec<String> {
    [
        "kitty",
        "alacritty",
        "foot",
        "wezterm",
        "org.wezfurlong.wezterm",
        "ghostty",
        "com.mitchellh.ghostty",
        "konsole",
        "dolphin",
        "zen",
        "zen-browser",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Video decoder tuning under `[video]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoSettings {
    pub hw_accel: VideoHwAccelPref,
    pub buffer_pool_size: u32,
    pub sw_threads: u32,
    /// Seconds to keep the isolated video worker alive after switching to static wallpaper
    /// before exiting to reclaim 100% of CUDA VRAM and FFmpeg heap (`0` = exit immediately).
    pub worker_idle_exit_secs: u64,
    /// Pause video decoding and audio visualizer while an opaque active fullscreen window covers the desktop.
    pub pause_on_fullscreen: bool,
    /// Case-insensitive `app_id` substrings treated as translucent (never pause wallpaper when fullscreen).
    pub transparent_apps: Vec<String>,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            hw_accel: VideoHwAccelPref::Auto,
            buffer_pool_size: 4,
            sw_threads: 0,
            worker_idle_exit_secs: 30,
            pause_on_fullscreen: true,
            transparent_apps: default_transparent_apps(),
        }
    }
}

impl VideoSettings {
    pub fn normalized(mut self) -> Self {
        self.buffer_pool_size = self.buffer_pool_size.clamp(3, 32);
        self.sw_threads = self.sw_threads.clamp(0, 32);
        self.worker_idle_exit_secs = self.worker_idle_exit_secs.min(3600);
        self
    }
}

/// Optional startup & backdrop defaults under `[startup]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StartupSettings {
    pub placeholder: Option<bool>,
    pub placeholder_cache: Option<bool>,
    pub backdrop_parallax: Option<bool>,
}

/// Layered wallpaper audio visualizer settings under `[visualizer]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualizerSettings {
    pub enabled: bool,
    pub after_layer: Option<usize>,
    pub bars: u32,
    pub framerate: u32,
    pub channels: String,
    pub noise_reduction: u32,
    pub autosens: bool,
    pub sensitivity: u32,
    pub lower_cutoff_freq: u32,
    pub higher_cutoff_freq: u32,
    pub orientation: String,
    pub max_height: u32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub bar_width: f32,
    pub bar_gap: f32,
    pub bar_radius: f32,
    pub idle_bar_height: f32,
    pub opacity: f32,
    pub use_cava_colors: bool,
    pub cava_config: Option<PathBuf>,
    pub colors: Vec<String>,
    pub matugen_scheme: String,
    pub matugen_prefer: String,
}

impl Default for VisualizerSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            after_layer: None,
            bars: 0,
            framerate: 60,
            channels: "mono".to_string(),
            noise_reduction: 80,
            autosens: true,
            sensitivity: 100,
            lower_cutoff_freq: 50,
            higher_cutoff_freq: 10000,
            orientation: "center".to_string(),
            max_height: 80,
            padding_x: 8.0,
            padding_y: 24.0,
            bar_width: 3.0,
            bar_gap: 5.0,
            bar_radius: 1.5,
            idle_bar_height: 2.0,
            opacity: 0.95,
            use_cava_colors: true,
            cava_config: None,
            colors: Vec::new(),
            matugen_scheme: crate::visualizer_palettes::DEFAULT_MATUGEN_SCHEME.to_string(),
            matugen_prefer: crate::visualizer_palettes::DEFAULT_MATUGEN_PREFER.to_string(),
        }
    }
}

impl VisualizerSettings {
    pub fn normalized(mut self) -> Self {
        self.after_layer = self.after_layer.map(|n| n.clamp(1, 8));
        self.bars = if self.bars == 0 {
            0
        } else {
            self.bars.clamp(4, 512)
        };
        self.framerate = self.framerate.clamp(10, 240);
        self.channels = match self.channels.trim().to_ascii_lowercase().as_str() {
            "stereo" => "stereo".to_string(),
            _ => "mono".to_string(),
        };
        self.noise_reduction = self.noise_reduction.clamp(0, 100);
        self.sensitivity = self.sensitivity.clamp(10, 500);
        self.lower_cutoff_freq = self.lower_cutoff_freq.clamp(20, 2000);
        self.higher_cutoff_freq = self
            .higher_cutoff_freq
            .clamp(self.lower_cutoff_freq + 500, 22000);
        self.orientation = match self.orientation.trim().to_ascii_lowercase().as_str() {
            "bottom" => "bottom".to_string(),
            "top" => "top".to_string(),
            _ => "center".to_string(),
        };
        self.max_height = self.max_height.clamp(10, 100);
        self.padding_x = clamp_f32(self.padding_x, 8.0, 0.0, 200.0);
        self.padding_y = clamp_f32(self.padding_y, 24.0, 0.0, 200.0);
        self.bar_width = clamp_f32(self.bar_width, 3.0, 1.0, 64.0);
        self.bar_gap = clamp_f32(self.bar_gap, 5.0, 0.0, 64.0);
        self.bar_radius = clamp_f32(self.bar_radius, 1.5, 0.0, 64.0);
        self.idle_bar_height = clamp_f32(self.idle_bar_height, 2.0, 0.0, 40.0);
        self.opacity = clamp_f32(self.opacity, 0.95, 0.0, 1.0);
        self.colors.retain(|s| parse_hex_rgba(s).is_some());
        if self.colors.len() > 8 {
            self.colors.truncate(8);
        }
        self.matugen_scheme =
            crate::visualizer_palettes::normalize_matugen_scheme(&self.matugen_scheme);
        self.matugen_prefer =
            crate::visualizer_palettes::normalize_matugen_prefer(&self.matugen_prefer);
        self
    }

    /// Resolves the effective gradient palette (up to 8 RGBA stops) using:
    /// 1. `scene_colors` (if non-empty and valid)
    /// 2. `self.colors` (if non-empty)
    /// 3. `cava_config` / `~/.config/cava/config` (if `use_cava_colors`)
    /// 4. Built-in 8-stop forest green gradient.
    pub fn resolve_palette(
        &self,
        scene_colors: Option<&[String]>,
        home_dir: &Path,
    ) -> Vec<[f32; 4]> {
        if let Some(list) = scene_colors {
            let parsed: Vec<[f32; 4]> = list
                .iter()
                .filter_map(|s| parse_hex_rgba(s))
                .take(8)
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
        if !self.colors.is_empty() {
            let parsed: Vec<[f32; 4]> = self
                .colors
                .iter()
                .filter_map(|s| parse_hex_rgba(s))
                .take(8)
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
        if self.use_cava_colors {
            let p = match self.cava_config {
                Some(ref custom) => expand_user_path(custom, home_dir),
                None => home_dir.join(".config/cava/config"),
            };
            if let Some(pal) = load_cava_palette(&p) {
                return pal;
            }
        }
        default_visualizer_palette()
    }
}

/// Parses `#RGB`, `#RRGGBB`, or `#RRGGBBAA` hex color strings into normalized `[r, g, b, a]`.
pub fn parse_hex_rgba(raw: &str) -> Option<[f32; 4]> {
    let s = raw.trim().trim_start_matches('#');
    let hex_digit = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let bytes = s.as_bytes();
    match bytes.len() {
        3 => {
            let r = hex_digit(bytes[0])? * 17;
            let g = hex_digit(bytes[1])? * 17;
            let b = hex_digit(bytes[2])? * 17;
            Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
        }
        6 | 8 => {
            let pair = |i: usize| -> Option<u8> {
                Some(hex_digit(bytes[i])? * 16 + hex_digit(bytes[i + 1])?)
            };
            let r = pair(0)?;
            let g = pair(2)?;
            let b = pair(4)?;
            let a = if bytes.len() == 8 { pair(6)? } else { 255 };
            Some([
                r as f32 / 255.0,
                g as f32 / 255.0,
                b as f32 / 255.0,
                a as f32 / 255.0,
            ])
        }
        _ => None,
    }
}

/// Loads `gradient_color_1..8` (or `foreground`) from a `cava` config file.
pub fn load_cava_palette(path: &Path) -> Option<Vec<[f32; 4]>> {
    let text = fs::read_to_string(path).ok()?;
    let mut has_sections = false;
    let mut in_color = true;
    let mut use_grad: Option<bool> = None;
    let mut fg: Option<[f32; 4]> = None;
    let mut grad: [Option<[f32; 4]>; 8] = [None; 8];

    for raw_line in text.lines() {
        let s = raw_line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        if s.starts_with('[') {
            if let Some(end) = s.find(']') {
                has_sections = true;
                in_color = s[1..end].trim().eq_ignore_ascii_case("color");
            }
            continue;
        }
        if has_sections && !in_color {
            continue;
        }
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let mut val = v.trim();
        if let Some(stripped) = val
            .strip_prefix('\'')
            .and_then(|x| x.strip_suffix('\''))
            .or_else(|| val.strip_prefix('"').and_then(|x| x.strip_suffix('"')))
        {
            val = stripped;
        } else if let Some(idx) = val.find([';', '#']) {
            if idx > 0 && val.as_bytes()[idx - 1].is_ascii_whitespace() {
                val = val[..idx].trim();
            }
        }
        val = val
            .trim()
            .trim_matches('\'')
            .trim_matches('"')
            .trim();

        if key == "gradient" {
            use_grad = Some(matches!(
                val.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ));
        } else if key == "foreground" {
            if let Some(c) = parse_hex_rgba(val) {
                fg = Some(c);
            }
        } else if let Some(rest) = key.strip_prefix("gradient_color_") {
            if let Ok(n) = rest.parse::<usize>() {
                if (1..=8).contains(&n) {
                    if let Some(c) = parse_hex_rgba(val) {
                        grad[n - 1] = Some(c);
                    }
                }
            }
        }
    }

    if use_grad != Some(false) {
        let stops: Vec<[f32; 4]> = grad.into_iter().flatten().collect();
        if !stops.is_empty() {
            return Some(stops);
        }
    }
    fg.map(|c| vec![c])
}

/// Built-in 8-stop forest green to warm pale lime palette.
pub fn default_visualizer_palette() -> Vec<[f32; 4]> {
    [
        "#2F8F1B", "#63A635", "#6AAE23", "#7CB828", "#7EAD55", "#C1F682", "#D9E77A", "#E6EDBB",
    ]
    .into_iter()
    .filter_map(parse_hex_rgba)
    .collect()
}

/// External shell hook commands under `[hooks]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksSettings {
    pub on_apply: Option<String>,
}

impl HooksSettings {
    pub fn normalized(mut self) -> Self {
        self.on_apply = self
            .on_apply
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }
}

/// Experimental mouse-X parallax tracking settings under `[parallax]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MouseParallaxSettings {
    pub follow: Option<crate::paths::ParallaxFollow>,
    pub sensitivity: f32,
    pub smooth_ms: u32,
}

impl Default for MouseParallaxSettings {
    fn default() -> Self {
        Self {
            follow: None,
            sensitivity: 1.0,
            smooth_ms: 120,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawParallaxToml {
    zoom: Option<f64>,
    column_span: Option<u32>,
    duration_ms: Option<u32>,
    mode_transition_ms: Option<u32>,
    transition_ms: Option<u32>,
    max_texture_size: Option<u32>,
    follow: Option<String>,
    mouse_sensitivity: Option<f32>,
    mouse_smooth_ms: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawTransitionToml {
    #[serde(rename = "type")]
    transition_type: Option<String>,
    duration_ms: Option<u32>,
    fps: Option<u32>,
    angle: Option<f64>,
    position: Option<Vec<f64>>,
    wave: Option<Vec<f64>>,
    random_pool: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawGlobalToml {
    paths: PathsSettings,
    parallax: RawParallaxToml,
    blur: BlurSettings,
    transition: RawTransitionToml,
    picker: PickerSettings,
    video: VideoSettings,
    visualizer: VisualizerSettings,
    startup: StartupSettings,
    hooks: HooksSettings,
}

/// Unified normalized global configuration loaded from `config.toml` (or legacy `settings.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct GlobalConfig {
    pub source: ConfigSource,
    pub paths: PathsSettings,
    pub parallax: ParallaxSettings,
    pub mouse_parallax: MouseParallaxSettings,
    pub blur: BlurSettings,
    pub transition: TransitionSettings,
    pub configured_transition_type: Option<TransitionType>,
    pub random_pool: Vec<TransitionType>,
    pub picker: PickerSettings,
    pub video: VideoSettings,
    pub visualizer: VisualizerSettings,
    pub startup: StartupSettings,
    pub hooks: HooksSettings,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            source: ConfigSource::Default,
            paths: PathsSettings::default(),
            parallax: ParallaxSettings::default(),
            mouse_parallax: MouseParallaxSettings::default(),
            blur: BlurSettings::default(),
            transition: TransitionSettings::default(),
            configured_transition_type: None,
            random_pool: TransitionType::CONCRETE_EFFECTS.to_vec(),
            picker: PickerSettings::default(),
            video: VideoSettings::default(),
            visualizer: VisualizerSettings::default(),
            startup: StartupSettings::default(),
            hooks: HooksSettings::default(),
        }
    }
}

impl GlobalConfig {
    /// Parses a TOML configuration string and normalizes/clamps all fields.
    pub fn from_toml_str(text: &str, source_path: Option<PathBuf>) -> Result<Self, ConfigError> {
        let raw: RawGlobalToml = toml::from_str(text)?;
        let defaults_p = ParallaxSettings::default();
        let parallax = ParallaxSettings {
            zoom: clamp_f64(raw.parallax.zoom.unwrap_or(defaults_p.zoom), defaults_p.zoom, 1.0, 2.0),
            column_span: raw.parallax.column_span.unwrap_or(defaults_p.column_span).clamp(0, 100),
            duration_ms: raw.parallax.duration_ms.unwrap_or(defaults_p.duration_ms).clamp(0, 3000),
            mode_transition_ms: raw
                .parallax
                .mode_transition_ms
                .unwrap_or(defaults_p.mode_transition_ms)
                .clamp(0, 3000),
            transition_ms: raw
                .parallax
                .transition_ms
                .unwrap_or(defaults_p.transition_ms)
                .clamp(0, 3000),
            max_texture_size: raw
                .parallax
                .max_texture_size
                .unwrap_or(defaults_p.max_texture_size)
                .clamp(1024, 16384),
        };

        let mouse_parallax = MouseParallaxSettings {
            follow: raw
                .parallax
                .follow
                .as_deref()
                .and_then(|s| crate::paths::ParallaxFollow::from_str(s).ok()),
            sensitivity: clamp_f32(raw.parallax.mouse_sensitivity.unwrap_or(1.0), 1.0, 0.1, 5.0),
            smooth_ms: raw.parallax.mouse_smooth_ms.unwrap_or(120).clamp(0, 1000),
        };

        let configured_transition_type = match raw.transition.transition_type.as_deref() {
            Some(s) => Some(TransitionType::from_str(s)?),
            None => None,
        };

        let defaults_t = TransitionSettings::default();
        let duration_fallback = raw
            .parallax
            .transition_ms
            .map(|ms| ms.clamp(0, 5000))
            .unwrap_or(defaults_t.duration_ms);
        let pos = clamp_pair(raw.transition.position.as_deref(), defaults_t.position, 0.0, 1.0);
        let wave = clamp_pair(raw.transition.wave.as_deref(), defaults_t.wave, 1.0, 500.0);
        let transition = TransitionSettings {
            transition_type: configured_transition_type.unwrap_or(defaults_t.transition_type),
            duration_ms: raw.transition.duration_ms.unwrap_or(duration_fallback).clamp(0, 5000),
            fps: raw.transition.fps.unwrap_or(defaults_t.fps).clamp(1, 240),
            angle: clamp_f64(raw.transition.angle.unwrap_or(defaults_t.angle), defaults_t.angle, 0.0, 360.0),
            position: pos,
            wave,
        };

        let mut random_pool = Vec::new();
        if let Some(items) = raw.transition.random_pool {
            for item in items {
                let t = TransitionType::from_str(&item)?;
                if TransitionType::CONCRETE_EFFECTS.contains(&t) && !random_pool.contains(&t) {
                    random_pool.push(t);
                }
            }
        }
        if random_pool.is_empty() {
            random_pool = TransitionType::CONCRETE_EFFECTS.to_vec();
        }

        Ok(Self {
            source: source_path.map(ConfigSource::Toml).unwrap_or(ConfigSource::Default),
            paths: raw.paths,
            parallax,
            mouse_parallax,
            blur: raw.blur.normalized(),
            transition,
            configured_transition_type,
            random_pool,
            picker: raw.picker.normalized(),
            video: raw.video.normalized(),
            visualizer: raw.visualizer.normalized(),
            startup: raw.startup,
            hooks: raw.hooks.normalized(),
        })
    }

    /// Converts a legacy `settings.json` object into [`GlobalConfig`].
    pub fn from_legacy_json_value(value: &Value, source_path: Option<PathBuf>) -> Self {
        let configured_transition_type = value
            .get("transition")
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("type"))
            .and_then(Value::as_str)
            .and_then(|s| TransitionType::from_str(s).ok());
        Self {
            source: source_path
                .map(ConfigSource::LegacyJson)
                .unwrap_or(ConfigSource::Default),
            paths: PathsSettings::default(),
            parallax: normalize_parallax(value),
            mouse_parallax: MouseParallaxSettings::default(),
            blur: BlurSettings::default(),
            transition: normalize_transition(value),
            configured_transition_type,
            random_pool: TransitionType::CONCRETE_EFFECTS.to_vec(),
            picker: PickerSettings::default(),
            video: VideoSettings::default(),
            visualizer: VisualizerSettings::default(),
            startup: StartupSettings::default(),
            hooks: HooksSettings::default(),
        }
    }

    /// Loads `config.toml` if present, otherwise falls back to legacy `settings.json`,
    /// otherwise returns defaults.
    pub fn load_from_paths(paths: &BgPickerPaths) -> Result<Self, ConfigError> {
        let toml_path = paths.config_file();
        match fs::read_to_string(&toml_path) {
            Ok(text) => return Self::from_toml_str(&text, Some(toml_path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(ConfigError::Io(err)),
        }

        let json_path = paths.settings_file();
        if json_path.is_file() {
            let value = read_settings_json(&json_path)?;
            return Ok(Self::from_legacy_json_value(&value, Some(json_path)));
        }

        Ok(Self::default())
    }

    /// Resolves `[paths]` against `project_dir` and `paths.home_dir`.
    pub fn media_dirs(&self, paths: &BgPickerPaths, project_dir: &Path) -> ResolvedMediaDirs {
        self.paths.resolve(project_dir, &paths.home_dir)
    }

    /// Produces a [`BgPickerConfig`] applying `effective_type` (e.g. from `state/transition`).
    pub fn to_bgpicker_config(&self, effective_type: TransitionType) -> BgPickerConfig {
        let mut transition = self.transition;
        transition.transition_type = effective_type;
        BgPickerConfig {
            parallax: self.parallax,
            transition,
        }
    }

    /// Resolves a transition snapshot respecting `effective_type` and `random_pool`.
    pub fn resolve_transition_with_rng<R: Rng + ?Sized>(
        &self,
        effective_type: TransitionType,
        instant: bool,
        rng: &mut R,
    ) -> ResolvedTransition {
        let mut t = self.transition;
        t.transition_type = effective_type;
        resolve_transition_settings_with_rng(t, &self.random_pool, instant, rng)
    }

    /// Resolves a transition snapshot using `rand::thread_rng()`.
    pub fn resolve_transition(
        &self,
        effective_type: TransitionType,
        instant: bool,
    ) -> ResolvedTransition {
        let mut rng = rand::thread_rng();
        self.resolve_transition_with_rng(effective_type, instant, &mut rng)
    }

    /// Renders a commented `config.toml` template pre-populated with this config's values.
    pub fn render_toml_template(&self) -> String {
        let wallpapers_line = match &self.paths.wallpapers_dir {
            Some(p) => format!("wallpapers_dir = {:?}", p.to_string_lossy()),
            None => "# wallpapers_dir = \"~/Pictures/Wallpapers\"".to_string(),
        };
        let videos_line = match &self.paths.videos_dir {
            Some(p) => format!("videos_dir = {:?}", p.to_string_lossy()),
            None => "# videos_dir = \"~/Videos/Wallpapers\"".to_string(),
        };
        let layered_line = match &self.paths.layered_dir {
            Some(p) => format!("layered_dir = {:?}", p.to_string_lossy()),
            None => "# layered_dir = \"~/Pictures/LayeredWallpapers\"".to_string(),
        };

        let transition_type_line = match self.configured_transition_type {
            Some(t) => format!("type = \"{}\"", t.as_str()),
            None => format!("# type = \"{}\"", self.transition.transition_type.as_str()),
        };
        let pool_items: Vec<String> = self
            .random_pool
            .iter()
            .map(|t| format!("\"{}\"", t.as_str()))
            .collect();

        let startup_placeholder_line = match self.startup.placeholder {
            Some(v) => format!("placeholder = {v}"),
            None => "# placeholder = true".to_string(),
        };
        let startup_cache_line = match self.startup.placeholder_cache {
            Some(v) => format!("placeholder_cache = {v}"),
            None => "# placeholder_cache = true".to_string(),
        };
        let startup_backdrop_line = match self.startup.backdrop_parallax {
            Some(v) => format!("backdrop_parallax = {v}"),
            None => "# backdrop_parallax = true".to_string(),
        };
        let hook_on_apply_line = match &self.hooks.on_apply {
            Some(cmd) => format!("on_apply = {:?}", cmd),
            None => "# on_apply = \"notify-send 'Wallpaper applied' \\\"$BGPICKER_MEDIA_PATH\\\"\""
                .to_string(),
        };

        format!(
            "# bgpicker global configuration (~/.config/bgpicker/config.toml)\n\
             # Daemon and CLI NEVER overwrite this file; interactive selections live in ~/.local/state/bgpicker/.\n\
             # Edits are hot-reloaded automatically via inotify.\n\
             \n\
             [paths]\n\
             {wallpapers_line}\n\
             {videos_line}\n\
             {layered_line}\n\
             \n\
             [parallax]\n\
             zoom = {:.2}\n\
             column_span = {}\n\
             duration_ms = {}\n\
             mode_transition_ms = {}\n\
             transition_ms = {}\n\
             max_texture_size = {}\n\
             \n\
             [blur]\n\
             passes = {}\n\
             offset = {:.2}\n\
             saturation = {:.2}\n\
             brightness = {:.2}\n\
             compat_size = {:?}\n\
             compat_sigma = {:.1}\n\
             \n\
             [transition]\n\
             # Supported: fade | wipe | wave | grow | outer | strips | curtain | bubble | flip | tiles | slice | card | iris | random | none\n\
             {transition_type_line}\n\
             duration_ms = {}\n\
             fps = {}\n\
             angle = {:.1}\n\
             position = [{:.3}, {:.3}]\n\
             wave = [{:.1}, {:.1}]\n\
             random_pool = [{}]\n\
             \n\
             [picker]\n\
             carousel_mode = {:?}\n\
             overlay_opacity = {:.2}\n\
             corner_radius = {:.1}\n\
             item_width = {:.1}\n\
             item_height = {:.1}\n\
             border_width = {:.1}\n\
             skew_factor = {:.2}\n\
             selected_scale = {:.2}\n\
             base_scale = {:.2}\n\
             expand_selected = {}\n\
             expand_multiplier = {:.2}\n\
             enable_hold_expand = {}\n\
             hold_expand_ratio = {:.2}\n\
             hold_delay_s = {:.2}\n\
             page_travel = {:.1}\n\
             wheel_threshold = {:.1}\n\
             \n\
             [video]\n\
             # Supported: auto | cuda-first | cuda | vaapi | software\n\
             hw_accel = {:?}\n\
             buffer_pool_size = {}\n\
             sw_threads = {}\n\
             \n\
             [startup]\n\
             {startup_placeholder_line}\n\
             {startup_cache_line}\n\
             {startup_backdrop_line}\n\
             \n\
             [hooks]\n\
             {hook_on_apply_line}\n",
            self.parallax.zoom,
            self.parallax.column_span,
            self.parallax.duration_ms,
            self.parallax.mode_transition_ms,
            self.parallax.transition_ms,
            self.parallax.max_texture_size,
            self.blur.passes,
            self.blur.offset,
            self.blur.saturation,
            self.blur.brightness,
            self.blur.compat_size,
            self.blur.compat_sigma,
            self.transition.duration_ms,
            self.transition.fps,
            self.transition.angle,
            self.transition.position[0],
            self.transition.position[1],
            self.transition.wave[0],
            self.transition.wave[1],
            pool_items.join(", "),
            self.picker.carousel_mode,
            self.picker.overlay_opacity,
            self.picker.corner_radius,
            self.picker.item_width,
            self.picker.item_height,
            self.picker.border_width,
            self.picker.skew_factor,
            self.picker.selected_scale,
            self.picker.base_scale,
            self.picker.expand_selected,
            self.picker.expand_multiplier,
            self.picker.enable_hold_expand,
            self.picker.hold_expand_ratio,
            self.picker.hold_delay_s,
            self.picker.page_travel,
            self.picker.wheel_threshold,
            self.video.hw_accel.as_str(),
            self.video.buffer_pool_size,
            self.video.sw_threads,
        )
    }

    /// Renders an uncommented effective TOML snapshot (for `bgpickerctl config dump`).
    pub fn to_effective_toml(&self, effective_type: TransitionType) -> String {
        let mut copy = self.clone();
        copy.configured_transition_type = Some(effective_type);
        copy.transition.transition_type = effective_type;
        copy.render_toml_template()
    }
}

/// Validates TOML structure and warns on unknown sections, unknown keys, or suspicious values.
pub fn check_toml_warnings(text: &str) -> Result<Vec<String>, ConfigError> {
    let val: toml::Value = toml::from_str(text)?;
    // Also validate strong types (transition names, hw_accel enum, types).
    let _ = GlobalConfig::from_toml_str(text, None)?;

    let mut warnings = Vec::new();
    let Some(root) = val.as_table() else {
        return Ok(warnings);
    };

    const SECTIONS: &[(&str, &[&str])] = &[
        ("paths", &["wallpapers_dir", "videos_dir", "layered_dir"]),
        (
            "parallax",
            &[
                "zoom",
                "column_span",
                "duration_ms",
                "mode_transition_ms",
                "transition_ms",
                "max_texture_size",
                "follow",
                "mouse_sensitivity",
                "mouse_smooth_ms",
            ],
        ),
        (
            "blur",
            &[
                "passes",
                "offset",
                "saturation",
                "brightness",
                "compat_size",
                "compat_sigma",
            ],
        ),
        (
            "transition",
            &[
                "type",
                "duration_ms",
                "fps",
                "angle",
                "position",
                "wave",
                "random_pool",
            ],
        ),
        (
            "picker",
            &[
                "carousel_mode",
                "overlay_opacity",
                "corner_radius",
                "item_width",
                "item_height",
                "border_width",
                "skew_factor",
                "selected_scale",
                "base_scale",
                "expand_selected",
                "expand_multiplier",
                "enable_hold_expand",
                "hold_expand_ratio",
                "hold_delay_s",
                "page_travel",
                "wheel_threshold",
            ],
        ),
        (
            "video",
            &[
                "hw_accel",
                "buffer_pool_size",
                "sw_threads",
                "worker_idle_exit_secs",
                "pause_on_fullscreen",
                "transparent_apps",
            ],
        ),
        (
            "visualizer",
            &[
                "enabled",
                "after_layer",
                "bars",
                "framerate",
                "channels",
                "noise_reduction",
                "autosens",
                "sensitivity",
                "lower_cutoff_freq",
                "higher_cutoff_freq",
                "orientation",
                "max_height",
                "padding_x",
                "padding_y",
                "bar_width",
                "bar_gap",
                "bar_radius",
                "idle_bar_height",
                "opacity",
                "use_cava_colors",
                "cava_config",
                "colors",
                "matugen_scheme",
                "matugen_prefer",
            ],
        ),
        (
            "startup",
            &["placeholder", "placeholder_cache", "backdrop_parallax"],
        ),
        ("hooks", &["on_apply"]),
    ];

    for (sec_name, sec_val) in root {
        let Some((_, known_keys)) = SECTIONS.iter().find(|(s, _)| s == sec_name) else {
            warnings.push(format!("unknown top-level section '[{sec_name}]'"));
            continue;
        };
        let Some(tbl) = sec_val.as_table() else {
            warnings.push(format!("section '[{sec_name}]' should be a TOML table"));
            continue;
        };
        for key in tbl.keys() {
            if !known_keys.iter().any(|k| k == key) {
                warnings.push(format!("unknown key '{key}' in '[{sec_name}]'"));
            }
        }
    }

    if let Some(blur_tbl) = root.get("blur").and_then(toml::Value::as_table) {
        if let Some(size) = blur_tbl.get("compat_size").and_then(toml::Value::as_str) {
            if !valid_compat_size(size.trim()) {
                warnings.push(format!(
                    "blur.compat_size '{size}' is not valid '<W>x<H>', falling back to '1920x1080'"
                ));
            }
        }
    }

    if let Some(tr_tbl) = root.get("transition").and_then(toml::Value::as_table) {
        if let Some(pool) = tr_tbl.get("random_pool").and_then(toml::Value::as_array) {
            for item in pool {
                if let Some(s) = item.as_str() {
                    if let Ok(t) = TransitionType::from_str(s) {
                        if !TransitionType::CONCRETE_EFFECTS.contains(&t) {
                            warnings.push(format!(
                                "transition.random_pool ignores non-concrete effect '{}'",
                                t.as_str()
                            ));
                        }
                    }
                }
            }
        }
    }

    Ok(warnings)
}

fn read_transition_state(path: &Path) -> Option<TransitionType> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    TransitionType::from_str(trimmed).ok()
}

fn read_transition_source(path: &Path) -> Option<Option<TransitionType>> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed == "unset" {
        return Some(None);
    }
    TransitionType::from_str(trimmed).ok().map(Some)
}

fn format_transition_source(source: Option<TransitionType>) -> &'static str {
    match source {
        Some(t) => t.as_str(),
        None => "unset",
    }
}

/// Computes the effective runtime [`TransitionType`] without mutating disk files.
///
/// Interactive overrides in `state/transition` take precedence unless `[transition].type`
/// in config has changed since `state/transition-source` was last recorded.
pub fn effective_transition_type(paths: &BgPickerPaths, cfg: &GlobalConfig) -> TransitionType {
    let state_t = read_transition_state(&paths.transition_state_file());
    if let Some(recorded_source) = read_transition_source(&paths.transition_source_file()) {
        if recorded_source != cfg.configured_transition_type {
            return cfg
                .configured_transition_type
                .unwrap_or_else(|| state_t.unwrap_or(cfg.transition.transition_type));
        }
        return state_t.unwrap_or(cfg.transition.transition_type);
    }
    state_t.unwrap_or(cfg.transition.transition_type)
}

/// Synchronizes `state/transition` and `state/transition-source` when `[transition].type`
/// changes in config, returning the resulting effective [`TransitionType`].
pub fn sync_runtime_transition_with_config(
    paths: &BgPickerPaths,
    cfg: &GlobalConfig,
) -> TransitionType {
    let state_path = paths.transition_state_file();
    let source_path = paths.transition_source_file();
    let state_t = read_transition_state(&state_path);
    let recorded = read_transition_source(&source_path);

    let effective = match recorded {
        Some(prev_cfg) if prev_cfg != cfg.configured_transition_type => {
            if let Some(new_cfg) = cfg.configured_transition_type {
                let _ = atomic_write_text(&state_path, new_cfg.as_str());
                new_cfg
            } else {
                state_t.unwrap_or(cfg.transition.transition_type)
            }
        }
        Some(_) => state_t.unwrap_or(cfg.transition.transition_type),
        None => state_t.unwrap_or(cfg.transition.transition_type),
    };

    if recorded != Some(cfg.configured_transition_type) {
        let _ = atomic_write_text(
            &source_path,
            format_transition_source(cfg.configured_transition_type),
        );
    }
    effective
}

/// Loads [`PersistedState`] and fills in `[startup]` config defaults where state files do not exist yet.
pub fn load_persisted_with_startup(
    paths: &BgPickerPaths,
    startup: &StartupSettings,
) -> PersistedState {
    let mut persisted = PersistedState::load(paths);
    if !paths.startup_placeholder_file().exists() {
        if let Some(v) = startup.placeholder {
            persisted.startup_placeholder = v;
        }
    }
    if !paths.placeholder_cache_file().exists() {
        if let Some(v) = startup.placeholder_cache {
            persisted.placeholder_cache = v;
        }
    }
    if !paths.backdrop_parallax_file().exists() {
        if let Some(v) = startup.backdrop_parallax {
            persisted.backdrop_parallax = if v {
                BackdropParallax::On
            } else {
                BackdropParallax::Off
            };
        }
    }
    persisted
}

/// Persists an interactive transition selection under `~/.local/state/bgpicker/transition`
/// without ever touching `~/.config/bgpicker/config.toml` or `settings.json`.
pub fn set_runtime_transition(
    paths: &BgPickerPaths,
    transition_type: TransitionType,
    configured_transition_type: Option<TransitionType>,
) -> Result<(), ConfigError> {
    with_preference_lock(&paths.switch_lock_file(), || {
        atomic_write_text(&paths.transition_state_file(), transition_type.as_str())
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        atomic_write_text(
            &paths.transition_source_file(),
            format_transition_source(configured_transition_type),
        )
        .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(())
    })
}

/// Creates `~/.config/bgpicker/config.toml` from current config (migrating `settings.json`
/// values when present). Refuses to overwrite unless `force` is `true`.
pub fn init_config_file(paths: &BgPickerPaths, force: bool) -> Result<(PathBuf, bool), ConfigError> {
    let target = paths.config_file();
    if target.exists() && !force {
        return Err(ConfigError::AlreadyExists(target));
    }
    let json_path = paths.settings_file();
    let (seed_cfg, migrated) = if json_path.is_file() {
        let val = read_settings_json(&json_path)?;
        (
            GlobalConfig::from_legacy_json_value(&val, Some(json_path)),
            true,
        )
    } else {
        (GlobalConfig::default(), false)
    };
    let rendered = seed_cfg.render_toml_template();
    atomic_write_text(&target, &rendered).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok((target, migrated))
}

fn clamp_f64(val: f64, fallback: f64, low: f64, high: f64) -> f64 {
    if val.is_finite() {
        val.clamp(low, high)
    } else {
        fallback
    }
}

fn clamp_f32(val: f32, fallback: f32, low: f32, high: f32) -> f32 {
    if val.is_finite() {
        val.clamp(low, high)
    } else {
        fallback
    }
}

fn clamp_pair(raw: Option<&[f64]>, fallback: [f64; 2], low: f64, high: f64) -> [f64; 2] {
    let Some(items) = raw else {
        return fallback;
    };
    if items.len() != 2 {
        return fallback;
    }
    [
        clamp_f64(items[0], fallback[0], low, high),
        clamp_f64(items[1], fallback[1], low, high),
    ]
}

fn valid_compat_size(raw: &str) -> bool {
    let Some((w, h)) = raw.split_once(['x', 'X']) else {
        return false;
    };
    matches!(
        (w.parse::<u32>(), h.parse::<u32>()),
        (Ok(w), Ok(h)) if w > 0 && h > 0
    )
}
