//! GUI-side single-instance guard: take the data home or hand off to its owner.
//!
//! [`run_guarded`] runs before building the service. It is the one place the GUI
//! decides whether this process is *the* app for its data home:
//!
//! - It acquires the per-home lock and local channel from
//!   [`dblocal_core::single_instance`].
//! - If another app owns the home it sends one `show` or `autostart` request and
//!   exits (`HandedOff` / `AlreadyRunning`), or, for a restart relaunch, waits out
//!   and then retries.
//! - If it owns the home it keeps the guard for the process lifetime and hands the
//!   listener to a thread that asks the live app to bring its window up or to run
//!   its autostart pass.
//!
//! The window-raising itself lives in [`crate::app::bootstrap`]; the listener only
//! signals it through [`ShowSignal`], so the I/O thread never touches GPUI.

use std::sync::Arc;

use dblocal_core::paths::DblPaths;
use dblocal_core::single_instance::{
    self, AppGuard, AppGuardOutcome, ShowRequest, SingleInstanceError,
};

/// What [`run_guarded`] decided for this launch.
#[derive(Debug)]
pub enum GuardDecision {
    /// This process owns the data home; it may start the GUI.
    Primary(Arc<AppGuardHandle>),
    /// Another app owns the data home and was asked to show itself; exit 0.
    HandedOff,
    /// Another app already owns the data home and was *not* asked to show itself
    /// (autostart): exit 0 without popping a window.
    AlreadyRunning,
    /// The running app did not answer; report and exit non-zero.
    Unreachable(SingleInstanceError),
}

/// Which request a handoff should send to the running app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowPolicy {
    /// `show`: a user launched the app from the menu; ask it to raise its window.
    Show,
    /// `autostart`: the login item found a running app; ask it to run its flagged
    /// instances without opening or raising a window.
    Autostart,
}

/// Keeps the guard alive for the process lifetime and serves requests.
///
/// Dropping it releases the lock (the kernel does the rest) and stops the listener
/// thread.
pub struct AppGuardHandle {
    guard: std::sync::Mutex<Option<AppGuard>>,
    signal: ShowSignal,
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for AppGuardHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppGuardHandle")
            .field("locked", &self.locked())
            .finish_non_exhaustive()
    }
}

impl AppGuardHandle {
    fn locked(&self) -> bool {
        self.guard
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(AppGuard::is_locked))
            .unwrap_or(false)
    }

    /// A channel the GUI event loop can watch for incoming requests.
    pub fn signal(&self) -> &ShowSignal {
        &self.signal
    }

    /// Warnings recorded while acquiring the guard, for a single log line.
    pub fn warnings(&self) -> Vec<String> {
        self.guard
            .lock()
            .ok()
            .map(|guard| {
                guard
                    .as_ref()
                    .map(|g| g.warnings().iter().map(|w| w.diagnostic()).collect())
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }
}

impl Drop for AppGuardHandle {
    fn drop(&mut self) {
        // Dropping the guard releases the lock and unlinks the socket (while the
        // lock is still held). The listener thread exits when its accept fails
        // after the socket is gone.
        if let Ok(mut slot) = self.guard.lock() {
            *slot = None;
        }
    }
}

/// One side of the "another launch asked us something" channel.
#[derive(Clone)]
pub struct ShowSignal {
    tx: flume::Sender<ShowRequest>,
    rx: flume::Receiver<ShowRequest>,
}

impl ShowSignal {
    fn channel() -> Self {
        let (tx, rx) = flume::bounded(8);
        Self { tx, rx }
    }

    /// The GUI event loop awaits the next request off this receiver.
    pub fn receiver(&self) -> flume::Receiver<ShowRequest> {
        self.rx.clone()
    }

    fn sender(&self) -> flume::Sender<ShowRequest> {
        self.tx.clone()
    }
}

/// Takes the data home or hands off to its owner.
///
/// `restart` marks a post-update relaunch (see [`single_instance::RESTART_ARG`]).
/// `show` decides which request a handoff sends to the running app.
pub fn run_guarded(paths: &DblPaths, restart: bool, show: ShowPolicy) -> GuardDecision {
    let ipc_dir = single_instance::ipc_dir(paths);
    decide(
        single_instance::acquire_app_guard(paths, restart),
        &ipc_dir,
        show,
    )
}

/// A guard used by tests, over an explicit IPC dir.
pub fn run_guarded_at(ipc_dir: &std::path::Path, restart: bool, show: ShowPolicy) -> GuardDecision {
    decide(
        single_instance::acquire_app_guard_at(ipc_dir, restart),
        ipc_dir,
        show,
    )
}

fn decide(outcome: AppGuardOutcome, ipc_dir: &std::path::Path, show: ShowPolicy) -> GuardDecision {
    match outcome {
        AppGuardOutcome::Primary(guard) => GuardDecision::Primary(start_serving(*guard)),
        AppGuardOutcome::AlreadyRunning { .. } => handoff(ipc_dir, show),
    }
}

fn handoff(ipc_dir: &std::path::Path, show: ShowPolicy) -> GuardDecision {
    let version = version();
    let delivered = match show {
        ShowPolicy::Show => single_instance::request_show(ipc_dir, version),
        ShowPolicy::Autostart => single_instance::request_autostart(ipc_dir, version),
    };
    match delivered {
        Ok(()) => match show {
            ShowPolicy::Show => GuardDecision::HandedOff,
            ShowPolicy::Autostart => GuardDecision::AlreadyRunning,
        },
        Err(err) => GuardDecision::Unreachable(err),
    }
}

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Wraps a guard in a handle and starts a thread that forwards requests to the
/// GUI through the signal.
///
/// The loop keeps serving after a bad peer and after a transient accept error:
/// one client that connects and closes, or sends junk, must never take the
/// channel down and make every later launch fail.
fn start_serving(mut guard: AppGuard) -> Arc<AppGuardHandle> {
    for warning in guard.warnings() {
        // Both a structured log line and a plain stderr line: the release GUI has
        // no tracing subscriber, and "start normally, log a warning" must be
        // observable (journald/stderr) rather than silently swallowed.
        tracing::warn!("single-instance guard: {warning}");
        eprintln!("single-instance guard: {warning}");
    }
    let signal = ShowSignal::channel();
    let thread = guard.take_listener().map(|listener| {
        let tx = signal.sender();
        let builder = std::thread::Builder::new().name("dblocal-show-listener".to_owned());
        builder
            .spawn(move || {
                // The request is not secret; the sender's version is only used for
                // the "restart required" notice. Each peer is served on its own
                // thread inside `serve_forever`, so the channel never waits on a
                // silent client; this thread only forwards the decoded request.
                listener.serve_forever(move |request| {
                    let _ = tx.send(request);
                });
            })
            .map_err(|err| tracing::warn!("could not start the show listener thread: {err}"))
            .ok()
    });
    Arc::new(AppGuardHandle {
        guard: std::sync::Mutex::new(Some(guard)),
        signal,
        _thread: thread.flatten(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use std::time::Duration;

    #[test]
    fn a_second_guarded_launch_hands_off_and_signals_show() {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");

        let first = run_guarded_at(&dir, false, ShowPolicy::Show);
        let GuardDecision::Primary(handle) = first else {
            panic!("first launch must own the home");
        };
        let rx = handle.signal().receiver();

        let second = run_guarded_at(&dir, false, ShowPolicy::Show);
        assert!(
            matches!(second, GuardDecision::HandedOff),
            "a second launch must hand off"
        );
        // The first app receives the show request.
        let request = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the first app is signalled to show");
        assert_eq!(request, ShowRequest::show(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn a_bad_peer_does_not_take_the_listener_down() {
        // A client that connects and closes (or sends junk) must be answered and
        // ignored, and a later good launch must still reach the app.
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");
        let first = run_guarded_at(&dir, false, ShowPolicy::Show);
        let GuardDecision::Primary(handle) = first else {
            panic!("first launch must own the home");
        };
        let rx = handle.signal().receiver();

        // Poke the channel directly: one empty connection, one junk line.
        poke(&dir, b"");
        poke(&dir, b"hello\n");
        std::thread::sleep(Duration::from_millis(200));

        // A real second launch must still be served.
        let second = run_guarded_at(&dir, false, ShowPolicy::Show);
        assert!(
            matches!(second, GuardDecision::HandedOff),
            "the listener must survive a bad peer: {second:?}"
        );
        let request = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the good launch is served after the bad ones");
        assert_eq!(request, ShowRequest::show(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn an_autostart_handoff_requests_the_pass_without_showing() {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");
        let first = run_guarded_at(&dir, false, ShowPolicy::Show);
        let GuardDecision::Primary(handle) = first else {
            panic!("first launch must own the home");
        };
        let rx = handle.signal().receiver();

        let second = run_guarded_at(&dir, false, ShowPolicy::Autostart);
        assert!(
            matches!(second, GuardDecision::AlreadyRunning),
            "an autostart launch that finds an owner stops quietly"
        );
        let request = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the login item still asks the running app to run the pass");
        assert_eq!(request, ShowRequest::autostart(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn a_degraded_guard_still_starts_the_app() {
        let home = tempfile::tempdir().expect("home");
        let blocker = home.path().join("file");
        std::fs::write(&blocker, b"x").expect("file");
        let decision = run_guarded_at(&blocker.join("ipc"), false, ShowPolicy::Show);
        let GuardDecision::Primary(handle) = decision else {
            panic!("a broken guard must still start the app");
        };
        assert!(
            !handle.warnings().is_empty(),
            "the degradation is reported for the log"
        );
    }

    #[test]
    fn with_no_owner_the_launch_becomes_primary_not_a_handoff() {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");
        std::fs::create_dir_all(&dir).expect("dir");
        let decision = run_guarded_at(&dir, false, ShowPolicy::Show);
        assert!(
            matches!(decision, GuardDecision::Primary(_)),
            "with no owner the launch becomes primary"
        );
    }

    /// Connects to the home's channel and sends `bytes`, then closes.
    #[cfg(unix)]
    fn poke(dir: &std::path::Path, bytes: &[u8]) {
        use interprocess::local_socket::ToFsName as _;
        use std::io::Write as _;
        let sock = dir.join(dblocal_core::single_instance::socket_name());
        let mut stream = interprocess::local_socket::ConnectOptions::new()
            .name(
                sock.as_path()
                    .to_fs_name::<interprocess::local_socket::GenericFilePath>()
                    .expect("socket path"),
            )
            .connect_sync()
            .expect("connect to the channel");
        if !bytes.is_empty() {
            let _ = stream.write_all(bytes);
        }
        // Dropping closes; for the empty case that is the whole point.
        drop(stream);
    }

    /// The Windows pipe variant of [`poke`], over the same derived name the app
    /// binds.
    #[cfg(windows)]
    fn poke(dir: &std::path::Path, bytes: &[u8]) {
        use interprocess::local_socket::{GenericNamespaced, ToNsName as _};
        use std::io::Write as _;
        let home = dir.parent().expect("home");
        let name = format!(
            "{}-{}",
            dblocal_core::single_instance::PIPE_PREFIX,
            dblocal_core::single_instance::home_key(home)
        );
        let mut stream = interprocess::local_socket::ConnectOptions::new()
            .name(
                name.as_str()
                    .to_ns_name::<GenericNamespaced>()
                    .expect("pipe name"),
            )
            .connect_sync()
            .expect("connect to the channel");
        if !bytes.is_empty() {
            let _ = stream.write_all(bytes);
        }
        drop(stream);
    }
}
