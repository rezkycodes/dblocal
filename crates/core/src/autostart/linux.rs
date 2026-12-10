//! Linux login items: a `systemd --user` unit with an XDG autostart fallback.
//!
//! PRD `F-AUT-01` AC1 asks for a user-level mechanism with no sudo. The primary
//! path is `$XDG_CONFIG_HOME/systemd/user/localith.service` enabled through
//! `systemctl --user`; when the machine has no user systemd (containers, some
//! WMs, WSL without systemd) the same login item is written as
//! `$XDG_CONFIG_HOME/autostart/localith.desktop`, which every XDG autostart
//! implementation understands.
//!
//! Nothing here touches a real file outside the injected `config_home`, and
//! every helper command goes through the injected [`CommandRunner`].

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::backend::{
    AutostartBackend, CommandRunner, LoginItem, LoginItemStatus, quote_systemd_exec,
};
use super::consts;
use super::error::{AutostartError, AutostartResult};

pub mod upgrade;

/// `systemd --user` unit under `$XDG_CONFIG_HOME/systemd/user/`.
pub struct LinuxBackend {
    unit_path: PathBuf,
    /// `.wants` directories `enable` may have created a symlink in. `enable`
    /// uses `graphical-session.target` (D3), but a unit enabled by an older
    /// build lived under `default.target.wants`, so both are recognised.
    wants_dirs: Vec<PathBuf>,
    desktop_path: PathBuf,
    runner: Arc<dyn CommandRunner>,
}

impl LinuxBackend {
    /// Builds the backend for `config_home` (the XDG config root).
    pub fn new(_home: &Path, config_home: &Path, runner: Arc<dyn CommandRunner>) -> Self {
        let user_dir = config_home.join("systemd").join("user");
        Self {
            unit_path: user_dir.join(consts::SYSTEMD_UNIT_FILE),
            wants_dirs: vec![
                user_dir.join("graphical-session.target.wants"),
                user_dir.join("default.target.wants"),
            ],
            desktop_path: config_home.join("autostart").join(consts::XDG_DESKTOP_FILE),
            runner,
        }
    }

    /// Absolute path of the systemd unit file.
    pub fn unit_path(&self) -> &Path {
        &self.unit_path
    }

    /// The primary `.wants` directory `enable` targets (graphical session, D3).
    pub fn wants_dir(&self) -> &Path {
        &self.wants_dirs[0]
    }

    /// Absolute path of the XDG desktop file.
    pub fn desktop_path(&self) -> &Path {
        &self.desktop_path
    }

    /// Whether a user systemd manager answers on this machine.
    ///
    /// Asked of `systemctl --user` itself rather than guessed from the
    /// environment: a login item that `enable`s a unit on a machine whose user
    /// manager never starts would be silently ignored.
    pub fn has_user_systemd(&self) -> bool {
        match self.runner.run(
            consts::SYSTEMCTL,
            &["--user".to_owned(), "show-environment".to_owned()],
        ) {
            Ok(output) => output.success(),
            Err(_) => false,
        }
    }

    fn systemctl(&self, args: &[&str]) -> AutostartResult<()> {
        let mut owned: Vec<String> = vec!["--user".to_owned()];
        owned.extend(args.iter().map(|s| (*s).to_owned()));
        let output = self.runner.run(consts::SYSTEMCTL, &owned)?;
        if output.success() {
            Ok(())
        } else {
            Err(AutostartError::CommandFailed {
                program: consts::SYSTEMCTL,
                detail: if output.stderr.is_empty() {
                    format!("exit {}", output.code)
                } else {
                    output.stderr
                },
            })
        }
    }

    /// Runs `systemctl --user daemon-reload`, for the unit-refresh path.
    pub(super) fn reload_daemon(&self) -> AutostartResult<()> {
        self.systemctl(&["daemon-reload"])
    }

    /// Whether the user manager positively says the login unit is stopped, so no
    /// process is left in it (it keeps running servers after the app exited,
    /// because the unit sets `RemainAfterExit=yes`).
    ///
    /// Only `inactive` and `failed` count. Everything else answers `false`: a
    /// unit that is active, starting or stopping, and every case where the
    /// manager cannot be asked (no user bus in the caller's environment, a failed
    /// call, unexpected output). Keeping a file that could have gone costs a
    /// disabled leftover; removing one that was needed costs the servers their
    /// clean shutdown.
    fn unit_is_stopped(&self) -> bool {
        let args = ["--user", "is-active", consts::SYSTEMD_UNIT_ARG].map(str::to_owned);
        // `is-active` exits non-zero for a stopped unit, so the word it prints is
        // the answer and the exit code is not.
        self.runner
            .run(consts::SYSTEMCTL, &args)
            .is_ok_and(|output| matches!(output.stdout.trim(), "inactive" | "failed"))
    }
}

impl AutostartBackend for LinuxBackend {
    fn enable(&self, item: &LoginItem) -> AutostartResult<LoginItemStatus> {
        if self.has_user_systemd() {
            // D2: remember what was there before this call so a failed enable can
            // restore the machine exactly as it was (no half-written unit that
            // `status` would then report as enabled).
            let previous_unit = std::fs::read(&self.unit_path).ok();
            self.write_unit(item)?;
            // `daemon-reload` is required before a fresh unit can be enabled;
            // a failure means the unit is not actually registered, so it is
            // reported and rolled back rather than swallowed.
            let reload = self.systemctl(&["daemon-reload"]);
            let enabled =
                reload.and_then(|()| self.systemctl(&["enable", consts::SYSTEMD_UNIT_ARG]));
            if let Err(err) = enabled {
                self.restore_unit(previous_unit.as_deref());
                let _ = self.systemctl(&["daemon-reload"]);
                return Err(err);
            }
            // A stale desktop entry from an earlier fallback would double-start
            // the app, so it is removed once the unit is in place.
            remove_if_present(&self.desktop_path)?;
            return Ok(LoginItemStatus {
                enabled: true,
                location: self.unit_path.clone(),
            });
        }
        self.write_desktop(item)?;
        Ok(LoginItemStatus {
            enabled: true,
            location: self.desktop_path.clone(),
        })
    }

    fn disable(&self) -> AutostartResult<LoginItemStatus> {
        let had_unit = self.unit_path.exists();
        if had_unit {
            // Best effort: `systemctl --user disable` removes the wants symlink
            // through systemd. When no manager is running it fails, so the
            // symlink is removed by hand below; a refusal here must not leave a
            // half-removed login item behind.
            let _ = self.systemctl(&["disable", consts::SYSTEMD_UNIT_ARG]);
            for wants_dir in &self.wants_dirs {
                remove_wants_symlink(wants_dir, &self.unit_path);
            }
            // Removing the unit *file* while the unit is still running makes
            // systemd drop its knowledge of the cgroup (`LoadState=not-found`) on
            // its next reload, so ending the user session then SIGKILLs the
            // servers still inside it instead of SIGTERMing them. The `.wants`
            // symlink above is what actually stops the next login, so the file
            // stays unless the unit is known to be stopped (a leftover file is
            // reported disabled by `status`, which counts the symlink, and the
            // next `enable` rewrites it).
            if self.unit_is_stopped() {
                remove_if_present(&self.unit_path)?;
            }
            let _ = self.systemctl(&["daemon-reload"]);
        }
        remove_if_present(&self.desktop_path)?;
        Ok(LoginItemStatus {
            enabled: false,
            location: if had_unit {
                self.unit_path.clone()
            } else {
                self.desktop_path.clone()
            },
        })
    }

    fn status(&self) -> AutostartResult<LoginItemStatus> {
        // D2: a unit file alone is not "enabled" — it is a dead file when the
        // `enable` (or its rollback) never registered it. Count the unit as the
        // mechanism only when its `default.target.wants`-style symlink exists;
        // otherwise fall back to the presence of the unit file only to name the
        // location, but report `enabled: false`.
        let unit_present = self.unit_path.exists();
        let unit_enabled = unit_present
            && self
                .wants_dirs
                .iter()
                .any(|dir| wants_link_exists(dir, &self.unit_path));
        let (enabled, location) = if unit_enabled {
            (true, self.unit_path.clone())
        } else if self.desktop_path.exists() {
            (true, self.desktop_path.clone())
        } else if unit_present {
            // A unit file with no wants symlink: not enabled. Report the path so
            // the user can see what `disable` will clean up.
            (false, self.unit_path.clone())
        } else {
            (false, self.unit_path.clone())
        };
        Ok(LoginItemStatus { enabled, location })
    }

    fn refresh_existing(
        &self,
        item: &LoginItem,
    ) -> AutostartResult<super::backend::UpgradeOutcome> {
        self.refresh_existing_impl(item)
    }
}

impl LinuxBackend {
    /// Restores the unit file to what it was before a failed `enable`.
    fn restore_unit(&self, previous: Option<&[u8]>) {
        match previous {
            Some(bytes) => {
                let _ = write_file(&self.unit_path, &String::from_utf8_lossy(bytes));
            }
            None => {
                let _ = remove_if_present(&self.unit_path);
            }
        }
    }
}

impl LinuxBackend {
    fn write_unit(&self, item: &LoginItem) -> AutostartResult<()> {
        let exec = systemd_exec_line(item)?;
        // D3: bind to the graphical session, not `default.target`. A unit on
        // `default.target` starts at the first login session, before the
        // compositor imports `DISPLAY`/`WAYLAND_DISPLAY` into the user manager,
        // so the app would take the headless path instead of the tray path
        // (F-AUT-01 AC3). `After=`/`PartOf=` order it with the session, and
        // `WantedBy=graphical-session.target` pulls it in only once the session
        // exists. Window managers without systemd session integration (plain
        // i3/sway) never activate that target, so on those the XDG `.desktop`
        // fallback is the portable mechanism; see docs/architecture/autostart.md.
        //
        // The `[Service]` keys keep the database servers in the unit's cgroup
        // alive across the app's exit and stop them cleanly; each one is
        // explained on `upgrade::current_unit_body`.
        let body = super::linux::upgrade::current_unit_body(&exec);
        write_file(&self.unit_path, &body)
    }

    fn write_desktop(&self, item: &LoginItem) -> AutostartResult<()> {
        let exec = desktop_exec_line(item)?;
        let body = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={}\n\
             Comment=Localith local database manager\n\
             Exec={exec}\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n",
            consts::DESKTOP_NAME
        );
        write_file(&self.desktop_path, &body)
    }
}

/// Builds the `ExecStart=` value for the systemd unit.
fn systemd_exec_line(item: &LoginItem) -> AutostartResult<String> {
    let mut parts = Vec::with_capacity(1 + item.args.len());
    parts.push(quote_systemd_exec(&item.exe)?);
    for arg in &item.args {
        // Flags such as `--autostart` contain no whitespace, but quoting is
        // uniform across the line so a future argument with a space is safe.
        parts.push(quote_systemd_exec(Path::new(arg))?);
    }
    Ok(parts.join(" "))
}

/// Builds the `Exec=` value for the XDG desktop entry.
///
/// The desktop-entry spec reserves `%` for field codes and requires it to be
/// doubled, and quoting is by double quotes with backslash escapes. Single
/// quotes are accepted by the common implementations but not by the spec, so
/// this path stays spec-shaped.
fn desktop_exec_line(item: &LoginItem) -> AutostartResult<String> {
    let mut parts = Vec::with_capacity(1 + item.args.len());
    parts.push(quote_desktop_exec(&item.exe.display().to_string())?);
    for arg in &item.args {
        parts.push(quote_desktop_exec(arg)?);
    }
    Ok(parts.join(" "))
}

fn quote_desktop_exec(raw: &str) -> AutostartResult<String> {
    if raw.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
        return Err(AutostartError::InvalidExe {
            reason: "contains control character",
        });
    }
    let mut quoted = String::with_capacity(raw.len() + 2);
    quoted.push('"');
    for ch in raw.chars() {
        match ch {
            '%' => quoted.push_str("%%"),
            '"' | '\\' | '`' | '$' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

fn write_file(path: &Path, body: &str) -> AutostartResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| AutostartError::WriteFailed {
            path: display(path),
        })?;
    }
    fs::write(path, body).map_err(|_| AutostartError::WriteFailed {
        path: display(path),
    })
}

fn remove_if_present(path: &Path) -> AutostartResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(AutostartError::WriteFailed {
            path: display(path),
        }),
    }
}

/// Whether any symlink in `wants_dir` points at `unit_path` (D2).
///
/// This is what makes a unit file actually *enabled*: `systemctl --user enable`
/// creates the `.wants` symlink; a bare unit file left by a failed enable is not
/// a live login item.
fn wants_link_exists(wants_dir: &Path, unit_path: &Path) -> bool {
    let dir = match fs::read_dir(wants_dir) {
        Ok(dir) => dir,
        Err(_) => return false,
    };
    for entry in dir.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let Ok(target) = fs::read_link(&path) else {
            continue;
        };
        let points_at_unit = target == unit_path
            || target.file_name() == unit_path.file_name()
            || target.ends_with(unit_path.file_name().unwrap_or_default());
        if points_at_unit {
            return true;
        }
    }
    false
}

/// Removes a `.wants` symlink pointing at our unit.
///
/// Only a symlink whose target is our unit file is removed, so no other entry
/// in that directory can be lost.
fn remove_wants_symlink(wants_dir: &Path, unit_path: &Path) {
    let dir = match fs::read_dir(wants_dir) {
        Ok(dir) => dir,
        Err(_) => return,
    };
    for entry in dir.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let target = match fs::read_link(&path) {
            Ok(target) => target,
            Err(_) => continue,
        };
        let points_at_unit = target == unit_path
            || target.file_name() == unit_path.file_name()
            || target.ends_with(unit_path.file_name().unwrap_or_default());
        if points_at_unit {
            let _ = fs::remove_file(&path);
        }
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

// The backend type is compiled on every host (so `backend_for(Os::Linux, ...)`
// keeps type-checking), but its behaviour is a POSIX one: systemd `.wants`
// symlinks and `/`-rooted XDG paths. Windows has neither, so its filesystem
// tests cannot assert anything true there and are only built on unix.
#[cfg(all(test, unix))]
mod tests;
