//! One GUI app per DBLocal data home, and the tiny local channel it listens on.
//!
//! # Why this exists
//!
//! A desktop-menu launch, a bare `dblocal` and the login item all used to start a
//! fresh window, tray and service for the same data home. Two of them could run at
//! once — the owner saw an old 0.4.3 tray process next to a new 0.4.4 one — and an
//! in-app update from the second one restarted only that copy.
//!
//! # The mechanism (small on purpose)
//!
//! 1. The GUI takes an **OS-held exclusive lock** on `<data home>/ipc/app.lock`.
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
//! - On Linux the channel is an **abstract socket** keyed on the canonical home:
//!   its address is short regardless of the home path, only the same user can
//!   reach it, and the kernel drops it on crash. Other Unices use a `0600`
//!   `<home>/ipc/app.sock`; Windows a named pipe with a DACL for the current user.
//! - The channel carries exactly one small message of two fixed verbs; no other
//!   commands, paths or secrets, and reads and writes are bounded in size and
//!   time without relying on socket timeouts (unsupported on Windows pipes).
//! - If the lock or channel cannot be created the app starts normally and logs a
//!   warning: a broken guard must never lock the user out. A lock the OS cannot
//!   take is treated the same way — never as "we hold the lock".
//! - If the running app does not answer within a short bound, the second launch
//!   says so and exits non-zero. It never hangs, starts a second app or kills
//!   anything.
//!
//! # What does not take part
//!
//! CLI subcommands, `dblocal --apply-update` and a headless or demo GUI never take
//! the app lock, so `dblocal list` and friends behave as before while the window
//! is open. Only a real GUI process (window mode or login-item mode) is a
//! single-instance participant.

mod error;
mod guard;
mod policy;
pub mod protocol;

#[cfg(test)]
mod tests;

pub use error::{CODE_LOCK_FAILED, CODE_NO_ANSWER, CODE_SOCKET_FAILED, SingleInstanceError};

pub use guard::{
    ACCEPT_BACKOFF, AcceptOutcome, AppGuard, AppGuardOutcome, Pollable, ShowListener,
    acquire_app_guard, acquire_app_guard_at, read_line_bounded, request_autostart, request_show,
    write_bounded,
};
pub use policy::{abstract_name_from_key, home_key, ipc_dir, newer_version};
pub use protocol::{
    AUTOSTART_VERB, MAX_MESSAGE_BYTES, POLL_INTERVAL, RECEIVE_TIMEOUT, SEND_TIMEOUT,
    SHOW_REQUEST_TIMEOUT, SHOW_VERB, ShowRequest,
};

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
/// Local socket name inside the IPC directory (non-Linux Unix only).
pub const SOCKET_FILE: &str = "app.sock";
/// Named-pipe name prefix on Windows, completed with the home key.
pub const PIPE_PREFIX: &str = "dblocal-app";
