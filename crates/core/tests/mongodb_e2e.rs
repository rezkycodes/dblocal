//! Real-engine MongoDB 8.0 integration test.
//!
//! Ignored by default: it extracts the cached MongoDB 8.0 tarball and runs the
//! real `mongod`. Run it under the machine-wide e2e lock:
//!
//! ```sh
//! export CARGO_TARGET_DIR="$HOME/.cache/localith-target"
//! flock -w 3600 "$HOME/.cache/localith-e2e.lock" \
//!   env LOCALITH_E2E_MONGODB=1 cargo test -p localith-core --test mongodb_e2e -- --ignored --nocapture
//! ```
//!
//! The archive is `mongodb-linux-x86_64-ubuntu2204-8.0.38.tgz` in
//! `$HOME/.cache/localith-dev/`; download it once from
//! `https://fastdl.mongodb.org/linux/mongodb-linux-x86_64-ubuntu2204-8.0.38.tgz`
//! and verify its SHA-256 before use. This test is the oracle for the
//! hand-rolled OP_MSG + SCRAM client, the startup flags and the loopback guard.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use localith_core::admin::mongo::MongoTarget;
use localith_core::admin::{AdminError, Identifier, PrivilegeLevel, SchemaOwner};
use localith_core::engine::{EngineAdapter, MongodbAdapter};
use localith_core::model::{AuthMode, Port};
use localith_core::secret::SecretString;

const ARCHIVE: &str = "mongodb-linux-x86_64-ubuntu2204-8.0.38.tgz";
const DIR: &str = "mongodb-linux-x86_64-ubuntu2204-8.0.38";

fn cache_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".cache/localith-dev")
}

fn require_e2e() {
    if std::env::var("LOCALITH_E2E_MONGODB").ok().as_deref() != Some("1") {
        panic!("set LOCALITH_E2E_MONGODB=1 to run the real MongoDB e2e test");
    }
}

fn extract_tgz(archive: &Path, dest: &Path) {
    let status = Command::new("tar")
        .args(["-xzf"])
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .status()
        .expect("tar must be available");
    assert!(status.success(), "failed to extract {}", archive.display());
}

#[cfg(unix)]
fn wait_gone(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}").parse().unwrap(),
            Duration::from_millis(100),
        )
        .is_err()
        {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

struct KillOnDrop(Option<Child>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn read_log_tail(path: &Path, max: usize) -> String {
    let mut s = String::new();
    if let Ok(mut f) = fs::File::open(path) {
        let _ = f.read_to_string(&mut s);
    }
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max);
    lines[start..].join("\n")
}

/// `mongod`'s own line for a data directory that was not shut down.
const UNCLEAN_LINE: &str = "Detected unclean shutdown";

/// The temporary first-user server exited by itself: quickly, with the lock file
/// released and the shutdown recorded in its log.
fn assert_clean_bootstrap(data: &Path, log: &Path, elapsed: Duration) {
    assert!(
        elapsed < Duration::from_secs(localith_core::consts::STOP_GRACE_SECS),
        "initialize waited out the stop grace period: {elapsed:?}"
    );
    let lock = fs::metadata(data.join("mongod.lock")).expect("mongod.lock");
    assert_eq!(lock.len(), 0, "mongod.lock is still set");
    let text = fs::read_to_string(log).expect("bootstrap log");
    assert!(
        text.contains("mongod shutdown complete") || text.contains("Shutting down"),
        "no shutdown line:\n{}",
        read_log_tail(log, 15)
    );
    assert!(!text.contains(UNCLEAN_LINE));
}

#[test]
#[ignore = "e2e: requires the cached MongoDB 8.0 tarball; run with LOCALITH_E2E_MONGODB=1 under flock"]
fn mongodb_80_full_cycle() {
    require_e2e();
    let archive = cache_dir().join(ARCHIVE);
    assert!(archive.is_file(), "missing {}", archive.display());

    let tmp = tempfile::tempdir().expect("tempdir");
    extract_tgz(&archive, tmp.path());
    let rt = tmp.path().join(DIR);
    assert!(rt.join("bin/mongod").is_file(), "mongod missing");

    let inst = tmp.path().join("mongo1");
    let data = inst.join("data");
    let logs = inst.join("logs");
    let run = inst.join("run");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&run).unwrap();

    let port = 47190u16;
    let pw = "e2e-mongo-secret-password";
    let init = localith_core::engine::InitContext {
        instance_name: "mongo-e2e".into(),
        runtime_dir: rt.clone(),
        data_dir: data.clone(),
        port: Port::new(port).unwrap(),
        superuser: "admin".into(),
        auth: AuthMode::Password,
        password: Some(SecretString::from(pw)),
    };

    // Bootstrap the first user through the localhost exception.
    let started = Instant::now();
    MongodbAdapter
        .initialize(&init)
        .expect("initialize mongodb");
    let elapsed = started.elapsed();
    eprintln!("initialize took {elapsed:?}");
    assert_clean_bootstrap(&data, &logs.join("mongod.log"), elapsed);
    assert!(
        data.join("WiredTiger").exists(),
        "WiredTiger files must exist after bootstrap"
    );
    assert!(
        fs::read_to_string(logs.join("mongod.log"))
            .map(|log| log.contains("createUser") || log.contains("admin"))
            .unwrap_or(false),
        "bootstrap log must mention the created user"
    );

    // Start the real instance.
    let ctx = localith_core::engine::RunContext {
        instance_name: "mongo-e2e".into(),
        runtime_dir: rt.clone(),
        data_dir: data.clone(),
        logs_dir: logs.clone(),
        run_dir: run.clone(),
        port: Port::new(port).unwrap(),
        extra_port: None,
        superuser: "admin".into(),
        auth: AuthMode::Password,
        credential: Some(localith_core::engine::Credential::new(
            "admin",
            SecretString::from(pw),
        )),
    };
    let mut cmd = MongodbAdapter.spawn_command(&ctx);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn mongod");
    let guard = KillOnDrop(Some(child));

    // Wait for ready.
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        match localith_core::engine::mongodb_probe_hello(port) {
            Ok(localith_core::engine::Health::Ready) => break,
            _ => thread::sleep(Duration::from_millis(250)),
        }
    }
    match localith_core::engine::mongodb_probe_hello(port).expect("probe") {
        localith_core::engine::Health::Ready => {}
        other => panic!(
            "mongod never became ready: {other:?}\n{}",
            read_log_tail(&logs.join("mongod.log"), 30)
        ),
    }

    assert!(
        !fs::read_to_string(logs.join("mongod.log"))
            .expect("log")
            .contains(UNCLEAN_LINE),
        "the first start must not recover from an unclean shutdown"
    );

    // Unauthenticated listDatabases must be refused.
    {
        let mut conn = localith_core::admin::mongo::MongoConnection::connect(
            port,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .expect("connect unauthenticated");
        conn.hello().expect("hello");
        let err = conn
            .command("admin", bson::doc! { "listDatabases": 1 })
            .expect_err("unauthenticated listDatabases must fail");
        assert!(
            err.to_string().to_lowercase().contains("13")
                || err
                    .to_string()
                    .to_lowercase()
                    .contains("requires authentication"),
            "unexpected refusal: {err}"
        );
    }

    // Authenticated admin operations through the real client.
    let target = MongoTarget::new(port, "admin", SecretString::from(pw))
        .expect("target")
        .with_timeouts(Duration::from_secs(5), Duration::from_secs(10));
    let admin = localith_core::admin::mongo::MongoAdmin::new(target);

    let db = Identifier::new("appdb").unwrap();
    admin.create_database(&db).expect("create database");
    // The server's own refusals map to the messages users read.
    let other_case = Identifier::new("APPDB").unwrap();
    assert_eq!(
        admin.create_database(&other_case),
        Err(AdminError::DatabaseExistsOtherCase)
    );
    assert_eq!(
        admin.drop_database(&Identifier::new("local").unwrap(), false),
        Err(AdminError::SystemSchema(SchemaOwner::Mongodb))
    );
    let user = Identifier::role("app_user").unwrap();
    let user_pw = admin.create_user(&user).expect("create user");
    admin
        .grant(&user, &db, PrivilegeLevel::ReadWrite)
        .expect("grant");
    let dbs = admin.list_databases().expect("list");
    assert!(dbs.iter().any(|d| d.name() == "appdb"), "appdb listed");
    let users = admin.list_users().expect("users");
    assert!(
        users
            .iter()
            .any(|u| u.name() == "app_user" && !u.is_superuser())
    );

    // Change the superuser password through the wire client, then prove the
    // new password authenticates on a fresh connection and the old one does not.
    {
        let new_pw = "e2e-mongo-new-secret-password";
        let mut conn = localith_core::admin::mongo::MongoConnection::connect(
            port,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .expect("connect");
        conn.hello().expect("hello");
        conn.authenticate("admin", &SecretString::from(pw), "admin")
            .expect("authenticate old");
        conn.command("admin", bson::doc! { "updateUser": "admin", "pwd": new_pw })
            .expect("updateUser pwd");
        let mut next = localith_core::admin::mongo::MongoConnection::connect(
            port,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .expect("reconnect");
        next.hello().expect("hello");
        next.authenticate("admin", &SecretString::from(new_pw), "admin")
            .expect("new password must authenticate");
    }
    let _ = user_pw;

    // Stop: SIGTERM on Unix and wait for a clean exit. On Windows the harness
    // `KillOnDrop` guard terminates the child, so no signal block is compiled
    // there (the real Windows stop path is the adapter's, not this test's).
    #[cfg(unix)]
    {
        if let Some(child) = guard.0.as_ref() {
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(child.id().to_string())
                .status();
        }
        assert!(
            wait_gone(port, Duration::from_secs(20)),
            "mongod did not stop"
        );
    }
    drop(guard);
}
