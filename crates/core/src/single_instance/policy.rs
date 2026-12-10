//! Pure helpers for the single-instance guard and its local channel.
//!
//! The version comparison, the home token and the IPC directory are functions of
//! their arguments only, so they are unit-tested on any host without spawning a
//! process or binding anything.
//!
//! The guard exists because a second GUI launch (desktop menu, bare `localith`,
//! or the login item) once started a second window, tray and service for the
//! same data home. The visible unit is the data home, not the user session: two
//! homes may run two apps, and a throwaway `HOME` in a test can never talk to
//! the owner's real app.

use crate::paths::DblPaths;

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

/// A stable, filename-safe token for a data home.
///
/// It hashes the *canonical* home path so that `~/x`, `~/x/`, and a symlink to
/// `~/x` all name the same home; two different homes never collide; and the
/// value is safe as a Windows pipe name component.
pub fn home_key(home: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let canonical = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(b"localith-app-v2\0");
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(20);
    for byte in &digest[..10] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The private IPC directory that holds the lock file and (on non-Linux Unix)
/// the socket: `<home>/ipc`.
///
/// It lives on the data home itself, not in a session runtime directory, so the
/// guard is keyed on the home alone: another `$XDG_RUNTIME_DIR`, a trailing
/// slash or a symlink cannot produce a second app.
pub fn ipc_dir(paths: &DblPaths) -> std::path::PathBuf {
    paths.root().join(super::IPC_DIR)
}

/// The socket file name inside the IPC directory on every Unix.
///
/// It is a real `0600` file inside the `0700` `<home>/ipc`, so the OS enforces
/// that only this user can reach the channel. (An abstract-namespace socket was
/// tried first but has no permissions: any local user, and a container sharing
/// the network namespace, can connect to or bind the same name.)
pub fn socket_name() -> &'static str {
    super::SOCKET_FILE
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn newer_version_is_strict_and_rejects_junk() {
        assert!(newer_version("0.4.5", "0.4.4"));
        assert!(!newer_version("0.4.4", "0.4.4"));
        assert!(!newer_version("0.4.3", "0.4.4"));
        assert!(!newer_version("", "0.4.4"));
        assert!(!newer_version("not-a-version", "0.4.4"));
    }

    #[test]
    fn the_home_key_is_home_specific_and_hex() {
        let home = tempfile::tempdir().expect("home");
        let real = home.path().join("data");
        std::fs::create_dir(&real).expect("dir");
        let other = home.path().join("other");
        std::fs::create_dir(&other).expect("dir");
        assert_ne!(home_key(&real), home_key(&other));
        assert!(home_key(&real).chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[cfg(unix)]
    #[test]
    fn the_home_key_is_spelling_and_symlink_independent() {
        let home = tempfile::tempdir().expect("home");
        let real = home.path().join("data");
        std::fs::create_dir(&real).expect("dir");
        let with_slash = home.path().join("data").join(".");
        let link = home.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert_eq!(home_key(&real), home_key(&with_slash));
        assert_eq!(home_key(&real), home_key(&link));
    }

    #[test]
    fn the_ipc_dir_is_under_the_home_and_not_the_environment() {
        let paths = DblPaths::with_root("/home/x/.localith");
        assert_eq!(
            ipc_dir(&paths),
            std::path::Path::new("/home/x/.localith/ipc")
        );
    }

    #[test]
    fn the_socket_is_a_file_under_the_private_ipc_dir() {
        // A file-system socket, not an abstract name: the directory mode (0700)
        // and the socket mode (0600) are what keep the channel to this user.
        assert_eq!(socket_name(), "app.sock");
    }
}
