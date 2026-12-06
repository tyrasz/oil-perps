// Market hours (docs/pusher.md#market-hours). Every market feed trades on
// Pyth's CME Globex schedule (frontend/src/config/pythFeeds.ts), which is
// perps-core's SCHEDULE_CME_GLOBEX; localnet runs use the hourly test
// schedule. Outside the session Pyth publishes nothing new, so a feed whose
// Hermes price stops advancing is "closed", not an incident. While the
// session is open, Hermes not advancing for STALL_ALERT_SECS is an alarm.
import {
  SCHEDULE_ALWAYS_OPEN,
  SCHEDULE_CME_GLOBEX,
  SCHEDULE_TEST_HOURLY,
  isOpen,
} from '../../../frontend/src/utils/session';

export type Hours = 'cme' | 'test-hourly' | 'always';

export function parseHours(s: string | undefined): Hours {
  const h = s ?? 'cme';
  if (h !== 'cme' && h !== 'test-hourly' && h !== 'always') throw new Error(`MARKET_HOURS ${h}: cme, test-hourly or always`);
  return h;
}

export function scheduleOf(h: Hours): number {
  return h === 'cme' ? SCHEDULE_CME_GLOBEX : h === 'test-hourly' ? SCHEDULE_TEST_HOURLY : SCHEDULE_ALWAYS_OPEN;
}

export function sessionOpen(h: Hours, t: number): boolean {
  return isOpen(scheduleOf(h), Math.floor(t));
}

/** What a feed is doing, for logs, /health and metrics. */
export type FeedState = 'live' | 'closed' | 'stalled' | 'missing' | 'bad' | 'unknown';

/**
 * A feed's state from the session and how long Hermes' publish time has
 * not advanced (`quietSecs`): closed outside the session whatever Hermes does
 * (the pusher still pushes anything newer, e.g. on a holiday the schedule
 * does not know), stalled when the session is open and Hermes has been
 * quiet for at least `stallSecs`.
 */
export function feedState(open: boolean, quietSecs: number, stallSecs: number): FeedState {
  if (!open) return 'closed';
  return quietSecs >= stallSecs ? 'stalled' : 'live';
}
