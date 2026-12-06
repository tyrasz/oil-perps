#!/usr/bin/env bash
# Fetch Pyth's Solana programs and the accounts they need from mainnet, once,
# into a gitignored cache (docs/pusher.md#pyth-programs-on-localnet). READ ONLY:
# `solana program dump` and `solana account` (getAccountInfo) are the only
# calls made; nothing is signed or sent.
#
#   backend/pusher/e2e/pyth-mainnet/fetch.sh [pro|legacy|all]   (default all)
#   UPDATE_PINS=1 .../fetch.sh                                   rewrite pins.sha256
#
# Per pair: the Receiver, the push oracle and the Wormhole receiver (ELF
# dumps), the Receiver config, its treasury 0, and Wormhole's bridge config
# and current guardian set. The files land in $PYTH_CACHE (default
# target/pyth-mainnet) and their SHA-256s must match pins.sha256 (committed):
# a mismatch means a program or governed account changed on mainnet since the
# pins were taken, so the change is visible, not silently tested.
# The treasury is a plain lamport account that changes with every fee, so
# only its owner and size are checked.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
CACHE=${PYTH_CACHE:-$ROOT/target/pyth-mainnet}
MAINNET=${MAINNET_RPC:-https://api.mainnet-beta.solana.com}
WHICH=${1:-all}
mkdir -p "$CACHE"

# Program ids: frontend/src/config/pythFeeds.ts (PYTH_PROGRAM_SETS)
pair() {
  case $1 in
    pro) echo rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp pyt2F414BA6dPttK6RddPZUdHfapoBN24GL5wbrPCou HDw2E7P8X1SkCyjvoGsfBGAVUutKcj874bXjHrpVYrVL ;;
    legacy) echo rec5EKMGg6MxZYaMdyBfgwp4d5rB9T1VQH5pJv5LtFJ pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT HDwcJBJXjL9FpJ7UBsYBtaDjsBUhuLCUYoz3zr8SWWaQ ;;
    *) echo "fetch: unknown pair $1" >&2; exit 2 ;;
  esac
}
pda() { node "$HERE/pda.js" "$@"; }
account() {
  [ -s "$CACHE/$1.json" ] || solana -u "$MAINNET" account "$1" --output json -o "$CACHE/$1.json" > /dev/null
}

pairs=$WHICH; [ "$WHICH" = all ] && pairs="pro legacy"
for p in $pairs; do
  read -r REC PUSH WH < <(pair "$p")
  for prog in "$REC" "$PUSH" "$WH"; do
    [ -s "$CACHE/$prog.so" ] || solana -u "$MAINNET" program dump "$prog" "$CACHE/$prog.so" > /dev/null
  done
  CONFIG=$(pda config "$REC"); TREASURY=$(pda treasury "$REC"); BRIDGE=$(pda bridge "$WH")
  account "$CONFIG"; account "$TREASURY"; account "$BRIDGE"
  GS=$(pda guardian-set "$WH" "$CACHE/$BRIDGE.json")
  account "$GS"
  node -e '
    const [cache, pair, rec, push, wh, config, treasury, bridge, gs] = process.argv.slice(1);
    require("fs").writeFileSync(`${cache}/${pair}.json`, JSON.stringify({ receiver: rec, pushOracle: push, wormhole: wh, config, treasury, bridge, guardianSet: gs }, null, 1) + "\n");
  ' "$CACHE" "$p" "$REC" "$PUSH" "$WH" "$CONFIG" "$TREASURY" "$BRIDGE" "$GS"
  echo "fetch: $p -> $CACHE/$p.json"
done

# Pins: the ELF dumps and the data of the governed accounts
node "$HERE/pins.js" "$CACHE" "$HERE/pins.sha256" ${UPDATE_PINS:+--update} $pairs
