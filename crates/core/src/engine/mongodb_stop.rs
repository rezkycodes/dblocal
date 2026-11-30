//! Asking `mongod` to exit with the `shutdown` command: for the temporary
//! server that creates an instance's first user, and for a running instance on
//! Windows.
//!
//! The server is asked to exit with the `shutdown` command over a connection
//! authenticated as the user that was just created. Once a user exists the
//! localhost exception is closed, so an unauthenticated `shutdown` is refused
//! (code 13). The command is used instead of a process signal because it behaves
//! the same on every platform: Windows has no `SIGTERM`, and terminating
//! `mongod.exe` there is a hard kill that leaves `mongod.lock` set.
//!
//! A clean shutdown means the process exited by itself with status 0. Anything
//! else is an error, so `create` fails and rolls the new instance back instead
//! of reporting success over a server that had to be killed. The process is
//! always reaped before this module returns.
//!
//! The password travels only inside the SCRAM exchange on the loopback socket;
//! [`crate::admin::AdminError`] carries no payload, so no error text can hold it.

use std::path::Path;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use crate::admin::mongo::{MongoAdmin, MongoTarget};
use crate::consts;
use crate::engine::RunContext;
use crate::engine::mongodb::{io_engine, read_log_tail};
use crate::error::{DblError, Result};
use crate::secret::SecretString;

/// Lines of the server log quoted when the shutdown fails.
const LOG_TAIL_LINES: usize = 40;

/// The authenticated target for the temporary server on `port`.
pub(crate) fn bootstrap_target(
    port: u16,
    superuser: &str,
    password: &SecretString,
) -> Result<MongoTarget> {
    MongoTarget::new(port, superuser, password.clone()).map_err(|error| DblError::Engine {
        reason: format!("could not build the MongoDB bootstrap target: {error}"),
    })
}

/// Asks a running instance to shut down, as its superuser.
///
/// Used where signalling `mongod` is a hard kill. Success means the server
/// accepted the request; the caller waits for the process to exit and
/// terminates it if it does not.
///
/// # Errors
///
/// [`DblError::Engine`] when there is no readable password, or the server cannot
/// be reached or rejects the request. The text never holds the password.
pub(crate) fn request_shutdown(ctx: &RunContext) -> Result<()> {
    let credential = ctx.credential.as_ref().ok_or_else(|| DblError::Engine {
        reason: "no readable superuser password, so mongod cannot be asked to shut down".to_owned(),
    })?;
    let timeout = Duration::from_secs(consts::STOP_REQUEST_TIMEOUT_SECS);
    let target = MongoTarget::new(
        ctx.port.get(),
        credential.username.clone(),
        credential.password.clone(),
    )
    .map_err(request_failed)?
    .with_timeouts(timeout, timeout);
    MongoAdmin::new(target).shutdown().map_err(request_failed)
}

fn request_failed(error: crate::admin::AdminError) -> DblError {
    DblError::Engine {
        reason: format!("the MongoDB shutdown request failed: {error}"),
    }
}

/// Shuts the temporary server down and waits up to `grace` for it to exit.
///
/// `log` is the server's log file; its last lines go into the error because the
/// rollback removes the file together with the instance.
///
/// # Errors
///
/// [`DblError::Engine`] when the process did not exit by itself with status 0.
/// It is killed first if it was still running, so no process is left behind.
pub(crate) fn stop_bootstrap(
    child: &mut Child,
    target: MongoTarget,
    log: &Path,
    grace: Duration,
) -> Result<()> {
    let request = MongoAdmin::new(target).shutdown();
    // A refused or undeliverable request will not make the server exit, so
    // there is nothing to wait for; the exit status is still checked once.
    let wait = if request.is_ok() {
        grace
    } else {
        Duration::ZERO
    };
    let cause = match wait_for_exit(child, wait)? {
        Some(status) if status.success() => return Ok(()),
        Some(status) => format!("it exited with {status}"),
        None => {
            child.kill().map_err(io_engine)?;
            child.wait().map_err(io_engine)?;
            match request {
                Ok(()) => format!(
                    "it was still running after {} seconds and was killed",
                    grace.as_secs()
                ),
                Err(error) => format!("the shutdown request failed: {error}; it was killed"),
            }
        }
    };
    Err(DblError::Engine {
        reason: format!(
            "the temporary mongod that created the first user did not shut down cleanly: \
             {cause}. The instance was not created; run create again.\n{}",
            read_log_tail(log, LOG_TAIL_LINES)
        ),
    })
}

/// The exit status of `child`, or `None` if it still runs after `limit`.
fn wait_for_exit(child: &mut Child, limit: Duration) -> Result<Option<ExitStatus>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().map_err(io_engine)? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(consts::HEALTH_CHECK_POLL_MS));
    }
}

#[cfg(all(test, unix))]
#[path = "mongodb_stop_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mongodb_shutdown_tests.rs"]
mod shutdown_tests;
