//! Wayland `wlr-layer-shell` runtime using `smithay-client-toolkit` + `calloop` + `WlEglSurface`.
//!
//! Manages per-monitor `bgpicker:wallpaper` and `bgpicker:backdrop` layer surfaces
//! across multi-monitor hotplug and fractional scaling (`wp_fractional_scale_v1` + `wp_viewporter`),
//! pacing animations cleanly via Wayland frame callbacks.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bgpicker_core::splash::trace_startup;
use calloop::channel::{self, Sender};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopSignal};
use glow::HasContext;
use khronos_egl as egl;
use log::{debug, warn};
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_output;
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_egl::WlEglSurface;
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use crate::blur::{DualKawaseBlur, RenderTarget};
use crate::egl::EglContext;
use crate::error::{GfxError, Result};
use crate::frame::FrameInput;
use crate::layer::{LayerPipeline, LayerRole};
use crate::layered::{LayeredProgram, LayeredScene, LayeredSceneSpec, WallpaperTransitionTargets};
use crate::math::{KawaseSettings, ParallaxSettings, TransitionEffect, TransitionSpec, ease_transition_bezier};
use crate::shaders::ShaderPrograms;
use crate::splash::{ActiveSplash, StartupSplashSpec};
use crate::visualizer::{VisualizerPass, VisualizerStyle};

const ACTIVE_TIMER_INTERVAL: Duration = Duration::from_millis(4);
const IDLE_TIMER_INTERVAL: Duration = Duration::from_millis(50);
const FRAME_CALLBACK_TIMEOUT: Duration = Duration::from_millis(100);

/// Target layer selection for renderer commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerTargets {
    WallpaperOnly,
    BackdropOnly,
    Both,
}

impl LayerTargets {
    #[inline]
    pub const fn includes_wallpaper(self) -> bool {
        matches!(self, Self::WallpaperOnly | Self::Both)
    }

    #[inline]
    pub const fn includes_backdrop(self) -> bool {
        matches!(self, Self::BackdropOnly | Self::Both)
    }
}

/// Optional per-layer parallax mode targets applied atomically with a frame commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameModeTargets {
    pub wallpaper_parallax: Option<bool>,
    pub backdrop_parallax: Option<bool>,
}

/// Optional callback invoked when `wl_pointer` hovers over a wallpaper surface,
/// delivering exact normalized horizontal position `x_norm ∈ [0.0, 1.0]` for drift-free calibration.
#[derive(Clone)]
pub struct PointerCalibrationCb(pub Arc<dyn Fn(f32) + Send + Sync>);

impl std::fmt::Debug for PointerCalibrationCb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PointerCalibrationCb(..)")
    }
}

/// Commands accepted by a running [`WaylandRenderer`] via [`RendererHandle`].
#[derive(Debug, Clone)]
pub enum RenderCommand {
    ApplyLayered {
        spec: LayeredSceneSpec,
        initial_video_frames: Vec<(usize, FrameInput)>,
        backdrop: FrameInput,
        transition: TransitionSpec,
        reply: SyncSender<std::result::Result<(), String>>,
    },
    /// Feeds a synchronized batch of decoded video frames into active layered video slots.
    PushLayeredVideoFrames {
        frames: Vec<(usize, FrameInput)>,
    },
    ApplyFrame {
        frame: FrameInput,
        transition: TransitionSpec,
        targets: LayerTargets,
        modes: FrameModeTargets,
    },
    StageFrame {
        frame: FrameInput,
        targets: LayerTargets,
    },
    CommitStaged {
        transition: TransitionSpec,
        targets: LayerTargets,
        modes: FrameModeTargets,
    },
    CancelStaged {
        targets: LayerTargets,
    },
    /// Feeds a decoded video frame from the shared video stream to foreground
    /// and (optionally) backdrop without duplicating CPU buffers or decoders.
    PushVideoFrame {
        frame: FrameInput,
        sync_backdrop: bool,
    },
    /// Updates the layered audio visualizer style (palette, depth, geometry, enabled flag).
    SetVisualizerStyle(VisualizerStyle),
    /// Feeds one 16-bit audio bar frame to the layered audio visualizer (foreground only).
    PushVisualizerFrame(Arc<[u16]>),
    SetProgress {
        output: Option<String>,
        progress: f32,
        duration_ms: Option<u32>,
    },
    SetMode {
        parallax: bool,
        duration_ms: Option<u32>,
        targets: LayerTargets,
    },
    SetBackdropEnabled(bool),
    SetOverviewOpen(bool),
    SetPointerCallback(Option<PointerCalibrationCb>),
    UpdateSettings {
        parallax: ParallaxSettings,
        kawase: KawaseSettings,
    },
    WaitPresented {
        reply: SyncSender<()>,
    },
    TrimIdle,
    Clear,
    Shutdown,
}

/// Snapshot of one active surface for status/diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceSnapshot {
    pub role: LayerRole,
    pub logical_size: (u32, u32),
    pub pixel_size: (u32, u32),
    pub scale_120: u32,
    pub presented: bool,
    pub transition_active: bool,
    pub transition_progress: f32,
    pub animated_progress: f32,
    pub mode_blend: f32,
}

/// Snapshot of one monitor output managed by the Wayland renderer.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputSnapshot {
    pub name: String,
    pub wallpaper: SurfaceSnapshot,
    pub backdrop: Option<SurfaceSnapshot>,
}

/// Thread-safe control handle to a running [`WaylandRenderer`].
#[derive(Clone)]
pub struct RendererHandle {
    tx: Sender<RenderCommand>,
    snapshots: Arc<Mutex<Vec<OutputSnapshot>>>,
    is_nvidia_gpu: bool,
}

impl RendererHandle {
    pub fn send(&self, cmd: RenderCommand) -> Result<()> {
        self.tx.send(cmd).map_err(|_| GfxError::ChannelClosed)
    }

    pub fn snapshots(&self) -> Vec<OutputSnapshot> {
        self.snapshots.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Returns `true` when the active Wayland EGL/GL vendor is NVIDIA, so video decoding
    /// should prefer same-GPU CUDA/NVDEC rather than copying from an unattached iGPU.
    pub fn prefers_cuda_decode(&self) -> bool {
        self.is_nvidia_gpu
    }

    /// Blocks until every configured output has swapped a live frame and received
    /// Wayland `wl_surface.frame` acknowledgement, bounded by `timeout`.
    pub fn wait_presented(&self, timeout: Duration) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.send(RenderCommand::WaitPresented { reply: tx }).is_ok() {
            let _ = rx.recv_timeout(timeout);
        }
    }
}

/// Computes scaled buffer pixel dimensions `(width, height)` from a surface-local
/// logical size and a `wp_fractional_scale_v1` numerator (`scale_120 / 120.0`).
#[inline]
pub fn compute_scaled_size(logical_w: u32, logical_h: u32, scale_120: u32) -> (u32, u32) {
    let scale = (scale_120.max(30) as f64) / 120.0;
    let pw = ((logical_w.max(1) as f64) * scale).round().max(1.0) as u32;
    let ph = ((logical_h.max(1) as f64) * scale).round().max(1.0) as u32;
    (pw, ph)
}

#[derive(Debug, Clone)]
struct ActiveState {
    parallax: ParallaxSettings,
    kawase: KawaseSettings,
    backdrop_enabled: bool,
    overview_open: bool,
    wallpaper_parallax: bool,
    backdrop_parallax: bool,
    wallpaper_frame: Option<FrameInput>,
    backdrop_frame: Option<FrameInput>,
    default_progress: f32,
    per_output_progress: HashMap<String, f32>,
}

impl Default for ActiveState {
    fn default() -> Self {
        Self {
            parallax: ParallaxSettings::default(),
            kawase: KawaseSettings::default(),
            backdrop_enabled: true,
            overview_open: true,
            wallpaper_parallax: true,
            backdrop_parallax: true,
            wallpaper_frame: None,
            backdrop_frame: None,
            default_progress: 0.5,
            per_output_progress: HashMap::new(),
        }
    }
}

struct LayerSurfaceSlot {
    // Drop EGLSurface -> WlEglSurface -> add-on protocols -> LayerSurface (WlSurface) in order.
    egl_surface: Option<egl::Surface>,
    wl_egl: Option<WlEglSurface>,
    fractional_scale: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    layer: LayerSurface,
    logical_width: u32,
    logical_height: u32,
    pixel_width: u32,
    pixel_height: u32,
    scale_120: u32,
    configured: bool,
    opaque_region_size: Option<(u32, u32)>,
    waiting_frame_since: Option<Instant>,
    committed_serial: u64,
    media_committed_serial: u64,
    pending_frame_serial: u64,
    acknowledged_serial: u64,
    pipeline: LayerPipeline,
    layered: bool,
    layered_blur: Option<DualKawaseBlur>,
    needs_overview_sync: bool,
    transition_targets: Option<WallpaperTransitionTargets>,
    transition_targets_failed: bool,
    captured_transition: Option<CapturedTransition>,
}

impl LayerSurfaceSlot {
    #[allow(clippy::too_many_arguments)]
    fn new(
        compositor: &CompositorState,
        layer_shell: &LayerShell,
        qh: &QueueHandle<WaylandApp>,
        output: &wl_output::WlOutput,
        role: LayerRole,
        initial_parallax: bool,
        viewporter: Option<&WpViewporter>,
        scale_mgr: Option<&WpFractionalScaleManagerV1>,
        initial_integer_scale: i32,
        layered: bool,
    ) -> Self {
        let wl_surface = compositor.create_surface(qh);
        if let Ok(region) = Region::new(compositor) {
            wl_surface.set_input_region(Some(region.wl_region()));
        }

        let viewport = viewporter.map(|vp| vp.get_viewport(&wl_surface, qh, ()));
        let fractional_scale = scale_mgr
            .map(|mgr| mgr.get_fractional_scale(&wl_surface, qh, wl_surface.clone()));

        if viewport.is_some() {
            wl_surface.set_buffer_scale(1);
        } else {
            wl_surface.set_buffer_scale(initial_integer_scale.max(1));
        }

        // The standalone experiment sits above an existing background while
        // remaining underneath normal windows and leaving input untouched.
        let (stack, namespace) = if layered {
            (Layer::Bottom, "bgpicker:layered")
        } else {
            (Layer::Background, role.namespace())
        };
        let layer = layer_shell.create_layer_surface(
            qh,
            wl_surface,
            stack,
            Some(namespace),
            Some(output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);
        layer.commit();

        let scale_120 = (initial_integer_scale.max(1) as u32) * 120;

        Self {
            egl_surface: None,
            wl_egl: None,
            fractional_scale,
            viewport,
            layer,
            logical_width: 0,
            logical_height: 0,
            pixel_width: 0,
            pixel_height: 0,
            scale_120,
            configured: false,
            opaque_region_size: None,
            waiting_frame_since: None,
            committed_serial: 0,
            media_committed_serial: 0,
            pending_frame_serial: 0,
            acknowledged_serial: 0,
            pipeline: LayerPipeline::new(role, initial_parallax),
            layered,
            layered_blur: None,
            needs_overview_sync: false,
            transition_targets: None,
            transition_targets_failed: false,
            captured_transition: None,
        }
    }

    fn clear_layered_blur(&mut self, gl: &glow::Context) {
        if let Some(mut blur) = self.layered_blur.take() {
            blur.destroy(gl);
        }
    }

    fn clear_transition_targets(&mut self, gl: &glow::Context) {
        if let Some(targets) = self.transition_targets.take() {
            targets.destroy(gl);
        }
        self.transition_targets_failed = false;
    }

    fn clear_captured_transition(&mut self, gl: &glow::Context) {
        if let Some(transition) = self.captured_transition.take() {
            transition.destroy(gl);
        }
    }

    fn captured_transition_finished(&self, now: Instant) -> bool {
        self.captured_transition.as_ref().is_some_and(|transition| {
            transition.timing.finished(now)
                || transition.targets.size() != (self.pixel_width, self.pixel_height)
        })
    }

    fn has_media(&self) -> bool {
        self.layered || self.pipeline.is_presented()
    }

    fn sync_opaque_region(&mut self, compositor: &CompositorState) {
        let desired = (self.pipeline.role == LayerRole::Wallpaper
            && self.has_media()
            && self.logical_width > 0
            && self.logical_height > 0)
            .then_some((self.logical_width, self.logical_height));
        if desired == self.opaque_region_size {
            return;
        }
        if let Some((w, h)) = desired {
            if let Ok(region) = Region::new(compositor) {
                region.add(0, 0, w as i32, h as i32);
                self.layer.wl_surface().set_opaque_region(Some(region.wl_region()));
            }
        } else {
            self.layer.wl_surface().set_opaque_region(None);
        }
        self.opaque_region_size = desired;
    }

    fn is_waiting_for_frame(&mut self, now: Instant) -> bool {
        let Some(since) = self.waiting_frame_since else {
            return false;
        };
        if waiting_frame_expired(since, now) {
            self.waiting_frame_since = None;
            return false;
        }
        true
    }

    fn apply_geometry(&mut self, egl: &EglContext) -> Result<()> {
        if self.logical_width == 0 || self.logical_height == 0 {
            return Ok(());
        }
        let (pw, ph) = compute_scaled_size(self.logical_width, self.logical_height, self.scale_120);

        if let Some(ref vp) = self.viewport {
            self.layer.wl_surface().set_buffer_scale(1);
            vp.set_destination(self.logical_width as i32, self.logical_height as i32);
        } else {
            let int_scale = (self.scale_120 / 120).max(1) as i32;
            self.layer.wl_surface().set_buffer_scale(int_scale);
        }

        if let Some(ref wl_egl) = self.wl_egl {
            if self.pixel_width != pw || self.pixel_height != ph {
                wl_egl.resize(pw as i32, ph as i32, 0, 0);
                self.pixel_width = pw;
                self.pixel_height = ph;
                if self.has_media() || self.committed_serial > 0 {
                    self.pipeline.mark_dirty();
                }
            }
        } else {
            let wl_egl = WlEglSurface::new(
                self.layer.wl_surface().id(),
                pw as i32,
                ph as i32,
            )
            .map_err(|e| GfxError::EglSurface(format!("WlEglSurface::new failed: {e}")))?;
            let egl_surf = unsafe { egl.create_window_surface(wl_egl.ptr() as *mut _)? };
            self.wl_egl = Some(wl_egl);
            self.egl_surface = Some(egl_surf);
            self.pixel_width = pw;
            self.pixel_height = ph;
            if self.has_media() || self.committed_serial > 0 {
                self.pipeline.mark_dirty();
            }
        }
        Ok(())
    }

    fn snapshot(&self, layered_progress: Option<f32>, now: Instant) -> SurfaceSnapshot {
        let progress = self
            .captured_transition
            .as_ref()
            .map(|transition| transition.timing.progress(now))
            .or(layered_progress);
        SurfaceSnapshot {
            role: self.pipeline.role,
            logical_size: (self.logical_width, self.logical_height),
            pixel_size: (self.pixel_width, self.pixel_height),
            scale_120: self.scale_120,
            presented: if self.layered {
                self.egl_surface.is_some() && self.media_committed_serial > 0
            } else {
                self.pipeline.is_presented()
            },
            transition_active: progress.is_some() || self.pipeline.is_transition_active(),
            transition_progress: progress.unwrap_or_else(|| self.pipeline.transition_progress()),
            animated_progress: self.pipeline.animated_progress(),
            mode_blend: self.pipeline.mode_blend(),
        }
    }

    fn destroy(&mut self, egl: &EglContext) {
        let _ = egl.make_fallback_current();
        self.pipeline.release_all(&egl.gl);
        self.clear_layered_blur(&egl.gl);
        self.clear_transition_targets(&egl.gl);
        self.clear_captured_transition(&egl.gl);
        if let Some(surf) = self.egl_surface.take() {
            egl.destroy_surface(surf);
        }
        self.wl_egl = None;
        if let Some(fs) = self.fractional_scale.take() {
            fs.destroy();
        }
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
    }
}

struct OutputSurfaceSet {
    wl_output: wl_output::WlOutput,
    name: String,
    fallback_logical_size: (u32, u32),
    integer_scale: i32,
    backdrop: Option<LayerSurfaceSlot>,
    wallpaper: LayerSurfaceSlot,
}

impl OutputSurfaceSet {
    fn snapshot(&self, layered_progress: Option<f32>, now: Instant) -> OutputSnapshot {
        OutputSnapshot {
            name: self.name.clone(),
            wallpaper: self.wallpaper.snapshot(layered_progress, now),
            backdrop: self
                .backdrop
                .as_ref()
                .map(|b| b.snapshot(layered_progress.filter(|_| b.layered), now)),
        }
    }

    fn destroy(&mut self, egl: &EglContext) {
        if let Some(ref mut b) = self.backdrop {
            b.destroy(egl);
        }
        self.wallpaper.destroy(egl);
    }
}

struct LayeredTransition {
    from: LayeredScene,
    from_vis_style: VisualizerStyle,
    timing: TransitionTiming,
}

// Flat media and layered scenes use different pipelines, so preserve the outgoing
// viewport while the incoming pipeline keeps rendering live.
struct CapturedTransition {
    targets: WallpaperTransitionTargets,
    /// Clean flat wallpaper snapshot (without baked visualizer) so live bouncing bars
    /// with `outgoing_vis_style` can be re-composited over it every transition frame.
    outgoing_clean: Option<RenderTarget>,
    outgoing_vis_style: Option<VisualizerStyle>,
    timing: TransitionTiming,
}

impl CapturedTransition {
    fn destroy(self, gl: &glow::Context) {
        self.targets.destroy(gl);
        if let Some(clean) = self.outgoing_clean {
            clean.destroy(gl);
        }
    }
}

#[derive(Clone, Copy)]
struct TransitionTiming {
    spec: TransitionSpec,
    started: Instant,
}

impl TransitionTiming {
    fn new(spec: TransitionSpec, started: Instant) -> Option<Self> {
        let spec = spec.clamped();
        (spec.effect != TransitionEffect::None && spec.duration_ms > 0)
            .then_some(Self { spec, started })
    }

    fn finished(self, now: Instant) -> bool {
        now.saturating_duration_since(self.started)
            >= Duration::from_millis(u64::from(self.spec.duration_ms))
    }

    fn progress(self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started).as_secs_f32();
        let duration = self.spec.duration_ms as f32 / 1000.0;
        let raw = (elapsed / duration).clamp(0.0, 1.0);
        if self.spec.effect.uses_linear_progress() {
            raw
        } else {
            ease_transition_bezier(raw)
        }
    }
}

struct LayeredWallpaper {
    scene: LayeredScene,
    output: Option<String>,
    transition: Option<LayeredTransition>,
}

impl LayeredWallpaper {
    fn destroy(self, gl: &glow::Context) {
        self.scene.destroy(gl);
        if let Some(transition) = self.transition {
            transition.from.destroy(gl);
        }
    }
}

struct WaylandApp {
    registry_state: RegistryState,
    compositor_state: CompositorState,
    layer_shell: LayerShell,
    output_state: OutputState,
    seat_state: SeatState,
    pointer: Option<WlPointer>,
    pointer_callback: Option<PointerCalibrationCb>,
    viewporter: Option<WpViewporter>,
    fractional_scale_mgr: Option<WpFractionalScaleManagerV1>,

    outputs: Vec<OutputSurfaceSet>,
    programs: ShaderPrograms,
    layered_program: Option<LayeredProgram>,
    visualizer: Option<VisualizerPass>,
    visualizer_style: VisualizerStyle,
    visualizer_bars: Option<Arc<[u16]>>,
    layered: Option<LayeredWallpaper>,
    /// Preserves the outgoing layered scene + visualizer style strictly for the duration of
    /// a `Layered -> Flat` transition so the sandwiched audio visualizer stays live until
    /// the transition finishes, then is destroyed immediately.
    outgoing_layered_for_flat: Option<(LayeredScene, VisualizerStyle)>,
    standalone_layered: bool,
    egl: EglContext,
    // Keep a Connection handle last so wl_display outlives all EGL/Wayland surfaces & EglContext.
    _conn: Connection,
    active: ActiveState,
    snapshots: Arc<Mutex<Vec<OutputSnapshot>>>,
    present_waiters: Vec<SyncSender<()>>,
    startup_splash: Option<ActiveSplash>,
    loop_signal: LoopSignal,
    last_tick: Instant,
}

impl WaylandApp {
    fn sync_snapshots(&self) {
        if let Ok(mut guard) = self.snapshots.lock() {
            let now = Instant::now();
            let layered_progress = self
                .layered
                .as_ref()
                .and_then(|layered| layered.transition.as_ref())
                .map(|transition| transition.timing.progress(now));
            *guard = self
                .outputs
                .iter()
                .map(|out| out.snapshot(layered_progress, now))
                .collect();
        }
    }

    fn all_outputs_presented(&self) -> bool {
        !self.outputs.is_empty()
            && self.outputs.iter().all(|out| {
                let wp_ok = out.wallpaper.configured
                    && out.wallpaper.has_media()
                    && out.wallpaper.media_committed_serial > 0
                    && out.wallpaper.acknowledged_serial >= out.wallpaper.media_committed_serial;
                let bg_ok = out.backdrop.as_ref().is_none_or(|b| {
                    !b.configured
                        || !b.has_media()
                        || (b.media_committed_serial > 0
                            && b.acknowledged_serial >= b.media_committed_serial)
                });
                wp_ok && bg_ok
            })
    }

    fn notify_present_waiters(&mut self) {
        if !self.all_outputs_presented() {
            return;
        }
        if let Some(splash) = self.startup_splash.take() {
            trace_startup(
                "egl_media_acknowledged",
                format_args!("outputs={}", self.outputs.len()),
            );
            splash.retire();
            let _ = self._conn.flush();
            trace_startup("splash_retired", "");
        }
        for waiter in self.present_waiters.drain(..) {
            let _ = waiter.send(());
        }
    }

    fn create_output_surfaces(&mut self, qh: &QueueHandle<Self>, wl_output: wl_output::WlOutput) {
        if self.outputs.iter().any(|o| o.wl_output == wl_output) {
            return;
        }
        let Some(info) = self.output_state.info(&wl_output) else {
            return;
        };
        let name = info.name.unwrap_or_else(|| format!("output-{}", info.id));
        if self
            .layered
            .as_ref()
            .and_then(|layered| layered.output.as_ref())
            .is_some_and(|selected| selected != &name)
        {
            return;
        }
        let fallback_logical_size = info
            .logical_size
            .map(|(w, h)| (w.max(1) as u32, h.max(1) as u32))
            .unwrap_or((1920, 1080));
        let integer_scale = info.scale_factor.max(1);

        // Create backdrop BEFORE wallpaper so non-rule compositors place backdrop underneath.
        let mut backdrop = if self.active.backdrop_enabled {
            Some(LayerSurfaceSlot::new(
                &self.compositor_state,
                &self.layer_shell,
                qh,
                &wl_output,
                LayerRole::Backdrop,
                self.active.backdrop_parallax,
                self.viewporter.as_ref(),
                self.fractional_scale_mgr.as_ref(),
                integer_scale,
                false,
            ))
        } else {
            None
        };

        let mut wallpaper = LayerSurfaceSlot::new(
            &self.compositor_state,
            &self.layer_shell,
            qh,
            &wl_output,
            LayerRole::Wallpaper,
            self.active.wallpaper_parallax,
            self.viewporter.as_ref(),
            self.fractional_scale_mgr.as_ref(),
            integer_scale,
            self.standalone_layered,
        );
        wallpaper.layered = self.layered.is_some();
        if let Some(ref mut b) = backdrop
            && self.layered.is_some()
            && !self.standalone_layered
        {
            b.layered = true;
            b.pipeline.mark_dirty();
        }

        let _ = self.egl.make_fallback_current();
        let progress = self
            .active
            .per_output_progress
            .get(&name)
            .copied()
            .unwrap_or(self.active.default_progress);
        wallpaper.pipeline.set_progress(progress, 0);
        if let Some(ref mut b) = backdrop {
            b.pipeline.set_progress(progress, 0);
        }
        if let Some(ref frame) = self.active.wallpaper_frame {
            let _ = wallpaper.pipeline.apply_frame(
                &self.egl.gl,
                frame,
                TransitionSpec::instant(),
                self.egl.bgra_ext_supported,
            );
        }
        if let (Some(b), Some(frame)) = (backdrop.as_mut(), self.active.backdrop_frame.as_ref()) {
            let _ = b.pipeline.apply_frame(
                &self.egl.gl,
                frame,
                TransitionSpec::instant(),
                self.egl.bgra_ext_supported,
            );
        }

        self.outputs.push(OutputSurfaceSet {
            wl_output,
            name,
            fallback_logical_size,
            integer_scale,
            backdrop,
            wallpaper,
        });
        self.sync_snapshots();
        let _ = self._conn.flush();
        self.notify_present_waiters();
    }

    fn find_slot_mut_by_layer<'a>(
        outputs: &'a mut [OutputSurfaceSet],
        layer: &LayerSurface,
    ) -> Option<(&'a mut LayerSurfaceSlot, (u32, u32))> {
        for out in outputs {
            if out.wallpaper.layer == *layer {
                return Some((&mut out.wallpaper, out.fallback_logical_size));
            }
            if let Some(ref mut b) = out.backdrop
                && b.layer == *layer
            {
                return Some((b, out.fallback_logical_size));
            }
        }
        None
    }

    fn find_slot_mut_by_wl_surface<'a>(
        outputs: &'a mut [OutputSurfaceSet],
        surface: &WlSurface,
    ) -> Option<&'a mut LayerSurfaceSlot> {
        for out in outputs {
            if out.wallpaper.layer.wl_surface() == surface {
                return Some(&mut out.wallpaper);
            }
            if let Some(ref mut b) = out.backdrop
                && b.layer.wl_surface() == surface
            {
                return Some(b);
            }
        }
        None
    }

    fn advance_active_ticks(&mut self, now: Instant) {
        let dt_s = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        for out in &mut self.outputs {
            out.wallpaper.pipeline.tick(&self.egl.gl, dt_s);
            if let Some(ref mut b) = out.backdrop {
                b.pipeline.tick(&self.egl.gl, dt_s);
            }
        }
    }

    fn apply_layered(
        &mut self,
        spec: &LayeredSceneSpec,
        initial_video_frames: &[(usize, FrameInput)],
        _backdrop: FrameInput,
        transition_spec: TransitionSpec,
    ) -> Result<()> {
        if self.standalone_layered {
            return Err(GfxError::InvalidFrame(
                "standalone scene is fixed at launch".into(),
            ));
        }
        let max_out_dim = self
            .outputs
            .iter()
            .map(|o| o.wallpaper.pixel_width.max(o.wallpaper.pixel_height))
            .max()
            .unwrap_or(2560);
        let layered_tex_cap = ((max_out_dim as f32 * 1.35).ceil() as u32).clamp(2560, 4096);
        let gl = &self.egl.gl;
        let scene = LayeredScene::load_with_frames_and_program(
            gl,
            self.egl.is_gles,
            spec,
            initial_video_frames,
            self.egl.bgra_ext_supported,
            Some(layered_tex_cap),
            self.layered_program.as_ref(),
        )?;
        let started = Instant::now();
        let timing = TransitionTiming::new(transition_spec, started);
        let capture = self.layered.is_none()
            || self.outputs.iter().any(|out| {
                out.wallpaper.captured_transition.is_some()
                    || out
                        .backdrop
                        .as_ref()
                        .is_some_and(|b| b.captured_transition.is_some())
            });
        let captured = capture && self.capture_surfaces(timing);
        let outgoing_vis_style = self.visualizer_style.clone();
        if let Some((old_scene, _)) = self.outgoing_layered_for_flat.take() {
            old_scene.destroy(&self.egl.gl);
        }
        let transition = self.layered.take().and_then(|previous| {
            if let Some(older) = previous.transition {
                older.from.destroy(&self.egl.gl);
            }
            if !captured && let Some(timing) = timing {
                Some(LayeredTransition {
                    from: previous.scene,
                    from_vis_style: outgoing_vis_style,
                    timing,
                })
            } else {
                previous.scene.destroy(&self.egl.gl);
                None
            }
        });
        let transition_active = captured || transition.is_some();
        let gl = &self.egl.gl;
        self.layered = Some(LayeredWallpaper {
            scene,
            output: None,
            transition,
        });
        self.last_tick = started;
        self.active.wallpaper_frame = None;
        self.active.backdrop_frame = None;
        self.active.wallpaper_parallax = true;
        let bg_parallax = self.active.backdrop_parallax;
        for out in &mut self.outputs {
            out.wallpaper.layered = true;
            if !transition_active || out.wallpaper.transition_targets_failed {
                out.wallpaper.clear_transition_targets(gl);
            }
            out.wallpaper.pipeline.release_all(gl);
            out.wallpaper.pipeline.set_mode(true, 0);
            if let Some(slot) = &mut out.backdrop {
                slot.layered = true;
                slot.needs_overview_sync = false;
                if !transition_active || slot.transition_targets_failed {
                    slot.clear_transition_targets(gl);
                }
                slot.pipeline.release_all(gl);
                slot.pipeline.set_mode(bg_parallax, 0);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_slot(
        gl: &glow::Context,
        programs: &ShaderPrograms,
        slot: &mut LayerSurfaceSlot,
        layered: Option<&LayeredWallpaper>,
        outgoing_layered_for_flat: Option<&(LayeredScene, VisualizerStyle)>,
        visualizer_style: Option<&VisualizerStyle>,
        zoom: f32,
        kawase: KawaseSettings,
        timing: Option<TransitionTiming>,
    ) -> bool {
        let next = timing
            .filter(|_| slot.configured && slot.has_media() && slot.media_committed_serial > 0)
            .and_then(|timing| {
                let want_live_flat_vis = slot.pipeline.role == LayerRole::Wallpaper
                    && layered.is_none()
                    && visualizer_style.is_some_and(|s| s.enabled);
                match capture_wallpaper(
                    gl,
                    programs,
                    slot,
                    layered,
                    outgoing_layered_for_flat,
                    want_live_flat_vis,
                    zoom,
                    kawase,
                    timing.started,
                ) {
                    Ok((targets, outgoing_clean)) => Some(CapturedTransition {
                        targets,
                        outgoing_clean,
                        outgoing_vis_style: visualizer_style.cloned(),
                        timing,
                    }),
                    Err(err) => {
                        warn!("bgpicker-gfx could not capture outgoing surface: {err}");
                        None
                    }
                }
            });
        slot.clear_captured_transition(gl);
        slot.captured_transition = next;
        slot.captured_transition.is_some()
    }

    fn capture_surfaces(&mut self, timing: Option<TransitionTiming>) -> bool {
        let gl = &self.egl.gl;
        let vis_style = self.visualizer_style.enabled.then_some(&self.visualizer_style);
        let mut captured = false;
        for out in &mut self.outputs {
            captured |= Self::capture_slot(
                gl,
                &self.programs,
                &mut out.wallpaper,
                self.layered.as_ref(),
                self.outgoing_layered_for_flat.as_ref(),
                vis_style,
                self.active.parallax.zoom,
                self.active.kawase,
                timing,
            );
            if let Some(ref mut b) = out.backdrop {
                captured |= Self::capture_slot(
                    gl,
                    &self.programs,
                    b,
                    self.layered.as_ref(),
                    None,
                    None,
                    self.active.parallax.zoom,
                    self.active.kawase,
                    timing,
                );
            }
        }
        captured
    }

    fn on_flat_wallpaper_applied(&mut self, transition: TransitionSpec, now: Instant) {
        let timing = TransitionTiming::new(transition, now);
        if !self.standalone_layered && self.layered.is_some() {
            let captured = self.capture_surfaces(timing);
            if let Some((older, _)) = self.outgoing_layered_for_flat.take() {
                older.destroy(&self.egl.gl);
            }
            if captured && self.visualizer_style.enabled {
                // Keep the outgoing layered scene alive strictly for this transition so its
                // sandwiched visualizer keeps bouncing live behind foreground layers.
                if let Some(previous) = self.layered.take() {
                    if let Some(prev_trans) = previous.transition {
                        prev_trans.from.destroy(&self.egl.gl);
                    }
                    self.outgoing_layered_for_flat =
                        Some((previous.scene, self.visualizer_style.clone()));
                    for out in &mut self.outputs {
                        out.wallpaper.layered = false;
                        out.wallpaper.clear_transition_targets(&self.egl.gl);
                        if let Some(ref mut b) = out.backdrop {
                            b.layered = false;
                            b.needs_overview_sync = false;
                            b.clear_layered_blur(&self.egl.gl);
                            b.clear_transition_targets(&self.egl.gl);
                        }
                    }
                }
            } else {
                self.clear_managed_layered();
            }
        } else if timing.is_none() {
            if let Some((older, _)) = self.outgoing_layered_for_flat.take() {
                older.destroy(&self.egl.gl);
            }
            for out in &mut self.outputs {
                out.wallpaper.clear_captured_transition(&self.egl.gl);
                if let Some(ref mut b) = out.backdrop {
                    b.clear_captured_transition(&self.egl.gl);
                }
            }
        }
    }

    fn clear_managed_layered(&mut self) {
        if !self.standalone_layered
            && let Some(previous) = self.layered.take()
        {
            previous.destroy(&self.egl.gl);
            for out in &mut self.outputs {
                out.wallpaper.layered = false;
                out.wallpaper.clear_transition_targets(&self.egl.gl);
                if let Some(ref mut b) = out.backdrop {
                    b.layered = false;
                    b.needs_overview_sync = false;
                    b.clear_layered_blur(&self.egl.gl);
                    b.clear_transition_targets(&self.egl.gl);
                }
            }
        }
    }

    fn handle_command(&mut self, qh: &QueueHandle<Self>, cmd: RenderCommand) {
        let _ = self.egl.make_fallback_current();
        let now = Instant::now();
        let was_animating = self.any_animating();
        if was_animating {
            // Advance existing animations to `now` before starting/updating targets
            // without double-swapping buffers in one command.
            self.advance_active_ticks(now);
        } else {
            // Refresh stale idle clock so Frame 0 of any new animation starts at dt_s ≈ 0.
            self.last_tick = now;
        }
        match cmd {
            RenderCommand::ApplyLayered {
                spec,
                initial_video_frames,
                backdrop,
                transition,
                reply,
            } => {
                let result = self
                    .apply_layered(&spec, &initial_video_frames, backdrop, transition)
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            RenderCommand::PushLayeredVideoFrames { frames } => {
                let Some(ref mut layered) = self.layered else {
                    return;
                };
                let mut any_uploaded = false;
                for (layer_index, frame) in &frames {
                    match layered.scene.update_layer_frame(
                        &self.egl.gl,
                        *layer_index,
                        frame,
                        self.egl.bgra_ext_supported,
                    ) {
                        Ok(uploaded) => any_uploaded |= uploaded,
                        Err(err) => {
                            warn!("bgpicker-gfx layered video layer {layer_index} upload failed: {err}");
                        }
                    }
                }
                if any_uploaded {
                    for out in &mut self.outputs {
                        if out.wallpaper.has_media() {
                            out.wallpaper.pipeline.mark_dirty();
                        }
                        if let Some(ref mut b) = out.backdrop {
                            mark_layered_backdrop_video_frame(
                                &mut b.pipeline,
                                &mut b.needs_overview_sync,
                                b.layered,
                                self.active.overview_open,
                            );
                        }
                    }
                }
            }
            RenderCommand::ApplyFrame {
                frame,
                transition,
                targets,
                modes,
            } => {
                if targets.includes_wallpaper() {
                    self.active.wallpaper_frame = Some(frame.clone());
                    if let Some(p) = modes.wallpaper_parallax {
                        self.active.wallpaper_parallax = p;
                    }
                }
                if targets.includes_backdrop() {
                    self.active.backdrop_frame = Some(frame.clone());
                    if let Some(p) = modes.backdrop_parallax {
                        self.active.backdrop_parallax = p;
                    }
                }
                let mut wallpaper_applied = false;
                for out in &mut self.outputs {
                    if targets.includes_wallpaper() {
                        wallpaper_applied |= out
                            .wallpaper
                            .pipeline
                            .apply_frame_with_mode(
                                &self.egl.gl,
                                &frame,
                                transition,
                                modes.wallpaper_parallax,
                                self.egl.bgra_ext_supported,
                            )
                            .is_ok();
                    }
                    if targets.includes_backdrop()
                        && let Some(ref mut b) = out.backdrop
                    {
                        let _ = b.pipeline.apply_frame_with_mode(
                            &self.egl.gl,
                            &frame,
                            transition,
                            modes.backdrop_parallax,
                            self.egl.bgra_ext_supported,
                        );
                    }
                }
                if wallpaper_applied || (targets.includes_wallpaper() && self.outputs.is_empty()) {
                    self.on_flat_wallpaper_applied(transition, now);
                }
            }
            RenderCommand::StageFrame { frame, targets } => {
                if targets.includes_wallpaper() {
                    self.active.wallpaper_frame = Some(frame.clone());
                }
                if targets.includes_backdrop() {
                    self.active.backdrop_frame = Some(frame.clone());
                }
                for out in &mut self.outputs {
                    if targets.includes_wallpaper() {
                        let _ = out.wallpaper.pipeline.stage_frame(
                            &self.egl.gl,
                            &frame,
                            self.egl.bgra_ext_supported,
                        );
                    }
                    if targets.includes_backdrop()
                        && let Some(ref mut b) = out.backdrop
                    {
                        let _ = b.pipeline.stage_frame(
                            &self.egl.gl,
                            &frame,
                            self.egl.bgra_ext_supported,
                        );
                    }
                }
            }
            RenderCommand::CommitStaged {
                transition,
                targets,
                modes,
            } => {
                if targets.includes_wallpaper()
                    && let Some(p) = modes.wallpaper_parallax
                {
                    self.active.wallpaper_parallax = p;
                }
                if targets.includes_backdrop()
                    && let Some(p) = modes.backdrop_parallax
                {
                    self.active.backdrop_parallax = p;
                }
                let mut wallpaper_committed = false;
                for out in &mut self.outputs {
                    if targets.includes_wallpaper() {
                        wallpaper_committed |= out.wallpaper.pipeline.commit_staged_with_mode(
                            &self.egl.gl,
                            transition,
                            modes.wallpaper_parallax,
                        );
                    }
                    if targets.includes_backdrop()
                        && let Some(ref mut b) = out.backdrop
                    {
                        b.pipeline.commit_staged_with_mode(
                            &self.egl.gl,
                            transition,
                            modes.backdrop_parallax,
                        );
                    }
                }
                if wallpaper_committed {
                    self.on_flat_wallpaper_applied(transition, now);
                }
            }
            RenderCommand::CancelStaged { targets } => {
                for out in &mut self.outputs {
                    if targets.includes_wallpaper() {
                        out.wallpaper.pipeline.cancel_staged(&self.egl.gl);
                    }
                    if targets.includes_backdrop()
                        && let Some(ref mut b) = out.backdrop
                    {
                        b.pipeline.cancel_staged(&self.egl.gl);
                    }
                }
            }
            RenderCommand::PushVideoFrame {
                frame,
                sync_backdrop,
            } => {
                if self.layered.is_some() {
                    return;
                }
                if self.outputs.is_empty() {
                    self.active.wallpaper_frame = Some(frame.clone());
                    if sync_backdrop {
                        self.active.backdrop_frame = Some(frame.clone());
                    }
                } else {
                    self.active.wallpaper_frame = None;
                    if sync_backdrop {
                        self.active.backdrop_frame = None;
                    }
                }
                for out in &mut self.outputs {
                    let _ = out.wallpaper.pipeline.push_video_frame(
                        &self.egl.gl,
                        &frame,
                        self.egl.bgra_ext_supported,
                    );
                    if sync_backdrop
                        && let Some(ref mut b) = out.backdrop
                    {
                        let _ = b.pipeline.push_video_frame(
                            &self.egl.gl,
                            &frame,
                            self.egl.bgra_ext_supported,
                        );
                    }
                }
            }
            RenderCommand::SetVisualizerStyle(style) => {
                self.visualizer_style = style;
                if !self.visualizer_style.enabled {
                    self.visualizer_bars = None;
                    if let Some(vis) = self.visualizer.take() {
                        vis.destroy(&self.egl.gl);
                    }
                    for out in &mut self.outputs {
                        if out.wallpaper.has_media() {
                            out.wallpaper.pipeline.mark_dirty();
                        }
                    }
                } else {
                    if self.visualizer.is_none() {
                        match VisualizerPass::new(&self.egl.gl, self.egl.is_gles) {
                            Ok(mut vis) => {
                                vis.set_style(self.visualizer_style.clone());
                                if let Some(ref bars) = self.visualizer_bars {
                                    vis.upload_bars(&self.egl.gl, bars);
                                }
                                self.visualizer = Some(vis);
                            }
                            Err(err) => {
                                warn!("bgpicker-gfx visualizer init failed: {err}");
                            }
                        }
                    } else if let Some(ref mut vis) = self.visualizer {
                        vis.set_style(self.visualizer_style.clone());
                    }
                    for out in &mut self.outputs {
                        if out.wallpaper.has_media() {
                            out.wallpaper.pipeline.mark_dirty();
                        }
                    }
                }
            }
            RenderCommand::PushVisualizerFrame(bars) => {
                if !self.visualizer_style.enabled {
                    return;
                }
                if self.visualizer.is_none() {
                    match VisualizerPass::new(&self.egl.gl, self.egl.is_gles) {
                        Ok(mut vis) => {
                            vis.set_style(self.visualizer_style.clone());
                            self.visualizer = Some(vis);
                        }
                        Err(err) => {
                            warn!("bgpicker-gfx visualizer init failed: {err}");
                            return;
                        }
                    }
                }
                if let Some(ref mut vis) = self.visualizer {
                    vis.upload_bars(&self.egl.gl, &bars);
                    self.visualizer_bars = Some(bars);
                    for out in &mut self.outputs {
                        if out.wallpaper.has_media() {
                            out.wallpaper.pipeline.mark_dirty();
                        }
                    }
                }
            }
            RenderCommand::SetProgress {
                output,
                progress,
                duration_ms,
            } => {
                let dur = duration_ms.unwrap_or(self.active.parallax.duration_ms);
                if let Some(ref name) = output {
                    self.active.per_output_progress.insert(name.clone(), progress);
                } else {
                    self.active.default_progress = progress;
                    self.active.per_output_progress.clear();
                }
                for out in &mut self.outputs {
                    if output.as_ref().is_none_or(|n| n == &out.name) {
                        out.wallpaper.pipeline.set_progress(progress, dur);
                        if let Some(ref mut b) = out.backdrop {
                            if b.layered {
                                let tracks_progress =
                                    self.active.backdrop_parallax || b.pipeline.mode_blend() > 0.001;
                                if !tracks_progress {
                                    b.pipeline.set_progress(progress, 0);
                                    b.pipeline.mark_clean();
                                } else if !self.active.overview_open {
                                    b.pipeline.set_progress(progress, 0);
                                    b.pipeline.mark_clean();
                                    b.needs_overview_sync = true;
                                } else {
                                    b.pipeline.set_progress(progress, dur);
                                }
                            } else {
                                b.pipeline.set_progress(progress, dur);
                            }
                        }
                    }
                }
            }
            RenderCommand::SetMode {
                parallax,
                duration_ms,
                targets,
            } => {
                let dur = duration_ms.unwrap_or(self.active.parallax.mode_transition_ms);
                if targets.includes_wallpaper() {
                    self.active.wallpaper_parallax = parallax;
                }
                if targets.includes_backdrop() {
                    self.active.backdrop_parallax = parallax;
                }
                for out in &mut self.outputs {
                    if targets.includes_wallpaper() {
                        out.wallpaper.pipeline.set_mode(parallax, dur);
                    }
                    if targets.includes_backdrop()
                        && let Some(ref mut b) = out.backdrop
                    {
                        b.pipeline.set_mode(parallax, dur);
                    }
                }
            }
            RenderCommand::SetBackdropEnabled(enabled) => {
                if self.active.backdrop_enabled != enabled {
                    self.active.backdrop_enabled = enabled;
                    if enabled {
                        for out in &mut self.outputs {
                            if out.backdrop.is_none() {
                                let mut slot = LayerSurfaceSlot::new(
                                    &self.compositor_state,
                                    &self.layer_shell,
                                    qh,
                                    &out.wl_output,
                                    LayerRole::Backdrop,
                                    self.active.backdrop_parallax,
                                    self.viewporter.as_ref(),
                                    self.fractional_scale_mgr.as_ref(),
                                    out.integer_scale,
                                    self.layered.is_some() && !self.standalone_layered,
                                );
                                let progress = self
                                    .active
                                    .per_output_progress
                                    .get(&out.name)
                                    .copied()
                                    .unwrap_or(self.active.default_progress);
                                slot.pipeline.set_progress(progress, 0);
                                if slot.layered {
                                    slot.pipeline.mark_dirty();
                                } else if let Some(ref frame) = self.active.backdrop_frame {
                                    let _ = slot.pipeline.apply_frame(
                                        &self.egl.gl,
                                        frame,
                                        TransitionSpec::instant(),
                                        self.egl.bgra_ext_supported,
                                    );
                                }
                                out.backdrop = Some(slot);
                            }
                        }
                    } else {
                        for out in &mut self.outputs {
                            if let Some(mut slot) = out.backdrop.take() {
                                slot.destroy(&self.egl);
                            }
                        }
                    }
                }
            }
            RenderCommand::SetOverviewOpen(open) => {
                self.active.overview_open = open;
                if open {
                    for out in &mut self.outputs {
                        if let Some(ref mut b) = out.backdrop
                            && std::mem::take(&mut b.needs_overview_sync)
                        {
                            b.pipeline.mark_dirty();
                        }
                    }
                }
            }
            RenderCommand::SetPointerCallback(cb) => {
                self.pointer_callback = cb;
            }
            RenderCommand::UpdateSettings { parallax, kawase } => {
                self.active.parallax = parallax.clamped();
                self.active.kawase = kawase;
                for out in &mut self.outputs {
                    out.wallpaper.pipeline.mark_dirty();
                    if let Some(ref mut b) = out.backdrop {
                        b.pipeline.mark_dirty();
                    }
                }
            }
            RenderCommand::WaitPresented { reply } => {
                self.present_waiters.push(reply);
            }
            RenderCommand::TrimIdle => {
                if self.layered.is_none() {
                    self.active.wallpaper_frame = None;
                    self.active.backdrop_frame = None;
                }
                for out in &mut self.outputs {
                    out.wallpaper.pipeline.trim_idle(&self.egl.gl);
                    if let Some(ref mut b) = out.backdrop {
                        b.pipeline.trim_idle(&self.egl.gl);
                    }
                }
            }
            RenderCommand::Clear => {
                self.clear_managed_layered();
                if let Some((older, _)) = self.outgoing_layered_for_flat.take() {
                    older.destroy(&self.egl.gl);
                }
                self.active.wallpaper_frame = None;
                self.active.backdrop_frame = None;
                for out in &mut self.outputs {
                    out.wallpaper.clear_captured_transition(&self.egl.gl);
                    out.wallpaper.pipeline.release_all(&self.egl.gl);
                    if let Some(ref mut b) = out.backdrop {
                        b.clear_captured_transition(&self.egl.gl);
                        b.clear_layered_blur(&self.egl.gl);
                        b.pipeline.release_all(&self.egl.gl);
                    }
                }
            }
            RenderCommand::Shutdown => {
                self.loop_signal.stop();
            }
        }
        self.render_due(qh);
    }

    fn render_due(&mut self, qh: &QueueHandle<Self>) {
        if let Some(splash) = &mut self.startup_splash {
            splash.dispatch_pending();
        }
        let now = Instant::now();
        let dt_s = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        if let Some(layered) = &mut self.layered
            && layered
                .transition
                .as_ref()
                .is_some_and(|transition| transition.timing.finished(now))
            && let Some(transition) = layered.transition.take()
        {
            let _ = self.egl.make_fallback_current();
            transition.from.destroy(&self.egl.gl);
            for out in &mut self.outputs {
                out.wallpaper.clear_transition_targets(&self.egl.gl);
                out.wallpaper.pipeline.mark_dirty();
                if let Some(ref mut b) = out.backdrop {
                    b.clear_transition_targets(&self.egl.gl);
                    b.pipeline.mark_dirty();
                }
            }
        }

        let zoom = self.active.parallax.zoom;
        let kawase = self.active.kawase;

        for out in &mut self.outputs {
            if out.wallpaper.captured_transition_finished(now) {
                let _ = self.egl.make_fallback_current();
                out.wallpaper.clear_captured_transition(&self.egl.gl);
                out.wallpaper.pipeline.mark_dirty();
            }
            let awaiting_first_media =
                self.startup_splash.is_some() && out.wallpaper.media_committed_serial == 0;
            render_slot(
                &self.egl,
                &self.programs,
                &self.compositor_state,
                qh,
                &mut out.wallpaper,
                self.layered.as_ref(),
                self.outgoing_layered_for_flat.as_ref(),
                self.visualizer.as_ref(),
                dt_s,
                zoom,
                kawase,
                now,
            );
            if awaiting_first_media && out.wallpaper.media_committed_serial > 0 {
                trace_startup("egl_media_commit", format_args!("output={}", out.name));
            }
            if let Some(ref mut b) = out.backdrop {
                if b.captured_transition_finished(now) {
                    let _ = self.egl.make_fallback_current();
                    b.clear_captured_transition(&self.egl.gl);
                    b.pipeline.mark_dirty();
                }
                let fg_transitioning = self
                    .layered
                    .as_ref()
                    .is_some_and(|l| l.transition.is_some())
                    || out.wallpaper.captured_transition.is_some()
                    || out.wallpaper.pipeline.is_transition_active();
                if !self.active.overview_open
                    && fg_transitioning
                    && b.media_committed_serial > 0
                {
                    // Defer invisible backdrop Dual-Kawase blur while overview is closed and a
                    // foreground transition is running so Frame 0 never stalls the visualizer.
                    b.needs_overview_sync = true;
                } else {
                    render_slot(
                        &self.egl,
                        &self.programs,
                        &self.compositor_state,
                        qh,
                        b,
                        self.layered.as_ref().filter(|_| b.layered),
                        None,
                        None,
                        dt_s,
                        zoom,
                        kawase,
                        now,
                    );
                }
            }
        }
        if self.outgoing_layered_for_flat.is_some()
            && self
                .outputs
                .iter()
                .all(|out| out.wallpaper.captured_transition.is_none())
            && let Some((older, _)) = self.outgoing_layered_for_flat.take()
        {
            let _ = self.egl.make_fallback_current();
            older.destroy(&self.egl.gl);
        }
        self.sync_snapshots();
        let _ = self._conn.flush();
        self.notify_present_waiters();
    }

    fn any_animating(&self) -> bool {
        self.layered
            .as_ref()
            .is_some_and(|layered| layered.transition.is_some())
            || self.outputs.iter().any(|out| {
                out.wallpaper.captured_transition.is_some()
                    || out.wallpaper.pipeline.is_animating()
                    || out
                        .backdrop
                        .as_ref()
                        .is_some_and(|b| b.captured_transition.is_some() || b.pipeline.is_animating())
            })
    }
}

#[allow(clippy::too_many_arguments)]
fn render_slot(
    egl: &EglContext,
    programs: &ShaderPrograms,
    compositor: &CompositorState,
    qh: &QueueHandle<WaylandApp>,
    slot: &mut LayerSurfaceSlot,
    layered: Option<&LayeredWallpaper>,
    outgoing_layered_for_flat: Option<&(LayeredScene, VisualizerStyle)>,
    visualizer: Option<&VisualizerPass>,
    dt_s: f32,
    zoom: f32,
    kawase: KawaseSettings,
    now: Instant,
) {
    let should_draw = slot.pipeline.tick(&egl.gl, dt_s);
    let transition = layered.and_then(|layered| layered.transition.as_ref());
    if (!should_draw && transition.is_none() && slot.captured_transition.is_none())
        || !slot.configured
        || (!slot.has_media() && slot.committed_serial == 0)
        || slot.is_waiting_for_frame(now)
    {
        return;
    }
    let Some(egl_surface) = slot.egl_surface else {
        return;
    };
    if egl.make_current(Some(egl_surface)).is_err() {
        return;
    }

    let w = slot.pixel_width;
    let h = slot.pixel_height;
    if let Err(err) = draw_slot(
        &egl.gl,
        programs,
        None,
        slot,
        layered,
        outgoing_layered_for_flat,
        visualizer,
        zoom,
        kawase,
        now,
    ) {
        warn!("bgpicker-gfx render error: {err}");
        return;
    }

    slot.sync_opaque_region(compositor);

    let next_serial = slot.committed_serial + 1;
    if slot.pipeline.is_animating() || slot.pending_frame_serial < next_serial {
        let wl_surface = slot.layer.wl_surface();
        wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()));
        slot.waiting_frame_since = Some(Instant::now());
        slot.pending_frame_serial = next_serial;
    }

    slot.layer
        .wl_surface()
        .damage_buffer(0, 0, w as i32, h as i32);
    if let Err(err) = egl.swap_buffers(egl_surface) {
        warn!("bgpicker-gfx eglSwapBuffers error: {err}");
    } else {
        slot.committed_serial = next_serial;
        slot.media_committed_serial = if slot.has_media() { next_serial } else { 0 };
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_wallpaper(
    gl: &glow::Context,
    programs: &ShaderPrograms,
    slot: &mut LayerSurfaceSlot,
    layered: Option<&LayeredWallpaper>,
    outgoing_layered_for_flat: Option<&(LayeredScene, VisualizerStyle)>,
    keep_clean_copy: bool,
    zoom: f32,
    kawase: KawaseSettings,
    now: Instant,
) -> Result<(WallpaperTransitionTargets, Option<RenderTarget>)> {
    let size = (slot.pixel_width, slot.pixel_height);
    let targets = WallpaperTransitionTargets::new(gl, size)?;
    let clean = if keep_clean_copy {
        match RenderTarget::new(gl, size.0, size.1) {
            Ok(rt) => Some(rt),
            Err(err) => {
                targets.destroy(gl);
                return Err(err);
            }
        }
    } else {
        None
    };
    let capture_fbo = clean
        .as_ref()
        .map(|rt| rt.fbo)
        .unwrap_or_else(|| targets.framebuffer(0));
    if let Err(err) = draw_slot(
        gl,
        programs,
        Some(capture_fbo),
        slot,
        layered,
        outgoing_layered_for_flat,
        None,
        zoom,
        kawase,
        now,
    ) {
        if let Some(rt) = clean {
            rt.destroy(gl);
        }
        targets.destroy(gl);
        return Err(err);
    }
    Ok((targets, clean))
}

#[allow(clippy::too_many_arguments)]
fn draw_slot(
    gl: &glow::Context,
    programs: &ShaderPrograms,
    framebuffer: Option<glow::Framebuffer>,
    slot: &mut LayerSurfaceSlot,
    layered: Option<&LayeredWallpaper>,
    outgoing_layered_for_flat: Option<&(LayeredScene, VisualizerStyle)>,
    visualizer: Option<&VisualizerPass>,
    zoom: f32,
    kawase: KawaseSettings,
    now: Instant,
) -> Result<()> {
    let size = (slot.pixel_width, slot.pixel_height);
    let scale = (slot.scale_120 as f32 / 120.0).max(1.0);
    let has_captured = slot
        .captured_transition
        .as_ref()
        .is_some_and(|transition| transition.targets.size() == size);

    // Refresh outgoing target (framebuffer 0) with live bouncing audio bars during cross-engine
    // transitions so the visualizer never vanishes or freezes mid-transition.
    if has_captured
        && slot.pipeline.role == LayerRole::Wallpaper
        && let Some(transition) = slot.captured_transition.as_ref()
    {
        let out_fbo = transition.targets.framebuffer(0);
        if let Some((out_scene, out_style)) = outgoing_layered_for_flat {
            let parallax = slot.pipeline.animated_progress();
            out_scene.draw_with_visualizer_style(
                gl,
                Some(out_fbo),
                size,
                parallax,
                scale,
                visualizer,
                Some(out_style),
            );
        } else if let Some(clean) = transition.outgoing_clean.as_ref() {
            unsafe {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(clean.fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(out_fbo));
                gl.blit_framebuffer(
                    0,
                    0,
                    size.0 as i32,
                    size.1 as i32,
                    0,
                    0,
                    size.0 as i32,
                    size.1 as i32,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            }
            if let Some(vis) = visualizer
                && let Some(out_style) = transition.outgoing_vis_style.as_ref()
                && out_style.enabled
            {
                unsafe {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(out_fbo));
                    gl.viewport(0, 0, size.0 as i32, size.1 as i32);
                    gl.disable(glow::DEPTH_TEST);
                    gl.enable(glow::BLEND);
                    gl.blend_equation(glow::FUNC_ADD);
                    gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                }
                vis.draw_with_style(gl, size, scale, 0.0, out_style);
                unsafe {
                    gl.disable(glow::BLEND);
                }
            }
        }
    }

    let target = if has_captured {
        slot.captured_transition
            .as_ref()
            .map(|transition| transition.targets.framebuffer(1))
    } else {
        framebuffer
    };
    draw_slot_media(
        gl,
        programs,
        target,
        slot,
        layered,
        visualizer,
        zoom,
        kawase,
        now,
    )?;
    if let Some(transition) = &slot.captured_transition
        && transition.targets.size() == size
    {
        transition.targets.compose(
            gl,
            programs,
            framebuffer,
            transition.timing.spec,
            transition.timing.progress(now),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_layered_composite(
    gl: &glow::Context,
    programs: &ShaderPrograms,
    target: Option<glow::Framebuffer>,
    size: (u32, u32),
    scale: f32,
    transition_targets: &mut Option<WallpaperTransitionTargets>,
    transition_targets_failed: &mut bool,
    layered: &LayeredWallpaper,
    visualizer: Option<&VisualizerPass>,
    parallax: f32,
    now: Instant,
) {
    if let Some(transition) = layered.transition.as_ref()
        && !*transition_targets_failed
    {
        if transition_targets
            .as_ref()
            .is_none_or(|targets| targets.size() != size)
        {
            if let Some(targets) = transition_targets.take() {
                targets.destroy(gl);
            }
            match WallpaperTransitionTargets::new(gl, size) {
                Ok(targets) => *transition_targets = Some(targets),
                Err(err) => {
                    warn!("bgpicker-gfx layered transition buffers: {err}");
                    *transition_targets_failed = true;
                }
            }
        }
        if let Some(targets) = transition_targets.as_ref() {
            targets.draw_with_visualizer(
                gl,
                programs,
                target,
                [&transition.from, &layered.scene],
                parallax,
                scale,
                visualizer,
                Some(&transition.from_vis_style),
                transition.timing.spec,
                transition.timing.progress(now),
            );
            return;
        }
    }
    layered
        .scene
        .draw_with_visualizer(gl, target, size, parallax, scale, visualizer);
}

#[allow(clippy::too_many_arguments)]
fn draw_slot_media(
    gl: &glow::Context,
    programs: &ShaderPrograms,
    target: Option<glow::Framebuffer>,
    slot: &mut LayerSurfaceSlot,
    layered: Option<&LayeredWallpaper>,
    visualizer: Option<&VisualizerPass>,
    zoom: f32,
    kawase: KawaseSettings,
    now: Instant,
) -> Result<()> {
    let size = (slot.pixel_width, slot.pixel_height);
    let scale = (slot.scale_120 as f32 / 120.0).max(1.0);
    if let Some(layered) = layered {
        if slot.pipeline.role == LayerRole::Backdrop {
            let parallax =
                0.5 + (slot.pipeline.animated_progress() - 0.5) * slot.pipeline.mode_blend();
            let blur = slot.layered_blur.get_or_insert_with(DualKawaseBlur::new);
            let targets = &mut slot.transition_targets;
            let targets_failed = &mut slot.transition_targets_failed;
            blur.render(gl, programs, target, size.0, size.1, 1.0, kawase, |s0, w, h| {
                draw_layered_composite(
                    gl,
                    programs,
                    s0,
                    (w, h),
                    scale,
                    targets,
                    targets_failed,
                    layered,
                    None,
                    parallax,
                    now,
                );
            })?;
        } else {
            let parallax = slot.pipeline.animated_progress();
            draw_layered_composite(
                gl,
                programs,
                target,
                size,
                scale,
                &mut slot.transition_targets,
                &mut slot.transition_targets_failed,
                layered,
                visualizer,
                parallax,
                now,
            );
        }
        slot.pipeline.mark_clean();
        Ok(())
    } else {
        slot.pipeline
            .render(gl, programs, target, size.0, size.1, zoom, kawase)?;
        if slot.pipeline.role == LayerRole::Wallpaper
            && let Some(vis) = visualizer
            && vis.is_enabled()
        {
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, target);
                gl.viewport(0, 0, size.0 as i32, size.1 as i32);
                gl.disable(glow::DEPTH_TEST);
                gl.enable(glow::BLEND);
                gl.blend_equation(glow::FUNC_ADD);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            }
            vis.draw(gl, size, scale, 0.0);
            unsafe {
                gl.disable(glow::BLEND);
            }
        }
        Ok(())
    }
}

impl Drop for WaylandApp {
    fn drop(&mut self) {
        if let Some(splash) = self.startup_splash.take() {
            splash.retire();
        }
        let _ = self.egl.make_fallback_current();
        for mut out in self.outputs.drain(..) {
            out.destroy(&self.egl);
        }
        if let Some(layered) = self.layered.take() {
            layered.destroy(&self.egl.gl);
        }
        if let Some((older, _)) = self.outgoing_layered_for_flat.take() {
            older.destroy(&self.egl.gl);
        }
        if let Some(lp) = self.layered_program.take() {
            lp.destroy(&self.egl.gl);
        }
        if let Some(vis) = self.visualizer.take() {
            vis.destroy(&self.egl.gl);
        }
        self.programs.destroy(&self.egl.gl);
    }
}

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &WlSurface,
        new_factor: i32,
    ) {
        if self.fractional_scale_mgr.is_some() {
            return;
        }
        let scale_120 = (new_factor.max(1) as u32) * 120;
        if let Some(slot) = Self::find_slot_mut_by_wl_surface(&mut self.outputs, surface)
            && slot.scale_120 != scale_120
        {
            slot.scale_120 = scale_120;
            let _ = slot.apply_geometry(&self.egl);
        }
        self.render_due(qh);
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &WlSurface,
        _time: u32,
    ) {
        if let Some(slot) = Self::find_slot_mut_by_wl_surface(&mut self.outputs, surface) {
            slot.waiting_frame_since = None;
            slot.acknowledged_serial = slot.acknowledged_serial.max(slot.pending_frame_serial);
        }
        self.render_due(qh);
        self.notify_present_waiters();
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.create_output_surfaces(qh, output);
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if !self.outputs.iter().any(|o| o.wl_output == output) {
            self.create_output_surfaces(qh, output);
            return;
        }
        if let Some(info) = self.output_state.info(&output) {
            for out in &mut self.outputs {
                if out.wl_output == output {
                    if let Some(name) = info.name.clone() {
                        out.name = name;
                    }
                    if let Some((w, h)) = info.logical_size {
                        out.fallback_logical_size = (w.max(1) as u32, h.max(1) as u32);
                    }
                    out.integer_scale = info.scale_factor.max(1);
                }
            }
            self.sync_snapshots();
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if let Some(pos) = self.outputs.iter().position(|o| o.wl_output == output) {
            let mut removed = self.outputs.remove(pos);
            debug!("output destroyed: {}", removed.name);
            removed.destroy(&self.egl);
            self.sync_snapshots();
        }
    }
}

impl LayerShellHandler for WaylandApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        for out in &mut self.outputs {
            if out.wallpaper.layer == *layer {
                out.wallpaper.destroy(&self.egl);
            } else if let Some(ref mut b) = out.backdrop
                && b.layer == *layer
            {
                let mut dead = out.backdrop.take().unwrap();
                dead.destroy(&self.egl);
            }
        }
        self.sync_snapshots();
        let _ = self._conn.flush();
        self.notify_present_waiters();
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some((slot, fallback)) = Self::find_slot_mut_by_layer(&mut self.outputs, layer) else {
            return;
        };
        let lw = NonZeroU32::new(configure.new_size.0).map_or(fallback.0, NonZeroU32::get);
        let lh = NonZeroU32::new(configure.new_size.1).map_or(fallback.1, NonZeroU32::get);
        slot.logical_width = lw;
        slot.logical_height = lh;
        slot.configured = true;
        if let Err(err) = slot.apply_geometry(&self.egl) {
            warn!("failed to resize Wayland EGL surface: {err}");
        }
        self.render_due(qh);
    }
}

impl SeatHandler for WaylandApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer(qh, &seat)
        {
            self.pointer = Some(ptr);
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer
            && let Some(ptr) = self.pointer.take()
        {
            ptr.release();
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: WlSeat) {}
}

impl PointerHandler for WaylandApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        let Some(ref cb) = self.pointer_callback else {
            return;
        };
        for event in events {
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    if let Some(out) = self
                        .outputs
                        .iter()
                        .find(|o| o.wallpaper.layer.wl_surface() == &event.surface)
                    {
                        let w = out.wallpaper.logical_width;
                        if w > 0 {
                            let x_norm = (event.position.0 as f32 / w as f32).clamp(0.0, 1.0);
                            (cb.0)(x_norm);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl ProvidesRegistryState for WaylandApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

impl Dispatch<WpViewporter, ()> for WaylandApp {
    fn event(
        _state: &mut Self,
        _proxy: &WpViewporter,
        _event: <WpViewporter as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for WaylandApp {
    fn event(
        _state: &mut Self,
        _proxy: &WpViewport,
        _event: <WpViewport as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for WaylandApp {
    fn event(
        _state: &mut Self,
        _proxy: &WpFractionalScaleManagerV1,
        _event: <WpFractionalScaleManagerV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, WlSurface> for WaylandApp {
    fn event(
        state: &mut Self,
        _proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &WlSurface,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if let Some(slot) = Self::find_slot_mut_by_wl_surface(&mut state.outputs, surface)
                && slot.scale_120 != scale
            {
                slot.scale_120 = scale;
                if let Err(err) = slot.apply_geometry(&state.egl) {
                    warn!("fractional scale resize failed: {err}");
                }
            }
            state.render_due(qh);
        }
    }
}

delegate_registry!(WaylandApp);
delegate_dispatch2!(WaylandApp);

/// Runs the Wayland layer-shell + EGL GPU renderer event loop on the current thread.
pub struct WaylandRenderer {
    // Drop `app` (outputs, GL programs, EGL context) BEFORE `event_loop` (WaylandSource / wl_display).
    app: WaylandApp,
    event_loop: EventLoop<'static, WaylandApp>,
    qh: QueueHandle<WaylandApp>,
    handle: RendererHandle,
}

impl WaylandRenderer {
    /// Connects to the active Wayland compositor, binds `zwlr_layer_shell_v1`, `wl_output`,
    /// `wp_viewporter`, and `wp_fractional_scale_manager_v1`, and initializes the EGL/GL pipeline.
    pub fn connect(backdrop_enabled: bool) -> Result<Self> {
        Self::connect_with_splash(backdrop_enabled, None)
    }

    /// Connects to Wayland, optionally displaying an immediate in-process `wl_shm` boot splash
    /// before initializing EGL/shaders, then keeps that splash alive until EGL Frame 1 presents.
    pub fn connect_with_splash(
        backdrop_enabled: bool,
        splash: Option<StartupSplashSpec>,
    ) -> Result<Self> {
        Self::connect_impl(backdrop_enabled, splash, None)
    }

    /// Opens an independent wallpaper surface for a command-line layered scene.
    pub fn connect_layered(spec: &LayeredSceneSpec, output: Option<String>) -> Result<Self> {
        Self::connect_impl(false, None, Some((spec, output)))
    }

    fn connect_impl(
        backdrop_enabled: bool,
        splash: Option<StartupSplashSpec>,
        layered: Option<(&LayeredSceneSpec, Option<String>)>,
    ) -> Result<Self> {
        let trace = splash.is_some();
        if trace {
            trace_startup("wayland_connect", "");
        }
        let conn =
            Connection::connect_to_env().map_err(|e| GfxError::WaylandConnect(e.to_string()))?;

        // Let the compositor present the SHM splash before warming up the EGL driver.
        let startup_splash = splash
            .as_ref()
            .and_then(|spec| ActiveSplash::show(&conn, spec));

        let (globals, event_queue) = registry_queue_init::<WaylandApp>(&conn)
            .map_err(|e| GfxError::WaylandGlobal(e.to_string()))?;
        let qh = event_queue.handle();

        let compositor_state = CompositorState::bind(&globals, &qh)
            .map_err(|e| GfxError::WaylandGlobal(format!("wl_compositor: {e}")))?;
        let layer_shell = LayerShell::bind(&globals, &qh)
            .map_err(|e| GfxError::WaylandGlobal(format!("zwlr_layer_shell_v1: {e}")))?;
        let output_state = OutputState::new(&globals, &qh);
        let seat_state = SeatState::new(&globals, &qh);
        let viewporter = globals.bind::<WpViewporter, _, _>(&qh, 1..=1, ()).ok();
        let fractional_scale_mgr = globals
            .bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
            .ok();

        let wl_display_ptr = conn.backend().display_ptr() as *mut std::ffi::c_void;
        if trace {
            trace_startup("egl_start", "");
        }
        let egl = unsafe { EglContext::new_wayland(wl_display_ptr)? };
        let is_nvidia_gpu = egl.is_nvidia;
        if trace {
            trace_startup("egl_ready", format_args!("nvidia={is_nvidia_gpu}"));
            trace_startup("shaders_start", "");
        }
        let programs = ShaderPrograms::compile(&egl.gl, egl.is_gles)?;
        let layered_program = LayeredProgram::compile(&egl.gl, egl.is_gles).ok();
        let standalone_layered = layered.is_some();
        let layered = match layered {
            Some((spec, output)) => match LayeredScene::load_with_frames_and_program(
                &egl.gl,
                egl.is_gles,
                spec,
                &[],
                egl.bgra_ext_supported,
                None,
                layered_program.as_ref(),
            ) {
                Ok(scene) => Some(LayeredWallpaper { scene, output, transition: None }),
                Err(err) => {
                    if let Some(lp) = layered_program {
                        lp.destroy(&egl.gl);
                    }
                    programs.destroy(&egl.gl);
                    return Err(err);
                }
            },
            None => None,
        };
        if trace {
            trace_startup("shaders_ready", "");
        }

        let event_loop = EventLoop::<WaylandApp>::try_new()
            .map_err(|e| GfxError::WaylandDispatch(e.to_string()))?;
        let loop_signal = event_loop.get_signal();
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = channel::channel::<RenderCommand>();

        let active = ActiveState {
            backdrop_enabled,
            ..Default::default()
        };

        let mut app = WaylandApp {
            registry_state: RegistryState::new(&globals),
            compositor_state,
            layer_shell,
            output_state,
            seat_state,
            pointer: None,
            pointer_callback: None,
            viewporter,
            fractional_scale_mgr,
            outputs: Vec::new(),
            programs,
            layered_program,
            visualizer: None,
            visualizer_style: VisualizerStyle::default(),
            visualizer_bars: None,
            layered,
            outgoing_layered_for_flat: None,
            standalone_layered,
            egl,
            _conn: conn.clone(),
            active,
            snapshots: Arc::clone(&snapshots),
            present_waiters: Vec::new(),
            startup_splash,
            loop_signal,
            last_tick: Instant::now(),
        };

        // Initialize surfaces for any outputs already advertised during registry init.
        let initial_outputs: Vec<_> = app.output_state.outputs().collect();
        for out in initial_outputs {
            app.create_output_surfaces(&qh, out);
        }

        let wayland_source = WaylandSource::new(conn, event_queue);
        event_loop
            .handle()
            .insert_source(wayland_source, |_, queue, app| queue.dispatch_pending(app))
            .map_err(|e| GfxError::WaylandDispatch(e.to_string()))?;

        let qh_chan = qh.clone();
        event_loop
            .handle()
            .insert_source(rx, move |event, _, app| {
                if let channel::Event::Msg(cmd) = event {
                    app.handle_command(&qh_chan, cmd);
                }
            })
            .map_err(|e| GfxError::WaylandDispatch(e.to_string()))?;

        let qh_timer = qh.clone();
        event_loop
            .handle()
            .insert_source(
                Timer::from_duration(ACTIVE_TIMER_INTERVAL),
                move |_, _, app| {
                    if app.any_animating() {
                        app.render_due(&qh_timer);
                        TimeoutAction::ToDuration(ACTIVE_TIMER_INTERVAL)
                    } else {
                        app.last_tick = Instant::now();
                        TimeoutAction::ToDuration(IDLE_TIMER_INTERVAL)
                    }
                },
            )
            .map_err(|e| GfxError::WaylandDispatch(e.to_string()))?;

        let handle = RendererHandle {
            tx,
            snapshots,
            is_nvidia_gpu,
        };

        Ok(Self {
            app,
            event_loop,
            qh,
            handle,
        })
    }

    pub fn handle(&self) -> RendererHandle {
        self.handle.clone()
    }

    /// Dispatches one event loop iteration (blocking up to `timeout`), useful for
    /// tests or custom event loop integration.
    pub fn step(&mut self, timeout: Option<Duration>) -> Result<()> {
        self.event_loop
            .dispatch(timeout, &mut self.app)
            .map_err(|e| GfxError::WaylandDispatch(e.to_string()))?;
        self.app.render_due(&self.qh);
        Ok(())
    }

    /// Runs the renderer event loop until [`RenderCommand::Shutdown`] is received.
    pub fn run(mut self) -> Result<()> {
        self.event_loop
            .run(None, &mut self.app, |_| {})
            .map_err(|e| GfxError::WaylandDispatch(e.to_string()))
    }
}

#[inline]
fn waiting_frame_expired(since: Instant, now: Instant) -> bool {
    now.saturating_duration_since(since) >= FRAME_CALLBACK_TIMEOUT
}

/// Schedules a layered backdrop redraw on incoming video frames only while the
/// overview is open; while closed, defers the redraw until `SetOverviewOpen(true)`
/// so idle desktop playback pays zero backdrop blur cost.
#[inline]
fn mark_layered_backdrop_video_frame(
    pipeline: &mut LayerPipeline,
    needs_overview_sync: &mut bool,
    layered: bool,
    overview_open: bool,
) {
    if !layered {
        return;
    }
    if overview_open {
        *needs_overview_sync = false;
        pipeline.mark_dirty();
    } else {
        *needs_overview_sync = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_waiting_frame_expires_after_timeout() {
        let start = Instant::now();
        assert!(!waiting_frame_expired(start, start + Duration::from_millis(50)));
        assert!(!waiting_frame_expired(start, start + Duration::from_millis(99)));
        assert!(waiting_frame_expired(start, start + FRAME_CALLBACK_TIMEOUT));
        assert!(waiting_frame_expired(start, start + Duration::from_millis(250)));
    }

    #[test]
    fn layered_video_frame_updates_backdrop_only_when_overview_open() {
        let mut pipeline = LayerPipeline::new(LayerRole::Backdrop, true);
        pipeline.mark_clean();
        let mut needs_overview_sync = false;

        // Overview closed: defer redraw to save GPU blur work.
        mark_layered_backdrop_video_frame(&mut pipeline, &mut needs_overview_sync, true, false);
        assert!(!pipeline.needs_redraw());
        assert!(needs_overview_sync);

        // Overview opens: deferred sync triggers redraw immediately, then subsequent frames redraw live.
        if std::mem::take(&mut needs_overview_sync) {
            pipeline.mark_dirty();
        }
        assert!(pipeline.needs_redraw());
        assert!(!needs_overview_sync);

        pipeline.mark_clean();
        mark_layered_backdrop_video_frame(&mut pipeline, &mut needs_overview_sync, true, true);
        assert!(pipeline.needs_redraw());
        assert!(!needs_overview_sync);

        // Non-layered backdrop slots are untouched.
        pipeline.mark_clean();
        mark_layered_backdrop_video_frame(&mut pipeline, &mut needs_overview_sync, false, true);
        assert!(!pipeline.needs_redraw());
        assert!(!needs_overview_sync);
    }
}
