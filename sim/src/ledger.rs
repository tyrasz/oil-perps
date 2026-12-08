//! What the simulation knows about on-chain objects it created. BanksClient
//! cannot enumerate program accounts, so every position, order, quote and
//! approval is recorded when the transaction that creates it lands, in
//! creation order (iteration never depends on key values, so a seed replays
//! exactly).

use crate::support::Pubkey;
use perps_core::state::{Position, PositionStatus, Side};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Route {
    /// A house open order (D57: committed, filled at t* against the pool)
    House,
    MmRegistry,
    Orderbook,
}

impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Route::House => "house",
            Route::MmRegistry => "mm_registry",
            Route::Orderbook => "orderbook",
        }
    }
}

/// What a position's settlements realized, summed over every piece (a close,
/// a liquidation or its stage-1 slices, ADL slices, settle_position_pnl).
/// Per piece, and so in total (invariant 4):
/// `paid + fees − top_up == collateral + realized − haircut + deficit`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Settlement {
    pub liquidated: bool,
    /// Paid out of the position: to the owner (tokens or free collateral) and to liquidators
    pub paid: i128,
    /// Close fees and penalties kept (insurance, treasury, cash)
    pub fees: i128,
    /// Stage-2 liquidator reward the insurance fund paid
    pub top_up: i128,
    /// Collateral released (add_margin included)
    pub collateral: i128,
    /// pnl + funding realized, before haircuts
    pub realized: i128,
    /// Solvency, bad-debt and cash haircuts on profits
    pub haircut: i128,
    /// Negative equity booked through the waterfall
    pub deficit: i128,
    /// Insurance's own draw (deficits it paid, reward top-ups)
    pub insurance_draw: i128,
    /// Last piece: the price it settled at (exec), the oracle, cumulative funding
    pub mark: u64,
    pub oracle: u64,
    pub cumulative_funding: i64,
    pub pieces: u32,
    /// Fully settled (no size left)
    pub done: bool,
}

impl Settlement {
    pub fn balanced(&self) -> bool {
        self.paid + self.fees - self.top_up == self.collateral + self.realized - self.haircut + self.deficit
    }
}

pub struct TrackedPosition {
    pub address: Pubkey,
    pub owner: usize,
    pub route: Route,
    pub pair: Option<usize>,
    pub opened_tick: u64,
    /// Last state read from chain
    pub state: Position,
    pub settled: Settlement,
}

impl TrackedPosition {
    pub fn is_open(&self) -> bool {
        self.state.status == PositionStatus::Open
    }

    pub fn side(&self) -> Side {
        self.state.side
    }

    pub fn signed_size(&self) -> i128 {
        crate::model::sign(self.state.side) * self.state.size as i128
    }
}

/// The two legs of one venue fill.
pub struct Pair {
    pub taker: usize,
    pub maker: usize,
    /// Opened by the colluding pair (invariant 12)
    pub collusion: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OrderEnd {
    Filled,
    /// fills reached max_fills; any remainder was cancelled
    MaxFills,
    Cancelled,
    Expired,
}

pub struct TrackedOrder {
    pub address: Pubkey,
    pub owner: usize,
    pub price: u64,
    pub placed_tick: u64,
    pub expires_at: i64,
    /// Still an account on chain
    pub live: bool,
    pub fills: u32,
    /// Fills smaller than the cross because of the per-fill cap
    pub capped_fills: u32,
    pub end: Option<OrderEnd>,
}

/// Who committed a delayed order (docs/lp-pool.md D57): an agent, or an LP
/// wallet (its LP orders go through its UserAccount, D57 (8)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Agent(usize),
    Lp(usize),
}

/// How a delayed order ended, as the chain's event reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingEnd {
    Filled { keeper_fee: u64, publish_time: i64, price: u64 },
    NotFilled { reason: String, keeper_fee: u64 },
    Cancelled { cause: u8 },
}

/// A delayed order the sim committed, what the sim knew when it did, and
/// how it ended (invariant 17 recomputes its window from these).
#[derive(Clone)]
pub struct TrackedPending {
    pub address: Pubkey,
    pub kind: perps_core::state::OrderKind,
    pub who: Who,
    /// The Position it opens (Opening) or closes, or the LpPosition
    pub position: Pubkey,
    /// A close's ledger index
    pub position_idx: Option<usize>,
    /// The clock and the pinned publish time at the commit, as the sim set them
    pub committed_at: i64,
    pub anchor_publish_time: i64,
    /// The pinned price at the commit
    pub anchor_price: u64,
    /// `min_delay` and `publish_window` in force at the commit
    pub min_delay: i64,
    pub window: i64,
    pub keeper_fee: u64,
    pub reserved: u64,
    /// The commit's instruction label
    pub label: String,
    /// The order as commit wrote it (read back once it landed)
    pub order: perps_core::state::PendingOrder,
    /// Still on chain
    pub live: bool,
    pub end: Option<PendingEnd>,
    /// When it ended (the clock of the transaction that ended it)
    pub ended_at: i64,
    /// The executor held a qualifying update and did not execute (a
    /// withheld order: its would-be fill price, for the report)
    pub withheld: Option<u64>,
    /// Who executes it: its owner (no keeper fee) or the keeper
    pub self_execute: bool,
    /// Invariant 15 judged its commit: an open (on its side's worst case),
    /// or a close that raised the real |net|. A close that did not is never
    /// refused at its commit (the exit-cap rule, `reserved_close_caps`), so
    /// its fill is the tracker's `exit_rule`, not `order_fill`
    pub commit_judged: bool,
}

impl TrackedPending {
    /// The target time recomputed from what the sim knew at the commit
    /// (D57): `max(t_c, p_c) + min_delay`.
    pub fn t_star(&self) -> i64 {
        self.committed_at.max(self.anchor_publish_time) + self.min_delay
    }

    /// `t* + publish_window + EXEC_GRACE_SECS`.
    pub fn deadline(&self) -> i64 {
        self.t_star() + self.window + crate::orders::EXEC_GRACE_SECS
    }
}

/// A VenueApproval and exactly what it must hold: the owner's last grant,
/// minus the margin every fill since committed (invariant 5).
pub struct TrackedApproval {
    pub address: Pubkey,
    pub cap: u64,
    pub exists: bool,
}

#[derive(Default)]
pub struct Ledger {
    pub positions: Vec<TrackedPosition>,
    pub by_address: HashMap<Pubkey, usize>,
    /// Indices of positions believed open, in creation order
    pub open: Vec<usize>,
    pub pairs: Vec<Pair>,
    pub orders: Vec<TrackedOrder>,
    pub approvals: Vec<TrackedApproval>,
    pub approval_index: HashMap<Pubkey, usize>,
    /// Quote address -> fills, in creation order
    pub quote_fills: Vec<(Pubkey, u32)>,
    /// Every delayed order committed, in commit order (D57)
    pub pending: Vec<TrackedPending>,
}

impl Ledger {
    pub fn add_position(&mut self, address: Pubkey, owner: usize, route: Route, tick: u64, state: Position) -> usize {
        let idx = self.positions.len();
        self.positions.push(TrackedPosition { address, owner, route, pair: None, opened_tick: tick, state, settled: Settlement::default() });
        self.by_address.insert(address, idx);
        self.open.push(idx);
        idx
    }

    pub fn add_pair(&mut self, taker: usize, maker: usize, collusion: bool) -> usize {
        let pair = self.pairs.len();
        self.pairs.push(Pair { taker, maker, collusion });
        self.positions[taker].pair = Some(pair);
        self.positions[maker].pair = Some(pair);
        pair
    }

    /// Record a new state for `idx`; drops it from the open set once it is not open.
    pub fn update(&mut self, idx: usize, state: Position) {
        let open = state.status == PositionStatus::Open;
        self.positions[idx].state = state;
        if !open {
            self.open.retain(|&i| i != idx);
        }
    }

    /// One settlement piece of `idx` landed.
    pub fn settle(&mut self, idx: usize, piece: Settlement) {
        let s = &mut self.positions[idx].settled;
        s.liquidated |= piece.liquidated;
        s.paid += piece.paid;
        s.fees += piece.fees;
        s.top_up += piece.top_up;
        s.collateral += piece.collateral;
        s.realized += piece.realized;
        s.haircut += piece.haircut;
        s.deficit += piece.deficit;
        s.insurance_draw += piece.insurance_draw;
        s.mark = piece.mark;
        s.oracle = piece.oracle;
        s.cumulative_funding = piece.cumulative_funding;
        s.pieces += 1;
        s.done = piece.done;
    }

    pub fn open_of(&self, owner: usize) -> Vec<usize> {
        self.open.iter().copied().filter(|&i| self.positions[i].owner == owner).collect()
    }

    /// Open positions of `owner` with no close pending: the ones it may close.
    pub fn closable_of(&self, owner: usize) -> Vec<usize> {
        self.open_of(owner).into_iter().filter(|&i| self.positions[i].state.close_order_nonce == 0).collect()
    }

    /// Indices of the live delayed orders, in commit order.
    pub fn live_pending(&self) -> Vec<usize> {
        (0..self.pending.len()).filter(|&i| self.pending[i].live).collect()
    }

    /// Whether `who` has a live delayed order of `kind`.
    pub fn has_pending(&self, who: Who, kind: perps_core::state::OrderKind) -> bool {
        self.pending.iter().any(|p| p.live && p.who == who && p.kind == kind)
    }

    /// Whether `who` has any live delayed order.
    pub fn any_pending(&self, who: Who) -> bool {
        self.pending.iter().any(|p| p.live && p.who == who)
    }

    /// The owner granted `cap` (approve or update), or the account now holds it.
    pub fn track_approval(&mut self, address: Pubkey, cap: u64) {
        match self.approval_index.get(&address) {
            Some(&i) => {
                self.approvals[i].cap = cap;
                self.approvals[i].exists = true;
            }
            None => {
                self.approval_index.insert(address, self.approvals.len());
                self.approvals.push(TrackedApproval { address, cap, exists: true });
            }
        }
    }

    pub fn approval_cap(&self, address: &Pubkey) -> Option<u64> {
        self.approval_index.get(address).map(|&i| &self.approvals[i]).filter(|a| a.exists).map(|a| a.cap)
    }

    pub fn revoke_approval(&mut self, address: &Pubkey) {
        if let Some(&i) = self.approval_index.get(address) {
            self.approvals[i].exists = false;
        }
    }

    pub fn record_quote_fill(&mut self, quote: Pubkey) {
        match self.quote_fills.iter_mut().find(|(q, _)| *q == quote) {
            Some(e) => e.1 += 1,
            None => self.quote_fills.push((quote, 1)),
        }
    }

    pub fn record_quote(&mut self, quote: Pubkey) {
        if !self.quote_fills.iter().any(|(q, _)| *q == quote) {
            self.quote_fills.push((quote, 0));
        }
    }
}
