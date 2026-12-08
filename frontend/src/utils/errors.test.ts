// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import {
  PERPS_ERRORS,
  TRIGGER_RETRY_BACKOFF_MS,
  TradeError,
  errorCode,
  errorName,
  explainOrderOutcome,
  explainProgramError,
  programErrorCode,
  triggerRetryAt,
} from './errors';
import { parseAnchorError } from './transaction';

const ERRORS_RS = fileURLToPath(new URL('../../../programs/perps-core/src/errors.rs', import.meta.url));

describe('program error table', () => {
  it('lists the program errors in enum order, with their messages', () => {
    const src = readFileSync(ERRORS_RS, 'utf8');
    const variants = [...src.matchAll(/#\[msg\("((?:[^"\\]|\\.)*)"\)\]\s*(\w+),/g)].map((m) => [m[2], m[1]]);
    expect(variants.length).toBeGreaterThan(90);
    expect(PERPS_ERRORS).toEqual(variants);
  });

  it('maps codes and names', () => {
    expect(errorName(6000)).toBe('MarketPaused');
    expect(errorName(6092)).toBe('ProfitCloseQuiet');
    expect(errorCode('PoolExposureLimit')).toBe(6053);
    // Delayed orders (D57), pinned by perps-core's error_codes_are_pinned
    expect(errorName(6097)).toBe('OrderNotReady');
    expect(errorCode('PriceOutsideOrderWindow')).toBe(6100);
    expect(errorName(6111)).toBe('InvalidOrderParams');
    expect(errorName(6112)).toBe('PoolParamsChangePending');
    expect(errorName(6113)).toBe('OracleChangePending');
    expect(errorName(6114)).toBeUndefined();
    expect(errorName(5999)).toBeUndefined();
  });
});

describe('error extraction', () => {
  it('reads AnchorError, ProgramError, raw hex and logs', () => {
    expect(programErrorCode({ error: { errorCode: { code: 'ProfitCloseQuiet', number: 6092 } } })).toBe(6092);
    expect(programErrorCode({ code: 6053, msg: 'x' })).toBe(6053);
    expect(programErrorCode({ message: 'failed: custom program error: 0x17cc' })).toBe(6092);
    expect(programErrorCode({ logs: ['Program log: AnchorError ... Error Number: 6088. Error Message: x'] })).toBe(6088);
    expect(programErrorCode({ message: 'User rejected the request.' })).toBeUndefined();
    expect(programErrorCode(null)).toBeUndefined();
  });
});

describe('explanations', () => {
  it('explains a capped close with the venue-hedge exit', () => {
    expect(explainProgramError('PoolExposureLimit', { action: 'close' })).toMatch(/opposite side on a venue/);
    expect(explainProgramError('PoolWeekendExposureLimit', { action: 'close' })).toMatch(/weekend cap/);
    expect(explainProgramError('PoolExposureLimit', { action: 'open' })).not.toMatch(/venue/);
  });

  it('gives the time left in the profit-close quiet time', () => {
    expect(explainProgramError('ProfitCloseQuiet', { quietLeft: 125 })).toMatch(/Try again in 2m 5s/);
    expect(parseAnchorError({ code: 6092 }, { action: 'close', quietLeft: 30 })).toMatch(/30s/);
  });

  it('explains the LP-flow gates', () => {
    expect(explainProgramError('LpFlowWindowClosed', { inWindow: true })).toMatch(/pre-close window/);
    expect(explainProgramError('LpFlowWindowClosed', { inQuiet: true, quietSecs: 1_800 })).toMatch(/after each session open \(30m 0s\)/);
    expect(explainProgramError('LpFlowWindowClosed', { settledQuiet: true })).toMatch(/After settlement, LP withdrawals wait/);
    expect(explainProgramError('PoolAdlPending', { action: 'lpDeposit' })).toMatch(/requests are still accepted/);
    expect(explainProgramError('WithdrawalExpired')).toMatch(/Cancel it and request again/);
    expect(explainProgramError('FundingStale')).toMatch(/cranked/);
  });

  it('falls back to the program message, and keeps the wallet messages', () => {
    expect(explainProgramError('VenueDisabled')).toBe('Venue is disabled');
    expect(parseAnchorError({ code: 6002 })).toBe('Insufficient collateral. Please deposit more USDC first.');
    expect(parseAnchorError(new Error('User rejected the request.'))).toBe('Transaction was cancelled');
  });
});

describe('TP/SL retries', () => {
  it('waits out the profit-close quiet time, else backs off', () => {
    expect(triggerRetryAt(new TradeError('wait', 'ProfitCloseQuiet', 120), 1_000)).toBe(1_000 + 121_000);
    expect(triggerRetryAt(new TradeError('cap', 'PoolExposureLimit'), 1_000)).toBe(1_000 + TRIGGER_RETRY_BACKOFF_MS);
    expect(triggerRetryAt(new Error('rpc'), 0)).toBe(TRIGGER_RETRY_BACKOFF_MS);
  });
});

describe('delayed orders (docs/lp-pool.md D57)', () => {
  it('explains the commit refusals', () => {
    expect(explainProgramError('PoolParamsChangePending')).toMatch(/pool parameter change takes effect before this order could execute/);
    expect(explainProgramError('OracleChangePending')).toMatch(/price feed is being rotated/);
    expect(explainProgramError('ClosePending', { action: 'close' })).toMatch(/already pending for this position/);
    expect(explainProgramError('ClosePending')).toMatch(/cannot be settled or deleveraged/);
    expect(explainProgramError('OrderNonceMismatch')).toMatch(/committed at the same time.*Try again/);
    expect(explainProgramError('ClockBehindFeed')).toMatch(/Try again in a few seconds/);
    expect(explainProgramError('BeforeExecDeadline', { action: 'cancel' })).toMatch(/only be cancelled once its deadline/);
    expect(explainProgramError('MarketPaused')).toMatch(/Closes still work/);
    expect(explainProgramError('SlippageExceeded', { action: 'open' })).toMatch(/10%/);
    expect(explainProgramError('InsufficientCollateral', { action: 'open' })).toMatch(/max collateral, the open fee at its limit and the keeper fee/);
    // A deposit order reserves the amount and the keeper fee, nothing of an open's
    const deposit = explainProgramError('InsufficientCollateral', { action: 'lpDeposit' });
    expect(deposit).toMatch(/the deposit plus the keeper fee/);
    expect(deposit).not.toMatch(/max collateral|open fee/);
    expect(parseAnchorError({ code: errorCode('PoolParamsChangePending') })).toMatch(/pool parameter change/);
  });

  it('explains every outcome, with the fee only where the trader caused the miss', () => {
    const miss = (reason: string, traderCaused: boolean, kind: 'open' | 'close' | 'lpDeposit' | 'lpWithdraw' = 'open') =>
      explainOrderOutcome({ outcome: 'notFilled', kind, reason, traderCaused, keeperFee: traderCaused ? 100_000n : 0n, refund: 1n, execPrice: 0n, oraclePrice: 0n, publishTime: 0 });
    expect(miss('MaxCollateralExceeded', true)).toBe(
      'Not filled: the margin at the fill price was more than your max collateral. Keeper fee $0.10 charged; the rest of the reserve came back.'
    );
    expect(miss('MarketClosed', false)).toMatch(/^Not filled: the market was closed at the fill time.*No fee; the whole reserve came back\.$/);
    expect(miss('ProfitCloseQuiet', false, 'close')).toMatch(/quiet time.*No fee/);
    expect(miss('PoolCashInsufficient', false, 'lpWithdraw')).toMatch(/could not cover the claim.*Your request stays; you can claim again\.$/);
    expect(miss('SlippageExceeded', false, 'lpDeposit')).toMatch(/fewer shares than your minimum.*No fee/);
    expect(miss('OracleConfidenceTooWide', false)).toMatch(/oracle price at the fill time was refused/);
    expect(
      explainOrderOutcome({ outcome: 'filled', kind: 'lpDeposit', fillPrice: 0n, execPrice: 0n, publishTime: 0, keeperFee: 100_000n, refund: 0n, shares: 1_234_500_000n })
    ).toBe('Deposit filled: 1,234.5 shares minted. Keeper fee $0.10.');
    expect(
      explainOrderOutcome({ outcome: 'filled', kind: 'lpWithdraw', fillPrice: 0n, execPrice: 0n, publishTime: 0, keeperFee: 0n, refund: 0n, value: 3_900_000_000n })
    ).toBe('Claim filled: $3,900.00 credited to your collateral balance.');
    expect(explainOrderOutcome({ outcome: 'cancelled', kind: 'open', cause: 'expired', refund: 803_875_000n })).toBe(
      'Cancelled: no keeper executed it before its deadline. The whole reserve ($803.88) came back, no fee.'
    );
    expect(explainOrderOutcome({ outcome: 'cancelled', kind: 'open', cause: 'paused', refund: 1_000_000n })).toMatch(/paused after it was committed/);
    expect(explainOrderOutcome({ outcome: 'resolved', kind: 'open', filled: null })).toMatch(/check your balance/);
  });

  it('retries a TP/SL whose close did not fill after a backoff, or after the quiet time it was judged in', () => {
    const quiet = { outcome: 'notFilled', reason: 'ProfitCloseQuiet' };
    expect(triggerRetryAt(quiet, 1_000, 60)).toBe(1_000 + 61_000);
    expect(triggerRetryAt(quiet, 1_000)).toBe(1_000 + TRIGGER_RETRY_BACKOFF_MS);
    expect(triggerRetryAt({ outcome: 'notFilled', reason: 'SlippageExceeded' }, 1_000, 60)).toBe(1_000 + TRIGGER_RETRY_BACKOFF_MS);
  });
});
