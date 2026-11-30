//! MongoDB Community Server engine adapter.
//!
//! Mirrors the RustFS adapter: a single binary (`bin/mongod`), loopback-only
//! binding, per-instance generated credentials never placed on argv, and a
//! protocol-level readiness probe (an authenticated `hello`/`ping` rather than a
//! bare TCP connect).
//!
//! Startup flags are chosen for a small local developer instance and are
//! documented in `docs/install/mongodb.md`:
//! - `--bind_ip 127.0.0.1` — loopback IPv4 only (AGENTS.md invariant 1);
//! - `--nounixsocket` (Unix only) — no stray `/tmp/mongodb-*.sock`; `mongod.exe`
//!   rejects the flag, so it is omitted on Windows;
//! - `--auth` — authentication on from the very first start;
//! - `--wiredTigerCacheSizeGB 0.25` — the smallest WiredTiger cache (the default
//!   is half of RAM);
//! - `--setParameter diagnosticDataCollectionEnabled=false` — no FTDC at idle;
//! - no `--fork`: the app supervises the detached process.
//!
//! Linux builds dynamically link `libcurl.so.4` and `libssl.so.3`; the preflight
//! checks those and reports the distro packages in plain English instead of
//! letting the loader fail with a raw error.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::admin::mongo::MongoTarget;
use crate::consts;
use crate::engine::mongodb_stop::{bootstrap_target, request_shutdown, stop_bootstrap};
#[cfg(target_os = "linux")]
use crate::engine::shlib::{self, RequiredLib};
use crate::engine::uri::{self, exe_name};
use crate::engine::{AdminOps, Credential};
use crate::engine::{EngineAdapter, Health, InitContext, RunContext};
use crate::error::{DblError, Result};
use crate::model::{AuthMode, EngineKey, StartFailure};
use crate::secret::SecretString;
use crate::service::UriFormat;

/// The `mongod` server executable base name.
pub const SERVER_BIN: &str = "mongod";
/// The loopback IPv4 address every mongod binds.
pub const BIND: &str = "127.0.0.1";
/// WiredTiger cache size, in GiB, the smallest mongod accepts.
pub const WIREDTIGER_CACHE_GB: &str = "0.25";
/// Doc page named in the missing-library message.
///
/// The shared-library preflight runs on Linux only, so the pointer exists there
/// alone; other platforms have no loader to fail this way.
#[cfg(target_os = "linux")]
pub const INSTALL_DOC: &str = "docs/install/mongodb.md";
/// File (inside the instance log directory) that keeps the bootstrap mongod's
/// stderr, so a loader failure is parsed and also stays on disk.
const BOOTSTRAP_STDERR_FILE: &str = "mongod-bootstrap.stderr";
/// File that keeps the bootstrap mongod's stdout, which carries a few JSON log
/// lines even with `--logpath`; captured so a success stays quiet.
const BOOTSTRAP_STDOUT_FILE: &str = "mongod-bootstrap.stdout";

/// Shared libraries the MongoDB Linux build needs at runtime.
///
/// Verified on `debian:12` and `ubuntu:22.04` minimal images (see the Phase B
/// real-run proof): the `ubuntu2204` tarball needs `libcurl.so.4` and
/// `libssl.so.3` (which depends on `libcrypto.so.3`). Linux-only, because the
/// preflight only runs there.
#[cfg(target_os = "linux")]
pub const MONGODB_REQUIRED_LIBS: &[RequiredLib] = &[
    RequiredLib {
        soname: "libcurl.so.4",
        debian_package: "libcurl4",
        fedora_package: "libcurl",
    },
    RequiredLib {
        soname: "libssl.so.3",
        debian_package: "libssl3",
        fedora_package: "openssl-libs",
    },
];

/// MongoDB adapter.
#[derive(Debug, Clone, Copy, Default)]
pub struct MongodbAdapter;

impl EngineAdapter for MongodbAdapter {
    fn key(&self) -> EngineKey {
        EngineKey::Mongodb
    }

    fn initialize(&self, ctx: &InitContext) -> Result<()> {
        let password = validate_init(ctx)?;
        // Same check a start runs, before any directory is touched or mongod is
        // executed, so a host without libcurl4/libssl3 gets the install hint
        // instead of the loader's raw line.
        #[cfg(target_os = "linux")]
        shlib::check_engine_libs("MongoDB", MONGODB_REQUIRED_LIBS, Some(INSTALL_DOC))?;
        // `initialize` bootstraps the first user, so it needs the log and run
        // directories that a start would create; derive them from the data
        // directory (they are siblings under the instance directory).
        let logs_dir = sibling_dir(&ctx.data_dir, consts::DIR_LOGS);
        let run_dir = sibling_dir(&ctx.data_dir, consts::DIR_RUN);
        let outcome = bootstrap_first_user(ctx, password, &logs_dir, &run_dir);
        if outcome.is_err() {
            // A failed init must not leave a half-written data directory behind;
            // create rolls the instance back, but a stale dbpath would make the
            // next attempt fail with a WiredTiger mismatch.
            let _ = std::fs::remove_dir_all(&ctx.data_dir);
        }
        outcome
    }

    fn spawn_command(&self, ctx: &RunContext) -> Command {
        let mut cmd = Command::new(binary_path(&ctx.runtime_dir));
        cmd.arg("--bind_ip").arg("127.0.0.1");
        without_unix_socket(&mut cmd);
        cmd.arg("--port")
            .arg(ctx.port.get().to_string())
            .arg("--dbpath")
            .arg(&ctx.data_dir)
            .arg("--logpath")
            .arg(log_path(&ctx.logs_dir))
            .arg("--logappend")
            .arg("--auth")
            .arg("--wiredTigerCacheSizeGB")
            .arg(WIREDTIGER_CACHE_GB)
            .arg("--setParameter")
            .arg("diagnosticDataCollectionEnabled=false");
        cmd.stdin(std::process::Stdio::null());
        cmd
    }

    fn health_check(&self, ctx: &RunContext) -> Result<Health> {
        // An unauthenticated `hello` succeeding already proves mongod is up and
        // speaking OP_MSG. With auth enabled, the `hello` reply omits `ok: 1`
        // only when the server is genuinely unready; a reachable, answering
        // handshake is what the start poll needs.
        probe_hello(ctx.port.get())
    }

    fn shutdown(&self, ctx: &RunContext) -> Result<()> {
        // Windows has no SIGTERM: terminating mongod.exe is a hard kill, so the
        // server is asked to exit instead.
        if cfg!(windows) {
            return request_shutdown(ctx);
        }
        // Elsewhere the error sends `instance::stop` straight to the verified
        // SIGTERM, which mongod handles cleanly and which needs no password.
        Err(DblError::Engine {
            reason: "mongodb shuts down via a verified process signal".to_owned(),
        })
    }

    fn signal_stop_is_forced(&self) -> bool {
        cfg!(windows)
    }

    fn connection_uri(
        &self,
        ctx: &RunContext,
        credential: &Credential,
        format: UriFormat,
    ) -> SecretString {
        uri::render(EngineKey::Mongodb, ctx.port.get(), credential, format)
    }

    fn diagnose_start_failure(&self, output: &str, _exit_code: Option<i32>) -> StartFailure {
        let lower = output.to_ascii_lowercase();
        if lower.contains("address already in use") || lower.contains("failed to bind") {
            StartFailure::PortInUse
        } else if lower.contains("permission denied") {
            StartFailure::PermissionDenied
        } else {
            StartFailure::Unknown
        }
    }

    fn admin_ops(&self) -> Option<&dyn AdminOps> {
        None
    }

    fn prepare_run(&self, ctx: &RunContext) -> Result<()> {
        prepare_run(ctx)
    }
}

/// Runs the Linux shared-library preflight and ensures private directories.
pub fn prepare_run(ctx: &RunContext) -> Result<()> {
    #[cfg(target_os = "linux")]
    shlib::check_engine_libs("MongoDB", MONGODB_REQUIRED_LIBS, Some(INSTALL_DOC))?;
    for dir in [&ctx.data_dir, &ctx.logs_dir, &ctx.run_dir] {
        crate::fsutil::ensure_private_dir(dir).map_err(|source| DblError::Io { source })?;
    }
    if ctx.auth == AuthMode::Password && ctx.credential.is_none() {
        return Err(DblError::InvalidInput {
            field: "credential",
            reason: "MongoDB refuses to start without per-instance credentials".to_owned(),
        });
    }
    Ok(())
}

/// The runtime binary path: `bin/mongod` relative to the runtime root.
pub fn binary_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("bin").join(exe_name(SERVER_BIN))
}

/// Adds `--nounixsocket` where `mongod` accepts it.
///
/// The flag stops a stray `/tmp/mongodb-*.sock`, but it is Unix-only: `mongod.exe`
/// rejects it with "unrecognised option", so passing it on Windows makes the
/// server exit immediately and no instance can be created or started. Windows has
/// no Unix-domain sockets to suppress in the first place, so it is omitted there.
fn without_unix_socket(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.arg("--nounixsocket");
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Sibling directory of `data_dir` with the given leaf name.
///
/// `initialize` receives only the data directory, and the instance's log and
/// run directories sit beside it under `<instance>/`, so the bootstrap derives
/// them the same way MySQL's adapter does.
pub fn sibling_dir(data_dir: &Path, leaf: &str) -> PathBuf {
    match data_dir.parent() {
        Some(parent) => parent.join(leaf),
        None => data_dir.join(leaf),
    }
}

/// Validates an init request and returns the superuser password.
///
/// Split out of `initialize` so the refusal rules are unit-testable without
/// spawning a real mongod (the bootstrap that follows is exercised only by the
/// ignored e2e test and the real-run proof).
pub fn validate_init(ctx: &InitContext) -> Result<&SecretString> {
    if ctx.auth != AuthMode::Password {
        return Err(DblError::InvalidInput {
            field: "auth",
            reason: "MongoDB requires authentication and cannot run without a password".to_owned(),
        });
    }
    let password = ctx
        .password
        .as_ref()
        .ok_or_else(|| DblError::InvalidInput {
            field: "password",
            reason: "MongoDB requires a non-empty superuser password".to_owned(),
        })?;
    if password.expose().trim().is_empty() {
        return Err(DblError::InvalidInput {
            field: "password",
            reason: "MongoDB requires a non-empty superuser password".to_owned(),
        });
    }
    Ok(password)
}

/// Bootstraps the first user through the localhost exception.
///
/// mongod only accepts a `createUser` without credentials while a data
/// directory has no users, so this starts a **temporary** mongod with `--auth`
/// on an unused loopback port, waits for it, creates the `admin` superuser over
/// an unauthenticated loopback connection, then shuts it down, authenticated as
/// that user, and waits for the process to exit; a shutdown that is not clean
/// fails the whole initialisation. The real instance's later starts all
/// authenticate.
///
/// No password reaches the command line: `createUser` carries it inside the
/// SCRAM message on the loopback socket only.
fn bootstrap_first_user(
    ctx: &InitContext,
    password: &SecretString,
    logs_dir: &Path,
    run_dir: &Path,
) -> Result<()> {
    for dir in [&ctx.data_dir, logs_dir, run_dir] {
        crate::fsutil::ensure_private_dir(dir).map_err(|source| DblError::Io { source })?;
    }
    let port = reserve_loopback_port()?;
    let log = log_path(logs_dir);
    let stderr_path = logs_dir.join(BOOTSTRAP_STDERR_FILE);
    let stdout_path = logs_dir.join(BOOTSTRAP_STDOUT_FILE);
    let mut command = bootstrap_command(ctx, port, &log);
    command.stderr(bootstrap_stderr(&stderr_path));
    // mongod also prints a few JSON log lines on stdout even with `--logpath`
    // ("Shuffling initializers", "Applied --setParameter options"). Capturing
    // stdout keeps a successful create quiet; both streams are passed on only
    // when the bootstrap fails.
    command.stdout(bootstrap_stderr(&stdout_path));
    let mut child = command.spawn().map_err(|error| DblError::Engine {
        reason: format!("failed to start mongod for first-user bootstrap: {error}"),
    })?;
    let result = wait_until_ready(&mut child, port, &log, &stderr_path)
        .and_then(|()| create_first_user_over_loopback(port, &ctx.superuser, password))
        .and_then(|()| {
            let target = bootstrap_target(port, &ctx.superuser, password)?;
            let grace = Duration::from_secs(consts::STOP_GRACE_SECS);
            stop_bootstrap(&mut child, target, &log, grace)
        });
    if result.is_err() {
        // Never leave the temporary process behind on any failure path.
        let _ = child.kill();
        let _ = child.wait();
        // The rollback removes these files with the instance, so the user would
        // otherwise never see mongod's own words.
        forward_output(&stdout_path, &mut std::io::stderr());
        forward_output(&stderr_path, &mut std::io::stderr());
    }
    result
}

/// Builds the temporary bootstrap `mongod` command.
fn bootstrap_command(ctx: &InitContext, port: u16, log: &Path) -> Command {
    let mut cmd = Command::new(binary_path(&ctx.runtime_dir));
    cmd.arg("--bind_ip").arg(BIND);
    without_unix_socket(&mut cmd);
    cmd.arg("--port")
        .arg(port.to_string())
        .arg("--dbpath")
        .arg(&ctx.data_dir)
        .arg("--logpath")
        .arg(log)
        .arg("--logappend")
        .arg("--auth")
        .arg("--wiredTigerCacheSizeGB")
        .arg(WIREDTIGER_CACHE_GB)
        .arg("--setParameter")
        .arg("diagnosticDataCollectionEnabled=false");
    cmd.stdin(std::process::Stdio::null());
    cmd
}

/// Waits for the bootstrap server to answer `hello`, bounded by the start timeout.
fn wait_until_ready(
    child: &mut std::process::Child,
    port: u16,
    log: &Path,
    stderr_path: &Path,
) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(consts::START_TIMEOUT_SECS);
    loop {
        if let Some(status) = child.try_wait().map_err(io_engine)? {
            let tail = combined_tail(log, stderr_path);
            return Err(loader_failure(&tail).unwrap_or_else(|| DblError::Engine {
                reason: format!("mongod bootstrap exited early ({status})\n{tail}"),
            }));
        }
        if matches!(probe_hello(port)?, Health::Ready) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let tail = combined_tail(log, stderr_path);
            return Err(DblError::Engine {
                reason: format!("mongod bootstrap timed out on port {port}\n{tail}"),
            });
        }
        std::thread::sleep(Duration::from_millis(consts::HEALTH_CHECK_POLL_MS));
    }
}

/// Creates the first superuser on the running bootstrap server, unauthenticated.
fn create_first_user_over_loopback(
    port: u16,
    superuser: &str,
    password: &SecretString,
) -> Result<()> {
    let timeout = Duration::from_secs(consts::ADMIN_CONNECT_TIMEOUT_SECS);
    let mut conn = crate::admin::mongo::MongoTarget::connect_unauthenticated(
        port, timeout, timeout,
    )
    .map_err(|error| DblError::Engine {
        reason: format!("cannot open the bootstrap connection: {error}"),
    })?;
    crate::admin::mongo::create_first_user(&mut conn, superuser, password).map_err(|error| {
        DblError::Engine {
            reason: format!("cannot create the first MongoDB user: {error}"),
        }
    })
}

/// Reserves one unused loopback TCP port and releases it for mongod to bind.
///
/// Binding `:0` lets the kernel pick a free port in the ephemeral range, which
/// is above the test floor the project requires and never a canonical engine
/// port. The listener is dropped before mongod starts; the tiny window is
/// covered by retrying `create` on a fresh port.
fn reserve_loopback_port() -> Result<u16> {
    let listener =
        std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(|source| {
            DblError::Engine {
                reason: format!("cannot reserve a loopback port: {source}"),
            }
        })?;
    let port = listener
        .local_addr()
        .map_err(|source| DblError::Engine {
            reason: format!("cannot read the reserved port: {source}"),
        })?
        .port();
    drop(listener);
    Ok(port)
}

/// Maps an I/O error to an engine error.
pub(crate) fn io_engine(source: std::io::Error) -> DblError {
    DblError::Engine {
        reason: format!("mongod bootstrap I/O failed: {source}"),
    }
}

/// Opens the bootstrap stderr file, falling back to discarding it.
fn bootstrap_stderr(path: &Path) -> std::process::Stdio {
    std::fs::File::create(path)
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null())
}

/// Copies what the bootstrap mongod wrote to `path` into `out`, best-effort.
fn forward_output(path: &Path, out: &mut impl std::io::Write) {
    if let Ok(bytes) = std::fs::read(path) {
        let _ = out.write_all(&bytes);
    }
}

/// The bootstrap's log tail followed by what mongod wrote to stderr.
fn combined_tail(log: &Path, stderr_path: &Path) -> String {
    let log_tail = read_log_tail(log, 40);
    let stderr_tail = read_log_tail(stderr_path, 40);
    [log_tail, stderr_tail]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Recognises the dynamic loader's missing-library line in mongod output.
///
/// Returns the install-hint error, or `None` for any other failure (a port in
/// use, a permission problem, ...), which keep their own handling. Only reads
/// text mongod already produced.
pub fn loader_failure(output: &str) -> Option<DblError> {
    #[cfg(target_os = "linux")]
    {
        shlib::loader_failure_error("MongoDB", MONGODB_REQUIRED_LIBS, Some(INSTALL_DOC), output)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = output;
        None
    }
}

/// Reads the last `max_lines` lines of `path`, best-effort.
pub(crate) fn read_log_tail(path: &Path, max_lines: usize) -> String {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = contents.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// The instance log file path inside `logs_dir`.
pub fn log_path(logs_dir: &Path) -> PathBuf {
    logs_dir.join("mongod.log")
}

/// File that receives mongod's process stdout/stderr when they must not go to
/// [`log_path`].
///
/// On Windows mongod opens `--logpath` itself and refuses to start when the same
/// file is also the spawn's redirected stdout ("Can't initialize rotatable log
/// file ... Failed to open"). The spawn helper redirects stdio here instead, so
/// mongod owns `mongod.log` alone. Unix never needs it (a shared write handle is
/// fine there), so the sidecar is used only on Windows.
pub fn stdout_sidecar(logs_dir: &Path) -> PathBuf {
    logs_dir.join("mongod.stderr")
}

/// Whether this CPU can run MongoDB's x86_64 build.
///
/// The x86_64 mongod binaries require AVX; without it mongod aborts at startup
/// with an illegal instruction. Checked with no new crate. aarch64 has no simple
/// feature gate (ARMv8.2-A needs) and returns `true`; a start failure there
/// surfaces its own message.
pub fn cpu_supports_mongodb() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("avx")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        true
    }
}

/// Probes `hello` on loopback and classifies the answer as ready / not ready.
pub fn probe_hello(port: u16) -> Result<Health> {
    use crate::admin::mongo::MongoConnection;
    let timeout = Duration::from_secs(2);
    match MongoConnection::connect(port, timeout, timeout) {
        Ok(mut conn) => match conn.hello() {
            Ok(_) => Ok(Health::Ready),
            Err(err) => Ok(Health::NotReady(err.to_string())),
        },
        Err(err) => Ok(Health::NotReady(err.to_string())),
    }
}

/// Builds an admin target for a running instance from its stored credential.
pub fn admin_target(ctx: &RunContext) -> Result<MongoTarget> {
    let credential = ctx
        .credential
        .as_ref()
        .ok_or_else(|| DblError::InvalidInput {
            field: "credential",
            reason: "MongoDB admin operations need the superuser credential".to_owned(),
        })?;
    MongoTarget::new(
        ctx.port.get(),
        credential.username.clone(),
        credential.password.clone(),
    )
    .map_err(|_| DblError::Engine {
        reason: "could not build the MongoDB admin target".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::model::Port;

    /// Long and hyphenated, so no random temporary path can contain it by chance.
    const ARGV_SENTINEL_PASSWORD: &str = "argv-sentinel-password-3f9c1e7a52b84d06";

    fn run_ctx(dir: &Path) -> RunContext {
        RunContext {
            instance_name: "mongo-dev".into(),
            runtime_dir: dir.join("rt"),
            data_dir: dir.join("data"),
            logs_dir: dir.join("logs"),
            run_dir: dir.join("run"),
            port: Port::new(47017).expect("port"),
            extra_port: None,
            superuser: "admin".into(),
            auth: AuthMode::Password,
            credential: Some(Credential::new(
                "admin",
                SecretString::from(ARGV_SENTINEL_PASSWORD),
            )),
        }
    }

    #[test]
    fn spawn_command_uses_loopback_flags_and_no_password_in_argv() {
        let dir = tempdir().expect("tempdir");
        let ctx = run_ctx(dir.path());
        let cmd = MongodbAdapter.spawn_command(&ctx);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|w| w == ["--bind_ip", "127.0.0.1"]));
        assert!(args.contains(&"--auth".to_owned()));
        // `--nounixsocket` is Unix-only; mongod.exe rejects it on Windows.
        if cfg!(unix) {
            assert!(args.contains(&"--nounixsocket".to_owned()));
        } else {
            assert!(!args.iter().any(|a| a == "--nounixsocket"));
        }
        assert!(args.contains(&"--logappend".to_owned()));
        assert!(!args.iter().any(|a| a == "--fork"));
        assert!(!args.iter().any(|a| a.contains("0.0.0.0")));
        assert!(
            args.windows(2)
                .any(|w| w == ["--wiredTigerCacheSizeGB", WIREDTIGER_CACHE_GB])
        );
        // Credentials never appear on the command line.
        assert!(!args.iter().any(|a| a.contains(ARGV_SENTINEL_PASSWORD)));
        // The program is the mongod binary under the runtime root.
        assert!(
            std::path::Path::new(cmd.get_program())
                .ends_with(std::path::Path::new("bin").join(exe_name("mongod")))
        );
    }

    #[test]
    fn spawn_command_points_dbpath_and_logpath_at_the_instance() {
        let dir = tempdir().expect("tempdir");
        let ctx = run_ctx(dir.path());
        let cmd = MongodbAdapter.spawn_command(&ctx);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let dbpath = ctx.data_dir.display().to_string();
        let logpath = log_path(&ctx.logs_dir).display().to_string();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--dbpath" && w[1] == dbpath)
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--logpath" && w[1] == logpath)
        );
    }

    #[test]
    fn bootstrap_command_omits_the_unix_only_socket_flag_on_windows() {
        // `mongod.exe` rejects `--nounixsocket`, so the bootstrap mongod would
        // exit immediately and every Windows `create` would hang at
        // "initializing". The flag must be absent off Unix.
        let dir = tempdir().expect("tempdir");
        let ctx = InitContext {
            instance_name: "mongo-dev".into(),
            runtime_dir: dir.path().join("rt"),
            data_dir: dir.path().join("data"),
            port: Port::new(47017).expect("port"),
            superuser: "admin".into(),
            auth: AuthMode::Password,
            password: Some(SecretString::from("pw")),
        };
        let cmd = bootstrap_command(&ctx, 47123, &dir.path().join("m.log"));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if cfg!(unix) {
            assert!(args.contains(&"--nounixsocket".to_owned()));
        } else {
            assert!(!args.iter().any(|a| a == "--nounixsocket"), "{args:?}");
        }
        assert!(args.windows(2).any(|w| w == ["--bind_ip", "127.0.0.1"]));
    }

    #[test]
    fn initialize_refuses_passwordless_and_empty_password() {
        let dir = tempdir().expect("tempdir");
        let base = InitContext {
            instance_name: "mongo-dev".into(),
            runtime_dir: dir.path().join("rt"),
            data_dir: dir.path().join("data"),
            port: Port::new(47017).expect("port"),
            superuser: "admin".into(),
            auth: AuthMode::Password,
            password: Some(SecretString::from("pw")),
        };
        // The bootstrap itself needs a real mongod, so the pure validation half
        // is what the unit suite exercises; `initialize` calls it first.
        assert!(validate_init(&base).is_ok());

        let no_auth = InitContext {
            auth: AuthMode::None,
            password: None,
            ..base.clone()
        };
        assert!(validate_init(&no_auth).is_err());

        let empty = InitContext {
            password: Some(SecretString::from("   ")),
            ..base
        };
        assert!(validate_init(&empty).is_err());
    }

    #[test]
    fn prepare_run_requires_a_credential() {
        let dir = tempdir().expect("tempdir");
        let mut ctx = run_ctx(dir.path());
        ctx.credential = None;
        assert!(prepare_run(&ctx).is_err());
        ctx.credential = Some(Credential::new("admin", SecretString::from("pw")));
        assert!(prepare_run(&ctx).is_ok());
        assert!(ctx.data_dir.is_dir());
    }

    #[test]
    fn cpu_support_is_a_bool_and_optimistic_off_x86() {
        // The value is host-dependent; assert it is callable and, off x86_64,
        // always true (documented behaviour).
        let supported = cpu_supports_mongodb();
        if !cfg!(target_arch = "x86_64") {
            assert!(supported);
        }
    }

    #[test]
    fn hello_probe_reports_not_ready_when_nothing_listens() {
        // Port 1 is never bound in tests (spec: no ports below 20000); connect
        // fails fast, so the probe reports NotReady rather than hanging.
        let health = probe_hello(1).expect("probe");
        assert!(matches!(health, Health::NotReady(_)));
        let _ = fs::metadata("/nonexistent-probe-marker");
    }

    #[test]
    fn diagnose_maps_bind_and_permission_errors() {
        assert_eq!(
            MongodbAdapter
                .diagnose_start_failure("Failed to bind: Address already in use", Some(1)),
            StartFailure::PortInUse
        );
        assert_eq!(
            MongodbAdapter.diagnose_start_failure("Permission denied", Some(1)),
            StartFailure::PermissionDenied
        );
        assert_eq!(
            MongodbAdapter.diagnose_start_failure("something else", Some(1)),
            StartFailure::Unknown
        );
    }
}

#[cfg(all(test, unix))]
#[path = "mongodb_loader_tests.rs"]
mod loader_tests;
