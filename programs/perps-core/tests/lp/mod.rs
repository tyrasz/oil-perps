//! LP pool lifecycle end-to-end (docs/lp-pool.md §5, §9, §10; test plan
//! §17.2 #2, #3, #16, #17, #18): deposits, withdrawal requests and their
//! gates, donations, the insurance sweep, the treasury, settled-market closes
//! and the params timelock, on the shared harness (pool on
//! `PoolParams::neutral()`, seeded with `LP_SEED`).
//!
//! Some states that need specific pool numbers (pending debt, cash losses,
//! insurance) are written with `patch` and documented where they are.
//!
//! Deposits after the seed and claims on an unsettled market are orders
//! (D57 (8)): the harness's `lp_deposit` and `lp_withdraw` commit them and
//! execute them at t*. A deposit's gates at the clock and at t* refuse its
//! commit; the pool's state at t* (the cash cap, insolvency, the minimum
//! mint) makes it miss, the reserve back in full. A claim's request, delay
//! and window are judged at its commit, its gates at t* too, and the pool's
//! state at t* (cash, the caps, the drawdown block) makes it miss, keeping
//! the request. A claim pays into the LP's UserAccount, not its wallet: the
//! payouts below are read there (`claimed`). The seed deposit and the
//! settled lp_withdraw stay immediate.

use crate::support::*;
use perps_core::errors::PerpsError;
use perps_core::state::{LpPool, Market, PoolParams, Position, PositionStatus, LP_DEAD_SHARES};

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
/// Thu 2026-11-12 12:00 ET
const THURSDAY_NOON: i64 = FRIDAY_CLOSE - 29 * HOUR;
/// Fri 2026-11-13 10:00 ET: inside a 24 h pool pre-close window
const FRIDAY_MORNING: i64 = FRIDAY_CLOSE - 7 * HOUR;
/// Sun 2026-11-15 18:00 ET: the weekly reopen
const SUNDAY_OPEN: i64 = FRIDAY_CLOSE + 2 * DAY + HOUR;

fn perr(e: PerpsError) -> u32 {
    perps_err(e)
}

async fn base_with(params: PoolParams) -> Base {
    start_with(ProgramTest::default(), params).await
}

fn seed_lp(base: &Base) -> Lp {
    Lp { kp: base.seed_lp.kp.insecure_clone(), tokens: base.seed_lp.tokens, position: base.seed_lp.position }
}

fn update_funding_ix(base: &Base) -> Instruction {
    let accounts = perps_core::accounts::UpdateFunding { keeper: base.ctx.payer.pubkey(), market: base.market, pyth_price_feed: base.oracle };
    ix(perps_core::ID, accounts, perps_core::instruction::UpdateFunding {})
}

/// Send `ix`, preceded by an update_funding crank when funding is not
/// current (LP flows require it, §8).
async fn send_current(base: &mut Base, ix: Instruction, signer: &Keypair) -> Result<(), BanksClientError> {
    let t = now(base).await;
    let mut ixs = Vec::new();
    if !market(base).await.funding_current(t) {
        ixs.push(update_funding_ix(base));
    }
    ixs.push(ix);
    send(&mut base.ctx, &ixs, &[signer]).await
}

/// An LP with `usdc` in its wallet that deposits all of it (an order, or
/// the seed into an empty pool).
async fn deposited_lp(base: &mut Base, usdc: u64) -> Lp {
    let l = lp(base, usdc).await;
    lp_deposit(base, &l, usdc, 0).await.unwrap();
    l
}

/// What `l`'s claims have paid into its UserAccount (its free balance; 0
/// before it has one).
async fn claimed(base: &mut Base, l: &Lp) -> u64 {
    let u = user_pda(&l.key(), &base.market);
    try_load::<perps_core::state::UserAccount>(base, u).await.map(|u| u.collateral_balance).unwrap_or(0)
}

/// The markets' default min_delay_secs (D57 (3)): an order's t* is this
/// long after its commit when the pinned feed is not ahead of the clock.
const DELAY: i64 = 3;

/// floor(a·b/c) in u128.
fn mul_div(a: u64, b: u64, c: u64) -> u64 {
    (a as u128 * b as u128 / c as u128) as u64
}

async fn patch_pool(base: &mut Base, f: impl FnOnce(&mut LpPool)) {
    let p = base.lp_pool;
    patch::<LpPool>(base, p, f).await;
}

async fn patch_market(base: &mut Base, f: impl FnOnce(&mut Market)) {
    let m = base.market;
    patch::<Market>(base, m, f).await;
}

/// Mint tokens straight into the vault, to back a bucket a test writes.
async fn fund_vault(base: &mut Base, amount: u64) {
    let vt = base.vault_token;
    mint_to(base, vt, amount).await;
}

// ---------------------------------------------------------------------------
// Deposits (§9.1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn first_deposit_locks_the_dead_shares() {
    let mut base = start_seeded(ProgramTest::default(), PoolParams::neutral(), 0).await;
    let seed = seed_lp(&base);
    let admin = base.admin.insecure_clone();
    assert_eq!(pool(&mut base).await.lp_shares, 0);

    // Nothing to donate to or sweep into before the seed
    assert_eq!(custom_error(donate(&mut base, &admin, seed.tokens, USDC).await), perr(PerpsError::PoolHasNoLps));
    assert_eq!(custom_error(sweep(&mut base).await), perr(PerpsError::PoolHasNoLps));

    // Before the seed, params apply at once
    let p = PoolParams { withdrawal_delay_secs: 3_600, ..PoolParams::neutral() };
    propose_pool_params(&mut base, &admin, p).await.unwrap();
    let pl = pool(&mut base).await;
    assert_eq!((pl.params, pl.pending_params_at), (p, 0));

    assert_eq!(custom_error(lp_deposit(&mut base, &seed, 0, 0).await), perr(PerpsError::InvalidLpAmount));
    assert_eq!(custom_error(lp_deposit(&mut base, &seed, LP_DEAD_SHARES, 0).await), perr(PerpsError::InvalidLpAmount));
    assert_eq!(custom_error(lp_deposit(&mut base, &seed, 5 * USDC, 4 * USDC + 1).await), perr(PerpsError::SlippageExceeded));
    lp_deposit(&mut base, &seed, 5 * USDC, 4 * USDC).await.unwrap();

    // 5 USDC mints 5e6 shares, LP_DEAD_SHARES of them owned by nobody
    let pl = pool(&mut base).await;
    assert_eq!((pl.lp_shares, pl.cash), (5 * USDC, 5 * USDC));
    let pos = lp_position(&mut base, &seed).await;
    assert_eq!((pos.shares, pos.deposited_cum), (5 * USDC - LP_DEAD_SHARES, 5 * USDC));

    // Later deposits mint floor(amount·shares / NAV_mint), NAV_mint = cash + 1
    let l2 = lp(&mut base, 3 * USDC).await;
    lp_deposit(&mut base, &l2, 3 * USDC, 0).await.unwrap();
    assert_eq!(lp_position(&mut base, &l2).await.shares, 2_999_999);
    assert_eq!(pool(&mut base).await.lp_shares, 5 * USDC + 2_999_999);

    // With LPs in the pool, a proposal waits for the timelock
    propose_pool_params(&mut base, &admin, PoolParams::neutral()).await.unwrap();
    assert_ne!(pool(&mut base).await.pending_params_at, 0);
    assert_eq!(pool(&mut base).await.params, p);
}

#[tokio::test]
async fn harness_seed_and_later_deposits_floor() {
    let mut base = base_with(PoolParams::neutral()).await;
    let seed = seed_lp(&base);
    let pl = pool(&mut base).await;
    assert_eq!((pl.lp_shares, pl.cash, pl.params), (LP_SEED, LP_SEED, PoolParams::neutral()));
    assert_eq!(lp_position(&mut base, &seed).await.shares, LP_SEED - LP_DEAD_SHARES);
    assert_eq!(vault_token_balance(&mut base).await, LP_SEED);

    let l2 = lp(&mut base, 1_000 * USDC).await;
    // floor(1e9·1e12 / (1e12 + 1))
    let expected = 999_999_999;
    // A later deposit is an order: its minimum mint is checked at t*
    assert_eq!(not_filled(lp_deposit(&mut base, &l2, 1_000 * USDC, expected + 1).await), (perr(PerpsError::SlippageExceeded), 0));
    lp_deposit(&mut base, &l2, 1_000 * USDC, expected).await.unwrap();
    assert_eq!(lp_position(&mut base, &l2).await.shares, expected);
    assert_eq!(token_balance(&mut base, l2.tokens).await, 0);
    assert_eq!(vault_token_balance(&mut base).await, LP_SEED + 1_000 * USDC);
    // Rounding is in the pool's favour: per-share NAV did not fall
    let pl = pool(&mut base).await;
    assert!(pl.cash as u128 * LP_SEED as u128 >= LP_SEED as u128 * pl.lp_shares as u128);
}

#[tokio::test]
async fn max_pool_cash_caps_lp_nav() {
    let mut base = base_with(PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    let stranger = funded_keypair(&mut base).await;
    assert_eq!(custom_error(set_max_pool_cash(&mut base, &stranger, 1).await), perr(PerpsError::Unauthorized));

    // NAV_mint = cash + 1 (slack)
    set_max_pool_cash(&mut base, &admin, LP_SEED + 1 + 100 * USDC).await.unwrap();
    let l2 = lp(&mut base, 200 * USDC).await;
    lp_deposit(&mut base, &l2, 100 * USDC, 0).await.unwrap();
    // The cap and the mint are judged at the deposit's t*: misses
    assert_eq!(not_filled(lp_deposit(&mut base, &l2, 1, 0).await), (perr(PerpsError::PoolCashCapExceeded), 0));
    set_max_pool_cash(&mut base, &admin, 0).await.unwrap();
    // 1 unit mints 0 shares
    assert_eq!(not_filled(lp_deposit(&mut base, &l2, 1, 0).await), (perr(PerpsError::SlippageExceeded), 0));
    lp_deposit(&mut base, &l2, 100 * USDC, 0).await.unwrap();
}

/// A deposit order's gates: paused and closed at the clock, the reopen
/// quiet time at t*, all at commit. Execution cranks funding to t* and
/// reads the qualifying update, so neither a funding crank nor a fresh
/// pinned price is needed (D57 (8)). The immediate seed deposit keeps every
/// gate: paused, closed, the quiet time, funding current (a crank in the
/// same transaction does it) and a fresh oracle.
#[tokio::test]
async fn deposit_gates() {
    let params = PoolParams { lp_reopen_quiet_secs: 1_800, ..PoolParams::neutral() };
    let mut base = base_with(params).await;
    let guardian = base.guardian.insecure_clone();
    let l2 = lp(&mut base, 1_000 * USDC).await;

    pause(&mut base, &guardian).await.unwrap();
    assert_eq!(commit_refused(lp_deposit(&mut base, &l2, USDC, 0).await), perr(PerpsError::MarketPaused));
    configure(&mut base, cme_config()).await.unwrap(); // unpauses, CME hours

    set_time(&mut base, SATURDAY).await;
    assert_eq!(commit_refused(lp_deposit(&mut base, &l2, USDC, 0).await), perr(PerpsError::MarketClosed));

    // The reopen quiet time at t*: a commit DELAY before its end is refused
    set_time(&mut base, SUNDAY_OPEN + 1_800 - DELAY - 1).await;
    assert_eq!(commit_refused(lp_deposit(&mut base, &l2, USDC, 0).await), perr(PerpsError::LpFlowWindowClosed));

    // After it, with no funding crank for the 49 hours since Friday
    set_time(&mut base, SUNDAY_OPEN + 1_800 - DELAY).await;
    assert!(!market(&mut base).await.funding_current(now(&mut base).await));
    lp_deposit(&mut base, &l2, USDC, 0).await.unwrap();
    // And with the pinned price 61 s old
    let t = now(&mut base).await;
    set_price_raw(&mut base, pyth_dollars(OIL_PRICE), 0, t - 61).await;
    lp_deposit(&mut base, &l2, USDC, 0).await.unwrap();

    // The seed deposit into an empty pool, immediate (D11)
    let mut base = start_seeded(ProgramTest::default(), params, 0).await;
    let seed = seed_lp(&base);
    let amount = 5 * USDC;
    let guardian = base.guardian.insecure_clone();
    pause(&mut base, &guardian).await.unwrap();
    assert_eq!(custom_error(lp_deposit(&mut base, &seed, amount, 0).await), perr(PerpsError::MarketPaused));
    configure(&mut base, cme_config()).await.unwrap();
    set_time(&mut base, SATURDAY).await;
    assert_eq!(custom_error(lp_deposit(&mut base, &seed, amount, 0).await), perr(PerpsError::MarketClosed));
    // The reopen quiet time, even with funding cranked
    set_time(&mut base, SUNDAY_OPEN + 600).await;
    let dep = lp_deposit_ix_for(base.market, base.oracle, &seed, amount, 0);
    assert_eq!(custom_error(send_current(&mut base, dep, &seed.kp).await), perr(PerpsError::LpFlowWindowClosed));
    // After it: funding must be current, and a crank does it
    set_time(&mut base, SUNDAY_OPEN + 1_801).await;
    assert_eq!(custom_error(lp_deposit(&mut base, &seed, amount, 0).await), perr(PerpsError::FundingStale));
    update_funding(&mut base).await.unwrap();
    // A stale oracle
    let t = now(&mut base).await;
    set_price_raw(&mut base, pyth_dollars(OIL_PRICE), 0, t - 61).await;
    assert_eq!(custom_error(lp_deposit(&mut base, &seed, amount, 0).await), perr(PerpsError::StaleOraclePrice));
    set_price(&mut base, OIL_PRICE).await;
    lp_deposit(&mut base, &seed, amount, 0).await.unwrap();
    assert_eq!(pool(&mut base).await.lp_shares, amount);
}

#[tokio::test]
async fn pending_bad_debt_and_insolvency_block_deposits_until_a_donation() {
    let mut base = base_with(PoolParams::neutral()).await;
    let seed = seed_lp(&base);
    let l2 = lp(&mut base, 1_000 * USDC).await;
    let donor = funded_keypair(&mut base).await;
    let donor_tokens = token_account(&mut base, &donor.pubkey(), 2_000_000 * USDC).await;
    let t = now(&mut base).await;

    // Bad debt booked on the long side (as liquidate will)
    patch_pool(&mut base, |p| {
        p.pending_bad_debt_long = 30 * USDC;
        p.pending_since_long = t;
    })
    .await;
    assert_eq!(commit_refused(lp_deposit(&mut base, &l2, 100 * USDC, 0).await), perr(PerpsError::PoolAdlPending));
    // Requests are never gated; claims are, at commit
    lp_request(&mut base, &seed, USDC).await.unwrap();
    assert_eq!(commit_refused(lp_withdraw(&mut base, &seed).await), perr(PerpsError::PoolAdlPending));
    lp_cancel(&mut base, &seed).await.unwrap();

    assert_eq!(custom_error(donate(&mut base, &donor, donor_tokens, 0).await), perr(PerpsError::InvalidLpAmount));
    donate(&mut base, &donor, donor_tokens, 100 * USDC).await.unwrap();
    let p = pool(&mut base).await;
    assert!(!p.adl_required());
    assert_eq!((p.pending_since_long, p.bad_debt_recovered_cum, p.donated_cum), (0, 30 * USDC, 100 * USDC));
    // The rest vests (over max(withdrawal_delay_secs, 1) = 1 s)
    assert_eq!((p.vest_amount, p.vest_start, p.vest_end), (70 * USDC, t, t + 1));
    assert_eq!(p.cash, LP_SEED + 100 * USDC);
    lp_deposit(&mut base, &l2, 100 * USDC, 0).await.unwrap();

    // Traders up $1.5M on an unhedged pool (20k contracts long at entry 0): NAV_mint < 0
    patch_market(&mut base, |m| m.long_open_interest = 20_000 * CONTRACT).await;
    // Judged at the deposit's t*: a miss, the reserve back in full
    assert_eq!(not_filled(lp_deposit(&mut base, &l2, 100 * USDC, 0).await), (perr(PerpsError::PoolInsolvent), 0));
    // A donation, not a cheap mint, recapitalises it (red-team F34)
    donate(&mut base, &donor, donor_tokens, 600_000 * USDC).await.unwrap();
    lp_deposit(&mut base, &l2, 100 * USDC, 0).await.unwrap();
}

// ---------------------------------------------------------------------------
// Withdrawals (§9.2–9.5)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn withdrawal_delay_is_fixed_at_request_time() {
    let delay = 4 * DAY as u32;
    let mut base = base_with(PoolParams { withdrawal_delay_secs: delay, ..PoolParams::neutral() }).await;
    let admin = base.admin.insecure_clone();
    let l2 = deposited_lp(&mut base, 1_000 * USDC).await;
    let s2 = lp_position(&mut base, &l2).await.shares;

    assert_eq!(custom_error(lp_request(&mut base, &l2, 0).await), perr(PerpsError::InsufficientShares));
    assert_eq!(custom_error(lp_request(&mut base, &l2, s2 + 1).await), perr(PerpsError::InsufficientShares));
    lp_request(&mut base, &l2, s2 / 2).await.unwrap();
    assert_eq!(custom_error(lp_request(&mut base, &l2, 1).await), perr(PerpsError::WithdrawalPending));
    assert_eq!(pool(&mut base).await.pending_withdraw_shares, s2 / 2);
    lp_cancel(&mut base, &l2).await.unwrap();
    assert_eq!(custom_error(lp_cancel(&mut base, &l2).await), perr(PerpsError::NoWithdrawalPending));
    assert_eq!(commit_refused(lp_withdraw(&mut base, &l2).await), perr(PerpsError::NoWithdrawalPending));
    let pos = lp_position(&mut base, &l2).await;
    assert_eq!((pos.pending_shares, pos.requested_value, pos.unlock_at), (0, 0, 0));
    assert_eq!(pool(&mut base).await.pending_withdraw_shares, 0);

    // Propose an 8-day delay: timelock max(1 d, 8 d + 0 + 5 d) = 13 d
    let t0 = now(&mut base).await;
    propose_pool_params(&mut base, &admin, PoolParams { withdrawal_delay_secs: 2 * delay, ..PoolParams::neutral() }).await.unwrap();
    assert_eq!(pool(&mut base).await.pending_params_at, t0 + 13 * DAY);

    // A request a day before it lands keeps the 4-day delay it was made under
    set_time(&mut base, t0 + 12 * DAY).await;
    let req = lp_request_ix(&base, &l2, s2);
    send_current(&mut base, req, &l2.kp).await.unwrap();
    let pos = lp_position(&mut base, &l2).await;
    assert_eq!((pos.requested_at, pos.unlock_at, pos.claim_window_secs), (t0 + 12 * DAY, t0 + 16 * DAY, 0));
    set_time(&mut base, t0 + 13 * DAY).await;
    apply_pool_params(&mut base).await.unwrap();
    assert_eq!(pool(&mut base).await.params.withdrawal_delay_secs, 2 * delay);

    // The delay is judged at the claim's commit
    set_time(&mut base, t0 + 16 * DAY - 1).await;
    assert_eq!(commit_refused(lp_withdraw(&mut base, &l2).await), perr(PerpsError::WithdrawalDelayNotElapsed));
    set_time(&mut base, t0 + 16 * DAY).await;
    let before = pool(&mut base).await;
    lp_withdraw(&mut base, &l2).await.unwrap();

    let value = claimed(&mut base, &l2).await;
    assert_eq!(value, pos.requested_value);
    assert!(value < 1_000 * USDC && value + 2 >= 1_000 * USDC, "{}", value);
    let after = pool(&mut base).await;
    assert_eq!((after.cash, after.lp_shares, after.pending_withdraw_shares), (before.cash - value, before.lp_shares - s2, 0));
    let pos = lp_position(&mut base, &l2).await;
    assert_eq!((pos.shares, pos.pending_shares, pos.withdrawn_cum), (0, 0, value));
    // Paid into the free bucket: no token left the vault
    assert_eq!(vault_token_balance(&mut base).await, LP_SEED + 1_000 * USDC);
    assert_eq!(after.free_collateral, before.free_collateral + value);
}

#[tokio::test]
async fn matured_requests_lapse_after_the_claim_window_in_open_seconds() {
    let p = PoolParams { withdrawal_delay_secs: DAY as u32, withdrawal_claim_window_secs: DAY as u32, ..PoolParams::neutral() };
    let mut base = base_with(p).await;
    configure(&mut base, cme_config()).await.unwrap();
    let a = deposited_lp(&mut base, 1_000 * USDC).await;
    let b = deposited_lp(&mut base, 1_000 * USDC).await;
    let (sa, sb) = (lp_position(&mut base, &a).await.shares, lp_position(&mut base, &b).await.shares);

    // Requested Thursday noon: unlock Friday noon. A day of open time is
    // Fri 12:00–17:00 (5 h) plus Sun 18:00 – Mon 13:00 (19 h).
    set_time(&mut base, THURSDAY_NOON).await;
    for (l, s) in [(&a, sa), (&b, sb)] {
        let req = lp_request_ix(&base, l, s);
        send_current(&mut base, req, &l.kp).await.unwrap();
    }
    assert_eq!(lp_position(&mut base, &a).await.claim_window_secs, DAY as u32);
    // The claim window is judged at the claim's commit
    let monday_1pm = FRIDAY_CLOSE + 68 * HOUR;
    set_time(&mut base, monday_1pm).await;
    lp_withdraw(&mut base, &a).await.unwrap();

    set_time(&mut base, monday_1pm + 1).await;
    assert_eq!(commit_refused(lp_withdraw(&mut base, &b).await), perr(PerpsError::WithdrawalExpired));
    // Cancel and re-request: the delay restarts. From Tue 13:00:01 a day of
    // open time ends Wed 14:00:01 (the 17:00 break does not count).
    lp_cancel(&mut base, &b).await.unwrap();
    let req = lp_request_ix(&base, &b, sb);
    send_current(&mut base, req, &b.kp).await.unwrap();
    let unlock = monday_1pm + 1 + DAY;
    assert_eq!(lp_position(&mut base, &b).await.unlock_at, unlock);
    set_time(&mut base, unlock + 25 * HOUR).await;
    lp_withdraw(&mut base, &b).await.unwrap();
    assert!(claimed(&mut base, &b).await > 0);
    assert_eq!(perps_core::session::open_seconds_between(1, unlock, unlock + 25 * HOUR), DAY);
}

/// Review finding (D38): a request keeps the claim window in force when it
/// was made, but a later apply that widens `W` or `Q` (patched here) extends
/// it to `W + 5·Q + 1 day`, so the request cannot lapse inside time the new
/// gates close.
#[tokio::test]
async fn wider_gates_extend_a_stored_claim_window() {
    let p = PoolParams { withdrawal_delay_secs: DAY as u32, withdrawal_claim_window_secs: DAY as u32, ..PoolParams::neutral() };
    let mut base = base_with(p).await;
    configure(&mut base, cme_config()).await.unwrap();
    let b = deposited_lp(&mut base, 1_000 * USDC).await;
    let sb = lp_position(&mut base, &b).await.shares;
    set_time(&mut base, THURSDAY_NOON).await;
    let req = lp_request_ix(&base, &b, sb);
    send_current(&mut base, req, &b.kp).await.unwrap();
    assert_eq!(lp_position(&mut base, &b).await.claim_window_secs, DAY as u32);
    // One open second past the stored day (as in the lapse test above)
    let monday_1pm = FRIDAY_CLOSE + 68 * HOUR;
    set_time(&mut base, monday_1pm + 1).await;
    patch_pool(&mut base, |p| p.params.weekend_cap_window_secs = HOUR as u32).await;
    lp_withdraw(&mut base, &b).await.unwrap();
    assert!(claimed(&mut base, &b).await > 0);
}

#[tokio::test]
async fn pre_close_window_and_reopen_quiet_time_block_exits() {
    // k_net 1× validates at the start (G = IM = 10%) with the bound on (D43)
    let p = PoolParams { weekend_cap_window_secs: DAY as u32, lp_reopen_quiet_secs: 1_800, k_net_bps: 10_000, ..PoolParams::neutral() };
    let mut base = base_with(p).await;
    configure(&mut base, cme_config()).await.unwrap();
    let l2 = deposited_lp(&mut base, 1_000 * USDC).await;
    lp_request(&mut base, &l2, 1_000).await.unwrap();

    // Inside W: no exits, but deposits are fine (the gates at t*, at commit)
    set_time(&mut base, FRIDAY_MORNING).await;
    assert_eq!(commit_refused(lp_withdraw(&mut base, &l2).await), perr(PerpsError::LpFlowWindowClosed));
    deposited_lp(&mut base, 500 * USDC).await;

    set_time(&mut base, SATURDAY).await;
    assert_eq!(commit_refused(lp_withdraw(&mut base, &l2).await), perr(PerpsError::MarketClosed));

    // The quiet time after the reopen blocks both directions: judged at
    // t*, so a commit DELAY before its last second is refused
    set_time(&mut base, SUNDAY_OPEN + 1_799 - DELAY).await;
    assert_eq!(commit_refused(lp_withdraw(&mut base, &l2).await), perr(PerpsError::LpFlowWindowClosed));
    let l3 = lp(&mut base, 10 * USDC).await;
    assert_eq!(commit_refused(lp_deposit(&mut base, &l3, 10 * USDC, 0).await), perr(PerpsError::LpFlowWindowClosed));

    set_time(&mut base, SUNDAY_OPEN + 1_800 - DELAY).await;
    lp_withdraw(&mut base, &l2).await.unwrap();
}

#[tokio::test]
async fn withdrawal_pays_the_lower_of_request_and_now() {
    let mut base = base_with(PoolParams::neutral()).await;
    let donor = funded_keypair(&mut base).await;
    let donor_tokens = token_account(&mut base, &donor.pubkey(), 10_000 * USDC).await;

    // NAV rises during the delay: the request's value is paid, not more
    let l2 = deposited_lp(&mut base, 1_000 * USDC).await;
    let s2 = lp_position(&mut base, &l2).await.shares;
    lp_request(&mut base, &l2, s2).await.unwrap();
    let requested = lp_position(&mut base, &l2).await.requested_value;
    let p = pool(&mut base).await;
    assert_eq!(requested, mul_div(s2, p.cash - 1, p.lp_shares));
    donate(&mut base, &donor, donor_tokens, 10_000 * USDC).await.unwrap();
    let t = now(&mut base).await;
    set_time(&mut base, t + 1).await; // fully vested
    lp_withdraw(&mut base, &l2).await.unwrap();
    assert_eq!(claimed(&mut base, &l2).await, requested);

    // NAV falls during the delay: the leaver bears it (a $100k pool loss)
    let l3 = deposited_lp(&mut base, 1_000 * USDC).await;
    let s3 = lp_position(&mut base, &l3).await.shares;
    lp_request(&mut base, &l3, s3).await.unwrap();
    let requested = lp_position(&mut base, &l3).await.requested_value;
    patch_pool(&mut base, |p| p.cash -= 100_000 * USDC).await;
    let p = pool(&mut base).await;
    let expected = mul_div(s3, p.cash - 1, p.lp_shares);
    lp_withdraw(&mut base, &l3).await.unwrap();
    assert_eq!(claimed(&mut base, &l3).await, expected);
    assert!(expected < requested);
}

#[tokio::test]
async fn withdrawal_needs_cash_behind_it() {
    let mut base = base_with(PoolParams::neutral()).await;
    let seed = seed_lp(&base);
    // Traders down $750k (10k contracts short at entry 0): NAV_redeem counts
    // h = 50% of it, more than the cash on hand
    patch_market(&mut base, |m| m.short_open_interest = 10_000 * CONTRACT).await;
    lp_request(&mut base, &seed, LP_SEED - LP_DEAD_SHARES).await.unwrap();
    assert!(lp_position(&mut base, &seed).await.requested_value > LP_SEED);
    // Judged at the claim's t*: a miss, and the request stays
    assert_eq!(not_filled(lp_withdraw(&mut base, &seed).await), (perr(PerpsError::PoolCashInsufficient), 0));
    assert!(lp_position(&mut base, &seed).await.pending_shares > 0);
}

#[tokio::test]
async fn hard_net_post_check_counts_other_pending_shares() {
    let p = PoolParams { k_net_bps: 10_000, hard_net_bps: 15_000, ..PoolParams::neutral() };
    let mut base = base_with(p).await;
    let seed = seed_lp(&base);
    let l2 = deposited_lp(&mut base, 1_000_000 * USDC).await;
    let s2 = lp_position(&mut base, &l2).await.shares;

    // 16k contracts long at $75 (U = 0): $1.2M of net the pool is short
    let n = 16_000 * CONTRACT;
    patch_market(&mut base, |m| m.long_open_interest = n).await;
    patch_pool(&mut base, |p| {
        p.long_entry_sum = n as u128 * usd(75.0) as u128;
        p.open_positions = 1;
    })
    .await;

    // Both LPs ask to leave. The first exit leaves B' ≈ $1M ≥ $1.2M / 1.5,
    // counting the seed's pending shares; the second would leave nothing.
    lp_request(&mut base, &seed, LP_SEED - LP_DEAD_SHARES).await.unwrap();
    lp_request(&mut base, &l2, s2).await.unwrap();
    lp_withdraw(&mut base, &l2).await.unwrap();
    assert_eq!(not_filled(lp_withdraw(&mut base, &seed).await), (perr(PerpsError::PoolCapWouldBreach), 0));
}

/// D43: with the weekend bound on, `lp_withdraw` also needs
/// `G·net_notional ≤ α·B'`, so the capital behind the net cannot leave
/// below the weekend bound. Not checked with `W = 0` or once settled.
#[tokio::test]
async fn weekend_bound_keeps_the_capital_behind_the_net() {
    // G = IM = 10% (no weekend IM on this market), α = 10%: net ≤ 1 × B'
    for case in ["on", "window_off", "settled"] {
        let p = PoolParams { k_net_bps: 10_000, weekend_cap_window_secs: DAY as u32, weekend_lp_loss_bps: 1_000, ..PoolParams::neutral() };
        let mut base = base_with(p).await;
        let l2 = deposited_lp(&mut base, 1_000_000 * USDC).await;
        let s2 = lp_position(&mut base, &l2).await.shares;
        // 16k contracts long at $75 (U = 0): $1.2M of net on B ≈ $2M
        let n = 16_000 * CONTRACT;
        patch_market(&mut base, |m| m.long_open_interest = n).await;
        patch_pool(&mut base, |p| {
            p.long_entry_sum = n as u128 * usd(75.0) as u128;
            p.open_positions = 1;
        })
        .await;
        lp_request(&mut base, &l2, s2).await.unwrap();
        match case {
            // B' ≈ $1M: G·$1.2M > α·$1M (the hard-net line is off)
            "on" => {
                assert_eq!(not_filled(lp_withdraw(&mut base, &l2).await), (perr(PerpsError::PoolCapWouldBreach), 0));
                // Half the request fits: B' ≈ $1.5M ≥ $1.2M
                lp_cancel(&mut base, &l2).await.unwrap();
                lp_request(&mut base, &l2, s2 / 2).await.unwrap();
                lp_withdraw(&mut base, &l2).await.unwrap();
            }
            "window_off" => {
                patch_pool(&mut base, |p| p.params.weekend_cap_window_secs = 0).await;
                lp_withdraw(&mut base, &l2).await.unwrap();
            }
            _ => {
                settle(&mut base, usd(75.0)).await.unwrap();
                lp_withdraw(&mut base, &l2).await.unwrap();
            }
        }
        // A claim pays into the UserAccount, the settled lp_withdraw to the wallet
        let paid = if case == "settled" { token_balance(&mut base, l2.tokens).await } else { claimed(&mut base, &l2).await };
        assert!(paid > 0, "{}", case);
    }
}

/// D45 (§3.1 exit-liveness cost, §18 #15): production params keep a 20%
/// exit buffer between the trading net cap (`k_net` 0.4×) and the weekend
/// withdraw line (`α/G` = 0.5× at G 20%). With traders filled to the net
/// cap by real house opens, at a constant price:
/// - a request made before the fill is claimed in full (`capNAV` left its
///   shares out, so the net was sized on the capital that stays);
/// - an LP who requests after the fill can take out exactly
///   `B − G·net_notional/α` (≈ 20% of `B`), and one share more is refused
///   with `PoolCapWouldBreach`. The hard-net line (0.6×) would allow a third
///   of `B`, so the weekend line is the one that binds.
#[tokio::test]
async fn production_exit_buffer_at_the_net_cap() {
    let prod = PoolParams::production();
    let mut base = base_with(prod).await;
    // G = max(IM 10%, weekend IM 20%) = 20%; no funding falls due (exact numbers)
    configure(&mut base, cme_config()).await.unwrap();
    patch_market(&mut base, |m| m.funding_interval = 1 << 40).await;
    let m = market(&mut base).await;
    assert_eq!(prod.g_bps(&m), 2_000);
    let seed = seed_lp(&base);
    let l2 = deposited_lp(&mut base, 1_000_000 * USDC).await;
    let early = deposited_lp(&mut base, 500_000 * USDC).await;

    // The early LP asks for all of its shares before any net is on
    let early_shares = lp_position(&mut base, &early).await.shares;
    lp_request(&mut base, &early, early_shares).await.unwrap();
    let early_value = lp_position(&mut base, &early).await.requested_value;

    // Traders fill the net to k_net·capNAV (capNAV ≈ $2M, B ≈ $2.5M). The
    // per-account cap is 25% of the net cap, so five accounts share it.
    let mark = usd(OIL_PRICE);
    let mut traders = Vec::new();
    for _ in 0..5 {
        traders.push(trader(&mut base, 60_000 * USDC).await);
    }
    for t in &traders[..4] {
        open(&mut base, t, 0, 2_100, 5).await.unwrap();
    }
    let v = pool_view_at(&mut base, mark).await;
    let cap = v.cap_nav * prod.k_net_bps as u128 / 10_000;
    let n_max = (cap * 1_000_000 / mark as u128) as u64;
    let last = n_max - v.net as u64;
    assert_eq!(commit_refused(open_with(&mut base, &traders[4], 0, last + 1, 5_000, 0).await), perr(PerpsError::PoolExposureLimit));
    open_with(&mut base, &traders[4], 0, last, 5_000, 0).await.unwrap();
    assert_eq!(commit_refused(open(&mut base, &traders[0], 0, 1, 5).await), perr(PerpsError::PoolExposureLimit));
    let v = pool_view_at(&mut base, mark).await;
    assert_eq!(v.net as u64, n_max);
    // At the cap the weekend line still has room: G·net < α·capNAV
    assert!(v.net_notional * 2_000 < v.cap_nav * 1_000);

    // A week later (past the 4 d delay, outside W, inside the claim window)
    set_time(&mut base, WEDNESDAY + 7 * DAY).await;
    let before = claimed(&mut base, &early).await;
    lp_withdraw(&mut base, &early).await.unwrap();
    // In full, short only of its share of the per-position rounding slack
    // (2 units per open position, §2.2) NAV_redeem took since the request
    let paid = claimed(&mut base, &early).await - before;
    assert!(paid <= early_value && paid + 11 >= early_value, "paid {} of {}", paid, early_value);

    // The exit room after the fill: B' ≥ G·net_notional/α = 2·net_notional
    let v = pool_view_at(&mut base, mark).await;
    let nav = v.nav_redeem as u128;
    let room = nav - 2 * v.net_notional;
    let room_bps = room * 10_000 / nav;
    println!("exit room at the net cap: {} of B {} ({} bps); net_notional {} (USDC units)", room, nav, room_bps, v.net_notional);
    assert!((1_990..=2_010).contains(&room_bps), "room {} bps", room_bps);
    // The hard-net line alone would allow B − net/0.6 ≈ a third of B
    let hard_room = nav - (v.net_notional * 10_000 + 5_999) / 6_000;
    assert!(hard_room * 10_000 / nav >= 3_300 && hard_room > room);

    // Shares worth the room: the largest s with floor(s·nav/lp_shares) ≤ room
    let lp_shares = pool(&mut base).await.lp_shares as u128;
    let s_max = (((room + 1) * lp_shares - 1) / nav) as u64;
    assert!(s_max < lp_position(&mut base, &seed).await.shares && s_max < lp_position(&mut base, &l2).await.shares);
    // Both requested after the net reached the cap: l2 one share more than the room
    lp_request(&mut base, &l2, s_max + 1).await.unwrap();
    lp_request(&mut base, &seed, s_max).await.unwrap();
    set_time(&mut base, WEDNESDAY + 14 * DAY).await;
    assert_eq!(not_filled(lp_withdraw(&mut base, &l2).await), (perr(PerpsError::PoolCapWouldBreach), 0));
    let before = claimed(&mut base, &seed).await;
    lp_withdraw(&mut base, &seed).await.unwrap();
    let paid = (claimed(&mut base, &seed).await - before) as u128;
    assert!(paid <= room && paid + 2 >= room, "paid {} room {}", paid, room);
    // The buffer is used up: the pool sits on the weekend line, and further
    // exits wait for traders to close
    let v = pool_view_at(&mut base, mark).await;
    assert!(v.net_notional * 2_000 <= v.nav_redeem as u128 * 1_000);
    assert!((v.net_notional * 2_000 + 3_000) > v.nav_redeem as u128 * 1_000);
    assert_eq!(not_filled(lp_withdraw(&mut base, &l2).await), (perr(PerpsError::PoolCapWouldBreach), 0));
    assert_buckets(&mut base).await;
}

#[tokio::test]
async fn drawdown_block_stops_withdrawals_when_enabled() {
    let mut base = base_with(PoolParams { dd_withdraw_block_bps: 1_000, ..PoolParams::neutral() }).await;
    let seed = seed_lp(&base);
    // The next pool view sets the peak at nps = 1.0
    deposited_lp(&mut base, 1_000 * USDC).await;
    assert_eq!(pool(&mut base).await.nps_peak, 1_000_000);
    // A 20% loss of LP cash
    patch_pool(&mut base, |p| p.cash = p.cash / 5 * 4).await;
    lp_request(&mut base, &seed, USDC).await.unwrap();
    // Judged at the claim's t*: a miss, and the request stays
    assert_eq!(not_filled(lp_withdraw(&mut base, &seed).await), (perr(PerpsError::PoolWithdrawalsBlocked), 0));
    // After a week the peak resets and the block lifts
    let t = now(&mut base).await;
    set_time(&mut base, t + 7 * DAY).await;
    lp_withdraw(&mut base, &seed).await.unwrap();
}

// ---------------------------------------------------------------------------
// Insurance, treasury, donations (§10.1–10.4)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sweep_recovers_pending_then_vests_the_excess() {
    let delay = 4 * DAY as u32;
    let p = PoolParams { insurance_target: 100 * USDC, withdrawal_delay_secs: delay, ..PoolParams::neutral() };
    let mut base = base_with(p).await;
    let seed = seed_lp(&base);
    assert_eq!(custom_error(sweep(&mut base).await), perr(PerpsError::NothingToSweep));
    // l2's deposit order, committed now: it executes at its t*, after the
    // first sweep and just before the second, both at t*
    let l2 = lp_user(&mut base, 0, 1_000 * USDC).await;
    let dep = commit_deposit(&mut base, &l2, 1_000 * USDC, 0).await.unwrap();
    let t = load_order(&mut base, dep).await.target_time;
    set_time(&mut base, t).await;

    // $300 of fees in the fund (as closes will credit it), $50 of long bad debt pending
    fund_vault(&mut base, 300 * USDC).await;
    patch_market(&mut base, |m| m.insurance_fund = 300 * USDC).await;
    patch_pool(&mut base, |p| {
        p.pending_bad_debt_long = 50 * USDC;
        p.pending_since_long = t - 10;
    })
    .await;
    sweep(&mut base).await.unwrap();
    assert_eq!(market(&mut base).await.insurance_fund, 100 * USDC);
    let pl = pool(&mut base).await;
    assert_eq!((pl.cash, pl.pending_bad_debt_long, pl.pending_since_long, pl.bad_debt_recovered_cum), (LP_SEED + 200 * USDC, 0, 0, 50 * USDC));
    assert_eq!((pl.vest_amount, pl.vest_start, pl.vest_end), (150 * USDC, t, t + delay as i64));
    assert_eq!(custom_error(sweep(&mut base).await), perr(PerpsError::NothingToSweep));

    // A deposit just before a sweep pays NAV_mint, which counts unvested
    // value at once, and a request just after is valued without it:
    // depositing around a sweep earns nothing from it (red-team F11)
    execute_lp_at(&mut base, &l2.trader(), dep).await.filled();
    let l2 = l2.lp();
    fund_vault(&mut base, 300 * USDC).await;
    patch_market(&mut base, |m| m.insurance_fund += 300 * USDC).await;
    sweep(&mut base).await.unwrap();
    let s2 = lp_position(&mut base, &l2).await.shares;
    lp_request(&mut base, &l2, s2).await.unwrap();
    assert!(lp_position(&mut base, &l2).await.requested_value < 1_000 * USDC);
    // The second sweep merged into the vesting schedule
    let pl = pool(&mut base).await;
    assert_eq!((pl.vest_amount, pl.vest_start, pl.vest_end), (450 * USDC, t, t + delay as i64));

    // Half-way through the delay half of it has vested into NAV_redeem
    let half = t + delay as i64 / 2;
    set_time(&mut base, half).await;
    let req = lp_request_ix(&base, &seed, LP_SEED - LP_DEAD_SHARES);
    send_current(&mut base, req, &seed.kp).await.unwrap();
    let pl = pool(&mut base).await;
    assert_eq!(pl.unvested(half), 225 * USDC);
    let nav_redeem = pl.cash - 225 * USDC - 1;
    assert_eq!(lp_position(&mut base, &seed).await.requested_value, mul_div(LP_SEED - LP_DEAD_SHARES, nav_redeem, pl.lp_shares));
}

#[tokio::test]
async fn treasury_withdrawal_is_admin_only_and_bounded() {
    let mut base = base_with(PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    let stranger = funded_keypair(&mut base).await;
    // $50 of protocol revenue (as the fee split will credit it)
    fund_vault(&mut base, 50 * USDC).await;
    patch_pool(&mut base, |p| p.treasury = 50 * USDC).await;
    let dest = token_account(&mut base, &admin.pubkey(), 0).await;

    assert_eq!(custom_error(withdraw_treasury(&mut base, &stranger, dest, USDC).await), perr(PerpsError::Unauthorized));
    assert_eq!(custom_error(withdraw_treasury(&mut base, &admin, dest, 50 * USDC + 1).await), perr(PerpsError::InsufficientTreasury));
    // Not to the vault itself: a self-transfer would take the treasury off
    // the books and leave its tokens stranded in the vault (review finding)
    let vault_token = base.vault_token;
    assert_eq!(custom_error(withdraw_treasury(&mut base, &admin, vault_token, 10 * USDC).await), perr(PerpsError::VaultInvariantViolated));
    assert_eq!(pool(&mut base).await.treasury, 50 * USDC);
    withdraw_treasury(&mut base, &admin, dest, 50 * USDC).await.unwrap();
    assert_eq!(token_balance(&mut base, dest).await, 50 * USDC);
    assert_eq!(pool(&mut base).await.treasury, 0);
    assert_eq!(vault_token_balance(&mut base).await, LP_SEED);
}

#[tokio::test]
async fn buckets_must_stay_backed() {
    let mut base = base_with(PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    // A treasury the vault does not hold: paying it out would break §11
    patch_pool(&mut base, |p| p.treasury = 50 * USDC).await;
    let dest = token_account(&mut base, &admin.pubkey(), 0).await;
    assert_eq!(custom_error(withdraw_treasury(&mut base, &admin, dest, 50 * USDC).await), perr(PerpsError::VaultInvariantViolated));
}

// ---------------------------------------------------------------------------
// Settled market (§10.5, red-team F15, F26)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settled_market_positions_are_closed_by_anyone_and_lps_exit() {
    let mut base = base_with(PoolParams::neutral()).await;
    configure(&mut base, cme_config()).await.unwrap();
    let seed = seed_lp(&base);
    let alice = trader(&mut base, 1_000 * USDC).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let carol = trader(&mut base, 1_000 * USDC).await;
    // Longs: alice 10 @ 5x ($150), carol 10 @ 10x ($75). Short: bob 20 @ 5x ($300).
    let pa = open(&mut base, &alice, 0, 10, 5).await.unwrap();
    let pc = open(&mut base, &carol, 0, 10, 10).await.unwrap();
    let pb = open(&mut base, &bob, 1, 20, 5).await.unwrap();
    assert_eq!(custom_error(close_settled(&mut base, &bob.key(), pb).await), perr(PerpsError::MarketNotSettled));

    // Settled at $60: alice loses all $150, carol is $75 under water, bob is up $300
    settle(&mut base, usd(60.0)).await.unwrap();
    set_time(&mut base, SATURDAY).await; // no session needed from here on
    // The owner must match the position
    assert!(close_settled(&mut base, &alice.key(), pc).await.is_err());

    close_settled(&mut base, &carol.key(), pc).await.unwrap();
    let pl = pool(&mut base).await;
    // $75 deficit: no insurance yet, so the LP absorbs it (cap = 100% of the window NAV)
    assert_eq!((pl.bad_debt_cum, pl.lp_absorbed_window, pl.pending_bad_debt_long), (75 * USDC, 75 * USDC, 0));
    assert_eq!(pl.cash, LP_SEED + 75 * USDC);
    assert_eq!(custom_error(close_settled(&mut base, &carol.key(), pc).await), perr(PerpsError::PositionAlreadyClosed));

    close_settled(&mut base, &alice.key(), pa).await.unwrap();
    close_settled(&mut base, &bob.key(), pb).await.unwrap();
    // Bob: $300 + $300 - 0.05% of $1,500 credited to free collateral
    assert_eq!(user(&mut base, &bob.key()).await.collateral_balance, 700 * USDC + 599_250_000);
    assert_eq!(user(&mut base, &alice.key()).await.collateral_balance, 850 * USDC);
    assert_eq!(user(&mut base, &carol.key()).await.collateral_balance, 925 * USDC);
    let pb_state: Position = load(&mut base, pb).await;
    assert!(pb_state.status == PositionStatus::Closed);
    assert_eq!(pb_state.realized_pnl, 300 * USDC as i64 - 750_000);

    let m = market(&mut base).await;
    let pl = pool(&mut base).await;
    assert_eq!((m.long_open_interest, m.short_open_interest, m.insurance_fund), (0, 0, 750_000));
    assert_eq!((pl.open_positions, pl.long_entry_sum, pl.short_entry_sum, pl.position_collateral), (0, 0, 0, 0));
    // Every trader's free balance: deposits now feed the bucket too
    assert_eq!(pl.free_collateral, 850 * USDC + 925 * USDC + 700 * USDC + 599_250_000);
    assert_buckets(&mut base).await;
    assert_eq!(pl.cash, LP_SEED - 75 * USDC);
    for u in [&alice, &bob, &carol] {
        assert_eq!(user(&mut base, &u.key()).await.house_entry_notional, 0);
    }

    // Settled and empty: the whole fund sweeps to LPs
    sweep(&mut base).await.unwrap();
    assert_eq!(market(&mut base).await.insurance_fund, 0);
    assert_eq!(pool(&mut base).await.cash, LP_SEED - 75 * USDC + 750_000);
    assert_eq!(custom_error(sweep(&mut base).await), perr(PerpsError::NothingToSweep));

    // The seed LP leaves on a Saturday: settled markets need no session
    let seed_shares = LP_SEED - LP_DEAD_SHARES;
    set_time(&mut base, SATURDAY + 1).await; // the swept value has vested
    // A deposit order is refused once settled (MarketSettled, which a settled
    // market reports before its pause)
    mint_to(&mut base, seed.tokens, USDC).await;
    assert_eq!(commit_refused(lp_deposit(&mut base, &seed, USDC, 0).await), perr(PerpsError::MarketSettled));
    lp_request(&mut base, &seed, seed_shares).await.unwrap();
    let cash = pool(&mut base).await.cash;
    let expected = mul_div(seed_shares, cash - 1, LP_SEED);
    assert_eq!(lp_position(&mut base, &seed).await.requested_value, expected);
    lp_withdraw(&mut base, &seed).await.unwrap();
    assert_eq!(token_balance(&mut base, seed.tokens).await, USDC + expected);
    assert_eq!(pool(&mut base).await.lp_shares, LP_DEAD_SHARES);
}

/// D41 (third review): a settled market's `lp_withdraw` waits out
/// `max(profit_close_quiet_secs, lp_reopen_quiet_secs)` after `settled_at`,
/// so the keeper books the deficits of losers the settlement price
/// bankrupted before an LP exits at a NAV that still counts their losses.
#[tokio::test]
async fn settled_lp_withdrawals_wait_out_the_settled_quiet_time() {
    let p = PoolParams { profit_close_quiet_secs: 300, lp_reopen_quiet_secs: 1_800, ..PoolParams::neutral() };
    let mut base = base_with(p).await;
    let seed = seed_lp(&base);
    let alice = trader(&mut base, 1_000 * USDC).await;
    open(&mut base, &alice, 0, 10, 5).await.unwrap();
    // A matured request from before the settlement (neutral delay 0)
    let shares = (LP_SEED - LP_DEAD_SHARES) / 2;
    lp_request(&mut base, &seed, shares).await.unwrap();

    settle(&mut base, usd(60.0)).await.unwrap();
    let t = market(&mut base).await.settled_at;
    assert!(t > 0);
    assert_eq!(custom_error(lp_withdraw(&mut base, &seed).await), perr(PerpsError::LpFlowWindowClosed));
    // The longer of the two quiet times (1,800 s here) applies
    set_time(&mut base, t + 1_799).await;
    assert_eq!(custom_error(lp_withdraw(&mut base, &seed).await), perr(PerpsError::LpFlowWindowClosed));
    set_time(&mut base, t + 1_800).await;
    lp_withdraw(&mut base, &seed).await.unwrap();
    assert_eq!(lp_position(&mut base, &seed).await.pending_shares, 0);

    // settled_at == 0 (settled before the field existed): no settled quiet time
    lp_request(&mut base, &seed, 1_000).await.unwrap();
    patch_market(&mut base, |m| m.settled_at = 0).await;
    lp_withdraw(&mut base, &seed).await.unwrap();
}

/// D42 (third review): settle_market charges the funding periods due since
/// the last crank, at the settlement price, before it freezes the market;
/// afterwards nothing can crank (update_funding fails MarketSettled), so
/// without it the payers escaped funding for hours they held.
#[tokio::test]
async fn settle_market_charges_the_funding_due() {
    let mut base = base_with(PoolParams::neutral()).await;
    let alice = trader(&mut base, 1_000 * USDC).await;
    let pa = open(&mut base, &alice, 0, 10, 5).await.unwrap();
    let before = market(&mut base).await;
    // Three periods and 600 s overdue, nobody cranked
    // (from the last crank: the market's creation, before the open's t*)
    let t = before.last_funding_time + 3 * HOUR + 600;
    set_time(&mut base, t).await;
    let mut expected = before.clone();
    let ev = perps_core::instructions::update_funding::apply_funding(&mut expected, usd(76.0), t).unwrap();
    assert_eq!((ev.periods, ev.carry_secs), (3, 600));
    settle(&mut base, usd(76.0)).await.unwrap();
    let m = market(&mut base).await;
    assert_eq!((m.cumulative_funding, m.last_funding_time, m.funding_carry_secs), (expected.cumulative_funding, t, 600));
    assert_ne!(m.cumulative_funding, before.cumulative_funding);
    assert_eq!(custom_error(update_funding(&mut base).await), perr(PerpsError::MarketSettled));

    // The long (alone, so it pays) is charged those periods when it closes
    let held: Position = load(&mut base, pa).await;
    let f = held.accrued_funding(m.cumulative_funding);
    assert!(f < 0, "the lone long pays funding");
    close_settled(&mut base, &alice.key(), pa).await.unwrap();
    let pos: Position = load(&mut base, pa).await;
    // realized = PnL at the settlement price + funding (to the settled index) − close fee
    let pnl = held.unrealized_pnl(usd(76.0));
    let fee = 375_000; // 0.05% of the $750 opened notional
    assert_eq!(pos.realized_pnl, pnl + f - fee);
}

// ---------------------------------------------------------------------------
// Params (§5, §17.2 #18)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_params_are_timelocked_once_lps_exist() {
    let mut base = base_with(PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    let stranger = funded_keypair(&mut base).await;
    let t0 = now(&mut base).await;
    // G = IM = 10% here, so the weekend bound (D43) allows k_net up to 1×
    let p1 = PoolParams { withdrawal_delay_secs: 2 * DAY as u32, weekend_cap_window_secs: DAY as u32, k_net_bps: 10_000, ..PoolParams::neutral() };

    assert_eq!(custom_error(propose_pool_params(&mut base, &stranger, p1).await), perr(PerpsError::Unauthorized));
    let bad = PoolParams { k_net_bps: 100_001, ..PoolParams::neutral() };
    assert_eq!(custom_error(propose_pool_params(&mut base, &admin, bad).await), perr(PerpsError::InvalidPoolParams));
    let bad = PoolParams { k_net_bps: 10_001, ..p1 };
    assert_eq!(custom_error(propose_pool_params(&mut base, &admin, bad).await), perr(PerpsError::InvalidPoolParams));
    assert_eq!(custom_error(apply_pool_params(&mut base).await), perr(PerpsError::ParamsTimelocked));
    assert_eq!(custom_error(cancel_pool_params(&mut base, &admin).await), perr(PerpsError::NoPendingParams));

    // max(1 d, 2 d + 1 d + 5 d) = 8 d
    propose_pool_params(&mut base, &admin, p1).await.unwrap();
    let pl = pool(&mut base).await;
    assert_eq!((pl.pending_params, pl.pending_params_at, pl.params), (p1, t0 + 8 * DAY, PoolParams::neutral()));
    set_time(&mut base, t0 + 8 * DAY - 1).await;
    assert_eq!(custom_error(apply_pool_params(&mut base).await), perr(PerpsError::ParamsTimelocked));
    set_time(&mut base, t0 + 8 * DAY).await;
    apply_pool_params(&mut base).await.unwrap(); // permissionless (the test payer)
    let pl = pool(&mut base).await;
    assert_eq!((pl.params, pl.pending_params_at), (p1, 0));

    // Cutting the delay and window still waits for the current ones
    let t1 = now(&mut base).await;
    propose_pool_params(&mut base, &admin, PoolParams::neutral()).await.unwrap();
    assert_eq!(pool(&mut base).await.pending_params_at, t1 + 8 * DAY);
    assert_eq!(custom_error(cancel_pool_params(&mut base, &stranger).await), perr(PerpsError::Unauthorized));
    cancel_pool_params(&mut base, &admin).await.unwrap();
    assert_eq!(pool(&mut base).await.pending_params_at, 0);
    set_time(&mut base, t1 + 9 * DAY).await;
    assert_eq!(custom_error(apply_pool_params(&mut base).await), perr(PerpsError::ParamsTimelocked));

    // Re-validated against the market at apply: production params need
    // liq_penalty·1e4 < MMR·backstop, which a 2.5% MMR breaks
    let prod = PoolParams::production();
    let t2 = now(&mut base).await;
    propose_pool_params(&mut base, &admin, prod).await.unwrap();
    // max(1 d, max(2 d, 4 d) + max(1 d, 1 d) + 5 d) = 10 d
    assert_eq!(pool(&mut base).await.pending_params_at, t2 + 10 * DAY);
    patch_market(&mut base, |m| m.maintenance_margin_ratio = 250).await;
    set_time(&mut base, t2 + 10 * DAY).await;
    assert_eq!(custom_error(apply_pool_params(&mut base).await), perr(PerpsError::InvalidPoolParams));
    patch_market(&mut base, |m| m.maintenance_margin_ratio = 500).await;
    apply_pool_params(&mut base).await.unwrap();
    assert_eq!(pool(&mut base).await.params, prod);
}

#[tokio::test]
async fn adl_keeper_is_set_by_the_admin() {
    let mut base = base_with(PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    let stranger = funded_keypair(&mut base).await;
    assert_eq!(pool(&mut base).await.adl_keeper, admin.pubkey());
    assert_eq!(custom_error(set_adl_keeper(&mut base, &stranger, stranger.pubkey()).await), perr(PerpsError::Unauthorized));
    let keeper = Pubkey::new_unique();
    set_adl_keeper(&mut base, &admin, keeper).await.unwrap();
    assert_eq!(pool(&mut base).await.adl_keeper, keeper);
}

#[tokio::test]
async fn lp_positions_are_class_zero_only() {
    let mut base = base_with(PoolParams::neutral()).await;
    let kp = funded_keypair(&mut base).await;
    let position = lp_position_pda(&base.lp_pool, &kp.pubkey(), 1);
    let accounts = perps_core::accounts::InitLpPosition { owner: kp.pubkey(), lp_pool: base.lp_pool, lp_position: position, system_program: system_program::ID };
    let ix = ix(perps_core::ID, accounts, perps_core::instruction::InitLpPosition { class: 1 });
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&kp]).await), perr(PerpsError::InvalidLpClass));
}

// ---------------------------------------------------------------------------
// Compute (§14, §17.3): asserted against the SBF binary
// ---------------------------------------------------------------------------

/// The LP flows as they run now (D57 (8)): the immediate seed deposit, and
/// the deposit and claim orders (commit, then execute_lp_order filling it),
/// the claim in its worst case (not settled, CME hours, the claim window
/// and funding checks: open_seconds_between twice, funding cranked to t*).
#[tokio::test]
async fn lp_flows_fit_the_compute_budget() {
    let p = PoolParams { withdrawal_delay_secs: DAY as u32, withdrawal_claim_window_secs: DAY as u32, ..PoolParams::neutral() };
    let mut empty = start_seeded(ProgramTest::default(), p, 0).await;
    let seed = seed_lp(&empty);
    let dep = lp_deposit_ix_for(empty.market, empty.oracle, &seed, LP_SEED, 0);
    let (result, seed_units) = simulate(&mut empty.ctx, &[dep], &[&seed.kp]).await;
    result.unwrap();

    let mut base = base_with(p).await;
    configure(&mut base, cme_config()).await.unwrap();
    let l2 = lp_user(&mut base, 0, 1_000 * USDC).await;
    let t2 = l2.trader();
    // commit_lp_deposit, then its execution
    let nonce = next_nonce(&mut base, &l2.key()).await;
    let c = commit_deposit_ix(&base, &l2.key(), nonce, 1_000 * USDC, 0);
    let (result, deposit_commit_units) = simulate(&mut base.ctx, &[c.clone()], &[&l2.kp]).await;
    result.unwrap();
    send(&mut base.ctx, &[c], &[&l2.kp]).await.unwrap();
    let order = order_pda(&l2.key(), &base.market, nonce);
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    let e = execute_lp_ix(&base, &l2.key(), order, &o, update, false);
    let (result, deposit_exec_units) = simulate(&mut base.ctx, &[e.clone()], &[&l2.kp]).await;
    result.unwrap();
    outcome_in(&send_logs(&mut base.ctx, &[e], &[&l2.kp]).await.unwrap()).filled();

    // The claim's worst case
    set_time(&mut base, THURSDAY_NOON).await;
    update_funding(&mut base).await.unwrap();
    let s2 = lp_position(&mut base, &l2.lp()).await.shares;
    request(&mut base, &l2, s2).await.unwrap();
    set_time(&mut base, FRIDAY_CLOSE + 68 * HOUR).await;
    update_funding(&mut base).await.unwrap();
    let nonce = next_nonce(&mut base, &l2.key()).await;
    let c = commit_claim_ix(&base, &l2.key(), nonce);
    let (result, claim_commit_units) = simulate(&mut base.ctx, &[c.clone()], &[&l2.kp]).await;
    result.unwrap();
    send(&mut base.ctx, &[c], &[&l2.kp]).await.unwrap();
    let order = order_pda(&l2.key(), &base.market, nonce);
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    let e = execute_lp_ix(&base, &l2.key(), order, &o, update, false);
    let (result, claim_exec_units) = simulate(&mut base.ctx, &[e.clone()], &[&l2.kp]).await;
    result.unwrap();
    outcome_in(&execute_lp_at_logs(&mut base, &t2, order).await).filled();
    if is_sbf() {
        assert!(seed_units < 100_000, "lp_deposit (the seed) used {} CU", seed_units);
        assert!(deposit_commit_units < 100_000, "commit_lp_deposit used {} CU", deposit_commit_units);
        assert!(deposit_exec_units < 100_000, "execute_lp_order (deposit) used {} CU", deposit_exec_units);
        assert!(claim_commit_units < 100_000, "commit_lp_withdraw used {} CU", claim_commit_units);
        assert!(claim_exec_units < 100_000, "execute_lp_order (claim) used {} CU", claim_exec_units);
    }
    println!(
        "lp_deposit (seed) {} CU, commit_lp_deposit {} CU, execute_lp_order deposit {} CU, commit_lp_withdraw {} CU, execute_lp_order claim {} CU",
        seed_units, deposit_commit_units, deposit_exec_units, claim_commit_units, claim_exec_units
    );
}

// ---------------------------------------------------------------------------
// First-depositor capture (§9.1, red-team F14)
// ---------------------------------------------------------------------------

/// The classic share-inflation attack does not work: the first deposit
/// locks `LP_DEAD_SHARES`, tokens sent straight to the vault are not LP cash
/// (NAV ignores them), and a donation is shared by the dead shares and every
/// later depositor's fair mint, so the attacker's 1 share captures nothing.
#[tokio::test]
async fn first_deposit_capture_is_prevented() {
    let mut base = start_seeded(ProgramTest::default(), PoolParams::neutral(), 0).await;
    let attacker = lp(&mut base, 20_000 * USDC).await;
    // The smallest first deposit: 1 share of its own, LP_DEAD_SHARES locked
    lp_deposit(&mut base, &attacker, LP_DEAD_SHARES + 1, 0).await.unwrap();
    assert_eq!(lp_position(&mut base, &attacker).await.shares, 1);
    // Inflate by sending tokens straight to the vault: not cash, NAV unchanged
    let vt = base.vault_token;
    let t = spl_token::instruction::transfer(&spl_token::ID, &attacker.tokens, &vt, &attacker.key(), &[], 10_000 * USDC).unwrap();
    send(&mut base.ctx, &[t], &[&attacker.kp]).await.unwrap();
    assert_eq!(pool(&mut base).await.cash, LP_DEAD_SHARES + 1);
    // The victim mints at NAV_mint = cash + 1: floor(1e9·(1e6+1)/(1e6+2))
    let victim = lp(&mut base, 1_000 * USDC).await;
    lp_deposit(&mut base, &victim, 1_000 * USDC, 0).await.unwrap();
    let vs = lp_position(&mut base, &victim).await.shares;
    assert_eq!(vs, (1_000 * USDC as u128 * (LP_DEAD_SHARES + 1) as u128 / (LP_DEAD_SHARES + 2) as u128) as u64);
    lp_request(&mut base, &victim, vs).await.unwrap();
    assert!(lp_position(&mut base, &victim).await.requested_value + 2 >= 1_000 * USDC);
    lp_cancel(&mut base, &victim).await.unwrap();
    // A real donation goes to all shares pro rata; the attacker's one share
    // is worth a few units of it
    donate(&mut base, &attacker.kp, attacker.tokens, 9_000 * USDC).await.unwrap();
    let t = now(&mut base).await;
    set_time(&mut base, t + 1).await; // vested
    lp_request(&mut base, &attacker, 1).await.unwrap();
    assert!(lp_position(&mut base, &attacker).await.requested_value <= 20);
    lp_request(&mut base, &victim, vs).await.unwrap();
    // The victim holds ~99.9% of the shares: its $1,000 and ~$8,991 of the gift
    assert!(lp_position(&mut base, &victim).await.requested_value > 9_900 * USDC);
}
