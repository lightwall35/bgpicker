//! Unified per-wallpaper audio visualizer palette storage and Matugen color extractor.
//!
//! All per-wallpaper dedicated visualizer gradients live in a single user-editable TOML file
//! (`~/.config/bgpicker/visualizer-palettes.toml`). For any wallpaper missing an entry,
//! Matugen runs at most once, persists the extracted 8-stop gradient, and never overwrites
//! manual user edits.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::global_config::{parse_hex_rgba, ResolvedMediaDirs};
use crate::paths::atomic_write_text;

pub const DEFAULT_MATUGEN_SCHEME: &str = "scheme-tonal-spot";
pub const DEFAULT_MATUGEN_PREFER: &str = "default";

const PALETTES_FILE_HEADER: &str = "\
# BgPicker per-wallpaper audio visualizer palettes (~/.config/bgpicker/visualizer-palettes.toml)
# Auto-generated once per wallpaper via Matugen; edit any entry freely.
# Edits hot-reload automatically via inotify and are NEVER overwritten.
# Delete an entry (or run `bgpickerctl visualizer palette refresh`) to regenerate it.

[palettes]
";

/// Logical media category for generating human-readable, collision-free palette keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteMediaKind {
    Static,
    Video,
    Layered,
}

impl PaletteMediaKind {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Video => "video",
            Self::Layered => "layered",
        }
    }
}

/// Computes a stable, readable key for a wallpaper inside `visualizer-palettes.toml`.
///
/// Media inside the configured `wallpapers/`, `dynamic/`, or `layered/` directories gets
/// concise keys like `"static/foo.jpg"`, `"video/bar.mp4"`, `"layered/marisa"`. External
/// paths fall back to their canonical absolute path.
pub fn wallpaper_palette_key(
    kind: PaletteMediaKind,
    path: &Path,
    dirs: &ResolvedMediaDirs,
) -> String {
    let base = match kind {
        PaletteMediaKind::Static => &dirs.wallpapers_dir,
        PaletteMediaKind::Video => &dirs.videos_dir,
        PaletteMediaKind::Layered => &dirs.layered_dir,
    };

    let canon_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let canon_base = fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());

    let rel = canon_path
        .strip_prefix(&canon_base)
        .or_else(|_| path.strip_prefix(base))
        .ok()
        .filter(|p| !p.as_os_str().is_empty());

    if let Some(rel_path) = rel {
        let joined = path_to_slash_string(rel_path);
        if !joined.is_empty() {
            return format!("{}/{joined}", kind.prefix());
        }
    }
    path_to_slash_string(&canon_path)
}

fn path_to_slash_string(path: &Path) -> String {
    let mut parts = Vec::new();
    let mut is_abs = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => is_abs = true,
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_string()),
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
        }
    }
    if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

/// Normalizes a hex color string to uppercase `#RRGGBB` (or `#RRGGBBAA` if alpha < 255).
pub fn normalize_hex_color(raw: &str) -> Option<String> {
    let rgba = parse_hex_rgba(raw)?;
    let r = (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8;
    let a = (rgba[3] * 255.0).round().clamp(0.0, 255.0) as u8;
    if a == 255 {
        Some(format!("#{r:02X}{g:02X}{b:02X}"))
    } else {
        Some(format!("#{r:02X}{g:02X}{b:02X}{a:02X}"))
    }
}

/// Cleans a raw color list, preserving up to 8 valid hex stops.
pub fn sanitize_palette_colors(colors: &[String]) -> Vec<String> {
    colors
        .iter()
        .filter_map(|c| normalize_hex_color(c))
        .take(8)
        .collect()
}

/// Validates and normalizes `matugen_scheme`.
pub fn normalize_matugen_scheme(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "scheme-content" => "scheme-content",
        "scheme-expressive" => "scheme-expressive",
        "scheme-fidelity" => "scheme-fidelity",
        "scheme-fruit-salad" => "scheme-fruit-salad",
        "scheme-monochrome" => "scheme-monochrome",
        "scheme-neutral" => "scheme-neutral",
        "scheme-rainbow" => "scheme-rainbow",
        "scheme-tonal-spot" => "scheme-tonal-spot",
        "scheme-vibrant" => "scheme-vibrant",
        "scheme-smart" => "scheme-smart",
        _ => DEFAULT_MATUGEN_SCHEME,
    }
    .to_string()
}

/// Validates and normalizes `matugen_prefer`.
/// `"default"` uses Matugen's native highest-scored dominant color (`--source-color-index 0`).
pub fn normalize_matugen_prefer(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "default" | "dominant" | "auto" => "default",
        "darkness" => "darkness",
        "lightness" => "lightness",
        "saturation" => "saturation",
        "less-saturation" => "less-saturation",
        "value" => "value",
        "closest-to-fallback" => "closest-to-fallback",
        _ => DEFAULT_MATUGEN_PREFER,
    }
    .to_string()
}

#[derive(Debug, Deserialize)]
struct RawPalettesFile {
    #[serde(default)]
    palettes: BTreeMap<String, Vec<String>>,
}

/// In-memory view of `~/.config/bgpicker/visualizer-palettes.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisualizerPaletteStore {
    pub palettes: BTreeMap<String, Vec<String>>,
}

impl VisualizerPaletteStore {
    /// Loads `visualizer-palettes.toml`. Missing file returns an empty store; syntax errors
    /// return `Err` so callers never accidentally overwrite a file the user is editing.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(format!(
                    "failed to read visualizer palettes '{}': {err}",
                    path.display()
                ))
            }
        };
        Self::parse_toml(&content)
            .map_err(|e| format!("failed to parse visualizer palettes '{}': {e}", path.display()))
    }

    pub fn parse_toml(content: &str) -> Result<Self, String> {
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        let parsed: toml::Value = toml::from_str(content).map_err(|e| e.to_string())?;
        let mut palettes = BTreeMap::new();

        if let Some(tbl) = parsed.get("palettes").and_then(toml::Value::as_table) {
            for (k, v) in tbl {
                if let Some(arr) = v.as_array() {
                    let raw: Vec<String> = arr
                        .iter()
                        .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                        .collect();
                    let clean = sanitize_palette_colors(&raw);
                    if !clean.is_empty() {
                        palettes.insert(k.clone(), clean);
                    }
                }
            }
        } else if let Ok(raw_doc) = toml::from_str::<RawPalettesFile>(content) {
            for (k, raw) in raw_doc.palettes {
                let clean = sanitize_palette_colors(&raw);
                if !clean.is_empty() {
                    palettes.insert(k, clean);
                }
            }
        } else if let Some(root) = parsed.as_table() {
            // Lenient fallback if the user wrote top-level `"key" = [...]` without `[palettes]`.
            for (k, v) in root {
                if let Some(arr) = v.as_array() {
                    let raw: Vec<String> = arr
                        .iter()
                        .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                        .collect();
                    let clean = sanitize_palette_colors(&raw);
                    if !clean.is_empty() {
                        palettes.insert(k.clone(), clean);
                    }
                }
            }
        }

        Ok(Self { palettes })
    }

    pub fn get(&self, key: &str) -> Option<&[String]> {
        self.palettes.get(key).map(Vec::as_slice)
    }

    pub fn is_empty(&self) -> bool {
        self.palettes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.palettes.len()
    }

    /// Formats the store into a compact, human-editable TOML file (one line per wallpaper).
    pub fn to_toml_string(&self) -> String {
        let mut out = String::from(PALETTES_FILE_HEADER);
        for (key, colors) in &self.palettes {
            let escaped_key = escape_toml_basic_string(key);
            out.push('"');
            out.push_str(&escaped_key);
            out.push_str("\" = [");
            for (idx, color) in colors.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push('"');
                out.push_str(&escape_toml_basic_string(color));
                out.push('"');
            }
            out.push_str("]\n");
        }
        out
    }

    /// Saves the store atomically to `path`.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        atomic_write_text(path, &self.to_toml_string()).map_err(|e| e.to_string())
    }

    /// Re-reads the on-disk file first to preserve concurrent manual edits, then inserts
    /// `key -> colors` ONLY if `key` is still absent. Returns `(effective_colors, wrote_disk)`.
    pub fn insert_if_absent_and_save(
        &mut self,
        path: &Path,
        key: &str,
        colors: Vec<String>,
    ) -> Result<(Vec<String>, bool), String> {
        let clean = sanitize_palette_colors(&colors);
        if clean.is_empty() {
            return Err("refusing to save empty visualizer palette".into());
        }
        let mut latest = Self::load(path)?;
        if let Some(existing) = latest.palettes.get(key).cloned() {
            *self = latest;
            return Ok((existing, false));
        }
        latest.palettes.insert(key.to_string(), clean.clone());
        latest.save(path)?;
        *self = latest;
        Ok((clean, true))
    }

    /// Re-reads the on-disk file first to preserve all other entries, then updates `key`.
    pub fn upsert_and_save(
        &mut self,
        path: &Path,
        key: &str,
        colors: Vec<String>,
    ) -> Result<Vec<String>, String> {
        let clean = sanitize_palette_colors(&colors);
        if clean.is_empty() {
            return Err("refusing to save empty visualizer palette".into());
        }
        let mut latest = Self::load(path)?;
        latest.palettes.insert(key.to_string(), clean.clone());
        latest.save(path)?;
        *self = latest;
        Ok(clean)
    }
}

fn escape_toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Runs `matugen image --dry-run -q --json hex ...` and extracts an 8-stop gradient palette.
pub fn extract_matugen_palette(
    image_path: &Path,
    scheme: &str,
    prefer: &str,
) -> Result<Vec<String>, String> {
    if !image_path.is_file() {
        return Err(format!(
            "matugen input image not found: {}",
            image_path.display()
        ));
    }
    let bin = env::var_os("BGPICKER_MATUGEN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("matugen"));

    let scheme_norm = normalize_matugen_scheme(scheme);
    let prefer_norm = normalize_matugen_prefer(prefer);

    let mut cmd = Command::new(&bin);
    cmd.arg("image")
        .arg("--dry-run")
        .arg("-q")
        .arg("--json")
        .arg("hex")
        .arg("-t")
        .arg(&scheme_norm);
    if prefer_norm == DEFAULT_MATUGEN_PREFER {
        cmd.arg("--source-color-index").arg("0");
    } else {
        cmd.arg("--prefer").arg(&prefer_norm);
    }
    let output = cmd
        .arg(image_path)
        .output()
        .map_err(|e| format!("failed to run '{}': {e}", bin.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "matugen exited with {} for '{}': {}",
            output.status,
            image_path.display(),
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_matugen_json(&stdout, &scheme_norm)
}

/// Extracts an 8-stop visualizer gradient from `matugen --json hex` stdout.
///
/// Builds a smooth, eye-friendly dark-to-bright progression that avoids overly neon
/// Material You `primary` chroma by softly blending `palettes.secondary` with
/// `palettes.primary` across tones `30..=80` (weights `0.30..=0.55`), then lifting the
/// top two highlight stops softly toward `tertiary` (`80, 90`).
pub fn parse_matugen_json(json_text: &str, scheme: &str) -> Result<Vec<String>, String> {
    let val: serde_json::Value =
        serde_json::from_str(json_text).map_err(|e| format!("invalid matugen JSON: {e}"))?;

    let mut stops: Vec<String> = Vec::with_capacity(8);
    let primary = val.get("palettes").and_then(|p| p.get("primary"));
    let secondary = val.get("palettes").and_then(|p| p.get("secondary"));
    let tertiary = val.get("palettes").and_then(|p| p.get("tertiary"));

    // 1. Six main tonal stops from deep (30) to luminous (80), softened by `secondary`.
    const MAIN_TONES: [(&str, f32); 6] = [
        ("30", 0.30),
        ("40", 0.35),
        ("50", 0.40),
        ("60", 0.45),
        ("70", 0.50),
        ("80", 0.55),
    ];
    for (tone, primary_weight) in MAIN_TONES {
        let p_hex = primary.and_then(|p| extract_color_entry(p.get(tone)));
        let s_hex = secondary.and_then(|s| extract_color_entry(s.get(tone)));
        let blended = match (s_hex, p_hex) {
            (Some(s), Some(p)) => blend_hex_colors(&s, &p, primary_weight).or(Some(p)),
            (None, Some(p)) => Some(p),
            (Some(s), None) => Some(s),
            (None, None) => None,
        };
        if let Some(hex) = blended {
            stops.push(hex);
        }
    }

    // 2. Two highlight accent stops softly anchored to `secondary[80/90]`.
    let use_scheme_colors = !scheme.eq_ignore_ascii_case(DEFAULT_MATUGEN_SCHEME);
    let mut raw_highlights: Vec<String> = Vec::with_capacity(2);
    if use_scheme_colors {
        if let Some(colors) = val.get("colors") {
            if let Some(h1) = extract_scheme_dark_color(colors, "tertiary") {
                raw_highlights.push(h1);
            }
            if let Some(h2) = extract_scheme_dark_color(colors, "tertiary_fixed") {
                raw_highlights.push(h2);
            }
        }
    }
    if raw_highlights.len() < 2 {
        if let Some(t_pal) = tertiary {
            for tone in ["80", "90"] {
                if raw_highlights.len() >= 2 {
                    break;
                }
                if let Some(hex) = extract_color_entry(t_pal.get(tone)) {
                    if !raw_highlights.contains(&hex) {
                        raw_highlights.push(hex);
                    }
                }
            }
        }
    }
    if raw_highlights.len() < 2 {
        if let Some(p_pal) = primary {
            for tone in ["90", "95"] {
                if raw_highlights.len() >= 2 {
                    break;
                }
                if let Some(hex) = extract_color_entry(p_pal.get(tone)) {
                    raw_highlights.push(hex);
                }
            }
        }
    }
    let accent_weight = if use_scheme_colors { 0.65 } else { 0.60 };
    for (idx, accent) in raw_highlights.into_iter().take(2).enumerate() {
        let base_tone = if idx == 0 { "80" } else { "90" };
        let soft = secondary
            .and_then(|s| extract_color_entry(s.get(base_tone)))
            .and_then(|base| blend_hex_colors(&base, &accent, accent_weight))
            .unwrap_or(accent);
        stops.push(soft);
    }

    // Fallback for minimal/legacy matugen JSON without `palettes`.
    if stops.len() < 2 {
        if let Some(colors) = val.get("colors") {
            for key in [
                "primary_container",
                "secondary_container",
                "source_color",
                "primary",
                "secondary",
                "primary_fixed",
                "tertiary",
                "tertiary_fixed",
            ] {
                if let Some(hex) = extract_scheme_dark_color(colors, key) {
                    if !stops.contains(&hex) {
                        stops.push(hex);
                    }
                }
            }
        }
    }

    let clean = sanitize_palette_colors(&stops);
    if clean.is_empty() {
        return Err("matugen JSON contained no usable palette colors".into());
    }
    Ok(clean)
}

fn blend_hex_colors(a: &str, b: &str, t: f32) -> Option<String> {
    let ca = parse_hex_rgba(a)?;
    let cb = parse_hex_rgba(b)?;
    let w = t.clamp(0.0, 1.0);
    let mix = |x: f32, y: f32| -> u8 { ((x * (1.0 - w) + y * w) * 255.0).round().clamp(0.0, 255.0) as u8 };
    Some(format!(
        "#{:02X}{:02X}{:02X}",
        mix(ca[0], cb[0]),
        mix(ca[1], cb[1]),
        mix(ca[2], cb[2]),
    ))
}

fn extract_color_entry(entry: Option<&serde_json::Value>) -> Option<String> {
    let v = entry?;
    if let Some(s) = v.as_str() {
        return normalize_hex_color(s);
    }
    if let Some(s) = v.get("color").and_then(serde_json::Value::as_str) {
        return normalize_hex_color(s);
    }
    None
}

fn extract_scheme_dark_color(colors: &serde_json::Value, name: &str) -> Option<String> {
    // Matugen v4 format: colors.<name>.dark.color (or colors.<name>.default.color)
    if let Some(entry) = colors.get(name) {
        if let Some(hex) = extract_color_entry(entry.get("dark"))
            .or_else(|| extract_color_entry(entry.get("default")))
            .or_else(|| extract_color_entry(Some(entry)))
        {
            return Some(hex);
        }
    }
    // Matugen v2/v3 format: colors.dark.<name>
    if let Some(dark) = colors.get("dark") {
        if let Some(hex) = extract_color_entry(dark.get(name)) {
            return Some(hex);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "bgpicker-vis-pal-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn palette_keys_are_concise_and_category_scoped() {
        let root = temp_dir("keys");
        let dirs = ResolvedMediaDirs {
            wallpapers_dir: root.join("wallpapers"),
            videos_dir: root.join("dynamic"),
            layered_dir: root.join("layered"),
        };
        fs::create_dir_all(&dirs.wallpapers_dir).unwrap();
        fs::create_dir_all(&dirs.videos_dir).unwrap();
        fs::create_dir_all(dirs.layered_dir.join("marisa")).unwrap();

        let img = dirs.wallpapers_dir.join("a.png");
        let vid = dirs.videos_dir.join("clip.mp4");
        let scene = dirs.layered_dir.join("marisa");
        fs::write(&img, b"x").unwrap();
        fs::write(&vid, b"x").unwrap();

        assert_eq!(
            wallpaper_palette_key(PaletteMediaKind::Static, &img, &dirs),
            "static/a.png"
        );
        assert_eq!(
            wallpaper_palette_key(PaletteMediaKind::Video, &vid, &dirs),
            "video/clip.mp4"
        );
        assert_eq!(
            wallpaper_palette_key(PaletteMediaKind::Layered, &scene, &dirs),
            "layered/marisa"
        );

        let external = root.join("outside.jpg");
        fs::write(&external, b"x").unwrap();
        assert_eq!(
            wallpaper_palette_key(PaletteMediaKind::Static, &external, &dirs),
            path_to_slash_string(&fs::canonicalize(&external).unwrap())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn store_roundtrips_and_never_overwrites_manual_edits() {
        let root = temp_dir("store");
        let file = root.join("visualizer-palettes.toml");
        let mut store = VisualizerPaletteStore::load(&file).unwrap();
        assert!(store.is_empty());

        let auto_colors: Vec<String> = [
            "#112233", "#223344", "#334455", "#445566", "#556677", "#667788", "#778899", "#8899aa",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (saved, wrote) = store
            .insert_if_absent_and_save(&file, "static/test \"quoted\".png", auto_colors)
            .unwrap();
        assert!(wrote);
        assert_eq!(saved[7], "#8899AA");

        // Simulate user editing the file directly on disk.
        let manual = r##"
[palettes]
"static/test \"quoted\".png" = ["#FF0000", "#00FF00"]
"##;
        fs::write(&file, manual).unwrap();

        let replacement = vec!["#0000FF".to_string()];
        let (kept, wrote_again) = store
            .insert_if_absent_and_save(&file, "static/test \"quoted\".png", replacement)
            .unwrap();
        assert!(!wrote_again);
        assert_eq!(kept, vec!["#FF0000", "#00FF00"]);

        // Explicit upsert updates only the target entry.
        let refreshed = store
            .upsert_and_save(&file, "static/test \"quoted\".png", vec!["#abcdef".into()])
            .unwrap();
        assert_eq!(refreshed, vec!["#ABCDEF"]);
        let reloaded = VisualizerPaletteStore::load(&file).unwrap();
        assert_eq!(reloaded.get("static/test \"quoted\".png"), Some(&refreshed[..]));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_matugen_v4_json_for_tonal_spot_and_fidelity() {
        let sample = r##"{
            "palettes": {
                "primary": {
                    "30": {"color": "#0d448e"},
                    "40": {"color": "#305da8"},
                    "50": {"color": "#4c76c3"},
                    "60": {"color": "#6790de"},
                    "70": {"color": "#82abfb"},
                    "80": {"color": "#adc6ff"}
                },
                "tertiary": {
                    "80": {"color": "#debcdf"},
                    "90": {"color": "#fbd7fc"}
                }
            },
            "colors": {
                "tertiary": {"dark": {"color": "#e6c26b"}},
                "tertiary_fixed": {"dark": {"color": "#ffdf96"}}
            }
        }"##;

        let tonal = parse_matugen_json(sample, "scheme-tonal-spot").unwrap();
        assert_eq!(
            tonal,
            vec![
                "#0D448E", "#305DA8", "#4C76C3", "#6790DE", "#82ABFB", "#ADC6FF", "#DEBCDF",
                "#FBD7FC"
            ]
        );

        let fidelity = parse_matugen_json(sample, "scheme-fidelity").unwrap();
        assert_eq!(
            fidelity,
            vec![
                "#0D448E", "#305DA8", "#4C76C3", "#6790DE", "#82ABFB", "#ADC6FF", "#E6C26B",
                "#FFDF96"
            ]
        );

        // When `secondary` is present, primary stops are softly desaturated toward secondary.
        let with_secondary = r##"{
            "palettes": {
                "primary": {
                    "30": {"color": "#852030"},
                    "40": {"color": "#a53845"},
                    "50": {"color": "#c5505c"},
                    "60": {"color": "#e56975"},
                    "70": {"color": "#ff8791"},
                    "80": {"color": "#ffb2b6"}
                },
                "secondary": {
                    "30": {"color": "#5d3f40"},
                    "40": {"color": "#765657"},
                    "50": {"color": "#916e70"},
                    "60": {"color": "#ad8889"},
                    "70": {"color": "#c9a2a3"},
                    "80": {"color": "#e6bdbe"},
                    "90": {"color": "#ffdada"}
                },
                "tertiary": {
                    "80": {"color": "#e7c08d"},
                    "90": {"color": "#ffddb2"}
                }
            }
        }"##;
        let soft = parse_matugen_json(with_secondary, "scheme-tonal-spot").unwrap();
        assert_eq!(
            soft,
            vec![
                "#69363B", "#864C51", "#A66268", "#C67A80", "#E4959A", "#F4B7BA", "#E7BFA1",
                "#FFDCC2"
            ]
        );
    }
}
