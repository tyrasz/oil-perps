// Feed staleness monitor (docs/pusher.md#monitor), independent of the
// pusher: it reads every pinned feed account and raises an alarm when one is
// older than MONITOR_MAX_AGE_SECS while its market is in session, or is
// missing, or is an account perps-core would refuse. It needs no key and no
// Hermes, so it keeps working when the pusher, its host, its Hermes key or
// its RPCs are what failed. Run it on another host with other RPCs.
//
//   PYTH_PROGRAMS=pro RPC_URLS=https://c,https://d npx tsx src/monitor.ts [--once] [COMMODITY ...]
//
// Environment: PYTH_PROGRAMS (required), RPC_URLS, MARKET_HOURS (cme),
// MONITOR_MAX_AGE_SECS (30), POLL_MS (5000), METRICS_HOST, METRICS_PORT
// (9465), ALARM_WEBHOOK_URL (optional: each alarm and recovery is POSTed as
// {"text": ...}, the shape Slack and most chat webhooks take).
// With --once it reads once and exits 1 if any feed is in alarm (for cron
// or a CI smoke test), else 0.
import { commodities, list, num, programPair } from './config';
import { feedsFor, storedQuote, type Feed } from './feeds';
import { parseHours, sessionOpen, type Hours } from './hours';
import { errMsg, log } from './log';
import { Registry, serve } from './metrics';
import { Rpcs } from './rpc';

export type MonitorVerdict =
  | { alarm: false; state: 'fresh' | 'closed'; ageSecs: number | null }
  | { alarm: true; state: 'stale' | 'missing' | 'bad'; ageSecs: number | null; why?: string };

/** One feed's verdict: stale only while the session is open (closed markets publish nothing new). */
export function verdict(open: boolean, ageSecs: number | null, maxAgeSecs: number, err?: string): MonitorVerdict {
  if (err) return { alarm: true, state: 'bad', ageSecs: null, why: err };
  if (ageSecs === null) return { alarm: true, state: 'missing', ageSecs: null };
  if (!open) return { alarm: false, state: 'closed', ageSecs };
  return ageSecs > maxAgeSecs ? { alarm: true, state: 'stale', ageSecs } : { alarm: false, state: 'fresh', ageSecs };
}

interface MonitorConfig {
  rpcUrls: string[];
  hours: Hours;
  maxAgeSecs: number;
  pollMs: number;
  metricsHost: string;
  metricsPort: number;
  webhook: string | null;
  once: boolean;
  feeds: Feed[];
  receiver: ReturnType<typeof programPair>['receiver'];
}

export function loadMonitorConfig(argv: string[], env: NodeJS.ProcessEnv = process.env): MonitorConfig {
  const pair = programPair(env);
  const maxAgeSecs = num(env, 'MONITOR_MAX_AGE_SECS', 30);
  if (maxAgeSecs <= 0 || maxAgeSecs >= 60) throw new Error(`MONITOR_MAX_AGE_SECS ${maxAgeSecs}: must be in (0, 60), under perps-core's 60 s limit`);
  return {
    rpcUrls: list(env.RPC_URLS, ['https://api.mainnet-beta.solana.com']),
    hours: parseHours(env.MARKET_HOURS),
    maxAgeSecs,
    pollMs: num(env, 'POLL_MS', 5_000),
    metricsHost: env.METRICS_HOST ?? '127.0.0.1',
    metricsPort: num(env, 'METRICS_PORT', 9465),
    webhook: env.ALARM_WEBHOOK_URL || null,
    once: argv.includes('--once'),
    feeds: feedsFor(commodities(argv), pair.pushOracle),
    receiver: pair.receiver,
  };
}

async function notify(url: string | null, text: string): Promise<void> {
  if (!url) return;
  await fetch(url, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ text }), signal: AbortSignal.timeout(5_000) }).catch((e) =>
    log('warn', { message: `alarm webhook failed: ${errMsg(e)}` })
  );
}

export async function monitor(cfg: MonitorConfig): Promise<number> {
  const rpcs = new Rpcs(cfg.rpcUrls);
  const reg = new Registry();
  const age = reg.gauge('pyth_feed_onchain_age_seconds', 'Seconds since the publish time of the update in the pinned account');
  const alarm = reg.gauge('pyth_feed_alarm', '1 while the feed is stale (in session), missing or unusable');
  const open = reg.gauge('pyth_feed_session_open', '1 while the feed is in session');
  const reads = reg.counter('pyth_monitor_read_errors_total', 'Reads that failed on every RPC');
  const last = new Map<string, string>();
  let ok = true;
  const server = serve(reg, () => ({ ok, feeds: Object.fromEntries(last) }), cfg.metricsHost, cfg.once ? 0 : cfg.metricsPort);
  let stopping = false;
  process.on('SIGTERM', () => (stopping = true));
  process.on('SIGINT', () => (stopping = true));
  log('monitorStart', { feeds: cfg.feeds.map((f) => ({ commodity: f.commodity, account: f.account.toBase58() })), maxAgeSecs: cfg.maxAgeSecs, hours: cfg.hours, rpcs: cfg.rpcUrls.length });
  let anyAlarm = false;
  while (!stopping) {
    const started = Date.now();
    anyAlarm = false;
    try {
      const infos = await rpcs.read((c) => c.getMultipleAccountsInfo(cfg.feeds.map((f) => f.account)));
      const now = Date.now() / 1000;
      const inSession = sessionOpen(cfg.hours, now);
      ok = true;
      for (const [i, f] of cfg.feeds.entries()) {
        let ageSecs: number | null = null;
        let err: string | undefined;
        try {
          const q = storedQuote(f, infos[i], cfg.receiver);
          ageSecs = q ? Math.round(now - q.publishTime) : null;
        } catch (e) {
          err = errMsg(e);
        }
        const v = verdict(inSession, ageSecs, cfg.maxAgeSecs, err);
        if (ageSecs !== null) age.set(ageSecs, { feed: f.commodity });
        alarm.set(v.alarm ? 1 : 0, { feed: f.commodity });
        open.set(inSession ? 1 : 0, { feed: f.commodity });
        anyAlarm ||= v.alarm;
        const prev = last.get(f.commodity);
        if (prev !== v.state) {
          last.set(f.commodity, v.state);
          const fields = { commodity: f.commodity, account: f.account.toBase58(), ageSecs: v.ageSecs, from: prev ?? null, ...(v.alarm && v.why ? { why: v.why } : {}) };
          if (v.alarm) {
            log('stale', { ...fields, state: v.state }, 'alarm');
            await notify(cfg.webhook, `oil-perps feed ${f.commodity}: ${v.state}${v.ageSecs !== null ? ` (${v.ageSecs} s old)` : ''}`);
          } else {
            log(v.state === 'closed' ? 'marketClosed' : 'fresh', fields);
            if (prev === 'stale' || prev === 'missing' || prev === 'bad') await notify(cfg.webhook, `oil-perps feed ${f.commodity}: recovered (${v.state})`);
          }
        }
      }
      ok = !anyAlarm;
    } catch (e) {
      reads.inc();
      ok = false;
      anyAlarm = true;
      log('rpcError', { message: errMsg(e) });
    }
    if (cfg.once) break;
    await new Promise((r) => setTimeout(r, Math.max(0, cfg.pollMs - (Date.now() - started))));
  }
  server?.close();
  return cfg.once && anyAlarm ? 1 : 0;
}

if (require.main === module) {
  let cfg: MonitorConfig;
  try {
    cfg = loadMonitorConfig(process.argv.slice(2));
  } catch (e) {
    console.error(errMsg(e));
    process.exit(2);
  }
  monitor(cfg).then(
    (code) => process.exit(code),
    (e) => {
      log('fatal', { message: errMsg(e) });
      process.exit(1);
    }
  );
}
