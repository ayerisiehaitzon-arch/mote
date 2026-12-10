#!/usr/bin/env bash
# End-to-end tests: does it work, and does it hold?
# Needs /dev/kvm, the files in dist/, and musl-gcc for the attack program.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MOTE="${MOTE:-$ROOT/dist/mote}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
export MOTE_SNAPSHOT="$TMP/snapshot"

"$MOTE" snapshot --kernel "$ROOT/dist/vmlinux" --rootfs "$ROOT/dist/rootfs.cpio" >/dev/null || exit 1

passed=0
failed=0
ok() { passed=$((passed + 1)); printf '  ok    %s\n' "$1"; }
no() { failed=$((failed + 1)); printf '  FAIL  %s\n        %s\n' "$1" "$2"; }
expect() { if [ "$2" = "$3" ]; then ok "$1"; else no "$1" "wanted [$3], got [${2:0:300}]"; fi; }

# check NAME STATUS SUBSTRING mote-run-arguments...
check() {
  local name=$1 status=$2 want=$3 out rc
  shift 3
  out="$("$MOTE" run "$@" 2>&1)"
  rc=$?
  if [ "$rc" = "$status" ] && [[ "$out" == *"$want"* ]]; then
    ok "$name"
  else
    no "$name" "status $rc (wanted $status), output: ${out:0:300}"
  fi
}

echo "It works"
check "runs a command"                 0 hello    echo hello
check "passes the exit status through" 7 ""       sh -c 'exit 7'
check "reports a missing command"      127 ""     no-such-program
check "runs Python"                    0 4950     python3 -c 'print(sum(range(100)))'
check "sets environment variables"     0 bar      -e FOO=bar -- sh -c 'echo $FOO'
expect "keeps stdout and stderr apart" "$("$MOTE" run sh -c 'echo out; echo err >&2' 2>/dev/null)" out
expect "forwards stdin"                "$(echo piped-in | "$MOTE" run -i cat)" piped-in

echo 'print("hello from a copied file")' > "$TMP/script.py"
check "copies files in"                0 "from a copied file" -f "$TMP/script.py" -- python3 script.py
"$MOTE" run -g result.txt:"$TMP/result.txt" sh -c 'echo made-inside > result.txt'
expect "copies files out"              "$(cat "$TMP/result.txt" 2>/dev/null)" made-inside

pattern='import sys; sys.stdout.buffer.write(bytes(range(256)) * 20000)'
expect "moves 5 MB of binary intact" \
  "$("$MOTE" run python3 -c "$pattern" | sha256sum)" "$(python3 -c "$pattern" | sha256sum)"

drift=$(($(date +%s) - $("$MOTE" run date +%s)))
if [ "${drift#-}" -le 3 ]; then ok "has the right time"; else no "has the right time" "off by ${drift}s"; fi

"$MOTE" run sh -c 'echo x > /tmp/leftover'
check "every run starts clean"         0 clean    sh -c 'test -e /tmp/leftover || echo clean'

a="$("$MOTE" run python3 -c 'import os; print(os.urandom(16).hex())')"
b="$("$MOTE" run python3 -c 'import os; print(os.urandom(16).hex())')"
if [ -n "$a" ] && [ "$a" != "$b" ]; then ok "clones do not share random numbers"; else no "clones do not share random numbers" "$a / $b"; fi

for i in $(seq 40); do "$MOTE" run echo "$i" > "$TMP/parallel.$i" & done
wait
expect "40 sandboxes at once" "$(cat "$TMP"/parallel.* | sort -n | tr '\n' ' ')" "$(seq 40 | tr '\n' ' ')"

echo
echo "It holds"
expect "has no network card"           "$("$MOTE" run ls /sys/class/net)" lo
check "cannot reach the internet"      1 "unreachable" python3 -c 'import socket; socket.create_connection(("1.1.1.1", 80), 2)'
echo top-secret > "$TMP/secret"
check "cannot see your files"          1 "No such file" cat "$TMP/secret"
check "runs unprivileged"              0 1000     id -u
check "cannot open the host channel"   0 "-1 1"   python3 -c 'import ctypes; c = ctypes.CDLL(None, use_errno=True); print(c.syscall(173, 0x700, 1, 1), ctypes.get_errno())'

start=$(date +%s%N)
check "stops an endless command"       124 "timed out" -t 1 sleep 60
if [ $((($(date +%s%N) - start) / 1000000)) -lt 3000 ]; then ok "and stops it on time"; else no "and stops it on time" "took too long"; fi
check "caps how much comes back"       125 "output limit" --max-output 1 -- sh -c 'yes | head -c 3000000'
check "contains a memory hog"          1 "MemoryError" python3 -c 'x = bytearray(10**9)'
"$MOTE" run -t 3 sh -c 'f() { f | f & }; f; sleep 10' >/dev/null 2>&1
check "survives a fork bomb"           0 alive    echo alive
expect "times out even if nobody reads its output" "$(python3 - "$MOTE" <<'EOF'
import subprocess, sys
p = subprocess.Popen([sys.argv[1], "run", "-t", "1", "sh", "-c", "yes >&2"], stderr=subprocess.PIPE)
try:
    print(p.wait(timeout=5))
except subprocess.TimeoutExpired:
    p.kill()
    print("hung")
EOF
)" 124

if command -v musl-gcc >/dev/null; then
  musl-gcc -static -O2 -o "$TMP/hostile" "$ROOT/tests/hostile.c" || exit 1
  echo
  echo "It holds against a guest that owns its whole VM"
  hostile=(--root -t 10 -f "$TMP/hostile" -- ./hostile)
  check "an ordinary command cannot touch the port" 139 "" -f "$TMP/hostile" -- ./hostile inherited-port
  check "rejects an oversized message"     125 "oversized message" "${hostile[@]}" oversized
  check "rejects an unknown message"       125 "unknown message"   "${hostile[@]}" unknown-kind
  check "rejects a file nobody asked for"  125 "nobody asked"      "${hostile[@]}" file-out-of-range
  check "rejects a truncated file message" 125 "short file"        "${hostile[@]}" short-file
  check "rejects a truncated exit message" 125 "bad exit"          "${hostile[@]}" short-exit
  check "rejects a write of the wrong size" 125 "malformed"        "${hostile[@]}" wrong-width
  check "shrugs off endless input requests" 0 "composure"          "${hostile[@]}" endless-input
  attack() {
    local out rc
    out="$("$MOTE" run "${hostile[@]}" "$@" 2>&1 | tr -d '\0' | tail -c 300; exit "${PIPESTATUS[0]}")"
    rc=$?
    # Any orderly ending is fine. A signal (128+) would mean mote itself broke.
    if [ "$rc" -le 127 ]; then ok "survives: $*"; else no "survives: $*" "status $rc: $out"; fi
  }
  attack every-port
  for seed in 1 2 3 4 5 6 7 8; do attack random "$seed"; done
  check "and still works afterwards"       0 fine echo fine
else
  echo "  skip  attack tests (musl-gcc not installed)"
fi

echo
echo "The process holding the VM is locked down too"
echo do-not-touch > "$TMP/leaked"
SECRET_FOR_TEST=hunter2 "$MOTE" run -t 10 sleep 3 7>>"$TMP/leaked" &
runner=$!
sleep 1
child="$(pgrep -P "$runner" | head -1)"
if [ -n "$child" ]; then
  status="$(cat "/proc/$child/status")"
  expect "seccomp filter is on"        "$(awk '/^Seccomp:/{print $2}' <<<"$status")" 2
  expect "cannot gain privileges"      "$(awk '/^NoNewPrivs:/{print $2}' <<<"$status")" 1
  expect "inherits no open files"      "$(ls -l "/proc/$child/fd" | grep -c "$TMP/leaked")" 0
  expect "forgets your environment"    "$(tr '\0' '\n' < "/proc/$child/environ" | grep -c hunter2)" 0
  if [ "$(id -u)" = 0 ]; then
    expect "has dropped root"          "$(awk '/^Uid:/{print $3}' <<<"$status")" 65534
  fi
else
  no "found the sandbox process" "no child of $runner"
fi
wait "$runner"

echo
echo "$passed passed, $failed failed"
[ "$failed" = 0 ]
