//! Delayed open orders (docs/lp-pool.md D57) end to end on the shared
//! harness: commit_order, execute_order's open branch and cancel_expired.
//!
//! - commit reserves `max_collateral` + the open fee on the order's notional
//!   bound + the keeper fee, creates the `Opening` Position at
//!   `[b"oposition", owner, market, nonce]` and anchors t* on the later of
//!   the clock and the pinned publish time;
//! - execute fills only at the update whose window holds t*, totally: every
//!   outcome past the deadline, readiness and update checks closes the
//!   order, and nothing the owner does can make it revert;
//! - the keeper fee is charged on fills and on the misses the trader caused,
//!   never on others' (D57 (5));
//! - cap option A (D57 (1)): the OI, net, weekend and per-account caps bind
//!   at commit, with reservations that venue fills, immediate opens and
//!   later commits respect; execution re-checks only the freezes;
//! - a reservation costs what it reserves: commit refuses bounds that could
//!   not fill near the pinned price;
//! - the fill is decided under the pool terms the commit snapshotted (D57
//!   (13)): no params proposal applied and no peak touched afterwards moves
//!   it;
//! - a pause or settlement cancels pending opens with no fee, and
//!   cancel_expired takes over at the deadline, never before.
//!
//! The harness's bucket watcher checks, after every transaction, that the
//! reserves and the pending OI, net and house-notional reservations equal
//! the sums over the live orders (support/market_env.rs).

use crate::support::*;
use anchor_lang::error::ErrorCode as AnchorError;
use perps_core::errors::PerpsError;
use perps_core::events::{OrderCommitted, PositionOpened};
use perps_core::instructions::{MarketConfigParams, VenueFillParams};
use perps_core::pool_math;
use perps_core::pyth_push::{push_feed_address, PYTH_PUSH_ORACLE_PRO, PYTH_RECEIVER_PRO};
use perps_core::pyth_receiver::PriceUpdateV2View;
use perps_core::state::{
    venue_margin, LpPool, OrderKind, Peak, PendingOrder, PoolParams, Position, PositionStatus, Side, DEFAULT_KEEPER_FEE,
    EXEC_GRACE_SECS,
};

const KEEPER_FEE: u64 = DEFAULT_KEEPER_FEE;
const WINDOW: i64 = 30;
const DELAY: i64 = 3;
const LONG: u8 = 0;
const SHORT: u8 = 1;

fn perr(e: PerpsError) -> u32 {
    perps_err(e)
}

/// Neutral params with a 5 bps open fee.
fn fees() -> PoolParams {
    PoolParams { open_fee_bps: 5, ..PoolParams::neutral() }
}

/// `fees()` with skew pricing: 0.02% of premium per 1,000 contracts.
fn skewed() -> PoolParams {
    PoolParams { skew_scale: 2_500_000_000_000, max_impact_bps: 100, ..fees() }
}

/// A market on `params`, alice with $20,000 deposited, and a keeper with a
/// UserAccount and nothing in it.
async fn setup(params: PoolParams) -> (Base, Trader, Trader) {
    let mut base = start_with(ProgramTest::default(), params).await;
    let alice = trader(&mut base, 20_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    (base, alice, keeper)
}

/// What commit reserves: `max_collateral` + the open fee on the bound + the
/// keeper fee.
fn reserve_for(side: u8, size: u64, acceptable: u64, max_collateral: u64, leverage: u32, open_fee_bps: u16) -> u64 {
    let bound = pool_math::open_notional_bound(side == LONG, size, acceptable, max_collateral, leverage).unwrap();
    max_collateral + pool_math::open_fee_reserve(bound, open_fee_bps).unwrap() + KEEPER_FEE
}

async fn position(base: &mut Base, p: Pubkey) -> Position {
    load(base, p).await
}

async fn balance(base: &mut Base, t: &Trader) -> u64 {
    user(base, &t.key()).await.collateral_balance
}

/// The pinned price, published at `publish` (prev = publish); the clock stays.
async fn price_at(base: &mut Base, dollars: f64, publish: i64) {
    set_price_raw(base, pyth_dollars(dollars), 0, publish).await;
}

/// The pinned account restamped as `order`'s qualifying update at `dollars`.
async fn qualify_at(base: &mut Base, order: Pubkey, dollars: f64) {
    let o = load_order(base, order).await;
    price_at(base, dollars, o.target_time).await;
}

fn commit_err(r: Result<Pubkey, BanksClientError>) -> u32 {
    custom_error(r.map(|_| ()))
}

/// The data and lamports of `keys`, to show a refused transaction changed nothing.
async fn snapshot(base: &mut Base, keys: &[Pubkey]) -> Vec<Option<(u64, Vec<u8>)>> {
    let mut out = Vec::new();
    for &k in keys {
        out.push(raw(base, k).await.map(|a| (a.lamports, a.data)));
    }
    out
}

/// Execute `order` with whatever the pinned account holds, at the clock as it is.
async fn execute_now(base: &mut Base, keeper: &Trader, order: Pubkey) -> Result<Outcome, BanksClientError> {
    let o = load_order(base, order).await;
    let ix = execute_order_ix(base, &keeper.key(), order, &o, base.oracle, keeper.key() != o.owner);
    Ok(outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await?))
}

async fn cancel(base: &mut Base, signer: &Trader, order: Pubkey) -> Result<Outcome, BanksClientError> {
    let o = load_order(base, order).await;
    let ix = cancel_expired_ix(base, &signer.key(), order, &o);
    Ok(outcome_in(&send_logs(&mut base.ctx, &[ix], &[&signer.kp]).await?))
}

/// Rent of an order and of a Position.
async fn rents(base: &mut Base) -> (u64, u64) {
    let r = base.ctx.banks_client.get_rent().await.unwrap();
    (r.minimum_balance(PendingOrder::LEN), r.minimum_balance(Position::LEN))
}

/// Before execute: bad debt waits for ADL.
fn adl_pending(p: &mut LpPool) {
    p.pending_bad_debt_short = 1;
}

/// The pinned push account of a Receiver market at `dollars`, published at
/// `t`; the clock stays.
async fn pin_receiver_price(base: &mut Base, dollars: f64, t: i64) {
    let oracle = base.oracle;
    let view = PriceUpdateV2View::new(OIL_FEED_ID, pyth_dollars(dollars), 0, -8, t);
    base.ctx.set_account(&oracle, &AccountSharedData::from(feed_account(view.to_bytes(), PYTH_RECEIVER_PRO)));
}

// ---------------------------------------------------------------------------
// Commit
// ---------------------------------------------------------------------------

/// The reserve (including a short filled far above its bound, where the fee
/// at the bound would under-cover the fill's), the `Opening` Position and
/// its rent, the nonce, t* with the clock ahead of, equal to and behind the
/// pinned feed, the deadline and the reservations.
#[tokio::test]
async fn commit_effects_and_anchor() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let market_key = base.market;
    let t_c = now(&mut base).await;
    let lamports0 = lamports(&mut base, alice.key()).await;

    // 100 long at 10x, A = $75.50, max $800: the bound is min($7,550, $8,000)
    let (size, a, maxc, lev) = (100 * CONTRACT, usd(75.5), 800 * USDC, 10_000);
    let (ix, order) = commit_ix(&mut base, &alice.key(), LONG, size, lev, a, maxc).await;
    assert_eq!(order, order_pda(&alice.key(), &market_key, 1));
    let ev: Vec<OrderCommitted> = send_events(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap();
    let reserved = 800 * USDC + 3_775_000 + KEEPER_FEE;
    assert_eq!(reserved, reserve_for(LONG, size, a, maxc, lev, 5));

    let o = load_order(&mut base, order).await;
    let pos_key = order_position_pda(&alice.key(), &market_key, 1);
    let m = market(&mut base).await;
    assert_eq!((o.owner, o.market, o.kind, o.side as u8, o.nonce), (alice.key(), market_key, OrderKind::Open, LONG, 1));
    assert_eq!((o.size, o.leverage, o.position, o.acceptable_price, o.max_collateral), (size, lev, pos_key, a, maxc));
    assert_eq!((o.reserved, o.keeper_fee, o.open_fee_bps, o.min_shares_out), (reserved, KEEPER_FEE, 5, 0));
    assert_eq!((o.feed_id, o.oracle_program, o.referrer), (m.pyth_feed_id, m.oracle_program, Pubkey::default()));
    // The clock equals the pinned publish time (start's set_time)
    assert_eq!((o.anchor_publish_time, o.committed_at, o.target_time), (t_c, t_c, t_c + DELAY));
    assert_eq!(o.exec_deadline, t_c + DELAY + WINDOW + EXEC_GRACE_SECS);
    assert_eq!(o.bump, Pubkey::find_program_address(&[PendingOrder::SEED, alice.key().as_ref(), market_key.as_ref(), &1u64.to_le_bytes()], &perps_core::ID).1);
    assert_eq!(ev.len(), 1);
    let e = &ev[0];
    assert_eq!((e.order, e.owner, e.market, e.position, e.nonce, e.kind, e.side), (order, alice.key(), market_key, pos_key, 1, 0, LONG));
    assert_eq!((e.size, e.leverage, e.acceptable_price, e.max_collateral, e.min_shares_out), (size, lev, a, maxc, 0));
    assert_eq!((e.reserved, e.keeper_fee, e.anchor_publish_time, e.committed_at), (reserved, KEEPER_FEE, t_c, t_c));
    assert_eq!((e.target_time, e.exec_deadline), (o.target_time, o.exec_deadline));

    // The Opening Position holds nothing; the owner paid both rents
    let p = position(&mut base, pos_key).await;
    assert!(p.status == PositionStatus::Opening);
    assert_eq!((p.owner, p.market, p.side as u8, p.leverage), (alice.key(), market_key, LONG, lev));
    assert_eq!((p.size, p.collateral, p.entry_price, p.opened_at, p.last_fill_publish_time), (0, 0, 0, 0, 0));
    assert_eq!(p.bump, Pubkey::find_program_address(&[b"oposition", alice.key().as_ref(), market_key.as_ref(), &1u64.to_le_bytes()], &perps_core::ID).1);
    let (order_rent, position_rent) = rents(&mut base).await;
    assert_eq!(lamports0 - lamports(&mut base, alice.key()).await, order_rent + position_rent);

    // The reserve left the free balance; the reservations are the order's
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.collateral_balance, u.reserved_collateral, u.order_nonce), (20_000 * USDC - reserved, reserved, 1));
    assert_eq!((u.pending_house_notional, u.house_entry_notional), (7_550 * USDC, 0));
    assert_eq!((m.pending_long_oi, m.pending_buy_size, m.pending_short_oi, m.pending_sell_size), (size, size, 0, 0));
    assert_eq!((m.long_open_interest, m.total_positions), (0, 0));
    assert_eq!(pool(&mut base).await.free_collateral, 20_000 * USDC);

    // t* anchors on the later of the clock and the pinned publish time
    for (what, clock, publish, t_star) in [
        ("clock ahead of the feed", t_c + 100, t_c + 90, t_c + 103),
        ("clock equal to the feed", t_c + 200, t_c + 200, t_c + 203),
        ("clock behind the feed", t_c + 300, t_c + 302, t_c + 305),
    ] {
        set_clock(&mut base, clock).await;
        price_at(&mut base, 75.0, publish).await;
        let order = commit_open(&mut base, &alice, LONG, CONTRACT, lev, a, 10 * USDC).await.unwrap();
        let o = load_order(&mut base, order).await;
        assert_eq!((o.committed_at, o.anchor_publish_time, o.target_time), (clock, publish, t_star), "{}", what);
        assert_eq!(o.exec_deadline, t_star + WINDOW + EXEC_GRACE_SECS, "{}", what);
    }
    assert_eq!(user(&mut base, &alice.key()).await.order_nonce, 4);

    // A short filled far above its bound: 100 at 5x with A = $70, filled at
    // $75 with exactly the margin there ($1,500). The fee on the bound
    // ($1,500·5 = $7,500 of notional) is the fill's $3.75, where the fee at
    // A ($3.50) would fall short; the refund is exactly 0
    set_time(&mut base, t_c + 400).await;
    let short = commit_open(&mut base, &alice, SHORT, size, 5_000, usd(70.0), 1_500 * USDC).await.unwrap();
    let reserved = reserve_for(SHORT, size, usd(70.0), 1_500 * USDC, 5_000, 5);
    assert_eq!(reserved, 1_500 * USDC + 3_750_000 + KEEPER_FEE);
    assert_eq!(load_order(&mut base, short).await.reserved, reserved);
    let free = balance(&mut base, &alice).await;
    let e = execute_at(&mut base, &keeper, short).await.filled();
    assert_eq!((e.exec_price, e.keeper_fee, e.refund), (75 * USDC, KEEPER_FEE, 0));
    let p = position(&mut base, e.position).await;
    assert_eq!((p.collateral, p.size, p.entry_price), (1_500 * USDC, size, 75 * USDC));
    assert_eq!(balance(&mut base, &alice).await, free);
    assert_eq!(balance(&mut base, &keeper).await, KEEPER_FEE);
    assert_buckets(&mut base).await;
}

/// Every refusal of commit, each leaving the user and the market as they
/// were; then pause, sessions, leverage at t* and at the deadline,
/// settlement, and a pool with no LPs.
#[tokio::test]
async fn commit_refusals() {
    let mut base = start_with(ProgramTest::default(), fees()).await;
    let alice = trader(&mut base, 2_000 * USDC).await;
    let (user_key, market_key) = (alice.user, base.market);
    let cases: Vec<(&str, perps_core::instructions::CommitOrderParams, u32)> = vec![
        ("bad side", open_params(1, 2, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC), perr(PerpsError::InvalidPositionSide)),
        ("size 0", open_params(1, LONG, 0, 10_000, usd(76.0), 100 * USDC), perr(PerpsError::PositionTooSmall)),
        ("leverage 0", open_params(1, LONG, 10 * CONTRACT, 0, usd(76.0), 100 * USDC), perr(PerpsError::ExcessiveLeverage)),
        ("above max_leverage", open_params(1, LONG, 10 * CONTRACT, 20_001, usd(76.0), 100 * USDC), perr(PerpsError::ExcessiveLeverage)),
        // 10% initial margin allows 10x, not 10.001x
        ("above the initial margin at t*", open_params(1, LONG, 10 * CONTRACT, 10_001, usd(76.0), 100 * USDC), perr(PerpsError::ExcessiveLeverage)),
        ("no price bound", open_params(1, LONG, 10 * CONTRACT, 10_000, 0, 100 * USDC), perr(PerpsError::PriceBoundRequired)),
        ("no margin bound", open_params(1, LONG, 10 * CONTRACT, 10_000, usd(76.0), 0), perr(PerpsError::InvalidOrderParams)),
        ("over max_open_interest", open_params(1, LONG, 1_000_000 * CONTRACT + 1, 10_000, usd(76.0), 100 * USDC), perr(PerpsError::OpenInterestCapExceeded)),
        ("a long with no notional at its bound", open_params(1, LONG, 1, 10_000, 1, 100 * USDC), perr(PerpsError::PositionTooSmall)),
        // 10 short at A = $75 and 10x need $75 at A, the least a fill needs
        ("short max_collateral below the margin at A", open_params(1, SHORT, 10 * CONTRACT, 10_000, usd(75.0), 75 * USDC - 1), perr(PerpsError::MaxCollateralExceeded)),
        ("reserve above the free balance", open_params(1, LONG, 10 * CONTRACT, 10_000, usd(76.0), 2_000 * USDC), perr(PerpsError::InsufficientCollateral)),
        ("stale nonce", open_params(0, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC), perr(PerpsError::OrderNonceMismatch)),
        ("skipped nonce", open_params(2, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC), perr(PerpsError::OrderNonceMismatch)),
    ];
    for (what, params, want) in cases {
        let before = snapshot(&mut base, &[user_key, market_key]).await;
        let ix = commit_order_ix(&base, &alice.key(), params);
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), want, "{}", what);
        assert_eq!(snapshot(&mut base, &[user_key, market_key]).await, before, "{}", what);
    }
    // The short's bound itself is accepted, and the order commits at nonce 1
    let ix = commit_order_ix(&base, &alice.key(), open_params(1, SHORT, 10 * CONTRACT, 10_000, usd(75.0), 75 * USDC));
    send(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap();
    let mut nonce = 2;

    // Nonce 1 again while its order is live (a client that read a stale
    // order_nonce): Anchor creates the init accounts before it checks the
    // nonce, so the system program refuses the existing order PDA first,
    // AccountAlreadyInUse (Custom(0) at instruction 0), not
    // OrderNonceMismatch; nothing changes
    let before = snapshot(&mut base, &[user_key, market_key]).await;
    let ix = commit_order_ix(&base, &alice.key(), open_params(1, SHORT, 10 * CONTRACT, 10_000, usd(75.0), 75 * USDC));
    let err = send(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap_err().unwrap();
    assert_eq!(err, TransactionError::InstructionError(0, InstructionError::Custom(0)));
    assert_eq!(snapshot(&mut base, &[user_key, market_key]).await, before);

    // Not the pinned account
    let mut ix = commit_order_ix(&base, &alice.key(), open_params(nonce, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC));
    ix.accounts[4].pubkey = Pubkey::new_unique();
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::InvalidOracleAccount));

    // ClockBehindFeed: the pinned feed min_delay + 1 ahead of the clock is
    // refused, min_delay ahead accepted (t* = p_c + min_delay)
    let t = now(&mut base).await;
    price_at(&mut base, 75.0, t + DELAY + 1).await;
    let ix = commit_order_ix(&base, &alice.key(), open_params(nonce, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC));
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::ClockBehindFeed));
    price_at(&mut base, 75.0, t + DELAY).await;
    let ok = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    assert_eq!(load_order(&mut base, ok).await.target_time, t + 2 * DELAY);
    nonce += 1;
    set_time(&mut base, t + 10).await;

    // Paused, then unpaused
    let guardian = base.guardian.insecure_clone();
    pause(&mut base, &guardian).await.unwrap();
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await), perr(PerpsError::MarketPaused));
    configure(&mut base, MarketConfigParams::default()).await.unwrap();
    commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await.unwrap();
    nonce += 1;

    // Sessions: closed at the clock, then open at the clock but not at t*
    configure(&mut base, cme_config()).await.unwrap();
    set_time(&mut base, SATURDAY).await;
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await), perr(PerpsError::MarketClosed));
    set_time(&mut base, FRIDAY_CLOSE - DELAY).await;
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await), perr(PerpsError::MarketClosed));
    set_time(&mut base, FRIDAY_CLOSE - DELAY - 1).await;
    commit_open(&mut base, &alice, LONG, CONTRACT, 5_000, usd(76.0), 20 * USDC).await.unwrap();
    nonce += 1;

    // Leverage under the weekend initial margin (20% from 2 h before the
    // close): at t*, then at the deadline only, then at neither
    let window_start = FRIDAY_CLOSE - 7_200;
    for (clock, ten_x_ok) in [
        (window_start - DELAY, false),
        (window_start - DELAY - WINDOW - EXEC_GRACE_SECS, false),
        (window_start - DELAY - WINDOW - EXEC_GRACE_SECS - 1, true),
    ] {
        set_time(&mut base, clock).await;
        let r = commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await;
        if ten_x_ok {
            r.unwrap();
            nonce += 1;
        } else {
            assert_eq!(commit_err(r), perr(PerpsError::ExcessiveLeverage), "{}", clock);
            commit_open(&mut base, &alice, LONG, CONTRACT, 5_000, usd(76.0), 20 * USDC).await.unwrap();
            nonce += 1;
        }
    }
    // `nonce` is the next one
    assert_eq!(user(&mut base, &alice.key()).await.order_nonce, nonce - 1);

    // Settled (and so paused): MarketSettled
    set_time(&mut base, WEDNESDAY + 7 * 86_400).await;
    settle(&mut base, 75 * USDC).await.unwrap();
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, CONTRACT, 5_000, usd(76.0), 20 * USDC).await), perr(PerpsError::MarketSettled));

    // No LPs yet
    let mut empty = start_seeded(ProgramTest::default(), fees(), 0).await;
    let bob = trader(&mut empty, 1_000 * USDC).await;
    assert_eq!(commit_err(commit_open(&mut empty, &bob, LONG, CONTRACT, 5_000, usd(76.0), 20 * USDC).await), perr(PerpsError::PoolHasNoLps));
}

/// Review finding: an order whose bounds could not fill near the pinned
/// price (a long bound of $0.000001, a margin bound of one base unit) held
/// its whole size of the OI and net reservations for the keeper fee, or for
/// nothing when its owner executed it and re-committed in one transaction.
/// Commit now refuses it (`ORDER_BAND_BPS`, 10%): a long's price bound more
/// than 10% under the pinned price or a short's more than 10% over
/// (SlippageExceeded), a notional bound under 90% of the size's notional at
/// the pinned price (MaxCollateralExceeded). Each refusal leaves the user
/// and the market as they were, and nothing blocks the next trader. The
/// cheapest order that reserves the whole cap posts 90% of the margin a
/// position of that size posts. The same holds for the net cap in both
/// directions.
#[tokio::test]
async fn a_reservation_costs_what_it_reserves() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let mallory = trader(&mut base, 10_000 * USDC).await;
    configure(&mut base, MarketConfigParams { max_open_interest: 1_000 * CONTRACT, ..Default::default() }).await.unwrap();
    let (user_key, market_key) = (mallory.user, base.market);
    // 1,000 at 10x and the pinned $75: $75,000 of notional, $7,500 of margin
    let size = 1_000 * CONTRACT;
    let slip = perr(PerpsError::SlippageExceeded);
    let maxc_err = perr(PerpsError::MaxCollateralExceeded);
    let cases: Vec<(&str, u8, u64, u64, u32)> = vec![
        ("a long bound of $0.000001 and one unit", LONG, 1, 1, slip),
        ("a long bound under $67.50", LONG, 67_499_999, 7_500 * USDC, slip),
        ("a long margin bound under 90%", LONG, usd(76.0), 6_750 * USDC - 1, maxc_err),
        ("a short bound over $82.50", SHORT, 82_500_001, 9_000 * USDC, slip),
        // Covers the margin at its own bound (ceil(N_A·1000/lev) = 100 units)
        ("a short bound of $0.000001 and 130 units", SHORT, 1, 130, maxc_err),
        ("a short margin bound under 90%", SHORT, usd(74.0), 6_750 * USDC - 1, maxc_err),
    ];
    for (what, side, a, maxc, want) in cases {
        let before = snapshot(&mut base, &[user_key, market_key]).await;
        assert_eq!(commit_err(commit_open(&mut base, &mallory, side, size, 10_000, a, maxc).await), want, "{}", what);
        assert_eq!(snapshot(&mut base, &[user_key, market_key]).await, before, "{}", what);
    }
    // Nothing was reserved: alice commits and opens at once
    let m = market(&mut base).await;
    assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size), (0, 0, 0, 0));
    let first = commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await.unwrap();
    let (ix, _) = open_ix(&mut base, &alice.key(), LONG, CONTRACT, 10_000).await;
    send(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap();
    execute_at(&mut base, &keeper, first).await.filled();

    // At the band's edges: a long bound of $67.50 with $6,742.50 of margin
    // bound on the 998 contracts left holds them, and costs 90% of their margin
    let left = 998 * CONTRACT;
    let edge = commit_open(&mut base, &mallory, LONG, left, 10_000, 67_500_000, 6_736_500 * 1_000).await.unwrap();
    let o = load_order(&mut base, edge).await;
    assert_eq!(o.open_bound(), Some(67_365_000 * 1_000));
    assert!(o.reserved >= 6_736_500 * 1_000 + KEEPER_FEE, "{}", o.reserved);
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, CONTRACT, 10_000, usd(76.0), 10 * USDC).await), perr(PerpsError::OpenInterestCapExceeded));
    // It misses at $75 (its bound is $67.50), the trader's miss: the keeper fee
    let e = execute_at(&mut base, &keeper, edge).await.not_filled();
    assert_eq!((e.reason, e.keeper_fee), (slip, KEEPER_FEE));
    // A short bound of $82.50 at the edge, its margin bound covering the margin there
    let short = commit_open(&mut base, &mallory, SHORT, size, 10_000, 82_500_000, 8_250 * USDC).await.unwrap();
    execute_at(&mut base, &keeper, short).await.not_filled();

    // The net cap (0.1 × capNAV, about $100,000): cheap orders reserve
    // nothing either way, so bob's orders on both sides commit
    let (mut base, _, _) = setup(PoolParams { k_net_bps: 1_000, adl_net_target_bps: 0, ..fees() }).await;
    let bob = trader(&mut base, 20_000 * USDC).await;
    let mallory = trader(&mut base, USDC).await;
    assert_eq!(commit_err(commit_open(&mut base, &mallory, LONG, 1_300 * CONTRACT, 10_000, 1, 1).await), slip);
    assert_eq!(commit_err(commit_open(&mut base, &mallory, SHORT, 1_300 * CONTRACT, 10_000, 1, 130).await), maxc_err);
    assert_eq!(user(&mut base, &mallory.key()).await.reserved_collateral, 0);
    commit_open(&mut base, &bob, LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await.unwrap();
    commit_open(&mut base, &bob, SHORT, 100 * CONTRACT, 10_000, usd(74.0), 1_000 * USDC).await.unwrap();
    assert_buckets(&mut base).await;
}

/// The `Opening` Position a commit creates holds nothing and every
/// position instruction refuses it (milestone 7's constraints, here on a
/// real commit): liquidate, adl, settle_position_pnl and close_position with
/// PositionAlreadyClosed, add_margin with PositionNotOpen, and on a settled
/// market close_settled_position too. Only the order's own execution or
/// cancellation touches it.
#[tokio::test]
async fn a_committed_position_is_inert() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    let p = o.position;
    let closed = perr(PerpsError::PositionAlreadyClosed);
    let before = snapshot(&mut base, &[p, alice.user]).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), p).await), closed);
    assert_eq!(custom_error(adl(&mut base, None, &alice.key(), p, 0, 0).await), closed);
    assert_eq!(custom_error(settle_pnl(&mut base, p).await), closed);
    let ix = close_ix(&base, &alice, p);
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), closed);
    assert_eq!(custom_error(add_margin(&mut base, &alice, p, USDC).await), perr(PerpsError::PositionNotOpen));
    assert_eq!(snapshot(&mut base, &[p, alice.user]).await, before);
    settle(&mut base, 75 * USDC).await.unwrap();
    assert_eq!(custom_error(close_settled(&mut base, &alice.key(), p).await), closed);
    assert_eq!(cancel(&mut base, &keeper, order).await.unwrap().cancelled().cause, perps_core::events::OrderCancelled::CAUSE_SETTLED);
    assert!(!exists(&mut base, p).await);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Execute: fills and refusals
// ---------------------------------------------------------------------------

/// The fill at the qualifying update: entry at the skew price from the
/// update's price, margin at t*, the open fee, the refund of the unused
/// reserve, the keeper fee to the executor, the D9 line byte for byte, and
/// the events.
#[tokio::test]
async fn execute_fills_at_the_qualifying_update() {
    let (mut base, alice, keeper) = setup(skewed()).await;
    let (size, lev, a, maxc) = (1_000 * CONTRACT, 5_000, usd(76.0), 15_200 * USDC);
    let order = commit_open(&mut base, &alice, LONG, size, lev, a, maxc).await.unwrap();
    let o = load_order(&mut base, order).await;
    let free = balance(&mut base, &alice).await;
    // The pinned price moves to $75.50 before t*: that is the fill's update
    qualify_at(&mut base, order, 75.5).await;
    let lamports0 = lamports(&mut base, alice.key()).await;
    let logs = execute_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();

    // Expected: the skew price from zero skew at $75.50, margin at t*
    let (mid, t_star) = (usd(75.5), o.target_time);
    let m = market(&mut base).await;
    let p0 = skewed();
    let exec = pool_math::skew_price_raw(mid, 0, size as i128, p0.skew_scale, p0.max_impact_bps).unwrap() as u64;
    assert_eq!(exec, 75_515_100);
    let margin = venue_margin(&m, Side::Long, size, exec, mid, lev, t_star).unwrap();
    let notional = (size as u128 * exec as u128 / 1_000_000) as u64;
    let fee = pool_math::ceil_u(notional as u128 * 5, 10_000) as u64;
    // $75,515.10 / 5 + the $15.10 adverse PnL at the update's price
    assert_eq!(margin, 15_103_020_000 + 15_100_000);

    assert_eq!((e.order, e.owner, e.market, e.position, e.nonce, e.kind), (order, alice.key(), base.market, o.position, 1, 0));
    assert_eq!((e.executor, e.target_time, e.publish_time, e.prev_publish_time), (keeper.key(), t_star, t_star, t_star - 1));
    assert_eq!((e.oracle_price, e.conf, e.fill_price, e.exec_price), (mid, 0, mid, exec));
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, o.reserved - margin - fee - KEEPER_FEE));
    let opened: Vec<PositionOpened> = events_in(&logs);
    assert_eq!(opened.len(), 1);
    let ev = &opened[0];
    assert_eq!((ev.position, ev.owner, ev.side, ev.size, ev.oracle, ev.exec_price, ev.collateral, ev.open_fee), (o.position, alice.key(), LONG, size, mid, exec, margin, fee));
    assert_eq!(ev.net_after, size as i128);
    if is_sbf() {
        // open_position's line, byte for byte (D9)
        let line = format!("Program log: Position opened: LONG {} @ {} with {}x leverage", size, exec, lev / 1_000);
        assert!(logs.contains(&line), "{:?}", logs);
    }

    // The position, opened at t* with the update's publish time as its fill
    let p = position(&mut base, o.position).await;
    assert!(p.status == PositionStatus::Open);
    assert_eq!((p.size, p.entry_price, p.opened_price, p.collateral, p.leverage), (size, exec, exec, margin, lev));
    assert_eq!((p.opened_at, p.last_updated_at, p.last_fill_publish_time, p.close_order_nonce), (t_star, t_star, t_star, 0));
    assert!(!exists(&mut base, order).await);
    // The order's rent back to the owner
    assert_eq!(lamports(&mut base, alice.key()).await - lamports0, rents(&mut base).await.0);

    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.collateral_balance, u.reserved_collateral, u.pending_house_notional), (free + e.refund, 0, 0));
    assert_eq!((u.house_entry_notional, u.total_positions, u.total_trades), (notional, 1, 1));
    assert_eq!(balance(&mut base, &keeper).await, KEEPER_FEE);
    let m = market(&mut base).await;
    assert_eq!((m.long_open_interest, m.pending_long_oi, m.pending_buy_size, m.total_positions, m.total_trades), (size, 0, 0, 1, 1));
    assert_eq!(m.insurance_fund, fee);
    assert_conservation(&mut base, mid, &[alice.key(), keeper.key()], &[o.position]).await;

    // The same line from open_position, for the record of its format
    if is_sbf() {
        let bob = trader(&mut base, 1_000 * USDC).await;
        set_time(&mut base, t_star + 1).await;
        let (ix, _) = open_ix(&mut base, &bob.key(), SHORT, 10 * CONTRACT, 5_000).await;
        let logs = send_logs(&mut base.ctx, &[ix], &[&bob.kp]).await.unwrap();
        assert!(logs.iter().any(|l| l.starts_with("Program log: Position opened: SHORT 10000000 @ ") && l.ends_with(" with 5x leverage")), "{:?}", logs);
    }
}

/// Every refusal of execute leaves every account as it was: before t*, an
/// earlier update, a later one, one past the window, the wrong feed, a
/// Partial update, the wrong oracle owner, the wrong order owner, and at
/// the deadline. The qualifying update then fills, a second before it.
#[tokio::test]
async fn execute_refusals_change_nothing() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    let t_star = o.target_time;
    let good = PriceUpdateV2View::new(OIL_FEED_ID, pyth_dollars(75.0), 0, -8, t_star).with_times(t_star - 1, t_star);
    let keys = [order, o.position, alice.user, keeper.user, base.market, base.lp_pool, alice.key()];
    let before = snapshot(&mut base, &keys).await;
    let outside = perr(PerpsError::PriceOutsideOrderWindow);
    let other_feed = PriceUpdateV2View { feed_id: [7; 32], ..good };
    let cases: Vec<(&str, i64, Vec<u8>, Pubkey, u32)> = vec![
        ("before t*", t_star - 1, good.to_bytes(), PYTH_PROGRAM, perr(PerpsError::OrderNotReady)),
        ("an earlier update", t_star, good.with_times(t_star - 2, t_star - 1).to_bytes(), PYTH_PROGRAM, outside),
        ("a later update", t_star, good.with_times(t_star, t_star + 1).to_bytes(), PYTH_PROGRAM, outside),
        ("past the publish window", t_star + 40, good.with_times(t_star - 1, t_star + WINDOW + 1).to_bytes(), PYTH_PROGRAM, outside),
        ("the wrong feed", t_star, other_feed.to_bytes(), PYTH_PROGRAM, perr(PerpsError::OracleFeedIdMismatch)),
        ("a Partial update", t_star, good.to_partial_bytes(13), PYTH_PROGRAM, perr(PerpsError::OracleNotFullyVerified)),
        ("owned by another program", t_star, good.to_bytes(), Pubkey::new_unique(), perr(PerpsError::InvalidOracleAccount)),
        ("at the deadline", o.exec_deadline, good.to_bytes(), PYTH_PROGRAM, perr(PerpsError::PastExecDeadline)),
    ];
    for (what, clock, data, owner, want) in cases {
        set_clock(&mut base, clock).await;
        set_feed(&mut base, data, owner).await;
        assert_eq!(custom_error(execute_now(&mut base, &keeper, order).await.map(|_| ())), want, "{}", what);
        assert_eq!(snapshot(&mut base, &keys).await, before, "{}", what);
    }
    // Another account as the order's owner
    set_clock(&mut base, t_star).await;
    set_feed(&mut base, good.to_bytes(), PYTH_PROGRAM).await;
    let mut ix = execute_order_ix(&base, &keeper.key(), order, &o, base.oracle, true);
    ix.accounts[1].pubkey = keeper.key();
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), anchor_err(AnchorError::ConstraintAddress));
    assert_eq!(snapshot(&mut base, &keys).await, before);

    // A second before the deadline the qualifying update still fills: no age check
    set_clock(&mut base, o.exec_deadline - 1).await;
    let e = execute_now(&mut base, &keeper, order).await.unwrap().filled();
    assert_eq!((e.publish_time, e.oracle_price), (t_star, 75 * USDC));
    assert_buckets(&mut base).await;
}

/// The OIL market on Pyth's pro Receiver, pinned to the push oracle's
/// shard-0 PDA, at `WEDNESDAY` (oracle/order_reads.rs).
async fn receiver_market() -> Base {
    receiver_market_with(fees()).await
}

/// `receiver_market` on `params`.
async fn receiver_market_with(params: PoolParams) -> Base {
    let feed = FeedSetup {
        commodity: "OIL",
        oracle_program: PYTH_RECEIVER_PRO,
        oracle: push_feed_address(&PYTH_PUSH_ORACLE_PRO, &OIL_FEED_ID),
        account: feed_account(PriceUpdateV2View::new(OIL_FEED_ID, pyth_dollars(OIL_PRICE), 0, -8, WEDNESDAY).to_bytes(), PYTH_RECEIVER_PRO),
        feed_id: OIL_FEED_ID,
        clock: WEDNESDAY,
    };
    start_on_feed(ProgramTest::default(), params, LP_SEED, feed).await
}

/// Under the tests' oracle program (not a Pyth Receiver) a qualifying
/// update in any account but the pinned one is refused, whoever owns it;
/// under a Receiver, an update the keeper posted to its own account fills,
/// and the pinned account is left as it was.
#[tokio::test]
async fn only_receiver_markets_accept_a_posted_update() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let view = qualifying_view(&mut base, OIL_FEED_ID, o.target_time).await;
    let forged = post_update(&mut base, &view, PYTH_PROGRAM);
    let ix = execute_order_ix(&base, &keeper.key(), order, &o, forged, true);
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), perr(PerpsError::InvalidOracleAccount));
    execute_at(&mut base, &keeper, order).await.filled();

    let mut base = receiver_market().await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let order = commit_open(&mut base, &alice, SHORT, 10 * CONTRACT, 10_000, usd(74.0), 100 * USDC).await.unwrap();
    let pinned = base.oracle;
    let before = raw(&mut base, pinned).await.unwrap().data;
    let e = execute_at(&mut base, &keeper, order).await.filled();
    assert_eq!((e.exec_price, e.keeper_fee), (75 * USDC, KEEPER_FEE));
    assert_ne!(e.publish_time, 0);
    assert_eq!(raw(&mut base, pinned).await.unwrap().data, before);
    assert_buckets(&mut base).await;
}

/// Review finding: no test told recording the update's publish time as the
/// position's last fill apart from recording t*. On a Receiver market the
/// keeper fills an order from its own update, published at t* + 5, while
/// the pinned account lags. The position's `last_fill_publish_time` is
/// t* + 5 (`opened_at` t*), and a liquidation from the pinned account is
/// refused (OraclePriceBeforeFill) until the pinned update is that recent,
/// then lands (D57 (2)).
#[tokio::test]
async fn a_fill_from_a_newer_update_bounds_liquidation() {
    let mut base = receiver_market().await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let order = commit_open(&mut base, &alice, LONG, 100 * CONTRACT, 10_000, usd(76.0), 800 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    let (t_star, k) = (o.target_time, 5);
    let view = update_view(OIL_FEED_ID, pyth_dollars(75.0), 0, -8, t_star + k, t_star - 1);
    let update = post_update(&mut base, &view, PYTH_RECEIVER_PRO);
    set_clock(&mut base, t_star + k + 1).await;
    let ix = execute_order_ix(&base, &keeper.key(), order, &o, update, true);
    let e = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).filled();
    assert_eq!((e.target_time, e.publish_time), (t_star, t_star + k));
    let p = position(&mut base, o.position).await;
    assert_eq!((p.opened_at, p.last_fill_publish_time), (t_star, t_star + k));

    // $70: 10x long at $75 is under maintenance. The pinned update a second
    // older than the fill is fresh but refused
    pin_receiver_price(&mut base, 70.0, t_star + k - 1).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), o.position).await), perr(PerpsError::OraclePriceBeforeFill));
    assert!(position(&mut base, o.position).await.status == PositionStatus::Open);
    pin_receiver_price(&mut base, 70.0, t_star + k).await;
    let ix = liquidate_ix(&base, &keeper, &alice.key(), o.position);
    let ev: Vec<perps_core::events::PositionLiquidated> = send_events(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap();
    assert_eq!(ev.len(), 1);
    assert_eq!((ev[0].publish_time, ev[0].mark, ev[0].size_closed), (t_star + k, 70 * USDC, 100 * CONTRACT));
    assert!(position(&mut base, o.position).await.status == PositionStatus::Liquidated);
    assert_buckets(&mut base).await;
}

/// `exec_deadline − 1` executes and cannot be cancelled (BeforeExecDeadline);
/// at `exec_deadline` execution is refused (PastExecDeadline) and anyone
/// may cancel, with the whole reserve back and no fee.
#[tokio::test]
async fn deadlines_are_disjoint() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let first = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let second = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, second).await;
    set_pinned_window(&mut base, o.target_time - 1, o.target_time).await;
    set_clock(&mut base, o.exec_deadline - 1).await;
    assert_eq!(custom_error(cancel(&mut base, &keeper, second).await.map(|_| ())), perr(PerpsError::BeforeExecDeadline));
    execute_now(&mut base, &keeper, first).await.unwrap().filled();

    set_clock(&mut base, o.exec_deadline).await;
    assert_eq!(custom_error(execute_now(&mut base, &keeper, second).await.map(|_| ())), perr(PerpsError::PastExecDeadline));
    let free = balance(&mut base, &alice).await;
    let lamports0 = lamports(&mut base, alice.key()).await;
    let e = cancel(&mut base, &keeper, second).await.unwrap().cancelled();
    assert_eq!((e.order, e.owner, e.position, e.nonce, e.kind, e.by), (second, alice.key(), o.position, 2, 0, keeper.key()));
    assert_eq!((e.cause, e.refund), (perps_core::events::OrderCancelled::CAUSE_EXPIRED, o.reserved));
    assert_eq!(balance(&mut base, &alice).await, free + o.reserved);
    assert!(!exists(&mut base, second).await && !exists(&mut base, o.position).await);
    let (order_rent, position_rent) = rents(&mut base).await;
    assert_eq!(lamports(&mut base, alice.key()).await - lamports0, order_rent + position_rent);
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.reserved_collateral, u.pending_house_notional), (0, 0));
    assert_eq!(market(&mut base).await.pending_long_oi, 0);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Misses
// ---------------------------------------------------------------------------

/// The price bound (either side) and the collateral bound are the trader's:
/// the keeper fee is charged. A refused update, the session closing at t*
/// by an admin change, a raised weekend margin and bad debt waiting for ADL
/// are not: the whole reserve comes back (the drawdown freeze:
/// a_freeze_at_execution_uses_the_commits_peak). Every miss closes the
/// order and the `Opening` Position, rent to the owner.
#[tokio::test]
async fn misses_charge_the_fee_only_when_the_trader_caused_them() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let lp_pool = base.lp_pool;
    // (what, side, A, max collateral, price at t*, before execute, reason, trader caused)
    type Setup = fn(&mut LpPool);
    let cases: Vec<(&str, u8, f64, u64, f64, Option<Setup>, u32, bool)> = vec![
        ("a long above its bound", LONG, 75.10, 1_000 * USDC, 76.0, None, perr(PerpsError::SlippageExceeded), true),
        ("a short below its bound", SHORT, 74.90, 1_000 * USDC, 74.0, None, perr(PerpsError::SlippageExceeded), true),
        // 100 at 10x: $770 of margin at $77 over a $760 bound
        ("margin over max_collateral", LONG, 80.0, 760 * USDC, 77.0, None, perr(PerpsError::MaxCollateralExceeded), true),
        ("bad debt waiting for ADL", LONG, 76.0, 1_000 * USDC, 75.0, Some(adl_pending as Setup), perr(PerpsError::PoolAdlPending), false),
    ];
    for (what, side, a, maxc, px, before_execute, reason, trader_caused) in cases {
        let t = now(&mut base).await + 100;
        set_time(&mut base, t).await;
        let order = commit_open(&mut base, &alice, side, 100 * CONTRACT, 10_000, usd(a), maxc).await.unwrap();
        let o = load_order(&mut base, order).await;
        if let Some(f) = before_execute {
            patch::<LpPool>(&mut base, lp_pool, f).await;
        }
        qualify_at(&mut base, order, px).await;
        let (free, kept, lamports0) = (balance(&mut base, &alice).await, balance(&mut base, &keeper).await, lamports(&mut base, alice.key()).await);
        let e = execute_at(&mut base, &keeper, order).await.not_filled();
        let fee = if trader_caused { KEEPER_FEE } else { 0 };
        assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund), (reason, trader_caused, fee, o.reserved - fee), "{}", what);
        assert_eq!((e.order, e.position, e.executor, e.target_time, e.publish_time), (order, o.position, keeper.key(), o.target_time, o.target_time), "{}", what);
        assert_eq!(e.oracle_price, usd(px), "{}", what);
        assert_ne!(e.exec_price, 0, "{}", what);
        assert_eq!(balance(&mut base, &alice).await, free + o.reserved - fee, "{}", what);
        assert_eq!(balance(&mut base, &keeper).await, kept + fee, "{}", what);
        assert!(!exists(&mut base, order).await && !exists(&mut base, o.position).await, "{}", what);
        let (order_rent, position_rent) = rents(&mut base).await;
        assert_eq!(lamports(&mut base, alice.key()).await - lamports0, order_rent + position_rent, "{}", what);
        if before_execute.is_some() {
            patch::<LpPool>(&mut base, lp_pool, |p| p.pending_bad_debt_short = 0).await;
        }
    }

    // A qualifying update validate_price refuses (2% confidence over the
    // 1% default): not filled, validate_price's own error, no fee
    let order = commit_open(&mut base, &alice, LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    set_price_raw(&mut base, pyth_dollars(75.0), pyth_dollars(1.5) as u64, o.target_time).await;
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund, e.oracle_price, e.exec_price), (perr(PerpsError::OracleConfidenceTooWide), false, 0, o.reserved, 0, 0));
    price_at(&mut base, 75.0, o.target_time).await;

    // An admin raises the weekend margin so that 10x is invalid at the
    // deadline (t* just before the 2 h pre-close window): no fee
    let window_start = FRIDAY_CLOSE - 7_200;
    set_time(&mut base, window_start - DELAY - 10).await;
    let order = commit_open(&mut base, &alice, LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    configure(&mut base, cme_config()).await.unwrap();
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund), (perr(PerpsError::ExcessiveLeverage), false, 0, o.reserved));

    // The session closes at t* by an admin schedule change: no fee
    configure(&mut base, MarketConfigParams::default()).await.unwrap();
    set_time(&mut base, SATURDAY).await;
    let order = commit_open(&mut base, &alice, LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    configure(&mut base, cme_config()).await.unwrap();
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund, e.exec_price), (perr(PerpsError::MarketClosed), false, 0, o.reserved, 0));

    // Nothing is left reserved
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.reserved_collateral, u.pending_house_notional, u.collateral_balance), (0, 0, 20_000 * USDC - 3 * KEEPER_FEE));
    let m = market(&mut base).await;
    assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size, m.long_open_interest), (0, 0, 0, 0, 0));
    assert_buckets(&mut base).await;
}

/// An update published after the session broke at t* never fills: the
/// session must hold throughout `[t*, publish_time]`.
#[tokio::test]
async fn an_update_across_a_break_does_not_fill() {
    let (mut base, alice, keeper) = setup(fees()).await;
    configure(&mut base, cme_config()).await.unwrap();
    // t* one second before the weekly close; the update 2 s later
    set_time(&mut base, FRIDAY_CLOSE - DELAY - 1).await;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 5_000, usd(76.0), 200 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!(o.target_time, FRIDAY_CLOSE - 1);
    set_clock(&mut base, FRIDAY_CLOSE + 1).await;
    set_pinned_window(&mut base, o.target_time - 1, FRIDAY_CLOSE + 1).await;
    let e = execute_now(&mut base, &keeper, order).await.unwrap().not_filled();
    assert_eq!((e.reason, e.trader_caused, e.refund), (perr(PerpsError::MarketClosed), false, o.reserved));
}

// ---------------------------------------------------------------------------
// Terms fixed at commit (D57 (13))
// ---------------------------------------------------------------------------

/// The drawdown freeze at execution measures the t* valuation against the
/// peak commit snapshotted, under the freeze line commit snapshotted.
///
/// - A drawdown the t* price itself opens still stops a net-raising open,
///   with no fee.
/// - Review finding: a peak touched after t* at a later price (here by a
///   permissionless settle_position_pnl in the executor's own transaction)
///   turned the second of two identical orders, same t* and same update,
///   into a free miss. It now fills as the first one did.
/// - A freeze line applied after the commit moves nothing either.
#[tokio::test]
async fn a_freeze_at_execution_uses_the_commits_peak() {
    // A 3% freeze; bob long 10,000 at $75, so the pool is short $750,000
    let mut base = receiver_market_with(PoolParams { dd_freeze_bps: 300, ..fees() }).await;
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 100_000 * USDC).await;
    let mallory = trader(&mut base, 10_000 * USDC).await;
    let (ix, bob_pos) = open_ix(&mut base, &bob.key(), LONG, 10_000 * CONTRACT, 10_000).await;
    send(&mut base.ctx, &[ix], &[&bob.kp]).await.unwrap();

    // $80 at t*: bob is up $50,000, the pool's NAV per share 5% under the
    // commit's peak. A net-raising long misses, no fee
    let order = commit_open(&mut base, &mallory, LONG, 100 * CONTRACT, 10_000, usd(85.0), 1_000 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!((o.dd_freeze_bps, o.skew_scale, o.max_impact_bps), (300, 0, fees().max_impact_bps));
    // The peak as commit's touch at the pinned price would leave it
    let p = pool(&mut base).await;
    let v = pool_view_at(&mut base, usd(75.0)).await;
    assert_eq!(o.peak(), Peak::of(&p).touched(v.nps, o.committed_at));
    set_clock(&mut base, o.target_time).await;
    let view = update_view(OIL_FEED_ID, pyth_dollars(80.0), 0, -8, o.target_time, o.target_time - 1);
    let update = post_update(&mut base, &view, PYTH_RECEIVER_PRO);
    let ix = execute_order_ix(&base, &keeper.key(), order, &o, update, true);
    let e = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).not_filled();
    assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund), (perr(PerpsError::PoolDrawdownFreeze), false, 0, o.reserved));

    // Two identical longs in one transaction: the same t*
    let t = o.target_time + 10;
    pin_receiver_price(&mut base, 75.0, t).await;
    set_clock(&mut base, t).await;
    let n = next_nonce(&mut base, &mallory.key()).await;
    let ixs = [
        commit_order_ix(&base, &mallory.key(), open_params(n, LONG, 100 * CONTRACT, 10_000, usd(80.0), 1_000 * USDC)),
        commit_order_ix(&base, &mallory.key(), open_params(n + 1, LONG, 100 * CONTRACT, 10_000, usd(80.0), 1_000 * USDC)),
    ];
    send(&mut base.ctx, &ixs, &[&mallory.kp]).await.unwrap();
    let (o1k, o2k) = (order_pda(&mallory.key(), &base.market, n), order_pda(&mallory.key(), &base.market, n + 1));
    let (o1, o2) = (load_order(&mut base, o1k).await, load_order(&mut base, o2k).await);
    assert_eq!(o1.target_time, o2.target_time);
    // The qualifying update is $75; later the price is $70 (bob down $50,000,
    // the pool's NAV 5% over the commit's peak), the clock 3 s past t*
    let view = update_view(OIL_FEED_ID, pyth_dollars(75.0), 0, -8, o1.target_time, o1.target_time - 1);
    let update = post_update(&mut base, &view, PYTH_RECEIVER_PRO);
    pin_receiver_price(&mut base, 70.0, o1.target_time + 2).await;
    set_clock(&mut base, o1.target_time + 3).await;
    let ix = execute_order_ix(&base, &keeper.key(), o1k, &o1, update, true);
    let e1 = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).filled();
    assert_eq!(e1.oracle_price, usd(75.0));
    // The lever: settle bob at $70 (the pool's peak rises to its NAV there),
    // then execute order 2 in the same transaction. It fills like order 1
    let peak_before = pool(&mut base).await.nps_peak;
    let settle = settle_pnl_ix(&base, &mallory.key(), bob_pos);
    let exec = execute_order_ix(&base, &mallory.key(), o2k, &o2, update, false);
    let e2 = outcome_in(&send_logs(&mut base.ctx, &[settle, exec], &[&mallory.kp]).await.unwrap()).filled();
    assert!(pool(&mut base).await.nps_peak > peak_before, "the settle raised the pool's peak");
    assert_eq!((e2.oracle_price, e2.exec_price, e2.keeper_fee), (e1.oracle_price, e1.exec_price, 0));

    // The freeze line: an order committed with it off fills although the
    // pool's line is 3% by the time it executes at $80
    let t = o1.target_time + 10;
    pin_receiver_price(&mut base, 75.0, t).await;
    set_clock(&mut base, t).await;
    let lp_pool = base.lp_pool;
    patch::<LpPool>(&mut base, lp_pool, |p| p.params.dd_freeze_bps = 0).await;
    let off = commit_open(&mut base, &mallory, LONG, 100 * CONTRACT, 10_000, usd(85.0), 1_000 * USDC).await.unwrap();
    patch::<LpPool>(&mut base, lp_pool, |p| p.params.dd_freeze_bps = 300).await;
    let o = load_order(&mut base, off).await;
    assert_eq!(o.dd_freeze_bps, 0);
    set_clock(&mut base, o.target_time).await;
    let view = update_view(OIL_FEED_ID, pyth_dollars(80.0), 0, -8, o.target_time, o.target_time - 1);
    let update = post_update(&mut base, &view, PYTH_RECEIVER_PRO);
    let ix = execute_order_ix(&base, &keeper.key(), off, &o, update, true);
    outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).filled();
    assert_buckets(&mut base).await;
}

/// Review finding: a params proposal whose timelock had passed but that
/// nobody had applied let the executor choose the params a fill sees,
/// apply_pool_params being permissionless: [apply, execute] priced the
/// second of two identical orders with the new skew over its bound, a free
/// miss when self-executed. An order now fills under the skew pricing its
/// commit snapshotted, whether or not the proposal is applied first; an
/// order committed after the apply prices with the new params.
#[tokio::test]
async fn params_applied_after_the_commit_move_nothing() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let alice2 = trader(&mut base, 200_000 * USDC).await;
    let admin = base.admin.insecure_clone();
    propose_pool_params(&mut base, &admin, skewed()).await.unwrap();
    let at = pool(&mut base).await.pending_params_at;
    set_time(&mut base, at + 10).await;

    // Two identical longs of 10,000 bounded at $75.05: the same t*
    let n = next_nonce(&mut base, &alice2.key()).await;
    let ixs = [
        commit_order_ix(&base, &alice2.key(), open_params(n, LONG, 10_000 * CONTRACT, 10_000, usd(75.05), 80_000 * USDC)),
        commit_order_ix(&base, &alice2.key(), open_params(n + 1, LONG, 10_000 * CONTRACT, 10_000, usd(75.05), 80_000 * USDC)),
    ];
    send(&mut base.ctx, &ixs, &[&alice2.kp]).await.unwrap();
    let (o1k, o2k) = (order_pda(&alice2.key(), &base.market, n), order_pda(&alice2.key(), &base.market, n + 1));
    let (o1, o2) = (load_order(&mut base, o1k).await, load_order(&mut base, o2k).await);
    assert_eq!((o1.skew_scale, o2.skew_scale), (0, 0));
    set_clock(&mut base, o1.target_time).await;
    let update = qualifying_update(&mut base, &o1).await;
    let x1 = execute_order_ix(&base, &alice2.key(), o1k, &o1, update, false);
    let e1 = outcome_in(&send_logs(&mut base.ctx, &[x1], &[&alice2.kp]).await.unwrap()).filled();
    assert_eq!(e1.exec_price, usd(75.0));

    // [apply, execute order 2]: the pool now prices skew, order 2 does not
    let apply = crate::support::ix(perps_core::ID, perps_core::accounts::ApplyPoolParams { market: base.market, lp_pool: base.lp_pool }, perps_core::instruction::ApplyPoolParams {});
    let x2 = execute_order_ix(&base, &alice2.key(), o2k, &o2, update, false);
    let e2 = outcome_in(&send_logs(&mut base.ctx, &[apply, x2], &[&alice2.kp]).await.unwrap()).filled();
    assert_eq!(pool(&mut base).await.params.skew_scale, skewed().skew_scale);
    assert_eq!((e2.exec_price, e2.fill_price), (e1.exec_price, e1.fill_price));

    // Committed after the apply: the new skew prices it over its bound
    let late = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(75.0), 100 * USDC).await.unwrap();
    assert_eq!(load_order(&mut base, late).await.skew_scale, skewed().skew_scale);
    let e = execute_at(&mut base, &keeper, late).await.not_filled();
    assert_eq!(e.reason, perr(PerpsError::SlippageExceeded));
    assert!(e.exec_price > usd(75.0), "{}", e.exec_price);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Pause and settlement
// ---------------------------------------------------------------------------

/// A pause at or after the commit cancels the open with no fee, even when
/// executed after an unpause; an order committed after the unpause fills.
/// cancel_expired cancels early on a pause or a settlement, and execute
/// cancels on a settled market.
#[tokio::test]
async fn pause_and_settlement_cancel_pending_opens() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let guardian = base.guardian.insecure_clone();
    let paused = perps_core::events::OrderCancelled::CAUSE_PAUSED;
    let settled = perps_core::events::OrderCancelled::CAUSE_SETTLED;
    let free0 = balance(&mut base, &alice).await;

    let a = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let reserved = load_order(&mut base, a).await.reserved;
    pause(&mut base, &guardian).await.unwrap();
    configure(&mut base, MarketConfigParams::default()).await.unwrap();
    let e = execute_at(&mut base, &keeper, a).await.cancelled();
    assert_eq!((e.cause, e.by, e.refund), (paused, keeper.key(), reserved));
    assert_eq!(balance(&mut base, &alice).await, free0);
    assert_eq!(balance(&mut base, &keeper).await, 0);

    // Committed a second after the unpause: fills
    let t = now(&mut base).await + 1;
    set_time(&mut base, t).await;
    let b = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    execute_at(&mut base, &keeper, b).await.filled();

    // cancel_expired before t* on a pause
    let t = now(&mut base).await + 1;
    set_time(&mut base, t).await;
    let c = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    assert_eq!(custom_error(cancel(&mut base, &keeper, c).await.map(|_| ())), perr(PerpsError::BeforeExecDeadline));
    pause(&mut base, &guardian).await.unwrap();
    let e = cancel(&mut base, &keeper, c).await.unwrap().cancelled();
    assert_eq!((e.cause, e.by), (paused, keeper.key()));

    // Settlement: cancel_expired early, and execute cancels
    configure(&mut base, MarketConfigParams::default()).await.unwrap();
    let t = now(&mut base).await + 1;
    set_time(&mut base, t).await;
    let d = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let f = commit_open(&mut base, &alice, SHORT, 10 * CONTRACT, 10_000, usd(74.0), 100 * USDC).await.unwrap();
    settle(&mut base, 75 * USDC).await.unwrap();
    assert_eq!(cancel(&mut base, &keeper, d).await.unwrap().cancelled().cause, settled);
    let reserved = load_order(&mut base, f).await.reserved;
    let e = execute_at(&mut base, &keeper, f).await.cancelled();
    assert_eq!((e.cause, e.refund), (settled, reserved));
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.reserved_collateral, u.pending_house_notional), (0, 0));
    let m = market(&mut base).await;
    assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size), (0, 0, 0, 0));
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Totality and the executor
// ---------------------------------------------------------------------------

/// Revert-path audit: after the commit, the owner withdraws all their free
/// collateral, empties and closes their token account and drains their
/// SOL. The qualifying execution still succeeds, a fill and a miss alike,
/// with the rent going to the emptied wallet; the reserve itself could
/// never be withdrawn.
#[tokio::test]
async fn the_owner_cannot_make_execution_revert() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let fill = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let miss = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(74.0), 100 * USDC).await.unwrap();
    let free = balance(&mut base, &alice).await;
    let reserved = user(&mut base, &alice.key()).await.reserved_collateral;
    assert_eq!(custom_error(withdraw(&mut base, &alice, free + 1).await), perr(PerpsError::InsufficientCollateral));
    withdraw(&mut base, &alice, free).await.unwrap();
    let sink = Keypair::new();
    let sink_tokens = token_account(&mut base, &sink.pubkey(), 0).await;
    let ixs = [
        spl_token::instruction::transfer(&spl_token::ID, &alice.tokens, &sink_tokens, &alice.key(), &[], free).unwrap(),
        spl_token::instruction::close_account(&spl_token::ID, &alice.tokens, &sink.pubkey(), &alice.key(), &[]).unwrap(),
    ];
    send(&mut base.ctx, &ixs, &[&alice.kp]).await.unwrap();
    assert!(!exists(&mut base, alice.tokens).await);
    let all = lamports(&mut base, alice.key()).await;
    send(&mut base.ctx, &[system_instruction::transfer(&alice.key(), &sink.pubkey(), all)], &[&alice.kp]).await.unwrap();
    assert_eq!(lamports(&mut base, alice.key()).await, 0);

    let o = load_order(&mut base, fill).await;
    let e = execute_at(&mut base, &keeper, fill).await.filled();
    let (order_rent, position_rent) = rents(&mut base).await;
    assert_eq!(lamports(&mut base, alice.key()).await, order_rent);
    // A $74 bound under $75: the second order misses on the same update
    let e2 = execute_now(&mut base, &keeper, miss).await.unwrap().not_filled();
    assert_eq!(e2.reason, perr(PerpsError::SlippageExceeded));
    assert_eq!(lamports(&mut base, alice.key()).await, 2 * order_rent + position_rent);
    let u = user(&mut base, &alice.key()).await;
    let p = position(&mut base, o.position).await;
    assert_eq!(u.collateral_balance, e.refund + e2.refund);
    assert_eq!(reserved, p.collateral + 375_000 + KEEPER_FEE + e.refund + KEEPER_FEE + e2.refund);
    assert_buckets(&mut base).await;
}

/// The owner may execute their own order: no keeper account (their
/// UserAccount twice would be Anchor's 2040), no fee, the fee reserve back.
/// Another executor with no UserAccount pays itself nothing either.
#[tokio::test]
async fn self_execution_pays_no_fee() {
    let (mut base, alice, _) = setup(fees()).await;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let second = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    let twice = execute_order_ix(&base, &alice.key(), order, &o, update, true);
    assert_eq!(custom_error(send(&mut base.ctx, &[twice], &[&alice.kp]).await), anchor_err(AnchorError::ConstraintDuplicateMutableAccount));
    let free = balance(&mut base, &alice).await;
    let e = execute_at(&mut base, &alice, order).await.filled();
    assert_eq!((e.executor, e.keeper_fee), (alice.key(), 0));
    let p = position(&mut base, o.position).await;
    assert_eq!(e.refund, o.reserved - p.collateral - 375_000);
    assert_eq!(balance(&mut base, &alice).await, free + e.refund);

    // An executor without a UserAccount in the market passes none
    let stranger = funded_keypair(&mut base).await;
    let o2 = load_order(&mut base, second).await;
    let ix = execute_order_ix(&base, &stranger.pubkey(), second, &o2, base.oracle, false);
    let e = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&stranger]).await.unwrap()).filled();
    assert_eq!((e.executor, e.keeper_fee), (stranger.pubkey(), 0));
    assert_buckets(&mut base).await;
}

/// Two orders of one owner committed in one transaction, a third owner's in
/// the same slot, all three executed in one transaction: distinct orders and
/// Positions, no collision.
#[tokio::test]
async fn orders_commit_and_execute_together() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let market_key = base.market;
    let ixs = [
        commit_order_ix(&base, &alice.key(), open_params(1, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC)),
        commit_order_ix(&base, &alice.key(), open_params(2, SHORT, 20 * CONTRACT, 5_000, usd(74.0), 400 * USDC)),
        commit_order_ix(&base, &bob.key(), open_params(1, LONG, 30 * CONTRACT, 10_000, usd(76.0), 300 * USDC)),
    ];
    send(&mut base.ctx, &ixs, &[&alice.kp, &bob.kp]).await.unwrap();
    let orders = [order_pda(&alice.key(), &market_key, 1), order_pda(&alice.key(), &market_key, 2), order_pda(&bob.key(), &market_key, 1)];
    let m = market(&mut base).await;
    assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size), (40 * CONTRACT, 20 * CONTRACT, 40 * CONTRACT, 20 * CONTRACT));
    let o = load_order(&mut base, orders[0]).await;
    set_clock(&mut base, o.target_time).await;
    qualifying_update(&mut base, &o).await;
    let mut ixs = Vec::new();
    for &order in &orders {
        let o = load_order(&mut base, order).await;
        ixs.push(execute_order_ix(&base, &keeper.key(), order, &o, base.oracle, true));
    }
    let logs = send_logs(&mut base.ctx, &ixs, &[&keeper.kp]).await.unwrap();
    let filled: Vec<perps_core::events::OrderExecuted> = events_in(&logs);
    assert_eq!(filled.len(), 3);
    let positions: std::collections::BTreeSet<Pubkey> = filled.iter().map(|e| e.position).collect();
    assert_eq!(positions.len(), 3);
    for e in &filled {
        assert!(position(&mut base, e.position).await.status == PositionStatus::Open);
    }
    let m = market(&mut base).await;
    assert_eq!((m.long_open_interest, m.short_open_interest, m.pending_long_oi, m.pending_short_oi), (40 * CONTRACT, 20 * CONTRACT, 0, 0));
    assert_eq!(balance(&mut base, &keeper).await, 3 * KEEPER_FEE);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Cap option A (D57 (1))
// ---------------------------------------------------------------------------

/// A venue fill into OI a pending open reserved is refused
/// (OpenInterestCapExceeded), as is an immediate open_position; a fill
/// within the rest of the cap lands, and the order still fills.
#[tokio::test]
async fn venue_self_cross_cannot_cancel_a_pending_open() {
    let mut pt = ProgramTest::default();
    pt.prefer_bpf(false);
    pt.add_program("relay", crate::venue::RELAY, solana_program_test::processor!(crate::venue::relay));
    pt.prefer_bpf(is_sbf());
    let mut base = start_with(pt, fees()).await;
    let venue = register_venue(&mut base, &crate::venue::RELAY, default_venue_params()).await;
    let alice = trader(&mut base, 10_000 * USDC).await;
    let maker = trader(&mut base, 10_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let t = now(&mut base).await;
    // alice is the taker of her own cross
    approve(&mut base, &alice.kp, &venue, ROLE_TAKER, approval_params(100_000 * USDC, t)).await.unwrap();
    approve(&mut base, &maker.kp, &venue, ROLE_MAKER, approval_params(100_000 * USDC, t)).await.unwrap();
    configure(&mut base, MarketConfigParams { max_open_interest: 150 * CONTRACT, ..Default::default() }).await.unwrap();

    let order = commit_open(&mut base, &alice, LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await.unwrap();
    let fill = |size: u64, nonce: u64| VenueFillParams { size, price: 75_000_000, taker_side: 0, taker_leverage: 10_000, maker_leverage: 10_000, position_nonce: nonce };
    let fa = fill_accounts(&base, &crate::venue::RELAY, &alice.key(), &maker.key(), 1);
    assert_eq!(
        custom_error(crate::venue::relay_fill(&mut base, &crate::venue::RELAY, &fa, fill(51 * CONTRACT, 1), &[]).await),
        perr(PerpsError::OpenInterestCapExceeded)
    );
    let (ix, _) = open_ix(&mut base, &alice.key(), 0, 51 * CONTRACT, 10_000).await;
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::OpenInterestCapExceeded));
    // Commits count the reservation too
    assert_eq!(commit_err(commit_open(&mut base, &maker, LONG, 51 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await), perr(PerpsError::OpenInterestCapExceeded));
    crate::venue::relay_fill(&mut base, &crate::venue::RELAY, &fa, fill(50 * CONTRACT, 1), &[]).await.unwrap();
    let e = execute_at(&mut base, &keeper, order).await.filled();
    assert_eq!(e.keeper_fee, KEEPER_FEE);
    let m = market(&mut base).await;
    assert_eq!((m.long_open_interest, m.short_open_interest, m.pending_long_oi), (150 * CONTRACT, 50 * CONTRACT, 0));
    assert_buckets(&mut base).await;
}

/// The per-account cap counts the account's pending orders at their
/// notional bound: two own orders that cross it together are refused at the
/// second commit (AccountExposureLimit), not left to miss at execution.
#[tokio::test]
async fn two_own_orders_cross_the_per_account_cap_at_commit() {
    // 2.5% × k_net 10× of $1M = $250,000 per account
    let (mut base, _, keeper) = setup(PoolParams { per_account_cap_bps: 250, ..fees() }).await;
    let alice = trader(&mut base, 100_000 * USDC).await;
    // 2,000 at 10x with A = $75 and $15,000: a $150,000 bound each
    let first = commit_open(&mut base, &alice, LONG, 2_000 * CONTRACT, 10_000, usd(75.0), 15_000 * USDC).await.unwrap();
    assert_eq!(user(&mut base, &alice.key()).await.pending_house_notional, 150_000 * USDC);
    assert_eq!(
        commit_err(commit_open(&mut base, &alice, SHORT, 2_000 * CONTRACT, 10_000, usd(75.0), 15_000 * USDC).await),
        perr(PerpsError::AccountExposureLimit)
    );
    // A short of 1,333 at A = $75 and $9,998 (a $99,980 bound) fits
    let second = commit_open(&mut base, &alice, SHORT, 1_333 * CONTRACT, 10_000, usd(75.0), 9_998 * USDC).await.unwrap();
    assert_eq!(user(&mut base, &alice.key()).await.pending_house_notional, 150_000 * USDC + 99_980 * USDC);
    // Both fill at $75, each within its bound
    execute_at(&mut base, &keeper, first).await.filled();
    execute_now(&mut base, &keeper, second).await.unwrap().filled();
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.house_entry_notional, u.pending_house_notional), (150_000 * USDC + 99_975 * USDC, 0));
    assert_buckets(&mut base).await;
}

/// The net and weekend caps bind at commit against the worst case of every
/// pending order on the same side filling. Once committed, an order fills
/// although an LP's withdrawal request then shrinks capNAV below its net:
/// the request cannot flip the outcome (lp_toggle_cannot_flip_an_order).
#[tokio::test]
async fn exposure_caps_bind_at_commit() {
    // Net cap: 0.1 × capNAV ≈ $100,000 of net
    let (mut base, alice, keeper) = setup(PoolParams { k_net_bps: 1_000, adl_net_target_bps: 0, ..fees() }).await;
    let bob = trader(&mut base, 20_000 * USDC).await;
    let first = commit_open(&mut base, &alice, LONG, 1_000 * CONTRACT, 10_000, usd(76.0), 8_000 * USDC).await.unwrap();
    // 1,000 pending + 334 = $100,050 of worst-case net
    assert_eq!(commit_err(commit_open(&mut base, &bob, LONG, 334 * CONTRACT, 10_000, usd(76.0), 3_000 * USDC).await), perr(PerpsError::PoolExposureLimit));
    // A short's worst case leaves out the pending longs: 1,334 short is
    // refused as well, 1,000 fits
    assert_eq!(commit_err(commit_open(&mut base, &bob, SHORT, 1_334 * CONTRACT, 10_000, usd(74.0), 10_000 * USDC).await), perr(PerpsError::PoolExposureLimit));
    commit_open(&mut base, &bob, SHORT, 1_000 * CONTRACT, 10_000, usd(74.0), 8_000 * USDC).await.unwrap();
    let second = commit_open(&mut base, &bob, LONG, 333 * CONTRACT, 10_000, usd(76.0), 3_000 * USDC).await.unwrap();
    // The seed LP requests half its shares: capNAV halves, below the net
    let seed = Lp { kp: base.seed_lp.kp.insecure_clone(), tokens: base.seed_lp.tokens, position: base.seed_lp.position };
    let shares = lp_position(&mut base, &seed).await.shares / 2;
    lp_request(&mut base, &seed, shares).await.unwrap();
    execute_at(&mut base, &keeper, first).await.filled();
    execute_now(&mut base, &keeper, second).await.unwrap().filled();
    lp_cancel(&mut base, &seed).await.unwrap();

    // Weekend cap (trading/mod.rs the_weekend_cap_is_always_on_and_follows_g):
    // with the 20% weekend margin G = 20%, so α 10% caps net at 0.5 ×
    // capNAV, $500,000, under the 1× net cap
    let params = PoolParams { weekend_cap_window_secs: 86_400, weekend_lp_loss_bps: 1_000, k_net_bps: 10_000, ..fees() };
    let (mut base, _, keeper) = setup(params).await;
    configure(&mut base, cme_config()).await.unwrap();
    let carol = trader(&mut base, 300_000 * USDC).await;
    // 6,600 contracts ($495,000 at the pinned $75) fit; 100 more do not
    let big = commit_open(&mut base, &carol, LONG, 6_600 * CONTRACT, 10_000, usd(76.0), 50_160 * USDC).await.unwrap();
    assert_eq!(
        commit_err(commit_open(&mut base, &carol, LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await),
        perr(PerpsError::PoolWeekendExposureLimit)
    );
    execute_at(&mut base, &keeper, big).await.filled();
    assert_eq!(market(&mut base).await.long_open_interest, 6_600 * CONTRACT);
    assert_buckets(&mut base).await;
}

/// Review finding: open_position checked the net, weekend and per-account
/// caps on the real net and the account's open notional only, so it took
/// the headroom a pending order held, and the order then filled past the
/// caps (execution re-checks only the freezes). open_position now judges
/// its open on cap option A's worst case, as commit does: the pending
/// orders on its side filled first, and the account's pending bounds in
/// its house notional. An open that fits beside the reservations lands, and
/// the order then fills within the caps.
#[tokio::test]
async fn immediate_opens_respect_pending_reservations() {
    // Per account: 2.5% × k_net 10× of $1M = $250,000
    let (mut base, _, keeper) = setup(PoolParams { per_account_cap_bps: 250, ..fees() }).await;
    let alice = trader(&mut base, 100_000 * USDC).await;
    // A $150,000 bound pending
    let order = commit_open(&mut base, &alice, LONG, 2_000 * CONTRACT, 10_000, usd(75.0), 15_000 * USDC).await.unwrap();
    assert_eq!(
        commit_err(commit_open(&mut base, &alice, LONG, 2_000 * CONTRACT, 10_000, usd(75.0), 15_000 * USDC).await),
        perr(PerpsError::AccountExposureLimit)
    );
    // $150,000 more at once is refused as well; $99,975 fits
    let (ix, _) = open_ix(&mut base, &alice.key(), LONG, 2_000 * CONTRACT, 10_000).await;
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::AccountExposureLimit));
    let (ix, _) = open_ix(&mut base, &alice.key(), SHORT, 1_334 * CONTRACT, 10_000).await;
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::AccountExposureLimit));
    let (ix, _) = open_ix(&mut base, &alice.key(), LONG, 1_333 * CONTRACT, 10_000).await;
    send(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap();
    execute_at(&mut base, &keeper, order).await.filled();
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.house_entry_notional, u.pending_house_notional), (150_000 * USDC + 99_975 * USDC, 0));
    let v = pool_view_at(&mut base, usd(75.0)).await;
    assert!(pool_math::per_account_ok(u.house_entry_notional, 0, 250, PoolParams::neutral().k_net_bps, v.cap_nav));
    assert_buckets(&mut base).await;

    // Net: 0.1 × capNAV, about $100,000; alice's 1,000 long pending
    let (mut base, alice, keeper) = setup(PoolParams { k_net_bps: 1_000, adl_net_target_bps: 0, ..fees() }).await;
    let bob = trader(&mut base, 20_000 * USDC).await;
    let order = commit_open(&mut base, &alice, LONG, 1_000 * CONTRACT, 10_000, usd(76.0), 8_000 * USDC).await.unwrap();
    assert_eq!(commit_err(commit_open(&mut base, &bob, LONG, 334 * CONTRACT, 10_000, usd(76.0), 3_000 * USDC).await), perr(PerpsError::PoolExposureLimit));
    // bob's 1,000 long at once: $150,000 in the worst case, refused; 334
    // likewise; 333 fits. A short's worst case leaves the pending long out
    for n in [1_000, 334] {
        let (ix, _) = open_ix(&mut base, &bob.key(), LONG, n * CONTRACT, 10_000).await;
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&bob.kp]).await), perr(PerpsError::PoolExposureLimit), "{}", n);
    }
    let (ix, _) = open_ix(&mut base, &bob.key(), LONG, 333 * CONTRACT, 10_000).await;
    send(&mut base.ctx, &[ix], &[&bob.kp]).await.unwrap();
    let (ix, short) = open_ix(&mut base, &bob.key(), SHORT, 1_000 * CONTRACT, 10_000).await;
    send(&mut base.ctx, &[ix], &[&bob.kp]).await.unwrap();
    // Closing the short again leaves the pool long 333 with 1,000 pending
    close(&mut base, &bob, short).await.unwrap();
    execute_at(&mut base, &keeper, order).await.filled();
    let m = market(&mut base).await;
    assert_eq!(m.long_open_interest - m.short_open_interest, 1_333 * CONTRACT);
    let v = pool_view_at(&mut base, usd(75.0)).await;
    assert!(pool_math::net_cap_ok(v.net_notional, 1_000, v.cap_nav), "net {} cap_nav {}", v.net_notional, v.cap_nav);
    assert_buckets(&mut base).await;
}

/// The reservations equal the sums over the live orders after every
/// transaction (the bucket watcher checks it each time; this test also
/// checks it directly across commits, fills, misses and cancellations).
#[tokio::test]
async fn reservations_track_the_live_orders() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let bob = trader(&mut base, 5_000 * USDC).await;
    let a1 = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let a2 = commit_open(&mut base, &alice, SHORT, 5 * CONTRACT, 10_000, usd(76.0), 60 * USDC).await.unwrap();
    let b1 = commit_open(&mut base, &bob, LONG, 7 * CONTRACT, 10_000, usd(74.0), 80 * USDC).await.unwrap();
    let pending = |m: &perps_core::state::Market| (m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size);
    assert_eq!(pending(&market(&mut base).await), (17 * CONTRACT, 5 * CONTRACT, 17 * CONTRACT, 5 * CONTRACT));
    let bound = |side: u8, size: u64, a: f64, maxc: u64| pool_math::open_notional_bound(side == LONG, size, usd(a), maxc, 10_000).unwrap();
    assert_eq!(user(&mut base, &alice.key()).await.pending_house_notional, bound(LONG, 10 * CONTRACT, 76.0, 100 * USDC) + bound(SHORT, 5 * CONTRACT, 76.0, 60 * USDC));
    // a1 fills, a2 misses at the same update ($75 < its $76 floor), b1 misses ($75 > $74)
    execute_at(&mut base, &keeper, a1).await.filled();
    assert_eq!(pending(&market(&mut base).await), (7 * CONTRACT, 5 * CONTRACT, 7 * CONTRACT, 5 * CONTRACT));
    execute_now(&mut base, &keeper, a2).await.unwrap().not_filled();
    assert_eq!(pending(&market(&mut base).await), (7 * CONTRACT, 0, 7 * CONTRACT, 0));
    let o = load_order(&mut base, b1).await;
    set_clock(&mut base, o.exec_deadline).await;
    cancel(&mut base, &keeper, b1).await.unwrap().cancelled();
    assert_eq!(pending(&market(&mut base).await), (0, 0, 0, 0));
    for t in [&alice, &bob] {
        let u = user(&mut base, &t.key()).await;
        assert_eq!((u.reserved_collateral, u.pending_house_notional), (0, 0));
    }
    let m = market(&mut base).await;
    assert_eq!((m.long_open_interest, m.short_open_interest), (10 * CONTRACT, 0));
    // Every transaction above was checked, sums included
    let (checks, sums) = buckets_watched(&base.lp_pool);
    assert!(checks >= 8 && sums, "{} checks, sums {}", checks, sums);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Compute and transaction size
// ---------------------------------------------------------------------------

/// SBF budgets: commit < 100k CU, execute (an open filled, or missed) <
/// 150k, cancel_expired < 60k.
#[tokio::test]
async fn orders_fit_the_compute_budget() {
    let (mut base, alice, keeper) = setup(skewed()).await;
    let (commit, order) = commit_ix(&mut base, &alice.key(), LONG, 100 * CONTRACT, 10_000, usd(76.0), 1_000 * USDC).await;
    let (r, commit_units) = simulate(&mut base.ctx, &[commit.clone()], &[&alice.kp]).await;
    r.unwrap();
    send(&mut base.ctx, &[commit], &[&alice.kp]).await.unwrap();
    let miss = commit_open(&mut base, &alice, LONG, 100 * CONTRACT, 10_000, usd(74.0), 1_000 * USDC).await.unwrap();
    let expire = commit_open(&mut base, &alice, SHORT, 100 * CONTRACT, 10_000, usd(74.0), 1_000 * USDC).await.unwrap();

    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    let fill_ix = execute_order_ix(&base, &keeper.key(), order, &o, update, true);
    let (r, fill_units) = simulate(&mut base.ctx, &[fill_ix], &[&keeper.kp]).await;
    r.unwrap();
    let om = load_order(&mut base, miss).await;
    let miss_ix = execute_order_ix(&base, &keeper.key(), miss, &om, update, true);
    let (r, miss_units) = simulate(&mut base.ctx, &[miss_ix], &[&keeper.kp]).await;
    r.unwrap();
    let oe = load_order(&mut base, expire).await;
    set_clock(&mut base, oe.exec_deadline).await;
    let cancel_ix = cancel_expired_ix(&base, &keeper.key(), expire, &oe);
    let (r, cancel_units) = simulate(&mut base.ctx, &[cancel_ix], &[&keeper.kp]).await;
    r.unwrap();
    println!("commit_order {} execute_order fill {} miss {} cancel_expired {} CU", commit_units, fill_units, miss_units, cancel_units);
    if is_sbf() {
        assert!(commit_units < 100_000, "commit_order used {} CU", commit_units);
        assert!(fill_units < 150_000, "execute_order (fill) used {} CU", fill_units);
        assert!(miss_units < 150_000, "execute_order (miss) used {} CU", miss_units);
        assert!(cancel_units < 60_000, "cancel_expired used {} CU", cancel_units);
    }
}

/// The keeper's second transaction (critique: feasibility): the compute
/// budget pair, a post_update-shaped instruction (the Receiver, 7 accounts,
/// 342 bytes, the update account as a second signer), execute_order with
/// every account, a slot for milestone 6's referrer account, and the two
/// closing instructions fit one 1,232-byte v0 transaction without a lookup
/// table.
#[tokio::test]
async fn execute_fits_the_post_update_transaction() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, order).await;
    let update = Keypair::new();
    let wormhole = Pubkey::new_unique();
    let encoded_vaa = Pubkey::new_unique();
    let k = keeper.key();
    let post_update = Instruction {
        program_id: PYTH_RECEIVER_PRO,
        accounts: vec![
            AccountMeta::new(k, true),
            AccountMeta::new_readonly(encoded_vaa, false),
            AccountMeta::new_readonly(Pubkey::new_unique(), false),
            AccountMeta::new(Pubkey::new_unique(), false),
            AccountMeta::new(update.pubkey(), true),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(k, true),
        ],
        data: vec![0; 342],
    };
    let mut execute = execute_order_ix(&base, &k, order, &o, update.pubkey(), true);
    // Milestone 6's referrer_user
    execute.accounts.push(AccountMeta::new(Pubkey::new_unique(), false));
    assert_eq!(execute.accounts.len(), 10);
    let reclaim = Instruction { program_id: PYTH_RECEIVER_PRO, accounts: vec![AccountMeta::new(k, true), AccountMeta::new(update.pubkey(), false)], data: vec![0; 8] };
    let close_vaa = Instruction { program_id: wormhole, accounts: vec![AccountMeta::new(k, true), AccountMeta::new(encoded_vaa, false)], data: vec![0; 8] };
    let ixs = [
        ComputeBudgetInstruction::set_compute_unit_limit(400_000),
        ComputeBudgetInstruction::set_compute_unit_price(50_000),
        post_update,
        execute,
        reclaim,
        close_vaa,
    ];
    let blockhash = base.ctx.get_new_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(&ixs, Some(&k), &[&keeper.kp, &update], blockhash);
    // v0 adds a version byte and an empty lookup-table list to the legacy form
    let size = bincode::serialize(&tx).unwrap().len() + 2;
    println!("post_update + execute_order (+ referrer slot) + 2 closes: {} bytes", size);
    assert!(size <= 1_232, "{} bytes", size);
}
