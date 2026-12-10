//! The accept loop behind `ShowListener::serve_forever`: what an `accept` error
//! means, how long to pause, what gets reported, and what happens to a peer.
//!
//! # What an accept error means
//!
//! The loop is the only thing that answers a second launch. If it ends, the
//! listening socket is dropped (and, on Unix, its file is unlinked), so every later
//! launch reports `LTH-8703` until the app is closed and reopened. The release GUI
//! has no tracing subscriber, so nobody sees why. An error therefore ends the loop
//! only when retrying cannot help:
//!
//! - [`AcceptAction::Stop`]: the listening handle itself is unusable (`EBADF`,
//!   `EINVAL`, `ENOTSOCK`; `ERROR_INVALID_HANDLE` on Windows).
//! - [`AcceptAction::Retry`]: a peer went away before it could be taken
//!   (`ECONNABORTED`, `ECONNRESET`, `EINTR`, `EAGAIN`, a broken pipe). Nothing is
//!   wrong with the listener, so it pauses briefly and says nothing.
//! - [`AcceptAction::Backoff`]: everything else, in particular running out of file
//!   descriptors (`EMFILE`, `ENFILE`), memory or buffers (`ENOMEM`, `ENOBUFS`,
//!   `ERROR_NO_SYSTEM_RESOURCES`) and any error this code has never seen. These
//!   usually clear on their own, so the loop pauses for longer each time (up to
//!   [`ACCEPT_BACKOFF_MAX`]) and keeps serving. A pending client stays queued in
//!   the kernel meanwhile, and a Windows pipe keeps its connected instance, so the
//!   retry still serves it.
//!
//! Note that unlinking `app.sock` does not make `accept` fail on Linux: the
//! listening descriptor stays valid. The loop cannot notice that; only the guard
//! that owns the file removes it, and only when the process is exiting.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use interprocess::local_socket::Stream;

use super::guard::{
    ACCEPT_BACKOFF, ACCEPT_BACKOFF_MAX, MAX_CONCURRENT_PEERS, read_bounded, write_reply,
};
use super::protocol::{RECEIVE_TIMEOUT, ShowRequest};

/// The most often one kind of repeated failure writes a line.
const REPORT_INTERVAL: Duration = Duration::from_secs(30);
/// The reply to a peer that cannot be served right now.
const BUSY: &[u8] = b"busy\n";
/// The reply to every peer that was read, good or bad.
const OK: &[u8] = b"ok\n";

/// Why `serve_forever` returned. The loop only ends when the listening handle is
/// unusable, so this is always a defect report, never a normal shutdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerExit {
    reason: String,
}

impl ListenerExit {
    fn new(reason: String) -> Self {
        Self { reason }
    }

    /// The error that ended the loop, as text for a log line.
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl std::fmt::Display for ListenerExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// What the loop does after one failed `accept`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AcceptAction {
    /// A peer vanished before it was taken: pause for the base interval, no log.
    Retry,
    /// Short of a resource, or an unknown error: pause longer each time, keep
    /// serving, and say so (rate-limited).
    Backoff,
    /// The listening handle is unusable: end the loop and say why.
    Stop,
}

/// Classifies an `accept` error. Pure, so it is tested without exhausting real
/// descriptors; see the module documentation for the three outcomes.
pub(super) fn classify_accept_error(err: &io::Error) -> AcceptAction {
    if let Some(raw) = err.raw_os_error() {
        if listener_unusable(raw) {
            return AcceptAction::Stop;
        }
        if peer_error(raw) {
            return AcceptAction::Retry;
        }
    }
    match err.kind() {
        io::ErrorKind::WouldBlock
        | io::ErrorKind::Interrupted
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::NotConnected
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::TimedOut => AcceptAction::Retry,
        _ => AcceptAction::Backoff,
    }
}

/// OS errors that mean the listening handle is not a usable listener any more.
#[cfg(unix)]
fn listener_unusable(raw: i32) -> bool {
    use nix::errno::Errno;
    matches!(
        Errno::from_raw(raw),
        Errno::EBADF | Errno::EINVAL | Errno::ENOTSOCK
    )
}

/// OS errors that mean the listening handle is not a usable listener any more.
#[cfg(windows)]
fn listener_unusable(raw: i32) -> bool {
    use windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE;
    u32::try_from(raw).is_ok_and(|code| code == ERROR_INVALID_HANDLE)
}

/// OS errors that mean the listening handle is not a usable listener any more.
#[cfg(not(any(unix, windows)))]
fn listener_unusable(_raw: i32) -> bool {
    false
}

/// OS errors that only say a peer went away, beyond what `ErrorKind` names.
#[cfg(unix)]
fn peer_error(raw: i32) -> bool {
    use nix::errno::Errno;
    // Linux reports a protocol error already pending on the new connection
    // from `accept`; `accept(2)` says to treat it like `EAGAIN`.
    matches!(Errno::from_raw(raw), Errno::EPROTO)
}

/// OS errors that only say a peer went away, beyond what `ErrorKind` names.
#[cfg(windows)]
fn peer_error(raw: i32) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_NOT_CONNECTED,
    };
    u32::try_from(raw).is_ok_and(|code| {
        matches!(
            code,
            ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED
        )
    })
}

/// OS errors that only say a peer went away, beyond what `ErrorKind` names.
#[cfg(not(any(unix, windows)))]
fn peer_error(_raw: i32) -> bool {
    false
}

/// How long the loop pauses after a failed `accept`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pacing {
    /// The pause after a [`AcceptAction::Retry`] and after the first backoff.
    pub base: Duration,
    /// The longest pause, reached by doubling.
    pub cap: Duration,
}

impl Pacing {
    /// The production pacing: `ACCEPT_BACKOFF`, doubling up to `ACCEPT_BACKOFF_MAX`.
    pub(super) const DEFAULT: Self = Self {
        base: ACCEPT_BACKOFF,
        cap: ACCEPT_BACKOFF_MAX,
    };

    /// The pause after the `failures`-th consecutive backoff error (1 is the
    /// first): `base`, `2 * base`, `4 * base` ... never above `cap`.
    fn delay(self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        self.base.saturating_mul(1 << doublings).min(self.cap)
    }
}

/// Rate-limits the lines for one kind of repeated failure: the first failure of a
/// streak is reported at once, later ones at most every [`REPORT_INTERVAL`], and the
/// end of a streak that was reported is reported once.
struct Streak {
    what: &'static str,
    failures: u32,
    unreported: u32,
    last_line: Option<Instant>,
}

impl Streak {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            failures: 0,
            unreported: 0,
            last_line: None,
        }
    }

    /// Records one failure; returns the line to write, if one is due.
    fn failed(&mut self, now: Instant, detail: &dyn std::fmt::Display) -> Option<String> {
        self.failures = self.failures.saturating_add(1);
        self.unreported = self.unreported.saturating_add(1);
        let line = match self.last_line {
            None => format!(
                "single-instance listener: {}: {detail}; it keeps trying",
                self.what
            ),
            Some(at) if now.duration_since(at) >= REPORT_INTERVAL => format!(
                "single-instance listener: {}: still failing, {}: {detail}",
                self.what,
                plural(self.unreported, "more failure")
            ),
            Some(_) => return None,
        };
        self.last_line = Some(now);
        self.unreported = 0;
        Some(line)
    }

    /// Ends the streak; returns a line only if the streak was ever reported.
    fn cleared(&mut self) -> Option<String> {
        let line = self.last_line.map(|_| {
            format!(
                "single-instance listener: working again after {} ({})",
                plural(self.failures, "failure"),
                self.what
            )
        });
        self.failures = 0;
        self.unreported = 0;
        self.last_line = None;
        line
    }
}

/// `1 failure`, `2 failures`.
fn plural(count: u32, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// A peer's work, run on a thread of its own.
pub(super) type PeerJob = Box<dyn FnOnce() + Send + 'static>;

/// What the loop takes from its environment. Production passes the real
/// listener, `std::thread` and a stderr writer; a test passes a source of
/// failures, so the recovery paths run without exhausting anything real.
pub(super) struct Env<A, S, R> {
    /// One blocking `accept`.
    pub accept: A,
    /// Starts a peer's work on its own thread.
    pub spawn: S,
    /// Where the one-line reports go.
    pub report: R,
    /// How long to pause after a failed `accept`.
    pub pacing: Pacing,
}

/// Serves peers until the listening handle is unusable.
pub(super) fn run<A, S, R>(
    mut env: Env<A, S, R>,
    active: &Arc<AtomicUsize>,
    sink: &Arc<dyn Fn(ShowRequest) + Send + Sync>,
) -> ListenerExit
where
    A: FnMut() -> io::Result<Stream>,
    S: FnMut(PeerJob) -> io::Result<()>,
    R: FnMut(&str),
{
    let mut accepts = Streak::new("accept failed");
    let mut spawns = Streak::new("could not start a thread for a peer, so it was told busy");
    let mut consecutive: u32 = 0;
    loop {
        let stream = match (env.accept)() {
            Ok(stream) => stream,
            Err(err) => match classify_accept_error(&err) {
                AcceptAction::Retry => {
                    std::thread::sleep(env.pacing.base);
                    continue;
                }
                AcceptAction::Backoff => {
                    consecutive = consecutive.saturating_add(1);
                    if let Some(line) = accepts.failed(Instant::now(), &err) {
                        (env.report)(&line);
                    }
                    std::thread::sleep(env.pacing.delay(consecutive));
                    continue;
                }
                AcceptAction::Stop => {
                    let exit = ListenerExit::new(err.to_string());
                    (env.report)(&format!(
                        "single-instance listener stopped: {err}; a second launch will report \
                         LTH-8703 until this app is restarted"
                    ));
                    return exit;
                }
            },
        };
        consecutive = 0;
        if let Some(line) = accepts.cleared() {
            (env.report)(&line);
        }
        hand_to_peer_thread(
            stream,
            active,
            sink,
            &mut env.spawn,
            &mut spawns,
            &mut env.report,
        );
    }
}

/// Serves one accepted connection on its own thread, or tells it `busy`.
fn hand_to_peer_thread<S, R>(
    stream: Stream,
    active: &Arc<AtomicUsize>,
    sink: &Arc<dyn Fn(ShowRequest) + Send + Sync>,
    spawn: &mut S,
    spawns: &mut Streak,
    report: &mut R,
) where
    S: FnMut(PeerJob) -> io::Result<()>,
    R: FnMut(&str),
{
    // The thread gets a clone, so a failed spawn (which drops the closure and
    // its clone) still leaves this one to answer `busy` on.
    let stream = Arc::new(stream);
    if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_PEERS {
        active.fetch_sub(1, Ordering::SeqCst);
        write_reply(&stream, BUSY);
        return;
    }
    let job: PeerJob = {
        let stream = Arc::clone(&stream);
        let active = Arc::clone(active);
        let sink = Arc::clone(sink);
        Box::new(move || serve_peer(&stream, &active, sink.as_ref()))
    };
    match spawn(job) {
        Ok(()) => {
            if let Some(line) = spawns.cleared() {
                report(&line);
            }
        }
        Err(err) => {
            active.fetch_sub(1, Ordering::SeqCst);
            write_reply(&stream, BUSY);
            if let Some(line) = spawns.failed(Instant::now(), &err) {
                report(&line);
            }
        }
    }
}

/// Reads one request from a peer, always answers it, then forwards it.
fn serve_peer(stream: &Stream, active: &AtomicUsize, sink: &(dyn Fn(ShowRequest) + Send + Sync)) {
    let request =
        read_bounded(stream, RECEIVE_TIMEOUT).and_then(|bytes| ShowRequest::decode(&bytes));
    // Always answer, so the sender's bounded wait never hangs on a bad peer.
    write_reply(stream, OK);
    active.fetch_sub(1, Ordering::SeqCst);
    if let Some(request) = request {
        sink(request);
    }
}

/// Starts a peer's work on a named thread.
pub(super) fn spawn_peer_thread(job: PeerJob) -> io::Result<()> {
    std::thread::Builder::new()
        .name("localith-show-peer".to_owned())
        .spawn(job)
        .map(|_handle| ())
}

/// Writes a report to the tracing log and to stderr. The release GUI installs no
/// tracing subscriber, so stderr (journald, a terminal) is what anyone sees.
pub(super) fn report_line(line: &str) {
    tracing::warn!("{line}");
    write_report(&mut io::stderr().lock(), line);
}

/// Writes one report line and ignores a failed write. Not `eprintln!`: it panics when
/// stderr is hung up or closed (EIO, EPIPE), and a panic here would end the accept loop
/// this line is about.
fn write_report(out: &mut dyn io::Write, line: &str) {
    let _ = writeln!(out, "{line}");
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};

    use interprocess::local_socket::traits::Listener as _;

    use super::super::guard::{Channel, acquire_app_guard_at, connect_stream, request_show};
    use super::super::{AppGuardOutcome, IPC_DIR};
    use super::*;

    fn assert_action(err: &io::Error, expected: AcceptAction) {
        assert_eq!(
            classify_accept_error(err),
            expected,
            "{err:?} ({:?}) should be {expected:?}",
            err.kind()
        );
    }

    #[test]
    fn peers_that_vanish_only_pause_the_loop() {
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::NotConnected,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::TimedOut,
        ] {
            assert_action(&io::Error::from(kind), AcceptAction::Retry);
        }
    }

    #[test]
    fn errors_nobody_has_classified_back_off_instead_of_ending_the_loop() {
        // These used to end the loop for good; none says the listener is gone.
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::AddrInUse,
            io::ErrorKind::NotFound,
            io::ErrorKind::OutOfMemory,
            io::ErrorKind::Other,
        ] {
            assert_action(&io::Error::from(kind), AcceptAction::Backoff);
        }
        assert_action(&io::Error::other("poisoned"), AcceptAction::Backoff);
    }

    #[cfg(unix)]
    #[test]
    fn unix_errno_values_are_classified() {
        use nix::errno::Errno;
        let os = |errno: Errno| io::Error::from_raw_os_error(errno as i32);
        // Out of descriptors, memory or buffers: wait and keep serving.
        for errno in [
            Errno::EMFILE,
            Errno::ENFILE,
            Errno::ENOBUFS,
            Errno::ENOMEM,
            Errno::EPERM,
        ] {
            assert_action(&os(errno), AcceptAction::Backoff);
        }
        // A peer that went away before it was taken.
        for errno in [
            Errno::ECONNABORTED,
            Errno::ECONNRESET,
            Errno::EINTR,
            Errno::EAGAIN,
            Errno::EPROTO,
        ] {
            assert_action(&os(errno), AcceptAction::Retry);
        }
        // The listening descriptor is not a usable listener.
        for errno in [Errno::EBADF, Errno::EINVAL, Errno::ENOTSOCK] {
            assert_action(&os(errno), AcceptAction::Stop);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_error_codes_are_classified() {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_INVALID_HANDLE, ERROR_NO_DATA,
            ERROR_NO_SYSTEM_RESOURCES, ERROR_NOT_ENOUGH_MEMORY, ERROR_OUTOFMEMORY, ERROR_PIPE_BUSY,
            ERROR_PIPE_NOT_CONNECTED, ERROR_TOO_MANY_OPEN_FILES,
        };
        let os = |code: u32| io::Error::from_raw_os_error(code as i32);
        for code in [
            ERROR_NOT_ENOUGH_MEMORY,
            ERROR_OUTOFMEMORY,
            ERROR_NO_SYSTEM_RESOURCES,
            ERROR_TOO_MANY_OPEN_FILES,
            ERROR_PIPE_BUSY,
            ERROR_ACCESS_DENIED,
        ] {
            assert_action(&os(code), AcceptAction::Backoff);
        }
        for code in [ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED] {
            assert_action(&os(code), AcceptAction::Retry);
        }
        assert_action(&os(ERROR_INVALID_HANDLE), AcceptAction::Stop);
    }

    #[test]
    fn the_backoff_doubles_up_to_its_cap_and_never_overflows() {
        let pacing = Pacing::DEFAULT;
        let millis = |failures| pacing.delay(failures).as_millis();
        assert_eq!(millis(0), 50, "no failure yet pauses for the base");
        assert_eq!(millis(1), 50);
        assert_eq!(millis(2), 100);
        assert_eq!(millis(3), 200);
        assert_eq!(millis(6), 1600);
        assert_eq!(millis(7), 2000, "the cap is ACCEPT_BACKOFF_MAX");
        assert_eq!(millis(40), 2000);
        assert_eq!(millis(u32::MAX), 2000);
    }

    #[test]
    fn a_repeated_failure_is_reported_once_then_at_most_every_interval() {
        let mut streak = Streak::new("accept failed");
        let start = Instant::now();
        let first = streak
            .failed(start, &"too many open files")
            .expect("the first failure is reported at once");
        assert!(first.contains("accept failed") && first.contains("too many open files"));
        for second in 1..100 {
            let at = start + Duration::from_millis(second * 10);
            assert_eq!(streak.failed(at, &"too many open files"), None, "no spam");
        }
        let later = streak
            .failed(start + REPORT_INTERVAL, &"too many open files")
            .expect("a long streak is reported again");
        assert!(later.contains("still failing"));
        assert!(later.contains("100 more failures"), "{later}");
        let cleared = streak.cleared().expect("a reported streak says it ended");
        assert!(
            cleared.contains("working again after 101 failures"),
            "{cleared}"
        );
        assert_eq!(streak.cleared(), None, "and only once");
    }

    #[test]
    fn a_streak_that_was_never_reported_ends_silently() {
        let mut streak = Streak::new("accept failed");
        assert_eq!(streak.cleared(), None);
    }

    /// A stderr that fails every write, as a hung-up terminal (EIO) or a pipe whose
    /// reader quit (EPIPE) does.
    struct BrokenStderr(io::ErrorKind);

    impl io::Write for BrokenStderr {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(self.0.into())
        }
    }

    #[test]
    fn a_report_to_a_broken_stderr_does_not_panic() {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::Other] {
            write_report(&mut BrokenStderr(kind), "single-instance listener: x");
        }
    }

    #[test]
    fn a_report_is_written_as_one_line() {
        let mut out = Vec::new();
        write_report(&mut out, "single-instance listener: x");
        assert_eq!(out, b"single-instance listener: x\n");
    }

    /// A served channel whose `accept` and thread start can be made to fail.
    struct Fixture {
        _home: tempfile::TempDir,
        dir: PathBuf,
        active: Arc<AtomicUsize>,
        requests: Receiver<ShowRequest>,
        lines: Arc<Mutex<Vec<String>>>,
        exit: Receiver<ListenerExit>,
    }

    impl Fixture {
        /// Serves a real channel, failing the first accepts with `failures` and
        /// the first thread starts `spawn_failures` times.
        fn start(failures: Vec<io::Error>, spawn_failures: usize) -> Self {
            let home = tempfile::tempdir().expect("home");
            let dir = home.path().join("data").join(IPC_DIR);
            std::fs::create_dir_all(dir.parent().expect("home dir")).expect("home dir");
            let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
                panic!("first acquire must be primary");
            };
            let listener = guard.take_listener().expect("listener bound");
            let super::super::ShowListener { listener, active } = listener;
            let lines = Arc::new(Mutex::new(Vec::new()));
            let (request_tx, requests) = channel();
            let (exit_tx, exit) = channel();
            let thread_active = Arc::clone(&active);
            let thread_lines = Arc::clone(&lines);
            std::thread::spawn(move || {
                // The guard must outlive the loop: dropping it unlinks the socket.
                let _guard = guard;
                let mut pending: VecDeque<io::Error> = failures.into();
                let mut failing_spawns = spawn_failures;
                let sink: Arc<dyn Fn(ShowRequest) + Send + Sync> = {
                    let request_tx = Mutex::new(request_tx);
                    Arc::new(move |request| {
                        let _ = request_tx.lock().unwrap().send(request);
                    })
                };
                let env = Env {
                    accept: || match pending.pop_front() {
                        Some(err) => Err(err),
                        None => listener.accept(),
                    },
                    spawn: |job: PeerJob| {
                        if failing_spawns > 0 {
                            failing_spawns -= 1;
                            drop(job);
                            return Err(io::Error::other("injected: no thread"));
                        }
                        spawn_peer_thread(job)
                    },
                    report: |line: &str| thread_lines.lock().unwrap().push(line.to_owned()),
                    pacing: Pacing {
                        base: Duration::from_millis(1),
                        cap: Duration::from_millis(4),
                    },
                };
                let _ = exit_tx.send(run(env, &thread_active, &sink));
            });
            Self {
                _home: home,
                dir,
                active,
                requests,
                lines,
                exit,
            }
        }

        fn lines(&self) -> Vec<String> {
            self.lines.lock().unwrap().clone()
        }
    }

    /// One real OS error per outcome, in this platform's numbering.
    #[cfg(unix)]
    mod os {
        use nix::errno::Errno;
        use std::io;

        fn error(errno: Errno) -> io::Error {
            io::Error::from_raw_os_error(errno as i32)
        }
        pub fn out_of_descriptors() -> io::Error {
            error(Errno::EMFILE)
        }
        pub fn out_of_memory() -> io::Error {
            error(Errno::ENOMEM)
        }
        pub fn peer_aborted() -> io::Error {
            error(Errno::ECONNABORTED)
        }
        pub fn unusable_handle() -> io::Error {
            error(Errno::EBADF)
        }
    }

    /// One real OS error per outcome, in this platform's numbering.
    #[cfg(windows)]
    mod os {
        use std::io;
        use windows_sys::Win32::Foundation::{
            ERROR_BROKEN_PIPE, ERROR_INVALID_HANDLE, ERROR_NOT_ENOUGH_MEMORY,
            ERROR_TOO_MANY_OPEN_FILES,
        };

        fn error(code: u32) -> io::Error {
            io::Error::from_raw_os_error(code as i32)
        }
        pub fn out_of_descriptors() -> io::Error {
            error(ERROR_TOO_MANY_OPEN_FILES)
        }
        pub fn out_of_memory() -> io::Error {
            error(ERROR_NOT_ENOUGH_MEMORY)
        }
        pub fn peer_aborted() -> io::Error {
            error(ERROR_BROKEN_PIPE)
        }
        pub fn unusable_handle() -> io::Error {
            error(ERROR_INVALID_HANDLE)
        }
    }

    #[test]
    fn a_run_of_resource_errors_pauses_and_the_listener_keeps_serving() {
        let mut failures: Vec<io::Error> = Vec::new();
        failures.extend((0..4).map(|_| os::out_of_descriptors()));
        failures.push(os::peer_aborted());
        failures.extend((0..3).map(|_| os::out_of_memory()));
        failures.extend((0..3).map(|_| os::out_of_descriptors()));
        let served = Fixture::start(failures, 0);

        request_show(&served.dir, "9.9.9").expect("a launch after the errors is served");
        let request = served
            .requests
            .recv_timeout(Duration::from_secs(5))
            .expect("the request reaches the app");
        assert_eq!(request, ShowRequest::show("9.9.9"));
        assert!(
            served.exit.try_recv().is_err(),
            "the loop must still be serving"
        );
        // Ten failures that back off, one that only retries: two lines, not eleven.
        let lines = served.lines();
        assert_eq!(lines.len(), 2, "rate-limited: {lines:?}");
        assert!(lines[0].contains("accept failed"), "{lines:?}");
        assert!(
            lines[1].contains("working again after 10 failures"),
            "{lines:?}"
        );
    }

    #[test]
    fn an_unusable_listening_handle_ends_the_loop_and_says_why() {
        let unusable = os::unusable_handle();
        let text = unusable.to_string();
        let served = Fixture::start(vec![os::out_of_memory(), unusable], 0);
        let exit = served
            .exit
            .recv_timeout(Duration::from_secs(5))
            .expect("an unusable handle ends the loop");
        assert_eq!(exit.reason(), text);
        let lines = served.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("accept failed"), "{lines:?}");
        assert!(
            lines[1].contains("stopped") && lines[1].contains(&text),
            "{lines:?}"
        );
        assert!(lines[1].contains("LTH-8703"), "{lines:?}");
    }

    #[test]
    fn a_peer_whose_thread_cannot_start_is_told_busy_not_dropped() {
        let served = Fixture::start(Vec::new(), 1);
        let channel = Channel::for_home(&served.dir).expect("channel");
        let stream = connect_stream(&channel).expect("connect");
        let reply = read_bounded(&stream, Duration::from_secs(5));
        assert_eq!(
            reply.as_deref(),
            Some(&b"busy\n"[..]),
            "a failed thread start must still answer"
        );
        assert_eq!(
            served.active.load(Ordering::SeqCst),
            0,
            "the failed start must not leak a peer slot"
        );
        drop(stream);

        // The next peer is served normally, and the streak ends with one line.
        request_show(&served.dir, "9.9.9").expect("the next launch is served");
        assert_eq!(
            served
                .requests
                .recv_timeout(Duration::from_secs(5))
                .expect("the request reaches the app"),
            ShowRequest::show("9.9.9")
        );
        let lines = served.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("told busy"), "{lines:?}");
        assert!(
            lines[1].contains("working again after 1 failure ("),
            "{lines:?}"
        );
    }
}
