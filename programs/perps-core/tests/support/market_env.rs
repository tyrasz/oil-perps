//! Shared harness for perps-core's venue tests and the programs that sit beside
//! perps-core (orderbook, vamm, mm-registry): a perps-core config + OIL market
//! whose admin is the upgrade authority, with a separate guardian, a fresh
//! oracle and helpers for traders, venues, approvals and positions.
//! Included with `#[path]` from those crates' integration tests.

use anchor_lang::{AccountDeserialize, AccountSerialize, InstructionData, ToAccountMetas};
use perps_core::errors::PerpsError;
use perps_core::instructions::{
    CommitCloseParams, CommitOrderParams, InitializeMarketParams, MarketConfigParams, ProtocolRolesParams,
    VenueApprovalParams, VenueParams,
};
use perps_core::events::{OrderCancelled, OrderExecuted, OrderNotFilled};
use perps_core::state::{
    LpPool, LpPosition, Market, OrderKind, PendingOrder, PoolParams, Position, PositionStatus, Side, UserAccount, Venue,
};
use perps_core::pyth_receiver::{parse_price_update_v2, set_publish_times, set_publish_window, PriceUpdateV2View};
pub use solana_program_test::{BanksClientError, ProgramTest, ProgramTestContext};
#[allow(unused_imports)]
pub use solana_sdk::{
    account::{Account, AccountSharedData},
    bpf_loader_upgradeable::{self, UpgradeableLoaderState},
    clock::Clock,
    compute_budget::ComputeBudgetInstruction,
    instruction::{AccountMeta, Instruction, InstructionError},
    program_pack::Pack,
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    system_instruction, system_program, sysvar,
    transaction::{Transaction, TransactionError},
};

/// Stands in for the Pyth Solana Receiver: owner of the test feeds and the
/// configured `oracle_program`.
pub const PYTH_PROGRAM: Pubkey = Pubkey::new_from_array([0x50; 32]);
/// The test OIL market's Pyth feed id: Commodities.USOILSPOT's
/// (925ca92f…b3e6; docs/lp-pool.md D47), the SDK fixtures' id. No longer the
/// production OIL feed: Pyth dropped USOILSPOT at its 2026-08-26 Core
/// upgrade (D53), so it is only a test value here.
pub const OIL_FEED_ID: [u8; 32] = [
    0x92, 0x5c, 0xa9, 0x2f, 0xf0, 0x05, 0xae, 0x94, 0x3c, 0x15, 0x8e, 0x35, 0x63, 0xf5, 0x96, 0x98,
    0xce, 0x7e, 0x75, 0xc5, 0xa8, 0xc8, 0xdd, 0x43, 0x30, 0x3a, 0x0a, 0x15, 0x48, 0x87, 0xb3, 0xe6,
];
pub const USDC: u64 = 1_000_000;
pub const CONTRACT: u64 = 1_000_000;
pub const OIL_PRICE: f64 = 75.0;
/// LP cash the protocol seeds every market's pool with (docs/lp-pool.md §15.2).
pub const LP_SEED: u64 = 1_000_000 * USDC;

// Fri 2026-11-13 17:00 ET (22:00 UTC) is a weekly close on the CME schedule.
pub const FRIDAY_CLOSE: i64 = 1_794_607_200;
/// Wed 2026-11-11 12:00 ET: in session, outside any pre-close window. `start` sets the clock here.
pub const WEDNESDAY: i64 = 1_794_416_400;
pub const SATURDAY: i64 = FRIDAY_CLOSE + 86_400;

pub fn perps_process(program_id: &Pubkey, accounts: &[solana_sdk::account_info::AccountInfo], data: &[u8]) -> solana_sdk::entrypoint::ProgramResult {
    // Anchor 1.2's entry wants one lifetime for the id, the accounts and the data
    let program_id: &Pubkey = Box::leak(Box::new(*program_id));
    let data: &[u8] = Box::leak(data.to_vec().into_boxed_slice());
    let accounts = Box::leak(Box::new(accounts.to_vec()));
    perps_core::entry(program_id, accounts, data)
}

pub fn pda(seeds: &[&[u8]], program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(seeds, program).0
}

pub fn config_pda() -> Pubkey {
    pda(&[b"config"], &perps_core::ID)
}

pub fn user_pda(owner: &Pubkey, market: &Pubkey) -> Pubkey {
    pda(&[b"user", owner.as_ref(), market.as_ref()], &perps_core::ID)
}

pub fn vault_pda(market: &Pubkey) -> Pubkey {
    pda(&[b"vault", market.as_ref()], &perps_core::ID)
}

pub fn vault_token_pda(market: &Pubkey) -> Pubkey {
    pda(&[b"vault_token", market.as_ref()], &perps_core::ID)
}

/// `[b"lp_pool", market]`.
pub fn lp_pool_pda(market: &Pubkey) -> Pubkey {
    pda(&[LpPool::SEED, market.as_ref()], &perps_core::ID)
}

/// `[b"lp_position", lp_pool, owner, &[class]]`.
pub fn lp_position_pda(lp_pool: &Pubkey, owner: &Pubkey, class: u8) -> Pubkey {
    pda(&[LpPosition::SEED, lp_pool.as_ref(), owner.as_ref(), &[class]], &perps_core::ID)
}

/// The upgradeable loader's ProgramData address for `program`.
pub fn program_data_pda(program: &Pubkey) -> Pubkey {
    pda(&[program.as_ref()], &bpf_loader_upgradeable::id())
}

/// perps-core's Venue record for `program` in `market`.
pub fn venue_pda(market: &Pubkey, program: &Pubkey) -> Pubkey {
    pda(&[b"venue", market.as_ref(), program.as_ref()], &perps_core::ID)
}

/// The PDA `program` signs venue_fill with: `[b"perps_venue", market]` under `program`.
pub fn venue_authority(market: &Pubkey, program: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[b"perps_venue", market.as_ref()], program)
}

pub const ROLE_TAKER: u8 = perps_core::state::ROLE_TAKER;
pub const ROLE_MAKER: u8 = perps_core::state::ROLE_MAKER;
pub const SIDE_LONG: u8 = perps_core::state::SIDE_LONG;
pub const SIDE_SHORT: u8 = perps_core::state::SIDE_SHORT;

pub fn approval_pda(owner: &Pubkey, venue: &Pubkey, role: u8) -> Pubkey {
    pda(&[b"venue_approval", owner.as_ref(), venue.as_ref(), &[role]], &perps_core::ID)
}

/// Taker position of a venue fill: `[b"vposition", taker, market, nonce]`.
pub fn vposition(owner: &Pubkey, market: &Pubkey, nonce: u64) -> Pubkey {
    pda(&[b"vposition", owner.as_ref(), market.as_ref(), &nonce.to_le_bytes()], &perps_core::ID)
}

/// Maker position of a venue fill: `[b"vmaker", taker_position]`.
pub fn vmaker(taker_position: &Pubkey) -> Pubkey {
    pda(&[b"vmaker", taker_position.as_ref()], &perps_core::ID)
}

pub fn ix(program_id: Pubkey, accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction { program_id, accounts: accounts.to_account_metas(None), data: data.data() }
}

fn perps_ix(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    ix(perps_core::ID, accounts, data)
}

pub fn compute_budget_ix(units: u32) -> Instruction {
    ComputeBudgetInstruction::set_compute_unit_limit(units)
}

/// Whether the tests run against SBF binaries (`SBF_OUT_DIR` set).
pub fn is_sbf() -> bool {
    std::env::var("SBF_OUT_DIR").is_ok() || std::env::var("BPF_OUT_DIR").is_ok()
}

pub async fn send(ctx: &mut ProgramTestContext, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), BanksClientError> {
    let payer = ctx.payer.insecure_clone();
    let mut all: Vec<&Keypair> = vec![&payer];
    all.extend_from_slice(signers);
    let blockhash = ctx.get_new_latest_blockhash().await.unwrap();
    let result = ctx.banks_client.process_transaction(Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &all, blockhash)).await;
    if result.is_ok() {
        watch_buckets(ctx, ixs).await;
    }
    result
}

// --- §11 bucket invariant, checked after every transaction --------------------------
//
// Every successful transaction sent through `send` (and the other harnesses'
// senders that call `watch_buckets`) is followed by a check of each LP pool it
// touched (directly, through its market, or through its vault token account):
//
// - `surplus = vault tokens − Σ buckets` is ≥ 0 (§11) and is exactly what it
//   was after the previous transaction, so every instruction is zero-sum
//   across the buckets plus the tokens it moved. Only a direct SPL transfer to
//   the vault (a top-level spl-token instruction naming it) or a `patch` may
//   move it; both re-baseline.
// - `free_collateral` == Σ UserAccount (collateral_balance +
//   reserved_collateral) and `position_collateral`, the entry / funding
//   aggregates, `open_positions` and both open interests == the sums over
//   open positions (`Opening` ones hold nothing and are skipped), and each
//   user's `house_entry_notional` == Σ `opened_notional` of its open house
//   positions, over every UserAccount and Position any transaction has
//   named;
// - the delayed-order reservations (docs/lp-pool.md D57) == the sums over the
//   live PendingOrders any transaction has named: each user's
//   `reserved_collateral` (Σ `reserved`) and `pending_house_notional` (Σ an
//   open's notional bound), the market's `pending_long_oi` /
//   `pending_short_oi` (Σ open sizes per side) and `pending_buy_size` /
//   `pending_sell_size` (Σ the sizes of opens and closes trading that way:
//   a long's open and a short's close buy).
//
// A test that writes those sums directly (`patch`) turns this part off for
// that pool.

#[cfg(test)]
mod bucket_watch {
    use super::*;
    use perps_core::state::ExecutionSource;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    pub struct Watch {
        pub market: Pubkey,
        pub surplus: Option<i128>,
        pub users: BTreeSet<Pubkey>,
        pub positions: BTreeSet<Pubkey>,
        pub orders: BTreeSet<Pubkey>,
        pub sums_off: bool,
        /// Transactions checked
        pub checks: u64,
    }

    thread_local! {
        pub static WATCH: RefCell<BTreeMap<Pubkey, Watch>> = RefCell::new(BTreeMap::new());
    }

    async fn fetch(ctx: &mut ProgramTestContext, address: Pubkey) -> Option<Account> {
        ctx.banks_client.get_account(address).await.unwrap()
    }

    async fn fetch_as<T: AccountDeserialize>(ctx: &mut ProgramTestContext, address: Pubkey) -> Option<T> {
        let a = fetch(ctx, address).await?;
        if a.owner != perps_core::ID {
            return None;
        }
        T::try_deserialize(&mut a.data.as_slice()).ok()
    }

    async fn token_amount(ctx: &mut ProgramTestContext, address: Pubkey) -> u64 {
        fetch(ctx, address).await.map(|a| spl_token::state::Account::unpack(&a.data).unwrap().amount).unwrap_or(0)
    }

    pub async fn surplus(ctx: &mut ProgramTestContext, pool_key: Pubkey) -> Option<(i128, LpPool, Market)> {
        let p: LpPool = fetch_as(ctx, pool_key).await?;
        let m: Market = fetch_as(ctx, p.market).await?;
        let vault = token_amount(ctx, vault_token_pda(&p.market)).await as i128;
        Some((vault - perps_core::state::bucket_total(&p, &m) as i128, p, m))
    }

    /// The sums of §1.2 and of the order reservations over the watched
    /// accounts, or a description of the first mismatch.
    pub async fn check_sums(
        ctx: &mut ProgramTestContext,
        p: &LpPool,
        m: &Market,
        users: &BTreeSet<Pubkey>,
        positions: &BTreeSet<Pubkey>,
        orders: &BTreeSet<Pubkey>,
    ) -> Result<(), String> {
        let mut free = 0u128;
        let mut house: BTreeMap<Pubkey, u128> = BTreeMap::new();
        let mut owners: BTreeMap<Pubkey, Pubkey> = BTreeMap::new();
        // Per owner: (reserved, pending house notional) as the user holds them
        let mut held: BTreeMap<Pubkey, (u128, u128)> = BTreeMap::new();
        for &u in users {
            if let Some(acct) = fetch_as::<UserAccount>(ctx, u).await {
                free += acct.collateral_balance as u128 + acct.reserved_collateral as u128;
                house.insert(acct.owner, 0);
                owners.insert(acct.owner, u);
                held.insert(acct.owner, (acct.reserved_collateral as u128, acct.pending_house_notional as u128));
            }
        }
        // The same, summed over the live orders
        let mut owed: BTreeMap<Pubkey, (u128, u128)> = held.keys().map(|&o| (o, (0, 0))).collect();
        let (mut long_oi, mut short_oi, mut buys, mut sells) = (0u128, 0u128, 0u128, 0u128);
        for &a in orders {
            let o: PendingOrder = match fetch_as(ctx, a).await {
                Some(o) => o,
                None => continue,
            };
            let e = owed.entry(o.owner).or_insert((0, 0));
            e.0 += o.reserved as u128;
            if o.kind == OrderKind::Open {
                e.1 += o.open_bound().ok_or("an open order's bound overflows")? as u128;
                match o.side {
                    Side::Long => { long_oi += o.size as u128; buys += o.size as u128; }
                    Side::Short => { short_oi += o.size as u128; sells += o.size as u128; }
                }
            } else if o.kind == OrderKind::Close {
                // A long's close sells, a short's buys: the size committed
                match o.side {
                    Side::Long => sells += o.size as u128,
                    Side::Short => buys += o.size as u128,
                }
            }
        }
        if held != owed {
            return Err(format!("(reserved_collateral, pending_house_notional) per owner {:?} != Σ orders {:?}", held, owed));
        }
        let pending = (m.pending_long_oi as u128, m.pending_short_oi as u128, m.pending_buy_size as u128, m.pending_sell_size as u128);
        if pending != (long_oi, short_oi, buys, sells) {
            return Err(format!("pending (long_oi, short_oi, buy, sell) {:?} != Σ orders {:?}", pending, (long_oi, short_oi, buys, sells)));
        }
        let (mut open, mut pc, mut le, mut se, mut lf, mut sf, mut loi, mut soi) = (0u64, 0u128, 0u128, 0u128, 0i128, 0i128, 0u128, 0u128);
        for &a in positions {
            let q: Position = match fetch_as(ctx, a).await {
                Some(q) => q,
                None => continue,
            };
            if q.status != PositionStatus::Open {
                continue;
            }
            open += 1;
            pc += q.collateral as u128;
            let (e, f) = (q.size as u128 * q.entry_price as u128, q.size as i128 * q.last_funding_payment as i128);
            match q.side {
                perps_core::state::Side::Long => { le += e; lf += f; loi += q.size as u128; }
                perps_core::state::Side::Short => { se += e; sf += f; soi += q.size as u128; }
            }
            if q.execution_source == ExecutionSource::OrderBook {
                *house.entry(q.owner).or_insert(0) += q.opened_notional(q.size) as u128;
            }
        }
        if free != p.free_collateral as u128 {
            return Err(format!("free_collateral {} != Σ users (balance + reserved) {}", p.free_collateral, free));
        }
        if (open, pc) != (p.open_positions, p.position_collateral as u128) {
            return Err(format!("(open_positions, position_collateral) {:?} != Σ positions {:?}", (p.open_positions, p.position_collateral), (open, pc)));
        }
        if (le, se, lf, sf) != (p.long_entry_sum, p.short_entry_sum, p.long_funding_sum, p.short_funding_sum) {
            return Err(format!("aggregates {:?} != Σ positions {:?}", (p.long_entry_sum, p.short_entry_sum, p.long_funding_sum, p.short_funding_sum), (le, se, lf, sf)));
        }
        if (loi, soi) != (m.long_open_interest as u128, m.short_open_interest as u128) {
            return Err(format!("open interest {:?} != Σ positions {:?}", (m.long_open_interest, m.short_open_interest), (loi, soi)));
        }
        for (owner, h) in house {
            if let Some(&u) = owners.get(&owner) {
                let acct: UserAccount = fetch_as(ctx, u).await.unwrap();
                if acct.house_entry_notional as u128 != h {
                    return Err(format!("house_entry_notional of {} is {} != Σ opened_notional {}", owner, acct.house_entry_notional, h));
                }
            }
        }
        Ok(())
    }
}

/// Check the §11 bucket invariant (and the §1.2 sums) for every pool `ixs`
/// touched, after they succeeded. See the comment above `bucket_watch`.
#[cfg(test)]
pub async fn watch_buckets(ctx: &mut ProgramTestContext, ixs: &[Instruction]) {
    use bucket_watch::*;
    let mut keys: Vec<Pubkey> = Vec::new();
    for i in ixs {
        for k in std::iter::once(&i.program_id).chain(i.accounts.iter().map(|a| &a.pubkey)) {
            if !keys.contains(k) {
                keys.push(*k);
            }
        }
    }
    // Pools touched: named, or through their market or vault token account
    let mut pools: Vec<Pubkey> = Vec::new();
    let mut found_positions: Vec<(Pubkey, Pubkey)> = Vec::new();
    let mut found_users: Vec<(Pubkey, Pubkey)> = Vec::new();
    let mut found_orders: Vec<(Pubkey, Pubkey)> = Vec::new();
    for &k in &keys {
        let acct = match ctx.banks_client.get_account(k).await.unwrap() {
            Some(a) if a.owner == perps_core::ID => a,
            _ => {
                let pool = WATCH.with(|w| w.borrow().iter().find(|(_, x)| vault_token_pda(&x.market) == k).map(|(p, _)| *p));
                if let Some(p) = pool {
                    if !pools.contains(&p) {
                        pools.push(p);
                    }
                }
                continue;
            }
        };
        let mut data = acct.data.as_slice();
        if LpPool::try_deserialize(&mut data).is_ok() {
            if !pools.contains(&k) {
                pools.push(k);
            }
        } else if Market::try_deserialize(&mut acct.data.as_slice()).is_ok() {
            let p = lp_pool_pda(&k);
            if ctx.banks_client.get_account(p).await.unwrap().is_some() && !pools.contains(&p) {
                pools.push(p);
            }
        } else if let Ok(q) = Position::try_deserialize(&mut acct.data.as_slice()) {
            found_positions.push((lp_pool_pda(&q.market), k));
        } else if let Ok(u) = UserAccount::try_deserialize(&mut acct.data.as_slice()) {
            found_users.push((u.owner, k));
        } else if let Ok(o) = PendingOrder::try_deserialize(&mut acct.data.as_slice()) {
            found_orders.push((lp_pool_pda(&o.market), k));
        }
    }
    for (pool, position) in found_positions {
        if !pools.contains(&pool) && ctx.banks_client.get_account(pool).await.unwrap().is_some() {
            pools.push(pool);
        }
        WATCH.with(|w| w.borrow_mut().entry(pool).or_default().positions.insert(position));
    }
    for (pool, order) in found_orders {
        WATCH.with(|w| w.borrow_mut().entry(pool).or_default().orders.insert(order));
    }
    for &pool in &pools {
        let market = match surplus(ctx, pool).await {
            Some((_, p, _)) => p.market,
            None => continue,
        };
        WATCH.with(|w| w.borrow_mut().entry(pool).or_default().market = market);
    }
    for (owner, address) in found_users {
        WATCH.with(|w| {
            let mut w = w.borrow_mut();
            for x in w.values_mut() {
                if user_pda(&owner, &x.market) == address {
                    x.users.insert(address);
                }
            }
        });
        // A user account is named with its market, so its pool is in `pools`
    }
    for pool in pools {
        let (s, p, m) = match surplus(ctx, pool).await {
            Some(x) => x,
            None => continue,
        };
        let vt = vault_token_pda(&p.market);
        let direct = ixs.iter().any(|i| i.program_id == spl_token::ID && i.accounts.iter().any(|a| a.pubkey == vt));
        let (prev, users, positions, orders, sums_off) = WATCH.with(|w| {
            let w = w.borrow();
            let x = &w[&pool];
            (x.surplus, x.users.clone(), x.positions.clone(), x.orders.clone(), x.sums_off)
        });
        match prev {
            Some(prev) if !direct => assert_eq!(s, prev, "§11: vault − Σ buckets moved from {} to {} (pool {:?}, market {:?})", prev, s, (p.free_collateral, p.position_collateral, p.cash, p.treasury), m.insurance_fund),
            _ => assert!(s >= 0 || direct, "§11: vault < Σ buckets by {}", -s),
        }
        WATCH.with(|w| {
            let mut w = w.borrow_mut();
            let x = w.get_mut(&pool).unwrap();
            x.surplus = Some(s);
            x.checks += 1;
        });
        if !sums_off {
            if let Err(e) = check_sums(ctx, &p, &m, &users, &positions, &orders).await {
                panic!("§1.2 sums after a transaction: {}", e);
            }
        }
    }
}

#[cfg(not(test))]
pub async fn watch_buckets(_ctx: &mut ProgramTestContext, _ixs: &[Instruction]) {}

/// After a test writes state directly: re-read every watched pool's surplus,
/// and stop checking the §1.2 sums of any pool whose sums no longer hold.
#[cfg(test)]
pub async fn rebaseline_buckets(ctx: &mut ProgramTestContext) {
    use bucket_watch::*;
    let pools: Vec<Pubkey> = WATCH.with(|w| w.borrow().keys().copied().collect());
    for pool in pools {
        let (s, p, m) = match surplus(ctx, pool).await {
            Some(x) => x,
            None => continue,
        };
        let (users, positions, orders) = WATCH.with(|w| {
            let w = w.borrow();
            (w[&pool].users.clone(), w[&pool].positions.clone(), w[&pool].orders.clone())
        });
        let off = check_sums(ctx, &p, &m, &users, &positions, &orders).await.is_err();
        WATCH.with(|w| {
            let mut w = w.borrow_mut();
            let x = w.get_mut(&pool).unwrap();
            x.surplus = Some(s);
            x.sums_off |= off;
        });
    }
}

/// How many transactions `watch_buckets` has checked for `pool`, and whether
/// it still checks the §1.2 sums (false once a test wrote them directly).
#[cfg(test)]
pub fn buckets_watched(pool: &Pubkey) -> (u64, bool) {
    bucket_watch::WATCH.with(|w| w.borrow().get(pool).map(|x| (x.checks, !x.sums_off)).unwrap_or((0, false)))
}

#[cfg(not(test))]
pub async fn rebaseline_buckets(_ctx: &mut ProgramTestContext) {}

/// `send`, returning the `T` events the transaction emitted, logged as
/// "Program data: <base64>". perps-core's events reach this natively too:
/// its `emit_event!` (lib.rs) also logs that line through the forwarded
/// `sol_log` stub natively, which program-test records as "Program log:
/// Program data: …" (stripped below), so perps-core event asserts need no
/// `is_sbf()` gate. Natively there are still no `msg!` lines, no return data
/// and no events from programs that use Anchor's `emit!` directly
/// (mm-registry, orderbook): gate those on `is_sbf()` (docs/lp-pool.md D48).
pub async fn send_events<T: anchor_lang::Event>(ctx: &mut ProgramTestContext, ixs: &[Instruction], signers: &[&Keypair]) -> Result<Vec<T>, BanksClientError> {
    Ok(events_in(&send_logs(ctx, ixs, signers).await?))
}

/// `send`, returning the transaction's log lines (for `events_in`; `msg!`
/// lines only on SBF).
pub async fn send_logs(ctx: &mut ProgramTestContext, ixs: &[Instruction], signers: &[&Keypair]) -> Result<Vec<String>, BanksClientError> {
    let payer = ctx.payer.insecure_clone();
    let mut all: Vec<&Keypair> = vec![&payer];
    all.extend_from_slice(signers);
    let blockhash = ctx.get_new_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &all, blockhash);
    let out = ctx.banks_client.process_transaction_with_metadata(tx).await?;
    out.result.map_err(BanksClientError::TransactionError)?;
    watch_buckets(ctx, ixs).await;
    Ok(out.metadata.map(|m| m.log_messages).unwrap_or_default())
}

/// The `T` events in a transaction's log lines, in order.
pub fn events_in<T: anchor_lang::Event>(logs: &[String]) -> Vec<T> {
    use anchor_lang::__private::base64;
    let mut events = Vec::new();
    for line in logs {
        // "Program data: …" on SBF; "Program log: Program data: …" natively
        // (perps-core's emit_event! through the forwarded sol_log stub)
        let b64 = line.strip_prefix("Program data: ").or_else(|| line.strip_prefix("Program log: Program data: "));
        if let Some(b64) = b64 {
            let data = match base64::decode(b64) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if data.len() >= 8 && &data[..8] == T::DISCRIMINATOR {
                if let Ok(e) = T::try_from_slice(&data[8..]) {
                    events.push(e);
                }
            }
        }
    }
    events
}

/// Native runs only: let the Anchor 1.2 programs reach program-test's syscall
/// stubs (clock, CPI, return data, stack height; test-sdk's native_stubs.rs).
/// Call after the first `ProgramTest::start*`. Natively `msg!` lines and
/// return data stay unavailable, and so do Anchor `emit!` events; perps-core's
/// events reach the log through `emit_event!` (see `send_events`).
#[cfg(test)]
pub fn install_native_stubs() {
    solana_sdk::native_stubs::install();
}
#[cfg(not(test))]
pub fn install_native_stubs() {}

/// Simulate, returning the result and the compute units consumed.
pub async fn simulate(ctx: &mut ProgramTestContext, ixs: &[Instruction], signers: &[&Keypair]) -> (Result<(), TransactionError>, u64) {
    let payer = ctx.payer.insecure_clone();
    let mut all: Vec<&Keypair> = vec![&payer];
    all.extend_from_slice(signers);
    let blockhash = ctx.get_new_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), &all, blockhash);
    let sim = ctx.banks_client.simulate_transaction(tx).await.unwrap();
    let units = sim.simulation_details.map(|d| d.units_consumed).unwrap_or(0);
    (sim.result.expect("simulation ran"), units)
}

/// The reason code of a refused transaction or two-step order: its custom
/// error, or for a `Refusal`, the commit's custom error or the
/// OrderNotFilled reason (`ReasonCode`). So a cap or slippage refusal that
/// moved from the old one-step open or close to the execution (D57) is
/// still compared by its code; the wrappers assert the rest of a miss.
pub fn custom_error<E: ReasonCode>(result: Result<(), E>) -> u32 {
    result.expect_err("transaction should fail").reason_code()
}

/// What `custom_error` reads a code from.
pub trait ReasonCode: std::fmt::Debug {
    fn reason_code(self) -> u32;
}

impl ReasonCode for BanksClientError {
    fn reason_code(self) -> u32 {
        match self.unwrap() {
            TransactionError::InstructionError(_, InstructionError::Custom(c)) => c,
            other => panic!("unexpected error: {:?}", other),
        }
    }
}

/// Why a two-step wrapper's order (`open`, `close`, `lp_deposit`,
/// `lp_withdraw`; docs/lp-pool.md D57) did not fill.
#[derive(Debug)]
pub enum Refusal {
    /// The commit transaction failed: nothing was written.
    Commit(BanksClientError),
    /// The order executed at t* and was not filled: OrderNotFilled's reason
    /// and keeper fee. The wrapper has asserted that nothing else moved
    /// (`assert_miss_moved_only_the_fee`, and for an LP order
    /// `lp_miss_state`). The wrappers execute as the owner, so `fee` is
    /// always 0 here: a test about the keeper fee executes with a keeper
    /// (`execute_order_ix`, `execute_lp_ix`).
    NotFilled { reason: u32, fee: u64 },
}

impl Refusal {
    /// The OrderNotFilled `(reason, keeper fee)`; panics on a commit refusal.
    pub fn not_filled(self) -> (u32, u64) {
        match self {
            Refusal::NotFilled { reason, fee } => (reason, fee),
            Refusal::Commit(e) => panic!("expected a miss at execution, got a commit refusal: {:?}", e),
        }
    }

    /// The commit's error; panics on a miss at execution.
    pub fn commit(self) -> BanksClientError {
        match self {
            Refusal::Commit(e) => e,
            other => panic!("expected a commit refusal, got {:?}", other),
        }
    }
}

impl ReasonCode for Refusal {
    fn reason_code(self) -> u32 {
        match self {
            Refusal::Commit(e) => e.reason_code(),
            Refusal::NotFilled { reason, .. } => reason,
        }
    }
}

/// A wrapper's miss at execution: `(reason, fee)`, panicking on a fill or a
/// commit refusal.
pub fn not_filled<T: std::fmt::Debug>(result: Result<T, Refusal>) -> (u32, u64) {
    result.expect_err("the order should not fill").not_filled()
}

/// A wrapper's refusal at commit, as its custom error code, panicking on a
/// fill or a miss at execution.
pub fn commit_refused<T: std::fmt::Debug>(result: Result<T, Refusal>) -> u32 {
    result.expect_err("the commit should be refused").commit().reason_code()
}

pub fn perps_err(e: PerpsError) -> u32 {
    e.into()
}

pub fn anchor_err(e: anchor_lang::error::ErrorCode) -> u32 {
    e.into()
}

/// A Full Pyth Receiver `PriceUpdateV2` for `OIL_FEED_ID`: `price * 10^expo`
/// with confidence `conf`, published at `timestamp`.
pub fn pyth_account(price: i64, conf: u64, expo: i32, timestamp: i64) -> Account {
    feed_account(PriceUpdateV2View::new(OIL_FEED_ID, price, conf, expo, timestamp).to_bytes(), PYTH_PROGRAM)
}

/// A feed account holding `data`, owned by `owner`.
pub fn feed_account(data: Vec<u8>, owner: Pubkey) -> Account {
    Account { lamports: 1_000_000_000, data, owner, executable: false, rent_epoch: 0 }
}

/// Dollars as a Pyth price with expo -8.
pub fn pyth_dollars(d: f64) -> i64 {
    (d * 1e8).round() as i64
}

/// Dollars in the program's 6-decimal format.
pub fn usd(d: f64) -> u64 {
    (d * 1e6).round() as u64
}

pub struct Base {
    pub ctx: ProgramTestContext,
    /// perps-core upgrade authority and admin
    pub admin: Keypair,
    /// Can pause markets and venues, nothing else
    pub guardian: Keypair,
    pub market: Pubkey,
    pub oracle: Pubkey,
    pub mint: Pubkey,
    pub vault: Pubkey,
    pub vault_token: Pubkey,
    pub lp_pool: Pubkey,
    /// The protocol's seed LP (the admin key): `LP_SEED − LP_DEAD_SHARES` shares
    pub seed_lp: Lp,
}

/// An LP wallet: a token account and an LpPosition (class 0) in the market's pool.
pub struct Lp {
    pub kp: Keypair,
    pub tokens: Pubkey,
    pub position: Pubkey,
}

impl Lp {
    pub fn key(&self) -> Pubkey {
        self.kp.pubkey()
    }

    /// The same wallet as a trader in `market`: its UserAccount, which LP
    /// orders reserve from and pay into (D57 (8)).
    pub fn trader(&self, market: &Pubkey) -> Trader {
        Trader { kp: self.kp.insecure_clone(), tokens: self.tokens, user: user_pda(&self.key(), market) }
    }
}

/// `pt` must already have the program under test added. Leaves the clock at
/// `WEDNESDAY` with a fresh $75 oracle price, and the market's LP pool on
/// `PoolParams::neutral()` seeded with `LP_SEED`.
pub async fn start(pt: ProgramTest) -> Base {
    start_with(pt, PoolParams::neutral()).await
}

/// `start` with other pool params, applied before the seed.
pub async fn start_with(pt: ProgramTest, pool_params: PoolParams) -> Base {
    start_seeded(pt, pool_params, LP_SEED).await
}

/// `start_with` and a seed deposit of `seed` (0 = none: the pool has no LPs
/// and `seed_lp` only has its LpPosition and `LP_SEED` in its wallet).
pub async fn start_seeded(pt: ProgramTest, pool_params: PoolParams, seed: u64) -> Base {
    // Fresh at WEDNESDAY: the seed lp_deposit in the market's transaction reads it
    let feed = FeedSetup {
        commodity: "OIL",
        oracle_program: PYTH_PROGRAM,
        oracle: Pubkey::new_unique(),
        account: pyth_account(pyth_dollars(OIL_PRICE), 0, -8, WEDNESDAY),
        feed_id: OIL_FEED_ID,
        clock: WEDNESDAY,
    };
    let mut base = start_on_feed(pt, pool_params, seed, feed).await;
    set_time(&mut base, WEDNESDAY).await;
    base
}

/// The market's oracle for `start_on_feed`: the config's `oracle_program`,
/// the pinned account and its contents, the feed id and the clock to start at.
pub struct FeedSetup {
    pub commodity: &'static str,
    pub oracle_program: Pubkey,
    pub oracle: Pubkey,
    pub account: Account,
    pub feed_id: [u8; 32],
    /// The clock before the market is created and after `start_on_feed`
    /// returns; the feed must be fresh here for the seed deposit
    pub clock: i64,
}

/// `start_seeded` on `feed` (for instance a real mainnet push-feed account
/// under the real Receiver): the oracle account is left as given (no
/// restamp), the clock at `feed.clock`.
pub async fn start_on_feed(mut pt: ProgramTest, pool_params: PoolParams, seed: u64, feed: FeedSetup) -> Base {
    let admin = Keypair::new();
    let guardian = Keypair::new();
    let oracle = feed.oracle;
    pt.add_program("perps_core", perps_core::ID, solana_program_test::processor!(perps_process));
    pt.add_account(oracle, feed.account.clone());
    let state = UpgradeableLoaderState::ProgramData { slot: 0, upgrade_authority_address: Some(admin.pubkey()) };
    let program_data = program_data_pda(&perps_core::ID);
    pt.add_account(program_data, Account { lamports: 1_000_000_000, data: bincode::serialize(&state).unwrap(), owner: bpf_loader_upgradeable::id(), executable: false, rent_epoch: 0 });
    let mut ctx = pt.start_with_context().await;
    install_native_stubs();
    // Before the market exists, so its funding clock starts here too
    let mut clock: Clock = ctx.banks_client.get_sysvar().await.unwrap();
    clock.unix_timestamp = feed.clock;
    ctx.set_sysvar(&clock);
    let payer = ctx.payer.insecure_clone();
    fund(&mut ctx, &admin.pubkey()).await;
    fund(&mut ctx, &guardian.pubkey()).await;

    let mint = Keypair::new();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    send(&mut ctx, &[
        system_instruction::create_account(&payer.pubkey(), &mint.pubkey(), rent.minimum_balance(spl_token::state::Mint::LEN), spl_token::state::Mint::LEN as u64, &spl_token::ID),
        spl_token::instruction::initialize_mint(&spl_token::ID, &mint.pubkey(), &payer.pubkey(), None, 6).unwrap(),
    ], &[&mint]).await.unwrap();
    let mint = mint.pubkey();

    send(&mut ctx, &[perps_ix(perps_core::accounts::InitializeConfig {
        upgrade_authority: admin.pubkey(), config: config_pda(), program_data, system_program: system_program::ID,
    }, perps_core::instruction::InitializeConfig { params: ProtocolRolesParams { guardian: guardian.pubkey(), oracle_program: feed.oracle_program } })], &[&admin]).await.unwrap();
    let market = pda(&[b"market", mint.as_ref(), feed.commodity.as_bytes()], &perps_core::ID);
    let params = InitializeMarketParams {
        commodity: feed.commodity.into(), max_leverage: 20_000, maintenance_margin_ratio: 500, initial_margin_ratio: 1_000,
        taker_fee: 5, maker_fee: 2, liquidation_fee: 100, max_open_interest: 1_000_000_000_000, funding_interval: 3_600,
        pyth_feed_id: feed.feed_id,
    };
    let (vault, vault_token) = (vault_pda(&market), vault_token_pda(&market));
    let lp_pool = lp_pool_pda(&market);
    // The protocol's seed, funded from a wallet the admin owns
    let seed_tokens = Keypair::new();
    let len = spl_token::state::Account::LEN;
    send(&mut ctx, &[
        system_instruction::create_account(&payer.pubkey(), &seed_tokens.pubkey(), rent.minimum_balance(len), len as u64, &spl_token::ID),
        spl_token::instruction::initialize_account(&spl_token::ID, &seed_tokens.pubkey(), &mint, &admin.pubkey()).unwrap(),
        spl_token::instruction::mint_to(&spl_token::ID, &mint, &seed_tokens.pubkey(), &payer.pubkey(), &[], LP_SEED).unwrap(),
    ], &[&seed_tokens]).await.unwrap();
    let seed_lp = Lp { kp: admin.insecure_clone(), tokens: seed_tokens.pubkey(), position: lp_position_pda(&lp_pool, &admin.pubkey(), 0) };

    // Bootstrap (D11): market, pool, the seed LpPosition and the seed deposit in one transaction
    let mut ixs = vec![perps_ix(perps_core::accounts::InitializeMarket {
        authority: admin.pubkey(), config: config_pda(), market, vault, vault_token_account: vault_token,
        collateral_mint: mint, pyth_price_feed: oracle, system_program: system_program::ID, token_program: spl_token::ID, rent: sysvar::rent::ID,
    }, perps_core::instruction::InitializeMarket { params })];
    ixs.extend(pool_bootstrap_ixs(&admin.pubkey(), market, oracle, &seed_lp, pool_params, seed));
    send(&mut ctx, &ixs, &[&admin]).await.unwrap();
    let mut base = Base { ctx, admin, guardian, market, oracle, mint, vault, vault_token, lp_pool, seed_lp };
    // Test markets charge no keeper fee unless a test sets one
    // (`set_keeper_fee`; D57 (5)), so the order wrappers' reserves are
    // exactly the margin and fee of the fill
    set_keeper_fee(&mut base, 0).await;
    set_clock(&mut base, feed.clock).await;
    base
}

/// Set the market's keeper fee (D57 (5)) directly. update_market_config
/// keeps the fee on 0, so a fee of 0 can only be patched in.
pub async fn set_keeper_fee(base: &mut Base, fee: u64) {
    let m = base.market;
    patch::<Market>(base, m, |m| m.keeper_fee = fee).await;
}

/// `initialize_pool(params)` by `admin`, `init_lp_position(0)` for `seed` and
/// (if `amount > 0`) the seed `lp_deposit`, for appending to the
/// `initialize_market` transaction.
pub fn pool_bootstrap_ixs(admin: &Pubkey, market: Pubkey, oracle: Pubkey, seed: &Lp, params: PoolParams, amount: u64) -> Vec<Instruction> {
    let lp_pool = lp_pool_pda(&market);
    let mut ixs = vec![
        perps_ix(perps_core::accounts::InitializePool {
            admin: *admin, config: config_pda(), market, lp_pool, system_program: system_program::ID,
        }, perps_core::instruction::InitializePool { params, adl_keeper: *admin }),
        perps_ix(perps_core::accounts::InitLpPosition {
            owner: seed.key(), lp_pool, lp_position: seed.position, system_program: system_program::ID,
        }, perps_core::instruction::InitLpPosition { class: 0 }),
    ];
    if amount > 0 {
        ixs.push(lp_deposit_ix_for(market, oracle, seed, amount, 0));
    }
    ixs
}

/// The immediate lp_deposit by `lp` in `market` (vault token and pool
/// derived): the seed deposit (D11) of `pool_bootstrap_ixs` and of
/// `lp_deposit` into a pool with no LPs.
pub fn lp_deposit_ix_for(market: Pubkey, oracle: Pubkey, lp: &Lp, amount: u64, min_shares_out: u64) -> Instruction {
    perps_ix(perps_core::accounts::LpDeposit {
        owner: lp.key(), market, lp_pool: lp_pool_pda(&market), lp_position: lp.position,
        vault_token_account: vault_token_pda(&market), owner_token_account: lp.tokens, pyth_price_feed: oracle,
        token_program: spl_token::ID,
    }, perps_core::instruction::LpDeposit { amount, min_shares_out })
}

pub async fn fund(ctx: &mut ProgramTestContext, who: &Pubkey) {
    let payer = ctx.payer.insecure_clone();
    send(ctx, &[system_instruction::transfer(&payer.pubkey(), who, 10_000_000_000)], &[]).await.unwrap();
}

/// A new keypair holding 10 SOL.
pub async fn funded_keypair(base: &mut Base) -> Keypair {
    let k = Keypair::new();
    fund(&mut base.ctx, &k.pubkey()).await;
    k
}

/// Hand the perps-core admin role from `base.admin` to a new key, returning it.
pub async fn rotate_admin(base: &mut Base) -> Keypair {
    let new_admin = Keypair::new();
    fund(&mut base.ctx, &new_admin.pubkey()).await;
    let old = base.admin.insecure_clone();
    send(&mut base.ctx, &[perps_ix(perps_core::accounts::AdminOnly { admin: old.pubkey(), config: config_pda() },
        perps_core::instruction::ProposeAdmin { new_admin: new_admin.pubkey() })], &[&old]).await.unwrap();
    send(&mut base.ctx, &[perps_ix(perps_core::accounts::AcceptAdmin { new_admin: new_admin.pubkey(), config: config_pda() },
        perps_core::instruction::AcceptAdmin {})], &[&new_admin]).await.unwrap();
    new_admin
}

// --- clock and oracle ---------------------------------------------------------

pub async fn now(base: &mut Base) -> i64 {
    base.ctx.banks_client.get_sysvar::<Clock>().await.unwrap().unix_timestamp
}

/// Warp the clock to `unix_timestamp`, leaving the oracle as it is.
pub async fn set_clock(base: &mut Base, unix_timestamp: i64) {
    let mut clock: Clock = base.ctx.banks_client.get_sysvar().await.unwrap();
    clock.unix_timestamp = unix_timestamp;
    base.ctx.set_sysvar(&clock);
}

/// Warp the clock to `unix_timestamp` and restamp the oracle so its price stays fresh.
pub async fn set_time(base: &mut Base, unix_timestamp: i64) {
    let mut clock: Clock = base.ctx.banks_client.get_sysvar().await.unwrap();
    clock.unix_timestamp = unix_timestamp;
    base.ctx.set_sysvar(&clock);
    let mut acct = base.ctx.banks_client.get_account(base.oracle).await.unwrap().unwrap();
    set_publish_times(&mut acct.data, unix_timestamp);
    base.ctx.set_account(&base.oracle, &AccountSharedData::from(acct));
}

/// Set the oracle to `dollars`, published now.
pub async fn set_price(base: &mut Base, dollars: f64) {
    let t = now(base).await;
    set_price_raw(base, pyth_dollars(dollars), 0, t).await;
}

/// Set the oracle to a raw expo -8 price and confidence, published at `timestamp`.
pub async fn set_price_raw(base: &mut Base, price: i64, conf: u64, timestamp: i64) {
    base.ctx.set_account(&base.oracle, &AccountSharedData::from(pyth_account(price, conf, -8, timestamp)));
}

/// Replace the market feed account's data and owner (negative oracle tests).
pub async fn set_feed(base: &mut Base, data: Vec<u8>, owner: Pubkey) {
    base.ctx.set_account(&base.oracle, &AccountSharedData::from(feed_account(data, owner)));
}

// --- delayed-order price updates (docs/lp-pool.md D57) ------------------------
//
// An order fills at the update with prev_publish_time < t* <= publish_time
// <= t* + window. `pyth_account`, `set_time` and `set_price*` write updates
// with prev_publish_time == publish_time, which never qualify; these give an
// update a window. Under the tests' `PYTH_PROGRAM` (not a Pyth Receiver)
// only the pinned account is trusted, so restamp it with
// `set_pinned_window`; under a Receiver market (`start_on_feed` with
// `PYTH_RECEIVER_PRO` and the push PDA pinned) any account the Receiver owns
// is, so `post_update` one as a keeper would.

/// A Full update for `feed_id` at `price · 10^expo` ± `conf`, published at
/// `publish` with `prev` the previous update's publish time.
pub fn update_view(feed_id: [u8; 32], price: i64, conf: u64, expo: i32, publish: i64, prev: i64) -> PriceUpdateV2View {
    PriceUpdateV2View::new(feed_id, price, conf, expo, publish).with_times(prev, publish)
}

/// Write `view` into a new account owned by `owner`, as a keeper posts the
/// qualifying update into a short-lived account of its own (the Receiver's
/// `post_update`); returns its address.
pub fn post_update(base: &mut Base, view: &PriceUpdateV2View, owner: Pubkey) -> Pubkey {
    let key = Pubkey::new_unique();
    base.ctx.set_account(&key, &AccountSharedData::from(feed_account(view.to_bytes(), owner)));
    key
}

/// The update that qualifies for target time `t_star`: the pinned account's
/// price, confidence, exponent, EMA and write authority, for `feed_id`, with
/// prev_publish_time = t* − 1 and publish_time = t*.
pub async fn qualifying_view(base: &mut Base, feed_id: [u8; 32], t_star: i64) -> PriceUpdateV2View {
    let oracle = base.oracle;
    let pinned = raw(base, oracle).await.expect("pinned feed account");
    let v = parse_price_update_v2(&pinned.data).expect("pinned feed holds a Full update");
    PriceUpdateV2View { feed_id, ..v }.with_times(t_star - 1, t_star)
}

/// Restamp the pinned account's prev_publish_time and publish_time, leaving
/// its price and the clock as they are: `(t* - 1, t*)` makes it the update
/// for target time t*.
pub async fn set_pinned_window(base: &mut Base, prev: i64, publish: i64) {
    let oracle = base.oracle;
    let mut acct = raw(base, oracle).await.expect("pinned feed account");
    set_publish_window(&mut acct.data, prev, publish);
    base.ctx.set_account(&oracle, &AccountSharedData::from(acct));
}

// --- accounts -----------------------------------------------------------------

pub async fn raw(base: &mut Base, address: Pubkey) -> Option<Account> {
    base.ctx.banks_client.get_account(address).await.unwrap()
}

pub async fn exists(base: &mut Base, address: Pubkey) -> bool {
    raw(base, address).await.map(|a| a.lamports > 0).unwrap_or(false)
}

pub async fn lamports(base: &mut Base, address: Pubkey) -> u64 {
    raw(base, address).await.map(|a| a.lamports).unwrap_or(0)
}

pub async fn load<T: AccountDeserialize>(base: &mut Base, address: Pubkey) -> T {
    try_load(base, address).await.expect("account exists")
}

pub async fn try_load<T: AccountDeserialize>(base: &mut Base, address: Pubkey) -> Option<T> {
    let acct = raw(base, address).await?;
    T::try_deserialize(&mut acct.data.as_slice()).ok()
}

/// Rewrite an Anchor account in place (e.g. to fake legacy state or an OI level).
pub async fn patch<T: AccountDeserialize + AccountSerialize>(base: &mut Base, address: Pubkey, f: impl FnOnce(&mut T)) {
    let mut acct = raw(base, address).await.expect("account exists");
    let mut value = T::try_deserialize(&mut acct.data.as_slice()).unwrap();
    f(&mut value);
    let mut data = Vec::with_capacity(acct.data.len());
    value.try_serialize(&mut data).unwrap();
    acct.data[..data.len()].copy_from_slice(&data);
    base.ctx.set_account(&address, &AccountSharedData::from(acct));
    rebaseline_buckets(&mut base.ctx).await;
}

pub async fn market(base: &mut Base) -> Market {
    let m = base.market;
    load(base, m).await
}

pub async fn user(base: &mut Base, owner: &Pubkey) -> UserAccount {
    let u = user_pda(owner, &base.market);
    load(base, u).await
}

pub async fn token_balance(base: &mut Base, account: Pubkey) -> u64 {
    let acct = raw(base, account).await.expect("token account exists");
    spl_token::state::Account::unpack(&acct.data).unwrap().amount
}

pub async fn vault_token_balance(base: &mut Base) -> u64 {
    let v = base.vault_token;
    token_balance(base, v).await
}

// --- LP pool ----------------------------------------------------------------------

pub async fn pool(base: &mut Base) -> LpPool {
    let p = base.lp_pool;
    load(base, p).await
}

pub async fn lp_position(base: &mut Base, lp: &Lp) -> LpPosition {
    load(base, lp.position).await
}

/// A wallet holding `usdc` and an initialised LpPosition, nothing deposited.
pub async fn lp(base: &mut Base, usdc: u64) -> Lp {
    let kp = funded_keypair(base).await;
    let tokens = token_account(base, &kp.pubkey(), usdc).await;
    let position = lp_position_pda(&base.lp_pool, &kp.pubkey(), 0);
    let ix = perps_ix(perps_core::accounts::InitLpPosition {
        owner: kp.pubkey(), lp_pool: base.lp_pool, lp_position: position, system_program: system_program::ID,
    }, perps_core::instruction::InitLpPosition { class: 0 });
    send(&mut base.ctx, &[ix], &[&kp]).await.unwrap();
    Lp { kp, tokens, position }
}

/// Deposit `amount` from `lp`'s wallet into the pool, as an LP does it now
/// (D57 (8)). Into a pool with no LPs this is the immediate seed deposit
/// (D11, `lp_deposit_ix_for`). Otherwise it is an order: one transaction
/// moves `amount` from the wallet into the LP's UserAccount (created if
/// needed), with as much of the keeper fee as its free balance lacks, and
/// commits the deposit, which reserves `amount + keeper_fee`; the LP then
/// executes it at t* with the qualifying update (so no fee is charged), and
/// what the free balance gained goes back to the wallet: the fee's part on
/// a fill, everything on a miss. So the wallet and the free balance move
/// exactly as the one-step lp_deposit moved them.
pub async fn lp_deposit(base: &mut Base, lp: &Lp, amount: u64, min_shares_out: u64) -> Result<(), Refusal> {
    if pool(base).await.lp_shares == 0 {
        let ix = lp_deposit_ix_for(base.market, base.oracle, lp, amount, min_shares_out);
        return send(&mut base.ctx, &[ix], &[&lp.kp]).await.map_err(Refusal::Commit);
    }
    ensure_user(base, &lp.kp).await;
    let t = lp.trader(&base.market);
    let free = user(base, &lp.key()).await.collateral_balance;
    let funded = amount.saturating_add(market(base).await.keeper_fee.saturating_sub(free));
    let nonce = next_nonce(base, &lp.key()).await;
    // What a miss must leave: the state before, plus `funded` in the free
    // balance and the pool's free bucket (deposit_collateral, same transaction)
    let (mut before, written_off) = miss_state(base, &lp.key()).await;
    before[0] += funded as i128;
    before[10] += funded as i128;
    let lp_before = lp_miss_state(base, lp).await;
    let ixs = [deposit_ix(base, &t, funded), commit_deposit_ix(base, &lp.key(), nonce, amount, min_shares_out)];
    send(&mut base.ctx, &ixs, &[&lp.kp]).await.map_err(Refusal::Commit)?;
    let order = order_pda(&lp.key(), &base.market, nonce);
    let outcome = outcome_in(&execute_lp_at_logs(base, &t, order).await);
    match &outcome {
        Outcome::Cancelled(e) => panic!("the deposit was cancelled (cause {})", e.cause),
        Outcome::NotFilled(e) => {
            assert_miss_moved_only_the_fee(base, &lp.key(), &(before, written_off), e.keeper_fee).await;
            assert_eq!(lp_miss_state(base, lp).await, lp_before, "a missed deposit mints no shares: (pool shares, pending withdraw shares, LP shares, pending shares, requested value, unlock_at, claim nonce)");
        }
        Outcome::Filled(_) => {}
    }
    let back = user(base, &lp.key()).await.collateral_balance - free;
    if back > 0 {
        withdraw(base, &t, back).await.unwrap();
    }
    match outcome {
        Outcome::NotFilled(e) => Err(Refusal::NotFilled { reason: e.reason, fee: e.keeper_fee }),
        _ => Ok(()),
    }
}

pub fn lp_request_ix(base: &Base, lp: &Lp, shares: u64) -> Instruction {
    perps_ix(perps_core::accounts::LpRequestWithdrawal {
        owner: lp.key(), market: base.market, lp_pool: base.lp_pool, lp_position: lp.position, pyth_price_feed: base.oracle,
    }, perps_core::instruction::LpRequestWithdrawal { shares })
}

pub async fn lp_request(base: &mut Base, lp: &Lp, shares: u64) -> Result<(), BanksClientError> {
    let ix = lp_request_ix(base, lp, shares);
    send(&mut base.ctx, &[ix], &[&lp.kp]).await
}

pub async fn lp_cancel(base: &mut Base, lp: &Lp) -> Result<(), BanksClientError> {
    let ix = perps_ix(perps_core::accounts::LpCancelWithdrawal {
        owner: lp.key(), lp_pool: base.lp_pool, lp_position: lp.position,
    }, perps_core::instruction::LpCancelWithdrawal {});
    send(&mut base.ctx, &[ix], &[&lp.kp]).await
}

/// The immediate lp_withdraw, which pays the matured request out of the
/// vault to `lp.tokens`: on a settled market only (D57 (8); unsettled
/// claims are orders, `lp_withdraw`).
pub fn lp_withdraw_settled_ix(base: &Base, lp: &Lp) -> Instruction {
    perps_ix(perps_core::accounts::LpWithdraw {
        owner: lp.key(), market: base.market, lp_pool: base.lp_pool, lp_position: lp.position, vault: base.vault,
        vault_token_account: base.vault_token, owner_token_account: lp.tokens, pyth_price_feed: base.oracle,
        token_program: spl_token::ID,
    }, perps_core::instruction::LpWithdraw {})
}

/// Claim `lp`'s matured withdrawal request, as an LP does it now (D57 (8)):
/// on a settled market the immediate lp_withdraw (`lp_withdraw_settled_ix`),
/// paid to `lp.tokens`; otherwise an order, committed and executed by the
/// LP at t* with the qualifying update, whose payout is credited to the
/// LP's UserAccount (created if needed), not its wallet.
pub async fn lp_withdraw(base: &mut Base, lp: &Lp) -> Result<(), Refusal> {
    if market(base).await.is_settled() {
        let ix = lp_withdraw_settled_ix(base, lp);
        return send(&mut base.ctx, &[ix], &[&lp.kp]).await.map_err(Refusal::Commit);
    }
    ensure_user(base, &lp.kp).await;
    let nonce = next_nonce(base, &lp.key()).await;
    let before = miss_state(base, &lp.key()).await;
    let lp_before = lp_miss_state(base, lp).await;
    let ix = commit_claim_ix(base, &lp.key(), nonce);
    send(&mut base.ctx, &[ix], &[&lp.kp]).await.map_err(Refusal::Commit)?;
    let order = order_pda(&lp.key(), &base.market, nonce);
    let t = lp.trader(&base.market);
    match outcome_in(&execute_lp_at_logs(base, &t, order).await) {
        Outcome::Filled(_) => Ok(()),
        Outcome::NotFilled(e) => {
            // The request stays, unclaimed (claim_nonce back to 0), and the
            // pool pays nothing
            assert_miss_moved_only_the_fee(base, &lp.key(), &before, e.keeper_fee).await;
            assert_eq!(lp_miss_state(base, lp).await, lp_before, "a missed claim keeps the request: (pool shares, pending withdraw shares, LP shares, pending shares, requested value, unlock_at, claim nonce)");
            Err(Refusal::NotFilled { reason: e.reason, fee: e.keeper_fee })
        }
        Outcome::Cancelled(e) => panic!("the claim was cancelled (cause {})", e.cause),
    }
}

/// What an LP order's miss leaves as it was, besides `miss_state`: the
/// pool's shares and pending withdrawal shares, and the LpPosition's shares
/// and request with its claim nonce (0 before a commit and after a miss,
/// which clears it).
pub async fn lp_miss_state(base: &mut Base, lp: &Lp) -> Vec<i128> {
    let p = pool(base).await;
    let mut v = vec![p.lp_shares as i128, p.pending_withdraw_shares as i128];
    if let Some(q) = try_load::<LpPosition>(base, lp.position).await {
        v.extend([q.shares as i128, q.pending_shares as i128, q.requested_value as i128, q.unlock_at as i128, q.claim_nonce as i128]);
    }
    v
}

/// `donor` gives `amount` from `tokens` to the pool.
pub async fn donate(base: &mut Base, donor: &Keypair, tokens: Pubkey, amount: u64) -> Result<(), BanksClientError> {
    let ix = perps_ix(perps_core::accounts::DonateToPool {
        donor: donor.pubkey(), market: base.market, lp_pool: base.lp_pool, vault_token_account: base.vault_token,
        donor_token_account: tokens, token_program: spl_token::ID,
    }, perps_core::instruction::DonateToPool { amount });
    send(&mut base.ctx, &[ix], &[donor]).await
}

/// sweep_insurance_excess, cranked by the test payer.
pub async fn sweep(base: &mut Base) -> Result<(), BanksClientError> {
    let signer = base.ctx.payer.pubkey();
    let ix = perps_ix(perps_core::accounts::SweepInsuranceExcess { signer, market: base.market, lp_pool: base.lp_pool },
        perps_core::instruction::SweepInsuranceExcess {});
    send(&mut base.ctx, &[ix], &[]).await
}

/// close_settled_position of `owner`'s `position`, by the test payer.
pub async fn close_settled(base: &mut Base, owner: &Pubkey, position: Pubkey) -> Result<(), BanksClientError> {
    let signer = base.ctx.payer.pubkey();
    let ix = perps_ix(perps_core::accounts::CloseSettledPosition {
        signer, market: base.market, lp_pool: base.lp_pool, position, position_owner: *owner,
        user_account: user_pda(owner, &base.market),
    }, perps_core::instruction::CloseSettledPosition {});
    send(&mut base.ctx, &[ix], &[]).await
}

pub async fn propose_pool_params(base: &mut Base, signer: &Keypair, params: PoolParams) -> Result<(), BanksClientError> {
    let ix = perps_ix(perps_core::accounts::ProposePoolParams {
        admin: signer.pubkey(), config: config_pda(), market: base.market, lp_pool: base.lp_pool,
    }, perps_core::instruction::ProposePoolParams { params });
    send(&mut base.ctx, &[ix], &[signer]).await
}

/// apply_pool_params, by the test payer (permissionless).
pub async fn apply_pool_params(base: &mut Base) -> Result<(), BanksClientError> {
    let ix = perps_ix(perps_core::accounts::ApplyPoolParams { market: base.market, lp_pool: base.lp_pool },
        perps_core::instruction::ApplyPoolParams {});
    send(&mut base.ctx, &[ix], &[]).await
}

fn pool_admin_accounts(base: &Base, signer: &Keypair) -> perps_core::accounts::PoolAdminOnly {
    perps_core::accounts::PoolAdminOnly { admin: signer.pubkey(), config: config_pda(), lp_pool: base.lp_pool }
}

pub async fn cancel_pool_params(base: &mut Base, signer: &Keypair) -> Result<(), BanksClientError> {
    let ix = perps_ix(pool_admin_accounts(base, signer), perps_core::instruction::CancelPoolParams {});
    send(&mut base.ctx, &[ix], &[signer]).await
}

// --- oracle feed rotation (D47) ------------------------------------------------

pub fn propose_oracle_feed_ix(base: &Base, signer: &Pubkey, new_price_feed: Pubkey, feed_id: [u8; 32]) -> Instruction {
    perps_ix(perps_core::accounts::ProposeOracleFeed {
        admin: *signer, config: config_pda(), market: base.market, lp_pool: base.lp_pool, new_price_feed,
    }, perps_core::instruction::ProposeOracleFeed { feed_id })
}

pub async fn propose_oracle_feed(base: &mut Base, signer: &Keypair, new_price_feed: Pubkey, feed_id: [u8; 32]) -> Result<(), BanksClientError> {
    let ix = propose_oracle_feed_ix(base, &signer.pubkey(), new_price_feed, feed_id);
    send(&mut base.ctx, &[ix], &[signer]).await
}

pub fn apply_oracle_feed_ix(base: &Base, new_price_feed: Pubkey) -> Instruction {
    perps_ix(perps_core::accounts::ApplyOracleFeed { market: base.market, config: config_pda(), new_price_feed }, perps_core::instruction::ApplyOracleFeed {})
}

/// Permissionless: sent by the payer alone.
pub async fn apply_oracle_feed(base: &mut Base, new_price_feed: Pubkey) -> Result<(), BanksClientError> {
    let ix = apply_oracle_feed_ix(base, new_price_feed);
    send(&mut base.ctx, &[ix], &[]).await
}

pub fn cancel_oracle_feed_ix(base: &Base, signer: &Pubkey) -> Instruction {
    perps_ix(perps_core::accounts::CancelOracleFeed { admin: *signer, config: config_pda(), market: base.market }, perps_core::instruction::CancelOracleFeed {})
}

pub async fn cancel_oracle_feed(base: &mut Base, signer: &Keypair) -> Result<(), BanksClientError> {
    let ix = cancel_oracle_feed_ix(base, &signer.pubkey());
    send(&mut base.ctx, &[ix], &[signer]).await
}

pub async fn set_max_pool_cash(base: &mut Base, signer: &Keypair, cap: u64) -> Result<(), BanksClientError> {
    let ix = perps_ix(pool_admin_accounts(base, signer), perps_core::instruction::SetMaxPoolCash { cap });
    send(&mut base.ctx, &[ix], &[signer]).await
}

pub async fn set_adl_keeper(base: &mut Base, signer: &Keypair, key: Pubkey) -> Result<(), BanksClientError> {
    let ix = perps_ix(pool_admin_accounts(base, signer), perps_core::instruction::SetAdlKeeper { key });
    send(&mut base.ctx, &[ix], &[signer]).await
}

/// Propose `params` as the admin and warp past the timelock, then apply.
/// Leaves the clock at the effective time (restamping the oracle).
pub async fn set_pool_params(base: &mut Base, params: PoolParams) {
    let admin = base.admin.insecure_clone();
    propose_pool_params(base, &admin, params).await.unwrap();
    let at = pool(base).await.pending_params_at;
    if at != 0 {
        set_time(base, at).await;
        apply_pool_params(base).await.unwrap();
    }
}

pub async fn withdraw_treasury(base: &mut Base, signer: &Keypair, destination: Pubkey, amount: u64) -> Result<(), BanksClientError> {
    let ix = perps_ix(perps_core::accounts::WithdrawTreasury {
        admin: signer.pubkey(), config: config_pda(), market: base.market, lp_pool: base.lp_pool, vault: base.vault,
        vault_token_account: base.vault_token, destination, token_program: spl_token::ID,
    }, perps_core::instruction::WithdrawTreasury { amount });
    send(&mut base.ctx, &[ix], &[signer]).await
}

// --- traders --------------------------------------------------------------------

/// A wallet with 10 SOL, a USDC token account and a perps-core UserAccount.
pub struct Trader {
    pub kp: Keypair,
    pub tokens: Pubkey,
    pub user: Pubkey,
}

impl Trader {
    pub fn key(&self) -> Pubkey {
        self.kp.pubkey()
    }
}

/// A token account for `owner` holding `amount` newly minted USDC.
pub async fn token_account(base: &mut Base, owner: &Pubkey, amount: u64) -> Pubkey {
    let payer = base.ctx.payer.insecure_clone();
    let account = Keypair::new();
    let rent = base.ctx.banks_client.get_rent().await.unwrap();
    let len = spl_token::state::Account::LEN;
    let mut ixs = vec![
        system_instruction::create_account(&payer.pubkey(), &account.pubkey(), rent.minimum_balance(len), len as u64, &spl_token::ID),
        spl_token::instruction::initialize_account(&spl_token::ID, &account.pubkey(), &base.mint, owner).unwrap(),
    ];
    if amount > 0 {
        ixs.push(spl_token::instruction::mint_to(&spl_token::ID, &base.mint, &account.pubkey(), &payer.pubkey(), &[], amount).unwrap());
    }
    send(&mut base.ctx, &ixs, &[&account]).await.unwrap();
    account.pubkey()
}

pub async fn mint_to(base: &mut Base, tokens: Pubkey, amount: u64) {
    let payer = base.ctx.payer.insecure_clone();
    let ix = spl_token::instruction::mint_to(&spl_token::ID, &base.mint, &tokens, &payer.pubkey(), &[], amount).unwrap();
    send(&mut base.ctx, &[ix], &[]).await.unwrap();
}

/// A trader with `usdc` deposited in the market (and nothing left in the wallet).
pub async fn trader(base: &mut Base, usdc: u64) -> Trader {
    let kp = funded_keypair(base).await;
    let tokens = token_account(base, &kp.pubkey(), usdc).await;
    let user = user_pda(&kp.pubkey(), &base.market);
    send(&mut base.ctx, &[perps_ix(perps_core::accounts::InitializeUser {
        owner: kp.pubkey(), market: base.market, user_account: user, system_program: system_program::ID,
    }, perps_core::instruction::InitializeUser {})], &[&kp]).await.unwrap();
    let t = Trader { kp, tokens, user };
    if usdc > 0 {
        deposit(base, &t, usdc).await.unwrap();
    }
    t
}

pub fn deposit_ix(base: &Base, t: &Trader, amount: u64) -> Instruction {
    let accounts = perps_core::accounts::DepositCollateral {
        owner: t.key(), user_account: t.user, market: base.market, vault: base.vault,
        vault_token_account: base.vault_token, user_token_account: t.tokens, token_program: spl_token::ID,
        lp_pool: base.lp_pool,
    };
    perps_ix(accounts, perps_core::instruction::DepositCollateral { amount })
}

pub async fn deposit(base: &mut Base, t: &Trader, amount: u64) -> Result<(), BanksClientError> {
    let ix = deposit_ix(base, t, amount);
    send(&mut base.ctx, &[ix], &[&t.kp]).await
}

pub async fn withdraw(base: &mut Base, t: &Trader, amount: u64) -> Result<(), BanksClientError> {
    let accounts = perps_core::accounts::WithdrawCollateral {
        owner: t.key(), user_account: t.user, market: base.market, vault: base.vault,
        vault_token_account: base.vault_token, user_token_account: t.tokens, token_program: spl_token::ID,
        lp_pool: base.lp_pool,
    };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::WithdrawCollateral { amount })], &[&t.kp]).await
}

pub fn init_user_ix(base: &Base, owner: &Pubkey) -> Instruction {
    let accounts = perps_core::accounts::InitializeUser {
        owner: *owner, market: base.market, user_account: user_pda(owner, &base.market), system_program: system_program::ID,
    };
    perps_ix(accounts, perps_core::instruction::InitializeUser {})
}

/// Create `kp`'s UserAccount in the market if it has none.
pub async fn ensure_user(base: &mut Base, kp: &Keypair) {
    if !exists(base, user_pda(&kp.pubkey(), &base.market)).await {
        let ix = init_user_ix(base, &kp.pubkey());
        send(&mut base.ctx, &[ix], &[kp]).await.unwrap();
    }
}

// --- market admin ------------------------------------------------------------------

pub async fn pause(base: &mut Base, signer: &Keypair) -> Result<(), BanksClientError> {
    let accounts = perps_core::accounts::PauseMarket { signer: signer.pubkey(), config: config_pda(), market: base.market };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::PauseMarket {})], &[signer]).await
}

/// update_market_config as the admin.
pub async fn configure(base: &mut Base, params: MarketConfigParams) -> Result<(), BanksClientError> {
    let admin = base.admin.insecure_clone();
    let accounts = perps_core::accounts::UpdateMarketConfig { authority: admin.pubkey(), config: config_pda(), market: base.market };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::UpdateMarketConfig { params })], &[&admin]).await
}

/// CME Globex hours with 20% / 10% weekend margins from two hours before the weekly close.
pub fn cme_config() -> MarketConfigParams {
    MarketConfigParams {
        is_paused: false,
        session_schedule: perps_core::session::SCHEDULE_CME_GLOBEX,
        pre_close_window_secs: 7_200,
        weekend_initial_margin_ratio: 2_000,
        weekend_maintenance_margin_ratio: 1_000,
        max_confidence_bps: 100,
        min_oracle_price: 0,
        max_open_interest: 0,
        // 0 keeps the delayed-order params (docs/lp-pool.md D57)
        min_delay_secs: 0,
        publish_window_secs: 0,
        keeper_fee: 0,
        liq_max_age_secs: 0,
        conf_adverse_fill: false,
    }
}

pub async fn settle(base: &mut Base, settlement_price: u64) -> Result<(), BanksClientError> {
    let admin = base.admin.insecure_clone();
    let accounts = perps_core::accounts::SettleMarket { authority: admin.pubkey(), config: config_pda(), market: base.market };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::SettleMarket { settlement_price })], &[&admin]).await
}

/// update_funding, cranked by the test payer.
pub async fn update_funding(base: &mut Base) -> Result<(), BanksClientError> {
    let keeper = base.ctx.payer.pubkey();
    let accounts = perps_core::accounts::UpdateFunding { keeper, market: base.market, pyth_price_feed: base.oracle };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::UpdateFunding {})], &[]).await
}

// --- positions: two-step orders (docs/lp-pool.md D57) ---------------------------------
//
// Opens and closes are orders: `open` and `close` commit, move the clock to
// the order's target time t*, put the qualifying update in place
// (`qualifying_update`: the pinned account restamped to (t* − 1, t*) at its
// price, as the pusher would publish it, on markets whose oracle program is
// not a Pyth Receiver; an update posted into a Receiver-owned account on
// Receiver markets), and execute as the owner, so no keeper fee is charged.
// They leave the clock at t* with the pinned account published then.
//
// A commit refusal is `Refusal::Commit`; a miss at execution is
// `Refusal::NotFilled`, after the wrapper has asserted that the miss moved
// nothing but the keeper fee: the free and reserved balances, the house
// notional and its reservation, the open interest and the order
// reservations, and the pool's buckets are as they were before the commit,
// and an open's Position is gone, a close's still open. `custom_error`
// compares either by its code.

/// What a miss must leave as it was before the commit: the owner's
/// (free + fee, reserved, house, pending house), the market's (OI, pending
/// OI, pending buys and sells) and the pool's (free, position collateral,
/// treasury, open positions, and its cash and the insurance fund unless the
/// commit or the execution wrote off due bad debt, `write_off_due`).
async fn miss_state(base: &mut Base, owner: &Pubkey) -> (Vec<i128>, u64) {
    let (u, m, p) = (user_pda(owner, &base.market), base.market, base.lp_pool);
    let (u, m, p) = match (try_load::<UserAccount>(base, u).await, try_load::<Market>(base, m).await, try_load::<LpPool>(base, p).await) {
        (Some(u), Some(m), Some(p)) => (u, m, p),
        // An account is missing: the commit will be refused
        _ => return (Vec::new(), 0),
    };
    let v = [
        u.collateral_balance, u.reserved_collateral, u.house_entry_notional, u.pending_house_notional,
        m.long_open_interest, m.short_open_interest, m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size,
        p.free_collateral, p.position_collateral, p.treasury, p.open_positions, p.cash, m.insurance_fund,
    ]
    .iter()
    .map(|&x| x as i128)
    .collect();
    (v, p.bad_debt_written_off_cum)
}

/// Assert a miss changed nothing in `miss_state` but the fee out of the
/// owner's free balance (a keeper fee stays in the free bucket, credited
/// to the executor).
async fn assert_miss_moved_only_the_fee(base: &mut Base, owner: &Pubkey, before: &(Vec<i128>, u64), fee: u64) {
    let (mut want, written_off) = before.clone();
    want[0] -= fee as i128;
    let (mut after, written_off_after) = miss_state(base, owner).await;
    if written_off_after != written_off {
        // A write-off moved cash and insurance; the rest still holds
        want.truncate(14);
        after.truncate(14);
    }
    assert_eq!(after, want, "a miss moves nothing but the keeper fee: (free, reserved, house, pending house, OI long/short, pending OI long/short, buys, sells, pool free, position collateral, treasury, open positions, cash, insurance)");
}

/// The default bounds of an open of `size` at `leverage` (3 dp), as a
/// trader would set them: the house's execution price now (the skew price
/// at the pinned price), the acceptable price 1% past it (a long's above, a
/// short's below) unless `acceptable_price` is given, kept inside the
/// commit's ORDER_BAND_BPS band around the pinned price, and `max_collateral`
/// the margin of the fill at the worse end of the execution price ± 1% (or
/// at a short's given bound, if higher), at the higher initial margin of
/// t* and the deadline, as execute_order sizes it (`venue_margin`). With
/// that bound the order's notional bound is at least the size's notional
/// at the execution price, so it also passes the commit's notional floor.
/// Returns `(acceptable_price, max_collateral)`.
pub async fn open_bounds(base: &mut Base, side: u8, size: u64, leverage: u32, acceptable_price: u64) -> (u64, u64) {
    let m = market(base).await;
    let p = pool(base).await;
    let pinned = raw(base, base.oracle).await.and_then(|x| parse_price_update_v2(&x.data).ok());
    let t_c = now(base).await;
    order_bounds(&m, &p, pinned.as_ref(), t_c, side, size, leverage, acceptable_price)
}

/// `open_bounds` on loaded state: the market, its pool, the pinned update
/// (None when the pinned account holds none: a commit then refuses on the
/// feed before any bound matters) and the clock `t_c`.
#[allow(clippy::too_many_arguments)]
pub fn order_bounds(m: &Market, p: &LpPool, pinned: Option<&PriceUpdateV2View>, t_c: i64, side: u8, size: u64, leverage: u32, acceptable_price: u64) -> (u64, u64) {
    let mark = pinned
        .and_then(|v| perps_core::price::normalize_pyth_price(v.price, v.exponent))
        .filter(|&x| x > 0)
        .unwrap_or(usd(OIL_PRICE));
    let long = side == 0;
    let skew = m.long_open_interest as i128 - m.short_open_interest as i128;
    let delta = if long { size as i128 } else { -(size as i128) };
    let exec = perps_core::pool_math::skew_price_raw(mark, skew, delta, p.params.skew_scale, p.params.max_impact_bps)
        .and_then(|e| u64::try_from(e).ok())
        .filter(|&e| e > 0)
        .unwrap_or(mark);
    let up = |x: u64| ((x as u128 * 101).div_ceil(100)) as u64;
    let down = |x: u64| (x as u128 * 99 / 100) as u64;
    let band = perps_core::instructions::commit_order::ORDER_BAND_BPS as u128;
    let a = if acceptable_price != 0 {
        acceptable_price
    } else if long {
        up(exec).max((mark as u128 * (10_000 - band)).div_ceil(10_000) as u64)
    } else {
        down(exec).min((mark as u128 * (10_000 + band) / 10_000) as u64).max(1)
    };
    let (lo, hi) = (down(exec), if long { up(exec) } else { up(exec).max(a) });
    // t* and the deadline as the commit will set them
    let p_c = pinned.map(|v| v.publish_time).unwrap_or(t_c);
    let t_star = t_c.max(p_c) + m.min_delay();
    let deadline = m.order_exec_deadline(t_star).unwrap_or(t_star);
    let side_ = if long { Side::Long } else { Side::Short };
    let mut max_collateral = 0u64;
    for price in [lo, hi] {
        for t in [t_star, deadline] {
            let x = perps_core::state::venue_margin(m, side_, size, price, mark, leverage, t);
            max_collateral = max_collateral.max(x.unwrap_or(0));
        }
    }
    if max_collateral == 0 {
        // A leverage the margin refuses: the commit refuses it before this matters
        max_collateral = (size as u128 * hi as u128 / 1_000_000 * 1_000 / leverage.max(1) as u128).max(1) as u64;
    }
    (a, max_collateral)
}

/// Open through an order with the given bounds (docs/lp-pool.md D57):
/// commit, execute at t* as the owner (see the section comment). Returns
/// the order's Position, `[b"oposition", owner, market, nonce]`.
pub async fn open_order(base: &mut Base, t: &Trader, side: u8, size: u64, leverage: u32, acceptable_price: u64, max_collateral: u64) -> Result<Pubkey, Refusal> {
    let before = miss_state(base, &t.key()).await;
    let (ix, order) = commit_ix(base, &t.key(), side, size, leverage, acceptable_price, max_collateral).await;
    send(&mut base.ctx, &[ix], &[&t.kp]).await.map_err(Refusal::Commit)?;
    let position = load_order(base, order).await.position;
    match outcome_in(&execute_at_logs(base, t, order).await) {
        Outcome::Filled(_) => Ok(position),
        Outcome::NotFilled(e) => {
            assert_miss_moved_only_the_fee(base, &t.key(), &before, e.keeper_fee).await;
            assert!(!exists(base, position).await, "a missed open's Position is closed");
            Err(Refusal::NotFilled { reason: e.reason, fee: e.keeper_fee })
        }
        Outcome::Cancelled(e) => panic!("the open was cancelled (cause {})", e.cause),
    }
}

/// `open_order` with `size` (6 dp) at `leverage` (3 dp) and the default
/// bounds (`open_bounds`); `acceptable_price` 0 takes the default price bound.
pub async fn open_with(base: &mut Base, t: &Trader, side: u8, size: u64, leverage: u32, acceptable_price: u64) -> Result<Pubkey, Refusal> {
    let (a, max_collateral) = open_bounds(base, side, size, leverage, acceptable_price).await;
    open_order(base, t, side, size, leverage, a, max_collateral).await
}

/// Open `contracts` whole contracts at `leverage_x` through an order with
/// the default bounds; returns the Position.
pub async fn open(base: &mut Base, t: &Trader, side: u8, contracts: u64, leverage_x: u32) -> Result<Pubkey, Refusal> {
    open_with(base, t, side, contracts * CONTRACT, leverage_x * 1_000, 0).await
}

/// Close `position` through an order with the acceptable price `a` (0 =
/// none): commit_close (with the referral code the owner's UserReferral
/// names), execute at t* as the owner. The payout is credited to the
/// owner's free balance (`collateral_balance`), not its wallet. On a
/// settled market a position closes at the settlement price through
/// close_settled_position, here signed by the payer (permissionless), and
/// is paid the same way.
pub async fn close_with(base: &mut Base, t: &Trader, position: Pubkey, a: u64) -> Result<(), Refusal> {
    if market(base).await.is_settled() {
        return close_settled(base, &t.key(), position).await.map_err(Refusal::Commit);
    }
    let before = miss_state(base, &t.key()).await;
    let held = try_load::<Position>(base, position).await.map(|q| (q.status as u8, q.size, q.collateral, q.entry_price));
    let order = commit_close(base, t, position, a).await.map_err(Refusal::Commit)?;
    match outcome_in(&execute_at_logs(base, t, order).await) {
        Outcome::Filled(_) => Ok(()),
        Outcome::NotFilled(e) => {
            assert_miss_moved_only_the_fee(base, &t.key(), &before, e.keeper_fee).await;
            let q: Position = load(base, position).await;
            assert_eq!(Some((q.status as u8, q.size, q.collateral, q.entry_price)), held, "a missed close leaves the position as it was");
            assert_eq!(q.close_order_nonce, 0, "and no longer close-pending");
            Err(Refusal::NotFilled { reason: e.reason, fee: e.keeper_fee })
        }
        Outcome::Cancelled(e) => panic!("the close was cancelled (cause {})", e.cause),
    }
}

/// Close `position` through an order with no price bound; the payout goes
/// to `t`'s free balance.
pub async fn close(base: &mut Base, t: &Trader, position: Pubkey) -> Result<(), Refusal> {
    close_with(base, t, position, 0).await
}

pub fn liquidate_ix(base: &Base, keeper: &Trader, owner: &Pubkey, position: Pubkey) -> Instruction {
    let accounts = perps_core::accounts::Liquidate {
        liquidator: keeper.key(), position_owner: *owner, user_account: user_pda(owner, &base.market), market: base.market,
        position, vault: base.vault, vault_token_account: base.vault_token, liquidator_token_account: keeper.tokens,
        pyth_price_feed: base.oracle, token_program: spl_token::ID, lp_pool: base.lp_pool,
    };
    perps_ix(accounts, perps_core::instruction::Liquidate {})
}

/// `keeper` liquidates `owner`'s `position`; the reward goes to `keeper.tokens`.
pub async fn liquidate(base: &mut Base, keeper: &Trader, owner: &Pubkey, position: Pubkey) -> Result<(), BanksClientError> {
    let ix = liquidate_ix(base, keeper, owner, position);
    send(&mut base.ctx, &[ix], &[&keeper.kp]).await
}

pub async fn add_margin(base: &mut Base, t: &Trader, position: Pubkey, amount: u64) -> Result<(), BanksClientError> {
    let accounts = perps_core::accounts::AddMargin {
        owner: t.key(), user_account: t.user, market: base.market, position, lp_pool: base.lp_pool,
    };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::AddMargin { amount })], &[&t.kp]).await
}

pub fn settle_pnl_ix(base: &Base, signer: &Pubkey, position: Pubkey) -> Instruction {
    perps_ix(perps_core::accounts::SettlePositionPnl {
        signer: *signer, market: base.market, lp_pool: base.lp_pool, position, pyth_price_feed: base.oracle,
    }, perps_core::instruction::SettlePositionPnl {})
}

/// settle_position_pnl of `position`, cranked by the test payer.
pub async fn settle_pnl(base: &mut Base, position: Pubkey) -> Result<(), BanksClientError> {
    let signer = base.ctx.payer.pubkey();
    let ix = settle_pnl_ix(base, &signer, position);
    send(&mut base.ctx, &[ix], &[]).await
}

pub fn adl_ix(base: &Base, signer: &Pubkey, owner: &Pubkey, position: Pubkey, mode: u8, size: u64) -> Instruction {
    perps_ix(perps_core::accounts::AdlPosition {
        signer: *signer, config: config_pda(), market: base.market, lp_pool: base.lp_pool, position,
        position_owner: *owner, user_account: user_pda(owner, &base.market), pyth_price_feed: base.oracle,
    }, perps_core::instruction::Adl { mode, size })
}

/// adl of `owner`'s `position` signed by `signer` (`None`: the test payer).
pub async fn adl(base: &mut Base, signer: Option<&Keypair>, owner: &Pubkey, position: Pubkey, mode: u8, size: u64) -> Result<(), BanksClientError> {
    let key = signer.map(|k| k.pubkey()).unwrap_or(base.ctx.payer.pubkey());
    let ix = adl_ix(base, &key, owner, position, mode, size);
    match signer {
        Some(k) => send(&mut base.ctx, &[ix], &[k]).await,
        None => send(&mut base.ctx, &[ix], &[]).await,
    }
}

pub fn write_off_ix(base: &Base, signer: &Pubkey) -> Instruction {
    perps_ix(perps_core::accounts::WriteOffBadDebt { signer: *signer, market: base.market, lp_pool: base.lp_pool },
        perps_core::instruction::WriteOffBadDebt {})
}

/// write_off_bad_debt, cranked by the test payer.
pub async fn write_off(base: &mut Base) -> Result<(), BanksClientError> {
    let signer = base.ctx.payer.pubkey();
    let ix = write_off_ix(base, &signer);
    send(&mut base.ctx, &[ix], &[]).await
}

/// The pool's valuation at `mark` now (docs/lp-pool.md §2.2).
pub async fn pool_view_at(base: &mut Base, mark: u64) -> perps_core::state::PoolView {
    let m = market(base).await;
    let p = pool(base).await;
    let t = now(base).await;
    perps_core::state::pool_view(&p, &m, mark, t, p.params.redeem_loss_haircut_bps).unwrap()
}

/// The bucket identity, exactly (§11): vault tokens == free collateral +
/// position collateral + insurance + LP cash + treasury. Holds whenever no
/// test has sent tokens straight to the vault.
pub async fn assert_buckets(base: &mut Base) {
    let m = market(base).await;
    let p = pool(base).await;
    let vault = vault_token_balance(base).await as u128;
    assert_eq!(vault, perps_core::state::bucket_total(&p, &m), "vault != Σ buckets: {:?}", (p.free_collateral, p.position_collateral, m.insurance_fund, p.cash, p.treasury));
}

/// §17.2: the bucket identity (exact); the listed owners' free balances are
/// inside `free_collateral`; and when `positions` lists every open position,
/// the aggregates equal the sums over them exactly and the pool's U is
/// within slack of what closing them all at `mark` would realize.
pub async fn assert_conservation(base: &mut Base, mark: u64, owners: &[Pubkey], positions: &[Pubkey]) {
    assert_buckets(base).await;
    let m = market(base).await;
    let p = pool(base).await;
    let mut free = 0u128;
    for owner in owners {
        free += user(base, owner).await.collateral_balance as u128;
    }
    assert!(free <= p.free_collateral as u128, "owners' free {} > pool free {}", free, p.free_collateral);
    let (mut open, mut le, mut se, mut lf, mut sf, mut pc, mut u_eng) = (0u64, 0u128, 0u128, 0i128, 0i128, 0u128, 0i128);
    for &address in positions {
        let q: Position = load(base, address).await;
        if q.status == PositionStatus::Open {
            open += 1;
            pc += q.collateral as u128;
            u_eng += q.unrealized_pnl(mark) as i128 + q.accrued_funding(m.cumulative_funding) as i128;
            let (e, f) = (q.size as u128 * q.entry_price as u128, q.size as i128 * q.last_funding_payment as i128);
            match q.side {
                perps_core::state::Side::Long => { le += e; lf += f; }
                perps_core::state::Side::Short => { se += e; sf += f; }
            }
        }
    }
    if open == p.open_positions {
        assert_eq!((p.long_entry_sum, p.short_entry_sum, p.long_funding_sum, p.short_funding_sum), (le, se, lf, sf), "aggregates");
        assert_eq!(p.position_collateral as u128, pc, "position_collateral");
        let v = pool_view_at(base, mark).await;
        let slack = 2 * open as i128 + 1;
        assert!((v.u - u_eng).abs() <= slack, "U {} vs engine {}", v.u, u_eng);
    }
}

// --- delayed orders (docs/lp-pool.md D57) ---------------------------------------------

/// `[b"order", owner, market, nonce]`.
pub fn order_pda(owner: &Pubkey, market: &Pubkey, nonce: u64) -> Pubkey {
    pda(&[PendingOrder::SEED, owner.as_ref(), market.as_ref(), &nonce.to_le_bytes()], &perps_core::ID)
}

/// An open order's Position, `[b"oposition", owner, market, nonce]` (D57 (12)).
pub fn order_position_pda(owner: &Pubkey, market: &Pubkey, nonce: u64) -> Pubkey {
    pda(&[PendingOrder::POSITION_SEED, owner.as_ref(), market.as_ref(), &nonce.to_le_bytes()], &perps_core::ID)
}

/// The nonce `owner`'s next commit in the market takes: `order_nonce + 1`.
pub async fn next_nonce(base: &mut Base, owner: &Pubkey) -> u64 {
    user(base, owner).await.order_nonce + 1
}

pub async fn load_order(base: &mut Base, order: Pubkey) -> PendingOrder {
    load(base, order).await
}

/// An open's commit params (side 0 = long; size and prices 6 dp; leverage 3 dp).
pub fn open_params(nonce: u64, side: u8, size: u64, leverage: u32, acceptable_price: u64, max_collateral: u64) -> CommitOrderParams {
    CommitOrderParams { nonce, side, size, leverage, acceptable_price, max_collateral }
}

pub fn commit_order_ix(base: &Base, owner: &Pubkey, params: CommitOrderParams) -> Instruction {
    perps_ix(perps_core::accounts::CommitOrder {
        owner: *owner, user_account: user_pda(owner, &base.market), market: base.market, lp_pool: base.lp_pool,
        pyth_price_feed: base.oracle, order: order_pda(owner, &base.market, params.nonce),
        position: order_position_pda(owner, &base.market, params.nonce), system_program: system_program::ID,
    }, perps_core::instruction::CommitOrder { params })
}

/// commit_order for an open at `owner`'s next nonce, and the order's address.
pub async fn commit_ix(base: &mut Base, owner: &Pubkey, side: u8, size: u64, leverage: u32, acceptable_price: u64, max_collateral: u64) -> (Instruction, Pubkey) {
    let nonce = next_nonce(base, owner).await;
    let ix = commit_order_ix(base, owner, open_params(nonce, side, size, leverage, acceptable_price, max_collateral));
    (ix, order_pda(owner, &base.market, nonce))
}

/// Commit an open for `t`; returns the order.
pub async fn commit_open(base: &mut Base, t: &Trader, side: u8, size: u64, leverage: u32, acceptable_price: u64, max_collateral: u64) -> Result<Pubkey, BanksClientError> {
    let (ix, order) = commit_ix(base, &t.key(), side, size, leverage, acceptable_price, max_collateral).await;
    send(&mut base.ctx, &[ix], &[&t.kp]).await?;
    Ok(order)
}

/// execute_order of `o` (at `order`) by `executor`, reading `price_update`.
/// `keeper_fee`: pass the executor's UserAccount for the fee (else the
/// program id stands in for the optional account). A close with a referral
/// gets the referrer's UserAccount in `referrer_user` (D57 (9)); every other
/// order the program id there.
pub fn execute_order_ix(base: &Base, executor: &Pubkey, order: Pubkey, o: &PendingOrder, price_update: Pubkey, keeper_fee: bool) -> Instruction {
    perps_ix(perps_core::accounts::ExecuteOrder {
        executor: *executor, owner: o.owner, user_account: user_pda(&o.owner, &base.market), market: base.market,
        lp_pool: base.lp_pool, position: o.position, order, price_update,
        keeper_fee_account: keeper_fee.then(|| user_pda(executor, &base.market)),
        referrer_user: (o.referrer != Pubkey::default()).then(|| user_pda(&o.referrer, &base.market)),
    }, perps_core::instruction::ExecuteOrder {})
}

pub fn cancel_expired_ix(base: &Base, signer: &Pubkey, order: Pubkey, o: &PendingOrder) -> Instruction {
    perps_ix(perps_core::accounts::CancelExpired {
        signer: *signer, owner: o.owner, user_account: user_pda(&o.owner, &base.market), market: base.market,
        position: o.position, order,
    }, perps_core::instruction::CancelExpired {})
}

/// How an order ended, from the event of the transaction that ended it.
pub enum Outcome {
    Filled(OrderExecuted),
    NotFilled(OrderNotFilled),
    Cancelled(OrderCancelled),
}

impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Outcome::Filled(_) => "filled",
            Outcome::NotFilled(_) => "not filled",
            Outcome::Cancelled(_) => "cancelled",
        }
    }

    pub fn filled(self) -> OrderExecuted {
        match self {
            Outcome::Filled(e) => e,
            other => panic!("expected a fill, got {}", other.name()),
        }
    }

    pub fn not_filled(self) -> OrderNotFilled {
        match self {
            Outcome::NotFilled(e) => e,
            other => panic!("expected a miss, got {}", other.name()),
        }
    }

    pub fn cancelled(self) -> OrderCancelled {
        match self {
            Outcome::Cancelled(e) => e,
            other => panic!("expected a cancellation, got {}", other.name()),
        }
    }
}

/// The single order outcome in a transaction's logs.
pub fn outcome_in(logs: &[String]) -> Outcome {
    let (mut f, mut n, mut c) = (events_in::<OrderExecuted>(logs), events_in::<OrderNotFilled>(logs), events_in::<OrderCancelled>(logs));
    assert_eq!(f.len() + n.len() + c.len(), 1, "one order outcome per transaction");
    if let Some(e) = f.pop() {
        Outcome::Filled(e)
    } else if let Some(e) = n.pop() {
        Outcome::NotFilled(e)
    } else {
        Outcome::Cancelled(c.pop().unwrap())
    }
}

/// Make an account hold `o`'s qualifying update (prev = t* − 1, publish =
/// t*, the pinned account's price) and return it: on a Pyth Receiver market
/// a new account the Receiver owns, as a keeper posts it; otherwise only
/// the pinned account is trusted, so it is restamped.
pub async fn qualifying_update(base: &mut Base, o: &PendingOrder) -> Pubkey {
    if perps_core::pyth_push::is_pyth_receiver(&o.oracle_program) {
        let view = qualifying_view(base, o.feed_id, o.target_time).await;
        post_update(base, &view, o.oracle_program)
    } else {
        set_pinned_window(base, o.target_time - 1, o.target_time).await;
        base.oracle
    }
}

/// Execute `order` as `keeper` at its target time: the clock to t*, the
/// qualifying update (`qualifying_update`), the keeper's UserAccount for the
/// fee unless the keeper is the owner. Returns the outcome.
pub async fn execute_at(base: &mut Base, keeper: &Trader, order: Pubkey) -> Outcome {
    outcome_in(&execute_at_logs(base, keeper, order).await)
}

/// `execute_at`, returning the transaction's log lines.
pub async fn execute_at_logs(base: &mut Base, keeper: &Trader, order: Pubkey) -> Vec<String> {
    let o = load_order(base, order).await;
    set_clock(base, o.target_time).await;
    let update = qualifying_update(base, &o).await;
    let ix = execute_order_ix(base, &keeper.key(), order, &o, update, keeper.key() != o.owner);
    send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()
}

/// Execute `order` as `keeper` at the clock as it is (at or after its t*,
/// before its deadline: an executor acting late), with its qualifying
/// update put in place (`qualifying_update`; the clock does not move).
pub async fn execute_late(base: &mut Base, keeper: &Trader, order: Pubkey) -> Outcome {
    let o = load_order(base, order).await;
    let update = qualifying_update(base, &o).await;
    let ix = execute_order_ix(base, &keeper.key(), order, &o, update, keeper.key() != o.owner);
    outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap())
}

// --- close orders (docs/lp-pool.md D57) ------------------------------------------

/// `[b"user_referral", owner]`.
pub fn user_referral_pda(owner: &Pubkey) -> Pubkey {
    pda(&[b"user_referral", owner.as_ref()], &perps_core::ID)
}

/// `[b"referral_code", code]`.
pub fn referral_code_pda(code: &[u8; 8]) -> Pubkey {
    pda(&[b"referral_code", code.as_ref()], &perps_core::ID)
}

pub fn close_params(nonce: u64, acceptable_price: u64) -> CommitCloseParams {
    CommitCloseParams { nonce, acceptable_price }
}

/// commit_close of `owner`'s `position`, passing `referral_code` (None: the
/// program id in the optional slot). The owner's UserReferral PDA is always
/// passed.
pub fn commit_close_ix(base: &Base, owner: &Pubkey, position: Pubkey, params: CommitCloseParams, referral_code: Option<Pubkey>) -> Instruction {
    perps_ix(perps_core::accounts::CommitClose {
        owner: *owner, user_account: user_pda(owner, &base.market), market: base.market, lp_pool: base.lp_pool, position,
        pyth_price_feed: base.oracle, order: order_pda(owner, &base.market, params.nonce),
        user_referral: user_referral_pda(owner), referral_code, system_program: system_program::ID,
    }, perps_core::instruction::CommitClose { params })
}

/// commit_close at `owner`'s next nonce, with the referral code their
/// UserReferral names (if any), and the order's address.
pub async fn commit_close_ix_for(base: &mut Base, owner: &Pubkey, position: Pubkey, acceptable_price: u64) -> (Instruction, Pubkey) {
    let nonce = next_nonce(base, owner).await;
    let code = try_load::<perps_core::state::UserReferral>(base, user_referral_pda(owner)).await.map(|r| r.referral_code);
    let ix = commit_close_ix(base, owner, position, close_params(nonce, acceptable_price), code);
    (ix, order_pda(owner, &base.market, nonce))
}

/// Commit a close of `position` for `t`; returns the order.
pub async fn commit_close(base: &mut Base, t: &Trader, position: Pubkey, acceptable_price: u64) -> Result<Pubkey, BanksClientError> {
    let (ix, order) = commit_close_ix_for(base, &t.key(), position, acceptable_price).await;
    send(&mut base.ctx, &[ix], &[&t.kp]).await?;
    Ok(order)
}

/// Close `pos` through an order: commit for `t` with the acceptable price
/// `a` (0 = none), then `t` executes it at its target time with the
/// qualifying update (no keeper fee, so the owner's balance moves by the
/// payout alone). Asserts the collateral deltas: on a fill the free balance
/// rises by `PositionClosed.payout` and the whole reserve comes back; on a
/// miss, by the reserve alone. Returns the outcome.
pub async fn close_via_order(base: &mut Base, t: &Trader, pos: Pubkey, a: u64) -> Outcome {
    let before = user(base, &t.key()).await;
    let order = commit_close(base, t, pos, a).await.unwrap();
    let logs = execute_at_logs(base, t, order).await;
    let after = user(base, &t.key()).await;
    let outcome = outcome_in(&logs);
    let closed = events_in::<perps_core::events::PositionClosed>(&logs);
    assert_eq!(after.reserved_collateral, before.reserved_collateral, "the close's reserve came back");
    match &outcome {
        Outcome::Filled(e) => {
            assert_eq!((e.keeper_fee, closed.len()), (0, 1));
            assert_eq!(after.collateral_balance, before.collateral_balance + closed[0].payout);
        }
        Outcome::NotFilled(_) | Outcome::Cancelled(_) => {
            assert!(closed.is_empty());
            assert_eq!(after.collateral_balance, before.collateral_balance);
        }
    }
    outcome
}

// --- LP orders (docs/lp-pool.md D57 (8)) -------------------------------------------
//
// LP deposits and claims through the LP's UserAccount: commit_lp_deposit,
// commit_lp_withdraw, execute_lp_order and cancel_expired_lp. `lp_deposit`
// and `lp_withdraw` above wrap them for a whole deposit or claim.

/// An LP with a UserAccount in the market (D57 (8)): LP orders reserve from
/// and pay into its free balance.
pub struct LpUser {
    pub kp: Keypair,
    pub tokens: Pubkey,
    pub user: Pubkey,
    pub position: Pubkey,
}

impl LpUser {
    pub fn key(&self) -> Pubkey {
        self.kp.pubkey()
    }

    pub fn lp(&self) -> Lp {
        Lp { kp: self.kp.insecure_clone(), tokens: self.tokens, position: self.position }
    }

    pub fn trader(&self) -> Trader {
        Trader { kp: self.kp.insecure_clone(), tokens: self.tokens, user: self.user }
    }
}

pub fn update_funding_ix(base: &Base) -> Instruction {
    let accounts = perps_core::accounts::UpdateFunding { keeper: base.ctx.payer.pubkey(), market: base.market, pyth_price_feed: base.oracle };
    perps_ix(accounts, perps_core::instruction::UpdateFunding {})
}

/// Send `ixs`, preceded by an update_funding crank when funding is not
/// current (lp_request_withdrawal requires it, §8).
pub async fn send_current(base: &mut Base, ixs: &[Instruction], signer: &Keypair) -> Result<(), BanksClientError> {
    let t = now(base).await;
    let mut all = Vec::new();
    if !market(base).await.funding_current(t) {
        all.push(update_funding_ix(base));
    }
    all.extend_from_slice(ixs);
    send(&mut base.ctx, &all, &[signer]).await
}

/// A wallet with an LpPosition and a UserAccount: `pooled` deposited into
/// the pool (`lp_deposit`: the seed when the pool has no LPs, else a
/// deposit order), `free` deposited as free collateral, nothing left in the
/// wallet but, on a market with a keeper fee above `free`, the difference
/// the deposit order's reserve needed.
pub async fn lp_user(base: &mut Base, pooled: u64, free: u64) -> LpUser {
    let kp = funded_keypair(base).await;
    let top = market(base).await.keeper_fee.saturating_sub(free);
    let tokens = token_account(base, &kp.pubkey(), pooled + free + top).await;
    let position = lp_position_pda(&base.lp_pool, &kp.pubkey(), 0);
    let init = perps_ix(perps_core::accounts::InitLpPosition {
        owner: kp.pubkey(), lp_pool: base.lp_pool, lp_position: position, system_program: system_program::ID,
    }, perps_core::instruction::InitLpPosition { class: 0 });
    let u = LpUser { user: user_pda(&kp.pubkey(), &base.market), kp, tokens, position };
    let iu = init_user_ix(base, &u.key());
    send(&mut base.ctx, &[init, iu], &[&u.kp]).await.unwrap();
    if free > 0 {
        deposit(base, &u.trader(), free).await.unwrap();
    }
    if pooled > 0 {
        lp_deposit(base, &u.lp(), pooled, 0).await.unwrap();
    }
    u
}

/// The protocol's seed LP (the admin) with a UserAccount holding `free`.
pub async fn seed_user(base: &mut Base, free: u64) -> LpUser {
    let kp = base.seed_lp.kp.insecure_clone();
    let u = LpUser { user: user_pda(&kp.pubkey(), &base.market), tokens: base.seed_lp.tokens, position: base.seed_lp.position, kp };
    ensure_user(base, &u.kp).await;
    if free > 0 {
        mint_to(base, u.tokens, free).await;
        deposit(base, &u.trader(), free).await.unwrap();
    }
    u
}

/// lp_request_withdrawal of `shares` by `u`, cranking funding first if due.
pub async fn request(base: &mut Base, u: &LpUser, shares: u64) -> Result<(), BanksClientError> {
    let r = lp_request_ix(base, &u.lp(), shares);
    send_current(base, &[r], &u.kp).await
}

pub fn lp_cancel_ix(base: &Base, u: &LpUser) -> Instruction {
    perps_ix(perps_core::accounts::LpCancelWithdrawal {
        owner: u.key(), lp_pool: base.lp_pool, lp_position: u.position,
    }, perps_core::instruction::LpCancelWithdrawal {})
}

pub async fn cancel_request(base: &mut Base, u: &LpUser) -> Result<(), BanksClientError> {
    let c = lp_cancel_ix(base, u);
    send(&mut base.ctx, &[c], &[&u.kp]).await
}

pub fn commit_deposit_ix(base: &Base, owner: &Pubkey, nonce: u64, amount: u64, min_shares_out: u64) -> Instruction {
    perps_ix(perps_core::accounts::CommitLpDeposit {
        owner: *owner, user_account: user_pda(owner, &base.market), market: base.market, lp_pool: base.lp_pool,
        lp_position: lp_position_pda(&base.lp_pool, owner, 0), pyth_price_feed: base.oracle,
        order: order_pda(owner, &base.market, nonce), system_program: system_program::ID,
    }, perps_core::instruction::CommitLpDeposit { nonce, amount, min_shares_out })
}

pub fn commit_claim_ix(base: &Base, owner: &Pubkey, nonce: u64) -> Instruction {
    perps_ix(perps_core::accounts::CommitLpWithdraw {
        owner: *owner, user_account: user_pda(owner, &base.market), market: base.market, lp_pool: base.lp_pool,
        lp_position: lp_position_pda(&base.lp_pool, owner, 0), pyth_price_feed: base.oracle,
        order: order_pda(owner, &base.market, nonce), system_program: system_program::ID,
    }, perps_core::instruction::CommitLpWithdraw { nonce })
}

/// execute_lp_order of `o` (at `order`) by `executor`, reading
/// `price_update`; `keeper_fee` passes the executor's UserAccount.
pub fn execute_lp_ix(base: &Base, executor: &Pubkey, order: Pubkey, o: &PendingOrder, price_update: Pubkey, keeper_fee: bool) -> Instruction {
    perps_ix(perps_core::accounts::ExecuteLpOrder {
        executor: *executor, owner: o.owner, user_account: user_pda(&o.owner, &base.market), market: base.market,
        lp_pool: base.lp_pool, lp_position: o.position, order, price_update,
        keeper_fee_account: keeper_fee.then(|| user_pda(executor, &base.market)),
    }, perps_core::instruction::ExecuteLpOrder {})
}

pub fn cancel_lp_ix(base: &Base, signer: &Pubkey, order: Pubkey, o: &PendingOrder) -> Instruction {
    perps_ix(perps_core::accounts::CancelExpiredLp {
        signer: *signer, owner: o.owner, user_account: user_pda(&o.owner, &base.market), market: base.market,
        lp_position: o.position, order,
    }, perps_core::instruction::CancelExpiredLp {})
}

pub async fn commit_deposit(base: &mut Base, u: &LpUser, amount: u64, min_shares_out: u64) -> Result<Pubkey, BanksClientError> {
    let nonce = next_nonce(base, &u.key()).await;
    let ix = commit_deposit_ix(base, &u.key(), nonce, amount, min_shares_out);
    send(&mut base.ctx, &[ix], &[&u.kp]).await?;
    Ok(order_pda(&u.key(), &base.market, nonce))
}

pub async fn commit_claim(base: &mut Base, u: &LpUser) -> Result<Pubkey, BanksClientError> {
    let nonce = next_nonce(base, &u.key()).await;
    let ix = commit_claim_ix(base, &u.key(), nonce);
    send(&mut base.ctx, &[ix], &[&u.kp]).await?;
    Ok(order_pda(&u.key(), &base.market, nonce))
}

/// Execute an LP order as `keeper` at its target time: the clock to t*,
/// the qualifying update (`qualifying_update`), the keeper's UserAccount
/// for the fee unless the keeper is the owner.
pub async fn execute_lp_at(base: &mut Base, keeper: &Trader, order: Pubkey) -> Outcome {
    outcome_in(&execute_lp_at_logs(base, keeper, order).await)
}

pub async fn execute_lp_at_logs(base: &mut Base, keeper: &Trader, order: Pubkey) -> Vec<String> {
    let o = load_order(base, order).await;
    set_clock(base, o.target_time).await;
    let update = qualifying_update(base, &o).await;
    let ix = execute_lp_ix(base, &keeper.key(), order, &o, update, keeper.key() != o.owner);
    send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await.unwrap()
}

/// Execute with what the pinned account holds, at the clock as it is.
pub async fn execute_lp_now(base: &mut Base, keeper: &Trader, order: Pubkey) -> Result<Outcome, BanksClientError> {
    let o = load_order(base, order).await;
    let ix = execute_lp_ix(base, &keeper.key(), order, &o, base.oracle, keeper.key() != o.owner);
    Ok(outcome_in(&send_logs(&mut base.ctx, &[ix], &[&keeper.kp]).await?))
}

pub async fn cancel_lp(base: &mut Base, signer: &Trader, order: Pubkey) -> Result<Outcome, BanksClientError> {
    let o = load_order(base, order).await;
    let ix = cancel_lp_ix(base, &signer.key(), order, &o);
    Ok(outcome_in(&send_logs(&mut base.ctx, &[ix], &[&signer.kp]).await?))
}

// --- venues -----------------------------------------------------------------------

/// mm-registry's defaults from the spec: 50 bps band, 15 s oracle, $50k per fill.
/// `min_signers` is 0 here; set it per venue.
pub fn default_venue_params() -> VenueParams {
    VenueParams { max_price_deviation_bps: 50, max_oracle_age_secs: 15, min_signers: 0, max_fill_notional: 50_000 * USDC }
}

/// Write a fake upgradeable-loader ProgramData for `program` deployed at
/// `slot`, with `authority` as its upgrade authority (None = immutable).
/// Works for any program id, including builtins and programs loaded by `add_program`.
pub async fn set_program_data(base: &mut Base, program: &Pubkey, slot: u64, authority: Option<Pubkey>) {
    let state = UpgradeableLoaderState::ProgramData { slot, upgrade_authority_address: authority };
    let account = Account { lamports: 1_000_000_000, data: bincode::serialize(&state).unwrap(), owner: bpf_loader_upgradeable::id(), executable: false, rent_epoch: 0 };
    base.ctx.set_account(&program_data_pda(program), &AccountSharedData::from(account));
}

/// Fake ProgramData for `program` at `slot`, upgradeable by the admin.
pub async fn add_venue_program_data(base: &mut Base, program: &Pubkey, slot: u64) {
    let admin = base.admin.pubkey();
    set_program_data(base, program, slot, Some(admin)).await;
}

fn program_data_state(acct: &Account) -> (u64, Option<Pubkey>) {
    match bincode::deserialize(&acct.data).unwrap() {
        UpgradeableLoaderState::ProgramData { slot, upgrade_authority_address } => (slot, upgrade_authority_address),
        other => panic!("not ProgramData: {:?}", other),
    }
}

/// `program`'s upgrade authority as venue records pin it (default = immutable).
pub async fn program_upgrade_authority(base: &mut Base, program: &Pubkey) -> Pubkey {
    let acct = raw(base, program_data_pda(program)).await.expect("ProgramData exists");
    program_data_state(&acct).1.unwrap_or_default()
}

/// Simulate an upgrade of `program` (new slot, same authority), as loader
/// Upgrade or the permissionless ExtendProgram would.
pub async fn bump_program_slot(base: &mut Base, program: &Pubkey) -> u64 {
    let acct = raw(base, program_data_pda(program)).await.expect("ProgramData exists");
    let (slot, authority) = program_data_state(&acct);
    set_program_data(base, program, slot + 1, authority).await;
    slot + 1
}

/// Simulate loader SetAuthority on `program`.
pub async fn set_upgrade_authority(base: &mut Base, program: &Pubkey, authority: Option<Pubkey>) {
    let acct = raw(base, program_data_pda(program)).await.expect("ProgramData exists");
    let (slot, _) = program_data_state(&acct);
    set_program_data(base, program, slot, authority).await;
}

pub fn register_venue_ix(base: &Base, admin: &Pubkey, program: &Pubkey, params: VenueParams, expected_upgrade_authority: Pubkey) -> Instruction {
    let accounts = perps_core::accounts::RegisterVenue {
        admin: *admin, config: config_pda(), market: base.market, venue_program: *program,
        venue_program_data: program_data_pda(program), venue: venue_pda(&base.market, program), system_program: system_program::ID,
    };
    perps_ix(accounts, perps_core::instruction::RegisterVenue { params, expected_upgrade_authority })
}

pub async fn try_register_venue(base: &mut Base, signer: &Keypair, program: &Pubkey, params: VenueParams, expected_upgrade_authority: Pubkey) -> Result<(), BanksClientError> {
    let ix = register_venue_ix(base, &signer.pubkey(), program, params, expected_upgrade_authority);
    send(&mut base.ctx, &[ix], &[signer]).await
}

/// Register `program` as a venue of the market as the admin, creating its fake
/// ProgramData (slot 1) if there is none. Returns the Venue address.
pub async fn register_venue(base: &mut Base, program: &Pubkey, params: VenueParams) -> Pubkey {
    if !exists(base, program_data_pda(program)).await {
        add_venue_program_data(base, program, 1).await;
    }
    let authority = program_upgrade_authority(base, program).await;
    let admin = base.admin.insecure_clone();
    try_register_venue(base, &admin, program, params, authority).await.unwrap();
    venue_pda(&base.market, program)
}

pub async fn update_venue(base: &mut Base, signer: &Keypair, program: &Pubkey, params: VenueParams, enabled: bool, expected_upgrade_authority: Pubkey) -> Result<(), BanksClientError> {
    let accounts = perps_core::accounts::UpdateVenue {
        admin: signer.pubkey(), config: config_pda(), venue: venue_pda(&base.market, program), venue_program_data: program_data_pda(program),
    };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::UpdateVenue { params, enabled, expected_upgrade_authority })], &[signer]).await
}

pub async fn disable_venue(base: &mut Base, signer: &Keypair, program: &Pubkey) -> Result<(), BanksClientError> {
    let accounts = perps_core::accounts::DisableVenue { signer: signer.pubkey(), config: config_pda(), venue: venue_pda(&base.market, program) };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::DisableVenue {})], &[signer]).await
}

pub async fn set_venue_fills_paused(base: &mut Base, signer: &Keypair, paused: bool) -> Result<(), BanksClientError> {
    let accounts = perps_core::accounts::SetVenueFillsPaused { signer: signer.pubkey(), config: config_pda() };
    send(&mut base.ctx, &[perps_ix(accounts, perps_core::instruction::SetVenueFillsPaused { paused })], &[signer]).await
}

pub async fn load_venue(base: &mut Base, program: &Pubkey) -> Venue {
    let v = venue_pda(&base.market, program);
    load(base, v).await
}

// --- approvals ----------------------------------------------------------------------

/// No limit price or deviation bound, the market's max leverage, a day to expiry.
pub fn approval_params(allowance: u64, now: i64) -> VenueApprovalParams {
    VenueApprovalParams { allowance, max_leverage: 20_000, max_buy_price: 0, min_sell_price: 0, max_price_deviation_bps: 0, expires_at: now + 86_400, allowed_sides: SIDE_LONG | SIDE_SHORT }
}

pub fn approve_ix(base: &Base, owner: &Pubkey, venue: &Pubkey, role: u8, params: VenueApprovalParams) -> Instruction {
    let accounts = perps_core::accounts::ApproveVenue {
        owner: *owner, market: base.market, venue: *venue, approval: approval_pda(owner, venue, role), system_program: system_program::ID,
        instructions: sysvar::instructions::ID,
    };
    perps_ix(accounts, perps_core::instruction::ApproveVenue { role, params })
}

/// Returns the approval address.
pub async fn approve(base: &mut Base, owner: &Keypair, venue: &Pubkey, role: u8, params: VenueApprovalParams) -> Result<Pubkey, BanksClientError> {
    let ix = approve_ix(base, &owner.pubkey(), venue, role, params);
    send(&mut base.ctx, &[ix], &[owner]).await?;
    Ok(approval_pda(&owner.pubkey(), venue, role))
}

pub fn update_approval_ix(base: &Base, owner: &Pubkey, venue: &Pubkey, role: u8, params: VenueApprovalParams) -> Instruction {
    let accounts = perps_core::accounts::UpdateVenueApproval {
        owner: *owner, market: base.market, venue: *venue, approval: approval_pda(owner, venue, role),
        instructions: sysvar::instructions::ID,
    };
    perps_ix(accounts, perps_core::instruction::UpdateVenueApproval { params })
}

pub async fn update_approval(base: &mut Base, owner: &Keypair, venue: &Pubkey, role: u8, params: VenueApprovalParams) -> Result<(), BanksClientError> {
    let ix = update_approval_ix(base, &owner.pubkey(), venue, role, params);
    send(&mut base.ctx, &[ix], &[owner]).await
}

pub fn revoke_ix(owner: &Pubkey, venue: &Pubkey, role: u8) -> Instruction {
    let accounts = perps_core::accounts::RevokeVenueApproval { owner: *owner, approval: approval_pda(owner, venue, role) };
    perps_ix(accounts, perps_core::instruction::RevokeVenueApproval {})
}

pub async fn revoke(base: &mut Base, owner: &Keypair, venue: &Pubkey, role: u8) -> Result<(), BanksClientError> {
    send(&mut base.ctx, &[revoke_ix(&owner.pubkey(), venue, role)], &[owner]).await
}

// --- venue fills ----------------------------------------------------------------------

/// Every account venue_fill takes, derived for `venue_program` in the market.
/// Venue programs forward these through their own CPI accounts.
#[derive(Clone, Copy, Debug)]
pub struct FillAccounts {
    pub venue_authority: Pubkey,
    pub venue_authority_bump: u8,
    pub config: Pubkey,
    pub market: Pubkey,
    pub venue: Pubkey,
    pub venue_program_data: Pubkey,
    pub pyth_price_feed: Pubkey,
    pub taker: Pubkey,
    pub taker_user: Pubkey,
    pub taker_approval: Pubkey,
    pub taker_position: Pubkey,
    pub maker: Pubkey,
    pub maker_user: Pubkey,
    pub maker_approval: Pubkey,
    pub maker_position: Pubkey,
    /// The market's LP pool (venue_fill account 17, docs/lp-pool.md §4.8)
    pub lp_pool: Pubkey,
}

pub fn fill_accounts(base: &Base, venue_program: &Pubkey, taker: &Pubkey, maker: &Pubkey, position_nonce: u64) -> FillAccounts {
    let market = base.market;
    let (venue_authority, venue_authority_bump) = venue_authority(&market, venue_program);
    let venue = venue_pda(&market, venue_program);
    let taker_position = vposition(taker, &market, position_nonce);
    FillAccounts {
        venue_authority,
        venue_authority_bump,
        config: config_pda(),
        market,
        venue,
        venue_program_data: program_data_pda(venue_program),
        pyth_price_feed: base.oracle,
        taker: *taker,
        taker_user: user_pda(taker, &market),
        taker_approval: approval_pda(taker, &venue, ROLE_TAKER),
        taker_position,
        maker: *maker,
        maker_user: user_pda(maker, &market),
        maker_approval: approval_pda(maker, &venue, ROLE_MAKER),
        maker_position: vmaker(&taker_position),
        lp_pool: lp_pool_pda(&market),
    }
}

impl FillAccounts {
    /// perps-core's account struct, in venue_fill's order.
    pub fn perps_accounts(&self, payer: &Pubkey) -> perps_core::accounts::VenueFill {
        perps_core::accounts::VenueFill {
            venue_authority: self.venue_authority,
            payer: *payer,
            config: self.config,
            market: self.market,
            venue: self.venue,
            venue_program_data: self.venue_program_data,
            pyth_price_feed: self.pyth_price_feed,
            taker: self.taker,
            taker_user: self.taker_user,
            taker_approval: self.taker_approval,
            taker_position: self.taker_position,
            maker: self.maker,
            maker_user: self.maker_user,
            maker_approval: self.maker_approval,
            maker_position: self.maker_position,
            system_program: system_program::ID,
            lp_pool: self.lp_pool,
        }
    }

    /// The perps-core state a fill reads or writes, for asserting a rejected
    /// fill changed nothing: both UserAccounts and approvals (raw bytes) and
    /// whether each position account exists.
    pub async fn snapshot(&self, base: &mut Base) -> FillSnapshot {
        let mut accounts = Vec::new();
        for a in [self.taker_user, self.maker_user, self.taker_approval, self.maker_approval] {
            accounts.push(raw(base, a).await.map(|a| a.data));
        }
        let positions = [exists(base, self.taker_position).await, exists(base, self.maker_position).await];
        FillSnapshot { accounts, positions }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FillSnapshot {
    pub accounts: Vec<Option<Vec<u8>>>,
    pub positions: [bool; 2],
}
