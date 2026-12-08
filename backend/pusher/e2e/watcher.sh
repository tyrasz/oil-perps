#!/usr/bin/env bash
# The guardian lag watcher end to end (docs/lp-pool.md D55, D57) on a localnet
# with the SBF perps-core (scripts/build-sbf.sh) and Pyth's real pro-compatible
# programs cloned from mainnet (read-only RPC), without a Hermes key:
#   1. the pusher pushes the rebuilt XAU update, creating the GOLD feed account;
#      perps-setup.js creates the protocol config (a separate guardian key) and
#      a GOLD market pinned to it;
#   2. Hermes serving the same update (nothing newer): the watcher never pauses,
#      however old the account is;
#   3. Hermes 1% away and newer while the account is far past the market's
#      liq_max_age_secs (15 s): the watcher pauses after PAUSE_AFTER_SECS, with
#      the guardian key, and the market reads is_paused;
#   4. a key that is neither guardian nor admin is refused at start.
# Needs the Agave 4.4.1 CLI on PATH, perps_core.so in SBF_OUT_DIR (default
# target/deploy), `npm ci` in the repository root and in backend/pusher. Ports:
# RPC_PORT (8899; its websocket the next one), HERMES_PORT (8788), and with
# FAUCET_PORT, GOSSIP_PORT and DYNAMIC_PORTS the validator's others.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
PUSHER=$(cd "$HERE/.." && pwd)
ROOT=$(cd "$PUSHER/../.." && pwd)
WORK=${WORK_DIR:-$(mktemp -d)}
mkdir -p "$WORK"
RPC_PORT=${RPC_PORT:-8899}
RPC=http://127.0.0.1:$RPC_PORT
HERMES_PORT=${HERMES_PORT:-8788}
SBF=${SBF_OUT_DIR:-$ROOT/target/deploy}
PORTS=(--rpc-port "$RPC_PORT")
[ -n "${FAUCET_PORT:-}" ] && PORTS+=(--faucet-port "$FAUCET_PORT")
[ -n "${GOSSIP_PORT:-}" ] && PORTS+=(--gossip-port "$GOSSIP_PORT")
[ -n "${DYNAMIC_PORTS:-}" ] && PORTS+=(--dynamic-port-range "$DYNAMIC_PORTS")
MAINNET=${MAINNET_RPC:-https://api.mainnet-beta.solana.com}
PERPS=Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS
read -r GS RC TR < <(python3 -c "import json,sys;c=json.load(open(sys.argv[1]));print(c['guardian_set'],c['receiver_config'],c['treasury'])" "$HERE/clone-accounts.json")

# node --import tsx keeps each watcher a single process, so these kills reach it
cleanup() { kill "${VALIDATOR:-}" "${HERMES:-}" "${WATCHER:-}" 2>/dev/null || true; }
trap cleanup EXIT

for k in admin guardian stranger; do solana-keygen new --no-bip39-passphrase --silent --force -o "$WORK/$k.json" > /dev/null; done
solana-test-validator --reset --quiet --ledger "${LEDGER_DIR:-$WORK/ledger}" --bind-address 127.0.0.1 "${PORTS[@]}" --url "$MAINNET" \
  --clone-upgradeable-program rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp \
  --clone-upgradeable-program pyt2F414BA6dPttK6RddPZUdHfapoBN24GL5wbrPCou \
  --clone-upgradeable-program HDw2E7P8X1SkCyjvoGsfBGAVUutKcj874bXjHrpVYrVL \
  --clone "$GS" --clone "$RC" --maybe-clone "$TR" \
  --upgradeable-program "$PERPS" "$SBF/perps_core.so" "$WORK/admin.json" > "$WORK/validator.log" 2>&1 &
VALIDATOR=$!
cp "$HERE/hermes-xau-update.json" "$WORK/hermes.json"
node "$HERE/fake-hermes.js" --port "$HERMES_PORT" "$WORK/hermes.json" > "$WORK/hermes.log" 2>&1 &
HERMES=$!
for _ in $(seq 1 90); do solana -u "$RPC" cluster-version > /dev/null 2>&1 && break; sleep 1; done
for k in admin guardian stranger; do solana -u "$RPC" airdrop 10 "$(solana-keygen pubkey "$WORK/$k.json")" > /dev/null; done

export PYTH_API_KEY=test-key HERMES_URL=http://127.0.0.1:$HERMES_PORT RPC_URLS="$RPC"
cd "$PUSHER"
PYTH_PROGRAMS=pro PUSHER_KEYPAIR="$WORK/admin.json" npx tsx src/main.ts --once GOLD > "$WORK/push.log"
node "$HERE/perps-setup.js" "$RPC" "$WORK/admin.json" "$WORK/guardian.json" "$WORK/perps.json"
export PERPS_COLLATERAL_MINT=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['mint'])" "$WORK/perps.json")
MARKET=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['market'])" "$WORK/perps.json")
export PAUSE_AFTER_SECS=2 POLL_MS=500

paused() { solana -u "$RPC" account "$MARKET" --output json | python3 -c "import json,sys,base64;print(base64.b64decode(json.load(sys.stdin)['account']['data'][0])[241])"; }

# 2. Nothing newer on Hermes: 8 s of watching, no pause
GUARDIAN_KEYPAIR="$WORK/guardian.json" node --import tsx src/watcher.ts GOLD > "$WORK/watch-quiet.log" 2>&1 &
WATCHER=$!
sleep 8
kill "$WATCHER"; wait "$WATCHER" 2>/dev/null || true
[ "$(paused)" = 0 ] || { echo "paused with nothing newer on Hermes"; exit 1; }

# 3. Hermes 1% higher and 5 s newer than the account, which is days old by
# the cluster clock (the update was published on 2026-11-29)
python3 - "$WORK/hermes.json" <<'PY'
import json, sys
f = sys.argv[1]; h = json.load(open(f)); p = h["parsed"][0]["price"]
p["price"] = str(int(p["price"]) * 101 // 100); p["publish_time"] += 5
json.dump(h, open(f, "w"))
PY
GUARDIAN_KEYPAIR="$WORK/guardian.json" node --import tsx src/watcher.ts GOLD > "$WORK/watch-lag.log" 2>&1 &
WATCHER=$!
for _ in $(seq 1 30); do [ "$(paused)" = 1 ] && break; sleep 1; done
sleep 2
kill "$WATCHER"; wait "$WATCHER" 2>/dev/null || true
[ "$(paused)" = 1 ] || { echo "not paused after a sustained lag"; exit 1; }

# 4. A key that cannot pause
if GUARDIAN_KEYPAIR="$WORK/stranger.json" timeout 30 node --import tsx src/watcher.ts GOLD > "$WORK/watch-stranger.log" 2>&1; then
  echo "a stranger's key was accepted"; exit 1
fi

python3 - "$WORK" <<'PY'
import json, sys
w = sys.argv[1]
ev = lambda f: [json.loads(l) for l in open(f"{w}/{f}") if l.startswith("{")]
quiet = [e["event"] for e in ev("watch-quiet.log")]
assert "watching" in quiet and not {"lagging", "paused", "wouldPause"} & set(quiet), quiet
lag = ev("watch-lag.log")
names = [e["event"] for e in lag]
assert "lagging" in names and names.count("paused") == 1 and "marketPaused" in names, names
p = next(e for e in lag if e["event"] == "paused")
assert p["laggingSecs"] >= 2 and p["ageSecs"] > p["liqMaxAgeSecs"] == 15, p
assert "neither the guardian" in open(f"{w}/watch-stranger.log").read()
print(f"watcher e2e: ok (no pause while Hermes had nothing newer; paused after {p['laggingSecs']} s with the pinned price {p['ageSecs']} s old against liq_max_age_secs {p['liqMaxAgeSecs']} (Hermes {int(p['hermesPrice'])/int(p['storedPrice'])-1:.2%} away), tx {p['signature'][:12]}...; a stranger's key refused)")
PY
