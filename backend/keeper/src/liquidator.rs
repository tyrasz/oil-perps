use crate::ix::{self, KeeperResult};
use crate::mirror;
use crate::oracle::{fetch_liq_price, OraclePrice, OracleRejection};
use crate::state::decode_account;
pub use crate::state::{anchor_discriminator, LpPoolData, MarketData, PositionData, STATUS_OPEN};
use crate::{get_lp_pool_pda, get_market_pda, KeeperConfig};
use borsh::BorshDeserialize;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_sdk::{pubkey::Pubkey, signature::Signer};
use spl_associated_token_account::address::get_associated_token_address;
use std::{sync::Arc, time::Duration};
use tokio::time::interval;
use tracing::{info, error, warn, debug};

/// Well under the pusher's 5 s heartbeat (D56, D57 (2)), so passes do not
/// phase-lock with the pushes and spend each cycle on a nearly stale price.
pub(crate) const LIQUIDATION_CHECK_INTERVAL_SECS: u64 = 3;

/// Seconds a liquidation decided at the chain's `now` may take to land:
/// a pass skips a pinned price older than `liq_max_age_secs` minus this,
/// which the program would refuse as stale by the time it executes. The
/// pusher's heartbeat budget includes it (backend/pusher/src/policy.ts
/// `KEEPER_LIQ_AGE_GUARD_SECS`, pinned to this line by its self-test).
pub const LIQ_AGE_GUARD_SECS: i64 = 2;

/// Liquidations sent in one pass at most (the rest wait for the next pass).
pub const MAX_LIQUIDATIONS_PER_PASS: usize = 64;
/// How long a pass waits for its batch of liquidations to confirm.
const LIQUIDATION_CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);

/// `Clock::unix_timestamp` at the client's commitment: the time every session,
/// margin and funding decision on-chain uses. It trails the wall clock (by
/// ~1–1.3 s on a local validator), so deciding by wall time sends
/// `settle_position_pnl` into `MarketClosed` and `update_funding` into
/// `FundingNotDue` around session edges.
pub fn chain_now(client: &RpcClient) -> KeeperResult<i64> {
    let account = client
        .get_account_with_commitment(&solana_sdk::sysvar::clock::id(), client.commitment())?
        .value
        .ok_or("clock sysvar missing")?;
    clock_unix_timestamp(&account.data).ok_or_else(|| "clock sysvar too short".into())
}

/// `unix_timestamp` from the Clock sysvar's bincode layout (slot,
/// epoch_start_timestamp, epoch, leader_schedule_epoch, unix_timestamp).
pub fn clock_unix_timestamp(data: &[u8]) -> Option<i64> {
    Some(i64::from_le_bytes(data.get(32..40)?.try_into().ok()?))
}

pub async fn run_liquidation_keeper(client: Arc<RpcClient>, config: Arc<KeeperConfig>) {
    let every = crate::env_secs("KEEPER_LIQUIDATION_CHECK_SECS", LIQUIDATION_CHECK_INTERVAL_SECS);
    let backoff = crate::env_secs("KEEPER_ERROR_BACKOFF_SECS", crate::ERROR_BACKOFF_SECS);
    info!("Liquidation keeper started");
    info!("Checking for liquidatable positions every {} seconds", every);

    let mut check_interval = interval(Duration::from_secs(every));
    let mut consecutive_errors = 0;

    loop {
        check_interval.tick().await;

        match check_and_liquidate(&client, &config).await {
            Ok(liquidated) => {
                consecutive_errors = 0;
                if liquidated > 0 {
                    info!("Successfully liquidated {} positions", liquidated);
                }
            }
            Err(e) => {
                consecutive_errors += 1;
                error!("Liquidation check error (attempt {}): {}", consecutive_errors, e);

                if consecutive_errors >= 5 {
                    warn!("Too many consecutive errors, backing off...");
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    consecutive_errors = 0;
                }
            }
        }
    }
}

/// Fetch and decode a commodity's market, or `None` if it isn't initialized.
pub fn fetch_market(client: &RpcClient, config: &KeeperConfig, commodity: &str) -> KeeperResult<Option<(Pubkey, MarketData)>> {
    let (market_pda, _) = get_market_pda(&config.perps_program_id, &config.usdc_mint, commodity);
    let Some(account) = client.get_account_with_commitment(&market_pda, client.commitment())?.value else {
        return Ok(None);
    };
    let market = decode_market(&account.owner, &account.data, &config.perps_program_id);
    if market.is_none() && account.owner == config.perps_program_id {
        // A program-owned account at the market address that does not decode:
        // most likely a program with another Market layout (LEN 524 since D57)
        warn!("{} market {} did not decode ({} bytes); skipping", commodity, market_pda, account.data.len());
    }
    Ok(market.map(|m| (market_pda, m)))
}

/// Decode a Market account, or `None` if it isn't one: anyone can send
/// lamports to an unused market address, so check owner, size and type first.
fn decode_market(owner: &Pubkey, data: &[u8], program_id: &Pubkey) -> Option<MarketData> {
    decode_account(owner, data, program_id, "Market")
}

/// Fetch and decode a market's LP pool (`[b"lp_pool", market]`), or `None`
/// if it has none yet.
pub fn fetch_lp_pool(client: &RpcClient, program_id: &Pubkey, market: &Pubkey) -> KeeperResult<Option<LpPoolData>> {
    let pda = get_lp_pool_pda(program_id, market).0;
    let Some(account) = client.get_account_with_commitment(&pda, client.commitment())?.value else {
        return Ok(None);
    };
    Ok(decode_account(&account.owner, &account.data, program_id, "LpPool"))
}

/// Run `f` for every configured market. Errors in one market are logged and
/// don't stop the others; the call fails only if every market failed.
pub fn for_each_market<T: Default + std::ops::AddAssign>(
    client: &RpcClient,
    config: &KeeperConfig,
    mut f: impl FnMut(&str, Pubkey, MarketData) -> KeeperResult<T>,
) -> KeeperResult<T> {
    let mut total = T::default();
    let mut failures = 0;
    let mut last_error = None;
    for commodity in &config.commodities {
        let result = fetch_market(client, config, commodity).and_then(|found| match found {
            Some((pda, market)) => f(commodity, pda, market),
            None => {
                debug!("{} market not initialized, skipping", commodity);
                Ok(T::default())
            }
        });
        match result {
            Ok(v) => total += v,
            Err(e) => {
                error!("{} market: {}", commodity, e);
                failures += 1;
                last_error = Some(e);
            }
        }
    }
    match last_error {
        Some(e) if failures == config.commodities.len() => Err(e),
        _ => Ok(total),
    }
}

async fn check_and_liquidate(client: &RpcClient, config: &KeeperConfig) -> KeeperResult<u32> {
    let mut work = Vec::new();
    let found = for_each_market(client, config, |commodity, pda, market| {
        work.push((commodity.to_string(), pda, market));
        Ok(0u32)
    });
    found?;

    let mut liquidated = 0;
    for (commodity, market_pda, market_data) in work {
        match check_market(client, config, &commodity, market_pda, market_data).await {
            Ok(n) => liquidated += n,
            Err(e) => error!("{} liquidation check failed: {}", commodity, e),
        }
    }
    Ok(liquidated)
}

async fn check_market(
    client: &RpcClient,
    config: &KeeperConfig,
    commodity: &str,
    market_pda: Pubkey,
    market_data: MarketData,
) -> KeeperResult<u32> {
    debug!("Checking {} market {}", commodity, market_pda);

    // Pausing only stops new positions; the program still accepts liquidations
    // and funding updates, and skipping them would let bad debt build up.

    let now = chain_now(client)?;
    if market_data.is_settled() {
        debug!("Market is settled, no liquidations");
        return Ok(0);
    }
    if !market_data.is_in_session(now) {
        debug!("Market is outside trading hours, skipping liquidation check");
        return Ok(0);
    }
    // The pinned price liquidate reads (D57 (2)), or no pass on it
    let Some(price) = liq_price_now(client, &market_data, commodity, now)? else {
        return Ok(0);
    };
    let oracle_price = price.price;
    debug!("Current oracle price: ${:.2} (published {})", oracle_price as f64 / 1_000_000.0, price.publish_time);

    // Find all open positions
    let open_positions = fetch_open_positions(client, &config.perps_program_id, &market_pda)?;
    debug!("Found {} open positions", open_positions.len());
    let waiting = open_positions.iter().filter(|(_, p)| !p.accepts_price_published_at(price.publish_time)).count();
    if waiting > 0 {
        debug!("{} positions filled after the pinned price (published {}); they wait for a newer push", waiting, price.publish_time);
    }

    // Worst first, all sent at once and confirmed together: after a reopen gap
    // owners race the keeper to close bankrupt positions
    let mut candidates = liquidatable(&market_data, &open_positions, price, now);
    if candidates.len() > MAX_LIQUIDATIONS_PER_PASS {
        warn!("{} liquidatable positions; sending the worst {} this pass", candidates.len(), MAX_LIQUIDATIONS_PER_PASS);
        candidates.truncate(MAX_LIQUIDATIONS_PER_PASS);
    }
    if candidates.is_empty() {
        return Ok(0);
    }
    let mmr = market_data.maintenance_margin_ratio_at(now);
    let liquidator_token_account = get_associated_token_address(&config.keypair.pubkey(), &market_data.collateral_mint);
    let mut ixs = Vec::with_capacity(candidates.len());
    for (position_address, position) in &candidates {
        info!(
            "Found liquidatable position: {} (mark margin: {}%, entry margin: {}%, required: {}%)",
            position_address,
            mark_margin_ratio(position, oracle_price, market_data.cumulative_funding) as f64 / 100.0,
            calculate_margin_ratio(position, oracle_price, market_data.cumulative_funding) as f64 / 100.0,
            mmr as f64 / 100.0
        );
        ixs.push(ix::liquidate(
            &config.perps_program_id,
            &config.keypair.pubkey(),
            &position.owner,
            &market_pda,
            position_address,
            &liquidator_token_account,
            &market_data.pyth_price_feed,
        ));
    }

    let mut liquidated_count = 0;
    for ((position_address, _), result) in candidates.iter().zip(ix::send_batch(client, &config.keypair, ixs, LIQUIDATION_CONFIRM_TIMEOUT)) {
        match result {
            // After a stage-1 slice the position stays Open with a smaller
            // size; the next pass re-checks it (§16.4)
            Ok(sig) => {
                liquidated_count += 1;
                info!("Liquidation successful for position {}: {}", position_address, sig);
            }
            Err(e) => {
                let e = e.to_string();
                match classify_refusal(&e) {
                    Refusal::Race => info!("Position {} was closed or recovered before its liquidation landed; skipped", position_address),
                    Refusal::Price => warn!("Liquidation of {} refused on its price (stale, or older than its last fill); retried on a newer push: {}", position_address, e),
                    Refusal::Other => error!("Failed to liquidate position {}: {}", position_address, e),
                }
            }
        }
    }

    Ok(liquidated_count)
}

/// The pinned price liquidate and adl would read at `now` (`fetch_liq_price`,
/// D57 (2)), or `None`, with a warning, when it is too old to act on: older
/// than `liq_max_age_secs` (StaleOraclePrice now), or so close to it that a
/// transaction decided now lands on a stale price (`liq_price_usable`).
/// Either way the pusher is behind; the next pass after a push acts.
pub fn liq_price_now(client: &RpcClient, market: &MarketData, commodity: &str, now: i64) -> KeeperResult<Option<OraclePrice>> {
    let price = match fetch_liq_price(client, market, now) {
        Ok(p) => p,
        Err(e) => match e.downcast_ref::<OracleRejection>() {
            Some(r @ OracleRejection::Stale { .. }) => {
                warn!("{}: no liquidation or ADL on the pinned price: {}", commodity, r);
                return Ok(None);
            }
            _ => return Err(e),
        },
    };
    if !liq_price_usable(price.publish_time, now, market.liq_max_age()) {
        warn!(
            "{}: pinned price published at {} is {} s old at {}: within {} s of liq_max_age ({} s), no liquidation or ADL this pass",
            commodity,
            price.publish_time,
            now - price.publish_time,
            now,
            LIQ_AGE_GUARD_SECS,
            market.liq_max_age()
        );
        return Ok(None);
    }
    Ok(Some(price))
}

/// Whether a pass may act on a pinned price published at `publish_time`:
/// its age at `now` plus `LIQ_AGE_GUARD_SECS` of landing time is within
/// `max_age` (the market's `liq_max_age()`). A price published ahead of the
/// clock is young; `fetch_liq_price` has already refused one more than
/// `MAX_FUTURE_PUBLISH_SECS` ahead.
pub fn liq_price_usable(publish_time: i64, now: i64, max_age: u64) -> bool {
    now.saturating_sub(publish_time).saturating_add(LIQ_AGE_GUARD_SECS) <= max_age as i64
}

/// What a refused liquidation or ADL means for the keeper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Someone got there first: the owner (or another liquidator) closed
    /// the position, or a price move or margin top-up since the scan lifted
    /// it back over maintenance (PositionAlreadyClosed, NotLiquidatable).
    Race,
    /// The price, not the position (D57 (2)): the pinned update aged past
    /// `liq_max_age_secs` before the transaction landed (StaleOraclePrice),
    /// or the position filled at a newer update than the pinned account
    /// holds (OraclePriceBeforeFill). Transient: a later pass acts once the
    /// pusher lands a newer update.
    Price,
    /// Anything else: a real failure.
    Other,
}

pub fn classify_refusal(err: &str) -> Refusal {
    if is_liquidation_race(err) {
        Refusal::Race
    } else if ix::has_program_error(err, crate::oracle::ERR_STALE_ORACLE_PRICE)
        || ix::has_program_error(err, ix::order_errors::ERR_ORACLE_PRICE_BEFORE_FILL)
    {
        Refusal::Price
    } else {
        Refusal::Other
    }
}

/// A refusal that only means someone got there first (`Refusal::Race`).
pub fn is_liquidation_race(err: &str) -> bool {
    ix::has_program_error(err, ix::ERR_POSITION_ALREADY_CLOSED) || ix::has_program_error(err, ix::ERR_NOT_LIQUIDATABLE)
}

/// The positions `liquidate` accepts on the pinned `price` at `now` (§6.1):
/// equity on **mark** notional below the maintenance margin in force, with
/// funding cranked first as the instruction does (D40). Under D57 (2) none
/// while the price is too old to land (`liq_price_usable`), and never a
/// position whose last fill is newer than the price
/// (`accepts_price_published_at`).
pub fn liquidatable(market: &MarketData, positions: &[(Pubkey, PositionData)], price: OraclePrice, now: i64) -> Vec<(Pubkey, PositionData)> {
    if market.is_settled() || !market.is_in_session(now) || !liq_price_usable(price.publish_time, now, market.liq_max_age()) {
        return Vec::new();
    }
    let mark = price.price;
    let m = mirror::project_funding(market, mark, now);
    let mmr = m.maintenance_margin_ratio_at(now);
    let mut out: Vec<(Pubkey, PositionData)> = positions
        .iter()
        .filter(|(_, p)| p.accepts_price_published_at(price.publish_time))
        .filter(|(_, p)| p.is_liquidatable(mark, p.accrued_funding(m.cumulative_funding), mmr))
        .cloned()
        .collect();
    // Worst first: most negative equity (the largest deficit if an owner's
    // close or a further move gets there first), then the larger notional
    out.sort_by(|(ka, a), (kb, b)| {
        a.equity(mark, m.cumulative_funding)
            .cmp(&b.equity(mark, m.cumulative_funding))
            .then(b.mark_notional(mark).cmp(&a.mark_notional(mark)))
            .then(ka.cmp(kb))
    });
    out
}

/// Equity over mark notional, bps (`Position::margin_ratio_mark`, display).
fn mark_margin_ratio(position: &PositionData, mark: u64, cumulative_funding: i64) -> u32 {
    let equity = position.equity(mark, cumulative_funding);
    let n = position.mark_notional(mark);
    if equity <= 0 || n == 0 {
        return 0;
    }
    (equity as u128 * 10_000 / n).min(u32::MAX as u128) as u32
}

/// Offset of `Position::market` (after the discriminator and owner).
const POSITION_MARKET_OFFSET: usize = 8 + 32;
/// Offset of `Position::status`: 8 + 32 + 32 + 1 + 8 + 8 + 8 + 4 + 8 + 8 + 8 + 8.
const POSITION_STATUS_OFFSET: usize = 133;

/// The `getProgramAccounts` filters of `fetch_open_positions`: Position
/// accounts of `market` with status Open. Neither an `Opening` position
/// (D57: an open order's, empty until the order fills; status 3) nor a
/// `PendingOrder` (same owner and market offsets, another discriminator)
/// matches.
fn open_position_filters(market: &Pubkey) -> Vec<RpcFilterType> {
    vec![
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(0, anchor_discriminator("account", "Position").to_vec())),
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(POSITION_MARKET_OFFSET, market.to_bytes().to_vec())),
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(POSITION_STATUS_OFFSET, vec![STATUS_OPEN])),
    ]
}

/// One account the scan returned, if it is an open Position. The type and
/// status checks repeat the filters', so liquidation, ADL and settle only
/// ever get open positions whatever the node returns.
fn decode_open_position(data: &[u8]) -> Option<PositionData> {
    if data.get(..8)? != anchor_discriminator("account", "Position") {
        return None;
    }
    let position = PositionData::deserialize(&mut data.get(8..)?).ok()?;
    (position.status == STATUS_OPEN).then_some(position)
}

pub fn fetch_open_positions(client: &RpcClient, program_id: &Pubkey, market: &Pubkey) -> KeeperResult<Vec<(Pubkey, PositionData)>> {
    let config = RpcProgramAccountsConfig {
        filters: Some(open_position_filters(market)),
        account_config: RpcAccountInfoConfig {
            encoding: Some(solana_account_decoder::UiAccountEncoding::Base64),
            ..Default::default()
        },
        ..Default::default()
    };

    let accounts = client.get_program_ui_accounts_with_config(program_id, config)?;

    let mut positions = Vec::new();
    for (pubkey, account) in accounts {
        // Base64 always decodes; failing the scan otherwise is what the
        // deprecated `get_program_accounts_with_config` did.
        let data = account.data.decode().ok_or("getProgramAccounts: undecodable account data")?;
        if let Some(position) = decode_open_position(&data) {
            positions.push((pubkey, position));
        }
    }

    Ok(positions)
}

/// Margin ratio in basis points on **entry** notional (`Position::margin_ratio`),
/// kept for logging; liquidation uses mark notional (`liquidatable`).
fn calculate_margin_ratio(position: &PositionData, current_price: u64, cumulative_funding: i64) -> u32 {
    let entry = position.entry_price as i128;
    let current = current_price as i128;
    let size = position.size as i128;

    let price_diff = if position.side == 0 {
        // Long
        current - entry
    } else {
        // Short
        entry - current
    };

    let pnl = (size * price_diff) / 1_000_000;
    let funding = position.accrued_funding(cumulative_funding) as i128;
    let equity = (position.collateral as i128) + pnl + funding;

    if equity <= 0 {
        return 0;
    }

    let notional = (size * entry) / 1_000_000;
    if notional == 0 {
        return 0;
    }

    ((equity * 10000) / notional).min(u32::MAX as i128) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session;

    /// The pinned price at `price`, published at `publish_time`.
    fn at(price: u64, publish_time: i64) -> OraclePrice {
        OraclePrice { price, publish_time }
    }

    fn oil_long() -> PositionData {
        PositionData {
            side: 0,
            size: 100_000_000,        // 100 contracts
            collateral: 750_000_000,  // $750
            entry_price: 75_000_000,  // $75
            ..Default::default()
        }
    }

    #[test]
    fn discriminators_match_anchor() {
        assert_eq!(anchor_discriminator("global", "liquidate"), [223, 179, 226, 125, 48, 46, 39, 74]);
        assert_eq!(anchor_discriminator("global", "update_funding"), [224, 66, 9, 70, 75, 81, 94, 88]);
        assert_eq!(anchor_discriminator("account", "Position"), [170, 188, 143, 228, 122, 64, 247, 208]);
        assert_eq!(anchor_discriminator("account", "PendingOrder"), [37, 33, 135, 93, 153, 120, 206, 95]);
    }

    #[test]
    fn market_data_decodes_on_chain_layout() {
        // Serialize fields in perps-core's Market order and check they land in
        // the right MarketData fields.
        let mut bytes = Vec::new();
        for key in 1u8..=4 {
            bytes.extend_from_slice(&[key; 32]); // authority, collateral_mint, vault, pyth_price_feed
        }
        bytes.extend_from_slice(b"OIL\0\0\0\0\0");
        for v in [20_000u32, 500, 1_000, 5, 2, 100] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        for v in [11u64, 22, 33] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        for v in [-7i64, 1_700_000_000, 3_600] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        for v in [44u64, 55, 66] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.push(254); // bump
        bytes.push(1); // is_paused
        bytes.push(1); // session_schedule
        for v in [7_200u32, 2_000, 1_000, 150] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.extend_from_slice(&5_000_000u64.to_le_bytes()); // min_oracle_price
        bytes.extend_from_slice(&0u64.to_le_bytes()); // settlement_price
        bytes.extend_from_slice(&(-3i64).to_le_bytes()); // funding_rate
        bytes.extend_from_slice(&5_400u32.to_le_bytes()); // funding_carry_secs
        bytes.extend_from_slice(&1_800_000_000i64.to_le_bytes()); // settled_at
        bytes.extend_from_slice(&[0x92; 32]); // pyth_feed_id
        bytes.extend_from_slice(&[0x50; 32]); // oracle_program
        bytes.extend_from_slice(&[0x61; 32]); // pending_price_feed
        bytes.extend_from_slice(&[0x62; 32]); // pending_feed_id
        bytes.extend_from_slice(&1_800_864_000i64.to_le_bytes()); // pending_oracle_at
        bytes.extend_from_slice(&3u32.to_le_bytes()); // min_delay_secs
        bytes.extend_from_slice(&30u32.to_le_bytes()); // publish_window_secs
        bytes.extend_from_slice(&100_000u64.to_le_bytes()); // keeper_fee
        bytes.extend_from_slice(&15u32.to_le_bytes()); // liq_max_age_secs
        bytes.extend_from_slice(&1_799_000_000i64.to_le_bytes()); // paused_at
        for v in [77u64, 88, 99, 111] {
            bytes.extend_from_slice(&v.to_le_bytes()); // pending long/short OI, buy/sell size
        }
        bytes.push(1); // conf_adverse_fill
        bytes.extend_from_slice(&[0u8; 32]); // padding
        assert_eq!(8 + bytes.len(), 524); // Market::LEN

        let m = MarketData::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(m.vault, Pubkey::new_from_array([3; 32]));
        assert_eq!(m.pyth_price_feed, Pubkey::new_from_array([4; 32]));
        assert_eq!((m.maintenance_margin_ratio, m.initial_margin_ratio), (500, 1_000));
        assert_eq!((m.cumulative_funding, m.funding_rate), (-7, -3));
        assert_eq!((m.last_funding_time, m.funding_interval), (1_700_000_000, 3_600));
        assert_eq!(m.insurance_fund, 44);
        assert_eq!((m.bump, m.is_paused), (254, true));
        assert_eq!(m.session_schedule, 1);
        assert_eq!((m.weekend_initial_margin_ratio, m.weekend_maintenance_margin_ratio), (2_000, 1_000));
        assert_eq!((m.max_confidence_bps, m.min_oracle_price, m.settlement_price), (150, 5_000_000, 0));
        assert_eq!((m.funding_carry_secs, m.settled_at), (5_400, 1_800_000_000));
        assert_eq!((m.pyth_feed_id, m.oracle_program), ([0x92; 32], Pubkey::new_from_array([0x50; 32])));
        assert_eq!((m.pending_price_feed, m.pending_feed_id), (Pubkey::new_from_array([0x61; 32]), [0x62; 32]));
        assert_eq!(m.pending_oracle_at, 1_800_864_000);
        assert_eq!((m.min_delay_secs, m.publish_window_secs, m.keeper_fee, m.liq_max_age_secs), (3, 30, 100_000, 15));
        assert_eq!(m.paused_at, 1_799_000_000);
        assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size), (77, 88, 99, 111));
        assert!(m.conf_adverse_fill);
    }

    #[test]
    fn ignores_accounts_that_are_not_markets() {
        let program = Pubkey::new_unique();
        let mut data = anchor_discriminator("account", "Market").to_vec();
        data.extend(vec![0u8; MarketData::LEN - 8]);
        assert!(decode_market(&program, &data, &program).is_some());
        // Lamports sent to an unused market address: system-owned, empty
        assert!(decode_market(&Pubkey::default(), &[], &program).is_none());
        // Program-owned but too short, or another account type
        assert!(decode_market(&program, &data[..5], &program).is_none());
        let mut other = anchor_discriminator("account", "Position").to_vec();
        other.extend(vec![0u8; MarketData::LEN - 8]);
        assert!(decode_market(&program, &other, &program).is_none());
        // A market in the layout before D47 (LEN 298) or D57 (LEN 434) is
        // not one any more
        assert!(decode_market(&program, &data[..298], &program).is_none());
        assert!(decode_market(&program, &data[..434], &program).is_none());
        // The serialized fields end at 492; the 32 padding bytes are not read
        assert!(decode_market(&program, &data[..492], &program).is_some());
        assert!(decode_market(&program, &data[..491], &program).is_none());
    }

    #[test]
    fn markets_created_before_risk_fields_decode_as_defaults() {
        // A market created before the risk fields existed has zeros there.
        let mut bytes = vec![0u8; MarketData::LEN - 8];
        bytes[4 * 32 + 8..4 * 32 + 12].copy_from_slice(&20_000u32.to_le_bytes());
        let m = MarketData::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(m.max_leverage, 20_000);
        assert_eq!((m.session_schedule, m.settlement_price), (0, 0));
        assert!(m.is_in_session(1_794_607_200)); // always open
    }

    #[test]
    fn keeper_uses_weekend_maintenance_margin_before_close() {
        let m = MarketData {
            maintenance_margin_ratio: 500,
            session_schedule: session::SCHEDULE_CME_GLOBEX,
            pre_close_window_secs: 7_200,
            weekend_maintenance_margin_ratio: 1_000,
            ..Default::default()
        };
        let friday_close = 1_794_607_200; // 2026-11-13 17:00 ET
        assert_eq!(m.maintenance_margin_ratio_at(friday_close - 7_201), 500);
        assert_eq!(m.maintenance_margin_ratio_at(friday_close - 60), 1_000);
        assert!(!m.is_in_session(friday_close));
    }

    #[test]
    fn position_market_offset_matches_layout() {
        let market = Pubkey::new_unique();
        let p = PositionData { owner: Pubkey::new_unique(), market, ..Default::default() };
        let mut bytes = vec![0u8; 8];
        bytes.extend(borsh::to_vec(&p).unwrap());
        assert_eq!(&bytes[POSITION_MARKET_OFFSET..POSITION_MARKET_OFFSET + 32], market.as_ref());
    }

    /// D57: the position scan (filters and decode) returns Open positions
    /// only. An open order's `Opening` position (status 3, nothing in it
    /// yet) and the `PendingOrder` itself (same owner and market offsets)
    /// never reach the liquidator, ADL or settle.
    #[test]
    fn open_position_scan_skips_opening_positions_and_orders() {
        use crate::state::{PendingOrderData, STATUS_OPENING};
        let market = Pubkey::new_unique();
        let account = |market: Pubkey, status: u8| {
            let p = PositionData { owner: Pubkey::new_unique(), market, status, ..oil_long() };
            let mut b = anchor_discriminator("account", "Position").to_vec();
            b.extend(borsh::to_vec(&p).unwrap());
            b.extend([0u8; 8]); // padding: Position::LEN = 168
            assert_eq!(b.len(), 168);
            (b, p)
        };
        let filters = open_position_filters(&market);
        let matches = |data: &[u8]| {
            filters.iter().all(|f| match f {
                RpcFilterType::Memcmp(m) => m.bytes_match(data),
                _ => unreachable!("memcmp filters only"),
            })
        };

        let (open, p) = account(market, STATUS_OPEN);
        assert!(matches(&open));
        assert_eq!(decode_open_position(&open), Some(p));

        // Opening, Closed and Liquidated: neither the filters nor the decode
        for status in [STATUS_OPENING, 1, 2] {
            let (data, _) = account(market, status);
            assert_eq!(data[POSITION_STATUS_OFFSET], status);
            assert!(!matches(&data), "status {}", status);
            assert_eq!(decode_open_position(&data), None, "status {}", status);
        }

        // An order on the same market whose byte 133 (inside its feed id)
        // is 0, as an Open status would be: the discriminator differs
        let order = PendingOrderData { owner: Pubkey::new_unique(), market, ..Default::default() };
        let mut data = PendingOrderData::DISCRIMINATOR.to_vec();
        data.extend(borsh::to_vec(&order).unwrap());
        assert_eq!(&data[POSITION_MARKET_OFFSET..POSITION_MARKET_OFFSET + 32], market.as_ref());
        assert_eq!(data[POSITION_STATUS_OFFSET], STATUS_OPEN);
        assert!(!matches(&data));
        assert_eq!(decode_open_position(&data), None);

        // Another market's open position; truncated data
        assert!(!matches(&account(Pubkey::new_unique(), STATUS_OPEN).0));
        assert_eq!(decode_open_position(&open[..159]), None);
        assert_eq!(decode_open_position(&open[..8]), None);
    }

    /// After a reopen gap the keeper sends the worst positions first (it used
    /// to go in RPC/pubkey order and lose the bankrupt ones to their owners).
    #[test]
    fn liquidatable_is_worst_first() {
        let m = MarketData { maintenance_margin_ratio: 500, funding_interval: 3_600, last_funding_time: 1_000, ..Default::default() };
        let long = |size: u64, collateral: u64| PositionData { side: 0, size, collateral, entry_price: 75_000_000, opened_price: 75_000_000, ..Default::default() };
        // At $70 each 100 contracts lose $500: equity +$100, −$300, −$100,
        // and 200 contracts with $900: −$100 on twice the notional
        let a = (Pubkey::new_from_array([1; 32]), long(100_000_000, 600_000_000));
        let b = (Pubkey::new_from_array([2; 32]), long(100_000_000, 200_000_000));
        let c = (Pubkey::new_from_array([3; 32]), long(100_000_000, 400_000_000));
        let d = (Pubkey::new_from_array([4; 32]), long(200_000_000, 900_000_000));
        let healthy = (Pubkey::new_from_array([5; 32]), long(100_000_000, 5_000_000_000));
        let order: Vec<Pubkey> = liquidatable(&m, &[a.clone(), b.clone(), c.clone(), d.clone(), healthy], at(70_000_000, 1_000), 1_000).into_iter().map(|x| x.0).collect();
        // −$300 first; the two −$100 ones larger notional first; +$100 last
        assert_eq!(order, vec![b.0, d.0, c.0, a.0]);
    }

    #[test]
    fn liquidation_races_are_not_errors() {
        assert!(is_liquidation_race("RPC response error -32002: Transaction simulation failed: Error processing Instruction 0: custom program error: 0x177c; 5 log messages"));
        assert!(is_liquidation_race("5Kx..: Error processing Instruction 0: custom program error: 0x1777"));
        // MarketClosed (0x178b), StaleOraclePrice (0x1779) and transport errors are not races
        assert!(!is_liquidation_race("Error processing Instruction 0: custom program error: 0x178b"));
        assert!(!is_liquidation_race("Error processing Instruction 0: custom program error: 0x1779"));
        assert!(!is_liquidation_race("error sending request for url (http://127.0.0.1:8899/)"));
    }

    /// D57 (2): a refusal on the price (StaleOraclePrice 6009 = 0x1779,
    /// OraclePriceBeforeFill 6108 = 0x17dc) is transient: the pusher's next
    /// update lifts it. Races stay races; MarketClosed and transport errors
    /// stay failures.
    #[test]
    fn price_refusals_are_transient() {
        let err = |code: u32| format!("Transaction simulation failed: Error processing Instruction 0: custom program error: {:#x}", code);
        assert_eq!(err(6108), "Transaction simulation failed: Error processing Instruction 0: custom program error: 0x17dc");
        assert_eq!(classify_refusal(&err(6009)), Refusal::Price);
        assert_eq!(classify_refusal(&err(6108)), Refusal::Price);
        assert_eq!(classify_refusal("Program log: AnchorError occurred. Error Code: OraclePriceBeforeFill. Error Number: 6108. Error Message: x"), Refusal::Price);
        assert_eq!(classify_refusal(&err(6012)), Refusal::Race);
        assert_eq!(classify_refusal(&err(6007)), Refusal::Race);
        assert_eq!(classify_refusal(&err(0x178b)), Refusal::Other);
        assert_eq!(classify_refusal("error sending request for url (http://127.0.0.1:8899/)"), Refusal::Other);
    }

    /// D57 (2): a pass acts on a pinned price only while it is at least
    /// `LIQ_AGE_GUARD_SECS` younger than `liq_max_age_secs`, and never on a
    /// position whose last fill is newer than the price, however far
    /// underwater; the rest keep their worst-first order.
    #[test]
    fn liquidatable_respects_last_fill_and_age_guard() {
        let m = MarketData { maintenance_margin_ratio: 500, funding_interval: 3_600, last_funding_time: 1_000, ..Default::default() };
        assert_eq!(m.liq_max_age(), 15);
        let long = |collateral: u64, last_fill: i64| PositionData {
            side: 0,
            size: 100_000_000,
            collateral,
            entry_price: 75_000_000,
            opened_price: 75_000_000,
            last_fill_publish_time: last_fill,
            ..Default::default()
        };
        // At $70: equity −$300, −$100, +$100 and −$200 (filled at 1_001)
        let a = (Pubkey::new_from_array([1; 32]), long(200_000_000, 0));
        let b = (Pubkey::new_from_array([2; 32]), long(400_000_000, 990));
        let c = (Pubkey::new_from_array([3; 32]), long(600_000_000, 1_000));
        let d = (Pubkey::new_from_array([4; 32]), long(300_000_000, 1_001));
        let all = [a.clone(), b.clone(), c.clone(), d.clone()];
        let keys = |price: OraclePrice, now: i64| liquidatable(&m, &all, price, now).into_iter().map(|x| x.0).collect::<Vec<_>>();
        // Published at 1_000: d filled after it and waits; a, b, c in order
        assert_eq!(keys(at(70_000_000, 1_000), 1_000), vec![a.0, b.0, c.0]);
        // At the fill: d too, worst after a
        assert_eq!(keys(at(70_000_000, 1_001), 1_001), vec![a.0, d.0, b.0, c.0]);
        // 13 s old: 13 + 2 = 15 still lands; 14 s old does not, so no pass
        assert_eq!(keys(at(70_000_000, 1_000), 1_013).len(), 3);
        assert!(keys(at(70_000_000, 1_000), 1_014).is_empty());
        // A market's own bound
        let m30 = MarketData { liq_max_age_secs: 30, ..m.clone() };
        assert_eq!(liquidatable(&m30, &all, at(70_000_000, 1_000), 1_028).len(), 3);
        assert!(liquidatable(&m30, &all, at(70_000_000, 1_000), 1_029).is_empty());
        // Published ahead of the clock (the program allows 60 s): young
        assert!(liq_price_usable(1_060, 1_000, 15));
        assert!(liq_price_usable(1_000, 1_013, 15) && !liq_price_usable(1_000, 1_014, 15));
    }

    #[test]
    fn reads_the_clock_sysvar_timestamp() {
        let clock = solana_sdk::clock::Clock { slot: 9, epoch_start_timestamp: 1, epoch: 2, leader_schedule_epoch: 3, unix_timestamp: 1_795_606_965 };
        let data = solana_sdk::account::create_account_for_test(&clock).data;
        assert_eq!(clock_unix_timestamp(&data), Some(1_795_606_965));
        assert_eq!(clock_unix_timestamp(&data[..39]), None);
    }

    /// Settles and funding cranks skip the seconds before a close (they
    /// land a slot later and would fail MarketClosed there).
    #[test]
    fn session_guard_skips_the_seconds_before_a_close() {
        let m = MarketData { session_schedule: session::SCHEDULE_TEST_HOURLY, ..Default::default() };
        let week = 1_795_604_400; // a multiple of 3_600: c = 0
        assert!(m.is_in_session_for(week + 747, 2));
        assert!(!m.is_in_session_for(week + 748, 2)); // the 750 s daily break
        assert!(!m.is_in_session_for(week + 2_999, 2)); // the weekend at 3_000
        assert!(m.is_in_session_for(week + 810, 2)); // the break is over
        assert!(!m.is_in_session_for(week + 809, 2));
        let cme = MarketData { session_schedule: session::SCHEDULE_CME_GLOBEX, ..Default::default() };
        let friday_close = 1_794_607_200;
        assert!(cme.is_in_session_for(friday_close - 3, 2));
        assert!(!cme.is_in_session_for(friday_close - 1, 2));
    }

    #[test]
    fn margin_ratio_matches_program() {
        // $750 on $7,500 entry notional = 10%
        assert_eq!(calculate_margin_ratio(&oil_long(), 75_000_000, 0), 1_000);
        // $4 drop: $350 equity = 4.66%
        assert_eq!(calculate_margin_ratio(&oil_long(), 71_000_000, 0), 466);
    }

    #[test]
    fn margin_ratio_counts_unpaid_funding() {
        // $0.3975 per contract (0.53% of $75) on 100 contracts = $39.75 owed by the long
        assert_eq!(oil_long().accrued_funding(397_500), -39_750_000);
        assert_eq!(calculate_margin_ratio(&oil_long(), 75_000_000, 397_500), 947);
    }

    /// §6.1: the keeper liquidates on mark notional with the MMR in force,
    /// and counts the funding the instruction cranks first (D40).
    #[test]
    fn liquidatable_uses_mark_notional_and_projected_funding() {
        let m = MarketData { maintenance_margin_ratio: 500, funding_interval: 3_600, last_funding_time: 1_000, ..Default::default() };
        let short = PositionData { side: 1, size: 100_000_000, collateral: 750_000_000, entry_price: 75_000_000, opened_price: 75_000_000, ..Default::default() };
        let positions = vec![(Pubkey::new_unique(), short.clone())];
        // Published at the scan's clock
        let fresh = |mark: u64, now: i64| at(mark, now);
        // $78.60: E = $390 < 5% of $7,860, though 5.2% of the entry notional
        assert!(calculate_margin_ratio(&short, 78_600_000, 0) > 500);
        assert_eq!(liquidatable(&m, &positions, fresh(78_600_000, 1_000), 1_000).len(), 1);
        assert!(liquidatable(&m, &positions, fresh(78_500_000, 1_000), 1_000).is_empty());
        // At $78.50 (E $400 vs $392.50) the periods the instruction cranks
        // first push it over. Shorts pay when net short: OI all short, rate
        // −100 (−0.01%) at $78.50 is $0.785 on 100 contracts per period: nine
        // periods leave $392.935, ten $392.15
        let m2 = MarketData { short_open_interest: 100_000_000, ..m.clone() };
        let (t9, t10) = (1_000 + 9 * 3_600, 1_000 + 10 * 3_600);
        assert!(liquidatable(&m2, &positions, fresh(78_500_000, t9), t9).is_empty());
        assert_eq!(liquidatable(&m2, &positions, fresh(78_500_000, t10), t10).len(), 1);
        // Settled or closed: never
        let s = MarketData { settlement_price: 1, ..m.clone() };
        assert!(liquidatable(&s, &positions, fresh(78_600_000, 1_000), 1_000).is_empty());
        let closed = MarketData { session_schedule: session::SCHEDULE_CME_GLOBEX, ..m };
        assert!(liquidatable(&closed, &positions, fresh(78_600_000, 1_794_607_200), 1_794_607_200).is_empty());
        assert_eq!(mark_margin_ratio(&short, 78_600_000, 0), 496);
    }
}
