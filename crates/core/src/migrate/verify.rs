//! Promotion, instance start-verification, rollback, login-item migration,
//! final cleanup, and PATH notice detection for DBLocal -> Localith migration.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use rusqlite::Connection;

use crate::autostart::{CommandRunner, LoginItem, platform_backend};
use crate::consts;
use crate::error::Result;
use crate::instance::{LocalService, ServiceOptions};
use crate::model::{EngineKey, InstanceId, InstanceStatus};
use crate::paths::DblPaths;
use crate::platform::Os;
use crate::process::ProcessIdentity;
use crate::secrets::{KeyringBackend, SecretBackend};
use crate::service::{DblService, OperationId, ServiceEvent};
use crate::single_instance::IPC_DIR;

use super::stage::{MigratedKeychainEntry, ensure_private_dir};
use super::{
    IN_PROGRESS_MARKER, OLD_HOME_DIR_NAME, OLD_KEYRING_SERVICE, PathNotice, STAGING_DIR_NAME,
    UnverifiedInstance, migration_error,
};

/// Removes partial migration state left inside `new_root` by an interrupted or
/// failed prior run, first stopping any running servers that belong to the
/// incomplete `new_root` while preserving `ipc/`.
pub(crate) fn cleanup_incomplete_new_root(new_root: &Path) -> Result<()> {
    let staging = new_root.join(STAGING_DIR_NAME);
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    let marker = new_root.join(IN_PROGRESS_MARKER);
    if marker.exists() {
        stop_incomplete_new_root_servers(new_root);
        remove_migrated_entries(new_root)?;
        let _ = fs::remove_file(&marker);
    }
    Ok(())
}

/// Best-effort clean shutdown of any database servers left running under an
/// interrupted `<new_root>` before its directories are deleted.
fn stop_incomplete_new_root_servers(new_root: &Path) {
    let db_path = new_root.join(consts::STATE_DB_FILE);
    if !db_path.is_file() {
        return;
    }
    // 1. Try normal LocalService stop for any Running instance.
    let new_paths = DblPaths::with_root(new_root);
    if let Ok(service) = LocalService::new(new_paths, ServiceOptions::one_shot())
        && let Ok(views) = service.list_instances()
    {
        for view in views {
            if view.status == InstanceStatus::Running {
                tracing::info!(
                    instance = %view.name,
                    "stopping stale server from interrupted migration before cleanup"
                );
                let _ = service.stop_instance(&view.id);
                let _ = wait_for_stopped(&service, &view.id);
            }
        }
    }
    // 2. If any recorded PID in state.db is still alive and positively matches
    //    its stored exe + start time, terminate it safely before deleting files.
    terminate_remaining_recorded_pids(&db_path);
}

fn terminate_remaining_recorded_pids(db_path: &Path) {
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT pid, process_started_at_secs, process_started_at_nanos, process_exe \
         FROM instances WHERE pid IS NOT NULL",
    ) else {
        return;
    };
    let rows: Vec<(i64, i64, i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .ok()
        .map(|iter| iter.filter_map(std::result::Result::ok).collect())
        .unwrap_or_default();
    let grace = Duration::from_secs(5);
    for (pid_raw, secs, nanos, exe) in rows {
        let Ok(pid) = u32::try_from(pid_raw) else {
            continue;
        };
        let Ok(secs_u64) = u64::try_from(secs) else {
            continue;
        };
        let Ok(nanos_u32) = u32::try_from(nanos) else {
            continue;
        };
        let started = UNIX_EPOCH + Duration::new(secs_u64, nanos_u32);
        if let Ok(ident) = ProcessIdentity::new(pid, PathBuf::from(exe), started) {
            let _ = crate::process::terminate(&ident, grace);
        }
    }
}

/// Promotes staged entries into `new_root` under `.migration-in-progress`.
pub(crate) fn promote_staging(staging: &Path, new_root: &Path) -> Result<()> {
    ensure_private_dir(new_root)?;
    fs::write(new_root.join(IN_PROGRESS_MARKER), b"migrating\n")?;
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        let src = entry.path();
        let dst = new_root.join(entry.file_name());
        if dst.exists() {
            if dst.is_dir() {
                fs::remove_dir_all(&dst)?;
            } else {
                fs::remove_file(&dst)?;
            }
        }
        fs::rename(&src, &dst)?;
    }
    fs::remove_dir_all(staging)?;
    Ok(())
}

/// Attempts to start-verify every migrated instance under Localith.
///
/// Failures for individual instances (e.g. port busy, missing runtime, or
/// broken config) are recorded in the returned [`UnverifiedInstance`] list
/// rather than aborting migration. Instances that were NOT running before
/// migration are stopped cleanly again after verification.
pub(crate) fn verify_migrated_instances(
    new_root: &Path,
    previously_running: &[InstanceId],
) -> (usize, Vec<UnverifiedInstance>) {
    if !new_root.join(consts::STATE_DB_FILE).is_file() {
        return (0, Vec::new());
    }
    let new_paths = DblPaths::with_root(new_root);
    let service = match LocalService::new(new_paths, ServiceOptions::one_shot()) {
        Ok(s) => s,
        Err(err) => {
            return (
                0,
                vec![UnverifiedInstance::new(
                    "<service>",
                    format!("could not open Localith service: {}", err.user_message()),
                )],
            );
        }
    };
    let views = match service.list_instances() {
        Ok(v) => v,
        Err(err) => {
            return (
                0,
                vec![UnverifiedInstance::new(
                    "<service>",
                    format!("could not list migrated instances: {}", err.user_message()),
                )],
            );
        }
    };

    let mut verified = 0usize;
    let mut unverified = Vec::new();

    for view in &views {
        tracing::info!(
            instance = %view.name,
            "verifying migrated instance starts under Localith"
        );
        let mut events = service.subscribe();
        match service
            .start_instance(&view.id)
            .and_then(|op_id| wait_for_running(&service, &view.id, view.engine, op_id, &mut events))
        {
            Ok(()) => {
                verified += 1;
                if !previously_running.contains(&view.id) {
                    let _ = service.stop_instance(&view.id);
                    let _ = wait_for_stopped(&service, &view.id);
                }
            }
            Err(err) => {
                let reason = unverified_reason(&err);
                tracing::warn!(
                    instance = %view.name,
                    reason = %reason,
                    "migrated instance could not be verified; keeping ~/.dblocal intact"
                );
                let _ = service.stop_instance(&view.id);
                let _ = wait_for_stopped(&service, &view.id);
                unverified.push(UnverifiedInstance::new(view.name.to_string(), reason));
            }
        }
    }
    (verified, unverified)
}

fn unverified_reason(err: &crate::DblError) -> String {
    match err {
        crate::DblError::MigrationFailed { reason } => reason.clone(),
        crate::DblError::PortInUse { port } => format!("port {port} is already in use"),
        other => other.user_message(),
    }
}

fn wait_for_running(
    service: &LocalService,
    id: &InstanceId,
    engine: EngineKey,
    op_id: OperationId,
    events: &mut tokio::sync::broadcast::Receiver<ServiceEvent>,
) -> Result<()> {
    let timeout_secs = match engine {
        EngineKey::Valkey | EngineKey::Redis => consts::START_TIMEOUT_VALKEY_SECS,
        EngineKey::Rustfs => consts::START_TIMEOUT_RUSTFS_SECS,
        _ => consts::START_TIMEOUT_SECS,
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs + 10);
    loop {
        while let Ok(ev) = events.try_recv() {
            if let ServiceEvent::OperationFinished {
                id: finished_id,
                result: Err(err),
            } = ev
                && finished_id == op_id
            {
                return Err(migration_error(format!("[{}] {}", err.code, err.message)));
            }
        }
        let view = service
            .list_instances()?
            .into_iter()
            .find(|v| &v.id == id)
            .ok_or_else(|| {
                migration_error(format!("instance '{id}' disappeared during verification"))
            })?;
        match view.status {
            InstanceStatus::Running => return Ok(()),
            InstanceStatus::Failed => {
                return Err(migration_error(format!(
                    "instance '{}' failed to start under Localith",
                    view.name
                )));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(migration_error(format!(
                "timed out waiting for '{}' to start",
                view.name
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_for_stopped(service: &LocalService, id: &InstanceId) -> Result<()> {
    let deadline = Instant::now()
        + Duration::from_secs(consts::STOP_GRACE_SECS + consts::STOP_ESCALATION_SECS + 5);
    loop {
        let Some(view) = service.list_instances()?.into_iter().find(|v| &v.id == id) else {
            return Ok(());
        };
        if matches!(
            view.status,
            InstanceStatus::Stopped | InstanceStatus::Failed
        ) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Rolls back `new_root` and any newly written `.localith` keychain entries
/// after a fatal staging/promotion error, leaving `old_root` and `.dblocal`
/// secrets intact.
pub(crate) fn rollback_failed_migration(
    new_root: &Path,
    keychain_entries: &[MigratedKeychainEntry],
) -> Result<()> {
    let new_keyring = KeyringBackend::new();
    for entry in keychain_entries {
        let _ = new_keyring.delete(&entry.new_ref);
    }
    remove_migrated_entries(new_root)?;
    let _ = fs::remove_file(new_root.join(IN_PROGRESS_MARKER));
    Ok(())
}

/// Commits the migration: removes the in-progress marker. Only deletes migrated
/// legacy `.dblocal` keychain entries and `old_root` when `keep_old_data` is
/// `false` (i.e. every migrated instance was verified).
pub(crate) fn finalize_migration(
    old_root: &Path,
    new_root: &Path,
    keychain_entries: &[MigratedKeychainEntry],
    keep_old_data: bool,
) -> Result<()> {
    let marker = new_root.join(IN_PROGRESS_MARKER);
    if marker.exists() {
        fs::remove_file(&marker)?;
    }

    if keep_old_data {
        return Ok(());
    }

    let old_keyring = KeyringBackend::for_service(OLD_KEYRING_SERVICE);
    for entry in keychain_entries {
        let _ = old_keyring.delete(&entry.old_ref);
    }

    if old_root.exists() {
        fs::remove_dir_all(old_root)?;
    }
    Ok(())
}

fn remove_migrated_entries(new_root: &Path) -> Result<()> {
    if !new_root.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(new_root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == IPC_DIR || name == IN_PROGRESS_MARKER {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Replaces a legacy DBLocal login item with a Localith login item if one was
/// installed. Never touches unrelated units or registry values.
pub(crate) fn migrate_login_item(
    home: Option<&Path>,
    config_home: Option<&Path>,
    runner: Arc<dyn CommandRunner>,
    current_exe: Option<&Path>,
) -> bool {
    let (Some(home), Some(config_home), Some(exe)) = (home, config_home, current_exe) else {
        return false;
    };
    let os = Os::current();
    if !legacy_login_item_exists(os, home, config_home, &runner) {
        return false;
    }
    let Ok(item) = LoginItem::for_exe(exe.to_path_buf()) else {
        return false;
    };
    let backend = platform_backend(os, home, config_home, runner.clone());
    if backend.enable(&item).is_err() {
        return false;
    }
    remove_legacy_login_item(os, home, config_home, &runner);
    true
}

fn legacy_login_item_exists(
    os: Os,
    home: &Path,
    config_home: &Path,
    runner: &Arc<dyn CommandRunner>,
) -> bool {
    match os {
        Os::Linux => {
            config_home
                .join("systemd")
                .join("user")
                .join("dblocal.service")
                .exists()
                || config_home
                    .join("autostart")
                    .join("dblocal.desktop")
                    .exists()
        }
        Os::Macos => home
            .join("Library")
            .join("LaunchAgents")
            .join("dev.dblocal.DBLocal.plist")
            .exists(),
        Os::Windows => runner
            .run(
                "reg",
                &[
                    "query".to_owned(),
                    crate::autostart::REGISTRY_RUN_KEY.to_owned(),
                    "/v".to_owned(),
                    "DBLocal".to_owned(),
                ],
            )
            .is_ok_and(|out| out.success()),
    }
}

fn remove_legacy_login_item(
    os: Os,
    home: &Path,
    config_home: &Path,
    runner: &Arc<dyn CommandRunner>,
) {
    match os {
        Os::Linux => {
            let user_dir = config_home.join("systemd").join("user");
            let unit = user_dir.join("dblocal.service");
            if unit.exists() {
                let _ = runner.run(
                    "systemctl",
                    &[
                        "--user".to_owned(),
                        "disable".to_owned(),
                        "dblocal.service".to_owned(),
                    ],
                );
                let _ = fs::remove_file(&unit);
                for wants in ["graphical-session.target.wants", "default.target.wants"] {
                    let _ = fs::remove_file(user_dir.join(wants).join("dblocal.service"));
                }
                let _ = runner.run(
                    "systemctl",
                    &["--user".to_owned(), "daemon-reload".to_owned()],
                );
            }
            let desktop = config_home.join("autostart").join("dblocal.desktop");
            if desktop.exists() {
                let _ = fs::remove_file(desktop);
            }
        }
        Os::Macos => {
            let plist = home
                .join("Library")
                .join("LaunchAgents")
                .join("dev.dblocal.DBLocal.plist");
            if plist.exists() {
                let _ = runner.run(
                    "launchctl",
                    &["unload".to_owned(), plist.display().to_string()],
                );
                let _ = fs::remove_file(plist);
            }
        }
        Os::Windows => {
            let _ = runner.run(
                "reg",
                &[
                    "delete".to_owned(),
                    crate::autostart::REGISTRY_RUN_KEY.to_owned(),
                    "/v".to_owned(),
                    "DBLocal".to_owned(),
                    "/f".to_owned(),
                ],
            );
        }
    }
}

/// Scans `PATH` and common shell rc files (strictly read-only!) for references
/// to `~/.dblocal/bin` so the user knows what to update.
pub(crate) fn detect_path_notices(
    old_root: &Path,
    new_root: &Path,
    home: Option<&Path>,
) -> Vec<PathNotice> {
    let mut notices = Vec::new();
    let old_bin = old_root.join("bin");
    let new_bin = new_root.join("bin");
    let old_bin_str = old_bin.to_string_lossy();
    let rel_marker = format!("{OLD_HOME_DIR_NAME}/bin");
    let new_rel = format!("{}/bin", consts::HOME_DIR_NAME);

    if let Some(path_val) = std::env::var_os("PATH")
        && std::env::split_paths(&path_val).any(|p| p == old_bin)
    {
        notices.push(PathNotice::new(
            "PATH",
            format!("replace {} with {}", old_bin.display(), new_bin.display()),
        ));
    }

    let Some(home_dir) = home else {
        return notices;
    };
    let candidates: [PathBuf; 5] = [
        home_dir.join(".bashrc"),
        home_dir.join(".zshrc"),
        home_dir.join(".profile"),
        home_dir.join(".bash_profile"),
        home_dir.join(".config").join("fish").join("config.fish"),
    ];
    for rc in candidates {
        let Ok(content) = fs::read_to_string(&rc) else {
            continue;
        };
        if content.contains(rel_marker.as_str()) || content.contains(old_bin_str.as_ref()) {
            notices.push(PathNotice::new(
                rc.display().to_string(),
                format!("replace {rel_marker} with {new_rel}"),
            ));
        }
    }
    notices
}
