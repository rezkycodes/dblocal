//! Behavioural tests for every command against the in-memory mock service.
//!
//! The mock is the real `DblService`, so a handler that works here works against
//! `LocalService` too. The tests are split by theme so a failure names the
//! behaviour it covers:
//!
//! - `inspect`  — `list`, `status`, `uri`, `logs`, formatters, the exit table
//! - `lifecycle` — `create`, `start`, `stop`, `delete`
//! - `races`    — the F-CLI-02 AC3 start race and the cross-process wait
//! - `statuses` — the `(command, concrete status)` exit table from `cli.md`

#![cfg(test)]

mod config;
mod db_drop;
mod inspect;
mod lifecycle;
mod races;
mod runtime;
mod service_admin;
mod statuses;

use localith_core::model::{
    AuthMode, EngineKey, InstanceId, InstanceName, InstanceSpec, InstanceStatus, Port,
};
use localith_core::service::mock::MockService;
use localith_core::service::{DblService, UriFormat};

use crate::cli::{Command, EXIT_BAD_ARGS, EXIT_GENERAL, EXIT_NOT_FOUND, EXIT_OK};
use crate::commands::{Ctx, dispatch};
use crate::output;

fn spec(name: &str, engine: EngineKey, version: &str, port: u16) -> InstanceSpec {
    InstanceSpec::new(
        InstanceName::new(name).expect("name"),
        engine,
        version,
        Some(Port::new(port).expect("port")),
        AuthMode::Password,
    )
    .expect("spec")
}

/// The same spec with [`AuthMode::None`], i.e. `create --no-password`.
fn no_password_spec(name: &str, engine: EngineKey, version: &str, port: u16) -> InstanceSpec {
    InstanceSpec::new(
        InstanceName::new(name).expect("name"),
        engine,
        version,
        Some(Port::new(port).expect("port")),
        AuthMode::None,
    )
    .expect("spec")
}

/// A mock holding one running PostgreSQL instance named `app`.
fn seeded_app() -> (MockService, InstanceId) {
    let service = MockService::deterministic();
    let view = service.seed_instance(
        spec("app", EngineKey::Postgresql, "17.4", 5432),
        InstanceStatus::Running,
    );
    (service, view)
}

fn run_cmd(service: &dyn DblService, cmd: &Command, interactive: bool) -> (u8, String, String) {
    run_cmd_with(service, cmd, interactive, &|| None)
}

fn run_cmd_with(
    service: &dyn DblService,
    cmd: &Command,
    interactive: bool,
    confirm: &dyn Fn() -> Option<String>,
) -> (u8, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut ctx = Ctx {
        service,
        out: &mut out,
        err: &mut err,
        is_interactive: interactive,
        stdout_is_tty: false,
        stderr_is_tty: false,
        confirm,
    };
    let code = dispatch(&mut ctx, cmd);
    (
        code,
        String::from_utf8_lossy(&out).to_string(),
        String::from_utf8_lossy(&err).to_string(),
    )
}

fn assert_no_secret(code: u8, out: &str, err: &str, secret: &str) {
    assert!(
        !out.contains(secret),
        "stdout leaked secret on exit {code}: {out}"
    );
    assert!(
        !err.contains(secret),
        "stderr leaked secret on exit {code}: {err}"
    );
}

/// Runs `start`/`stop` on its own thread and fails the test if it has not
/// finished within `limit`, so a command that waits for a timeout is a red test
/// rather than a hang of the whole test binary.
pub(super) fn within(
    limit: std::time::Duration,
    service: std::sync::Arc<dyn DblService>,
    cmd: Command,
) -> (u8, String) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = run_cmd(service.as_ref(), &cmd, false);
        let _ = tx.send((result.0, result.2));
    });
    match rx.recv_timeout(limit) {
        Ok(result) => result,
        Err(_) => panic!("the command did not return within {limit:?}; a timeout was ignored"),
    }
}
