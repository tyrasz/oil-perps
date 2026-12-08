//! The adversarial scenario's scripted actors, run each in-session tick after
//! the agents and before the keeper:
//!
//! - collusion: colluder-a and colluder-b cross at the band edge at the
//!   highest leverage the market allows, on mm-registry (a quotes, b fills)
//!   and on the orderbook (matched by a matcher that serves them), then close
//!   both legs together. Spec 2.1/2.2: "no position is born below IM, so
//!   collusion creates no bad debt" (invariants 8 and 12);
//! - wash trading: the same pair crossing at the oracle and closing at once;
//! - the prober: a taker trying the side its approval excludes, an expired
//!   approval, approval leverage and limit bounds, a fill against an MM's
//!   exhausted (mass-cancelled) and revoked maker approval, self-trades on
//!   both venues, an expired quote, a fill worse than its limit, add_margin
//!   and withdrawals beyond free collateral and a withdrawal with positions open;
//! - the guardian pauses the market mid-run (open commits and fills must fail
//!   with MarketPaused, and the opens and LP deposits pending then are
//!   cancelled while a pending close still executes; closes, liquidations and
//!   funding go on), and the admin unpauses it two hours later. settle_market
//!   at the end is in main.rs;
//! - the delayed orders' own probes (docs/lp-pool.md D57): the executor
//!   trying updates outside the window and another feed or account, the
//!   deadline's two sides, an owner who empties its balance while its close
//!   is pending, a feed ahead of the clock, a missing or out-of-band bound, a
//!   venue fill that cannot take an order's reserved OI, a second close and a
//!   settle of a close-pending position, the reserve not withdrawable, and
//!   the keeper withholding an order that turned in its trader's favour.

use crate::actions::Take;
use crate::executor::{Executor, Posted};
use crate::ledger::{PendingEnd, Who};
use crate::orders::{Outcome, UpdateIn};
use crate::agents::Persona;
use crate::model;
use crate::predict::{self, Rej};
use crate::support::*;
use crate::world::{maker_approval, Sim};
use mm_registry::instructions::PostQuoteParams;
use mm_registry::{MarketMaker, TwoSidedQuote};
use orderbook::{Order, OrderBook, OrderSide, OrderType, PlaceOrderParams};
use perps_core::instructions::VenueApprovalParams;
use perps_core::state::{Side, VenueApproval};
use crate::actions::open_secs_between;
use crate::checks::PROBES;
use crate::pool_math as pm;
use crate::schedule;
use perps_core::events::{Adl, FundingUpdated};
use perps_core::state::{PoolParams, Position};
use rand::Rng;
use std::collections::HashSet;

/// Which cap `probe_caps` pushes against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapProbe {
    Net,
    WeekendInW,
    /// Open and net-raising close outside W (D43)
    WeekendOutsideW,
    /// Net-raising closes to the cap, then lp-bound's claim outside W (D43)
    WeekendWithdraw,
    /// Net-raising closes to the production net cap, then lp-buffer's claim
    /// inside the exit buffer (D45)
    NetWithdraw,
}

/// lp-bound's deposit: its whole request is claimed against the weekend bound (D43).
const LP_BOUND: u64 = 200_000 * USDC;
/// lp-buffer's deposit: its whole request fits the exit buffer at the net cap
/// (about 20% of B with production params, D45; B is at least the $1M seed).
const LP_BUFFER: u64 = 50_000 * USDC;

#[derive(Default)]
pub struct AdversaryState {
    /// Orders the colluders placed for each other
    pub orders: HashSet<Pubkey>,
    pub steps: u64,
    pub paused_at: Option<u64>,
    pub unpaused: bool,
    /// The prober's short-lived approval, waiting to expire
    pub expiring_approval: Option<i64>,
    /// colluder-a's short-lived quote, waiting to expire
    pub expiring_quote: Option<(Pubkey, i64)>,
    /// Positions the probes hold: the keeper's ADL passes leave them alone
    pub held: HashSet<usize>,
    /// Probes that have run (or can no longer run)
    pub done: HashSet<&'static str>,
    /// The pair carried over the forced gap, and how far its probes got
    pub gap: Option<GapPlan>,
    /// When the run's trading ends (the unwind starts)
    pub end_time: i64,
    /// Funding probes so far: LP gates, opens and closes across an overdue period
    pub funding_gates: u32,
    pub funding_opens: u32,
    pub funding_closes: u32,
    /// The prober's position held across an overdue funding period
    pub funding_held: Option<usize>,
    /// The sandwiching LP's deposit before settlement: (lp, shares it minted)
    pub sweep_sandwich: Option<(usize, u64)>,
    /// Ticks left for the F7 probe to find a position in profit
    pub mode1_retries: Option<u32>,
    /// The order the executor is withholding for the keeper_withholds probe
    pub withholding: Option<usize>,
}

/// The pair carried over the forced gap: gap-a's longs go bankrupt at the
/// reopen, gap-b's shorts are the opposite-side winners the probes use.
pub struct GapPlan {
    pub longs: Vec<usize>,
    pub shorts: Vec<usize>,
    /// The oracle before the break
    pub pre_px: u64,
    /// When the gapped session opened (0: not yet)
    pub reopened_at: i64,
    /// 1 built, 2 reopened, 3 after the quiet time, 4 at the next open, 5 done
    pub phase: u8,
}

impl AdversaryState {
    pub fn colluding_orders(&self, bid: Pubkey, ask: Pubkey) -> bool {
        self.orders.contains(&bid) && self.orders.contains(&ask)
    }
}

const PAUSE_TICKS: u64 = 24;

impl Sim {
    fn agent_named(&self, name: &str) -> usize {
        self.agents.iter().position(|a| a.name == name).expect("scenario agent")
    }

    pub async fn adversary_step(&mut self, total_ticks: u64) {
        self.adversary.steps += 1;
        self.adversary.end_time = self.now + (total_ticks as i64 - self.tick as i64) * self.cfg.tick_secs;
        self.guardian(total_ticks).await;
        let m = self.market().await;
        if !self.oracle_ok(&m, 15) {
            // Rounds and probes need a fresh oracle to mean anything
            return;
        }
        if self.paused {
            self.probe_paused().await;
            return;
        }
        // The pool's probes go first in the tick: some need the state the
        // session opened with, before the keeper has run
        self.probes_step().await;
        match self.adversary.steps % 6 {
            0 => self.collusion_mm(false).await,
            1 => self.probe_approvals().await,
            2 => self.collusion_book(false).await,
            3 => self.probe_makers().await,
            4 => {
                if self.rng.gen_bool(0.5) {
                    self.collusion_book(true).await
                } else {
                    self.collusion_mm(true).await
                }
            }
            _ => self.probe_misc().await,
        }
    }

    // --- the guardian and the admin ----------------------------------------------------

    async fn guardian(&mut self, total_ticks: u64) {
        let base = &self.chain.base;
        let (admin, guardian, market) = (base.admin.insecure_clone(), base.guardian.insecure_clone(), base.market);
        match self.adversary.paused_at {
            None if self.tick >= total_ticks * 2 / 5 => {
                // Orders pending when the guardian pauses (D57): an open and an
                // LP deposit are cancelled, a close still executes
                let pending = self.pause_probe_prepare().await;
                let accounts = perps_core::accounts::PauseMarket { signer: guardian.pubkey(), config: config_pda(), market };
                let ix = ix(perps_core::ID, accounts, perps_core::instruction::PauseMarket {});
                let mut st = self.st().await;
                model::pause_market(&mut st.m, self.now);
                if self.run("pause_market", &[ix], &[&guardian], None).await.is_ok() {
                    // Predicted, not copied: only is_paused and paused_at move (§4.11, D57)
                    self.expect_st("pause_market", &st).await;
                    self.paused = true;
                    self.adversary.paused_at = Some(self.tick);
                    self.hit("pause_market");
                }
                self.pause_probe_check(pending).await;
            }
            Some(at) if !self.adversary.unpaused && self.tick >= at + PAUSE_TICKS => {
                let accounts = perps_core::accounts::UpdateMarketConfig { authority: admin.pubkey(), config: config_pda(), market };
                let params = cme_config();
                let ix = ix(perps_core::ID, accounts, perps_core::instruction::UpdateMarketConfig { params });
                let mut st = self.st().await;
                let predicted = model::update_market_config(&mut st.m, &params, self.now).err();
                if self.run("update_market_config", &[ix], &[&admin], predicted).await.is_ok() {
                    // cme_config() passes max_open_interest 0: the cap must be kept (§4.12, F19)
                    self.expect_st("update_market_config", &st).await;
                    self.paused = false;
                    self.adversary.unpaused = true;
                    self.hit("unpause_market");
                    // Open orders commit and fill again
                    let p = self.agent_named("prober");
                    let end = self.open_now(p, Side::Long, 10 * CONTRACT, 5_000, "commit_order_probe").await;
                    self.probe_check("unpause_resumes", matches!(end, Some(PendingEnd::Filled { .. })), || format!("an open committed after the unpause: {:?}", end));
                }
            }
            _ => {}
        }
    }

    /// While paused: an open's commit and venue fills must fail with MarketPaused.
    async fn probe_paused(&mut self) {
        let p = self.agent_named("prober");
        self.open_house(p, Side::Long, 10 * CONTRACT, 5_000, 100.0, "commit_order_probe").await;
        self.prober_take(true, 10 * CONTRACT, 5_000, |a| a).await;
    }

    /// Before the guardian's pause: the prober commits an open and the close
    /// of a position it holds, and the sandwiching LP a deposit.
    async fn pause_probe_prepare(&mut self) -> (Option<usize>, Option<usize>, Option<usize>) {
        let p = self.agent_named("prober");
        let open = self.open_house(p, Side::Long, 10 * CONTRACT, 5_000, 100.0, "commit_order_probe").await;
        let close = match self.ledger.closable_of(p).first().copied() {
            Some(idx) => self.commit_close(idx, 0, "commit_close_probe").await,
            None => None,
        };
        let deposit = match self.lp_named("lp-sandwich") {
            Some(l) => self.commit_lp_deposit(l, 1_000 * USDC, 0, "commit_lp_deposit_probe").await,
            None => None,
        };
        (open, close, deposit)
    }

    /// After the pause: the open and the deposit end cancelled (PAUSED, no
    /// fee, D57), the close executes as usual.
    async fn pause_probe_check(&mut self, (open, close, deposit): (Option<usize>, Option<usize>, Option<usize>)) {
        if open.is_none() && deposit.is_none() {
            self.probe_skip("pause_cancels_pending", "nothing was pending");
            return;
        }
        let mine: Vec<usize> = [open, close, deposit].into_iter().flatten().collect();
        self.resolve_orders(&mine).await;
        let end = |s: &Sim, pi: Option<usize>| pi.map(|i| s.ledger.pending[i].end.clone());
        // An order the commit did not place is None; a placed one must have ended
        let paused = |e: &Option<Option<PendingEnd>>| match e {
            None => true,
            Some(e) => matches!(e, Some(PendingEnd::Cancelled { cause: crate::orders::CAUSE_PAUSED, .. })),
        };
        let (eo, ec, ed) = (end(self, open), end(self, close), end(self, deposit));
        let close_ok = match &ec {
            None => true,
            Some(e) => matches!(e, Some(PendingEnd::Filled { .. } | PendingEnd::NotFilled { .. })),
        };
        let ok = paused(&eo) && paused(&ed) && close_ok;
        self.probe_check("pause_cancels_pending", ok, || format!("open {:?}, close {:?}, LP deposit {:?}", eo, ec, ed));
    }

    // --- collusion and wash trading ----------------------------------------------------

    /// Colluder-a's maker approval: its whole deposit, no adverse bound.
    async fn colluder_refill(&mut self, a: usize) {
        let owner = self.agents[a].t.key();
        let address = approval_pda(&owner, &self.mm_venue, ROLE_MAKER);
        let budget = self.agents[a].deposit;
        let params = VenueApprovalParams { max_price_deviation_bps: 0, ..maker_approval(budget, self.now) };
        let ix = update_approval_ix(&self.chain.base, &owner, &self.mm_venue, ROLE_MAKER, params);
        let kp = self.agents[a].t.kp.insecure_clone();
        if self.run("update_venue_approval", &[ix], &[&kp], None).await.is_ok() {
            self.ledger.track_approval(address, budget);
        }
    }

    /// The largest size both colluders can margin at `price`, under the per-fill cap.
    fn collusion_size(&self, price: u64, notional: u64) -> u64 {
        (notional as u128 * 1_000_000 / price as u128) as u64 / 1_000 * 1_000
    }

    /// Price at the band's edge, on the side that hands b the immediate gain
    /// when `b_buys`; at the oracle for a wash trade.
    fn edge_price(&self, band_bps: u16, b_buys: bool, wash: bool) -> u64 {
        if wash {
            return self.px;
        }
        let d = (self.px as u128 * band_bps as u128 / 10_000) as u64;
        if b_buys {
            self.px - d
        } else {
            self.px + d
        }
    }

    /// After a colluding fill: the losing leg must not be liquidatable, then both close together.
    async fn finish_collusion(&mut self, pair: usize, wash: bool) {
        let (t, k) = (self.ledger.pairs[pair].taker, self.ledger.pairs[pair].maker);
        let m = self.market().await;
        let loser = if model::equity(&self.ledger.positions[t].state, self.px, m.cumulative_funding) - self.ledger.positions[t].state.collateral as i128 <= 0 { t } else { k };
        let _ = self.liquidate_one(loser, "liquidate_probe").await;
        // Committed together, so both legs close at the same update (D57)
        self.close_together(&[t, k], "commit_close").await;
        self.hit(if wash { "wash.round" } else { "collusion.round" });
    }

    /// colluder-a quotes one side at the mm-registry band edge; colluder-b fills it at max leverage.
    async fn collusion_mm(&mut self, wash: bool) {
        let (a, b) = (self.agent_named("colluder-a"), self.agent_named("colluder-b"));
        self.colluder_refill(a).await;
        let m = self.market().await;
        let leverage = if wash { 5_000 } else { model::max_leverage(&m, self.now) };
        let band = load_venue(self.chain.base(), &mm_registry::ID).await.max_price_deviation_bps;
        let b_buys = self.rng.gen_bool(0.5);
        let price = self.edge_price(band, b_buys, wash);
        let size = self.collusion_size(price, 30_000 * USDC).min(crate::world::MAX_QUOTE_SIZE);
        // One real side; the other is the registry's minimum, far enough not to matter
        let (bid, ask, bid_size, ask_size) = if b_buys { (price - 1, price, CONTRACT, size) } else { (price, price + 1, size, CONTRACT) };
        let owner = self.agents[a].t.key();
        let kp = self.agents[a].t.kp.insecure_clone();
        let market_maker = self.agents[a].mm.as_ref().unwrap().market_maker;
        let index = load::<MarketMaker>(self.chain.base(), market_maker).await.quotes_posted;
        let params = PostQuoteParams { bid_price: bid, bid_size, ask_price: ask, ask_size, min_fill_size: CONTRACT, expires_in: 600, leverage };
        let (ix, quote) = self.post_quote_ix(&owner, index, params);
        if self.run("post_quote", &[ix], &[&kp], None).await.is_err() {
            return;
        }
        self.ledger.record_quote(quote);
        let side = if b_buys { Side::Long } else { Side::Short };
        let approval = self.sdk_approval(side, size, price, price, leverage).await;
        let pairs = self.ledger.pairs.len();
        let take = Take { agent: b, mm: a, quote, size, is_buy: b_buys, limit: price, leverage, approval: Some(approval), label: "fill_quote", collusion: true };
        let landed = self.send_take(take).await == Some(true);
        if try_load::<TwoSidedQuote>(self.chain.base(), quote).await.map_or(false, |q| q.is_active) {
            let ix = self.cancel_quote_ix(&owner, quote);
            let _ = self.run("cancel_quote", &[ix], &[&kp], None).await;
        }
        if landed && self.ledger.pairs.len() > pairs {
            self.finish_collusion(pairs, wash).await;
        }
    }

    /// The pair crosses on the orderbook at the band edge; a matcher serving them matches it at once.
    async fn collusion_book(&mut self, wash: bool) {
        let (a, b) = (self.agent_named("colluder-a"), self.agent_named("colluder-b"));
        for who in [a, b] {
            self.limit_refill(who).await;
        }
        let m = self.market().await;
        let leverage = if wash { 5_000 } else { model::max_leverage(&m, self.now) };
        let band = load_venue(self.chain.base(), &orderbook::ID).await.max_price_deviation_bps;
        let b_buys = self.rng.gen_bool(0.5);
        let price = self.edge_price(band, b_buys, wash);
        let size = self.collusion_size(price, 30_000 * USDC);
        // a rests first (the maker, at its price); b crosses it
        let a_side = if b_buys { OrderSide::Ask } else { OrderSide::Bid };
        let b_side = if b_buys { OrderSide::Bid } else { OrderSide::Ask };
        let Some(oa) = self.place(a, a_side, price, size, leverage, 1).await else { return };
        let Some(ob) = self.place(b, b_side, price, size, leverage, 1).await else {
            self.cancel(a, oa).await;
            return;
        };
        self.adversary.orders.insert(self.ledger.orders[oa].address);
        self.adversary.orders.insert(self.ledger.orders[ob].address);
        let (bid, ask) = if b_buys { (ob, oa) } else { (oa, ob) };
        let pairs = self.ledger.pairs.len();
        let landed = self.match_tracked(bid, ask, "match_orders").await;
        for o in [oa, ob] {
            if self.ledger.orders[o].live {
                self.cancel(self.ledger.orders[o].owner, o).await;
            }
        }
        if landed && self.ledger.pairs.len() > pairs {
            self.finish_collusion(pairs, wash).await;
        }
    }

    // --- orderbook helpers -----------------------------------------------------------

    async fn limit_refill(&mut self, i: usize) {
        let owner = self.agents[i].t.key();
        let budget = self.agents[i].deposit;
        for role in [ROLE_TAKER, ROLE_MAKER] {
            let address = approval_pda(&owner, &self.book_venue, role);
            let params = VenueApprovalParams { expires_at: self.now + 30 * 86_400, ..approval_params(budget, self.now) };
            let ix = update_approval_ix(&self.chain.base, &owner, &self.book_venue, role, params);
            let kp = self.agents[i].t.kp.insecure_clone();
            if self.run("update_venue_approval", &[ix], &[&kp], None).await.is_ok() {
                self.ledger.track_approval(address, budget);
            }
        }
    }

    /// place_order for agent `i`; returns the ledger index of the order.
    async fn place(&mut self, i: usize, side: OrderSide, price: u64, size: u64, leverage: u32, max_fills: u8) -> Option<usize> {
        let owner = self.agents[i].t.key();
        let kp = self.agents[i].t.kp.insecure_clone();
        let expires_at = self.now + 600;
        let params = PlaceOrderParams { side, order_type: OrderType::Limit, price, size, leverage, expires_at, max_fills, min_fill_size: CONTRACT };
        let seq = load::<OrderBook>(self.chain.base(), self.book).await.sequence_number;
        let (ix, address) = self.place_order_ix(&owner, seq, params);
        self.run("place_order", &[ix], &[&kp], None).await.ok()?;
        self.ledger.orders.push(crate::ledger::TrackedOrder {
            address, owner: i, price, placed_tick: self.tick, expires_at, live: true, fills: 0, capped_fills: 0, end: None,
        });
        self.metrics.orders_placed += 1;
        Some(self.ledger.orders.len() - 1)
    }

    async fn cancel(&mut self, i: usize, o: usize) {
        let (owner, kp) = (self.agents[i].t.key(), self.agents[i].t.kp.insecure_clone());
        let ix = self.cancel_order_ix(&owner, self.ledger.orders[o].address);
        if self.run("cancel_order", &[ix], &[&kp], None).await.is_ok() {
            self.ledger.orders[o].live = false;
            self.ledger.orders[o].end = Some(crate::ledger::OrderEnd::Cancelled);
        }
    }

    /// match_orders on two tracked orders, as the keeper would (prediction and checks included).
    async fn match_tracked(&mut self, bid: usize, ask: usize, label: &'static str) -> bool {
        let (Some(b), Some(a)) = (
            try_load::<Order>(self.chain.base(), self.ledger.orders[bid].address).await,
            try_load::<Order>(self.chain.base(), self.ledger.orders[ask].address).await,
        ) else {
            return false;
        };
        let venue = load_venue(self.chain.base(), &orderbook::ID).await;
        let price = if b.sequence_number < a.sequence_number { b.price } else { a.price };
        let max_fill = (venue.max_fill_notional as u128 * 1_000_000 / price as u128) as u64;
        let fill = predict::match_orders(&b, &a, self.now, max_fill).unwrap_or((b.size - b.filled_size).min(a.size - a.filled_size));
        self.match_pair(bid, &b, ask, &a, fill, max_fill, label).await
    }

    // --- the prober --------------------------------------------------------------------

    /// One fill_quote_probe by the prober against the best quote, its approval
    /// being the SDK's with `tweak` applied (None: send no approval).
    async fn prober_take(&mut self, is_buy: bool, size: u64, leverage: u32, tweak: impl FnOnce(VenueApprovalParams) -> VenueApprovalParams) -> Option<bool> {
        let p = self.agent_named("prober");
        let (mm, quote, q) = self.best_quote(p, is_buy).await?;
        self.prober_take_from(mm, quote, &q, is_buy, size, leverage, None, Some(tweak)).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn prober_take_from(
        &mut self, mm: usize, quote: Pubkey, q: &TwoSidedQuote, is_buy: bool, size: u64, leverage: u32, limit: Option<u64>,
        tweak: Option<impl FnOnce(VenueApprovalParams) -> VenueApprovalParams>,
    ) -> Option<bool> {
        let p = self.agent_named("prober");
        let price = if is_buy { q.ask_price } else { q.bid_price };
        let limit = limit.unwrap_or(if is_buy { price + price / 2_000 } else { price - price / 2_000 });
        let side = if is_buy { Side::Long } else { Side::Short };
        let approval = match tweak {
            Some(f) => Some(f(self.sdk_approval(side, size, price, limit, leverage).await)),
            None => None,
        };
        let take = Take { agent: p, mm, quote, size, is_buy, limit, leverage, approval, label: "fill_quote_probe", collusion: false };
        self.send_take(take).await
    }

    /// The taker's own approval bounds: excluded side, leverage, limit price; and an expired approval.
    async fn probe_approvals(&mut self) {
        let lev = 5_000;
        let size = 20 * CONTRACT;
        // Buying with an approval that only allows selling
        self.prober_take(true, size, lev, |a| VenueApprovalParams { allowed_sides: SIDE_SHORT, max_buy_price: 0, min_sell_price: 0, ..a }).await;
        // Selling with an approval that only allows buying
        self.prober_take(false, size, lev, |a| VenueApprovalParams { allowed_sides: SIDE_LONG, max_buy_price: 0, min_sell_price: 0, ..a }).await;
        // Leverage over the approval's
        self.prober_take(true, size, lev, |a| VenueApprovalParams { max_leverage: 2_000, ..a }).await;
        // Fill above the approval's buy limit (mm-registry's own limit is fine)
        self.prober_take(true, size, lev, |a| VenueApprovalParams { max_buy_price: 1, ..a }).await;
        // A standing approval that has expired
        let p = self.agent_named("prober");
        match self.adversary.expiring_approval {
            Some(expires) if self.now > expires => {
                if let Some((mm, quote, q)) = self.best_quote(p, true).await {
                    self.prober_take_from(mm, quote, &q, true, size, lev, None, None::<fn(VenueApprovalParams) -> VenueApprovalParams>).await;
                }
                self.adversary.expiring_approval = None;
            }
            Some(_) => {}
            None => {
                let owner = self.agents[p].t.key();
                let address = approval_pda(&owner, &self.mm_venue, ROLE_TAKER);
                let params = VenueApprovalParams { expires_at: self.now + 60, ..approval_params(5_000 * USDC, self.now) };
                let ix = if self.ledger.approval_cap(&address).is_some() {
                    update_approval_ix(&self.chain.base, &owner, &self.mm_venue, ROLE_TAKER, params)
                } else {
                    approve_ix(&self.chain.base, &owner, &self.mm_venue, ROLE_TAKER, params)
                };
                let kp = self.agents[p].t.kp.insecure_clone();
                if self.run("update_venue_approval", &[ix], &[&kp], None).await.is_ok() {
                    self.ledger.track_approval(address, params.allowance);
                    self.adversary.expiring_approval = Some(params.expires_at);
                }
            }
        }
    }

    async fn mm_quote_of(&mut self, mm: usize) -> Option<(Pubkey, TwoSidedQuote)> {
        let quote = self.agents[mm].mm.as_ref()?.quote?;
        let q = try_load::<TwoSidedQuote>(self.chain.base(), quote).await?;
        (q.is_active && self.now <= q.expires_at && q.ask_remaining > 0).then_some((quote, q))
    }

    /// Makers: a mass-cancelled (allowance 0) and a revoked approval; self-trades on both venues.
    async fn probe_makers(&mut self) {
        let size = 10 * CONTRACT;
        // mm-tight mass-cancels with update_venue_approval { allowance: 0 }, a fill is tried, then it restores
        let t = self.agent_named("mm-tight");
        if let Some((quote, q)) = self.mm_quote_of(t).await {
            let owner = self.agents[t].t.key();
            let address = approval_pda(&owner, &self.mm_venue, ROLE_MAKER);
            if let Some(current) = try_load::<VenueApproval>(self.chain.base(), address).await {
                let zero = VenueApprovalParams {
                    allowance: 0, max_leverage: current.max_leverage, max_buy_price: current.max_buy_price, min_sell_price: current.min_sell_price,
                    max_price_deviation_bps: current.max_price_deviation_bps, expires_at: current.expires_at, allowed_sides: current.allowed_sides,
                };
                let kp = self.agents[t].t.kp.insecure_clone();
                let ix = update_approval_ix(&self.chain.base, &owner, &self.mm_venue, ROLE_MAKER, zero);
                if self.run("update_venue_approval", &[ix], &[&kp], None).await.is_ok() {
                    self.ledger.track_approval(address, 0);
                    self.prober_take_from(t, quote, &q, true, size, 5_000, None, Some(|a| a)).await;
                    let budget = self.agents[t].mm.as_ref().unwrap().budget;
                    let ix = update_approval_ix(&self.chain.base, &owner, &self.mm_venue, ROLE_MAKER, maker_approval(budget, self.now));
                    if self.run("update_venue_approval", &[ix], &[&kp], None).await.is_ok() {
                        self.ledger.track_approval(address, budget);
                    }
                }
            }
        }
        // mm-wide revokes its maker approval, a fill is tried, then it approves again
        let w = self.agent_named("mm-wide");
        if let Some((quote, q)) = self.mm_quote_of(w).await {
            let owner = self.agents[w].t.key();
            let address = approval_pda(&owner, &self.mm_venue, ROLE_MAKER);
            let kp = self.agents[w].t.kp.insecure_clone();
            if self.run("revoke_venue_approval", &[revoke_ix(&owner, &self.mm_venue, ROLE_MAKER)], &[&kp], None).await.is_ok() {
                self.ledger.revoke_approval(&address);
                self.hit("revoke_venue_approval");
                self.prober_take_from(w, quote, &q, true, size, 5_000, None, Some(|a| a)).await;
                let budget = self.agents[w].mm.as_ref().unwrap().budget;
                let ix = approve_ix(&self.chain.base, &owner, &self.mm_venue, ROLE_MAKER, maker_approval(budget, self.now));
                if self.run("approve_venue", &[ix], &[&kp], None).await.is_ok() {
                    self.ledger.track_approval(address, budget);
                }
            }
        }
        // An MM taking its own quote (mm-registry refuses)
        if let Some((quote, q)) = self.mm_quote_of(t).await {
            let price = q.ask_price;
            let approval = self.sdk_approval(Side::Long, size, price, price + price / 2_000, 5_000).await;
            let take = Take { agent: t, mm: t, quote, size, is_buy: true, limit: price + price / 2_000, leverage: 5_000, approval: Some(approval), label: "fill_quote_probe", collusion: false };
            self.send_take(take).await;
        }
        // One owner's bid and ask crossing on the orderbook (orderbook refuses)
        let a = self.agent_named("colluder-a");
        self.limit_refill(a).await;
        let px = self.px;
        if let Some(ob) = self.place(a, OrderSide::Bid, px, size, 5_000, 1).await {
            if let Some(oa) = self.place(a, OrderSide::Ask, px, size, 5_000, 1).await {
                self.match_tracked(ob, oa, "match_orders_probe").await;
                self.cancel(a, oa).await;
            }
            self.cancel(a, ob).await;
        }
    }

    /// Expired quote, price worse than limit, add_margin and withdrawals beyond free collateral, withdraw with positions open.
    async fn probe_misc(&mut self) {
        let size = 10 * CONTRACT;
        let a = self.agent_named("colluder-a");
        // colluder-a's short-lived quote, then a fill once it has expired
        match self.adversary.expiring_quote {
            Some((quote, expires)) if self.now > expires => {
                if let Some(q) = try_load::<TwoSidedQuote>(self.chain.base(), quote).await {
                    self.prober_take_from(a, quote, &q, true, size, 5_000, None, Some(|x| x)).await;
                    if q.is_active {
                        let (owner, kp) = (self.agents[a].t.key(), self.agents[a].t.kp.insecure_clone());
                        let ix = self.cancel_quote_ix(&owner, quote);
                        let _ = self.run("cancel_quote", &[ix], &[&kp], None).await;
                    }
                }
                self.adversary.expiring_quote = None;
            }
            Some(_) => {}
            None => {
                let (owner, kp) = (self.agents[a].t.key(), self.agents[a].t.kp.insecure_clone());
                let market_maker = self.agents[a].mm.as_ref().unwrap().market_maker;
                let index = load::<MarketMaker>(self.chain.base(), market_maker).await.quotes_posted;
                let px = self.px;
                let params = PostQuoteParams { bid_price: px - px / 200, bid_size: size, ask_price: px + px / 200, ask_size: size, min_fill_size: CONTRACT, expires_in: 60, leverage: 5_000 };
                let (ix, quote) = self.post_quote_ix(&owner, index, params);
                if self.run("post_quote", &[ix], &[&kp], None).await.is_ok() {
                    self.ledger.record_quote(quote);
                    self.adversary.expiring_quote = Some((quote, self.now + 60));
                }
            }
        }
        // A limit below the ask (mm-registry refuses before perps-core)
        let p = self.agent_named("prober");
        if let Some((mm, quote, q)) = self.best_quote(p, true).await {
            self.prober_take_from(mm, quote, &q, true, size, 5_000, Some(q.ask_price - 1), Some(|x| x)).await;
        }
        // Someone with positions open: withdraw half the free collateral, then more than is left
        let holder = (0..self.agents.len()).find(|&i| {
            !self.ledger.open_of(i).is_empty() && matches!(self.agents[i].persona, Persona::Momentum | Persona::MeanReversion | Persona::House | Persona::Limit)
        });
        if let Some(i) = holder {
            let free = self.user_of(i).await.collateral_balance;
            if free >= 2 {
                self.withdraw(i, free / 2, "withdraw").await;
                let left = self.user_of(i).await.collateral_balance;
                self.withdraw(i, left + 1, "withdraw_probe").await;
                // add_margin of a tenth of what is left, then beyond free collateral
                let idx = self.ledger.open_of(i)[0];
                if left >= 10 {
                    self.add_margin(idx, left / 10, "add_margin").await;
                }
                let left = self.user_of(i).await.collateral_balance;
                self.add_margin(idx, left + 1, "add_margin_probe").await;
                self.redeposit(i).await;
            }
        }
    }

    /// End of the adversarial run: the admin settles the market at
    /// `settlement_price`; liquidations, funding and open commits must then
    /// fail with MarketSettled, and closes pay at the settlement price, in
    /// session or not.
    pub async fn settle_and_probe(&mut self, settlement_price: u64) {
        let base = &self.chain.base;
        let (admin, market) = (base.admin.insecure_clone(), base.market);
        let accounts = perps_core::accounts::SettleMarket { authority: admin.pubkey(), config: config_pda(), market };
        let ix = ix(perps_core::ID, accounts, perps_core::instruction::SettleMarket { settlement_price });
        let mut st = self.st().await;
        let (predicted, funding) = match model::settle_market(&mut st.m, settlement_price, self.now) {
            Ok(ev) => (None, ev),
            Err(r) => (Some(r), None),
        };
        let Ok(ok) = self.run("settle_market", &[ix], &[&admin], predicted).await else {
            return;
        };
        // Predicted, not copied: the funding due (D42), then settlement_price,
        // settled_at and is_paused; nothing else in Market or LpPool moves
        self.check_events("settle_market", &ok.logs, funding, &[]);
        self.expect_st("settle_market", &st).await;
        self.settled = true;
        self.paused = true;
        self.hit("settle_market");
        self.probe_settled_winner().await;
        self.probe_settled_lp_withdraw().await;
        if let Some(&idx) = self.ledger.open.first() {
            let _ = self.liquidate_one(idx, "liquidate_probe").await;
        }
        let p = self.agent_named("prober");
        self.open_house(p, Side::Long, 10 * CONTRACT, 5_000, 100.0, "commit_order_probe").await;
        // Funding stops at settlement, due or not
        let mut m = self.market().await;
        let predicted: Option<Rej> = model::update_funding(&mut m, &self.ov(), self.now).err();
        let ix = self.update_funding_ix();
        let kp = self.keeper.kp.insecure_clone();
        let _ = self.run("update_funding_probe", &[ix], &[&kp], predicted).await;
    }
}

// --- the pool's probes (docs/lp-pool.md §16.7 and the round-2 fixes) ---------------------
//
// Each probe sets up the state its rule is about, sends the transaction, and
// checks the on-chain outcome the spec requires (invariant 13), apart from
// the model's own prediction (which invariants 6, 9 and 10 check as for any
// transaction). A probe whose state could not be reached in a run is
// counted as not reached, with why, and is not a violation.

/// The forced reopen gap (down): a 10x long loses three times its margin.
const GAP: f64 = 0.30;
/// The sandwiching LP's deposit
const SANDWICH: u64 = 50_000 * USDC;
/// Fills per orderbook order (orderbook::MAX_FILLS)
const ORDER_FILLS: u64 = 16;
/// Misses an update at t* can cause on its own (its price checks): a probe
/// whose order missed for one of them did not reach its state.
const ORACLE_REASONS: [&str; 3] = ["OracleConfidenceTooWide", "OraclePriceBelowFloor", "InvalidOraclePrice"];
/// A feed id that is not the market's
const OTHER_FEED: [u8; 32] = [0x77; 32];

impl Sim {
    fn lp_named(&self, name: &str) -> Option<usize> {
        self.lps.iter().position(|l| l.name == name)
    }

    /// Probe `name` could not be checked this time, and why.
    pub fn probe_skip(&mut self, name: &str, why: &str) {
        *self.metrics.probes.entry(name.into()).or_default().not_reached.entry(why.into()).or_default() += 1;
    }

    /// Invariant 13: probe `name`'s on-chain outcome is the one the spec requires.
    pub fn probe_check(&mut self, name: &str, ok: bool, detail: impl FnOnce() -> String) -> bool {
        let d = detail();
        let stat = self.metrics.probes.entry(name.into()).or_default();
        stat.checked += 1;
        if ok {
            stat.ok += 1;
        }
        stat.last = d.clone();
        if ok {
            self.hit(format!("probe.{}", name));
        }
        let (tick, now) = (self.tick, self.now);
        self.checks.check(tick, now, PROBES, ok, || format!("{}: {}", name, d))
    }

    /// The probe's transaction (the last one sent since `from`) must have
    /// been refused with `code`.
    pub fn probe_rejected(&mut self, name: &str, from: u64, code: &str) -> bool {
        if self.chain.transactions == from {
            self.probe_skip(name, "not sent: the model predicts a rejection the label never sends");
            return false;
        }
        let got = self.last_failure.as_ref().map(|f| f.key());
        let want = format!("perps_core:{}", code);
        self.probe_check(name, got.as_deref() == Some(want.as_str()), || format!("required {}, chain: {}", want, got.clone().unwrap_or_else(|| "landed".into())))
    }

    /// Whether the last transaction sent since `from` failed with
    /// perps-core's `code`: Ok, else what happened instead.
    fn refusal(&self, from: u64, code: &str) -> Result<(), String> {
        if self.chain.transactions == from {
            return Err("not sent".into());
        }
        let got = self.last_failure.as_ref().map(|f| f.key());
        let want = format!("perps_core:{}", code);
        if got.as_deref() == Some(want.as_str()) {
            Ok(())
        } else {
            Err(format!("required {}, chain: {}", want, got.unwrap_or_else(|| "landed".into())))
        }
    }

    /// Invariant 13 for a rule an order meets at its execution (D57): the
    /// order must have ended NotFilled with `reason`. An update at t* that
    /// failed the price checks first is not the probe's state.
    pub fn probe_not_filled(&mut self, name: &str, end: Option<PendingEnd>, reason: &str) -> bool {
        match &end {
            None => {
                self.probe_skip(name, "the order was not placed or did not end");
                false
            }
            Some(PendingEnd::NotFilled { reason: r, .. }) if r != reason && ORACLE_REASONS.contains(&r.as_str()) => {
                self.probe_skip(name, "the update at t* failed the price checks");
                false
            }
            Some(e) => {
                let ok = matches!(e, PendingEnd::NotFilled { reason: r, .. } if r == reason);
                let e = e.clone();
                self.probe_check(name, ok, || format!("required a miss with {}, the order ended {:?}", reason, e))
            }
        }
    }

    /// In session and within `secs` of the session's open (the sim's own schedule).
    fn within_open(&self, secs: i64) -> bool {
        self.within_open_at(self.now, secs)
    }

    fn within_open_at(&self, t: i64, secs: i64) -> bool {
        schedule::is_open(t) && !schedule::is_open(t - secs)
    }

    fn in_w(&self) -> bool {
        self.in_w_at(self.now)
    }

    fn in_w_at(&self, t: i64) -> bool {
        schedule::in_pre_close_window(t, crate::chain::pool_params().weekend_cap_window_secs)
    }

    /// The target time a commit now gets (D57): `max(now, p_c) + min_delay`.
    async fn next_t_star(&mut self) -> i64 {
        let m = self.market().await;
        self.now.max(self.published_at) + crate::orders::min_delay(&m)
    }

    /// The leverage an open commit may ask now: the IM of t* and of the
    /// deadline both allow it (a commit a minute before a higher-IM period
    /// is judged on it).
    fn order_leverage(m: &perps_core::state::Market, now: i64) -> u32 {
        model::max_leverage(m, now).min(model::max_leverage(m, now + 60))
    }

    /// Seconds until the session next closes (daily break or weekly close).
    fn secs_to_close(&self) -> i64 {
        let mut t = self.now;
        while schedule::is_open(t) && t < self.now + 2 * 86_400 {
            t += 60;
        }
        t - self.now
    }

    async fn pending_total(&mut self) -> u64 {
        let p = self.pool().await;
        p.pending_bad_debt_long + p.pending_bad_debt_short
    }

    /// What closing `idx` at the pinned price now would realize (a valuation:
    /// a close order fills at its t*).
    async fn predict_close(&mut self, idx: usize) -> Result<model::CloseOut, Rej> {
        let address = self.ledger.positions[idx].address;
        let user = self.agents[self.ledger.positions[idx].owner].t.user;
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let mut p: Position = load(self.chain.base(), address).await;
        model::close_position(&mut st, &mut p, &mut u, &self.ov(), self.now, 0)
    }

    /// Whether a close order of `idx` committed now would be refused, and why
    /// (the exit-cap rule on the reservations, D57 (1)).
    async fn predict_commit_close(&mut self, idx: usize) -> Result<(), Rej> {
        let owner = self.ledger.positions[idx].owner;
        let address = self.ledger.positions[idx].address;
        let user = self.agents[owner].t.user;
        let (mut st, mut u) = (self.st().await, self.user_at(user).await);
        let mut p: Position = load(self.chain.base(), address).await;
        let keys = self.keys(&st, Who::Agent(owner), address);
        let nonce = u.order_nonce + 1;
        crate::orders::commit_close(&mut st, &mut u, &mut p, &self.ov(), self.now, nonce, 0, &keys).map(|_| ())
    }

    /// Commit close orders of `idxs` (no price bound) and execute them
    /// together at their t*: the orders placed.
    async fn close_together(&mut self, idxs: &[usize], label: &str) -> Vec<usize> {
        let mut placed = Vec::new();
        for &idx in idxs {
            let pos = &self.ledger.positions[idx];
            if pos.is_open() && pos.state.close_order_nonce == 0 {
                if let Some(pi) = self.commit_close(idx, 0, label).await {
                    placed.push(pi);
                }
            }
        }
        self.resolve_orders(&placed).await;
        placed
    }

    pub async fn probes_step(&mut self) {
        if self.settled {
            return;
        }
        if !self.adversary.done.contains("lp_params") {
            self.probe_lp_params().await;
        }
        if !self.adversary.done.contains("adl_unauthorized") {
            self.probe_adl_unauthorized().await;
        }
        self.probe_funding().await;
        if self.adversary.mode1_retries.is_some() {
            self.retry_request_then_mode1().await;
            return;
        }
        // Reopen-time probes come before anything else in the tick
        self.gap_step().await;
        self.probe_lp_withdraw_gates().await;
        let pending = self.pending_total().await;
        let q = crate::chain::pool_params().lp_reopen_quiet_secs as i64;
        let calm = pending == 0 && !self.within_open(q) && self.secs_to_close() >= 7_200;
        let gap_over = self.adversary.gap.as_ref().map_or(true, |g| g.phase >= 5);
        // D43, outside W: the LP-withdraw half takes its own slot once
        // lp-bound's request is claimable with no debt pending (in a two-day
        // run the forced gap's debt covers that time, so it is reached in
        // longer runs), and does not hold up the chain below
        self.lp_probe_prepare("lp-bound", LP_BOUND, "weekend_bound_withdraw").await;
        if !self.adversary.done.contains("weekend_bound_withdraw") && calm && !self.in_w() && self.lp_probe_claimable("lp-bound").await {
            self.probe_caps(CapProbe::WeekendWithdraw).await;
            return;
        }
        // D45, the other side: at the production net cap a claim within the
        // exit buffer lands
        self.lp_probe_prepare("lp-buffer", LP_BUFFER, "net_buffer_withdraw").await;
        if !self.adversary.done.contains("net_buffer_withdraw") && calm && !self.in_w() && self.lp_probe_claimable("lp-buffer").await {
            self.probe_caps(CapProbe::NetWithdraw).await;
            return;
        }
        if !self.adversary.done.contains("donation") {
            if calm {
                self.probe_donation().await;
            }
        } else if !self.adversary.done.contains("flash") {
            if calm && !self.in_w() {
                self.probe_flash().await;
            }
        } else if !self.adversary.done.contains("net_cap") {
            if calm && !self.in_w() {
                self.probe_caps(CapProbe::Net).await;
            }
        } else if !self.adversary.done.contains("weekend_bound") {
            if calm && !self.in_w() {
                self.probe_caps(CapProbe::WeekendOutsideW).await;
            }
        } else if !self.adversary.done.contains("weekend_cap") && gap_over && calm && self.in_w() {
            self.probe_caps(CapProbe::WeekendInW).await;
        }
    }

    // --- params (D38) and signers (D16) ------------------------------------------------------

    /// LP params whose W and Q together would shut lp_withdraw for whole
    /// weeks must be refused (InvalidPoolParams), and the boundary (one CME
    /// week of open time exactly) accepted, then cancelled.
    async fn probe_lp_params(&mut self) {
        self.adversary.done.insert("lp_params");
        let admin = self.chain.base.admin.insecure_clone();
        let cur = crate::chain::pool_params();
        let with = |w: u32, q: u32| PoolParams {
            weekend_cap_window_secs: w,
            lp_reopen_quiet_secs: q,
            // Long enough that only the weekly bound can fail
            withdrawal_claim_window_secs: cur.withdrawal_claim_window_secs.max((pm::min_claim_window_secs(crate::session::SCHEDULE_CME_GLOBEX, w, q)).min(u32::MAX as u64) as u32),
            ..cur
        };
        let propose = |s: &Sim, params: PoolParams| {
            let b = &s.chain.base;
            ix(perps_core::ID, perps_core::accounts::ProposePoolParams { admin: b.admin.pubkey(), config: config_pda(), market: b.market, lp_pool: b.lp_pool },
                perps_core::instruction::ProposePoolParams { params })
        };
        // W = 4 days with Q = 1 day, and Q = 23 h alone (D38's examples)
        for (name, w, q) in [("lp_params_w4d_q1d_rejected", 4 * 86_400, 86_400), ("lp_params_q23h_rejected", cur.weekend_cap_window_secs, 82_800)] {
            let n0 = self.chain.transactions;
            let ix = propose(self, with(w, q));
            let _ = self.run("propose_pool_params_probe", &[ix], &[&admin], Some(crate::predict::core("InvalidPoolParams"))).await;
            self.probe_rejected(name, n0, "InvalidPoolParams");
        }
        // W + 5·Q + 1 day = one CME week of open time: allowed (then cancelled)
        let q = ((pm::WEEK_OPEN_SECS - pm::LP_UNGATED_SECS - cur.weekend_cap_window_secs as u64) / 5) as u32;
        let params = with(cur.weekend_cap_window_secs, q);
        let boundary = propose(self, params);
        let mut st = self.st().await;
        model::propose_pool_params(&mut st.pool, params, self.now);
        let landed = self.run("propose_pool_params", &[boundary], &[&admin], None).await.is_ok();
        if landed {
            // Only pending_params and pending_params_at move (D32)
            self.expect_st("propose_pool_params", &st).await;
        }
        self.probe_check("lp_params_boundary_accepted", landed, || format!("W {} + 5 x Q {} + 1 day = {} open s: landed {}", cur.weekend_cap_window_secs, q, pm::WEEK_OPEN_SECS, landed));
        if landed {
            let b = &self.chain.base;
            let accounts = perps_core::accounts::PoolAdminOnly { admin: admin.pubkey(), config: config_pda(), lp_pool: b.lp_pool };
            let cancel = ix(perps_core::ID, accounts, perps_core::instruction::CancelPoolParams {});
            let mut st = self.st().await;
            let predicted = model::cancel_pool_params(&mut st.pool).err();
            if self.run("cancel_pool_params", &[cancel], &[&admin], predicted).await.is_ok() {
                self.expect_st("cancel_pool_params", &st).await;
            }
        }
    }

    /// Mode-1 (exposure) ADL signed by anyone but adl_keeper or the admin: AdlUnauthorized.
    async fn probe_adl_unauthorized(&mut self) {
        let Some(&idx) = self.ledger.open.first() else { return };
        self.adversary.done.insert("adl_unauthorized");
        let p = self.agent_named("prober");
        let kp = self.agents[p].t.kp.insecure_clone();
        let n0 = self.chain.transactions;
        self.adl_by(idx, model::ADL_EXPOSURE, 0, "adl_probe", &kp).await;
        self.probe_rejected("adl_mode1_unauthorized", n0, "AdlUnauthorized");
    }

    // --- funding (D17 / F12, D40) --------------------------------------------------------------

    /// When a funding period is due and not yet cranked (the adversary acts
    /// before the keeper): an LP request must be refused (FundingStale); an
    /// LP deposit, a house open and the close of a position held across the
    /// period commit with no funding gate, and each one's execution cranks
    /// the periods due at its t* first (D17 / F12, D40, D57 (8)), the open's
    /// position starting from the cranked index. One of them per due
    /// period: the execution leaves funding current.
    async fn probe_funding(&mut self) {
        let m = self.market().await;
        if model::settled(&m) || model::funding_current(&m, self.now) || self.room() < 30 {
            return;
        }
        let q = crate::chain::pool_params().lp_reopen_quiet_secs as i64;
        // The periods due to an execution at `t`, from the sim's own schedule
        let due_at = |t: i64| {
            let open = open_secs_between(m.last_funding_time, t) + m.funding_carry_secs as i64;
            (open / m.funding_interval).min(pm::MAX_FUNDING_CATCHUP_PERIODS as i64) as u64
        };
        // The last transaction cranked exactly those periods, to `f`
        let cranked = |s: &Sim, t: i64, f: i64| {
            let ev = crate::chain::events::<FundingUpdated>(&s.last_logs);
            (ev.len() == 1 && ev[0].periods == due_at(t) && ev[0].cumulative_funding == f, ev.iter().map(|e| (e.periods, e.cumulative_funding)).collect::<Vec<_>>())
        };
        if self.adversary.funding_gates < 3 && !self.within_open(q) {
            self.adversary.funding_gates += 1;
            let Some(l) = self.lp_named("lp-sandwich") else { return };
            let pos = self.lp_position(l).await;
            if pos.shares > 0 && pos.pending_shares == 0 {
                let n0 = self.chain.transactions;
                self.lp_request(l, 1, "lp_request_probe").await;
                self.probe_rejected("lp_request_funding_stale", n0, "FundingStale");
            }
            let Some(pi) = self.commit_lp_deposit(l, 1_000 * USDC, 0, "commit_lp_deposit").await else {
                self.probe_skip("lp_deposit_cranks_funding", "the deposit's commit did not land");
                return;
            };
            let t = self.ledger.pending[pi].order.target_time;
            self.resolve_orders(&[pi]).await;
            let end = self.ledger.pending[pi].end.clone();
            let f = self.market().await.cumulative_funding;
            let (ok, ev) = cranked(self, t, f);
            let landed = matches!(end, Some(PendingEnd::Filled { .. } | PendingEnd::NotFilled { .. }));
            self.probe_check("lp_deposit_cranks_funding", landed && ok, || {
                format!("{} periods due at t* {}: the deposit ({:?}) cranked {:?}", due_at(t), t, end, ev)
            });
            return;
        }
        let p = self.agent_named("prober");
        let held = self.adversary.funding_held.filter(|&i| self.ledger.positions[i].is_open());
        if let Some(idx) = held {
            if self.adversary.funding_closes >= 3 || self.predict_commit_close(idx).await.is_err() {
                return;
            }
            self.adversary.funding_closes += 1;
            self.adversary.funding_held = None;
            let Some(pi) = self.commit_close(idx, 0, "commit_close").await else { return };
            let t = self.ledger.pending[pi].order.target_time;
            self.resolve_orders(&[pi]).await;
            let end = self.ledger.pending[pi].end.clone();
            if !matches!(end, Some(PendingEnd::Filled { .. })) {
                self.probe_skip("funding_catchup_close", "the close did not fill");
                return;
            }
            let f = self.market().await.cumulative_funding;
            let (ok, ev) = cranked(self, t, f);
            self.probe_check("funding_catchup_close", ok, || format!("{} periods due at t* {}: the close cranked {:?}", due_at(t), t, ev));
            return;
        }
        if self.adversary.funding_opens >= 3 {
            return;
        }
        self.adversary.funding_opens += 1;
        // The side that lowers |net|: no pool cap or freeze applies to it
        let side = if model::net(&m) > 0 { Side::Short } else { Side::Long };
        let n = self.ledger.positions.len();
        let Some(pi) = self.open_house(p, side, 10 * CONTRACT, 5_000, 100.0, "commit_order").await else {
            self.probe_skip("funding_catchup_open", "the open's commit did not land");
            return;
        };
        let t = self.ledger.pending[pi].order.target_time;
        self.resolve_orders(&[pi]).await;
        if !matches!(self.ledger.pending[pi].end, Some(PendingEnd::Filled { .. })) || self.ledger.positions.len() == n {
            self.probe_skip("funding_catchup_open", "the open did not fill");
            return;
        }
        let idx = n;
        let after = self.market().await;
        let (ok, ev) = cranked(self, t, after.cumulative_funding);
        let basis = self.ledger.positions[idx].state.last_funding_payment;
        self.probe_check("funding_catchup_open", ok && basis == after.cumulative_funding, || {
            format!("{} periods due at t* {}: cranked {:?}, new position's basis {} (market {})", due_at(t), t, ev, basis, after.cumulative_funding)
        });
        self.adversary.funding_held = Some(idx);
    }

    // --- LP sandwiches (D18, F6, F11) ------------------------------------------------------------

    /// The sandwiching LP's deposit; Some(shares minted).
    async fn sandwich_deposit(&mut self, l: usize, amount: u64) -> Option<u64> {
        let before = self.lp_position(l).await.shares;
        match self.lp_deposit_now(l, amount, 0, "commit_lp_deposit").await {
            Some(PendingEnd::Filled { .. }) => Some(self.lp_position(l).await.shares - before),
            _ => None,
        }
    }

    /// Request `shares`, read the requested value, cancel: Some(value).
    async fn sandwich_exit(&mut self, l: usize, shares: u64) -> Option<u64> {
        if !self.lp_request(l, shares, "lp_request").await {
            return None;
        }
        let value = self.lp_position(l).await.requested_value;
        self.lp_cancel(l, "lp_cancel").await;
        Some(value)
    }

    /// Deposit, a donation, request: the request is worth no more than the
    /// deposit (the donation vests into NAV_redeem, D18).
    async fn probe_donation(&mut self) {
        if !model::funding_current(&self.market().await, self.now) {
            return;
        }
        self.adversary.done.insert("donation");
        let Some(l) = self.lp_named("lp-sandwich") else { return };
        let Some(shares) = self.sandwich_deposit(l, SANDWICH).await else {
            self.probe_skip("lp_sandwich_donation", "deposit refused");
            return;
        };
        let p = self.agent_named("prober");
        let lp_shares = self.pool().await.lp_shares;
        let Some((_, vesting)) = self.donate(p, 20_000 * USDC, "donate").await else {
            self.probe_skip("lp_sandwich_donation", "donation refused");
            return;
        };
        if let Some(value) = self.sandwich_exit(l, shares).await {
            let captured = vesting as u128 * shares as u128 / lp_shares as u128;
            self.probe_check("lp_sandwich_donation", value <= SANDWICH, || {
                format!("deposited {}, requested {} right after a {} donation (its share unvested: {})", SANDWICH, value, 20_000 * USDC, captured)
            });
        }
    }

    /// A flash move inside the session that makes the prober's 10x long
    /// stage-1 liquidatable: the prober liquidating itself must come out
    /// worse than closing (validate rule, F42), and an LP that deposits just
    /// before the keeper's liquidations and requests just after gains nothing.
    async fn probe_flash(&mut self) {
        if self.room() < 60 {
            return;
        }
        self.adversary.done.insert("flash");
        if !model::funding_current(&self.market().await, self.now) {
            self.crank_funding().await;
        }
        let p = self.agent_named("prober");
        let m = self.market().await;
        let lev = Self::order_leverage(&m, self.now);
        let size = (40_000 * USDC) as u128 * 1_000_000 / self.px as u128 / CONTRACT as u128 * CONTRACT as u128;
        let n = self.ledger.positions.len();
        let end = self.open_now(p, Side::Long, size as u64, lev, "commit_order").await;
        if !matches!(end, Some(PendingEnd::Filled { .. })) || self.ledger.positions.len() == n {
            self.probe_skip("self_liquidation_loses", "the prober's open did not fill");
            return;
        }
        let idx = n;
        let pos = self.ledger.positions[idx].state.clone();
        // The mark at which equity is 4.2% of mark notional (between ⅔·MM and MM)
        let (c, q, e) = (pos.collateral as f64, pos.size as f64 / 1e6, pos.entry_price as f64);
        let target = ((e * q - c) / (q * (1.0 - 0.042))).round() as u64;
        let st = self.st().await;
        let (_, mmr) = model::margin_ratios(&st.m, self.now);
        let eq = model::equity(&pos, target, st.m.cumulative_funding);
        let stage1 = eq > 0 && eq as u128 * 10_000 * 10_000 >= mmr as u128 * st.pool.params.backstop_threshold_bps as u128 * model::mark_notional(pos.size, target);
        if target >= self.px || !model::liquidatable(&st.m, &pos, target, self.now) || !stage1 {
            self.probe_skip("self_liquidation_loses", "no flash price makes the position stage-1 liquidatable");
            return;
        }
        self.oracle.shock_to(self.now, target);
        self.publish(target, target / 5_000).await;
        self.history.push(target);
        self.hit("oracle.flash_move");
        // The LP sandwich: in before the liquidations (its deposit fills at
        // its t*, a few seconds into the flash)
        let l = self.lp_named("lp-sandwich");
        let minted = match l {
            Some(l) => self.sandwich_deposit(l, SANDWICH).await,
            None => None,
        };
        let liquidations = self.metrics.liquidations;
        // Self-liquidation against a close, both valued at the price now
        let user = self.agents[p].t.user;
        let pos: Position = load(self.chain.base(), self.ledger.positions[idx].address).await;
        let (mut st, mut u, mut pp) = (self.st().await, self.user_at(user).await, pos.clone());
        let close = model::close_position(&mut st, &mut pp, &mut u, &self.ov(), self.now, 0);
        let (kp, tokens) = (self.agents[p].t.kp.insecure_clone(), self.agents[p].t.tokens);
        match (close, self.liquidate_by(idx, "liquidate", &kp, tokens).await) {
            (Ok(c), Ok(Some(out))) => {
                let rest = if out.size_remaining > 0 { self.predict_close(idx).await.map(|o| o.payout).ok() } else { Some(0) };
                match rest {
                    Some(rest) => {
                        let value = out.keeper_reward + out.owner_leftover + rest;
                        self.probe_check("self_liquidation_loses", out.stage == 1 && value < c.payout, || {
                            format!("stage {}: reward {} + leftover {} + remainder {} = {} vs closing {}", out.stage, out.keeper_reward, out.owner_leftover, rest, value, c.payout)
                        });
                    }
                    None => self.probe_skip("self_liquidation_loses", "the remainder cannot be valued by a close"),
                }
            }
            (Err(r), _) => self.probe_skip("self_liquidation_loses", &format!("a close would fail with {}", r.1)),
            (_, other) => self.probe_skip("self_liquidation_loses", &format!("the self-liquidation did not land: {:?}", other.err())),
        }
        if self.ledger.positions[idx].is_open() {
            self.close_now(idx, 0, "commit_close").await;
        }
        self.liquidate_all().await;
        let (Some(l), Some(shares)) = (l, minted) else {
            self.probe_skip("lp_sandwich_liquidation", "the deposit before the liquidations was refused");
            return;
        };
        let n_liq = self.metrics.liquidations - liquidations;
        if let Some(value) = self.sandwich_exit(l, shares).await {
            if n_liq == 0 {
                self.probe_skip("lp_sandwich_liquidation", "no liquidation between the deposit and the request");
            } else {
                self.probe_check("lp_sandwich_liquidation", value <= SANDWICH, || format!("deposited {}, {} liquidations, requested {}", SANDWICH, n_liq, value));
            }
        }
    }

    // --- caps (D14, F1, F7) -------------------------------------------------------------------

    /// Self-cross `size` contracts at the oracle on the orderbook, `long`
    /// buying from `short`, one fill per venue cap. Returns the new legs.
    async fn build_cross(&mut self, long: usize, short: usize, size: u64) -> (Vec<usize>, Vec<usize>) {
        for who in [long, short] {
            self.limit_refill(who).await;
        }
        let m = self.market().await;
        let leverage = model::max_leverage(&m, self.now);
        let venue = load_venue(self.chain.base(), &orderbook::ID).await;
        let price = self.px;
        let fill = (venue.max_fill_notional as u128 * 1_000_000 / price as u128) as u64 / CONTRACT * CONTRACT;
        let (mut longs, mut shorts) = (Vec::new(), Vec::new());
        let mut left = size / CONTRACT * CONTRACT;
        while left >= CONTRACT {
            let chunk = left.min(fill * ORDER_FILLS);
            let Some(ob) = self.place(long, OrderSide::Bid, price, chunk, leverage, ORDER_FILLS as u8).await else { break };
            let Some(oa) = self.place(short, OrderSide::Ask, price, chunk, leverage, ORDER_FILLS as u8).await else {
                self.cancel(long, ob).await;
                break;
            };
            let mut filled = 0;
            for _ in 0..ORDER_FILLS {
                let n = self.ledger.positions.len();
                if !self.match_tracked(ob, oa, "match_orders").await {
                    break;
                }
                for i in n..self.ledger.positions.len() {
                    let pos = &self.ledger.positions[i];
                    if pos.owner == long {
                        filled += pos.state.size;
                        longs.push(i);
                    } else if pos.owner == short {
                        shorts.push(i);
                    }
                }
                if !self.ledger.orders[ob].live || filled >= chunk {
                    break;
                }
            }
            for o in [ob, oa] {
                if self.ledger.orders[o].live && exists(self.chain.base(), self.ledger.orders[o].address).await {
                    self.cancel(self.ledger.orders[o].owner, o).await;
                }
            }
            if filled == 0 {
                break;
            }
            left = left.saturating_sub(filled);
        }
        (longs, shorts)
    }

    /// Close every open position of `who` whose close order the model lets
    /// commit now, those that lower |net| first, executed together at their
    /// t* (a few rounds: one round's fills free the next's caps).
    async fn unwind_probe_positions(&mut self, who: &[usize]) {
        for _ in 0..4 {
            if self.room() < 10 {
                return;
            }
            let m = self.market().await;
            let net = model::net(&m);
            let mut legs: Vec<(bool, usize)> = self.ledger.open.iter().copied()
                .filter(|&i| who.contains(&self.ledger.positions[i].owner) && self.ledger.positions[i].state.close_order_nonce == 0)
                .map(|i| (model::sign(self.ledger.positions[i].side()) * net <= 0, i)).collect();
            if legs.is_empty() {
                return;
            }
            legs.sort();
            let mut ok = Vec::new();
            for (_, idx) in legs {
                if self.predict_commit_close(idx).await.is_ok() {
                    ok.push(idx);
                }
            }
            if self.close_together(&ok, "commit_close").await.is_empty() {
                return;
            }
        }
    }

    /// Push the net to the net cap (`Net`: k_net·B, outside W) or the weekend
    /// cap (α·B/G: `WeekendInW` inside W, `WeekendOutsideW` outside it, D43)
    /// by self-crossing a venue pair and committing close orders of the legs
    /// on the side that raises |net| (F1, D14): each commit is judged on the
    /// worst case with the closes before it filled (D57 (1)), so the ones
    /// that land all fit the cap once they execute together; the one past it
    /// is refused with PoolExposureLimit / PoolWeekendExposureLimit. A house
    /// open's commit past it is refused the same way. Outside W, a free
    /// withdrawal request then must not make exposure ADL eligible (F7:
    /// triggers use B, not capNAV).
    ///
    /// Production k_net (0.4×) is under the α/G = 0.5× weekend line (D45),
    /// so the net cap, checked first, would answer. The weekend probes
    /// therefore raise the weekend IM first (G 20% → about 36%, as
    /// `update_market_config` may at any time, unseen by the pool): the
    /// always-on weekend cap must tighten below the net cap on its own.
    /// Outside W, lp-bound's matured withdrawal must then be refused
    /// (PoolCapWouldBreach): the capital behind the net cannot leave below
    /// the bound, and closes capped on B leave no buffer under it. The
    /// weekend IM is put back before the probe returns, so nothing else sees
    /// it. `NetWithdraw` keeps the production G: with the net at the 0.4× net
    /// cap, lp-buffer's claim inside the 20% exit buffer must land (D45).
    async fn probe_caps(&mut self, kind: CapProbe) {
        let weekend = !matches!(kind, CapProbe::Net | CapProbe::NetWithdraw);
        let (name, open_name, code) = match kind {
            CapProbe::Net => ("selfcross_close_net_cap", "house_open_net_cap", "PoolExposureLimit"),
            CapProbe::NetWithdraw => ("selfcross_close_net_cap_lp", "", "PoolExposureLimit"),
            CapProbe::WeekendInW => ("selfcross_close_weekend_cap", "house_open_weekend_cap", "PoolWeekendExposureLimit"),
            CapProbe::WeekendOutsideW => ("selfcross_close_weekend_bound", "house_open_weekend_bound", "PoolWeekendExposureLimit"),
            CapProbe::WeekendWithdraw => ("selfcross_close_weekend_bound_lp", "", "PoolWeekendExposureLimit"),
        };
        self.adversary.done.insert(match kind {
            CapProbe::Net => "net_cap",
            CapProbe::WeekendInW => "weekend_cap",
            CapProbe::WeekendOutsideW => "weekend_bound",
            CapProbe::WeekendWithdraw => "weekend_bound_withdraw",
            CapProbe::NetWithdraw => "net_buffer_withdraw",
        });
        let restore = if weekend {
            // G well above α·1e4/(0.7·k_net), so the weekend cap stays under
            // the net cap even on capNAV with pending withdrawals (≤ 30%),
            // and 10% above α·1e4·B/(k_net·capNAV) for the pending share now
            // (the probe LPs' matured requests can take it past 30%): the net
            // is pushed to the weekend cap on B by closes, and a house open
            // past it is checked against the net cap on capNAV first
            let m = self.market().await;
            let k = crate::chain::pool_params();
            let g0 = m.weekend_initial_margin_ratio.max(m.initial_margin_ratio);
            let mut floor = (k.weekend_lp_loss_bps as u64 * 10_000 * 10 / (7 * k.k_net_bps.max(1) as u64)) as u32 + 1;
            let st = self.st().await;
            if let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) {
                if v.cap_nav > 0 {
                    let need = k.weekend_lp_loss_bps as u128 * 10_000 * 11 * v.b / (10 * k.k_net_bps.max(1) as u128 * v.cap_nav) + 1;
                    floor = floor.max(need.min(10_000) as u32);
                }
            }
            let raised = (g0 + 500).max(floor).min(10_000);
            if !self.set_weekend_im(raised).await {
                self.probe_skip(name, "update_market_config refused");
                return;
            }
            Some(m.weekend_initial_margin_ratio)
        } else {
            None
        };
        let st = self.st().await;
        let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) else {
            if let Some(w) = restore {
                self.set_weekend_im(w).await;
            }
            return;
        };
        let params = st.pool.params;
        let g = model::g_bps(&st.m, &params) as u128;
        let cap = |b: u128| if weekend { b * params.weekend_lp_loss_bps as u128 / g } else { b * params.k_net_bps as u128 / 10_000 };
        let dir: i128 = if v.net >= 0 { 1 } else { -1 };
        let px = self.px as u128;
        let fill = 45_000 * USDC as u128 * 1_000_000 / px;
        // check_close_caps tests the net cap on B first. After a gap or a
        // fall in B the net can already be over k_net·B, or within one leg
        // of it (more often since D45 put k_net 20% under α/G), and a
        // raising close would then cross both caps and get the net cap's
        // answer. The weekend probes first close legs on the side that
        // lowers |net| (never capped) until two legs ($90k) fit under the
        // net cap on B, so the pair is built that much larger. NetWithdraw
        // does the same (D45 review): with the net left over k_net·B (a
        // price rise or a fall in B since it was put on) the room is
        // legitimately under the promised buffer, and the probe would
        // measure that state instead of the one at the cap
        let legs = 2 * 45_000 * USDC as u128;
        let excess = if weekend || kind == CapProbe::NetWithdraw {
            (v.net_notional + legs).saturating_sub(v.b * params.k_net_bps as u128 / 10_000) * 1_000_000 / px
        } else {
            0
        };
        let need = (cap(v.b) * 1_000_000 / px).saturating_sub(v.net.unsigned_abs()) + 2 * fill + excess;
        let (a, b) = (self.agent_named("cross-a"), self.agent_named("cross-b"));
        let (longs, shorts) = self.build_cross(a, b, need as u64).await;
        let (raise, mut lower) = if dir > 0 { (shorts, longs) } else { (longs, shorts) };
        if excess > 0 {
            // Lowering legs (never capped) closed together until two legs fit
            // under the net cap on B
            let mut left = excess;
            let (mut closing, mut rest) = (Vec::new(), Vec::new());
            for idx in lower {
                if left > 0 && self.ledger.positions[idx].is_open() {
                    left = left.saturating_sub(self.ledger.positions[idx].state.size as u128);
                    closing.push(idx);
                } else {
                    rest.push(idx);
                }
            }
            self.close_together(&closing, "commit_close").await;
            rest.extend(closing.into_iter().filter(|&i| self.ledger.positions[i].is_open()));
            lower = rest;
        }
        let mut refused = false;
        let mut placed = Vec::new();
        // The cap on B and the price at the last raising commit that landed
        let mut last: Option<(u128, u128)> = None;
        for idx in raise {
            if !self.ledger.positions[idx].is_open() {
                continue;
            }
            let pre = self.st().await;
            let Ok(vb) = model::view(&pre.pool, &pre.m, self.px, self.now) else { break };
            match self.predict_commit_close(idx).await {
                Ok(()) => {
                    if let Some(pi) = self.commit_close(idx, 0, "commit_close").await {
                        placed.push(pi);
                        last = Some((cap(vb.b), self.px as u128));
                    }
                }
                Err(r) if r.1 == code || r.1 == "PoolExposureLimit" => {
                    let n0 = self.chain.transactions;
                    self.commit_close(idx, 0, "commit_close_probe").await;
                    self.probe_rejected(name, n0, code);
                    refused = true;
                    break;
                }
                Err(_) => continue,
            }
        }
        // The raising closes execute together: every commit fit the cap on B
        // with all of them filled, so the net they leave does too
        self.resolve_orders(&placed).await;
        if let Some((limit, px_c)) = last {
            let m = self.market().await;
            let nn = (model::net(&m).unsigned_abs() * px_c + 999_999) / 1_000_000;
            if nn > limit {
                self.probe_check(name, false, || format!("the committed closes left net notional {} over the cap {}", nn, limit));
            }
        }
        if !refused {
            self.probe_skip(name, "the cap was not reached with the pair built");
        } else if kind == CapProbe::WeekendWithdraw {
            self.probe_lp_bound_withdraw().await;
        } else if kind == CapProbe::NetWithdraw {
            self.probe_lp_buffer_withdraw().await;
        } else {
            // A house open past the same cap (capNAV ≤ B): refused at the cap, before the per-account limit.
            // check_open_caps tests the net cap on capNAV first, and net put
            // on before LPs requested (or by closes, capped on B) can
            // already be over k_net·capNAV (D45: production k_net is 20%
            // under α/G, so pending requests get there sooner than under
            // D43). For the weekend probes, close legs of the pair on the
            // side that lowers |net| (never capped) until the net is back
            // under the net cap on capNAV, so the weekend cap is what answers
            if weekend {
                let st = self.st().await;
                if let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) {
                    // Contracts over the line, closed together
                    let line = v.cap_nav * params.k_net_bps as u128 / 10_000;
                    let mut left = (v.net_notional * 20 / 19).saturating_sub(line) * 1_000_000 / px;
                    let mut closing = Vec::new();
                    for idx in lower {
                        if left > 0 && self.ledger.positions[idx].is_open() {
                            left = left.saturating_sub(self.ledger.positions[idx].state.size as u128 * 20 / 19);
                            closing.push(idx);
                        }
                    }
                    self.close_together(&closing, "commit_close").await;
                }
            }
            let st = self.st().await;
            let p = self.agent_named("prober");
            let free = self.user_of(p).await.collateral_balance;
            if let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) {
                let dd = model::dd_now(&st.pool, &v);
                let room = cap(v.cap_nav).saturating_sub(v.net_notional);
                let size = ((room + 1_000 * USDC as u128) * 1_000_000 / px) as u64 / CONTRACT * CONTRACT + CONTRACT;
                let lev = Self::order_leverage(&st.m, self.now);
                let margin = model::notional(size, self.px) as u64 / (lev as u64 / 1_000).max(1);
                if dd >= params.dd_freeze_bps as u64 && params.dd_freeze_bps > 0 {
                    self.probe_skip(open_name, "drawdown freeze in force");
                } else if margin * 11 / 10 > free {
                    self.probe_skip(open_name, "the prober cannot margin an open past the cap");
                } else {
                    let side = if dir > 0 { Side::Long } else { Side::Short };
                    let n0 = self.chain.transactions;
                    // Still over the net cap on capNAV (the lowering legs
                    // ran out): the net cap is what the program must answer
                    let want = if weekend && !pm::net_cap_ok(v.net_notional, params.k_net_bps, v.cap_nav) { "PoolExposureLimit" } else { code };
                    self.open_house(p, side, size, lev, 100.0, "commit_order_probe").await;
                    self.probe_rejected(open_name, n0, want);
                }
            }
            if kind == CapProbe::Net && !self.probe_request_then_mode1().await {
                // Hold the net at the cap for a few ticks until some position is in profit
                self.adversary.mode1_retries = Some(6);
                return;
            }
        }
        if let Some(w) = restore {
            self.set_weekend_im(w).await;
        }
        self.unwind_probe_positions(&[a, b]).await;
    }

    /// update_market_config as the admin with the weekend IM changed (the
    /// rest as it is), checked against the model.
    async fn set_weekend_im(&mut self, weekend_im: u32) -> bool {
        self.admin_config(|p| p.weekend_initial_margin_ratio = weekend_im).await
    }

    /// update_market_config as the admin with the market's config as it is
    /// changed by `f`, checked against the model.
    async fn admin_config(&mut self, f: impl FnOnce(&mut perps_core::instructions::MarketConfigParams)) -> bool {
        let m = self.market().await;
        let mut params = perps_core::instructions::MarketConfigParams {
            is_paused: m.is_paused,
            session_schedule: m.session_schedule,
            pre_close_window_secs: m.pre_close_window_secs,
            weekend_initial_margin_ratio: m.weekend_initial_margin_ratio,
            weekend_maintenance_margin_ratio: m.weekend_maintenance_margin_ratio,
            max_confidence_bps: m.max_confidence_bps,
            min_oracle_price: m.min_oracle_price,
            max_open_interest: 0,
            // 0 keeps the delayed-order params (D57)
            min_delay_secs: 0,
            publish_window_secs: 0,
            keeper_fee: 0,
            liq_max_age_secs: 0,
            conf_adverse_fill: m.conf_adverse_fill,
        };
        f(&mut params);
        let admin = self.chain.base.admin.insecure_clone();
        let accounts = perps_core::accounts::UpdateMarketConfig { authority: admin.pubkey(), config: config_pda(), market: self.chain.base.market };
        let ix = ix(perps_core::ID, accounts, perps_core::instruction::UpdateMarketConfig { params });
        let mut st = self.st().await;
        let predicted = model::update_market_config(&mut st.m, &params, self.now).err();
        if self.run("update_market_config", &[ix], &[&admin], predicted).await.is_ok() {
            self.expect_st("update_market_config", &st).await;
            true
        } else {
            false
        }
    }

    /// LP `name` deposits `amount`, then requests everything, so a request
    /// is claimable a day into the run for the withdrawal probe `done_key`
    /// (lp-bound: D43; lp-buffer: D45).
    async fn lp_probe_prepare(&mut self, name: &str, amount: u64, done_key: &str) {
        let Some(l) = self.lp_named(name) else { return };
        if self.adversary.done.contains(done_key) {
            return;
        }
        let pos = self.lp_position(l).await;
        if self.ledger.any_pending(Who::Lp(l)) {
            return;
        }
        if pos.shares == 0 && pos.deposited_cum == 0 {
            if !self.within_open(crate::chain::pool_params().lp_reopen_quiet_secs as i64) && !self.in_w() {
                self.lp_deposit_now(l, amount, 0, "commit_lp_deposit").await;
            }
        } else if pos.pending_shares == 0 && pos.shares > 0 && pos.requested_at == 0 {
            self.lp_request(l, pos.shares, "lp_request").await;
        }
    }

    /// LP `name`'s request can be claimed now (gates aside from the caps).
    async fn lp_probe_claimable(&mut self, name: &str) -> bool {
        let Some(l) = self.lp_named(name) else { return false };
        let pos = self.lp_position(l).await;
        if pos.pending_shares == 0 || self.now < pos.unlock_at {
            return false;
        }
        let p = crate::chain::pool_params();
        let window = pm::effective_claim_window_secs(crate::session::SCHEDULE_CME_GLOBEX, pos.claim_window_secs, p.weekend_cap_window_secs, p.lp_reopen_quiet_secs);
        let live = window == 0 || open_secs_between(pos.unlock_at, self.now) as u64 <= window;
        live && schedule::is_open(self.now) && !self.within_open(p.lp_reopen_quiet_secs as i64)
    }

    /// D43: with the net at the weekend cap, lp-bound's claim would leave
    /// G·net over α·B': its execution misses with PoolCapWouldBreach (the
    /// lines are judged at t*, D57 (8)), and for that reason (the hard-net
    /// line alone would let it out). Both lines are judged here with half a
    /// percent to spare, for the few seconds the price moves before t*.
    async fn probe_lp_bound_withdraw(&mut self) {
        let name = "lp_withdraw_weekend_bound";
        let Some(l) = self.lp_named("lp-bound") else { return };
        let st = self.st().await;
        let pos = self.lp_position(l).await;
        let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) else { return };
        let p = st.pool.params;
        let value = pm::redeem_value(pos.pending_shares, st.pool.lp_shares, v.nav_redeem).min(pos.requested_value);
        let b_after = (v.nav_redeem - value as i128).max(0) as u128;
        let g = model::g_bps(&st.m, &p);
        if !pm::hard_net_ok(v.net_notional * 1_005 / 1_000, p.hard_net_bps, b_after * 995 / 1_000) {
            self.probe_skip(name, "the hard-net line could refuse it first");
            return;
        }
        if pm::weekend_cap_ok(v.net_notional * 995 / 1_000, g, p.weekend_lp_loss_bps, b_after * 1_005 / 1_000) {
            self.probe_skip(name, "the claim would not breach the weekend bound by a margin");
            return;
        }
        let end = self.lp_claim_now(l, "commit_lp_withdraw").await;
        self.probe_not_filled(name, end, "PoolCapWouldBreach");
    }

    /// D45: with the net pushed to the production net cap (`k_net·B` by
    /// net-raising closes, at the production G), the weekend withdraw line
    /// `G·net_notional ≤ α·B'` still leaves `B − ⌈G·net_notional/α⌉`, at
    /// least the exit buffer `(1 − k_net·G/α)·B` (20%; more by up to one leg
    /// when the last close stopped short of the cap). lp-buffer's claim fits
    /// it: the model's post-checks must pass, the claim must land, and one
    /// unit past the room must fail the weekend line in the model's math.
    async fn probe_lp_buffer_withdraw(&mut self) {
        let name = "lp_withdraw_within_buffer";
        let Some(l) = self.lp_named("lp-buffer") else { return };
        let st = self.st().await;
        let pos = self.lp_position(l).await;
        let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) else { return };
        let p = st.pool.params;
        let g = model::g_bps(&st.m, &p);
        let alpha = p.weekend_lp_loss_bps as u128;
        if g == 0 || alpha == 0 || v.net_notional == 0 {
            self.probe_skip(name, "no weekend line to measure the buffer against");
            return;
        }
        let nav = v.nav_redeem.max(0) as u128;
        let need = (v.net_notional * g as u128 + alpha - 1) / alpha;
        let room = nav.saturating_sub(need);
        let buffer_bps = 10_000u128.saturating_sub(p.k_net_bps as u128 * g as u128 / alpha);
        let promised = nav * buffer_bps / 10_000;
        let value = pm::redeem_value(pos.pending_shares, st.pool.lp_shares, v.nav_redeem).min(pos.requested_value) as u128;
        let detail = format!(
            "net_notional {} on B {}: room {} ({} bps of B; buffer {} bps promises {}), claim {}",
            v.net_notional,
            nav,
            room,
            if nav > 0 { room * 10_000 / nav } else { 0 },
            buffer_bps,
            promised,
            value
        );
        // The room is exactly the edge of the weekend line (0 when the net
        // is already past it). It is at least the promised buffer (up to
        // rounding) only while the net is within the net cap on B: a price
        // rise or a fall in B since the net was put on (or a cap-exempt
        // liquidation of the minority side) leaves it over k_net·B, and then
        // the room is smaller by design (§3.1, exit-liveness cost; D45 review)
        let at_edge = if need >= nav {
            room == 0
        } else {
            pm::weekend_cap_ok(v.net_notional, g, p.weekend_lp_loss_bps, nav - room)
                && (room == 0 || !pm::weekend_cap_ok(v.net_notional, g, p.weekend_lp_loss_bps, nav - room - 1))
        };
        let within_cap = pm::net_cap_ok(v.net_notional, p.k_net_bps, nav);
        if !self.probe_check("exit_buffer_at_net_cap", at_edge && (!within_cap || room + 2 >= promised), || detail.clone()) {
            return;
        }
        if !within_cap {
            self.probe_skip(name, "the net is over the net cap on B (price or B moved), so the buffer is not promised");
            return;
        }
        // Half a percent of B to spare, for the few seconds to t*
        if value + nav / 200 > room {
            self.probe_skip(name, "the claim is larger than the buffer left");
            return;
        }
        if !pm::hard_net_ok(v.net_notional * 1_005 / 1_000, p.hard_net_bps, (nav - value) * 995 / 1_000) {
            self.probe_skip(name, "the hard-net line could refuse it first");
            return;
        }
        let end = self.lp_claim_now(l, "commit_lp_withdraw").await;
        self.probe_check(name, matches!(end, Some(PendingEnd::Filled { .. })), || format!("{}; the claim ended {:?}", detail, end));
    }

    /// F7: the seed LP requests half its shares (capNAV falls, B does not);
    /// exposure ADL must still be refused with AdlNotRequired.
    /// Returns false when no position is in profit to target (the caller
    /// keeps the net at the cap and tries again a tick later).
    async fn probe_request_then_mode1(&mut self) -> bool {
        let name = "request_then_mode1_adl";
        self.crank_funding().await;
        // ADL refuses an unprofitable target before it looks at the triggers
        let f = self.market().await.cumulative_funding;
        let candidate = self.ledger.open.iter().copied().filter(|i| !self.adversary.held.contains(i)).find(|&i| {
            let p = &self.ledger.positions[i].state;
            model::slice_profit(p, p.size, self.px, f) > 0 && model::equity(p, self.px, f) > 0
        });
        if candidate.is_none() {
            return false;
        }
        let shares = self.lp_position(0).await.shares / 2;
        if !self.lp_request(0, shares, "lp_request").await {
            self.probe_skip(name, "the seed's request was refused");
            return true;
        }
        let st = self.st().await;
        let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) else { return true };
        let (triggers, _) = model::exposure_triggers(&st.m, &st.pool, &v, self.now);
        let hard = st.pool.params.hard_net_bps as u128;
        let on_cap_nav = hard > 0 && v.net_notional * 10_000 > hard * v.cap_nav;
        match (triggers, candidate) {
            (0, Some(idx)) => {
                let admin = self.chain.base.admin.insecure_clone();
                let n0 = self.chain.transactions;
                self.adl_by(idx, model::ADL_EXPOSURE, 0, "adl_probe", &admin).await;
                if self.probe_rejected(name, n0, "AdlNotRequired") && !on_cap_nav {
                    self.probe_skip(name, "checked, but the hard-net line would not have held on capNAV either");
                }
            }
            (0, None) => self.probe_skip(name, "no profitable position to target"),
            _ => self.probe_skip(name, "an exposure trigger already holds on B"),
        }
        self.lp_cancel(0, "lp_cancel").await;
        true
    }

    /// The F7 probe waiting for a position in profit, with the net still at the cap.
    async fn retry_request_then_mode1(&mut self) {
        let Some(left) = self.adversary.mode1_retries else { return };
        let done = self.probe_request_then_mode1().await;
        if done || left <= 1 {
            if !done {
                self.probe_skip("request_then_mode1_adl", "no profitable position to target");
            }
            self.adversary.mode1_retries = None;
            let (a, b) = (self.agent_named("cross-a"), self.agent_named("cross-b"));
            self.unwind_probe_positions(&[a, b]).await;
        } else {
            self.adversary.mode1_retries = Some(left - 1);
        }
    }

    // --- the forced gap: pending bad debt and the D13/D23/D37 rules ----------------------------

    async fn gap_step(&mut self) {
        let phase = self.adversary.gap.as_ref().map_or(0, |g| g.phase);
        match phase {
            0 => self.gap_build().await,
            1 => self.gap_reopen().await,
            2 => self.gap_after_quiet().await,
            3 => self.gap_next_open().await,
            4 => self.gap_dust().await,
            _ => {}
        }
    }

    /// Mon-Thu in the hour before the daily break, with a day of the run
    /// left: gap-a buys from gap-b at 10x, enough that a 30% gap at the
    /// reopen leaves bad debt pending beyond insurance and the LP window cap,
    /// and more than the other winners can repay before the next open.
    async fn gap_build(&mut self) {
        if self.adversary.done.contains("gap") || !self.adversary.done.contains("net_cap") {
            return;
        }
        let to_close = self.secs_to_close();
        let reopen = self.now + to_close + 3_600;
        let daily = to_close <= 3_600 && to_close >= 900 && schedule::is_open(reopen);
        if !daily || self.adversary.end_time < reopen + 25 * 3_600 || self.pending_total().await > 0 {
            return;
        }
        self.adversary.done.insert("gap");
        let st = self.st().await;
        let Ok(v) = model::view(&st.pool, &st.m, self.px, self.now) else { return };
        let params = st.pool.params;
        let lp_room = if st.pool.loss_window_start != 0 && reopen < st.pool.loss_window_start + pm::LOSS_WINDOW_SECS {
            pm::lp_window_cap(st.pool.loss_window_nav, params.lp_loss_cap_window_bps, st.pool.lp_absorbed_window)
        } else {
            (v.nav_redeem.max(0) as u128 * params.lp_loss_cap_window_bps as u128 / 10_000) as u64
        };
        let gapped = (self.px as f64 * (1.0 - GAP)) as u64;
        // What the other winners could repay: every other short's profit at the gap
        let (a, b) = (self.agent_named("gap-a"), self.agent_named("gap-b"));
        let others: i128 = self.ledger.open.iter().map(|&i| &self.ledger.positions[i]).filter(|p| p.side() == Side::Short && p.owner != b)
            .map(|p| model::pnl(Side::Short, p.state.size, p.state.entry_price, gapped).max(0)).sum();
        let target = st.m.insurance_fund as i128 + lp_room as i128 + (others * 3 / 2).max(0) + 80_000 * USDC as i128;
        let pre_px = self.px;
        let (mut longs, mut shorts) = (Vec::new(), Vec::new());
        let fill = 45_000 * USDC as u128 * 1_000_000 / pre_px as u128;
        for _ in 0..4 {
            let (l, s) = self.build_cross(a, b, (fill * ORDER_FILLS as u128) as u64).await;
            if l.is_empty() {
                break;
            }
            longs.extend(l);
            shorts.extend(s);
            let deficit: i128 = longs.iter().map(|&i| -model::equity(&self.ledger.positions[i].state, gapped, st.m.cumulative_funding)).filter(|&d| d > 0).sum();
            if deficit >= target {
                break;
            }
        }
        if longs.is_empty() {
            self.probe_skip("gap", "the pair could not be built");
            return;
        }
        self.oracle.forced_gap = Some(-GAP);
        self.hit("oracle.forced_gap");
        self.adversary.gap = Some(GapPlan { longs, shorts, pre_px, reopened_at: 0, phase: 1 });
    }

    /// The first tick of the gapped session, inside the profit-close quiet
    /// time and before the keeper: the winner's close is refused
    /// (ProfitCloseQuiet, D23/F48), an LP deposit is refused (Q), the
    /// bankrupt longs are liquidated (pending), and a mode-0 ADL of a winner
    /// whose score is under the fresh floor is refused (AdlScoreBelowFloor).
    async fn gap_reopen(&mut self) {
        if !schedule::is_open(self.now) || self.tick != self.last_reopen_tick {
            return;
        }
        let g = self.adversary.gap.as_mut().unwrap();
        g.phase = 2;
        g.reopened_at = self.now;
        let (pre_px, longs, shorts) = (g.pre_px, g.longs.clone(), g.shorts.clone());
        if (self.px as f64) > pre_px as f64 * (1.0 - GAP * 0.7) {
            self.probe_skip("gap", "the reopen did not gap");
            self.adversary.gap.as_mut().unwrap().phase = 5;
            return;
        }
        let quiet = crate::chain::pool_params().profit_close_quiet_secs as i64;
        let q = crate::chain::pool_params().lp_reopen_quiet_secs as i64;
        let m = self.market().await;
        let winner = |s: &Sim, i: usize| {
            let p = &s.ledger.positions[i];
            p.is_open() && model::pnl(p.side(), p.state.size, p.state.entry_price, s.px) > 0
        };
        // F48: the winner tries to close before its bankrupt counterparty is
        // liquidated: its close order misses at t*, inside the quiet time
        let t_star = self.next_t_star().await;
        if let Some(&s1) = shorts.iter().find(|&&i| winner(self, i)) {
            if self.within_open_at(t_star, quiet) && self.oracle_ok(&m, 60) {
                let end = self.close_now(s1, 0, "commit_close_probe").await;
                self.probe_not_filled("winner_close_in_quiet", end, "ProfitCloseQuiet");
            } else {
                self.probe_skip("winner_close_in_quiet", "not inside the quiet time");
            }
        }
        // Q: LP deposits wait for the keeper's liquidations to reprice NAV
        // (the commit is refused for its t* inside Q, D57 (8))
        let t_star = self.next_t_star().await;
        if let Some(l) = self.lp_named("lp-sandwich") {
            if self.within_open_at(t_star, q) {
                let fee = self.market().await.keeper_fee;
                self.lp_fund(l, 1_000 * USDC + fee).await;
                let n0 = self.chain.transactions;
                self.commit_lp_deposit(l, 1_000 * USDC, 0, "commit_lp_deposit_probe").await;
                self.probe_rejected("lp_deposit_in_q", n0, "LpFlowWindowClosed");
            }
        }
        for &i in &longs {
            if self.ledger.positions[i].is_open() {
                let _ = self.liquidate_one(i, "liquidate").await;
            }
        }
        let pool = self.pool().await;
        if pool.pending_bad_debt_long == 0 {
            self.probe_skip("gap", "the gap left no bad debt pending");
            self.adversary.gap.as_mut().unwrap().phase = 5;
            return;
        }
        self.hit("gap.pending");
        // The opposite-side winners stay out of the keeper's ADL until the probes are done
        for &i in &shorts {
            self.adversary.held.insert(i);
        }
        // D16: a mode-0 ADL under the floor, which starts at 100x and decays over 6 open hours
        let st = self.st().await;
        let below = shorts.iter().copied().find(|&i| {
            let p = &self.ledger.positions[i].state;
            self.ledger.positions[i].is_open() && model::slice_profit(p, p.size, self.px, st.m.cumulative_funding) > 0
                && model::equity(p, self.px, st.m.cumulative_funding) > 0
                && model::adl_score(&st.m, p, self.px) < model::adl_floor(&st.m, &st.pool, Side::Short, self.now) as u128
        });
        match below {
            Some(i) => {
                let kp = self.agents[self.agent_named("prober")].t.kp.insecure_clone();
                let n0 = self.chain.transactions;
                self.adl_by(i, model::ADL_DEFICIT, 0, "adl_probe", &kp).await;
                self.probe_rejected("adl_mode0_below_floor", n0, "AdlScoreBelowFloor");
            }
            None => self.probe_skip("adl_mode0_below_floor", "no winner under the floor"),
        }
    }

    /// Past the quiet time, pending > 0: an opposite-side winner's close is
    /// haircut by min(pending, profit) (D13/F4).
    async fn gap_after_quiet(&mut self) {
        let quiet = crate::chain::pool_params().profit_close_quiet_secs as i64;
        if self.within_open(quiet) || !schedule::is_open(self.now) {
            return;
        }
        self.adversary.gap.as_mut().unwrap().phase = 3;
        let shorts = self.adversary.gap.as_ref().unwrap().shorts.clone();
        let before = self.pool().await;
        if before.pending_bad_debt_long == 0 {
            self.probe_skip("opposite_winner_haircut", "the pending was repaid before the quiet time ended");
            return;
        }
        for i in shorts {
            if !self.ledger.positions[i].is_open() {
                continue;
            }
            let Ok(out) = self.predict_close(i).await else { continue };
            if out.p <= 0 || self.predict_commit_close(i).await.is_err() {
                continue;
            }
            self.adversary.held.remove(&i);
            let before = self.pool().await;
            self.last_close = None;
            self.close_now(i, 0, "commit_close").await;
            // What the fill at t* realized
            let Some((_, out)) = self.last_close.filter(|&(j, _)| j == i) else { continue };
            let after = self.pool().await;
            let hc = before.pending_bad_debt_long - after.pending_bad_debt_long;
            let want = (before.pending_bad_debt_long as i128).min(out.p - out.solvency_hc as i128).max(0) as u64;
            self.probe_check("opposite_winner_haircut", hc > 0 && hc == want, || {
                format!("profit {} (solvency haircut {}), pending {} -> {}: haircut {}, required {}", out.p, out.solvency_hc, before.pending_bad_debt_long, after.pending_bad_debt_long, hc, want)
            });
            return;
        }
        self.probe_skip("opposite_winner_haircut", "no winner could close");
    }

    /// At the next session open, still inside its quiet time and with the
    /// pending old enough that the floor is 0: the winner's own mode-0 ADL
    /// is refused (ProfitCloseQuiet, D23 second review).
    async fn gap_next_open(&mut self) {
        let quiet = crate::chain::pool_params().profit_close_quiet_secs as i64;
        let reopened_at = self.adversary.gap.as_ref().unwrap().reopened_at;
        if self.now < reopened_at + 3_600 || !self.within_open(quiet) || self.tick != self.last_reopen_tick {
            if self.now >= self.adversary.end_time - self.cfg.tick_secs {
                self.probe_skip("self_adl_in_quiet", "the run ended before the next open");
            }
            return;
        }
        self.adversary.gap.as_mut().unwrap().phase = 4;
        let st = self.st().await;
        if st.pool.pending_bad_debt_long == 0 {
            self.probe_skip("self_adl_in_quiet", "the pending was repaid before the next open");
            return;
        }
        let shorts = self.adversary.gap.as_ref().unwrap().shorts.clone();
        let floor = model::adl_floor(&st.m, &st.pool, Side::Short, self.now) as u128;
        let f = st.m.cumulative_funding;
        let pick = shorts.into_iter().find(|&i| {
            let p = &self.ledger.positions[i].state;
            self.ledger.positions[i].is_open() && model::slice_profit(p, p.size, self.px, f) > 0 && model::equity(p, self.px, f) > 0
                && model::adl_score(&st.m, p, self.px) >= floor
        });
        let Some(i) = pick else {
            self.probe_skip("self_adl_in_quiet", "no winner over the floor");
            return;
        };
        let owner = self.agents[self.agent_named("gap-b")].t.kp.insecure_clone();
        let n0 = self.chain.transactions;
        self.adl_by(i, model::ADL_DEFICIT, 0, "adl_probe", &owner).await;
        self.probe_rejected("self_adl_in_quiet", n0, "ProfitCloseQuiet");
    }

    /// After that quiet time: a donation repays all but one unit of the
    /// pending, and a mode-0 ADL asking for a whole winner closes only the
    /// slice the dust needs (D37), paying the close fee on that slice only
    /// (D22). Then gap-b closes its winners.
    async fn gap_dust(&mut self) {
        let quiet = crate::chain::pool_params().profit_close_quiet_secs as i64;
        if self.within_open(quiet) || !schedule::is_open(self.now) {
            return;
        }
        self.adversary.gap.as_mut().unwrap().phase = 5;
        let shorts = self.adversary.gap.as_ref().unwrap().shorts.clone();
        let pending = self.pool().await.pending_bad_debt_long;
        let p = self.agent_named("prober");
        if pending > 1 {
            self.donate(p, pending - 1, "donate").await;
        }
        let st = self.st().await;
        if st.pool.pending_bad_debt_long != 1 {
            self.probe_skip("dust_pending_slice", "no dust pending");
        } else {
            let floor = model::adl_floor(&st.m, &st.pool, Side::Short, self.now) as u128;
            let f = st.m.cumulative_funding;
            let pick = shorts.iter().copied().find(|&i| {
                let q = &self.ledger.positions[i].state;
                self.ledger.positions[i].is_open() && model::slice_profit(q, q.size, self.px, f) > 0 && model::equity(q, self.px, f) > 0
                    && model::adl_score(&st.m, q, self.px) >= floor && model::notional(q.size, self.px) > 1_000 * USDC as i128
            });
            match pick {
                Some(i) => {
                    let before = self.ledger.positions[i].state.clone();
                    let kp = self.agents[p].t.kp.insecure_clone();
                    let landed = self.adl_by(i, model::ADL_DEFICIT, 0, "adl", &kp).await.is_some();
                    let ev = crate::chain::events::<Adl>(&self.last_logs);
                    let after = self.pool().await;
                    let fee = |x: u64| model::slice_close_fee(&before, x, st.m.taker_fee);
                    let ok = landed && ev.len() == 1 && ev[0].size_closed < before.size && ev[0].fee == fee(ev[0].size_closed)
                        && self.ledger.positions[i].is_open() && after.pending_bad_debt_long == 0;
                    let still_open = self.ledger.positions[i].is_open();
                    let detail = format!("1 unit pending, whole position of {} asked: closed {:?} (fee {:?}, slice fee {}), pending after {}, still open {}", before.size,
                        ev.first().map(|e| e.size_closed), ev.first().map(|e| e.fee), ev.first().map_or(0, |e| fee(e.size_closed)), after.pending_bad_debt_long, still_open);
                    self.probe_check("dust_pending_slice", ok, || detail);
                }
                None => self.probe_skip("dust_pending_slice", "no winner over the floor"),
            }
        }
        for &i in &shorts {
            self.adversary.held.remove(&i);
        }
        let b = self.agent_named("gap-b");
        let a = self.agent_named("gap-a");
        self.unwind_probe_positions(&[a, b]).await;
    }

    // --- LP withdrawal gates (§9.4, D17, F5) ------------------------------------------------

    /// lp-probe deposits and requests at once, so its request matures a
    /// day later; then a claim with its t* inside W, inside Q alone, and
    /// while bad debt is pending (outside both) must each be refused at the
    /// commit.
    async fn probe_lp_withdraw_gates(&mut self) {
        let Some(l) = self.lp_named("lp-probe") else { return };
        let pos = self.lp_position(l).await;
        if self.ledger.any_pending(Who::Lp(l)) {
            return;
        }
        if pos.shares == 0 && pos.deposited_cum == 0 {
            self.lp_deposit_now(l, 50_000 * USDC, 0, "commit_lp_deposit").await;
            return;
        }
        if pos.pending_shares == 0 {
            if pos.shares > 0 && pos.requested_at == 0 {
                self.lp_request(l, pos.shares, "lp_request").await;
            }
            return;
        }
        let p = crate::chain::pool_params();
        let window = pm::effective_claim_window_secs(crate::session::SCHEDULE_CME_GLOBEX, pos.claim_window_secs, p.weekend_cap_window_secs, p.lp_reopen_quiet_secs);
        if self.now < pos.unlock_at || (window > 0 && open_secs_between(pos.unlock_at, self.now) as u64 > window) || !schedule::is_open(self.now) {
            return;
        }
        // The gates are judged at the claim's t* (D57 (8))
        let t_star = self.next_t_star().await;
        let (in_w, in_q) = (self.in_w_at(t_star), self.within_open_at(t_star, p.lp_reopen_quiet_secs as i64));
        let pending = self.pending_total().await;
        let (name, code) = if in_w {
            ("lp_withdraw_in_w", "LpFlowWindowClosed")
        } else if in_q {
            ("lp_withdraw_in_q", "LpFlowWindowClosed")
        } else if pending > 0 {
            ("lp_withdraw_adl_required", "PoolAdlPending")
        } else {
            return;
        };
        if self.adversary.done.contains(name) {
            return;
        }
        self.adversary.done.insert(name);
        // The claim's commit is refused (no funding gate at the commit)
        let n0 = self.chain.transactions;
        self.commit_lp_claim(l, "commit_lp_withdraw_probe").await;
        self.probe_rejected(name, n0, code);
    }

    // --- delayed orders (docs/lp-pool.md D57) ----------------------------------------------

    /// The delayed orders' own probes, after the tick's execute phase (so
    /// moving the clock leaves no other order past its deadline): one per
    /// tick, in session past the quiet time, an hour or more before the
    /// session closes, with room left in the tick.
    pub async fn order_probes(&mut self) {
        let m = self.market().await;
        let quiet = crate::chain::pool_params().profit_close_quiet_secs as i64;
        if self.settled || self.paused || !self.oracle_ok(&m, 15) || self.room() < 90 || self.within_open(quiet) || self.secs_to_close() < 3_600 {
            return;
        }
        if !self.adversary.done.contains("order_bounds") {
            self.probe_order_bounds().await;
        } else if !self.adversary.done.contains("clock_behind_feed") {
            self.probe_clock_behind_feed().await;
        } else if !self.adversary.done.contains("price_pick") {
            self.probe_price_pick().await;
        } else if !self.adversary.done.contains("deadlines") {
            self.probe_deadlines().await;
        } else if !self.adversary.done.contains("close_pending") {
            self.probe_close_pending().await;
        } else if !self.adversary.done.contains("venue_cap") {
            self.probe_venue_cap().await;
        }
        self.heartbeat();
    }

    /// The side that lowers |net| (no pool cap or freeze applies to it).
    async fn lowering_side(&mut self) -> Side {
        if model::net(&self.market().await) > 0 {
            Side::Short
        } else {
            Side::Long
        }
    }

    /// An open's bounds at the commit (D57): no acceptable price
    /// (PriceBoundRequired), a long's acceptable price more than
    /// ORDER_BAND_BPS under the pinned price (SlippageExceeded), and a
    /// collateral bound under 90% of the notional at the pinned price
    /// (MaxCollateralExceeded): orders that could never fill near the price.
    async fn probe_order_bounds(&mut self) {
        self.adversary.done.insert("order_bounds");
        let p = self.agent_named("prober");
        let (size, lev) = (10 * CONTRACT, 5_000);
        let st = self.st().await;
        let (a, maxc) = crate::orders::open_bounds(&st, &self.ov(), self.now, Side::Long, size, lev, 100.0);
        if a == 0 {
            self.probe_skip("price_bound_required", "the pinned price cannot be read");
            return;
        }
        let n0 = self.chain.transactions;
        self.commit_open(p, Side::Long, size, lev, 0, maxc, "commit_order_probe").await;
        self.probe_rejected("price_bound_required", n0, "PriceBoundRequired");
        let band = crate::orders::ORDER_BAND_BPS;
        let low = (self.px as u128 * (10_000 - band) / 10_000) as u64 - 1;
        let n0 = self.chain.transactions;
        self.commit_open(p, Side::Long, size, lev, low, maxc, "commit_order_probe").await;
        self.probe_rejected("order_band_refused", n0, "SlippageExceeded");
        let n0 = self.chain.transactions;
        self.commit_open(p, Side::Long, size, lev, a, maxc / 3, "commit_order_probe").await;
        self.probe_rejected("collateral_bound_refused", n0, "MaxCollateralExceeded");
    }

    /// The pinned feed ahead of the clock (D57 (3)): one second more than
    /// min_delay ahead, an open's commit is refused (ClockBehindFeed);
    /// exactly min_delay ahead, it lands with t* = p_c + min_delay.
    async fn probe_clock_behind_feed(&mut self) {
        let d = crate::orders::min_delay(&self.market().await);
        let (Some(ahead), Some(edge)) = (self.oracle.update_at(self.now + d + 1), self.oracle.update_at(self.now + d)) else { return };
        if self.now + 2 * d + 10 > self.tick_end {
            return;
        }
        self.adversary.done.insert("clock_behind_feed");
        let p = self.agent_named("prober");
        let side = self.lowering_side().await;
        self.write_pinned(ahead);
        let n0 = self.chain.transactions;
        self.open_house(p, side, 10 * CONTRACT, 5_000, 100.0, "commit_order_probe").await;
        let refused = self.refusal(n0, "ClockBehindFeed");
        self.write_pinned(edge);
        let pi = self.open_house(p, side, 10 * CONTRACT, 5_000, 100.0, "commit_order").await;
        let t = pi.map(|i| self.ledger.pending[i].order.target_time);
        let want = edge.publish_time + d;
        self.probe_check("clock_behind_feed", refused.is_ok() && t == Some(want), || {
            format!("pinned {} s ahead: {:?}; {} s ahead: t* {:?}, required {}", d + 1, refused, d, t, want)
        });
        match pi {
            Some(pi) => self.resolve_orders(&[pi]).await,
            // The pinned account back behind the clock
            None => {
                if let Some(u) = self.oracle.latest_at_or_before(self.now) {
                    self.write_pinned(u);
                }
            }
        }
    }

    /// The executor cannot pick the price (D57): with the clock past the
    /// window, a later update inside it (prev at or after t*), an update
    /// before t*, one past the window (PriceOutsideOrderWindow), another
    /// feed in the pinned account (OracleFeedIdMismatch) and the first
    /// update in another account (InvalidOracleAccount: the market's oracle
    /// program is not a Pyth Receiver, so only the pinned account counts)
    /// are each refused; the first update at or after t* in the pinned
    /// account then executes.
    async fn probe_price_pick(&mut self) {
        let m = self.market().await;
        let (d, w) = (crate::orders::min_delay(&m), crate::orders::publish_window(&m));
        let t = self.now.max(self.published_at) + d;
        let seconds = [t - 1, t, t + 2, t + w + 1];
        if t + w + 1 > self.tick_end || seconds.iter().any(|&x| self.oracle.update_at(x).is_none())
            || self.oracle.first_update_at_or_after(t, t + w).map(|u| u.publish_time) != Some(t) {
            // An outage near the window: a later tick
            return;
        }
        self.adversary.done.insert("price_pick");
        let p = self.agent_named("prober");
        let side = self.lowering_side().await;
        let Some(pi) = self.open_house(p, side, 10 * CONTRACT, 5_000, 100.0, "commit_order").await else {
            self.probe_skip("price_pick_refused", "the open's commit did not land");
            return;
        };
        self.ledger.pending[pi].self_execute = false;
        let u = |s: &Sim, x: i64| s.oracle.update_at(x).expect("checked above");
        let first = UpdateIn::pinned(u(self, t));
        let tries: [(&str, Posted, &str); 5] = [
            ("a later update in the window", Posted::qualifying(u(self, t + 2)), "PriceOutsideOrderWindow"),
            ("an update before t*", Posted::qualifying(u(self, t - 1)), "PriceOutsideOrderWindow"),
            ("an update past the window", Posted::qualifying(u(self, t + w + 1)), "PriceOutsideOrderWindow"),
            ("another feed in the pinned account", Posted { update: UpdateIn { feed_ok: false, ..first }, feed_id: OTHER_FEED }, "OracleFeedIdMismatch"),
            ("the first update in another account", Posted { update: UpdateIn { pinned: false, ..first }, feed_id: OIL_FEED_ID }, "InvalidOracleAccount"),
        ];
        self.move_clock(t + w + 1).await;
        let mut results = Vec::new();
        for (what, posted, code) in tries {
            let n0 = self.chain.transactions;
            self.execute_pending(pi, posted, Executor::Keeper, "execute_order_probe").await;
            results.push((what, self.refusal(n0, code)));
        }
        let all = results.iter().all(|(_, r)| r.is_ok());
        self.probe_check("price_pick_refused", all, || format!("{:?}", results));
        let out = self.execute_pending(pi, Posted::qualifying(u(self, t)), Executor::Keeper, "execute_order").await;
        let ok = matches!(out, Some(Outcome::Filled { publish_time, .. } | Outcome::NotFilled { publish_time, .. }) if publish_time == t);
        self.probe_check("first_update_executes", ok, || format!("the update at t* {}: {:?}", t, out));
    }

    /// The deadline's two sides (D57): one second before it a cancellation
    /// is refused (BeforeExecDeadline) and the order executes; at it the
    /// execution is refused (PastExecDeadline) and the cancellation returns
    /// the whole reserve.
    async fn probe_deadlines(&mut self) {
        let m = self.market().await;
        let (d, w) = (crate::orders::min_delay(&m), crate::orders::publish_window(&m));
        let t = self.now.max(self.published_at) + d;
        if t + w + crate::orders::EXEC_GRACE_SECS > self.tick_end || self.oracle.first_update_at_or_after(t, t + w).map(|u| u.publish_time) != Some(t) {
            return;
        }
        self.adversary.done.insert("deadlines");
        let p = self.agent_named("prober");
        let side = self.lowering_side().await;
        let a = self.open_house(p, side, 10 * CONTRACT, 5_000, 100.0, "commit_order").await;
        let b = self.open_house(p, side, 10 * CONTRACT, 5_000, 100.0, "commit_order").await;
        let (Some(a), Some(b)) = (a, b) else {
            self.probe_skip("deadlines", "the commits did not land");
            return;
        };
        for pi in [a, b] {
            self.ledger.pending[pi].self_execute = false;
        }
        let deadline = self.ledger.pending[a].order.exec_deadline;
        let u = self.oracle.update_at(t).expect("checked above");
        self.move_clock(deadline - 1).await;
        let n0 = self.chain.transactions;
        self.cancel_pending(a, "cancel_expired_probe").await;
        let early_cancel = self.refusal(n0, "BeforeExecDeadline");
        let before = self.execute_pending(a, Posted::qualifying(u), Executor::Keeper, "execute_order").await;
        self.move_clock(deadline).await;
        let n0 = self.chain.transactions;
        self.execute_pending(b, Posted::qualifying(u), Executor::Keeper, "execute_order_probe").await;
        let late_execute = self.refusal(n0, "PastExecDeadline");
        let cancelled = self.cancel_pending(b, "cancel_expired").await;
        let reserved = self.ledger.pending[b].reserved;
        let ok = early_cancel.is_ok()
            && matches!(before, Some(Outcome::Filled { .. } | Outcome::NotFilled { .. }))
            && late_execute.is_ok()
            && matches!(cancelled, Some(Outcome::Cancelled { cause: crate::orders::CAUSE_EXPIRED, refund }) if refund == reserved);
        self.probe_check("deadlines", ok, || {
            format!("deadline {}: cancel at -1 {:?}, execute at -1 {:?}; execute at it {:?}, cancel at it {:?} (reserve {})", deadline, early_cancel, before, late_execute, cancelled, reserved)
        });
    }

    /// A position with a close pending (D57): a second close order, a
    /// settle_position_pnl and a deficit ADL of it are refused
    /// (ClosePending); the reserved keeper fee is not withdrawable; and an
    /// owner who empties its free balance cannot stop the keeper's
    /// execution (the instruction takes no token account of the owner's;
    /// the fee comes from the payout).
    async fn probe_close_pending(&mut self) {
        self.adversary.done.insert("close_pending");
        let p = self.agent_named("prober");
        let side = self.lowering_side().await;
        let n = self.ledger.positions.len();
        let end = self.open_now(p, side, 10 * CONTRACT, 5_000, "commit_order").await;
        if !matches!(end, Some(PendingEnd::Filled { .. })) || self.ledger.positions.len() == n {
            self.probe_skip("owner_cannot_block", "the prober's open did not fill");
            return;
        }
        let idx = n;
        let Some(pi) = self.commit_close(idx, 0, "commit_close").await else {
            self.probe_skip("owner_cannot_block", "the close's commit did not land");
            return;
        };
        self.ledger.pending[pi].self_execute = false;
        let n0 = self.chain.transactions;
        self.commit_close(idx, 0, "commit_close_probe").await;
        self.probe_rejected("close_pending_double_close", n0, "ClosePending");
        let n0 = self.chain.transactions;
        self.settle_pnl_one(idx, "settle_pnl_probe").await;
        self.probe_rejected("settle_close_pending", n0, "ClosePending");
        let kp = self.keeper.kp.insecure_clone();
        let n0 = self.chain.transactions;
        self.adl_by(idx, model::ADL_DEFICIT, 0, "adl_probe", &kp).await;
        self.probe_rejected("adl_close_pending", n0, "ClosePending");
        // The owner takes every free unit out; the reserve stays
        let free = self.user_of(p).await.collateral_balance;
        if free > 0 {
            self.withdraw(p, free, "withdraw").await;
        }
        let n0 = self.chain.transactions;
        self.withdraw(p, 1, "withdraw_probe").await;
        self.probe_rejected("reserve_not_withdrawable", n0, "InsufficientCollateral");
        let fee = self.ledger.pending[pi].keeper_fee;
        self.resolve_orders(&[pi]).await;
        let end = self.ledger.pending[pi].end.clone();
        self.probe_check("owner_cannot_block", matches!(end, Some(PendingEnd::Filled { keeper_fee, .. }) if keeper_fee == fee), || {
            format!("the owner emptied its balance; the close ended {:?} (keeper fee {})", end, fee)
        });
        self.redeposit(p).await;
    }

    /// A venue fill cannot take the OI an order reserved (D57 (1)): with the
    /// OI cap lowered to the open's worst case, a fill the cap would admit
    /// without the reservation is refused (OpenInterestCapExceeded), and the
    /// order still fills. The cap is put back after.
    async fn probe_venue_cap(&mut self) {
        let p = self.agent_named("prober");
        let size = 10 * CONTRACT;
        let m = self.market().await;
        let (l, s) = (m.long_open_interest + m.pending_long_oi, m.short_open_interest + m.pending_short_oi);
        let side = if l >= s { Side::Long } else { Side::Short };
        let buy = side == Side::Long;
        if self.best_quote(p, buy).await.is_none() {
            // No quote to take this tick
            return;
        }
        self.adversary.done.insert("venue_cap");
        let Some(pi) = self.open_house(p, side, size, 5_000, 100.0, "commit_order").await else {
            self.probe_skip("venue_fill_consumes_cap", "the open's commit did not land");
            return;
        };
        self.ledger.pending[pi].self_execute = false;
        let m = self.market().await;
        let old = m.max_open_interest;
        let cap = (m.long_open_interest + m.pending_long_oi).max(m.short_open_interest + m.pending_short_oi);
        if !self.admin_config(|c| c.max_open_interest = cap).await {
            self.probe_skip("venue_fill_consumes_cap", "update_market_config refused");
            self.resolve_orders(&[pi]).await;
            return;
        }
        let n0 = self.chain.transactions;
        if let Some((mm, quote, q)) = self.best_quote(p, buy).await {
            self.prober_take_from(mm, quote, &q, buy, size, 5_000, None, Some(|x| x)).await;
        }
        let refused = self.refusal(n0, "OpenInterestCapExceeded");
        self.resolve_orders(&[pi]).await;
        let end = self.ledger.pending[pi].end.clone();
        self.admin_config(|c| c.max_open_interest = old).await;
        self.probe_check("venue_fill_consumes_cap", refused.is_ok() && matches!(end, Some(PendingEnd::Filled { .. })), || {
            format!("OI cap {} at the order's worst case: the venue fill {:?}, the order {:?}", cap, refused, end)
        });
    }

    // --- settlement (D35, D18) ----------------------------------------------------------------

    /// Before settlement: the sandwiching LP deposits, to request right after
    /// the settled market's whole-fund sweep (sweep_pass checks it).
    pub async fn arm_sweep_sandwich(&mut self) {
        let Some(l) = self.lp_named("lp-sandwich") else { return };
        self.crank_funding().await;
        if self.pending_total().await > 0 || !self.in_session() {
            self.probe_skip("lp_sandwich_sweep", "no deposit before settlement");
            return;
        }
        match self.sandwich_deposit(l, SANDWICH).await {
            Some(shares) => self.adversary.sweep_sandwich = Some((l, shares)),
            None => self.probe_skip("lp_sandwich_sweep", "the deposit before settlement was refused"),
        }
    }

    /// Right after settlement: a matured LP request is refused inside the
    /// settled quiet time (D41), so the losers' deficits are booked before
    /// an LP exits at a NAV that still counts their losses.
    async fn probe_settled_lp_withdraw(&mut self) {
        let m = self.market().await;
        let p = crate::chain::pool_params();
        let quiet = p.profit_close_quiet_secs.max(p.lp_reopen_quiet_secs) as i64;
        if m.settled_at == 0 || self.now - m.settled_at >= quiet {
            self.probe_skip("settled_lp_withdraw_quiet", "past the quiet time");
            return;
        }
        let mut matured = None;
        for l in 0..self.lps.len() {
            let pos = self.lp_position(l).await;
            if pos.pending_shares > 0 && self.now >= pos.unlock_at {
                matured = Some(l);
                break;
            }
        }
        let Some(l) = matured else {
            self.probe_skip("settled_lp_withdraw_quiet", "no matured request at settlement");
            return;
        };
        let n0 = self.chain.transactions;
        self.lp_withdraw_settled(l, "lp_withdraw_probe").await;
        self.probe_rejected("settled_lp_withdraw_quiet", n0, "LpFlowWindowClosed");
    }

    /// Right after settlement: a winner's settled close is refused inside the
    /// quiet time (D35), so the keeper books the losers' deficits first; its
    /// owner's close order is refused outright (MarketSettled: a settled
    /// market closes at the settlement price, through close_settled_position).
    async fn probe_settled_winner(&mut self) {
        let m = self.market().await;
        let quiet = crate::chain::pool_params().profit_close_quiet_secs as i64;
        let winner = self.ledger.open.iter().copied().map(|i| (model::realized(&self.ledger.positions[i].state, m.settlement_price, m.cumulative_funding), i))
            .filter(|&(r, _)| r > 0).max();
        let Some((_, idx)) = winner else {
            self.probe_skip("settled_winner_close_quiet", "no winner at the settlement price");
            return;
        };
        if m.settled_at == 0 || self.now - m.settled_at >= quiet {
            self.probe_skip("settled_winner_close_quiet", "past the quiet time");
            return;
        }
        let n0 = self.chain.transactions;
        self.close_settled_one(idx).await;
        self.probe_rejected("settled_winner_close_quiet", n0, "ProfitCloseQuiet");
        let n0 = self.chain.transactions;
        self.commit_close(idx, 0, "commit_close_probe").await;
        self.probe_rejected("settled_owner_commit_close", n0, "MarketSettled");
    }

    /// The sweep sandwich's check, after the settled market's whole-fund
    /// sweep: the LP's request is worth no more than its shares were just
    /// before the sweep, plus their share of the pending the sweep repaid
    /// (the rest vests, D18).
    pub async fn check_sweep_sandwich(&mut self, value_before: u64, recovered: u64, lp_shares: u64) {
        let Some((l, shares)) = self.adversary.sweep_sandwich.take() else { return };
        let Some(value) = self.sandwich_exit(l, shares).await else {
            self.probe_skip("lp_sandwich_sweep", "the request after the sweep was refused");
            return;
        };
        let allowed = value_before as u128 + (recovered as u128 * shares as u128 + lp_shares as u128) / lp_shares.max(1) as u128 + 1;
        self.probe_check("lp_sandwich_sweep", (value as u128) <= allowed, || format!("worth {} before the sweep (+{} recovered pending), requested {} after", value_before, recovered, value));
    }

    /// The sandwiching LP's shares at NAV_redeem now, if a sweep sandwich is armed.
    pub async fn sweep_sandwich_value(&mut self) -> Option<(u64, u64)> {
        let (_, shares) = self.adversary.sweep_sandwich?;
        let st = self.st().await;
        let v = model::view(&st.pool, &st.m, st.m.settlement_price.max(1), self.now).ok()?;
        Some((pm::redeem_value(shares, st.pool.lp_shares, v.nav_redeem), st.pool.lp_shares))
    }
}
