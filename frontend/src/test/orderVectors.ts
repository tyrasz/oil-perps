// Evaluates the delayed-order vectors (src/utils/orderVectors.json) with the
// frontend's mirrors. orders.test.ts compares each result with the file's
// `expect`; programs/perps-core/tests/order_vectors.rs checks the same file
// against the program's own functions, so the two sides agree.
//
// Integers above 2^53 are decimal strings in the file; a case's `market`,
// `pool` (with `params` / `pendingParams`) and `user` override the file's
// bases key by key, with the program's field names in camelCase.

import { PublicKey } from '@solana/web3.js';
import { getOrderPositionPDA, getPendingOrderPDA } from '../utils/pda';
import { decodeLpPool, decodeLpPosition, decodeMarket, type LpPoolAccount, type MarketState } from '../utils/pool';
import { inOrderWindow } from '../utils/oracleAccount';
import { openThroughout } from '../utils/session';
import {
  boundCoversSize,
  clockBehindFeed,
  closeCommitCheck,
  defaultMaxCollateral,
  execDeadline,
  lpClaimCommitCheck,
  lpDepositCommitCheck,
  openCommitCheck,
  openReserve,
  orderTimes,
  targetTime,
  validatePrice,
  withinBand,
} from '../utils/orders';
import vectors from '../utils/orderVectors.json';

type Raw = Record<string, unknown>;
export type Expect = string | number | boolean | null | Record<string, string | number | boolean>;
export interface VectorFile {
  baseMarket: Raw;
  basePool: Raw & { params: Raw };
  baseUser: Raw;
  [section: string]: unknown;
}

const n = (x: unknown) => BigInt(String(x));

export function marketOf(file: VectorFile, over: Raw = {}): MarketState {
  return decodeMarket({ ...file.baseMarket, ...over });
}

export function poolOf(file: VectorFile, over: Raw = {}): LpPoolAccount {
  const base = file.basePool;
  const params = { ...base.params, ...((over.params as Raw) ?? {}) };
  const pendingParams = { ...base.params, ...((over.pendingParams as Raw) ?? {}) };
  return decodeLpPool({ ...base, ...over, params, pendingParams });
}

export function userOf(file: VectorFile, over: Raw = {}) {
  const u = { ...file.baseUser, ...over };
  return { collateralBalance: n(u.collateralBalance), houseEntryNotional: n(u.houseEntryNotional), pendingHouseNotional: n(u.pendingHouseNotional) };
}

const s = (x: bigint) => x.toString();
const err = (e: string) => ({ error: e });

/** The result each section's case evaluates to, in the file's `expect` shape. */
export const evaluate: Record<string, (c: Raw, f: VectorFile) => Expect> = {
  pdas: (c) => {
    const owner = new PublicKey(String(c.owner));
    const market = new PublicKey(String(c.market));
    return {
      order: getPendingOrderPDA(owner, market, n(c.nonce))[0].toBase58(),
      position: getOrderPositionPDA(owner, market, n(c.nonce))[0].toBase58(),
    };
  },
  targetTimes: (c) => {
    const t = targetTime(Number(c.tc), Number(c.pc), Number(c.minDelay), Number(c.lead));
    return t.ok ? { tStar: t.tStar } : err(t.reason);
  },
  clockBehindFeed: (c) => clockBehindFeed(Number(c.tc), Number(c.pc), Number(c.minDelay), Number(c.lead)),
  execDeadline: (c) => execDeadline(Number(c.tStar), Number(c.window)),
  orderTimes: (c, f) => {
    const t = orderTimes(marketOf(f, c.market as Raw), Number(c.tc), Number(c.pc));
    return t.ok ? { tStar: t.tStar, execDeadline: t.execDeadline } : err(t.reason);
  },
  orderWindow: (c) => {
    const w = inOrderWindow(Number(c.prev), Number(c.publish), Number(c.tStar), Number(c.window));
    return w.ok ? 'ok' : w.reason;
  },
  openThroughout: (c) => openThroughout(Number(c.schedule), Number(c.a), Number(c.b)),
  validatePrice: (c) => {
    const r = validatePrice(n(c.price), n(c.conf), Number(c.expo), { maxConfidenceBps: Number(c.maxConfidenceBps), minOraclePrice: n(c.minOraclePrice) });
    return r.ok ? { price: s(r.price) } : err(r.error);
  },
  band: (c) => withinBand(!!c.buy, n(c.acceptablePrice), n(c.mark)),
  coversSize: (c) => boundCoversSize(n(c.bound), n(c.size), n(c.mark)),
  openReserve: (c) => {
    const r = openReserve({ keeperFee: n(c.keeperFee) }, n(c.openFeeBps), !!c.isLong, n(c.size), n(c.leverage), n(c.acceptablePrice), n(c.maxCollateral));
    return r === null ? null : { bound: s(r.bound), openFee: s(r.openFee), reserved: s(r.reserved) };
  },
  defaultMaxCollateral: (c, f) => {
    const m = marketOf(f, c.market as Raw);
    const pool = poolOf(f, c.pool as Raw);
    const x = defaultMaxCollateral(m, pool, n(c.size), n(c.leverage), n(c.worstExec), Number(c.tStar), Number(c.deadline));
    return x === null ? null : s(x);
  },
  commitOpen: (c, f) => {
    const r = openCommitCheck(
      marketOf(f, c.market as Raw),
      poolOf(f, c.pool as Raw),
      userOf(f, c.user as Raw),
      {
        isLong: !!c.isLong,
        size: n(c.size),
        leverage: n(c.leverage),
        acceptablePrice: n(c.acceptablePrice),
        maxCollateral: n(c.maxCollateral),
      },
      Number(c.pc),
      n(c.mark),
      Number(c.tc)
    );
    return r.ok ? { tStar: r.tStar, execDeadline: r.execDeadline, bound: s(r.bound), reserved: s(r.reserved) } : err(r.error);
  },
  commitClose: (c, f) => {
    const p = c.position as Raw;
    const r = closeCommitCheck(
      marketOf(f, c.market as Raw),
      poolOf(f, c.pool as Raw),
      { isLong: !!p.isLong, size: n(p.size), status: p.status as 'open', closeOrderNonce: n(p.closeOrderNonce ?? 0) },
      userOf(f, c.user as Raw).collateralBalance,
      Number(c.pc),
      n(c.mark),
      Number(c.tc)
    );
    return r.ok ? { tStar: r.tStar, execDeadline: r.execDeadline, reserved: s(r.reserved) } : err(r.error);
  },
  lpDeposit: (c, f) => {
    const r = lpDepositCommitCheck(marketOf(f, c.market as Raw), poolOf(f, c.pool as Raw), userOf(f, c.user as Raw).collateralBalance, n(c.amount), Number(c.pc), Number(c.tc));
    return r.ok ? { tStar: r.tStar, execDeadline: r.execDeadline, reserved: s(r.reserved) } : err(r.error);
  },
  lpClaim: (c, f) => {
    const r = lpClaimCommitCheck(
      marketOf(f, c.market as Raw),
      poolOf(f, c.pool as Raw),
      decodeLpPosition(c.lpPosition as Raw),
      userOf(f, c.user as Raw).collateralBalance,
      Number(c.pc),
      Number(c.tc)
    );
    return r.ok ? { tStar: r.tStar, execDeadline: r.execDeadline, reserved: s(r.reserved) } : err(r.error);
  },
};

export const SECTIONS = Object.keys(evaluate);
export const orderVectors = vectors as unknown as VectorFile;
