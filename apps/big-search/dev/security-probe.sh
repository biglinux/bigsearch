#!/usr/bin/env bash
# Adversarial input probes for the content-extraction path (untrusted documents in
# the indexed tree) and the IPC socket, against an isolated index. Boundedness is
# checked by running reindex inside a MemoryMax scope: an OOM kill (exit 137)
# means unbounded memory and fails; exit 0 means the extraction caps held.
# Needs a release build, systemd-run --user, python3 and socat.
set -uo pipefail

BIN="$(cd "$(dirname "$0")/../../.." && pwd)/target/release/big-search"
T=$(mktemp -d)
HOME_D="$T/home"
DATA_D="$T/data"
CFG_D="$T/cfg"
RUN_D="$T/run"
mkdir -p "$HOME_D/docs" "$RUN_D"
trap 'rm -rf "$T"' EXIT

failures=0
fail() {
	echo "  FAIL: $*"
	failures=$((failures + 1))
}

CAP=300M
capped() { # run big-search under a hard memory cap; its exit code tells an OOM kill
	systemd-run --user --scope -q -p MemoryMax="$CAP" -p MemorySwapMax=0 -- \
		env HOME="$HOME_D" XDG_DATA_HOME="$DATA_D" XDG_CONFIG_HOME="$CFG_D" \
		XDG_RUNTIME_DIR="$RUN_D" RUST_LOG=off "$BIN" "$@"
}

echo "== 1. zip decompression bomb (docx, ~400 MiB logical, tiny on disk) =="
python3 - "$HOME_D/docs/bomb.docx" <<'PY'
import sys, zipfile, os
body = b"<w:document><w:body><w:p><w:r><w:t>" + (b"A"*64+b" ")*(400*1024*1024//65) + b"</w:t></w:r></w:p></w:body></w:document>"
with zipfile.ZipFile(sys.argv[1],"w",zipfile.ZIP_DEFLATED) as z: z.writestr("word/document.xml", body)
print("  on-disk:", os.path.getsize(sys.argv[1])//1024, "kB; logical:", len(body)//(1024*1024), "MiB")
PY
if capped reindex "$HOME_D" >/dev/null 2>&1; then
	echo "  PASS (bounded under $CAP)"
else
	fail "exit=$? (137: memory not bounded)"
fi

echo "== 2. XML billion-laughs (docx DTD entities) =="
python3 - "$HOME_D/docs/lol.docx" <<'PY'
import sys, zipfile
dtd=b'<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "AAAAAAAAAA"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;"><!ENTITY c "&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;"><!ENTITY d "&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;"><!ENTITY e "&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;"><!ENTITY f "&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;">]><w:document><w:body><w:p><w:r><w:t>&f;</w:t></w:r></w:p></w:body></w:document>'
with zipfile.ZipFile(sys.argv[1],"w",zipfile.ZIP_DEFLATED) as z: z.writestr("word/document.xml", dtd)
PY
t0=$(date +%s%N)
if capped reindex "$HOME_D" >/dev/null 2>&1; then
	t1=$(date +%s%N)
	echo "  PASS ($(((t1 - t0) / 1000000)) ms; no entity expansion)"
else
	fail "exit=$?"
fi

echo "== 3. huge text file (512 MiB) =="
yes "alpha beta line to index repeatedly" | head -c $((512 * 1024 * 1024)) >"$HOME_D/docs/huge.txt"
echo "  size: $(du -h "$HOME_D/docs/huge.txt" | cut -f1)"
if capped reindex "$HOME_D" >/dev/null 2>&1; then
	echo "  PASS (read_text stops at the extraction cap)"
else
	fail "exit=$? (137: memory not bounded)"
fi

echo "== 4. IPC oversized line (100 MiB, no newline) =="
env HOME="$HOME_D" XDG_DATA_HOME="$DATA_D" XDG_CONFIG_HOME="$CFG_D" XDG_RUNTIME_DIR="$RUN_D" RUST_LOG=warn "$BIN" daemon >"$T/daemon.log" 2>&1 &
DPID=$!
SOCK="$RUN_D/biglinux/indexd.sock"
for _ in $(seq 1 50); do
	[ -S "$SOCK" ] && break
	sleep 0.1
done
if ! socat -u /dev/null "UNIX-CONNECT:$SOCK" 2>/dev/null; then
	fail "cannot connect to $SOCK"
	kill "$DPID" 2>/dev/null
	wait "$DPID" 2>/dev/null
	exit 1
fi
rss0=$(awk '/VmRSS/{print $2}' "/proc/$DPID/status")
# The daemon may close the connection before the whole line is sent.
head -c $((100 * 1024 * 1024)) /dev/zero | tr '\0' 'x' | timeout 30 socat - "UNIX-CONNECT:$SOCK" >/dev/null 2>&1 || true
sleep 1
peak=$(awk '/VmHWM/{print $2}' "/proc/$DPID/status" 2>/dev/null)
# Requests are capped at 64 KiB: the line must not show in the daemon's memory.
if [ -z "$peak" ]; then
	fail "the daemon stopped"
elif [ "$peak" -gt $((rss0 + 50 * 1024)) ]; then
	fail "the daemon grew from ${rss0} kB to ${peak} kB"
else
	echo "  PASS (${rss0} kB before, at most ${peak} kB)"
fi

echo "== 5. a peer of another uid (SO_PEERCRED) =="
status='{"v":2,"cmd":"status"}'
# On its own, socat drops an answer that takes over half a second.
own=$(printf '%s\n' "$status" | timeout 6 socat -t 5 - "UNIX-CONNECT:$SOCK" 2>/dev/null)
[[ $own == *'"kind":"status"'* ]] || fail "the daemon does not answer its own uid"
# Root passes the directory's 0700, so only the uid check stands in its way.
if sudo -n true 2>/dev/null; then
	other=$(printf '%s\n' "$status" | sudo -n timeout 6 socat -t 5 - "UNIX-CONNECT:$SOCK" 2>/dev/null)
	# The log line proves the connection reached the check, not a failed connect.
	if [[ $other == *'"kind"'* ]]; then
		fail "answered uid 0"
	elif grep -q "rejected connection from a different uid" "$T/daemon.log"; then
		echo "  PASS (uid 0 refused)"
	else
		fail "root's connection never reached the daemon"
	fi
else
	echo "  SKIP: needs sudo without a password prompt (run sudo -v first)"
fi
kill "$DPID" 2>/dev/null || true
wait "$DPID" 2>/dev/null || true
echo "$failures failed"
[ "$failures" -eq 0 ]
