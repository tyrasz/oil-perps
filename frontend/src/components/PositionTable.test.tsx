import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, render, screen, fireEvent } from '@testing-library/react';
import { useOrderStore, type TrackedOrder } from '../stores/orderStore';
import type { Position } from '../types';

const C6 = 1_000_000n;
const T = 1_794_416_400;

const long: Position = {
  address: 'pos1',
  owner: 'owner',
  commodity: 'OIL',
  side: 'long',
  size: 100,
  collateral: 750,
  entryPrice: 75,
  openedPrice: 75,
  leverage: 10,
  unrealizedPnl: 0,
  marginRatio: 10,
  openedAt: 1,
  markPrice: 75,
  liquidationThreshold: 5,
  closeBlockedReason: null,
};
let positions: Position[] = [];

const commitClose = vi.fn();
const cancelOrder = vi.fn(async () => 'sig');
const clearError = () => {};
const getExplorerUrl = (s: string) => `https://x/${s}`;
vi.mock('../hooks/usePositions', () => ({ usePositions: () => ({ positions }) }));
vi.mock('../hooks/useTrading', () => ({
  useTrading: () => ({ commitClose, cancelOrder, addMargin: vi.fn(), error: null, clearError, getExplorerUrl, isLoading: false }),
}));
vi.mock('./TpSlManager', () => ({ TpSlManager: () => null }));

const { PositionTable } = await import('./PositionTable');

const order = (over: Partial<TrackedOrder> = {}): TrackedOrder => ({
  address: 'close1',
  owner: 'owner',
  market: 'market',
  commodity: 'OIL',
  kind: 'close',
  position: 'pos1',
  nonce: '9',
  isLong: true,
  size: 100n * C6,
  acceptablePrice: 74_600_000n,
  maxCollateral: 0n,
  reserved: 100_000n,
  keeperFee: 100_000n,
  committedAt: T,
  targetTime: T + 3,
  execDeadline: T + 48,
  submittedAtMs: T * 1000,
  phase: 'committed',
  ...over,
});

beforeEach(() => {
  vi.clearAllMocks();
  positions = [long];
  useOrderStore.getState().reset();
});

const closeButton = () => screen.getAllByRole('button').find((b) => /^(Close|Closing…|\.\.\.)$/.test(b.textContent ?? '')) as HTMLButtonElement;

describe('PositionTable', () => {
  it('commits a close and reports the fill credited to the collateral balance', async () => {
    commitClose.mockImplementation(async () => {
      const o = order();
      useOrderStore.getState().track(o);
      return { signature: 'sig', order: o };
    });
    render(<PositionTable />);
    await act(async () => {
      fireEvent.click(closeButton());
    });
    expect(commitClose).toHaveBeenCalledWith('pos1', { markPrice: 75 });
    expect(screen.getByText(/Close submitted: it fills at the first price published at or after/)).toBeTruthy();
    // The order it committed makes the position close-pending
    expect(screen.getByText('Close pending')).toBeTruthy();
    expect(closeButton().disabled).toBe(true);
    expect(screen.getByText(/Close long: waiting for fill/)).toBeTruthy();

    act(() =>
      useOrderStore.getState().resolve('close1', {
        outcome: 'filled', kind: 'close', fillPrice: 80n * C6, execPrice: 79_900_000n, publishTime: T + 3, keeperFee: 100_000n, refund: 100_000n, payout: 1_240n * C6,
      })
    );
    expect(screen.getByText('Close long: Closed at $79.90; $1,239.90 credited to your collateral balance. Keeper fee $0.10.')).toBeTruthy();
    expect(screen.queryByText('Close pending')).toBeNull();
  });

  it('shows the close-pending badge of a position closing on chain, with Close disabled', () => {
    positions = [{ ...long, closePending: true, closeBlockedReason: 'Close pending' }];
    render(<PositionTable />);
    expect(screen.getByText('Close pending')).toBeTruthy();
    expect(closeButton().disabled).toBe(true);
    expect(closeButton().title).toBe('A close order is already pending');
  });

  it('shows an opening position without PnL, outside the liquidation alert', () => {
    positions = [];
    useOrderStore.getState().track(order({ address: 'open1', kind: 'open', position: 'opos1', reserved: 841_400_000n }));
    render(<PositionTable />);
    expect(screen.queryByText('No open positions')).toBeNull();
    expect(screen.getByText('Opening…')).toBeTruthy();
    expect(screen.getByText(/Open long: waiting for fill/)).toBeTruthy();
    expect(screen.queryByText(/LIQUIDATION IMMINENT/)).toBeNull();
    expect(screen.queryByText(/\$0\.00/)).toBeNull();
    // Expired: anyone may cancel it, and the reserve comes back
    act(() => useOrderStore.getState().setPhase('open1', 'expired'));
    expect(screen.getByText(/expired unexecuted. Cancel it to return the reserved \$841\.40/)).toBeTruthy();
    fireEvent.click(screen.getByText('Cancel order'));
    expect(cancelOrder).toHaveBeenCalledWith(expect.objectContaining({ address: 'open1', kind: 'open' }));
  });

  it("explains a settled market's immediate close", async () => {
    positions = [{ ...long, settled: true }];
    commitClose.mockResolvedValue({ signature: 'sig', settled: true });
    render(<PositionTable />);
    await act(async () => {
      fireEvent.click(closeButton());
    });
    expect(screen.getByText(/Closed at the settlement price; the payout was credited to your collateral balance/)).toBeTruthy();
  });

  it('a pending close does not block a settled market\'s immediate close', async () => {
    // useOnChainPositions leaves the position unblocked; a close order this app tracks is pending too
    positions = [{ ...long, settled: true, closePending: true, closeBlockedReason: null }];
    useOrderStore.getState().track(order());
    commitClose.mockResolvedValue({ signature: 'sig', settled: true });
    render(<PositionTable />);
    expect(screen.getByText('Close pending')).toBeTruthy();
    expect(closeButton().disabled).toBe(false);
    expect(closeButton().textContent).toBe('Close');
    await act(async () => {
      fireEvent.click(closeButton());
    });
    expect(commitClose).toHaveBeenCalledWith('pos1', { markPrice: 75 });
    expect(screen.getByText(/Closed at the settlement price/)).toBeTruthy();
  });

  it('reports a close a liquidation voided', () => {
    useOrderStore.getState().track(order());
    act(() => useOrderStore.getState().resolve('close1', { outcome: 'cancelled', kind: 'close', cause: 'positionGone', refund: 100_000n }));
    positions = [];
    render(<PositionTable />);
    expect(screen.getByText(/Close long: Cancelled: the position was liquidated, deleveraged or closed before the close executed/)).toBeTruthy();
  });
});
