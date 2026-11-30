//! GUI-side single-instance guard: take the data home or hand off to its owner.
//!
//! `dblocal_gui::run_guarded` calls [`run_guarded`] before building the service.
//! It is the one place the GUI decides whether this process is *the* app for its
//! data home:
//!
//! - It acquires the per-home lock + "show" socket from
//!   [`dblocal_core::single_instance`].
//! - If another app owns the home it sends one `show <version>` request and exits
//!   (`Handoff`), or, for a restart relaunch, waits out and then retries.
//! - If it owns the home it keeps the guard for the process lifetime and hands
//!   the listener to a thread that asks the live app to bring its window up.
//!
//! The window-raising itself lives in [`crate::app::bootstrap`]; the listener
//! only signals it through [`ShowSignal`], so the I/O thread never touches GPUI.

use std::sync::Arc;

use dblocal_core::paths::DblPaths;
use dblocal_core::single_instance::{
    self, AppGuard, AppGuardOutcome, ShowRequest, SingleInstanceError,
};

/// What [`run_guarded`] decided for this launch.
pub enum GuardDecision {
    /// This process owns the data home; it may start the GUI.
    Primary(Arc<AppGuardHandle>),
    /// Another app owns the data home and was asked to show itself; exit 0.
    HandedOff,
    /// Another app already owns the data home and was *not* asked to show
    /// itself (autostart): exit 0 without popping a window.
    AlreadyRunning,
    /// The running app did not answer; report and exit non-zero.
    Unreachable(SingleInstanceError),
}

/// Whether a handoff should ask the running app to show its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowPolicy {
    /// Ask the running app to show (a user launched the app from the menu).
    Show,
    /// Do not ask the running app to show (a login-item launch must not pop the
    /// window on top of whatever the user is doing).
    Quiet,
}

/// Keeps the guard alive for the process lifetime and serves show requests.
///
/// Dropping it releases the lock (the kernel does the rest) and stops the
/// listener thread.
pub struct AppGuardHandle {
    guard: std::sync::Mutex<Option<AppGuard>>,
    signal: ShowSignal,
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl AppGuardHandle {
    /// A channel the GUI event loop can watch for "show the window" requests.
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
        // Dropping the guard releases the lock and unlinks the socket (while
        // the lock is still held). The listener thread exits when its accept
        // fails after the socket is gone.
        if let Ok(mut slot) = self.guard.lock() {
            *slot = None;
        }
    }
}

/// One side of the "a second launch asked us to show" channel.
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
/// `show` decides whether a handoff asks the running app to raise its window.
pub fn run_guarded(paths: &DblPaths, restart: bool, show: ShowPolicy) -> GuardDecision {
    let runtime_dir = single_instance::resolve_runtime_dir(paths);
    decide(
        single_instance::acquire_app_guard(paths, restart),
        &runtime_dir,
        show,
    )
}

/// A guard used by tests, over an explicit runtime dir.
pub fn run_guarded_at(
    runtime_dir: &std::path::Path,
    restart: bool,
    show: ShowPolicy,
) -> GuardDecision {
    decide(
        single_instance::acquire_app_guard_at(runtime_dir, restart),
        runtime_dir,
        show,
    )
}

fn decide(
    outcome: AppGuardOutcome,
    runtime_dir: &std::path::Path,
    show: ShowPolicy,
) -> GuardDecision {
    match outcome {
        AppGuardOutcome::Primary(guard) => GuardDecision::Primary(start_serving(guard)),
        AppGuardOutcome::AlreadyRunning { .. } => match show {
            ShowPolicy::Quiet => GuardDecision::AlreadyRunning,
            ShowPolicy::Show => handoff_or_unreachable(runtime_dir, version()),
        },
    }
}

fn handoff_or_unreachable(runtime_dir: &std::path::Path, version: &str) -> GuardDecision {
    match single_instance::request_show(runtime_dir, version) {
        Ok(()) => GuardDecision::HandedOff,
        Err(err) => GuardDecision::Unreachable(err),
    }
}

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Wraps a guard in a handle and starts a thread that forwards show requests to
/// the GUI through the signal.
fn start_serving(mut guard: AppGuard) -> Arc<AppGuardHandle> {
    for warning in guard.warnings() {
        // Both a structured log line and a plain stderr line: the release GUI
        // has no tracing subscriber, and "start normally, log a warning" must
        // be observable (journald/stderr) rather than silently swallowed.
        tracing::warn!("single-instance guard: {warning}");
        eprintln!("single-instance guard: {warning}");
    }
    let signal = ShowSignal::channel();
    let thread = guard.take_listener().map(|listener| {
        let tx = signal.sender();
        let builder = std::thread::Builder::new().name("dblocal-show-listener".to_owned());
        builder
            .spawn(move || {
                // The request is not secret; the sender's version is only used
                // for the "restart required" notice.
                while let Ok(Some(request)) = listener.accept_request() {
                    if tx.send(request).is_err() {
                        break;
                    }
                }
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

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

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
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("the first app is signalled to show");
        assert_eq!(request.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn an_autostart_handoff_does_not_ask_to_show() {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");
        let first = run_guarded_at(&dir, false, ShowPolicy::Show);
        let GuardDecision::Primary(handle) = first else {
            panic!("first launch must own the home");
        };
        let rx = handle.signal().receiver();

        let second = run_guarded_at(&dir, false, ShowPolicy::Quiet);
        assert!(
            matches!(second, GuardDecision::AlreadyRunning),
            "an autostart launch that finds an owner stops quietly"
        );
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "an autostart launch must not pop the window"
        );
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
}
