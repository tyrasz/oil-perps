import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { act, render, screen, fireEvent } from '@testing-library/react';
import { decodeLpPool, decodeMarket, productionPoolParams } from '../utils/pool';
import { EMPTY_POOL_STATE } from '../utils/poolMath';
import { useOrderStore, type TrackedOrder } from '../stores/orderStore';
import { useMarketStore } from '../stores/marketStore';

const C6 = 1_000_000n;
const WEDNESDAY = 1_794_416_400;
const FRIDAY_CLOSE = 1_794_607_200;

const marketRaw = {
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
};
let m = decodeMarket(marketRaw);
const pool = { ...decodeLpPool({}), ...EMPTY_POOL_STATE, cash: 1_000_000n * C6, lpShares: 1_000_000n * C6, params: productionPoolParams() };
let balance = 10_000;

const commitOpen = vi.fn();
const cancelOrder = vi.fn(async () => 'sig');
// Stable across renders, as the hook's useCallback is
const checkMarketExists = async () => true;
const clearError = () => {};
vi.mock('@solana/wallet-adapter-react', () => ({ useWallet: () => ({ connected: true, publicKey: { toBase58: () => 'owner' } }) }));
vi.mock('../hooks/useTrading', () => ({
  COMMIT_SLACK_SECS: 5,
  useTrading: () => ({ commitOpen, cancelOrder, checkMarketExists, isLoading: false, error: null, clearError }),
}));
vi.mock('../hooks/usePositions', () => ({
  usePositions: () => ({ userAccount: { collateralBalance: balance, houseEntryNotional: 0, pendingHouseNotional: 0 } }),
}));
vi.mock('../hooks/useOnChainMarket', () => ({
  useOnChainMarket: () => ({
    marketData: { maxLeverage: 20_000, initialMarginRatio: 1_000, weekendInitialMarginRatio: 2_000, maintenanceMarginRatio: 500, weekendMaintenanceMarginRatio: 1_000, isPaused: m.isPaused, sessionSchedule: 1, preCloseWindowSecs: 7_200, settlementPrice: 0 },
  }),
}));
vi.mock('../hooks/useLpPool', () => ({ useLpPool: () => ({ data: { market: m, pool } }) }));
vi.mock('./SessionNotice', () => ({ SessionNotice: () => null }));

const { OrderEntry } = await import('./OrderEntry');

let now = WEDNESDAY;
beforeEach(() => {
  vi.clearAllMocks();
  now = WEDNESDAY;
  vi.spyOn(Date, 'now').mockImplementation(() => now * 1000);
  m = decodeMarket(marketRaw);
  balance = 10_000;
  useOrderStore.getState().reset();
  useMarketStore.getState().setMarket('OIL', { commodity: 'OIL', price: 75 } as never);
  useMarketStore.getState().setSelectedLeverage(10);
});
afterEach(() => {
  vi.restoreAllMocks();
});

const order = (over: Partial<TrackedOrder> = {}): TrackedOrder => ({
  address: 'order1',
  owner: 'owner',
  market: 'market',
  commodity: 'OIL',
  kind: 'open',
  position: 'pos1',
  nonce: '8',
  isLong: true,
  size: 100n * C6,
  acceptablePrice: 75_400_000n,
  maxCollateral: 837n * C6,
  reserved: 841_400_000n,
  keeperFee: 100_000n,
  committedAt: WEDNESDAY,
  targetTime: WEDNESDAY + 3,
  execDeadline: WEDNESDAY + 48,
  submittedAtMs: WEDNESDAY * 1000,
  phase: 'committed',
  ...over,
});

/** Render, letting the market check settle inside act. */
const show = async () => {
  await act(async () => {
    render(<OrderEntry />);
  });
};
const enterSize = (x: string) => fireEvent.change(screen.getByPlaceholderText('0.00'), { target: { value: x } });
const button = () => screen.getByText(/^(Long|Short) OIL$|^Insufficient Collateral$|^Market Paused$|^Invalid Size$/) as HTMLButtonElement;

describe('OrderEntry', () => {
  it('shows what the commit reserves: worst price, max collateral, open fee, keeper fee', async () => {
    await show();
    enterSize('100');
    expect(screen.getByText('Worst Price')).toBeTruthy();
    expect(screen.getByText('Max Collateral')).toBeTruthy();
    expect(screen.getByText('Keeper Fee')).toBeTruthy();
    expect(screen.getByText('$0.10')).toBeTruthy();
    expect(screen.getByText('Reserved Now')).toBeTruthy();
    expect(screen.getByText('Expected Fill')).toBeTruthy();
    // No Limit tab: orders are market commits bounded by the worst price
    expect(screen.queryByText('Limit')).toBeNull();
    expect(button().disabled).toBe(false);
  });

  it('compares the reserve, not the margin, with the free balance', async () => {
    // 100 OIL at 10x: margin ≈ $753, but the reserve with the max collateral is ≈ $841
    balance = 800;
    await show();
    enterSize('100');
    expect(screen.getByText('Insufficient Collateral')).toBeTruthy();
    expect(button().disabled).toBe(true);
    expect(screen.getByText(/this order reserves \$84\d\.\d\d/)).toBeTruthy();
  });

  it('is disabled while the market is paused', async () => {
    m = { ...m, isPaused: true };
    await show();
    enterSize('1');
    expect(screen.getByText('Market Paused')).toBeTruthy();
    expect(button().disabled).toBe(true);
    expect(screen.getByText(/new positions and LP deposits are refused/)).toBeTruthy();
  });

  it('is disabled when the fill time falls in the close', async () => {
    now = FRIDAY_CLOSE - 4;
    await show();
    enterSize('1');
    expect(screen.getByText(/closes before this order's fill time/)).toBeTruthy();
    expect(button().disabled).toBe(true);
  });

  it('commits with the bounds shown and follows the order to its outcome', async () => {
    commitOpen.mockImplementation(async () => {
      const o = order();
      useOrderStore.getState().track(o);
      return { signature: 'sig', order: o };
    });
    await show();
    enterSize('100');
    await act(async () => {
      fireEvent.click(button());
    });
    const [side, size, lev, opts] = commitOpen.mock.calls[0];
    expect([side, size, lev]).toEqual(['long', 100, 10]);
    expect(opts.acceptablePrice > 75n * C6 && opts.maxCollateral > 750n * C6).toBe(true);
    expect(screen.getByText(/Open long: waiting for fill/)).toBeTruthy();

    // 30 s on: still executable until its deadline, which the notice gives
    act(() => useOrderStore.getState().setPhase('order1', 'awaitingKeeper'));
    expect(screen.getByText(/still waiting for a keeper to execute it; cancel available at \d\d:\d\d:\d\d/)).toBeTruthy();

    act(() => useOrderStore.getState().setPhase('order1', 'expired'));
    fireEvent.click(screen.getByText('Cancel order'));
    expect(cancelOrder).toHaveBeenCalled();

    act(() =>
      useOrderStore.getState().resolve('order1', {
        outcome: 'notFilled', kind: 'open', reason: 'SlippageExceeded', traderCaused: true, keeperFee: 100_000n, refund: 841_300_000n,
        execPrice: 76_000_000n, oraclePrice: 76_000_000n, publishTime: WEDNESDAY + 3,
      })
    );
    expect(screen.getByText(/Not filled: the price at the fill time \(\$76\.00\) was past your worst price\. Keeper fee \$0\.10 charged/)).toBeTruthy();
  });

  it('shows a fill', async () => {
    commitOpen.mockImplementation(async () => {
      const o = order();
      useOrderStore.getState().track(o);
      return { signature: 'sig', order: o };
    });
    await show();
    enterSize('100');
    await act(async () => {
      fireEvent.click(button());
    });
    act(() =>
      useOrderStore.getState().resolve('order1', { outcome: 'filled', kind: 'open', fillPrice: 75_000_000n, execPrice: 75_100_000n, publishTime: 1, keeperFee: 100_000n, refund: 87n * C6 })
    );
    expect(screen.getByText(/Open long: Filled at \$75\.10/)).toBeTruthy();
  });
});
