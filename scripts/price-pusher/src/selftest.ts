// The pusher's decisions and configuration, without a network:
//   npx tsx src/selftest.ts
import assert from 'assert';
import { DEFAULT_POLICY, checkPolicy, decide, deviationBps, lagging, type Quote } from './policy';
import { loadConfig } from './main';
import * as fs from 'fs';
import * as path from 'path';
import { PublicKey } from '@solana/web3.js';
import { LagTracker, checkWatchPolicy, DEFAULT_WATCH_POLICY } from './lag-watch';
import { CONFIG_DISCRIMINATOR, CONFIG_OFFSETS, MARKET_DISCRIMINATOR, MARKET_OFFSETS, PAUSE_MARKET_DISCRIMINATOR, decodeConfig, decodeMarket, marketAddress, pauseMarketIx, configAddress } from './perps';
import { loadWatchConfig, observe } from './watcher';
import { writePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';

const tests: [string, () => void][] = [];
const test = (name: string, f: () => void) => tests.push([name, f]);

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

test('a quiet price is pushed on the heartbeat, not before', () => {
  const stored = q(3_623_512n, T);
  assert.deepStrictEqual(decide(stored, q(3_623_600n, T + 9), T + 9, P), { push: false, reason: 'withinPolicy', bps: 1, ageSecs: 9 });
  assert.deepStrictEqual(decide(stored, q(3_623_600n, T + 10), T + 10, P), { push: true, reason: 'heartbeat', ageSecs: 10 });
});

test('lag alerts only while Hermes is newer and past the line', () => {
  assert.strictEqual(lagging(null, q(1n, T), P), true);
  assert.strictEqual(lagging(q(3_623_512n, T), q(3_700_000n, T), P), false);
  assert.strictEqual(lagging(q(3_623_512n, T), q(3_627_135n, T + 1), P), true);
  assert.strictEqual(lagging(q(3_623_512n, T), q(3_626_000n, T + 1), P), false);
});

test('the policy stays inside §18 #21', () => {
  checkPolicy(DEFAULT_POLICY);
  assert.throws(() => checkPolicy({ ...P, deviationBps: 11 }), /deviation/);
  assert.throws(() => checkPolicy({ ...P, deviationBps: 0 }), /deviation/);
  assert.throws(() => checkPolicy({ ...P, heartbeatSecs: 30 }), /heartbeat/);
  assert.throws(() => checkPolicy({ ...P, lagAlertBps: 5 }), /lag alert/);
});

test('configuration: program pair and API key required, commodities from the feed table', () => {
  const env = { PYTH_PROGRAMS: 'pro', PYTH_API_KEY: 'k' };
  assert.throws(() => loadConfig([], { PYTH_API_KEY: 'k' }), /PYTH_PROGRAMS/);
  assert.throws(() => loadConfig([], { PYTH_PROGRAMS: 'pro' }), /PYTH_API_KEY/);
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

let failed = 0;
for (const [name, f] of tests) {
  try {
    f();
    console.log(`ok - ${name}`);
  } catch (e) {
    failed++;
    console.log(`not ok - ${name}\n  ${(e as Error).stack}`);
  }
}
console.log(`selftest: ${tests.length - failed} passed${failed ? `, ${failed} failed` : ''}`);
process.exit(failed ? 1 : 0);
