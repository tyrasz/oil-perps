use anchor_lang::prelude::*;
use crate::{pyth_receiver, session};

#[account]
#[derive(Default)]
pub struct Market {
    pub authority: Pubkey,
    pub collateral_mint: Pubkey,
    pub vault: Pubkey,
    pub pyth_price_feed: Pubkey,

    // Commodity identifier (e.g., "OIL", "GOLD", "SILVER")
    pub commodity: [u8; 8],             // Fixed-size commodity identifier

    // Market parameters
    pub max_leverage: u32,              // 20x = 20_000 (3 decimals)
    pub maintenance_margin_ratio: u32,  // 5% = 500 (2 decimals, basis points)
    pub initial_margin_ratio: u32,      // 10% = 1000 (2 decimals, basis points)
    pub taker_fee: u32,                 // 0.05% = 5 (2 decimals, basis points)
    pub maker_fee: u32,                 // 0.02% = 2 (2 decimals, basis points)
    pub liquidation_fee: u32,           // 2.5% = 250 (2 decimals, basis points)

    // Open interest tracking
    pub long_open_interest: u64,        // In base units (oil contracts)
    pub short_open_interest: u64,       // In base units (oil contracts)
    pub max_open_interest: u64,         // Cap per side

    // Funding rate
    pub cumulative_funding: i64,        // Running funding per whole contract, USDC (6 decimals); + = longs paid
    pub last_funding_time: i64,         // Unix timestamp
    pub funding_interval: i64,          // Seconds between funding (3600 = 1 hour)

    // Insurance fund
    pub insurance_fund: u64,            // Accumulated from liquidations

    // Counters. Statistics, not nonces: `total_positions` counts filled
    // house opens. open_position still seeds its Position PDA with it until
    // it is removed; order-born positions are seeded by
    // `UserAccount.order_nonce` under `PendingOrder::POSITION_SEED`
    // (docs/lp-pool.md D57 (12)).
    pub total_positions: u64,
    pub total_trades: u64,

    pub bump: u8,
    pub is_paused: bool,

    // Risk controls (set with update_market_config). These occupy what used to
    // be padding, so markets created before they existed read them as zero.
    pub session_schedule: u8,                 // crate::session::SCHEDULE_*; 0 = always open
    pub pre_close_window_secs: u32,           // Weekend margins apply this long before the weekly close; 0 = off
    pub weekend_initial_margin_ratio: u32,    // Basis points; 0 = use initial_margin_ratio
    pub weekend_maintenance_margin_ratio: u32, // Basis points; 0 = use maintenance_margin_ratio
    pub max_confidence_bps: u32,              // Max Pyth confidence / price; 0 = oracle default (1%)
    pub min_oracle_price: u64,                // 6 decimals; prices below halt the market; 0 = off
    pub settlement_price: u64,                // 6 decimals; non-zero once settle_market has run
    pub funding_rate: i64,                    // Latest per-period funding rate (6 decimals, 100 = 0.01%)
    pub funding_carry_secs: u32,              // Open seconds accrued but not yet charged (docs/lp-pool.md §8)
    pub settled_at: i64,                      // Unix time settle_market ran; 0 = not settled (or settled before it existed)

    // Oracle (docs/lp-pool.md D47), appended at 295..431. `pyth_price_feed`
    // (offset 104) is the pinned Pyth Solana Receiver `PriceUpdateV2`
    // account (the push oracle's shard-0 feed account, or the mock on a
    // localnet); read_price also requires these:
    pub pyth_feed_id: [u8; 32],               // 295  Pyth feed id the account must carry
    pub oracle_program: Pubkey,               // 327  required owner: ProtocolConfig.oracle_program when the feed was set
    // Timelocked feed rotation (propose / apply / cancel_oracle_feed)
    pub pending_price_feed: Pubkey,           // 359
    pub pending_feed_id: [u8; 32],            // 391
    pub pending_oracle_at: i64,               // 423  when the pending feed may be applied; 0 = none

    // Delayed orders (docs/lp-pool.md D57), appended at 431..492. Unlike the
    // risk controls above, the four params are never set to zero:
    // initialize_market writes the DEFAULT_* constants and
    // update_market_config treats 0 as "keep". A 0 occurs only on a
    // `Default`-built or patched market (unit tests, the sim); min_delay(),
    // publish_window() and liq_max_age() read it as the default, while a
    // keeper_fee of 0 means no fee.
    pub min_delay_secs: u32,                  // 431  t* = max(clock, pinned publish_time) + this
    pub publish_window_secs: u32,             // 435  a qualifying update has publish_time <= t* + this
    pub keeper_fee: u64,                      // 439  collateral base units; each order snapshots it at commit
    pub liq_max_age_secs: u32,                // 447  oldest pinned price liquidate and adl accept
    pub paused_at: i64,                       // 451  last false -> true change of is_paused; 0 = never
    // Reservations of pending orders (cap option A, D57 (1)): OI and net
    // cap headroom taken at commit, released at execute or cancel
    pub pending_long_oi: u64,                 // 459
    pub pending_short_oi: u64,                // 467
    pub pending_buy_size: u64,                // 475
    pub pending_sell_size: u64,               // 483
    pub conf_adverse_fill: bool,              // 491  fill at price ± conf against the trader (D57 (6))
}

// Delayed-order parameters (docs/lp-pool.md D57 (2)-(6)): what
// initialize_market writes, and the bounds update_market_config enforces on
// a non-zero value.

/// D57 (3): wall time minus the cluster clock measured at most 1.01 s on
/// mainnet, and a pro feed's clock minus publish time at most 5 s. A clock
/// lagging wall time by more than this is a documented residual.
pub const DEFAULT_MIN_DELAY_SECS: u32 = 3;
/// Never 0: with `min_delay` 0 the pinned update itself qualifies, and its
/// price is known at commit.
pub const MIN_MIN_DELAY_SECS: u32 = 1;
pub const MAX_MIN_DELAY_SECS: u32 = 30;

/// D57 (4). Also `publish_window_secs + EXEC_GRACE_SECS < funding_interval`,
/// so at most one funding crank falls between t* and the execution.
pub const DEFAULT_PUBLISH_WINDOW_SECS: u32 = 30;
pub const MIN_PUBLISH_WINDOW_SECS: u32 = 5;
pub const MAX_PUBLISH_WINDOW_SECS: u32 = 40;

/// D57 (5): 0.10 USDC at 6 decimals, flat per order; at most 5 USDC.
pub const DEFAULT_KEEPER_FEE: u64 = 100_000;
/// The smallest fee update_market_config can set: it reads 0 as "keep",
/// like the other three params, so a market cannot be made fee-free
/// through it. D57 (5) gives only the maximum.
pub const MIN_KEEPER_FEE: u64 = 1;
pub const MAX_KEEPER_FEE: u64 = 5_000_000;

/// D57 (2): above the pusher's 5 s default heartbeat (at most 10 s); the
/// pinned account's on-chain age reached 8.9 s in D56's live run.
pub const DEFAULT_LIQ_MAX_AGE_SECS: u32 = 15;
pub const MIN_LIQ_MAX_AGE_SECS: u32 = 1;
/// `MAX_PRICE_AGE_SECS` (60), the bound every other read uses.
pub const MAX_LIQ_MAX_AGE_SECS: u32 = crate::price::MAX_PRICE_AGE_SECS as u32;

/// D57 (6): off until the step-0 capture shows several prices per second.
pub const DEFAULT_CONF_ADVERSE_FILL: bool = false;

impl Market {
    pub const LEN: usize = 8 +  // discriminator
        32 +  // authority
        32 +  // collateral_mint
        32 +  // vault
        32 +  // pyth_price_feed
        8 +   // commodity identifier
        4 +   // max_leverage
        4 +   // maintenance_margin_ratio
        4 +   // initial_margin_ratio
        4 +   // taker_fee
        4 +   // maker_fee
        4 +   // liquidation_fee
        8 +   // long_open_interest
        8 +   // short_open_interest
        8 +   // max_open_interest
        8 +   // cumulative_funding
        8 +   // last_funding_time
        8 +   // funding_interval
        8 +   // insurance_fund
        8 +   // total_positions
        8 +   // total_trades
        1 +   // bump
        1 +   // is_paused
        1 +   // session_schedule
        4 +   // pre_close_window_secs
        4 +   // weekend_initial_margin_ratio
        4 +   // weekend_maintenance_margin_ratio
        4 +   // max_confidence_bps
        8 +   // min_oracle_price
        8 +   // settlement_price
        8 +   // funding_rate
        4 +   // funding_carry_secs
        8 +   // settled_at
        32 +  // pyth_feed_id
        32 +  // oracle_program
        32 +  // pending_price_feed
        32 +  // pending_feed_id
        8 +   // pending_oracle_at
        4 +   // min_delay_secs
        4 +   // publish_window_secs
        8 +   // keeper_fee
        4 +   // liq_max_age_secs
        8 +   // paused_at
        8 +   // pending_long_oi
        8 +   // pending_short_oi
        8 +   // pending_buy_size
        8 +   // pending_sell_size
        1 +   // conf_adverse_fill
        32;   // padding for future use (e.g. a sticky feed lead estimate, D57 (3))

    /// Convert commodity bytes to string
    pub fn commodity_str(&self) -> String {
        String::from_utf8_lossy(&self.commodity)
            .trim_end_matches('\0')
            .to_string()
    }

    /// PDA seed for this market's commodity: the identifier without padding.
    pub fn commodity_seed(&self) -> &[u8] {
        let len = self.commodity.iter().position(|&b| b == 0).unwrap_or(self.commodity.len());
        &self.commodity[..len]
    }

    /// 1-8 uppercase ASCII letters or digits, e.g. "OIL", "NATGAS".
    pub fn is_valid_commodity(s: &str) -> bool {
        !s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    }

    /// Create commodity bytes from string
    pub fn commodity_from_str(s: &str) -> [u8; 8] {
        let mut bytes = [0u8; 8];
        let src = s.as_bytes();
        let len = src.len().min(8);
        bytes[..len].copy_from_slice(&src[..len]);
        bytes
    }

    /// Whether `size` more long contracts fit the cap: open interest plus
    /// the OI pending open orders reserved at commit (cap option A, D57 (1))
    /// plus `size`, at most `max_open_interest`. Counting the reservations
    /// keeps a venue fill or an immediate open from taking headroom an order
    /// already holds, so the cap cannot fail when that order executes.
    pub fn can_increase_long_oi(&self, size: u64) -> bool {
        oi_fits(self.long_open_interest, self.pending_long_oi, size, self.max_open_interest)
    }

    /// The short side of `can_increase_long_oi`.
    pub fn can_increase_short_oi(&self, size: u64) -> bool {
        oi_fits(self.short_open_interest, self.pending_short_oi, size, self.max_open_interest)
    }
}

impl Market {
    pub fn is_settled(&self) -> bool {
        self.settlement_price > 0
    }

    /// Whether the market is within its trading session at `now`.
    pub fn is_in_session(&self, now: i64) -> bool {
        session::is_open(self.session_schedule, now)
    }

    /// Whether funding has been cranked recently enough for LP flows (§8):
    /// settled, or fewer than `funding_interval` open seconds (plus carry)
    /// since the last crank.
    pub fn funding_current(&self, now: i64) -> bool {
        session::funding_current(
            self.session_schedule,
            self.is_settled(),
            self.last_funding_time,
            self.funding_carry_secs,
            self.funding_interval,
            now,
        )
    }

    /// Whether weekend margin requirements apply at `now`.
    pub fn in_pre_close_window(&self, now: i64) -> bool {
        session::in_pre_close_window(self.session_schedule, now, self.pre_close_window_secs)
    }

    /// `(initial, maintenance)` margin ratios in force at `now`, in basis points.
    /// Before the weekly close they rise to the weekend values, so positions
    /// are carried over the closure with enough margin to absorb a gap.
    pub fn margin_ratios(&self, now: i64) -> (u32, u32) {
        if self.in_pre_close_window(now) {
            (
                self.initial_margin_ratio.max(self.weekend_initial_margin_ratio),
                self.maintenance_margin_ratio.max(self.weekend_maintenance_margin_ratio),
            )
        } else {
            (self.initial_margin_ratio, self.maintenance_margin_ratio)
        }
    }

    /// Collateral to post at `now` for a position of `notional` at `leverage`
    /// (3 decimals, 10x = 10_000): `notional / leverage`, rounded up.
    /// Returns `None` if that is below the initial margin in force, i.e. the
    /// leverage is higher than the market currently allows.
    pub fn required_collateral(&self, notional: u64, leverage: u32, now: i64) -> Option<u64> {
        if leverage == 0 {
            return None;
        }
        let (initial_margin_ratio, _) = self.margin_ratios(now);
        let collateral = ceil_div(notional as u128 * 1_000, leverage as u128);
        let initial_margin = ceil_div(notional as u128 * initial_margin_ratio as u128, 10_000);
        if collateral < initial_margin {
            return None;
        }
        u64::try_from(collateral).ok()
    }

    /// Stage-2 liquidator reward target: `liquidation_fee` applied to the
    /// maintenance margin **in force** (`mmr`) on `notional`, which callers
    /// pass as the position's `opened_notional` (docs/lp-pool.md §6.4, D8).
    /// Basing it on the margin requirement rather than on whatever collateral
    /// is left keeps the reward from falling to zero on positions that are
    /// already underwater, which are the ones that most need liquidating.
    pub fn liquidation_reward_target(&self, notional: u64, mmr: u32) -> u64 {
        let reward = (notional as u128) * mmr as u128 * self.liquidation_fee as u128 / 100_000_000;
        reward.min(u64::MAX as u128) as u64
    }

    /// Whether a pending open or LP deposit committed at `committed_at` is
    /// cancelled, with no fee, by a pause (docs/lp-pool.md D57): the market
    /// is paused now, or was paused at or after the commit, even if it has
    /// been unpaused since. Execution then never depends on when an executor
    /// chose to act around an unpause. `paused_at == 0` means never paused.
    pub fn pause_cancels(&self, committed_at: i64) -> bool {
        self.is_paused || (self.paused_at != 0 && self.paused_at >= committed_at)
    }

    /// Oldest pinned price liquidate and adl accept, in seconds (D57 (2)).
    /// 0 occurs only on a `Default`-built market (initialize_market writes
    /// the default and update_market_config keeps the value on 0) and reads
    /// as the default, as in min_delay() and publish_window().
    pub fn liq_max_age(&self) -> u64 {
        if self.liq_max_age_secs == 0 {
            DEFAULT_LIQ_MAX_AGE_SECS as u64
        } else {
            self.liq_max_age_secs as u64
        }
    }

    /// `min_delay_secs`, with 0 read as the default. With a delay of 0, t*
    /// would be the pinned update's own publish time, so that update would
    /// qualify and its price would be known at commit.
    pub fn min_delay(&self) -> i64 {
        if self.min_delay_secs == 0 {
            DEFAULT_MIN_DELAY_SECS as i64
        } else {
            self.min_delay_secs as i64
        }
    }

    /// `publish_window_secs`, with 0 read as the default, like min_delay().
    pub fn publish_window(&self) -> i64 {
        if self.publish_window_secs == 0 {
            DEFAULT_PUBLISH_WINDOW_SECS as i64
        } else {
            self.publish_window_secs as i64
        }
    }

    /// An order's target time `t* = max(t_c + lead, p_c) + min_delay()`:
    /// `committed_at` is the clock at commit (t_c) and `anchor_publish_time`
    /// the pinned feed's publish time then (p_c), so a lagging clock cannot
    /// pull t* into the past. `lead_secs` is an estimate of how far the
    /// clock lags; 0 for now (D57 (3)), a parameter so a sticky estimate can
    /// be added without changing callers. `None` on overflow. The rule is
    /// `pyth_receiver::anchored_target_time`; commit refuses first with
    /// `clock_behind_feed`, as `pyth_receiver::target_time` does.
    pub fn order_target_time(&self, committed_at: i64, anchor_publish_time: i64, lead_secs: i64) -> Option<i64> {
        pyth_receiver::anchored_target_time(committed_at, anchor_publish_time, self.min_delay(), lead_secs)
    }

    /// commit's ClockBehindFeed refusal: the pinned feed is ahead of the
    /// lead-corrected clock by more than the delay,
    /// `p_c - (t_c + lead) > min_delay()`. The lead moves the refusal as it
    /// moves t*'s clock term, so an estimate that already covers the lag
    /// does not refuse. With the lead at 0 (D57 (3)) this is
    /// `p_c - t_c > min_delay`. In i128, so no input overflows
    /// (`pyth_receiver::clock_behind_feed`).
    pub fn clock_behind_feed(&self, committed_at: i64, anchor_publish_time: i64, lead_secs: i64) -> bool {
        pyth_receiver::clock_behind_feed(committed_at, anchor_publish_time, self.min_delay(), lead_secs)
    }

    /// `exec_deadline = t* + publish_window() + EXEC_GRACE_SECS`, written
    /// to the order at commit. `None` on overflow
    /// (`pyth_receiver::exec_deadline`).
    pub fn order_exec_deadline(&self, target_time: i64) -> Option<i64> {
        pyth_receiver::exec_deadline(target_time, self.publish_window())
    }

    /// The oracle-rotation rule for an order that can execute until
    /// `exec_deadline` (D47, D57), as `params_for_order` is for the pool
    /// params: no feed rotation takes effect while an order is live. Under
    /// an oracle program that is not a Pyth Receiver, an order executes only
    /// with the market's pinned account and its snapshot feed id
    /// (`read_order_update`), so a rotation applied between commit and
    /// execution leaves no update that can execute it; apply_oracle_feed is
    /// permissionless, and whoever applied it after seeing the price at t*
    /// would choose no fill. Every commit calls this after it computes the
    /// deadline: a rotation due before the deadline (`exec_deadline >
    /// pending_oracle_at`, one already due included) refuses the commit
    /// (OracleChangePending) until it is applied. execute needs the clock
    /// before `exec_deadline` and apply_oracle_feed at or after
    /// `pending_oracle_at`, so a later rotation cannot land before the
    /// execution. propose_oracle_feed applies at once only while `lp_shares
    /// == 0`, when no order can be live (`params_for_order`). On every
    /// oracle program alike, though a Receiver market's orders would survive
    /// a rotation: one rule, and rotations are rare.
    pub fn oracle_for_order(&self, exec_deadline: i64) -> Result<()> {
        require!(
            self.pending_oracle_at == 0 || exec_deadline <= self.pending_oracle_at,
            crate::errors::PerpsError::OracleChangePending
        );
        Ok(())
    }
}

pub(crate) fn ceil_div(a: u128, b: u128) -> u128 {
    (a + b - 1) / b
}

/// `oi + pending + size <= max`, false on overflow.
fn oi_fits(oi: u64, pending: u64, size: u64, max: u64) -> bool {
    oi.checked_add(pending).and_then(|x| x.checked_add(size)).map_or(false, |x| x <= max)
}

/// Funding for one period per whole contract, in USDC (6 decimals): the
/// period's rate (6 decimals) applied to that period's price. Accumulating
/// this, rather than the bare rate, charges each period at its own price.
pub fn funding_per_contract(rate: i64, price: u64) -> i64 {
    let amount = rate as i128 * price as i128 / 1_000_000;
    amount.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Split a position's final equity into what is paid out and what is owed.
/// Returns `(payout, deficit)`; at most one of them is non-zero.
pub fn split_equity(equity: i64) -> (u64, u64) {
    if equity >= 0 {
        (equity as u64, 0)
    } else {
        (0, equity.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OIL as configured by scripts/initialize-market.ts.
    fn oil_market() -> Market {
        Market {
            max_leverage: 20_000,
            initial_margin_ratio: 1_000,
            maintenance_margin_ratio: 500,
            liquidation_fee: 100,
            ..Default::default()
        }
    }

    const NOTIONAL: u64 = 7_500_000_000; // $7,500

    #[test]
    fn collateral_follows_chosen_leverage() {
        let m = oil_market();
        assert_eq!(m.required_collateral(NOTIONAL, 2_000, 0), Some(3_750_000_000)); // 2x
        assert_eq!(m.required_collateral(NOTIONAL, 5_000, 0), Some(1_500_000_000)); // 5x
        assert_eq!(m.required_collateral(NOTIONAL, 10_000, 0), Some(750_000_000)); // 10x
    }

    #[test]
    fn leverage_above_initial_margin_is_rejected() {
        // 10% initial margin caps leverage at 10x even though max_leverage is 20x
        let m = oil_market();
        assert_eq!(m.required_collateral(NOTIONAL, 10_001, 0), None);
        assert_eq!(m.required_collateral(NOTIONAL, 20_000, 0), None);
        assert_eq!(m.required_collateral(NOTIONAL, 0, 0), None);
    }

    #[test]
    fn collateral_rounds_up() {
        // $1 at 3x = 0.333334
        let m = Market { initial_margin_ratio: 1_000, ..Default::default() };
        assert_eq!(m.required_collateral(1_000_000, 3_000, 0), Some(333_334));
    }

    #[test]
    fn commodity_seed_is_the_unpadded_identifier() {
        for id in ["OIL", "GOLD", "NATGAS", "COPPER12"] {
            let m = Market { commodity: Market::commodity_from_str(id), ..Default::default() };
            assert_eq!(m.commodity_seed(), id.as_bytes());
        }
    }

    #[test]
    fn market_and_user_addresses_match_off_chain_derivation() {
        // Same values are pinned in frontend/src/utils/pda.test.ts and the keeper.
        let mint: Pubkey = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU".parse().unwrap();
        let oil = Market { commodity: Market::commodity_from_str("OIL"), collateral_mint: mint, ..Default::default() };
        let (market, _) = Pubkey::find_program_address(
            &[b"market", oil.collateral_mint.as_ref(), oil.commodity_seed()],
            &crate::ID,
        );
        assert_eq!(market.to_string(), "6Chy7k9ArMFQamqogr5jsYVoRTbnP9TaCxvDqRV6ntD9");

        let owner: Pubkey = "11111111111111111111111111111112".parse().unwrap();
        let (user, _) = Pubkey::find_program_address(&[b"user", owner.as_ref(), market.as_ref()], &crate::ID);
        assert_eq!(user.to_string(), "4NBuxBaDE8SpGFiytjqTmkYqkyc628SAsGxrc51jkHso");
    }

    #[test]
    fn validates_commodity_identifiers() {
        assert!(Market::is_valid_commodity("OIL"));
        assert!(Market::is_valid_commodity("NATGAS"));
        for bad in ["", "oil", "OIL GAS", "TOOLONGID", "OIL\0", "ÖL"] {
            assert!(!Market::is_valid_commodity(bad), "{:?}", bad);
        }
    }

    #[test]
    fn each_commodity_gets_its_own_market_address() {
        let program = crate::ID;
        let mint = Pubkey::new_unique();
        let pda = |c: &str| Pubkey::find_program_address(&[b"market", mint.as_ref(), c.as_bytes()], &program).0;
        let ids = ["OIL", "GOLD", "SILVER", "NATGAS", "COPPER"];
        let addresses: std::collections::HashSet<_> = ids.iter().map(|c| pda(c)).collect();
        assert_eq!(addresses.len(), ids.len());
        // The init seed (raw string) matches the seed later instructions use
        let oil = Market { commodity: Market::commodity_from_str("OIL"), collateral_mint: mint, ..Default::default() };
        assert_eq!(
            Pubkey::find_program_address(&[b"market", oil.collateral_mint.as_ref(), oil.commodity_seed()], &program).0,
            pda("OIL")
        );
    }

    /// D47 appended the oracle fields: 298 -> 434; D57 the delayed-order
    /// fields: 434 -> 524 (pre-launch, no deployed markets to migrate).
    /// `8 + serialized + 32` padding bytes.
    #[test]
    fn account_size_includes_the_order_fields() {
        assert_eq!(Market::LEN, 524);
        let serialized = anchor_lang::prelude::borsh::to_vec(&Market::default()).unwrap().len();
        assert_eq!(8 + serialized + 32, Market::LEN);
    }

    /// docs/lp-pool.md D47: the oracle fields follow `settled_at`, at
    /// 295..431; `pyth_price_feed` stays at 104 and the open interest at
    /// 168/176 (the frontend reads those offsets).
    #[test]
    fn oracle_fields_are_appended() {
        use anchor_lang::AccountSerialize;
        let m = Market {
            pyth_price_feed: Pubkey::new_from_array([1; 32]),
            long_open_interest: 0x0102,
            short_open_interest: 0x0304,
            settled_at: -3,
            pyth_feed_id: [2; 32],
            oracle_program: Pubkey::new_from_array([3; 32]),
            pending_price_feed: Pubkey::new_from_array([4; 32]),
            pending_feed_id: [5; 32],
            pending_oracle_at: -7,
            ..Default::default()
        };
        let mut b = Vec::new();
        m.try_serialize(&mut b).unwrap();
        assert_eq!(&b[104..136], &[1; 32]);
        assert_eq!(&b[168..176], &0x0102u64.to_le_bytes());
        assert_eq!(&b[176..184], &0x0304u64.to_le_bytes());
        assert_eq!(&b[287..295], &(-3i64).to_le_bytes());
        assert_eq!(&b[295..327], &[2; 32]);
        assert_eq!(&b[327..359], &[3; 32]);
        assert_eq!(&b[359..391], &[4; 32]);
        assert_eq!(&b[391..423], &[5; 32]);
        assert_eq!(&b[423..431], &(-7i64).to_le_bytes());
        // The D57 fields follow (order_fields_are_appended)
        assert_eq!(b.len() + 32, Market::LEN);
    }

    /// docs/lp-pool.md D57: the delayed-order fields follow
    /// `pending_oracle_at`, at 431..492; every earlier offset is unchanged
    /// (the price-pusher, frontend, SDK and keeper read 40, 104, 136, 168,
    /// 176, 241, 267, 287, 295, 327 and 423).
    #[test]
    fn order_fields_are_appended() {
        use anchor_lang::AccountSerialize;
        let m = Market {
            vault: Pubkey::new_from_array([9; 32]),
            pyth_price_feed: Pubkey::new_from_array([1; 32]),
            long_open_interest: 0x0102,
            short_open_interest: 0x0304,
            is_paused: true,
            settlement_price: 0x0506,
            settled_at: -3,
            pyth_feed_id: [2; 32],
            oracle_program: Pubkey::new_from_array([3; 32]),
            pending_oracle_at: -7,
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
        let mut b = Vec::new();
        m.try_serialize(&mut b).unwrap();
        // Earlier offsets
        assert_eq!(&b[72..104], &[9; 32]);
        assert_eq!(&b[104..136], &[1; 32]);
        assert_eq!(&b[168..176], &0x0102u64.to_le_bytes());
        assert_eq!(&b[176..184], &0x0304u64.to_le_bytes());
        assert_eq!(b[241], 1);
        assert_eq!(&b[267..275], &0x0506u64.to_le_bytes());
        assert_eq!(&b[287..295], &(-3i64).to_le_bytes());
        assert_eq!(&b[295..327], &[2; 32]);
        assert_eq!(&b[327..359], &[3; 32]);
        assert_eq!(&b[423..431], &(-7i64).to_le_bytes());
        // Appended
        assert_eq!(&b[431..435], &0x0a0b_0c0du32.to_le_bytes());
        assert_eq!(&b[435..439], &0x1a1b_1c1du32.to_le_bytes());
        assert_eq!(&b[439..447], &0x0800_0000_0000_0001u64.to_le_bytes());
        assert_eq!(&b[447..451], &0x2a2b_2c2du32.to_le_bytes());
        assert_eq!(&b[451..459], &(-0x0800_0000_0000_0002i64).to_le_bytes());
        assert_eq!(&b[459..467], &0x0800_0000_0000_0003u64.to_le_bytes());
        assert_eq!(&b[467..475], &0x0800_0000_0000_0004u64.to_le_bytes());
        assert_eq!(&b[475..483], &0x0800_0000_0000_0005u64.to_le_bytes());
        assert_eq!(&b[483..491], &0x0800_0000_0000_0006u64.to_le_bytes());
        assert_eq!(b[491], 1);
        assert_eq!(b.len(), 492);
        assert_eq!(b.len() + 32, Market::LEN);
    }

    #[test]
    fn order_param_defaults_are_within_bounds() {
        assert!((MIN_MIN_DELAY_SECS..=MAX_MIN_DELAY_SECS).contains(&DEFAULT_MIN_DELAY_SECS));
        assert!((MIN_PUBLISH_WINDOW_SECS..=MAX_PUBLISH_WINDOW_SECS).contains(&DEFAULT_PUBLISH_WINDOW_SECS));
        assert!((MIN_KEEPER_FEE..=MAX_KEEPER_FEE).contains(&DEFAULT_KEEPER_FEE));
        assert!((MIN_LIQ_MAX_AGE_SECS..=MAX_LIQ_MAX_AGE_SECS).contains(&DEFAULT_LIQ_MAX_AGE_SECS));
        assert_eq!(MAX_LIQ_MAX_AGE_SECS as u64, crate::price::MAX_PRICE_AGE_SECS);
        assert_eq!(
            (DEFAULT_MIN_DELAY_SECS, DEFAULT_PUBLISH_WINDOW_SECS, DEFAULT_KEEPER_FEE, DEFAULT_LIQ_MAX_AGE_SECS, DEFAULT_CONF_ADVERSE_FILL),
            (3, 30, 100_000, 15, false)
        );
        // The widest window plus the grace fits in the shortest funding
        // interval initialize_market accepts, so the config rule
        // `window + grace < funding_interval` holds on every market
        assert!(MAX_PUBLISH_WINDOW_SECS as i64 + crate::state::EXEC_GRACE_SECS < crate::instructions::MIN_FUNDING_INTERVAL);
    }

    /// A pause at or after the commit cancels, even once unpaused; a pause
    /// lifted before the commit does not. Same second: a pause at S cancels
    /// an order committed at S.
    #[test]
    fn pause_cancels_orders_committed_before_the_last_pause() {
        let m = Market { paused_at: 1_000, ..Default::default() };
        assert!(m.pause_cancels(999));
        assert!(m.pause_cancels(1_000));
        assert!(!m.pause_cancels(1_001));
        let paused = Market { is_paused: true, ..m.clone() };
        assert!(paused.pause_cancels(1_001));
        // Never paused
        assert!(!Market::default().pause_cancels(0));
        assert!(!Market::default().pause_cancels(1_000));
    }

    /// D57 (1): the OI cap counts what pending orders reserved, per side.
    #[test]
    fn oi_caps_count_pending_reservations() {
        let m = Market { max_open_interest: 100, long_open_interest: 60, pending_long_oi: 30, short_open_interest: 10, ..Default::default() };
        assert!(m.can_increase_long_oi(10));
        assert!(!m.can_increase_long_oi(11));
        // The short side's reservation is its own
        assert!(m.can_increase_short_oi(90) && !m.can_increase_short_oi(91));
        let s = Market { pending_short_oi: 90, ..m.clone() };
        assert!(s.can_increase_short_oi(0) && !s.can_increase_short_oi(1));
        // Overflow is refused
        let full = Market { max_open_interest: u64::MAX, long_open_interest: u64::MAX, pending_long_oi: 1, ..Default::default() };
        assert!(!full.can_increase_long_oi(0));
    }

    #[test]
    fn liq_max_age_reads_zero_as_the_default() {
        assert_eq!(Market::default().liq_max_age(), 15);
        assert_eq!(Market { liq_max_age_secs: 7, ..Default::default() }.liq_max_age(), 7);
    }

    /// A `Default`-built market has min_delay_secs 0: t* must still be
    /// `min_delay` past the pinned update, never the update itself.
    #[test]
    fn order_timing_reads_zero_as_the_default() {
        let m = Market::default();
        assert_eq!((m.min_delay(), m.publish_window()), (3, 30));
        assert_eq!(m.order_target_time(1_000, 990, 0), Some(1_003));
        assert_eq!(m.order_target_time(1_000, 1_002, 0), Some(1_005));
        assert_eq!(m.order_exec_deadline(1_003), Some(1_003 + 30 + crate::state::EXEC_GRACE_SECS));
        assert!(!m.clock_behind_feed(1_000, 1_003, 0) && m.clock_behind_feed(1_000, 1_004, 0));
        let set = Market { min_delay_secs: 1, publish_window_secs: 5, ..Default::default() };
        assert_eq!((set.min_delay(), set.publish_window()), (1, 5));
        assert_eq!(set.order_target_time(1_000, 990, 0), Some(1_001));
        assert_eq!(set.order_exec_deadline(1_001), Some(1_001 + 5 + 15));
        assert_eq!(set.order_exec_deadline(i64::MAX - 19), None);
    }

    /// ClockBehindFeed at `p_c - (t_c + lead) == min_delay` is accepted and
    /// one more is refused; the lead moves the line with t*'s clock term.
    #[test]
    fn clock_behind_feed_refuses_past_the_delay() {
        let m = Market { min_delay_secs: 3, ..Default::default() };
        assert!(!m.clock_behind_feed(1_000, 1_003, 0));
        assert!(m.clock_behind_feed(1_000, 1_004, 0));
        // Clock ahead of the feed, or a very stale feed
        assert!(!m.clock_behind_feed(1_000, 990, 0));
        assert!(!m.clock_behind_feed(1_000, 0, 0));
        // A lead of 4: the line is at p_c - t_c = 7
        assert!(!m.clock_behind_feed(1_000, 1_007, 4));
        assert!(m.clock_behind_feed(1_000, 1_008, 4));
        // No overflow at the extremes
        assert!(m.clock_behind_feed(i64::MIN, i64::MAX, 0));
        assert!(!m.clock_behind_feed(i64::MAX, i64::MIN, i64::MAX));
    }

    /// The order-time helpers are pyth_receiver's rule (shared with the
    /// keeper), whose copy of the grace must stay `EXEC_GRACE_SECS`.
    #[test]
    fn order_times_follow_the_shared_rule() {
        assert_eq!(pyth_receiver::EXEC_GRACE_SECS, crate::state::EXEC_GRACE_SECS);
        let markets = [
            Market::default(),
            Market { min_delay_secs: 1, publish_window_secs: 5, ..Default::default() },
            Market { min_delay_secs: 30, publish_window_secs: 40, ..Default::default() },
        ];
        for m in markets {
            let d = m.min_delay();
            for (t_c, p_c, lead) in [(1_000, 990, 0), (1_000, 1_002, 0), (1_000, 1_000 + d, 0), (1_000, 1_001 + d, 0), (1_000, 1_010, 4), (i64::MAX - 1, 0, 0)] {
                let rule = pyth_receiver::target_time(t_c, p_c, d, lead);
                if m.clock_behind_feed(t_c, p_c, lead) {
                    assert_eq!(rule, Err(pyth_receiver::TargetRejection::ClockBehindFeed));
                } else {
                    assert_eq!(rule.ok(), m.order_target_time(t_c, p_c, lead), "{} {} {}", t_c, p_c, lead);
                }
            }
            let t = m.order_target_time(1_000, 990, 0).unwrap();
            let deadline = m.order_exec_deadline(t).unwrap();
            assert_eq!(deadline, t + m.publish_window() + crate::state::EXEC_GRACE_SECS);
            // A PendingOrder carrying these times gives the window back
            let o = crate::state::PendingOrder { target_time: t, exec_deadline: deadline, ..Default::default() };
            assert_eq!(o.publish_deadline() - o.target_time, m.publish_window());
        }
    }

    /// No feed rotation can land while an order is live: a rotation due
    /// before the deadline, or already due, refuses the commit.
    #[test]
    fn oracle_for_order_refuses_a_rotation_due_before_the_deadline() {
        let pending = crate::errors::PerpsError::OracleChangePending.into();
        assert!(Market::default().oracle_for_order(1_000).is_ok());
        let m = Market { pending_oracle_at: 1_000, ..Default::default() };
        assert!(m.oracle_for_order(999).is_ok());
        assert!(m.oracle_for_order(1_000).is_ok());
        assert_eq!(m.oracle_for_order(1_001).unwrap_err(), pending);
        assert_eq!(m.oracle_for_order(i64::MAX).unwrap_err(), pending);
    }

    #[test]
    fn target_time_anchors_on_the_later_of_clock_and_feed() {
        let m = Market { min_delay_secs: 3, ..Default::default() };
        // Clock ahead of the feed, behind it, equal
        assert_eq!(m.order_target_time(1_000, 990, 0), Some(1_003));
        assert_eq!(m.order_target_time(1_000, 1_002, 0), Some(1_005));
        assert_eq!(m.order_target_time(1_000, 1_000, 0), Some(1_003));
        // A lead estimate moves the clock term only
        assert_eq!(m.order_target_time(1_000, 1_002, 4), Some(1_007));
        assert_eq!(m.order_target_time(1_000, 1_010, 4), Some(1_013));
        // Overflow
        assert_eq!(m.order_target_time(i64::MAX - 2, 0, 0), None);
        assert_eq!(m.order_target_time(0, i64::MAX, 0), None);
        assert_eq!(m.order_target_time(i64::MAX, 0, 1), None);
    }

    /// docs/lp-pool.md §1.1: `funding_carry_secs` is appended after
    /// `funding_rate`, at 283..287.
    #[test]
    fn funding_carry_secs_is_appended() {
        use anchor_lang::AccountSerialize;
        let m = Market { funding_rate: -2, funding_carry_secs: 0x0a0b_0c0d, settled_at: -3, ..Default::default() };
        let mut b = Vec::new();
        m.try_serialize(&mut b).unwrap();
        assert_eq!(&b[275..283], &(-2i64).to_le_bytes());
        assert_eq!(&b[283..287], &0x0a0b_0c0du32.to_le_bytes());
        // settled_at (docs/lp-pool.md §0 D35) follows at 287..295
        assert_eq!(&b[287..295], &(-3i64).to_le_bytes());
        // The D47 oracle fields and the D57 order fields follow
        // (oracle_fields_are_appended, order_fields_are_appended)
        assert_eq!(b.len(), 492);
    }

    #[test]
    fn funding_is_current_until_an_interval_of_open_time_passes() {
        // Wed 2026-11-11 12:00 ET; CME, hourly
        let m = Market {
            session_schedule: session::SCHEDULE_CME_GLOBEX,
            last_funding_time: WEDNESDAY_NOON_ET,
            funding_interval: 3_600,
            ..oil_market()
        };
        assert!(m.funding_current(WEDNESDAY_NOON_ET + 3_599));
        assert!(!m.funding_current(WEDNESDAY_NOON_ET + 3_600));
        // Carry counts
        let c = Market { funding_carry_secs: 600, ..m.clone() };
        assert!(c.funding_current(WEDNESDAY_NOON_ET + 2_999));
        assert!(!c.funding_current(WEDNESDAY_NOON_ET + 3_000));
        // Closed time does not count: last crank 30 min before the weekly
        // close is still current all weekend and until 30 min after the reopen
        let fri = Market { last_funding_time: FRIDAY_CLOSE - 1_800, ..m.clone() };
        let sunday_open = FRIDAY_CLOSE + 49 * 3_600;
        assert!(fri.funding_current(sunday_open + 1_799));
        assert!(!fri.funding_current(sunday_open + 1_800));
        // Settled markets are always current
        let s = Market { settlement_price: 1, ..m };
        assert!(s.funding_current(WEDNESDAY_NOON_ET + 10 * 86_400));
    }

    // Fri 2026-11-13: 22:00 UTC is the 17:00 ET weekly close.
    const FRIDAY_CLOSE: i64 = 1_794_607_200;
    const WEDNESDAY_NOON_ET: i64 = 1_794_416_400; // 2026-11-11 17:00 UTC

    fn oil_market_with_weekend_margins() -> Market {
        Market {
            session_schedule: session::SCHEDULE_CME_GLOBEX,
            pre_close_window_secs: 7_200,
            weekend_initial_margin_ratio: 2_000,
            weekend_maintenance_margin_ratio: 1_000,
            ..oil_market()
        }
    }

    #[test]
    fn weekend_margins_apply_only_before_weekly_close() {
        let m = oil_market_with_weekend_margins();
        assert_eq!(m.margin_ratios(WEDNESDAY_NOON_ET), (1_000, 500));
        assert_eq!(m.margin_ratios(FRIDAY_CLOSE - 7_201), (1_000, 500));
        assert_eq!(m.margin_ratios(FRIDAY_CLOSE - 7_200), (2_000, 1_000));
        assert_eq!(m.margin_ratios(FRIDAY_CLOSE - 1), (2_000, 1_000));
    }

    #[test]
    fn weekend_initial_margin_caps_leverage() {
        let m = oil_market_with_weekend_margins();
        assert_eq!(m.required_collateral(NOTIONAL, 10_000, WEDNESDAY_NOON_ET), Some(750_000_000));
        // 20% weekend initial margin: 10x rejected, 5x allowed
        assert_eq!(m.required_collateral(NOTIONAL, 10_000, FRIDAY_CLOSE - 60), None);
        assert_eq!(m.required_collateral(NOTIONAL, 5_000, FRIDAY_CLOSE - 60), Some(1_500_000_000));
    }

    #[test]
    fn weekend_margins_never_lower_requirements() {
        let m = Market { weekend_initial_margin_ratio: 100, weekend_maintenance_margin_ratio: 0, ..oil_market_with_weekend_margins() };
        assert_eq!(m.margin_ratios(FRIDAY_CLOSE - 60), (1_000, 500));
    }

    #[test]
    fn session_follows_schedule() {
        let m = oil_market_with_weekend_margins();
        assert!(m.is_in_session(FRIDAY_CLOSE - 1));
        assert!(!m.is_in_session(FRIDAY_CLOSE));
        assert!(oil_market().is_in_session(FRIDAY_CLOSE)); // always-open default
    }

    #[test]
    fn liquidation_reward_is_share_of_maintenance_margin_in_force() {
        // 1% of the 5% maintenance margin on $7,500 = $3.75
        assert_eq!(oil_market().liquidation_reward_target(NOTIONAL, 500), 3_750_000);
        // The weekend MMR (10%) doubles it
        assert_eq!(oil_market().liquidation_reward_target(NOTIONAL, 1_000), 7_500_000);
    }

    // The stage-2 split that replaced liquidation_payout / apply_insurance is
    // tested in instructions/liquidate.rs (§6.4).

    #[test]
    fn funding_per_contract_uses_the_period_price() {
        // 0.01% of $75 = $0.0075 per contract
        assert_eq!(funding_per_contract(100, 75_000_000), 7_500);
        assert_eq!(funding_per_contract(100, 150_000_000), 15_000);
        assert_eq!(funding_per_contract(-100, 75_000_000), -7_500);
    }

    #[test]
    fn split_equity_handles_both_signs() {
        assert_eq!(split_equity(250), (250, 0));
        assert_eq!(split_equity(0), (0, 0));
        assert_eq!(split_equity(-75), (0, 75));
        assert_eq!(split_equity(i64::MIN), (0, i64::MIN.unsigned_abs()));
    }
}

#[account]
#[derive(Default)]
pub struct Vault {
    pub market: Pubkey,
    pub collateral_mint: Pubkey,
    pub token_account: Pubkey,
    pub total_deposits: u64,
    pub bump: u8,
}

impl Vault {
    pub const LEN: usize = 8 + 32 + 32 + 32 + 8 + 1 + 32;
}
