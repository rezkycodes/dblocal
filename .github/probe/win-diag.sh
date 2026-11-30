#!/usr/bin/env bash
# v0.4.4 Windows diagnostic: why does `create` hang at "initializing"?
# Runs create for one version in the background, snapshots the instance tree,
# any mongod.exe, and the bootstrap stderr/stdout while it is stuck, then kills
# it. Prints everything so the job log shows the cause. Windows runner + bash.
set -uo pipefail

BIN="${1:-$PWD/target/x86_64-pc-windows-msvc/release/dblocal.exe}"
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
BINW="$(cygpath -w "$BIN")"
W="$(mktemp -d)"; WW="$(cygpath -w "$W")"
export HOME="$W" USERPROFILE="$WW" LOCALAPPDATA="$WW\\AppData\\Local" DBLOCAL_HOME="$WW\\.dblocal"
echo "== home: $W ($WW)"
"$BINW" --version

V="${2:-9.0.8}"; N="diag-${V//./-}"; PORT=47165
inst="$W/.dblocal/instances/$N"

echo "== create $V in background"
"$BINW" create --engine mongodb --version "$V" --name "$N" --port "$PORT" >"$W/create.out" 2>"$W/create.err" &
CPID=$!

probe() { # <label>
  echo "---- $1 ----"
  echo "-- create.err tail"; sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g' "$W/create.err" 2>/dev/null | tail -8
  echo "-- mongod.exe processes:"; powershell -NoProfile -Command "Get-CimInstance Win32_Process | Where-Object { \$_.Name -like 'mongod*' } | Select-Object ProcessId,Name,CommandLine | Format-List" 2>&1 | sed 's/\\n/\n/g' | head -30
  echo "-- instance tree:"; find "$inst" -maxdepth 3 2>/dev/null | sed "s#$W#<W>#" | head -40
  for f in "$inst"/logs/*; do [ -f "$f" ] && { echo "-- $(basename "$f") tail"; tail -12 "$f" | sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g'; }; done
  echo "-- run dir:"; ls -la "$inst/run" 2>/dev/null
  echo "-- dblocal status:"; "$BINW" status "$N" 2>&1 | sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g' | head -12
}

sleep 45;  probe "T+45s"
sleep 45;  probe "T+90s"
sleep 45;  probe "T+135s"

echo "== start the created instance and capture why it fails"
"$BINW" start "$N" >"$W/start.out" 2>"$W/start.err"
echo "start rc=$?"
echo "-- start.err"; sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g' "$W/start.err" | tail -20
echo "-- start.out"; sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g' "$W/start.out" | tail -10
for f in "$inst"/logs/*; do [ -f "$f" ] && { echo "-- $(basename "$f") tail"; tail -25 "$f" | sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g'; }; done
echo "-- data dir files:"; ls -la "$inst/data" 2>/dev/null | head

echo "== killing create $CPID"
kill "$CPID" 2>/dev/null || true
sleep 3
echo "== mongod left:"; powershell -NoProfile -Command "(Get-CimInstance Win32_Process | Where-Object { \$_.Name -like 'mongod*' }).Count" 2>&1 | tr -d '\r'
"$BINW" delete "$N" --yes --purge >/dev/null 2>&1 || true
echo "== done"
