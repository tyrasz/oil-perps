//! The house side of an open (docs/lp-pool.md §4.4 steps 3–9) as a pure
//! check and an apply (D57). `house_open_check` reads `&` state only: it
//! decides whether the open fills, returns the typed reason when it does not
//! (`OpenMiss`) and otherwise computes everything the fill needs.
//! `house_open_apply` then moves the value and fails only on an invariant
//! violation. open_position runs both with rule time = margin time = clock
//! = now; an order's execution runs the check at its target time t* and
//! classifies a miss before it writes anything.
//!
//! Two times: the rule time (t*) values the pool (pool_view's vesting
//! term) and is when the drawdown peak the check is given is touched; the
//! margin time sets the initial margin in force (the market's pre-close
//! window). touch_peak itself, a forward-only bookkeeping write, is the
//! caller's, before or after the check: given the pool's own peak, the
//! check reads the drawdown as it stands after the touch either way
//! (`Peak::drawdown_at`).
//!
//! The terms: the params the open is decided under and the peak are
//! arguments. open_position passes the pool's; an order's execution passes
//! what its commit snapshotted (`PendingOrder::fill_params`, `peak`, D57
//! (13)), so nothing applied or touched after the commit moves its fill.

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::pool_math;
use crate::state::{
    distribute_fee, drawdown_at, pool_add, pool_view_with, touch_peak, venue_margin, LpPool, Market, Peak, PoolParams, PoolView,
    Side, UserAccount,
};

/// What the house quotes for an open: the execution price, the margin to post
/// and the open fee (§4.4 steps 4–5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HouseQuote {
    pub exec: u64,
    pub notional: u64,
    pub margin: u64,
    pub fee: u64,
}

/// Why an open does not fill: each refusal open_position makes after its
/// account constraints and parameter checks, as a value. An order's
/// execution closes the order with one of these instead of reverting
/// (D57); open_position returns `to_error()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMiss {
    /// The execution price is past the acceptable price (§4.4 step 4).
    PriceBound,
    /// The margin does not fit the collateral limit (`CollateralLimit`).
    CollateralBound,
    /// The notional at the execution price rounds to 0.
    Dust,
    /// The side's open interest would pass `max_open_interest`.
    OiCap,
    /// A net-raising open over the net cap against `capNAV` (§3).
    NetCap,
    /// A net-raising open over the weekend cap (D43).
    WeekendCap,
    /// Over the per-account cap on house notional (D21).
    AccountCap,
    /// A net-raising open while bad debt waits for ADL.
    AdlPending,
    /// A net-raising open during a drawdown freeze (D28).
    DrawdownFreeze,
    /// The pool has no LPs yet (D11).
    NoLps,
    /// Out of session at the rule time.
    SessionClosed,
    /// The market is paused.
    Paused,
    /// The market is settled.
    Settled,
    /// The leverage is 0 or above `max_leverage`, or above what the initial
    /// margin in force at the margin time allows.
    Leverage,
    /// The price cannot be used: the oracle's checks refused it, or the
    /// execution price is not positive.
    OracleRejected,
}

impl OpenMiss {
    /// Whether the trader caused the miss, and so pays the keeper fee
    /// (D57 (5)): only the bounds the trader chose (price, collateral) and
    /// dust. Every other miss is caused by others or by an admin change.
    pub fn charges_keeper_fee(self) -> bool {
        matches!(self, OpenMiss::PriceBound | OpenMiss::CollateralBound | OpenMiss::Dust)
    }

    /// The error open_position returns for this miss. `CollateralBound` is
    /// InsufficientCollateral, open_position's free-balance check; an order's
    /// bound reports `CollateralLimit::miss_error` (MaxCollateralExceeded).
    /// `OracleRejected` is InvalidOraclePrice, the error of a non-positive
    /// skew price; open_position returns the oracle reader's own error for
    /// a refused price, before any check here runs.
    pub fn to_error(self) -> PerpsError {
        match self {
            OpenMiss::PriceBound => PerpsError::SlippageExceeded,
            OpenMiss::CollateralBound => PerpsError::InsufficientCollateral,
            OpenMiss::Dust => PerpsError::PositionTooSmall,
            OpenMiss::OiCap => PerpsError::OpenInterestCapExceeded,
            OpenMiss::NetCap => PerpsError::PoolExposureLimit,
            OpenMiss::WeekendCap => PerpsError::PoolWeekendExposureLimit,
            OpenMiss::AccountCap => PerpsError::AccountExposureLimit,
            OpenMiss::AdlPending => PerpsError::PoolAdlPending,
            OpenMiss::DrawdownFreeze => PerpsError::PoolDrawdownFreeze,
            OpenMiss::NoLps => PerpsError::PoolHasNoLps,
            OpenMiss::SessionClosed => PerpsError::MarketClosed,
            OpenMiss::Paused => PerpsError::MarketPaused,
            OpenMiss::Settled => PerpsError::MarketSettled,
            OpenMiss::Leverage => PerpsError::ExcessiveLeverage,
            OpenMiss::OracleRejected => PerpsError::InvalidOraclePrice,
        }
    }
}

/// What an open's margin must fit (§4.4 step 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollateralLimit {
    /// open_position: `margin + fee` comes out of the trader's free
    /// balance, which must hold it.
    Balance(u64),
    /// An order: `margin ≤ max_collateral` (`margin`). Beside it commit
    /// reserved the keeper fee and `fee`, the open fee on `bound_notional`,
    /// the largest notional a fill within the bound can have (D57):
    /// `min(size·A, max_collateral·lev/1000)` for a long and
    /// `max_collateral·lev/1000` for a short, which fills at or above A,
    /// since venue_margin is at least `ceil(notional·1000/lev)`. A quote
    /// whose fee exceeds `fee` is refused by `house_open_check` as an
    /// invariant error, so `house_open_apply` never takes another order's
    /// reserve.
    MaxMargin { margin: u64, fee: u64 },
}

impl CollateralLimit {
    /// Whether the margin (and, from the free balance, the fee) fits: the
    /// collateral bound. An order's reserved fee is not part of it
    /// (`house_open_check` holds it as an invariant).
    pub fn fits(self, margin: u64, fee: u64) -> bool {
        match self {
            CollateralLimit::Balance(balance) => balance >= margin.saturating_add(fee),
            CollateralLimit::MaxMargin { margin: max, .. } => margin <= max,
        }
    }

    /// The error a `CollateralBound` miss under this limit reports:
    /// InsufficientCollateral for the free balance (open_position),
    /// MaxCollateralExceeded for an order (its OrderNotFilled reason).
    pub fn miss_error(self) -> PerpsError {
        match self {
            CollateralLimit::Balance(_) => PerpsError::InsufficientCollateral,
            CollateralLimit::MaxMargin { .. } => PerpsError::MaxCollateralExceeded,
        }
    }
}

/// The open being decided. open_position fills it from its params and the
/// pool's current fee; an order from its `PendingOrder`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OpenRequest {
    pub side: Side,
    pub size: u64,
    /// 3 decimals (10x = 10_000).
    pub leverage: u32,
    /// Worst acceptable execution price; 0 = no bound (open_position only,
    /// orders require one).
    pub acceptable_price: u64,
    pub limit: CollateralLimit,
    /// The open fee rate: the pool's for open_position, the commit-time
    /// snapshot for an order (`PendingOrder.open_fee_bps`).
    pub open_fee_bps: u16,
    /// Whether the gross OI cap and the net, weekend and per-account caps
    /// are checked here, as open_position does, and on cap option A's worst
    /// case (`open_caps`). An order checks those at commit against its
    /// reservations, and at execution only the two freezes, on the real net
    /// (D57 (1)).
    pub exposure_caps: bool,
}

/// Where `house_open_apply` takes `margin + fee` from. Either way the pool's
/// `free_collateral`, which backs balances and reserves alike, falls by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebitFrom {
    /// The free balance (open_position).
    Balance,
    /// Collateral an order reserved at commit (`reserved_collateral`).
    Reserve,
}

/// The price-free gates of an open at the rule time, in open_position's
/// order: 0 < leverage ≤ `max_leverage`, not settled, in session.
pub fn open_gates(m: &Market, leverage: u32, rule_time: i64) -> core::result::Result<(), OpenMiss> {
    if leverage == 0 || leverage > m.max_leverage {
        return Err(OpenMiss::Leverage);
    }
    if m.is_settled() {
        return Err(OpenMiss::Settled);
    }
    if !m.is_in_session(rule_time) {
        return Err(OpenMiss::SessionClosed);
    }
    Ok(())
}

/// `acceptable_price` test: a buy needs `exec ≤ bound`, a sell `exec ≥ bound`;
/// 0 is no bound.
pub fn acceptable_ok(buy: bool, exec: u64, acceptable_price: u64) -> bool {
    acceptable_price == 0 || if buy { exec <= acceptable_price } else { exec >= acceptable_price }
}

/// `acceptable_ok` as an error (SlippageExceeded).
pub fn check_acceptable(buy: bool, exec: u64, acceptable_price: u64) -> Result<()> {
    require!(acceptable_ok(buy, exec, acceptable_price), PerpsError::SlippageExceeded);
    Ok(())
}

/// §4.4 steps 4–5 as a typed outcome: the skew execution price of the
/// open from `fill_base` (the oracle, or the oracle moved against the trader
/// by its confidence, D57 (6)), the price bound, dust, the margin in force at
/// `margin_time` against `mid`, and the fee at the request's rate. The outer
/// error is arithmetic overflow only.
#[inline(never)]
pub fn quote_open(
    m: &Market,
    p: &PoolParams,
    req: &OpenRequest,
    mid: u64,
    fill_base: u64,
    margin_time: i64,
) -> Result<core::result::Result<HouseQuote, OpenMiss>> {
    let skew = m.long_open_interest as i128 - m.short_open_interest as i128;
    let delta = match req.side {
        Side::Long => req.size as i128,
        Side::Short => -(req.size as i128),
    };
    // skew_price's checks, in its order, with a non-positive price as a miss
    let raw = pool_math::skew_price_raw(fill_base, skew, delta, p.skew_scale, p.max_impact_bps).ok_or(PerpsError::MathOverflow)?;
    if raw <= 0 {
        return Ok(Err(OpenMiss::OracleRejected));
    }
    let exec = u64::try_from(raw).map_err(|_| error!(PerpsError::MathOverflow))?;
    if !acceptable_ok(req.side == Side::Long, exec, req.acceptable_price) {
        return Ok(Err(OpenMiss::PriceBound));
    }
    let notional = u64::try_from(req.size as u128 * exec as u128 / 1_000_000).map_err(|_| error!(PerpsError::MathOverflow))?;
    if notional == 0 {
        return Ok(Err(OpenMiss::Dust));
    }
    let Some(margin) = venue_margin(m, req.side, req.size, exec, mid, req.leverage, margin_time) else {
        return Ok(Err(OpenMiss::Leverage));
    };
    let fee = u64::try_from(pool_math::ceil_u(notional as u128 * req.open_fee_bps as u128, 10_000))
        .map_err(|_| error!(PerpsError::MathOverflow))?;
    Ok(Ok(HouseQuote { exec, notional, margin, fee }))
}

/// §4.4 steps 4–5 at one oracle and time, as an error: `quote_open` with
/// the pool's fee and the oracle as the fill base.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn house_quote(m: &Market, pool: &LpPool, side: Side, size: u64, leverage: u32, oracle: u64, acceptable_price: u64, now: i64) -> Result<HouseQuote> {
    let req = OpenRequest {
        side,
        size,
        leverage,
        acceptable_price,
        limit: CollateralLimit::MaxMargin { margin: u64::MAX, fee: u64::MAX },
        open_fee_bps: pool.params.open_fee_bps,
        exposure_caps: true,
    };
    quote_open(m, &pool.params, &req, oracle, oracle, now)?.map_err(|x| error!(x.to_error()))
}

/// Cap option A's worst case for an open on `side` (D57 (1)): the pool's
/// `net` as if every pending order on that side filled and none on the
/// other, `net + pending_buy_size` for a long and `net − pending_sell_size`
/// for a short.
pub fn reserved_net(m: &Market, side: Side, net: i128) -> Result<i128> {
    match side {
        Side::Long => net.checked_add(m.pending_buy_size as i128),
        Side::Short => net.checked_sub(m.pending_sell_size as i128),
    }
    .ok_or_else(|| error!(PerpsError::MathOverflow))
}

/// §4.4 steps 7–8 as a typed outcome: the pool's caps on a house open, at
/// the oracle, under the params `p`. Net-raising opens must clear the
/// bad-debt and drawdown freezes (`drawdown` as it stands after the peak
/// touch, `Peak::drawdown_at`), then the net cap and (with the weekend bound
/// on, D43) the weekend cap, all against `capNAV`; the weekend cap's
/// `capNAV` is net of the trade's own skew-premium shortfall at `exec`
/// (`premium_shortfall`), so `G·net_notional ≤ α·B` holds after the open
/// too. Every open must fit the per-account cap on `opened_notional`.
///
/// With `exposure`, every cap and the freezes are judged on cap option A's
/// worst case (D57 (1)): the net with the pending orders on the open's side
/// filled (`reserved_net`), and `house_entry_notional` must count the
/// account's pending bounds (`UserAccount::house_with_pending`). An
/// immediate open (open_position) and a commit therefore never take the
/// headroom a pending order reserved, and that order's fill needs no cap
/// re-check. For the freezes the worst case is stricter than needed (each
/// pending order re-checks them at its execution); it keeps an immediate
/// open judged exactly as a commit at the same price would be. With
/// `exposure` false only the two freezes are checked, on the real net
/// (`OpenRequest::exposure_caps`). The outer error is arithmetic overflow
/// only.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn open_caps(
    m: &Market,
    pool: &LpPool,
    p: &PoolParams,
    v: &PoolView,
    side: Side,
    size: u64,
    oracle: u64,
    exec: u64,
    house_entry_notional: u64,
    opened_notional: u64,
    drawdown: u64,
    exposure: bool,
) -> Result<core::result::Result<(), OpenMiss>> {
    let net = if exposure { reserved_net(m, side, v.net)? } else { v.net };
    let after = match side {
        Side::Long => net.checked_add(size as i128),
        Side::Short => net.checked_sub(size as i128),
    }
    .ok_or(PerpsError::MathOverflow)?;
    if after.unsigned_abs() > net.unsigned_abs() {
        if pool.adl_required() {
            return Ok(Err(OpenMiss::AdlPending));
        }
        if pool_math::dd_freeze(drawdown, p.dd_freeze_bps) {
            return Ok(Err(OpenMiss::DrawdownFreeze));
        }
        if !exposure {
            return Ok(Ok(()));
        }
        let nn = pool_math::ceil_u(
            after.unsigned_abs().checked_mul(oracle as u128).ok_or(PerpsError::MathOverflow)?,
            1_000_000,
        );
        if !pool_math::net_cap_ok(nn, p.k_net_bps, v.cap_nav) {
            return Ok(Err(OpenMiss::NetCap));
        }
        // Always on with the weekend bound (D43), not only inside W: G can
        // rise after the params were applied, and net opened before W is
        // the net carried into the close
        if p.weekend_bound_on() {
            let short = pool_math::premium_shortfall(net, after, oracle, exec, size, p.skew_scale, p.max_impact_bps)
                .ok_or(PerpsError::MathOverflow)?;
            if !pool_math::weekend_cap_ok(nn, p.g_bps(m), p.weekend_lp_loss_bps, v.cap_nav.saturating_sub(short)) {
                return Ok(Err(OpenMiss::WeekendCap));
            }
        }
    }
    if exposure && !pool_math::per_account_ok(house_entry_notional, opened_notional, p.per_account_cap_bps, p.k_net_bps, v.cap_nav) {
        return Ok(Err(OpenMiss::AccountCap));
    }
    Ok(Ok(()))
}

/// `open_caps` on a view whose peak has been touched, every cap on, as an
/// error; `house_entry_notional` counts the account's pending bounds.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn check_open_caps(m: &Market, pool: &LpPool, v: &PoolView, side: Side, size: u64, oracle: u64, exec: u64, house_entry_notional: u64, opened_notional: u64) -> Result<()> {
    let drawdown = crate::state::drawdown_now(pool, v);
    open_caps(m, pool, &pool.params, v, side, size, oracle, exec, house_entry_notional, opened_notional, drawdown, true)?
        .map_err(|x| error!(x.to_error()))
}

/// §4.4 steps 3–8, decided from `&` state in open_position's order: the
/// gross OI cap (with `exposure_caps`) and LPs (D11), the quote
/// (`quote_open`), the collateral limit, then the pool's caps (`open_caps`)
/// on the valuation at `mid` and `rule_time`, with the drawdown against
/// `peak` as touch_peak at `rule_time` would leave it. `p` is the params
/// the open is decided under (the skew pricing, the freeze line and the
/// caps; `req.open_fee_bps` is the fee) and `peak` the drawdown peak: the
/// pool's own for open_position, an order's commit-time snapshot at its
/// execution (D57 (13)). `house` is the account's house notional, with its
/// pending orders' bounds when `exposure_caps` is on
/// (`UserAccount::house_with_pending`). On a fill, returns the quote and
/// that valuation; on a miss, the reason. The outer error is arithmetic
/// overflow, or an order's fee above the fee its commit reserved
/// (`CollateralLimit::MaxMargin`, BucketUnderflow), an invariant violation
/// rather than a miss the trader pays for. The price-free gates
/// (`open_gates`), the oracle and the funding crank come before it.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn house_open_check(
    m: &Market,
    pool: &LpPool,
    p: &PoolParams,
    house: u64,
    req: &OpenRequest,
    mid: u64,
    fill_base: u64,
    rule_time: i64,
    margin_time: i64,
    peak: Peak,
) -> Result<core::result::Result<(HouseQuote, PoolView), OpenMiss>> {
    // 3. Gross OI cap; no trading before the pool has LPs (D11). An order
    // reserved its OI at commit and executes with exposure_caps off
    if req.exposure_caps {
        let oi_ok = match req.side {
            Side::Long => m.can_increase_long_oi(req.size),
            Side::Short => m.can_increase_short_oi(req.size),
        };
        if !oi_ok {
            return Ok(Err(OpenMiss::OiCap));
        }
    }
    if pool.lp_shares == 0 {
        return Ok(Err(OpenMiss::NoLps));
    }

    // 4–6. Execution price, margin, fee, then the collateral they need
    let q = match quote_open(m, p, req, mid, fill_base, margin_time)? {
        Ok(q) => q,
        Err(x) => return Ok(Err(x)),
    };
    if !req.limit.fits(q.margin, q.fee) {
        return Ok(Err(OpenMiss::CollateralBound));
    }
    // Commit's fee reserve covers every fill within the margin bound; one
    // over it would have house_open_apply take another order's reserve
    if let CollateralLimit::MaxMargin { fee, .. } = req.limit {
        require!(q.fee <= fee, PerpsError::BucketUnderflow);
    }

    // 7–8. Pool caps at the oracle
    let v = pool_view_with(pool, m, mid, rule_time, p)?;
    let drawdown = peak.drawdown_at(&v, rule_time);
    if let Err(x) = open_caps(m, pool, p, &v, req.side, req.size, mid, q.exec, house, q.notional, drawdown, req.exposure_caps)? {
        return Ok(Err(x));
    }
    Ok(Ok((q, v)))
}

/// §4.4 step 9 for a quote house_open_check accepted on these same
/// accounts: the bucket moves (`−(margin+fee) +margin +fee`), the
/// aggregates, OI and the house notional. Its errors are invariant
/// violations only (a debit the check's limit already covered: the free
/// balance, or for `DebitFrom::Reserve` the order's `margin` and `fee`
/// bounds, which its commit reserved; or an overflow). The caller touches
/// the drawdown peak.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn house_open_apply(
    m: &mut Market,
    pool: &mut LpPool,
    user: &mut UserAccount,
    side: Side,
    size: u64,
    q: &HouseQuote,
    debit_from: DebitFrom,
) -> Result<()> {
    let total = q.margin.checked_add(q.fee).ok_or(PerpsError::MathOverflow)?;
    match debit_from {
        DebitFrom::Balance => {
            user.collateral_balance = user.collateral_balance.checked_sub(total).ok_or(PerpsError::InsufficientCollateral)?;
        }
        DebitFrom::Reserve => {
            user.reserved_collateral = user.reserved_collateral.checked_sub(total).ok_or(PerpsError::BucketUnderflow)?;
        }
    }
    pool.free_collateral = pool.free_collateral.checked_sub(total).ok_or(PerpsError::BucketUnderflow)?;
    pool.position_collateral = pool.position_collateral.checked_add(q.margin).ok_or(PerpsError::MathOverflow)?;
    distribute_fee(m, pool, q.fee)?;

    pool_add(pool, side, size, q.exec, m.cumulative_funding)?;
    match side {
        Side::Long => m.long_open_interest = m.long_open_interest.checked_add(size).ok_or(PerpsError::MathOverflow)?,
        Side::Short => m.short_open_interest = m.short_open_interest.checked_add(size).ok_or(PerpsError::MathOverflow)?,
    }
    // opened_notional(size) with opened_price = exec
    user.house_entry_notional = user.house_entry_notional.checked_add(q.notional).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// §4.4 steps 7–9 at one oracle and time, as an error: every cap, on cap
/// option A's worst case (nothing is written on a refusal), then touch_peak
/// and `house_open_apply` from the free balance. Returns the view the caps
/// were checked on.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn house_open_pool(m: &mut Market, pool: &mut LpPool, user: &mut UserAccount, side: Side, size: u64, oracle: u64, q: &HouseQuote, now: i64) -> Result<PoolView> {
    let v = crate::state::pool_view(pool, m, oracle, now, pool.params.redeem_loss_haircut_bps)?;
    let drawdown = drawdown_at(pool, &v, now);
    let house = user.house_with_pending().ok_or(PerpsError::MathOverflow)?;
    open_caps(m, pool, &pool.params, &v, side, size, oracle, q.exec, house, q.notional, drawdown, true)?.map_err(|x| error!(x.to_error()))?;
    touch_peak(pool, &v, now);
    house_open_apply(m, pool, user, side, size, q, DebitFrom::Balance)?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session;
    use crate::state::{bucket_total, pool_view, PoolParams, DD_WINDOW_SECS};

    const C6: u64 = 1_000_000;
    const O: u64 = 75 * C6;
    /// Wed 2026-11-11 12:00 ET, in session.
    const WEDNESDAY: i64 = 1_794_416_400;
    /// Sat 2026-11-14 12:00 ET, closed.
    const SATURDAY: i64 = WEDNESDAY + 3 * 86_400;

    fn bytes<T: anchor_lang::AccountSerialize>(account: &T) -> Vec<u8> {
        let mut out = Vec::new();
        account.try_serialize(&mut out).unwrap();
        out
    }

    fn market() -> Market {
        Market {
            maintenance_margin_ratio: 500, initial_margin_ratio: 1_000, weekend_initial_margin_ratio: 2_000, max_leverage: 20_000,
            taker_fee: 5, max_open_interest: 1_000_000 * C6, ..Default::default()
        }
    }

    /// $1M of cash, one share per unit: nps = 1.0
    fn pool() -> LpPool {
        let params = PoolParams { open_fee_bps: 5, ..PoolParams::neutral() };
        LpPool { cash: 1_000_000 * C6, lp_shares: 1_000_000 * C6, params, ..Default::default() }
    }

    /// 10 contracts long at 5x, no bound, an unlimited balance.
    fn req() -> OpenRequest {
        OpenRequest {
            side: Side::Long, size: 10 * C6, leverage: 5_000, acceptable_price: 0, limit: CollateralLimit::Balance(u64::MAX),
            open_fee_bps: 5, exposure_caps: true,
        }
    }

    /// house_open_check under the pool's own params and peak at the rule
    /// and margin time `t`, as open_position calls it.
    fn own(m: &Market, pool: &LpPool, house: u64, r: &OpenRequest, mid: u64, fill_base: u64, t: i64) -> Result<core::result::Result<(HouseQuote, PoolView), OpenMiss>> {
        house_open_check(m, pool, &pool.params, house, r, mid, fill_base, t, t, Peak::of(pool))
    }

    /// `own`, asserting that it left the market and the pool byte-identical.
    fn check(m: &Market, pool: &LpPool, house: u64, r: &OpenRequest, mid: u64, fill_base: u64, t: i64) -> core::result::Result<(HouseQuote, PoolView), OpenMiss> {
        let (mb, pb) = (bytes(m), bytes(pool));
        let out = own(m, pool, house, r, mid, fill_base, t).unwrap();
        assert_eq!(bytes(m), mb, "the check wrote the market");
        assert_eq!(bytes(pool), pb, "the check wrote the pool");
        out
    }

    const ALL: [OpenMiss; 15] = [
        OpenMiss::PriceBound, OpenMiss::CollateralBound, OpenMiss::Dust, OpenMiss::OiCap, OpenMiss::NetCap, OpenMiss::WeekendCap,
        OpenMiss::AccountCap, OpenMiss::AdlPending, OpenMiss::DrawdownFreeze, OpenMiss::NoLps, OpenMiss::SessionClosed,
        OpenMiss::Paused, OpenMiss::Settled, OpenMiss::Leverage, OpenMiss::OracleRejected,
    ];

    /// Each miss comes from its own trigger on an open that otherwise fills;
    /// the check writes nothing whatever it decides; the keeper fee is the
    /// trader's only for the price bound, the collateral bound and dust; and
    /// each miss is the error open_position returned for it.
    #[test]
    fn open_miss_classification() {
        let (m0, p0, r0) = (market(), pool(), req());
        let t = WEDNESDAY;
        let (q, v) = check(&m0, &p0, 0, &r0, O, O, t).unwrap();
        // 10 contracts at $75, 5x: $150 of margin, a 5 bps fee
        assert_eq!(q, HouseQuote { exec: O, notional: 750 * C6, margin: 150 * C6, fee: 375_000 });
        assert_eq!(v, pool_view(&p0, &m0, O, t, p0.params.redeem_loss_haircut_bps).unwrap());

        let cases: Vec<(OpenMiss, Market, LpPool, u64, OpenRequest, u64, u64)> = vec![
            (OpenMiss::OiCap, Market { max_open_interest: 10 * C6 - 1, ..m0.clone() }, p0.clone(), 0, r0, O, O),
            (OpenMiss::NoLps, m0.clone(), LpPool { lp_shares: 0, ..p0.clone() }, 0, r0, O, O),
            // A fill base of 0 (an oracle moved below 0 by its confidence)
            (OpenMiss::OracleRejected, m0.clone(), p0.clone(), 0, r0, O, 0),
            (OpenMiss::PriceBound, m0.clone(), p0.clone(), 0, OpenRequest { acceptable_price: O - 1, ..r0 }, O, O),
            (OpenMiss::PriceBound, m0.clone(), p0.clone(), 0, OpenRequest { side: Side::Short, acceptable_price: O + 1, ..r0 }, O, O),
            // One unit at $0.50: notional 0
            (OpenMiss::Dust, m0.clone(), p0.clone(), 0, OpenRequest { size: 1, ..r0 }, 500_000, 500_000),
            // 20x is within max_leverage but above what a 10% IM allows
            (OpenMiss::Leverage, m0.clone(), p0.clone(), 0, OpenRequest { leverage: 20_000, ..r0 }, O, O),
            (OpenMiss::CollateralBound, m0.clone(), p0.clone(), 0, OpenRequest { limit: CollateralLimit::Balance(q.margin + q.fee - 1), ..r0 }, O, O),
            (OpenMiss::CollateralBound, m0.clone(), p0.clone(), 0, OpenRequest { limit: CollateralLimit::MaxMargin { margin: q.margin - 1, fee: q.fee }, ..r0 }, O, O),
            (OpenMiss::AdlPending, m0.clone(), LpPool { pending_bad_debt_short: 1, ..p0.clone() }, 0, r0, O, O),
            // nps 1.0 against a peak of 2.0 set a second ago: 50% ≥ 10%
            (
                OpenMiss::DrawdownFreeze,
                m0.clone(),
                LpPool { nps_peak: 2 * C6, nps_peak_at: t - 1, params: PoolParams { dd_freeze_bps: 1_000, ..p0.params }, ..p0.clone() },
                0, r0, O, O,
            ),
            // k_net 0.01% of capNAV ($100) under $750 of net
            (OpenMiss::NetCap, m0.clone(), LpPool { params: PoolParams { k_net_bps: 1, ..p0.params }, ..p0.clone() }, 0, r0, O, O),
            // α/G·capNAV = 10%/20% of $1M = $500k under $600k of net
            (
                OpenMiss::WeekendCap,
                m0.clone(),
                LpPool { params: PoolParams { weekend_cap_window_secs: 86_400, weekend_lp_loss_bps: 1_000, ..p0.params }, ..p0.clone() },
                0, OpenRequest { size: 8_000 * C6, ..r0 }, O, O,
            ),
            // 2.5% × 10 of capNAV = $250k already used by the account
            (
                OpenMiss::AccountCap,
                m0.clone(),
                LpPool { params: PoolParams { per_account_cap_bps: 250, ..p0.params }, ..p0.clone() },
                250_000 * C6, r0, O, O,
            ),
        ];
        for (want, m, pool, house, r, mid, base) in &cases {
            assert_eq!(check(m, pool, *house, r, *mid, *base, t).map(|_| ()), Err(*want), "{:?}", want);
            // The order path checks only the freezes at execution (D57 (1))
            let freezes_only = check(m, pool, *house, &OpenRequest { exposure_caps: false, ..*r }, *mid, *base, t).map(|_| ());
            match want {
                OpenMiss::OiCap | OpenMiss::NetCap | OpenMiss::WeekendCap | OpenMiss::AccountCap => assert_eq!(freezes_only, Ok(()), "{:?}", want),
                _ => assert_eq!(freezes_only, Err(*want), "{:?}", want),
            }
        }
        // Reducing |net| skips the freezes and the net caps, not the account cap
        let mut long_book = m0.clone();
        long_book.long_open_interest = 20 * C6;
        let mut frozen = LpPool { pending_bad_debt_short: 1, ..p0.clone() };
        crate::state::pool_add(&mut frozen, Side::Long, 20 * C6, O, 0).unwrap();
        let short = OpenRequest { side: Side::Short, ..r0 };
        assert!(check(&long_book, &frozen, 0, &short, O, O, t).is_ok());
        frozen.params.per_account_cap_bps = 250;
        assert_eq!(check(&long_book, &frozen, 250_000 * C6, &short, O, O, t).map(|_| ()), Err(OpenMiss::AccountCap));

        // The price-free gates, in open_position's order
        assert_eq!(open_gates(&m0, 0, t), Err(OpenMiss::Leverage));
        assert_eq!(open_gates(&m0, 20_001, t), Err(OpenMiss::Leverage));
        let settled = Market { settlement_price: O, session_schedule: session::SCHEDULE_CME_GLOBEX, ..m0.clone() };
        assert_eq!(open_gates(&settled, 30_000, SATURDAY), Err(OpenMiss::Leverage));
        assert_eq!(open_gates(&settled, 5_000, SATURDAY), Err(OpenMiss::Settled));
        let cme = Market { session_schedule: session::SCHEDULE_CME_GLOBEX, ..m0.clone() };
        assert_eq!(open_gates(&cme, 5_000, SATURDAY), Err(OpenMiss::SessionClosed));
        assert_eq!(open_gates(&cme, 20_000, t), Ok(()));

        // Who pays the keeper fee, and today's errors
        for x in ALL {
            assert_eq!(
                x.charges_keeper_fee(),
                matches!(x, OpenMiss::PriceBound | OpenMiss::CollateralBound | OpenMiss::Dust),
                "{:?}", x
            );
        }
        let code = |e: PerpsError| u32::from(e);
        let errors: Vec<u32> = ALL.iter().map(|x| code(x.to_error())).collect();
        let today: Vec<u32> = [
            PerpsError::SlippageExceeded, PerpsError::InsufficientCollateral, PerpsError::PositionTooSmall,
            PerpsError::OpenInterestCapExceeded, PerpsError::PoolExposureLimit, PerpsError::PoolWeekendExposureLimit,
            PerpsError::AccountExposureLimit, PerpsError::PoolAdlPending, PerpsError::PoolDrawdownFreeze, PerpsError::PoolHasNoLps,
            PerpsError::MarketClosed, PerpsError::MarketPaused, PerpsError::MarketSettled, PerpsError::ExcessiveLeverage,
            PerpsError::InvalidOraclePrice,
        ]
        .into_iter()
        .map(code)
        .collect();
        assert_eq!(errors, today);
        assert_eq!(code(CollateralLimit::Balance(0).miss_error()), code(PerpsError::InsufficientCollateral));
        assert_eq!(code(CollateralLimit::MaxMargin { margin: 0, fee: 0 }.miss_error()), code(PerpsError::MaxCollateralExceeded));
        // The free-balance limit counts the fee, the order's margin only
        assert!(CollateralLimit::Balance(q.margin + q.fee).fits(q.margin, q.fee));
        assert!(CollateralLimit::MaxMargin { margin: q.margin, fee: 0 }.fits(q.margin, u64::MAX));
        // An order's fee over its reserved fee is an invariant error, not a
        // miss, and writes nothing; at the reserved fee it fills
        let short_fee = OpenRequest { limit: CollateralLimit::MaxMargin { margin: q.margin, fee: q.fee - 1 }, ..r0 };
        let (mb, pb) = (bytes(&m0), bytes(&p0));
        let e = own(&m0, &p0, 0, &short_fee, O, O, t).unwrap_err();
        assert_eq!(e, PerpsError::BucketUnderflow.into());
        assert_eq!((bytes(&m0), bytes(&p0)), (mb, pb));
        let exact = OpenRequest { limit: CollateralLimit::MaxMargin { margin: q.margin, fee: q.fee }, ..r0 };
        assert_eq!(check(&m0, &p0, 0, &exact, O, O, t).map(|(q, _)| q), Ok(q));
    }

    /// The freeze reads the drawdown as touch_peak at the rule time leaves
    /// the given peak: a peak a week old resets, so it no longer freezes,
    /// before or after the touch. The rule time also sets the vesting term;
    /// the margin time sets the weekend margin apart from it.
    #[test]
    fn the_check_takes_each_time_where_it_belongs() {
        let (m, r) = (market(), req());
        let p = LpPool { nps_peak: 2 * C6, nps_peak_at: WEDNESDAY, params: PoolParams { dd_freeze_bps: 1_000, ..pool().params }, ..pool() };
        let at = |pool: &LpPool, t: i64| house_open_check(&m, pool, &pool.params, 0, &r, O, O, t, WEDNESDAY, Peak::of(pool)).unwrap().map(|_| ());
        assert_eq!(at(&p, WEDNESDAY + DD_WINDOW_SECS - 1), Err(OpenMiss::DrawdownFreeze));
        assert_eq!(at(&p, WEDNESDAY + DD_WINDOW_SECS), Ok(()));
        let mut touched = p.clone();
        let v = pool_view(&touched, &m, O, WEDNESDAY, 0).unwrap();
        touch_peak(&mut touched, &v, WEDNESDAY + DD_WINDOW_SECS);
        assert_eq!(at(&touched, WEDNESDAY + DD_WINDOW_SECS), Ok(()));

        // $10k vesting over 4 days from Wednesday: the view is at the rule time
        let vesting = LpPool { vest_amount: 10_000 * C6, vest_start: WEDNESDAY, vest_end: WEDNESDAY + 4 * 86_400, ..pool() };
        let (_, v) = house_open_check(&m, &vesting, &vesting.params, 0, &r, O, O, WEDNESDAY + 86_400, WEDNESDAY, Peak::of(&vesting)).unwrap().unwrap();
        assert_eq!(v, pool_view(&vesting, &m, O, WEDNESDAY + 86_400, vesting.params.redeem_loss_haircut_bps).unwrap());
        assert_ne!(v, pool_view(&vesting, &m, O, WEDNESDAY + 2 * 86_400, vesting.params.redeem_loss_haircut_bps).unwrap());

        // 7x needs the weekend IM (20%) only inside the pre-close window
        let weekend = Market { session_schedule: session::SCHEDULE_CME_GLOBEX, pre_close_window_secs: 7_200, ..m.clone() };
        let close = WEDNESDAY + 2 * 86_400 + 5 * 3_600; // Fri 17:00 ET
        let seven = OpenRequest { leverage: 7_000, ..r };
        let p0 = pool();
        let margin_at = |margin_time: i64| house_open_check(&weekend, &p0, &p0.params, 0, &seven, O, O, close - 10, margin_time, Peak::of(&p0)).unwrap().map(|_| ());
        assert_eq!(margin_at(close - 7_201), Ok(()));
        assert_eq!(margin_at(close - 7_200), Err(OpenMiss::Leverage));
    }

    /// An order's execution decides under the terms its commit snapshotted
    /// (D57 (13)): the params it is given, not the pool's (skew pricing
    /// applied since moves nothing), and the peak it is given, not the
    /// pool's (a peak raised since at a later price freezes nothing), with
    /// the freeze line of those params.
    #[test]
    fn the_check_takes_the_terms_it_is_given() {
        let (m, r) = (market(), OpenRequest { exposure_caps: false, ..req() });
        let t = WEDNESDAY;
        let flat = pool().params;
        let skewed = LpPool { params: PoolParams { skew_scale: 2_500_000_000_000, max_impact_bps: 100, ..flat }, ..pool() };
        let (q, v) = house_open_check(&m, &skewed, &flat, 0, &r, O, O, t, t, Peak::of(&skewed)).unwrap().unwrap();
        assert_eq!(q.exec, O);
        assert_eq!(v, pool_view(&pool(), &m, O, t, flat.redeem_loss_haircut_bps).unwrap());
        let (q2, _) = own(&m, &skewed, 0, &r, O, O, t).unwrap().unwrap();
        assert!(q2.exec > O, "{}", q2.exec);

        // nps 1.0 under a pool peak of 2.0 set after the commit
        let raised = LpPool { nps_peak: 2 * C6, nps_peak_at: t - 1, params: PoolParams { dd_freeze_bps: 1_000, ..flat }, ..pool() };
        assert_eq!(own(&m, &raised, 0, &r, O, O, t).unwrap().map(|_| ()), Err(OpenMiss::DrawdownFreeze));
        let at_commit = Peak { nps: C6, at: t - 1 };
        assert!(house_open_check(&m, &raised, &raised.params, 0, &r, O, O, t, t, at_commit).unwrap().is_ok());
        // The peak given is touched at the rule time: a week old, it resets
        let old = Peak { nps: 2 * C6, at: t - DD_WINDOW_SECS };
        assert!(house_open_check(&m, &raised, &raised.params, 0, &r, O, O, t, t, old).unwrap().is_ok());
        // A freeze line of 0 in the params given is off
        let line_off = PoolParams { dd_freeze_bps: 0, ..raised.params };
        assert!(house_open_check(&m, &raised, &line_off, 0, &r, O, O, t, t, Peak::of(&raised)).unwrap().is_ok());
    }

    /// Cap option A (D57 (1)): with the exposure caps on, an open is judged
    /// as if every pending order on its side filled first (the market's
    /// pending buys or sells), for the freezes and the net cap alike; with
    /// them off (an order's execution) only the real net counts.
    #[test]
    fn exposure_caps_count_the_reservations() {
        let (m0, p0, r0) = (market(), pool(), req());
        let t = WEDNESDAY;
        // k_net 1% of capNAV, $10,000: 100 long ($7,500) fits alone
        let capped = LpPool { params: PoolParams { k_net_bps: 100, ..p0.params }, ..p0.clone() };
        let long = OpenRequest { size: 100 * C6, ..r0 };
        let short = OpenRequest { side: Side::Short, ..long };
        assert!(check(&m0, &capped, 0, &long, O, O, t).is_ok());
        // 40 pending buys: $10,500 for a long; a short's worst case leaves them out
        let buys = Market { pending_buy_size: 40 * C6, pending_long_oi: 40 * C6, ..m0.clone() };
        assert_eq!(check(&buys, &capped, 0, &long, O, O, t).map(|_| ()), Err(OpenMiss::NetCap));
        assert!(check(&buys, &capped, 0, &short, O, O, t).is_ok());
        let sells = Market { pending_sell_size: 40 * C6, pending_short_oi: 40 * C6, ..m0.clone() };
        assert!(check(&sells, &capped, 0, &long, O, O, t).is_ok());
        assert_eq!(check(&sells, &capped, 0, &short, O, O, t).map(|_| ()), Err(OpenMiss::NetCap));
        assert!(check(&buys, &capped, 0, &OpenRequest { exposure_caps: false, ..long }, O, O, t).is_ok());

        // The freezes: the pool long 20 with bad debt pending. A short of 10
        // lowers |net|, unless 30 pending sells fill first
        let mut book = m0.clone();
        book.long_open_interest = 20 * C6;
        let mut frozen = LpPool { pending_bad_debt_short: 1, ..p0.clone() };
        crate::state::pool_add(&mut frozen, Side::Long, 20 * C6, O, 0).unwrap();
        let ten = OpenRequest { side: Side::Short, ..r0 };
        assert!(check(&book, &frozen, 0, &ten, O, O, t).is_ok());
        let pending = Market { pending_sell_size: 30 * C6, pending_short_oi: 30 * C6, ..book.clone() };
        assert_eq!(check(&pending, &frozen, 0, &ten, O, O, t).map(|_| ()), Err(OpenMiss::AdlPending));
        assert!(check(&pending, &frozen, 0, &OpenRequest { exposure_caps: false, ..ten }, O, O, t).is_ok());

        // The per-account cap's house notional counts the pending bounds
        let u = UserAccount { house_entry_notional: 7, pending_house_notional: 5, ..Default::default() };
        assert_eq!(u.house_with_pending(), Some(12));
        assert_eq!(UserAccount { house_entry_notional: u64::MAX, pending_house_notional: 1, ..u }.house_with_pending(), None);
    }

    /// The split reproduces the one-step helper and moves value between
    /// buckets only, from the free balance or from an order's reserve.
    #[test]
    fn check_then_apply_matches_the_one_step_open() {
        let r = OpenRequest { side: Side::Short, size: 1_234 * C6, ..req() };
        let mut p = pool();
        p.params.skew_scale = 2_500_000_000_000;
        p.params.max_impact_bps = 100;
        p.params.treasury_fee_bps = 1_000;
        p.params.insurance_target = 10 * C6;
        let user0 = UserAccount { collateral_balance: 100_000 * C6, ..Default::default() };
        p.free_collateral = user0.collateral_balance;

        let (mut m1, mut p1, mut u1) = (market(), p.clone(), user0.clone());
        let q = house_quote(&m1, &p1, r.side, r.size, r.leverage, O, 0, WEDNESDAY).unwrap();
        let v1 = house_open_pool(&mut m1, &mut p1, &mut u1, r.side, r.size, O, &q, WEDNESDAY).unwrap();

        let (mut m2, mut p2, mut u2) = (market(), p.clone(), user0.clone());
        let before = bucket_total(&p2, &m2);
        let (q2, v2) = own(&m2, &p2, 0, &r, O, O, WEDNESDAY).unwrap().unwrap();
        touch_peak(&mut p2, &v2, WEDNESDAY);
        house_open_apply(&mut m2, &mut p2, &mut u2, r.side, r.size, &q2, DebitFrom::Balance).unwrap();
        assert_eq!((q2, v2), (q, v1));
        assert!(q.exec < O, "a short sells at the skew price");
        assert_eq!((bytes(&m2), bytes(&p2), bytes(&u2)), (bytes(&m1), bytes(&p1), bytes(&u1)));
        assert_eq!(bucket_total(&p2, &m2), before);
        assert_eq!(u2.collateral_balance, user0.collateral_balance - q.margin - q.fee);

        // From a reserve: the same moves, and free still backs balance + reserve
        let (mut m3, mut p3) = (market(), p.clone());
        let mut u3 = UserAccount { collateral_balance: 7 * C6, reserved_collateral: user0.collateral_balance - 7 * C6, ..Default::default() };
        let order = OpenRequest { limit: CollateralLimit::MaxMargin { margin: q.margin, fee: q.fee }, ..r };
        let (q3, v3) = own(&m3, &p3, 0, &order, O, O, WEDNESDAY).unwrap().unwrap();
        touch_peak(&mut p3, &v3, WEDNESDAY);
        house_open_apply(&mut m3, &mut p3, &mut u3, r.side, r.size, &q3, DebitFrom::Reserve).unwrap();
        assert_eq!((bytes(&m3), bytes(&p3)), (bytes(&m1), bytes(&p1)));
        assert_eq!(p3.free_collateral, u3.collateral_balance + u3.reserved_collateral);
        assert_eq!(u3.collateral_balance, 7 * C6);
    }

    /// The open fee an order's commit reserves beside `max_collateral`, on
    /// `bound_notional` (`CollateralLimit::MaxMargin`): a fill within the
    /// margin bound has a notional of at most `max_collateral·lev/1000`
    /// (venue_margin is at least `ceil(notional·1000/lev)`), and a long's
    /// is at most `size·A`.
    fn reserved_fee(side: Side, size: u64, acceptable: u64, max_collateral: u64, leverage: u32, bps: u16) -> u64 {
        let by_margin = max_collateral as u128 * leverage as u128 / 1_000;
        let bound = match side {
            Side::Long => by_margin.min(size as u128 * acceptable as u128 / 1_000_000),
            Side::Short => by_margin,
        };
        pool_math::ceil_u(bound * bps as u128, 10_000) as u64
    }

    /// Review finding: a short fills at or above its price bound, so a fee
    /// reserved at the bound under-covers it, and house_open_apply would
    /// take the shortfall from another order's reserve. The check refuses
    /// that as an invariant error. Reserved on `bound_notional`, the fee
    /// covers every fill the margin bound accepts, at any price, skew, fill
    /// base and leverage: the apply from a reserve of exactly
    /// `max_collateral + fee` leaves the unused rest.
    #[test]
    fn the_reserved_fee_covers_every_fill_within_the_bound() {
        // The worked example: 1,000 contracts short at 5x with A = $74, filled
        // at $75. max_collateral = $15,000, the margin at $75
        let size = 1_000 * C6;
        let short = OpenRequest {
            side: Side::Short, size, leverage: 5_000, acceptable_price: O - C6,
            limit: CollateralLimit::MaxMargin { margin: 15_000 * C6, fee: 0 }, open_fee_bps: 5, exposure_caps: false,
        };
        let at = |fee: u64| {
            let r = OpenRequest { limit: CollateralLimit::MaxMargin { margin: 15_000 * C6, fee }, ..short };
            own(&market(), &pool(), 0, &r, O, O, WEDNESDAY).unwrap()
        };
        // The fee at A ($37.00) is $0.50 short of the fee at the fill
        let fee_at_a = pool_math::ceil_u(74_000 * C6 as u128 * 5, 10_000) as u64;
        assert_eq!(fee_at_a, 37 * C6);
        assert_eq!(
            own(&market(), &pool(), 0, &OpenRequest { limit: CollateralLimit::MaxMargin { margin: 15_000 * C6, fee: fee_at_a }, ..short }, O, O, WEDNESDAY)
                .unwrap_err(),
            PerpsError::BucketUnderflow.into()
        );
        // On bound_notional ($75,000) it is $37.50, the fee at the fill
        let fee = reserved_fee(Side::Short, size, O - C6, 15_000 * C6, 5_000, 5);
        assert_eq!(fee, 37_500_000);
        let (q, _) = at(fee).unwrap();
        assert_eq!(q, HouseQuote { exec: O, notional: 75_000 * C6, margin: 15_000 * C6, fee });

        // Every side, leverage, bound, price and fill base
        let mut p = pool();
        p.params.skew_scale = 2_500_000_000_000;
        p.params.max_impact_bps = 100;
        let mut fills = 0;
        for side in [Side::Long, Side::Short] {
            let acceptable = if side == Side::Long { O + C6 } else { O - C6 };
            for leverage in [1_000u32, 3_000, 5_000, 10_000] {
                // commit's minimum for a short (the margin at A), and above it
                let at_a = pool_math::ceil_u(size as u128 * acceptable as u128 / 1_000_000 * 1_000, leverage as u128) as u64;
                for max_collateral in [at_a, at_a + at_a / 100, at_a + at_a / 10, 2 * at_a] {
                    let fee = reserved_fee(side, size, acceptable, max_collateral, leverage, 5);
                    for mid in (0..=40).map(|k| 70 * C6 + k * 250_000) {
                        for fill_base in [mid - 40_000, mid, mid + 40_000] {
                            let r = OpenRequest {
                                side, size, leverage, acceptable_price: acceptable, limit: CollateralLimit::MaxMargin { margin: max_collateral, fee },
                                open_fee_bps: 5, exposure_caps: false,
                            };
                            let what = (side == Side::Long, leverage, max_collateral, mid, fill_base);
                            let (q, v) = match check(&market(), &p, 0, &r, mid, fill_base, WEDNESDAY) {
                                Ok(fill) => fill,
                                Err(x) => {
                                    assert!(matches!(x, OpenMiss::PriceBound | OpenMiss::CollateralBound), "{:?}: {:?}", what, x);
                                    continue;
                                }
                            };
                            fills += 1;
                            let (mut m, mut pool) = (market(), p.clone());
                            let reserve = max_collateral + fee;
                            pool.free_collateral = reserve;
                            let mut user = UserAccount { reserved_collateral: reserve, ..Default::default() };
                            touch_peak(&mut pool, &v, WEDNESDAY);
                            house_open_apply(&mut m, &mut pool, &mut user, side, size, &q, DebitFrom::Reserve).unwrap();
                            assert_eq!(user.reserved_collateral, (max_collateral - q.margin) + (fee - q.fee), "{:?}", what);
                        }
                    }
                }
            }
        }
        assert!(fills > 300, "{}", fills);
    }

    /// Review finding (D43, skew clamp): a net-raising house open that
    /// crosses into the `max_impact` clamp pays `s·o·1%` but raises the
    /// unwind premium `NAV_redeem` owes by more, so `B` falls in the same
    /// transaction. The weekend cap counts that shortfall, so an open at the
    /// cap still leaves `G·net_notional ≤ α·B` after it. Through the split,
    /// paid from an order's reserve.
    #[test]
    fn weekend_cap_holds_after_a_clamped_open() {
        let m = Market {
            maintenance_margin_ratio: 500, initial_margin_ratio: 1_000, weekend_initial_margin_ratio: 2_000,
            max_leverage: 20_000, taker_fee: 5, max_open_interest: u64::MAX, ..Default::default()
        };
        let params = PoolParams {
            skew_scale: 2_500_000_000_000, max_impact_bps: 100, redeem_loss_haircut_bps: 5_000,
            weekend_cap_window_secs: 86_400, weekend_lp_loss_bps: 1_000, ..PoolParams::neutral()
        };
        let o = 75 * C6;
        // +25k contracts of venue net at $75 (quadratic branch), B ≈ $12.75M
        let base = |cash: u64| {
            let (mut m, mut pool) = (m, LpPool { cash, lp_shares: cash, params, ..Default::default() });
            let n0 = 25_000 * C6;
            crate::state::pool_add(&mut pool, Side::Long, n0, o, 0).unwrap();
            m.long_open_interest = n0;
            (m, pool)
        };
        let (m0, pool0) = base(12_760_000 * C6);
        let v = pool_view(&pool0, &m0, o, 0, params.redeem_loss_haircut_bps).unwrap();
        let g = params.g_bps(&m0);
        assert_eq!(g, 2_000);
        // The largest long the pre-trade view alone would allow: G·nn ≤ α·capNAV
        let nn_max = pool_math::weekend_target(params.weekend_lp_loss_bps, v.cap_nav, g);
        let n_max = (nn_max * 1_000_000 / o as u128) as u64;
        let s = n_max - 25_000 * C6;
        assert!(s > 50_000 * C6, "the trade crosses into the clamp: {}", s);
        let try_open = |s: u64| -> core::result::Result<PoolView, OpenMiss> {
            let (mut m, mut pool) = (m0.clone(), pool0.clone());
            let reserve = 10_000_000 * C6;
            let mut user = UserAccount { reserved_collateral: reserve, ..Default::default() };
            pool.free_collateral = reserve;
            let r = OpenRequest {
                side: Side::Long, size: s, leverage: 1_000, acceptable_price: 0,
                limit: CollateralLimit::MaxMargin { margin: reserve, fee: 0 },
                open_fee_bps: params.open_fee_bps, exposure_caps: true,
            };
            let (q, v) = own(&m, &pool, user.house_entry_notional, &r, o, o, 0).unwrap()?;
            touch_peak(&mut pool, &v, 0);
            house_open_apply(&mut m, &mut pool, &mut user, Side::Long, s, &q, DebitFrom::Reserve).unwrap();
            Ok(pool_view(&pool, &m, o, 0, params.redeem_loss_haircut_bps).unwrap())
        };
        let post_ok = |w: &PoolView| pool_math::weekend_cap_ok(w.net_notional, g, params.weekend_lp_loss_bps, w.b);
        // At the pre-trade edge the open would end above the bound: refused
        match try_open(s) {
            Ok(w) => assert!(post_ok(&w), "open at the pre-trade edge left G·nn {} over α·B {}", w.net_notional * g as u128, w.b * 1_000),
            Err(x) => assert_eq!(x, OpenMiss::WeekendCap),
        }
        // The largest open the cap accepts keeps the bound after it
        let (mut lo, mut hi) = (0u64, s);
        while lo < hi {
            let mid = lo + (hi - lo + 1) / 2;
            if try_open(mid).is_ok() { lo = mid } else { hi = mid - 1 }
        }
        assert!(lo > 50_000 * C6 && lo < s);
        let w = try_open(lo).unwrap();
        assert!(post_ok(&w), "G·nn {} over α·B {}", w.net_notional * g as u128, w.b * 1_000);
    }
}
