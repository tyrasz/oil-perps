//! commit_close: the first step of a delayed close (docs/lp-pool.md D57).
//!
//! The owner commits to closing the whole of an Open position, house or
//! venue-born (any `ExecutionSource`); it closes later, in execute_order, at
//! the first Pyth update published at or after the target time
//! `t* = max(clock, pinned publish_time) + min_delay`. Commit reads no price
//! for the fill. It checks what does not depend on the fill price, reserves
//! the keeper fee as far as the free balance holds it (D57 (5)), snapshots
//! the referral (D57 (9)) and marks the position close-pending
//! (`close_order_nonce`), so a second close cannot be queued.
//!
//! Like close_position, a close commits on a paused market (a pause only
//! stops new positions), never on a settled one, whose positions close at
//! the settlement price (close_settled_position).
//!
//! Cap option A (D57 (1)): the close-path caps that depend on the house net
//! (the net cap and, with the weekend bound on, the weekend cap; there are
//! no freezes on closes) are checked here, at the pinned price: a close
//! that raises the real |net| against the worst case of every pending order
//! trading the same way filling, one that does not never
//! (`reserved_close_caps`). The close is reserved in `pending_sell_size` (a
//! long's close sells) or `pending_buy_size` (a short's buys). Execution
//! does not check them again.
//!
//! No pool params change can take effect while the order is live: commit
//! applies a proposal already due and refuses one due before the order's
//! deadline (`params_for_order`). Nor can a feed rotation: one due before
//! the deadline refuses the commit (`Market::oracle_for_order`).

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::events::OrderCommitted;
use crate::instructions::commit_order::order_times;
use crate::instructions::settle_close::{close_gates, reserved_close_caps, CloseMiss};
use crate::oracle::read_pinned_anchor;
use crate::state::{
    params_for_order, pool_view, reserve, reserve_close, side_u8, LpPool, Market, OrderKind, PendingOrder, Position,
    PositionStatus, ReferralCode, UserAccount, UserReferral,
};

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitCloseParams {
    /// `UserAccount.order_nonce + 1` (OrderNonceMismatch otherwise): seeds
    /// the order, becomes the new `order_nonce` and the position's
    /// `close_order_nonce`.
    pub nonce: u64,
    /// Worst acceptable execution price (6 decimals): a long's close (a
    /// sell) fills at or above it, a short's (a buy) at or below; 0 = none.
    /// A fill past it is not filled, with the keeper fee charged.
    pub acceptable_price: u64,
}

#[derive(Accounts)]
#[instruction(params: CommitCloseParams)]
pub struct CommitClose<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    // As in commit_order: Anchor creates the order before this field's
    // constraints run, so a free nonce PDA is refused here
    // (OrderNonceMismatch) and a live one in the system program's allocate
    #[account(
        mut,
        seeds = [b"user", owner.key().as_ref(), market.key().as_ref()],
        bump = user_account.bump,
        constraint = user_account.owner == owner.key(),
        constraint = Some(params.nonce) == user_account.order_nonce.checked_add(1) @ PerpsError::OrderNonceMismatch
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // mut: the close's net reservation (D57 (1)). No pause constraint: a
    // pause only stops new positions, as for close_position
    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
        constraint = !market.is_settled() @ PerpsError::MarketSettled
    )]
    pub market: Box<Account<'info, Market>>,

    // mut: a params proposal already due is applied first (params_for_order)
    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    // Any Open position of the owner in this market: no seeds check, so a
    // venue fill's legs (`vposition`, `vmaker`) close the same way. An
    // Opening one (an open order's, unfilled) is PositionNotOpen
    #[account(
        mut,
        constraint = position.owner == owner.key() @ PerpsError::Unauthorized,
        constraint = position.market == market.key(),
        constraint = position.status != PositionStatus::Opening @ PerpsError::PositionNotOpen,
        constraint = position.status == PositionStatus::Open @ PerpsError::PositionAlreadyClosed,
        constraint = position.close_order_nonce == 0 @ PerpsError::ClosePending
    )]
    pub position: Box<Account<'info, Position>>,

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

    /// CHECK: the owner's `UserReferral` PDA, passed whether or not it
    /// exists, so the owner cannot hide a referral; read only when the
    /// program owns it (`close_referral`)
    #[account(seeds = [b"user_referral", owner.key().as_ref()], bump)]
    pub user_referral: UncheckedAccount<'info>,

    /// The referral code the owner's `UserReferral` names: required when it
    /// exists, and checked against its key (ReferralAccountsRequired);
    /// ignored otherwise.
    pub referral_code: Option<Box<Account<'info, ReferralCode>>>,

    pub system_program: Program<'info, System>,
}

/// The referral a close order snapshots (D57 (9)): `(referrer, discount_bps,
/// reward_bps)` from the owner's `UserReferral` (its cached discount) and
/// the code it names (its owner and current reward), as close_position
/// reads them; None when the owner has no `UserReferral`, or its code is
/// inactive. When it exists, `referral_code` must be that code
/// (ReferralAccountsRequired): leaving it out cannot drop the referrer's
/// reward or the owner's discount. A referral applied after the commit
/// changes nothing for this order.
#[inline(never)]
pub fn close_referral(user_referral: &AccountInfo, referral_code: Option<&ReferralCode>, code_key: Option<Pubkey>) -> Result<Option<(Pubkey, u16, u16)>> {
    // Only apply_referral_code creates a program-owned account at this PDA
    if user_referral.owner != &crate::ID || user_referral.data_is_empty() {
        return Ok(None);
    }
    let r = UserReferral::try_deserialize(&mut &user_referral.try_borrow_data()?[..])?;
    let (Some(code), Some(code_key)) = (referral_code, code_key) else {
        return err!(PerpsError::ReferralAccountsRequired);
    };
    require_keys_eq!(code_key, r.referral_code, PerpsError::ReferralAccountsRequired);
    if !code.is_active {
        return Ok(None);
    }
    Ok(Some((code.owner, r.discount_bps, code.reward_bps)))
}

/// Every check commit_close makes after its account constraints, from `&`
/// state, in order:
///
/// 1. in session at the clock `t_c` and at t* (MarketClosed): a close sure to
///    miss is refused, not queued;
/// 2. the caps of option A at the pinned price `mark` (`close_commit_caps`):
///    PoolExposureLimit, PoolWeekendExposureLimit.
///
/// t* and the deadline (ClockBehindFeed), the params rule and the feed
/// rotation rule (OracleChangePending) come before.
#[inline(never)]
pub fn close_commit_check(m: &Market, pool: &LpPool, position: &Position, mark: u64, t_c: i64, t_star: i64) -> Result<()> {
    for t in [t_c, t_star] {
        close_gates(m, t).map_err(|x| error!(x.to_error()))?;
    }
    close_commit_caps(m, pool, position, mark, t_c)?.map_err(|x| error!(x.to_error()))
}

/// Cap option A for a close (D57 (1)): close_position's caps valued at the
/// pinned price `mark` and the clock `now` (`reserved_close_caps`): a close
/// that raises the real |net| must fit the net cap and, with the weekend
/// bound on, the weekend cap, both against `B`, on the worst case for its
/// direction (every pending order trading the same way fills, none the
/// other way); one that does not raise it is never refused. The weekend
/// cap's premium shortfall is taken at `exec = mark`, no premium paid, the
/// larger shortfall.
#[inline(never)]
pub fn close_commit_caps(m: &Market, pool: &LpPool, position: &Position, mark: u64, now: i64) -> Result<core::result::Result<(), CloseMiss>> {
    let v = pool_view(pool, m, mark, now, pool.params.redeem_loss_haircut_bps)?;
    reserved_close_caps(m, pool, &v, position.side, position.size, mark, mark)
}

pub fn handler(ctx: Context<CommitClose>, params: CommitCloseParams) -> Result<()> {
    let order_bump = ctx.bumps.order;
    let a = ctx.accounts;
    let t_c = Clock::get()?.unix_timestamp;

    // p_c, and the price the caps are checked at; no age check (D57 (11))
    let (p_c, mark) = read_pinned_anchor(&a.pyth_price_feed, &a.market)?;
    let (t_star, exec_deadline) = order_times(&a.market, t_c, p_c)?;
    // The pool-params rule before anything reads the params: the close's
    // execution reads the skew pricing, the quiet time, the haircuts and
    // the fee split from the pool, and none of them can change until then
    params_for_order(&mut a.lp_pool, &a.market, t_c, exec_deadline)?;
    // Nor can a feed rotation (`Market::oracle_for_order`)
    a.market.oracle_for_order(exec_deadline)?;
    let code_key = a.referral_code.as_ref().map(|c| c.key());
    let referral = close_referral(&a.user_referral, a.referral_code.as_deref().map(|c| &**c), code_key)?;
    close_commit_check(&a.market, &a.lp_pool, &a.position, mark, t_c, t_star)?;

    // Effects: the keeper-fee reserve (as much of it as the free balance
    // holds, so a trader whose money is all in the position can still
    // close), the net reservation, the nonces
    let (side, size) = (a.position.side, a.position.size);
    let keeper_fee = a.market.keeper_fee;
    let reserved = keeper_fee.min(a.user_account.collateral_balance);
    reserve(&mut a.user_account, reserved)?;
    reserve_close(&mut a.market, side, size)?;
    a.user_account.order_nonce = params.nonce;
    a.position.close_order_nonce = params.nonce;

    let owner = a.owner.key();
    let market_key = a.market.key();
    let position_key = a.position.key();
    let (referrer, referral_discount_bps, referral_reward_bps) = referral.unwrap_or_default();
    **a.order = PendingOrder {
        owner,
        market: market_key,
        kind: OrderKind::Close,
        side,
        bump: order_bump,
        leverage: 0,
        nonce: params.nonce,
        size,
        position: position_key,
        acceptable_price: params.acceptable_price,
        max_collateral: 0,
        reserved,
        keeper_fee,
        feed_id: a.market.pyth_feed_id,
        oracle_program: a.market.oracle_program,
        anchor_publish_time: p_c,
        committed_at: t_c,
        target_time: t_star,
        exec_deadline,
        referrer,
        referral_discount_bps,
        referral_reward_bps,
        open_fee_bps: 0,
        min_shares_out: 0,
        skew_scale: 0,
        max_impact_bps: 0,
        dd_freeze_bps: 0,
        nps_peak: 0,
        nps_peak_at: 0,
    };

    emit_event!(OrderCommitted {
        order: a.order.key(),
        owner,
        market: market_key,
        position: position_key,
        nonce: params.nonce,
        kind: OrderKind::Close as u8,
        side: side_u8(side),
        size,
        leverage: 0,
        acceptable_price: params.acceptable_price,
        max_collateral: 0,
        min_shares_out: 0,
        reserved,
        keeper_fee,
        anchor_publish_time: p_c,
        committed_at: t_c,
        target_time: t_star,
        exec_deadline,
    });
    Ok(())
}
