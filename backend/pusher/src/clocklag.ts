// Step 0 of the delayed orders (docs/pusher.md#step-0-timing-measurements,
// docs/lp-pool.md D57 (3)): how the cluster clock compares with Pythnet's
// publish times, from the update history of a sponsored push account on
// mainnet. Read only: it calls getSignaturesForAddress and getTransaction,
// nothing else, at most 2 requests a second.
//
// A transaction that updates a push account carries the signed price message
// twice: in the push oracle's update_price_feed instruction, and, when the
// update is newer than the account's (the push oracle skips one that is
// not), in the Receiver's post_update CPI that writes it. The write is read
// when there is one, else the instruction (`written` says which). The
// transaction's blockTime is the Clock::unix_timestamp of its slot, the t_c
// a commit in that slot reads. So
//
//   lag = blockTime - publish_time
//
// is the update's age by the cluster clock when it landed: normally a few
// seconds (Hermes, sending, confirming). A negative lag means the update was
// published after the cluster clock's time: the clock was behind Pythnet by
// at least that much, which is the case min_delay must cover (the design's
// "Anchoring t*").
//
//   npm run clocklag -- [--programs pro|legacy] [--max 300] [--rps 2]
//       [--before SIGNATURE] [--out rows.jsonl] FEED|ACCOUNT ...
//
// FEED is a commodity, SOL or a 32-byte hex feed id, read on its shard-0
// push account under the pair (--programs, else PYTH_PROGRAMS, else pro);
// ACCOUNT is any push account's address. --max caps the transactions read
// per account, newest first (--before continues further back). RPC_URL
// (default mainnet-beta). The sponsored pushes are version-1 transactions,
// which web3.js 1.98 cannot decode (D54), so this is raw JSON-RPC with
// maxSupportedTransactionVersion 1.
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as bs58 from '@coral-xyz/anchor/dist/cjs/utils/bytes/bs58';
import { PublicKey } from '@solana/web3.js';
import { PYTH_PROGRAM_SETS, type PythProgramSet } from '../../../frontend/src/config/pythFeeds';
import { feedAccount, feedIdOf } from './feeds';
import { errMsg, log } from './log';
import { decodePriceFeedMessage } from './mock/accumulator';
import { dist, histogram, type Dist } from './timing';

const discriminator = (name: string) => crypto.createHash('sha256').update(`global:${name}`).digest().subarray(0, 8);
/** push oracle update_price_feed: [payer, receiver, encoded_vaa, config, treasury, price_feed_account, system_program] */
export const UPDATE_PRICE_FEED = { discriminator: discriminator('update_price_feed'), account: 5 };
/** Receiver post_update: [payer, encoded_vaa, config, treasury, price_update_account, system_program, write_authority] */
export const POST_UPDATE = { discriminator: discriminator('post_update'), account: 4 };
// Both instructions' data start with the discriminator and the Merkle price
// update's message as a Borsh Vec<u8> (u32 LE length), a PriceFeedMessage.

interface RpcInstruction {
  programIdIndex: number;
  accounts: number[];
  /** base58 */
  data: string;
}

/** getTransaction's result with encoding "json" (the subset read here). */
export interface RpcTransaction {
  slot: number;
  blockTime: number | null;
  transaction: { signatures: string[]; message: { accountKeys: string[]; instructions: RpcInstruction[] } };
  meta: {
    err: unknown;
    loadedAddresses?: { writable: string[]; readonly: string[] };
    innerInstructions?: { index: number; instructions: RpcInstruction[] }[] | null;
  } | null;
}

export interface PushedUpdate {
  feed: string;
  publishTime: number;
  prevPublishTime: number;
  price: string;
  expo: number;
  /** read from the Receiver's write (true), or from the push oracle instruction of an update it skipped (false) */
  written: boolean;
}

/** The update `tx` carries for `account`, from the signed message in its instructions; null if none. */
export function updateIn(tx: RpcTransaction, account: string, programs: { pushOracle: string; receiver: string }): PushedUpdate | null {
  const m = tx.transaction.message;
  const loaded = tx.meta?.loadedAddresses;
  const keys = [...m.accountKeys, ...(loaded?.writable ?? []), ...(loaded?.readonly ?? [])];
  const all = [...m.instructions, ...(tx.meta?.innerInstructions ?? []).flatMap((x) => x.instructions)];
  let pushed: PushedUpdate | null = null;
  let written: PushedUpdate | null = null;
  for (const ix of all) {
    const program = keys[ix.programIdIndex];
    const kind = program === programs.pushOracle ? UPDATE_PRICE_FEED : program === programs.receiver ? POST_UPDATE : null;
    if (!kind || keys[ix.accounts[kind.account]] !== account) continue;
    const data = Buffer.from(bs58.decode(ix.data));
    if (data.length < 12 || !data.subarray(0, 8).equals(kind.discriminator)) continue;
    const len = data.readUInt32LE(8);
    if (data.length < 12 + len) continue;
    let msg;
    try {
      msg = decodePriceFeedMessage(data.subarray(12, 12 + len));
    } catch {
      continue;
    }
    const u = { feed: msg.feedId.toString('hex'), publishTime: msg.publishTime, prevPublishTime: msg.prevPublishTime, price: msg.price.toString(), expo: msg.exponent };
    if (kind === POST_UPDATE) written = { ...u, written: true };
    else pushed = { ...u, written: false };
  }
  return written ?? pushed;
}

export interface LagRow extends PushedUpdate {
  signature: string;
  slot: number;
  blockTime: number;
  /** blockTime - publish_time */
  lagSecs: number;
}

export interface LagSummary {
  account: string;
  rows: number;
  written: number;
  skipped: number;
  span: { from: string; to: string; secs: number } | null;
  lagSecs: Dist;
  hist: [number, number][];
  /** publish_time > blockTime: the cluster clock behind Pythnet */
  clockBehind: { count: number; maxSecs: number; worst: { signature: string; slot: number; blockTime: number; publishTime: number; lagSecs: number }[] };
  /** per UTC hour, to find degraded periods */
  byHour: { hour: string; n: number; min: number; p50: number; max: number }[];
  /** publish - prev of the updates read: Pythnet's own spacing */
  pythnetGapSecs: [number, number][];
}

export function summariseLag(account: string, rows: LagRow[]): LagSummary {
  const lags = rows.map((r) => r.lagSecs);
  const times = dist(rows.map((r) => r.blockTime));
  const [from, to] = [times.min, times.max];
  const behind = rows.filter((r) => r.lagSecs < 0).sort((a, b) => a.lagSecs - b.lagSecs);
  const hours = new Map<string, number[]>();
  for (const r of rows) {
    const h = new Date(r.blockTime * 1000).toISOString().slice(0, 13);
    if (!hours.has(h)) hours.set(h, []);
    hours.get(h)!.push(r.lagSecs);
  }
  return {
    account,
    rows: rows.length,
    written: rows.filter((r) => r.written).length,
    skipped: rows.filter((r) => !r.written).length,
    span: rows.length ? { from: new Date(from * 1000).toISOString(), to: new Date(to * 1000).toISOString(), secs: to - from } : null,
    lagSecs: dist(lags),
    hist: histogram(lags),
    clockBehind: {
      count: behind.length,
      maxSecs: behind.length ? -behind[0].lagSecs : 0,
      worst: behind.slice(0, 5).map(({ signature, slot, blockTime, publishTime, lagSecs }) => ({ signature, slot, blockTime, publishTime, lagSecs })),
    },
    byHour: [...hours.entries()].sort().map(([hour, xs]) => {
      const d = dist(xs);
      return { hour, n: d.n, min: d.min, p50: d.p50, max: d.max };
    }),
    pythnetGapSecs: histogram(rows.map((r) => r.publishTime - r.prevPublishTime)),
  };
}

export class RpcRefused extends Error {}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/**
 * Raw JSON-RPC, read-only methods only. Requests (retries included) start at
 * least 1/rps apart; a 429 or 5xx is retried after Retry-After or a doubling
 * backoff, and also doubles the spacing (up to 10 s), which then shrinks 5%
 * a success back to 1/rps, so a rate-limited public RPC sees fewer refusals.
 */
export class ReadOnlyRpc {
  private last = 0;
  private gapMs: number;
  requests = 0;
  constructor(readonly url: string, readonly rps: number) {
    if (!(rps > 0 && rps <= 2)) throw new Error(`--rps ${rps}: must be in (0, 2]`);
    this.gapMs = 1000 / rps;
  }

  async call<T>(method: 'getSignaturesForAddress' | 'getTransaction', params: unknown[]): Promise<T> {
    for (let attempt = 0; ; attempt++) {
      const wait = this.last + this.gapMs - Date.now();
      if (wait > 0) await sleep(wait);
      this.last = Date.now();
      this.requests++;
      let retryMs = Math.min(30_000, 1_000 * 2 ** attempt);
      let why: string;
      try {
        const res = await fetch(this.url, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ jsonrpc: '2.0', id: this.requests, method, params }),
          signal: AbortSignal.timeout(30_000),
        });
        const text = await res.text();
        if (res.ok) {
          const body = JSON.parse(text) as { result?: T; error?: { code: number; message: string } };
          if (!body.error) {
            this.gapMs = Math.max(1000 / this.rps, this.gapMs * 0.95);
            return body.result as T;
          }
          if (body.error.code !== 429 && body.error.code !== -32429) throw new RpcRefused(`${method}: RPC error ${body.error.code} ${body.error.message}`);
          why = `RPC error ${body.error.code}`;
        } else if (res.status === 429 || res.status >= 500) {
          why = `HTTP ${res.status}`;
          const after = Number(res.headers.get('retry-after'));
          if (after > 0) retryMs = Math.min(60_000, after * 1000);
        } else {
          throw new RpcRefused(`${method}: HTTP ${res.status} ${text.slice(0, 200)}`);
        }
      } catch (e) {
        if (e instanceof RpcRefused) throw e;
        why = errMsg(e);
      }
      if (attempt >= 5) throw new RpcRefused(`${method}: gave up after ${attempt + 1} attempts (${why})`);
      this.gapMs = Math.min(10_000, this.gapMs * 2);
      log('rpcRetry', { method, why, inMs: retryMs, spacingMs: Math.round(this.gapMs) }, 'warn');
      await sleep(retryMs);
    }
  }
}

/** The newest `max` successful transactions of `account` (before `before`), and the update each carries. */
export async function scan(
  rpc: ReadOnlyRpc,
  account: string,
  programs: { pushOracle: string; receiver: string },
  max: number,
  before?: string
): Promise<{ rows: LagRow[]; failedTxs: number; missing: number; noUpdate: number; last?: string }> {
  const sigs: string[] = [];
  let failedTxs = 0;
  let cursor = before;
  while (sigs.length < max) {
    const limit = Math.min(1_000, max - sigs.length);
    const page = await rpc.call<{ signature: string; err: unknown }[]>('getSignaturesForAddress', [account, { limit, commitment: 'confirmed', ...(cursor ? { before: cursor } : {}) }]);
    for (const s of page) {
      if (s.err) failedTxs++;
      else sigs.push(s.signature);
    }
    if (page.length < limit) break;
    cursor = page[page.length - 1].signature;
  }
  const rows: LagRow[] = [];
  let missing = 0;
  let noUpdate = 0;
  for (const signature of sigs.slice(0, max)) {
    const tx = await rpc.call<RpcTransaction | null>('getTransaction', [signature, { encoding: 'json', maxSupportedTransactionVersion: 1, commitment: 'confirmed' }]);
    if (!tx || tx.blockTime === null) {
      missing++;
      continue;
    }
    const u = updateIn(tx, account, programs);
    if (!u) {
      noUpdate++;
      continue;
    }
    rows.push({ signature, slot: tx.slot, blockTime: tx.blockTime, ...u, lagSecs: tx.blockTime - u.publishTime });
    if (rows.length % 50 === 0) log('clockLagProgress', { account, read: rows.length, of: Math.min(max, sigs.length) });
  }
  return { rows, failedTxs, missing, noUpdate, last: sigs[sigs.length - 1] };
}

function parseArgs(argv: string[]) {
  const o = new Map<string, string>();
  const names: string[] = [];
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (['--programs', '--max', '--rps', '--before', '--out'].includes(a)) {
      if (i + 1 >= argv.length) throw new Error(`${a} needs a value`);
      o.set(a, argv[++i]);
    } else if (a.startsWith('--')) throw new Error(`unknown option ${a}`);
    else names.push(a);
  }
  const max = Number(o.get('--max') ?? 300);
  if (!Number.isSafeInteger(max) || max < 1) throw new Error(`--max ${o.get('--max')}: a whole number of at least 1`);
  return { programs: o.get('--programs'), max, rps: Number(o.get('--rps') ?? 2), before: o.get('--before'), out: o.get('--out'), names };
}

async function main(argv: string[], env: NodeJS.ProcessEnv): Promise<number> {
  const a = parseArgs(argv);
  if (!a.names.length) throw new Error('name at least one FEED (a commodity, SOL or a hex feed id) or push ACCOUNT');
  const pair = (a.programs ?? env.PYTH_PROGRAMS ?? 'pro') as PythProgramSet;
  if (!(pair in PYTH_PROGRAM_SETS)) throw new Error(`--programs ${pair}: pro or legacy`);
  const programs = { pushOracle: PYTH_PROGRAM_SETS[pair].pushOracle, receiver: PYTH_PROGRAM_SETS[pair].receiver };
  const rpc = new ReadOnlyRpc(env.RPC_URL || 'https://api.mainnet-beta.solana.com', a.rps);
  let failed = 0;
  for (const name of a.names) {
    let account: string;
    try {
      account = feedAccount(feedIdOf(name), new PublicKey(programs.pushOracle)).toBase58();
    } catch (e) {
      try {
        account = new PublicKey(name).toBase58();
      } catch {
        throw e;
      }
    }
    log('clockLagStart', { name, account, pair, max: a.max, rps: a.rps, rpc: rpc.url });
    try {
      const r = await scan(rpc, account, programs, a.max, a.before);
      if (a.out) fs.appendFileSync(a.out, r.rows.map((x) => `${JSON.stringify({ account, ...x })}\n`).join(''));
      log('clockLag', { name, ...summariseLag(account, r.rows), failedTxs: r.failedTxs, missing: r.missing, noUpdate: r.noUpdate, continueBefore: r.last, requests: rpc.requests });
    } catch (e) {
      failed++;
      log('rpcRefused', { name, account, message: errMsg(e) }, 'warn');
    }
  }
  return failed ? 1 : 0;
}

if (require.main === module) {
  main(process.argv.slice(2), process.env).then(
    (code) => process.exit(code),
    (e) => {
      log('fatal', { message: errMsg(e) });
      process.exit(2);
    }
  );
}
