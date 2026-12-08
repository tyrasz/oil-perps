#!/usr/bin/env bash
# Boot a live local simulation on localhost (docs/localnet.md):
#   1. a fresh solana-test-validator (ledger under target/localnet-ledger,
#      --limit-ledger-size) with perps-core, mm-registry, orderbook, prop-amm
#      and vamm deployed upgradeable (the local wallet as upgrade authority,
#      as scripts/test-ts.sh does) and the TEST ONLY mock-pyth
#   2. setup.ts: mint, mock-pyth feed, protocol config, the OIL market on
#      SCHEDULE_TEST_HOURLY with its seeded LP pool, venues, funded bot wallets
#   3. the components in LOCALNET_COMPONENTS (default: price keeper bots checker)
# PRICE_SOURCE=pyth (docs/localnet.md#price-sources) loads Pyth's real
# Receiver, push oracle and Wormhole receiver instead of mock-pyth (dumped
# from mainnet once by backend/pusher/e2e/pyth-mainnet/fetch.sh, read only,
# SHA-256 pinned) with a local guardian set at genesis, and starts the mock
# Hermes, backend/pusher and its staleness monitor before setup: the pusher's
# first push creates the feed account the market pins.
# Run scripts/localnet/build.sh first. Stop with scripts/localnet/down.sh.
set -euo pipefail
source "$(dirname "$0")/common.sh"
need solana-test-validator
need solana

for so in perps_core mm_registry orderbook prop_amm vamm $([ "$PRICE_SOURCE" = mock ] && echo mock_pyth); do
  [ -f "$DEPLOY/$so.so" ] || { echo "localnet: $DEPLOY/$so.so is missing: run scripts/localnet/build.sh" >&2; exit 1; }
done
[ -f "$ROOT/target/idl/perps_core.json" ] || { echo "localnet: IDLs missing: run scripts/localnet/build.sh" >&2; exit 1; }
if running validator || solana -u "$RPC_URL" cluster-version >/dev/null 2>&1; then
  echo "localnet: something already serves $RPC_URL; run scripts/localnet/down.sh first" >&2
  exit 1
fi

rm -rf "$LOCALNET_DIR" "$LEDGER"
mkdir -p "$PIDS" "$LOGS"

if [ "$PRICE_SOURCE" = pyth ]; then
  [ -d "$PUSHER_DIR/node_modules" ] || { echo "localnet: run npm ci in backend/pusher first" >&2; exit 1; }
  # Cached under target/pyth-mainnet after the first fetch; checks the pins
  "$PUSHER_DIR/e2e/pyth-mainnet/fetch.sh" pro
  (cd "$PUSHER_DIR" && node --import tsx e2e/genesis.ts pro "$LOCALNET_DIR/pyth")
  mapfile -t ORACLE_ARGS < "$LOCALNET_DIR/pyth/validator.args"
else
  ORACLE_ARGS=(--bpf-program MockPyth11111111111111111111111111111111111 "$DEPLOY/mock_pyth.so")
fi

# Disk: the test validator writes ~0.5 MB of RocksDB a second, mostly the
# code_shred column family (coding shreds, which --limit-ledger-size does not
# count: it counts data shreds, ~5 a slot here), and logs at info (~330 MB an
# hour) into the ledger directory. With the old 50M (or 300k) limit the ledger
# never purged. With 20k it starts purging after ~25 minutes and the SST files
# stay small, but RocksDB keeps its write-ahead logs (*.log, ~350 MB each ~10
# minutes) until every column family has flushed: measured 2026-11-25, the
# ledger grew to ~4.4 GB over the first ~1 h 55 min, then the old logs were
# released (down to ~3.2 GB) and it cycles from there. Keep ~5 GB free for a
# multi-hour run; warn-level logs keep the log file small. Raise LEDGER_LIMIT / VALIDATOR_LOG
# only with disk to spare.
RUST_LOG=${VALIDATOR_LOG:-solana=warn} \
start validator solana-test-validator --reset --quiet \
  --ledger "$LEDGER" --limit-ledger-size "${LEDGER_LIMIT:-20000}" \
  --bind-address 127.0.0.1 --rpc-port "$RPC_PORT" --faucet-port "$((RPC_PORT + 1001))" \
  --upgradeable-program Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS "$DEPLOY/perps_core.so" "$WALLET" \
  --upgradeable-program MMReg11111111111111111111111111111111111111 "$DEPLOY/mm_registry.so" "$WALLET" \
  --upgradeable-program 2XhUqeGhdkhKdZXkjHmMmFMXBJfYVVCbFxKjKqkCdMzt "$DEPLOY/orderbook.so" "$WALLET" \
  --upgradeable-program PropAMM111111111111111111111111111111111111 "$DEPLOY/prop_amm.so" "$WALLET" \
  --upgradeable-program 3Vft6oJxPvHXELuqrPgCdPqJf1LxGpqDxBdqNhJxLZbm "$DEPLOY/vamm.so" "$WALLET" \
  "${ORACLE_ARGS[@]}"

for i in $(seq 1 90); do
  solana -u "$RPC_URL" cluster-version >/dev/null 2>&1 && break
  running validator || { echo "localnet: the validator exited; see $LOGS/validator.log" >&2; exit 1; }
  sleep 1
  [ "$i" = 90 ] && { echo "localnet: validator did not come up" >&2; exit 1; }
done
# Let the first slots land before deploy-time accounts are read
sleep 2

if [ "$PRICE_SOURCE" = pyth ]; then
  # The pusher's fee payer: its own key, holding only SOL (docs/pusher.md#keys)
  mkdir -p "$LOCALNET_DIR/keys"
  solana-keygen new --no-bip39-passphrase --silent --force -o "$LOCALNET_DIR/keys/pusher.json" > /dev/null
  solana -u "$RPC_URL" -k "$WALLET" transfer --allow-unfunded-recipient "$LOCALNET_DIR/keys/pusher.json" 100 > /dev/null
  # The collateral mint's key, made here so the pusher and the monitor know
  # the market's address before setup.ts creates it (setup's namedKey
  # loads this file): both then check the market's own liq_max_age_secs
  # (D57 (2)); the pusher skips the market until it exists
  solana-keygen new --no-bip39-passphrase --silent --force -o "$LOCALNET_DIR/keys/usdc-mint.json" > /dev/null
  COLLATERAL_MINT=$(solana-keygen pubkey "$LOCALNET_DIR/keys/usdc-mint.json")
  OIL_FEED_ID=$(node -e "console.log(require('fs').readFileSync('$ROOT/frontend/src/config/pythFeeds.ts','utf8').match(/OIL: '(?:0x)?([0-9a-f]{64})'/)[1])")
  # A local key, so the bearer-key path is exercised (Hermes' 401 included)
  HERMES_KEY=localnet-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
  start hermes env -C "$PUSHER_DIR" node --import tsx src/mock/hermes.ts \
    --guardians "$LOCALNET_DIR/pyth/guardians.json" --api-key "$HERMES_KEY" --port "$HERMES_PORT" --feed "$OIL_FEED_ID:75:-8"
  start pusher env -C "$PUSHER_DIR" PYTH_PROGRAMS=pro PYTH_API_KEY="$HERMES_KEY" HERMES_URLS="$MOCK_HERMES_URL" \
    RPC_URLS="$RPC_URL,http://localhost:$RPC_PORT" PUSHER_KEYPAIR="$LOCALNET_DIR/keys/pusher.json" MARKET_HOURS=test-hourly \
    PERPS_COLLATERAL_MINT="$COLLATERAL_MINT" \
    POLL_MS="${PUSHER_POLL_MS:-500}" HEARTBEAT_SECS="${PUSHER_HEARTBEAT_SECS:-5}" METRICS_PORT="$PUSHER_METRICS_PORT" MIN_BALANCE_SOL=1 \
    node --import tsx src/main.ts OIL
fi

ts scripts/localnet/src/setup.ts 2>&1 | tee "$LOGS/setup.log"

if [ "$PRICE_SOURCE" = pyth ]; then
  # Independent of the pusher: reads the pinned account and the market.
  # Its alarm line is the liquidation bound (D57 (2)): 15 s by default,
  # lowered to the market's own liq_max_age_secs
  start monitor env -C "$PUSHER_DIR" PYTH_PROGRAMS=pro RPC_URLS="$RPC_URL" MARKET_HOURS=test-hourly \
    MONITOR_MAX_AGE_SECS="${MONITOR_MAX_AGE_SECS:-15}" PERPS_COLLATERAL_MINT="$COLLATERAL_MINT" \
    POLL_MS=2000 METRICS_PORT="$MONITOR_METRICS_PORT" \
    node --import tsx src/monitor.ts OIL
fi

COMPONENTS=${LOCALNET_COMPONENTS-price keeper bots checker}
state() { node -e "console.log(require('$LOCALNET_DIR/state.json')['$1'])"; }
for c in $COMPONENTS; do
  case $c in
    price) start price bash -c "cd '$ROOT' && exec node '$ROOT/node_modules/ts-node/dist/bin.js' -P scripts/localnet/tsconfig.json --transpile-only scripts/localnet/src/price.ts" ;;
    bots) start bots bash -c "cd '$ROOT' && exec node '$ROOT/node_modules/ts-node/dist/bin.js' -P scripts/localnet/tsconfig.json --transpile-only scripts/localnet/src/bots.ts" ;;
    checker) start checker bash -c "cd '$ROOT' && exec node '$ROOT/node_modules/ts-node/dist/bin.js' -P scripts/localnet/tsconfig.json --transpile-only scripts/localnet/src/checker.ts" ;;
    keeper)
      [ -x "$KEEPER_BIN" ] || { echo "localnet: $KEEPER_BIN is missing: run scripts/localnet/build.sh" >&2; exit 1; }
      # The keeper reads a .env from its working directory: run it in LOCALNET_DIR
      start keeper env -C "$LOCALNET_DIR" \
        SOLANA_RPC_URL="$RPC_URL" KEEPER_KEYPAIR="$LOCALNET_DIR/keys/keeper.json" \
        PERPS_PROGRAM_ID=Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS USDC_MINT="$(state mint)" MARKETS=OIL \
        KEEPER_FUNDING_CHECK_SECS="${KEEPER_FUNDING_CHECK_SECS:-5}" \
        KEEPER_LIQUIDATION_CHECK_SECS="${KEEPER_LIQUIDATION_CHECK_SECS:-3}" \
        KEEPER_ADL_CHECK_SECS="${KEEPER_ADL_CHECK_SECS:-5}" \
        KEEPER_POOL_CHECK_SECS="${KEEPER_POOL_CHECK_SECS:-10}" \
        KEEPER_ERROR_BACKOFF_SECS="${KEEPER_ERROR_BACKOFF_SECS:-10}" \
        KEEPER_SETTLE_PERIOD_SECS="${KEEPER_SETTLE_PERIOD_SECS:-120}" \
        RUST_LOG="${KEEPER_LOG:-oil_perps_keeper=info}" "$KEEPER_BIN"
      ;;
    *) echo "localnet: unknown component $c" >&2; exit 1 ;;
  esac
done
echo "localnet: up at $RPC_URL; state $LOCALNET_DIR/state.json; logs $LOGS"
