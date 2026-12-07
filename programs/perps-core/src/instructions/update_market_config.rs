use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::session;
use crate::state::{
    Market, ProtocolConfig, EXEC_GRACE_SECS, MAX_KEEPER_FEE, MAX_LIQ_MAX_AGE_SECS, MAX_MIN_DELAY_SECS, MAX_OPEN_INTEREST,
    MAX_PUBLISH_WINDOW_SECS, MIN_KEEPER_FEE, MIN_LIQ_MAX_AGE_SECS, MIN_MIN_DELAY_SECS, MIN_PUBLISH_WINDOW_SECS,
};

/// Authority-controlled risk settings. See the field docs on `Market`.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarketConfigParams {
    pub is_paused: bool,
    pub session_schedule: u8,
    pub pre_close_window_secs: u32,
    pub weekend_initial_margin_ratio: u32,
    pub weekend_maintenance_margin_ratio: u32,
    pub max_confidence_bps: u32,
    pub min_oracle_price: u64,
    /// Per-side open-interest cap in contracts (D6). `0` keeps the current
    /// value, so `Default`-based callers are unchanged (red-team F19). It may be
    /// set below the current OI, and then only blocks increases.
    pub max_open_interest: u64,
    // Delayed orders (docs/lp-pool.md D57). For these four, `0` keeps the
    // current value, as for max_open_interest: initialize_market writes
    // their defaults, so none of them is ever 0 on a market.
    /// `MIN_MIN_DELAY_SECS..=MAX_MIN_DELAY_SECS` (1..=30).
    pub min_delay_secs: u32,
    /// `MIN_PUBLISH_WINDOW_SECS..=MAX_PUBLISH_WINDOW_SECS` (5..=40), and the
    /// window in force plus `EXEC_GRACE_SECS` must stay below
    /// `funding_interval`.
    pub publish_window_secs: u32,
    /// `MIN_KEEPER_FEE..=MAX_KEEPER_FEE` (1 base unit to 5 USDC): 0 keeps,
    /// so a fee of 0 cannot be set here. Each order snapshots it at commit.
    pub keeper_fee: u64,
    /// `MIN_LIQ_MAX_AGE_SECS..=MAX_LIQ_MAX_AGE_SECS` (1..=60).
    pub liq_max_age_secs: u32,
    /// Overwritten on every call, like the risk fields above.
    pub conf_adverse_fill: bool,
}

const MAX_PRE_CLOSE_WINDOW_SECS: u32 = 2 * 24 * 3_600;

impl MarketConfigParams {
    /// Check the params against the market's base margins and funding
    /// interval.
    pub fn validate(&self, market: &Market) -> bool {
        let weekend_initial = market.initial_margin_ratio.max(self.weekend_initial_margin_ratio);
        let weekend_maintenance = market.maintenance_margin_ratio.max(self.weekend_maintenance_margin_ratio);
        let keep_or = |v: u32, min: u32, max: u32| v == 0 || (min..=max).contains(&v);
        // The window in force after this call, as commit will read it: at
        // most one funding crank falls between an order's t* and its
        // execution (D57 (4))
        let window = if self.publish_window_secs != 0 { self.publish_window_secs as i64 } else { market.publish_window() };

        session::is_valid_schedule(self.session_schedule)
            && self.pre_close_window_secs <= MAX_PRE_CLOSE_WINDOW_SECS
            && self.weekend_initial_margin_ratio <= 10_000
            // Opening a position must still leave room above the liquidation line
            && weekend_maintenance < weekend_initial
            && self.max_confidence_bps <= 10_000
            && self.max_open_interest <= MAX_OPEN_INTEREST
            && keep_or(self.min_delay_secs, MIN_MIN_DELAY_SECS, MAX_MIN_DELAY_SECS)
            && keep_or(self.publish_window_secs, MIN_PUBLISH_WINDOW_SECS, MAX_PUBLISH_WINDOW_SECS)
            && (self.keeper_fee == 0 || (MIN_KEEPER_FEE..=MAX_KEEPER_FEE).contains(&self.keeper_fee))
            && keep_or(self.liq_max_age_secs, MIN_LIQ_MAX_AGE_SECS, MAX_LIQ_MAX_AGE_SECS)
            && window + EXEC_GRACE_SECS < market.funding_interval
    }
}

#[derive(Accounts)]
pub struct UpdateMarketConfig<'info> {
    pub authority: Signer<'info>,

    // Checked against the protocol admin (not the market's creator), so an
    // admin handover covers existing markets.
    #[account(
        seeds = [ProtocolConfig::SEED],
        bump = config.bump,
        constraint = config.admin == authority.key() @ PerpsError::Unauthorized
    )]
    pub config: Account<'info, ProtocolConfig>,

    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump,
    )]
    pub market: Account<'info, Market>,
}

pub fn handler(ctx: Context<UpdateMarketConfig>, params: MarketConfigParams) -> Result<()> {
    let market = &mut ctx.accounts.market;
    require!(!market.is_settled(), PerpsError::MarketSettled);
    require!(params.validate(market), PerpsError::InvalidMarketConfig);

    // Every false -> true change stamps paused_at; an unpause keeps it, so
    // orders committed before the pause stay cancelled (D57)
    if params.is_paused && !market.is_paused {
        market.paused_at = Clock::get()?.unix_timestamp;
    }
    market.is_paused = params.is_paused;
    market.session_schedule = params.session_schedule;
    market.pre_close_window_secs = params.pre_close_window_secs;
    market.weekend_initial_margin_ratio = params.weekend_initial_margin_ratio;
    market.weekend_maintenance_margin_ratio = params.weekend_maintenance_margin_ratio;
    market.max_confidence_bps = params.max_confidence_bps;
    market.min_oracle_price = params.min_oracle_price;
    if params.max_open_interest != 0 {
        market.max_open_interest = params.max_open_interest;
    }
    if params.min_delay_secs != 0 {
        market.min_delay_secs = params.min_delay_secs;
    }
    if params.publish_window_secs != 0 {
        market.publish_window_secs = params.publish_window_secs;
    }
    if params.keeper_fee != 0 {
        market.keeper_fee = params.keeper_fee;
    }
    if params.liq_max_age_secs != 0 {
        market.liq_max_age_secs = params.liq_max_age_secs;
    }
    market.conf_adverse_fill = params.conf_adverse_fill;

    msg!("Market config updated: {:?}", params);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instructions::MIN_FUNDING_INTERVAL;
    use crate::state::{DEFAULT_KEEPER_FEE, DEFAULT_LIQ_MAX_AGE_SECS, DEFAULT_MIN_DELAY_SECS, DEFAULT_PUBLISH_WINDOW_SECS};

    /// As initialize_market leaves it: hourly funding, the D57 defaults.
    fn market() -> Market {
        Market {
            initial_margin_ratio: 1_000,
            maintenance_margin_ratio: 500,
            funding_interval: 3_600,
            min_delay_secs: DEFAULT_MIN_DELAY_SECS,
            publish_window_secs: DEFAULT_PUBLISH_WINDOW_SECS,
            keeper_fee: DEFAULT_KEEPER_FEE,
            liq_max_age_secs: DEFAULT_LIQ_MAX_AGE_SECS,
            ..Default::default()
        }
    }

    fn oil_weekend() -> MarketConfigParams {
        MarketConfigParams {
            session_schedule: session::SCHEDULE_CME_GLOBEX,
            pre_close_window_secs: 7_200,
            weekend_initial_margin_ratio: 2_000,
            weekend_maintenance_margin_ratio: 1_000,
            ..Default::default()
        }
    }

    #[test]
    fn accepts_typical_weekend_config() {
        assert!(oil_weekend().validate(&market()));
        assert!(MarketConfigParams::default().validate(&market()));
    }

    #[test]
    fn max_open_interest_is_bounded() {
        let p = |x| MarketConfigParams { max_open_interest: x, ..oil_weekend() };
        assert!(p(0).validate(&market()));
        assert!(p(MAX_OPEN_INTEREST).validate(&market()));
        assert!(!p(MAX_OPEN_INTEREST + 1).validate(&market()));
    }

    #[test]
    fn rejects_unknown_schedule() {
        assert!(!MarketConfigParams { session_schedule: 7, ..oil_weekend() }.validate(&market()));
    }

    /// D46: the localnet test schedule only validates in a `localnet` build;
    /// the default build rejects it like an unknown schedule.
    #[test]
    fn test_schedule_needs_the_localnet_feature() {
        let p = MarketConfigParams { session_schedule: session::SCHEDULE_TEST_HOURLY, pre_close_window_secs: 300, ..oil_weekend() };
        assert_eq!(p.validate(&market()), cfg!(feature = "localnet"));
        assert!(MarketConfigParams { session_schedule: session::SCHEDULE_ALWAYS_OPEN, ..oil_weekend() }.validate(&market()));
    }

    #[test]
    fn rejects_weekend_maintenance_at_or_above_initial() {
        let p = MarketConfigParams { weekend_maintenance_margin_ratio: 2_000, ..oil_weekend() };
        assert!(!p.validate(&market()));
        // Only maintenance raised above the normal 10% initial margin
        let p = MarketConfigParams { weekend_initial_margin_ratio: 0, ..oil_weekend() };
        assert!(!p.validate(&market()));
    }

    #[test]
    fn rejects_out_of_range_values() {
        assert!(!MarketConfigParams { pre_close_window_secs: 3 * 86_400, ..oil_weekend() }.validate(&market()));
        assert!(!MarketConfigParams { max_confidence_bps: 10_001, ..oil_weekend() }.validate(&market()));
        assert!(!MarketConfigParams { weekend_initial_margin_ratio: 10_001, ..oil_weekend() }.validate(&market()));
    }

    /// D57: 0 keeps the current value; otherwise min and max are accepted
    /// and one beyond either is refused.
    #[test]
    fn order_params_are_bounded() {
        let m = market();
        let ok = |p: MarketConfigParams| p.validate(&m);
        let delay = |x| MarketConfigParams { min_delay_secs: x, ..oil_weekend() };
        assert!(ok(delay(0)) && ok(delay(1)) && ok(delay(30)));
        assert!(!ok(delay(31)));
        let window = |x| MarketConfigParams { publish_window_secs: x, ..oil_weekend() };
        assert!(ok(window(0)) && ok(window(5)) && ok(window(40)));
        assert!(!ok(window(4)) && !ok(window(41)));
        let fee = |x| MarketConfigParams { keeper_fee: x, ..oil_weekend() };
        assert!(ok(fee(0)) && ok(fee(MIN_KEEPER_FEE)) && ok(fee(MAX_KEEPER_FEE)));
        assert!(!ok(fee(MAX_KEEPER_FEE + 1)));
        assert_eq!(MIN_KEEPER_FEE, 1);
        let age = |x| MarketConfigParams { liq_max_age_secs: x, ..oil_weekend() };
        assert!(ok(age(0)) && ok(age(1)) && ok(age(60)));
        assert!(!ok(age(61)));
        assert!(ok(MarketConfigParams { conf_adverse_fill: true, ..oil_weekend() }));
    }

    /// D57 (4): the window in force plus EXEC_GRACE_SECS must stay below
    /// funding_interval, whether the call sets the window or keeps it.
    #[test]
    fn publish_window_fits_the_funding_interval() {
        let at = |funding_interval, publish_window_secs| Market { funding_interval, publish_window_secs, ..market() };
        let keep = MarketConfigParams::default();
        let set = |x| MarketConfigParams { publish_window_secs: x, ..Default::default() };
        // The shortest interval initialize_market accepts fits every window
        assert!(set(MAX_PUBLISH_WINDOW_SECS).validate(&at(MIN_FUNDING_INTERVAL, 30)));
        // window + 15 == funding_interval is refused; one less is accepted
        assert!(!set(30).validate(&at(45, 5)));
        assert!(set(29).validate(&at(45, 5)));
        assert!(!keep.validate(&at(45, 30)));
        assert!(keep.validate(&at(46, 30)));
        // Setting a smaller window repairs a market whose window no longer fits
        assert!(set(5).validate(&at(45, 30)));
        // A window of 0 (a `Default`-built market) is checked as the default 30
        assert!(!keep.validate(&at(45, 0)));
        assert!(keep.validate(&at(46, 0)));
    }
}
