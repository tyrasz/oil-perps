//! LP orders (docs/lp-pool.md D57 (8)) end to end on the shared harness:
//! commit_lp_deposit, commit_lp_withdraw, execute_lp_order and
//! cancel_expired_lp.
//!
//! - the LP's UserAccount carries the order: a deposit reserves `amount +
//!   keeper_fee` of its free balance, a claim `min(keeper_fee, free
//!   balance)`, and a claim's payout is credited to the free balance, so
//!   nothing the LP does to its wallet can make execution revert;
//! - a deposit mints at `NAV_mint` at the update whose window holds t*; a
//!   claim pays the lower of the redeem value at t* and the requested
//!   value; the gates are judged at t*, the claim window at the commit;
//! - execution is total: a deposit that misses is refunded in full, a claim
//!   that misses keeps its request; the keeper fee is charged on fills
//!   only;
//! - a pending claim locks its request (lp_cancel_withdrawal, lp_withdraw
//!   and a second claim refuse it), and only that claim's execution or
//!   cancellation clears the marker;
//! - the seed deposit stays immediate (D11); a later deposit may go
//!   two-step, where `min_shares_out` catches a donation made between the
//!   commit and the execution;
//! - milestone 9's toggle: an LP's withdrawal request around the execution
//!   of its own open order changes nothing (cap option A);
//! - the pool-params rule: both LP commits apply a due proposal or refuse
//!   one due before their deadline, so apply_pool_params cannot land
//!   between an LP commit and its execution; a feed rotation due before the
//!   deadline refuses them too;
//! - pending bad debt: the commits write off what is due and refuse while
//!   any is left, and execution writes off what is due first, so nobody can
//!   choose an LP order's outcome by clearing bad debt before it.
//!
//! The harness's bucket watcher checks after every transaction that each
//! user's `reserved_collateral` is the sum of its live orders' reserves,
//! the LP kinds included, and that `free_collateral` and the buckets stay
//! exact (support/market_env.rs).

use crate::support::*;
use anchor_lang::error::ErrorCode as AnchorError;
use perps_core::errors::PerpsError;
use perps_core::events::{BadDebtWrittenOff, LpDeposited, LpWithdrawn, OrderCancelled, OrderCommitted, PoolParamsApplied};
use perps_core::instructions::update_funding::apply_funding;
use perps_core::instructions::MarketConfigParams;
use perps_core::pool_math;
use perps_core::state::{
    pool_view_with, LpPool, LpPosition, OrderKind, Peak, PendingOrder, PoolParams, Position, DEFAULT_KEEPER_FEE,
    EXEC_GRACE_SECS, LP_DEAD_SHARES,
};

const KEEPER_FEE: u64 = DEFAULT_KEEPER_FEE;
const DELAY: i64 = 3;
const WINDOW: i64 = 30;
const LONG: u8 = 0;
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

/// floor(a·b/c) in u128.
fn mul_div(a: u64, b: u64, c: u64) -> u64 {
    (a as u128 * b as u128 / c as u128) as u64
}

// ---------------------------------------------------------------------------
// Harness: LPs with a UserAccount, and the four instructions
// ---------------------------------------------------------------------------

/// An LP with a UserAccount in the market (D57 (8)): LP orders reserve from
/// and pay into its free balance.
struct LpUser {
    kp: Keypair,
    tokens: Pubkey,
    user: Pubkey,
    position: Pubkey,
}

impl LpUser {
    fn key(&self) -> Pubkey {
        self.kp.pubkey()
    }

    fn lp(&self) -> Lp {
        Lp { kp: self.kp.insecure_clone(), tokens: self.tokens, position: self.position }
    }

    fn trader(&self) -> Trader {
        Trader { kp: self.kp.insecure_clone(), tokens: self.tokens, user: self.user }
    }
}

fn init_user_ix(base: &Base, owner: &Pubkey) -> Instruction {
    let accounts = perps_core::accounts::InitializeUser {
        owner: *owner, market: base.market, user_account: user_pda(owner, &base.market), system_program: system_program::ID,
    };
    ix(perps_core::ID, accounts, perps_core::instruction::InitializeUser {})
}

fn update_funding_ix(base: &Base) -> Instruction {
    let accounts = perps_core::accounts::UpdateFunding { keeper: base.ctx.payer.pubkey(), market: base.market, pyth_price_feed: base.oracle };
    ix(perps_core::ID, accounts, perps_core::instruction::UpdateFunding {})
}

/// Send `ixs`, preceded by an update_funding crank when funding is not
/// current (the immediate LP flows require it, §8).
async fn send_current(base: &mut Base, ixs: &[Instruction], signer: &Keypair) -> Result<(), BanksClientError> {
    let t = now(base).await;
    let mut all = Vec::new();
    if !market(base).await.funding_current(t) {
        all.push(update_funding_ix(base));
    }
    all.extend_from_slice(ixs);
    send(&mut base.ctx, &all, &[signer]).await
}

/// A wallet with an LpPosition and a UserAccount: `pooled` deposited into
/// the pool through the immediate lp_deposit, `free` deposited as free
/// collateral, nothing left in the wallet.
async fn lp_user(base: &mut Base, pooled: u64, free: u64) -> LpUser {
    let kp = funded_keypair(base).await;
    let tokens = token_account(base, &kp.pubkey(), pooled + free).await;
    let position = lp_position_pda(&base.lp_pool, &kp.pubkey(), 0);
    let init = ix(perps_core::ID, perps_core::accounts::InitLpPosition {
        owner: kp.pubkey(), lp_pool: base.lp_pool, lp_position: position, system_program: system_program::ID,
    }, perps_core::instruction::InitLpPosition { class: 0 });
    let u = LpUser { user: user_pda(&kp.pubkey(), &base.market), kp, tokens, position };
    let iu = init_user_ix(base, &u.key());
    send(&mut base.ctx, &[init, iu], &[&u.kp]).await.unwrap();
    if pooled > 0 {
        let d = lp_deposit_ix(base, &u.lp(), pooled, 0);
        send_current(base, &[d], &u.kp).await.unwrap();
    }
    if free > 0 {
        deposit(base, &u.trader(), free).await.unwrap();
    }
    u
}

/// The protocol's seed LP (the admin) with a UserAccount holding `free`.
async fn seed_user(base: &mut Base, free: u64) -> LpUser {
    let kp = base.seed_lp.kp.insecure_clone();
    let u = LpUser { user: user_pda(&kp.pubkey(), &base.market), tokens: base.seed_lp.tokens, position: base.seed_lp.position, kp };
    let iu = init_user_ix(base, &u.key());
    send(&mut base.ctx, &[iu], &[&u.kp]).await.unwrap();
    if free > 0 {
        mint_to(base, u.tokens, free).await;
        deposit(base, &u.trader(), free).await.unwrap();
    }
    u
}

async fn request(base: &mut Base, u: &LpUser, shares: u64) -> Result<(), BanksClientError> {
    let r = lp_request_ix(base, &u.lp(), shares);
    send_current(base, &[r], &u.kp).await
}

fn lp_cancel_ix(base: &Base, u: &LpUser) -> Instruction {
    ix(perps_core::ID, perps_core::accounts::LpCancelWithdrawal {
        owner: u.key(), lp_pool: base.lp_pool, lp_position: u.position,
    }, perps_core::instruction::LpCancelWithdrawal {})
}

async fn cancel_request(base: &mut Base, u: &LpUser) -> Result<(), BanksClientError> {
    let c = lp_cancel_ix(base, u);
    send(&mut base.ctx, &[c], &[&u.kp]).await
}

fn commit_deposit_ix(base: &Base, owner: &Pubkey, nonce: u64, amount: u64, min_shares_out: u64) -> Instruction {
    ix(perps_core::ID, perps_core::accounts::CommitLpDeposit {
        owner: *owner, user_account: user_pda(owner, &base.market), market: base.market, lp_pool: base.lp_pool,
        lp_position: lp_position_pda(&base.lp_pool, owner, 0), pyth_price_feed: base.oracle,
        order: order_pda(owner, &base.market, nonce), system_program: system_program::ID,
    }, perps_core::instruction::CommitLpDeposit { nonce, amount, min_shares_out })
}

fn commit_claim_ix(base: &Base, owner: &Pubkey, nonce: u64) -> Instruction {
    ix(perps_core::ID, perps_core::accounts::CommitLpWithdraw {
        owner: *owner, user_account: user_pda(owner, &base.market), market: base.market, lp_pool: base.lp_pool,
        lp_position: lp_position_pda(&base.lp_pool, owner, 0), pyth_price_feed: base.oracle,
        order: order_pda(owner, &base.market, nonce), system_program: system_program::ID,
    }, perps_core::instruction::CommitLpWithdraw { nonce })
}

/// execute_lp_order of `o` (at `order`) by `executor`, reading
/// `price_update`; `keeper_fee` passes the executor's UserAccount.
fn execute_lp_ix(base: &Base, executor: &Pubkey, order: Pubkey, o: &PendingOrder, price_update: Pubkey, keeper_fee: bool) -> Instruction {
    ix(perps_core::ID, perps_core::accounts::ExecuteLpOrder {
        executor: *executor, owner: o.owner, user_account: user_pda(&o.owner, &base.market), market: base.market,
        lp_pool: base.lp_pool, lp_position: o.position, order, price_update,
        keeper_fee_account: keeper_fee.then(|| user_pda(executor, &base.market)),
    }, perps_core::instruction::ExecuteLpOrder {})
}

fn cancel_lp_ix(base: &Base, signer: &Pubkey, order: Pubkey, o: &PendingOrder) -> Instruction {
    ix(perps_core::ID, perps_core::accounts::CancelExpiredLp {
        signer: *signer, owner: o.owner, user_account: user_pda(&o.owner, &base.market), market: base.market,
        lp_position: o.position, order,
    }, perps_core::instruction::CancelExpiredLp {})
}

async fn commit_deposit(base: &mut Base, u: &LpUser, amount: u64, min_shares_out: u64) -> Result<Pubkey, BanksClientError> {
    let nonce = next_nonce(base, &u.key()).await;
    let ix = commit_deposit_ix(base, &u.key(), nonce, amount, min_shares_out);
    send(&mut base.ctx, &[ix], &[&u.kp]).await?;
    Ok(order_pda(&u.key(), &base.market, nonce))
}

async fn commit_claim(base: &mut Base, u: &LpUser) -> Result<Pubkey, BanksClientError> {
    let nonce = next_nonce(base, &u.key()).await;
    let ix = commit_claim_ix(base, &u.key(), nonce);
    send(&mut base.ctx, &[ix], &[&u.kp]).await?;
    Ok(order_pda(&u.key(), &base.market, nonce))
}

/// The pinned account as `o`'s qualifying update (prev = t* − 1, publish =
/// t*) at `dollars`; the clock stays.
async fn qualify_at(base: &mut Base, o: &PendingOrder, dollars: f64) {
    let view = update_view(OIL_FEED_ID, pyth_dollars(dollars), 0, -8, o.target_time, o.target_time - 1);
    set_feed(base, view.to_bytes(), PYTH_PROGRAM).await;
}

/// Execute an LP order as `keeper` at its target time: the clock to t*,
/// the pinned account restamped as the qualifying update at its price, the
/// keeper's UserAccount for the fee unless the keeper is the owner.
async fn execute_lp_at(base: &mut Base, keeper: &Trader, order: Pubkey) -> Outcome {
    outcome_in(&execute_lp_at_logs(base, keeper, order).await)
}

async fn execute_lp_at_logs(base: &mut Base, keeper: &Trader, order: Pubkey) -> Vec<String> {
    let o = load_order(base, order).await;
    set_clock(base, o.target_time).await;
    let update = qualifying_update(base, &o).await;
    let ix = execute_lp_ix(base, &keeper.key(), order, &o, update, keeper.key() != o.owner);
    send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()
}

/// Execute with what the pinned account holds, at the clock as it is.
async fn execute_lp_now(base: &mut Base, keeper: &Trader, order: Pubkey) -> Result<Outcome, BanksClientError> {
    let o = load_order(base, order).await;
    let ix = execute_lp_ix(base, &keeper.key(), order, &o, base.oracle, keeper.key() != o.owner);
    Ok(outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await?))
}

async fn cancel_lp(base: &mut Base, signer: &Trader, order: Pubkey) -> Result<Outcome, BanksClientError> {
    let o = load_order(base, order).await;
    let ix = cancel_lp_ix(base, &signer.key(), order, &o);
    Ok(outcome_in(&send_logs(&mut base.ctx, &[ix], &[&signer.kp]).await?))
}

async fn balance(base: &mut Base, owner: &Pubkey) -> u64 {
    user(base, owner).await.collateral_balance
}

async fn lp_pos(base: &mut Base, u: &LpUser) -> LpPosition {
    load(base, u.position).await
}

async fn order_rent(base: &mut Base) -> u64 {
    base.ctx.banks_client.get_rent().await.unwrap().minimum_balance(PendingOrder::LEN)
}

/// The request fields a claim that misses must leave as they were.
fn request_of(p: &LpPosition) -> (u64, u64, u64, i64, i64, u32) {
    (p.shares, p.pending_shares, p.requested_value, p.requested_at, p.unlock_at, p.claim_window_secs)
}

// ---------------------------------------------------------------------------
// Deposits
// ---------------------------------------------------------------------------

/// Commit reserves `amount + keeper_fee` and leaves the pool alone; the
/// execution mints `floor(amount·lp_shares / NAV_mint)` at the rule price
/// (the qualifying update at t*), not at the pinned price of the commit;
/// updates published before t* or after the first one at or past it are
/// refused.
#[tokio::test]
async fn commit_then_execute_deposit_at_the_rule_price() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    // bob long 1,000 at $75, so NAV_mint moves with the price
    let bob = trader(&mut base, 100_000 * USDC).await;
    open(&mut base, &bob, LONG, 1_000, 10).await.unwrap();
    let alice = lp_user(&mut base, 0, 10_000 * USDC).await;
    let amount = 5_000 * USDC;
    let reserved = amount + KEEPER_FEE;
    let t_c = now(&mut base).await;
    let pool0 = pool(&mut base).await;
    let lamports0 = lamports(&mut base, alice.key()).await;

    let order = order_pda(&alice.key(), &base.market, 1);
    let c = commit_deposit_ix(&base, &alice.key(), 1, amount, 0);
    let ev: Vec<OrderCommitted> = send_events(&mut base.ctx, &[c], &[&alice.kp]).await.unwrap();
    let o = load_order(&mut base, order).await;
    let m = market(&mut base).await;
    assert_eq!((o.owner, o.market, o.kind, o.nonce, o.position), (alice.key(), base.market, OrderKind::LpDeposit, 1, alice.position));
    assert_eq!((o.size, o.reserved, o.keeper_fee, o.min_shares_out), (amount, reserved, KEEPER_FEE, 0));
    assert_eq!((o.anchor_publish_time, o.committed_at, o.target_time), (t_c, t_c, t_c + DELAY));
    assert_eq!(o.exec_deadline, t_c + DELAY + WINDOW + EXEC_GRACE_SECS);
    assert_eq!((o.feed_id, o.oracle_program), (m.pyth_feed_id, m.oracle_program));
    assert_eq!((o.leverage, o.acceptable_price, o.max_collateral, o.skew_scale, o.peak()), (0, 0, 0, 0, Peak::default()));
    assert_eq!(ev.len(), 1);
    let e = &ev[0];
    assert_eq!((e.order, e.owner, e.position, e.nonce, e.kind, e.size), (order, alice.key(), alice.position, 1, 2, amount));
    assert_eq!((e.min_shares_out, e.reserved, e.keeper_fee), (0, reserved, KEEPER_FEE));
    assert_eq!((e.anchor_publish_time, e.committed_at, e.target_time, e.exec_deadline), (t_c, t_c, o.target_time, o.exec_deadline));

    // The reserve left the free balance; the pool, its NAV and the LP's
    // shares do not move until the execution
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.collateral_balance, u.reserved_collateral, u.order_nonce), (10_000 * USDC - reserved, reserved, 1));
    let p = pool(&mut base).await;
    assert_eq!((p.cash, p.lp_shares, p.free_collateral, p.nps_peak), (pool0.cash, pool0.lp_shares, pool0.free_collateral, pool0.nps_peak));
    assert_eq!(lp_pos(&mut base, &alice).await.shares, 0);
    let rent = order_rent(&mut base).await;
    assert_eq!(lamports0 - lamports(&mut base, alice.key()).await, rent);

    // Updates outside the window are refused, with nothing written
    set_clock(&mut base, o.target_time).await;
    let t = o.target_time;
    for (what, prev, publish) in [("an earlier update", t - 2, t - 1), ("a later update", t, t + 1)] {
        let view = update_view(OIL_FEED_ID, pyth_dollars(74.0), 0, -8, publish, prev);
        set_feed(&mut base, view.to_bytes(), PYTH_PROGRAM).await;
        let r = execute_lp_now(&mut base, &keeper, order).await.map(|_| ());
        assert_eq!(custom_error(r), perr(PerpsError::PriceOutsideOrderWindow), "{}", what);
    }
    assert_eq!(load_order(&mut base, order).await.reserved, reserved);

    // The rule price, $74: bob is down $1,000, so NAV_mint is $1,000 higher
    // than at the commit's $75 and the deposit gets fewer shares
    qualify_at(&mut base, &o, 74.0).await;
    let v = pool_view_at(&mut base, usd(74.0)).await;
    let v75 = pool_view_at(&mut base, usd(75.0)).await;
    assert_eq!(v.nav_mint, v75.nav_mint + 1_000 * USDC as i128);
    let shares = mul_div(amount, pool0.lp_shares, v.nav_mint as u64);
    assert!(shares < mul_div(amount, pool0.lp_shares, v75.nav_mint as u64));
    let lamports1 = lamports(&mut base, alice.key()).await;
    let logs = execute_lp_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    assert_eq!((e.order, e.owner, e.position, e.nonce, e.kind, e.executor), (order, alice.key(), alice.position, 1, 2, keeper.key()));
    assert_eq!((e.target_time, e.publish_time, e.prev_publish_time), (t, t, t - 1));
    assert_eq!((e.oracle_price, e.conf, e.fill_price, e.exec_price), (usd(74.0), 0, usd(74.0), usd(74.0)));
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, 0));
    let dep: Vec<LpDeposited> = events_in(&logs);
    assert_eq!(dep.len(), 1);
    assert_eq!((dep[0].owner, dep[0].amount, dep[0].shares, dep[0].nav_mint, dep[0].lp_shares), (alice.key(), amount, shares, v.nav_mint, pool0.lp_shares + shares));

    // The amount moved from the reserve into LP cash; the shares are minted
    let p = pool(&mut base).await;
    assert_eq!((p.cash, p.lp_shares, p.free_collateral), (pool0.cash + amount, pool0.lp_shares + shares, pool0.free_collateral - amount));
    let pos = lp_pos(&mut base, &alice).await;
    assert_eq!((pos.shares, pos.deposited_cum), (shares, amount));
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.collateral_balance, u.reserved_collateral), (10_000 * USDC - reserved, 0));
    assert_eq!(balance(&mut base, &keeper.key()).await, KEEPER_FEE);
    assert!(!exists(&mut base, order).await);
    assert_eq!(lamports(&mut base, alice.key()).await - lamports1, rent);
    assert_buckets(&mut base).await;
}

/// Every way a deposit can fail at t* resolves the order with the whole
/// reserve back and no fee: a pause or a settlement since the commit
/// (cancelled, price-free), the reopen quiet time at t* (the admin moved
/// the market to CME hours after the commit), ADL pending, an insolvent
/// pool at the rule price, `max_pool_cash` and `min_shares_out` (not
/// filled).
#[tokio::test]
async fn deposit_outcomes_are_total() {
    let cases = ["paused", "settled", "quiet time at t*", "ADL pending", "insolvent at t*", "max_pool_cash", "min_shares_out"];
    for case in cases {
        let params = PoolParams { lp_reopen_quiet_secs: 1_800, ..PoolParams::neutral() };
        let mut base = start_with(ProgramTest::default(), params).await;
        let (admin, guardian) = (base.admin.insecure_clone(), base.guardian.insecure_clone());
        let keeper = trader(&mut base, 0).await;
        if case == "insolvent at t*" {
            let bob = trader(&mut base, 200_000 * USDC).await;
            open(&mut base, &bob, LONG, 20_000, 10).await.unwrap();
        }
        if case == "quiet time at t*" {
            // Always open: no quiet time at the commit
            set_time(&mut base, SUNDAY_OPEN + 600).await;
        }
        let alice = lp_user(&mut base, 0, 2_000 * USDC).await;
        let amount = 1_000 * USDC;
        let p0 = pool(&mut base).await;
        let slack = 2 * p0.open_positions + 1;
        let expected = mul_div(amount, p0.lp_shares, p0.cash + slack);
        let min_out = if case == "min_shares_out" { expected + 1 } else { 0 };
        let order = commit_deposit(&mut base, &alice, amount, min_out).await.unwrap();
        let o = load_order(&mut base, order).await;
        let mut price = OIL_PRICE;
        match case {
            "paused" => pause(&mut base, &guardian).await.unwrap(),
            "settled" => settle(&mut base, usd(75.0)).await.unwrap(),
            "quiet time at t*" => configure(&mut base, cme_config()).await.unwrap(),
            // Booked after the commit, so no write-off is due before the
            // deadline (lp_orders_cannot_be_flipped_by_clearing_bad_debt)
            "ADL pending" => {
                let (lp_pool, t) = (base.lp_pool, now(&mut base).await);
                patch::<LpPool>(&mut base, lp_pool, |p| {
                    p.pending_bad_debt_short = 1;
                    p.pending_since_short = t;
                })
                .await;
            }
            // bob is up $1.5M at $150, more than the pool's cash
            "insolvent at t*" => price = 150.0,
            "max_pool_cash" => set_max_pool_cash(&mut base, &admin, p0.cash + slack + amount - 1).await.unwrap(),
            _ => {}
        }
        qualify_at(&mut base, &o, price).await;
        let refund = match execute_lp_at(&mut base, &keeper, order).await {
            Outcome::Cancelled(e) => {
                let cause = if case == "paused" { OrderCancelled::CAUSE_PAUSED } else { OrderCancelled::CAUSE_SETTLED };
                assert_eq!((e.cause, e.kind, e.by), (cause, 2, keeper.key()), "{}", case);
                e.refund
            }
            Outcome::NotFilled(e) => {
                let reason = match case {
                    "quiet time at t*" => PerpsError::LpFlowWindowClosed,
                    "ADL pending" => PerpsError::PoolAdlPending,
                    "insolvent at t*" => PerpsError::PoolInsolvent,
                    "max_pool_cash" => PerpsError::PoolCashCapExceeded,
                    _ => PerpsError::SlippageExceeded,
                };
                assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.kind), (perr(reason), false, 0, 2), "{}", case);
                assert_eq!(e.oracle_price, usd(price), "{}", case);
                e.refund
            }
            Outcome::Filled(_) => panic!("{}: filled", case),
        };
        assert_eq!(refund, o.reserved, "{}", case);
        let u = user(&mut base, &alice.key()).await;
        assert_eq!((u.collateral_balance, u.reserved_collateral), (2_000 * USDC, 0), "{}", case);
        assert_eq!(balance(&mut base, &keeper.key()).await, 0, "{}", case);
        assert_eq!(lp_pos(&mut base, &alice).await.shares, 0, "{}", case);
        let p = pool(&mut base).await;
        assert_eq!((p.cash, p.lp_shares), (p0.cash, p0.lp_shares), "{}", case);
        assert!(!exists(&mut base, order).await, "{}", case);
        assert_buckets(&mut base).await;
    }
}

/// The seed stays lp_deposit's, minted 1:1 in the bootstrap transaction
/// (D11): commit_lp_deposit refuses a pool with no LPs. Later deposits may
/// go two-step and mint as the immediate path does. The first-depositor
/// capture fails here too: tokens sent to the vault are not cash, and a
/// donation between a victim's commit and its execution is caught by the
/// victim's `min_shares_out`, with the whole reserve back.
#[tokio::test]
async fn seed_stays_immediate() {
    // first_deposit_locks_the_dead_shares, two-step after the seed
    let mut base = start_seeded(ProgramTest::default(), PoolParams::neutral(), 0).await;
    let keeper = trader(&mut base, 0).await;
    let seed = seed_user(&mut base, 10 * USDC).await;
    assert_eq!(pool(&mut base).await.lp_shares, 0);
    assert_eq!(custom_error(commit_deposit(&mut base, &seed, 5 * USDC, 0).await.map(|_| ())), perr(PerpsError::PoolHasNoLps));
    lp_deposit(&mut base, &seed.lp(), 5 * USDC, 4 * USDC).await.unwrap();
    let pl = pool(&mut base).await;
    assert_eq!((pl.lp_shares, pl.cash), (5 * USDC, 5 * USDC));
    assert_eq!(lp_pos(&mut base, &seed).await.shares, 5 * USDC - LP_DEAD_SHARES);
    // NAV_mint = cash + 1: floor(3e6·5e6 / (5e6 + 1)), as lp_deposit mints it
    let l2 = lp_user(&mut base, 0, 4 * USDC).await;
    let order = commit_deposit(&mut base, &l2, 3 * USDC, 2_999_999).await.unwrap();
    let e = execute_lp_at(&mut base, &keeper, order).await.filled();
    assert_eq!(e.refund, 0);
    assert_eq!(lp_pos(&mut base, &l2).await.shares, 2_999_999);
    assert_eq!(pool(&mut base).await.lp_shares, 5 * USDC + 2_999_999);
    assert_buckets(&mut base).await;

    // first_deposit_capture_is_prevented, with the victim's deposit two-step
    let mut base = start_seeded(ProgramTest::default(), PoolParams::neutral(), 0).await;
    let keeper = trader(&mut base, 0).await;
    let attacker = lp(&mut base, 20_000 * USDC).await;
    lp_deposit(&mut base, &attacker, LP_DEAD_SHARES + 1, 0).await.unwrap();
    assert_eq!(lp_position(&mut base, &attacker).await.shares, 1);
    // Tokens sent straight to the vault are not cash: NAV is unchanged
    let vt = base.vault_token;
    let t = spl_token::instruction::transfer(&spl_token::ID, &attacker.tokens, &vt, &attacker.key(), &[], 10_000 * USDC).unwrap();
    send(&mut base.ctx, &[t], &[&attacker.kp]).await.unwrap();
    assert_eq!(pool(&mut base).await.cash, LP_DEAD_SHARES + 1);
    // The victim bounds its mint at the NAV it sees: floor(1e9·(1e6+1)/(1e6+2))
    let victim = lp_user(&mut base, 0, 2_000 * USDC).await;
    let fair = (1_000 * USDC as u128 * (LP_DEAD_SHARES + 1) as u128 / (LP_DEAD_SHARES + 2) as u128) as u64;
    let order = commit_deposit(&mut base, &victim, 1_000 * USDC, fair).await.unwrap();
    // Between the commit and the execution the attacker donates: NAV_mint
    // jumps by $9,000 and the victim's shares would fall ~9,000-fold
    donate(&mut base, &attacker.kp, attacker.tokens, 9_000 * USDC).await.unwrap();
    let e = execute_lp_at(&mut base, &keeper, order).await.not_filled();
    assert_eq!((e.reason, e.keeper_fee, e.refund), (perr(PerpsError::SlippageExceeded), 0, 1_000 * USDC + KEEPER_FEE));
    assert_eq!(balance(&mut base, &victim.key()).await, 2_000 * USDC);
    assert_eq!(lp_pos(&mut base, &victim).await.shares, 0);
    // The gift went to the shares that existed, the attacker's one and the
    // dead ones; nothing of the victim's
    let p = pool(&mut base).await;
    assert_eq!((p.cash, p.lp_shares), (LP_DEAD_SHARES + 1 + 9_000 * USDC, LP_DEAD_SHARES + 1));
    // The buckets are exact but for the tokens sent straight to the vault
    let m = market(&mut base).await;
    assert_eq!(vault_token_balance(&mut base).await as u128, perps_core::state::bucket_total(&p, &m) + 10_000 * USDC as u128);
}

// ---------------------------------------------------------------------------
// Claims
// ---------------------------------------------------------------------------

/// A claim commits only on a matured request inside its claim window, both
/// judged at the commit (D38), and executes after the window lapses. It
/// pays the redeem value at t* (here equal to the request's), credited to
/// the free balance. The keeper fee comes from the claim's reserve first,
/// the rest from the payout; a lapsed request can be cancelled and
/// requested again.
#[tokio::test]
async fn claims_commit_inside_the_window_and_pay_into_collateral() {
    let p = PoolParams { withdrawal_delay_secs: DAY as u32, withdrawal_claim_window_secs: DAY as u32, ..PoolParams::neutral() };
    let mut base = start_with(ProgramTest::default(), p).await;
    configure(&mut base, cme_config()).await.unwrap();
    let keeper = trader(&mut base, 0).await;
    // a holds a full keeper fee in free collateral, b nothing
    let a = lp_user(&mut base, 1_000 * USDC, USDC).await;
    let b = lp_user(&mut base, 1_000 * USDC, 0).await;
    let (sa, sb) = (lp_pos(&mut base, &a).await.shares, lp_pos(&mut base, &b).await.shares);

    // Requested Thursday noon: unlock Friday noon. A day of open time is
    // Fri 12:00-17:00 (5 h) plus Sun 18:00 - Mon 13:00 (19 h)
    set_time(&mut base, THURSDAY_NOON).await;
    request(&mut base, &a, sa).await.unwrap();
    request(&mut base, &b, sb).await.unwrap();
    let requested = lp_pos(&mut base, &a).await.requested_value;
    set_time(&mut base, THURSDAY_NOON + DAY - 1).await;
    assert_eq!(custom_error(commit_claim(&mut base, &a).await.map(|_| ())), perr(PerpsError::WithdrawalDelayNotElapsed));

    // The last second inside the window commits; t* is after it
    let monday_1pm = FRIDAY_CLOSE + 68 * HOUR;
    set_time(&mut base, monday_1pm).await;
    let order = commit_claim(&mut base, &a).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!((o.kind, o.size, o.position, o.reserved, o.keeper_fee), (OrderKind::LpWithdraw, sa, a.position, KEEPER_FEE, KEEPER_FEE));
    assert_eq!(o.target_time, monday_1pm + DELAY);
    let pos = lp_pos(&mut base, &a).await;
    assert_eq!(pos.claim_nonce, o.nonce);
    assert_eq!(user(&mut base, &a.key()).await.reserved_collateral, KEEPER_FEE);
    set_time(&mut base, monday_1pm + 1).await;
    assert_eq!(custom_error(commit_claim(&mut base, &b).await.map(|_| ())), perr(PerpsError::WithdrawalExpired));

    // Executed past the window, funding cranked to t* inline (stale since
    // Thursday)
    let pool0 = pool(&mut base).await;
    let logs = execute_lp_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    let w: Vec<LpWithdrawn> = events_in(&logs);
    assert_eq!(w.len(), 1);
    assert_eq!((w[0].owner, w[0].shares, w[0].value, w[0].lp_shares), (a.key(), sa, requested, pool0.lp_shares - sa));
    assert_eq!((e.kind, e.oracle_price, e.keeper_fee, e.refund), (3, usd(OIL_PRICE), KEEPER_FEE, 0));
    let m = market(&mut base).await;
    assert_eq!(m.last_funding_time, o.target_time);
    // The value into free collateral; the fee came out of the reserve
    let u = user(&mut base, &a.key()).await;
    assert_eq!((u.collateral_balance, u.reserved_collateral), (USDC - KEEPER_FEE + requested, 0));
    let pos = lp_pos(&mut base, &a).await;
    assert_eq!((pos.shares, pos.pending_shares, pos.requested_value, pos.unlock_at, pos.claim_nonce, pos.withdrawn_cum), (0, 0, 0, 0, 0, requested));
    let p = pool(&mut base).await;
    assert_eq!((p.cash, p.lp_shares, p.pending_withdraw_shares), (pool0.cash - requested, pool0.lp_shares - sa, pool0.pending_withdraw_shares - sa));
    assert_eq!(p.free_collateral, pool0.free_collateral + requested);
    assert_eq!(balance(&mut base, &keeper.key()).await, KEEPER_FEE);

    // b's request lapsed: cancel it, request again, claim at the unlock;
    // with nothing free, the commit reserves 0 and the fee comes from the
    // payout
    cancel_request(&mut base, &b).await.unwrap();
    request(&mut base, &b, sb).await.unwrap();
    let pb = lp_pos(&mut base, &b).await;
    set_time(&mut base, pb.unlock_at).await;
    let order = commit_claim(&mut base, &b).await.unwrap();
    assert_eq!(load_order(&mut base, order).await.reserved, 0);
    let e = execute_lp_at(&mut base, &keeper, order).await.filled();
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, 0));
    assert_eq!(balance(&mut base, &b.key()).await, pb.requested_value - KEEPER_FEE);
    assert_eq!(balance(&mut base, &keeper.key()).await, 2 * KEEPER_FEE);
    assert_buckets(&mut base).await;
}

/// The claim pays `min(redeem value at t*, requested_value)`: a donation
/// during the delay is not paid out (the request's value is), and a loss
/// the rule price shows at t* is (here bob, long 10,000 at $75, is up
/// $50,000 at $80 when the pinned price still says $75). An owner executing
/// their own claim pays no fee.
#[tokio::test]
async fn claims_pay_the_lower_of_the_request_and_the_rule_price() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 100_000 * USDC).await;
    open(&mut base, &bob, LONG, 10_000, 10).await.unwrap();
    let donor = funded_keypair(&mut base).await;
    let donor_tokens = token_account(&mut base, &donor.pubkey(), 100_000 * USDC).await;
    let c = lp_user(&mut base, 1_000_000 * USDC, 0).await;
    let d = lp_user(&mut base, 1_000_000 * USDC, 0).await;

    // NAV rises during the delay: the request's value is paid, not more
    let sc = lp_pos(&mut base, &c).await.shares;
    request(&mut base, &c, sc).await.unwrap();
    let requested = lp_pos(&mut base, &c).await.requested_value;
    donate(&mut base, &donor, donor_tokens, 100_000 * USDC).await.unwrap();
    let t = now(&mut base).await;
    set_time(&mut base, t + 1).await; // vested
    let order = commit_claim(&mut base, &c).await.unwrap();
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let v = pool_view_at(&mut base, usd(75.0)).await;
    let p = pool(&mut base).await;
    assert!(pool_math::redeem_value(sc, p.lp_shares, v.nav_redeem) > requested);
    let e = execute_lp_at(&mut base, &c.trader(), order).await.filled();
    assert_eq!((e.executor, e.keeper_fee, e.refund), (c.key(), 0, 0));
    assert_eq!(balance(&mut base, &c.key()).await, requested);

    // NAV falls at the rule price: the loss at t* is paid
    let sd = lp_pos(&mut base, &d).await.shares;
    request(&mut base, &d, sd).await.unwrap();
    let requested = lp_pos(&mut base, &d).await.requested_value;
    let order = commit_claim(&mut base, &d).await.unwrap();
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    qualify_at(&mut base, &o, 80.0).await;
    let v = pool_view_at(&mut base, usd(80.0)).await;
    let p = pool(&mut base).await;
    let value = pool_math::redeem_value(sd, p.lp_shares, v.nav_redeem);
    assert!(value < requested, "{} {}", value, requested);
    let logs = execute_lp_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    assert_eq!((e.oracle_price, e.keeper_fee, e.refund), (usd(80.0), KEEPER_FEE, 0));
    let w: Vec<LpWithdrawn> = events_in(&logs);
    assert_eq!((w[0].value, w[0].nav_redeem), (value, v.nav_redeem));
    assert_eq!(balance(&mut base, &d.key()).await, value - KEEPER_FEE);
    assert_buckets(&mut base).await;
}

/// A claim that misses at t* keeps its request, with its claim marker
/// cleared and no fee: the pre-close window or the quiet time at t* (the
/// admin moved the market to CME hours after the commit), ADL pending, the
/// drawdown block at the rule price, cash short of the value, the hard-net
/// line (lp/mod.rs hard_net_post_check_counts_other_pending_shares) and the
/// weekend line (weekend_bound_keeps_the_capital_behind_the_net), whose
/// half-size request then fills.
#[tokio::test]
async fn claim_misses_keep_the_request() {
    let cases = ["pre-close window at t*", "quiet time at t*", "ADL pending", "drawdown", "cash", "hard net", "weekend line"];
    for case in cases {
        let params = match case {
            "pre-close window at t*" => PoolParams { weekend_cap_window_secs: DAY as u32, k_net_bps: 10_000, ..PoolParams::neutral() },
            "quiet time at t*" => PoolParams { lp_reopen_quiet_secs: 1_800, ..PoolParams::neutral() },
            "drawdown" => PoolParams { dd_withdraw_block_bps: 1_000, ..PoolParams::neutral() },
            "hard net" => PoolParams { k_net_bps: 10_000, hard_net_bps: 15_000, ..PoolParams::neutral() },
            "weekend line" => PoolParams { k_net_bps: 10_000, weekend_cap_window_secs: DAY as u32, weekend_lp_loss_bps: 1_000, ..PoolParams::neutral() },
            _ => PoolParams::neutral(),
        };
        let mut base = start_with(ProgramTest::default(), params).await;
        let keeper = trader(&mut base, 0).await;
        let bob = trader(&mut base, 200_000 * USDC).await;
        // In the cash case the seed holds the whole pool
        let pooled = if case == "cash" { 0 } else { 1_000_000 * USDC };
        let l2 = lp_user(&mut base, pooled, 0).await;
        let seed = seed_user(&mut base, 0).await;
        let mut price = OIL_PRICE;
        // The claimant, after its request
        let claimant = match case {
            "drawdown" => {
                // Pool B ≈ $2M against bob's 20,000 long
                open(&mut base, &bob, LONG, 20_000, 10).await.unwrap();
                &l2
            }
            "cash" => {
                // bob 10,000 long at $75 is down $100,000 at $65; NAV_redeem
                // counts half of it, so the seed's request is worth more
                // than the pool's cash
                open(&mut base, &bob, LONG, 10_000, 10).await.unwrap();
                set_price(&mut base, 65.0).await;
                price = 65.0;
                &seed
            }
            "hard net" | "weekend line" => {
                // 16,000 long at $75: $1.2M of net on B ≈ $2M
                open(&mut base, &bob, LONG, 16_000, 10).await.unwrap();
                if case == "hard net" { &seed } else { &l2 }
            }
            _ => &l2,
        };
        let shares = lp_pos(&mut base, claimant).await.shares;
        request(&mut base, claimant, shares).await.unwrap();
        if case == "hard net" {
            // The other LP leaves first, leaving B' ≈ $1M behind $1.2M of net
            let s2 = lp_pos(&mut base, &l2).await.shares;
            request(&mut base, &l2, s2).await.unwrap();
            let first = commit_claim(&mut base, &l2).await.unwrap();
            execute_lp_at(&mut base, &keeper, first).await.filled();
        }
        match case {
            // Always open at the commit: no W or Q yet
            "pre-close window at t*" => set_time(&mut base, FRIDAY_MORNING).await,
            "quiet time at t*" => set_time(&mut base, SUNDAY_OPEN + 600).await,
            _ => {}
        }
        if case == "cash" {
            let pos = lp_pos(&mut base, claimant).await;
            assert!(pos.requested_value > pool(&mut base).await.cash);
        }
        let order = commit_claim(&mut base, claimant).await.unwrap();
        let o = load_order(&mut base, order).await;
        let before = request_of(&lp_pos(&mut base, claimant).await);
        let pending = pool(&mut base).await.pending_withdraw_shares;
        let reason = match case {
            "pre-close window at t*" | "quiet time at t*" => {
                configure(&mut base, cme_config()).await.unwrap();
                PerpsError::LpFlowWindowClosed
            }
            "ADL pending" => {
                let (lp_pool, t) = (base.lp_pool, now(&mut base).await);
                patch::<LpPool>(&mut base, lp_pool, |p| {
                    p.pending_bad_debt_long = 1;
                    p.pending_since_long = t;
                })
                .await;
                PerpsError::PoolAdlPending
            }
            "drawdown" => {
                // bob up $300,000 at $90: NAV per share 15% under the
                // commit's peak
                price = 90.0;
                PerpsError::PoolWithdrawalsBlocked
            }
            "cash" => PerpsError::PoolCashInsufficient,
            _ => PerpsError::PoolCapWouldBreach,
        };
        qualify_at(&mut base, &o, price).await;
        let e = execute_lp_at(&mut base, &keeper, order).await.not_filled();
        assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund, e.kind), (perr(reason), false, 0, o.reserved, 3), "{}", case);
        let pos = lp_pos(&mut base, claimant).await;
        assert_eq!(request_of(&pos), before, "{}", case);
        assert_eq!(pos.claim_nonce, 0, "{}", case);
        assert_eq!(pool(&mut base).await.pending_withdraw_shares, pending, "{}", case);
        assert_eq!(user(&mut base, &claimant.key()).await.reserved_collateral, 0, "{}", case);
        assert_eq!(balance(&mut base, &keeper.key()).await, if case == "hard net" { KEEPER_FEE } else { 0 }, "{}", case);
        assert!(!exists(&mut base, order).await);

        if case == "weekend line" {
            // Half the request fits: B' ≈ $1.5M ≥ G·$1.2M/α
            cancel_request(&mut base, claimant).await.unwrap();
            request(&mut base, claimant, shares / 2).await.unwrap();
            let order = commit_claim(&mut base, claimant).await.unwrap();
            let e = execute_lp_at(&mut base, &keeper, order).await.filled();
            let value = lp_pos(&mut base, claimant).await.withdrawn_cum;
            assert!(value > 400_000 * USDC, "{}", value);
            assert_eq!(balance(&mut base, &claimant.key()).await, value - e.keeper_fee);
        }
        assert_buckets(&mut base).await;
    }
}

/// The drawdown block is judged against the peak the claim's commit
/// recorded, touched at t*: a later request at another pinned price raises
/// the pool's own peak, and the claim committed before it fills at the
/// rule price all the same; a claim committed after it records the higher
/// peak and is blocked at the same rule price.
#[tokio::test]
async fn the_drawdown_block_uses_the_commits_peak() {
    let mut base = start_with(ProgramTest::default(), PoolParams { dd_withdraw_block_bps: 1_000, ..PoolParams::neutral() }).await;
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 200_000 * USDC).await;
    open(&mut base, &bob, LONG, 20_000, 10).await.unwrap();
    let a = lp_user(&mut base, 500_000 * USDC, 0).await;
    let b = lp_user(&mut base, 500_000 * USDC, 0).await;
    let c = lp_user(&mut base, 500_000 * USDC, 0).await;
    for u in [&a, &b] {
        let s = lp_pos(&mut base, u).await.shares;
        request(&mut base, u, s / 10).await.unwrap();
    }

    // a commits at $75: its peak is the pool's NAV per share at $75
    let first = commit_claim(&mut base, &a).await.unwrap();
    let o = load_order(&mut base, first).await;
    let v = pool_view_at(&mut base, usd(75.0)).await;
    assert_eq!(o.peak(), Peak::of(&pool(&mut base).await).touched(v.nps, o.committed_at));
    // At $65 bob is down $200,000: c's request touches the pool's peak there
    set_price(&mut base, 65.0).await;
    request(&mut base, &c, 1_000).await.unwrap();
    let raised = pool(&mut base).await.nps_peak;
    assert!(raised > o.nps_peak);
    // b commits now and records the raised peak
    let second = commit_claim(&mut base, &b).await.unwrap();
    let o2 = load_order(&mut base, second).await;
    assert_eq!(o2.nps_peak, raised);
    assert_eq!(o2.target_time, o.target_time);

    // The rule price, $80 (bob up $100,000 on B ≈ $2.5M): 4% under a's
    // peak, about 11% under b's
    qualify_at(&mut base, &o, 80.0).await;
    execute_lp_at(&mut base, &keeper, first).await.filled();
    let e = execute_lp_now(&mut base, &keeper, second).await.unwrap().not_filled();
    assert_eq!(e.reason, perr(PerpsError::PoolWithdrawalsBlocked));
    assert_buckets(&mut base).await;
}

/// While a claim is pending its request is locked: lp_cancel_withdrawal,
/// the immediate lp_withdraw and a second claim refuse it
/// (WithdrawalClaimPending), and a new request is refused as before. Only
/// the claim's own execution or cancellation clears the marker, never a
/// stale order's: a claim whose request names another order is cancelled
/// (CLAIM_GONE) by execute or cancel_expired_lp, and the other order's
/// marker stays.
#[tokio::test]
async fn a_pending_claim_locks_its_request() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    let l = lp_user(&mut base, 1_000 * USDC, 10 * USDC).await;
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s / 2).await.unwrap();
    let order = commit_claim(&mut base, &l).await.unwrap();
    let o = load_order(&mut base, order).await;
    let pending = perr(PerpsError::WithdrawalClaimPending);
    assert_eq!(custom_error(cancel_request(&mut base, &l).await), pending);
    assert_eq!(custom_error(lp_withdraw(&mut base, &l.lp()).await), pending);
    assert_eq!(custom_error(commit_claim(&mut base, &l).await.map(|_| ())), pending);
    assert_eq!(custom_error(request(&mut base, &l, 1).await), perr(PerpsError::WithdrawalPending));

    // Expired: the marker clears, the request stays, and it can be cancelled
    set_clock(&mut base, o.exec_deadline - 1).await;
    assert_eq!(custom_error(cancel_lp(&mut base, &keeper, order).await.map(|_| ())), perr(PerpsError::BeforeExecDeadline));
    set_clock(&mut base, o.exec_deadline).await;
    let e = cancel_lp(&mut base, &keeper, order).await.unwrap().cancelled();
    assert_eq!((e.cause, e.kind, e.refund), (OrderCancelled::CAUSE_EXPIRED, 3, o.reserved));
    let pos = lp_pos(&mut base, &l).await;
    assert_eq!((pos.claim_nonce, pos.pending_shares), (0, s / 2));
    assert_eq!(balance(&mut base, &l.key()).await, 10 * USDC);

    // Stale orders (state written directly: the marker names a newer order)
    // never clear it, through execute or cancel
    let position = l.position;
    for via_execute in [true, false] {
        let t = now(&mut base).await;
        set_time(&mut base, t + 100).await;
        let order = commit_claim(&mut base, &l).await.unwrap();
        let o = load_order(&mut base, order).await;
        patch::<LpPosition>(&mut base, position, |p| p.claim_nonce = o.nonce + 7).await;
        let e = if via_execute {
            execute_lp_at(&mut base, &keeper, order).await.cancelled()
        } else {
            cancel_lp(&mut base, &keeper, order).await.unwrap().cancelled()
        };
        assert_eq!((e.cause, e.refund), (OrderCancelled::CAUSE_CLAIM_GONE, o.reserved));
        assert_eq!(lp_pos(&mut base, &l).await.claim_nonce, o.nonce + 7);
        patch::<LpPosition>(&mut base, position, |p| p.claim_nonce = 0).await;
    }
    // Cleared, the request can be cancelled
    cancel_request(&mut base, &l).await.unwrap();
    assert_eq!(lp_pos(&mut base, &l).await.pending_shares, 0);
    assert_buckets(&mut base).await;
}

/// Trade and LP orders take their own instructions: execute_order and
/// cancel_expired name a Position where an LP order has an LpPosition, and
/// execute_lp_order and cancel_expired_lp the reverse, so Anchor refuses
/// the account (AccountDiscriminatorMismatch) and nothing moves.
#[tokio::test]
async fn trade_and_lp_orders_keep_to_their_instructions() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    let l = lp_user(&mut base, 0, 1_000 * USDC).await;
    let dep = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let open_order = commit_open(&mut base, &l.trader(), LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let (od, oo) = (load_order(&mut base, dep).await, load_order(&mut base, open_order).await);
    set_clock(&mut base, od.exec_deadline).await;
    let mismatch = anchor_err(AnchorError::AccountDiscriminatorMismatch);
    let ixs = [
        execute_order_ix(&base, &keeper.key(), dep, &od, base.oracle, true),
        cancel_expired_ix(&base, &keeper.key(), dep, &od),
        execute_lp_ix(&base, &keeper.key(), open_order, &oo, base.oracle, true),
        cancel_lp_ix(&base, &keeper.key(), open_order, &oo),
    ];
    for i in ixs {
        assert_eq!(custom_error(send(&mut base.ctx, &[i], &[&keeper.kp]).await), mismatch);
    }
    assert_eq!(cancel_lp(&mut base, &keeper, dep).await.unwrap().cancelled().cause, OrderCancelled::CAUSE_EXPIRED);
    let o = load_order(&mut base, open_order).await;
    let i = cancel_expired_ix(&base, &keeper.key(), open_order, &o);
    send(&mut base.ctx, &[i], &[&keeper.kp]).await.unwrap();
    assert_eq!(user(&mut base, &l.key()).await.reserved_collateral, 0);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Deadlines, totality, pause and settlement
// ---------------------------------------------------------------------------

/// An LP order is executable strictly before its deadline and from t*, and
/// cancellable at or after the deadline, never both.
#[tokio::test]
async fn lp_deadlines_are_disjoint() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    let l = lp_user(&mut base, 1_000 * USDC, 1_000 * USDC).await;
    let a = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let b = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s).await.unwrap();
    let c = commit_claim(&mut base, &l).await.unwrap();
    let o = load_order(&mut base, a).await;
    set_pinned_window(&mut base, o.target_time - 1, o.target_time).await;
    set_clock(&mut base, o.target_time - 1).await;
    assert_eq!(custom_error(execute_lp_now(&mut base, &keeper, a).await.map(|_| ())), perr(PerpsError::OrderNotReady));
    set_clock(&mut base, o.exec_deadline - 1).await;
    assert_eq!(custom_error(cancel_lp(&mut base, &keeper, a).await.map(|_| ())), perr(PerpsError::BeforeExecDeadline));
    execute_lp_now(&mut base, &keeper, a).await.unwrap().filled();
    execute_lp_now(&mut base, &keeper, c).await.unwrap().filled();
    set_clock(&mut base, o.exec_deadline).await;
    assert_eq!(custom_error(execute_lp_now(&mut base, &keeper, b).await.map(|_| ())), perr(PerpsError::PastExecDeadline));
    let reserved = load_order(&mut base, b).await.reserved;
    let e = cancel_lp(&mut base, &keeper, b).await.unwrap().cancelled();
    assert_eq!((e.cause, e.by, e.refund), (OrderCancelled::CAUSE_EXPIRED, keeper.key(), reserved));
    assert_eq!(balance(&mut base, &keeper.key()).await, 2 * KEEPER_FEE);
    assert_buckets(&mut base).await;
}

/// Revert-path audit: after committing two deposits and a claim, the LP
/// withdraws all its free collateral, empties and closes its token account
/// and drains its SOL. Every execution still succeeds, a fill and a miss
/// alike, with the rents going to the emptied wallet: no refund or payout
/// goes anywhere the LP controls (D57 (8)).
#[tokio::test]
async fn the_lp_cannot_block_its_own_execution() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    let l = lp_user(&mut base, 1_000 * USDC, 500 * USDC).await;
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s).await.unwrap();
    let requested = lp_pos(&mut base, &l).await.requested_value;
    let ixs = [
        commit_deposit_ix(&base, &l.key(), 1, 100 * USDC, 0),
        commit_deposit_ix(&base, &l.key(), 2, 100 * USDC, u64::MAX),
        commit_claim_ix(&base, &l.key(), 3),
    ];
    send(&mut base.ctx, &ixs, &[&l.kp]).await.unwrap();
    let orders: Vec<Pubkey> = (1..=3).map(|n| order_pda(&l.key(), &base.market, n)).collect();
    let free = balance(&mut base, &l.key()).await;
    assert_eq!(free, 500 * USDC - 3 * KEEPER_FEE - 200 * USDC);
    withdraw(&mut base, &l.trader(), free).await.unwrap();
    let sink = Keypair::new();
    let sink_tokens = token_account(&mut base, &sink.pubkey(), 0).await;
    let ixs = [
        spl_token::instruction::transfer(&spl_token::ID, &l.tokens, &sink_tokens, &l.key(), &[], free).unwrap(),
        spl_token::instruction::close_account(&spl_token::ID, &l.tokens, &sink.pubkey(), &l.key(), &[]).unwrap(),
    ];
    send(&mut base.ctx, &ixs, &[&l.kp]).await.unwrap();
    assert!(!exists(&mut base, l.tokens).await);
    let all = lamports(&mut base, l.key()).await;
    send(&mut base.ctx, &[system_instruction::transfer(&l.key(), &sink.pubkey(), all)], &[&l.kp]).await.unwrap();

    // The claim first, on the pool its request was valued on
    let claimed = execute_lp_at(&mut base, &keeper, orders[2]).await.filled();
    let filled = execute_lp_now(&mut base, &keeper, orders[0]).await.unwrap().filled();
    let missed = execute_lp_now(&mut base, &keeper, orders[1]).await.unwrap().not_filled();
    assert_eq!((filled.refund, missed.reason, missed.refund, claimed.refund), (0, perr(PerpsError::SlippageExceeded), 100 * USDC + KEEPER_FEE, 0));
    assert_eq!(lamports(&mut base, l.key()).await, 3 * order_rent(&mut base).await);
    // The free balance: the miss's refund and the claim's value
    assert_eq!(balance(&mut base, &l.key()).await, 100 * USDC + KEEPER_FEE + requested);
    let pos = lp_pos(&mut base, &l).await;
    assert!(pos.shares > 0 && pos.pending_shares == 0 && pos.claim_nonce == 0);
    assert_eq!(user(&mut base, &l.key()).await.reserved_collateral, 0);
    assert_buckets(&mut base).await;
}

/// A pause cancels a pending deposit, executed after it with no fee, and
/// refuses new deposit commits, but claims commit and execute through it,
/// as closes do. A settlement cancels both kinds early, with no fee; the
/// claim's request is then paid by the immediate settled lp_withdraw once
/// the D41 quiet time has passed, and new LP orders are refused.
#[tokio::test]
async fn pause_and_settlement_resolve_lp_orders() {
    let p = PoolParams { profit_close_quiet_secs: 300, lp_reopen_quiet_secs: 1_800, ..PoolParams::neutral() };
    let mut base = start_with(ProgramTest::default(), p).await;
    let guardian = base.guardian.insecure_clone();
    let keeper = trader(&mut base, 0).await;
    let l = lp_user(&mut base, 1_000 * USDC, 500 * USDC).await;
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s / 4).await.unwrap();
    let dep = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let claim = commit_claim(&mut base, &l).await.unwrap();
    pause(&mut base, &guardian).await.unwrap();
    let e = execute_lp_at(&mut base, &keeper, dep).await.cancelled();
    assert_eq!((e.cause, e.refund), (OrderCancelled::CAUSE_PAUSED, 100 * USDC + KEEPER_FEE));
    execute_lp_now(&mut base, &keeper, claim).await.unwrap().filled();
    assert_eq!(custom_error(commit_deposit(&mut base, &l, 100 * USDC, 0).await.map(|_| ())), perr(PerpsError::MarketPaused));
    request(&mut base, &l, s / 4).await.unwrap();
    let claim = commit_claim(&mut base, &l).await.unwrap();
    execute_lp_at(&mut base, &keeper, claim).await.filled();

    // Unpaused, a second later: new orders, then the settlement
    configure(&mut base, MarketConfigParams::default()).await.unwrap();
    let t = now(&mut base).await + 1;
    set_time(&mut base, t).await;
    request(&mut base, &l, s / 4).await.unwrap();
    let dep = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let claim = commit_claim(&mut base, &l).await.unwrap();
    let reserved = load_order(&mut base, claim).await.reserved;
    settle(&mut base, usd(75.0)).await.unwrap();
    let e = cancel_lp(&mut base, &keeper, claim).await.unwrap().cancelled();
    assert_eq!((e.cause, e.refund), (OrderCancelled::CAUSE_SETTLED, reserved));
    assert_eq!(lp_pos(&mut base, &l).await.claim_nonce, 0);
    let e = execute_lp_at(&mut base, &keeper, dep).await.cancelled();
    assert_eq!(e.cause, OrderCancelled::CAUSE_SETTLED);
    let settled = perr(PerpsError::MarketSettled);
    assert_eq!(custom_error(commit_claim(&mut base, &l).await.map(|_| ())), settled);
    assert_eq!(custom_error(commit_deposit(&mut base, &l, 100 * USDC, 0).await.map(|_| ())), settled);
    assert_eq!(user(&mut base, &l.key()).await.reserved_collateral, 0);

    // The settled exit is immediate, after the D41 quiet time
    let settled_at = market(&mut base).await.settled_at;
    assert_eq!(custom_error(lp_withdraw(&mut base, &l.lp()).await), perr(PerpsError::LpFlowWindowClosed));
    set_time(&mut base, settled_at + 1_800).await;
    let tokens = token_balance(&mut base, l.tokens).await;
    lp_withdraw(&mut base, &l.lp()).await.unwrap();
    assert!(token_balance(&mut base, l.tokens).await > tokens);
    assert_eq!(lp_pos(&mut base, &l).await.pending_shares, 0);
    assert_eq!(balance(&mut base, &keeper.key()).await, 2 * KEEPER_FEE);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Caps through claims (D45) and milestone 9's toggle
// ---------------------------------------------------------------------------

/// D45 through claims: production params keep a 20% exit buffer between the
/// trading net cap (`k_net` 0.4×) and the weekend withdraw line (`α/G` =
/// 0.5× at G 20%). With traders filled to the net cap by house opens at a
/// constant price: a request made before the fill is claimed in full; after
/// the fill an LP's claim can take exactly `B − G·net_notional/α` (≈ 20%
/// of `B`), and one share more is not filled (PoolCapWouldBreach). The
/// owners execute their own claims, so no keeper fee blurs the numbers.
#[tokio::test]
async fn the_exit_room_at_the_net_cap_holds_through_claims() {
    let prod = PoolParams::production();
    let mut base = start_with(ProgramTest::default(), prod).await;
    // G = max(IM 10%, weekend IM 20%) = 20%; no funding falls due (exact numbers)
    configure(&mut base, cme_config()).await.unwrap();
    let mkt = base.market;
    patch::<perps_core::state::Market>(&mut base, mkt, |m| m.funding_interval = 1 << 40).await;
    let seed = seed_user(&mut base, 0).await;
    let l2 = lp_user(&mut base, 1_000_000 * USDC, 0).await;
    let early = lp_user(&mut base, 500_000 * USDC, 0).await;
    let early_shares = lp_pos(&mut base, &early).await.shares;
    request(&mut base, &early, early_shares).await.unwrap();
    let early_value = lp_pos(&mut base, &early).await.requested_value;

    // Traders fill the net to k_net·capNAV, five accounts under the
    // per-account cap
    let mark = usd(OIL_PRICE);
    let mut traders = Vec::new();
    for _ in 0..5 {
        traders.push(trader(&mut base, 60_000 * USDC).await);
    }
    for t in &traders[..4] {
        open(&mut base, t, LONG, 2_100, 5).await.unwrap();
    }
    let v = pool_view_at(&mut base, mark).await;
    let cap = v.cap_nav * prod.k_net_bps as u128 / 10_000;
    let n_max = (cap * 1_000_000 / mark as u128) as u64;
    let (ix5, _) = open_ix(&mut base, &traders[4].key(), LONG, n_max - v.net as u64, 5_000).await;
    send(&mut base.ctx, &[ix5], &[&traders[4].kp]).await.unwrap();
    assert_eq!(pool_view_at(&mut base, mark).await.net as u64, n_max);

    // A week later (past the 4 d delay, outside W, inside the claim window)
    set_time(&mut base, WEDNESDAY + 7 * DAY).await;
    let order = commit_claim(&mut base, &early).await.unwrap();
    execute_lp_at(&mut base, &early.trader(), order).await.filled();
    let paid = balance(&mut base, &early.key()).await;
    assert!(paid <= early_value && paid + 11 >= early_value, "paid {} of {}", paid, early_value);

    // The room after the fill: B' ≥ G·net_notional/α = 2·net_notional
    let v = pool_view_at(&mut base, mark).await;
    let nav = v.nav_redeem as u128;
    let room = nav - 2 * v.net_notional;
    let room_bps = room * 10_000 / nav;
    assert!((1_990..=2_010).contains(&room_bps), "room {} bps", room_bps);
    let lp_shares = pool(&mut base).await.lp_shares as u128;
    let s_max = (((room + 1) * lp_shares - 1) / nav) as u64;
    request(&mut base, &l2, s_max + 1).await.unwrap();
    request(&mut base, &seed, s_max).await.unwrap();
    set_time(&mut base, WEDNESDAY + 14 * DAY).await;
    let over = commit_claim(&mut base, &l2).await.unwrap();
    let exact = commit_claim(&mut base, &seed).await.unwrap();
    let e = execute_lp_at(&mut base, &l2.trader(), over).await.not_filled();
    assert_eq!(e.reason, perr(PerpsError::PoolCapWouldBreach));
    execute_lp_now(&mut base, &seed.trader(), exact).await.unwrap().filled();
    let paid = balance(&mut base, &seed.key()).await as u128;
    assert!(paid <= room && paid + 2 >= room, "paid {} room {}", paid, room);
    // The buffer is used up: l2's request, kept, misses again
    let again = commit_claim(&mut base, &l2).await.unwrap();
    let e = execute_lp_at(&mut base, &l2.trader(), again).await.not_filled();
    assert_eq!(e.reason, perr(PerpsError::PoolCapWouldBreach));
    assert_eq!(lp_pos(&mut base, &l2).await.pending_shares, s_max + 1);
    assert_buckets(&mut base).await;
}

/// Milestone 9 (lp_toggle_cannot_flip_an_order): an LP who also trades
/// cannot use its own withdrawal request to make its pending open miss.
/// carol (pooled $3M, so capNAV ≈ $4M at 1× k_net) commits two longs of
/// 20,000 at $75 ($1.5M each); the first fills. In one market carol then
/// executes the second alone; in an identical one, inside one transaction,
/// she requests all her shares (capNAV falls to ≈ $1M, under the $3M net),
/// executes it and cancels the request. Under cap option A the caps were
/// checked at commit, so both fill identically.
#[tokio::test]
async fn lp_toggle_cannot_flip_an_order() {
    let mut results = Vec::new();
    for toggle in [false, true] {
        let mut base = start_with(ProgramTest::default(), PoolParams { k_net_bps: 10_000, ..PoolParams::neutral() }).await;
        let carol = lp_user(&mut base, 3_000_000 * USDC, 400_000 * USDC).await;
        let c = carol.trader();
        let n = 20_000 * CONTRACT;
        let ixs = [
            commit_order_ix(&base, &carol.key(), open_params(1, LONG, n, 10_000, usd(76.0), 160_000 * USDC)),
            commit_order_ix(&base, &carol.key(), open_params(2, LONG, n, 10_000, usd(76.0), 160_000 * USDC)),
        ];
        send(&mut base.ctx, &ixs, &[&carol.kp]).await.unwrap();
        let (first, second) = (order_pda(&carol.key(), &base.market, 1), order_pda(&carol.key(), &base.market, 2));
        execute_at(&mut base, &c, first).await.filled();
        let o = load_order(&mut base, second).await;
        let exec = execute_order_ix(&base, &carol.key(), second, &o, base.oracle, false);
        let e = if toggle {
            let shares = lp_pos(&mut base, &carol).await.shares;
            // With the request alone, an immediate open of one more contract
            // is over the net cap
            request(&mut base, &carol, shares).await.unwrap();
            let (one, _) = open_ix(&mut base, &carol.key(), LONG, CONTRACT, 10_000).await;
            assert_eq!(custom_error(send(&mut base.ctx, &[one], &[&carol.kp]).await), perr(PerpsError::PoolExposureLimit));
            cancel_request(&mut base, &carol).await.unwrap();
            let ixs = [lp_request_ix(&base, &carol.lp(), shares), exec, lp_cancel_ix(&base, &carol)];
            outcome_in(&send_logs(&mut base.ctx, &ixs, &[&carol.kp]).await.unwrap()).filled()
        } else {
            outcome_in(&send_logs(&mut base.ctx, &[exec], &[&carol.kp]).await.unwrap()).filled()
        };
        let p: Position = load(&mut base, e.position).await;
        let pos = lp_pos(&mut base, &carol).await;
        let m = market(&mut base).await;
        assert_eq!((pos.pending_shares, pool(&mut base).await.pending_withdraw_shares), (0, 0));
        results.push((e.exec_price, e.fill_price, e.keeper_fee, e.refund, p.size, p.collateral, p.entry_price, m.long_open_interest, balance(&mut base, &carol.key()).await));
        assert_buckets(&mut base).await;
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0].7, 40_000 * CONTRACT);
}

/// The reservation identity across LP and trade orders: after every
/// transaction each user's `reserved_collateral` is the sum of its live
/// orders' reserves (the harness's watcher checks it, and this test checks
/// it directly at each step), through commits, fills, misses and
/// cancellations of every LP kind.
#[tokio::test]
async fn reservations_track_the_live_lp_orders() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let keeper = trader(&mut base, 0).await;
    // b holds less than a keeper fee: its claim reserves what it has
    let a = lp_user(&mut base, 1_000 * USDC, 1_000 * USDC).await;
    let b = lp_user(&mut base, 1_000 * USDC, 30_000).await;
    let sb = lp_pos(&mut base, &b).await.shares;
    request(&mut base, &b, sb).await.unwrap();
    let mut live: Vec<Pubkey> = Vec::new();

    async fn check(base: &mut Base, owners: &[Pubkey], live: &[Pubkey]) {
        for owner in owners {
            let mut sum = 0;
            for &k in live {
                if let Some(o) = try_load::<PendingOrder>(base, k).await {
                    if o.owner == *owner {
                        sum += o.reserved;
                    }
                }
            }
            assert_eq!(user(base, owner).await.reserved_collateral, sum);
        }
    }
    let owners = [a.key(), b.key()];
    let d1 = commit_deposit(&mut base, &a, 100 * USDC, 0).await.unwrap();
    let d2 = commit_deposit(&mut base, &a, 100 * USDC, u64::MAX).await.unwrap();
    let t1 = commit_open(&mut base, &a.trader(), LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let c1 = commit_claim(&mut base, &b).await.unwrap();
    assert_eq!(load_order(&mut base, c1).await.reserved, 30_000);
    live.extend([d1, d2, t1, c1]);
    check(&mut base, &owners, &live).await;
    execute_lp_at(&mut base, &keeper, d1).await.filled();
    check(&mut base, &owners, &live).await;
    execute_lp_now(&mut base, &keeper, d2).await.unwrap().not_filled();
    check(&mut base, &owners, &live).await;
    execute_at(&mut base, &keeper, t1).await.filled();
    check(&mut base, &owners, &live).await;
    // b's claim: the fee from its 0.03 reserve first, the rest from the payout
    let pb = lp_pos(&mut base, &b).await;
    let v = pool_view_at(&mut base, usd(OIL_PRICE)).await;
    let value = pool_math::redeem_value(sb, pool(&mut base).await.lp_shares, v.nav_redeem).min(pb.requested_value);
    let e = execute_lp_now(&mut base, &keeper, c1).await.unwrap().filled();
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, 0));
    assert_eq!(balance(&mut base, &b.key()).await, value - (KEEPER_FEE - 30_000));
    check(&mut base, &owners, &live).await;
    let d3 = commit_deposit(&mut base, &a, 50 * USDC, 0).await.unwrap();
    live.push(d3);
    check(&mut base, &owners, &live).await;
    let o = load_order(&mut base, d3).await;
    set_clock(&mut base, o.exec_deadline).await;
    cancel_lp(&mut base, &keeper, d3).await.unwrap().cancelled();
    check(&mut base, &owners, &live).await;
    for owner in owners {
        assert_eq!(user(&mut base, &owner).await.reserved_collateral, 0);
    }
    let (checks, sums) = buckets_watched(&base.lp_pool);
    assert!(checks >= 10 && sums, "{} checks, sums {}", checks, sums);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Pool params (D57)
// ---------------------------------------------------------------------------

/// Skew pricing on top of `neutral`: with a position open, the refundable
/// skew premium (D39) lowers `NAV_redeem`, and so a claim's redeem value.
fn skewed() -> PoolParams {
    PoolParams { skew_scale: 2_500_000_000_000, max_impact_bps: 100, ..PoolParams::neutral() }
}

/// What `u`'s claim `o` would pay, executed at `mid`, had the pool's params
/// been `params`: decide_claim's steps on the state as it is now (funding
/// to t*, the pool valued at t*, the lower of the redeem value and the
/// requested value).
async fn claim_value_under(base: &mut Base, u: &LpUser, o: &PendingOrder, mid: u64, params: &PoolParams) -> u64 {
    let mut m = market(base).await;
    let p = pool(base).await;
    let pos = lp_pos(base, u).await;
    apply_funding(&mut m, mid, o.target_time);
    let v = pool_view_with(&p, &m, mid, o.target_time, params).unwrap();
    pool_math::redeem_value(pos.pending_shares, p.lp_shares, v.nav_redeem).min(pos.requested_value)
}

/// The data and lamports of `keys`, to show a refused commit wrote nothing.
async fn raw_state(base: &mut Base, keys: &[Pubkey]) -> Vec<Option<(u64, Vec<u8>)>> {
    let mut out = Vec::new();
    for &k in keys {
        out.push(raw(base, k).await.map(|a| (a.lamports, a.data)));
    }
    out
}

/// The pool-params rule (D57) holds for LP orders as for trade orders
/// (orders/close.rs pool_params_apply_is_deterministic): no params change
/// takes effect while an LP order is live.
///
/// - A proposal due before the order's deadline refuses both LP commits
///   (PoolParamsChangePending) with nothing written; one due at the
///   deadline is accepted.
/// - Between such a commit and its execution apply_pool_params cannot land
///   (ParamsTimelocked, also in the executor's own transaction), so the
///   claim pays its redeem value under the old params, not under the
///   proposed skew pricing, which would pay less; once apply can land, the
///   orders committed with it can no longer execute (PastExecDeadline) and
///   are cancelled.
/// - A proposal already due is applied by the commit itself, a claim's or
///   a deposit's, with the event apply_pool_params emits, and the order
///   executes under the new params.
#[tokio::test]
async fn lp_commits_follow_the_pool_params_rule() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    let keeper = trader(&mut base, 0).await;
    // bob long 1,000: the skew premium the pool owes him on unwinding
    let bob = trader(&mut base, 100_000 * USDC).await;
    open(&mut base, &bob, LONG, 1_000, 10).await.unwrap();
    let l = lp_user(&mut base, 1_000 * USDC, 1_000 * USDC).await;
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s / 2).await.unwrap();
    propose_pool_params(&mut base, &admin, skewed()).await.unwrap();
    let at = pool(&mut base).await.pending_params_at;
    // exec_deadline − t_c with the pinned feed published at the clock
    let life = DELAY + WINDOW + EXEC_GRACE_SECS;

    // Due a second before the deadline: both commits refused, nothing written
    set_time(&mut base, at - life + 1).await;
    let keys = [l.user, l.position, base.market, base.lp_pool];
    let before = raw_state(&mut base, &keys).await;
    let pending = perr(PerpsError::PoolParamsChangePending);
    assert_eq!(custom_error(commit_deposit(&mut base, &l, 100 * USDC, 0).await.map(|_| ())), pending);
    assert_eq!(custom_error(commit_claim(&mut base, &l).await.map(|_| ())), pending);
    assert_eq!(raw_state(&mut base, &keys).await, before);

    // Due at the deadline: accepted, the params untouched
    set_time(&mut base, at - life).await;
    let claim = commit_claim(&mut base, &l).await.unwrap();
    let dep = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let late = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    let oc = load_order(&mut base, claim).await;
    assert_eq!(oc.exec_deadline, at);
    let p = pool(&mut base).await;
    assert_eq!((p.params, p.pending_params, p.pending_params_at), (PoolParams::neutral(), skewed(), at));

    // A second before the deadline apply is still timelocked, alone or in
    // the executor's transaction. The rule price, $100, puts bob up $25,000,
    // so the claim pays its redeem value at t*
    set_clock(&mut base, at - 1).await;
    qualify_at(&mut base, &oc, 100.0).await;
    let timelocked = perr(PerpsError::ParamsTimelocked);
    assert_eq!(custom_error(apply_pool_params(&mut base).await), timelocked);
    let apply = ix(perps_core::ID, perps_core::accounts::ApplyPoolParams { market: base.market, lp_pool: base.lp_pool }, perps_core::instruction::ApplyPoolParams {});
    for order in [claim, dep] {
        let o = load_order(&mut base, order).await;
        let x = execute_lp_ix(&base, &keeper.key(), order, &o, base.oracle, true);
        assert_eq!(custom_error(send(&mut base.ctx, &[apply.clone(), x], &[&keeper.kp]).await), timelocked);
    }
    // So the claim pays under the old params; the skew pricing would have
    // paid less
    let old = claim_value_under(&mut base, &l, &oc, usd(100.0), &PoolParams::neutral()).await;
    let new = claim_value_under(&mut base, &l, &oc, usd(100.0), &skewed()).await;
    assert!(new < old && old < lp_pos(&mut base, &l).await.requested_value, "{} {}", new, old);
    let logs = execute_lp_at_logs(&mut base, &keeper, claim).await;
    assert_eq!(outcome_in(&logs).filled().oracle_price, usd(100.0));
    assert_eq!(events_in::<LpWithdrawn>(&logs)[0].value, old);
    execute_lp_now(&mut base, &keeper, dep).await.unwrap().filled();
    assert_eq!(pool(&mut base).await.params, PoolParams::neutral());

    // At the deadline apply lands, and the last order can only be cancelled
    set_clock(&mut base, at).await;
    apply_pool_params(&mut base).await.unwrap();
    assert_eq!(pool(&mut base).await.params, skewed());
    assert_eq!(custom_error(execute_lp_now(&mut base, &keeper, late).await.map(|_| ())), perr(PerpsError::PastExecDeadline));
    assert_eq!(cancel_lp(&mut base, &keeper, late).await.unwrap().cancelled().cause, OrderCancelled::CAUSE_EXPIRED);

    // Due proposals are applied by the commit: a claim's, then a deposit's
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s / 2).await.unwrap();
    for (kind, next) in [(OrderKind::LpWithdraw, PoolParams::neutral()), (OrderKind::LpDeposit, skewed())] {
        propose_pool_params(&mut base, &admin, next).await.unwrap();
        let due = pool(&mut base).await.pending_params_at;
        set_time(&mut base, due + 7).await;
        let nonce = next_nonce(&mut base, &l.key()).await;
        let c = if kind == OrderKind::LpWithdraw {
            commit_claim_ix(&base, &l.key(), nonce)
        } else {
            commit_deposit_ix(&base, &l.key(), nonce, 100 * USDC, 0)
        };
        let applied: Vec<PoolParamsApplied> = send_events(&mut base.ctx, &[c], &[&l.kp]).await.unwrap();
        assert_eq!(applied.len(), 1, "{:?}", kind);
        assert_eq!((applied[0].params, applied[0].effective_at), (next, due));
        let p = pool(&mut base).await;
        assert_eq!((p.params, p.pending_params_at), (next, 0));
        let order = order_pda(&l.key(), &base.market, nonce);
        assert_eq!(load_order(&mut base, order).await.kind, kind);
        execute_lp_at(&mut base, &keeper, order).await.filled();
    }
    assert_eq!(user(&mut base, &l.key()).await.reserved_collateral, 0);
    assert_buckets(&mut base).await;
}

/// No feed rotation lands while an LP order is live, as for trade orders
/// (orders/close.rs oracle_rotation_cannot_land_while_an_order_is_live):
/// one due before the deadline refuses both LP commits
/// (OracleChangePending) with nothing written, one due at the deadline
/// does not.
#[tokio::test]
async fn lp_commits_follow_the_oracle_rule() {
    let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
    let admin = base.admin.insecure_clone();
    let keeper = trader(&mut base, 0).await;
    let l = lp_user(&mut base, 1_000 * USDC, 1_000 * USDC).await;
    let s = lp_pos(&mut base, &l).await.shares;
    request(&mut base, &l, s / 2).await.unwrap();
    let (new, xau, t) = (Pubkey::new_unique(), [0x76u8; 32], now(&mut base).await);
    let v = perps_core::pyth_receiver::PriceUpdateV2View::new(xau, pyth_dollars(80.0), 0, -8, t);
    base.ctx.set_account(&new, &AccountSharedData::from(feed_account(v.to_bytes(), PYTH_PROGRAM)));
    propose_oracle_feed(&mut base, &admin, new, xau).await.unwrap();
    let at = market(&mut base).await.pending_oracle_at;
    let life = DELAY + WINDOW + EXEC_GRACE_SECS;

    set_time(&mut base, at - life + 1).await;
    let keys = [l.user, l.position, base.market, base.lp_pool];
    let before = raw_state(&mut base, &keys).await;
    let pending = perr(PerpsError::OracleChangePending);
    assert_eq!(custom_error(commit_deposit(&mut base, &l, 100 * USDC, 0).await.map(|_| ())), pending);
    assert_eq!(custom_error(commit_claim(&mut base, &l).await.map(|_| ())), pending);
    assert_eq!(raw_state(&mut base, &keys).await, before);

    set_time(&mut base, at - life).await;
    let claim = commit_claim(&mut base, &l).await.unwrap();
    let dep = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();
    assert_eq!(load_order(&mut base, claim).await.exec_deadline, at);
    for order in [claim, dep] {
        execute_lp_at(&mut base, &keeper, order).await.filled();
    }
    assert_buckets(&mut base).await;
}

/// Review finding: the LP commits accepted orders while bad debt was
/// pending, and execution misses on it with no fee, so whoever executed an
/// LP order chose its outcome after seeing the t* price: alone it missed
/// (and a missed claim kept its request, which the LP could then take
/// back), after a permissionless write_off_bad_debt or deficit-mode ADL in
/// the same transaction it filled. Now:
///
/// - debt nobody can clear yet (seven hours old) refuses both commits
///   (PoolAdlPending), with nothing written;
/// - debt whose write-off is due (two days old) is written off by the
///   commit itself, with the event write_off_bad_debt emits;
/// - execution writes off what is due at its clock first, so with or
///   without write_off_bad_debt sent before it in the executor's
///   transaction, each order fills the same.
#[tokio::test]
async fn lp_orders_cannot_be_flipped_by_clearing_bad_debt() {
    let mut fills = Vec::new();
    for bundle in [false, true] {
        let mut base = start_with(ProgramTest::default(), PoolParams::neutral()).await;
        let keeper = trader(&mut base, 0).await;
        let bob = trader(&mut base, 100_000 * USDC).await;
        open(&mut base, &bob, LONG, 1_000, 10).await.unwrap();
        let l = lp_user(&mut base, 1_000_000 * USDC, 1_000 * USDC).await;
        let s = lp_pos(&mut base, &l).await.shares;
        request(&mut base, &l, s / 2).await.unwrap();
        let (lp_pool, t) = (base.lp_pool, now(&mut base).await);
        let debt = |since: i64| {
            move |p: &mut LpPool| {
                p.pending_bad_debt_long = 5 * USDC;
                p.pending_since_long = since;
            }
        };
        patch::<LpPool>(&mut base, lp_pool, debt(t - 7 * HOUR)).await;
        let keys = [l.user, l.position, base.lp_pool];
        let before = raw_state(&mut base, &keys).await;
        let adl = perr(PerpsError::PoolAdlPending);
        assert_eq!(custom_error(commit_claim(&mut base, &l).await.map(|_| ())), adl);
        assert_eq!(custom_error(commit_deposit(&mut base, &l, 100 * USDC, 0).await.map(|_| ())), adl);
        assert_eq!(raw_state(&mut base, &keys).await, before);

        patch::<LpPool>(&mut base, lp_pool, debt(t - 2 * DAY)).await;
        let nonce = next_nonce(&mut base, &l.key()).await;
        let c = commit_claim_ix(&base, &l.key(), nonce);
        let written: Vec<BadDebtWrittenOff> = send_events(&mut base.ctx, &[c], &[&l.kp]).await.unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].amount, 5 * USDC);
        assert_eq!(pool(&mut base).await.pending_bad_debt_long, 0);
        let claim = order_pda(&l.key(), &base.market, nonce);
        let dep = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();

        // Debt due for write-off at the execution (stale since before the
        // commits, as written here): the same fill alone or after
        // write_off_bad_debt
        patch::<LpPool>(&mut base, lp_pool, debt(t - 2 * DAY)).await;
        let oc = load_order(&mut base, claim).await;
        set_clock(&mut base, oc.target_time).await;
        qualify_at(&mut base, &oc, 74.0).await;
        let mut got = Vec::new();
        for order in [claim, dep] {
            let o = load_order(&mut base, order).await;
            let mut ixs = Vec::new();
            if bundle && pool(&mut base).await.pending_bad_debt_long > 0 {
                ixs.push(write_off_ix(&base, &keeper.key()));
            }
            ixs.push(execute_lp_ix(&base, &keeper.key(), order, &o, base.oracle, true));
            let logs = send_logs(&mut base.ctx, &ixs, &[&keeper.kp]).await.unwrap();
            let e = outcome_in(&logs).filled();
            got.push((e.kind, e.keeper_fee, e.refund, events_in::<LpWithdrawn>(&logs).len(), events_in::<LpDeposited>(&logs).len()));
        }
        assert_eq!(pool(&mut base).await.pending_bad_debt_long, 0);
        let pos = lp_pos(&mut base, &l).await;
        got.push((0, pos.shares, pos.pending_shares, pos.claim_nonce as usize, 0));
        fills.push(got);
        assert_buckets(&mut base).await;
    }
    assert_eq!(fills[0], fills[1]);
}

// ---------------------------------------------------------------------------
// Compute
// ---------------------------------------------------------------------------

/// SBF budgets, each < 100k CU: both commits, execute_lp_order's worst case
/// (a claim filled on CME hours with the weekend bound and the drawdown
/// block on, a day of funding to crank to t*, and the keeper fee split
/// between the reserve and the payout), a deposit fill, and
/// cancel_expired_lp.
#[tokio::test]
async fn lp_orders_fit_the_compute_budget() {
    let p = PoolParams {
        withdrawal_delay_secs: DAY as u32,
        withdrawal_claim_window_secs: 3 * DAY as u32,
        weekend_cap_window_secs: HOUR as u32,
        k_net_bps: 10_000,
        hard_net_bps: 15_000,
        dd_withdraw_block_bps: 5_000,
        ..PoolParams::neutral()
    };
    let mut base = start_with(ProgramTest::default(), p).await;
    configure(&mut base, cme_config()).await.unwrap();
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 100_000 * USDC).await;
    open(&mut base, &bob, LONG, 1_000, 10).await.unwrap();
    let l = lp_user(&mut base, 1_000 * USDC, 1_000 * USDC).await;
    let thin = lp_user(&mut base, 1_000 * USDC, 30_000).await;
    let s = lp_pos(&mut base, &thin).await.shares;
    request(&mut base, &thin, s).await.unwrap();

    // A day later, funding a day stale: the claim and a deposit
    set_time(&mut base, WEDNESDAY + DAY).await;
    let nonce = next_nonce(&mut base, &thin.key()).await;
    let commit = commit_claim_ix(&base, &thin.key(), nonce);
    let (r, claim_commit_units) = simulate(&mut base.ctx, &[commit.clone()], &[&thin.kp]).await;
    r.unwrap();
    send(&mut base.ctx, &[commit], &[&thin.kp]).await.unwrap();
    let claim = order_pda(&thin.key(), &base.market, nonce);
    let commit = commit_deposit_ix(&base, &l.key(), 1, 100 * USDC, 0);
    let (r, deposit_commit_units) = simulate(&mut base.ctx, &[commit.clone()], &[&l.kp]).await;
    r.unwrap();
    send(&mut base.ctx, &[commit], &[&l.kp]).await.unwrap();
    let dep = order_pda(&l.key(), &base.market, 1);
    let expire = commit_deposit(&mut base, &l, 100 * USDC, 0).await.unwrap();

    let o = load_order(&mut base, claim).await;
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    assert!(!market(&mut base).await.funding_current(o.target_time));
    let x = execute_lp_ix(&base, &keeper.key(), claim, &o, update, true);
    let (r, claim_units) = simulate(&mut base.ctx, &[x], &[&keeper.kp]).await;
    r.unwrap();
    let od = load_order(&mut base, dep).await;
    let x = execute_lp_ix(&base, &keeper.key(), dep, &od, update, true);
    let (r, deposit_units) = simulate(&mut base.ctx, &[x], &[&keeper.kp]).await;
    r.unwrap();
    let oe = load_order(&mut base, expire).await;
    set_clock(&mut base, oe.exec_deadline).await;
    let x = cancel_lp_ix(&base, &keeper.key(), expire, &oe);
    let (r, cancel_units) = simulate(&mut base.ctx, &[x], &[&keeper.kp]).await;
    r.unwrap();
    println!(
        "commit_lp_deposit {} commit_lp_withdraw {} execute_lp_order claim {} deposit {} cancel_expired_lp {} CU",
        deposit_commit_units, claim_commit_units, claim_units, deposit_units, cancel_units
    );
    if is_sbf() {
        for (what, units) in [
            ("commit_lp_deposit", deposit_commit_units),
            ("commit_lp_withdraw", claim_commit_units),
            ("execute_lp_order (claim)", claim_units),
            ("execute_lp_order (deposit)", deposit_units),
            ("cancel_expired_lp", cancel_units),
        ] {
            assert!(units < 100_000, "{} used {} CU", what, units);
        }
    }
}
