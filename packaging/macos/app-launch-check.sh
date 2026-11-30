#!/usr/bin/env bash
# Short liveness probe: assemble the minimal .app bundle, launch it for about
# 30 seconds, then report whether the process survived and whether the startup
# catalog refresh wrote $DBLOCAL_HOME/cache/catalog.json.
#
# What this PROVES:
#   - the binary is accepted and executed by the OS on this runner,
#   - the process does not exit immediately (no missing dylib, no dyld failure),
#   - the first lines of its stdout/stderr, captured,
#   - if catalog.json appears: a fresh install fetched the online catalog.
# What this does NOT prove:
#   - that a window is drawn. A CI runner has no logged-in GUI session, so the
#     GUI entry point may take its documented "no display" path and return Ok
#     without opening a window. This probe therefore cannot confirm Metal
#     rendering, the window, the tray, or Keychain UI.
#   - if catalog.json does not appear: nothing either way. The runner may not
#     reach the GUI startup path, or the network request may have failed.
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

probe_seconds=30

echo "== launch for ${probe_seconds}s"
# A separate, short-lived HOME keeps the probe away from anything else.
export HOME="${work}/home"
mkdir -p "$HOME"
export DBLOCAL_HOME="${work}/dblocal"
catalog="${DBLOCAL_HOME}/cache/catalog.json"
catalog_after=""

"${app}/Contents/MacOS/dblocal" >"$log" 2>&1 &
pid=$!
for ((second = 1; second <= probe_seconds; second++)); do
  sleep 1
  if [ -z "$catalog_after" ] && [ -f "$catalog" ]; then
    catalog_after="$second"
  fi
  kill -0 "$pid" 2>/dev/null || break
done

if kill -0 "$pid" 2>/dev/null; then
  echo "app-launch: process SURVIVED ${probe_seconds}s (pid ${pid})"
  survived=0
else
  wait "$pid"
  code=$?
  echo "app-launch: process exited within ${second}s (code ${code})"
  survived=1
fi

echo "== catalog refresh"
if [ -f "$catalog" ]; then
  echo "app-launch: cache/catalog.json WRITTEN (seen after ${catalog_after:-?}s, $(wc -c <"$catalog" | tr -d ' ') bytes)"
else
  echo "app-launch: cache/catalog.json NOT written; this runner did not show the startup refresh"
fi
echo "== files created under DBLOCAL_HOME (names only)"
(cd "$DBLOCAL_HOME" 2>/dev/null && find . -maxdepth 2 | sort) || echo "(DBLOCAL_HOME was not created)"

echo "== output (first 40 lines)"
head -40 "$log" || true

if [ "$survived" -eq 0 ]; then
  kill -TERM "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
fi

echo "app-launch: informational probe complete (see the header for what it does and does not prove)"
exit 0
