// The delayed-order price rule (docs/lp-pool.md D57; the design's "The price
// rule" and "Anchoring t*") as pure functions, for the step-0 tools
// (src/capture.ts, src/clocklag.ts) and later the executor. They mirror
// perps-core's checks exactly, to the second, so a tool that says an update
// qualifies agrees with execute_order:
//
//   prev_publish_time < t* <= publish_time <= t* + publish_window
//   t* = max(t_c + lead, p_c) + min_delay   (Market::order_target_time; lead 0 for now)
//
// t_c is the cluster clock (Clock::unix_timestamp) at commit and p_c the
// publish_time stored in the market's pinned feed account at commit. The
// window (prev_publish_time, publish_time] holds t*, so only the first update
// at or after t* qualifies, provided prev_publish_time is the publish time of
// the update before it on Pythnet; the capture checks that against Hermes.
// Times are whole Unix seconds, as on chain (i64, compared exactly).
import { percentile } from './policy';

/** Seconds after the window during which execute_order is still accepted (design "Disjoint deadlines"). */
export const EXEC_GRACE_SECS = 15;
/** D57 (3): default `min_delay_secs` (bounds 1..=30). */
export const DEFAULT_MIN_DELAY_SECS = 3;
/** D57 (4): default `publish_window_secs` (bounds 5..=40). */
export const DEFAULT_PUBLISH_WINDOW_SECS = 30;

export type WindowRejection = 'BeforeTarget' | 'NotFirst' | 'PastWindow';
export type WindowCheck = { ok: true } | { ok: false; reason: WindowRejection };

function secs(name: string, v: number): void {
  if (!Number.isSafeInteger(v)) throw new RangeError(`${name} must be whole seconds, got ${v}`);
}

/**
 * Whether an update with (`prev`, `publish`) is the one an order with target
 * `tStar` fills at: prev_publish_time < t* <= publish_time <= t* + publish_window.
 * Checked in this order, so an update failing several conditions reports the first:
 * - BeforeTarget: publish < t* (an update from before the target);
 * - NotFirst: prev >= t* (a later update: an earlier one already covered t*);
 * - PastWindow: publish > t* + window (the first update came too late).
 */
export function inOrderWindow(prev: number, publish: number, tStar: number, windowSecs: number): WindowCheck {
  for (const [n, v] of [['prev', prev], ['publish', publish], ['tStar', tStar], ['window', windowSecs]] as const) secs(n, v);
  if (publish < tStar) return { ok: false, reason: 'BeforeTarget' };
  if (prev >= tStar) return { ok: false, reason: 'NotFirst' };
  if (publish > tStar + windowSecs) return { ok: false, reason: 'PastWindow' };
  return { ok: true };
}

/**
 * commit's refusal (Market::clock_behind_feed): the pinned feed is ahead of
 * the lead-corrected clock by more than min_delay, p_c - (t_c + lead) >
 * min_delay, so the clock visibly lags. The lead moves the line as it moves
 * t*'s clock term; with the lead at 0 (D57 (3)) it is p_c - t_c > min_delay.
 * Arguments in the Rust order, (t_c, p_c, ...), as targetTime takes them.
 */
export function clockBehindFeed(tc: number, pc: number, minDelay: number, leadEst = 0): boolean {
  return pc - (tc + leadEst) > minDelay;
}

export type TargetTime = { ok: true; tStar: number } | { ok: false; reason: 'ClockBehindFeed'; aheadSecs: number };

/**
 * An order's target, as Market::order_target_time: t* = max(t_c + lead_est,
 * p_c) + min_delay, refused with ClockBehindFeed (clockBehindFeed above).
 * `leadEst` is the estimate of how far the cluster clock lags Pythnet, so it
 * corrects the clock term only; D57 (3) fixes it at 0 for now, which leaves
 * the documented residual of a clock lagging past min_delay. `aheadSecs` is
 * p_c - t_c, the uncorrected lag.
 */
export function targetTime(tc: number, pc: number, minDelay: number, leadEst = 0): TargetTime {
  for (const [n, v] of [['tc', tc], ['pc', pc], ['minDelay', minDelay], ['leadEst', leadEst]] as const) secs(n, v);
  if (clockBehindFeed(tc, pc, minDelay, leadEst)) return { ok: false, reason: 'ClockBehindFeed', aheadSecs: pc - tc };
  return { ok: true, tStar: Math.max(tc + leadEst, pc) + minDelay };
}

/** exec_deadline = t* + publish_window + EXEC_GRACE_SECS: execute_order only before it, cancel_expired only at or after it. */
export function execDeadline(tStar: number, windowSecs: number): number {
  secs('tStar', tStar);
  secs('window', windowSecs);
  return tStar + windowSecs + EXEC_GRACE_SECS;
}

/** Whether execute_order is still accepted at cluster time `now` (now < exec_deadline); its complement is cancel_expired's. */
export function executable(now: number, deadline: number): boolean {
  return now < deadline;
}

// --- Summaries shared by the step-0 tools ---

export interface Dist {
  n: number;
  min: number;
  p1: number;
  p5: number;
  p50: number;
  p90: number;
  p99: number;
  max: number;
}

/** Nearest-rank quantiles (policy.ts's percentile); all 0 for no values. */
export function dist(xs: number[]): Dist {
  const q = (p: number) => percentile(xs, p);
  const min = xs.reduce((a, b) => Math.min(a, b), Number.POSITIVE_INFINITY);
  const max = xs.reduce((a, b) => Math.max(a, b), Number.NEGATIVE_INFINITY);
  return { n: xs.length, min: xs.length ? min : 0, p1: q(1), p5: q(5), p50: q(50), p90: q(90), p99: q(99), max: xs.length ? max : 0 };
}

/** [value, count] pairs in value order (pairs, not an object, so negative values keep their place). */
export function histogram(xs: number[]): [number, number][] {
  const m = new Map<number, number>();
  for (const x of xs) m.set(x, (m.get(x) ?? 0) + 1);
  return [...m.entries()].sort((a, b) => a[0] - b[0]);
}
