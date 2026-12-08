import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, renderHook, waitFor } from '@testing-library/react';
import { PublicKey } from '@solana/web3.js';
import { productionPoolParams } from '../utils/pool';
import { writePriceUpdateV2 } from '../utils/oracleAccount';
import { useOrderStore } from '../stores/orderStore';
import { PERPS_CORE_PROGRAM_ID } from '../config/program';

// --- fakes -------------------------------------------------------------------
// Labelled 32-byte keys: web3.js cannot derive PDAs under jsdom.
const fakeKey = (label: string) => {
  const b = new Uint8Array(32);
  for (let i = 0; i < label.length; i++) b[i % 32] = (b[i % 32] * 31 + label.charCodeAt(i)) & 0xff;
  return new PublicKey(b);
};
const OWNER = fakeKey('owner');
const MARKET = fakeKey('market:OIL');
const POOL = fakeKey('pool');
const FEED = fakeKey('feed');
const OLD_FEED = fakeKey('feed-before-the-rotation');
const SYSVAR_CLOCK = new PublicKey('SysvarC1ock11111111111111111111111111111111');

vi.mock('../utils/pda', () => ({
  getLpPositionPDA: (p: PublicKey, o: PublicKey) => [fakeKey(`lp:${p.toBase58()}:${o.toBase58()}`)],
  getPendingOrderPDA: (o: PublicKey, m: PublicKey, n: bigint) => [fakeKey(`order:${o.toBase58()}:${m.toBase58()}:${n}`)],
  getUserAccountPDA: (o: PublicKey, m: PublicKey) => [fakeKey(`user:${o.toBase58()}:${m.toBase58()}`)],
  getVaultPDA: (m: PublicKey) => [fakeKey(`vault:${m.toBase58()}`)],
  getVaultTokenAccountPDA: (m: PublicKey) => [fakeKey(`vault_token:${m.toBase58()}`)],
  LP_CLASS_COMMON: 0,
}));
vi.mock('@solana/spl-token', () => ({ TOKEN_PROGRAM_ID: fakeKey('token'), getAssociatedTokenAddress: async () => fakeKey('ata') }));

const C6 = 1_000_000n;
const WEDNESDAY = 1_794_416_400;

let clock = WEDNESDAY;
let conf = 10_000n;
let market: Record<string, unknown>;
let chainPool: Record<string, unknown>;
let snapshot: Record<string, unknown>;
const sent: { name: string; args: unknown[]; accounts: Record<string, PublicKey> }[] = [];

const feedData = () =>
  writePriceUpdateV2({
    writeAuthority: new Uint8Array(32), feedId: new Uint8Array(32), price: 75_000_000n, conf, exponent: -6,
    publishTime: BigInt(clock - 2), prevPublishTime: BigInt(clock - 3), emaPrice: 75_000_000n, emaConf: 0n, postedSlot: 1n,
  });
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
      getAccountInfo: async (k: PublicKey) => (k.equals(SYSVAR_CLOCK) ? { data: clockData() } : k.equals(FEED) ? { data: feedData() } : null),
    },
  },
  methods,
  account: {
    market: { fetch: async () => market },
    lpPool: { fetchNullable: async () => chainPool },
    userAccount: { fetchNullable: async () => ({ orderNonce: 7n, collateralBalance: 10_000n * C6 }) },
    lpPosition: {
      fetchNullable: async () => ({
        shares: 10_000n * C6, pendingShares: 4_000n * C6, requestedValue: 3_900n * C6, unlockAt: BigInt(WEDNESDAY - 3_600), claimWindowSecs: 259_200n, claimNonce: 0n,
      }),
    },
    pendingOrder: { fetchNullable: async () => null },
  },
};

vi.mock('./usePerpsProgram', () => ({ usePerpsProgram: () => ({ program, publicKey: OWNER, connected: true }) }));
vi.mock('./useLpPool', () => ({ useLpPool: () => ({ data: snapshot, error: null, refresh: async () => {} }) }));

const { useVault } = await import('./useVault');
const { decodeLpPool, decodeMarket } = await import('../utils/pool');

const pool = (lpShares: bigint) => ({ cash: 1_000_000n * C6, lpShares, params: productionPoolParams(), pendingParams: productionPoolParams() });

beforeEach(() => {
  sent.length = 0;
  clock = WEDNESDAY;
  conf = 10_000n;
  market = {
    pythPriceFeed: FEED,
    collateralMint: fakeKey('usdc'),
    maxLeverage: 20_000,
    initialMarginRatio: 1_000,
    maintenanceMarginRatio: 500,
    takerFee: 5,
    maxOpenInterest: 10_000_000n * C6,
    sessionSchedule: 1,
    preCloseWindowSecs: 7_200,
    fundingInterval: 3_600,
    lastFundingTime: BigInt(WEDNESDAY - 60),
    minDelaySecs: 3,
    publishWindowSecs: 30,
    keeperFee: 100_000n,
  };
  chainPool = pool(1_000_000n * C6);
  snapshot = {
    marketAddress: MARKET,
    poolAddress: POOL,
    marketCollateralMint: fakeKey('usdc'),
    priceFeed: FEED,
    market: decodeMarket(market),
    pool: decodeLpPool(chainPool),
  };
  useOrderStore.getState().reset();
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.spyOn(console, 'warn').mockImplementation(() => {});
});

/** The hook once its LP position has loaded. */
async function vault() {
  const r = renderHook(() => useVault()).result;
  await waitFor(() => expect(r.current.lpPosition).not.toBeNull());
  return r;
}

describe('useVault reads the pool and the pinned feed fresh, not from the 15 s snapshot', () => {
  it('a snapshot from before the seed (no LPs) does not send an immediate deposit into a seeded pool', async () => {
    snapshot.pool = decodeLpPool(pool(0n));
    const r = await vault();
    await act(async () => {
      await r.current.deposit(100);
    });
    expect(sent.map((x) => x.name)).toEqual(['commitLpDeposit']);
  });

  it('a pool with no LPs on chain takes the seed deposit, whatever the snapshot says', async () => {
    chainPool = pool(0n);
    const r = await vault();
    await act(async () => {
      await r.current.deposit(100);
    });
    expect(sent.map((x) => x.name)).toEqual(['lpDeposit']);
  });

  it("after a feed rotation the deposit and the claim pass the market's current pinned feed", async () => {
    snapshot.priceFeed = OLD_FEED;
    const r = await vault();
    await act(async () => {
      await r.current.deposit(100);
      await r.current.withdraw();
    });
    expect(sent.map((x) => x.name)).toEqual(['commitLpDeposit', 'commitLpWithdraw']);
    for (const c of sent) expect(c.accounts.pythPriceFeed.equals(FEED), c.name).toBe(true);
  });

  it.each([
    ['too wide a confidence', () => (conf = 750_001n), 'OracleConfidenceTooWide'],
    ['a price below the floor', () => (market.minOraclePrice = 75_000_001n), 'OraclePriceBelowFloor'],
  ])('the claim refuses a pinned price with %s before signing, as commit_lp_withdraw does', async (_why, set, error) => {
    set();
    snapshot.market = decodeMarket(market);
    const r = await vault();
    let caught: unknown;
    await act(async () => {
      await r.current.withdraw().catch((e) => (caught = e));
    });
    expect(String((caught as Error)?.message)).toMatch(error === 'OracleConfidenceTooWide' ? /confidence/i : /minimum price|floor/i);
    expect(sent).toHaveLength(0);
    // A deposit order reads no price (commit_lp_deposit): it still commits
    await act(async () => {
      await r.current.deposit(100);
    });
    expect(sent.map((x) => x.name)).toEqual(['commitLpDeposit']);
  });
});
