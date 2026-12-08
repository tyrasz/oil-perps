import { describe, it, expect, vi, beforeEach } from 'vitest';
import { PublicKey } from '@solana/web3.js';
import { useOrderStore } from '../stores/orderStore';
import { pollOrdersOnce, trackedFromAccount, type OrderPollDeps, type RawPendingOrder } from './usePendingOrders';

// web3.js cannot derive PDAs under jsdom; the tests only need a commodity name
vi.mock('../utils/pda', () => ({ commodityForMarket: () => 'OIL' }));

const key = (n: number) => new PublicKey(new Uint8Array(32).fill(n));
const T = 1_794_416_400;
const ORDER = key(9).toBase58();

/** A PendingOrder account committed at T: t* T + 3, deadline T + 48. */
const account = (): RawPendingOrder => ({
  owner: key(1),
  market: key(2),
  kind: { open: {} },
  side: { long: {} },
  nonce: 1,
  size: 10_000_000,
  position: key(3),
  acceptablePrice: 75_750_000,
  maxCollateral: 160_000_000,
  reserved: 160_475_000,
  keeperFee: 100_000,
  committedAt: T,
  targetTime: T + 3,
  execDeadline: T + 48,
});

/** One poll at cluster time `now`, the order still on chain; browser time `nowMs`. */
const pollAt = (now: number, nowMs: number) => {
  const deps: OrderPollDeps = { exists: async (a) => a.map(() => true), clusterNow: async () => now, outcome: async () => null, nowMs: () => nowMs };
  return pollOrdersOnce(deps);
};

describe('pending order phases after a reload', () => {
  beforeEach(() => useOrderStore.getState().reset());

  it('an order found 20 s after its commit awaits a keeper 30 s after the commit, not 30 s after it was found', async () => {
    // Found by discovery 20 s after its commit (a reload): browser time "now"
    const foundMs = 5_000_000;
    useOrderStore.getState().track(trackedFromAccount(ORDER, account(), foundMs));
    await pollAt(T + 20, foundMs);
    expect(useOrderStore.getState().orders[ORDER].phase).toBe('committed');
    // 30 s after the commit by the cluster clock, though only 10 s after it was found
    await pollAt(T + 30, foundMs + 10_000);
    expect(useOrderStore.getState().orders[ORDER].phase).toBe('awaitingKeeper');
    await pollAt(T + 48, foundMs + 28_000);
    expect(useOrderStore.getState().orders[ORDER].phase).toBe('expired');
  });

  it('rediscovery (every 30 s) keeps the phase the poll moved a live order to', async () => {
    const t0 = 5_000_000;
    const store = useOrderStore.getState();
    store.track({ ...trackedFromAccount(ORDER, account(), t0), signature: 'commit-sig' });
    await pollAt(T + 31, t0 + 31_000);
    expect(useOrderStore.getState().orders[ORDER].phase).toBe('awaitingKeeper');
    // Discovery re-reads the account, as `committed`
    useOrderStore.getState().track(trackedFromAccount(ORDER, account(), t0 + 32_000));
    expect(useOrderStore.getState().orders[ORDER].phase).toBe('awaitingKeeper');
    await pollAt(T + 48, t0 + 48_000);
    useOrderStore.getState().track(trackedFromAccount(ORDER, account(), t0 + 49_000));
    const o = useOrderStore.getState().orders[ORDER];
    // Still expired (its Cancel button stays), with the commit's signature and send time
    expect([o.phase, o.signature, o.submittedAtMs]).toEqual(['expired', 'commit-sig', t0]);
    // A resolved order keeps its outcome
    useOrderStore.getState().resolve(ORDER, { outcome: 'resolved', kind: 'open', filled: true });
    useOrderStore.getState().track(trackedFromAccount(ORDER, account(), t0 + 50_000));
    expect(useOrderStore.getState().orders[ORDER].phase).toBe('resolved');
  });
});
