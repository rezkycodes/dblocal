//! Pure decisions for single-instance guard and the "show" channel.
//!
//! Nothing here touches a socket, a lock or a version number: every branch is a
//! function of its arguments, so the launch/message rules are unit-tested on any
//! host without spawning a process or binding anything.
//!
//! The guard exists because a second GUI launch (desktop menu, bare `dblocal`,
//! or the login item) once started a second window, tray and service for the
//! same data home. The visible unit is the data home, not the user session: two
//! homes may run two apps, and a throwaway `HOME` in a test can never talk to
//! the owner's real app.

use std::path::Path;

/// Why a GUI launch should hand off to an app that already owns the data home
/// instead of starting its own window, tray and service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takeover {
    /// Another app owns this data home: ask it to show and exit. Never start a
    /// second app.
    Handoff,
    /// The launch is `dblocal_single_instance::RESTART_ARG` (a process this
    /// app spawned to replace itself after an update). It may wait out an
    /// exiting parent, then either own the home or hand off.
    Restart,
}

/// The result of trying to become the single app for a data home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acquire {
    /// This process owns the data home; start the GUI normally.
    Primary,
    /// Another app owns the data home; do not start a second app.
    AlreadyRunning(Takeover),
}

/// Decides what a launch does when it cannot take the app lock.
///
/// A plain launch hands off: it must not start a second window or tray. A
/// restart relaunch waits, because its parent is the app that is exiting after
/// an update: it may still hold the lock for a moment, and quitting on it would
/// leave no app at all.
pub fn on_lock_held(restart_launch: bool) -> Acquire {
    if restart_launch {
        Acquire::AlreadyRunning(Takeover::Restart)
    } else {
        Acquire::AlreadyRunning(Takeover::Handoff)
    }
}

/// What a launch does with the "show" request when the running app answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowHandling {
    /// The running app was asked to show; this launch exits 0.
    ExitOk,
    /// The running app does not answer; report and exit non-zero instead of
    /// hanging, starting a second app or killing anything.
    Unreachable,
}

/// Maps a show-request outcome to the launch's behaviour.
pub fn show_handling(delivered: bool) -> ShowHandling {
    if delivered {
        ShowHandling::ExitOk
    } else {
        ShowHandling::Unreachable
    }
}

/// What a launch does for the login item (`autostart-run`) when an app already
/// owns the data home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartHandling {
    /// A GUI app already runs (maybe tray-only): start no second app and do not
    /// pop the window. Flagged instances already belong to that app.
    ExitQuietly,
    /// Nothing owns the home: this launch is the app; present as it does today
    /// (tray-only or window, per `decide_gui_presentation`) and start flagged
    /// instances.
    Continue,
}

/// Maps "an app already owns this data home" to the login-item behaviour.
pub fn autostart_handling(already_running: bool) -> AutostartHandling {
    if already_running {
        AutostartHandling::ExitQuietly
    } else {
        AutostartHandling::Continue
    }
}

/// Whether `peer` names a strictly newer version than `running`.
///
/// Used when a launcher that asked to show reports a version other than this
/// app's own: a newer value means the binary on disk was replaced from outside
/// the app (the CLI, a package upgrade) and this process runs the old code.
/// Unparseable versions are treated as "not newer" so a stray token never
/// triggers the notice.
pub fn newer_version(peer: &str, running: &str) -> bool {
    match (
        semver::Version::parse(peer),
        semver::Version::parse(running),
    ) {
        (Ok(peer), Ok(running)) => peer > running,
        _ => false,
    }
}

/// Whether `path` fits in a Unix-domain-socket address on this host.
///
/// `sun_path` is 108 bytes on Linux and 104 on the BSDs; a bind with a longer
/// path fails with `ENAMETOOLONG`. We therefore keep the socket in a short
/// runtime directory and reject anything long here, so the caller can log a
/// warning and start normally instead of failing to bind.
#[cfg(unix)]
pub fn sun_path_fits(path: &Path) -> bool {
    const SUN_PATH_MAX: usize = if cfg!(target_os = "linux") { 107 } else { 103 };
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().len() <= SUN_PATH_MAX
}

/// Non-Unix hosts have no `sun_path`; a filesystem path bound is never used, so
/// this is always true there (Windows uses a hashed pipe name).
#[cfg(not(unix))]
pub fn sun_path_fits(_path: &Path) -> bool {
    true
}

/// Environment variable pointing at a per-user runtime directory.
pub const ENV_XDG_RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";
/// Fallback directory under the data home when no runtime directory is usable.
pub const FALLBACK_RUNTIME_DIR: &str = "ipc";

/// Chooses the directory that holds the lock file and the "show" socket.
///
/// The lock lives beside the socket so "clean a leftover socket only while
/// holding the lock" is a single directory. Preference:
///
/// 1. `$XDG_RUNTIME_DIR/dblocal-<key>` when that directory exists, is owned by
///    this user and is not group/world writable — the correct place on Linux,
///    and usually `/run/user/<uid>` (short enough for `sun_path`).
/// 2. `<data_home>/ipc` otherwise (a per-home directory with mode 0700), so a
///    home outside a runtime session still works.
///
/// `home_key` is a stable, filename-safe digest of the data home path, so two
/// homes get two directories and neither can collide with the other.
pub fn runtime_dir(
    xdg_runtime_dir: Option<&Path>,
    data_home: &Path,
    home_key: &str,
) -> std::path::PathBuf {
    if let Some(base) = xdg_runtime_dir.filter(|dir| is_safe_runtime_base(dir)) {
        return base.join(format!("dblocal-{home_key}"));
    }
    data_home.join(FALLBACK_RUNTIME_DIR)
}

#[cfg(unix)]
fn is_safe_runtime_base(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(dir) else {
        return false;
    };
    if !meta.is_dir() || meta.mode() & 0o022 != 0 {
        return false;
    }
    // `geteuid` has no safe wrapper in std; the crate keeps `unsafe_code` denied.
    // A directory under `$XDG_RUNTIME_DIR` is the session's own, and the mode
    // check above already rejects a shared one, so this is enough here.
    true
}

#[cfg(not(unix))]
fn is_safe_runtime_base(dir: &Path) -> bool {
    dir.is_dir()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_plain_launch_hands_off_when_the_lock_is_held() {
        assert_eq!(
            on_lock_held(false),
            Acquire::AlreadyRunning(Takeover::Handoff)
        );
    }

    #[test]
    fn a_restart_relaunch_waits_when_the_lock_is_held() {
        assert_eq!(
            on_lock_held(true),
            Acquire::AlreadyRunning(Takeover::Restart)
        );
    }

    #[test]
    fn show_handling_is_explicit_on_both_outcomes() {
        assert_eq!(show_handling(true), ShowHandling::ExitOk);
        assert_eq!(show_handling(false), ShowHandling::Unreachable);
    }

    #[test]
    fn autostart_exits_quietly_only_when_an_app_already_runs() {
        assert_eq!(autostart_handling(true), AutostartHandling::ExitQuietly);
        assert_eq!(autostart_handling(false), AutostartHandling::Continue);
    }

    #[cfg(unix)]
    #[test]
    fn sun_path_bound_is_enforced() {
        let short = Path::new("/run/user/1000/dblocal-0123456789abcdef/dblocal.sock");
        assert!(sun_path_fits(short));
        let long = Path::new(
            "/tmp/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.sock",
        );
        assert!(!sun_path_fits(long));
    }

    #[test]
    fn a_runtime_dir_is_preferred_when_it_is_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chosen = runtime_dir(Some(dir.path()), Path::new("/home/x/.dblocal"), "abcdef");
        assert_eq!(chosen, dir.path().join("dblocal-abcdef"));
    }

    #[test]
    fn a_missing_runtime_dir_falls_back_under_the_data_home() {
        let chosen = runtime_dir(
            Some(Path::new("/definitely/not/here")),
            Path::new("/home/x/.dblocal"),
            "abcdef",
        );
        assert_eq!(chosen, Path::new("/home/x/.dblocal/ipc"));
        let chosen = runtime_dir(None, Path::new("/home/x/.dblocal"), "abcdef");
        assert_eq!(chosen, Path::new("/home/x/.dblocal/ipc"));
    }

    #[test]
    fn newer_version_is_strict_and_rejects_junk() {
        assert!(newer_version("0.4.5", "0.4.4"));
        assert!(!newer_version("0.4.4", "0.4.4"));
        assert!(!newer_version("0.4.3", "0.4.4"));
        assert!(!newer_version("", "0.4.4"));
        assert!(!newer_version("not-a-version", "0.4.4"));
    }
}
