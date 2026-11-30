//! Behaviour tests for the single-instance guard, run against real locks and
//! local sockets in temp directories (never the owner's home).
//!
//! These cover the situations the task names: one app per home, a second
//! launch's show request, crash recovery, two homes side by side, and a
//! degraded start that still lets the user in.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::paths::DblPaths;
use crate::single_instance::guard::{self, AppGuardOutcome, acquire_app_guard_at, request_show};
use crate::single_instance::protocol::ShowRequest;

/// A runtime directory under a fresh temp home, independent of the environment.
fn runtime_dir() -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().expect("home");
    let dir = home.path().join("ipc");
    (home, dir)
}

/// Moves a guard's listener onto a thread that answers exactly `wanted`
/// requests, then returns the versions it received.
fn serve(
    guard: &mut crate::single_instance::AppGuard,
    wanted: usize,
) -> std::thread::JoinHandle<Vec<String>> {
    let listener = guard.take_listener().expect("listener bound");
    std::thread::spawn(move || {
        let mut versions = Vec::new();
        while versions.len() < wanted {
            match listener.accept_request() {
                Ok(Some(ShowRequest { version })) => versions.push(version),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        versions
    })
}

#[test]
fn a_second_launch_hands_off_and_the_first_receives_show() {
    let (_home, dir) = runtime_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    assert!(
        guard.warnings().is_empty(),
        "healthy acquire: {:?}",
        guard.warnings()
    );
    let server = serve(&mut guard, 1);

    let second = acquire_app_guard_at(&dir, false);
    assert!(
        matches!(second, AppGuardOutcome::AlreadyRunning { restart: false }),
        "a second launch must not become primary: {second:?}"
    );

    request_show(&dir, "0.4.5").expect("the running app answers");
    assert_eq!(server.join().unwrap(), vec!["0.4.5".to_owned()]);
}

#[test]
fn dropping_the_guard_lets_the_next_launch_become_primary() {
    let (_home, dir) = runtime_dir();
    {
        let outcome = acquire_app_guard_at(&dir, false);
        assert!(matches!(outcome, AppGuardOutcome::Primary(_)));
    }
    // Guard dropped == process gone; the kernel released the lock and the
    // socket was unlinked while the lock was held.
    let outcome = acquire_app_guard_at(&dir, false);
    let AppGuardOutcome::Primary(guard) = outcome else {
        panic!("after the first guard drops, the next launch must be primary");
    };
    assert!(guard.warnings().is_empty());
}

#[test]
fn a_killed_holder_leaves_no_stale_state() {
    // Simulate `kill -9`: a leftover socket file with no live listener must not
    // stop a later launch.
    let (_home, dir) = runtime_dir();
    std::fs::create_dir_all(&dir).expect("runtime dir");
    let stale = dir.join(crate::single_instance::SOCKET_FILE);
    std::fs::write(&stale, b"stale").expect("stale socket placeholder");

    let outcome = acquire_app_guard_at(&dir, false);
    let AppGuardOutcome::Primary(guard) = outcome else {
        panic!("a stale socket must not make the launch a handoff");
    };
    assert!(guard.is_locked());
    assert!(guard.warnings().is_empty(), "the stale socket was cleaned");
}

#[test]
fn two_data_homes_run_side_by_side() {
    let a = tempfile::tempdir().expect("home a");
    let b = tempfile::tempdir().expect("home b");
    let paths_a = DblPaths::with_root(a.path());
    let paths_b = DblPaths::with_root(b.path());
    let guard_a = acquire_app_guard_at(&paths_a.root().join("ipc"), false);
    let guard_b = acquire_app_guard_at(&paths_b.root().join("ipc"), false);
    assert!(matches!(guard_a, AppGuardOutcome::Primary(_)));
    assert!(
        matches!(guard_b, AppGuardOutcome::Primary(_)),
        "a second home must own its own lock and socket"
    );
    assert_ne!(
        crate::single_instance::home_key(paths_a.root()),
        crate::single_instance::home_key(paths_b.root())
    );
}

#[test]
fn a_request_with_no_listener_reports_no_answer() {
    let (_home, dir) = runtime_dir();
    std::fs::create_dir_all(&dir).expect("runtime dir");
    let started = std::time::Instant::now();
    let err = request_show(&dir, "0.4.5").expect_err("nobody is listening");
    assert_eq!(err.code(), crate::single_instance::CODE_NO_ANSWER);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "bounded, never hangs"
    );
}

#[test]
fn home_key_is_stable_and_home_specific() {
    let a = guard::home_key(Path::new("/home/x/.dblocal"));
    let b = guard::home_key(Path::new("/home/x/.dblocal"));
    let c = guard::home_key(Path::new("/home/y/.dblocal"));
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
}

#[test]
fn an_unusable_runtime_dir_starts_unguarded_and_warns_never_locks_out() {
    // A runtime directory under a regular file cannot be created; the guard
    // must still report primary and record the degradation rather than refuse
    // to start.
    let _home = tempfile::tempdir().expect("home");
    let blocker = _home.path().join("not-a-dir");
    std::fs::write(&blocker, b"x").expect("file");
    let dir = blocker.join("inner");

    let outcome = acquire_app_guard_at(&dir, false);
    let AppGuardOutcome::Primary(guard) = outcome else {
        panic!("a broken guard must still start the app");
    };
    assert!(!guard.warnings().is_empty(), "the degradation is recorded");
    assert!(!guard.is_locked());
}

#[test]
fn a_restart_relaunch_waits_then_reports_when_the_parent_lives() {
    let (_home, dir) = runtime_dir();
    let guard = match acquire_app_guard_at(&dir, false) {
        AppGuardOutcome::Primary(guard) => guard,
        other => panic!("expected primary, got {other:?}"),
    };
    let started = std::time::Instant::now();
    let outcome = acquire_app_guard_at(&dir, true);
    assert!(
        matches!(outcome, AppGuardOutcome::AlreadyRunning { restart: true }),
        "a restart relaunch must report a restart handoff, got {outcome:?}"
    );
    assert!(started.elapsed() >= guard::RESTART_WAIT);
    drop(guard);
}

#[test]
fn a_restart_relaunch_takes_over_once_the_parent_exits() {
    let (_home, dir) = runtime_dir();
    let parent = acquire_app_guard_at(&dir, false);
    assert!(matches!(parent, AppGuardOutcome::Primary(_)));

    // The restart relaunch waits on a thread; we drop the parent after a beat.
    let dir_bg = dir.clone();
    let waiter = std::thread::spawn(move || acquire_app_guard_at(&dir_bg, true));
    std::thread::sleep(Duration::from_millis(300));
    drop(parent);

    let outcome = waiter.join().expect("waiter thread");
    let AppGuardOutcome::Primary(guard) = outcome else {
        panic!("the restart relaunch must become primary once the parent exits: {outcome:?}");
    };
    assert!(guard.is_locked());
}

#[test]
fn the_socket_directory_and_socket_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, dir) = runtime_dir();
    let _guard = acquire_app_guard_at(&dir, false);
    let mode = std::fs::metadata(&dir)
        .expect("runtime dir exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "the socket directory must be this user's only");
    let socket = dir.join(crate::single_instance::SOCKET_FILE);
    let sock_mode = std::fs::metadata(&socket)
        .expect("socket exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        sock_mode & 0o077,
        0o000,
        "the socket must not be group/world reachable"
    );
}
