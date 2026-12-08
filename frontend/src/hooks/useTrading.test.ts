import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import { PublicKey } from '@solana/web3.js';
import { productionPoolParams } from '../utils/pool';
import { writePriceUpdateV2 } from '../utils/oracleAccount';
import { useOrderStore } from '../stores/orderStore';
import { PERPS_CORE_PROGRAM_ID } from '../config/program';

// --- fakes -------------------------------------------------------------------
// Addresses are labelled 32-byte keys: web3.js cannot derive PDAs under
// jsdom, and the test only needs to see which seeds each account came from.
const fakeKey = (label: string) => {
  const b = new Uint8Array(32);
  for (let i = 0; i < label.length; i++) b[i % 32] = (b[i % 32] * 31 + label.charCodeAt(i)) & 0xff;
  return new PublicKey(b);
};
const OWNER = fakeKey('owner');
const MARKET = fakeKey('market:OIL');
const FEED = fakeKey('feed');
const POSITION = fakeKey('position-account');

vi.mock('../utils/pda', () => ({
  getCommodityMarket: (id: string) => fakeKey(`market:${id}`),
  commodityForMarket: () => 'OIL',
  getUserAccountPDA: (o: PublicKey, m: PublicKey) => [fakeKey(`user:${o.toBase58()}:${m.toBase58()}`)],
  getLpPoolPDA: (m: PublicKey) => [fakeKey(`pool:${m.toBase58()}`)],
  getVaultPDA: (m: PublicKey) => [fakeKey(`vault:${m.toBase58()}`)],
  getVaultTokenAccountPDA: (m: PublicKey) => [fakeKey(`vault_token:${m.toBase58()}`)],
  getUserReferralPDA: (o: PublicKey) => [fakeKey(`user_referral:${o.toBase58()}`)],
  getPendingOrderPDA: (o: PublicKey, m: PublicKey, n: bigint) => [fakeKey(`order:${o.toBase58()}:${m.toBase58()}:${n}`)],
  getOrderPositionPDA: (o: PublicKey, m: PublicKey, n: bigint) => [fakeKey(`oposition:${o.toBase58()}:${m.toBase58()}:${n}`)],
  isProgramAccount: (i: unknown) => !!i,
}));

const C6 = 1_000_000n;
const WEDNESDAY = 1_794_416_400;
const FRIDAY_CLOSE = 1_794_607_200;

let clock = WEDNESDAY;
let feedPublish = WEDNESDAY - 2;
let feedConf = 10_000n;
let market: Record<string, unknown>;
let userAccount: Record<string, unknown> | null;
let position: Record<string, unknown>;
let userReferral: Record<string, unknown> | null;
const sent: { name: string; args: unknown[]; accounts: Record<string, PublicKey> }[] = [];

function feedData(): Uint8Array {
  return writePriceUpdateV2({
    writeAuthority: new Uint8Array(32),
    feedId: new Uint8Array(32),
    price: 75_000_000n,
    conf: feedConf,
    exponent: -6,
    publishTime: BigInt(feedPublish),
    prevPublishTime: BigInt(feedPublish - 1),
    emaPrice: 75_000_000n,
    emaConf: 0n,
    postedSlot: 1n,
  });
}
const clockData = () => {
  const d = new Uint8Array(40);
  new DataView(d.buffer).setBigInt64(32, BigInt(clock), true);
  return d;
};

const methods = new Proxy(
  {},
  {
    get: (_t, name: string) =>
      (...args: unknown[]) => {
        const call = { name, args, accounts: {} as Record<string, PublicKey> };
        const builder = {
          accounts: (a: Record<string, PublicKey>) => ((call.accounts = a), builder),
          preInstructions: () => builder,
          instruction: async () => ({ name }),
          rpc: async () => {
            sent.push(call);
            return `sig-${name}`;
          },
        };
        return builder;
      },
  }
);

const program = {
  programId: PERPS_CORE_PROGRAM_ID,
  provider: {
    connection: {
      getMultipleAccountsInfo: async (keys: PublicKey[]) =>
        keys.map((k) => (k.equals(FEED) ? { data: feedData() } : { data: clockData() })),
    },
  },
  methods,
  account: {
    market: { fetch: async () => market },
    lpPool: {
      fetch: async () => ({ cash: 1_000_000n * C6, lpShares: 1_000_000n * C6, params: productionPoolParams(), pendingParams: productionPoolParams() }),
    },
    userAccount: { fetchNullable: async () => userAccount },
    position: { fetch: async () => position },
    userReferral: { fetchNullable: async () => userReferral },
    pendingOrder: { fetchNullable: async () => null },
  },
};

vi.mock('./usePerpsProgram', () => ({ usePerpsProgram: () => ({ program, publicKey: OWNER, connected: true }) }));
vi.mock('@solana/wallet-adapter-react', () => ({
  useConnection: () => ({ connection: { getAccountInfo: async () => ({ owner: PERPS_CORE_PROGRAM_ID, data: { length: 100 } }) } }),
}));

const { useTrading } = await import('./useTrading');
const { useMarketStore } = await import('../stores/marketStore');

beforeEach(() => {
  sent.length = 0;
  clock = WEDNESDAY;
  feedPublish = WEDNESDAY - 2;
  feedConf = 10_000n;
  market = {
    pythPriceFeed: FEED,
    maxLeverage: 20_000,
    initialMarginRatio: 1_000,
    maintenanceMarginRatio: 500,
    takerFee: 5,
    maxOpenInterest: 10_000_000n * C6,
    sessionSchedule: 1,
    preCloseWindowSecs: 7_200,
    weekendInitialMarginRatio: 2_000,
    weekendMaintenanceMarginRatio: 1_000,
    fundingInterval: 3_600,
    minDelaySecs: 3,
    publishWindowSecs: 30,
    keeperFee: 100_000n,
    // A market-wide fill counter: never an order's seed
    totalPositions: 99n,
  };
  userAccount = { orderNonce: 7n, collateralBalance: 10_000n * C6, houseEntryNotional: 0n, pendingHouseNotional: 0n };
  position = { market: MARKET, side: { long: {} }, status: { open: {} }, size: 100n * C6, closeOrderNonce: 0n };
  userReferral = null;
  useOrderStore.getState().reset();
  useMarketStore.getState().setMarket('OIL', { commodity: 'OIL', price: 75 } as never);
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.spyOn(console, 'warn').mockImplementation(() => {});
});

const hook = () => renderHook(() => useTrading()).result;
const nonceKey = (prefix: string, n: number) => fakeKey(`${prefix}:${OWNER.toBase58()}:${MARKET.toBase58()}:${n}`);

describe('commitOpen', () => {
  it('seeds the order and its Position by the next order nonce, with both bounds set', async () => {
    const r = hook();
    await act(async () => {
      await r.current.commitOpen('long', 100, 10);
    });
    const c = sent.find((x) => x.name === 'commitOrder')!;
    expect(c).toBeDefined();
    expect(c.accounts.order.equals(nonceKey('order', 8))).toBe(true);
    expect(c.accounts.position.equals(nonceKey('oposition', 8))).toBe(true);
    expect(Object.values(c.accounts).some((k) => k.equals(nonceKey('oposition', 99)) || k.equals(nonceKey('order', 99)))).toBe(false);
    expect(c.accounts.pythPriceFeed.equals(FEED)).toBe(true);
    const p = c.args[0] as Record<string, { toString(): string } | number>;
    expect(p.nonce.toString()).toBe('8');
    expect([p.side, p.leverage, p.size.toString()]).toEqual([0, 10_000, (100n * C6).toString()]);
    // Never 0: the program requires a price bound and a margin bound
    expect(BigInt(p.acceptablePrice.toString()) > 75n * C6).toBe(true);
    expect(BigInt(p.maxCollateral.toString()) > 750n * C6).toBe(true);
    // Tracked until its outcome, from the commit's own times when the account read fails
    const tracked = Object.values(useOrderStore.getState().orders);
    expect(tracked).toHaveLength(1);
    expect(tracked[0]).toMatchObject({ kind: 'open', nonce: '8', targetTime: WEDNESDAY + 3, execDeadline: WEDNESDAY + 48, phase: 'committed' });
  });

  it('refuses locally when the account has nothing to reserve, sending nothing', async () => {
    userAccount = null;
    const r = hook();
    let caught: unknown;
    await act(async () => {
      await r.current.commitOpen('long', 100, 10).catch((e) => (caught = e));
    });
    expect((caught as { programError?: string }).programError).toBe('InsufficientCollateral');
    expect(sent).toHaveLength(0);
  });

  it.each([
    ['the market is paused', () => (market.isPaused = true), 'MarketPaused'],
    ['the clock is behind the feed', () => (feedPublish = WEDNESDAY + 4), 'ClockBehindFeed'],
    ["t* falls after the weekly close", () => ((clock = FRIDAY_CLOSE - 3), (feedPublish = FRIDAY_CLOSE - 4)), 'MarketClosed'],
    ['a params change is due before the deadline', () => undefined, 'PoolParamsChangePending'],
    ['a feed rotation is due before the deadline', () => (market.pendingOracleAt = WEDNESDAY + 10), 'OracleChangePending'],
    // The pinned price as read_pinned_anchor checks it: before the times and the rules
    ['the pinned price is too uncertain', () => ((feedConf = 750_001n), (feedPublish = WEDNESDAY + 4)), 'OracleConfidenceTooWide'],
    ['the pinned price is below the floor', () => ((market.minOraclePrice = 75_000_001n), (market.pendingOracleAt = WEDNESDAY + 10)), 'OraclePriceBelowFloor'],
    // ... but after the market's constraints
    ['the market is paused and the pinned price too uncertain', () => ((market.isPaused = true), (feedConf = 750_001n)), 'MarketPaused'],
  ])('refuses locally, before signing, when %s', async (_why, set, error) => {
    set();
    if (error === 'PoolParamsChangePending') {
      program.account.lpPool.fetch = async () => ({
        cash: 1_000_000n * C6, lpShares: 1_000_000n * C6, params: productionPoolParams(), pendingParams: productionPoolParams(), pendingParamsAt: BigInt(WEDNESDAY + 20),
      } as never);
    }
    const r = hook();
    let caught: unknown;
    await act(async () => {
      await r.current.commitOpen('long', 100, 10).catch((e) => (caught = e));
    });
    expect((caught as { programError?: string }).programError).toBe(error);
    expect(sent.filter((x) => x.name === 'commitOrder')).toHaveLength(0);
    program.account.lpPool.fetch = async () => ({ cash: 1_000_000n * C6, lpShares: 1_000_000n * C6, params: productionPoolParams(), pendingParams: productionPoolParams() });
  });
});

describe('commitClose', () => {
  it('commits a close with no token or referral-reward accounts', async () => {
    const r = hook();
    await act(async () => {
      await r.current.commitClose(POSITION.toBase58(), { markPrice: 75 });
    });
    const c = sent.find((x) => x.name === 'commitClose')!;
    expect(Object.keys(c.accounts).sort()).toEqual(
      ['lpPool', 'market', 'order', 'owner', 'position', 'pythPriceFeed', 'referralCode', 'systemProgram', 'userAccount', 'userReferral'].sort()
    );
    expect(c.accounts.order.equals(nonceKey('order', 8))).toBe(true);
    expect(c.accounts.userReferral.equals(fakeKey(`user_referral:${OWNER.toBase58()}`))).toBe(true);
    // No UserReferral: the optional code is absent (the program id)
    expect(c.accounts.referralCode.equals(PERPS_CORE_PROGRAM_ID)).toBe(true);
    const p = c.args[0] as Record<string, { toString(): string }>;
    // A long's close sells: bounded below the quote, never 0
    expect(BigInt(p.acceptablePrice.toString()) > 0n && BigInt(p.acceptablePrice.toString()) < 75n * C6).toBe(true);
    expect(Object.values(useOrderStore.getState().orders)[0]).toMatchObject({ kind: 'close', position: POSITION.toBase58() });
  });

  it("passes the code the owner's referral names", async () => {
    const code = fakeKey('code');
    userReferral = { referralCode: code };
    const r = hook();
    await act(async () => {
      await r.current.commitClose(POSITION.toBase58(), { markPrice: 75 });
    });
    expect(sent.find((x) => x.name === 'commitClose')!.accounts.referralCode.equals(code)).toBe(true);
  });

  it('closes a settled position at once with close_settled_position', async () => {
    market.settlementPrice = 80n * C6;
    market.isPaused = true;
    const r = hook();
    let res: unknown;
    await act(async () => {
      res = await r.current.commitClose(POSITION.toBase58());
    });
    expect(res).toMatchObject({ settled: true, signature: 'sig-closeSettledPosition' });
    expect(sent.map((x) => x.name)).toEqual(['closeSettledPosition']);
    expect(sent[0].accounts.positionOwner.equals(OWNER)).toBe(true);
  });

  it.each([
    ['too uncertain', () => (feedConf = 750_001n), 'OracleConfidenceTooWide'],
    ['below the floor', () => (market.minOraclePrice = 75_000_001n), 'OraclePriceBelowFloor'],
  ])('refuses a close at a pinned price %s before signing, as commit_close does', async (_why, set, error) => {
    set();
    const r = hook();
    let caught: unknown;
    await act(async () => {
      await r.current.commitClose(POSITION.toBase58(), { markPrice: 75 }).catch((e) => (caught = e));
    });
    expect((caught as { programError?: string }).programError).toBe(error);
    expect(sent).toHaveLength(0);
  });

  it('closes a settled position whatever the pinned price (close_settled_position reads none)', async () => {
    market.settlementPrice = 80n * C6;
    market.isPaused = true;
    feedConf = 750_001n;
    const r = hook();
    await act(async () => {
      await r.current.commitClose(POSITION.toBase58());
    });
    expect(sent.map((x) => x.name)).toEqual(['closeSettledPosition']);
  });

  it('refuses a close-pending position before signing', async () => {
    position.closeOrderNonce = 5n;
    const r = hook();
    let caught: unknown;
    await act(async () => {
      await r.current.commitClose(POSITION.toBase58(), { markPrice: 75 }).catch((e) => (caught = e));
    });
    expect((caught as { programError?: string }).programError).toBe('ClosePending');
    expect(sent).toHaveLength(0);
  });
});

describe('cancelOrder', () => {
  it('cancels opens and closes with cancel_expired and LP orders with cancel_expired_lp', async () => {
    const r = hook();
    const order = { address: fakeKey('o').toBase58(), owner: OWNER.toBase58(), market: MARKET.toBase58(), position: POSITION.toBase58() };
    await act(async () => {
      await r.current.cancelOrder({ ...order, kind: 'open' });
      await r.current.cancelOrder({ ...order, kind: 'lpDeposit' });
    });
    expect(sent.map((x) => x.name)).toEqual(['cancelExpired', 'cancelExpiredLp']);
    expect(sent[0].accounts.position.equals(POSITION)).toBe(true);
    expect(sent[1].accounts.lpPosition.equals(POSITION)).toBe(true);
    expect(sent[0].accounts.signer.equals(OWNER)).toBe(true);
  });
});
