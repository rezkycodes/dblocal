//! Automatic, crash-safe data migration from DBLocal (`~/.dblocal`) to Localith
//! (`~/.localith`).
//!
//! When `~/.dblocal` exists and `~/.localith` does not yet hold committed data,
//! Localith migrates instances, runtimes, secrets, settings, toolchains, shims,
//! config backups, and the login unit in a staged, idempotent sequence:
//!
//! 1. Acquire an exclusive migration lock at `<new>/ipc/migrate.lock` (so two
//!    concurrent CLI/GUI launches can never race or delete each other's files),
//!    then re-check whether migration is still needed.
//! 2. Acquire `<old>/ipc/app.lock` (non-blocking) so we never migrate underneath
//!    a running DBLocal GUI.
//! 3. Clean up any partial state from an earlier interrupted run, first stopping
//!    any server belonging to the incomplete `<new>` home.
//! 4. Cleanly stop any database servers started by DBLocal via proper engine
//!    shutdown using the legacy `.dblocal` keychain service.
//! 5. Copy everything into `<new>/.migration-staging`, rewriting absolute paths
//!    in `state.db`, generated engine config files, and toolchain shims, and
//!    copying secrets (`dblocal:<id>` -> `localith:<id>`) without deleting old
//!    data or old keychain entries yet. Real copy/rewrite/secret errors are
//!    fatal, roll back, and report the reason.
//! 6. Promote staged files into `<new>` under `.migration-in-progress` and
//!    attempt to start-verify every migrated instance under Localith. Individual
//!    start failures (e.g. busy port, missing runtime) are non-fatal: migration
//!    still commits so the user can open Localith, while `~/.dblocal` and its
//!    keychain entries are kept intact and every unverified instance is reported.
//! 7. Remove `.migration-in-progress`, migrate the login item, and delete
//!    `<old>` plus legacy `.dblocal` keychain entries ONLY when every migrated
//!    instance was verified.

mod stage;
mod verify;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::DblError;
use crate::autostart::{CommandRunner, SystemRunner};
use crate::consts;
use crate::error::Result;

/// Legacy DBLocal data home directory name.
pub const OLD_HOME_DIR_NAME: &str = ".dblocal";
/// Legacy DBLocal config backups directory name.
pub const OLD_BACKUPS_DIR_NAME: &str = "dblocal-backups";
/// Legacy DBLocal keychain service name.
pub const OLD_KEYRING_SERVICE: &str = ".dblocal";
/// Legacy DBLocal credential key prefix.
pub const OLD_KEY_PREFIX: &str = "dblocal:";
/// New Localith credential key prefix.
pub const NEW_KEY_PREFIX: &str = "localith:";
/// Exclusive lock file held inside `<new_root>/ipc/` for the entire migration.
pub const MIGRATE_LOCK_FILE: &str = "migrate.lock";
/// Staging directory created inside the target Localith home during migration.
pub(crate) const STAGING_DIR_NAME: &str = ".migration-staging";
/// Marker file present while promoted files are awaiting instance verification.
pub(crate) const IN_PROGRESS_MARKER: &str = ".migration-in-progress";

/// An instance that was migrated but could not be start-verified (e.g. busy
/// port, missing runtime, or already broken before migration).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedInstance {
    name: String,
    reason: String,
}

impl UnverifiedInstance {
    /// Creates a record of an unverified instance.
    pub fn new(name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            reason: reason.into(),
        }
    }

    /// Name of the migrated instance that could not be verified.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Human-readable reason verification did not succeed (never a secret).
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// One shell or environment PATH reference to `~/.dblocal/bin` that the user
/// should update manually. Localith never edits shell rc files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathNotice {
    /// Human-readable location (e.g. `PATH` or `~/.bashrc`).
    location: String,
    /// Suggested replacement line or instruction.
    suggestion: String,
}

impl PathNotice {
    /// Creates a new PATH update notice.
    pub fn new(location: impl Into<String>, suggestion: impl Into<String>) -> Self {
        Self {
            location: location.into(),
            suggestion: suggestion.into(),
        }
    }

    /// Where the legacy `~/.dblocal/bin` reference was found.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// Suggested update for the user.
    pub fn suggestion(&self) -> &str {
        &self.suggestion
    }
}

/// Summary of a completed DBLocal -> Localith migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    old_root: PathBuf,
    new_root: PathBuf,
    instances_migrated: usize,
    instances_verified: usize,
    unverified_instances: Vec<UnverifiedInstance>,
    old_data_kept: bool,
    secrets_migrated: usize,
    toolchains_migrated: bool,
    login_item_migrated: bool,
    path_notices: Vec<PathNotice>,
}

impl MigrationReport {
    /// Legacy data home that was migrated.
    pub fn old_root(&self) -> &Path {
        &self.old_root
    }

    /// New Localith data home.
    pub fn new_root(&self) -> &Path {
        &self.new_root
    }

    /// Number of database instances migrated.
    pub fn instances_migrated(&self) -> usize {
        self.instances_migrated
    }

    /// Number of database instances verified to start under Localith.
    pub fn instances_verified(&self) -> usize {
        self.instances_verified
    }

    /// Instances that could not be start-verified during migration.
    pub fn unverified_instances(&self) -> &[UnverifiedInstance] {
        &self.unverified_instances
    }

    /// `true` when `~/.dblocal` and legacy keychain entries were kept untouched
    /// because at least one instance could not be verified.
    pub fn old_data_kept(&self) -> bool {
        self.old_data_kept
    }

    /// Number of instance credentials migrated.
    pub fn secrets_migrated(&self) -> usize {
        self.secrets_migrated
    }

    /// Whether toolchains and shims were migrated.
    pub fn toolchains_migrated(&self) -> bool {
        self.toolchains_migrated
    }

    /// Whether a legacy DBLocal login item was migrated to Localith.
    pub fn login_item_migrated(&self) -> bool {
        self.login_item_migrated
    }

    /// Shell rc files or `PATH` entries still referencing `~/.dblocal/bin`.
    pub fn path_notices(&self) -> &[PathNotice] {
        &self.path_notices
    }

    /// Formats a concise, user-facing summary of the migration.
    pub fn format_summary(&self) -> String {
        let mut lines = vec![format!(
            "Migrated DBLocal data from {} to {} ({} instance(s), {} verified, {} secret(s)).",
            self.old_root.display(),
            self.new_root.display(),
            self.instances_migrated,
            self.instances_verified,
            self.secrets_migrated,
        )];
        if !self.unverified_instances.is_empty() {
            lines.push("Could not verify the following instance(s):".to_owned());
            for item in &self.unverified_instances {
                lines.push(format!("  - {}: {}", item.name(), item.reason()));
            }
        }
        if self.old_data_kept {
            lines.push(format!(
                "Kept {} and its legacy keychain entries untouched until all instances are verified.",
                self.old_root.display()
            ));
        }
        if self.toolchains_migrated {
            lines.push("Migrated toolchains and updated shims in bin/.".to_owned());
        }
        if self.login_item_migrated {
            lines.push("Replaced the DBLocal login item with Localith.".to_owned());
        }
        for notice in &self.path_notices {
            lines.push(format!(
                "Update PATH in {}: {}",
                notice.location(),
                notice.suggestion()
            ));
        }
        lines.join("\n")
    }
}

/// Outcome of checking for and performing data migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// No migration was needed (no legacy home, or Localith already has data).
    NotNeeded,
    /// Data was migrated (and committed).
    Migrated(MigrationReport),
}

/// Options controlling migration behaviour (used by production and tests).
#[derive(Clone)]
pub struct MigrateOptions {
    verify_instances: bool,
    migrate_login_item: bool,
    home_dir: Option<PathBuf>,
    config_home: Option<PathBuf>,
    current_exe: Option<PathBuf>,
    runner: Arc<dyn CommandRunner>,
}

impl std::fmt::Debug for MigrateOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrateOptions")
            .field("verify_instances", &self.verify_instances)
            .field("migrate_login_item", &self.migrate_login_item)
            .field("home_dir", &self.home_dir)
            .field("config_home", &self.config_home)
            .finish()
    }
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self {
            verify_instances: true,
            migrate_login_item: true,
            home_dir: resolve_home_dir(),
            config_home: resolve_config_home(),
            current_exe: std::env::current_exe().ok(),
            runner: Arc::new(SystemRunner),
        }
    }
}

impl MigrateOptions {
    /// Sets whether migrated instances are start-verified under Localith.
    pub fn with_verify_instances(mut self, verify: bool) -> Self {
        self.verify_instances = verify;
        self
    }

    /// Sets whether a legacy DBLocal login item is migrated.
    pub fn with_migrate_login_item(mut self, migrate: bool) -> Self {
        self.migrate_login_item = migrate;
        self
    }

    /// Overrides the user home directory scanned (read-only) for PATH notices.
    pub fn with_home_dir(mut self, home: Option<PathBuf>) -> Self {
        self.home_dir = home;
        self
    }

    /// Overrides the XDG config home used for login-item migration.
    pub fn with_config_home(mut self, config_home: Option<PathBuf>) -> Self {
        self.config_home = config_home;
        self
    }

    /// Overrides the current executable path recorded in a migrated login item.
    pub fn with_current_exe(mut self, exe: Option<PathBuf>) -> Self {
        self.current_exe = exe;
        self
    }

    /// Injects a command runner for login-item migration (tests).
    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }
}

/// Checks the default user home (`~/.dblocal` -> `~/.localith`) and migrates if
/// needed. Skips migration when `LOCALITH_HOME` is explicitly set.
pub fn maybe_migrate_from_env() -> Result<MigrationOutcome> {
    if std::env::var_os(consts::ENV_LOCALITH_HOME)
        .filter(|v| !v.is_empty())
        .is_some()
    {
        return Ok(MigrationOutcome::NotNeeded);
    }
    let Some(home) = resolve_home_dir() else {
        return Ok(MigrationOutcome::NotNeeded);
    };
    let old_root = home.join(OLD_HOME_DIR_NAME);
    let new_root = home.join(consts::HOME_DIR_NAME);
    migrate_home(&old_root, &new_root, &MigrateOptions::default())
}

/// Returns `true` if `old_root` holds DBLocal data and `new_root` does not yet
/// hold committed Localith data.
pub fn should_migrate(old_root: &Path, new_root: &Path) -> bool {
    if old_root == new_root || !has_legacy_data(old_root) {
        return false;
    }
    if new_root.join(IN_PROGRESS_MARKER).exists() || new_root.join(STAGING_DIR_NAME).exists() {
        return true;
    }
    !new_root.join(consts::STATE_DB_FILE).exists()
}

/// Runs the staged, crash-safe migration from `old_root` to `new_root`.
pub fn migrate_home(
    old_root: &Path,
    new_root: &Path,
    options: &MigrateOptions,
) -> Result<MigrationOutcome> {
    // Fast-path check before creating `<new_root>/ipc/migrate.lock`.
    if !should_migrate(old_root, new_root) {
        return Ok(MigrationOutcome::NotNeeded);
    }

    // 1. Hold an exclusive migration lock in `<new_root>/ipc/migrate.lock` for
    //    the whole migration so concurrent CLI/GUI processes never race.
    let _migrate_lock = stage::acquire_migration_lock(new_root)?;

    // Re-check under the lock in case another process just committed.
    if !should_migrate(old_root, new_root) {
        return Ok(MigrationOutcome::NotNeeded);
    }

    tracing::info!(
        old = %old_root.display(),
        new = %new_root.display(),
        "starting DBLocal -> Localith data migration"
    );

    // 2. Refuse to migrate underneath a running DBLocal GUI app.
    let _old_lock = stage::acquire_old_app_lock(old_root)?;

    // 3. Stop any stale servers belonging to an incomplete `<new_root>` and
    //    clean up partial files left by a previously interrupted migration.
    verify::cleanup_incomplete_new_root(new_root)?;

    // 4. Cleanly stop any database servers started by DBLocal (using the legacy
    //    `.dblocal` keychain service so password-authenticated shutdown works).
    let previously_running = stage::stop_old_instances(old_root)?;

    // 5. Stage copies and rewrite paths/secrets without touching old_root.
    //    Any real copy, path-rewrite, or secret failure is fatal with rollback.
    let staging = new_root.join(STAGING_DIR_NAME);
    let staged = match stage::stage_migration(old_root, &staging, new_root) {
        Ok(staged) => staged,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(err);
        }
    };

    // 6. Promote staged files under `.migration-in-progress` and verify instances.
    //    Individual instance start failures are non-fatal: we still commit so
    //    Localith opens, while keeping `~/.dblocal` and legacy secrets intact.
    if let Err(err) = verify::promote_staging(&staging, new_root) {
        let _ = verify::rollback_failed_migration(new_root, &staged.keychain_entries);
        return Err(migration_error(format!(
            "could not promote staged migration files: {err}"
        )));
    }
    let (verified_count, unverified_instances) = if options.verify_instances {
        verify::verify_migrated_instances(new_root, &previously_running)
    } else {
        (0, Vec::new())
    };
    let keep_old_data = !unverified_instances.is_empty();

    // 7. Commit migration: migrate login item, remove marker, and only remove
    //    `<old_root>` + legacy `.dblocal` keychain entries when all verified.
    let login_item_migrated = if options.migrate_login_item {
        verify::migrate_login_item(
            options.home_dir.as_deref(),
            options.config_home.as_deref(),
            options.runner.clone(),
            options.current_exe.as_deref(),
        )
    } else {
        false
    };

    verify::finalize_migration(old_root, new_root, &staged.keychain_entries, keep_old_data)?;

    let path_notices = verify::detect_path_notices(old_root, new_root, options.home_dir.as_deref());
    let report = MigrationReport {
        old_root: old_root.to_path_buf(),
        new_root: new_root.to_path_buf(),
        instances_migrated: staged.instances_migrated,
        instances_verified: verified_count,
        unverified_instances,
        old_data_kept: keep_old_data,
        secrets_migrated: staged.secrets_migrated,
        toolchains_migrated: staged.toolchains_migrated,
        login_item_migrated,
        path_notices,
    };
    tracing::info!(
        instances = report.instances_migrated,
        verified = report.instances_verified,
        unverified = report.unverified_instances.len(),
        old_data_kept = report.old_data_kept,
        secrets = report.secrets_migrated,
        "completed DBLocal -> Localith data migration"
    );
    Ok(MigrationOutcome::Migrated(report))
}

fn has_legacy_data(old_root: &Path) -> bool {
    if !old_root.is_dir() {
        return false;
    }
    old_root.join(consts::STATE_DB_FILE).is_file()
        || old_root.join(consts::DIR_INSTANCES).is_dir()
        || old_root.join("toolchains").is_dir()
}

fn resolve_home_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw));
    }
    #[cfg(windows)]
    if let Some(raw) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw));
    }
    None
}

fn resolve_config_home() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw));
    }
    resolve_home_dir().map(|h| h.join(".config"))
}

pub(crate) fn migration_error(reason: impl Into<String>) -> DblError {
    DblError::MigrationFailed {
        reason: reason.into(),
    }
}

pub(crate) fn migration_blocked(reason: impl Into<String>) -> DblError {
    DblError::MigrationBlocked {
        reason: reason.into(),
    }
}
