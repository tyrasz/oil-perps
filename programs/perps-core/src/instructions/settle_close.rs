//! The shared body of a full close (docs/lp-pool.md §4.5 steps 1–7), used by
//! `close_settled_position` (§10.5) and by `close_position`, as pure plans
//! and an apply (D57).
//!
//! `close_fill_price` (step 1: `close_gates` before the price is read,
//! `close_exec_price` after it) and `close_plan` (steps 2–6) read `&` state
//! only and return either what the close does or the typed reason it does
//! not fill (`CloseMiss`); `close_apply` then moves the value and fails only
//! on an invariant violation. `settle_close` runs plan and apply and turns a
//! miss into today's error. The caller reads the price, cranks funding,
//! does the token transfers or credits and the logging (steps 8–9).
//!
//! Two times: the rule time (an order's t*; the clock for an immediate
//! close) decides the session, the profit-close quiet time and the vesting
//! term of the valuation; the clock stamps the bookkeeping (the drawdown
//! peak, the loss window, pending bad debt's weighted age,
//! `last_updated_at`), so none of it moves backwards.

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::instructions::house_open::{acceptable_ok, reserved_net};
use crate::pool_math;
use crate::session;
use crate::state::{
    absorb_deficit, apply_payout, closing_trade, distribute_fee, pool_remove, pool_view, touch_peak, ExecutionSource, LpPool,
    Market, Payout, PoolView, Position, PositionStatus, Side, UserAccount,
};

/// What a close realized. `fee` is what was collected (`fee_c`), after any
/// referral discount; `payout` is the equity owed to the owner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloseOutcome {
    pub pnl: i64,
    pub funding: i64,
    /// Realized PnL incl. funding after the haircuts, before the fee.
    pub p_eff: i64,
    pub solvency_hc: u64,
    pub bad_debt_hc: u64,
    /// The fee after the referral discount (what the position owed).
    pub fee_charged: u64,
    /// `fee_c`: the part of `fee_charged` the position covered.
    pub fee: u64,
    pub referral_paid: u64,
    pub payout: u64,
    pub deficit: u64,
}

/// Why a close does not fill: each refusal of the close path after the
/// price is read, as a value. An order's execution closes the order with
/// one of these instead of reverting (D57); close_position and
/// close_settled_position return `to_error()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseMiss {
    /// A winner inside the profit-close quiet time at the rule time (D23,
    /// D35).
    ProfitCloseQuiet,
    /// A net-raising close over the net cap against `B` (D14).
    NetCap,
    /// A net-raising close over the weekend cap (D43).
    WeekendCap,
    /// The pool's cash cannot pay the winner after both haircuts (§2.8).
    PoolCash,
    /// The execution price is past the acceptable price.
    PriceBound,
    /// Out of session at the rule time.
    SessionClosed,
    /// An order on a settled market: resolved before any price is read.
    /// close_position and close_settled_position close at the settlement
    /// price instead (`close_exec_price`).
    Settled,
    /// The price cannot be used: the execution price is not positive, or an
    /// order's qualifying update was refused by `validate_price` or gives no
    /// confidence-adverse price.
    OracleRejected,
}

impl CloseMiss {
    /// Whether the trader caused the miss, and so pays the keeper fee
    /// (D57 (5)): only the price bound the trader chose.
    pub fn charges_keeper_fee(self) -> bool {
        matches!(self, CloseMiss::PriceBound)
    }

    /// The error close_position and close_settled_position return for this
    /// miss.
    pub fn to_error(self) -> PerpsError {
        match self {
            CloseMiss::ProfitCloseQuiet => PerpsError::ProfitCloseQuiet,
            CloseMiss::NetCap => PerpsError::PoolExposureLimit,
            CloseMiss::WeekendCap => PerpsError::PoolWeekendExposureLimit,
            CloseMiss::PoolCash => PerpsError::PoolCashInsufficient,
            CloseMiss::PriceBound => PerpsError::SlippageExceeded,
            CloseMiss::SessionClosed => PerpsError::MarketClosed,
            CloseMiss::Settled => PerpsError::MarketSettled,
            CloseMiss::OracleRejected => PerpsError::InvalidOraclePrice,
        }
    }
}

/// Which close-path caps a plan checks (cap option A, D57 (1)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseCaps {
    /// `reserved_close_caps`: a close that raises the real |net| is judged
    /// on the worst case for its direction, so it never takes the headroom
    /// a pending order reserved; one that does not is never refused.
    /// close_position, and commit_close, which then reserves its own.
    Reserved,
    /// None: a close order's execution. Its commit checked the caps on the
    /// same worst case and reserved the close (see execute_order).
    Off,
}

/// `v` with its net moved to cap option A's worst case for closing a
/// position on `side` (D57 (1)): every pending order trading the same way
/// fills and none the other way, `net + pending_buy_size` before a short's
/// close (a buy), `net − pending_sell_size` before a long's (a sell).
pub fn reserved_close_view(m: &Market, v: &PoolView, side: Side) -> Result<PoolView> {
    Ok(PoolView { net: reserved_net(m, closing_trade(side), v.net)?, ..*v })
}

/// Whether closing `size` on `side` raises `|net|`: closing a long sells,
/// closing a short buys. Equal is not raising, as in `close_caps`.
pub fn close_raises_net(net: i128, side: Side, size: u64) -> bool {
    let after = match side {
        Side::Long => net - size as i128,
        Side::Short => net + size as i128,
    };
    after.unsigned_abs() > net.unsigned_abs()
}

/// Cap option A's close-path caps (D57 (1)) for a close valued on `v`, the
/// real valuation. A close that raises the real |net| must fit `close_caps`
/// on the worst case for its direction (`reserved_close_view`), so it never
/// takes the headroom a pending order holds. One that does not raise it is
/// never refused, whatever is pending: an exit that cuts the pool's
/// exposure must not wait on orders that may never fill, and judging it on
/// the worst case let any pending order on the same side, a sure-to-miss
/// one included, hold every such exit shut. The price of that: a pending
/// order on the close's side can then fill past the net or weekend cap by
/// at most the size such closes took from the net while it was pending,
/// with no re-check at its execution (D57 (1)); exposure-mode ADL brings
/// the net back.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn reserved_close_caps(
    m: &Market,
    pool: &LpPool,
    v: &PoolView,
    side: Side,
    size: u64,
    mark: u64,
    exec: u64,
) -> Result<core::result::Result<(), CloseMiss>> {
    if !close_raises_net(v.net, side, size) {
        return Ok(Ok(()));
    }
    close_caps(m, pool, &reserved_close_view(m, v, side)?, side, size, mark, exec)
}

/// Close-path caps (§3 "Net (close)" and "Weekend net", D14) as a typed
/// outcome: a close that raises `|net|` must fit the net cap and, with the
/// weekend bound on (`weekend_cap_window_secs > 0`, D43), the weekend cap,
/// both against `B`; the weekend cap's `B` is net of the close's
/// skew-premium shortfall at `exec` (`premium_shortfall`; mode-0 ADL closes
/// at the mark, so all of its `Δx`). Not applied to settled markets or
/// liquidations; mode-0 ADL uses it (D25). The outer error is arithmetic
/// overflow only.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn close_caps(m: &Market, pool: &LpPool, v: &PoolView, side: Side, size: u64, mark: u64, exec: u64) -> Result<core::result::Result<(), CloseMiss>> {
    if !close_raises_net(v.net, side, size) {
        return Ok(Ok(()));
    }
    let s = size as i128;
    let after = match side {
        Side::Long => v.net - s,
        Side::Short => v.net + s,
    };
    let nn = pool_math::ceil_u(
        after.unsigned_abs().checked_mul(mark as u128).ok_or(PerpsError::MathOverflow)?,
        1_000_000,
    );
    let p = &pool.params;
    if !pool_math::net_cap_ok(nn, p.k_net_bps, v.b) {
        return Ok(Err(CloseMiss::NetCap));
    }
    // Always on with the weekend bound (D43), not only inside W
    if p.weekend_bound_on() {
        let short = pool_math::premium_shortfall(v.net, after, mark, exec, size, p.skew_scale, p.max_impact_bps)
            .ok_or(PerpsError::MathOverflow)?;
        if !pool_math::weekend_cap_ok(nn, p.g_bps(m), p.weekend_lp_loss_bps, v.b.saturating_sub(short)) {
            return Ok(Err(CloseMiss::WeekendCap));
        }
    }
    Ok(Ok(()))
}

/// `close_caps` as an error.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn check_close_caps(m: &Market, pool: &LpPool, v: &PoolView, side: Side, size: u64, mark: u64, exec: u64) -> Result<()> {
    close_caps(m, pool, v, side, size, mark, exec)?.map_err(|x| error!(x.to_error()))
}

/// `ceil(opened_notional(size)·taker_fee, 10_000)` (D21).
pub fn close_base_fee(position: &Position, taker_fee: u32) -> u64 {
    slice_close_fee(position, position.size, taker_fee)
}

/// The close fee of a slice `x`: `ceil(opened_notional(x)·taker_fee, 10_000)`.
/// Deficit-mode ADL charges it on each slice (D22).
pub fn slice_close_fee(position: &Position, x: u64, taker_fee: u32) -> u64 {
    let n = position.opened_notional(x) as u128;
    let fee = pool_math::ceil_u(n * taker_fee as u128, 10_000);
    u64::try_from(fee).unwrap_or(u64::MAX)
}

/// `(fee, referral_reward)` for a close: with a referral, the trader's fee is
/// discounted and the referrer gets `reward_bps` of the discounted fee.
pub fn referral_fees(base_fee: u64, referral: Option<(u16, u16)>) -> (u64, u64) {
    match referral {
        Some((discount_bps, reward_bps)) => {
            let discount = (base_fee as u128 * discount_bps as u128 / 10_000) as u64;
            let fee = base_fee.saturating_sub(discount);
            (fee, (fee as u128 * reward_bps as u128 / 10_000) as u64)
        }
        None => (base_fee, 0),
    }
}

/// Referral reward actually paid: scaled down to the part of the fee the
/// position could cover (`equity_before_fee` = collateral + PnL + funding).
pub fn referral_reward_paid(reward: u64, fee: u64, equity_before_fee: i64) -> u64 {
    if fee == 0 || reward == 0 {
        return 0;
    }
    let collected = equity_before_fee.clamp(0, fee as i64) as u128;
    (reward as u128 * collected / fee as u128) as u64
}

/// Profit-close quiet time (D23): within `profit_close_quiet_secs` of a
/// session open (never for a schedule that does not close), or, once
/// settled, of `settled_at` (D35), so the bankrupt losers a settlement price
/// creates can be closed and booked before their winners are paid.
pub fn in_profit_close_quiet(m: &Market, pool: &LpPool, now: i64) -> bool {
    let q = pool.params.profit_close_quiet_secs as i64;
    if m.is_settled() {
        m.settled_at > 0 && now.saturating_sub(m.settled_at) < q
    } else {
        session::seconds_since_open(m.session_schedule, now).map_or(false, |t| t < q)
    }
}

fn to_i64(x: i128) -> i64 {
    x.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// §4.5 step 1's gate at the rule time `t_rule`: unsettled, the market
/// must be in session (closing at a stale weekend price would let traders
/// pick off the reopening gap); a settled market closes at its settlement
/// price at any time. Price-free, so an immediate close runs it before it
/// reads the feed.
pub fn close_gates(m: &Market, t_rule: i64) -> core::result::Result<(), CloseMiss> {
    if !m.is_settled() && !m.is_in_session(t_rule) {
        return Err(CloseMiss::SessionClosed);
    }
    Ok(())
}

/// §4.5 step 1 after `close_gates`: `(mark, exec)` from `oracle`, the price
/// already read and validated (`close_exec_price_from` with the oracle as
/// both the mark and the fill base).
#[inline(never)]
pub fn close_exec_price(
    m: &Market,
    pool: &LpPool,
    position: &Position,
    oracle: u64,
    acceptable_price: u64,
) -> Result<core::result::Result<(u64, u64), CloseMiss>> {
    close_exec_price_from(m, pool, position, oracle, oracle, acceptable_price)
}

/// §4.5 step 1 after `close_gates`: `(mark, exec)`. Settled: both the
/// settlement price, `mark` and `fill_base` unused. Otherwise `mark` (the
/// validated price) values the pool, and `exec` is the skew price of the
/// closing trade (closing a long sells, closing a short buys) against the
/// current skew from `fill_base`: the price, or an order's price moved
/// against the trader by its confidence (D57 (6)). The caps take this exec.
/// A non-positive execution price is `OracleRejected`; then the acceptable
/// price (0 = none) on `exec`. The outer error is overflow only.
#[inline(never)]
pub fn close_exec_price_from(
    m: &Market,
    pool: &LpPool,
    position: &Position,
    mark: u64,
    fill_base: u64,
    acceptable_price: u64,
) -> Result<core::result::Result<(u64, u64), CloseMiss>> {
    let (mark, exec) = if m.is_settled() {
        (m.settlement_price, m.settlement_price)
    } else {
        let skew = m.long_open_interest as i128 - m.short_open_interest as i128;
        let delta = match position.side {
            Side::Long => -(position.size as i128),
            Side::Short => position.size as i128,
        };
        let p = &pool.params;
        // skew_price's checks, in its order, with a non-positive price as a miss
        let raw = pool_math::skew_price_raw(fill_base, skew, delta, p.skew_scale, p.max_impact_bps).ok_or(PerpsError::MathOverflow)?;
        if raw <= 0 {
            return Ok(Err(CloseMiss::OracleRejected));
        }
        (mark, u64::try_from(raw).map_err(|_| error!(PerpsError::MathOverflow))?)
    };
    if !acceptable_ok(position.side == Side::Short, exec, acceptable_price) {
        return Ok(Err(CloseMiss::PriceBound));
    }
    Ok(Ok((mark, exec)))
}

/// §4.5 step 1 at the rule time `t_rule`: `close_gates`, then
/// `close_exec_price` from `oracle`, the price already read and validated
/// (an order's qualifying update).
pub fn close_fill_price(
    m: &Market,
    pool: &LpPool,
    position: &Position,
    oracle: u64,
    t_rule: i64,
    acceptable_price: u64,
) -> Result<core::result::Result<(u64, u64), CloseMiss>> {
    if let Err(x) = close_gates(m, t_rule) {
        return Ok(Err(x));
    }
    close_exec_price(m, pool, position, oracle, acceptable_price)
}

/// Everything a full close decided before it applied anything
/// (`close_plan`), for `close_apply` on the same accounts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClosePlan {
    /// The valuation at the rule time the plan was decided on; the apply
    /// touches the peak and books a deficit against it.
    pub v: PoolView,
    /// A winner's payout of its profit after both haircuts (§2.8).
    pub payout_quote: Option<Payout>,
    /// Realized PnL incl. funding after the haircuts, unclamped.
    pub p_eff: i128,
    /// What the close realizes.
    pub outcome: CloseOutcome,
}

/// §4.5 steps 2–6 at `mark` (valuation) and `exec` (the position's price),
/// from `&` state: the valuation at `rule_time`, the profit-close quiet time
/// at `rule_time`, the caps (unsettled), the profit's payout quote, then the
/// fee, referral, equity and the split into payout or deficit. `referral` is
/// `(discount_bps, reward_bps)` when a valid referral applies. Every check
/// runs in settle_close's order: the misses, then the arithmetic the apply
/// relies on. The outer error is arithmetic only (MathOverflow,
/// BucketUnderflow). The caps are cap option A's
/// (`CloseCaps::Reserved`, `reserved_close_caps`); `close_plan_with`
/// chooses.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn close_plan(
    m: &Market,
    pool: &LpPool,
    position: &Position,
    mark: u64,
    exec: u64,
    rule_time: i64,
    referral: Option<(u16, u16)>,
) -> Result<core::result::Result<ClosePlan, CloseMiss>> {
    close_plan_with(m, pool, position, mark, exec, rule_time, referral, CloseCaps::Reserved)
}

/// `close_plan` with the caps `caps` checks.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn close_plan_with(
    m: &Market,
    pool: &LpPool,
    position: &Position,
    mark: u64,
    exec: u64,
    rule_time: i64,
    referral: Option<(u16, u16)>,
    caps: CloseCaps,
) -> Result<core::result::Result<ClosePlan, CloseMiss>> {
    let side = position.side;
    let size = position.size;
    let c = position.collateral;

    // 2. Value and caps
    let v = pool_view(pool, m, mark, rule_time, pool.params.redeem_loss_haircut_bps)?;
    let pnl = position.unrealized_pnl(exec);
    let fnd = position.accrued_funding(m.cumulative_funding);
    let p = pnl as i128 + fnd as i128;
    // A winner waits out the quiet time after a session open (or after
    // settlement), so the keeper can liquidate or close its bankrupt matched
    // counterparty first and the deficit reaches the bad-debt haircut (D23,
    // D35)
    if p > 0 && in_profit_close_quiet(m, pool, rule_time) {
        return Ok(Err(CloseMiss::ProfitCloseQuiet));
    }
    if !m.is_settled() && caps == CloseCaps::Reserved {
        if let Err(x) = reserved_close_caps(m, pool, &v, side, size, mark, exec)? {
            return Ok(Err(x));
        }
    }

    // 3. Profit (paid out of cash, after the haircuts) or loss
    let (payout_quote, p_eff, solvency_hc, bad_debt_hc) = if p > 0 {
        let amount = u64::try_from(p).map_err(|_| error!(PerpsError::MathOverflow))?;
        let Some(po) = pool_math::quote_profit_raw(v.u, pool.cash, pool.opposite_pending(side), amount, false) else {
            return Ok(Err(CloseMiss::PoolCash));
        };
        (Some(po), po.paid as i128, po.solvency_hc, po.bad_debt_hc)
    } else {
        (None, p, 0, 0)
    };

    // 4. Fee and referral
    let base_fee = close_base_fee(position, m.taker_fee);
    let (fee, reward) = referral_fees(base_fee, referral);
    let eq_before_fee = c as i128 + p_eff;
    let fee_c = eq_before_fee.clamp(0, fee as i128) as u64;
    let referral_paid = referral_reward_paid(reward, fee, to_i64(eq_before_fee));

    // 5. Equity
    let e = eq_before_fee - fee_c as i128;

    // 6. Payout or deficit; the checks close_apply's moves rely on, where
    // settle_close made them
    let (payout, deficit) = if e >= 0 {
        if p_eff <= 0 {
            // A loser's loss into cash (a winner's p_eff is ≥ 0, so this
            // cash is the one the payout quote leaves)
            let loss = u64::try_from(-p_eff).map_err(|_| error!(PerpsError::MathOverflow))?;
            pool.cash.checked_add(loss).ok_or(PerpsError::MathOverflow)?;
        }
        fee_c.checked_sub(referral_paid).ok_or(PerpsError::BucketUnderflow)?;
        (u64::try_from(e).map_err(|_| error!(PerpsError::MathOverflow))?, 0u64)
    } else {
        // Only when p_eff < 0, so fee_c == referral_paid == 0
        (0u64, u64::try_from(-e).map_err(|_| error!(PerpsError::MathOverflow))?)
    };

    Ok(Ok(ClosePlan {
        v,
        payout_quote,
        p_eff,
        outcome: CloseOutcome {
            pnl,
            funding: fnd,
            p_eff: to_i64(p_eff),
            solvency_hc,
            bad_debt_hc,
            fee_charged: fee,
            fee: fee_c,
            referral_paid,
            payout,
            deficit,
        },
    }))
}

/// §4.5 steps 2–7's writes for a plan `close_plan` made from these same
/// accounts: touch the drawdown peak at `clock`, pay the winner, put a
/// loser's loss in cash and split the fee, or book the deficit; then the
/// collateral leaves `position_collateral`, the aggregates, OI and the house
/// notional drop the position, and it is Closed with no pending close.
/// `clock` stamps every time written. Its errors are invariant violations only. Returns the plan's
/// outcome; the caller pays `payout` (and `referral_paid`) out.
#[inline(never)]
pub fn close_apply(
    m: &mut Market,
    pool: &mut LpPool,
    position: &mut Position,
    user: &mut UserAccount,
    position_key: Pubkey,
    plan: &ClosePlan,
    clock: i64,
) -> Result<CloseOutcome> {
    let o = plan.outcome;
    let side = position.side;
    let size = position.size;
    let c = position.collateral;

    // 2–3.
    touch_peak(pool, &plan.v, clock);
    if let Some(po) = &plan.payout_quote {
        apply_payout(pool, side, po)?;
    }

    // 6. Pool
    if o.deficit == 0 {
        if plan.p_eff <= 0 {
            let loss = u64::try_from(-plan.p_eff).map_err(|_| error!(PerpsError::MathOverflow))?;
            pool.cash = pool.cash.checked_add(loss).ok_or(PerpsError::MathOverflow)?;
        }
        distribute_fee(m, pool, o.fee.checked_sub(o.referral_paid).ok_or(PerpsError::BucketUnderflow)?)?;
    } else {
        pool.cash = pool.cash.checked_add(c).ok_or(PerpsError::MathOverflow)?;
        absorb_deficit(m, pool, position_key, o.deficit, side, plan.v.nav_redeem, clock)?;
    }
    pool.position_collateral = pool.position_collateral.checked_sub(c).ok_or(PerpsError::BucketUnderflow)?;
    pool_remove(pool, side, size, position.entry_price, position.last_funding_payment)?;
    match side {
        Side::Long => {
            m.long_open_interest = m.long_open_interest.checked_sub(size).ok_or(PerpsError::MathOverflow)?;
        }
        Side::Short => {
            m.short_open_interest = m.short_open_interest.checked_sub(size).ok_or(PerpsError::MathOverflow)?;
        }
    }
    if position.execution_source == ExecutionSource::OrderBook {
        user.house_entry_notional = user
            .house_entry_notional
            .checked_sub(position.opened_notional(size))
            .ok_or(PerpsError::BucketUnderflow)?;
    }

    // 7. Position and user. A pending close order is void once the position
    // is closed (D57): its execution or cancellation resolves it unfilled,
    // with no keeper fee
    position.status = PositionStatus::Closed;
    position.close_order_nonce = 0;
    position.realized_pnl = position.realized_pnl.saturating_add(to_i64(plan.p_eff - o.fee as i128));
    position.last_updated_at = clock;
    user.realized_pnl = user.realized_pnl.saturating_add(position.realized_pnl);
    user.total_trades = user.total_trades.saturating_add(1);
    Ok(o)
}

/// §4.5 steps 2–7: `close_plan` at `rule_time`, a miss as its error, then
/// `close_apply` at `now`. close_position and close_settled_position pass
/// the clock for both. On return the position is Closed, its collateral has
/// left `position_collateral`, the aggregates and OI no longer hold it, and
/// the fee has been split; the caller pays `payout` (and `referral_paid`)
/// out.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn settle_close(
    m: &mut Market,
    pool: &mut LpPool,
    position: &mut Position,
    user: &mut UserAccount,
    position_key: Pubkey,
    mark: u64,
    exec: u64,
    rule_time: i64,
    now: i64,
    referral: Option<(u16, u16)>,
) -> Result<CloseOutcome> {
    let plan = close_plan(m, pool, position, mark, exec, rule_time, referral)?.map_err(|x| error!(x.to_error()))?;
    close_apply(m, pool, position, user, position_key, &plan, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{bucket_total, pool_add, PoolParams};

    const C6: u64 = 1_000_000;

    fn market() -> Market {
        Market {
            maintenance_margin_ratio: 500,
            initial_margin_ratio: 1_000,
            taker_fee: 5,
            max_open_interest: u64::MAX,
            ..Default::default()
        }
    }

    fn mk_pool(cash: u64) -> LpPool {
        LpPool { cash, lp_shares: cash.max(1), params: PoolParams::neutral(), ..Default::default() }
    }

    /// Open `contracts` at `entry` dollars with `collateral` dollars, mirrored
    /// into the pool and the market as the house open will do it.
    fn open(m: &mut Market, pool: &mut LpPool, user: &mut UserAccount, side: Side, contracts: u64, entry: u64, collateral: u64) -> Position {
        let mut p = Position::default();
        p.init_open(Pubkey::default(), Pubkey::default(), side, contracts * C6, collateral * C6, entry * C6, 5_000, m.cumulative_funding, 0, 0, ExecutionSource::OrderBook, 0);
        pool_add(pool, side, p.size, p.entry_price, p.last_funding_payment).unwrap();
        pool.position_collateral += p.collateral;
        match side {
            Side::Long => m.long_open_interest += p.size,
            Side::Short => m.short_open_interest += p.size,
        }
        user.house_entry_notional += p.opened_notional(p.size);
        p
    }

    /// Run settle_close at `mark` and check the bucket step: the buckets fall
    /// by exactly what leaves (`payout + referral_paid`), §11.
    fn close(m: &mut Market, pool: &mut LpPool, user: &mut UserAccount, p: &mut Position, mark: u64, referral: Option<(u16, u16)>) -> CloseOutcome {
        let before = bucket_total(pool, m);
        let o = settle_close(m, pool, p, user, Pubkey::new_unique(), mark * C6, mark * C6, 1, 1, referral).unwrap();
        assert_eq!(bucket_total(pool, m), before - o.payout as u128 - o.referral_paid as u128);
        assert!(p.status == PositionStatus::Closed);
        o
    }

    #[test]
    fn referral_discounts_fee_and_rewards_referrer() {
        // $10 base fee, 10% discount, 20% of the discounted fee to the referrer
        assert_eq!(referral_fees(10_000_000, Some((1_000, 2_000))), (9_000_000, 1_800_000));
        assert_eq!(referral_fees(10_000_000, None), (10_000_000, 0));
        // Non-divisible: the discount is floored, so the trader pays the
        // odd unit (rounding against the actor), and so is the reward
        assert_eq!(referral_fees(333, Some((1_000, 2_000))), (300, 60));
        assert_eq!(referral_fees(339, Some((1_000, 3_333))), (306, 101));
    }

    #[test]
    fn reward_is_only_paid_from_collected_fee() {
        assert_eq!(referral_reward_paid(1_800_000, 9_000_000, 100_000_000), 1_800_000);
        // Position could cover only half the fee
        assert_eq!(referral_reward_paid(1_800_000, 9_000_000, 4_500_000), 900_000);
        // Underwater: nothing collected, nothing paid
        assert_eq!(referral_reward_paid(1_800_000, 9_000_000, -50_000_000), 0);
        assert_eq!(referral_reward_paid(0, 0, 100), 0);
    }

    #[test]
    fn matched_pair_closes_are_zero_sum_and_unwind_the_aggregates() {
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        let mut long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        let mut short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        // Winner first: paid from cash; $750 at 5 bps = $0.375 fee
        let o = close(&mut m, &mut pool, &mut user, &mut short, 70, None);
        assert_eq!((o.p_eff, o.fee, o.payout, o.deficit), (50 * C6 as i64, 375_000, 199_625_000, 0));
        assert_eq!(pool.cash, 1_000_000 * C6 - 50 * C6);
        let o = close(&mut m, &mut pool, &mut user, &mut long, 70, None);
        assert_eq!((o.p_eff, o.payout), (-50 * C6 as i64, 99_625_000));
        // Cash is back where it started; fees went to insurance (neutral target)
        assert_eq!(pool.cash, 1_000_000 * C6);
        assert_eq!(m.insurance_fund, 750_000);
        assert_eq!((pool.open_positions, pool.long_entry_sum, pool.short_entry_sum, pool.position_collateral), (0, 0, 0, 0));
        assert_eq!((m.long_open_interest, m.short_open_interest, user.house_entry_notional), (0, 0, 0));
        assert_eq!(long.realized_pnl, -50 * C6 as i64 - 375_000);
    }

    #[test]
    fn deficit_goes_through_the_waterfall() {
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        m.insurance_fund = 10 * C6;
        let mut long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 75);
        let _short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        // $150 loss on $75: $75 deficit, $10 from insurance, the rest the LP absorbs
        let o = close(&mut m, &mut pool, &mut user, &mut long, 60, None);
        assert_eq!((o.payout, o.fee, o.deficit), (0, 0, 75 * C6));
        assert_eq!(m.insurance_fund, 0);
        assert_eq!(pool.cash, 1_000_000 * C6 + 75 * C6 + 10 * C6);
        assert_eq!((pool.lp_absorbed_window, pool.ins_paid_window, pool.bad_debt_cum), (65 * C6, 10 * C6, 75 * C6));
        assert!(!pool.adl_required());
        assert_eq!(user.realized_pnl, -150 * C6 as i64);
    }

    #[test]
    fn winner_needs_cash_and_pays_opposite_pending_first() {
        let (mut m, mut pool, mut user) = (market(), mk_pool(20 * C6), UserAccount::default());
        let mut short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        let _other = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        // Two unhedged shorts up $50 each with $20 of cash: U = $100 > cash, so
        // each winner is paid pro rata, 50·20/100 = $10
        let o = close(&mut m, &mut pool, &mut user, &mut short, 70, None);
        assert_eq!((o.p_eff, o.solvency_hc), (10 * C6 as i64, 40 * C6));

        // Pending long bad debt is repaid by a short winner before it is paid
        let (mut m2, mut pool2, mut user2) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        let mut short2 = open(&mut m2, &mut pool2, &mut user2, Side::Short, 10, 75, 150);
        let _long2 = open(&mut m2, &mut pool2, &mut user2, Side::Long, 10, 75, 150);
        pool2.pending_bad_debt_long = 30 * C6;
        pool2.pending_since_long = 1;
        let o = close(&mut m2, &mut pool2, &mut user2, &mut short2, 70, None);
        assert_eq!((o.p_eff, o.bad_debt_hc), (20 * C6 as i64, 30 * C6));
        assert_eq!((pool2.pending_bad_debt_long, pool2.pending_since_long, pool2.bad_debt_recovered_cum), (0, 0, 30 * C6));
    }

    #[test]
    fn winner_without_cash_fails() {
        let (mut m, mut pool, mut user) = (market(), mk_pool(10 * C6), UserAccount::default());
        let mut short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        let mut long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        m.settlement_price = 70 * C6; // settled: no close-path caps
        // U = 0 (matched), so no solvency haircut, and $50 > $10 of cash
        let e = settle_close(&mut m, &mut pool, &mut short, &mut user, Pubkey::default(), 70 * C6, 70 * C6, 1, 1, None).unwrap_err();
        assert_eq!(e, PerpsError::PoolCashInsufficient.into());
        // The loser settles in first, then the winner is paid
        close(&mut m, &mut pool, &mut user, &mut long, 70, None);
        close(&mut m, &mut pool, &mut user, &mut short, 70, None);
    }

    #[test]
    fn referral_reward_leaves_with_the_payout() {
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        let mut long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        // 10% discount: fee $0.3375, 20% of it ($0.0675) to the referrer
        let o = close(&mut m, &mut pool, &mut user, &mut long, 75, Some((1_000, 2_000)));
        assert_eq!((o.fee, o.referral_paid, o.payout), (337_500, 67_500, 150 * C6 - 337_500));
        assert_eq!(m.insurance_fund, 337_500 - 67_500);
    }

    #[test]
    fn close_fee_is_a_ceiling_of_opened_notional() {
        let mut p = Position::default();
        // 1 contract at $75.000001: notional 75.000001, fee 0.0375000005 → 37_501
        p.init_open(Pubkey::default(), Pubkey::default(), Side::Long, C6, C6, 75_000_001, 1_000, 0, 0, 0, ExecutionSource::OrderBook, 0);
        assert_eq!(close_base_fee(&p, 5), 37_501);
        p.entry_price = 1; // settle_position_pnl rewrites entry, not the fee basis (D21)
        assert_eq!(close_base_fee(&p, 5), 37_501);
        p.opened_price = 75 * C6;
        assert_eq!(close_base_fee(&p, 5), 37_500);
    }

    /// D23: inside `profit_close_quiet_secs` after a session open a winner
    /// cannot close; a loser can, and a settled market is exempt.
    #[test]
    fn profitable_closes_wait_out_the_quiet_time() {
        let sunday_open = 1_794_783_600; // Sun 2026-11-15 18:00 ET
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        m.session_schedule = session::SCHEDULE_CME_GLOBEX;
        pool.params.profit_close_quiet_secs = 300;
        let mut long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        let mut short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        let at = |m: &mut Market, pool: &mut LpPool, user: &mut UserAccount, p: &mut Position, t: i64| {
            settle_close(m, pool, p, user, Pubkey::default(), 70 * C6, 70 * C6, t, t, None)
        };
        let e = at(&mut m, &mut pool, &mut user, &mut short, sunday_open + 299).unwrap_err();
        assert_eq!(e, PerpsError::ProfitCloseQuiet.into());
        assert!(short.status == PositionStatus::Open);
        // The loser closes at once, and so does a close at exactly P = 0
        at(&mut m, &mut pool, &mut user, &mut long, sunday_open).unwrap();
        let mut flat = open(&mut m, &mut pool, &mut user, Side::Short, 10, 70, 150);
        at(&mut m, &mut pool, &mut user, &mut flat, sunday_open + 1).unwrap();
        at(&mut m, &mut pool, &mut user, &mut short, sunday_open + 300).unwrap();
        // 0 turns it off; settled markets and 24/7 schedules never wait
        let mut w: Vec<Position> = (0..3).map(|_| open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150)).collect();
        pool.params.profit_close_quiet_secs = 0;
        at(&mut m, &mut pool, &mut user, &mut w[0], sunday_open).unwrap();
        pool.params.profit_close_quiet_secs = 300;
        m.session_schedule = session::SCHEDULE_ALWAYS_OPEN;
        at(&mut m, &mut pool, &mut user, &mut w[1], sunday_open).unwrap();
        m.session_schedule = session::SCHEDULE_CME_GLOBEX;
        m.settlement_price = 70 * C6;
        at(&mut m, &mut pool, &mut user, &mut w[2], sunday_open).unwrap();
        // ... unless settle_market recorded `settled_at`: then winners wait
        // out the quiet time after settlement (D35)
        m.settled_at = sunday_open;
        let mut w3 = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        let e = at(&mut m, &mut pool, &mut user, &mut w3, sunday_open + 299).unwrap_err();
        assert_eq!(e, PerpsError::ProfitCloseQuiet.into());
        at(&mut m, &mut pool, &mut user, &mut w3, sunday_open + 300).unwrap();
    }

    #[test]
    fn close_caps_apply_only_when_net_rises() {
        let m = market();
        let mut pool = mk_pool(1_000_000 * C6);
        pool.params.k_net_bps = 10_000;
        // B = $1M; net = +20k contracts long (the counterparties left already)
        let v = PoolView { net: 20_000 * C6 as i128, b: 1_000_000 * C6 as u128, ..Default::default() };
        // Closing a long lowers net: never capped
        check_close_caps(&m, &pool, &v, Side::Long, 1_000 * C6, 75 * C6, 75 * C6).unwrap();
        // Closing a short raises it: 21k · $75 = $1.575M > 1 × $1M
        let e = check_close_caps(&m, &pool, &v, Side::Short, 1_000 * C6, 75 * C6, 75 * C6).unwrap_err();
        assert_eq!(e, PerpsError::PoolExposureLimit.into());
        // Exactly at the cap is allowed: (13_333_333_333 + 1)·75 rounds up to ≥ $1M
        let v0 = PoolView { net: 0, b: 1_000_000 * C6 as u128, ..Default::default() };
        let at_cap = 13_333_333_333;
        check_close_caps(&m, &pool, &v0, Side::Short, at_cap, 75 * C6, 75 * C6).unwrap();
        assert!(check_close_caps(&m, &pool, &v0, Side::Short, at_cap + 1, 75 * C6, 75 * C6).is_err());
    }

    /// D43 review finding (skew clamp): the weekend cap on a net-raising
    /// close counts the close's skew-premium shortfall against `B`, and a
    /// deficit-mode ADL (at the mark, no premium) all of its `Δx`.
    #[test]
    fn weekend_close_cap_counts_the_premium_shortfall() {
        let mut m = market();
        m.weekend_initial_margin_ratio = 2_000;
        let mut pool = mk_pool(1_000_000 * C6);
        pool.params.weekend_cap_window_secs = 86_400;
        pool.params.weekend_lp_loss_bps = 1_000;
        pool.params.skew_scale = 2_500_000_000_000;
        pool.params.max_impact_bps = 100;
        let o = 75 * C6;
        // net +25k; B $12.75M: α·B/G = $6.375M = 85k contracts at $75
        let n = 25_000 * C6 as i128;
        let v = PoolView { net: n, b: 12_750_000 * C6 as u128, ..Default::default() };
        let s = 60_000 * C6;
        // Closing a short is a buy at the clamped skew price
        let exec = crate::state::skew_price(o, n, s as i128, &pool.params).unwrap();
        assert_eq!(exec, o + o / 100);
        // Without the skew the 60k close sits exactly on the cap
        let mut flat = pool.clone();
        flat.params.skew_scale = 0;
        check_close_caps(&m, &flat, &v, Side::Short, s, o, o).unwrap();
        // With it, $9,375 of B is owed on top: refused at the edge ...
        let e = check_close_caps(&m, &pool, &v, Side::Short, s, o, exec).unwrap_err();
        assert_eq!(e, PerpsError::PoolWeekendExposureLimit.into());
        // ... and allowed once G·nn fits α·(B − shortfall)
        let short = pool_math::premium_shortfall(n, n + s as i128, o, exec, s, pool.params.skew_scale, 100).unwrap();
        assert_eq!(short, 9_375 * C6 as u128);
        let v_more = PoolView { b: v.b + short, ..v };
        check_close_caps(&m, &pool, &v_more, Side::Short, s, o, exec).unwrap();
        // ADL at the mark: all of Δx (here $54,375) comes off B
        let e = check_close_caps(&m, &pool, &v_more, Side::Short, s, o, o).unwrap_err();
        assert_eq!(e, PerpsError::PoolWeekendExposureLimit.into());
        let v_adl = PoolView { b: v.b + 54_375 * C6 as u128, ..v };
        check_close_caps(&m, &pool, &v_adl, Side::Short, s, o, o).unwrap();
    }

    /// D43: the weekend cap binds a net-raising close at any time while the
    /// weekend bound is on (W > 0), not only inside W, and not when W = 0.
    #[test]
    fn weekend_close_cap_is_always_on() {
        let mut m = market();
        m.session_schedule = session::SCHEDULE_CME_GLOBEX;
        m.weekend_initial_margin_ratio = 2_000;
        let mut pool = mk_pool(1_000_000 * C6);
        pool.params.weekend_cap_window_secs = 86_400;
        pool.params.weekend_lp_loss_bps = 1_000; // α/G = 0.5 × B = $500k
        let v = PoolView { net: 0, b: 1_000_000 * C6 as u128, ..Default::default() };
        let size = 8_000 * C6; // $600k of net
        let e = check_close_caps(&m, &pool, &v, Side::Short, size, 75 * C6, 75 * C6).unwrap_err();
        assert_eq!(e, PerpsError::PoolWeekendExposureLimit.into());
        // The edge: floor($500k / $75) contracts fit, one unit more does not
        let edge = 500_000 * C6 * C6 / (75 * C6);
        check_close_caps(&m, &pool, &v, Side::Short, edge, 75 * C6, 75 * C6).unwrap();
        assert!(check_close_caps(&m, &pool, &v, Side::Short, edge + 1, 75 * C6, 75 * C6).is_err());
        // An explicit G of 10% doubles the room
        pool.params.weekend_gap_bps = 1_000;
        check_close_caps(&m, &pool, &v, Side::Short, size, 75 * C6, 75 * C6).unwrap();
        // A derived G follows the market's IM: raised to 25% after the
        // params were applied, the cap tightens to 0.4 × B = $400k
        pool.params.weekend_gap_bps = 0;
        m.weekend_initial_margin_ratio = 2_500;
        let at_04 = 400_000 * C6 * C6 / (75 * C6);
        check_close_caps(&m, &pool, &v, Side::Short, at_04, 75 * C6, 75 * C6).unwrap();
        let e = check_close_caps(&m, &pool, &v, Side::Short, at_04 + 1, 75 * C6, 75 * C6).unwrap_err();
        assert_eq!(e, PerpsError::PoolWeekendExposureLimit.into());
        // W = 0 turns the weekend bound off
        pool.params.weekend_cap_window_secs = 0;
        check_close_caps(&m, &pool, &v, Side::Short, size, 75 * C6, 75 * C6).unwrap();
    }

    /// Mutation finding: equity exactly 0 after the fee is the solvent branch.
    /// The fee is split as a fee (not left in LP cash), nothing is a deficit,
    /// and no loss window opens. Long 10 @ $75 with $10 at $74.0375: P =
    /// −$9.625, fee $0.375. The close also counts a trade and touches the
    /// drawdown peak.
    #[test]
    fn close_with_exactly_zero_equity_after_the_fee() {
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        let mut p = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 10);
        let (cash0, ins0, trades0) = (pool.cash, m.insurance_fund, user.total_trades);
        pool.nps_peak = 1;
        let before = bucket_total(&pool, &m);
        let o = settle_close(&mut m, &mut pool, &mut p, &mut user, Pubkey::new_unique(), 74_037_500, 74_037_500, 1, 1, None).unwrap();
        assert_eq!(bucket_total(&pool, &m), before);
        assert_eq!((o.payout, o.deficit, o.fee, o.p_eff), (0, 0, 375_000, -9_625_000));
        assert_eq!((pool.cash, m.insurance_fund), (cash0 + 9_625_000, ins0 + 375_000));
        assert_eq!((pool.loss_window_start, pool.bad_debt_cum), (0, 0));
        assert_eq!(user.total_trades, trades0 + 1);
        assert!(pool.nps_peak > 1);
    }

    /// Cap option A on the close path (D57 (1)): the plan's caps are judged
    /// on the worst case for the close's direction, the pending buys before
    /// a short's close (a buy) and the pending sells before a long's, not
    /// the other direction's; `CloseCaps::Off` (an order's execution) checks
    /// none, and the plan is otherwise the same.
    #[test]
    fn close_plan_caps_count_the_reservations() {
        let o = 75 * C6;
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        let long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        let short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        // 0.1% of B ≈ $1,000: 13 contracts of net at $75
        pool.params.k_net_bps = 10;
        let plan = |m: &Market, p: &Position, caps: CloseCaps| close_plan_with(m, &pool, p, o, o, 1, None, caps).unwrap().map(|_| ());
        assert_eq!(plan(&m, &short, CloseCaps::Reserved), Ok(()));
        // 4 pending buys: closing the short (10, a buy) reaches 14 > 13
        let buys = Market { pending_buy_size: 4 * C6, ..m.clone() };
        assert_eq!(plan(&buys, &short, CloseCaps::Reserved), Err(CloseMiss::NetCap));
        assert_eq!(plan(&buys, &short, CloseCaps::Off), Ok(()));
        // Pending sells do not count against a buy, nor buys against a sell
        let sells = Market { pending_sell_size: 4 * C6, ..m.clone() };
        assert_eq!(plan(&sells, &short, CloseCaps::Reserved), Ok(()));
        assert_eq!(plan(&buys, &long, CloseCaps::Reserved), Ok(()));
        assert_eq!(plan(&sells, &long, CloseCaps::Reserved), Err(CloseMiss::NetCap));
        // The view moves only the net
        let v = PoolView { net: 5, b: 9, cap_nav: 8, ..Default::default() };
        assert_eq!(reserved_close_view(&buys, &v, Side::Short).unwrap(), PoolView { net: 5 + 4 * C6 as i128, ..v });
        assert_eq!(reserved_close_view(&sells, &v, Side::Long).unwrap(), PoolView { net: 5 - 4 * C6 as i128, ..v });
        assert_eq!(reserved_close_view(&buys, &v, Side::Long).unwrap(), v);
        // Off leaves the rest of the plan as it is
        let a = close_plan_with(&m, &pool, &short, o, o, 1, None, CloseCaps::Reserved).unwrap().unwrap();
        let b = close_plan_with(&m, &pool, &short, o, o, 1, None, CloseCaps::Off).unwrap().unwrap();
        assert_eq!(a, b);
    }

    /// Review finding: the worst case let pending orders on the same side
    /// refuse exits that cut the real net. A close that does not raise the
    /// real |net| is never refused, whatever is pending; one that does is
    /// judged on the worst case.
    #[test]
    fn closes_that_cut_the_real_net_are_never_refused() {
        let (mut m, mut pool) = (market(), mk_pool(0));
        // 0.1% of B = $1,000 of net: 13 contracts at $75
        pool.params.k_net_bps = 10;
        let mark = 75 * C6;
        let v = PoolView { net: 10 * C6 as i128, b: 1_000_000 * C6 as u128, ..Default::default() };
        let caps = |m: &Market, size: u64| reserved_close_caps(m, &pool, &v, Side::Long, size * C6, mark, mark).unwrap();
        m.pending_sell_size = 100 * C6;
        // Net +10 to 0, and to −10 (the same |net|): not refused, though the
        // pending sells would take the worst case to −100 and −110
        assert_eq!(caps(&m, 10), Ok(()));
        assert_eq!(caps(&m, 20), Ok(()));
        // To −11 raises it: judged on the worst case, −111
        assert_eq!(caps(&m, 21), Err(CloseMiss::NetCap));
        // With nothing pending −11 fits; −14 does not
        m.pending_sell_size = 0;
        assert_eq!(caps(&m, 21), Ok(()));
        assert_eq!(caps(&m, 24), Err(CloseMiss::NetCap));
        assert!(!close_raises_net(10, Side::Long, 20) && close_raises_net(10, Side::Long, 21) && close_raises_net(0, Side::Short, 1));
    }

    /// Mutation findings on the close caps (D14): a close that leaves `|net|`
    /// unchanged is not checked, and the net notional is a ceiling, so a
    /// close whose floored notional just fits B is refused.
    #[test]
    fn close_caps_skip_equal_net_and_ceil_the_notional() {
        let (m, mut pool) = (market(), mk_pool(0));
        pool.params.k_net_bps = 10_000;
        // net +5, closing a 10 long: |after| = |net|, no check even with B = 0
        let v = PoolView { net: 5, b: 0, ..Default::default() };
        check_close_caps(&m, &pool, &v, Side::Long, 10, 75 * C6, 75 * C6).unwrap();
        // net 0, closing 3 units of a short at $75.000001: 225.000003 → 226
        let v = PoolView { net: 0, b: 225, ..Default::default() };
        let e = check_close_caps(&m, &pool, &v, Side::Short, 3, 75_000_001, 75_000_001).unwrap_err();
        assert_eq!(e, PerpsError::PoolExposureLimit.into());
        let v = PoolView { net: 0, b: 226, ..Default::default() };
        check_close_caps(&m, &pool, &v, Side::Short, 3, 75_000_001, 75_000_001).unwrap();
    }

    fn bytes<T: anchor_lang::AccountSerialize>(account: &T) -> Vec<u8> {
        let mut out = Vec::new();
        account.try_serialize(&mut out).unwrap();
        out
    }

    /// Sun 2026-11-15 18:00 ET.
    const SUNDAY_OPEN: i64 = 1_794_783_600;
    /// Sat 2026-11-14 12:00 ET, closed.
    const SATURDAY: i64 = SUNDAY_OPEN - 30 * 3_600;

    /// close_fill_price then close_plan at `rule_time`, asserting that they
    /// left the market, the pool and the position byte-identical.
    fn plan_at(m: &Market, pool: &LpPool, p: &Position, oracle: u64, acceptable: u64, rule_time: i64) -> core::result::Result<ClosePlan, CloseMiss> {
        let (mb, pb, qb) = (bytes(m), bytes(pool), bytes(p));
        let out = close_fill_price(m, pool, p, oracle, rule_time, acceptable)
            .unwrap()
            .and_then(|(mark, exec)| close_plan(m, pool, p, mark, exec, rule_time, None).unwrap());
        assert_eq!((bytes(m), bytes(pool), bytes(p)), (mb, pb, qb), "a close plan wrote state");
        out
    }

    /// Every close miss comes from its trigger and leaves the market, the
    /// pool and the position byte-identical; only the price bound is the
    /// trader's to pay for; each miss is today's error.
    #[test]
    fn close_plan_is_pure_and_classifies_misses() {
        let o = 75 * C6;
        // A matched pair on a 24/7 market: closing either fills
        let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
        let long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        let short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        let t = SUNDAY_OPEN + 3_600;
        assert!(plan_at(&m, &pool, &long, o, 0, t).is_ok());
        assert!(plan_at(&m, &pool, &short, 70 * C6, 0, t).is_ok());

        // PriceBound: closing a long sells, so a floor above the exec misses
        assert_eq!(plan_at(&m, &pool, &long, o, o + 1, t).map(|_| ()), Err(CloseMiss::PriceBound));
        assert!(plan_at(&m, &pool, &long, o, o, t).is_ok());
        assert_eq!(plan_at(&m, &pool, &short, o, o - 1, t).map(|_| ()), Err(CloseMiss::PriceBound));
        // SessionClosed at the rule time
        let cme = Market { session_schedule: session::SCHEDULE_CME_GLOBEX, ..m.clone() };
        assert_eq!(plan_at(&cme, &pool, &long, o, 0, SATURDAY).map(|_| ()), Err(CloseMiss::SessionClosed));
        // ProfitCloseQuiet: the short wins $50 within 300 s of the open
        let quiet = LpPool { params: PoolParams { profit_close_quiet_secs: 300, ..pool.params }, ..pool.clone() };
        assert_eq!(plan_at(&cme, &quiet, &short, 70 * C6, 0, SUNDAY_OPEN + 299).map(|_| ()), Err(CloseMiss::ProfitCloseQuiet));
        assert!(plan_at(&cme, &quiet, &short, 70 * C6, 0, SUNDAY_OPEN + 300).is_ok());
        // NetCap: with an extra long open, closing the short raises net to
        // 20 contracts, $1,500 over 0.01% of B ($100)
        let mut m2 = m.clone();
        let mut netted = pool.clone();
        let _extra = open(&mut m2, &mut netted, &mut user, Side::Long, 10, 75, 150);
        netted.params.k_net_bps = 1;
        assert_eq!(plan_at(&m2, &netted, &short, o, 0, t).map(|_| ()), Err(CloseMiss::NetCap));
        // WeekendCap: 8k matched, closing the short leaves $600k of net over
        // α/G·B = 10%/20% of $1M
        let (mut m3, mut big, mut u3) = (Market { weekend_initial_margin_ratio: 2_000, ..market() }, mk_pool(1_000_000 * C6), UserAccount::default());
        let _l3 = open(&mut m3, &mut big, &mut u3, Side::Long, 8_000, 75, 150_000);
        let s3 = open(&mut m3, &mut big, &mut u3, Side::Short, 8_000, 75, 150_000);
        big.params.weekend_cap_window_secs = 86_400;
        big.params.weekend_lp_loss_bps = 1_000;
        assert_eq!(plan_at(&m3, &big, &s3, o, 0, t).map(|_| ()), Err(CloseMiss::WeekendCap));
        // PoolCash: settled (no caps), the short wins $50 with $10 of cash
        let (mut m4, mut poor, mut u4) = (market(), mk_pool(10 * C6), UserAccount::default());
        let s4 = open(&mut m4, &mut poor, &mut u4, Side::Short, 10, 75, 150);
        let _l4 = open(&mut m4, &mut poor, &mut u4, Side::Long, 10, 75, 150);
        m4.settlement_price = 70 * C6;
        assert_eq!(plan_at(&m4, &poor, &s4, 0, 0, t).map(|_| ()), Err(CloseMiss::PoolCash));
        // A settled market closes at its settlement price, whatever `oracle` is
        let (mark, exec) = close_fill_price(&m4, &poor, &s4, 1, t, 0).unwrap().unwrap();
        assert_eq!((mark, exec), (70 * C6, 70 * C6));

        // OracleRejected: a fill base whose skew price is not positive (a
        // one-unit price sold into a 100% premium). PoolParams::validate
        // keeps max_impact_bps at most 10%, so it takes params no proposal
        // can set; the miss keeps an order's execution total regardless
        let tiny = LpPool { params: PoolParams { skew_scale: 1, max_impact_bps: 10_000, ..pool.params }, ..pool.clone() };
        assert_eq!(close_exec_price_from(&m, &tiny, &long, 1, 1, 0).unwrap(), Err(CloseMiss::OracleRejected));
        assert_eq!(close_exec_price_from(&m, &pool, &long, 1, 1, 0).unwrap(), Ok((1, 1)));

        let all = [
            CloseMiss::ProfitCloseQuiet, CloseMiss::NetCap, CloseMiss::WeekendCap, CloseMiss::PoolCash, CloseMiss::PriceBound,
            CloseMiss::SessionClosed, CloseMiss::Settled, CloseMiss::OracleRejected,
        ];
        for x in all {
            assert_eq!(x.charges_keeper_fee(), x == CloseMiss::PriceBound, "{:?}", x);
        }
        let code = |e: PerpsError| u32::from(e);
        let errors: Vec<u32> = all.iter().map(|x| code(x.to_error())).collect();
        let today: Vec<u32> = [
            PerpsError::ProfitCloseQuiet, PerpsError::PoolExposureLimit, PerpsError::PoolWeekendExposureLimit,
            PerpsError::PoolCashInsufficient, PerpsError::SlippageExceeded, PerpsError::MarketClosed, PerpsError::MarketSettled,
            PerpsError::InvalidOraclePrice,
        ]
        .into_iter()
        .map(code)
        .collect();
        assert_eq!(errors, today);
    }

    /// The profit-close quiet time is judged at the rule time (an order's
    /// t*), not at the clock; the drawdown peak and `last_updated_at` take
    /// the clock.
    #[test]
    fn quiet_is_evaluated_at_rule_time_not_clock() {
        let mut m = market();
        m.session_schedule = session::SCHEDULE_CME_GLOBEX;
        let mut pool = mk_pool(1_000_000 * C6);
        pool.params.profit_close_quiet_secs = 300;
        let mut user = UserAccount::default();
        let _long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 150);
        let short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
        pool.nps_peak = 1;
        let clock = SUNDAY_OPEN + 310;
        let at = |rule: i64| {
            let (mut m, mut pool, mut user, mut p) = (m.clone(), pool.clone(), user.clone(), short.clone());
            settle_close(&mut m, &mut pool, &mut p, &mut user, Pubkey::default(), 70 * C6, 70 * C6, rule, clock, None).map(|_| (pool, p))
        };
        // Quiet at the rule time, though the clock is past it
        let Err(e) = at(SUNDAY_OPEN + 299) else { panic!("a winner closed in the quiet time") };
        assert_eq!(e, PerpsError::ProfitCloseQuiet.into());
        let plan = close_plan(&m, &pool, &short, 70 * C6, 70 * C6, SUNDAY_OPEN + 299, None).unwrap();
        assert_eq!(plan, Err(CloseMiss::ProfitCloseQuiet));
        // Past it at the rule time: fills, and the writes carry the clock
        let Ok((pool2, p2)) = at(SUNDAY_OPEN + 300) else { panic!("refused past the quiet time") };
        assert!(p2.status == PositionStatus::Closed);
        assert_eq!((p2.last_updated_at, pool2.nps_peak_at), (clock, clock));
    }

    /// A fill at a rule time t* earlier than state already written at T
    /// leaves the peak time, the loss window and the debt-weighted pending
    /// age where they were or later: they are stamped with the clock.
    #[test]
    fn bookkeeping_never_moves_backwards() {
        let big_t = SUNDAY_OPEN + 7_200;
        let (t_star, clock) = (big_t - 40, big_t + 5);
        for peak in [1u64, u64::MAX] {
            let (mut m, mut pool, mut user) = (market(), mk_pool(1_000_000 * C6), UserAccount::default());
            pool.params.lp_loss_cap_window_bps = 0; // every deficit goes pending
            let mut long = open(&mut m, &mut pool, &mut user, Side::Long, 10, 75, 75);
            let _short = open(&mut m, &mut pool, &mut user, Side::Short, 10, 75, 150);
            // Peak raised (1) or held (MAX) at T; a loss window and long
            // pending bad debt booked at T
            pool.nps_peak = peak;
            pool.nps_peak_at = big_t;
            pool.loss_window_start = big_t;
            pool.loss_window_nav = 1_000_000 * C6;
            pool.pending_bad_debt_long = 50 * C6;
            pool.pending_since_long = big_t;
            let before = (pool.nps_peak_at, pool.loss_window_start, pool.pending_since_long);
            // $150 loss on $75: a $75 deficit at the rule time t* < T
            let o = settle_close(&mut m, &mut pool, &mut long, &mut user, Pubkey::new_unique(), 60 * C6, 60 * C6, t_star, clock, None).unwrap();
            assert_eq!(o.deficit, 75 * C6);
            assert_eq!(pool.pending_bad_debt_long, 125 * C6);
            assert!(pool.nps_peak_at >= before.0, "peak time moved back: {} < {}", pool.nps_peak_at, before.0);
            assert!(pool.loss_window_start >= before.1);
            assert!(pool.pending_since_long >= before.2 && pool.pending_since_long <= clock);
            assert_eq!(long.last_updated_at, clock);
            if peak == 1 {
                assert_eq!(pool.nps_peak_at, clock);
            }
        }
    }
}

