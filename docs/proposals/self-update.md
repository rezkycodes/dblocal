# Proposal: In-App Self-Update (Stage 1: Core Engine + CLI)

## 1. Investigation Summary: What Already Exists

Before designing, we audited the existing codebase (`v0.1.3`, commit `04717bd`):

- **`crates/core/src/update/`** already implements a foundational self-update module:
  - `check.rs`: Queries `https://api.github.com/repos/<owner>/<name>/releases?per_page=20` via `UpdateFetcher` (`ReqwestUpdateFetcher`), enforces HTTPS-only with redirect allowlist (`api.github.com`), filters out `draft` and `prerelease` on `ReleaseChannel::Stable`, compares strict semver without downgrade, and sanitizes/bounds release notes.
  - `download.rs`: Downloads `checksums.txt` and the selected asset with `ALLOWED_HOSTS` (`github.com`, `objects.githubusercontent.com`, `github-releases.githubusercontent.com`, `release-assets.githubusercontent.com`), 65 MiB size cap, connect/read timeouts, and `User-Agent: localith/<version>`.
  - `verify.rs`: Parses `checksums.txt` (`<sha256>  <filename>`) and verifies SHA-256 in constant time, deleting the staged file on mismatch.
  - `kind.rs`: Detects `InstallKind` (`AppImage`, `PortableTarball`, `WindowsZip`, `WindowsMsi`, `MacApp`, `DistPackage`, `Homebrew`, `Unknown`) via `$APPIMAGE`/`$APPDIR`, `dpkg-query -S` / `rpm -qf`, and path rules.
  - `install.rs`: Builds an `InstallPlan`, copies staged binary next to target, fsyncs, creates `<exe>.old` backup, atomically renames over target, runs `--version` smoke check, and rolls back on failure.
  - `error.rs`: Defines `UpdateError` with stable `LTH-8001`..`LTH-8011` codes.
- **`crates/core/src/service/mod.rs` & `crates/core/src/instance/update_ops.rs`**:
  - `DblService::check_update(&self) -> ServiceResult<UpdateStatus>`
  - `DblService::apply_update(&self) -> ServiceResult<()>`
  - `ServiceEvent::UpdateChecked { version, can_self_update }`
  - `LocalService` wires `ReqwestUpdateFetcher` and `DownloadInstaller`.
- **`crates/core/src/store/`**:
  - SQLite `settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)` table with `Store::get_setting` and `Store::set_setting` already exists.
- **`crates/core/src/download/`**:
  - `CancellationToken` and `space::check_disk_space` already exist and can be reused directly.
- **`crates/cli/src/commands/update.rs`**:
  - `localith update check [--json]` and `localith update apply [--yes]` already exist.
- **`packaging/install.sh` and `.github/workflows/release.yml`**:
  - Linux tarball (`localith-<tag>-linux-<arch>.tar.gz`) contains `localith`, `share/applications/dev.localith.Localith.desktop`, `share/icons/hicolor/scalable/apps/localith.svg`, and `share/icons/hicolor/{16,24,32,48,64,128,256,512}x{size}/apps/localith.png`. `install.sh` installs `localith` into `~/.local/bin` (or `--prefix`), rewrites `Exec=` and `TryExec=` in the `.desktop` file to the absolute binary path, and installs desktop + icons under `$XDG_DATA_HOME` (default `$HOME/.local/share`).
  - Linux AppImage: `localith-<tag>-linux-<arch>.AppImage`.
  - Linux distro packages: `localith_<ver>_<arch>.deb`, `localith-<ver>-1.<arch>.rpm`, installed under `/usr/bin/localith`.
  - Windows portable zip: `localith-<tag>-windows-x86_64.zip` containing `localith.exe`.
  - Windows MSI: `localith-<ver>-windows-x86_64.msi`, per-user by default (`%LOCALAPPDATA%\Localith\localith.exe`, `UpgradeCode="A3D5E2D1-7B4A-4D7E-9F3A-8C2B1D4E5F60"`, `MajorUpgrade`).
  - Checksums: `checksums.txt` with bare filenames.

### Gaps Found in Existing Implementation

1. **Asset selection ignored `InstallKind`**: `select_platform_asset` picked `AppImage` over `TarGz` on Linux and `Zip` over `Msi` on Windows regardless of how Localith was installed.
2. **`DownloadInstaller` did not extract archives**: It copied the downloaded `.tar.gz` directly over `current_exe` instead of extracting `localith`, desktop entry, and icons.
3. **No release page URL or structured refusal reason** in `AvailableUpdate` / `UpdateStatus` (needed by GUI and package-manager hints).
4. **No update check caching or auto-check setting**: Repeated checks hit GitHub's unauthenticated rate limit (60 req/hr); no 6-hour cache or `update.auto_check` setting.
5. **No progress events, cancellation, disk-space preflight, or concurrent-update lock** during apply.
6. **No pre-swap binary verification**: `smoke_check` ran only after replacing the target binary instead of verifying the extracted candidate before swapping.
7. **Windows MSI (per-user) & Windows Zip apply**: `WindowsMsi` was marked non-updatable even for per-user `%LOCALAPPDATA%\Localith` installs, and `MacApp` was incorrectly marked self-updatable despite macOS being deferred. The `--apply-update` helper mode was planned in `windows_helper_command` but not wired in `crates/cli`.
8. **Verification was not behind a trait seam** for future Ed25519 signature verification over `checksums.txt`.

---

## 2. Architecture & Design Decisions

### 2.1 Check, Caching & Auto-Check Setting

- **Source**: Fixed repository `rezkycodes/localith` over HTTPS (`api.github.com`), `User-Agent: localith/<version>`, no telemetry. Drafts and pre-releases are ignored on `ReleaseChannel::Stable`; strict semver comparison never downgrades.
- **Asset matching by `InstallKind`**:
  - `PortableTarball` -> `.tar.gz`
  - `AppImage` -> `.AppImage`
  - `WindowsZip` -> `.zip`
  - `WindowsMsi` (per-user) -> `.msi`
  - `DistPackage { Dpkg }` -> `.deb` (reported as matching asset name + release page URL; `can_self_update = false`)
  - `DistPackage { Rpm }` -> `.rpm` (reported as matching asset name + release page URL; `can_self_update = false`)
  - `MacApp`, `Homebrew`, `Unknown` -> fallback platform asset for display; `can_self_update = false` with explicit reason.
- **Caching (6 hours)**: Stored in SQLite `settings` table (`update.auto_check`, `update.last_checked_at`, `update.cached_release`).
  - `check_update()` (manual): forces a fresh check and updates the cache.
  - `check_update_if_due()` (startup & periodic every 6 hours):
    - Returns `Ok(None)` if `update.auto_check` is `"false"`.
    - Returns the cached `UpdateStatus` without network if `< 6 hours` old and matching `current_version` + `install_kind` (and emits `ServiceEvent::UpdateChecked`).
    - Otherwise queries GitHub; on `Network` or `RateLimited`, logs at debug/info and returns `Ok(None)` quietly (no error popup).
  - CLI commands never trigger unsolicited background checks. The GUI (Stage 2) invokes `check_update_if_due()` at startup and on a 6-hour timer.

### 2.2 Install-Kind Detection & Behaviour

| Install Kind | Detection | `can_self_update` | Apply Strategy |
|---|---|---|---|
| **Linux per-user tarball** (`PortableTarball`) | Executable named `localith` in a user-writable directory not under system/build prefixes | `true` | Download `.tar.gz`, verify SHA-256, safely extract allowlisted members into fresh private dir on target filesystem, run `--version` smoke check before swap, back up to `localith.old`, atomically rename binary, atomically update `.desktop` (`Exec=`/`TryExec=` rewritten) and hicolor icons under `$XDG_DATA_HOME` / `~/.local/share`, rollback on failure. |
| **Linux AppImage** (`AppImage`) | `$APPIMAGE` file + `$APPDIR` containing `current_exe` | `true` | Download `.AppImage`, verify SHA-256, stage in private dir on target filesystem, `chmod` from target, smoke check `--version` before swap, back up to `<appimage>.old`, atomically rename over `$APPIMAGE`, rollback on failure. |
| **Linux `.deb` / `.rpm`** (`DistPackage`) | `dpkg-query -S` or `rpm -qf` owns `exe_path` | `false` | Never modify, never elevate. Report "managed by the package manager", release page URL (`https://github.com/rezkycodes/localith/releases/tag/<tag>`), and matching `.deb`/`.rpm` asset name. |
| **Windows per-user MSI** (`WindowsMsi`) | Path under `\AppData\Local\Localith\` (writable without elevation) | `true` | Download & verify `.msi` into staging dir. On restart, spawn detached `localith.exe --apply-update --pid <pid> --msi <staged_msi> --relaunch <exe>` which waits for the app to exit, runs `msiexec.exe /i <staged_msi> /passive`, and relaunches `localith.exe`. |
| **Windows per-machine MSI** (`Unknown` / managed) | Path under `\Program Files\` or `\Program Files (x86)\` | `false` | Never elevate (no UAC). Report that per-machine installs require running the MSI installer manually, with release URL and `.msi` asset name. |
| **Windows portable zip** (`WindowsZip`) | Other writable Windows paths (not dev build) | `true` | Download & verify `.zip`, safely extract `localith.exe` into fresh private dir, smoke check `--version`, rename running `localith.exe` -> `localith.exe.old` and rename new `localith.exe` into place (or fall back to `--apply-update` helper after exit if locked). |
| **macOS** (`MacApp`) | Inside `*.app` bundle on macOS | `false` | Deferred; report that macOS self-update is not supported yet and link to the release page. |
| **Dev builds / Homebrew / Unknown / read-only** | `target/debug`, `target/release`, `localith-target*`, `.cargo/bin`, `/usr/`, `/opt/`, `/nix/store/`, `/snap/`, `/app/`, Homebrew, read-only dir | `false` | Refuse with clear reason explaining why self-update is unavailable. |

### 2.3 Running Database Instances, Restart & Process Overlap

- Engine processes (PostgreSQL, MySQL, MariaDB, Valkey) are spawned **detached** via `crates/core/src/process/spawn.rs` (`setsid` on Unix, `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS` on Windows).
- Replacing the `localith` binary on disk and exiting/restarting Localith **never signals, stops, or touches any running database server** or `~/.localith/instances/*` data.
- **Single-instance / restart overlap audit**: There is no single-instance lock or IPC handoff in `crates/cli/src/main.rs`, `crates/cli/src/cli.rs`, `crates/gui/src/lib.rs`, or `crates/gui/src/app/bootstrap.rs`. SQLite runs in WAL mode with `STORE_BUSY_TIMEOUT_MS = 5000` (`crates/core/src/store/api.rs:139-143`, `crates/core/src/store/migrations.rs:21-28`), Linux `ksni` registers a per-PID D-Bus tray name (`crates/gui/src/tray/linux.rs`), and `request_app_quit` tears down the tray before `cx.quit()` (`crates/gui/src/app/bootstrap.rs:46-58`). A newly spawned updated process therefore starts cleanly while the old process finishes exiting.
- **Windows post-exit helper**: Copies the current `localith.exe` into `<staging>/run-.../localith-updater.exe` so it never executes from the installed target being replaced. Holds `UpdateLock` while running. If the parent PID does not exit within 60s, the helper aborts without touching files and persists the error to `last-error.txt`. For MSI, exit `0` and `3010` (reboot required) are treated as success; for zip swap, writes to a sibling temp file, backs up `<exe>.old`, and atomically renames so rollback always restores the untouched original bytes. On any failure the helper persists the error to `last-error.txt` and relaunches the previous app. Pending staging dirs are marked `pending` (protected from startup cleanup for 24h) and marked `completed` when the helper finishes so the next startup reclaims them immediately.
- **Linux desktop/icon sync**: Runs after binary swap as non-fatal (logging a warning on error so a completed binary swap is never reported as failed). Rewrites an existing `dev.localith.Localith.desktop` only if its `Exec=` already points at this binary, and creates one only at the default `install.sh` location (`~/.local/bin/localith`), preventing a second portable copy from hijacking the menu entry.

### 2.4 Security, Locking & Release Signing (Ed25519)

- **HTTPS-only & allowlisted hosts**: Only `api.github.com` for release metadata and `github.com`, `objects.githubusercontent.com`, `github-releases.githubusercontent.com`, `release-assets.githubusercontent.com` for assets and redirects (max 5 redirects).
- **Version-bound asset selection**: `select_platform_asset` requires the release's exact version on token boundaries in the asset filename (including `.msi`, which has no pre-install `--version` smoke check), refusing older signed `checksums.txt` + older assets re-uploaded under a newer tag.
- **Test overrides compiled out in release**: Any loopback/base-URL override is gated behind `#[cfg(any(test, debug_assertions))]`, and the unsigned `Sha256ReleaseVerifier` / `download_update` helpers are `#[cfg(test)]` only so no production caller can skip signature verification.
- **Ed25519 release signing (`Ed25519ReleaseVerifier`)**:
  - Uses `ring` (`ring 0.17.14`, already in `Cargo.lock`, license `Apache-2.0 AND ISC`).
  - **Single source of truth**: `packaging/release-signing/public-keys.txt` is read both by `.github/workflows/release.yml` and by `crates/core/src/update/verify.rs` (via `include_str!`). Malformed lines fail tests and verification rather than being silently skipped.
  - CI (`.github/workflows/release.yml`, tag builds only; `release-dry/**` unchanged) signs `release/checksums.txt` -> `release/checksums.txt.sig` (raw 64-byte Ed25519 signature) with OpenSSL from GitHub Actions secret `RELEASE_SIGNING_KEY` (written only to a `0600` temp file, never logged, deleted on exit) and verifies it against `packaging/release-signing/public-keys.txt` before publishing.
  - `Ed25519ReleaseVerifier::verify_manifest` verifies `checksums.txt.sig` over `checksums.txt` **before** parsing any SHA-256 digest. It fails closed on missing, malformed, or invalid signatures and when no public key is committed (release builds refuse self-update until a real public key is committed).
  - Key generation, encrypted backup & rotation: the owner runs `bash packaging/release-signing/generate-key.sh --backup /path/outside/repo/localith-signing.enc.pem`, which creates a passphrase-encrypted PKCS#8 (AES-256) offline backup (mode `0600`, interactive OpenSSL prompt, verified via `-pubout` without a second plaintext exposure, refusing overwrites and git work trees), uploads the private key to `RELEASE_SIGNING_KEY` over stdin without printing it, and prints only the 64-char lowercase hex public key to paste into `packaging/release-signing/public-keys.txt`.
- **Safe archive extraction**: Strict entry allowlist for Linux `.tar.gz` and Windows `.zip`. Rejects `..`, absolute paths, symlinks, hard links, special files, unexpected entries, and oversized extractions.
- **Exclusive OS advisory lock**: `UpdateLock` (`crates/core/src/update/lock.rs`) uses `std::fs::File::try_lock()` (`flock` on Unix, `LockFileEx` on Windows), which is automatically released by the OS kernel on exit/crash and immune to empty/garbled lock files or PID reuse.
- **Disk space preflight**: Reuses `crate::download::space::check_disk_space` (`asset_size * 3`) before downloading.
- **Partial download cleanup**: Every failed or cancelled attempt removes its private staging directory.

### 2.5 GUI-Facing API (for Stage 2)

- **Types** (`localith_core::service` & `localith_core::update`):
  - `UpdateStatus`: `current`, `available: Option<AvailableUpdateView>`, `install_kind`, `package_manager_hint: Option<String>`, `cannot_update_reason: Option<String>`.
  - `AvailableUpdateView`: `version`, `tag`, `release_notes`, `release_url`, `asset_name`, `size_bytes`, `can_self_update`.
  - `UpdateProgress`: `Downloading { received_bytes, total_bytes }`, `Verifying`, `Installing`, `ReadyToRestart { version, restart_target }`, `Cancelled`, `Failed { code, message }`.
  - `ServiceEvent::UpdateProgress { id: OperationId, progress: UpdateProgress }`.
- **Methods on `DblService`**:
  - `check_update(&self) -> ServiceResult<UpdateStatus>` (manual, bypasses cache)
  - `check_update_if_due(&self) -> ServiceResult<Option<UpdateStatus>>` (startup/6h periodic, quiet on offline/rate-limit)
  - `auto_update_check_enabled(&self) -> Result<bool>`
  - `set_auto_update_check(&self, enabled: bool) -> Result<()>`
  - `start_update(&self) -> ServiceResult<OperationId>` (async, emits `ServiceEvent::UpdateProgress` and `ServiceEvent::OperationFinished`, cancellable via `cancel_operation(&op_id)`)
  - `apply_update(&self) -> ServiceResult<()>` (synchronous wrapper for compatibility)
  - `restart_for_update(&self) -> ServiceResult<()>` (spawns updated binary / Windows helper detached so GUI can exit cleanly)
