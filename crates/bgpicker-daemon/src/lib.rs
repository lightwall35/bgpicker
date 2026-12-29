//! Unified Wayland wallpaper daemon (`bgpicker-daemon`) and CLI client (`bgpickerctl`).

pub mod actor;
pub mod ctl;
pub mod daemon;
pub mod inotify;
mod layered;
pub mod ipc;
pub mod mouse;
pub mod renderer;
pub mod video;
pub mod video_worker;
pub mod visualizer;
