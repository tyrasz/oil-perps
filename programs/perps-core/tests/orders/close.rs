//! Delayed close orders (docs/lp-pool.md D57) end to end: commit_close,
//! execute_order's close branch and cancel_expired's, and the pool-params
//! rule every commit follows.
//!
//! - commit_close takes any Open position of the owner (house or venue
//!   legs), reserves the keeper fee as far as the free balance holds it
//!   (D57 (5)), snapshots the referral (D57 (9)) and marks the position
//!   close-pending; it commits while paused, never once settled;
//! - execution credits the payout to the owner's free balance, the keeper
//!   fee out of the payout first and then out of the reserve, and the
//!   referral reward to the referrer's UserAccount, or into the fee split
//!   when it has none; no token account is touched, so nothing the owner or
//!   the referrer does can make it revert;
//! - cap option A (D57 (1)): the net and weekend caps bind at commit, on the
//!   worst case of the pending orders trading the same way, and the close is
//!   reserved; execution checks the price bound, the session, the quiet
//!   time and the pool's cash at t*, and only the price bound costs the fee;
//! - a full liquidation or ADL, or settlement, voids a pending close (D57
//!   (11)): it then resolves with no price and no fee; a partial one keeps
//!   it, and it closes what is left;
//! - no pool params change takes effect while an order is live, nor a feed
//!   rotation;
//! - nothing re-prices or voids a pending close at will: settle_position_pnl
//!   and deficit-mode ADL refuse a close-pending position, and bad debt due
//!   for write-off is written off by the execution itself;
//! - pending orders cannot hold shut an exit that cuts the real net.

use super::*;
use perps_core::events::{BadDebtWrittenOff, OrderCancelled, PoolParamsApplied, PositionClosed, PositionPnlSettled, ReferralRewarded};
use perps_core::instructions::{CommitCloseParams, CreateReferralCodeParams, ADL_MODE_DEFICIT};
use perps_core::state::ReferralCode;

/// 1,000 USDC in base units.
const K: u64 = 1_000 * USDC;
/// Sun 2026-11-15 18:00 ET: the weekly reopen.
const SUNDAY_OPEN: i64 = FRIDAY_CLOSE + 49 * 3_600;

/// A house position of `t`, opened at once (open_position) at the pinned
/// price.
async fn house(base: &mut Base, t: &Trader, side: u8, contracts: u64, leverage_x: u32) -> Pubkey {
    open(base, t, side, contracts, leverage_x).await.unwrap()
}

/// `owner` creates the referral code `code` (10% discount, 20% reward).
async fn create_code(base: &mut Base, owner: &Keypair, code: &str) -> Pubkey {
    let bytes = ReferralCode::code_from_str(code);
    let pda = referral_code_pda(&bytes);
    let accounts = perps_core::accounts::CreateReferralCode { owner: owner.pubkey(), referral_code: pda, system_program: system_program::ID };
    let data = perps_core::instruction::CreateReferralCode { params: CreateReferralCodeParams { code: bytes } };
    send(&mut base.ctx, &[ix(perps_core::ID, accounts, data)], &[owner]).await.unwrap();
    pda
}

/// `user` applies the referral code at `code`.
async fn apply_code(base: &mut Base, user: &Keypair, code: Pubkey) {
    let accounts = perps_core::accounts::ApplyReferralCode {
        user: user.pubkey(), referral_code: code, user_referral: user_referral_pda(&user.pubkey()), system_program: system_program::ID,
    };
    send(&mut base.ctx, &[ix(perps_core::ID, accounts, perps_core::instruction::ApplyReferralCode {})], &[user]).await.unwrap();
}

/// A UserAccount in the market for `owner`, with nothing in it.
async fn init_user(base: &mut Base, owner: &Keypair) {
    let accounts = perps_core::accounts::InitializeUser {
        owner: owner.pubkey(), market: base.market, user_account: user_pda(&owner.pubkey(), &base.market), system_program: system_program::ID,
    };
    send(&mut base.ctx, &[ix(perps_core::ID, accounts, perps_core::instruction::InitializeUser {})], &[owner]).await.unwrap();
}

/// The close of the single PositionClosed in `logs`.
fn closed_in(logs: &[String]) -> PositionClosed {
    let mut ev: Vec<PositionClosed> = events_in(logs);
    assert_eq!(ev.len(), 1, "one PositionClosed");
    ev.remove(0)
}

/// `ceil(contracts · $75 · 5 bps)`: the close fee of a position opened at $75.
fn close_fee_at_75(contracts: u64) -> u64 {
    pool_math::ceil_u(contracts as u128 * 75 * USDC as u128 * 5, 10_000) as u64
}

// ---------------------------------------------------------------------------
// Commit
// ---------------------------------------------------------------------------

/// The fill credits the payout to the owner's free balance, less the keeper
/// fee: neither the owner's token account nor the vault's moves, and the
/// buckets stay exact. The order carries the close's terms, the position is
/// close-pending until the fill (add_margin still allowed), the close is
/// reserved as a pending sell, and the D9 line is close_position's.
#[tokio::test]
async fn execute_close_credits_collateral_not_tokens() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let pos = house(&mut base, &alice, LONG, 100, 10).await;
    // $750 of margin and a $3.75 open fee
    let free0 = balance(&mut base, &alice).await;
    assert_eq!(free0, 20_000 * USDC - 753_750_000);
    let t_c = now(&mut base).await;
    let (ix, order) = commit_close_ix_for(&mut base, &alice.key(), pos, 0).await;
    let ev: Vec<OrderCommitted> = send_events(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!((o.kind, o.side as u8, o.nonce, o.size, o.position), (OrderKind::Close, LONG, 1, 100 * CONTRACT, pos));
    assert_eq!((o.acceptable_price, o.max_collateral, o.leverage, o.reserved, o.keeper_fee), (0, 0, 0, KEEPER_FEE, KEEPER_FEE));
    assert_eq!((o.referrer, o.referral_discount_bps, o.referral_reward_bps), (Pubkey::default(), 0, 0));
    assert_eq!((o.committed_at, o.anchor_publish_time, o.target_time, o.exec_deadline), (t_c, t_c, t_c + DELAY, t_c + DELAY + WINDOW + EXEC_GRACE_SECS));
    assert_eq!((ev.len(), ev[0].kind, ev[0].side, ev[0].size, ev[0].reserved), (1, 1, LONG, 100 * CONTRACT, KEEPER_FEE));
    assert_eq!(position(&mut base, pos).await.close_order_nonce, 1);
    let m = market(&mut base).await;
    assert_eq!((m.pending_sell_size, m.pending_buy_size, m.pending_long_oi, m.pending_short_oi), (100 * CONTRACT, 0, 0, 0));
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.collateral_balance, u.reserved_collateral, u.order_nonce, u.pending_house_notional), (free0 - KEEPER_FEE, KEEPER_FEE, 1, 0));
    // A close-pending position takes more margin
    add_margin(&mut base, &alice, pos, USDC).await.unwrap();
    assert_eq!(position(&mut base, pos).await.collateral, 751 * USDC);

    // $76 at t*: PnL +$100, close fee $3.75
    qualify_at(&mut base, order, 76.0).await;
    let (tokens0, vault0) = (token_balance(&mut base, alice.tokens).await, vault_token_balance(&mut base).await);
    let lamports0 = lamports(&mut base, alice.key()).await;
    let logs = execute_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    let c = closed_in(&logs);
    let payout = 751 * USDC + 100 * USDC - 3_750_000;
    assert_eq!((c.position, c.owner, c.mark, c.exec_price, c.pnl, c.fee, c.payout, c.deficit, c.settled_close), (pos, alice.key(), usd(76.0), usd(76.0), 100 * USDC as i64, 3_750_000, payout, 0, false));
    assert_eq!((e.kind, e.position, e.oracle_price, e.fill_price, e.exec_price), (1, pos, usd(76.0), usd(76.0), usd(76.0)));
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, KEEPER_FEE));
    if is_sbf() {
        // close_position's line, byte for byte (D9): Settlement is the payout
        // before the keeper fee
        let line = format!("Program log: Position closed: PnL={}, Funding=0, Fee=3750000, Settlement={}", 100 * USDC, payout);
        assert!(logs.contains(&line), "{:?}", logs);
    }

    // Into the free balance; no token moved
    assert_eq!(balance(&mut base, &alice).await, free0 - USDC + payout - KEEPER_FEE);
    assert_eq!(balance(&mut base, &keeper).await, KEEPER_FEE);
    assert_eq!((token_balance(&mut base, alice.tokens).await, vault_token_balance(&mut base).await), (tokens0, vault0));
    let p = position(&mut base, pos).await;
    assert!(p.status == PositionStatus::Closed);
    assert_eq!(p.close_order_nonce, 0);
    let u = user(&mut base, &alice.key()).await;
    assert_eq!((u.reserved_collateral, u.house_entry_notional), (0, 0));
    assert_eq!(market(&mut base).await.pending_sell_size, 0);
    assert!(!exists(&mut base, order).await);
    assert_eq!(lamports(&mut base, alice.key()).await - lamports0, rents(&mut base).await.0);
    // The open fee and the close fee, both to insurance (neutral target)
    assert_eq!(market(&mut base).await.insurance_fund, 7_500_000);
    assert_buckets(&mut base).await;
}

/// Every refusal of commit_close, each leaving the user, the market and the
/// position as they were: the nonce, another owner, the pinned account,
/// ClockBehindFeed, an Opening position (PositionNotOpen), a second close
/// (ClosePending, which close_position also refuses now), a closed position,
/// a closed session at the clock and at t*, settlement. A paused market
/// takes a close, and executes it.
#[tokio::test]
async fn commit_close_refusals() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let pos = house(&mut base, &alice, LONG, 10, 10).await;
    let p2 = house(&mut base, &alice, SHORT, 10, 10).await;
    let p3 = house(&mut base, &alice, LONG, 5, 10).await;
    let p4 = house(&mut base, &alice, SHORT, 5, 10).await;
    let keys = [alice.user, base.market, pos];
    let refused = |r: Result<(), BanksClientError>| custom_error(r);
    let cases: Vec<(&str, Pubkey, CommitCloseParams, u32)> = vec![
        ("stale nonce", alice.key(), close_params(0, 0), perr(PerpsError::OrderNonceMismatch)),
        ("skipped nonce", alice.key(), close_params(2, 0), perr(PerpsError::OrderNonceMismatch)),
        ("not the owner", bob.key(), close_params(1, 0), perr(PerpsError::Unauthorized)),
    ];
    for (what, signer, params, want) in cases {
        let before = snapshot(&mut base, &keys).await;
        let ix = commit_close_ix(&base, &signer, pos, params, None);
        let kp = if signer == bob.key() { &bob.kp } else { &alice.kp };
        assert_eq!(refused(send(&mut base.ctx, &[ix], &[kp]).await), want, "{}", what);
        assert_eq!(snapshot(&mut base, &keys).await, before, "{}", what);
    }
    // Not the pinned account
    let mut ix = commit_close_ix(&base, &alice.key(), pos, close_params(1, 0), None);
    ix.accounts[5].pubkey = Pubkey::new_unique();
    assert_eq!(refused(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::InvalidOracleAccount));
    // ClockBehindFeed: the pinned feed min_delay + 1 ahead of the clock
    let t = now(&mut base).await;
    price_at(&mut base, 75.0, t + DELAY + 1).await;
    assert_eq!(commit_err(commit_close(&mut base, &alice, pos, 0).await), perr(PerpsError::ClockBehindFeed));
    price_at(&mut base, 75.0, t).await;

    // An Opening position (an open order's) is not Open
    let open_order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let opening = load_order(&mut base, open_order).await.position;
    assert_eq!(commit_err(commit_close(&mut base, &alice, opening, 0).await), perr(PerpsError::PositionNotOpen));

    // A close commits; a second is ClosePending, and so is close_position
    let order = commit_close(&mut base, &alice, pos, 0).await.unwrap();
    assert_eq!(position(&mut base, pos).await.close_order_nonce, 2);
    assert_eq!(commit_err(commit_close(&mut base, &alice, pos, 0).await), perr(PerpsError::ClosePending));
    let ix = close_ix(&base, &alice, pos);
    assert_eq!(refused(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::ClosePending));
    // A closed position
    let gone = house(&mut base, &alice, SHORT, 1, 10).await;
    close(&mut base, &alice, gone).await.unwrap();
    assert_eq!(commit_err(commit_close(&mut base, &alice, gone, 0).await), perr(PerpsError::PositionAlreadyClosed));
    execute_at(&mut base, &keeper, order).await.filled();

    // Paused: a close commits and executes (a pause only stops new positions)
    let guardian = base.guardian.insecure_clone();
    pause(&mut base, &guardian).await.unwrap();
    let paused = commit_close(&mut base, &alice, p2, 0).await.unwrap();
    execute_at(&mut base, &keeper, paused).await.filled();
    assert!(position(&mut base, p2).await.status == PositionStatus::Closed);

    // Sessions (and unpaused): closed at the clock, then open at the clock
    // but not at t*; a second earlier, t* is the last second of the session
    configure(&mut base, cme_config()).await.unwrap();
    set_time(&mut base, SATURDAY).await;
    assert_eq!(commit_err(commit_close(&mut base, &alice, p3, 0).await), perr(PerpsError::MarketClosed));
    set_time(&mut base, FRIDAY_CLOSE - DELAY).await;
    assert_eq!(commit_err(commit_close(&mut base, &alice, p3, 0).await), perr(PerpsError::MarketClosed));
    set_time(&mut base, FRIDAY_CLOSE - DELAY - 1).await;
    let last = commit_close(&mut base, &alice, p3, 0).await.unwrap();
    assert_eq!(load_order(&mut base, last).await.target_time, FRIDAY_CLOSE - 1);

    // Settled: closes go through close_settled_position
    settle(&mut base, 75 * USDC).await.unwrap();
    assert_eq!(commit_err(commit_close(&mut base, &alice, p4, 0).await), perr(PerpsError::MarketSettled));
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Referral (D57 (9))
// ---------------------------------------------------------------------------

/// The referral is fixed at commit and paid inside the program:
///
/// - commit needs the code the owner's UserReferral names (missing or
///   another code: ReferralAccountsRequired);
/// - execute needs the referrer's UserAccount in `referrer_user` (missing,
///   substituted or read-only: refused), so the executor can neither drop
///   the reward nor send it elsewhere, and the referrer closing its token
///   account changes nothing;
/// - the reward is credited to the referrer's UserAccount, or, when it has
///   none in the market, goes into the fee split, the discount the same;
/// - a referral applied after the commit changes nothing;
/// - a referrer executing the order itself, its UserAccount in both slots,
///   gets both the keeper fee and the reward.
#[tokio::test]
async fn referral_is_fixed_at_commit_and_paid_inside_the_program() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let referrer = trader(&mut base, 0).await;
    let code = create_code(&mut base, &referrer.kp, "REFA").await;
    apply_code(&mut base, &alice.kp, code).await;
    let pos = house(&mut base, &alice, LONG, 100, 10).await;

    // Commit: the code is required, and must be alice's
    let n = next_nonce(&mut base, &alice.key()).await;
    let ix = commit_close_ix(&base, &alice.key(), pos, close_params(n, 0), None);
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::ReferralAccountsRequired));
    let other = funded_keypair(&mut base).await;
    let other_code = create_code(&mut base, &other, "REFB").await;
    let ix = commit_close_ix(&base, &alice.key(), pos, close_params(n, 0), Some(other_code));
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&alice.kp]).await), perr(PerpsError::ReferralAccountsRequired));
    let order = commit_close(&mut base, &alice, pos, 0).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!((o.referrer, o.referral_discount_bps, o.referral_reward_bps), (referrer.key(), 1_000, 2_000));

    // Execute: referrer_user missing, substituted or read-only is refused
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    let good = execute_order_ix(&base, &keeper.key(), order, &o, update, true);
    let slot = good.accounts.len() - 1;
    assert_eq!(good.accounts[slot], AccountMeta::new(referrer.user, false));
    let keys = [order, pos, alice.user, keeper.user, referrer.user, base.market, base.lp_pool];
    let before = snapshot(&mut base, &keys).await;
    for (what, meta, want) in [
        ("missing", AccountMeta::new_readonly(perps_core::ID, false), perr(PerpsError::ReferralAccountsRequired)),
        ("the keeper's account", AccountMeta::new(keeper.user, false), perr(PerpsError::ReferralAccountsRequired)),
        ("the referrer's wallet", AccountMeta::new(referrer.key(), false), perr(PerpsError::ReferralAccountsRequired)),
        ("read-only", AccountMeta::new_readonly(referrer.user, false), anchor_err(AnchorError::ConstraintMut)),
    ] {
        let mut ix = good.clone();
        ix.accounts[slot] = meta;
        assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), want, "{}", what);
        assert_eq!(snapshot(&mut base, &keys).await, before, "{}", what);
    }
    // The referrer's token account is irrelevant: it closes it
    let close_tokens = spl_token::instruction::close_account(&spl_token::ID, &referrer.tokens, &referrer.key(), &referrer.key(), &[]).unwrap();
    send(&mut base.ctx, &[close_tokens], &[&referrer.kp]).await.unwrap();
    let insurance0 = market(&mut base).await.insurance_fund;
    let logs = send_logs(&mut base.ctx, &[good], &[&keeper.kp]).await.unwrap();
    let e = outcome_in(&logs).filled();
    // $7,500 at 5 bps: $3.75, less 10%: $3.375; 20% of it to the referrer
    let c = closed_in(&logs);
    assert_eq!((c.fee, c.referral_paid, c.payout), (3_375_000, 675_000, 750 * USDC - 3_375_000));
    let r: Vec<ReferralRewarded> = events_in(&logs);
    assert_eq!(r.len(), 1);
    let r = &r[0];
    assert_eq!((r.order, r.position, r.owner, r.referrer), (order, pos, alice.key(), referrer.key()));
    assert_eq!((r.volume, r.fee, r.reward, r.credited), (7_500 * USDC, 3_375_000, 675_000, true));
    assert_eq!(e.keeper_fee, KEEPER_FEE);
    assert_eq!(balance(&mut base, &referrer).await, 675_000);
    assert_eq!(market(&mut base).await.insurance_fund - insurance0, 3_375_000 - 675_000);

    // A referral applied after the commit changes nothing
    let bob = trader(&mut base, 1_000 * USDC).await;
    let bp = house(&mut base, &bob, SHORT, 10, 10).await;
    let bo = commit_close(&mut base, &bob, bp, 0).await.unwrap();
    apply_code(&mut base, &bob.kp, code).await;
    let logs = execute_at_logs(&mut base, &keeper, bo).await;
    assert_eq!((closed_in(&logs).fee, closed_in(&logs).referral_paid), (close_fee_at_75(10), 0));
    assert!(events_in::<ReferralRewarded>(&logs).is_empty());
    assert_eq!(balance(&mut base, &referrer).await, 675_000);

    // A referrer with no UserAccount in the market: the reward goes into the
    // fee split, the discount stands
    let sybil = funded_keypair(&mut base).await;
    let sybil_code = create_code(&mut base, &sybil, "REFC").await;
    let carol = trader(&mut base, 1_000 * USDC).await;
    apply_code(&mut base, &carol.kp, sybil_code).await;
    let cp = house(&mut base, &carol, LONG, 10, 10).await;
    let co = commit_close(&mut base, &carol, cp, 0).await.unwrap();
    let insurance0 = market(&mut base).await.insurance_fund;
    let logs = execute_at_logs(&mut base, &keeper, co).await;
    let c = closed_in(&logs);
    assert_eq!((c.fee, c.referral_paid), (337_500, 0));
    let r: Vec<ReferralRewarded> = events_in(&logs);
    assert_eq!((r[0].referrer, r[0].fee, r[0].reward, r[0].credited), (sybil.pubkey(), 337_500, 67_500, false));
    assert_eq!(market(&mut base).await.insurance_fund - insurance0, 337_500);
    let sybil_user = user_pda(&sybil.pubkey(), &base.market);
    assert!(!exists(&mut base, sybil_user).await);

    // The referrer executes its referee's close: its UserAccount is both the
    // keeper account and referrer_user, and takes the fee and the reward
    let dave = trader(&mut base, 1_000 * USDC).await;
    apply_code(&mut base, &dave.kp, code).await;
    let dp = house(&mut base, &dave, LONG, 10, 10).await;
    let dord = commit_close(&mut base, &dave, dp, 0).await.unwrap();
    let e = execute_at(&mut base, &referrer, dord).await.filled();
    assert_eq!((e.executor, e.keeper_fee), (referrer.key(), KEEPER_FEE));
    assert_eq!(balance(&mut base, &referrer).await, 675_000 + KEEPER_FEE + 67_500);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// The keeper fee (D57 (5))
// ---------------------------------------------------------------------------

/// commit_close reserves min(keeper_fee, free balance). A fill pays the fee
/// out of the payout first, then out of the reserve: a payout under the fee
/// ($0.05), a deficit close (payout 0), a trader with nothing free (the fee
/// all from the payout), a partial reserve under a deficit. A price-bound
/// miss pays it out of the reserve, or nothing when there is none. The owner
/// executing pays none. Nothing reverts.
#[tokio::test]
async fn close_keeper_fee_comes_from_the_payout_then_the_reserve() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let carol = trader(&mut base, 1_000 * USDC).await;
    let dan = trader(&mut base, 1_000 * USDC).await;
    let erin = trader(&mut base, 1_000 * USDC).await;
    let frank = trader(&mut base, 1_000 * USDC).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pb = house(&mut base, &bob, LONG, 10, 10).await;
    let pc = house(&mut base, &carol, LONG, 10, 10).await;
    let pd = house(&mut base, &dan, LONG, 10, 10).await;
    let pe = house(&mut base, &erin, LONG, 10, 10).await;
    let pf = house(&mut base, &frank, LONG, 10, 10).await;
    let mut kept = 0;

    // A payout under the fee: 100 at $75 with $750, closed at $67.538: PnL
    // −$746.20, fee $3.75, payout $0.05, all of it to the keeper and the
    // other $0.05 from the reserve
    let order = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    qualify_at(&mut base, order, 67.538).await;
    let free = balance(&mut base, &alice).await;
    let logs = execute_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    assert_eq!(closed_in(&logs).payout, 50_000);
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, 50_000));
    assert_eq!(balance(&mut base, &alice).await, free + 50_000);
    kept += KEEPER_FEE;
    assert_eq!(balance(&mut base, &keeper).await, kept);

    // A deficit close: no payout, the fee out of the reserve
    let order = commit_close(&mut base, &bob, pb, 0).await.unwrap();
    qualify_at(&mut base, order, 60.0).await;
    let free = balance(&mut base, &bob).await;
    let logs = execute_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    let c = closed_in(&logs);
    assert_eq!((c.payout, c.deficit), (0, 75 * USDC));
    assert_eq!((e.keeper_fee, e.refund), (KEEPER_FEE, 0));
    assert_eq!(balance(&mut base, &bob).await, free);
    kept += KEEPER_FEE;
    assert_eq!(balance(&mut base, &keeper).await, kept);

    // A price-bound miss (a long's close sells at $75, under its $76 floor):
    // the fee out of the reserve; the position stays open and can close again
    let order = commit_close(&mut base, &carol, pc, usd(76.0)).await.unwrap();
    qualify_at(&mut base, order, 75.0).await;
    let free = balance(&mut base, &carol).await;
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund, e.exec_price), (perr(PerpsError::SlippageExceeded), true, KEEPER_FEE, 0, usd(75.0)));
    assert_eq!(balance(&mut base, &carol).await, free);
    kept += KEEPER_FEE;
    let p = position(&mut base, pc).await;
    assert!(p.status == PositionStatus::Open);
    assert_eq!(p.close_order_nonce, 0);
    // The owner executes the next one: no fee
    let o = close_via_order(&mut base, &carol, pc, 0).await.filled();
    assert_eq!(o.keeper_fee, 0);

    // Nothing free: nothing reserved, the fee all from the payout
    let all = balance(&mut base, &dan).await;
    withdraw(&mut base, &dan, all).await.unwrap();
    let order = commit_close(&mut base, &dan, pd, 0).await.unwrap();
    assert_eq!(load_order(&mut base, order).await.reserved, 0);
    let logs = execute_at_logs(&mut base, &keeper, order).await;
    let e = outcome_in(&logs).filled();
    let payout = 75 * USDC - close_fee_at_75(10);
    assert_eq!((closed_in(&logs).payout, e.keeper_fee, e.refund), (payout, KEEPER_FEE, 0));
    assert_eq!(balance(&mut base, &dan).await, payout - KEEPER_FEE);
    kept += KEEPER_FEE;
    // ... and a price-bound miss then pays the keeper nothing
    let all = balance(&mut base, &erin).await;
    withdraw(&mut base, &erin, all).await.unwrap();
    let order = commit_close(&mut base, &erin, pe, usd(76.0)).await.unwrap();
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    assert_eq!((e.trader_caused, e.keeper_fee, e.refund), (true, 0, 0));

    // A partial reserve ($0.04) under a deficit: the keeper gets $0.04
    let all = balance(&mut base, &frank).await;
    withdraw(&mut base, &frank, all - 40_000).await.unwrap();
    let order = commit_close(&mut base, &frank, pf, 0).await.unwrap();
    assert_eq!(load_order(&mut base, order).await.reserved, 40_000);
    qualify_at(&mut base, order, 60.0).await;
    let e = execute_at(&mut base, &keeper, order).await.filled();
    assert_eq!((e.keeper_fee, e.refund), (40_000, 0));
    assert_eq!(balance(&mut base, &frank).await, 0);
    kept += 40_000;
    assert_eq!(balance(&mut base, &keeper).await, kept);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Misses others caused, and the caps
// ---------------------------------------------------------------------------

/// Misses the trader did not cause charge no fee, return the whole reserve,
/// leave the position open and clear its pending close: the profit-close
/// quiet time judged at t* (open + quiet − 1 misses, open + quiet fills), a
/// session an admin closed at t*, an update published across the break, and
/// a winner the pool's cash cannot pay.
#[tokio::test]
async fn others_caused_close_misses_charge_no_fee() {
    let (mut base, alice, keeper) = setup(PoolParams { profit_close_quiet_secs: 300, ..fees() }).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pb = house(&mut base, &bob, SHORT, 100, 10).await;
    let no_fee = |reserved: u64, e: &perps_core::events::OrderNotFilled, reason: u32| {
        assert_eq!((e.reason, e.trader_caused, e.keeper_fee, e.refund), (reason, false, 0, reserved), "{}", reason);
    };
    configure(&mut base, cme_config()).await.unwrap();

    // The quiet time after the Sunday reopen: a winner at t* = open + 299
    set_time(&mut base, SUNDAY_OPEN + 296).await;
    let order = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!(o.target_time, SUNDAY_OPEN + 299);
    qualify_at(&mut base, order, 76.0).await;
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    no_fee(o.reserved, &e, perr(PerpsError::ProfitCloseQuiet));
    assert_ne!(e.exec_price, 0);
    let p = position(&mut base, pa).await;
    assert!(p.status == PositionStatus::Open && p.close_order_nonce == 0);
    // At open + 300 it fills
    set_time(&mut base, SUNDAY_OPEN + 297).await;
    let order = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    qualify_at(&mut base, order, 76.0).await;
    execute_at(&mut base, &keeper, order).await.filled();

    // t* on a Saturday by an admin schedule change after the commit
    configure(&mut base, MarketConfigParams::default()).await.unwrap();
    set_time(&mut base, SATURDAY).await;
    let order = commit_close(&mut base, &bob, pb, 0).await.unwrap();
    let reserved = load_order(&mut base, order).await.reserved;
    configure(&mut base, cme_config()).await.unwrap();
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    no_fee(reserved, &e, perr(PerpsError::MarketClosed));
    assert_eq!(e.exec_price, 0);

    // An update published after the weekly close, t* the second before it
    let next_close = FRIDAY_CLOSE + 7 * 86_400;
    set_time(&mut base, next_close - DELAY - 1).await;
    let order = commit_close(&mut base, &bob, pb, 0).await.unwrap();
    let o = load_order(&mut base, order).await;
    set_clock(&mut base, next_close + 1).await;
    set_pinned_window(&mut base, o.target_time - 1, next_close + 1).await;
    let e = execute_now(&mut base, &keeper, order).await.unwrap().not_filled();
    no_fee(o.reserved, &e, perr(PerpsError::MarketClosed));
    let p = position(&mut base, pb).await;
    assert!(p.status == PositionStatus::Open && p.close_order_nonce == 0);
    // The keeper was paid for the one fill only
    assert_eq!(balance(&mut base, &keeper).await, KEEPER_FEE);
    assert_buckets(&mut base).await;

    // The pool's cash: $1,000 of it, a matched winner up $1,500
    let mut base = start_seeded(ProgramTest::default(), fees(), K).await;
    let alice = trader(&mut base, 10 * K).await;
    let bob = trader(&mut base, 10 * K).await;
    let keeper = trader(&mut base, 0).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    house(&mut base, &bob, SHORT, 100, 10).await;
    let order = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let o = load_order(&mut base, order).await;
    qualify_at(&mut base, order, 90.0).await;
    let e = execute_at(&mut base, &keeper, order).await.not_filled();
    no_fee(o.reserved, &e, perr(PerpsError::PoolCashInsufficient));
    let p = position(&mut base, pa).await;
    assert!(p.status == PositionStatus::Open && p.close_order_nonce == 0);
    assert_eq!(market(&mut base).await.pending_sell_size, 0);
    assert_buckets(&mut base).await;
}

/// Cap option A on closes (D57 (1)). The net cap, and the weekend cap with
/// the weekend bound on, bind at commit on the
/// worst case of the pending orders trading the same way, and a pending
/// close's reservation is respected by later close commits, close_position
/// and open commits of the same direction; the other direction's pending
/// orders do not count for it. Once committed, a close fills although the
/// t* price leaves B under what the net then needs: the drift option A
/// accepts, not a miss anyone can force.
#[tokio::test]
async fn close_caps_bind_at_commit_not_at_execution() {
    // 0.1 × B ≈ $100,000 of net: 1,333 contracts at $75
    let (mut base, _, keeper) = setup(PoolParams { k_net_bps: 1_000, adl_net_target_bps: 0, ..fees() }).await;
    let carol = trader(&mut base, 10 * K).await;
    let bob = trader(&mut base, 20 * K).await;
    let dan = trader(&mut base, 10 * K).await;
    let erin = trader(&mut base, 5 * K).await;
    let pc = house(&mut base, &carol, SHORT, 1_000, 10).await;
    let pb = house(&mut base, &bob, LONG, 2_000, 10).await;
    let pd = house(&mut base, &dan, SHORT, 1_000, 10).await;
    // Net 0. carol's close buys 1,000: $75,000 of net, fits
    let order = commit_close(&mut base, &carol, pc, 0).await.unwrap();
    assert_eq!(market(&mut base).await.pending_buy_size, 1_000 * CONTRACT);
    // dan's would take it to 2,000 with carol's: refused at commit and at once
    let exposure = perr(PerpsError::PoolExposureLimit);
    assert_eq!(commit_err(commit_close(&mut base, &dan, pd, 0).await), exposure);
    let ix = close_ix(&base, &dan, pd);
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&dan.kp]).await), exposure);
    // A long open counts it too: 1,000 + 334 is $100,050
    assert_eq!(commit_err(commit_open(&mut base, &erin, LONG, 334 * CONTRACT, 10_000, usd(76.0), 3_000 * USDC).await), exposure);
    let erin_order = commit_open(&mut base, &erin, LONG, 333 * CONTRACT, 10_000, usd(76.0), 3_000 * USDC).await.unwrap();
    // bob's close sells: the pending buys are the other direction and do not
    // offset it, so 2,000 of net short is refused
    assert_eq!(commit_err(commit_close(&mut base, &bob, pb, 0).await), exposure);
    execute_at(&mut base, &keeper, order).await.filled();
    execute_now(&mut base, &keeper, erin_order).await.unwrap().filled();
    let m = market(&mut base).await;
    assert_eq!((m.pending_buy_size, m.pending_sell_size), (0, 0));
    assert_eq!(m.long_open_interest - m.short_open_interest, 1_333 * CONTRACT);
    assert_buckets(&mut base).await;

    // The drift: $100,000 of LP capital, a 1× net cap. bob long 1,000,
    // carol short 200 at 2x: net 800. carol's close (a buy) takes it to
    // 1,000, $75,000 at the pinned $75
    let mut base = start_seeded(ProgramTest::default(), PoolParams { k_net_bps: 10_000, ..fees() }, 100 * K).await;
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 10 * K).await;
    let carol = trader(&mut base, 10 * K).await;
    house(&mut base, &bob, LONG, 1_000, 10).await;
    let pc = house(&mut base, &carol, SHORT, 200, 2).await;
    let order = commit_close(&mut base, &carol, pc, 0).await.unwrap();
    // $90 at t*: the traders are up $12,000, B is about $88,000, and 1,000
    // of net is $90,000: the cap, checked now, would refuse the close
    qualify_at(&mut base, order, 90.0).await;
    let v = pool_view_at(&mut base, usd(90.0)).await;
    assert!(!pool_math::net_cap_ok(90_000 * USDC as u128, 10_000, v.b), "B {}", v.b);
    let logs = execute_at_logs(&mut base, &keeper, order).await;
    outcome_in(&logs).filled();
    // $7,500 − $3,000 − $7.50
    assert_eq!(closed_in(&logs).payout, 7_500 * USDC - 3_000 * USDC - 7_500_000);
    assert_buckets(&mut base).await;

    // The weekend cap (orders/mod.rs exposure_caps_bind_at_commit): with the
    // 20% weekend margin G = 20%, so α 10% caps net at 0.5 × B, $500,000,
    // 6,666 contracts. Net 0; carol's close reserves 3,400 of buys, so dan's
    // 3,300 more reach 6,700 and are refused at commit
    let params = PoolParams { weekend_cap_window_secs: 86_400, weekend_lp_loss_bps: 1_000, k_net_bps: 10_000, ..fees() };
    let (mut base, _, keeper) = setup(params).await;
    configure(&mut base, cme_config()).await.unwrap();
    let carol = trader(&mut base, 30 * K).await;
    let bob = trader(&mut base, 60 * K).await;
    let dan = trader(&mut base, 30 * K).await;
    let pc = house(&mut base, &carol, SHORT, 3_400, 10).await;
    house(&mut base, &bob, LONG, 6_700, 10).await;
    let pd = house(&mut base, &dan, SHORT, 3_300, 10).await;
    let order = commit_close(&mut base, &carol, pc, 0).await.unwrap();
    assert_eq!(commit_err(commit_close(&mut base, &dan, pd, 0).await), perr(PerpsError::PoolWeekendExposureLimit));
    execute_at(&mut base, &keeper, order).await.filled();
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Venue legs, settlement, liquidation
// ---------------------------------------------------------------------------

/// A venue fill's legs (`vposition`, `vmaker`) close through commit_close
/// like a house position: no seeds check, the payout to each owner's free
/// balance, no house notional moved.
#[tokio::test]
async fn venue_legs_close_through_commit_close() {
    let mut pt = ProgramTest::default();
    pt.prefer_bpf(false);
    pt.add_program("relay", crate::venue::RELAY, solana_program_test::processor!(crate::venue::relay));
    pt.prefer_bpf(is_sbf());
    let mut base = start_with(pt, fees()).await;
    let venue = register_venue(&mut base, &crate::venue::RELAY, default_venue_params()).await;
    let alice = trader(&mut base, 10 * K).await;
    let maker = trader(&mut base, 10 * K).await;
    let keeper = trader(&mut base, 0).await;
    let t = now(&mut base).await;
    approve(&mut base, &alice.kp, &venue, ROLE_TAKER, approval_params(100_000 * USDC, t)).await.unwrap();
    approve(&mut base, &maker.kp, &venue, ROLE_MAKER, approval_params(100_000 * USDC, t)).await.unwrap();
    let fa = fill_accounts(&base, &crate::venue::RELAY, &alice.key(), &maker.key(), 1);
    let params = VenueFillParams { size: 10 * CONTRACT, price: 75_000_000, taker_side: 0, taker_leverage: 10_000, maker_leverage: 10_000, position_nonce: 1 };
    crate::venue::relay_fill(&mut base, &crate::venue::RELAY, &fa, params, &[]).await.unwrap();
    let (vpos, vmaker) = (fa.taker_position, fa.maker_position);
    assert_eq!((vpos, vmaker), (vposition(&alice.key(), &base.market, 1), crate::support::vmaker(&vpos)));
    for (t, p) in [(&alice, vpos), (&maker, vmaker)] {
        let q = position(&mut base, p).await;
        assert!(q.status == PositionStatus::Open && q.execution_source == perps_core::state::ExecutionSource::Venue);
        let order = commit_close(&mut base, t, p, 0).await.unwrap();
        let free = balance(&mut base, t).await;
        let logs = execute_at_logs(&mut base, &keeper, order).await;
        outcome_in(&logs).filled();
        let c = closed_in(&logs);
        assert_eq!(c.position, p);
        assert_eq!(balance(&mut base, t).await, free + c.payout - KEEPER_FEE + KEEPER_FEE);
        assert!(position(&mut base, p).await.status == PositionStatus::Closed);
        assert_eq!(user(&mut base, &t.key()).await.house_entry_notional, 0);
    }
    let m = market(&mut base).await;
    assert_eq!((m.long_open_interest, m.short_open_interest), (0, 0));
    assert_buckets(&mut base).await;
}

/// Settlement with closes pending: close_settled_position closes a
/// close-pending position at the settlement price and clears the nonce; the
/// order then resolves in execute_order with no price and no fee
/// (CAUSE_SETTLED). Another pending close is cancelled early by
/// cancel_expired, after which close_settled_position closes its position.
#[tokio::test]
async fn settlement_voids_pending_closes() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let bob = trader(&mut base, 1_000 * USDC).await;
    let pa = house(&mut base, &alice, LONG, 10, 10).await;
    let pb = house(&mut base, &bob, SHORT, 10, 10).await;
    let oa = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let ob = commit_close(&mut base, &bob, pb, 0).await.unwrap();
    let reserved = load_order(&mut base, oa).await.reserved;
    settle(&mut base, 75 * USDC).await.unwrap();

    let free = balance(&mut base, &alice).await;
    close_settled(&mut base, &alice.key(), pa).await.unwrap();
    let p = position(&mut base, pa).await;
    assert!(p.status == PositionStatus::Closed);
    assert_eq!(p.close_order_nonce, 0);
    let payout = 75 * USDC - close_fee_at_75(10);
    assert_eq!(balance(&mut base, &alice).await, free + payout);
    let e = execute_at(&mut base, &keeper, oa).await.cancelled();
    assert_eq!((e.cause, e.refund, e.kind), (OrderCancelled::CAUSE_SETTLED, reserved, 1));
    assert_eq!(balance(&mut base, &alice).await, free + payout + reserved);
    assert_eq!(balance(&mut base, &keeper).await, 0);

    // cancel_expired before the deadline, then the settled close
    let e = cancel(&mut base, &keeper, ob).await.unwrap().cancelled();
    assert_eq!(e.cause, OrderCancelled::CAUSE_SETTLED);
    assert_eq!(position(&mut base, pb).await.close_order_nonce, 0);
    close_settled(&mut base, &bob.key(), pb).await.unwrap();
    let m = market(&mut base).await;
    assert_eq!((m.pending_buy_size, m.pending_sell_size), (0, 0));
    for t in [&alice, &bob] {
        assert_eq!(user(&mut base, &t.key()).await.reserved_collateral, 0);
    }
    assert_buckets(&mut base).await;
}

/// Stage 1 with a 2% penalty and a 20% minimum slice; under it a $100
/// remainder closes in full (liq_freshness/mod.rs `staged`).
fn staged() -> PoolParams {
    PoolParams {
        backstop_threshold_bps: 6_667,
        liq_penalty_bps: 200,
        liq_keeper_share_bps: 2_000,
        min_liq_slice_bps: 2_000,
        liq_min_remaining_notional: 100 * USDC,
        ..fees()
    }
}

/// D57 (11) with real orders: a partial liquidation keeps the pending
/// close, which then closes what is left (its reservation released in
/// full); a full liquidation voids it, and cancel_expired (early) or
/// execute_order then resolve it with no price and no fee
/// (CAUSE_POSITION_GONE).
#[tokio::test]
async fn liquidation_keeps_or_voids_a_pending_close() {
    let (mut base, alice, keeper) = setup(staged()).await;
    let bob = trader(&mut base, 100 * USDC).await;
    let carol = trader(&mut base, 100 * USDC).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pb = house(&mut base, &bob, LONG, 1, 10).await;
    let pc = house(&mut base, &carol, LONG, 1, 10).await;
    let oa = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let ob = commit_close(&mut base, &bob, pb, 0).await.unwrap();
    let oc = commit_close(&mut base, &carol, pc, 0).await.unwrap();
    assert_eq!(market(&mut base).await.pending_sell_size, 102 * CONTRACT);
    set_price(&mut base, 71.0).await;
    // Partial: alice keeps her close
    liquidate(&mut base, &keeper, &alice.key(), pa).await.unwrap();
    let a = position(&mut base, pa).await;
    assert!(a.status == PositionStatus::Open && a.size < 100 * CONTRACT);
    assert_eq!(a.close_order_nonce, 1);
    // Full: bob's and carol's are void
    for (t, p) in [(&bob, pb), (&carol, pc)] {
        liquidate(&mut base, &keeper, &t.key(), p).await.unwrap();
        let q = position(&mut base, p).await;
        assert!(q.status == PositionStatus::Liquidated);
        assert_eq!(q.close_order_nonce, 0);
    }
    let gone = OrderCancelled::CAUSE_POSITION_GONE;
    let kept = balance(&mut base, &keeper).await;
    let reserved = load_order(&mut base, ob).await.reserved;
    let e = cancel(&mut base, &keeper, ob).await.unwrap().cancelled();
    assert_eq!((e.cause, e.refund), (gone, reserved));
    let e = execute_at(&mut base, &keeper, oc).await.cancelled();
    assert_eq!((e.cause, e.by), (gone, keeper.key()));
    assert_eq!(balance(&mut base, &keeper).await, kept);
    // alice's closes the remainder at t*
    let logs = execute_at_logs(&mut base, &keeper, oa).await;
    outcome_in(&logs).filled();
    assert_eq!(closed_in(&logs).position, pa);
    let a = position(&mut base, pa).await;
    assert!(a.status == PositionStatus::Closed);
    let m = market(&mut base).await;
    assert_eq!((m.pending_sell_size, m.long_open_interest), (0, 0));
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Totality
// ---------------------------------------------------------------------------

/// Revert-path audit for closes: after the commits the owner withdraws all
/// their free collateral, empties and closes their token account and drains
/// their SOL; the referrer closes its token account and only then creates
/// its UserAccount in the market. Both qualifying executions succeed, a fill
/// (the reward credited to the new UserAccount) and a price-bound miss.
#[tokio::test]
async fn the_owner_and_referrer_cannot_make_a_close_revert() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let referrer = funded_keypair(&mut base).await;
    let code = create_code(&mut base, &referrer, "REVT").await;
    apply_code(&mut base, &alice.kp, code).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pb = house(&mut base, &alice, SHORT, 10, 10).await;
    let fill = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    // A short's close buys: a $74 ceiling misses at $75
    let miss = commit_close(&mut base, &alice, pb, usd(74.0)).await.unwrap();

    let free = balance(&mut base, &alice).await;
    withdraw(&mut base, &alice, free).await.unwrap();
    let sink = Keypair::new();
    let sink_tokens = token_account(&mut base, &sink.pubkey(), 0).await;
    let ixs = [
        spl_token::instruction::transfer(&spl_token::ID, &alice.tokens, &sink_tokens, &alice.key(), &[], free).unwrap(),
        spl_token::instruction::close_account(&spl_token::ID, &alice.tokens, &sink.pubkey(), &alice.key(), &[]).unwrap(),
    ];
    send(&mut base.ctx, &ixs, &[&alice.kp]).await.unwrap();
    let all = lamports(&mut base, alice.key()).await;
    send(&mut base.ctx, &[system_instruction::transfer(&alice.key(), &sink.pubkey(), all)], &[&alice.kp]).await.unwrap();
    let rtokens = token_account(&mut base, &referrer.pubkey(), 0).await;
    let close_tokens = spl_token::instruction::close_account(&spl_token::ID, &rtokens, &referrer.pubkey(), &referrer.pubkey(), &[]).unwrap();
    send(&mut base.ctx, &[close_tokens], &[&referrer]).await.unwrap();
    init_user(&mut base, &referrer).await;

    let logs = execute_at_logs(&mut base, &keeper, fill).await;
    outcome_in(&logs).filled();
    let c = closed_in(&logs);
    let r: Vec<ReferralRewarded> = events_in(&logs);
    assert!(r[0].credited);
    assert_eq!(user(&mut base, &referrer.pubkey()).await.collateral_balance, c.referral_paid);
    let e = execute_now(&mut base, &keeper, miss).await.unwrap().not_filled();
    assert_eq!((e.reason, e.keeper_fee), (perr(PerpsError::SlippageExceeded), KEEPER_FEE));
    // The payout less the fee, the miss's reserve less its fee, the fill's reserve
    assert_eq!(balance(&mut base, &alice).await, c.payout - KEEPER_FEE + KEEPER_FEE);
    assert_eq!(lamports(&mut base, alice.key()).await, 2 * rents(&mut base).await.0);
    assert_buckets(&mut base).await;
}

/// The no-age test milestone 4 left to execute_order: an open and a close
/// each fill from a qualifying update the keeper posted (published at
/// t* + 1), executed a second before the deadline, when the update is older
/// than `liq_max_age` (the window, not an age, bounds it); the pinned
/// account's bytes are unchanged throughout.
#[tokio::test]
async fn an_old_update_in_the_window_fills_opens_and_closes() {
    let mut base = receiver_market().await;
    let alice = trader(&mut base, 2 * K).await;
    let keeper = trader(&mut base, 0).await;
    let pinned = base.oracle;
    let before = raw(&mut base, pinned).await.unwrap().data;
    let age = market(&mut base).await.liq_max_age() as i64;
    let order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let mut position_key = Pubkey::default();
    for kind in [OrderKind::Open, OrderKind::Close] {
        let order = if kind == OrderKind::Open { order } else { commit_close(&mut base, &alice, position_key, 0).await.unwrap() };
        let o = load_order(&mut base, order).await;
        let view = update_view(OIL_FEED_ID, pyth_dollars(75.0), 0, -8, o.target_time + 1, o.target_time - 1);
        let update = post_update(&mut base, &view, PYTH_RECEIVER_PRO);
        set_clock(&mut base, o.exec_deadline - 1).await;
        assert!(o.exec_deadline - 1 - (o.target_time + 1) > age);
        let ix = execute_order_ix(&base, &keeper.key(), order, &o, update, true);
        let e = outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()).filled();
        assert_eq!((e.kind, e.publish_time, e.oracle_price), (kind as u8, o.target_time + 1, 75 * USDC));
        assert_eq!(raw(&mut base, pinned).await.unwrap().data, before);
        position_key = o.position;
    }
    assert!(position(&mut base, position_key).await.status == PositionStatus::Closed);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Levers (milestone 9 under option A)
// ---------------------------------------------------------------------------

/// settle_pnl_cannot_flip_an_order: a permissionless settle_position_pnl of
/// a loser, run by the executor in the same transaction, moves the pool's B
/// but not an order's outcome. Two identical opens and two identical closes
/// share one t*; the first of each executes alone, the second after the
/// settle: the same fill. The caps are not re-checked at execution (cap
/// option A), and the open's freeze uses its commit's peak.
#[tokio::test]
async fn settle_pnl_cannot_flip_an_order() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let dave = trader(&mut base, 10 * K).await;
    let c1 = trader(&mut base, K).await;
    let c2 = trader(&mut base, K).await;
    let dp = house(&mut base, &dave, SHORT, 1_000, 10).await;
    let p1 = house(&mut base, &c1, SHORT, 100, 10).await;
    let p2 = house(&mut base, &c2, SHORT, 100, 10).await;
    let n = next_nonce(&mut base, &alice.key()).await;
    let ixs = [
        commit_order_ix(&base, &alice.key(), open_params(n, LONG, 100 * CONTRACT, 10_000, usd(77.0), 1_000 * USDC)),
        commit_order_ix(&base, &alice.key(), open_params(n + 1, LONG, 100 * CONTRACT, 10_000, usd(77.0), 1_000 * USDC)),
        commit_close_ix(&base, &c1.key(), p1, close_params(1, 0), None),
        commit_close_ix(&base, &c2.key(), p2, close_params(1, 0), None),
    ];
    send(&mut base.ctx, &ixs, &[&alice.kp, &c1.kp, &c2.kp]).await.unwrap();
    let opens = [order_pda(&alice.key(), &base.market, n), order_pda(&alice.key(), &base.market, n + 1)];
    let closes = [order_pda(&c1.key(), &base.market, 1), order_pda(&c2.key(), &base.market, 1)];
    let o = load_order(&mut base, opens[0]).await;
    assert_eq!(o.target_time, load_order(&mut base, closes[1]).await.target_time);
    // $76 at t*: the shorts lose
    qualify_at(&mut base, opens[0], 76.0).await;
    set_clock(&mut base, o.target_time).await;
    set_pinned_window(&mut base, o.target_time - 1, o.target_time).await;
    let exec = |base: &Base, order: Pubkey, o: &PendingOrder| execute_order_ix(base, &keeper.key(), order, o, base.oracle, true);
    let (oo1, oc1) = (load_order(&mut base, opens[0]).await, load_order(&mut base, closes[0]).await);
    let ixs = [exec(&base, opens[0], &oo1), exec(&base, closes[0], &oc1)];
    let first = send_logs(&mut base.ctx, &ixs, &[&keeper.kp]).await.unwrap();
    let b_before = pool_view_at(&mut base, usd(76.0)).await.b;
    let (oo2, oc2) = (load_order(&mut base, opens[1]).await, load_order(&mut base, closes[1]).await);
    let ixs = [settle_pnl_ix(&base, &keeper.key(), dp), exec(&base, opens[1], &oo2), exec(&base, closes[1], &oc2)];
    let second = send_logs(&mut base.ctx, &ixs, &[&keeper.kp]).await.unwrap();
    let settled: Vec<PositionPnlSettled> = events_in(&second);
    assert!(settled.len() == 1 && settled[0].loss > 0);
    assert_ne!(pool_view_at(&mut base, usd(76.0)).await.b, b_before, "the settle moved B");
    let fills = |logs: &[String]| events_in::<perps_core::events::OrderExecuted>(logs);
    let (f1, f2) = (fills(&first), fills(&second));
    assert_eq!((f1.len(), f2.len()), (2, 2));
    for (a, b) in f1.iter().zip(f2.iter()) {
        assert_eq!((a.kind, a.exec_price, a.fill_price, a.keeper_fee, a.refund), (b.kind, b.exec_price, b.fill_price, b.keeper_fee, b.refund));
    }
    let (c1e, c2e) = (closed_in(&first), closed_in(&second));
    assert_eq!((c1e.pnl, c1e.fee, c1e.payout), (c2e.pnl, c2e.fee, c2e.payout));
    assert_buckets(&mut base).await;
}

/// pool_params_apply_is_deterministic: no params change takes effect while
/// an order is live, opens and closes alike.
///
/// - A proposal due before the order's deadline refuses the commit
///   (PoolParamsChangePending), one due at the deadline is accepted.
/// - Between that commit and its execution apply_pool_params cannot land
///   (ParamsTimelocked, also in the executor's own transaction); once it
///   can, the order can no longer execute (PastExecDeadline).
/// - A proposal already due is applied by the commit itself, with the
///   event apply_pool_params emits, and the order fills under the new
///   params.
#[tokio::test]
async fn pool_params_apply_is_deterministic() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let bob = trader(&mut base, 10 * K).await;
    let pos = house(&mut base, &alice, LONG, 100, 10).await;
    let pb = house(&mut base, &bob, SHORT, 100, 10).await;
    let admin = base.admin.insecure_clone();
    propose_pool_params(&mut base, &admin, skewed()).await.unwrap();
    let at = pool(&mut base).await.pending_params_at;
    // exec_deadline − t_c with the pinned feed published at the clock
    let life = DELAY + WINDOW + EXEC_GRACE_SECS;

    set_time(&mut base, at - life + 1).await;
    let keys = [alice.user, base.market, base.lp_pool, pos];
    let before = snapshot(&mut base, &keys).await;
    let pending = perr(PerpsError::PoolParamsChangePending);
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await), pending);
    assert_eq!(commit_err(commit_close(&mut base, &alice, pos, 0).await), pending);
    assert_eq!(snapshot(&mut base, &keys).await, before);

    set_time(&mut base, at - life).await;
    let open_order = commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await.unwrap();
    let close_order = commit_close(&mut base, &alice, pos, 0).await.unwrap();
    let late = commit_open(&mut base, &alice, SHORT, 10 * CONTRACT, 10_000, usd(74.0), 100 * USDC).await.unwrap();
    let o = load_order(&mut base, close_order).await;
    assert_eq!(o.exec_deadline, at);
    // A second before the deadline: apply is still timelocked, alone or in
    // the executor's transaction; both orders fill under the old params
    set_clock(&mut base, at - 1).await;
    set_pinned_window(&mut base, o.target_time - 1, o.target_time).await;
    assert_eq!(custom_error(apply_pool_params(&mut base).await), perr(PerpsError::ParamsTimelocked));
    let apply = ix(perps_core::ID, perps_core::accounts::ApplyPoolParams { market: base.market, lp_pool: base.lp_pool }, perps_core::instruction::ApplyPoolParams {});
    let x = execute_order_ix(&base, &keeper.key(), close_order, &o, base.oracle, true);
    assert_eq!(custom_error(send(&mut base.ctx, &[apply.clone(), x], &[&keeper.kp]).await), perr(PerpsError::ParamsTimelocked));
    for order in [open_order, close_order] {
        let e = execute_now(&mut base, &keeper, order).await.unwrap().filled();
        assert_eq!(e.exec_price, 75 * USDC, "no skew yet");
    }
    // At the deadline apply lands, and the last order can only be cancelled
    set_clock(&mut base, at).await;
    apply_pool_params(&mut base).await.unwrap();
    assert_eq!(custom_error(execute_now(&mut base, &keeper, late).await.map(|_| ())), perr(PerpsError::PastExecDeadline));
    assert_eq!(cancel(&mut base, &keeper, late).await.unwrap().cancelled().cause, OrderCancelled::CAUSE_EXPIRED);

    // Due proposals are applied by the commit: a close's, then an open's
    for (kind, next) in [(OrderKind::Close, fees()), (OrderKind::Open, skewed())] {
        propose_pool_params(&mut base, &admin, next).await.unwrap();
        let due = pool(&mut base).await.pending_params_at;
        set_time(&mut base, due + 7).await;
        let (ix, order) = if kind == OrderKind::Close {
            commit_close_ix_for(&mut base, &bob.key(), pb, 0).await
        } else {
            commit_ix(&mut base, &bob.key(), LONG, 10 * CONTRACT, 10_000, usd(80.0), 100 * USDC).await
        };
        let applied: Vec<PoolParamsApplied> = send_events(&mut base.ctx, &[ix], &[&bob.kp]).await.unwrap();
        assert_eq!(applied.len(), 1, "{:?}", kind);
        assert_eq!((applied[0].params, applied[0].effective_at), (next, due));
        let p = pool(&mut base).await;
        assert_eq!((p.params, p.pending_params_at), (next, 0));
        let o = load_order(&mut base, order).await;
        assert_eq!(o.skew_scale, if kind == OrderKind::Open { next.skew_scale } else { 0 });
        execute_at(&mut base, &keeper, order).await.filled();
    }
    assert_buckets(&mut base).await;
}

/// A Receiver-owned update for `o`'s t* at `dollars` (prev t* − 1, publish
/// t*), posted by the executor.
fn posted_update(base: &mut Base, o: &PendingOrder, dollars: f64) -> Pubkey {
    let view = update_view(OIL_FEED_ID, pyth_dollars(dollars), 0, -8, o.target_time, o.target_time - 1);
    post_update(base, &view, PYTH_RECEIVER_PRO)
}

/// Execute `order` with `update` as `keeper`, and the close it made.
async fn close_filled(base: &mut Base, keeper: &Trader, order: Pubkey, update: Pubkey) -> PositionClosed {
    let o = load_order(base, order).await;
    let ix = execute_order_ix(base, &keeper.key(), order, &o, update, true);
    let logs = send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap();
    outcome_in(&logs).filled();
    closed_in(&logs)
}

/// Review finding: settle_position_pnl re-bases a position's entry at its
/// own price, and the close at t* measured its PnL from there. Whoever
/// settled a close-pending loser at a price on the owner's bad side of the
/// t* price, before t* (the keeper's settle of the largest losers) or after
/// it (the executor, in its own transaction), turned the losing close into
/// a "winner": a ProfitCloseQuiet miss with no fee in the quiet time after a
/// reopen, or a bad-debt haircut of a loss it had already realized.
/// settle_position_pnl now refuses a close-pending position (ClosePending),
/// and every close fills as the identical control order does.
#[tokio::test]
async fn settle_pnl_cannot_rebase_a_pending_close() {
    // The quiet time after the Sunday reopen; a balanced book (no funding)
    let mut base = receiver_market_with(PoolParams { profit_close_quiet_secs: 300, ..fees() }).await;
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 6 * K).await;
    let mut longs = Vec::new();
    for _ in 0..3 {
        let t = trader(&mut base, 2 * K).await;
        let p = house(&mut base, &t, LONG, 100, 10).await;
        longs.push((t, p));
    }
    house(&mut base, &bob, SHORT, 300, 10).await;
    configure(&mut base, cme_config()).await.unwrap();
    set_time(&mut base, SUNDAY_OPEN + 296).await;
    let mut orders = Vec::new();
    for (t, p) in &longs {
        orders.push(commit_close(&mut base, t, *p, 0).await.unwrap());
    }
    let o = load_order(&mut base, orders[0]).await;
    assert_eq!(o.target_time, SUNDAY_OPEN + 299);
    let pending = perr(PerpsError::ClosePending);
    // A second before t*, a settle at $73.90 is refused
    set_clock(&mut base, o.target_time - 1).await;
    pin_receiver_price(&mut base, 73.9, o.target_time - 1).await;
    let ix = settle_pnl_ix(&base, &keeper.key(), longs[1].1);
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&keeper.kp]).await), pending);
    // $74 at t*: each long loses $100. The control fills
    let update = posted_update(&mut base, &o, 74.0);
    set_clock(&mut base, o.target_time).await;
    let control = close_filled(&mut base, &keeper, orders[0], update).await;
    assert_eq!((control.pnl, control.payout), (-100 * USDC as i64, 750 * USDC - 100 * USDC - 3_750_000));
    // At $73 after t*, the executor's settle in its own transaction is
    // refused, and changes nothing
    set_clock(&mut base, o.target_time + 1).await;
    pin_receiver_price(&mut base, 73.0, o.target_time + 1).await;
    let o2 = load_order(&mut base, orders[2]).await;
    let ixs = [settle_pnl_ix(&base, &keeper.key(), longs[2].1), execute_order_ix(&base, &keeper.key(), orders[2], &o2, update, true)];
    assert_eq!(custom_error(send(&mut base.ctx, &ixs, &[&keeper.kp]).await), pending);
    for i in [1, 2] {
        let c = close_filled(&mut base, &keeper, orders[i], update).await;
        assert_eq!((c.pnl, c.bad_debt_hc, c.payout), (control.pnl, 0, control.payout), "{}", i);
    }
    assert_buckets(&mut base).await;

    // Bad debt pending on the short side (not due for write-off): the
    // settle at $73 would have made $100 of a $100 loss a "profit" that
    // repays it
    let mut base = receiver_market_with(fees()).await;
    let keeper = trader(&mut base, 0).await;
    let bob = trader(&mut base, 4 * K).await;
    let alice = trader(&mut base, 2 * K).await;
    let carol = trader(&mut base, 2 * K).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pc = house(&mut base, &carol, LONG, 100, 10).await;
    house(&mut base, &bob, SHORT, 200, 10).await;
    let (lp_pool, t) = (base.lp_pool, now(&mut base).await);
    patch::<LpPool>(&mut base, lp_pool, |p| {
        p.pending_bad_debt_short = 10 * K;
        p.pending_since_short = t;
    })
    .await;
    let oa = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let oc = commit_close(&mut base, &carol, pc, 0).await.unwrap();
    let o = load_order(&mut base, oa).await;
    let update = posted_update(&mut base, &o, 74.0);
    set_clock(&mut base, o.target_time).await;
    let control = close_filled(&mut base, &keeper, oc, update).await;
    set_clock(&mut base, o.target_time + 1).await;
    pin_receiver_price(&mut base, 73.0, o.target_time + 1).await;
    let ixs = [settle_pnl_ix(&base, &keeper.key(), pa), execute_order_ix(&base, &keeper.key(), oa, &o, update, true)];
    assert_eq!(custom_error(send(&mut base.ctx, &ixs, &[&keeper.kp]).await), pending);
    let c = close_filled(&mut base, &keeper, oa, update).await;
    assert_eq!((c.pnl, c.bad_debt_hc, c.payout), (control.pnl, 0, control.payout));
    assert_eq!(c.payout, 750 * USDC - 100 * USDC - 3_750_000);
    assert_buckets(&mut base).await;
}

/// Review finding: deficit-mode ADL is permissionless, the owner included,
/// and closes at the price of the moment, so the owner of a close-pending
/// position, once ADL-eligible, could see the t* price and then ADL it in
/// full at a later, better price, which voided the close with no fee (or
/// move part of it there with a partial slice). A deficit ADL of a
/// close-pending position is now refused (ClosePending), whole or partial,
/// by the owner or anyone else; the close fills at t* like the control.
#[tokio::test]
async fn a_deficit_adl_cannot_reprice_a_pending_close() {
    let mut base = receiver_market_with(fees()).await;
    let alice = trader(&mut base, 2 * K).await;
    let carol = trader(&mut base, 2 * K).await;
    let bob = trader(&mut base, 4 * K).await;
    let keeper = trader(&mut base, 0).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pc = house(&mut base, &carol, LONG, 100, 10).await;
    house(&mut base, &bob, SHORT, 200, 10).await;
    // Bad debt on the short side, seven hours old: the ADL floor has
    // decayed, the write-off is not due
    let (lp_pool, t0) = (base.lp_pool, now(&mut base).await);
    patch::<LpPool>(&mut base, lp_pool, |p| {
        p.pending_bad_debt_short = 10 * K;
        p.pending_since_short = t0 - 7 * 3_600;
    })
    .await;
    let oa = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let oc = commit_close(&mut base, &carol, pc, 0).await.unwrap();
    let o = load_order(&mut base, oa).await;
    // $74 at t*: the closes realize a $100 loss
    let update = posted_update(&mut base, &o, 74.0);
    set_clock(&mut base, o.target_time).await;
    let control = close_filled(&mut base, &keeper, oc, update).await;
    // Seconds later the price is $75.50 and alice would be a winner
    set_clock(&mut base, o.target_time + 5).await;
    pin_receiver_price(&mut base, 75.5, o.target_time + 5).await;
    let keys = [pa, alice.user, base.lp_pool];
    let before = snapshot(&mut base, &keys).await;
    let pending = perr(PerpsError::ClosePending);
    for size in [0, CONTRACT] {
        assert_eq!(custom_error(adl(&mut base, Some(&alice.kp), &alice.key(), pa, ADL_MODE_DEFICIT, size).await), pending, "{}", size);
        assert_eq!(custom_error(adl(&mut base, None, &alice.key(), pa, ADL_MODE_DEFICIT, size).await), pending, "{}", size);
    }
    assert_eq!(snapshot(&mut base, &keys).await, before);
    let c = close_filled(&mut base, &keeper, oa, update).await;
    assert_eq!((c.pnl, c.payout), (control.pnl, control.payout));
    assert_buckets(&mut base).await;
}

/// The LP orders' review finding, for opens and closes: write_off_bad_debt
/// is permissionless once a side's pending bad debt is a day old, and an
/// open whose fill raises |net| misses on pending bad debt (AdlPending, no
/// fee) while a winner's close pays the bad-debt haircut, so an executor
/// who could send it first or not chose the outcome after seeing the t*
/// price. Commit and execution write off what is due themselves
/// (`write_off_due`): a net-raising open commits, and with or without
/// write_off_bad_debt in the executor's transaction the open fills and the
/// close pays no haircut, the same in both worlds.
#[tokio::test]
async fn bad_debt_due_for_write_off_cannot_flip_an_order() {
    let mut runs = Vec::new();
    for bundle in [false, true] {
        let (mut base, alice, keeper) = setup(fees()).await;
        let bob = trader(&mut base, 10 * K).await;
        let pb = house(&mut base, &bob, SHORT, 100, 10).await;
        let (lp_pool, t) = (base.lp_pool, now(&mut base).await);
        let stale = move |p: &mut LpPool| {
            p.pending_bad_debt_long = 50 * USDC;
            p.pending_since_long = t - 2 * 86_400;
        };
        // alice's open takes the net from −100 to +200: frozen while debt is
        // pending, so the commit's own write-off is what lets it in
        patch::<LpPool>(&mut base, lp_pool, stale).await;
        let (ix, open_order) = commit_ix(&mut base, &alice.key(), LONG, 300 * CONTRACT, 10_000, usd(76.0), 3_000 * USDC).await;
        let written: Vec<BadDebtWrittenOff> = send_events(&mut base.ctx, &[ix], &[&alice.kp]).await.unwrap();
        assert_eq!((written.len(), written[0].amount), (1, 50 * USDC));
        let close_order = commit_close(&mut base, &bob, pb, 0).await.unwrap();
        let o = load_order(&mut base, open_order).await;
        assert_eq!(o.target_time, load_order(&mut base, close_order).await.target_time);
        // $74 at t*: bob's close wins $100. Before each execution the debt
        // is due again (stale since before the commits, as written here)
        qualify_at(&mut base, open_order, 74.0).await;
        set_clock(&mut base, o.target_time).await;
        set_pinned_window(&mut base, o.target_time - 1, o.target_time).await;
        let mut run = Vec::new();
        for order in [close_order, open_order] {
            patch::<LpPool>(&mut base, lp_pool, stale).await;
            let oo = load_order(&mut base, order).await;
            let mut ixs = Vec::new();
            if bundle {
                ixs.push(write_off_ix(&base, &keeper.key()));
            }
            ixs.push(execute_order_ix(&base, &keeper.key(), order, &oo, base.oracle, true));
            let logs = send_logs(&mut base.ctx, &ixs, &[&keeper.kp]).await.unwrap();
            let e = outcome_in(&logs).filled();
            let (hc, payout) = events_in::<PositionClosed>(&logs).first().map_or((0, 0), |c| (c.bad_debt_hc, c.payout));
            run.push((e.kind, e.exec_price, e.keeper_fee, e.refund, hc, payout));
            assert_eq!(pool(&mut base).await.pending_bad_debt_long, 0);
        }
        assert_eq!(run[0].5, 750 * USDC + 100 * USDC - close_fee_at_75(100));
        runs.push(run);
        assert_buckets(&mut base).await;
    }
    assert_eq!(runs[0], runs[1]);
}

/// Review finding: apply_oracle_feed is permissionless once due, and under
/// a non-Receiver oracle program an order executes only with the pinned
/// account and its snapshot feed id, so a rotation applied inside an
/// order's window, after its t* price was seen, left no update that could
/// execute it: a fill turned into a no-fee expiry. No rotation can land
/// while an order is live now:
///
/// - a rotation due before the order's deadline refuses the commit
///   (OracleChangePending), opens and closes, with nothing written; one
///   due at the deadline is accepted, cannot be applied before it, and the
///   order executes;
/// - once it is due, commits wait until anyone applies it, then commit on
///   the new feed.
#[tokio::test]
async fn oracle_rotation_cannot_land_while_an_order_is_live() {
    let (mut base, alice, keeper) = setup(fees()).await;
    let pa = house(&mut base, &alice, LONG, 100, 10).await;
    let pb = house(&mut base, &alice, SHORT, 100, 10).await;
    let admin = base.admin.insecure_clone();
    let (new, xau, t) = (Pubkey::new_unique(), [0x76u8; 32], now(&mut base).await);
    let feed = |t: i64| feed_account(PriceUpdateV2View::new(xau, pyth_dollars(80.0), 0, -8, t).to_bytes(), PYTH_PROGRAM);
    base.ctx.set_account(&new, &AccountSharedData::from(feed(t)));
    propose_oracle_feed(&mut base, &admin, new, xau).await.unwrap();
    let at = market(&mut base).await.pending_oracle_at;
    let life = DELAY + WINDOW + EXEC_GRACE_SECS;

    set_time(&mut base, at - life + 1).await;
    let keys = [alice.user, base.market, base.lp_pool, pa];
    let before = snapshot(&mut base, &keys).await;
    let pending = perr(PerpsError::OracleChangePending);
    assert_eq!(commit_err(commit_open(&mut base, &alice, LONG, 10 * CONTRACT, 10_000, usd(76.0), 100 * USDC).await), pending);
    assert_eq!(commit_err(commit_close(&mut base, &alice, pa, 0).await), pending);
    assert_eq!(snapshot(&mut base, &keys).await, before);

    set_time(&mut base, at - life).await;
    let order = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    let o = load_order(&mut base, order).await;
    assert_eq!(o.exec_deadline, at);
    set_clock(&mut base, at - 1).await;
    base.ctx.set_account(&new, &AccountSharedData::from(feed(at - 1)));
    let timelocked = perr(PerpsError::OracleChangeTimelocked);
    assert_eq!(custom_error(apply_oracle_feed(&mut base, new).await), timelocked);
    set_pinned_window(&mut base, o.target_time - 1, o.target_time).await;
    let apply = apply_oracle_feed_ix(&base, new);
    let x = execute_order_ix(&base, &keeper.key(), order, &o, base.oracle, true);
    assert_eq!(custom_error(send(&mut base.ctx, &[apply, x], &[&keeper.kp]).await), timelocked);
    execute_now(&mut base, &keeper, order).await.unwrap().filled();

    // Due: commits wait for the rotation, which anyone applies
    set_time(&mut base, at).await;
    assert_eq!(commit_err(commit_close(&mut base, &alice, pb, 0).await), pending);
    base.ctx.set_account(&new, &AccountSharedData::from(feed(at)));
    apply_oracle_feed(&mut base, new).await.unwrap();
    base.oracle = new;
    let order = commit_close(&mut base, &alice, pb, 0).await.unwrap();
    assert_eq!(load_order(&mut base, order).await.feed_id, xau);
    assert_buckets(&mut base).await;
}

/// Review finding: judged on the worst case, a close that cut the real net
/// was refused by any pending order trading the same way: a short open
/// bound to miss, or a close reservation held for free (no price band,
/// nothing reserved when nothing is free, no fee on its miss). So the exits
/// of every long could be held shut. A close that does not raise the real
/// |net| is never refused now, immediate or committed; one that raises it
/// is still judged on the worst case. The price: a pending order on the
/// same side can then fill past the cap by at most what those exits took
/// from the net (D57 (1)'s drift, documented at `reserved_close_caps`).
#[tokio::test]
async fn pending_orders_cannot_block_an_exit_that_cuts_the_net() {
    // 0.1 × B ≈ $100,000 of net: 1,333 contracts at $75
    let caps = PoolParams { k_net_bps: 1_000, adl_net_target_bps: 0, ..fees() };
    let (mut base, alice, keeper) = setup(caps).await;
    let eve = trader(&mut base, 30 * K).await;
    let frank = trader(&mut base, K).await;
    let carol = trader(&mut base, K).await;
    let pa1 = house(&mut base, &alice, LONG, 500, 10).await;
    let pa2 = house(&mut base, &alice, LONG, 500, 10).await;
    let pf = house(&mut base, &frank, LONG, 10, 10).await;
    house(&mut base, &carol, SHORT, 10, 10).await;
    let net = |m: &perps_core::state::Market| m.long_open_interest as i128 - m.short_open_interest as i128;
    assert_eq!(net(&market(&mut base).await), 1_000 * CONTRACT as i128);
    // eve's short of 2,333 fits the worst case (−1,333) and is reserved
    let eve_order = commit_open(&mut base, &eve, SHORT, 2_333 * CONTRACT, 10_000, usd(74.0), 19_200 * USDC).await.unwrap();
    assert_eq!(market(&mut base).await.pending_sell_size, 2_333 * CONTRACT);
    // alice's exits take the real net from +1,000 to +500, then to 0
    close(&mut base, &alice, pa1).await.unwrap();
    let oa = commit_close(&mut base, &alice, pa2, 0).await.unwrap();
    execute_at(&mut base, &keeper, oa).await.filled();
    assert_eq!(net(&market(&mut base).await), 0);
    // frank's close would now raise it, and is judged on the worst case
    let exposure = perr(PerpsError::PoolExposureLimit);
    let ix = close_ix(&base, &frank, pf);
    assert_eq!(custom_error(send(&mut base.ctx, &[ix], &[&frank.kp]).await), exposure);
    assert_eq!(commit_err(commit_close(&mut base, &frank, pf, 0).await), exposure);
    // eve's order fills past the cap by what alice took from the net
    execute_now(&mut base, &keeper, eve_order).await.unwrap().filled();
    assert_eq!(net(&market(&mut base).await), -2_333 * CONTRACT as i128);
    let v = pool_view_at(&mut base, usd(75.0)).await;
    assert!(!pool_math::net_cap_ok(v.net_notional, 1_000, v.b));
    assert!(pool_math::net_cap_ok(1_333 * 75 * USDC as u128, 1_000, v.b));
    assert_buckets(&mut base).await;

    // A close reservation held for free: eve's hedged pair, nothing left
    // free, and a close of her long that nothing can fill
    let (mut base, alice, keeper) = setup(caps).await;
    let eve = trader(&mut base, 40 * K).await;
    let pa = house(&mut base, &alice, LONG, 1_000, 10).await;
    house(&mut base, &eve, SHORT, 2_333, 10).await;
    let el = house(&mut base, &eve, LONG, 2_333, 10).await;
    let free = balance(&mut base, &eve).await;
    withdraw(&mut base, &eve, free).await.unwrap();
    let held = commit_close(&mut base, &eve, el, u64::MAX).await.unwrap();
    assert_eq!(load_order(&mut base, held).await.reserved, 0);
    let oa = commit_close(&mut base, &alice, pa, 0).await.unwrap();
    execute_at(&mut base, &keeper, oa).await.filled();
    let e = execute_now(&mut base, &keeper, held).await.unwrap().not_filled();
    assert_eq!((e.trader_caused, e.keeper_fee), (true, 0));
    assert_eq!(net(&market(&mut base).await), 0);
    assert_buckets(&mut base).await;
}

// ---------------------------------------------------------------------------
// Compute and transaction size
// ---------------------------------------------------------------------------

/// SBF budgets: commit_close < 100k CU; execute_order of a close with a
/// referral credited to the referrer < 150k; cancel_expired of a close
/// < 60k. The keeper's post_update transaction with a close's execute and
/// every account set, the referrer's included, fits 1,232 bytes as v0.
#[tokio::test]
async fn close_orders_fit_the_compute_budget_and_the_transaction() {
    let (mut base, alice, keeper) = setup(skewed()).await;
    let referrer = trader(&mut base, 0).await;
    let code = create_code(&mut base, &referrer.kp, "CUCU").await;
    apply_code(&mut base, &alice.kp, code).await;
    let pos = house(&mut base, &alice, LONG, 100, 10).await;
    let other = house(&mut base, &alice, SHORT, 100, 10).await;
    let (commit, order) = commit_close_ix_for(&mut base, &alice.key(), pos, 0).await;
    let (r, commit_units) = simulate(&mut base.ctx, &[commit.clone()], &[&alice.kp]).await;
    r.unwrap();
    send(&mut base.ctx, &[commit], &[&alice.kp]).await.unwrap();
    let expire = commit_close(&mut base, &alice, other, 0).await.unwrap();

    let o = load_order(&mut base, order).await;
    set_clock(&mut base, o.target_time).await;
    let update = qualifying_update(&mut base, &o).await;
    let fill_ix = execute_order_ix(&base, &keeper.key(), order, &o, update, true);
    let (r, fill_units) = simulate(&mut base.ctx, &[fill_ix.clone()], &[&keeper.kp]).await;
    r.unwrap();
    let oe = load_order(&mut base, expire).await;
    set_clock(&mut base, oe.exec_deadline).await;
    let cancel_ix = cancel_expired_ix(&base, &keeper.key(), expire, &oe);
    let (r, cancel_units) = simulate(&mut base.ctx, &[cancel_ix], &[&keeper.kp]).await;
    r.unwrap();
    println!("commit_close {} execute_order close (referral) {} cancel_expired close {} CU", commit_units, fill_units, cancel_units);
    if is_sbf() {
        assert!(commit_units < 100_000, "commit_close used {} CU", commit_units);
        assert!(fill_units < 150_000, "execute_order (close, referral) used {} CU", fill_units);
        assert!(cancel_units < 60_000, "cancel_expired (close) used {} CU", cancel_units);
    }

    // The transaction: as orders/mod.rs execute_fits_the_post_update_transaction,
    // with the close's execute (referrer_user set)
    let update_kp = Keypair::new();
    let encoded_vaa = Pubkey::new_unique();
    let k = keeper.key();
    let post_update = Instruction {
        program_id: PYTH_RECEIVER_PRO,
        accounts: vec![
            AccountMeta::new(k, true),
            AccountMeta::new_readonly(encoded_vaa, false),
            AccountMeta::new_readonly(Pubkey::new_unique(), false),
            AccountMeta::new(Pubkey::new_unique(), false),
            AccountMeta::new(update_kp.pubkey(), true),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(k, true),
        ],
        data: vec![0; 342],
    };
    let execute = execute_order_ix(&base, &k, order, &o, update_kp.pubkey(), true);
    assert_eq!(execute.accounts.len(), 10);
    assert_eq!(execute.accounts[9], AccountMeta::new(referrer.user, false));
    let reclaim = Instruction { program_id: PYTH_RECEIVER_PRO, accounts: vec![AccountMeta::new(k, true), AccountMeta::new(update_kp.pubkey(), false)], data: vec![0; 8] };
    let close_vaa = Instruction { program_id: Pubkey::new_unique(), accounts: vec![AccountMeta::new(k, true), AccountMeta::new(encoded_vaa, false)], data: vec![0; 8] };
    let ixs = [
        ComputeBudgetInstruction::set_compute_unit_limit(400_000),
        ComputeBudgetInstruction::set_compute_unit_price(50_000),
        post_update,
        execute,
        reclaim,
        close_vaa,
    ];
    let blockhash = base.ctx.get_new_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(&ixs, Some(&k), &[&keeper.kp, &update_kp], blockhash);
    let size = bincode::serialize(&tx).unwrap().len() + 2;
    println!("post_update + execute_order (close, referral) + 2 closes: {} bytes", size);
    assert!(size <= 1_232, "{} bytes", size);
}
