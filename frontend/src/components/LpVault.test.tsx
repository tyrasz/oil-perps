import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, render, screen, fireEvent } from '@testing-library/react';
import { decodeLpPool, decodeMarket, lpGates, poolView, productionPoolParams, withdrawalRequest, withdrawRoom } from '../utils/pool';
import { EMPTY_POOL_STATE, navPerShare, redeemValue } from '../utils/poolMath';
import type { TrackedOrder } from '../stores/orderStore';

const C6 = 1_000_000n;
const WEDNESDAY = 1_794_416_400;
const SUNDAY_OPEN = 1_794_607_200 + 49 * 3_600;

const market = decodeMarket({
  initialMarginRatio: 1_000,
  maintenanceMarginRatio: 500,
  sessionSchedule: 1,
  fundingInterval: 3_600,
  insuranceFund: { toString: () => '5000000000' },
});
const pool = { ...decodeLpPool({}), ...EMPTY_POOL_STATE, cash: 1_000_000n * C6, lpShares: 1_000_000n * C6, params: productionPoolParams() };
const lpPosition = {
  shares: 10_000n * C6,
  pendingShares: 4_000n * C6,
  requestedValue: 3_900n * C6,
  requestedAt: BigInt(WEDNESDAY - 345_600),
  unlockAt: BigInt(WEDNESDAY - 7 * 86_400),
  depositedCum: 10_000n * C6,
  withdrawnCum: 0n,
  claimWindowSecs: 259_200n,
  claimNonce: 0n,
};

const deposit = vi.fn(async () => 'sig');
const requestWithdrawal = vi.fn(async () => 'sig');
const cancelWithdrawal = vi.fn(async () => 'sig');
const withdraw = vi.fn(async () => 'sig');
const cancelOrder = vi.fn(async () => 'sig');
let state: Record<string, unknown> = {};

function vaultAt(now: number, m = { ...market, lastFundingTime: BigInt(now - 60) }) {
  const view = poolView(pool, m, 75n * C6, now);
  return {
    connected: true,
    market: m,
    pool,
    view,
    gates: lpGates(m, pool, view, now),
    lpPosition,
    request: withdrawalRequest(m, pool, lpPosition, view, now),
    summary: {
      navRedeemPerShare: navPerShare(view!.navRedeem, pool.lpShares),
      navMintPerShare: navPerShare(view!.navMint, pool.lpShares),
      positionValue: redeemValue(lpPosition.shares, pool.lpShares, view!.navRedeem),
      freeShares: lpPosition.shares - lpPosition.pendingShares,
    },
    now,
    isLoading: false,
    error: null,
    deposit,
    requestWithdrawal,
    cancelWithdrawal,
    withdraw,
    lpOrders: [] as TrackedOrder[],
    claimPending: false,
    cancelOrder,
  };
}

vi.mock('../hooks/useVault', () => ({ useVault: () => state }));

const { LpVault } = await import('./LpVault');

beforeEach(() => {
  vi.clearAllMocks();
});

describe('LpVault', () => {
  it('shows NAV per share, the pool and the lapsed request with cancel', () => {
    state = vaultAt(WEDNESDAY);
    render(<LpVault />);
    expect(screen.getByText('LP Pool · OIL')).toBeTruthy();
    expect(screen.getByText('Active')).toBeTruthy();
    // NAV_redeem per share just under $1 (1-unit slack)
    expect(screen.getByText('$0.999999')).toBeTruthy();
    expect(screen.getByText(/deposit at \$1.000000/)).toBeTruthy();
    // Unlocked a week ago: 115 open hours, past the 72-hour claim window
    expect(screen.getByText(/This request lapsed/)).toBeTruthy();
    expect(screen.queryByText(/^Claim \$/)).toBeNull();
    fireEvent.click(screen.getByText('Cancel request'));
    expect(cancelWithdrawal).toHaveBeenCalled();
  });

  it('explains the reopen quiet time and blocks the deposit', () => {
    state = vaultAt(SUNDAY_OPEN + 60);
    render(<LpVault />);
    fireEvent.change(screen.getByPlaceholderText('Amount to deposit'), { target: { value: '100' } });
    expect(screen.getByText(/closed for a short time after each session open \(30m 0s\)/)).toBeTruthy();
    expect((screen.getByText('Deposit USDC') as HTMLButtonElement).disabled).toBe(true);
  });

  it('quotes shares for a deposit and sends it', async () => {
    state = vaultAt(WEDNESDAY);
    render(<LpVault />);
    fireEvent.change(screen.getByPlaceholderText('Amount to deposit'), { target: { value: '100' } });
    expect(screen.getByText(/99\.9999\d* shares/)).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByText('Deposit USDC'));
    });
    expect(deposit).toHaveBeenCalledWith(100);
  });

  it('offers the claim once unlocked and in its window', () => {
    const fresh = { ...lpPosition, unlockAt: BigInt(WEDNESDAY - 60) };
    const s = vaultAt(WEDNESDAY);
    state = { ...s, lpPosition: fresh, request: withdrawalRequest(s.market, pool, fresh, s.view, WEDNESDAY) };
    render(<LpVault />);
    fireEvent.click(screen.getByText('Claim $3,900.00'));
    expect(withdraw).toHaveBeenCalled();
  });

  it('explains a claim the weekend bound refuses, with the exit buffer left (D43, D45)', () => {
    // Traders hold the pool short at the production 0.4x cap: 5,333 contracts
    // at $75 ($399,975 of net) on $1M, G = 20% (weekend IM). G·net <= α·B'
    // needs B' >= $799,950, so about $200k (20%) can still leave; a $250k
    // claim cannot (the 0.6x hard line would allow it)
    const n = 5_333n * C6;
    const m = { ...market, lastFundingTime: BigInt(WEDNESDAY - 60), longOpenInterest: n, weekendInitialMarginRatio: 2_000n };
    const big = { ...pool, longEntrySum: n * 75n * C6, openPositions: 1n };
    const req = { ...lpPosition, pendingShares: 250_000n * C6, requestedValue: 250_000n * C6, unlockAt: BigInt(WEDNESDAY - 60) };
    const view = poolView(big, m, 75n * C6, WEDNESDAY)!;
    const room = withdrawRoom(m, big, view);
    expect(room).toBe(view.navRedeem - 799_950n * C6);
    // ≈ 20% of B: B is $1M less the ≈ $427 unwind premium this net is owed
    // (D39; the entry sum here carries no premium paid)
    expect(room > 199_500n * C6 && room < 200_100n * C6).toBe(true);
    state = { ...vaultAt(WEDNESDAY, m), pool: big, view, lpPosition: req, request: withdrawalRequest(m, big, req, view, WEDNESDAY) };
    render(<LpVault />);
    expect(screen.getByText(/below its weekend bound/)).toBeTruthy();
    // The notice no longer implies LPs are locked out at the cap: it gives the room left
    const roomUsd = (Number(room) / 1e6).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });
    expect(screen.getByText((t) => t.includes(`Up to $${roomUsd} could leave now`))).toBeTruthy();
    expect(screen.getByText(/The rest waits until traders close/)).toBeTruthy();
    // The buffer comes from the live params (1 − k_net·G/α = 20% here), and
    // the notice says the room is shared and a smaller re-request waits the
    // delay again (review finding)
    expect(screen.getByText(/net cap sits 20\.00% of capital below this line/)).toBeTruthy();
    expect(screen.getByText(/first come first served/)).toBeTruthy();
    expect(screen.getByText(/waits the full withdrawal delay \(96h 0m\)/)).toBeTruthy();
    expect(screen.getByText('LP exit room now')).toBeTruthy();
    // Review finding: exposure ADL does not run for LP exits, so the notice must not promise it
    expect(screen.getByText(/Exposure ADL is not run for LP exits/)).toBeTruthy();
    expect(screen.queryByText(/ADL reduces the net/)).toBeNull();
    expect(screen.getByText('Weekend bound')).toBeTruthy();
  });

  it('does not offer exit room that is not there (D45 review)', () => {
    // Pool short at the 0.4x cap, then the price rises 20%: net_notional
    // $480k needs B' >= $960k, but B fell by the traders' $80k gain, so the
    // room is 0 and no smaller claim fits now
    const n = 5_333n * C6;
    const m = { ...market, lastFundingTime: BigInt(WEDNESDAY - 60), longOpenInterest: n, weekendInitialMarginRatio: 2_000n };
    const big = { ...pool, longEntrySum: n * 75n * C6, openPositions: 1n };
    const req = { ...lpPosition, pendingShares: 50_000n * C6, requestedValue: 50_000n * C6, unlockAt: BigInt(WEDNESDAY - 60) };
    const view = poolView(big, m, 90n * C6, WEDNESDAY)!;
    expect(withdrawRoom(m, big, view)).toBe(0n);
    state = { ...vaultAt(WEDNESDAY, m), pool: big, view, lpPosition: req, request: withdrawalRequest(m, big, req, view, WEDNESDAY) };
    render(<LpVault />);
    expect(screen.getByText(/below its weekend bound/)).toBeTruthy();
    expect(screen.getByText(/Nothing can leave now: exits wait until traders close or the price moves back/)).toBeTruthy();
    expect(screen.queryByText(/could leave now/)).toBeNull();
    expect(screen.queryByText(/request fewer shares/)).toBeNull();
  });

  it('states no exit buffer when the weekend IM was raised to alpha/k_net (D45 review)', () => {
    // OIL at production params with the weekend IM raised to 25%: k_net·G = α,
    // so the net cap reaches the weekend line and the 20% headline is gone
    const n = 5_333n * C6;
    const m = { ...market, lastFundingTime: BigInt(WEDNESDAY - 60), longOpenInterest: n, weekendInitialMarginRatio: 2_500n };
    const big = { ...pool, longEntrySum: n * 75n * C6, openPositions: 1n };
    const req = { ...lpPosition, pendingShares: 250_000n * C6, requestedValue: 250_000n * C6, unlockAt: BigInt(WEDNESDAY - 60) };
    const view = poolView(big, m, 75n * C6, WEDNESDAY)!;
    state = { ...vaultAt(WEDNESDAY, m), pool: big, view, lpPosition: req, request: withdrawalRequest(m, big, req, view, WEDNESDAY) };
    render(<LpVault />);
    expect(screen.getByText(/below its weekend bound/)).toBeTruthy();
    expect(screen.getByText(/net cap reaches this line, so with traders at the cap there is no exit room/)).toBeTruthy();
    expect(screen.queryByText(/about 20%/)).toBeNull();
  });

  const lpOrder = (over: Partial<TrackedOrder> = {}): TrackedOrder => ({
    address: 'dep1',
    owner: 'owner',
    market: 'market',
    commodity: 'OIL',
    kind: 'lpDeposit',
    position: 'lppos',
    nonce: '3',
    size: 1_000n * C6,
    acceptablePrice: 0n,
    maxCollateral: 0n,
    reserved: 1_000_100_000n,
    keeperFee: 100_000n,
    committedAt: WEDNESDAY,
    targetTime: WEDNESDAY + 3,
    execDeadline: WEDNESDAY + 48,
    submittedAtMs: WEDNESDAY * 1000,
    phase: 'committed',
    ...over,
  });

  it('says a deposit is an order and where a refund goes', () => {
    state = vaultAt(WEDNESDAY);
    render(<LpVault />);
    expect(screen.getByText(/A deposit is an order: the USDC moves into your collateral balance and is reserved with the keeper fee/)).toBeTruthy();
    expect(screen.getByText(/If it does not fill, the reserve returns to your collateral balance/)).toBeTruthy();
  });

  it('lists the pending orders, their reserve and their outcomes, with cancel once expired', () => {
    const s = vaultAt(WEDNESDAY);
    state = {
      ...s,
      lpOrders: [
        lpOrder({ phase: 'expired' }),
        lpOrder({
          address: 'dep0',
          phase: 'resolved',
          outcome: { outcome: 'filled', kind: 'lpDeposit', fillPrice: 0n, execPrice: 0n, publishTime: 0, keeperFee: 100_000n, refund: 0n, shares: 999_000_000n },
        }),
      ],
    };
    render(<LpVault />);
    expect(screen.getByText('Your LP orders')).toBeTruthy();
    expect(screen.getByText('Reserved in pending orders')).toBeTruthy();
    expect(screen.getByText('$1,000.10')).toBeTruthy();
    expect(screen.getByText(/Deposit: expired unexecuted/)).toBeTruthy();
    fireEvent.click(screen.getByText('Cancel order'));
    expect(cancelOrder).toHaveBeenCalledWith(expect.objectContaining({ address: 'dep1' }));
    expect(screen.getByText('Deposit: Deposit filled: 999 shares minted. Keeper fee $0.10.')).toBeTruthy();
  });

  it('disables the claim while a claim order is pending', () => {
    const fresh = { ...lpPosition, unlockAt: BigInt(WEDNESDAY - 60), claimNonce: 4n };
    const s = vaultAt(WEDNESDAY);
    state = {
      ...s,
      lpPosition: fresh,
      request: withdrawalRequest(s.market, pool, fresh, s.view, WEDNESDAY),
      claimPending: true,
      lpOrders: [lpOrder({ address: 'claim1', kind: 'lpWithdraw', size: 4_000n * C6, reserved: 100_000n })],
    };
    render(<LpVault />);
    expect((screen.getByText('Claim $3,900.00') as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByText('Cancel request') as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText(/A claim order is pending on this request/)).toBeTruthy();
    expect(screen.getByText(/Claim: waiting for fill/)).toBeTruthy();
  });

  it('explains that a claim pays into the collateral balance at its fill time', () => {
    const fresh = { ...lpPosition, unlockAt: BigInt(WEDNESDAY - 60) };
    const s = vaultAt(WEDNESDAY);
    state = { ...s, lpPosition: fresh, request: withdrawalRequest(s.market, pool, fresh, s.view, WEDNESDAY) };
    render(<LpVault />);
    expect(screen.getByText(/A claim is an order: it pays the lower of the requested value and the value at its fill time/)).toBeTruthy();
    expect((screen.getByText('Claim $3,900.00') as HTMLButtonElement).disabled).toBe(false);
  });
});

