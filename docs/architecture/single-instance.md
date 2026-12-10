# Single instance per data home

Localith is a GUI app that also has a CLI and a login item, and it can be started
from a desktop menu, a bare `localith`, or the login item. Before this guard a
second GUI launch opened a **second window, tray and background service** for the
same data home: on 1 Dec the owner's laptop ran an old 0.4.3 tray process next to
a new 0.4.4 one, and an in-app update run from the second app restarted only that
copy.

The guard makes **one GUI app per Localith data home**. It lives in
`crates/core/src/single_instance/` (the mechanism) and `crates/gui/src/guard.rs`
(the launch decision).

## Scope is the data home, not the session

The lock and channel are keyed on the **data home** (`DblPaths::root()`, i.e.
`$LOCALITH_HOME` or `~/.localith`), never on a fixed session-wide name or on
`$XDG_RUNTIME_DIR`. Two homes may run two apps side by side, and a throwaway
`HOME` in a test can never reach the owner's real app.

Crucially the lock and channel live **on the home itself** (`<home>/ipc/`), so a
second launch that names the same home differently still reaches the same app:

- another `$XDG_RUNTIME_DIR`,
- `LOCALITH_HOME` with a trailing slash,
- `LOCALITH_HOME` through a symlink,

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
   - **Every Unix:** a **file-system** socket at `<home>/ipc/app.sock`, `0600`
     inside the `0700` `<home>/ipc`, so the OS keeps it to this user. Cleaned only
     while holding the lock (`AppGuard::drop` unlinks it while the lock is held).
   - **Long home:** a data home whose `<home>/ipc/app.sock` does not fit
     `sun_path` (kept under 100 bytes, `SUN_PATH_HEADROOM`) binds and connects
     through `/proc/self/fd/<ipc dir>/app.sock` on Linux, with the ipc directory
     held open so the alias stays short and names the same socket. Where that
     route does not exist (non-Linux, no `/proc`) the app starts without the
     channel and warns.
   - **Windows:** a named pipe `localith-app-<key>` with an owner-only DACL
     (`D:P(A;;GA;;;OW)`); the name is a hash of the canonical home so path
     spelling and letter case do not matter.
   - **Owner record (Windows).** Pipe names are machine-wide and predictable, so
     another local user can create a home's name before the app starts; a second
     launch then talked to their pipe and exited 0 while nothing happened. After
     binding, the lock holder writes its process id to `<home>/ipc/app.pid`
     (cleared when the lock is taken, removed when the guard is released), and a
     client sends nothing unless the pipe's server process
     (`GetNamedPipeServerProcessId`) is that one. A squatted name therefore ends
     in `LTH-8702` for the app and `LTH-8703` for later launches. The squatter
     can still keep the channel from working; it cannot receive a request or
     fake an answer.
   - **Not an abstract socket.** An earlier revision used a Linux
     abstract-namespace socket because its address is short. Abstract sockets
     have **no permissions**: any local user, and a container sharing the network
     namespace, can connect to or bind the same name (it could raise the window,
     trigger autostart, or squat the name so a second launch exits 0 with no
     window). The round-2 review proved this from a second host uid. A file
     socket inside a private directory fixes it.
3. **Bounded I/O without pipe non-blocking mode.** The server accepts on one
   thread and reads each connection on **its own thread** (at most
   `MAX_CONCURRENT_PEERS` = 8; an extra connection is answered `busy`). A silent
   peer holds only its own thread, never the accept loop, and on Unix its read
   also carries `RECEIVE_TIMEOUT` (2 s). The client does the whole connect, send
   and receive on a helper thread while the caller waits `SHOW_REQUEST_TIMEOUT`
   plus `CLIENT_SLACK` (3.5 s), so a blocking connect (a saturated Windows pipe)
   or a frozen owner still returns in time. This replaces the non-blocking poll:
   on Windows in `PIPE_NOWAIT` mode a read with no data yet reports
   `ERROR_NO_DATA`, which Rust maps to `BrokenPipe` and interprocess turns into
   `Ok(0)` **end of stream**, so a poll would drop a request that had not arrived
   yet.
4. **A bad peer or a resource error never stops the listener.** A client that
   connects and closes, or sends junk, is answered `ok` and skipped; the accept
   loop keeps going. If the loop ended, the socket would be dropped and every
   later launch would report `LTH-8703` until the app restarted, so an `accept`
   error ends it only when retrying cannot help. The loop is in
   `single_instance/serve.rs`, and `classify_accept_error` sorts each error:
   - a peer that went away before it was taken (`ECONNABORTED`, `ECONNRESET`,
     `EINTR`, `EAGAIN`, a broken pipe) pauses `ACCEPT_BACKOFF` (50 ms) and says
     nothing;
   - anything else, in particular running out of descriptors (`EMFILE`,
     `ENFILE`), memory or buffers (`ENOMEM`, `ENOBUFS`,
     `ERROR_NO_SYSTEM_RESOURCES`) and errors never seen before, pauses with a
     doubling backoff from `ACCEPT_BACKOFF` up to `ACCEPT_BACKOFF_MAX` (2 s) and
     the loop keeps serving. The first failure of a streak, at most one line
     every 30 s after that, and the recovery are written to stderr and the
     tracing log (the release GUI has no tracing subscriber, so stderr is what
     shows);
   - only an error that says the listening handle is unusable (`EBADF`,
     `EINVAL`, `ENOTSOCK`; `ERROR_INVALID_HANDLE` on Windows) ends the loop. That
     is reported the same way and `ShowListener::serve_forever` returns a
     `ListenerExit`; the GUI keeps it for `AppGuardHandle::listener_state`.

   A peer whose thread cannot be started is answered `busy` before it is dropped,
   like one over the cap. Known limit: unlinking `app.sock` does **not** make
   `accept` fail on Linux (the listening descriptor stays valid), so the loop
   cannot notice a removed socket file; only the guard that owns the file removes
   it, and only while the process exits.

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
  login item stays short-lived and hands the work to the single running app (see
  `docs/architecture/autostart.md` for the systemd unit's `RemainAfterExit=yes`,
  which keeps the servers alive across the app's exit).
- **CLI subcommands, `localith --apply-update` and a headless (`LOCALITH_GUI_HEADLESS`)
  or demo GUI never take the lock**, so `localith list`, `start`, `update apply` and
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
dialog in a `RestartRequired` phase — "Version X is installed. Restart Localith to
use it." with the existing **Restart now** button. There is no remote quit and
the older process is never killed.

**Restart now** then relaunches the **real on-disk path**: after an external
replace, `current_exe()` reports `<path> (deleted)`, so `update::real_exe_path`
strips that marker and the install kind is taken from the injected kind when one
is set, otherwise detected from the real path (`restart_action_for`). The notice
never overrides a live update: while `Downloading`, `Verifying`, `Installing` or
`Ready`, `notice_restart_required` is a no-op, so a running install is not turned
into a premature "Restart now".

## Failure modes

- Lock or channel creation fails → `AppGuard` records a `SingleInstanceError` in
  `warnings()`, the GUI logs it (log and stderr), and the app starts normally.
- Running app does not answer → the second launch prints the typed message
  (`LTH-8703`) and exits non-zero; it never hangs, starts a second app or kills
  anything.
- No polling loop: the listener thread blocks in `accept`; per-peer work runs on
  a short-lived thread; the GUI awaits the flume channel only when a request
  arrives. No idle CPU or RSS change.
- A directory that cannot be made private to this user (a chmod failing, for
  example one owned by someone else) is a degraded start, not ignored: the app
  runs unguarded with a warning rather than exposing a shared channel.

## What does not take part

Builds at or before 0.4.4 have no guard, so two of them can still run. The first
upgrade therefore still needs the existing copies quit once; from this version on
the guard keeps it to one.
