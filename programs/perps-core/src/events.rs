//! LP-pool events (docs/lp-pool.md §13) and delayed-order events (D57).
//! Emitted alongside the four `msg!` lines the indexer parses, which stay
//! byte-identical (D9). `VenueFilled` lives with venue_fill and is unchanged.
//!
//! Sides are `0` long / `1` short, as in `OpenPositionParams`; order kinds
//! are `OrderKind`'s tags (0 open, 1 close, 2 LP deposit, 3 LP withdraw).
//! NAV and net values are i128 / u128, the types `pool_view` computes them
//! in.

use anchor_lang::prelude::*;
use crate::state::PoolParams;

#[event]
pub struct PositionOpened {
    pub position: Pubkey,
    pub owner: Pubkey,
    pub side: u8,
    pub size: u64,
    pub oracle: u64,
    pub exec_price: u64,
    pub collateral: u64,
    pub open_fee: u64,
    pub net_after: i128,
    pub nav_redeem: i128,
}

#[event]
pub struct PositionClosed {
    pub position: Pubkey,
    pub owner: Pubkey,
    pub mark: u64,
    pub exec_price: u64,
    pub pnl: i64,
    pub funding: i64,
    pub solvency_hc: u64,
    pub bad_debt_hc: u64,
    pub fee: u64,
    pub referral_paid: u64,
    pub payout: u64,
    pub deficit: u64,
    pub settled_close: bool,
}

/// §6.5. `stage` is 1 (partial / full with leftover to the owner) or 2
/// (backstop). `insurance_delta` is the signed change of the insurance fund.
#[event]
pub struct PositionLiquidated {
    pub position: Pubkey,
    pub stage: u8,
    pub size_closed: u64,
    pub size_remaining: u64,
    pub mark: u64,
    pub penalty: u64,
    pub keeper_reward: u64,
    pub owner_leftover: u64,
    pub insurance_delta: i64,
    pub deficit: u64,
    pub solvency_hc: u64,
    pub bad_debt_hc: u64,
    pub cash_hc: u64,
    /// `publish_time` of the pinned update `mark` came from (D57 (2)): at
    /// most `liq_max_age_secs` old and not before the position's last fill.
    /// Which update in that range a liquidation lands on is the
    /// liquidator's choice; this lets monitoring measure it.
    pub publish_time: i64,
}

#[event]
pub struct BadDebt {
    pub position: Pubkey,
    pub side: u8,
    pub deficit: u64,
    pub insurance_paid: u64,
    pub lp_absorbed: u64,
    pub pending_added: u64,
    pub pending_long: u64,
    pub pending_short: u64,
    pub pending_since_long: i64,
    pub pending_since_short: i64,
    pub window_lp_absorbed: u64,
    pub window_ins_paid: u64,
}

#[event]
pub struct PositionPnlSettled {
    pub position: Pubkey,
    pub mark: u64,
    pub loss: u64,
    pub new_collateral: u64,
}

/// §7.2 step 11. `triggers` is a bit set of `pool_math::TRIGGER_*` (mode 1).
#[event]
pub struct Adl {
    pub mode: u8,
    pub position: Pubkey,
    pub owner: Pubkey,
    pub size_closed: u64,
    pub mark: u64,
    pub profit: u64,
    pub solvency_hc: u64,
    pub bad_debt_hc: u64,
    pub score: u128,
    pub floor: u64,
    pub triggers: u8,
    pub net_before: i128,
    pub net_after: i128,
    pub cash_after: u64,
    pub b: u128,
    /// Mode 0: the close fee collected from the slice (D22); mode 1: 0.
    pub fee: u64,
}

#[event]
pub struct BadDebtWrittenOff {
    pub amount: u64,
}

#[event]
pub struct FundingUpdated {
    pub periods: u64,
    pub periods_dropped: u64,
    pub rate: i64,
    pub step: i64,
    pub cumulative_funding: i64,
    pub carry_secs: u32,
}

#[event]
pub struct LpDeposited {
    pub owner: Pubkey,
    pub amount: u64,
    pub shares: u64,
    pub nav_mint: i128,
    pub lp_shares: u64,
}

#[event]
pub struct LpWithdrawalRequested {
    pub owner: Pubkey,
    pub shares: u64,
    /// `requested_value`
    pub value: u64,
    pub nav_redeem: i128,
    pub lp_shares: u64,
    pub unlock_at: i64,
}

#[event]
pub struct LpWithdrawalCancelled {
    pub owner: Pubkey,
    pub shares: u64,
    pub lp_shares: u64,
}

#[event]
pub struct LpWithdrawn {
    pub owner: Pubkey,
    pub shares: u64,
    pub value: u64,
    pub nav_redeem: i128,
    pub lp_shares: u64,
}

#[event]
pub struct InsuranceSwept {
    pub amount: u64,
    pub recovered: u64,
    pub vested: u64,
}

#[event]
pub struct PoolDonated {
    pub donor: Pubkey,
    pub amount: u64,
    pub recovered: u64,
    pub vested: u64,
}

#[event]
pub struct TreasuryWithdrawn {
    pub amount: u64,
    pub destination: Pubkey,
}

#[event]
pub struct PoolParamsProposed {
    pub params: PoolParams,
    pub effective_at: i64,
}

#[event]
pub struct PoolParamsApplied {
    pub params: PoolParams,
    pub effective_at: i64,
}

#[event]
pub struct PoolParamsCancelled {
    pub params: PoolParams,
    pub effective_at: i64,
}

/// Oracle feed rotation (docs/lp-pool.md D47). `price_feed` / `feed_id` are
/// the proposed (Proposed, Cancelled) or new (Applied) feed; `effective_at`
/// is when it may be or was applied.
#[event]
pub struct OracleFeedProposed {
    pub market: Pubkey,
    pub price_feed: Pubkey,
    pub feed_id: [u8; 32],
    pub effective_at: i64,
}

#[event]
pub struct OracleFeedApplied {
    pub market: Pubkey,
    pub price_feed: Pubkey,
    pub feed_id: [u8; 32],
    pub effective_at: i64,
}

#[event]
pub struct OracleFeedCancelled {
    pub market: Pubkey,
    pub price_feed: Pubkey,
    pub feed_id: [u8; 32],
    pub effective_at: i64,
}

// ---------------------------------------------------------------------------
// Delayed orders (docs/lp-pool.md D57). An order ends in exactly one of
// OrderExecuted, OrderNotFilled or OrderCancelled; the order account is
// closed with it, so these carry what an indexer needs. A fill also emits
// the existing PositionOpened / PositionClosed / LpDeposited / LpWithdrawn.
// ---------------------------------------------------------------------------

/// A `PendingOrder` was created. `position` is the Position the order opens
/// or closes, or the LpPosition for LP kinds.
#[event]
pub struct OrderCommitted {
    pub order: Pubkey,
    pub owner: Pubkey,
    pub market: Pubkey,
    pub position: Pubkey,
    pub nonce: u64,
    pub kind: u8,
    pub side: u8,
    pub size: u64,
    pub leverage: u32,
    pub acceptable_price: u64,
    pub max_collateral: u64,
    pub min_shares_out: u64,
    pub reserved: u64,
    pub keeper_fee: u64,
    /// p_c: the pinned feed's publish_time at commit
    pub anchor_publish_time: i64,
    pub committed_at: i64,
    pub target_time: i64,
    pub exec_deadline: i64,
}

/// The order filled at the qualifying update (`prev_publish_time < t* <=
/// publish_time`). `fill_price` is the update's price after the
/// confidence-adverse adjustment when the market has it on (else the
/// price); `exec_price` adds the skew premium (the mark for LP kinds).
/// `keeper_fee` was paid to `executor`; `refund` is the unused reserve
/// returned to the owner's collateral balance.
#[event]
pub struct OrderExecuted {
    pub order: Pubkey,
    pub owner: Pubkey,
    pub market: Pubkey,
    pub position: Pubkey,
    pub nonce: u64,
    pub kind: u8,
    pub executor: Pubkey,
    pub target_time: i64,
    pub publish_time: i64,
    pub prev_publish_time: i64,
    pub oracle_price: u64,
    pub conf: u64,
    pub fill_price: u64,
    pub exec_price: u64,
    pub keeper_fee: u64,
    pub refund: u64,
}

/// The qualifying update was found but the order did not fill. `reason` is
/// the `PerpsError` code of the failed check (6000 + its index in
/// errors.rs, e.g. SlippageExceeded, MaxCollateralExceeded, MarketClosed),
/// so every existing error table names it. `trader_caused` misses (the
/// price bound, the collateral bound, dust) pay `keeper_fee` to the
/// executor; any other miss pays nothing. `exec_price` is the would-be
/// execution price, 0 if not reached. `refund` is what went back to the
/// owner's collateral balance.
#[event]
pub struct OrderNotFilled {
    pub order: Pubkey,
    pub owner: Pubkey,
    pub market: Pubkey,
    pub position: Pubkey,
    pub nonce: u64,
    pub kind: u8,
    pub executor: Pubkey,
    pub reason: u32,
    pub trader_caused: bool,
    pub target_time: i64,
    pub publish_time: i64,
    pub oracle_price: u64,
    pub exec_price: u64,
    pub keeper_fee: u64,
    pub refund: u64,
}

/// The order was closed without reading a price: the whole reserve went
/// back (`refund`), no keeper fee. `by` signed the cancelling transaction.
/// `cause` is one of the `OrderCancelled::CAUSE_*` values.
#[event]
pub struct OrderCancelled {
    pub order: Pubkey,
    pub owner: Pubkey,
    pub market: Pubkey,
    pub position: Pubkey,
    pub nonce: u64,
    pub kind: u8,
    pub by: Pubkey,
    pub cause: u8,
    pub refund: u64,
}

/// A close order's referral at its fill (D57 (9)): what close_position adds
/// to the `UserReferral` and `ReferralCode` statistics, as an event, since
/// execute_order takes neither account. `volume` is the position's
/// notional at its entry price, `fee` the close fee after the discount,
/// `reward` the referrer's share of what was collected. `credited`: the
/// reward went to the referrer's UserAccount in this market; otherwise the
/// referrer had none, and the reward went into the fee split with the rest
/// of the fee (`distribute_fee`). The owner's discount is the same either
/// way. The referral code is the owner's `UserReferral.referral_code`.
#[event]
pub struct ReferralRewarded {
    pub order: Pubkey,
    pub position: Pubkey,
    pub owner: Pubkey,
    pub referrer: Pubkey,
    pub volume: u64,
    pub fee: u64,
    pub reward: u64,
    pub credited: bool,
}

impl OrderCancelled {
    /// cancel_expired at or after `exec_deadline`.
    pub const CAUSE_EXPIRED: u8 = 0;
    /// An open or LP deposit with `Market::pause_cancels(committed_at)`.
    pub const CAUSE_PAUSED: u8 = 1;
    /// The market was settled (any kind).
    pub const CAUSE_SETTLED: u8 = 2;
    /// A close whose position is no longer Open, or whose
    /// `close_order_nonce` names another order (liquidated, ADL'd in full,
    /// closed).
    pub const CAUSE_POSITION_GONE: u8 = 3;
    /// An LP withdraw claim whose request is gone or whose
    /// `LpPosition.claim_nonce` names another order.
    pub const CAUSE_CLAIM_GONE: u8 = 4;
}
