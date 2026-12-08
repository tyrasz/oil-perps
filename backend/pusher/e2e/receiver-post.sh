#!/usr/bin/env bash
# The executor's posting path on Pyth's REAL Receiver with a REAL mainnet
# update, keyless, localhost only (docs/pusher.md#transaction-plan-and-costs).
# solana-test-validator 4.4.1 loads the Receiver, push oracle and Wormhole
# receiver of both program pairs from the mainnet cache
# (pyth-mainnet/fetch.sh, SHA-256 pinned; read-only RPC) with mainnet's own
# guardian set (genesis.ts --keep-guardians), and e2e/receiver-post.ts posts
# the rebuilt XAU/USD update (hermes-xau-update.json, D54) through each
# Receiver as the executor does:
#   1. tx1, the encoded VAA, verified against guardian set 1;
#   2. post_update into an ephemeral account: owner the Receiver, Full, the
#      feed id, publish and prev as signed; dumped as a fixture into
#      programs/perps-core/tests/fixtures/receiver/;
#   3. reclaim_rent and close_encoded_vaa: both accounts gone;
#   4. again through a lookup table of the static keys;
# and records every transaction's size and CU, and the executor's real tx2
# sizes with and without the table, in $WORK_DIR/receiver-post.json.
# Ports: RPC 18899 (websocket 18900), faucet 19900, gossip 18000, dynamic
# 18001-18100, so it runs beside a validator on the default ports.
# Needs the Agave 4.4.1 CLI on PATH and `npm ci` in backend/pusher.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
PUSHER=$(cd "$HERE/.." && pwd)
ROOT=$(cd "$PUSHER/../.." && pwd)
WORK=${WORK_DIR:-$ROOT/target/receiver-post}
LEDGER=${LEDGER_DIR:-$WORK/ledger}
FIXTURES=${FIXTURES_DIR:-$ROOT/programs/perps-core/tests/fixtures/receiver}
PAIRS=${PYTH_PAIRS:-pro legacy}
RPC_PORT=${RPC_PORT:-18899}
RPC=http://127.0.0.1:$RPC_PORT
rm -rf "$WORK/genesis" "$LEDGER"; mkdir -p "$WORK"
cd "$PUSHER"
TSX=(node --import tsx)
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

VA=()
for pair in $PAIRS; do
  "$HERE/pyth-mainnet/fetch.sh" "$pair"
  "${TSX[@]}" e2e/genesis.ts "$pair" "$WORK/genesis/$pair" --keep-guardians
  mapfile -t A < "$WORK/genesis/$pair/validator.args"
  VA+=("${A[@]}")
done
solana-test-validator --reset --quiet --ledger "$LEDGER" --bind-address 127.0.0.1 \
  --rpc-port "$RPC_PORT" --faucet-port "${FAUCET_PORT:-19900}" --gossip-port "${GOSSIP_PORT:-18000}" --dynamic-port-range "${DYNAMIC_PORTS:-18001-18100}" \
  "${VA[@]}" > "$WORK/validator.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 90); do solana -u "$RPC" cluster-version > /dev/null 2>&1 && break; sleep 1; done
solana-keygen new --no-bip39-passphrase --silent --force -o "$WORK/payer.json" > /dev/null
solana -u "$RPC" airdrop 100 "$(solana-keygen pubkey "$WORK/payer.json")" > /dev/null
"${TSX[@]}" e2e/receiver-post.ts "$RPC" "$WORK/payer.json" "$WORK" "$FIXTURES" $PAIRS | tee "$WORK/receiver-post.log"
python3 - "$WORK/receiver-post.json" $PAIRS <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
for pair in sys.argv[2:]:
    p = r[pair]
    assert all(p["account"]["checks"].values()), p["account"]
    s = p["executorSizes"]
    assert all(v["tx1"] <= 1232 and v["tx2"] <= 1232 and v["tx2WithTable"] < v["tx2"] for v in s.values()), s
    cu = {k: p[k]["cu"] for k in ("tx1", "post", "closes", "altTx2")}
    print(f"receiver-post: {pair} ok: account {p['account']['address']} (Full, prev {p['account']['prevPublishTime']}); CU {cu}; executor tx2 bytes {{{', '.join(f'{k}: {v['tx2']}/{v['tx2WithTable']} with the table' for k, v in s.items())}}}")
PY
echo "receiver-post: PASS (fixtures in $FIXTURES, report in $WORK/receiver-post.json)"
