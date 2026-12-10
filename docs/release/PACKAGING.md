# Packaging Localith (Phase 2, F-PKG-04)

This document covers the native packages added in Phase 2: `.deb`, `.rpm`, and `.msi`.
It complements [`RELEASING.md`](./RELEASING.md), which covers the full release flow.

## Scope and honesty

- `.deb` and `.rpm` are **built from a prebuilt release binary** via `packaging/deb/build-deb.sh`
  and `packaging/rpm/build-rpm.sh`. They do not compile Localith and do not use `cargo-deb` or
  `cargo-generate-rpm`, so no Rust crate manifest is modified.
- `.msi` is authored as WiX source (`packaging/msi/localith.wxs`) and validated on Linux with
  `xmllint`. The MSI is **not built or run on Linux** in this environment; CI builds it on
  `windows-latest` with WiX. Until the owner tests it on Windows, treat it as unbuilt/unrun.
- No package is installed on this development machine by these scripts. Local verification uses
  metadata/listing tools (`dpkg-deb`, `rpm -qpl`, `rpm2cpio`) and tests.

## Inputs

All package build scripts take a prebuilt binary:

- Linux packages: `LOCALITH_BIN` (default `$HOME/.cache/localith-target-gui/release/localith`)
- Windows MSI: `-LocalithExe path\to\localith.exe` (CI passes the built `localith.exe`)

The binary is the same release artifact produced by the release workflow.

## Runtime dependencies (Linux)

Derived from `readelf -d` DT_NEEDED on the actual release binary:

| DT_NEEDED | Debian/Ubuntu | Fedora/RHEL | Why |
|---|---|---|---|
| `libc.so.6`, `libm.so.6`, `ld-linux-x86-64.so.2` | `libc6 (>= computed GLIBC floor)` | `glibc` | C runtime and dynamic loader |
| `libgcc_s.so.1` | `libgcc-s1` | `libgcc` | GCC unwind/runtime support used by Rust std |
| `libxcb.so.1` | `libxcb1` | `libxcb` | X11/XCB windowing (GPUI Linux backend) |
| `libxkbcommon.so.0` | `libxkbcommon0` | `libxkbcommon` | Keyboard handling |
| `libxkbcommon-x11.so.0` | `libxkbcommon-x11-0` | `libxkbcommon-x11` | X11 keyboard handling |
| `libz.so.1` | `zlib1g` | `zlib` (or `zlib-ng-compat` provides) | Compression used by dependencies |

The libc floor is **computed at package build time** from the real binary (`readelf -V`, maximum
`GLIBC_*` symbol). It is not hardcoded. The build fails if the floor cannot be determined.
`readelf` is used instead of `objdump` because it handles foreign-architecture ELF binaries on
stock x86_64 CI runners. See [`docs/install/linux-packages.md`](../install/linux-packages.md) for
the distro compatibility consequence (Ubuntu 22.04/Debian 12 cannot run a binary built on Ubuntu
24.04 glibc 2.39).

Optional GUI backends loaded via `dlopen` are **Recommends**, not hard Depends: `libvulkan1`,
`libwayland-client0`, `libegl1` (deb) and `vulkan-loader`, `libwayland-client`, `mesa-libEGL`
(rpm). GPUI can fall back to X11/xcb; missing optional backends should not block install on
minimal/headless systems. Vulkan absence is reported with an actionable message (F-SPK-01 AC2).

Fedora/RHEL package names for the dlopen libs were checked on this Fedora machine with
`rpm -q --whatprovides`; Debian names were not checked with `apt` on this machine.

The package must not depend on engine binaries. Engines are downloaded and managed by Localith into
`~/.localith`.

## Install layout

Linux packages install only under `/usr`:

| Path | Purpose |
|---|---|
| `/usr/bin/localith` | CLI/GUI binary |
| `/usr/share/applications/localith.desktop` | Desktop entry |
| `/usr/share/icons/hicolor/scalable/apps/localith.svg` | Icon |
| `/usr/share/doc/localith/copyright` | Debian copyright (deb) |
| `/usr/share/doc/localith/COPYING.gz` | GPL-3.0-only text |
| `/usr/share/doc/localith/LICENSE-RING-AWSLC-NOTES.md.gz` | Third-party licence note |
| `/usr/share/licenses/localith/*` | Licence files (rpm) |

No files are installed outside these paths. Package scripts do not create or delete `~/.localith`.

## Uninstall / user data (F-PKG-04 AC2)

Removing `.deb`/`.rpm`/`.msi` deletes package files only. `~/.localith` (engine runtimes, instance
data, archives, `state.db`) is intentionally kept. The uninstall scripts/message say so:

- deb/rpm postrm/postun: prints a message on remove/purge that `~/.localith` is kept.
- MSI: no custom action deletes `%USERPROFILE%\.localith`; ARP comment documents it.

## Build commands

```sh
# Debian/Ubuntu
LOCALITH_BIN=$HOME/.cache/localith-target-gui/release/localith \
  packaging/deb/build-deb.sh --version 0.1.0 --arch amd64 --output dist/deb

# Fedora/RHEL (requires rpmbuild)
LOCALITH_BIN=$HOME/.cache/localith-target-gui/release/localith \
  packaging/rpm/build-rpm.sh --version 0.1.0 --arch x86_64 --output dist/rpm

# MSI XML validation (Linux)
xmllint --noout packaging/msi/localith.wxs

# MSI build (Windows CI / Windows machine with WiX v3)
# Uses AllowSameVersionUpgrades="yes" so v0.1.0 replaces v0.1.0-pre.x in place
# (both carry numeric ProductVersion 0.1.0) while keeping %USERPROFILE%\.localith
# intact.
pwsh packaging/msi/build-msi.ps1 -Version v0.1.0 -LocalithExe .\localith.exe -OutDir dist\msi
```

## Verification checklist

- `dpkg-deb -I` and `dpkg-deb -c` show expected metadata and only `/usr/...` paths.
- `rpm -qpl`/`rpm2cpio | cpio -t` show only declared paths.
- `rpm -qp --scripts` shows post/postun messages that keep `~/.localith`.
- `lintian` if present; otherwise record as unverified.
- `shellcheck` on all packaging scripts and `packaging/install.sh`.
- No package install on the dev machine.
