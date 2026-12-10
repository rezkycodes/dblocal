//! Staging phase of DBLocal -> Localith migration: migration lock, legacy app
//! lock check, clean engine stop using legacy `.dblocal` secrets,
//! non-destructive copy, SQLite/config/shim path rewrites, and secret copy.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::consts;
use crate::error::Result;
use crate::instance::{LocalService, ServiceOptions};
use crate::model::{CredentialBackend, CredentialRef, InstanceId, InstanceStatus};
use crate::paths::DblPaths;
use crate::secrets::{FileBackend, KeyringBackend, SecretBackend, SecretStore};
use crate::service::DblService;
use crate::single_instance::{IPC_DIR, LOCK_FILE};

use super::{
    MIGRATE_LOCK_FILE, NEW_KEY_PREFIX, OLD_BACKUPS_DIR_NAME, OLD_KEY_PREFIX, OLD_KEYRING_SERVICE,
    migration_blocked, migration_error,
};

/// A keychain credential that was copied to `.localith` so the finalizer knows
/// which legacy `.dblocal` entries to delete (or which new entries to roll back).
#[derive(Debug, Clone)]
pub(crate) struct MigratedKeychainEntry {
    pub(crate) old_ref: CredentialRef,
    pub(crate) new_ref: CredentialRef,
}

/// Summary of the staged copy before promotion and verification.
#[derive(Debug)]
pub(crate) struct StagedMigration {
    pub(crate) instances_migrated: usize,
    pub(crate) secrets_migrated: usize,
    pub(crate) toolchains_migrated: bool,
    pub(crate) keychain_entries: Vec<MigratedKeychainEntry>,
}

#[derive(Debug, Clone)]
struct CredentialRow {
    instance_id: InstanceId,
    backend: CredentialBackend,
    old_key_ref: String,
    new_key_ref: String,
    username: String,
}

/// Acquires an exclusive, non-blocking lock at `<new_root>/ipc/migrate.lock`.
///
/// Held for the entire duration of `migrate_home` so two concurrent CLI or GUI
/// processes cannot race on cleanup, promotion, or deletion of `<old_root>`.
pub(crate) fn acquire_migration_lock(new_root: &Path) -> Result<File> {
    let ipc_dir = new_root.join(IPC_DIR);
    ensure_private_dir(&ipc_dir)?;
    let lock_path = ipc_dir.join(MIGRATE_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| migration_error(format!("could not open migration lock: {err}")))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(migration_blocked(
            "another Localith process is currently migrating ~/.dblocal",
        )),
        Err(TryLockError::Error(err)) => Err(migration_error(format!(
            "could not acquire migration lock: {err}"
        ))),
    }
}

/// Acquires the legacy `<old_root>/ipc/app.lock` non-blockingly when present.
///
/// If a DBLocal GUI holds the lock, returns a clear error telling the user to
/// quit DBLocal first instead of migrating underneath it.
pub(crate) fn acquire_old_app_lock(old_root: &Path) -> Result<Option<File>> {
    let lock_path = old_root.join(IPC_DIR).join(LOCK_FILE);
    if !lock_path.exists() {
        return Ok(None);
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|err| migration_error(format!("could not open legacy app lock: {err}")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => {
            Err(migration_blocked("DBLocal holds ~/.dblocal/ipc/app.lock"))
        }
        Err(TryLockError::Error(err)) => Err(migration_error(format!(
            "could not check legacy DBLocal app lock: {err}"
        ))),
    }
}

/// Builds a [`SecretStore`] targeting the legacy `.dblocal` keychain service
/// and `old_paths`'s file fallback, used when stopping running DBLocal servers
/// so password-authenticated engine shutdown succeeds.
pub(crate) fn old_secret_store(old_paths: &DblPaths) -> SecretStore<KeyringBackend, FileBackend> {
    SecretStore::new(
        KeyringBackend::for_service(OLD_KEYRING_SERVICE),
        FileBackend::from_paths(old_paths),
    )
}

/// Cleanly stops every database instance currently running under `old_root`.
///
/// Uses [`old_secret_store`] so keychain-backed DBLocal instances receive a
/// proper password-authenticated shutdown instead of falling back to signals.
pub(crate) fn stop_old_instances(old_root: &Path) -> Result<Vec<InstanceId>> {
    if !old_root.join(consts::STATE_DB_FILE).is_file() {
        return Ok(Vec::new());
    }
    let old_paths = DblPaths::with_root(old_root);
    let mut opts = ServiceOptions::one_shot();
    opts.secrets = Some(Arc::new(old_secret_store(&old_paths)));
    let service = LocalService::new(old_paths, opts)?;
    let views = service.list_instances()?;
    let mut running_ids = Vec::new();
    for view in views {
        if view.status == InstanceStatus::Running {
            tracing::info!(
                instance = %view.name,
                "stopping running DBLocal instance cleanly before migration"
            );
            service.stop_instance(&view.id)?;
            wait_for_stopped(&service, &view.id)?;
            running_ids.push(view.id);
        }
    }
    Ok(running_ids)
}

fn wait_for_stopped(service: &LocalService, id: &InstanceId) -> Result<()> {
    let deadline = Instant::now()
        + Duration::from_secs(consts::STOP_GRACE_SECS + consts::STOP_ESCALATION_SECS + 5);
    loop {
        let view = service
            .list_instances()?
            .into_iter()
            .find(|v| &v.id == id)
            .ok_or_else(|| {
                migration_error(format!("instance '{id}' disappeared while stopping"))
            })?;
        if matches!(
            view.status,
            InstanceStatus::Stopped | InstanceStatus::Failed
        ) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(migration_error(format!(
                "timed out waiting for DBLocal instance '{}' to stop cleanly",
                view.name
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Copies all data from `old_root` into `staging` and rewrites paths and
/// secrets for `new_root`. Leaves `old_root` completely unmodified.
pub(crate) fn stage_migration(
    old_root: &Path,
    staging: &Path,
    new_root: &Path,
) -> Result<StagedMigration> {
    ensure_private_dir(staging)?;

    // Copy directories that map 1:1.
    for dir_name in [
        consts::DIR_RUNTIMES,
        consts::DIR_INSTANCES,
        consts::DIR_ARCHIVE,
    ] {
        let src = old_root.join(dir_name);
        if src.is_dir() {
            copy_tree(&src, &staging.join(dir_name)).map_err(|err| {
                migration_error(format!("could not copy '{dir_name}' directory: {err}"))
            })?;
        }
    }

    // Backups directory: dblocal-backups -> localith-backups.
    let old_backups = old_root.join(OLD_BACKUPS_DIR_NAME);
    if old_backups.is_dir() {
        copy_tree(&old_backups, &staging.join(consts::DIR_BACKUPS))
            .map_err(|err| migration_error(format!("could not copy backups directory: {err}")))?;
    }

    // Optional cache files.
    for cache_file in ["catalog-cache.json", "toolchains-cache.json"] {
        let src = old_root.join(cache_file);
        if src.is_file() {
            fs::copy(&src, staging.join(cache_file))
                .map_err(|err| migration_error(format!("could not copy '{cache_file}': {err}")))?;
        }
    }

    // Toolchains + shims.
    let toolchains_migrated = stage_toolchains(old_root, staging, new_root)?;

    // Rewrite generated engine config files inside staged instances/.
    let staged_instances = staging.join(consts::DIR_INSTANCES);
    if staged_instances.is_dir() {
        rewrite_instance_configs(&staged_instances, old_root, new_root)?;
    }

    // Snapshot & rewrite state.db, then migrate secrets.
    let old_db = old_root.join(consts::STATE_DB_FILE);
    let staged_db = staging.join(consts::STATE_DB_FILE);
    let (instances_migrated, cred_rows) = if old_db.is_file() {
        copy_state_db(&old_db, &staged_db)?;
        rewrite_state_db(&staged_db, old_root, new_root)?
    } else {
        (0, Vec::new())
    };

    let (secrets_migrated, keychain_entries) =
        stage_secrets(old_root, staging, &staged_db, &cred_rows)?;

    Ok(StagedMigration {
        instances_migrated,
        secrets_migrated,
        toolchains_migrated,
        keychain_entries,
    })
}

fn copy_state_db(old_db: &Path, staged_db: &Path) -> Result<()> {
    let src = Connection::open_with_flags(
        old_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| migration_error(format!("could not open legacy state.db: {err}")))?;
    let dest = staged_db
        .to_str()
        .ok_or_else(|| migration_error("staged state.db path is not valid UTF-8"))?;
    src.execute("VACUUM INTO ?1", [dest])
        .map_err(|err| migration_error(format!("could not snapshot state.db: {err}")))?;
    Ok(())
}

fn rewrite_state_db(
    staged_db: &Path,
    old_root: &Path,
    new_root: &Path,
) -> Result<(usize, Vec<CredentialRow>)> {
    let mut conn = Connection::open(staged_db)
        .map_err(|err| migration_error(format!("could not open staged state.db: {err}")))?;
    let tx = conn
        .transaction()
        .map_err(|err| migration_error(format!("could not start state.db rewrite tx: {err}")))?;

    rewrite_table_paths(&tx, "runtimes", "id", "path", old_root, new_root)?;
    rewrite_table_paths(&tx, "archives", "id", "path", old_root, new_root)?;
    rewrite_table_paths(&tx, "settings", "key", "value", old_root, new_root)?;

    // Reset any running state to stopped since we cleanly stopped instances.
    tx.execute(
        "UPDATE instances SET status = 'stopped', pid = NULL, \
         process_started_at_secs = NULL, process_started_at_nanos = NULL, process_exe = NULL \
         WHERE status IN ('running', 'starting', 'stopping')",
        [],
    )
    .map_err(|err| migration_error(format!("could not normalize instance rows: {err}")))?;

    let instances_migrated: i64 = tx
        .query_row("SELECT COUNT(*) FROM instances", [], |r| r.get(0))
        .map_err(|err| migration_error(format!("could not count migrated instances: {err}")))?;

    let cred_rows = rewrite_credentials_table(&tx)?;
    tx.commit()
        .map_err(|err| migration_error(format!("could not commit staged state.db: {err}")))?;

    Ok((usize::try_from(instances_migrated).unwrap_or(0), cred_rows))
}

fn rewrite_table_paths(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    key_col: &str,
    val_col: &str,
    old_root: &Path,
    new_root: &Path,
) -> Result<()> {
    let select_sql = format!("SELECT {key_col}, {val_col} FROM {table}");
    let rows: Vec<(String, String)> = {
        let mut stmt = tx
            .prepare(&select_sql)
            .map_err(|err| migration_error(format!("prepare {table} failed: {err}")))?;
        let iter = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|err| migration_error(format!("query {table} failed: {err}")))?;
        iter.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| migration_error(format!("read {table} row failed: {err}")))?
    };

    let update_sql = format!("UPDATE {table} SET {val_col} = ?1 WHERE {key_col} = ?2");
    for (key, value) in rows {
        let updated = rewrite_path_text(&value, old_root, new_root);
        if updated != value {
            tx.execute(&update_sql, rusqlite::params![updated, key])
                .map_err(|err| migration_error(format!("update {table} failed: {err}")))?;
        }
    }
    Ok(())
}

fn rewrite_credentials_table(tx: &rusqlite::Transaction<'_>) -> Result<Vec<CredentialRow>> {
    let rows: Vec<(String, String, String, String)> = {
        let mut stmt = tx
            .prepare("SELECT instance_id, backend, key_ref, username FROM credentials")
            .map_err(|err| migration_error(format!("prepare credentials failed: {err}")))?;
        let iter = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|err| migration_error(format!("query credentials failed: {err}")))?;
        iter.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| migration_error(format!("read credentials row failed: {err}")))?
    };

    let mut out = Vec::with_capacity(rows.len());
    for (raw_id, raw_backend, old_key_ref, username) in rows {
        let instance_id = InstanceId::parse(&raw_id)?;
        let backend = match raw_backend.as_str() {
            "keychain" => CredentialBackend::Keychain,
            _ => CredentialBackend::File,
        };
        let new_key_ref = if let Some(rest) = old_key_ref.strip_prefix(OLD_KEY_PREFIX) {
            format!("{NEW_KEY_PREFIX}{rest}")
        } else {
            format!("{NEW_KEY_PREFIX}{instance_id}")
        };
        tx.execute(
            "UPDATE credentials SET key_ref = ?1 WHERE instance_id = ?2",
            rusqlite::params![&new_key_ref, &raw_id],
        )
        .map_err(|err| migration_error(format!("update credentials key_ref failed: {err}")))?;
        out.push(CredentialRow {
            instance_id,
            backend,
            old_key_ref,
            new_key_ref,
            username,
        });
    }
    Ok(out)
}

fn stage_secrets(
    old_root: &Path,
    staging: &Path,
    staged_db: &Path,
    creds: &[CredentialRow],
) -> Result<(usize, Vec<MigratedKeychainEntry>)> {
    let old_file = FileBackend::new(old_root.join(consts::DIR_SECRETS));
    let new_file = FileBackend::new(staging.join(consts::DIR_SECRETS));
    let old_keyring = KeyringBackend::for_service(OLD_KEYRING_SERVICE);
    let new_keyring = KeyringBackend::new();

    let mut migrated = 0usize;
    let mut keychain_entries: Vec<MigratedKeychainEntry> = Vec::new();

    for row in creds {
        let old_ref = CredentialRef::new(
            row.instance_id.clone(),
            row.backend,
            row.old_key_ref.clone(),
            row.username.clone(),
        );
        let new_ref = CredentialRef::new(
            row.instance_id.clone(),
            row.backend,
            row.new_key_ref.clone(),
            row.username.clone(),
        );

        let res = match row.backend {
            CredentialBackend::File => old_file
                .get(&old_ref)
                .and_then(|secret| new_file.set(&new_ref, &secret)),
            CredentialBackend::Keychain => old_keyring.get(&old_ref).and_then(|secret| {
                match new_keyring.set(&new_ref, &secret) {
                    Ok(()) => {
                        keychain_entries.push(MigratedKeychainEntry { old_ref, new_ref });
                        Ok(())
                    }
                    Err(crate::DblError::Unsupported { .. }) => {
                        let fallback_ref = CredentialRef::new(
                            row.instance_id.clone(),
                            CredentialBackend::File,
                            row.new_key_ref.clone(),
                            row.username.clone(),
                        );
                        new_file.set(&fallback_ref, &secret)?;
                        update_credential_backend(staged_db, &row.instance_id, "file")
                    }
                    Err(err) => Err(err),
                }
            }),
        };

        if let Err(err) = res {
            // Roll back any newly written .localith keychain entries on fatal secret error.
            for entry in &keychain_entries {
                let _ = new_keyring.delete(&entry.new_ref);
            }
            return Err(migration_error(format!(
                "could not migrate credential for instance '{}': {}",
                row.instance_id,
                err.user_message()
            )));
        }
        migrated += 1;
    }

    Ok((migrated, keychain_entries))
}

fn update_credential_backend(staged_db: &Path, id: &InstanceId, backend: &str) -> Result<()> {
    let conn = Connection::open(staged_db)
        .map_err(|err| migration_error(format!("open staged state.db failed: {err}")))?;
    conn.execute(
        "UPDATE credentials SET backend = ?1 WHERE instance_id = ?2",
        rusqlite::params![backend, id.to_string()],
    )
    .map_err(|err| migration_error(format!("update credential backend failed: {err}")))?;
    Ok(())
}

fn stage_toolchains(old_root: &Path, staging: &Path, new_root: &Path) -> Result<bool> {
    let old_tc = old_root.join("toolchains");
    let old_bin = old_root.join("bin");
    let mut migrated = false;

    if old_tc.is_dir() {
        let staged_tc = staging.join("toolchains");
        copy_tree(&old_tc, &staged_tc)
            .map_err(|err| migration_error(format!("could not copy toolchains: {err}")))?;
        let old_ini = staged_tc.join("php").join("conf.d").join("99-dblocal.ini");
        let new_ini = staged_tc.join("php").join("conf.d").join("99-localith.ini");
        if old_ini.is_file() && !new_ini.exists() {
            fs::rename(&old_ini, &new_ini)?;
            rewrite_text_file(&new_ini, old_root, new_root)?;
        }
        migrated = true;
    }

    if old_bin.is_dir() {
        let staged_bin = staging.join("bin");
        copy_tree(&old_bin, &staged_bin)
            .map_err(|err| migration_error(format!("could not copy shims: {err}")))?;
        rewrite_shims_dir(&staged_bin, old_root, new_root)?;
        migrated = true;
    }

    Ok(migrated)
}

fn rewrite_shims_dir(bin_dir: &Path, old_root: &Path, new_root: &Path) -> Result<()> {
    for entry in fs::read_dir(bin_dir)? {
        let path = entry?.path();
        if path.is_file() {
            rewrite_shim_file(&path, old_root, new_root)?;
        }
    }
    Ok(())
}

fn rewrite_shim_file(path: &Path, old_root: &Path, new_root: &Path) -> Result<()> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(());
    };
    let updated = rewrite_path_text(&text, old_root, new_root)
        .replace("DBLocal", "Localith")
        .replace("dblocal", "localith");
    if updated != text {
        write_preserving_mode(path, updated.as_bytes())?;
    }
    Ok(())
}

fn rewrite_instance_configs(
    instances_dir: &Path,
    old_root: &Path,
    new_root: &Path,
) -> Result<usize> {
    let mut rewritten = 0usize;
    for entry in fs::read_dir(instances_dir)? {
        let inst_dir = entry?.path();
        if !inst_dir.is_dir() {
            continue;
        }
        for sub in [consts::DIR_DATA, consts::DIR_RUN] {
            let dir = inst_dir.join(sub);
            if !dir.is_dir() {
                continue;
            }
            for item in fs::read_dir(&dir)? {
                let path = item?.path();
                if path.is_file()
                    && is_config_file(&path)
                    && rewrite_text_file(&path, old_root, new_root)?
                {
                    rewritten += 1;
                }
            }
        }
    }
    Ok(rewritten)
}

fn is_config_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "conf" | "cnf" | "ini" | "env"
    )
}

fn rewrite_text_file(path: &Path, old_root: &Path, new_root: &Path) -> Result<bool> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(false);
    };
    let updated = rewrite_path_text(&text, old_root, new_root);
    if updated != text {
        write_preserving_mode(path, updated.as_bytes())?;
        return Ok(true);
    }
    Ok(false)
}

fn write_preserving_mode(path: &Path, bytes: &[u8]) -> Result<()> {
    let perms = fs::metadata(path)?.permissions();
    fs::write(path, bytes)?;
    fs::set_permissions(path, perms)?;
    Ok(())
}

/// Replaces occurrences of `old_root` with `new_root` in both native and
/// forward-slash forms (so Windows `my.cnf` forward-slash paths are rewritten too).
pub(crate) fn rewrite_path_text(text: &str, old_root: &Path, new_root: &Path) -> String {
    let old_native = old_root.to_string_lossy();
    let new_native = new_root.to_string_lossy();
    let mut out = text.replace(old_native.as_ref(), new_native.as_ref());
    let old_fwd = old_native.replace('\\', "/");
    let new_fwd = new_native.replace('\\', "/");
    if old_fwd != old_native.as_ref() {
        out = out.replace(&old_fwd, &new_fwd);
    }
    out
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    fs::create_dir_all(dst)?;
    let _ = fs::set_permissions(dst, meta.permissions());

    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        copy_entry(&from, &to)?;
    }
    Ok(())
}

fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        copy_symlink(from, to)?;
    } else if ft.is_dir() {
        copy_tree(from, to)?;
    } else if ft.is_file() {
        fs::copy(from, to)?;
        let _ = fs::set_permissions(to, meta.permissions());
    }
    // Skip sockets / FIFOs (e.g. stale Unix sockets in run/).
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    let target = fs::read_link(from)?;
    std::os::unix::fs::symlink(target, to)?;
    Ok(())
}

#[cfg(windows)]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    let target = fs::read_link(from)?;
    let target_is_dir = fs::metadata(from).map(|m| m.is_dir()).unwrap_or(false);
    if target_is_dir {
        std::os::windows::fs::symlink_dir(target, to)?;
    } else {
        std::os::windows::fs::symlink_file(target, to)?;
    }
    Ok(())
}
