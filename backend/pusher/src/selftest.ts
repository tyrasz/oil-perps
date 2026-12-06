// The pusher's decisions and configuration, without a network:
//   npx tsx src/selftest.ts
import assert from 'assert';
import * as http from 'http';
import { DEFAULT_POLICY, backoffMs, checkPolicy, confRatioBps, decide, deviationBps, lagging, percentile, priorityFee, type Quote } from './policy';
import { loadConfig } from './config';
import { HermesAuthError, HermesPool, HermesUnavailable } from './hermes';
import { feedState, sessionOpen } from './hours';
import { verdict } from './monitor';
import { Registry } from './metrics';
import * as A from './mock/accumulator';
import { MockHermes } from './mock/hermes';
import * as fs from 'fs';
import * as path from 'path';
import { PublicKey } from '@solana/web3.js';
import { LagTracker, checkWatchPolicy, DEFAULT_WATCH_POLICY } from './lag-watch';
import { CONFIG_DISCRIMINATOR, CONFIG_OFFSETS, MARKET_DISCRIMINATOR, MARKET_OFFSETS, PAUSE_MARKET_DISCRIMINATOR, decodeConfig, decodeMarket, marketAddress, pauseMarketIx, configAddress } from './perps';
import { loadWatchConfig, observe } from './watcher';
import { writePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';

const tests: [string, () => void | Promise<void>][] = [];
const test = (name: string, f: () => void | Promise<void>) => tests.push([name, f]);

// $3,623.512 at expo -3, published at t
const q = (price: bigint, publishTime: number, exponent = -3): Quote => ({ price, exponent, publishTime });
const T = 1_795_746_734;
const P = DEFAULT_POLICY;

test('deviation is in bps of the stored price, rounded up, across exponents', () => {
  assert.strictEqual(deviationBps(q(3_623_512n, T), q(3_623_512n, T)), 0);
  // 3.6235 of 3623.512 = 10.0000 bps
  assert.strictEqual(deviationBps(q(3_627_135n, T), q(3_623_512n, T)), 10);
  assert.strictEqual(deviationBps(q(3_627_134n, T), q(3_623_512n, T)), 10); // 9.997 → 10
  assert.strictEqual(deviationBps(q(3_623_513n, T), q(3_623_512n, T)), 1);
  // The same price at expo -3 and -8
  assert.strictEqual(deviationBps(q(362_351_200_000n, T, -8), q(3_623_512n, T)), 0);
  assert.strictEqual(deviationBps(q(1n, T), q(0n, T)), Number.POSITIVE_INFINITY);
});

test('a missing account is pushed (the first push creates it)', () => {
  assert.deepStrictEqual(decide(null, q(3_623_512n, T), T, P), { push: true, reason: 'missing' });
});

test('nothing is pushed unless Hermes is newer (off hours, or Hermes behind)', () => {
  const stored = q(3_623_512n, T);
  for (const t of [T, T - 1]) {
    // Even a big move or a stale account: the push oracle would refuse it
    assert.deepStrictEqual(decide(stored, q(4_000_000n, t), T + 3_600, P), { push: false, reason: 'nothingNewer' });
  }
});

test('a move at the threshold is pushed at once', () => {
  const d = decide(q(3_623_512n, T), q(3_627_135n, T + 1), T + 1, P);
  assert.deepStrictEqual(d, { push: true, reason: 'deviation', bps: 10 });
  const down = decide(q(3_623_512n, T), q(3_619_889n, T + 1), T + 1, P);
  assert.strictEqual(down.push && down.reason, 'deviation');
});

test('a quiet price is pushed on the heartbeat (5 s by default), not before', () => {
  const stored = q(3_623_512n, T);
  assert.deepStrictEqual(decide(stored, q(3_623_600n, T + 4), T + 4, P), { push: false, reason: 'withinPolicy', bps: 1, ageSecs: 4 });
  assert.deepStrictEqual(decide(stored, q(3_623_600n, T + 5), T + 5, P), { push: true, reason: 'heartbeat', ageSecs: 5 });
  assert.deepStrictEqual(decide(stored, q(3_623_600n, T + 9), T + 9, { ...P, heartbeatSecs: 10 }).push, false);
});

// With a confidence: $3,623.512 ± conf
const qc = (price: bigint, conf: bigint, publishTime: number): Quote => ({ price, conf, exponent: -3, publishTime });

test('a confidence band that widens or narrows past the threshold is pushed', () => {
  // 1.0 bps → 1.0 bps: nothing; 1.0 → 6.0 bps (≥ 5): push; 6.0 → 1.0: push
  assert.strictEqual(confRatioBps(qc(3_623_512n, 362n, T)), 0.99);
  const stored = qc(3_623_512n, 362n, T);
  assert.strictEqual(decide(stored, qc(3_623_512n, 400n, T + 1), T + 1, P).push, false);
  const wide = decide(stored, qc(3_623_512n, 2_174n, T + 1), T + 1, P);
  assert.deepStrictEqual(wide, { push: true, reason: 'confidence', fromBps: 0.99, toBps: 5.99 });
  assert.strictEqual(decide(qc(3_623_512n, 2_174n, T), qc(3_623_512n, 362n, T + 1), T + 1, P).push, true);
  // The price threshold is checked first; without a conf the check is skipped
  assert.strictEqual(decide(stored, qc(3_627_135n, 2_174n, T + 1), T + 1, P).push && 'deviation', 'deviation');
  assert.strictEqual(decide(q(3_623_512n, T), qc(3_623_512n, 2_174n, T + 1), T + 1, P).push, false);
  // Never without a newer publish time
  assert.strictEqual(decide(stored, qc(3_623_512n, 20_000n, T), T + 30, P).push, false);
});

test('backoff doubles to the cap with jitter; fees are a clamped percentile', () => {
  assert.strictEqual(backoffMs(0, 1_000, 30_000), 0);
  assert.deepStrictEqual([1, 2, 3, 6, 50].map((n) => backoffMs(n, 1_000, 30_000, () => 1)), [1_000, 2_000, 4_000, 30_000, 30_000]);
  assert.strictEqual(backoffMs(3, 1_000, 30_000, () => 0), 2_000);
  assert.strictEqual(percentile([5, 1, 3, 2, 4], 75), 4);
  assert.strictEqual(percentile([], 75), 0);
  // zeros (no contention) are ignored; the result is clamped to [min, max]
  assert.strictEqual(priorityFee([0, 0, 0], 75, 1_000, 200_000), 1_000);
  assert.strictEqual(priorityFee([0, 5_000, 10_000, 20_000, 40_000], 75, 1_000, 200_000), 20_000);
  assert.strictEqual(priorityFee([9e9], 75, 1_000, 200_000), 200_000);
});

test('market hours: closed outside the session, stalled only in session', () => {
  // Wed 2026-12-02 12:00 ET (17:00 UTC) is in session; Sat 2026-12-05 is not; the CME daily break 17:00-18:00 ET
  assert.strictEqual(sessionOpen('cme', Date.UTC(2026, 11, 2, 17) / 1000), true);
  assert.strictEqual(sessionOpen('cme', Date.UTC(2026, 11, 5, 17) / 1000), false);
  assert.strictEqual(sessionOpen('cme', Date.UTC(2026, 11, 2, 22, 30) / 1000), false);
  assert.strictEqual(sessionOpen('always', Date.UTC(2026, 11, 5, 17) / 1000), true);
  // test-hourly: weekly close at minute 50, reopen at minute 0
  assert.strictEqual(sessionOpen('test-hourly', Date.UTC(2026, 11, 5, 17, 55) / 1000), false);
  assert.strictEqual(sessionOpen('test-hourly', Date.UTC(2026, 11, 5, 17, 5) / 1000), true);
  assert.strictEqual(feedState(false, 3_600, 30), 'closed');
  assert.strictEqual(feedState(true, 29, 30), 'live');
  assert.strictEqual(feedState(true, 30, 30), 'stalled');
});

test('monitor: alarms on stale in session, missing or unusable; never on a closed market', () => {
  assert.deepStrictEqual(verdict(true, 12, 30), { alarm: false, state: 'fresh', ageSecs: 12 });
  assert.deepStrictEqual(verdict(true, 31, 30), { alarm: true, state: 'stale', ageSecs: 31 });
  assert.deepStrictEqual(verdict(false, 86_400, 30), { alarm: false, state: 'closed', ageSecs: 86_400 });
  assert.deepStrictEqual(verdict(false, null, 30), { alarm: true, state: 'missing', ageSecs: null });
  assert.strictEqual(verdict(true, 1, 30, 'owned by X').state, 'bad');
});

test('metrics render in the Prometheus text format', () => {
  const r = new Registry();
  const g = r.gauge('x_age_seconds', 'age');
  const c = r.counter('x_total', 'count');
  g.set(4, { feed: 'OIL' });
  c.inc({ feed: 'OIL', reason: 'heartbeat' });
  c.inc({ feed: 'OIL', reason: 'heartbeat' }, 2);
  assert.strictEqual(
    r.render(),
    '# HELP x_age_seconds age\n# TYPE x_age_seconds gauge\nx_age_seconds{feed="OIL"} 4\n# HELP x_total count\n# TYPE x_total counter\nx_total{feed="OIL",reason="heartbeat"} 3\n'
  );
});

test('accumulator encoding matches a real mainnet update (digest, guardian recovery, Merkle proof)', () => {
  const u = JSON.parse(fs.readFileSync(path.join(__dirname, '../e2e/hermes-xau-update.json'), 'utf8'));
  const raw = Buffer.from(u.binary.data[0], 'base64');
  const { vaa, updates } = A.decodeAccumulatorUpdate(raw);
  assert.ok(A.encodeAccumulatorUpdate(vaa, updates).equals(raw));
  const v = A.parseVaa(vaa);
  assert.deepStrictEqual([v.guardianSetIndex, v.emitterChain, v.emitterAddress.equals(A.PYTHNET_EMITTER), v.signatures.map((s) => s.index)], [1, 26, true, [1, 2, 4]]);
  // Mainnet guardian set 1 (59LY6jV5…, 2026-12-05): the recovered signers are its keys 1, 2 and 4
  const keys = ['41534bb176e461a3fb30479400f210549ecce638', '6502987b62f21cab7eb5ccd8f0173084b60d5b41', '44a3e8f6a382412cf6bb90a3f8106e68977476c9', '13edc776d3063549fdb0702af182edc905a539d4', '3af088854bb768065f4929e5bbdfa4cbb04c9af9'];
  for (const s of v.signatures) assert.strictEqual(A.recoverGuardian(v.body, s).toString('hex'), keys[s.index]);
  const root = A.parseMerkleRootPayload(v.payload).root;
  assert.ok(A.merkleCheck(root, updates[0].proof, updates[0].message));
  const m = A.decodePriceFeedMessage(updates[0].message);
  assert.deepStrictEqual([m.feedId.toString('hex'), m.price, m.exponent, m.publishTime], [XAU, 3_652_722n, -3, 1_795_808_657]);
  assert.ok(A.encodePriceFeedMessage(m).equals(updates[0].message));
});

test('a slot built for local guardians verifies the same way', () => {
  const secrets = [1, 2, 3, 4, 5].map((i) => Buffer.alloc(32, i));
  const msgs = [3, 5].map((n) => ({ feedId: Buffer.alloc(32, n), price: 100n * BigInt(n), conf: 1n, exponent: -2, publishTime: T + n, prevPublishTime: T, emaPrice: 1n, emaConf: 1n }));
  const { vaa, updates } = A.buildSlot(msgs, 7n, 1, [0, 1, 2].map((index) => ({ index, secret: secrets[index] })), 9n);
  const v = A.parseVaa(vaa);
  assert.deepStrictEqual([v.guardianSetIndex, v.signatures.length, v.emitterChain], [1, 3, 26]);
  for (const s of v.signatures) assert.ok(A.recoverGuardian(v.body, s).equals(A.guardianAddress(secrets[s.index])));
  const root = A.parseMerkleRootPayload(v.payload).root;
  // Two leaves: each proof is the other leaf's hash; a third message does not verify
  updates.forEach((u, i) => assert.ok(A.merkleCheck(root, u.proof, u.message) && A.decodePriceFeedMessage(u.message).price === msgs[i].price));
  assert.ok(!A.merkleCheck(root, updates[0].proof, updates[1].message));
  // Five leaves pad to eight: proofs of length 3
  const five = A.merkleTree([1, 2, 3, 4, 5].map((n) => Buffer.from([n])));
  assert.ok(five.proofs.every((p, i) => p.length === 3 && A.merkleCheck(five.root, p, Buffer.from([i + 1]))));
});

/** A mock Hermes on a random localhost port, for the client tests. */
async function withMock<T>(f: (url: string, mock: MockHermes) => Promise<T>): Promise<T> {
  const mock = new MockHermes({ guardianSetIndex: 1, signers: [{ index: 0, secret: Buffer.alloc(32, 7) }], apiKey: 'good', feeds: [{ id: XAU, price: 4200.5, exponent: -3 }] });
  const server = http.createServer(mock.handler());
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', () => r()));
  const port = (server.address() as { port: number }).port;
  try {
    return await f(`http://127.0.0.1:${port}`, mock);
  } finally {
    server.close();
  }
}

test('Hermes: bearer key, 401 is fatal, failover across endpoints, older updates by publish time', () =>
  withMock(async (url, mock) => {
    const ok = await new HermesPool([url], 'good').latest([XAU], true);
    assert.strictEqual(ok.quotes.get(XAU)!.price, 4_200_500n);
    assert.strictEqual(ok.binary.length, 1);
    await assert.rejects(new HermesPool([url], 'bad').latest([XAU], false), (e: unknown) => e instanceof HermesAuthError && e.status === 401 && /PYTH_API_KEY/.test(e.message));
    await assert.rejects(new HermesPool([url], '').latest([XAU], false), HermesAuthError);
    // A dead endpoint first, then a failing one: the pool moves on and remembers the good one
    const pool = new HermesPool(['http://127.0.0.1:1', url], 'good', 1_000);
    mock.fail(503, 1);
    await assert.rejects(pool.latest([XAU], false), HermesUnavailable);
    assert.strictEqual((await pool.latest([XAU], false)).endpoint, url);
    assert.strictEqual(pool.endpoint, url);
    // A newer slot, then the older one by publish time
    const t0 = ok.quotes.get(XAU)!.publishTime;
    mock.set([{ id: XAU, price: 4300, publishTime: t0 + 10 }]);
    assert.strictEqual((await pool.latest([XAU], false)).quotes.get(XAU)!.price, 4_300_000n);
    assert.strictEqual((await pool.latest([XAU], true, t0 + 5)).quotes.get(XAU)!.publishTime, t0);
  }));

test('lag alerts only while Hermes is newer and past the line', () => {
  assert.strictEqual(lagging(null, q(1n, T), P), true);
  assert.strictEqual(lagging(q(3_623_512n, T), q(3_700_000n, T), P), false);
  assert.strictEqual(lagging(q(3_623_512n, T), q(3_627_135n, T + 1), P), true);
  assert.strictEqual(lagging(q(3_623_512n, T), q(3_626_000n, T + 1), P), false);
});

test('the policy stays inside §18 #21', () => {
  checkPolicy(DEFAULT_POLICY);
  assert.strictEqual(DEFAULT_POLICY.heartbeatSecs, 5);
  assert.throws(() => checkPolicy({ ...P, confChangeBps: 0 }), /confidence/);
  assert.throws(() => checkPolicy({ ...P, deviationBps: 11 }), /deviation/);
  assert.throws(() => checkPolicy({ ...P, deviationBps: 0 }), /deviation/);
  assert.throws(() => checkPolicy({ ...P, heartbeatSecs: 30 }), /heartbeat/);
  assert.throws(() => checkPolicy({ ...P, lagAlertBps: 5 }), /lag alert/);
});

test('configuration: program pair and API key required, commodities from the feed table', () => {
  const env = { PYTH_PROGRAMS: 'pro', PYTH_API_KEY: 'k' };
  assert.throws(() => loadConfig([], { PYTH_API_KEY: 'k' }), /PYTH_PROGRAMS/);
  assert.throws(() => loadConfig([], { PYTH_PROGRAMS: 'pro' }), /PYTH_API_KEY/);
  // A dry run may go without a key, to show Hermes' 401
  assert.strictEqual(loadConfig(['--dry-run'], { PYTH_PROGRAMS: 'pro' }).apiKey, '');
  assert.throws(() => loadConfig([], { ...env, PRIORITY_FEE: '300000' }), /PRIORITY_FEE_MAX/);
  assert.throws(() => loadConfig([], { ...env, MARKET_HOURS: 'nyse' }), /MARKET_HOURS/);
  assert.throws(() => loadConfig([], { ...env, POLL_MS: '20000' }), /POLL_MS/);
  assert.throws(() => loadConfig(['PLATINUM'], env), /Unknown commodity/);
  assert.throws(() => loadConfig([], { ...env, HEARTBEAT_SECS: '60' }), /heartbeat/);
  const all = loadConfig(['--once'], env);
  assert.deepStrictEqual(all.commodities, ['OIL', 'GOLD', 'SILVER', 'NATGAS', 'COPPER']);
  assert.strictEqual(all.receiver.toBase58(), 'rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp');
  assert.strictEqual(all.pushOracle.toBase58(), 'pyt2F414BA6dPttK6RddPZUdHfapoBN24GL5wbrPCou');
  assert.ok(all.once && !all.dryRun);
  const legacy = loadConfig(['--dry-run', 'GOLD'], { ...env, PYTH_PROGRAMS: 'legacy', RPC_URLS: 'http://a, http://b' });
  assert.deepStrictEqual(legacy.commodities, ['GOLD']);
  assert.deepStrictEqual(legacy.rpcUrls, ['http://a', 'http://b']);
  assert.deepStrictEqual([all.hermesUrls, all.hours, all.fee.fixed, all.policy.heartbeatSecs], [['https://hermes.pyth.network'], 'cme', null, 5]);
  const tuned = loadConfig([], { ...env, HERMES_URLS: 'http://h1, http://h2', JITO_URL: 'http://j', JITO_TIP_LAMPORTS: '1000', PRIORITY_FEE: '5000' });
  assert.deepStrictEqual([tuned.hermesUrls, tuned.sendOnlyUrls, tuned.jitoTipLamports, tuned.fee.fixed], [['http://h1', 'http://h2'], ['http://j'], 1000, 5000]);
  assert.strictEqual(legacy.pushOracle.toBase58(), 'pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT');
});

// --- lag watcher (D55) ---

test('the watcher pauses only after lagging for the whole delay in a row', () => {
  const t = new LagTracker({ lagBps: 10, pauseAfterSecs: 5 });
  assert.deepStrictEqual(t.observe('GOLD', 'lagging', 100), { action: 'wait', laggingSecs: 0 });
  assert.deepStrictEqual(t.observe('GOLD', 'lagging', 104.9), { action: 'wait', laggingSecs: 4.900000000000006 });
  assert.deepStrictEqual(t.observe('GOLD', 'lagging', 105), { action: 'pause', laggingSecs: 5 });
  // One reading that is not lagging, or that could not be made, restarts the count
  for (const gap of ['ok', 'unknown'] as const) {
    const u = new LagTracker({ lagBps: 10, pauseAfterSecs: 5 });
    u.observe('OIL', 'lagging', 0);
    u.observe('OIL', gap, 3);
    assert.deepStrictEqual(u.observe('OIL', 'lagging', 6), { action: 'wait', laggingSecs: 0 });
  }
  // Markets are counted apart
  t.observe('OIL', 'lagging', 105);
  assert.strictEqual(t.observe('OIL', 'lagging', 106).action, 'wait');
  t.reset('GOLD');
  assert.strictEqual(t.observe('GOLD', 'lagging', 200).action, 'wait');
  assert.strictEqual(new LagTracker({ lagBps: 10, pauseAfterSecs: 0 }).observe('X', 'lagging', 1).action, 'pause');
  checkWatchPolicy(DEFAULT_WATCH_POLICY);
  assert.throws(() => checkWatchPolicy({ lagBps: 0, pauseAfterSecs: 5 }), /lag threshold/);
  assert.throws(() => checkWatchPolicy({ lagBps: 10, pauseAfterSecs: 61 }), /pause delay/);
});

// Field sizes of the IDL's types, to place each field
const idl = JSON.parse(fs.readFileSync(path.join(__dirname, '../../../frontend/src/idl/perps_core.json'), 'utf8'));
const size = (t: unknown): number => {
  if (t === 'pubkey') return 32;
  if (t === 'u8' || t === 'bool') return 1;
  if (t === 'u32' || t === 'i32') return 4;
  if (t === 'u64' || t === 'i64') return 8;
  const a = (t as { array?: [unknown, number] }).array;
  if (a) return size(a[0]) * a[1];
  throw new Error(`no size for ${JSON.stringify(t)}`);
};
const offsetsOf = (name: string): Record<string, number> => {
  const ty = idl.types.find((x: { name: string }) => x.name === name);
  let o = 8;
  const out: Record<string, number> = {};
  for (const f of ty.type.fields) {
    out[f.name] = o;
    o += size(f.type);
  }
  return out;
};

test('account offsets and discriminators match the committed IDL', () => {
  const m = offsetsOf('Market');
  assert.deepStrictEqual(MARKET_OFFSETS, {
    collateralMint: m.collateral_mint, pythPriceFeed: m.pyth_price_feed, commodity: m.commodity, isPaused: m.is_paused,
    settlementPrice: m.settlement_price, pythFeedId: m.pyth_feed_id, oracleProgram: m.oracle_program,
  });
  const c = offsetsOf('ProtocolConfig');
  assert.deepStrictEqual(CONFIG_OFFSETS, { admin: c.admin, guardian: c.guardian });
  const disc = (list: { name: string; discriminator: number[] }[], n: string) => list.find((x) => x.name === n)!.discriminator;
  assert.deepStrictEqual(Array.from(MARKET_DISCRIMINATOR), disc(idl.accounts, 'Market'));
  assert.deepStrictEqual(Array.from(CONFIG_DISCRIMINATOR), disc(idl.accounts, 'ProtocolConfig'));
  assert.deepStrictEqual(Array.from(PAUSE_MARKET_DISCRIMINATOR), disc(idl.instructions, 'pause_market'));
  const ix = idl.instructions.find((x: { name: string }) => x.name === 'pause_market');
  assert.deepStrictEqual(ix.accounts.map((a: { name: string }) => a.name), ['signer', 'config', 'market']);
  assert.deepStrictEqual(ix.args, []);
});

// A Market account with the fields the watcher reads
const XAU = '765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2';
const RECEIVER = new PublicKey('rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp');
const FEED = new PublicKey('csXV1aFF7uAfTHYWx6dDj718hnf7dUDU8v54dubib17');
const MINT = new PublicKey('4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU');
function marketBytes(paused: boolean, settlement = 0n): Uint8Array {
  const d = new Uint8Array(434);
  d.set(MARKET_DISCRIMINATOR, 0);
  d.set(MINT.toBytes(), MARKET_OFFSETS.collateralMint);
  d.set(FEED.toBytes(), MARKET_OFFSETS.pythPriceFeed);
  d.set(Buffer.from('GOLD'), MARKET_OFFSETS.commodity);
  d[MARKET_OFFSETS.isPaused] = paused ? 1 : 0;
  new DataView(d.buffer).setBigUint64(MARKET_OFFSETS.settlementPrice, settlement, true);
  d.set(Buffer.from(XAU, 'hex'), MARKET_OFFSETS.pythFeedId);
  d.set(RECEIVER.toBytes(), MARKET_OFFSETS.oracleProgram);
  return d;
}

test('decodes the market and config fields, and refuses other accounts', () => {
  const v = decodeMarket(marketBytes(false));
  assert.strictEqual(v.commodity, 'GOLD');
  assert.ok(v.pythPriceFeed.equals(FEED) && v.oracleProgram.equals(RECEIVER) && v.collateralMint.equals(MINT));
  assert.strictEqual(Buffer.from(v.pythFeedId).toString('hex'), XAU);
  assert.deepStrictEqual([v.isPaused, v.settled], [false, false]);
  assert.deepStrictEqual([decodeMarket(marketBytes(true)).isPaused, decodeMarket(marketBytes(false, 3_600_000_000n)).settled], [true, true]);
  const bad = marketBytes(false);
  bad[0] ^= 1;
  assert.throws(() => decodeMarket(bad), /not a perps-core Market/);
  assert.throws(() => decodeMarket(marketBytes(false).slice(0, 300)), /not a perps-core Market/);
  const cfg = new Uint8Array(8 + 32 * 4 + 2);
  cfg.set(CONFIG_DISCRIMINATOR, 0);
  cfg.set(MINT.toBytes(), CONFIG_OFFSETS.guardian);
  assert.ok(decodeConfig(cfg).guardian.equals(MINT));
  assert.throws(() => decodeConfig(marketBytes(false)), /ProtocolConfig/);
  const ix = pauseMarketIx(FEED, marketAddress(MINT, 'GOLD'));
  assert.deepStrictEqual(ix.keys.map((k) => [k.isSigner, k.isWritable]), [[true, false], [false, false], [false, true]]);
  assert.ok(ix.keys[1].pubkey.equals(configAddress()));
});

test('one reading: lagging, ok, or unknown with the reason', () => {
  const m = decodeMarket(marketBytes(false));
  const account = (price: bigint, publishTime: number, feedId = XAU) => ({
    owner: RECEIVER,
    data: writePriceUpdateV2({
      writeAuthority: FEED.toBytes(), feedId: Buffer.from(feedId, 'hex'), price, conf: 263n, exponent: -3,
      publishTime: BigInt(publishTime), prevPublishTime: BigInt(publishTime - 1), emaPrice: price, emaConf: 0n, postedSlot: 1n,
    }),
  });
  const P = DEFAULT_WATCH_POLICY;
  assert.strictEqual(observe(m, account(3_623_512n, T), q(3_627_135n, T + 1), P).obs, 'lagging');
  assert.strictEqual(observe(m, account(3_623_512n, T), q(3_625_000n, T + 1), P).obs, 'ok');
  // Hermes not newer: the stored price is the latest there is (off hours)
  assert.strictEqual(observe(m, account(3_623_512n, T), q(4_000_000n, T), P).obs, 'ok');
  assert.deepStrictEqual(observe(m, account(3_623_512n, T), undefined, P), { obs: 'unknown', why: 'no Hermes price' });
  assert.strictEqual(observe(m, null, q(1n, T), P).why, 'pinned feed account missing');
  assert.match(observe(m, { ...account(3_623_512n, T), owner: MINT }, q(1n, T + 1), P).why!, /owned by/);
  assert.match(observe(m, account(3_623_512n, T, 'ab'.repeat(32)), q(1n, T + 1), P).why!, /another feed id/);
});

test('watcher configuration: mint, key and API key required', () => {
  const env = { PERPS_COLLATERAL_MINT: MINT.toBase58(), PYTH_API_KEY: 'k', GUARDIAN_KEYPAIR: '/g.json' };
  assert.throws(() => loadWatchConfig([], { ...env, PERPS_COLLATERAL_MINT: '' }), /PERPS_COLLATERAL_MINT/);
  assert.throws(() => loadWatchConfig([], { ...env, PYTH_API_KEY: '' }), /PYTH_API_KEY/);
  assert.throws(() => loadWatchConfig([], { ...env, GUARDIAN_KEYPAIR: '' }), /GUARDIAN_KEYPAIR/);
  assert.ok(loadWatchConfig(['--dry-run'], { ...env, GUARDIAN_KEYPAIR: '' }).dryRun);
  assert.throws(() => loadWatchConfig(['PLATINUM'], env), /Unknown commodity/);
  assert.throws(() => loadWatchConfig([], { ...env, PAUSE_AFTER_SECS: '90' }), /pause delay/);
  const c = loadWatchConfig(['GOLD'], { ...env, LAG_BPS: '25', RPC_URLS: 'http://a,http://b' });
  assert.deepStrictEqual([c.commodities, c.policy, c.rpcUrls], [['GOLD'], { lagBps: 25, pauseAfterSecs: 5 }, ['http://a', 'http://b']]);
});

(async () => {
  let failed = 0;
  for (const [name, f] of tests) {
    try {
      await f();
      console.log(`ok - ${name}`);
    } catch (e) {
      failed++;
      console.log(`not ok - ${name}\n  ${(e as Error).stack}`);
    }
  }
  console.log(`selftest: ${tests.length - failed} passed${failed ? `, ${failed} failed` : ''}`);
  process.exit(failed ? 1 : 0);
})();
