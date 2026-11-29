#!/usr/bin/env bash
# Short liveness probe: assemble the minimal .app bundle and launch it for a few
# seconds, then report whether the process survived.
#
# What this PROVES:
#   - the binary is accepted and executed by the OS on this runner,
#   - the process does not exit immediately (no missing dylib, no dyld failure),
#   - the first lines of its stdout/stderr, captured.
# What this does NOT prove:
#   - that a window is drawn. A CI runner has no logged-in GUI session, so the
#     GUI entry point may take its documented "no display" path and return Ok
#     without opening a window. This probe therefore cannot confirm Metal
#     rendering, the window, the tray, or Keychain UI.
#
# Usage: app-launch-check.sh <path-to-dblocal>
# Informational only; the workflow step is continue-on-error.

set -uo pipefail

bin="${1:?usage: app-launch-check.sh <path-to-dblocal>}"
bin="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"

work="$(mktemp -d "${RUNNER_TEMP:-/tmp}/dblocal-appcheck.XXXXXX")"
app="${work}/DBLocal.app"
log="${work}/launch.log"
pid=""

# Invoked indirectly through `trap`.
# shellcheck disable=SC2329
cleanup() {
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT
echo "== assemble minimal .app"
mkdir -p "${app}/Contents/MacOS"
cp "$bin" "${app}/Contents/MacOS/dblocal"
chmod +x "${app}/Contents/MacOS/dblocal"
cat >"${app}/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>DBLocal</string>
  <key>CFBundleIdentifier</key><string>dev.dblocal.app</string>
  <key>CFBundleExecutable</key><string>dblocal</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict>
</plist>
PLIST

# The bundle must open like a user would open it, so it has to be signed the
# same way the .dmg step signs it (ad-hoc, whole bundle).
codesign --force --deep --sign - "$app" >/dev/null 2>&1 || {
  echo "app-launch: ad-hoc codesign failed; continuing anyway"
}

echo "== launch for a few seconds"
# A separate, short-lived HOME keeps the probe away from anything else.
export HOME="${work}/home"
mkdir -p "$HOME"
export DBLOCAL_HOME="${work}/dblocal"

"${app}/Contents/MacOS/dblocal" >"$log" 2>&1 &
pid=$!
sleep 5

if kill -0 "$pid" 2>/dev/null; then
  echo "app-launch: process SURVIVED 5s (pid ${pid})"
  survived=0
else
  wait "$pid"
  code=$?
  echo "app-launch: process exited within 5s (code ${code})"
  survived=1
fi

echo "== output (first 40 lines)"
head -40 "$log" || true

if [ "$survived" -eq 0 ]; then
  kill -TERM "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
fi

echo "app-launch: informational probe complete (see the header for what it does and does not prove)"
exit 0
