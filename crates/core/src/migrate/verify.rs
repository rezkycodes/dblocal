//! Promotion, instance start-verification, rollback, login-item migration,
//! final cleanup, and PATH notice detection for DBLocal -> Localith migration.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::autostart::{CommandRunner, LoginItem, platform_backend};
use crate::consts;
use crate::error::Result;
use crate::instance::{LocalService, ServiceOptions};
use crate::model::{EngineKey, InstanceId, InstanceStatus};
use crate::paths::DblPaths;
use crate::platform::Os;
use crate::secrets::{KeyringBackend, SecretBackend};
use crate::service::DblService;
use crate::single_instance::IPC_DIR;

use super::stage::{MigratedKeychainEntry, ensure_private_dir};
use super::{
    IN_PROGRESS_MARKER, OLD_HOME_DIR_NAME, OLD_KEYRING_SERVICE, PathNotice, STAGING_DIR_NAME,
    migration_error,
};

/// Removes partial migration state left inside `new_root` by an interrupted or
/// failed prior run, while preserving `ipc/` (which may hold our active app
/// lock).
pub(crate) fn cleanup_incomplete_new_root(new_root: &Path) -> Result<()> {
    let staging = new_root.join(STAGING_DIR_NAME);
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    let marker = new_root.join(IN_PROGRESS_MARKER);
    if marker.exists() {
        remove_migrated_entries(new_root)?;
        let _ = fs::remove_file(&marker);
    }
    Ok(())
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

/// Verifies that every migrated instance whose runtime is installed can start
/// cleanly under Localith.
///
/// Instances that were NOT running before migration are stopped cleanly again
/// after verification. If any instance fails to start, every instance started
/// during verification is stopped cleanly and an error is returned.
pub(crate) fn verify_migrated_instances(
    new_root: &Path,
    previously_running: &[InstanceId],
) -> Result<usize> {
    if !new_root.join(consts::STATE_DB_FILE).is_file() {
        return Ok(0);
    }
    let new_paths = DblPaths::with_root(new_root);
    let service = LocalService::new(new_paths, ServiceOptions::one_shot())?;
    let views = service.list_instances()?;
    let mut started_now: Vec<InstanceId> = Vec::new();
    let mut verified = 0usize;

    for view in &views {
        tracing::info!(
            instance = %view.name,
            "verifying migrated instance starts under Localith"
        );
        if let Err(err) = service
            .start_instance(&view.id)
            .and_then(|_| wait_for_running(&service, &view.id, view.engine))
        {
            stop_all_best_effort(&service, &started_now);
            return Err(migration_error(format!(
                "migrated instance '{}' failed to start under Localith: {}",
                view.name,
                err.user_message()
            )));
        }
        verified += 1;
        let keep_running = previously_running.contains(&view.id);
        if keep_running {
            started_now.push(view.id.clone());
        } else {
            let _ = service.stop_instance(&view.id);
            let _ = wait_for_stopped(&service, &view.id);
        }
    }
    Ok(verified)
}

fn wait_for_running(service: &LocalService, id: &InstanceId, engine: EngineKey) -> Result<()> {
    let timeout_secs = match engine {
        EngineKey::Valkey | EngineKey::Redis => consts::START_TIMEOUT_VALKEY_SECS,
        EngineKey::Rustfs => consts::START_TIMEOUT_RUSTFS_SECS,
        _ => consts::START_TIMEOUT_SECS,
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs + 10);
    loop {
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
                    "instance '{}' entered failed state during migration verification",
                    view.name
                )));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(migration_error(format!(
                "timed out waiting for migrated instance '{}' to start",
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

fn stop_all_best_effort(service: &LocalService, ids: &[InstanceId]) {
    for id in ids {
        let _ = service.stop_instance(id);
        let _ = wait_for_stopped(service, id);
    }
}

/// Rolls back `new_root` and any newly written `.localith` keychain entries
/// after a failed verification, leaving `old_root` and `.dblocal` secrets intact.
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

/// Commits the migration after verification succeeded: removes the in-progress
/// marker, deletes migrated legacy `.dblocal` keychain entries, and removes
/// `old_root`.
pub(crate) fn finalize_migration(
    old_root: &Path,
    new_root: &Path,
    keychain_entries: &[MigratedKeychainEntry],
) -> Result<()> {
    let marker = new_root.join(IN_PROGRESS_MARKER);
    if marker.exists() {
        fs::remove_file(&marker)?;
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
