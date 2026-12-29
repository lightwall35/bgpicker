use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bgpicker_core::{VideoHwAccelPref, VideoSettings};
use bgpicker_gfx::{FrameDataBuf, FrameInput};
use bgpicker_video::{
    CpuPixelFormat, DecodedFrame, DecoderConfig, FrameConsumer, FrameData, HwAccelPreference,
    PlaybackState, SharedPlaybackClock, VideoPlayer,
};

use crate::renderer::RendererBackend;
use crate::video_worker::VideoWorkerHub;

/// Initial decoded video frame(s) returned once a stream is ready for presentation.
pub struct VideoReadyFrame {
    pub stream_id: u64,
    pub fg_frame: FrameInput,
    pub bg_frame: Option<FrameInput>,
}

/// Abstract video backend allowing `RealVideoBackend` and deterministic tests.
pub trait VideoBackend: Send + Sync {
    fn open_and_wait(
        &self,
        path: &Path,
        overview_open: bool,
        timeout: Duration,
    ) -> Result<VideoReadyFrame, String>;
    fn activate_stream(&self, stream_id: u64);
    fn stop(&self);
    fn set_overview_open(&self, open: bool);
    fn set_paused(&self, _paused: bool) {}
    fn is_playing_path(&self, path: &Path) -> bool;
    fn update_settings(&self, _settings: VideoSettings) {}
    fn shutdown(&self);
    fn worker_hub(&self) -> Option<Arc<VideoWorkerHub>> {
        None
    }
}

struct Consumers {
    fg: FrameConsumer,
    bg: FrameConsumer,
}

#[derive(Debug)]
enum PumpSignal {
    Wake,
    Shutdown,
}

struct SharedPump {
    /// Holds the currently committed `stream_id` (0 when inactive).
    /// Locking prevents any stale frame from pushing after `stop()`/`deactivate()`.
    active_stream: Mutex<u64>,
    active_media_key: Mutex<String>,
    consumers: Mutex<Consumers>,
}

struct PlayerState {
    player: VideoPlayer,
    active_path: Option<PathBuf>,
    pump_handle: Option<JoinHandle<()>>,
}

/// Real `bgpicker-video` backend driving one active stream shared across foreground & backdrop.
pub struct RealVideoBackend {
    renderer: Arc<dyn RendererBackend>,
    settings: Mutex<VideoSettings>,
    inner: Mutex<Option<PlayerState>>,
    shared: Mutex<Option<Arc<SharedPump>>>,
    pump_tx: Mutex<Option<Sender<PumpSignal>>>,
}

impl RealVideoBackend {
    pub fn new(renderer: Arc<dyn RendererBackend>) -> Self {
        Self::with_settings(renderer, VideoSettings::default())
    }

    pub fn with_settings(renderer: Arc<dyn RendererBackend>, settings: VideoSettings) -> Self {
        Self {
            renderer,
            settings: Mutex::new(settings),
            inner: Mutex::new(None),
            shared: Mutex::new(None),
            pump_tx: Mutex::new(None),
        }
    }

    fn ensure_started(&self, overview_open: bool) -> Result<(), String> {
        let mut guard = self.inner.lock().expect("video backend mutex poisoned");
        if guard.is_some() {
            return Ok(());
        }

        let cfg_video = self.settings.lock().expect("video settings mutex poisoned").clone();
        let hw_accel = match std::env::var("BGPICKER_VIDEO_HW")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("cuda-first") => HwAccelPreference::CudaFirst,
            Some("cuda") => HwAccelPreference::CudaOnly,
            Some("vaapi") => HwAccelPreference::VaapiOnly,
            Some("software") => HwAccelPreference::SoftwareOnly,
            Some("auto") => HwAccelPreference::Auto,
            _ => match cfg_video.hw_accel {
                VideoHwAccelPref::CudaFirst => HwAccelPreference::CudaFirst,
                VideoHwAccelPref::Cuda => HwAccelPreference::CudaOnly,
                VideoHwAccelPref::Vaapi => HwAccelPreference::VaapiOnly,
                VideoHwAccelPref::Software => HwAccelPreference::SoftwareOnly,
                VideoHwAccelPref::Auto => {
                    if self.renderer.prefers_cuda_decode() {
                        HwAccelPreference::CudaFirst
                    } else {
                        HwAccelPreference::Auto
                    }
                }
            },
        };
        let (pump_tx, pump_rx) = mpsc::channel::<PumpSignal>();
        let cb_tx = pump_tx.clone();
        let config = DecoderConfig {
            hw_accel,
            prefer_dmabuf: false,
            cpu_format: CpuPixelFormat::Nv12,
            sw_threads: cfg_video.sw_threads as usize,
            vaapi_device: None,
            looping: true,
            overview_open,
            min_ready_frames: 2,
            backdrop_seed_frames: 4,
            pace_frames: true,
            buffer_pool_size: cfg_video.buffer_pool_size.clamp(3, 32) as usize,
            sync_clock: None,
            frame_callback: Some(Arc::new(move |_target| {
                let _ = cb_tx.send(PumpSignal::Wake);
            })),
        };

        let mut player = VideoPlayer::new(config).map_err(|e| e.to_string())?;
        let fg = player
            .take_foreground()
            .ok_or_else(|| "missing foreground video consumer".to_string())?;
        let bg = player
            .take_backdrop()
            .ok_or_else(|| "missing backdrop video consumer".to_string())?;

        let shared = Arc::new(SharedPump {
            active_stream: Mutex::new(0),
            active_media_key: Mutex::new(String::new()),
            consumers: Mutex::new(Consumers { fg, bg }),
        });

        let pump_shared = Arc::clone(&shared);
        let pump_renderer = Arc::clone(&self.renderer);
        let pump_handle = thread::Builder::new()
            .name("bgpicker-video-pump".into())
            .spawn(move || run_pump_loop(pump_rx, pump_shared, pump_renderer))
            .map_err(|e| format!("failed to spawn video pump thread: {e}"))?;

        *self.shared.lock().expect("shared pump mutex poisoned") = Some(shared);
        *self.pump_tx.lock().expect("pump tx mutex poisoned") = Some(pump_tx);
        *guard = Some(PlayerState {
            player,
            active_path: None,
            pump_handle: Some(pump_handle),
        });
        Ok(())
    }
}

impl VideoBackend for RealVideoBackend {
    fn open_and_wait(
        &self,
        path: &Path,
        overview_open: bool,
        timeout: Duration,
    ) -> Result<VideoReadyFrame, String> {
        self.ensure_started(overview_open)?;
        let shared = self
            .shared
            .lock()
            .expect("shared pump mutex poisoned")
            .clone()
            .ok_or_else(|| "video pump not initialized".to_string())?;

        // Prevent pump from pushing until caller commits the first frame.
        {
            let mut active = shared.active_stream.lock().expect("active stream lock poisoned");
            *active = 0;
        }

        let media_key = path.to_string_lossy().into_owned();
        {
            let mut key_guard = shared
                .active_media_key
                .lock()
                .expect("media key lock poisoned");
            *key_guard = media_key.clone();
        }

        let stream_id = {
            let mut guard = self.inner.lock().expect("video backend mutex poisoned");
            let st = guard.as_mut().expect("ensured started");
            st.active_path = None;
            st.player.set_overview_open(overview_open);
            st.player.open(path)
        };

        let deadline = Instant::now() + timeout;
        loop {
            let snap = {
                let guard = self.inner.lock().expect("video backend mutex poisoned");
                guard.as_ref().expect("ensured started").player.status()
            };

            if snap.stream_id == stream_id {
                if snap.ready {
                    break;
                }
                if snap.state == PlaybackState::Error {
                    let err = snap
                        .last_error
                        .unwrap_or_else(|| "video decoder error".to_string());
                    self.stop();
                    return Err(err);
                }
            }
            if Instant::now() >= deadline {
                self.stop();
                return Err(format!("timed out waiting for video stream {}", path.display()));
            }
            thread::sleep(Duration::from_millis(10));
        }

        let (fg_decoded, bg_decoded) = {
            let mut cons = shared.consumers.lock().expect("consumers lock poisoned");
            let fg = cons
                .fg
                .latest()
                .filter(|f| f.stream_id == stream_id)
                .ok_or_else(|| "video stream became ready without a foreground frame".to_string())?;
            let bg = cons.bg.latest().filter(|f| f.stream_id == stream_id);
            (fg, bg)
        };

        let fg_frame = decoded_to_frame_input(&media_key, &fg_decoded)?;
        let bg_frame = match bg_decoded {
            Some(ref b) if Arc::ptr_eq(&fg_decoded, b) => None,
            Some(ref b) => Some(decoded_to_frame_input(&media_key, b)?),
            None => None,
        };

        if let Some(st) = self.inner.lock().expect("video backend mutex poisoned").as_mut() {
            st.active_path = Some(path.to_path_buf());
        }

        Ok(VideoReadyFrame {
            stream_id,
            fg_frame,
            bg_frame,
        })
    }

    fn activate_stream(&self, stream_id: u64) {
        if let Some(shared) = self.shared.lock().expect("shared pump mutex poisoned").as_ref() {
            let mut active = shared.active_stream.lock().expect("active stream lock poisoned");
            *active = stream_id;
        }
        if let Some(tx) = self.pump_tx.lock().expect("pump tx mutex poisoned").as_ref() {
            let _ = tx.send(PumpSignal::Wake);
        }
    }

    fn stop(&self) {
        if let Some(shared) = self.shared.lock().expect("shared pump mutex poisoned").as_ref() {
            let mut active = shared.active_stream.lock().expect("active stream lock poisoned");
            *active = 0;
            if let Ok(mut cons) = shared.consumers.lock() {
                cons.fg.clear();
                cons.bg.clear();
            }
        }
        if let Some(st) = self.inner.lock().expect("video backend mutex poisoned").as_mut() {
            st.active_path = None;
            st.player.stop();
        }
    }

    fn set_overview_open(&self, open: bool) {
        if let Some(st) = self.inner.lock().expect("video backend mutex poisoned").as_ref() {
            st.player.set_overview_open(open);
        }
    }

    fn set_paused(&self, paused: bool) {
        if let Some(st) = self.inner.lock().expect("video backend mutex poisoned").as_ref() {
            st.player.set_paused(paused);
        }
    }

    fn is_playing_path(&self, path: &Path) -> bool {
        let guard = self.inner.lock().expect("video backend mutex poisoned");
        let Some(st) = guard.as_ref() else {
            return false;
        };
        st.active_path.as_deref() == Some(path) && st.player.is_ready()
    }

    fn update_settings(&self, settings: VideoSettings) {
        *self.settings.lock().expect("video settings mutex poisoned") = settings;
    }

    fn shutdown(&self) {
        self.stop();
        if let Some(tx) = self.pump_tx.lock().expect("pump tx mutex poisoned").take() {
            let _ = tx.send(PumpSignal::Shutdown);
        }
        if let Some(mut st) = self.inner.lock().expect("video backend mutex poisoned").take() {
            if let Some(handle) = st.pump_handle.take() {
                let _ = handle.join();
            }
            st.player.shutdown();
        }
        *self.shared.lock().expect("shared pump mutex poisoned") = None;
    }
}

impl Drop for RealVideoBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_pump_loop(
    rx: mpsc::Receiver<PumpSignal>,
    shared: Arc<SharedPump>,
    renderer: Arc<dyn RendererBackend>,
) {
    while let Ok(sig) = rx.recv() {
        let mut should_exit = matches!(sig, PumpSignal::Shutdown);
        while let Ok(more) = rx.try_recv() {
            if matches!(more, PumpSignal::Shutdown) {
                should_exit = true;
            }
        }
        if should_exit {
            break;
        }

        let active_guard = shared.active_stream.lock().expect("active stream lock poisoned");
        let active_id = *active_guard;
        if active_id == 0 {
            continue;
        }
        let media_key = shared
            .active_media_key
            .lock()
            .expect("media key lock poisoned")
            .clone();

        let (fg_opt, bg_opt) = {
            let mut cons = shared.consumers.lock().expect("consumers lock poisoned");
            (
                cons.fg.poll().filter(|f| f.stream_id == active_id),
                cons.bg.poll().filter(|f| f.stream_id == active_id),
            )
        };

        if let Some(fg) = fg_opt {
            let sync_backdrop = bg_opt
                .as_ref()
                .is_some_and(|bg| Arc::ptr_eq(&fg, bg) || bg.frame_seq == fg.frame_seq);
            if let Ok(input) = decoded_to_frame_input(&media_key, &fg) {
                let _ = renderer.push_video_frame(input, sync_backdrop);
            }
            if !sync_backdrop {
                if let Some(bg) = bg_opt {
                    if let Ok(bg_input) = decoded_to_frame_input(&media_key, &bg) {
                        let _ = renderer.push_video_frame(bg_input, true);
                    }
                }
            }
        } else if let Some(bg) = bg_opt {
            if let Ok(bg_input) = decoded_to_frame_input(&media_key, &bg) {
                let _ = renderer.push_video_frame(bg_input, true);
            }
        }
    }
}

/// Zero-copy [`AsRef<[u8]>`] wrapper around a pooled [`DecodedFrame`].
/// Dropping the [`FrameInput`] returns the underlying buffer straight back to [`BufferPool`].
struct ZeroCopyDecodedBytes(Arc<DecodedFrame>);

impl AsRef<[u8]> for ZeroCopyDecodedBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        match &self.0.data {
            FrameData::Cpu(cpu) => cpu.as_bytes(),
            FrameData::DmaBuf(_) => &[],
        }
    }
}

/// Converts a CPU-resident [`DecodedFrame`] into a [`FrameInput`] suitable for `bgpicker-gfx`
/// without copying or allocating pixel memory when plane alignment matches.
pub fn decoded_to_frame_input(
    media_key: &str,
    frame: &Arc<DecodedFrame>,
) -> Result<FrameInput, String> {
    let FrameData::Cpu(cpu) = &frame.data else {
        return Err("DMA-BUF frames require CPU upload when feeding FrameInput".into());
    };
    let generation = frame.frame_seq;
    match cpu.format {
        CpuPixelFormat::Nv12 => {
            let y_stride = cpu.planes.first().map(|p| p.stride).unwrap_or(cpu.width);
            let uv_stride = cpu.planes.get(1).map(|p| p.stride).unwrap_or(y_stride);
            let min_uv = cpu.width.div_ceil(2) * 2;
            if uv_stride >= min_uv {
                let raw = FrameDataBuf::new(ZeroCopyDecodedBytes(Arc::clone(frame)));
                FrameInput::from_nv12(
                    media_key,
                    generation,
                    cpu.width,
                    cpu.height,
                    y_stride,
                    uv_stride,
                    raw,
                )
                .map_err(|e| e.to_string())
            } else {
                // Handle odd-width NV12 safely by padding UV rows to even `min_uv`.
                let uv_rows = cpu.height.div_ceil(2) as usize;
                let y_bytes = (y_stride as usize) * (cpu.height as usize);
                let mut padded = Vec::with_capacity(y_bytes + (min_uv as usize) * uv_rows);
                let y_src = cpu.plane_bytes(0).unwrap_or(cpu.as_bytes());
                padded.extend_from_slice(&y_src[..y_bytes]);
                let uv_src = cpu.plane_bytes(1).unwrap_or(&[]);
                for r in 0..uv_rows {
                    let row_start = r * (uv_stride as usize);
                    let row_end = (row_start + (uv_stride as usize)).min(uv_src.len());
                    padded.extend_from_slice(&uv_src[row_start..row_end]);
                    let missing = (min_uv as usize).saturating_sub(row_end - row_start);
                    padded.resize(padded.len() + missing, 128);
                }
                FrameInput::from_nv12(
                    media_key,
                    generation,
                    cpu.width,
                    cpu.height,
                    y_stride,
                    min_uv,
                    padded,
                )
                .map_err(|e| e.to_string())
            }
        }
        CpuPixelFormat::Rgba8 => {
            let stride = cpu.planes.first().map(|p| p.stride).unwrap_or(cpu.width * 4);
            let raw = FrameDataBuf::new(ZeroCopyDecodedBytes(Arc::clone(frame)));
            FrameInput::from_rgba(media_key, generation, cpu.width, cpu.height, Some(stride), raw)
                .map_err(|e| e.to_string())
        }
        CpuPixelFormat::Bgra8 => {
            let stride = cpu.planes.first().map(|p| p.stride).unwrap_or(cpu.width * 4);
            let raw = FrameDataBuf::new(ZeroCopyDecodedBytes(Arc::clone(frame)));
            FrameInput::from_bgra(media_key, generation, cpu.width, cpu.height, Some(stride), raw)
                .map_err(|e| e.to_string())
        }
    }
}

struct LayeredVideoLayerPump {
    layer_index: usize,
    media_key: String,
    stream_id: u64,
    consumer: FrameConsumer,
}

struct LayeredVideoActive {
    scene_path: PathBuf,
    players: Vec<VideoPlayer>,
    active: Arc<AtomicBool>,
    pump_tx: Sender<PumpSignal>,
    pump_handle: Option<JoinHandle<()>>,
}

/// Manages synchronized multi-layer video decoding for layered parallax scenes.
///
/// Lazy-allocated: spawns zero threads and zero FFmpeg decoders when inactive or
/// when displaying static image layered scenes.
pub struct LayeredVideoController {
    renderer: Arc<dyn RendererBackend>,
    settings: Mutex<VideoSettings>,
    hub: Option<Arc<VideoWorkerHub>>,
    inner: Mutex<Option<LayeredVideoActive>>,
}

impl LayeredVideoController {
    pub fn new(renderer: Arc<dyn RendererBackend>, settings: VideoSettings) -> Self {
        Self::new_with_hub(renderer, settings, None)
    }

    pub fn new_with_hub(
        renderer: Arc<dyn RendererBackend>,
        settings: VideoSettings,
        hub: Option<Arc<VideoWorkerHub>>,
    ) -> Self {
        Self {
            renderer,
            settings: Mutex::new(settings),
            hub,
            inner: Mutex::new(None),
        }
    }

    pub fn update_settings(&self, settings: VideoSettings) {
        *self.settings.lock().expect("layered video settings poisoned") = settings.clone();
        if let Some(ref hub) = self.hub {
            hub.update_settings(settings);
        }
    }

    pub fn is_active(&self) -> bool {
        if let Some(ref hub) = self.hub {
            return hub.is_layered_active();
        }
        self.inner
            .lock()
            .expect("layered video mutex poisoned")
            .is_some()
    }

    pub fn is_playing_scene(&self, scene_path: &Path) -> bool {
        if let Some(ref hub) = self.hub {
            return hub.is_playing_layered(scene_path);
        }
        let guard = self.inner.lock().expect("layered video mutex poisoned");
        let Some(st) = guard.as_ref() else {
            return false;
        };
        st.scene_path == scene_path && st.players.iter().all(VideoPlayer::is_ready)
    }

    fn resolve_hw_accel(&self, cfg_video: &VideoSettings) -> HwAccelPreference {
        match std::env::var("BGPICKER_VIDEO_HW")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("cuda-first") => HwAccelPreference::CudaFirst,
            Some("cuda") => HwAccelPreference::CudaOnly,
            Some("vaapi") => HwAccelPreference::VaapiOnly,
            Some("software") => HwAccelPreference::SoftwareOnly,
            Some("auto") => HwAccelPreference::Auto,
            _ => match cfg_video.hw_accel {
                VideoHwAccelPref::CudaFirst => HwAccelPreference::CudaFirst,
                VideoHwAccelPref::Cuda => HwAccelPreference::CudaOnly,
                VideoHwAccelPref::Vaapi => HwAccelPreference::VaapiOnly,
                VideoHwAccelPref::Software => HwAccelPreference::SoftwareOnly,
                VideoHwAccelPref::Auto => {
                    if self.renderer.prefers_cuda_decode() {
                        HwAccelPreference::CudaFirst
                    } else {
                        HwAccelPreference::Auto
                    }
                }
            },
        }
    }

    /// Opens all video layers in parallel with a shared phase-locked playback clock,
    /// waits until every layer has decoded Frame 0, and returns the initial frames.
    pub fn open_and_wait(
        &self,
        scene_path: &Path,
        layers: &[(usize, PathBuf)],
        timeout: Duration,
    ) -> Result<Vec<(usize, FrameInput)>, String> {
        if let Some(ref hub) = self.hub {
            return hub.open_layered(scene_path, layers, timeout);
        }
        self.stop();
        if layers.is_empty() {
            return Ok(Vec::new());
        }

        let cfg_video = self
            .settings
            .lock()
            .expect("layered video settings poisoned")
            .clone();
        let hw_accel = self.resolve_hw_accel(&cfg_video);
        let sync_clock = Arc::new(SharedPlaybackClock::new());
        let (pump_tx, pump_rx) = mpsc::channel::<PumpSignal>();

        let mut players: Vec<VideoPlayer> = Vec::with_capacity(layers.len());
        let mut layer_pumps = Vec::with_capacity(layers.len());

        for (layer_index, path) in layers {
            let cb_tx = pump_tx.clone();
            let config = DecoderConfig {
                hw_accel,
                prefer_dmabuf: false,
                cpu_format: CpuPixelFormat::Nv12,
                sw_threads: cfg_video.sw_threads as usize,
                vaapi_device: None,
                looping: true,
                overview_open: false,
                min_ready_frames: 1,
                backdrop_seed_frames: 0,
                pace_frames: true,
                buffer_pool_size: cfg_video.buffer_pool_size.clamp(3, 32) as usize,
                sync_clock: Some(Arc::clone(&sync_clock)),
                frame_callback: Some(Arc::new(move |_target| {
                    let _ = cb_tx.send(PumpSignal::Wake);
                })),
            };
            let mut player = match VideoPlayer::new(config) {
                Ok(p) => p,
                Err(err) => {
                    for p in players {
                        p.shutdown();
                    }
                    return Err(err.to_string());
                }
            };
            let Some(consumer) = player.take_foreground() else {
                player.shutdown();
                for p in players {
                    p.shutdown();
                }
                return Err("missing foreground consumer for layered video".into());
            };
            let stream_id = player.open(path);
            let media_key = format!("layered:{layer_index}:{}", path.to_string_lossy());
            players.push(player);
            layer_pumps.push(LayeredVideoLayerPump {
                layer_index: *layer_index,
                media_key,
                stream_id,
                consumer,
            });
        }

        let deadline = Instant::now() + timeout;
        loop {
            let mut all_ready = true;
            for (player, lp) in players.iter().zip(&layer_pumps) {
                let snap = player.status();
                if snap.stream_id != lp.stream_id || !snap.ready {
                    all_ready = false;
                }
                if snap.stream_id == lp.stream_id && snap.state == PlaybackState::Error {
                    let err = snap
                        .last_error
                        .unwrap_or_else(|| "layered video decoder error".into());
                    for p in players {
                        p.shutdown();
                    }
                    return Err(err);
                }
            }
            if all_ready {
                break;
            }
            if Instant::now() >= deadline {
                for p in players {
                    p.shutdown();
                }
                return Err(format!(
                    "timed out waiting for layered video streams in {}",
                    scene_path.display()
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }

        let mut initial_frames = Vec::with_capacity(layer_pumps.len());
        for lp in &mut layer_pumps {
            let Some(decoded) = lp.consumer.latest().filter(|f| f.stream_id == lp.stream_id) else {
                for p in players {
                    p.shutdown();
                }
                return Err(format!(
                    "layered video layer {} became ready without an initial frame",
                    lp.layer_index
                ));
            };
            match decoded_to_frame_input(&lp.media_key, &decoded) {
                Ok(frame) => initial_frames.push((lp.layer_index, frame)),
                Err(err) => {
                    for p in players {
                        p.shutdown();
                    }
                    return Err(err);
                }
            }
        }

        let active = Arc::new(AtomicBool::new(false));
        let pump_active = Arc::clone(&active);
        let pump_renderer = Arc::clone(&self.renderer);
        let pump_handle = match thread::Builder::new()
            .name("bgpicker-layered-video".into())
            .spawn(move || {
                run_layered_pump_loop(pump_rx, pump_active, layer_pumps, pump_renderer)
            }) {
            Ok(h) => h,
            Err(e) => {
                for p in players {
                    p.shutdown();
                }
                return Err(format!("failed to spawn layered video pump thread: {e}"));
            }
        };

        *self.inner.lock().expect("layered video mutex poisoned") = Some(LayeredVideoActive {
            scene_path: scene_path.to_path_buf(),
            players,
            active,
            pump_tx,
            pump_handle: Some(pump_handle),
        });

        Ok(initial_frames)
    }

    pub fn activate(&self) {
        if let Some(ref hub) = self.hub {
            hub.activate_layered();
            return;
        }
        if let Some(st) = self
            .inner
            .lock()
            .expect("layered video mutex poisoned")
            .as_ref()
        {
            st.active.store(true, Ordering::Release);
            let _ = st.pump_tx.send(PumpSignal::Wake);
        }
    }

    pub fn set_paused(&self, paused: bool) {
        if let Some(ref hub) = self.hub {
            hub.set_paused(paused);
            return;
        }
        if let Some(st) = self
            .inner
            .lock()
            .expect("layered video mutex poisoned")
            .as_ref()
        {
            for player in &st.players {
                player.set_paused(paused);
            }
            if !paused {
                let _ = st.pump_tx.send(PumpSignal::Wake);
            }
        }
    }

    pub fn stop(&self) {
        if let Some(ref hub) = self.hub {
            hub.stop_layered();
            return;
        }
        let taken = self
            .inner
            .lock()
            .expect("layered video mutex poisoned")
            .take();
        if let Some(mut st) = taken {
            st.active.store(false, Ordering::Release);
            let _ = st.pump_tx.send(PumpSignal::Shutdown);
            if let Some(handle) = st.pump_handle.take() {
                let _ = handle.join();
            }
            for player in st.players {
                player.shutdown();
            }
        }
    }

    pub fn shutdown(&self) {
        self.stop();
        if let Some(ref hub) = self.hub {
            hub.terminate_worker();
        }
    }
}

impl Drop for LayeredVideoController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_layered_pump_loop(
    rx: mpsc::Receiver<PumpSignal>,
    active: Arc<AtomicBool>,
    mut layers: Vec<LayeredVideoLayerPump>,
    renderer: Arc<dyn RendererBackend>,
) {
    while let Ok(sig) = rx.recv() {
        let mut should_exit = matches!(sig, PumpSignal::Shutdown);
        while let Ok(more) = rx.try_recv() {
            if matches!(more, PumpSignal::Shutdown) {
                should_exit = true;
            }
        }
        if should_exit {
            break;
        }
        if !active.load(Ordering::Acquire) {
            continue;
        }

        let mut batch = Vec::with_capacity(layers.len());
        let mut seen = vec![false; layers.len()];
        for (idx, lp) in layers.iter_mut().enumerate() {
            if let Some(decoded) = lp.consumer.poll().filter(|f| f.stream_id == lp.stream_id) {
                if let Ok(frame) = decoded_to_frame_input(&lp.media_key, &decoded) {
                    batch.push((lp.layer_index, frame));
                    seen[idx] = true;
                }
            }
        }
        // Coalesce sibling layers arriving within a 2 ms cadence window so a 2-layer
        // 24 fps scene triggers 24 composites/sec instead of 48.
        if !batch.is_empty() && batch.len() < layers.len() {
            let coalesce_deadline = Instant::now() + Duration::from_millis(2);
            while batch.len() < layers.len() {
                let remaining = coalesce_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match rx.recv_timeout(remaining) {
                    Ok(PumpSignal::Shutdown) => {
                        should_exit = true;
                        break;
                    }
                    Ok(PumpSignal::Wake) => {
                        while let Ok(more) = rx.try_recv() {
                            if matches!(more, PumpSignal::Shutdown) {
                                should_exit = true;
                            }
                        }
                        for (idx, lp) in layers.iter_mut().enumerate() {
                            if !seen[idx] {
                                if let Some(decoded) =
                                    lp.consumer.poll().filter(|f| f.stream_id == lp.stream_id)
                                {
                                    if let Ok(frame) =
                                        decoded_to_frame_input(&lp.media_key, &decoded)
                                    {
                                        batch.push((lp.layer_index, frame));
                                        seen[idx] = true;
                                    }
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        if !batch.is_empty() {
            let _ = renderer.push_layered_video_frames(batch);
        }
        if should_exit {
            break;
        }
    }
}
