//! The per-data-home guard: an OS-held lock plus a one-message local channel.
//!
//! `acquire_app_guard` runs once per GUI start, before any window or service is
//! built. It either makes this process the single app for the data home, or
//! tells the caller another app already owns it.
//!
//! The lock is `std::fs::File::try_lock` (`flock` on Unix, `LockFileEx` on
//! Windows), which the kernel releases on exit or crash — there is no PID file
//! and no stale-state cleanup that could race. It lives at `<home>/ipc/app.lock`,
//! on the data home itself, so the guard is keyed on the home alone: a different
//! `$XDG_RUNTIME_DIR`, a trailing slash or a symlink all reach the same lock.
//!
//! The channel is `interprocess`'s synchronous local socket: a Unix-domain
//! socket on Unix and a named pipe on Windows, one API, no async runtime. On
//! Linux it is an abstract socket keyed on the canonical home, so its address is
//! never too long for `sun_path` and the kernel drops it on crash; elsewhere it
//! is `<home>/ipc/app.sock`. Reads and writes are bounded by a non-blocking poll,
//! not `set_recv_timeout`, because Windows named pipes report that call as
//! unsupported (and `flush()` waits for the reader).

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use interprocess::ConnectWaitMode;
use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::{ConnectOptions, Listener, ListenerOptions, Name, Stream};

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
use interprocess::local_socket::GenericFilePath;

use super::LOCK_FILE;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
use super::SOCKET_FILE;
use super::error::SingleInstanceError;
use super::policy;
use super::protocol::{
    MAX_MESSAGE_BYTES, POLL_INTERVAL, RECEIVE_TIMEOUT, SEND_TIMEOUT, SHOW_REQUEST_TIMEOUT,
    ShowRequest,
};
use crate::paths::DblPaths;

/// How long a restart relaunch waits for its exiting parent to release the lock.
pub const RESTART_WAIT: Duration = Duration::from_secs(10);
/// Poll interval while a restart relaunch waits for the lock.
pub const RESTART_POLL: Duration = Duration::from_millis(50);
/// How long the listener pauses after a transient accept error before retrying.
///
/// A permanently failing accept (for example the socket file removed underneath
/// us) must not spin the CPU; a short pause keeps the loop cheap and still lets a
/// real client through promptly.
pub const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// Result of trying to own a data home.
#[derive(Debug)]
pub enum AppGuardOutcome {
    /// This process owns the data home and may start the GUI.
    Primary(AppGuard),
    /// Another app owns the data home. `restart` is true when this was a restart
    /// relaunch that waited out its parent and still found an owner.
    AlreadyRunning {
        /// Whether this launch was the post-update restart relaunch.
        restart: bool,
    },
}

/// The proof that this process is the single app for a data home.
///
/// It holds the lock file for the process lifetime. `listener` is `Some` only
/// when the local channel bound successfully; `warnings` records a degraded start
/// (a lock or channel that could not be created) so the caller can log it and
/// still let the user in.
#[derive(Debug)]
pub struct AppGuard {
    _lock: Option<File>,
    listener: Option<ShowListener>,
    socket_path: Option<PathBuf>,
    warnings: Vec<SingleInstanceError>,
}

impl AppGuard {
    /// A guard that could not hold the lock, so it binds nothing: the app runs
    /// unguarded and the caller logs the reason.
    fn unguarded(error: SingleInstanceError) -> Self {
        Self {
            _lock: None,
            listener: None,
            socket_path: None,
            warnings: vec![error],
        }
    }

    /// Takes the "show" listener so the GUI can move it onto its own thread.
    /// `None` when the channel could not be created (a degraded start).
    pub fn take_listener(&mut self) -> Option<ShowListener> {
        self.listener.take()
    }

    /// Degradations that happened while acquiring the guard, so the caller can
    /// log them. Empty on a healthy start.
    pub fn warnings(&self) -> &[SingleInstanceError] {
        &self.warnings
    }

    /// Whether this process actually holds the app lock.
    pub fn is_locked(&self) -> bool {
        self._lock.is_some()
    }
}

impl Drop for AppGuard {
    fn drop(&mut self) {
        // Remove the socket only while the lock is held, which is the rule for
        // cleaning leftover state: a process without the lock must never unlink
        // another app's socket.
        if self._lock.is_some()
            && let Some(path) = &self.socket_path
        {
            let _ = std::fs::remove_file(path);
        }
        // `_lock` releases itself; the listener closes with the process.
    }
}

/// One turn of the listener loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptOutcome {
    /// A peer was served; `Some` names a valid request, `None` an ignored one.
    Served(Option<ShowRequest>),
    /// A transient accept error (no client waiting, an interrupted call): keep
    /// serving.
    Transient,
}

/// A bound local channel that answers one message at a time.
#[derive(Debug)]
pub struct ShowListener {
    listener: Listener,
}

impl ShowListener {
    /// Answers the next peer.
    ///
    /// `Served(Some(req))` is a valid request; `Served(None)` is a peer that sent
    /// nothing or an invalid line (also answered, so it never hangs);
    /// `Transient` means no client is ready or the call was interrupted, and the
    /// caller should keep serving; `Err` means the channel itself is gone.
    ///
    /// A bad peer never ends the listener: only a non-transient `accept` error
    /// does.
    pub fn accept_request(&self) -> std::io::Result<AcceptOutcome> {
        let stream = match self.listener.accept() {
            Ok(stream) => stream,
            Err(err) if is_transient_accept(&err) => return Ok(AcceptOutcome::Transient),
            Err(err) => return Err(err),
        };
        // Bound both directions with a raw poll, never `set_recv_timeout`, which
        // Windows named pipes report as unsupported.
        let request = read_line_bounded(&stream, RECEIVE_TIMEOUT)
            .and_then(|bytes| ShowRequest::decode(&bytes));
        // Always answer, so the sender's bounded read never hangs on a bad peer.
        write_bounded(&stream, b"ok\n", SEND_TIMEOUT);
        Ok(AcceptOutcome::Served(request))
    }
}

/// Whether an `accept` error means "try again" rather than "the channel is dead".
fn is_transient_accept(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
    )
}

/// Tries to become the single app for the data home behind `paths`.
///
/// `restart` marks a post-update relaunch: when the lock is held it waits,
/// bounded, for the exiting parent instead of handing off immediately.
pub fn acquire_app_guard(paths: &DblPaths, restart: bool) -> AppGuardOutcome {
    acquire_app_guard_at(&policy::ipc_dir(paths), restart)
}

/// The IPC-directory-explicit form of [`acquire_app_guard`].
///
/// Split out so tests exercise the real lock and channel against a temp
/// directory without depending on the environment.
pub fn acquire_app_guard_at(ipc_dir: &Path, restart: bool) -> AppGuardOutcome {
    if let Err(err) = ensure_private_dir(ipc_dir) {
        return AppGuardOutcome::Primary(AppGuard::unguarded(err));
    }

    let lock_path = ipc_dir.join(LOCK_FILE);
    let lock = match open_lock(&lock_path) {
        Ok(file) => file,
        Err(err) => return AppGuardOutcome::Primary(AppGuard::unguarded(err)),
    };

    match try_lock(&lock, restart) {
        LockAttempt::Held => {}
        LockAttempt::HeldByOther => return AppGuardOutcome::AlreadyRunning { restart },
        LockAttempt::Unsupported(err) => return AppGuardOutcome::Primary(AppGuard::unguarded(err)),
    }

    // We hold the lock: a leftover socket from a crash is ours to clean. The
    // guard keeps the real socket path so a successful Unix file-system bind can
    // remove it on drop; an abstract socket or pipe reports no path.
    let channel = ChannelName::for_home(ipc_dir);
    match bind_listener(&channel) {
        Ok(listener) => AppGuardOutcome::Primary(AppGuard {
            _lock: Some(lock),
            listener: Some(ShowListener { listener }),
            socket_path: channel.filesystem_path().map(Path::to_path_buf),
            warnings: Vec::new(),
        }),
        Err(err) => AppGuardOutcome::Primary(AppGuard {
            _lock: Some(lock),
            listener: None,
            socket_path: None,
            warnings: vec![err],
        }),
    }
}

/// Asks the app that owns the data home to show its window.
///
/// Connects, sends `show <version>`, and waits a short bound for the `ok` reply.
/// Connection is retried until [`SHOW_REQUEST_TIMEOUT`] elapses, because a racing
/// launch can catch the winner in the moment between taking the lock and binding
/// the channel. Returns [`SingleInstanceError::NoAnswer`] when nobody answers
/// within the bound.
pub fn request_show(ipc_dir: &Path, version: &str) -> Result<(), SingleInstanceError> {
    send_request(ipc_dir, &ShowRequest::show(version))
}

/// Asks the app that owns the data home to run its autostart pass, quietly.
pub fn request_autostart(ipc_dir: &Path, version: &str) -> Result<(), SingleInstanceError> {
    send_request(ipc_dir, &ShowRequest::autostart(version))
}

fn send_request(ipc_dir: &Path, request: &ShowRequest) -> Result<(), SingleInstanceError> {
    let channel = ChannelName::for_home(ipc_dir);
    let deadline = Instant::now() + SHOW_REQUEST_TIMEOUT;
    let no_answer = || SingleInstanceError::NoAnswer {
        waited_ms: SHOW_REQUEST_TIMEOUT.as_millis() as u64,
    };

    // Retry the connect until the deadline: the winner may hold the lock a few
    // milliseconds before its channel is bound.
    let stream = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let options = ConnectOptions::new()
            .name(channel.to_name()?)
            .wait_mode(ConnectWaitMode::Timeout(remaining));
        match options.connect_sync() {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            Err(_) => return Err(no_answer()),
        }
    };
    // Bounded in both directions with a raw poll; the socket timeouts are not
    // honoured on every platform.
    write_bounded(&stream, &request.encode(), SEND_TIMEOUT);
    match read_line_bounded(&stream, SHOW_REQUEST_TIMEOUT) {
        Some(bytes) if bytes.starts_with(b"ok") => Ok(()),
        _ => Err(no_answer()),
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), SingleInstanceError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|source| SingleInstanceError::LockFailed {
            reason: format!("could not create the IPC directory: {source}"),
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Tighten a directory that an earlier version created more loosely.
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_lock(path: &Path) -> Result<File, SingleInstanceError> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|source| SingleInstanceError::LockFailed {
            reason: format!("could not open the app lock file: {source}"),
        })
}

/// The result of trying the OS lock once (or, on a restart, bounded).
#[derive(Debug)]
enum LockAttempt {
    /// The lock is now held by this process.
    Held,
    /// Another live process holds the lock.
    HeldByOther,
    /// The OS/FS cannot take a lock on this file at all.
    Unsupported(SingleInstanceError),
}

/// Tries the OS lock; on a restart relaunch it retries, bounded, while the
/// parent exits.
///
/// A lock the OS/FS cannot take (`TryLockError::Error`) is *not* treated as
/// success: the process starts unguarded with a warning and leaves any existing
/// socket alone. Treating it as success would unlink another app's socket without
/// holding the lock and would let two apps run silently.
fn try_lock(file: &File, restart: bool) -> LockAttempt {
    match file.try_lock() {
        Ok(()) => return LockAttempt::Held,
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(err)) => return unsupported(err),
    }
    if !restart {
        return LockAttempt::HeldByOther;
    }
    let deadline = Instant::now() + RESTART_WAIT;
    while Instant::now() < deadline {
        std::thread::sleep(RESTART_POLL);
        match file.try_lock() {
            Ok(()) => return LockAttempt::Held,
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(err)) => return unsupported(err),
        }
    }
    LockAttempt::HeldByOther
}

fn unsupported(err: std::io::Error) -> LockAttempt {
    LockAttempt::Unsupported(SingleInstanceError::LockFailed {
        reason: format!("the OS could not lock the app lock file: {err}"),
    })
}

// --- platform channel ------------------------------------------------------

/// The per-home channel address, owning its storage so a borrowed [`Name`] can
/// be produced for the duration of one bind/connect.
enum ChannelName {
    /// Linux: an abstract-namespace socket keyed on the canonical home. Its
    /// address is short regardless of the home path, and the kernel drops it when
    /// the last socket closes, including after `kill -9`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Abstract(String),
    /// Other Unices: a file-system socket at `<ipc>/app.sock`.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    Path(PathBuf),
    /// Windows: a named pipe whose name is derived from the home key.
    #[cfg(windows)]
    Pipe(String),
    /// A platform with no local transport.
    #[cfg(not(any(unix, windows)))]
    None,
}

impl ChannelName {
    /// Resolves the channel for `ipc_dir`. Its parent is the data home whose
    /// canonical spelling keys the abstract socket / pipe name.
    fn for_home(ipc_dir: &Path) -> Self {
        let _ = ipc_dir;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let home = ipc_dir.parent().unwrap_or(ipc_dir);
            Self::Abstract(policy::abstract_name_from_key(&policy::home_key(home)))
        }
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        {
            Self::Path(ipc_dir.join(SOCKET_FILE))
        }
        #[cfg(windows)]
        {
            // Derive the key from the home directory itself so the name does not
            // depend on how `DBLOCAL_HOME` was spelled (case or trailing slash).
            let home = ipc_dir.parent().unwrap_or(ipc_dir);
            Self::Pipe(format!("{}-{}", super::PIPE_PREFIX, policy::home_key(home)))
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self::None
        }
    }

    fn to_name(&self) -> Result<Name<'_>, SingleInstanceError> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Self::Abstract(name) => {
                use interprocess::local_socket::ToNsName;
                use interprocess::os::unix::local_socket::AbstractNsUdSocket;
                name.as_str()
                    .to_ns_name::<AbstractNsUdSocket>()
                    .map_err(|source| SingleInstanceError::SocketFailed {
                        reason: format!("could not map the abstract socket name: {source}"),
                    })
            }
            #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
            Self::Path(path) => path
                .as_path()
                .to_fs_name::<GenericFilePath>()
                .map_err(|source| SingleInstanceError::SocketFailed {
                    reason: format!("could not map the socket path: {source}"),
                }),
            #[cfg(windows)]
            Self::Pipe(name) => {
                use interprocess::local_socket::GenericNamespaced;
                use interprocess::local_socket::ToNsName;
                name.as_str()
                    .to_ns_name::<GenericNamespaced>()
                    .map_err(|source| SingleInstanceError::SocketFailed {
                        reason: format!("could not map the pipe name: {source}"),
                    })
            }
            #[cfg(not(any(unix, windows)))]
            Self::None => Err(SingleInstanceError::SocketFailed {
                reason: "no local socket transport on this platform".to_owned(),
            }),
        }
    }

    /// The file-system socket to unlink before binding / on release, if any.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    fn filesystem_path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path.as_path()),
            _ => None,
        }
    }

    /// Linux abstract sockets, Windows pipes and unsupported hosts are not files.
    #[cfg(not(all(unix, not(any(target_os = "linux", target_os = "android")))))]
    fn filesystem_path(&self) -> Option<&Path> {
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_listener(channel: &ChannelName) -> Result<Listener, SingleInstanceError> {
    // An abstract socket leaves no file behind: the kernel drops the name when
    // the last socket closes, including after a `kill -9`. That removes the
    // stale-socket problem entirely on Linux.
    ListenerOptions::new()
        .name(channel.to_name()?)
        .create_sync()
        .map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not bind the single-instance socket: {source}"),
        })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn bind_listener(channel: &ChannelName) -> Result<Listener, SingleInstanceError> {
    // Stale file from a crash: we hold the lock, so removing it is safe.
    if let Some(path) = channel.filesystem_path() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(%err, "could not remove a stale single-instance socket");
            }
        }
    }
    let options = ListenerOptions::new().name(channel.to_name()?);
    let options = {
        use interprocess::os::unix::local_socket::ListenerOptionsExt as _;
        options.mode(0o600)
    };
    options
        .create_sync()
        .map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not bind the single-instance socket: {source}"),
        })
}

#[cfg(windows)]
fn bind_listener(channel: &ChannelName) -> Result<Listener, SingleInstanceError> {
    use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;

    let mut options = ListenerOptions::new().name(channel.to_name()?);
    // `D:P(A;;GA;;;OW)` grants full access to the pipe's owner only: a protected
    // DACL with one ACE for OWNER RIGHTS, so no other local user can connect.
    // Building the descriptor is best-effort; on failure we keep the system
    // default DACL (the user plus SYSTEM) instead of failing to start.
    if let Ok(sddl) = widestring::U16CString::from_str("D:P(A;;GA;;;OW)")
        && let Ok(descriptor) = SecurityDescriptor::deserialize(sddl.as_ucstr())
    {
        options = options.security_descriptor(descriptor);
    } else {
        tracing::warn!("could not build the current-user pipe DACL; using the default descriptor");
    }
    options
        .create_sync()
        .map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not create the single-instance pipe: {source}"),
        })
}

#[cfg(not(any(unix, windows)))]
fn bind_listener(_channel: &ChannelName) -> Result<Listener, SingleInstanceError> {
    Err(SingleInstanceError::SocketFailed {
        reason: "no local socket transport on this platform".to_owned(),
    })
}

// --- bounded, platform-independent I/O -------------------------------------

/// A stream whose non-blocking mode can be toggled. Implemented for the
/// interprocess stream (both platforms) and, in tests, for a std Unix socket.
pub trait Pollable {
    /// Sets non-blocking mode.
    fn set_nonblocking_pollable(&self, nonblocking: bool) -> std::io::Result<()>;
}

impl Pollable for Stream {
    fn set_nonblocking_pollable(&self, nonblocking: bool) -> std::io::Result<()> {
        interprocess::local_socket::traits::Stream::set_nonblocking(self, nonblocking)
    }
}

/// Reads up to a newline, at most [`MAX_MESSAGE_BYTES`], within `timeout`.
///
/// Implemented with a non-blocking poll so it works identically on a Unix socket
/// and a Windows pipe, where `set_recv_timeout` is unsupported. `None` means no
/// complete line arrived in time or the peer closed early.
pub fn read_line_bounded<S>(stream: &S, timeout: Duration) -> Option<Vec<u8>>
where
    S: Pollable,
    for<'a> &'a S: Read,
{
    let deadline = Instant::now() + timeout;
    let _ = stream.set_nonblocking_pollable(true);
    let mut buffer = Vec::with_capacity(MAX_MESSAGE_BYTES);
    let mut byte = [0u8; 1];
    'outer: while buffer.len() < MAX_MESSAGE_BYTES {
        let mut read = stream;
        match read.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buffer.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) if is_retry(&err) => {
                if Instant::now() >= deadline {
                    break 'outer;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }
    let _ = stream.set_nonblocking_pollable(false);
    if buffer.is_empty() {
        None
    } else {
        Some(buffer)
    }
}

/// Writes all of `data`, within `timeout`; a peer that never reads is abandoned.
pub fn write_bounded<S>(stream: &S, data: &[u8], timeout: Duration)
where
    S: Pollable,
    for<'a> &'a S: Write,
{
    let deadline = Instant::now() + timeout;
    let _ = stream.set_nonblocking_pollable(true);
    let mut written = 0;
    while written < data.len() {
        let mut sink = stream;
        match sink.write(&data[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(err) if is_retry(&err) && Instant::now() < deadline => {
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }
    let _ = stream.set_nonblocking_pollable(false);
}

fn is_retry(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}
