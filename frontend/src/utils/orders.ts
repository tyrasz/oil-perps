// Delayed orders (docs/lp-pool.md D57) as the frontend sees them: the
// commit-time rules perps-core applies (instructions/commit_order.rs,
// commit_close.rs, lp_orders.rs), the reserves a commit takes, the defaults
// the UI proposes, and the life of an order after its commit. Every trade,
// close and LP flow is a commit: it fills later, when an executor posts the
// first Pyth update published at or after its target time t*. The trader
// never executes. Each function names the program code it mirrors; the
// shared vectors in orderVectors.json pin them to the program
// (programs/perps-core/tests/order_vectors.rs checks the same file).

import * as pm from './poolMath';
import {
  DEFAULT_PUBLISH_WINDOW_SECS,
  EXEC_GRACE_SECS,
  checkCloseCaps,
  checkOpenCaps,
  houseWithPending,
  isSettled,
  marginRatios,
  oiFits,
  poolAfterWriteOff,
  poolView,
  type LpPoolAccount,
  type LpPositionAccount,
  type MarketState,
} from './pool';
import { isOpen, openSecondsBetween, secondsSinceOpen, inPreCloseWindow } from './session';
import { normalizePythPrice } from './oracleAccount';

const SCALE = 1_000_000n;
const BPS = 10_000n;
const max = (a: bigint, b: bigint) => (a > b ? a : b);
const ceilDiv = (a: bigint, b: bigint) => (a + b - 1n) / b;

// ---------------------------------------------------------------------------
// Constants (state/market.rs, state/order.rs, commit_order.rs)
// ---------------------------------------------------------------------------

/** `DEFAULT_MIN_DELAY_SECS` (D57 (3)): a `min_delay_secs` of 0 reads as this. */
export const DEFAULT_MIN_DELAY_SECS = 3;
// DEFAULT_PUBLISH_WINDOW_SECS (D57 (4)) and EXEC_GRACE_SECS live in pool.ts, with the config checks
export { DEFAULT_PUBLISH_WINDOW_SECS, EXEC_GRACE_SECS };
/** `ORDER_LEAD_SECS`: the lead estimate commit passes to the t* rule, 0 for now (D57 (3)). */
export const ORDER_LEAD_SECS = 0;
/** `MAX_ORDER_LIFETIME_SECS`: the longest exec_deadline − committed_at any commit can create. */
export const MAX_ORDER_LIFETIME_SECS = 115;
/**
 * `ORDER_BAND_BPS` (commit_order.rs): an open's price bound within 10% of
 * the pinned price, and its notional bound at least 90% of its size's
 * notional there. The defaults below sit far inside it.
 */
export const ORDER_BAND_BPS = 1_000n;
/** `price::DEFAULT_MAX_CONFIDENCE_BPS`: a `max_confidence_bps` of 0 reads as this. */
export const DEFAULT_MAX_CONFIDENCE_BPS = 100n;

export type PriceRejection = 'InvalidOraclePrice' | 'OracleConfidenceTooWide' | 'OraclePriceBelowFloor';

/**
 * `price::validate_price` under the market's limits (`oracle::validated_price`),
 * with `price_rejection_code`'s errors: the price as 6 decimals, or why it
 * is refused, in the program's order (not positive or rounding to nothing,
 * then the confidence ratio on the raw values, then the floor). Every commit
 * but commit_lp_deposit reads the pinned price through it first
 * (`read_pinned_anchor`), so the local pre-checks run it before anything
 * else; the shared vectors pin it to the program's.
 */
export function validatePrice(
  price: bigint,
  conf: bigint,
  exponent: number,
  m: Pick<MarketState, 'maxConfidenceBps' | 'minOraclePrice'>
): { ok: true; price: bigint } | { ok: false; error: PriceRejection } {
  const normalized = normalizePythPrice(price, exponent);
  if (normalized === null) return { ok: false, error: 'InvalidOraclePrice' };
  const limit = m.maxConfidenceBps > 0 ? BigInt(m.maxConfidenceBps) : DEFAULT_MAX_CONFIDENCE_BPS;
  if (conf * 10_000n > price * limit) return { ok: false, error: 'OracleConfidenceTooWide' };
  if (normalized < m.minOraclePrice) return { ok: false, error: 'OraclePriceBelowFloor' };
  return { ok: true, price: normalized };
}

/** `OrderKind` tags (byte 72 of a PendingOrder), pinned by the program. */
export const ORDER_KIND = { open: 0, close: 1, lpDeposit: 2, lpWithdraw: 3 } as const;
export type OrderKindName = keyof typeof ORDER_KIND;
export const orderKindName = (tag: number): OrderKindName | undefined =>
  (Object.keys(ORDER_KIND) as OrderKindName[]).find((k) => ORDER_KIND[k] === tag);

/** `OrderCancelled::CAUSE_*`. */
export const CANCEL_CAUSES = ['expired', 'paused', 'settled', 'positionGone', 'claimGone'] as const;
export type CancelCause = (typeof CANCEL_CAUSES)[number];

/** `Market::min_delay`: 0 reads as the default. */
export const minDelay = (m: Pick<MarketState, 'minDelaySecs'>) => m.minDelaySecs || DEFAULT_MIN_DELAY_SECS;
/** `Market::publish_window`: 0 reads as the default. */
export const publishWindow = (m: Pick<MarketState, 'publishWindowSecs'>) => m.publishWindowSecs || DEFAULT_PUBLISH_WINDOW_SECS;

// ---------------------------------------------------------------------------
// Times (pyth_receiver.rs: clock_behind_feed, target_time, exec_deadline)
// ---------------------------------------------------------------------------

/**
 * commit's ClockBehindFeed refusal: the pinned feed's publish time `pc` is
 * ahead of the lead-corrected cluster clock `tc + lead` by more than
 * `minDelay` (`p_c − (t_c + lead) > min_delay`).
 */
export function clockBehindFeed(tc: number, pc: number, minDelaySecs: number, lead = ORDER_LEAD_SECS): boolean {
  return pc - (tc + lead) > minDelaySecs;
}

export type TargetTime = { ok: true; tStar: number } | { ok: false; reason: 'ClockBehindFeed'; aheadSecs: number };

/**
 * An order's target time as commit sets it: `t* = max(t_c + lead, p_c) +
 * min_delay`, refused with ClockBehindFeed first. `tc` is the cluster clock
 * at commit, `pc` the pinned feed's publish time then.
 */
export function targetTime(tc: number, pc: number, minDelaySecs: number, lead = ORDER_LEAD_SECS): TargetTime {
  if (clockBehindFeed(tc, pc, minDelaySecs, lead)) return { ok: false, reason: 'ClockBehindFeed', aheadSecs: pc - tc };
  return { ok: true, tStar: Math.max(tc + lead, pc) + minDelaySecs };
}

/** `exec_deadline = t* + window + EXEC_GRACE_SECS`: executable strictly before it, cancellable at or after it. */
export function execDeadline(tStar: number, windowSecs: number): number {
  return tStar + windowSecs + EXEC_GRACE_SECS;
}

export type OrderTimes = { ok: true; tStar: number; execDeadline: number } | { ok: false; reason: 'ClockBehindFeed'; aheadSecs: number };

/** `commit_order::order_times`: t* and the deadline for a commit at `tc` with the pinned publish time `pc`. */
export function orderTimes(m: Pick<MarketState, 'minDelaySecs' | 'publishWindowSecs'>, tc: number, pc: number): OrderTimes {
  const t = targetTime(tc, pc, minDelay(m));
  if (!t.ok) return t;
  return { ok: true, tStar: t.tStar, execDeadline: execDeadline(t.tStar, publishWindow(m)) };
}

/** `PendingOrder::executable`: execute_order is accepted strictly before the deadline. */
export const executable = (now: number, deadline: number) => now < deadline;
/** `PendingOrder::expired`: cancel_expired is accepted at or after it. */
export const expired = (now: number, deadline: number) => now >= deadline;

/**
 * `execute_order`'s margin time: the deadline when the initial margin in
 * force there is higher than at t* (the pre-close window), else t*. Commit
 * checks the leverage, and execution prices the margin, at that time.
 */
export function marginTime(m: MarketState, tStar: number, deadline: number): number {
  return marginRatios(m, deadline)[0] > marginRatios(m, tStar)[0] ? deadline : tStar;
}

// ---------------------------------------------------------------------------
// The commit rules that are not about one order kind
// ---------------------------------------------------------------------------

/**
 * `params_for_order` (state/pool.rs): no pool-params change can take effect
 * while an order is live. A proposal already due is applied by the commit
 * itself ('apply': the order is then judged on the proposed params); one
 * due before the order's deadline refuses it (PoolParamsChangePending).
 */
export function paramsForOrder(pool: Pick<LpPoolAccount, 'pendingParamsAt'>, now: number, deadline: number): 'none' | 'apply' | 'PoolParamsChangePending' {
  const at = pool.pendingParamsAt;
  if (at === 0n) return 'none';
  if (BigInt(now) >= at) return 'apply';
  return BigInt(deadline) <= at ? 'none' : 'PoolParamsChangePending';
}

/** `Market::oracle_for_order`: a feed rotation due before the deadline refuses the commit (OracleChangePending). */
export function oracleForOrder(m: Pick<MarketState, 'pendingOracleAt'>, deadline: number): boolean {
  return m.pendingOracleAt === 0n || BigInt(deadline) <= m.pendingOracleAt;
}

/**
 * The pool an order commit judges: the pool-params rule applied (a due
 * proposal becomes the params) and the bad debt due for write-off written
 * off (`write_off_due`), or the refusal of the params rule.
 */
function poolForOrder(m: MarketState, pool: LpPoolAccount, tc: number, deadline: number): LpPoolAccount | 'PoolParamsChangePending' {
  const rule = paramsForOrder(pool, tc, deadline);
  if (rule === 'PoolParamsChangePending') return rule;
  const p = rule === 'apply' ? { ...pool, params: pool.pendingParams, pendingParamsAt: 0n } : pool;
  return poolAfterWriteOff(m, p, tc);
}

// ---------------------------------------------------------------------------
// Bounds and reserves (pool_math.rs, commit_order.rs)
// ---------------------------------------------------------------------------

/** `within_band`: a buy's bound at least `mark·(1 − band)`, a sell's at most `mark·(1 + band)`. */
export function withinBand(buy: boolean, acceptablePrice: bigint, mark: bigint): boolean {
  const a = acceptablePrice * BPS;
  return buy ? a >= mark * (BPS - ORDER_BAND_BPS) : a <= mark * (BPS + ORDER_BAND_BPS);
}

/** `bound_covers_size`: the notional bound at least `1 − band` of `size·mark`. */
export function boundCoversSize(bound: bigint, size: bigint, mark: bigint): boolean {
  return bound >= ((size * mark) / SCALE) * (BPS - ORDER_BAND_BPS) / BPS;
}

/**
 * `open_notional_bound`: the largest notional a fill within the bounds can
 * have, `floor(max_collateral·leverage/1000)`, and for a buy also
 * `floor(size·acceptable/1e6)`. Null for a leverage of 0.
 */
export function openNotionalBound(buy: boolean, size: bigint, acceptablePrice: bigint, maxCollateral: bigint, leverage: bigint): bigint | null {
  if (leverage <= 0n) return null;
  const byMargin = (maxCollateral * leverage) / 1_000n;
  if (!buy) return byMargin;
  const byPrice = (size * acceptablePrice) / SCALE;
  return byPrice < byMargin ? byPrice : byMargin;
}

/** `open_fee_reserve`: `ceil(bound·open_fee_bps/1e4)`. */
export const openFeeReserve = (bound: bigint, openFeeBps: bigint) => pm.ceilU(bound * openFeeBps, BPS);

export interface OpenReserve {
  /** `open_notional_bound`, reserved as pending house notional. */
  bound: bigint;
  /** The open fee on the bound. */
  openFee: bigint;
  keeperFee: bigint;
  /** `max_collateral + openFee + keeperFee`: moved from the free balance into `reserved_collateral` at commit. */
  reserved: bigint;
}

/** What an open commit reserves (open_commit_check step 8). Null for a leverage of 0. */
export function openReserve(
  m: Pick<MarketState, 'keeperFee'>,
  openFeeBps: bigint,
  isLong: boolean,
  size: bigint,
  leverage: bigint,
  acceptablePrice: bigint,
  maxCollateral: bigint
): OpenReserve | null {
  const bound = openNotionalBound(isLong, size, acceptablePrice, maxCollateral, leverage);
  if (bound === null) return null;
  const openFee = openFeeReserve(bound, openFeeBps);
  return { bound, openFee, keeperFee: m.keeperFee, reserved: maxCollateral + openFee + m.keeperFee };
}

/** A close (and an LP claim) reserves `min(keeper_fee, free balance)` (D57 (5)): a trader whose money is all in the position can still close. */
export const closeReserve = (keeperFee: bigint, freeBalance: bigint) => (keeperFee < freeBalance ? keeperFee : freeBalance);
/** An LP deposit reserves `amount + keeper_fee`. */
export const lpDepositReserve = (amount: bigint, keeperFee: bigint) => amount + keeperFee;

/**
 * How far an open's execution price may sit from the oracle price its
 * margin is measured against, bps: the skew premium (`max_impact_bps`) and,
 * on markets that fill at price ± conf (D57 (6)), the confidence band too,
 * compounded.
 */
export function fillPadBps(m: MarketState, pool: LpPoolAccount): bigint {
  const impact = pool.params.maxImpactBps;
  const conf = m.confAdverseFill ? (m.maxConfidenceBps > 0 ? BigInt(m.maxConfidenceBps) : DEFAULT_MAX_CONFIDENCE_BPS) : 0n;
  const pad = impact + conf + ceilDiv(impact * conf, BPS);
  return pad < BPS - 1n ? pad : BPS - 1n;
}

/**
 * The worst execution price the default `max_collateral` covers: a long
 * fills at or below its acceptable price, so that; a short fills at or above
 * its own, unbounded, so the quoted execution price `slippageBps` worse the
 * other way (D57 design changes: "the client default for shorts uses margin
 * at displayed price·(1 + slippage)").
 */
export function worstFillPrice(isLong: boolean, quotedExec: bigint, acceptablePrice: bigint, slippageBps: number): bigint {
  if (isLong) return acceptablePrice;
  const s = BigInt(Math.max(0, Math.round(slippageBps)));
  return pm.ceilU(quotedExec * (BPS + s), BPS);
}

/**
 * The default `max_collateral` of an open: at least `venue_margin` of every
 * fill the order can get up to `worstExec`, so that another trader's skew
 * cannot turn an honest fill into a charged collateral miss (D57 (5)). With
 * the margin time `marginTime` (the stricter of t* and the deadline) and
 * `pad = fillPadBps`, the oracle can sit up to `pad` either side of the
 * execution price, so it takes the base margin at `worstExec`, the initial
 * margin on the notional at the highest such oracle, and the adverse PnL of
 * the widest gap: `max(⌈N·1000/lev⌉, ⌈⌈N·1e4/(1e4 − pad)⌉·IM/1e4⌉) +
 * ⌈N·pad/(1e4 − pad)⌉`. Null for an invalid leverage (ExcessiveLeverage at
 * commit) or a size or price of 0.
 */
export function defaultMaxCollateral(
  m: MarketState,
  pool: LpPoolAccount,
  size: bigint,
  leverage: bigint,
  worstExec: bigint,
  tStar: number,
  deadline: number
): bigint | null {
  if (leverage <= 0n || size <= 0n || worstExec <= 0n) return null;
  const [imr] = marginRatios(m, marginTime(m, tStar, deadline));
  if (leverage * imr > 10_000_000n) return null;
  const pad = fillPadBps(m, pool);
  const nFill = (size * worstExec) / SCALE;
  const nCeil = ceilDiv(size * worstExec, SCALE);
  const base = ceilDiv(nFill * 1_000n, leverage);
  const imOracle = ceilDiv(ceilDiv(nCeil * BPS, BPS - pad) * imr, BPS);
  const adverse = ceilDiv(nCeil * pad, BPS - pad);
  return max(base, imOracle) + adverse;
}

// ---------------------------------------------------------------------------
// Local pre-checks: the program's commit refusals, in its order
// ---------------------------------------------------------------------------

/** The account fields a commit reads. */
export interface OrderUser {
  collateralBalance: bigint;
  houseEntryNotional: bigint;
  pendingHouseNotional: bigint;
}

export interface OpenCommitParams {
  isLong: boolean;
  size: bigint;
  /** 3 decimals: 10x = 10_000. */
  leverage: bigint;
  acceptablePrice: bigint;
  maxCollateral: bigint;
}

export type OpenCommitCheck =
  | { ok: true; tStar: number; execDeadline: number; bound: bigint; reserved: bigint }
  | { ok: false; error: string };

/**
 * commit_order's refusals before anything is written, in the program's
 * order: the market's constraints (MarketSettled, MarketPaused), the pinned
 * price (`priceRejection`: `validatePrice`'s refusal of it, which
 * `read_pinned_anchor` reports before anything else), the times
 * (ClockBehindFeed), the pool-params rule (PoolParamsChangePending), the
 * feed-rotation rule (OracleChangePending), then `open_commit_check` steps
 * 1–9 on the pool as `write_off_due` leaves it: side and size, leverage and
 * session at the clock, the price and margin bounds, LPs, the gross OI cap
 * counting pending OI, the session at t*, the leverage under the initial
 * margin at t* and the deadline, the bounds' own rules, the band around the
 * pinned price, the reserve, and cap option A's caps at the pinned price
 * (`checkOpenCaps` with exec = mark and the account's pending bounds).
 * `tc` is the cluster clock, `anchorPublishTime` and `mark` the pinned
 * feed's publish time and 6-dp price.
 */
export function openCommitCheck(
  m: MarketState,
  pool: LpPoolAccount,
  user: OrderUser,
  p: OpenCommitParams,
  anchorPublishTime: number,
  mark: bigint,
  tc: number,
  priceRejection: PriceRejection | null = null
): OpenCommitCheck {
  const no = (error: string): OpenCommitCheck => ({ ok: false, error });
  if (isSettled(m)) return no('MarketSettled');
  if (m.isPaused) return no('MarketPaused');
  if (priceRejection) return no(priceRejection);
  const times = orderTimes(m, tc, anchorPublishTime);
  if (!times.ok) return no('ClockBehindFeed');
  const pl = poolForOrder(m, pool, tc, times.execDeadline);
  if (pl === 'PoolParamsChangePending') return no(pl);
  if (!oracleForOrder(m, times.execDeadline)) return no('OracleChangePending');

  // 1. size, then open_gates at the clock
  if (p.size <= 0n) return no('PositionTooSmall');
  if (p.leverage <= 0n || p.leverage > m.maxLeverage) return no('ExcessiveLeverage');
  if (!isOpen(m.sessionSchedule, tc)) return no('MarketClosed');
  // 2–3. bounds, LPs, the gross OI cap with pending OI
  if (p.acceptablePrice <= 0n) return no('PriceBoundRequired');
  if (p.maxCollateral <= 0n) return no('InvalidOrderParams');
  if (pl.lpShares <= 0n) return no('PoolHasNoLps');
  if (!oiFits(m, p.isLong, p.size)) return no('OpenInterestCapExceeded');
  // 4–5. the session and the leverage at t* and the deadline
  const { tStar, execDeadline: deadline } = times;
  if (!isOpen(m.sessionSchedule, tStar)) return no('MarketClosed');
  const im = max(marginRatios(m, tStar)[0], marginRatios(m, deadline)[0]);
  if (p.leverage * im > 10_000_000n) return no('ExcessiveLeverage');
  // 6. the bounds' own rules
  const nA = (p.size * p.acceptablePrice) / SCALE;
  if (p.isLong && nA <= 0n) return no('PositionTooSmall');
  if (!p.isLong && p.maxCollateral < ceilDiv(nA * 1_000n, p.leverage)) return no('MaxCollateralExceeded');
  // 7. the band around the pinned price
  const r = openReserve(m, pl.params.openFeeBps, p.isLong, p.size, p.leverage, p.acceptablePrice, p.maxCollateral)!;
  if (!withinBand(p.isLong, p.acceptablePrice, mark)) return no('SlippageExceeded');
  if (!boundCoversSize(r.bound, p.size, mark)) return no('MaxCollateralExceeded');
  // 8. the reserve
  if (r.reserved > user.collateralBalance) return no('InsufficientCollateral');
  // 9. cap option A at the pinned price
  const v = poolView(pl, m, mark, tc);
  if (!v) return no('MathOverflow');
  const house = houseWithPending(user.houseEntryNotional, user.pendingHouseNotional);
  const cap = checkOpenCaps(m, pl, v, p.isLong, p.size, mark, house, r.bound, tc, mark);
  if (cap) return no(cap);
  return { ok: true, tStar, execDeadline: deadline, bound: r.bound, reserved: r.reserved };
}

export type CloseCommitCheck = { ok: true; tStar: number; execDeadline: number; reserved: bigint } | { ok: false; error: string };

/**
 * commit_close's refusals, in the program's order: MarketSettled (a settled
 * market's positions close through close_settled_position), the position's
 * constraints (PositionNotOpen for an Opening one, PositionAlreadyClosed,
 * ClosePending), the pinned price (`priceRejection`, as for opens), the
 * times, the params and feed rules, the session at the
 * clock and at t*, then the exit-cap rule at the pinned price
 * (`reserved_close_caps`: a close that does not raise the real |net| is
 * never refused). A pause does not stop a close.
 */
export function closeCommitCheck(
  m: MarketState,
  pool: LpPoolAccount,
  position: { isLong: boolean; size: bigint; status: 'open' | 'opening' | 'closed' | 'liquidated'; closeOrderNonce: bigint },
  freeBalance: bigint,
  anchorPublishTime: number,
  mark: bigint,
  tc: number,
  priceRejection: PriceRejection | null = null
): CloseCommitCheck {
  const no = (error: string): CloseCommitCheck => ({ ok: false, error });
  if (isSettled(m)) return no('MarketSettled');
  if (position.status === 'opening') return no('PositionNotOpen');
  if (position.status !== 'open') return no('PositionAlreadyClosed');
  if (position.closeOrderNonce !== 0n) return no('ClosePending');
  if (priceRejection) return no(priceRejection);
  const times = orderTimes(m, tc, anchorPublishTime);
  if (!times.ok) return no('ClockBehindFeed');
  const pl = poolForOrder(m, pool, tc, times.execDeadline);
  if (pl === 'PoolParamsChangePending') return no(pl);
  if (!oracleForOrder(m, times.execDeadline)) return no('OracleChangePending');
  for (const t of [tc, times.tStar]) if (!isOpen(m.sessionSchedule, t)) return no('MarketClosed');
  const v = poolView(pl, m, mark, tc);
  if (!v) return no('MathOverflow');
  const cap = checkCloseCaps(m, pl, v, position.isLong, position.size, mark, tc, mark);
  if (cap) return no(cap);
  return { ok: true, tStar: times.tStar, execDeadline: times.execDeadline, reserved: closeReserve(m.keeperFee, freeBalance) };
}

/** `lp_pool::in_quiet`: inside the reopen quiet time Q after a session open. */
function inLpQuiet(m: MarketState, pool: LpPoolAccount, t: number): boolean {
  const since = secondsSinceOpen(m.sessionSchedule, t);
  return since !== null && since < Number(pool.params.lpReopenQuietSecs);
}

export type LpCommitCheck = { ok: true; tStar: number; execDeadline: number; reserved: bigint } | { ok: false; error: string };

/**
 * commit_lp_deposit's refusals, in the program's order: MarketSettled,
 * MarketPaused, the times and rules, then `lp_deposit_commit_check`
 * (InvalidLpAmount, PoolHasNoLps, MarketClosed at the clock, the session and
 * the reopen quiet time at t* (LpFlowWindowClosed), PoolAdlPending after the
 * write-off, the reserve `amount + keeper_fee`). Funding is never a
 * refusal: execution cranks it to t* itself. The seed deposit (no LPs yet)
 * stays immediate (lp_deposit).
 */
export function lpDepositCommitCheck(m: MarketState, pool: LpPoolAccount, freeBalance: bigint, amount: bigint, anchorPublishTime: number, tc: number): LpCommitCheck {
  const no = (error: string): LpCommitCheck => ({ ok: false, error });
  if (isSettled(m)) return no('MarketSettled');
  if (m.isPaused) return no('MarketPaused');
  const times = orderTimes(m, tc, anchorPublishTime);
  if (!times.ok) return no('ClockBehindFeed');
  const pl = poolForOrder(m, pool, tc, times.execDeadline);
  if (pl === 'PoolParamsChangePending') return no(pl);
  if (!oracleForOrder(m, times.execDeadline)) return no('OracleChangePending');
  if (amount <= 0n) return no('InvalidLpAmount');
  if (pl.lpShares <= 0n) return no('PoolHasNoLps');
  if (!isOpen(m.sessionSchedule, tc)) return no('MarketClosed');
  if (!isOpen(m.sessionSchedule, times.tStar)) return no('MarketClosed');
  if (inLpQuiet(m, pl, times.tStar)) return no('LpFlowWindowClosed');
  if (pl.pendingBadDebtLong > 0n || pl.pendingBadDebtShort > 0n) return no('PoolAdlPending');
  const reserved = lpDepositReserve(amount, m.keeperFee);
  if (reserved > freeBalance) return no('InsufficientCollateral');
  return { ok: true, tStar: times.tStar, execDeadline: times.execDeadline, reserved };
}

/**
 * commit_lp_withdraw's refusals, in the program's order: MarketSettled (a
 * settled LP claims through lp_withdraw, immediately), the pinned price
 * (`priceRejection`, as for opens), the times and rules,
 * then `lp_claim_commit_check`: a request (NoWithdrawalPending), no claim
 * pending on it (WithdrawalClaimPending), the delay and the claim window at
 * the clock, MarketClosed at the clock, the exit gates at t* (session, W,
 * Q), PoolAdlPending after the write-off. The reserve is `min(keeper_fee,
 * free balance)`.
 */
export function lpClaimCommitCheck(
  m: MarketState,
  pool: LpPoolAccount,
  pos: LpPositionAccount,
  freeBalance: bigint,
  anchorPublishTime: number,
  tc: number,
  priceRejection: PriceRejection | null = null
): LpCommitCheck {
  const no = (error: string): LpCommitCheck => ({ ok: false, error });
  if (isSettled(m)) return no('MarketSettled');
  if (priceRejection) return no(priceRejection);
  const times = orderTimes(m, tc, anchorPublishTime);
  if (!times.ok) return no('ClockBehindFeed');
  const pl = poolForOrder(m, pool, tc, times.execDeadline);
  if (pl === 'PoolParamsChangePending') return no(pl);
  if (!oracleForOrder(m, times.execDeadline)) return no('OracleChangePending');
  if (pos.pendingShares <= 0n) return no('NoWithdrawalPending');
  if (pos.claimNonce !== 0n) return no('WithdrawalClaimPending');
  if (BigInt(tc) < pos.unlockAt) return no('WithdrawalDelayNotElapsed');
  const p = pl.params;
  if (pos.claimWindowSecs > 0n) {
    const window = pm.effectiveClaimWindowSecs(m.sessionSchedule, pos.claimWindowSecs, p.weekendCapWindowSecs, p.lpReopenQuietSecs);
    if (BigInt(openSecondsBetween(m.sessionSchedule, Number(pos.unlockAt), tc)) > window) return no('WithdrawalExpired');
  }
  if (!isOpen(m.sessionSchedule, tc)) return no('MarketClosed');
  const t = times.tStar;
  if (!isOpen(m.sessionSchedule, t)) return no('MarketClosed');
  if (inPreCloseWindow(m.sessionSchedule, t, Number(p.weekendCapWindowSecs))) return no('LpFlowWindowClosed');
  if (inLpQuiet(m, pl, t)) return no('LpFlowWindowClosed');
  if (pl.pendingBadDebtLong > 0n || pl.pendingBadDebtShort > 0n) return no('PoolAdlPending');
  return { ok: true, tStar: t, execDeadline: times.execDeadline, reserved: closeReserve(m.keeperFee, freeBalance) };
}

// ---------------------------------------------------------------------------
// After the commit: the order's life (D57 "Disjoint deadlines")
// ---------------------------------------------------------------------------

/**
 * After this long since the commit by the cluster clock (t_c, the order's
 * committed_at) without an outcome, the UI says it is waiting for a keeper;
 * the order stays executable until its deadline.
 */
export const AWAITING_KEEPER_SECS = 30;
/** How often a pending order and its position are polled. */
export const ORDER_POLL_MS = 1_000;

/** How an order ended, from its closing transaction's event (events.rs). */
export type OrderOutcome =
  | {
      outcome: 'filled';
      kind: OrderKindName;
      /** OrderExecuted.fill_price / exec_price (6 dp): the update's price, and with the skew premium. */
      fillPrice: bigint;
      execPrice: bigint;
      publishTime: number;
      keeperFee: bigint;
      refund: bigint;
      /** A close: PositionClosed.payout, credited to the collateral balance before the keeper fee taken from it. */
      payout?: bigint;
      /** An LP deposit: shares minted (LpDeposited.shares); a claim: the value paid (LpWithdrawn.value). */
      shares?: bigint;
      value?: bigint;
      signature?: string;
    }
  | {
      outcome: 'notFilled';
      kind: OrderKindName;
      /** The PerpsError name of the failed check (OrderNotFilled.reason). */
      reason: string;
      traderCaused: boolean;
      keeperFee: bigint;
      refund: bigint;
      /** The would-be execution price, 0 when not reached. */
      execPrice: bigint;
      oraclePrice: bigint;
      publishTime: number;
      signature?: string;
    }
  | { outcome: 'cancelled'; kind: OrderKindName; cause: CancelCause; refund: bigint; signature?: string }
  /** The order account is gone but no transaction told how (pruned history). */
  | { outcome: 'resolved'; kind: OrderKindName; filled: boolean | null };

/** Unix seconds as a local HH:MM:SS, for fill and cancel times. */
export const clockTime = (t: number) =>
  new Date(t * 1000).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false });

/** A tracked order's state: signing → committed → awaitingKeeper (30 s) → expired (cluster clock ≥ deadline) → resolved. */
export type OrderPhase = 'signing' | 'committed' | 'awaitingKeeper' | 'expired' | 'resolved' | 'failed';

/**
 * The phase of an order still open on chain, from the cluster clock: past
 * its deadline it can only be cancelled (cancel_expired), which anyone may
 * send, the owner included; before it, `awaitingKeeper` once 30 s passed
 * since its commit (committed_at) with no outcome. Both are timed from the
 * order's own cluster times, so an order found after a reload shows the
 * same phase as one tracked from its commit. The order can still fill until
 * the deadline, so the UI keeps watching.
 */
export function pendingPhase(clusterNow: number, committedAt: number, deadline: number): 'committed' | 'awaitingKeeper' | 'expired' {
  if (expired(clusterNow, deadline)) return 'expired';
  return clusterNow - committedAt >= AWAITING_KEEPER_SECS ? 'awaitingKeeper' : 'committed';
}

/** An event as Anchor's EventParser yields it (camelCase name and fields; u64 as BN, keys as PublicKey). */
export interface ParsedEvent {
  name: string;
  data: Record<string, unknown>;
}

/** An event's name as events.rs spells it: Anchor's coder camelCases it (`orderExecuted`). */
const eventName = (e: ParsedEvent) => e.name.charAt(0).toUpperCase() + e.name.slice(1);

const keyStr = (x: unknown) => (x && typeof (x as { toBase58?: () => string }).toBase58 === 'function' ? (x as { toBase58: () => string }).toBase58() : String(x));
const bigOf = (x: unknown): bigint => (x === undefined || x === null ? 0n : BigInt(String(x)));

/**
 * The outcome of order `order` among a transaction's events: OrderExecuted
 * (with the PositionClosed payout, or the LpDeposited shares / LpWithdrawn
 * value, of the same transaction), OrderNotFilled (its reason code named
 * with `errorNameOf`), or OrderCancelled. Null when none of them is about
 * this order.
 */
export function outcomeFromEvents(events: ParsedEvent[], order: string, errorNameOf: (code: number) => string | undefined): OrderOutcome | null {
  for (const e of events) {
    const name = eventName(e);
    if (!['OrderExecuted', 'OrderNotFilled', 'OrderCancelled'].includes(name) || keyStr(e.data.order) !== order) continue;
    const kind = orderKindName(Number(e.data.kind)) ?? 'open';
    if (name === 'OrderExecuted') {
      const position = keyStr(e.data.position);
      const closed = events.find((x) => eventName(x) === 'PositionClosed' && keyStr(x.data.position) === position);
      const deposited = events.find((x) => eventName(x) === 'LpDeposited');
      const withdrawn = events.find((x) => eventName(x) === 'LpWithdrawn');
      return {
        outcome: 'filled',
        kind,
        fillPrice: bigOf(e.data.fillPrice),
        execPrice: bigOf(e.data.execPrice),
        publishTime: Number(bigOf(e.data.publishTime)),
        keeperFee: bigOf(e.data.keeperFee),
        refund: bigOf(e.data.refund),
        payout: closed ? bigOf(closed.data.payout) : undefined,
        shares: kind === 'lpDeposit' && deposited ? bigOf(deposited.data.shares) : undefined,
        value: kind === 'lpWithdraw' && withdrawn ? bigOf(withdrawn.data.value) : undefined,
      };
    }
    if (name === 'OrderNotFilled') {
      const code = Number(e.data.reason);
      return {
        outcome: 'notFilled',
        kind,
        reason: errorNameOf(code) ?? `Error ${code}`,
        traderCaused: !!e.data.traderCaused,
        keeperFee: bigOf(e.data.keeperFee),
        refund: bigOf(e.data.refund),
        execPrice: bigOf(e.data.execPrice),
        oraclePrice: bigOf(e.data.oraclePrice),
        publishTime: Number(bigOf(e.data.publishTime)),
      };
    }
    return { outcome: 'cancelled', kind, cause: CANCEL_CAUSES[Number(e.data.cause)] ?? 'expired', refund: bigOf(e.data.refund) };
  }
  return null;
}
