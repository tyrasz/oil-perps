// The self-test's delayed-order part (docs/lp-pool.md D57; docs/pusher.md#executor,
// #public-relay): the layouts and instructions against the committed IDL,
// the executor's decisions on the cluster clock, the transaction plan on the
// real mainnet fixture, the update search, the relay's routes and checks,
// and fake-hermes.js' by-timestamp route. Offline; src/selftest.ts runs it.
import assert from 'assert';
import * as fs from 'fs';
import * as http from 'http';
import * as os from 'os';
import * as path from 'path';
import { Wallet } from '@coral-xyz/anchor';
import { PythSolanaReceiver } from '@pythnetwork/pyth-solana-receiver';
import { AddressLookupTableAccount, Connection, Keypair, PublicKey, TransactionMessage, VersionedTransaction, type TransactionInstruction } from '@solana/web3.js';
import { PYTH_PROGRAM_SETS } from '../../../frontend/src/config/pythFeeds';
import { parsePriceUpdateV2, writePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';
import { staticKeys } from './alt';
import {
  DRY_RUN_RPC_URL,
  EXECUTE_LP_ORDER_CU,
  EXECUTE_ORDER_CU,
  ERR_ACCOUNT_NOT_INITIALIZED,
  ERR_BEFORE_EXEC_DEADLINE,
  ERR_ORDER_NOT_READY,
  ERR_PAST_EXEC_DEADLINE,
  ERR_PRICE_OUTSIDE_ORDER_WINDOW,
  Executor,
  MISSING_READS,
  TX_LIMIT,
  buildPostAndExecute,
  computeBudget,
  dueChanges,
  executeUnits,
  loadExecutorConfig,
  planOrder,
  planPost,
  receiverSet,
  txSize,
  type OrderSnapshot,
  type PlanOptions,
} from './executor';
import { HermesPool, HermesUnavailable, type HermesUpdates } from './hermes';
import * as A from './mock/accumulator';
import { ClusterClock, OrderWatcher, pendingOrderFilters } from './orders';
import {
  APPLY_ORACLE_FEED_DISCRIMINATOR,
  APPLY_POOL_PARAMS_DISCRIMINATOR,
  CANCEL_EXPIRED_DISCRIMINATOR,
  CANCEL_EXPIRED_LP_DISCRIMINATOR,
  CANCEL_CAUSE,
  EVENT_DISCRIMINATORS,
  EXECUTE_LP_ORDER_DISCRIMINATOR,
  EXECUTE_ORDER_DISCRIMINATOR,
  INITIALIZE_USER_DISCRIMINATOR,
  LP_POOL_DISCRIMINATOR,
  LP_POOL_OFFSETS,
  LP_POSITION_DISCRIMINATOR,
  LP_POSITION_OFFSETS,
  MARKET_DISCRIMINATOR,
  MARKET_OFFSETS,
  ORDER_EVENT_LEN,
  ORDER_KIND,
  PENDING_ORDER_DISCRIMINATOR,
  PENDING_ORDER_FIELDS_END,
  PENDING_ORDER_LEN,
  PENDING_ORDER_OFFSETS,
  PERPS_CORE_PROGRAM_ID,
  POSITION_DISCRIMINATOR,
  POSITION_OFFSETS,
  USER_ACCOUNT_DISCRIMINATOR,
  USER_ACCOUNT_MIN_LEN,
  USER_ACCOUNT_OFFSETS,
  applyOracleFeedIx,
  applyPoolParamsIx,
  cancelExpiredIx,
  cancelExpiredLpIx,
  configAddress,
  decodeLpPosition,
  decodeMarket,
  decodePendingOrder,
  decodePosition,
  decodeUserAccount,
  executeLpOrderIx,
  executeOrderIx,
  initializeUserIx,
  lpPoolAddress,
  orderAddress,
  orderOutcomes,
  orderPositionAddress,
  orderWindowSecs,
  userAccountAddress,
  type OrderRef,
  type PendingOrderView,
} from './perps';
import { decodeGuardianSet, findQualifying, hermesUpdateAt, readSigned, verifySigned, type UpdateSource } from './qualify';
import { RateLimiter, Relay, cacheKey, loadRelayConfig, price6, route, type OrderRecord } from './relay';
import { inOrderWindow } from './timing';
import { AlreadyHandled, DeadlinePassed, Rpcs, programErrors, redactUrl, sendInOrder } from './rpc';

type Test = (name: string, f: () => void | Promise<void>) => void;

const ROOT = path.join(__dirname, '../../..');
const idl = JSON.parse(fs.readFileSync(path.join(ROOT, 'frontend/src/idl/perps_core.json'), 'utf8'));
const XAU = '765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2';
const RECEIVER = new PublicKey(PYTH_PROGRAM_SETS.pro.receiver);
const FEED = new PublicKey('csXV1aFF7uAfTHYWx6dDj718hnf7dUDU8v54dubib17');
const MOCK_PYTH = new PublicKey('MockPyth11111111111111111111111111111111111');
const T = 1_795_746_734;
const XAU_UPDATE = () => JSON.parse(fs.readFileSync(path.join(__dirname, '../e2e/hermes-xau-update.json'), 'utf8')).binary.data[0] as string;
/** The real update's signed times (D54's mainnet transaction). */
const P = 1_795_808_657;

// --- IDL helpers ---------------------------------------------------------------

const ty = (name: string) => idl.types.find((x: { name: string }) => x.name === name);
const size = (t: unknown): number => {
  const prim: Record<string, number> = { pubkey: 32, u8: 1, i8: 1, bool: 1, u16: 2, i16: 2, u32: 4, i32: 4, u64: 8, i64: 8, u128: 16, i128: 16 };
  if (typeof t === 'string' && t in prim) return prim[t];
  const a = (t as { array?: [unknown, number] }).array;
  if (a) return size(a[0]) * a[1];
  const d = (t as { defined?: { name: string } }).defined;
  if (d) {
    const x = ty(d.name);
    return x.type.kind === 'enum' ? 1 : x.type.fields.reduce((n: number, f: { type: unknown }) => n + size(f.type), 0);
  }
  throw new Error(`no size for ${JSON.stringify(t)}`);
};
const offsetsOf = (name: string): Record<string, number> => {
  let o = 8;
  const out: Record<string, number> = {};
  for (const f of ty(name).type.fields) {
    out[f.name] = o;
    o += size(f.type);
  }
  out.__end = o;
  return out;
};
const snake = (k: string) => k.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`);
const disc = (list: { name: string; discriminator: number[] }[], n: string) => list.find((x) => x.name === n)!.discriminator;
const ixOf = (n: string) => idl.instructions.find((x: { name: string }) => x.name === n);

/** An instruction's accounts against the IDL's: names in order, signer and writable flags; absent optionals are the program id. */
function matchesIdl(ix: TransactionInstruction, name: string, discriminator: Uint8Array, absent: string[] = []): void {
  const spec = ixOf(name);
  assert.ok(spec, name);
  assert.deepStrictEqual(Array.from(discriminator), spec.discriminator, `${name} discriminator`);
  assert.deepStrictEqual(Array.from(ix.data), spec.discriminator, `${name}: no arguments`);
  assert.deepStrictEqual(spec.args, [], `${name} args`);
  assert.strictEqual(ix.keys.length, spec.accounts.length, `${name}: ${spec.accounts.map((a: { name: string }) => a.name).join(', ')}`);
  spec.accounts.forEach((a: { name: string; signer?: boolean; writable?: boolean; optional?: boolean }, i: number) => {
    const k = ix.keys[i];
    if (absent.includes(a.name)) {
      assert.ok(a.optional, `${name}.${a.name} is optional`);
      assert.ok(k.pubkey.equals(ix.programId) && !k.isWritable && !k.isSigner, `${name}.${a.name}: absent is the program id`);
      return;
    }
    assert.strictEqual(k.isSigner, !!a.signer, `${name}.${a.name} signer`);
    assert.strictEqual(k.isWritable, !!a.writable, `${name}.${a.name} writable`);
  });
}

// --- Fixtures ----------------------------------------------------------------------

const OWNER = new PublicKey('11111111111111111111111111111112');
const MKT = new PublicKey('6Chy7k9ArMFQamqogr5jsYVoRTbnP9TaCxvDqRV6ntD9');
const POS = orderPositionAddress(OWNER, MKT, 1n);

function order(over: Partial<PendingOrderView> = {}): PendingOrderView {
  return {
    owner: OWNER, market: MKT, kind: ORDER_KIND.open, side: 0, bump: 254, leverage: 5_000, nonce: 1n, size: 10_000_000n, position: POS,
    acceptablePrice: 4_300_000_000n, maxCollateral: 9_000_000_000n, reserved: 9_100_000_000n, keeperFee: 100_000n, feedId: Buffer.from(XAU, 'hex'), oracleProgram: RECEIVER,
    anchorPublishTime: T - 2, committedAt: T, targetTime: T + 3, execDeadline: T + 3 + 30 + 15, referrer: PublicKey.default, referralDiscountBps: 0, referralRewardBps: 0,
    openFeeBps: 5, minSharesOut: 0n, skewScale: 0n, maxImpactBps: 0, ddFreezeBps: 0, npsPeak: 0n, npsPeakAt: 0, ...over,
  };
}

/** A Market account (Market::LEN 524) with the fields the executor reads. */
function marketData(o: { settled?: boolean; paused?: boolean; pausedAt?: number; oracle?: PublicKey; pendingOracleAt?: number; pendingFeed?: PublicKey } = {}): Uint8Array {
  const d = new Uint8Array(524);
  const v = new DataView(d.buffer);
  d.set(MARKET_DISCRIMINATOR, 0);
  d.set(FEED.toBytes(), MARKET_OFFSETS.pythPriceFeed);
  d.set(Buffer.from('GOLD'), MARKET_OFFSETS.commodity);
  d[MARKET_OFFSETS.isPaused] = o.paused ? 1 : 0;
  v.setBigUint64(MARKET_OFFSETS.settlementPrice, o.settled ? 4_000_000_000n : 0n, true);
  d.set(Buffer.from(XAU, 'hex'), MARKET_OFFSETS.pythFeedId);
  d.set((o.oracle ?? RECEIVER).toBytes(), MARKET_OFFSETS.oracleProgram);
  d.set((o.pendingFeed ?? PublicKey.default).toBytes(), MARKET_OFFSETS.pendingPriceFeed);
  v.setBigInt64(MARKET_OFFSETS.pendingOracleAt, BigInt(o.pendingOracleAt ?? 0), true);
  v.setUint32(MARKET_OFFSETS.minDelaySecs, 3, true);
  v.setUint32(MARKET_OFFSETS.publishWindowSecs, 30, true);
  v.setBigUint64(MARKET_OFFSETS.keeperFee, 100_000n, true);
  v.setUint32(MARKET_OFFSETS.liqMaxAgeSecs, 15, true);
  v.setBigInt64(MARKET_OFFSETS.pausedAt, BigInt(o.pausedAt ?? 0), true);
  return d;
}

const pinnedAt = (prev: number, publish: number, owner = RECEIVER) => ({
  owner,
  data: writePriceUpdateV2({
    writeAuthority: FEED.toBytes(), feedId: Buffer.from(XAU, 'hex'), price: 4_200_500n, conf: 263n, exponent: -3,
    publishTime: BigInt(publish), prevPublishTime: BigInt(prev), emaPrice: 4_200_500n, emaConf: 0n, postedSlot: 1n,
  }),
});

function positionData(status: number, closeOrderNonce: bigint): Uint8Array {
  const d = new Uint8Array(168);
  d.set(POSITION_DISCRIMINATOR, 0);
  d.set(OWNER.toBytes(), POSITION_OFFSETS.owner);
  d.set(MKT.toBytes(), POSITION_OFFSETS.market);
  d[POSITION_OFFSETS.status] = status;
  new DataView(d.buffer).setBigUint64(POSITION_OFFSETS.closeOrderNonce, closeOrderNonce, true);
  return d;
}

function lpPositionData(pendingShares: bigint, claimNonce: bigint): Uint8Array {
  const d = new Uint8Array(166);
  d.set(LP_POSITION_DISCRIMINATOR, 0);
  const v = new DataView(d.buffer);
  v.setBigUint64(LP_POSITION_OFFSETS.pendingShares, pendingShares, true);
  v.setBigUint64(LP_POSITION_OFFSETS.claimNonce, claimNonce, true);
  return d;
}

/** A Connection that answers what Pyth's SDK asks while building, offline. */
class StubConnection extends Connection {
  async getMinimumBalanceForRentExemption(): Promise<number> {
    return 3_000_000;
  }
}

/** Single-feed accumulator updates signed by local guardians, one per (publish, prev). */
function localUpdates(times: [number, number][]): Map<number, string> {
  const signers = [0, 1, 2].map((index) => ({ index, secret: Buffer.alloc(32, index + 1) }));
  const out = new Map<number, string>();
  times.forEach(([publish, prev], i) => {
    const msg = { feedId: Buffer.from(XAU, 'hex'), price: 4_200_000n + BigInt(i), conf: 100n, exponent: -3, publishTime: publish, prevPublishTime: prev, emaPrice: 1n, emaConf: 1n };
    const { vaa, updates } = A.buildSlot([msg], BigInt(1_000 + i), 1, signers, BigInt(i + 1), 4);
    out.set(publish, A.encodeAccumulatorUpdate(vaa, updates).toString('base64'));
  });
  return out;
}

/** An update source answering /{t} from `route` (a function of t), 404 (HermesUnavailable 404) where it returns null. */
function source(byPublish: Map<number, string>, pick: (t: number | 'latest', publishes: number[]) => number | null): UpdateSource & { calls: (number | 'latest')[] } {
  const calls: (number | 'latest')[] = [];
  const publishes = [...byPublish.keys()].sort((a, b) => a - b);
  return {
    calls,
    async updates(_ids: string[], at: number | 'latest'): Promise<HermesUpdates> {
      calls.push(at);
      const p = pick(at, publishes);
      if (p === null) throw new HermesUnavailable('404', 404);
      return { endpoint: 'fake', date: null, binary: [byPublish.get(p)!], parsed: [] };
    },
  };
}
const firstAtOrAfter = (t: number | 'latest', ps: number[]) => (t === 'latest' ? ps[ps.length - 1] : ps.find((p) => p >= t) ?? null);
const atOrBefore = (t: number | 'latest', ps: number[]) => (t === 'latest' ? ps[ps.length - 1] : [...ps].reverse().find((p) => p <= t) ?? null);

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

const waitMs = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** The executor's private state the tests look at. */
type ExecutorInside = { tasks: Map<string, unknown>; resolved: Set<string>; onOrder: (s: { address: PublicKey; order: PendingOrderView }, via: string) => void };
const inside = (e: Executor) => e as unknown as ExecutorInside;

/** An executor that signs (with a throwaway key), on stub RPCs, retrying every 20 ms. */
function stubExecutor(env: Record<string, string> = {}, hermes: UpdateSource = { updates: async () => { throw new HermesUnavailable('404', 404); } }) {
  const payer = Keypair.generate();
  const cfg = loadExecutorConfig([], { EXECUTOR_KEYPAIR: '/unused.json', RPC_URLS: 'http://127.0.0.1:1', PRIORITY_FEE: '0', RETRY_MS: '20', CREATE_FEE_ACCOUNTS: '0', METRICS_PORT: '0', ...env });
  return new Executor(cfg, { hermes, payer });
}

/** Stops `e` and waits for its order tasks to end. */
async function stopAll(e: Executor): Promise<void> {
  e.stop();
  for (let i = 0; i < 200 && inside(e).tasks.size; i++) await waitMs(20);
  assert.strictEqual(inside(e).tasks.size, 0, 'order tasks still running');
}

// --- Tests ----------------------------------------------------------------------------

export function registerOrderTests(test: Test): void {
  test('PendingOrder, UserAccount, Position, LpPosition and LpPool offsets match the IDL; the real fixture decodes', () => {
    const po = offsetsOf('PendingOrder');
    assert.deepStrictEqual(PENDING_ORDER_OFFSETS, Object.fromEntries(Object.keys(PENDING_ORDER_OFFSETS).map((k) => [k, po[snake(k)]])));
    assert.deepStrictEqual(Object.keys(po).filter((k) => k !== '__end').map((k) => k.replace(/_([a-z])/g, (_m, c: string) => c.toUpperCase())), Object.keys(PENDING_ORDER_OFFSETS));
    assert.strictEqual(PENDING_ORDER_FIELDS_END, po.__end);
    assert.strictEqual(PENDING_ORDER_LEN, po.__end + 36);
    const ua = offsetsOf('UserAccount');
    assert.deepStrictEqual(USER_ACCOUNT_OFFSETS, Object.fromEntries(Object.keys(USER_ACCOUNT_OFFSETS).map((k) => [k, ua[snake(k)]])));
    assert.strictEqual(USER_ACCOUNT_MIN_LEN, ua.__end);
    const p = offsetsOf('Position');
    assert.deepStrictEqual(POSITION_OFFSETS, Object.fromEntries(Object.keys(POSITION_OFFSETS).map((k) => [k, p[snake(k)]])));
    const lp = offsetsOf('LpPosition');
    assert.deepStrictEqual(LP_POSITION_OFFSETS, Object.fromEntries(Object.keys(LP_POSITION_OFFSETS).map((k) => [k, lp[snake(k)]])));
    const pool = offsetsOf('LpPool');
    assert.deepStrictEqual(LP_POOL_OFFSETS, Object.fromEntries(Object.keys(LP_POOL_OFFSETS).map((k) => [k, pool[snake(k)]])));
    for (const [n, d] of [['PendingOrder', PENDING_ORDER_DISCRIMINATOR], ['UserAccount', USER_ACCOUNT_DISCRIMINATOR], ['Position', POSITION_DISCRIMINATOR], ['LpPosition', LP_POSITION_DISCRIMINATOR], ['LpPool', LP_POOL_DISCRIMINATOR]] as const) {
      assert.deepStrictEqual(Array.from(d), disc(idl.accounts, n), n);
    }
    // OrderKind tags, as the IDL enumerates them
    assert.deepStrictEqual(ty('OrderKind').type.variants.map((v: { name: string }) => v.name), ['Open', 'Close', 'LpDeposit', 'LpWithdraw']);
    assert.deepStrictEqual(Object.values(ORDER_KIND), [0, 1, 2, 3]);
    // perps-core's sample_order() bytes (tests/fixtures/pending_order.bin), every field distinct: the keeper pins the same values
    const f = fs.readFileSync(path.join(ROOT, 'programs/perps-core/tests/fixtures/pending_order.bin'));
    assert.strictEqual(f.length, PENDING_ORDER_FIELDS_END);
    const o = decodePendingOrder(f);
    const k = (b: number) => new PublicKey(Buffer.alloc(32, b));
    assert.ok(o.owner.equals(k(0x11)) && o.market.equals(k(0x22)) && o.position.equals(k(0x33)) && o.oracleProgram.equals(k(0x55)) && o.referrer.equals(k(0x66)));
    assert.deepStrictEqual([o.kind, o.side, o.bump, o.leverage], [ORDER_KIND.lpWithdraw, 1, 0xfc, 0x0100_0001]);
    assert.deepStrictEqual([o.nonce, o.size, o.acceptablePrice, o.maxCollateral, o.reserved, o.keeperFee], [2n, 3n, 4n, 5n, 6n, 7n].map((x) => 0x0800_0000_0000_0000n + x));
    assert.ok(Buffer.from(o.feedId).equals(Buffer.alloc(32, 0x44)));
    // i64s beyond 2^53 are not read exactly as numbers: compare as BigInt from the bytes
    assert.deepStrictEqual([f.readBigInt64LE(223), f.readBigInt64LE(239), f.readBigInt64LE(247)], [-0x0800_0000_0000_0008n, 0x0800_0000_0000_000an, 0x0800_0000_0000_000bn]);
    assert.deepStrictEqual([o.referralDiscountBps, o.referralRewardBps, o.openFeeBps, o.maxImpactBps, o.ddFreezeBps], [0x0201, 0x0202, 0x0203, 0x0204, 0x0205]);
    assert.deepStrictEqual([o.minSharesOut, o.skewScale, o.npsPeak], [0x0800_0000_0000_000cn, 0x0800_0000_0000_000dn, 0x0800_0000_0000_000en]);
    assert.throws(() => decodePendingOrder(f.subarray(0, 300)), /PendingOrder/);
    // The other decoders on hand-built bytes
    const u = new Uint8Array(109);
    u.set(USER_ACCOUNT_DISCRIMINATOR, 0);
    new DataView(u.buffer).setBigUint64(USER_ACCOUNT_OFFSETS.orderNonce, 7n, true);
    new DataView(u.buffer).setBigUint64(USER_ACCOUNT_OFFSETS.reservedCollateral, 9n, true);
    assert.deepStrictEqual([decodeUserAccount(u).orderNonce, decodeUserAccount(u).reservedCollateral], [7n, 9n]);
    assert.deepStrictEqual([decodePosition(positionData(0, 3n)).status, decodePosition(positionData(0, 3n)).closeOrderNonce], [0, 3n]);
    assert.deepStrictEqual([decodeLpPosition(lpPositionData(5n, 2n)).pendingShares, decodeLpPosition(lpPositionData(5n, 2n)).claimNonce], [5n, 2n]);
    // Addresses perps-core's order_and_position_seeds pins (state/order.rs; the keeper's order_seeds_match_the_program)
    assert.strictEqual(orderAddress(OWNER, MKT, 1n).toBase58(), '6PRXrpvS1xxEYcW6EpgNAqBa2rt3C1hPfM8R3ahhbSi3');
    assert.strictEqual(POS.toBase58(), 'HDV5FU1bdGwjYRbdZmNv89npf6wrvinSYtbGkFecYzSs');
    assert.strictEqual(userAccountAddress(OWNER, MKT).toBase58(), '4NBuxBaDE8SpGFiytjqTmkYqkyc628SAsGxrc51jkHso');
  });

  test('instruction builders match the IDL: accounts, flags, discriminators; absent optional accounts are the program id', () => {
    const executor = Keypair.generate().publicKey;
    const ref = (o: PendingOrderView): OrderRef => ({ ...o, address: orderAddress(o.owner, o.market, o.nonce) });
    const fee = userAccountAddress(executor, MKT);
    const upd = Keypair.generate().publicKey;
    // An open: no referrer
    const open = executeOrderIx({ executor, order: ref(order()), priceUpdate: upd, keeperFeeAccount: fee });
    matchesIdl(open, 'execute_order', EXECUTE_ORDER_DISCRIMINATOR, ['referrer_user']);
    assert.deepStrictEqual(open.keys.map((k) => k.pubkey.toBase58()).slice(0, 9), [executor, OWNER, userAccountAddress(OWNER, MKT), MKT, lpPoolAddress(MKT), POS, orderAddress(OWNER, MKT, 1n), upd, fee].map((k) => k.toBase58()));
    // A close with a referrer: its UserAccount in the market, writable; and no fee account
    const referrer = Keypair.generate().publicKey;
    const close = executeOrderIx({ executor, order: ref(order({ kind: ORDER_KIND.close, referrer })), priceUpdate: upd, keeperFeeAccount: null });
    matchesIdl(close, 'execute_order', EXECUTE_ORDER_DISCRIMINATOR, ['keeper_fee_account']);
    assert.ok(close.keys[9].pubkey.equals(userAccountAddress(referrer, MKT)));
    matchesIdl(executeOrderIx({ executor, order: ref(order({ referrer })), priceUpdate: upd, keeperFeeAccount: fee }), 'execute_order', EXECUTE_ORDER_DISCRIMINATOR);
    const lp = ref(order({ kind: ORDER_KIND.lpDeposit, position: Keypair.generate().publicKey }));
    matchesIdl(executeLpOrderIx({ executor, order: lp, priceUpdate: upd, keeperFeeAccount: fee }), 'execute_lp_order', EXECUTE_LP_ORDER_DISCRIMINATOR);
    matchesIdl(executeLpOrderIx({ executor, order: lp, priceUpdate: upd, keeperFeeAccount: null }), 'execute_lp_order', EXECUTE_LP_ORDER_DISCRIMINATOR, ['keeper_fee_account']);
    matchesIdl(cancelExpiredIx(executor, ref(order())), 'cancel_expired', CANCEL_EXPIRED_DISCRIMINATOR);
    matchesIdl(cancelExpiredLpIx(executor, lp), 'cancel_expired_lp', CANCEL_EXPIRED_LP_DISCRIMINATOR);
    const feed2 = Keypair.generate().publicKey;
    const ao = applyOracleFeedIx(MKT, feed2);
    matchesIdl(ao, 'apply_oracle_feed', APPLY_ORACLE_FEED_DISCRIMINATOR);
    assert.deepStrictEqual(ao.keys.map((k) => k.pubkey.toBase58()), [MKT, configAddress(), feed2].map((k) => k.toBase58()));
    // Both apply instructions take no signer: anyone may send them once due
    assert.ok(!ixOf('apply_oracle_feed').accounts.some((a: { signer?: boolean }) => a.signer) && !ixOf('apply_pool_params').accounts.some((a: { signer?: boolean }) => a.signer));
    matchesIdl(applyPoolParamsIx(MKT), 'apply_pool_params', APPLY_POOL_PARAMS_DISCRIMINATOR);
    matchesIdl(initializeUserIx(executor, MKT), 'initialize_user', INITIALIZE_USER_DISCRIMINATOR);
    assert.ok(initializeUserIx(executor, MKT).keys[2].pubkey.equals(fee));
  });

  test('order events decode from "Program data:" lines with the IDL layouts', () => {
    const layout = (n: string) => offsetsOf(n);
    for (const n of ['OrderExecuted', 'OrderNotFilled', 'OrderCancelled'] as const) {
      assert.deepStrictEqual(Array.from(EVENT_DISCRIMINATORS[n]), disc(idl.events, n), n);
      assert.strictEqual(ORDER_EVENT_LEN[n], layout(n).__end, `${n} length`);
    }
    const ex = layout('OrderExecuted');
    const d = Buffer.alloc(ex.__end);
    Buffer.from(EVENT_DISCRIMINATORS.OrderExecuted).copy(d, 0);
    const ord = orderAddress(OWNER, MKT, 1n);
    ord.toBuffer().copy(d, ex.order);
    OWNER.toBuffer().copy(d, ex.owner);
    MKT.toBuffer().copy(d, ex.market);
    d.writeBigUInt64LE(1n, ex.nonce);
    d[ex.kind] = ORDER_KIND.close;
    d.writeBigInt64LE(BigInt(T + 3), ex.target_time);
    d.writeBigInt64LE(BigInt(T + 4), ex.publish_time);
    d.writeBigInt64LE(BigInt(T + 2), ex.prev_publish_time);
    d.writeBigUInt64LE(4_200_500_000n, ex.fill_price);
    d.writeBigUInt64LE(100_000n, ex.keeper_fee);
    d.writeBigUInt64LE(7n, ex.refund);
    const nf = layout('OrderNotFilled');
    const e = Buffer.alloc(nf.__end);
    Buffer.from(EVENT_DISCRIMINATORS.OrderNotFilled).copy(e, 0);
    e.writeUInt32LE(6005, nf.reason);
    e[nf.trader_caused] = 1;
    e.writeBigUInt64LE(100_000n, nf.keeper_fee);
    const ca = layout('OrderCancelled');
    const c = Buffer.alloc(ca.__end);
    Buffer.from(EVENT_DISCRIMINATORS.OrderCancelled).copy(c, 0);
    c[ca.cause] = CANCEL_CAUSE.expired;
    c.writeBigUInt64LE(9_100_000_000n, ca.refund);
    const logs = ['Program log: Instruction: ExecuteOrder', `Program data: ${d.toString('base64')}`, `Program data: ${e.toString('base64')}`, `Program data: ${c.toString('base64')}`, 'Program data: AAAA'];
    const out = orderOutcomes(logs);
    assert.deepStrictEqual(out.map((x) => x.event), ['OrderExecuted', 'OrderNotFilled', 'OrderCancelled']);
    const x0 = out[0] as Extract<(typeof out)[number], { event: 'OrderExecuted' }>;
    assert.ok(x0.order.equals(ord) && x0.owner.equals(OWNER) && x0.market.equals(MKT));
    assert.deepStrictEqual([x0.kind, x0.nonce, x0.targetTime, x0.publishTime, x0.prevPublishTime, x0.fillPrice, x0.keeperFee, x0.refund], [1, 1n, T + 3, T + 4, T + 2, 4_200_500_000n, 100_000n, 7n]);
    const x1 = out[1] as Extract<(typeof out)[number], { event: 'OrderNotFilled' }>;
    assert.deepStrictEqual([x1.reason, x1.traderCaused, x1.keeperFee], [6005, true, 100_000n]);
    const x2 = out[2] as Extract<(typeof out)[number], { event: 'OrderCancelled' }>;
    assert.deepStrictEqual([x2.cause, x2.refund], [0, 9_100_000_000n]);
  });

  test('executor decisions on the cluster clock: wait, fetch, post or pinned, give up, cancel, price-free cancels', () => {
    const opts: PlanOptions = { fetchDelaySecs: 1, marginSecs: 2 };
    const snap = (now: number, over: Partial<OrderSnapshot> = {}, o = order(), m = marketData()): OrderSnapshot => ({
      order: o, market: decodeMarket(m), position: null, lpPosition: null, pinned: pinnedAt(T - 3, T - 2), now, ...over,
    });
    const o = order();
    assert.strictEqual(orderWindowSecs(o), 30);
    // Before t*: wait for it, by the cluster clock
    assert.deepStrictEqual(planOrder(snap(T + 2), opts), { do: 'wait', until: T + 3, why: 'target' });
    // At t*, the pinned account still holds an older update: Hermes needs a second
    assert.deepStrictEqual(planOrder(snap(T + 3), opts), { do: 'wait', until: T + 4, why: 'hermesDelay' });
    assert.deepStrictEqual(planOrder(snap(T + 4), opts), { do: 'fetch' });
    // The pinned account holds the qualifying update: execute with it, post nothing (up to the deadline)
    assert.deepStrictEqual(planOrder(snap(T + 3, { pinned: pinnedAt(T + 2, T + 3) }), opts), { do: 'executePinned' });
    assert.deepStrictEqual(planOrder(snap(T + 47, { pinned: pinnedAt(T + 2, T + 33) }), opts), { do: 'executePinned' });
    // ... but not one published past t* + W, nor a later one
    assert.deepStrictEqual(planOrder(snap(T + 40, { pinned: pinnedAt(T + 2, T + 34) }), opts), { do: 'fetch' });
    assert.deepStrictEqual(planOrder(snap(T + 40, { pinned: pinnedAt(T + 3, T + 4) }), opts), { do: 'fetch' });
    // No post started within the margin before the deadline; at it, cancel
    assert.deepStrictEqual(planOrder(snap(T + 46), opts), { do: 'wait', until: T + 48, why: 'margin' });
    assert.deepStrictEqual(planOrder(snap(T + 48), opts), { do: 'cancel', cause: 'expired' });
    // A search that proved nothing can qualify: wait for the deadline, then cancel
    assert.deepStrictEqual(planOrder(snap(T + 10), { ...opts, gaveUp: true }), { do: 'giveUp', until: T + 48, why: 'no update can qualify' });
    assert.deepStrictEqual(planOrder(snap(T + 48), { ...opts, gaveUp: true }), { do: 'cancel', cause: 'expired' });
    // Price-free, before t* and with no update posted: settled; an open paused since its commit (even if unpaused since)
    assert.deepStrictEqual(planOrder(snap(T + 1, {}, o, marketData({ settled: true })), opts), { do: 'cancel', cause: 'settled' });
    assert.deepStrictEqual(planOrder(snap(T + 1, {}, o, marketData({ paused: true, pausedAt: T - 100 })), opts), { do: 'cancel', cause: 'paused' });
    assert.deepStrictEqual(planOrder(snap(T + 1, {}, o, marketData({ pausedAt: T })), opts), { do: 'cancel', cause: 'paused' });
    assert.deepStrictEqual(planOrder(snap(T + 1, {}, o, marketData({ pausedAt: T - 1 })), opts), { do: 'wait', until: T + 3, why: 'target' });
    // An LP deposit is cancelled by a pause too; a close and an LP claim are not
    const dep = order({ kind: ORDER_KIND.lpDeposit });
    assert.deepStrictEqual(planOrder(snap(T + 1, {}, dep, marketData({ paused: true })), opts), { do: 'cancel', cause: 'paused' });
    const close = order({ kind: ORDER_KIND.close, nonce: 4n });
    const live = decodePosition(positionData(0, 4n));
    assert.deepStrictEqual(planOrder(snap(T + 1, { position: live }, close, marketData({ paused: true })), opts), { do: 'wait', until: T + 3, why: 'target' });
    // A close whose position was liquidated in full, or that a later close replaced
    assert.deepStrictEqual(planOrder(snap(T + 1, { position: decodePosition(positionData(2, 0n)) }, close), opts), { do: 'cancel', cause: 'positionGone' });
    assert.deepStrictEqual(planOrder(snap(T + 1, { position: decodePosition(positionData(0, 5n)) }, close), opts), { do: 'cancel', cause: 'positionGone' });
    assert.deepStrictEqual(planOrder(snap(T + 1, { position: null }, close), opts).do, 'stuck');
    const claim = order({ kind: ORDER_KIND.lpWithdraw, nonce: 6n, size: 500n });
    assert.deepStrictEqual(planOrder(snap(T + 1, { lpPosition: decodeLpPosition(lpPositionData(500n, 6n)) }, claim, marketData({ paused: true })), opts), { do: 'wait', until: T + 3, why: 'target' });
    assert.deepStrictEqual(planOrder(snap(T + 1, { lpPosition: decodeLpPosition(lpPositionData(500n, 0n)) }, claim), opts), { do: 'cancel', cause: 'claimGone' });
    assert.deepStrictEqual(planOrder(snap(T + 1, { lpPosition: decodeLpPosition(lpPositionData(400n, 6n)) }, claim), opts), { do: 'cancel', cause: 'claimGone' });
    // The order already resolved by someone else
    assert.deepStrictEqual(planOrder(snap(T + 5, { order: null }), opts), { do: 'gone' });
    assert.deepStrictEqual(planOrder(snap(T + 5, { market: null }), opts).do, 'stuck');
    // A non-Receiver (mock) market: the pinned account only
    const mock = order({ oracleProgram: MOCK_PYTH });
    const mm = marketData({ oracle: MOCK_PYTH });
    assert.deepStrictEqual(planOrder(snap(T + 5, { pinned: pinnedAt(T - 3, T - 2, MOCK_PYTH) }, mock, mm), opts), { do: 'wait', until: T + 6, why: 'pinnedNotYet' });
    assert.deepStrictEqual(planOrder(snap(T + 5, { pinned: pinnedAt(T + 2, T + 4, MOCK_PYTH) }, mock, mm), opts), { do: 'executePinned' });
    assert.deepStrictEqual(planOrder(snap(T + 9, { pinned: pinnedAt(T + 4, T + 7, MOCK_PYTH) }, mock, mm), opts), { do: 'giveUp', until: T + 48, why: 'pinned update NotFirst' });
    assert.deepStrictEqual(planOrder(snap(T + 5, { pinned: pinnedAt(T + 2, T + 4, RECEIVER) }, mock, mm), opts), { do: 'wait', until: T + 6, why: 'pinnedUnusable' });
    // Once an execution with the pinned account failed (other than by a clock
    // race): a Receiver market posts the update instead; a mock market has no
    // other way and keeps to the pinned account
    const failed = { ...opts, pinnedFailed: true };
    assert.deepStrictEqual(planOrder(snap(T + 3, { pinned: pinnedAt(T + 2, T + 3) }), failed), { do: 'wait', until: T + 4, why: 'hermesDelay' });
    assert.deepStrictEqual(planOrder(snap(T + 4, { pinned: pinnedAt(T + 2, T + 3) }), failed), { do: 'fetch' });
    assert.deepStrictEqual(planOrder(snap(T + 5, { pinned: pinnedAt(T + 2, T + 4, MOCK_PYTH) }, mock, mm), failed), { do: 'executePinned' });
    assert.strictEqual(receiverSet(MOCK_PYTH), null);
    assert.deepStrictEqual([receiverSet(RECEIVER)!.name, receiverSet(new PublicKey(PYTH_PROGRAM_SETS.legacy.receiver))!.name], ['pro', 'legacy']);
  });

  test('the cluster clock, not wall time, schedules: whole seconds from the last Clock sysvar read', () => {
    let wall = 1_000_000;
    const c = new ClusterClock(() => wall);
    assert.throws(() => c.now(), /not been read/);
    c.set(T, wall);
    assert.strictEqual(c.now(), T);
    wall += 999;
    assert.strictEqual(c.now(), T);
    wall += 1;
    assert.strictEqual(c.now(), T + 1);
    // t* = T + 3: 2 s of local time left
    assert.strictEqual(c.msUntil(T + 3), 2_000);
    assert.strictEqual(c.msUntil(T), 0);
    const clock = new Uint8Array(40);
    new DataView(clock.buffer).setBigInt64(32, BigInt(T + 60), true);
    assert.ok(c.setFrom(clock, wall));
    assert.strictEqual(c.now(), T + 60);
    assert.ok(!c.setFrom(clock.slice(0, 39), wall));
  });

  test('due feed rotations and pool params are applied (permissionless), only once due and not on a settled market', () => {
    const feed2 = Keypair.generate().publicKey;
    const pool = (market: PublicKey, at: number) => {
      const d = new Uint8Array(336);
      d.set(LP_POOL_DISCRIMINATOR, 0);
      d.set(market.toBytes(), LP_POOL_OFFSETS.market);
      new DataView(d.buffer).setBigInt64(LP_POOL_OFFSETS.pendingParamsAt, BigInt(at), true);
      return { pubkey: lpPoolAddress(market), data: d };
    };
    const m2 = Keypair.generate().publicKey;
    const m3 = Keypair.generate().publicKey;
    const markets = [
      { pubkey: MKT, data: marketData({ pendingOracleAt: T, pendingFeed: feed2 }) },
      { pubkey: m2, data: marketData({ pendingOracleAt: T + 1, pendingFeed: feed2 }) },
      { pubkey: m3, data: marketData({ pendingOracleAt: T - 5, pendingFeed: feed2, settled: true }) },
      { pubkey: Keypair.generate().publicKey, data: new Uint8Array(10) },
    ];
    const due = dueChanges(markets, [pool(MKT, T - 1), pool(m2, 0), pool(m3, T + 1)], T);
    assert.deepStrictEqual(due.map((d) => [d.what, d.market.toBase58(), d.at]), [['oracle', MKT.toBase58(), T], ['params', MKT.toBase58(), T - 1]]);
    const [rot, params] = due;
    assert.deepStrictEqual(Array.from(rot.ix.data), Array.from(APPLY_ORACLE_FEED_DISCRIMINATOR));
    assert.ok(rot.ix.keys[0].pubkey.equals(MKT) && rot.ix.keys[2].pubkey.equals(feed2));
    assert.deepStrictEqual(Array.from(params.ix.data), Array.from(APPLY_POOL_PARAMS_DISCRIMINATOR));
    assert.ok(params.ix.keys[1].pubkey.equals(lpPoolAddress(MKT)));
    // One second later the second market's rotation is due too; a market filter narrows it
    assert.strictEqual(dueChanges(markets, [], T + 1).length, 2);
    assert.strictEqual(dueChanges(markets, [], T + 1, PERPS_CORE_PROGRAM_ID, new Set([m2.toBase58()])).length, 1);
  });

  test('the update search: first at or after t*, a walk back from a later one, 404s, nothing yet, and past the window', async () => {
    // 100 (prev 99), 101, 102, then a 38 s halt: 140 (prev 102)
    const ups = localUpdates([[100, 99], [101, 100], [102, 101], [140, 102]]);
    const signed = readSigned(ups.get(101)!, XAU)!;
    assert.deepStrictEqual([signed.publishTime, signed.prevPublishTime, signed.proofOk, signed.guardianSetIndex], [101, 100, true, 1]);
    assert.strictEqual(readSigned(ups.get(101)!, 'ab'.repeat(32)), null);
    const after = source(ups, firstAtOrAfter);
    const f1 = await findQualifying(after, XAU, 101, 30);
    assert.ok(f1.ok && f1.update.publishTime === 101 && f1.requests === 1);
    // t* = 103: the first update after it came at 140, past t* + 30: the order can only expire
    const f2 = await findQualifying(after, XAU, 103, 30);
    assert.ok(!f2.ok && f2.reason === 'PastWindow' && f2.update!.publishTime === 140);
    const f3 = await findQualifying(after, XAU, 103, 40);
    assert.ok(f3.ok && f3.update.publishTime === 140);
    // t* after the last update: Hermes 404s, the latest is older: not yet
    const s404 = source(ups, firstAtOrAfter);
    const f4 = await findQualifying(s404, XAU, 141, 30);
    assert.ok(!f4.ok && f4.reason === 'NotYet');
    assert.deepStrictEqual(s404.calls, [141, 'latest']);
    // A source answering "at or before t": the exact second, or via the latest
    const before = source(ups, atOrBefore);
    const f5 = await findQualifying(before, XAU, 101, 30);
    assert.ok(f5.ok && f5.update.publishTime === 101);
    const f6 = await findQualifying(before, XAU, 103, 40);
    assert.ok(f6.ok && f6.update.publishTime === 140);
    // A source returning a later update for t* = 105: walked back through its
    // prev_publish_time (106) to the update published then, whose prev is 104
    const gap = localUpdates([[106, 104], [107, 106]]);
    const later = source(gap, (t, ps) => (t === 105 ? 107 : firstAtOrAfter(t, ps)));
    const f7 = await findQualifying(later, XAU, 105, 30);
    assert.ok(f7.ok && f7.update.publishTime === 106 && f7.requests === 2);
    assert.deepStrictEqual(later.calls, [105, 106]);
    // ... and one that cannot answer the step back: Missing, retried later
    const broken = source(ups, (t) => (t === 'latest' || t === 100 ? 140 : 102));
    const f8 = await findQualifying(broken, XAU, 100, 30);
    assert.ok(!f8.ok && f8.reason === 'Missing');
  });

  test('the real XAU update: 2 transactions, each within 1,232 bytes, post_update and execute in tx2, with and without a lookup table', async () => {
    const payer = Keypair.generate();
    const set = PYTH_PROGRAM_SETS.pro;
    const sdk = new PythSolanaReceiver({
      connection: new StubConnection('http://127.0.0.1:1'), wallet: new Wallet(payer), receiverProgramId: new PublicKey(set.receiver),
      pushOracleProgramId: new PublicKey(set.pushOracle), wormholeProgramId: new PublicKey(set.wormhole), treasuryId: 0,
    });
    const plan = await planPost(sdk, readSigned(XAU_UPDATE(), XAU)!.b64);
    assert.deepStrictEqual(plan.tx1.map((i) => i.programId.toBase58()), ['11111111111111111111111111111111', set.wormhole, set.wormhole, set.wormhole]);
    assert.ok(plan.post.programId.equals(new PublicKey(set.receiver)) && plan.post.keys.some((k) => k.pubkey.equals(plan.updateAccount)));
    assert.deepStrictEqual(plan.closes.map((i) => i.programId.toBase58()).sort(), [set.receiver, set.wormhole].sort());
    // Treasury 0, the one a lookup table can hold
    const treasury0 = PublicKey.findProgramAddressSync([Buffer.from('treasury'), Buffer.from([0])], new PublicKey(set.receiver))[0];
    assert.ok(plan.post.keys.some((k) => k.pubkey.equals(treasury0)));
    const blockhash = '11111111111111111111111111111111';
    const alt = new AddressLookupTableAccount({
      key: Keypair.generate().publicKey,
      state: { deactivationSlot: BigInt('18446744073709551615'), lastExtendedSlot: 0, lastExtendedSlotStartIndex: 0, authority: undefined, addresses: staticKeys([MKT], 'pro', 1) },
    });
    const ref = (o: PendingOrderView): OrderRef => ({ ...o, address: orderAddress(o.owner, o.market, o.nonce) });
    const sizes: Record<string, number[]> = {};
    const cases: [string, PendingOrderView, boolean][] = [
      ['open', order(), true],
      ['close with a referral (every account distinct)', order({ kind: ORDER_KIND.close, referrer: Keypair.generate().publicKey }), true],
      ['LP claim', order({ kind: ORDER_KIND.lpWithdraw, position: Keypair.generate().publicKey }), true],
    ];
    for (const [name, o, withFee] of cases) {
      const ix = (o.kind === ORDER_KIND.lpWithdraw ? executeLpOrderIx : executeOrderIx)({ executor: payer.publicKey, order: ref(o), priceUpdate: plan.updateAccount, keeperFeeAccount: withFee ? userAccountAddress(payer.publicKey, MKT) : null });
      for (const alts of [[], [alt]]) {
        const built = buildPostAndExecute(plan, ix, executeUnits(o), payer.publicKey, blockhash, { cuMargin: 1.3, microLamports: 50_000, alts });
        built.tx1.sign([payer, ...built.tx1Signers]);
        built.tx2.sign([payer, ...built.tx2Signers]);
        const s = [txSize(built.tx1), txSize(built.tx2)];
        sizes[`${name}${alts.length ? ' (ALT)' : ''}`] = s;
        assert.ok(s.every((x) => x <= TX_LIMIT), `${name}: ${s}`);
        // tx2: the compute budget pair, post_update, execute, both closes
        const progs = built.tx2.message.compiledInstructions.map((ci) => built.tx2.message.staticAccountKeys[ci.programIdIndex].toBase58());
        assert.deepStrictEqual(progs.slice(2, 4), [set.receiver, PERPS_CORE_PROGRAM_ID.toBase58()], name);
        assert.strictEqual(progs.length, 6);
        // Two signers each: the payer and the ephemeral account (encoded VAA, update)
        assert.deepStrictEqual([built.tx1.message.header.numRequiredSignatures, built.tx2.message.header.numRequiredSignatures], [2, 2]);
      }
    }
    assert.strictEqual(executeUnits(order()), EXECUTE_ORDER_CU);
    assert.strictEqual(executeUnits(order({ kind: ORDER_KIND.lpDeposit })), EXECUTE_LP_ORDER_CU);
    // Without a table the worst case (a close with a referral) leaves 68 bytes; the
    // table takes tx2's market, pool, Receiver config, treasury and system program
    // (program ids cannot come from a table), about 120 bytes. tx1 does not use it
    const worst = sizes['close with a referral (every account distinct)'];
    const worstAlt = sizes['close with a referral (every account distinct) (ALT)'];
    assert.deepStrictEqual([worst, worstAlt], [[778, 1164], [778, 1043]], JSON.stringify(sizes));
    console.log(`  transaction sizes (bytes, tx1 and tx2): ${JSON.stringify(sizes)}`);
  });

  test('relay routes: only cached (feed, t*) pairs, 404 otherwise, parsable by the Hermes client, keyless; rate limited', async () => {
    const u = readSigned(XAU_UPDATE(), XAU)!;
    assert.deepStrictEqual([u.publishTime, u.prevPublishTime], [P, P - 1]);
    const relay = new Relay(loadRelayConfig({ RPC_URLS: 'http://127.0.0.1:1', RELAY_PORT: '0' }));
    relay.put(u, P);
    const rec: OrderRecord = {
      order: orderAddress(OWNER, MKT, 1n).toBase58(), owner: OWNER.toBase58(), market: MKT.toBase58(), kind: 'open', side: 0, nonce: '1', acceptablePrice: '4000000000',
      feed: XAU, targetTime: P, execDeadline: P + 45, window: 30, status: 'pending',
    };
    relay.orders.set(rec.order, rec);
    const get = (url: string, method = 'GET') => route(method, url, relay.cache, relay.orders, () => ({ ok: true }));
    const ok = get(`/v2/updates/price/${P}?ids[]=${XAU}&encoding=base64&parsed=true`);
    assert.strictEqual(ok.status, 200);
    const body = ok.body as { binary: { encoding: string; data: string[] }; parsed: { id: string; price: { publish_time: number }; metadata: { prev_publish_time: number } }[] };
    assert.deepStrictEqual([body.binary.encoding, body.binary.data[0], body.parsed[0].price.publish_time, body.parsed[0].metadata.prev_publish_time], ['base64', u.b64, P, P - 1]);
    assert.strictEqual((get(`/v2/updates/price/${P}?ids[]=0x${XAU.toUpperCase()}&encoding=hex`).body as { binary: { data: string[] } }).binary.data[0], Buffer.from(u.b64, 'base64').toString('hex'));
    for (const url of [`/v2/updates/price/${P + 1}?ids[]=${XAU}`, `/v2/updates/price/${P}?ids[]=${'ab'.repeat(32)}`, `/v2/updates/price/latest?ids[]=${XAU}`, `/v2/updates/price/stream?ids[]=${XAU}`, '/v2/price_feeds', `/v1/orders/${Keypair.generate().publicKey.toBase58()}`]) {
      assert.strictEqual(get(url).status, 404, url);
    }
    assert.strictEqual(get(`/v2/updates/price/${P}`).status, 400);
    assert.strictEqual(get(`/v2/updates/price/${P}?ids[]=${XAU}`, 'POST').status, 405);
    const ord = get(`/v1/orders/${rec.order}`);
    assert.strictEqual(ord.status, 200);
    assert.strictEqual((ord.body as { update: { publishTime: number } }).update.publishTime, P);
    assert.strictEqual(cacheKey(`0x${XAU.toUpperCase()}`, P), `${XAU}:${P}`);
    assert.strictEqual(price6({ price: '3652722', expo: -3 }), 3_652_722_000n);
    // Over HTTP, with no key: the executor's own client reads it, and the search finds the update
    const server = http.createServer(relay.handler());
    await new Promise<void>((r) => server.listen(0, '127.0.0.1', () => r()));
    const url = `http://127.0.0.1:${(server.address() as { port: number }).port}`;
    try {
      const pool = new HermesPool([url], '');
      const got = await hermesUpdateAt(pool, P, XAU);
      assert.ok(got && got.publishTime === P && got.b64 === u.b64);
      assert.strictEqual(await hermesUpdateAt(pool, P + 1, XAU), null);
      const f = await findQualifying(pool, XAU, P, 30);
      assert.ok(f.ok && f.update.publishTime === P);
    } finally {
      server.close();
    }
    // Rate limiting: a burst of the per-minute allowance, refilled over the minute
    let now = 0;
    const rl = new RateLimiter(2, () => now);
    assert.deepStrictEqual([rl.take('a'), rl.take('a'), rl.take('a'), rl.take('b')], [true, true, false, true]);
    now = 30_000;
    assert.deepStrictEqual([rl.take('a'), rl.take('a')], [true, false]);
    assert.throws(() => loadRelayConfig({ RELAY_TTL_SECS: '3600' }), /at least a day/);
    assert.strictEqual(loadRelayConfig({}).host, '127.0.0.1');
  });

  test('relay checks: the real update verifies against mainnet guardian set 1; a wrong key, index or quorum does not', () => {
    const u = readSigned(XAU_UPDATE(), XAU)!;
    // Mainnet guardian set 1 (59LY6jV5…, 2026-12-05), as the accumulator test pins it
    const keys = ['41534bb176e461a3fb30479400f210549ecce638', '6502987b62f21cab7eb5ccd8f0173084b60d5b41', '44a3e8f6a382412cf6bb90a3f8106e68977476c9', '13edc776d3063549fdb0702af182edc905a539d4', '3af088854bb768065f4929e5bbdfa4cbb04c9af9'].map((k) => Buffer.from(k, 'hex'));
    const account = Buffer.concat([Buffer.alloc(8), Buffer.from([1, 0, 0, 0, 5, 0, 0, 0]), ...keys, Buffer.alloc(8)]);
    const set = decodeGuardianSet(account);
    assert.deepStrictEqual([set.index, set.keys.length], [1, 5]);
    assert.deepStrictEqual(verifySigned(u, set, 3), { ok: true });
    assert.deepStrictEqual(verifySigned(u, set, 4), { ok: false, why: '3 signatures, fewer than 4' });
    assert.match((verifySigned(u, { index: 1, keys: keys.map((k, i) => (i === 2 ? Buffer.alloc(20, 9) : k)) }, 3) as { why: string }).why, /signature 2 is not guardian 2's/);
    assert.match((verifySigned(u, { index: 2, keys }, 3) as { why: string }).why, /guardian set 1, not 2/);
    // A message whose proof does not check against the root is refused first
    assert.match((verifySigned({ ...u, proofOk: false }, set, 3) as { why: string }).why, /Merkle/);
  });

  test("e2e/fake-hermes.js: the first update at or after t, the latest, 404 for unknown routes, 401 without the key unless keyless", async () => {
    const { handler } = require('../e2e/fake-hermes.js') as { handler: (files: string | string[], log?: (o: unknown) => void, opts?: { keyless?: boolean }) => http.RequestListener };
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'fake-hermes-'));
    const real = path.join(__dirname, '../e2e/hermes-xau-update.json');
    // A second response 10 s later (the parsed part is what this route test reads)
    const later = JSON.parse(fs.readFileSync(real, 'utf8'));
    later.parsed[0].price.publish_time = P + 10;
    fs.writeFileSync(path.join(dir, 'later.json'), JSON.stringify(later));
    const serve = async (opts: { keyless?: boolean }, f: (url: string) => Promise<void>) => {
      const server = http.createServer(handler([path.join(dir, 'later.json'), real], () => {}, opts));
      await new Promise<void>((r) => server.listen(0, '127.0.0.1', () => r()));
      try {
        await f(`http://127.0.0.1:${(server.address() as { port: number }).port}`);
      } finally {
        server.close();
      }
    };
    const publishAt = async (url: string, t: string, key = 'test-key') => {
      const r = await fetch(`${url}/v2/updates/price/${t}?ids[]=${XAU}&encoding=base64&parsed=true`, { headers: key ? { authorization: `Bearer ${key}` } : {} });
      return r.ok ? ((await r.json()) as { parsed: { price: { publish_time: number } }[] }).parsed[0].price.publish_time : r.status;
    };
    await serve({}, async (url) => {
      assert.deepStrictEqual(await Promise.all([String(P - 5), String(P), String(P + 1), String(P + 10), String(P + 11), 'latest'].map((t) => publishAt(url, t))), [P, P, P + 10, P + 10, 404, P + 10]);
      assert.strictEqual(await publishAt(url, String(P), 'wrong'), 401);
      assert.strictEqual(await publishAt(url, String(P), ''), 401);
      assert.strictEqual((await fetch(`${url}/v2/price_feeds`)).status, 404);
      assert.strictEqual((await fetch(`${url}/anything`)).status, 404);
    });
    await serve({ keyless: true }, async (url) => {
      assert.strictEqual(await publishAt(url, String(P), ''), P);
    });
    fs.rmSync(dir, { recursive: true, force: true });
  });

  test('order discovery: the sweep reports new orders once and forgets closed ones; the subscription filters on the discriminator', async () => {
    const bytes = (nonce: bigint) => {
      const d = Buffer.alloc(365);
      Buffer.from(PENDING_ORDER_DISCRIMINATOR).copy(d, 0);
      OWNER.toBuffer().copy(d, 8);
      MKT.toBuffer().copy(d, 40);
      d.writeBigUInt64LE(nonce, PENDING_ORDER_OFFSETS.nonce);
      return d;
    };
    const a = orderAddress(OWNER, MKT, 1n);
    const b = orderAddress(OWNER, MKT, 2n);
    let present = [a, b];
    let onChange: ((k: { accountId: PublicKey; accountInfo: { data: Buffer } }) => void) | null = null;
    const conn = {
      getProgramAccounts: async (_p: PublicKey, cfg: { filters: unknown }) => {
        assert.deepStrictEqual(cfg.filters, pendingOrderFilters());
        return present.map((k, i) => ({ pubkey: k, account: { data: bytes(BigInt(i + 1)) } }));
      },
      onProgramAccountChange: (_p: PublicKey, cb: typeof onChange, cfg: { filters: unknown }) => {
        assert.deepStrictEqual(cfg.filters, pendingOrderFilters());
        onChange = cb;
        return 7;
      },
      removeProgramAccountChangeListener: async () => {},
    };
    const seen: string[] = [];
    const gone: string[] = [];
    const w = new OrderWatcher(conn as never, PERPS_CORE_PROGRAM_ID, { onOrder: (s, via) => seen.push(`${s.order.nonce}:${via}`), onGone: (k) => gone.push(k.toBase58()) });
    w.subscribe();
    await w.sweep();
    await w.sweep();
    assert.deepStrictEqual(seen, ['1:sweep', '2:sweep']);
    present = [b];
    await w.sweep();
    assert.deepStrictEqual(gone, [a.toBase58()]);
    const c = orderAddress(OWNER, MKT, 3n);
    onChange!({ accountId: c, accountInfo: { data: bytes(3n) } });
    onChange!({ accountId: Keypair.generate().publicKey, accountInfo: { data: Buffer.alloc(365) } });
    assert.deepStrictEqual(seen, ['1:sweep', '2:sweep', '3:subscription']);
    assert.deepStrictEqual(pendingOrderFilters(MKT)[1], { memcmp: { offset: 40, bytes: MKT.toBase58() } });
    await w.stop();
  });

  test('sending: an order someone else resolved is AlreadyHandled, never a failure; the cluster-clock deadline stops a send', async () => {
    assert.deepStrictEqual(programErrors('Transaction simulation failed: Error processing Instruction 3: custom program error: 0xbc4'), [ERR_ACCOUNT_NOT_INITIALIZED]);
    assert.deepStrictEqual(programErrors('transaction x failed: {"InstructionError":[3,{"Custom":6098}]}'), [ERR_PAST_EXEC_DEADLINE]);
    assert.deepStrictEqual(programErrors('Program log: AnchorError ... Error Number: 6100. Error Message: ...'), [ERR_PRICE_OUTSIDE_ORDER_WINDOW]);
    // The codes the executor acts on are errors.rs' (6000 + index), as the keeper pins them
    const errors = fs.readFileSync(path.join(ROOT, 'backend/keeper/src/ix.rs'), 'utf8');
    for (const [name, code] of [['ORDER_NOT_READY', ERR_ORDER_NOT_READY], ['PAST_EXEC_DEADLINE', ERR_PAST_EXEC_DEADLINE], ['BEFORE_EXEC_DEADLINE', ERR_BEFORE_EXEC_DEADLINE], ['PRICE_OUTSIDE_ORDER_WINDOW', ERR_PRICE_OUTSIDE_ORDER_WINDOW]] as const) {
      assert.ok(errors.includes(`pub const ERR_${name}: u32 = ${code};`), name);
    }
    const payer = Keypair.generate();
    const tx = new VersionedTransaction(new TransactionMessage({ payerKey: payer.publicKey, recentBlockhash: '11111111111111111111111111111111', instructions: [initializeUserIx(payer.publicKey, MKT)] }).compileToV0Message());
    let sends = 0;
    const refusing = {
      send: [{ sendRawTransaction: async () => { sends++; throw Object.assign(new Error('Transaction simulation failed: Error processing Instruction 0: custom program error: 0xbc4'), { logs: ['Program log: AnchorError caused by account: order. Error Code: AccountNotInitialized.'] }); } }],
      read: async () => { throw new Error('unused'); },
    } as unknown as Rpcs;
    const gone = (e: string) => programErrors(e).includes(ERR_ACCOUNT_NOT_INITIALIZED);
    await assert.rejects(sendInOrder([tx], refusing, { isDone: gone, pollMs: 1 }), (e: unknown) => e instanceof AlreadyHandled && /AccountNotInitialized/.test(e.error));
    await assert.rejects(sendInOrder([tx], refusing, { pollMs: 1 }), /0xbc4/);
    const before = sends;
    await assert.rejects(sendInOrder([tx], refusing, { deadline: { at: T + 48, now: () => T + 48 }, pollMs: 1 }), (e: unknown) => e instanceof DeadlinePassed && e.at === T + 48);
    assert.strictEqual(sends, before);
  });

  test("the Receiver-written fixtures (e2e/receiver-post.sh): Full, the update's feed, publish and prev, and one t* each", () => {
    const dir = path.join(ROOT, 'programs/perps-core/tests/fixtures/receiver');
    const meta = JSON.parse(fs.readFileSync(path.join(dir, 'post_update_xau_usd.json'), 'utf8'));
    assert.deepStrictEqual([meta.update.publishTime, meta.update.prevPublishTime, meta.update.feed], [P, P - 1, XAU]);
    for (const pair of ['pro', 'legacy'] as const) {
      const a = meta.accounts[pair];
      assert.strictEqual(a.owner, PYTH_PROGRAM_SETS[pair].receiver);
      const data = fs.readFileSync(path.join(dir, a.fixture));
      const u = parsePriceUpdateV2(data);
      assert.ok(u.ok && data.length === 134, pair);
      if (!u.ok) continue;
      assert.deepStrictEqual([Buffer.from(u.update.feedId).toString('hex'), Number(u.update.publishTime), Number(u.update.prevPublishTime), u.update.price, u.update.exponent], [XAU, P, P - 1, 3_652_722n, -3]);
      assert.strictEqual(new PublicKey(u.update.writeAuthority).toBase58(), a.writeAuthority);
      const passes: number[] = [];
      for (let t = P - 40; t <= P + 40; t++) if (inOrderWindow(Number(u.update.prevPublishTime), Number(u.update.publishTime), t, 30).ok) passes.push(t);
      assert.deepStrictEqual(passes, [P]);
    }
  });

  test('executor configuration: a key unless --dry-run; defaults; bounds', () => {
    assert.throws(() => loadExecutorConfig([], {}), /EXECUTOR_KEYPAIR/);
    // An executor that signs names its cluster: no default network to send to
    assert.throws(() => loadExecutorConfig([], { EXECUTOR_KEYPAIR: '/k.json' }), /Set RPC_URLS/);
    assert.throws(() => loadExecutorConfig([], { EXECUTOR_KEYPAIR: '/k.json', RPC_URLS: ' ' }), /Set RPC_URLS/);
    const c = loadExecutorConfig(['--dry-run'], {});
    // A dry run signs nothing and reads a local validator unless told otherwise
    assert.deepStrictEqual(c.rpcUrls, [DRY_RUN_RPC_URL]);
    assert.strictEqual(DRY_RUN_RPC_URL, 'http://127.0.0.1:8899');
    assert.deepStrictEqual(
      [c.dryRun, c.apiKey, c.sweepMs, c.fetchDelaySecs, c.retryMs, c.marginSecs, c.maxPosts, c.sendCommitment, c.createFeeAccounts, c.applyDue, c.minBalanceSol, c.metricsPort, c.markets, c.lookupTables],
      [true, '', 30_000, 1, 1_000, 2, 5, 'confirmed', true, true, 0.5, 9466, null, []]
    );
    assert.ok(c.program.equals(PERPS_CORE_PROGRAM_ID));
    const t = Keypair.generate().publicKey.toBase58();
    const d = loadExecutorConfig([], { EXECUTOR_KEYPAIR: '/k.json', RPC_URLS: 'http://rpc-a:8899', LOOKUP_TABLES: t, EXECUTOR_MARKETS: MKT.toBase58(), SEND_COMMITMENT: 'processed', CREATE_FEE_ACCOUNTS: '0', HERMES_URL: 'http://relay:8789' });
    assert.deepStrictEqual([d.lookupTables.map((x) => x.toBase58()), [...d.markets!], d.sendCommitment, d.createFeeAccounts, d.hermesUrls], [[t], [MKT.toBase58()], 'processed', false, ['http://relay:8789']]);
    assert.throws(() => loadExecutorConfig(['--dry-run'], { SWEEP_MS: '100' }), /SWEEP_MS/);
    assert.throws(() => loadExecutorConfig(['--dry-run'], { EXEC_MARGIN_SECS: '20' }), /EXEC_MARGIN_SECS/);
    assert.throws(() => loadExecutorConfig(['--dry-run'], { SEND_COMMITMENT: 'finalized' }), /SEND_COMMITMENT/);
    assert.throws(() => loadExecutorConfig(['--dry-run'], { LOOKUP_TABLES: 'nope' }), /LOOKUP_TABLES is not a public key/);
    assert.throws(() => loadExecutorConfig(['--dry-run'], { CREATE_FEE_ACCOUNTS: 'yes' }), /CREATE_FEE_ACCOUNTS/);
  });

  test('compute budgets sit above the SBF maxima, even at CU_MARGIN 1: a pinned fill, and a post on the legacy pair', async () => {
    // Measured on SBF (2026-12-08): execute_order up to 107,850 CU (the sim's
    // stress runs; 95,416 for trading_fits_the_compute_budget's open fill),
    // execute_lp_order up to 84,729; post_update 32,125 and the two closes
    // 3,794 on the legacy Receiver (e2e/receiver-post.sh), the dearer pair
    const SBF_MAX = { executeOrder: 107_850, executeLpOrder: 84_729 };
    const LEGACY = { post: 32_125, closes: 3_794 };
    const limit = (units: number, margin: number) => computeBudget(units, margin, 0)[0].data.readUInt32LE(1);
    const payer = Keypair.generate();
    const set = PYTH_PROGRAM_SETS.legacy;
    const sdk = new PythSolanaReceiver({
      connection: new StubConnection('http://127.0.0.1:1'), wallet: new Wallet(payer), receiverProgramId: new PublicKey(set.receiver),
      pushOracleProgramId: new PublicKey(set.pushOracle), wormholeProgramId: new PublicKey(set.wormhole), treasuryId: 0,
    });
    const plan = await planPost(sdk, readSigned(XAU_UPDATE(), XAU)!.b64);
    for (const margin of [1, 1.3]) {
      for (const [o, max] of [[order(), SBF_MAX.executeOrder], [order({ kind: ORDER_KIND.close }), SBF_MAX.executeOrder], [order({ kind: ORDER_KIND.lpDeposit }), SBF_MAX.executeLpOrder], [order({ kind: ORDER_KIND.lpWithdraw }), SBF_MAX.executeLpOrder]] as const) {
        // A fill from the pinned account: execute alone
        assert.ok(limit(executeUnits(o), margin) >= max, `pinned kind ${o.kind} at margin ${margin}: ${limit(executeUnits(o), margin)} < ${max}`);
        // tx2 on the legacy pair: post_update, execute and both closes
        const tx2 = limit(plan.postUnits + executeUnits(o) + plan.closeUnits, margin);
        assert.ok(tx2 >= LEGACY.post + max + LEGACY.closes, `legacy tx2 kind ${o.kind} at margin ${margin}: ${tx2}`);
      }
    }
    // The default margin's bids (docs/pusher.md#transaction-plan-and-costs)
    assert.deepStrictEqual([limit(executeUnits(order()), 1.3), limit(plan.postUnits + EXECUTE_ORDER_CU + plan.closeUnits, 1.3)], [157_000, 208_350]);
  });

  test('an execution with the pinned account that fails other than by a clock race is not retried on a Receiver market: the update is posted', async () => {
    const run = async (o: PendingOrderView, market: Uint8Array, pinned: OrderSnapshot['pinned'], error: string) => {
      let hermesCalls = 0;
      const e = stubExecutor({}, { updates: async () => { hermesCalls++; throw new HermesUnavailable('404', 404); } });
      const limits: number[] = [];
      const conn = { getLatestBlockhash: async () => ({ blockhash: '11111111111111111111111111111111', lastValidBlockHeight: 0 }), getAccountInfo: async () => null };
      (e.rpcs as unknown as { read: unknown }).read = (f: (c: unknown) => Promise<unknown>) => f(conn);
      (e.rpcs as unknown as { send: unknown }).send = [
        {
          sendRawTransaction: async (raw: Buffer) => {
            const tx = VersionedTransaction.deserialize(raw);
            limits.push(Buffer.from(tx.message.compiledInstructions[0].data).readUInt32LE(1));
            throw Object.assign(new Error(`Transaction simulation failed: ${error}`), { logs: [`Program log: ${error}`] });
          },
        },
      ];
      e.clock.set(T + 5);
      const mine = { ...o, owner: e.payer.publicKey };
      (e as unknown as { snapshot: unknown }).snapshot = async () => ({ order: mine, market: decodeMarket(market), position: null, lpPosition: null, pinned, now: e.clock.now() });
      const { logs } = await captureLogs(async () => {
        inside(e).onOrder({ address: orderAddress(mine.owner, MKT, 1n), order: mine }, 'subscription');
        await waitMs(300);
        await stopAll(e);
      });
      return { sends: limits.length, limits, hermesCalls, failed: logs.filter((l) => l.event === 'executeFailed').length };
    };
    const overBudget = 'Program Fg6Pa consumed 79000 of 79000 compute units: exceeded CUs meter at BPF instruction';
    // A Receiver market: one pinned attempt, then the update is fetched to be posted
    const r = await run(order(), marketData(), pinnedAt(T + 2, T + 3), overBudget);
    assert.strictEqual(r.sends, 1, JSON.stringify(r));
    assert.ok(r.hermesCalls >= 1, JSON.stringify(r));
    // The pinned attempt bid a limit above execute_order's SBF maximum
    assert.ok(r.limits[0] >= 107_850, JSON.stringify(r));
    // OrderNotReady (the slot's clock behind ours) is a race: the pinned account is tried again
    const notReady = await run(order(), marketData(), pinnedAt(T + 2, T + 3), `custom program error: 0x${ERR_ORDER_NOT_READY.toString(16)}`);
    assert.ok(notReady.sends >= 2 && notReady.hermesCalls === 0, JSON.stringify(notReady));
    // A mock market has only the pinned account: it keeps to it
    const mock = await run(order({ oracleProgram: MOCK_PYTH }), marketData({ oracle: MOCK_PYTH }), pinnedAt(T + 2, T + 3, MOCK_PYTH), overBudget);
    assert.ok(mock.sends >= 2 && mock.hermesCalls === 0, JSON.stringify(mock));
  });

  test('an order a lagging read does not show yet is still worked; one never read and gone ends without being marked resolved', async () => {
    const data = fs.readFileSync(path.join(ROOT, 'programs/perps-core/tests/fixtures/pending_order.bin'));
    const o = decodePendingOrder(data);
    const run = async (present: (read: number) => boolean) => {
      const e = stubExecutor();
      const clock = Buffer.alloc(40);
      clock.writeBigInt64LE(BigInt(o.targetTime - 1), 32);
      let reads = 0;
      const conn = {
        getMultipleAccountsInfo: async (keys: PublicKey[]) => {
          reads++;
          const orderInfo = present(reads) ? { owner: e.cfg.program, data, lamports: 1, executable: false } : null;
          return [orderInfo, { owner: e.cfg.program, data: Buffer.from(marketData()), lamports: 1, executable: false }, { owner: new PublicKey('Sysvar1111111111111111111111111111111111111'), data: clock }, ...keys.slice(3).map(() => null)];
        },
        getAccountInfo: async () => null,
      };
      (e.rpcs as unknown as { read: unknown }).read = (f: (c: unknown) => Promise<unknown>) => f(conn);
      const address = Keypair.generate().publicKey;
      const k = address.toBase58();
      let state = { live: false, resolved: false };
      const { logs } = await captureLogs(async () => {
        inside(e).onOrder({ address, order: o }, 'subscription');
        await waitMs(400);
        state = { live: inside(e).tasks.has(k), resolved: inside(e).resolved.has(k) };
        await stopAll(e);
      });
      return { reads, ...state, alreadyHandled: logs.filter((l) => l.event === 'alreadyHandled').length };
    };
    // The first read (a node a slot behind) misses the order: it is read again and worked
    const lagging = await run((n) => n > 1);
    assert.deepStrictEqual([lagging.live, lagging.resolved, lagging.alreadyHandled], [true, false, 0], JSON.stringify(lagging));
    assert.ok(lagging.reads >= 2);
    // Never there: MISSING_READS reads, then alreadyHandled; not resolved, so a sweep that still lists it restarts it
    const gone = await run(() => false);
    assert.deepStrictEqual([gone.reads, gone.live, gone.resolved, gone.alreadyHandled], [MISSING_READS, false, false, 1], JSON.stringify(gone));
    // Read once, then gone: someone resolved it; still not ours, so not marked
    const taken = await run((n) => n === 1);
    assert.deepStrictEqual([taken.reads, taken.live, taken.resolved, taken.alreadyHandled], [2, false, false, 1], JSON.stringify(taken));
  });

  test('order discovery fails over to the next RPC; a failed order sweep does not stop due changes', async () => {
    const other = Keypair.generate().publicKey;
    const e = new Executor(loadExecutorConfig(['--dry-run'], { RPC_URLS: 'http://127.0.0.1:1,http://127.0.0.1:2', METRICS_PORT: '0', EXECUTOR_MARKETS: other.toBase58() }));
    const d = Buffer.alloc(365);
    Buffer.from(PENDING_ORDER_DISCRIMINATOR).copy(d, 0);
    OWNER.toBuffer().copy(d, 8);
    MKT.toBuffer().copy(d, 40);
    const a = orderAddress(OWNER, MKT, 1n);
    type Gpa = { getProgramAccounts: unknown; getAccountInfo: unknown };
    const [first, second] = e.rpcs.conns as unknown as Gpa[];
    first.getProgramAccounts = async () => { throw new Error('first RPC down'); };
    second.getProgramAccounts = async () => [{ pubkey: a, account: { data: d } }];
    // The subscription stays on the first RPC (its websocket); the sweep reads the second
    assert.strictEqual(await e.watcher.sweep(), 1);
    assert.ok(e.watcher.known.has(a.toBase58()));
    // One pass (--once) whose order sweep fails on every RPC still applies due changes
    const clock = Buffer.alloc(40);
    clock.writeBigInt64LE(BigInt(T), 32);
    first.getAccountInfo = async () => ({ owner: PublicKey.default, data: clock, lamports: 1, executable: false });
    const once = new Executor(loadExecutorConfig(['--dry-run', '--once'], { RPC_URLS: 'http://127.0.0.1:1', METRICS_PORT: '0' }));
    (once.rpcs.conns[0] as unknown as Gpa).getAccountInfo = first.getAccountInfo;
    (once.watcher as unknown as { sweep: unknown }).sweep = async () => { throw new Error('every RPC failed'); };
    let applied = 0;
    (once as unknown as { applyDue: unknown }).applyDue = async () => { applied++; };
    const { logs } = await captureLogs(() => once.run());
    assert.strictEqual(applied, 1);
    assert.deepStrictEqual(logs.filter((l) => l.event === 'error').map((l) => l.where), ['sweep']);
  });

  test('RPC URLs are logged as scheme and host only: keys in the path or query never reach the logs', async () => {
    assert.strictEqual(redactUrl('https://mainnet.example-rpc.com/?api-key=SECRET1'), 'https://mainnet.example-rpc.com');
    assert.strictEqual(redactUrl('wss://x.example.pro/SECRET2/'), 'wss://x.example.pro');
    assert.strictEqual(redactUrl('http://127.0.0.1:8899'), 'http://127.0.0.1:8899');
    assert.strictEqual(redactUrl('not a url SECRET3'), '(unparsable URL)');
    const rpcs = new Rpcs(['https://a.example/SECRET4', 'https://b.example:8443/rpc?token=SECRET5']);
    for (const c of rpcs.conns) (c as unknown as { getSlot: unknown }).getSlot = async () => { throw new Error('down'); };
    await assert.rejects(rpcs.read((c) => c.getSlot()), (err: Error) => /a\.example: down; https:\/\/b\.example:8443: down/.test(err.message) && !/SECRET/.test(err.message));
  });
}
