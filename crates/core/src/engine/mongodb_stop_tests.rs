//! Stopping the temporary first-user server, against the fake MongoDB server.
//!
//! The "process" is a shell that lives until its stdin closes, so a test can
//! make it exit exactly when the fake accepts `shutdown`, and it can never
//! outlive the test binary (the pipe closes with it).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::{TempDir, tempdir};

use super::*;
use crate::admin::mongo::tests::{FakeServer, FakeUser, ShutdownHook};

/// Long and hyphenated, so it cannot appear in an error text by chance.
const SENTINEL_PASSWORD: &str = "bootstrap-sentinel-password-7d1e";
const SUPERUSER: &str = "admin";
/// Long enough for a shell to exit on a loaded machine.
const GRACE: Duration = Duration::from_secs(10);
/// For the cases where the process is expected to outlive the grace period.
const SHORT_GRACE: Duration = Duration::from_millis(600);

type Stdin = Arc<Mutex<Option<ChildStdin>>>;

/// A process that exits with `code` once its stdin closes.
fn server_process(code: i32) -> (Child, Stdin) {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("while read -r _; do :; done; exit {code}"))
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn shell");
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    (child, stdin)
}

/// A fake that lets the process exit when it accepts `shutdown`.
fn fake_that_exits(password: &str, stdin: &Stdin) -> FakeServer {
    let stdin = Arc::clone(stdin);
    fake(
        password,
        Arc::new(move || drop(stdin.lock().expect("lock").take())),
    )
}

fn fake(password: &str, hook: ShutdownHook) -> FakeServer {
    FakeServer::start_with_hook(
        vec![(
            SUPERUSER.to_owned(),
            FakeUser {
                password: password.to_owned(),
                roles: vec![("root".to_owned(), "admin".to_owned())],
            },
        )],
        hook,
    )
}

fn stop(child: &mut Child, port: u16, log_dir: &TempDir, grace: Duration) -> Result<()> {
    let password = SecretString::from(SENTINEL_PASSWORD);
    let target = bootstrap_target(port, SUPERUSER, &password).expect("target");
    stop_bootstrap(child, target, &log_dir.path().join("mongod.log"), grace)
}

/// The failure text, after checking the process was reaped and nothing leaked.
fn failure(child: &mut Child, outcome: Result<()>) -> String {
    let error = outcome.expect_err("a failed clean shutdown must be reported");
    assert!(
        child.try_wait().expect("wait").is_some(),
        "no orphan process may be left"
    );
    let text = format!("{error} {error:?}");
    assert!(!text.contains(SENTINEL_PASSWORD), "password leaked: {text}");
    text
}

#[test]
fn an_authenticated_shutdown_ends_the_server_without_a_kill() {
    let dir = tempdir().expect("tempdir");
    let (mut child, stdin) = server_process(0);
    let server = fake_that_exits(SENTINEL_PASSWORD, &stdin);
    let started = Instant::now();

    stop(&mut child, server.port(), &dir, GRACE).expect("clean shutdown");

    assert!(
        started.elapsed() < GRACE,
        "the server must exit on request, not after the grace period"
    );
    let status = child.try_wait().expect("wait").expect("exited");
    assert!(status.success(), "exit status {status}");
}

#[test]
fn a_rejected_shutdown_is_reported_and_the_process_is_killed_at_once() {
    let dir = tempdir().expect("tempdir");
    std::fs::write(dir.path().join("mongod.log"), "last-log-line\n").expect("log");
    let (mut child, stdin) = server_process(0);
    // The server knows another password, so authentication fails.
    let server = fake_that_exits("another-password", &stdin);
    let started = Instant::now();

    let outcome = stop(&mut child, server.port(), &dir, GRACE);
    let text = failure(&mut child, outcome);

    assert!(started.elapsed() < GRACE, "waiting cannot help a refusal");
    assert!(text.contains("did not shut down cleanly"), "{text}");
    assert!(text.contains("LTH-8116"), "{text}");
    assert!(text.contains("last-log-line"), "{text}");
}

#[test]
fn a_server_that_accepts_but_never_exits_is_killed_and_reported() {
    let dir = tempdir().expect("tempdir");
    let (mut child, _stdin) = server_process(0);
    let server = fake(SENTINEL_PASSWORD, Arc::new(|| {}));

    let outcome = stop(&mut child, server.port(), &dir, SHORT_GRACE);
    let text = failure(&mut child, outcome);

    assert!(text.contains("still running"), "{text}");
}

#[test]
fn a_non_zero_exit_is_not_a_clean_shutdown() {
    let dir = tempdir().expect("tempdir");
    let (mut child, stdin) = server_process(3);
    let server = fake_that_exits(SENTINEL_PASSWORD, &stdin);

    let outcome = stop(&mut child, server.port(), &dir, GRACE);
    let text = failure(&mut child, outcome);

    assert!(text.contains('3'), "{text}");
}
