//! Lightweight `cava` raw 16-bit audio stream feeder for layered wallpaper visualizer.
//!
//! Spawns `cava -p /proc/self/fd/<memfd>` with zero temp files and `PR_SET_PDEATHSIG`
//! cleanup, deduplicates unchanged/silent frames so idle CPU/GPU usage stays ~0%, and
//! pushes live bar arrays directly to [`RendererBackend::push_visualizer_frame`].

use std::ffi::CString;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bgpicker_core::VisualizerSettings;

use crate::renderer::RendererBackend;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CavaStreamConfig {
    pub bars: usize,
    pub framerate: u32,
    pub channels: String,
    pub noise_reduction: u32,
    pub autosens: bool,
    pub sensitivity: u32,
    pub lower_cutoff_freq: u32,
    pub higher_cutoff_freq: u32,
}

impl CavaStreamConfig {
    pub fn from_settings(cfg: &VisualizerSettings, logical_width: u32) -> Self {
        let bars = if cfg.bars > 0 {
            (cfg.bars as usize).clamp(4, 512)
        } else {
            let w = if logical_width > 0 {
                logical_width as f32
            } else {
                1600.0
            };
            let usable = (w - 2.0 * cfg.padding_x).max(32.0);
            let step = (cfg.bar_width + cfg.bar_gap).max(1.5);
            (((usable + cfg.bar_gap) / step).floor() as usize).clamp(4, 512)
        };
        Self {
            bars,
            framerate: cfg.framerate.clamp(10, 240),
            channels: if cfg.channels.eq_ignore_ascii_case("stereo") {
                "stereo".to_string()
            } else {
                "mono".to_string()
            },
            noise_reduction: cfg.noise_reduction.clamp(0, 100),
            autosens: cfg.autosens,
            sensitivity: cfg.sensitivity.clamp(10, 500),
            lower_cutoff_freq: cfg.lower_cutoff_freq.clamp(20, 2000),
            higher_cutoff_freq: cfg
                .higher_cutoff_freq
                .clamp(cfg.lower_cutoff_freq.clamp(20, 2000) + 500, 22000),
        }
    }

    fn to_ini(&self) -> String {
        format!(
            "[general]\n\
             bars = {}\n\
             framerate = {}\n\
             autosens = {}\n\
             sensitivity = {}\n\
             lower_cutoff_freq = {}\n\
             higher_cutoff_freq = {}\n\
             sleep_timer = 3\n\
             \n\
             [input]\n\
             source = auto\n\
             \n\
             [output]\n\
             method = raw\n\
             raw_target = /dev/stdout\n\
             data_format = binary\n\
             bit_format = 16bit\n\
             channels = {}\n\
             \n\
             [smoothing]\n\
             noise_reduction = {}\n",
            self.bars,
            self.framerate,
            if self.autosens { 1 } else { 0 },
            self.sensitivity,
            self.lower_cutoff_freq,
            self.higher_cutoff_freq,
            self.channels,
            self.noise_reduction,
        )
    }
}

struct RunningStream {
    cfg: CavaStreamConfig,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    resume_flush: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<JoinHandle<()>>,
}

impl RunningStream {
    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(ref mut child) = *guard {
                let _ = child.kill();
            }
        }
        if let Some(join) = self.thread.take() {
            let _ = join.join();
        }
    }
}

/// Manages the lifecycle of the optional `cava` raw-binary audio subprocess.
pub struct VisualizerFeeder {
    renderer: Arc<dyn RendererBackend>,
    running: Option<RunningStream>,
    desired_cfg: Option<CavaStreamConfig>,
    paused: bool,
}

impl VisualizerFeeder {
    pub fn new(renderer: Arc<dyn RendererBackend>) -> Self {
        Self {
            renderer,
            running: None,
            desired_cfg: None,
            paused: false,
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        // Keep `cava` alive while paused so its `autosens` gain and smoothing envelope
        // stay warm and never drop to zero when leaving fullscreen; simply gate GPU pushes.
        if let Some(ref stream) = self.running {
            stream.paused.store(paused, Ordering::Release);
            if !paused {
                stream.resume_flush.store(true, Ordering::Release);
            }
        } else if !paused {
            if let Some(cfg) = self.desired_cfg.clone() {
                self.start_stream(cfg);
            }
        }
    }

    pub fn ensure_running(&mut self, cfg: CavaStreamConfig) {
        self.desired_cfg = Some(cfg.clone());
        self.start_stream(cfg);
    }

    fn start_stream(&mut self, cfg: CavaStreamConfig) {
        if let Some(ref cur) = self.running {
            if cur.cfg == cfg {
                cur.paused.store(self.paused, Ordering::Release);
                return;
            }
        }
        self.stop_running_only();

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(self.paused));
        let resume_flush = Arc::new(AtomicBool::new(false));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);
        let resume_bg = Arc::clone(&resume_flush);
        let child_bg = Arc::clone(&child_slot);
        let renderer = Arc::clone(&self.renderer);
        let cfg_bg = cfg.clone();

        match thread::Builder::new()
            .name("bgpicker-cava".into())
            .spawn(move || feeder_loop(cfg_bg, stop_bg, paused_bg, resume_bg, child_bg, renderer))
        {
            Ok(handle) => {
                self.running = Some(RunningStream {
                    cfg,
                    stop,
                    paused,
                    resume_flush,
                    child: child_slot,
                    thread: Some(handle),
                });
            }
            Err(err) => {
                log::warn!("BgPicker: failed to spawn cava feeder thread: {err}");
            }
        }
    }

    fn stop_running_only(&mut self) {
        if let Some(stream) = self.running.take() {
            stream.stop();
        }
    }

    pub fn stop(&mut self) {
        self.desired_cfg = None;
        self.stop_running_only();
    }
}

impl Drop for VisualizerFeeder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn create_memfd_config(ini: &str) -> Result<i32, String> {
    let name = CString::new("bgpicker-cava-cfg").map_err(|e| e.to_string())?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), 0) };
    if fd < 0 {
        return Err(format!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let bytes = ini.as_bytes();
    let mut written = 0usize;
    while written < bytes.len() {
        let n = unsafe {
            libc::write(
                fd,
                bytes[written..].as_ptr().cast::<libc::c_void>(),
                bytes.len() - written,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            unsafe { libc::close(fd) };
            return Err(format!("memfd write failed: {err}"));
        }
        written += n as usize;
    }
    if unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("memfd lseek failed: {err}"));
    }
    Ok(fd)
}

fn spawn_cava_child(cfg: &CavaStreamConfig) -> Result<Child, String> {
    let ini = cfg.to_ini();
    let cfg_fd = create_memfd_config(&ini)?;
    let cfg_path = format!("/proc/self/fd/{cfg_fd}");

    let mut cmd = Command::new("cava");
    cmd.arg("-p")
        .arg(&cfg_path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());

    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }

    let res = cmd.spawn();
    unsafe { libc::close(cfg_fd) };
    res.map_err(|e| format!("failed to spawn cava: {e}"))
}

fn feeder_loop(
    cfg: CavaStreamConfig,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    resume_flush: Arc<AtomicBool>,
    child_slot: Arc<Mutex<Option<Child>>>,
    renderer: Arc<dyn RendererBackend>,
) {
    let bars = cfg.bars;
    let frame_bytes = bars * 2;
    let mut raw = vec![0u8; frame_bytes];
    let mut parsed = vec![0u16; bars];
    let mut last_pushed: Vec<u16> = Vec::new();

    // Push an initial zero frame so idle bar heads appear immediately.
    if !paused.load(Ordering::Acquire) {
        let _ = renderer.push_visualizer_frame(Arc::from(vec![0u16; bars]));
    }

    while !stop.load(Ordering::SeqCst) {
        let mut child = match spawn_cava_child(&cfg) {
            Ok(c) => c,
            Err(err) => {
                log::warn!("BgPicker: {err}");
                for _ in 0..20 {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };

        if let Ok(mut guard) = child_slot.lock() {
            *guard = Some(child);
        }

        while !stop.load(Ordering::SeqCst) {
            if stdout.read_exact(&mut raw).is_err() {
                break;
            }
            if paused.load(Ordering::Acquire) {
                continue;
            }
            for i in 0..bars {
                parsed[i] = u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]);
            }

            let force_push = resume_flush.swap(false, Ordering::AcqRel);
            let changed = force_push
                || last_pushed.len() != parsed.len()
                || parsed
                    .iter()
                    .zip(last_pushed.iter())
                    .any(|(&a, &b)| a.abs_diff(b) > 24);
            if changed {
                last_pushed.clear();
                last_pushed.extend_from_slice(&parsed);
                let _ = renderer.push_visualizer_frame(Arc::from(parsed.as_slice()));
            }
        }

        if let Ok(mut guard) = child_slot.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }

        if stop.load(Ordering::SeqCst) {
            break;
        }
        // Clear bars on unexpected exit and retry after 1s.
        let zeros = vec![0u16; bars];
        if last_pushed != zeros {
            last_pushed = zeros.clone();
            let _ = renderer.push_visualizer_frame(Arc::from(zeros));
        }
        for _ in 0..10 {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}
