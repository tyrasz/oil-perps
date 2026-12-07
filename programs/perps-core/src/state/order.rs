use anchor_lang::prelude::*;
use crate::state::{Side, MAX_MIN_DELAY_SECS, MAX_PUBLISH_WINDOW_SECS};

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
    pub reserved: u64,                       // 143  moved from collateral_balance into reserved_collateral at commit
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
}                                            // 301..365 padding (64), D57 (13)

impl PendingOrder {
    pub const SEED: &'static [u8] = b"order";
    /// Seed prefix of a `Position` created by an open order:
    /// `[POSITION_SEED, owner, market, nonce (u64 LE)]`, the order's own
    /// nonce. Distinct from open_position's `[b"position", .., total_positions]`
    /// so the two never collide while both exist (D57 (12)); like venue
    /// fills' `vposition` / `vmaker`.
    pub const POSITION_SEED: &'static [u8] = b"oposition";
    /// Reserved tail, room to snapshot fill-relevant pool params (D57 (13)).
    pub const PADDING: usize = 64;
    pub const LEN: usize = 8 + 32 * 2 + 1 + 1 + 1 + 4 + 8 * 2 + 32 + 8 * 4 + 32 + 32 + 8 * 4 + 32 + 2 * 3 + 8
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
