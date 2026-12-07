//! The delayed-order oracle reads (docs/lp-pool.md D57) on the shared
//! harness's accounts: `read_order_update` (the price rule at execute),
//! `read_pinned_publish_time` (commit's anchor) and `read_liq_price`
//! (liquidation's age and last-fill bounds). No instruction calls them until
//! milestones 5 to 7, so each test builds the accounts in the bank with the
//! harness (`set_pinned_window`, `post_update`, `set_feed`, `configure`),
//! loads them back and calls the reader on them directly, natively, as
//! `mainnet.rs` calls `read_price`.

use crate::support::*;
use anchor_lang::prelude::{AccountInfo, Pubkey as AnchorPubkey};
use perps_core::errors::PerpsError;
use perps_core::instructions::MarketConfigParams;
use perps_core::oracle::{
    read_liq_price, read_order_update, read_pinned_publish_time, read_price, read_price_at, read_price_max_age, OrderPrice,
    PriceRejection, MAX_PRICE_AGE_SECS,
};
use perps_core::price::adverse_price;
use perps_core::pyth_push::{push_feed_address, PYTH_PUSH_ORACLE_PRO, PYTH_RECEIVER_LEGACY, PYTH_RECEIVER_PRO};
use perps_core::pyth_receiver::{order_window, parse_price_update_v2, target_time, PriceUpdateV2View};
use perps_core::state::{Market, PoolParams, EXEC_GRACE_SECS};

/// Call `f` with `key`'s account as the bank holds it and the market as it
/// is now.
async fn on_account<R>(base: &mut Base, key: Pubkey, f: impl FnOnce(&AccountInfo, &Market) -> R) -> R {
    let m = market(base).await;
    let acct = raw(base, key).await.expect("account exists");
    let (key, owner): (AnchorPubkey, AnchorPubkey) = (key, acct.owner);
    let (mut lamports, mut data) = (acct.lamports, acct.data);
    let info = AccountInfo::new(&key, false, false, &mut lamports, &mut data, &owner, false);
    f(&info, &m)
}

/// `read_order_update` on `key` for an order with target time `t_star`
/// that snapshotted `feed_id` and `oracle_program`, with the window an
/// order committed now would carry (`exec_deadline - t* - EXEC_GRACE_SECS`).
async fn read_order(base: &mut Base, key: Pubkey, feed_id: [u8; 32], oracle_program: Pubkey, t_star: i64) -> anchor_lang::Result<OrderPrice> {
    on_account(base, key, |info, m| {
        let window = m.order_exec_deadline(t_star).unwrap() - t_star - EXEC_GRACE_SECS;
        read_order_update(info, m, &feed_id, &oracle_program, t_star, window)
    })
    .await
}

async fn pinned_publish_time(base: &mut Base, key: Pubkey) -> anchor_lang::Result<i64> {
    on_account(base, key, |info, m| read_pinned_publish_time(info, m)).await
}

async fn liq_price(base: &mut Base, now: i64, last_fill_publish_time: i64) -> anchor_lang::Result<u64> {
    let oracle = base.oracle;
    on_account(base, oracle, |info, m| read_liq_price(info, m, now, last_fill_publish_time)).await
}

fn code<T: std::fmt::Debug>(r: anchor_lang::Result<T>) -> u32 {
    match r.unwrap_err() {
        anchor_lang::error::Error::AnchorError(a) => a.error_code_number,
        other => panic!("not an AnchorError: {:?}", other),
    }
}

/// A Full OIL update at `dollars`, published at `publish` after `prev`.
fn oil(dollars: f64, publish: i64, prev: i64) -> PriceUpdateV2View {
    update_view(OIL_FEED_ID, pyth_dollars(dollars), 0, -8, publish, prev)
}

/// The OIL market on Pyth's pro Receiver, pinned to the push oracle's
/// shard-0 PDA (initialize_market requires it, D52), at `WEDNESDAY`.
async fn receiver_market() -> Base {
    let feed = FeedSetup {
        commodity: "OIL",
        oracle_program: PYTH_RECEIVER_PRO,
        oracle: push_feed_address(&PYTH_PUSH_ORACLE_PRO, &OIL_FEED_ID),
        account: feed_account(PriceUpdateV2View::new(OIL_FEED_ID, pyth_dollars(OIL_PRICE), 0, -8, WEDNESDAY).to_bytes(), PYTH_RECEIVER_PRO),
        feed_id: OIL_FEED_ID,
        clock: WEDNESDAY,
    };
    start_on_feed(ProgramTest::default(), PoolParams::neutral(), LP_SEED, feed).await
}

// --- read_order_update ----------------------------------------------------------

/// Under the tests' oracle program (not a Pyth Receiver) only the pinned
/// account is read: it fills an order while it holds the update for t*, and
/// refuses one from before t*, a later one and a late one.
#[tokio::test]
async fn the_pinned_account_fills_in_its_window() {
    let mut base = start(ProgramTest::default()).await;
    let pinned = base.oracle;
    let t_star = now(&mut base).await + 3;
    let outside = perps_err(PerpsError::PriceOutsideOrderWindow);

    set_pinned_window(&mut base, t_star - 1, t_star).await;
    let p = read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap();
    let want = OrderPrice {
        mid: 75_000_000,
        price: pyth_dollars(75.0),
        conf: 0,
        expo: -8,
        publish_time: t_star,
        prev_publish_time: t_star - 1,
        rejection: None,
    };
    assert_eq!(p, want);
    // Any gap before t*, and the last second of the 30 s window
    set_pinned_window(&mut base, t_star - 20, t_star + 30).await;
    assert_eq!(read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap().publish_time, t_star + 30);
    for (what, prev, publish) in [
        ("before t*", t_star - 2, t_star - 1),
        ("not the first after t*", t_star, t_star + 1),
        ("past the window", t_star - 1, t_star + 31),
        // What set_time leaves: prev == publish never qualifies
        ("prev == publish", t_star, t_star),
    ] {
        set_pinned_window(&mut base, prev, publish).await;
        assert_eq!(code(read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await), outside, "{}", what);
    }
    // set_time's restamp is the last case
    set_time(&mut base, t_star).await;
    assert_eq!(code(read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await), outside);
}

/// No age check: the window pins the update, so the update that fills an
/// order is one read_price would call stale at the times an execution can
/// run. That holds by the signature (read_order_update takes no clock and
/// reads no sysvar), so this only contrasts the two readers on the same
/// bytes; execute_order filling with the clock past t* + 60 s is
/// milestone 6's test.
#[tokio::test]
async fn an_order_update_has_no_age_limit() {
    let mut base = start(ProgramTest::default()).await;
    let pinned = base.oracle;
    let t_star = now(&mut base).await + 3;
    set_pinned_window(&mut base, t_star - 1, t_star).await;
    assert_eq!(read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap().mid, 75_000_000);
    for late in [MAX_PRICE_AGE_SECS as i64 + 1, 600, 86_400] {
        let t = t_star + late;
        assert_eq!(code(on_account(&mut base, pinned, |info, m| read_price(info, m, t)).await), perps_err(PerpsError::StaleOraclePrice), "{}", late);
    }
}

/// Under a non-Receiver oracle program anyone can write any price into an
/// account of their own, so an account other than the pinned one is
/// refused, whatever it holds.
#[tokio::test]
async fn other_accounts_are_refused_under_a_non_receiver_program() {
    let mut base = start(ProgramTest::default()).await;
    let t_star = now(&mut base).await + 3;
    let refused = perps_err(PerpsError::InvalidOracleAccount);
    let forged = post_update(&mut base, &oil(1.0, t_star, t_star - 1), PYTH_PROGRAM);
    assert_eq!(code(read_order(&mut base, forged, OIL_FEED_ID, PYTH_PROGRAM, t_star).await), refused);
    // Even the right update at the pinned price
    let view = qualifying_view(&mut base, OIL_FEED_ID, t_star).await;
    let copy = post_update(&mut base, &view, PYTH_PROGRAM);
    assert_eq!(code(read_order(&mut base, copy, OIL_FEED_ID, PYTH_PROGRAM, t_star).await), refused);
    // The same bytes in the pinned account fill
    let pinned = base.oracle;
    set_feed(&mut base, view.to_bytes(), PYTH_PROGRAM).await;
    assert_eq!(read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap().mid, 75_000_000);
}

/// The pinned account still has to be the order's update: its owner, Full,
/// and the feed id the order snapshotted, checked before the window.
#[tokio::test]
async fn the_pinned_account_must_be_a_verified_update_for_the_feed() {
    let mut base = start(ProgramTest::default()).await;
    let pinned = base.oracle;
    let t_star = now(&mut base).await + 3;
    let g = oil(75.0, t_star, t_star - 1);
    let late = oil(75.0, t_star + 60, t_star + 59);
    for (what, data, owner, snapshot_feed, snapshot_program, err) in [
        ("wrong owner", g.to_bytes(), Pubkey::new_unique(), OIL_FEED_ID, PYTH_PROGRAM, PerpsError::InvalidOracleAccount),
        ("system-owned", g.to_bytes(), system_program::ID, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::InvalidOracleAccount),
        ("other snapshot program", g.to_bytes(), PYTH_PROGRAM, OIL_FEED_ID, Pubkey::new_unique(), PerpsError::InvalidOracleAccount),
        ("truncated", g.to_bytes()[..132].to_vec(), PYTH_PROGRAM, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::InvalidOracleAccount),
        ("partial", g.to_partial_bytes(13), PYTH_PROGRAM, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::OracleNotFullyVerified),
        ("other feed id", PriceUpdateV2View { feed_id: [7; 32], ..g }.to_bytes(), PYTH_PROGRAM, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::OracleFeedIdMismatch),
        ("other snapshot feed id", g.to_bytes(), PYTH_PROGRAM, [7; 32], PYTH_PROGRAM, PerpsError::OracleFeedIdMismatch),
        // Order: the account before the window
        ("partial and late", late.to_partial_bytes(13), PYTH_PROGRAM, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::OracleNotFullyVerified),
        ("other feed id and late", PriceUpdateV2View { feed_id: [7; 32], ..late }.to_bytes(), PYTH_PROGRAM, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::OracleFeedIdMismatch),
        ("late", late.to_bytes(), PYTH_PROGRAM, OIL_FEED_ID, PYTH_PROGRAM, PerpsError::PriceOutsideOrderWindow),
    ] {
        set_feed(&mut base, data, owner).await;
        assert_eq!(code(read_order(&mut base, pinned, snapshot_feed, snapshot_program, t_star).await), perps_err(err), "{}", what);
    }
}

/// validate_price's refusals of the qualifying update come back in
/// `rejection`, not as errors: execute closes the order as not filled.
#[tokio::test]
async fn price_refusals_of_the_qualifying_update_are_outcomes() {
    let mut base = start(ProgramTest::default()).await;
    let pinned = base.oracle;
    let t_star = now(&mut base).await + 3;
    let g = oil(75.0, t_star, t_star - 1);
    for (what, v, rejection) in [
        // $75 ± 1.0001%
        ("wide confidence", PriceUpdateV2View { conf: 75_010_000, ..g }, PriceRejection::ConfidenceTooWide),
        ("negative price", PriceUpdateV2View { price: -3_763_000_000, ..g }, PriceRejection::Invalid),
        ("sub-micro price", PriceUpdateV2View { price: 99, ..g }, PriceRejection::Invalid),
    ] {
        set_feed(&mut base, v.to_bytes(), PYTH_PROGRAM).await;
        let p = read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap_or_else(|e| panic!("{}: {:?}", what, e));
        assert_eq!((p.mid, p.rejection, p.price, p.conf), (0, Some(rejection), v.price, v.conf), "{}", what);
        // Nor an adverse fill base: a refused update gives no price either way
        assert_eq!((p.adverse(true), p.adverse(false)), (None, None), "{}", what);
    }
    // The market's limits: a $80 floor, then a 3% confidence limit
    configure(&mut base, MarketConfigParams { min_oracle_price: usd(80.0), max_confidence_bps: 300, ..Default::default() }).await.unwrap();
    set_feed(&mut base, g.to_bytes(), PYTH_PROGRAM).await;
    let p = read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap();
    assert_eq!((p.mid, p.rejection, p.adverse(true), p.adverse(false)), (0, Some(PriceRejection::BelowFloor), None, None));
    let v = PriceUpdateV2View { price: pyth_dollars(81.0), conf: pyth_dollars(81.0 * 0.029) as u64, ..g };
    set_feed(&mut base, v.to_bytes(), PYTH_PROGRAM).await;
    let p = read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap();
    assert_eq!((p.mid, p.rejection), (81_000_000, None));
    // The adverse price for conf_adverse_fill markets: $81 ± $2.349
    assert_eq!((p.adverse(true), p.adverse(false)), (Some(83_349_000), Some(78_651_000)));
    // The same update over the 3% limit is refused, though adverse_price
    // alone would still price it ($81 ± $2.511)
    let wide = PriceUpdateV2View { conf: pyth_dollars(81.0 * 0.031) as u64, ..v };
    set_feed(&mut base, wide.to_bytes(), PYTH_PROGRAM).await;
    let p = read_order(&mut base, pinned, OIL_FEED_ID, PYTH_PROGRAM, t_star).await.unwrap();
    assert_eq!((p.mid, p.rejection, p.adverse(true), p.adverse(false)), (0, Some(PriceRejection::ConfidenceTooWide), None, None));
    assert!(adverse_price(p.price, p.conf, p.expo, true).is_some() && adverse_price(p.price, p.conf, p.expo, false).is_some());
}

/// Under a Pyth Receiver the update may sit in any account the Receiver
/// owns, as a keeper's post_update leaves it: a qualifying one fills at its
/// own price, and the rest are refused as on the pinned account.
#[tokio::test]
async fn a_receiver_owned_account_fills_under_a_receiver() {
    let mut base = receiver_market().await;
    let t_star = now(&mut base).await + 3;
    let rpro = PYTH_RECEIVER_PRO;

    let posted = post_update(&mut base, &oil(76.0, t_star, t_star - 1), rpro);
    let p = read_order(&mut base, posted, OIL_FEED_ID, rpro, t_star).await.unwrap();
    assert_eq!((p.mid, p.publish_time, p.prev_publish_time, p.rejection), (76_000_000, t_star, t_star - 1, None));

    let g = oil(76.0, t_star, t_star - 1);
    for (what, view, partial, owner, err) in [
        ("owned by the other Receiver", g, false, PYTH_RECEIVER_LEGACY, PerpsError::InvalidOracleAccount),
        ("owned by another program", g, false, Pubkey::new_unique(), PerpsError::InvalidOracleAccount),
        ("partial", g, true, rpro, PerpsError::OracleNotFullyVerified),
        ("other feed id", PriceUpdateV2View { feed_id: [7; 32], ..g }, false, rpro, PerpsError::OracleFeedIdMismatch),
        ("before t*", oil(76.0, t_star - 1, t_star - 2), false, rpro, PerpsError::PriceOutsideOrderWindow),
        ("not the first after t*", oil(76.0, t_star + 1, t_star), false, rpro, PerpsError::PriceOutsideOrderWindow),
        ("past the window", oil(76.0, t_star + 31, t_star - 1), false, rpro, PerpsError::PriceOutsideOrderWindow),
    ] {
        let key = Pubkey::new_unique();
        let data = if partial { view.to_partial_bytes(13) } else { view.to_bytes() };
        base.ctx.set_account(&key, &AccountSharedData::from(feed_account(data, owner)));
        assert_eq!(code(read_order(&mut base, key, OIL_FEED_ID, rpro, t_star).await), perps_err(err), "{}", what);
    }

    // The pinned push account fills too when it holds the update
    let pinned = base.oracle;
    set_pinned_window(&mut base, t_star - 1, t_star).await;
    assert_eq!(read_order(&mut base, pinned, OIL_FEED_ID, rpro, t_star).await.unwrap().mid, 75_000_000);
}

/// The order's snapshot decides, not the market's current feed: after a
/// rotation (here patched in) an update for the old feed id under the old
/// Receiver still fills, and one for the new feed id does not.
#[tokio::test]
async fn the_order_snapshot_decides_the_feed() {
    let mut base = receiver_market().await;
    let t_star = now(&mut base).await + 3;
    let market_key = base.market;
    patch::<Market>(&mut base, market_key, |m| {
        m.pyth_feed_id = [9; 32];
        m.oracle_program = PYTH_RECEIVER_LEGACY;
    })
    .await;
    let old = post_update(&mut base, &oil(77.0, t_star, t_star - 1), PYTH_RECEIVER_PRO);
    assert_eq!(read_order(&mut base, old, OIL_FEED_ID, PYTH_RECEIVER_PRO, t_star).await.unwrap().mid, 77_000_000);
    let new = post_update(&mut base, &update_view([9; 32], pyth_dollars(77.0), 0, -8, t_star, t_star - 1), PYTH_RECEIVER_LEGACY);
    assert_eq!(code(read_order(&mut base, new, OIL_FEED_ID, PYTH_RECEIVER_PRO, t_star).await), perps_err(PerpsError::InvalidOracleAccount));
    let new_pro = post_update(&mut base, &update_view([9; 32], pyth_dollars(77.0), 0, -8, t_star, t_star - 1), PYTH_RECEIVER_PRO);
    assert_eq!(code(read_order(&mut base, new_pro, OIL_FEED_ID, PYTH_RECEIVER_PRO, t_star).await), perps_err(PerpsError::OracleFeedIdMismatch));
}

// --- real mainnet bytes (D53) -------------------------------------------------------

const XAU_PRO: &[u8] = include_bytes!("../fixtures/mainnet_xau_usd_pro.bin");
const XAU_LEGACY: &[u8] = include_bytes!("../fixtures/mainnet_xau_usd_legacy.bin");
const XAU_LOCALNET_PUSHER: &[u8] = include_bytes!("../fixtures/localnet_pusher_xau_usd_pro.bin");

/// Every real Full update in the fixtures, with the Receiver that owns it.
fn real_updates() -> Vec<(&'static str, &'static [u8], Pubkey)> {
    vec![
        ("mainnet_xau_usd_pro", XAU_PRO, PYTH_RECEIVER_PRO),
        ("mainnet_xau_usd_legacy", XAU_LEGACY, PYTH_RECEIVER_LEGACY),
        ("mainnet_sol_usd_legacy", include_bytes!("../fixtures/mainnet_sol_usd_legacy.bin"), PYTH_RECEIVER_LEGACY),
        ("mainnet_sol_usd_pro", include_bytes!("../fixtures/mainnet_sol_usd_pro.bin"), PYTH_RECEIVER_PRO),
        ("mainnet_xag_usd_legacy", include_bytes!("../fixtures/mainnet_xag_usd_legacy.bin"), PYTH_RECEIVER_LEGACY),
        ("mainnet_usoilspot_legacy", include_bytes!("../fixtures/mainnet_usoilspot_legacy.bin"), PYTH_RECEIVER_LEGACY),
        ("localnet_pusher_xau_usd_pro", XAU_LOCALNET_PUSHER, PYTH_RECEIVER_PRO),
    ]
}

/// `raw · 10^expo` at 6 dp, truncated.
fn six_dp(raw: i64, expo: i32) -> u64 {
    let shift = expo + 6;
    if shift >= 0 {
        raw as u64 * 10u64.pow(shift as u32)
    } else {
        raw as u64 / 10u64.pow((-shift) as u32)
    }
}

/// Every real update links to the second before it (prev = publish − 1), so
/// it qualifies for exactly one target time, its own publish time, at every
/// window D57 (4) allows, and for none of the three seconds either side.
/// read_order_update agrees on the bytes as the Receiver holds them, pinned
/// or not; USOILSPOT's last update (8% confidence) is a not-filled outcome.
#[test]
fn each_real_update_qualifies_for_exactly_one_target() {
    for (file, bytes, receiver) in real_updates() {
        let v = parse_price_update_v2(bytes).unwrap_or_else(|r| panic!("{}: {:?}", file, r));
        assert_eq!(v.prev_publish_time, v.publish_time - 1, "{}", file);
        for window in [5i64, 30, 40] {
            for t in v.publish_time - 3..=v.publish_time + 3 {
                assert_eq!(order_window(v.prev_publish_time, v.publish_time, t, window).is_ok(), t == v.publish_time, "{} t* {}", file, t);
            }
        }
        let address = Pubkey::new_from_array(v.write_authority);
        for pinned in [address, Pubkey::new_unique()] {
            let market = Market { pyth_price_feed: pinned, oracle_program: receiver, pyth_feed_id: v.feed_id, ..Default::default() };
            let (key, owner): (AnchorPubkey, AnchorPubkey) = (address, receiver);
            let (mut lamports, mut data) = (1_823_520u64, bytes.to_vec());
            let info = AccountInfo::new(&key, false, false, &mut lamports, &mut data, &owner, false);
            for t in v.publish_time - 3..=v.publish_time + 3 {
                let r = read_order_update(&info, &market, &v.feed_id, &receiver, t, 30);
                if t != v.publish_time {
                    assert_eq!(code(r), perps_err(PerpsError::PriceOutsideOrderWindow), "{} t* {}", file, t);
                    continue;
                }
                let p = r.unwrap_or_else(|e| panic!("{}: {:?}", file, e));
                assert_eq!((p.publish_time, p.price, p.conf, p.expo), (v.publish_time, v.price, v.conf, v.exponent), "{}", file);
                if file == "mainnet_usoilspot_legacy" {
                    assert_eq!((p.mid, p.rejection), (0, Some(PriceRejection::ConfidenceTooWide)), "{}", file);
                    assert_eq!((p.adverse(true), p.adverse(false)), (None, None), "{}", file);
                } else {
                    assert_eq!((p.mid, p.rejection), (six_dp(v.price, v.exponent), None), "{}", file);
                }
            }
        }
    }
}

/// A GOLD market pinned to the real pro XAU/USD push account (published
/// 1_795_746_734) and committed at clock 1_795_746_770: t* = 770 + 3. The
/// legacy pair's real update (prev 772, publish 773), posted under the
/// market's Receiver, is the one that fills; the pinned pro update is too
/// early and the localnet pusher's (a day later) is not the first.
#[tokio::test]
async fn real_xau_updates_fill_at_their_target() {
    let pro = parse_price_update_v2(XAU_PRO).unwrap();
    let pinned = push_feed_address(&PYTH_PUSH_ORACLE_PRO, &pro.feed_id);
    let t_c = 1_795_746_770;
    let feed = FeedSetup {
        commodity: "GOLD",
        oracle_program: PYTH_RECEIVER_PRO,
        oracle: pinned,
        account: feed_account(XAU_PRO.to_vec(), PYTH_RECEIVER_PRO),
        feed_id: pro.feed_id,
        clock: t_c,
    };
    let mut base = start_on_feed(ProgramTest::default(), PoolParams::neutral(), LP_SEED, feed).await;
    let m = market(&mut base).await;
    let p_c = pinned_publish_time(&mut base, pinned).await.unwrap();
    assert_eq!(p_c, 1_795_746_734);
    let t_star = target_time(t_c, p_c, m.min_delay(), 0).unwrap();
    assert_eq!((t_star, m.order_target_time(t_c, p_c, 0)), (1_795_746_773, Some(1_795_746_773)));

    let legacy = post_update(&mut base, &parse_price_update_v2(XAU_LEGACY).unwrap(), PYTH_RECEIVER_PRO);
    let p = read_order(&mut base, legacy, pro.feed_id, PYTH_RECEIVER_PRO, t_star).await.unwrap();
    // $3,629.366
    assert_eq!((p.mid, p.publish_time, p.prev_publish_time, p.rejection), (3_629_366_000, 1_795_746_773, 1_795_746_772, None));

    let outside = perps_err(PerpsError::PriceOutsideOrderWindow);
    assert_eq!(code(read_order(&mut base, pinned, pro.feed_id, PYTH_RECEIVER_PRO, t_star).await), outside);
    let pusher = post_update(&mut base, &parse_price_update_v2(XAU_LOCALNET_PUSHER).unwrap(), PYTH_RECEIVER_PRO);
    assert_eq!(code(read_order(&mut base, pusher, pro.feed_id, PYTH_RECEIVER_PRO, t_star).await), outside);
}

// --- read_pinned_publish_time -------------------------------------------------------

/// Commit's anchor: the pinned account's publish time after the account
/// checks, whatever its price. Whatever its age holds by the signature
/// (read_pinned_publish_time takes no clock); the stale and future publish
/// times below only show that the value comes back as stored.
#[tokio::test]
async fn the_anchor_is_the_pinned_publish_time_at_any_age() {
    let mut base = start(ProgramTest::default()).await;
    let pinned = base.oracle;
    let t = now(&mut base).await;
    assert_eq!(pinned_publish_time(&mut base, pinned).await.unwrap(), t);
    // An hour stale, a minute ahead of the clock, an unusable price
    for (publish, price) in [(t - 3_600, 75.0), (t + 600, 75.0), (t - 59 * 60, -1.0)] {
        set_feed(&mut base, oil(price, publish, publish - 1).to_bytes(), PYTH_PROGRAM).await;
        assert_eq!(pinned_publish_time(&mut base, pinned).await.unwrap(), publish);
    }
    // Only the pinned account, and only a verified update for the feed
    let g = oil(75.0, t, t - 1);
    let other = post_update(&mut base, &g, PYTH_PROGRAM);
    assert_eq!(code(pinned_publish_time(&mut base, other).await), perps_err(PerpsError::InvalidOracleAccount));
    for (data, owner, err) in [
        (g.to_bytes(), Pubkey::new_unique(), PerpsError::InvalidOracleAccount),
        (g.to_bytes()[..100].to_vec(), PYTH_PROGRAM, PerpsError::InvalidOracleAccount),
        (g.to_partial_bytes(13), PYTH_PROGRAM, PerpsError::OracleNotFullyVerified),
        (PriceUpdateV2View { feed_id: [7; 32], ..g }.to_bytes(), PYTH_PROGRAM, PerpsError::OracleFeedIdMismatch),
    ] {
        set_feed(&mut base, data, owner).await;
        assert_eq!(code(pinned_publish_time(&mut base, pinned).await), perps_err(err));
    }
}

// --- read_price_at and its wrappers ---------------------------------------------------

/// read_price_at returns the publish time with read_price's price;
/// read_price and read_price_max_age are what they were.
#[tokio::test]
async fn read_price_at_returns_the_publish_time() {
    let mut base = start(ProgramTest::default()).await;
    let pinned = base.oracle;
    let t = now(&mut base).await;
    set_feed(&mut base, oil(75.0, t - 7, t - 8).to_bytes(), PYTH_PROGRAM).await;
    let (at, max_age, plain) = on_account(&mut base, pinned, |info, m| {
        (read_price_at(info, m, t, 60), read_price_max_age(info, m, t, 7), read_price(info, m, t))
    })
    .await;
    assert_eq!((at.unwrap(), max_age.unwrap(), plain.unwrap()), ((75_000_000, t - 7), 75_000_000, 75_000_000));
    let stale = on_account(&mut base, pinned, |info, m| read_price_max_age(info, m, t, 6)).await;
    assert_eq!(code(stale), perps_err(PerpsError::StaleOraclePrice));
}

// --- read_liq_price -----------------------------------------------------------------

/// liquidate's age bound is the market's liq_max_age_secs (15 by default),
/// inclusive, where read_price allows 60; 0 reads as the default.
#[tokio::test]
async fn liquidation_prices_are_at_most_liq_max_age_old() {
    let mut base = start(ProgramTest::default()).await;
    let t = now(&mut base).await;
    let stale = perps_err(PerpsError::StaleOraclePrice);
    assert_eq!(market(&mut base).await.liq_max_age_secs, 15);
    let at_age = |age: i64| oil(75.0, t - age, t - age - 1).to_bytes();
    for (bound, set) in [(15i64, None), (7, Some(7u32)), (60, Some(60)), (1, Some(1))] {
        if let Some(secs) = set {
            configure(&mut base, MarketConfigParams { liq_max_age_secs: secs, ..Default::default() }).await.unwrap();
        }
        set_feed(&mut base, at_age(bound), PYTH_PROGRAM).await;
        assert_eq!(liq_price(&mut base, t, 0).await.unwrap(), 75_000_000, "bound {}", bound);
        set_feed(&mut base, at_age(bound + 1), PYTH_PROGRAM).await;
        assert_eq!(code(liq_price(&mut base, t, 0).await), stale, "bound {}", bound);
    }
    // At the default, a price read_price takes is too old to liquidate on
    configure(&mut base, MarketConfigParams { liq_max_age_secs: 15, ..Default::default() }).await.unwrap();
    set_feed(&mut base, at_age(16), PYTH_PROGRAM).await;
    let oracle = base.oracle;
    assert_eq!(on_account(&mut base, oracle, |info, m| read_price(info, m, t)).await.unwrap(), 75_000_000);
    assert_eq!(code(liq_price(&mut base, t, 0).await), stale);
    // A market whose liq_max_age_secs is 0 (Default-built) uses 15
    let key = base.market;
    patch::<Market>(&mut base, key, |m| m.liq_max_age_secs = 0).await;
    set_feed(&mut base, at_age(15), PYTH_PROGRAM).await;
    assert!(liq_price(&mut base, t, 0).await.is_ok());
    set_feed(&mut base, at_age(16), PYTH_PROGRAM).await;
    assert_eq!(code(liq_price(&mut base, t, 0).await), stale);
    // validate_price still applies, as an error here
    set_feed(&mut base, PriceUpdateV2View { conf: 75_010_000, ..oil(75.0, t, t - 1) }.to_bytes(), PYTH_PROGRAM).await;
    assert_eq!(code(liq_price(&mut base, t, 0).await), perps_err(PerpsError::OracleConfidenceTooWide));
}

/// A position that filled at an update published at `f` cannot be
/// liquidated on a price published before `f` (OraclePriceBeforeFill), even
/// a fresh one; once the pinned account reaches `f` it can.
#[tokio::test]
async fn liquidation_prices_are_not_older_than_the_last_fill() {
    let mut base = start(ProgramTest::default()).await;
    let t = now(&mut base).await;
    let before = perps_err(PerpsError::OraclePriceBeforeFill);
    let p = t - 5;
    set_feed(&mut base, oil(75.0, p, p - 1).to_bytes(), PYTH_PROGRAM).await;
    for fill in [0, p - 100, p - 1, p] {
        assert_eq!(liq_price(&mut base, t, fill).await.unwrap(), 75_000_000, "fill {}", fill);
    }
    for fill in [p + 1, p + 2, t + 60] {
        assert_eq!(code(liq_price(&mut base, t, fill).await), before, "fill {}", fill);
    }
    // The pinned account catches up with the fill
    set_feed(&mut base, oil(75.0, p + 2, p + 1).to_bytes(), PYTH_PROGRAM).await;
    assert!(liq_price(&mut base, t, p + 2).await.is_ok());
    // A stale price is StaleOraclePrice first
    set_feed(&mut base, oil(75.0, t - 16, t - 17).to_bytes(), PYTH_PROGRAM).await;
    assert_eq!(code(liq_price(&mut base, t, t).await), perps_err(PerpsError::StaleOraclePrice));
}
