//! GUI-side single-instance guard: take the data home or hand off to its owner.
//!
//! [`run_guarded`] runs before building the service. It is the one place the GUI
//! decides whether this process is *the* app for its data home:
//!
//! - It acquires the per-home lock and local channel from
//!   [`localith_core::single_instance`].
//! - If another app owns the home it sends one `show` or `autostart` request and
//!   exits (`HandedOff` / `AlreadyRunning`), or, for a restart relaunch, waits out
//!   and then retries.
//! - If it owns the home it keeps the guard for the process lifetime and hands the
//!   listener to a thread that asks the live app to bring its window up or to run
//!   its autostart pass.
//!
//! The window-raising itself lives in [`crate::app::bootstrap`]; the listener only
//! signals it through [`ShowSignal`], so the I/O thread never touches GPUI.

use std::sync::{Arc, OnceLock};

use localith_core::paths::DblPaths;
use localith_core::single_instance::{
    self, AppGuard, AppGuardOutcome, ListenerExit, ShowRequest, SingleInstanceError,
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

/// What the listener thread is doing, for a log line or a failing test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerState {
    /// No listener thread: the channel could not be bound or the thread could
    /// not be started (the guard warnings say which).
    Absent,
    /// The accept loop is running.
    Serving,
    /// The loop ended because the listening handle became unusable; the text is
    /// the error. Later launches report `LTH-8703` until the app restarts.
    Exited(String),
    /// The thread ended without reporting a reason, which means it panicked.
    Died,
}

impl std::fmt::Display for ListenerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => f.write_str("not running (no listener thread)"),
            Self::Serving => f.write_str("serving"),
            Self::Exited(reason) => write!(f, "exited: {reason}"),
            Self::Died => f.write_str("ended without a reason (the thread panicked)"),
        }
    }
}

/// Keeps the guard alive for the process lifetime and serves requests.
///
/// Dropping it releases the lock and unlinks the socket (the kernel does the
/// rest). The listener thread is detached: it blocks in `accept` until the
/// process exits.
pub struct AppGuardHandle {
    guard: std::sync::Mutex<Option<AppGuard>>,
    signal: ShowSignal,
    thread: Option<std::thread::JoinHandle<()>>,
    exit: Arc<OnceLock<ListenerExit>>,
}

impl std::fmt::Debug for AppGuardHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppGuardHandle")
            .field("locked", &self.locked())
            .field("listener", &self.listener_state())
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

    /// Whether the accept loop is still serving, and why not if it is not.
    pub fn listener_state(&self) -> ListenerState {
        match (&self.thread, self.exit.get()) {
            (None, _) => ListenerState::Absent,
            (Some(_), Some(exit)) => ListenerState::Exited(exit.reason().to_owned()),
            (Some(thread), None) if thread.is_finished() => ListenerState::Died,
            (Some(_), None) => ListenerState::Serving,
        }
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
        // lock is still held). The listener thread is not stopped: unlinking a
        // listening socket does not fail its `accept`, so it blocks there until
        // the process exits.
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
/// The loop keeps serving after a bad peer and after an `accept` error that is
/// not fatal (a peer that vanished, or the process running short of descriptors or
/// memory): one client that connects and closes, or sends junk, must never take
/// the channel down and make every later launch fail. If it does end, the core
/// loop has already written why to stderr, and the handle reports it through
/// [`AppGuardHandle::listener_state`].
fn start_serving(mut guard: AppGuard) -> Arc<AppGuardHandle> {
    for warning in guard.warnings() {
        // Both a structured log line and a plain stderr line: the release GUI has
        // no tracing subscriber, and "start normally, log a warning" must be
        // observable (journald/stderr) rather than silently swallowed.
        tracing::warn!("single-instance guard: {warning}");
        warn_stderr(&format!("single-instance guard: {warning}"));
    }
    let signal = ShowSignal::channel();
    let exit = Arc::new(OnceLock::new());
    let thread = guard.take_listener().and_then(|listener| {
        let tx = signal.sender();
        let ended = Arc::clone(&exit);
        let builder = std::thread::Builder::new().name("localith-show-listener".to_owned());
        builder
            .spawn(move || {
                // The request is not secret; the sender's version is only used for
                // the "restart required" notice. Each peer is served on its own
                // thread inside `serve_forever`, so the channel never waits on a
                // silent client; this thread only forwards the decoded request.
                let reason = listener.serve_forever(move |request| {
                    let _ = tx.send(request);
                });
                let _ = ended.set(reason);
            })
            .map_err(|err| {
                tracing::warn!("could not start the show listener thread: {err}");
                warn_stderr(&format!(
                    "single-instance guard: could not start the show listener thread: {err}"
                ));
            })
            .ok()
    });
    Arc::new(AppGuardHandle {
        guard: std::sync::Mutex::new(Some(guard)),
        signal,
        thread,
        exit,
    })
}

/// Writes one line to stderr and ignores a failed write. Not `eprintln!`: it panics
/// when stderr is hung up or closed (EIO, EPIPE), and these lines are written while
/// the guard is being set up and the listener is being started.
fn warn_stderr(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

#[cfg(test)]
mod trail;

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::trail::{Trail, connect, exchange, read_reply, send};
    use super::*;
    use localith_core::single_instance::SHOW_REQUEST_TIMEOUT;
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
        assert_eq!(handle.listener_state(), ListenerState::Serving);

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
        // ignored, and a later good launch must still reach the app. Every step
        // is timed; a failure names the step, the listener's state and whether the
        // whole process froze (see `trail`), instead of just `NoAnswer`.
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");
        let mut trail = Trail::start(&dir);
        let first = run_guarded_at(&dir, false, ShowPolicy::Show);
        let GuardDecision::Primary(handle) = first else {
            panic!("first launch must own the home: {first:?}");
        };
        let rx = handle.signal().receiver();
        let patient = Duration::from_secs(10);
        let connect_dir = || connect(&dir).map_err(|err| format!("connect failed: {err}"));
        let show_arrives = || {
            let expected = ShowRequest::show(env!("CARGO_PKG_VERSION"));
            match rx.recv_timeout(patient) {
                Ok(request) if request == expected => Ok(()),
                Ok(other) => Err(format!("expected {expected:?}, the app got {other:?}")),
                Err(err) => Err(format!("the app got no request within 10 s: {err}")),
            }
        };

        // Bad peer 1 connects and closes without a byte.
        trail.step("bad peer 1: connect, close at once", &handle, || {
            connect_dir().map(drop)
        });
        // Bad peer 2 sends junk. Waiting for the listener's answer, instead of a
        // fixed sleep, proves it has read the junk and is still answering.
        let junk = trail.step("bad peer 2: connect", &handle, connect_dir);
        trail.step("bad peer 2: send junk", &handle, || send(&junk, b"hello\n"));
        trail.step("bad peer 2: the listener answers it", &handle, || {
            read_reply(junk, patient).and_then(|reply| match reply.as_str() {
                "ok" => Ok(()),
                other => Err(format!("expected 'ok', got '{other}'")),
            })
        });
        trail.step("the listener is still serving", &handle, || {
            Trail::listener_alive(&handle)
        });

        // The second launch, by hand and bounded like the real one (3 s), so a
        // failure names the stage: connect, write or the wait for the reply.
        trail.step("second launch: exchange by hand", &handle, || {
            exchange(&dir, SHOW_REQUEST_TIMEOUT)
        });
        trail.step("second launch: the app got `show`", &handle, show_arrives);

        // And once through the real client path, which must still hand off.
        trail.step(
            "second launch: real handoff",
            &handle,
            || match run_guarded_at(&dir, false, ShowPolicy::Show) {
                GuardDecision::HandedOff => Ok(()),
                other => Err(format!("{other:?}")),
            },
        );
        trail.step("real handoff: the app got `show`", &handle, show_arrives);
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
        assert_eq!(
            handle.listener_state(),
            ListenerState::Absent,
            "a degraded start has no listener thread"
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
