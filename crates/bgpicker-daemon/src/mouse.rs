//! Experimental global pointer-X parallax tracker combining Linux `evdev`
//! (global relative mouse + touchpad deltas while over any window) with
//! Wayland `wl_pointer` absolute calibration whenever the cursor crosses the desktop.
//!
//! Zero threads and zero file descriptors are opened while disabled (`follow = "column"`).

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bgpicker_gfx::PointerCalibrationCb;

use crate::renderer::RendererBackend;

const EV_SYN: u16 = 0x00;
const SYN_REPORT: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const BTN_TOUCH: u16 = 0x14a;
const EV_REL: u16 = 0x02;
const REL_X: u16 = 0x00;
const EV_ABS: u16 = 0x03;
const ABS_X: u16 = 0x00;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_TRACKING_ID: u16 = 0x39;

const PUSH_MIN_INTERVAL: Duration = Duration::from_millis(12);
const RESCAN_INTERVAL: Duration = Duration::from_secs(5);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

const fn ior(ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    ((2u64 << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)) as libc::c_ulong
}

const fn eviocgbit(ev: u8, len: usize) -> libc::c_ulong {
    ior(b'E', 0x20 + ev, len)
}

const fn eviocgabs(abs: u8) -> libc::c_ulong {
    ior(b'E', 0x40 + abs, std::mem::size_of::<InputAbsInfo>())
}

#[inline]
fn test_bit(bits: &[u8], bit: usize) -> bool {
    let byte = bit / 8;
    let mask = 1u8 << (bit % 8);
    bits.get(byte).is_some_and(|b| (*b & mask) != 0)
}

#[derive(Debug, Clone, Copy)]
enum PointerDeviceKind {
    RelativeMouse,
    Touchpad { span_x: f32, use_mt: bool },
}

struct OpenEvdev {
    fd: libc::c_int,
    kind: PointerDeviceKind,
    mt_slot: i32,
    prev_abs_x: Option<i32>,
    pending_rel_x: i32,
    pending_abs_x: Option<i32>,
}

impl Drop for OpenEvdev {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

fn probe_evdev_device(path: &Path) -> Option<OpenEvdev> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }

    let mut ev_bits = [0u8; 4];
    let rc = unsafe { libc::ioctl(fd, eviocgbit(0, ev_bits.len()), ev_bits.as_mut_ptr()) };
    if rc < 0 {
        unsafe { libc::close(fd) };
        return None;
    }

    // Prefer relative mouse axis (`EV_REL` + `REL_X`).
    if test_bit(&ev_bits, EV_REL as usize) {
        let mut rel_bits = [0u8; 4];
        let rc_rel = unsafe {
            libc::ioctl(
                fd,
                eviocgbit(EV_REL as u8, rel_bits.len()),
                rel_bits.as_mut_ptr(),
            )
        };
        if rc_rel >= 0 && test_bit(&rel_bits, REL_X as usize) {
            return Some(OpenEvdev {
                fd,
                kind: PointerDeviceKind::RelativeMouse,
                mt_slot: 0,
                prev_abs_x: None,
                pending_rel_x: 0,
                pending_abs_x: None,
            });
        }
    }

    // Support touchpads (`EV_ABS` + `BTN_TOUCH` + `ABS_MT_POSITION_X` or `ABS_X`).
    if test_bit(&ev_bits, EV_ABS as usize) && test_bit(&ev_bits, EV_KEY as usize) {
        let mut key_bits = [0u8; 96];
        let mut abs_bits = [0u8; 8];
        let rc_key = unsafe {
            libc::ioctl(
                fd,
                eviocgbit(EV_KEY as u8, key_bits.len()),
                key_bits.as_mut_ptr(),
            )
        };
        let rc_abs = unsafe {
            libc::ioctl(
                fd,
                eviocgbit(EV_ABS as u8, abs_bits.len()),
                abs_bits.as_mut_ptr(),
            )
        };
        if rc_key >= 0 && rc_abs >= 0 && test_bit(&key_bits, BTN_TOUCH as usize) {
            let (use_mt, abs_code) = if test_bit(&abs_bits, ABS_MT_POSITION_X as usize) {
                (true, ABS_MT_POSITION_X as u8)
            } else if test_bit(&abs_bits, ABS_X as usize) {
                (false, ABS_X as u8)
            } else {
                unsafe { libc::close(fd) };
                return None;
            };
            let mut info = InputAbsInfo::default();
            let rc_info = unsafe { libc::ioctl(fd, eviocgabs(abs_code), &mut info) };
            let span = if rc_info >= 0 && info.maximum > info.minimum {
                (info.maximum - info.minimum) as f32
            } else {
                1000.0
            };
            return Some(OpenEvdev {
                fd,
                kind: PointerDeviceKind::Touchpad {
                    span_x: span.max(1.0),
                    use_mt,
                },
                mt_slot: 0,
                prev_abs_x: None,
                pending_rel_x: 0,
                pending_abs_x: None,
            });
        }
    }

    unsafe { libc::close(fd) };
    None
}

fn scan_pointer_devices() -> Vec<OpenEvdev> {
    let mut devices = Vec::new();
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return devices;
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"))
        })
        .collect();
    paths.sort();
    for path in paths {
        if let Some(dev) = probe_evdev_device(&path) {
            devices.push(dev);
        }
    }
    devices
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseTrackerConfig {
    pub sensitivity: f32,
    pub smooth_ms: u32,
}

impl Default for MouseTrackerConfig {
    fn default() -> Self {
        Self {
            sensitivity: 1.0,
            smooth_ms: 120,
        }
    }
}

struct SharedPointerState {
    x_bits: AtomicU32,
    paused: AtomicBool,
    sensitivity_bits: AtomicU32,
    smooth_ms: AtomicU32,
    last_push: Mutex<(Instant, f32)>,
}

impl SharedPointerState {
    fn new(cfg: MouseTrackerConfig) -> Self {
        Self {
            x_bits: AtomicU32::new(0.5_f32.to_bits()),
            paused: AtomicBool::new(false),
            sensitivity_bits: AtomicU32::new(cfg.sensitivity.clamp(0.1, 5.0).to_bits()),
            smooth_ms: AtomicU32::new(cfg.smooth_ms.clamp(0, 1000)),
            last_push: Mutex::new((Instant::now() - Duration::from_secs(1), -1.0)),
        }
    }

    fn current_x(&self) -> f32 {
        f32::from_bits(self.x_bits.load(Ordering::Acquire)).clamp(0.0, 1.0)
    }

    fn set_x(&self, x: f32) -> f32 {
        let clamped = x.clamp(0.0, 1.0);
        self.x_bits.store(clamped.to_bits(), Ordering::Release);
        clamped
    }

    fn apply_delta(&self, delta_norm: f32) -> f32 {
        let mut prev_bits = self.x_bits.load(Ordering::Acquire);
        loop {
            let next = (f32::from_bits(prev_bits) + delta_norm).clamp(0.0, 1.0);
            let next_bits = next.to_bits();
            match self.x_bits.compare_exchange_weak(
                prev_bits,
                next_bits,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(actual) => prev_bits = actual,
            }
        }
    }

    fn sensitivity(&self) -> f32 {
        f32::from_bits(self.sensitivity_bits.load(Ordering::Acquire)).clamp(0.1, 5.0)
    }

    fn smooth_ms(&self) -> u32 {
        self.smooth_ms.load(Ordering::Acquire)
    }

    fn maybe_push(&self, renderer: &Arc<dyn RendererBackend>, x_norm: f32, force: bool) {
        if self.paused.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let mut guard = self.last_push.lock().unwrap();
        let (last_t, last_x) = *guard;
        if !force
            && ((x_norm - last_x).abs() < 0.0008
                || now.saturating_duration_since(last_t) < PUSH_MIN_INTERVAL)
        {
            return;
        }
        *guard = (now, x_norm);
        drop(guard);
        let dur = self.smooth_ms();
        let _ = renderer.set_progress(None, x_norm, Some(dur));
    }
}

struct RunningTracker {
    stop: Arc<AtomicBool>,
    shared: Arc<SharedPointerState>,
    thread: Option<JoinHandle<()>>,
}

impl RunningTracker {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Lifecycle manager for experimental mouse-X parallax tracking.
pub struct MouseParallaxTracker {
    renderer: Arc<dyn RendererBackend>,
    cfg: MouseTrackerConfig,
    paused: bool,
    running: Option<RunningTracker>,
}

impl MouseParallaxTracker {
    pub fn new(renderer: Arc<dyn RendererBackend>, cfg: MouseTrackerConfig) -> Self {
        Self {
            renderer,
            cfg,
            paused: false,
            running: None,
        }
    }

    pub fn update_config(&mut self, cfg: MouseTrackerConfig) {
        self.cfg = cfg;
        if let Some(ref running) = self.running {
            running
                .shared
                .sensitivity_bits
                .store(cfg.sensitivity.clamp(0.1, 5.0).to_bits(), Ordering::Release);
            running
                .shared
                .smooth_ms
                .store(cfg.smooth_ms.clamp(0, 1000), Ordering::Release);
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if let Some(ref running) = self.running {
            running.shared.paused.store(paused, Ordering::Release);
            if !paused {
                let x = running.shared.current_x();
                running.shared.maybe_push(&self.renderer, x, true);
            }
        }
    }

    pub fn ensure_running(&mut self) {
        if self.running.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(SharedPointerState::new(self.cfg));
        shared.paused.store(self.paused, Ordering::Release);

        // Register drift-free `wl_pointer` calibration callback on wallpaper surfaces.
        let cb_shared = Arc::clone(&shared);
        let cb_renderer = Arc::clone(&self.renderer);
        let cb = PointerCalibrationCb(Arc::new(move |x_norm| {
            let calibrated = cb_shared.set_x(x_norm);
            cb_shared.maybe_push(&cb_renderer, calibrated, false);
        }));
        let _ = self.renderer.set_pointer_callback(Some(cb));

        let worker_stop = Arc::clone(&stop);
        let worker_shared = Arc::clone(&shared);
        let worker_renderer = Arc::clone(&self.renderer);
        let thread = thread::Builder::new()
            .name("bgpicker-mouse".into())
            .spawn(move || run_evdev_loop(worker_stop, worker_shared, worker_renderer))
            .ok();

        self.running = Some(RunningTracker {
            stop,
            shared,
            thread,
        });
    }

    pub fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = self.renderer.set_pointer_callback(None);
            running.stop();
        }
    }
}

impl Drop for MouseParallaxTracker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn current_logical_width(renderer: &Arc<dyn RendererBackend>) -> f32 {
    renderer
        .snapshots()
        .into_iter()
        .map(|o| o.wallpaper.logical_size.0)
        .max()
        .filter(|&w| w > 0)
        .unwrap_or(1706) as f32
}

fn run_evdev_loop(
    stop: Arc<AtomicBool>,
    shared: Arc<SharedPointerState>,
    renderer: Arc<dyn RendererBackend>,
) {
    let mut devices = scan_pointer_devices();
    if devices.is_empty() {
        log::info!(
            "BgPicker: no readable /dev/input/event* pointer devices found; mouse parallax will use wl_pointer over desktop surfaces"
        );
    }
    let mut last_scan = Instant::now();
    let mut logical_w = current_logical_width(&renderer);
    let mut event_buf = [InputEvent::default(); 64];

    while !stop.load(Ordering::Acquire) {
        if last_scan.elapsed() >= RESCAN_INTERVAL {
            logical_w = current_logical_width(&renderer);
            if devices.is_empty() {
                devices = scan_pointer_devices();
            }
            last_scan = Instant::now();
        }

        if devices.is_empty() {
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let mut pfds: Vec<libc::pollfd> = devices
            .iter()
            .map(|d| libc::pollfd {
                fd: d.fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 200) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        if rc == 0 {
            continue;
        }

        let sens = shared.sensitivity();
        let mut need_rescan = false;
        let mut delta_total = 0.0_f32;

        for (dev, pfd) in devices.iter_mut().zip(pfds.iter()) {
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                need_rescan = true;
                continue;
            }
            if (pfd.revents & libc::POLLIN) == 0 {
                continue;
            }
            loop {
                let bytes = std::mem::size_of_val(&event_buf);
                let n = unsafe {
                    libc::read(
                        dev.fd,
                        event_buf.as_mut_ptr().cast::<libc::c_void>(),
                        bytes,
                    )
                };
                if n <= 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::WouldBlock
                        && err.kind() != std::io::ErrorKind::Interrupted
                    {
                        need_rescan = true;
                    }
                    break;
                }
                let count = (n as usize) / std::mem::size_of::<InputEvent>();
                for ev in &event_buf[..count] {
                    delta_total += process_evdev_event(dev, *ev, logical_w, sens);
                }
            }
        }

        if delta_total.abs() > 1e-6 {
            let next_x = shared.apply_delta(delta_total);
            shared.maybe_push(&renderer, next_x, false);
        }

        if need_rescan {
            devices = scan_pointer_devices();
            last_scan = Instant::now();
        }
    }
}

fn process_evdev_event(
    dev: &mut OpenEvdev,
    ev: InputEvent,
    logical_w: f32,
    sensitivity: f32,
) -> f32 {
    match dev.kind {
        PointerDeviceKind::RelativeMouse => match (ev.type_, ev.code) {
            (EV_REL, REL_X) => {
                dev.pending_rel_x = dev.pending_rel_x.saturating_add(ev.value);
                0.0
            }
            (EV_SYN, SYN_REPORT) => {
                let dx = std::mem::take(&mut dev.pending_rel_x);
                if dx != 0 {
                    (dx as f32 / (logical_w * 0.85).max(320.0)) * sensitivity
                } else {
                    0.0
                }
            }
            _ => 0.0,
        },
        PointerDeviceKind::Touchpad { span_x, use_mt } => match (ev.type_, ev.code) {
            (EV_KEY, BTN_TOUCH) if ev.value == 0 => {
                dev.prev_abs_x = None;
                dev.pending_abs_x = None;
                0.0
            }
            (EV_ABS, ABS_MT_SLOT) if use_mt => {
                dev.mt_slot = ev.value;
                0.0
            }
            (EV_ABS, ABS_MT_TRACKING_ID) if use_mt && dev.mt_slot == 0 && ev.value < 0 => {
                dev.prev_abs_x = None;
                dev.pending_abs_x = None;
                0.0
            }
            (EV_ABS, ABS_MT_POSITION_X) if use_mt && dev.mt_slot == 0 => {
                dev.pending_abs_x = Some(ev.value);
                0.0
            }
            (EV_ABS, ABS_X) if !use_mt => {
                dev.pending_abs_x = Some(ev.value);
                0.0
            }
            (EV_SYN, SYN_REPORT) => {
                if let Some(cur) = dev.pending_abs_x.take() {
                    let delta = match dev.prev_abs_x {
                        Some(prev) => ((cur - prev) as f32 / span_x) * 1.2 * sensitivity,
                        None => 0.0,
                    };
                    dev.prev_abs_x = Some(cur);
                    delta
                } else {
                    0.0
                }
            }
            _ => 0.0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_mouse_events_accumulate_and_flush_on_syn_report() {
        let mut dev = OpenEvdev {
            fd: -1,
            kind: PointerDeviceKind::RelativeMouse,
            mt_slot: 0,
            prev_abs_x: None,
            pending_rel_x: 0,
            pending_abs_x: None,
        };
        let rel = |v| InputEvent {
            type_: EV_REL,
            code: REL_X,
            value: v,
            ..Default::default()
        };
        let syn = InputEvent {
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
            ..Default::default()
        };
        assert_eq!(process_evdev_event(&mut dev, rel(50), 1000.0, 1.0), 0.0);
        assert_eq!(process_evdev_event(&mut dev, rel(35), 1000.0, 1.0), 0.0);
        let d = process_evdev_event(&mut dev, syn, 1000.0, 1.0);
        assert!((d - 0.1).abs() < 1e-5, "expected 0.1, got {d}");
    }

    #[test]
    fn touchpad_lift_resets_anchor_without_jump() {
        let mut dev = OpenEvdev {
            fd: -1,
            kind: PointerDeviceKind::Touchpad {
                span_x: 1000.0,
                use_mt: true,
            },
            mt_slot: 0,
            prev_abs_x: None,
            pending_rel_x: 0,
            pending_abs_x: None,
        };
        let syn = InputEvent {
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
            ..Default::default()
        };
        let pos = |v| InputEvent {
            type_: EV_ABS,
            code: ABS_MT_POSITION_X,
            value: v,
            ..Default::default()
        };
        let lift = InputEvent {
            type_: EV_ABS,
            code: ABS_MT_TRACKING_ID,
            value: -1,
            ..Default::default()
        };
        // First touch down does not jump.
        process_evdev_event(&mut dev, pos(200), 1000.0, 1.0);
        assert_eq!(process_evdev_event(&mut dev, syn, 1000.0, 1.0), 0.0);
        // Move +100 produces positive delta.
        process_evdev_event(&mut dev, pos(300), 1000.0, 1.0);
        let d = process_evdev_event(&mut dev, syn, 1000.0, 1.0);
        assert!((d - 0.12).abs() < 1e-5, "expected 0.12, got {d}");
        // Lift and touch down elsewhere produces zero jump.
        process_evdev_event(&mut dev, lift, 1000.0, 1.0);
        process_evdev_event(&mut dev, pos(800), 1000.0, 1.0);
        assert_eq!(process_evdev_event(&mut dev, syn, 1000.0, 1.0), 0.0);
    }
}
