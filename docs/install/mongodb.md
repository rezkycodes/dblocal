# MongoDB on Linux and Windows

Localith runs **MongoDB Community Server** as a native, detached process bound
strictly to loopback. This note records what the engine needs from the host and
why Localith starts it the way it does.

## What you need first

The Linux build is the MongoDB `ubuntu2204` `targeted` tarball, which dynamically
links two libraries:

| Library | Debian / Ubuntu | Fedora / RHEL |
|---|---|---|
| `libcurl.so.4` | `libcurl4` | `libcurl` |
| `libssl.so.3` | `libssl3` | `openssl-libs` |

If either is missing, `localith create` and every start stop with a plain-English
message (`[LTH-4001] MongoDB cannot start because the system library
libcurl.so.4 is missing. ...`) that names the library and the packages, instead
of a raw dynamic-loader error. If `mongod` itself prints a loader error, its
line stays in the instance log; a failed create removes that log, so the line is
printed to standard error. Install the packages and try again:

```sh
# Debian / Ubuntu
sudo apt install libcurl4 libssl3
# Fedora
sudo dnf install libcurl openssl-libs
```

Windows needs nothing extra: the `mongodb-windows-x86_64-<v>.zip` is
self-contained.

## AVX (x86_64 only)

MongoDB's x86_64 binary uses **AVX** instructions and will abort at startup with
an illegal instruction on a CPU without it. Localith checks
`std::is_x86_feature_detected!("avx")` before offering the engine, so on such a
CPU the MongoDB card is greyed with that reason rather than starting and dying.
On aarch64 there is no simple feature gate (the build needs ARMv8.2-A); a start
failure there shows its own message.

## Licence

MongoDB Community Server is licensed under the **Server Side Public License
(SSPL)**. Localith does not redistribute it: it downloads the archive from
`downloads.mongodb.org` on your request and verifies its SHA-256. Review the
SSPL before you deploy MongoDB in a way the licence covers.

## How Localith starts mongod, and why

```
mongod --bind_ip 127.0.0.1 --nounixsocket --port <port> --dbpath <data> \
       --logpath <instance>/logs/mongod.log --logappend --auth \
       --wiredTigerCacheSizeGB 0.25 \
       --setParameter diagnosticDataCollectionEnabled=false
```

(On Windows the `--nounixsocket` flag is omitted: `mongod.exe` rejects it, and
there are no Unix-domain sockets to suppress.)

- `--bind_ip 127.0.0.1` — loopback IPv4 only. After ready, Localith also verifies
  from `/proc/net/tcp{,6}` that the real process opened no non-loopback socket.
- `--nounixsocket` (Unix only) — no stray `/tmp/mongodb-*.sock`.
- `--auth` — authentication is on from the very first start.
- `--wiredTigerCacheSizeGB 0.25` — the smallest cache the server accepts; the
  default is half of RAM, far too much for a laptop.
- `--setParameter diagnosticDataCollectionEnabled=false` — no Full-Time
  Diagnostic Data Capture (FTDC) at idle.
- No `--fork`: Localith supervises the detached process itself.

## The first user

A fresh data directory has no users, and MongoDB accepts the first `createUser`
from loopback without credentials (the "localhost exception"). On create,
Localith starts a temporary mongod with `--auth`, creates the `admin` superuser
(role `root` on `admin`) over that loopback exception, and shuts the temporary
server down with the `shutdown` command, authenticated as that user (the same on
Linux, macOS and Windows). If the temporary server does not exit by itself with
status 0, it is killed and `create` fails with the reason and the end of the
server log; no instance is left behind. The generated password is never put on
the command line or in a message: it is sent only over the loopback socket and is
stored in the OS keychain.

Stopping a running instance: on Linux and macOS `mongod` receives `SIGTERM`. On
Windows, where terminating the process is a hard kill, Localith sends the same
authenticated `shutdown` command. If the stored password cannot be read or is
rejected, or the server does not exit within 20 seconds, the process is
terminated and Localith says the instance was force-stopped; the next start then
recovers from the journal.

## Connection URI

```
mongodb://admin:<percent-encoded password>@127.0.0.1:<port>/?authSource=admin
```

`localith uri <instance>` and the GUI's copy button print this form, and the
`.env` block sets `MONGODB_URL`, `DB_HOST`, `DB_PORT`, `DB_USERNAME` and
`DB_PASSWORD`.

## Databases and users

MongoDB creates a database lazily on its first write, so "create database" also
asks for an initial collection (default `main`) and issues `createCollection`.
Users are created in the `admin` authentication database; a managed user gets
`read` or `readWrite` on the chosen database, and a superuser gets `root` on
`admin`. The `admin`, `local` and `config` databases cannot be dropped from the
UI. Editing `mongod` settings from Localith is not supported in this release;
configure the server through the flags above.

## Going back to an older Localith

Localith v0.4.0 keeps `state.db` at schema 2, but while any MongoDB instance or
any MongoDB runtime exists, the released v0.3.0 fails with
`[LTH-3003] Could not access the local Localith database.` (`list` and `status`
fail when an instance exists, `runtime list` fails when a runtime exists). This
was tested with v0.3.x only. To go back, first run `localith delete <name> --yes`
for every MongoDB instance (its data is archived under `~/.localith/archive/`) and
`localith runtime remove mongodb <version> --yes` for every MongoDB runtime (or
use the app's Runtimes tab), then start the older version.
