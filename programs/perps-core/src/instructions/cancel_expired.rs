//! cancel_expired: close an order nobody can execute any more
//! (docs/lp-pool.md D57). Anyone may call it, at or after the order's
//! `exec_deadline`, or earlier once the market is settled, for an open once
//! the market was paused since the commit (`Market::pause_cancels`), and for
//! a close once it no longer closes its position (`still_closes`: the
//! position was liquidated or ADL'd in full, or closed). A pause does not
//! cancel a close. It never reads a price and is never session-gated. The
//! whole reserve goes back to the owner's free balance with no keeper fee:
//! an order that reaches it was never executed, so no miss was ever the
//! trader's.
//!
//! `exec_deadline` is also where execute_order stops (PastExecDeadline):
//! an order is executable strictly before it and cancellable at or after
//! it, so nobody ever chooses between the two.

use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::events::OrderCancelled;
use crate::state::{release, release_close, release_open, Market, OrderKind, PendingOrder, Position, UserAccount};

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

    /// The order's Position: an open's `Opening` one, closed here; a close's
    /// position, whose pending close is cleared if it is this order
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

/// Close a close order with no price and no fee: release its net
/// reservation and its whole keeper-fee reserve, and clear the position's
/// pending close if it is still this order (a liquidation, an ADL or a
/// close may already have cleared it); the position stays as it is.
/// Returns the refund. execute_order's price-free branch (a settled market,
/// or a position the order no longer closes) uses it too.
#[inline(never)]
pub fn cancel_close(m: &mut Market, user: &mut UserAccount, o: &PendingOrder, position: &mut Position) -> Result<u64> {
    release_close(m, o.side, o.size)?;
    release(user, o.reserved, 0)?;
    if position.close_order_nonce == o.nonce {
        position.close_order_nonce = 0;
    }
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
    // Cause priority: expired, settled, then the kind's own early cause
    let early = match a.order.kind {
        OrderKind::Open => a.market.pause_cancels(a.order.committed_at).then_some(OrderCancelled::CAUSE_PAUSED),
        OrderKind::Close => (!a.order.still_closes(&a.position)).then_some(OrderCancelled::CAUSE_POSITION_GONE),
        // LP orders go through cancel_expired_lp (D57 (8))
        OrderKind::LpDeposit | OrderKind::LpWithdraw => return err!(PerpsError::InvalidOrderParams),
    };
    let cause = if a.order.expired(now) {
        OrderCancelled::CAUSE_EXPIRED
    } else if a.market.is_settled() {
        OrderCancelled::CAUSE_SETTLED
    } else if let Some(cause) = early {
        cause
    } else {
        return err!(PerpsError::BeforeExecDeadline);
    };
    let refund = match a.order.kind {
        OrderKind::Open => {
            let owner = a.owner.to_account_info();
            cancel_open(&mut a.market, &mut a.user_account, &a.order, &a.position, &owner)?
        }
        _ => cancel_close(&mut a.market, &mut a.user_account, &a.order, &mut a.position)?,
    };
    emit_event!(order_cancelled(a.order.key(), &a.order, a.signer.key(), cause, refund));
    Ok(())
}
