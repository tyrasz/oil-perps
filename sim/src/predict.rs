//! Which error, if any, each instruction the simulation sends must fail with,
//! predicted from the spec's check order (docs/venue-settlement.md 1.5, 5.3,
//! 6.2; docs/lp-pool.md §4-§10 and §12 for every pool rejection). The venue
//! and approval checks are here; every instruction that touches the LP pool
//! (open, close, liquidate, funding, ADL, settle_pnl, LP flows, ...) is run
//! through `model`, whose Err is the prediction. Every transaction carries
//! its prediction: a failure with any other error is unexpected (invariant 6),
//! and a predicted rejection that lands is a violation (invariant 10).

use crate::model;
use perps_core::instructions::VenueApprovalParams;
use perps_core::state::{Market, Side, Venue, VenueApproval};

/// `(program, error)` as the chain decoder names a failure.
pub type Rej = (&'static str, &'static str);

pub const fn core(code: &'static str) -> Rej {
    ("perps_core", code)
}

/// Read-price staleness limit of open, close, liquidate and funding (price.rs).
pub const MAX_PRICE_AGE_SECS: u64 = 60;
/// The confidence limit when the market sets none.
pub const DEFAULT_MAX_CONFIDENCE_BPS: u32 = 100;

/// The oracle as last published.
#[derive(Clone, Copy, Debug)]
pub struct OracleView {
    pub price: u64,
    pub conf: u64,
    pub published_at: i64,
}

pub fn oracle(m: &Market, o: &OracleView, now: i64, max_age: u64) -> Option<Rej> {
    if !perps_core::pyth_receiver::is_fresh(o.published_at, now, max_age) {
        return Some(core("StaleOraclePrice"));
    }
    let limit = if m.max_confidence_bps == 0 { DEFAULT_MAX_CONFIDENCE_BPS } else { m.max_confidence_bps };
    if o.conf as u128 * 10_000 > o.price as u128 * limit as u128 {
        return Some(core("OracleConfidenceTooWide"));
    }
    if o.price < m.min_oracle_price {
        return Some(core("OraclePriceBelowFloor"));
    }
    None
}

fn settled(m: &Market) -> bool {
    m.settlement_price > 0
}

/// The price a settled market closes at, else the oracle.
pub fn close_mark(m: &Market, o: &OracleView) -> u64 {
    if settled(m) {
        m.settlement_price
    } else {
        o.price
    }
}

/// withdraw_collateral of `amount` from `free`, paid from a vault holding `vault`.
pub fn withdraw(free: u64, amount: u64, vault: u64) -> Option<Rej> {
    if free < amount {
        return Some(core("InsufficientCollateral"));
    }
    if vault < amount {
        // The vault is short: the realised form of the solvency finding
        return Some(("spl_token", "Custom(1)"));
    }
    None
}

/// An approval's bounds, as written by approve or update, or as stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terms {
    pub allowance: u64,
    pub max_leverage: u32,
    pub max_buy_price: u64,
    pub min_sell_price: u64,
    pub max_price_deviation_bps: u16,
    pub expires_at: i64,
    pub allowed_sides: u8,
}

impl From<&VenueApprovalParams> for Terms {
    fn from(p: &VenueApprovalParams) -> Terms {
        Terms {
            allowance: p.allowance, max_leverage: p.max_leverage, max_buy_price: p.max_buy_price, min_sell_price: p.min_sell_price,
            max_price_deviation_bps: p.max_price_deviation_bps, expires_at: p.expires_at, allowed_sides: p.allowed_sides,
        }
    }
}

impl From<&VenueApproval> for Terms {
    fn from(a: &VenueApproval) -> Terms {
        Terms {
            allowance: a.allowance, max_leverage: a.max_leverage, max_buy_price: a.max_buy_price, min_sell_price: a.min_sell_price,
            max_price_deviation_bps: a.max_price_deviation_bps, expires_at: a.expires_at, allowed_sides: a.allowed_sides,
        }
    }
}

/// approve_venue / update_venue_approval parameter validation.
pub fn approval_params(m: &Market, t: &Terms, now: i64) -> Option<Rej> {
    let ok = t.max_leverage > 0
        && t.max_leverage <= m.max_leverage
        && t.max_price_deviation_bps <= 10_000
        && t.expires_at > now
        && t.expires_at <= now + 90 * 86_400
        && t.allowed_sides != 0
        && t.allowed_sides & !3 == 0;
    if ok {
        None
    } else {
        Some(core("InvalidApprovalParams"))
    }
}

/// One party of a venue fill.
#[derive(Clone, Copy)]
pub struct Leg {
    pub side: Side,
    pub leverage: u32,
    pub free: u64,
    /// The approval as it will stand when the fill runs (None: no account)
    pub approval: Option<Terms>,
}

/// The margin each leg posts, when the fill lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillMargins {
    pub taker: u64,
    pub maker: u64,
}

/// The side bits of `allowed_sides`.
pub fn side_bit(side: Side) -> u8 {
    match side {
        Side::Long => 1,
        Side::Short => 2,
    }
}

/// take_margin for one leg (venue_fill runs it for the taker, then the maker).
pub fn leg(m: &Market, l: &Leg, size: u64, price: u64, oracle: u64, now: i64) -> Result<u64, Rej> {
    let a = l.approval.expect("checked by the caller");
    if l.leverage == 0 || l.leverage > m.max_leverage {
        return Err(core("ExcessiveLeverage"));
    }
    if l.leverage > a.max_leverage {
        return Err(core("ApprovalLeverageExceeded"));
    }
    if now > a.expires_at {
        return Err(core("ApprovalExpired"));
    }
    if a.allowed_sides & side_bit(l.side) == 0 {
        return Err(core("ApprovalSideNotAllowed"));
    }
    let within_limit = match l.side {
        Side::Long => a.max_buy_price == 0 || price <= a.max_buy_price,
        Side::Short => a.min_sell_price == 0 || price >= a.min_sell_price,
    };
    if !within_limit {
        return Err(core("ApprovalLimitPrice"));
    }
    if !model::within_adverse(l.side, price, oracle, a.max_price_deviation_bps) {
        return Err(core("ApprovalPriceDeviation"));
    }
    let c = model::venue_margin(m, l.side, size, price, oracle, l.leverage, now).ok_or(core("ExcessiveLeverage"))?;
    if l.free < c {
        return Err(core("InsufficientCollateral"));
    }
    if a.allowance < c {
        return Err(core("ApprovalAllowanceExceeded"));
    }
    Ok(c)
}

/// venue_fill, reached by CPI from a venue whose own checks passed. Account
/// constraints first (in field order), then the handler. Its first handler
/// check, `PoolHasNoLps`, cannot fail in the sim: the seed's dead shares
/// never leave (D11).
#[allow(clippy::too_many_arguments)]
pub fn venue_fill(
    m: &Market, fills_paused: bool, venue: &Venue, o: &OracleView, now: i64, signers: u8, self_trade: bool,
    size: u64, price: u64, taker: &Leg, maker: &Leg,
) -> Result<FillMargins, Rej> {
    if fills_paused {
        return Err(core("VenueFillsPaused"));
    }
    if m.is_paused {
        return Err(core("MarketPaused"));
    }
    if !venue.enabled {
        return Err(core("VenueDisabled"));
    }
    if taker.approval.is_none() {
        return Err(core("AccountNotInitialized"));
    }
    if self_trade {
        return Err(core("SelfTrade"));
    }
    if maker.approval.is_none() {
        return Err(core("AccountNotInitialized"));
    }
    if settled(m) {
        return Err(core("MarketSettled"));
    }
    if !model::in_session(m, now) {
        return Err(core("MarketClosed"));
    }
    if size == 0 || price == 0 {
        return Err(core("InvalidFillParams"));
    }
    if signers < venue.min_signers {
        return Err(core("MissingSigner"));
    }
    if let Some(r) = oracle(m, o, now, venue.max_oracle_age_secs as u64) {
        return Err(r);
    }
    if !model::within_band(price, o.price, venue.max_price_deviation_bps) {
        return Err(core("FillPriceOutOfBand"));
    }
    let n = model::notional(size, price);
    if n == 0 {
        return Err(core("InvalidFillParams"));
    }
    if n > venue.max_fill_notional as i128 {
        return Err(core("FillTooLarge"));
    }
    // Counting the pending orders' reserved OI (D57 (1))
    let fits_long = model::oi_fits(m.long_open_interest, m.pending_long_oi, size, m.max_open_interest);
    let fits_short = model::oi_fits(m.short_open_interest, m.pending_short_oi, size, m.max_open_interest);
    if !(fits_long && fits_short) {
        return Err(core("OpenInterestCapExceeded"));
    }
    let t = leg(m, taker, size, price, o.price, now)?;
    let k = leg(m, maker, size, price, o.price, now)?;
    Ok(FillMargins { taker: t, maker: k })
}

/// mm-registry fill_quote's own checks (spec 5.3), before its CPI. Returns
/// the fill size and price.
pub fn fill_quote(q: &mm_registry::TwoSidedQuote, now: i64, taker_is_mm: bool, size: u64, is_buy: bool, limit: u64) -> Result<(u64, u64), Rej> {
    let mm = |c| ("mm_registry", c);
    if !q.is_active {
        return Err(mm("QuoteNotActive"));
    }
    if q.expires_at > 0 && now > q.expires_at {
        return Err(mm("QuoteExpired"));
    }
    if !(q.leverage > 0 && q.expires_at > 0 && q.expires_at <= now + 86_400) {
        return Err(mm("QuoteNotFillable"));
    }
    if taker_is_mm {
        return Err(mm("SelfTrade"));
    }
    if limit == 0 {
        return Err(mm("InvalidPrice"));
    }
    let (price, remaining) = if is_buy { (q.ask_price, q.ask_remaining) } else { (q.bid_price, q.bid_remaining) };
    if remaining == 0 {
        return Err(mm("FillSizeExceedsRemaining"));
    }
    if !(if is_buy { price <= limit } else { price >= limit }) {
        return Err(mm("PriceWorseThanLimit"));
    }
    // allow_partial is always set
    let fill = size.min(remaining);
    if !(fill > 0 && (fill >= q.min_fill_size || fill == remaining)) {
        return Err(mm("FillSizeTooSmall"));
    }
    Ok((fill, price))
}

/// orderbook match_orders' own checks (spec 6.2, A5), before its CPI. Returns
/// the fill size.
pub fn match_orders(bid: &orderbook::Order, ask: &orderbook::Order, now: i64, max_fill_size: u64) -> Result<u64, Rej> {
    use orderbook::{OrderStatus, OrderType};
    let ob = |c| ("orderbook", c);
    for o in [bid, ask] {
        if !(o.status == OrderStatus::Open || o.status == OrderStatus::PartiallyFilled) {
            return Err(ob("InvalidOrder"));
        }
        if o.order_type != OrderType::Limit {
            return Err(ob("UnsupportedOrderType"));
        }
        if o.leverage == 0 {
            return Err(ob("LegacyOrder"));
        }
        if now > o.expires_at {
            return Err(ob("OrderExpired"));
        }
        if o.fills >= o.max_fills {
            return Err(ob("RentDepositExhausted"));
        }
    }
    if bid.owner == ask.owner {
        return Err(ob("SelfTrade"));
    }
    if bid.price < ask.price {
        return Err(ob("PriceMismatch"));
    }
    let (rb, ra) = (bid.size - bid.filled_size, ask.size - ask.filled_size);
    let crossing = rb.min(ra);
    let fill = if max_fill_size > 0 { crossing.min(max_fill_size) } else { crossing };
    if !((fill >= bid.min_fill_size || fill == rb) && (fill >= ask.min_fill_size || fill == ra)) {
        return Err(ob("FillTooSmall"));
    }
    Ok(fill)
}

/// The probes' sets (adversary.rs): every rejection of the LP pool
/// (docs/lp-pool.md §12) an instruction can give, the profit-close
/// quiet time, params validation, the market gates in front of them, and
/// the delayed orders' own (D57).
pub const PROBE_ERRORS: [&str; 56] = [
    "PoolExposureLimit", "PoolWeekendExposureLimit", "AccountExposureLimit", "PoolAdlPending", "PoolCashInsufficient",
    "PoolWithdrawalsBlocked", "PoolCapWouldBreach", "PoolCashCapExceeded", "PoolInsolvent", "SlippageExceeded",
    "InvalidLpAmount", "InsufficientShares", "WithdrawalPending", "NoWithdrawalPending", "WithdrawalDelayNotElapsed",
    "NothingToSweep", "NothingToSettle", "SettleWouldBankrupt", "AdlUnauthorized", "AdlNotRequired", "AdlWrongSide",
    "AdlCandidateNotProfitable", "AdlScoreBelowFloor", "AdlOvershoot", "BadDebtNotStale", "FundingNotDue",
    "PoolDrawdownFreeze", "LpFlowWindowClosed", "FundingStale", "WithdrawalExpired",
    "ProfitCloseQuiet", "InvalidPoolParams", "MarketPaused", "MarketClosed", "MarketSettled", "InvalidPositionReduction",
    "StaleOraclePrice", "OracleConfidenceTooWide", "OraclePriceBelowFloor",
    // Delayed orders (D57)
    "ClockBehindFeed", "PriceBoundRequired", "PriceOutsideOrderWindow", "PastExecDeadline", "OrderNotReady", "BeforeExecDeadline",
    "ClosePending", "WithdrawalClaimPending", "OracleFeedIdMismatch", "InvalidOracleAccount", "PoolParamsChangePending",
    "OracleChangePending", "MaxCollateralExceeded", "OpenInterestCapExceeded", "InsufficientCollateral", "PositionNotOpen",
    "ExcessiveLeverage",
];

/// What an open commit may be refused with in the agents' own trading: the
/// pinned price's checks, the pool's caps of option A at the pinned price
/// (D57 (1)), and the rules that hold commits while a change is due.
const COMMIT_ORDER: [&str; 13] = [
    "MarketPaused", "MarketSettled", "OracleConfidenceTooWide", "OraclePriceBelowFloor", "PoolAdlPending", "PoolDrawdownFreeze",
    "PoolExposureLimit", "PoolWeekendExposureLimit", "AccountExposureLimit", "InsufficientCollateral", "PoolParamsChangePending",
    "OracleChangePending", "ExcessiveLeverage",
];

/// Errors each instruction label may legitimately be predicted to fail with.
/// A prediction outside its label's set is a simulation bug and is reported
/// as unexpected; MarketClosed is only in the keeper's sets, for its passes at
/// session edges (agents act only in session). A `_probe` label is sent to
/// see a rejection on purpose. An order's execution is total (D57): its only
/// refusals are the executor's own mistakes, so only its probes have any.
pub fn allowed_for(label: &str) -> &'static [&'static str] {
    match label {
        // The pool's caps on house opens are judged at commit (option A)
        "commit_order" => &COMMIT_ORDER,
        "commit_order_probe" | "execute_order_probe" | "cancel_expired_probe" | "commit_close_probe" | "execute_lp_order_probe"
        | "cancel_expired_lp_probe" | "commit_lp_deposit_probe" | "commit_lp_withdraw_probe" => &PROBE_ERRORS,
        // A close raising |net| past the close-path caps waits for others
        "commit_close" => &[
            "OracleConfidenceTooWide", "OraclePriceBelowFloor", "PoolExposureLimit", "PoolWeekendExposureLimit",
            "PoolParamsChangePending", "OracleChangePending",
        ],
        "execute_order" | "execute_lp_order" | "cancel_expired" | "cancel_expired_lp" => &[],
        "liquidate" | "liquidate_probe" => &[
            "MarketSettled", "MarketClosed", "NotLiquidatable", "StaleOraclePrice", "OracleConfidenceTooWide", "OraclePriceBelowFloor",
        ],
        "update_funding" => &["MarketSettled", "MarketClosed", "StaleOraclePrice", "OracleConfidenceTooWide", "OraclePriceBelowFloor"],
        "update_funding_probe" => &["MarketSettled", "MarketClosed", "FundingNotDue", "StaleOraclePrice", "OracleConfidenceTooWide"],
        // Settled closes pay winners from cash: losers go first, a winner may wait
        "close_settled_position" => &["PoolCashInsufficient", "ProfitCloseQuiet"],
        // The vault running dry is the realised solvency finding
        "withdraw" => &["Custom(1)"],
        "withdraw_probe" | "add_margin_probe" => &["InsufficientCollateral"],
        // A taker checks its own leg; it does not see the maker's approval or collateral
        "fill_quote" => &[
            "StaleOraclePrice", "OracleConfidenceTooWide", "OraclePriceBelowFloor",
            "ApprovalPriceDeviation", "ApprovalAllowanceExceeded", "InsufficientCollateral",
        ],
        "fill_quote_probe" => &[
            "ExcessiveLeverage", "FillTooLarge", "ApprovalSideNotAllowed", "ApprovalExpired", "ApprovalLeverageExceeded",
            "ApprovalLimitPrice", "ApprovalAllowanceExceeded", "ApprovalPriceDeviation", "AccountNotInitialized",
            "MarketPaused", "SelfTrade", "QuoteExpired", "PriceWorseThanLimit", "InsufficientCollateral",
            "StaleOraclePrice", "OracleConfidenceTooWide", "OpenInterestCapExceeded",
        ],
        // The keeper sends a predicted-failing cross once, as its simulate step
        "match_orders" => &[
            "StaleOraclePrice", "OracleConfidenceTooWide", "OraclePriceBelowFloor",
            "ApprovalAllowanceExceeded", "InsufficientCollateral", "ApprovalPriceDeviation",
        ],
        "match_orders_probe" => &["FillTooLarge", "SelfTrade", "MarketPaused", "StaleOraclePrice", "OracleConfidenceTooWide"],
        // Probes of the pool's own instructions (adversary.rs): any §12 rejection
        "adl_probe" | "settle_pnl_probe" | "write_off_probe" | "sweep_probe" | "lp_request_probe"
        | "lp_cancel_probe" | "lp_withdraw_probe" | "donate_probe" | "propose_pool_params_probe" => &PROBE_ERRORS,
        "close_settled_position_probe" => &["ProfitCloseQuiet", "PoolCashInsufficient"],
        // LP agents try their flows when they want to (part of the scenario):
        // the gates at t* refuse them in W and Q, with pending debt, before
        // the delay, after the claim window (D57 (8))
        "commit_lp_deposit" => &["LpFlowWindowClosed", "PoolAdlPending", "PoolParamsChangePending", "OracleChangePending"],
        "commit_lp_withdraw" => &[
            "LpFlowWindowClosed", "PoolAdlPending", "WithdrawalDelayNotElapsed", "WithdrawalExpired", "OracleConfidenceTooWide",
            "OraclePriceBelowFloor", "PoolParamsChangePending", "OracleChangePending",
        ],
        // A settled market's LPs exit through the immediate lp_withdraw
        "lp_withdraw" => &["LpFlowWindowClosed", "PoolCashInsufficient"],
        "lp_request" => &["FundingStale", "WithdrawalPending", "InsufficientShares"],
        _ => &[],
    }
}
