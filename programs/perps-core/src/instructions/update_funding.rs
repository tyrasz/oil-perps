use anchor_lang::prelude::*;
use crate::oracle::read_price;
use crate::state::{funding_per_contract, Market};
use crate::errors::PerpsError;
use crate::events::FundingUpdated;
use crate::pool_math;
use crate::session;

#[derive(Accounts)]
pub struct UpdateFunding<'info> {
    #[account(mut)]
    pub keeper: Signer<'info>,

    #[account(
        mut,
        seeds = [b"market", market.collateral_mint.as_ref(), market.commodity_seed()],
        bump = market.bump
    )]
    pub market: Box<Account<'info, Market>>,

    /// CHECK: Pyth price feed
    #[account(constraint = pyth_price_feed.key() == market.pyth_price_feed)]
    pub pyth_price_feed: UncheckedAccount<'info>,
}

/// §8 steps 3–8 at `oracle_price`: charge every open funding period missed
/// since the last crank (up to `MAX_FUNDING_CATCHUP_PERIODS`) at the rate the
/// current OI imbalance gives. `None`, and nothing changes, when no period is
/// due. `update_funding` cranks with it, and so does every instruction that
/// sets or settles a position's funding basis (open, venue fill, close,
/// liquidation, ADL; D40), so a stale `cumulative_funding` can never be
/// captured by an open or escaped by a close.
#[inline(never)]
pub fn apply_funding(market: &mut Market, oracle_price: u64, now: i64) -> Option<FundingUpdated> {
    // 3–5. Open seconds since the last crank plus the carry
    let open = session::open_seconds_between(market.session_schedule, market.last_funding_time, now);
    let total = open.saturating_add(market.funding_carry_secs as i64);
    let c = pool_math::funding_catchup(total, market.funding_interval)?;

    // 6. Calculate funding rate based on OI imbalance
    // Positive = longs pay shorts, Negative = shorts pay longs
    let long_oi = market.long_open_interest as i128;
    let short_oi = market.short_open_interest as i128;
    let total_oi = long_oi + short_oi;

    let funding_rate = if total_oi > 0 {
        // Funding rate = (long_oi - short_oi) / total_oi * base_rate
        // Using 0.01% per hour as base rate = 100 (6 decimals)
        let imbalance = ((long_oi - short_oi) * 1_000_000) / total_oi;
        let base_rate: i128 = 100; // 0.01% in 6 decimals
        ((imbalance * base_rate) / 1_000_000) as i64
    } else {
        0
    };
    let step = funding_per_contract(funding_rate, oracle_price);

    // 7–8. Update market
    market.funding_rate = funding_rate;
    market.cumulative_funding = pool_math::funding_accumulate(market.cumulative_funding, c.n, step);
    market.last_funding_time = now;
    market.funding_carry_secs = c.carry;
    Some(FundingUpdated {
        periods: c.n,
        periods_dropped: c.dropped,
        rate: funding_rate,
        step,
        cumulative_funding: market.cumulative_funding,
        carry_secs: c.carry,
    })
}

/// §8 step 9: the indexer's "Funding updated:" line (D9) and the event.
#[inline(never)]
pub fn log_funding(market: &Market, oracle_price: u64, ev: FundingUpdated) {
    msg!(
        "Funding updated: rate={}, long_oi={}, short_oi={}, price={}",
        ev.rate,
        market.long_open_interest,
        market.short_open_interest,
        oracle_price
    );
    emit_event!(ev);
}

/// Crank funding inline if a period is due (D40). Unsettled markets only;
/// the caller has read `oracle_price` in session.
///
/// Forward only: cranking to a time at or before `last_funding_time`
/// charges nothing and writes nothing (no open seconds have passed, and
/// the carry is always below one interval). An order's execution cranks to
/// its target time t* (docs/lp-pool.md D57), not to the clock, so when it
/// runs within the window does not decide whether a period due after t* is
/// charged to it; once anything has cranked past t* the order takes the
/// index as it stands, a residual of at most one period
/// (`publish_window_secs + EXEC_GRACE_SECS < funding_interval`). Cranking
/// to t* and then to the clock charges the same periods and leaves the same
/// carry as one crank to the clock, unless a crank reaches
/// `MAX_FUNDING_CATCHUP_PERIODS`. The index itself is path-dependent: each
/// crank charges its periods at its own price and OI imbalance, so the
/// periods after t* are charged at the next crank's price and at the
/// imbalance after the order's fill.
#[inline(never)]
pub fn crank_funding(market: &mut Market, oracle_price: u64, now: i64) {
    if market.is_settled() {
        return;
    }
    if let Some(ev) = apply_funding(market, oracle_price, now) {
        log_funding(market, oracle_price, ev);
    }
}

pub fn handler(ctx: Context<UpdateFunding>) -> Result<()> {
    let market = &mut ctx.accounts.market;
    let current_time = Clock::get()?.unix_timestamp;

    // 1–2. docs/lp-pool.md §8
    require!(!market.is_settled(), PerpsError::MarketSettled);
    require!(market.is_in_session(current_time), PerpsError::MarketClosed);
    let oracle_price = read_price(&ctx.accounts.pyth_price_feed, market, current_time)?;

    // 3–8. Missed periods are charged at once
    let ev = apply_funding(market, oracle_price, current_time).ok_or(PerpsError::FundingNotDue)?;

    // 9.
    log_funding(market, oracle_price, ev);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600;
    /// Wed 2026-11-11 12:00 ET, in session.
    const WEDNESDAY: i64 = 1_794_416_400;
    /// Fri 2026-11-13 17:00 ET, the weekly close.
    const FRIDAY_CLOSE: i64 = 1_794_607_200;

    fn market(schedule: u8, last: i64) -> Market {
        Market {
            session_schedule: schedule,
            funding_interval: HOUR,
            last_funding_time: last,
            long_open_interest: 300 * 1_000_000,
            short_open_interest: 100 * 1_000_000,
            cumulative_funding: 1_234,
            ..Default::default()
        }
    }

    fn bytes(m: &Market) -> Vec<u8> {
        let mut out = Vec::new();
        anchor_lang::AccountSerialize::try_serialize(m, &mut out).unwrap();
        out
    }

    /// The seconds accrued and not yet charged at `t`: the carry plus the
    /// open seconds since the last crank.
    fn accrued(m: &Market, t: i64) -> i64 {
        m.funding_carry_secs as i64 + session::open_seconds_between(m.session_schedule, m.last_funding_time, t)
    }

    /// An order's execution cranks to t*, which can be before the last
    /// crank: that charges nothing and writes nothing, on either schedule
    /// and whatever the carry.
    #[test]
    fn crank_to_past_time_is_noop() {
        for schedule in [session::SCHEDULE_ALWAYS_OPEN, session::SCHEDULE_CME_GLOBEX] {
            for carry in [0, 1, (HOUR - 1) as u32] {
                let mut m = market(schedule, WEDNESDAY);
                m.funding_carry_secs = carry;
                let before = bytes(&m);
                for t in [WEDNESDAY - 10 * HOUR, WEDNESDAY - 1, WEDNESDAY] {
                    assert!(apply_funding(&mut m, 75_000_000, t).is_none());
                    crank_funding(&mut m, 75_000_000, t);
                    assert_eq!(bytes(&m), before, "schedule {} carry {} t {}", schedule, carry, t);
                }
                // Still forward: a full interval later a period is charged
                assert!(apply_funding(&mut m, 75_000_000, WEDNESDAY + HOUR - carry as i64).is_some());
            }
        }
    }

    /// At one price and one OI imbalance, cranking to t* and then to the
    /// clock leaves the index where one crank to the clock does, with the
    /// same seconds still accrued, so every later crank agrees too. At the
    /// catch-up cap one crank drops the seconds a two-step crank still
    /// holds. A fill between the cranks changes the index, not the periods
    /// or the carry.
    #[test]
    fn crank_to_tstar_then_now_equals_crank_to_now() {
        let price = 75_000_000;
        // (schedule, last crank, t*, now)
        let cases = [
            // 24/7, part of a period between t* and now
            (session::SCHEDULE_ALWAYS_OPEN, WEDNESDAY, WEDNESDAY + HOUR + 1_800, WEDNESDAY + 2 * HOUR + 600),
            // t* before the daily break (17:00 ET), now after the reopen
            (session::SCHEDULE_CME_GLOBEX, WEDNESDAY, WEDNESDAY + 5 * HOUR - 10, WEDNESDAY + 6 * HOUR + 20),
            // t* in session, now after the weekly close
            (session::SCHEDULE_CME_GLOBEX, FRIDAY_CLOSE - 3 * HOUR - 900, FRIDAY_CLOSE - 7, FRIDAY_CLOSE + 2 * HOUR),
            // t* before any period is due
            (session::SCHEDULE_ALWAYS_OPEN, WEDNESDAY, WEDNESDAY + 600, WEDNESDAY + 3 * HOUR + 5),
            // t* == now
            (session::SCHEDULE_ALWAYS_OPEN, WEDNESDAY, WEDNESDAY + 4 * HOUR, WEDNESDAY + 4 * HOUR),
        ];
        for (i, &(schedule, last, t_star, now)) in cases.iter().enumerate() {
            let mut two = market(schedule, last);
            two.funding_carry_secs = 120;
            let mut one = two.clone();
            let n1 = apply_funding(&mut two, price, t_star).map_or(0, |e| e.periods);
            let n2 = apply_funding(&mut two, price, now).map_or(0, |e| e.periods);
            let n = apply_funding(&mut one, price, now).map_or(0, |e| e.periods);
            assert!(n > 0, "case {}: a period is due by now", i);
            assert_eq!(n1 + n2, n, "case {}", i);
            assert_eq!((two.cumulative_funding, two.funding_rate), (one.cumulative_funding, one.funding_rate), "case {}", i);
            assert_eq!(accrued(&two, now), accrued(&one, now), "case {}", i);
            // ... and every later crank agrees
            // (60 h on: in session again after case 3's weekend)
            let later = now + 60 * HOUR + 13;
            let (a, b) = (apply_funding(&mut two, price, later), apply_funding(&mut one, price, later));
            assert_eq!(a.map(|e| e.periods), b.map(|e| e.periods), "case {}", i);
            assert_eq!((two.cumulative_funding, two.funding_carry_secs), (one.cumulative_funding, one.funding_carry_secs), "case {}", i);
            assert_eq!(two.last_funding_time, one.last_funding_time, "case {}", i);
        }

        // At the cap: 200 periods late, t* charges 168 and drops the rest
        // with the carry; one crank to now (30 min later) does the same and
        // also drops those 30 min, which the two-step crank keeps accruing
        let last = WEDNESDAY - 200 * HOUR;
        let (t_star, now) = (WEDNESDAY, WEDNESDAY + 1_800);
        let mut two = market(session::SCHEDULE_ALWAYS_OPEN, last);
        let mut one = two.clone();
        let first = apply_funding(&mut two, price, t_star).unwrap();
        assert_eq!((first.periods, first.periods_dropped), (pool_math::MAX_FUNDING_CATCHUP_PERIODS, 32));
        assert!(apply_funding(&mut two, price, now).is_none());
        let single = apply_funding(&mut one, price, now).unwrap();
        assert_eq!(single.periods, pool_math::MAX_FUNDING_CATCHUP_PERIODS);
        assert_eq!(two.cumulative_funding, one.cumulative_funding);
        assert_eq!(two.funding_carry_secs, one.funding_carry_secs);
        assert_eq!((accrued(&one, now), accrued(&two, now)), (0, 1_800));
        // Longs pay: the rate follows the 3:1 imbalance on both paths
        assert_eq!(two.funding_rate, 50);

        // An order's fill between the cranks (here one that evens the book):
        // the two-step path charges the period after t* at the imbalance the
        // fill leaves, the one crank at the imbalance before it
        let (schedule, last, t_star, now) = cases[0];
        let mut two = market(schedule, last);
        two.funding_carry_secs = 120;
        let mut one = two.clone();
        let n1 = apply_funding(&mut two, price, t_star).unwrap().periods;
        two.short_open_interest = two.long_open_interest;
        let n2 = apply_funding(&mut two, price, now).unwrap().periods;
        let n = apply_funding(&mut one, price, now).unwrap().periods;
        one.short_open_interest = one.long_open_interest;
        assert_eq!((n1, n2, n), (1, 1, 2));
        assert_eq!((two.funding_carry_secs, two.last_funding_time), (one.funding_carry_secs, one.last_funding_time));
        assert_eq!((two.funding_rate, one.funding_rate), (0, 50));
        let step = funding_per_contract(50, price);
        assert_ne!(step, 0);
        assert_eq!(two.cumulative_funding, 1_234 + step);
        assert_eq!(one.cumulative_funding, 1_234 + 2 * step);
    }
}

