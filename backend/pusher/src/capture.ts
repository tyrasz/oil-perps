// Step 0 of the delayed orders (docs/pusher.md#step-0-timing-measurements,
// docs/lp-pool.md D57): records what Hermes publishes for the market feeds
// and measures what the order price rule (src/timing.ts) assumes:
// - how many updates Pythnet publishes in one publish second, and the
//   prev_publish_time of the second and later ones. Equal to their own
//   publish_time, the rule refuses them (NotFirst); the previous second, they
//   all qualify and the executor could choose, which is when
//   conf_adverse_fill is needed;
// - whether prev_publish_time always equals the publish time of the update
//   before it, so exactly one update qualifies for each t*;
// - the gaps (the daily break, the weekend), past which an order expires;
// - what /v2/updates/price/{t} returns for a past t: the first update at or
//   after t, which is the one the rule wants, or another.
// Publish times are read from the signed price message in each update's
// binary (src/mock/accumulator.ts's decoders, pinned to a mainnet update by
// the self-test), never from Hermes' parsed JSON.
//
//   PYTH_API_KEY=... npm run capture -- [--mode stream|poll] [--poll-ms 500]
//       [--duration SECS] [--out capture.jsonl] [--probe-ages 5,30,120,600,3600]
//       [--no-probe] [--window 30] [--ordered] [--benchmarks-only] [--keep-binary]
//       [FEED ...]
//   npm run capture -- --analyse capture.jsonl [--window 30]
//
// FEED is a commodity of frontend/src/config/pythFeeds.ts, SOL (24/7) or a
// 32-byte hex feed id; the default is every commodity with an id.
// HERMES_URLS (or HERMES_URL) as for the pusher; the key is sent as
// `Authorization: Bearer`. Stream mode opens one server-sent event stream per
// feed, with unordered updates allowed unless --ordered. Rows are appended
// to --out (default capture.jsonl) as they arrive; a duration of 0 records
// until SIGINT or SIGTERM. Then the probes run, and the summary is printed.
// Offline it runs against the mock Hermes (src/mock/hermes.ts: stream, poll
// and probes) and e2e/fake-hermes.js (poll and probes).
import * as crypto from 'crypto';
import * as fs from 'fs';
import { PYTH_FEED_IDS } from '../../../frontend/src/config/pythFeeds';
import { DEFAULT_HERMES_URLS, list } from './config';
import { feedIdOf } from './feeds';
import { HermesAuthError, HermesPool, HermesUnavailable, type HermesUpdates } from './hermes';
import { errMsg, log } from './log';
import { decodeAccumulatorUpdate, decodePriceFeedMessage, merkleCheck, parseMerkleRootPayload, parseVaa } from './mock/accumulator';
import { DEFAULT_PUBLISH_WINDOW_SECS, dist, histogram, inOrderWindow, type Dist } from './timing';

/** One distinct signed update of one feed, as first received. */
export interface UpdateRow {
  kind: 'update';
  feed: string;
  source: 'stream' | 'poll';
  endpoint: string;
  /** local wall clock at receipt, ms */
  recvMs: number;
  /** the response's Date header */
  date: string | null;
  /** from the signed message */
  publishTime: number;
  prevPublishTime: number;
  price: string;
  conf: string;
  expo: number;
  /** the Pythnet slot in the signed VAA */
  slot: number;
  /** the message's Merkle proof checks against the VAA's root */
  proofOk: boolean;
  /** Hermes' unsigned metadata, for comparison */
  hermesPrevPublishTime: number | null;
  proofAvailableTime: number | null;
  /** sha256 of the signed price message, first 8 bytes in hex: what makes an update distinct */
  msg: string;
  binary?: string;
}

/** The fields of an update row the analysis reads (a day of five feeds is about a million rows). */
export type UpdateFacts = Pick<UpdateRow, 'kind' | 'feed' | 'source' | 'recvMs' | 'date' | 'publishTime' | 'prevPublishTime' | 'slot' | 'proofOk' | 'proofAvailableTime' | 'msg'>;

export interface ProbeRow {
  kind: 'probe';
  feed: string;
  /** the timestamp probed: /v2/updates/price/{target} */
  target: number;
  why: string;
  recvMs: number;
  date: string | null;
  /** HTTP status; null if no endpoint answered */
  status: number | null;
  error?: string;
  publishTime?: number;
  prevPublishTime?: number;
  slot?: number;
  msg?: string;
}

export interface MarkRow {
  kind: 'start' | 'stop' | 'reconnect';
  recvMs: number;
  feed?: string;
  why?: string;
  mode?: string;
  feeds?: string[];
}

export type CaptureRow = UpdateRow | ProbeRow | MarkRow;
export type AnalysedRow = UpdateFacts | ProbeRow | MarkRow;

export interface SignedUpdate {
  feed: string;
  publishTime: number;
  prevPublishTime: number;
  price: bigint;
  conf: bigint;
  expo: number;
  slot: number;
  proofOk: boolean;
  msg: string;
}

const norm = (id: string) => id.replace(/^0x/, '').toLowerCase();

/** The price messages of a base64 accumulator update (PNAU), read from the signed bytes. */
export function signedUpdates(b64: string): SignedUpdate[] {
  const { vaa, updates } = decodeAccumulatorUpdate(Buffer.from(b64, 'base64'));
  const { root, slot } = parseMerkleRootPayload(parseVaa(vaa).payload);
  return updates.map((u) => {
    const m = decodePriceFeedMessage(u.message);
    return {
      feed: m.feedId.toString('hex'),
      publishTime: m.publishTime,
      prevPublishTime: m.prevPublishTime,
      price: m.price,
      conf: m.conf,
      expo: m.exponent,
      slot: Number(slot),
      proofOk: merkleCheck(root, u.proof, u.message),
      msg: crypto.createHash('sha256').update(u.message).digest('hex').slice(0, 16),
    };
  });
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) return resolve();
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener('abort', done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener('abort', done);
  });
}

export interface CaptureOptions {
  pool: HermesPool;
  /** feed ids, lowercase hex */
  feeds: string[];
  mode: 'stream' | 'poll';
  pollMs: number;
  allowUnordered: boolean;
  benchmarksOnly: boolean;
  keepBinary: boolean;
  signal: AbortSignal;
  write: (row: CaptureRow) => void;
}

/**
 * Records every distinct signed update of `feeds` until `signal` aborts. A
 * message already recorded (poll repeats, a stream resent after a
 * reconnect) is skipped. A 401 or 403 throws HermesAuthError; other
 * failures are logged and retried (polls on the next tick, streams with a
 * doubling backoff up to 30 s and a `reconnect` row).
 */
export async function capture(o: CaptureOptions): Promise<void> {
  const seen = new Map(o.feeds.map((f) => [f, new Set<string>()]));
  const record = (u: HermesUpdates, source: UpdateRow['source'], recvMs: number) => {
    const meta = new Map(u.parsed.map((p) => [norm(p.id), p.metadata]));
    for (const b of u.binary) {
      let signed: SignedUpdate[];
      try {
        signed = signedUpdates(b);
      } catch (e) {
        log('warn', { message: `undecodable update from ${u.endpoint}: ${errMsg(e)}` });
        continue;
      }
      for (const s of signed) {
        const set = seen.get(s.feed);
        if (!set || set.has(s.msg)) continue;
        set.add(s.msg);
        const m = meta.get(s.feed);
        o.write({
          kind: 'update', feed: s.feed, source, endpoint: u.endpoint, recvMs, date: u.date,
          publishTime: s.publishTime, prevPublishTime: s.prevPublishTime, price: s.price.toString(), conf: s.conf.toString(), expo: s.expo,
          slot: s.slot, proofOk: s.proofOk, hermesPrevPublishTime: m?.prev_publish_time ?? null, proofAvailableTime: m?.proof_available_time ?? null,
          msg: s.msg, ...(o.keepBinary ? { binary: b } : {}),
        });
      }
    }
  };
  if (o.mode === 'poll') {
    while (!o.signal.aborted) {
      const t0 = Date.now();
      try {
        record(await o.pool.updates(o.feeds, 'latest'), 'poll', Date.now());
      } catch (e) {
        if (e instanceof HermesAuthError) throw e;
        log('hermesError', { message: errMsg(e) });
      }
      await sleep(Math.max(0, o.pollMs - (Date.now() - t0)), o.signal);
    }
    return;
  }
  await Promise.all(
    o.feeds.map(async (feed) => {
      let backoffMs = 1_000;
      while (!o.signal.aborted) {
        let why = 'stream ended';
        try {
          for await (const u of o.pool.stream([feed], { allowUnordered: o.allowUnordered, benchmarksOnly: o.benchmarksOnly, signal: o.signal })) {
            record(u, 'stream', Date.now());
            backoffMs = 1_000;
          }
        } catch (e) {
          if (e instanceof HermesAuthError) throw e;
          why = errMsg(e);
        }
        if (o.signal.aborted) break;
        o.write({ kind: 'reconnect', feed, recvMs: Date.now(), why });
        log('streamReconnect', { feed, why, inMs: backoffMs }, 'warn');
        await sleep(backoffMs, o.signal);
        backoffMs = Math.min(backoffMs * 2, 30_000);
      }
    })
  );
}

/** GET /v2/updates/price/{t} for one feed: what Hermes returns for a past t. */
export async function probe(pool: HermesPool, feed: string, target: number, why: string): Promise<ProbeRow> {
  let u: HermesUpdates;
  try {
    u = await pool.updates([feed], target);
  } catch (e) {
    if (e instanceof HermesAuthError) throw e;
    return { kind: 'probe', feed, target, why, recvMs: Date.now(), date: null, status: e instanceof HermesUnavailable ? e.status : null, error: errMsg(e) };
  }
  const base = { kind: 'probe' as const, feed, target, why, recvMs: Date.now(), date: u.date, status: 200 };
  try {
    const s = u.binary.flatMap((b) => signedUpdates(b)).find((x) => x.feed === feed);
    return s ? { ...base, publishTime: s.publishTime, prevPublishTime: s.prevPublishTime, slot: s.slot, msg: s.msg } : { ...base, error: 'no signed message for the feed' };
  } catch (e) {
    return { ...base, error: `undecodable update: ${errMsg(e)}` };
  }
}

/** Distinct updates of `feed` in publish order (publish time, then signed slot, then receipt). */
function distinct(rows: AnalysedRow[], feed: string): { updates: UpdateFacts[]; repeats: number } {
  const byMsg = new Map<string, UpdateFacts>();
  let repeats = 0;
  for (const r of rows) {
    if (r.kind !== 'update' || r.feed !== feed) continue;
    if (byMsg.has(r.msg)) repeats++;
    else byMsg.set(r.msg, r);
  }
  const updates = [...byMsg.values()].sort((a, b) => a.publishTime - b.publishTime || a.slot - b.slot || a.recvMs - b.recvMs);
  return { updates, repeats };
}

/** Seconds to probe for `feed`: fixed ages before `nowSec`, and recorded seconds whose answer the capture can check. */
export function probeTargets(rows: AnalysedRow[], feed: string, nowSec: number, ages: number[]): { target: number; why: string }[] {
  const out = new Map<number, string>();
  for (const a of ages) out.set(nowSec - a, `age ${a}s`);
  const { updates } = distinct(rows, feed);
  if (updates.length) {
    const last = updates[updates.length - 1];
    out.set(last.publishTime, 'last recorded second');
    out.set(last.publishTime + 1, 'after the last recorded');
    if (updates.length > 1) out.set(updates[1].publishTime, 'a recorded second');
    const multi = updates.find((u, i) => i > 0 && updates[i - 1].publishTime === u.publishTime);
    if (multi) out.set(multi.publishTime, 'a second with several updates');
    let gap: UpdateFacts | undefined;
    for (let i = 1; i < updates.length; i++) if (updates[i].publishTime - updates[i].prevPublishTime > 1 && (!gap || updates[i].publishTime - updates[i].prevPublishTime > gap.publishTime - gap.prevPublishTime)) gap = updates[i];
    if (gap) out.set(gap.prevPublishTime + 1, 'just after the largest gap');
  }
  return [...out.entries()].map(([target, why]) => ({ target, why }));
}

export interface FeedSummary {
  feed: string;
  /** distinct signed messages */
  updates: number;
  /** rows repeating a message already recorded */
  repeats: number;
  badProof: number;
  span: { from: number; to: number } | null;
  /** distinct publish seconds */
  seconds: number;
  /** [updates in one publish second, how many seconds] */
  perSecond: [number, number][];
  /** the second and later updates of a publish second, by their prev_publish_time */
  sameSecond: { later: number; prevEqualsPublish: number; prevEarlier: number; prevLater: number };
  /** each update's prev_publish_time against the publish time of the recorded update before it */
  chain: {
    compared: number;
    equal: number;
    /** prev later: an update in between was not recorded */
    missed: number;
    /** prev earlier: it does not point at the update before it (several updates may then qualify) */
    earlier: number;
    examples: { publishTime: number; prevPublishTime: number; before: number }[];
  };
  /** publish - prev of each second's first update: Pythnet's own gaps */
  gaps: { hist: [number, number][]; largest: { prev: number; publish: number; secs: number }[] };
  /** every t* in (first, last recorded publish time]: how many recorded updates pass inOrderWindow */
  window: {
    windowSecs: number;
    targets: number;
    one: number;
    /** none, and the next update came after t* + window (a gap: the order would expire) */
    pastWindow: number;
    /** none recorded, but Pythnet published one: the recording missed it */
    missed: number;
    several: number;
    severalExamples: { tStar: number; updates: { publishTime: number; prevPublishTime: number; slot: number }[] }[];
  } | null;
  /** first receipt minus publish time (includes the poll interval in poll mode, and the local clock's offset) */
  latencyMs: Dist;
  proofAvailableSecs: Dist;
  /** Date header minus receipt, seconds (poll rows: Hermes' clock against ours, to the second) */
  dateSkewSecs: Dist;
}

export interface ProbeSummary {
  feed: string;
  target: number;
  why: string;
  status: number | null;
  error?: string;
  publishTime?: number;
  prevPublishTime?: number;
  /** the returned update was published at or after t, or before it */
  relation?: 'atOrAfter' | 'before';
  /** inOrderWindow(prev, publish, t, window): 'ok' or the rejection */
  window?: string;
  /** against the capture: the recorded update that qualifies for t, another recorded one, or one not recorded */
  match?: 'qualifying' | 'otherRecorded' | 'unrecorded';
}

const MAX_WINDOW_SPAN_SECS = 40 * 86_400;

/** The per-feed summary of a capture, and the probes judged against it. */
export function analyse(rows: AnalysedRow[], windowSecs = DEFAULT_PUBLISH_WINDOW_SECS): { feeds: FeedSummary[]; probes: ProbeSummary[] } {
  const feedIds = [...new Set(rows.flatMap((r) => (r.kind === 'update' || r.kind === 'probe' ? [r.feed] : [])))];
  const feeds = feedIds.map((feed) => summarise(rows, feed, windowSecs));
  const probes = rows.flatMap((r): ProbeSummary[] => {
    if (r.kind !== 'probe') return [];
    const p: ProbeSummary = { feed: r.feed, target: r.target, why: r.why, status: r.status, ...(r.error ? { error: r.error } : {}) };
    if (r.publishTime === undefined || r.prevPublishTime === undefined) return [p];
    const w = inOrderWindow(r.prevPublishTime, r.publishTime, r.target, windowSecs);
    const { updates } = distinct(rows, r.feed);
    const qualifying = updates.filter((u) => inOrderWindow(u.prevPublishTime, u.publishTime, r.target, windowSecs).ok);
    const match = qualifying.some((u) => u.msg === r.msg) ? 'qualifying' : updates.some((u) => u.msg === r.msg) ? 'otherRecorded' : 'unrecorded';
    return [{ ...p, publishTime: r.publishTime, prevPublishTime: r.prevPublishTime, relation: r.publishTime >= r.target ? 'atOrAfter' : 'before', window: w.ok ? 'ok' : w.reason, match }];
  });
  return { feeds, probes };
}

function summarise(rows: AnalysedRow[], feed: string, windowSecs: number): FeedSummary {
  const { updates, repeats } = distinct(rows, feed);
  const n = updates.length;
  const perSecond = new Map<number, number>();
  for (const u of updates) perSecond.set(u.publishTime, (perSecond.get(u.publishTime) ?? 0) + 1);
  const sameSecond = { later: 0, prevEqualsPublish: 0, prevEarlier: 0, prevLater: 0 };
  const chain: FeedSummary['chain'] = { compared: 0, equal: 0, missed: 0, earlier: 0, examples: [] };
  const firstGaps: number[] = [];
  const largest: { prev: number; publish: number; secs: number }[] = [];
  for (let i = 0; i < n; i++) {
    const u = updates[i];
    const before = i > 0 ? updates[i - 1] : undefined;
    if (before && before.publishTime === u.publishTime) {
      sameSecond.later++;
      if (u.prevPublishTime === u.publishTime) sameSecond.prevEqualsPublish++;
      else if (u.prevPublishTime < u.publishTime) sameSecond.prevEarlier++;
      else sameSecond.prevLater++;
    } else {
      const secs = u.publishTime - u.prevPublishTime;
      firstGaps.push(secs);
      if (secs > 1) largest.push({ prev: u.prevPublishTime, publish: u.publishTime, secs });
    }
    if (before) {
      chain.compared++;
      if (u.prevPublishTime === before.publishTime) chain.equal++;
      else {
        if (u.prevPublishTime > before.publishTime) chain.missed++;
        else chain.earlier++;
        if (chain.examples.length < 5) chain.examples.push({ publishTime: u.publishTime, prevPublishTime: u.prevPublishTime, before: before.publishTime });
      }
    }
  }
  largest.sort((a, b) => b.secs - a.secs || a.publish - b.publish);
  const latency: number[] = [];
  const proofAvail: number[] = [];
  const skew: number[] = [];
  for (const u of updates) {
    latency.push(u.recvMs - u.publishTime * 1000);
    if (u.proofAvailableTime !== null) proofAvail.push(u.proofAvailableTime - u.publishTime);
    const d = u.date ? Date.parse(u.date) : NaN;
    if (u.source === 'poll' && Number.isFinite(d)) skew.push(Math.round((d - u.recvMs) / 100) / 10);
  }
  return {
    feed,
    updates: n,
    repeats,
    badProof: updates.filter((u) => !u.proofOk).length,
    span: n ? { from: updates[0].publishTime, to: updates[n - 1].publishTime } : null,
    seconds: perSecond.size,
    perSecond: histogram([...perSecond.values()]),
    sameSecond,
    chain,
    gaps: { hist: histogram(firstGaps), largest: largest.slice(0, 10) },
    window: windowCounts(updates, windowSecs),
    latencyMs: dist(latency),
    proofAvailableSecs: dist(proofAvail),
    dateSkewSecs: dist(skew),
  };
}

/** For each t* in (first, last publish time]: the number of recorded updates the rule accepts. */
function windowCounts(updates: UpdateFacts[], windowSecs: number): FeedSummary['window'] {
  const out = { windowSecs, targets: 0, one: 0, pastWindow: 0, missed: 0, several: 0, severalExamples: [] as NonNullable<FeedSummary['window']>['severalExamples'] };
  if (updates.length < 2) return out;
  const from = updates[0].publishTime;
  const to = updates[updates.length - 1].publishTime;
  if (to - from > MAX_WINDOW_SPAN_SECS) return null;
  // An update passes for t* in [max(prev + 1, publish - window), publish]: count per t* with a difference array
  const diff = new Int32Array(to - from + 2);
  for (const u of updates) {
    const lo = Math.max(u.prevPublishTime + 1, u.publishTime - windowSecs, from + 1);
    const hi = Math.min(u.publishTime, to);
    if (lo > hi) continue;
    diff[lo - from]++;
    diff[hi - from + 1]--;
  }
  let count = 0;
  let next = 0;
  for (let t = from + 1; t <= to; t++) {
    count += diff[t - from];
    out.targets++;
    if (count === 1) out.one++;
    else if (count > 1) {
      out.several++;
      if (out.severalExamples.length < 5) {
        const q = updates.filter((u) => inOrderWindow(u.prevPublishTime, u.publishTime, t, windowSecs).ok);
        out.severalExamples.push({ tStar: t, updates: q.map((u) => ({ publishTime: u.publishTime, prevPublishTime: u.prevPublishTime, slot: u.slot })) });
      }
    } else {
      // The first recorded update at or after t*: its prev before t* means it covers t* but too late
      while (updates[next].publishTime < t) next++;
      if (updates[next].prevPublishTime < t) out.pastWindow++;
      else out.missed++;
    }
  }
  return out;
}

/** What the analysis keeps of a row; feed ids are shared, not one string per row. */
export function slim(r: CaptureRow, feeds: Map<string, string> = new Map()): AnalysedRow {
  if (r.kind !== 'update') return r;
  let feed = feeds.get(r.feed);
  if (!feed) feeds.set(r.feed, (feed = r.feed));
  const { kind, source, recvMs, date, publishTime, prevPublishTime, slot, proofOk, proofAvailableTime, msg } = r;
  return { kind, feed, source, recvMs, date, publishTime, prevPublishTime, slot, proofOk, proofAvailableTime, msg };
}

export function readCapture(file: string): AnalysedRow[] {
  const feeds = new Map<string, string>();
  return fs
    .readFileSync(file, 'utf8')
    .split('\n')
    .filter((l) => l.trim())
    .map((l) => slim(JSON.parse(l) as CaptureRow, feeds));
}

// --- command line ---

const VALUED = new Set(['--mode', '--poll-ms', '--duration', '--out', '--probe-ages', '--window', '--analyse']);
const FLAGS = new Set(['--no-probe', '--ordered', '--benchmarks-only', '--keep-binary']);

export function parseCaptureArgs(argv: string[]) {
  const o = new Map<string, string>();
  const names: string[] = [];
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (VALUED.has(a)) {
      if (i + 1 >= argv.length) throw new Error(`${a} needs a value`);
      o.set(a, argv[++i]);
    } else if (FLAGS.has(a)) o.set(a, '');
    else if (a.startsWith('--')) throw new Error(`unknown option ${a}`);
    else names.push(a);
  }
  const int = (name: string, fallback: number, min: number) => {
    const raw = o.get(name);
    const v = raw === undefined ? fallback : Number(raw);
    if (!Number.isSafeInteger(v) || v < min) throw new Error(`${name} ${raw}: must be a whole number of at least ${min}`);
    return v;
  };
  const mode = o.get('--mode') ?? 'stream';
  if (mode !== 'stream' && mode !== 'poll') throw new Error(`--mode ${mode}: stream or poll`);
  const ages = (o.get('--probe-ages') ?? '5,30,120,600,3600').split(',').filter(Boolean).map(Number);
  if (ages.some((a) => !Number.isSafeInteger(a) || a < 0)) throw new Error('--probe-ages: whole seconds, comma-separated');
  return {
    analyse: o.get('--analyse'),
    mode: mode as 'stream' | 'poll',
    pollMs: int('--poll-ms', 500, 100),
    durationSecs: int('--duration', 0, 0),
    out: o.get('--out') ?? 'capture.jsonl',
    probeAges: ages,
    probe: !o.has('--no-probe'),
    windowSecs: int('--window', DEFAULT_PUBLISH_WINDOW_SECS, 1),
    allowUnordered: !o.has('--ordered'),
    benchmarksOnly: o.has('--benchmarks-only'),
    keepBinary: o.has('--keep-binary'),
    feeds: (names.length ? names : Object.keys(PYTH_FEED_IDS).filter((c) => PYTH_FEED_IDS[c])).map(feedIdOf),
  };
}

function report(rows: AnalysedRow[], windowSecs: number): void {
  const { feeds, probes } = analyse(rows, windowSecs);
  for (const f of feeds) log('captureSummary', { ...f });
  for (const p of probes) log('probe', { ...p });
}

async function main(argv: string[], env: NodeJS.ProcessEnv): Promise<number> {
  const a = parseCaptureArgs(argv);
  if (a.analyse) {
    report(readCapture(a.analyse), a.windowSecs);
    return 0;
  }
  const pool = new HermesPool(list(env.HERMES_URLS ?? env.HERMES_URL, DEFAULT_HERMES_URLS), env.PYTH_API_KEY ?? '');
  if (!env.PYTH_API_KEY) log('warn', { message: 'PYTH_API_KEY is not set: Hermes answers 401 without it (docs/lp-pool.md D53)' });
  const out = fs.createWriteStream(a.out, { flags: 'a' });
  const rows: AnalysedRow[] = [];
  const interned = new Map<string, string>();
  const write = (r: CaptureRow) => {
    rows.push(slim(r, interned));
    out.write(`${JSON.stringify(r)}\n`);
  };
  const ac = new AbortController();
  // The first signal stops recording (the probes and summary follow); a second exits at once
  const stop = () => (ac.signal.aborted ? process.exit(130) : ac.abort());
  process.on('SIGINT', stop);
  process.on('SIGTERM', stop);
  const timer = a.durationSecs > 0 ? setTimeout(() => ac.abort(), a.durationSecs * 1000) : undefined;
  write({ kind: 'start', recvMs: Date.now(), mode: a.mode, feeds: a.feeds });
  log('captureStart', { mode: a.mode, feeds: a.feeds, out: a.out, endpoint: pool.endpoint, durationSecs: a.durationSecs || 'until SIGINT' });
  try {
    await capture({ pool, feeds: a.feeds, mode: a.mode, pollMs: a.pollMs, allowUnordered: a.allowUnordered, benchmarksOnly: a.benchmarksOnly, keepBinary: a.keepBinary, signal: ac.signal, write });
    write({ kind: 'stop', recvMs: Date.now() });
    if (a.probe) {
      const now = Math.floor(Date.now() / 1000);
      for (const feed of a.feeds) for (const { target, why } of probeTargets(rows, feed, now, a.probeAges)) write(await probe(pool, feed, target, why));
    }
  } finally {
    if (timer) clearTimeout(timer);
    ac.abort();
    await new Promise<void>((r) => out.end(() => r()));
  }
  report(rows, a.windowSecs);
  return 0;
}

if (require.main === module) {
  main(process.argv.slice(2), process.env).then(
    (code) => process.exit(code),
    (e) => {
      log(e instanceof HermesAuthError ? 'hermesAuth' : 'fatal', { message: errMsg(e) });
      process.exit(e instanceof HermesAuthError ? 3 : 1);
    }
  );
}
