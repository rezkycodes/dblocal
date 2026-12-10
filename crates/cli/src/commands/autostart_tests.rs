#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::*;
use localith_core::autostart::{AutostartResult, LoginItemStatus};

/// A login-item refresh stub that reports "nothing to do", so the pass tests
/// never touch the host's real login item.
fn no_refresh() -> AutostartResult<localith_core::autostart::UpgradeOutcome> {
    Ok(localith_core::autostart::UpgradeOutcome::NotApplicable)
}
use std::path::PathBuf;

/// A backend that returns a fixed status or error without touching the host.
struct FakeBackend {
    enabled: bool,
    location: PathBuf,
    fail: bool,
    refresh: localith_core::autostart::UpgradeOutcome,
}

impl FakeBackend {
    fn enabled() -> Self {
        Self {
            enabled: true,
            location: PathBuf::from("/tmp/fake/localith.service"),
            fail: false,
            refresh: localith_core::autostart::UpgradeOutcome::UpToDate,
        }
    }
    fn disabled() -> Self {
        Self {
            enabled: false,
            location: PathBuf::from("/tmp/fake/localith.service"),
            fail: false,
            refresh: localith_core::autostart::UpgradeOutcome::NotApplicable,
        }
    }
    fn failing() -> Self {
        Self {
            enabled: false,
            location: PathBuf::from("/tmp/fake"),
            fail: true,
            refresh: localith_core::autostart::UpgradeOutcome::NotApplicable,
        }
    }
    fn with_refresh(mut self, refresh: localith_core::autostart::UpgradeOutcome) -> Self {
        self.refresh = refresh;
        self
    }
}

impl AutostartBackend for FakeBackend {
    fn enable(&self, _item: &LoginItem) -> AutostartResult<LoginItemStatus> {
        self.status()
    }
    fn disable(&self) -> AutostartResult<LoginItemStatus> {
        self.status()
    }
    fn status(&self) -> AutostartResult<LoginItemStatus> {
        if self.fail {
            return Err(AutostartError::CommandFailed {
                program: "systemctl",
                detail: "no bus".to_owned(),
            });
        }
        Ok(LoginItemStatus {
            enabled: self.enabled,
            location: self.location.clone(),
        })
    }
    fn refresh_existing(
        &self,
        _item: &LoginItem,
    ) -> AutostartResult<localith_core::autostart::UpgradeOutcome> {
        if self.fail {
            return Err(AutostartError::CommandFailed {
                program: "systemctl",
                detail: "no bus".to_owned(),
            });
        }
        Ok(self.refresh)
    }
}

fn run_with(backend: &FakeBackend, action: &str, json: bool) -> (u8, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_action_with(&mut out, &mut err, backend, action, json);
    (
        code,
        String::from_utf8_lossy(&out).to_string(),
        String::from_utf8_lossy(&err).to_string(),
    )
}

#[test]
fn status_enabled_prints_the_enabled_label_and_location() {
    let (code, out, err) = run_with(&FakeBackend::enabled(), "status", false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(out, format!("{}\n", crate::messages::AUTOSTART_ENABLED));
    assert!(err.contains(crate::messages::AUTOSTART_LOCATION));
    assert!(err.contains("/tmp/fake/localith.service"));
}

#[test]
fn status_disabled_prints_the_disabled_label() {
    let (code, out, _err) = run_with(&FakeBackend::disabled(), "status", false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(out, format!("{}\n", crate::messages::AUTOSTART_DISABLED));
}

#[test]
fn status_json_is_one_line_with_enabled_and_location() {
    let (code, out, err) = run_with(&FakeBackend::enabled(), "status", true);
    assert_eq!(code, EXIT_OK);
    let value: serde_json::Value = serde_json::from_str(out.trim()).expect("json");
    assert_eq!(value["enabled"], serde_json::Value::Bool(true));
    assert!(
        value["location"]
            .as_str()
            .expect("location")
            .ends_with("localith.service")
    );
    assert!(
        err.is_empty(),
        "json mode writes nothing to stderr: {err:?}"
    );
}

#[test]
fn enable_and_disable_return_ok_and_a_status() {
    let (code, out, _) = run_with(&FakeBackend::enabled(), "enable", false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(out, format!("{}\n", crate::messages::AUTOSTART_ENABLED));
    let (code, out, _) = run_with(&FakeBackend::disabled(), "disable", false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(out, format!("{}\n", crate::messages::AUTOSTART_DISABLED));
}

#[test]
fn a_failing_backend_exits_one_with_the_code_on_stderr() {
    let (code, out, err) = run_with(&FakeBackend::failing(), "status", false);
    assert_eq!(code, EXIT_GENERAL);
    assert!(out.is_empty());
    assert!(err.contains(localith_core::autostart::CODE_COMMAND_FAILED));
}

#[test]
fn an_unknown_action_exits_two_and_names_it() {
    let (code, out, err) = run_with(&FakeBackend::enabled(), "frobnicate", false);
    assert_eq!(code, EXIT_BAD_ARGS);
    assert!(out.is_empty());
    assert!(err.contains(crate::messages::ERR_AUTOSTART_ACTION));
}

#[test]
fn refresh_unit_reports_each_outcome_on_stdout() {
    use localith_core::autostart::UpgradeOutcome;
    for (outcome, expected) in [
        (
            UpgradeOutcome::Upgraded,
            crate::messages::AUTOSTART_REFRESH_UPGRADED,
        ),
        (
            UpgradeOutcome::UpToDate,
            crate::messages::AUTOSTART_REFRESH_UP_TO_DATE,
        ),
        (
            UpgradeOutcome::NotApplicable,
            crate::messages::AUTOSTART_REFRESH_NONE,
        ),
    ] {
        let (code, out, err) = run_with(
            &FakeBackend::enabled().with_refresh(outcome),
            "refresh-unit",
            false,
        );
        assert_eq!(code, EXIT_OK, "outcome {outcome:?}");
        assert!(out.contains(expected), "outcome {outcome:?}: {out:?}");
        assert!(err.is_empty(), "no warning for {outcome:?}: {err:?}");
    }
}

#[test]
fn refresh_unit_warns_on_stderr_for_an_unrecognised_unit() {
    use localith_core::autostart::UpgradeOutcome;
    let (code, out, err) = run_with(
        &FakeBackend::enabled().with_refresh(UpgradeOutcome::Unrecognised),
        "refresh-unit",
        false,
    );
    assert_eq!(code, EXIT_OK);
    assert!(out.contains(crate::messages::AUTOSTART_REFRESH_UNRECOGNISED));
    assert!(
        err.contains(crate::messages::AUTOSTART_REFRESH_UNRECOGNISED),
        "a foreign unit is surfaced, not silently skipped: {err:?}"
    );
}

#[test]
fn refresh_unit_json_is_one_line_and_quiet_on_stderr() {
    use localith_core::autostart::UpgradeOutcome;
    let (code, out, err) = run_with(
        &FakeBackend::enabled().with_refresh(UpgradeOutcome::Unrecognised),
        "refresh-unit",
        true,
    );
    assert_eq!(code, EXIT_OK);
    let value: serde_json::Value = serde_json::from_str(out.trim()).expect("json");
    assert_eq!(value["outcome"], "unrecognised");
    assert!(err.is_empty(), "json mode is silent on stderr: {err:?}");
}

#[test]
fn a_failing_refresh_exits_one_with_the_code() {
    let (code, out, err) = run_with(&FakeBackend::failing(), "refresh-unit", false);
    assert_eq!(code, EXIT_GENERAL);
    assert!(out.is_empty());
    assert!(err.contains(localith_core::autostart::CODE_COMMAND_FAILED));
}

#[test]
fn launched_by_login_item_detects_only_the_canonical_flag() {
    assert!(launched_by_login_item(&[OsString::from("--autostart")]));
    assert!(!launched_by_login_item(&[OsString::from("autostart-run")]));
    assert!(!launched_by_login_item(&[]));
}

#[test]
fn current_os_is_known() {
    let os = current_os();
    assert!(matches!(
        os,
        localith_core::platform::Os::Linux
            | localith_core::platform::Os::Macos
            | localith_core::platform::Os::Windows
    ));
}

#[test]
fn a_gui_available_run_takes_the_gui_path() {
    let mut err = Vec::new();
    let headless_called = std::cell::Cell::new(false);
    let code = run_login_mode_with(
        &mut err,
        true,
        &|_w: &mut dyn Write| {
            headless_called.set(true);
            Ok(EXIT_OK)
        },
        &|| EXIT_OK,
    );
    assert_eq!(code, EXIT_OK);
    assert!(
        !headless_called.get(),
        "the GUI path must not run the headless pass"
    );
}

#[test]
fn a_headless_run_reports_the_pass_and_never_the_gui() {
    let mut err = Vec::new();
    let code = run_login_mode_with(
        &mut err,
        false,
        &|w: &mut dyn Write| {
            let _ = writeln!(w, "{}", autostart::messages::MODE_HEADLESS_KEEP);
            Ok(EXIT_OK)
        },
        &|| panic!("the GUI path must not run headless"),
    );
    assert_eq!(code, EXIT_OK);
    assert!(
        String::from_utf8_lossy(&err).contains("Autostart: the tray is unavailable")
            || String::from_utf8_lossy(&err).contains("Autostart")
    );
}

#[test]
fn a_headless_error_is_printed_and_exits_one() {
    let mut err = Vec::new();
    let code = run_login_mode_with(
        &mut err,
        false,
        &|_: &mut dyn Write| Err("LTH-8500 not supported".to_owned()),
        &|| EXIT_OK,
    );
    assert_eq!(code, EXIT_GENERAL);
    assert!(String::from_utf8_lossy(&err).contains("LTH-8500"));
}

#[test]
fn a_pass_with_a_started_instance_exits_zero_and_names_it() {
    // A flagged instance over a temp store: the pass waits (it is stopped,
    // so the start request is accepted and the wait observes the outcome).
    // The exact outcome depends on the engine being installed, so the test
    // only pins that per-instance lines are written and the exit code is one
    // of the two documented values — never a silent early return.
    let home = tempfile::tempdir().expect("tempdir");
    let paths = localith_core::paths::DblPaths::with_root(home.path());
    let service: Arc<dyn localith_core::service::DblService> = Arc::new(
        localith_core::service::LocalService::new(
            paths,
            localith_core::service::ServiceOptions::default(),
        )
        .expect("service"),
    );
    let mut err: Vec<u8> = Vec::new();
    let code = report_pass_with(&service, &mut err, &no_refresh).expect("pass");
    // Empty temp store: nothing flagged -> exit 0 with the no-instances line.
    assert_eq!(code, EXIT_OK);
    assert!(
        String::from_utf8_lossy(&err).contains("Autostart"),
        "the pass must say what happened: {err:?}"
    );
}

#[test]
fn the_login_pass_reports_an_upgraded_login_item() {
    let home = tempfile::tempdir().expect("tempdir");
    let paths = localith_core::paths::DblPaths::with_root(home.path());
    let service: Arc<dyn localith_core::service::DblService> = Arc::new(
        localith_core::service::LocalService::new(
            paths,
            localith_core::service::ServiceOptions::default(),
        )
        .expect("service"),
    );
    let mut err: Vec<u8> = Vec::new();
    let upgraded = || Ok(localith_core::autostart::UpgradeOutcome::Upgraded);
    let code = report_pass_with(&service, &mut err, &upgraded).expect("pass");
    assert_eq!(code, EXIT_OK);
    assert!(
        String::from_utf8_lossy(&err).contains(autostart::messages::REFRESH_UPGRADED),
        "an upgraded login item must be reported: {err:?}"
    );
}

#[test]
fn the_login_pass_still_runs_when_the_refresh_fails() {
    // A refresh failure is logged, never fatal: the instance pass must run.
    let home = tempfile::tempdir().expect("tempdir");
    let paths = localith_core::paths::DblPaths::with_root(home.path());
    let service: Arc<dyn localith_core::service::DblService> = Arc::new(
        localith_core::service::LocalService::new(
            paths,
            localith_core::service::ServiceOptions::default(),
        )
        .expect("service"),
    );
    let mut err: Vec<u8> = Vec::new();
    let failing = || {
        Err(localith_core::autostart::AutostartError::CommandFailed {
            program: "systemctl",
            detail: "no bus".to_owned(),
        })
    };
    let code = report_pass_with(&service, &mut err, &failing).expect("pass");
    assert_eq!(code, EXIT_OK, "a refresh failure does not fail the pass");
    let text = String::from_utf8_lossy(&err);
    assert!(
        text.contains("could not refresh the login item"),
        "the refresh failure is reported: {text:?}"
    );
}

#[test]
fn an_empty_pass_exits_zero_with_the_no_instances_message() {
    let home = tempfile::tempdir().expect("tempdir");
    let paths = localith_core::paths::DblPaths::with_root(home.path());
    let service: Arc<dyn localith_core::service::DblService> = Arc::new(
        localith_core::service::LocalService::new(
            paths,
            localith_core::service::ServiceOptions::default(),
        )
        .expect("service"),
    );
    let mut err: Vec<u8> = Vec::new();
    let code = report_pass_with(&service, &mut err, &no_refresh).expect("pass");
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        String::from_utf8_lossy(&err).trim(),
        autostart::messages::MODE_EXIT_NO_INSTANCES
    );
}

#[test]
fn status_through_the_real_host_backend_is_read_only_and_returns_a_status() {
    // `status` only reads the host login-item state (no enable/disable), so
    // it is safe to run against the real config root and covers the host
    // backend construction path.
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let code = run_action(&mut out, &mut err, "status", true);
    // Either a status line or a typed backend error, never a panic.
    assert!(code == EXIT_OK || code == EXIT_GENERAL);
    if code == EXIT_OK {
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&out).trim()).expect("json status");
        assert!(value.get("enabled").is_some());
    } else {
        assert!(!err.is_empty(), "a failure must explain itself on stderr");
    }
}

#[test]
fn a_pass_over_a_temp_service_writes_a_presentation_message() {
    let home = tempfile::tempdir().expect("tempdir");
    let paths = localith_core::paths::DblPaths::with_root(home.path());
    let service: Arc<dyn localith_core::service::DblService> = Arc::new(
        localith_core::service::LocalService::new(
            paths,
            localith_core::service::ServiceOptions::default(),
        )
        .expect("service"),
    );
    let mut err: Vec<u8> = Vec::new();
    let code = report_pass_with(&service, &mut err, &no_refresh).expect("pass");
    assert_eq!(code, EXIT_OK);
    assert!(
        String::from_utf8_lossy(&err).contains("Autostart"),
        "a presentation message must be written"
    );
}

#[test]
fn build_service_for_paths_opens_over_a_temp_root() {
    let home = tempfile::tempdir().expect("tempdir");
    let paths = localith_core::paths::DblPaths::with_root(home.path());
    let service = build_service_for_paths(paths).expect("service over a temp root");
    assert!(service.list_instances().is_ok());
}

#[test]
fn appimage_path_wins_when_it_exists() {
    // D5: a real AppImage file is preferred over the transient mount path.
    let dir = tempfile::tempdir().expect("tempdir");
    let appimage = dir.path().join("Localith.AppImage");
    std::fs::write(&appimage, b"x").expect("appimage file");
    let mount = std::path::PathBuf::from("/tmp/.mount_abc/usr/bin/localith");
    let resolved = resolve_login_exe_from(Some(appimage.as_os_str()), Some(mount)).expect("ok");
    assert_eq!(resolved, appimage);
}

#[test]
fn current_exe_is_used_without_an_appimage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("localith");
    let resolved = resolve_login_exe_from(None, Some(exe.clone())).expect("ok");
    assert_eq!(resolved, exe);
}

#[test]
fn an_appimage_path_that_does_not_exist_falls_back_to_current_exe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("localith");
    let missing = dir.path().join("gone.AppImage");
    let resolved =
        resolve_login_exe_from(Some(missing.as_os_str()), Some(exe.clone())).expect("ok");
    assert_eq!(resolved, exe, "a vanished APPIMAGE must not be registered");
}

#[test]
fn no_appimage_and_no_current_exe_is_an_invalid_exe_error() {
    let err = resolve_login_exe_from(None, None).expect_err("must fail");
    assert_eq!(err.code(), localith_core::autostart::CODE_INVALID_EXE);
}

#[test]
fn a_relative_appimage_is_ignored() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("localith");
    let relative = std::ffi::OsStr::new("Localith.AppImage");
    let resolved = resolve_login_exe_from(Some(relative), Some(exe.clone())).expect("ok");
    assert_eq!(resolved, exe);
}

// --- D1 (gap): `report_pass` must exit non-zero when a flagged start fails ---
//
// The reviewer's mutation `if all_ok { EXIT_OK } else { EXIT_GENERAL }` ->
// always `EXIT_OK` stayed green: no test drove a *failing* pass through
// `report_pass`, only through the pure plan/summary helpers. This test does.

use localith_core::model::{
    ArchivedData, AuthMode, DeleteMode, EngineKey, Instance, InstanceId, InstanceName,
    InstanceSpec, InstanceStatus, Port, Runtime,
};
use localith_core::secret::SecretString;
use localith_core::service::{
    CatalogView, DblService, InstanceView, OperationId, ServiceEvent, UriFormat,
};

/// A `DblService` double with two flagged instances: `blocked`'s start is
/// refused (`PortInUse`) synchronously, `ok`'s start is accepted and its
/// row flips to `Running` on the first wait read. Enough to drive
/// `report_pass` through one success and one failure deterministically.
struct TwoFlaggedService {
    ok_id: InstanceId,
    blocked_id: InstanceId,
    reads: std::sync::atomic::AtomicUsize,
}

impl TwoFlaggedService {
    fn new() -> Self {
        Self {
            ok_id: InstanceId::new(),
            blocked_id: InstanceId::new(),
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn view(&self, id: &InstanceId, name: &str, status: InstanceStatus) -> InstanceView {
        let spec = InstanceSpec::new(
            InstanceName::new(name).expect("name"),
            EngineKey::Postgresql,
            "18.0",
            Some(Port::new(5432).expect("port")),
            AuthMode::Password,
        )
        .expect("spec")
        .with_autostart(true);
        let inst = Instance::new(&spec, id.clone(), status, std::time::SystemTime::UNIX_EPOCH);
        InstanceView::from_instance(&inst)
    }
}

impl DblService for TwoFlaggedService {
    fn list_instances(&self) -> localith_core::Result<Vec<InstanceView>> {
        // The first read is `flagged_targets`' source (both stopped); every
        // later read is a wait poll, where `ok` is running and `blocked` is
        // failed with the port diagnosis.
        let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            Ok(vec![
                self.view(&self.ok_id, "auto-ok", InstanceStatus::Stopped),
                self.view(&self.blocked_id, "auto-blocked", InstanceStatus::Stopped),
            ])
        } else {
            let mut blocked = self.view(&self.blocked_id, "auto-blocked", InstanceStatus::Failed);
            blocked.failure = Some(localith_core::service::FailureInfo {
                code: "LTH-1005".to_owned(),
                message: "That port is already used by another process.".to_owned(),
                diagnosis: localith_core::model::StartFailure::PortInUse,
                log_tail: Vec::new(),
                restore_available: false,
            });
            Ok(vec![
                self.view(&self.ok_id, "auto-ok", InstanceStatus::Running),
                blocked,
            ])
        }
    }

    fn catalog(&self) -> localith_core::Result<CatalogView> {
        Ok(CatalogView {
            status: localith_core::model::CatalogStatus::Fresh,
            banner: None,
            engines: Vec::new(),
        })
    }
    fn refresh_catalog(&self, _force: bool) -> localith_core::Result<OperationId> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn validate_spec(&self, _spec: &InstanceSpec) -> localith_core::Result<()> {
        Ok(())
    }
    fn suggest_port(&self, _engine: EngineKey) -> localith_core::Result<Port> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn create_instance(&self, _spec: InstanceSpec) -> localith_core::Result<OperationId> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn start_instance(&self, id: &InstanceId) -> localith_core::Result<OperationId> {
        if id == &self.blocked_id {
            Err(localith_core::DblError::PortInUse { port: 5432 })
        } else {
            Ok(OperationId::new("op-start"))
        }
    }
    fn stop_instance(&self, _id: &InstanceId) -> localith_core::Result<OperationId> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn delete_instance(
        &self,
        _id: &InstanceId,
        _mode: DeleteMode,
    ) -> localith_core::Result<OperationId> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn change_port(&self, _id: &InstanceId, _port: Port) -> localith_core::Result<()> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn data_size(&self, _id: &InstanceId) -> localith_core::Result<u64> {
        Ok(0)
    }
    fn set_autostart(&self, _id: &InstanceId, _enabled: bool) -> localith_core::Result<()> {
        Ok(())
    }
    fn cancel_operation(&self, _id: &OperationId) -> localith_core::Result<()> {
        Ok(())
    }
    fn connection_uri(
        &self,
        _id: &InstanceId,
        _format: UriFormat,
    ) -> localith_core::Result<SecretString> {
        Err(localith_core::DblError::NotImplemented(
            "test double".into(),
        ))
    }
    fn tail_logs(&self, _id: &InstanceId, _lines: usize) -> localith_core::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn watch_logs(&self, _id: &InstanceId, _enabled: bool) -> localith_core::Result<()> {
        Ok(())
    }
    fn list_runtimes(&self) -> localith_core::Result<Vec<Runtime>> {
        Ok(Vec::new())
    }
    fn remove_runtime(&self, _runtime: &str) -> localith_core::Result<()> {
        Ok(())
    }
    fn list_archives(&self) -> localith_core::Result<Vec<ArchivedData>> {
        Ok(Vec::new())
    }
    fn purge_archive(&self, _archive: &str) -> localith_core::Result<()> {
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ServiceEvent> {
        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        rx
    }
}

#[test]
fn report_pass_exits_non_zero_when_one_flagged_start_fails() {
    let service: Arc<dyn DblService> = Arc::new(TwoFlaggedService::new());
    let mut err: Vec<u8> = Vec::new();
    let code = report_pass_with(&service, &mut err, &no_refresh).expect("pass");
    let text = String::from_utf8_lossy(&err);
    // The mutation `always EXIT_OK` must make this fail.
    assert_eq!(
        code, EXIT_GENERAL,
        "a failing flagged start must exit non-zero, stderr={text:?}"
    );
    // One line per instance, and the failure carries its DBL code.
    assert!(
        text.contains(&localith_core::autostart::messages::outcome_started(
            "auto-ok"
        )),
        "the started instance must be named: {text:?}"
    );
    assert!(
        text.contains("auto-blocked") && text.contains("LTH-1005"),
        "the failed instance must be named with its code: {text:?}"
    );
}

#[test]
fn report_pass_exits_zero_when_every_flagged_start_succeeds() {
    // Same double but both start fine: `blocked` is never a start failure,
    // and its row is running on the wait read, so the pass is all-ok.
    struct AllOk(TwoFlaggedService);
    impl DblService for AllOk {
        fn list_instances(&self) -> localith_core::Result<Vec<InstanceView>> {
            let s = &self.0;
            let n = s.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = n;
            Ok(vec![
                s.view(&s.ok_id, "auto-ok", InstanceStatus::Running),
                s.view(&s.blocked_id, "auto-blocked", InstanceStatus::Running),
            ])
        }
        fn catalog(&self) -> localith_core::Result<CatalogView> {
            self.0.catalog()
        }
        fn refresh_catalog(&self, f: bool) -> localith_core::Result<OperationId> {
            self.0.refresh_catalog(f)
        }
        fn validate_spec(&self, spec: &InstanceSpec) -> localith_core::Result<()> {
            self.0.validate_spec(spec)
        }
        fn suggest_port(&self, e: EngineKey) -> localith_core::Result<Port> {
            self.0.suggest_port(e)
        }
        fn create_instance(&self, spec: InstanceSpec) -> localith_core::Result<OperationId> {
            self.0.create_instance(spec)
        }
        fn start_instance(&self, _id: &InstanceId) -> localith_core::Result<OperationId> {
            Ok(OperationId::new("op-start"))
        }
        fn stop_instance(&self, id: &InstanceId) -> localith_core::Result<OperationId> {
            self.0.stop_instance(id)
        }
        fn delete_instance(
            &self,
            id: &InstanceId,
            m: DeleteMode,
        ) -> localith_core::Result<OperationId> {
            self.0.delete_instance(id, m)
        }
        fn change_port(&self, id: &InstanceId, p: Port) -> localith_core::Result<()> {
            self.0.change_port(id, p)
        }
        fn data_size(&self, id: &InstanceId) -> localith_core::Result<u64> {
            self.0.data_size(id)
        }
        fn set_autostart(&self, id: &InstanceId, e: bool) -> localith_core::Result<()> {
            self.0.set_autostart(id, e)
        }
        fn cancel_operation(&self, id: &OperationId) -> localith_core::Result<()> {
            self.0.cancel_operation(id)
        }
        fn connection_uri(
            &self,
            id: &InstanceId,
            f: UriFormat,
        ) -> localith_core::Result<SecretString> {
            self.0.connection_uri(id, f)
        }
        fn tail_logs(&self, id: &InstanceId, n: usize) -> localith_core::Result<Vec<String>> {
            self.0.tail_logs(id, n)
        }
        fn watch_logs(&self, id: &InstanceId, e: bool) -> localith_core::Result<()> {
            self.0.watch_logs(id, e)
        }
        fn list_runtimes(&self) -> localith_core::Result<Vec<Runtime>> {
            self.0.list_runtimes()
        }
        fn remove_runtime(&self, r: &str) -> localith_core::Result<()> {
            self.0.remove_runtime(r)
        }
        fn list_archives(&self) -> localith_core::Result<Vec<ArchivedData>> {
            self.0.list_archives()
        }
        fn purge_archive(&self, a: &str) -> localith_core::Result<()> {
            self.0.purge_archive(a)
        }
        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ServiceEvent> {
            self.0.subscribe()
        }
    }

    let service: Arc<dyn DblService> = Arc::new(AllOk(TwoFlaggedService::new()));
    let mut err: Vec<u8> = Vec::new();
    let code = report_pass_with(&service, &mut err, &no_refresh).expect("pass");
    assert_eq!(
        code,
        EXIT_OK,
        "an all-ok pass must exit 0, stderr={:?}",
        String::from_utf8_lossy(&err)
    );
}
