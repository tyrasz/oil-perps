import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import { useTriggerOrderStore } from '../stores/triggerOrderStore';
import { useMarketStore } from '../stores/marketStore';
import { useOrderStore, type TrackedOrder } from '../stores/orderStore';
import type { Position } from '../types';

const C6 = 1_000_000n;
const long: Position = {
  address: 'pos1',
  owner: 'owner',
  commodity: 'OIL',
  side: 'long',
  size: 100,
  collateral: 750,
  entryPrice: 75,
  leverage: 10,
  unrealizedPnl: 0,
  marginRatio: 10,
  openedAt: 1,
  closeBlockedReason: null,
};
let positions: Position[] = [long];

const commitClose = vi.fn();
vi.mock('./useTrading', () => ({ useTrading: () => ({ commitClose }) }));
vi.mock('./usePositions', () => ({ usePositions: () => ({ positions }) }));

const { useTriggerOrderMonitor } = await import('./useTriggerOrderMonitor');

const closeOrder = (triggerId: string): TrackedOrder => ({
  address: 'close1',
  owner: 'owner',
  market: 'market',
  commodity: 'OIL',
  kind: 'close',
  position: 'pos1',
  nonce: '9',
  isLong: true,
  size: 100n * C6,
  acceptablePrice: 79n * C6,
  maxCollateral: 0n,
  reserved: 100_000n,
  keeperFee: 100_000n,
  committedAt: 1,
  targetTime: 4,
  execDeadline: 49,
  submittedAtMs: Date.now(),
  phase: 'committed',
  triggerId,
});

let tpId = '';
beforeEach(() => {
  vi.useFakeTimers();
  vi.clearAllMocks();
  positions = [long];
  useOrderStore.getState().reset();
  useTriggerOrderStore.setState({ triggerOrders: [], priceAlerts: [] });
  tpId = useTriggerOrderStore.getState().addTriggerOrder({ positionAddress: 'pos1', type: 'take_profit', triggerPrice: 80, closePercent: 100 });
  useMarketStore.getState().setMarket('OIL', { commodity: 'OIL', price: 81 } as never);
  commitClose.mockImplementation(async (_p: string, opts: { triggerId: string }) => {
    const o = closeOrder(opts.triggerId);
    useOrderStore.getState().track(o);
    return { signature: 'sig', order: o };
  });
  vi.spyOn(console, 'error').mockImplementation(() => {});
});
afterEach(() => {
  vi.useRealTimers();
});

const status = () => useTriggerOrderStore.getState().triggerOrders.find((t) => t.id === tpId)!.status;
const tick = async (ms = 1_000) => {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
};

describe('useTriggerOrderMonitor', () => {
  it('commits a bounded close and marks the trigger triggered only once it fills', async () => {
    renderHook(() => useTriggerOrderMonitor());
    await tick();
    expect(commitClose).toHaveBeenCalledWith('pos1', { markPrice: 81, trigger: true, triggerId: tpId });
    expect(status()).toBe('pending');
    // While its close is pending, nothing is committed again
    await tick(3_000);
    expect(commitClose).toHaveBeenCalledTimes(1);

    act(() =>
      useOrderStore.getState().resolve('close1', { outcome: 'filled', kind: 'close', fillPrice: 81n * C6, execPrice: 81n * C6, publishTime: 4, keeperFee: 100_000n, refund: 0n })
    );
    await tick();
    expect(status()).toBe('triggered');
  });

  it('puts the trigger back to active after a backoff when the close does not fill', async () => {
    renderHook(() => useTriggerOrderMonitor());
    await tick();
    expect(status()).toBe('pending');
    act(() =>
      useOrderStore.getState().resolve('close1', {
        outcome: 'notFilled', kind: 'close', reason: 'SlippageExceeded', traderCaused: true, keeperFee: 100_000n, refund: 0n, execPrice: 78n * C6, oraclePrice: 78n * C6, publishTime: 4,
      })
    );
    await tick();
    expect(status()).toBe('active');
    // Each price-bound miss costs the keeper fee: the next try waits
    await tick(5_000);
    expect(commitClose).toHaveBeenCalledTimes(1);
    await tick(6_000);
    expect(commitClose).toHaveBeenCalledTimes(2);
  });

  it('skips a position whose close is already pending', async () => {
    positions = [{ ...long, closePending: true, closeBlockedReason: 'Close pending' }];
    renderHook(() => useTriggerOrderMonitor());
    await tick(3_000);
    expect(commitClose).not.toHaveBeenCalled();
    expect(status()).toBe('active');

    positions = [long];
    useOrderStore.getState().track({ ...closeOrder('manual'), triggerId: undefined });
    renderHook(() => useTriggerOrderMonitor());
    await tick(3_000);
    expect(commitClose).not.toHaveBeenCalled();
  });

  it('keeps a refused commit active and retries later', async () => {
    commitClose.mockRejectedValueOnce(new Error('rpc'));
    renderHook(() => useTriggerOrderMonitor());
    await tick();
    expect(status()).toBe('active');
    await tick(11_000);
    expect(commitClose).toHaveBeenCalledTimes(2);
    expect(status()).toBe('pending');
  });
});
