#!/usr/bin/env bash
# End-to-end smoke test of a macOS build on an Apple Silicon runner.
#
# Downloads real engine artifacts from the bundled catalog and exercises the
# whole lifecycle: version, install PostgreSQL 18 and MySQL 8.4 for aarch64,
# create, start, query, stop, start again, delete with purge.
#
# Usage: smoke-test.sh <path-to-dblocal>
#
# The DBLocal home is a short throwaway directory under /tmp, so nothing here
# touches a real ~/.dblocal and the socket paths stay well under the macOS
# AF_UNIX limit. Passwords are never printed: `create` writes its URI to a file
# that is masked and then discarded.
#
# Requires: macOS/arm64, network access to the catalog hosts.

set -euo pipefail

bin="${1:?usage: smoke-test.sh <path-to-dblocal>}"
bin="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"
test -x "$bin" || {
  echo "smoke: binary not executable: $bin" >&2
  exit 1
}

# Short, throwaway home. /tmp keeps every engine socket path near the 103-byte
# macOS sun_path limit; the runner's own $RUNNER_TEMP path is much longer.
root="/tmp/dl-smoke-$$"
work="${root}/work"
mkdir -p "$work" "$root/home"
export HOME="${root}/home"
export DBLOCAL_HOME="${root}/dblocal"
# No display exists on the runner; keep any GUI path from blocking.
export DBLOCAL_GUI_HEADLESS=1

cleanup() {
  # Best effort: stop anything still running before removing the tree.
  for name in pg18 my84; do
    "$bin" stop "$name" >/dev/null 2>&1 || true
  done
  rm -rf "$root"
}
trap cleanup EXIT

fail() {
  echo "smoke: FAILED: $*" >&2
  exit 1
}

echo "== dblocal --version"
"$bin" --version

# A temporary unlocked keychain: the runner's session keychain may be locked or
# absent, and the credential store prefers the keychain. DBLocal falls back to
# the file backend when the keychain is unavailable, so this is hygiene, not a
# hard dependency.
setup_keychain() {
  local pass kc
  pass="$(openssl rand -hex 24)"
  echo "::add-mask::${pass}"
  kc="${RUNNER_TEMP:-/tmp}/dblocal-smoke.keychain-db"
  security create-keychain -p "$pass" "$kc" || return 1
  security set-keychain-settings -lut 21600 "$kc" || return 1
  security unlock-keychain -p "$pass" "$kc" || return 1
  security list-keychains -d user -s "$kc" login.keychain-db || return 1
  security default-keychain -s "$kc" || return 1
  return 0
}
if setup_keychain; then
  echo "smoke: temporary keychain ready"
else
  echo "smoke: keychain setup failed; DBLocal will use its file fallback"
fi

# json_field NAME KEY  ->  value of KEY in `dblocal list --json` for NAME
json_field() {
  local name="$1" key="$2"
  "$bin" list --json | python3 -c '
import json, sys
name, key = sys.argv[1], sys.argv[2]
for row in json.load(sys.stdin):
    if row.get("name") == name:
        print(row[key])
        break
' "$name" "$key"
}

# exercise ENGINE VERSION NAME PORT  — full lifecycle for one engine
exercise() {
  local engine="$1" version="$2" name="$3" port="$4"

  echo "== ${engine} ${version}: create"
  # stdout carries a URI with the generated password; keep it out of the log.
  "$bin" create --engine "$engine" --version "$version" --name "$name" --port "$port" \
    >"${work}/${name}.uri" 2>&1 || {
    cat "${work}/${name}.uri" >&2
    fail "create ${engine} ${version}"
  }
  # Mask the whole URI and, separately, the bare password, so the value cannot
  # leak even if some later output prints only the secret.
  while IFS= read -r line; do
    if [ -n "$line" ]; then
      echo "::add-mask::${line}"
    fi
  done <"${work}/${name}.uri"
  password="$(sed -nE 's#^[a-z+]+://[^:]+:([^@]+)@.*#\1#p' "${work}/${name}.uri" | head -1)"
  if [ -n "$password" ]; then
    echo "::add-mask::${password}"
  fi
  unset password
  sed -E 's#(://)[^@]*@#\1***@#' "${work}/${name}.uri"
  rm -f "${work}/${name}.uri"

  [ "$(json_field "$name" status)" = "stopped" ] || fail "${name}: not stopped after create"
  [ "$(json_field "$name" version)" = "$version" ] || fail "${name}: wrong version"

  echo "== ${name}: start"
  "$bin" start "$name" --timeout 180
  [ "$(json_field "$name" status)" = "running" ] || fail "${name}: not running after start"

  echo "== ${name}: run a query (create + list a database)"
  "$bin" db create "$name" smoke_db
  "$bin" db list "$name" --json | grep -q '"smoke_db"' || fail "${name}: smoke_db missing from db list"
  "$bin" db list "$name"

  echo "== ${name}: stop"
  "$bin" stop "$name"
  [ "$(json_field "$name" status)" = "stopped" ] || fail "${name}: not stopped"

  echo "== ${name}: start again"
  "$bin" start "$name" --timeout 180
  [ "$(json_field "$name" status)" = "running" ] || fail "${name}: not running after restart"

  echo "== ${name}: delete with purge"
  "$bin" delete "$name" --yes --purge
  if "$bin" list --json | grep -q "\"${name}\""; then
    fail "${name}: still listed after delete"
  fi
  if [ -d "${DBLOCAL_HOME}/instances/${name}" ]; then
    fail "${name}: data directory survived purge"
  fi
  echo "== ${name}: OK"
}

# Newest catalog rows for aarch64: PostgreSQL 18 -> 18.7.0, MySQL 8.4 -> 8.4.13.
# Explicit ports in 40000-49999 avoid the reserved 5432/3306 and keep the run
# off any port another job on the runner might hold.
exercise postgresql 18.7.0 pg18 45432
exercise mysql 8.4.13 my84 43306

echo "== runtime list"
"$bin" runtime list

echo "smoke: PASSED"
