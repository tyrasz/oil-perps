// One JSON object per line on stdout: {t, level, event, ...fields}.
// level is "info", "warn" (degraded, retrying) or "alarm" (needs a human:
// paging-worthy), so a log shipper can route on it.
export type Level = 'info' | 'warn' | 'alarm';

const ALARMS = new Set(['fatal', 'lowBalance', 'hermesAuth', 'stale', 'hermesStalled', 'badAccount', 'pushFailing', 'lagPersistent', 'liqAgeTooShort']);
const WARNS = new Set(['error', 'warn', 'hermesError', 'rpcError', 'pushFailed', 'noHermesPrice', 'adminKey', 'unknown', 'lagging', 'lag', 'liqAgeUnchecked']);

export function log(event: string, fields: Record<string, unknown> = {}, level?: Level): void {
  const lv = level ?? (ALARMS.has(event) ? 'alarm' : WARNS.has(event) ? 'warn' : 'info');
  const out = { t: new Date().toISOString(), level: lv, event, ...fields };
  console.log(JSON.stringify(out, (_k, v) => (typeof v === 'bigint' ? v.toString() : v)));
}

export const errMsg = (e: unknown) => (e instanceof Error ? e.message : String(e));
