//! Delayed orders (docs/lp-pool.md D57) on the sim's side: the traders' and
//! LPs' commits, the executor's execute_order / execute_lp_order and
//! cancel_expired, and the tick's execute phase.
//!
//! Every commit, execution and cancellation is predicted by `orders` and
//! checked like any other transaction: the market, pool, UserAccounts,
//! Position or LpPosition and the PendingOrder field by field, and the
//! outcome event. Invariant 17 (`17_fill_window`, fatal) checks every
//! resolution apart from the model: the target time and deadline
//! recomputed from what the sim knew at the commit, the fill inside its
//! window at the sim's own Pythnet update for that second (a miss too),
//! the execution strictly before the deadline, a cancellation at or after
//! it or for an early cause that held before the transaction and applies
//! to the order's kind (`cause_holds`), and the keeper fee: the whole of it
//! on a keeper's fill unless the order could not pay it, `min(fee,
//! reserve)` on a miss the trader caused, never on another miss or on the
//! owner's own execution (D57 (5)).
//!
//! The execute phase runs after the agents and the adversary, before the
//! keeper: for each live order in target-time order the executor steps the
//! clock to t* plus a lag of 1-5 s, puts the qualifying update in the
//! pinned account (the market's oracle program is not a Pyth Receiver, so
//! only the pinned account is trusted, D57) and executes; now and then it
//! withholds an order, which is cancelled at its deadline; a tenth of the
//! orders are executed by their owners (no fee). Afterwards the pusher's
//! heartbeat brings the pinned price up to the clock, so the liquidation
//! and venue ages hold.

use crate::chain::{events, perps_error_name};
use crate::ledger::{PendingEnd, Route, TrackedPending, Who};
use crate::model::{self, Deficit, St};
use crate::orders::{self, Keys, Outcome, UpdateIn};
use crate::oracle::PythUpdate;
use crate::predict::Rej;
use crate::support::*;
use crate::world::Sim;
use perps_core::events::{BadDebtWrittenOff, OrderCancelled, OrderExecuted, OrderNotFilled, PositionClosed};
use perps_core::state::{ExecutionSource, LpPosition, OrderKind, PendingOrder, Position, Side, UserAccount};
use rand::Rng;
use serde_json::json;

/// The tick's execute phase withholds this share of the orders it could
/// execute, so cancel_expired runs in every scenario.
const WITHHOLD: f64 = 0.02;
/// Orders executed by their own owners (no keeper fee).
const SELF_EXECUTE: f64 = 0.1;
pub use crate::checks::FILL_WINDOW;

/// Who sends an execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Executor {
    /// The keeper, passing its UserAccount for the fee
    Keeper,
    /// The order's owner, with no fee account
    Owner,
}

/// Where the update an execution passes sits, and what it is.
#[derive(Clone, Copy, Debug)]
pub struct Posted {
    pub update: UpdateIn,
    /// Another feed id written in place of the market's
    pub feed_id: [u8; 32],
}

impl Posted {
    pub fn qualifying(u: PythUpdate) -> Posted {
        Posted { update: UpdateIn::pinned(u), feed_id: OIL_FEED_ID }
    }
}

/// What an early cancellation's cause is checked against (invariant 17):
/// the chain's accounts before the transaction, read directly, not the
/// model's prediction.
#[derive(Clone, Copy, Debug, Default)]
pub struct CauseState {
    pub settled: bool,
    /// Paused now, or paused at or after the order's commit (`Market::pause_cancels`)
    pub paused_since_commit: bool,
    /// A close's Position is Open and its pending close is this order
    pub still_closes: bool,
    /// A claim's LpPosition still names this claim, for the same shares
    pub claim_live: bool,
}

impl CauseState {
    pub fn of(m: &perps_core::state::Market, o: &PendingOrder, pos: Option<&Position>, lpos: Option<&LpPosition>) -> CauseState {
        CauseState {
            settled: m.settlement_price > 0,
            paused_since_commit: m.is_paused || (m.paused_at != 0 && m.paused_at >= o.committed_at),
            still_closes: pos.is_some_and(|p| p.status == perps_core::state::PositionStatus::Open && p.close_order_nonce == o.nonce),
            claim_live: lpos.is_some_and(|p| p.claim_nonce == o.nonce && p.pending_shares == o.size),
        }
    }
}

/// Whether a cancellation of an order of `kind` with `cause` at `now` is one
/// the design allows (D57): at or after the deadline only as expired (the
/// program checks the deadline first); before it, settled once the market
/// is, paused only for an open or an LP deposit on a market paused since
/// the commit, position gone only for a close whose position it no longer
/// closes, claim gone only for a claim whose request it no longer claims.
pub fn cause_holds(kind: OrderKind, cause: u8, now: i64, deadline: i64, s: &CauseState) -> bool {
    if now >= deadline {
        return cause == orders::CAUSE_EXPIRED;
    }
    match cause {
        orders::CAUSE_SETTLED => s.settled,
        orders::CAUSE_PAUSED => matches!(kind, OrderKind::Open | OrderKind::LpDeposit) && s.paused_since_commit,
        orders::CAUSE_POSITION_GONE => kind == OrderKind::Close && !s.still_closes,
        orders::CAUSE_CLAIM_GONE => kind == OrderKind::LpWithdraw && !s.claim_live,
        _ => false,
    }
}

/// The coverage path a miss counts under: `not_filled.price_bound` only for
/// an open's or a close's own price bound (SlippageExceeded), any other miss
/// the trader caused (the collateral bound, dust) under
/// `not_filled.trader_caused`, the rest under `not_filled.others`.
pub fn not_filled_path(kind: &str, reason: &str, trader_caused: bool) -> &'static str {
    if reason == "SlippageExceeded" && (kind == "open" || kind == "close") {
        "not_filled.price_bound"
    } else if trader_caused {
        "not_filled.trader_caused"
    } else {
        "not_filled.others"
    }
}

/// The keeper fee invariant 17 allows on a resolution of an order that
/// snapshotted `fee` and reserved `reserved`: on a keeper's fill the whole
/// fee, or less only when the order could not pay it (then nothing comes
/// back: `refund` 0); on a miss the trader caused `min(fee, reserved)`, from
/// the reserve; otherwise, and whenever the owner executes, none (D57 (5)).
pub fn fee_allowed(by: Executor, fee: u64, reserved: u64, outcome: &Outcome, trader_caused_rule: bool) -> bool {
    match (by, outcome) {
        (Executor::Owner, o) => o.keeper_fee() == 0,
        (Executor::Keeper, Outcome::Filled { keeper_fee, refund, .. }) => *keeper_fee == fee || (*keeper_fee < fee && *refund == 0),
        (Executor::Keeper, Outcome::NotFilled { keeper_fee, .. }) => *keeper_fee == if trader_caused_rule { fee.min(reserved) } else { 0 },
        (Executor::Keeper, Outcome::Cancelled { .. }) => true,
    }
}

impl Sim {
    // --- who ---------------------------------------------------------------------------

    pub fn who_key(&self, who: Who) -> Pubkey {
        match who {
            Who::Agent(i) => self.agents[i].t.key(),
            Who::Lp(l) => self.lps[l].lp.key(),
        }
    }

    pub fn who_kp(&self, who: Who) -> Keypair {
        match who {
            Who::Agent(i) => self.agents[i].t.kp.insecure_clone(),
            Who::Lp(l) => self.lps[l].lp.kp.insecure_clone(),
        }
    }

    pub fn who_user(&self, who: Who) -> Pubkey {
        match who {
            Who::Agent(i) => self.agents[i].t.user,
            Who::Lp(l) => self.lps[l].user,
        }
    }

    pub fn keys(&self, st: &St, who: Who, position: Pubkey) -> Keys {
        Keys { owner: self.who_key(who), market: self.chain.base.market, position, feed_id: st.m.pyth_feed_id, oracle_program: st.m.oracle_program }
    }

    pub async fn expect_order(&mut self, label: &str, address: Pubkey, model: &PendingOrder) -> Option<PendingOrder> {
        let chain: Option<PendingOrder> = try_load(self.chain.base(), address).await;
        let (tick, now) = (self.tick, self.now);
        let diffs = chain.as_ref().map(|c| model::diff_order(c, model));
        self.checks.check(tick, now, "9_settlement_accounting", diffs.as_ref().map_or(false, |d| d.is_empty()), || {
            format!("{}: order {} differs from the model: {:?}", label, address, diffs)
        });
        chain
    }

    /// The commit's BadDebtWrittenOff, against the model's write-off.
    fn check_written_off(&mut self, label: &str, logs: &[String], want: u64) {
        let got: Vec<u64> = events::<BadDebtWrittenOff>(logs).iter().map(|e| e.amount).collect();
        let want: Vec<u64> = if want > 0 { vec![want] } else { vec![] };
        let (tick, now) = (self.tick, self.now);
        self.checks.check(tick, now, "9b_bad_debt_accounting", got == want, || format!("{}: BadDebtWrittenOff {:?}, model {:?}", label, got, want));
        if !want.is_empty() {
            self.hit(format!("{}.write_off", label.trim_end_matches("_probe")));
            self.pool_stats.written_off += want[0];
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn track_pending(&mut self, address: Pubkey, kind: OrderKind, who: Who, position: Pubkey, position_idx: Option<usize>, st0: &St, order: PendingOrder, label: &str) -> usize {
        let pi = self.ledger.pending.len();
        let self_execute = self.rng.gen_bool(SELF_EXECUTE);
        // A close that does not raise the real |net| at its commit is never
        // refused there (`reserved_close_caps`, the exit-cap rule), so
        // invariant 15 does not judge it at its commit either
        let close_raises = kind == OrderKind::Close
            && model::view(&st0.pool, &st0.m, self.px, self.now).is_ok_and(|v| crate::metrics::close_raises_net(v.net, order.side, order.size));
        self.ledger.pending.push(TrackedPending {
            address, kind, who, position, position_idx, committed_at: self.now, anchor_publish_time: self.published_at,
            anchor_price: self.px, min_delay: orders::min_delay(&st0.m), window: orders::publish_window(&st0.m), keeper_fee: st0.m.keeper_fee,
            reserved: order.reserved, label: label.to_string(), order, live: true, end: None, ended_at: 0, withheld: None, self_execute,
            commit_judged: kind == OrderKind::Open || close_raises,
        });
        self.metrics.orders_committed += 1;
        pi
    }

    // --- commits --------------------------------------------------------------------------

    /// commit_order for agent `agent`, predicted and checked; the pending
    /// order's ledger index when it landed.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_open(&mut self, agent: usize, side: Side, size: u64, leverage: u32, acceptable_price: u64, max_collateral: u64, label: &str) -> Option<usize> {
        let who = Who::Agent(agent);
        let (owner, user) = (self.who_key(who), self.who_user(who));
        let market = self.chain.base.market;
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let st0 = st.clone();
        let nonce = u.order_nonce + 1;
        let position = order_position_pda(&owner, &market, nonce);
        let keys = self.keys(&st, who, position);
        let params = open_params(nonce, side as u8, size, leverage, acceptable_price, max_collateral);
        let res = orders::commit_order(&mut st, &mut u, &self.ov(), self.now, &params, &keys);
        let predicted = res.as_ref().err().copied();
        if !self.should_send(label, predicted) {
            return None;
        }
        let ix = commit_order_ix(&self.chain.base, &owner, params);
        let kp = self.who_kp(who);
        let ok = self.run(label, &[ix], &[&kp], predicted).await.ok()?;
        let address = order_pda(&owner, &market, nonce);
        let Ok(c) = res else {
            // Landed against the prediction (invariant 10 has it): track what the engine did
            self.resync().await;
            let o: PendingOrder = load(self.chain.base(), address).await;
            return Some(self.track_pending(address, OrderKind::Open, who, position, None, &st0, o, label));
        };
        self.expect_st(label, &st).await;
        self.expect_user(label, user, &u).await;
        self.expect_position(label, position, c.position.as_ref().expect("an Opening position")).await;
        let o = self.expect_order(label, address, &c.order).await.unwrap_or(c.order.clone());
        self.check_written_off(label, &ok.logs, c.written_off);
        if c.applied_params {
            self.hit("commit.applied_pool_params");
        }
        self.hit("commit_order");
        Some(self.track_pending(address, OrderKind::Open, who, position, None, &st0, o, label))
    }

    /// commit_close of tracked position `idx` by its owner (0: no price bound).
    pub async fn commit_close(&mut self, idx: usize, acceptable_price: u64, label: &str) -> Option<usize> {
        let who = Who::Agent(self.ledger.positions[idx].owner);
        let (owner, user) = (self.who_key(who), self.who_user(who));
        let market = self.chain.base.market;
        let address_p = self.ledger.positions[idx].address;
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let mut p: Position = load(self.chain.base(), address_p).await;
        let st0 = st.clone();
        let nonce = u.order_nonce + 1;
        let keys = self.keys(&st, who, address_p);
        let res = orders::commit_close(&mut st, &mut u, &mut p, &self.ov(), self.now, nonce, acceptable_price, &keys);
        let predicted = res.as_ref().err().copied();
        if !self.should_send(label, predicted) {
            return None;
        }
        let ix = commit_close_ix(&self.chain.base, &owner, address_p, close_params(nonce, acceptable_price), None);
        let kp = self.who_kp(who);
        let ok = self.run(label, &[ix], &[&kp], predicted).await.ok()?;
        let address = order_pda(&owner, &market, nonce);
        let Ok(c) = res else {
            self.resync().await;
            let after: Position = load(self.chain.base(), address_p).await;
            self.ledger.update(idx, after);
            let o: PendingOrder = load(self.chain.base(), address).await;
            return Some(self.track_pending(address, OrderKind::Close, who, address_p, Some(idx), &st0, o, label));
        };
        self.expect_st(label, &st).await;
        self.expect_user(label, user, &u).await;
        let after = self.expect_position(label, address_p, &p).await;
        self.ledger.update(idx, after);
        let o = self.expect_order(label, address, &c.order).await.unwrap_or(c.order.clone());
        self.check_written_off(label, &ok.logs, 0);
        if c.applied_params {
            self.hit("commit.applied_pool_params");
        }
        self.hit("commit_close");
        Some(self.track_pending(address, OrderKind::Close, who, address_p, Some(idx), &st0, o, label))
    }

    /// The LP's free balance topped up from its wallet to `need` (D57 (8));
    /// false when the wallet cannot.
    pub async fn lp_fund(&mut self, l: usize, need: u64) -> bool {
        let free = self.lp_user(l).await.collateral_balance;
        if free >= need {
            return true;
        }
        let t = self.lp_trader(l);
        if token_balance(self.chain.base(), t.tokens).await < need - free {
            return false;
        }
        self.deposit_for(&t, need - free, "deposit").await
    }

    /// commit_lp_deposit of `amount` by LP wallet `l`, its free balance
    /// topped up from its wallet first (amount and keeper fee).
    pub async fn commit_lp_deposit(&mut self, l: usize, amount: u64, min_shares_out: u64, label: &str) -> Option<usize> {
        let who = Who::Lp(l);
        let fee = self.market().await.keeper_fee;
        if !self.lp_fund(l, amount.saturating_add(fee)).await {
            return None;
        }
        let (owner, user) = (self.who_key(who), self.who_user(who));
        let market = self.chain.base.market;
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let st0 = st.clone();
        let nonce = u.order_nonce + 1;
        let position = self.lps[l].lp.position;
        let keys = self.keys(&st, who, position);
        let res = orders::commit_lp_deposit(&mut st, &mut u, self.published_at, self.now, nonce, amount, min_shares_out, &keys);
        let predicted = res.as_ref().err().copied();
        if !self.should_send(label, predicted) {
            return None;
        }
        let ix = commit_deposit_ix(&self.chain.base, &owner, nonce, amount, min_shares_out);
        let kp = self.who_kp(who);
        let pre = self.st().await;
        let ok = self.run(label, &[ix], &[&kp], predicted).await.ok()?;
        let address = order_pda(&owner, &market, nonce);
        let Ok(c) = res else {
            self.resync().await;
            let o: PendingOrder = load(self.chain.base(), address).await;
            return Some(self.track_pending(address, OrderKind::LpDeposit, who, position, None, &st0, o, label));
        };
        self.check_lp_gates(label, crate::actions::LpFlow::Deposit, &pre, None, c.order.target_time, false);
        self.expect_st(label, &st).await;
        self.expect_user(label, user, &u).await;
        let o = self.expect_order(label, address, &c.order).await.unwrap_or(c.order.clone());
        self.check_written_off(label, &ok.logs, c.written_off);
        self.hit("commit_lp_deposit");
        Some(self.track_pending(address, OrderKind::LpDeposit, who, position, None, &st0, o, label))
    }

    /// commit_lp_withdraw by LP wallet `l`: the claim of its matured request.
    pub async fn commit_lp_claim(&mut self, l: usize, label: &str) -> Option<usize> {
        let who = Who::Lp(l);
        let (owner, user) = (self.who_key(who), self.who_user(who));
        let market = self.chain.base.market;
        let (mut st, mut u, mut pos) = (self.st().await, self.user_at(user).await, self.lp_position(l).await);
        let st0 = st.clone();
        let pre_pos = pos.clone();
        let nonce = u.order_nonce + 1;
        let position = self.lps[l].lp.position;
        let keys = self.keys(&st, who, position);
        let res = orders::commit_lp_withdraw(&mut st, &mut u, &mut pos, &self.ov(), self.now, nonce, &keys);
        let predicted = res.as_ref().err().copied();
        if !self.should_send(label, predicted) {
            return None;
        }
        let ix = commit_claim_ix(&self.chain.base, &owner, nonce);
        let kp = self.who_kp(who);
        let pre = self.st().await;
        let ok = self.run(label, &[ix], &[&kp], predicted).await.ok()?;
        let address = order_pda(&owner, &market, nonce);
        let Ok(c) = res else {
            self.resync().await;
            let o: PendingOrder = load(self.chain.base(), address).await;
            return Some(self.track_pending(address, OrderKind::LpWithdraw, who, position, None, &st0, o, label));
        };
        self.check_lp_gates(label, crate::actions::LpFlow::Withdraw, &pre, Some(&pre_pos), c.order.target_time, false);
        self.expect_st(label, &st).await;
        self.expect_user(label, user, &u).await;
        self.expect_lp(label, l, &pos).await;
        let o = self.expect_order(label, address, &c.order).await.unwrap_or(c.order.clone());
        self.check_written_off(label, &ok.logs, c.written_off);
        self.hit("commit_lp_withdraw");
        Some(self.track_pending(address, OrderKind::LpWithdraw, who, position, None, &st0, o, label))
    }

    pub async fn expect_lp(&mut self, label: &str, l: usize, model: &LpPosition) {
        let chain = self.lp_position(l).await;
        let diffs = model::diff_lp(&chain, model);
        let (tick, now) = (self.tick, self.now);
        self.checks.check(tick, now, "9_settlement_accounting", diffs.is_empty(), || {
            format!("{}: LpPosition of {} differs from the model: {}", label, self.lps[l].name, diffs.join("; "))
        });
    }

    // --- executions and cancellations ---------------------------------------------------

    /// The outcome event the transaction emitted, decoded: Filled,
    /// NotFilled or Cancelled with the fields the model predicts.
    fn chain_outcome(logs: &[String]) -> Option<Outcome> {
        let f = events::<OrderExecuted>(logs);
        let n = events::<OrderNotFilled>(logs);
        let c = events::<OrderCancelled>(logs);
        if f.len() + n.len() + c.len() != 1 {
            return None;
        }
        if let Some(e) = f.first() {
            return Some(Outcome::Filled {
                keeper_fee: e.keeper_fee, refund: e.refund, publish_time: e.publish_time, prev_publish_time: e.prev_publish_time,
                oracle_price: e.oracle_price, fill_price: e.fill_price, exec_price: e.exec_price,
            });
        }
        if let Some(e) = n.first() {
            let reason = perps_error_name(e.reason).unwrap_or("unknown");
            return Some(Outcome::NotFilled {
                reason, trader_caused: e.trader_caused, keeper_fee: e.keeper_fee, refund: e.refund, publish_time: e.publish_time,
                oracle_price: e.oracle_price, exec_price: e.exec_price,
            });
        }
        c.first().map(|e| Outcome::Cancelled { cause: e.cause, refund: e.refund })
    }

    /// Put `posted` where the execution reads it: the pinned account (the
    /// only one trusted under the sim's oracle program, D57), or another
    /// account for the probes. Returns the account.
    fn post(&mut self, posted: &Posted) -> Pubkey {
        let u = posted.update.u;
        let view = update_view(posted.feed_id, u.price as i64 * 100, u.conf * 100, -8, u.publish_time, u.prev_publish_time);
        let data = if posted.update.full { view.to_bytes() } else { view.to_partial_bytes(1) };
        let owner = if posted.update.owner_ok { PYTH_PROGRAM } else { Pubkey::new_unique() };
        let account = feed_account(data, owner);
        if posted.update.pinned {
            let oracle = self.chain.base.oracle;
            self.chain.base.ctx.set_account(&oracle, &AccountSharedData::from(account));
            if posted.update.owner_ok && posted.update.full && posted.feed_id == OIL_FEED_ID {
                self.pinned = u;
                self.px = u.price;
                self.conf = u.conf;
                self.published_at = u.publish_time;
            }
            oracle
        } else {
            post_update(self.chain.base(), &view, owner)
        }
    }

    /// Execute live order `pi` at the clock as it is, with `posted` in
    /// place, by `by`: predicted and checked against the model, and (when it
    /// resolved) against invariant 17. Returns the outcome when it landed.
    pub async fn execute_pending(&mut self, pi: usize, posted: Posted, by: Executor, label: &str) -> Option<Outcome> {
        let t = self.ledger.pending[pi].clone();
        let o = t.order.clone();
        let who = t.who;
        let user = self.who_user(who);
        let account = self.post(&posted);
        let keeper_user = self.keeper.user;
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let pre = st.clone();
        let mut k: Option<UserAccount> = if by == Executor::Keeper { Some(self.user_at(keeper_user).await) } else { None };
        let (executor_kp, executor_key) = match by {
            Executor::Keeper => (self.keeper.kp.insecure_clone(), self.keeper.key()),
            Executor::Owner => (self.who_kp(who), self.who_key(who)),
        };
        let lp = matches!(t.kind, OrderKind::LpDeposit | OrderKind::LpWithdraw);
        let (mut pos, mut lpos): (Option<Position>, Option<LpPosition>) = if lp {
            (None, Some(load(self.chain.base(), t.position).await))
        } else {
            (try_load(self.chain.base(), t.position).await, None)
        };
        let before_pos = pos.clone();
        let causes = CauseState::of(&pre.m, &o, before_pos.as_ref(), lpos.as_ref());
        let now = self.now;
        let res = match t.kind {
            OrderKind::Open => orders::execute_open(&mut st, &mut u, k.as_mut(), &o, &mut pos, &posted.update, now),
            OrderKind::Close => match pos.as_mut() {
                Some(p) => orders::execute_close(&mut st, &mut u, k.as_mut(), &o, p, &posted.update, now),
                None => Err(crate::predict::core("AccountNotInitialized")),
            },
            OrderKind::LpDeposit => orders::execute_deposit(&mut st, &mut u, k.as_mut(), &o, lpos.as_mut().unwrap(), &posted.update, now),
            OrderKind::LpWithdraw => orders::execute_claim(&mut st, &mut u, k.as_mut(), &o, lpos.as_mut().unwrap(), &posted.update, now),
        };
        let predicted: Option<Rej> = res.as_ref().err().copied();
        if !self.should_send(label, predicted) {
            return None;
        }
        let ix = if lp {
            execute_lp_ix(&self.chain.base, &executor_key, t.address, &o, account, by == Executor::Keeper)
        } else {
            execute_order_ix(&self.chain.base, &executor_key, t.address, &o, account, by == Executor::Keeper)
        };
        let ok = self.run(label, &[ix], &[&executor_kp], predicted).await.ok()?;
        let chain = Self::chain_outcome(&ok.logs);
        let Ok(ex) = res else {
            self.resync().await;
            self.after_unmodelled_resolution(pi, chain.clone()).await;
            return chain;
        };
        // Accounts: market, pool, the owner's and the keeper's UserAccounts,
        // the Position (an open's gone unless filled) or LpPosition, the order
        // gone. Invariant 15's tracker tells a close its commit did not judge
        self.exit_rule_fill = t.kind == OrderKind::Close && !t.commit_judged;
        self.expect_st(label, &st).await;
        self.exit_rule_fill = false;
        self.expect_user(label, user, &u).await;
        if let Some(k) = &k {
            self.expect_user(label, keeper_user, k).await;
        }
        let mut after_pos: Option<Position> = None;
        match (t.kind, &pos) {
            (OrderKind::Open, Some(p)) => after_pos = Some(self.expect_position(label, t.position, p).await),
            (OrderKind::Open, None) => {
                let gone = !exists(self.chain.base(), t.position).await;
                let (tick, n) = (self.tick, self.now);
                self.checks.check(tick, n, "9_settlement_accounting", gone, || format!("{}: an unfilled open's Position {} is still there", label, t.position));
            }
            (OrderKind::Close, Some(p)) => after_pos = Some(self.expect_position(label, t.position, p).await),
            _ => {}
        }
        if let Some(lpos) = &lpos {
            let l = match who {
                Who::Lp(l) => l,
                Who::Agent(_) => unreachable!("LP orders are LP wallets'"),
            };
            self.expect_lp(label, l, lpos).await;
        }
        let gone = !exists(self.chain.base(), t.address).await;
        let (tick, n) = (self.tick, self.now);
        self.checks.check(tick, n, "9_settlement_accounting", gone, || format!("{}: order {} still open after its execution", label, t.address));
        let deficits: Vec<Deficit> = ex.close.and_then(|c| c.deficit).into_iter().collect();
        self.check_events(label, &ok.logs, ex.funding, &deficits);
        self.check_written_off(label, &ok.logs, ex.written_off);
        self.checks.check(tick, n, "9_settlement_accounting", chain.as_ref() == Some(&ex.outcome), || {
            format!("{} of {} ({:?}): outcome {:?}, model {:?}", label, t.address, t.kind, chain, ex.outcome)
        });
        let outcome = chain.clone().unwrap_or(ex.outcome.clone());
        self.check_fill_window(pi, &outcome, by, posted.update.u, &causes);
        self.resolved(pi, &outcome, by);
        // The ledger: the open's new position, the close's settlement, the LP's flow
        match (&outcome, t.kind) {
            (Outcome::Filled { exec_price, oracle_price, .. }, OrderKind::Open) => {
                let Who::Agent(agent) = who else { unreachable!() };
                let p = after_pos.expect("a filled open's position");
                let (_, notional, margin, fee) = ex.open.unwrap_or_default();
                // No house position is born below IM at the fill price (spec 2.2, at t*)
                let (im, _) = model::margin_ratios(&st.m, o.target_time);
                let ratio = model::margin_ratio_bps(&p, *oracle_price, st.m.cumulative_funding);
                self.checks.check(tick, n, "8_fill_accounting", p.execution_source == ExecutionSource::OrderBook && ratio >= im as i128 && p.collateral == margin, || {
                    format!("{}: position {} born at {} bps of IM {} at the fill price {}", label, t.position, ratio, im, oracle_price)
                });
                self.ledger.add_position(t.position, agent, Route::House, self.tick, p);
                self.metrics.record_volume(Route::House, notional);
                self.pool_stats.open_fees += fee;
                self.pool_stats.house_opens += 1;
                self.agents[agent].stats.opens += 1;
                self.hit("execute.open.filled");
                if *exec_price != *oracle_price {
                    self.hit("execute.open.skew_impact");
                }
            }
            (Outcome::Filled { .. }, OrderKind::Close) => {
                let idx = t.position_idx.expect("a close's position");
                let before = before_pos.expect("a close's position before");
                let out = ex.close.expect("a close fill's realization");
                let after = after_pos.expect("the closed position");
                let ev: Vec<u64> = events::<PositionClosed>(&ok.logs).iter().map(|e| e.payout).collect();
                self.checks.check(tick, n, "9_settlement_accounting", ev == vec![out.payout], || format!("{}: PositionClosed payouts {:?}, model {}", label, ev, out.payout));
                self.ledger.update(idx, after);
                self.last_close = Some((idx, out));
                self.record_close_piece(idx, &before, &out, out.payout as i128, st.m.cumulative_funding, false);
                self.check_pair(idx).await;
                self.metrics.record_close(out.fee, out.deficit.map_or(0, |d| d.d));
                self.hit("execute.close.filled");
                if out.exec != out.mark {
                    self.hit("execute.close.skew_impact");
                }
                if out.solvency_hc + out.bad_debt_hc > 0 {
                    self.hit("close.haircut");
                }
                if let Some(d) = out.deficit {
                    self.hit("close.deficit");
                    self.record_bad_debt("close", idx, &d);
                }
                if let Who::Agent(a) = who {
                    let ag = &mut self.agents[a];
                    ag.stats.closes += 1;
                    ag.stats.fees_paid += out.fee;
                    if let Some(book) = ag.mm.as_mut() {
                        book.econ.close_fees += out.fee;
                    }
                }
            }
            (Outcome::Filled { .. }, OrderKind::LpDeposit | OrderKind::LpWithdraw) => {
                let Who::Lp(l) = who else { unreachable!() };
                let flow = if t.kind == OrderKind::LpDeposit { crate::actions::LpFlow::Deposit } else { crate::actions::LpFlow::Withdraw };
                self.check_lp_gates(label, flow, &pre, None, o.target_time, true);
                let chain_pos = self.lp_position(l).await;
                self.pool_stats.lp_flows.push(json!({
                    "time": n, "tick": tick, "lp": self.lps[l].name, "what": if t.kind == OrderKind::LpDeposit { "lp_deposit" } else { "lp_claim" },
                    "shares": chain_pos.shares, "pending": chain_pos.pending_shares, "amount": ex.lp,
                }));
                self.hit(if t.kind == OrderKind::LpDeposit { "execute.lp_deposit" } else { "execute.lp_withdraw" });
            }
            (Outcome::NotFilled { .. }, OrderKind::Close) => {
                if let (Some(idx), Some(p)) = (t.position_idx, after_pos) {
                    self.ledger.update(idx, p);
                }
            }
            (Outcome::Cancelled { .. }, OrderKind::Close) => {
                if let (Some(idx), Some(p)) = (t.position_idx, after_pos) {
                    self.ledger.update(idx, p);
                }
            }
            _ => {}
        }
        Some(outcome)
    }

    /// cancel_expired (or cancel_expired_lp) of live order `pi` by the keeper.
    pub async fn cancel_pending(&mut self, pi: usize, label: &str) -> Option<Outcome> {
        let t = self.ledger.pending[pi].clone();
        let o = t.order.clone();
        let user = self.who_user(t.who);
        let lp = matches!(t.kind, OrderKind::LpDeposit | OrderKind::LpWithdraw);
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let mut pos: Option<Position> = if lp { None } else { try_load(self.chain.base(), t.position).await };
        let mut lpos: Option<LpPosition> = if lp { Some(load(self.chain.base(), t.position).await) } else { None };
        let causes = CauseState::of(&st.m, &o, pos.as_ref(), lpos.as_ref());
        let now = self.now;
        let res = if lp { orders::cancel_expired_lp(&st.m, &mut u, &o, lpos.as_mut().unwrap(), now) } else { orders::cancel_expired(&mut st, &mut u, &o, &mut pos, now) };
        let predicted = res.as_ref().err().copied();
        if !self.should_send(label, predicted) {
            return None;
        }
        let signer = self.keeper.key();
        let ix = if lp { cancel_lp_ix(&self.chain.base, &signer, t.address, &o) } else { cancel_expired_ix(&self.chain.base, &signer, t.address, &o) };
        let kp = self.keeper.kp.insecure_clone();
        let ok = self.run(label, &[ix], &[&kp], predicted).await.ok()?;
        let chain = Self::chain_outcome(&ok.logs);
        let Ok(outcome) = res else {
            self.resync().await;
            self.after_unmodelled_resolution(pi, chain.clone()).await;
            return chain;
        };
        self.expect_st(label, &st).await;
        self.expect_user(label, user, &u).await;
        match (t.kind, &pos) {
            (OrderKind::Open, _) => {
                let gone = !exists(self.chain.base(), t.position).await;
                let (tick, n) = (self.tick, self.now);
                self.checks.check(tick, n, "9_settlement_accounting", gone, || format!("{}: a cancelled open's Position {} is still there", label, t.position));
            }
            (OrderKind::Close, Some(p)) => {
                let after = self.expect_position(label, t.position, p).await;
                if let Some(idx) = t.position_idx {
                    self.ledger.update(idx, after);
                }
            }
            _ => {}
        }
        if let (Some(lpos), Who::Lp(l)) = (&lpos, t.who) {
            self.expect_lp(label, l, lpos).await;
        }
        let (tick, n) = (self.tick, self.now);
        self.checks.check(tick, n, "9_settlement_accounting", chain.as_ref() == Some(&outcome), || {
            format!("{} of {} ({:?}): outcome {:?}, model {:?}", label, t.address, t.kind, chain, outcome)
        });
        let outcome = chain.unwrap_or(outcome);
        self.check_fill_window(pi, &outcome, Executor::Keeper, PythUpdate { price: 0, conf: 0, publish_time: 0, prev_publish_time: 0 }, &causes);
        self.resolved(pi, &outcome, Executor::Keeper);
        Some(outcome)
    }

    /// An execution or cancellation that landed against a predicted
    /// rejection: the order is resolved however the chain says.
    async fn after_unmodelled_resolution(&mut self, pi: usize, outcome: Option<Outcome>) {
        let t = self.ledger.pending[pi].clone();
        if exists(self.chain.base(), t.address).await {
            return;
        }
        if let Some(idx) = t.position_idx {
            let after: Position = load(self.chain.base(), t.position).await;
            self.ledger.update(idx, after);
        }
        if let (Some(o), OrderKind::Open, Who::Agent(a)) = (&outcome, t.kind, t.who) {
            if matches!(o, Outcome::Filled { .. }) {
                if let Some(p) = try_load::<Position>(self.chain.base(), t.position).await {
                    self.ledger.add_position(t.position, a, Route::House, self.tick, p);
                }
            }
        }
        let o = outcome.unwrap_or(Outcome::Cancelled { cause: u8::MAX, refund: 0 });
        self.resolved(pi, &o, Executor::Keeper);
    }

    /// Mark order `pi` resolved with `outcome`, for the ledger and the report.
    fn resolved(&mut self, pi: usize, outcome: &Outcome, by: Executor) {
        let now = self.now;
        let t = &mut self.ledger.pending[pi];
        t.live = false;
        t.ended_at = now;
        let kind = match t.kind {
            OrderKind::Open => "open",
            OrderKind::Close => "close",
            OrderKind::LpDeposit => "lp_deposit",
            OrderKind::LpWithdraw => "lp_withdraw",
        };
        let latency = now - t.t_star();
        t.end = Some(match outcome {
            Outcome::Filled { keeper_fee, publish_time, oracle_price, .. } => PendingEnd::Filled { keeper_fee: *keeper_fee, publish_time: *publish_time, price: *oracle_price },
            Outcome::NotFilled { reason, keeper_fee, .. } => PendingEnd::NotFilled { reason: reason.to_string(), keeper_fee: *keeper_fee },
            Outcome::Cancelled { cause, .. } => PendingEnd::Cancelled { cause: *cause },
        });
        let m = &mut self.metrics;
        match outcome {
            Outcome::Filled { keeper_fee, .. } => {
                m.orders_filled += 1;
                m.keeper_fees += keeper_fee;
                m.fill_latency.push(latency);
            }
            Outcome::NotFilled { reason, keeper_fee, trader_caused, .. } => {
                *m.not_filled.entry(format!("{}:{}", kind, reason)).or_default() += 1;
                m.keeper_fees += keeper_fee;
                *m.paths.entry(not_filled_path(kind, reason, *trader_caused).to_string()).or_default() += 1;
                *m.paths.entry(format!("not_filled.{}", reason)).or_default() += 1;
            }
            Outcome::Cancelled { cause, .. } => {
                m.pending_cancelled += 1;
                *m.paths.entry("cancel_expired".to_string()).or_default() += 1;
                *m.paths.entry(format!("cancel_expired.cause{}", cause)).or_default() += 1;
                if let Some(px) = self.ledger.pending[pi].withheld {
                    let t = &self.ledger.pending[pi];
                    m.withheld_orders.push(json!({
                        "order": t.address.to_string(), "kind": kind, "label": t.label, "target_time": t.t_star(), "would_be_fill_price": px as f64 / 1e6,
                        "price_at_commit": t.anchor_price as f64 / 1e6,
                    }));
                }
            }
        }
        if by == Executor::Owner && !matches!(outcome, Outcome::Cancelled { .. }) {
            *m.paths.entry("execute.by_owner".to_string()).or_default() += 1;
        }
        if outcome.keeper_fee() > 0 {
            *m.paths.entry("execute.keeper_fee".to_string()).or_default() += 1;
        }
    }

    /// Invariant 17 (fatal), apart from the model: the resolution of order
    /// `pi` by `by` with the update `u` it passed; `causes`: the accounts an
    /// early cancellation's cause depends on, before the transaction.
    fn check_fill_window(&mut self, pi: usize, outcome: &Outcome, by: Executor, u: PythUpdate, causes: &CauseState) {
        let t = self.ledger.pending[pi].clone();
        let (tick, now) = (self.tick, self.now);
        // t* and the deadline from what the sim knew at the commit (D57)
        let t_star = t.t_star();
        let deadline = t.deadline();
        let window = t.window;
        self.checks.check(tick, now, FILL_WINDOW, t.order.target_time == t_star && t.order.exec_deadline == deadline, || {
            format!("order {} ({:?}): engine t* {} and deadline {}, recomputed {} and {}", t.address, t.kind, t.order.target_time, t.order.exec_deadline, t_star, deadline)
        });
        let trader_set = |reason: &str| crate::orders::trader_caused(t.kind, reason);
        match outcome {
            Outcome::Filled { keeper_fee, publish_time, prev_publish_time, oracle_price, .. } => {
                // In the window, at the sim's own Pythnet update for that second
                let in_window = *prev_publish_time < t_star && t_star <= *publish_time && *publish_time <= t_star + window;
                let pythnet = self.oracle.update_at(*publish_time);
                let same = pythnet.map_or(false, |p| p.prev_publish_time == *prev_publish_time && p.price == *oracle_price) && u.publish_time == *publish_time;
                let timely = now >= t_star && now < deadline;
                // The fee: the keeper's whole fee on a fill (less only when the
                // order could not pay it), never on the owner's own
                let fee_ok = fee_allowed(by, t.keeper_fee, t.reserved, outcome, false);
                self.checks.check(tick, now, FILL_WINDOW, in_window && same && timely && fee_ok, || {
                    format!("order {} ({:?}) filled at {} (prev {}, price {}; Pythnet {:?}) for t* {} window {}, at {} (deadline {}), fee {} by {:?}",
                        t.address, t.kind, publish_time, prev_publish_time, oracle_price, pythnet, t_star, window, now, deadline, keeper_fee, by)
                });
            }
            Outcome::NotFilled { reason, trader_caused, keeper_fee, refund, publish_time, oracle_price, .. } => {
                let caused = trader_set(reason);
                // In the window, at the sim's own Pythnet update for that
                // second (its price, unless validate_price refused it: 0)
                let in_window = u.prev_publish_time < t_star && t_star <= *publish_time && *publish_time <= t_star + window;
                let pythnet = self.oracle.update_at(*publish_time);
                let same = pythnet.map_or(false, |p| p.prev_publish_time == u.prev_publish_time && (*oracle_price == 0 || p.price == *oracle_price))
                    && u.publish_time == *publish_time;
                let fee_ok = *trader_caused == caused && fee_allowed(by, t.keeper_fee, t.reserved, outcome, caused) && keeper_fee + refund == t.reserved;
                let timely = now >= t_star && now < deadline;
                self.checks.check(tick, now, FILL_WINDOW, in_window && same && fee_ok && timely, || {
                    format!("order {} ({:?}) not filled ({}, trader caused {} / rule {}) with fee {} and refund {} of {} by {:?}, update at {} (prev {}, price {}; Pythnet {:?}), t* {}, at {} (deadline {})",
                        t.address, t.kind, reason, trader_caused, caused, keeper_fee, refund, t.reserved, by, publish_time, u.prev_publish_time, oracle_price, pythnet, t_star, now, deadline)
                });
            }
            Outcome::Cancelled { cause, refund } => {
                // At or after the deadline (as expired), or for an early cause
                // that held and applies to the kind; the whole reserve back
                let ok = *refund == t.reserved && cause_holds(t.kind, *cause, now, deadline, causes);
                self.checks.check(tick, now, FILL_WINDOW, ok, || {
                    format!("order {} ({:?}) cancelled (cause {}) at {} with deadline {}, refund {} of {}, before it {:?}", t.address, t.kind, cause, now, deadline, refund, t.reserved, causes)
                });
            }
        }
    }

    // --- the execute phase ---------------------------------------------------------------

    /// The executor's pass over the live orders (see the module docs).
    /// `prompt`: execute everything as soon as it can, with no lag beyond a
    /// second and nothing withheld (the probes' and the unwind's own orders).
    pub async fn execute_phase(&mut self, prompt: bool) {
        self.phase(prompt, None).await
    }

    /// Execute every live order now, promptly (the probes and the unwind).
    pub async fn resolve_now(&mut self) {
        self.phase(true, None).await
    }

    /// Execute (or cancel at their deadlines) just the orders `which`,
    /// promptly: a probe's own orders, before anything else cranks funding
    /// or moves the pool.
    pub async fn resolve_orders(&mut self, which: &[usize]) {
        self.phase(true, Some(which)).await
    }

    async fn phase(&mut self, prompt: bool, only: Option<&[usize]>) {
        let mut live = match only {
            Some(w) => w.iter().copied().filter(|&i| self.ledger.pending[i].live).collect(),
            None => self.ledger.live_pending(),
        };
        live.sort_by_key(|&i| (self.ledger.pending[i].order.target_time, i));
        let m = self.market().await;
        let mut waiting: Vec<usize> = Vec::new();
        for pi in live {
            if !self.ledger.pending[pi].live {
                continue;
            }
            let t = self.ledger.pending[pi].clone();
            let deadline = t.order.exec_deadline;
            // Past its deadline, or withheld by an earlier pass: cancelled
            if self.now >= deadline || t.withheld.is_some() {
                waiting.push(pi);
                continue;
            }
            // Price-free resolutions need no update: settled markets, a
            // pause since an open's or a deposit's commit
            let price_free = model::settled(&m)
                || (matches!(t.kind, OrderKind::Open | OrderKind::LpDeposit) && orders::pause_cancels(&m, t.committed_at));
            let window_end = deadline - orders::EXEC_GRACE_SECS;
            let update = self.oracle.first_update_at_or_after(t.order.target_time, window_end);
            if price_free {
                let at = self.now.max(t.order.target_time);
                if at < deadline && at <= self.tick_end {
                    self.move_clock(at).await;
                    let upd = update.unwrap_or(self.pinned);
                    let label = if matches!(t.kind, OrderKind::LpDeposit | OrderKind::LpWithdraw) { "execute_lp_order" } else { "execute_order" };
                    self.execute_pending(pi, Posted::qualifying(upd), Executor::Keeper, label).await;
                    continue;
                }
                waiting.push(pi);
                continue;
            }
            let Some(u) = update else {
                // No update inside the window (an outage): it can only expire
                waiting.push(pi);
                continue;
            };
            let lag = if prompt { self.rng.gen_range(0..=1) } else { self.rng.gen_range(1..=5) };
            let at = self.now.max(t.order.target_time + lag).max(u.publish_time);
            if at >= deadline || at > self.tick_end {
                waiting.push(pi);
                continue;
            }
            if !prompt && self.withhold(pi, &u) {
                self.ledger.pending[pi].withheld = Some(u.price);
                waiting.push(pi);
                continue;
            }
            self.move_clock(at).await;
            let by = if self.ledger.pending[pi].self_execute { Executor::Owner } else { Executor::Keeper };
            let label = if matches!(t.kind, OrderKind::LpDeposit | OrderKind::LpWithdraw) { "execute_lp_order" } else { "execute_order" };
            self.execute_pending(pi, Posted::qualifying(u), by, label).await;
        }
        // Withheld or unexecutable orders: cancelled at their deadline when it
        // falls inside the tick, else by a later pass
        waiting.sort_by_key(|&i| (self.ledger.pending[i].order.exec_deadline, i));
        for pi in waiting {
            if !self.ledger.pending[pi].live {
                continue;
            }
            let deadline = self.ledger.pending[pi].order.exec_deadline;
            let at = self.now.max(deadline);
            if at > self.tick_end {
                continue;
            }
            self.move_clock(at).await;
            let label = if matches!(self.ledger.pending[pi].kind, OrderKind::LpDeposit | OrderKind::LpWithdraw) { "cancel_expired_lp" } else { "cancel_expired" };
            let out = self.cancel_pending(pi, label).await;
            if self.ledger.pending[pi].withheld.is_some() {
                self.keeper_withheld(pi, out).await;
            }
        }
        self.heartbeat();
    }

    /// Whether the executor withholds order `pi`, whose qualifying update is
    /// `u`: now and then at random, and once in the adversarial scenario an
    /// order that turned in its trader's favour (`keeper_withholds`).
    fn withhold(&mut self, pi: usize, u: &PythUpdate) -> bool {
        let t = &self.ledger.pending[pi];
        if self.cfg.scenario == crate::scenario::Scenario::Adversarial && !self.adversary.done.contains("keeper_withholds") {
            let buy = match t.kind {
                OrderKind::Open => t.order.side == Side::Long,
                OrderKind::Close => t.order.side == Side::Short,
                _ => return self.rng.gen_bool(WITHHOLD),
            };
            let favourable = if buy { u.price < t.anchor_price } else { u.price > t.anchor_price };
            if favourable && matches!(t.who, Who::Agent(_)) {
                self.adversary.done.insert("keeper_withholds");
                self.adversary.withholding = Some(pi);
                return true;
            }
        }
        self.rng.gen_bool(WITHHOLD)
    }

    /// The keeper_withholds probe's check: the withheld order expired and
    /// cancel_expired gave the whole reserve back with no fee.
    async fn keeper_withheld(&mut self, pi: usize, out: Option<Outcome>) {
        self.hit("execute.withheld");
        if self.adversary.withholding != Some(pi) {
            return;
        }
        self.adversary.withholding = None;
        let t = self.ledger.pending[pi].clone();
        let ok = matches!(out, Some(Outcome::Cancelled { cause: orders::CAUSE_EXPIRED, refund }) if refund == t.reserved);
        self.probe_check("keeper_withholds", ok, || {
            format!("withheld {:?} (would have filled at {:?} against {} at the commit): {:?}", t.kind, t.withheld, t.anchor_price, out)
        });
    }

    // --- collateral -----------------------------------------------------------------------

    /// deposit_collateral of `amount` from `t`'s wallet, checked.
    pub async fn deposit_for(&mut self, t: &Trader, amount: u64, label: &str) -> bool {
        if amount == 0 {
            return true;
        }
        let (mut st, mut u) = (self.st().await, self.user_at(t.user).await);
        let predicted = model::deposit(&mut st, &mut u, amount).err();
        let ix = deposit_ix(&self.chain.base, t, amount);
        if self.run(label, &[ix], &[&t.kp], predicted).await.is_err() {
            return false;
        }
        self.vault_expected += amount as i128;
        self.expect_st(label, &st).await;
        self.expect_user(label, t.user, &u).await;
        true
    }

    /// withdraw_collateral of `amount` to `t`'s wallet, checked: the free
    /// balance and the wallet move by exactly it.
    pub async fn withdraw_for(&mut self, t: &Trader, amount: u64, label: &str) -> bool {
        let free = self.user_at(t.user).await.collateral_balance;
        let vault = vault_token_balance(self.chain.base()).await;
        let (mut st, mut u) = (self.st().await, self.user_at(t.user).await);
        let predicted = crate::predict::withdraw(free, amount, vault).or(model::withdraw(&mut st, &mut u, amount).err());
        let wallet = token_balance(self.chain.base(), t.tokens).await;
        let accounts = perps_core::accounts::WithdrawCollateral {
            owner: t.key(), user_account: t.user, market: self.chain.base.market, vault: self.chain.base.vault,
            vault_token_account: self.chain.base.vault_token, user_token_account: t.tokens, token_program: spl_token::ID,
            lp_pool: self.chain.base.lp_pool,
        };
        let ix = ix(perps_core::ID, accounts, perps_core::instruction::WithdrawCollateral { amount });
        if self.run(label, &[ix], &[&t.kp], predicted).await.is_err() {
            return false;
        }
        self.expect_st(label, &st).await;
        self.expect_user(label, t.user, &u).await;
        let after_free = self.user_at(t.user).await.collateral_balance;
        let paid = token_balance(self.chain.base(), t.tokens).await as i128 - wallet as i128;
        let (tick, now) = (self.tick, self.now);
        self.checks.check(tick, now, "9_settlement_accounting", paid == amount as i128 && after_free + amount == free, || {
            format!("withdraw of {} from {}: wallet +{}, free {} -> {}", amount, free, paid, free, after_free)
        });
        self.vault_expected -= amount as i128;
        true
    }

    /// The LP's free balance back to its wallet, when it has no order pending.
    pub async fn lp_sweep_free(&mut self, l: usize) -> bool {
        if self.ledger.any_pending(Who::Lp(l)) {
            return true;
        }
        let free = self.lp_user(l).await.collateral_balance;
        if free == 0 {
            return true;
        }
        let t = self.lp_trader(l);
        self.withdraw_for(&t, free, "withdraw").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_000;

    /// Review finding (invariant 17): an early cancellation must name a cause
    /// that held before the transaction and applies to the order's kind,
    /// and one at or after the deadline must be the expiry.
    #[test]
    fn cancellation_causes_must_hold() {
        let none = CauseState { still_closes: true, claim_live: true, ..Default::default() };
        let paused = CauseState { paused_since_commit: true, ..none };
        let settled = CauseState { settled: true, ..none };
        let deadline = T + 48;
        for kind in [OrderKind::Open, OrderKind::Close, OrderKind::LpDeposit, OrderKind::LpWithdraw] {
            assert!(cause_holds(kind, orders::CAUSE_EXPIRED, deadline, deadline, &none));
            assert!(!cause_holds(kind, orders::CAUSE_EXPIRED, deadline - 1, deadline, &none));
            // At or after the deadline the program reports the expiry first
            assert!(!cause_holds(kind, orders::CAUSE_SETTLED, deadline, deadline, &settled));
            assert!(cause_holds(kind, orders::CAUSE_SETTLED, T, deadline, &settled));
            assert!(!cause_holds(kind, orders::CAUSE_SETTLED, T, deadline, &none));
            // A pause cancels only opens and LP deposits, and only one since the commit
            let pause_applies = matches!(kind, OrderKind::Open | OrderKind::LpDeposit);
            assert_eq!(cause_holds(kind, orders::CAUSE_PAUSED, T, deadline, &paused), pause_applies, "{:?}", kind);
            assert!(!cause_holds(kind, orders::CAUSE_PAUSED, T, deadline, &none));
            assert!(!cause_holds(kind, 9, T, deadline, &settled));
        }
        let gone = CauseState { still_closes: false, claim_live: false, ..Default::default() };
        assert!(cause_holds(OrderKind::Close, orders::CAUSE_POSITION_GONE, T, deadline, &gone));
        assert!(!cause_holds(OrderKind::Close, orders::CAUSE_POSITION_GONE, T, deadline, &none));
        assert!(!cause_holds(OrderKind::Open, orders::CAUSE_POSITION_GONE, T, deadline, &gone));
        assert!(cause_holds(OrderKind::LpWithdraw, orders::CAUSE_CLAIM_GONE, T, deadline, &gone));
        assert!(!cause_holds(OrderKind::LpWithdraw, orders::CAUSE_CLAIM_GONE, T, deadline, &none));
        assert!(!cause_holds(OrderKind::LpDeposit, orders::CAUSE_CLAIM_GONE, T, deadline, &gone));
    }

    /// Review finding (invariant 17): a keeper's fill carries the whole fee
    /// unless the order could not pay it, a trader-caused miss `min(fee,
    /// reserve)`, any other miss none; the owner never pays one.
    #[test]
    fn the_keeper_fee_is_exact() {
        let fill = |keeper_fee: u64, refund: u64| Outcome::Filled { keeper_fee, refund, publish_time: T, prev_publish_time: T - 1, oracle_price: 1, fill_price: 1, exec_price: 1 };
        let miss = |keeper_fee: u64| Outcome::NotFilled { reason: "SlippageExceeded", trader_caused: true, keeper_fee, refund: 0, publish_time: T, oracle_price: 1, exec_price: 1 };
        let fee = 100_000;
        assert!(fee_allowed(Executor::Keeper, fee, 900_000, &fill(fee, 800_000), false));
        // A program that stopped charging on fills would pass `fee <= keeper_fee`
        assert!(!fee_allowed(Executor::Keeper, fee, 900_000, &fill(0, 900_000), false));
        assert!(!fee_allowed(Executor::Keeper, fee, 900_000, &fill(fee + 1, 0), false));
        // A close with no payout and 40,000 reserved pays what it has, nothing back
        assert!(fee_allowed(Executor::Keeper, fee, 40_000, &fill(40_000, 0), false));
        assert!(!fee_allowed(Executor::Keeper, fee, 40_000, &fill(30_000, 10_000), false));
        assert!(fee_allowed(Executor::Keeper, fee, 900_000, &miss(fee), true));
        assert!(fee_allowed(Executor::Keeper, fee, 40_000, &miss(40_000), true));
        assert!(!fee_allowed(Executor::Keeper, fee, 900_000, &miss(0), true));
        assert!(!fee_allowed(Executor::Keeper, fee, 900_000, &miss(fee), false));
        assert!(fee_allowed(Executor::Keeper, fee, 900_000, &miss(0), false));
        assert!(fee_allowed(Executor::Owner, fee, 900_000, &fill(0, 900_000), false));
        assert!(!fee_allowed(Executor::Owner, fee, 900_000, &fill(fee, 800_000), false));
    }

    /// Review finding: `not_filled.price_bound` counts only misses on an
    /// open's or a close's own price bound.
    #[test]
    fn only_price_bound_misses_count_as_price_bound() {
        assert_eq!(not_filled_path("open", "SlippageExceeded", true), "not_filled.price_bound");
        assert_eq!(not_filled_path("close", "SlippageExceeded", true), "not_filled.price_bound");
        assert_eq!(not_filled_path("open", "MaxCollateralExceeded", true), "not_filled.trader_caused");
        assert_eq!(not_filled_path("open", "PositionTooSmall", true), "not_filled.trader_caused");
        assert_eq!(not_filled_path("lp_deposit", "SlippageExceeded", false), "not_filled.others");
        assert_eq!(not_filled_path("close", "ProfitCloseQuiet", false), "not_filled.others");
    }
}
