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
//! The channel is `interprocess`'s synchronous local socket: a file-system
//! Unix-domain socket on Unix and a named pipe on Windows, one API, no async
//! runtime.
//!
//! # Why the channel is not an abstract socket
//!
//! An earlier revision used a Linux abstract-namespace socket because its
//! address is short. Abstract sockets have no permissions: any local user (and a
//! container sharing the network namespace) can connect or bind the same name.
//! The channel is now a real `0600` file inside the `0700` `<home>/ipc` on every
//! Unix, so only this user can reach it. When the home is too long for
//! `sun_path`, Linux still binds and connects through
//! `/proc/self/fd/<ipc dir fd>/app.sock`, which stays short; elsewhere the app
//! starts unguarded with a warning.
//!
//! # Why the I/O is thread-based, not a non-blocking poll
//!
//! Windows named pipes in `PIPE_NOWAIT` mode report "no data yet" as
//! `ERROR_NO_DATA`, which Rust maps to `BrokenPipe` and interprocess turns into
//! a clean end of stream: a bounded poll would read an arriving request as EOF
//! and drop it. Instead the server accepts on one thread and reads each
//! connection on its own thread (capped, so a silent peer cannot block the next
//! one), and the client does the whole connect, send and receive on a helper
//! thread while the caller waits with a deadline.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::{ConnectOptions, Listener, ListenerOptions, Stream};

use super::LOCK_FILE;
#[cfg(unix)]
use super::SOCKET_FILE;
use super::error::SingleInstanceError;
#[cfg(windows)]
use super::owner;
use super::policy;
use super::protocol::{
    MAX_MESSAGE_BYTES, POLL_INTERVAL, RECEIVE_TIMEOUT, SHOW_REQUEST_TIMEOUT, ShowRequest,
};
use crate::paths::DblPaths;

/// How long a restart relaunch waits for its exiting parent to release the lock.
pub const RESTART_WAIT: Duration = Duration::from_secs(10);
/// Poll interval while a restart relaunch waits for the lock.
pub const RESTART_POLL: Duration = Duration::from_millis(50);
/// How long the listener pauses after a transient accept error before retrying.
///
/// A permanently failing accept (for example a socket file removed underneath
/// us) must not spin the CPU; a short pause keeps the loop cheap and still lets a
/// real client through promptly.
pub const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);
/// Most connections served at once.
///
/// Each peer is read on its own thread, because a blocking read is the only
/// portable bound on Windows. A peer that connects and never sends would
/// otherwise pin one thread for the process lifetime; this cap keeps the count
/// small and turns an overload into a `busy` answer rather than an ever-growing
/// thread set. Only this user can reach the channel.
pub const MAX_CONCURRENT_PEERS: usize = 8;
/// Extra time the client's caller waits beyond the request bound, so the helper
/// thread's own verdict usually arrives first.
pub const CLIENT_SLACK: Duration = Duration::from_millis(500);
/// Bytes of headroom under `sun_path` (108 on Linux, 104 elsewhere).
///
/// The address must also carry a terminating NUL, so staying clearly below the
/// limit is correct on every Unix.
pub const SUN_PATH_HEADROOM: usize = 100;

/// Result of trying to own a data home.
#[derive(Debug)]
pub enum AppGuardOutcome {
    /// This process owns the data home and may start the GUI.
    Primary(Box<AppGuard>),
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
/// when the local channel bound successfully; `release_path` is the file removed
/// with the guard (see `Channel::release_path`); `warnings` records a degraded start
/// (a lock or channel that could not be created) so the caller can log it and
/// still let the user in.
#[derive(Debug)]
pub struct AppGuard {
    _lock: Option<File>,
    listener: Option<ShowListener>,
    release_path: Option<PathBuf>,
    warnings: Vec<SingleInstanceError>,
}

impl AppGuard {
    /// A guard that could not hold the lock, so it binds nothing: the app runs
    /// unguarded and the caller logs the reason.
    fn unguarded(error: SingleInstanceError) -> Self {
        Self {
            _lock: None,
            listener: None,
            release_path: None,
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
        // Remove it only while the lock is held, which is the rule for cleaning
        // leftover state: a process without the lock must never remove another
        // app's socket or record.
        if self._lock.is_some()
            && let Some(path) = &self.release_path
        {
            let _ = std::fs::remove_file(path);
        }
        // `_lock` releases itself; the listener closes with the process.
    }
}

/// A bound local channel that serves one message per connection.
#[derive(Debug)]
pub struct ShowListener {
    listener: Listener,
    active: Arc<AtomicUsize>,
}

impl ShowListener {
    /// Serves the channel until it is gone, calling `on_request` for every
    /// decoded message.
    ///
    /// Accepting happens on this thread; the read, decode and reply of each
    /// connection happen on a short-lived thread, so a peer that connects and
    /// never sends (or never reads its reply) cannot block the next launch. At
    /// most [`MAX_CONCURRENT_PEERS`] such threads exist; an extra connection is
    /// answered `busy` and dropped.
    ///
    /// A bad peer is answered (`ok`) and skipped; a transient accept error only
    /// pauses. The loop ends when the channel itself is gone, which happens when
    /// the process (and so the guard) exits.
    pub fn serve_forever<F>(self, on_request: F)
    where
        F: Fn(ShowRequest) + Send + Sync + 'static,
    {
        let sink: Arc<dyn Fn(ShowRequest) + Send + Sync> = Arc::new(on_request);
        loop {
            let stream = match self.listener.accept() {
                Ok(stream) => stream,
                Err(err) if is_transient_accept(&err) => {
                    std::thread::sleep(ACCEPT_BACKOFF);
                    continue;
                }
                Err(err) => {
                    tracing::warn!("single-instance listener stopped: {err}");
                    return;
                }
            };
            if self.active.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_PEERS {
                self.active.fetch_sub(1, Ordering::SeqCst);
                write_reply(&stream, b"busy\n");
                continue;
            }
            let sink = Arc::clone(&sink);
            let active = Arc::clone(&self.active);
            let spawned = std::thread::Builder::new()
                .name("dblocal-show-peer".to_owned())
                .spawn(move || {
                    let request = read_bounded(&stream, RECEIVE_TIMEOUT)
                        .and_then(|bytes| ShowRequest::decode(&bytes));
                    // Always answer, so the sender's bounded wait never hangs on
                    // a bad peer.
                    write_reply(&stream, b"ok\n");
                    active.fetch_sub(1, Ordering::SeqCst);
                    if let Some(request) = request {
                        sink(request);
                    }
                });
            if spawned.is_err() {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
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
        return AppGuardOutcome::Primary(Box::new(AppGuard::unguarded(err)));
    }

    let lock_path = ipc_dir.join(LOCK_FILE);
    let lock = match open_lock(&lock_path) {
        Ok(file) => file,
        Err(err) => return AppGuardOutcome::Primary(Box::new(AppGuard::unguarded(err))),
    };

    match try_lock(&lock, restart) {
        LockAttempt::Held => {}
        LockAttempt::HeldByOther => return AppGuardOutcome::AlreadyRunning { restart },
        LockAttempt::Unsupported(err) => {
            return AppGuardOutcome::Primary(Box::new(AppGuard::unguarded(err)));
        }
    }

    // We hold the lock: leftovers of a crashed owner are ours to clean.
    let channel = match Channel::for_home(ipc_dir) {
        Ok(channel) => channel,
        Err(err) => {
            return AppGuardOutcome::Primary(Box::new(AppGuard {
                _lock: Some(lock),
                listener: None,
                release_path: None,
                warnings: vec![err],
            }));
        }
    };
    channel.clear_leftovers();
    let release_path = channel.release_path().map(Path::to_path_buf);
    match bind_listener(&channel) {
        Ok(listener) => AppGuardOutcome::Primary(Box::new(AppGuard {
            _lock: Some(lock),
            listener: Some(ShowListener {
                listener,
                active: Arc::new(AtomicUsize::new(0)),
            }),
            release_path,
            warnings: channel.announce().err().into_iter().collect(),
        })),
        Err(err) => AppGuardOutcome::Primary(Box::new(AppGuard {
            _lock: Some(lock),
            listener: None,
            release_path: None,
            warnings: vec![err],
        })),
    }
}

/// Asks the app that owns the data home to show its window.
///
/// Connects, sends `show <version>`, and waits a short bound for the `ok` reply.
/// The whole exchange runs on a helper thread so a connect that blocks (a
/// saturated Windows pipe, a frozen owner) still returns within the bound.
/// Returns [`SingleInstanceError::NoAnswer`] when nobody answers in time.
pub fn request_show(ipc_dir: &Path, version: &str) -> Result<(), SingleInstanceError> {
    send_request(ipc_dir, ShowRequest::show(version))
}

/// Asks the app that owns the data home to run its autostart pass, quietly.
pub fn request_autostart(ipc_dir: &Path, version: &str) -> Result<(), SingleInstanceError> {
    send_request(ipc_dir, ShowRequest::autostart(version))
}

fn send_request(ipc_dir: &Path, request: ShowRequest) -> Result<(), SingleInstanceError> {
    let channel = Channel::for_home(ipc_dir)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("dblocal-show-client".to_owned())
        .spawn(move || {
            let _ = tx.send(deliver(&channel, &request));
        });
    if spawned.is_err() {
        return Err(no_answer());
    }
    // The helper thread applies the request bound itself; this outer wait only
    // protects against a connect or write that never returns.
    match rx.recv_timeout(SHOW_REQUEST_TIMEOUT + CLIENT_SLACK) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err @ SingleInstanceError::NoAnswer { .. })) => Err(err),
        Ok(Err(_)) => Err(no_answer()),
        Err(_) => Err(no_answer()),
    }
}

/// Connects, sends one request and reads the reply, retrying the connect until
/// the bound because the winner may hold the lock before its channel is ready.
/// Nothing is sent to a channel the owner does not serve.
fn deliver(channel: &Channel, request: &ShowRequest) -> Result<(), SingleInstanceError> {
    let deadline = Instant::now() + SHOW_REQUEST_TIMEOUT;
    let stream = loop {
        match connect_stream(channel) {
            Ok(stream) if channel.served_by_owner(&stream) => break stream,
            _ if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            _ => return Err(no_answer()),
        }
    };
    let mut writer = &stream;
    writer
        .write_all(&request.encode())
        .and_then(|()| writer.flush())
        .map_err(|_| no_answer())?;
    // Wait for the reply within the same bound the `DBL-8703` message names, so a
    // frozen owner that accepts the connection and never answers is reported as
    // 3000 ms after 3000 ms, not 2 s (the server's request-read timeout).
    match read_bounded(&stream, SHOW_REQUEST_TIMEOUT) {
        Some(bytes) if bytes.starts_with(b"ok") => Ok(()),
        _ => Err(no_answer()),
    }
}

fn no_answer() -> SingleInstanceError {
    SingleInstanceError::NoAnswer {
        waited_ms: SHOW_REQUEST_TIMEOUT.as_millis() as u64,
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
        // The directory must be this user's only. A chmod that fails (for
        // example a directory owned by someone else) is a degraded start, never
        // something to ignore: a shared directory would expose the channel.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |source| SingleInstanceError::LockFailed {
                reason: format!("could not make the IPC directory private: {source}"),
            },
        )?;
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

/// The per-home channel address.
pub(super) struct Channel {
    /// Unix: a `0600` file-system socket at `<ipc>/app.sock`.
    #[cfg(unix)]
    target: SocketTarget,
    /// Windows: a named pipe whose name is derived from the home key.
    #[cfg(windows)]
    pipe: String,
    /// Windows: where the owner records the process that serves the pipe.
    #[cfg(windows)]
    record: PathBuf,
}

impl Channel {
    /// Resolves the channel for `ipc_dir`; its parent is the data home.
    pub(super) fn for_home(ipc_dir: &Path) -> Result<Self, SingleInstanceError> {
        #[cfg(unix)]
        {
            Ok(Self {
                target: SocketTarget::for_ipc_dir(ipc_dir)?,
            })
        }
        #[cfg(windows)]
        {
            let home = ipc_dir.parent().unwrap_or(ipc_dir);
            Ok(Self {
                pipe: format!("{}-{}", super::PIPE_PREFIX, policy::home_key(home)),
                record: owner::record_path(ipc_dir),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = ipc_dir;
            Err(SingleInstanceError::SocketFailed {
                reason: "no local socket transport on this platform".to_owned(),
            })
        }
    }

    /// Removes what a crashed owner left behind, before binding. Unix has
    /// nothing to do here: `bind_listener` replaces a stale socket itself.
    fn clear_leftovers(&self) {
        #[cfg(windows)]
        if let Err(err) = owner::clear(&self.record) {
            tracing::warn!(%err, "could not remove a stale single-instance owner record");
        }
    }

    /// Tells later launches who serves the bound channel. Only Windows has to.
    fn announce(&self) -> Result<(), SingleInstanceError> {
        #[cfg(windows)]
        owner::write(&self.record).map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not record the channel owner: {source}"),
        })?;
        Ok(())
    }

    /// Whether `stream` reaches the app that owns the data home. A Unix socket
    /// is a file only this user can create; a Windows pipe name is not.
    fn served_by_owner(&self, stream: &Stream) -> bool {
        #[cfg(windows)]
        {
            owner::serves(&self.record, stream)
        }
        #[cfg(not(windows))]
        {
            let _ = stream;
            true
        }
    }

    /// The file to remove on release: the Unix socket or the Windows record.
    fn release_path(&self) -> Option<&Path> {
        #[cfg(unix)]
        {
            Some(self.target.real.as_path())
        }
        #[cfg(windows)]
        {
            Some(self.record.as_path())
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }
}

/// Where a Unix socket is bound and how it is named.
///
/// `real` is the true `<ipc>/app.sock` path, used for cleanup. `bind` is the
/// path actually used for bind/connect: normally the same, but for a data home
/// too long for `sun_path` it is `/proc/self/fd/<dir>/app.sock` with the ipc
/// directory held open, so the alias stays short while naming the same socket.
#[cfg(unix)]
#[derive(Debug)]
pub(super) struct SocketTarget {
    real: PathBuf,
    bind: PathBuf,
    _dir: Option<File>,
}

#[cfg(unix)]
impl SocketTarget {
    fn for_ipc_dir(ipc_dir: &Path) -> Result<Self, SingleInstanceError> {
        let real = ipc_dir.join(SOCKET_FILE);
        if fits_sun_path(&real) {
            return Ok(Self {
                bind: real.clone(),
                real,
                _dir: None,
            });
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let dir = File::open(ipc_dir).map_err(|source| SingleInstanceError::SocketFailed {
                reason: format!("could not open the IPC directory for a long home: {source}"),
            })?;
            let bind = PathBuf::from(format!(
                "/proc/self/fd/{}/{SOCKET_FILE}",
                std::os::fd::AsRawFd::as_raw_fd(&dir)
            ));
            if fits_sun_path(&bind) {
                return Ok(Self {
                    bind,
                    real,
                    _dir: Some(dir),
                });
            }
        }
        Err(SingleInstanceError::SocketFailed {
            reason: "the data home path is too long for a Unix socket".to_owned(),
        })
    }
}

/// Whether `path` leaves room for the terminating NUL inside `sun_path`.
#[cfg(unix)]
fn fits_sun_path(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    path.as_os_str().as_bytes().len() <= SUN_PATH_HEADROOM
}

#[cfg(unix)]
fn bind_listener(channel: &Channel) -> Result<Listener, SingleInstanceError> {
    use interprocess::local_socket::GenericFilePath;
    use interprocess::local_socket::ToFsName as _;

    let target = &channel.target;
    // Stale file from a crash: we hold the lock, so removing it is safe.
    match std::fs::remove_file(&target.real) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(%err, "could not remove a stale single-instance socket");
        }
    }
    let name = target
        .bind
        .as_path()
        .to_fs_name::<GenericFilePath>()
        .map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not map the socket path: {source}"),
        })?;
    let options = ListenerOptions::new().name(name);
    // `mode` is honoured on Linux; elsewhere it reports `Unsupported`, so the
    // file is tightened right after bind instead (the directory is already 0700).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let options = {
        use interprocess::os::unix::local_socket::ListenerOptionsExt as _;
        options.mode(0o600)
    };
    let listener = options
        .create_sync()
        .map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not bind the single-instance socket: {source}"),
        })?;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(err) =
            std::fs::set_permissions(&target.real, std::fs::Permissions::from_mode(0o600))
        {
            tracing::warn!(%err, "could not tighten the single-instance socket mode");
        }
    }
    Ok(listener)
}

#[cfg(windows)]
fn bind_listener(channel: &Channel) -> Result<Listener, SingleInstanceError> {
    use interprocess::local_socket::GenericNamespaced;
    use interprocess::local_socket::ToNsName as _;
    use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;

    let ns = channel
        .pipe
        .as_str()
        .to_ns_name::<GenericNamespaced>()
        .map_err(|source| SingleInstanceError::SocketFailed {
            reason: format!("could not map the pipe name: {source}"),
        })?;
    let mut options = ListenerOptions::new().name(ns);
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
fn bind_listener(_channel: &Channel) -> Result<Listener, SingleInstanceError> {
    Err(SingleInstanceError::SocketFailed {
        reason: "no local socket transport on this platform".to_owned(),
    })
}

/// Connects to the channel. Blocking; callers run it on a helper thread.
pub(super) fn connect_stream(channel: &Channel) -> std::io::Result<Stream> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::GenericFilePath;
        use interprocess::local_socket::ToFsName as _;
        let name = channel
            .target
            .bind
            .as_path()
            .to_fs_name::<GenericFilePath>()?;
        ConnectOptions::new().name(name).connect_sync()
    }
    #[cfg(windows)]
    {
        use interprocess::local_socket::GenericNamespaced;
        use interprocess::local_socket::ToNsName as _;
        let ns = channel.pipe.as_str().to_ns_name::<GenericNamespaced>()?;
        ConnectOptions::new().name(ns).connect_sync()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = channel;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no local socket transport on this platform",
        ))
    }
}

// --- bounded, thread-based I/O ---------------------------------------------

/// Reads one line, at most [`MAX_MESSAGE_BYTES`], on the current thread.
///
/// Blocking on purpose: this runs on a per-connection thread, never on the
/// accept loop, so a silent peer holds its own thread and not the channel. On
/// Windows, blocking mode is what makes a not-yet-arrived request distinguishable
/// from end of stream (`PIPE_NOWAIT` would report it as EOF). On Unix `timeout` is
/// applied as the socket read timeout, so a silent peer frees its thread after it.
///
/// The bound is a parameter, not a constant: the server reads a *request* within
/// [`RECEIVE_TIMEOUT`], while a second launch waits for the *reply* within
/// [`SHOW_REQUEST_TIMEOUT`]. Using one for the other made the client give up after
/// 2 s while its `DBL-8703` message claimed 3000 ms (round-3 cosmetic bug).
fn read_bounded(stream: &Stream, timeout: Duration) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::traits::Stream as _;
        let _ = stream.set_recv_timeout(Some(timeout));
    }
    #[cfg(not(unix))]
    {
        // Windows pipe timeouts are unsupported; the per-peer thread's blocking
        // read is the bound, and the caller runs it under its own deadline.
        let _ = timeout;
    }
    let mut reader = stream;
    let mut buffer = Vec::with_capacity(MAX_MESSAGE_BYTES);
    let mut byte = [0u8; 1];
    while buffer.len() < MAX_MESSAGE_BYTES {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buffer.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    if buffer.is_empty() {
        None
    } else {
        Some(buffer)
    }
}

/// Writes a short reply, ignoring a peer that has already gone.
fn write_reply(stream: &Stream, reply: &[u8]) {
    let mut writer = stream;
    let _ = writer.write_all(reply).and_then(|()| writer.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_accept_errors_are_retried_and_real_ones_are_fatal() {
        for kind in [
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::NotConnected,
        ] {
            assert!(
                is_transient_accept(&std::io::Error::from(kind)),
                "{kind:?} must only pause the listener"
            );
        }
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::AddrInUse,
            std::io::ErrorKind::NotFound,
        ] {
            assert!(
                !is_transient_accept(&std::io::Error::from(kind)),
                "{kind:?} must end the listener"
            );
        }
    }

    #[test]
    fn the_backoff_and_cap_are_small() {
        const { assert!(MAX_CONCURRENT_PEERS <= 16) };
        assert!(!CLIENT_SLACK.is_zero());
    }

    #[test]
    fn a_long_home_path_is_measured_with_headroom() {
        // `fits_sun_path` must leave a byte for the terminating NUL.
        #[cfg(unix)]
        {
            let exact = PathBuf::from(format!("/{}", "a".repeat(SUN_PATH_HEADROOM - 1)));
            assert!(fits_sun_path(&exact));
            let too_long = PathBuf::from(format!("/{}", "a".repeat(SUN_PATH_HEADROOM)));
            assert!(!fits_sun_path(&too_long));
        }
    }
}
