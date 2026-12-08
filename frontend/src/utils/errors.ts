// perps-core program errors (programs/perps-core/src/errors.rs), in enum
// order: Anchor numbers them from 6000. errors.test.ts checks this list
// against the program source.

import type { CancelCause, OrderKindName, OrderOutcome } from './orders';

/** `[name, program message]`, index = code - 6000. */
export const PERPS_ERRORS: [string, string][] = [
  ['MarketPaused', 'Market is currently paused'],
  ['ExcessiveLeverage', 'Leverage exceeds maximum allowed'],
  ['InsufficientCollateral', 'Insufficient collateral for position'],
  ['PositionTooSmall', 'Position size is too small'],
  ['PositionTooLarge', 'Position size exceeds maximum'],
  ['OpenInterestCapExceeded', 'Open interest cap would be exceeded'],
  ['BelowMaintenanceMargin', 'Position is below maintenance margin'],
  ['NotLiquidatable', 'Position is not liquidatable'],
  ['InvalidOraclePrice', 'Invalid oracle price'],
  ['StaleOraclePrice', 'Oracle price is stale'],
  ['InvalidPositionSide', 'Invalid position side'],
  ['PositionNotFound', 'Position not found'],
  ['PositionAlreadyClosed', 'Position is already closed'],
  ['Unauthorized', 'Unauthorized access'],
  ['MathOverflow', 'Math overflow'],
  ['InvalidMarketConfig', 'Invalid market configuration'],
  ['InvalidPositionReduction', 'Cannot reduce position below zero'],
  ['InsufficientVaultBalance', 'Insufficient vault balance'],
  ['InvalidReferralCode', 'Invalid referral code format'],
  ['ReferralCodeExists', 'Referral code already exists'],
  ['ReferralCodeNotFound', 'Referral code not found'],
  ['SelfReferralNotAllowed', 'Cannot use your own referral code'],
  ['ReferralAlreadyApplied', 'User already has a referral applied'],
  ['UserAlreadyHasCode', 'User already has a referral code'],
  ['NoRewardsToClaim', 'No rewards available to claim'],
  ['ReferralCodeInactive', 'Referral code is inactive'],
  ['InvalidReferralParams', 'Invalid referral parameters'],
  ['MarketClosed', 'Market is outside trading hours'],
  ['MarketSettled', 'Market has been settled; positions can only be closed'],
  ['OracleConfidenceTooWide', 'Oracle confidence interval is too wide'],
  ['OraclePriceBelowFloor', "Oracle price is below the market's minimum price"],
  ['InvalidOracleAccount', 'Price feed is not owned by the configured oracle program'],
  ['VenueUnauthorized', "Signer is not the venue's authority"],
  ['VenueDisabled', 'Venue is disabled'],
  ['VenueProgramChanged', 'Venue program was upgraded since it was registered; the admin must re-attest'],
  ['VenueFillsPaused', 'Venue fills are paused protocol-wide'],
  ['InvalidVenueParams', 'Invalid venue parameters'],
  ['InvalidFillParams', 'Invalid fill parameters'],
  ['FillPriceOutOfBand', "Fill price is outside the venue's band around the oracle"],
  ['FillTooLarge', "Fill notional exceeds the venue's per-fill cap"],
  ['SelfTrade', 'Taker and maker are the same wallet'],
  ['MissingSigner', 'Not enough of taker and maker signed'],
  ['ApprovalExpired', 'Venue approval has expired'],
  ['ApprovalAllowanceExceeded', 'Fill would commit more collateral than the approval allows'],
  ['ApprovalLeverageExceeded', "Leverage exceeds the approval's maximum"],
  ['ApprovalLimitPrice', "Fill price is beyond the approval's limit price"],
  ['ApprovalPriceDeviation', 'Fill price deviates too far from the oracle for the approval'],
  ['InvalidApprovalParams', 'Invalid venue approval parameters'],
  ['VenueMarginInvariant', 'Venue fill would open a position below initial margin'],
  ['ApprovalSideNotAllowed', 'The approval does not allow this side'],
  ['ApprovalViaCpi', 'Venue approvals can only be written by a top-level instruction'],
  ['InvalidPoolParams', 'Invalid LP pool parameters'],
  ['MarketNotFresh', 'Market or pool is not fresh'],
  ['PoolExposureLimit', "Trade would take the pool's net exposure past its cap"],
  ['PoolWeekendExposureLimit', "Trade would take the pool's net exposure past its weekend cap"],
  ['AccountExposureLimit', "Trade would take this account's house notional past its cap"],
  ['PoolAdlPending', 'Pool has pending bad debt awaiting ADL'],
  ['PoolCashInsufficient', 'Pool cash cannot cover this payout yet'],
  ['PoolWithdrawalsBlocked', 'LP withdrawals are blocked by the pool drawdown'],
  ['PoolCapWouldBreach', "Withdrawal would leave net exposure beyond the pool's hard line or weekend bound"],
  ['PoolCashCapExceeded', "Deposit would exceed the pool's capital cap"],
  ['PoolInsolvent', 'Pool NAV is not positive'],
  ['PoolHasNoLps', 'Pool has no LP capital yet'],
  ['SlippageExceeded', 'Price or shares are worse than the acceptable limit'],
  ['InvalidLpAmount', 'Invalid LP amount'],
  ['InvalidLpClass', 'Invalid LP share class'],
  ['InsufficientShares', 'Not enough free LP shares'],
  ['WithdrawalPending', 'A withdrawal request is already pending'],
  ['NoWithdrawalPending', 'No withdrawal request is pending'],
  ['WithdrawalDelayNotElapsed', 'Withdrawal delay has not elapsed'],
  ['NothingToSweep', 'No insurance excess to sweep'],
  ['InsufficientTreasury', 'Amount exceeds the treasury'],
  ['NothingToSettle', 'Position has no unrealized loss to settle'],
  ['SettleWouldBankrupt', "Settling would exhaust the position's collateral; liquidate instead"],
  ['InvalidAdlMode', 'Invalid ADL mode'],
  ['AdlUnauthorized', 'Only the ADL keeper or admin may run exposure ADL'],
  ['AdlNotRequired', 'ADL is not required'],
  ['AdlWrongSide', 'Position is on the wrong side for this ADL'],
  ['AdlCandidateNotProfitable', 'ADL candidate is not profitable'],
  ['AdlScoreBelowFloor', "ADL candidate's score is below the floor"],
  ['AdlOvershoot', 'ADL would reduce net exposure past its target'],
  ['BadDebtNotStale', 'Pending bad debt is not old enough to write off'],
  ['FundingNotDue', 'Funding is not due yet'],
  ['ParamsTimelocked', 'Pool parameter change is still timelocked'],
  ['NoPendingParams', 'No pool parameter change is pending'],
  ['BucketUnderflow', 'Pool bucket would go negative'],
  ['VaultInvariantViolated', 'Vault balance does not cover the pool buckets'],
  ['PoolDrawdownFreeze', 'Pool drawdown freezes net-raising opens'],
  ['LpFlowWindowClosed', 'LP flows are closed in this window'],
  ['FundingStale', 'Funding must be cranked first'],
  ['WithdrawalExpired', 'Withdrawal request has lapsed; cancel and request again'],
  ['MarketNotSettled', 'Market is not settled'],
  ['ProfitCloseQuiet', 'Profitable closes wait profit_close_quiet_secs after a session open'],
  ['OracleNotFullyVerified', 'Oracle price update is not fully verified'],
  ['OracleFeedIdMismatch', 'Oracle price update is for another feed id'],
  ['NoPendingOracleChange', 'No oracle feed change is pending'],
  ['OracleChangeTimelocked', 'Oracle feed change is still timelocked'],
  // Delayed orders (docs/lp-pool.md D57), 6097..6113
  ['OrderNotReady', 'Order target time has not been reached'],
  ['PastExecDeadline', 'Order execution deadline has passed'],
  ['BeforeExecDeadline', 'Order cannot be cancelled before its execution deadline'],
  ['PriceOutsideOrderWindow', "Oracle update is outside the order's publish window"],
  ['ClosePending', 'A close order is already pending for this position'],
  ['ClockBehindFeed', 'Cluster clock is behind the oracle feed by more than min_delay_secs'],
  ['PriceBoundRequired', 'Opening orders need an acceptable price'],
  ['OrderNonceMismatch', "Order nonce must be the user's order_nonce + 1"],
  ['MaxCollateralExceeded', "Margin at the fill price exceeds the order's max collateral"],
  ['PositionNotOpen', 'Position is not open'],
  ['ReferralAccountsRequired', 'Referral accounts for this order are missing or do not match'],
  ['OraclePriceBeforeFill', "Oracle price is older than the position's last fill"],
  ['WithdrawalClaimPending', 'A withdrawal claim order is pending'],
  ['LpOrderRequired', 'Only the seed deposit is immediate; later LP deposits need an order'],
  ['InvalidOrderParams', 'Invalid order parameters'],
  ['PoolParamsChangePending', "A pool parameter change takes effect before this order's execution deadline"],
  ['OracleChangePending', "An oracle feed change takes effect before this order's execution deadline"],
];

export const PERPS_ERROR_BASE = 6000;

export function errorName(code: number): string | undefined {
  return PERPS_ERRORS[code - PERPS_ERROR_BASE]?.[0];
}

export function errorCode(name: string): number | undefined {
  const i = PERPS_ERRORS.findIndex(([n]) => n === name);
  return i < 0 ? undefined : PERPS_ERROR_BASE + i;
}

/**
 * The perps-core error code carried by a failed RPC call, if any: an Anchor
 * `AnchorError` / `ProgramError`, or a raw "custom program error: 0x…" or
 * "Error Number: …" in the message or simulation logs.
 */
export function programErrorCode(error: unknown): number | undefined {
  if (!error || typeof error !== 'object') return undefined;
  const err = error as Record<string, unknown>;
  const inner = err.error as { errorCode?: { number?: number } } | undefined;
  if (typeof inner?.errorCode?.number === 'number') return inner.errorCode.number;
  if (typeof err.code === 'number' && err.code >= PERPS_ERROR_BASE) return err.code;
  const texts: string[] = [];
  if (typeof err.message === 'string') texts.push(err.message);
  if (Array.isArray(err.logs)) texts.push(...(err.logs as unknown[]).filter((l): l is string => typeof l === 'string'));
  for (const t of texts) {
    const num = /Error Number: (\d+)/.exec(t);
    if (num) return Number(num[1]);
    const hex = /custom program error: 0x([0-9a-fA-F]+)/.exec(t);
    if (hex) return parseInt(hex[1], 16);
  }
  return undefined;
}

/** What the user was doing, so the same error can be explained for that action. */
export interface ErrorContext {
  action?: 'open' | 'close' | 'deposit' | 'withdraw' | 'margin' | 'lpDeposit' | 'lpRequest' | 'lpWithdraw' | 'lpCancel' | 'cancel' | 'admin';
  /** ProfitCloseQuiet: seconds until a profitable close is accepted. */
  quietLeft?: number;
  /** LpFlowWindowClosed: which window is in force. */
  inWindow?: boolean;
  inQuiet?: boolean;
  /** LpFlowWindowClosed on a settled market: inside the settled quiet time (D41). */
  settledQuiet?: boolean;
  /** LpFlowWindowClosed: the reopen quiet time, seconds. */
  quietSecs?: number;
}

function formatWait(seconds: number): string {
  const s = Math.max(0, Math.ceil(seconds));
  const m = Math.floor(s / 60);
  return m > 0 ? `${m}m ${s % 60}s` : `${s}s`;
}

const lp = (a: ErrorContext['action']) => a === 'lpDeposit' || a === 'lpRequest' || a === 'lpWithdraw' || a === 'lpCancel';

/** A user-facing explanation of a program error, with what to do about it. */
export function explainProgramError(name: string, ctx: ErrorContext = {}): string {
  const a = ctx.action;
  switch (name) {
    case 'InsufficientCollateral':
      // What each commit reserves: an open its max collateral, the open fee
      // at its limit and the keeper fee; an LP deposit the amount and the
      // keeper fee (lp_deposit_commit_check)
      if (a === 'open') return 'Your free collateral does not cover what this order reserves (the max collateral, the open fee at its limit and the keeper fee). Deposit more USDC or reduce the size.';
      if (a === 'lpDeposit') return 'Your free collateral does not cover what this deposit order reserves (the deposit plus the keeper fee). Deposit more USDC or reduce the amount.';
      return 'Insufficient collateral. Please deposit more USDC first.';
    case 'MarketPaused':
      return 'The market is paused: new positions and LP deposits are refused, and pending ones are cancelled with their reserve returned. Closes still work.';
    case 'MarketSettled':
      return "The market is settled: positions close at the settlement price and LPs withdraw immediately; no new orders.";
    case 'ClosePending':
      return a === 'close'
        ? 'A close order is already pending for this position. Wait for its outcome (or cancel it once it expires).'
        : 'This position has a close order pending; it cannot be settled or deleveraged until that order resolves.';
    case 'ClockBehindFeed':
      return "The cluster clock is behind the price feed by more than the order delay, so the fill time cannot be set yet. Try again in a few seconds.";
    case 'PriceBoundRequired':
      return 'An open order needs a worst acceptable price.';
    case 'OrderNonceMismatch':
      return 'Another order from this account was committed at the same time. Try again: the next order number is re-read.';
    case 'PoolParamsChangePending':
      return "A pool parameter change takes effect before this order could execute, so new orders wait until it is applied (a few minutes at most). Try again after it lands.";
    case 'OracleChangePending':
      return "The market's price feed is being rotated before this order could execute, so new orders wait until the new feed is applied. Try again shortly.";
    case 'BeforeExecDeadline':
      return 'This order can still be executed: it can only be cancelled once its deadline has passed on the cluster clock.';
    case 'PastExecDeadline':
      return 'This order is past its execution deadline: it can no longer fill, only be cancelled (which returns the whole reserve).';
    case 'OrderNotReady':
      return 'The order has not reached its fill time yet.';
    case 'PriceOutsideOrderWindow':
      return "This price update is not the order's: an order fills only at the first update published at or after its fill time.";
    case 'MaxCollateralExceeded':
      return a === 'open'
        ? 'The max collateral is too low for this order: it must cover the margin at its worst price (and at least 90% of the size at the current price). Raise it or reduce the size.'
        : "Margin at the fill price exceeds the order's max collateral.";
    case 'WithdrawalClaimPending':
      return 'A claim order is pending on this withdrawal request; wait for its outcome before claiming again or cancelling the request.';
    case 'PositionNotOpen':
      return 'This position is still opening: its order has not filled yet.';
    case 'StaleOraclePrice':
      return 'Oracle price is stale. Please try again.';
    case 'MarketClosed':
      return 'The market is outside trading hours. Try again when it reopens.';
    case 'SlippageExceeded':
      return a === 'lpDeposit'
        ? 'The pool NAV moved: this deposit would mint fewer shares than your minimum. Try again.'
        : a === 'open'
        ? 'The worst price is more than 10% from the current price: an order that far off could not fill. Use a price closer to the market.'
        : 'The execution price moved past your slippage limit (skew impact or an oracle move). Try again, or allow more slippage.';
    case 'OpenInterestCapExceeded':
      return "This trade would take the market's open interest past its cap (counted in contracts per side).";
    case 'PoolExposureLimit':
      return a === 'close'
        ? "Closing this position would raise the LP pool's net exposure past its cap: its counterparty leg (a venue fill) is still open. " +
            'Exit by trading the opposite side on a venue (order book or market-maker quote), which leaves the pool net unchanged, and close both legs later; or wait for headroom.'
        : "This trade would take the LP pool's net exposure past its cap. Try a smaller size; trades on the other side are not limited.";
    case 'PoolWeekendExposureLimit':
      return a === 'close'
        ? "Closing this position would raise the LP pool's net exposure past its weekend cap, which applies at all times so the net carried into a weekly close stays within what a weekend gap may cost LPs. " +
            'Exit by trading the opposite side on a venue (order book or market-maker quote), which leaves the pool net unchanged, and close both legs later; or wait for headroom.'
        : "This trade would take the LP pool's net exposure past its weekend cap, which applies at all times so the net carried into a weekly close stays within what a weekend gap may cost LPs. Try a smaller size, or the other side.";
    case 'AccountExposureLimit':
      return 'Your notional traded against the pool is at its per-account cap. Close some positions, or trade on a venue.';
    case 'PoolAdlPending':
      return lp(a)
        ? 'LP deposits and withdrawals are paused while the pool has pending bad debt awaiting auto-deleveraging. Withdrawal requests are still accepted.'
        : "The pool has pending bad debt awaiting auto-deleveraging: opens that raise its net exposure are paused. Closes and trades on the other side still work.";
    case 'PoolDrawdownFreeze':
      return "The pool's NAV is in drawdown past its freeze line: opens that raise its net exposure are paused. Closes and trades on the other side still work.";
    case 'PoolCashInsufficient':
      return lp(a)
        ? "The pool's cash cannot cover this withdrawal yet (its value is in open positions' unsettled losses). Try again later."
        : "The pool's cash cannot pay this profit yet. Keepers settle losing positions into the pool; try again shortly.";
    case 'ProfitCloseQuiet':
      return (
        'Profitable closes wait a few minutes after each session open (and after settlement) so bankrupt positions can be liquidated first.' +
        (ctx.quietLeft !== undefined && ctx.quietLeft > 0 ? ` Try again in ${formatWait(ctx.quietLeft)}.` : ' Try again shortly.')
      );
    case 'LpFlowWindowClosed': {
      const q = ctx.quietSecs ? ` (${formatWait(ctx.quietSecs)})` : '';
      if (ctx.settledQuiet) return 'After settlement, LP withdrawals wait a short quiet time so bankrupt positions are closed and their losses booked first. Try again shortly.';
      if (ctx.inWindow) return 'LP withdrawals are closed in the pre-close window before the weekly close. Claim after the market reopens.';
      if (ctx.inQuiet) return `LP deposits and withdrawals are closed for a short time after each session open${q}. Try again shortly.`;
      return `LP flows are closed right now: withdrawals in the pre-close window before the weekly close, deposits and withdrawals just after each session open${q}.`;
    }
    case 'FundingStale':
      return 'Funding must be cranked first. Try again: the app re-reads the market and cranks it first.';
    case 'FundingNotDue':
      return 'Funding is not due yet.';
    case 'WithdrawalExpired':
      return 'Your withdrawal request lapsed: its claim window passed. Cancel it and request again.';
    case 'WithdrawalDelayNotElapsed':
      return 'The withdrawal delay has not elapsed yet. Claim after the unlock time.';
    case 'WithdrawalPending':
      return 'You already have a withdrawal request pending. Claim or cancel it first.';
    case 'NoWithdrawalPending':
      return 'There is no withdrawal request to claim or cancel.';
    case 'InsufficientShares':
      return 'Not enough free LP shares (shares in a pending request are locked).';
    case 'PoolWithdrawalsBlocked':
      return "LP withdrawals are blocked while the pool's drawdown is past its block line.";
    case 'PoolCapWouldBreach':
      return (
        "This withdrawal would leave the pool's net exposure beyond its hard line, or beyond its weekend bound (G·net ≤ α of the capital left), " +
        'so the capital backing traders\' open net would leave. Try a smaller amount, or wait until traders close and the net shrinks.'
      );
    case 'PoolCashCapExceeded':
      return 'The pool is at its capital cap; deposits are closed until it has room.';
    case 'PoolInsolvent':
      return "The pool's NAV is not positive; deposits are closed until it is recapitalised.";
    case 'PoolHasNoLps':
      return 'The LP pool has no capital yet; trading against the house opens after the seed deposit.';
    case 'ParamsTimelocked':
      return 'The proposed pool parameters are still timelocked.';
    case 'NoPendingParams':
      return 'No pool parameter change is pending.';
    case 'InvalidPoolParams':
      return 'The pool parameters are invalid for this market (PoolParams::validate).';
    case 'InsufficientTreasury':
      return 'The amount exceeds the treasury.';
    case 'VaultInvariantViolated':
      return a === 'admin' ? 'The destination cannot be the market vault.' : 'Vault balance does not cover the pool buckets.';
    default: {
      const i = PERPS_ERRORS.findIndex(([n]) => n === name);
      return i < 0 ? name : PERPS_ERRORS[i][1];
    }
  }
}

/**
 * A failed trade: `message` is for the user; `programError` is the perps-core
 * error name and `retryAfter` the seconds until a retry can succeed
 * (ProfitCloseQuiet), so automated closes can wait instead of giving up.
 */
export class TradeError extends Error {
  readonly programError?: string;
  readonly retryAfter?: number;
  constructor(message: string, programError?: string, retryAfter?: number) {
    super(message);
    this.name = 'TradeError';
    this.programError = programError;
    this.retryAfter = retryAfter;
  }
}

/** After a failed TP/SL close, wait this long before trying the order again. */
export const TRIGGER_RETRY_BACKOFF_MS = 10_000;

/**
 * When (ms) to retry a trigger order whose close failed: just after the
 * profit-close quiet time (D23) the error reports, else after a backoff.
 * A close order that resolved without filling (`OrderOutcome`) waits out the
 * quiet time it was judged in at t* (`quietLeft`, seconds, when known), and
 * otherwise backs off: each price-bound miss costs the keeper fee.
 */
export function triggerRetryAt(error: unknown, nowMs: number, quietLeft?: number): number {
  if (error instanceof TradeError && error.programError === 'ProfitCloseQuiet' && error.retryAfter !== undefined) {
    return nowMs + error.retryAfter * 1000 + 1000;
  }
  const o = error as Partial<OrderOutcome> | null;
  if (o && o.outcome === 'notFilled' && o.reason === 'ProfitCloseQuiet' && quietLeft !== undefined) {
    return nowMs + quietLeft * 1000 + 1000;
  }
  return nowMs + TRIGGER_RETRY_BACKOFF_MS;
}

const usdOf = (x: bigint) => `$${(Number(x) / 1e6).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
const priceOf = (x: bigint) => `$${(Number(x) / 1e6).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 4 })}`;

/** Why a not-filled order missed, for its kind (OrderNotFilled.reason). */
function missText(kind: OrderKindName, reason: string, execPrice: bigint): string {
  const action: ErrorContext['action'] = kind === 'open' ? 'open' : kind === 'close' ? 'close' : kind === 'lpDeposit' ? 'lpDeposit' : 'lpWithdraw';
  switch (reason) {
    case 'SlippageExceeded':
      if (kind === 'lpDeposit') return 'the pool NAV at the fill time would have minted fewer shares than your minimum';
      return `the price at the fill time${execPrice > 0n ? ` (${priceOf(execPrice)})` : ''} was past your worst price`;
    case 'MaxCollateralExceeded':
      return 'the margin at the fill price was more than your max collateral';
    case 'PositionTooSmall':
      return 'the position rounded to nothing at the fill price';
    case 'MarketClosed':
      return 'the market was closed at the fill time (or closed before the price update was published)';
    case 'ExcessiveLeverage':
      return 'the leverage was above what the margin in force at the fill time allows';
    case 'InvalidOraclePrice':
    case 'OracleConfidenceTooWide':
    case 'OraclePriceBelowFloor':
      return 'the oracle price at the fill time was refused (too uncertain, or below the floor)';
    case 'PoolAdlPending':
      return 'the pool had bad debt awaiting auto-deleveraging at the fill time';
    case 'PoolDrawdownFreeze':
      return "the pool's NAV was in drawdown past its freeze line at the fill time";
    case 'ProfitCloseQuiet':
      return 'profitable closes wait a few minutes after each session open (and after settlement), and the fill time was inside that quiet time';
    case 'PoolCashInsufficient':
      return action === 'close' ? "the pool's cash could not pay this profit at the fill time" : "the pool's cash could not cover the claim at the fill time";
    default: {
      const text = explainProgramError(reason, { action });
      return text.charAt(0).toLowerCase() + text.slice(1).replace(/\.$/, '');
    }
  }
}

const CANCEL_TEXT: Record<CancelCause, string> = {
  expired: 'no keeper executed it before its deadline',
  paused: 'the market was paused after it was committed',
  settled: 'the market was settled',
  positionGone: 'the position was liquidated, deleveraged or closed before the close executed',
  claimGone: 'the withdrawal request it claimed is gone',
};

/**
 * A delayed order's outcome as one sentence for the user (docs/lp-pool.md
 * D57): filled at what price and where the money went; not filled, why, and
 * whether the keeper fee was charged (only for the trader's own bounds:
 * the price bound, the collateral bound, dust); or cancelled, why, with the
 * whole reserve back.
 */
export function explainOrderOutcome(o: OrderOutcome): string {
  const fee = (k: bigint) => (k > 0n ? ` Keeper fee ${usdOf(k)}.` : '');
  switch (o.outcome) {
    case 'filled':
      switch (o.kind) {
        case 'open':
          return `Filled at ${priceOf(o.execPrice)}.${fee(o.keeperFee)}${o.refund > 0n ? ` ${usdOf(o.refund)} of the reserve came back to your balance.` : ''}`;
        case 'close':
          return `Closed at ${priceOf(o.execPrice)}${o.payout !== undefined ? `; ${usdOf(o.payout > o.keeperFee ? o.payout - o.keeperFee : 0n)} credited to your collateral balance` : '; the payout was credited to your collateral balance'}.${fee(o.keeperFee)}`;
        case 'lpDeposit':
          return `Deposit filled${o.shares !== undefined ? `: ${(Number(o.shares) / 1e6).toLocaleString(undefined, { maximumFractionDigits: 6 })} shares minted` : ''}.${fee(o.keeperFee)}`;
        case 'lpWithdraw':
          return `Claim filled${o.value !== undefined ? `: ${usdOf(o.value)} credited to your collateral balance` : ''}.${fee(o.keeperFee)}`;
      }
      return 'Filled.';
    case 'notFilled': {
      const charged = o.traderCaused && o.keeperFee > 0n;
      const after = o.kind === 'lpWithdraw' ? ' Your request stays; you can claim again.' : '';
      return (
        `Not filled: ${missText(o.kind, o.reason, o.execPrice)}. ` +
        (charged ? `Keeper fee ${usdOf(o.keeperFee)} charged; the rest of the reserve came back.` : 'No fee; the whole reserve came back.') +
        after
      );
    }
    case 'cancelled':
      return `Cancelled: ${CANCEL_TEXT[o.cause]}. ${o.refund > 0n ? `The whole reserve (${usdOf(o.refund)}) came back` : 'Nothing was charged'}, no fee.`;
    case 'resolved':
      return o.filled === true ? 'Filled.' : o.filled === false ? 'Not filled; the reserve came back to your balance.' : 'The order has been resolved; check your balance and positions.';
  }
}
