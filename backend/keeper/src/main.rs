use solana_client::rpc_client::RpcClient;
use solana_commitment_config::CommitmentConfig;
use solana_sdk::{
    pubkey::Pubkey,
    signature::{Keypair, Signer},
};
use std::{str::FromStr, sync::Arc};
use tracing::{info, error};

mod adl;
mod funding;
mod ix;
mod liquidator;
mod mirror;
mod oracle;
mod orders;
mod settle;
mod state;
#[cfg(test)]
mod testkit;
// Compiled from the program's sources so the keeper makes the same decisions.
// All four are dependency-free (docs/lp-pool.md §2.7, D29, D47). They build
// with the platform-tools' Rust on-chain, so newer clippy lints are allowed here.
#[allow(dead_code, clippy::unnecessary_map_or)]
#[path = "../../../programs/perps-core/src/session.rs"]
mod session;
#[allow(dead_code)]
#[path = "../../../programs/perps-core/src/price.rs"]
mod price;
#[allow(dead_code, clippy::manual_is_multiple_of)]
#[path = "../../../programs/perps-core/src/pool_math.rs"]
mod pool_math;
// perps-core's Pyth Solana Receiver `PriceUpdateV2` reader (D47); `oracle`
// applies the checks of perps-core's `oracle::read_price` with it.
#[allow(dead_code)]
#[path = "../../../programs/perps-core/src/pyth_receiver.rs"]
mod pyth_receiver;

// Program configuration
pub struct KeeperConfig {
    pub rpc_url: String,
    pub perps_program_id: Pubkey,
    pub usdc_mint: Pubkey,
    /// Commodities to keep, one market each (MARKETS env, comma-separated).
    pub commodities: Vec<String>,
    pub keypair: Keypair,
    /// Websocket endpoint (SOLANA_WS_URL): the cancel sweep subscribes to
    /// pending orders there, to cancel at each deadline instead of at its
    /// next period. None: polling only.
    pub ws_url: Option<String>,
    /// Compute-unit price bid by every transaction, micro-lamports
    /// (KEEPER_PRIORITY_FEE; 0 = none).
    pub priority_fee: u64,
    /// An error is logged while the fee payer holds less (KEEPER_MIN_BALANCE_SOL).
    pub min_balance_lamports: u64,
}

/// KEEPER_MIN_BALANCE_SOL's default: about a day of liquidation, ADL,
/// settle and cancel fees at a moderate priority fee, as the pusher's
/// MIN_BALANCE_SOL (docs/pusher.md#configuration). It was 0.01 SOL, which is
/// a few hundred transactions.
pub const DEFAULT_MIN_BALANCE_SOL: f64 = 0.5;

/// `SOL` as lamports, for KEEPER_MIN_BALANCE_SOL; None if not a non-negative number.
pub fn sol_to_lamports(sol: &str) -> Option<u64> {
    let v: f64 = sol.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| (v * 1e9).round() as u64)
}

pub const DEFAULT_MARKETS: &str = "OIL,GOLD,SILVER,NATGAS,COPPER";

/// SOLANA_RPC_URL, which has no default: the keeper sends transactions (its
/// cancel sweep is on by default), so it sends only to the cluster it is
/// told, never to a public one by default.
pub fn rpc_url_from(value: Option<&str>) -> Result<String, String> {
    match value.map(str::trim) {
        Some(v) if !v.is_empty() => Ok(v.to_string()),
        _ => Err("Set SOLANA_RPC_URL to the cluster the keeper sends to (http://127.0.0.1:8899 for a local validator)".to_string()),
    }
}

/// An RPC or websocket URL as it may be logged: scheme, host and port only.
/// Providers commonly put the API key in the path or the query string (or
/// credentials before the host), so none of those is ever printed.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return "(unparsable URL)".to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if scheme.is_empty() || host.is_empty() {
        return "(unparsable URL)".to_string();
    }
    format!("{}://{}", scheme, host)
}

/// Seconds before a session close in which the keeper sends no settle or
/// funding crank: decided at the chain's clock, the transaction lands a slot
/// (or a few) later, after the close (`MarketClosed`).
pub const SESSION_EDGE_GUARD_SECS: i64 = 2;

/// The liquidation, ADL and pool loops' wait after a failed pass
/// (KEEPER_ERROR_BACKOFF_SECS); the funding loop's is
/// `funding::FUNDING_ERROR_BACKOFF_SECS`.
pub const ERROR_BACKOFF_SECS: u64 = 60;

/// A positive number of seconds from env var `name`, else `default`. The poll
/// intervals and back-offs are tuned for CME hours; a localnet run on the
/// one-hour test week (docs/localnet.md) sets them shorter.
pub fn env_secs(name: &str, default: u64) -> u64 {
    parse_secs(std::env::var(name).ok().as_deref(), default)
}

pub fn parse_secs(value: Option<&str>, default: u64) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&v| v > 0).unwrap_or(default)
}

pub fn parse_markets(s: &str) -> Vec<String> {
    s.split(',')
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| !c.is_empty())
        .collect()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("oil_perps_keeper=info".parse().unwrap()),
        )
        .init();

    dotenvy::dotenv().ok();

    // Load configuration
    let rpc_url = rpc_url_from(std::env::var("SOLANA_RPC_URL").ok().as_deref())?;

    let keypair_path = std::env::var("KEEPER_KEYPAIR")
        .unwrap_or_else(|_| shellexpand::tilde("~/.config/solana/id.json").to_string());

    let perps_program_id = std::env::var("PERPS_PROGRAM_ID")
        .unwrap_or_else(|_| "Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS".to_string()); // perps-core declare_id!

    let usdc_mint = std::env::var("USDC_MINT")
        .unwrap_or_else(|_| "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU".to_string());

    let commodities = parse_markets(&std::env::var("MARKETS").unwrap_or_else(|_| DEFAULT_MARKETS.to_string()));

    let ws_url = std::env::var("SOLANA_WS_URL").ok().filter(|s| !s.trim().is_empty());
    let priority_fee = match std::env::var("KEEPER_PRIORITY_FEE") {
        Ok(v) if !v.trim().is_empty() => v.trim().parse::<u64>().map_err(|_| format!("KEEPER_PRIORITY_FEE is not a whole number of micro-lamports: {}", v))?,
        _ => 0,
    };
    let min_balance_lamports = match std::env::var("KEEPER_MIN_BALANCE_SOL") {
        Ok(v) if !v.trim().is_empty() => sol_to_lamports(&v).ok_or_else(|| format!("KEEPER_MIN_BALANCE_SOL is not a number of SOL: {}", v))?,
        _ => sol_to_lamports(&DEFAULT_MIN_BALANCE_SOL.to_string()).unwrap(),
    };
    let cancel_sweep = std::env::var("KEEPER_CANCEL_SWEEP").map(|v| v.trim() != "0").unwrap_or(true);
    ix::set_priority_fee(priority_fee);

    info!("========================================");
    info!("   Oil Perps Keeper Bot Starting");
    info!("========================================");
    info!("RPC URL: {}", redact_url(&rpc_url));
    info!("Program ID: {}", perps_program_id);
    info!("Markets: {}", commodities.join(", "));
    info!("Websocket: {}", ws_url.as_deref().map(redact_url).unwrap_or_else(|| "none (the cancel sweep polls)".to_string()));
    info!("Priority fee: {} micro-lamports/CU; low-balance line {} SOL", priority_fee, min_balance_lamports as f64 / 1e9);

    let client = Arc::new(RpcClient::new_with_commitment(
        rpc_url.clone(),
        CommitmentConfig::confirmed(),
    ));

    let keypair = load_keypair(&keypair_path)?;
    info!("Keeper wallet: {}", keypair.pubkey());

    // Check wallet balance
    let balance = client.get_balance(&keypair.pubkey())?;
    info!("Wallet balance: {} SOL", balance as f64 / 1_000_000_000.0);

    if balance < min_balance_lamports {
        error!("Low SOL balance: below KEEPER_MIN_BALANCE_SOL ({} SOL). Fund the keeper wallet.", min_balance_lamports as f64 / 1e9);
    }

    let config = KeeperConfig {
        rpc_url,
        perps_program_id: Pubkey::from_str(&perps_program_id)?,
        usdc_mint: Pubkey::from_str(&usdc_mint)?,
        commodities,
        keypair,
        ws_url,
        priority_fee,
        min_balance_lamports,
    };

    let config = Arc::new(config);

    // Run keeper tasks concurrently
    let funding_client = client.clone();
    let funding_config = config.clone();
    let liquidator_client = client.clone();
    let liquidator_config = config.clone();
    let adl_client = client.clone();
    let adl_config = config.clone();
    let pool_client = client.clone();
    let pool_config = config.clone();
    let cancel_client = client.clone();
    let cancel_config = config.clone();

    info!("Starting keeper services...");

    let funding_handle = tokio::spawn(async move {
        funding::run_funding_keeper(funding_client, funding_config).await;
    });

    let liquidator_handle = tokio::spawn(async move {
        liquidator::run_liquidation_keeper(liquidator_client, liquidator_config).await;
    });

    // ADL and bad-debt write-off (docs/lp-pool.md §7, §16.4)
    let adl_handle = tokio::spawn(async move {
        adl::run_adl_keeper(adl_client, adl_config).await;
    });

    // settle_position_pnl, settled-market closes and insurance sweeps (§6.6, §10)
    let pool_handle = tokio::spawn(async move {
        settle::run_pool_keeper(pool_client, pool_config).await;
    });

    // Backstop for delayed orders: cancel what nobody can execute any more
    // (orders.rs; the executor is backend/pusher's, D57 (7)). Off with
    // KEEPER_CANCEL_SWEEP=0, e.g. where another process owns the cancels.
    let cancel_handle = tokio::spawn(async move {
        if cancel_sweep {
            orders::run_cancel_sweep(cancel_client, cancel_config).await;
        } else {
            info!("Cancel sweep off (KEEPER_CANCEL_SWEEP=0)");
            std::future::pending::<()>().await;
        }
    });

    // Run until any task exits
    tokio::select! {
        result = funding_handle => {
            error!("Funding keeper exited: {:?}", result);
        }
        result = liquidator_handle => {
            error!("Liquidation keeper exited: {:?}", result);
        }
        result = adl_handle => {
            error!("ADL keeper exited: {:?}", result);
        }
        result = pool_handle => {
            error!("Pool keeper exited: {:?}", result);
        }
        result = cancel_handle => {
            error!("Cancel sweep exited: {:?}", result);
        }
    }

    Ok(())
}

fn load_keypair(path: &str) -> Result<Keypair, Box<dyn std::error::Error>> {
    let keypair_data = std::fs::read_to_string(path)?;
    let bytes: Vec<u8> = serde_json::from_str(&keypair_data)?;
    // solana-keypair 3 also checks the public half against the secret key.
    Ok(Keypair::try_from(bytes.as_slice())?)
}

// Helpers to derive PDAs (must match the seeds in programs/perps-core)

/// One market per (collateral mint, commodity), e.g. "OIL".
pub fn get_market_pda(program_id: &Pubkey, collateral_mint: &Pubkey, commodity: &str) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"market", collateral_mint.as_ref(), commodity.as_bytes()],
        program_id,
    )
}

pub fn get_vault_pda(program_id: &Pubkey, market: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"vault", market.as_ref()],
        program_id,
    )
}

pub fn get_vault_token_pda(program_id: &Pubkey, market: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"vault_token", market.as_ref()],
        program_id,
    )
}

/// The market's LP pool (docs/lp-pool.md §1.2).
pub fn get_lp_pool_pda(program_id: &Pubkey, market: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[b"lp_pool", market.as_ref()], program_id)
}

/// User accounts are per market.
pub fn get_user_account_pda(program_id: &Pubkey, owner: &Pubkey, market: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"user", owner.as_ref(), market.as_ref()],
        program_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_commodity_has_its_own_market_and_user_accounts() {
        let program = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let markets: Vec<_> = parse_markets(DEFAULT_MARKETS)
            .iter()
            .map(|c| get_market_pda(&program, &mint, c).0)
            .collect();
        let unique: std::collections::HashSet<_> = markets.iter().collect();
        assert_eq!(unique.len(), 5);

        let users: std::collections::HashSet<_> =
            markets.iter().map(|m| get_user_account_pda(&program, &owner, m).0).collect();
        assert_eq!(users.len(), 5);
    }

    /// docs/localnet.md lists each poll interval and back-off as `NAME`
    /// (default; localnet value): the defaults are the code's, and the
    /// localnet values scripts/localnet/up.sh's.
    #[test]
    fn documented_intervals_match_the_code_and_the_localnet_script() {
        let doc = include_str!("../../../docs/localnet.md").split_whitespace().collect::<Vec<_>>().join(" ");
        let up = include_str!("../../../scripts/localnet/up.sh");
        let cases = [
            ("KEEPER_FUNDING_CHECK_SECS", funding::FUNDING_CHECK_INTERVAL_SECS.to_string()),
            ("KEEPER_LIQUIDATION_CHECK_SECS", liquidator::LIQUIDATION_CHECK_INTERVAL_SECS.to_string()),
            ("KEEPER_ADL_CHECK_SECS", adl::ADL_CHECK_INTERVAL_SECS.to_string()),
            ("KEEPER_POOL_CHECK_SECS", settle::POOL_CHECK_INTERVAL_SECS.to_string()),
            ("KEEPER_ERROR_BACKOFF_SECS", format!("{}/{}", ERROR_BACKOFF_SECS, funding::FUNDING_ERROR_BACKOFF_SECS)),
            ("KEEPER_SETTLE_PERIOD_SECS", settle::SETTLE_PERIOD_SECS.to_string()),
        ];
        for (name, default) in cases {
            let key = format!("`{}` (", name);
            let at = doc.find(&key).unwrap_or_else(|| panic!("{} is not in docs/localnet.md", name));
            let rest = &doc[at + key.len()..];
            let (documented, localnet) = rest[..rest.find(')').unwrap()].split_once(';').unwrap();
            assert_eq!(documented.trim(), default, "{}'s default in docs/localnet.md", name);
            let localnet = localnet.trim().trim_start_matches("localnet").trim();
            assert!(
                up.contains(&format!("{name}=\"${{{name}:-{localnet}}}\"")),
                "{}'s localnet value {} is not scripts/localnet/up.sh's",
                name,
                localnet
            );
        }
    }

    #[test]
    fn addresses_match_program_derivation() {
        // Same values are pinned in perps-core (state/market.rs) and the frontend.
        let program = Pubkey::from_str("Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS").unwrap();
        let mint = Pubkey::from_str("4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU").unwrap();
        let (oil, _) = get_market_pda(&program, &mint, "OIL");
        assert_eq!(oil.to_string(), "6Chy7k9ArMFQamqogr5jsYVoRTbnP9TaCxvDqRV6ntD9");
        let owner = Pubkey::from_str("11111111111111111111111111111112").unwrap();
        assert_eq!(
            get_user_account_pda(&program, &owner, &oil).0.to_string(),
            "4NBuxBaDE8SpGFiytjqTmkYqkyc628SAsGxrc51jkHso"
        );
    }

    #[test]
    fn parses_interval_overrides() {
        assert_eq!(parse_secs(None, 60), 60);
        assert_eq!(parse_secs(Some(" 5 "), 60), 5);
        assert_eq!(parse_secs(Some("0"), 60), 60);
        assert_eq!(parse_secs(Some("soon"), 60), 60);
    }

    #[test]
    fn parses_balance_lines() {
        assert_eq!(sol_to_lamports("0.5"), Some(500_000_000));
        assert_eq!(sol_to_lamports(" 2 "), Some(2_000_000_000));
        assert_eq!(sol_to_lamports(&DEFAULT_MIN_BALANCE_SOL.to_string()), Some(500_000_000));
        assert_eq!(sol_to_lamports("-1"), None);
        assert_eq!(sol_to_lamports("lots"), None);
        // Raised from the 0.01 SOL the keeper warned at before
        assert!(sol_to_lamports(&DEFAULT_MIN_BALANCE_SOL.to_string()).unwrap() > 10_000_000);
    }

    /// No default cluster: a keeper started without SOLANA_RPC_URL refuses
    /// to start rather than send to devnet (or anywhere else) by default.
    #[test]
    fn the_rpc_url_is_required() {
        assert!(rpc_url_from(None).unwrap_err().contains("SOLANA_RPC_URL"));
        assert!(rpc_url_from(Some("  ")).is_err());
        assert_eq!(rpc_url_from(Some(" http://127.0.0.1:8899 ")).unwrap(), "http://127.0.0.1:8899");
    }

    /// Logged URLs keep the scheme, host and port: an API key in the path,
    /// the query or the credentials never reaches the logs.
    #[test]
    fn urls_are_logged_without_their_keys() {
        assert_eq!(redact_url("https://mainnet.example-rpc.com/?api-key=SECRET"), "https://mainnet.example-rpc.com");
        assert_eq!(redact_url("wss://x.example.pro/SECRET/"), "wss://x.example.pro");
        assert_eq!(redact_url("https://user:SECRET@rpc.example:8443/v1#x"), "https://rpc.example:8443");
        assert_eq!(redact_url("http://127.0.0.1:8899"), "http://127.0.0.1:8899");
        assert_eq!(redact_url("SECRET"), "(unparsable URL)");
        assert_eq!(redact_url("https:///SECRET"), "(unparsable URL)");
    }

    #[test]
    fn parses_market_list() {
        assert_eq!(parse_markets(" oil, GOLD ,,natgas "), vec!["OIL", "GOLD", "NATGAS"]);
    }
}
