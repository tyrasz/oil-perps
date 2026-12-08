//! LP flows, donations, the insurance sweep and settled-market closes
//! (docs/lp-pool.md §9, §10.1, §10.4, §10.5).

use anchor_lang::prelude::*;
use anchor_spl::token::{self, Token, TokenAccount, Transfer};
use crate::errors::PerpsError;
use crate::events::{
    InsuranceSwept, LpDeposited, LpWithdrawalCancelled, LpWithdrawalRequested, LpWithdrawn, PoolDonated, PositionClosed,
};
use crate::instructions::settle_close::settle_close;
use crate::oracle::read_price;
use crate::pool_math;
use crate::session;
use crate::state::{
    add_vesting, assert_backed, drawdown_now, pool_view, recover_pending, touch_peak, LpPool, LpPosition, Market, PoolParams,
    Position, PositionStatus, UserAccount, Vault, LP_CLASS_COMMON, LP_DEAD_SHARES,
};

/// Reopen quiet time `Q` (D17): within `lp_reopen_quiet_secs` of a session open.
fn in_quiet(m: &Market, p: &PoolParams, now: i64) -> bool {
    session::seconds_since_open(m.session_schedule, now).map_or(false, |t| t < p.lp_reopen_quiet_secs as i64)
}

/// The pool's pre-close window `W` (`weekend_cap_window_secs`).
fn in_window(m: &Market, p: &PoolParams, now: i64) -> bool {
    session::in_pre_close_window(m.session_schedule, now, p.weekend_cap_window_secs)
}

/// Mark for a withdrawal request: the settlement price once settled,
/// otherwise in session, a fresh oracle and funding current (§9.2 step 2).
#[inline(never)]
fn request_mark(feed: &AccountInfo, m: &Market, now: i64) -> Result<u64> {
    if m.is_settled() {
        return Ok(m.settlement_price);
    }
    require!(m.is_in_session(now), PerpsError::MarketClosed);
    let mark = read_price(feed, m, now)?;
    require!(m.funding_current(now), PerpsError::FundingStale);
    Ok(mark)
}

/// Why an LP flow's time gates refuse at a time `t` (§9.5). An LP order's
/// execution evaluates them at its t* and closes the order with the reason
/// (D57); the immediate flows return `to_error()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LpGate {
    /// Out of session.
    SessionClosed,
    /// In the pre-close window `W` (exits only).
    PreCloseWindow,
    /// In the reopen quiet time `Q` (D17).
    ReopenQuiet,
    /// Funding has not been cranked within an interval (§8).
    FundingStale,
    /// Settled, and the settled quiet time has not passed (D41; exits only).
    SettledQuiet,
}

impl LpGate {
    /// The error the immediate flow (lp_deposit, lp_withdraw) returns.
    pub fn to_error(self) -> PerpsError {
        match self {
            LpGate::SessionClosed => PerpsError::MarketClosed,
            LpGate::PreCloseWindow | LpGate::ReopenQuiet | LpGate::SettledQuiet => PerpsError::LpFlowWindowClosed,
            LpGate::FundingStale => PerpsError::FundingStale,
        }
    }
}

/// A deposit's time gates at `t` (§9.1 step 2), in lp_deposit's order: in
/// session, outside `Q`, funding current.
pub fn lp_deposit_gates(m: &Market, p: &PoolParams, t: i64) -> core::result::Result<(), LpGate> {
    if !m.is_in_session(t) {
        return Err(LpGate::SessionClosed);
    }
    if in_quiet(m, p, t) {
        return Err(LpGate::ReopenQuiet);
    }
    if !m.funding_current(t) {
        return Err(LpGate::FundingStale);
    }
    Ok(())
}

/// A withdrawal's time gates at `t` (§9.4 step 3), in lp_withdraw's order:
/// settled, only the settled quiet time (D41); otherwise in session, outside
/// `W` and `Q`, funding current.
pub fn lp_exit_gates(m: &Market, p: &PoolParams, t: i64) -> core::result::Result<(), LpGate> {
    if m.is_settled() {
        if pool_math::settled_withdraw_quiet(m.settled_at, t, p.profit_close_quiet_secs, p.lp_reopen_quiet_secs) {
            return Err(LpGate::SettledQuiet);
        }
        return Ok(());
    }
    if !m.is_in_session(t) {
        return Err(LpGate::SessionClosed);
    }
    if in_window(m, p, t) {
        return Err(LpGate::PreCloseWindow);
    }
    if in_quiet(m, p, t) {
        return Err(LpGate::ReopenQuiet);
    }
    if !m.funding_current(t) {
        return Err(LpGate::FundingStale);
    }
    Ok(())
}

/// The price an immediate LP flow values at, after its time gates at `now`
/// (`gates`): the settlement price once settled, reading no feed;
/// otherwise the pinned oracle. A closed session refuses before the read,
/// any other gate after it, so the errors keep the order they had when the
/// gates were checked around the read.
#[inline(never)]
fn lp_mark(feed: &AccountInfo, m: &Market, gates: core::result::Result<(), LpGate>, now: i64) -> Result<u64> {
    let mark = if m.is_settled() {
        m.settlement_price
    } else {
        if gates == Err(LpGate::SessionClosed) {
            return Err(error!(PerpsError::MarketClosed));
        }
        read_price(feed, m, now)?
    };
    gates.map_err(|g| error!(g.to_error()))?;
    Ok(mark)
}

/// Credit `x` to a user's free collateral: `collateral_balance` and the
/// pool's `free_collateral` (which sums the balances) rise together, so the
/// bucket step is zero-sum. Payouts settle this way, never to a token
/// account (§10.5, D57).
#[inline(never)]
pub fn credit_free(user: &mut UserAccount, pool: &mut LpPool, x: u64) -> Result<()> {
    user.collateral_balance = user.collateral_balance.checked_add(x).ok_or(PerpsError::MathOverflow)?;
    pool.free_collateral = pool.free_collateral.checked_add(x).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// Transfer `amount` from `from` (signed by `authority`) into the vault.
fn transfer_in<'info>(
    token_program: AccountInfo<'info>,
    from: AccountInfo<'info>,
    to: AccountInfo<'info>,
    authority: AccountInfo<'info>,
    amount: u64,
) -> Result<()> {
    let cpi = CpiContext::new(*token_program.key, Transfer { from, to, authority });
    token::transfer(cpi, amount)
}

// ---------------------------------------------------------------------------
// init_lp_position(class)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
#[instruction(class: u8)]
pub struct InitLpPosition<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [LpPool::SEED, lp_pool.market.as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        init,
        payer = owner,
        space = LpPosition::LEN,
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[class]],
        bump
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,

    pub system_program: Program<'info, System>,
}

pub fn init_lp_position(ctx: Context<InitLpPosition>, class: u8) -> Result<()> {
    require!(class == LP_CLASS_COMMON, PerpsError::InvalidLpClass);
    let pos = &mut ctx.accounts.lp_position;
    pos.owner = ctx.accounts.owner.key();
    pos.pool = ctx.accounts.lp_pool.key();
    pos.class = class;
    pos.bump = ctx.bumps.lp_position;
    Ok(())
}

// ---------------------------------------------------------------------------
// lp_deposit(amount, min_shares_out) (§9.1)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct LpDeposit<'info> {
    pub owner: Signer<'info>,

    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        mut,
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[lp_position.class]],
        bump = lp_position.bump,
        has_one = owner
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,

    #[account(mut, seeds = [b"vault_token", market.key().as_ref()], bump)]
    pub vault_token_account: Box<Account<'info, TokenAccount>>,

    #[account(
        mut,
        constraint = owner_token_account.owner == owner.key(),
        constraint = owner_token_account.mint == market.collateral_mint
    )]
    pub owner_token_account: Box<Account<'info, TokenAccount>>,

    /// CHECK: Pyth price feed, validated by read_price
    #[account(constraint = pyth_price_feed.key() == market.pyth_price_feed)]
    pub pyth_price_feed: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
}

pub fn lp_deposit(ctx: Context<LpDeposit>, amount: u64, min_shares_out: u64) -> Result<()> {
    require!(amount > 0, PerpsError::InvalidLpAmount);
    let now = Clock::get()?.unix_timestamp;
    let m = &ctx.accounts.market;
    require!(!m.is_paused, PerpsError::MarketPaused);
    // Session, Q and funding at now; a closed session refuses before the
    // price is read, the others after it
    let gates = lp_deposit_gates(m, &ctx.accounts.lp_pool.params, now);
    if gates == Err(LpGate::SessionClosed) {
        return Err(error!(PerpsError::MarketClosed));
    }
    let mark = read_price(&ctx.accounts.pyth_price_feed, m, now)?;
    gates.map_err(|g| error!(g.to_error()))?;

    let pool = &mut ctx.accounts.lp_pool;
    require!(!pool.adl_required(), PerpsError::PoolAdlPending);

    let v = pool_view(pool, m, mark, now, pool.params.redeem_loss_haircut_bps)?;
    touch_peak(pool, &v, now);

    let (minted, owner_shares) = if pool.lp_shares == 0 {
        // First deposit (D11): LP_DEAD_SHARES are locked for ever
        require!(pool.cash == 0 && pool.open_positions == 0, PerpsError::MarketNotFresh);
        require!(amount > LP_DEAD_SHARES, PerpsError::InvalidLpAmount);
        (amount, amount - LP_DEAD_SHARES)
    } else {
        require!(v.nav_mint > 0, PerpsError::PoolInsolvent);
        let s = pool_math::shares_for_deposit(amount, pool.lp_shares, v.nav_mint).ok_or(PerpsError::MathOverflow)?;
        (s, s)
    };
    if pool.max_pool_cash != 0 {
        require!(
            v.nav_mint.max(0) as u128 + amount as u128 <= pool.max_pool_cash as u128,
            PerpsError::PoolCashCapExceeded
        );
    }
    require!(owner_shares > 0 && owner_shares >= min_shares_out, PerpsError::SlippageExceeded);

    let vt_before = ctx.accounts.vault_token_account.amount;
    transfer_in(
        ctx.accounts.token_program.to_account_info(),
        ctx.accounts.owner_token_account.to_account_info(),
        ctx.accounts.vault_token_account.to_account_info(),
        ctx.accounts.owner.to_account_info(),
        amount,
    )?;

    pool.cash = pool.cash.checked_add(amount).ok_or(PerpsError::MathOverflow)?;
    pool.lp_shares = pool.lp_shares.checked_add(minted).ok_or(PerpsError::MathOverflow)?;
    let pos = &mut ctx.accounts.lp_position;
    pos.shares = pos.shares.checked_add(owner_shares).ok_or(PerpsError::MathOverflow)?;
    pos.deposited_cum = pos.deposited_cum.saturating_add(amount);

    let after = vt_before.checked_add(amount).ok_or(PerpsError::MathOverflow)?;
    assert_backed(pool, m, after)?;
    emit_event!(LpDeposited { owner: pos.owner, amount, shares: owner_shares, nav_mint: v.nav_mint, lp_shares: pool.lp_shares });
    Ok(())
}

// ---------------------------------------------------------------------------
// lp_request_withdrawal(shares) (§9.2)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct LpRequestWithdrawal<'info> {
    pub owner: Signer<'info>,

    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        mut,
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[lp_position.class]],
        bump = lp_position.bump,
        has_one = owner
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,

    /// CHECK: Pyth price feed, validated by read_price (unused once settled)
    #[account(constraint = pyth_price_feed.key() == market.pyth_price_feed)]
    pub pyth_price_feed: UncheckedAccount<'info>,
}

/// Starts the delay; never gated by ADL, drawdown or the windows. Pending
/// shares stop counting toward `capNAV` but still count toward `B`.
pub fn lp_request_withdrawal(ctx: Context<LpRequestWithdrawal>, shares: u64) -> Result<()> {
    let pos = &mut ctx.accounts.lp_position;
    let free = pos.shares.saturating_sub(pos.pending_shares);
    require!(shares > 0 && shares <= free, PerpsError::InsufficientShares);
    require!(pos.pending_shares == 0, PerpsError::WithdrawalPending);

    let now = Clock::get()?.unix_timestamp;
    let m = &ctx.accounts.market;
    let mark = request_mark(&ctx.accounts.pyth_price_feed, m, now)?;

    let pool = &mut ctx.accounts.lp_pool;
    let v = pool_view(pool, m, mark, now, pool.params.redeem_loss_haircut_bps)?;
    touch_peak(pool, &v, now);
    let requested_value = pool_math::redeem_value(shares, pool.lp_shares, v.nav_redeem);

    let unlock_at = now
        .checked_add(pool.params.withdrawal_delay_secs as i64)
        .ok_or(PerpsError::MathOverflow)?;
    pos.pending_shares = shares;
    pos.requested_value = requested_value;
    pos.requested_at = now;
    pos.unlock_at = unlock_at;
    pos.claim_window_secs = pool.params.withdrawal_claim_window_secs;
    pool.pending_withdraw_shares = pool.pending_withdraw_shares.checked_add(shares).ok_or(PerpsError::MathOverflow)?;

    emit_event!(LpWithdrawalRequested {
        owner: pos.owner,
        shares,
        value: requested_value,
        nav_redeem: v.nav_redeem,
        lp_shares: pool.lp_shares,
        unlock_at,
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// lp_cancel_withdrawal() (§9.3)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct LpCancelWithdrawal<'info> {
    pub owner: Signer<'info>,

    #[account(mut, seeds = [LpPool::SEED, lp_pool.market.as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        mut,
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[lp_position.class]],
        bump = lp_position.bump,
        has_one = owner
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,
}

/// Clear a withdrawal request (cancelled or paid; an LP claim's fill too).
pub(crate) fn clear_request(pos: &mut LpPosition) {
    pos.pending_shares = 0;
    pos.requested_value = 0;
    pos.requested_at = 0;
    pos.unlock_at = 0;
    pos.claim_window_secs = 0;
}

/// Needs no price; works on a lapsed request. Not while a claim order is
/// pending on it (D57 (8)): the LP would see the price at t* and then keep
/// the shares; execute_lp_order or cancel_expired_lp clears the claim.
pub fn lp_cancel_withdrawal(ctx: Context<LpCancelWithdrawal>) -> Result<()> {
    let pos = &mut ctx.accounts.lp_position;
    require!(pos.pending_shares > 0, PerpsError::NoWithdrawalPending);
    require!(pos.claim_nonce == 0, PerpsError::WithdrawalClaimPending);
    let pool = &mut ctx.accounts.lp_pool;
    let shares = pos.pending_shares;
    pool.pending_withdraw_shares = pool.pending_withdraw_shares.checked_sub(shares).ok_or(PerpsError::BucketUnderflow)?;
    clear_request(pos);
    emit_event!(LpWithdrawalCancelled { owner: pos.owner, shares, lp_shares: pool.lp_shares });
    Ok(())
}

// ---------------------------------------------------------------------------
// lp_withdraw() (§9.4)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct LpWithdraw<'info> {
    pub owner: Signer<'info>,

    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        mut,
        seeds = [LpPosition::SEED, lp_pool.key().as_ref(), owner.key().as_ref(), &[lp_position.class]],
        bump = lp_position.bump,
        has_one = owner
    )]
    pub lp_position: Box<Account<'info, LpPosition>>,

    #[account(seeds = [b"vault", market.key().as_ref()], bump = vault.bump)]
    pub vault: Box<Account<'info, Vault>>,

    #[account(mut, seeds = [b"vault_token", market.key().as_ref()], bump)]
    pub vault_token_account: Box<Account<'info, TokenAccount>>,

    #[account(
        mut,
        constraint = owner_token_account.owner == owner.key(),
        constraint = owner_token_account.mint == market.collateral_mint
    )]
    pub owner_token_account: Box<Account<'info, TokenAccount>>,

    /// CHECK: Pyth price feed, validated by read_price (unused once settled)
    #[account(constraint = pyth_price_feed.key() == market.pyth_price_feed)]
    pub pyth_price_feed: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
}

pub fn lp_withdraw(ctx: Context<LpWithdraw>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let m = &ctx.accounts.market;
    let settled = m.is_settled();
    let pos = &mut ctx.accounts.lp_position;

    // 1–2. Request, delay and claim window. A request a claim order is
    // pending on is that order's to pay or keep (D57 (8))
    require!(pos.pending_shares > 0, PerpsError::NoWithdrawalPending);
    require!(pos.claim_nonce == 0, PerpsError::WithdrawalClaimPending);
    require!(now >= pos.unlock_at, PerpsError::WithdrawalDelayNotElapsed);
    if !settled && pos.claim_window_secs > 0 {
        let p = &ctx.accounts.lp_pool.params;
        let window = pool_math::effective_claim_window_secs(m.session_schedule, pos.claim_window_secs, p.weekend_cap_window_secs, p.lp_reopen_quiet_secs);
        let open = session::open_seconds_between(m.session_schedule, pos.unlock_at, now);
        require!(open as u64 <= window, PerpsError::WithdrawalExpired);
    }

    // 3–5. Mark, gates, valuation
    let pool = &mut ctx.accounts.lp_pool;
    let mark = lp_mark(&ctx.accounts.pyth_price_feed, m, lp_exit_gates(m, &pool.params, now), now)?;
    require!(!pool.adl_required(), PerpsError::PoolAdlPending);
    let v = pool_view(pool, m, mark, now, pool.params.redeem_loss_haircut_bps)?;
    touch_peak(pool, &v, now);
    if !settled {
        require!(
            !pool_math::dd_withdraw_blocked(drawdown_now(pool, &v), pool.params.dd_withdraw_block_bps),
            PerpsError::PoolWithdrawalsBlocked
        );
    }

    // 6–8. Value: losses during the delay, no gains
    let pending = pos.pending_shares;
    let value = pool_math::redeem_value(pending, pool.lp_shares, v.nav_redeem).min(pos.requested_value);
    require!(value <= pool.cash, PerpsError::PoolCashInsufficient);
    if !settled {
        let b_after = (v.nav_redeem - value as i128).max(0) as u128;
        require!(
            pool_math::hard_net_ok(v.net_notional, pool.params.hard_net_bps, b_after),
            PerpsError::PoolCapWouldBreach
        );
        // The capital behind the net cannot leave below the weekend bound
        // (D43): G·net_notional ≤ α·B' with the bound on
        require!(
            !pool.params.weekend_bound_on()
                || pool_math::weekend_cap_ok(v.net_notional, pool.params.g_bps(m), pool.params.weekend_lp_loss_bps, b_after),
            PerpsError::PoolCapWouldBreach
        );
    }

    // 9. Transfer, signed by the vault PDA
    let vt_before = ctx.accounts.vault_token_account.amount;
    let market_key = m.key();
    let vault_seeds = &[b"vault".as_ref(), market_key.as_ref(), &[ctx.accounts.vault.bump]];
    let signer = &[&vault_seeds[..]];
    let cpi = CpiContext::new_with_signer(
        ctx.accounts.token_program.key(),
        Transfer {
            from: ctx.accounts.vault_token_account.to_account_info(),
            to: ctx.accounts.owner_token_account.to_account_info(),
            authority: ctx.accounts.vault.to_account_info(),
        },
        signer,
    );
    token::transfer(cpi, value)?;

    // 10. Effects
    pool.cash = pool.cash.checked_sub(value).ok_or(PerpsError::BucketUnderflow)?;
    pool.lp_shares = pool.lp_shares.checked_sub(pending).ok_or(PerpsError::BucketUnderflow)?;
    pool.pending_withdraw_shares = pool.pending_withdraw_shares.checked_sub(pending).ok_or(PerpsError::BucketUnderflow)?;
    pos.shares = pos.shares.checked_sub(pending).ok_or(PerpsError::BucketUnderflow)?;
    pos.withdrawn_cum = pos.withdrawn_cum.saturating_add(value);
    clear_request(pos);

    // 11.
    let after = vt_before.checked_sub(value).ok_or(PerpsError::VaultInvariantViolated)?;
    assert_backed(pool, m, after)?;
    emit_event!(LpWithdrawn { owner: pos.owner, shares: pending, value, nav_redeem: v.nav_redeem, lp_shares: pool.lp_shares });
    Ok(())
}

// ---------------------------------------------------------------------------
// donate_to_pool(amount) (§10.4)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct DonateToPool<'info> {
    pub donor: Signer<'info>,

    #[account(
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(mut, seeds = [b"vault_token", market.key().as_ref()], bump)]
    pub vault_token_account: Box<Account<'info, TokenAccount>>,

    #[account(mut, constraint = donor_token_account.mint == market.collateral_mint)]
    pub donor_token_account: Box<Account<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
}

/// The recapitalisation path: pays pending bad debt first, vests the rest.
/// No session or oracle gate, and allowed while `adl_required()`.
pub fn donate_to_pool(ctx: Context<DonateToPool>, amount: u64) -> Result<()> {
    require!(amount > 0, PerpsError::InvalidLpAmount);
    require!(ctx.accounts.lp_pool.lp_shares > 0, PerpsError::PoolHasNoLps);
    let now = Clock::get()?.unix_timestamp;

    let vt_before = ctx.accounts.vault_token_account.amount;
    transfer_in(
        ctx.accounts.token_program.to_account_info(),
        ctx.accounts.donor_token_account.to_account_info(),
        ctx.accounts.vault_token_account.to_account_info(),
        ctx.accounts.donor.to_account_info(),
        amount,
    )?;

    let pool = &mut ctx.accounts.lp_pool;
    pool.cash = pool.cash.checked_add(amount).ok_or(PerpsError::MathOverflow)?;
    pool.donated_cum = pool.donated_cum.saturating_add(amount);
    let recovered = recover_pending(pool, amount);
    let vested = amount - recovered;
    add_vesting(pool, vested, now)?;

    let after = vt_before.checked_add(amount).ok_or(PerpsError::MathOverflow)?;
    assert_backed(pool, &ctx.accounts.market, after)?;
    emit_event!(PoolDonated { donor: ctx.accounts.donor.key(), amount, recovered, vested });
    Ok(())
}

// ---------------------------------------------------------------------------
// sweep_insurance_excess() (§10.1)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct SweepInsuranceExcess<'info> {
    pub signer: Signer<'info>,

    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,
}

/// Insurance above `insurance_target` (or, settled with no open positions,
/// the whole fund) moves to LP cash: pending bad debt first, the rest vests.
pub fn sweep_insurance_excess(ctx: Context<SweepInsuranceExcess>) -> Result<()> {
    let m = &mut ctx.accounts.market;
    let pool = &mut ctx.accounts.lp_pool;
    require!(pool.lp_shares > 0, PerpsError::PoolHasNoLps);
    let x = if m.is_settled() && pool.open_positions == 0 {
        m.insurance_fund
    } else {
        m.insurance_fund.saturating_sub(pool.params.insurance_target)
    };
    require!(x > 0, PerpsError::NothingToSweep);
    let now = Clock::get()?.unix_timestamp;

    m.insurance_fund = m.insurance_fund.checked_sub(x).ok_or(PerpsError::BucketUnderflow)?;
    pool.cash = pool.cash.checked_add(x).ok_or(PerpsError::MathOverflow)?;
    let recovered = recover_pending(pool, x);
    let vested = x - recovered;
    add_vesting(pool, vested, now)?;

    emit_event!(InsuranceSwept { amount: x, recovered, vested });
    Ok(())
}

// ---------------------------------------------------------------------------
// close_settled_position() (§10.5, D19)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct CloseSettledPosition<'info> {
    pub signer: Signer<'info>,

    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
        constraint = market.is_settled() @ PerpsError::MarketNotSettled
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,

    #[account(
        mut,
        constraint = position.market == market.key(),
        constraint = position.status == PositionStatus::Open @ PerpsError::PositionAlreadyClosed
    )]
    pub position: Box<Account<'info, Position>>,

    /// CHECK: only its address is used, to derive the owner's UserAccount
    #[account(address = position.owner)]
    pub position_owner: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"user", position_owner.key().as_ref(), market.key().as_ref()],
        bump = user_account.bump,
        constraint = user_account.owner == position_owner.key()
    )]
    pub user_account: Box<Account<'info, UserAccount>>,
}

/// Anyone may close any position of a settled market at the settlement
/// price. The equity goes to the owner's free collateral, so the bucket step
/// is zero-sum and no token account is needed; a deficit goes through the
/// waterfall; a winner is paid from cash (close losers first). A position
/// with a pending close order closes here too: close_apply clears its
/// `close_order_nonce`, and the order then resolves in execute_order or
/// cancel_expired with no price and no fee (D57).
pub fn close_settled_position(ctx: Context<CloseSettledPosition>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let position_key = ctx.accounts.position.key();
    let a = ctx.accounts;
    let price = a.market.settlement_price;
    let o = settle_close(&mut a.market, &mut a.lp_pool, &mut a.position, &mut a.user_account, position_key, price, price, now, now, None)?;
    credit_free(&mut a.user_account, &mut a.lp_pool, o.payout)?;

    msg!("Position closed: PnL={}, Funding={}, Fee={}, Settlement={}", o.pnl, o.funding, o.fee, o.payout);
    emit_event!(PositionClosed {
        position: position_key,
        owner: a.position.owner,
        mark: price,
        exec_price: price,
        pnl: o.pnl,
        funding: o.funding,
        solvency_hc: o.solvency_hc,
        bad_debt_hc: o.bad_debt_hc,
        fee: o.fee,
        referral_paid: o.referral_paid,
        payout: o.payout,
        deficit: o.deficit,
        settled_close: true,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600;
    /// Sun 2026-11-15 18:00 ET.
    const SUNDAY_OPEN: i64 = 1_794_783_600;
    /// Fri 2026-11-13 17:00 ET.
    const FRIDAY_CLOSE: i64 = 1_794_607_200;

    fn market() -> Market {
        Market { session_schedule: session::SCHEDULE_CME_GLOBEX, funding_interval: HOUR, ..Default::default() }
    }

    fn params() -> PoolParams {
        PoolParams { lp_reopen_quiet_secs: 1_800, weekend_cap_window_secs: 7_200, profit_close_quiet_secs: 300, ..PoolParams::neutral() }
    }

    /// The gates at `t` with funding cranked at `t` (`fresh`) or an
    /// interval of open time before it.
    fn gates(f: fn(&Market, &PoolParams, i64) -> core::result::Result<(), LpGate>, m: &Market, t: i64, fresh: bool) -> core::result::Result<(), LpGate> {
        let m = Market { last_funding_time: if fresh { t } else { t - HOUR }, ..m.clone() };
        f(&m, &params(), t)
    }

    /// Each LP time gate refuses from its own trigger at `t`, at its edge,
    /// as today's error; an order's execution evaluates them at its t*.
    #[test]
    fn lp_gates_give_their_reason_at_t() {
        let m = market();
        for f in [lp_deposit_gates, lp_exit_gates] {
            // Q: the reopen quiet time, on Sunday and after the daily break
            assert_eq!(gates(f, &m, SUNDAY_OPEN + 1_799, true), Err(LpGate::ReopenQuiet));
            assert_eq!(gates(f, &m, SUNDAY_OPEN + 1_800, true), Ok(()));
            assert_eq!(gates(f, &m, SUNDAY_OPEN + 24 * HOUR + 1_799, true), Err(LpGate::ReopenQuiet));
            // Closed in the weekend and in the daily break
            assert_eq!(gates(f, &m, FRIDAY_CLOSE + HOUR, true), Err(LpGate::SessionClosed));
            assert_eq!(gates(f, &m, SUNDAY_OPEN + 23 * HOUR + 1, true), Err(LpGate::SessionClosed));
            // Funding a full interval behind; a crank after t counts as current
            assert_eq!(gates(f, &m, SUNDAY_OPEN + 3 * HOUR, false), Err(LpGate::FundingStale));
            let cranked_later = Market { last_funding_time: SUNDAY_OPEN + 3 * HOUR + 30, ..m.clone() };
            assert_eq!(f(&cranked_later, &params(), SUNDAY_OPEN + 3 * HOUR), Ok(()));
        }
        // W, exits only: the two hours before the weekly close
        let w = FRIDAY_CLOSE - 7_200;
        assert_eq!(gates(lp_exit_gates, &m, w, true), Err(LpGate::PreCloseWindow));
        assert_eq!(gates(lp_exit_gates, &m, w - 1, true), Ok(()));
        assert_eq!(gates(lp_deposit_gates, &m, w, true), Ok(()));
        // Settled: only the settled quiet time (D41), max(300, 1_800) s
        let settled = Market { settlement_price: 1, settled_at: FRIDAY_CLOSE + HOUR, ..m.clone() };
        assert_eq!(lp_exit_gates(&settled, &params(), FRIDAY_CLOSE + HOUR + 1_799), Err(LpGate::SettledQuiet));
        assert_eq!(lp_exit_gates(&settled, &params(), FRIDAY_CLOSE + HOUR + 1_800), Ok(()));

        let code = |e: PerpsError| u32::from(e);
        for (g, e) in [
            (LpGate::SessionClosed, PerpsError::MarketClosed),
            (LpGate::PreCloseWindow, PerpsError::LpFlowWindowClosed),
            (LpGate::ReopenQuiet, PerpsError::LpFlowWindowClosed),
            (LpGate::FundingStale, PerpsError::FundingStale),
            (LpGate::SettledQuiet, PerpsError::LpFlowWindowClosed),
        ] {
            assert_eq!(code(g.to_error()), code(e), "{:?}", g);
        }
    }

    /// credit_free moves a payout into free collateral on both sides of
    /// the ledger.
    #[test]
    fn credit_free_keeps_the_ledger() {
        let mut user = UserAccount { collateral_balance: 5, ..Default::default() };
        let mut pool = LpPool { free_collateral: 12, ..Default::default() };
        credit_free(&mut user, &mut pool, 30).unwrap();
        assert_eq!((user.collateral_balance, pool.free_collateral), (35, 42));
        assert!(credit_free(&mut user, &mut pool, u64::MAX).is_err());
    }
}
