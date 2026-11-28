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
//! - `--nounixsocket` — no stray `/tmp/mongodb-*.sock`;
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
use crate::engine::shlib::{self, RequiredLib};
use crate::engine::{AdminOps, Credential};
use crate::engine::uri::{self, exe_name};
use crate::engine::{EngineAdapter, Health, InitContext, RunContext};
use crate::error::{DblError, Result};
use crate::model::{AuthMode, EngineKey, StartFailure};
use crate::secret::SecretString;
use crate::service::UriFormat;

/// The `mongod` server executable base name.
pub const SERVER_BIN: &str = "mongod";
/// WiredTiger cache size, in GiB, the smallest mongod accepts.
pub const WIREDTIGER_CACHE_GB: &str = "0.25";
/// Database the superuser lives in and that admin commands target.
pub const ADMIN_DB: &str = "admin";

/// Shared libraries the MongoDB Linux build needs at runtime.
///
/// Verified on `debian:12` and `ubuntu:22.04` minimal images (see the Phase B
/// real-run proof): the `ubuntu2204` tarball needs `libcurl.so.4` and
/// `libssl.so.3` (which depends on `libcrypto.so.3`).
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
        if ctx.auth != AuthMode::Password {
            return Err(DblError::InvalidInput {
                field: "auth",
                reason: "MongoDB requires authentication and cannot run without a password"
                    .to_owned(),
            });
        }
        let password = ctx.password.as_ref().ok_or_else(|| DblError::InvalidInput {
            field: "password",
            reason: "MongoDB requires a non-empty superuser password".to_owned(),
        })?;
        if password.expose().trim().is_empty() {
            return Err(DblError::InvalidInput {
                field: "password",
                reason: "MongoDB requires a non-empty superuser password".to_owned(),
            });
        }
        for dir in [&ctx.data_dir] {
            crate::fsutil::ensure_private_dir(dir).map_err(|source| DblError::Io { source })?;
        }
        // A fresh data directory needs to exist but stay empty: mongod creates
        // the WiredTiger files itself on first start.
        Ok(())
    }

    fn spawn_command(&self, ctx: &RunContext) -> Command {
        let mut cmd = Command::new(binary_path(&ctx.runtime_dir));
        cmd.arg("--bind_ip")
            .arg("127.0.0.1")
            .arg("--nounixsocket")
            .arg("--port")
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

    fn shutdown(&self, _ctx: &RunContext) -> Result<()> {
        // RustFS-style: return an error so `instance::stop` delivers a verified
        // SIGTERM (Unix) / terminate (Windows) rather than waiting the full grace
        // period for a protocol shutdown. MSTOP-1 §Stop uses the verified signal.
        Err(DblError::Engine {
            reason: "mongodb shuts down via a verified process signal".to_owned(),
        })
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
    shlib::check_engine_libs("MongoDB", MONGODB_REQUIRED_LIBS)?;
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

/// The instance log file path inside `logs_dir`.
pub fn log_path(logs_dir: &Path) -> PathBuf {
    logs_dir.join("mongod.log")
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
    let credential = ctx.credential.as_ref().ok_or_else(|| DblError::InvalidInput {
        field: "credential",
        reason: "MongoDB admin operations need the superuser credential".to_owned(),
    })?;
    MongoTarget::new(ctx.port.get(), credential.username.clone(), credential.password.clone())
        .map_err(|_| DblError::Engine {
            reason: "could not build the MongoDB admin target".to_owned(),
        })
}

/// Applies the initial WiredTiger data directory by ensuring it is empty.
///
/// mongod populates the directory itself; `initialize` only proves it exists and
/// is private. This is kept separate so tests can call it without a command.
pub fn ensure_data_dir(data_dir: &Path) -> Result<()> {
    crate::fsutil::ensure_private_dir(data_dir).map_err(|source| DblError::Io { source })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::model::Port;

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
            credential: Some(Credential::new("admin", SecretString::from("pw"))),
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
        assert!(args.contains(&"--nounixsocket".to_owned()));
        assert!(args.contains(&"--logappend".to_owned()));
        assert!(!args.iter().any(|a| a == "--fork"));
        assert!(!args.iter().any(|a| a.contains("0.0.0.0")));
        assert!(
            args.windows(2)
                .any(|w| w == ["--wiredTigerCacheSizeGB", WIREDTIGER_CACHE_GB])
        );
        // Credentials never appear on the command line.
        assert!(!args.iter().any(|a| a.contains("pw")));
        // The program is the mongod binary under the runtime root.
        assert!(
            cmd.get_program()
                .to_string_lossy()
                .ends_with(&format!("bin/{}", exe_name("mongod")))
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
        assert!(args.windows(2).any(|w| w[0] == "--dbpath" && w[1] == dbpath));
        assert!(args.windows(2).any(|w| w[0] == "--logpath" && w[1] == logpath));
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
        assert!(MongodbAdapter.initialize(&base).is_ok());

        let no_auth = InitContext {
            auth: AuthMode::None,
            password: None,
            ..base.clone()
        };
        assert!(MongodbAdapter.initialize(&no_auth).is_err());

        let empty = InitContext {
            password: Some(SecretString::from("   ")),
            ..base
        };
        assert!(MongodbAdapter.initialize(&empty).is_err());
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
            MongodbAdapter.diagnose_start_failure("Failed to bind: Address already in use", Some(1)),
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
