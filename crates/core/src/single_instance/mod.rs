//! One GUI app per DBLocal data home, and the tiny "show" channel it listens on.
//!
//! # Why this exists
//!
//! A desktop-menu launch, a bare `dblocal` and the login item all used to start
//! a fresh window, tray and service for the same data home. Two of them could
//! run at once — the owner saw an old 0.4.3 tray process next to a new 0.4.4
//! one — and an in-app update from the second one restarted only that copy.
//!
//! # The mechanism (small on purpose)
//!
//! 1. The GUI takes an **OS-held exclusive lock** on a file in a per-home
//!    runtime directory. The kernel releases it on exit or crash, so there is no
//!    stale PID file to clean (`kill -9` is covered).
//! 2. Only the lock holder binds a **local socket** beside the lock. A second
//!    launch connects to it and sends one fixed line: `show <version>`. The
//!    running app brings its window up (or opens it from the tray) and exits
//!    with code 0.
//! 3. Everything is keyed on the **data home**, never on the user session, so two
//!    homes coexist and a throwaway `HOME` can never reach the owner's app.
//!
//! # Scope, security, and failure behaviour
//!
//! - The socket lives in a **0700** directory (`$XDG_RUNTIME_DIR/dblocal-<key>`
//!   when usable, else `<data_home>/ipc`) and is created **0600**. On Windows the
//!   name is derived from the home and the pipe carries a DACL for the current
//!   user only.
//! - The channel carries exactly one small message; no commands, paths or
//!   secrets, and reads are bounded in size and time.
//! - If the lock or socket cannot be created the app starts normally and logs a
//!   warning: a broken guard must never lock the user out.
//! - If the running app does not answer within a short bound, the second launch
//!   says so and exits non-zero. It never hangs, starts a second app or kills
//!   anything.
//!
//! # What does not take part
//!
//! CLI subcommands, `dblocal --apply-update` and a headless or demo GUI never
//! take the app lock, so `dblocal list` and friends behave as before while the
//! window is open. Only a real GUI process (window mode or login-item mode) is
//! a single-instance participant.

mod error;
mod guard;
mod policy;
mod protocol;

#[cfg(test)]
mod tests;

pub use error::{CODE_LOCK_FAILED, CODE_NO_ANSWER, CODE_SOCKET_FAILED, SingleInstanceError};

pub use guard::{
    AppGuard, AppGuardOutcome, acquire_app_guard, acquire_app_guard_at, home_key, request_show,
    resolve_runtime_dir,
};
pub use policy::{
    Acquire, AutostartHandling, ENV_XDG_RUNTIME_DIR, FALLBACK_RUNTIME_DIR, ShowHandling, Takeover,
    autostart_handling, newer_version, on_lock_held, runtime_dir, show_handling, sun_path_fits,
};
pub use protocol::{MAX_MESSAGE_BYTES, RECEIVE_TIMEOUT, SHOW_REQUEST_TIMEOUT, ShowRequest};

/// The argument a restarted copy of the app is launched with after an update.
///
/// It tells the guard that this launch is a replacement, not a second app: it
/// may wait out the exiting parent for a moment, then take over the data home
/// (or hand off to whatever still owns it).
pub const RESTART_ARG: &str = "--restart";

/// Lock file name inside the per-home runtime directory.
pub const LOCK_FILE: &str = "app.lock";
/// Local socket name inside the per-home runtime directory (Unix).
pub const SOCKET_FILE: &str = "app.sock";
/// Named-pipe name prefix on Windows, completed with the home key.
pub const PIPE_PREFIX: &str = "dblocal-app";
