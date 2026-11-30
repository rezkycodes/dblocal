//! The authenticated stop request, against the fake server. Runs on every
//! platform: only the adapter decides where the request is used.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::admin::mongo::tests::{FakeServer, FakeUser};
use crate::engine::{Credential, RunContext};
use crate::model::{AuthMode, Port};
use crate::secret::SecretString;

use super::request_shutdown;

const PASSWORD: &str = "stop-secret-password";

fn server() -> (FakeServer, Arc<AtomicUsize>) {
    let accepted = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&accepted);
    let server = FakeServer::start_with_hook(
        vec![(
            "admin".to_owned(),
            FakeUser {
                password: PASSWORD.to_owned(),
                roles: vec![("root".to_owned(), "admin".to_owned())],
            },
        )],
        Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }),
    );
    (server, accepted)
}

fn context(port: u16, password: Option<&str>) -> RunContext {
    let dir = std::path::PathBuf::from("unused");
    RunContext {
        instance_name: "mongo".to_owned(),
        runtime_dir: dir.clone(),
        data_dir: dir.clone(),
        logs_dir: dir.clone(),
        run_dir: dir,
        port: Port::new(port).expect("port"),
        extra_port: None,
        superuser: "admin".to_owned(),
        auth: AuthMode::Password,
        credential: password.map(|value| Credential::new("admin", SecretString::from(value))),
    }
}

#[test]
fn the_superuser_asks_the_server_to_shut_down() {
    let (server, accepted) = server();

    request_shutdown(&context(server.port(), Some(PASSWORD))).expect("accepted");

    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn a_password_the_server_rejects_is_an_error_that_does_not_quote_it() {
    let (server, accepted) = server();

    let err = request_shutdown(&context(server.port(), Some("stale-secret-password")))
        .expect_err("rejected");

    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    let text = format!("{err:?} {}", err.diagnostic());
    assert!(!text.contains("stale-secret-password"), "{text}");
}

#[test]
fn without_a_readable_password_nothing_is_asked() {
    let (server, accepted) = server();

    request_shutdown(&context(server.port(), None)).expect_err("no credential");

    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[test]
fn an_unreachable_server_is_an_error() {
    // Bind then drop, so nothing listens on the port.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();

    request_shutdown(&context(port, Some(PASSWORD))).expect_err("nothing listens");
}
