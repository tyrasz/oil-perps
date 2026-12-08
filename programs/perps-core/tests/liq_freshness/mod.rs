//! Liquidation, ADL and venue freshness (docs/lp-pool.md D57 (2), (11)),
//! end-to-end on the shared harness:
//!
//! - liquidate and adl read the pinned price at most `liq_max_age_secs`
//!   old (15 by default) and not published before the position's last fill
//!   (`OraclePriceBeforeFill`); funding and `settle_position_pnl` keep
//!   `read_price`'s 60 s and no fill bound; a settled market's ADL uses the
//!   settlement price and neither bound;
//! - `open_position` and `venue_fill` record the publish time of the price
//!   they filled at as each new position's `last_fill_publish_time`;
//! - a liquidation or ADL that closes a position in full voids its pending
//!   close order (`close_order_nonce` cleared), a partial slice keeps it; a
//!   deficit-mode ADL, permissionless, waits for the close (ClosePending);
//! - an `Opening` position is refused by liquidate, adl,
//!   settle_position_pnl and add_margin.
//!
//! The tests here write the fields the order instructions set (status
//! `Opening`, `close_order_nonce`, a fill time newer than the pinned
//! account) straight into the Position's bytes, at the offsets the keeper
//! reads, so each rule is checked on its own. commit_order and
//! execute_order now set the first and the last end to end:
//! orders/mod.rs's a_committed_position_is_inert and
//! a_fill_from_a_newer_update_bounds_liquidation; commit_close sets
//! `close_order_nonce` (orders/close.rs
//! liquidation_keeps_or_voids_a_pending_close).

use crate::support::*;
use perps_core::errors::PerpsError;
use perps_core::events::PositionLiquidated;
use perps_core::instructions::{MarketConfigParams, VenueFillParams};
use perps_core::state::{LpPool, Market, PoolParams, Position, PositionStatus};

/// `Position` offsets, discriminator included (state/position.rs).
const STATUS_OFFSET: usize = 133;
const CLOSE_ORDER_NONCE_OFFSET: usize = 144;
const LAST_FILL_PUBLISH_TIME_OFFSET: usize = 152;
const STATUS_CLOSED: u8 = 1;
const STATUS_OPENING: u8 = 3;

fn perr(e: PerpsError) -> u32 {
    perps_err(e)
}

async fn position(base: &mut Base, p: Pubkey) -> Position {
    load(base, p).await
}

/// The pinned feed at `dollars`, published at `publish`; the clock stays.
async fn price_at(base: &mut Base, dollars: f64, publish: i64) {
    set_price_raw(base, pyth_dollars(dollars), 0, publish).await;
}

/// Overwrite `bytes` of `position`'s data at `offset`, as the order
/// instructions will. No bucket or §1.2 sum reads these fields, so the
/// bucket watcher is not re-baselined.
async fn write_position(base: &mut Base, position: Pubkey, offset: usize, bytes: &[u8]) {
    let mut acct = raw(base, position).await.expect("position exists");
    acct.data[offset..offset + bytes.len()].copy_from_slice(bytes);
    base.ctx.set_account(&position, &AccountSharedData::from(acct));
}

async fn set_close_order_nonce(base: &mut Base, p: Pubkey, nonce: u64) {
    write_position(base, p, CLOSE_ORDER_NONCE_OFFSET, &nonce.to_le_bytes()).await;
    assert_eq!(position(base, p).await.close_order_nonce, nonce);
}

/// As an order filled from an update newer than the pinned account would
/// leave the position.
async fn set_last_fill(base: &mut Base, p: Pubkey, publish_time: i64) {
    write_position(base, p, LAST_FILL_PUBLISH_TIME_OFFSET, &publish_time.to_le_bytes()).await;
    assert_eq!(position(base, p).await.last_fill_publish_time, publish_time);
}

/// No funding period falls due for the rest of the test.
async fn freeze_funding(base: &mut Base) {
    let m = base.market;
    patch::<Market>(base, m, |m| m.funding_interval = 1 << 40).await;
}

/// `liquidate` of `owner`'s `position` by `keeper`, returning its event.
async fn liquidate_event(base: &mut Base, keeper: &Trader, owner: &Pubkey, p: Pubkey) -> PositionLiquidated {
    let ix = liquidate_ix(base, keeper, owner, p);
    let mut ev: Vec<PositionLiquidated> = send_events(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap();
    assert_eq!(ev.len(), 1);
    ev.remove(0)
}

/// Stage 1 with a 2% penalty and a 20% minimum slice; under it a $100
/// remainder closes in full (trading/mod.rs `staged`).
fn staged() -> PoolParams {
    PoolParams {
        backstop_threshold_bps: 6_667,
        liq_penalty_bps: 200,
        liq_keeper_share_bps: 2_000,
        min_liq_slice_bps: 2_000,
        liq_min_remaining_notional: 100 * USDC,
        ..PoolParams::neutral()
    }
}

/// A short winner (bob, 100 @ $75 at 5x) opposite pending long bad debt
/// (alice's 100 @ $75 at 10x, liquidated at $60 with LPs capped at 1 bp),
/// once the mode-0 floor has decayed to 0: the clock and the pinned $60 are
/// at the returned time. `trading/mod.rs` `deficit_adl_slices_pay_the_close_fee`.
async fn deficit_book() -> (Base, Trader, Pubkey, i64) {
    let mut base = start_with(ProgramTest::default(), PoolParams { lp_loss_cap_window_bps: 1, ..PoolParams::neutral() }).await;
    freeze_funding(&mut base).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let bob = trader(&mut base, 2_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let pa = open(&mut base, &alice, 0, 100, 10).await.unwrap();
    let pb = open(&mut base, &bob, 1, 100, 5).await.unwrap();
    set_price(&mut base, 60.0).await;
    liquidate(&mut base, &keeper, &alice.key(), pa).await.unwrap();
    assert!(pool(&mut base).await.pending_bad_debt_long > 600 * USDC);
    let t = now(&mut base).await + perps_core::state::ADL_FLOOR_DECAY_SECS;
    set_time(&mut base, t).await;
    (base, bob, pb, t)
}

// ---------------------------------------------------------------------------
// The fill's publish time
// ---------------------------------------------------------------------------

/// Critique #11: an open records the publish time of the update it filled
/// at (not the clock): an order's qualifying update, at its t* (D57 (2)),
/// whatever the age of the pinned price its commit read, at the offset the
/// keeper reads; a liquidation on an update published before it is
/// refused, one at it lands.
#[tokio::test]
async fn an_open_records_its_fill_publish_time() {
    let mut base = start(ProgramTest::default()).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let t = now(&mut base).await;
    price_at(&mut base, 75.0, t - 7).await;
    let p = open(&mut base, &alice, 0, 100, 10).await.unwrap(); // $750
    // Committed at t: t* = t + min_delay (3 s), the update published then
    let ts = t + 3;
    let q = position(&mut base, p).await;
    assert_eq!((q.last_fill_publish_time, q.opened_at, q.close_order_nonce), (ts, ts, 0));
    let data = raw(&mut base, p).await.unwrap().data;
    assert_eq!(i64::from_le_bytes(data[LAST_FILL_PUBLISH_TIME_OFFSET..LAST_FILL_PUBLISH_TIME_OFFSET + 8].try_into().unwrap()), ts);
    // At $71: E = $350 < 5% of $7,100. The update before the fill is fresh
    // (1 s old) but older than the fill
    price_at(&mut base, 71.0, ts - 1).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), p).await), perr(PerpsError::OraclePriceBeforeFill));
    price_at(&mut base, 71.0, ts).await;
    let ev = liquidate_event(&mut base, &keeper, &alice.key(), p).await;
    assert_eq!((ev.publish_time, ev.mark, ev.size_closed), (ts, 71 * USDC, 100 * CONTRACT));
    assert!(position(&mut base, p).await.status == PositionStatus::Liquidated);
    assert_buckets(&mut base).await;
}

/// An order fills from an update newer than the pinned account (written
/// here as execute_order will): until the pinned account reaches the fill,
/// the position cannot be liquidated, however underwater; a stale price is
/// refused as stale first, as read_price_at checks the age first.
#[tokio::test]
async fn liquidation_refuses_a_price_older_than_the_fill() {
    let mut base = start(ProgramTest::default()).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let p = open(&mut base, &alice, 0, 100, 10).await.unwrap();
    let t = now(&mut base).await + 30;
    set_clock(&mut base, t).await;
    set_last_fill(&mut base, p, t + 2).await;
    for publish in [t - 5, t, t + 1] {
        price_at(&mut base, 71.0, publish).await;
        assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), p).await), perr(PerpsError::OraclePriceBeforeFill), "{}", publish);
    }
    price_at(&mut base, 71.0, t - 16).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), p).await), perr(PerpsError::StaleOraclePrice));
    // Published at the fill (2 s ahead of the clock): accepted
    price_at(&mut base, 71.0, t + 2).await;
    assert_eq!(liquidate_event(&mut base, &keeper, &alice.key(), p).await.publish_time, t + 2);
}

/// venue_fill records the publish time of the update its oracle band read
/// on both legs, and the losing leg's liquidation is held to it.
#[tokio::test]
async fn venue_legs_record_the_fill_publish_time() {
    let mut pt = ProgramTest::default();
    pt.prefer_bpf(false);
    pt.add_program("relay", crate::venue::RELAY, solana_program_test::processor!(crate::venue::relay));
    pt.prefer_bpf(is_sbf());
    let mut base = start(pt).await;
    let venue = register_venue(&mut base, &crate::venue::RELAY, default_venue_params()).await;
    let taker = trader(&mut base, 10_000 * USDC).await;
    let maker = trader(&mut base, 10_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let t = now(&mut base).await;
    approve(&mut base, &taker.kp, &venue, ROLE_TAKER, approval_params(100_000 * USDC, t)).await.unwrap();
    approve(&mut base, &maker.kp, &venue, ROLE_MAKER, approval_params(100_000 * USDC, t)).await.unwrap();
    // 7 s old: inside the venue's 15 s
    price_at(&mut base, 75.0, t - 7).await;
    let fa = fill_accounts(&base, &crate::venue::RELAY, &taker.key(), &maker.key(), 1);
    let params = VenueFillParams { size: 100 * CONTRACT, price: 75_030_000, taker_side: 0, taker_leverage: 10_000, maker_leverage: 10_000, position_nonce: 1 };
    crate::venue::relay_fill(&mut base, &crate::venue::RELAY, &fa, params, &[]).await.unwrap();
    for leg in [fa.taker_position, fa.maker_position] {
        let q = position(&mut base, leg).await;
        assert_eq!((q.last_fill_publish_time, q.opened_at, q.close_order_nonce), (t - 7, t, 0));
    }
    // At $79 the maker's short (100 @ $75.03 at 10x) is under maintenance
    price_at(&mut base, 79.0, t - 8).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &maker.key(), fa.maker_position).await), perr(PerpsError::OraclePriceBeforeFill));
    price_at(&mut base, 79.0, t - 7).await;
    assert_eq!(liquidate_event(&mut base, &keeper, &maker.key(), fa.maker_position).await.publish_time, t - 7);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// The age bound
// ---------------------------------------------------------------------------

/// Liquidation accepts a pinned price exactly `liq_max_age_secs` old (15 by
/// default, then a market's own 30) and refuses one a second older, where
/// update_funding still reads a 60 s old price.
#[tokio::test]
async fn liquidation_age_bound_is_liq_max_age() {
    let mut base = start(ProgramTest::default()).await;
    let keeper = trader(&mut base, 0).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let pa = open(&mut base, &alice, 0, 100, 10).await.unwrap();
    let pb = open(&mut base, &bob, 0, 100, 10).await.unwrap();
    assert_eq!(market(&mut base).await.liq_max_age_secs, 15);
    let stale = perr(PerpsError::StaleOraclePrice);
    // An hour on a funding period is due; at $71 both are under maintenance
    let t = now(&mut base).await + 3_600;
    set_clock(&mut base, t).await;
    price_at(&mut base, 71.0, t - 60).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), pa).await), stale);
    update_funding(&mut base).await.unwrap();
    price_at(&mut base, 71.0, t - 16).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), pa).await), stale);
    price_at(&mut base, 71.0, t - 15).await;
    assert_eq!(liquidate_event(&mut base, &keeper, &alice.key(), pa).await.publish_time, t - 15);
    // A market's own bound
    configure(&mut base, MarketConfigParams { liq_max_age_secs: 30, ..Default::default() }).await.unwrap();
    assert_eq!(market(&mut base).await.liq_max_age(), 30);
    price_at(&mut base, 71.0, t - 31).await;
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &bob.key(), pb).await), stale);
    price_at(&mut base, 71.0, t - 30).await;
    assert_eq!(liquidate_event(&mut base, &keeper, &bob.key(), pb).await.publish_time, t - 30);
    assert_buckets(&mut base).await;
}

/// Deficit-mode ADL (permissionless, so a self-signed exit at a price the
/// signer picks) is held to both liquidation bounds; once the market is
/// settled it uses the settlement price and neither.
#[tokio::test]
async fn deficit_adl_uses_the_liquidation_bounds() {
    let (mut base, bob, pb, t) = deficit_book().await;
    let bob_key = bob.key();
    price_at(&mut base, 60.0, t - 16).await;
    assert_eq!(custom_error(adl(&mut base, None, &bob_key, pb, 0, CONTRACT).await), perr(PerpsError::StaleOraclePrice));
    price_at(&mut base, 60.0, t - 15).await;
    adl(&mut base, None, &bob_key, pb, 0, CONTRACT).await.unwrap();
    // A fill newer than the pinned account (as execute_order records it)
    set_last_fill(&mut base, pb, t + 2).await;
    price_at(&mut base, 60.0, t + 1).await;
    assert_eq!(custom_error(adl(&mut base, Some(&bob.kp), &bob_key, pb, 0, CONTRACT).await), perr(PerpsError::OraclePriceBeforeFill));
    price_at(&mut base, 60.0, t + 2).await;
    adl(&mut base, Some(&bob.kp), &bob_key, pb, 0, CONTRACT).await.unwrap();
    assert_eq!(position(&mut base, pb).await.size, 98 * CONTRACT);
    // Settled: the settlement price, whatever the feed holds
    settle(&mut base, 60 * USDC).await.unwrap();
    price_at(&mut base, 60.0, t - 1_000).await;
    set_last_fill(&mut base, pb, t + 1_000).await;
    adl(&mut base, None, &bob_key, pb, 0, CONTRACT).await.unwrap();
    assert_eq!(position(&mut base, pb).await.size, 97 * CONTRACT);
    assert_buckets(&mut base).await;
}

/// Exposure-mode ADL is held to the same two bounds.
#[tokio::test]
async fn exposure_adl_uses_the_liquidation_bounds() {
    // trading/mod.rs `exposure_adl_stops_at_the_net_target`: $975k of net
    // long against B ≈ $899k once LPs lose $100k
    let params = PoolParams { k_net_bps: 10_000, hard_net_bps: 10_000, adl_net_target_bps: 5_000, ..PoolParams::neutral() };
    let mut base = start_with(ProgramTest::default(), params).await;
    let alice = trader(&mut base, 200_000 * USDC).await;
    let pa = open(&mut base, &alice, 0, 13_000, 10).await.unwrap();
    let admin = base.admin.insecure_clone();
    let lp_pool = base.lp_pool;
    patch::<LpPool>(&mut base, lp_pool, |p| p.cash -= 100_000 * USDC).await;
    let t = now(&mut base).await + 20;
    set_clock(&mut base, t).await;
    price_at(&mut base, 75.1, t - 16).await;
    assert_eq!(custom_error(adl(&mut base, Some(&admin), &alice.key(), pa, 1, CONTRACT).await), perr(PerpsError::StaleOraclePrice));
    price_at(&mut base, 75.1, t - 15).await;
    adl(&mut base, Some(&admin), &alice.key(), pa, 1, CONTRACT).await.unwrap();
    set_last_fill(&mut base, pa, t + 1).await;
    price_at(&mut base, 75.1, t).await;
    assert_eq!(custom_error(adl(&mut base, Some(&admin), &alice.key(), pa, 1, CONTRACT).await), perr(PerpsError::OraclePriceBeforeFill));
    price_at(&mut base, 75.1, t + 1).await;
    adl(&mut base, Some(&admin), &alice.key(), pa, 1, CONTRACT).await.unwrap();
    assert_eq!(position(&mut base, pa).await.size, 12_998 * CONTRACT);
}

/// settle_position_pnl keeps read_price's 60 s and no fill bound: it moves
/// a loss into cash and leaves equity and NAV unchanged at any price.
#[tokio::test]
async fn settle_position_pnl_keeps_the_60_s_read() {
    let mut base = start(ProgramTest::default()).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let p = open(&mut base, &alice, 0, 10, 5).await.unwrap(); // $150
    let t = now(&mut base).await + 100;
    set_clock(&mut base, t).await;
    price_at(&mut base, 74.0, t - 61).await;
    assert_eq!(custom_error(settle_pnl(&mut base, p).await), perr(PerpsError::StaleOraclePrice));
    price_at(&mut base, 74.0, t - 60).await;
    settle_pnl(&mut base, p).await.unwrap();
    assert_eq!(position(&mut base, p).await.collateral, 140 * USDC);
    // A fill newer than any price the pinned account has held
    set_last_fill(&mut base, p, t + 50).await;
    price_at(&mut base, 73.0, t - 30).await;
    settle_pnl(&mut base, p).await.unwrap();
    assert_eq!(position(&mut base, p).await.collateral, 130 * USDC);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Pending closes (D57 (11))
// ---------------------------------------------------------------------------

/// A partial stage-1 slice keeps a pending close (it closes the remainder
/// at its target time); a liquidation that closes the position in full,
/// at stage 1 or stage 2, voids it.
#[tokio::test]
async fn only_a_full_liquidation_voids_a_pending_close() {
    let mut base = start_with(ProgramTest::default(), staged()).await;
    let keeper = trader(&mut base, 0).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let bob = trader(&mut base, 100 * USDC).await;
    let carol = trader(&mut base, 1_000 * USDC).await;
    let pa = open(&mut base, &alice, 0, 100, 10).await.unwrap(); // $750
    let pb = open(&mut base, &bob, 0, 1, 10).await.unwrap(); // $7.50: a $71 remainder is under $100
    let pc = open(&mut base, &carol, 0, 100, 10).await.unwrap();
    for (p, nonce) in [(pa, 5), (pb, 6), (pc, 7)] {
        set_close_order_nonce(&mut base, p, nonce).await;
    }
    set_price(&mut base, 71.0).await;
    let ev = liquidate_event(&mut base, &keeper, &alice.key(), pa).await;
    assert!(ev.stage == 1 && ev.size_remaining > 0);
    let a = position(&mut base, pa).await;
    assert!(a.status == PositionStatus::Open);
    assert_eq!(a.close_order_nonce, 5);
    let ev = liquidate_event(&mut base, &keeper, &bob.key(), pb).await;
    assert_eq!((ev.stage, ev.size_remaining), (1, 0));
    let b = position(&mut base, pb).await;
    assert!(b.status == PositionStatus::Liquidated);
    assert_eq!(b.close_order_nonce, 0);
    // A gap to $60: carol is bankrupt, stage 2
    set_price(&mut base, 60.0).await;
    let ev = liquidate_event(&mut base, &keeper, &carol.key(), pc).await;
    assert_eq!((ev.stage, ev.size_remaining), (2, 0));
    let c = position(&mut base, pc).await;
    assert!(c.status == PositionStatus::Liquidated);
    assert_eq!(c.close_order_nonce, 0);
    assert_buckets(&mut base).await;
}

/// D57 (11) and a review finding: deficit-mode ADL is permissionless, the
/// owner included, and closes at the price of the moment, so on a position
/// with a pending close it would let the owner trade the close at t* for a
/// later price, or void it with a full slice. Neither the owner's one-unit
/// slice nor anyone's full ADL lands while the close is pending
/// (ClosePending), and nothing is written; once the close is resolved (its
/// execution or cancellation clears the nonce) both land. A full ADL of a
/// position with a close pending voids the close only in exposure mode, or
/// once settled (adl_apply).
#[tokio::test]
async fn a_deficit_adl_waits_for_a_pending_close() {
    let (mut base, bob, pb, _) = deficit_book().await;
    let bob_key = bob.key();
    set_close_order_nonce(&mut base, pb, 4).await;
    let before = raw(&mut base, pb).await.unwrap().data;
    let pending = perr(PerpsError::ClosePending);
    assert_eq!(custom_error(adl(&mut base, Some(&bob.kp), &bob_key, pb, 0, 1).await), pending);
    assert_eq!(custom_error(adl(&mut base, None, &bob_key, pb, 0, 0).await), pending);
    assert_eq!(raw(&mut base, pb).await.unwrap().data, before);
    set_close_order_nonce(&mut base, pb, 0).await;
    adl(&mut base, Some(&bob.kp), &bob_key, pb, 0, 1).await.unwrap();
    let b = position(&mut base, pb).await;
    assert!(b.status == PositionStatus::Open);
    assert_eq!(b.size, 100 * CONTRACT - 1);
    // More pending than bob's whole profit, so the D37 bound asks for all of it
    let lp_pool = base.lp_pool;
    patch::<LpPool>(&mut base, lp_pool, |p| p.pending_bad_debt_long += 10_000 * USDC).await;
    adl(&mut base, None, &bob_key, pb, 0, 0).await.unwrap();
    assert!(position(&mut base, pb).await.status == PositionStatus::Closed);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Opening positions
// ---------------------------------------------------------------------------

/// An Opening position (an open order's, until it fills) is refused by the
/// keeper-facing instructions with PositionAlreadyClosed, the error the
/// keeper treats as a race, and by add_margin with PositionNotOpen; nothing
/// is written. Once Open again, the same liquidation lands.
#[tokio::test]
async fn opening_positions_are_refused() {
    let mut base = start(ProgramTest::default()).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let keeper = trader(&mut base, 0).await;
    let p = open(&mut base, &alice, 0, 100, 10).await.unwrap();
    // Liquidatable, and a loser settle_position_pnl would take
    set_price(&mut base, 71.0).await;
    let before = raw(&mut base, p).await.unwrap().data;
    let free = user(&mut base, &alice.key()).await.collateral_balance;
    write_position(&mut base, p, STATUS_OFFSET, &[STATUS_OPENING]).await;
    assert!(position(&mut base, p).await.status == PositionStatus::Opening);
    let closed = perr(PerpsError::PositionAlreadyClosed);
    assert_eq!(custom_error(liquidate(&mut base, &keeper, &alice.key(), p).await), closed);
    assert_eq!(custom_error(adl(&mut base, None, &alice.key(), p, 0, 0).await), closed);
    assert_eq!(custom_error(settle_pnl(&mut base, p).await), closed);
    assert_eq!(custom_error(add_margin(&mut base, &alice, p, USDC).await), perr(PerpsError::PositionNotOpen));
    // A closed position stays PositionAlreadyClosed in add_margin
    write_position(&mut base, p, STATUS_OFFSET, &[STATUS_CLOSED]).await;
    assert_eq!(custom_error(add_margin(&mut base, &alice, p, USDC).await), closed);
    write_position(&mut base, p, STATUS_OFFSET, &[0]).await;
    assert_eq!(raw(&mut base, p).await.unwrap().data, before);
    assert_eq!(user(&mut base, &alice.key()).await.collateral_balance, free);
    liquidate(&mut base, &keeper, &alice.key(), p).await.unwrap();
    assert!(position(&mut base, p).await.status == PositionStatus::Liquidated);
}
