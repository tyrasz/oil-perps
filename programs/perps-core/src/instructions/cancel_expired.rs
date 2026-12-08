//! cancel_expired: close an order nobody can execute any more
//! (docs/lp-pool.md D57). Anyone may call it, at or after the order's
//! `exec_deadline`, or earlier once the market is settled or, for an open,
//! paused since the commit (`Market::pause_cancels`). It never reads a price
//! and is never session-gated. The whole reserve goes back to the owner's
//! free balance with no keeper fee: an order that reaches it was never
//! executed, so no miss was ever the trader's.
//!
//! `exec_deadline` is also where execute_order stops (PastExecDeadline):
//! an order is executable strictly before it and cancellable at or after
//! it, so nobody ever chooses between the two.

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::events::OrderCancelled;
use crate::state::{release, release_open, Market, OrderKind, PendingOrder, Position, UserAccount};

#[derive(Accounts)]
pub struct CancelExpired<'info> {
    /// Anyone; recorded as `OrderCancelled.by`
    pub signer: Signer<'info>,

    /// CHECK: the order's owner, who gets the rent of the order and of an
    /// open's Position back; address-checked
    #[account(mut, address = order.owner)]
    pub owner: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"user", order.owner.as_ref(), market.key().as_ref()],
        bump = user_account.bump
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    // mut: the order's cap reservations are released
    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    /// The order's Position: an open's `Opening` one, closed here
    #[account(mut, address = order.position)]
    pub position: Box<Account<'info, Position>>,

    #[account(
        mut,
        seeds = [PendingOrder::SEED, order.owner.as_ref(), market.key().as_ref(), &order.nonce.to_le_bytes()],
        bump = order.bump,
        close = owner
    )]
    pub order: Box<Account<'info, PendingOrder>>,
}

/// Close an open order with no price and no fee: release its cap
/// reservations and its whole reserve, and close its `Opening` Position
/// to the owner (the order itself closes through the caller's `close =
/// owner`). Returns the refund. execute_order's price-free branch (a
/// settled market, or a pause since the commit) uses it too.
#[inline(never)]
pub fn cancel_open<'info>(
    m: &mut Market,
    user: &mut UserAccount,
    o: &PendingOrder,
    position: &Account<'info, Position>,
    owner: &AccountInfo<'info>,
) -> Result<u64> {
    let bound = o.open_bound().ok_or(PerpsError::BucketUnderflow)?;
    release_open(m, user, o.side, o.size, bound)?;
    release(user, o.reserved, 0)?;
    position.close(owner.clone())?;
    Ok(o.reserved)
}

/// The `OrderCancelled` of `o`, cancelled by `by` for `cause`.
pub fn order_cancelled(order: Pubkey, o: &PendingOrder, by: Pubkey, cause: u8, refund: u64) -> OrderCancelled {
    OrderCancelled {
        order,
        owner: o.owner,
        market: o.market,
        position: o.position,
        nonce: o.nonce,
        kind: o.kind as u8,
        by,
        cause,
        refund,
    }
}

pub fn handler(ctx: Context<CancelExpired>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = ctx.accounts;
    // Closes (milestone 6) and LP orders (milestone 8) are not committed yet
    require!(a.order.kind == OrderKind::Open, PerpsError::InvalidOrderParams);
    let cause = if a.order.expired(now) {
        OrderCancelled::CAUSE_EXPIRED
    } else if a.market.is_settled() {
        OrderCancelled::CAUSE_SETTLED
    } else if a.market.pause_cancels(a.order.committed_at) {
        OrderCancelled::CAUSE_PAUSED
    } else {
        return err!(PerpsError::BeforeExecDeadline);
    };
    let owner = a.owner.to_account_info();
    let refund = cancel_open(&mut a.market, &mut a.user_account, &a.order, &a.position, &owner)?;
    emit_event!(order_cancelled(a.order.key(), &a.order, a.signer.key(), cause, refund));
    Ok(())
}
