use std::fs::{self, OpenOptions};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tempfile::tempdir;

#[cfg(target_os = "linux")]
use crate::autostart::{CommandOutput, CommandRunner};
use crate::consts;
use crate::model::{CredentialBackend, CredentialRef, InstanceId};
use crate::secret::SecretString;
use crate::secrets::{FileBackend, SecretBackend};
use crate::single_instance::{IPC_DIR, LOCK_FILE};
use crate::store::Store;

use super::*;

#[cfg(target_os = "linux")]
#[derive(Default)]
struct RecordingRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    fail_systemctl: bool,
}

#[cfg(target_os = "linux")]
impl CommandRunner for RecordingRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
    ) -> crate::autostart::AutostartResult<CommandOutput> {
        self.calls
            .lock()
            .expect("lock")
            .push((program.to_owned(), args.to_vec()));
        if self.fail_systemctl && program == "systemctl" {
            return Ok(CommandOutput {
                code: 1,
                stdout: String::new(),
                stderr: "no bus".to_owned(),
            });
        }
        Ok(CommandOutput {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

/// Seeds a realistic legacy `~/.dblocal` home with SQLite state, a file secret,
/// engine config files, backups, toolchains, and shims.
fn seed_legacy_home(old_root: &Path) -> InstanceId {
    fs::create_dir_all(old_root.join("runtimes/postgresql/17.0/x86_64/bin")).expect("rt");
    fs::create_dir_all(old_root.join("instances/pg-app/data")).expect("pg data");
    fs::create_dir_all(old_root.join("instances/pg-app/run")).expect("pg run");
    fs::create_dir_all(old_root.join("dblocal-backups/pg-app")).expect("backups");
    fs::create_dir_all(old_root.join("toolchains/php/conf.d")).expect("tc");
    fs::create_dir_all(old_root.join("bin")).expect("bin");

    // Initialize schema using Store::open then populate legacy rows.
    let old_paths = crate::paths::DblPaths::with_root(old_root);
    let _store = Store::open(&old_paths).expect("store");
    drop(_store);

    let id = InstanceId::new();
    let old_key_ref = format!("dblocal:{id}");
    let old_rt_path = old_root.join("runtimes/postgresql/17.0/x86_64");
    let old_arch_path = old_root.join("archive/pg-old");

    let conn = Connection::open(old_root.join(consts::STATE_DB_FILE)).expect("open db");
    conn.execute(
        "INSERT INTO runtimes (id, engine, version, arch, path, size_bytes, state, installed_at_secs, installed_at_nanos) \
         VALUES ('pg-17', 'postgresql', '17.0', 'x86_64', ?1, 1024, 'ready', 1700000000, 0)",
        [old_rt_path.to_string_lossy().as_ref()],
    )
    .expect("insert runtime");
    conn.execute(
        "INSERT INTO instances (id, name, engine, version, port, status, auth, superuser, autostart, created_at_secs, created_at_nanos) \
         VALUES (?1, 'pg-app', 'postgresql', '17.0', 45432, 'stopped', 'password', 'postgres', 1, 1700000000, 0)",
        [id.to_string()],
    )
    .expect("insert instance");
    conn.execute(
        "INSERT INTO credentials (instance_id, backend, key_ref, username) VALUES (?1, 'file', ?2, 'postgres')",
        [id.to_string(), old_key_ref.clone()],
    )
    .expect("insert cred");
    conn.execute(
        "INSERT INTO archives (id, instance_name, engine, version, path, size_bytes, archived_at_secs, archived_at_nanos) \
         VALUES ('arch-1', 'pg-old', 'postgresql', '17.0', ?1, 512, 1700000000, 0)",
        [old_arch_path.to_string_lossy().as_ref()],
    )
    .expect("insert archive");
    conn.execute(
        "INSERT INTO settings (key, value) VALUES ('custom_dir', ?1)",
        [old_root.join("custom").to_string_lossy().as_ref()],
    )
    .expect("insert setting");
    drop(conn);

    // File fallback secret under legacy dblocal:<id> key_ref.
    let old_file_backend = FileBackend::new(old_root.join(consts::DIR_SECRETS));
    let old_cred = CredentialRef::new(id.clone(), CredentialBackend::File, old_key_ref, "postgres");
    old_file_backend
        .set(&old_cred, &SecretString::new("s3cr3t-p@ss"))
        .expect("set secret");

    // Generated engine config with absolute path.
    let pg_conf = format!(
        "listen_addresses = '127.0.0.1'\nunix_socket_directories = '{}/instances/pg-app/run'\n",
        old_root.display()
    );
    fs::write(
        old_root.join("instances/pg-app/data/postgresql.conf"),
        pg_conf,
    )
    .expect("pg conf");
    fs::write(
        old_root.join("dblocal-backups/pg-app/postgresql.conf.bak"),
        "backup=1\n",
    )
    .expect("bak");

    // Toolchain php.ini + shim.
    fs::write(
        old_root.join("toolchains/php/conf.d/99-dblocal.ini"),
        format!(
            "extension_dir = \"{}/toolchains/php/ext\"\n",
            old_root.display()
        ),
    )
    .expect("ini");
    fs::write(
        old_root.join("bin/php"),
        format!(
            "#!/bin/sh\n# generated by DBLocal\nexport PHP_INI_SCAN_DIR=\"{}/toolchains/php/conf.d\"\nexec \"{}/toolchains/php/8.4/php\" \"$@\"\n",
            old_root.display(),
            old_root.display()
        ),
    )
    .expect("shim");

    id
}

#[test]
fn skips_when_no_legacy_home_or_already_migrated() {
    let dir = tempdir().expect("tmp");
    let old_root = dir.path().join(".dblocal");
    let new_root = dir.path().join(".localith");
    let opts = MigrateOptions::default()
        .with_verify_instances(false)
        .with_migrate_login_item(false)
        .with_home_dir(Some(dir.path().to_path_buf()));

    assert!(!should_migrate(&old_root, &new_root));
    assert_eq!(
        migrate_home(&old_root, &new_root, &opts).expect("ok"),
        MigrationOutcome::NotNeeded
    );

    // If new_root already has state.db, do not migrate even if old_root exists.
    seed_legacy_home(&old_root);
    fs::create_dir_all(&new_root).expect("new");
    fs::write(new_root.join(consts::STATE_DB_FILE), b"existing").expect("db");
    assert!(!should_migrate(&old_root, &new_root));
}

#[test]
fn blocks_migration_when_dblocal_app_lock_is_held() {
    let dir = tempdir().expect("tmp");
    let old_root = dir.path().join(".dblocal");
    let new_root = dir.path().join(".localith");
    seed_legacy_home(&old_root);

    let ipc = old_root.join(IPC_DIR);
    fs::create_dir_all(&ipc).expect("ipc");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(ipc.join(LOCK_FILE))
        .expect("lock file");
    lock_file.try_lock().expect("hold lock");

    let opts = MigrateOptions::default()
        .with_verify_instances(false)
        .with_migrate_login_item(false)
        .with_home_dir(Some(dir.path().to_path_buf()));
    let err = migrate_home(&old_root, &new_root, &opts).expect_err("must refuse");
    assert!(
        err.user_message().contains("DBLocal is still running"),
        "unexpected error: {}",
        err.user_message()
    );
    // Old home untouched, new home not created.
    assert!(old_root.join(consts::STATE_DB_FILE).is_file());
    assert!(!new_root.join(consts::STATE_DB_FILE).exists());
}

#[test]
fn migrates_state_configs_secrets_backups_toolchains_and_detects_path_read_only() {
    let dir = tempdir().expect("tmp");
    let old_root = dir.path().join(".dblocal");
    let new_root = dir.path().join(".localith");
    let id = seed_legacy_home(&old_root);

    // Seed a shell rc file referencing ~/.dblocal/bin (must NOT be edited!).
    let bashrc = dir.path().join(".bashrc");
    let original_bashrc = "export PATH=\"$HOME/.dblocal/bin:$PATH\"\n";
    fs::write(&bashrc, original_bashrc).expect("bashrc");

    let opts = MigrateOptions::default()
        .with_verify_instances(false)
        .with_migrate_login_item(false)
        .with_home_dir(Some(dir.path().to_path_buf()));

    let outcome = migrate_home(&old_root, &new_root, &opts).expect("migrate");
    let MigrationOutcome::Migrated(report) = outcome else {
        panic!("expected Migrated");
    };

    assert_eq!(report.instances_migrated(), 1);
    assert_eq!(report.secrets_migrated(), 1);
    assert!(report.toolchains_migrated());
    assert!(!old_root.exists(), "old_root removed after commit");
    assert!(new_root.join(consts::STATE_DB_FILE).is_file());
    assert!(!new_root.join(IN_PROGRESS_MARKER).exists());

    // Verify state.db path rewrites & key_ref rewrite.
    let conn = Connection::open(new_root.join(consts::STATE_DB_FILE)).expect("open");
    let rt_path: String = conn
        .query_row("SELECT path FROM runtimes WHERE id = 'pg-17'", [], |r| {
            r.get(0)
        })
        .expect("rt");
    assert!(rt_path.starts_with(new_root.to_string_lossy().as_ref()));
    let key_ref: String = conn
        .query_row(
            "SELECT key_ref FROM credentials WHERE instance_id = ?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .expect("cred");
    assert_eq!(key_ref, format!("localith:{id}"));

    // Verify migrated file secret reads back with the new key_ref.
    let new_file_backend = FileBackend::new(new_root.join(consts::DIR_SECRETS));
    let new_cred = CredentialRef::new(id, CredentialBackend::File, key_ref, "postgres");
    let secret = new_file_backend.get(&new_cred).expect("get secret");
    assert_eq!(secret.expose(), "s3cr3t-p@ss");

    // Verify generated engine config rewritten.
    let conf =
        fs::read_to_string(new_root.join("instances/pg-app/data/postgresql.conf")).expect("conf");
    assert!(conf.contains(new_root.to_string_lossy().as_ref()));
    assert!(!conf.contains(old_root.to_string_lossy().as_ref()));

    // Verify backups renamed dblocal-backups -> localith-backups.
    assert!(
        new_root
            .join("localith-backups/pg-app/postgresql.conf.bak")
            .is_file()
    );

    // Verify toolchain php ini renamed and shim rewritten.
    assert!(
        new_root
            .join("toolchains/php/conf.d/99-localith.ini")
            .is_file()
    );
    assert!(
        !new_root
            .join("toolchains/php/conf.d/99-dblocal.ini")
            .exists()
    );
    let shim = fs::read_to_string(new_root.join("bin/php")).expect("shim");
    assert!(shim.contains(new_root.to_string_lossy().as_ref()));
    assert!(!shim.contains(".dblocal"));

    // Verify PATH notice reported and .bashrc was NOT modified.
    assert!(
        report
            .path_notices()
            .iter()
            .any(|n| n.location().ends_with(".bashrc"))
    );
    assert_eq!(fs::read_to_string(&bashrc).expect("read"), original_bashrc);

    // Idempotent: second call is NotNeeded.
    assert_eq!(
        migrate_home(&old_root, &new_root, &opts).expect("rerun"),
        MigrationOutcome::NotNeeded
    );
}

#[test]
fn recovers_cleanly_after_interrupted_migration_marker() {
    let dir = tempdir().expect("tmp");
    let old_root = dir.path().join(".dblocal");
    let new_root = dir.path().join(".localith");
    seed_legacy_home(&old_root);

    // Simulate a crash mid-promotion: partial files + IN_PROGRESS_MARKER in new_root.
    fs::create_dir_all(new_root.join("instances/half-copied")).expect("half");
    fs::write(new_root.join(consts::STATE_DB_FILE), b"corrupt-partial").expect("partial db");
    fs::write(new_root.join(IN_PROGRESS_MARKER), b"migrating\n").expect("marker");
    fs::create_dir_all(new_root.join(STAGING_DIR_NAME)).expect("staging");

    assert!(should_migrate(&old_root, &new_root));

    let opts = MigrateOptions::default()
        .with_verify_instances(false)
        .with_migrate_login_item(false)
        .with_home_dir(Some(dir.path().to_path_buf()));
    let outcome = migrate_home(&old_root, &new_root, &opts).expect("recover");
    assert!(matches!(outcome, MigrationOutcome::Migrated(_)));
    assert!(!new_root.join("instances/half-copied").exists());
    assert!(
        new_root
            .join("instances/pg-app/data/postgresql.conf")
            .is_file()
    );
    assert!(!new_root.join(IN_PROGRESS_MARKER).exists());
}

#[test]
fn rolls_back_and_preserves_old_home_when_verification_fails() {
    let dir = tempdir().expect("tmp");
    let old_root = dir.path().join(".dblocal");
    let new_root = dir.path().join(".localith");
    seed_legacy_home(&old_root);

    // Verification is enabled, but our fake runtime has no real postgres binary ->
    // start_instance will fail, triggering rollback!
    let opts = MigrateOptions::default()
        .with_verify_instances(true)
        .with_migrate_login_item(false)
        .with_home_dir(Some(dir.path().to_path_buf()));
    let err = migrate_home(&old_root, &new_root, &opts).expect_err("verification must fail");
    assert_eq!(err.code(), crate::error::CODE_MIGRATION_FAILED);
    assert!(
        err.to_string().contains("failed to start under Localith"),
        "unexpected error: {err}"
    );

    // Old home MUST still be 100% intact!
    assert!(old_root.join(consts::STATE_DB_FILE).is_file());
    assert!(
        old_root
            .join("instances/pg-app/data/postgresql.conf")
            .is_file()
    );
    assert!(
        old_root
            .join("dblocal-backups/pg-app/postgresql.conf.bak")
            .is_file()
    );

    // New home must have been rolled back cleanly.
    assert!(!new_root.join(consts::STATE_DB_FILE).exists());
    assert!(!new_root.join(IN_PROGRESS_MARKER).exists());
}

#[cfg(target_os = "linux")]
#[test]
fn migrates_legacy_linux_xdg_login_item_with_fake_runner() {
    let dir = tempdir().expect("tmp");
    let old_root = dir.path().join(".dblocal");
    let new_root = dir.path().join(".localith");
    let config_home = dir.path().join(".config");
    seed_legacy_home(&old_root);

    let autostart_dir = config_home.join("autostart");
    fs::create_dir_all(&autostart_dir).expect("autostart");
    fs::write(
        autostart_dir.join("dblocal.desktop"),
        "[Desktop Entry]\nName=DBLocal\nExec=/usr/bin/dblocal --autostart\n",
    )
    .expect("desktop");

    let runner = Arc::new(RecordingRunner {
        calls: Mutex::new(Vec::new()),
        fail_systemctl: true, // forces XDG fallback path
    });
    let opts = MigrateOptions::default()
        .with_verify_instances(false)
        .with_migrate_login_item(true)
        .with_home_dir(Some(dir.path().to_path_buf()))
        .with_config_home(Some(config_home.clone()))
        .with_current_exe(Some(dir.path().join("localith")))
        .with_runner(runner);

    let MigrationOutcome::Migrated(report) =
        migrate_home(&old_root, &new_root, &opts).expect("migrate")
    else {
        panic!("expected Migrated");
    };
    assert!(report.login_item_migrated());
    assert!(!autostart_dir.join("dblocal.desktop").exists());
    assert!(autostart_dir.join("localith.desktop").is_file());
}
