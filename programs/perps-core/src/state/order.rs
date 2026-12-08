use anchor_lang::prelude::*;
use crate::errors::PerpsError;
use crate::pool_math;
use crate::state::{
    Market, Peak, PoolParams, Position, PositionStatus, Side, UserAccount, MAX_MIN_DELAY_SECS, MAX_PUBLISH_WINDOW_SECS,
};

/// Seconds after the publish window during which a qualifying update can
/// still be executed: `exec_deadline = t* + publish_window_secs + this`
/// (docs/lp-pool.md D57 (4)). An order is executable while the clock is
/// before `exec_deadline` and cancellable at or after it, never both.
pub const EXEC_GRACE_SECS: i64 = 15;

/// Upper bound on `exec_deadline − committed_at` for any order commit can
/// create: commit refuses a pinned feed more than `min_delay` ahead of the
/// clock (ClockBehindFeed), so `t* <= t_c + 2·min_delay`, and
/// `exec_deadline = t* + publish_window + EXEC_GRACE_SECS`. At the maximum
/// bounds: 2·30 + 40 + 15 = 115 s. It also bounds how long after its t* an
/// order can still execute. Assumes the lead estimate of
/// `Market::order_target_time` is 0 (D57 (3)); a non-zero lead adds to it.
pub const MAX_ORDER_LIFETIME_SECS: i64 =
    2 * MAX_MIN_DELAY_SECS as i64 + MAX_PUBLISH_WINDOW_SECS as i64 + EXEC_GRACE_SECS;

/// What a `PendingOrder` does when executed. Tags are pinned (the keeper,
/// SDK and frontend decode byte 72); append new kinds at the end.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum OrderKind {
    /// Open a house position (`position` is the Opening `Position`).
    #[default]
    Open,
    /// Close the whole of an open position (any `ExecutionSource`).
    Close,
    /// Mint LP shares from reserved collateral (`position` is the
    /// `LpPosition`).
    LpDeposit,
    /// Claim a matured LP withdrawal request into collateral (`position` is
    /// the `LpPosition`).
    LpWithdraw,
}

/// One committed order (docs/lp-pool.md D57), filled at the first Pyth
/// update published at or after `target_time`. PDA
/// `[PendingOrder::SEED, owner, market, nonce (u64 LE)]`; closed on execute
/// or cancel, with the rent back to the owner.
///
/// Offsets (with the discriminator) in comments; pinned by
/// `pending_order_layout_is_pinned` and `tests/fixtures/pending_order.bin`,
/// which the keeper decodes. `owner` and `market` sit at the same offsets
/// as on `Position`, so the same memcmp filters find both.
///
/// The fields from 301 are the pool terms an open's fill depends on, as
/// commit saw them (D57 (13)): the skew pricing, the drawdown freeze line
/// and the drawdown peak. Execution decides the fill under these, so a peak
/// touched after t* at a later price cannot change the outcome. No params
/// change can take effect while an order is live (`params_for_order`), so
/// the params snapshot equals the pool's at execution; it stays as the
/// record of what the commit checked. A close records none of them. An LP
/// claim records the drawdown peak the same way, for its drawdown block
/// (instructions/lp_orders.rs).
///
/// LP kinds (D57 (8)): `position` is the LpPosition; `size` is a deposit's
/// amount or a claim's pending shares; `reserved` is a deposit's `amount +
/// keeper_fee`, or a claim's `min(keeper_fee, free balance)` (the claim
/// pays the rest of its fee from the payout); side, leverage, the price and
/// margin bounds, the referral and the skew snapshot stay zero.
#[account]
#[derive(Default)]
pub struct PendingOrder {                    // offset
    pub owner: Pubkey,                       //   8
    pub market: Pubkey,                      //  40
    pub kind: OrderKind,                     //  72
    pub side: Side,                          //  73  opens; closes: the position's side
    pub bump: u8,                            //  74
    pub leverage: u32,                       //  75  opens (3 decimals, 10x = 10_000)
    pub nonce: u64,                          //  79  UserAccount.order_nonce after the commit; >= 1
    pub size: u64,                           //  87  opens and closes: contracts; LpDeposit: amount; LpWithdraw: shares
    pub position: Pubkey,                    //  95  the Position this order opens or closes, or the LpPosition
    pub acceptable_price: u64,               // 127  worst fill (6 decimals); required for opens, 0 = none for closes
    pub max_collateral: u64,                 // 135  opens: the most margin the trader will post
    pub reserved: u64,                       // 143  moved from collateral_balance into reserved_collateral at commit; closes: min(keeper_fee, balance)
    pub keeper_fee: u64,                     // 151  Market.keeper_fee at commit
    pub feed_id: [u8; 32],                   // 159  Market.pyth_feed_id at commit
    pub oracle_program: Pubkey,              // 191  Market.oracle_program at commit
    pub anchor_publish_time: i64,            // 223  p_c: the pinned feed's publish_time at commit
    pub committed_at: i64,                   // 231  t_c: the clock at commit
    pub target_time: i64,                    // 239  t* (Market::order_target_time)
    pub exec_deadline: i64,                  // 247  t* + publish_window_secs + EXEC_GRACE_SECS
    pub referrer: Pubkey,                    // 255  referrer's wallet at commit_close; default = none (D57 (9))
    pub referral_discount_bps: u16,          // 287
    pub referral_reward_bps: u16,            // 289
    pub open_fee_bps: u16,                   // 291  PoolParams.open_fee_bps at commit (reserve bound)
    pub min_shares_out: u64,                 // 293  LpDeposit: fewest shares to accept; 0 = none
    pub skew_scale: u64,                     // 301  opens: PoolParams.skew_scale at commit
    pub max_impact_bps: u16,                 // 309  opens: PoolParams.max_impact_bps at commit
    pub dd_freeze_bps: u16,                  // 311  opens: PoolParams.dd_freeze_bps at commit
    pub nps_peak: u64,                       // 313  opens, LP claims: the drawdown peak as commit's touch would leave it; LpDeposit: 0
    pub nps_peak_at: i64,                    // 321  opens, LP claims: when that peak was set
}                                            // 329..365 padding (36), D57 (13)

impl PendingOrder {
    pub const SEED: &'static [u8] = b"order";
    /// Seed prefix of a `Position` created by an open order:
    /// `[POSITION_SEED, owner, market, nonce (u64 LE)]`, the order's own
    /// nonce. Distinct from open_position's `[b"position", .., total_positions]`
    /// so the two never collide while both exist (D57 (12)); like venue
    /// fills' `vposition` / `vmaker`.
    pub const POSITION_SEED: &'static [u8] = b"oposition";
    /// Reserved tail, room to snapshot fill-relevant pool params (D57
    /// (13)). The opens' snapshot (skew_scale .. nps_peak_at) took 28 bytes
    /// of the 64, so `LEN` and the rent did not change.
    pub const PADDING: usize = 36;
    pub const LEN: usize = 8 + 32 * 2 + 1 + 1 + 1 + 4 + 8 * 2 + 32 + 8 * 4 + 32 + 32 + 8 * 4 + 32 + 2 * 3 + 8
        + 8 + 2 * 2 + 8 * 2
        + PendingOrder::PADDING; // 365

    /// `t* + publish_window_secs` as snapshotted at commit: the latest
    /// `publish_time` a qualifying update may have. Derived from the order,
    /// so a config change after the commit does not move it.
    pub fn publish_deadline(&self) -> i64 {
        self.exec_deadline.saturating_sub(EXEC_GRACE_SECS)
    }

    /// Executable at `now`: strictly before `exec_deadline`.
    pub fn executable(&self, now: i64) -> bool {
        now < self.exec_deadline
    }

    /// Cancellable as expired at `now`: at or after `exec_deadline`.
    pub fn expired(&self, now: i64) -> bool {
        now >= self.exec_deadline
    }

    /// An open order's `open_notional_bound`, recomputed from the fields
    /// commit wrote, so execute and cancel release exactly what commit
    /// reserved in `UserAccount.pending_house_notional`.
    pub fn open_bound(&self) -> Option<u64> {
        pool_math::open_notional_bound(self.side == Side::Long, self.size, self.acceptable_price, self.max_collateral, self.leverage)
    }

    /// The open fee an open order reserved at commit: `reserved −
    /// max_collateral − keeper_fee`, the `open_fee_reserve` of its bound.
    pub fn open_fee_reserved(&self) -> Option<u64> {
        self.reserved.checked_sub(self.max_collateral)?.checked_sub(self.keeper_fee)
    }

    /// The params an open order's fill is decided under: the pool's `pool`
    /// with the fill-relevant ones as commit snapshotted them (the open fee,
    /// the skew pricing and the drawdown freeze line, D57 (13)). Nothing that
    /// decides the fill comes from `pool`: the exposure caps it would read
    /// are not checked at execution (D57 (1)). What does (the haircut in the
    /// reported NAV, the fee split) cannot have changed since the commit
    /// (`params_for_order`).
    pub fn fill_params(&self, pool: &PoolParams) -> PoolParams {
        PoolParams {
            open_fee_bps: self.open_fee_bps,
            skew_scale: self.skew_scale,
            max_impact_bps: self.max_impact_bps,
            dd_freeze_bps: self.dd_freeze_bps,
            ..*pool
        }
    }

    /// The drawdown peak commit snapshotted, which execution touches at t*
    /// with the t* valuation (D57 (13)): an open's for its freeze, an LP
    /// claim's for its drawdown block.
    pub fn peak(&self) -> Peak {
        Peak { nps: self.nps_peak, at: self.nps_peak_at }
    }

    /// Whether a close order still closes `p`: Open, and its pending close is
    /// this order. A full liquidation or ADL, close_settled_position and any
    /// other close clear `close_order_nonce` (D57 (11)), so the order is then
    /// void and resolves with no price and no fee.
    pub fn still_closes(&self, p: &Position) -> bool {
        p.status == PositionStatus::Open && p.close_order_nonce == self.nonce
    }
}

// --- Reserves (docs/lp-pool.md D57) -------------------------------------------
//
// An order's collateral moves between two balances of its owner's
// UserAccount, `collateral_balance` (free) and `reserved_collateral`;
// `LpPool.free_collateral` is their sum over every account, so none of these
// moves it. A keeper fee goes to the executor's UserAccount in the same
// market, which `free_collateral` also counts.

/// Move `x` of the owner's free balance into the order reserve at commit.
/// InsufficientCollateral if the balance does not hold it.
pub fn reserve(user: &mut UserAccount, x: u64) -> Result<()> {
    user.collateral_balance = user.collateral_balance.checked_sub(x).ok_or(PerpsError::InsufficientCollateral)?;
    user.reserved_collateral = user.reserved_collateral.checked_add(x).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// Return `x` of the order reserve to the owner's free balance, less
/// `charge`, the keeper fee, which the caller credits with `credit_keeper`.
/// BucketUnderflow if the reserve does not hold `x` or the charge exceeds
/// it: an invariant, since execute and cancel release only what commit
/// reserved.
pub fn release(user: &mut UserAccount, x: u64, charge: u64) -> Result<()> {
    let back = x.checked_sub(charge).ok_or(PerpsError::BucketUnderflow)?;
    user.reserved_collateral = user.reserved_collateral.checked_sub(x).ok_or(PerpsError::BucketUnderflow)?;
    user.collateral_balance = user.collateral_balance.checked_add(back).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// Credit a keeper fee of `x` to the executor's free balance.
pub fn credit_keeper(keeper: &mut UserAccount, x: u64) -> Result<()> {
    keeper.collateral_balance = keeper.collateral_balance.checked_add(x).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// Reserve an open order's cap headroom at commit (cap option A, D57 (1)):
/// `size` of open interest on its side and of pending buys or sells (a long
/// buys), and `bound` of house notional on its owner's account.
pub fn reserve_open(m: &mut Market, user: &mut UserAccount, side: Side, size: u64, bound: u64) -> Result<()> {
    let (oi, flow) = match side {
        Side::Long => (&mut m.pending_long_oi, &mut m.pending_buy_size),
        Side::Short => (&mut m.pending_short_oi, &mut m.pending_sell_size),
    };
    *oi = oi.checked_add(size).ok_or(PerpsError::MathOverflow)?;
    *flow = flow.checked_add(size).ok_or(PerpsError::MathOverflow)?;
    user.pending_house_notional = user.pending_house_notional.checked_add(bound).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// Release what `reserve_open` took, exactly, when the order is executed
/// (filled or not) or cancelled. BucketUnderflow on an invariant violation.
pub fn release_open(m: &mut Market, user: &mut UserAccount, side: Side, size: u64, bound: u64) -> Result<()> {
    let (oi, flow) = match side {
        Side::Long => (&mut m.pending_long_oi, &mut m.pending_buy_size),
        Side::Short => (&mut m.pending_short_oi, &mut m.pending_sell_size),
    };
    *oi = oi.checked_sub(size).ok_or(PerpsError::BucketUnderflow)?;
    *flow = flow.checked_sub(size).ok_or(PerpsError::BucketUnderflow)?;
    user.pending_house_notional = user.pending_house_notional.checked_sub(bound).ok_or(PerpsError::BucketUnderflow)?;
    Ok(())
}

/// The direction of the trade that closes a position on `side`: closing a
/// long sells, closing a short buys.
pub fn closing_trade(side: Side) -> Side {
    match side {
        Side::Long => Side::Short,
        Side::Short => Side::Long,
    }
}

/// Reserve a close order's net headroom at commit (cap option A, D57 (1)):
/// `size` of pending sells for a long's close, of pending buys for a short's
/// (`closing_trade`). A close reserves no OI, which it only lowers, and no
/// house notional, which it only lowers.
pub fn reserve_close(m: &mut Market, side: Side, size: u64) -> Result<()> {
    let flow = match closing_trade(side) {
        Side::Long => &mut m.pending_buy_size,
        Side::Short => &mut m.pending_sell_size,
    };
    *flow = flow.checked_add(size).ok_or(PerpsError::MathOverflow)?;
    Ok(())
}

/// Release what `reserve_close` took, exactly (the order's `size` as
/// committed, whatever is left of the position), when the order is executed
/// (filled or not) or cancelled. BucketUnderflow on an invariant violation.
pub fn release_close(m: &mut Market, side: Side, size: u64) -> Result<()> {
    let flow = match closing_trade(side) {
        Side::Long => &mut m.pending_buy_size,
        Side::Short => &mut m.pending_sell_size,
    };
    *flow = flow.checked_sub(size).ok_or(PerpsError::BucketUnderflow)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes<T: anchor_lang::AccountSerialize>(account: &T) -> Vec<u8> {
        let mut out = Vec::new();
        account.try_serialize(&mut out).unwrap();
        out
    }

    /// Every field distinct, so a moved field shows up as a mismatch. The
    /// keeper's `PendingOrderData` test expects these values.
    pub(crate) fn sample_order() -> PendingOrder {
        PendingOrder {
            owner: Pubkey::new_from_array([0x11; 32]),
            market: Pubkey::new_from_array([0x22; 32]),
            kind: OrderKind::LpWithdraw,
            side: Side::Short,
            bump: 0xfc,
            leverage: 0x0100_0001,
            nonce: 0x0800_0000_0000_0002,
            size: 0x0800_0000_0000_0003,
            position: Pubkey::new_from_array([0x33; 32]),
            acceptable_price: 0x0800_0000_0000_0004,
            max_collateral: 0x0800_0000_0000_0005,
            reserved: 0x0800_0000_0000_0006,
            keeper_fee: 0x0800_0000_0000_0007,
            feed_id: [0x44; 32],
            oracle_program: Pubkey::new_from_array([0x55; 32]),
            anchor_publish_time: -0x0800_0000_0000_0008,
            committed_at: 0x0800_0000_0000_0009,
            target_time: 0x0800_0000_0000_000a,
            exec_deadline: 0x0800_0000_0000_000b,
            referrer: Pubkey::new_from_array([0x66; 32]),
            referral_discount_bps: 0x0201,
            referral_reward_bps: 0x0202,
            open_fee_bps: 0x0203,
            min_shares_out: 0x0800_0000_0000_000c,
            skew_scale: 0x0800_0000_0000_000d,
            max_impact_bps: 0x0204,
            dd_freeze_bps: 0x0205,
            nps_peak: 0x0800_0000_0000_000e,
            nps_peak_at: -0x0800_0000_0000_000f,
        }
    }

    #[test]
    fn pending_order_layout_is_pinned() {
        assert_eq!(PendingOrder::LEN, 365);
        assert_eq!(
            8 + anchor_lang::prelude::borsh::to_vec(&PendingOrder::default()).unwrap().len() + PendingOrder::PADDING,
            PendingOrder::LEN
        );
        // Not Position::LEN: the localnet checker and bots scan positions by
        // dataSize 168 without a discriminator filter
        assert_ne!(PendingOrder::LEN, crate::state::Position::LEN);
        // sha256("account:PendingOrder")[..8], the keeper's programSubscribe filter
        assert_eq!(PendingOrder::DISCRIMINATOR, &[37, 33, 135, 93, 153, 120, 206, 95]);
        assert_eq!(PendingOrder::SEED, b"order");
        assert_eq!(PendingOrder::POSITION_SEED, b"oposition");

        let o = sample_order();
        let b = bytes(&o);
        assert_eq!(b.len(), PendingOrder::LEN - PendingOrder::PADDING);
        assert_eq!(&b[..8], PendingOrder::DISCRIMINATOR);
        let u64_at = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let i64_at = |at: usize| i64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let u16_at = |at: usize| u16::from_le_bytes(b[at..at + 2].try_into().unwrap());
        assert_eq!(&b[8..40], o.owner.as_ref());
        assert_eq!(&b[40..72], o.market.as_ref());
        assert_eq!((b[72], b[73], b[74]), (3, 1, 0xfc));
        assert_eq!(u32::from_le_bytes(b[75..79].try_into().unwrap()), o.leverage);
        assert_eq!([u64_at(79), u64_at(87)], [o.nonce, o.size]);
        assert_eq!(&b[95..127], o.position.as_ref());
        assert_eq!(
            [u64_at(127), u64_at(135), u64_at(143), u64_at(151)],
            [o.acceptable_price, o.max_collateral, o.reserved, o.keeper_fee]
        );
        assert_eq!(&b[159..191], &o.feed_id);
        assert_eq!(&b[191..223], o.oracle_program.as_ref());
        assert_eq!(
            [i64_at(223), i64_at(231), i64_at(239), i64_at(247)],
            [o.anchor_publish_time, o.committed_at, o.target_time, o.exec_deadline]
        );
        assert_eq!(&b[255..287], o.referrer.as_ref());
        assert_eq!([u16_at(287), u16_at(289), u16_at(291)], [o.referral_discount_bps, o.referral_reward_bps, o.open_fee_bps]);
        assert_eq!(u64_at(293), o.min_shares_out);
        assert_eq!(u64_at(301), o.skew_scale);
        assert_eq!([u16_at(309), u16_at(311)], [o.max_impact_bps, o.dd_freeze_bps]);
        assert_eq!((u64_at(313), i64_at(321)), (o.nps_peak, o.nps_peak_at));
        assert_eq!(b.len(), 329);

        // owner and market at Position's offsets
        let p = crate::state::Position { owner: o.owner, market: o.market, ..Default::default() };
        let pb = bytes(&p);
        assert_eq!(&pb[8..72], &b[8..72]);
    }

    #[test]
    fn order_kind_tags_are_pinned() {
        let tag = |k: OrderKind| anchor_lang::prelude::borsh::to_vec(&k).unwrap();
        assert_eq!(
            [tag(OrderKind::Open), tag(OrderKind::Close), tag(OrderKind::LpDeposit), tag(OrderKind::LpWithdraw)],
            [vec![0], vec![1], vec![2], vec![3]]
        );
    }

    #[test]
    fn deadlines_are_disjoint() {
        let o = PendingOrder { target_time: 1_000, exec_deadline: 1_000 + 30 + EXEC_GRACE_SECS, ..Default::default() };
        assert_eq!(o.publish_deadline(), 1_030);
        for now in [o.exec_deadline - 1, o.exec_deadline, o.exec_deadline + 1] {
            assert_ne!(o.executable(now), o.expired(now), "{}", now);
        }
        assert!(o.executable(o.exec_deadline - 1));
        assert!(o.expired(o.exec_deadline));
        assert_eq!(MAX_ORDER_LIFETIME_SECS, 115);
    }

    /// A reserve and its release with a keeper fee move value between
    /// balances only: owner free + reserved + keeper free is unchanged.
    #[test]
    fn reserve_release_and_keeper_credit_conserve() {
        let mut u = UserAccount { collateral_balance: 1_000, reserved_collateral: 7, ..Default::default() };
        let mut k = UserAccount { collateral_balance: 5, ..Default::default() };
        let total = |u: &UserAccount, k: &UserAccount| u.collateral_balance + u.reserved_collateral + k.collateral_balance;
        let before = total(&u, &k);
        assert_eq!(reserve(&mut u, 1_001).unwrap_err(), PerpsError::InsufficientCollateral.into());
        reserve(&mut u, 600).unwrap();
        assert_eq!((u.collateral_balance, u.reserved_collateral), (400, 607));
        release(&mut u, 600, 100).unwrap();
        credit_keeper(&mut k, 100).unwrap();
        assert_eq!((u.collateral_balance, u.reserved_collateral, k.collateral_balance), (900, 7, 105));
        assert_eq!(total(&u, &k), before);
        // Releasing more than is reserved, or charging more than released
        assert_eq!(release(&mut u, 8, 0).unwrap_err(), PerpsError::BucketUnderflow.into());
        assert_eq!(release(&mut u, 7, 8).unwrap_err(), PerpsError::BucketUnderflow.into());
        assert_eq!((u.collateral_balance, u.reserved_collateral), (900, 7));
    }

    /// A close reserves the closing trade's direction only: a long's close
    /// pending sells, a short's pending buys; released exactly.
    #[test]
    fn close_reservations_round_trip() {
        let mut m = Market { pending_long_oi: 3, pending_short_oi: 4, ..Default::default() };
        assert!(closing_trade(Side::Long) == Side::Short && closing_trade(Side::Short) == Side::Long);
        reserve_close(&mut m, Side::Long, 10).unwrap();
        reserve_close(&mut m, Side::Short, 6).unwrap();
        assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size), (3, 4, 6, 10));
        release_close(&mut m, Side::Long, 10).unwrap();
        assert_eq!((m.pending_buy_size, m.pending_sell_size), (6, 0));
        assert_eq!(release_close(&mut m, Side::Short, 7).unwrap_err(), PerpsError::BucketUnderflow.into());
        release_close(&mut m, Side::Short, 6).unwrap();
        assert_eq!((m.pending_long_oi, m.pending_short_oi, m.pending_buy_size, m.pending_sell_size), (3, 4, 0, 0));
    }

    /// The cap reservation of an open order is released exactly, per side.
    #[test]
    fn open_reservations_round_trip() {
        let mut m = Market::default();
        let mut u = UserAccount::default();
        reserve_open(&mut m, &mut u, Side::Long, 10, 750).unwrap();
        reserve_open(&mut m, &mut u, Side::Short, 4, 300).unwrap();
        assert_eq!((m.pending_long_oi, m.pending_buy_size, m.pending_short_oi, m.pending_sell_size), (10, 10, 4, 4));
        assert_eq!(u.pending_house_notional, 1_050);
        release_open(&mut m, &mut u, Side::Long, 10, 750).unwrap();
        assert_eq!((m.pending_long_oi, m.pending_buy_size, m.pending_short_oi, m.pending_sell_size, u.pending_house_notional), (0, 0, 4, 4, 300));
        assert_eq!(release_open(&mut m, &mut u, Side::Short, 5, 300).unwrap_err(), PerpsError::BucketUnderflow.into());
        // The order recomputes the bound commit reserved; the fee is the rest
        let o = PendingOrder {
            side: Side::Long, size: 100_000_000, acceptable_price: 75_500_000, max_collateral: 800_000_000, leverage: 10_000,
            reserved: 800_000_000 + 3_775_000 + 100_000, keeper_fee: 100_000, ..Default::default()
        };
        assert_eq!(o.open_bound(), Some(7_550_000_000));
        assert_eq!(o.open_fee_reserved(), Some(3_775_000));
        assert_eq!(pool_math::open_fee_reserve(o.open_bound().unwrap(), 5), o.open_fee_reserved());
    }

    /// An open's fill params are the pool's with the commit's snapshot of
    /// the fill-relevant ones (D57 (13)), and its peak is the snapshot's.
    #[test]
    fn fill_terms_are_the_commit_snapshot() {
        let o = sample_order();
        let pool = PoolParams::production();
        let p = o.fill_params(&pool);
        assert_eq!((p.open_fee_bps, p.skew_scale, p.max_impact_bps, p.dd_freeze_bps), (0x0203, 0x0800_0000_0000_000d, 0x0204, 0x0205));
        let rest = PoolParams { open_fee_bps: pool.open_fee_bps, skew_scale: pool.skew_scale, max_impact_bps: pool.max_impact_bps, dd_freeze_bps: pool.dd_freeze_bps, ..p };
        assert_eq!(rest, pool);
        assert_eq!(o.peak(), Peak { nps: 0x0800_0000_0000_000e, at: -0x0800_0000_0000_000f });
    }

    /// The order PDA, and the Position PDA of an open order, for the owner
    /// and OIL market `market_and_user_addresses_match_off_chain_derivation`
    /// pins (state/market.rs); off-chain derivations must match.
    #[test]
    fn order_and_position_seeds() {
        let owner: Pubkey = "11111111111111111111111111111112".parse().unwrap();
        let market: Pubkey = "6Chy7k9ArMFQamqogr5jsYVoRTbnP9TaCxvDqRV6ntD9".parse().unwrap();
        let nonce = 1u64;
        let (order, _) = Pubkey::find_program_address(
            &[PendingOrder::SEED, owner.as_ref(), market.as_ref(), &nonce.to_le_bytes()],
            &crate::ID,
        );
        let (position, _) = Pubkey::find_program_address(
            &[PendingOrder::POSITION_SEED, owner.as_ref(), market.as_ref(), &nonce.to_le_bytes()],
            &crate::ID,
        );
        let (legacy, _) = Pubkey::find_program_address(
            &[b"position", owner.as_ref(), market.as_ref(), &nonce.to_le_bytes()],
            &crate::ID,
        );
        assert_eq!(order.to_string(), "6PRXrpvS1xxEYcW6EpgNAqBa2rt3C1hPfM8R3ahhbSi3");
        assert_eq!(position.to_string(), "HDV5FU1bdGwjYRbdZmNv89npf6wrvinSYtbGkFecYzSs");
        // Never open_position's address for the same index
        assert_ne!(position, legacy);
    }

    /// The keeper's `PendingOrderData` test decodes this file. Regenerate
    /// with `UPDATE_FIXTURES=1 cargo test -p perps-core --lib fixtures`.
    #[test]
    fn fixtures_match_the_serialized_order() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        let path = format!("{}/pending_order.bin", dir);
        let data = bytes(&sample_order());
        if std::env::var_os("UPDATE_FIXTURES").is_some() {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(&path, &data).unwrap();
        }
        let fixture = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {}", path, e));
        assert_eq!(fixture, data, "pending_order.bin is stale");
        let decoded = <PendingOrder as anchor_lang::AccountDeserialize>::try_deserialize(&mut fixture.as_slice()).unwrap();
        assert_eq!(bytes(&decoded), fixture);
    }
}
