# Single instance per data home

DBLocal is a GUI app that also has a CLI and a login item, and it can be started
from a desktop menu, a bare `dblocal`, or the login item. Before this guard a
second GUI launch opened a **second window, tray and background service** for the
same data home: on 1 Dec the owner's laptop ran an old 0.4.3 tray process next to
a new 0.4.4 one, and an in-app update run from the second app restarted only that
copy.

The guard makes **one GUI app per DBLocal data home**. It lives in
`crates/core/src/single_instance/` (the mechanism) and `crates/gui/src/guard.rs`
(the launch decision).

## Scope is the data home, not the session

The lock and channel are keyed on the **data home** (`DblPaths::root()`, i.e.
`$DBLOCAL_HOME` or `~/.dblocal`), never on a fixed session-wide name or on
`$XDG_RUNTIME_DIR`. Two homes may run two apps side by side, and a throwaway
`HOME` in a test can never reach the owner's real app.

Crucially the lock and channel live **on the home itself** (`<home>/ipc/`), so a
second launch that names the same home differently still reaches the same app:

- another `$XDG_RUNTIME_DIR`,
- `DBLOCAL_HOME` with a trailing slash,
- `DBLOCAL_HOME` through a symlink,

all resolve to the same lock file and the same channel (the channel name is
derived from the **canonical** home path).

## The mechanism (small on purpose)

1. **OS-held exclusive lock.** `std::fs::File::try_lock` (`flock` on Unix,
   `LockFileEx` on Windows) on `<home>/ipc/app.lock`. The kernel releases it on
   exit or crash, so there is no PID file and nothing to clean after `kill -9`.
   A lock the OS/FS cannot take (`TryLockError::Error`) is **not** treated as
   success: the process starts unguarded with a warning and leaves any existing
   socket alone, so two apps never run silently and another app's socket is never
   unlinked without the lock.
2. **One-message local channel.** Only the lock holder binds it. A second launch
   connects and sends one fixed line: `show <version>` (a user launch) or
   `autostart <version>` (a login item). That is the entire protocol
   (`single_instance/protocol.rs`): no other verbs, paths or secrets; bounded
   size (`MAX_MESSAGE_BYTES = 64`) and bounded time. Transport is `interprocess`
   synchronous local sockets (one API on Unix and Windows, no async runtime).
   - **Linux:** an **abstract-namespace** socket keyed on the canonical home
     (`\0dblocal-app-<key>`). Its address is short regardless of the home path
     (no `sun_path` limit), only a process as the same user with the same home
     computes it, and the kernel drops the name on crash — no stale file.
   - **Other Unix:** `<home>/ipc/app.sock`, `0600` in a `0700` directory, cleaned
     only while holding the lock (`AppGuard::drop` unlinks it while the lock is
     held).
   - **Windows:** a named pipe `dblocal-app-<key>` with an owner-only DACL
     (`D:P(A;;GA;;;OW)`); the name is a hash of the canonical home so path
     spelling and letter case do not matter.
3. **Bounded I/O without socket timeouts.** Reads and writes are bounded by a
   non-blocking poll, not `set_recv_timeout`/`flush` — interprocess 2.4 reports
   those as unsupported on Windows named pipes, and `flush()` waits for the
   reader there. A peer that never sends is abandoned after `RECEIVE_TIMEOUT`
   (2 s); a peer that never reads is abandoned after `SEND_TIMEOUT` (0.5 s), so a
   frozen app hangs neither the listener nor the second launch.
4. **A bad peer never stops the listener.** A client that connects and closes, or
   sends junk, is answered and skipped; the serve loop keeps going. Only a
   non-transient `accept` error ends it, and a transient one pauses briefly
   (`ACCEPT_BACKOFF`) so a permanently failing accept does not spin the CPU.

## Launch decisions

`guard::run_guarded(paths, restart, show)` returns one of:

| Decision | When | Exit |
|---|---|---|
| `Primary` | This process took the lock. | Starts the GUI. |
| `HandedOff` | Another app owns the home and answered `show`. | 0 |
| `AlreadyRunning` | An autostart found an owner and its `autostart` request was served. | 0 |
| `Unreachable` | Another app owns the home but did not answer within `SHOW_REQUEST_TIMEOUT` (3 s). | non-zero |

- A normal GUI launch uses `ShowPolicy::Show`: it asks the running app to raise
  its window (opening it if it was closed to the tray) and exits 0.
- A login-item launch (`autostart-run`) uses `ShowPolicy::Autostart`: it starts
  no second app and pops no window, and asks the running app to run the
  flagged-instance pass (`start_flagged_instances`) **without a window**. The
  login item cannot run the pass itself: its systemd unit is `Type=simple` with
  the default `KillMode`, so any child it starts dies when it exits.
- **CLI subcommands, `dblocal --apply-update` and a headless (`DBLOCAL_GUI_HEADLESS`)
  or demo GUI never take the lock**, so `dblocal list`, `start`, `update apply` and
  friends behave exactly as before while the window is open.

## Restart after an in-app update

A relaunch after an update is this app replacing itself. Every restart path in
`crates/core/src/update/install.rs` (`execute_restart`, the MSI helper, the zip
helper) passes the new binary `--restart` (`single_instance::RESTART_ARG`). On
that marker the guard **waits** (`RESTART_WAIT = 10 s`, polling every 50 ms) for
the exiting parent to release the lock, then becomes primary. So a restart is
never zero apps (it does not see the dying parent and quit) and never two. If the
relaunch fails to spawn, the old app stays usable (it keeps its `Ready` phase and
reports the failure with "Restart now" to retry).

Ordering: the parent spawns the child and *then* quits. The child may take the
lock before the parent calls `cx.quit()`; the parent only ever `unlock`s via
process exit, and the child's `try_lock` retries until the exit clears it.

## Version changed underneath

If the binary was updated from outside the app (CLI `update apply`, a package
upgrade, `packaging/install.sh`) while an older app still runs, the next launch
sends `show <new-version>`. When the running app sees a strictly newer peer
version (`policy::newer_version`), it opens its window **and** shows the update
dialog in a `RestartRequired` phase — "Version X is installed. Restart DBLocal to
use it." with the existing **Restart now** button. There is no remote quit and
the older process is never killed.

**Restart now** then relaunches the **real on-disk path**: after an external
replace, `current_exe()` reports `<path> (deleted)`, so `update::real_exe_path`
strips that marker and the install kind is detected from the real path before
spawning (`restart_action_for`). The notice never overrides a live update: while
`Downloading`, `Verifying`, `Installing` or `Ready`, `notice_restart_required` is
a no-op, so a running install is not turned into a premature "Restart now".

## Failure modes

- Lock or channel creation fails → `AppGuard` records a `SingleInstanceError` in
  `warnings()`, the GUI logs it (log and stderr), and the app starts normally.
- Running app does not answer → the second launch prints the typed message
  (`DBL-8703`) and exits non-zero; it never hangs, starts a second app or kills
  anything.
- No polling loop: the listener thread blocks in `accept`; the GUI awaits the
  flume channel only when a request arrives. Idle CPU and RSS are unchanged.

## What does not take part

Builds at or before 0.4.4 have no guard, so two of them can still run. The first
upgrade therefore still needs the existing copies quit once; from this version on
the guard keeps it to one.
