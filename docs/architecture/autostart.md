# Autostart (W4-D)

This document describes the login-item backends and the `--autostart` mode
implemented in `crates/core/src/autostart` and wired through the CLI and the GUI
bootstrap. It covers PRD `F-AUT-01` (app starts at login) and `F-AUT-02`
(chosen instances start at login).

## Scope and ownership

| File | Role |
|---|---|
| `crates/core/src/autostart/mod.rs` | Wiring, `host_backend`, home/config resolution |
| `autostart/backend.rs` | `AutostartBackend`, `CommandRunner`, `LoginItem`, quoting helpers |
| `autostart/linux.rs` | `systemd --user` unit + XDG desktop fallback |
| `autostart/macos.rs` | LaunchAgent plist |
| `autostart/windows.rs` | `HKCU\...\Run` value |
| `autostart/plan.rs` | Pure decisions: `decide_mode`, `flagged_targets` |
| `autostart/runner.rs` | Bounded, independent start fan-out |
| `autostart/mode.rs` | `run_pass`: plan + service |
| `autostart/error.rs` | `DBL-8500..8505`, messages in `messages.rs` |
| `crates/cli/src/commands/autostart.rs` | `dblocal autostart status\|enable\|disable` and the login mode |
| `crates/gui/src/app/bootstrap.rs` | `run_autostart_with_service`: tray-only login path |
| `crates/gui/src/lib.rs` | `run_autostart()` |

## Login item per OS (`F-AUT-01` AC1)

Every backend implements `AutostartBackend` (`enable`, `disable`, `status`) and
receives a `CommandRunner` and an injected config root, so the whole surface is
unit-tested on Linux with a temp root and a fake runner. **Nothing here writes
to the user's real home in a test**, and the development process never runs the
real `systemctl --user enable`, `launchctl`, or `reg`.

The command is always the absolute path of the running binary, quoted for the
target OS, plus `--autostart` (`consts::AUTOSTART_FLAG`):

| OS | Mechanism | Location | Quote form |
|---|---|---|---|
| Linux (systemd) | `systemd --user` unit, `systemctl --user enable` | `$XDG_CONFIG_HOME/systemd/user/dblocal.service` | `ExecStart="<abs path>" "--autostart"` |
| Linux (no user systemd) | XDG desktop entry | `$XDG_CONFIG_HOME/autostart/dblocal.desktop` | `Exec="<abs path>" "--autostart"` (`%` doubled) |
| macOS | LaunchAgent plist, `launchctl bootstrap gui/<uid>` | `~/Library/LaunchAgents/dev.dblocal.DBLocal.plist` | `<string>` with XML escaping |
| Windows | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\DBLocal` | registry value via `reg.exe` | CommandLineToArgvW quoting |

The Linux backend asks `systemctl --user show-environment` whether a user
manager answers; only then does it write the unit and `enable` it. Otherwise it
writes the desktop entry. When systemd becomes available later, `enable`
removes a stale desktop entry so the app cannot start twice.

The unit binds to the **graphical session**, not `default.target` (fix D3):
`After=graphical-session.target`, `PartOf=graphical-session.target`,
`WantedBy=graphical-session.target`. A unit on `default.target` starts at the
first login session, before the compositor imports `DISPLAY`/`WAYLAND_DISPLAY`
into the user manager, so the app would take the headless path instead of the
tray path `F-AUT-01` AC3 wants. On a session where the display is imported (as
here: `systemd-run --user --wait --collect -P env` shows `DISPLAY=:0`,
`WAYLAND_DISPLAY=wayland-0`, and `systemctl --user is-active
graphical-session.target` is `active`), the graphical-session unit runs with the
tray available.

**Caveat (documented, not fixed):** a window manager that never activates
`graphical-session.target` (plain i3/sway without systemd session integration)
will not run the unit. On those, the XDG `.desktop` fallback is the portable
mechanism — but today that fallback is chosen only when no user systemd manager
exists at all. A future task may broaden the choice; for now the limitation is
stated here.

**Failed enable is rolled back (fix D2).** `enable` records the unit file's
previous content before writing. If `daemon-reload` or `enable` fails, it
restores the previous content (or removes a unit this call created) and reports
the original error, so a half-written unit cannot make `status` claim the login
item exists. `status` counts the systemd unit as enabled only when a `.wants`
symlink points at it (`graphical-session.target.wants/` or the legacy
`default.target.wants/`); a bare unit file is reported `enabled: false`.

**Removal (`F-AUT-01` AC2).** `disable` deletes every file or value the backend
created: the unit, its `.wants` symlink in either target (only a symlink whose
target is our unit, never a neighbour), the desktop entry, the plist, or the
`Run` value. It is idempotent: removing an absent item is a success.

One Linux exception (round 4): the `.wants` symlink is always removed (that is
what stops the next login), but the unit **file** is removed only when
`systemctl --user is-active` says `inactive` or `failed`. Otherwise it is kept:
while the unit is active, starting or stopping, and also when the manager cannot
be asked at all (no user bus in the caller's environment, as under `sudo`, `cron`
or a bare SSH command). Removing the file of a running unit makes systemd forget
how to stop its cgroup on its next reload (`LoadState=not-found`): logout no
longer stops it, and the session end **SIGKILLs** the servers still inside it
instead of SIGTERMing them. `status` reports a kept file with no symlink as
disabled, and the next `enable` rewrites the same file.

## `--autostart` mode (`F-AUT-01` AC3)

The login item passes `--autostart`. `cli::run` normalizes that token into the
hidden `autostart-run` subcommand before parsing.

### Headless CLI path (no display — the boot case, fix D1)

Without `DISPLAY`/`WAYLAND_DISPLAY` (exactly a systemd user unit at boot before
`import-environment`), the CLI runs `mode::run_pass` against a real service and
**waits for every flagged start to finish** before returning:

- `AutostartService::start` requests the start; `start_targets` then calls
  `wait_started(id, bound)` inside the same worker, so the waits run
  concurrently and one hanging engine never serializes the rest.
- `bound = engine start timeout + AUTOSTART_START_MARGIN_SECS` (15 s), both
  values from `consts` — never an invented number.
- One stderr line per flagged instance: `autostart: instance started: <name>` or
  `autostart: instance failed to start: <name> — [DBL-xxxx] …`.
- Exit 0 only when every flagged instance started; exit 1 otherwise. There is no
  modal and no tray at boot, so the visible failure channel is the one stderr line
  per instance and the journal (`journalctl --user -u dblocal`). Note that the
  unit is **not** marked `failed`: `SuccessExitStatus=1` treats the pass's exit 1
  as an expected outcome so the unit stays active and its servers stay alive (see
  "Keeping the servers alive"). Look at the journal lines, not the unit state.

A one-line note `Autostart: the tray is unavailable; the instances keep running without a
window.` is written once, then the process exits — but only *after* the engines
are up, so the detached engines outlive it.

### GUI path (a display is present)

`gui::run_autostart()` starts the flagged instances through the same
`start_targets` (which waits per instance), then presents itself through the
pure `decide_gui_presentation(tray_available)` (fix D4):

| Tray host | Decision | Result |
|---|---|---|
| present | `TrayOnly` | no window; the tray is the UI (AC3) |
| absent | `Window` | open the main window (PRD `F-TRY-01` AC3 fallback) |

The decision is written to stderr (`journalctl --user -u dblocal` shows it), so
a login-mode run is diagnosable even before a tracing subscriber exists. A
missing tray no longer leaves an invisible ~170 MB process that nothing can quit.

## Instance autostart (`F-AUT-02`)

`plan::flagged_targets` selects only instances with `autostart == true` whose
status is `Stopped` or `Failed` — a running or transitioning instance is left
alone so a double login cannot race a live engine. Each target carries its
engine so `start_wait_bound` can pick the right timeout.

`runner::run_start_targets` fans the starts out to at most
`consts::AUTOSTART_CONCURRENCY` (4) workers, one target per worker iteration:

- one failure is recorded in the summary and **never blocks the rest** (AC2);
- there is **no modal dialog**: a failed start becomes the `failed` status the
  tray and window already render, carrying the usual `DBL-1005`/diagnosis.

`mode::run_pass` reads `list_instances`, applies the plan, runs the fan-out and
returns the decision together with one outcome per target in input order. The
fan-out **waits** (fix D1): `start_instance` returns an `OperationId`
immediately and the engine comes up asynchronously, so the pass polls the store
until each instance leaves `starting`. A failed instance is reported with the
stored `DBL-xxxx` code; a wait that exceeds its bound reports `DBL-8401`.


## CLI

```
dblocal autostart status [--json]
dblocal autostart enable [--json]
dblocal autostart disable [--json]
```

`status`/`disable` print `autostart: enabled` / `autostart: disabled` on stdout
and `location: <path>` on stderr; `--json` prints one line
`{"enabled":bool,"location":"..."}`. Exit codes follow `docs/architecture/cli.md`:
0 success, 2 unknown action, 1 backend failure (with the `DBL-85xx` code on
stderr). `autostart` needs no state database, so the CLI dispatches it before
building `LocalService`; a login item must not fail because the store could not
be opened.

## Errors

`DBL-8500..8599` is the reserved "packaging and autostart helpers" range
(`docs/architecture/error-codes.md`). Messages are user-facing and live in
`autostart/messages.rs`; `Debug` and `Display` never carry a path or helper
stderr that could hold a secret.

## Tests

- Unit (no engine): every backend against a fake `CommandRunner` and a temp
  root; quoting for spaces, `%`, `&`, embedded quotes; `decide_mode` and
  `flagged_targets` tables; the bounded fan-out (order, independence,
  concurrency bound, fail-fast concurrency proof).
- CLI: `run_action_with` driven by a fake backend for the enabled/disabled/
  failing/unknown paths and the JSON shape; parse tests for the subcommands and
  the `--autostart` normalization.
- GUI lib: the existing bootstrap suite still passes with the login mode added.
- E2e (`#[ignore]`, run under the e2e lock, ports 20000-29999):
  `autostart_two_flagged_one_blocked` starts two flagged PostgreSQL instances,
  holds one's port with a foreign listener, and asserts the free one reaches
  Running while the blocked one ends Failed with `DBL-1005` — the other start is
  not blocked.

## Mutation checks

Each reversion was applied, the red output pasted, the file restored
(`git status --short` empty afterwards).

**1. Leave files behind after disable** — `linux.rs`, drop the
`remove_wants_symlink`/`remove_if_present` calls in `disable`:

```text
% cargo test -p dblocal-core --lib autostart::linux::tests::disable_removes
test autostart::linux::tests::disable_removes_the_unit_the_wants_link_and_the_desktop_file ... FAILED
panicked at crates/core/src/autostart/linux.rs:470:9: unit left behind
```

**2. Skip quoting a path with spaces** — `backend.rs::quote_systemd_exec`
returns the raw path when it contains a space:

```text
% cargo test -p dblocal-core --lib autostart::backend::tests::systemd_exec_quotes
test autostart::backend::tests::systemd_exec_quotes_a_path_with_spaces ... FAILED
assertion `left == right` failed
  left: "/opt/My App"
 right: "\"/opt/My App\""
```

**3. Start instances serially** — `runner.rs::consts_workers` returns 1:

```text
% cargo test -p dblocal-core --lib autostart::runner::tests::starts_are_concurrent_not_serial
test autostart::runner::tests::starts_are_concurrent_not_serial ... FAILED
assertion `left == right` failed: both starts must be in flight at once
  left: 0
 right: 2
test result: FAILED. 0 passed; 1 failed ... finished in 4.01s
```

The bounded 2 s deadline is what makes this a four-second red test rather than a
deadlocked barrier.

**4. Show a dialog / abort on failure** — `runner.rs`, after the joins, return
`AutostartError::PlanFailed` when any outcome is an error:

```text
% cargo test -p dblocal-core --lib autostart::runner::tests::one_failure_does_not_block
test autostart::runner::tests::one_failure_does_not_block_the_others ... FAILED
panicked at crates/core/src/autostart/runner.rs:182:58: run: PlanFailed { .. }
```

## Unverified

- **macOS:** cannot be built or run here; the LaunchAgent code is compile-checked
  logic only and is exercised on Linux against a temp home and a fake runner.
- **Windows:** the `Run` value path is unit-tested through `reg.exe` quoting on
  Linux. The real Windows backend compiles for `--target x86_64-pc-windows-gnu`:
  a minimal probe crate that includes the unchanged `backend.rs`, `windows.rs`
  and `macos.rs` builds for that target (the full workspace `cargo check
  --target x86_64-pc-windows-gnu` cannot run because `aws-lc-sys` needs a mingw C
  compiler this host does not have — the same pre-existing limitation as
  `docs/architecture/process.md`). A real registry round trip is listed in
  `docs/dev/windows-verification.md`.
- **Real `systemctl --user enable`:** the reviewer performs one real
  enable/disable round trip and `systemd-analyze verify` on a generated unit; the
  worker never runs it during development (task rule).

## Recorded e2e run (2026-11-22, Fedora, Linux x86_64)

```text
% flock -w 3600 "$HOME/.cache/dblocal-e2e.lock" DBLOCAL_E2E=1 \
    cargo test -p dblocal-core --test service_e2e -- --ignored --test-threads=1 \
    --nocapture autostart_two_flagged_one_blocked
auto-blocked failed with [DBL-1005] That port is already used by another process. (PortInUse)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 15 filtered out; finished in 2.13s
```

Exit code 0; no `postgres` process from the temp home survived.

## Fix round 1 (D1–D5) — real-binary evidence (2026-11-23)

Re-verified on the merged head (main + W4-D, merge `59798f6`) with the shipped
binary; the `client`/`db`/`user` W4-A commands are present alongside
`autostart`.

### D1 red first (unit test on the pre-fix head)

```text
% cargo test -p dblocal-core --lib autostart::mode::tests::run_pass_waits_for_every_start_to_finish
test autostart::mode::tests::run_pass_waits_for_every_start_to_finish ... FAILED
panicked at crates/core/src/autostart/mode.rs:227:9:
run_pass returned before the start operation finished (D1)
```

### D1 green, one flagged instance, no display (real binary)

Isolated `DBLOCAL_HOME`, one valkey instance flagged `autostart`, status
stopped. Before the fix: exit 0 in 0 s, row left `starting`, no process.

```text
% env -u DISPLAY -u WAYLAND_DISPLAY dblocal --autostart
autostart: instance started: vk-auto
Autostart: the tray is unavailable; the instances keep running without a window.
exit=0 elapsed=0.37s
store: [('vk-auto', 'running', 3241730)]
LISTEN 127.0.0.1:20501   LISTEN [::1]:20501
```

### D1 + F-AUT-02 AC2, two flagged, one port held (real binary)

Two flagged valkey instances; a foreign listener holds `20502`.

```text
% env -u DISPLAY -u WAYLAND_DISPLAY dblocal --autostart
autostart: instance started: vk-auto
autostart: instance failed to start: vk-blocked — [DBL-1005] That port is already used by another process.
Autostart: the tray is unavailable; the instances keep running without a window.
exit=1 elapsed=0.32s
store: [('vk-auto', 'running', 3278370), ('vk-blocked', 'failed', None)]
valkey: 3278370 .../valkey-server 127.0.0.1:20501
20501 listening: yes
```

The free instance is up and listening; the blocked one is `failed` with the
`DBL-1005` port diagnosis; exit 1, reported in the journal (the unit itself stays
active because `SuccessExitStatus=1`). No modal dialog.

### D3 unit verify + what a unit really sees (real systemd user manager)

Generated with the CLI into a temp config root (fake `systemctl` so no real
enable ran), then verified on a copy:

```text
% systemd-analyze --user verify /tmp/w4d_d3/verify.service
(no output)  exit=0
```

```text
% systemd-run --user --wait --collect -P env | grep -E 'DISPLAY|WAYLAND'
DISPLAY=:0
WAYLAND_DISPLAY=wayland-0
% systemctl --user is-active graphical-session.target
active
```

A graphical-session unit therefore starts in a session that already has the
display, so the tray path is reachable (D3).

### D4 both branches (real binary, Xwayland)

Private session bus (no StatusNotifierWatcher):

```text
Autostart: the tray is unavailable, the window was opened.
windows: 0x01000001   (a mapped window exists)
```

Real session bus (tray host present):

```text
Autostart: tray active, no window.
windows: (no dblocal window)
```

### D5

`resolve_login_exe_from` prefers a real `$APPIMAGE` file over `current_exe()`;
unit-tested through the seam. **Not run on a real AppImage** — none available
here.

### Mutation checks for the fix round (red then restored, `git status` clean)

**D1 — do not wait for the start** (`mode.rs::start_targets` drops the
`wait_started` call):

```text
% cargo test -p dblocal-core --lib autostart::mode::tests::run_pass_waits_for_every_start_to_finish
test autostart::mode::tests::run_pass_waits_for_every_start_to_finish ... FAILED
panicked at crates/core/src/autostart/mode.rs:334:9 (run_pass returned before the start finished)
```

**D2 — no rollback and status ignores the wants symlink** (`linux.rs`):

```text
% cargo test -p dblocal-core --lib autostart::linux::tests::a_failed_enable_rolls_back_a_newly_written_unit
test ... FAILED  panicked at crates/core/src/autostart/linux.rs:674:9
% cargo test -p dblocal-core --lib autostart::linux::tests::status_is_not_enabled_for_a_unit_without_a_wants_symlink
test ... FAILED  panicked at crates/core/src/autostart/linux.rs:723:9
```

**D4 — always tray-only, never a window** (`plan.rs::decide_gui_presentation`):

```text
% cargo test -p dblocal-core --lib autostart::plan::tests::gui_presentation
test autostart::plan::tests::gui_presentation_without_a_tray_opens_a_window ... FAILED
assertion `left == right` failed
  left: TrayOnly
 right: Window
```

## Login launch while DBLocal already runs

A GUI login launch goes through the single-instance guard with
`ShowPolicy::Autostart` (`docs/architecture/single-instance.md`). If an app
already owns the data home, the login item starts no second app and **does not
pop the window**; it asks the running app to run its flagged-instance pass
(`start_flagged_instances`) over the channel and exits 0, printing
`GUI_ALREADY_RUNNING`. The pass runs in the app that already exists, so the single
running app owns every engine it starts and the login item stays short-lived. The
headless login pass (no display) is unchanged and does not take the lock.

## Keeping the servers alive across the app's exit (round 4)

A login-started app runs **inside its unit's cgroup**. With a plain `Type=simple`
unit the moment the main process exits systemd considers the unit finished and,
with the default `KillMode=control-group`, sends SIGTERM to everything left in the
cgroup and then SIGKILLs whatever does not exit promptly. That took down:

- the database servers the app or the headless login pass had started (engines
  only call `process_group(0)`, so they stay in the unit's cgroup), and
- a login-started app's in-app-update restart, because the relaunched child was in
  the same cgroup.

Round 3 tried to fix this with `ExitType=cgroup` + `KillMode=mixed`. Both were
wrong:

- **`KillMode=mixed` sends SIGTERM to the main process only** and SIGKILLs every
  other process in the cgroup. So `systemctl --user stop`, logout and shutdown
  hard-killed the servers — worse than 0.4.4 for the stop path.
- **`ExitType=` is a systemd v250+ key.** On 249 (Ubuntu 22.04, supported) it is an
  unknown key that is logged and ignored, so `ExitType` stayed `main` and even a
  quit killed the servers there.

The current body fixes both without changing what a quit does:

```ini
[Service]
Type=simple
RemainAfterExit=yes
SuccessExitStatus=1
ExitType=cgroup
KillMode=control-group
ExecStart="<abs path>" "--autostart"
Restart=no
```

- **`RemainAfterExit=yes`** keeps the unit `active` after its main process exits,
  on every supported systemd including 249. Exiting the app therefore no longer
  ends the unit or touches what it left behind: a quit leaves exactly what a
  hand-started app leaves — the servers keep running.
- **`SuccessExitStatus=1`** is part of the same fix. A headless login pass that
  starts some flagged instances and fails others exits 1; without this, that
  non-zero main exit still finishes the unit and tears its cgroup down.
- **`KillMode=control-group`** (the default, written out so a later edit cannot
  silently change it) keeps the stop path correct: an explicit
  `systemctl --user stop`, a logout or a session end sends **SIGTERM to every
  process** in the cgroup and SIGKILLs only what outlives `TimeoutStopSec`, so a
  server that shuts down within that time is never SIGKILLed. `KillMode=mixed`
  and `KillMode=process` are both excluded here.
- **`ExitType=cgroup`** is kept for systemd 250+: there the servers also survive
  a *crashed* main process (a signal, or a panic's exit 101), which
  `RemainAfterExit=` alone does not cover. 249 logs the unknown key and ignores
  it; a quit is still covered by `RemainAfterExit=yes`.

What follows from keeping the unit active (measured on 249 and 259):

- **A crash differs by version.** On 249 the unit fails and systemd stops the
  servers with SIGTERM (a clean shutdown); on 250+ they keep running.
- **A failed login pass is quiet.** It leaves the unit `active`, so it is not
  listed by `systemctl --user --failed`; `systemctl --user status` still shows
  the `status=1/FAILURE` of the main process.
- **`systemctl --user start` is a no-op** while the unit is active without an
  app. `restart` stops the servers cleanly and starts the login pass or app again.
- **An out-of-memory kill of one server stops the whole unit** (systemd's default
  `OOMPolicy=stop`); the others get SIGTERM.

The app does not treat "unit active" as "app running": it is tracked by its
single-instance lock and its own process identity. The one place that asks
systemd is `disable`, to decide whether the unit file may be removed (see
"Removal").

### Refreshing a unit enabled by an older version

A login item enabled by 0.4.4 or an earlier build keeps that build's unit body.
The first time a newer binary runs (a normal GUI launch, or the login pass) it
calls `autostart::refresh_host_login_item`, which rewrites the observed unit
**only** when all of these hold:

- the item is enabled (a `.wants` symlink points at our unit);
- the body on disk is byte-identical to a body a shipped build wrote (the three
  historical templates — the oldest `default.target` unit, the round-1
  graphical-session unit, and the round-3 `ExitType`/`KillMode=mixed` unit — are
  pinned in `autostart/linux/upgrade.rs`);
- the body differs from the current one.

On a rewrite it runs `systemctl --user daemon-reload`. It **never writes a
`.wants` symlink and never calls `systemctl enable`**, so it cannot create or
enable a login item. A unit a user or packager edited is left untouched and
reported as `Unrecognised` (a warning on stderr); it is never overwritten. The
same logic is exposed explicitly as `dblocal autostart refresh-unit [--json]`.

**First update from 0.4.4, for a login-started app.** 0.4.4 restarts into the
new binary under the *old* unit body: it spawns the new binary and quits at once.
The new binary has to rewrite and reload the unit before 0.4.4 is gone, and it
normally loses that race, so systemd stops the unit: the new app and the database
servers get SIGTERM (a clean shutdown) and nothing runs until the next login. On
that login the new binary runs, the unit is refreshed, and later quits and
restarts keep the servers. Measured with the released 0.4.4 binary in containers
(systemd 249 and 259): 0.4.4 was gone 14–27 ms after its quit action, the new
binary needed 120–225 ms to rewrite and reload the unit, and when 0.4.4 was kept
alive past that point the new app and the server survived. The in-app "Restart
now" click of 0.4.4 itself was not driven (a release build cannot be pointed at a
test update feed); the proof starts the new binary inside the unit and ends
0.4.4.

### systemd 249 (Ubuntu 22.04)

`ExitType=` was added in systemd **v250**, so 249 has no such key. The fix does
not depend on it: `RemainAfterExit=yes` and `SuccessExitStatus=1` exist on 249 and
keep the unit active across the main process's exit, and the default
`KillMode=control-group` still SIGTERMs the servers on a stop. Verified in a
throwaway `ubuntu:22.04` container running a real systemd 249 user manager with
the release binary and a real Valkey: a quit leaves the server running, and a
stop, logout or session end gives it a clean SIGTERM shutdown. 249 logs
`Unknown key name 'ExitType' in section 'Service', ignoring` and accepts the rest
of the unit; on 249 only the crash case above differs.

### XDG `.desktop` fallback, macOS and Windows

- **XDG `.desktop` (no user systemd):** the desktop environment starts the app as
  an ordinary session process, not inside a service cgroup, so the app's exit does
  not signal anything else. The detached engines already outlive a hand quit. No
  change.
- **macOS LaunchAgent:** launchd **kills the job's process group** when the job's
  main process exits unless the plist sets `AbandonProcessGroup`. The direct
  relaunch after an update sets no process group, so a login-started app's
  relaunch (and any child in its group) would be killed. The plist now sets
  `AbandonProcessGroup=true`. (Engines escape because they call
  `process_group(0)`; the fix keeps the app's own relaunch alive too.) Not run on
  macOS here — see "Not verified".
- **Windows `Run` value:** Windows has no per-login cgroup and does not kill a
  process group when the launcher exits, so the MSI/zip launcher exiting does not
  take the app or its engines down. No change; not run on Windows here.



