use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use sha2::{Digest, Sha256};

use bgpicker_core::catalog::{
    cached_startup_placeholder_path, cached_video_thumbnail_path, image_thumbnail_cache_key,
    prepare_image_thumbnail, prepare_startup_placeholder, prepare_video_thumbnail,
};
use bgpicker_core::config::BgPickerConfig;
use bgpicker_core::niri::NiriState;
use bgpicker_core::paths::{
    atomic_write_text, BackdropParallax, BgPickerPaths, EngineKind, ParallaxFollow, PersistedState,
    VideoMode, WallpaperMode,
};
use bgpicker_core::protocol::{
    BackdropAction, BackdropOverride, ClearCacheReport, DaemonStatus, EngineAction, ModeAction,
    OutputStatus, ParallaxFollowAction, Request, Response, ResponseData, VideoModeAction,
    VisualizerAction,
};
use bgpicker_core::{
    detect_niri_transparent_apps, effective_transition_type, extract_matugen_palette,
    load_persisted_with_startup, read_splash_header, retire_startup_placeholders,
    set_runtime_transition, sync_runtime_transition_with_config, wallpaper_palette_key,
    write_splash_bin_from_packed, BlurSettings, GlobalConfig, PaletteMediaKind, ResolvedMediaDirs,
    VisualizerPaletteStore,
};
pub use bgpicker_core::list_videos_sorted;
use bgpicker_gfx::layered::{
    decode_static_layers_bounded, render_composite_rgba_cpu, LayeredSceneSpec,
    SceneVisualizerOverride,
};
use bgpicker_gfx::{
    FrameInput, FrameModeTargets, LayerTargets, PixelFormat, TransitionSpec, VisualizerOrientation,
    VisualizerStyle,
};

use crate::layered::{self, Scene};
use crate::mouse::{MouseParallaxTracker, MouseTrackerConfig};
use crate::renderer::{to_gfx_kawase, to_gfx_parallax, to_gfx_transition, RendererBackend};
use crate::video::{LayeredVideoController, VideoBackend};
use crate::visualizer::{CavaStreamConfig, VisualizerFeeder};

/// Snapshot shared lock-free/read-mostly with IPC status handlers so `status`
/// never blocks behind slow media decoding.
#[derive(Debug, Clone)]
pub struct SharedStatusSnapshot {
    pub engine: EngineKind,
    pub mode: WallpaperMode,
    pub current_wallpaper: Option<PathBuf>,
    pub current_layered: Option<PathBuf>,
    pub video_mode: VideoMode,
    pub current_video: Option<PathBuf>,
    pub backdrop_parallax: bool,
    pub parallax_follow: ParallaxFollow,
    pub startup_placeholder: bool,
    pub placeholder_cache: bool,
    pub visualizer_enabled: bool,
    pub visualizer_palette: Option<String>,
    pub visualizer_layer: Option<usize>,
    pub visualizer_layer_count: Option<usize>,
    pub config: BgPickerConfig,
    pub global_config: GlobalConfig,
    pub busy: bool,
    pub niri_connected: bool,
    pub overview_open: bool,
    pub focused_output: Option<String>,
    pub last_error: Option<String>,
}

pub enum ActorMsg {
    Command {
        req: Request,
        reply: Sender<Response>,
    },
    NiriUpdate {
        connected: bool,
        state: NiriState,
    },
    SettingsChanged,
    PaletteExtracted {
        key: String,
        colors: Result<Vec<String>, String>,
        force_overwrite: bool,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct DaemonActorHandle {
    tx: Sender<ActorMsg>,
    snapshot: Arc<RwLock<SharedStatusSnapshot>>,
    paths: BgPickerPaths,
    project_dir: PathBuf,
    renderer: Arc<dyn RendererBackend>,
}

impl DaemonActorHandle {
    pub fn paths(&self) -> &BgPickerPaths {
        &self.paths
    }

    pub fn project_dir(&self) -> &Path {
        &self.project_dir
    }

    pub fn send_niri_update(&self, connected: bool, state: NiriState) {
        let _ = self.tx.send(ActorMsg::NiriUpdate { connected, state });
    }

    pub fn notify_settings_changed(&self) {
        let _ = self.tx.send(ActorMsg::SettingsChanged);
    }

    pub fn shutdown_actor(&self) {
        let _ = self.tx.send(ActorMsg::Shutdown);
    }

    /// Dispatches a client IPC [`Request`], answering read-only queries immediately
    /// and serializing state-mutating operations through the actor queue.
    pub fn dispatch(&self, req: Request) -> Response {
        match req {
            Request::Ping => Response::ok(ResponseData::Pong),
            Request::Status => Response::ok(ResponseData::Status(Box::new(self.status_snapshot()))),
            Request::ResolveTransition { instant } => {
                match GlobalConfig::load_from_paths(&self.paths) {
                    Ok(cfg) => {
                        let effective = effective_transition_type(&self.paths, &cfg);
                        let resolved = cfg.resolve_transition(effective, instant);
                        Response::ok(ResponseData::ResolvedTransition(resolved))
                    }
                    Err(err) => Response::err(err.to_string()),
                }
            }
            Request::LayeredCatalog => {
                let layered_dir = self
                    .snapshot
                    .read()
                    .expect("status snapshot lock poisoned")
                    .global_config
                    .media_dirs(&self.paths, &self.project_dir)
                    .layered_dir;
                Response::ok(ResponseData::Catalog(layered::build_catalog(
                    &layered_dir,
                    &self.paths.cache_dir,
                )))
            }
            Request::Catalog {
                image_dir,
                video_dir,
            } => {
                let dirs = self
                    .snapshot
                    .read()
                    .expect("status snapshot lock poisoned")
                    .global_config
                    .media_dirs(&self.paths, &self.project_dir);
                let img = image_dir.unwrap_or(dirs.wallpapers_dir);
                let vid = video_dir.unwrap_or(dirs.videos_dir);
                match bgpicker_core::catalog::build_bundle(&img, &vid, &self.paths.cache_dir) {
                    Ok(bundle) => Response::ok(ResponseData::Catalog(bundle)),
                    Err(err) => Response::err(err.to_string()),
                }
            }
            mutating => {
                let (reply_tx, reply_rx) = mpsc::channel();
                if self
                    .tx
                    .send(ActorMsg::Command {
                        req: mutating,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Response::err("daemon actor stopped");
                }
                reply_rx
                    .recv()
                    .unwrap_or_else(|_| Response::err("daemon actor dropped reply"))
            }
        }
    }

    pub fn status_snapshot(&self) -> DaemonStatus {
        let snap = self
            .snapshot
            .read()
            .expect("status snapshot lock poisoned")
            .clone();
        let outputs = self
            .renderer
            .snapshots()
            .into_iter()
            .map(|o| OutputStatus {
                name: o.name,
                width: o.wallpaper.logical_size.0,
                height: o.wallpaper.logical_size.1,
                scale: f64::from(o.wallpaper.scale_120) / 120.0,
                progress: f64::from(o.wallpaper.animated_progress),
                mode_blend: f64::from(o.wallpaper.mode_blend),
                transition_active: o.wallpaper.transition_active,
            })
            .collect();

        DaemonStatus {
            engine: snap.engine,
            mode: snap.mode,
            current_wallpaper: snap.current_wallpaper,
            current_layered: snap.current_layered,
            video_mode: snap.video_mode,
            current_video: snap.current_video,
            backdrop_parallax: snap.backdrop_parallax,
            parallax_follow: snap.parallax_follow,
            startup_placeholder: snap.startup_placeholder,
            placeholder_cache: snap.placeholder_cache,
            visualizer_enabled: snap.visualizer_enabled,
            visualizer_palette: snap.visualizer_palette,
            visualizer_layer: snap.visualizer_layer,
            visualizer_layer_count: snap.visualizer_layer_count,
            transition: snap.config.transition,
            parallax: snap.config.parallax,
            busy: snap.busy,
            niri_connected: snap.niri_connected,
            overview_open: snap.overview_open,
            focused_output: snap.focused_output,
            outputs,
            error: snap.last_error,
        }
    }
}

pub struct DaemonActor {
    handle: DaemonActorHandle,
    thread: Option<JoinHandle<()>>,
}

impl DaemonActor {
    pub fn spawn(
        paths: BgPickerPaths,
        project_dir: PathBuf,
        renderer: Arc<dyn RendererBackend>,
        video: Arc<dyn VideoBackend>,
    ) -> Self {
        let (global_config, config_err) = match GlobalConfig::load_from_paths(&paths) {
            Ok(cfg) => (cfg, None),
            Err(err) => {
                log::warn!("BgPicker: config load failed, falling back to defaults: {err}");
                (GlobalConfig::default(), Some(err.to_string()))
            }
        };
        let effective_t = sync_runtime_transition_with_config(&paths, &global_config);
        let config = global_config.to_bgpicker_config(effective_t);
        let persisted = load_persisted_with_startup(&paths, &global_config.startup);
        let visualizer_enabled = read_visualizer_enabled_state(&paths)
            .unwrap_or(global_config.visualizer.enabled);
        let visualizer_scene_palette = read_visualizer_scene_palette_state(&paths).unwrap_or(true);
        let parallax_follow = read_parallax_follow_state(&paths)
            .or(global_config.mouse_parallax.follow)
            .unwrap_or(ParallaxFollow::Column);
        let init_palette_label = Some(
            if visualizer_scene_palette {
                "scene"
            } else {
                "original"
            }
            .to_string(),
        );
        video.update_settings(global_config.video.clone());

        let init_snapshot = SharedStatusSnapshot {
            engine: persisted.engine,
            mode: persisted.mode,
            current_wallpaper: persisted.current_wallpaper.clone(),
            current_layered: persisted.layered_wallpaper.clone(),
            video_mode: persisted.video_mode,
            current_video: persisted.video_wallpaper.clone(),
            backdrop_parallax: persisted.backdrop_parallax.is_on(),
            parallax_follow,
            startup_placeholder: persisted.startup_placeholder,
            placeholder_cache: persisted.placeholder_cache,
            visualizer_enabled,
            visualizer_palette: init_palette_label,
            visualizer_layer: None,
            visualizer_layer_count: None,
            config,
            global_config: global_config.clone(),
            busy: false,
            niri_connected: false,
            overview_open: false,
            focused_output: None,
            last_error: config_err.clone(),
        };

        let snapshot = Arc::new(RwLock::new(init_snapshot));
        let (tx, rx) = mpsc::channel();
        let self_tx = tx.clone();

        let handle = DaemonActorHandle {
            tx,
            snapshot: Arc::clone(&snapshot),
            paths: paths.clone(),
            project_dir: project_dir.clone(),
            renderer: Arc::clone(&renderer),
        };

        let palette_store = match VisualizerPaletteStore::load(&paths.visualizer_palettes_file()) {
            Ok(store) => store,
            Err(err) => {
                log::warn!("BgPicker: {err}");
                VisualizerPaletteStore::default()
            }
        };

        let visualizer = VisualizerFeeder::new(Arc::clone(&renderer));
        let mouse_tracker = MouseParallaxTracker::new(
            Arc::clone(&renderer),
            MouseTrackerConfig {
                sensitivity: global_config.mouse_parallax.sensitivity,
                smooth_ms: global_config.mouse_parallax.smooth_ms,
            },
        );
        let layered_video = LayeredVideoController::new_with_hub(
            Arc::clone(&renderer),
            global_config.video.clone(),
            video.worker_hub(),
        );
        let transparent_apps =
            build_effective_transparent_apps(&paths, &global_config.video.transparent_apps);
        let mut runner = ActorRunner {
            self_tx,
            paths,
            project_dir,
            renderer,
            video,
            layered_video,
            visualizer,
            mouse_tracker,
            parallax_follow,
            visualizer_enabled,
            visualizer_scene_palette,
            visualizer_layer_override: None,
            active_layered_layer_count: None,
            active_layered_visualizer: None,
            active_layered_preview: None,
            palette_store,
            palette_in_flight: HashSet::new(),
            palette_failed: HashSet::new(),
            state: persisted,
            global_config,
            config,
            niri_connected: false,
            niri_state: NiriState::initial(),
            fullscreen_paused: false,
            transparent_apps,
            last_output_progress: std::collections::HashMap::new(),
            last_error: config_err,
            restored_once: false,
            startup_seed: None,
            active_static_wallpaper: None,
            snapshot,
        };

        // Sync initial settings & surface modes before any frame arrives.
        runner.sync_renderer_initial_modes();
        runner.sync_mouse_tracker();

        let thread = thread::Builder::new()
            .name("bgpicker-actor".into())
            .spawn(move || runner.run(rx))
            .expect("failed to spawn bgpicker-actor thread");

        Self {
            handle,
            thread: Some(thread),
        }
    }

    pub fn handle(&self) -> DaemonActorHandle {
        self.handle.clone()
    }

    pub fn join(mut self) {
        self.handle.shutdown_actor();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DaemonActor {
    fn drop(&mut self) {
        self.handle.shutdown_actor();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct ActorRunner {
    self_tx: Sender<ActorMsg>,
    paths: BgPickerPaths,
    project_dir: PathBuf,
    renderer: Arc<dyn RendererBackend>,
    video: Arc<dyn VideoBackend>,
    layered_video: LayeredVideoController,
    visualizer: VisualizerFeeder,
    mouse_tracker: MouseParallaxTracker,
    parallax_follow: ParallaxFollow,
    visualizer_enabled: bool,
    visualizer_scene_palette: bool,
    visualizer_layer_override: Option<usize>,
    active_layered_layer_count: Option<usize>,
    active_layered_visualizer: Option<SceneVisualizerOverride>,
    active_layered_preview: Option<PathBuf>,
    palette_store: VisualizerPaletteStore,
    palette_in_flight: HashSet<String>,
    palette_failed: HashSet<String>,
    state: PersistedState,
    global_config: GlobalConfig,
    config: BgPickerConfig,
    niri_connected: bool,
    niri_state: NiriState,
    fullscreen_paused: bool,
    transparent_apps: Vec<String>,
    last_output_progress: std::collections::HashMap<String, f32>,
    last_error: Option<String>,
    restored_once: bool,
    startup_seed: Option<StartupSeedKind>,
    active_static_wallpaper: Option<PathBuf>,
    snapshot: Arc<RwLock<SharedStatusSnapshot>>,
}

#[derive(Debug, Clone)]
struct ActivePaletteTarget {
    key: String,
    kind: PaletteMediaKind,
    media_path: PathBuf,
    preview_hint: Option<PathBuf>,
}

enum StartupSeedKind {
    Full { wallpaper: PathBuf },
    Video { seeded: bool },
    Layered { seeded: bool },
}

impl ActorRunner {
    fn media_dirs(&self) -> ResolvedMediaDirs {
        self.global_config.media_dirs(&self.paths, &self.project_dir)
    }

    fn sync_renderer_initial_modes(&self) {
        let _ = self.renderer.update_settings(
            to_gfx_parallax(self.config.parallax),
            to_gfx_kawase(&self.global_config.blur),
        );
        let (fg_parallax, bg_parallax) = match self.state.engine {
            EngineKind::Simple => (false, false),
            EngineKind::Layered => (true, self.state.backdrop_parallax.is_on()),
            EngineKind::Full => (
                self.state.mode == WallpaperMode::Parallax,
                self.state.backdrop_parallax.is_on(),
            ),
            EngineKind::Video => (
                self.state.video_mode == VideoMode::Parallax,
                self.state.backdrop_parallax.is_on(),
            ),
        };
        let _ = self
            .renderer
            .set_mode(fg_parallax, Some(0), LayerTargets::WallpaperOnly);
        let _ = self
            .renderer
            .set_mode(bg_parallax, Some(0), LayerTargets::BackdropOnly);
        let _ = self
            .renderer
            .set_overview_open(self.niri_state.overview_open);
    }

    fn publish_snapshot(&self, busy: bool) {
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = SharedStatusSnapshot {
                engine: self.state.engine,
                mode: self.state.mode,
                current_wallpaper: self.state.current_wallpaper.clone(),
                current_layered: self.state.layered_wallpaper.clone(),
                video_mode: self.state.video_mode,
                current_video: self.state.video_wallpaper.clone(),
                backdrop_parallax: self.state.backdrop_parallax.is_on(),
                parallax_follow: self.parallax_follow,
                startup_placeholder: self.state.startup_placeholder,
                placeholder_cache: self.state.placeholder_cache,
                visualizer_enabled: self.visualizer_enabled,
                visualizer_palette: Some(self.visualizer_palette_label().to_string()),
                visualizer_layer: self.effective_visualizer_layer(),
                visualizer_layer_count: self.active_layered_layer_count,
                config: self.config,
                global_config: self.global_config.clone(),
                busy,
                niri_connected: self.niri_connected,
                overview_open: self.niri_state.overview_open,
                focused_output: self.niri_state.focused_output.clone(),
                last_error: self.last_error.clone(),
            };
        }
    }

    fn run(&mut self, rx: Receiver<ActorMsg>) {
        while let Ok(msg) = rx.recv() {
            match msg {
                ActorMsg::Shutdown => {
                    self.mouse_tracker.stop();
                    self.visualizer.stop();
                    break;
                }
                ActorMsg::SettingsChanged => {
                    match self.reload_settings_inner() {
                        Ok(()) => self.last_error = None,
                        Err(err) => {
                            log::warn!("BgPicker: keeping previous config after reload error: {err}");
                            self.last_error = Some(err);
                        }
                    }
                    self.publish_snapshot(false);
                }
                ActorMsg::PaletteExtracted {
                    key,
                    colors,
                    force_overwrite,
                } => {
                    self.handle_palette_extracted(key, colors, force_overwrite);
                    self.publish_snapshot(false);
                }
                ActorMsg::NiriUpdate { connected, state } => {
                    self.handle_niri_update(connected, state);
                    self.publish_snapshot(false);
                }
                ActorMsg::Command { req, reply } => {
                    self.publish_snapshot(true);
                    let is_stop = matches!(req, Request::Stop);
                    let resp = self.handle_command(req);
                    self.last_error = resp.error.clone();
                    self.publish_snapshot(false);
                    let _ = reply.send(resp);
                    if is_stop {
                        break;
                    }
                }
            }
        }
    }

    fn handle_niri_update(&mut self, connected: bool, next: NiriState) {
        let prev_overview = self.niri_state.overview_open;
        let prev_connected = self.niri_connected;
        self.niri_connected = connected;
        self.niri_state = next;

        if self.niri_state.overview_open != prev_overview || !prev_connected {
            self.video.set_overview_open(self.niri_state.overview_open);
            let _ = self
                .renderer
                .set_overview_open(self.niri_state.overview_open);
        }

        if !connected {
            self.sync_occlusion_pause();
            return;
        }

        self.sync_occlusion_pause();

        if self.parallax_follow == ParallaxFollow::Mouse {
            return;
        }

        let mut output_names: Vec<String> = self
            .renderer
            .snapshots()
            .into_iter()
            .map(|o| o.name)
            .collect();
        for ws in &self.niri_state.workspaces {
            if let Some(ref name) = ws.output {
                if !output_names.iter().any(|n| n == name) {
                    output_names.push(name.clone());
                }
            }
        }

        let any_parallax = match self.state.engine {
            EngineKind::Simple => false,
            EngineKind::Layered => true,
            EngineKind::Full => {
                self.state.mode == WallpaperMode::Parallax || self.state.backdrop_parallax.is_on()
            }
            EngineKind::Video => {
                self.state.video_mode == VideoMode::Parallax
                    || self.state.backdrop_parallax.is_on()
            }
        };

        let col_span = self.config.parallax.column_span as usize;
        for name in output_names {
            let progress = self.niri_state.progress(&name, col_span) as f32;
            let changed = self
                .last_output_progress
                .get(&name)
                .is_none_or(|&prev| (prev - progress).abs() > 1e-5);
            if changed || !prev_connected {
                self.last_output_progress.insert(name.clone(), progress);
                let dur = if !prev_connected || !any_parallax {
                    0
                } else {
                    self.config.parallax.duration_ms
                };
                let _ = self.renderer.set_progress(Some(name), progress, Some(dur));
            }
        }
    }

    fn handle_command(&mut self, req: Request) -> Response {
        match req {
            Request::Startup => match self.cmd_startup() {
                Ok(()) => Response::ok_empty(),
                Err(e) => Response::err(e),
            },
            Request::StartupSeed { placeholder } => match self.cmd_startup_seed(placeholder) {
                Ok(status) => Response::ok(ResponseData::Message(status.into())),
                Err(e) => Response::err(e),
            },
            Request::StartupSettle => match self.cmd_startup_settle() {
                Ok(()) => Response::ok_empty(),
                Err(e) => Response::err(e),
            },
            Request::Restore => match self.cmd_restore() {
                Ok(()) => Response::ok_empty(),
                Err(e) => Response::err(e),
            },
            Request::Stop => {
                self.mouse_tracker.stop();
                self.video.stop();
                self.layered_video.stop();
                Response::ok_empty()
            }
            Request::ReloadSettings => match self.reload_settings_inner() {
                Ok(()) => Response::ok(ResponseData::TransitionSettings(self.config.transition)),
                Err(e) => Response::err(e),
            },
            Request::ApplyStatic {
                path,
                mode,
                instant,
                backdrop,
            } => match self.cmd_apply_static(&path, mode, instant, EngineKind::Full, backdrop) {
                Ok(()) => {
                    if !instant {
                        self.maybe_spawn_on_apply_hook("static");
                    }
                    Response::ok_empty()
                }
                Err(e) => Response::err(e),
            },
            Request::ApplyLayered { path, only_if_active } => {
                if only_if_active && self.state.engine != EngineKind::Layered {
                    return Response::err("layered engine is no longer active");
                }
                let layered_dir = self.media_dirs().layered_dir;
                match Scene::load_for_project(&self.project_dir, &layered_dir, &path)
                    .and_then(|scene| self.cmd_apply_layered(scene, false))
                {
                    Ok(()) => {
                        self.maybe_spawn_on_apply_hook("layered");
                        Response::ok_empty()
                    }
                    Err(e) => Response::err(e),
                }
            }
            Request::Visualizer { action } => match self.cmd_visualizer(action) {
                Ok(msg) => Response::ok(ResponseData::Message(msg)),
                Err(e) => Response::err(e),
            },
            Request::SetMode { mode, backdrop } => match self.cmd_set_mode(mode, backdrop) {
                Ok(()) => Response::ok(ResponseData::Message(self.state.mode.as_str().into())),
                Err(e) => Response::err(e),
            },
            Request::BackdropParallax { action } => match self.cmd_backdrop_parallax(action) {
                Ok(()) => Response::ok(ResponseData::Message(
                    self.state.backdrop_parallax.as_str().into(),
                )),
                Err(e) => Response::err(e),
            },
            Request::ParallaxFollow { action } => match self.cmd_parallax_follow(action) {
                Ok(()) => Response::ok(ResponseData::Message(
                    self.parallax_follow.as_str().into(),
                )),
                Err(e) => Response::err(e),
            },
            Request::StartupPlaceholder { action } => match self.cmd_startup_placeholder(action) {
                Ok(enabled) => Response::ok(ResponseData::Message(
                    if enabled { "on" } else { "off" }.into(),
                )),
                Err(e) => Response::err(e),
            },
            Request::PlaceholderCache { action } => match self.cmd_placeholder_cache(action) {
                Ok(enabled) => Response::ok(ResponseData::Message(
                    if enabled { "on" } else { "off" }.into(),
                )),
                Err(e) => Response::err(e),
            },
            Request::ApplyVideo {
                mode,
                path,
                backdrop,
            } => match self.cmd_apply_video(mode, path, false, backdrop) {
                Ok(()) => {
                    self.maybe_spawn_on_apply_hook("video");
                    Response::ok_empty()
                }
                Err(e) => Response::err(e),
            },
            Request::SetEngine { engine } => match self.cmd_set_engine(engine) {
                Ok(()) => {
                    let kind = match self.state.engine {
                        EngineKind::Video => "video",
                        EngineKind::Layered => "layered",
                        EngineKind::Full | EngineKind::Simple => "static",
                    };
                    self.maybe_spawn_on_apply_hook(kind);
                    Response::ok(ResponseData::Message(self.state.engine.as_str().into()))
                }
                Err(e) => Response::err(e),
            },
            Request::SetTransition { transition_type } => {
                match set_runtime_transition(
                    &self.paths,
                    transition_type,
                    self.global_config.configured_transition_type,
                ) {
                    Ok(()) => {
                        self.config.transition.transition_type = transition_type;
                        Response::ok(ResponseData::TransitionSettings(self.config.transition))
                    }
                    Err(e) => Response::err(e.to_string()),
                }
            }
            Request::ClearCache => match self.cmd_clear_cache() {
                Ok(report) => Response::ok(ResponseData::CacheCleared(report)),
                Err(e) => Response::err(e),
            },
            // Handled synchronously before actor queue, kept exhaustive for safety.
            Request::Ping => Response::ok(ResponseData::Pong),
            Request::Status
            | Request::ResolveTransition { .. }
            | Request::LayeredCatalog
            | Request::Catalog { .. } => Response::err("unexpected read request in actor"),
        }
    }

    fn reload_settings_inner(&mut self) -> Result<(), String> {
        let next = GlobalConfig::load_from_paths(&self.paths).map_err(|e| e.to_string())?;
        let effective_t = sync_runtime_transition_with_config(&self.paths, &next);
        let next_cfg = next.to_bgpicker_config(effective_t);
        self.renderer
            .update_settings(to_gfx_parallax(next_cfg.parallax), to_gfx_kawase(&next.blur))?;
        self.video.update_settings(next.video.clone());
        self.layered_video.update_settings(next.video.clone());
        if !self.paths.visualizer_state_file().exists() {
            self.visualizer_enabled = next.visualizer.enabled;
        }
        match VisualizerPaletteStore::load(&self.paths.visualizer_palettes_file()) {
            Ok(store) => {
                self.palette_store = store;
                self.palette_failed.clear();
            }
            Err(err) => {
                log::warn!("BgPicker: keeping previous visualizer palettes after reload error: {err}");
            }
        }
        self.transparent_apps =
            build_effective_transparent_apps(&self.paths, &next.video.transparent_apps);
        self.mouse_tracker.update_config(MouseTrackerConfig {
            sensitivity: next.mouse_parallax.sensitivity,
            smooth_ms: next.mouse_parallax.smooth_ms,
        });
        if !self.paths.parallax_follow_file().exists() {
            if let Some(cfg_follow) = next.mouse_parallax.follow {
                self.parallax_follow = cfg_follow;
            }
        }
        self.global_config = next;
        self.config = next_cfg;
        self.sync_mouse_tracker();
        self.sync_occlusion_pause();
        self.sync_visualizer();
        Ok(())
    }

    fn resolve_backdrop_target(
        &self,
        override_mode: BackdropOverride,
        sync_when_auto: bool,
        synced_parallax: bool,
    ) -> BackdropParallax {
        match override_mode {
            BackdropOverride::Auto => {
                if sync_when_auto {
                    backdrop_from_bool(synced_parallax)
                } else {
                    self.state.backdrop_parallax
                }
            }
            BackdropOverride::On => BackdropParallax::On,
            BackdropOverride::Off => BackdropParallax::Off,
            BackdropOverride::Keep => self.state.backdrop_parallax,
        }
    }

    fn apply_layer_modes(
        &self,
        fg_parallax: bool,
        bg_parallax: bool,
        fg_dur: u32,
        bg_dur: u32,
        update_fg: bool,
        update_bg: bool,
    ) -> Result<(), String> {
        if update_fg && update_bg && fg_parallax == bg_parallax && fg_dur == bg_dur {
            return self
                .renderer
                .set_mode(fg_parallax, Some(fg_dur), LayerTargets::Both);
        }
        if update_fg {
            self.renderer
                .set_mode(fg_parallax, Some(fg_dur), LayerTargets::WallpaperOnly)?;
        }
        if update_bg {
            self.renderer
                .set_mode(bg_parallax, Some(bg_dur), LayerTargets::BackdropOnly)?;
        }
        Ok(())
    }

    fn wait_and_retire_startup_placeholder(&self) {
        self.renderer
            .wait_presented(Duration::from_millis(1200));
        retire_startup_placeholders(&self.paths, &[]);
    }

    fn cmd_startup(&mut self) -> Result<(), String> {
        if self.restored_once {
            return Ok(());
        }
        self.startup_seed = None;
        self.restored_once = true;
        let res = match self.state.engine {
            EngineKind::Layered => self.restore_layered(),
            EngineKind::Video => {
                if let Err(err) = self.cmd_apply_video(None, None, true, BackdropOverride::Keep) {
                    log::warn!("BgPicker: video restore failed ({err}); falling back to static");
                    if let Some(wp) = self.state.current_wallpaper.clone() {
                        if wp.is_file() {
                            return self.cmd_apply_static(
                                &wp,
                                Some(WallpaperMode::Normal),
                                true,
                                EngineKind::Simple,
                                BackdropOverride::Keep,
                            );
                        }
                    }
                }
                Ok(())
            }
            EngineKind::Full => {
                if let Some(wp) = self.state.current_wallpaper.clone() {
                    if wp.is_file() {
                        self.cmd_apply_static(
                            &wp,
                            Some(self.state.mode),
                            true,
                            EngineKind::Full,
                            BackdropOverride::Keep,
                        )?;
                    }
                }
                Ok(())
            }
            EngineKind::Simple => {
                if let Some(wp) = self.state.current_wallpaper.clone() {
                    if wp.is_file() {
                        return self.cmd_apply_static(
                            &wp,
                            Some(WallpaperMode::Normal),
                            true,
                            EngineKind::Simple,
                            BackdropOverride::Keep,
                        );
                    }
                }
                Ok(())
            }
        };
        if res.is_ok() {
            self.wait_and_retire_startup_placeholder();
        }
        res
    }

    fn cmd_startup_seed(&mut self, placeholder: Option<PathBuf>) -> Result<&'static str, String> {
        if self.restored_once {
            return Ok("already_restored");
        }
        match self.state.engine {
            EngineKind::Full => {
                let Some(wp) = self.state.current_wallpaper.clone().filter(|p| p.is_file()) else {
                    self.startup_seed = None;
                    return Ok("unseeded");
                };
                let canonical = fs::canonicalize(&wp).map_err(|e| {
                    format!("BgPicker: failed to resolve {}: {e}", wp.display())
                })?;
                let frame = self
                    .renderer
                    .decode_image(&canonical, self.config.parallax.max_texture_size)?;
                // Present initial frame centered (`mode_blend = 0.0`) so it visually matches
                // the temporary static placeholder before smoothly gliding into parallax.
                self.renderer.apply_frame(
                    frame,
                    TransitionSpec::instant(),
                    LayerTargets::Both,
                    FrameModeTargets {
                        wallpaper_parallax: Some(false),
                        backdrop_parallax: Some(false),
                    },
                )?;
                self.active_static_wallpaper = Some(canonical.clone());
                self.startup_seed = Some(StartupSeedKind::Full {
                    wallpaper: canonical,
                });
                self.wait_and_retire_startup_placeholder();
                Ok("seeded")
            }
            EngineKind::Video => {
                let candidate = placeholder
                    .filter(|p| p.is_file())
                    .or_else(|| self.state.current_wallpaper.clone().filter(|p| p.is_file()));
                if let Some(ph) = candidate {
                    let canonical = fs::canonicalize(&ph).map_err(|e| {
                        format!("BgPicker: failed to resolve {}: {e}", ph.display())
                    })?;
                    match self
                        .renderer
                        .decode_image(&canonical, self.config.parallax.max_texture_size)
                    {
                        Ok(frame) => {
                            self.renderer.apply_frame(
                                frame,
                                TransitionSpec::instant(),
                                LayerTargets::Both,
                                FrameModeTargets {
                                    wallpaper_parallax: Some(false),
                                    backdrop_parallax: Some(false),
                                },
                            )?;
                            self.startup_seed = Some(StartupSeedKind::Video { seeded: true });
                            self.wait_and_retire_startup_placeholder();
                            return Ok("seeded");
                        }
                        Err(err) => {
                            log::warn!("BgPicker: placeholder decode failed ({err})");
                        }
                    }
                }
                self.startup_seed = Some(StartupSeedKind::Video { seeded: false });
                Ok("unseeded")
            }
            EngineKind::Layered => {
                if let Ok(scene) = self.default_layered_scene() {
                    let _ = self.renderer.set_progress(None, 0.5, Some(0));
                    if self.apply_layered_inner(scene, true, false).is_ok() {
                        self.startup_seed = Some(StartupSeedKind::Layered { seeded: true });
                        self.wait_and_retire_startup_placeholder();
                        return Ok("seeded");
                    }
                }
                self.startup_seed = Some(StartupSeedKind::Layered { seeded: false });
                Ok("unseeded")
            }
            EngineKind::Simple => {
                self.startup_seed = None;
                Ok("unseeded")
            }
        }
    }

    fn cmd_startup_settle(&mut self) -> Result<(), String> {
        let Some(seed) = self.startup_seed.take() else {
            return self.cmd_startup();
        };
        if self.restored_once {
            return Ok(());
        }
        match seed {
            StartupSeedKind::Layered { seeded } => {
                self.restored_once = true;
                if !seeded {
                    self.restore_layered()?;
                    self.wait_and_retire_startup_placeholder();
                    return Ok(());
                }
                if self.niri_connected {
                    let dur = self.config.parallax.duration_ms;
                    for (name, &progress) in &self.last_output_progress {
                        if (progress - 0.5).abs() > 1e-5 {
                            let _ = self.renderer.set_progress(
                                Some(name.clone()),
                                progress,
                                Some(dur),
                            );
                        }
                    }
                }
                if self.state.placeholder_cache {
                    if let Ok(scene) = self.default_layered_scene() {
                        let dst = self.target_splash_pixel_size();
                        let bin = self.paths.startup_splash_fg_bin_file();
                        let splash_target = (!splash_matches_size(&bin, dst.0, dst.1)).then_some(
                            SplashBinTarget {
                                bin_path: bin,
                                dst_size: dst,
                                frame: None,
                            },
                        );
                        if scene.spec.has_video_layers() {
                            spawn_placeholder_cache_update(
                                &self.paths,
                                &scene.preview,
                                false,
                                splash_target,
                            );
                        } else {
                            spawn_layered_placeholder_cache_update(
                                &self.paths,
                                scene.spec,
                                scene.preview,
                                splash_target,
                            );
                        }
                    }
                }
                retire_startup_placeholders(&self.paths, &[]);
                Ok(())
            }
            StartupSeedKind::Full { wallpaper } => {
                self.restored_once = true;
                let fg_parallax = self.state.mode == WallpaperMode::Parallax;
                let bg_parallax = self.state.backdrop_parallax.is_on();
                let dur = self.config.parallax.mode_transition_ms;
                self.apply_layer_modes(
                    fg_parallax,
                    bg_parallax,
                    dur,
                    dur,
                    fg_parallax,
                    bg_parallax,
                )?;
                spawn_compat_blur_update(&self.paths, &wallpaper, &self.global_config.blur);
                if self.state.placeholder_cache {
                    let dst = self.target_splash_pixel_size();
                    let bin = self.paths.startup_splash_fg_bin_file();
                    let splash_target = (!splash_matches_size(&bin, dst.0, dst.1)).then_some(
                        SplashBinTarget {
                            bin_path: bin,
                            dst_size: dst,
                            frame: None,
                        },
                    );
                    spawn_placeholder_cache_update(&self.paths, &wallpaper, false, splash_target);
                }
                retire_startup_placeholders(&self.paths, &[]);
                Ok(())
            }
            StartupSeedKind::Video { seeded } => {
                self.restored_once = true;
                if let Err(err) =
                    self.cmd_apply_video(None, None, !seeded, BackdropOverride::Keep)
                {
                    log::warn!("BgPicker: video restore failed ({err}); falling back to static");
                    if let Some(wp) = self.state.current_wallpaper.clone() {
                        if wp.is_file() {
                            return self.cmd_apply_static(
                                &wp,
                                Some(WallpaperMode::Normal),
                                !seeded,
                                EngineKind::Simple,
                                BackdropOverride::Keep,
                            );
                        }
                    }
                }
                if seeded {
                    retire_startup_placeholders(&self.paths, &[]);
                } else {
                    self.wait_and_retire_startup_placeholder();
                }
                Ok(())
            }
        }
    }

    fn cmd_restore(&mut self) -> Result<(), String> {
        self.restored_once = true;
        let res = match self.state.engine {
            EngineKind::Layered => self.restore_layered(),
            EngineKind::Video => {
                if self.state.current_video_available(&self.project_dir).is_some() {
                    self.cmd_apply_video(None, None, true, BackdropOverride::Keep)
                } else {
                    Ok(())
                }
            }
            EngineKind::Full => {
                if let Some(wp) = self.state.current_wallpaper.clone() {
                    if wp.is_file() {
                        self.cmd_apply_static(
                            &wp,
                            Some(self.state.mode),
                            true,
                            EngineKind::Full,
                            BackdropOverride::Keep,
                        )?;
                    }
                }
                Ok(())
            }
            EngineKind::Simple => {
                if let Some(wp) = self.state.current_wallpaper.clone() {
                    if wp.is_file() {
                        return self.cmd_apply_static(
                            &wp,
                            Some(WallpaperMode::Normal),
                            true,
                            EngineKind::Simple,
                            BackdropOverride::Keep,
                        );
                    }
                }
                Ok(())
            }
        };
        if res.is_ok() {
            self.wait_and_retire_startup_placeholder();
        }
        res
    }

    fn cmd_apply_static(
        &mut self,
        path: &Path,
        requested_mode: Option<WallpaperMode>,
        instant: bool,
        target_engine: EngineKind,
        backdrop: BackdropOverride,
    ) -> Result<(), String> {
        if !path.is_file() {
            return Err(format!(
                "BgPicker: select an existing wallpaper first: {}",
                path.display()
            ));
        }
        let canonical = fs::canonicalize(path).map_err(|e| {
            format!(
                "BgPicker: failed to resolve {}: {e}",
                path.display()
            )
        })?;

        let target_mode = match target_engine {
            EngineKind::Simple => WallpaperMode::Normal,
            EngineKind::Full => requested_mode.unwrap_or(self.state.mode),
            EngineKind::Video | EngineKind::Layered => {
                return Err("internal error: non-static engine in apply_static".into())
            }
        };

        let target_backdrop = match target_engine {
            EngineKind::Simple => self.state.backdrop_parallax,
            EngineKind::Full => self.resolve_backdrop_target(
                backdrop,
                requested_mode.is_some() || self.state.engine == EngineKind::Video,
                target_mode == WallpaperMode::Parallax,
            ),
            EngineKind::Video | EngineKind::Layered => {
                return Err("internal error: non-static engine in apply_static".into())
            }
        };

        let fg_parallax =
            target_engine == EngineKind::Full && target_mode == WallpaperMode::Parallax;
        let bg_parallax = target_engine == EngineKind::Full && target_backdrop.is_on();

        // Fast path: same static wallpaper already displayed -> skip transition & decode,
        // only blending foreground/backdrop parallax modes if they changed.
        if matches!(self.state.engine, EngineKind::Full | EngineKind::Simple)
            && self.active_static_wallpaper.as_deref() == Some(canonical.as_path())
        {
            let prev_fg_parallax =
                self.state.engine == EngineKind::Full && self.state.mode == WallpaperMode::Parallax;
            let prev_bg_parallax =
                self.state.engine == EngineKind::Full && self.state.backdrop_parallax.is_on();
            let fg_changed = fg_parallax != prev_fg_parallax;
            let bg_changed = bg_parallax != prev_bg_parallax;
            if fg_changed || bg_changed {
                let dur = self.config.parallax.mode_transition_ms;
                self.apply_layer_modes(
                    fg_parallax,
                    bg_parallax,
                    dur,
                    dur,
                    fg_changed,
                    bg_changed,
                )?;
            }
            if target_engine != self.state.engine {
                atomic_write_text(&self.paths.engine_file(), target_engine.as_str())
                    .map_err(|e| e.to_string())?;
                self.state.engine = target_engine;
            }
            if target_engine == EngineKind::Full {
                if target_mode != self.state.mode {
                    atomic_write_text(&self.paths.mode_file(), target_mode.as_str())
                        .map_err(|e| e.to_string())?;
                    self.state.mode = target_mode;
                }
                if target_backdrop != self.state.backdrop_parallax {
                    atomic_write_text(&self.paths.backdrop_parallax_file(), target_backdrop.as_str())
                        .map_err(|e| e.to_string())?;
                    self.state.backdrop_parallax = target_backdrop;
                }
            }
            return Ok(());
        }

        let frame = self
            .renderer
            .decode_image(&canonical, self.effective_max_texture_size())?;
        let splash_dst = self.target_splash_pixel_size();
        let splash_bin = self.paths.startup_splash_fg_bin_file();
        let splash_target = (self.state.placeholder_cache
            && (self.state.engine != target_engine
                || self.state.current_wallpaper.as_deref() != Some(canonical.as_path())
                || !splash_matches_size(&splash_bin, splash_dst.0, splash_dst.1)))
        .then(|| SplashBinTarget {
            bin_path: splash_bin,
            dst_size: splash_dst,
            frame: Some(frame.clone()),
        });

        let resolved = self.global_config.resolve_transition(
            self.config.transition.transition_type,
            instant || target_engine == EngineKind::Simple,
        );
        let spec = to_gfx_transition(resolved);

        // Halt any live video frame pushes BEFORE committing the static frame.
        self.video.stop();
        self.layered_video.stop();

        let modes = FrameModeTargets {
            wallpaper_parallax: Some(fg_parallax),
            backdrop_parallax: Some(bg_parallax),
        };
        self.renderer
            .apply_frame(frame, spec, LayerTargets::Both, modes)?;
        self.active_static_wallpaper = Some(canonical.clone());

        atomic_write_text(&self.paths.engine_file(), target_engine.as_str())
            .map_err(|e| e.to_string())?;
        atomic_write_text(
            &self.paths.current_wallpaper_file(),
            &canonical.to_string_lossy(),
        )
        .map_err(|e| e.to_string())?;
        if target_engine == EngineKind::Full {
            atomic_write_text(&self.paths.mode_file(), target_mode.as_str())
                .map_err(|e| e.to_string())?;
            self.state.mode = target_mode;
            if target_backdrop != self.state.backdrop_parallax {
                atomic_write_text(&self.paths.backdrop_parallax_file(), target_backdrop.as_str())
                    .map_err(|e| e.to_string())?;
                self.state.backdrop_parallax = target_backdrop;
            }
        }
        self.state.engine = target_engine;
        self.state.current_wallpaper = Some(canonical.clone());
        self.restored_once = true;
        self.active_layered_layer_count = None;
        self.active_layered_visualizer = None;
        self.active_layered_preview = None;
        if self.fullscreen_paused {
            self.video.set_paused(true);
        }
        self.sync_visualizer();

        spawn_compat_blur_update(&self.paths, &canonical, &self.global_config.blur);
        if self.state.placeholder_cache {
            spawn_placeholder_cache_update(&self.paths, &canonical, false, splash_target);
        }
        Ok(())
    }

    fn cmd_set_mode(&mut self, action: ModeAction, backdrop: BackdropOverride) -> Result<(), String> {
        if self.state.engine == EngineKind::Simple {
            return Err("BgPicker: mode changes require the full engine".into());
        }
        let target_mode = match action {
            ModeAction::Normal => WallpaperMode::Normal,
            ModeAction::Parallax => WallpaperMode::Parallax,
            ModeAction::Toggle => self.state.mode.toggled(),
        };

        let wp = self
            .state
            .current_wallpaper
            .clone()
            .filter(|p| p.is_file())
            .ok_or_else(|| "BgPicker: select an existing wallpaper first".to_string())?;

        if matches!(self.state.engine, EngineKind::Video | EngineKind::Layered) {
            return self.cmd_apply_static(&wp, Some(target_mode), false, EngineKind::Full, backdrop);
        }

        let target_backdrop = self.resolve_backdrop_target(
            backdrop,
            true,
            target_mode == WallpaperMode::Parallax,
        );
        let mode_changed = target_mode != self.state.mode;
        let backdrop_changed = target_backdrop != self.state.backdrop_parallax;
        let dur = self.config.parallax.mode_transition_ms;

        self.apply_layer_modes(
            target_mode == WallpaperMode::Parallax,
            target_backdrop.is_on(),
            dur,
            dur,
            mode_changed,
            backdrop_changed,
        )?;

        if mode_changed {
            atomic_write_text(&self.paths.mode_file(), target_mode.as_str())
                .map_err(|e| e.to_string())?;
            self.state.mode = target_mode;
        }
        if backdrop_changed {
            atomic_write_text(&self.paths.backdrop_parallax_file(), target_backdrop.as_str())
                .map_err(|e| e.to_string())?;
            self.state.backdrop_parallax = target_backdrop;
        }
        Ok(())
    }

    fn cmd_backdrop_parallax(&mut self, action: BackdropAction) -> Result<(), String> {
        let target = match action {
            BackdropAction::On => BackdropParallax::On,
            BackdropAction::Off => BackdropParallax::Off,
            BackdropAction::Toggle => self.state.backdrop_parallax.toggled(),
        };
        if target == self.state.backdrop_parallax {
            return Ok(());
        }
        if self.state.engine != EngineKind::Simple {
            self.renderer.set_mode(
                target.is_on(),
                Some(self.config.parallax.mode_transition_ms),
                LayerTargets::BackdropOnly,
            )?;
        }
        atomic_write_text(&self.paths.backdrop_parallax_file(), target.as_str())
            .map_err(|e| e.to_string())?;
        self.state.backdrop_parallax = target;
        Ok(())
    }

    fn cmd_startup_placeholder(&mut self, action: BackdropAction) -> Result<bool, String> {
        let target = match action {
            BackdropAction::On => true,
            BackdropAction::Off => false,
            BackdropAction::Toggle => !self.state.startup_placeholder,
        };
        if target != self.state.startup_placeholder {
            atomic_write_text(
                &self.paths.startup_placeholder_file(),
                if target { "on" } else { "off" },
            )
            .map_err(|e| e.to_string())?;
            self.state.startup_placeholder = target;
        }
        Ok(target)
    }

    fn cmd_placeholder_cache(&mut self, action: BackdropAction) -> Result<bool, String> {
        let target = match action {
            BackdropAction::On => true,
            BackdropAction::Off => false,
            BackdropAction::Toggle => !self.state.placeholder_cache,
        };
        if target != self.state.placeholder_cache {
            atomic_write_text(
                &self.paths.placeholder_cache_file(),
                if target { "on" } else { "off" },
            )
            .map_err(|e| e.to_string())?;
            self.state.placeholder_cache = target;
        }
        if target {
            let active_is_video = self.state.engine == EngineKind::Video;
            let dst = self.target_splash_pixel_size();
            let bin = self.paths.startup_splash_fg_bin_file();
            if let Some(ref wp) = self.state.current_wallpaper {
                if wp.is_file() {
                    let splash = (!active_is_video).then(|| SplashBinTarget {
                        bin_path: bin.clone(),
                        dst_size: dst,
                        frame: None,
                    });
                    spawn_placeholder_cache_update(&self.paths, wp, false, splash);
                }
            }
            let videos_dir = self.media_dirs().videos_dir;
            if let Some(vid) = self.state.current_video_available(&videos_dir) {
                let splash = active_is_video.then_some(SplashBinTarget {
                    bin_path: bin,
                    dst_size: dst,
                    frame: None,
                });
                spawn_placeholder_cache_update(&self.paths, &vid, true, splash);
            }
        }
        Ok(target)
    }

    fn cmd_apply_video(
        &mut self,
        mode: Option<VideoModeAction>,
        path: Option<PathBuf>,
        instant: bool,
        backdrop: BackdropOverride,
    ) -> Result<(), String> {
        let target_mode = match mode {
            None => self.state.video_mode,
            Some(VideoModeAction::Normal) => VideoMode::Normal,
            Some(VideoModeAction::Parallax) => VideoMode::Parallax,
            Some(VideoModeAction::Toggle) => self.state.video_mode.toggled(),
        };
        let target_backdrop = self.resolve_backdrop_target(
            backdrop,
            mode.is_some() || self.state.engine != EngineKind::Video,
            target_mode == VideoMode::Parallax,
        );

        let raw_path = match path {
            Some(p) => p,
            None => {
                let videos_dir = self.media_dirs().videos_dir;
                self.state
                    .current_video_available(&videos_dir)
                    .ok_or_else(|| format!("BgPicker: no video found in {}", videos_dir.display()))?
            }
        };
        if !raw_path.is_file() {
            return Err(format!(
                "BgPicker: video file not found: {}",
                raw_path.display()
            ));
        }
        let canonical = fs::canonicalize(&raw_path).map_err(|e| {
            format!(
                "BgPicker: failed to resolve video {}: {e}",
                raw_path.display()
            )
        })?;

        // Fast path: same video already playing -> smooth in-surface mode blend only.
        if self.state.engine == EngineKind::Video && self.video.is_playing_path(&canonical) {
            let fg_changed = target_mode != self.state.video_mode;
            let bg_changed = target_backdrop != self.state.backdrop_parallax;
            let dur = self.config.parallax.mode_transition_ms;
            self.apply_layer_modes(
                target_mode == VideoMode::Parallax,
                target_backdrop.is_on(),
                dur,
                dur,
                fg_changed,
                bg_changed,
            )?;
            if fg_changed {
                atomic_write_text(&self.paths.video_mode_file(), target_mode.as_str())
                    .map_err(|e| e.to_string())?;
                self.state.video_mode = target_mode;
            }
            if bg_changed {
                atomic_write_text(&self.paths.backdrop_parallax_file(), target_backdrop.as_str())
                    .map_err(|e| e.to_string())?;
                self.state.backdrop_parallax = target_backdrop;
            }
            return Ok(());
        }

        self.layered_video.stop();
        let ready = self.video.open_and_wait(
            &canonical,
            self.niri_state.overview_open,
            Duration::from_secs(15),
        )?;

        let resolved = self
            .global_config
            .resolve_transition(self.config.transition.transition_type, instant);
        let spec = to_gfx_transition(resolved);

        let fg_parallax = target_mode == VideoMode::Parallax;
        let bg_parallax = target_backdrop.is_on();
        if let Some(bg_frame) = ready.bg_frame {
            self.renderer.apply_frame(
                ready.fg_frame,
                spec,
                LayerTargets::WallpaperOnly,
                FrameModeTargets {
                    wallpaper_parallax: Some(fg_parallax),
                    backdrop_parallax: None,
                },
            )?;
            self.renderer.apply_frame(
                bg_frame,
                spec,
                LayerTargets::BackdropOnly,
                FrameModeTargets {
                    wallpaper_parallax: None,
                    backdrop_parallax: Some(bg_parallax),
                },
            )?;
        } else {
            self.renderer.apply_frame(
                ready.fg_frame,
                spec,
                LayerTargets::Both,
                FrameModeTargets {
                    wallpaper_parallax: Some(fg_parallax),
                    backdrop_parallax: Some(bg_parallax),
                },
            )?;
        }

        self.video.activate_stream(ready.stream_id);
        self.active_static_wallpaper = None;

        atomic_write_text(&self.paths.engine_file(), EngineKind::Video.as_str())
            .map_err(|e| e.to_string())?;
        atomic_write_text(
            &self.paths.video_wallpaper_file(),
            &canonical.to_string_lossy(),
        )
        .map_err(|e| e.to_string())?;
        atomic_write_text(&self.paths.video_mode_file(), target_mode.as_str())
            .map_err(|e| e.to_string())?;
        if target_backdrop != self.state.backdrop_parallax {
            atomic_write_text(&self.paths.backdrop_parallax_file(), target_backdrop.as_str())
                .map_err(|e| e.to_string())?;
            self.state.backdrop_parallax = target_backdrop;
        }

        let splash_dst = self.target_splash_pixel_size();
        let splash_bin = self.paths.startup_splash_fg_bin_file();
        let splash_target = (self.state.placeholder_cache
            && (self.state.engine != EngineKind::Video
                || self.state.video_wallpaper.as_deref() != Some(canonical.as_path())
                || !splash_matches_size(&splash_bin, splash_dst.0, splash_dst.1)))
        .then_some(SplashBinTarget {
            bin_path: splash_bin,
            dst_size: splash_dst,
            frame: None,
        });
        self.state.engine = EngineKind::Video;
        self.state.video_wallpaper = Some(canonical.clone());
        self.state.video_mode = target_mode;
        self.restored_once = true;
        self.active_layered_layer_count = None;
        self.active_layered_visualizer = None;
        self.active_layered_preview = None;
        if self.fullscreen_paused {
            self.video.set_paused(true);
        }
        self.sync_visualizer();
        if self.state.placeholder_cache {
            spawn_placeholder_cache_update(&self.paths, &canonical, true, splash_target);
        }
        Ok(())
    }

    fn sync_occlusion_pause(&mut self) {
        let occluded = if self.niri_connected && self.global_config.video.pause_on_fullscreen {
            let outputs: Vec<(String, u32, u32)> = self
                .renderer
                .snapshots()
                .into_iter()
                .map(|o| (o.name, o.wallpaper.logical_size.0, o.wallpaper.logical_size.1))
                .collect();
            self.niri_state
                .is_fully_occluded(&outputs, &self.transparent_apps)
        } else {
            false
        };
        if occluded != self.fullscreen_paused {
            self.fullscreen_paused = occluded;
            self.video.set_paused(occluded);
            self.layered_video.set_paused(occluded);
            self.visualizer.set_paused(occluded);
            self.mouse_tracker.set_paused(occluded);
        }
    }

    fn sync_mouse_tracker(&mut self) {
        if self.parallax_follow == ParallaxFollow::Mouse && self.state.engine != EngineKind::Simple
        {
            self.mouse_tracker.ensure_running();
            self.mouse_tracker.set_paused(self.fullscreen_paused);
        } else {
            self.mouse_tracker.stop();
        }
    }

    fn cmd_parallax_follow(&mut self, action: ParallaxFollowAction) -> Result<(), String> {
        let next = match action {
            ParallaxFollowAction::Column => ParallaxFollow::Column,
            ParallaxFollowAction::Mouse => ParallaxFollow::Mouse,
            ParallaxFollowAction::Toggle => self.parallax_follow.toggled(),
        };
        atomic_write_text(&self.paths.parallax_follow_file(), next.as_str())
            .map_err(|e| e.to_string())?;
        self.parallax_follow = next;
        self.sync_mouse_tracker();
        if next == ParallaxFollow::Column && self.niri_connected {
            let col_span = self.config.parallax.column_span as usize;
            let outputs: Vec<String> = self
                .renderer
                .snapshots()
                .into_iter()
                .map(|o| o.name)
                .collect();
            for name in outputs {
                let progress = self.niri_state.progress(&name, col_span) as f32;
                self.last_output_progress.insert(name.clone(), progress);
                let _ = self.renderer.set_progress(
                    Some(name),
                    progress,
                    Some(self.config.parallax.duration_ms),
                );
            }
        }
        Ok(())
    }

    fn effective_max_texture_size(&self) -> u32 {
        let cfg_max = self.config.parallax.max_texture_size.max(512);
        let max_out_dim = self
            .renderer
            .snapshots()
            .into_iter()
            .map(|o| o.wallpaper.pixel_size.0.max(o.wallpaper.pixel_size.1))
            .max()
            .unwrap_or(0);
        if max_out_dim == 0 {
            return cfg_max.min(4096);
        }
        let needed = (max_out_dim as f64 * self.config.parallax.zoom.max(1.0) * 1.15).ceil() as u32;
        needed.clamp(2560, cfg_max)
    }

    fn target_splash_pixel_size(&self) -> (u32, u32) {
        self.renderer
            .snapshots()
            .into_iter()
            .map(|o| o.wallpaper.pixel_size)
            .find(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((2560, 1600))
    }

    fn default_layered_scene(&self) -> Result<Scene, String> {
        let layered_dir = self.media_dirs().layered_dir;
        if let Some(scene) = self.state.layered_wallpaper.as_deref().and_then(|path| {
            Scene::load_for_project(&self.project_dir, &layered_dir, path).ok()
        }) {
            return Ok(scene);
        }
        layered::candidate_paths(&layered_dir)
            .into_iter()
            .find_map(|path| Scene::load(&path).ok())
            .ok_or_else(|| "BgPicker: no valid layered scenes; use apply-layered <directory>".into())
    }

    fn static_wallpaper_for_switch(&self) -> Result<PathBuf, String> {
        let layered_dir = self.media_dirs().layered_dir;
        self.state
            .current_wallpaper
            .clone()
            .filter(|p| p.is_file())
            .or_else(|| {
                self.state
                    .layered_wallpaper
                    .as_deref()
                    .and_then(|path| {
                        Scene::load_for_project(&self.project_dir, &layered_dir, path).ok()
                    })
                    .map(|scene| scene.preview)
            })
            .ok_or_else(|| "BgPicker: select a wallpaper first".to_string())
    }

    fn restore_layered(&mut self) -> Result<(), String> {
        match self.default_layered_scene() {
            Ok(scene) => self.cmd_apply_layered(scene, true),
            Err(err) => {
                if let Some(path) = self.state.current_wallpaper.clone().filter(|p| p.is_file()) {
                    log::warn!("BgPicker: {err}; restoring static wallpaper");
                    self.cmd_apply_static(&path, Some(self.state.mode), true, EngineKind::Full, BackdropOverride::Keep)
                } else {
                    Err(err)
                }
            }
        }
    }

    fn cmd_apply_layered(&mut self, scene: Scene, instant: bool) -> Result<(), String> {
        self.apply_layered_inner(scene, instant, true)
    }

    fn apply_layered_inner(
        &mut self,
        scene: Scene,
        instant: bool,
        mark_restored: bool,
    ) -> Result<(), String> {
        // Layered backdrop renders directly from `LayeredScene` on GPU, so avoid decoding
        // a multi-megabyte preview RGBA8 bitmap on CPU; keep `media_key` for diagnostics/tests.
        let preview = FrameInput::from_rgba(
            scene.preview.to_string_lossy(),
            0,
            1,
            1,
            None,
            vec![0u8, 0, 0, 255],
        )
        .map_err(|e| e.to_string())?;
        let instant = instant
            || (self.state.engine == EngineKind::Layered
                && self.state.layered_wallpaper.as_deref() == Some(scene.path.as_path()));
        let transition = to_gfx_transition(
            self.global_config
                .resolve_transition(self.config.transition.transition_type, instant),
        );
        let splash_dst = self.target_splash_pixel_size();
        let splash_bin = self.paths.startup_splash_fg_bin_file();
        let needs_splash = self.state.placeholder_cache
            && (self.state.engine != EngineKind::Layered
                || self.state.layered_wallpaper.as_deref() != Some(scene.path.as_path())
                || !splash_matches_size(&splash_bin, splash_dst.0, splash_dst.1));
        let cache_spec = needs_splash.then(|| scene.spec.clone());
        let same_scene = self.state.engine == EngineKind::Layered
            && self.state.layered_wallpaper.as_deref() == Some(scene.path.as_path());
        let has_video_layers = scene.spec.has_video_layers();
        if same_scene && has_video_layers && self.layered_video.is_playing_scene(&scene.path) {
            return Ok(());
        }
        let scene_layers = scene.spec.images.len();
        let scene_vis = scene.spec.visualizer.clone();

        self.video.stop();
        let max_out_dim = self
            .renderer
            .snapshots()
            .into_iter()
            .map(|o| o.wallpaper.pixel_size.0.max(o.wallpaper.pixel_size.1))
            .max()
            .unwrap_or(2560);
        let layered_tex_cap = ((max_out_dim as f32 * 1.35).ceil() as u32).clamp(2560, 4096);
        let mut initial_frames = decode_static_layers_bounded(&scene.spec, layered_tex_cap)
            .map_err(|e| e.to_string())?;
        if has_video_layers {
            let video_layers = scene.spec.video_layers();
            let video_frames = self
                .layered_video
                .open_and_wait(&scene.path, &video_layers, Duration::from_secs(15))?;
            initial_frames.extend(video_frames);
        } else {
            self.layered_video.stop();
        }

        if let Err(err) =
            self.renderer
                .apply_layered(scene.spec, initial_frames, preview, transition)
        {
            if has_video_layers {
                self.layered_video.stop();
            }
            return Err(err);
        }
        if has_video_layers {
            self.layered_video.activate();
            if self.fullscreen_paused {
                self.layered_video.set_paused(true);
            }
        }
        if !same_scene {
            self.visualizer_layer_override = None;
        }
        self.active_layered_layer_count = Some(scene_layers);
        self.active_layered_visualizer = scene_vis;
        self.active_layered_preview = Some(scene.preview.clone());
        self.state.engine = EngineKind::Layered;
        self.state.layered_wallpaper = Some(scene.path.clone());
        self.active_static_wallpaper = None;
        self.sync_visualizer();
        atomic_write_text(
            &self.paths.layered_wallpaper_file(),
            &scene.path.to_string_lossy(),
        )
        .map_err(|e| e.to_string())?;
        atomic_write_text(&self.paths.engine_file(), EngineKind::Layered.as_str())
            .map_err(|e| e.to_string())?;
        if mark_restored {
            self.restored_once = true;
        }
        spawn_compat_blur_update(&self.paths, &scene.preview, &self.global_config.blur);
        if self.state.placeholder_cache {
            if let Some(spec) = cache_spec {
                let splash_target = Some(SplashBinTarget {
                    bin_path: splash_bin,
                    dst_size: splash_dst,
                    frame: None,
                });
                if has_video_layers {
                    spawn_placeholder_cache_update(
                        &self.paths,
                        &scene.preview,
                        false,
                        splash_target,
                    );
                } else {
                    spawn_layered_placeholder_cache_update(
                        &self.paths,
                        spec,
                        scene.preview,
                        splash_target,
                    );
                }
            }
        }
        Ok(())
    }

    fn visualizer_palette_label(&self) -> &'static str {
        if self.visualizer_scene_palette {
            "scene"
        } else {
            "original"
        }
    }

    fn effective_visualizer_layer(&self) -> Option<usize> {
        let count = self.active_layered_layer_count?;
        let raw = self
            .visualizer_layer_override
            .or_else(|| {
                self.active_layered_visualizer
                    .as_ref()
                    .and_then(|v| v.after_layer)
            })
            .or(self.global_config.visualizer.after_layer)
            .unwrap_or(1);
        Some(raw.clamp(1, count.max(1)))
    }

    fn active_palette_target(&self) -> Option<ActivePaletteTarget> {
        let dirs = self.media_dirs();
        match self.state.engine {
            EngineKind::Full => {
                let path = self.state.current_wallpaper.clone()?;
                let key = wallpaper_palette_key(PaletteMediaKind::Static, &path, &dirs);
                Some(ActivePaletteTarget {
                    key,
                    kind: PaletteMediaKind::Static,
                    media_path: path,
                    preview_hint: None,
                })
            }
            EngineKind::Video => {
                let path = self.state.video_wallpaper.clone()?;
                let key = wallpaper_palette_key(PaletteMediaKind::Video, &path, &dirs);
                Some(ActivePaletteTarget {
                    key,
                    kind: PaletteMediaKind::Video,
                    media_path: path,
                    preview_hint: None,
                })
            }
            EngineKind::Layered => {
                let path = self.state.layered_wallpaper.clone()?;
                let key = wallpaper_palette_key(PaletteMediaKind::Layered, &path, &dirs);
                Some(ActivePaletteTarget {
                    key,
                    kind: PaletteMediaKind::Layered,
                    media_path: path,
                    preview_hint: self.active_layered_preview.clone(),
                })
            }
            EngineKind::Simple => None,
        }
    }

    fn resolve_dedicated_palette(&mut self) -> Option<Vec<String>> {
        let target = self.active_palette_target()?;
        if let Some(colors) = self.palette_store.get(&target.key) {
            return Some(colors.to_vec());
        }

        // One-time migration for legacy layered `scene.json` files that still carry `visualizer.colors`.
        if target.kind == PaletteMediaKind::Layered {
            if let Some(legacy_colors) = self
                .active_layered_visualizer
                .as_ref()
                .and_then(|v| v.colors.as_ref())
                .filter(|c| !c.is_empty())
                .cloned()
            {
                let file = self.paths.visualizer_palettes_file();
                match self
                    .palette_store
                    .insert_if_absent_and_save(&file, &target.key, legacy_colors.clone())
                {
                    Ok((effective, _)) => return Some(effective),
                    Err(err) => {
                        log::warn!(
                            "BgPicker: failed to persist migrated layered palette '{}': {err}",
                            target.key
                        );
                        return Some(legacy_colors);
                    }
                }
            }
        }

        // Not yet in unified palette file: spawn a single one-shot Matugen extraction.
        if !self.palette_in_flight.contains(&target.key)
            && !self.palette_failed.contains(&target.key)
        {
            self.spawn_matugen_extraction(target, false);
        }
        None
    }

    fn spawn_matugen_extraction(&mut self, target: ActivePaletteTarget, force_overwrite: bool) {
        let key = target.key.clone();
        let key_on_err = key.clone();
        self.palette_in_flight.insert(key.clone());
        let tx = self.self_tx.clone();
        let cache_dir = self.paths.cache_dir.clone();
        let scheme = self.global_config.visualizer.matugen_scheme.clone();
        let prefer = self.global_config.visualizer.matugen_prefer.clone();

        if let Err(err) = thread::Builder::new()
            .name("bgpicker-matugen".into())
            .spawn(move || {
                let colors = resolve_matugen_source_image(&target, &cache_dir)
                    .and_then(|img| extract_matugen_palette(&img, &scheme, &prefer));
                let _ = tx.send(ActorMsg::PaletteExtracted {
                    key,
                    colors,
                    force_overwrite,
                });
            })
        {
            self.palette_in_flight.remove(&key_on_err);
            log::warn!("BgPicker: failed to spawn matugen thread: {err}");
        }
    }

    fn handle_palette_extracted(
        &mut self,
        key: String,
        colors: Result<Vec<String>, String>,
        force_overwrite: bool,
    ) {
        self.palette_in_flight.remove(&key);
        match colors {
            Ok(extracted) => {
                self.palette_failed.remove(&key);
                let file = self.paths.visualizer_palettes_file();
                let save_res = if force_overwrite {
                    self.palette_store
                        .upsert_and_save(&file, &key, extracted)
                        .map(|_| ())
                } else {
                    self.palette_store
                        .insert_if_absent_and_save(&file, &key, extracted)
                        .map(|_| ())
                };
                if let Err(err) = save_res {
                    log::warn!("BgPicker: failed to save matugen palette for '{key}': {err}");
                    return;
                }
                if self.visualizer_enabled
                    && self.visualizer_scene_palette
                    && self
                        .active_palette_target()
                        .is_some_and(|t| t.key == key)
                {
                    self.sync_visualizer();
                }
            }
            Err(err) => {
                log::warn!("BgPicker: matugen palette extraction failed for '{key}': {err}");
                self.palette_failed.insert(key);
            }
        }
    }

    fn sync_visualizer(&mut self) {
        if self.state.engine == EngineKind::Simple || !self.visualizer_enabled {
            self.visualizer.stop();
            let _ = self.renderer.set_visualizer_style(VisualizerStyle {
                enabled: false,
                ..VisualizerStyle::default()
            });
            return;
        }

        let dedicated_colors = if self.visualizer_scene_palette {
            self.resolve_dedicated_palette()
        } else {
            None
        };

        let cfg = &self.global_config.visualizer;
        let scene_vis = (self.state.engine == EngineKind::Layered)
            .then_some(self.active_layered_visualizer.as_ref())
            .flatten();
        let after_layer = self.effective_visualizer_layer().unwrap_or(1);

        let orientation_str = scene_vis
            .and_then(|v| v.orientation.as_deref())
            .unwrap_or(&cfg.orientation);
        let max_height_pct = scene_vis
            .and_then(|v| v.max_height)
            .unwrap_or(cfg.max_height)
            .clamp(10, 100);
        let palette = cfg.resolve_palette(dedicated_colors.as_deref(), &self.paths.home_dir);

        let mut style = VisualizerStyle {
            enabled: true,
            after_layer,
            travel: scene_vis.and_then(|v| v.travel),
            orientation: VisualizerOrientation::from_name(orientation_str),
            max_height: max_height_pct as f32 / 100.0,
            padding_x: cfg.padding_x,
            padding_y: cfg.padding_y,
            bar_width: scene_vis
                .and_then(|v| v.bar_width)
                .unwrap_or(cfg.bar_width)
                .clamp(1.0, 64.0),
            bar_gap: scene_vis
                .and_then(|v| v.bar_gap)
                .unwrap_or(cfg.bar_gap)
                .clamp(0.0, 64.0),
            bar_radius: scene_vis
                .and_then(|v| v.bar_radius)
                .unwrap_or(cfg.bar_radius)
                .clamp(0.0, 64.0),
            idle_bar_height: scene_vis
                .and_then(|v| v.idle_bar_height)
                .unwrap_or(cfg.idle_bar_height)
                .clamp(0.0, 40.0),
            opacity: scene_vis
                .and_then(|v| v.opacity)
                .unwrap_or(cfg.opacity)
                .clamp(0.0, 1.0),
            ..VisualizerStyle::default()
        };
        style.set_palette(&palette);
        let _ = self.renderer.set_visualizer_style(style);

        let max_logical_w = self
            .renderer
            .snapshots()
            .into_iter()
            .map(|o| o.wallpaper.logical_size.0)
            .max()
            .unwrap_or(1600);
        let stream_cfg = CavaStreamConfig::from_settings(cfg, max_logical_w);
        self.visualizer.ensure_running(stream_cfg);
    }

    fn cmd_visualizer(&mut self, action: VisualizerAction) -> Result<String, String> {
        match action {
            VisualizerAction::On => {
                self.visualizer_enabled = true;
                atomic_write_text(&self.paths.visualizer_state_file(), "on")
                    .map_err(|e| e.to_string())?;
            }
            VisualizerAction::Off => {
                self.visualizer_enabled = false;
                atomic_write_text(&self.paths.visualizer_state_file(), "off")
                    .map_err(|e| e.to_string())?;
            }
            VisualizerAction::Toggle => {
                self.visualizer_enabled = !self.visualizer_enabled;
                atomic_write_text(
                    &self.paths.visualizer_state_file(),
                    if self.visualizer_enabled { "on" } else { "off" },
                )
                .map_err(|e| e.to_string())?;
            }
            VisualizerAction::Up => {
                let count = self.active_layered_layer_count.ok_or_else(|| {
                    "BgPicker: visualizer layer depth requires layered wallpaper mode".to_string()
                })?;
                let cur = self.effective_visualizer_layer().unwrap_or(1);
                let next = (cur + 1).min(count.max(1));
                self.visualizer_layer_override = Some(next);
            }
            VisualizerAction::Down => {
                let _count = self.active_layered_layer_count.ok_or_else(|| {
                    "BgPicker: visualizer layer depth requires layered wallpaper mode".to_string()
                })?;
                let cur = self.effective_visualizer_layer().unwrap_or(1);
                let next = cur.saturating_sub(1).max(1);
                self.visualizer_layer_override = Some(next);
            }
            VisualizerAction::Layer(n) => {
                let count = self.active_layered_layer_count.ok_or_else(|| {
                    "BgPicker: visualizer layer depth requires layered wallpaper mode".to_string()
                })?;
                self.visualizer_layer_override = Some(n.clamp(1, count.max(1)));
            }
            VisualizerAction::Reset => {
                self.visualizer_layer_override = None;
            }
            VisualizerAction::PaletteToggle => {
                self.visualizer_scene_palette = !self.visualizer_scene_palette;
                atomic_write_text(
                    &self.paths.visualizer_palette_file(),
                    self.visualizer_palette_label(),
                )
                .map_err(|e| e.to_string())?;
            }
            VisualizerAction::PaletteScene => {
                self.visualizer_scene_palette = true;
                atomic_write_text(&self.paths.visualizer_palette_file(), "scene")
                    .map_err(|e| e.to_string())?;
            }
            VisualizerAction::PaletteOriginal => {
                self.visualizer_scene_palette = false;
                atomic_write_text(&self.paths.visualizer_palette_file(), "original")
                    .map_err(|e| e.to_string())?;
            }
            VisualizerAction::PaletteRefresh => {
                let target = self.active_palette_target().ok_or_else(|| {
                    "BgPicker: no active wallpaper available for Matugen palette refresh"
                        .to_string()
                })?;
                let src = resolve_matugen_source_image(&target, &self.paths.cache_dir)?;
                let colors = extract_matugen_palette(
                    &src,
                    &self.global_config.visualizer.matugen_scheme,
                    &self.global_config.visualizer.matugen_prefer,
                )?;
                let file = self.paths.visualizer_palettes_file();
                self.palette_store
                    .upsert_and_save(&file, &target.key, colors)?;
                self.palette_failed.remove(&target.key);
                self.visualizer_scene_palette = true;
                atomic_write_text(&self.paths.visualizer_palette_file(), "scene")
                    .map_err(|e| e.to_string())?;
            }
        }
        self.sync_visualizer();
        let state_str = if self.visualizer_enabled { "on" } else { "off" };
        let pal_str = self.visualizer_palette_label();
        if let (Some(layer), Some(count)) = (
            self.effective_visualizer_layer(),
            self.active_layered_layer_count,
        ) {
            Ok(format!("{state_str} (layer {layer}/{count}, palette: {pal_str})"))
        } else {
            Ok(format!("{state_str} (palette: {pal_str})"))
        }
    }

    fn cmd_set_engine(&mut self, action: EngineAction) -> Result<(), String> {
        let target = match action {
            EngineAction::Full => EngineKind::Full,
            EngineAction::Simple => EngineKind::Simple,
            EngineAction::Video => EngineKind::Video,
            EngineAction::Layered => EngineKind::Layered,
            EngineAction::Toggle => {
                if self.state.engine == EngineKind::Full {
                    EngineKind::Simple
                } else {
                    EngineKind::Full
                }
            }
        };

        match target {
            EngineKind::Layered => self.cmd_apply_layered(self.default_layered_scene()?, false),
            EngineKind::Video => self.cmd_apply_video(None, None, false, BackdropOverride::Auto),
            EngineKind::Simple => {
                let wp = self.static_wallpaper_for_switch()?;
                self.cmd_apply_static(
                    &wp,
                    Some(WallpaperMode::Normal),
                    true,
                    EngineKind::Simple,
                    BackdropOverride::Keep,
                )
            }
            EngineKind::Full => {
                let wp = self.static_wallpaper_for_switch()?;
                let instant = !matches!(self.state.engine, EngineKind::Video | EngineKind::Layered);
                let backdrop = if !instant {
                    BackdropOverride::Auto
                } else {
                    BackdropOverride::Keep
                };
                self.cmd_apply_static(
                    &wp,
                    Some(self.state.mode),
                    instant,
                    EngineKind::Full,
                    backdrop,
                )
            }
        }
    }

    fn cmd_clear_cache(&mut self) -> Result<ClearCacheReport, String> {
        let (rss_before_kib, pss_before_kib) = read_self_smaps_kib();
        let video_backend_stopped =
            self.state.engine != EngineKind::Video && !self.layered_video.is_active();
        if video_backend_stopped {
            self.video.shutdown();
            self.layered_video.shutdown();
        }
        self.renderer.trim_idle()?;
        trim_process_heap();
        let (rss_after_kib, pss_after_kib) = read_self_smaps_kib();
        Ok(ClearCacheReport {
            rss_before_kib,
            rss_after_kib,
            pss_before_kib,
            pss_after_kib,
            video_backend_stopped,
        })
    }

    fn maybe_spawn_on_apply_hook(&self, kind: &str) {
        let Some(cmd) = self.global_config.hooks.on_apply.clone() else {
            return;
        };
        let (media, mode) = match self.state.engine {
            EngineKind::Video => (
                self.state.video_wallpaper.clone(),
                self.state.video_mode.as_str(),
            ),
            EngineKind::Layered => (self.state.layered_wallpaper.clone(), "parallax"),
            EngineKind::Full => (
                self.state.current_wallpaper.clone(),
                self.state.mode.as_str(),
            ),
            EngineKind::Simple => (self.state.current_wallpaper.clone(), "normal"),
        };
        let Some(media_path) = media else {
            return;
        };
        let engine = self.state.engine.as_str().to_string();
        let mode = mode.to_string();
        let kind = kind.to_string();
        let _ = thread::Builder::new()
            .name("bgpicker-on-apply-hook".into())
            .spawn(move || {
                let status = Command::new("sh")
                    .args(["-c", &cmd])
                    .env("BGPICKER_MEDIA_PATH", media_path.as_os_str())
                    .env("BGPICKER_MODE", &mode)
                    .env("BGPICKER_ENGINE", &engine)
                    .env("BGPICKER_KIND", &kind)
                    .status();
                if let Err(err) = status {
                    log::warn!("BgPicker: on_apply hook failed: {err}");
                }
            });
    }
}

fn read_self_smaps_kib() -> (u64, u64) {
    let Ok(text) = fs::read_to_string("/proc/self/smaps_rollup") else {
        return (0, 0);
    };
    let mut rss = 0u64;
    let mut pss = 0u64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        match (parts.next(), parts.next()) {
            (Some("Rss:"), Some(v)) => rss = v.parse().unwrap_or(0),
            (Some("Pss:"), Some(v)) => pss = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    (rss, pss)
}

#[cfg(target_env = "gnu")]
fn trim_process_heap() {
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(target_env = "gnu"))]
fn trim_process_heap() {}

fn backdrop_from_bool(on: bool) -> BackdropParallax {
    if on {
        BackdropParallax::On
    } else {
        BackdropParallax::Off
    }
}

trait PersistedStateExt {
    fn current_video_available(&self, videos_dir: &Path) -> Option<PathBuf>;
}

impl PersistedStateExt for PersistedState {
    fn current_video_available(&self, videos_dir: &Path) -> Option<PathBuf> {
        if let Some(ref saved) = self.video_wallpaper {
            if saved.is_file() {
                return Some(saved.clone());
            }
        }
        find_first_video(videos_dir)
    }
}

/// Scans `dir` for the first supported video file sorted case-insensitively by filename.
pub fn find_first_video(dir: &Path) -> Option<PathBuf> {
    list_videos_sorted(dir).into_iter().next()
}

/// Best-effort async update of `~/.cache/bgpicker/blur/*` and `~/.cache/current_swaybg_img`
/// so external compositor tools (e.g. lockscreen) keep finding the blurred variant.
fn spawn_compat_blur_update(paths: &BgPickerPaths, original: &Path, blur: &BlurSettings) {
    let blur_dir = paths.blur_cache_dir();
    let legacy_file = paths.legacy_swaybg_cache_file();
    let original = original.to_path_buf();
    let compat_size = blur.compat_size.clone();
    let compat_sigma = blur.compat_sigma;
    let _ = thread::Builder::new()
        .name("bgpicker-compat-blur".into())
        .spawn(move || {
            let _ = update_compat_blur(&blur_dir, &legacy_file, &original, &compat_size, compat_sigma);
        });
}

struct SplashBinTarget {
    bin_path: PathBuf,
    dst_size: (u32, u32),
    frame: Option<FrameInput>,
}

fn splash_matches_size(path: &Path, dst_w: u32, dst_h: u32) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    matches!(read_splash_header(&mut file), Ok((w, h)) if w == dst_w && h == dst_h)
}

fn write_splash_from_frame(bin_path: &Path, frame: &FrameInput, dst_size: (u32, u32)) {
    let src_is_bgra = match frame.format {
        PixelFormat::Rgba8 => false,
        PixelFormat::Bgra8 => true,
        PixelFormat::Nv12 { .. } => return,
    };
    if let Err(err) = write_splash_bin_from_packed(
        bin_path,
        frame.width,
        frame.height,
        frame.stride_bytes,
        &frame.data,
        src_is_bgra,
        dst_size.0,
        dst_size.1,
    ) {
        log::warn!("BgPicker: failed writing {}: {err}", bin_path.display());
    }
}

/// Best-effort async generation of high-res startup placeholder JPEG under
/// `~/.cache/bgpicker/startup-placeholder/*` plus pre-rendered `BGPX` bitmap
/// (`startup-splash-fg.bin`) for zero-decode `bgpicker-splash` boot.
fn spawn_placeholder_cache_update(
    paths: &BgPickerPaths,
    media: &Path,
    is_video: bool,
    splash_target: Option<SplashBinTarget>,
) {
    if cached_startup_placeholder_path(media, &paths.cache_dir, is_video).is_some()
        && splash_target.is_none()
    {
        return;
    }
    let cache_dir = paths.cache_dir.clone();
    let media = media.to_path_buf();
    let _ = thread::Builder::new()
        .name("bgpicker-ph-cache".into())
        .spawn(move || {
            let prepared_jpg = prepare_startup_placeholder(&media, &cache_dir, is_video).ok();
            let Some(splash) = splash_target else {
                return;
            };
            if let Some(ref frame) = splash.frame {
                write_splash_from_frame(&splash.bin_path, frame, splash.dst_size);
                return;
            }
            let src_img = if is_video {
                prepared_jpg.or_else(|| cached_startup_placeholder_path(&media, &cache_dir, true))
            } else {
                Some(media)
            };
            if let Some(path) = src_img {
                if let Ok(decoded) = FrameInput::from_image_path(&path, 8192) {
                    write_splash_from_frame(&splash.bin_path, &decoded, splash.dst_size);
                }
            }
        });
}

fn spawn_layered_placeholder_cache_update(
    paths: &BgPickerPaths,
    spec: LayeredSceneSpec,
    preview: PathBuf,
    splash_target: Option<SplashBinTarget>,
) {
    if cached_startup_placeholder_path(&preview, &paths.cache_dir, false).is_some()
        && splash_target.is_none()
    {
        return;
    }
    let cache_dir = paths.cache_dir.clone();
    let _ = thread::Builder::new()
        .name("bgpicker-layered-ph-cache".into())
        .spawn(move || {
            let _ = prepare_startup_placeholder(&preview, &cache_dir, false);
            let Some(splash) = splash_target else {
                return;
            };
            let (w, h) = (splash.dst_size.0.max(1), splash.dst_size.1.max(1));
            if let Ok(rgba) = render_composite_rgba_cpu(&spec, (w, h), 0.5) {
                let _ = write_splash_bin_from_packed(
                    &splash.bin_path,
                    w,
                    h,
                    w * 4,
                    &rgba,
                    false,
                    w,
                    h,
                );
                return;
            }
            if let Ok(decoded) = FrameInput::from_image_path(&preview, w.max(h).max(2560)) {
                write_splash_from_frame(&splash.bin_path, &decoded, splash.dst_size);
            }
        });
}

fn update_compat_blur(
    blur_dir: &Path,
    legacy_file: &Path,
    original: &Path,
    compat_size: &str,
    compat_sigma: f32,
) -> std::io::Result<()> {
    let blur_size = std::env::var("BGPICKER_BLUR_SIZE").unwrap_or_else(|_| compat_size.to_string());
    let blur_sigma = std::env::var("BGPICKER_BLUR_SIGMA").unwrap_or_else(|_| {
        if compat_sigma.fract() == 0.0 {
            format!("{compat_sigma:.0}")
        } else {
            format!("{compat_sigma}")
        }
    });
    fs::create_dir_all(blur_dir)?;

    let meta = fs::metadata(original)?;
    let meta_info = format!(
        "{}|{}|{}|{}|{}",
        original.display(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    let meta_key = sha256_hex(&format!("blur-meta-v1\0{meta_info}\0{blur_size}\0{blur_sigma}"));
    let meta_ref = blur_dir.join(format!("{meta_key}.ref"));
    if let Ok(existing) = fs::read_to_string(&meta_ref) {
        let p = existing.trim();
        if !p.is_empty() && fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false) {
            let _ = atomic_write_text(legacy_file, p);
            return Ok(());
        }
    }

    let bytes = fs::read(original)?;
    let source_hash = sha256_bytes_hex(&bytes);
    let cache_key = sha256_hex(&format!("blur-v1\0{source_hash}\0{blur_size}\0{blur_sigma}"));
    let blurred = blur_dir.join(format!("{cache_key}.png"));

    if !fs::metadata(&blurred)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
    {
        let tmp = blur_dir.join(format!(".blur-{}.png", std::process::id()));
        let mut source_frame = original.as_os_str().to_os_string();
        source_frame.push("[0]");
        let out = Command::new("magick")
            .args(["-limit", "thread", "2"])
            .arg(&source_frame)
            .args([
                "-auto-orient",
                "-thumbnail",
                &format!("{blur_size}>"),
                "-blur",
                &format!("0x{blur_sigma}"),
                "-strip",
            ])
            .arg(&tmp)
            .output();
        match out {
            Ok(res)
                if res.status.success()
                    && fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) =>
            {
                fs::rename(&tmp, &blurred)?;
            }
            _ => {
                let _ = fs::remove_file(&tmp);
                return Ok(());
            }
        }
    }

    let blurred_str = blurred.to_string_lossy().into_owned();
    let tmp_ref = blur_dir.join(format!(".meta-{}.ref", std::process::id()));
    if let Ok(mut f) = fs::File::create(&tmp_ref) {
        let _ = writeln!(f, "{blurred_str}");
        let _ = f.sync_all();
        let _ = fs::rename(&tmp_ref, &meta_ref);
    }
    let _ = atomic_write_text(legacy_file, &blurred_str);
    Ok(())
}

fn build_effective_transparent_apps(paths: &BgPickerPaths, configured: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = configured.to_vec();
    let niri_cfg = paths
        .config_dir
        .parent()
        .map(|base| base.join("niri/config.kdl"))
        .unwrap_or_else(|| paths.home_dir.join(".config/niri/config.kdl"));
    for app in detect_niri_transparent_apps(&niri_cfg) {
        if !merged.iter().any(|m| m.eq_ignore_ascii_case(&app)) {
            merged.push(app);
        }
    }
    merged
}

fn read_parallax_follow_state(paths: &BgPickerPaths) -> Option<ParallaxFollow> {
    let raw = fs::read_to_string(paths.parallax_follow_file()).ok()?;
    raw.parse::<ParallaxFollow>().ok()
}

fn read_visualizer_enabled_state(paths: &BgPickerPaths) -> Option<bool> {
    let raw = fs::read_to_string(paths.visualizer_state_file()).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" => Some(true),
        "off" | "0" | "false" => Some(false),
        _ => None,
    }
}

fn read_visualizer_scene_palette_state(paths: &BgPickerPaths) -> Option<bool> {
    let raw = fs::read_to_string(paths.visualizer_palette_file()).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "scene" | "custom" | "dedicated" => Some(true),
        "original" | "default" | "cava" | "common" => Some(false),
        _ => None,
    }
}

fn resolve_matugen_source_image(
    target: &ActivePaletteTarget,
    cache_dir: &Path,
) -> Result<PathBuf, String> {
    match target.kind {
        PaletteMediaKind::Static => {
            if let Ok(resolved) = fs::canonicalize(&target.media_path) {
                if let Ok(key) = image_thumbnail_cache_key(&resolved) {
                    let thumb = cache_dir.join("image-thumbnails").join(format!("{key}.jpg"));
                    if thumb.is_file() {
                        return Ok(thumb);
                    }
                }
            }
            let ext = target
                .media_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
            let matugen_native = matches!(
                ext.as_deref(),
                Some("jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif")
            );
            if matugen_native && target.media_path.is_file() {
                Ok(target.media_path.clone())
            } else {
                prepare_image_thumbnail(&target.media_path, cache_dir).map_err(|e| e.to_string())
            }
        }
        PaletteMediaKind::Video => {
            if let Some(cached) = cached_video_thumbnail_path(&target.media_path, cache_dir) {
                return Ok(cached);
            }
            prepare_video_thumbnail(&target.media_path, cache_dir).map_err(|e| e.to_string())
        }
        PaletteMediaKind::Layered => {
            if let Some(ref preview) = target.preview_hint {
                if preview.is_file() {
                    return Ok(preview.clone());
                }
            }
            Scene::load(&target.media_path).map(|scene| scene.preview)
        }
    }
}

fn sha256_hex(input: &str) -> String {
    sha256_bytes_hex(input.as_bytes())
}

fn sha256_bytes_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
