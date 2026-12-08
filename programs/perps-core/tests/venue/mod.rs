//! venue_fill end-to-end, driven through a relay venue: a builtin that forwards
//! any venue_fill data and accounts and signs with its `[b"perps_venue",
//! market]` PDA. It models a fully compromised venue, so every bound tested
//! here is one perps-core enforces by itself.
//!
//! The relay is added with `add_builtin_program`, so it also runs when
//! `SBF_OUT_DIR` points perps-core at its SBF binary.

use crate::support::*;
use anchor_lang::error::ErrorCode as AnchorError;
use perps_core::errors::PerpsError;
use perps_core::instructions::{VenueApprovalParams, VenueFillParams, VenueParams};
use perps_core::state::{ExecutionSource, Market, Position, PositionStatus, Side, UserAccount, VenueApproval};
use solana_program_test::processor;
use solana_sdk::account_info::AccountInfo;
use solana_sdk::entrypoint::ProgramResult;

pub const RELAY: Pubkey = Pubkey::new_from_array([0x7e; 32]);
/// A second relay, registered as a separate venue (or not at all).
pub const RELAY2: Pubkey = Pubkey::new_from_array([0x7f; 32]);

/// accounts: `[perps_core program, ..venue_fill accounts in order]`;
/// data: venue_fill instruction data, forwarded verbatim. Signer flags are
/// forwarded as received, plus this program's venue authority.
pub(crate) fn relay(program_id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let (perps, rest) = accounts.split_first().unwrap();
    // venue_fill passes the market 4th; other forwarded instructions may have fewer accounts
    let market = rest.get(3).map(|a| *a.key).unwrap_or_default();
    let (authority, bump) = venue_authority(&market, program_id);
    let metas = rest
        .iter()
        .map(|a| AccountMeta { pubkey: *a.key, is_signer: a.is_signer || *a.key == authority, is_writable: a.is_writable })
        .collect();
    let ix = Instruction { program_id: *perps.key, accounts: metas, data: data.to_vec() };
    solana_sdk::program::invoke_signed(&ix, rest, &[&[b"perps_venue", market.as_ref(), &[bump]]])
}

/// The free balance of `t`'s UserAccount, where order closes pay out (D57).
async fn balance(base: &mut Base, t: &Trader) -> u64 {
    user(base, &t.key()).await.collateral_balance
}

fn perr(e: PerpsError) -> u32 {
    perps_err(e)
}

fn aerr(e: AnchorError) -> u32 {
    anchor_err(e)
}

const DEPOSIT: u64 = 10_000 * USDC;
const ALLOWANCE: u64 = 100_000 * USDC;

/// 100 contracts at $75.03, taker long, both at 10x.
fn fill_params(position_nonce: u64) -> VenueFillParams {
    VenueFillParams { size: 100 * CONTRACT, price: 75_030_000, taker_side: 0, taker_leverage: 10_000, maker_leverage: 10_000, position_nonce }
}

/// The relay's instruction for `fa`, with taker/maker marked as signers if
/// their keys are in `signers`.
fn relay_ix(relay_program: &Pubkey, fa: &FillAccounts, payer: &Pubkey, params: VenueFillParams, signers: &[&Keypair]) -> Instruction {
    let mut metas = vec![AccountMeta::new_readonly(perps_core::ID, false)];
    for mut m in anchor_lang::ToAccountMetas::to_account_metas(&fa.perps_accounts(payer), None) {
        // The relay signs for its PDA itself; the tx can't.
        if m.pubkey == fa.venue_authority {
            m.is_signer = false;
        }
        if signers.iter().any(|k| k.pubkey() == m.pubkey) {
            m.is_signer = true;
        }
        metas.push(m);
    }
    let data = anchor_lang::InstructionData::data(&perps_core::instruction::VenueFill { params });
    Instruction { program_id: *relay_program, accounts: metas, data }
}

pub(crate) async fn relay_fill(base: &mut Base, relay_program: &Pubkey, fa: &FillAccounts, params: VenueFillParams, signers: &[&Keypair]) -> Result<(), BanksClientError> {
    let payer = base.ctx.payer.pubkey();
    let ix = relay_ix(relay_program, fa, &payer, params, signers);
    send(&mut base.ctx, &[ix], signers).await
}

struct Env {
    base: Base,
    venue: Pubkey,
    taker: Trader,
    maker: Trader,
    keeper: Trader,
    next_nonce: u64,
}

impl Env {
    /// Relay registered (band 50 bps, 15 s oracle, min_signers 0); taker and
    /// maker with $10,000 each and $100,000 approvals in their roles.
    async fn new() -> Env {
        Env::with_pool(perps_core::state::PoolParams::neutral(), LP_SEED).await
    }

    /// `new` with the pool on `params`, seeded with `seed` (0 = no LPs).
    async fn with_pool(params: perps_core::state::PoolParams, seed: u64) -> Env {
        let mut pt = ProgramTest::default();
        // add_program with prefer_bpf off is add_builtin_program; processor!
        // can't be unwrapped here without naming solana-program-runtime's
        // fn-pointer type. perps-core still loads from SBF_OUT_DIR when set.
        pt.prefer_bpf(false);
        pt.add_program("relay", RELAY, processor!(relay));
        pt.add_program("relay2", RELAY2, processor!(relay));
        pt.prefer_bpf(is_sbf());
        let mut base = start_seeded(pt, params, seed).await;
        let venue = register_venue(&mut base, &RELAY, default_venue_params()).await;
        let taker = trader(&mut base, DEPOSIT).await;
        let maker = trader(&mut base, DEPOSIT).await;
        let keeper = trader(&mut base, 0).await;
        let t = now(&mut base).await;
        approve(&mut base, &taker.kp, &venue, ROLE_TAKER, approval_params(ALLOWANCE, t)).await.unwrap();
        approve(&mut base, &maker.kp, &venue, ROLE_MAKER, approval_params(ALLOWANCE, t)).await.unwrap();
        Env { base, venue, taker, maker, keeper, next_nonce: 0 }
    }

    fn nonce(&mut self) -> u64 {
        self.next_nonce += 1;
        self.next_nonce.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    fn accounts(&self, taker: &Pubkey, maker: &Pubkey, nonce: u64) -> FillAccounts {
        fill_accounts(&self.base, &RELAY, taker, maker, nonce)
    }

    /// taker vs maker through the relay with fresh accounts.
    fn std_accounts(&mut self) -> (FillAccounts, u64) {
        let n = self.nonce();
        (self.accounts(&self.taker.key(), &self.maker.key(), n), n)
    }

    async fn fill(&mut self, fa: &FillAccounts, params: VenueFillParams) -> Result<(), BanksClientError> {
        relay_fill(&mut self.base, &RELAY, fa, params, &[]).await
    }

    /// The standard 100 @ $75.03 fill; returns (taker position, maker position).
    async fn std_fill(&mut self) -> (Pubkey, Pubkey) {
        let (fa, n) = self.std_accounts();
        self.fill(&fa, fill_params(n)).await.unwrap();
        (fa.taker_position, fa.maker_position)
    }

    /// Assert the fill fails with `code` and changes nothing.
    async fn rejects(&mut self, fa: &FillAccounts, params: VenueFillParams, signers: &[&Keypair], code: u32) {
        let before = fa.snapshot(&mut self.base).await;
        let result = relay_fill(&mut self.base, &RELAY, fa, params, signers).await;
        assert_eq!(custom_error(result), code);
        assert_eq!(fa.snapshot(&mut self.base).await, before);
        assert_eq!(before.positions, [false, false]);
    }

    async fn approval(&mut self, address: Pubkey) -> VenueApproval {
        load(&mut self.base, address).await
    }

    async fn now(&mut self) -> i64 {
        now(&mut self.base).await
    }
}

// --- happy paths ---------------------------------------------------------------

#[tokio::test]
async fn venue_fill_opens_matched_positions() {
    let mut env = Env::new().await;
    let vault_before = vault_token_balance(&mut env.base).await;
    let market_before: Market = market(&mut env.base).await;
    let (fa, n) = env.std_accounts();
    assert_eq!(fa.taker_position, vposition(&env.taker.key(), &env.base.market, n));
    assert_eq!(fa.maker_position, vmaker(&fa.taker_position));
    env.fill(&fa, fill_params(n)).await.unwrap();

    let t: Position = load(&mut env.base, fa.taker_position).await;
    let m: Position = load(&mut env.base, fa.maker_position).await;
    // Taker: max($750.30 base, $750 IM at the oracle) + $3 adverse; MM: $750.30
    assert_eq!((t.collateral, m.collateral), (753_300_000, 750_300_000));
    assert!(t.side == Side::Long && m.side == Side::Short);
    assert_eq!((t.owner, m.owner), (env.taker.key(), env.maker.key()));
    for p in [&t, &m] {
        assert_eq!((p.size, p.entry_price, p.leverage), (100 * CONTRACT, 75_030_000, 10_000));
        assert!(p.execution_source == ExecutionSource::Venue && p.status == PositionStatus::Open);
        assert_eq!((p.market, p.opened_at, p.last_updated_at, p.realized_pnl), (env.base.market, WEDNESDAY, WEDNESDAY, 0));
        assert_eq!(p.last_funding_payment, market_before.cumulative_funding);
    }
    // Backstop: the taker is born at exactly 10% IM, the MM just above
    assert_eq!((t.margin_ratio(75_000_000, 0), m.margin_ratio(75_000_000, 0)), (1_000, 1_003));

    let tu: UserAccount = user(&mut env.base, &env.taker.key()).await;
    let mu: UserAccount = user(&mut env.base, &env.maker.key()).await;
    assert_eq!((tu.collateral_balance, mu.collateral_balance), (DEPOSIT - 753_300_000, DEPOSIT - 750_300_000));
    assert_eq!((tu.total_positions, tu.total_trades, mu.total_positions, mu.total_trades), (1, 1, 1, 1));
    let ta = env.approval(fa.taker_approval).await;
    let ma = env.approval(fa.maker_approval).await;
    assert_eq!((ta.allowance, ta.fills, ta.collateral_committed), (ALLOWANCE - 753_300_000, 1, 753_300_000));
    assert_eq!((ma.allowance, ma.fills, ma.collateral_committed), (ALLOWANCE - 750_300_000, 1, 750_300_000));
    assert_eq!((ta.role, ma.role), (ROLE_TAKER, ROLE_MAKER));

    let after: Market = market(&mut env.base).await;
    assert_eq!(after.long_open_interest, market_before.long_open_interest + 100 * CONTRACT);
    assert_eq!(after.short_open_interest, market_before.short_open_interest + 100 * CONTRACT);
    // market.total_positions counts house fills only (a statistic: no
    // position PDA derives from it, D57 (12)); the trade counter moves
    assert_eq!(after.total_positions, market_before.total_positions);
    assert_eq!(after.total_trades, market_before.total_trades + 1);
    let venue = load_venue(&mut env.base, &RELAY).await;
    assert_eq!((venue.total_fills, venue.total_notional), (1, 7_503 * USDC));
    // No tokens move
    assert_eq!(vault_token_balance(&mut env.base).await, vault_before);
    assert_conservation(&mut env.base, 75_000_000, &[env.taker.key(), env.maker.key()], &[fa.taker_position, fa.maker_position]).await;
}

#[tokio::test]
async fn round_trip_is_zero_sum() {
    let mut env = Env::new().await;
    let (tp, mp) = env.std_fill().await;
    set_price(&mut env.base, 78.0).await;
    let owners = [env.taker.key(), env.maker.key()];
    assert_conservation(&mut env.base, 78_000_000, &owners, &[tp, mp]).await;

    let free = (balance(&mut env.base, &env.taker).await, balance(&mut env.base, &env.maker).await);
    close(&mut env.base, &env.taker, tp).await.unwrap();
    // One leg closed at the mark: the other is still marked against it
    assert_conservation(&mut env.base, 78_000_000, &owners, &[tp, mp]).await;
    close(&mut env.base, &env.maker, mp).await.unwrap();

    // PnL +-$297, fee 0.05% of $7,503 = $3.7515 each, paid into the free
    // balances (order closes, D57)
    let taker_paid = balance(&mut env.base, &env.taker).await - free.0;
    let maker_paid = balance(&mut env.base, &env.maker).await - free.1;
    assert_eq!((taker_paid, maker_paid), (1_046_548_500, 449_548_500));
    assert_eq!(taker_paid + maker_paid, 753_300_000 + 750_300_000 - 7_503_000);
    assert_eq!(market(&mut env.base).await.insurance_fund, 7_503_000);
    assert_conservation(&mut env.base, 78_000_000, &owners, &[tp, mp]).await;
}

#[tokio::test]
async fn round_trip_with_funding_is_zero_sum() {
    let mut env = Env::new().await;
    let (tp, mp) = env.std_fill().await;
    // A one-sided house long makes funding non-zero (longs pay)
    let carol = trader(&mut env.base, 1_000 * USDC).await;
    open(&mut env.base, &carol, 0, 10, 5).await.unwrap();
    set_time(&mut env.base, WEDNESDAY + 3_600).await;
    update_funding(&mut env.base).await.unwrap();

    let cumulative = market(&mut env.base).await.cumulative_funding;
    assert!(cumulative > 0);
    let t: Position = load(&mut env.base, tp).await;
    let m: Position = load(&mut env.base, mp).await;
    let (funding_t, funding_m) = (t.accrued_funding(cumulative), m.accrued_funding(cumulative));
    assert!(funding_t < 0);
    assert_eq!(funding_t, -funding_m);

    set_price(&mut env.base, 78.0).await;
    let free = (balance(&mut env.base, &env.taker).await, balance(&mut env.base, &env.maker).await);
    close(&mut env.base, &env.taker, tp).await.unwrap();
    close(&mut env.base, &env.maker, mp).await.unwrap();
    let taker_paid = balance(&mut env.base, &env.taker).await - free.0;
    let maker_paid = balance(&mut env.base, &env.maker).await - free.1;
    assert_eq!(taker_paid as i64, 1_046_548_500 + funding_t);
    assert_eq!(maker_paid as i64, 449_548_500 + funding_m);
    // Funding moves between the legs only
    assert_eq!(taker_paid + maker_paid, 1_496_097_000);
}

#[tokio::test]
async fn venue_positions_liquidate() {
    let mut env = Env::new().await;
    let (tp, mp) = env.std_fill().await;
    // MM short from $75.03 at $79: equity $353.30 on $7,503 = 4.7% < 5%
    set_price(&mut env.base, 79.0).await;
    let maker_key = env.maker.key();
    let taker_key = env.taker.key();
    assert_eq!(custom_error(liquidate(&mut env.base, &env.keeper, &taker_key, tp).await), perr(PerpsError::NotLiquidatable));
    liquidate(&mut env.base, &env.keeper, &maker_key, mp).await.unwrap();
    // 1% of the 5% maintenance margin on $7,503
    assert_eq!(token_balance(&mut env.base, env.keeper.tokens).await, 3_751_500);
    let m: Position = load(&mut env.base, mp).await;
    assert!(m.status == PositionStatus::Liquidated);

    // The taker is paid in full: $753.30 + $397 - $3.7515 fee
    let free = balance(&mut env.base, &env.taker).await;
    close(&mut env.base, &env.taker, tp).await.unwrap();
    assert_eq!(balance(&mut env.base, &env.taker).await - free, 1_146_548_500);
}

#[tokio::test]
async fn not_born_liquidatable() {
    let mut env = Env::new().await;
    // Band edges: $75 +- 0.5%
    for (price, side) in [(75_375_000, 0u8), (74_625_000, 1u8), (75_375_000, 1u8), (74_625_000, 0u8)] {
        let (fa, n) = env.std_accounts();
        let params = VenueFillParams { price, taker_side: side, ..fill_params(n) };
        env.fill(&fa, params).await.unwrap();
        let taker_key = env.taker.key();
        let maker_key = env.maker.key();
        for (owner, pos) in [(taker_key, fa.taker_position), (maker_key, fa.maker_position)] {
            assert_eq!(custom_error(liquidate(&mut env.base, &env.keeper, &owner, pos).await), perr(PerpsError::NotLiquidatable));
            let p: Position = load(&mut env.base, pos).await;
            assert!(p.margin_ratio(75_000_000, 0) >= 1_000);
        }
        close(&mut env.base, &env.taker, fa.taker_position).await.unwrap();
        close(&mut env.base, &env.maker, fa.maker_position).await.unwrap();
    }
}

#[tokio::test]
async fn concurrent_fills_do_not_race() {
    let mut env = Env::new().await;
    let carol = trader(&mut env.base, 1_000 * USDC).await;

    // An open (commit and execution) landing between deriving a fill and
    // sending it
    let (fa, n) = env.std_accounts();
    open(&mut env.base, &carol, 0, 1, 5).await.unwrap();
    env.fill(&fa, fill_params(n)).await.unwrap();

    // A fill in which carol is the maker landing between building her
    // commit_order and sending it: the order and its Position are seeded
    // by her own order nonce (D57 (12)), which no fill moves, so the
    // pre-built commit lands and the order fills. market.total_positions
    // counts house fills only
    let t = env.now().await;
    approve(&mut env.base, &carol.kp, &env.venue, ROLE_MAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let (a, maxc) = open_bounds(&mut env.base, 1, CONTRACT, 5_000, 0).await;
    let (commit_carol, order) = commit_ix(&mut env.base, &carol.key(), 1, CONTRACT, 5_000, a, maxc).await;
    let positions_before = market(&mut env.base).await.total_positions;
    let n = env.nonce();
    let carol_fill = env.accounts(&env.taker.key(), &carol.key(), n);
    env.fill(&carol_fill, VenueFillParams { size: CONTRACT, ..fill_params(n) }).await.unwrap();
    assert_eq!(market(&mut env.base).await.total_positions, positions_before);
    send(&mut env.base.ctx, &[commit_carol], &[&carol.kp]).await.unwrap();
    let carol_pos = load_order(&mut env.base, order).await.position;
    execute_at(&mut env.base, &carol, order).await.filled();
    assert!(load::<Position>(&mut env.base, carol_pos).await.status == PositionStatus::Open);
    assert_eq!(market(&mut env.base).await.total_positions, positions_before + 1);

    // W = the maker builds a taker fill, then is filled as maker first
    let t = env.now().await;
    approve(&mut env.base, &env.maker.kp, &env.venue, ROLE_TAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let w_nonce = env.nonce();
    let w_as_taker = env.accounts(&env.maker.key(), &carol.key(), w_nonce);
    let small = |n| VenueFillParams { size: CONTRACT, ..fill_params(n) };
    let (fa, n) = env.std_accounts();
    env.fill(&fa, small(n)).await.unwrap();
    env.fill(&w_as_taker, small(w_nonce)).await.unwrap();

    // Two takers against the same maker
    let dave = trader(&mut env.base, 1_000 * USDC).await;
    approve(&mut env.base, &dave.kp, &env.venue, ROLE_TAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let (n1, n2) = (env.nonce(), env.nonce());
    let a = env.accounts(&env.taker.key(), &env.maker.key(), n1);
    let b = env.accounts(&dave.key(), &env.maker.key(), n2);
    env.fill(&a, small(n1)).await.unwrap();
    env.fill(&b, small(n2)).await.unwrap();

    // A position account derived for another nonce fails its seeds
    let (n3, n4) = (env.nonce(), env.nonce());
    let wrong = env.accounts(&env.taker.key(), &env.maker.key(), n3);
    env.rejects(&wrong, small(n4), &[], aerr(AnchorError::ConstraintSeeds)).await;
    // A reused nonce: init finds the account in use (system program AccountAlreadyInUse)
    let before: UserAccount = user(&mut env.base, &env.taker.key()).await;
    assert_eq!(custom_error(env.fill(&a, small(n1)).await), 0);
    assert_eq!(user(&mut env.base, &env.taker.key()).await.collateral_balance, before.collateral_balance);
}

// --- rejections -------------------------------------------------------------------

#[tokio::test]
async fn unregistered_or_impersonated_venues_cannot_fill() {
    let mut env = Env::new().await;
    // RELAY2 has no Venue record
    let n = env.nonce();
    let fa = fill_accounts(&env.base, &RELAY2, &env.taker.key(), &env.maker.key(), n);
    let before = fa.snapshot(&mut env.base).await;
    let result = relay_fill(&mut env.base, &RELAY2, &fa, fill_params(n), &[]).await;
    assert_eq!(custom_error(result), aerr(AnchorError::AccountNotInitialized));
    assert_eq!(fa.snapshot(&mut env.base).await, before);

    // RELAY2 passing RELAY's Venue: it can only sign for its own PDA
    let (mut fa, n) = env.std_accounts();
    fa.venue_authority = venue_authority(&env.base.market, &RELAY2).0;
    let before = fa.snapshot(&mut env.base).await;
    let result = relay_fill(&mut env.base, &RELAY2, &fa, fill_params(n), &[]).await;
    assert_eq!(custom_error(result), perr(PerpsError::VenueUnauthorized));
    assert_eq!(fa.snapshot(&mut env.base).await, before);

    // A keypair calling perps-core directly as the venue authority
    let impostor = funded_keypair(&mut env.base).await;
    let (mut fa, n) = env.std_accounts();
    fa.venue_authority = impostor.pubkey();
    let payer = env.base.ctx.payer.pubkey();
    let direct = ix(perps_core::ID, fa.perps_accounts(&payer), perps_core::instruction::VenueFill { params: fill_params(n) });
    assert_eq!(custom_error(send(&mut env.base.ctx, &[direct], &[&impostor]).await), perr(PerpsError::VenueUnauthorized));
    // Nor can the admin
    let admin = env.base.admin.insecure_clone();
    fa.venue_authority = admin.pubkey();
    let direct = ix(perps_core::ID, fa.perps_accounts(&payer), perps_core::instruction::VenueFill { params: fill_params(n) });
    assert_eq!(custom_error(send(&mut env.base.ctx, &[direct], &[&admin]).await), perr(PerpsError::VenueUnauthorized));
}

#[tokio::test]
async fn guardian_stops_fills_but_cannot_restart_them() {
    let mut env = Env::new().await;
    let guardian = env.base.guardian.insecure_clone();
    let admin = env.base.admin.insecure_clone();
    let stranger = funded_keypair(&mut env.base).await;

    assert_eq!(custom_error(disable_venue(&mut env.base, &stranger, &RELAY).await), perr(PerpsError::Unauthorized));
    disable_venue(&mut env.base, &guardian, &RELAY).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::VenueDisabled)).await;
    let slot = program_upgrade_authority(&mut env.base, &RELAY).await;
    assert_eq!(custom_error(update_venue(&mut env.base, &guardian, &RELAY, default_venue_params(), true, slot).await), perr(PerpsError::Unauthorized));
    update_venue(&mut env.base, &admin, &RELAY, default_venue_params(), true, slot).await.unwrap();
    env.fill(&fa, fill_params(n)).await.unwrap();

    assert_eq!(custom_error(set_venue_fills_paused(&mut env.base, &stranger, true).await), perr(PerpsError::Unauthorized));
    set_venue_fills_paused(&mut env.base, &guardian, true).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::VenueFillsPaused)).await;
    assert_eq!(custom_error(set_venue_fills_paused(&mut env.base, &guardian, false).await), perr(PerpsError::Unauthorized));
    assert_eq!(custom_error(set_venue_fills_paused(&mut env.base, &stranger, false).await), perr(PerpsError::Unauthorized));
    // Pausing doesn't stop ordinary trading, closes or approvals
    open(&mut env.base, &env.taker, 0, 1, 5).await.unwrap();
    set_venue_fills_paused(&mut env.base, &admin, false).await.unwrap();
    env.fill(&fa, fill_params(n)).await.unwrap();
}

#[tokio::test]
async fn venue_fills_follow_the_pinned_upgrade_authority() {
    let mut env = Env::new().await;
    let admin = env.base.admin.insecure_clone();
    let (fa, n) = env.std_accounts();
    // A new deploy slot alone doesn't halt fills: loader ExtendProgram needs no
    // authority and rewrites the slot, so pinning it would let anyone halt a venue
    bump_program_slot(&mut env.base, &RELAY).await;
    env.fill(&fa, fill_params(n)).await.unwrap();

    // Another program's ProgramData, with the same authority, fails the address pin
    add_venue_program_data(&mut env.base, &RELAY2, 1).await;
    let (fa, n) = env.std_accounts();
    let mut swapped = fa;
    swapped.venue_program_data = program_data_pda(&RELAY2);
    env.rejects(&swapped, fill_params(n), &[], perr(PerpsError::VenueProgramChanged)).await;

    // A change of upgrade authority halts fills until the admin re-attests
    let rogue = Pubkey::new_unique();
    set_upgrade_authority(&mut env.base, &RELAY, Some(rogue)).await;
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::VenueProgramChanged)).await;
    // Making the venue immutable is a change too
    set_upgrade_authority(&mut env.base, &RELAY, None).await;
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::VenueProgramChanged)).await;

    // The admin must name the authority it re-attests
    assert_eq!(custom_error(update_venue(&mut env.base, &admin, &RELAY, default_venue_params(), true, admin.pubkey()).await), perr(PerpsError::InvalidVenueParams));
    update_venue(&mut env.base, &admin, &RELAY, default_venue_params(), true, Pubkey::default()).await.unwrap();
    assert_eq!(load_venue(&mut env.base, &RELAY).await.upgrade_authority, Pubkey::default());
    env.fill(&fa, fill_params(n)).await.unwrap();
}

#[tokio::test]
async fn fill_price_must_be_inside_the_band() {
    let mut env = Env::new().await;
    for price in [75_375_001, 74_624_999] {
        let (fa, n) = env.std_accounts();
        for side in [0u8, 1u8] {
            env.rejects(&fa, VenueFillParams { price, taker_side: side, ..fill_params(n) }, &[], perr(PerpsError::FillPriceOutOfBand)).await;
        }
    }
}

#[tokio::test]
async fn venue_oracle_age_is_tighter_than_the_default() {
    let mut env = Env::new().await;
    let t = env.now().await;
    // 20 s old: too old for the venue's 15 s; an open's commit takes the
    // pinned price at any age (D57 (11)) and fills at its own update
    set_price_raw(&mut env.base, pyth_dollars(75.0), 0, t - 20).await;
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::StaleOraclePrice)).await;
    open(&mut env.base, &env.taker, 0, 1, 5).await.unwrap();
    // 15 s old at the clock the open left (its t*)
    let t = env.now().await;
    set_price_raw(&mut env.base, pyth_dollars(75.0), 0, t - 15).await;
    env.fill(&fa, fill_params(n)).await.unwrap();
}

/// venue_fill reads the feed with read_price's checks (docs/lp-pool.md D47),
/// with the venue's tighter age; a publish time ahead of the clock is bounded
/// by the fixed `MAX_FUTURE_PUBLISH_SECS` (60 s), not by the venue's age (D52).
#[tokio::test]
async fn venue_fill_reads_the_feed_like_open_position() {
    use perps_core::pyth_receiver::PriceUpdateV2View;
    let mut env = Env::new().await;
    let t = env.now().await;
    let g = PriceUpdateV2View::new(OIL_FEED_ID, pyth_dollars(75.0), 0, -8, t);
    let (fa, n) = env.std_accounts();
    for (data, owner, code) in [
        (g.to_partial_bytes(13), PYTH_PROGRAM, perr(PerpsError::OracleNotFullyVerified)),
        (PriceUpdateV2View { feed_id: [7; 32], ..g }.to_bytes(), PYTH_PROGRAM, perr(PerpsError::OracleFeedIdMismatch)),
        (g.to_bytes(), Pubkey::new_unique(), perr(PerpsError::InvalidOracleAccount)),
        (g.to_bytes()[..132].to_vec(), PYTH_PROGRAM, perr(PerpsError::InvalidOracleAccount)),
        // 61 s ahead of the clock: past the future bound
        (PriceUpdateV2View { publish_time: t + 61, ..g }.to_bytes(), PYTH_PROGRAM, perr(PerpsError::StaleOraclePrice)),
        (PriceUpdateV2View { conf: 75_010_000, ..g }.to_bytes(), PYTH_PROGRAM, perr(PerpsError::OracleConfidenceTooWide)),
    ] {
        set_feed(&mut env.base, data, owner).await;
        env.rejects(&fa, fill_params(n), &[], code).await;
    }
    // 60 s ahead (the cluster clock lagging the publisher's) passes the
    // venue's 15 s age limit: it used to be refused as 60 s "old" (D52)
    set_feed(&mut env.base, PriceUpdateV2View { publish_time: t + 60, ..g }.to_bytes(), PYTH_PROGRAM).await;
    env.fill(&fa, fill_params(n)).await.unwrap();
}

#[tokio::test]
async fn approvals_are_required_and_scoped_to_venue_and_role() {
    let mut env = Env::new().await;
    let erin = trader(&mut env.base, 1_000 * USDC).await;
    let t = env.now().await;

    // No approval at all
    let n = env.nonce();
    let fa = env.accounts(&erin.key(), &env.maker.key(), n);
    env.rejects(&fa, fill_params(n), &[], aerr(AnchorError::AccountNotInitialized)).await;

    // Approved for another venue only
    let venue2 = register_venue(&mut env.base, &RELAY2, default_venue_params()).await;
    let other = approve(&mut env.base, &erin.kp, &venue2, ROLE_TAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let mut fa2 = fa;
    fa2.taker_approval = other;
    env.rejects(&fa2, fill_params(n), &[], aerr(AnchorError::ConstraintSeeds)).await;

    // Approved here, but as maker: a maker approval never lets a venue make her the taker
    let as_maker = approve(&mut env.base, &erin.kp, &env.venue, ROLE_MAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let mut fa3 = fa;
    fa3.taker_approval = as_maker;
    env.rejects(&fa3, fill_params(n), &[], aerr(AnchorError::ConstraintSeeds)).await;

    // Expired
    let mut short = approval_params(10_000 * USDC, t);
    short.expires_at = t + 100;
    approve(&mut env.base, &erin.kp, &env.venue, ROLE_TAKER, short).await.unwrap();
    set_time(&mut env.base, t + 100).await;
    env.fill(&fa, VenueFillParams { size: CONTRACT, ..fill_params(n) }).await.unwrap();
    set_time(&mut env.base, t + 101).await;
    let n = env.nonce();
    let fa = env.accounts(&erin.key(), &env.maker.key(), n);
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::ApprovalExpired)).await;
}

#[tokio::test]
async fn allowance_is_spent_down() {
    let mut env = Env::new().await;
    let t = env.now().await;
    let (taker, venue) = (env.taker.kp.insecure_clone(), env.venue);
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, approval_params(753_300_000 - 1, t)).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::ApprovalAllowanceExceeded)).await;
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, approval_params(753_300_000, t)).await.unwrap();
    env.fill(&fa, fill_params(n)).await.unwrap();
    let a = env.approval(fa.taker_approval).await;
    assert_eq!((a.allowance, a.fills), (0, 1));
    // Nothing left: even a one-contract fill fails. Updating keeps the stats.
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, VenueFillParams { size: CONTRACT, ..fill_params(n) }, &[], perr(PerpsError::ApprovalAllowanceExceeded)).await;
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, approval_params(USDC, t)).await.unwrap();
    let a = env.approval(fa.taker_approval).await;
    assert_eq!((a.allowance, a.fills, a.collateral_committed), (USDC, 1, 753_300_000));
}

#[tokio::test]
async fn leverage_is_bounded_by_approval_and_initial_margin() {
    let mut env = Env::new().await;
    let t = env.now().await;
    let (taker, venue) = (env.taker.kp.insecure_clone(), env.venue);
    let mut p = approval_params(10_000 * USDC, t);
    p.max_leverage = 5_000;
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, p).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::ApprovalLeverageExceeded)).await;
    env.rejects(&fa, VenueFillParams { maker_leverage: 15_000, taker_leverage: 5_000, ..fill_params(n) }, &[], perr(PerpsError::ExcessiveLeverage)).await;
    for lev in [0, 15_000, 20_001] {
        env.rejects(&fa, VenueFillParams { taker_leverage: 5_000, maker_leverage: lev, ..fill_params(n) }, &[], perr(PerpsError::ExcessiveLeverage)).await;
    }
    env.fill(&fa, VenueFillParams { taker_leverage: 5_000, ..fill_params(n) }).await.unwrap();
    let tp: Position = load(&mut env.base, fa.taker_position).await;
    // $1,500.60 at 5x + $3 adverse
    assert_eq!((tp.leverage, tp.collateral), (5_000, 1_503_600_000));
}

#[tokio::test]
async fn limit_prices_bind_each_side() {
    let mut env = Env::new().await;
    let t = env.now().await;
    let (taker, maker, venue) = (env.taker.kp.insecure_clone(), env.maker.kp.insecure_clone(), env.venue);
    let mut p = approval_params(10_000 * USDC, t);
    p.max_buy_price = 75_029_999;
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, p).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::ApprovalLimitPrice)).await;
    // max_buy_price says nothing about selling; allowed_sides does
    env.fill(&fa, VenueFillParams { taker_side: 1, ..fill_params(n) }).await.unwrap();
    let buy_only = VenueApprovalParams { allowed_sides: SIDE_LONG, ..p };
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, buy_only).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, VenueFillParams { taker_side: 1, price: 75_000_000, ..fill_params(n) }, &[], perr(PerpsError::ApprovalSideNotAllowed)).await;
    let sell_only = VenueApprovalParams { allowed_sides: SIDE_SHORT, max_buy_price: 0, ..p };
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, sell_only).await.unwrap();
    env.rejects(&fa, VenueFillParams { taker_side: 0, price: 75_000_000, ..fill_params(n) }, &[], perr(PerpsError::ApprovalSideNotAllowed)).await;
    env.fill(&fa, VenueFillParams { taker_side: 1, price: 75_000_000, ..fill_params(n) }).await.unwrap();
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, p).await.unwrap();

    p.max_buy_price = 75_030_000;
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, p).await.unwrap();
    let mut q = approval_params(10_000 * USDC, t);
    q.min_sell_price = 75_030_001;
    update_approval(&mut env.base, &maker, &venue, ROLE_MAKER, q).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::ApprovalLimitPrice)).await;
    q.min_sell_price = 75_030_000;
    update_approval(&mut env.base, &maker, &venue, ROLE_MAKER, q).await.unwrap();
    env.fill(&fa, fill_params(n)).await.unwrap();
}

#[tokio::test]
async fn stale_quote_is_bounded_by_the_makers_deviation_limit() {
    let mut env = Env::new().await;
    let t = env.now().await;
    let (maker, venue) = (env.maker.kp.insecure_clone(), env.venue);
    let mut q = approval_params(10_000 * USDC, t);
    q.max_price_deviation_bps = 30;
    update_approval(&mut env.base, &maker, &venue, ROLE_MAKER, q).await.unwrap();
    // The oracle ran to $75.30; selling at the old $75.03 ask is 36 bps under it
    set_price(&mut env.base, 75.30).await;
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::ApprovalPriceDeviation)).await;
    // The same deviation in the MM's favour is fine
    env.fill(&fa, VenueFillParams { taker_side: 1, ..fill_params(n) }).await.unwrap();
}

#[tokio::test]
async fn self_trade_is_rejected() {
    let mut env = Env::new().await;
    let t = env.now().await;
    let (taker, venue) = (env.taker.kp.insecure_clone(), env.venue);
    approve(&mut env.base, &taker, &venue, ROLE_MAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let n = env.nonce();
    let fa = env.accounts(&env.taker.key(), &env.taker.key(), n);
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::SelfTrade)).await;
}

#[tokio::test]
async fn min_signers_counts_parties_the_venue_marks_as_signers() {
    let mut env = Env::new().await;
    let admin = env.base.admin.insecure_clone();
    let slot = program_upgrade_authority(&mut env.base, &RELAY).await;
    let one = VenueParams { min_signers: 1, ..default_venue_params() };
    update_venue(&mut env.base, &admin, &RELAY, one, true, slot).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::MissingSigner)).await;
    let taker = env.taker.kp.insecure_clone();
    let maker = env.maker.kp.insecure_clone();
    relay_fill(&mut env.base, &RELAY, &fa, fill_params(n), &[&taker]).await.unwrap();

    let two = VenueParams { min_signers: 2, ..default_venue_params() };
    update_venue(&mut env.base, &admin, &RELAY, two, true, slot).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[&maker], perr(PerpsError::MissingSigner)).await;
    relay_fill(&mut env.base, &RELAY, &fa, fill_params(n), &[&taker, &maker]).await.unwrap();
}

#[tokio::test]
async fn market_state_gates_fills() {
    let mut env = Env::new().await;
    let guardian = env.base.guardian.insecure_clone();
    // Saturday on the CME schedule
    configure(&mut env.base, cme_config()).await.unwrap();
    set_time(&mut env.base, SATURDAY).await;
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::MarketClosed)).await;
    set_time(&mut env.base, WEDNESDAY).await;
    env.fill(&fa, fill_params(n)).await.unwrap();

    pause(&mut env.base, &guardian).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::MarketPaused)).await;
    // A settled market is also paused
    settle(&mut env.base, 75 * USDC).await.unwrap();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::MarketPaused)).await;
}

#[tokio::test]
async fn open_interest_cap_applies_to_both_sides() {
    let mut env = Env::new().await;
    let market_key = env.base.market;
    for long_side in [true, false] {
        patch::<Market>(&mut env.base, market_key, |m| {
            let near_cap = m.max_open_interest - 50 * CONTRACT;
            if long_side { m.long_open_interest = near_cap } else { m.short_open_interest = near_cap }
        }).await;
        let (fa, n) = env.std_accounts();
        for side in [0u8, 1u8] {
            env.rejects(&fa, VenueFillParams { taker_side: side, ..fill_params(n) }, &[], perr(PerpsError::OpenInterestCapExceeded)).await;
        }
        env.fill(&fa, VenueFillParams { size: 50 * CONTRACT, ..fill_params(n) }).await.unwrap();
        patch::<Market>(&mut env.base, market_key, |m| { m.long_open_interest = 0; m.short_open_interest = 0 }).await;
    }
}

#[tokio::test]
async fn each_side_needs_its_own_collateral() {
    let mut env = Env::new().await;
    let poor = trader(&mut env.base, 750_300_000 - 1).await;
    let t = env.now().await;
    approve(&mut env.base, &poor.kp, &env.venue, ROLE_MAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    approve(&mut env.base, &poor.kp, &env.venue, ROLE_TAKER, approval_params(10_000 * USDC, t)).await.unwrap();
    let n = env.nonce();
    let fa = env.accounts(&env.taker.key(), &poor.key(), n);
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::InsufficientCollateral)).await;
    let fa = env.accounts(&poor.key(), &env.maker.key(), n);
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::InsufficientCollateral)).await;
    mint_to(&mut env.base, poor.tokens, 1).await;
    deposit(&mut env.base, &poor, 1).await.unwrap();
    let fa = env.accounts(&env.taker.key(), &poor.key(), n);
    env.fill(&fa, fill_params(n)).await.unwrap();
    assert_eq!(user(&mut env.base, &poor.key()).await.collateral_balance, 0);
}

#[tokio::test]
async fn fill_size_is_capped_per_fill() {
    let mut env = Env::new().await;
    let admin = env.base.admin.insecure_clone();
    let slot = program_upgrade_authority(&mut env.base, &RELAY).await;
    let capped = VenueParams { max_fill_notional: 7_503 * USDC - 1, ..default_venue_params() };
    update_venue(&mut env.base, &admin, &RELAY, capped, true, slot).await.unwrap();
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::FillTooLarge)).await;
    let exact = VenueParams { max_fill_notional: 7_503 * USDC, ..default_venue_params() };
    update_venue(&mut env.base, &admin, &RELAY, exact, true, slot).await.unwrap();
    env.fill(&fa, fill_params(n)).await.unwrap();
}

#[tokio::test]
async fn degenerate_fill_params_are_rejected() {
    let mut env = Env::new().await;
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, VenueFillParams { size: 0, ..fill_params(n) }, &[], perr(PerpsError::InvalidFillParams)).await;
    env.rejects(&fa, VenueFillParams { price: 0, ..fill_params(n) }, &[], perr(PerpsError::InvalidFillParams)).await;
    env.rejects(&fa, VenueFillParams { taker_side: 2, ..fill_params(n) }, &[], perr(PerpsError::InvalidPositionSide)).await;
    // Notional rounds to zero: one base unit at a $0.0001 oracle
    set_price(&mut env.base, 0.0001).await;
    env.rejects(&fa, VenueFillParams { size: 1, price: 100, ..fill_params(n) }, &[], perr(PerpsError::InvalidFillParams)).await;
}

#[tokio::test]
async fn revoked_approval_refunds_rent_and_stops_fills() {
    let mut env = Env::new().await;
    let (maker, venue) = (env.maker.kp.insecure_clone(), env.venue);
    let approval = approval_pda(&maker.pubkey(), &venue, ROLE_MAKER);
    let rent = lamports(&mut env.base, approval).await;
    let before = lamports(&mut env.base, maker.pubkey()).await;
    // Only the owner can revoke
    let stranger = funded_keypair(&mut env.base).await;
    let forged = Instruction {
        program_id: perps_core::ID,
        accounts: vec![AccountMeta::new(stranger.pubkey(), true), AccountMeta::new(approval, false)],
        data: anchor_lang::InstructionData::data(&perps_core::instruction::RevokeVenueApproval {}),
    };
    assert_eq!(custom_error(send(&mut env.base.ctx, &[forged], &[&stranger]).await), aerr(AnchorError::ConstraintSeeds));

    revoke(&mut env.base, &maker, &venue, ROLE_MAKER).await.unwrap();
    assert!(!exists(&mut env.base, approval).await);
    // The test payer pays the fee, so the owner gets exactly the rent back
    assert_eq!(lamports(&mut env.base, maker.pubkey()).await, before + rent);
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], aerr(AnchorError::AccountNotInitialized)).await;
}

// --- admin ------------------------------------------------------------------------

#[tokio::test]
async fn only_the_admin_registers_and_updates_venues() {
    let mut env = Env::new().await;
    let guardian = env.base.guardian.insecure_clone();
    let admin = env.base.admin.insecure_clone();
    add_venue_program_data(&mut env.base, &RELAY2, 7).await;
    let ua = admin.pubkey();
    let p = default_venue_params();
    assert_eq!(custom_error(try_register_venue(&mut env.base, &guardian, &RELAY2, p, ua).await), perr(PerpsError::Unauthorized));
    // The admin must name the venue's upgrade authority
    assert_eq!(custom_error(try_register_venue(&mut env.base, &admin, &RELAY2, p, Pubkey::new_unique()).await), perr(PerpsError::InvalidVenueParams));
    try_register_venue(&mut env.base, &admin, &RELAY2, p, ua).await.unwrap();
    assert!(try_register_venue(&mut env.base, &admin, &RELAY2, p, ua).await.is_err(), "a venue is registered once");

    let v = load_venue(&mut env.base, &RELAY2).await;
    assert_eq!(v.authority, venue_authority(&env.base.market, &RELAY2).0);
    assert_eq!((v.market, v.program, v.program_data, v.upgrade_authority), (env.base.market, RELAY2, program_data_pda(&RELAY2), ua));
    assert_eq!((v.max_price_deviation_bps, v.max_oracle_age_secs, v.min_signers, v.max_fill_notional), (50, 15, 0, 50_000 * USDC));
    assert!(v.enabled && v.total_fills == 0);

    assert_eq!(custom_error(update_venue(&mut env.base, &guardian, &RELAY2, p, false, ua).await), perr(PerpsError::Unauthorized));
    let wide = VenueParams { max_price_deviation_bps: 100, max_oracle_age_secs: 30, ..p };
    update_venue(&mut env.base, &admin, &RELAY2, wide, false, ua).await.unwrap();
    let v = load_venue(&mut env.base, &RELAY2).await;
    assert_eq!((v.max_price_deviation_bps, v.max_oracle_age_secs, v.enabled, v.program, v.market), (100, 30, false, RELAY2, env.base.market));

    // The admin handover moves venue control too
    let new_admin = rotate_admin(&mut env.base).await;
    assert_eq!(custom_error(update_venue(&mut env.base, &admin, &RELAY2, p, true, ua).await), perr(PerpsError::Unauthorized));
    update_venue(&mut env.base, &new_admin, &RELAY2, p, true, ua).await.unwrap();
}

#[tokio::test]
async fn venue_params_are_validated() {
    let mut env = Env::new().await;
    let admin = env.base.admin.insecure_clone();
    add_venue_program_data(&mut env.base, &RELAY2, 1).await;
    let ua = admin.pubkey();
    let p = default_venue_params();
    let bad = [
        VenueParams { max_price_deviation_bps: 501, ..p },
        VenueParams { max_oracle_age_secs: 0, ..p },
        VenueParams { max_oracle_age_secs: 61, ..p },
        VenueParams { min_signers: 3, ..p },
        VenueParams { max_fill_notional: 0, ..p },
    ];
    for params in bad {
        assert_eq!(custom_error(try_register_venue(&mut env.base, &admin, &RELAY2, params, ua).await), perr(PerpsError::InvalidVenueParams));
        assert_eq!(custom_error(update_venue(&mut env.base, &admin, &RELAY, params, true, ua).await), perr(PerpsError::InvalidVenueParams));
    }
    let edges = VenueParams { max_price_deviation_bps: 500, max_oracle_age_secs: 60, min_signers: 2, max_fill_notional: 1 };
    try_register_venue(&mut env.base, &admin, &RELAY2, edges, ua).await.unwrap();

    // perps-core itself and non-executable accounts can't be venues
    assert_eq!(custom_error(try_register_venue(&mut env.base, &admin, &perps_core::ID, p, ua).await), perr(PerpsError::InvalidVenueParams));
    let wallet = funded_keypair(&mut env.base).await.pubkey();
    add_venue_program_data(&mut env.base, &wallet, 1).await;
    assert_eq!(custom_error(try_register_venue(&mut env.base, &admin, &wallet, p, ua).await), perr(PerpsError::InvalidVenueParams));
}

#[tokio::test]
async fn registering_in_a_settled_market_fails() {
    let mut env = Env::new().await;
    let admin = env.base.admin.insecure_clone();
    add_venue_program_data(&mut env.base, &RELAY2, 1).await;
    settle(&mut env.base, 75 * USDC).await.unwrap();
    assert_eq!(custom_error(try_register_venue(&mut env.base, &admin, &RELAY2, default_venue_params(), admin.pubkey()).await), perr(PerpsError::MarketSettled));
}

#[tokio::test]
async fn approval_params_are_validated() {
    let mut env = Env::new().await;
    let erin = trader(&mut env.base, 0).await;
    let t = env.now().await;
    let ok = approval_params(USDC, t);
    let bad = [
        VenueApprovalParams { max_leverage: 0, ..ok },
        VenueApprovalParams { max_leverage: 20_001, ..ok },
        VenueApprovalParams { max_price_deviation_bps: 10_001, ..ok },
        VenueApprovalParams { expires_at: t, ..ok },
        VenueApprovalParams { expires_at: t + 90 * 86_400 + 1, ..ok },
        VenueApprovalParams { allowed_sides: 0, ..ok },
        VenueApprovalParams { allowed_sides: 4, ..ok },
    ];
    let venue = env.venue;
    for params in bad {
        assert_eq!(custom_error(approve(&mut env.base, &erin.kp, &venue, ROLE_TAKER, params).await.map(|_| ())), perr(PerpsError::InvalidApprovalParams));
    }
    assert_eq!(custom_error(approve(&mut env.base, &erin.kp, &venue, 2, ok).await.map(|_| ())), perr(PerpsError::InvalidApprovalParams));
    let edge = VenueApprovalParams { max_leverage: 20_000, max_price_deviation_bps: 10_000, expires_at: t + 90 * 86_400, ..ok };
    let approval = approve(&mut env.base, &erin.kp, &venue, ROLE_TAKER, edge).await.unwrap();
    let a = env.approval(approval).await;
    assert_eq!((a.owner, a.venue, a.market, a.role, a.allowance, a.expires_at), (erin.key(), venue, env.base.market, ROLE_TAKER, USDC, t + 90 * 86_400));
    for params in bad {
        assert_eq!(custom_error(update_approval(&mut env.base, &erin.kp, &venue, ROLE_TAKER, params).await), perr(PerpsError::InvalidApprovalParams));
    }
    // Someone else can't update it
    let stranger = funded_keypair(&mut env.base).await;
    let mut forged = update_approval_ix(&env.base, &stranger.pubkey(), &venue, ROLE_TAKER, ok);
    forged.accounts[3].pubkey = approval;
    assert_eq!(custom_error(send(&mut env.base.ctx, &[forged], &[&stranger]).await), aerr(AnchorError::ConstraintSeeds));
}

#[tokio::test]
async fn fill_compute_units() {
    let mut env = Env::new().await;
    let (fa, n) = env.std_accounts();
    let payer = env.base.ctx.payer.pubkey();
    let ix = relay_ix(&RELAY, &fa, &payer, fill_params(n), &[]);
    let (result, units) = simulate(&mut env.base.ctx, &[ix], &[]).await;
    result.unwrap();
    println!("venue_fill via relay: {} CU", units);
    if is_sbf() {
        assert!(units > 0 && units < 100_000, "{} CU", units);
    }
}

/// The relay's instruction forwarding `inner` (to inner's own program, so
/// relays can be nested to model a router).
fn relay_wrap(relay_program: &Pubkey, inner: Instruction) -> Instruction {
    let mut accounts = vec![AccountMeta::new_readonly(inner.program_id, false)];
    accounts.extend(inner.accounts);
    Instruction { program_id: *relay_program, accounts, data: inner.data }
}

#[tokio::test]
async fn a_venue_cannot_widen_a_signing_takers_approval() {
    // The taker signs the transaction that calls the venue, and a signer stays
    // a signer in every CPI. Grants must not be possible from inside the venue.
    let mut env = Env::new().await;
    let t = env.now().await;
    let (taker, venue) = (env.taker.kp.insecure_clone(), env.venue);
    let wide = approval_params(1_000_000 * USDC, t);
    // RELAY is env.venue's program: as the top-level program it can't grant
    let inner = update_approval_ix(&env.base, &taker.pubkey(), &venue, ROLE_TAKER, wide);
    let result = send(&mut env.base.ctx, &[relay_wrap(&RELAY, inner)], &[&taker]).await;
    assert_eq!(custom_error(result), perr(PerpsError::ApprovalViaCpi));
    let fresh = trader(&mut env.base, DEPOSIT).await;
    let inner = approve_ix(&env.base, &fresh.key(), &venue, ROLE_TAKER, wide);
    let result = send(&mut env.base.ctx, &[relay_wrap(&RELAY, inner)], &[&fresh.kp]).await;
    assert_eq!(custom_error(result), perr(PerpsError::ApprovalViaCpi));
    // Nor behind a router (two CPIs deep)
    let inner = update_approval_ix(&env.base, &taker.pubkey(), &venue, ROLE_TAKER, wide);
    let routed = relay_wrap(&RELAY2, relay_wrap(&RELAY, inner));
    assert_eq!(custom_error(send(&mut env.base.ctx, &[routed], &[&taker]).await), perr(PerpsError::ApprovalViaCpi));
    assert_eq!(env.approval(approval_pda(&taker.pubkey(), &venue, ROLE_TAKER)).await.allowance, ALLOWANCE);

    // Narrowing is always allowed, even from the venue: it's the kill switch
    let paused = VenueApprovalParams { allowance: 0, ..approval_params(0, t) };
    let inner = update_approval_ix(&env.base, &taker.pubkey(), &venue, ROLE_TAKER, paused);
    send(&mut env.base.ctx, &[relay_wrap(&RELAY, inner)], &[&taker]).await.unwrap();
    assert_eq!(env.approval(approval_pda(&taker.pubkey(), &venue, ROLE_TAKER)).await.allowance, 0);

    // An owner's own wallet program (here RELAY2, which is not this venue's
    // program) may grant from one CPI deep, as a multisig vault does
    let inner = update_approval_ix(&env.base, &taker.pubkey(), &venue, ROLE_TAKER, wide);
    send(&mut env.base.ctx, &[relay_wrap(&RELAY2, inner)], &[&taker]).await.unwrap();
    let inner = approve_ix(&env.base, &fresh.key(), &venue, ROLE_TAKER, wide);
    send(&mut env.base.ctx, &[relay_wrap(&RELAY2, inner)], &[&fresh.kp]).await.unwrap();

    // Top level works as always, and revoking works from any CPI
    update_approval(&mut env.base, &taker, &venue, ROLE_TAKER, wide).await.unwrap();
    let revoke = relay_wrap(&RELAY, revoke_ix(&taker.pubkey(), &venue, ROLE_TAKER));
    send(&mut env.base.ctx, &[revoke], &[&taker]).await.unwrap();
    assert!(!exists(&mut env.base, approval_pda(&taker.pubkey(), &venue, ROLE_TAKER)).await);
}

// --- the LP pool behind venue pairs (docs/lp-pool.md §4.8, §17.2 #1, #4–#6, #9, #10) ---

/// LP mark NAV, `cash − U` (no vesting in these tests).
async fn nav_mark(base: &mut Base, mark: u64) -> i128 {
    let v = pool_view_at(base, mark).await;
    pool(base).await.cash as i128 - v.u
}

#[tokio::test]
async fn venue_fills_need_a_seeded_pool_and_feed_it() {
    let mut env = Env::with_pool(perps_core::state::PoolParams::neutral(), 0).await;
    let (fa, n) = env.std_accounts();
    env.rejects(&fa, fill_params(n), &[], perr(PerpsError::PoolHasNoLps)).await;

    let mut env = Env::new().await;
    let (tp, mp) = env.std_fill().await;
    let pl = pool(&mut env.base).await;
    // −(tc+mc) from free, +(tc+mc) to position collateral; both legs in the aggregates
    assert_eq!(pl.free_collateral, 2 * DEPOSIT - 753_300_000 - 750_300_000);
    assert_eq!(pl.position_collateral, 753_300_000 + 750_300_000);
    assert_eq!((pl.open_positions, pl.long_entry_sum, pl.short_entry_sum), (2, 100 * CONTRACT as u128 * 75_030_000, 100 * CONTRACT as u128 * 75_030_000));
    let owners = [env.taker.key(), env.maker.key()];
    assert_conservation(&mut env.base, 75_000_000, &owners, &[tp, mp]).await;
    assert_eq!(pool_view_at(&mut env.base, 80_000_000).await.u, 0);
}

/// §17.2 #1, the instructions `trading_needs_the_market_pool` in
/// integration.rs does not reach: with the market's pool account gone,
/// venue_fill, commit_close, add_margin, liquidate, settle_position_pnl
/// and adl all fail `AccountNotInitialized` (as do deposit and withdraw).
#[tokio::test]
async fn every_trading_instruction_needs_the_market_pool() {
    let mut env = Env::new().await;
    let (tp, _mp) = env.std_fill().await;
    let lp_pool = env.base.lp_pool;
    env.base.ctx.set_account(&lp_pool, &solana_sdk::account::AccountSharedData::default());
    let not_init = aerr(AnchorError::AccountNotInitialized);
    let (fa, n) = env.std_accounts();
    assert_eq!(custom_error(env.fill(&fa, fill_params(n)).await), not_init);
    let (taker, keeper) = (env.taker.key(), env.keeper.kp.insecure_clone());
    let t = Trader { kp: env.taker.kp.insecure_clone(), tokens: env.taker.tokens, user: env.taker.user };
    assert_eq!(custom_error(close(&mut env.base, &t, tp).await), not_init);
    assert_eq!(custom_error(add_margin(&mut env.base, &t, tp, USDC).await), not_init);
    let k = Trader { kp: keeper, tokens: env.keeper.tokens, user: env.keeper.user };
    assert_eq!(custom_error(liquidate(&mut env.base, &k, &taker, tp).await), not_init);
    assert_eq!(custom_error(settle_pnl(&mut env.base, tp).await), not_init);
    assert_eq!(custom_error(adl(&mut env.base, None, &taker, tp, 0, 0).await), not_init);
    assert_eq!(custom_error(deposit(&mut env.base, &t, USDC).await), not_init);
    assert_eq!(custom_error(withdraw(&mut env.base, &t, USDC).await), not_init);
}

#[tokio::test]
async fn matched_pairs_leave_nav_unchanged() {
    let mut env = Env::new().await;
    let start_cash = pool(&mut env.base).await.cash;
    let v0 = pool_view_at(&mut env.base, 75_000_000).await;
    let (tp, mp) = env.std_fill().await;
    // A second pair at the other band edge, taker short
    let (fa, n) = env.std_accounts();
    let p2 = VenueFillParams { taker_side: 1, price: 74_700_000, ..fill_params(n) };
    env.fill(&fa, p2).await.unwrap();
    let owners = [env.taker.key(), env.maker.key()];
    let all = [tp, mp, fa.taker_position, fa.maker_position];
    for (t, price) in [(WEDNESDAY + 3_600, 78.0), (WEDNESDAY + 7_200, 71.5), (WEDNESDAY + 10_800, 75.0)] {
        set_time(&mut env.base, t).await;
        set_price(&mut env.base, price).await;
        update_funding(&mut env.base).await.unwrap();
        let mark = usd(price);
        let v = pool_view_at(&mut env.base, mark).await;
        // Matched: U is exactly 0, NAV is the seed within slack
        assert_eq!(v.u, 0);
        assert!((v.nav_mint - v0.nav_mint).abs() <= 8 && (v.nav_redeem - v0.nav_redeem).abs() <= 8);
        assert_conservation(&mut env.base, mark, &owners, &all).await;
    }
    set_price(&mut env.base, 76.0).await;
    for (who, p) in [(0, tp), (1, mp), (0, fa.taker_position), (1, fa.maker_position)] {
        let t = if who == 0 { &env.taker } else { &env.maker };
        close(&mut env.base, t, p).await.unwrap();
    }
    // Cash is back where it started; the close fees went to insurance (neutral target)
    let fees = 4 * 3_751_500 - 2 * 3_751_500 + 2 * 3_735_000;
    assert_eq!(pool(&mut env.base).await.cash, start_cash);
    assert_eq!(market(&mut env.base).await.insurance_fund, fees);
    assert_buckets(&mut env.base).await;
}

#[tokio::test]
async fn an_orphan_leg_is_valued_like_any_position() {
    for winner_first in [true, false] {
        let mut env = Env::new().await;
        let (tp, mp) = env.std_fill().await;
        set_price(&mut env.base, 78.0).await;
        let before = nav_mark(&mut env.base, 78_000_000).await;
        let (first, p) = if winner_first { (&env.taker, tp) } else { (&env.maker, mp) };
        close(&mut env.base, first, p).await.unwrap();
        // The survivor is ordinary net exposure: NAV moves only by the fee
        // (insurance) and the 1-unit truncation slack
        let after = nav_mark(&mut env.base, 78_000_000).await;
        assert!((after - before).abs() <= 1, "{} vs {}", after, before);
        let v = pool_view_at(&mut env.base, 78_000_000).await;
        assert_eq!(v.u, if winner_first { -297 * USDC as i128 } else { 297 * USDC as i128 });
    }
}

#[tokio::test]
async fn a_settled_loser_does_not_haircut_the_winner() {
    let mut env = Env::new().await;
    let (tp, mp) = env.std_fill().await;
    set_price(&mut env.base, 78.0).await;
    // The losing short settles its −$297 into cash; NAV does not move (F3)
    let before = nav_mark(&mut env.base, 78_000_000).await;
    let maker_before: Position = load(&mut env.base, mp).await;
    settle_pnl(&mut env.base, mp).await.unwrap();
    let m: Position = load(&mut env.base, mp).await;
    assert_eq!((m.entry_price, m.collateral, m.realized_pnl), (78_000_000, 750_300_000 - 297 * USDC, -297 * USDC as i64));
    assert_eq!(m.equity(78_000_000, 0), maker_before.equity(78_000_000, 0));
    assert_eq!(m.opened_price, 75_030_000);
    assert_eq!(nav_mark(&mut env.base, 78_000_000).await, before);
    // The winner closes with no haircut: $753.30 + $297 − $3.7515
    let paid = balance(&mut env.base, &env.taker).await;
    close(&mut env.base, &env.taker, tp).await.unwrap();
    assert_eq!(balance(&mut env.base, &env.taker).await - paid, 1_046_548_500);
    // LP exits stay open
    let seed = Lp { kp: env.base.seed_lp.kp.insecure_clone(), tokens: env.base.seed_lp.tokens, position: env.base.seed_lp.position };
    lp_request(&mut env.base, &seed, 1_000 * USDC).await.unwrap();
    lp_withdraw(&mut env.base, &seed).await.unwrap();
    // The maker later closes at $78 for its remaining collateral less the
    // fee on its opened notional (D21): realized PnL accumulates
    close(&mut env.base, &env.maker, mp).await.unwrap();
    let m: Position = load(&mut env.base, mp).await;
    assert_eq!(m.realized_pnl, -297 * USDC as i64 - 3_751_500);
    assert_eq!(user(&mut env.base, &env.maker.key()).await.realized_pnl, -297 * USDC as i64 - 3_751_500);
    assert_buckets(&mut env.base).await;
}

#[tokio::test]
async fn winners_wait_for_cash_and_settle_pnl_brings_it() {
    let mut env = Env::new().await;
    let (tp, mp) = env.std_fill().await;
    set_price(&mut env.base, 78.0).await;
    // A house long of 200 at $78 makes the taker's close lower |net| (no
    // close cap) and keeps U at 0
    let carol = trader(&mut env.base, 5_000 * USDC).await;
    open(&mut env.base, &carol, 0, 200, 5).await.unwrap();
    // Drain LP cash to $100 (as if LPs had lost it): U = 0, so no solvency
    // haircut, and the $297 payout does not fit
    let lp = env.base.lp_pool;
    patch::<perps_core::state::LpPool>(&mut env.base, lp, |p| p.cash = 100 * USDC).await;
    // Decided at the close's t*: a miss, the position as it was (the owner
    // executes, so the 0 is no keeper fee by construction; that a keeper is
    // paid nothing for a miss the trader did not cause is orders/close.rs')
    assert_eq!(not_filled(close(&mut env.base, &env.taker, tp).await), (perr(PerpsError::PoolCashInsufficient), 0));
    // Settling a winner, or a loss the collateral cannot cover, is refused
    assert_eq!(custom_error(settle_pnl(&mut env.base, tp).await), perr(PerpsError::NothingToSettle));
    set_price(&mut env.base, 85.0).await;
    assert_eq!(custom_error(settle_pnl(&mut env.base, mp).await), perr(PerpsError::SettleWouldBankrupt));
    set_price(&mut env.base, 78.0).await;
    settle_pnl(&mut env.base, mp).await.unwrap();
    assert_eq!(pool(&mut env.base).await.cash, 397 * USDC);
    let free = balance(&mut env.base, &env.taker).await;
    close(&mut env.base, &env.taker, tp).await.unwrap();
    assert_eq!(balance(&mut env.base, &env.taker).await - free, 1_046_548_500);
    assert_eq!(pool(&mut env.base).await.cash, 100 * USDC);
}

/// Red-team F1: a self-crossed pair cannot dump naked net on the pool by
/// closing one leg.
#[tokio::test]
async fn closing_one_leg_of_a_self_cross_is_capped() {
    // Net cap 0.5% of $1M = $5,000 of net
    let params = perps_core::state::PoolParams { k_net_bps: 50, adl_net_target_bps: 0, ..perps_core::state::PoolParams::neutral() };
    let mut env = Env::with_pool(params, LP_SEED).await;
    // House net +60 contracts ($4,500)
    let carol = trader(&mut env.base, 10_000 * USDC).await;
    open(&mut env.base, &carol, 0, 60, 5).await.unwrap();
    let (tp, mp) = env.std_fill().await;
    // Closing the short leg takes net to +160 ($12,000): refused at commit
    assert_eq!(commit_refused(close(&mut env.base, &env.maker, mp).await), perr(PerpsError::PoolExposureLimit));
    // Hedging on the venue leaves net unchanged, so it is never capped
    let (fa, n) = env.std_accounts();
    env.fill(&fa, VenueFillParams { taker_side: 1, ..fill_params(n) }).await.unwrap();
    // Closing the long leg lowers |net| (60 → 40): allowed
    close(&mut env.base, &env.taker, tp).await.unwrap();
    assert_buckets(&mut env.base).await;
}

/// Review finding (deficit ADL bypassing the caps): while bad debt is
/// pending, house opens are frozen, but a permissionless deficit ADL of one
/// leg of a self-cross would leave its other leg as naked net. A mode-0 ADL
/// that raises |net| is held to the close-path caps like a close.
#[tokio::test]
async fn deficit_adl_of_one_leg_of_a_self_cross_is_capped() {
    // Net cap 0.5% of $1M = $5,000 of net
    let params = perps_core::state::PoolParams { k_net_bps: 50, adl_net_target_bps: 0, ..perps_core::state::PoolParams::neutral() };
    let mut env = Env::with_pool(params, LP_SEED).await;
    // House net +60 contracts ($4,500)
    let carol = trader(&mut env.base, 10_000 * USDC).await;
    open(&mut env.base, &carol, 0, 60, 5).await.unwrap();
    let (_tp, mp) = env.std_fill().await;
    // $1 of long bad debt pending, its floor fully decayed; the short leg
    // (entry $75.03) is a winner at $75
    let t = env.now().await;
    let lp_pool = env.base.lp_pool;
    patch::<perps_core::state::LpPool>(&mut env.base, lp_pool, |p| {
        p.pending_bad_debt_long = USDC;
        p.pending_since_long = t;
    })
    .await;
    set_time(&mut env.base, t + perps_core::state::ADL_FLOOR_DECAY_SECS).await;
    set_price(&mut env.base, 75.0).await;
    let maker = env.maker.key();
    // House opens are frozen while debt is pending (at commit)
    assert_eq!(commit_refused(open(&mut env.base, &carol, 0, 1, 5).await), perr(PerpsError::PoolAdlPending));
    // ADL of the whole short leg would take net to +160 ($12,000): refused
    assert_eq!(custom_error(adl(&mut env.base, None, &maker, mp, 0, 0).await), perr(PerpsError::PoolExposureLimit));
    // 6 contracts (net 66, $4,950) fit
    adl(&mut env.base, None, &maker, mp, 0, 6 * CONTRACT).await.unwrap();
    assert_eq!(pool_view_at(&mut env.base, 75_000_000).await.net, 66 * CONTRACT as i128);
    assert_buckets(&mut env.base).await;
}

/// §17.2 #2: `max_pool_cash` is compared with NAV_mint, so a matched loser
/// settling its loss into cash does not use up the cap.
#[tokio::test]
async fn max_pool_cash_ignores_a_matched_loser_settling_in() {
    let mut env = Env::new().await;
    let (_tp, mp) = env.std_fill().await;
    set_price(&mut env.base, 78.0).await;
    let v0 = pool_view_at(&mut env.base, 78_000_000).await;
    let admin = env.base.admin.insecure_clone();
    set_max_pool_cash(&mut env.base, &admin, v0.nav_mint as u64 + 100 * USDC).await.unwrap();
    // The losing short pays $297 into cash; U rises by the same amount
    let cash0 = pool(&mut env.base).await.cash;
    settle_pnl(&mut env.base, mp).await.unwrap();
    assert_eq!(pool(&mut env.base).await.cash, cash0 + 297 * USDC);
    let v1 = pool_view_at(&mut env.base, 78_000_000).await;
    assert!((v1.nav_mint - v0.nav_mint).abs() <= 2, "{} vs {}", v1.nav_mint, v0.nav_mint);
    // The $100 of headroom is still there (less the slack)
    let l2 = lp(&mut env.base, 200 * USDC).await;
    lp_deposit(&mut env.base, &l2, 100 * USDC - 10, 0).await.unwrap();
    // Judged at the deposit's t*: a miss, the reserve back in full
    assert_eq!(not_filled(lp_deposit(&mut env.base, &l2, 20 * USDC, 0).await), (perr(PerpsError::PoolCashCapExceeded), 0));
}

/// §17.2 #8, red-team F7: a pending withdrawal shrinks capNAV for new opens
/// but not B, which the close-path cap uses.
#[tokio::test]
async fn pending_withdrawals_shrink_capnav_but_not_b_for_closes() {
    // Net cap 10%: $100k of net on B ≈ $1M
    let params = perps_core::state::PoolParams { k_net_bps: 1_000, adl_net_target_bps: 0, ..perps_core::state::PoolParams::neutral() };
    let mut env = Env::with_pool(params, LP_SEED).await;
    let carol = trader(&mut env.base, 100_000 * USDC).await;
    open(&mut env.base, &carol, 0, 1_200, 5).await.unwrap(); // $90k of net
    let (_tp, mp) = env.std_fill().await;
    let seed = Lp { kp: env.base.seed_lp.kp.insecure_clone(), tokens: env.base.seed_lp.tokens, position: env.base.seed_lp.position };
    lp_request(&mut env.base, &seed, LP_SEED / 2).await.unwrap();
    let v = pool_view_at(&mut env.base, 75_000_000).await;
    assert!(v.cap_nav * 2 <= v.b + 2 && v.b > 999_990 * USDC as u128);
    // Opens: capNAV ≈ $500k, cap ≈ $50k, already exceeded
    assert_eq!(commit_refused(open(&mut env.base, &carol, 0, 1, 5).await), perr(PerpsError::PoolExposureLimit));
    // Closing the short leg raises net to 1,300 contracts ($97.5k): within 10% of B
    close(&mut env.base, &env.maker, mp).await.unwrap();
    assert_eq!(pool_view_at(&mut env.base, 75_000_000).await.net, 1_300 * CONTRACT as i128);
}

/// Red-team F1 against the weekend bound (D43): closing one leg of a
/// self-cross is held to the weekend cap (`PoolWeekendExposureLimit`) at any
/// time while `W > 0`, not only inside the window.
#[tokio::test]
async fn closing_one_leg_of_a_self_cross_is_weekend_capped_outside_the_window_too() {
    // α = 0.2%; k_net = 2% of capital validates at G = IM = 10%. The CME
    // config then sets the weekend IM, so G = 20%: $10,000 of net on the
    // weekend cap, $20,000 on the net cap
    let params = perps_core::state::PoolParams { weekend_cap_window_secs: 86_400, weekend_lp_loss_bps: 20, k_net_bps: 200, adl_net_target_bps: 0, ..perps_core::state::PoolParams::neutral() };
    let mut env = Env::with_pool(params, LP_SEED).await;
    configure(&mut env.base, cme_config()).await.unwrap();
    // House net +60 contracts ($4,500), opened on Wednesday
    let carol = trader(&mut env.base, 10_000 * USDC).await;
    open(&mut env.base, &carol, 0, 60, 5).await.unwrap();
    // A venue pair is never capped
    let (tp, mp) = env.std_fill().await;
    // Closing the short leg takes net to +160 ($12,000): over the weekend
    // cap (the net cap would allow it), on Wednesday, outside W, at commit
    assert_eq!(commit_refused(close(&mut env.base, &env.maker, mp).await), perr(PerpsError::PoolWeekendExposureLimit));
    // Friday 10:00 ET: inside the 24 h window, outside the 2 h margin window
    let friday_morning = FRIDAY_CLOSE - 7 * 3_600;
    set_time(&mut env.base, friday_morning).await;
    assert_eq!(commit_refused(close(&mut env.base, &env.maker, mp).await), perr(PerpsError::PoolWeekendExposureLimit));
    // Closing the long leg lowers |net| (60 → 40): allowed
    close(&mut env.base, &env.taker, tp).await.unwrap();
    assert_buckets(&mut env.base).await;
}

/// §6.3 on a venue leg: a stage-1 slice keeps the remainder open, never
/// touches the house notional (venue positions are not house risk), and the
/// pool's aggregates follow the slice (checked after every transaction).
#[tokio::test]
async fn venue_legs_take_stage_one_slices() {
    let params = perps_core::state::PoolParams {
        backstop_threshold_bps: 6_667,
        liq_penalty_bps: 200,
        liq_keeper_share_bps: 2_000,
        min_liq_slice_bps: 2_000,
        liq_min_remaining_notional: 100 * USDC,
        ..perps_core::state::PoolParams::neutral()
    };
    let mut env = Env::with_pool(params, LP_SEED).await;
    let (tp, mp) = env.std_fill().await;
    // Taker long 100 @ $75.03 with $753.30: at $71 equity is $350.30, 4.93% of mark notional
    set_price(&mut env.base, 71.0).await;
    let keeper = env.keeper.kp.insecure_clone();
    let ix = liquidate_ix(&env.base, &env.keeper, &env.taker.key(), tp);
    let ev: Vec<perps_core::events::PositionLiquidated> = send_events(&mut env.base.ctx, &[ix], &[&keeper]).await.unwrap();
    assert_eq!(ev[0].stage, 1);
    let t: Position = load(&mut env.base, tp).await;
    assert!(t.status == PositionStatus::Open && t.size < 100 * CONTRACT && t.size + ev[0].size_closed == 100 * CONTRACT);
    assert_eq!(user(&mut env.base, &env.taker.key()).await.house_entry_notional, 0);
    // The short leg is the only other position
    let owners = [env.taker.key(), env.maker.key(), env.keeper.key()];
    assert_conservation(&mut env.base, 71 * USDC, &owners, &[tp, mp]).await;
}
