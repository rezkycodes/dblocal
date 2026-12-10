//! `localith autostart status|enable|disable` and the hidden login-item mode.
//!
//! `autostart` needs no state database or service, so it is dispatched before
//! the CLI builds one (a login item that runs before the store exists must not
//! fail). Its writers are injected so tests drive it without the real terminal.

use std::ffi::OsString;
use std::io::Write;
use std::sync::Arc;

use localith_core::autostart::{
    self, AutostartBackend, AutostartError, CommandRunner, LoginItem, SystemRunner,
};

use crate::cli::{EXIT_BAD_ARGS, EXIT_GENERAL, EXIT_OK};

/// Runs one `autostart` action (`status`, `enable`, `disable`) against injected
/// writers.
pub fn run_action(out: &mut dyn Write, err: &mut dyn Write, action: &str, json: bool) -> u8 {
    let runner: Arc<dyn CommandRunner> = Arc::new(SystemRunner);
    let backend = match autostart::host_backend(runner) {
        Ok(backend) => backend,
        Err(e) => {
            let _ = writeln!(err, "[{}] {}", e.code(), e.user_message());
            return EXIT_GENERAL;
        }
    };
    run_action_with(out, err, backend.as_ref(), action, json)
}

/// The injectable form: `backend` is a real or fake login-item backend.
pub fn run_action_with(
    out: &mut dyn Write,
    err: &mut dyn Write,
    backend: &dyn AutostartBackend,
    action: &str,
    json: bool,
) -> u8 {
    run_action_with_exe(out, err, backend, action, json, resolve_login_exe)
}

/// The injectable form with an exe resolver, so D5 can be tested without a
/// real AppImage.
pub fn run_action_with_exe(
    out: &mut dyn Write,
    err: &mut dyn Write,
    backend: &dyn AutostartBackend,
    action: &str,
    json: bool,
    resolve_exe: fn() -> Result<std::path::PathBuf, AutostartError>,
) -> u8 {
    let result = match action {
        "status" => backend.status(),
        "enable" => match resolve_exe() {
            Ok(exe) => LoginItem::for_exe(exe).and_then(|item| backend.enable(&item)),
            Err(e) => {
                let _ = writeln!(err, "[{}] {}", e.code(), e.user_message());
                return EXIT_GENERAL;
            }
        },
        "disable" => backend.disable(),
        "refresh-unit" => match resolve_exe() {
            Ok(exe) => match LoginItem::for_exe(exe) {
                Ok(item) => match backend.refresh_existing(&item) {
                    Ok(outcome) => {
                        print_refresh(out, err, outcome, json);
                        return EXIT_OK;
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        },
        _ => {
            let _ = writeln!(
                err,
                "[{}] {}",
                localith_core::error::CODE_INVALID_INPUT,
                crate::messages::ERR_AUTOSTART_ACTION
            );
            return EXIT_BAD_ARGS;
        }
    };
    match result {
        Ok(status) => {
            print_status(out, err, &status, json);
            EXIT_OK
        }
        Err(e) => {
            let _ = writeln!(err, "[{}] {}", e.code(), e.user_message());
            EXIT_GENERAL
        }
    }
}

fn print_status(
    out: &mut dyn Write,
    err: &mut dyn Write,
    status: &autostart::LoginItemStatus,
    json: bool,
) {
    if json {
        let value = serde_json::json!({
            "enabled": status.enabled,
            "location": status.location.display().to_string(),
        });
        let _ = writeln!(out, "{value}");
        return;
    }
    let label = if status.enabled {
        crate::messages::AUTOSTART_ENABLED
    } else {
        crate::messages::AUTOSTART_DISABLED
    };
    let _ = writeln!(out, "{label}");
    let _ = writeln!(
        err,
        "{}: {}",
        crate::messages::AUTOSTART_LOCATION,
        status.location.display()
    );
}

/// Prints the outcome of `autostart refresh-unit`.
///
/// The label goes to stdout (a one-word state), and an unrecognised unit also
/// gets one stderr warning line, because leaving a foreign unit untouched is
/// something the user should see rather than a silent no-op. JSON prints a single
/// `{"outcome":"..."}` line and nothing on stderr.
fn print_refresh(
    out: &mut dyn Write,
    err: &mut dyn Write,
    outcome: localith_core::autostart::UpgradeOutcome,
    json: bool,
) {
    use localith_core::autostart::UpgradeOutcome;
    let (label, warn) = match outcome {
        UpgradeOutcome::Upgraded => (crate::messages::AUTOSTART_REFRESH_UPGRADED, false),
        UpgradeOutcome::UpToDate => (crate::messages::AUTOSTART_REFRESH_UP_TO_DATE, false),
        UpgradeOutcome::NotApplicable => (crate::messages::AUTOSTART_REFRESH_NONE, false),
        UpgradeOutcome::Unrecognised => (crate::messages::AUTOSTART_REFRESH_UNRECOGNISED, true),
    };
    if json {
        let value = serde_json::json!({ "outcome": outcome_str(outcome) });
        let _ = writeln!(out, "{value}");
        return;
    }
    let _ = writeln!(out, "{label}");
    if warn {
        let _ = writeln!(err, "{label}");
    }
}

/// The stable JSON token for a refresh outcome.
fn outcome_str(outcome: localith_core::autostart::UpgradeOutcome) -> &'static str {
    use localith_core::autostart::UpgradeOutcome;
    match outcome {
        UpgradeOutcome::Upgraded => "upgraded",
        UpgradeOutcome::UpToDate => "up-to-date",
        UpgradeOutcome::NotApplicable => "not-applicable",
        UpgradeOutcome::Unrecognised => "unrecognised",
    }
}

/// Runs the hidden login-item mode (`autostart-run`, or raw `--autostart`).
///
/// On a machine with a display the GUI opens to the tray and starts flagged
/// instances with no window (F-AUT-01 AC3). In a headless environment it falls
/// back to a service-only pass that starts the flagged instances and exits with
/// a clear message when there is nothing to keep alive.
pub fn run_login_mode(_headless: bool) -> u8 {
    let mut stderr = std::io::stderr().lock();
    run_login_mode_with(
        &mut stderr,
        localith_gui::gui_unavailable_reason().is_none(),
        &|err| {
            // Built only here: the GUI opens its own service, and this one
            // settles dead rows the way a one-shot command does.
            let service = build_login_service().map_err(|e| e.to_string())?;
            report_pass(&service, err)
        },
        &|| match localith_gui::run_autostart_guarded() {
            localith_gui::RunOutcome::Ran | localith_gui::RunOutcome::HandedOff => EXIT_OK,
            localith_gui::RunOutcome::Unreachable(err) => {
                eprintln!("{}", err.diagnostic());
                EXIT_GENERAL
            }
            localith_gui::RunOutcome::Failed(_) => EXIT_GENERAL,
        },
    )
}

/// Builds the production service for a headless login pass.
pub fn build_login_service() -> localith_core::Result<Arc<dyn localith_core::service::DblService>> {
    if let localith_core::migrate::MigrationOutcome::Migrated(report) =
        localith_core::migrate::maybe_migrate_from_env()?
    {
        eprintln!("{}", report.format_summary());
    }
    build_service_for_paths(localith_core::paths::DblPaths::from_env()?)
}

/// Builds a service over explicit paths; testable with a temp root.
pub fn build_service_for_paths(
    paths: localith_core::paths::DblPaths,
) -> localith_core::Result<Arc<dyn localith_core::service::DblService>> {
    let service = localith_core::service::LocalService::new(
        paths,
        localith_core::service::ServiceOptions::one_shot(),
    )?;
    Ok(Arc::new(service))
}

/// Decides and runs the login mode with injectable seams.
///
/// `gui_available` is true when a display and the main thread are usable;
/// `headless` runs the service-only pass into the writer; `gui` runs the
/// tray-only GUI path. The decision itself is what the tests pin.
pub fn run_login_mode_with(
    err: &mut dyn Write,
    gui_available: bool,
    headless: &dyn Fn(&mut dyn Write) -> Result<u8, String>,
    gui: &dyn Fn() -> u8,
) -> u8 {
    if gui_available {
        return gui();
    }
    match headless(err) {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            EXIT_GENERAL
        }
    }
}

/// Refreshes an outdated login item with this binary during a login pass, and
/// reports a warning when the item was left unchanged because it is not ours.
///
/// Non-fatal by design: the instance pass must run whether or not the unit could
/// be refreshed, so this only writes to `err` and never changes the pass result.
/// `refresh` is injected so tests never touch the host's real login item.
fn report_login_item_refresh(
    err: &mut dyn Write,
    refresh: &dyn Fn() -> localith_core::autostart::AutostartResult<
        localith_core::autostart::UpgradeOutcome,
    >,
) {
    match refresh() {
        Ok(localith_core::autostart::UpgradeOutcome::Upgraded) => {
            let _ = writeln!(err, "{}", autostart::messages::REFRESH_UPGRADED);
        }
        Ok(localith_core::autostart::UpgradeOutcome::Unrecognised) => {
            let _ = writeln!(err, "{}", autostart::messages::REFRESH_UNRECOGNISED);
        }
        Ok(localith_core::autostart::UpgradeOutcome::UpToDate)
        | Ok(localith_core::autostart::UpgradeOutcome::NotApplicable) => {}
        Err(e) => {
            let _ = writeln!(
                err,
                "{}",
                autostart::messages::refresh_failed(&e.to_string())
            );
        }
    }
}

/// Starts flagged instances, prints one stderr line per instance, and returns
/// an exit code that reflects the real outcome (D1).
///
/// The pass waits for every start to finish (`run_pass`), so this writes the
/// truth: one line per flagged instance with `started` or a failure carrying its
/// `LTH-xxxx` code. Exit 0 only when every flagged instance started. The nonzero
/// exit is what a person checks in the journal (`journalctl --user -u localith`);
/// the unit itself stays active because its `SuccessExitStatus=1` treats that exit
/// as expected, which is what keeps a partial pass from tearing its servers down.
fn report_pass(
    service: &Arc<dyn localith_core::service::DblService>,
    err: &mut dyn Write,
) -> Result<u8, String> {
    report_pass_with(
        service,
        err,
        &localith_core::autostart::refresh_host_login_item,
    )
}

/// The injectable form of [`report_pass`]: `refresh` reports the login-item
/// refresh outcome, and tests pass a stub so no unit file is ever written.
fn report_pass_with(
    service: &Arc<dyn localith_core::service::DblService>,
    err: &mut dyn Write,
    refresh: &dyn Fn() -> localith_core::autostart::AutostartResult<
        localith_core::autostart::UpgradeOutcome,
    >,
) -> Result<u8, String> {
    // A login pass may be the first run of a *new* binary under an old unit; make
    // sure an outdated login item is refreshed with this binary before doing any
    // work, so the next login already uses the fixed unit. Failures are logged,
    // never fatal to the pass.
    report_login_item_refresh(err, refresh);
    let pass = autostart::run_pass(service, false).map_err(|e| e.to_string())?;

    // With nothing flagged and no tray there is nothing to run: say so and exit 0.
    if !pass.summary.has_any_attempt() {
        let _ = writeln!(err, "{}", autostart::messages::MODE_EXIT_NO_INSTANCES);
        return Ok(EXIT_OK);
    }

    let mut all_ok = true;
    for outcome in &pass.summary.outcomes {
        match &outcome.result {
            Ok(()) => {
                let _ = writeln!(
                    err,
                    "{}",
                    autostart::messages::outcome_started(&outcome.target.name)
                );
            }
            Err(detail) => {
                all_ok = false;
                let _ = writeln!(
                    err,
                    "{}",
                    autostart::messages::outcome_failed(&outcome.target.name, detail)
                );
            }
        }
    }
    let _ = writeln!(err, "{}", autostart::messages::MODE_HEADLESS_KEEP);
    Ok(if all_ok { EXIT_OK } else { EXIT_GENERAL })
}

/// True when the process was launched as a login item.
///
/// Only the canonical token counts, so the mode is never triggered by accident.
pub fn launched_by_login_item(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| arg == localith_core::autostart::AUTOSTART_FLAG)
}

/// Resolves the executable a login item should launch (D5).
///
/// An AppImage runs from a transient squashfs mount (`/tmp/.mount_...`) that
/// disappears when the app exits, so a login item pointing at it would be dead.
/// `$APPIMAGE` names the real file; when it is set and exists it wins, otherwise
/// this falls back to `current_exe()`.
pub fn resolve_login_exe() -> Result<std::path::PathBuf, AutostartError> {
    let appimage = std::env::var_os("APPIMAGE").filter(|value| !value.is_empty());
    resolve_login_exe_from(appimage.as_deref(), std::env::current_exe().ok())
}

/// Pure form of [`resolve_login_exe`] with the environment and current exe
/// injected, so the AppImage branch is tested without a real AppImage.
pub fn resolve_login_exe_from(
    appimage: Option<&std::ffi::OsStr>,
    current_exe: Option<std::path::PathBuf>,
) -> Result<std::path::PathBuf, AutostartError> {
    if let Some(raw) = appimage {
        let path = std::path::PathBuf::from(raw);
        if path.is_absolute() && path.is_file() {
            return Ok(path);
        }
    }
    current_exe.ok_or(AutostartError::InvalidExe {
        reason: "current executable could not be resolved",
    })
}

/// The OS for which we are registering.
pub fn current_os() -> localith_core::platform::Os {
    localith_core::platform::Os::current()
}

#[cfg(test)]
#[path = "autostart_tests.rs"]
mod tests;
