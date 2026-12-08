// The lag watcher's decision (docs/lp-pool.md D55, D57), free of I/O:
// pause a market once its stored price has been too old for liquidations
// (src/watcher.ts `observe`: Hermes newer and the account past the market's
// liq_max_age_secs) for `pauseAfterSecs` in a row. One observation that is
// not lagging, or that could not be made (Hermes down, account unreadable),
// restarts the count: the watcher pauses on evidence, never on a missing
// reading.

export interface WatchPolicy {
  /** Pause after lagging continuously for this long (s). */
  pauseAfterSecs: number;
}

export const DEFAULT_WATCH_POLICY: WatchPolicy = { pauseAfterSecs: 5 };

export function checkWatchPolicy(p: WatchPolicy): void {
  if (!Number.isFinite(p.pauseAfterSecs) || p.pauseAfterSecs < 0 || p.pauseAfterSecs > 60) {
    throw new Error(`pause delay ${p.pauseAfterSecs} s: must be in [0, 60]`);
  }
}

/** What one observation of a market is. */
export type Observation = 'lagging' | 'ok' | 'unknown';

export type Verdict =
  | { action: 'pause'; laggingSecs: number }
  | { action: 'wait'; laggingSecs: number }
  | { action: 'none' };

export class LagTracker {
  private since = new Map<string, number>();

  constructor(private readonly policy: WatchPolicy) {
    checkWatchPolicy(policy);
  }

  /** Record `obs` for `market` at clock `now` (s) and say what to do. */
  observe(market: string, obs: Observation, now: number): Verdict {
    if (obs !== 'lagging') {
      this.since.delete(market);
      return { action: 'none' };
    }
    const start = this.since.get(market) ?? now;
    this.since.set(market, start);
    const laggingSecs = now - start;
    return laggingSecs >= this.policy.pauseAfterSecs ? { action: 'pause', laggingSecs } : { action: 'wait', laggingSecs };
  }

  /** Forget a market's run (after it was paused, or stopped being watched). */
  reset(market: string): void {
    this.since.delete(market);
  }
}
