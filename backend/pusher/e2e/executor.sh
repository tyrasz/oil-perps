#!/usr/bin/env bash
# The executor and the relay end to end on localnet (docs/pusher.md#executor,
# #public-relay; docs/lp-pool.md D57 (7)): Pyth's real Receiver, push oracle
# and Wormhole receiver (pyth-mainnet/fetch.sh), the SBF perps-core
# (scripts/build-sbf.sh), a GOLD market pinned to the pusher's XAU account
# with a seeded pool (perps-setup.js), and three orders (commit-order.js):
#   1. order A, filled by the executor (src/executor.ts) at the first update
#      published at or after its t*: publish >= t* > prev;
#   2. order B, withheld (no executor running) past its exec_deadline, then
#      cancelled as expired by the keeper's backstop sweep (KEEPER_BIN, the
#      Rust keeper) or, without it, by the executor restarted; the relay
#      (src/relay.ts), which cached B's qualifying update, raises
#      `expiredUnexecuted`;
#   3. order C, filled by a second, KEYLESS executor whose Hermes is the relay;
# then checks that no encoded VAA is left open, and prints each fill's
# transaction sizes and CU.
#
# HERMES_MODE=live (the default, RUN BY HAND): Hermes itself with
#   PYTH_API_KEY, and mainnet's guardian set, during XAU trading hours (CME:
#   Sun 18:00 to Fri 17:00 ET, not 17:00-18:00 ET), since an order fills only
#   at an update published after its commit. It cannot run without a Pyth API
#   key (Hermes requires one since 2026-08-26, D53).
# HERMES_MODE=mock: the keyless rehearsal of the same script: the mock Hermes
#   (src/mock/hermes.ts) signing fresh XAU updates every second with a local
#   guardian set that genesis.ts puts in the validator in place of mainnet's.
#
# Ports: RPC 18899 (websocket 18900), faucet 19900, gossip 18000, dynamic
# 18001-18100, mock Hermes 18788, relay 18789: it runs beside a validator on
# the default ports. Needs the Agave 4.4.1 CLI, perps_core.so in SBF_OUT_DIR
# (default target/deploy), `npm ci` in the repository root and in
# backend/pusher, and optionally KEEPER_BIN (backend/keeper's binary).
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
PUSHER=$(cd "$HERE/.." && pwd)
ROOT=$(cd "$PUSHER/../.." && pwd)
MODE=${HERMES_MODE:-live}
WORK=${WORK_DIR:-$ROOT/target/executor-e2e}
LEDGER=${LEDGER_DIR:-$WORK/ledger}
SBF=${SBF_OUT_DIR:-$ROOT/target/deploy}
RPC_PORT=${RPC_PORT:-18899}
RPC=http://127.0.0.1:$RPC_PORT
WS=ws://127.0.0.1:$((RPC_PORT + 1))
HERMES_PORT=${HERMES_PORT:-18788}
RELAY_PORT=${RELAY_PORT:-18789}
RELAY=http://127.0.0.1:$RELAY_PORT
PAIR=pro
PERPS=Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS
XAU=765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2
fail() { echo "executor e2e: FAIL: $*" >&2; exit 1; }
case $MODE in
  live)
    [ -n "${PYTH_API_KEY:-}" ] || fail "HERMES_MODE=live needs PYTH_API_KEY (or run HERMES_MODE=mock)"
    HERMES=${HERMES_URL:-https://hermes.pyth.network}; KEY=$PYTH_API_KEY; GENESIS=(--keep-guardians) ;;
  mock) HERMES=http://127.0.0.1:$HERMES_PORT; KEY=e2e-key; GENESIS=() ;;
  *) fail "HERMES_MODE is live or mock" ;;
esac
[ -s "$SBF/perps_core.so" ] || fail "no $SBF/perps_core.so: run scripts/build-sbf.sh"
rm -rf "$WORK/genesis" "$LEDGER" "$WORK"/*.log; mkdir -p "$WORK"
cd "$PUSHER"
TSX=(node --import tsx)
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
# wait_for <file> <seconds> <pattern>...: every pattern on one line of the file
wait_for() {
  local file=$1 secs=$2; shift 2
  for _ in $(seq 1 "$secs"); do
    local lines; lines=$(cat "$file" 2>/dev/null || true)
    for p in "$@"; do lines=$(grep -F -- "$p" <<< "$lines" || true); done
    [ -n "$lines" ] && return 0
    sleep 1
  done
  fail "no line with $* in $file after ${secs}s"
}
# start <log> <command>...: in the background, its pid in LAST
start() { local log=$1; shift; "$@" > "$WORK/$log" 2>&1 & LAST=$!; pids+=("$LAST"); }

"$HERE/pyth-mainnet/fetch.sh" "$PAIR"
"${TSX[@]}" e2e/genesis.ts "$PAIR" "$WORK/genesis" "${GENESIS[@]}"
mapfile -t VA < "$WORK/genesis/validator.args"
for k in admin guardian trader executor1 executor2 keeper; do solana-keygen new --no-bip39-passphrase --silent --force -o "$WORK/$k.json" > /dev/null; done
solana-test-validator --reset --quiet --ledger "$LEDGER" --bind-address 127.0.0.1 \
  --rpc-port "$RPC_PORT" --faucet-port "${FAUCET_PORT:-19900}" --gossip-port "${GOSSIP_PORT:-18000}" --dynamic-port-range "${DYNAMIC_PORTS:-18001-18100}" \
  --upgradeable-program "$PERPS" "$SBF/perps_core.so" "$WORK/admin.json" "${VA[@]}" > "$WORK/validator.log" 2>&1 &
pids+=($!)
if [ "$MODE" = mock ]; then
  start hermes.log "${TSX[@]}" src/mock/hermes.ts --guardians "$WORK/genesis/guardians.json" --port "$HERMES_PORT" --api-key "$KEY" --drive 1 --feed "$XAU:4210.5:-3"
fi
for _ in $(seq 1 90); do solana -u "$RPC" cluster-version > /dev/null 2>&1 && break; sleep 1; done
for k in admin guardian executor1 executor2 keeper; do solana -u "$RPC" airdrop 100 "$(solana-keygen pubkey "$WORK/$k.json")" > /dev/null; done

export PYTH_PROGRAMS=$PAIR RPC_URLS=$RPC
# The pusher keeps the market's pinned account fresh (heartbeat 5 s): the
# seed deposit reads it (60 s), and commits anchor t* on it
start pusher.log env PYTH_API_KEY="$KEY" HERMES_URLS="$HERMES" PUSHER_KEYPAIR="$WORK/admin.json" MARKET_HOURS=always METRICS_PORT=0 POLL_MS=500 "${TSX[@]}" src/main.ts GOLD
PUSHER_PID=$LAST
wait_for "$WORK/pusher.log" 60 '"event":"pushed"'
node "$HERE/perps-setup.js" "$RPC" "$WORK/admin.json" "$WORK/guardian.json" "$WORK/setup.json" --pool 1000000 --trader "$WORK/trader.json" 100000
MINT=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['mint'])" "$WORK/setup.json")
# Then the pusher stops (gracefully: its encoded VAAs closed): the pinned
# account keeps an update from before every commit, so it never qualifies and
# every fill below posts its own update (a commit accepts a stale anchor, D57 (11))
kill -TERM "$PUSHER_PID"; wait "$PUSHER_PID" 2> /dev/null || true

start relay.log env PYTH_API_KEY="$KEY" HERMES_URLS="$HERMES" WS_URL="$WS" RELAY_PORT="$RELAY_PORT" SWEEP_MS=2000 RELAY_CACHE_FILE="$WORK/relay-cache.jsonl" "${TSX[@]}" src/relay.ts
RELAY_PID=$LAST
executor() { # executor <name> <hermes> <key>
  start "$1.log" env EXECUTOR_KEYPAIR="$WORK/$1.json" PYTH_API_KEY="$3" HERMES_URLS="$2" WS_URL="$WS" SWEEP_MS=2000 METRICS_PORT=0 PRIORITY_FEE=1000 "${TSX[@]}" src/executor.ts
}
# Open orders of 1 contract at 5x, bounded 3% from the pinned price
commit() { node "$HERE/commit-order.js" "$RPC" "$WORK/trader.json" "$WORK/setup.json" "$1" 1 5 300; }
field() { python3 -c "import json,sys;print(json.loads(sys.argv[1])[sys.argv[2]])" "$1" "$2"; }

# 1. Filled by the executor
executor executor1 "$HERMES" "$KEY"; X1=$LAST
wait_for "$WORK/executor1.log" 30 '"event":"start"'
A=$(commit long); echo "$A" > "$WORK/order-a.json"
wait_for "$WORK/executor1.log" 90 '"event":"executed"' "$(field "$A" order)"
echo "executor e2e: 1 ok: order A filled ($(grep -F "$(field "$A" order)" "$WORK/executor1.log" | grep -F '"event":"executed"' | head -1 | cut -c1-240)...)"

# 2. Withheld past its deadline: the keeper (or the executor, restarted) cancels it; the relay alarms
kill -TERM "$X1"; wait "$X1" 2> /dev/null || true
if [ -n "${KEEPER_BIN:-}" ]; then
  start keeper.log env NO_COLOR=1 SOLANA_RPC_URL="$RPC" SOLANA_WS_URL="$WS" KEEPER_KEYPAIR="$WORK/keeper.json" PERPS_PROGRAM_ID="$PERPS" USDC_MINT="$MINT" MARKETS=GOLD KEEPER_CANCEL_CHECK_SECS=2 RUST_LOG=oil_perps_keeper=info "$KEEPER_BIN"
  KEEPER=$LAST
fi
B=$(commit short); echo "$B" > "$WORK/order-b.json"
BORDER=$(field "$B" order)
if [ -n "${KEEPER_BIN:-}" ]; then
  wait_for "$WORK/keeper.log" 120 "cancelled order $BORDER"
  kill "$KEEPER" 2> /dev/null || true
else
  sleep $(( $(field "$B" execDeadline) - $(field "$B" committedAt) + 2 ))
  executor executor1 "$HERMES" "$KEY"; X1=$LAST
  wait_for "$WORK/executor1.log" 60 '"event":"cancelled"' "$BORDER"
  kill -TERM "$X1"; wait "$X1" 2> /dev/null || true
fi
wait_for "$WORK/relay.log" 60 '"event":"expiredUnexecuted"' "$BORDER"
echo "executor e2e: 2 ok: order B withheld, cancelled as expired by the $([ -n "${KEEPER_BIN:-}" ] && echo "keeper's sweep" || echo executor), and the relay raised expiredUnexecuted"

# 3. A keyless executor, its Hermes the relay
executor executor2 "$RELAY" ""; X2=$LAST
wait_for "$WORK/executor2.log" 30 '"event":"start"'
C=$(commit long); echo "$C" > "$WORK/order-c.json"
wait_for "$WORK/executor2.log" 90 '"event":"executed"' "$(field "$C" order)"
echo "executor e2e: 3 ok: order C filled by a keyless executor through the relay"

# 4. Nothing left open: every encoded VAA closed (the executors stopped
# first, gracefully: an attempt in flight has one open)
for p in "$X2" "$RELAY_PID"; do kill -TERM "$p" 2> /dev/null || true; wait "$p" 2> /dev/null || true; done
"${TSX[@]}" e2e/leftover-vaas.ts > "$WORK/leftover-vaas.json" || fail "encoded VAAs left open: $(cat "$WORK/leftover-vaas.json")"
python3 - "$WORK" "$RELAY" <<'PY'
import json, sys
w, relay = sys.argv[1], sys.argv[2]
ev = lambda f: [json.loads(l) for l in open(f"{w}/{f}") if l.startswith("{")]
orders = {k: json.load(open(f"{w}/order-{k}.json")) for k in "abc"}
x1, x2, rl = ev("executor1.log"), ev("executor2.log"), ev("relay.log")
def executed(log, o):
    e = [x for x in log if x["event"] == "executed" and x["order"] == o["order"]]
    assert len(e) == 1 and e[0]["outcome"] == "filled", e
    e = e[0]
    assert e["prevPublishTime"] < o["targetTime"] <= e["publishTime"] <= o["targetTime"] + 30, (e, o)
    return e
a = executed(x1, orders["a"])
c = executed(x2, orders["c"])
fetched = [x for x in x2 if x["event"] == "updateFetched" and x["order"] == orders["c"]["order"]]
assert fetched and all(f["endpoint"] == relay for f in fetched), fetched
alarm = [x for x in rl if x["event"] == "expiredUnexecuted" and x["order"] == orders["b"]["order"]]
assert len(alarm) == 1 and alarm[0]["level"] == "alarm", alarm
cached = {x["order"] for x in rl if x["event"] == "relayCached"}
assert {o["order"] for o in orders.values()} <= cached, cached
for name, e in (("A", a), ("C", c)):
    print(f"executor e2e: order {name}: t* {e['targetTime']}, update published {e['publishTime']} (prev {e['prevPublishTime']}), fill {e['fillPrice']}, bytes {e['bytes']}, CU {e['cu']} (tx2), filled {e['clusterClock'] - e['targetTime']} s after t*")
PY
echo "executor e2e: PASS ($MODE; logs in $WORK)"
