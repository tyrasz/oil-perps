# Price pusher

`backend/pusher` keeps every market's Pyth feed account fresh, watches that it stays fresh, pauses a market whose feed is too old for liquidations, and executes the delayed orders (D57 (7)). Each market pins the push oracle's shard-0 `PriceUpdateV2` account for its feed id ([lp-pool.md](lp-pool.md) D47, D51). On mainnet, Pyth sponsors only XAU/USD among the market feeds, every 30–60 s; OIL (WTI1M), NATGAS (HHGAS1M) and COPPER have no account at all (D53, re-read 2026-12-05). So the protocol pushes every feed itself: §18 #19 and #21 make that a launch requirement. Decisions are D54 (first pusher), D55 (lag watcher), D56 (this service) and D57 (the delayed orders: the executor, the relay and the watcher's trigger).

Contents: [architecture](#architecture), [configuration](#configuration), [triggers](#triggers), [liquidation bound](#liquidation-bound), [market hours](#market-hours), [hermes](#hermes), [sending](#sending), [metrics](#metrics), [monitor](#monitor), [guardian lag watcher](#guardian-lag-watcher), [executor](#executor), [transaction plan and costs](#transaction-plan-and-costs), [public relay](#public-relay), [keeper backstop](#keeper-backstop), [keys](#keys), [deploying](#deploying), [failure modes and runbook](#failure-modes-and-runbook), [costs](#costs), [the price-selection caveat](#the-price-selection-caveat), [step 0: timing measurements](#step-0-timing-measurements), [tests](#tests), [Pyth programs on localnet](#pyth-programs-on-localnet), [going live](#going-live).

## Architecture

```
 Hermes (one or more, bearer key) ──► pusher ──► RPC A ┐
                                       │   └───► RPC B ┼─► Wormhole receiver: post + verify VAA
                                       │   └─► (Jito)  ┘   push oracle → Receiver: update shard-0 PDA
                                       └─ /health, /metrics
 monitor (another host, other RPCs) ──► reads the PDAs ──► alarm when stale
 lag watcher (guardian key) ─────────► reads markets + Hermes ──► pause_market
 executor (its own fee payer) ───────► pending orders + Hermes ──► post update + execute_order / cancel_expired
 relay (no Solana key, its own Pyth key) ─► each order's update at t* ──► served keyless (not deployed yet)
```

Five processes, one package:

| | what | key | file |
|---|---|---|---|
| **pusher** | posts Hermes updates to the pinned accounts | a hot fee payer (SOL only) | `src/main.ts` |
| **monitor** | alarms when a pinned account is stale, missing or unusable | none | `src/monitor.ts` |
| **lag watcher** | pauses a market whose account is too old for liquidations | the guardian | `src/watcher.ts` (D55, D57) |
| **executor** | fills each delayed order at its update, or cancels it | a hot fee payer (SOL; earns keeper fees in its UserAccounts) | `src/executor.ts` (D57 (7)) |
| **relay** | keeps each order's update and serves it keyless | none on Solana; its own Pyth key | `src/relay.ts` (not deployed, [below](#public-relay)) |

The Rust keeper (`backend/keeper`) keeps liquidation, ADL and settlement, and adds a backstop cancel sweep ([keeper backstop](#keeper-backstop)).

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
- **For the executor**, the same sender takes three options (`src/rpc.ts`): `commitment` (`processed` lets tx2 follow tx1 sooner), `isDone` (an error meaning someone else already resolved the order, AccountNotInitialized on its account, is `AlreadyHandled`, not a failure) and a `deadline` on the cluster clock (the order's `exec_deadline`: no send or rebroadcast after it).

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

`src/watcher.ts` pauses a market whose pinned feed has been too old for liquidations for a few seconds in a row, while Hermes has a newer update (D55, re-scoped under D57). Run it apart from the pusher, on another host with other RPCs: the pusher failing is what it watches for. It shares the pusher's Hermes client (several endpoints; a 401 is fatal) and its multi-RPC sender.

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
| `PAUSE_AFTER_SECS` | 5 | pause after lagging this long in a row; at most 60 |
| `POLL_MS` | 1000 | loop period |
| `PERPS_PROGRAM_ID` | `Fg6Pa…` | |

`LAG_BPS` is gone: a price move alone no longer triggers anything. A watcher still configured with it starts, and its `watchStart` line lists it as `ignored`.

How it decides:

1. Each pass reads each market and watches what the market pins: its feed account, feed id and oracle program, so a rotation is followed. It reads the market's `liq_max_age_secs` too (15 s by default).
2. For each feed, in one `getMultipleAccounts` with the Clock sysvar, it reads the account. A reading is **lagging** when Hermes has a newer update than the account and the account is older than `liq_max_age_secs` by the cluster clock: `liquidate` and `adl` refuse that price (`StaleOraclePrice`), so the keeper cannot liquidate. The price gap to Hermes is reported (`bps`), not used.
3. One reading that is not lagging restarts the count. So does one that cannot be made: Hermes down, or the account missing or unusable. The watcher pauses on evidence, never on a missing reading. If Hermes is down, nobody can push a newer price either, and a stale account already fails closed in `read_price`. An old account with nothing newer on Hermes (a closed market, a Pythnet halt) is not lagging.
4. Paused and settled markets are skipped until the admin resumes them.

**Why this trigger.** Until D57 the watcher paused after 5 s of the pinned price lagging Hermes by 10 bps, because a lagging pinned price was what trades filled at. Since the delayed orders an order fills at the update of its own t* (D57), so a lagging pinned price gives no trader an edge. A pause is not free either: it cancels every pending open and LP deposit committed before it (`Market.paused_at`, `pause_cancels`), even after an unpause. What a lagging pinned price still stalls is liquidation and ADL, which read it under `liq_max_age_secs` (D57 (2)), so the watcher now pauses only when those stall: new positions stop until the feed is fixed. With the defaults that is a pinned price 15 s old, plus 5 s in a row. In the pusher's live run the on-chain age reached 8.9 s (D56), so only a failing pusher crosses it.

What a pause does: `pause_market` stops new opens and LP deposits and cancels the pending ones, with no fee, the next time each is touched (by the executor, the keeper's sweep or anyone). Closes, liquidations, funding and LP withdrawals continue. The watcher cannot unpause. Resuming is the admin's `update_market_config`, once the pusher is healthy again.

Events: `watchStart`, `watching`, `lagging` (each pass during a run), `paused` (with the prices, publish times, the account's age and the market's `liq_max_age_secs`, the gap in bps, seconds lagged and the signature), `wouldPause` (dry run), `marketPaused`, `marketSettled`, `noMarket`, `unknown` (why a reading could not be made, when the reason changes), `hermesError`, `adminKey`, `error`, `fatal`.

## Executor

`src/executor.ts` (`npm run execute`) fills every pending delayed order at the one update the price rule allows, `prev_publish_time < t* ≤ publish_time ≤ t* + W`, or cancels it once nobody can (D57; the design's keeper steps 1–5). It is the protocol's executor, D57 (7): TypeScript, in this package, because Pyth's posting SDK (encoded VAA, verification, `post_update`, `reclaim_rent`) is here, and reimplementing VAA posting is what D54 avoided. Anyone else may execute too, the owner included; the program decides the outcome, not the executor.

```sh
EXECUTOR_KEYPAIR=~/executor.json PYTH_API_KEY=... RPC_URLS=https://a,https://b npm run execute
npm run execute -- --dry-run          # no key loaded: logs wouldExecute / wouldCancel / wouldApply with sizes
npm run execute -- --once             # one sweep, then until every order it found is resolved
```

**Discovery.** `onProgramAccountChange` on the PendingOrder discriminator delivers a commit within a slot or two. Every `SWEEP_MS` a `getProgramAccounts` with the same filter catches what the subscription missed (a dropped websocket) and tells closed orders, which the subscription never delivers (`src/orders.ts`). The subscription is the first RPC's (its websocket); the sweep fails over across `RPC_URLS` like every other read, and a sweep that every RPC refused does not stop the due changes, the stranded sweep or the balance check of the same pass.

**Per order**, on the cluster clock (the Clock sysvar read with each order's accounts; never wall time, which runs about a second ahead, D57 (3)):

1. **Price-free cases go straight to cancel**, with no update posted, in `cancel_expired`'s order: the deadline has passed; the market is settled; an open or LP deposit on a market paused since its commit; a close whose position it no longer closes (liquidated or ADL'd in full, closed); an LP claim whose request it no longer claims. LP orders use `cancel_expired_lp`.
2. Before t*: wait. From t*, if the market's pinned account already holds the qualifying update, execute with it and post nothing; this is tried up to the deadline. If that execution fails other than by a clock race (OrderNotReady), on a Receiver market the update is posted instead (step 3) rather than retrying what would fail the same way.
3. **Receiver markets** (the order's snapshotted `oracle_program` is a Pyth Receiver, which also picks the pair): from t* + `FETCH_DELAY_SECS`, `findQualifying` (`src/qualify.ts`) asks Hermes' `/v2/updates/price/{t*}` and judges the answer by the rule, from the signed message, never Hermes' parsed JSON. An update before t* means Hermes has nothing newer yet (the latest is tried); a later one is walked back through its `prev_publish_time`; one past `t* + W` with `prev < t*` proves that nothing was published in the window, and the order waits for its deadline. The route's own semantics are step 0's open question, so the search works whichever way it answers. Then two transactions ([below](#transaction-plan-and-costs)), Full verification only: tx1 creates, writes and verifies the encoded VAA; tx2 holds `post_update` into an ephemeral account, `execute_order` (or `execute_lp_order`), `reclaim_rent` and `close_encoded_vaa`, so the update account never outlives its transaction.
4. **Non-Receiver (mock) markets** trust only the pinned account (`oracle.rs` `read_order_update`): the executor waits for it to qualify and executes with it. Once it has moved past the qualifying update, nothing can fill and the order waits for its deadline. This is what localnet uses.
5. A failed attempt is retried every `RETRY_MS`, up to `MAX_POSTS` posts, and no post starts within `EXEC_MARGIN_SECS` of the deadline. At the deadline the order is cancelled. An order another executor, the owner or the keeper resolved first is `alreadyHandled` (its account gone: Anchor's AccountNotInitialized), never an error. An order the subscription or the sweep reported but a read does not show yet (a load-balanced or failed-over RPC a slot behind) is read again, up to 5 reads in a row, before it counts as gone; and an order this executor did not execute or cancel itself is restarted by any later sweep that still lists it.

**Also every sweep:** due feed rotations (`apply_oracle_feed`) and pool-params proposals (`apply_pool_params`) are applied. Both take no signer (permissionless once due), and every commit is refused while one is due before its deadline (OracleChangePending, PoolParamsChangePending; a commit applies a due params proposal itself, but nothing else applied a due rotation). Each due change is tried at most once a minute; a proposal that no longer validates logs `applyFailed` until the admin cancels it. Every `STRANDED_SWEEP_MS`, encoded VAAs this key left open and price-update accounts it wrote (a crash between tx1 and tx2, a failed close) are closed and their rent reclaimed; a failed tx2 closes its encoded VAA at once.

**Keeper fees** (D57 (5)) are credited to the executor's own UserAccount in each market. It is created when the executor first sees an order there (`CREATE_FEE_ACCOUNTS`; rent about 0.0017 SOL per market), before the order's t*. The fee is charged on fills and trader-caused misses, never on the owner's own orders and never without that account. It accrues as free collateral; withdrawing it is `withdraw_collateral`, by hand.

| Variable | Default | |
|---|---|---|
| `EXECUTOR_KEYPAIR` | (required, except `--dry-run`) | its own fee payer, never the pusher's or the guardian's ([keys](#keys)) |
| `RPC_URLS`, `JITO_URL` | (required, except `--dry-run`: `http://127.0.0.1:8899`), none | as the pusher's, but never defaulted: an executor that signs sends only to the cluster it is told. Logs show RPC URLs as scheme and host only |
| `WS_URL` | the first RPC's | websocket endpoint for the order subscription |
| `PYTH_API_KEY` | none | Hermes requires one; without it the executor logs `hermesKeyless` (warn), which is right only when `HERMES_URLS` is a keyless relay |
| `HERMES_URLS` | `https://hermes.pyth.network` | Hermes, or the [public relay](#public-relay) |
| `PERPS_PROGRAM_ID` | `Fg6Pa…` | |
| `EXECUTOR_MARKETS` | all | only these markets' orders (and due changes) |
| `SWEEP_MS` | 30000 | order sweep, due changes; 1000 to 300000 |
| `FETCH_DELAY_SECS` | 1 | ask Hermes this long after t* by the cluster clock; 0 to 10 |
| `RETRY_MS` | 1000 | between attempts |
| `EXEC_MARGIN_SECS` | 2 | no post starts this close to `exec_deadline`; 0 to 15 |
| `MAX_POSTS` | 5 | posts per order, then it waits for the deadline (`executeFailing`, alarm) |
| `SEND_COMMITMENT` | `confirmed` | what tx1 waits for before tx2: `confirmed` or `processed` (faster, but a dropped fork makes tx2 fail and retry) |
| `LOOKUP_TABLES` | none | lookup tables for tx2 (`npm run alt -- create <market>…`); optional, tx2 fits without one |
| `CREATE_FEE_ACCOUNTS` | 1 | create the executor's UserAccount in a market on first use |
| `APPLY_DUE` | 1 | apply due rotations and pool params |
| `STRANDED_SWEEP_MS` | 60000 | close stranded encoded-VAA and update accounts |
| `PRIORITY_FEE`, `PRIORITY_FEE_MIN` / `_MAX` / `_PERCENTILE`, `CU_MARGIN` | as the pusher's | the dynamic price is a percentile of recent fees on the market account |
| `MIN_BALANCE_SOL` | 0.5 | `lowBalance` alarm below this |
| `METRICS_HOST`, `METRICS_PORT` | 127.0.0.1, 9466 | `/health` (the orders in progress, each one's plan), `/metrics` |

Events (one JSON object per line): `start`, `orderSeen`, `plan` (when an order's next step changes: `wait:target`, `wait:hermesDelay`, `fetch`, `executePinned`, `cancel`, `giveUp`, …), `updateFetched` (publish and prev, the endpoint, requests used), `noQualifyingUpdate`, `feeAccountCreated`, `executed` (`outcome` filled, notFilled or cancelled, read from the transaction's events: the fill and oracle prices, publish and prev times, keeper fee, signatures, bytes, CU, fee), `cancelled` (cause, refund), `cancelEarly`, `alreadyHandled`, `oracleFeedApplied`, `poolParamsApplied`, `strandedClosed`, `wouldExecute` / `wouldCancel` / `wouldApply` (dry run), `stop`. Warnings: `executeFailed`, `cancelFailed`, `applyFailed`, `hermesKeyless`, `error`. Alarms: `orderStuck` (a close's position or a claim's LP position is missing: neither execute nor cancel can run), `executeFailing`, `lowBalance`, `hermesAuth`, `fatal`. Exit codes as the pusher's: 0 stopped, 1 fatal, 2 configuration, 3 Hermes refused the key.

Metrics: `executor_orders_live`, `executor_orders_total{event}`, `executor_transactions_total{kind}`, `executor_failures_total{kind}`, `executor_compute_units_total`, `executor_fee_lamports_total`, `executor_keeper_fees_total{market}`, `executor_fill_delay_seconds` (cluster time of the last fill minus its t*), `executor_balance_sol`, `executor_balance_low`, `executor_last_sweep_timestamp_seconds`.

Not done: Jito bundles for tx1 and tx2 together. Plain RPC works (a losing racer pays for tx1 and its VAA rent comes back at the next stranded sweep); `JITO_URL` adds a send-only endpoint, as the pusher's does.

## Transaction plan and costs

Measured offline by the self-test on the real mainnet XAU update (e2e/hermes-xau-update.json) with the executor's real instructions, and on localnet with Pyth's real programs (`e2e/receiver-post.sh`, `e2e/executor.sh`), 2026-12-08. Always **two transactions** per posted fill, with or without a lookup table:

| | instructions | signatures | bytes | CU used |
|---|---|---|---|---|
| tx1 | compute budget ×2, create, `init_encoded_vaa`, `write_encoded_vaa`, `verify_encoded_vaa_v1` | 2 (payer, encoded VAA) | 778 | 86,635 (pro), 84,592 (legacy) |
| tx2, an open | compute budget ×2, `post_update`, `execute_order`, `reclaim_rent`, `close_encoded_vaa` | 2 (payer, update account) | 1,132 (1,011 with a table) | 57,362 to 57,767 for four fills over two runs (pro) |
| tx2, a close with a referral (every account distinct, the worst case) | the same | 2 | 1,164 (1,043) | about 61k to 65k (pro) |
| tx2, an LP order | the same, `execute_lp_order` | 2 | 1,131 (1,010) | up to about 99k (pro), the worst claim |
| a fill from the pinned account | compute budget ×2, `execute_order` | 1 | | `execute_order` alone |
| a cancel | compute budget ×2, `cancel_expired` (`_lp`) | 1 | | about 16k (12k for LP) |

- The parts, from `receiver-post.sh` on the real Receiver and the real update: `post_update` 17,704 CU (pro) and 32,125 (legacy); `reclaim_rent` and `close_encoded_vaa` together 3,095 (pro) and 3,794 (legacy). `execute_order` is measured on SBF: about 37k for an open fill and 42k for a close with a referral on the orders tests' plain market, 95,416 for an open fill with CME hours, skew params and a keeper fee (`trading_fits_the_compute_budget`), and up to 107,850 in the sim's runs on SBF; `execute_lp_order` up to 84,729 (2026-12-08). The self-test pins both budgets above these maxima, even at `CU_MARGIN` 1. tx2 on the legacy pair costs about 14k more than on pro.
- Sizes are the self-test's (`selftest-orders.ts`), confirmed on localnet, where both Receivers accepted the update and its account read back Full with the signed `prev_publish_time`.
- **Lookup table.** Program ids cannot come from a table, so a table of the static keys (`src/alt.ts`: the market, its pool, the Receiver's config and treasury 0, the system program and the guardian set) saves about 120 bytes in tx2 and nothing in tx1 (the executor does not use it there). Without one, the worst case leaves 68 bytes of the 1,232. Treasury 0 is fixed so it can sit in a table.
- **Fill latency** in the localnet runs: the fill landed 2 s after t* by the cluster clock (`FETCH_DELAY_SECS` 1, then tx1 and tx2 at `confirmed`).
- **Compute budget bid.** tx1: the SDK's per-instruction budgets × `CU_MARGIN` + 1,000 = 115,790. tx2: `post_update` 35,000 + execute (120,000 for `execute_order`, 100,000 for `execute_lp_order`) + closes 4,500, × 1.3 + 1,000 = 208,350 (182,350 for LP orders). A fill from the pinned account bids 157,000 (`execute_order`). The priority fee is paid on these limits.

**Keeper fee costing** (D57 (5): 0.10 USDC flat). Fees per posted fill, at 5,000 lamports a signature and a priority price `P` micro-lamports per CU on the limits above: 20,000 lamports + 0.324·P (open or close). In dollars, at SOL = $61 (the pro SOL/USD price in the 2026-12-07 clock-lag scan):

| P | lamports | $ | keeper fee / cost |
|---|---|---|---|
| 0 | 20,000 | 0.0012 | 82× |
| 10,000 | 23,241 | 0.0014 | 71× |
| 50,000 | 36,207 | 0.0022 | 45× |
| 200,000 (the cap) | 84,828 | 0.0052 | 19× |

The rent the two ephemeral accounts lock (about 0.0032 SOL for the encoded VAA and 0.0018 for the update) comes back in tx2. A fill from the pinned account is one transaction: 5,000 + 0.157·P lamports. A cancel: 5,000 + 0.040·P. A miss the trader did not cause, and every cancel, earns nothing, so those costs are the executor's. Even `MAX_POSTS` failed attempts at the cap (5 × 84,828 lamports, $0.026) stay below one fee. **The 0.10 USDC default stands**: one fill at the cap is covered up to SOL ≈ $1,180, five attempts up to ≈ $235. The fee is collateral in the market's UserAccount, not SOL: the executor's SOL is replenished by hand from it.

## Public relay

`src/relay.ts` (`npm run relay`) is the design's public update relay, made an independent process: its own Pyth key, host and RPCs, so an executor that withholds an order (last look) cannot also withhold its update. At each order's t* it fetches the qualifying update (`findQualifying`), checks it (the Merkle proof against the VAA's root, Pythnet's emitter, at least `RELAY_MIN_SIGNATURES` distinct guardian signatures recovered against the on-chain guardian set of the order's Receiver pair) and caches it under (feed, t*) for `RELAY_TTL_SECS`, at least a day, optionally in a JSONL file that survives restarts.

> **Not deployed.** Whether Pyth's API terms let a keyed Hermes client re-serve updates publicly, even only real orders' (feed, t*) pairs, is an open owner question. Until it is answered the relay runs only against local test Hermes instances (`e2e/executor.sh`), bound to localhost (`RELAY_HOST` 127.0.0.1); do not point it at production Hermes or expose it.

Routes, rate-limited per client address (`RELAY_RATE_PER_MIN`, 429 past it), no key:

- `GET /v2/updates/price/{t}?ids[]=…&encoding=base64|hex&parsed=true`: Hermes' shape, for cached (feed, t) pairs only, so the executor and any Hermes client can use the relay as `HERMES_URLS` with no key. Anything else is 404: there is no `latest` and no stream, so it is not a Hermes proxy.
- `GET /v1/orders/{order}`: the order, its t*, window and deadline, the cached update (binary, publish and prev, price) and what happened to it (`pending`, `filled`, `notFilled`, `cancelled`, `noQualifyingUpdate`, `expiredUnexecuted`).
- `GET /health`.

**Expiry monitor.** When an order the relay tracked closes, it reads the closing transaction's events. An `OrderCancelled` with cause expired while the relay held a qualifying update is `expiredUnexecuted` (alarm), with the would-be price (the update's, in 6 decimals; the skew premium is not modelled), its confidence, the order's bound and side, and `withinBound` for opens and closes. That is the input for last-look compensation, which is alert-only (D57 (10)).

| Variable | Default | |
|---|---|---|
| `PYTH_API_KEY`, `HERMES_URLS` | none, `https://hermes.pyth.network` | its own key |
| `RPC_URLS`, `WS_URL`, `PERPS_PROGRAM_ID` | as the executor's | |
| `RELAY_HOST`, `RELAY_PORT` | 127.0.0.1, 8789 | |
| `RELAY_TTL_SECS` | 172800 | at least 86400 |
| `RELAY_CACHE_FILE` | none | JSONL, appended; reloaded at start |
| `RELAY_RATE_PER_MIN` | 120 | per client address |
| `RELAY_MIN_SIGNATURES` | 3 | the Receiver config's minimum on mainnet |
| `FETCH_DELAY_SECS`, `SWEEP_MS` | 1, 30000 | as the executor's |

Events: `start`, `relayCacheLoaded`, `relayCached`, `relayRejected` (warn: an update that failed a check, never served), `noQualifyingUpdate`, `orderClosed`, `expiredUnexecuted` (alarm), `hermesAuth`, `error`, `fatal`.

## Keeper backstop

The Rust keeper (`backend/keeper/src/orders.rs`) sweeps every market's PendingOrder accounts (`getProgramAccounts` on the discriminator and the market) and cancels those the program would cancel now, as `cancel_expired` and `cancel_expired_lp` decide (`cancel_cause`): every kind at or after `exec_deadline` by the cluster clock, or once the market is settled; an open or LP deposit on a market paused since its commit; a close whose position it no longer closes; an LP claim whose request is gone. Before the deadline it leaves every other order to an executor: it posts no price. Cancels go one transaction each, signed with one blockhash and confirmed together (`ix::send_batch`, at most 64 a pass, earliest deadline first); one an executor or the owner resolved first fails with AccountNotInitialized and is logged as skipped. With `SOLANA_WS_URL` it also subscribes to pending orders and sweeps as soon as one's deadline passes: only orders of the markets it sweeps (`MARKETS` on its `USDC_MINT`) count, and each deadline triggers at most one extra sweep (an order that sweep cannot cancel waits for the periodic one). `SOLANA_RPC_URL` is required (no default cluster), and the keeper logs RPC and websocket URLs as scheme and host only.

| Variable | Default | |
|---|---|---|
| `KEEPER_CANCEL_CHECK_SECS` | 10 | the sweep's period |
| `KEEPER_CANCEL_SWEEP` | on | `0` turns it off |
| `SOLANA_WS_URL` | none | websocket for the order subscription; without it, polling only |
| `KEEPER_PRIORITY_FEE` | 0 | compute-unit price (micro-lamports) on every keeper transaction |
| `KEEPER_MIN_BALANCE_SOL` | 0.5 | the keeper logs an error at start and every minute while its fee payer holds less (it warned at 0.01 SOL before) |

## Keys

- **Pusher fee payer:** a dedicated hot key holding only SOL, a few days of fees (see [costs](#costs)), topped up by hand or by a separate funding job. It signs nothing but push transactions, holds no perps-core role and no USDC, and is never the admin, the guardian, the upgrade authority or a treasury. Leaked, it can spend its own SOL on pushes, nothing more. A thief cannot even push a false price, since every update must carry a guardian-signed VAA. Keep it in a file readable only by the service user (`0400`), outside the repository. Rotating it is a restart with a new file.
- **Monitor:** no key.
- **Lag watcher:** the guardian key, which can pause and do nothing else (D55). It lives on a different host from the pusher.
- **Executor fee payer:** its own hot key, never the pusher's or the guardian's: it holds SOL for a few days of fills ([keeper fee costing](#transaction-plan-and-costs)) and, in each market, a UserAccount that collects the keeper fees as collateral. It holds no perps-core role. Leaked, it can spend its SOL and withdraw the keeper fees earned so far; it cannot fill an order at a price the rule does not allow. Run executors with different keys, like the pushers.
- **Relay:** no Solana key; a Pyth API key of its own, not the executor's ([public relay](#public-relay)).
- **Admin:** cold and never on these hosts.
- **Pyth API key:** in the environment file (`0600`), never in the repository or a command line.

## Deploying

`backend/pusher/deploy/` contains:

| file | |
|---|---|
| `Dockerfile`, `build-image.sh` | the image, built from the eight files and directories it needs, not the repository (`target/` is many GB). Entry: `node --import tsx src/main.ts`; `… src/monitor.ts` for the monitor. Not built here (no Docker daemon in the build environment); the same file set with `NODE_ENV=production npm ci` was run and both entry points started |
| `oil-perps-pusher.service`, `oil-perps-feed-monitor.service` | systemd units: restart always, except on exit 2 or 3; SIGTERM with a 90 s stop timeout; read-only system, no home |
| `pusher.env.example`, `monitor.env.example` | |
| `oil-perps-executor.service`, `executor.env.example` | the executor: the same image or checkout, `src/executor.ts`, its own key and Pyth key |
| `relay.env.example` | the relay's variables; not for deployment until the Pyth API terms question is answered ([public relay](#public-relay)) |

Run at least two pushers: on different hosts, with different RPC sets, and with **different keys**, so neither can drain the other's balance. A push that loses the race is skipped by the push oracle, so a duplicate costs only its fee. Run the monitor and the lag watcher on a third host. Run the executor on its own key, ideally two on different hosts: the second's attempt at an order the first filled fails at preflight (`alreadyHandled`) and costs nothing, or at worst one tx1 whose rent comes back.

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

| executor `executeFailed` with OrderNotReady (6097) | the RPC's clock read ran ahead of the slot the transaction landed in | none: it retries at once |
| executor `executeFailed` with PriceOutsideOrderWindow (6100) | the update did not qualify on chain (a Hermes answer the search misjudged) | none if it recovers; repeated: compare `updateFetched` with the order's t* and window |
| executor `noQualifyingUpdate` | nothing was published in [t*, t* + W]: a market break, a halt | none: the order is cancelled at its deadline with its whole reserve back |
| executor `executeFailing` (alarm) | `MAX_POSTS` attempts failed | read the `executeFailed` lines; the order is cancelled at its deadline |
| executor `orderStuck` (alarm) | a close's position or an LP claim's LP position account is missing | neither execute nor cancel can run; investigate (it should be impossible) |
| executor `applyFailed` for params | a due pool-params proposal no longer validates against the market | the admin cancels it (`cancel_pool_params`); until then every commit on that market is refused |
| relay `expiredUnexecuted` (alarm) | an order expired while a qualifying update existed: no executor filled it in time | check the executors' health and logs for that order; compensation is decided by hand (D57 (10)) |
| keeper "Low SOL balance" | the keeper's fee payer is below `KEEPER_MIN_BALANCE_SOL` | fund it |

Restart safety: the pusher holds no state. A restart reads the accounts and Hermes again; the worst case is one duplicate push, which the push oracle skips. The executor holds none either: a restart finds the pending orders again by its sweep, and an attempt cut short leaves at most an encoded VAA, which the stranded sweep closes.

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

- **`npm run typecheck && npm run selftest`** (CI job `pusher`), 48 tests:
  - the triggers (deviation, confidence, heartbeat, nothing newer);
  - the liquidation bound: `heartbeat + PUSH_LATENCY_SECS + 2 <= liq_max_age_secs` at the edge and one second either side, against the default (configuration, with or without the mint) and a market's own; every accepted policy leaves the keeper a pass, every refused one does not; the guard and the default pinned to the keeper's and perps-core's sources; the cluster clock read from the Clock sysvar and the heartbeat measured by it; a market the policy cannot keep at start raising `liqAgeTooShort` while a full pass still runs (no exit); the markets re-read a minute later, the alarm starting and ending with the bound, a market not yet created skipped;
  - backoff, fee percentile and clamping;
  - market hours, monitor verdicts, Prometheus rendering;
  - the monitor's line (15 s by default, lowered by a market's own `liq_max_age_secs`) and its age by the Clock sysvar read with the feeds and markets, with the wall-time fallback;
  - configuration;
  - the encoder against a real mainnet update. The VAA digest recovers mainnet guardian set 1's keys 1, 2 and 4, and the Merkle proof checks;
  - a locally signed slot;
  - Hermes 401, failover and older updates against an in-process mock;
  - the lag watcher's cases: a reading lags only while Hermes is newer and the pinned price is past the market's `liq_max_age_secs` by the cluster clock (15 s accepted, 16 s not; a market's own 10 s), never on a price move alone; `LAG_BPS` reported as ignored;
  - step 0: the order window's boundaries (`prev = t*`, `publish = t*`, `publish = t* + W`, one second either side) and the real XAU update qualifying for exactly one `t*`; `t*` with the clock ahead of, equal to and behind the pinned feed; the capture analyser on a synthetic stream; the capture polling and streaming the mock Hermes and probing it and `e2e/fake-hermes.js`; the clock-lag decoder on a push transaction (written, skipped, lookup-table account) and its summary;
  - delayed orders (`src/selftest-orders.ts`): PendingOrder, UserAccount, Position, LpPosition and LpPool offsets, the discriminators and the `OrderKind` tags against the IDL, and perps-core's `pending_order.bin` fixture decoded field by field; every instruction builder (`execute_order` with and without its optional accounts, `execute_lp_order`, `cancel_expired`, `cancel_expired_lp`, `apply_oracle_feed`, `apply_pool_params`, `initialize_user`) against the IDL's accounts, flags and discriminators, an absent optional account as the program id; the order events decoded from `Program data:` lines with the IDL's layouts; the executor's decisions on the cluster clock (wait for t*, wait for Hermes, fetch, execute from the pinned account, the margin before the deadline, give up, cancel at the deadline, every price-free cancel with no post, pinned-only on a mock market); the cluster clock; due rotations and pool params; the update search against sources that answer "at or after", "at or before", with a later update (walked back), 404s and a gap past the window; the real XAU update planned into exactly 2 transactions, each within 1,232 bytes, `post_update` and the execute in tx2, with and without a table, for an open, a close with a referral and an LP claim; the relay's routes (only cached pairs, 404 otherwise, read by the executor's own Hermes client with no key) and rate limit; the relay's check of the real update against mainnet guardian set 1 (a wrong key, set or quorum refused); `fake-hermes.js` by timestamp and keyless; discovery by sweep and subscription; `AlreadyHandled` and the cluster-clock deadline in sending; the executor's configuration; and the Receiver-written fixtures.
- **`e2e/pyth-e2e.sh`** (by hand; needs the Agave 4.4.1 CLI) runs the pusher on Pyth's real programs ([below](#pyth-programs-on-localnet)) for all five feeds, on either pair (`PYTH_PAIR=pro|legacy`). Results of 2026-12-05, both pairs the same:
  1. a wrong key: Hermes 401, exit 3, nothing sent;
  2. `--dry-run` built 4 transactions for 5 feeds and sent nothing (balance unchanged);
  3. `--once` created the 5 shard-0 accounts (owner the pair's Receiver, Full, each feed id, 0.00182352 SOL each) in 4 transactions;
  4. 60 s live, with 8 Hermes 503s injected: every account stayed under 15 s old and the outage was recovered. 0 pushes failed on chain, and no encoded VAA was left open;
  5. an update 3 s older than the stored one was skipped by the push oracle: the transaction succeeded and the account was unchanged. Pyth's code says the same: "Pushing a stale price succeeds without changing the on-chain state";
  6. SIGTERM: `stop`, exit 0;
  7. the monitor passed fresh accounts, then raised an alarm on all 5 (exit 1) 12 s after the pusher stopped (`MONITOR_MAX_AGE_SECS=10`).
- **The localnet harness** with `PRICE_SOURCE=pyth` ([localnet.md](localnet.md#price-sources)) trades the OIL market on the real push-oracle account for a whole run, through weekly closes, reopen gaps and the stale break. It ends with an open on the stale account after the pusher stops, which perps-core refuses with `StaleOraclePrice`. Results are in lp-pool.md D56.
- `e2e/run.sh` and `e2e/watcher.sh` are D54's and D55's tests: the real XAU update rebuilt from mainnet, with the programs cloned from mainnet over RPC. `watcher.sh` takes its ports from the environment (`RPC_PORT`, `HERMES_PORT`, …). Rerun 2026-12-08 for D57's trigger, on ports 18899 and 18788: no pause while Hermes had nothing newer; a pause after 2 s once Hermes was newer and the pinned price 935,440 s old against `liq_max_age_secs` 15; a stranger's key refused.
- **`e2e/receiver-post.sh`** (keyless, by hand; ports 18899, 19900, 18000, 18001–18100) loads both pairs' Receiver, push oracle and Wormhole receiver with mainnet's guardian set (`genesis.ts --keep-guardians`) and posts the real XAU update as the executor does. Results of 2026-12-08, both pairs: tx1 verified the VAA against guardian set 1; `post_update` wrote an account owned by the pair's Receiver, Full, with the XAU feed id, publish 1795808657 and prev 1795808656 as signed; the closes removed both accounts; the same through a lookup table. The accounts are the fixtures `programs/perps-core/tests/fixtures/receiver/post_update_xau_usd_{pro,legacy}.bin` (with `post_update_xau_usd.json`), for the program test `programs/perps-core/tests/oracle/receiver_posts.rs`, which executes orders on them with the clock set (natively and on SBF). Sizes and CU are in [transaction plan and costs](#transaction-plan-and-costs). An `execute_order` cannot run there: the validator's clock is wall time, so no order can have this 2026-11-29 update's second as its t*.
- **`e2e/executor.sh`** runs the executor, the relay and the keeper's sweep on localnet with the SBF perps-core: order A filled by the executor, order B withheld past its deadline and cancelled by the keeper's sweep (`KEEPER_BIN`) or the executor, with the relay's `expiredUnexecuted`, and order C filled by a keyless executor through the relay; then no encoded VAA left open. **`HERMES_MODE=live` is run by hand** with a Pyth API key during XAU hours, Hermes itself and mainnet's guardian set; it has not run yet, since there is no key here (D53). `HERMES_MODE=mock` runs the same script keyless against the mock Hermes and a local guardian set. Mock results of 2026-12-08, two runs: A and C filled 2 s after t* at the update published at t* (prev t* − 1), tx1 778 and tx2 1,132 bytes, tx2 57,367 and 57,466 CU (first run) and 57,362 and 57,767 (second); the keeper cancelled B (cause expired) as soon as its deadline passed, through its websocket subscription; the relay raised `expiredUnexecuted` for B and served C's update; C's executor read it from the relay with no key; 0 encoded VAAs left.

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
8. **Executor:** its own key (`solana-keygen new -o /etc/oil-perps/executor-key.json`), funded with SOL for a few days of fills ([costs](#transaction-plan-and-costs)); `executor.env` from `deploy/executor.env.example`; `systemctl enable --now oil-perps-executor`. Check `npm run execute -- --dry-run --once` first: it logs the pending orders and what it would do, signing nothing. Its UserAccounts collect the keeper fees; withdraw them by hand. The Rust keeper's cancel sweep is the backstop (`SOLANA_WS_URL`, `KEEPER_MIN_BALANCE_SOL`).
9. **Relay:** not before the Pyth API terms question is answered ([public relay](#public-relay)).
