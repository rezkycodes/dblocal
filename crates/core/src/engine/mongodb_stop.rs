//! Ends the temporary `mongod` that creates an instance's first user.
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
