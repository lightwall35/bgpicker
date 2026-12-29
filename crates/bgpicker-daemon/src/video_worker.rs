//! Isolated on-demand video decoder subprocess (`bgpicker-video-worker`) with
//! zero-copy `memfd` shared-memory frame rings and idle grace-period teardown.
//!
//! Keeping FFmpeg + CUDA/VAAPI decoding inside a short-lived child process ensures
//! that switching back to a static wallpaper (after the configurable idle grace period
//! or immediately on `bgpickerctl clear-cache`) lets the OS reclaim 100% of NVIDIA CUDA
//! driver VRAM (~250–400 MiB) and FFmpeg host memory (~150–250 MiB).

use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bgpicker_core::{VideoHwAccelPref, VideoSettings};
use bgpicker_gfx::{FrameDataBuf, FrameInput};
use bgpicker_video::{
    CpuPixelFormat, DecodedFrame, DecoderConfig, FrameConsumer, FrameData, HwAccelPreference,
    PlaybackState, SharedPlaybackClock, VideoPlayer,
};
use serde::{Deserialize, Serialize};

use crate::renderer::RendererBackend;
use crate::video::{VideoBackend, VideoReadyFrame};

const RING_SLOTS: usize = 3;
const MAX_IPC_PAYLOAD: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Zero-copy `mmap` wrapper around an anonymous `memfd`
// ---------------------------------------------------------------------------

pub(crate) struct SharedMemMap {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: `SharedMemMap` points to a kernel-managed `MAP_SHARED` `memfd` region
// whose backing stays valid for the lifetime of the `Arc<SharedMemMap>`.
unsafe impl Send for SharedMemMap {}
unsafe impl Sync for SharedMemMap {}

impl SharedMemMap {
    fn map_fd(fd: RawFd, len: usize, writable: bool) -> Result<Self, String> {
        if len == 0 {
            return Err("cannot mmap zero-length memfd".into());
        }
        let prot = if writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Self {
            ptr: ptr.cast::<u8>(),
            len,
        })
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for SharedMemMap {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
            }
        }
    }
}

struct SharedSlotSlice {
    map: Arc<SharedMemMap>,
    offset: usize,
    len: usize,
}

impl AsRef<[u8]> for SharedSlotSlice {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.map.as_slice()[self.offset..self.offset + self.len]
    }
}

struct RingMapping {
    map: Arc<SharedMemMap>,
    slot_bytes: usize,
}

impl RingMapping {
    fn frame_input(&self, media_key: &str, meta: &FrameMeta) -> Result<FrameInput, String> {
        let slot_idx = meta.slot_idx as usize;
        let offset = slot_idx
            .checked_mul(self.slot_bytes)
            .ok_or_else(|| "ring slot offset overflow".to_string())?;
        let end = offset
            .checked_add(meta.byte_len)
            .ok_or_else(|| "ring slot end overflow".to_string())?;
        if end > self.map.len {
            return Err(format!(
                "ring frame out of bounds: {offset}..{end} > {}",
                self.map.len
            ));
        }
        let buf = FrameDataBuf::new(SharedSlotSlice {
            map: Arc::clone(&self.map),
            offset,
            len: meta.byte_len,
        });
        match meta.format {
            WirePixelFormat::Nv12 => FrameInput::from_nv12(
                media_key,
                meta.frame_seq,
                meta.width,
                meta.height,
                meta.y_stride,
                meta.uv_stride,
                buf,
            )
            .map_err(|e| e.to_string()),
            WirePixelFormat::Rgba8 => FrameInput::from_rgba(
                media_key,
                meta.frame_seq,
                meta.width,
                meta.height,
                Some(meta.y_stride),
                buf,
            )
            .map_err(|e| e.to_string()),
            WirePixelFormat::Bgra8 => FrameInput::from_bgra(
                media_key,
                meta.frame_seq,
                meta.width,
                meta.height,
                Some(meta.y_stride),
                buf,
            )
            .map_err(|e| e.to_string()),
        }
    }
}

fn create_memfd(name: &str, size: usize) -> Result<OwnedFd, String> {
    let c_name = CString::new(name).map_err(|e| e.to_string())?;
    let fd = unsafe { libc::memfd_create(c_name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) };
    if rc < 0 {
        return Err(format!(
            "ftruncate({size}) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(owned)
}

// ---------------------------------------------------------------------------
// Framed Unix socket transport with optional SCM_RIGHTS FD passing
// ---------------------------------------------------------------------------

fn send_framed<T: Serialize>(fd: RawFd, msg: &T, attach_fd: Option<RawFd>) -> Result<(), String> {
    let payload = serde_json::to_vec(msg).map_err(|e| format!("serialize worker msg: {e}"))?;
    if payload.len() > MAX_IPC_PAYLOAD {
        return Err("worker IPC payload too large".into());
    }
    let mut header = [0u8; 4];
    header.copy_from_slice(&(payload.len() as u32).to_le_bytes());

    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&payload);

    let mut offset = 0usize;
    let mut fd_to_send = attach_fd;
    while offset < frame.len() {
        let mut iov = libc::iovec {
            iov_base: frame[offset..].as_ptr() as *mut libc::c_void,
            iov_len: frame.len() - offset,
        };
        let mut cmsg_buf = [0u8; unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize];
        let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
        msghdr.msg_iov = &mut iov;
        msghdr.msg_iovlen = 1;

        if let Some(send_fd) = fd_to_send {
            msghdr.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
            msghdr.msg_controllen = cmsg_buf.len();
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msghdr);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
                std::ptr::copy_nonoverlapping(
                    (&send_fd as *const RawFd).cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    std::mem::size_of::<RawFd>(),
                );
            }
        }

        let n = unsafe { libc::sendmsg(fd, &msghdr, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("sendmsg failed: {err}"));
        }
        if n == 0 {
            return Err("worker IPC peer closed during send".into());
        }
        offset += n as usize;
        fd_to_send = None;
    }
    Ok(())
}

fn recv_exact_with_fd(fd: RawFd, buf: &mut [u8], out_fd: &mut Option<OwnedFd>) -> Result<bool, String> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let mut iov = libc::iovec {
            iov_base: buf[offset..].as_mut_ptr().cast::<libc::c_void>(),
            iov_len: buf.len() - offset,
        };
        let mut cmsg_buf = [0u8; unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize];
        let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
        msghdr.msg_iov = &mut iov;
        msghdr.msg_iovlen = 1;
        msghdr.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
        msghdr.msg_controllen = cmsg_buf.len();

        let n = unsafe { libc::recvmsg(fd, &mut msghdr, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("recvmsg failed: {err}"));
        }
        if n == 0 {
            if offset == 0 {
                return Ok(false);
            }
            return Err("unexpected EOF mid-message".into());
        }
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msghdr);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let mut received: RawFd = -1;
                    std::ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cmsg),
                        (&mut received as *mut RawFd).cast::<u8>(),
                        std::mem::size_of::<RawFd>(),
                    );
                    if received >= 0 {
                        *out_fd = Some(OwnedFd::from_raw_fd(received));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msghdr, cmsg);
            }
        }
        offset += n as usize;
    }
    Ok(true)
}

fn recv_framed<T: for<'de> Deserialize<'de>>(fd: RawFd) -> Result<Option<(T, Option<OwnedFd>)>, String> {
    let mut header = [0u8; 4];
    let mut received_fd: Option<OwnedFd> = None;
    if !recv_exact_with_fd(fd, &mut header, &mut received_fd)? {
        return Ok(None);
    }
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_IPC_PAYLOAD {
        return Err(format!("invalid worker IPC length {len}"));
    }
    let mut payload = vec![0u8; len];
    if !recv_exact_with_fd(fd, &mut payload, &mut received_fd)? {
        return Err("unexpected EOF reading worker IPC payload".into());
    }
    let msg: T = serde_json::from_slice(&payload).map_err(|e| format!("deserialize worker msg: {e}"))?;
    Ok(Some((msg, received_fd)))
}

// ---------------------------------------------------------------------------
// Wire protocol between `bgpicker-daemon` and `bgpicker-video-worker`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum WirePixelFormat {
    Nv12,
    Rgba8,
    Bgra8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrameMeta {
    slot_idx: u32,
    frame_seq: u64,
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    byte_len: usize,
    format: WirePixelFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerSettingsMsg {
    hw_accel: VideoHwAccelPref,
    prefers_cuda: bool,
    buffer_pool_size: u32,
    sw_threads: u32,
}

#[derive(Debug, Serialize, Deserialize)]
enum WorkerRequest {
    OpenSingle {
        req_id: u64,
        path: PathBuf,
        overview_open: bool,
        timeout_ms: u64,
        settings: WorkerSettingsMsg,
    },
    ActivateSingle {
        stream_id: u64,
    },
    StopSingle,
    SetOverviewOpen {
        open: bool,
    },
    OpenLayered {
        req_id: u64,
        scene_path: PathBuf,
        layers: Vec<(usize, PathBuf)>,
        timeout_ms: u64,
        settings: WorkerSettingsMsg,
    },
    ActivateLayered,
    StopLayered,
    SetPaused {
        paused: bool,
    },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
enum WorkerEvent {
    SingleRing {
        stream_id: u64,
        slot_bytes: usize,
        total_bytes: usize,
    },
    SingleReady {
        req_id: u64,
        stream_id: u64,
        media_key: String,
        fg: FrameMeta,
        bg: Option<FrameMeta>,
    },
    SingleFrame {
        stream_id: u64,
        media_key: String,
        frame: FrameMeta,
        sync_backdrop: bool,
    },
    LayeredRing {
        req_id: u64,
        layer_index: usize,
        slot_bytes: usize,
        total_bytes: usize,
    },
    LayeredReady {
        req_id: u64,
        frames: Vec<(usize, String, FrameMeta)>,
    },
    LayeredFrames {
        frames: Vec<(usize, String, FrameMeta)>,
    },
    Error {
        req_id: u64,
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Worker process side (`bgpicker-video-worker`)
// ---------------------------------------------------------------------------

struct WorkerRingWriter {
    _fd: OwnedFd,
    map: SharedMemMap,
    slot_bytes: usize,
    next_slot: usize,
}

impl WorkerRingWriter {
    fn new(name: &str, min_slot_bytes: usize) -> Result<(Self, RawFd, usize, usize), String> {
        let aligned = min_slot_bytes.max(4096).next_multiple_of(4096);
        let total = aligned
            .checked_mul(RING_SLOTS)
            .ok_or_else(|| "memfd ring size overflow".to_string())?;
        let fd = create_memfd(name, total)?;
        let raw_fd = fd.as_raw_fd();
        let map = SharedMemMap::map_fd(raw_fd, total, true)?;
        Ok((
            Self {
                _fd: fd,
                map,
                slot_bytes: aligned,
                next_slot: 0,
            },
            raw_fd,
            aligned,
            total,
        ))
    }

    fn write_decoded(&mut self, frame: &DecodedFrame) -> Result<FrameMeta, String> {
        let FrameData::Cpu(cpu) = &frame.data else {
            return Err("worker received non-CPU frame".into());
        };
        let slot_idx = self.next_slot % RING_SLOTS;
        self.next_slot = self.next_slot.wrapping_add(1);
        let offset = slot_idx * self.slot_bytes;

        match cpu.format {
            CpuPixelFormat::Nv12 => {
                let y_stride = cpu.planes.first().map(|p| p.stride).unwrap_or(cpu.width);
                let uv_stride = cpu.planes.get(1).map(|p| p.stride).unwrap_or(y_stride);
                let min_uv = cpu.width.div_ceil(2) * 2;
                if uv_stride >= min_uv {
                    let bytes = cpu.as_bytes();
                    if bytes.len() > self.slot_bytes {
                        return Err("frame exceeds ring slot size".into());
                    }
                    self.map.as_mut_slice()[offset..offset + bytes.len()].copy_from_slice(bytes);
                    Ok(FrameMeta {
                        slot_idx: slot_idx as u32,
                        frame_seq: frame.frame_seq,
                        width: cpu.width,
                        height: cpu.height,
                        y_stride,
                        uv_stride,
                        byte_len: bytes.len(),
                        format: WirePixelFormat::Nv12,
                    })
                } else {
                    let uv_rows = cpu.height.div_ceil(2) as usize;
                    let y_bytes = (y_stride as usize) * (cpu.height as usize);
                    let total_len = y_bytes + (min_uv as usize) * uv_rows;
                    if total_len > self.slot_bytes {
                        return Err("padded NV12 frame exceeds ring slot size".into());
                    }
                    let dst = &mut self.map.as_mut_slice()[offset..offset + total_len];
                    let y_src = cpu.plane_bytes(0).unwrap_or(cpu.as_bytes());
                    dst[..y_bytes].copy_from_slice(&y_src[..y_bytes]);
                    let uv_src = cpu.plane_bytes(1).unwrap_or(&[]);
                    let mut cursor = y_bytes;
                    for r in 0..uv_rows {
                        let row_start = r * (uv_stride as usize);
                        let row_end = (row_start + (uv_stride as usize)).min(uv_src.len());
                        let copy_len = row_end.saturating_sub(row_start);
                        dst[cursor..cursor + copy_len].copy_from_slice(&uv_src[row_start..row_end]);
                        let missing = (min_uv as usize).saturating_sub(copy_len);
                        if missing > 0 {
                            dst[cursor + copy_len..cursor + copy_len + missing].fill(128);
                        }
                        cursor += min_uv as usize;
                    }
                    Ok(FrameMeta {
                        slot_idx: slot_idx as u32,
                        frame_seq: frame.frame_seq,
                        width: cpu.width,
                        height: cpu.height,
                        y_stride,
                        uv_stride: min_uv,
                        byte_len: total_len,
                        format: WirePixelFormat::Nv12,
                    })
                }
            }
            CpuPixelFormat::Rgba8 | CpuPixelFormat::Bgra8 => {
                let stride = cpu.planes.first().map(|p| p.stride).unwrap_or(cpu.width * 4);
                let bytes = cpu.as_bytes();
                if bytes.len() > self.slot_bytes {
                    return Err("packed frame exceeds ring slot size".into());
                }
                self.map.as_mut_slice()[offset..offset + bytes.len()].copy_from_slice(bytes);
                Ok(FrameMeta {
                    slot_idx: slot_idx as u32,
                    frame_seq: frame.frame_seq,
                    width: cpu.width,
                    height: cpu.height,
                    y_stride: stride,
                    uv_stride: 0,
                    byte_len: bytes.len(),
                    format: if cpu.format == CpuPixelFormat::Rgba8 {
                        WirePixelFormat::Rgba8
                    } else {
                        WirePixelFormat::Bgra8
                    },
                })
            }
        }
    }
}

fn required_slot_bytes_for_frame(frame: &DecodedFrame) -> usize {
    match &frame.data {
        FrameData::Cpu(cpu) => {
            let raw = cpu.as_bytes().len();
            if cpu.format == CpuPixelFormat::Nv12 {
                let y_stride = cpu.planes.first().map(|p| p.stride).unwrap_or(cpu.width) as usize;
                let min_uv = (cpu.width.div_ceil(2) * 2) as usize;
                let uv_rows = cpu.height.div_ceil(2) as usize;
                raw.max(y_stride * cpu.height as usize + min_uv * uv_rows)
            } else {
                raw
            }
        }
        FrameData::DmaBuf(_) => 4096,
    }
}

fn resolve_hw_pref(s: &WorkerSettingsMsg) -> HwAccelPreference {
    match env::var("BGPICKER_VIDEO_HW")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("cuda-first") => HwAccelPreference::CudaFirst,
        Some("cuda") => HwAccelPreference::CudaOnly,
        Some("vaapi") => HwAccelPreference::VaapiOnly,
        Some("software") => HwAccelPreference::SoftwareOnly,
        Some("auto") => HwAccelPreference::Auto,
        _ => match s.hw_accel {
            VideoHwAccelPref::CudaFirst => HwAccelPreference::CudaFirst,
            VideoHwAccelPref::Cuda => HwAccelPreference::CudaOnly,
            VideoHwAccelPref::Vaapi => HwAccelPreference::VaapiOnly,
            VideoHwAccelPref::Software => HwAccelPreference::SoftwareOnly,
            VideoHwAccelPref::Auto => {
                if s.prefers_cuda {
                    HwAccelPreference::CudaFirst
                } else {
                    HwAccelPreference::Auto
                }
            }
        },
    }
}

enum WorkerPumpSig {
    Wake,
    Shutdown,
}

struct WorkerSingleShared {
    active_stream: Mutex<u64>,
    media_key: Mutex<String>,
    consumers: Mutex<(FrameConsumer, FrameConsumer)>,
    ring: Mutex<Option<(u64, WorkerRingWriter)>>,
}

struct WorkerSingleState {
    player: VideoPlayer,
    shared: Arc<WorkerSingleShared>,
    pump_tx: Sender<WorkerPumpSig>,
    pump_handle: Option<JoinHandle<()>>,
}

impl WorkerSingleState {
    fn shutdown(mut self) {
        *self.shared.active_stream.lock().unwrap() = 0;
        self.player.stop();
        let _ = self.pump_tx.send(WorkerPumpSig::Shutdown);
        if let Some(h) = self.pump_handle.take() {
            let _ = h.join();
        }
        self.player.shutdown();
    }
}

struct WorkerLayeredLayer {
    layer_index: usize,
    media_key: String,
    stream_id: u64,
    consumer: FrameConsumer,
    ring: WorkerRingWriter,
}

struct WorkerLayeredState {
    players: Vec<VideoPlayer>,
    active: Arc<AtomicBool>,
    pump_tx: Sender<WorkerPumpSig>,
    pump_handle: Option<JoinHandle<()>>,
}

impl WorkerLayeredState {
    fn stop(mut self) {
        self.active.store(false, Ordering::Release);
        let _ = self.pump_tx.send(WorkerPumpSig::Shutdown);
        if let Some(h) = self.pump_handle.take() {
            let _ = h.join();
        }
        for p in self.players {
            p.shutdown();
        }
    }
}

/// Runs the isolated `bgpicker-video-worker` process loop on `sock_fd` until `Shutdown` or EOF.
pub fn run_worker_main(sock_fd: RawFd) -> Result<(), String> {
    let tx_lock = Arc::new(Mutex::new(sock_fd));
    let mut single: Option<WorkerSingleState> = None;
    let mut layered: Option<WorkerLayeredState> = None;
    let mut paused = false;

    loop {
        let Some((req, _fd)) = recv_framed::<WorkerRequest>(sock_fd)? else {
            break;
        };
        match req {
            WorkerRequest::Shutdown => break,
            WorkerRequest::StopSingle => {
                if let Some(ref st) = single {
                    *st.shared.active_stream.lock().unwrap() = 0;
                    st.player.stop();
                }
            }
            WorkerRequest::StopLayered => {
                if let Some(st) = layered.take() {
                    st.stop();
                }
            }
            WorkerRequest::SetOverviewOpen { open } => {
                if let Some(ref st) = single {
                    st.player.set_overview_open(open);
                }
            }
            WorkerRequest::SetPaused { paused: p } => {
                paused = p;
                if let Some(ref st) = single {
                    st.player.set_paused(p);
                }
                if let Some(ref st) = layered {
                    for pl in &st.players {
                        pl.set_paused(p);
                    }
                    if !p {
                        let _ = st.pump_tx.send(WorkerPumpSig::Wake);
                    }
                }
            }
            WorkerRequest::ActivateSingle { stream_id } => {
                if let Some(ref st) = single {
                    *st.shared.active_stream.lock().unwrap() = stream_id;
                    if paused {
                        st.player.set_paused(true);
                    }
                    let _ = st.pump_tx.send(WorkerPumpSig::Wake);
                }
            }
            WorkerRequest::ActivateLayered => {
                if let Some(ref st) = layered {
                    st.active.store(true, Ordering::Release);
                    if paused {
                        for pl in &st.players {
                            pl.set_paused(true);
                        }
                    }
                    let _ = st.pump_tx.send(WorkerPumpSig::Wake);
                }
            }
            WorkerRequest::OpenSingle {
                req_id,
                path,
                overview_open,
                timeout_ms,
                settings,
            } => {
                if let Some(st) = layered.take() {
                    st.stop();
                }
                if single.is_none() {
                    let (pump_tx, pump_rx) = mpsc::channel();
                    let cb_tx = pump_tx.clone();
                    let config = DecoderConfig {
                        hw_accel: resolve_hw_pref(&settings),
                        prefer_dmabuf: false,
                        cpu_format: CpuPixelFormat::Nv12,
                        sw_threads: settings.sw_threads as usize,
                        vaapi_device: None,
                        looping: true,
                        overview_open,
                        min_ready_frames: 2,
                        backdrop_seed_frames: 4,
                        pace_frames: true,
                        buffer_pool_size: settings.buffer_pool_size.clamp(3, 32) as usize,
                        sync_clock: None,
                        frame_callback: Some(Arc::new(move |_| {
                            let _ = cb_tx.send(WorkerPumpSig::Wake);
                        })),
                    };
                    match VideoPlayer::new(config) {
                        Ok(mut player) => {
                            let fg = player.take_foreground().expect("fg consumer");
                            let bg = player.take_backdrop().expect("bg consumer");
                            let shared = Arc::new(WorkerSingleShared {
                                active_stream: Mutex::new(0),
                                media_key: Mutex::new(String::new()),
                                consumers: Mutex::new((fg, bg)),
                                ring: Mutex::new(None),
                            });
                            let p_shared = Arc::clone(&shared);
                            let p_tx = Arc::clone(&tx_lock);
                            let pump_handle = thread::Builder::new()
                                .name("bgv-worker-single".into())
                                .spawn(move || run_worker_single_pump(pump_rx, p_shared, p_tx))
                                .map_err(|e| e.to_string())?;
                            single = Some(WorkerSingleState {
                                player,
                                shared,
                                pump_tx,
                                pump_handle: Some(pump_handle),
                            });
                        }
                        Err(e) => {
                            let guard = tx_lock.lock().unwrap();
                            let _ = send_framed(
                                *guard,
                                &WorkerEvent::Error {
                                    req_id,
                                    message: e.to_string(),
                                },
                                None,
                            );
                            continue;
                        }
                    }
                }

                let st = single.as_ref().unwrap();
                *st.shared.active_stream.lock().unwrap() = 0;
                st.player.set_overview_open(overview_open);
                st.player.set_paused(false);
                let media_key = path.to_string_lossy().into_owned();
                let stream_id = st.player.open(&path);
                let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1000));

                let mut open_err: Option<String> = None;
                loop {
                    let snap = st.player.status();
                    if snap.stream_id == stream_id && snap.ready {
                        break;
                    }
                    if snap.stream_id == stream_id && snap.state == PlaybackState::Error {
                        open_err = Some(
                            snap.last_error
                                .unwrap_or_else(|| "video decoder error".into()),
                        );
                        break;
                    }
                    if Instant::now() >= deadline {
                        open_err = Some(format!(
                            "timed out waiting for video stream {}",
                            path.display()
                        ));
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }

                if let Some(message) = open_err {
                    let guard = tx_lock.lock().unwrap();
                    let _ = send_framed(*guard, &WorkerEvent::Error { req_id, message }, None);
                    continue;
                }

                let (fg_dec, bg_dec) = {
                    let mut cons = st.shared.consumers.lock().unwrap();
                    let fg = cons.0.latest().filter(|f| f.stream_id == stream_id);
                    let bg = cons.1.latest().filter(|f| f.stream_id == stream_id);
                    (fg, bg)
                };
                let Some(fg_dec) = fg_dec else {
                    let guard = tx_lock.lock().unwrap();
                    let _ = send_framed(
                        *guard,
                        &WorkerEvent::Error {
                            req_id,
                            message: "stream ready without initial frame".into(),
                        },
                        None,
                    );
                    continue;
                };

                let needed = required_slot_bytes_for_frame(&fg_dec);
                match WorkerRingWriter::new("bgpicker-vid-single", needed) {
                    Ok((mut ring, raw_fd, slot_bytes, total_bytes)) => {
                        let fg_meta = match ring.write_decoded(&fg_dec) {
                            Ok(m) => m,
                            Err(message) => {
                                let guard = tx_lock.lock().unwrap();
                                let _ = send_framed(
                                    *guard,
                                    &WorkerEvent::Error { req_id, message },
                                    None,
                                );
                                continue;
                            }
                        };
                        let bg_meta = if let Some(ref bg_f) = bg_dec {
                            if Arc::ptr_eq(&fg_dec, bg_f) || bg_f.frame_seq == fg_dec.frame_seq {
                                Some(fg_meta.clone())
                            } else {
                                ring.write_decoded(bg_f).ok()
                            }
                        } else {
                            None
                        };

                        {
                            let guard = tx_lock.lock().unwrap();
                            let _ = send_framed(
                                *guard,
                                &WorkerEvent::SingleRing {
                                    stream_id,
                                    slot_bytes,
                                    total_bytes,
                                },
                                Some(raw_fd),
                            );
                            let _ = send_framed(
                                *guard,
                                &WorkerEvent::SingleReady {
                                    req_id,
                                    stream_id,
                                    media_key: media_key.clone(),
                                    fg: fg_meta,
                                    bg: bg_meta,
                                },
                                None,
                            );
                        }
                        *st.shared.media_key.lock().unwrap() = media_key;
                        *st.shared.ring.lock().unwrap() = Some((stream_id, ring));
                    }
                    Err(message) => {
                        let guard = tx_lock.lock().unwrap();
                        let _ = send_framed(*guard, &WorkerEvent::Error { req_id, message }, None);
                    }
                }
            }
            WorkerRequest::OpenLayered {
                req_id,
                scene_path,
                layers,
                timeout_ms,
                settings,
            } => {
                if let Some(ref st) = single {
                    *st.shared.active_stream.lock().unwrap() = 0;
                    st.player.stop();
                }
                if let Some(st) = layered.take() {
                    st.stop();
                }

                let hw_accel = resolve_hw_pref(&settings);
                let sync_clock = Arc::new(SharedPlaybackClock::new());
                let (pump_tx, pump_rx) = mpsc::channel();

                let mut players = Vec::with_capacity(layers.len());
                let mut layer_entries: Vec<(usize, String, u64, FrameConsumer)> =
                    Vec::with_capacity(layers.len());
                let mut open_err: Option<String> = None;

                for (layer_index, path) in &layers {
                    let cb_tx = pump_tx.clone();
                    let cfg = DecoderConfig {
                        hw_accel,
                        prefer_dmabuf: false,
                        cpu_format: CpuPixelFormat::Nv12,
                        sw_threads: settings.sw_threads as usize,
                        vaapi_device: None,
                        looping: true,
                        overview_open: false,
                        min_ready_frames: 1,
                        backdrop_seed_frames: 0,
                        pace_frames: true,
                        buffer_pool_size: settings.buffer_pool_size.clamp(3, 32) as usize,
                        sync_clock: Some(Arc::clone(&sync_clock)),
                        frame_callback: Some(Arc::new(move |_| {
                            let _ = cb_tx.send(WorkerPumpSig::Wake);
                        })),
                    };
                    let mut player = match VideoPlayer::new(cfg) {
                        Ok(p) => p,
                        Err(e) => {
                            open_err = Some(e.to_string());
                            break;
                        }
                    };
                    let Some(consumer) = player.take_foreground() else {
                        player.shutdown();
                        open_err = Some("missing foreground consumer".into());
                        break;
                    };
                    let stream_id = player.open(path);
                    let media_key = format!("layered:{layer_index}:{}", path.to_string_lossy());
                    players.push(player);
                    layer_entries.push((*layer_index, media_key, stream_id, consumer));
                }

                if open_err.is_none() {
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1000));
                    loop {
                        let mut all_ready = true;
                        for (player, (_, _, stream_id, _)) in players.iter().zip(&layer_entries) {
                            let snap = player.status();
                            if snap.stream_id != *stream_id || !snap.ready {
                                all_ready = false;
                            }
                            if snap.stream_id == *stream_id && snap.state == PlaybackState::Error {
                                open_err = Some(
                                    snap.last_error
                                        .unwrap_or_else(|| "layered video decoder error".into()),
                                );
                                break;
                            }
                        }
                        if open_err.is_some() || all_ready {
                            break;
                        }
                        if Instant::now() >= deadline {
                            open_err = Some(format!(
                                "timed out waiting for layered video streams in {}",
                                scene_path.display()
                            ));
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }

                if let Some(message) = open_err {
                    for p in players {
                        p.shutdown();
                    }
                    let guard = tx_lock.lock().unwrap();
                    let _ = send_framed(*guard, &WorkerEvent::Error { req_id, message }, None);
                    continue;
                }

                let mut worker_layers = Vec::with_capacity(layer_entries.len());
                let mut init_metas = Vec::with_capacity(layer_entries.len());
                let mut ring_err: Option<String> = None;

                for (layer_index, media_key, stream_id, mut consumer) in layer_entries {
                    let Some(decoded) = consumer.latest().filter(|f| f.stream_id == stream_id) else {
                        ring_err = Some(format!(
                            "layered video layer {layer_index} ready without initial frame"
                        ));
                        break;
                    };
                    let needed = required_slot_bytes_for_frame(&decoded);
                    match WorkerRingWriter::new("bgpicker-vid-layer", needed) {
                        Ok((mut ring, raw_fd, slot_bytes, total_bytes)) => {
                            match ring.write_decoded(&decoded) {
                                Ok(meta) => {
                                    {
                                        let guard = tx_lock.lock().unwrap();
                                        let _ = send_framed(
                                            *guard,
                                            &WorkerEvent::LayeredRing {
                                                req_id,
                                                layer_index,
                                                slot_bytes,
                                                total_bytes,
                                            },
                                            Some(raw_fd),
                                        );
                                    }
                                    init_metas.push((layer_index, media_key.clone(), meta));
                                    worker_layers.push(WorkerLayeredLayer {
                                        layer_index,
                                        media_key,
                                        stream_id,
                                        consumer,
                                        ring,
                                    });
                                }
                                Err(e) => {
                                    ring_err = Some(e);
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            ring_err = Some(e);
                            break;
                        }
                    }
                }

                if let Some(message) = ring_err {
                    for p in players {
                        p.shutdown();
                    }
                    let guard = tx_lock.lock().unwrap();
                    let _ = send_framed(*guard, &WorkerEvent::Error { req_id, message }, None);
                    continue;
                }

                let active = Arc::new(AtomicBool::new(false));
                let p_active = Arc::clone(&active);
                let p_tx = Arc::clone(&tx_lock);
                let pump_handle = thread::Builder::new()
                    .name("bgv-worker-layered".into())
                    .spawn(move || {
                        run_worker_layered_pump(pump_rx, p_active, worker_layers, p_tx)
                    })
                    .map_err(|e| e.to_string())?;

                {
                    let guard = tx_lock.lock().unwrap();
                    let _ = send_framed(
                        *guard,
                        &WorkerEvent::LayeredReady {
                            req_id,
                            frames: init_metas,
                        },
                        None,
                    );
                }

                layered = Some(WorkerLayeredState {
                    players,
                    active,
                    pump_tx,
                    pump_handle: Some(pump_handle),
                });
            }
        }
    }

    if let Some(st) = layered.take() {
        st.stop();
    }
    if let Some(st) = single.take() {
        st.shutdown();
    }
    Ok(())
}

fn run_worker_single_pump(
    rx: mpsc::Receiver<WorkerPumpSig>,
    shared: Arc<WorkerSingleShared>,
    tx_lock: Arc<Mutex<RawFd>>,
) {
    while let Ok(sig) = rx.recv() {
        let mut should_exit = matches!(sig, WorkerPumpSig::Shutdown);
        while let Ok(more) = rx.try_recv() {
            if matches!(more, WorkerPumpSig::Shutdown) {
                should_exit = true;
            }
        }
        if should_exit {
            break;
        }
        let active_id = *shared.active_stream.lock().unwrap();
        if active_id == 0 {
            continue;
        }
        let media_key = shared.media_key.lock().unwrap().clone();
        let (fg_opt, bg_opt) = {
            let mut cons = shared.consumers.lock().unwrap();
            (
                cons.0.poll().filter(|f| f.stream_id == active_id),
                cons.1.poll().filter(|f| f.stream_id == active_id),
            )
        };
        let mut ring_guard = shared.ring.lock().unwrap();
        let Some((ring_stream_id, ref mut ring)) = *ring_guard else {
            continue;
        };
        if ring_stream_id != active_id {
            continue;
        }
        if let Some(fg) = fg_opt {
            let sync_backdrop = bg_opt
                .as_ref()
                .is_some_and(|bg| Arc::ptr_eq(&fg, bg) || bg.frame_seq == fg.frame_seq);
            if let Ok(meta) = ring.write_decoded(&fg) {
                let fd = tx_lock.lock().unwrap();
                let _ = send_framed(
                    *fd,
                    &WorkerEvent::SingleFrame {
                        stream_id: active_id,
                        media_key: media_key.clone(),
                        frame: meta,
                        sync_backdrop,
                    },
                    None,
                );
            }
            if !sync_backdrop {
                if let Some(bg) = bg_opt {
                    if let Ok(meta) = ring.write_decoded(&bg) {
                        let fd = tx_lock.lock().unwrap();
                        let _ = send_framed(
                            *fd,
                            &WorkerEvent::SingleFrame {
                                stream_id: active_id,
                                media_key,
                                frame: meta,
                                sync_backdrop: true,
                            },
                            None,
                        );
                    }
                }
            }
        } else if let Some(bg) = bg_opt {
            if let Ok(meta) = ring.write_decoded(&bg) {
                let fd = tx_lock.lock().unwrap();
                let _ = send_framed(
                    *fd,
                    &WorkerEvent::SingleFrame {
                        stream_id: active_id,
                        media_key,
                        frame: meta,
                        sync_backdrop: true,
                    },
                    None,
                );
            }
        }
    }
}

fn run_worker_layered_pump(
    rx: mpsc::Receiver<WorkerPumpSig>,
    active: Arc<AtomicBool>,
    mut layers: Vec<WorkerLayeredLayer>,
    tx_lock: Arc<Mutex<RawFd>>,
) {
    while let Ok(sig) = rx.recv() {
        let mut should_exit = matches!(sig, WorkerPumpSig::Shutdown);
        while let Ok(more) = rx.try_recv() {
            if matches!(more, WorkerPumpSig::Shutdown) {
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
                if let Ok(meta) = lp.ring.write_decoded(&decoded) {
                    batch.push((lp.layer_index, lp.media_key.clone(), meta));
                    seen[idx] = true;
                }
            }
        }
        if !batch.is_empty() && batch.len() < layers.len() {
            let deadline = Instant::now() + Duration::from_millis(2);
            while batch.len() < layers.len() {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                match rx.recv_timeout(rem) {
                    Ok(WorkerPumpSig::Shutdown) => {
                        should_exit = true;
                        break;
                    }
                    Ok(WorkerPumpSig::Wake) => {
                        while let Ok(more) = rx.try_recv() {
                            if matches!(more, WorkerPumpSig::Shutdown) {
                                should_exit = true;
                            }
                        }
                        for (idx, lp) in layers.iter_mut().enumerate() {
                            if !seen[idx] {
                                if let Some(decoded) =
                                    lp.consumer.poll().filter(|f| f.stream_id == lp.stream_id)
                                {
                                    if let Ok(meta) = lp.ring.write_decoded(&decoded) {
                                        batch.push((lp.layer_index, lp.media_key.clone(), meta));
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
            let fd = tx_lock.lock().unwrap();
            let _ = send_framed(*fd, &WorkerEvent::LayeredFrames { frames: batch }, None);
        }
        if should_exit {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Parent side (`VideoWorkerHub`) shared by single & layered video controllers
// ---------------------------------------------------------------------------

enum PendingReply {
    Single(Sender<Result<VideoReadyFrame, String>>),
    Layered(Sender<Result<Vec<(usize, FrameInput)>, String>>),
}

struct LiveWorkerProcess {
    child: Child,
    sock: UnixStream,
    reader_handle: Option<JoinHandle<()>>,
}

struct HubSharedState {
    single_active_stream: u64,
    single_active_path: Option<PathBuf>,
    layered_active_scene: Option<PathBuf>,
    layered_active: bool,
    single_ring: Option<(u64, RingMapping)>,
    layered_rings: HashMap<usize, RingMapping>,
    pending_layered_rings: HashMap<u64, HashMap<usize, RingMapping>>,
    pending_replies: HashMap<u64, PendingReply>,
    idle_since: Option<Instant>,
    shutting_down: bool,
}

/// Manages one lazily spawned `bgpicker-video-worker` subprocess shared by both
/// single-stream video wallpapers and multi-layer video scenes.
pub struct VideoWorkerHub {
    worker_bin: PathBuf,
    renderer: Arc<dyn RendererBackend>,
    settings: Mutex<VideoSettings>,
    next_req_id: AtomicU64,
    proc: Mutex<Option<LiveWorkerProcess>>,
    shared: Arc<Mutex<HubSharedState>>,
    reaper_signal: Arc<(Mutex<bool>, Condvar)>,
    reaper_handle: Mutex<Option<JoinHandle<()>>>,
}

impl VideoWorkerHub {
    /// Resolves the `bgpicker-video-worker` binary path if isolated mode is enabled and available.
    pub fn discover_worker_bin(project_dir: &Path) -> Option<PathBuf> {
        if env::var_os("BGPICKER_INPROC_VIDEO")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            return None;
        }
        if let Some(custom) = env::var_os("BGPICKER_VIDEO_WORKER").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(custom);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                let sibling = dir.join("bgpicker-video-worker");
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }
        [
            project_dir.join("target/release/bgpicker-video-worker"),
            project_dir.join("target/debug/bgpicker-video-worker"),
        ]
        .into_iter()
        .find(|cand| cand.is_file())
    }

    pub fn new(
        worker_bin: PathBuf,
        renderer: Arc<dyn RendererBackend>,
        settings: VideoSettings,
    ) -> Arc<Self> {
        let shared = Arc::new(Mutex::new(HubSharedState {
            single_active_stream: 0,
            single_active_path: None,
            layered_active_scene: None,
            layered_active: false,
            single_ring: None,
            layered_rings: HashMap::new(),
            pending_layered_rings: HashMap::new(),
            pending_replies: HashMap::new(),
            idle_since: None,
            shutting_down: false,
        }));
        let reaper_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let hub = Arc::new(Self {
            worker_bin,
            renderer,
            settings: Mutex::new(settings),
            next_req_id: AtomicU64::new(1),
            proc: Mutex::new(None),
            shared,
            reaper_signal,
            reaper_handle: Mutex::new(None),
        });
        hub.spawn_idle_reaper();
        hub
    }

    fn spawn_idle_reaper(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let sig = Arc::clone(&self.reaper_signal);
        if let Ok(handle) = thread::Builder::new()
            .name("bgpicker-vid-reaper".into())
            .spawn(move || loop {
                let (lock, cv) = &*sig;
                let mut guard = lock.lock().unwrap();
                let wait_dur = {
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    if hub.shared.lock().unwrap().shutting_down {
                        break;
                    }
                    let grace_secs = hub.settings.lock().unwrap().worker_idle_exit_secs;
                    let idle_since = hub.shared.lock().unwrap().idle_since;
                    let has_proc = hub.proc.lock().unwrap().is_some();
                    match (has_proc, idle_since) {
                        (true, Some(since)) => {
                            let grace = Duration::from_secs(grace_secs);
                            let elapsed = since.elapsed();
                            if elapsed >= grace {
                                drop(guard);
                                hub.reap_if_still_idle(grace);
                                continue;
                            }
                            grace.saturating_sub(elapsed)
                        }
                        _ => Duration::from_secs(3600),
                    }
                };
                if *guard {
                    *guard = false;
                    continue;
                }
                let (mut g, _) = cv.wait_timeout(guard, wait_dur).unwrap();
                *g = false;
            })
        {
            *self.reaper_handle.lock().unwrap() = Some(handle);
        }
    }

    fn wake_reaper(&self) {
        let (lock, cv) = &*self.reaper_signal;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    fn reap_if_still_idle(&self, grace: Duration) {
        let should_kill = {
            let st = self.shared.lock().unwrap();
            st.single_active_stream == 0
                && st.single_active_path.is_none()
                && !st.layered_active
                && st.layered_active_scene.is_none()
                && st.pending_replies.is_empty()
                && st.idle_since.is_some_and(|s| s.elapsed() >= grace)
        };
        if should_kill {
            self.terminate_worker();
        }
    }

    fn mark_idle_if_unused(&self) {
        let now_idle = {
            let mut st = self.shared.lock().unwrap();
            let idle = st.single_active_stream == 0
                && st.single_active_path.is_none()
                && !st.layered_active
                && st.layered_active_scene.is_none()
                && st.pending_replies.is_empty();
            if idle {
                st.idle_since.get_or_insert_with(Instant::now);
            } else {
                st.idle_since = None;
            }
            idle
        };
        if now_idle {
            let grace = self.settings.lock().unwrap().worker_idle_exit_secs;
            if grace == 0 {
                self.terminate_worker();
            } else {
                self.wake_reaper();
            }
        }
    }

    fn ensure_worker_spawned(&self) -> Result<RawFd, String> {
        let mut proc_guard = self.proc.lock().unwrap();
        if let Some(ref mut live) = *proc_guard {
            if live.child.try_wait().ok().flatten().is_none() {
                return Ok(live.sock.as_raw_fd());
            }
            // Worker exited unexpectedly; clean up before respawning.
            let old = proc_guard.take();
            drop(proc_guard);
            if let Some(mut o) = old {
                let _ = o.child.wait();
                if let Some(h) = o.reader_handle.take() {
                    let _ = h.join();
                }
            }
            return self.ensure_worker_spawned();
        }

        let (parent_sock, child_sock) =
            UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        let child_fd = child_sock.as_raw_fd();

        let mut cmd = Command::new(&self.worker_bin);
        cmd.arg("--fd")
            .arg(child_fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());

        unsafe {
            cmd.pre_exec(move || {
                // Ensure the worker receives SIGTERM if the daemon exits abnormally.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                // Clear FD_CLOEXEC on `child_fd` so the worker inherits it.
                let flags = libc::fcntl(child_fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(child_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| {
            format!(
                "failed to spawn video worker '{}': {e}",
                self.worker_bin.display()
            )
        })?;
        drop(child_sock);

        let reader_sock = parent_sock
            .try_clone()
            .map_err(|e| format!("clone parent worker socket: {e}"))?;
        let shared = Arc::clone(&self.shared);
        let renderer = Arc::clone(&self.renderer);
        let reader_handle = thread::Builder::new()
            .name("bgpicker-vid-rx".into())
            .spawn(move || run_parent_reader_loop(reader_sock, shared, renderer))
            .map_err(|e| format!("spawn video worker reader thread: {e}"))?;

        let raw_fd = parent_sock.as_raw_fd();
        *proc_guard = Some(LiveWorkerProcess {
            child,
            sock: parent_sock,
            reader_handle: Some(reader_handle),
        });
        Ok(raw_fd)
    }

    fn send_if_running(&self, req: &WorkerRequest) {
        let guard = self.proc.lock().unwrap();
        if let Some(ref live) = *guard {
            let _ = send_framed(live.sock.as_raw_fd(), req, None);
        }
    }

    pub fn update_settings(&self, settings: VideoSettings) {
        *self.settings.lock().unwrap() = settings;
        self.wake_reaper();
    }

    fn worker_settings_msg(&self) -> WorkerSettingsMsg {
        let s = self.settings.lock().unwrap().clone();
        WorkerSettingsMsg {
            hw_accel: s.hw_accel,
            prefers_cuda: self.renderer.prefers_cuda_decode(),
            buffer_pool_size: s.buffer_pool_size,
            sw_threads: s.sw_threads,
        }
    }

    pub fn open_single(
        &self,
        path: &Path,
        overview_open: bool,
        timeout: Duration,
    ) -> Result<VideoReadyFrame, String> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut st = self.shared.lock().unwrap();
            st.idle_since = None;
            st.single_active_stream = 0;
            st.pending_replies.insert(req_id, PendingReply::Single(tx));
        }

        let fd = match self.ensure_worker_spawned() {
            Ok(fd) => fd,
            Err(e) => {
                self.shared.lock().unwrap().pending_replies.remove(&req_id);
                return Err(e);
            }
        };

        let send_res = {
            let guard = self.proc.lock().unwrap();
            if let Some(ref live) = *guard {
                send_framed(
                    live.sock.as_raw_fd(),
                    &WorkerRequest::OpenSingle {
                        req_id,
                        path: path.to_path_buf(),
                        overview_open,
                        timeout_ms: timeout.as_millis() as u64,
                        settings: self.worker_settings_msg(),
                    },
                    None,
                )
            } else {
                Err(format!("worker unavailable (fd {fd})"))
            }
        };
        if let Err(e) = send_res {
            self.shared.lock().unwrap().pending_replies.remove(&req_id);
            self.terminate_worker();
            return Err(e);
        }

        let res = rx
            .recv_timeout(timeout + Duration::from_secs(2))
            .map_err(|_| format!("timed out waiting for video worker on {}", path.display()))?;
        match res {
            Ok(ready) => {
                let mut st = self.shared.lock().unwrap();
                st.single_active_path = Some(path.to_path_buf());
                st.layered_active = false;
                st.layered_active_scene = None;
                Ok(ready)
            }
            Err(e) => {
                self.mark_idle_if_unused();
                Err(e)
            }
        }
    }

    pub fn activate_single(&self, stream_id: u64) {
        {
            let mut st = self.shared.lock().unwrap();
            st.single_active_stream = stream_id;
            st.idle_since = None;
        }
        self.send_if_running(&WorkerRequest::ActivateSingle { stream_id });
    }

    pub fn stop_single(&self) {
        {
            let mut st = self.shared.lock().unwrap();
            st.single_active_stream = 0;
            st.single_active_path = None;
        }
        self.send_if_running(&WorkerRequest::StopSingle);
        self.mark_idle_if_unused();
    }

    pub fn set_overview_open(&self, open: bool) {
        self.send_if_running(&WorkerRequest::SetOverviewOpen { open });
    }

    pub fn set_paused(&self, paused: bool) {
        self.send_if_running(&WorkerRequest::SetPaused { paused });
    }

    pub fn is_playing_single(&self, path: &Path) -> bool {
        let st = self.shared.lock().unwrap();
        st.single_active_stream != 0 && st.single_active_path.as_deref() == Some(path)
    }

    pub fn open_layered(
        &self,
        scene_path: &Path,
        layers: &[(usize, PathBuf)],
        timeout: Duration,
    ) -> Result<Vec<(usize, FrameInput)>, String> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut st = self.shared.lock().unwrap();
            st.idle_since = None;
            st.layered_active = false;
            st.layered_active_scene = None;
            st.pending_replies.insert(req_id, PendingReply::Layered(tx));
        }

        if let Err(e) = self.ensure_worker_spawned() {
            self.shared.lock().unwrap().pending_replies.remove(&req_id);
            return Err(e);
        }

        let send_res = {
            let guard = self.proc.lock().unwrap();
            if let Some(ref live) = *guard {
                send_framed(
                    live.sock.as_raw_fd(),
                    &WorkerRequest::OpenLayered {
                        req_id,
                        scene_path: scene_path.to_path_buf(),
                        layers: layers.to_vec(),
                        timeout_ms: timeout.as_millis() as u64,
                        settings: self.worker_settings_msg(),
                    },
                    None,
                )
            } else {
                Err("worker unavailable".into())
            }
        };
        if let Err(e) = send_res {
            self.shared.lock().unwrap().pending_replies.remove(&req_id);
            self.terminate_worker();
            return Err(e);
        }

        let res = rx.recv_timeout(timeout + Duration::from_secs(2)).map_err(|_| {
            format!(
                "timed out waiting for layered video worker on {}",
                scene_path.display()
            )
        })?;
        match res {
            Ok(frames) => {
                let mut st = self.shared.lock().unwrap();
                st.layered_active_scene = Some(scene_path.to_path_buf());
                st.single_active_stream = 0;
                st.single_active_path = None;
                Ok(frames)
            }
            Err(e) => {
                self.mark_idle_if_unused();
                Err(e)
            }
        }
    }

    pub fn activate_layered(&self) {
        {
            let mut st = self.shared.lock().unwrap();
            st.layered_active = true;
            st.idle_since = None;
        }
        self.send_if_running(&WorkerRequest::ActivateLayered);
    }

    pub fn stop_layered(&self) {
        {
            let mut st = self.shared.lock().unwrap();
            st.layered_active = false;
            st.layered_active_scene = None;
        }
        self.send_if_running(&WorkerRequest::StopLayered);
        self.mark_idle_if_unused();
    }

    pub fn is_playing_layered(&self, scene_path: &Path) -> bool {
        let st = self.shared.lock().unwrap();
        st.layered_active && st.layered_active_scene.as_deref() == Some(scene_path)
    }

    pub fn is_layered_active(&self) -> bool {
        self.shared.lock().unwrap().layered_active
    }

    /// Immediately terminates the worker subprocess (if running), allowing the OS to
    /// reclaim 100% of CUDA VRAM and FFmpeg heap memory.
    pub fn terminate_worker(&self) {
        let taken = self.proc.lock().unwrap().take();
        {
            let mut st = self.shared.lock().unwrap();
            st.single_active_stream = 0;
            st.single_active_path = None;
            st.layered_active = false;
            st.layered_active_scene = None;
            st.single_ring = None;
            st.layered_rings.clear();
            st.pending_layered_rings.clear();
            st.idle_since = None;
            for (_, reply) in st.pending_replies.drain() {
                match reply {
                    PendingReply::Single(tx) => {
                        let _ = tx.send(Err("video worker terminated".into()));
                    }
                    PendingReply::Layered(tx) => {
                        let _ = tx.send(Err("video worker terminated".into()));
                    }
                }
            }
        }
        if let Some(mut live) = taken {
            let _ = send_framed(live.sock.as_raw_fd(), &WorkerRequest::Shutdown, None);
            let _ = live.sock.shutdown(std::net::Shutdown::Both);
            let deadline = Instant::now() + Duration::from_millis(800);
            loop {
                match live.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        let _ = live.child.kill();
                        let _ = live.child.wait();
                        break;
                    }
                }
            }
            if let Some(h) = live.reader_handle.take() {
                let _ = h.join();
            }
        }
    }

    pub fn shutdown_hub(&self) {
        self.shared.lock().unwrap().shutting_down = true;
        self.wake_reaper();
        self.terminate_worker();
        if let Some(h) = self.reaper_handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for VideoWorkerHub {
    fn drop(&mut self) {
        self.shutdown_hub();
    }
}

fn run_parent_reader_loop(
    sock: UnixStream,
    shared: Arc<Mutex<HubSharedState>>,
    renderer: Arc<dyn RendererBackend>,
) {
    let fd = sock.as_raw_fd();
    while let Ok(Some((ev, opt_fd))) = recv_framed::<WorkerEvent>(fd) {
        match ev {
            WorkerEvent::SingleRing {
                stream_id,
                slot_bytes,
                total_bytes,
            } => {
                if let Some(memfd) = opt_fd {
                    if let Ok(map) = SharedMemMap::map_fd(memfd.as_raw_fd(), total_bytes, false) {
                        shared.lock().unwrap().single_ring = Some((
                            stream_id,
                            RingMapping {
                                map: Arc::new(map),
                                slot_bytes,
                            },
                        ));
                    }
                }
            }
            WorkerEvent::SingleReady {
                req_id,
                stream_id,
                media_key,
                fg,
                bg,
            } => {
                let mut st = shared.lock().unwrap();
                let res = match st.single_ring.as_ref() {
                    Some((sid, ring)) if *sid == stream_id => {
                        let fg_in = ring.frame_input(&media_key, &fg);
                        let bg_in = bg
                            .as_ref()
                            .and_then(|b| ring.frame_input(&media_key, b).ok());
                        fg_in.map(|fg_frame| VideoReadyFrame {
                            stream_id,
                            fg_frame,
                            bg_frame: bg_in,
                        })
                    }
                    _ => Err("missing shared memfd ring for single video stream".into()),
                };
                if let Some(PendingReply::Single(tx)) = st.pending_replies.remove(&req_id) {
                    let _ = tx.send(res);
                }
            }
            WorkerEvent::SingleFrame {
                stream_id,
                media_key,
                frame,
                sync_backdrop,
            } => {
                let frame_opt = {
                    let st = shared.lock().unwrap();
                    if st.single_active_stream != stream_id {
                        None
                    } else if let Some((sid, ref ring)) = st.single_ring {
                        if sid == stream_id {
                            ring.frame_input(&media_key, &frame).ok()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(input) = frame_opt {
                    let _ = renderer.push_video_frame(input, sync_backdrop);
                }
            }
            WorkerEvent::LayeredRing {
                req_id,
                layer_index,
                slot_bytes,
                total_bytes,
            } => {
                if let Some(memfd) = opt_fd {
                    if let Ok(map) = SharedMemMap::map_fd(memfd.as_raw_fd(), total_bytes, false) {
                        shared
                            .lock()
                            .unwrap()
                            .pending_layered_rings
                            .entry(req_id)
                            .or_default()
                            .insert(
                                layer_index,
                                RingMapping {
                                    map: Arc::new(map),
                                    slot_bytes,
                                },
                            );
                    }
                }
            }
            WorkerEvent::LayeredReady { req_id, frames } => {
                let mut st = shared.lock().unwrap();
                let rings = st.pending_layered_rings.remove(&req_id).unwrap_or_default();
                let mut out = Vec::with_capacity(frames.len());
                let mut err: Option<String> = None;
                for (layer_idx, media_key, meta) in frames {
                    match rings.get(&layer_idx) {
                        Some(ring) => match ring.frame_input(&media_key, &meta) {
                            Ok(fi) => out.push((layer_idx, fi)),
                            Err(e) => {
                                err = Some(e);
                                break;
                            }
                        },
                        None => {
                            err = Some(format!("missing memfd ring for layer {layer_idx}"));
                            break;
                        }
                    }
                }
                let res = match err {
                    None => {
                        st.layered_rings = rings;
                        Ok(out)
                    }
                    Some(e) => Err(e),
                };
                if let Some(PendingReply::Layered(tx)) = st.pending_replies.remove(&req_id) {
                    let _ = tx.send(res);
                }
            }
            WorkerEvent::LayeredFrames { frames } => {
                let batch = {
                    let st = shared.lock().unwrap();
                    if !st.layered_active {
                        Vec::new()
                    } else {
                        let mut out = Vec::with_capacity(frames.len());
                        for (layer_idx, media_key, meta) in frames {
                            if let Some(ring) = st.layered_rings.get(&layer_idx) {
                                if let Ok(fi) = ring.frame_input(&media_key, &meta) {
                                    out.push((layer_idx, fi));
                                }
                            }
                        }
                        out
                    }
                };
                if !batch.is_empty() {
                    let _ = renderer.push_layered_video_frames(batch);
                }
            }
            WorkerEvent::Error { req_id, message } => {
                let mut st = shared.lock().unwrap();
                st.pending_layered_rings.remove(&req_id);
                if let Some(reply) = st.pending_replies.remove(&req_id) {
                    match reply {
                        PendingReply::Single(tx) => {
                            let _ = tx.send(Err(message));
                        }
                        PendingReply::Layered(tx) => {
                            let _ = tx.send(Err(message));
                        }
                    }
                }
            }
        }
    }

    // Worker disconnected: fail any waiting requests cleanly.
    let mut st = shared.lock().unwrap();
    for (_, reply) in st.pending_replies.drain() {
        match reply {
            PendingReply::Single(tx) => {
                let _ = tx.send(Err("video worker exited unexpectedly".into()));
            }
            PendingReply::Layered(tx) => {
                let _ = tx.send(Err("video worker exited unexpectedly".into()));
            }
        }
    }
}

/// [`VideoBackend`] implementation backed by the isolated [`VideoWorkerHub`].
pub struct IsolatedVideoBackend {
    hub: Arc<VideoWorkerHub>,
}

impl IsolatedVideoBackend {
    pub fn new(hub: Arc<VideoWorkerHub>) -> Self {
        Self { hub }
    }

    pub fn hub(&self) -> Arc<VideoWorkerHub> {
        Arc::clone(&self.hub)
    }
}

impl VideoBackend for IsolatedVideoBackend {
    fn open_and_wait(
        &self,
        path: &Path,
        overview_open: bool,
        timeout: Duration,
    ) -> Result<VideoReadyFrame, String> {
        self.hub.open_single(path, overview_open, timeout)
    }

    fn activate_stream(&self, stream_id: u64) {
        self.hub.activate_single(stream_id);
    }

    fn stop(&self) {
        self.hub.stop_single();
    }

    fn set_overview_open(&self, open: bool) {
        self.hub.set_overview_open(open);
    }

    fn set_paused(&self, paused: bool) {
        self.hub.set_paused(paused);
    }

    fn is_playing_path(&self, path: &Path) -> bool {
        self.hub.is_playing_single(path)
    }

    fn update_settings(&self, settings: VideoSettings) {
        self.hub.update_settings(settings);
    }

    fn shutdown(&self) {
        self.hub.terminate_worker();
    }

    fn worker_hub(&self) -> Option<Arc<VideoWorkerHub>> {
        Some(Arc::clone(&self.hub))
    }
}
