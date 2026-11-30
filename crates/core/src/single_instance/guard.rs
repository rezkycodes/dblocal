//! The per-data-home guard: an OS-held lock plus a one-message local socket.
//!
//! `acquire_app_guard` runs once per GUI start, before any window or service is
//! built. It either makes this process the single app for the data home, or
//! tells the caller another app already owns it.
//!
//! The transport is `interprocess`'s synchronous local socket: a Unix-domain
//! socket on Unix and a named pipe on Windows, one API, no async runtime. The
//! lock is `std::fs::File::try_lock` (flock on Unix, `LockFileEx` on Windows),
//! which the kernel releases on exit or crash — there is no PID file and no
//! stale-state cleanup that could race.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use interprocess::ConnectWaitMode;
#[cfg(unix)]
use interprocess::local_socket::GenericFilePath;
use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::{ConnectOptions, Listener, ListenerOptions, Name, prelude::*};

#[cfg(windows)]
use super::PIPE_PREFIX;
use super::error::SingleInstanceError;
use super::policy;
use super::protocol::{MAX_MESSAGE_BYTES, RECEIVE_TIMEOUT, SHOW_REQUEST_TIMEOUT, ShowRequest};
use super::{LOCK_FILE, SOCKET_FILE};
use crate::paths::DblPaths;

/// How long a restart relaunch waits for its exiting parent to release the lock.
pub const RESTART_WAIT: Duration = Duration::from_secs(10);
/// Poll interval while a restart relaunch waits for the lock.
pub const RESTART_POLL: Duration = Duration::from_millis(50);

/// Result of trying to own a data home.
#[derive(Debug)]
pub enum AppGuardOutcome {
    /// This process owns the data home and may start the GUI.
    Primary(AppGuard),
    /// Another app owns the data home. `restart` is true when this was a
    /// restart relaunch that waited out its parent and still found an owner.
    AlreadyRunning {
        /// Whether this launch was the post-update restart relaunch.
        restart: bool,
    },
}

/// The proof that this process is the single app for a data home.
///
/// It holds the lock file for the process lifetime. `listener` is `Some` only
/// when the "show" socket bound successfully; `warnings` records a degraded
/// start (a lock or socket that could not be created) so the caller can log it
/// and still let the user in.
#[derive(Debug)]
pub struct AppGuard {
    _lock: Option<File>,
    listener: Option<ShowListener>,
    socket_path: Option<PathBuf>,
    warnings: Vec<SingleInstanceError>,
}

impl AppGuard {
    /// A guard that could not create anything; the app runs unguarded.
    fn unguarded(error: SingleInstanceError) -> Self {
        Self {
            _lock: None,
            listener: None,
            socket_path: None,
            warnings: vec![error],
        }
    }

    /// Takes the "show" listener so the GUI can move it onto its own thread.
    /// `None` when the socket could not be created (a degraded start).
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

/// A bound local socket that accepts one "show" request at a time.
#[derive(Debug)]
pub struct ShowListener {
    listener: Listener,
}

impl ShowListener {
    /// Blocks for the next request, answers `ok`, and returns the decoded
    /// message.
    ///
    /// `Ok(Some(req))` is a valid request (answered); `Ok(None)` is a peer that
    /// sent nothing valid (also answered with `ok` so it does not hang);
    /// `Err` means the listener is closed and the caller's loop should stop.
    pub fn accept_request(&self) -> std::io::Result<Option<ShowRequest>> {
        let mut stream = self.listener.accept()?;
        let _ = stream.set_recv_timeout(Some(RECEIVE_TIMEOUT));
        let _ = stream.set_send_timeout(Some(Duration::from_millis(500)));
        let request = read_line_bounded(&mut stream).and_then(|bytes| ShowRequest::decode(&bytes));
        // Always answer, so the sender's bounded read never hangs on a bad peer.
        let _ = stream.write_all(b"ok\n");
        let _ = stream.flush();
        Ok(request)
    }
}

/// Derives the per-home runtime directory from `$XDG_RUNTIME_DIR` and the home.
pub fn resolve_runtime_dir(paths: &DblPaths) -> PathBuf {
    let base = std::env::var_os(policy::ENV_XDG_RUNTIME_DIR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let key = home_key(paths.root());
    policy::runtime_dir(base.as_deref(), paths.root(), &key)
}

/// A stable, filename-safe token for a data home.
///
/// It hashes the home path so two different homes never share a lock or socket,
/// and so the value is safe as a Windows pipe name component.
pub fn home_key(home: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"dblocal-app-v1\0");
    hasher.update(home.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Tries to become the single app for the data home behind `paths`.
///
/// `restart` marks a post-update relaunch: when the lock is held it waits,
/// bounded, for the exiting parent instead of handing off immediately.
pub fn acquire_app_guard(paths: &DblPaths, restart: bool) -> AppGuardOutcome {
    acquire_app_guard_at(&resolve_runtime_dir(paths), restart)
}

/// The runtime-directory-explicit form of [`acquire_app_guard`].
///
/// Split out so tests exercise the real lock and socket against a temp
/// directory without depending on the environment's `$XDG_RUNTIME_DIR`.
pub fn acquire_app_guard_at(runtime_dir: &Path, restart: bool) -> AppGuardOutcome {
    if let Err(err) = ensure_private_dir(runtime_dir) {
        return AppGuardOutcome::Primary(AppGuard::unguarded(err));
    }

    let lock_path = runtime_dir.join(LOCK_FILE);
    let lock = match open_lock(&lock_path) {
        Ok(file) => file,
        Err(err) => return AppGuardOutcome::Primary(AppGuard::unguarded(err)),
    };

    if !try_lock(&lock, restart) {
        return AppGuardOutcome::AlreadyRunning { restart };
    }

    // We hold the lock: a leftover socket from a crash is ours to clean.
    let socket_path = runtime_dir.join(SOCKET_FILE);
    match bind_listener(runtime_dir, &socket_path) {
        Ok(listener) => AppGuardOutcome::Primary(AppGuard {
            _lock: Some(lock),
            listener: Some(ShowListener { listener }),
            socket_path: Some(socket_path),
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
/// Connects, sends `show <version>`, and waits a short bound for the `ok`
/// reply. Connection is retried until [`SHOW_REQUEST_TIMEOUT`] elapses, because
/// a racing launch can catch the winner in the moment between taking the lock
/// and binding the socket. Returns [`SingleInstanceError::NoAnswer`] when nobody
/// answers within the bound.
pub fn request_show(runtime_dir: &Path, version: &str) -> Result<(), SingleInstanceError> {
    let request = ShowRequest {
        version: version.to_owned(),
    };
    let address = SocketAddress::resolve(runtime_dir)?;
    let deadline = std::time::Instant::now() + SHOW_REQUEST_TIMEOUT;
    let no_answer = || SingleInstanceError::NoAnswer {
        waited_ms: SHOW_REQUEST_TIMEOUT.as_millis() as u64,
    };

    // Retry the connect until the deadline: the winner may hold the lock a few
    // milliseconds before its socket is bound.
    let mut stream = loop {
        let options =
            ConnectOptions::new()
                .name(address.to_name()?)
                .wait_mode(ConnectWaitMode::Timeout(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                ));
        match options.connect_sync() {
            Ok(stream) => break stream,
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return Err(no_answer()),
        }
    };
    let _ = stream.set_recv_timeout(Some(SHOW_REQUEST_TIMEOUT));
    let _ = stream.set_send_timeout(Some(SHOW_REQUEST_TIMEOUT));
    stream
        .write_all(&request.encode())
        .and_then(|()| stream.flush())
        .map_err(|_| no_answer())?;
    // Bounded wait for the app's acknowledgement.
    let mut reply = [0u8; 8];
    match stream.read(&mut reply) {
        Ok(n) if reply[..n].starts_with(b"ok") => Ok(()),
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
            reason: format!("could not create the runtime directory: {source}"),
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

/// Tries the OS lock; on a restart relaunch it retries, bounded, while the
/// parent exits. Returns whether the lock is now held.
fn try_lock(file: &File, restart: bool) -> bool {
    match file.try_lock() {
        Ok(()) => return true,
        Err(std::fs::TryLockError::WouldBlock) => {}
        // A lock kind the OS/FS does not support: start unguarded rather than
        // fail; `try_lock` on a filesystem without flock returns Error.
        Err(std::fs::TryLockError::Error(_)) => return true,
    }
    if !restart {
        return false;
    }
    let deadline = std::time::Instant::now() + RESTART_WAIT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(RESTART_POLL);
        match file.try_lock() {
            Ok(()) => return true,
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(_)) => return true,
        }
    }
    false
}

// --- platform transport ------------------------------------------------------

/// The per-home socket address, owning its storage so a borrowed [`Name`] can be
/// produced for the duration of one bind/connect.
///
/// On Unix it is a filesystem socket path; on Windows a named pipe name. The
/// lifetime of the borrowed `Name` is tied to `&self`, so a helper can build it
/// locally and hand it to `ListenerOptions`/`ConnectOptions` immediately.
enum SocketAddress {
    #[cfg(unix)]
    Path(PathBuf),
    #[cfg(windows)]
    Pipe(String),
}

impl SocketAddress {
    fn resolve(runtime_dir: &Path) -> Result<Self, SingleInstanceError> {
        #[cfg(unix)]
        {
            let path = runtime_dir.join(SOCKET_FILE);
            if !policy::sun_path_fits(&path) {
                return Err(SingleInstanceError::SocketFailed {
                    reason: "the data home path is too long for a Unix socket".to_owned(),
                });
            }
            Ok(Self::Path(path))
        }
        #[cfg(windows)]
        {
            // A named pipe is not a file: encode the runtime directory (always
            // derived from the data home) into a short, path-length-independent
            // pipe name so two homes never share one.
            Ok(Self::Pipe(format!(
                "{PIPE_PREFIX}-{}",
                home_key(runtime_dir)
            )))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = runtime_dir;
            Err(SingleInstanceError::SocketFailed {
                reason: "no local socket transport on this platform".to_owned(),
            })
        }
    }

    fn to_name(&self) -> Result<Name<'_>, SingleInstanceError> {
        match self {
            #[cfg(unix)]
            Self::Path(path) => path
                .as_path()
                .to_fs_name::<GenericFilePath>()
                .map_err(|source| SingleInstanceError::SocketFailed {
                    reason: format!("could not map the socket path: {source}"),
                }),
            #[cfg(windows)]
            Self::Pipe(name) => {
                use interprocess::local_socket::GenericNamespaced;
                name.as_str()
                    .to_ns_name::<GenericNamespaced>()
                    .map_err(|source| SingleInstanceError::SocketFailed {
                        reason: format!("could not map the pipe name: {source}"),
                    })
            }
        }
    }

    /// The Unix socket file to unlink before binding / on release.
    #[cfg(unix)]
    fn unix_path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path),
        }
    }
}

#[cfg(unix)]
fn bind_listener(runtime_dir: &Path, _socket_path: &Path) -> Result<Listener, SingleInstanceError> {
    let address = SocketAddress::resolve(runtime_dir)?;
    // Stale file from a crash: we hold the lock, so removing it is safe.
    if let Some(path) = address.unix_path() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(%err, "could not remove a stale single-instance socket");
            }
        }
    }
    let options = ListenerOptions::new().name(address.to_name()?);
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
fn bind_listener(runtime_dir: &Path, _socket_path: &Path) -> Result<Listener, SingleInstanceError> {
    use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;

    let address = SocketAddress::resolve(runtime_dir)?;
    let mut options = ListenerOptions::new().name(address.to_name()?);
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

/// Reads at most [`MAX_MESSAGE_BYTES`] up to a newline, bounded by the stream's
/// receive timeout.
fn read_line_bounded(stream: &mut impl Read) -> Option<Vec<u8>> {
    let mut buffer = Vec::with_capacity(MAX_MESSAGE_BYTES);
    let mut byte = [0u8; 1];
    while buffer.len() < MAX_MESSAGE_BYTES {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buffer.push(byte[0]);
                if byte[0] == b'\n' {
                    return Some(buffer);
                }
            }
            Err(_) => break,
        }
    }
    if buffer.is_empty() {
        None
    } else {
        Some(buffer)
    }
}
