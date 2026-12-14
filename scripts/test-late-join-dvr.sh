#!/usr/bin/env bash
# Late-join DVR backfill test, waiting-daemon edition.
#
# The common case: the daemon is already running (idle, recording armed for
# the mock channel) when a broadcast that is already START_MS old appears.
# The live window (LIVE_WINDOW_MS, 30s in the mock) has long rotated the
# first segments out — they can never come from live. The DVR playlist is
# additionally held back by DVR_LAG_MS of simulated publish delay, so at
# join time there is no DVR either. The assertion: once the DVR publishes,
# prefill backfills the head and the canonical index starts at elapsed 0
# with no holes.
#
# Knobs (env): START_MS=45000 DVR_LAG_MS=60000 SPEED=1 TIMEOUT_S=300 KEEP_TMP=1
# Needs: cargo-built daemon (script builds it), pnpm + node_modules in
# servermock/, and the mock fixtures (captures/servermock, ~2.8GB;
# `pnpm run build:fixtures` in servermock/). Ports 8000/8001 must be free.
set -euo pipefail

cd "$(dirname "$0")/.."

START_MS="${START_MS:-45000}"
DVR_LAG_MS="${DVR_LAG_MS:-60000}"
SPEED="${SPEED:-1}"
TIMEOUT_S="${TIMEOUT_S:-300}"
APP_ID="com.iken.siphon.debug"
MOCK_LOGIN="sunnys"
MOCK_CHANNEL_ID="7"

fail() { echo "test-late-join-dvr: $*" >&2; exit 1; }

[[ -f captures/servermock/manifest.json ]] \
  || fail "mock fixtures missing (captures/servermock); run 'pnpm run build:fixtures' in servermock/"
command -v pnpm >/dev/null || fail "pnpm not found (servermock dev uses node --watch; pnpm expected on PATH)"
curl -fsS -m 2 http://127.0.0.2:8000/master.m3u8 >/dev/null 2>&1 \
  && fail "something already serves http://127.0.0.2:8000 (mock or other server); free port 8000 first"
(curl -fsS -m 2 http://127.0.0.1:8001/ >/dev/null 2>&1) \
  && fail "something already answers on port 8001 (mock hermes?); free it first"

TMP="$(mktemp -d /tmp/opencode/siphon-late-join.XXXXXX)"
RECORDINGS="$TMP/recordings"
mkdir -p "$TMP/config/$APP_ID" "$RECORDINGS"

cleanup() {
  local pid
  for pid in "${MOCK_PGID:-}" "${DAEMON_PID:-}"; do
    [[ -n "$pid" ]] && kill -TERM -- "-$pid" 2>/dev/null || true
  done
  [[ -n "${DAEMON_PID:-}" ]] && kill -TERM "$DAEMON_PID" 2>/dev/null || true
  sleep 1
  for pid in "${MOCK_PGID:-}" "${DAEMON_PID:-}"; do
    [[ -n "$pid" ]] && kill -KILL -- "-$pid" 2>/dev/null || true
  done
  [[ -n "${DAEMON_PID:-}" ]] && kill -KILL "$DAEMON_PID" 2>/dev/null || true
  if [[ "${KEEP_TMP:-0}" != "1" ]]; then
    rm -rf "$TMP"
  else
    echo "test-late-join-dvr: kept $TMP (daemon.log, mock.log, recordings/)" >&2
  fi
}
trap cleanup EXIT

cat >"$TMP/config/$APP_ID/config.json" <<EOF
{"version":6,"channels":[{"login":"$MOCK_LOGIN","id":$MOCK_CHANNEL_ID,"displayName":"$MOCK_LOGIN","record":true}],"recordDir":"$RECORDINGS","recordDualFormat":false,"account":null,"network":{"listen":[]}}
EOF

echo "== building daemon (incremental) =="
cargo build -p daemon 2>&1 | tail -2

DAEMON_LOG="$TMP/state/$APP_ID/daemon.log"
echo "== starting waiting daemon (config in $TMP/config) =="
XDG_CONFIG_HOME="$TMP/config" XDG_STATE_HOME="$TMP/state" XDG_DATA_HOME="$TMP/data" \
  SIPHON_HERMES_URL="ws://127.0.0.1:8001/v1" \
  ./target/debug/siphon-daemon daemon -d http://127.0.0.2:8000 >"$TMP/daemon.stdout" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 30); do
  grep -q "rpc: listening" "$DAEMON_LOG" 2>/dev/null && break
  kill -0 "$DAEMON_PID" 2>/dev/null || { cat "$DAEMON_LOG" 2>/dev/null; fail "daemon exited during startup"; }
  sleep 1
done
grep -q "rpc: listening" "$DAEMON_LOG" 2>/dev/null || fail "daemon never listened; see $DAEMON_LOG"

echo "== starting mock (SPEED=$SPEED START_MS=$START_MS DVR_LAG_MS=$DVR_LAG_MS) =="
(cd servermock && exec env SPEED="$SPEED" START_MS="$START_MS" DVR_LAG_MS="$DVR_LAG_MS" pnpm dev) \
  >"$TMP/mock.log" 2>&1 &
MOCK_PGID=$!
for _ in $(seq 1 60); do
  curl -fsS -m 2 http://127.0.0.2:8000/master.m3u8 >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS -m 2 http://127.0.0.2:8000/master.m3u8 >/dev/null 2>&1 \
  || { tail -20 "$TMP/mock.log"; fail "mock never came up"; }

MIN_SPAN_MS=$((START_MS + 30000))
echo "== waiting for head backfill (timeout ${TIMEOUT_S}s) =="
DEADLINE=$((SECONDS + TIMEOUT_S))
INDEX=""
while (( SECONDS < DEADLINE )); do
  kill -0 "$DAEMON_PID" 2>/dev/null || fail "daemon died; see $DAEMON_LOG"
  INDEX="$(find "$RECORDINGS" -mindepth 3 -name index -print -quit 2>/dev/null || true)"
  if [[ -n "$INDEX" ]] && python3 scripts/check-recording-index.py "$INDEX" \
      --expect-start-ms 0 --min-span-ms "$MIN_SPAN_MS"; then
    break
  fi
  sleep 5
done
[[ -n "$INDEX" ]] || fail "no recording index appeared under $RECORDINGS; see $DAEMON_LOG and $TMP/mock.log"
python3 scripts/check-recording-index.py "$INDEX" --expect-start-ms 0 --min-span-ms "$MIN_SPAN_MS" \
  || fail "head was not backfilled from DVR within ${TIMEOUT_S}s (index: $INDEX)"

echo "== stopping daemon and re-verifying the sealed-on-disk index =="
kill -TERM "$DAEMON_PID" 2>/dev/null || true
sleep 2
python3 scripts/check-recording-index.py "$INDEX" --expect-start-ms 0 --min-span-ms "$MIN_SPAN_MS" \
  || fail "index does not verify after daemon stop"

echo "PASS: late join backfilled from elapsed 0 with no holes ($INDEX)"
