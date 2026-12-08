# Trading simulation

An agent-based simulation that drives the real programs in-process:
perps-core, mm-registry and orderbook. Set `SBF_OUT_DIR` to run their SBF
binaries. perps-core's LP pool is the house counterparty
(docs/lp-pool.md): it is initialised with the production parameters
(`PoolParams::production()`, with a one-day withdrawal delay so the unwind
fits) and the protocol's $1M seed in the market's own transaction at t0.
The agents:

- 2 market makers quoting on mm-registry;
- retail traders: momentum, mean-reversion, high-leverage, limit-order and
  house (open orders against the pool, filled at the skew price at t*);
- a keeper that matches, cranks funding when an interval of open time is
  due, liquidates (stage-1 slices, stage-2 backstop), runs deficit-mode ADL
  while bad debt is pending and exposure-mode ADL while a trigger holds,
  settles losers' PnL into pool cash, writes off stale debt, sweeps
  insurance above its target, closes settled positions and expired orders;
- the protocol's seed LP, and public LPs (`agents.rs`): a steady one that
  deposits, requests part of its shares, withdraws or cancels; one that
  times its exit around the weekend gap (requests so the delay ends inside
  the pre-close window `W`, then tries to withdraw in `W` and at the reopen
  inside `Q`, which the gates refuse); and one that never claims its
  request, which must lapse after the claim window. Every LP redeems
  every share at the end.

They trade one OIL market on the CME session schedule, Wednesday through the
weekend reopen, against a random-walk oracle with jumps and weekend gaps.

Trades against the pool and LP flows are delayed orders (docs/lp-pool.md
D57): traders commit opens (`commit_order`, with an acceptable price and a
collateral bound) and closes (`commit_close`), LPs commit deposits and
claims through their UserAccounts, and an executor fills each at the first
Pythnet update at or after its target time `t* = max(t_c, p_c) + min_delay`.
The clock steps on a grid of ticks, and each tick has its own per-second
Pythnet path (`oracle.rs`: the walk at the oracle's volatility, flat while
the session is closed, nothing during an outage, a wide-confidence stretch
now and then), seeded by the run's seed and the tick alone, so no agent's
action changes a price. After the agents and the adversary act, the
**execute phase** (`executor.rs`) takes each live order in target-time
order, steps the clock to t* plus a lag of 1–5 s, writes the qualifying
update into the market's pinned account (its oracle program is not a Pyth
Receiver, so only the pinned account counts) and executes it, or cancels
it at its deadline when no update came inside the window. A tenth of the
orders are executed by their owners (no keeper fee); now and then the
executor withholds one, which `cancel_expired` then closes at its
deadline. The pusher's heartbeat brings the pinned account up to the
clock afterwards. Settled LP withdrawals stay immediate, as does the seed
deposit.

```sh
cargo run -p sim --release -- --scenario normal --seed 1          # native
scripts/build-sbf.sh                                              # then, on SBF:
SBF_OUT_DIR=$PWD/target/deploy cargo run -p sim --release -- --scenario stress --seed 1 --report out.json
```

It is built on the programs' test stack (docs/lp-pool.md D48): Anchor 1.2.2,
solana-program-test 4.4.1 and `test-sdk/` as `solana-sdk`, on host Rust
1.98.1 (`cargo +1.98.1 ...`). A native run differs from an SBF run only in
what the programs can log: they reach program-test's clock and CPI through
test-sdk's forwarding stubs (installed before the market is set up), and an
Anchor 1.2 program run natively logs no `msg!` lines (solana-msg prints them
to stdout instead) and no mm-registry or orderbook events. perps-core's
events still reach the log (`emit_event!`), and a failure's error name is
read from the failing program's `#[error_code]` enum instead of the log
(`chain.rs`), so the predictions are checked the same way; compute units are
meaningless natively.

Options: `--scenario normal|stress|adversarial`, `--seed N`, `--days D` (default 5),
`--tick-secs S` (default 300), `--report path.json`, `--lenient-solvency`
(`--strict-solvency`, the default, is accepted and does nothing).

- **stress** adds 10–20% gaps at every reopen, 10x positions held into the
  gaps, and orders larger than the venues' per-fill cap, so bad debt and
  fill splitting happen.
- **adversarial** adds colluding pairs crossing at the band edge at maximum
  leverage, wash trades, a prober that tries every approval and venue
  rejection, a guardian pause (the opens and LP deposits pending then are
  cancelled, a pending close executes; opens fill again after the
  unpause), and `settle_market` at the end; and the LP
  pool's probes (`adversary.rs`), which script their own state: an LP
  sandwich around a donation, a flash move that makes the prober's 10x long
  stage-1 liquidatable (self-liquidation must lose against a close; an LP
  sandwich around the keeper's liquidations gains nothing), a self-crossed
  venue pair whose legs close until the net cap (and the weekend cap,
  inside `W` and outside it, with the weekend IM raised first so the
  always-on weekend cap is the tighter, D43) refuses one (a house open past
  it too; a free LP request must not make exposure ADL eligible; in longer
  runs an LP claim with the net at the weekend cap), and a 30% gap at one daily reopen
  under a pair sized to leave bad debt pending: the winner's close and its
  own mode-0 ADL inside the profit-close quiet time, a mode-0 ADL under the
  fresh floor, LP flows inside `Q`, in `W` and while debt is pending are
  refused; an opposite-side winner's close is haircut; a donation leaves one
  unit pending and a mode-0 ADL of a whole winner closes only the slice it
  needs. Also: funding probes when a period is due (an LP request refused;
  an LP deposit, an open and a close each crank the periods due at their
  t* first), LP params that would gate exits for whole weeks rejected
  (D38), a non-keeper mode-1 ADL, and after settlement a winner's close
  refused in the quiet time, its owner's close order refused, and an LP
  sandwich around the sweep. The delayed orders' own probes (D57): an
  open without a price bound, outside the 10% band or with a collateral
  bound that cannot fill near the price is refused at the commit; a
  pinned feed more than `min_delay` ahead of the clock refuses the commit
  (ClockBehindFeed); the executor cannot pick the price (a later update in
  the window, one before t*, one past the window, another feed in the
  pinned account and another account are all refused; the first update
  executes); the deadline's two sides (cancel refused and execute lands a
  second before it, execute refused and cancel lands at it); a position
  with a close pending refuses a second close, `settle_position_pnl` and
  a deficit ADL, its reserve cannot be withdrawn, and an owner who empties
  its balance cannot stop the keeper's execution; a venue fill cannot
  take the OI an order reserved; and the keeper withholding an order that
  turned in its trader's favour only gets it cancelled at its deadline,
  the whole reserve back.

Every transaction's outcome is predicted by an independent model of the
engine (`model.rs`, `predict.rs`, `schedule.rs`). The model runs each
instruction on copies of the accounts it touches, as read just before; the
result is either the error the engine must fail with, or the exact Market,
LpPool, Position, UserAccount and LpPosition it must leave, its token flows
and its events (FundingUpdated, BadDebt, Adl). It shares perps-core's
dependency-free `pool_math.rs` and `session.rs` (`#[path]`), as the keeper
does; the instruction logic on top of them is its own. It checks, as
transactions land, each tick and at the end:

- open interest;
- every landed transaction's effects, field by field, and its events;
- **2a** the vault holds exactly the buckets (free, position collateral,
  insurance, cash, treasury), each equal to the model's, with free
  collateral every user's and position collateral every open position's;
- **2b** every token flow in or out of the vault;
- **2c** the pool's aggregates are the exact sums over open positions, each
  user's house notional its open house positions', the O(1) valuation
  brackets what closing everything would realise
  (`NAV_mint ≥ cash − U_eng ≥ NAV_redeem`), and nothing moves the pool or
  the market without a modelled transaction;
- **2** solvency, fatal by default: the vault covers free collateral plus
  every open position's claim at the solvency haircut, or bad debt is
  pending for ADL (`--lenient-solvency` reports it as a finding instead);
- liquidation predicates on mark notional (the engine's vs the model's),
  and nothing liquidatable survives the keeper;
- exact allowance tracking;
- that every settlement balances (payouts and fees against collateral,
  realised PnL, haircuts and deficits) and matched pairs settle as a
  zero-sum pair;
- the session schedule;
- **7** at the end: tokens conserved, nothing open, no debt pending, all
  free collateral withdrawn, and every LP share but the dead ones redeemed
  (the unwind warps past the withdrawal delay into an open session outside
  the pool's W and Q gates).

- **13** every probe's on-chain outcome is the one the spec requires (a
  named rejection, or a landing with the stated effect), checked against
  the chain apart from the model; a probe whose state a run did not reach
  is listed as not reached, with why;
- **14** every LP flow that lands passed the §9 gates, recomputed from the
  sim's own schedule (session, funding current, `Q`, `W`, pending debt,
  delay, claim window, and once settled the settled quiet time, D41);
- **15** the §17.4 weekend criterion at every reopen after a weekly close
  whose gap is at most G (weekly closes the unwind's warps cross are
  recorded too, at a zero gap); CI runs `stress` seed 1 for 5 days so one
  weekend is evaluated. Step by step it also holds every commit to the
  weekend cap at the pinned price on cap option A's worst case: an open
  that raises its side's worst case, and a close that raises the real
  |net| (its direction and size read from the reservation it adds). An
  order's fill is then filed as `order_fill`, or as `exit_rule` for a
  close whose commit did not raise the net (never refused, the exit-cap
  rule);
- **16** coverage: a run of at least two days reaches every required path of
  its scenario (`scenario.rs`; every scenario commits, fills opens and
  closes, misses on a trader's price bound (`not_filled.price_bound`,
  SlippageExceeded on an open or a close; other misses the trader caused
  count as `not_filled.trader_caused`) and for another reason,
  cancels at a deadline and fills an LP deposit; normal and stress fill a
  claim too), and no
  `label:rejection` pair is kept from the chain by a predicted rejection
  more than 25 times a simulated day (at least 50);
- **17** the fill window, fatal, apart from the model: every order's t* and
  deadline recomputed from what the sim knew at its commit (clock and
  pinned publish time), a fill inside its window
  (`prev < t* ≤ publish ≤ t* + window`) at the sim's own Pythnet update
  for that second and strictly before the deadline, a miss at that
  update too, a cancellation returning the whole reserve, at or after
  the deadline as expired or before it for an early cause that held
  before the transaction and applies to the order's kind (settled; paused
  since the commit, opens and LP deposits only; position gone, closes
  only; claim gone, claims only), the keeper fee only on a fill (the
  whole fee, unless the order could not pay it) or a miss the trader
  caused (an open's price or collateral bound or dust, a close's price
  bound: `min(fee, reserve)`; never an LP order's, never to an owner
  executing its own), and no live order past its deadline after the
  execute phase. The order reservations (pending OI,
  pending buys and sells, each account's reserve and pending house
  notional) are checked as exact sums over the live orders under 2c.

Admin transitions (pause, unpause through `update_market_config`,
`settle_market` with its funding crank (D42), and the pool-params
proposal and cancel) are predicted field by field like any other
instruction, not copied from the chain.

Any violation, or any error the model did not predict, makes it exit 1.

The order model (`orders.rs`) is checked natively against the engine by
`differential::execute_outcomes_match_the_engine`: random pool states
patched in, commits at random bounds, scripted Pythnet seconds around t*
and executions early, late, at a later update, after a pause or after
debt booked since the commit, or never (the deadline's cancellation);
then scripted cases for the branches random states miss: closes whose
positions a liquidation took and claims whose request is gone (cancelled
by the execution and early by the keeper's cancel), a claim's drawdown
block, cash shortfall and hard-net miss, an open's drawdown freeze at its
fill, an open's and a close's update across the daily break, and a
settlement with every kind of order pending.

The report's `pool` section has the NAV path (hourly), the drawdown,
capital use (`capNAV`, `B`, net against the caps), haircuts by kind,
PoolCashInsufficient rejections, deficits and how the waterfall took them,
ADL by mode and trigger, funding `periods_dropped` (must be 0), and per
weekly close the net, `G·net/B`, the carried-in excess over `α·B/G` and
the documented exceptions that explain it (`weekend_bound_breaks` totals
every step that broke `G·net ≤ α·B`; the exceptions cover a step by size,
and an excess with any step they do not cover fails invariant 15, D43,
D44), the
reopen gap and the weekend drawdown against its bound (docs/lp-pool.md
§17.4), with the week's liquidations, ADL by mode, haircuts, deficits, LP
flows and peak drawdown. The `probes` section lists each probe's checks and
why any was not reached; `lps` lists each LP's own flows and outcomes. The
`orders` section counts commits, fills (and those by their owners), misses
by kind and reason, cancellations by cause, keeper fees and the fill
latency past t*, and lists each withheld order with the price it would
have filled at.
