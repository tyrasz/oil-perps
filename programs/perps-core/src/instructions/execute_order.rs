//! execute_order: the second step of a delayed order (docs/lp-pool.md D57).
//! Anyone may execute, strictly before the order's `exec_deadline` and at
//! or after its target time t*, with the one Pyth update whose window holds
//! t* (`prev_publish_time < t* ≤ publish_time ≤ t* + publish_window`).
//!
//! Execution is total. Past the deadline, readiness and update checks, the
//! only refusals left (each of them the executor's to fix, none the
//! owner's or the market's), every outcome resolves the order and closes
//! it: filled, not filled, or cancelled. Nothing the owner controls can make
//! it revert. The order's reserve settles inside the program, into the
//! owner's free balance; no token account is touched.
//!
//! The keeper fee (D57 (5)) goes to `keeper_fee_account`, the executor's
//! UserAccount in this market, on a fill and on a miss the trader caused
//! (an open's price bound, collateral bound or dust; a close's price
//! bound). With no such account, or when the owner executes their own
//! order, nothing is charged.
//!
//! Opens and closes execute here. LP orders name an LpPosition, not a
//! Position, and execute through execute_lp_order (instructions/lp_orders.rs);
//! here they are refused (InvalidOrderParams).
//!
//! A close credits its payout to the owner's free balance, less the keeper
//! fee, which comes out of the payout first and then out of the reserve its
//! commit made; a referral reward goes to the referrer's UserAccount in this
//! market (`referrer_user`), or into the fee split when it has none (D57
//! (9)). Once the deadline, readiness, update and referrer-account checks
//! pass, nothing the owner, the referrer or the market's state does can
//! make a close revert.

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::events::{OrderCancelled, OrderExecuted, OrderNotFilled, PositionClosed, PositionOpened, ReferralRewarded};
use crate::instructions::adl::write_off_due;
use crate::instructions::cancel_expired::{cancel_close, cancel_open, order_cancelled};
use crate::instructions::house_open::{
    acceptable_ok, house_open_apply, house_open_check, open_gates, CollateralLimit, DebitFrom, HouseQuote, OpenMiss, OpenRequest,
};
use crate::instructions::lp_pool::credit_free;
use crate::instructions::settle_close::{
    close_apply, close_exec_price_from, close_gates, close_plan_with, CloseCaps, CloseMiss, ClosePlan,
};
use crate::instructions::update_funding::crank_funding;
use crate::oracle::{price_rejection_code, read_order_update, OrderPrice};
use crate::pool_math;
use crate::session;
use crate::state::{
    credit_keeper, release, release_close, release_open, side_u8, touch_peak, ExecutionSource, LpPool, Market, OrderKind,
    PendingOrder, PoolView, Position, Side, UserAccount,
};

/// Ten keys, so the keeper's post_update, this and the two closing
/// instructions fit one 1,232-byte transaction (orders/close.rs measures
/// it with every account set).
#[derive(Accounts)]
pub struct ExecuteOrder<'info> {
    pub executor: Signer<'info>,

    /// CHECK: the order's owner, who gets the rent of the order and of an
    /// unfilled open's Position back; address-checked
    #[account(mut, address = order.owner)]
    pub owner: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"user", order.owner.as_ref(), market.key().as_ref()],
        bump = user_account.bump
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // No pause constraint: a pause cancels an open here (D57)
    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    /// The order's Position, by address only: an open's is `Opening`, a
    /// close's any position of the owner, in whatever state it is now
    #[account(mut, address = order.position)]
    pub position: Box<Account<'info, Position>>,

    #[account(
        mut,
        seeds = [PendingOrder::SEED, order.owner.as_ref(), market.key().as_ref(), &order.nonce.to_le_bytes()],
        bump = order.bump,
        close = owner
    )]
    pub order: Box<Account<'info, PendingOrder>>,

    /// CHECK: the qualifying update, checked by read_order_update against
    /// the order's feed id and oracle program; not read on a price-free
    /// cancellation
    pub price_update: UncheckedAccount<'info>,

    /// The executor's UserAccount in this market, credited the keeper fee.
    /// Optional: an owner executing their own order passes none (their
    /// UserAccount is already `user_account`, and Anchor refuses a second
    /// mutable copy with 2040).
    #[account(
        mut,
        seeds = [b"user", executor.key().as_ref(), market.key().as_ref()],
        bump = keeper_fee_account.bump
    )]
    pub keeper_fee_account: Option<Box<Account<'info, UserAccount>>>,

    /// CHECK: a close order with a referral (D57 (9)): the referrer's
    /// UserAccount in this market, `[b"user", order.referrer, market]`,
    /// required and address-checked (ReferralAccountsRequired), so the
    /// executor can neither drop the reward nor send it elsewhere. It may be
    /// uninitialized: the reward then goes into the fee split. Unchecked so
    /// that it can be; written as a UserAccount only when the program owns
    /// it, and through `keeper_fee_account` when the referrer executes and
    /// passes the same account there (Anchor's 2040 check skips unchecked
    /// accounts). Opens and closes without a referral ignore it.
    #[account(mut)]
    pub referrer_user: Option<UncheckedAccount<'info>>,
}

pub fn handler(ctx: Context<ExecuteOrder>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = ctx.accounts;
    // 1. Disjoint from cancel_expired's `now >= exec_deadline`
    require!(a.order.executable(now), PerpsError::PastExecDeadline);
    require!(now >= a.order.target_time, PerpsError::OrderNotReady);
    match a.order.kind {
        OrderKind::Open => execute_open(a, now),
        OrderKind::Close => execute_close(a, now),
        // LP orders go through execute_lp_order (D57 (8))
        OrderKind::LpDeposit | OrderKind::LpWithdraw => err!(PerpsError::InvalidOrderParams),
    }
}

/// An open the check accepted: the quote, the valuation it was checked on
/// and the fill base the execution price came from.
struct OpenFill {
    q: HouseQuote,
    v: PoolView,
    fill_base: u64,
}

/// An open: a price-free cancellation, else the qualifying update, then a
/// fill or a miss.
#[inline(never)]
fn execute_open<'info>(a: &mut ExecuteOrder<'info>, now: i64) -> Result<()> {
    // 2. Price-free: settled, or paused at or after the commit (even if
    // unpaused since, so the outcome never depends on when an executor
    // acts around an unpause). Whole reserve back, no fee
    let cause = if a.market.is_settled() {
        Some(OrderCancelled::CAUSE_SETTLED)
    } else if a.market.pause_cancels(a.order.committed_at) {
        Some(OrderCancelled::CAUSE_PAUSED)
    } else {
        None
    };
    if let Some(cause) = cause {
        let owner = a.owner.to_account_info();
        let refund = cancel_open(&mut a.market, &mut a.user_account, &a.order, &a.position, &owner)?;
        emit_event!(order_cancelled(a.order.key(), &a.order, a.executor.key(), cause, refund));
        return Ok(());
    }

    // 3. The order's one update, under its snapshot of the feed and of its
    // publish window. A wrong update reverts: the executor's mistake
    let t_star = a.order.target_time;
    let window = a.order.publish_deadline() - t_star;
    let px = read_order_update(&a.price_update, &a.market, &a.order.feed_id, &a.order.oracle_program, t_star, window)?;

    // 4. From here the order resolves whatever happens: the bad debt due
    // at the clock is written off (`write_off_due`), then the cap
    // reservations go. On a fill house_open_apply then adds the real OI and
    // house notional, which the reservations bounded
    write_off_due(&a.market, &mut a.lp_pool, now);
    let bound = a.order.open_bound().ok_or(PerpsError::BucketUnderflow)?;
    release_open(&mut a.market, &mut a.user_account, a.order.side, a.order.size, bound)?;
    match decide_open(&mut a.market, &a.lp_pool, &a.user_account, &a.order, &px)? {
        Ok(fill) => fill_open(a, now, &px, &fill),
        Err((miss, exec)) => miss_open(a, &px, miss, exec),
    }
}

/// Whether the open fills at `px`, at its target time t*, in order:
///
/// - an update `validate_price` refused (confidence, floor): OracleRejected;
/// - the gates at t* (leverage within `max_leverage`, in session) and the
///   session throughout `[t*, publish_time]`, so an update published after
///   a break never fills: SessionClosed;
/// - the fill base, the price moved against the trader by its confidence on
///   markets with `conf_adverse_fill` (D57 (6)), else the price;
/// - then, after funding is cranked to t* at the price (D40), the house
///   check with only the freezes as caps, under the terms the commit
///   snapshotted (D57 (13)): its skew pricing and freeze line
///   (`fill_params`), and its drawdown peak, touched at t* with the t*
///   valuation. A peak touched after t* at a later price
///   (settle_position_pnl is permissionless) changes nothing, and no params
///   proposal can be applied while the order is live (`params_for_order`).
///
/// Why the other caps cannot fail here (cap option A, D57 (1)): commit
/// checked them on the worst case of every pending order on the same side
/// filling and reserved this order's share, and every instruction that
/// raises exposure counts the reservations.
/// - Gross OI: commit required `OI + pending + size ≤ max_open_interest`;
///   venue_fill, open_position and later commits count the pending OI
///   (`can_increase_*_oi`), other orders' fills move their own reservation
///   into OI, and closes only lower it. Only an admin lowering the cap
///   could still bind, and the reservation outlives that, as an applied
///   pool-params change does.
/// - Per account: commit required `house + pending + bound` within the cap,
///   and a fill's notional is at most its bound (`open_notional_bound`).
///   open_position and later commits count the pending bounds too
///   (`house_with_pending`).
/// - Net and weekend: checked at commit against the worst case, and
///   open_position and later open commits, and every close that raises the
///   real |net|, check themselves against the same worst case (`open_caps`
///   with the exposure caps on, `reserved_close_caps`), so none of them
///   takes the headroom this order holds. A close that does not raise the
///   real |net| is never refused, so an exit never waits on pending
///   orders; closes on this order's side can then let it fill past the caps
///   by at most the size they took from the net while it was pending. That,
///   and what moves the caps since (the price, capNAV, forced closes), is
///   the drift from commit to t* that option A accepts. Venue fills raise
///   both sides' OI equally and leave the pool's net as it is.
///
/// The freezes stay (AdlPending, DrawdownFreeze, no fee): an ADL episode
/// that starts after the commit, or a drawdown the t* price opens against
/// the commit's peak, still stops a net-raising open. Bad debt whose
/// write-off is due at the clock is written off before this
/// (`write_off_due`), so the AdlPending freeze never depends on whether
/// the executor sent write_off_bad_debt (permissionless) first. The miss
/// carries the would-be execution price, 0 if not reached. The outer error
/// is arithmetic or an invariant only.
#[inline(never)]
fn decide_open(
    m: &mut Market,
    pool: &LpPool,
    user: &UserAccount,
    o: &PendingOrder,
    px: &OrderPrice,
) -> Result<core::result::Result<OpenFill, (OpenMiss, u64)>> {
    let t_star = o.target_time;
    if px.rejection.is_some() {
        return Ok(Err((OpenMiss::OracleRejected, 0)));
    }
    if let Err(x) = open_gates(m, o.leverage, t_star) {
        return Ok(Err((x, 0)));
    }
    if !session::open_throughout(m.session_schedule, t_star, px.publish_time) {
        return Ok(Err((OpenMiss::SessionClosed, 0)));
    }
    let fill_base = if m.conf_adverse_fill { px.adverse(o.side == Side::Long) } else { Some(px.mid) };
    let Some(fill_base) = fill_base else {
        return Ok(Err((OpenMiss::OracleRejected, 0)));
    };

    // 5. Funding due up to t* before the position takes its basis
    crank_funding(m, px.mid, t_star);

    // 6. The margin in force at t* or at the deadline, whichever is higher
    // (the pre-close window), as commit checked the leverage; the pool terms
    // as commit snapshotted them
    let margin_time = if m.margin_ratios(o.exec_deadline).0 > m.margin_ratios(t_star).0 { o.exec_deadline } else { t_star };
    let p = o.fill_params(&pool.params);
    let req = OpenRequest {
        side: o.side,
        size: o.size,
        leverage: o.leverage,
        acceptable_price: o.acceptable_price,
        limit: CollateralLimit::MaxMargin {
            margin: o.max_collateral,
            fee: o.open_fee_reserved().ok_or(PerpsError::BucketUnderflow)?,
        },
        open_fee_bps: o.open_fee_bps,
        exposure_caps: false,
    };
    Ok(match house_open_check(m, pool, &p, user.house_entry_notional, &req, px.mid, fill_base, t_star, margin_time, o.peak())? {
        Ok((q, v)) => Ok(OpenFill { q, v, fill_base }),
        Err(miss) => {
            let delta = match o.side {
                Side::Long => o.size as i128,
                Side::Short => -(o.size as i128),
            };
            let skew = m.long_open_interest as i128 - m.short_open_interest as i128;
            let exec = pool_math::skew_price_raw(fill_base, skew, delta, p.skew_scale, p.max_impact_bps)
                .and_then(|e| u64::try_from(e).ok())
                .unwrap_or(0);
            Err((miss, exec))
        }
    })
}

/// The keeper fee this execution pays, `fee`, credited to the executor's
/// UserAccount; 0 with no such account or when the executor is the owner,
/// and then the reserve keeps it.
fn pay_keeper(keeper: &mut Option<Box<Account<'_, UserAccount>>>, executor: &Pubkey, owner: &Pubkey, fee: u64) -> Result<u64> {
    match keeper {
        Some(k) if executor != owner => {
            credit_keeper(k, fee)?;
            Ok(fee)
        }
        _ => Ok(0),
    }
}

/// A fill: the pool's own drawdown peak touched at the clock with the t*
/// valuation (bookkeeping, as open_position touches it; the order's check
/// used its snapshot), the house open paid from the reserve, the keeper
/// fee, the unused reserve back, and the Position opened at t* with the
/// update's publish time as its last fill (D57 (2)).
#[inline(never)]
fn fill_open<'info>(a: &mut ExecuteOrder<'info>, now: i64, px: &OrderPrice, f: &OpenFill) -> Result<()> {
    let (side, size, leverage, t_star) = (a.order.side, a.order.size, a.order.leverage, a.order.target_time);
    touch_peak(&mut a.lp_pool, &f.v, now);
    house_open_apply(&mut a.market, &mut a.lp_pool, &mut a.user_account, side, size, &f.q, DebitFrom::Reserve)?;
    let left = a.order.reserved.checked_sub(f.q.margin).and_then(|x| x.checked_sub(f.q.fee)).ok_or(PerpsError::BucketUnderflow)?;
    // `left` holds the keeper fee: margin ≤ max_collateral, fee ≤ its reserve
    let want = a.order.keeper_fee.min(left);
    let keeper_fee = pay_keeper(&mut a.keeper_fee_account, &a.executor.key(), &a.order.owner, want)?;
    release(&mut a.user_account, left, keeper_fee)?;

    let (owner, market_key, bump) = (a.order.owner, a.market.key(), a.position.bump);
    let funding = a.market.cumulative_funding;
    a.position.init_open(
        owner, market_key, side, size, f.q.margin, f.q.exec, leverage, funding, t_star, px.publish_time, ExecutionSource::OrderBook, bump,
    );

    // market.total_positions counts house fills (a statistic; D57 (12))
    let market = &mut a.market;
    market.total_positions = market.total_positions.checked_add(1).ok_or(PerpsError::MathOverflow)?;
    market.total_trades = market.total_trades.checked_add(1).ok_or(PerpsError::MathOverflow)?;
    let user = &mut a.user_account;
    user.total_positions = user.total_positions.checked_add(1).ok_or(PerpsError::MathOverflow)?;
    user.total_trades = user.total_trades.checked_add(1).ok_or(PerpsError::MathOverflow)?;

    // open_position's line, byte for byte (D9)
    msg!(
        "Position opened: {} {} @ {} with {}x leverage",
        if side == Side::Long { "LONG" } else { "SHORT" },
        size,
        f.q.exec,
        leverage / 1000
    );
    let net_after = a.market.long_open_interest as i128 - a.market.short_open_interest as i128;
    let position = a.position.key();
    emit_event!(PositionOpened {
        position,
        owner,
        side: side_u8(side),
        size,
        oracle: px.mid,
        exec_price: f.q.exec,
        collateral: f.q.margin,
        open_fee: f.q.fee,
        net_after,
        nav_redeem: f.v.nav_redeem,
    });
    emit_event!(OrderExecuted {
        order: a.order.key(),
        owner,
        market: market_key,
        position,
        nonce: a.order.nonce,
        kind: OrderKind::Open as u8,
        executor: a.executor.key(),
        target_time: t_star,
        publish_time: px.publish_time,
        prev_publish_time: px.prev_publish_time,
        oracle_price: px.mid,
        conf: conf_6dp(px.conf, px.expo),
        fill_price: f.fill_base,
        exec_price: f.q.exec,
        keeper_fee,
        refund: left - keeper_fee,
    });
    Ok(())
}

/// A miss: the reserve back to the owner less the keeper fee when the
/// trader caused it, and the `Opening` Position closed to the owner.
#[inline(never)]
fn miss_open<'info>(a: &mut ExecuteOrder<'info>, px: &OrderPrice, miss: OpenMiss, exec: u64) -> Result<()> {
    let reserved = a.order.reserved;
    let want = if miss.charges_keeper_fee() { a.order.keeper_fee.min(reserved) } else { 0 };
    let keeper_fee = pay_keeper(&mut a.keeper_fee_account, &a.executor.key(), &a.order.owner, want)?;
    release(&mut a.user_account, reserved, keeper_fee)?;
    a.position.close(a.owner.to_account_info())?;
    // The order's own collateral bound reports MaxCollateralExceeded, a
    // refused update validate_price's own error
    let reason = match (miss, px.rejection) {
        (OpenMiss::CollateralBound, _) => CollateralLimit::MaxMargin { margin: a.order.max_collateral, fee: 0 }.miss_error(),
        (OpenMiss::OracleRejected, Some(r)) => price_rejection_code(r),
        (x, _) => x.to_error(),
    };
    emit_event!(OrderNotFilled {
        order: a.order.key(),
        owner: a.order.owner,
        market: a.order.market,
        position: a.order.position,
        nonce: a.order.nonce,
        kind: OrderKind::Open as u8,
        executor: a.executor.key(),
        reason: reason.into(),
        trader_caused: miss.charges_keeper_fee(),
        target_time: a.order.target_time,
        publish_time: px.publish_time,
        oracle_price: px.mid,
        exec_price: exec,
        keeper_fee,
        refund: reserved - keeper_fee,
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Closes
// ---------------------------------------------------------------------------

/// Where a close's referral reward goes (D57 (9)).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RewardTo {
    /// The order has no referral.
    Nobody,
    /// The referrer's UserAccount in this market (`referrer_user`).
    Referrer,
    /// The fee split (`distribute_fee`): the referrer has no UserAccount
    /// in this market.
    FeeSplit,
}

/// A close the plan accepted: the plan, and the prices it was decided at.
struct CloseFill {
    plan: ClosePlan,
    mark: u64,
    exec: u64,
    fill_base: u64,
}

/// A close: a price-free resolution, else the qualifying update and the
/// referrer's account, then a fill or a miss.
#[inline(never)]
fn execute_close<'info>(a: &mut ExecuteOrder<'info>, now: i64) -> Result<()> {
    // 2. Price-free, whole reserve back, no fee: a settled market (its
    // positions close at the settlement price, close_settled_position), or
    // a position this order no longer closes (liquidated or ADL'd in full,
    // or closed: each clears the nonce, D57 (11))
    let cause = if a.market.is_settled() {
        Some(OrderCancelled::CAUSE_SETTLED)
    } else if !a.order.still_closes(&a.position) {
        Some(OrderCancelled::CAUSE_POSITION_GONE)
    } else {
        None
    };
    if let Some(cause) = cause {
        let refund = cancel_close(&mut a.market, &mut a.user_account, &a.order, &mut a.position)?;
        emit_event!(order_cancelled(a.order.key(), &a.order, a.executor.key(), cause, refund));
        return Ok(());
    }

    // 3. The order's one update, as for an open, and the referrer's account:
    // both the executor's to get right
    let t_star = a.order.target_time;
    let window = a.order.publish_deadline() - t_star;
    let px = read_order_update(&a.price_update, &a.market, &a.order.feed_id, &a.order.oracle_program, t_star, window)?;
    let to = reward_to(a)?;

    // 4. From here the order resolves whatever happens: the bad debt due
    // at the clock is written off, so the bad-debt haircut never depends on
    // whether the executor sent write_off_bad_debt first; the net
    // reservation goes, and the position is no longer close-pending
    write_off_due(&a.market, &mut a.lp_pool, now);
    release_close(&mut a.market, a.order.side, a.order.size)?;
    a.position.close_order_nonce = 0;
    match decide_close(&mut a.market, &a.lp_pool, &a.position, &a.order, &px)? {
        Ok(fill) => fill_close(a, now, &px, &fill, to),
        Err((miss, exec)) => miss_close(a, &px, miss, exec),
    }
}

/// Where this close's referral reward goes, once `referrer_user` is checked
/// against the order's snapshot: missing, or not `[b"user", order.referrer,
/// market]`, is ReferralAccountsRequired, the executor's to fix. The
/// referrer's state (an initialized UserAccount or none) decides only where
/// the reward goes, never whether the close executes.
#[inline(never)]
fn reward_to(a: &ExecuteOrder) -> Result<RewardTo> {
    if a.order.referrer == Pubkey::default() {
        return Ok(RewardTo::Nobody);
    }
    let Some(acc) = a.referrer_user.as_ref() else {
        return err!(PerpsError::ReferralAccountsRequired);
    };
    let market = a.market.key();
    let (want, _) = Pubkey::find_program_address(&[b"user", a.order.referrer.as_ref(), market.as_ref()], &crate::ID);
    require_keys_eq!(acc.key(), want, PerpsError::ReferralAccountsRequired);
    // Only initialize_user creates a program-owned account at this address
    let initialized = acc.owner == &crate::ID && UserAccount::try_deserialize(&mut &acc.try_borrow_data()?[..]).is_ok();
    Ok(if initialized { RewardTo::Referrer } else { RewardTo::FeeSplit })
}

/// Whether the close fills at `px`, at its target time t*, in order:
///
/// - an update `validate_price` refused (confidence, floor): OracleRejected;
/// - the session at t* and throughout `[t*, publish_time]`, so an update
///   published after a break never fills: SessionClosed;
/// - the fill base (the price moved against the trader by its confidence on
///   markets with `conf_adverse_fill`, D57 (6)), the skew execution price of
///   the closing trade against the current skew (OracleRejected if not
///   positive), then the price bound: PriceBound, the trader's miss;
/// - then, after funding is cranked to t* at the price (D40), the plan at
///   t* with the commit's referral snapshot: the profit-close quiet time at
///   t* (ProfitCloseQuiet) and the pool's cash for a winner (PoolCash).
///
/// Why the net and weekend caps are not checked here (cap option A, D57
/// (1)): commit checked them at the pinned price on the worst case of every
/// pending order trading the same way filling, and reserved this close in
/// `pending_sell_size` (a long's close) or `pending_buy_size` (a short's).
/// Every instruction that can raise |net| by choice counts that reservation:
/// open_position, every later open commit and every close that raises the
/// real |net| judge themselves on the same worst case (`reserved_net`,
/// `reserved_close_caps`), other orders' fills only move their own
/// reservations into the net, and venue fills raise both sides' OI equally,
/// leaving the net as it is. What still moves them between commit and t* is
/// the price and B, forced closes (liquidation, ADL) and closes that cut
/// the real |net| (never refused), the drift option A accepts; a partial
/// liquidation only shrinks what this order closes. Re-checking them here
/// would let whoever moves B after seeing the t* price (settle_position_pnl
/// and LP flows are permissionless or the owner's) turn the close into a
/// free miss. A close has no freeze to re-check: close_position has none.
///
/// The position's PnL basis cannot move while the close is pending:
/// settle_position_pnl, which re-bases the entry at its own price, and a
/// deficit-mode ADL, which closes at a later price, both refuse a
/// close-pending position (ClosePending); a partial liquidation keeps the
/// entry and funding basis. Otherwise whoever ran them after seeing the t*
/// price could turn a losing close into a quiet-time miss, or haircut a
/// loss it already realized.
///
/// The miss carries the would-be execution price, 0 if not reached. The
/// outer error is arithmetic or an invariant only.
#[inline(never)]
fn decide_close(
    m: &mut Market,
    pool: &LpPool,
    p: &Position,
    o: &PendingOrder,
    px: &OrderPrice,
) -> Result<core::result::Result<CloseFill, (CloseMiss, u64)>> {
    let t_star = o.target_time;
    if px.rejection.is_some() {
        return Ok(Err((CloseMiss::OracleRejected, 0)));
    }
    if let Err(x) = close_gates(m, t_star) {
        return Ok(Err((x, 0)));
    }
    if !session::open_throughout(m.session_schedule, t_star, px.publish_time) {
        return Ok(Err((CloseMiss::SessionClosed, 0)));
    }
    // Closing a short buys, closing a long sells
    let buy = p.side == Side::Short;
    let fill_base = if m.conf_adverse_fill { px.adverse(buy) } else { Some(px.mid) };
    let Some(fill_base) = fill_base else {
        return Ok(Err((CloseMiss::OracleRejected, 0)));
    };
    let (mark, exec) = match close_exec_price_from(m, pool, p, px.mid, fill_base, 0)? {
        Ok(x) => x,
        Err(x) => return Ok(Err((x, 0))),
    };
    if !acceptable_ok(buy, exec, o.acceptable_price) {
        return Ok(Err((CloseMiss::PriceBound, exec)));
    }

    // 5. Funding due up to t* before the close realizes it
    crank_funding(m, px.mid, t_star);
    let referral = (o.referrer != Pubkey::default()).then_some((o.referral_discount_bps, o.referral_reward_bps));
    Ok(match close_plan_with(m, pool, p, mark, exec, t_star, referral, CloseCaps::Off)? {
        Ok(plan) => Ok(CloseFill { plan, mark, exec, fill_base }),
        Err(miss) => Err((miss, exec)),
    })
}

/// A fill: close_apply at the clock with the plan decided at t*, the payout
/// credited to the owner's free balance less the keeper fee, which comes
/// out of the payout first and then out of the reserve (D57 (5)), the rest
/// of the reserve back, and the referral reward to the referrer's
/// UserAccount, or into the fee split when it has none (D57 (9)); the
/// owner's discount is the same either way. Every move stays inside the
/// buckets: no token account is touched. Its errors are invariant
/// violations only.
#[inline(never)]
fn fill_close<'info>(a: &mut ExecuteOrder<'info>, now: i64, px: &OrderPrice, f: &CloseFill, to: RewardTo) -> Result<()> {
    let position_key = a.position.key();
    let volume = a.position.notional_value();
    let reward = f.plan.outcome.referral_paid;
    let mut plan = f.plan;
    if to == RewardTo::FeeSplit {
        // The whole fee collected goes into the split
        plan.outcome.referral_paid = 0;
    }
    let o = close_apply(&mut a.market, &mut a.lp_pool, &mut a.position, &mut a.user_account, position_key, &plan, now)?;

    // The keeper fee, out of the payout first, then out of the reserve. The
    // payout and the referral reward enter the free bucket here
    let (owner, executor) = (a.order.owner, a.executor.key());
    let want = match &a.keeper_fee_account {
        Some(_) if executor != owner => a.order.keeper_fee,
        _ => 0,
    };
    let from_payout = want.min(o.payout);
    let from_reserve = (want - from_payout).min(a.order.reserved);
    credit_free(&mut a.user_account, &mut a.lp_pool, o.payout - from_payout)?;
    release(&mut a.user_account, a.order.reserved, from_reserve)?;
    if let (Some(k), true) = (a.keeper_fee_account.as_mut(), want > 0) {
        credit_free(k, &mut a.lp_pool, from_payout)?;
        credit_keeper(k, from_reserve)?;
    }
    let keeper_fee = from_payout + from_reserve;
    if to == RewardTo::Referrer {
        credit_referrer(a, reward)?;
    }

    // close_position's line, byte for byte (D9); Settlement is the payout
    // before the keeper fee
    msg!("Position closed: PnL={}, Funding={}, Fee={}, Settlement={}", o.pnl, o.funding, o.fee, o.payout);
    emit_event!(PositionClosed {
        position: position_key,
        owner,
        mark: f.mark,
        exec_price: f.exec,
        pnl: o.pnl,
        funding: o.funding,
        solvency_hc: o.solvency_hc,
        bad_debt_hc: o.bad_debt_hc,
        fee: o.fee,
        referral_paid: o.referral_paid,
        payout: o.payout,
        deficit: o.deficit,
        settled_close: false,
    });
    if to != RewardTo::Nobody {
        emit_event!(ReferralRewarded {
            order: a.order.key(),
            position: position_key,
            owner,
            referrer: a.order.referrer,
            volume,
            fee: o.fee_charged,
            reward,
            credited: to == RewardTo::Referrer,
        });
    }
    emit_event!(OrderExecuted {
        order: a.order.key(),
        owner,
        market: a.market.key(),
        position: position_key,
        nonce: a.order.nonce,
        kind: OrderKind::Close as u8,
        executor,
        target_time: a.order.target_time,
        publish_time: px.publish_time,
        prev_publish_time: px.prev_publish_time,
        oracle_price: px.mid,
        conf: conf_6dp(px.conf, px.expo),
        fill_price: f.fill_base,
        exec_price: f.exec,
        keeper_fee,
        refund: a.order.reserved - from_reserve,
    });
    Ok(())
}

/// Credit a referral reward `x` to the referrer's UserAccount and to the
/// free bucket (close_apply left it out of the fee split). `reward_to`
/// checked the account; written through `keeper_fee_account` when that is
/// the same account, since Anchor writes the typed account back on exit and
/// would overwrite a direct write.
#[inline(never)]
fn credit_referrer(a: &mut ExecuteOrder, x: u64) -> Result<()> {
    let acc = a.referrer_user.as_ref().ok_or(PerpsError::ReferralAccountsRequired)?;
    if let Some(k) = a.keeper_fee_account.as_mut() {
        if k.key() == acc.key() {
            return credit_free(k, &mut a.lp_pool, x);
        }
    }
    let mut data = acc.try_borrow_mut_data()?;
    let mut user = UserAccount::try_deserialize(&mut &data[..])?;
    credit_free(&mut user, &mut a.lp_pool, x)?;
    let mut out: &mut [u8] = &mut data[..];
    user.try_serialize(&mut out)
}

/// A miss: the position stays open, no longer close-pending; the keeper fee
/// out of the reserve when the trader caused the miss (the price bound),
/// the rest of the reserve back.
#[inline(never)]
fn miss_close<'info>(a: &mut ExecuteOrder<'info>, px: &OrderPrice, miss: CloseMiss, exec: u64) -> Result<()> {
    let reserved = a.order.reserved;
    let want = if miss.charges_keeper_fee() { a.order.keeper_fee.min(reserved) } else { 0 };
    let keeper_fee = pay_keeper(&mut a.keeper_fee_account, &a.executor.key(), &a.order.owner, want)?;
    release(&mut a.user_account, reserved, keeper_fee)?;
    // A refused update reports validate_price's own error
    let reason = match (miss, px.rejection) {
        (CloseMiss::OracleRejected, Some(r)) => price_rejection_code(r),
        (x, _) => x.to_error(),
    };
    emit_event!(OrderNotFilled {
        order: a.order.key(),
        owner: a.order.owner,
        market: a.order.market,
        position: a.order.position,
        nonce: a.order.nonce,
        kind: OrderKind::Close as u8,
        executor: a.executor.key(),
        reason: reason.into(),
        trader_caused: miss.charges_keeper_fee(),
        target_time: a.order.target_time,
        publish_time: px.publish_time,
        oracle_price: px.mid,
        exec_price: exec,
        keeper_fee,
        refund: reserved - keeper_fee,
    });
    Ok(())
}

/// The update's confidence in the program's 6 decimals, rounded up;
/// saturating. execute_lp_order reports it the same way.
pub(crate) fn conf_6dp(conf: u64, expo: i32) -> u64 {
    let shift = crate::price::PRICE_DECIMALS.saturating_add(expo);
    let c = conf as u128;
    let v = if shift >= 0 {
        10u128.checked_pow(shift as u32).and_then(|s| c.checked_mul(s)).unwrap_or(u128::MAX)
    } else {
        match 10u128.checked_pow(shift.unsigned_abs()) {
            Some(d) => pool_math::ceil_u(c, d),
            None => (c > 0) as u128,
        }
    };
    u64::try_from(v).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_is_reported_in_six_decimals() {
        assert_eq!(conf_6dp(5_000_000, -8), 50_000);
        assert_eq!(conf_6dp(1, -8), 1);
        assert_eq!(conf_6dp(0, -8), 0);
        assert_eq!(conf_6dp(7, -6), 7);
        assert_eq!(conf_6dp(7, -5), 70);
        assert_eq!(conf_6dp(u64::MAX, 30), u64::MAX);
        assert_eq!(conf_6dp(3, -60), 1);
    }
}
