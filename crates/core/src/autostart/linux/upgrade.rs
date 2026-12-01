//! Refreshing an existing, outdated `dblocal.service` in place.
//!
//! A login item enabled by an older build keeps running with that build's unit
//! body. If the body is one this product wrote, the fix must reach it without the
//! user toggling autostart again. This module rebuilds the current body and
//! compares it with what is on disk; only a byte-identical match to a known past
//! body is upgraded. Anything else (a hand-edited unit, a unit from another
//! packager) is left untouched and the caller is asked to warn.
//!
//! It never creates a unit and never enables one: the decision to write is taken
//! by [`LinuxBackend::refresh_existing_unit`], which only runs when a `.wants`
//! symlink proves the item is already enabled.

use std::fs;

use super::super::backend::AutostartBackend;
use super::super::backend::LoginItem;
use super::super::error::{AutostartError, AutostartResult};
use super::LinuxBackend;

/// What a refresh found and did to an existing unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitRefresh {
    /// The item is not enabled, so nothing was read or written.
    NotEnabled,
    /// The unit already carries the current body; nothing changed.
    UpToDate,
    /// A known older body was replaced with the current one.
    Upgraded,
    /// The unit body is not one this product wrote; it was left untouched.
    Unrecognised,
}

impl UnitRefresh {
    /// Whether a write happened, so the caller knows to run `daemon-reload`.
    pub fn wrote(self) -> bool {
        matches!(self, Self::Upgraded)
    }

    /// Whether the caller should warn that the item was not refreshed.
    pub fn should_warn(self) -> bool {
        matches!(self, Self::Unrecognised)
    }
}

impl LinuxBackend {
    /// Refreshes the `systemd --user` unit file when it is ours, unmodified and
    /// outdated.
    ///
    /// Returns [`UnitRefresh::NotEnabled`] when this home is not using the
    /// systemd unit (no `.wants` symlink, or the `.wants` target is not our
    /// file), so a machine on the XDG fallback is never touched here. When the
    /// unit is enabled:
    ///
    /// - a current body is [`UnitRefresh::UpToDate`];
    /// - a body matching a known historical template is rewritten and reported
    ///   [`UnitRefresh::Upgraded`] (the caller then runs `daemon-reload`);
    /// - anything else is left alone and reported [`UnitRefresh::Unrecognised`].
    ///
    /// This never writes `.wants` symlinks and never calls `systemctl enable`, so
    /// it cannot newly create or enable a login item.
    pub fn refresh_existing_unit(&self, item: &LoginItem) -> AutostartResult<UnitRefresh> {
        if !self.status()?.enabled || !self.is_systemd_item() {
            return Ok(UnitRefresh::NotEnabled);
        }
        let exec = super::systemd_exec_line(item)?;
        let current = current_unit_body(&exec);
        let existing = match fs::read_to_string(self.unit_path()) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // The `.wants` symlink points at a unit that is gone. Recreating
                // it here would be "creating a login item", which this method
                // must not do; leave the broken state for a warn.
                return Ok(UnitRefresh::Unrecognised);
            }
            Err(_) => {
                return Err(AutostartError::StatusFailed {
                    detail: "could not read the existing dblocal.service".to_owned(),
                });
            }
        };
        if existing == current {
            return Ok(UnitRefresh::UpToDate);
        }
        if !is_recognised_previous_body(&existing, &exec) {
            return Ok(UnitRefresh::Unrecognised);
        }
        super::write_file(self.unit_path(), &current)?;
        Ok(UnitRefresh::Upgraded)
    }

    /// Whether the enabled item in this home is the systemd unit, not the XDG
    /// desktop entry. Status reports the unit path for both a live unit and a
    /// bare (un-enabling) unit file, so the location alone is not enough; the
    /// unit must also exist.
    fn is_systemd_item(&self) -> bool {
        self.status()
            .map(|status| status.location == self.unit_path() && self.unit_path().exists())
            .unwrap_or(false)
    }
}

impl LinuxBackend {
    /// The [`AutostartBackend::refresh_existing`] implementation, kept here so
    /// the trait impl in `linux.rs` stays a one-line delegation.
    pub(super) fn refresh_existing_impl(
        &self,
        item: &LoginItem,
    ) -> AutostartResult<super::super::backend::UpgradeOutcome> {
        use super::super::backend::UpgradeOutcome;
        let refresh = self.refresh_existing_unit(item)?;
        if !refresh.wrote() {
            return Ok(match refresh {
                UnitRefresh::UpToDate => UpgradeOutcome::UpToDate,
                UnitRefresh::Unrecognised => UpgradeOutcome::Unrecognised,
                // NotEnabled, or an upgrade that already returned above.
                _ => UpgradeOutcome::NotApplicable,
            });
        }
        // A rewritten unit must be reloaded before the next login acts on it.
        // A failed reload does not undo the correct file; it is reported.
        self.reload_daemon()?;
        Ok(UpgradeOutcome::Upgraded)
    }
}

/// The current login-item body: the template [`super::write_unit`] writes.
///
/// The database servers stay in this unit's cgroup (engines only call
/// `process_group(0)`), so these keys decide what happens to them.
///
/// `RemainAfterExit=yes` keeps the unit active, and the servers alive, after the
/// main process exits cleanly, on every supported systemd including 249.
/// `SuccessExitStatus=1` does the same for a partial login pass, which exits 1.
/// `KillMode=control-group` (the default, written out so a later edit cannot
/// silently change it) makes a stop SIGTERM every process and SIGKILL only what
/// outlives the stop timeout. `ExitType=cgroup` exists from systemd 250: there
/// the servers also survive a crashed main process. 249 ignores the key, so a
/// crash ends the unit and systemd stops the servers with SIGTERM.
pub(super) fn current_unit_body(exec: &str) -> String {
    format!(
        "[Unit]\n\
         Description=DBLocal local database manager\n\
         After=graphical-session.target\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         RemainAfterExit=yes\n\
         SuccessExitStatus=1\n\
         ExitType=cgroup\n\
         KillMode=control-group\n\
         ExecStart={exec}\n\
         Restart=no\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n"
    )
}

/// Whether `existing` is a body an earlier build of this product wrote for the
/// same `exec`.
///
/// Each candidate is an exact template (with `exec` substituted), so a unit a
/// user edited or a packager hand-wrote cannot match and is never overwritten.
fn is_recognised_previous_body(existing: &str, exec: &str) -> bool {
    previous_unit_bodies(exec)
        .iter()
        .any(|candidate| candidate == existing)
}

/// The exact bodies earlier builds wrote (oldest first), with `exec`
/// substituted, against which [`is_recognised_previous_body`] compares.
///
/// Only real shipped templates belong here; formatting differs only by the
/// lines that the fix added or changed.
fn previous_unit_bodies(exec: &str) -> Vec<String> {
    vec![
        // First shipped shape (before the graphical-session binding, D3): a plain
        // `default.target` unit with `Type=simple` and default exit/kill.
        format!(
            "[Unit]\n\
             Description=DBLocal local database manager\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart={exec}\n\
             Restart=no\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        ),
        // Round 1 shape: bound to the graphical session but still default exit and
        // kill behaviour (the defect round 3 aimed at).
        format!(
            "[Unit]\n\
             Description=DBLocal local database manager\n\
             After=graphical-session.target\n\
             PartOf=graphical-session.target\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart={exec}\n\
             Restart=no\n\
             \n\
             [Install]\n\
             WantedBy=graphical-session.target\n"
        ),
        // Round 3 shape: `ExitType=cgroup` + `KillMode=mixed`. It kept the unit
        // active but `mixed` SIGKILLed every server on a stop, and systemd 249
        // ignores `ExitType=` so a quit still took them down there. A unit a user
        // never saw can only be one of these shipped bodies, so it is replaced.
        format!(
            "[Unit]\n\
             Description=DBLocal local database manager\n\
             After=graphical-session.target\n\
             PartOf=graphical-session.target\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExitType=cgroup\n\
             KillMode=mixed\n\
             ExecStart={exec}\n\
             Restart=no\n\
             \n\
             [Install]\n\
             WantedBy=graphical-session.target\n"
        ),
    ]
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::super::super::backend::CommandOutput;
    use super::*;
    use crate::autostart::backend::CommandRunner;
    use tempfile::tempdir;

    struct FakeRunner {
        answers: Mutex<HashMap<String, CommandOutput>>,
    }

    impl FakeRunner {
        fn new() -> Self {
            Self {
                answers: Mutex::new(HashMap::new()),
            }
        }

        fn with(self, key: &str, output: CommandOutput) -> Self {
            self.answers
                .lock()
                .expect("lock")
                .insert(key.to_owned(), output);
            self
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> AutostartResult<CommandOutput> {
            let key = format!("{program} {}", args.join(" "));
            Ok(self
                .answers
                .lock()
                .expect("lock")
                .get(&key)
                .cloned()
                .unwrap_or_else(|| CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: "not scripted".to_owned(),
                }))
        }
    }

    fn item(dir: &std::path::Path) -> LoginItem {
        LoginItem::for_exe(dir.join("bin").join("dblocal")).expect("item")
    }

    fn backend(dir: &std::path::Path, runner: Arc<FakeRunner>) -> LinuxBackend {
        LinuxBackend::new(dir, &dir.join("config"), runner)
    }

    /// A backend whose systemd probe answers and where the unit is enabled and
    /// seeded with `body`.
    fn enabled_with(dir: &std::path::Path, body: &str) -> LinuxBackend {
        let runner = Arc::new(
            FakeRunner::new()
                .with("systemctl --user show-environment", CommandOutput::ok())
                .with("systemctl --user daemon-reload", CommandOutput::ok())
                .with(
                    "systemctl --user enable dblocal.service",
                    CommandOutput::ok(),
                ),
        );
        let backend = backend(dir, runner);
        backend.enable(&item(dir)).expect("enable");
        fs::write(backend.unit_path(), body).expect("seed unit body");
        install_wants(&backend);
        backend
    }

    /// The current body an enable would write for `dir`'s item.
    fn current_body(dir: &std::path::Path) -> String {
        let exec = super::super::systemd_exec_line(&item(dir)).expect("exec");
        current_unit_body(&exec)
    }

    #[test]
    fn an_earlier_round1_body_is_upgraded_to_the_current_one() {
        let dir = tempdir().expect("tempdir");
        let exec = super::super::systemd_exec_line(&item(dir.path())).expect("exec");
        let round1 = previous_unit_bodies(&exec)[1].clone();
        assert!(!round1.contains("RemainAfterExit"));
        let backend = enabled_with(dir.path(), &round1);

        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::Upgraded);
        assert!(refresh.wrote());
        assert!(!refresh.should_warn());
        let body = fs::read_to_string(backend.unit_path()).expect("unit");
        assert_eq!(body, current_body(dir.path()));
        assert!(body.contains("RemainAfterExit=yes"));
    }

    #[test]
    fn the_round3_body_is_upgraded_to_the_current_one() {
        // A unit left by the round-3 build (`ExitType=cgroup` + `KillMode=mixed`)
        // must reach the fixed body without the user toggling autostart.
        let dir = tempdir().expect("tempdir");
        let exec = super::super::systemd_exec_line(&item(dir.path())).expect("exec");
        let round3 = previous_unit_bodies(&exec)[2].clone();
        assert!(round3.contains("KillMode=mixed"));
        let backend = enabled_with(dir.path(), &round3);

        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::Upgraded);
        let body = fs::read_to_string(backend.unit_path()).expect("unit");
        assert!(body.contains("RemainAfterExit=yes"));
        assert!(!body.contains("KillMode=mixed"));
    }

    #[test]
    fn the_original_default_target_body_is_upgraded() {
        let dir = tempdir().expect("tempdir");
        let exec = super::super::systemd_exec_line(&item(dir.path())).expect("exec");
        let oldest = previous_unit_bodies(&exec)[0].clone();
        assert!(oldest.contains("WantedBy=default.target"));
        let backend = enabled_with(dir.path(), &oldest);
        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::Upgraded);
        let body = fs::read_to_string(backend.unit_path()).expect("unit");
        assert!(body.contains("WantedBy=graphical-session.target"));
    }

    #[test]
    fn a_current_body_is_up_to_date_and_not_rewritten() {
        let dir = tempdir().expect("tempdir");
        let backend = enabled_with(dir.path(), &current_body(dir.path()));
        let before = fs::read_to_string(backend.unit_path()).expect("unit");
        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::UpToDate);
        assert!(!refresh.wrote());
        assert_eq!(
            fs::read_to_string(backend.unit_path()).expect("unit"),
            before
        );
    }

    #[test]
    fn a_hand_edited_unit_is_left_alone_and_reported() {
        let dir = tempdir().expect("tempdir");
        let exec = super::super::systemd_exec_line(&item(dir.path())).expect("exec");
        let round1 = previous_unit_bodies(&exec)[1].clone();
        // One extra directive the user added: no longer a known body.
        let edited = round1.replace("Restart=no\n", "Restart=no\nNice=5\n");
        assert_ne!(edited, round1);
        let backend = enabled_with(dir.path(), &edited);

        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::Unrecognised);
        assert!(!refresh.wrote());
        assert!(refresh.should_warn());
        let body = fs::read_to_string(backend.unit_path()).expect("unit");
        assert_eq!(body, edited, "an edited unit must not be overwritten");
    }

    #[test]
    fn the_trait_refresh_reloads_the_daemon_only_when_it_rewrites() {
        use super::super::super::backend::{AutostartBackend as _, UpgradeOutcome};

        // Upgraded: the trait path writes the body and runs `daemon-reload`.
        let dir = tempdir().expect("tempdir");
        let exec = super::super::systemd_exec_line(&item(dir.path())).expect("exec");
        let round1 = previous_unit_bodies(&exec)[1].clone();
        // A runner that records calls so we can prove the reload happened.
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let recording = RecordingRunner::new(calls.clone());
        let backend = backend_with_runner(dir.path(), Arc::new(recording));
        backend.enable(&item(dir.path())).expect("enable");
        fs::write(backend.unit_path(), &round1).expect("seed");
        install_wants(&backend);
        let outcome = backend
            .refresh_existing(&item(dir.path()))
            .expect("refresh");
        assert_eq!(outcome, UpgradeOutcome::Upgraded);
        assert!(
            calls
                .lock()
                .expect("lock")
                .iter()
                .any(|c| c == "systemctl --user daemon-reload"),
            "an upgrade must reload the user daemon: {:?}",
            calls.lock().expect("lock")
        );

        // Up to date: no reload call.
        let dir2 = tempdir().expect("tempdir");
        let calls2 = Arc::new(Mutex::new(Vec::<String>::new()));
        let backend2 =
            backend_with_runner(dir2.path(), Arc::new(RecordingRunner::new(calls2.clone())));
        backend2.enable(&item(dir2.path())).expect("enable");
        install_wants(&backend2);
        calls2.lock().expect("lock").clear();
        let outcome = backend2
            .refresh_existing(&item(dir2.path()))
            .expect("refresh");
        assert_eq!(outcome, UpgradeOutcome::UpToDate);
        assert!(
            calls2
                .lock()
                .expect("lock")
                .iter()
                .all(|c| !c.ends_with("daemon-reload")),
            "an up-to-date unit must not reload: {:?}",
            calls2.lock().expect("lock")
        );
    }

    /// A backend over `dir` whose systemd probe and admin commands succeed,
    /// recording every call.
    fn backend_with_runner(dir: &std::path::Path, runner: Arc<RecordingRunner>) -> LinuxBackend {
        LinuxBackend::new(dir, &dir.join("config"), runner as Arc<dyn CommandRunner>)
    }

    /// A runner that records every call and answers success.
    struct RecordingRunner {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingRunner {
        fn new(calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self { calls }
        }
    }

    impl CommandRunner for RecordingRunner {
        fn run(&self, program: &str, args: &[String]) -> AutostartResult<CommandOutput> {
            self.calls
                .lock()
                .expect("lock")
                .push(format!("{program} {}", args.join(" ")));
            Ok(CommandOutput::ok())
        }
    }

    /// Adds the `.wants` symlink that makes `status` report the unit enabled.
    fn install_wants(backend: &LinuxBackend) {
        #[cfg(unix)]
        {
            let wants = backend.wants_dir().to_path_buf();
            fs::create_dir_all(&wants).expect("wants dir");
            std::os::unix::fs::symlink(
                backend.unit_path(),
                wants.join(crate::autostart::SYSTEMD_UNIT_FILE),
            )
            .expect("symlink");
        }
    }

    #[test]
    fn a_disabled_item_is_not_touched() {
        let dir = tempdir().expect("tempdir");
        let backend = backend(dir.path(), Arc::new(FakeRunner::new()));
        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::NotEnabled);
        assert!(!backend.unit_path().exists());
    }

    #[test]
    fn a_unit_with_no_wants_symlink_is_not_enabled_so_not_refreshed() {
        let dir = tempdir().expect("tempdir");
        let exec = super::super::systemd_exec_line(&item(dir.path())).expect("exec");
        let round1 = previous_unit_bodies(&exec)[1].clone();
        let backend = backend(dir.path(), Arc::new(FakeRunner::new()));
        fs::create_dir_all(backend.unit_path().parent().expect("parent")).expect("dir");
        fs::write(backend.unit_path(), &round1).expect("bare unit");
        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::NotEnabled);
        assert_eq!(
            fs::read_to_string(backend.unit_path()).expect("unit"),
            round1,
            "a bare unit file is not an enabled item and must not be rewritten"
        );
    }

    #[test]
    fn a_desktop_only_item_is_not_refreshed_as_a_unit() {
        let dir = tempdir().expect("tempdir");
        // No user systemd: enable writes the desktop entry only.
        let backend = backend(dir.path(), Arc::new(FakeRunner::new()));
        backend.enable(&item(dir.path())).expect("enable desktop");
        assert!(backend.status().expect("status").enabled);
        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::NotEnabled);
        assert!(!backend.unit_path().exists(), "no unit may be created");
    }

    #[test]
    fn an_enabled_unit_whose_file_vanished_is_reported_not_recreated() {
        let dir = tempdir().expect("tempdir");
        let backend = enabled_with(dir.path(), &current_body(dir.path()));
        fs::remove_file(backend.unit_path()).expect("remove unit");
        // With the unit file gone, status no longer reports the item enabled, so
        // there is nothing to refresh and refresh must not recreate the file.
        let refresh = backend
            .refresh_existing_unit(&item(dir.path()))
            .expect("refresh");
        assert_eq!(refresh, UnitRefresh::NotEnabled);
        assert!(!refresh.wrote());
        assert!(
            !backend.unit_path().exists(),
            "refresh never creates a unit"
        );
    }
}
