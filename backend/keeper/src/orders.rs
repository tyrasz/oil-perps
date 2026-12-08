//! The backstop cancel sweep for delayed orders (docs/lp-pool.md D57;
//! docs/pusher.md#keeper-backstop). The executor (backend/pusher,
//! D57 (7)) cancels every order it cannot fill; this sweep makes sure an
//! order nobody can execute any more is closed, and its reserve returned
//! to its owner, even when no executor runs.
//!
//! Every `KEEPER_CANCEL_CHECK_SECS` (and, with `SOLANA_WS_URL`, as soon as a
//! subscribed order's deadline passes) it lists each market's PendingOrder
//! accounts and cancels, with cancel_expired or cancel_expired_lp, those
//! the program would cancel now (`cancel_cause`):
//!
//! - every kind at or after `exec_deadline` (cluster clock), or once the
//!   market is settled;
//! - an open or LP deposit earlier, once the market was paused since its
//!   commit (`Market::pause_cancels`);
//! - a close whose position it no longer closes (`still_closes`), and an LP
//!   claim whose request it no longer claims (`claim_live`).
//!
//! Before the deadline it never cancels anything else, since only
//! execute_order can resolve such an order; it posts no price. The
//! cancels are sent one transaction each, signed with one blockhash and
//! confirmed together (`ix::send_batch`); one another party resolved first
//! fails with AccountNotInitialized and is logged as skipped.

use crate::ix::{self, has_program_error, KeeperResult, ERR_ACCOUNT_NOT_INITIALIZED};
use crate::liquidator::{chain_now, for_each_market};
use crate::state::{decode_account, LpPositionData, MarketData, PendingOrderData, PositionData, STATUS_OPEN};
use crate::KeeperConfig;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_sdk::{pubkey::Pubkey, signature::Signer};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

/// The sweep's period. The executor cancels at the deadline; this is the
/// backstop, so a few seconds late is fine.
pub(crate) const CANCEL_CHECK_INTERVAL_SECS: u64 = 10;
/// Cancels sent in one pass at most (the rest wait for the next pass).
pub const MAX_CANCELS_PER_PASS: usize = 64;
const CANCEL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the fee payer's balance is checked against `KEEPER_MIN_BALANCE_SOL`.
const BALANCE_CHECK_SECS: u64 = 60;

/// `OrderCancelled::CAUSE_*` (events.rs): why the program would cancel an order now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelCause {
    Expired = 0,
    Paused = 1,
    Settled = 2,
    PositionGone = 3,
    ClaimGone = 4,
}

/// The account an order's early cancel depends on: a close's Position, an
/// LP claim's LpPosition. `Missing`: the account is gone or does not
/// decode, so the program could not cancel the order either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    None,
    Position(PositionData),
    LpPosition(LpPositionData),
    Missing,
}

/// `Market::pause_cancels(committed_at)`: paused now, or paused at or after the commit.
pub fn pause_cancels(m: &MarketData, committed_at: i64) -> bool {
    m.is_paused || (m.paused_at != 0 && m.paused_at >= committed_at)
}

/// `PendingOrder::still_closes`: the position is Open and its pending close is this order.
pub fn still_closes(o: &PendingOrderData, p: &PositionData) -> bool {
    p.status == STATUS_OPEN && p.close_order_nonce == o.nonce
}

/// lp_orders.rs `claim_live`: the LpPosition still names this claim, for the same shares.
pub fn claim_live(o: &PendingOrderData, p: &LpPositionData) -> bool {
    p.claim_nonce == o.nonce && p.pending_shares == o.size
}

/// Why cancel_expired (cancel_expired_lp for LP orders) would cancel `o` at
/// cluster time `now`, in the program's cause order, or None: the order is
/// executable and only execute_order can resolve it.
///
/// - Open: expired, settled, paused (cancel_expired).
/// - Close: expired, settled, position gone (cancel_expired).
/// - LpDeposit: expired, settled, paused (cancel_expired_lp).
/// - LpWithdraw: expired, claim gone, settled (cancel_expired_lp).
///
/// A close or a claim whose subject account is missing is None: neither
/// instruction can run without it.
pub fn cancel_cause(o: &PendingOrderData, m: &MarketData, subject: &Subject, now: i64) -> Option<CancelCause> {
    let needs_subject = o.kind == PendingOrderData::KIND_CLOSE || o.kind == PendingOrderData::KIND_LP_WITHDRAW;
    if needs_subject && *subject == Subject::Missing {
        return None;
    }
    if now >= o.exec_deadline {
        return Some(CancelCause::Expired);
    }
    match o.kind {
        PendingOrderData::KIND_OPEN | PendingOrderData::KIND_LP_DEPOSIT => {
            if m.is_settled() {
                Some(CancelCause::Settled)
            } else if pause_cancels(m, o.committed_at) {
                Some(CancelCause::Paused)
            } else {
                None
            }
        }
        PendingOrderData::KIND_CLOSE => {
            if m.is_settled() {
                return Some(CancelCause::Settled);
            }
            match subject {
                Subject::Position(p) if !still_closes(o, p) => Some(CancelCause::PositionGone),
                _ => None,
            }
        }
        PendingOrderData::KIND_LP_WITHDRAW => {
            if let Subject::LpPosition(p) = subject {
                if !claim_live(o, p) {
                    return Some(CancelCause::ClaimGone);
                }
            }
            m.is_settled().then_some(CancelCause::Settled)
        }
        _ => None,
    }
}

/// The orders to cancel now, with their cause: earliest deadline first, at
/// most `MAX_CANCELS_PER_PASS`.
pub fn pick_cancels(
    orders: &[(Pubkey, PendingOrderData)],
    m: &MarketData,
    subjects: &HashMap<Pubkey, Subject>,
    now: i64,
) -> Vec<(Pubkey, PendingOrderData, CancelCause)> {
    let mut out: Vec<_> = orders
        .iter()
        .filter_map(|(k, o)| {
            let s = subjects.get(&o.position).unwrap_or(&Subject::None);
            cancel_cause(o, m, s, now).map(|c| (*k, *o, c))
        })
        .collect();
    out.sort_by(|a, b| a.1.exec_deadline.cmp(&b.1.exec_deadline).then(a.0.cmp(&b.0)));
    out.truncate(MAX_CANCELS_PER_PASS);
    out
}

/// getProgramAccounts filter for a market's PendingOrder accounts: the
/// discriminator, and `market` at 40 (Position's offset too, hence the
/// discriminator).
pub fn pending_order_filters(market: &Pubkey) -> Vec<RpcFilterType> {
    vec![
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(0, PendingOrderData::DISCRIMINATOR.to_vec())),
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(40, market.to_bytes().to_vec())),
    ]
}

pub fn fetch_pending_orders(client: &RpcClient, program_id: &Pubkey, market: &Pubkey) -> KeeperResult<Vec<(Pubkey, PendingOrderData)>> {
    let config = RpcProgramAccountsConfig {
        filters: Some(pending_order_filters(market)),
        account_config: RpcAccountInfoConfig { encoding: Some(solana_account_decoder::UiAccountEncoding::Base64), ..Default::default() },
        ..Default::default()
    };
    let mut out = Vec::new();
    for (k, a) in client.get_program_ui_accounts_with_config(program_id, config)? {
        let data = a.data.decode().ok_or("getProgramAccounts: undecodable account data")?;
        let owner: Pubkey = a.owner.parse().map_err(|_| "getProgramAccounts: bad owner")?;
        if let Some(o) = decode_account::<PendingOrderData>(&owner, &data, program_id, "PendingOrder") {
            out.push((k, o));
        }
    }
    Ok(out)
}

/// The subject accounts of the closes and LP claims among `orders`, by address.
fn fetch_subjects(client: &RpcClient, program_id: &Pubkey, orders: &[(Pubkey, PendingOrderData)]) -> KeeperResult<HashMap<Pubkey, Subject>> {
    let wanted: Vec<(Pubkey, u8)> = orders
        .iter()
        .filter(|(_, o)| o.kind == PendingOrderData::KIND_CLOSE || o.kind == PendingOrderData::KIND_LP_WITHDRAW)
        .map(|(_, o)| (o.position, o.kind))
        .collect();
    let mut out = HashMap::new();
    for chunk in wanted.chunks(100) {
        let keys: Vec<Pubkey> = chunk.iter().map(|w| w.0).collect();
        let accounts = client.get_multiple_accounts(&keys)?;
        for ((key, kind), acc) in chunk.iter().zip(accounts) {
            let s = match acc {
                Some(a) if *kind == PendingOrderData::KIND_CLOSE => decode_account::<PositionData>(&a.owner, &a.data, program_id, "Position").map(Subject::Position),
                Some(a) => decode_account::<LpPositionData>(&a.owner, &a.data, program_id, "LpPosition").map(Subject::LpPosition),
                None => None,
            };
            out.insert(*key, s.unwrap_or(Subject::Missing));
        }
    }
    Ok(out)
}

/// What a refused cancel means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelFailure {
    /// The order account is gone: an executor or the owner resolved it first.
    Race,
    /// BeforeExecDeadline: decided on a clock read a slot ahead of the one it landed in.
    Early,
    Other,
}

pub fn classify_cancel_failure(err: &str) -> CancelFailure {
    if has_program_error(err, ERR_ACCOUNT_NOT_INITIALIZED) || err.contains("AccountNotInitialized") {
        CancelFailure::Race
    } else if has_program_error(err, ix::order_errors::ERR_BEFORE_EXEC_DEADLINE) {
        CancelFailure::Early
    } else {
        CancelFailure::Other
    }
}

/// One market's sweep: the orders the program would cancel now, cancelled.
fn sweep_market(client: &RpcClient, config: &KeeperConfig, commodity: &str, market_pda: Pubkey, market: MarketData, deadlines: &Deadlines) -> KeeperResult<u32> {
    let program = config.perps_program_id;
    let orders = fetch_pending_orders(client, &program, &market_pda)?;
    if orders.is_empty() {
        deadlines.swept(&market_pda, &orders, i64::MIN);
        return Ok(0);
    }
    let subjects = fetch_subjects(client, &program, &orders)?;
    for (k, o) in &orders {
        if matches!(subjects.get(&o.position), Some(Subject::Missing)) {
            warn!("{} order {}: its {} {} is missing; neither execute nor cancel can run", commodity, k, if o.is_lp() { "LP position" } else { "position" }, o.position);
        }
    }
    let now = chain_now(client)?;
    // Every deadline up to `now` has had its sweep: whatever this pass cannot
    // cancel (a close missing its position, a pass past its cap, a failed
    // send) waits for the periodic sweep, not for one every second
    deadlines.swept(&market_pda, &orders, now);
    let picked = pick_cancels(&orders, &market, &subjects, now);
    debug!("{}: {} pending orders, {} to cancel at {}", commodity, orders.len(), picked.len(), now);
    if picked.is_empty() {
        return Ok(0);
    }
    let signer = config.keypair.pubkey();
    let ixs = picked.iter().map(|(k, o, _)| ix::cancel_order(&program, &signer, k, o)).collect();
    let mut sent = 0;
    for ((k, o, cause), r) in picked.iter().zip(ix::send_batch(client, &config.keypair, ixs, CANCEL_CONFIRM_TIMEOUT)) {
        match r {
            Ok(sig) => {
                info!("{} cancelled order {} (owner {}, nonce {}, kind {}, cause {:?}): {}", commodity, k, o.owner, o.nonce, o.kind, cause, sig);
                sent += 1;
            }
            Err(e) => {
                let e = e.to_string();
                match classify_cancel_failure(&e) {
                    CancelFailure::Race => info!("{} order {} skipped: resolved since the scan", commodity, k),
                    CancelFailure::Early => info!("{} order {} not yet cancellable on chain; retried next pass", commodity, k),
                    CancelFailure::Other => error!("{} cancel of order {} failed: {}", commodity, k, e),
                }
            }
        }
    }
    Ok(sent)
}

/// Deadlines of orders seen by the subscription (`SOLANA_WS_URL`), so the
/// sweep runs as soon as one passes instead of at its next period.
///
/// The subscription delivers every market's orders; only those of markets
/// this keeper sweeps (MARKETS, on its USDC_MINT) are kept, and an entry
/// lasts until the sweep of its market at or after its deadline. So a past
/// deadline triggers at most one extra sweep, never one every second.
#[derive(Default)]
pub struct Deadlines {
    inner: Mutex<DeadlineBook>,
}

#[derive(Default)]
struct DeadlineBook {
    /// order -> (market, exec_deadline)
    orders: HashMap<Pubkey, (Pubkey, i64)>,
    /// The markets the sweep has scanned. Empty before the first scan, when
    /// every order is recorded and `prune_unswept` sorts them out after it.
    markets: std::collections::HashSet<Pubkey>,
}

impl Deadlines {
    /// Record a subscribed order, unless its market is one this keeper does not sweep.
    pub fn record(&self, order: Pubkey, o: &PendingOrderData) {
        let mut b = self.inner.lock().unwrap();
        if !b.markets.is_empty() && !b.markets.contains(&o.market) {
            return;
        }
        b.orders.insert(order, (o.market, o.exec_deadline));
    }

    /// The earliest recorded deadline.
    pub fn earliest(&self) -> Option<i64> {
        self.inner.lock().unwrap().orders.values().map(|v| v.1).min()
    }

    /// A scan of `market` at cluster time `now` found `present`: its other
    /// recorded orders are gone, and every deadline up to `now` has had its
    /// sweep.
    fn swept(&self, market: &Pubkey, present: &[(Pubkey, PendingOrderData)], now: i64) {
        let keep: std::collections::HashSet<Pubkey> = present.iter().map(|p| p.0).collect();
        let mut b = self.inner.lock().unwrap();
        b.markets.insert(*market);
        b.orders.retain(|k, v| v.0 != *market || (keep.contains(k) && v.1 > now));
    }

    /// After a sweep pass: drop the orders of markets no scan has covered
    /// (recorded before the first scan, or of markets this keeper does not sweep).
    fn prune_unswept(&self) {
        let mut b = self.inner.lock().unwrap();
        let DeadlineBook { orders, markets } = &mut *b;
        if !markets.is_empty() {
            orders.retain(|_, v| markets.contains(&v.0));
        }
    }
}

/// Subscribe to PendingOrder accounts (programSubscribe) and record each
/// deadline; reconnects with a back-off. Runs on its own thread: the pubsub
/// client is blocking.
fn subscribe(ws_url: String, program: Pubkey, deadlines: Arc<Deadlines>) {
    use solana_client::pubsub_client::PubsubClient;
    std::thread::spawn(move || {
        let mut backoff = 1u64;
        loop {
            let config = RpcProgramAccountsConfig {
                filters: Some(vec![RpcFilterType::Memcmp(Memcmp::new_raw_bytes(0, PendingOrderData::DISCRIMINATOR.to_vec()))]),
                account_config: RpcAccountInfoConfig { encoding: Some(solana_account_decoder::UiAccountEncoding::Base64), ..Default::default() },
                ..Default::default()
            };
            match PubsubClient::program_subscribe(ws_url.as_str(), &program, Some(config)) {
                Ok((_sub, rx)) => {
                    info!("Cancel sweep subscribed to pending orders on {}", crate::redact_url(&ws_url));
                    backoff = 1;
                    while let Ok(update) = rx.recv() {
                        let (Ok(key), Some(data)) = (update.value.pubkey.parse::<Pubkey>(), update.value.account.data.decode()) else { continue };
                        if let Some(o) = decode_account::<PendingOrderData>(&program, &data, &program, "PendingOrder") {
                            deadlines.record(key, &o);
                        }
                    }
                    warn!("Cancel sweep subscription closed; reconnecting");
                }
                Err(e) => warn!("Cancel sweep subscription to {} failed: {}", crate::redact_url(&ws_url), e),
            }
            std::thread::sleep(Duration::from_secs(backoff));
            backoff = (backoff * 2).min(60);
        }
    });
}

/// Whether a recorded deadline has passed by the cluster clock (estimated
/// from the last read): the loop then sweeps before its period is up.
pub fn deadline_due(earliest: Option<i64>, cluster_now: Option<i64>) -> bool {
    matches!((earliest, cluster_now), (Some(d), Some(now)) if now >= d)
}

pub async fn run_cancel_sweep(client: Arc<RpcClient>, config: Arc<KeeperConfig>) {
    let every = crate::env_secs("KEEPER_CANCEL_CHECK_SECS", CANCEL_CHECK_INTERVAL_SECS);
    info!("Cancel sweep started (every {} s{})", every, if config.ws_url.is_some() { ", and at each subscribed order's deadline" } else { "" });
    let deadlines = Arc::new(Deadlines::default());
    if let Some(url) = &config.ws_url {
        subscribe(url.clone(), config.perps_program_id, deadlines.clone());
    }
    let mut last_sweep: Option<Instant> = None;
    let mut last_balance: Option<Instant> = None;
    // The cluster clock at the last sweep and when it was read, to tell a
    // recorded deadline has passed without reading the clock every second
    let mut clock: Option<(i64, Instant)> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if last_balance.is_none_or(|t| t.elapsed() >= Duration::from_secs(BALANCE_CHECK_SECS)) {
            last_balance = Some(Instant::now());
            check_balance(&client, &config);
        }
        let due_by_period = last_sweep.is_none_or(|t| t.elapsed() >= Duration::from_secs(every));
        let due_by_deadline = deadline_due(deadlines.earliest(), clock.map(|(at, read)| at + read.elapsed().as_secs() as i64));
        if !due_by_period && !due_by_deadline {
            continue;
        }
        last_sweep = Some(Instant::now());
        if let Ok(now) = chain_now(&client) {
            clock = Some((now, Instant::now()));
        }
        match for_each_market(&client, &config, |commodity, pda, market| sweep_market(&client, &config, commodity, pda, market, &deadlines)) {
            Ok(n) if n > 0 => info!("Cancel sweep closed {} orders", n),
            Ok(_) => {}
            Err(e) => error!("Cancel sweep error: {}", e),
        }
        deadlines.prune_unswept();
    }
}

/// Log an error while the fee payer is below `KEEPER_MIN_BALANCE_SOL`.
pub fn check_balance(client: &RpcClient, config: &KeeperConfig) {
    match client.get_balance(&config.keypair.pubkey()) {
        Ok(lamports) if lamports < config.min_balance_lamports => error!(
            "Low SOL balance: {} SOL, below KEEPER_MIN_BALANCE_SOL ({} SOL); fund the keeper wallet {}",
            lamports as f64 / 1e9,
            config.min_balance_lamports as f64 / 1e9,
            config.keypair.pubkey()
        ),
        Ok(_) => {}
        Err(e) => warn!("Balance check failed: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{anchor_discriminator, SIDE_LONG, STATUS_OPEN};
    use crate::testkit::*;

    const T: i64 = WEDNESDAY;

    fn order(kind: u8) -> PendingOrderData {
        PendingOrderData {
            owner: Pubkey::new_unique(),
            market: Pubkey::new_unique(),
            kind,
            side: SIDE_LONG,
            nonce: 4,
            size: 500,
            position: Pubkey::new_unique(),
            committed_at: T,
            target_time: T + 3,
            exec_deadline: T + 48,
            ..Default::default()
        }
    }

    fn position(status: u8, close_order_nonce: u64) -> Subject {
        Subject::Position(PositionData { status, close_order_nonce, ..Default::default() })
    }

    fn lp(pending_shares: u64, claim_nonce: u64) -> Subject {
        Subject::LpPosition(LpPositionData { pending_shares, claim_nonce, ..Default::default() })
    }

    /// Before its deadline an order on a live market is left to the
    /// executor; at the deadline every kind is cancelled.
    #[test]
    fn only_expired_orders_are_cancelled_on_a_live_market() {
        let m = market();
        let cases = [
            (order(PendingOrderData::KIND_OPEN), Subject::None),
            (order(PendingOrderData::KIND_LP_DEPOSIT), Subject::None),
            (order(PendingOrderData::KIND_CLOSE), position(STATUS_OPEN, 4)),
            (order(PendingOrderData::KIND_LP_WITHDRAW), lp(500, 4)),
        ];
        for (o, s) in &cases {
            for now in [T, T + 3, T + 47] {
                assert_eq!(cancel_cause(o, &m, s, now), None, "kind {} at {}", o.kind, now);
            }
            assert_eq!(cancel_cause(o, &m, s, T + 48), Some(CancelCause::Expired));
            assert_eq!(cancel_cause(o, &m, s, T + 4_000), Some(CancelCause::Expired));
        }
    }

    /// Early, price-free cancels: settlement voids every kind; a pause since
    /// the commit voids opens and deposits only; a close whose position it
    /// no longer closes and a claim whose request is gone.
    #[test]
    fn early_cancels_follow_the_program() {
        let settled = MarketData { settlement_price: 70 * C6, ..market() };
        let paused = MarketData { is_paused: true, paused_at: T - 100, ..market() };
        let paused_since = MarketData { paused_at: T, ..market() };
        let paused_before = MarketData { paused_at: T - 1, ..market() };
        let open = order(PendingOrderData::KIND_OPEN);
        let deposit = order(PendingOrderData::KIND_LP_DEPOSIT);
        let close = order(PendingOrderData::KIND_CLOSE);
        let claim = order(PendingOrderData::KIND_LP_WITHDRAW);
        let (live_pos, live_claim) = (position(STATUS_OPEN, 4), lp(500, 4));
        let t = T + 1;
        for o in [&open, &deposit] {
            assert_eq!(cancel_cause(o, &settled, &Subject::None, t), Some(CancelCause::Settled));
            assert_eq!(cancel_cause(o, &paused, &Subject::None, t), Some(CancelCause::Paused));
            // Paused at the commit second, unpaused since: still void
            assert_eq!(cancel_cause(o, &paused_since, &Subject::None, t), Some(CancelCause::Paused));
            // Paused before the commit and unpaused: a live order
            assert_eq!(cancel_cause(o, &paused_before, &Subject::None, t), None);
        }
        // A pause does not cancel a close or a claim
        assert_eq!(cancel_cause(&close, &paused, &live_pos, t), None);
        assert_eq!(cancel_cause(&claim, &paused, &live_claim, t), None);
        assert_eq!(cancel_cause(&close, &settled, &live_pos, t), Some(CancelCause::Settled));
        assert_eq!(cancel_cause(&claim, &settled, &live_claim, t), Some(CancelCause::Settled));
        // The position was liquidated in full, closed, or another close replaced this one
        for gone in [position(2, 0), position(1, 0), position(STATUS_OPEN, 5)] {
            assert_eq!(cancel_cause(&close, &market(), &gone, t), Some(CancelCause::PositionGone));
        }
        // The claim's request was cancelled or replaced: claim gone, before settled (cancel_expired_lp's order)
        for gone in [lp(500, 0), lp(400, 4)] {
            assert_eq!(cancel_cause(&claim, &market(), &gone, t), Some(CancelCause::ClaimGone));
            assert_eq!(cancel_cause(&claim, &settled, &gone, t), Some(CancelCause::ClaimGone));
        }
        // Expired comes first, as in the program
        assert_eq!(cancel_cause(&open, &settled, &Subject::None, T + 48), Some(CancelCause::Expired));
        // Without its subject account neither instruction can run
        assert_eq!(cancel_cause(&close, &settled, &Subject::Missing, T + 48), None);
        assert_eq!(cancel_cause(&claim, &market(), &Subject::Missing, T + 48), None);
        // An unknown kind is never touched
        assert_eq!(cancel_cause(&order(9), &settled, &Subject::None, T + 48), Some(CancelCause::Expired));
        assert_eq!(cancel_cause(&order(9), &settled, &Subject::None, t), None);
    }

    #[test]
    fn the_sweep_picks_only_expired_or_early_cancellable_orders() {
        let m = MarketData { paused_at: T, ..market() };
        let mk = |kind: u8, deadline: i64, committed_at: i64| (Pubkey::new_unique(), PendingOrderData { exec_deadline: deadline, committed_at, ..order(kind) });
        let expired = mk(PendingOrderData::KIND_OPEN, T + 40, T - 50);
        // Committed after the pause (paused_at T): live
        let live = mk(PendingOrderData::KIND_OPEN, T + 60, T + 1);
        let paused_open = mk(PendingOrderData::KIND_OPEN, T + 60, T);
        let live_close = mk(PendingOrderData::KIND_CLOSE, T + 60, T);
        let gone_close = mk(PendingOrderData::KIND_CLOSE, T + 55, T);
        let missing_close = mk(PendingOrderData::KIND_CLOSE, T + 10, T - 100);
        let mut subjects = HashMap::new();
        subjects.insert(live_close.1.position, position(STATUS_OPEN, 4));
        subjects.insert(gone_close.1.position, position(2, 0));
        subjects.insert(missing_close.1.position, Subject::Missing);
        let orders = vec![live, paused_open, expired, live_close, gone_close, missing_close];
        let picked = pick_cancels(&orders, &m, &subjects, T + 41);
        // Earliest deadline first; the live ones and the one missing its position left alone
        assert_eq!(
            picked.iter().map(|p| (p.0, p.2)).collect::<Vec<_>>(),
            vec![(expired.0, CancelCause::Expired), (gone_close.0, CancelCause::PositionGone), (paused_open.0, CancelCause::Paused)]
        );
        // The instructions: cancel_expired for these, cancel_expired_lp for LP orders
        let program = Pubkey::new_unique();
        let signer = Pubkey::new_unique();
        assert_eq!(ix::cancel_order(&program, &signer, &expired.0, &expired.1).data, anchor_discriminator("global", "cancel_expired"));
        let lp_order = order(PendingOrderData::KIND_LP_DEPOSIT);
        assert_eq!(ix::cancel_order(&program, &signer, &expired.0, &lp_order).data, anchor_discriminator("global", "cancel_expired_lp"));
        // A pass is capped
        let many: Vec<_> = (0..100).map(|i| mk(PendingOrderData::KIND_OPEN, T + i, T - 200)).collect();
        assert_eq!(pick_cancels(&many, &m, &HashMap::new(), T + 200).len(), MAX_CANCELS_PER_PASS);
    }

    #[test]
    fn cancel_failures_are_classified() {
        let err = |code: u32| format!("Transaction simulation failed: Error processing Instruction 0: custom program error: {:#x}", code);
        assert_eq!(classify_cancel_failure(&err(ERR_ACCOUNT_NOT_INITIALIZED)), CancelFailure::Race);
        assert_eq!(classify_cancel_failure("AnchorError caused by account: order. Error Code: AccountNotInitialized."), CancelFailure::Race);
        assert_eq!(classify_cancel_failure(&err(6099)), CancelFailure::Early);
        assert_eq!(classify_cancel_failure(&err(6111)), CancelFailure::Other);
    }

    #[test]
    fn deadlines_track_the_subscription_and_forget_closed_orders() {
        let d = Deadlines::default();
        assert_eq!(d.earliest(), None);
        let (a, b) = (order(PendingOrderData::KIND_OPEN), PendingOrderData { exec_deadline: T + 20, ..order(PendingOrderData::KIND_OPEN) });
        let (ka, kb) = (Pubkey::new_unique(), Pubkey::new_unique());
        d.record(ka, &a);
        d.record(kb, &b);
        assert_eq!(d.earliest(), Some(T + 20));
        // b's market was scanned before b's deadline and b was gone
        d.swept(&b.market, &[], T);
        assert_eq!(d.earliest(), Some(T + 48));
        assert_eq!(pending_order_filters(&a.market).len(), 2);
        // a's market scanned before a's deadline with a still there: kept
        d.swept(&a.market, &[(ka, a)], T + 47);
        assert_eq!(d.earliest(), Some(T + 48));
    }

    /// The subscription delivers every market's orders. One on a market this
    /// keeper does not sweep (MARKETS a subset, another USDC_MINT) never
    /// makes the loop sweep: neither recorded before the first scan (pruned
    /// after it) nor after it (not recorded). Before this, its past deadline
    /// made the loop run a full sweep every second, for good.
    #[test]
    fn deadlines_of_unswept_markets_never_trigger_a_sweep() {
        let (swept, other) = (Pubkey::new_unique(), Pubkey::new_unique());
        let d = Deadlines::default();
        let early = PendingOrderData { market: other, exec_deadline: 1_000, ..order(PendingOrderData::KIND_OPEN) };
        d.record(Pubkey::new_unique(), &early);
        assert_eq!(d.earliest(), Some(1_000));
        for _ in 0..3 {
            d.swept(&swept, &[], 900);
            d.prune_unswept();
        }
        assert_eq!(d.earliest(), None);
        assert!(!deadline_due(d.earliest(), Some(2_000)));
        // Recorded after the first scan: ignored
        d.record(Pubkey::new_unique(), &PendingOrderData { exec_deadline: 1_500, ..early });
        assert_eq!(d.earliest(), None);
        // One of the swept market's orders is recorded and triggers its sweep
        let mine = PendingOrderData { market: swept, exec_deadline: 1_800, ..early };
        let k = Pubkey::new_unique();
        d.record(k, &mine);
        assert!(!deadline_due(d.earliest(), Some(1_799)));
        assert!(deadline_due(d.earliest(), Some(1_800)));
    }

    /// An order the sweep finds but cannot cancel (a close missing its
    /// position, a pass past its cap, a failed send) leaves the book once
    /// the sweep at or after its deadline has run: the periodic sweep
    /// retries it, not a sweep every second.
    #[test]
    fn a_deadline_triggers_at_most_one_extra_sweep() {
        let m = Pubkey::new_unique();
        let d = Deadlines::default();
        let stuck = PendingOrderData { market: m, exec_deadline: T + 10, ..order(PendingOrderData::KIND_CLOSE) };
        let k = Pubkey::new_unique();
        d.record(k, &stuck);
        assert!(deadline_due(d.earliest(), Some(T + 10)));
        // The deadline's sweep finds the order still there (its position missing)
        d.swept(&m, &[(k, stuck)], T + 10);
        d.prune_unswept();
        assert_eq!(d.earliest(), None);
        assert!(!deadline_due(d.earliest(), Some(T + 11)));
        assert!(!deadline_due(None, Some(T)) && !deadline_due(Some(T), None));
    }
}
