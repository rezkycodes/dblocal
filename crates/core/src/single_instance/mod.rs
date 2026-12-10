//! One GUI app per Localith data home, and the tiny local channel it listens on.
//!
//! # Why this exists
//!
//! A desktop-menu launch, a bare `localith` and the login item all used to start a
//! fresh window, tray and service for the same data home. Two of them could run at
//! once — the owner saw an old 0.4.3 tray process next to a new 0.4.4 one — and an
//! in-app update from the second one restarted only that copy.
//!
//! # The mechanism (small on purpose)
//!
//! 1. The GUI takes an **OS-held exclusive lock** on `<data home>/ipc/app.lock`.
//!    (The kernel keeps this file's identity; nothing in it is trusted.)
//!    The kernel releases it on exit or crash, so there is no stale PID file to
//!    clean (`kill -9` is covered). The lock lives on the home itself, not in a
//!    session runtime directory, so the guard depends on the home alone: another
//!    `$XDG_RUNTIME_DIR`, a trailing slash or a symlink cannot produce a second
//!    app.
//! 2. Only the lock holder binds the **local channel**. A second launch connects
//!    and sends one fixed line: `show <version>` (a user launch) or
//!    `autostart <version>` (a login item). The running app brings its window up,
//!    or quietly starts its flagged instances, and this launch exits 0.
//! 3. Everything is keyed on the **data home**, never on the user session, so two
//!    homes coexist and a throwaway `HOME` can never reach the owner's app.
//!
//! # Scope, security, and failure behaviour
//!
//! - On every Unix the channel is a **`0600` file-system socket** at
//!   `<home>/ipc/app.sock` inside the `0700` `<home>/ipc`: the OS keeps it to
//!   this user. A long home that would not fit `sun_path` binds through
//!   `/proc/self/fd/<ipc dir>/app.sock` on Linux (still short and still a file);
//!   where that route does not exist the app starts without the channel and
//!   warns. An abstract-namespace socket was tried first and rejected: it has no
//!   permissions, so any local user could reach it.
//! - Windows uses a named pipe with a DACL for the current user. Pipe names are
//!   machine-wide, so the owner records its process id in the data home and a
//!   second launch sends nothing to a pipe another process serves (`owner`).
//! - The channel carries exactly one small message of two fixed verbs; no other
//!   commands, paths or secrets. Size is bounded; time is bounded by serving
//!   each connection on its own thread (a silent peer holds only its thread) and
//!   by doing the whole client exchange on a helper thread under a deadline, not
//!   by non-blocking pipe modes (Windows reports "no data yet" as end of stream
//!   there).
//! - If the lock or channel cannot be created the app starts normally and logs a
//!   warning: a broken guard must never lock the user out. A lock the OS cannot
//!   take is treated the same way — never as "we hold the lock". A directory that
//!   cannot be made private to this user is a degraded start, not ignored.
//! - If the running app does not answer within a short bound, the second launch
//!   says so and exits non-zero. It never hangs, starts a second app or kills
//!   anything.
//!
//! # What does not take part
//!
//! CLI subcommands, `localith --apply-update` and a headless or demo GUI never take
//! the app lock, so `localith list` and friends behave as before while the window
//! is open. Only a real GUI process (window mode or login-item mode) is a
//! single-instance participant.

mod error;
mod guard;
#[cfg(windows)]
mod owner;
mod policy;
pub mod protocol;
mod serve;

#[cfg(test)]
mod tests;

pub use error::{CODE_LOCK_FAILED, CODE_NO_ANSWER, CODE_SOCKET_FAILED, SingleInstanceError};

pub use guard::{
    ACCEPT_BACKOFF, ACCEPT_BACKOFF_MAX, AppGuard, AppGuardOutcome, CLIENT_SLACK,
    MAX_CONCURRENT_PEERS, RESTART_POLL, RESTART_WAIT, SUN_PATH_HEADROOM, ShowListener,
    acquire_app_guard, acquire_app_guard_at, request_autostart, request_show,
};
pub use policy::{home_key, ipc_dir, newer_version, socket_name};
pub use protocol::{
    AUTOSTART_VERB, MAX_MESSAGE_BYTES, POLL_INTERVAL, RECEIVE_TIMEOUT, SEND_TIMEOUT,
    SHOW_REQUEST_TIMEOUT, SHOW_VERB, ShowRequest,
};
pub use serve::ListenerExit;

/// The argument a restarted copy of the app is launched with after an update.
///
/// It tells the guard that this launch is a replacement, not a second app: it may
/// wait out the exiting parent for a moment, then take over the data home (or
/// hand off to whatever still owns it).
pub const RESTART_ARG: &str = "--restart";

/// Private IPC directory name inside the data home.
pub const IPC_DIR: &str = "ipc";
/// Lock file name inside the IPC directory.
pub const LOCK_FILE: &str = "app.lock";
/// Local socket file name inside the IPC directory (every Unix).
pub const SOCKET_FILE: &str = "app.sock";
/// Named-pipe name prefix on Windows, completed with the home key.
pub const PIPE_PREFIX: &str = "localith-app";
