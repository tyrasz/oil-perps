// The price pusher's decisions (docs/lp-pool.md §18 #21, D54, D56, D57 (2)),
// free of I/O so the self-test can cover them: when a market's push-feed
// account needs a newer Hermes update, how far the stored price lags Hermes,
// and whether the heartbeat keeps it young enough for liquidations.

export interface PusherPolicy {
  /** Push when Hermes has moved at least this far from the stored price (bps). */
  deviationBps: number;
  /** Push when the stored update is at least this old (s), whatever the price. */
  heartbeatSecs: number;
  /**
   * Push when the confidence ratio (conf / |price|, in bps) differs from the
   * stored one by at least this much (bps). perps-core refuses a price whose
   * ratio is above the market's max_confidence_bps, so a widening band is
   * news even when the price has not moved.
   */
  confChangeBps: number;
  /** Report the feed as lagging when the stored price is this far from Hermes (bps). */
  lagAlertBps: number;
  /**
   * Seconds a heartbeat push takes to land once the account is due: up to a
   * poll, then Hermes, building and confirmation. The account is that much
   * older than the heartbeat when the push lands, and liquidate and adl
   * refuse it past the market's `liq_max_age_secs` (D57 (2)).
   */
  pushLatencySecs: number;
}

/**
 * The keeper's `LIQ_AGE_GUARD_SECS` (backend/keeper/src/liquidator.rs, D57
 * (2)): its liquidation and ADL passes skip a pinned price whose age plus
 * this much landing time is past the market's `liq_max_age_secs`. The
 * self-test pins it to the keeper's source.
 */
export const KEEPER_LIQ_AGE_GUARD_SECS = 2;

/**
 * Defaults from §18 #21: a deviation threshold well under the round-trip fee
 * (5 + 50 bps with initialize-market.ts's values; at most 10 bps) and a
 * heartbeat well under `MAX_PRICE_AGE_SECS` (60 s; at most 10 s, 5 by default).
 * D57 (2): 5 s + 3 s of push latency + the keeper's 2 s guard stays within
 * liquidation's 15 s; the on-chain age reached 8.9 s in D56's live run.
 */
export const DEFAULT_POLICY: PusherPolicy = { deviationBps: 10, heartbeatSecs: 5, confChangeBps: 5, lagAlertBps: 10, pushLatencySecs: 3 };

/**
 * The policy's bounds: §18 #21's maxima, and an alert line at or above the
 * push line. With `liqMaxAgeSecs` (a market's `liq_max_age_secs`, D57 (2)),
 * also `heartbeat + push latency + KEEPER_LIQ_AGE_GUARD_SECS <=
 * liqMaxAgeSecs`. A quiet feed's pinned account is up to heartbeat + push
 * latency old when the next push lands; past the bound liquidate and adl
 * refuse it (`StaleOraclePrice`), and within the guard of it the keeper
 * already skips its passes. Either way liquidations stop for part of every
 * quiet cycle.
 */
export function checkPolicy(p: PusherPolicy, liqMaxAgeSecs?: number, market = 'a market'): void {
  if (!Number.isFinite(p.deviationBps) || p.deviationBps <= 0 || p.deviationBps > 10) {
    throw new Error(`deviation threshold ${p.deviationBps} bps: must be in (0, 10] (docs/lp-pool.md §18 #21)`);
  }
  if (!Number.isFinite(p.heartbeatSecs) || p.heartbeatSecs <= 0 || p.heartbeatSecs > 10) {
    throw new Error(`heartbeat ${p.heartbeatSecs} s: must be in (0, 10] (docs/lp-pool.md §18 #21)`);
  }
  if (!Number.isFinite(p.confChangeBps) || p.confChangeBps <= 0 || p.confChangeBps > 100) {
    throw new Error(`confidence change ${p.confChangeBps} bps: must be in (0, 100]`);
  }
  if (!Number.isFinite(p.lagAlertBps) || p.lagAlertBps < p.deviationBps) {
    throw new Error(`lag alert ${p.lagAlertBps} bps: must be at least the deviation threshold`);
  }
  if (!Number.isFinite(p.pushLatencySecs) || p.pushLatencySecs < 0 || p.pushLatencySecs > 30) {
    throw new Error(`push latency ${p.pushLatencySecs} s: must be in [0, 30]`);
  }
  if (liqMaxAgeSecs !== undefined && p.heartbeatSecs + p.pushLatencySecs + KEEPER_LIQ_AGE_GUARD_SECS > liqMaxAgeSecs) {
    throw new Error(
      `heartbeat ${p.heartbeatSecs} s + push latency ${p.pushLatencySecs} s + the keeper's ${KEEPER_LIQ_AGE_GUARD_SECS} s landing guard: ` +
        `must stay within ${market}'s liq_max_age_secs (${liqMaxAgeSecs} s), or the keeper skips its liquidation and ADL passes ` +
        `before each heartbeat push lands (docs/lp-pool.md D57 (2))`
    );
  }
}

/**
 * The cluster clock (`Clock::unix_timestamp`) from the Clock sysvar's data
 * (slot, epoch_start_timestamp, epoch, leader_schedule_epoch,
 * unix_timestamp), or null if it is too short. perps-core measures a price's
 * age against it, not wall time, which runs about a second ahead (D57 (3)).
 */
export function clockUnixTimestamp(data: Uint8Array): number | null {
  if (data.length < 40) return null;
  return Number(new DataView(data.buffer, data.byteOffset, data.byteLength).getBigInt64(32, true));
}

/** A price and its publish time, as Hermes or the account has it (integer price and conf at `exponent`). */
export interface Quote {
  price: bigint;
  /** absent where only the price matters (the watcher's lag test) */
  conf?: bigint;
  exponent: number;
  publishTime: number;
}

export type Decision =
  /** No account yet: the first push creates it (before initialize_market can run). */
  | { push: true; reason: 'missing' }
  | { push: true; reason: 'deviation'; bps: number }
  | { push: true; reason: 'confidence'; fromBps: number; toBps: number }
  | { push: true; reason: 'heartbeat'; ageSecs: number }
  /** Hermes has nothing newer than the account: the market is closed, or Hermes is behind. */
  | { push: false; reason: 'nothingNewer' }
  | { push: false; reason: 'withinPolicy'; bps: number; ageSecs: number };

/** |a − b| / b in bps, with `a` and `b` brought to the same exponent first. */
export function deviationBps(a: Quote, b: Quote): number {
  const e = Math.min(a.exponent, b.exponent);
  const scale = (q: Quote) => q.price * 10n ** BigInt(q.exponent - e);
  const x = scale(a);
  const y = scale(b);
  if (y <= 0n) return Number.POSITIVE_INFINITY;
  const diff = x > y ? x - y : y - x;
  // Integer bps, rounded up so a threshold is never undercut by truncation
  return Number((diff * 10_000n + y - 1n) / y);
}

/** conf / |price| in bps (two decimals); infinite for a zero price. */
export function confRatioBps(q: Quote): number {
  const p = q.price < 0n ? -q.price : q.price;
  if (p === 0n) return Number.POSITIVE_INFINITY;
  return Number(((q.conf ?? 0n) * 1_000_000n) / p) / 100;
}

/**
 * Whether to push `hermes` over `stored` (the account's update, or null if
 * the account does not exist) at clock `now`. A newer publish time is
 * required for any push: the push oracle skips an update that is not newer
 * (the transaction succeeds and changes nothing, so it would only cost
 * fees), and off hours Hermes repeats the last one.
 */
export function decide(stored: Quote | null, hermes: Quote, now: number, p: PusherPolicy): Decision {
  if (!stored) return { push: true, reason: 'missing' };
  if (hermes.publishTime <= stored.publishTime) return { push: false, reason: 'nothingNewer' };
  const bps = deviationBps(hermes, stored);
  if (bps >= p.deviationBps) return { push: true, reason: 'deviation', bps };
  if (hermes.conf !== undefined && stored.conf !== undefined) {
    const fromBps = confRatioBps(stored);
    const toBps = confRatioBps(hermes);
    if (Math.abs(toBps - fromBps) >= p.confChangeBps) return { push: true, reason: 'confidence', fromBps, toBps };
  }
  const ageSecs = now - stored.publishTime;
  if (ageSecs >= p.heartbeatSecs) return { push: true, reason: 'heartbeat', ageSecs };
  return { push: false, reason: 'withinPolicy', bps, ageSecs };
}

/**
 * Whether the stored price lags Hermes past the alert line, which is the
 * signal to pause the market (§18 #21): only while Hermes is newer, since
 * an equal publish time is the same price.
 */
export function lagging(stored: Quote | null, hermes: Quote, p: Pick<PusherPolicy, 'lagAlertBps'>): boolean {
  if (!stored) return true;
  if (hermes.publishTime <= stored.publishTime) return false;
  return deviationBps(hermes, stored) >= p.lagAlertBps;
}

/** Exponential backoff with full jitter: base · 2^n, capped, times a random factor in [0.5, 1]. */
export function backoffMs(failures: number, baseMs: number, capMs: number, rand = Math.random): number {
  if (failures <= 0) return 0;
  const raw = Math.min(capMs, baseMs * 2 ** Math.min(failures - 1, 20));
  return Math.round(raw * (0.5 + 0.5 * rand()));
}

/** The `pct` percentile (0–100) of `xs`, nearest rank; 0 for none. */
export function percentile(xs: number[], pct: number): number {
  if (!xs.length) return 0;
  const s = [...xs].sort((a, b) => a - b);
  const i = Math.min(s.length - 1, Math.max(0, Math.ceil((pct / 100) * s.length) - 1));
  return s[i];
}

/** The compute-unit price to bid: a percentile of recent fees, clamped to [min, max]. */
export function priorityFee(recent: number[], pct: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, Math.round(percentile(recent.filter((f) => f > 0), pct))));
}
