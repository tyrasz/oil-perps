//! `PriceUpdateV2` accounts the real Pyth Receivers wrote (docs/lp-pool.md
//! D57): the rebuilt mainnet XAU/USD update posted with `post_update`
//! (Full) through the pro and the legacy Receiver, with the Wormhole
//! program and guardian set cloned from mainnet, on a localnet, by
//! backend/pusher/e2e/receiver-post.sh (docs/pusher.md). That is the account
//! an executor posts for an order and passes to execute_order. Saved byte for
//! byte in `tests/fixtures/receiver/post_update_xau_usd_{pro,legacy}.bin`,
//! with their addresses and owners in `post_update_xau_usd.json`.
//!
//! An order fills at the first update at or after its target time t* and
//! at no other (`order_window`: prev_publish_time < t* <= publish_time).
//! With the Clock set, the order whose t* is the update's publish time
//! fills at it, unmodified. The order whose t* is its prev_publish_time is
//! refused it: for that order this update is the next one, after the
//! update published at t* itself. So is the order whose t* is a second past
//! it. Natively and on SBF.

use crate::support::*;
use anchor_lang::prelude::pubkey;
use perps_core::errors::PerpsError;
use perps_core::events::OrderCancelled;
use perps_core::pyth_push::{push_feed_address, PYTH_PUSH_ORACLE_LEGACY, PYTH_PUSH_ORACLE_PRO, PYTH_RECEIVER_LEGACY, PYTH_RECEIVER_PRO};
use perps_core::pyth_receiver::{parse_price_update_v2, set_publish_window, PRICE_UPDATE_V2_LEN};
use perps_core::state::{PoolParams, Position};

/// Order side (0 = long; not the venue's SIDE_* masks).
const LONG: u8 = 0;

/// The update's values, read off the bytes independently of the parser
/// (`struct.unpack` at the PriceUpdateV2 offsets) and as
/// `post_update_xau_usd.json` records them.
const XAU_HEX: &str = "765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2";
const PRICE: i64 = 3_652_722;
const CONF: u64 = 212;
const EXPO: i32 = -3;
const PUBLISH: i64 = 1_795_808_657;
const PREV: i64 = 1_795_808_656;
const EMA_PRICE: i64 = 3_642_310;
const EMA_CONF: u64 = 184;
/// receiver-post.sh's payer, which signed both posts as write authority
/// (the push oracle's accounts have their feed PDA there instead).
const POSTER: Pubkey = pubkey!("63ZwB4ZQdkbrkTAKMU18UHoA1t2HfZWFnz2Re3mRJkp9");
/// $3,652.722 ± $0.212 at 6 dp.
const PRICE_6DP: u64 = 3_652_722_000;
const CONF_6DP: u64 = 212_000;
/// D57 (5)'s default keeper fee, 0.10 USDC.
const KEEPER_FEE: u64 = 100_000;

fn xau() -> [u8; 32] {
    let mut id = [0u8; 32];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&XAU_HEX[2 * i..2 * i + 2], 16).unwrap();
    }
    id
}

struct Post {
    file: &'static str,
    bytes: &'static [u8],
    /// Where the Receiver wrote it (a fresh keypair's account)
    address: Pubkey,
    receiver: Pubkey,
    /// The pair's push oracle, whose shard-0 PDA a market on this Receiver pins
    push_oracle: Pubkey,
    posted_slot: u64,
}

fn posts() -> [Post; 2] {
    [
        Post {
            file: "post_update_xau_usd_pro.bin",
            bytes: include_bytes!("../fixtures/receiver/post_update_xau_usd_pro.bin"),
            address: pubkey!("DsvJCPx99NcFAfyvxEKbDMa69UCUMudQobVPNbHXwJ4R"),
            receiver: PYTH_RECEIVER_PRO,
            push_oracle: PYTH_PUSH_ORACLE_PRO,
            posted_slot: 36,
        },
        Post {
            file: "post_update_xau_usd_legacy.bin",
            bytes: include_bytes!("../fixtures/receiver/post_update_xau_usd_legacy.bin"),
            address: pubkey!("742KPe48EfsNmLAcgsdZjFGv8t7KaFAWUdCiy6stu6LH"),
            receiver: PYTH_RECEIVER_LEGACY,
            push_oracle: PYTH_PUSH_ORACLE_LEGACY,
            posted_slot: 77,
        },
    ]
}

/// The pusher's push of the same update into the pro pair's XAU feed PDA
/// (D54; `mainnet.rs` trades on it).
const PUSHED: &[u8] = include_bytes!("../fixtures/localnet_pusher_xau_usd_pro.bin");

/// Each post is a Full PriceUpdateV2 of the Receiver's size with the
/// update's values, written by the poster at the slot the JSON records. The
/// update is byte for byte the one the pusher pushed into the feed PDA, from
/// the verification level through the EMA confidence: only the write
/// authority and the posted slot differ.
#[test]
fn parser_reads_the_receiver_posts() {
    for p in posts() {
        assert_eq!(p.bytes.len(), PRICE_UPDATE_V2_LEN, "{}", p.file);
        let v = parse_price_update_v2(p.bytes).unwrap_or_else(|r| panic!("{}: {:?}", p.file, r));
        assert_eq!(v.feed_id, xau(), "{}", p.file);
        assert_eq!(Pubkey::new_from_array(v.write_authority), POSTER, "{}", p.file);
        assert_eq!(
            (v.price, v.conf, v.exponent, v.publish_time, v.prev_publish_time, v.ema_price, v.ema_conf, v.posted_slot),
            (PRICE, CONF, EXPO, PUBLISH, PREV, EMA_PRICE, EMA_CONF, p.posted_slot),
            "{}",
            p.file
        );
        assert_eq!(&p.bytes[40..125], &PUSHED[40..125], "{}", p.file);
        assert_ne!(&p.bytes[8..40], &PUSHED[8..40], "{}", p.file);
    }
}

/// A GOLD market on `p`'s Receiver, pinned to its pair's XAU shard-0 PDA,
/// created at 5 s past the update's publish time with the post's bytes in
/// the pinned account (the seed deposit reads them), the keeper fee at its
/// default. Then the pinned account is restamped to publish at `PREV - 3`,
/// the copy the commits anchor on, as `mainnet.rs` restamps.
async fn gold_market(p: &Post) -> Base {
    let feed = FeedSetup {
        commodity: "GOLD",
        oracle_program: p.receiver,
        oracle: push_feed_address(&p.push_oracle, &xau()),
        account: feed_account(p.bytes.to_vec(), p.receiver),
        feed_id: xau(),
        clock: PUBLISH + 5,
    };
    let mut base = start_on_feed(ProgramTest::default(), PoolParams::neutral(), LP_SEED, feed).await;
    set_keeper_fee(&mut base, KEEPER_FEE).await;
    let mut pinned = p.bytes.to_vec();
    set_publish_window(&mut pinned, PREV - 4, PREV - 3);
    set_feed(&mut base, pinned, p.receiver).await;
    base
}

/// Put `bytes` at `address`, owned by `receiver`, as post_update left them.
fn place(base: &mut Base, address: Pubkey, bytes: &[u8], receiver: Pubkey) {
    base.ctx.set_account(&address, &AccountSharedData::from(feed_account(bytes.to_vec(), receiver)));
}

/// Under each Receiver, with the post at the address the Receiver wrote it
/// to and the Clock set: commits at `PREV - 3`, `PUBLISH - 3` (twice) and
/// `PUBLISH - 2` on the pinned copy give t* = PREV, PUBLISH, PUBLISH and
/// PUBLISH + 1. A keeper executes with the post:
/// - before t*: OrderNotReady;
/// - the other Receiver's post of the same update: InvalidOracleAccount;
/// - at t* = PUBLISH, the post is the first update at or after t*: filled
///   at its price and times, the keeper paid its fee;
/// - t* = PREV: the post is the next update after the qualifying one
///   (NotFirst), PriceOutsideOrderWindow; at its deadline, PastExecDeadline
///   first;
/// - t* = PUBLISH + 1: published before t* (BeforeTarget), refused too;
/// - the second t* = PUBLISH order fills at the same post a second before
///   its deadline: the window bounds the update, not an age.
///
/// The refusals revert, so they pay no fee. The two refused orders expire
/// unfilled with their whole reserve returned, and the post's bytes are
/// never rewritten.
#[tokio::test]
async fn orders_fill_at_the_receiver_posted_update() {
    let [pro, legacy] = posts();
    for (p, other) in [(&pro, &legacy), (&legacy, &pro)] {
        let mut base = gold_market(p).await;
        let alice = trader(&mut base, 10_000 * USDC).await;
        let keeper = trader(&mut base, 0).await;
        let (a, maxc) = open_bounds(&mut base, LONG, CONTRACT, 5_000, 0).await;
        let mut orders = Vec::new();
        for clock in [PREV - 3, PUBLISH - 3, PUBLISH - 3, PUBLISH - 2] {
            set_clock(&mut base, clock).await;
            let order = commit_open(&mut base, &alice, LONG, CONTRACT, 5_000, a, maxc).await.unwrap_or_else(|e| panic!("{}: {:?}", p.file, e));
            orders.push((order, load_order(&mut base, order).await));
        }
        let targets: Vec<i64> = orders.iter().map(|(_, o)| o.target_time).collect();
        assert_eq!(targets, vec![PREV, PUBLISH, PUBLISH, PUBLISH + 1], "{}", p.file);
        assert!(orders.iter().all(|(_, o)| o.oracle_program == p.receiver && o.feed_id == xau()), "{}", p.file);
        let (b, a1, a2, d) = (orders[0].clone(), orders[1].clone(), orders[2].clone(), orders[3].clone());
        place(&mut base, p.address, p.bytes, p.receiver);
        place(&mut base, other.address, other.bytes, other.receiver);
        let exec = |base: &Base, (order, o): &(Pubkey, perps_core::state::PendingOrder), update: Pubkey| {
            execute_order_ix(base, &keeper.key(), *order, o, update, true)
        };
        let refused = perps_err(PerpsError::PriceOutsideOrderWindow);

        // A second before t* = PUBLISH: not ready, whichever update
        set_clock(&mut base, PUBLISH - 1).await;
        let ix = exec(&base, &a1, p.address);
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), perps_err(PerpsError::OrderNotReady), "{}", p.file);

        set_clock(&mut base, PUBLISH).await;
        // The same update through the other pair's Receiver: not this
        // order's oracle program
        let ix = exec(&base, &a1, other.address);
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), perps_err(PerpsError::InvalidOracleAccount), "{}", p.file);
        // t* = PREV: the qualifying update is the one published at PREV;
        // this post comes after it
        let ix = exec(&base, &b, p.address);
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), refused, "{}: t* = prev", p.file);
        let fee_before = user(&mut base, &keeper.key()).await.collateral_balance;
        assert_eq!(fee_before, 0, "{}: the refusals paid nothing", p.file);
        // t* = PUBLISH: the first update at or after t*
        let ix = exec(&base, &a1, p.address);
        let e = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).filled();
        assert_eq!(
            (e.executor, e.target_time, e.publish_time, e.prev_publish_time, e.oracle_price, e.conf, e.keeper_fee),
            (keeper.key(), PUBLISH, PUBLISH, PREV, PRICE_6DP, CONF_6DP, KEEPER_FEE),
            "{}",
            p.file
        );
        let pos: Position = load(&mut base, a1.1.position).await;
        // The house fills at the oracle price (no skew premium at neutral params)
        assert_eq!((pos.entry_price, pos.size, pos.last_fill_publish_time), (PRICE_6DP, CONTRACT, PUBLISH), "{}", p.file);
        assert_eq!(user(&mut base, &keeper.key()).await.collateral_balance, KEEPER_FEE, "{}", p.file);

        // t* = PUBLISH + 1: the post was published before it
        set_clock(&mut base, PUBLISH + 1).await;
        let ix = exec(&base, &d, p.address);
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), refused, "{}: t* = publish + 1", p.file);

        // At t* = PREV's deadline, a second before the second PUBLISH
        // order's: the first is past it (checked before the price), the
        // second still fills at the post, 44 s after its publish time (past
        // the 15 s liquidation age): its window bounds the update, not an age
        let last = a2.1.exec_deadline - 1;
        assert_eq!(b.1.exec_deadline, last, "{}", p.file);
        set_clock(&mut base, last).await;
        let ix = exec(&base, &b, p.address);
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), perps_err(PerpsError::PastExecDeadline), "{}", p.file);
        let ix = exec(&base, &a2, p.address);
        let e = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).filled();
        assert_eq!((e.target_time, e.publish_time, e.oracle_price), (PUBLISH, PUBLISH, PRICE_6DP), "{}", p.file);
        assert_eq!(user(&mut base, &keeper.key()).await.collateral_balance, 2 * KEEPER_FEE, "{}", p.file);

        // The refused orders expire unfilled; their reserves come back whole
        set_clock(&mut base, d.1.exec_deadline).await;
        let reserved_before = user(&mut base, &alice.key()).await.reserved_collateral;
        assert_eq!(reserved_before, b.1.reserved + d.1.reserved, "{}", p.file);
        for (order, o) in [&b, &d] {
            let ix = cancel_expired_ix(&base, &keeper.key(), *order, o);
            let c = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).cancelled();
            assert_eq!(c.cause, OrderCancelled::CAUSE_EXPIRED, "{}", p.file);
        }
        assert_eq!(user(&mut base, &alice.key()).await.reserved_collateral, 0, "{}", p.file);
        // The Receiver's bytes, as it wrote them
        for q in [p, other] {
            assert_eq!(raw(&mut base, q.address).await.unwrap().data, q.bytes, "{}", q.file);
        }
    }
}
