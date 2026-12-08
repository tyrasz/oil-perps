// The pusher's decisions and configuration, without a network:
//   npx tsx src/selftest.ts
import assert from 'assert';
import * as http from 'http';
import { DEFAULT_POLICY, KEEPER_LIQ_AGE_GUARD_SECS, backoffMs, checkPolicy, clockUnixTimestamp, confRatioBps, decide, deviationBps, lagging, percentile, priorityFee, type Quote } from './policy';
import { loadConfig } from './config';
import { Pusher } from './main';
import { HermesAuthError, HermesPool, HermesUnavailable } from './hermes';
import { feedState, sessionOpen } from './hours';
import { alarmLine, loadMonitorConfig, scan, verdict } from './monitor';
import { Registry } from './metrics';
import * as A from './mock/accumulator';
import { MockHermes } from './mock/hermes';
import * as fs from 'fs';
import * as path from 'path';
import { PublicKey, SYSVAR_CLOCK_PUBKEY } from '@solana/web3.js';
import { LagTracker, checkWatchPolicy, DEFAULT_WATCH_POLICY } from './lag-watch';
import { CONFIG_DISCRIMINATOR, CONFIG_OFFSETS, DEFAULT_LIQ_MAX_AGE_SECS, MARKET_DISCRIMINATOR, MARKET_MIN_LEN, MARKET_OFFSETS, PAUSE_MARKET_DISCRIMINATOR, PERPS_CORE_PROGRAM_ID, decodeConfig, decodeMarket, marketAddress, pauseMarketIx, configAddress } from './perps';
import { loadWatchConfig, observe } from './watcher';
import { writePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';
import { DEFAULT_MIN_DELAY_SECS, DEFAULT_PUBLISH_WINDOW_SECS, EXEC_GRACE_SECS, clockBehindFeed, execDeadline, executable, inOrderWindow, targetTime } from './timing';
import { analyse, capture, parseCaptureArgs, probe, probeTargets, signedUpdates, type CaptureRow, type UpdateRow } from './capture';
import { POST_UPDATE, UPDATE_PRICE_FEED, summariseLag, updateIn, type LagRow, type RpcTransaction } from './clocklag';
import { feedIdOf } from './feeds';
import * as bs58 from '@coral-xyz/anchor/dist/cjs/utils/bytes/bs58';
import { registerOrderTests } from './selftest-orders';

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

test("monitor: alarms past the market's liq_max_age_secs (15 s by default), by the cluster clock read with the feeds", async () => {
  // The default line is liquidation's default bound, not the 60 s read limit
  const env = { PYTH_PROGRAMS: 'pro', MARKET_HOURS: 'always' };
  assert.deepStrictEqual([loadMonitorConfig([], env).maxAgeSecs, loadMonitorConfig([], env).markets], [DEFAULT_LIQ_MAX_AGE_SECS, null]);
  assert.strictEqual(DEFAULT_LIQ_MAX_AGE_SECS, 15);
  assert.strictEqual(loadMonitorConfig([], { ...env, MONITOR_MAX_AGE_SECS: '10' }).maxAgeSecs, 10);
  assert.throws(() => loadMonitorConfig([], { ...env, MONITOR_MAX_AGE_SECS: '60' }), /MONITOR_MAX_AGE_SECS/);
  assert.throws(() => loadMonitorConfig([], { ...env, PERPS_COLLATERAL_MINT: 'x' }), /PERPS_COLLATERAL_MINT is not a public key/);
  // A market's own bound lowers the line, never raises it
  assert.deepStrictEqual([alarmLine(15, null), alarmLine(15, 10), alarmLine(15, 30), alarmLine(10, 30)], [15, 10, 15, 10]);

  const cfg = loadMonitorConfig(['GOLD', 'OIL'], { ...env, PERPS_COLLATERAL_MINT: MINT.toBase58() });
  assert.ok(cfg.markets!.mint.equals(MINT) && cfg.markets!.program.equals(PERPS_CORE_PROGRAM_ID));
  const [gold, oil] = cfg.feeds;
  // The cluster clock at C; wall time a second ahead, as measured (D57 (3))
  const C = T;
  const wall = C + 1;
  let stored = C - 15;
  let liq: number | null = 15;
  let withClock = true;
  let calls = 0;
  const fake = {
    getMultipleAccountsInfo: async (keys: PublicKey[]) => {
      calls++;
      // One call: the feeds, then their markets, then the Clock sysvar
      assert.deepStrictEqual(keys.map((k) => k.toBase58()), [gold.account, oil.account, marketAddress(MINT, 'GOLD'), marketAddress(MINT, 'OIL'), SYSVAR_CLOCK_PUBKEY].map((k) => k.toBase58()));
      return [
        priceAccount(stored),
        null,
        liq === null ? null : { owner: PERPS_CORE_PROGRAM_ID, data: Buffer.from(marketBytes(false, 0n, liq)) },
        null,
        withClock ? { owner: SYSVAR_CLOCK_PUBKEY, data: Buffer.from(clockData(C)) } : null,
      ];
    },
  };
  const rpcs = { read: <R>(f: (c: never) => Promise<R>) => f(fake as never) };
  const at = async () => {
    const s = await scan(cfg, rpcs, wall);
    return [s.clusterClock, s.readings.map((r) => [r.feed.commodity, r.verdict.state, r.verdict.ageSecs, r.maxAgeSecs, r.liqMaxAgeSecs])];
  };
  // 15 s by the cluster clock is still accepted (16 by wall time would alarm); OIL's account is missing
  assert.deepStrictEqual(await at(), [true, [['GOLD', 'fresh', 15, 15, 15], ['OIL', 'missing', null, 15, null]]]);
  stored = C - 16;
  assert.deepStrictEqual((await at())[1], [['GOLD', 'stale', 16, 15, 15], ['OIL', 'missing', null, 15, null]]);
  // The admin lowered GOLD's bound to 10: the line follows it
  stored = C - 11;
  liq = 10;
  assert.deepStrictEqual((await at())[1], [['GOLD', 'stale', 11, 10, 10], ['OIL', 'missing', null, 15, null]]);
  // No market read: the configured line
  liq = null;
  assert.deepStrictEqual((await at())[1], [['GOLD', 'fresh', 11, 15, null], ['OIL', 'missing', null, 15, null]]);
  // No Clock sysvar in the read: wall time
  withClock = false;
  assert.deepStrictEqual(await at(), [false, [['GOLD', 'fresh', 12, 15, null], ['OIL', 'missing', null, 15, null]]]);
  assert.strictEqual(calls, 5);
  // Without a mint no market is read: the feeds and the clock only
  const plain = loadMonitorConfig(['GOLD'], env);
  const plainRpc = {
    getMultipleAccountsInfo: async (keys: PublicKey[]) => {
      assert.deepStrictEqual(keys.map((k) => k.toBase58()), [gold.account.toBase58(), SYSVAR_CLOCK_PUBKEY.toBase58()]);
      return [priceAccount(C - 16), { owner: SYSVAR_CLOCK_PUBKEY, data: Buffer.from(clockData(C)) }];
    },
  };
  const s = await scan(plain, { read: <R>(f: (c: never) => Promise<R>) => f(plainRpc as never) }, wall);
  assert.deepStrictEqual(s.readings.map((r) => [r.verdict.state, r.verdict.ageSecs, r.maxAgeSecs]), [['stale', 16, 15]]);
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

// --- liquidation freshness (D57 (2)) ---

test("heartbeat + push latency + the keeper's guard stays within liq_max_age_secs (15 s by default)", () => {
  assert.strictEqual(DEFAULT_POLICY.pushLatencySecs, 3);
  assert.strictEqual(KEEPER_LIQ_AGE_GUARD_SECS, 2);
  checkPolicy(DEFAULT_POLICY, 15);
  // 5 + 3 + 2 = 10: a market may lower the bound to 10 s, not 9
  checkPolicy(P, 10);
  assert.throws(
    () => checkPolicy(P, 9, 'the GOLD market'),
    /heartbeat 5 s \+ push latency 3 s \+ the keeper's 2 s landing guard: must stay within the GOLD market's liq_max_age_secs \(9 s\)/
  );
  // The heartbeat's maximum, 10 s, leaves up to 3 s of latency within 15 s.
  // 10 + 4.9 passed the check without the guard, yet left the keeper idle
  // once the price was 13 s old, until the next push landed at 14.9 s
  checkPolicy({ ...P, heartbeatSecs: 10, pushLatencySecs: 3 }, 15);
  assert.throws(() => checkPolicy({ ...P, heartbeatSecs: 10, pushLatencySecs: 3.1 }, 15), /landing guard/);
  assert.throws(() => checkPolicy({ ...P, heartbeatSecs: 10, pushLatencySecs: 4.9 }, 15), /landing guard/);
  assert.throws(() => checkPolicy({ ...P, pushLatencySecs: -1 }), /push latency/);
  assert.throws(() => checkPolicy({ ...P, pushLatencySecs: 31 }), /push latency/);
  // Every policy the check accepts leaves the keeper a pass at the oldest
  // age a heartbeat push lands at, heartbeat + latency
  // (liquidator.rs liq_price_usable: age + LIQ_AGE_GUARD_SECS <= max_age),
  // and every one it refuses does not
  const keeperUsable = (age: number, maxAge: number) => age + KEEPER_LIQ_AGE_GUARD_SECS <= maxAge;
  for (let heartbeatSecs = 1; heartbeatSecs <= 10; heartbeatSecs++) {
    for (let pushLatencySecs = 0; pushLatencySecs <= 6; pushLatencySecs += 0.5) {
      for (let liq = 1; liq <= 60; liq++) {
        let accepted = true;
        try {
          checkPolicy({ ...P, heartbeatSecs, pushLatencySecs }, liq);
        } catch {
          accepted = false;
        }
        assert.strictEqual(accepted, keeperUsable(heartbeatSecs + pushLatencySecs, liq), `heartbeat ${heartbeatSecs}, latency ${pushLatencySecs}, bound ${liq}`);
      }
    }
  }
  // Configuration: always against the default bound (exit 2), with or
  // without the markets; a market's own bound is only ever an alarm
  const env = { PYTH_PROGRAMS: 'pro', PYTH_API_KEY: 'k' };
  assert.strictEqual(loadConfig([], env).markets, null);
  assert.strictEqual(loadConfig([], env).policy.pushLatencySecs, 3);
  for (const extra of [{}, { PERPS_COLLATERAL_MINT: MINT.toBase58() }]) {
    assert.throws(() => loadConfig([], { ...env, ...extra, HEARTBEAT_SECS: '10', PUSH_LATENCY_SECS: '4' }), /a market at the default's liq_max_age_secs \(15 s\)/);
    assert.strictEqual(loadConfig([], { ...env, ...extra, HEARTBEAT_SECS: '10', PUSH_LATENCY_SECS: '3' }).policy.heartbeatSecs, 10);
  }
  const withMarkets = loadConfig([], { ...env, PERPS_COLLATERAL_MINT: MINT.toBase58() });
  assert.ok(withMarkets.markets!.mint.equals(MINT) && withMarkets.markets!.program.equals(PERPS_CORE_PROGRAM_ID));
  assert.throws(() => loadConfig([], { ...env, PERPS_COLLATERAL_MINT: 'replace-with-the-markets-collateral-mint' }), /PERPS_COLLATERAL_MINT is not a public key/);
});

test("the keeper's landing guard and the default bound are the keeper's and perps-core's", () => {
  const repo = path.join(__dirname, '../../..');
  const keeper = fs.readFileSync(path.join(repo, 'backend/keeper/src/liquidator.rs'), 'utf8');
  assert.match(keeper, new RegExp(`pub const LIQ_AGE_GUARD_SECS: i64 = ${KEEPER_LIQ_AGE_GUARD_SECS};`));
  // The rule checkPolicy budgets for
  assert.ok(keeper.includes('now.saturating_sub(publish_time).saturating_add(LIQ_AGE_GUARD_SECS) <= max_age as i64'));
  const market = fs.readFileSync(path.join(repo, 'programs/perps-core/src/state/market.rs'), 'utf8');
  assert.match(market, new RegExp(`pub const DEFAULT_LIQ_MAX_AGE_SECS: u32 = ${DEFAULT_LIQ_MAX_AGE_SECS};`));
});

test('age is measured with the cluster clock, read in the same call as the feeds', () => {
  // The Clock sysvar: slot, epoch_start_timestamp, epoch, leader_schedule_epoch, unix_timestamp
  const clock = new Uint8Array(40);
  const v = new DataView(clock.buffer);
  v.setBigUint64(0, 123_456n, true);
  v.setBigInt64(8, BigInt(T - 86_400), true);
  v.setBigInt64(32, BigInt(T - 1), true);
  assert.strictEqual(clockUnixTimestamp(clock), T - 1);
  assert.strictEqual(clockUnixTimestamp(clock.slice(0, 39)), null);
  // The heartbeat is due by the cluster clock: 5 s by wall time is 4 s on a clock a second behind
  const stored = q(3_623_512n, T - 5);
  assert.strictEqual(decide(stored, q(3_623_600n, T), clockUnixTimestamp(clock)!, P).push, false);
  assert.strictEqual(decide(stored, q(3_623_600n, T), T, P).push, true);
});

/** Runs `f` with the JSON log lines (src/log.ts) captured instead of printed. */
async function captureLogs<R>(f: () => Promise<R>): Promise<{ value: R; logs: Record<string, unknown>[] }> {
  const logs: Record<string, unknown>[] = [];
  const print = console.log;
  console.log = (line: unknown) => {
    try {
      logs.push(JSON.parse(String(line)));
    } catch {
      print(line);
    }
  };
  try {
    return { value: await f(), logs };
  } finally {
    console.log = print;
  }
}

/** Replaces the pusher's RPCs with `fake` (a Connection's getMultipleAccountsInfo). */
function fakeRpcs(pusher: Pusher, fake: { getMultipleAccountsInfo: (keys: PublicKey[]) => Promise<unknown[]> }): void {
  (pusher as unknown as { rpcs: { read: (f: (c: unknown) => Promise<unknown>) => Promise<unknown> } }).rpcs = { read: (f) => f(fake) };
}

test('a market whose liq_max_age_secs the policy cannot keep is an alarm at start, and the pusher keeps pushing (no exit 2)', () =>
  withMock(async (url, mock) => {
    // A pusher restarted after the admin lowered GOLD's bound to 9 s (5 + 3 + 2 = 10 > 9)
    const cfg = loadConfig(['--dry-run', '--once', 'GOLD'], { PYTH_PROGRAMS: 'pro', PYTH_API_KEY: 'good', HERMES_URLS: url, MARKET_HOURS: 'always', PERPS_COLLATERAL_MINT: MINT.toBase58() });
    const pusher = new Pusher(cfg);
    const [gold] = pusher.feeds;
    const published = mock.feeds.get(XAU)!.publishTime;
    const keys: string[][] = [];
    fakeRpcs(pusher, {
      getMultipleAccountsInfo: async (ks: PublicKey[]) => {
        keys.push(ks.map((k) => k.toBase58()));
        return ks.map((k) => {
          if (k.equals(marketAddress(MINT, 'GOLD'))) return { owner: PERPS_CORE_PROGRAM_ID, data: Buffer.from(marketBytes(false, 0n, 9)) };
          // The account holds Hermes' latest: nothing to push this pass
          if (k.equals(gold.account)) return priceAccount(published);
          if (k.equals(SYSVAR_CLOCK_PUBKEY)) return { owner: SYSVAR_CLOCK_PUBKEY, data: Buffer.from(clockData(published + 2)) };
          return null;
        });
      },
    });
    const { value: failed, logs } = await captureLogs(() => pusher.run());
    // The pass ran to the end: the markets, then the feed and the clock, then the decision
    assert.strictEqual(failed, false);
    assert.deepStrictEqual(keys, [[marketAddress(MINT, 'GOLD').toBase58()], [gold.account.toBase58(), SYSVAR_CLOCK_PUBKEY.toBase58()]]);
    assert.strictEqual(pusher.rt.get('GOLD')!.onchainAge, 2);
    assert.ok(pusher.health().tickAgeSecs !== null);
    const events = logs.map((l) => l.event);
    assert.ok(!events.includes('fatal'), JSON.stringify(logs));
    assert.deepStrictEqual(events.slice(-1), ['stop']);
    const alarm = logs.find((l) => l.event === 'liqAgeTooShort')!;
    assert.deepStrictEqual([alarm.level, alarm.commodity, alarm.liqMaxAgeSecs], ['alarm', 'GOLD', 9]);
    assert.match(String(alarm.message), /must stay within the GOLD market's liq_max_age_secs \(9 s\)/);
    assert.deepStrictEqual([pusher.rt.get('GOLD')!.liqAgeAlarmed, (pusher.health().feeds as Record<string, { liqAgeTooShort: boolean }>).GOLD.liqAgeTooShort], [true, true]);
    assert.ok(pusher.m.reg.render().includes('pusher_market_liq_age_too_short{feed="GOLD"} 1'));
  }));

test('the markets are re-read every minute: the alarm starts and ends with the bound, a market not created yet is skipped', async () => {
  const cfg = loadConfig(['--dry-run', 'GOLD', 'OIL'], { PYTH_PROGRAMS: 'pro', PERPS_COLLATERAL_MINT: MINT.toBase58() });
  const pusher = new Pusher(cfg);
  // GOLD's market at `liq` (0 = a Default-built 0, read as 15); OIL's not created yet
  let liq = 0;
  let reads = 0;
  fakeRpcs(pusher, {
    getMultipleAccountsInfo: async (keys: PublicKey[]) => {
      reads++;
      assert.ok(keys[0].equals(marketAddress(MINT, 'GOLD')) && keys[1].equals(marketAddress(MINT, 'OIL')));
      return [{ owner: PERPS_CORE_PROGRAM_ID, data: Buffer.from(marketBytes(false, 0n, liq)) }, null];
    },
  });
  const gold = () => [pusher.rt.get('GOLD')!.liqMaxAgeSecs, pusher.rt.get('GOLD')!.liqAgeAlarmed];
  const events = async (f: () => Promise<void>) => (await captureLogs(f)).logs.map((l) => [l.event, l.liqMaxAgeSecs]);
  assert.deepStrictEqual(await events(() => pusher.checkMarkets()), []);
  assert.deepStrictEqual(gold(), [15, false]);
  assert.strictEqual(pusher.rt.get('OIL')!.liqMaxAgeSecs, null);
  // Re-read at most once a minute, unless forced
  liq = 9;
  const before = reads;
  await pusher.checkMarkets();
  assert.deepStrictEqual([reads, gold()], [before, [15, false]]);
  (pusher as unknown as { lastMarketCheck: number }).lastMarketCheck = 0;
  assert.deepStrictEqual(await events(() => pusher.checkMarkets()), [['liqAgeTooShort', 9]]);
  assert.deepStrictEqual([reads, gold()], [before + 1, [9, true]]);
  assert.strictEqual((pusher.health().feeds as Record<string, { liqMaxAgeSecs: number | null }>).GOLD.liqMaxAgeSecs, 9);
  // Logged when it starts and when it ends, not every read
  assert.deepStrictEqual(await events(() => pusher.checkMarkets(true)), []);
  liq = 10;
  assert.deepStrictEqual(await events(() => pusher.checkMarkets(true)), [['liqAgeOk', 10]]);
  assert.deepStrictEqual(gold(), [10, false]);
  assert.ok(pusher.m.reg.render().includes('pusher_market_liq_age_too_short{feed="GOLD"} 0'));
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
  const t = new LagTracker({ pauseAfterSecs: 5 });
  assert.deepStrictEqual(t.observe('GOLD', 'lagging', 100), { action: 'wait', laggingSecs: 0 });
  assert.deepStrictEqual(t.observe('GOLD', 'lagging', 104.9), { action: 'wait', laggingSecs: 4.900000000000006 });
  assert.deepStrictEqual(t.observe('GOLD', 'lagging', 105), { action: 'pause', laggingSecs: 5 });
  // One reading that is not lagging, or that could not be made, restarts the count
  for (const gap of ['ok', 'unknown'] as const) {
    const u = new LagTracker({ pauseAfterSecs: 5 });
    u.observe('OIL', 'lagging', 0);
    u.observe('OIL', gap, 3);
    assert.deepStrictEqual(u.observe('OIL', 'lagging', 6), { action: 'wait', laggingSecs: 0 });
  }
  // Markets are counted apart
  t.observe('OIL', 'lagging', 105);
  assert.strictEqual(t.observe('OIL', 'lagging', 106).action, 'wait');
  t.reset('GOLD');
  assert.strictEqual(t.observe('GOLD', 'lagging', 200).action, 'wait');
  assert.strictEqual(new LagTracker({ pauseAfterSecs: 0 }).observe('X', 'lagging', 1).action, 'pause');
  checkWatchPolicy(DEFAULT_WATCH_POLICY);
  assert.deepStrictEqual(DEFAULT_WATCH_POLICY, { pauseAfterSecs: 5 });
  assert.throws(() => checkWatchPolicy({ pauseAfterSecs: 61 }), /pause delay/);
  assert.throws(() => checkWatchPolicy({ pauseAfterSecs: -1 }), /pause delay/);
});

// Field sizes of the IDL's types, to place each field
const idl = JSON.parse(fs.readFileSync(path.join(__dirname, '../../../frontend/src/idl/perps_core.json'), 'utf8'));
const size = (t: unknown): number => {
  if (t === 'pubkey') return 32;
  if (t === 'u8' || t === 'i8' || t === 'bool') return 1;
  if (t === 'u16' || t === 'i16') return 2;
  if (t === 'u32' || t === 'i32') return 4;
  if (t === 'u64' || t === 'i64') return 8;
  if (t === 'u128' || t === 'i128') return 16;
  const a = (t as { array?: [unknown, number] }).array;
  if (a) return size(a[0]) * a[1];
  const d = (t as { defined?: { name: string } }).defined;
  if (d) {
    const ty = idl.types.find((x: { name: string }) => x.name === d.name);
    // A fieldless enum is its one-byte tag; a struct is its fields
    if (ty.type.kind === 'enum') return 1;
    return ty.type.fields.reduce((n: number, f: { type: unknown }) => n + size(f.type), 0);
  }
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
  out.__end = o;
  return out;
};
test('account offsets and discriminators match the committed IDL', () => {
  const m = offsetsOf('Market');
  // Every Market field this package reads, at the IDL's offset
  assert.deepStrictEqual(MARKET_OFFSETS, Object.fromEntries(Object.keys(MARKET_OFFSETS).map((k) => [k, m[k.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`)]])));
  assert.strictEqual(MARKET_MIN_LEN, m.__end);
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
function marketBytes(paused: boolean, settlement = 0n, liqMaxAgeSecs = 15): Uint8Array {
  // Market::LEN
  const d = new Uint8Array(524);
  d.set(MARKET_DISCRIMINATOR, 0);
  d.set(MINT.toBytes(), MARKET_OFFSETS.collateralMint);
  d.set(FEED.toBytes(), MARKET_OFFSETS.pythPriceFeed);
  d.set(Buffer.from('GOLD'), MARKET_OFFSETS.commodity);
  d[MARKET_OFFSETS.isPaused] = paused ? 1 : 0;
  new DataView(d.buffer).setBigUint64(MARKET_OFFSETS.settlementPrice, settlement, true);
  d.set(Buffer.from(XAU, 'hex'), MARKET_OFFSETS.pythFeedId);
  d.set(RECEIVER.toBytes(), MARKET_OFFSETS.oracleProgram);
  new DataView(d.buffer).setUint32(MARKET_OFFSETS.liqMaxAgeSecs, liqMaxAgeSecs, true);
  return d;
}

/** The Clock sysvar's data with `unixTimestamp` (slot, epoch_start_timestamp, epoch, leader_schedule_epoch, unix_timestamp). */
function clockData(unixTimestamp: number): Uint8Array {
  const d = new Uint8Array(40);
  new DataView(d.buffer).setBigInt64(32, BigInt(unixTimestamp), true);
  return d;
}

/** GOLD's pinned account (owner the pro Receiver), published at `publishTime`. */
function priceAccount(publishTime: number) {
  return {
    owner: RECEIVER,
    data: writePriceUpdateV2({
      writeAuthority: FEED.toBytes(), feedId: Buffer.from(XAU, 'hex'), price: 4_200_500n, conf: 263n, exponent: -3,
      publishTime: BigInt(publishTime), prevPublishTime: BigInt(publishTime - 1), emaPrice: 4_200_500n, emaConf: 0n, postedSlot: 1n,
    }),
  };
}

test('decodes the market and config fields, and refuses other accounts', () => {
  const v = decodeMarket(marketBytes(false));
  assert.strictEqual(v.commodity, 'GOLD');
  assert.ok(v.pythPriceFeed.equals(FEED) && v.oracleProgram.equals(RECEIVER) && v.collateralMint.equals(MINT));
  assert.strictEqual(Buffer.from(v.pythFeedId).toString('hex'), XAU);
  assert.deepStrictEqual([v.isPaused, v.settled], [false, false]);
  assert.deepStrictEqual([decodeMarket(marketBytes(true)).isPaused, decodeMarket(marketBytes(false, 3_600_000_000n)).settled], [true, true]);
  // liq_max_age_secs, 0 read as the default (Market::liq_max_age())
  assert.deepStrictEqual([v.liqMaxAgeSecs, decodeMarket(marketBytes(false, 0n, 30)).liqMaxAgeSecs, decodeMarket(marketBytes(false, 0n, 0)).liqMaxAgeSecs], [15, 30, 15]);
  assert.throws(() => decodeMarket(marketBytes(false).slice(0, 450)), /not a perps-core Market/);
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

test('one reading: lagging only while the pinned price is too old for liquidations and Hermes is newer', () => {
  const m = decodeMarket(marketBytes(false));
  assert.strictEqual(m.liqMaxAgeSecs, 15);
  const account = (price: bigint, publishTime: number, feedId = XAU) => ({
    owner: RECEIVER,
    data: writePriceUpdateV2({
      writeAuthority: FEED.toBytes(), feedId: Buffer.from(feedId, 'hex'), price, conf: 263n, exponent: -3,
      publishTime: BigInt(publishTime), prevPublishTime: BigInt(publishTime - 1), emaPrice: price, emaConf: 0n, postedSlot: 1n,
    }),
  });
  // 16 s old by the cluster clock, Hermes newer: liquidations refuse it (15 s)
  const stale = observe(m, account(3_623_512n, T), q(3_623_600n, T + 16), T + 16);
  assert.deepStrictEqual([stale.obs, stale.ageSecs, stale.bps], ['lagging', 16, 1]);
  // 15 s old is still accepted by liquidate: no pause, however far the price moved (no edge on fills, D57)
  assert.strictEqual(observe(m, account(3_623_512n, T), q(4_000_000n, T + 15), T + 15).obs, 'ok');
  // Old but Hermes has nothing newer: the market is closed or Pythnet halted
  assert.strictEqual(observe(m, account(3_623_512n, T), q(4_000_000n, T), T + 3_600).obs, 'ok');
  // A market's own bound: 10 s
  const m10 = decodeMarket(marketBytes(false, 0n, 10));
  assert.strictEqual(observe(m10, account(3_623_512n, T), q(3_623_512n, T + 1), T + 11).obs, 'lagging');
  assert.strictEqual(observe(m10, account(3_623_512n, T), q(3_623_512n, T + 1), T + 10).obs, 'ok');
  assert.deepStrictEqual(observe(m, account(3_623_512n, T), undefined, T), { obs: 'unknown', why: 'no Hermes price' });
  assert.strictEqual(observe(m, null, q(1n, T), T).why, 'pinned feed account missing');
  assert.match(observe(m, { ...account(3_623_512n, T), owner: MINT }, q(1n, T + 1), T + 30).why!, /owned by/);
  assert.match(observe(m, account(3_623_512n, T, 'ab'.repeat(32)), q(1n, T + 1), T + 30).why!, /another feed id/);
});

test('watcher configuration: mint, key and API key required', () => {
  const env = { PERPS_COLLATERAL_MINT: MINT.toBase58(), PYTH_API_KEY: 'k', GUARDIAN_KEYPAIR: '/g.json' };
  assert.throws(() => loadWatchConfig([], { ...env, PERPS_COLLATERAL_MINT: '' }), /PERPS_COLLATERAL_MINT/);
  assert.throws(() => loadWatchConfig([], { ...env, PYTH_API_KEY: '' }), /PYTH_API_KEY/);
  assert.throws(() => loadWatchConfig([], { ...env, GUARDIAN_KEYPAIR: '' }), /GUARDIAN_KEYPAIR/);
  assert.ok(loadWatchConfig(['--dry-run'], { ...env, GUARDIAN_KEYPAIR: '' }).dryRun);
  assert.throws(() => loadWatchConfig(['PLATINUM'], env), /Unknown commodity/);
  assert.throws(() => loadWatchConfig([], { ...env, PAUSE_AFTER_SECS: '90' }), /pause delay/);
  const c = loadWatchConfig(['GOLD'], { ...env, RPC_URLS: 'http://a,http://b' });
  assert.deepStrictEqual([c.commodities, c.policy, c.rpcUrls, c.ignored], [['GOLD'], { pauseAfterSecs: 5 }, ['http://a', 'http://b'], []]);
  // LAG_BPS no longer triggers anything: reported at start, not an exit
  assert.deepStrictEqual(loadWatchConfig(['GOLD'], { ...env, LAG_BPS: '25' }).ignored, ['LAG_BPS']);
});

// --- step 0 of the delayed orders: the order window and the timing tools (D57) ---

const XAU_UPDATE = () => JSON.parse(fs.readFileSync(path.join(__dirname, '../e2e/hermes-xau-update.json'), 'utf8')).binary.data[0] as string;

test('order window: prev = t*, publish = t*, publish = t* + W, and one second either side of each', () => {
  const W = DEFAULT_PUBLISH_WINDOW_SECS;
  const S = T + 100;
  const ok = { ok: true };
  const no = (reason: string) => ({ ok: false, reason });
  // prev: t* - 1 passes; t* and t* + 1 do not (an earlier update already covered t*)
  assert.deepStrictEqual(inOrderWindow(S - 1, S, S, W), ok);
  assert.deepStrictEqual(inOrderWindow(S, S + 1, S, W), no('NotFirst'));
  assert.deepStrictEqual(inOrderWindow(S + 1, S + 2, S, W), no('NotFirst'));
  // publish: t* - 1 is before the target; t* and t* + 1 pass
  assert.deepStrictEqual(inOrderWindow(S - 2, S - 1, S, W), no('BeforeTarget'));
  assert.deepStrictEqual(inOrderWindow(S - 2, S, S, W), ok);
  assert.deepStrictEqual(inOrderWindow(S - 2, S + 1, S, W), ok);
  // publish: t* + W - 1 and t* + W pass; t* + W + 1 is too late
  assert.deepStrictEqual(inOrderWindow(S - 5, S + W - 1, S, W), ok);
  assert.deepStrictEqual(inOrderWindow(S - 5, S + W, S, W), ok);
  assert.deepStrictEqual(inOrderWindow(S - 5, S + W + 1, S, W), no('PastWindow'));
  // Failing two checks reports the first, in the order BeforeTarget, NotFirst, PastWindow
  assert.deepStrictEqual(inOrderWindow(S, S + W + 1, S, W), no('NotFirst'));
  assert.throws(() => inOrderWindow(S - 1, S + 0.5, S, W), RangeError);
  // The real XAU update (publish 1795808657, prev 1795808656, read from the signed bytes) qualifies for exactly one t*
  const [x] = signedUpdates(XAU_UPDATE());
  assert.deepStrictEqual([x.publishTime, x.prevPublishTime, x.proofOk], [1_795_808_657, 1_795_808_656, true]);
  const passes: number[] = [];
  for (let t = x.publishTime - 60; t <= x.publishTime + 60; t++) if (inOrderWindow(x.prevPublishTime, x.publishTime, t, W).ok) passes.push(t);
  assert.deepStrictEqual(passes, [x.publishTime]);
  // Disjoint deadlines: execute before t* + W + 15, cancel from it
  assert.strictEqual(EXEC_GRACE_SECS, 15);
  assert.strictEqual(execDeadline(S, W), S + 45);
  assert.deepStrictEqual([executable(S + 44, execDeadline(S, W)), executable(S + 45, execDeadline(S, W))], [true, false]);
});

test('target time: t* = max(t_c + lead, p_c) + min_delay with the clock ahead of, equal to and behind the feed', () => {
  const d = DEFAULT_MIN_DELAY_SECS;
  assert.strictEqual(d, 3);
  // Clock ahead of the pinned feed (the usual case): t_c sets t*
  assert.deepStrictEqual(targetTime(T, T - 5, d), { ok: true, tStar: T + 3 });
  assert.deepStrictEqual(targetTime(T, T, d), { ok: true, tStar: T + 3 });
  // Clock behind the feed by up to min_delay: p_c sets t*
  assert.deepStrictEqual(targetTime(T, T + 2, d), { ok: true, tStar: T + 5 });
  assert.deepStrictEqual(targetTime(T, T + 3, d), { ok: true, tStar: T + 6 });
  // Behind by more: refused
  assert.deepStrictEqual(targetTime(T, T + 4, d), { ok: false, reason: 'ClockBehindFeed', aheadSecs: 4 });
  assert.deepStrictEqual([clockBehindFeed(T, T + 3, d), clockBehindFeed(T, T + 4, d)], [false, true]);
  // (t_c, p_c) as in Rust: a stale feed behind the clock is never refused
  assert.deepStrictEqual([clockBehindFeed(T, T - 10, d), clockBehindFeed(1_000, 1_004, d), clockBehindFeed(1_000, 990, d)], [false, true, false]);
  // The lead estimate (0 for now, D57 (3)) corrects the clock term only, as
  // Market::order_target_time (market.rs target_time_anchors_on_the_later_of_clock_and_feed)
  assert.deepStrictEqual(targetTime(T, T - 5, d, 2), { ok: true, tStar: T + 5 });
  assert.deepStrictEqual(targetTime(1_000, 1_002, d, 4), { ok: true, tStar: 1_007 });
  // and moves the refusal with it (market.rs clock_behind_feed_refuses_past_the_delay).
  // order_target_time(1_000, 1_010, 4) is 1_013, but commit refuses that pair first
  assert.deepStrictEqual(targetTime(1_000, 1_010, d, 4), { ok: false, reason: 'ClockBehindFeed', aheadSecs: 10 });
  assert.deepStrictEqual([clockBehindFeed(1_000, 1_007, d, 4), clockBehindFeed(1_000, 1_008, d, 4)], [false, true]);
  assert.deepStrictEqual(targetTime(1_000, 1_007, d, 4), { ok: true, tStar: 1_010 });
  assert.deepStrictEqual(targetTime(1_000, 1_008, d, 4), { ok: false, reason: 'ClockBehindFeed', aheadSecs: 8 });
});

// An update row as the capture writes it
const urow = (feed: string, publishTime: number, prevPublishTime: number, slot: number): UpdateRow => ({
  kind: 'update', feed, source: 'stream', endpoint: 'http://h', recvMs: publishTime * 1000 + 800, date: null, publishTime, prevPublishTime,
  price: '1', conf: '1', expo: -3, slot, proofOk: true, hermesPrevPublishTime: null, proofAvailableTime: publishTime + 1, msg: `${feed}:${publishTime}:${prevPublishTime}:${slot}`,
});

test('capture analyser: updates per second, the prev chain, gaps, and which updates the rule accepts', () => {
  // Feed A: second 102 has three updates, the later two with prev = publish (refused);
  // the update of 104 was not recorded; Pythnet then paused 35 s (past the 30 s window)
  const A = 'aa'.repeat(32);
  const a = [urow(A, 100, 99, 1), urow(A, 101, 100, 2), urow(A, 102, 101, 3), urow(A, 102, 102, 4), urow(A, 102, 102, 5), urow(A, 103, 102, 6), urow(A, 105, 104, 8), urow(A, 140, 105, 9), urow(A, 141, 140, 10)];
  // Feed B: second 201 has two updates both carrying the previous second, so both qualify for t* = 201
  const B = 'bb'.repeat(32);
  const b = [urow(B, 200, 199, 1), urow(B, 201, 200, 2), urow(B, 201, 200, 3), urow(B, 202, 201, 4)];
  const probeRow = (t: number, u?: UpdateRow, status = 200): CaptureRow => ({
    kind: 'probe', feed: A, target: t, why: 'test', recvMs: 0, date: null, status,
    ...(u ? { publishTime: u.publishTime, prevPublishTime: u.prevPublishTime, slot: u.slot, msg: u.msg } : { error: 'HTTP 404' }),
  });
  const rows: CaptureRow[] = [
    ...a, a[1], ...b, { kind: 'reconnect', feed: A, recvMs: 0, why: 'test' },
    probeRow(102, a[2]), probeRow(102, a[3]), probeRow(104, undefined, 404), probeRow(106, a[7]), probeRow(104, a[5]),
  ];
  const { feeds, probes } = analyse(rows, 30);
  const fa = feeds.find((f) => f.feed === A)!;
  assert.deepStrictEqual([fa.updates, fa.repeats, fa.badProof, fa.seconds, fa.span], [9, 1, 0, 7, { from: 100, to: 141 }]);
  assert.deepStrictEqual(fa.perSecond, [[1, 6], [3, 1]]);
  assert.deepStrictEqual(fa.sameSecond, { later: 2, prevEqualsPublish: 2, prevEarlier: 0, prevLater: 0 });
  assert.deepStrictEqual(fa.chain, { compared: 8, equal: 7, missed: 1, earlier: 0, examples: [{ publishTime: 105, prevPublishTime: 104, before: 103 }] });
  assert.deepStrictEqual(fa.gaps, { hist: [[1, 6], [35, 1]], largest: [{ prev: 105, publish: 140, secs: 35 }] });
  // t* in (100, 141]: 104 had an update we missed; 106-109 have none within 30 s (the gap); every other t* exactly one
  assert.deepStrictEqual(fa.window, { windowSecs: 30, targets: 41, one: 36, pastWindow: 4, missed: 1, several: 0, severalExamples: [] });
  assert.deepStrictEqual([fa.latencyMs.p50, fa.latencyMs.max, fa.proofAvailableSecs.max, fa.dateSkewSecs.n], [800, 800, 1, 0]);
  const fb = feeds.find((f) => f.feed === B)!;
  assert.deepStrictEqual(fb.sameSecond, { later: 1, prevEqualsPublish: 0, prevEarlier: 1, prevLater: 0 });
  assert.deepStrictEqual([fb.chain.equal, fb.chain.earlier], [2, 1]);
  assert.deepStrictEqual(fb.window, {
    windowSecs: 30, targets: 2, one: 1, pastWindow: 0, missed: 0, several: 1,
    severalExamples: [{ tStar: 201, updates: [{ publishTime: 201, prevPublishTime: 200, slot: 2 }, { publishTime: 201, prevPublishTime: 200, slot: 3 }] }],
  });
  // Probes judged against the capture
  assert.deepStrictEqual(
    probes.map((p) => [p.target, p.status, p.relation, p.window, p.match]),
    [
      [102, 200, 'atOrAfter', 'ok', 'qualifying'],
      [102, 200, 'atOrAfter', 'NotFirst', 'otherRecorded'],
      [104, 404, undefined, undefined, undefined],
      [106, 200, 'atOrAfter', 'PastWindow', 'otherRecorded'],
      [104, 200, 'before', 'BeforeTarget', 'otherRecorded'],
    ]
  );
  // What to probe: fixed ages, plus recorded seconds the capture can check
  assert.deepStrictEqual(
    probeTargets(rows, A, 1_000, [5, 60]).sort((x, y) => x.target - y.target),
    [
      { target: 101, why: 'a recorded second' },
      { target: 102, why: 'a second with several updates' },
      { target: 106, why: 'just after the largest gap' },
      { target: 141, why: 'last recorded second' },
      { target: 142, why: 'after the last recorded' },
      { target: 940, why: 'age 60s' },
      { target: 995, why: 'age 5s' },
    ]
  );
  // Command line: feeds by commodity, SOL or hex; the defaults
  const args = parseCaptureArgs(['--mode', 'poll', 'GOLD', 'SOL', `0x${A.toUpperCase()}`]);
  assert.deepStrictEqual([args.mode, args.pollMs, args.windowSecs, args.allowUnordered, args.feeds], ['poll', 500, 30, true, [XAU, feedIdOf('SOL'), A]]);
  assert.strictEqual(parseCaptureArgs([]).feeds.length, 5);
  assert.throws(() => parseCaptureArgs(['--mode', 'ws']), /stream or poll/);
  assert.throws(() => parseCaptureArgs(['PLATINUM']), /not a commodity/);
});

/** Polls `f` until it holds (5 s at most). */
async function until(f: () => boolean): Promise<void> {
  const end = Date.now() + 5_000;
  while (!f()) {
    if (Date.now() > end) throw new Error('timed out');
    await new Promise((r) => setTimeout(r, 20));
  }
}

test('capture: polls and streams the mock Hermes, times from the signed bytes; probes by timestamp', () =>
  withMock(async (url, mock) => {
    const pool = new HermesPool([url], 'good');
    let next = mock.feeds.get(XAU)!.publishTime;
    for (const mode of ['poll', 'stream'] as const) {
      const rows: CaptureRow[] = [];
      const updates = () => rows.filter((r): r is UpdateRow => r.kind === 'update');
      const ac = new AbortController();
      const run = capture({ pool, feeds: [XAU], mode, pollMs: 50, allowUnordered: true, benchmarksOnly: false, keepBinary: mode === 'poll', signal: ac.signal, write: (r) => rows.push(r) });
      // A poll sees the current update at once; a stream only what is published after it opens
      await until(() => (mode === 'poll' ? updates().length === 1 : mock.streamClients === 1));
      const first = updates().length;
      for (const k of [1, 2, 3]) {
        next += k;
        mock.set([{ id: XAU, price: 4200 + k, publishTime: next }]);
        await until(() => updates().some((u) => u.publishTime === next));
      }
      ac.abort();
      await run;
      const got = updates().slice(first);
      assert.deepStrictEqual(got.map((u) => [u.source, u.price, u.expo, u.proofOk]), [1, 2, 3].map((k) => [mode, String(4_200_000 + k * 1000), -3, true]));
      for (let i = 1; i < got.length; i++) {
        assert.strictEqual(got[i].prevPublishTime, got[i - 1].publishTime);
        assert.ok(got[i].slot > got[i - 1].slot);
      }
      // The mock's unsigned metadata agrees with the signed message
      assert.ok(got.every((u) => u.hermesPrevPublishTime === u.prevPublishTime && u.date !== null));
      assert.strictEqual(got.every((u) => typeof u.binary === 'string'), mode === 'poll');
      const s = analyse(rows).feeds[0];
      assert.deepStrictEqual([s.chain.equal, s.chain.compared, s.perSecond], [updates().length - 1, updates().length - 1, [[1, updates().length]]]);
      await until(() => mock.streamClients === 0);
    }
    // The mock answers /{t} with the newest update at or before t; before its history, 404
    const p = await probe(pool, XAU, next - 1, 'test');
    assert.deepStrictEqual([p.status, p.publishTime], [200, next - 3]);
    const gone = await probe(pool, XAU, next - 3_600, 'test');
    assert.deepStrictEqual([gone.status, gone.publishTime], [404, undefined]);
    await assert.rejects(probe(new HermesPool([url], 'bad'), XAU, next, 'test'), HermesAuthError);
  }));

test('capture: polls and probes e2e/fake-hermes.js serving the real XAU update', async () => {
  const { handler } = require('../e2e/fake-hermes.js') as { handler: (file: string, log?: (o: unknown) => void) => http.RequestListener };
  const server = http.createServer(handler(path.join(__dirname, '../e2e/hermes-xau-update.json'), () => {}));
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', () => r()));
  const url = `http://127.0.0.1:${(server.address() as { port: number }).port}`;
  try {
    const pool = new HermesPool([url], 'test-key');
    const rows: CaptureRow[] = [];
    const ac = new AbortController();
    const run = capture({ pool, feeds: [XAU], mode: 'poll', pollMs: 50, allowUnordered: true, benchmarksOnly: false, keepBinary: false, signal: ac.signal, write: (r) => rows.push(r) });
    await until(() => rows.length > 0);
    await new Promise((r) => setTimeout(r, 150)); // more polls: the same update, not recorded again
    ac.abort();
    await run;
    // The file's parsed metadata is empty: the times come from the signed message
    assert.deepStrictEqual(
      rows.map((r) => r.kind === 'update' && [r.publishTime, r.prevPublishTime, r.hermesPrevPublishTime, r.price]),
      [[1_795_808_657, 1_795_808_656, null, '3652722']]
    );
    const P = 1_795_808_657;
    for (const [t, why] of [[P, 'its second'], [P + 1, 'after it'], [P - 1, 'before it']] as const) rows.push(await probe(pool, XAU, t, why));
    assert.deepStrictEqual(
      analyse(rows).probes.map((p) => [p.target, p.status, p.window, p.match]),
      [[P, 200, 'ok', 'qualifying'], [P + 1, 404, undefined, undefined], [P - 1, 200, 'NotFirst', 'otherRecorded']]
    );
    await assert.rejects(probe(new HermesPool([url], 'wrong'), XAU, P, 'test'), HermesAuthError);
  } finally {
    server.close();
  }
});

test('clock lag: the update a push transaction carries, written or skipped, and the lag summary', () => {
  // A push of the real XAU update (D54's mainnet transaction 3KauDfaS…: update_price_feed, then the Receiver's post_update CPI)
  assert.deepStrictEqual([UPDATE_PRICE_FEED.discriminator.toString('hex'), POST_UPDATE.discriminator.toString('hex')], ['1c095d965699bc73', '855fcfaf0b4f762c']);
  const { updates } = A.decodeAccumulatorUpdate(Buffer.from(XAU_UPDATE(), 'base64'));
  const { message, proof } = updates[0];
  const u32 = (n: number) => {
    const b = Buffer.alloc(4);
    b.writeUInt32LE(n);
    return b;
  };
  const params = Buffer.concat([u32(message.length), message, u32(proof.length), ...proof, Buffer.from([0])]);
  const push = Buffer.concat([UPDATE_PRICE_FEED.discriminator, params, Buffer.from([0, 0]), Buffer.from(XAU, 'hex')]);
  const post = Buffer.concat([POST_UPDATE.discriminator, params]);
  const PUSH_ORACLE = 'pyt2F414BA6dPttK6RddPZUdHfapoBN24GL5wbrPCou';
  const programs = { pushOracle: PUSH_ORACLE, receiver: RECEIVER.toBase58() };
  const keys = ['payer', RECEIVER.toBase58(), 'encodedVaa', 'config', 'treasury', FEED.toBase58(), '11111111111111111111111111111111', PUSH_ORACLE];
  const tx = (inner: boolean, loaded = false): RpcTransaction => {
    // A version-1 transaction may load the feed account from a lookup table: its index is then past the static keys
    const k = loaded ? keys.filter((x) => x !== FEED.toBase58()) : keys;
    const feedIx = loaded ? k.length : 5;
    const at = (name: string) => (name === FEED.toBase58() ? feedIx : k.indexOf(name));
    return {
      slot: 474_671_983,
      blockTime: 1_795_808_658,
      transaction: {
        signatures: ['sig'],
        message: { accountKeys: k, instructions: [{ programIdIndex: at(PUSH_ORACLE), accounts: [0, 1, 2, 3, 4, feedIx, at('11111111111111111111111111111111')], data: bs58.encode(push) }] },
      },
      meta: {
        err: null,
        loadedAddresses: { writable: loaded ? [FEED.toBase58()] : [], readonly: [] },
        innerInstructions: inner ? [{ index: 0, instructions: [{ programIdIndex: 1, accounts: [0, 2, 3, 4, feedIx, at('11111111111111111111111111111111'), feedIx], data: bs58.encode(post) }] }] : [],
      },
    };
  };
  const want = { feed: XAU, publishTime: 1_795_808_657, prevPublishTime: 1_795_808_656, price: '3652722', expo: -3 };
  assert.deepStrictEqual(updateIn(tx(true), FEED.toBase58(), programs), { ...want, written: true });
  assert.deepStrictEqual(updateIn(tx(true, true), FEED.toBase58(), programs), { ...want, written: true });
  // The push oracle skipped it (not newer): no Receiver write, the instruction still carries the message
  assert.deepStrictEqual(updateIn(tx(false), FEED.toBase58(), programs), { ...want, written: false });
  assert.strictEqual(updateIn(tx(true), MINT.toBase58(), programs), null);
  assert.strictEqual(updateIn(tx(true), FEED.toBase58(), { ...programs, pushOracle: 'other', receiver: 'other' }), null);
  // Lags 1, 2, 3 and -1 (published a second after the cluster clock's time)
  const lr = (lagSecs: number, blockTime: number, written = true): LagRow => ({ ...want, written, signature: `s${lagSecs}`, slot: 1, blockTime, publishTime: blockTime - lagSecs, prevPublishTime: blockTime - lagSecs - 1, lagSecs });
  const h = Date.UTC(2026, 11, 5, 13) / 1000;
  const s = summariseLag('acct', [lr(1, h), lr(2, h + 10), lr(-1, h + 3_600, false), lr(3, h + 3_610)]);
  assert.deepStrictEqual([s.rows, s.written, s.skipped, s.span!.secs], [4, 3, 1, 3_610]);
  assert.deepStrictEqual([s.lagSecs.min, s.lagSecs.p50, s.lagSecs.max], [-1, 1, 3]);
  assert.deepStrictEqual(s.hist, [[-1, 1], [1, 1], [2, 1], [3, 1]]);
  assert.deepStrictEqual(s.clockBehind, { count: 1, maxSecs: 1, worst: [{ signature: 's-1', slot: 1, blockTime: h + 3_600, publishTime: h + 3_601, lagSecs: -1 }] });
  assert.deepStrictEqual(s.byHour, [{ hour: '2026-12-05T13', n: 2, min: 1, p50: 1, max: 2 }, { hour: '2026-12-05T14', n: 2, min: -1, p50: -1, max: 3 }]);
  assert.deepStrictEqual(s.pythnetGapSecs, [[1, 4]]);
});

// --- delayed orders: the executor, the relay, the instruction builders (src/selftest-orders.ts) ---
registerOrderTests(test);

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
