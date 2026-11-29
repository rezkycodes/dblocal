//! A fake `mongod` script drives the first-user bootstrap so the loader's
//! missing-library line is turned into an install hint, and nothing else is.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt;

use tempfile::tempdir;

use super::*;
use crate::model::AuthMode;
use crate::model::Port;

const LOADER_LINE: &str = "/x/bin/mongod: error while loading shared libraries: \
                           libcurl.so.4: cannot open shared object file: No such file or directory";

/// Installs a `bin/mongod` shell script that runs `body`, and returns the
/// bootstrap inputs that point at it.
fn fixture(root: &Path, body: &str) -> (InitContext, PathBuf, PathBuf) {
    let bin = root.join("rt").join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    let script = bin.join(SERVER_BIN);
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let ctx = InitContext {
        instance_name: "mongo-dev".into(),
        runtime_dir: root.join("rt"),
        data_dir: root.join("inst").join("data"),
        port: Port::new(47017).expect("port"),
        superuser: "admin".into(),
        auth: AuthMode::Password,
        password: Some(SecretString::from("pw")),
    };
    (
        ctx,
        root.join("inst").join("logs"),
        root.join("inst").join("run"),
    )
}

/// Runs the bootstrap against the fake and returns its error plus what the fake
/// left in the stderr file.
fn bootstrap(body: &str) -> (DblError, String) {
    let dir = tempdir().expect("tempdir");
    let (ctx, logs, run) = fixture(dir.path(), body);
    let err = bootstrap_first_user(&ctx, &SecretString::from("pw"), &logs, &run)
        .expect_err("a fake mongod never becomes ready");
    let stderr_text = std::fs::read_to_string(logs.join(BOOTSTRAP_STDERR_FILE)).unwrap_or_default();
    (err, stderr_text)
}

#[test]
fn a_missing_shared_library_names_the_library_and_the_packages() {
    let (err, stderr_text) = bootstrap(&format!("echo '{LOADER_LINE}' >&2\nexit 127"));
    assert_eq!(err.code(), crate::error::CODE_ENGINE);
    let message = err.user_message();
    assert!(message.contains("libcurl.so.4"), "{message}");
    assert!(
        message.contains("sudo apt install libcurl4 libssl3"),
        "{message}"
    );
    assert!(
        message.contains("sudo dnf install libcurl openssl-libs"),
        "{message}"
    );
    assert!(message.contains("docs/install/mongodb.md"), "{message}");
    // The original loader line is not hidden from the log detail.
    assert!(err.to_string().contains(LOADER_LINE), "{err}");
    assert!(stderr_text.contains("libcurl.so.4"), "{stderr_text}");
}

#[test]
fn other_bootstrap_failures_do_not_get_the_library_hint() {
    for body in [
        "echo 'Failed to bind: Address already in use' >&2\nexit 48",
        "echo 'something unrelated broke' >&2\nexit 1",
        "exit 1",
    ] {
        let (err, _) = bootstrap(body);
        assert_eq!(err.code(), crate::error::CODE_ENGINE);
        let message = err.user_message();
        assert_eq!(message, crate::strings::ERR_ENGINE, "{body}");
        assert!(!message.contains("apt install"), "{body}");
    }
}

#[test]
fn a_hostile_library_name_is_never_echoed_into_the_message() {
    let output = "mongod: error while loading shared libraries: lib$(rm -rf).so: \
                  cannot open shared object file";
    assert!(loader_failure(output).is_none());
}

/// The instance directory, stderr file included, is removed when a create is
/// rolled back, so a failed bootstrap passes mongod's stderr on to ours.
#[test]
fn the_loader_line_is_passed_on_after_a_failed_bootstrap() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join(BOOTSTRAP_STDERR_FILE);
    std::fs::write(&path, format!("{LOADER_LINE}\n")).expect("stderr file");
    let mut seen = Vec::new();
    forward_output(&path, &mut seen);
    assert_eq!(String::from_utf8_lossy(&seen), format!("{LOADER_LINE}\n"));

    let mut nothing = Vec::new();
    forward_output(&dir.path().join("absent"), &mut nothing);
    assert!(nothing.is_empty());
}

/// Task 3: mongod prints raw JSON log lines on stdout even with `--logpath`.
/// A successful create must not show them, so the bootstrap captures stdout to
/// its own file and only forwards it when the bootstrap fails.
#[test]
fn bootstrap_stdout_is_captured_to_its_own_file() {
    let dir = tempdir().expect("tempdir");
    let (ctx, logs, run) = fixture(
        dir.path(),
        "echo 'Shuffling initializers'\necho 'Applied --setParameter options'\nexit 1",
    );
    let _ = bootstrap_first_user(&ctx, &SecretString::from("pw"), &logs, &run)
        .expect_err("a fake mongod never becomes ready");
    let stdout_text =
        std::fs::read_to_string(logs.join(BOOTSTRAP_STDOUT_FILE)).unwrap_or_default();
    assert!(
        stdout_text.contains("Shuffling initializers"),
        "bootstrap stdout must be captured, not printed: {stdout_text:?}"
    );
}
