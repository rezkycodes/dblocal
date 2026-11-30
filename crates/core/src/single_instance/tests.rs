//! Behaviour tests for the single-instance guard, run against real locks and
//! local channels in temp directories (never the owner's home).
//!
//! These cover one app per home, a second launch's request, crash recovery, two
//! homes side by side, a degraded start that still lets the user in, a bad peer
//! that must not take the listener down, and a restart relaunch that waits out
//! its parent.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::paths::DblPaths;
use crate::single_instance::guard::{
    self, AcceptOutcome, AppGuardOutcome, acquire_app_guard_at, request_autostart, request_show,
};
use crate::single_instance::protocol::ShowRequest;

/// An IPC directory under a fresh temp home, independent of the environment.
fn ipc_dir() -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().expect("home");
    let dir = home
        .path()
        .join("data")
        .join(crate::single_instance::IPC_DIR);
    std::fs::create_dir_all(dir.parent().expect("home dir")).expect("home dir");
    (home, dir)
}

/// Moves a guard's listener onto a thread that serves until it has collected
/// `wanted` valid requests (bad peers are answered and skipped), then returns
/// them.
fn serve(
    guard: &mut crate::single_instance::AppGuard,
    wanted: usize,
) -> std::thread::JoinHandle<Vec<ShowRequest>> {
    let listener = guard.take_listener().expect("listener bound");
    std::thread::spawn(move || {
        let mut requests = Vec::new();
        while requests.len() < wanted {
            match listener.accept_request() {
                Ok(AcceptOutcome::Served(Some(request))) => requests.push(request),
                Ok(AcceptOutcome::Served(None) | AcceptOutcome::Transient) => {}
                Err(_) => break,
            }
        }
        requests
    })
}

/// Connects to `dir`'s channel and sends `bytes`, then closes.
fn poke(dir: &Path, bytes: &[u8]) {
    use interprocess::local_socket::ToNsName;
    use interprocess::os::unix::local_socket::AbstractNsUdSocket;
    use std::io::Write as _;
    let home = dir.parent().expect("home");
    let name =
        crate::single_instance::abstract_name_from_key(&crate::single_instance::home_key(home));
    let ns = name
        .to_ns_name::<AbstractNsUdSocket>()
        .expect("abstract name");
    let mut stream = interprocess::local_socket::ConnectOptions::new()
        .name(ns)
        .connect_sync()
        .expect("connect to the channel");
    if !bytes.is_empty() {
        let _ = stream.write_all(bytes);
    }
    drop(stream);
}

#[test]
fn a_second_launch_hands_off_and_the_first_receives_show() {
    let (_home, dir) = ipc_dir();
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
    let received = server.join().unwrap();
    assert!(
        received.contains(&ShowRequest::show("0.4.5")),
        "the first app must receive the show request: {received:?}"
    );
}

#[test]
fn a_bad_peer_does_not_take_the_listener_down() {
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let server = serve(&mut guard, 1);

    // A client that connects and closes, and one that sends junk.
    poke(&dir, b"");
    poke(&dir, b"hello\n");

    // A later good launch must still be served: the listener survived both.
    request_show(&dir, "0.4.5").expect("a good launch is served after bad peers");
    let received = server.join().unwrap();
    assert!(
        received.contains(&ShowRequest::show("0.4.5")),
        "the listener must survive bad peers and still serve a good one: {received:?}"
    );
    // Neither bad peer produced a decoded request.
    assert!(
        received
            .iter()
            .all(|req| req != &ShowRequest::show("hello")),
        "junk must never decode to a request: {received:?}"
    );
}

#[test]
fn an_autostart_request_reaches_the_running_app() {
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let server = serve(&mut guard, 1);
    request_autostart(&dir, "0.4.5").expect("the running app answers");
    let received = server.join().unwrap();
    assert!(
        received.contains(&ShowRequest::autostart("0.4.5")),
        "the running app must receive the autostart request: {received:?}"
    );
}

#[test]
fn dropping_the_guard_lets_the_next_launch_become_primary() {
    let (_home, dir) = ipc_dir();
    {
        let outcome = acquire_app_guard_at(&dir, false);
        assert!(matches!(outcome, AppGuardOutcome::Primary(_)));
    }
    // Guard dropped == process gone; the kernel released the lock and the
    // channel name was released with the socket (an abstract socket leaves no
    // file to clean).
    let outcome = acquire_app_guard_at(&dir, false);
    let AppGuardOutcome::Primary(guard) = outcome else {
        panic!("after the first guard drops, the next launch must be primary");
    };
    assert!(guard.warnings().is_empty());
}

#[test]
fn a_killed_holder_leaves_no_stale_state() {
    // Simulate `kill -9`: a leftover file from a crash must not stop a later
    // launch. The lock is an OS lock, so a dead holder releases it; the abstract
    // channel leaves no file, and a stale one is cleaned while holding the lock.
    let (_home, dir) = ipc_dir();
    std::fs::create_dir_all(&dir).expect("ipc dir");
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
    let guard_a = acquire_app_guard_at(&crate::single_instance::ipc_dir(&paths_a), false);
    let guard_b = acquire_app_guard_at(&crate::single_instance::ipc_dir(&paths_b), false);
    assert!(matches!(guard_a, AppGuardOutcome::Primary(_)));
    assert!(
        matches!(guard_b, AppGuardOutcome::Primary(_)),
        "a second home must own its own lock and channel"
    );
    assert_ne!(
        crate::single_instance::home_key(paths_a.root()),
        crate::single_instance::home_key(paths_b.root())
    );
}

#[test]
fn the_same_home_spelled_differently_shares_one_lock() {
    // A trailing slash, `/./` and a symlink must all reach the same home: the
    // lock sits on the home, and the channel is keyed on its canonical path.
    let home = tempfile::tempdir().expect("home");
    let real = home.path().join("data");
    std::fs::create_dir(&real).expect("dir");
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");

    let canonical = crate::single_instance::ipc_dir(&DblPaths::with_root(&real));
    let via_link = crate::single_instance::ipc_dir(&DblPaths::with_root(&link));

    let first = acquire_app_guard_at(&canonical, false);
    assert!(matches!(first, AppGuardOutcome::Primary(_)));
    // Through the symlink the lock file is the same file, so the second is held.
    let second = acquire_app_guard_at(&via_link, false);
    assert!(
        matches!(second, AppGuardOutcome::AlreadyRunning { .. }),
        "the same home through a symlink must not start a second app: {second:?}"
    );
}

#[test]
fn a_request_with_no_listener_reports_no_answer() {
    let (_home, dir) = ipc_dir();
    std::fs::create_dir_all(&dir).expect("ipc dir");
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
    let a = crate::single_instance::home_key(Path::new("/home/x/.dblocal"));
    let b = crate::single_instance::home_key(Path::new("/home/x/.dblocal"));
    let c = crate::single_instance::home_key(Path::new("/home/y/.dblocal"));
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
}

#[test]
fn an_unusable_ipc_dir_starts_unguarded_and_warns_never_locks_out() {
    // An IPC dir under a regular file cannot be created; the guard must still
    // report primary and record the degradation rather than refuse to start.
    let home = tempfile::tempdir().expect("home");
    let blocker = home.path().join("not-a-dir");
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
    let (_home, dir) = ipc_dir();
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
    let (_home, dir) = ipc_dir();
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
fn the_ipc_directory_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, dir) = ipc_dir();
    let _guard = acquire_app_guard_at(&dir, false);
    let mode = std::fs::metadata(&dir)
        .expect("ipc dir exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "the IPC directory must be this user's only");
}

#[test]
fn a_peer_that_never_sends_is_abandoned_after_the_bound() {
    // A client that connects and never sends must not pin the listener: the
    // read is bounded, so the listener moves on and a later good launch works.
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let server = serve(&mut guard, 1);

    // Connect and hold the connection open without sending anything.
    use interprocess::local_socket::ToNsName as _;
    use interprocess::os::unix::local_socket::AbstractNsUdSocket;
    let home = dir.parent().expect("home");
    let name =
        crate::single_instance::abstract_name_from_key(&crate::single_instance::home_key(home));
    let ns = name
        .to_ns_name::<AbstractNsUdSocket>()
        .expect("abstract name");
    let _silent = interprocess::local_socket::ConnectOptions::new()
        .name(ns)
        .connect_sync()
        .expect("connect");

    // After the receive bound the listener must be free to serve a good launch.
    request_show(&dir, "0.4.5").expect("a good launch is served after a silent peer");
    let received = server.join().unwrap();
    assert!(
        received.contains(&ShowRequest::show("0.4.5")),
        "the listener must not hang on a silent peer: {received:?}"
    );
}
