#!/usr/bin/env bash
# v0.4.4 Windows probe for MongoDB: create/stop/kill/status/drop/delete on a real
# mongod.exe. Runs on a windows-latest runner under `bash`. Every check prints
# PASS/FAIL and any FAIL fails the job. Passwords and connection URIs are never
# printed (the repository is public): the `uri` command's output is captured
# into shell variables and only fed to the probe, never echoed.
set -uo pipefail

BIN="${1:-$PWD/target/x86_64-pc-windows-msvc/release/dblocal.exe}"
if [ ! -f "$BIN" ]; then echo "missing dblocal.exe: $BIN"; exit 2; fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
BINW="$(cygpath -w "$BIN")"
# A native dblocal.exe won't understand MSYS /tmp paths, so the throwaway home is
# passed to it as a Windows path; the shell keeps its own MSYS view of the same
# directory.
W="$(mktemp -d)"
WW="$(cygpath -w "$W")"
export HOME="$W" USERPROFILE="$WW" LOCALAPPDATA="$WW\\AppData\\Local"
export DBLOCAL_HOME="$WW\\.dblocal"
echo "== probe home: $W ($WW)"
"$BINW" --version

FAILS=0
check() { local label="$1" rc="$2"; if [ "$rc" -eq 0 ]; then echo "PASS $label"; else echo "FAIL $label (rc=$rc)"; FAILS=$((FAILS+1)); fi; }
# run <label> <argv...>: runs the binary, shows its output with passwords masked.
mask() { sed -E 's#(://[^:/@]*:)[^@]*@#\1***@#g; s#([Pp]assword[^:=]*[:=] *)[^ ]+#\1***#g'; }
run() { local label="$1"; shift; "$BINW" "$@" >"$W/out.txt" 2>"$W/err.txt"; local rc=$?; mask <"$W/out.txt" | tail -3; mask <"$W/err.txt" | tail -3; check "$label" "$rc"; }
db() { "$BINW" "$@"; }

# mongod is launched with the instance data directory on its command line; find
# the PID whose command line contains the *Windows* form of that path (the MSYS
# path never appears in Win32_Process.CommandLine). Never a name-based kill.
server_pid() { # <windows-data-path>
  powershell -NoProfile -Command \
    "Get-CimInstance Win32_Process | Where-Object { \$_.CommandLine -like '*$1*' -and \$_.Name -like 'mongod*' } | Select-Object -ExpandProperty ProcessId" \
    2>/dev/null | tr -d '\r' | head -1
}
count_procs() { # <windows-substring>
  powershell -NoProfile -Command \
    "@(Get-CimInstance Win32_Process | Where-Object { \$_.CommandLine -like '*$1*' -and \$_.Name -like 'mongod*' }).Count" \
    2>/dev/null | tr -d '\r'
}
lock_bytes() { stat -c %s "$1" 2>/dev/null || echo "missing"; }
log_count() { grep -cF -- "$2" "$1" 2>/dev/null || true; }

PORT=47160
for V in 9.0.8 8.0.38 7.0.48; do
  N="win-$V"; N="${N//./-}"; PORT=$((PORT + 1))
  inst="$W/.dblocal/instances/$N"
  echo; echo "--- [$V] $N port $PORT"

  # create: must succeed; record duration; the bootstrap log must show a clean
  # shutdown and the lock must be empty. A hard per-create timeout turns a hang
  # into a visible FAIL instead of a stuck job.
  echo "   create start $(date -u +%H:%M:%S)"
  t0=$(date +%s%N)
  timeout 900 "$BINW" create --engine mongodb --version "$V" --name "$N" --port "$PORT" >"$W/create-$N.txt" 2>"$W/create-$N.err"
  rc=$?
  dur=$(( ($(date +%s%N) - t0) / 1000000 ))
  echo "   create done $(date -u +%H:%M:%S) rc=$rc (${dur} ms)"
  echo "   -- stdout --"; mask <"$W/create-$N.txt" | tail -8
  echo "   -- stderr --"; mask <"$W/create-$N.err" | tail -8
  check "[$V] create exit 0 (${dur} ms)" "$rc"
  if [ -f "$inst/logs/mongod.log" ]; then
    clean=$(log_count "$inst/logs/mongod.log" 'mongod shutdown complete')
    echo "   bootstrap: clean shutdown lines=$clean | lock bytes=$(lock_bytes "$inst/data/mongod.lock")"
    check "[$V] bootstrap clean shutdown" "$([ "${clean:-0}" -ge 1 ] && echo 0 || echo 1)"
    check "[$V] mongod.lock empty after create" "$([ "$(lock_bytes "$inst/data/mongod.lock")" = 0 ] && echo 0 || echo 1)"
  else
    echo "   no mongod.log at $inst/logs/mongod.log"; FAILS=$((FAILS+1))
  fi

  # first start must not recover an unclean shutdown.
  run "[$V] start" start "$N"
  unclean=$(log_count "$inst/logs/mongod.log" 'Detected unclean shutdown')
  echo "   'Detected unclean shutdown' after first start: $unclean"
  check "[$V] first start recovers nothing" "$([ "${unclean:-0}" = 0 ] && echo 0 || echo 1)"

  # the printed URI authenticates (captured, never echoed).
  URI="$("$BINW" uri "$N" 2>/dev/null | grep -m1 -oE 'mongodb://[^ ]+')"
  MONGO_URI="$URI" python3 -c 'import os,sys
from urllib.parse import urlsplit, unquote
import socket
u=urlsplit(os.environ["MONGO_URI"]); s=socket.create_connection(("127.0.0.1",u.port),10); s.close()' 2>/dev/null
  # A tiny OP_MSG ping as the server would answer an authenticated hello; using
  # the CLI itself is not enough to prove the password, so reuse listdb-style login.
  MONGO_URI="$URI" python3 - <<'PY'
import base64, hashlib, hmac, os, socket, struct, sys
from urllib.parse import unquote, urlsplit
def enc(d):
    o=b""
    for k,v in d.items():
        n=k.encode()+b"\0"
        if isinstance(v,bool): o+=b"\x08"+n+bytes([v])
        elif isinstance(v,int): o+=b"\x10"+n+struct.pack("<i",v)
        elif isinstance(v,str): r=v.encode()+b"\0"; o+=b"\x02"+n+struct.pack("<i",len(r))+r
        elif isinstance(v,bytes): o+=b"\x05"+n+struct.pack("<i",len(v))+b"\0"+v
    return struct.pack("<i",len(o)+5)+o+b"\0"
def rd(s,n):
    b=b""
    while len(b)<n:
        c=s.recv(n-len(b))
        if not c: raise ConnectionError
        b+=c
    return b
def dec(b,pos=0):
    end=pos+struct.unpack_from("<i",b,pos)[0]; pos+=4; d={}
    while pos<end-1:
        t=b[pos]; z=b.index(b"\0",pos+1); k=b[pos+1:z].decode(); pos=z+1
        if t==0x01: v=struct.unpack_from("<d",b,pos)[0]; pos+=8
        elif t==0x02: n=struct.unpack_from("<i",b,pos)[0]; v=b[pos+4:pos+3+n].decode(); pos+=4+n
        elif t in (0x03,0x04): v=dec(b,pos); pos+=struct.unpack_from("<i",b,pos)[0]
        elif t==0x05: n=struct.unpack_from("<i",b,pos)[0]; v=b[pos+5:pos+5+n]; pos+=5+n
        elif t==0x07: v=None; pos+=12
        elif t==0x08: v=bool(b[pos]); pos+=1
        elif t==0x0A: v=None
        elif t==0x10: v=struct.unpack_from("<i",b,pos)[0]; pos+=4
        elif t in (0x09,0x11,0x12): v=struct.unpack_from("<q",b,pos)[0]; pos+=8
        else: raise ValueError(hex(t))
        d[k]=v
    return d
def cmd(s,body):
    p=enc(body); s.sendall(struct.pack("<iiiiIB",21+len(p),1,0,2013,0,0)+p)
    ln=struct.unpack("<i",rd(s,4))[0]; r=dec(rd(s,ln-4),17)
    if r.get("ok")!=1: raise RuntimeError(r.get("errmsg"))
    return r
u=urlsplit(os.environ["MONGO_URI"]); user=unquote(u.username); pw=unquote(u.password)
s=socket.create_connection(("127.0.0.1",u.port),10)
non=base64.b64encode(os.urandom(18)).decode(); bare=f"n={user},r={non}"
st=cmd(s,{"saslStart":1,"mechanism":"SCRAM-SHA-256","payload":("n,,"+bare).encode(),"$db":"admin"})
sf=st["payload"].decode(); at=dict(x.split("=",1) for x in sf.split(","))
salted=hashlib.pbkdf2_hmac("sha256",pw.encode(),base64.b64decode(at["s"]),int(at["i"]))
ck=hmac.digest(salted,b"Client Key","sha256"); fin=f"c=biws,r={at['r']}"
sig=hmac.digest(hashlib.sha256(ck).digest(),f"{bare},{sf},{fin}".encode(),"sha256")
proof=base64.b64encode(bytes(a^b for a,b in zip(ck,sig))).decode()
cmd(s,{"saslContinue":1,"conversationId":st["conversationId"],"payload":f"{fin},p={proof}".encode(),"$db":"admin"})
print("authenticated")
PY
  check "[$V] URI authenticates" "$?"
  unset URI

  # stop: must log a clean shutdown and leave the lock empty.
  : >"$inst/logs/mongod.log" 2>/dev/null || true
  run "[$V] stop" stop "$N"
  clean=$(log_count "$inst/logs/mongod.log" 'mongod shutdown complete')
  forced=$(grep -cF 'force-stopped' "$W/err.txt" 2>/dev/null || true)
  echo "   stop: clean shutdown lines=$clean | lock bytes=$(lock_bytes "$inst/data/mongod.lock") | forced-reported=$forced"
  check "[$V] stop clean via shutdown command" "$([ "${clean:-0}" -ge 1 ] && echo 0 || echo 1)"
  check "[$V] stop left the lock empty" "$([ "$(lock_bytes "$inst/data/mongod.lock")" = 0 ] && echo 0 || echo 1)"
  check "[$V] stop was not a forced kill" "$([ "${forced:-0}" = 0 ] && echo 0 || echo 1)"

  # next start recovers nothing.
  : >"$inst/logs/mongod.log" 2>/dev/null || true
  run "[$V] start after stop" start "$N"
  unclean=$(log_count "$inst/logs/mongod.log" 'Detected unclean shutdown')
  check "[$V] start after stop recovers nothing" "$([ "${unclean:-0}" = 0 ] && echo 0 || echo 1)"

  # kill -9 equivalent (taskkill /F on the exact PID), then status and start.
  run "[$V] db create before drop" db create "$N" appdb
  instw="$(cygpath -w "$inst/data")"
  pid=$(server_pid "$instw")
  if [ -n "$pid" ] && [ "$pid" != "0" ]; then
    echo "   taskkill /F $pid"
    taskkill //F //PID "$pid" >/dev/null 2>&1
    sleep 2
    st="$("$BINW" status "$N" 2>&1)"; echo "   status after kill: $st"
    check "[$V] status reflects the kill" "$(printf '%s' "$st" | grep -qiE 'failed|stopped' && echo 0 || echo 1)"
    run "[$V] start after kill" start "$N"
    # dropping a missing database must fail.
    "$BINW" db drop "$N" nothere --yes >"$W/drop.txt" 2>&1; drc=$?
    mask <"$W/drop.txt" | tail -2
    check "[$V] drop of a missing database fails" "$([ "$drc" -ne 0 ] && echo 0 || echo 1)"
  else
    echo "   no server pid found for $N"; FAILS=$((FAILS+1))
  fi

  run "[$V] stop before delete" stop "$N"
  run "[$V] delete --purge" delete "$N" --yes --purge
  left=$(count_procs "$instw")
  echo "   processes left for $N: ${left:-?}"
  check "[$V] delete left no process" "$([ "${left:-1}" = 0 ] && echo 0 || echo 1)"
done

echo; echo "FAILS=$FAILS"; echo "== left processes in probe home: $(powershell -NoProfile -Command "(Get-CimInstance Win32_Process | Where-Object { \$_.CommandLine -like '*$W*' }).Count" 2>/dev/null | tr -d '\r')"
exit "$FAILS"
