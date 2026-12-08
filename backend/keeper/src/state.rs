//! Borsh mirrors of the perps-core accounts the keeper reads.
//!
//! Borsh decodes fields in declaration order, so every struct here must match
//! the on-chain struct field for field. Each decodes a prefix of the account
//! (after the 8-byte discriminator); the trailing padding is ignored.
//!
//! - `MarketData`: programs/perps-core/src/state/market.rs
//! - `PositionData`: programs/perps-core/src/state/position.rs
//! - `LpPoolData`, `PoolParamsData`, `LpPositionData`:
//!   programs/perps-core/src/state/pool.rs (docs/lp-pool.md §1.2, §1.3),
//!   pinned against the checked-in fixtures `tests/fixtures/lp_pool.bin` and
//!   `lp_position.bin` that perps-core regenerates (§16.4).
//! - `PendingOrderData`: programs/perps-core/src/state/order.rs (D57),
//!   pinned against `tests/fixtures/pending_order.bin`.

use crate::{pool_math, session};
use borsh::{BorshDeserialize, BorshSerialize};
use solana_sdk::pubkey::Pubkey;

pub const SIDE_LONG: u8 = 0;
pub const SIDE_SHORT: u8 = 1;
pub const STATUS_OPEN: u8 = 0;
/// `PositionStatus::Opening` (D57): the position an open order creates at
/// commit, with no size, collateral or entry price until the order fills.
/// The position scans match status byte 133 against `STATUS_OPEN` only, so
/// the liquidator, ADL and settle never see one.
#[allow(dead_code)]
pub const STATUS_OPENING: u8 = 3;

/// Mirrors `Position` (Position::LEN = 168; 160 bytes with the
/// discriminator, then 8 bytes of padding).
#[derive(BorshDeserialize, BorshSerialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct PositionData {
    pub owner: Pubkey,
    pub market: Pubkey,
    pub side: u8, // 0 = Long, 1 = Short
    pub size: u64,
    pub collateral: u64,
    pub entry_price: u64,
    pub leverage: u32,
    pub realized_pnl: i64,
    pub last_funding_payment: i64,
    pub opened_at: i64,
    pub last_updated_at: i64,
    pub status: u8, // 133: 0 = Open, 1 = Closed, 2 = Liquidated, 3 = Opening
    pub execution_source: u8,
    pub bump: u8,
    /// Set at open and never changed; the fee and house-notional basis (D21).
    pub opened_price: u64,
    /// Nonce of the pending close order (144, D57); 0 = none.
    pub close_order_nonce: u64,
    /// `publish_time` of the price the last fill used (152, D57); 0 = not
    /// recorded. Liquidation will not accept an older price.
    pub last_fill_publish_time: i64,
}

/// Mirrors `Market` (Market::LEN = 524; 492 bytes with the discriminator,
/// then 32 bytes of padding). `funding_carry_secs` sits at byte 283,
/// `settled_at` at 287, the oracle fields (D47) at 295..431 and the
/// delayed-order fields (D57) at 431..492.
#[derive(BorshDeserialize, BorshSerialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MarketData {
    pub authority: Pubkey,
    pub collateral_mint: Pubkey,
    pub vault: Pubkey,
    pub pyth_price_feed: Pubkey,
    pub commodity: [u8; 8],
    pub max_leverage: u32,
    pub maintenance_margin_ratio: u32,
    pub initial_margin_ratio: u32,
    pub taker_fee: u32,
    pub maker_fee: u32,
    pub liquidation_fee: u32,
    pub long_open_interest: u64,
    pub short_open_interest: u64,
    pub max_open_interest: u64,
    pub cumulative_funding: i64,
    pub last_funding_time: i64,
    pub funding_interval: i64,
    pub insurance_fund: u64,
    pub total_positions: u64,
    pub total_trades: u64,
    pub bump: u8,
    pub is_paused: bool,
    pub session_schedule: u8,
    pub pre_close_window_secs: u32,
    pub weekend_initial_margin_ratio: u32,
    pub weekend_maintenance_margin_ratio: u32,
    pub max_confidence_bps: u32,
    pub min_oracle_price: u64,
    pub settlement_price: u64,
    pub funding_rate: i64,
    /// Open seconds accrued but not yet charged (docs/lp-pool.md §8).
    pub funding_carry_secs: u32,
    /// Unix time `settle_market` ran; 0 = not settled, or settled before the
    /// field existed (D35).
    pub settled_at: i64,
    /// Pyth feed id the `pyth_price_feed` update must carry (295, D47).
    pub pyth_feed_id: [u8; 32],
    /// Owner the `pyth_price_feed` account must have (327).
    pub oracle_program: Pubkey,
    /// Proposed feed rotation (`propose_oracle_feed`): the new account (359),
    /// its feed id (391) and when `apply_oracle_feed` may run (423; 0 = none).
    /// `read_price` uses neither until it is applied.
    pub pending_price_feed: Pubkey,
    pub pending_feed_id: [u8; 32],
    pub pending_oracle_at: i64,
    /// Delayed-order parameters (D57 (2)-(6)): t* = max(clock, pinned
    /// publish_time) + `min_delay_secs` (431); a qualifying update is
    /// published by t* + `publish_window_secs` (435); the flat `keeper_fee`
    /// in collateral base units (439); the oldest pinned price liquidate and
    /// adl accept, `liq_max_age_secs` (447).
    pub min_delay_secs: u32,
    pub publish_window_secs: u32,
    pub keeper_fee: u64,
    pub liq_max_age_secs: u32,
    /// Last false -> true change of `is_paused` (451); 0 = never.
    pub paused_at: i64,
    /// Reservations of pending orders (cap option A, D57 (1)): 459, 467,
    /// 475, 483.
    pub pending_long_oi: u64,
    pub pending_short_oi: u64,
    pub pending_buy_size: u64,
    pub pending_sell_size: u64,
    /// Fill at price ± conf against the trader (491, D57 (6)).
    pub conf_adverse_fill: bool,
}

/// `DEFAULT_LIQ_MAX_AGE_SECS` (state/market.rs, D57 (2)): what
/// `Market::liq_max_age()` reads a `liq_max_age_secs` of 0 as.
pub const DEFAULT_LIQ_MAX_AGE_SECS: u32 = 15;

impl MarketData {
    /// `Market::LEN`.
    #[cfg(test)]
    pub const LEN: usize = 524;

    /// `Market::liq_max_age()` (D57 (2)): the oldest pinned price, in
    /// seconds, that liquidate and adl accept; 0 reads as the default.
    pub fn liq_max_age(&self) -> u64 {
        if self.liq_max_age_secs == 0 {
            DEFAULT_LIQ_MAX_AGE_SECS as u64
        } else {
            self.liq_max_age_secs as u64
        }
    }

    pub fn is_settled(&self) -> bool {
        self.settlement_price > 0
    }

    pub fn is_in_session(&self, now: i64) -> bool {
        session::is_open(self.session_schedule, now)
    }

    /// Open at `now` and still open `guard` seconds later. A transaction
    /// decided at the chain's `now` lands a slot or more later, so the
    /// keeper's non-urgent sends (settle, funding) skip the last seconds
    /// before a close instead of failing `MarketClosed` there.
    pub fn is_in_session_for(&self, now: i64, guard: i64) -> bool {
        self.is_in_session(now) && self.is_in_session(now.saturating_add(guard))
    }

    /// `(initial, maintenance)` ratios in force at `now` (Market::margin_ratios).
    pub fn margin_ratios(&self, now: i64) -> (u32, u32) {
        if session::in_pre_close_window(self.session_schedule, now, self.pre_close_window_secs) {
            (
                self.initial_margin_ratio.max(self.weekend_initial_margin_ratio),
                self.maintenance_margin_ratio.max(self.weekend_maintenance_margin_ratio),
            )
        } else {
            (self.initial_margin_ratio, self.maintenance_margin_ratio)
        }
    }

    /// Maintenance margin the program applies at `now`.
    pub fn maintenance_margin_ratio_at(&self, now: i64) -> u32 {
        self.margin_ratios(now).1
    }

    /// Open seconds since the last crank plus the carry (§8 steps 3–5).
    pub fn funding_open_secs(&self, now: i64) -> i64 {
        session::open_seconds_between(self.session_schedule, self.last_funding_time, now)
            .saturating_add(self.funding_carry_secs as i64)
    }

    /// Whether `update_funding` would charge at least one period at `now`
    /// (it fails `FundingNotDue` otherwise). Settled and closed markets are
    /// rejected by the program before this matters.
    pub fn funding_due(&self, now: i64) -> bool {
        pool_math::funding_catchup(self.funding_open_secs(now), self.funding_interval).is_some()
    }
}

/// Mirrors `PoolParams` (Borsh, 104 bytes; offsets relative to the struct).
#[derive(BorshDeserialize, BorshSerialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolParamsData {
    pub skew_scale: u64,                     //  0
    pub insurance_target: u64,               //  8
    pub insurance_claim_cap_per_window: u64, // 16
    pub liq_min_remaining_notional: u64,     // 24
    pub k_net_bps: u32,                      // 32
    pub hard_net_bps: u32,                   // 36
    pub per_account_cap_bps: u32,            // 40
    pub weekend_lp_loss_bps: u32,            // 44
    pub weekend_gap_bps: u32,                // 48
    pub weekend_cap_window_secs: u32,        // 52
    pub withdrawal_delay_secs: u32,          // 56
    pub withdrawal_claim_window_secs: u32,   // 60
    pub lp_reopen_quiet_secs: u32,           // 64
    pub adl_net_target_bps: u32,             // 68
    pub adl_exposure_score_floor_bps: u32,   // 72
    pub dd_freeze_bps: u16,                  // 76
    pub dd_adl_bps: u16,                     // 78
    pub dd_withdraw_block_bps: u16,          // 80
    pub redeem_loss_haircut_bps: u16,        // 82
    pub open_fee_bps: u16,                   // 84
    pub max_impact_bps: u16,                 // 86
    pub liq_penalty_bps: u16,                // 88
    pub liq_keeper_share_bps: u16,           // 90
    pub backstop_threshold_bps: u16,         // 92
    pub min_liq_slice_bps: u16,              // 94
    pub treasury_fee_bps: u16,               // 96
    pub lp_loss_cap_window_bps: u16,         // 98
    pub profit_close_quiet_secs: u32,        // 100
}

impl PoolParamsData {
    #[cfg(test)]
    pub const LEN: usize = 104;

    /// `G_bps` (§3.1): the override, else `max(IM, weekend IM)`.
    pub fn g_bps(&self, m: &MarketData) -> u64 {
        pool_math::g_bps(self.weekend_gap_bps, m.initial_margin_ratio, m.weekend_initial_margin_ratio)
    }

    /// `PoolParams::production()` (§15.1), for tests.
    #[cfg(test)]
    pub fn production() -> Self {
        PoolParamsData {
            skew_scale: 2_500_000_000_000,
            insurance_target: 250_000_000_000,
            insurance_claim_cap_per_window: 0,
            liq_min_remaining_notional: 100_000_000,
            k_net_bps: 4_000,
            hard_net_bps: 6_000,
            per_account_cap_bps: 2_500,
            weekend_lp_loss_bps: 1_000,
            weekend_gap_bps: 0,
            weekend_cap_window_secs: 86_400,
            withdrawal_delay_secs: 345_600,
            withdrawal_claim_window_secs: 259_200,
            lp_reopen_quiet_secs: 1_800,
            adl_net_target_bps: 2_000,
            adl_exposure_score_floor_bps: 0,
            dd_freeze_bps: 1_000,
            dd_adl_bps: 1_500,
            dd_withdraw_block_bps: 0,
            redeem_loss_haircut_bps: 5_000,
            open_fee_bps: 5,
            max_impact_bps: 100,
            liq_penalty_bps: 200,
            liq_keeper_share_bps: 2_000,
            backstop_threshold_bps: 6_667,
            min_liq_slice_bps: 2_000,
            treasury_fee_bps: 1_000,
            lp_loss_cap_window_bps: 500,
            profit_close_quiet_secs: 300,
        }
    }

    /// `PoolParams::neutral()` (§15.2), for tests.
    #[cfg(test)]
    pub fn neutral() -> Self {
        PoolParamsData {
            skew_scale: 0,
            open_fee_bps: 0,
            treasury_fee_bps: 0,
            insurance_target: u64::MAX,
            k_net_bps: 100_000,
            hard_net_bps: 0,
            per_account_cap_bps: 0,
            weekend_cap_window_secs: 0,
            dd_freeze_bps: 0,
            dd_adl_bps: 0,
            dd_withdraw_block_bps: 0,
            backstop_threshold_bps: 10_000,
            liq_penalty_bps: 0,
            lp_loss_cap_window_bps: 10_000,
            withdrawal_delay_secs: 0,
            withdrawal_claim_window_secs: 0,
            lp_reopen_quiet_secs: 0,
            profit_close_quiet_secs: 0,
            // Kept at its D43 value: D45 left neutral unchanged
            adl_net_target_bps: 2_500,
            ..Self::production()
        }
    }
}

/// Mirrors `LpPool` (LpPool::LEN = 601; 553 bytes with the discriminator, then
/// 48 bytes of padding). PDA `[b"lp_pool", market]`.
#[derive(BorshDeserialize, BorshSerialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LpPoolData {
    pub market: Pubkey,                // 8
    pub adl_keeper: Pubkey,            // 40
    pub free_collateral: u64,          // 72
    pub position_collateral: u64,      // 80
    pub cash: u64,                     // 88
    pub treasury: u64,                 // 96
    pub long_entry_sum: u128,          // 104
    pub short_entry_sum: u128,         // 120
    pub long_funding_sum: i128,        // 136
    pub short_funding_sum: i128,       // 152
    pub open_positions: u64,           // 168
    pub lp_shares: u64,                // 176
    pub pending_withdraw_shares: u64,  // 184
    pub max_pool_cash: u64,            // 192
    pub pending_bad_debt_long: u64,    // 200
    pub pending_bad_debt_short: u64,   // 208
    pub pending_since_long: i64,       // 216
    pub bad_debt_cum: u64,             // 224
    pub bad_debt_recovered_cum: u64,   // 232
    pub bad_debt_written_off_cum: u64, // 240
    pub loss_window_start: i64,        // 248
    pub loss_window_nav: u64,          // 256
    pub lp_absorbed_window: u64,       // 264
    pub ins_paid_window: u64,          // 272
    pub nps_peak: u64,                 // 280
    pub nps_peak_at: i64,              // 288
    pub vest_amount: u64,              // 296
    pub vest_start: i64,               // 304
    pub vest_end: i64,                 // 312
    pub donated_cum: u64,              // 320
    pub pending_params_at: i64,        // 328
    pub params: PoolParamsData,        // 336
    pub pending_params: PoolParamsData, // 440
    pub bump: u8,                      // 544
    pub pending_since_short: i64,      // 545 (D36)
}

impl LpPoolData {
    pub fn adl_required(&self) -> bool {
        self.pending_bad_debt_long > 0 || self.pending_bad_debt_short > 0
    }

    /// The fields the valuation reads.
    pub fn state(&self) -> pool_math::PoolState {
        pool_math::PoolState {
            cash: self.cash,
            long_entry_sum: self.long_entry_sum,
            short_entry_sum: self.short_entry_sum,
            long_funding_sum: self.long_funding_sum,
            short_funding_sum: self.short_funding_sum,
            open_positions: self.open_positions,
            lp_shares: self.lp_shares,
            pending_withdraw_shares: self.pending_withdraw_shares,
            nps_peak: self.nps_peak,
            vest_amount: self.vest_amount,
            vest_start: self.vest_start,
            vest_end: self.vest_end,
        }
    }

    /// Pending bad debt a winner on `side` repays (D13): a short winner
    /// repays bankrupt longs.
    pub fn opposite_pending(&self, side: u8) -> u64 {
        if side == SIDE_SHORT {
            self.pending_bad_debt_long
        } else {
            self.pending_bad_debt_short
        }
    }

    /// `(pending, pending_since)` of the bankrupt `side` (D36).
    pub fn pending_of(&self, bankrupt: u8) -> (u64, i64) {
        if bankrupt == SIDE_LONG {
            (self.pending_bad_debt_long, self.pending_since_long)
        } else {
            (self.pending_bad_debt_short, self.pending_since_short)
        }
    }
}

/// Mirrors `LpPosition` (LpPosition::LEN = 166; 142 bytes with the
/// discriminator, then 24 bytes of padding). PDA
/// `[b"lp_position", lp_pool, owner, &[class]]`. The cancel sweep reads
/// `pending_shares` and `claim_nonce` (orders.rs `cancel_cause`); the mirror
/// also pins the layout (§16.4).
#[allow(dead_code)]
#[derive(BorshDeserialize, BorshSerialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LpPositionData {
    pub owner: Pubkey,
    pub pool: Pubkey,
    pub shares: u64,
    pub pending_shares: u64,
    pub requested_value: u64,
    pub requested_at: i64,
    pub unlock_at: i64,
    pub deposited_cum: u64,
    pub withdrawn_cum: u64,
    pub claim_window_secs: u32,
    pub class: u8,
    pub bump: u8,
    /// Nonce of the pending `LpWithdraw` order (134, D57 (8)); 0 = none.
    pub claim_nonce: u64,
}

/// Mirrors `PendingOrder` (PendingOrder::LEN = 365; 329 bytes with the
/// discriminator, then 36 bytes of padding, D57 (13)). PDA
/// `[b"order", owner, market, nonce (u64 LE)]`. `owner` and `market` sit at
/// Position's offsets (8, 40), so a scan by owner or market also filters on
/// the discriminator. The executor is backend/pusher's (D57 (7)); the keeper
/// will read orders for its `cancel_expired` sweep and for liquidating a
/// position with a pending close.
#[allow(dead_code)]
#[derive(BorshDeserialize, BorshSerialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingOrderData {
    pub owner: Pubkey,              //   8
    pub market: Pubkey,             //  40
    pub kind: u8,                   //  72  KIND_*
    pub side: u8,                   //  73  SIDE_*; closes: the position's side
    pub bump: u8,                   //  74
    pub leverage: u32,              //  75
    pub nonce: u64,                 //  79  >= 1
    pub size: u64,                  //  87  contracts; LpDeposit: amount; LpWithdraw: shares
    pub position: Pubkey,           //  95  the Position, or the LpPosition
    pub acceptable_price: u64,      // 127
    pub max_collateral: u64,        // 135
    pub reserved: u64,              // 143
    pub keeper_fee: u64,            // 151  Market.keeper_fee at commit
    pub feed_id: [u8; 32],          // 159  Market.pyth_feed_id at commit
    pub oracle_program: Pubkey,     // 191  Market.oracle_program at commit
    pub anchor_publish_time: i64,   // 223  p_c
    pub committed_at: i64,          // 231  t_c
    pub target_time: i64,           // 239  t*
    pub exec_deadline: i64,         // 247  cancellable at or after it
    pub referrer: Pubkey,           // 255  default = none
    pub referral_discount_bps: u16, // 287
    pub referral_reward_bps: u16,   // 289
    pub open_fee_bps: u16,          // 291
    pub min_shares_out: u64,        // 293
    pub skew_scale: u64,            // 301  opens: the pool terms at commit (D57 (13))
    pub max_impact_bps: u16,        // 309
    pub dd_freeze_bps: u16,         // 311
    pub nps_peak: u64,              // 313
    pub nps_peak_at: i64,           // 321
}

#[allow(dead_code)]
impl PendingOrderData {
    /// `PendingOrder::LEN`.
    #[cfg(test)]
    pub const LEN: usize = 365;
    /// `PendingOrder::PADDING`.
    #[cfg(test)]
    pub const PADDING: usize = 36;
    /// sha256("account:PendingOrder")[..8], for a memcmp filter at offset 0.
    pub const DISCRIMINATOR: [u8; 8] = [37, 33, 135, 93, 153, 120, 206, 95];
    /// `PendingOrder::SEED`.
    pub const SEED: &'static [u8] = b"order";
    /// `PendingOrder::POSITION_SEED`: the Position an open order creates is
    /// `[b"oposition", owner, market, nonce (u64 LE)]` (D57 (12)).
    pub const POSITION_SEED: &'static [u8] = b"oposition";
    /// `OrderKind` tags (byte 72).
    pub const KIND_OPEN: u8 = 0;
    pub const KIND_CLOSE: u8 = 1;
    pub const KIND_LP_DEPOSIT: u8 = 2;
    pub const KIND_LP_WITHDRAW: u8 = 3;

    /// An LP order (deposit or claim): executed and cancelled through
    /// execute_lp_order and cancel_expired_lp, with an LpPosition.
    pub fn is_lp(&self) -> bool {
        self.kind == Self::KIND_LP_DEPOSIT || self.kind == Self::KIND_LP_WITHDRAW
    }
}

/// Anchor's 8-byte discriminator: the first 8 bytes of sha256("<namespace>:<name>").
pub fn anchor_discriminator(namespace: &str, name: &str) -> [u8; 8] {
    let hash = solana_sdk::hash::hash(format!("{}:{}", namespace, name).as_bytes());
    let mut out = [0u8; 8];
    out.copy_from_slice(&hash.to_bytes()[..8]);
    out
}

/// Decode an Anchor account of type `name` owned by `program_id`, or `None`
/// if it is not one (wrong owner, discriminator or too short). Anyone can
/// send lamports to an unused PDA, so the owner and type are checked first.
pub fn decode_account<T: BorshDeserialize>(owner: &Pubkey, data: &[u8], program_id: &Pubkey, name: &str) -> Option<T> {
    if owner != program_id || data.get(..8)? != anchor_discriminator("account", name) {
        return None;
    }
    T::deserialize(&mut data.get(8..)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LP_POOL_FIXTURE: &[u8] = include_bytes!("../../../programs/perps-core/tests/fixtures/lp_pool.bin");
    const LP_POSITION_FIXTURE: &[u8] = include_bytes!("../../../programs/perps-core/tests/fixtures/lp_position.bin");
    const PENDING_ORDER_FIXTURE: &[u8] = include_bytes!("../../../programs/perps-core/tests/fixtures/pending_order.bin");

    /// The values perps-core's `sample_params(base)` writes (state/pool.rs).
    fn sample_params(base: u64) -> PoolParamsData {
        PoolParamsData {
            skew_scale: base + 1,
            insurance_target: base + 2,
            insurance_claim_cap_per_window: base + 3,
            liq_min_remaining_notional: base + 4,
            k_net_bps: 0x0100_0005,
            hard_net_bps: 0x0100_0006,
            per_account_cap_bps: 0x0100_0007,
            weekend_lp_loss_bps: 0x0100_0008,
            weekend_gap_bps: 0x0100_0009,
            weekend_cap_window_secs: 0x0100_000a,
            withdrawal_delay_secs: 0x0100_000b,
            withdrawal_claim_window_secs: 0x0100_000c,
            lp_reopen_quiet_secs: 0x0100_000d,
            adl_net_target_bps: 0x0100_000e,
            adl_exposure_score_floor_bps: 0x0100_000f,
            dd_freeze_bps: 0x0210,
            dd_adl_bps: 0x0211,
            dd_withdraw_block_bps: 0x0212,
            redeem_loss_haircut_bps: 0x0213,
            open_fee_bps: 0x0214,
            max_impact_bps: 0x0215,
            liq_penalty_bps: 0x0216,
            liq_keeper_share_bps: 0x0217,
            backstop_threshold_bps: 0x0218,
            min_liq_slice_bps: 0x0219,
            treasury_fee_bps: 0x021a,
            lp_loss_cap_window_bps: 0x021b,
            profit_close_quiet_secs: 0x0100_001c,
        }
    }

    /// §16.4: decode the fixture perps-core serialises from a fully populated
    /// `LpPool` with distinct field values, and check every field.
    #[test]
    fn keeper_pool_layout_is_pinned() {
        assert_eq!(LP_POOL_FIXTURE.len(), 601 - 48);
        assert_eq!(&LP_POOL_FIXTURE[..8], anchor_discriminator("account", "LpPool"));
        let program = Pubkey::new_unique();
        let p: LpPoolData = decode_account(&program, LP_POOL_FIXTURE, &program, "LpPool").unwrap();
        assert_eq!(p.market, Pubkey::new_from_array([0x11; 32]));
        assert_eq!(p.adl_keeper, Pubkey::new_from_array([0x22; 32]));
        assert_eq!(
            [p.free_collateral, p.position_collateral, p.cash, p.treasury],
            [0x0300_0000_0000_0001, 0x0300_0000_0000_0002, 0x0300_0000_0000_0003, 0x0300_0000_0000_0004]
        );
        assert_eq!(p.long_entry_sum, 0x0400_0000_0000_0000_0000_0000_0000_0005);
        assert_eq!(p.short_entry_sum, 0x0400_0000_0000_0000_0000_0000_0000_0006);
        assert_eq!(p.long_funding_sum, -0x0400_0000_0000_0000_0000_0000_0000_0007);
        assert_eq!(p.short_funding_sum, 0x0400_0000_0000_0000_0000_0000_0000_0008);
        assert_eq!(
            [p.open_positions, p.lp_shares, p.pending_withdraw_shares, p.max_pool_cash],
            [0x0500_0000_0000_0009, 0x0500_0000_0000_000a, 0x0500_0000_0000_000b, 0x0500_0000_0000_000c]
        );
        assert_eq!((p.pending_bad_debt_long, p.pending_bad_debt_short), (0x0500_0000_0000_000d, 0x0500_0000_0000_000e));
        assert_eq!((p.pending_since_long, p.pending_since_short), (-0x0500_0000_0000_000f, -0x0500_0000_0000_001f));
        assert_eq!(
            [p.bad_debt_cum, p.bad_debt_recovered_cum, p.bad_debt_written_off_cum],
            [0x0500_0000_0000_0010, 0x0500_0000_0000_0011, 0x0500_0000_0000_0012]
        );
        assert_eq!(p.loss_window_start, 0x0500_0000_0000_0013);
        assert_eq!(
            [p.loss_window_nav, p.lp_absorbed_window, p.ins_paid_window, p.nps_peak],
            [0x0500_0000_0000_0014, 0x0500_0000_0000_0015, 0x0500_0000_0000_0016, 0x0500_0000_0000_0017]
        );
        assert_eq!(p.nps_peak_at, 0x0500_0000_0000_0018);
        assert_eq!(p.vest_amount, 0x0500_0000_0000_0019);
        assert_eq!((p.vest_start, p.vest_end), (0x0500_0000_0000_001a, 0x0500_0000_0000_001b));
        assert_eq!(p.donated_cum, 0x0500_0000_0000_001c);
        assert_eq!(p.pending_params_at, 0x0500_0000_0000_001d);
        assert_eq!(p.params, sample_params(0x0600_0000_0000_0000));
        assert_eq!(p.pending_params, sample_params(0x0700_0000_0000_0000));
        assert_eq!(p.bump, 0xfe);
        // Byte offsets the SDK reads (§16.3): pending_params 440, bump 544
        assert_eq!(&LP_POOL_FIXTURE[440..544], borsh::to_vec(&p.pending_params).unwrap().as_slice());
        assert_eq!(LP_POOL_FIXTURE[544], 0xfe);
        // And it re-serialises to the same bytes
        let mut out = LP_POOL_FIXTURE[..8].to_vec();
        out.extend(borsh::to_vec(&p).unwrap());
        assert_eq!(out, LP_POOL_FIXTURE);
        assert_eq!(borsh::to_vec(&PoolParamsData::default()).unwrap().len(), PoolParamsData::LEN);
    }

    #[test]
    fn keeper_lp_position_layout_is_pinned() {
        assert_eq!(LP_POSITION_FIXTURE.len(), 166 - 24);
        let program = Pubkey::new_unique();
        let lp: LpPositionData = decode_account(&program, LP_POSITION_FIXTURE, &program, "LpPosition").unwrap();
        assert_eq!(lp.owner, Pubkey::new_from_array([0x33; 32]));
        assert_eq!(lp.pool, Pubkey::new_from_array([0x44; 32]));
        assert_eq!(
            [lp.shares, lp.pending_shares, lp.requested_value, lp.deposited_cum, lp.withdrawn_cum],
            [0x0800_0000_0000_0001, 0x0800_0000_0000_0002, 0x0800_0000_0000_0003, 0x0800_0000_0000_0006, 0x0800_0000_0000_0007]
        );
        assert_eq!((lp.requested_at, lp.unlock_at), (0x0800_0000_0000_0004, 0x0800_0000_0000_0005));
        assert_eq!((lp.claim_window_secs, lp.class, lp.bump), (0x0900_0008, 0x0a, 0xfd));
        // D57 (8): appended at 134 out of the padding
        assert_eq!(lp.claim_nonce, 0x0800_0000_0000_0009);
        assert_eq!(&LP_POSITION_FIXTURE[134..142], &0x0800_0000_0000_0009u64.to_le_bytes());
        let mut out = LP_POSITION_FIXTURE[..8].to_vec();
        out.extend(borsh::to_vec(&lp).unwrap());
        assert_eq!(out, LP_POSITION_FIXTURE);
    }

    /// D57: decode the fixture perps-core serialises from its `sample_order()`
    /// (state/order.rs), every field distinct, and check every field.
    #[test]
    fn keeper_pending_order_layout_is_pinned() {
        assert_eq!(PENDING_ORDER_FIXTURE.len(), PendingOrderData::LEN - PendingOrderData::PADDING);
        assert_eq!(PendingOrderData::DISCRIMINATOR, anchor_discriminator("account", "PendingOrder"));
        assert_eq!(&PENDING_ORDER_FIXTURE[..8], PendingOrderData::DISCRIMINATOR);
        let program = Pubkey::new_unique();
        let o: PendingOrderData = decode_account(&program, PENDING_ORDER_FIXTURE, &program, "PendingOrder").unwrap();
        assert_eq!(o.owner, Pubkey::new_from_array([0x11; 32]));
        assert_eq!(o.market, Pubkey::new_from_array([0x22; 32]));
        assert_eq!((o.kind, o.side, o.bump), (PendingOrderData::KIND_LP_WITHDRAW, SIDE_SHORT, 0xfc));
        assert_eq!(o.leverage, 0x0100_0001);
        assert_eq!((o.nonce, o.size), (0x0800_0000_0000_0002, 0x0800_0000_0000_0003));
        assert_eq!(o.position, Pubkey::new_from_array([0x33; 32]));
        assert_eq!(
            [o.acceptable_price, o.max_collateral, o.reserved, o.keeper_fee],
            [0x0800_0000_0000_0004, 0x0800_0000_0000_0005, 0x0800_0000_0000_0006, 0x0800_0000_0000_0007]
        );
        assert_eq!(o.feed_id, [0x44; 32]);
        assert_eq!(o.oracle_program, Pubkey::new_from_array([0x55; 32]));
        assert_eq!(
            [o.anchor_publish_time, o.committed_at, o.target_time, o.exec_deadline],
            [-0x0800_0000_0000_0008, 0x0800_0000_0000_0009, 0x0800_0000_0000_000a, 0x0800_0000_0000_000b]
        );
        assert_eq!(o.referrer, Pubkey::new_from_array([0x66; 32]));
        assert_eq!([o.referral_discount_bps, o.referral_reward_bps, o.open_fee_bps], [0x0201, 0x0202, 0x0203]);
        assert_eq!(o.min_shares_out, 0x0800_0000_0000_000c);
        assert_eq!((o.skew_scale, o.max_impact_bps, o.dd_freeze_bps), (0x0800_0000_0000_000d, 0x0204, 0x0205));
        assert_eq!((o.nps_peak, o.nps_peak_at), (0x0800_0000_0000_000e, -0x0800_0000_0000_000f));
        // Byte offsets the executor and the sweep filter or read: owner and
        // market at Position's 8 and 40, kind 72, nonce 79, exec_deadline 247
        let f = PENDING_ORDER_FIXTURE;
        assert_eq!((&f[8..40], &f[40..72]), (o.owner.as_ref(), o.market.as_ref()));
        assert_eq!(f[72], PendingOrderData::KIND_LP_WITHDRAW);
        assert_eq!(&f[79..87], &o.nonce.to_le_bytes());
        assert_eq!(&f[247..255], &o.exec_deadline.to_le_bytes());
        assert_eq!(&f[293..301], &o.min_shares_out.to_le_bytes());
        assert_eq!(&f[321..329], &o.nps_peak_at.to_le_bytes());
        // And it re-serialises to the same bytes
        let mut out = f[..8].to_vec();
        out.extend(borsh::to_vec(&o).unwrap());
        assert_eq!(out, f);
        // The OrderKind tags (perps-core's order_kind_tags_are_pinned)
        assert_eq!(
            [PendingOrderData::KIND_OPEN, PendingOrderData::KIND_CLOSE, PendingOrderData::KIND_LP_DEPOSIT, PendingOrderData::KIND_LP_WITHDRAW],
            [0, 1, 2, 3]
        );
    }

    /// The addresses perps-core's `order_and_position_seeds` pins for nonce
    /// 1 of owner `1111..2` on the OIL market (state/order.rs).
    #[test]
    fn order_seeds_match_the_program() {
        let program: Pubkey = "Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS".parse().unwrap();
        let owner: Pubkey = "11111111111111111111111111111112".parse().unwrap();
        let market: Pubkey = "6Chy7k9ArMFQamqogr5jsYVoRTbnP9TaCxvDqRV6ntD9".parse().unwrap();
        let pda = |seed: &[u8]| {
            Pubkey::find_program_address(&[seed, owner.as_ref(), market.as_ref(), &1u64.to_le_bytes()], &program).0
        };
        assert_eq!(pda(PendingOrderData::SEED).to_string(), "6PRXrpvS1xxEYcW6EpgNAqBa2rt3C1hPfM8R3ahhbSi3");
        assert_eq!(pda(PendingOrderData::POSITION_SEED).to_string(), "HDV5FU1bdGwjYRbdZmNv89npf6wrvinSYtbGkFecYzSs");
    }

    #[test]
    fn decode_rejects_other_accounts() {
        let program = Pubkey::new_unique();
        assert!(decode_account::<LpPoolData>(&Pubkey::default(), LP_POOL_FIXTURE, &program, "LpPool").is_none());
        assert!(decode_account::<LpPoolData>(&program, LP_POOL_FIXTURE, &program, "Market").is_none());
        assert!(decode_account::<LpPoolData>(&program, &LP_POOL_FIXTURE[..100], &program, "LpPool").is_none());
        assert!(decode_account::<LpPoolData>(&program, &[], &program, "LpPool").is_none());
        // An order shares Position's owner and market offsets, not its type
        assert!(decode_account::<PositionData>(&program, PENDING_ORDER_FIXTURE, &program, "Position").is_none());
        assert!(decode_account::<PendingOrderData>(&program, &PENDING_ORDER_FIXTURE[..300], &program, "PendingOrder").is_none());
    }

    #[test]
    fn market_offsets_of_the_appended_fields() {
        // §16.3: funding_carry_secs at 283 and settled_at at 287; D47: the
        // oracle fields at 295..431; D57: the delayed-order fields at
        // 431..492, then 32 bytes of padding (LEN 524)
        let m = MarketData {
            pyth_price_feed: Pubkey::new_from_array([0x0f; 32]),
            long_open_interest: 0x1111_2222_3333_4444,
            short_open_interest: 0x5555_6666_7777_8888,
            is_paused: true,
            funding_carry_secs: 0xa1b2_c3d4,
            settled_at: -0x0102_0304_0506_0708,
            pyth_feed_id: [0xf1; 32],
            oracle_program: Pubkey::new_from_array([0xf2; 32]),
            pending_price_feed: Pubkey::new_from_array([0xf3; 32]),
            pending_feed_id: [0xf4; 32],
            pending_oracle_at: -0x0a0b_0c0d_0e0f_1011,
            min_delay_secs: 0x0a0b_0c0d,
            publish_window_secs: 0x1a1b_1c1d,
            keeper_fee: 0x0800_0000_0000_0001,
            liq_max_age_secs: 0x2a2b_2c2d,
            paused_at: -0x0800_0000_0000_0002,
            pending_long_oi: 0x0800_0000_0000_0003,
            pending_short_oi: 0x0800_0000_0000_0004,
            pending_buy_size: 0x0800_0000_0000_0005,
            pending_sell_size: 0x0800_0000_0000_0006,
            conf_adverse_fill: true,
            ..Default::default()
        };
        let mut b = vec![0u8; 8];
        b.extend(borsh::to_vec(&m).unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let i64_at = |o: usize| i64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        // Unchanged offsets the SDK, frontend and getProgramAccounts filters use
        assert_eq!(&b[104..136], &[0x0f; 32]);
        assert_eq!(u64_at(168), 0x1111_2222_3333_4444);
        assert_eq!(u64_at(176), 0x5555_6666_7777_8888);
        assert_eq!(b[241], 1);
        assert_eq!(u32_at(283), 0xa1b2_c3d4);
        assert_eq!(i64_at(287), -0x0102_0304_0506_0708);
        assert_eq!(&b[295..327], &[0xf1; 32]);
        assert_eq!(&b[327..359], &[0xf2; 32]);
        assert_eq!(&b[359..391], &[0xf3; 32]);
        assert_eq!(&b[391..423], &[0xf4; 32]);
        assert_eq!(i64_at(423), -0x0a0b_0c0d_0e0f_1011);
        // perps-core's order_fields_are_appended (state/market.rs)
        assert_eq!([u32_at(431), u32_at(435)], [0x0a0b_0c0d, 0x1a1b_1c1d]);
        assert_eq!(u64_at(439), 0x0800_0000_0000_0001);
        assert_eq!(u32_at(447), 0x2a2b_2c2d);
        assert_eq!(i64_at(451), -0x0800_0000_0000_0002);
        assert_eq!(
            [u64_at(459), u64_at(467), u64_at(475), u64_at(483)],
            [0x0800_0000_0000_0003, 0x0800_0000_0000_0004, 0x0800_0000_0000_0005, 0x0800_0000_0000_0006]
        );
        assert_eq!(b[491], 1);
        assert_eq!(b.len(), 492);
        assert_eq!(b.len() + 32, MarketData::LEN);
        // A whole account (with its padding) decodes back to the same market
        b.extend([0u8; 32]);
        let program = Pubkey::new_unique();
        b[..8].copy_from_slice(&anchor_discriminator("account", "Market"));
        assert_eq!(decode_account::<MarketData>(&program, &b, &program, "Market"), Some(m));
    }

    /// `liq_max_age()` reads 0 as perps-core's default, which is the
    /// mirror's constant.
    #[test]
    fn liq_max_age_reads_zero_as_the_programs_default() {
        let src = include_str!("../../../programs/perps-core/src/state/market.rs");
        assert!(src.contains(&format!("pub const DEFAULT_LIQ_MAX_AGE_SECS: u32 = {};", DEFAULT_LIQ_MAX_AGE_SECS)));
        assert_eq!(MarketData::default().liq_max_age(), 15);
        assert_eq!(MarketData { liq_max_age_secs: 7, ..Default::default() }.liq_max_age(), 7);
    }

    /// perps-core's `Market::LEN` sum (state/market.rs) is the mirror's.
    #[test]
    fn market_len_matches_the_program() {
        let src = include_str!("../../../programs/perps-core/src/state/market.rs");
        let start = src.find("pub const LEN: usize = ").unwrap();
        let end = start + src[start..].find(';').unwrap();
        let len: usize = src[start + "pub const LEN: usize = ".len()..end]
            .lines()
            .map(|l| l.split("//").next().unwrap().trim().trim_end_matches('+').trim())
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<usize>().unwrap())
            .sum();
        assert_eq!(len, MarketData::LEN);
    }

    /// perps-core's `appended_fields_have_pinned_offsets` (state/position.rs).
    #[test]
    fn position_status_offset_matches_layout() {
        let p = PositionData {
            status: STATUS_OPENING,
            bump: 0xee,
            opened_price: 0x0102_0304_0506_0708,
            close_order_nonce: 0x0800_0000_0000_0001,
            last_fill_publish_time: -0x0800_0000_0000_0002,
            ..Default::default()
        };
        let mut b = vec![0u8; 8];
        b.extend(borsh::to_vec(&p).unwrap());
        assert_eq!(b[133], 3);
        assert_eq!(b[135], 0xee);
        assert_eq!(&b[136..144], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&b[144..152], &0x0800_0000_0000_0001u64.to_le_bytes());
        assert_eq!(&b[152..160], &(-0x0800_0000_0000_0002i64).to_le_bytes());
        // Position::LEN = 168 with 8 bytes of padding
        assert_eq!(b.len() + 8, 168);
    }

    /// perps-core's `Position::LEN` sum (state/position.rs) is the mirror's
    /// serialized size plus the 8 bytes of padding.
    #[test]
    fn position_len_matches_the_program() {
        let src = include_str!("../../../programs/perps-core/src/state/position.rs");
        let start = src.find("pub const LEN: usize = ").unwrap();
        let end = start + src[start..].find(';').unwrap();
        let len: usize = src[start + "pub const LEN: usize = ".len()..end]
            .lines()
            .map(|l| l.split("//").next().unwrap().trim().trim_end_matches('+').trim())
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<usize>().unwrap())
            .sum();
        assert_eq!(len, 168);
        assert_eq!(8 + borsh::to_vec(&PositionData::default()).unwrap().len() + 8, len);
    }
}
