use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::instructions::house_open::{house_open_apply, house_open_check, open_gates, CollateralLimit, DebitFrom, OpenRequest};
use crate::instructions::update_funding::crank_funding;
use crate::events::PositionOpened;
use crate::oracle::{read_price_at, MAX_PRICE_AGE_SECS};
use crate::state::{side_u8, touch_peak, ExecutionSource, LpPool, Market, Peak, Position, Side, UserAccount};

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct OpenPositionParams {
    pub side: u8,           // 0 = Long, 1 = Short
    pub size: u64,          // Position size in base units
    pub leverage: u32,      // Leverage (3 decimals: 10x = 10_000)
    // docs/lp-pool.md §4.4 (appended): worst acceptable execution price; 0 = no bound
    pub acceptable_price: u64,
}

#[derive(Accounts)]
#[instruction(params: OpenPositionParams)]
pub struct OpenPosition<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        mut,
        seeds = [b"user", owner.key().as_ref(), market.key().as_ref()],
        bump = user_account.bump,
        constraint = user_account.owner == owner.key()
    )]
    pub user_account: Box<Account<'info, UserAccount>>,

    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
        constraint = !market.is_paused @ PerpsError::MarketPaused
    )]
    pub market: Box<Account<'info, Market>>,

    #[account(
        init,
        payer = owner,
        space = Position::LEN,
        seeds = [b"position", owner.key().as_ref(), market.key().as_ref(), &market.total_positions.to_le_bytes()],
        bump
    )]
    pub position: Box<Account<'info, Position>>,

    /// CHECK: Pyth price feed, validated below
    #[account(constraint = pyth_price_feed.key() == market.pyth_price_feed)]
    pub pyth_price_feed: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,

    // docs/lp-pool.md §4.4 (account 7): the house is the pool
    #[account(mut, seeds = [LpPool::SEED, market.key().as_ref()], bump = lp_pool.bump)]
    pub lp_pool: Box<Account<'info, LpPool>>,
}

pub fn handler(ctx: Context<OpenPosition>, params: OpenPositionParams) -> Result<()> {
    let bump = ctx.bumps.position;
    let a = ctx.accounts;

    // 1. Validate leverage, session, size and side. The rule time is the
    // clock: an open fills at once (docs/lp-pool.md D57)
    let current_time = Clock::get()?.unix_timestamp;
    open_gates(&a.market, params.leverage, current_time).map_err(|x| error!(x.to_error()))?;
    require!(params.size > 0, PerpsError::PositionTooSmall);
    let side = match params.side {
        0 => Side::Long,
        1 => Side::Short,
        _ => return Err(PerpsError::InvalidPositionSide.into()),
    };

    // 2. Validated oracle price (staleness, confidence, floor), 6 decimals,
    // and the publish time of its update: the position's last fill, which
    // a liquidation's price may not predate (D57 (2))
    let (oracle_price, publish_time) = read_price_at(&a.pyth_price_feed, &a.market, current_time, MAX_PRICE_AGE_SECS)?;
    // Funding due is charged before the position takes its basis (D40)
    crank_funding(&mut a.market, oracle_price, current_time);

    // 3–8. OI cap and LPs, execution price, margin, fee, the free balance,
    // pool caps: decided before anything is written. Every cap is judged on
    // cap option A's worst case, the pending orders' reservations included
    // (D57 (1)): this open never takes headroom a pending order holds
    let req = OpenRequest {
        side,
        size: params.size,
        leverage: params.leverage,
        acceptable_price: params.acceptable_price,
        limit: CollateralLimit::Balance(a.user_account.collateral_balance),
        open_fee_bps: a.lp_pool.params.open_fee_bps,
        exposure_caps: true,
    };
    let house = a.user_account.house_with_pending().ok_or(PerpsError::MathOverflow)?;
    let (q, v) = house_open_check(
        &a.market, &a.lp_pool, &a.lp_pool.params, house, &req, oracle_price, oracle_price,
        current_time, current_time, Peak::of(&a.lp_pool),
    )?
    .map_err(|x| error!(x.to_error()))?;

    // 9. Effects: the drawdown peak, then the buckets, aggregates and OI
    touch_peak(&mut a.lp_pool, &v, current_time);
    house_open_apply(&mut a.market, &mut a.lp_pool, &mut a.user_account, side, params.size, &q, DebitFrom::Balance)?;

    // Initialize position (init_open also sets opened_price = exec, docs/lp-pool.md §1.1)
    let market_key = a.market.key();
    a.position.init_open(
        a.owner.key(),
        market_key,
        side,
        params.size,
        q.margin,
        q.exec,
        params.leverage,
        a.market.cumulative_funding,
        current_time,
        publish_time,
        ExecutionSource::OrderBook,
        bump,
    );

    let market = &mut a.market;
    market.total_positions = market.total_positions.checked_add(1).ok_or(PerpsError::MathOverflow)?;
    market.total_trades = market.total_trades.checked_add(1).ok_or(PerpsError::MathOverflow)?;
    let user_account = &mut a.user_account;
    user_account.total_positions = user_account.total_positions.checked_add(1).ok_or(PerpsError::MathOverflow)?;
    user_account.total_trades = user_account.total_trades.checked_add(1).ok_or(PerpsError::MathOverflow)?;

    msg!(
        "Position opened: {} {} @ {} with {}x leverage",
        if side == Side::Long { "LONG" } else { "SHORT" },
        params.size,
        q.exec,
        params.leverage / 1000
    );
    let net_after = market.long_open_interest as i128 - market.short_open_interest as i128;
    emit_event!(PositionOpened {
        position: a.position.key(),
        owner: a.owner.key(),
        side: side_u8(side),
        size: params.size,
        oracle: oracle_price,
        exec_price: q.exec,
        collateral: q.margin,
        open_fee: q.fee,
        net_after,
        nav_redeem: v.nav_redeem,
    });

    Ok(())
}
