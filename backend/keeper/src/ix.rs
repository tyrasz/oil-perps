//! perps-core instructions the keeper sends. Account order follows the
//! `#[derive(Accounts)]` structs in programs/perps-core/src/instructions
//! (and target/idl/perps_core.json once generated).

use crate::state::{anchor_discriminator, PendingOrderData};
use crate::{get_lp_pool_pda, get_user_account_pda, get_vault_pda, get_vault_token_pda};
use solana_client::rpc_client::RpcClient;
use solana_sdk::{
    hash::Hash,
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::{Keypair, Signature, Signer},
    transaction::Transaction,
};
use std::sync::atomic::{AtomicU64, Ordering};

pub type KeeperResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// `PerpsError::PoolCashInsufficient` (Anchor custom error 6057 = 0x17a9).
pub const ERR_POOL_CASH_INSUFFICIENT: u32 = 6057;
/// `PerpsError::NotLiquidatable` (6007 = 0x1777).
pub const ERR_NOT_LIQUIDATABLE: u32 = 6007;
/// `PerpsError::PositionAlreadyClosed` (6012 = 0x177c).
pub const ERR_POSITION_ALREADY_CLOSED: u32 = 6012;
/// `PerpsError::NothingToSettle` (6072) and `SettleWouldBankrupt` (6073).
pub const ERR_NOTHING_TO_SETTLE: u32 = 6072;
pub const ERR_SETTLE_WOULD_BANKRUPT: u32 = 6073;
/// `PerpsError::FundingNotDue` (6082 = 0x17c2).
pub const ERR_FUNDING_NOT_DUE: u32 = 6082;

/// Anchor's `AccountNotInitialized` (3012 = 0xbc4): an account the
/// instruction needs is gone. For a cancel it is the order, which an
/// executor or the owner resolved first.
pub const ERR_ACCOUNT_NOT_INITIALIZED: u32 = 3012;

/// `PerpsError` codes of the delayed orders (docs/lp-pool.md D57), appended
/// after `OracleChangeTimelocked` (6096) so every earlier code stays put.
/// `error_codes_match_errors_rs` pins them against errors.rs. The
/// liquidator's refusal classifier matches `OraclePriceBeforeFill`; the
/// cancel sweep (orders.rs) matches `BeforeExecDeadline`.
#[allow(dead_code)]
pub mod order_errors {
    pub const ERR_ORDER_NOT_READY: u32 = 6097;
    pub const ERR_PAST_EXEC_DEADLINE: u32 = 6098;
    pub const ERR_BEFORE_EXEC_DEADLINE: u32 = 6099;
    pub const ERR_PRICE_OUTSIDE_ORDER_WINDOW: u32 = 6100;
    pub const ERR_CLOSE_PENDING: u32 = 6101;
    pub const ERR_CLOCK_BEHIND_FEED: u32 = 6102;
    pub const ERR_PRICE_BOUND_REQUIRED: u32 = 6103;
    pub const ERR_ORDER_NONCE_MISMATCH: u32 = 6104;
    pub const ERR_MAX_COLLATERAL_EXCEEDED: u32 = 6105;
    pub const ERR_POSITION_NOT_OPEN: u32 = 6106;
    pub const ERR_REFERRAL_ACCOUNTS_REQUIRED: u32 = 6107;
    pub const ERR_ORACLE_PRICE_BEFORE_FILL: u32 = 6108;
    pub const ERR_WITHDRAWAL_CLAIM_PENDING: u32 = 6109;
    pub const ERR_LP_ORDER_REQUIRED: u32 = 6110;
    pub const ERR_INVALID_ORDER_PARAMS: u32 = 6111;
    pub const ERR_POOL_PARAMS_CHANGE_PENDING: u32 = 6112;
    pub const ERR_ORACLE_CHANGE_PENDING: u32 = 6113;
}

/// A settle refused only because the position changed since the scan: the
/// owner closed it, the price moved it back to a profit, or the loss grew
/// past its collateral (the liquidator's job now).
pub fn is_settle_race(err: &str) -> bool {
    [ERR_POSITION_ALREADY_CLOSED, ERR_NOTHING_TO_SETTLE, ERR_SETTLE_WOULD_BANKRUPT].iter().any(|&c| has_program_error(err, c))
}

/// Whether an RPC error (simulation or confirmation) carries custom program
/// error `code`; matches both the "custom program error: 0x.." text and the
/// "Error Number: N" log line Anchor prints.
pub fn has_program_error(err: &str, code: u32) -> bool {
    err.contains(&format!("custom program error: {:#x}", code)) || err.contains(&format!("Error Number: {}.", code))
}

pub fn config_pda(program_id: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"config"], program_id).0
}

/// `update_funding()`: keeper, market, pyth.
pub fn update_funding(program_id: &Pubkey, keeper: &Pubkey, market: &Pubkey, pyth: &Pubkey) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new(*keeper, true),
            AccountMeta::new(*market, false),
            AccountMeta::new_readonly(*pyth, false),
        ],
        data: anchor_discriminator("global", "update_funding").to_vec(),
    }
}

/// `liquidate()` (§4.6): 11 accounts, `lp_pool` last.
#[allow(clippy::too_many_arguments)]
pub fn liquidate(
    program_id: &Pubkey,
    liquidator: &Pubkey,
    owner: &Pubkey,
    market: &Pubkey,
    position: &Pubkey,
    liquidator_token_account: &Pubkey,
    pyth: &Pubkey,
) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new(*liquidator, true),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new(get_user_account_pda(program_id, owner, market).0, false),
            AccountMeta::new(*market, false),
            AccountMeta::new(*position, false),
            AccountMeta::new(get_vault_pda(program_id, market).0, false),
            AccountMeta::new(get_vault_token_pda(program_id, market).0, false),
            AccountMeta::new(*liquidator_token_account, false),
            AccountMeta::new_readonly(*pyth, false),
            AccountMeta::new_readonly(spl_token::id(), false),
            AccountMeta::new(get_lp_pool_pda(program_id, market).0, false),
        ],
        data: anchor_discriminator("global", "liquidate").to_vec(),
    }
}

/// `adl(mode, size)` (§7.1, `AdlPosition`).
#[allow(clippy::too_many_arguments)]
pub fn adl(program_id: &Pubkey, signer: &Pubkey, market: &Pubkey, position: &Pubkey, owner: &Pubkey, pyth: &Pubkey, mode: u8, size: u64) -> Instruction {
    let mut data = anchor_discriminator("global", "adl").to_vec();
    data.push(mode);
    data.extend_from_slice(&size.to_le_bytes());
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new_readonly(config_pda(program_id), false),
            AccountMeta::new(*market, false),
            AccountMeta::new(get_lp_pool_pda(program_id, market).0, false),
            AccountMeta::new(*position, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new(get_user_account_pda(program_id, owner, market).0, false),
            AccountMeta::new_readonly(*pyth, false),
        ],
        data,
    }
}

/// `settle_position_pnl()` (§6.6): the market is read-only.
pub fn settle_position_pnl(program_id: &Pubkey, signer: &Pubkey, market: &Pubkey, position: &Pubkey, pyth: &Pubkey) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new_readonly(*market, false),
            AccountMeta::new(get_lp_pool_pda(program_id, market).0, false),
            AccountMeta::new(*position, false),
            AccountMeta::new_readonly(*pyth, false),
        ],
        data: anchor_discriminator("global", "settle_position_pnl").to_vec(),
    }
}

/// `close_settled_position()` (§10.5).
pub fn close_settled_position(program_id: &Pubkey, signer: &Pubkey, market: &Pubkey, position: &Pubkey, owner: &Pubkey) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new(*market, false),
            AccountMeta::new(get_lp_pool_pda(program_id, market).0, false),
            AccountMeta::new(*position, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new(get_user_account_pda(program_id, owner, market).0, false),
        ],
        data: anchor_discriminator("global", "close_settled_position").to_vec(),
    }
}

/// `sweep_insurance_excess()` (§10.1).
pub fn sweep_insurance_excess(program_id: &Pubkey, signer: &Pubkey, market: &Pubkey) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new(*market, false),
            AccountMeta::new(get_lp_pool_pda(program_id, market).0, false),
        ],
        data: anchor_discriminator("global", "sweep_insurance_excess").to_vec(),
    }
}

/// `write_off_bad_debt()` (§7.4): the market is read-only.
pub fn write_off_bad_debt(program_id: &Pubkey, signer: &Pubkey, market: &Pubkey) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new_readonly(*market, false),
            AccountMeta::new(get_lp_pool_pda(program_id, market).0, false),
        ],
        data: anchor_discriminator("global", "write_off_bad_debt").to_vec(),
    }
}

/// `cancel_expired()` (opens and closes, D57): signer, owner, user_account,
/// market (writable), position, order. No arguments.
pub fn cancel_expired(program_id: &Pubkey, signer: &Pubkey, order_key: &Pubkey, o: &PendingOrderData) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new(o.owner, false),
            AccountMeta::new(get_user_account_pda(program_id, &o.owner, &o.market).0, false),
            AccountMeta::new(o.market, false),
            AccountMeta::new(o.position, false),
            AccountMeta::new(*order_key, false),
        ],
        data: anchor_discriminator("global", "cancel_expired").to_vec(),
    }
}

/// `cancel_expired_lp()` (LP deposits and claims, D57 (8)): signer, owner,
/// user_account, market (read-only), lp_position, order. cancel_expired
/// refuses LP orders: its `position` is a typed Position.
pub fn cancel_expired_lp(program_id: &Pubkey, signer: &Pubkey, order_key: &Pubkey, o: &PendingOrderData) -> Instruction {
    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new(o.owner, false),
            AccountMeta::new(get_user_account_pda(program_id, &o.owner, &o.market).0, false),
            AccountMeta::new_readonly(o.market, false),
            AccountMeta::new(o.position, false),
            AccountMeta::new(*order_key, false),
        ],
        data: anchor_discriminator("global", "cancel_expired_lp").to_vec(),
    }
}

/// The cancel instruction for an order's kind.
pub fn cancel_order(program_id: &Pubkey, signer: &Pubkey, order_key: &Pubkey, o: &PendingOrderData) -> Instruction {
    if o.is_lp() {
        cancel_expired_lp(program_id, signer, order_key, o)
    } else {
        cancel_expired(program_id, signer, order_key, o)
    }
}

/// The compute-unit price every keeper transaction bids, in micro-lamports
/// (KEEPER_PRIORITY_FEE; 0 = none), set once at start.
static PRIORITY_FEE: AtomicU64 = AtomicU64::new(0);

pub fn set_priority_fee(micro_lamports: u64) {
    PRIORITY_FEE.store(micro_lamports, Ordering::Relaxed);
}

/// The ComputeBudget program (ComputeBudget111111111111111111111111111111).
pub const COMPUTE_BUDGET_PROGRAM: Pubkey = Pubkey::from_str_const("ComputeBudget111111111111111111111111111111");

/// `SetComputeUnitPrice(micro_lamports)`: instruction tag 3, then the price as a u64 LE.
pub fn set_compute_unit_price(micro_lamports: u64) -> Instruction {
    let mut data = vec![3u8];
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction { program_id: COMPUTE_BUDGET_PROGRAM, accounts: vec![], data }
}

/// `ixs` with the priority-fee instruction first, when a fee is set.
pub fn with_priority(ixs: Vec<Instruction>) -> Vec<Instruction> {
    let fee = PRIORITY_FEE.load(Ordering::Relaxed);
    if fee == 0 {
        return ixs;
    }
    let mut out = Vec::with_capacity(ixs.len() + 1);
    out.push(set_compute_unit_price(fee));
    out.extend(ixs);
    out
}

/// Sign with the keeper, send and confirm one instruction.
pub fn send(client: &RpcClient, keypair: &Keypair, ix: Instruction) -> KeeperResult<Signature> {
    let blockhash = client.get_latest_blockhash()?;
    let tx = Transaction::new_signed_with_payer(&with_priority(vec![ix]), Some(&keypair.pubkey()), &[keypair], blockhash);
    Ok(client.send_and_confirm_transaction(&tx)?)
}

/// Sign each instruction as its own transaction (one blockhash), send them
/// all, then confirm them together. A burst of liquidations after a reopen gap
/// then lands within a slot or two instead of one confirmation round trip
/// (~0.5 s) each, during which owners close the positions first. Sending runs
/// the preflight simulation, so one the program would refuse (closed since
/// the scan) fails at once without landing. Results are in `ixs` order.
pub fn send_batch(client: &RpcClient, keypair: &Keypair, ixs: Vec<Instruction>, timeout: std::time::Duration) -> Vec<KeeperResult<Signature>> {
    let blockhash: Hash = match client.get_latest_blockhash() {
        Ok(b) => b,
        Err(e) => {
            let e = e.to_string();
            return ixs.iter().map(|_| Err(e.clone().into())).collect();
        }
    };
    let mut out: Vec<Option<KeeperResult<Signature>>> = Vec::with_capacity(ixs.len());
    let mut pending: Vec<(usize, Signature)> = Vec::new();
    for (i, ix) in ixs.into_iter().enumerate() {
        let tx = Transaction::new_signed_with_payer(&with_priority(vec![ix]), Some(&keypair.pubkey()), &[keypair], blockhash);
        match client.send_transaction(&tx) {
            Ok(sig) => {
                out.push(None);
                pending.push((i, sig));
            }
            Err(e) => out.push(Some(Err(e.into()))),
        }
    }
    let deadline = std::time::Instant::now() + timeout;
    while !pending.is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut still = Vec::new();
        // getSignatureStatuses takes at most 256 signatures
        for chunk in pending.chunks(256) {
            let sigs: Vec<Signature> = chunk.iter().map(|p| p.1).collect();
            let Ok(statuses) = client.get_signature_statuses(&sigs) else {
                still.extend_from_slice(chunk);
                continue;
            };
            for (&(i, sig), status) in chunk.iter().zip(statuses.value) {
                match status {
                    Some(s) if s.err.is_some() => out[i] = Some(Err(format!("{}: {}", sig, s.err.unwrap()).into())),
                    Some(s) if s.satisfies_commitment(client.commitment()) => out[i] = Some(Ok(sig)),
                    _ => still.push((i, sig)),
                }
            }
        }
        pending = still;
    }
    for (i, sig) in pending {
        out[i] = Some(Err(format!("{} not confirmed within {:?}", sig, timeout).into()));
    }
    out.into_iter().map(|r| r.expect("every instruction has a result")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(ix: &Instruction) -> Vec<(bool, bool)> {
        ix.accounts.iter().map(|a| (a.is_signer, a.is_writable)).collect()
    }

    #[test]
    fn discriminators_match_anchor() {
        assert_eq!(anchor_discriminator("global", "liquidate"), [223, 179, 226, 125, 48, 46, 39, 74]);
        assert_eq!(anchor_discriminator("global", "update_funding"), [224, 66, 9, 70, 75, 81, 94, 88]);
        assert_eq!(anchor_discriminator("account", "Position"), [170, 188, 143, 228, 122, 64, 247, 208]);
    }

    #[test]
    fn liquidate_appends_the_pool() {
        let (program, k, o, m, p, t, f) =
            (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
        let ix = liquidate(&program, &k, &o, &m, &p, &t, &f);
        assert_eq!(ix.accounts.len(), 11);
        assert_eq!(ix.accounts[10].pubkey, get_lp_pool_pda(&program, &m).0);
        assert!(ix.accounts[10].is_writable);
        assert_eq!(ix.accounts[2].pubkey, get_user_account_pda(&program, &o, &m).0);
        assert_eq!(ix.accounts[9].pubkey, spl_token::id());
    }

    #[test]
    fn adl_encodes_mode_and_size() {
        let (program, s, m, p, o, f) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
        let ix = adl(&program, &s, &m, &p, &o, &f, 1, 0x0102_0304_0506_0708);
        assert_eq!(&ix.data[..8], anchor_discriminator("global", "adl"));
        assert_eq!(ix.data[8], 1);
        assert_eq!(&ix.data[9..], 0x0102_0304_0506_0708u64.to_le_bytes());
        let keys: Vec<Pubkey> = ix.accounts.iter().map(|a| a.pubkey).collect();
        assert_eq!(
            keys,
            vec![s, config_pda(&program), m, get_lp_pool_pda(&program, &m).0, p, o, get_user_account_pda(&program, &o, &m).0, f]
        );
        assert_eq!(
            names(&ix),
            vec![(true, false), (false, false), (false, true), (false, true), (false, true), (false, false), (false, true), (false, false)]
        );
    }

    #[test]
    fn pool_maintenance_instructions() {
        let (program, s, m, p, o, f) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
        let pool = get_lp_pool_pda(&program, &m).0;
        let ix = settle_position_pnl(&program, &s, &m, &p, &f);
        assert_eq!(ix.accounts.iter().map(|a| a.pubkey).collect::<Vec<_>>(), vec![s, m, pool, p, f]);
        assert_eq!(names(&ix), vec![(true, false), (false, false), (false, true), (false, true), (false, false)]);
        let ix = close_settled_position(&program, &s, &m, &p, &o);
        assert_eq!(
            ix.accounts.iter().map(|a| a.pubkey).collect::<Vec<_>>(),
            vec![s, m, pool, p, o, get_user_account_pda(&program, &o, &m).0]
        );
        assert_eq!(ix.data, anchor_discriminator("global", "close_settled_position"));
        let ix = sweep_insurance_excess(&program, &s, &m);
        assert_eq!(names(&ix), vec![(true, false), (false, true), (false, true)]);
        let ix = write_off_bad_debt(&program, &s, &m);
        assert_eq!(names(&ix), vec![(true, false), (false, false), (false, true)]);
        assert_eq!(ix.accounts[2].pubkey, pool);
    }

    #[test]
    fn recognises_program_errors() {
        assert!(has_program_error("Error processing Instruction 0: custom program error: 0x17a9", ERR_POOL_CASH_INSUFFICIENT));
        assert!(has_program_error("AnchorError ... Error Code: PoolCashInsufficient. Error Number: 6057. Error Message", ERR_POOL_CASH_INSUFFICIENT));
        assert!(!has_program_error("custom program error: 0x17aa", ERR_POOL_CASH_INSUFFICIENT));
        // ProfitCloseQuiet (6092)
        assert!(has_program_error("custom program error: 0x17cc", 6092));
        // A confirmed transaction's error as send_batch reports it, and a preflight refusal
        let landed = format!("sig: {}", solana_sdk::transaction::TransactionError::InstructionError(0, solana_sdk::instruction::InstructionError::Custom(ERR_POSITION_ALREADY_CLOSED)));
        assert!(has_program_error(&landed, ERR_POSITION_ALREADY_CLOSED));
        assert!(has_program_error("RPC response error -32002: Transaction simulation failed: Error processing Instruction 0: custom program error: 0x1777; 3 log messages", ERR_NOT_LIQUIDATABLE));
        // An LP's or a bot's crank landed first
        assert!(has_program_error("Error processing Instruction 0: custom program error: 0x17c2", ERR_FUNDING_NOT_DUE));
        // The owner closed the position between the scan and the settle
        assert!(is_settle_race("Error processing Instruction 0: custom program error: 0x177c"));
        assert!(is_settle_race("custom program error: 0x17b8") && is_settle_race("custom program error: 0x17b9"));
        assert!(!is_settle_race("custom program error: 0x178b")); // MarketClosed is not a race
    }

    /// The cancel builders against the committed IDL (frontend/src/idl/perps_core.json):
    /// discriminator, account count and order, signer and writable flags.
    #[test]
    fn cancel_builders_match_the_idl() {
        let idl: serde_json::Value = serde_json::from_str(include_str!("../../../frontend/src/idl/perps_core.json")).unwrap();
        let spec = |name: &str| idl["instructions"].as_array().unwrap().iter().find(|i| i["name"] == name).unwrap().clone();
        let program = Pubkey::new_unique();
        let (signer, key) = (Pubkey::new_unique(), Pubkey::new_unique());
        let o = PendingOrderData { owner: Pubkey::new_unique(), market: Pubkey::new_unique(), position: Pubkey::new_unique(), ..Default::default() };
        let lp = PendingOrderData { kind: PendingOrderData::KIND_LP_WITHDRAW, ..o };
        for (name, ix) in [("cancel_expired", cancel_order(&program, &signer, &key, &o)), ("cancel_expired_lp", cancel_order(&program, &signer, &key, &lp))] {
            let s = spec(name);
            let want: Vec<u8> = s["discriminator"].as_array().unwrap().iter().map(|b| b.as_u64().unwrap() as u8).collect();
            assert_eq!(ix.data, want, "{}", name);
            assert_eq!(anchor_discriminator("global", name).to_vec(), want);
            let accounts = s["accounts"].as_array().unwrap();
            assert_eq!(ix.accounts.len(), accounts.len(), "{}", name);
            for (a, m) in accounts.iter().zip(&ix.accounts) {
                assert_eq!(m.is_signer, a["signer"].as_bool().unwrap_or(false), "{}.{}", name, a["name"]);
                assert_eq!(m.is_writable, a["writable"].as_bool().unwrap_or(false), "{}.{}", name, a["name"]);
            }
            let keys: Vec<Pubkey> = ix.accounts.iter().map(|a| a.pubkey).collect();
            assert_eq!(keys, vec![signer, o.owner, get_user_account_pda(&program, &o.owner, &o.market).0, o.market, o.position, key]);
        }
    }

    #[test]
    fn priority_fee_prefixes_the_compute_unit_price() {
        let ix = sweep_insurance_excess(&Pubkey::new_unique(), &Pubkey::new_unique(), &Pubkey::new_unique());
        assert_eq!(with_priority(vec![ix.clone()]).len(), 1);
        set_priority_fee(5_000);
        let out = with_priority(vec![ix.clone()]);
        set_priority_fee(0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].program_id.to_string(), "ComputeBudget111111111111111111111111111111");
        assert_eq!(out[0].data, [3, 0x88, 0x13, 0, 0, 0, 0, 0, 0]);
        assert_eq!(out[1], ix);
    }
}
