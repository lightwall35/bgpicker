use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use bgpicker_core::{NiriClientConfig, NiriWatcher};
use bgpicker_gfx::layered::{
    LayeredFit, LayeredImage, LayeredSceneSpec, MAX_LAYERS, MAX_TRAVEL, render_preview,
};
use bgpicker_gfx::{RenderCommand, WaylandRenderer};

const USAGE: &str =
    "Usage: bgpicker-layered [OPTIONS] <scene-directory | background overlay [overlay ...]>

In a scene directory, name the layers 01-*, 02-*, ... from back to front.
All layers must share a canvas. The background must be opaque.

  --fit cover|extend   Fill the screen (default), or keep the canvas and extend its edges
  --travel A,B,...    Signed maximum offset per layer as a fraction of canvas width
                      Default: background 0, overlays increasing to 0.018
  --output NAME       Show on one Wayland output (default: all)
  --columns N         Use N as the span for niri columns (default: 0, automatic)
  --duration MS       Focus animation time (default: 350)
  --progress P        Fixed position 0–1 (default: follow niri, or 0.5 when unavailable)
  --render FILE       Save a PNG and exit without connecting to Wayland
  --size WIDTHxHEIGHT Preview size (default: 1920x1080)
  -h, --help          Print this help

The wallpaper runs in the foreground. Stop it with Ctrl+C.";

struct Options {
    spec: LayeredSceneSpec,
    output: Option<String>,
    columns: usize,
    duration: u32,
    progress: Option<f32>,
    preview: Option<PathBuf>,
    size: (u32, u32),
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut args = args.into_iter();
    let mut paths = Vec::new();
    let mut fit = None;
    let mut travel = None;
    let mut output = None;
    let mut columns = 0;
    let mut duration = 350;
    let mut progress = None;
    let mut render = None;
    let mut size = None;

    while let Some(arg) = args.next() {
        let flag = arg.to_str().unwrap_or_default();
        let mut take = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        let mut value = || {
            take()?
                .into_string()
                .map_err(|_| format!("invalid {flag} value"))
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--" => {
                paths.extend(args.map(PathBuf::from));
                break;
            }
            "--fit" => {
                fit = Some(match value()?.as_str() {
                    "cover" => LayeredFit::Cover,
                    "extend" => LayeredFit::Extend,
                    _ => return Err("--fit expects cover or extend".into()),
                });
            }
            "--travel" => {
                let offsets = value()?
                    .split(',')
                    .map(|s| {
                        s.trim()
                            .parse::<f32>()
                            .ok()
                            .filter(|v| v.is_finite() && v.abs() <= MAX_TRAVEL)
                            .ok_or_else(|| {
                                format!("--travel needs values in -{MAX_TRAVEL}..={MAX_TRAVEL}")
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                travel = Some(offsets);
            }
            "--output" => output = Some(value()?),
            "--columns" => {
                columns = value()?
                    .parse::<usize>()
                    .ok()
                    .filter(|v| *v <= 100 && *v != 1)
                    .ok_or("--columns expects 0 (automatic) or an integer from 2 to 100")?;
            }
            "--duration" => {
                duration = value()?
                    .parse::<u32>()
                    .ok()
                    .filter(|v| *v <= 3000)
                    .ok_or("--duration expects 0–3000 milliseconds")?;
            }
            "--progress" => {
                progress = Some(
                    value()?
                        .parse::<f32>()
                        .ok()
                        .filter(|v| (0.0..=1.0).contains(v))
                        .ok_or("--progress expects a number between 0 and 1")?,
                );
            }
            "--render" => render = Some(PathBuf::from(take()?)),
            "--size" => {
                let input = value()?;
                let (w, h) = input.split_once('x').ok_or("--size expects WIDTHxHEIGHT")?;
                let dimension = |n: &str| n.parse::<u32>().ok().filter(|v| (1..=8192).contains(v));
                size = dimension(w).zip(dimension(h));
                if size.is_none() {
                    return Err("--size expects WIDTHxHEIGHT, 1–8192 each".into());
                }
            }
            _ if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    let directory_spec = if paths.len() == 1 && paths[0].is_dir() {
        let spec = LayeredSceneSpec::from_directory(&paths[0]).map_err(|e| e.to_string())?;
        paths = spec.images.iter().map(|image| image.path.clone()).collect();
        Some(spec)
    } else {
        None
    };
    if !(2..=MAX_LAYERS).contains(&paths.len()) {
        return Err(format!(
            "supply 2 to {MAX_LAYERS} layers, or a numbered scene directory"
        ));
    }
    if paths.iter().any(|path| !path.is_file()) {
        let path = paths.iter().find(|path| !path.is_file()).unwrap();
        return Err(format!("not an image file: {}", path.display()));
    }
    if size.is_some() && render.is_none() || output.is_some() && render.is_some() {
        return Err("--size is only for --render; --output is only for Wayland".into());
    }
    if let Some(path) = render.as_ref().and_then(|path| path.canonicalize().ok())
        && paths
            .iter()
            .any(|source| source.canonicalize().is_ok_and(|p| p == path))
    {
        return Err("--render cannot overwrite a source layer".into());
    }
    let fits = fit
        .or_else(|| directory_spec.as_ref().map(|spec| spec.fit))
        .unwrap_or_default();
    let offsets = travel.unwrap_or_else(|| match directory_spec {
        Some(spec) => spec.images.into_iter().map(|image| image.travel).collect(),
        None => LayeredSceneSpec::default_travel(paths.len()),
    });
    if offsets.len() != paths.len() {
        return Err("--travel must have one value per layer, including the background".into());
    }
    let images = paths
        .into_iter()
        .zip(offsets)
        .map(|(path, travel)| {
            let is_video = LayeredImage::is_video_path(&path);
            LayeredImage {
                path,
                travel,
                alpha: bgpicker_gfx::layered::LayerAlphaMode::None,
                is_video,
            }
        })
        .collect();
    Ok(Some(Options {
        spec: LayeredSceneSpec {
            images,
            fit: fits,
            visualizer: None,
        },
        output,
        columns,
        duration,
        progress,
        preview: render,
        size: size.unwrap_or((1920, 1080)),
    }))
}

fn run(options: Options) -> Result<(), String> {
    if let Some(path) = options.preview.as_deref() {
        return render_preview(
            &options.spec,
            options.size,
            options.progress.unwrap_or(0.5),
            path,
        )
        .map_err(|err| err.to_string());
    }
    let mut renderer = WaylandRenderer::connect_layered(&options.spec, options.output.clone())
        .map_err(|err| err.to_string())?;
    let handle = renderer.handle();
    let _watcher = if let Some(progress) = options.progress {
        handle
            .send(RenderCommand::SetProgress {
                output: None,
                progress,
                duration_ms: Some(0),
            })
            .map_err(|err| err.to_string())?;
        None
    } else if let Ok(config) = NiriClientConfig::from_env() {
        let handle = handle.clone();
        let mut previous = HashMap::<String, f32>::new();
        let output = options.output.clone();
        let columns = options.columns;
        let duration = options.duration;
        Some(NiriWatcher::spawn(config, move |connected, state| {
            if !connected {
                previous.clear();
                return;
            }
            for name in state
                .workspaces
                .iter()
                .filter(|ws| ws.is_active)
                .filter_map(|ws| ws.output.as_ref())
            {
                if output.as_ref().is_some_and(|selected| selected != name) {
                    continue;
                }
                let progress = state.progress(name, columns) as f32;
                let old = previous.insert(name.clone(), progress);
                if old.is_none_or(|v| (v - progress).abs() > 1e-5) {
                    let _ = handle.send(RenderCommand::SetProgress {
                        output: Some(name.clone()),
                        progress,
                        duration_ms: Some(if old.is_some() { duration } else { 0 }),
                    });
                }
            }
        }))
    } else {
        eprintln!("bgpicker-layered: NIRI_SOCKET unavailable; using centered progress");
        None
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        renderer
            .step(Some(Duration::from_millis(25)))
            .map_err(|err| err.to_string())?;
        if handle.snapshots().iter().any(|out| out.wallpaper.presented) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(match options.output {
                Some(name) => format!("no layered wallpaper reached output '{name}'"),
                None => "no layered wallpaper reached a Wayland output".into(),
            });
        }
    }
    eprintln!(
        "bgpicker-layered: {} layers, ready (Ctrl+C to stop)",
        options.spec.images.len()
    );
    renderer.run().map_err(|err| err.to_string())
}

fn main() -> ExitCode {
    match parse(std::env::args_os().skip(1)) {
        Ok(Some(options)) => match run(options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("bgpicker-layered: {err}");
                ExitCode::FAILURE
            }
        },
        Ok(None) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("bgpicker-layered: {err}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
