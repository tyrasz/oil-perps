# Price pusher

`backend/pusher` keeps every market's Pyth feed account fresh, watches that it stays fresh, and pauses a market whose feed lags. Each market pins the push oracle's shard-0 `PriceUpdateV2` account for its feed id ([lp-pool.md](lp-pool.md) D47, D51). On mainnet, Pyth sponsors only XAU/USD among the market feeds, every 30–60 s; OIL (WTI1M), NATGAS (HHGAS1M) and COPPER have no account at all (D53, re-read 2026-12-05). So the protocol pushes every feed itself: §18 #19 and #21 make that a launch requirement. Decisions are D54 (first pusher), D55 (lag watcher) and D56 (this service).

Contents: [architecture](#architecture), [configuration](#configuration), [triggers](#triggers), [liquidation bound](#liquidation-bound), [market hours](#market-hours), [hermes](#hermes), [sending](#sending), [metrics](#metrics), [monitor](#monitor), [guardian lag watcher](#guardian-lag-watcher), [keys](#keys), [deploying](#deploying), [failure modes and runbook](#failure-modes-and-runbook), [costs](#costs), [the price-selection caveat](#the-price-selection-caveat), [step 0: timing measurements](#step-0-timing-measurements), [tests](#tests), [Pyth programs on localnet](#pyth-programs-on-localnet), [going live](#going-live).

## Architecture

```
 Hermes (one or more, bearer key) ──► pusher ──► RPC A ┐
                                       │   └───► RPC B ┼─► Wormhole receiver: post + verify VAA
                                       │   └─► (Jito)  ┘   push oracle → Receiver: update shard-0 PDA
                                       └─ /health, /metrics
 monitor (another host, other RPCs) ──► reads the PDAs ──► alarm when stale
 lag watcher (guardian key) ─────────► reads markets + Hermes ──► pause_market
```

Three processes, one package:

| | what | key | file |
|---|---|---|---|
| **pusher** | posts Hermes updates to the pinned accounts | a hot fee payer (SOL only) | `src/main.ts` |
| **monitor** | alarms when a pinned account is stale, missing or unusable | none | `src/monitor.ts` |
| **lag watcher** | pauses a market whose account lags Hermes | the guardian | `src/watcher.ts` (D55) |

**Engine.** Two candidates were weighed:

- Pyth's own `@pythnetwork/price-pusher` (13.2.0, Solana mode). It is a multi-chain service, and its Solana mode knows nothing of our markets, our feed table or §18 #21's bounds. It carries every chain's dependencies.
- A lean in-repo service on `@pythnetwork/pyth-solana-receiver` 0.17.0. It uses `addUpdatePriceFeed`, which goes to the push oracle on shard 0.

We chose the in-repo service. It takes the feed ids, the program pair and the address derivation from the same table as the deploy scripts (`frontend/src/config/pythFeeds.ts`). It checks its derivation against the SDK's, enforces §18 #21's bounds, refuses accounts perps-core would refuse, and exposes the metrics this runbook uses. The SDK still does the VAA posting and verification, which is the part a reimplementation would get wrong. The Hermes client is our own small one (`src/hermes.ts`, plain `fetch`): it handles several endpoints, the bearer key, and a fatal 401.

One pass of the pusher (every `POLL_MS`):

1. Read Hermes' latest parsed prices for every feed and, in one `getMultipleAccounts`, the pinned accounts and the Clock sysvar, in parallel.
2. Per feed: classify the account (`missing`, or `bad`: wrong owner, not Full, another feed id, so never pushed over), the session (`closed`, `live`, `stalled`) and decide ([triggers](#triggers)).
3. For the feeds due: fetch the signed update for just those feeds, build with the SDK (VAA post + verify, one `update_price_feed` per feed, close the encoded VAA), sign and [send](#sending).
4. Read back each transaction's compute units and fee for the metrics.

## Configuration

Commodities come from the command line, else every one with a feed id in `frontend/src/config/pythFeeds.ts`.

| Variable | Default | |
|---|---|---|
| `PYTH_PROGRAMS` | (required) | `pro` (`rec2HHDD…` / `pyt2F414…`) or `legacy` (`rec5EKMG…` / `pythWSns…`): the pair the markets pin. No default (§18 #18) |
| `PYTH_API_KEY` | (required; optional with `--dry-run`) | sent as `Authorization: Bearer` |
| `HERMES_URLS` | `https://hermes.pyth.network` | comma-separated, tried in order from the last good one (`HERMES_URL` also read) |
| `RPC_URLS` | mainnet-beta | comma-separated: reads fail over; every one gets each transaction |
| `JITO_URL`, `JITO_TIP_LAMPORTS` | none, 0 | an extra send-only endpoint, and a tip transfer in the first transaction of each push |
| `PUSHER_KEYPAIR` | `ANCHOR_WALLET`, then `~/.config/solana/id.json` | the fee payer ([keys](#keys)) |
| `HEARTBEAT_SECS` | 5 | push when the stored update is this old by the cluster clock; at most 10 (§18 #21), and with `PUSH_LATENCY_SECS` and the keeper's 2 s guard within the default `liq_max_age_secs`, 15 s ([liquidation bound](#liquidation-bound)) |
| `PUSH_LATENCY_SECS` | 3 | the time a heartbeat push takes to land once due (a poll, Hermes, confirmation), budgeted against `liq_max_age_secs`; at most 30 |
| `PERPS_COLLATERAL_MINT` | none | the markets' collateral mint: with it the pusher also reads each commodity's market and checks the policy against its own `liq_max_age_secs` (an alarm, not an exit) |
| `PERPS_PROGRAM_ID` | `Fg6Pa…` | with `PERPS_COLLATERAL_MINT` |
| `DEVIATION_BPS` | 10 | push when Hermes moved this far from the stored price; at most 10 |
| `CONF_CHANGE_BPS` | 5 | push when conf/price moved this many bps |
| `LAG_ALERT_BPS` | 10 | log `lag` (warn) past this (at least `DEVIATION_BPS`) |
| `LAG_ALARM_SECS` | 10 | a lag lasting this long is `lagPersistent` (alarm): pushes are not landing |
| `MARKET_HOURS` | `cme` | `cme`, `test-hourly` (localnet) or `always` |
| `STALL_ALERT_SECS` | 30 | in session, Hermes not advancing this long is `hermesStalled` |
| `POLL_MS` | 1000 | at most the heartbeat |
| `PRIORITY_FEE` | dynamic | a fixed compute-unit price (micro-lamports) instead of the dynamic one |
| `PRIORITY_FEE_MIN` / `_MAX` / `_PERCENTILE` | 1000 / 200000 / 75 | the dynamic price: this percentile of `getRecentPrioritizationFees` on the feed accounts, clamped |
| `CU_MARGIN` | 1.3 | multiplier on the SDK's compute budgets (+1000 CU a transaction; [sending](#sending)) |
| `MIN_BALANCE_SOL` | 0.5 | `lowBalance` alarm below this |
| `METRICS_HOST`, `METRICS_PORT` | 127.0.0.1, 9464 | `/health`, `/metrics` (0 = off) |

Flags: `--once` (one pass, exit 1 if it failed), `--dry-run` (read, decide and build transactions; no key is loaded, nothing is signed or sent).

Exit codes: 0 stopped (SIGTERM/SIGINT, or `--once`), 1 fatal, 2 configuration (the environment only: a policy that cannot keep a market at the default `liq_max_age_secs`), 3 Hermes refused the API key. systemd does not restart 2 or 3. A market whose own bound the policy cannot keep is never an exit ([liquidation bound](#liquidation-bound)).

## Triggers

`src/policy.ts`, per feed, in this order:

1. **missing** account: push. The first push creates it, and `initialize_market` needs it.
2. Hermes **not newer** than the account: never push. Off hours Hermes repeats the last update, and the push oracle skips an update that is not newer anyway. The transaction would succeed, change nothing and cost the fee ([tests](#tests), step 5).
3. **deviation** ≥ `DEVIATION_BPS` (integer bps of the stored price, rounded up, across exponents).
4. **confidence**: conf/|price| differs from the stored ratio by ≥ `CONF_CHANGE_BPS`. perps-core refuses a price whose ratio is above the market's `max_confidence_bps`, so a widening band matters even on a flat price.
5. **heartbeat**: the stored update is ≥ `HEARTBEAT_SECS` old by the cluster clock (`Clock::unix_timestamp`, from the Clock sysvar read with the accounts). That is the clock perps-core ages a price by; wall time runs about a second ahead of it (D57 (3)). If an RPC returns no Clock sysvar, the pass falls back to wall time and logs a `warn` once.

Every due feed goes into one push: one VAA serves them all ([costs](#costs)).

## Liquidation bound

Since D57 (2), `liquidate` and `adl` read the pinned price only while it is at most the market's `liq_max_age_secs` old (15 s by default, 1 to 60), where every other read allows `MAX_PRICE_AGE_SECS` (60 s). They also refuse a price published before the position's last fill (`OraclePriceBeforeFill`).

The Rust keeper's liquidator (`backend/keeper`) runs every 3 s. It skips a pass, with a warning, once the pinned price's age plus 2 s of landing time (`LIQ_AGE_GUARD_SECS`) is past `liq_max_age_secs`, so it does not send liquidations that would land on a stale price; the ADL loop does the same. It also leaves out positions whose last fill is newer than the pinned price, and treats `StaleOraclePrice` and `OraclePriceBeforeFill` refusals as transient: the next push lifts them.

A quiet feed is pushed once it is `HEARTBEAT_SECS` old, and the push lands `PUSH_LATENCY_SECS` or so later, so the pinned price gets up to `HEARTBEAT_SECS + PUSH_LATENCY_SECS` old. That age plus the keeper's 2 s must stay within `liq_max_age_secs`; otherwise the keeper sits idle, and past the bound liquidations fail `StaleOraclePrice`, for part of every quiet cycle. The defaults leave 5 s of margin: 5 + 3 + 2 = 10 s against 15 s. The on-chain age reached 8.9 s in D56's live run. `KEEPER_LIQ_AGE_GUARD_SECS` in `src/policy.ts` mirrors the keeper's constant, and the self-test pins it to the keeper's source.

`checkPolicy` enforces it:

- **At configuration, always:** against the default 15 s, the bound `initialize_market` writes. A policy that fails is a configuration error: exit 2.
- **With `PERPS_COLLATERAL_MINT`:** the pusher also reads each commodity's market (`Market.liq_max_age_secs`, byte 447; 0 reads as 15, as on chain) at its first pass and every minute after. A market whose bound the policy cannot keep is an alarm, at start as later: the pusher logs `liqAgeTooShort` (alarm) and sets `pusher_market_liq_age_too_short{feed}`, then `liqAgeOk` once it is fixed. It keeps pushing every feed, that market's included. An exit would not help: the admin can lower a bound at any time, systemd does not restart an exit 2, and a pusher that stayed down after its next restart would leave every market's price stale. A market not created yet is skipped. The bound is in `/health` (`liqMaxAgeSecs`, `liqAgeTooShort`) and `/metrics`.
- **Without it:** the pusher logs `liqAgeUnchecked` (warn) at start.

## Market hours

Every market feed trades on Pyth's CME Globex schedule, which is perps-core's `SCHEDULE_CME_GLOBEX`: Sun 18:00 to Fri 17:00 ET, with a daily 17:00–18:00 break. Outside the session Pyth publishes nothing new, so Hermes' publish time stops advancing. The pusher then pushes nothing (rule 2) and logs one `marketClosed`, not an alarm. In session, Hermes not advancing for `STALL_ALERT_SECS` is `hermesStalled`, which is an alarm. The pusher still pushes anything newer whatever the schedule says, for example on a holiday the schedule does not model, so the schedule only decides what counts as an incident.

## Hermes

Hermes requires a Pyth API key for `/v2/updates/price/*` since 2026-08-26 (D53). `src/hermes.ts` behaves as follows:

- It sends the key as a bearer token.
- A **401 or 403 is fatal.** The pusher logs `hermesAuth`, says which endpoint refused and why (no key sent, or the key was refused), and exits 3. systemd does not restart it (`RestartPreventExitStatus=2 3`), because a bad key does not fix itself.
- Other failures fail over to the next endpoint: network errors, timeouts (5 s), 429 and 5xx. When every endpoint fails, the pass fails, and the loop backs off exponentially with jitter. The backoff starts at `POLL_MS` and is capped at the heartbeat, so even a Hermes outage is retried every few seconds, well inside the 60 s age limit.

## Sending

`src/rpc.ts` handles reads and sends:

- **Reads** go to the first RPC that answers, starting from the last good one.
- **Sends** go to every RPC (and `JITO_URL`). A preflight failure on the first RPC is final.
- **Rebroadcast** is every 2 s, until one RPC reports the transaction confirmed or failed, or 60 s pass. The transactions of one push go in order, because the VAA must be posted before the updates that read it.
- **Priority fee:** dynamic and capped ([configuration](#configuration)).
- **Compute budget:** every transaction carries an explicit limit, the SDK's per-instruction budget × `CU_MARGIN` + 1000. The SDK's own tight budgets fail in practice. VAA verification is budgeted 85,000 CU and measured 83,600, and about 87k on mainnet (D54). A close-only transaction gets 1,500 for 1,265 CU of close plus the two compute-budget instructions. Both failed with `ComputationalBudgetExceeded` in the end-to-end run before the margin was added, and the second left the encoded VAA open (its rent not reclaimed).
- **Encoded VAAs** are closed in the same push, so their rent (about 0.0032 SOL each) comes back. The end-to-end test checks that none is left open.

## Metrics

`GET /health` returns 200 while the last pass finished within max(15 s, 5 polls) and nothing is fatal, else 503. Its JSON body has each feed's state, on-chain age, market `liqMaxAgeSecs` (null until read) and `liqAgeTooShort`, last push and consecutive failures, plus the balance.

`GET /metrics` (Prometheus):

| metric | |
|---|---|
| `pusher_feed_onchain_age_seconds{feed}` | the cluster clock − the account's publish time, the age perps-core sees. **Alert** when it exceeds the market's `liq_max_age_secs` (15 s) in session: liquidations stop there |
| `pusher_feed_onchain_age_max_seconds{feed}` | the largest seen in session since start |
| `pusher_feed_hermes_age_seconds{feed}` | now − Hermes' latest publish time |
| `pusher_feed_state{feed,state}` | one-hot: live, closed, stalled, missing, bad, unknown. **Alert** on stalled, missing, bad |
| `pusher_feed_last_push_timestamp_seconds{feed}` | |
| `pusher_pushes_total{feed,reason}`, `pusher_push_failures_total{feed}` | **alert** on a rising failure rate |
| `pusher_push_batches_total`, `pusher_transactions_total` | |
| `pusher_compute_units_total`, `pusher_fee_lamports_total`, `pusher_transaction_bytes_total` | cost per push = these / batches |
| `pusher_last_push_latency_ms`, `pusher_priority_fee_micro_lamports` | |
| `pusher_balance_sol`, `pusher_balance_low` | **alert** on low |
| `pusher_hermes_errors_total`, `pusher_rpc_errors_total`, `pusher_last_tick_timestamp_seconds` | |
| `pusher_market_liq_max_age_seconds{feed}` | the market's `liq_max_age_secs`, with `PERPS_COLLATERAL_MINT` ([liquidation bound](#liquidation-bound)) |
| `pusher_market_liq_age_too_short{feed}` | 1 while the policy cannot keep that bound. **Alert** on 1 |

Logs are one JSON object per line, `{t, level, event, …}`. `level` is `info`, `warn` (degraded, retrying) or `alarm` (page someone): `fatal`, `hermesAuth`, `lowBalance`, `hermesStalled`, `badAccount`, `pushFailing` (3 failures in a row), `lagPersistent`, `stale`, `liqAgeTooShort`. Other events: `lag` (warn: Hermes newer and past `LAG_ALERT_BPS`, normal for a pass before a push), `liqAgeUnchecked` (warn), `liqAgeOk`, `start`, `pushed` (signatures, bytes, CU, fee, latency), `dryRun`, `marketClosed`, `marketLive`, `feedMissing`, `pushFailed`, `error`, `signal`, `stop`.

## Monitor

`src/monitor.ts` raises an alarm when a pinned account is older than its line in session, or is missing, or is unusable. The line is `MONITOR_MAX_AGE_SECS` (default 15, the default `liq_max_age_secs`; under 60), where liquidations and ADL stop. With `PERPS_COLLATERAL_MINT` (and `PERPS_PROGRAM_ID`) it also reads each commodity's market every pass, and a market's own `liq_max_age_secs` lowers that feed's line. The age is measured by the cluster clock, the Clock sysvar read in the same `getMultipleAccounts` as the accounts, which is the clock perps-core and the pusher use; without a Clock sysvar it falls back to wall time and logs a `warn` once. It holds no key and does not use Hermes, so it keeps working when the pusher, its host, its key or its RPCs fail. Run it on another host with other RPC providers. Alarms go to the log (`stale`, level `alarm`), `/metrics` (`pyth_feed_alarm{feed}`, `pyth_feed_onchain_age_seconds{feed}`, and the line in `pyth_feed_max_age_seconds{feed}`) and optionally `ALARM_WEBHOOK_URL`. `--once` exits 1 on any alarm, for cron. A closed market never raises an alarm: its feed is meant to be old.

```sh
PYTH_PROGRAMS=pro RPC_URLS=https://rpc-c,https://rpc-d npm run monitor
PYTH_PROGRAMS=pro npm run monitor -- --once GOLD          # exit 1 if stale
```

## Guardian lag watcher

`src/watcher.ts` pauses a market whose pinned feed has lagged Hermes for a few seconds in a row (D55). Run it apart from the pusher, on another host with other RPCs: the pusher failing is what it watches for. It shares the pusher's Hermes client (several endpoints; a 401 is fatal) and its multi-RPC sender.

```sh
PERPS_COLLATERAL_MINT=<mint> GUARDIAN_KEYPAIR=~/guardian.json PYTH_API_KEY=... \
  RPC_URLS=https://rpc-c,https://rpc-d npm run watch            # every commodity with a feed id
npm run watch -- --dry-run GOLD                                  # logs wouldPause, never signs
```

| Variable | Default | |
|---|---|---|
| `PERPS_COLLATERAL_MINT` | (required) | the markets' collateral mint, a seed of each market's address |
| `GUARDIAN_KEYPAIR` | (required, except `--dry-run`) | the protocol guardian's key. The admin key also works, with an `adminKey` warning; any other key is refused at start |
| `PYTH_API_KEY`, `HERMES_URLS`, `RPC_URLS` | as above | |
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

## Keys

- **Pusher fee payer:** a dedicated hot key holding only SOL, a few days of fees (see [costs](#costs)), topped up by hand or by a separate funding job. It signs nothing but push transactions, holds no perps-core role and no USDC, and is never the admin, the guardian, the upgrade authority or a treasury. Leaked, it can spend its own SOL on pushes, nothing more. A thief cannot even push a false price, since every update must carry a guardian-signed VAA. Keep it in a file readable only by the service user (`0400`), outside the repository. Rotating it is a restart with a new file.
- **Monitor:** no key.
- **Lag watcher:** the guardian key, which can pause and do nothing else (D55). It lives on a different host from the pusher.
- **Admin:** cold and never on these hosts.
- **Pyth API key:** in the environment file (`0600`), never in the repository or a command line.

## Deploying

`backend/pusher/deploy/` contains:

| file | |
|---|---|
| `Dockerfile`, `build-image.sh` | the image, built from the eight files and directories it needs, not the repository (`target/` is many GB). Entry: `node --import tsx src/main.ts`; `… src/monitor.ts` for the monitor. Not built here (no Docker daemon in the build environment); the same file set with `NODE_ENV=production npm ci` was run and both entry points started |
| `oil-perps-pusher.service`, `oil-perps-feed-monitor.service` | systemd units: restart always, except on exit 2 or 3; SIGTERM with a 90 s stop timeout; read-only system, no home |
| `pusher.env.example`, `monitor.env.example` | |

Run at least two pushers: on different hosts, with different RPC sets, and with **different keys**, so neither can drain the other's balance. A push that loses the race is skipped by the push oracle, so a duplicate costs only its fee. Run the monitor and the lag watcher on a third host.

## Failure modes and runbook

| symptom | likely cause | action |
|---|---|---|
| exit 3, `hermesAuth` | API key missing, wrong, revoked or out of quota | fix `PYTH_API_KEY`, `systemctl restart`. Until then every market goes stale within 60 s and fails closed (`StaleOraclePrice`); the watcher pauses lagging markets |
| `hermesStalled` in session | Pyth halted the feed, or Hermes is behind | check another Hermes endpoint and Pyth status. Nothing to push; perps-core fails closed after 60 s |
| `error` / `pusher_hermes_errors_total` rising | Hermes outage | it fails over and backs off on its own; add an endpoint if one is persistently bad |
| `pushFailing`, `pushFailed` with a program error | the transaction failed on chain | read the error. `ComputationalBudgetExceeded`: raise `CU_MARGIN`. `InsufficientFunds`: fund the key |
| `pushFailed` "not confirmed in 60000 ms" | congestion or a bad RPC | raise `PRIORITY_FEE_MAX`, add an RPC or `JITO_URL` |
| `lowBalance` | fee payer low | top it up (a day of fees is in [costs](#costs)) |
| `badAccount` | the pinned address holds something perps-core would refuse | do not push over it; investigate the account and the program pair. A misconfigured `PYTH_PROGRAMS` shows as every feed `missing` instead |
| monitor `stale` with the pusher healthy | the pusher pushes another pair, or its RPCs are partitioned | compare the pusher's `start` accounts with the markets' pinned ones |
| `lagPersistent` | stored price ≥ `LAG_ALERT_BPS` from a newer Hermes for `LAG_ALARM_SECS` | pushes are not landing: see `pushFailed`. The lag watcher pauses the market after its own delay |
| exit 2 with `heartbeat … must stay within a market at the default's liq_max_age_secs` | `HEARTBEAT_SECS + PUSH_LATENCY_SECS` + 2 is over 15 s | lower `HEARTBEAT_SECS` (or, if pushes land faster, `PUSH_LATENCY_SECS`) in the environment file, then restart ([liquidation bound](#liquidation-bound)) |
| `liqAgeTooShort` (the pusher keeps running) | the admin set a market's `liq_max_age_secs` below `HEARTBEAT_SECS + PUSH_LATENCY_SECS` + 2: the keeper skips part of every quiet cycle on that market | lower `HEARTBEAT_SECS` (or `PUSH_LATENCY_SECS`) and restart, or have the admin raise the bound ([liquidation bound](#liquidation-bound)) |

Restart safety: the pusher holds no state. A restart reads the accounts and Hermes again; the worst case is one duplicate push, which the push oracle skips.

## Costs

The figures below were measured on localnet with Pyth's real programs and mainnet-shaped updates: a VAA with 3 signatures from a 5-key guardian set (as mainnet's are) and 12-node Merkle proofs (as mainnet's are). No address lookup table was used. Fees assume 5,000 lamports a signature, a priority price of `P` micro-lamports per CU, and the Receiver's update fee of 0 (read from both mainnet configs).

| feeds in one push | transactions | bytes | CU used | signatures | base fee (lamports) | CU limit bid |
|---|---|---|---|---|---|---|
| 1 | 2 (VAA post + verify; update + close) | ~1,620 | ~120k | 3 | 15,000 | ~197k |
| 2 | 3 | ~2,260 | ~151k | 4 | 20,000 | ~276k |
| 5 | 4 | ~4,060 | ~249k | 5 | 25,000 | ~511k |

- **Feeds per transaction:** 2 `update_price_feed`s with 12-node proofs fill a transaction (1,218 of 1,232 bytes). The VAA post and verify take a transaction of their own.
- **Rent locked:** each feed account is 134 bytes, 0.00182352 SOL. It is paid by the first push and stays locked; push-oracle accounts are never closed.
- **Rent reclaimed:** the encoded VAA (about 338 bytes, about 0.0032 SOL) is opened and closed within each push. A push in flight needs that much SOL above the fees.
- **Per feed per day,** pushing on the heartbeat alone through a 23-hour CME session day, the feed pushed on its own:

| heartbeat | pushes/day | P = 0 | P = 10,000 | P = 50,000 | P = 200,000 (the cap) |
|---|---|---|---|---|---|
| 5 s | 16,560 | 0.248 SOL | 0.281 | 0.411 | 0.901 |
| 10 s | 8,280 | 0.124 | 0.141 | 0.206 | 0.451 |

With all five feeds batched on one heartbeat, a push costs 25,000 lamports + 0.511·P, i.e. 5,000 + 0.102·P per feed: 0.083 SOL per feed per day at 5 s with P = 0, 0.10 at P = 10,000 and 0.42 at the cap. Deviation and confidence triggers add pushes on volatile days; they usually fall on the heartbeat anyway. A week is about 5 such days. Two pushers on separate keys double the spend, less the duplicates the push oracle skips.

## The price-selection caveat

Anyone can push a newer signed Hermes update into a market's pinned feed. A trader who knows a newer price than the stored one can trade at the stored price and then push the newer one. A liquidator can pick the update in (stored, now] that hurts a position most. perps-core bounds a trade's price by `MAX_PRICE_AGE_SECS` (60 s, §18 #21), and a liquidation's or ADL's by the market's `liq_max_age_secs` (15 s) and the position's last fill (D57 (2)). `PositionLiquidated` carries the `publish_time` of the update used, so the choice can be measured.

The pusher **narrows** the window: the stored price is at most one heartbeat (5 s) plus one confirmation behind, and within `DEVIATION_BPS` of Hermes. It does **not close** it: a move faster than the pusher's poll plus confirmation (about 1–2 s on localnet, more on mainnet) still leaves an edge, and anyone can still choose which signed update in the window to push. Closing it needs an on-chain change: the delayed orders (D57), which fill each order at the first update published after its commit.

## Step 0: timing measurements

The delayed orders (lp-pool.md D57) fill each order at the one update with `prev_publish_time < t* ≤ publish_time ≤ t* + publish_window`, where `t* = max(t_c, p_c) + min_delay` (`src/timing.ts` mirrors the rule and the deadlines). Two tools measure what the rule assumes before its parameters are fixed. Both only read.

**`npm run capture`** (`src/capture.ts`, needs `PYTH_API_KEY`) records each distinct signed update Hermes publishes for the given feeds to a JSONL file (`--out`, appended): `publish_time` and `prev_publish_time` read from the signed message, not Hermes' parsed JSON, the price and confidence, the Pythnet slot, the receive time and the response's `Date` header. When it stops it probes `/v2/updates/price/{t}` for a few past `t` (fixed ages, and recorded seconds it can check the answer against), then prints a `captureSummary` per feed and one `probe` line each.

```sh
PYTH_API_KEY=... npm run capture -- --duration 90000 --out gold.jsonl GOLD   # one SSE stream per feed; 0 = until Ctrl-C
PYTH_API_KEY=... npm run capture -- --mode poll --poll-ms 400 SOL           # polling instead
npm run capture -- --analyse gold.jsonl                                       # summarise a capture again
```

Capture at least a full trading day per market feed, across a daily break and the Sunday reopen; SOL (24/7) shows Pythnet's publishing on a weekend. Offline it runs against the mock Hermes (`npm run mock-hermes`: stream, poll, probes) and `e2e/fake-hermes.js` (poll, probes); the self-test runs both.

| summary field | what it shows | gates |
|---|---|---|
| `perSecond`, `sameSecond` | distinct updates per publish second. For the second and later ones in a second: `prevEqualsPublish` (the rule refuses them) or `prevEarlier` (they carry the previous second, so they all qualify) | `conf_adverse_fill` (D57 (6)): off while `prevEarlier` is 0, on otherwise |
| `window` | for each `t*` the capture covers, how many recorded updates the rule accepts: `one`; `several` (the executor could choose: same gate); `pastWindow` (none within `publish_window`: the order expires, as at a break); `missed` (the recording lost the one that qualifies) | `conf_adverse_fill`; `publish_window_secs` (D57 (4)) |
| `chain` | whether `prev_publish_time` is always the publish time of the update before it: `equal`, `missed` (the capture lost an update: poll mode, a reconnect) or `earlier` (several updates name the same predecessor) | the "exactly one update per `t*`" claim |
| `gaps` | `publish − prev` of each second's first update, and the largest gaps | `publish_window_secs` |
| `latencyMs`, `proofAvailableSecs`, `dateSkewSecs` | how long after `publish_time` an update reaches us; Hermes' clock against ours | the executor's timing inside `EXEC_GRACE_SECS` (15 s) |
| probes: `relation`, `window`, `match` | whether `/v2/updates/price/{t}` returns the first update at or after `t` (`atOrAfter`, `ok`, `qualifying`), and up to what age it answers | the keyed end-to-end executor test (milestone 12), which fetches each fill's update by `t*` |

**`npm run clocklag`** (`src/clocklag.ts`, no key) scans a sponsored push account's update history on mainnet: `getSignaturesForAddress`, then raw `getTransaction` with `maxSupportedTransactionVersion` 1 (web3.js 1.98 cannot decode version-1 transactions, D54). It sends nothing else, at most 2 requests a second (slower after a 429), and reads at most `--max` transactions (default 300), newest first. Transactions that only read the account (the price's consumers) are in that history too and count against `--max` (`noUpdate`). For each update it compares the signed `publish_time`, from the Receiver's write (or from the push-oracle instruction when the update was skipped as not newer), with the transaction's `blockTime`, which is the cluster's `Clock::unix_timestamp` in that slot.

```sh
npm run clocklag -- --max 200 SOL GOLD            # pro pair: 7AviUf9n… (SOL/USD), csXV1aFF… (XAU/USD)
npm run clocklag -- --before <signature> SOL      # continue further back (the summary's continueBefore)
```

`lagSecs` (`blockTime − publish_time`) is the update's age by the cluster clock when it landed. A negative value (`clockBehind`) means the cluster clock had not yet reached the update's publish time: it was behind Pythnet by at least that much. That gates `min_delay_secs` (D57 (3), 3 s): it must exceed the largest such lag, degraded periods included (`byHour`), or a trader can know part of the window's price at commit, the documented residual.

First scan, 2026-12-07, pro pair, `--max 200` each, on the public mainnet RPC (it answered 429 with a 10 s Retry-After every few requests; about 5 minutes an account). SOL/USD (`7AviUf9n…`): 72 updates among the 200 transactions (128 only read the account), over 6 minutes, lag 0 s once and 1 s 71 times. XAU/USD (`csXV1aFF…`): 200 updates over 2.9 hours of the Sunday-evening session, lag 0 to 3 s (median 1, p99 2). No update had a publish time after its slot's cluster time (`clockBehind` 0), and every one had `publish − prev` = 1. That is a calm window only: a week that includes a congested period is still to be scanned before `min_delay` is final.

## Tests

- **`npm run typecheck && npm run selftest`** (CI job `pusher`), 33 tests:
  - the triggers (deviation, confidence, heartbeat, nothing newer);
  - the liquidation bound: `heartbeat + PUSH_LATENCY_SECS + 2 <= liq_max_age_secs` at the edge and one second either side, against the default (configuration, with or without the mint) and a market's own; every accepted policy leaves the keeper a pass, every refused one does not; the guard and the default pinned to the keeper's and perps-core's sources; the cluster clock read from the Clock sysvar and the heartbeat measured by it; a market the policy cannot keep at start raising `liqAgeTooShort` while a full pass still runs (no exit); the markets re-read a minute later, the alarm starting and ending with the bound, a market not yet created skipped;
  - backoff, fee percentile and clamping;
  - market hours, monitor verdicts, Prometheus rendering;
  - the monitor's line (15 s by default, lowered by a market's own `liq_max_age_secs`) and its age by the Clock sysvar read with the feeds and markets, with the wall-time fallback;
  - configuration;
  - the encoder against a real mainnet update. The VAA digest recovers mainnet guardian set 1's keys 1, 2 and 4, and the Merkle proof checks;
  - a locally signed slot;
  - Hermes 401, failover and older updates against an in-process mock;
  - the lag watcher's cases;
  - step 0: the order window's boundaries (`prev = t*`, `publish = t*`, `publish = t* + W`, one second either side) and the real XAU update qualifying for exactly one `t*`; `t*` with the clock ahead of, equal to and behind the pinned feed; the capture analyser on a synthetic stream; the capture polling and streaming the mock Hermes and probing it and `e2e/fake-hermes.js`; the clock-lag decoder on a push transaction (written, skipped, lookup-table account) and its summary.
- **`e2e/pyth-e2e.sh`** (by hand; needs the Agave 4.4.1 CLI) runs the pusher on Pyth's real programs ([below](#pyth-programs-on-localnet)) for all five feeds, on either pair (`PYTH_PAIR=pro|legacy`). Results of 2026-12-05, both pairs the same:
  1. a wrong key: Hermes 401, exit 3, nothing sent;
  2. `--dry-run` built 4 transactions for 5 feeds and sent nothing (balance unchanged);
  3. `--once` created the 5 shard-0 accounts (owner the pair's Receiver, Full, each feed id, 0.00182352 SOL each) in 4 transactions;
  4. 60 s live, with 8 Hermes 503s injected: every account stayed under 15 s old and the outage was recovered. 0 pushes failed on chain, and no encoded VAA was left open;
  5. an update 3 s older than the stored one was skipped by the push oracle: the transaction succeeded and the account was unchanged. Pyth's code says the same: "Pushing a stale price succeeds without changing the on-chain state";
  6. SIGTERM: `stop`, exit 0;
  7. the monitor passed fresh accounts, then raised an alarm on all 5 (exit 1) 12 s after the pusher stopped (`MONITOR_MAX_AGE_SECS=10`).
- **The localnet harness** with `PRICE_SOURCE=pyth` ([localnet.md](localnet.md#price-sources)) trades the OIL market on the real push-oracle account for a whole run, through weekly closes, reopen gaps and the stale break. It ends with an open on the stale account after the pusher stops, which perps-core refuses with `StaleOraclePrice`. Results are in lp-pool.md D56.
- `e2e/run.sh` and `e2e/watcher.sh` are D54's and D55's tests: the real XAU update rebuilt from mainnet, with the programs cloned from mainnet over RPC.

## Pyth programs on localnet

`e2e/pyth-mainnet/fetch.sh [pro|legacy|all]` makes one read-only pass over mainnet (`solana program dump`, `solana account`) for the Receiver, the push oracle, the Wormhole receiver, the Receiver config, treasury 0, the bridge config and the current guardian set. It writes them to `target/pyth-mainnet/` (gitignored) and checks them against `e2e/pyth-mainnet/pins.sha256`: the ELFs and the governed accounts' data, 12 pins over both pairs, taken 2026-12-05. A mismatch means mainnet changed. Review the change, then rerun with `UPDATE_PINS=1`.

**Why not commit the binaries.** They are 4.3 MB for both pairs (the legacy Receiver and Wormhole are 1.3 MB each), and each upgrade would add as much to the history for good. The pins already make the test reproducible and make a mainnet change visible. The licence would allow committing them (pyth-crosschain and Wormhole are Apache-2.0). The cost is that a first run needs mainnet read access, and a program upgraded on mainnet can no longer be fetched at the pinned hash; at that point testing the new version is what you want anyway.

`e2e/genesis.ts <pair> <dir>` writes the validator arguments:

- **The programs**, as `--bpf-program`. They are sBPF **v0** (ELF `e_flags` 0). solana-test-validator 4.4.1 loads and runs them at genesis with no feature flag: SIMD-0500 stops deploying and upgrading v0–v2 programs, not running programs that are already loaded. So no `--deactivate-feature` is needed.
- **The accounts**, with `rentEpoch` set to 0, because u64::MAX does not survive JSON.
- **The guardian set, replaced.** Mainnet's (2026-12-05) is the same on both pairs: an Anchor account, index **1**, **5** keys, no expiry. Mainnet VAAs carry **3** signatures, the Receiver config's `minimum_signatures`. The local set keeps the index, the layout and the 5-key count, with keys generated at random into `<dir>/guardians.json`. They never leave `target/`, and only a local validator accepts them.

**Mock Hermes** (`src/mock/hermes.ts`, localhost only) serves `/v2/updates/price/latest`, `/v2/updates/price/<publish_time>`, the `/v2/updates/price/stream` server-sent events and `/v2/price_feeds` in Hermes' shape. Each update is a `PNAU` accumulator update whose Merkle root VAA is signed by 3 of the local guardians, under Pythnet's emitter (chain 26, `PythnetPythnet…`: the cloned config's only data source). The Merkle tree is padded to 4,096 leaves, so proofs have mainnet's 12 nodes and transaction sizes and CU match mainnet's. It requires a bearer key when given `--api-key` (401 otherwise), can inject failures (`POST /mock/fail`), and takes prices from `POST /mock/price` (the localnet price driver) or its own random walk (`--drive`). The encoder (`src/mock/accumulator.ts`) follows pythnet-sdk's wire format. pythnet-sdk's own test utilities sign with 19 fixed guardians and 13 signatures, which does not match mainnet's 5-key set and 3 signatures, so they were not used. The self-test pins the encoder to a real mainnet update instead.

## Going live

What a real Pyth API key unlocks: Hermes' signed updates. Everything else has run on localnet against Pyth's real programs. Steps:

1. **Key:** get a Pyth API key (Pyth's API access program) and put it in `/etc/oil-perps/pusher.env` (`PYTH_API_KEY`, mode 0600). Check it with `npm start -- --dry-run --once`: it must log `dryRun` with transaction sizes, not `hermesAuth`.
2. **Pair:** choose `PYTH_PROGRAMS` (owner decision, §18 #18). `pro` is the pair our tests ran on. Both pairs carry XAU; neither has OIL, NATGAS or COPPER yet. The markets' `config.oracle_program` must be that pair's Receiver.
3. **Funding key:** `solana-keygen new -o /etc/oil-perps/pusher-key.json` on the pusher host. Fund it with a few days of fees ([costs](#costs); 2–5 SOL covers five feeds for several days at moderate priority fees), and set `MIN_BALANCE_SOL` to about a day of fees.
4. **RPCs:** at least two providers in `RPC_URLS`; optionally `JITO_URL`.
5. **Create the PDAs:** run `npm start -- --once` before `initialize_market`. The first push creates each feed's shard-0 account, for 0.0018 SOL each. `scripts/initialize-market.ts` then finds the account and checks it.
6. **Run:** the pusher under systemd; the monitor and the lag watcher on another host. Point alerting at `/metrics` (the alerts marked in [metrics](#metrics)) and at the `alarm`-level log lines.
7. **Check:** `npm run monitor -- --once` from a third machine shows every feed `fresh` in session.
