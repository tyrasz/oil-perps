// Public update relay (docs/pusher.md#public-relay; the design's "Public
// update relay"; docs/lp-pool.md D57 (7), (10)). An independent process,
// with its own Hermes key, host and RPCs, that fetches every pending
// order's qualifying update at t* whatever the executor does, keeps it, and
// serves it keyless, so anyone can execute an order the protocol's
// executor withholds (last look), and every order that expires unexecuted
// while an update qualified is reported.
//
//   PYTH_API_KEY=... RPC_URLS=https://c,https://d npm run relay
//
// DEPLOYMENT WAITS ON A REVIEW: whether Pyth's API terms let a keyed
// Hermes client re-serve updates publicly, even restricted to real orders'
// (feed, t*), is an open owner question. Until it is answered the relay is
// run only against local test Hermes instances and bound to localhost
// (RELAY_HOST defaults to 127.0.0.1); nothing here should be exposed.
//
// What it does:
// - watches PendingOrder accounts like the executor (src/orders.ts);
// - at each order's t* (cluster clock), finds the qualifying update
//   (src/qualify.ts), checks it (Merkle proof, Pythnet emitter, guardian
//   signatures against the on-chain guardian set) and caches it under
//   (feed, t*) for RELAY_TTL_SECS (at least a day), optionally in a JSONL
//   file that survives restarts;
// - serves, rate-limited per client address:
//     GET /v2/updates/price/{t}?ids[]=..   Hermes' shape, for cached (feed, t)
//         pairs only, so HermesClient and the executor can use the relay as
//         HERMES_URLS with no key; anything else is 404 (no `latest`, no
//         stream: it is not a Hermes proxy)
//     GET /v1/orders/{order}               the order, its t*, its update and
//         would-be price, and what happened to it
//     GET /health
// - when an order it held a qualifying update for closes through
//   cancel_expired as expired (OrderCancelled, cause expired), logs
//   `expiredUnexecuted` (alarm) with the would-be fill price: the input for
//   last-look compensation, which is alert-only (D57 (10)).
import * as fs from 'fs';
import * as http from 'http';
import { PublicKey, type Connection } from '@solana/web3.js';
import { list, num } from './config';
import { HermesAuthError, HermesPool } from './hermes';
import { errMsg, log } from './log';
import { ClusterClock, OrderWatcher, readClock, receiverSet, type SeenOrder } from './orders';
import { ORDER_KIND_NAMES, PERPS_CORE_PROGRAM_ID, orderOutcomes, orderWindowSecs, type PendingOrderView } from './perps';
import { Rpcs } from './rpc';
import { decodeGuardianSet, findQualifying, verifySigned, type GuardianSet, type SignedFeedUpdate, type UpdateSource } from './qualify';

export interface RelayConfig {
  program: PublicKey;
  rpcUrls: string[];
  wsUrl?: string;
  hermesUrls: string[];
  apiKey: string;
  host: string;
  port: number;
  ttlSecs: number;
  ratePerMin: number;
  minSignatures: number;
  fetchDelaySecs: number;
  sweepMs: number;
  cacheFile: string | null;
}

export function loadRelayConfig(env: NodeJS.ProcessEnv = process.env): RelayConfig {
  const ttlSecs = num(env, 'RELAY_TTL_SECS', 2 * 86_400);
  if (ttlSecs < 86_400) throw new Error(`RELAY_TTL_SECS ${ttlSecs}: updates are kept at least a day (86400)`);
  const ratePerMin = num(env, 'RELAY_RATE_PER_MIN', 120);
  if (ratePerMin < 1) throw new Error(`RELAY_RATE_PER_MIN ${ratePerMin}: must be at least 1`);
  return {
    program: env.PERPS_PROGRAM_ID ? new PublicKey(env.PERPS_PROGRAM_ID) : PERPS_CORE_PROGRAM_ID,
    rpcUrls: list(env.RPC_URLS, ['https://api.mainnet-beta.solana.com']),
    wsUrl: env.WS_URL || undefined,
    hermesUrls: list(env.HERMES_URLS ?? env.HERMES_URL, ['https://hermes.pyth.network']),
    apiKey: env.PYTH_API_KEY ?? '',
    host: env.RELAY_HOST ?? '127.0.0.1',
    port: num(env, 'RELAY_PORT', 8789),
    ttlSecs,
    ratePerMin,
    minSignatures: num(env, 'RELAY_MIN_SIGNATURES', 3),
    fetchDelaySecs: num(env, 'FETCH_DELAY_SECS', 1),
    sweepMs: num(env, 'SWEEP_MS', 30_000),
    cacheFile: env.RELAY_CACHE_FILE || null,
  };
}

/** A cached qualifying update, Hermes-shaped for /v2/updates/price/{t}. */
export interface CachedUpdate {
  feed: string;
  tStar: number;
  b64: string;
  publishTime: number;
  prevPublishTime: number;
  price: string;
  conf: string;
  expo: number;
  slot: number;
  /** when it was cached (unix seconds, local) */
  cachedAt: number;
}

export interface OrderRecord {
  order: string;
  owner: string;
  market: string;
  kind: string;
  side: number;
  nonce: string;
  acceptablePrice: string;
  feed: string;
  targetTime: number;
  execDeadline: number;
  window: number;
  status: 'pending' | 'noQualifyingUpdate' | 'filled' | 'notFilled' | 'cancelled' | 'expiredUnexecuted' | 'closed';
  outcome?: Record<string, unknown>;
}

/** Hermes' body for one or more cached updates (base64 or hex binaries, with parsed and metadata). */
export function hermesBody(us: CachedUpdate[], encoding: 'base64' | 'hex', parsed: boolean): Record<string, unknown> {
  const out: Record<string, unknown> = {
    binary: { encoding, data: us.map((u) => (encoding === 'hex' ? Buffer.from(u.b64, 'base64').toString('hex') : u.b64)) },
  };
  if (parsed) {
    out.parsed = us.map((u) => {
      const p = { price: u.price, conf: u.conf, expo: u.expo, publish_time: u.publishTime };
      return { id: u.feed, price: p, ema_price: p, metadata: { slot: u.slot, proof_available_time: null, prev_publish_time: u.prevPublishTime } };
    });
  }
  return out;
}

/**
 * The relay's routes, free of I/O: what to answer for a GET. Only (feed, t)
 * pairs in `cache`, of feeds in `feeds` (the markets' feeds), are served.
 */
export function route(
  method: string,
  url: string,
  cache: Map<string, CachedUpdate>,
  orders: Map<string, OrderRecord>,
  health: () => Record<string, unknown>
): { status: number; body: unknown } {
  if (method !== 'GET') return { status: 405, body: 'method not allowed' };
  const u = new URL(url, 'http://relay');
  if (u.pathname === '/health') return { status: 200, body: health() };
  const om = u.pathname.match(/^\/v1\/orders\/([1-9A-HJ-NP-Za-km-z]{32,44})$/);
  if (om) {
    const r = orders.get(om[1]);
    if (!r) return { status: 404, body: 'unknown order' };
    const c = cache.get(cacheKey(r.feed, r.targetTime));
    return { status: 200, body: { ...r, update: c ? { publishTime: c.publishTime, prevPublishTime: c.prevPublishTime, price: c.price, conf: c.conf, expo: c.expo, binary: c.b64 } : null } };
  }
  const m = u.pathname.match(/^\/v2\/updates\/price\/(\d+)$/);
  if (!m) return { status: 404, body: 'not found: the relay serves /v2/updates/price/{t} for pending orders only' };
  const t = Number(m[1]);
  const ids = u.searchParams.getAll('ids[]').map((id) => id.replace(/^0x/, '').toLowerCase());
  if (!ids.length) return { status: 400, body: 'ids[] required' };
  const enc = u.searchParams.get('encoding') ?? 'hex';
  if (enc !== 'hex' && enc !== 'base64') return { status: 400, body: `encoding ${enc}` };
  const found: CachedUpdate[] = [];
  for (const id of ids) {
    const c = cache.get(cacheKey(id, t));
    if (!c) return { status: 404, body: `no cached order update for ${id} at ${t}` };
    found.push(c);
  }
  return { status: 200, body: hermesBody(found, enc, u.searchParams.get('parsed') !== 'false') };
}

export const cacheKey = (feed: string, t: number) => `${feed.replace(/^0x/, '').toLowerCase()}:${t}`;

/** A token bucket per client address: `perMin` requests a minute, as a burst too. */
export class RateLimiter {
  private buckets = new Map<string, { tokens: number; at: number }>();
  constructor(private readonly perMin: number, private readonly now: () => number = Date.now) {}
  take(client: string): boolean {
    const t = this.now();
    const b = this.buckets.get(client) ?? { tokens: this.perMin, at: t };
    b.tokens = Math.min(this.perMin, b.tokens + ((t - b.at) / 60_000) * this.perMin);
    b.at = t;
    this.buckets.set(client, b);
    if (b.tokens < 1) return false;
    b.tokens -= 1;
    if (this.buckets.size > 10_000) for (const [k, v] of this.buckets) if (t - v.at > 60_000) this.buckets.delete(k);
    return true;
  }
}

/** The would-be fill price of a cached update in 6 decimals (price::normalize_pyth_price, rounded down). */
export function price6(c: Pick<CachedUpdate, 'price' | 'expo'>): bigint {
  const p = BigInt(c.price);
  const shift = 6 + c.expo;
  return shift >= 0 ? p * 10n ** BigInt(shift) : p / 10n ** BigInt(-shift);
}

export class Relay {
  readonly rpcs: Rpcs;
  readonly clock = new ClusterClock();
  readonly cache = new Map<string, CachedUpdate>();
  readonly orders = new Map<string, OrderRecord>();
  readonly watcher: OrderWatcher;
  readonly limiter: RateLimiter;
  private guardianSets = new Map<string, GuardianSet>();
  private stopping = false;
  private fatal: string | null = null;
  private lastSweepAt = 0;
  server: http.Server | null = null;

  constructor(readonly cfg: RelayConfig, private readonly hermes: UpdateSource = new HermesPool(cfg.hermesUrls, cfg.apiKey)) {
    this.rpcs = new Rpcs(cfg.rpcUrls, [], 'confirmed', cfg.wsUrl);
    this.limiter = new RateLimiter(cfg.ratePerMin);
    this.watcher = new OrderWatcher(this.rpcs.subscriber, cfg.program, {
      onOrder: (s) => this.onOrder(s),
      onGone: (a) => this.onGone(a).catch((e) => log('error', { where: 'gone', order: a.toBase58(), message: errMsg(e) })),
      onError: (where, e) => log('error', { where, message: errMsg(e) }),
    }, (f) => this.rpcs.read(f));
    if (cfg.cacheFile && fs.existsSync(cfg.cacheFile)) this.load(cfg.cacheFile);
  }

  private load(file: string): void {
    const cutoff = Date.now() / 1000 - this.cfg.ttlSecs;
    for (const line of fs.readFileSync(file, 'utf8').split('\n')) {
      if (!line.trim()) continue;
      try {
        const c = JSON.parse(line) as CachedUpdate;
        if (c.cachedAt >= cutoff) this.cache.set(cacheKey(c.feed, c.tStar), c);
      } catch {
        // a torn last line after a crash
      }
    }
    log('relayCacheLoaded', { file, entries: this.cache.size });
  }

  health() {
    const sweepAge = this.lastSweepAt ? (Date.now() - this.lastSweepAt) / 1000 : null;
    return { ok: !this.fatal && sweepAge !== null && sweepAge < (3 * this.cfg.sweepMs) / 1000 + 5, fatal: this.fatal, cached: this.cache.size, orders: this.orders.size, sweepAgeSecs: sweepAge };
  }

  handler(): http.RequestListener {
    return (req, res) => {
      const client = req.socket.remoteAddress ?? '?';
      if (!this.limiter.take(client)) {
        res.writeHead(429, { 'content-type': 'text/plain', 'retry-after': '1' });
        res.end('rate limited');
        return;
      }
      const r = route(req.method ?? 'GET', req.url ?? '/', this.cache, this.orders, () => this.health());
      res.writeHead(r.status, { 'content-type': typeof r.body === 'string' ? 'text/plain' : 'application/json' });
      res.end(typeof r.body === 'string' ? r.body : JSON.stringify(r.body, (_k, v) => (typeof v === 'bigint' ? v.toString() : v)));
    };
  }

  stop(): void {
    this.stopping = true;
  }

  async run(): Promise<void> {
    await readClock(this.rpcs.primary, this.clock);
    this.server = http.createServer(this.handler()).listen(this.cfg.port, this.cfg.host);
    log('start', { program: this.cfg.program.toBase58(), host: this.cfg.host, port: this.cfg.port, hermes: this.cfg.hermesUrls, ttlSecs: this.cfg.ttlSecs, ratePerMin: this.cfg.ratePerMin, cached: this.cache.size });
    this.watcher.subscribe();
    while (!this.stopping) {
      const started = Date.now();
      try {
        await readClock(this.rpcs.primary, this.clock);
        await this.watcher.sweep();
        this.lastSweepAt = Date.now();
        this.expire();
      } catch (e) {
        log('error', { where: 'sweep', message: errMsg(e) });
      }
      const end = started + this.cfg.sweepMs;
      while (!this.stopping && Date.now() < end) await new Promise((r) => setTimeout(r, Math.min(250, end - Date.now())));
    }
    await this.watcher.stop();
    this.server.close();
    if (this.fatal) throw new Error(this.fatal);
  }

  private expire(): void {
    const cutoff = Date.now() / 1000 - this.cfg.ttlSecs;
    for (const [k, c] of this.cache) if (c.cachedAt < cutoff) this.cache.delete(k);
    for (const [k, r] of this.orders) if (r.execDeadline < this.clock.now() - this.cfg.ttlSecs) this.orders.delete(k);
  }

  private onOrder(s: SeenOrder): void {
    const k = s.address.toBase58();
    if (this.orders.has(k)) return;
    const o = s.order;
    const rec: OrderRecord = {
      order: k, owner: o.owner.toBase58(), market: o.market.toBase58(), kind: ORDER_KIND_NAMES[o.kind] ?? String(o.kind), side: o.side, nonce: o.nonce.toString(),
      acceptablePrice: o.acceptablePrice.toString(), feed: Buffer.from(o.feedId).toString('hex'), targetTime: o.targetTime, execDeadline: o.execDeadline, window: orderWindowSecs(o), status: 'pending',
    };
    this.orders.set(k, rec);
    this.fetchFor(o, rec).catch((e) => {
      if (e instanceof HermesAuthError) {
        this.fatal = e.message;
        log('hermesAuth', { status: e.status, endpoint: e.url, message: e.message });
        this.stop();
        return;
      }
      log('error', { where: 'fetch', order: k, message: errMsg(e) });
    });
  }

  private async guardianSet(o: PendingOrderView, index: number): Promise<GuardianSet | null> {
    const set = receiverSet(o.oracleProgram);
    if (!set) return null;
    const k = `${set.wormhole.toBase58()}:${index}`;
    let g = this.guardianSets.get(k);
    if (!g) {
      const i = Buffer.alloc(4);
      i.writeUInt32BE(index);
      const pda = PublicKey.findProgramAddressSync([Buffer.from('GuardianSet'), i], set.wormhole)[0];
      const info = await this.rpcs.read((c) => c.getAccountInfo(pda));
      if (!info || !info.owner.equals(set.wormhole)) return null;
      g = decodeGuardianSet(info.data);
      this.guardianSets.set(k, g);
    }
    return g;
  }

  /** At t* (+ FETCH_DELAY_SECS), find, check and cache the order's update; retried until its deadline. */
  private async fetchFor(o: PendingOrderView, rec: OrderRecord): Promise<void> {
    const feed = rec.feed;
    const key = cacheKey(feed, o.targetTime);
    while (!this.stopping) {
      if (this.cache.has(key)) return;
      const now = this.clock.now();
      if (now >= o.execDeadline || rec.status !== 'pending') return;
      if (now < o.targetTime + this.cfg.fetchDelaySecs) {
        await new Promise((r) => setTimeout(r, Math.max(100, this.clock.msUntil(o.targetTime + this.cfg.fetchDelaySecs))));
        continue;
      }
      let found;
      try {
        found = await findQualifying(this.hermes, feed, o.targetTime, orderWindowSecs(o));
      } catch (e) {
        // Hermes down or an RPC error: retried until the deadline; a refused key is fatal
        if (e instanceof HermesAuthError) throw e;
        log('error', { where: 'fetch', order: rec.order, message: errMsg(e) });
        await new Promise((r) => setTimeout(r, 1_000));
        continue;
      }
      if (found.ok) {
        const ok = await this.check(o, found.update).catch((e) => {
          log('error', { where: 'check', order: rec.order, message: errMsg(e) });
          return false;
        });
        if (ok) {
          this.put(found.update, o.targetTime);
          log('relayCached', { order: rec.order, feed, tStar: o.targetTime, publishTime: found.update.publishTime, prevPublishTime: found.update.prevPublishTime });
          return;
        }
        // Refused (relayRejected): asked again, more slowly
        await new Promise((r) => setTimeout(r, 2_000));
        continue;
      } else if (found.reason === 'PastWindow') {
        rec.status = 'noQualifyingUpdate';
        log('noQualifyingUpdate', { order: rec.order, feed, tStar: o.targetTime, firstAfter: found.update?.publishTime });
        return;
      }
      await new Promise((r) => setTimeout(r, 500));
    }
  }

  private async check(o: PendingOrderView, u: SignedFeedUpdate): Promise<boolean> {
    const set = receiverSet(o.oracleProgram);
    // A non-Receiver (mock) market cannot fill from a Hermes update at all
    if (!set) return false;
    const g = await this.guardianSet(o, u.guardianSetIndex);
    if (!g) {
      log('relayRejected', { feed: u.feed, publishTime: u.publishTime, why: `guardian set ${u.guardianSetIndex} not found` });
      return false;
    }
    const v = verifySigned(u, g, this.cfg.minSignatures);
    if (!v.ok) log('relayRejected', { feed: u.feed, publishTime: u.publishTime, why: v.why });
    return v.ok;
  }

  put(u: SignedFeedUpdate, tStar: number): void {
    const c: CachedUpdate = { feed: u.feed, tStar, b64: u.b64, publishTime: u.publishTime, prevPublishTime: u.prevPublishTime, price: u.price.toString(), conf: u.conf.toString(), expo: u.expo, slot: u.slot, cachedAt: Math.floor(Date.now() / 1000) };
    this.cache.set(cacheKey(u.feed, tStar), c);
    if (this.cfg.cacheFile) fs.appendFileSync(this.cfg.cacheFile, JSON.stringify(c) + '\n');
  }

  /** An order closed: read how, from its closing transaction's events; alarm on an expiry with a qualifying update held. */
  private async onGone(address: PublicKey): Promise<void> {
    const k = address.toBase58();
    const rec = this.orders.get(k);
    if (!rec) return;
    const sigs = await this.rpcs.read((c) => c.getSignaturesForAddress(address, { limit: 5 }, 'confirmed'));
    let outcome = null;
    for (const s of sigs) {
      if (s.err) continue;
      const tx = await this.rpcs.read((c: Connection) => c.getTransaction(s.signature, { commitment: 'confirmed', maxSupportedTransactionVersion: 0 }));
      outcome = orderOutcomes(tx?.meta?.logMessages).find((x) => x.order.equals(address)) ?? null;
      if (outcome) {
        rec.outcome = { signature: s.signature, ...outcome };
        break;
      }
    }
    const cached = this.cache.get(cacheKey(rec.feed, rec.targetTime));
    if (!outcome) rec.status = 'closed';
    else if (outcome.event === 'OrderExecuted') rec.status = 'filled';
    else if (outcome.event === 'OrderNotFilled') rec.status = 'notFilled';
    else if (outcome.cause === 0 && cached) {
      rec.status = 'expiredUnexecuted';
      // Whether the fill would have met the order's bound, at the oracle price
      // (the skew premium is not modelled here): opens and closes only
      const px = price6(cached);
      const a = BigInt(rec.acceptablePrice);
      const buy = (rec.kind === 'open' && rec.side === 0) || (rec.kind === 'close' && rec.side === 1);
      const withinBound = rec.kind === 'open' || rec.kind === 'close' ? a === 0n || (buy ? px <= a : px >= a) : null;
      log('expiredUnexecuted', {
        order: k, owner: rec.owner, market: rec.market, kind: rec.kind, side: rec.side, tStar: rec.targetTime, publishTime: cached.publishTime,
        price: cached.price, conf: cached.conf, expo: cached.expo, price6: px, acceptablePrice: rec.acceptablePrice, withinBound,
      });
    } else rec.status = 'cancelled';
    log('orderClosed', { order: k, status: rec.status });
  }
}

export async function main(): Promise<number> {
  let cfg: RelayConfig;
  try {
    cfg = loadRelayConfig();
  } catch (e) {
    console.error(errMsg(e));
    return 2;
  }
  const relay = new Relay(cfg);
  process.on('SIGTERM', () => relay.stop());
  process.on('SIGINT', () => relay.stop());
  try {
    await relay.run();
    return 0;
  } catch (e) {
    log('fatal', { message: errMsg(e) });
    return e instanceof HermesAuthError || /API key/.test(errMsg(e)) ? 3 : 1;
  }
}

if (require.main === module) {
  main().then((code) => process.exit(code));
}
