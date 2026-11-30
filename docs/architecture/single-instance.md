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

The lock and socket are keyed on the **data home** (`DblPaths::root()`, i.e.
`$DBLOCAL_HOME` or `~/.dblocal`), never on a fixed session-wide name. Two homes
may run two apps side by side, and a throwaway `HOME` in a test can never reach
the owner's real app. The home is hashed into a short filename-safe
`home_key`, so neither the lock path nor a Windows pipe name contains the raw
path.

## The mechanism (small on purpose)

1. **OS-held exclusive lock.** `std::fs::File::try_lock` (`flock` on Unix,
   `LockFileEx` on Windows) on `app.lock` in a per-home runtime directory. The
   kernel releases it on exit or crash, so there is no PID file and nothing to
   clean after `kill -9`.
2. **One-message local socket.** Only the lock holder binds `app.sock`
   (`interprocess` synchronous local socket: a Unix-domain socket on Unix, a
   named pipe on Windows, one API, no async runtime). A second launch connects
   and sends exactly `show <version>\n`. That is the entire protocol
   (`single_instance/protocol.rs`): no commands, paths or secrets; bounded size
   (`MAX_MESSAGE_BYTES = 64`) and bounded time.
3. **Runtime directory.** `$XDG_RUNTIME_DIR/dblocal-<key>` when it exists and is
   a private directory, else `<data_home>/ipc`. It is created `0700`; the Unix
   socket is `0600`. On Windows the pipe carries a DACL that grants the owner
   only, and the name is derived from the home key.
4. **Leftover socket.** A socket file left by a crash is removed only **while
   holding the lock** (`AppGuard::drop` also unlinks it while the lock is held),
   so a process without the lock never deletes another app's socket.

`sun_path` is short (108 bytes on Linux, 104 on the BSDs); a home path too long
for it makes the socket fail to bind. The app then logs a warning and **starts
normally** rather than locking the user out (`policy::sun_path_fits`).

## Launch decisions

`guard::run_guarded(paths, restart, show)` returns one of:

| Decision | When | Exit |
|---|---|---|
| `Primary` | This process took the lock. | Starts the GUI. |
| `HandedOff` | Another app owns the home and answered `show`. | 0 |
| `AlreadyRunning` | Autostart found an owner and, per `ShowPolicy::Quiet`, did **not** ask to show. | 0 |
| `Unreachable` | Another app owns the home but did not answer within `SHOW_REQUEST_TIMEOUT` (3 s). | non-zero |

- A normal GUI launch uses `ShowPolicy::Show`: it asks the running app to raise
  its window (opening it if it was closed to the tray) and exits 0.
- A login-item launch (`autostart-run`) uses `ShowPolicy::Quiet`: it starts no
  second app, pops no window, and exits 0. Flagged instances already belong to
  the running app.
- **CLI subcommands, `dblocal --apply-update` and a headless (`DBLOCAL_GUI_HEADLESS`)
  or demo GUI never take the lock**, so `dblocal list`, `start`, `update apply` and
  friends behave exactly as before while the window is open.

## Restart after an in-app update

A relaunch after an update is this app replacing itself. Every restart path in
`crates/core/src/update/install.rs` (`execute_restart`, the MSI helper, the zip
helper) passes the new binary `--restart` (`single_instance::RESTART_ARG`). On
that marker the guard **waits** (`RestartTakeover`, up to `RESTART_WAIT = 10 s`,
polling every 50 ms) for the exiting parent to release the lock, then becomes
primary. So a restart is never zero apps (it does not see the dying parent and
quit) and never two. If the relaunch fails to spawn, the old app stays usable
(it keeps its `Ready` phase and reports the failure with "Restart now" to retry).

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

## Failure modes

- Lock or socket creation fails → `AppGuard` records a `SingleInstanceError` in
  `warnings()`, the GUI logs it, and the app starts normally.
- Running app does not answer → the second launch prints the typed message
  (`DBL-8703`) and exits non-zero; it never hangs, starts a second app or kills
  anything.
- No polling loop: the listener thread blocks in `accept`; the GUI awaits the
  flume channel only when a request arrives. Idle CPU and RSS are unchanged.

## What does not take part

Builds at or before 0.4.4 have no guard, so two of them can still run. The first
upgrade therefore still needs the existing copies quit once; from this version on
the guard keeps it to one.
