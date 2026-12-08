//! The delayed-order vectors the frontend tests its mirrors against
//! (frontend/src/utils/orderVectors.json, checked by orders.test.ts),
//! checked here against the program's own functions (docs/lp-pool.md D57):
//! the order and position PDAs from a nonce, the target time and the
//! deadline, the clock-behind-feed refusal, the price rule's window, the
//! session-throughout rule, the pinned price's checks (`validate_price`),
//! the band, the reserves, and every commit's
//! refusals in the handler's order (the market constraints, `order_times`,
//! `params_for_order`, `Market::oracle_for_order`, the bad-debt write-off,
//! then `open_commit_check`, `close_commit_check`, `lp_deposit_commit_check`
//! or `lp_claim_commit_check`). The frontend's default `max_collateral` has
//! no program counterpart; it is checked to cover `venue_margin` of every
//! fill its order can get.
//!
//! Native only, standalone: no program-test, no harness. The JSON is parsed
//! by the small reader below, since the crate has no JSON dependency.

use anchor_lang::prelude::Pubkey;
use perps_core::instructions::adl::write_off_stale;
use perps_core::instructions::commit_close::close_commit_check;
use perps_core::instructions::commit_order::{bound_covers_size, open_commit_check, order_times, within_band, CommitOrderParams};
use perps_core::instructions::lp_orders::{lp_claim_commit_check, lp_deposit_commit_check};
use perps_core::pool_math;
use perps_core::oracle::price_rejection_code;
use perps_core::price::{validate_price, DEFAULT_MAX_CONFIDENCE_BPS};
use perps_core::pyth_receiver::{clock_behind_feed, exec_deadline, order_window, target_time, TargetRejection};
use perps_core::session::open_throughout;
use perps_core::state::{
    params_for_order, venue_margin, LpPool, LpPosition, Market, PendingOrder, PoolParams, Position, PositionStatus, Side, UserAccount,
};

const VECTORS: &str = include_str!("../../../frontend/src/utils/orderVectors.json");

// ---------------------------------------------------------------------------
// A minimal JSON reader: objects keep their key order; numbers stay text
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum J {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

struct Reader<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] as char).is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) {
        self.ws();
        assert_eq!(self.s[self.i], c, "JSON: expected '{}' at byte {}", c as char, self.i);
        self.i += 1;
    }

    fn string(&mut self) -> String {
        self.eat(b'"');
        let mut out = String::new();
        loop {
            let rest = std::str::from_utf8(&self.s[self.i..]).unwrap();
            let c = rest.chars().next().unwrap();
            self.i += c.len_utf8();
            match c {
                '"' => return out,
                '\\' => {
                    let e = self.s[self.i] as char;
                    self.i += 1;
                    out.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'u' => {
                            let hex = std::str::from_utf8(&self.s[self.i..self.i + 4]).unwrap();
                            self.i += 4;
                            char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap()
                        }
                        other => other,
                    });
                }
                c => out.push(c),
            }
        }
    }

    fn value(&mut self) -> J {
        self.ws();
        match self.s[self.i] {
            b'{' => {
                self.i += 1;
                let mut kv = Vec::new();
                self.ws();
                if self.s[self.i] == b'}' {
                    self.i += 1;
                    return J::Obj(kv);
                }
                loop {
                    let k = self.string();
                    self.eat(b':');
                    kv.push((k, self.value()));
                    self.ws();
                    self.i += 1;
                    if self.s[self.i - 1] == b'}' {
                        return J::Obj(kv);
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                self.ws();
                if self.s[self.i] == b']' {
                    self.i += 1;
                    return J::Arr(v);
                }
                loop {
                    v.push(self.value());
                    self.ws();
                    self.i += 1;
                    if self.s[self.i - 1] == b']' {
                        return J::Arr(v);
                    }
                }
            }
            b'"' => J::Str(self.string()),
            b't' => {
                self.i += 4;
                J::Bool(true)
            }
            b'f' => {
                self.i += 5;
                J::Bool(false)
            }
            b'n' => {
                self.i += 4;
                J::Null
            }
            _ => {
                let start = self.i;
                while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                J::Num(std::str::from_utf8(&self.s[start..self.i]).unwrap().to_string())
            }
        }
    }
}

impl J {
    fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(kv) => kv.iter().find(|(x, _)| x == k).map(|(_, v)| v),
            _ => None,
        }
    }
    fn at(&self, k: &str) -> &J {
        self.get(k).unwrap_or_else(|| panic!("missing key {}", k))
    }
    fn arr(&self) -> &[J] {
        match self {
            J::Arr(v) => v,
            _ => panic!("not an array: {:?}", self),
        }
    }
    fn obj(&self) -> &[(String, J)] {
        match self {
            J::Obj(kv) => kv,
            J::Null => &[],
            _ => panic!("not an object: {:?}", self),
        }
    }
    /// An integer written as a JSON number or a decimal string.
    fn int(&self) -> i128 {
        match self {
            J::Num(s) | J::Str(s) => s.parse().unwrap_or_else(|_| panic!("not an integer: {}", s)),
            J::Bool(b) => *b as i128,
            _ => panic!("not an integer: {:?}", self),
        }
    }
    fn u64(&self) -> u64 {
        u64::try_from(self.int()).unwrap()
    }
    fn i64(&self) -> i64 {
        i64::try_from(self.int()).unwrap()
    }
    fn u32(&self) -> u32 {
        u32::try_from(self.int()).unwrap()
    }
    fn u16(&self) -> u16 {
        u16::try_from(self.int()).unwrap()
    }
    fn bool(&self) -> bool {
        match self {
            J::Bool(b) => *b,
            _ => panic!("not a bool: {:?}", self),
        }
    }
    fn str(&self) -> &str {
        match self {
            J::Str(s) => s,
            _ => panic!("not a string: {:?}", self),
        }
    }
}

fn vectors() -> J {
    Reader { s: VECTORS.as_bytes(), i: 0 }.value()
}

/// `{"error": name}`, the shape a refused case expects.
fn error(name: &str) -> J {
    J::Obj(vec![("error".into(), J::Str(name.into()))])
}

/// A program error's name (`PerpsError` variant).
fn name_of(e: anchor_lang::error::Error) -> String {
    match e {
        anchor_lang::error::Error::AnchorError(a) => a.error_name.clone(),
        other => panic!("not a program error: {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// Accounts from the file's bases plus a case's overrides
// ---------------------------------------------------------------------------

fn set_market(m: &mut Market, k: &str, v: &J) {
    match k {
        "maxLeverage" => m.max_leverage = v.u32(),
        "maintenanceMarginRatio" => m.maintenance_margin_ratio = v.u32(),
        "initialMarginRatio" => m.initial_margin_ratio = v.u32(),
        "takerFee" => m.taker_fee = v.u32(),
        "longOpenInterest" => m.long_open_interest = v.u64(),
        "shortOpenInterest" => m.short_open_interest = v.u64(),
        "maxOpenInterest" => m.max_open_interest = v.u64(),
        "cumulativeFunding" => m.cumulative_funding = v.i64(),
        "lastFundingTime" => m.last_funding_time = v.i64(),
        "fundingInterval" => m.funding_interval = v.i64(),
        "isPaused" => m.is_paused = v.bool(),
        "sessionSchedule" => m.session_schedule = u8::try_from(v.int()).unwrap(),
        "preCloseWindowSecs" => m.pre_close_window_secs = v.u32(),
        "weekendInitialMarginRatio" => m.weekend_initial_margin_ratio = v.u32(),
        "weekendMaintenanceMarginRatio" => m.weekend_maintenance_margin_ratio = v.u32(),
        "maxConfidenceBps" => m.max_confidence_bps = v.u32(),
        "settlementPrice" => m.settlement_price = v.u64(),
        "settledAt" => m.settled_at = v.i64(),
        "minDelaySecs" => m.min_delay_secs = v.u32(),
        "publishWindowSecs" => m.publish_window_secs = v.u32(),
        "keeperFee" => m.keeper_fee = v.u64(),
        "pausedAt" => m.paused_at = v.i64(),
        "pendingLongOi" => m.pending_long_oi = v.u64(),
        "pendingShortOi" => m.pending_short_oi = v.u64(),
        "pendingBuySize" => m.pending_buy_size = v.u64(),
        "pendingSellSize" => m.pending_sell_size = v.u64(),
        "confAdverseFill" => m.conf_adverse_fill = v.bool(),
        "pendingOracleAt" => m.pending_oracle_at = v.i64(),
        other => panic!("unknown Market key {}", other),
    }
}

fn set_params(p: &mut PoolParams, k: &str, v: &J) {
    match k {
        "skewScale" => p.skew_scale = v.u64(),
        "insuranceTarget" => p.insurance_target = v.u64(),
        "insuranceClaimCapPerWindow" => p.insurance_claim_cap_per_window = v.u64(),
        "liqMinRemainingNotional" => p.liq_min_remaining_notional = v.u64(),
        "kNetBps" => p.k_net_bps = v.u32(),
        "hardNetBps" => p.hard_net_bps = v.u32(),
        "perAccountCapBps" => p.per_account_cap_bps = v.u32(),
        "weekendLpLossBps" => p.weekend_lp_loss_bps = v.u32(),
        "weekendGapBps" => p.weekend_gap_bps = v.u32(),
        "weekendCapWindowSecs" => p.weekend_cap_window_secs = v.u32(),
        "withdrawalDelaySecs" => p.withdrawal_delay_secs = v.u32(),
        "withdrawalClaimWindowSecs" => p.withdrawal_claim_window_secs = v.u32(),
        "lpReopenQuietSecs" => p.lp_reopen_quiet_secs = v.u32(),
        "adlNetTargetBps" => p.adl_net_target_bps = v.u32(),
        "adlExposureScoreFloorBps" => p.adl_exposure_score_floor_bps = v.u32(),
        "ddFreezeBps" => p.dd_freeze_bps = v.u16(),
        "ddAdlBps" => p.dd_adl_bps = v.u16(),
        "ddWithdrawBlockBps" => p.dd_withdraw_block_bps = v.u16(),
        "redeemLossHaircutBps" => p.redeem_loss_haircut_bps = v.u16(),
        "openFeeBps" => p.open_fee_bps = v.u16(),
        "maxImpactBps" => p.max_impact_bps = v.u16(),
        "liqPenaltyBps" => p.liq_penalty_bps = v.u16(),
        "liqKeeperShareBps" => p.liq_keeper_share_bps = v.u16(),
        "backstopThresholdBps" => p.backstop_threshold_bps = v.u16(),
        "minLiqSliceBps" => p.min_liq_slice_bps = v.u16(),
        "treasuryFeeBps" => p.treasury_fee_bps = v.u16(),
        "lpLossCapWindowBps" => p.lp_loss_cap_window_bps = v.u16(),
        "profitCloseQuietSecs" => p.profit_close_quiet_secs = v.u32(),
        other => panic!("unknown PoolParams key {}", other),
    }
}

fn set_pool(p: &mut LpPool, k: &str, v: &J) {
    match k {
        "cash" => p.cash = v.u64(),
        "lpShares" => p.lp_shares = v.u64(),
        "longEntrySum" => p.long_entry_sum = u128::try_from(v.int()).unwrap(),
        "shortEntrySum" => p.short_entry_sum = u128::try_from(v.int()).unwrap(),
        "openPositions" => p.open_positions = v.u64(),
        "npsPeak" => p.nps_peak = v.u64(),
        "npsPeakAt" => p.nps_peak_at = v.i64(),
        "pendingBadDebtLong" => p.pending_bad_debt_long = v.u64(),
        "pendingBadDebtShort" => p.pending_bad_debt_short = v.u64(),
        "pendingSinceLong" => p.pending_since_long = v.i64(),
        "pendingSinceShort" => p.pending_since_short = v.i64(),
        "pendingParamsAt" => p.pending_params_at = v.i64(),
        // Set by `pool()` from the base and the override together
        "params" | "pendingParams" => {}
        other => panic!("unknown LpPool key {}", other),
    }
}

fn market(f: &J, c: &J) -> Market {
    let mut m = Market::default();
    for (k, v) in f.at("baseMarket").obj().iter().chain(c.get("market").map_or(&[][..], J::obj)) {
        set_market(&mut m, k, v);
    }
    m
}

/// The pool: `basePool` then the case's `pool`; `params` and
/// `pendingParams` each start from the base's `params` (the frontend's
/// `poolOf` does the same).
fn pool(f: &J, c: &J) -> LpPool {
    let base = f.at("basePool");
    let over = c.get("pool");
    let mut p = LpPool::default();
    for (k, v) in base.obj().iter().chain(over.map_or(&[][..], J::obj)) {
        set_pool(&mut p, k, v);
    }
    for (field, key) in [(&mut p.params, "params"), (&mut p.pending_params, "pendingParams")] {
        for (k, v) in base.at("params").obj().iter().chain(over.and_then(|o| o.get(key)).map_or(&[][..], J::obj)) {
            set_params(field, k, v);
        }
    }
    p
}

fn user(f: &J, c: &J) -> UserAccount {
    let mut u = UserAccount::default();
    for (k, v) in f.at("baseUser").obj().iter().chain(c.get("user").map_or(&[][..], J::obj)) {
        match k.as_str() {
            "collateralBalance" => u.collateral_balance = v.u64(),
            "houseEntryNotional" => u.house_entry_notional = v.u64(),
            "pendingHouseNotional" => u.pending_house_notional = v.u64(),
            other => panic!("unknown UserAccount key {}", other),
        }
    }
    u
}

fn ok_times(t: i64, d: i64, extra: &[(&str, J)]) -> J {
    let mut kv = vec![("tStar".to_string(), J::Num(t.to_string())), ("execDeadline".to_string(), J::Num(d.to_string()))];
    kv.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    J::Obj(kv)
}

fn s(x: u64) -> J {
    J::Str(x.to_string())
}

/// The rules every commit applies after `order_times`, in its handler's
/// order: the pool-params rule (a due proposal applied, one due before the
/// deadline refused), the feed-rotation rule, and the write-off of bad debt
/// already due (`write_off_due` without its event).
fn order_rules(m: &Market, p: &mut LpPool, t_c: i64, deadline: i64, write_off: bool) -> Result<(), String> {
    params_for_order(p, m, t_c, deadline).map_err(name_of)?;
    m.oracle_for_order(deadline).map_err(name_of)?;
    if write_off {
        write_off_stale(m, p, t_c);
    }
    Ok(())
}

/// Each case's result, in the file's `expect` shape.
fn eval(section: &str, f: &J, c: &J) -> J {
    match section {
        "pdas" => {
            let owner: Pubkey = c.at("owner").str().parse().unwrap();
            let mkt: Pubkey = c.at("market").str().parse().unwrap();
            let nonce = c.at("nonce").u64().to_le_bytes();
            let pda = |seed: &[u8]| Pubkey::find_program_address(&[seed, owner.as_ref(), mkt.as_ref(), &nonce], &perps_core::ID).0;
            J::Obj(vec![
                ("order".into(), J::Str(pda(PendingOrder::SEED).to_string())),
                ("position".into(), J::Str(pda(PendingOrder::POSITION_SEED).to_string())),
            ])
        }
        "targetTimes" => match target_time(c.at("tc").i64(), c.at("pc").i64(), c.at("minDelay").i64(), c.at("lead").i64()) {
            Ok(t) => J::Obj(vec![("tStar".into(), J::Num(t.to_string()))]),
            Err(TargetRejection::ClockBehindFeed) => error("ClockBehindFeed"),
            Err(TargetRejection::Overflow) => error("MathOverflow"),
        },
        "clockBehindFeed" => J::Bool(clock_behind_feed(c.at("tc").i64(), c.at("pc").i64(), c.at("minDelay").i64(), c.at("lead").i64())),
        "execDeadline" => J::Num(exec_deadline(c.at("tStar").i64(), c.at("window").i64()).unwrap().to_string()),
        "orderTimes" => match order_times(&market(f, c), c.at("tc").i64(), c.at("pc").i64()) {
            Ok((t, d)) => ok_times(t, d, &[]),
            Err(e) => error(&name_of(e)),
        },
        "orderWindow" => match order_window(c.at("prev").i64(), c.at("publish").i64(), c.at("tStar").i64(), c.at("window").i64()) {
            Ok(()) => J::Str("ok".into()),
            Err(r) => J::Str(format!("{:?}", r)),
        },
        "openThroughout" => J::Bool(open_throughout(u8::try_from(c.at("schedule").int()).unwrap(), c.at("a").i64(), c.at("b").i64())),
        "validatePrice" => {
            let expo = i32::try_from(c.at("expo").int()).unwrap();
            let price = i64::try_from(c.at("price").int()).unwrap();
            match validate_price(price, c.at("conf").u64(), expo, c.at("maxConfidenceBps").u32(), c.at("minOraclePrice").u64()) {
                Ok(p) => J::Obj(vec![("price".into(), J::Num(p.to_string()))]),
                Err(r) => error(&name_of(price_rejection_code(r).into())),
            }
        }
        "band" => J::Bool(within_band(c.at("buy").bool(), c.at("acceptablePrice").u64(), c.at("mark").u64())),
        "coversSize" => J::Bool(bound_covers_size(c.at("bound").u64(), c.at("size").u64(), c.at("mark").u64())),
        "openReserve" => {
            let lev = c.at("leverage").u32();
            let maxc = c.at("maxCollateral").u64();
            match pool_math::open_notional_bound(c.at("isLong").bool(), c.at("size").u64(), c.at("acceptablePrice").u64(), maxc, lev) {
                None => J::Null,
                Some(bound) => {
                    let fee = pool_math::open_fee_reserve(bound, c.at("openFeeBps").u16()).unwrap();
                    J::Obj(vec![
                        ("bound".into(), s(bound)),
                        ("openFee".into(), s(fee)),
                        ("reserved".into(), s(maxc + fee + c.at("keeperFee").u64())),
                    ])
                }
            }
        }
        "commitOpen" => {
            let m = market(f, c);
            let mut p = pool(f, c);
            let (t_c, p_c, mark) = (c.at("tc").i64(), c.at("pc").i64(), c.at("mark").u64());
            // The market's account constraints, then the handler
            if m.is_settled() {
                return error("MarketSettled");
            }
            if m.is_paused {
                return error("MarketPaused");
            }
            let (_, deadline) = match order_times(&m, t_c, p_c) {
                Ok(x) => x,
                Err(e) => return error(&name_of(e)),
            };
            if let Err(e) = order_rules(&m, &mut p, t_c, deadline, true) {
                return error(&e);
            }
            let params = CommitOrderParams {
                nonce: 1,
                side: if c.at("isLong").bool() { 0 } else { 1 },
                size: c.at("size").u64(),
                leverage: c.at("leverage").u32(),
                acceptable_price: c.at("acceptablePrice").u64(),
                max_collateral: c.at("maxCollateral").u64(),
            };
            match open_commit_check(&m, &p, &user(f, c), &params, p_c, mark, t_c) {
                Ok(x) => ok_times(x.target_time, x.exec_deadline, &[("bound", s(x.bound)), ("reserved", s(x.reserved))]),
                Err(e) => error(&name_of(e)),
            }
        }
        "commitClose" => {
            let m = market(f, c);
            let mut p = pool(f, c);
            let (t_c, p_c, mark) = (c.at("tc").i64(), c.at("pc").i64(), c.at("mark").u64());
            let pos = c.at("position");
            let position = Position {
                side: if pos.at("isLong").bool() { Side::Long } else { Side::Short },
                size: pos.at("size").u64(),
                status: match pos.at("status").str() {
                    "open" => PositionStatus::Open,
                    "opening" => PositionStatus::Opening,
                    "closed" => PositionStatus::Closed,
                    "liquidated" => PositionStatus::Liquidated,
                    other => panic!("unknown status {}", other),
                },
                close_order_nonce: pos.get("closeOrderNonce").map_or(0, J::u64),
                ..Default::default()
            };
            // The constraints: the market's, then the position's
            if m.is_settled() {
                return error("MarketSettled");
            }
            if position.status == PositionStatus::Opening {
                return error("PositionNotOpen");
            }
            if position.status != PositionStatus::Open {
                return error("PositionAlreadyClosed");
            }
            if position.close_order_nonce != 0 {
                return error("ClosePending");
            }
            let (t_star, deadline) = match order_times(&m, t_c, p_c) {
                Ok(x) => x,
                Err(e) => return error(&name_of(e)),
            };
            // commit_close reads no bad debt, so it writes none off
            if let Err(e) = order_rules(&m, &mut p, t_c, deadline, false) {
                return error(&e);
            }
            match close_commit_check(&m, &p, &position, mark, t_c, t_star) {
                Ok(()) => ok_times(t_star, deadline, &[("reserved", s(m.keeper_fee.min(user(f, c).collateral_balance)))]),
                Err(e) => error(&name_of(e)),
            }
        }
        "lpDeposit" | "lpClaim" => {
            let m = market(f, c);
            let mut p = pool(f, c);
            let (t_c, p_c) = (c.at("tc").i64(), c.at("pc").i64());
            if m.is_settled() {
                return error("MarketSettled");
            }
            // commit_lp_withdraw has no pause constraint
            if section == "lpDeposit" && m.is_paused {
                return error("MarketPaused");
            }
            let (t_star, deadline) = match order_times(&m, t_c, p_c) {
                Ok(x) => x,
                Err(e) => return error(&name_of(e)),
            };
            if let Err(e) = order_rules(&m, &mut p, t_c, deadline, true) {
                return error(&e);
            }
            let u = user(f, c);
            let r = if section == "lpDeposit" {
                lp_deposit_commit_check(&m, &p, &u, c.at("amount").u64(), t_c, t_star)
            } else {
                let lp = c.at("lpPosition");
                let pos = LpPosition {
                    shares: lp.at("shares").u64(),
                    pending_shares: lp.at("pendingShares").u64(),
                    requested_value: lp.at("requestedValue").u64(),
                    unlock_at: lp.at("unlockAt").i64(),
                    claim_window_secs: lp.at("claimWindowSecs").u32(),
                    claim_nonce: lp.at("claimNonce").u64(),
                    ..Default::default()
                };
                lp_claim_commit_check(&m, &p, &pos, &u, t_c, t_star)
            };
            match r {
                Ok(reserved) => ok_times(t_star, deadline, &[("reserved", s(reserved))]),
                Err(e) => error(&name_of(e)),
            }
        }
        other => panic!("no evaluator for section {}", other),
    }
}

/// Two `expect` values agree: numbers compare as integers whether written
/// as numbers or strings, objects key by key.
fn same(a: &J, b: &J) -> bool {
    match (a, b) {
        (J::Num(_) | J::Str(_), J::Num(_) | J::Str(_)) => match (a, b) {
            (J::Str(x), J::Str(y)) if x.parse::<i128>().is_err() || y.parse::<i128>().is_err() => x == y,
            _ => a.int() == b.int(),
        },
        (J::Obj(x), J::Obj(y)) => x.len() == y.len() && x.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w))),
        _ => a == b,
    }
}

fn check(section: &str) -> usize {
    let f = vectors();
    let cases = f.at(section).arr();
    assert!(!cases.is_empty(), "{}: no cases", section);
    for c in cases {
        let got = eval(section, &f, c);
        let want = c.at("expect");
        assert!(same(&got, want), "{} / {}: program gives {:?}, the vectors expect {:?}", section, c.at("name").str(), got, want);
    }
    cases.len()
}

#[test]
fn order_and_position_pdas() {
    check("pdas");
}

#[test]
fn target_time_deadline_and_clock_behind_feed() {
    check("targetTimes");
    check("clockBehindFeed");
    check("execDeadline");
    check("orderTimes");
}

#[test]
fn the_order_window_and_the_session_throughout() {
    check("orderWindow");
    check("openThroughout");
}

/// The pinned price's checks every commit but commit_lp_deposit runs first
/// (`read_pinned_anchor`): the frontend refuses the same updates before
/// signing.
#[test]
fn the_pinned_price_checks() {
    assert!(check("validatePrice") >= 10);
}

#[test]
fn bands_and_reserves() {
    check("band");
    check("coversSize");
    check("openReserve");
}

#[test]
fn commit_refusals_in_the_program_order() {
    assert!(check("commitOpen") >= 30);
    assert!(check("commitClose") >= 15);
    assert!(check("lpDeposit") >= 10);
    assert!(check("lpClaim") >= 10);
}

/// The frontend's default `max_collateral` (orders.ts `defaultMaxCollateral`)
/// covers `venue_margin` of every fill its order can get: any execution
/// price up to the worst one it was computed for, with the oracle anywhere
/// the skew premium (and, on conf-adverse markets, the confidence band) lets
/// it sit from that price, at the margin time execution uses (the stricter
/// of t* and the deadline); and it stays close to the worst such margin. A
/// null default is a leverage commit refuses (ExcessiveLeverage).
#[test]
fn the_default_max_collateral_covers_every_fill_within_its_bounds() {
    let f = vectors();
    let cases = f.at("defaultMaxCollateral").arr();
    assert!(cases.len() >= 5);
    for c in cases {
        let name = c.at("name").str();
        let m = market(&f, c);
        let p = pool(&f, c);
        let (size, lev, worst) = (c.at("size").u64(), c.at("leverage").u32(), c.at("worstExec").u64());
        let (t_star, deadline) = (c.at("tStar").i64(), c.at("deadline").i64());
        let margin_time = if m.margin_ratios(deadline).0 > m.margin_ratios(t_star).0 { deadline } else { t_star };
        let im = m.margin_ratios(margin_time).0;
        let want = c.at("expect");
        if *want == J::Null {
            assert!(lev as u64 * im as u64 > 10_000_000, "{}: a null default must be an invalid leverage", name);
            continue;
        }
        let default = want.u64();
        let conf = if m.conf_adverse_fill {
            if m.max_confidence_bps > 0 { m.max_confidence_bps as u128 } else { DEFAULT_MAX_CONFIDENCE_BPS as u128 }
        } else {
            0
        };
        let mi = p.params.max_impact_bps as u128;
        // exec / oracle within [(1 − mi)(1 − c), (1 + mi)(1 + c)]
        let (up, down) = ((10_000 + mi) * (10_000 + conf), (10_000 - mi) * (10_000 - conf));
        let mut worst_margin = 0u64;
        for exec in [worst, worst - worst / 200, worst - worst / 20, worst / 2] {
            let e = exec as u128;
            let lowest = (e * 100_000_000 + up - 1) / up;
            let highest = e * 100_000_000 / down;
            for oracle in [lowest, highest, e, (lowest + highest) / 2] {
                for side in [Side::Long, Side::Short] {
                    let margin = venue_margin(&m, side, size, exec, oracle as u64, lev, margin_time).unwrap();
                    assert!(margin <= default, "{}: exec {} oracle {} {:?}: margin {} over the default {}", name, exec, oracle, side as u8, margin, default);
                    worst_margin = worst_margin.max(margin);
                }
            }
        }
        // Close to the worst case: within the price pad of it, plus rounding
        let slack = worst_margin as u128 * (2 * (mi + conf) + 10) / 10_000 + 3;
        assert!(default as u128 <= worst_margin as u128 + slack, "{}: default {} far above the worst margin {}", name, default, worst_margin);
    }
}
