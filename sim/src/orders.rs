//! The delayed orders (docs/lp-pool.md D57) as the simulation predicts them:
//! commit_order, commit_close, commit_lp_deposit and commit_lp_withdraw,
//! execute_order (opens and closes), execute_lp_order (deposits and claims),
//! cancel_expired and cancel_expired_lp, each run on copies of the accounts
//! it touches, in the engine's check order: the account constraints, then
//! the handler. The result is the error the transaction must fail with, or
//! every account as the engine must leave it and the outcome its event must
//! report.
//!
//! Written from the design and the decision log, like `model`: the price
//! rule (`model::order_window_ok`, `target_time`), cap option A at commit
//! (D57 (1)) and the freezes at execution, the rule time t* against the
//! clock, the pool-params and feed-rotation rules at commit, the write-off
//! of due bad debt at commit and at execution, the exit-cap rule
//! (`model::reserved_close_caps`), the band (`ORDER_BAND_BPS`) and the
//! keeper fee (D57 (5)): charged on fills and on the misses the trader
//! caused, never on a cancellation. Only perps-core's account types, its
//! dependency-free pool math and the pure params validation are shared.

use crate::model::{self, St};
use crate::oracle::PythUpdate;
use crate::pool_math as pm;
use crate::predict::{core, OracleView, Rej};
use crate::session as ses;
use perps_core::instructions::CommitOrderParams;
use perps_core::state::{ExecutionSource, LpPosition, Market, OrderKind, PendingOrder, Position, PositionStatus, Side, UserAccount};
use solana_sdk::pubkey::Pubkey;

/// Seconds after the publish window an order can still execute (D57 (4)).
pub const EXEC_GRACE_SECS: i64 = 15;
/// How far from the pinned price an open's bounds may let it miss: 10%.
pub const ORDER_BAND_BPS: u128 = 1_000;
/// Market defaults a 0 field reads as (D57 (2)-(4)).
const DEFAULT_MIN_DELAY_SECS: i64 = 3;
const DEFAULT_PUBLISH_WINDOW_SECS: i64 = 30;

/// `OrderCancelled.cause`.
pub const CAUSE_EXPIRED: u8 = 0;
pub const CAUSE_PAUSED: u8 = 1;
pub const CAUSE_SETTLED: u8 = 2;
pub const CAUSE_POSITION_GONE: u8 = 3;
pub const CAUSE_CLAIM_GONE: u8 = 4;

pub fn min_delay(m: &Market) -> i64 {
    if m.min_delay_secs == 0 { DEFAULT_MIN_DELAY_SECS } else { m.min_delay_secs as i64 }
}

pub fn publish_window(m: &Market) -> i64 {
    if m.publish_window_secs == 0 { DEFAULT_PUBLISH_WINDOW_SECS } else { m.publish_window_secs as i64 }
}

/// `t* = max(t_c, p_c) + min_delay`, refused (ClockBehindFeed) when the
/// pinned feed is more than `min_delay` ahead of the clock; the lead
/// estimate is 0 (D57 (3)).
pub fn target_time(t_c: i64, p_c: i64, min_delay: i64) -> Result<i64, Rej> {
    if p_c as i128 - t_c as i128 > min_delay as i128 {
        return Err(core("ClockBehindFeed"));
    }
    i64::try_from(t_c.max(p_c) as i128 + min_delay as i128).map_err(|_| core("MathOverflow"))
}

/// `(t*, exec_deadline)` for a commit at `t_c` with the pinned publish time `p_c`.
pub fn order_times(m: &Market, t_c: i64, p_c: i64) -> Result<(i64, i64), Rej> {
    let t = target_time(t_c, p_c, min_delay(m))?;
    let deadline = i64::try_from(t as i128 + publish_window(m) as i128 + EXEC_GRACE_SECS as i128).map_err(|_| core("MathOverflow"))?;
    Ok((t, deadline))
}

/// A pause cancels an open or a deposit committed at `t_c`: paused now, or
/// paused at or after the commit even if unpaused since (D57).
pub fn pause_cancels(m: &Market, t_c: i64) -> bool {
    m.is_paused || (m.paused_at != 0 && m.paused_at >= t_c)
}

/// The price a commit reads from the pinned account: price checks, no age.
fn pinned_price(m: &Market, o: &OracleView) -> Result<u64, Rej> {
    validated(m, o.price, o.conf).map_err(core)
}

/// `validate_price` on a 6-dp price and confidence (the sim publishes them
/// at expo −8, exact): the refusal's error name, or the price.
pub fn validated(m: &Market, price: u64, conf: u64) -> Result<u64, &'static str> {
    if price == 0 {
        return Err("InvalidOraclePrice");
    }
    let limit = if m.max_confidence_bps == 0 { crate::predict::DEFAULT_MAX_CONFIDENCE_BPS } else { m.max_confidence_bps };
    if conf as u128 * 10_000 > price as u128 * limit as u128 {
        return Err("OracleConfidenceTooWide");
    }
    if price < m.min_oracle_price {
        return Err("OraclePriceBelowFloor");
    }
    Ok(price)
}

/// The pool-params rule (D57): a due proposal is applied by the commit
/// (InvalidPoolParams if it no longer validates), one due before the
/// order's deadline refuses it. Returns whether it applied one.
pub fn params_for_order(st: &mut St, now: i64, deadline: i64) -> Result<bool, Rej> {
    let at = st.pool.pending_params_at;
    if at == 0 {
        return Ok(false);
    }
    if now >= at {
        if !st.pool.pending_params.validate(&st.m) {
            return Err(core("InvalidPoolParams"));
        }
        st.pool.params = st.pool.pending_params;
        st.pool.pending_params = Default::default();
        st.pool.pending_params_at = 0;
        return Ok(true);
    }
    if deadline > at {
        return Err(core("PoolParamsChangePending"));
    }
    Ok(false)
}

/// The feed-rotation rule (D57): no rotation due before the deadline.
pub fn oracle_for_order(m: &Market, deadline: i64) -> Result<(), Rej> {
    if m.pending_oracle_at != 0 && deadline > m.pending_oracle_at {
        return Err(core("OracleChangePending"));
    }
    Ok(())
}

/// The write-off every commit but commit_close and every priced execution
/// makes first (`write_off_due`): each side whose own pending is 24 open
/// hours old. Returns the amount.
pub fn write_off_due(st: &mut St, now: i64) -> u64 {
    let mut w = 0u64;
    let m = st.m.clone();
    for (pending, since) in [
        (&mut st.pool.pending_bad_debt_long, &mut st.pool.pending_since_long),
        (&mut st.pool.pending_bad_debt_short, &mut st.pool.pending_since_short),
    ] {
        if *pending > 0 && model::pending_age(&m, *since, now) >= pm::ADL_WRITE_OFF_SECS {
            w = w.saturating_add(*pending);
            *pending = 0;
            *since = 0;
        }
    }
    st.pool.bad_debt_written_off_cum = st.pool.bad_debt_written_off_cum.saturating_add(w);
    w
}

/// A drawdown peak touched at `now` with a valuation of `nps` (D12).
fn touched(nps_peak: u64, at: i64, nps: u64, now: i64) -> (u64, i64) {
    if pm::peak_resets(nps, nps_peak, at, now) {
        (nps, now)
    } else {
        (nps_peak, at)
    }
}

fn reserve(u: &mut UserAccount, x: u64) -> Result<(), Rej> {
    u.collateral_balance = u.collateral_balance.checked_sub(x).ok_or(core("InsufficientCollateral"))?;
    u.reserved_collateral = u.reserved_collateral.checked_add(x).ok_or(core("MathOverflow"))?;
    Ok(())
}

/// The reserve `x` back to the free balance less `charge`, the keeper fee.
fn release(u: &mut UserAccount, x: u64, charge: u64) -> Result<(), Rej> {
    let back = x.checked_sub(charge).ok_or(core("BucketUnderflow"))?;
    u.reserved_collateral = u.reserved_collateral.checked_sub(x).ok_or(core("BucketUnderflow"))?;
    u.collateral_balance = u.collateral_balance.checked_add(back).ok_or(core("MathOverflow"))?;
    Ok(())
}

/// An open's cap reservation (D57 (1)): its size of OI and of pending buys
/// (a long) or sells, and its notional bound of house notional.
fn reserve_open(m: &mut Market, u: &mut UserAccount, side: Side, size: u64, bound: u64, add: bool) -> Result<(), Rej> {
    let (oi, flow) = match side {
        Side::Long => (&mut m.pending_long_oi, &mut m.pending_buy_size),
        Side::Short => (&mut m.pending_short_oi, &mut m.pending_sell_size),
    };
    if add {
        *oi = oi.checked_add(size).ok_or(core("MathOverflow"))?;
        *flow = flow.checked_add(size).ok_or(core("MathOverflow"))?;
        u.pending_house_notional = u.pending_house_notional.checked_add(bound).ok_or(core("MathOverflow"))?;
    } else {
        *oi = oi.checked_sub(size).ok_or(core("BucketUnderflow"))?;
        *flow = flow.checked_sub(size).ok_or(core("BucketUnderflow"))?;
        u.pending_house_notional = u.pending_house_notional.checked_sub(bound).ok_or(core("BucketUnderflow"))?;
    }
    Ok(())
}

/// A close's net reservation: closing a long sells, closing a short buys.
fn reserve_close(m: &mut Market, side: Side, size: u64, add: bool) -> Result<(), Rej> {
    let flow = match side {
        Side::Long => &mut m.pending_sell_size,
        Side::Short => &mut m.pending_buy_size,
    };
    *flow = if add { flow.checked_add(size).ok_or(core("MathOverflow"))? } else { flow.checked_sub(size).ok_or(core("BucketUnderflow"))? };
    Ok(())
}

/// The keeper fee to the executor's UserAccount `k` (its free balance):
/// nothing when it executes without one, or is the owner (who passes none).
fn pay(k: Option<&mut UserAccount>, want: u64) -> u64 {
    match k {
        Some(k) => {
            k.collateral_balance += want;
            want
        }
        None => 0,
    }
}

/// An open's notional bound (`open_notional_bound`): the most a fill within
/// the bounds can add to the house notional.
pub fn open_bound(buy: bool, size: u64, acceptable_price: u64, max_collateral: u64, leverage: u32) -> Option<u64> {
    if leverage == 0 {
        return None;
    }
    let by_margin = max_collateral as u128 * leverage as u128 / 1_000;
    let bound = if buy { by_margin.min(size as u128 * acceptable_price as u128 / 1_000_000) } else { by_margin };
    u64::try_from(bound).ok()
}

/// The open fee reserved on the bound, rounded up.
pub fn fee_reserve(bound: u64, open_fee_bps: u16) -> Option<u64> {
    u64::try_from(pm::ceil_u(bound as u128 * open_fee_bps as u128, 10_000)).ok()
}

/// The keys an order's accounts live at.
#[derive(Clone, Copy, Debug, Default)]
pub struct Keys {
    pub owner: Pubkey,
    pub market: Pubkey,
    /// The open's Opening Position, the close's position, or the LpPosition
    pub position: Pubkey,
    pub feed_id: [u8; 32],
    pub oracle_program: Pubkey,
}

fn order_base(k: &Keys, m: &Market, kind: OrderKind, nonce: u64, p_c: i64, t_c: i64, t_star: i64, deadline: i64) -> PendingOrder {
    PendingOrder {
        owner: k.owner, market: k.market, kind, nonce, position: k.position, keeper_fee: m.keeper_fee, feed_id: k.feed_id,
        oracle_program: k.oracle_program, anchor_publish_time: p_c, committed_at: t_c, target_time: t_star, exec_deadline: deadline,
        ..Default::default()
    }
}

/// What a landed commit wrote besides the market, pool and accounts.
#[derive(Clone)]
pub struct Committed {
    pub order: PendingOrder,
    /// An open's Opening Position
    pub position: Option<Position>,
    /// Bad debt due for write-off that the commit wrote off
    pub written_off: u64,
    /// A due pool-params proposal the commit applied
    pub applied_params: bool,
}

// --- commits --------------------------------------------------------------------------

/// commit_order: the account constraints (settled, then paused), the
/// pinned anchor and its price, t* and the deadline, the params and
/// feed-rotation rules, the due write-off, then open_commit_check's steps
/// and cap option A at the pinned price; then the reserve, the cap
/// reservations and the nonce.
pub fn commit_order(st: &mut St, u: &mut UserAccount, pinned: &OracleView, t_c: i64, p: &CommitOrderParams, k: &Keys) -> Result<Committed, Rej> {
    if model::settled(&st.m) {
        return Err(core("MarketSettled"));
    }
    if st.m.is_paused {
        return Err(core("MarketPaused"));
    }
    let mark = pinned_price(&st.m, pinned)?;
    let p_c = pinned.published_at;
    let (t_star, deadline) = order_times(&st.m, t_c, p_c)?;
    let applied_params = params_for_order(st, t_c, deadline)?;
    oracle_for_order(&st.m, deadline)?;
    let written_off = write_off_due(st, t_c);
    let side = match p.side {
        0 => Side::Long,
        1 => Side::Short,
        _ => return Err(core("InvalidPositionSide")),
    };
    if p.size == 0 {
        return Err(core("PositionTooSmall"));
    }
    if p.leverage == 0 || p.leverage > st.m.max_leverage {
        return Err(core("ExcessiveLeverage"));
    }
    if !model::in_session(&st.m, t_c) {
        return Err(core("MarketClosed"));
    }
    if p.acceptable_price == 0 {
        return Err(core("PriceBoundRequired"));
    }
    if p.max_collateral == 0 {
        return Err(core("InvalidOrderParams"));
    }
    if st.pool.lp_shares == 0 {
        return Err(core("PoolHasNoLps"));
    }
    let (oi, pending) = match side {
        Side::Long => (st.m.long_open_interest, st.m.pending_long_oi),
        Side::Short => (st.m.short_open_interest, st.m.pending_short_oi),
    };
    if !model::oi_fits(oi, pending, p.size, st.m.max_open_interest) {
        return Err(core("OpenInterestCapExceeded"));
    }
    if !model::in_session(&st.m, t_star) {
        return Err(core("MarketClosed"));
    }
    // The leverage under the higher initial margin of t* and the deadline
    let im = model::margin_ratios(&st.m, t_star).0.max(model::margin_ratios(&st.m, deadline).0);
    if p.leverage as u64 * im as u64 > 10_000_000 {
        return Err(core("ExcessiveLeverage"));
    }
    let buy = side == Side::Long;
    let n_a = p.size as u128 * p.acceptable_price as u128 / 1_000_000;
    if buy && n_a == 0 {
        return Err(core("PositionTooSmall"));
    }
    if !buy && (p.max_collateral as u128) < pm::ceil_u(n_a * 1_000, p.leverage as u128) {
        return Err(core("MaxCollateralExceeded"));
    }
    let bound = open_bound(buy, p.size, p.acceptable_price, p.max_collateral, p.leverage).ok_or(core("MathOverflow"))?;
    // ORDER_BAND_BPS: bounds that could fill near the pinned price
    let a = p.acceptable_price as u128 * 10_000;
    let in_band = if buy { a >= mark as u128 * (10_000 - ORDER_BAND_BPS) } else { a <= mark as u128 * (10_000 + ORDER_BAND_BPS) };
    if !in_band {
        return Err(core("SlippageExceeded"));
    }
    let at_mark = p.size as u128 * mark as u128 / 1_000_000;
    if (bound as u128) < at_mark * (10_000 - ORDER_BAND_BPS) / 10_000 {
        return Err(core("MaxCollateralExceeded"));
    }
    let fee = fee_reserve(bound, st.pool.params.open_fee_bps).ok_or(core("MathOverflow"))?;
    let reserved = p.max_collateral.checked_add(fee).and_then(|x| x.checked_add(st.m.keeper_fee)).ok_or(core("MathOverflow"))?;
    if reserved > u.collateral_balance {
        return Err(core("InsufficientCollateral"));
    }
    // Cap option A at the pinned price, the peak as commit's touch would leave it
    let v = model::view(&st.pool, &st.m, mark, t_c)?;
    let (peak, peak_at) = touched(st.pool.nps_peak, st.pool.nps_peak_at, v.nps, t_c);
    let house = u.house_entry_notional.checked_add(u.pending_house_notional).ok_or(core("MathOverflow"))?;
    let params = st.pool.params;
    model::open_caps(st, &params, &v, side, p.size, mark, mark, house, bound, pm::drawdown_bps(v.nps, peak), true)?;

    reserve(u, reserved)?;
    reserve_open(&mut st.m, u, side, p.size, bound, true)?;
    u.order_nonce = p.nonce;
    let order = PendingOrder {
        side, leverage: p.leverage, size: p.size, acceptable_price: p.acceptable_price, max_collateral: p.max_collateral, reserved,
        open_fee_bps: params.open_fee_bps, skew_scale: params.skew_scale, max_impact_bps: params.max_impact_bps,
        dd_freeze_bps: params.dd_freeze_bps, nps_peak: peak, nps_peak_at: peak_at,
        ..order_base(k, &st.m, OrderKind::Open, p.nonce, p_c, t_c, t_star, deadline)
    };
    let position = Position {
        owner: k.owner, market: k.market, side, leverage: p.leverage, status: PositionStatus::Opening,
        execution_source: ExecutionSource::OrderBook, ..Default::default()
    };
    Ok(Committed { order, position: Some(position), written_off, applied_params })
}

/// commit_close: the position's constraints (the owner's, Open, not already
/// close-pending), not settled, the pinned anchor, t*, the params and
/// feed-rotation rules (no write-off), the session at the clock and at t*,
/// the exit-cap rule at the pinned price; then `min(keeper_fee, free)`
/// reserved, the close's net reservation and the nonces. No referral: the
/// sim's traders have none.
pub fn commit_close(st: &mut St, u: &mut UserAccount, pos: &mut Position, pinned: &OracleView, t_c: i64, nonce: u64, acceptable_price: u64, k: &Keys) -> Result<Committed, Rej> {
    if model::settled(&st.m) {
        return Err(core("MarketSettled"));
    }
    if pos.owner != k.owner {
        return Err(core("Unauthorized"));
    }
    if pos.status == PositionStatus::Opening {
        return Err(core("PositionNotOpen"));
    }
    if pos.status != PositionStatus::Open {
        return Err(core("PositionAlreadyClosed"));
    }
    if pos.close_order_nonce != 0 {
        return Err(core("ClosePending"));
    }
    let mark = pinned_price(&st.m, pinned)?;
    let p_c = pinned.published_at;
    let (t_star, deadline) = order_times(&st.m, t_c, p_c)?;
    let applied_params = params_for_order(st, t_c, deadline)?;
    oracle_for_order(&st.m, deadline)?;
    for t in [t_c, t_star] {
        if !model::in_session(&st.m, t) {
            return Err(core("MarketClosed"));
        }
    }
    let v = model::view(&st.pool, &st.m, mark, t_c)?;
    model::reserved_close_caps(st, &v, pos.side, pos.size, mark, mark)?;

    let reserved = st.m.keeper_fee.min(u.collateral_balance);
    reserve(u, reserved)?;
    reserve_close(&mut st.m, pos.side, pos.size, true)?;
    u.order_nonce = nonce;
    pos.close_order_nonce = nonce;
    let order = PendingOrder {
        side: pos.side, size: pos.size, acceptable_price, reserved,
        ..order_base(k, &st.m, OrderKind::Close, nonce, p_c, t_c, t_star, deadline)
    };
    Ok(Committed { order, position: None, written_off: 0, applied_params })
}

/// commit_lp_deposit: not settled, not paused, the pinned publish time only
/// (no price), t*, the rules, the due write-off, then the amount, LPs, the
/// session at the clock, the session and `Q` at t* (no funding gate), no
/// pending bad debt, and `amount + keeper_fee` within the free balance.
pub fn commit_lp_deposit(st: &mut St, u: &mut UserAccount, pinned_publish: i64, t_c: i64, nonce: u64, amount: u64, min_shares_out: u64, k: &Keys) -> Result<Committed, Rej> {
    if model::settled(&st.m) {
        return Err(core("MarketSettled"));
    }
    if st.m.is_paused {
        return Err(core("MarketPaused"));
    }
    let (t_star, deadline) = order_times(&st.m, t_c, pinned_publish)?;
    let applied_params = params_for_order(st, t_c, deadline)?;
    oracle_for_order(&st.m, deadline)?;
    let written_off = write_off_due(st, t_c);
    if amount == 0 {
        return Err(core("InvalidLpAmount"));
    }
    if st.pool.lp_shares == 0 {
        return Err(core("PoolHasNoLps"));
    }
    if !model::in_session(&st.m, t_c) || !model::in_session(&st.m, t_star) {
        return Err(core("MarketClosed"));
    }
    if model::in_lp_quiet(&st.m, &st.pool.params, t_star) {
        return Err(core("LpFlowWindowClosed"));
    }
    if model::adl_required(&st.pool) {
        return Err(core("PoolAdlPending"));
    }
    let reserved = amount.checked_add(st.m.keeper_fee).ok_or(core("MathOverflow"))?;
    if reserved > u.collateral_balance {
        return Err(core("InsufficientCollateral"));
    }
    reserve(u, reserved)?;
    u.order_nonce = nonce;
    let order = PendingOrder {
        side: Side::Long, size: amount, reserved, min_shares_out,
        ..order_base(k, &st.m, OrderKind::LpDeposit, nonce, pinned_publish, t_c, t_star, deadline)
    };
    Ok(Committed { order, position: None, written_off, applied_params })
}

/// commit_lp_withdraw: not settled, the pinned anchor and its price, t*, the
/// rules, the due write-off, then a matured request inside its claim window
/// with no claim on it, the session at the clock, the exit gates at t* (no
/// funding gate), no pending bad debt; `min(keeper_fee, free)` reserved,
/// the claim marker, and the drawdown peak as commit's touch would leave it.
pub fn commit_lp_withdraw(st: &mut St, u: &mut UserAccount, lp: &mut LpPosition, pinned: &OracleView, t_c: i64, nonce: u64, k: &Keys) -> Result<Committed, Rej> {
    if model::settled(&st.m) {
        return Err(core("MarketSettled"));
    }
    let mark = pinned_price(&st.m, pinned)?;
    let p_c = pinned.published_at;
    let (t_star, deadline) = order_times(&st.m, t_c, p_c)?;
    let applied_params = params_for_order(st, t_c, deadline)?;
    oracle_for_order(&st.m, deadline)?;
    let written_off = write_off_due(st, t_c);
    if lp.pending_shares == 0 {
        return Err(core("NoWithdrawalPending"));
    }
    if lp.claim_nonce != 0 {
        return Err(core("WithdrawalClaimPending"));
    }
    if t_c < lp.unlock_at {
        return Err(core("WithdrawalDelayNotElapsed"));
    }
    let p = st.pool.params;
    if lp.claim_window_secs > 0 {
        let window = pm::effective_claim_window_secs(st.m.session_schedule, lp.claim_window_secs, p.weekend_cap_window_secs, p.lp_reopen_quiet_secs);
        if ses::open_seconds_between(st.m.session_schedule, lp.unlock_at, t_c) as u64 > window {
            return Err(core("WithdrawalExpired"));
        }
    }
    if !model::in_session(&st.m, t_c) || !model::in_session(&st.m, t_star) {
        return Err(core("MarketClosed"));
    }
    if model::in_pool_window(&st.m, &p, t_star) || model::in_lp_quiet(&st.m, &p, t_star) {
        return Err(core("LpFlowWindowClosed"));
    }
    if model::adl_required(&st.pool) {
        return Err(core("PoolAdlPending"));
    }
    let reserved = st.m.keeper_fee.min(u.collateral_balance);
    let v = model::view(&st.pool, &st.m, mark, t_c)?;
    let (peak, peak_at) = touched(st.pool.nps_peak, st.pool.nps_peak_at, v.nps, t_c);
    reserve(u, reserved)?;
    u.order_nonce = nonce;
    lp.claim_nonce = nonce;
    let order = PendingOrder {
        side: Side::Long, size: lp.pending_shares, reserved, nps_peak: peak, nps_peak_at: peak_at,
        ..order_base(k, &st.m, OrderKind::LpWithdraw, nonce, p_c, t_c, t_star, deadline)
    };
    Ok(Committed { order, position: None, written_off, applied_params })
}

// --- executions ------------------------------------------------------------------------

/// The update an executor passes: the Pythnet update it holds, and what the
/// account it sits in is (the market's pinned account, owned by the oracle
/// program, Full, the order's feed id).
#[derive(Clone, Copy, Debug)]
pub struct UpdateIn {
    pub u: PythUpdate,
    pub pinned: bool,
    pub owner_ok: bool,
    pub full: bool,
    pub feed_ok: bool,
}

impl UpdateIn {
    pub fn pinned(u: PythUpdate) -> UpdateIn {
        UpdateIn { u, pinned: true, owner_ok: true, full: true, feed_ok: true }
    }
}

/// The qualifying update as read: its price (0 when refused) and the refusal.
#[derive(Clone, Copy, Debug)]
struct OrderPx {
    mid: u64,
    rejection: Option<&'static str>,
    u: PythUpdate,
}

impl OrderPx {
    /// The fill base moved against the trader by the confidence (D57 (6)).
    fn adverse(&self, buy: bool) -> Option<u64> {
        if self.rejection.is_some() || self.u.conf >= self.u.price {
            return None;
        }
        Some(if buy { self.u.price + self.u.conf } else { self.u.price - self.u.conf })
    }
}

/// read_order_update: the account (only the pinned one under a non-Receiver
/// oracle program), its owner, Full, the snapshot feed id, the window of the
/// order's own publish deadline; the price checks are not an error.
fn read_order_update(m: &Market, o: &PendingOrder, upd: &UpdateIn) -> Result<OrderPx, Rej> {
    if !upd.pinned && !perps_core::pyth_push::is_pyth_receiver(&o.oracle_program) {
        return Err(core("InvalidOracleAccount"));
    }
    if !upd.owner_ok {
        return Err(core("InvalidOracleAccount"));
    }
    if !upd.full {
        return Err(core("OracleNotFullyVerified"));
    }
    if !upd.feed_ok {
        return Err(core("OracleFeedIdMismatch"));
    }
    let window = o.exec_deadline - EXEC_GRACE_SECS - o.target_time;
    if !model::order_window_ok(upd.u.prev_publish_time, upd.u.publish_time, o.target_time, window) {
        return Err(core("PriceOutsideOrderWindow"));
    }
    Ok(match validated(m, upd.u.price, upd.u.conf) {
        Ok(mid) => OrderPx { mid, rejection: None, u: upd.u },
        Err(r) => OrderPx { mid: 0, rejection: Some(r), u: upd.u },
    })
}

/// How an order ended, as its event reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Filled {
        keeper_fee: u64,
        refund: u64,
        /// The update's publish time and prev, its price, the fill base and
        /// the execution price (for LP orders all three the update's price)
        publish_time: i64,
        prev_publish_time: i64,
        oracle_price: u64,
        fill_price: u64,
        exec_price: u64,
    },
    NotFilled {
        reason: &'static str,
        trader_caused: bool,
        keeper_fee: u64,
        refund: u64,
        publish_time: i64,
        oracle_price: u64,
        exec_price: u64,
    },
    Cancelled {
        cause: u8,
        refund: u64,
    },
}

impl Outcome {
    pub fn keeper_fee(&self) -> u64 {
        match self {
            Outcome::Filled { keeper_fee, .. } | Outcome::NotFilled { keeper_fee, .. } => *keeper_fee,
            Outcome::Cancelled { .. } => 0,
        }
    }
}

/// An execution's prediction: the outcome, and what the transaction wrote
/// besides the accounts (for the checks of its other events and amounts).
#[derive(Clone, Debug)]
pub struct Executed {
    pub outcome: Outcome,
    /// The funding crank to t*
    pub funding: Option<model::FundingEv>,
    pub written_off: u64,
    /// A close's realization
    pub close: Option<model::CloseOut>,
    /// An open fill's quote: (exec, notional, margin, fee)
    pub open: Option<(u64, u64, u64, u64)>,
    /// An LP fill: shares minted (deposit) or value paid (claim)
    pub lp: Option<u64>,
}

impl Executed {
    fn new(outcome: Outcome) -> Executed {
        Executed { outcome, funding: None, written_off: 0, close: None, open: None, lp: None }
    }
}

/// Whether a miss is the trader's own, and so pays the keeper fee (D57 (5)):
/// an open's price bound, collateral bound or dust; a close's price bound;
/// never an LP order's.
pub fn trader_caused(kind: OrderKind, reason: &str) -> bool {
    match kind {
        OrderKind::Open => matches!(reason, "SlippageExceeded" | "MaxCollateralExceeded" | "PositionTooSmall"),
        OrderKind::Close => reason == "SlippageExceeded",
        OrderKind::LpDeposit | OrderKind::LpWithdraw => false,
    }
}

/// execute_order and execute_lp_order's first checks: before the deadline,
/// at or after t*, the right instruction for the kind.
fn ready(o: &PendingOrder, now: i64, lp: bool) -> Result<(), Rej> {
    if now >= o.exec_deadline {
        return Err(core("PastExecDeadline"));
    }
    if now < o.target_time {
        return Err(core("OrderNotReady"));
    }
    let is_lp = matches!(o.kind, OrderKind::LpDeposit | OrderKind::LpWithdraw);
    if is_lp != lp {
        return Err(core("InvalidOrderParams"));
    }
    Ok(())
}

/// execute_order of an open order: a price-free cancellation (settled, or a
/// pause since the commit), else the update, the due write-off, the
/// reservations released, then the fill or the miss at t*. `pos` is the
/// Opening Position; `None` after (closed) unless it filled. `k` is the
/// executor's UserAccount when it passes one (never the owner's).
#[allow(clippy::too_many_arguments)]
pub fn execute_open(st: &mut St, u: &mut UserAccount, k: Option<&mut UserAccount>, o: &PendingOrder, pos: &mut Option<Position>, upd: &UpdateIn, now: i64) -> Result<Executed, Rej> {
    ready(o, now, false)?;
    let bound = open_bound(o.side == Side::Long, o.size, o.acceptable_price, o.max_collateral, o.leverage).ok_or(core("BucketUnderflow"))?;
    let cause = if model::settled(&st.m) {
        Some(CAUSE_SETTLED)
    } else if pause_cancels(&st.m, o.committed_at) {
        Some(CAUSE_PAUSED)
    } else {
        None
    };
    if let Some(cause) = cause {
        reserve_open(&mut st.m, u, o.side, o.size, bound, false)?;
        release(u, o.reserved, 0)?;
        *pos = None;
        return Ok(Executed::new(Outcome::Cancelled { cause, refund: o.reserved }));
    }
    let px = read_order_update(&st.m, o, upd)?;
    let written_off = write_off_due(st, now);
    reserve_open(&mut st.m, u, o.side, o.size, bound, false)?;
    let t_star = o.target_time;
    let buy = o.side == Side::Long;
    let fee_reserved = o.reserved.checked_sub(o.max_collateral).and_then(|x| x.checked_sub(o.keeper_fee)).ok_or(core("BucketUnderflow"))?;
    // decide_open
    let mut funding = None;
    let decided: Result<(u64, u64, u64, u64, model::PoolView, u64), (&'static str, u64)> = (|| {
        if let Some(r) = px.rejection {
            return Err((r, 0));
        }
        if o.leverage == 0 || o.leverage > st.m.max_leverage {
            return Err(("ExcessiveLeverage", 0));
        }
        if model::settled(&st.m) {
            return Err(("MarketSettled", 0));
        }
        if !model::in_session(&st.m, t_star) || !ses::open_throughout(st.m.session_schedule, t_star, px.u.publish_time) {
            return Err(("MarketClosed", 0));
        }
        let fill_base = if st.m.conf_adverse_fill { px.adverse(buy) } else { Some(px.mid) };
        let Some(fill_base) = fill_base else { return Err(("InvalidOraclePrice", 0)) };
        funding = model::crank(&mut st.m, px.mid, t_star);
        let margin_time = if model::margin_ratios(&st.m, o.exec_deadline).0 > model::margin_ratios(&st.m, t_star).0 { o.exec_deadline } else { t_star };
        // The pool's params with the commit's snapshot of the fill-relevant ones (D57 (13))
        let p = perps_core::state::PoolParams {
            open_fee_bps: o.open_fee_bps, skew_scale: o.skew_scale, max_impact_bps: o.max_impact_bps, dd_freeze_bps: o.dd_freeze_bps,
            ..st.pool.params
        };
        let delta = model::sign(o.side) * o.size as i128;
        let skew = model::net(&st.m);
        let miss_exec = pm::skew_price_raw(fill_base, skew, delta, p.skew_scale, p.max_impact_bps).and_then(|e| u64::try_from(e).ok()).unwrap_or(0);
        if st.pool.lp_shares == 0 {
            return Err(("PoolHasNoLps", miss_exec));
        }
        let raw = pm::skew_price_raw(fill_base, skew, delta, p.skew_scale, p.max_impact_bps).ok_or(("MathOverflow", 0))?;
        if raw <= 0 {
            return Err(("InvalidOraclePrice", miss_exec));
        }
        let exec = raw as u64;
        if !(if buy { exec <= o.acceptable_price } else { exec >= o.acceptable_price }) {
            return Err(("SlippageExceeded", miss_exec));
        }
        let notional = u64::try_from(o.size as u128 * exec as u128 / 1_000_000).map_err(|_| ("MathOverflow", 0))?;
        if notional == 0 {
            return Err(("PositionTooSmall", miss_exec));
        }
        let Some(margin) = model::venue_margin(&st.m, o.side, o.size, exec, px.mid, o.leverage, margin_time) else {
            return Err(("ExcessiveLeverage", miss_exec));
        };
        let fee = u64::try_from(pm::ceil_u(notional as u128 * o.open_fee_bps as u128, 10_000)).map_err(|_| ("MathOverflow", 0))?;
        if margin > o.max_collateral {
            return Err(("MaxCollateralExceeded", miss_exec));
        }
        if fee > fee_reserved {
            // An invariant: the transaction reverts
            return Err(("BucketUnderflow", u64::MAX));
        }
        let skew_v = if model::settled(&st.m) { 0 } else { p.skew_scale };
        let v = pm::pool_view_raw(&model::pool_state(&st.pool), st.m.long_open_interest, st.m.short_open_interest, st.m.cumulative_funding, px.mid, t_star,
            p.redeem_loss_haircut_bps, skew_v, p.max_impact_bps).ok_or(("MathOverflow", u64::MAX))?;
        let (peak, _) = touched(o.nps_peak, o.nps_peak_at, v.nps, t_star);
        if let Err(r) = model::open_caps(st, &p, &v, o.side, o.size, px.mid, exec, u.house_entry_notional, notional, pm::drawdown_bps(v.nps, peak), false) {
            return Err((r.1, miss_exec));
        }
        Ok((exec, notional, margin, fee, v, fill_base))
    })();
    match decided {
        Err(("MathOverflow", _)) => Err(core("MathOverflow")),
        Err(("BucketUnderflow", _)) => Err(core("BucketUnderflow")),
        Err((reason, exec)) => {
            let caused = trader_caused(OrderKind::Open, reason);
            let want = if caused { o.keeper_fee.min(o.reserved) } else { 0 };
            let fee = pay(k, want);
            release(u, o.reserved, fee)?;
            *pos = None;
            let outcome = Outcome::NotFilled {
                reason, trader_caused: caused, keeper_fee: fee, refund: o.reserved - fee, publish_time: px.u.publish_time, oracle_price: px.mid, exec_price: exec,
            };
            Ok(Executed { funding, written_off, ..Executed::new(outcome) })
        }
        Ok((exec, notional, margin, fee, v, fill_base)) => {
            // The pool's own peak, touched at the clock with the t* valuation
            let (pk, pk_at) = touched(st.pool.nps_peak, st.pool.nps_peak_at, v.nps, now);
            st.pool.nps_peak = pk;
            st.pool.nps_peak_at = pk_at;
            let total = margin + fee;
            u.reserved_collateral = u.reserved_collateral.checked_sub(total).ok_or(core("BucketUnderflow"))?;
            st.pool.free_collateral = st.pool.free_collateral.checked_sub(total).ok_or(core("BucketUnderflow"))?;
            st.pool.position_collateral += margin;
            model::distribute_fee(&mut st.m, &mut st.pool, fee)?;
            let f = st.m.cumulative_funding;
            model::pool_add(&mut st.pool, o.side, o.size, exec, f)?;
            match o.side {
                Side::Long => st.m.long_open_interest += o.size,
                Side::Short => st.m.short_open_interest += o.size,
            }
            u.house_entry_notional += notional;
            let left = o.reserved - margin - fee;
            let kf = pay(k, o.keeper_fee.min(left));
            release(u, left, kf)?;
            *pos = Some(Position {
                owner: o.owner, market: o.market, side: o.side, size: o.size, collateral: margin, entry_price: exec, leverage: o.leverage,
                realized_pnl: 0, last_funding_payment: f, opened_at: t_star, last_updated_at: t_star, status: PositionStatus::Open,
                execution_source: ExecutionSource::OrderBook, bump: 0, opened_price: exec, close_order_nonce: 0,
                last_fill_publish_time: px.u.publish_time,
            });
            st.m.total_positions += 1;
            st.m.total_trades += 1;
            u.total_positions += 1;
            u.total_trades += 1;
            let outcome = Outcome::Filled {
                keeper_fee: kf, refund: left - kf, publish_time: px.u.publish_time, prev_publish_time: px.u.prev_publish_time,
                oracle_price: px.mid, fill_price: fill_base, exec_price: exec,
            };
            Ok(Executed { funding, written_off, open: Some((exec, notional, margin, fee)), ..Executed::new(outcome) })
        }
    }
}

/// execute_order of a close order: a price-free cancellation (settled, or a
/// position the order no longer closes), else the update, the due
/// write-off, the net reservation released and the pending mark cleared,
/// then the fill (payout to the free balance, the keeper fee from the payout
/// first, then from the reserve) or the miss at t*.
pub fn execute_close(st: &mut St, u: &mut UserAccount, mut k: Option<&mut UserAccount>, o: &PendingOrder, pos: &mut Position, upd: &UpdateIn, now: i64) -> Result<Executed, Rej> {
    ready(o, now, false)?;
    let still = pos.status == PositionStatus::Open && pos.close_order_nonce == o.nonce;
    let cause = if model::settled(&st.m) {
        Some(CAUSE_SETTLED)
    } else if !still {
        Some(CAUSE_POSITION_GONE)
    } else {
        None
    };
    if let Some(cause) = cause {
        reserve_close(&mut st.m, o.side, o.size, false)?;
        release(u, o.reserved, 0)?;
        if pos.close_order_nonce == o.nonce {
            pos.close_order_nonce = 0;
        }
        return Ok(Executed::new(Outcome::Cancelled { cause, refund: o.reserved }));
    }
    let px = read_order_update(&st.m, o, upd)?;
    let written_off = write_off_due(st, now);
    reserve_close(&mut st.m, o.side, o.size, false)?;
    pos.close_order_nonce = 0;
    let t_star = o.target_time;
    let buy = pos.side == Side::Short;
    let mut funding = None;
    let mut work = (st.clone(), pos.clone(), u.clone());
    let decided: Result<(model::CloseOut, u64), (&'static str, u64)> = (|| {
        if let Some(r) = px.rejection {
            return Err((r, 0));
        }
        if !model::in_session(&st.m, t_star) || !ses::open_throughout(st.m.session_schedule, t_star, px.u.publish_time) {
            return Err(("MarketClosed", 0));
        }
        let fill_base = if st.m.conf_adverse_fill { px.adverse(buy) } else { Some(px.mid) };
        let Some(fill_base) = fill_base else { return Err(("InvalidOraclePrice", 0)) };
        let delta = -model::sign(pos.side) * pos.size as i128;
        let raw = pm::skew_price_raw(fill_base, model::net(&st.m), delta, st.pool.params.skew_scale, st.pool.params.max_impact_bps).ok_or(("MathOverflow", 0))?;
        if raw <= 0 {
            return Err(("InvalidOraclePrice", 0));
        }
        let exec = raw as u64;
        if o.acceptable_price != 0 && !(if buy { exec <= o.acceptable_price } else { exec >= o.acceptable_price }) {
            return Err(("SlippageExceeded", exec));
        }
        funding = model::crank(&mut st.m, px.mid, t_star);
        work = (st.clone(), pos.clone(), u.clone());
        let (ws, wp, wu) = (&mut work.0, &mut work.1, &mut work.2);
        match model::settle_close_with(ws, wp, wu, px.mid, exec, t_star, now, false) {
            Ok(out) => Ok((out, fill_base)),
            Err(r) if r.1 == "MathOverflow" || r.1 == "BucketUnderflow" => Err(("MathOverflow", u64::MAX)),
            Err(r) => Err((r.1, exec)),
        }
    })();
    match decided {
        Err(("MathOverflow", u64::MAX)) | Err(("MathOverflow", 0)) => Err(core("MathOverflow")),
        Err((reason, exec)) => {
            let caused = trader_caused(OrderKind::Close, reason);
            let want = if caused { o.keeper_fee.min(o.reserved) } else { 0 };
            let fee = pay(k, want);
            release(u, o.reserved, fee)?;
            let outcome = Outcome::NotFilled {
                reason, trader_caused: caused, keeper_fee: fee, refund: o.reserved - fee, publish_time: px.u.publish_time, oracle_price: px.mid, exec_price: exec,
            };
            Ok(Executed { funding, written_off, ..Executed::new(outcome) })
        }
        Ok((out, fill_base)) => {
            let (ws, wp, wu) = work;
            *st = ws;
            *pos = wp;
            *u = wu;
            let want = if k.is_some() { o.keeper_fee } else { 0 };
            let from_payout = want.min(out.payout);
            let from_reserve = (want - from_payout).min(o.reserved);
            u.collateral_balance += out.payout - from_payout;
            st.pool.free_collateral += out.payout - from_payout;
            release(u, o.reserved, from_reserve)?;
            if let Some(k) = k.as_deref_mut() {
                if want > 0 {
                    k.collateral_balance += from_payout + from_reserve;
                    st.pool.free_collateral += from_payout;
                }
            }
            let outcome = Outcome::Filled {
                keeper_fee: from_payout + from_reserve, refund: o.reserved - from_reserve, publish_time: px.u.publish_time,
                prev_publish_time: px.u.prev_publish_time, oracle_price: px.mid, fill_price: fill_base, exec_price: out.exec,
            };
            Ok(Executed { funding, written_off, close: Some(out), ..Executed::new(outcome) })
        }
    }
}

/// execute_lp_order of a deposit: a price-free cancellation (settled, or a
/// pause since the commit), else the update, the due write-off, then at t*
/// (funding cranked first): the gates, no pending debt, NAV_mint, the
/// shares, the cash cap and `min_shares_out`. A fill moves the amount from
/// the reserve into cash and charges the keeper fee; a miss returns it all.
pub fn execute_deposit(st: &mut St, u: &mut UserAccount, k: Option<&mut UserAccount>, o: &PendingOrder, lp: &mut LpPosition, upd: &UpdateIn, now: i64) -> Result<Executed, Rej> {
    ready(o, now, true)?;
    let cause = if model::settled(&st.m) {
        Some(CAUSE_SETTLED)
    } else if pause_cancels(&st.m, o.committed_at) {
        Some(CAUSE_PAUSED)
    } else {
        None
    };
    if let Some(cause) = cause {
        release(u, o.reserved, 0)?;
        return Ok(Executed::new(Outcome::Cancelled { cause, refund: o.reserved }));
    }
    let px = read_order_update(&st.m, o, upd)?;
    let written_off = write_off_due(st, now);
    let t_star = o.target_time;
    let mut funding = None;
    let decided: Result<(u64, model::PoolView), &'static str> = (|| {
        if let Some(r) = px.rejection {
            return Err(r);
        }
        let p = st.pool.params;
        if !model::in_session(&st.m, t_star) {
            return Err("MarketClosed");
        }
        if model::in_lp_quiet(&st.m, &p, t_star) {
            return Err("LpFlowWindowClosed");
        }
        if !ses::open_throughout(st.m.session_schedule, t_star, px.u.publish_time) {
            return Err("MarketClosed");
        }
        funding = model::crank(&mut st.m, px.mid, t_star);
        if !model::funding_current(&st.m, t_star) {
            return Err("FundingStale");
        }
        if model::adl_required(&st.pool) {
            return Err("PoolAdlPending");
        }
        let v = model::view(&st.pool, &st.m, px.mid, t_star).map_err(|_| "MathOverflow")?;
        if v.nav_mint <= 0 {
            return Err("PoolInsolvent");
        }
        let shares = match pm::shares_for_deposit(o.size, st.pool.lp_shares, v.nav_mint) {
            Some(s) if st.pool.lp_shares.checked_add(s).is_some() => s,
            _ => return Err("MathOverflow"),
        };
        if st.pool.max_pool_cash != 0 && v.nav_mint.max(0) as u128 + o.size as u128 > st.pool.max_pool_cash as u128 {
            return Err("PoolCashCapExceeded");
        }
        if shares == 0 || shares < o.min_shares_out {
            return Err("SlippageExceeded");
        }
        Ok((shares, v))
    })();
    let outcome = match decided {
        Err(reason) => {
            release(u, o.reserved, 0)?;
            Outcome::NotFilled {
                reason, trader_caused: false, keeper_fee: 0, refund: o.reserved, publish_time: px.u.publish_time, oracle_price: px.mid, exec_price: px.mid,
            }
        }
        Ok((shares, v)) => {
            let (pk, pk_at) = touched(st.pool.nps_peak, st.pool.nps_peak_at, v.nps, now);
            st.pool.nps_peak = pk;
            st.pool.nps_peak_at = pk_at;
            u.reserved_collateral = u.reserved_collateral.checked_sub(o.size).ok_or(core("BucketUnderflow"))?;
            st.pool.free_collateral = st.pool.free_collateral.checked_sub(o.size).ok_or(core("BucketUnderflow"))?;
            st.pool.cash += o.size;
            st.pool.lp_shares += shares;
            lp.shares += shares;
            lp.deposited_cum = lp.deposited_cum.saturating_add(o.size);
            let rest = o.reserved - o.size;
            let fee = pay(k, o.keeper_fee.min(rest));
            release(u, rest, fee)?;
            let outcome = Outcome::Filled {
                keeper_fee: fee, refund: rest - fee, publish_time: px.u.publish_time, prev_publish_time: px.u.prev_publish_time,
                oracle_price: px.mid, fill_price: px.mid, exec_price: px.mid,
            };
            return Ok(Executed { funding, written_off, lp: Some(shares), ..Executed::new(outcome) });
        }
    };
    Ok(Executed { funding, written_off, ..Executed::new(outcome) })
}

/// execute_lp_order of a claim: a price-free cancellation (the request is no
/// longer the one claimed, or settled), else the update, the due
/// write-off, then at t* (funding cranked first): the exit gates, no
/// pending debt, the drawdown block against the commit's peak, the value
/// within cash, the hard-net and weekend lines on what is left. A fill pays
/// the value into the free balance, the keeper fee from the reserve first;
/// a miss keeps the request with its marker cleared.
pub fn execute_claim(st: &mut St, u: &mut UserAccount, k: Option<&mut UserAccount>, o: &PendingOrder, lp: &mut LpPosition, upd: &UpdateIn, now: i64) -> Result<Executed, Rej> {
    ready(o, now, true)?;
    let live = lp.claim_nonce == o.nonce && lp.pending_shares == o.size;
    let cause = if !live {
        Some(CAUSE_CLAIM_GONE)
    } else if model::settled(&st.m) {
        Some(CAUSE_SETTLED)
    } else {
        None
    };
    if let Some(cause) = cause {
        release(u, o.reserved, 0)?;
        if lp.claim_nonce == o.nonce {
            lp.claim_nonce = 0;
        }
        return Ok(Executed::new(Outcome::Cancelled { cause, refund: o.reserved }));
    }
    let px = read_order_update(&st.m, o, upd)?;
    let written_off = write_off_due(st, now);
    let t_star = o.target_time;
    let mut funding = None;
    let decided: Result<(u64, model::PoolView), &'static str> = (|| {
        if let Some(r) = px.rejection {
            return Err(r);
        }
        let p = st.pool.params;
        if !model::in_session(&st.m, t_star) {
            return Err("MarketClosed");
        }
        if model::in_pool_window(&st.m, &p, t_star) || model::in_lp_quiet(&st.m, &p, t_star) {
            return Err("LpFlowWindowClosed");
        }
        if !ses::open_throughout(st.m.session_schedule, t_star, px.u.publish_time) {
            return Err("MarketClosed");
        }
        funding = model::crank(&mut st.m, px.mid, t_star);
        if !model::funding_current(&st.m, t_star) {
            return Err("FundingStale");
        }
        if model::adl_required(&st.pool) {
            return Err("PoolAdlPending");
        }
        let v = model::view(&st.pool, &st.m, px.mid, t_star).map_err(|_| "MathOverflow")?;
        let (peak, _) = touched(o.nps_peak, o.nps_peak_at, v.nps, t_star);
        if pm::dd_withdraw_blocked(pm::drawdown_bps(v.nps, peak), p.dd_withdraw_block_bps) {
            return Err("PoolWithdrawalsBlocked");
        }
        let value = pm::redeem_value(lp.pending_shares, st.pool.lp_shares, v.nav_redeem).min(lp.requested_value);
        if value > st.pool.cash {
            return Err("PoolCashInsufficient");
        }
        let b_after = (v.nav_redeem - value as i128).max(0) as u128;
        if !pm::hard_net_ok(v.net_notional, p.hard_net_bps, b_after) {
            return Err("PoolCapWouldBreach");
        }
        if pm::weekend_bound_on(p.weekend_cap_window_secs) && !pm::weekend_cap_ok(v.net_notional, model::g_bps(&st.m, &p), p.weekend_lp_loss_bps, b_after) {
            return Err("PoolCapWouldBreach");
        }
        Ok((value, v))
    })();
    let outcome = match decided {
        Err(reason) => {
            release(u, o.reserved, 0)?;
            if lp.claim_nonce == o.nonce {
                lp.claim_nonce = 0;
            }
            Outcome::NotFilled {
                reason, trader_caused: false, keeper_fee: 0, refund: o.reserved, publish_time: px.u.publish_time, oracle_price: px.mid, exec_price: px.mid,
            }
        }
        Ok((value, v)) => {
            let want = o.keeper_fee.min(o.reserved.saturating_add(value));
            let fee = if k.is_some() { want } else { 0 };
            let from_reserve = fee.min(o.reserved);
            let from_payout = fee - from_reserve;
            let (pk, pk_at) = touched(st.pool.nps_peak, st.pool.nps_peak_at, v.nps, now);
            st.pool.nps_peak = pk;
            st.pool.nps_peak_at = pk_at;
            let shares = o.size;
            st.pool.cash -= value;
            st.pool.lp_shares = st.pool.lp_shares.checked_sub(shares).ok_or(core("BucketUnderflow"))?;
            st.pool.pending_withdraw_shares = st.pool.pending_withdraw_shares.checked_sub(shares).ok_or(core("BucketUnderflow"))?;
            lp.shares = lp.shares.checked_sub(shares).ok_or(core("BucketUnderflow"))?;
            lp.withdrawn_cum = lp.withdrawn_cum.saturating_add(value);
            lp.pending_shares = 0;
            lp.requested_value = 0;
            lp.requested_at = 0;
            lp.unlock_at = 0;
            lp.claim_window_secs = 0;
            lp.claim_nonce = 0;
            release(u, o.reserved, from_reserve)?;
            u.collateral_balance += value - from_payout;
            st.pool.free_collateral += value - from_payout;
            if let Some(k) = k {
                k.collateral_balance += from_reserve + from_payout;
                st.pool.free_collateral += from_payout;
            }
            let outcome = Outcome::Filled {
                keeper_fee: fee, refund: o.reserved - from_reserve, publish_time: px.u.publish_time, prev_publish_time: px.u.prev_publish_time,
                oracle_price: px.mid, fill_price: px.mid, exec_price: px.mid,
            };
            return Ok(Executed { funding, written_off, lp: Some(value), ..Executed::new(outcome) });
        }
    };
    Ok(Executed { funding, written_off, ..Executed::new(outcome) })
}

// --- cancellations ---------------------------------------------------------------------

/// cancel_expired of an open or a close, by anyone: at or after the
/// deadline (EXPIRED), or earlier once settled, for an open once a pause
/// came after its commit, for a close once it no longer closes its
/// position; else BeforeExecDeadline. The whole reserve back, no fee.
pub fn cancel_expired(st: &mut St, u: &mut UserAccount, o: &PendingOrder, pos: &mut Option<Position>, now: i64) -> Result<Outcome, Rej> {
    let early = match o.kind {
        OrderKind::Open => pause_cancels(&st.m, o.committed_at).then_some(CAUSE_PAUSED),
        OrderKind::Close => {
            let p = pos.as_ref().ok_or(core("AccountNotInitialized"))?;
            (!(p.status == PositionStatus::Open && p.close_order_nonce == o.nonce)).then_some(CAUSE_POSITION_GONE)
        }
        _ => return Err(core("InvalidOrderParams")),
    };
    let cause = if now >= o.exec_deadline {
        CAUSE_EXPIRED
    } else if model::settled(&st.m) {
        CAUSE_SETTLED
    } else if let Some(c) = early {
        c
    } else {
        return Err(core("BeforeExecDeadline"));
    };
    if o.kind == OrderKind::Open {
        let bound = open_bound(o.side == Side::Long, o.size, o.acceptable_price, o.max_collateral, o.leverage).ok_or(core("BucketUnderflow"))?;
        reserve_open(&mut st.m, u, o.side, o.size, bound, false)?;
        release(u, o.reserved, 0)?;
        *pos = None;
    } else {
        reserve_close(&mut st.m, o.side, o.size, false)?;
        release(u, o.reserved, 0)?;
        if let Some(p) = pos.as_mut() {
            if p.close_order_nonce == o.nonce {
                p.close_order_nonce = 0;
            }
        }
    }
    Ok(Outcome::Cancelled { cause, refund: o.reserved })
}

/// cancel_expired_lp: a deposit at or after the deadline, or once settled
/// or paused since the commit; a claim at or after the deadline, or once
/// its request is no longer the one claimed, or settled. Everything back.
pub fn cancel_expired_lp(m: &Market, u: &mut UserAccount, o: &PendingOrder, lp: &mut LpPosition, now: i64) -> Result<Outcome, Rej> {
    let cause = match o.kind {
        OrderKind::LpDeposit => {
            if now >= o.exec_deadline {
                CAUSE_EXPIRED
            } else if model::settled(m) {
                CAUSE_SETTLED
            } else if pause_cancels(m, o.committed_at) {
                CAUSE_PAUSED
            } else {
                return Err(core("BeforeExecDeadline"));
            }
        }
        OrderKind::LpWithdraw => {
            if now >= o.exec_deadline {
                CAUSE_EXPIRED
            } else if !(lp.claim_nonce == o.nonce && lp.pending_shares == o.size) {
                CAUSE_CLAIM_GONE
            } else if model::settled(m) {
                CAUSE_SETTLED
            } else {
                return Err(core("BeforeExecDeadline"));
            }
        }
        _ => return Err(core("InvalidOrderParams")),
    };
    release(u, o.reserved, 0)?;
    if o.kind == OrderKind::LpWithdraw && lp.claim_nonce == o.nonce {
        lp.claim_nonce = 0;
    }
    Ok(Outcome::Cancelled { cause, refund: o.reserved })
}

// --- the trader's side ------------------------------------------------------------------

/// The bounds a trader commits an open with (the frontend's defaults, D57):
/// the house's execution price at the pinned price now, the acceptable price
/// `tol_bps` past it (a long's above, a short's below; kept inside the
/// commit's band), and `max_collateral` the margin of a fill anywhere in
/// the execution price ± 1% (a short's up to its bound, if higher), at the
/// higher initial margin of t* and the deadline. Returns `(acceptable,
/// max_collateral)`; `(0, 0)` when the pinned price cannot be read.
pub fn open_bounds(st: &St, pinned: &OracleView, t_c: i64, side: Side, size: u64, leverage: u32, tol_bps: f64) -> (u64, u64) {
    let Ok(mark) = validated(&st.m, pinned.price, pinned.conf) else { return (0, 0) };
    let buy = side == Side::Long;
    let p = &st.pool.params;
    let delta = model::sign(side) * size as i128;
    let exec = pm::skew_price_raw(mark, model::net(&st.m), delta, p.skew_scale, p.max_impact_bps)
        .and_then(|e| u64::try_from(e).ok())
        .filter(|&e| e > 0)
        .unwrap_or(mark);
    let tol = (tol_bps.max(0.0) * 1_000.0) as u128;
    let band_lo = (mark as u128 * (10_000 - ORDER_BAND_BPS)).div_ceil(10_000) as u64;
    let band_hi = (mark as u128 * (10_000 + ORDER_BAND_BPS) / 10_000) as u64;
    let a = if buy {
        ((exec as u128 * (10_000_000 + tol)).div_ceil(10_000_000) as u64).max(band_lo)
    } else {
        ((exec as u128 * (10_000_000 - tol.min(9_999_999)) / 10_000_000) as u64).min(band_hi).max(1)
    };
    let up = (exec as u128 * 101).div_ceil(100) as u64;
    let down = (exec as u128 * 99 / 100) as u64;
    let (lo, hi) = (down, if buy { up } else { up.max(a) });
    let (t_star, deadline) = order_times(&st.m, t_c, pinned.published_at).unwrap_or((t_c, t_c));
    let mut max_collateral = 0u64;
    for price in [lo, hi] {
        for t in [t_star, deadline] {
            max_collateral = max_collateral.max(model::venue_margin(&st.m, side, size, price, mark, leverage, t).unwrap_or(0));
        }
    }
    if max_collateral == 0 {
        max_collateral = (size as u128 * hi as u128 / 1_000_000 * 1_000 / leverage.max(1) as u128).max(1) as u64;
    }
    (a, max_collateral)
}

/// What committing an open with these bounds reserves.
#[cfg(test)]
pub fn open_reserve(st: &St, side: Side, size: u64, acceptable_price: u64, max_collateral: u64, leverage: u32) -> u64 {
    let bound = open_bound(side == Side::Long, size, acceptable_price, max_collateral, leverage).unwrap_or(u64::MAX);
    let fee = fee_reserve(bound, st.pool.params.open_fee_bps).unwrap_or(u64::MAX);
    max_collateral.saturating_add(fee).saturating_add(st.m.keeper_fee)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The price rule's edges (D57): prev = t* refused, publish = t*
    /// accepted, publish = t* + W accepted and one past refused; t* with the
    /// clock behind, ahead of and equal to the pinned publish time, and
    /// ClockBehindFeed exactly past min_delay. Written against the engine's
    /// own functions.
    #[test]
    fn order_window_boundaries() {
        use perps_core::pyth_receiver as pr;
        for (prev, publish) in [(99, 100), (100, 100), (99, 130), (99, 131), (50, 120), (100, 101), (98, 99), (i64::MIN, i64::MAX)] {
            assert_eq!(model::order_window_ok(prev, publish, 100, 30), pr::order_window(prev, publish, 100, 30).is_ok(), "{} {}", prev, publish);
        }
        assert!(!model::order_window_ok(100, 105, 100, 30));
        assert!(model::order_window_ok(99, 100, 100, 30) && model::order_window_ok(80, 130, 100, 30) && !model::order_window_ok(80, 131, 100, 30));
        for (t_c, p_c) in [(1_000, 990), (1_000, 1_000), (1_000, 1_003), (1_000, 1_004), (1_000, 0), (i64::MAX - 1, 0)] {
            let engine = pr::target_time(t_c, p_c, 3, 0);
            let ours = target_time(t_c, p_c, 3);
            match (engine, ours) {
                (Ok(a), Ok(b)) => assert_eq!(a, b),
                (Err(pr::TargetRejection::ClockBehindFeed), Err(r)) => assert_eq!(r.1, "ClockBehindFeed"),
                (Err(pr::TargetRejection::Overflow), Err(r)) => assert_eq!(r.1, "MathOverflow"),
                (a, b) => panic!("{} {}: engine {:?}, model {:?}", t_c, p_c, a, b),
            }
        }
        assert_eq!(target_time(1_000, 1_003, 3), Ok(1_006));
        assert_eq!(target_time(1_000, 1_004, 3), Err(core("ClockBehindFeed")));
        assert_eq!(target_time(1_000, 900, 3), Ok(1_003));
        let m = Market::default();
        assert_eq!(order_times(&m, 1_000, 1_000), Ok((1_003, 1_048)));
        assert_eq!((min_delay(&m), publish_window(&m)), (perps_core::state::DEFAULT_MIN_DELAY_SECS as i64, perps_core::state::DEFAULT_PUBLISH_WINDOW_SECS as i64));
        assert_eq!(EXEC_GRACE_SECS, perps_core::state::EXEC_GRACE_SECS);
        assert_eq!(ORDER_BAND_BPS, perps_core::instructions::commit_order::ORDER_BAND_BPS as u128);
        // The event's cause codes
        use perps_core::events::OrderCancelled as C;
        assert_eq!(
            [CAUSE_EXPIRED, CAUSE_PAUSED, CAUSE_SETTLED, CAUSE_POSITION_GONE, CAUSE_CLAIM_GONE],
            [C::CAUSE_EXPIRED, C::CAUSE_PAUSED, C::CAUSE_SETTLED, C::CAUSE_POSITION_GONE, C::CAUSE_CLAIM_GONE]
        );
    }

    /// Conflict C's regression: a short filled above its acceptable price
    /// with the default max_collateral does not miss, and the reserved fee
    /// covers the fee of every fill within the bounds.
    #[test]
    fn short_collateral_bound() {
        let m = Market { max_leverage: 20_000, initial_margin_ratio: 1_000, maintenance_margin_ratio: 500, max_open_interest: u64::MAX, ..Default::default() };
        let pool = perps_core::state::LpPool { lp_shares: 1, params: perps_core::state::PoolParams { open_fee_bps: 5, ..perps_core::state::PoolParams::neutral() }, ..Default::default() };
        let st = St { m, pool };
        let pinned = OracleView { price: 75_000_000, conf: 0, published_at: 1_000 };
        let (size, lev) = (100_000_000u64, 5_000u32);
        let (a, maxc) = open_bounds(&st, &pinned, 1_000, Side::Short, size, lev, 50.0);
        assert!(a < 75_000_000);
        let reserve = open_reserve(&st, Side::Short, size, a, maxc, lev) - st.m.keeper_fee - maxc;
        // Fills from the bound up to 1% above the price
        for exec in [a, 75_000_000, 75_750_000] {
            let margin = model::venue_margin(&st.m, Side::Short, size, exec, 75_000_000, lev, 1_003).unwrap();
            assert!(margin <= maxc, "exec {}: margin {} over {}", exec, margin, maxc);
            let fee = pm::ceil_u(size as u128 * exec as u128 / 1_000_000 * 5, 10_000) as u64;
            assert!(fee <= reserve, "exec {}: fee {} over the reserve {}", exec, fee, reserve);
        }
    }
}
