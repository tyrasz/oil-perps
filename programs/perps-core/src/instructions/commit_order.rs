//! commit_order: the first step of a delayed open (docs/lp-pool.md D57).
//!
//! The owner commits to an open; it fills later, in execute_order, at the
//! first Pyth update published at or after the target time
//! `t* = max(clock, pinned publish_time) + min_delay`, a price nobody knew at
//! commit. Commit reads no price for the fill. It checks everything that
//! does not depend on the fill price, reserves the most the order can cost
//! (`max_collateral`, the open fee on its notional bound and the keeper fee)
//! and creates the order and its `Opening` Position, whose rent the owner
//! pays.
//!
//! Cap option A (D57 (1)): the gross OI cap, the net and weekend caps, the
//! per-account cap and the two freezes are checked here, at the pinned
//! price, against the worst case of every pending order on the same side
//! filling, and the order's share is reserved on the market and the
//! account. Execution then re-checks only the freezes, so nobody can make a
//! committed order miss for free by moving a cap after seeing its price.
//!
//! A reservation costs what it reserves: an order whose bounds could not
//! fill near the pinned price is refused (`ORDER_BAND_BPS`), so holding
//! `size` of the caps takes collateral for about that size's margin, as a
//! position of it would. The order also snapshots the pool terms its fill
//! depends on (D57 (13)): the skew pricing, the freeze line and the
//! drawdown peak.
//!
//! No pool params change can take effect while the order is live: commit
//! applies a proposal already due and refuses one due before the order's
//! deadline (`params_for_order`, D57). Nor can a feed rotation: one due
//! before the deadline refuses the commit (`Market::oracle_for_order`).

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::events::OrderCommitted;
use crate::instructions::adl::write_off_due;
use crate::instructions::house_open::{open_caps, open_gates, OpenMiss};
use crate::oracle::read_pinned_anchor;
use crate::pool_math;
use crate::pyth_receiver::{target_time, TargetRejection};
use crate::state::{
    params_for_order, pool_view, reserve, reserve_open, side_u8, LpPool, Market, OrderKind, Peak, PendingOrder, Position, Side,
    UserAccount,
};

/// The lead estimate commit passes to the t* rule: 0 for now (D57 (3)).
pub const ORDER_LEAD_SECS: i64 = 0;

/// How far from the pinned price an open's bounds may let it miss (D57
/// (1)): 10%. Commit refuses a long whose acceptable price is more than
/// this below the pinned price, a short whose acceptable price is more than
/// this above it (SlippageExceeded), and an order whose notional bound
/// (`open_notional_bound`) is under `1 − this` of its size's notional at
/// the pinned price (MaxCollateralExceeded). Such an order could not fill
/// unless the price moved this far between the pinned update and t*, a few
/// seconds; it would hold `size` of the OI and net reservations while
/// posting next to no collateral. With the band, reserving `size` takes at
/// least 90% of the margin a position of `size` takes. The pinned price may
/// be stale (no age check, D57 (11)), as the caps' valuation may.
pub const ORDER_BAND_BPS: u64 = 1_000;

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitOrderParams {
    /// `UserAccount.order_nonce + 1` (OrderNonceMismatch otherwise): seeds
    /// the order and its Position, and becomes the new `order_nonce`.
    pub nonce: u64,
    pub side: u8,              // 0 = Long, 1 = Short
    pub size: u64,             // contracts, 6 decimals
    pub leverage: u32,         // 3 decimals: 10x = 10_000
    /// Worst acceptable execution price (6 decimals): a long fills at or
    /// below it, a short at or above. Required (PriceBoundRequired).
    pub acceptable_price: u64,
    /// The most margin the trader posts at the fill price; a fill needing
    /// more is not filled, with the keeper fee charged.
    pub max_collateral: u64,
}

#[derive(Accounts)]
#[instruction(params: CommitOrderParams)]
pub struct CommitOrder<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    // Anchor creates both init accounts below before it runs this field's
    // constraints, whatever the field order. So a nonce whose order PDA is
    // free (0, or one ahead) is refused here (OrderNonceMismatch), and the
    // creation reverts with it. A nonce whose order is still live (a client
    // that read a stale order_nonce) fails earlier, in the system program's
    // allocate: InstructionError(0, Custom(0)), AccountAlreadyInUse
    #[account(
        mut,
        seeds = [b"user", owner.key().as_ref(), market.key().as_ref()],
        bump = user_account.bump,
        constraint = user_account.owner == owner.key(),
        constraint = Some(params.nonce) == user_account.order_nonce.checked_add(1) @ PerpsError::OrderNonceMismatch
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // mut: the order's OI and net reservations (D57 (1)). A settled market
    // is also paused; it reports MarketSettled
    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
        constraint = !market.is_settled() @ PerpsError::MarketSettled,
        constraint = !market.is_paused @ PerpsError::MarketPaused
    )]
    pub market: Box<Account<'info, Market>>,

    // mut: a params proposal already due is applied first (params_for_order)
    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    /// CHECK: the market's pinned feed account; read_pinned_anchor checks
    /// the key (InvalidOracleAccount) and the update
    pub pyth_price_feed: UncheckedAccount<'info>,

    #[account(
        init,
        payer = owner,
        space = PendingOrder::LEN,
        seeds = [PendingOrder::SEED, owner.key().as_ref(), market.key().as_ref(), &params.nonce.to_le_bytes()],
        bump
    )]
    pub order: Box<Account<'info, PendingOrder>>,

    // Seeded by the order's nonce under its own prefix (D57 (12))
    #[account(
        init,
        payer = owner,
        space = Position::LEN,
        seeds = [PendingOrder::POSITION_SEED, owner.key().as_ref(), market.key().as_ref(), &params.nonce.to_le_bytes()],
        bump
    )]
    pub position: Box<Account<'info, Position>>,

    pub system_program: Program<'info, System>,
}

/// What commit decided for an open, before anything is written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OpenCommit {
    pub side: Side,
    pub target_time: i64,
    pub exec_deadline: i64,
    /// `open_notional_bound`: reserved as pending house notional.
    pub bound: u64,
    /// `max_collateral + open_fee_reserve(bound) + keeper_fee`.
    pub reserved: u64,
    /// The drawdown peak as commit's touch at the pinned price would leave
    /// it, which execution measures the t* valuation against (D57 (13)).
    pub peak: Peak,
}

/// Every check commit makes on an open, from `&` state, in order:
///
/// 1. side, size, then open_position's gates at the clock `t_c`: leverage
///    in `1..=max_leverage`, not settled, in session (MarketClosed);
/// 2. a price bound (PriceBoundRequired) and a margin bound
///    (InvalidOrderParams);
/// 3. LPs (PoolHasNoLps), and the gross OI cap counting every pending
///    order's reservation (OpenInterestCapExceeded);
/// 4. t* from the pinned `anchor_publish_time` (ClockBehindFeed when the
///    feed is more than `min_delay` ahead of the clock), the deadline, and
///    the session at t* (MarketClosed): an order sure to miss is refused,
///    not queued;
/// 5. the leverage under the initial margin at t* and at `exec_deadline`,
///    whichever is higher (ExcessiveLeverage), for every notional:
///    `leverage·IM ≤ 10^7`;
/// 6. the bounds: a long's notional at its price bound is not 0
///    (PositionTooSmall); a short fills at or above its bound, so its
///    `max_collateral` must cover the margin there,
///    `ceil(N_A·1000/leverage)` (MaxCollateralExceeded);
/// 7. the bounds near the pinned price `mark` (`ORDER_BAND_BPS`): the price
///    bound within the band (SlippageExceeded), then the notional bound at
///    least `1 − band` of `size·mark` (MaxCollateralExceeded);
/// 8. the reserve against the free balance (InsufficientCollateral);
/// 9. the caps of option A at the pinned price `mark` (`commit_caps`).
///
/// `min_delay()` is at least 1, so t* is after the pinned update.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn open_commit_check(
    m: &Market,
    pool: &LpPool,
    user: &UserAccount,
    p: &CommitOrderParams,
    anchor_publish_time: i64,
    mark: u64,
    t_c: i64,
) -> Result<OpenCommit> {
    let side = match p.side {
        0 => Side::Long,
        1 => Side::Short,
        _ => return err!(PerpsError::InvalidPositionSide),
    };
    require!(p.size > 0, PerpsError::PositionTooSmall);
    open_gates(m, p.leverage, t_c).map_err(|x| error!(x.to_error()))?;
    require!(p.acceptable_price > 0, PerpsError::PriceBoundRequired);
    require!(p.max_collateral > 0, PerpsError::InvalidOrderParams);
    require!(pool.lp_shares > 0, PerpsError::PoolHasNoLps);
    let oi_ok = match side {
        Side::Long => m.can_increase_long_oi(p.size),
        Side::Short => m.can_increase_short_oi(p.size),
    };
    require!(oi_ok, PerpsError::OpenInterestCapExceeded);

    let (t_star, exec_deadline) = order_times(m, t_c, anchor_publish_time)?;
    require!(m.is_in_session(t_star), PerpsError::MarketClosed);
    let im = m.margin_ratios(t_star).0.max(m.margin_ratios(exec_deadline).0);
    require!(p.leverage as u64 * im as u64 <= 10_000_000, PerpsError::ExcessiveLeverage);

    let n_a = p.size as u128 * p.acceptable_price as u128 / 1_000_000;
    match side {
        Side::Long => require!(n_a > 0, PerpsError::PositionTooSmall),
        Side::Short => require!(
            p.max_collateral as u128 >= pool_math::ceil_u(n_a * 1_000, p.leverage as u128),
            PerpsError::MaxCollateralExceeded
        ),
    }
    let buy = side == Side::Long;
    let bound = pool_math::open_notional_bound(buy, p.size, p.acceptable_price, p.max_collateral, p.leverage).ok_or(PerpsError::MathOverflow)?;
    require!(within_band(buy, p.acceptable_price, mark), PerpsError::SlippageExceeded);
    require!(bound_covers_size(bound, p.size, mark), PerpsError::MaxCollateralExceeded);
    let fee = pool_math::open_fee_reserve(bound, pool.params.open_fee_bps).ok_or(PerpsError::MathOverflow)?;
    let reserved = p.max_collateral.checked_add(fee).and_then(|x| x.checked_add(m.keeper_fee)).ok_or(PerpsError::MathOverflow)?;
    require!(reserved <= user.collateral_balance, PerpsError::InsufficientCollateral);

    let peak = commit_caps(m, pool, user, side, p.size, bound, mark, t_c)?.map_err(|x| error!(x.to_error()))?;
    Ok(OpenCommit { side, target_time: t_star, exec_deadline, bound, reserved, peak })
}

/// An order's target time t* and execution deadline for a commit at `t_c`
/// with the pinned publish time `p_c` (`pyth_receiver::target_time` with
/// the market's `min_delay` and `ORDER_LEAD_SECS`): ClockBehindFeed when the
/// feed is more than `min_delay` ahead of the clock, MathOverflow on
/// overflow.
pub fn order_times(m: &Market, t_c: i64, p_c: i64) -> Result<(i64, i64)> {
    let t_star = match target_time(t_c, p_c, m.min_delay(), ORDER_LEAD_SECS) {
        Ok(t) => t,
        Err(TargetRejection::ClockBehindFeed) => return err!(PerpsError::ClockBehindFeed),
        Err(TargetRejection::Overflow) => return err!(PerpsError::MathOverflow),
    };
    let exec_deadline = m.order_exec_deadline(t_star).ok_or(PerpsError::MathOverflow)?;
    Ok((t_star, exec_deadline))
}

/// The price bound within `ORDER_BAND_BPS` of the pinned price `mark`: a
/// buy's at least `mark·(1 − band)`, a sell's at most `mark·(1 + band)`.
pub fn within_band(buy: bool, acceptable_price: u64, mark: u64) -> bool {
    let a = acceptable_price as u128 * 10_000;
    if buy {
        a >= mark as u128 * (10_000 - ORDER_BAND_BPS) as u128
    } else {
        a <= mark as u128 * (10_000 + ORDER_BAND_BPS) as u128
    }
}

/// The notional bound at least `1 − ORDER_BAND_BPS` of the notional of
/// `size` at the pinned price `mark`, so `max_collateral` covers about the
/// margin of the whole size it reserves.
pub fn bound_covers_size(bound: u64, size: u64, mark: u64) -> bool {
    let at_mark = size as u128 * mark as u128 / 1_000_000;
    bound as u128 >= at_mark * (10_000 - ORDER_BAND_BPS) as u128 / 10_000
}

/// Cap option A (D57 (1)): `open_caps` with every cap on, valued at the
/// pinned price `mark` and the clock `now`, against the worst case for this
/// order's direction: every pending order on its side fills and none on the
/// other (`reserved_net`), and the account's house notional counts its
/// pending orders' bounds (`house_with_pending`). The weekend cap's premium
/// shortfall is taken at `exec = mark`, with no premium paid, the larger
/// shortfall. The freezes (AdlPending, DrawdownFreeze) bind when that worst
/// case raises |net|. On success, returns the drawdown peak as touch_peak
/// at `now` with this valuation would leave it, the order's snapshot.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn commit_caps(
    m: &Market,
    pool: &LpPool,
    user: &UserAccount,
    side: Side,
    size: u64,
    bound: u64,
    mark: u64,
    now: i64,
) -> Result<core::result::Result<Peak, OpenMiss>> {
    let v = pool_view(pool, m, mark, now, pool.params.redeem_loss_haircut_bps)?;
    let peak = Peak::of(pool).touched(v.nps, now);
    let drawdown = pool_math::drawdown_bps(v.nps, peak.nps);
    let house = user.house_with_pending().ok_or(PerpsError::MathOverflow)?;
    Ok(open_caps(m, pool, &pool.params, &v, side, size, mark, mark, house, bound, drawdown, true)?.map(|()| peak))
}

pub fn handler(ctx: Context<CommitOrder>, params: CommitOrderParams) -> Result<()> {
    let (order_bump, position_bump) = (ctx.bumps.order, ctx.bumps.position);
    let a = ctx.accounts;
    let t_c = Clock::get()?.unix_timestamp;

    // p_c, and the price the caps are checked at; no age check (D57 (11))
    let (p_c, mark) = read_pinned_anchor(&a.pyth_price_feed, &a.market)?;
    // The pool-params rule before anything reads the params: a due proposal
    // is applied, one due before the deadline refuses the commit. Without
    // it, apply_pool_params in an executor's transaction would choose the
    // fee split and the reported NAV haircut this fill uses; the fill's own
    // terms are snapshotted besides (D57 (13))
    let (_, exec_deadline) = order_times(&a.market, t_c, p_c)?;
    params_for_order(&mut a.lp_pool, &a.market, t_c, exec_deadline)?;
    // Nor can a feed rotation (`Market::oracle_for_order`). The bad debt
    // already due is written off before the freeze reads it, as the
    // execution will (`write_off_due`)
    a.market.oracle_for_order(exec_deadline)?;
    write_off_due(&a.market, &mut a.lp_pool, t_c);
    let c = open_commit_check(&a.market, &a.lp_pool, &a.user_account, &params, p_c, mark, t_c)?;

    // Effects: the reserve, the cap reservations, the nonce
    reserve(&mut a.user_account, c.reserved)?;
    reserve_open(&mut a.market, &mut a.user_account, c.side, params.size, c.bound)?;
    a.user_account.order_nonce = params.nonce;

    let owner = a.owner.key();
    let market_key = a.market.key();
    let position_key = a.position.key();
    let keeper_fee = a.market.keeper_fee;
    **a.order = PendingOrder {
        owner,
        market: market_key,
        kind: OrderKind::Open,
        side: c.side,
        bump: order_bump,
        leverage: params.leverage,
        nonce: params.nonce,
        size: params.size,
        position: position_key,
        acceptable_price: params.acceptable_price,
        max_collateral: params.max_collateral,
        reserved: c.reserved,
        keeper_fee,
        feed_id: a.market.pyth_feed_id,
        oracle_program: a.market.oracle_program,
        anchor_publish_time: p_c,
        committed_at: t_c,
        target_time: c.target_time,
        exec_deadline: c.exec_deadline,
        referrer: Pubkey::default(),
        referral_discount_bps: 0,
        referral_reward_bps: 0,
        open_fee_bps: a.lp_pool.params.open_fee_bps,
        min_shares_out: 0,
        skew_scale: a.lp_pool.params.skew_scale,
        max_impact_bps: a.lp_pool.params.max_impact_bps,
        dd_freeze_bps: a.lp_pool.params.dd_freeze_bps,
        nps_peak: c.peak.nps,
        nps_peak_at: c.peak.at,
    };
    a.position.init_opening(owner, market_key, c.side, params.leverage, position_bump);

    emit_event!(OrderCommitted {
        order: a.order.key(),
        owner,
        market: market_key,
        position: position_key,
        nonce: params.nonce,
        kind: OrderKind::Open as u8,
        side: side_u8(c.side),
        size: params.size,
        leverage: params.leverage,
        acceptable_price: params.acceptable_price,
        max_collateral: params.max_collateral,
        min_shares_out: 0,
        reserved: c.reserved,
        keeper_fee,
        anchor_publish_time: p_c,
        committed_at: t_c,
        target_time: c.target_time,
        exec_deadline: c.exec_deadline,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const C6: u64 = 1_000_000;

    /// The band's edges (ORDER_BAND_BPS, 10%) at a pinned $75: a long's
    /// bound down to $67.50, a short's up to $82.50, and a notional bound of
    /// 90% of `size·mark`.
    #[test]
    fn the_band_edges() {
        let mark = 75 * C6;
        assert!(within_band(true, 67_500_000, mark));
        assert!(!within_band(true, 67_499_999, mark));
        assert!(within_band(true, 1_000 * C6, mark));
        assert!(within_band(false, 82_500_000, mark));
        assert!(!within_band(false, 82_500_001, mark));
        assert!(within_band(false, 1, mark));
        // 100 contracts: $7,500 at the mark, so at least $6,750 of bound
        assert!(bound_covers_size(6_750 * C6, 100 * C6, mark));
        assert!(!bound_covers_size(6_750 * C6 - 1, 100 * C6, mark));
        // Extreme inputs do not overflow
        assert!(!bound_covers_size(u64::MAX, u64::MAX, u64::MAX));
        assert!(bound_covers_size(u64::MAX, C6, u64::MAX));
        assert!(within_band(true, u64::MAX, u64::MAX) && within_band(false, u64::MAX, u64::MAX));
    }
}
