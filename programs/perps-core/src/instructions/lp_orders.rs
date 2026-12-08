//! LP orders (docs/lp-pool.md D57 (8)): the two-step LP deposit and the
//! two-step claim of a matured withdrawal request, through the LP's
//! UserAccount in the market.
//!
//! - commit_lp_deposit(nonce, amount, min_shares_out): the LP moves
//!   `amount + keeper_fee` of its free balance into `reserved_collateral`.
//!   The deposit mints shares at `NAV_mint` at the qualifying update of its
//!   target time t*, a price nobody knew at commit, as an open fills.
//! - commit_lp_withdraw(nonce): the LP claims its matured request. The delay
//!   and the claim window are judged at the commit, since D38 bounds when
//!   the LP may act, and that is now the commit; the payout,
//!   `min(redeem value at t*, requested_value)`, is credited to
//!   `collateral_balance`. The commit reserves `min(keeper_fee, free
//!   balance)`, as a close does (D57 (5)), and marks the request with
//!   `LpPosition.claim_nonce`. lp_cancel_withdrawal and lp_withdraw refuse a
//!   request a claim is pending on (WithdrawalClaimPending): the LP cannot
//!   see the price at t* and then take the request back, and the request
//!   the order claims cannot change under it.
//! - execute_lp_order: anyone, strictly before the order's `exec_deadline`
//!   and at or after t*, with the order's one qualifying update, as
//!   execute_order. Execution is total: past the deadline, readiness and
//!   update checks, every outcome resolves the order and closes it. A
//!   deposit that does not fill gets its whole reserve back; a claim that
//!   does not fill keeps its request, with `claim_nonce` cleared so it can
//!   be claimed again. The keeper fee is charged on fills only: no LP order
//!   misses through the LP's own bound alone, a `min_shares_out` miss
//!   included, since donations, sweeps and other fills move `NAV_mint` too
//!   (D57 (5)).
//! - cancel_expired_lp: anyone, at or after `exec_deadline`, or earlier for
//!   a deposit on a market paused since the commit or settled, and for a
//!   claim on a settled market (its LP exits through lp_withdraw at the
//!   settlement price). The whole reserve goes back, with no fee.
//!   cancel_expired takes only `Position` orders, so it refuses these.
//!
//! No refund or payout goes to a token account the LP could close, so
//! nothing the LP does after the commit can make execution revert (D57 (8)).
//!
//! Rule time and clock, as for opens: the gates, the funding crank and the
//! valuation (vesting included) are at t*; the pool's own drawdown peak is
//! touched at the clock on a fill. A claim's drawdown block is judged
//! against the peak its commit recorded (`PendingOrder::peak`, commit's own
//! touch at the pinned price) touched at t* with the t* valuation, so
//! neither the executor's timing nor a touch after t* at another price
//! moves it (D57 (13)).
//!
//! Pool params: execution reads the pool's params as they stand (W, Q, the
//! haircut and skew terms of the valuation, the drawdown block, the
//! hard-net and weekend lines). Both commits apply the pool-params rule
//! (`params_for_order`, D57) before they read any: a proposal already due
//! is applied by the commit, one due before the order's deadline refuses it
//! (PoolParamsChangePending), so no change can take effect while the order
//! is live and the executor cannot choose old or new params by sending
//! apply_pool_params first. propose_pool_params applies at once only while
//! `lp_shares == 0`, and no order can be live then: a deposit commit needs
//! LPs, a claim needs pending shares, every trade commit needs LPs or an
//! Open position, and the seed's `LP_DEAD_SHARES`, which no LpPosition
//! owns, keep `lp_shares > 0` for ever after the seed. A feed rotation due
//! before the deadline refuses the commit too (`Market::oracle_for_order`,
//! OracleChangePending).
//!
//! Pending bad debt: both commits write off what is already due
//! (`write_off_due`) and then refuse while any is left (PoolAdlPending).
//! Execution misses on pending bad debt (no fee), and a permissionless
//! instruction can clear it (write_off_bad_debt once it is a day old, a
//! deficit-mode ADL once the floor has decayed), so an order accepted while
//! debt is pending would let whoever executes it choose, after seeing the
//! t* price, between a fill and a miss: a claim that misses keeps its
//! request, which the LP could then take back. Execution writes off what is
//! due at its clock first as well, so bundling write_off_bad_debt changes
//! nothing. Debt booked after the commit is at most
//! `MAX_ORDER_LIFETIME_SECS` old before the deadline, too young for the
//! write-off and, in practice, for the decaying ADL floor; it misses the
//! order at t* with no fee, the execution-time freeze D57 (1) keeps.
//!
//! Residuals:
//! - lp_request_withdrawal is unchanged: it values the request at the
//!   pinned price, at most `MAX_PRICE_AGE_SECS` old, so the requester picks
//!   that price among the updates of the last minute. The price sets
//!   `requested_value`, which only caps the claim's payout (a claim pays
//!   the lower of it and the redeem value at t*), and the request touches
//!   the pool's drawdown peak, which later commits record. Bounded, and
//!   accepted (D57 residuals).
//! - Between t* and the execution the pool moves (other orders' fills,
//!   liquidations, sweeps, donations, funding cranks), so the execution
//!   order among pending orders moves small amounts of value (D57 (10)).
//! - `conf_adverse_fill` is not applied: whether the price above or below
//!   the confidence band is adverse to an LP depends on the sign of the
//!   pool's net, so LP orders fill at the update's price.
//! - The immediate lp_deposit and lp_withdraw keep working; milestone 15
//!   makes lp_deposit seed-only and lp_withdraw settled-only.

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::events::{LpDeposited, LpWithdrawn, OrderCancelled, OrderCommitted, OrderExecuted, OrderNotFilled};
use crate::instructions::adl::write_off_due;
use crate::instructions::cancel_expired::order_cancelled;
use crate::instructions::commit_order::order_times;
use crate::instructions::execute_order::conf_6dp;
use crate::instructions::lp_pool::{clear_request, credit_free, lp_deposit_gates, lp_exit_gates, LpGate};
use crate::instructions::update_funding::crank_funding;
use crate::oracle::{price_rejection_code, read_order_update, read_pinned_anchor, read_pinned_publish_time, OrderPrice};
use crate::pool_math;
use crate::session;
use crate::state::{
    credit_keeper, params_for_order, pool_view, release, reserve, touch_peak, LpPool, LpPosition, Market, OrderKind, Peak,
    PendingOrder, PoolView, Side, UserAccount,
};

// ---------------------------------------------------------------------------
// Shared rules
// ---------------------------------------------------------------------------

/// An LP flow's time gates (`lp_deposit_gates`, `lp_exit_gates`) as an
/// order meets them at t*: without the funding gate, since execution cranks
/// funding to t* itself (D40) before it values the pool. Funding is the
/// gates' last check, so the others keep their order.
fn without_funding(g: core::result::Result<(), LpGate>) -> core::result::Result<(), LpGate> {
    match g {
        Err(LpGate::FundingStale) => Ok(()),
        g => g,
    }
}

/// The gates at t* for an order filled by an update published at
/// `publish_time`: `gates` (session, then W and Q as the flow has them),
/// and the session open throughout `[t*, publish_time]`, so an update
/// published after a break never fills (as for opens).
fn gates_at(m: &Market, gates: core::result::Result<(), LpGate>, t_star: i64, publish_time: i64) -> core::result::Result<(), PerpsError> {
    without_funding(gates).map_err(|g| g.to_error())?;
    if !session::open_throughout(m.session_schedule, t_star, publish_time) {
        return Err(PerpsError::MarketClosed);
    }
    Ok(())
}

/// A claim order's request is still the one it claims: `claim_nonce` names
/// it and the pending shares are those it committed on. Always true while
/// lp_cancel_withdrawal and lp_withdraw refuse a pending claim; execution
/// and cancellation check it so they stay total if it ever is not.
fn claim_live(pos: &LpPosition, o: &PendingOrder) -> bool {
    pos.claim_nonce == o.nonce && pos.pending_shares == o.size
}

/// The keeper fee a fill pays, `want`, to `keeper_fee_account`: 0 with no
/// such account or when the owner executes their own order, as in
/// execute_order.
fn fee_due(keeper: &Option<Box<Account<'_, UserAccount>>>, executor: &Pubkey, owner: &Pubkey, want: u64) -> u64 {
    match keeper {
        Some(_) if executor != owner => want,
        _ => 0,
    }
}

/// A claim's keeper fee `fee` split between its reserve `reserved` (taken
/// first) and its payout: `(from_reserve, from_payout)`.
pub fn claim_fee_split(fee: u64, reserved: u64) -> (u64, u64) {
    let from_reserve = fee.min(reserved);
    (from_reserve, fee - from_reserve)
}

/// The order commit writes for an LP kind. Fields an LP order does not use
/// stay zero (side Long, no leverage or bounds, no referrer, no skew
/// snapshot); `peak` is a claim's drawdown peak, zero for a deposit.
#[allow(clippy::too_many_arguments)]
fn lp_order(
    owner: Pubkey,
    market_key: Pubkey,
    m: &Market,
    kind: OrderKind,
    bump: u8,
    nonce: u64,
    size: u64,
    position: Pubkey,
    reserved: u64,
    min_shares_out: u64,
    times: (i64, i64, i64, i64),
    peak: Peak,
) -> PendingOrder {
    let (anchor_publish_time, committed_at, target_time, exec_deadline) = times;
    PendingOrder {
        owner,
        market: market_key,
        kind,
        side: Side::Long,
        bump,
        leverage: 0,
        nonce,
        size,
        position,
        acceptable_price: 0,
        max_collateral: 0,
        reserved,
        keeper_fee: m.keeper_fee,
        feed_id: m.pyth_feed_id,
        oracle_program: m.oracle_program,
        anchor_publish_time,
        committed_at,
        target_time,
        exec_deadline,
        referrer: Pubkey::default(),
        referral_discount_bps: 0,
        referral_reward_bps: 0,
        open_fee_bps: 0,
        min_shares_out,
        skew_scale: 0,
        max_impact_bps: 0,
        dd_freeze_bps: 0,
        nps_peak: peak.nps,
        nps_peak_at: peak.at,
    }
}

fn order_committed(order: Pubkey, o: &PendingOrder) -> OrderCommitted {
    OrderCommitted {
        order,
        owner: o.owner,
        market: o.market,
        position: o.position,
        nonce: o.nonce,
        kind: o.kind as u8,
        side: 0,
        size: o.size,
        leverage: 0,
        acceptable_price: 0,
        max_collateral: 0,
        min_shares_out: o.min_shares_out,
        reserved: o.reserved,
        keeper_fee: o.keeper_fee,
        anchor_publish_time: o.anchor_publish_time,
        committed_at: o.committed_at,
        target_time: o.target_time,
        exec_deadline: o.exec_deadline,
    }
}

// ---------------------------------------------------------------------------
// commit_lp_deposit(nonce, amount, min_shares_out)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
#[instruction(nonce: u64)]
pub struct CommitLpDeposit<'info> {
    /// Pays the order's rent, which comes back when the order closes
    #[account(mut)]
    pub owner: Signer<'info>,

    // The reserve's source and the nonce (commit_order's constraints)
    #[account(
        mut,
        seeds = [b"user", owner.key().as_ref(), market.key().as_ref()],
        bump = user_account.bump,
        constraint = user_account.owner == owner.key(),
        constraint = Some(nonce) == user_account.order_nonce.checked_add(1) @ PerpsError::OrderNonceMismatch
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // A settled market is also paused; it reports MarketSettled
    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
        constraint = !market.is_settled() @ PerpsError::MarketSettled,
        constraint = !market.is_paused @ PerpsError::MarketPaused
    )]
    pub market: Box<Account<'info, Market>>,

    // mut: the commit-time pool-params rule may apply a matured proposal
    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[lp_position.class]],
        bump = lp_position.bump,
        has_one = owner
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,

    /// CHECK: the market's pinned feed account; read_pinned_publish_time
    /// checks the key (InvalidOracleAccount) and the update
    pub pyth_price_feed: UncheckedAccount<'info>,

    #[account(
        init,
        payer = owner,
        space = PendingOrder::LEN,
        seeds = [PendingOrder::SEED, owner.key().as_ref(), market.key().as_ref(), &nonce.to_le_bytes()],
        bump
    )]
    pub order: Box<Account<'info, PendingOrder>>,

    pub system_program: Program<'info, System>,
}

/// Every check commit_lp_deposit makes from `&` state, in order, after the
/// account constraints (a settled or paused market, a stale or skipped
/// nonce) and t* (ClockBehindFeed):
///
/// 1. an amount (InvalidLpAmount);
/// 2. LPs (PoolHasNoLps): the seed stays lp_deposit's, minted 1:1 whatever
///    the price, so the D11 bootstrap stays in one transaction;
/// 3. in session at the clock `t_c` (MarketClosed);
/// 4. at t*: in session (MarketClosed) and outside the reopen quiet time Q
///    (LpFlowWindowClosed), so an order sure to miss is refused, not
///    queued;
/// 5. no bad debt pending (PoolAdlPending); the handler has written off
///    what is due (`write_off_due`), so only debt nobody can clear yet
///    refuses it (module docs);
/// 6. the reserve, `amount + keeper_fee`, within the free balance
///    (InsufficientCollateral).
///
/// No price and no pool state at t*: those decide the fill. Returns the
/// reserve.
pub fn lp_deposit_commit_check(m: &Market, pool: &LpPool, user: &UserAccount, amount: u64, t_c: i64, t_star: i64) -> Result<u64> {
    require!(amount > 0, PerpsError::InvalidLpAmount);
    require!(pool.lp_shares > 0, PerpsError::PoolHasNoLps);
    require!(m.is_in_session(t_c), PerpsError::MarketClosed);
    without_funding(lp_deposit_gates(m, &pool.params, t_star)).map_err(|g| error!(g.to_error()))?;
    require!(!pool.adl_required(), PerpsError::PoolAdlPending);
    let reserved = amount.checked_add(m.keeper_fee).ok_or(PerpsError::MathOverflow)?;
    require!(reserved <= user.collateral_balance, PerpsError::InsufficientCollateral);
    Ok(reserved)
}

pub fn commit_lp_deposit(ctx: Context<CommitLpDeposit>, nonce: u64, amount: u64, min_shares_out: u64) -> Result<()> {
    let bump = ctx.bumps.order;
    let a = ctx.accounts;
    let t_c = Clock::get()?.unix_timestamp;
    // p_c only: the deposit is valued at t*, so commit reads no price
    let p_c = read_pinned_publish_time(&a.pyth_price_feed, &a.market)?;
    let (t_star, exec_deadline) = order_times(&a.market, t_c, p_c)?;
    // The pool-params rule before anything reads the params (Q here and at
    // execution, the valuation's haircut and skew terms at execution): none
    // of them can change until then. Nor can the feed; and the bad debt
    // already due is written off before the check refuses what is left
    params_for_order(&mut a.lp_pool, &a.market, t_c, exec_deadline)?;
    a.market.oracle_for_order(exec_deadline)?;
    write_off_due(&a.market, &mut a.lp_pool, t_c);
    let reserved = lp_deposit_commit_check(&a.market, &a.lp_pool, &a.user_account, amount, t_c, t_star)?;

    // Effects: the reserve and the nonce
    reserve(&mut a.user_account, reserved)?;
    a.user_account.order_nonce = nonce;
    let position = a.lp_position.key();
    **a.order = lp_order(
        a.owner.key(),
        a.market.key(),
        &a.market,
        OrderKind::LpDeposit,
        bump,
        nonce,
        amount,
        position,
        reserved,
        min_shares_out,
        (p_c, t_c, t_star, exec_deadline),
        Peak::default(),
    );
    emit_event!(order_committed(a.order.key(), &a.order));
    Ok(())
}

// ---------------------------------------------------------------------------
// commit_lp_withdraw(nonce)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
#[instruction(nonce: u64)]
pub struct CommitLpWithdraw<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        mut,
        seeds = [b"user", owner.key().as_ref(), market.key().as_ref()],
        bump = user_account.bump,
        constraint = user_account.owner == owner.key(),
        constraint = Some(nonce) == user_account.order_nonce.checked_add(1) @ PerpsError::OrderNonceMismatch
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // A settled market's LPs exit through lp_withdraw at the settlement
    // price. No pause constraint: a pause stops new positions only, and a
    // claim, like a close, takes exposure away
    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
        constraint = !market.is_settled() @ PerpsError::MarketSettled
    )]
    pub market: Box<Account<'info, Market>>,

    // mut: the commit-time pool-params rule may apply a matured proposal
    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    // mut: claim_nonce
    #[account(
        mut,
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[lp_position.class]],
        bump = lp_position.bump,
        has_one = owner
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,

    /// CHECK: the market's pinned feed account; read_pinned_anchor checks
    /// the key (InvalidOracleAccount) and the update
    pub pyth_price_feed: UncheckedAccount<'info>,

    #[account(
        init,
        payer = owner,
        space = PendingOrder::LEN,
        seeds = [PendingOrder::SEED, owner.key().as_ref(), market.key().as_ref(), &nonce.to_le_bytes()],
        bump
    )]
    pub order: Box<Account<'info, PendingOrder>>,

    pub system_program: Program<'info, System>,
}

/// Every check commit_lp_withdraw makes from `&` state, in order, after the
/// account constraints (a settled market, a bad nonce) and t*
/// (ClockBehindFeed):
///
/// 1. a request (NoWithdrawalPending) with no claim pending on it
///    (WithdrawalClaimPending);
/// 2. matured at the clock `t_c` (WithdrawalDelayNotElapsed) and inside
///    its claim window at `t_c` (WithdrawalExpired; lp_withdraw's rule,
///    D38): a claim committed inside the window executes after it lapses;
/// 3. in session at `t_c` (MarketClosed);
/// 4. at t*: in session (MarketClosed), outside the pre-close window W and
///    the reopen quiet time Q (LpFlowWindowClosed);
/// 5. no bad debt pending (PoolAdlPending), after the handler's
///    `write_off_due`, as for a deposit.
///
/// Returns the reserve, `min(keeper_fee, free balance)` (D57 (5)'s close
/// rule): the claim pays its keeper fee from it first and from the payout
/// after. The pool's state at t* (ADL, drawdown, cash, the hard-net and
/// weekend lines) decides the fill and is not judged here, pending bad
/// debt aside.
pub fn lp_claim_commit_check(m: &Market, pool: &LpPool, pos: &LpPosition, user: &UserAccount, t_c: i64, t_star: i64) -> Result<u64> {
    require!(pos.pending_shares > 0, PerpsError::NoWithdrawalPending);
    require!(pos.claim_nonce == 0, PerpsError::WithdrawalClaimPending);
    require!(t_c >= pos.unlock_at, PerpsError::WithdrawalDelayNotElapsed);
    let p = &pool.params;
    if pos.claim_window_secs > 0 {
        let window = pool_math::effective_claim_window_secs(m.session_schedule, pos.claim_window_secs, p.weekend_cap_window_secs, p.lp_reopen_quiet_secs);
        let open = session::open_seconds_between(m.session_schedule, pos.unlock_at, t_c);
        require!(open as u64 <= window, PerpsError::WithdrawalExpired);
    }
    require!(m.is_in_session(t_c), PerpsError::MarketClosed);
    without_funding(lp_exit_gates(m, p, t_star)).map_err(|g| error!(g.to_error()))?;
    require!(!pool.adl_required(), PerpsError::PoolAdlPending);
    Ok(m.keeper_fee.min(user.collateral_balance))
}

/// The drawdown peak a claim records: the pool's peak as commit's own
/// touch at the pinned price `mark` and the clock `t_c` would leave it,
/// which execution touches at t* (D57 (13)).
#[inline(never)]
fn claim_peak(m: &Market, pool: &LpPool, mark: u64, t_c: i64) -> Result<Peak> {
    let v = pool_view(pool, m, mark, t_c, pool.params.redeem_loss_haircut_bps)?;
    Ok(Peak::of(pool).touched(v.nps, t_c))
}

pub fn commit_lp_withdraw(ctx: Context<CommitLpWithdraw>, nonce: u64) -> Result<()> {
    let bump = ctx.bumps.order;
    let a = ctx.accounts;
    let t_c = Clock::get()?.unix_timestamp;
    // p_c, and the price the drawdown peak is recorded at; no age check
    // (D57 (11))
    let (p_c, mark) = read_pinned_anchor(&a.pyth_price_feed, &a.market)?;
    let (t_star, exec_deadline) = order_times(&a.market, t_c, p_c)?;
    // The pool-params rule before anything reads the params (the claim
    // window, W and Q here; the valuation, the drawdown block and the net
    // and weekend lines at execution): none of them can change until then.
    // Nor can the feed; and the bad debt already due is written off before
    // the check refuses what is left
    params_for_order(&mut a.lp_pool, &a.market, t_c, exec_deadline)?;
    a.market.oracle_for_order(exec_deadline)?;
    write_off_due(&a.market, &mut a.lp_pool, t_c);
    let reserved = lp_claim_commit_check(&a.market, &a.lp_pool, &a.lp_position, &a.user_account, t_c, t_star)?;
    let peak = claim_peak(&a.market, &a.lp_pool, mark, t_c)?;

    // Effects: the reserve, the nonce, the request's claim marker
    reserve(&mut a.user_account, reserved)?;
    a.user_account.order_nonce = nonce;
    a.lp_position.claim_nonce = nonce;
    let (position, shares) = (a.lp_position.key(), a.lp_position.pending_shares);
    **a.order = lp_order(
        a.owner.key(),
        a.market.key(),
        &a.market,
        OrderKind::LpWithdraw,
        bump,
        nonce,
        shares,
        position,
        reserved,
        0,
        (p_c, t_c, t_star, exec_deadline),
        peak,
    );
    emit_event!(order_committed(a.order.key(), &a.order));
    Ok(())
}

// ---------------------------------------------------------------------------
// execute_lp_order()
// ---------------------------------------------------------------------------

/// Nine keys: execute_order's without `referrer_user` (an LP order has no
/// referral), with the LpPosition in the Position's place.
#[derive(Accounts)]
pub struct ExecuteLpOrder<'info> {
    pub executor: Signer<'info>,

    /// CHECK: the order's owner, who gets the order's rent back;
    /// address-checked
    #[account(mut, address = order.owner)]
    pub owner: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"user", order.owner.as_ref(), market.key().as_ref()],
        bump = user_account.bump
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // mut: the funding crank to t*. No pause constraint: a pause cancels a
    // deposit here (D57)
    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    /// The order's LpPosition, by address: commit checked its seeds
    #[account(mut, address = order.position)]
    pub lp_position: Box<Account<'info, LpPosition>>,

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
    /// Optional: an owner executing their own order passes none (Anchor
    /// refuses their UserAccount twice with 2040).
    #[account(
        mut,
        seeds = [b"user", executor.key().as_ref(), market.key().as_ref()],
        bump = keeper_fee_account.bump
    )]
    pub keeper_fee_account: Option<Box<Account<'info, UserAccount>>>,
}

pub fn execute_lp_order(ctx: Context<ExecuteLpOrder>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = ctx.accounts;
    // 1. Disjoint from cancel_expired_lp's `now >= exec_deadline`
    require!(a.order.executable(now), PerpsError::PastExecDeadline);
    require!(now >= a.order.target_time, PerpsError::OrderNotReady);
    match a.order.kind {
        OrderKind::LpDeposit => execute_deposit(a, now),
        OrderKind::LpWithdraw => execute_claim(a, now),
        // Trade orders name a Position and go through execute_order
        OrderKind::Open | OrderKind::Close => err!(PerpsError::InvalidOrderParams),
    }
}

/// The order's one update, under its snapshot of the feed and of its
/// publish window. A wrong update reverts: the executor's mistake.
fn read_lp_update(a: &ExecuteLpOrder) -> Result<OrderPrice> {
    let o = &a.order;
    let window = o.publish_deadline() - o.target_time;
    read_order_update(&a.price_update, &a.market, &o.feed_id, &o.oracle_program, o.target_time, window)
}

/// A deposit the check accepted: the valuation at t* and the shares.
struct DepositFill {
    v: PoolView,
    shares: u64,
}

/// A deposit: a price-free cancellation, else the qualifying update, then a
/// fill or a miss.
#[inline(never)]
fn execute_deposit(a: &mut ExecuteLpOrder, now: i64) -> Result<()> {
    // 2. Price-free: settled, or paused at or after the commit (even if
    // unpaused since, so the outcome never depends on when an executor acts
    // around an unpause). Whole reserve back, no fee
    let cause = if a.market.is_settled() {
        Some(OrderCancelled::CAUSE_SETTLED)
    } else if a.market.pause_cancels(a.order.committed_at) {
        Some(OrderCancelled::CAUSE_PAUSED)
    } else {
        None
    };
    if let Some(cause) = cause {
        let refund = refund_lp_order(&mut a.user_account, &mut a.lp_position, &a.order)?;
        emit_event!(order_cancelled(a.order.key(), &a.order, a.executor.key(), cause, refund));
        return Ok(());
    }

    // 3. The update; from here the order resolves whatever happens. The
    // bad debt due at the clock is written off first, so bundling
    // write_off_bad_debt before this changes nothing
    let px = read_lp_update(a)?;
    write_off_due(&a.market, &mut a.lp_pool, now);
    match decide_deposit(&mut a.market, &a.lp_pool, &a.order, &px)? {
        Ok(fill) => fill_deposit(a, now, &px, &fill),
        Err(reason) => miss_lp_order(a, &px, reason),
    }
}

/// Whether the deposit fills at `px`, at its t*, in lp_deposit's order:
///
/// - an update `validate_price` refused: its own error;
/// - the gates at t* (session, Q) and the session throughout `[t*,
///   publish_time]`;
/// - then, after funding is cranked to t* at the price (D40), funding
///   current (FundingStale; the crank makes it so), no ADL pending once
///   the write-off due at the clock is made (PoolAdlPending: only debt
///   booked since the commit), and on the valuation at the price and t*:
///   NAV_mint positive (PoolInsolvent), the shares `floor(amount·lp_shares
///   / NAV_mint)` and the pool's share count representable (MathOverflow),
///   `max_pool_cash` (PoolCashCapExceeded), and at least one share and
///   `min_shares_out` (SlippageExceeded).
///
/// The miss is the PerpsError lp_deposit returns for the same check. The
/// outer error is arithmetic only.
#[inline(never)]
fn decide_deposit(m: &mut Market, pool: &LpPool, o: &PendingOrder, px: &OrderPrice) -> Result<core::result::Result<DepositFill, PerpsError>> {
    let t_star = o.target_time;
    if let Some(r) = px.rejection {
        return Ok(Err(price_rejection_code(r)));
    }
    if let Err(e) = gates_at(m, lp_deposit_gates(m, &pool.params, t_star), t_star, px.publish_time) {
        return Ok(Err(e));
    }
    crank_funding(m, px.mid, t_star);
    if !m.funding_current(t_star) {
        return Ok(Err(PerpsError::FundingStale));
    }
    if pool.adl_required() {
        return Ok(Err(PerpsError::PoolAdlPending));
    }
    let v = pool_view(pool, m, px.mid, t_star, pool.params.redeem_loss_haircut_bps)?;
    if v.nav_mint <= 0 {
        return Ok(Err(PerpsError::PoolInsolvent));
    }
    let amount = o.size;
    let shares = match pool_math::shares_for_deposit(amount, pool.lp_shares, v.nav_mint) {
        Some(s) if pool.lp_shares.checked_add(s).is_some() => s,
        _ => return Ok(Err(PerpsError::MathOverflow)),
    };
    if pool.max_pool_cash != 0 && v.nav_mint.max(0) as u128 + amount as u128 > pool.max_pool_cash as u128 {
        return Ok(Err(PerpsError::PoolCashCapExceeded));
    }
    if shares == 0 || shares < o.min_shares_out {
        return Ok(Err(PerpsError::SlippageExceeded));
    }
    Ok(Ok(DepositFill { v, shares }))
}

/// A deposit fill: the pool's drawdown peak touched at the clock with the
/// t* valuation (bookkeeping, as lp_deposit touches it before minting), the
/// amount from the reserve into LP cash, the shares minted, the keeper fee,
/// the rest of the reserve back.
#[inline(never)]
fn fill_deposit(a: &mut ExecuteLpOrder, now: i64, px: &OrderPrice, f: &DepositFill) -> Result<()> {
    let (amount, reserved) = (a.order.size, a.order.reserved);
    let pool = &mut a.lp_pool;
    touch_peak(pool, &f.v, now);
    // Reserved collateral leaves free_collateral, which counts it, for cash
    let user = &mut a.user_account;
    user.reserved_collateral = user.reserved_collateral.checked_sub(amount).ok_or(PerpsError::BucketUnderflow)?;
    pool.free_collateral = pool.free_collateral.checked_sub(amount).ok_or(PerpsError::BucketUnderflow)?;
    pool.cash = pool.cash.checked_add(amount).ok_or(PerpsError::MathOverflow)?;
    pool.lp_shares = pool.lp_shares.checked_add(f.shares).ok_or(PerpsError::MathOverflow)?;
    let pos = &mut a.lp_position;
    pos.shares = pos.shares.checked_add(f.shares).ok_or(PerpsError::MathOverflow)?;
    pos.deposited_cum = pos.deposited_cum.saturating_add(amount);

    // The rest of the reserve is the keeper fee commit took
    let rest = reserved.checked_sub(amount).ok_or(PerpsError::BucketUnderflow)?;
    let fee = fee_due(&a.keeper_fee_account, &a.executor.key(), &a.order.owner, a.order.keeper_fee.min(rest));
    release(&mut a.user_account, rest, fee)?;
    if let Some(k) = a.keeper_fee_account.as_mut() {
        credit_keeper(k, fee)?;
    }

    emit_event!(LpDeposited { owner: a.order.owner, amount, shares: f.shares, nav_mint: f.v.nav_mint, lp_shares: a.lp_pool.lp_shares });
    emit_event!(order_executed(a, px, fee, rest - fee));
    Ok(())
}

/// A claim the check accepted: the valuation at t* and what it pays.
struct ClaimFill {
    v: PoolView,
    value: u64,
}

/// A claim: a price-free cancellation, else the qualifying update, then a
/// fill or a miss.
#[inline(never)]
fn execute_claim(a: &mut ExecuteLpOrder, now: i64) -> Result<()> {
    // 2. Price-free: the request is no longer the one claimed (cannot
    // happen while a pending claim locks it; kept so execution stays
    // total), or the market is settled, whose LPs exit at the settlement
    // price through lp_withdraw. The reserve back, no fee
    let cause = if !claim_live(&a.lp_position, &a.order) {
        Some(OrderCancelled::CAUSE_CLAIM_GONE)
    } else if a.market.is_settled() {
        Some(OrderCancelled::CAUSE_SETTLED)
    } else {
        None
    };
    if let Some(cause) = cause {
        let refund = refund_lp_order(&mut a.user_account, &mut a.lp_position, &a.order)?;
        emit_event!(order_cancelled(a.order.key(), &a.order, a.executor.key(), cause, refund));
        return Ok(());
    }

    let px = read_lp_update(a)?;
    write_off_due(&a.market, &mut a.lp_pool, now);
    match decide_claim(&mut a.market, &a.lp_pool, &a.lp_position, &a.order, &px)? {
        Ok(fill) => fill_claim(a, now, &px, &fill),
        Err(reason) => miss_lp_order(a, &px, reason),
    }
}

/// Whether the claim fills at `px`, at its t*, in lp_withdraw's order:
///
/// - an update `validate_price` refused: its own error;
/// - the gates at t* (session, W, Q) and the session throughout `[t*,
///   publish_time]`;
/// - then, after funding is cranked to t* at the price (D40), funding
///   current, no ADL pending once the write-off due at the clock is made
///   (PoolAdlPending: only debt booked since the commit), and on the
///   valuation at the price and t*: the drawdown against the peak the
///   commit recorded, touched at t* (PoolWithdrawalsBlocked), the value
///   `min(redeem value, requested_value)` within cash
///   (PoolCashInsufficient), and the hard-net line and, with the weekend
///   bound on, the weekend line on the capital left after it
///   (PoolCapWouldBreach, D43).
///
/// The outer error is arithmetic only.
#[inline(never)]
fn decide_claim(
    m: &mut Market,
    pool: &LpPool,
    pos: &LpPosition,
    o: &PendingOrder,
    px: &OrderPrice,
) -> Result<core::result::Result<ClaimFill, PerpsError>> {
    let t_star = o.target_time;
    let p = &pool.params;
    if let Some(r) = px.rejection {
        return Ok(Err(price_rejection_code(r)));
    }
    if let Err(e) = gates_at(m, lp_exit_gates(m, p, t_star), t_star, px.publish_time) {
        return Ok(Err(e));
    }
    crank_funding(m, px.mid, t_star);
    if !m.funding_current(t_star) {
        return Ok(Err(PerpsError::FundingStale));
    }
    if pool.adl_required() {
        return Ok(Err(PerpsError::PoolAdlPending));
    }
    let v = pool_view(pool, m, px.mid, t_star, p.redeem_loss_haircut_bps)?;
    if pool_math::dd_withdraw_blocked(o.peak().drawdown_at(&v, t_star), p.dd_withdraw_block_bps) {
        return Ok(Err(PerpsError::PoolWithdrawalsBlocked));
    }
    // Losses during the delay, no gains
    let value = pool_math::redeem_value(pos.pending_shares, pool.lp_shares, v.nav_redeem).min(pos.requested_value);
    if value > pool.cash {
        return Ok(Err(PerpsError::PoolCashInsufficient));
    }
    let b_after = (v.nav_redeem - value as i128).max(0) as u128;
    if !pool_math::hard_net_ok(v.net_notional, p.hard_net_bps, b_after) {
        return Ok(Err(PerpsError::PoolCapWouldBreach));
    }
    if p.weekend_bound_on() && !pool_math::weekend_cap_ok(v.net_notional, p.g_bps(m), p.weekend_lp_loss_bps, b_after) {
        return Ok(Err(PerpsError::PoolCapWouldBreach));
    }
    Ok(Ok(ClaimFill { v, value }))
}

/// A claim fill: the pool's drawdown peak touched at the clock with the t*
/// valuation, the shares burnt and the value out of cash, the request and
/// its claim marker cleared, and the value credited to the owner's free
/// balance less the keeper fee, which comes from the reserve first.
#[inline(never)]
fn fill_claim(a: &mut ExecuteLpOrder, now: i64, px: &OrderPrice, f: &ClaimFill) -> Result<()> {
    let (reserved, value, shares) = (a.order.reserved, f.value, a.order.size);
    let want = a.order.keeper_fee.min(reserved.saturating_add(value));
    let fee = fee_due(&a.keeper_fee_account, &a.executor.key(), &a.order.owner, want);
    let (from_reserve, from_payout) = claim_fee_split(fee, reserved);

    let pool = &mut a.lp_pool;
    touch_peak(pool, &f.v, now);
    pool.cash = pool.cash.checked_sub(value).ok_or(PerpsError::BucketUnderflow)?;
    pool.lp_shares = pool.lp_shares.checked_sub(shares).ok_or(PerpsError::BucketUnderflow)?;
    pool.pending_withdraw_shares = pool.pending_withdraw_shares.checked_sub(shares).ok_or(PerpsError::BucketUnderflow)?;
    let pos = &mut a.lp_position;
    pos.shares = pos.shares.checked_sub(shares).ok_or(PerpsError::BucketUnderflow)?;
    pos.withdrawn_cum = pos.withdrawn_cum.saturating_add(value);
    clear_request(pos);
    pos.claim_nonce = 0;

    // Cash into free collateral (credit_free moves both sides); the keeper
    // fee's reserve part moves between two balances it already counts
    release(&mut a.user_account, reserved, from_reserve)?;
    credit_free(&mut a.user_account, &mut a.lp_pool, value - from_payout)?;
    if let Some(k) = a.keeper_fee_account.as_mut() {
        credit_keeper(k, from_reserve)?;
        credit_free(k, &mut a.lp_pool, from_payout)?;
    }

    emit_event!(LpWithdrawn { owner: a.order.owner, shares, value, nav_redeem: f.v.nav_redeem, lp_shares: a.lp_pool.lp_shares });
    emit_event!(order_executed(a, px, fee, reserved - from_reserve));
    Ok(())
}

fn order_executed(a: &ExecuteLpOrder, px: &OrderPrice, keeper_fee: u64, refund: u64) -> OrderExecuted {
    let o = &a.order;
    OrderExecuted {
        order: o.key(),
        owner: o.owner,
        market: o.market,
        position: o.position,
        nonce: o.nonce,
        kind: o.kind as u8,
        executor: a.executor.key(),
        target_time: o.target_time,
        publish_time: px.publish_time,
        prev_publish_time: px.prev_publish_time,
        oracle_price: px.mid,
        conf: conf_6dp(px.conf, px.expo),
        // LP orders fill at the update's price: no confidence adjustment and
        // no skew premium
        fill_price: px.mid,
        exec_price: px.mid,
        keeper_fee,
        refund,
    }
}

/// A miss, never the LP's to pay for: the whole reserve back and, for a
/// claim, the request kept with its claim marker cleared, so it can be
/// claimed again.
#[inline(never)]
fn miss_lp_order(a: &mut ExecuteLpOrder, px: &OrderPrice, reason: PerpsError) -> Result<()> {
    let refund = refund_lp_order(&mut a.user_account, &mut a.lp_position, &a.order)?;
    let o = &a.order;
    emit_event!(OrderNotFilled {
        order: o.key(),
        owner: o.owner,
        market: o.market,
        position: o.position,
        nonce: o.nonce,
        kind: o.kind as u8,
        executor: a.executor.key(),
        reason: reason.into(),
        trader_caused: false,
        target_time: o.target_time,
        publish_time: px.publish_time,
        oracle_price: px.mid,
        exec_price: px.mid,
        keeper_fee: 0,
        refund,
    });
    Ok(())
}

/// Close an LP order with no fill and no fee: its whole reserve back to the
/// owner's free balance and, for a claim, `claim_nonce` cleared when it
/// names this order (never another's). The order itself closes through the
/// caller's `close = owner`. Returns the refund.
fn refund_lp_order(user: &mut UserAccount, pos: &mut LpPosition, o: &PendingOrder) -> Result<u64> {
    release(user, o.reserved, 0)?;
    if o.kind == OrderKind::LpWithdraw && pos.claim_nonce == o.nonce {
        pos.claim_nonce = 0;
    }
    Ok(o.reserved)
}

// ---------------------------------------------------------------------------
// cancel_expired_lp()
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct CancelExpiredLp<'info> {
    /// Anyone; recorded as `OrderCancelled.by`
    pub signer: Signer<'info>,

    /// CHECK: the order's owner, who gets the order's rent back;
    /// address-checked
    #[account(mut, address = order.owner)]
    pub owner: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"user", order.owner.as_ref(), market.key().as_ref()],
        bump = user_account.bump
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    /// The order's LpPosition: a claim's marker is cleared here
    #[account(mut, address = order.position)]
    pub lp_position: Box<Account<'info, LpPosition>>,

    #[account(
        mut,
        seeds = [PendingOrder::SEED, order.owner.as_ref(), market.key().as_ref(), &order.nonce.to_le_bytes()],
        bump = order.bump,
        close = owner
    )]
    pub order: Box<Account<'info, PendingOrder>>,
}

/// cancel_expired for the LP kinds: at or after `exec_deadline` (EXPIRED),
/// or earlier, for a deposit, on a settled market (SETTLED) or one paused
/// since the commit (PAUSED, `Market::pause_cancels`), and, for a claim,
/// once its request is not the one claimed (CLAIM_GONE) or on a settled
/// market (SETTLED); otherwise BeforeExecDeadline. No price, no session
/// gate, no fee: the whole reserve goes back.
pub fn cancel_expired_lp(ctx: Context<CancelExpiredLp>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = ctx.accounts;
    let (o, m) = (&a.order, &a.market);
    let cause = match o.kind {
        OrderKind::LpDeposit => {
            if o.expired(now) {
                OrderCancelled::CAUSE_EXPIRED
            } else if m.is_settled() {
                OrderCancelled::CAUSE_SETTLED
            } else if m.pause_cancels(o.committed_at) {
                OrderCancelled::CAUSE_PAUSED
            } else {
                return err!(PerpsError::BeforeExecDeadline);
            }
        }
        OrderKind::LpWithdraw => {
            if o.expired(now) {
                OrderCancelled::CAUSE_EXPIRED
            } else if !claim_live(&a.lp_position, o) {
                OrderCancelled::CAUSE_CLAIM_GONE
            } else if m.is_settled() {
                OrderCancelled::CAUSE_SETTLED
            } else {
                return err!(PerpsError::BeforeExecDeadline);
            }
        }
        // Trade orders name a Position and go through cancel_expired
        OrderKind::Open | OrderKind::Close => return err!(PerpsError::InvalidOrderParams),
    };
    let refund = refund_lp_order(&mut a.user_account, &mut a.lp_position, &a.order)?;
    emit_event!(order_cancelled(a.order.key(), &a.order, a.signer.key(), cause, refund));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PoolParams;

    const HOUR: i64 = 3_600;
    /// Sun 2026-11-15 18:00 ET.
    const SUNDAY_OPEN: i64 = 1_794_783_600;
    /// Fri 2026-11-13 17:00 ET.
    const FRIDAY_CLOSE: i64 = 1_794_607_200;

    fn cme(last_funding_time: i64) -> Market {
        Market {
            session_schedule: session::SCHEDULE_CME_GLOBEX,
            funding_interval: HOUR,
            last_funding_time,
            keeper_fee: 100_000,
            ..Default::default()
        }
    }

    fn pool() -> LpPool {
        LpPool {
            lp_shares: 1_000,
            params: PoolParams { lp_reopen_quiet_secs: 1_800, weekend_cap_window_secs: 7_200, ..PoolParams::neutral() },
            ..Default::default()
        }
    }

    fn code(e: Error) -> u32 {
        match e {
            Error::AnchorError(e) => e.error_code_number,
            other => panic!("{:?}", other),
        }
    }

    fn perr(e: PerpsError) -> u32 {
        e.into()
    }

    /// An order never meets the funding gate (execution cranks to t*); the
    /// other gates keep their reasons, and an update published across a
    /// break never fills.
    #[test]
    fn order_gates_leave_funding_to_the_crank() {
        assert_eq!(without_funding(Err(LpGate::FundingStale)), Ok(()));
        assert_eq!(without_funding(Err(LpGate::ReopenQuiet)), Err(LpGate::ReopenQuiet));
        let t = SUNDAY_OPEN + 3 * HOUR;
        // Funding an interval stale at t: the order's gates pass
        let m = cme(t - 2 * HOUR);
        assert_eq!(lp_deposit_gates(&m, &pool().params, t), Err(LpGate::FundingStale));
        assert!(gates_at(&m, lp_deposit_gates(&m, &pool().params, t), t, t).is_ok());
        // The daily break starts at 17:00 ET, Monday = SUNDAY_OPEN + 23 h
        let brk = SUNDAY_OPEN + 23 * HOUR;
        let m = cme(brk - 10);
        assert!(gates_at(&m, lp_exit_gates(&m, &pool().params, brk - 5), brk - 5, brk - 1).is_ok());
        let e = gates_at(&m, lp_exit_gates(&m, &pool().params, brk - 5), brk - 5, brk + 1).unwrap_err();
        assert_eq!(perr(e), perr(PerpsError::MarketClosed));
        // W and Q at t* keep their errors
        let e = gates_at(&m, lp_exit_gates(&m, &pool().params, FRIDAY_CLOSE - 60), FRIDAY_CLOSE - 60, FRIDAY_CLOSE - 60).unwrap_err();
        assert_eq!(perr(e), perr(PerpsError::LpFlowWindowClosed));
        let m = cme(SUNDAY_OPEN);
        let e = gates_at(&m, lp_deposit_gates(&m, &pool().params, SUNDAY_OPEN + 60), SUNDAY_OPEN + 60, SUNDAY_OPEN + 60).unwrap_err();
        assert_eq!(perr(e), perr(PerpsError::LpFlowWindowClosed));
    }

    /// Each commit check refuses from its own trigger, in order.
    #[test]
    fn commit_checks_refuse_in_order() {
        let t = SUNDAY_OPEN + 3 * HOUR;
        let m = cme(t);
        let user = UserAccount { collateral_balance: 1_100_000, ..Default::default() };
        let dep = |m: &Market, p: &LpPool, amount: u64, t_c: i64, t_star: i64| lp_deposit_commit_check(m, p, &user, amount, t_c, t_star).map_err(code);
        assert_eq!(dep(&m, &pool(), 1_000_000, t, t + 3), Ok(1_100_000));
        assert_eq!(dep(&m, &pool(), 0, t, t + 3), Err(perr(PerpsError::InvalidLpAmount)));
        assert_eq!(dep(&m, &LpPool { lp_shares: 0, ..pool() }, 1, t, t + 3), Err(perr(PerpsError::PoolHasNoLps)));
        assert_eq!(dep(&m, &pool(), 1, SUNDAY_OPEN - 1, SUNDAY_OPEN + 2), Err(perr(PerpsError::MarketClosed)));
        // Q at t*, not at the clock
        assert_eq!(dep(&m, &pool(), 1, SUNDAY_OPEN + 1_797, SUNDAY_OPEN + 1_800), Ok(100_001));
        assert_eq!(dep(&m, &pool(), 1, SUNDAY_OPEN + 1_796, SUNDAY_OPEN + 1_799), Err(perr(PerpsError::LpFlowWindowClosed)));
        assert_eq!(dep(&m, &pool(), 1_000_001, t, t + 3), Err(perr(PerpsError::InsufficientCollateral)));

        let pos = LpPosition { shares: 10, pending_shares: 5, unlock_at: t, claim_window_secs: 0, ..Default::default() };
        let claim = |pos: &LpPosition, user: &UserAccount, t_c: i64, t_star: i64| lp_claim_commit_check(&m, &pool(), pos, user, t_c, t_star).map_err(code);
        assert_eq!(claim(&pos, &user, t, t + 3), Ok(100_000));
        // The reserve is what the free balance holds, up to the fee
        assert_eq!(claim(&pos, &UserAccount { collateral_balance: 7, ..user.clone() }, t, t + 3), Ok(7));
        assert_eq!(claim(&LpPosition { pending_shares: 0, ..pos.clone() }, &user, t, t + 3), Err(perr(PerpsError::NoWithdrawalPending)));
        assert_eq!(claim(&LpPosition { claim_nonce: 4, ..pos.clone() }, &user, t, t + 3), Err(perr(PerpsError::WithdrawalClaimPending)));
        assert_eq!(claim(&pos, &user, t - 1, t + 2), Err(perr(PerpsError::WithdrawalDelayNotElapsed)));
        // W at t*: the two hours before the weekly close
        let w = FRIDAY_CLOSE - 7_200;
        let early = LpPosition { unlock_at: w - 100, ..pos.clone() };
        assert_eq!(claim(&early, &user, w - 4, w - 1), Ok(100_000));
        assert_eq!(claim(&early, &user, w - 3, w), Err(perr(PerpsError::LpFlowWindowClosed)));
    }

    /// The claim window is judged at the commit, in open seconds after the
    /// unlock (D38): the last second inside it commits, the next does not.
    #[test]
    fn the_claim_window_binds_the_commit() {
        let p = LpPool {
            params: PoolParams { lp_reopen_quiet_secs: 0, weekend_cap_window_secs: 0, ..pool().params },
            ..pool()
        };
        let m = Market { session_schedule: session::SCHEDULE_ALWAYS_OPEN, ..cme(0) };
        let user = UserAccount::default();
        let pos = LpPosition { pending_shares: 5, unlock_at: 1_000, claim_window_secs: 86_400, ..Default::default() };
        let min = pool_math::min_claim_window_secs(m.session_schedule, 0, 0);
        let window = 86_400u64.max(min) as i64;
        assert!(lp_claim_commit_check(&m, &p, &pos, &user, 1_000 + window, 1_000 + window + 3).is_ok());
        let e = lp_claim_commit_check(&m, &p, &pos, &user, 1_000 + window + 1, 1_000 + window + 4).unwrap_err();
        assert_eq!(code(e), perr(PerpsError::WithdrawalExpired));
    }

    /// A claim's keeper fee comes from its reserve first, the rest from the
    /// payout.
    #[test]
    fn claim_fees_take_the_reserve_first() {
        assert_eq!(claim_fee_split(100_000, 100_000), (100_000, 0));
        assert_eq!(claim_fee_split(100_000, 30_000), (30_000, 70_000));
        assert_eq!(claim_fee_split(0, 30_000), (0, 0));
        assert_eq!(claim_fee_split(5, 0), (0, 5));
    }

    /// A claim names its request: the marker and the committed shares.
    #[test]
    fn a_claim_is_live_only_on_its_own_request() {
        let o = PendingOrder { kind: OrderKind::LpWithdraw, nonce: 7, size: 50, reserved: 3, ..Default::default() };
        let pos = LpPosition { claim_nonce: 7, pending_shares: 50, ..Default::default() };
        assert!(claim_live(&pos, &o));
        assert!(!claim_live(&LpPosition { claim_nonce: 8, ..pos.clone() }, &o));
        assert!(!claim_live(&LpPosition { pending_shares: 49, ..pos.clone() }, &o));
        // A refund clears the marker only when it names the order
        let mut user = UserAccount { reserved_collateral: 3, ..Default::default() };
        let mut other = LpPosition { claim_nonce: 9, ..pos.clone() };
        assert_eq!(refund_lp_order(&mut user, &mut other, &o).unwrap(), 3);
        assert_eq!((other.claim_nonce, user.collateral_balance, user.reserved_collateral), (9, 3, 0));
        let mut user = UserAccount { reserved_collateral: 3, ..Default::default() };
        let mut own = pos.clone();
        refund_lp_order(&mut user, &mut own, &o).unwrap();
        assert_eq!(own.claim_nonce, 0);
    }
}
