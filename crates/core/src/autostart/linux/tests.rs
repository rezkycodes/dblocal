//! Tests of the Linux login-item backend.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::autostart::backend::CommandOutput;
use tempfile::tempdir;

/// Records every helper call and answers from a scripted table.
struct FakeRunner {
    answers: Mutex<HashMap<String, CommandOutput>>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl FakeRunner {
    fn new() -> Self {
        Self {
            answers: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn with(self, key: &str, output: CommandOutput) -> Self {
        self.answers
            .lock()
            .expect("lock")
            .insert(key.to_owned(), output);
        self
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().expect("lock").clone()
    }
}

impl CommandRunner for FakeRunner {
    fn run(&self, program: &str, args: &[String]) -> AutostartResult<CommandOutput> {
        self.calls
            .lock()
            .expect("lock")
            .push((program.to_owned(), args.to_vec()));
        let key = format!("{program} {}", args.join(" "));
        let answer = self.answers.lock().expect("lock").get(&key).cloned();
        Ok(answer.unwrap_or_else(|| CommandOutput {
            code: 1,
            stdout: String::new(),
            stderr: "not scripted".to_owned(),
        }))
    }
}

const IS_ACTIVE: &str = "systemctl --user is-active localith.service";

/// A command answer with this exit code and stdout.
fn answered(code: i32, stdout: &str) -> CommandOutput {
    CommandOutput {
        code,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

fn item(dir: &Path) -> LoginItem {
    LoginItem::for_exe(dir.join("Application Support").join("localith")).expect("item")
}

#[test]
fn systemd_present_writes_a_unit_and_enables_it() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput::ok(),
            ),
    );
    let backend = LinuxBackend::new(dir.path(), &config, runner.clone());
    let status = backend.enable(&item(dir.path())).expect("enable");
    assert!(status.enabled);
    assert_eq!(status.location, backend.unit_path());

    let body = fs::read_to_string(backend.unit_path()).expect("unit written");
    assert!(body.contains("[Service]"));
    // A quit of the main process must not take the servers down. The unit is
    // kept "active" after the main process exits by `RemainAfterExit=yes`
    // (which every supported systemd has), not by `ExitType`: systemd 249
    // (Ubuntu 22.04) ignores `ExitType=` and killed the servers on a quit.
    // `SuccessExitStatus=1` is included because a partial headless login pass
    // exits 1; without it a non-zero exit still tears the cgroup down.
    assert!(
        body.contains("RemainAfterExit=yes"),
        "the unit must keep its servers alive across a quit: {body}"
    );
    assert!(
        body.contains("SuccessExitStatus=1"),
        "a partial pass exits 1, which must also leave the unit active: {body}"
    );
    // A stop must reach the servers with SIGTERM. `KillMode=mixed` sends
    // SIGTERM only to the main process and SIGKILLs the rest, and
    // `KillMode=process` would leave the servers to be SIGKILLed when
    // `user@.service` ends; the default `control-group` SIGTERMs every
    // process first and only SIGKILLs what outlives the stop timeout.
    assert!(
        body.contains("KillMode=control-group"),
        "a stop must SIGTERM every server process before any SIGKILL: {body}"
    );
    assert!(
        !body.contains("KillMode=mixed"),
        "KillMode=mixed SIGKILLs the servers on stop: {body}"
    );
    assert!(!body.contains("KillMode=process"));
    // D3: the unit binds to the graphical session, not default.target.
    assert!(body.contains("WantedBy=graphical-session.target"));
    assert!(body.contains("After=graphical-session.target"));
    assert!(body.contains("PartOf=graphical-session.target"));
    assert!(!body.contains("default.target"));
    assert!(
        body.contains("ExecStart=\""),
        "the exec line must be quoted: {body}"
    );
    assert!(body.contains("Application Support"), "path kept: {body}");
    assert!(body.contains("--autostart"), "flag kept: {body}");
    let calls = runner.calls();
    assert!(
        calls
            .iter()
            .any(|(p, a)| p == "systemctl" && a.join(" ") == "--user enable localith.service"),
        "enable was never called: {calls:?}"
    );
}

#[test]
fn a_path_with_spaces_is_quoted_inside_the_unit() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput::ok(),
            ),
    );
    let backend = LinuxBackend::new(dir.path(), &config, runner);
    backend.enable(&item(dir.path())).expect("enable");
    let body = fs::read_to_string(backend.unit_path()).expect("unit");
    let exec = body
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .expect("exec line");
    assert_eq!(
        exec,
        format!(
            "ExecStart=\"{}/Application Support/localith\" \"--autostart\"",
            dir.path().display()
        )
    );
}

#[test]
fn no_user_systemd_falls_back_to_a_desktop_entry() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let runner = Arc::new(FakeRunner::new());
    let backend = LinuxBackend::new(dir.path(), &config, runner.clone());
    let status = backend.enable(&item(dir.path())).expect("enable");
    assert!(status.enabled);
    assert_eq!(status.location, backend.desktop_path());
    assert!(!backend.unit_path().exists(), "no unit without systemd");
    let body = fs::read_to_string(backend.desktop_path()).expect("desktop written");
    assert!(body.contains("[Desktop Entry]"));
    assert!(body.contains("X-GNOME-Autostart-enabled=true"));
    assert!(body.contains("--autostart"));
    let systemctl_calls: Vec<_> = runner
        .calls()
        .into_iter()
        .filter(|(program, _)| program == "systemctl")
        .collect();
    assert!(
        systemctl_calls
            .iter()
            .all(|(_, args)| args.first().map(String::as_str) == Some("--user")),
        "without a manager only the --user probe may run: {systemctl_calls:?}"
    );
}

#[test]
fn a_percent_in_the_exec_is_escaped_for_the_desktop_entry() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let backend = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    let exe = dir.path().join("100% local").join("localith");
    let item = LoginItem::for_exe(exe).expect("item");
    backend.enable(&item).expect("enable");
    let body = fs::read_to_string(backend.desktop_path()).expect("desktop");
    assert!(
        body.contains("100%% local"),
        "a literal % must be escaped: {body}"
    );
}

#[test]
fn disable_removes_the_unit_the_wants_link_and_the_desktop_file() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput::ok(),
            )
            .with(IS_ACTIVE, answered(3, "inactive\n")),
    );
    let backend = LinuxBackend::new(dir.path(), &config, runner);
    backend.enable(&item(dir.path())).expect("enable");
    // Simulate the symlink systemd would create under the graphical session.
    let wants_dir = backend.wants_dir().to_path_buf();
    fs::create_dir_all(&wants_dir).expect("wants dir");
    let link = wants_dir.join(consts::SYSTEMD_UNIT_FILE);
    #[cfg(unix)]
    std::os::unix::fs::symlink(backend.unit_path(), &link).expect("symlink");
    let stray = wants_dir.join("unrelated.service");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/tmp/other.service", &stray).expect("symlink");

    let status = backend.disable().expect("disable");
    assert!(!status.enabled);
    assert!(!backend.unit_path().exists(), "unit left behind");
    assert!(!link.exists(), "wants symlink left behind");
    assert!(
        fs::symlink_metadata(&stray).is_ok(),
        "an unrelated wants entry must survive"
    );
}

/// Enables the unit, links it as systemd would, then disables it with
/// `is-active` answering `answer` (`None`: the call is not scripted, which is
/// what a missing user bus looks like — exit 1 and nothing on stdout).
fn disable_with_is_active(
    dir: &Path,
    answer: Option<CommandOutput>,
) -> (LinuxBackend, PathBuf, LoginItemStatus) {
    let config = dir.join("config");
    let mut runner = FakeRunner::new()
        .with("systemctl --user show-environment", CommandOutput::ok())
        .with("systemctl --user daemon-reload", CommandOutput::ok())
        .with(
            "systemctl --user enable localith.service",
            CommandOutput::ok(),
        );
    if let Some(answer) = answer {
        runner = runner.with(IS_ACTIVE, answer);
    }
    let backend = LinuxBackend::new(dir, &config, Arc::new(runner));
    backend.enable(&item(dir)).expect("enable");
    let wants_dir = backend.wants_dir().to_path_buf();
    fs::create_dir_all(&wants_dir).expect("wants dir");
    let link = wants_dir.join(consts::SYSTEMD_UNIT_FILE);
    std::os::unix::fs::symlink(backend.unit_path(), &link).expect("symlink");
    let status = backend.disable().expect("disable");
    (backend, link, status)
}

#[test]
fn disable_keeps_the_unit_file_unless_systemd_says_it_stopped() {
    // Removing the unit file of a unit that still holds processes makes
    // systemd forget how to stop it (LoadState=not-found) on its next
    // reload, so ending the user session SIGKILLs the servers in it instead
    // of SIGTERMing them. `disable` therefore removes only the `.wants`
    // symlink (which is what stops the next login) unless systemd positively
    // says the unit is stopped.
    let cases = [
        ("active", Some(answered(0, "active\n"))),
        ("reloading", Some(answered(0, "reloading\n"))),
        ("activating", Some(answered(3, "activating\n"))),
        ("deactivating", Some(answered(3, "deactivating\n"))),
        // No user bus in the caller's environment (sudo, cron, a plain SSH
        // command) while the manager itself is running the unit.
        ("manager not reachable", None),
    ];
    for (name, answer) in cases {
        let dir = tempdir().expect("tempdir");
        let (backend, link, status) = disable_with_is_active(dir.path(), answer);
        assert!(!status.enabled, "{name}: still reported enabled");
        assert!(
            backend.unit_path().exists(),
            "{name}: the unit file must survive disable"
        );
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "{name}: the wants symlink must still be removed"
        );
        // A bare unit file with no symlink is reported disabled.
        assert!(!backend.status().expect("status").enabled, "{name}");
    }
}

#[test]
fn disable_removes_the_unit_file_of_a_stopped_unit() {
    for (state, code) in [("inactive", 3), ("inactive", 4), ("failed", 3)] {
        let dir = tempdir().expect("tempdir");
        let answer = answered(code, &format!("{state}\n"));
        let (backend, link, status) = disable_with_is_active(dir.path(), Some(answer));
        assert!(!status.enabled);
        assert!(
            !backend.unit_path().exists(),
            "{state} (exit {code}): a stopped unit's file is removed"
        );
        assert!(fs::symlink_metadata(&link).is_err());
    }
}

#[test]
fn disable_is_idempotent() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let backend = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    let first = backend.disable().expect("first disable");
    let second = backend.disable().expect("second disable");
    assert!(!first.enabled);
    assert!(!second.enabled);
    assert!(!backend.unit_path().exists());
    assert!(!backend.desktop_path().exists());
}

#[test]
fn status_reports_the_mechanism_in_use() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let backend = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    assert!(!backend.status().expect("status").enabled);
    backend.enable(&item(dir.path())).expect("enable");
    let status = backend.status().expect("status");
    assert!(status.enabled);
    assert_eq!(status.location, backend.desktop_path());
}

#[test]
fn enable_removes_a_stale_desktop_entry_once_systemd_is_used() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    // First write the fallback, then enable again with systemd available.
    let fallback = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    fallback.enable(&item(dir.path())).expect("fallback enable");
    assert!(fallback.desktop_path().exists());

    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput::ok(),
            ),
    );
    let systemd = LinuxBackend::new(dir.path(), &config, runner);
    systemd.enable(&item(dir.path())).expect("systemd enable");
    assert!(systemd.unit_path().exists());
    assert!(
        !systemd.desktop_path().exists(),
        "a stale fallback would start the app twice"
    );
}

#[test]
fn a_failing_enable_command_is_reported() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: "Failed to connect to bus".to_owned(),
                },
            ),
    );
    let backend = LinuxBackend::new(dir.path(), &config, runner);
    let err = backend.enable(&item(dir.path())).expect_err("must fail");
    assert_eq!(err.code(), super::super::error::CODE_COMMAND_FAILED);
}

#[test]
fn a_failed_enable_rolls_back_a_newly_written_unit() {
    // D2: the failing `enable` must not leave a unit file behind, or
    // `status` would claim the login item exists.
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: "Failed to connect to bus".to_owned(),
                },
            ),
    );
    let backend = LinuxBackend::new(dir.path(), &config, runner);
    let _ = backend.enable(&item(dir.path())).expect_err("must fail");
    assert!(
        !backend.unit_path().exists(),
        "a failed enable left the unit behind"
    );
    assert!(
        !backend.status().expect("status").enabled,
        "status must not report enabled after a failed enable"
    );
}

#[test]
fn a_failed_enable_restores_a_previously_present_unit() {
    // D2: if a unit already existed (an earlier good enable), a later failed
    // enable restores its content instead of deleting it.
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let backend = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    fs::create_dir_all(backend.unit_path().parent().expect("parent")).expect("dir");
    let previous = "[Unit]\nDescription=previous\n";
    fs::write(backend.unit_path(), previous).expect("seed unit");

    let runner = Arc::new(
        FakeRunner::new()
            .with("systemctl --user show-environment", CommandOutput::ok())
            .with("systemctl --user daemon-reload", CommandOutput::ok())
            .with(
                "systemctl --user enable localith.service",
                CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: "Failed to connect to bus".to_owned(),
                },
            ),
    );
    let failing = LinuxBackend::new(dir.path(), &config, runner);
    let _ = failing.enable(&item(dir.path())).expect_err("must fail");
    let restored = fs::read_to_string(failing.unit_path()).expect("unit restored");
    assert_eq!(restored, previous, "the previous unit content must return");
}

#[test]
fn status_is_not_enabled_for_a_unit_without_a_wants_symlink() {
    // D2: a bare unit file (left by a crash or a hand copy) is not enabled.
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let backend = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    fs::create_dir_all(backend.unit_path().parent().expect("parent")).expect("dir");
    fs::write(backend.unit_path(), "[Unit]\n").expect("unit file");
    let status = backend.status().expect("status");
    assert!(
        !status.enabled,
        "a unit without a wants symlink is not enabled"
    );
    assert_eq!(status.location, backend.unit_path());
}

#[test]
fn status_is_enabled_when_the_wants_symlink_exists() {
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("config");
    let backend = LinuxBackend::new(dir.path(), &config, Arc::new(FakeRunner::new()));
    fs::create_dir_all(backend.unit_path().parent().expect("parent")).expect("dir");
    fs::write(backend.unit_path(), "[Unit]\n").expect("unit file");
    let wants = backend.wants_dir().to_path_buf();
    fs::create_dir_all(&wants).expect("wants");
    #[cfg(unix)]
    std::os::unix::fs::symlink(backend.unit_path(), wants.join(consts::SYSTEMD_UNIT_FILE))
        .expect("symlink");
    let status = backend.status().expect("status");
    assert!(status.enabled);
    assert_eq!(status.location, backend.unit_path());
}

#[test]
fn relative_executables_are_refused() {
    let err = LoginItem::for_exe("localith").expect_err("relative path");
    assert_eq!(err.code(), super::super::error::CODE_INVALID_EXE);
}
