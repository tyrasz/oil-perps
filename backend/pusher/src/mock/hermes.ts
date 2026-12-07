// Mock Hermes (TEST ONLY, localhost): serves Hermes' price-update API with
// accumulator updates whose Merkle root is signed by the LOCAL guardian set
// that e2e/genesis.ts put in the validator's genesis, under Pythnet's emitter
// (chain 26, "PythnetPythnet…"), so Pyth's real Receiver and push oracle
// accept them as they would a mainnet update. Never point anything public at it.
//
//   npx tsx src/mock/hermes.ts --guardians <guardians.json> [--port 8788]
//       [--api-key KEY] [--feed ID:PRICE:EXPO ...] [--drive SECS] [--tree-size N]
//
// API (the subset of Hermes v2 the pusher, the watcher and the SDK use):
//   GET  /v2/updates/price/latest?ids[]=..&encoding=base64|hex&parsed=true
//   GET  /v2/updates/price/<publish_time>?ids[]=..   the newest slot with each
//        feed published at or before that time (an OLDER update, for tests)
//   GET  /v2/updates/price/stream?ids[]=..&encoding=base64&parsed=true
//        server-sent events: each new slot carrying any of the ids, as it is
//        published (nothing on connect), for src/capture.ts
//   GET  /v2/price_feeds                              catalog (no key, as Hermes)
// The /v2/updates routes need `Authorization: Bearer <api key>` when
// --api-key is set (401 otherwise, as Hermes since 2026-08-26).
// Control (localhost tests and the localnet price driver):
//   POST /mock/price  {"id", "price" (number), "conf"?, "publishTime"?}...
//                     or a list of them: a new slot with these feeds updated
//   POST /mock/fail   {"status": 503, "count": 3}  the next N update requests fail
//   GET  /mock/state
// With --drive SECS, each feed follows a geometric Brownian motion and a new
// slot is published every SECS (publish time = wall clock), as Pythnet does
// while a market is open. Without it, prices change only through /mock/price.
import * as fs from 'fs';
import * as http from 'http';
import { buildSlot, type Guardian, type MerkleUpdate, type PriceFeedMessage, encodeAccumulatorUpdate } from './accumulator';

export interface FeedState {
  id: string;
  price: bigint;
  conf: bigint;
  exponent: number;
  publishTime: number;
  prevPublishTime: number;
}

interface Slot {
  slot: bigint;
  vaa: Buffer;
  /** by feed id */
  updates: Map<string, { msg: PriceFeedMessage; update: MerkleUpdate }>;
}

export interface MockHermesOptions {
  guardianSetIndex: number;
  signers: Guardian[];
  apiKey?: string;
  feeds: { id: string; price: number; exponent: number }[];
  history?: number;
  /** pad each slot's Merkle tree to this many leaves (4096: mainnet's 12-node proofs) */
  treeSize?: number;
  log?: (o: Record<string, unknown>) => void;
}

const norm = (id: string) => id.replace(/^0x/, '').toLowerCase();

export class MockHermes {
  readonly feeds = new Map<string, FeedState>();
  private slots: Slot[] = [];
  private slotNo = 1_000_000n;
  private sequence = 1n;
  private failNext = { status: 0, count: 0 };
  private streams = new Set<{ ids: string[]; enc: string; parsed: boolean; res: http.ServerResponse }>();
  requests = 0;
  unauthorized = 0;

  constructor(private o: MockHermesOptions) {
    const now = Math.floor(Date.now() / 1000);
    for (const f of o.feeds) {
      const p = BigInt(Math.round(f.price * 10 ** -f.exponent));
      this.feeds.set(norm(f.id), { id: norm(f.id), price: p, conf: p / 3_000n, exponent: f.exponent, publishTime: now, prevPublishTime: now - 1 });
    }
    this.publish();
  }

  /** A new slot carrying every feed's current message. */
  publish(): Slot {
    const msgs: PriceFeedMessage[] = [...this.feeds.values()].map((f) => ({
      feedId: Buffer.from(f.id, 'hex'),
      price: f.price,
      conf: f.conf,
      exponent: f.exponent,
      publishTime: f.publishTime,
      prevPublishTime: f.prevPublishTime,
      emaPrice: f.price,
      emaConf: f.conf,
    }));
    const { vaa, updates } = buildSlot(msgs, this.slotNo++, this.o.guardianSetIndex, this.o.signers, this.sequence++, this.o.treeSize ?? 4_096);
    const slot: Slot = { slot: this.slotNo - 1n, vaa, updates: new Map(msgs.map((m, i) => [m.feedId.toString('hex'), { msg: m, update: updates[i] }])) };
    this.slots.push(slot);
    if (this.slots.length > (this.o.history ?? 600)) this.slots.shift();
    for (const s of this.streams) {
      const ids = s.ids.filter((id) => slot.updates.has(id));
      if (ids.length) s.res.write(`data: ${JSON.stringify(this.body(this.encodeSlot(slot, ids), s.enc, s.parsed))}\n\n`);
    }
    return slot;
  }

  /** Stream clients connected now. */
  get streamClients(): number {
    return this.streams.size;
  }

  /** End every stream, so the server can close. */
  endStreams(): void {
    for (const s of this.streams) s.res.end();
    this.streams.clear();
  }

  /** One accumulator update with `ids`' messages from slot `s`, and their parsed form. */
  private encodeSlot(s: Slot, ids: string[]): { binary: Buffer[]; parsed: unknown[] } {
    const parsed = ids.map((id) => {
      const m = s.updates.get(id)!.msg;
      const p = { price: m.price.toString(), conf: m.conf.toString(), expo: m.exponent, publish_time: m.publishTime };
      return {
        id,
        price: p,
        ema_price: { ...p, price: m.emaPrice.toString(), conf: m.emaConf.toString() },
        metadata: { slot: Number(s.slot), proof_available_time: m.publishTime, prev_publish_time: m.prevPublishTime },
      };
    });
    return { binary: [encodeAccumulatorUpdate(s.vaa, ids.map((id) => s.updates.get(id)!.update))], parsed };
  }

  private body(u: { binary: Buffer[]; parsed: unknown[] }, enc: string, parsed: boolean): Record<string, unknown> {
    const out: Record<string, unknown> = { binary: { encoding: enc, data: u.binary.map((b) => b.toString(enc === 'base64' ? 'base64' : 'hex')) } };
    if (parsed) out.parsed = u.parsed;
    return out;
  }

  /** Set feeds (price as a number in units) and publish a slot. A publish time not after the last is moved to last + 1. */
  set(changes: { id: string; price: number; conf?: number; publishTime?: number }[]): void {
    for (const c of changes) {
      const f = this.feeds.get(norm(c.id));
      if (!f) throw new Error(`unknown feed ${c.id}`);
      const scale = 10 ** -f.exponent;
      const t = Math.max(c.publishTime ?? Math.floor(Date.now() / 1000), f.publishTime + 1);
      f.prevPublishTime = f.publishTime;
      f.publishTime = t;
      f.price = BigInt(Math.round(c.price * scale));
      f.conf = c.conf !== undefined ? BigInt(Math.round(c.conf * scale)) : f.price / 3_000n;
    }
    this.publish();
  }

  /** One accumulator update per slot needed so each id's message is from `pick` (newest slot by default). */
  updateFor(ids: string[], atOrBefore?: number): { binary: Buffer[]; parsed: unknown[] } {
    const bySlot = new Map<Slot, string[]>();
    for (const id of ids) {
      let s: Slot | undefined;
      for (let i = this.slots.length - 1; i >= 0; i--) {
        const u = this.slots[i].updates.get(id);
        if (u && (atOrBefore === undefined || u.msg.publishTime <= atOrBefore)) {
          s = this.slots[i];
          break;
        }
      }
      if (!s) throw Object.assign(new Error(`Price ids not found: ${id}`), { status: 404 });
      bySlot.set(s, [...(bySlot.get(s) ?? []), id]);
    }
    const binary: Buffer[] = [];
    const parsed: unknown[] = [];
    for (const [s, sids] of bySlot) {
      const u = this.encodeSlot(s, sids);
      binary.push(...u.binary);
      parsed.push(...u.parsed);
    }
    return { binary, parsed };
  }

  fail(status: number, count: number): void {
    this.failNext = { status, count };
  }

  handler(): http.RequestListener {
    return (req, res) => {
      const url = new URL(req.url ?? '/', 'http://localhost');
      const reply = (status: number, body: unknown) => {
        res.writeHead(status, { 'content-type': typeof body === 'string' ? 'text/plain' : 'application/json' });
        res.end(typeof body === 'string' ? body : JSON.stringify(body));
      };
      try {
        if (req.method === 'POST' && url.pathname.startsWith('/mock/')) {
          let raw = '';
          req.on('data', (c) => (raw += c));
          req.on('end', () => {
            try {
              const body = JSON.parse(raw || '{}');
              if (url.pathname === '/mock/price') this.set(Array.isArray(body) ? body : [body]);
              else if (url.pathname === '/mock/fail') this.fail(body.status ?? 503, body.count ?? 1);
              else return reply(404, 'not found');
              reply(200, { ok: true });
            } catch (e) {
              reply(400, (e as Error).message);
            }
          });
          return;
        }
        if (url.pathname === '/mock/state') {
          return reply(200, {
            requests: this.requests,
            unauthorized: this.unauthorized,
            slots: this.slots.length,
            feeds: [...this.feeds.values()].map((f) => ({ ...f, price: f.price.toString(), conf: f.conf.toString() })),
          });
        }
        if (url.pathname === '/v2/price_feeds') {
          return reply(200, [...this.feeds.keys()].map((id) => ({ id, attributes: { asset_type: 'Mock', symbol: `MOCK.${id.slice(0, 6)}` } })));
        }
        const m = url.pathname.match(/^\/v2\/updates\/price\/(latest|stream|\d+)$/);
        if (!m) return reply(404, 'not found');
        this.requests++;
        if (this.o.apiKey && req.headers.authorization !== `Bearer ${this.o.apiKey}`) {
          this.unauthorized++;
          return reply(401, { message: 'Unauthorized: a valid API key is required' });
        }
        if (this.failNext.count > 0) {
          this.failNext.count--;
          return reply(this.failNext.status, 'injected failure');
        }
        const ids = url.searchParams.getAll('ids[]').map(norm);
        if (!ids.length) return reply(400, 'ids[] required');
        const enc = url.searchParams.get('encoding') ?? 'hex';
        if (m[1] === 'stream') {
          const unknown = ids.find((id) => !this.feeds.has(id));
          if (unknown) return reply(404, `Price ids not found: ${unknown}`);
          const s = { ids, enc, parsed: url.searchParams.get('parsed') !== 'false', res };
          res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
          res.flushHeaders();
          this.streams.add(s);
          res.on('close', () => this.streams.delete(s));
          return;
        }
        reply(200, this.body(this.updateFor(ids, m[1] === 'latest' ? undefined : Number(m[1])), enc, url.searchParams.get('parsed') !== 'false'));
      } catch (e) {
        const err = e as Error & { status?: number };
        reply(err.status ?? 500, err.message);
      }
    };
  }
}

/** Gaussian (Box–Muller). */
function normal(): number {
  const u = 1 - Math.random();
  return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * Math.random());
}

if (require.main === module) {
  const args = process.argv.slice(2);
  const opt = (name: string) => {
    const i = args.indexOf(name);
    return i >= 0 ? args[i + 1] : undefined;
  };
  const all = (name: string) => args.flatMap((a, i) => (a === name ? [args[i + 1]] : []));
  const gfile = opt('--guardians');
  if (!gfile) throw new Error('--guardians <guardians.json> is required (e2e/genesis.ts writes it)');
  const g = JSON.parse(fs.readFileSync(gfile, 'utf8'));
  const signers: Guardian[] = g.secrets.slice(0, g.quorum).map((s: string, index: number) => ({ index, secret: Buffer.from(s, 'hex') }));
  const feeds = all('--feed').map((f) => {
    const [id, price, expo] = f.split(':');
    return { id, price: Number(price), exponent: Number(expo ?? -8) };
  });
  if (!feeds.length) throw new Error('at least one --feed ID:PRICE[:EXPO]');
  const log = (o: Record<string, unknown>) => console.log(JSON.stringify({ t: new Date().toISOString(), ...o }));
  const mock = new MockHermes({ guardianSetIndex: g.guardianSetIndex, signers, apiKey: opt('--api-key'), feeds, treeSize: Number(opt('--tree-size') ?? 4_096), log });
  const port = Number(opt('--port') ?? 8788);
  const server = http.createServer(mock.handler()).listen(port, '127.0.0.1', () =>
    log({ event: 'mockHermes', port, feeds: feeds.map((f) => f.id), guardianSet: g.guardianSetIndex, signers: signers.length, auth: !!opt('--api-key') })
  );
  const drive = Number(opt('--drive') ?? 0);
  let timer: NodeJS.Timeout | undefined;
  if (drive > 0) {
    // ≈ 2% a day of volatility, compressed to make movement visible in a short test
    const sigma = Number(opt('--sigma') ?? 0.0005);
    timer = setInterval(() => {
      mock.set(
        [...mock.feeds.values()].map((f) => {
          const px = Number(f.price) * 10 ** f.exponent;
          return { id: f.id, price: px * Math.exp(sigma * Math.sqrt(drive) * normal()) };
        })
      );
    }, drive * 1000);
  }
  const stop = () => {
    if (timer) clearInterval(timer);
    mock.endStreams();
    server.close(() => process.exit(0));
  };
  process.on('SIGTERM', stop);
  process.on('SIGINT', stop);
}
