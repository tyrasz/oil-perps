use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::pyth_receiver::{is_fresh, order_window, parse_price_update_v2, ParseRejection, PriceUpdateV2View};
use crate::state::Market;

pub use crate::price::*;

/// Read the market's Pyth feed and return a validated 6-decimal price.
pub fn read_price(feed: &AccountInfo, market: &Market, now: i64) -> Result<u64> {
    read_price_max_age(feed, market, now, MAX_PRICE_AGE_SECS)
}

/// `read_price` with a tighter staleness limit, for venues whose quotes must
/// not be filled against an old price. `read_price_at`'s checks.
pub fn read_price_max_age(feed: &AccountInfo, market: &Market, now: i64, max_age_secs: u64) -> Result<u64> {
    read_price_at(feed, market, now, max_age_secs).map(|(price, _)| price)
}

/// The market's pinned price and the `publish_time` of the update it came
/// from, which a fill records so a later liquidation can be held to it
/// (`read_liq_price`, D57).
///
/// Checks, in order (docs/lp-pool.md D47): the pinned account
/// (`market.pyth_price_feed`; every caller's Accounts constraint already
/// refuses another key with ConstraintRaw), its owner
/// (`market.oracle_program`), a `Full` Pyth Receiver `PriceUpdateV2` for
/// `market.pyth_feed_id`, `pyth_receiver::is_fresh` (at most `max_age_secs`
/// old, at most `MAX_FUTURE_PUBLISH_SECS` ahead; D52), then
/// `validate_price` (confidence, floor, 6-dp normalization).
#[inline(never)]
pub fn read_price_at(feed: &AccountInfo, market: &Market, now: i64, max_age_secs: u64) -> Result<(u64, i64)> {
    require_keys_eq!(*feed.key, market.pyth_price_feed, PerpsError::InvalidOracleAccount);
    let update = load_update(feed, &market.oracle_program, &market.pyth_feed_id)?;
    require!(is_fresh(update.publish_time, now, max_age_secs), PerpsError::StaleOraclePrice);
    let price = validated_price(&update, market).map_err(|rejection| price_rejection_error(rejection, &update))?;
    Ok((price, update.publish_time))
}

/// `validate_price` of `update` under the market's confidence limit
/// (`max_confidence_bps`) and floor (`min_oracle_price`): the 6-dp price,
/// or why it is refused. The readers turn a refusal into an error with
/// `price_rejection_error`; `read_order_update` returns it instead.
pub fn validated_price(update: &PriceUpdateV2View, market: &Market) -> core::result::Result<u64, PriceRejection> {
    validate_price(update.price, update.conf, update.exponent, market.max_confidence_bps, market.min_oracle_price)
}

/// The error for a `validate_price` refusal of `update`, logged with the
/// update's price, confidence and exponent.
pub fn price_rejection_error(rejection: PriceRejection, update: &PriceUpdateV2View) -> Error {
    log_price_rejection(rejection, update);
    price_rejection_code(rejection).into()
}

/// The error of a `validate_price` refusal: InvalidOraclePrice,
/// OracleConfidenceTooWide or OraclePriceBelowFloor. An order's execution
/// reports it as the reason it did not fill.
pub fn price_rejection_code(rejection: PriceRejection) -> PerpsError {
    match rejection {
        PriceRejection::Invalid => PerpsError::InvalidOraclePrice,
        PriceRejection::ConfidenceTooWide => PerpsError::OracleConfidenceTooWide,
        PriceRejection::BelowFloor => PerpsError::OraclePriceBelowFloor,
    }
}

fn log_price_rejection(rejection: PriceRejection, update: &PriceUpdateV2View) {
    msg!("Oracle price rejected: {:?} (price={}, conf={}, expo={})", rejection, update.price, update.conf, update.exponent);
}

/// A fully verified `PriceUpdateV2` owned by `oracle_program` for `feed_id`,
/// whatever its age or price. `initialize_market` and the feed rotation
/// also check the address (`load_pinnable_update`).
#[inline(never)]
pub fn load_update(feed: &AccountInfo, oracle_program: &Pubkey, feed_id: &[u8; 32]) -> Result<PriceUpdateV2View> {
    require_keys_eq!(*feed.owner, *oracle_program, PerpsError::InvalidOracleAccount);
    let update = {
        let data = feed.try_borrow_data().map_err(|_| PerpsError::InvalidOracleAccount)?;
        parse_price_update_v2(&data).map_err(|rejection| -> PerpsError {
            msg!("Oracle account rejected: {:?}", rejection);
            match rejection {
                ParseRejection::NotFullyVerified => PerpsError::OracleNotFullyVerified,
                ParseRejection::TooShort | ParseRejection::WrongDiscriminator | ParseRejection::BadVerificationLevel => {
                    PerpsError::InvalidOracleAccount
                }
            }
        })?
    };
    require!(update.feed_id == *feed_id, PerpsError::OracleFeedIdMismatch);
    Ok(update)
}

/// `load_update`, then, where `oracle_program` is a Pyth Receiver, that
/// `feed` is the push oracle's shard-0 account for `feed_id`
/// (`pyth_push::is_pinnable_feed`, D52); `InvalidOracleAccount` otherwise.
/// What `initialize_market` and the feed rotation accept as a market's feed.
#[inline(never)]
pub fn load_pinnable_update(feed: &AccountInfo, oracle_program: &Pubkey, feed_id: &[u8; 32]) -> Result<PriceUpdateV2View> {
    let update = load_update(feed, oracle_program, feed_id)?;
    if !crate::pyth_push::is_pinnable_feed(feed.key, oracle_program, feed_id) {
        msg!("Oracle account rejected: not the push oracle's shard-0 feed account for this feed id");
        return err!(PerpsError::InvalidOracleAccount);
    }
    Ok(update)
}

// --- Delayed orders (docs/lp-pool.md D57) ------------------------------------

/// An order commit's anchor `p_c`: the `publish_time` of the market's pinned
/// feed account. `load_update`'s checks (owner, Full, feed id) on the pinned
/// key, and no age or price check: a stale `p_c` only leaves t* to the
/// clock term (`pyth_receiver::target_time`), and commit accepts a stale
/// anchor (D57 (11)), so an order can be committed while the pusher is
/// behind.
#[inline(never)]
pub fn read_pinned_publish_time(feed: &AccountInfo, market: &Market) -> Result<i64> {
    require_keys_eq!(*feed.key, market.pyth_price_feed, PerpsError::InvalidOracleAccount);
    Ok(load_update(feed, &market.oracle_program, &market.pyth_feed_id)?.publish_time)
}

/// `read_pinned_publish_time` and the pinned price under `validate_price`
/// (refused with `price_rejection_error`'s error): commit_order's anchor
/// p_c, and the price it checks an open's caps at under cap option A
/// (D57 (1)). No age check, as for the anchor: a stale pinned price values
/// the caps at the last pushed price, the drift from commit to t* that
/// option A accepts.
#[inline(never)]
pub fn read_pinned_anchor(feed: &AccountInfo, market: &Market) -> Result<(i64, u64)> {
    require_keys_eq!(*feed.key, market.pyth_price_feed, PerpsError::InvalidOracleAccount);
    let update = load_update(feed, &market.oracle_program, &market.pyth_feed_id)?;
    let price = validated_price(&update, market).map_err(|rejection| price_rejection_error(rejection, &update))?;
    Ok((update.publish_time, price))
}

/// The update an order fills at, as `read_order_update` found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderPrice {
    /// `validate_price`'s 6-dp price under the market's limits; 0 when
    /// `rejection` is set.
    pub mid: u64,
    /// The raw update: `price · 10^expo` ± `conf`.
    pub price: i64,
    pub conf: u64,
    pub expo: i32,
    pub publish_time: i64,
    pub prev_publish_time: i64,
    /// Set when the update is the order's one qualifying update but
    /// `validate_price` refuses it (confidence too wide, below the floor,
    /// unrepresentable). Not an error: nobody chose that update, so execute
    /// closes the order as not filled, with no keeper fee, rather than
    /// reverting.
    pub rejection: Option<PriceRejection>,
}

impl OrderPrice {
    /// The fill base moved against the trader by the confidence
    /// (`adverse_price`), for markets with `conf_adverse_fill`. `None` when
    /// `validate_price` refused the update (`rejection` is set, as `mid` is
    /// then 0), so a refused update gives no fill price on either path, and
    /// where `adverse_price` gives none.
    pub fn adverse(&self, buy: bool) -> Option<u64> {
        if self.rejection.is_some() {
            return None;
        }
        adverse_price(self.price, self.conf, self.expo, buy)
    }
}

/// The update an order with target time `target_time` fills at (the price
/// rule, `pyth_receiver::order_window`). `feed_id` and `oracle_program` are
/// the order's snapshot from commit; `window_secs` is its publish window,
/// `exec_deadline − target_time − EXEC_GRACE_SECS`, so a config change after
/// the commit does not move it.
///
/// Checks, in order:
/// - the account: the market's pinned feed account, or, only where
///   `oracle_program` is one of Pyth's Receivers
///   (`pyth_push::is_pyth_receiver`), any other account. Receiver ownership
///   proves a Wormhole-verified update, and the keeper posts the qualifying
///   one into an account of its own because the pinned account may already
///   have moved past it. Under any other owner (the localnet mock, the
///   tests' program) anyone can write any price, so another account is
///   `InvalidOracleAccount`;
/// - `load_update` with the snapshot: owner `oracle_program`
///   (`InvalidOracleAccount`), Full (`OracleNotFullyVerified`), `feed_id`
///   (`OracleFeedIdMismatch`);
/// - `order_window` (`PriceOutsideOrderWindow`, logging the times);
/// - `validated_price` under the market's current limits, returned in
///   `rejection` rather than as an error.
///
/// No age check (`is_fresh`): the window pins the update to t*, and the
/// order's `exec_deadline` bounds how late it can be used, so an update
/// older than `MAX_PRICE_AGE_SECS` still fills an order whose window it is.
#[inline(never)]
pub fn read_order_update(
    update: &AccountInfo,
    market: &Market,
    feed_id: &[u8; 32],
    oracle_program: &Pubkey,
    target_time: i64,
    window_secs: i64,
) -> Result<OrderPrice> {
    if *update.key != market.pyth_price_feed && !crate::pyth_push::is_pyth_receiver(oracle_program) {
        msg!("Oracle account rejected: only the pinned feed account is trusted under a non-Receiver oracle program");
        return err!(PerpsError::InvalidOracleAccount);
    }
    let u = load_update(update, oracle_program, feed_id)?;
    if let Err(rejection) = order_window(u.prev_publish_time, u.publish_time, target_time, window_secs) {
        msg!(
            "Oracle update outside the order window: {:?} (prev_publish_time={}, publish_time={}, target_time={}, window={})",
            rejection,
            u.prev_publish_time,
            u.publish_time,
            target_time,
            window_secs
        );
        return err!(PerpsError::PriceOutsideOrderWindow);
    }
    let (mid, rejection) = match validated_price(&u, market) {
        Ok(mid) => (mid, None),
        Err(rejection) => {
            log_price_rejection(rejection, &u);
            (0, Some(rejection))
        }
    };
    Ok(OrderPrice {
        mid,
        price: u.price,
        conf: u.conf,
        expo: u.exponent,
        publish_time: u.publish_time,
        prev_publish_time: u.prev_publish_time,
        rejection,
    })
}

/// The pinned price liquidate and adl act on (D57 (2)): `read_price_at`
/// with the market's `liq_max_age()` (15 s by default, not 60), and not
/// published before `last_fill_publish_time`, the update the position last
/// filled at (`OraclePriceBeforeFill`). An order can fill from an update
/// newer than the pinned account holds, so without the second bound a
/// liquidator could act on a price from before the fill. Comparing two
/// publish times keeps that bound whatever the cluster clock does. A
/// position with no recorded fill time (0) is held to the age only.
#[inline(never)]
pub fn read_liq_price(feed: &AccountInfo, market: &Market, now: i64, last_fill_publish_time: i64) -> Result<u64> {
    read_liq_price_at(feed, market, now, last_fill_publish_time).map(|(price, _)| price)
}

/// `read_liq_price` and the `publish_time` of the update the price came
/// from, which `PositionLiquidated` reports so the liquidator's choice of
/// update within the bounds can be monitored.
#[inline(never)]
pub fn read_liq_price_at(feed: &AccountInfo, market: &Market, now: i64, last_fill_publish_time: i64) -> Result<(u64, i64)> {
    let (price, publish_time) = read_price_at(feed, market, now, market.liq_max_age())?;
    if publish_time < last_fill_publish_time {
        msg!("Oracle price published at {} is older than the position's last fill at {}", publish_time, last_fill_publish_time);
        return err!(PerpsError::OraclePriceBeforeFill);
    }
    Ok((price, publish_time))
}
