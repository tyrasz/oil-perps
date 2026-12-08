//! Differential tests: the model against perps-core's own instruction bodies
//! (`close_plan` + `close_apply`, `liquidate_position`, `adl_plan` +
//! `adl_apply`, `settle_pnl`, `write_off_stale`, `house_open_check` +
//! `house_open_apply`), on thousands of
//! random pool states, natively. The scenario runs check the model against
//! the SBF binaries, but a two-day run rarely reaches the rarer paths (pending
//! bad debt, both haircuts, mode-0 ADL slices, stage-1 fallbacks, the LP
//! window cap, the write-off); here every one of them is hit, and the result
//! (error, or every account field) must be identical.

use crate::model::{self, St};
use crate::predict::Rej;
use perps_core::state::{ExecutionSource, LpPool, Market, PoolParams, Position, PositionStatus, Side, UserAccount};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use solana_sdk::pubkey::Pubkey;

const C6: u64 = 1_000_000;

fn market() -> Market {
    Market {
        max_leverage: 20_000, maintenance_margin_ratio: 500, initial_margin_ratio: 1_000, taker_fee: 5, liquidation_fee: 100,
        max_open_interest: 1_000_000 * C6, funding_interval: 3_600, ..Default::default()
    }
}

/// A random but consistent book: positions in the aggregates and OI, cash,
/// insurance, pending debt on either side, a loss window part used.
fn book(rng: &mut StdRng) -> (St, Vec<Position>) {
    let mut m = market();
    m.cumulative_funding = rng.gen_range(-50_000..50_000);
    m.insurance_fund = if rng.gen_bool(0.3) { 0 } else { rng.gen_range(0..300_000) * C6 };
    let mut params = PoolParams::production();
    if rng.gen_bool(0.3) {
        params = PoolParams::neutral();
    }
    if rng.gen_bool(0.3) {
        params.skew_scale = 0;
    }
    params.lp_loss_cap_window_bps = [0, 1, 500, 10_000][rng.gen_range(0..4)];
    params.insurance_claim_cap_per_window = [0, 100 * C6][rng.gen_range(0..2)];
    params.liq_min_remaining_notional = [0, 100 * C6][rng.gen_range(0..2)];
    params.k_net_bps = [10_000, 100_000, 1_000][rng.gen_range(0..3)];
    let cash = if rng.gen_bool(0.2) { rng.gen_range(0..5_000) * C6 } else { rng.gen_range(0..2_000_000) * C6 };
    let mut pool = LpPool { cash, lp_shares: 1_000_000 * C6, params, ..Default::default() };
    pool.pending_withdraw_shares = if rng.gen_bool(0.2) { rng.gen_range(0..500_000) * C6 } else { 0 };
    pool.nps_peak = if rng.gen_bool(0.5) { rng.gen_range(900_000..1_100_000) } else { 0 };
    pool.nps_peak_at = 1;
    if rng.gen_bool(0.5) {
        pool.pending_bad_debt_long = rng.gen_range(1..2_000) * C6 / [1, 1000][rng.gen_range(0..2)];
        pool.pending_since_long = rng.gen_range(0..90_000);
    }
    if rng.gen_bool(0.5) {
        pool.pending_bad_debt_short = rng.gen_range(1..2_000) * C6 / [1, 1000][rng.gen_range(0..2)];
        pool.pending_since_short = rng.gen_range(0..90_000);
    }
    if rng.gen_bool(0.5) {
        pool.loss_window_start = 50_000;
        pool.loss_window_nav = rng.gen_range(0..1_000_000) * C6;
        pool.lp_absorbed_window = rng.gen_range(0..10_000) * C6;
        pool.ins_paid_window = rng.gen_range(0..200) * C6;
    }
    let mut positions = Vec::new();
    for _ in 0..rng.gen_range(1..8) {
        let side = if rng.gen_bool(0.5) { Side::Long } else { Side::Short };
        let size = rng.gen_range(1..5_000) * C6 / [1, 7, 1000][rng.gen_range(0..3)] + rng.gen_range(0..1_000);
        let entry = rng.gen_range(60_000_000..90_000_000);
        let collateral = (size as u128 * entry as u128 / C6 as u128) as u64 / rng.gen_range(2..25) + 1;
        let last = m.cumulative_funding - rng.gen_range(-20_000..20_000);
        let src = if rng.gen_bool(0.5) { ExecutionSource::OrderBook } else { ExecutionSource::Venue };
        let opened = if rng.gen_bool(0.8) { entry } else { rng.gen_range(60_000_000..90_000_000) };
        let p = Position {
            side, size, entry_price: entry, collateral, leverage: 5_000, last_funding_payment: last, status: PositionStatus::Open,
            execution_source: src, opened_price: opened, owner: Pubkey::new_unique(), realized_pnl: rng.gen_range(-1_000..1_000), ..Default::default()
        };
        model::pool_add(&mut pool, side, size, entry, last).unwrap();
        pool.position_collateral += collateral;
        match side {
            Side::Long => m.long_open_interest += size,
            Side::Short => m.short_open_interest += size,
        }
        positions.push(p);
    }
    pool.free_collateral = 10_000_000 * C6;
    (St { m, pool }, positions)
}

fn user_for(p: &Position, rng: &mut StdRng) -> UserAccount {
    let house = if p.execution_source == ExecutionSource::OrderBook { model::opened_notional(p, p.size) } else { 0 };
    UserAccount { owner: p.owner, collateral_balance: rng.gen_range(0..10_000) * C6, house_entry_notional: house + rng.gen_range(0..1_000) * C6, ..Default::default() }
}

/// The engine's error name, as the chain decoder would report it.
fn name(e: &anchor_lang::error::Error) -> String {
    match e {
        anchor_lang::error::Error::AnchorError(a) => a.error_name.clone(),
        other => format!("{:?}", other),
    }
}

/// Compare an engine result with the model's, and the accounts they left.
fn same<T, U>(what: &str, i: usize, engine: &Result<T, anchor_lang::error::Error>, model: &Result<U, Rej>, e: (&St, &Position, &UserAccount), m: (&St, &Position, &UserAccount)) {
    match (engine, model) {
        (Err(a), Err(b)) => assert_eq!(name(a), b.1, "{} #{}: errors differ", what, i),
        (Ok(_), Ok(_)) => {
            let mut d = model::diff_market(&e.0.m, &m.0.m);
            d.extend(model::diff_pool(&e.0.pool, &m.0.pool));
            d.extend(model::diff_position(e.1, m.1));
            d.extend(model::diff_user(e.2, m.2));
            assert!(d.is_empty(), "{} #{}: accounts differ: {}", what, i, d.join("; "));
        }
        (Err(a), Ok(_)) => panic!("{} #{}: engine fails {}, model lands", what, i, name(a)),
        (Ok(_), Err(b)) => panic!("{} #{}: model predicts {}, engine lands", what, i, b.1),
    }
}

const N: usize = 3_000;

/// Bytes of the market, the pool and a position, to show a refusal wrote
/// nothing.
fn snapshot(st: &St, p: &Position) -> Vec<u8> {
    let mut out = Vec::new();
    anchor_lang::AccountSerialize::try_serialize(&st.m, &mut out).unwrap();
    anchor_lang::AccountSerialize::try_serialize(&st.pool, &mut out).unwrap();
    anchor_lang::AccountSerialize::try_serialize(p, &mut out).unwrap();
    out
}

/// Value still vesting on some books, so the rule time (which values the
/// pool) and the clock (which stamps it) give different results.
fn vesting(st: &mut St, rng: &mut StdRng, now: i64) {
    if rng.gen_bool(0.5) {
        st.pool.vest_amount = rng.gen_range(1..200_000) * C6;
        st.pool.vest_start = now - rng.gen_range(0..3_600);
        st.pool.vest_end = now + rng.gen_range(1..7_200);
    }
}

/// The amounts a close hands back, which the accounts alone do not show:
/// close_position transfers `payout` and close_settled_position credits it,
/// so a wrong payout with every account byte-identical must still fail.
/// With no referral the fee charged is the base fee and nothing is paid
/// out of it.
fn same_close_amounts(what: &str, i: usize, engine: &Result<perps_core::instructions::CloseOutcome, anchor_lang::error::Error>, model: &Result<model::CloseOut, Rej>) {
    let (Ok(e), Ok(o)) = (engine, model) else { return };
    assert_eq!(
        (e.pnl as i128, e.funding as i128, e.p_eff as i128, e.solvency_hc, e.bad_debt_hc, e.fee, e.payout, e.deficit),
        (o.pnl, o.funding_paid, o.p_eff, o.solvency_hc, o.bad_debt_hc, o.fee, o.payout, o.deficit.map_or(0, |d| d.d)),
        "{} #{}: (pnl, funding, p_eff, solvency_hc, bad_debt_hc, fee, payout, deficit) differ",
        what,
        i
    );
    assert_eq!(e.referral_paid, 0, "{} #{}", what, i);
    assert!(e.fee <= e.fee_charged, "{} #{}", what, i);
}

#[test]
fn closes_match_the_engine() {
    let mut rng = StdRng::seed_from_u64(1);
    let mut outcomes = std::collections::BTreeMap::<String, u32>::new();
    for i in 0..N {
        let (mut st, ps) = book(&mut rng);
        let p = ps[rng.gen_range(0..ps.len())].clone();
        let u = user_for(&p, &mut rng);
        let mark = (p.entry_price as i64 + rng.gen_range(-15_000_000..15_000_000)) as u64;
        let exec = mark + rng.gen_range(0..100_000);
        let now = 100_000;
        // An order's t*, up to the longest an order lives before the clock
        let rule_time = now - rng.gen_range(0..=perps_core::state::MAX_ORDER_LIFETIME_SECS);
        vesting(&mut st, &mut rng, now);
        // Some books settled a few minutes ago, so winners can sit in the
        // profit-close quiet time at the rule time but not at the clock
        if rng.gen_bool(0.2) {
            st.m.settlement_price = mark;
            st.m.settled_at = now - rng.gen_range(0..400);
            st.pool.params.profit_close_quiet_secs = 300;
        }
        let (mut es, mut ep, mut eu) = (st.clone(), p.clone(), u.clone());
        let before = snapshot(&es, &ep);
        let er = perps_core::instructions::close_plan(&es.m, &es.pool, &ep, mark, exec, rule_time, None).and_then(|plan| match plan {
            Ok(plan) => perps_core::instructions::close_apply(&mut es.m, &mut es.pool, &mut ep, &mut eu, Pubkey::default(), &plan, now),
            Err(miss) => {
                assert_eq!(snapshot(&es, &ep), before, "close #{}: the plan wrote state on {:?}", i, miss);
                Err(miss.to_error().into())
            }
        });
        let (mut ms, mut mp, mut mu) = (st.clone(), p.clone(), u.clone());
        let mr = model::settle_close(&mut ms, &mut mp, &mut mu, mark, exec, rule_time, now);
        same("settle_close", i, &er, &mr, (&es, &ep, &eu), (&ms, &mp, &mu));
        same_close_amounts("settle_close", i, &er, &mr);
        // The wrapper the immediate closes use is the same plan and apply
        let (mut ws, mut wp, mut wu) = (st.clone(), p.clone(), u.clone());
        let wr = perps_core::instructions::settle_close(&mut ws.m, &mut ws.pool, &mut wp, &mut wu, Pubkey::default(), mark, exec, rule_time, now, None);
        same("settle_close wrapper", i, &wr, &mr, (&ws, &wp, &wu), (&ms, &mp, &mu));
        same_close_amounts("settle_close wrapper", i, &wr, &mr);
        let k = match &mr {
            Err(r) => r.1.to_string(),
            Ok(o) => format!("{}{}{}", if o.deficit.is_some() { "deficit" } else { "ok" }, if o.bad_debt_hc > 0 { "+bdhc" } else { "" }, if o.solvency_hc > 0 { "+shc" } else { "" }),
        };
        *outcomes.entry(k).or_default() += 1;
    }
    for k in ["ok", "deficit", "PoolCashInsufficient", "PoolExposureLimit", "ProfitCloseQuiet"] {
        assert!(outcomes.contains_key(k), "closes never reached {}: {:?}", k, outcomes);
    }
    assert!(outcomes.keys().any(|k| k.contains("bdhc")) && outcomes.keys().any(|k| k.contains("shc")), "{:?}", outcomes);
}

#[test]
fn liquidations_match_the_engine() {
    let mut rng = StdRng::seed_from_u64(2);
    let mut outcomes = std::collections::BTreeMap::<String, u32>::new();
    for i in 0..N {
        let (st, ps) = book(&mut rng);
        let p = ps[rng.gen_range(0..ps.len())].clone();
        let u = user_for(&p, &mut rng);
        // Around the maintenance line: mostly liquidatable, some bankrupt
        let move_bps = rng.gen_range(500..2_500) as i64;
        let dir = if p.side == Side::Long { -1 } else { 1 };
        let mark = (p.entry_price as i64 + dir * p.entry_price as i64 * move_bps / 10_000) as u64;
        let now = 100_000;
        let (mut es, mut ep, mut eu) = (st.clone(), p.clone(), u.clone());
        let er = perps_core::instructions::liquidate_position(&mut es.m, &mut es.pool, &mut ep, &mut eu, Pubkey::default(), mark, now);
        let (mut ms, mut mp, mut mu) = (st.clone(), p.clone(), u.clone());
        let mr = model::liquidate_core(&mut ms, &mut mp, &mut mu, mark, now);
        same("liquidate", i, &er, &mr, (&es, &ep, &eu), (&ms, &mp, &mu));
        if let (Ok(e), Ok(o)) = (&er, &mr) {
            assert_eq!((e.keeper_reward, e.owner_leftover, e.penalty, e.size_closed), (o.keeper_reward, o.owner_leftover, o.penalty, o.size_closed), "liquidate #{}", i);
        }
        let k = match &mr {
            Err(r) => r.1.to_string(),
            Ok(o) => format!("stage{}{}{}", o.stage, if o.size_remaining > 0 { "partial" } else { "" }, if o.deficit.map_or(false, |d| d.pending > 0) { "+pending" } else { "" }),
        };
        *outcomes.entry(k).or_default() += 1;
    }
    for k in ["stage1", "stage1partial", "stage2", "stage2+pending", "NotLiquidatable"] {
        assert!(outcomes.contains_key(k), "liquidations never reached {}: {:?}", k, outcomes);
    }
}

#[test]
fn adl_matches_the_engine() {
    let mut rng = StdRng::seed_from_u64(3);
    let mut outcomes = std::collections::BTreeMap::<String, u32>::new();
    for i in 0..N {
        let (mut st, ps) = book(&mut rng);
        if rng.gen_bool(0.3) {
            st.pool.params.hard_net_bps = 0;
            st.pool.params.weekend_cap_window_secs = 0;
        }
        let p = ps[rng.gen_range(0..ps.len())].clone();
        let u = user_for(&p, &mut rng);
        let dir = if p.side == Side::Long { 1 } else { -1 };
        let mark = (p.entry_price as i64 + dir * rng.gen_range(-200_000..8_000_000)) as u64;
        let now = rng.gen_range(90_000..200_000);
        let mode = if rng.gen_bool(0.7) { 0 } else { 1 };
        let size = if rng.gen_bool(0.5) { 0 } else { rng.gen_range(1..=p.size) };
        let (mut es, mut ep, mut eu) = (st.clone(), p.clone(), u.clone());
        let er = (|| {
            let v = perps_core::state::pool_view(&es.pool, &es.m, mark, now, es.pool.params.redeem_loss_haircut_bps)?;
            perps_core::state::touch_peak(&mut es.pool, &v, now);
            let plan = perps_core::instructions::adl_plan(&es.m, &es.pool, &v, &ep, mode, size, mark, now)?;
            let o = perps_core::instructions::adl_apply(&mut es.m, &mut es.pool, &v, &mut ep, &mut eu, &plan, now)?;
            let after = perps_core::state::pool_view(&es.pool, &es.m, mark, now, es.pool.params.redeem_loss_haircut_bps)?;
            if mode == 1 && !perps_core::instructions::exposure_stop_ok(v.net, &after, plan.target) {
                return Err(perps_core::errors::PerpsError::AdlOvershoot.into());
            }
            Ok((plan, o))
        })();
        let (mut ms, mut mp, mut mu) = (st.clone(), p.clone(), u.clone());
        let mr = model::adl_core(&mut ms, &mut mp, &mut mu, mode, size, mark, now);
        same("adl", i, &er, &mr, (&es, &ep, &eu), (&ms, &mp, &mu));
        if let (Ok((plan, o)), Ok(m)) = (&er, &mr) {
            assert_eq!((plan.x, plan.score, plan.floor, plan.triggers, o.paid, o.fee, o.credit), (m.x, m.score, m.floor, m.triggers, m.paid, m.fee, m.credit), "adl #{}", i);
        }
        let k = match &mr {
            Err(r) => r.1.to_string(),
            Ok(o) => format!("mode{}{}", o.mode, if o.x < p.size { "partial" } else { "" }),
        };
        *outcomes.entry(k).or_default() += 1;
    }
    for k in ["mode0", "mode0partial", "mode1", "AdlScoreBelowFloor", "AdlWrongSide", "AdlNotRequired", "AdlCandidateNotProfitable"] {
        assert!(outcomes.contains_key(k), "ADL never reached {}: {:?}", k, outcomes);
    }
}

#[test]
fn settle_pnl_and_write_off_match_the_engine() {
    let mut rng = StdRng::seed_from_u64(4);
    for i in 0..N {
        let (st, ps) = book(&mut rng);
        let p = ps[rng.gen_range(0..ps.len())].clone();
        let mark = (p.entry_price as i64 + rng.gen_range(-10_000_000..10_000_000)) as u64;
        let now = rng.gen_range(90_000..200_000);
        let (mut es, mut ep) = (st.clone(), p.clone());
        let er = perps_core::instructions::settle_pnl(&es.m.clone(), &mut es.pool, &mut ep, mark, now);
        let (mut ms, mut mp) = (st.clone(), p.clone());
        let mr = match model::settle_pnl(&mut ms, &mut mp, &crate::predict::OracleView { price: mark, conf: 0, published_at: now }, now) {
            Err(r) if r.1 == "MarketClosed" => continue,
            r => r,
        };
        let u = UserAccount::default();
        same("settle_pnl", i, &er, &mr, (&es, &ep, &u), (&ms, &mp, &u));
        let (mut es, mut ms) = (st.clone(), st.clone());
        let w = perps_core::instructions::write_off_stale(&es.m.clone(), &mut es.pool, now);
        let mw = model::write_off(&mut ms, now).unwrap_or(0);
        assert_eq!(w, mw, "write-off #{}", i);
        assert!(model::diff_pool(&es.pool, &ms.pool).is_empty(), "write-off #{}", i);
    }
}

#[test]
fn house_opens_match_the_engine() {
    use perps_core::instructions::{house_open_apply, house_open_check, CollateralLimit, DebitFrom, OpenRequest};
    let mut rng = StdRng::seed_from_u64(5);
    let mut outcomes = std::collections::BTreeMap::<String, u32>::new();
    for i in 0..N {
        let (mut st, ps) = book(&mut rng);
        let mut u = user_for(&ps[0], &mut rng);
        u.collateral_balance = if rng.gen_bool(0.9) { 100_000_000 * C6 } else { rng.gen_range(0..20_000) * C6 };
        let side = if rng.gen_bool(0.5) { Side::Long } else { Side::Short };
        let size = rng.gen_range(1..20_000) * C6;
        let oracle = rng.gen_range(60_000_000..90_000_000);
        let leverage = [1_000, 5_000, 10_000, 12_000][rng.gen_range(0..4)];
        // Mostly no bound; otherwise one around the oracle
        let acceptable_price = if rng.gen_bool(0.7) { 0 } else { (oracle as i64 + rng.gen_range(-1_000_000..1_000_000)) as u64 };
        let now = 100_000;
        vesting(&mut st, &mut rng, now);
        // The model's open also gates, cranks and counts; run it on an always-open market at a fresh oracle
        st.m.last_funding_time = now;
        // Sometimes pending orders hold reservations, which the open's caps
        // count (cap option A, D57 (1))
        if rng.gen_bool(0.3) {
            st.m.pending_buy_size = rng.gen_range(0..5_000) * C6;
            st.m.pending_sell_size = rng.gen_range(0..5_000) * C6;
            st.m.pending_long_oi = st.m.pending_buy_size;
            st.m.pending_short_oi = st.m.pending_sell_size;
            u.pending_house_notional = rng.gen_range(0..300_000) * C6;
        }
        let mut es = st.clone();
        let mut eu = u.clone();
        let before = snapshot(&es, &Position::default());
        let req = OpenRequest {
            side, size, leverage, acceptable_price, limit: CollateralLimit::Balance(eu.collateral_balance),
            open_fee_bps: es.pool.params.open_fee_bps, exposure_caps: true,
        };
        let house = eu.house_with_pending().unwrap();
        let peak = perps_core::state::Peak::of(&es.pool);
        let er = house_open_check(&es.m, &es.pool, &es.pool.params, house, &req, oracle, oracle, now, now, peak).and_then(|c| match c {
            Ok((q, v)) => {
                perps_core::state::touch_peak(&mut es.pool, &v, now);
                house_open_apply(&mut es.m, &mut es.pool, &mut eu, side, size, &q, DebitFrom::Balance)?;
                Ok(q)
            }
            Err(miss) => {
                assert_eq!(snapshot(&es, &Position::default()), before, "open #{}: the check wrote state on {:?}", i, miss);
                Err(miss.to_error().into())
            }
        });
        let mut ms = st.clone();
        let mut mu = u.clone();
        let o = crate::predict::OracleView { price: oracle, conf: 0, published_at: now };
        let mr = model::open(&mut ms, &mut mu, &o, now, side, size, leverage, acceptable_price);
        if er.is_ok() {
            es.m.total_positions += 1;
            es.m.total_trades += 1;
            eu.total_positions += 1;
            eu.total_trades += 1;
        }
        let pp = Position::default();
        same("open", i, &er, &mr, (&es, &pp, &eu), (&ms, &pp, &mu));
        if let (Ok(q), Ok(m)) = (&er, &mr) {
            assert_eq!((q.exec, q.fee, q.notional), (m.exec, m.fee, m.notional), "open #{}", i);
        }
        *outcomes.entry(mr.map_or_else(|r| r.1.to_string(), |_| "ok".into())).or_default() += 1;
    }
    for k in ["ok", "PoolExposureLimit", "PoolAdlPending", "AccountExposureLimit", "SlippageExceeded", "InsufficientCollateral", "ExcessiveLeverage"] {
        assert!(outcomes.contains_key(k), "opens never reached {}: {:?}", k, outcomes);
    }
}

/// Delayed orders (D57): the order model against the engine's own
/// commit_order, commit_close, commit_lp_deposit, commit_lp_withdraw,
/// execute_order, execute_lp_order and cancel_expired, natively, through
/// the sim's own checked paths (executor.rs), so every prediction is
/// compared as in a run: the refusal, or every account field, the order
/// and the outcome event; and invariant 17 holds. Each case patches a
/// random pool state in (net skew, pending debt fresh or due for write-off,
/// the drawdown peak, fill params, funding due, a pool-params proposal or
/// a feed rotation pending), commits at
/// random bounds, scripts the Pythnet seconds around t* (the price moved,
/// the confidence widened, an outage at t*), and executes by the keeper or
/// the owner, early, at a later update, after a pause or bad debt booked
/// since the commit, or not at all (the deadline's cancellation). Traders' and LPs' free balances are topped up
/// by patch (the pool's free-collateral bucket with them), so the commits
/// reach the order rules rather than the balance. Then scripted cases
/// reach the branches random states do not (`scripted_cases`): closes whose
/// positions a liquidation took and claims whose request is gone
/// (cancelled, by execute_order or execute_lp_order and early by
/// cancel_expired or cancel_expired_lp), the claim's misses (drawdown
/// block, cash, the hard-net line), an open's drawdown freeze at its fill,
/// an open's and a close's update published across the daily break, and a
/// settlement with every kind pending.
///
/// It runs in a process of its own: program-test installs its syscall
/// stubs process-wide, and the engine functions the other tests here call
/// directly cannot log under them.
#[test]
fn execute_outcomes_match_the_engine() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "differential::execute_outcomes_in_a_bank", "--ignored", "--nocapture", "--test-threads", "1"])
        .env("RUST_LOG", "solana_program_test=info")
        .output()
        .unwrap();
    let tail = |b: &[u8]| {
        let s = String::from_utf8_lossy(b);
        s.chars().rev().take(6_000).collect::<Vec<_>>().into_iter().rev().collect::<String>()
    };
    assert!(out.status.success(), "the bank's run failed:\n{}\n{}", tail(&out.stdout), tail(&out.stderr));
}

#[tokio::test]
#[ignore = "run by execute_outcomes_match_the_engine, in a process of its own"]
async fn execute_outcomes_in_a_bank() {
    use crate::executor::{Executor, Posted};
    use crate::ledger::PendingEnd;
    use crate::scenario::Scenario;
    use crate::support::*;
    use crate::world::{Config, Sim};
    use perps_core::state::LpPosition;

    const CASES: usize = 300;
    async fn fund(sim: &mut Sim, user: Pubkey) {
        let pool_key = sim.chain.base.lp_pool;
        patch::<UserAccount>(sim.chain.base(), user, |u| u.collateral_balance += 100_000 * C6).await;
        patch::<LpPool>(sim.chain.base(), pool_key, |p| p.free_collateral += 100_000 * C6).await;
        sim.shadow = Some(sim.st().await);
    }
    let cfg = Config { seed: 11, days: 1.0, tick_secs: 300, report: None, scenario: Scenario::Normal, strict_solvency: true };
    let mut sim = Sim::new(cfg).await;
    let mut rng = StdRng::seed_from_u64(12);
    let traders: Vec<usize> = (0..sim.agents.len()).filter(|&i| sim.agents[i].mm.is_none()).collect();
    let (market, pool_key) = (sim.chain.base.market, sim.chain.base.lp_pool);
    let mut t0 = sim.now + 60;
    let mut refusals = std::collections::BTreeMap::<String, u32>::new();
    for _ in 0..CASES {
        // Two minutes of open session per case
        t0 += 120;
        while !crate::schedule::is_open(t0) || !crate::schedule::is_open(t0 + 120) {
            t0 += 60;
        }
        sim.move_clock(t0).await;
        sim.tick_end = t0 + 119;
        let p0 = rng.gen_range(71_000_000..79_000_000u64);
        // The seconds around t* = t0 + 3: the price moved at t*, the
        // confidence sometimes too wide, sometimes nothing published at t*
        let moved = (p0 as f64 * (1.0 + rng.gen_range(-0.03..0.03))) as u64;
        let conf = if rng.gen_bool(0.1) { moved / 50 } else { moved / 5_000 };
        let outage = if rng.gen_bool(0.15) { rng.gen_range(1..10) } else { 0 };
        let seconds: Vec<Option<(u64, u64)>> = (0..120).map(|s| match s {
            0..=2 => Some((p0, p0 / 5_000)),
            s if s < 3 + outage => None,
            _ => Some((moved, conf)),
        }).collect();
        sim.oracle.script(t0, t0 - 1, seconds);
        let first = sim.oracle.update_at(t0).unwrap();
        sim.write_pinned(first);
        // A random state, patched in
        let skew = rng.gen_range(0..3_000) * C6;
        let skew_side = if rng.gen_bool(0.5) { Side::Long } else { Side::Short };
        let fund_lag = if rng.gen_bool(0.3) { rng.gen_range(3_600..7_000) } else { 0 };
        let write_off_due = rng.gen_bool(0.1);
        let fresh_debt = !write_off_due && rng.gen_bool(0.1);
        let peak_up = rng.gen_bool(0.1);
        let (fee_bps, skew_scale) = ([0u16, 5, 30][rng.gen_range(0..3)], [0u64, 5_000_000 * C6, 200_000 * C6][rng.gen_range(0..3)]);
        let adverse = rng.gen_bool(0.3);
        // A pool-params proposal or a feed rotation due before the deadline
        // (refused), or a proposal already due (applied by the commit, D57)
        let rule = rng.gen_range(0..20);
        // A position the pool holds against, at p0 and today's index, taken out again at the end
        let cf = sim.market().await.cumulative_funding;
        patch::<LpPool>(sim.chain.base(), pool_key, |p| {
            model::pool_add(p, skew_side, skew, p0, cf).unwrap();
            p.params.open_fee_bps = fee_bps;
            p.params.skew_scale = skew_scale;
            if write_off_due {
                p.pending_bad_debt_long = rng.gen_range(1..500) * C6;
                p.pending_since_long = t0 - 4 * 86_400;
            } else if fresh_debt {
                p.pending_bad_debt_short = rng.gen_range(1..500) * C6;
                p.pending_since_short = t0 - 60;
            }
            if peak_up {
                p.nps_peak = p.nps_peak.max(1_000_000) * 3;
                p.nps_peak_at = t0 - 10;
            }
            if rule < 2 {
                p.pending_params = p.params;
                p.pending_params_at = if rule == 0 { t0 + 20 } else { t0 - 1 };
            }
        }).await;
        patch::<Market>(sim.chain.base(), market, |m| {
            match skew_side {
                Side::Long => m.long_open_interest += skew,
                Side::Short => m.short_open_interest += skew,
            }
            if fund_lag > 0 {
                m.last_funding_time = t0 - fund_lag;
            }
            m.conf_adverse_fill = adverse;
            if rule == 2 {
                m.pending_oracle_at = t0 + 20;
            }
        }).await;
        // The shadow (invariants 2a, 2c, 15 step from it) follows the patches
        sim.shadow = Some(sim.st().await);
        // The case; whatever happens, its patches are undone after
        'case: {
            let what = rng.gen_range(0..10);
            let pi = if what < 6 {
                // An open, at random bounds
                let i = traders[rng.gen_range(0..traders.len())];
                let user = sim.agents[i].t.user;
                fund(&mut sim, user).await;
                let side = if rng.gen_bool(0.5) { Side::Long } else { Side::Short };
                let size = rng.gen_range(1..400) * CONTRACT / [1, 10][rng.gen_range(0..2)];
                let leverage = [1_000, 5_000, 10_000, 20_000][rng.gen_range(0..4)];
                let st = sim.st().await;
                let (a, maxc) = crate::orders::open_bounds(&st, &sim.ov(), sim.now, side, size, leverage, rng.gen_range(-100.0..300.0));
                let (a, maxc) = match rng.gen_range(0..20) {
                    0 => (0, maxc),
                    1 => (a, maxc / 3),
                    2 => (a / 2, maxc),
                    _ => (a, maxc),
                };
                sim.commit_open(i, side, size, leverage, a, maxc.max(1), "commit_order_probe").await
            } else if what < 8 {
                // A close of some position the sim holds, at a random bound (or none)
                let open: Vec<usize> = traders.iter().flat_map(|&i| sim.ledger.closable_of(i)).collect();
                if open.is_empty() {
                    break 'case;
                }
                let idx = open[rng.gen_range(0..open.len())];
                let side = sim.ledger.positions[idx].side();
                let tol = rng.gen_range(-0.01..0.04);
                let bound = if rng.gen_bool(0.3) { 0 } else if side == Side::Long { (p0 as f64 * (1.0 - tol)) as u64 } else { (p0 as f64 * (1.0 + tol)) as u64 };
                sim.commit_close(idx, bound, "commit_close_probe").await
            } else if what < 9 || sim.lps.len() < 2 {
                // An LP deposit, some with a share bound no fill meets
                let l = rng.gen_range(1..sim.lps.len());
                let user = sim.lps[l].user;
                fund(&mut sim, user).await;
                let min_out = if rng.gen_bool(0.3) { u64::MAX / 4 } else { 0 };
                sim.commit_lp_deposit(l, rng.gen_range(1..20_000) * C6, min_out, "commit_lp_deposit_probe").await
            } else {
                // A claim of a request made now and matured by a patch
                let l = rng.gen_range(1..sim.lps.len());
                let pos = sim.lp_position(l).await;
                if pos.shares < 10 || pos.pending_shares > 0 {
                    break 'case;
                }
                sim.crank_funding().await;
                if !sim.lp_request(l, pos.shares / 4, "lp_request").await {
                    break 'case;
                }
                let (key, now) = (sim.lps[l].lp.position, sim.now);
                patch::<LpPosition>(sim.chain.base(), key, |p| p.unlock_at = now - 1).await;
                sim.shadow = Some(sim.st().await);
                sim.commit_lp_claim(l, "commit_lp_withdraw_probe").await
            };
            let Some(pi) = pi else { break 'case };
            let o = sim.ledger.pending[pi].order.clone();
            let lp = matches!(o.kind, perps_core::state::OrderKind::LpDeposit | perps_core::state::OrderKind::LpWithdraw);
            let (exec_label, probe_label) = if lp { ("execute_lp_order", "execute_lp_order_probe") } else { ("execute_order", "execute_order_probe") };
            let t_star = o.target_time;
            let u = sim.oracle.first_update_at_or_after(t_star, t_star + 30).expect("scripted");
            let by = if rng.gen_bool(0.2) { Executor::Owner } else { Executor::Keeper };
            let mode = rng.gen_range(0..10);
            let n0 = sim.chain.transactions;
            if mode == 0 {
                // Early: OrderNotReady
                sim.move_clock(t_star - 1).await;
                sim.execute_pending(pi, Posted::qualifying(u), by, probe_label).await;
            } else if mode == 1 {
                // A later update in the window: PriceOutsideOrderWindow
                if let Some(later) = sim.oracle.update_at(u.publish_time + 1) {
                    sim.move_clock(u.publish_time + 1).await;
                    sim.execute_pending(pi, Posted::qualifying(later), by, probe_label).await;
                }
            } else if mode == 4 || mode == 5 {
                // Bad debt booked since the commit: the freezes are re-checked
                // at the fill, a miss the trader did not cause (D57 (1))
                let now = sim.now;
                patch::<LpPool>(sim.chain.base(), pool_key, |p| {
                    p.pending_bad_debt_short = 100 * C6;
                    p.pending_since_short = now - 60;
                }).await;
                sim.shadow = Some(sim.st().await);
            } else if mode == 2 && !lp {
                // Paused since the commit: an open is cancelled, a close goes on
                let guardian = sim.chain.base.guardian.insecure_clone();
                let accounts = perps_core::accounts::PauseMarket { signer: guardian.pubkey(), config: config_pda(), market };
                let mut st = sim.st().await;
                model::pause_market(&mut st.m, sim.now);
                if sim.run("pause_market", &[ix(perps_core::ID, accounts, perps_core::instruction::PauseMarket {})], &[&guardian], None).await.is_ok() {
                    sim.expect_st("pause_market", &st).await;
                }
            }
            if sim.chain.transactions > n0 {
                if let Some(f) = &sim.last_failure {
                    *refusals.entry(f.key()).or_default() += 1;
                }
            }
            if mode == 3 {
                // Never executed: cancelled at the deadline, the whole reserve back
                sim.move_clock(o.exec_deadline).await;
                sim.cancel_pending(pi, if lp { "cancel_expired_lp" } else { "cancel_expired" }).await;
            } else if sim.ledger.pending[pi].live {
                let at = (t_star + rng.gen_range(0..8)).max(u.publish_time).max(sim.now);
                sim.move_clock(at).await;
                sim.execute_pending(pi, Posted::qualifying(u), by, exec_label).await;
            }
            if sim.market().await.is_paused {
                let admin = sim.chain.base.admin.insecure_clone();
                let params = cme_config();
                let accounts = perps_core::accounts::UpdateMarketConfig { authority: admin.pubkey(), config: config_pda(), market };
                let mut st = sim.st().await;
                let predicted = model::update_market_config(&mut st.m, &params, sim.now).err();
                if sim.run("update_market_config", &[ix(perps_core::ID, accounts, perps_core::instruction::UpdateMarketConfig { params })], &[&admin], predicted).await.is_ok() {
                    sim.expect_st("update_market_config", &st).await;
                }
            }
        }
        // Undo the debt, the peak, the skew and the rules, so the next case starts afresh
        patch::<Market>(sim.chain.base(), market, |m| {
            match skew_side {
                Side::Long => m.long_open_interest -= skew,
                Side::Short => m.short_open_interest -= skew,
            }
            m.pending_oracle_at = 0;
        }).await;
        patch::<LpPool>(sim.chain.base(), pool_key, |p| {
            model::pool_remove(p, skew_side, skew, p0, cf).unwrap();
            p.pending_params_at = 0;
            p.pending_bad_debt_long = 0;
            p.pending_bad_debt_short = 0;
            p.pending_since_long = 0;
            p.pending_since_short = 0;
            if peak_up {
                p.nps_peak = 0;
            }
        }).await;
        sim.shadow = Some(sim.st().await);
    }
    scripted_cases(&mut sim, &traders, t0 + 600).await;
    let bad: Vec<String> = sim.checks.violations.iter().filter(|v| sim.checks.fatal(v.invariant)).map(|v| format!("[{}] {}", v.invariant, v.detail)).collect();
    assert!(bad.is_empty(), "{} violations, first ones:\n{}", bad.len(), bad.iter().take(15).cloned().collect::<Vec<_>>().join("\n"));
    // Every kind of outcome was reached
    let mut ends = std::collections::BTreeMap::<String, u32>::new();
    for t in &sim.ledger.pending {
        let k = match &t.end {
            Some(PendingEnd::Filled { keeper_fee, .. }) => format!("{:?}:filled{}", t.kind, if *keeper_fee > 0 { "+fee" } else { "" }),
            Some(PendingEnd::NotFilled { reason, keeper_fee }) => format!("{:?}:{}{}", t.kind, reason, if *keeper_fee > 0 { "+fee" } else { "" }),
            Some(PendingEnd::Cancelled { cause }) => format!("{:?}:cancelled{}", t.kind, cause),
            None => format!("{:?}:live", t.kind),
        };
        *ends.entry(k).or_default() += 1;
    }
    eprintln!("order outcomes {:?}\nexecution refusals {:?}\nnot sent {:?}", ends, refusals, sim.metrics.skips);
    for ((label, e), entry) in &sim.checks.errors {
        eprintln!("  {} {} x{}", label, e, entry.count);
    }
    for k in [
        "Open:filled+fee", "Open:filled", "Open:SlippageExceeded+fee", "Open:OracleConfidenceTooWide", "Open:PoolAdlPending", "Open:cancelled0", "Open:cancelled1",
        "Close:filled+fee", "Close:SlippageExceeded+fee", "LpDeposit:filled+fee", "LpDeposit:SlippageExceeded", "LpWithdraw:filled+fee",
        // scripted_cases
        "Open:cancelled2", "Close:cancelled2", "LpDeposit:cancelled2", "LpWithdraw:cancelled2", "Close:cancelled3", "LpWithdraw:cancelled4",
        "LpWithdraw:PoolWithdrawalsBlocked", "LpWithdraw:PoolCashInsufficient", "LpWithdraw:PoolCapWouldBreach",
        "Open:MarketClosed", "Open:PoolDrawdownFreeze", "Close:MarketClosed",
    ] {
        assert!(ends.contains_key(k), "orders never ended {}: {:?}", k, ends);
    }

    for k in ["perps_core:OrderNotReady", "perps_core:PriceOutsideOrderWindow"] {
        assert!(refusals.contains_key(k), "executions never refused with {}: {:?}", k, refusals);
    }
    let commit_refusals: Vec<&String> = sim.checks.errors.keys().map(|(_, e)| e).collect();
    for k in [
        "perps_core:PriceBoundRequired", "perps_core:MaxCollateralExceeded", "perps_core:SlippageExceeded",
        "perps_core:PoolParamsChangePending", "perps_core:OracleChangePending",
    ] {
        assert!(commit_refusals.iter().any(|e| e.as_str() == k), "commits never refused with {}: {:?}", k, commit_refusals);
    }
    // A due proposal applied by a commit, and due debt written off by commits and executions
    for k in ["commit.applied_pool_params", "commit_order.write_off", "execute_order.write_off"] {
        assert!(sim.metrics.paths.contains_key(k), "never reached {}: {:?}", k, sim.metrics.paths.keys().collect::<Vec<_>>());
    }
}

/// The first minute from `t` with `secs` seconds of open session ahead.
#[cfg(test)]
fn session_from(mut t: i64, secs: i64) -> i64 {
    while !crate::schedule::is_open(t) || !crate::schedule::is_open(t + secs) {
        t += 60;
    }
    t
}

/// The first minute from `t` at which LP orders can commit and fill: in
/// session for the last half hour (the reopen quiet time) and the next
/// fifteen minutes, and more than a day before the weekly close (the
/// window W).
#[cfg(test)]
fn lp_open_from(mut t: i64) -> i64 {
    loop {
        t = session_from(t, 900);
        if crate::schedule::is_open(t - 1_800) && crate::schedule::is_open(t - 900) && crate::schedule::next_weekly_close(t) - t > 86_400 + 900 {
            return t;
        }
        t += 60;
    }
}

/// A flat Pythnet path at `p` over `secs` seconds from `t`; the clock and
/// the pinned account at `t`.
#[cfg(test)]
async fn flat(sim: &mut crate::world::Sim, t: i64, p: u64, secs: usize) {
    sim.move_clock(t).await;
    sim.tick_end = t + secs as i64 - 1;
    sim.oracle.script(t, t - 1, vec![Some((p, p / 5_000)); secs]);
    let u = sim.oracle.update_at(t).unwrap();
    sim.write_pinned(u);
}

/// Free collateral for `account`, patched in with the pool's bucket and
/// minted into the vault, so the transactions that check the vault's
/// backing (a liquidation's reward) see it backed.
#[cfg(test)]
async fn top_up(sim: &mut crate::world::Sim, account: Pubkey) {
    use crate::support::*;
    let (pool_key, vault_token) = (sim.chain.base.lp_pool, sim.chain.base.vault_token);
    patch::<UserAccount>(sim.chain.base(), account, |u| u.collateral_balance += 100_000 * C6).await;
    patch::<LpPool>(sim.chain.base(), pool_key, |p| p.free_collateral += 100_000 * C6).await;
    mint_to(sim.chain.base(), vault_token, 100_000 * C6).await;
    sim.vault_expected += 100_000 * C6 as i128;
    sim.shadow = Some(sim.st().await);
}

/// An open by trader `i` committed now and filled by the keeper at its t*:
/// its ledger index.
#[cfg(test)]
async fn opened(sim: &mut crate::world::Sim, i: usize, side: Side, size: u64, leverage: u32) -> usize {
    use crate::executor::Executor;
    let user = sim.agents[i].t.user;
    top_up(sim, user).await;
    let st = sim.st().await;
    let (a, maxc) = crate::orders::open_bounds(&st, &sim.ov(), sim.now, side, size, leverage, 100.0);
    let n = sim.ledger.positions.len();
    let pi = sim.commit_open(i, side, size, leverage, a, maxc.max(1), "commit_order_probe").await.expect("the open commits");
    let out = execute_now(sim, pi, Executor::Keeper).await;
    assert!(matches!(out, Some(crate::orders::Outcome::Filled { .. })), "the open fills: {:?}", out);
    n
}

/// Execute order `pi` by `by` at its t* (or now, if later) with the
/// first update the path has from t*.
#[cfg(test)]
async fn execute_now(sim: &mut crate::world::Sim, pi: usize, by: crate::executor::Executor) -> Option<crate::orders::Outcome> {
    let o = sim.ledger.pending[pi].order.clone();
    let lp = matches!(o.kind, perps_core::state::OrderKind::LpDeposit | perps_core::state::OrderKind::LpWithdraw);
    let u = sim.oracle.first_update_at_or_after(o.target_time, o.target_time + 30).unwrap_or(sim.pinned);
    let at = o.target_time.max(sim.now).max(u.publish_time.min(o.exec_deadline - 1));
    sim.move_clock(at).await;
    sim.execute_pending(pi, crate::executor::Posted::qualifying(u), by, if lp { "execute_lp_order" } else { "execute_order" }).await
}

/// A claim by LP wallet `l` of a request made now (or the one it has),
/// matured by a patch: the order's ledger index.
#[cfg(test)]
async fn claim(sim: &mut crate::world::Sim, l: usize) -> usize {
    use crate::support::*;
    use perps_core::state::LpPosition;
    let pos = sim.lp_position(l).await;
    if pos.pending_shares == 0 {
        sim.crank_funding().await;
        assert!(sim.lp_request(l, pos.shares / 8, "lp_request").await, "the request lands");
    }
    let (key, now) = (sim.lps[l].lp.position, sim.now);
    patch::<LpPosition>(sim.chain.base(), key, |p| p.unlock_at = now - 1).await;
    sim.shadow = Some(sim.st().await);
    sim.commit_lp_claim(l, "commit_lp_withdraw_probe").await.expect("the claim commits")
}

/// The ledger's end of order `pi`, as the outcome keys of
/// `execute_outcomes_in_a_bank` spell it.
#[cfg(test)]
fn end_of(sim: &crate::world::Sim, pi: usize) -> String {
    use crate::ledger::PendingEnd;
    let t = &sim.ledger.pending[pi];
    match &t.end {
        Some(PendingEnd::Filled { .. }) => format!("{:?}:filled", t.kind),
        Some(PendingEnd::NotFilled { reason, .. }) => format!("{:?}:{}", t.kind, reason),
        Some(PendingEnd::Cancelled { cause }) => format!("{:?}:cancelled{}", t.kind, cause),
        None => format!("{:?}:live", t.kind),
    }
}

/// A scripted case's future, on the heap: inline, the cases' futures
/// overflow the test thread's stack in a debug build.
#[cfg(test)]
type Case<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>;

/// The scripted cases' price.
#[cfg(test)]
const P: u64 = 75_000_000;

/// The scripted cases of `execute_outcomes_in_a_bank` (review finding: the
/// random states never reached these branches of the order model), from
/// cluster time `t`, each through the sim's checked paths. Each asserts the
/// outcome it scripts, so a case that stops reaching its branch fails here.
#[cfg(test)]
fn scripted_cases<'a>(sim: &'a mut crate::world::Sim, traders: &'a [usize], t: i64) -> Case<'a> {
    Box::pin(async move {
        use crate::support::*;
        // The random cases' top-ups patched free collateral in with no
        // tokens: back it, so the liquidations' vault check holds
        let (st, vault_token) = (sim.st().await, sim.chain.base.vault_token);
        let owed = perps_core::state::bucket_total(&st.pool, &st.m);
        let held = vault_token_balance(sim.chain.base()).await as u128;
        if owed > held {
            mint_to(sim.chain.base(), vault_token, (owed - held) as u64).await;
            sim.vault_expected += (owed - held) as i128;
        }
        let (i, j, l) = (traders[0], traders[1], 1);
        positions_gone(sim, i, t).await;
        claims_gone(sim, l).await;
        claim_misses(sim, l).await;
        drawdown_freeze(sim, j).await;
        daily_break(sim, i, j).await;
        settled_with_orders_pending(sim, i, j, l).await;
    })
}

/// Closes whose positions a liquidation took: cancelled by execute_order and by cancel_expired.
#[cfg(test)]
fn positions_gone<'a>(sim: &'a mut crate::world::Sim, i: usize, t: i64) -> Case<'a> {
    Box::pin(async move {
        use crate::executor::Executor;
        use crate::support::*;
        use perps_core::state::PositionStatus;
        // Closes whose positions a liquidation took in full: cancelled
        // (position gone) by execute_order, and before the deadline by
        // cancel_expired
        let t = session_from(t, 900);
        // Seven seconds at P (the two opens fill at t + 3 and t + 6, the
        // closes commit at t + 6), then the drop: the paths must not overlap
        flat(sim, t, P, 7).await;
        let a = opened(sim, i, Side::Long, 5 * CONTRACT, 10_000).await;
        let b = opened(sim, i, Side::Long, 5 * CONTRACT, 10_000).await;
        let ca = sim.commit_close(a, 0, "commit_close_probe").await.expect("a's close commits");
        let cb = sim.commit_close(b, 0, "commit_close_probe").await.expect("b's close commits");
        assert!(sim.now < t + 7);
        // 9.5% down: equity under the backstop line, a full liquidation
        let now = t + 7;
        let drop = P * 905 / 1_000;
        sim.move_clock(now).await;
        sim.oracle.script(now, now - 1, vec![Some((drop, drop / 5_000)); 200]);
        let u = sim.oracle.update_at(now).unwrap();
        sim.write_pinned(u);
        for idx in [a, b] {
            sim.liquidate_one(idx, "liquidate").await.expect("liquidated");
            let p: Position = load(sim.chain.base(), sim.ledger.positions[idx].address).await;
            assert!(p.status == PositionStatus::Liquidated, "a full liquidation");
        }
        execute_now(sim, ca, Executor::Keeper).await;
        assert_eq!(end_of(sim, ca), "Close:cancelled3");
        sim.cancel_pending(cb, "cancel_expired").await;
        assert_eq!(end_of(sim, cb), "Close:cancelled3");
    })
}

/// Claims whose request is gone: cancelled by execute_lp_order and by cancel_expired_lp.
#[cfg(test)]
fn claims_gone<'a>(sim: &'a mut crate::world::Sim, l: usize) -> Case<'a> {
    Box::pin(async move {
        use crate::executor::Executor;
        use crate::support::*;
        use perps_core::state::LpPosition;
        // Claims whose request is no longer the one claimed (the marker
        // patched away): cancelled (claim gone) by execute_lp_order, and early
        // by cancel_expired_lp
        let t = lp_open_from(sim.now + 600);
        flat(sim, t, P, 300).await;
        let key = sim.lps[l].lp.position;
        let c1 = claim(sim, l).await;
        patch::<LpPosition>(sim.chain.base(), key, |p| p.claim_nonce = 0).await;
        execute_now(sim, c1, Executor::Keeper).await;
        assert_eq!(end_of(sim, c1), "LpWithdraw:cancelled4");
        let c2 = claim(sim, l).await;
        patch::<LpPosition>(sim.chain.base(), key, |p| p.claim_nonce = 0).await;
        sim.cancel_pending(c2, "cancel_expired_lp").await;
        assert_eq!(end_of(sim, c2), "LpWithdraw:cancelled4");
    })
}

/// The claim's misses at execution.
#[cfg(test)]
fn claim_misses<'a>(sim: &'a mut crate::world::Sim, l: usize) -> Case<'a> {
    Box::pin(async move {
        use crate::executor::Executor;
        use crate::support::*;
        let (market, pool_key) = (sim.chain.base.market, sim.chain.base.lp_pool);
        // The claim's misses: the drawdown block against the commit's peak,
        // a value the cash cannot pay, the hard-net line on what is left
        let t = lp_open_from(sim.now + 600);
        flat(sim, t, P, 300).await;
        let st = sim.st().await;
        let nps = model::view(&st.pool, &st.m, P, sim.now).unwrap().nps;
        let now = sim.now;
        patch::<LpPool>(sim.chain.base(), pool_key, |p| {
            p.params.dd_withdraw_block_bps = 100;
            p.nps_peak = nps * 2;
            p.nps_peak_at = now;
        }).await;
        sim.shadow = Some(sim.st().await);
        let c3 = claim(sim, l).await;
        execute_now(sim, c3, Executor::Keeper).await;
        assert_eq!(end_of(sim, c3), "LpWithdraw:PoolWithdrawalsBlocked");
        patch::<LpPool>(sim.chain.base(), pool_key, |p| {
            p.params.dd_withdraw_block_bps = 0;
            p.nps_peak = 0;
            p.nps_peak_at = 0;
        }).await;
        sim.shadow = Some(sim.st().await);
        // Traders long 20,000 at twice the price: the LPs' NAV holds half of
        // their loss, but the cash is 1 USDC
        let cf = sim.market().await.cumulative_funding;
        let c4 = claim(sim, l).await;
        let (skew, cash) = (20_000 * CONTRACT, sim.pool().await.cash);
        patch::<LpPool>(sim.chain.base(), pool_key, |p| {
            model::pool_add(p, Side::Long, skew, 2 * P, cf).unwrap();
            p.cash = C6;
        }).await;
        patch::<Market>(sim.chain.base(), market, |m| m.long_open_interest += skew).await;
        sim.shadow = Some(sim.st().await);
        execute_now(sim, c4, Executor::Keeper).await;
        assert_eq!(end_of(sim, c4), "LpWithdraw:PoolCashInsufficient");
        patch::<LpPool>(sim.chain.base(), pool_key, |p| {
            model::pool_remove(p, Side::Long, skew, 2 * P, cf).unwrap();
            p.cash = cash;
        }).await;
        patch::<Market>(sim.chain.base(), market, |m| m.long_open_interest -= skew).await;
        sim.shadow = Some(sim.st().await);
        // A net worth twice the cash at the price: past hard_net of B after the claim
        let c5 = claim(sim, l).await;
        let cash = sim.pool().await.cash;
        let skew = (cash / P * 2 + 1) * CONTRACT;
        patch::<LpPool>(sim.chain.base(), pool_key, |p| model::pool_add(p, Side::Long, skew, P, cf).unwrap()).await;
        patch::<Market>(sim.chain.base(), market, |m| m.long_open_interest += skew).await;
        sim.shadow = Some(sim.st().await);
        execute_now(sim, c5, Executor::Keeper).await;
        assert_eq!(end_of(sim, c5), "LpWithdraw:PoolCapWouldBreach");
        patch::<LpPool>(sim.chain.base(), pool_key, |p| model::pool_remove(p, Side::Long, skew, P, cf).unwrap()).await;
        patch::<Market>(sim.chain.base(), market, |m| m.long_open_interest -= skew).await;
        sim.shadow = Some(sim.st().await);
    })
}

/// An open's drawdown freeze at its fill.
#[cfg(test)]
fn drawdown_freeze<'a>(sim: &'a mut crate::world::Sim, j: usize) -> Case<'a> {
    Box::pin(async move {
        use crate::executor::Executor;
        use crate::support::*;
        use perps_core::state::PendingOrder;
        // An open that raises the net, its commit's peak snapshot patched
        // above the pool now (and its freeze line to 1%): a drawdown freeze at
        // the fill, a miss the trader did not cause
        let t = session_from(sim.now + 600, 900);
        flat(sim, t, P, 300).await;
        let m = sim.market().await;
        let side = if m.long_open_interest >= m.short_open_interest { Side::Long } else { Side::Short };
        let user = sim.agents[j].t.user;
        top_up(sim, user).await;
        let st = sim.st().await;
        let (a_, maxc) = crate::orders::open_bounds(&st, &sim.ov(), sim.now, side, 5 * CONTRACT, 5_000, 100.0);
        let po = sim.commit_open(j, side, 5 * CONTRACT, 5_000, a_, maxc, "commit_order_probe").await.expect("the open commits");
        let nps = model::view(&st.pool, &st.m, P, sim.now).unwrap().nps;
        let (address, now) = (sim.ledger.pending[po].address, sim.now);
        let raise = |o: &mut PendingOrder| {
            o.dd_freeze_bps = 100;
            o.nps_peak = nps * 2;
            o.nps_peak_at = now;
        };
        patch::<PendingOrder>(sim.chain.base(), address, raise).await;
        raise(&mut sim.ledger.pending[po].order);
        execute_now(sim, po, Executor::Keeper).await;
        assert_eq!(end_of(sim, po), "Open:PoolDrawdownFreeze");
    })
}

/// An open's and a close's update published across the daily break.
#[cfg(test)]
fn daily_break<'a>(sim: &'a mut crate::world::Sim, i: usize, j: usize) -> Case<'a> {
    Box::pin(async move {
        use crate::executor::Executor;
        use crate::support::*;
        // The daily break (17:00 to 18:00 ET): an open and a close committed
        // 13 s before it, so t* is in session, and nothing published from t*
        // until 5 s into the break: that update qualifies, but the market was
        // not open throughout from t* to it, so both miss with MarketClosed
        let mut c = session_from(sim.now + 600, 900);
        while !(crate::schedule::is_open(c - 1) && !crate::schedule::is_open(c) && crate::schedule::is_open(c + 3_600)) {
            c += 1;
        }
        let start = c - 600;
        flat(sim, start, P, 1).await;
        let seconds: Vec<Option<(u64, u64)>> = (start..c + 60).map(|s| if s <= c - 11 || s >= c + 5 { Some((P, P / 5_000)) } else { None }).collect();
        sim.oracle.script(start, start - 1, seconds);
        sim.tick_end = c + 59;
        let k = opened(sim, i, Side::Short, 5 * CONTRACT, 5_000).await;
        sim.move_clock(c - 13).await;
        let u = sim.oracle.update_at(c - 13).unwrap();
        sim.write_pinned(u);
        let user = sim.agents[j].t.user;
        top_up(sim, user).await;
        let st = sim.st().await;
        let (a_, maxc) = crate::orders::open_bounds(&st, &sim.ov(), sim.now, Side::Long, 5 * CONTRACT, 5_000, 100.0);
        let bo = sim.commit_open(j, Side::Long, 5 * CONTRACT, 5_000, a_, maxc, "commit_order_probe").await.expect("the open commits");
        let bc = sim.commit_close(k, 0, "commit_close_probe").await.expect("the close commits");
        assert_eq!(sim.ledger.pending[bo].order.target_time, c - 10);
        for o in [bo, bc] {
            execute_now(sim, o, Executor::Keeper).await;
        }
        assert_eq!((end_of(sim, bo), end_of(sim, bc)), ("Open:MarketClosed".to_string(), "Close:MarketClosed".to_string()));
    })
}

/// A settlement with every kind of order pending.
#[cfg(test)]
fn settled_with_orders_pending<'a>(sim: &'a mut crate::world::Sim, i: usize, j: usize, l: usize) -> Case<'a> {
    Box::pin(async move {
        use crate::executor::Executor;
        use crate::support::*;
        let market = sim.chain.base.market;
        // A settlement with every kind pending: the open and the deposit are
        // cancelled by their executions, the close and the claim early by
        // cancel_expired and cancel_expired_lp (settled)
        let t = lp_open_from(sim.now + 600);
        flat(sim, t, P, 300).await;
        let k = opened(sim, i, Side::Long, 5 * CONTRACT, 5_000).await;
        let user = sim.agents[j].t.user;
        top_up(sim, user).await;
        let st = sim.st().await;
        let (a_, maxc) = crate::orders::open_bounds(&st, &sim.ov(), sim.now, Side::Long, 5 * CONTRACT, 5_000, 100.0);
        let so = sim.commit_open(j, Side::Long, 5 * CONTRACT, 5_000, a_, maxc, "commit_order_probe").await.expect("the open commits");
        let sc = sim.commit_close(k, 0, "commit_close_probe").await.expect("the close commits");
        let sw = claim(sim, l).await;
        let lu = sim.lps[2.min(sim.lps.len() - 1)].user;
        let ld = 2.min(sim.lps.len() - 1);
        top_up(sim, lu).await;
        let sd = sim.commit_lp_deposit(ld, 1_000 * C6, 0, "commit_lp_deposit_probe").await.expect("the deposit commits");
        sim.move_clock(sim.now + 1).await;
        let admin = sim.chain.base.admin.insecure_clone();
        let accounts = perps_core::accounts::SettleMarket { authority: admin.pubkey(), config: config_pda(), market };
        let mut st = sim.st().await;
        let predicted = model::settle_market(&mut st.m, P, sim.now).err();
        assert!(predicted.is_none());
        sim.run("settle_market", &[ix(perps_core::ID, accounts, perps_core::instruction::SettleMarket { settlement_price: P })], &[&admin], None).await.expect("settled");
        sim.expect_st("settle_market", &st).await;
        for o in [so, sd] {
            execute_now(sim, o, Executor::Keeper).await;
        }
        sim.cancel_pending(sc, "cancel_expired").await;
        sim.cancel_pending(sw, "cancel_expired_lp").await;
        let ends: Vec<String> = [so, sc, sd, sw].iter().map(|&o| end_of(sim, o)).collect();
        assert_eq!(ends, ["Open:cancelled2", "Close:cancelled2", "LpDeposit:cancelled2", "LpWithdraw:cancelled2"]);
    })
}
