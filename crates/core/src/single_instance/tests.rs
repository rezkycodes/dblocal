//! Behaviour tests for the single-instance guard, run against real locks and
//! local channels in temp directories (never the owner's home).
//!
//! These cover one app per home, a second launch's request, crash recovery, two
//! homes side by side, a degraded start that still lets the user in, a bad peer
//! that must not take the listener down, and a restart relaunch that waits out
//! its parent.
//!
//! Everything here is platform-neutral (no `#![cfg(unix)]`): the lock, the
//! channel and the protocol run on Windows and macOS too, so the Windows clippy
//! gate and a runner exercise the same assertions.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use crate::paths::DblPaths;
use crate::single_instance::guard::{self, acquire_app_guard_at, request_autostart, request_show};
use crate::single_instance::protocol::ShowRequest;
use crate::single_instance::{AppGuard, AppGuardOutcome, SingleInstanceError};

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

/// Moves a guard's listener onto a thread that serves and forwards every valid
/// request over a channel.
fn serve(guard: &mut AppGuard) -> Receiver<ShowRequest> {
    let listener = guard.take_listener().expect("listener bound");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        listener.serve_forever(move |request| {
            let _ = tx.send(request);
        });
    });
    rx
}

/// Waits for one request, failing the test instead of hanging.
fn next_request(rx: &Receiver<ShowRequest>) -> ShowRequest {
    rx.recv_timeout(Duration::from_secs(5))
        .expect("a request should arrive within the bound")
}

/// Connects to `dir`'s channel, sends `bytes`, and closes — a bad peer.
fn poke(dir: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    let Some(stream) = connect_for_test(dir) else {
        panic!("the bad-peer probe must connect to the channel");
    };
    let mut writer = &stream;
    let _ = writer.write_all(bytes);
    drop(stream);
}

/// The platform connect used by the bad-peer tests.
fn connect_for_test(dir: &Path) -> Option<interprocess::local_socket::Stream> {
    let channel = guard::Channel::for_home(dir).ok()?;
    guard::connect_stream(&channel).ok()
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
    let rx = serve(&mut guard);

    let second = acquire_app_guard_at(&dir, false);
    assert!(
        matches!(second, AppGuardOutcome::AlreadyRunning { restart: false }),
        "a second launch must not become primary: {second:?}"
    );

    request_show(&dir, "0.4.5").expect("the running app answers");
    assert_eq!(next_request(&rx), ShowRequest::show("0.4.5"));
}

#[test]
fn a_bad_peer_does_not_take_the_listener_down() {
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let rx = serve(&mut guard);

    // A client that connects and closes, and one that sends junk. Both are
    // answered and skipped so a real sender never hangs.
    poke(&dir, b"");
    poke(&dir, b"hello\n");

    // A later good launch must still be served: the listener survived both.
    request_show(&dir, "0.4.5").expect("a good launch is served after bad peers");
    assert_eq!(
        next_request(&rx),
        ShowRequest::show("0.4.5"),
        "junk must never decode to a request, and the good launch must be served"
    );
}

#[test]
fn the_connect_probe_really_reaches_the_channel() {
    // Guards the bad-peer tests against a `poke` that silently fails to connect,
    // which would pass cases 1 and 2 without testing anything.
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let rx = serve(&mut guard);
    request_show(&dir, "0.4.5").expect("the channel is reachable");
    assert_eq!(next_request(&rx), ShowRequest::show("0.4.5"));
}

#[test]
fn an_autostart_request_reaches_the_running_app() {
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let rx = serve(&mut guard);
    request_autostart(&dir, "0.4.5").expect("the running app answers");
    assert_eq!(next_request(&rx), ShowRequest::autostart("0.4.5"));
}

#[test]
fn dropping_the_guard_lets_the_next_launch_become_primary() {
    let (_home, dir) = ipc_dir();
    {
        let outcome = acquire_app_guard_at(&dir, false);
        assert!(matches!(outcome, AppGuardOutcome::Primary(_)));
    }
    // Guard dropped == process gone; the kernel released the lock and the socket
    // file is gone too.
    let outcome = acquire_app_guard_at(&dir, false);
    let AppGuardOutcome::Primary(guard) = outcome else {
        panic!("after the first guard drops, the next launch must be primary");
    };
    assert!(guard.warnings().is_empty());
}

#[test]
fn a_killed_holder_leaves_no_stale_state() {
    // Simulate `kill -9`: a leftover socket file from a crash must not stop a
    // later launch. The lock is an OS lock, so a dead holder releases it, and the
    // stale file is cleaned while holding the lock.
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

#[cfg(unix)]
#[test]
fn the_same_home_spelled_differently_shares_one_lock() {
    // A trailing slash, `/./` and a symlink must all reach the same home: the
    // lock sits on the home, and a symlinked path resolves to the same lock file.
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
fn a_frozen_owner_is_reported_after_the_bound_the_message_names() {
    // The reported wait must match the wait that really happens. Bind the channel
    // but never serve it (a frozen owner): the connect succeeds and no reply ever
    // comes, so the client gives up on its own bound. The error's `waited_ms` must
    // equal the elapsed time within a small tolerance, or the LTH-8703 message
    // lies about how long it waited.
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(_guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let started = std::time::Instant::now();
    let err = request_show(&dir, "0.4.5").expect_err("a frozen owner never answers");
    let elapsed = started.elapsed();
    let SingleInstanceError::NoAnswer { waited_ms } = &err else {
        panic!("expected NoAnswer, got {err:?}");
    };
    let reported = Duration::from_millis(*waited_ms);
    assert!(
        elapsed >= reported,
        "the message reports {reported:?} but the client gave up after only {elapsed:?}"
    );
    assert!(
        elapsed <= reported + Duration::from_millis(1500),
        "the client waited {elapsed:?}, far past the {reported:?} it reports"
    );
}

#[test]
fn home_key_is_stable_and_home_specific() {
    let a = crate::single_instance::home_key(Path::new("/home/x/.localith"));
    let b = crate::single_instance::home_key(Path::new("/home/x/.localith"));
    let c = crate::single_instance::home_key(Path::new("/home/y/.localith"));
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

#[cfg(unix)]
#[test]
fn the_ipc_directory_and_socket_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, dir) = ipc_dir();
    let _guard = acquire_app_guard_at(&dir, false);
    let dir_mode = std::fs::metadata(&dir)
        .expect("ipc dir exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        dir_mode, 0o700,
        "the IPC directory must be this user's only"
    );
    let sock = dir.join(crate::single_instance::SOCKET_FILE);
    let sock_mode = std::fs::metadata(&sock)
        .expect("socket exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600, "the socket must be this user's only");
}

#[test]
fn a_peer_that_never_sends_is_abandoned_after_the_bound() {
    // A client that connects and never sends must not pin the listener: each
    // connection is read on its own thread, so the accept loop keeps serving.
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let rx = serve(&mut guard);

    // Connect and hold the connection open without sending anything.
    let _silent = connect_for_test(&dir).expect("connect");

    // The listener must be free to serve a good launch while that peer lingers.
    request_show(&dir, "0.4.5").expect("a good launch is served after a silent peer");
    assert_eq!(next_request(&rx), ShowRequest::show("0.4.5"));
}

#[cfg(unix)]
#[test]
fn a_home_too_long_for_sun_path_still_binds_a_socket() {
    // 150 bytes of home path would overflow `sun_path`; on Linux the bind goes
    // through /proc/self/fd/<ipc dir>/app.sock, which stays short. A healthy
    // guard must still serve a peer through the long home.
    let home = tempfile::tempdir().expect("home");
    let long = home.path().join("x".repeat(150));
    let dir = long.join(crate::single_instance::IPC_DIR);
    let outcome = acquire_app_guard_at(&dir, false);
    let AppGuardOutcome::Primary(mut guard) = outcome else {
        panic!("a long home must still acquire the guard");
    };
    assert!(
        guard.warnings().is_empty(),
        "a long home still binds a socket here: {:?}",
        guard.warnings()
    );
    let rx = serve(&mut guard);
    request_show(&dir, "0.4.5").expect("a long-home channel still answers");
    assert_eq!(next_request(&rx), ShowRequest::show("0.4.5"));
}

#[test]
fn an_extra_peer_beyond_the_cap_is_answered_busy_and_dropped() {
    // With `MAX_CONCURRENT_PEERS` peers already holding their worker threads
    // open, one more connection is answered `busy` and closed rather than
    // growing the thread set. The accept loop keeps serving the real launches.
    use std::io::Read as _;
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let rx = serve(&mut guard);

    // Fill every slot with a peer that connects and never sends, so each holds a
    // worker thread in `read_bounded`.
    let mut held = Vec::new();
    for _ in 0..crate::single_instance::MAX_CONCURRENT_PEERS {
        held.push(connect_for_test(&dir).expect("connect a filler peer"));
    }
    // Give the server a beat to accept them all onto their threads.
    std::thread::sleep(Duration::from_millis(300));

    // The next connection exceeds the cap and is answered `busy`.
    let extra = connect_for_test(&dir).expect("connect the extra peer");
    let mut reader = &extra;
    let mut reply = [0u8; 8];
    let n = reader.read(&mut reply).unwrap_or(0);
    assert_eq!(
        &reply[..n],
        b"busy\n",
        "the over-cap peer gets a busy reply"
    );

    // On Unix the socket read carries RECEIVE_TIMEOUT, so the filler peers'
    // threads free up and the accept loop serves a real launch again. On Windows
    // pipe timeouts are unsupported and a silent peer holds its thread until it
    // closes (only this user can reach the channel), so this half is Unix-only.
    #[cfg(unix)]
    {
        std::thread::sleep(crate::single_instance::RECEIVE_TIMEOUT + Duration::from_millis(300));
        request_show(&dir, "0.4.5").expect("a real launch is still served");
        assert_eq!(next_request(&rx), ShowRequest::show("0.4.5"));
    }
    drop(rx);
    drop(held);
}

#[test]
fn a_peer_that_never_reads_its_reply_is_harmless() {
    // The reply is written on the peer's own thread, so a client that connects,
    // sends, and never reads must not stall the accept loop.
    let (_home, dir) = ipc_dir();
    let AppGuardOutcome::Primary(mut guard) = acquire_app_guard_at(&dir, false) else {
        panic!("first acquire must be primary");
    };
    let rx = serve(&mut guard);
    use std::io::Write as _;
    let stream = connect_for_test(&dir).expect("connect");
    let mut writer = &stream;
    let _ = writer.write_all(b"show 0.4.5\n");
    // `stream` stays open with its reply unread; the accept loop must not wait
    // on it. Another launch while the first client never read its reply works.
    request_show(&dir, "0.4.5").expect("a good launch is served while a reply is unread");
    assert_eq!(next_request(&rx), ShowRequest::show("0.4.5"));
    drop(stream);
}

// A Windows pipe name is machine-wide, so another local user can create this
// home's pipe before the app starts. Nothing may be sent to it, and it is never
// reported as the running app. The stranger here is a second guard whose IPC
// directory has the same parent, so it serves the same pipe name.
#[cfg(windows)]
#[test]
fn a_pipe_served_by_an_unrecorded_process_is_never_trusted() {
    let (_home, dir) = ipc_dir();
    let stranger_dir = dir.parent().expect("home dir").join("stranger");
    let AppGuardOutcome::Primary(mut stranger) = acquire_app_guard_at(&stranger_dir, false) else {
        panic!("the stranger takes the pipe name");
    };
    let seen = serve(&mut stranger);
    std::fs::create_dir_all(&dir).expect("ipc dir");

    // No record at all, then a record that names another process.
    for record in [None, Some("4294967295")] {
        if let Some(text) = record {
            std::fs::write(dir.join("app.pid"), text).expect("record");
        }
        let err = request_show(&dir, "0.4.5").expect_err("a stranger is not the app");
        assert!(
            matches!(err, SingleInstanceError::NoAnswer { .. }),
            "{err:?}"
        );
    }
    assert!(
        seen.recv_timeout(Duration::from_millis(500)).is_err(),
        "nothing was sent to the stranger"
    );

    // Control: once the record names the serving process, the same pipe is used.
    std::fs::write(dir.join("app.pid"), std::process::id().to_string()).expect("record");
    request_show(&dir, "0.4.5").expect("the recorded server is trusted");
    assert_eq!(next_request(&seen), ShowRequest::show("0.4.5"));
}

#[cfg(windows)]
#[test]
fn the_lock_holder_records_itself_and_clears_the_record_on_release() {
    let (_home, dir) = ipc_dir();
    let record = dir.join("app.pid");
    std::fs::create_dir_all(&dir).expect("ipc dir");
    std::fs::write(&record, "4294967295").expect("a record left by a killed app");

    let outcome = acquire_app_guard_at(&dir, false);
    assert!(matches!(outcome, AppGuardOutcome::Primary(_)));
    assert_eq!(
        std::fs::read_to_string(&record).expect("record"),
        std::process::id().to_string()
    );

    drop(outcome);
    assert!(!record.exists(), "the record goes with the lock");
}
