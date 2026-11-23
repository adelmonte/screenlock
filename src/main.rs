macro_rules! warn {
    ($($arg:tt)*) => { eprintln!("screenlock: {}", format_args!($($arg)*)) };
}

macro_rules! debug {
    ($($arg:tt)*) => {
        if *$crate::DEBUG { eprintln!("screenlock: {}", format_args!($($arg)*)) }
    };
}

mod app;
mod auth;
mod color;
mod config;
mod render;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::exit;
use std::sync::LazyLock;
use std::time::Instant;

use calloop::EventLoop;
use calloop::signals::{Signal, Signals};
use cosmic_text::FontSystem;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::session_lock::SessionLockState;
use wayland_client::{Connection, globals::registry_queue_init};

use crate::app::{App, Setup};

static DEBUG: LazyLock<bool> = LazyLock::new(|| std::env::var_os("SCREENLOCK_DEBUG").is_some());

const USAGE: &str = "\
Usage: screenlock [OPTIONS]

Options:
  -c, --config <FILE>  Load this config instead of ~/.config/screenlock/config.toml
  -d, --daemonize      Detach, returning only once the screen is locked
  -v, --version        Show version
  -h, --help           Show this help

Sending SIGUSR1 or SIGTERM to a running screenlock unlocks the session.";

struct Args {
    config: Option<PathBuf>,
    daemonize: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        config: None,
        daemonize: false,
    };
    let mut it = std::env::args_os().skip(1);
    while let Some(arg) = it.next() {
        let arg = arg.to_string_lossy().into_owned();
        match arg.as_str() {
            "-c" | "--config" => match it.next() {
                Some(path) => args.config = Some(PathBuf::from(path)),
                None => fail("--config needs a path"),
            },
            "-d" | "--daemonize" => args.daemonize = true,
            "-v" | "--version" => {
                println!("screenlock {}", env!("CARGO_PKG_VERSION"));
                exit(0);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            other => {
                if let Some(path) = other.strip_prefix("--config=") {
                    args.config = Some(PathBuf::from(path));
                } else {
                    fail(&format!("unknown option `{other}`\n\n{USAGE}"));
                }
            }
        }
    }
    args
}

fn fail(msg: &str) -> ! {
    warn!("{msg}");
    exit(1);
}

/// Forks into the background. The original process waits until the child
/// reports the session locked, so callers like `swayidle before-sleep` only
/// continue once the screen is covered. Returns the write end of that pipe.
fn daemonize() -> OwnedFd {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        fail("failed to daemonize: pipe");
    }
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

    match unsafe { libc::fork() } {
        -1 => fail("failed to daemonize: fork"),
        0 => {}
        child => {
            drop(write);
            let mut status = 0;
            unsafe { libc::waitpid(child, &mut status, 0) };
            let mut pfd = libc::pollfd {
                fd: read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 5000) };
            let mut byte = 0u8;
            let ok = ready > 0
                && unsafe { libc::read(read.as_raw_fd(), &mut byte as *mut u8 as *mut _, 1) } == 1
                && byte == b'1';
            exit(if ok { 0 } else { 1 });
        }
    }

    drop(read);
    if unsafe { libc::setsid() } == -1 {
        exit(1);
    }
    match unsafe { libc::fork() } {
        -1 => exit(1),
        0 => write,
        _ => exit(0),
    }
}

fn main() {
    let args = parse_args();
    let notify = args.daemonize.then(daemonize);

    let config_path = args.config.or_else(config::default_path);
    let config = config::load(config_path.as_deref());
    debug!("config: {:?}", config_path);

    let user = auth::current_user().unwrap_or_else(|| fail("cannot determine the current user"));
    let pam_service = auth::resolve_service(config.pam_service.as_deref());
    debug!("PAM service `{pam_service}` for `{user}`");

    // Signals must be blocked before any thread starts so they all inherit the mask.
    let signals = Signals::new(&[Signal::SIGUSR1, Signal::SIGTERM])
        .unwrap_or_else(|e| fail(&format!("cannot set up signals: {e}")));

    let conn = Connection::connect_to_env()
        .unwrap_or_else(|e| fail(&format!("cannot connect to the Wayland compositor: {e}")));
    let (globals, mut queue) =
        registry_queue_init::<App>(&conn).unwrap_or_else(|e| fail(&format!("registry: {e}")));
    let qh = queue.handle();
    let lock_state = SessionLockState::new(&globals, &qh);

    let started = Instant::now();
    let fonts = FontSystem::new();
    debug!("fonts loaded in {:?}", started.elapsed());

    let mut event_loop: EventLoop<'static, App> =
        EventLoop::try_new().unwrap_or_else(|e| fail(&format!("event loop: {e}")));
    let (auth_tx, auth_rx) = calloop::channel::channel();
    let handle = event_loop.handle();

    let setup = Setup {
        config,
        fonts,
        pam_service,
        user,
        auth_tx,
        notify,
    };
    let mut app =
        App::new(conn.clone(), &globals, qh, handle.clone(), setup).unwrap_or_else(|e| fail(&e));

    // Outputs are only known after the first roundtrip.
    if let Err(e) = queue.roundtrip(&mut app) {
        fail(&format!("roundtrip: {e}"));
    }
    if let Err(e) = app.lock(&lock_state) {
        fail(&e);
    }

    WaylandSource::new(conn, queue)
        .insert(handle.clone())
        .unwrap_or_else(|e| fail(&format!("wayland source: {e}")));
    handle
        .insert_source(auth_rx, |event, _, app| {
            if let calloop::channel::Event::Msg(event) = event {
                app.on_auth(event);
            }
        })
        .unwrap_or_else(|e| fail(&format!("auth channel: {e}")));
    handle
        .insert_source(signals, |_, _, app| app.on_signal())
        .unwrap_or_else(|e| fail(&format!("signal source: {e}")));

    while app.exit.is_none() {
        if let Err(e) = event_loop.dispatch(None, &mut app) {
            // Leaving here without unlocking keeps the session locked.
            fail(&format!("event loop: {e}"));
        }
    }
    exit(app.exit.unwrap_or(0));
}
