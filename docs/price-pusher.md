# Price pusher

`scripts/price-pusher` keeps every market's Pyth feed account fresh. Each market pins the push oracle's shard-0 `PriceUpdateV2` account for its feed id ([lp-pool.md](lp-pool.md) D47, D51). Pyth sponsors only XAU/USD among the market feeds, and only every 30–60 s (D53), so the protocol pushes all of them itself. This is the launch requirement in §18 #19 and #21. Decisions are in D54.

## Running it

```sh
cd scripts/price-pusher
npm ci --ignore-scripts
PYTH_PROGRAMS=pro PYTH_API_KEY=... RPC_URLS=https://rpc-a,https://rpc-b \
  PUSHER_KEYPAIR=~/pusher.json npm start            # every commodity with a feed id
npm start -- --once GOLD OIL                        # one pass, two markets
npm start -- --dry-run                              # read and decide, never sign or send
```

| Variable | Default | |
|---|---|---|
| `PYTH_PROGRAMS` | (required) | `pro` or `legacy`: the program pair the markets pin (§18 #18) |
| `PYTH_API_KEY` | (required) | Hermes refuses requests without one since 2026-08-26; sent as `Authorization: Bearer` |
| `HERMES_URL` | `https://hermes.pyth.network` | `https://pyth.dourolabs.app/hermes` serves the same API |
| `RPC_URLS` | mainnet-beta | comma-separated. The first one reads and confirms; every one gets each transaction |
| `PUSHER_KEYPAIR` | `ANCHOR_WALLET`, then `~/.config/solana/id.json` | fee payer only: it holds no perps-core role |
| `DEVIATION_BPS` | 10 | push when Hermes has moved this far from the stored price; at most 10 |
| `HEARTBEAT_SECS` | 10 | push when the stored update is this old; at most 10 |
| `LAG_ALERT_BPS` | 10 | log a `lag` event past this |
| `POLL_MS` | 1000 | loop period |
| `PRIORITY_FEE` | 50000 | compute-unit price, micro-lamports |
| `MIN_BALANCE_SOL` | 0.5 | log `lowBalance` below this |

Each pass does the following:

1. Reads the latest Hermes prices and the accounts.
2. Decides per feed (`src/policy.ts`):
   - **missing** account: push. The first push creates it, and `initialize_market` needs it to exist.
   - Hermes **not newer** than the account: skip. The market is closed, or Hermes is behind. The push oracle would refuse the update anyway.
   - Otherwise, **deviation** ≥ `DEVIATION_BPS` or **heartbeat** age ≥ `HEARTBEAT_SECS`: push.
3. Fetches the signed update for the feeds that are due and posts it with Pyth's SDK (`@pythnetwork/pyth-solana-receiver`, `addUpdatePriceFeed` on shard 0). The SDK closes the encoded-VAA account to reclaim its rent.
4. Sends the transactions in order to every RPC, rebroadcasting until the first RPC confirms.

Before pushing, it checks that its derived address matches the SDK's. It never pushes over an account that perps-core would refuse (wrong owner, not a `PriceUpdateV2`, another feed id); it logs `badAccount` instead.

Output is one JSON object per line. The events are `start`, `due`, `pushed`, `lag`, `noHermesPrice`, `badAccount`, `lowBalance`, `error` and `fatal`.

## Operating it

- **Pause on `lag`.** A `lag` event means the stored price is at least `LAG_ALERT_BPS` from Hermes while Hermes is newer. §18 #21 asks for the market to be paused while the lag lasts. The pusher holds no role and does not pause anything; the guardian lag watcher (below) does.
- **Run more than one.** Run at least two pushers, on different hosts with different RPC sets. A push of an update that has already landed is refused by the push oracle, so duplicates cost only fees.
- **Fees.** Each push posts a VAA and verifies it (about 87k CU on mainnet), then updates each due feed (about 27k CU each). With a 10 s heartbeat, five markets are pushed at least 6 times a minute while they are open.

## Guardian lag watcher

`src/watcher.ts` pauses a market whose pinned feed has lagged Hermes for a few seconds in a row (D55). Run it separately from the pusher, on another host with other RPCs: the pusher failing is what it watches for.

```sh
PERPS_COLLATERAL_MINT=<mint> GUARDIAN_KEYPAIR=~/guardian.json PYTH_API_KEY=... \
  RPC_URLS=https://rpc-c,https://rpc-d npm run watch            # every commodity with a feed id
npm run watch -- --dry-run GOLD                                  # logs wouldPause, never signs
```

| Variable | Default | |
|---|---|---|
| `PERPS_COLLATERAL_MINT` | (required) | the markets' collateral mint, a seed of each market's address |
| `GUARDIAN_KEYPAIR` | (required, except `--dry-run`) | the protocol guardian's key. The admin key also works, with an `adminKey` warning; any other key is refused at start |
| `PYTH_API_KEY`, `HERMES_URL`, `RPC_URLS` | as above | |
| `LAG_BPS` | 10 | lagging = Hermes newer than the stored update and at least this far from it |
| `PAUSE_AFTER_SECS` | 5 | pause after lagging this long in a row; at most 60 |
| `POLL_MS` | 1000 | loop period |
| `PERPS_PROGRAM_ID` | `Fg6Pa…` | |

How it decides:

1. Each pass reads each market and watches what the market pins: its feed account, feed id and oracle program, so a rotation is followed.
2. For each feed, it compares the account with Hermes.
3. One reading that is not lagging restarts the count. So does one that cannot be made: Hermes down, or the account missing or unusable. The watcher pauses on evidence, never on a missing reading. If Hermes is down, nobody can push a newer price either, and a stale account already fails closed in `read_price`.
4. Paused and settled markets are skipped until the admin resumes them.

What a pause does: `pause_market` stops new positions and LP deposits. Closes, liquidations, funding and LP withdrawals continue. The watcher cannot unpause. Resuming is the admin's `update_market_config`, once the pusher is healthy again.

Events: `watchStart`, `watching`, `lagging` (each pass during a run), `paused` (with the prices, publish times, seconds lagged and the signature), `wouldPause` (dry run), `marketPaused`, `marketSettled`, `noMarket`, `unknown` (why a reading could not be made, when the reason changes), `hermesError`, `adminKey`, `error`, `fatal`.

The guardian key sits hot on the watcher's host. Leaked, it lets someone pause every market, but it cannot move funds, change parameters or unpause.

## Tests

- `npm run typecheck && npm run selftest` (CI job `price-pusher`), 13 tests:
  - the pusher's and the watcher's decisions;
  - their configuration;
  - the watcher's account offsets and discriminators, computed from the committed IDL.
- `e2e/run.sh` (by hand, needs the Agave 4.4.1 CLI) checks the push path end to end without a Hermes key:
  - It starts `solana-test-validator` with the pro-compatible Receiver, push oracle and Wormhole, the guardian set, the Receiver config and the treasury, all cloned from mainnet over read-only RPC.
  - `e2e/fake-hermes.js` serves a real signed XAU/USD update. `e2e/rebuild-update.py` rebuilt it from a mainnet push-oracle transaction: the Wormhole VAA and the Merkle proof of the price message.
  - It checks that:
    - the first run creates the GOLD market's account (`csXV1aFF…`) with the update's price;
    - a second run sends nothing;
    - a wrong key gets a 401 and sends nothing.
- `e2e/watcher.sh` (by hand) runs the watcher against the SBF perps-core on the same localnet. It needs `target/deploy/perps_core.so` and the root `npm ci`.
  - The pusher creates the GOLD feed account. `e2e/perps-setup.js` creates the config (a separate guardian key) and a GOLD market pinned to it.
  - It checks that:
    - with Hermes serving the same update, 8 s of watching does not pause;
    - with Hermes 1% higher and 5 s newer, the watcher pauses after `PAUSE_AFTER_SECS` (2 s) with the guardian key, and the market reads `is_paused`;
    - a key that is neither guardian nor admin is refused at start.
- The account the real push oracle wrote in that run is the perps-core fixture `tests/fixtures/localnet_pusher_xau_usd_pro.bin`. A GOLD market opens and closes on it (`tests/oracle/mainnet.rs`).
