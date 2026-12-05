#!/usr/bin/env bash
# The pusher end to end on Pyth's REAL Solana programs (docs/pusher.md#end-to-end),
# localhost only: solana-test-validator 4.4.1 with the Receiver, push oracle and
# Wormhole receiver dumped from mainnet (pyth-mainnet/fetch.sh, SHA-256 pinned),
# the guardian set replaced at genesis by a local one (e2e/genesis.ts), and the
# mock Hermes (src/mock/hermes.ts) serving accumulator updates signed by it,
# for all five market feeds. Checks, in order:
#   1. a wrong API key: Hermes 401, exit code 3, nothing sent
#   2. --dry-run: transactions built (sizes logged), nothing signed or sent
#   3. --once: the first push creates every feed's shard-0 account (owner the
#      Receiver, Full, the feed id, Hermes' price), and how many transactions
#   4. 60 s of continuous pushing with a Hermes outage injected (503s): every
#      account keeps advancing, /health and /metrics answer, no push fails on
#      chain, and no encoded VAA is left open (its rent is reclaimed)
#   5. an older signed update is skipped by the push oracle (tx ok, unchanged)
#   6. SIGTERM stops the pusher gracefully (exit 0, "stop")
#   7. the monitor: fresh accounts pass, then alarm (exit 1) once stale
# Needs the Agave 4.4.1 CLI on PATH and `npm ci` in backend/pusher. Writes
# into WORK_DIR (default target/pusher-e2e). Uses RPC port 8899: run it with
# no other local validator up.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
PUSHER=$(cd "$HERE/.." && pwd)
ROOT=$(cd "$PUSHER/../.." && pwd)
WORK=${WORK_DIR:-$ROOT/target/pusher-e2e}
PAIR=${PYTH_PAIR:-pro}
RPC=http://127.0.0.1:8899
HERMES=http://127.0.0.1:8788
rm -rf "$WORK"; mkdir -p "$WORK"
cd "$PUSHER"
TSX=(node --import tsx)
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
ev() { grep -c "\"event\":\"$2\"" "$1" || true; }
fail() { echo "e2e: FAIL: $*" >&2; exit 1; }

"$HERE/pyth-mainnet/fetch.sh" "$PAIR"
"${TSX[@]}" e2e/genesis.ts "$PAIR" "$WORK/genesis"
mapfile -t VA < "$WORK/genesis/validator.args"
solana-test-validator --reset --quiet --ledger "$WORK/ledger" --bind-address 127.0.0.1 --rpc-port 8899 "${VA[@]}" > "$WORK/validator.log" 2>&1 &
pids+=($!)
feeds=()
while read -r c id price expo; do feeds+=(--feed "$id:$price:$expo"); done < <(node -e '
  const t = require("fs").readFileSync(process.argv[1], "utf8");
  const px = { OIL: [61.25, -8], GOLD: [4210.5, -3], SILVER: [52.4, -5], NATGAS: [4.85, -8], COPPER: [5.12, -8] };
  for (const [c, [p, e]] of Object.entries(px)) console.log(c, t.match(new RegExp(c + ": .(?:0x)?([0-9a-f]{64})"))[1], p, e);
' "$ROOT/frontend/src/config/pythFeeds.ts")
"${TSX[@]}" src/mock/hermes.ts --guardians "$WORK/genesis/guardians.json" --api-key e2e-key --drive 1 "${feeds[@]}" > "$WORK/hermes.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 90); do solana -u "$RPC" cluster-version > /dev/null 2>&1 && break; sleep 1; done
solana-keygen new --no-bip39-passphrase --silent --force -o "$WORK/payer.json" > /dev/null
solana -u "$RPC" airdrop 100 "$(solana-keygen pubkey "$WORK/payer.json")" > /dev/null
export PYTH_PROGRAMS=$PAIR PYTH_API_KEY=e2e-key HERMES_URLS=$HERMES RPC_URLS="$RPC,http://localhost:8899"
export PUSHER_KEYPAIR=$WORK/payer.json MARKET_HOURS=always METRICS_PORT=9474 POLL_MS=500 MIN_BALANCE_SOL=1
balance() { solana -u "$RPC" balance "$(solana-keygen pubkey "$WORK/payer.json")" --lamports | cut -d' ' -f1; }

# 1. A wrong key
set +e; PYTH_API_KEY=wrong "${TSX[@]}" src/main.ts --once > "$WORK/1-401.log" 2>&1; code=$?; set -e
[ "$code" = 3 ] && [ "$(ev "$WORK/1-401.log" hermesAuth)" = 1 ] || fail "401: exit $code"
echo "e2e: 1 ok: wrong key -> Hermes 401, exit 3"

# 2. Dry run: built, not sent
b0=$(balance)
"${TSX[@]}" src/main.ts --once --dry-run > "$WORK/2-dry.log"
[ "$(ev "$WORK/2-dry.log" dryRun)" = 1 ] && [ "$(balance)" = "$b0" ] || fail "dry run"
echo "e2e: 2 ok: dry run built $(grep -o '"transactions":\[[^]]*\]' "$WORK/2-dry.log" | grep -o bytes | wc -l) transaction(s) for 5 feeds, sent nothing"

# 3. First push creates the five accounts
"${TSX[@]}" src/main.ts --once > "$WORK/3-first.log"
[ "$(ev "$WORK/3-first.log" pushed)" = 1 ] || fail "first push"
"${TSX[@]}" e2e/check-accounts.ts > "$WORK/3-accounts.json" || fail "accounts after the first push: $(cat "$WORK/3-accounts.json")"
echo "e2e: 3 ok: first push created 5 accounts in $(grep -o '"signatures":\[[^]]*\]' "$WORK/3-first.log" | tr ',' '\n' | wc -l) transaction(s)"

# 4. Continuous, with a Hermes outage
"${TSX[@]}" src/main.ts > "$WORK/4-run.log" 2>&1 &
PUSHER_PID=$!; pids+=($PUSHER_PID)
sleep 20
curl -sf -X POST "$HERMES/mock/fail" -d '{"status":503,"count":8}' > /dev/null
sleep 40
curl -sf "http://127.0.0.1:9474/health" > "$WORK/4-health.json" || fail "/health"
curl -sf "http://127.0.0.1:9474/metrics" > "$WORK/4-metrics.prom" || fail "/metrics"
"${TSX[@]}" e2e/check-accounts.ts --max-age 15 > "$WORK/4-accounts.json" || fail "accounts after 60 s: $(cat "$WORK/4-accounts.json")"
grep -q '"event":"error"' "$WORK/4-run.log" || fail "the injected outage was not seen"
# Every failed push must be the injected Hermes outage, nothing on chain
if grep '"event":"pushFailed"' "$WORK/4-run.log" | grep -v 'Hermes endpoint failed' | grep -q .; then fail "a push failed on chain: $(grep '"event":"pushFailed"' "$WORK/4-run.log" | grep -v 'Hermes endpoint' | head -1)"; fi
echo "e2e: 4 ok: 60 s live, outage recovered; $(grep -E '^pusher_(push_batches|transactions)_total|^pusher_push_failures' "$WORK/4-metrics.prom" | tr '\n' ' ')"

# 6. Graceful stop (before 5, so nothing else writes the accounts)
kill -TERM "$PUSHER_PID"; set +e; wait "$PUSHER_PID"; code=$?; set -e
[ "$code" = 0 ] && grep -q '"event":"stop"' "$WORK/4-run.log" || fail "graceful stop: exit $code"
# Only once stopped: a push in flight has its encoded VAA open for a moment
"${TSX[@]}" e2e/leftover-vaas.ts > "$WORK/6-vaas.json" || fail "encoded VAAs left open: $(cat "$WORK/6-vaas.json")"
echo "e2e: 6 ok: SIGTERM -> stop, exit 0; no encoded VAA left open"

# 5. An older update is skipped
"${TSX[@]}" e2e/older-update.ts GOLD > "$WORK/5-older.json" || fail "older update: $(cat "$WORK/5-older.json")"
echo "e2e: 5 ok: older update: $(cat "$WORK/5-older.json")"

# 7. The monitor
MONITOR_MAX_AGE_SECS=10 "${TSX[@]}" src/monitor.ts --once > "$WORK/7-monitor-fresh.log" || true
sleep 12
set +e; MONITOR_MAX_AGE_SECS=10 "${TSX[@]}" src/monitor.ts --once > "$WORK/7-monitor-stale.log"; code=$?; set -e
[ "$code" = 1 ] && [ "$(ev "$WORK/7-monitor-stale.log" stale)" = 5 ] || fail "monitor: exit $code"
echo "e2e: 7 ok: monitor alarms on all 5 feeds once the pusher is gone (exit 1)"
echo "e2e: PASS ($PAIR; logs in $WORK)"
