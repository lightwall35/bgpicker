use std::env;
use std::os::fd::RawFd;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut sock_fd: Option<RawFd> = None;
    let mut i = 1usize;
    while i < args.len() {
        if args[i] == "--fd" && i + 1 < args.len() {
            if let Ok(fd) = args[i + 1].parse::<RawFd>() {
                sock_fd = Some(fd);
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    let Some(fd) = sock_fd else {
        eprintln!("bgpicker-video-worker: missing --fd <raw_fd>");
        return ExitCode::from(2);
    };
    match bgpicker_daemon::video_worker::run_worker_main(fd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bgpicker-video-worker: {err}");
            ExitCode::FAILURE
        }
    }
}
