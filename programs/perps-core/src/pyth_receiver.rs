// Pyth Solana Receiver `PriceUpdateV2` reader and writer, free of Anchor,
// Solana and program types so prop-amm (`include!`), mock-pyth (`#[path]`),
// the keeper (`#[path]`) and the tests share it. Keep it dependency-free, and
// keep `//` comments: `include!` rejects `//!`.
//
// The layout is pyth-solana-receiver-sdk 2.0.0's `PriceUpdateV2` (an Anchor
// `#[account]`, Borsh), pinned by a parity test against the SDK itself
// (`tests/pyth_receiver_parity.rs`):
//
//   [0..8)    discriminator sha256("account:PriceUpdateV2")[..8]
//   [8..40)   write_authority: Pubkey
//   [40]      verification_level tag: 0 = Partial { num_signatures: u8 }, 1 = Full
//   Full (the only level accepted; 133 bytes serialized, accounts are 134):
//   [41..73)  feed_id [u8; 32]
//   [73..81)  price i64
//   [81..89)  conf u64
//   [89..93)  exponent i32
//   [93..101) publish_time i64
//   [101..109) prev_publish_time i64
//   [109..117) ema_price i64
//   [117..125) ema_conf u64
//   [125..133) posted_slot u64
//   Partial: num_signatures at 41 and every later field one byte further.
//
// Why by hand and not the SDK (docs/lp-pool.md D47): the SDK's
// `Account<PriceUpdateV2>` fixes the owner to the Receiver's program id (no
// localnet mock), its `get_price_no_older_than` checks age one way only
// (any future publish time passes; `is_fresh` bounds it, D52), and it brings pythnet-sdk and its
// dependencies on chain; this file is also shared with code that has no
// Anchor at all.

/// `PriceUpdateV2::LEN`: the size the Receiver allocates.
pub const PRICE_UPDATE_V2_LEN: usize = 134;
/// Bytes a `Full` update serializes to; the shortest account accepted.
pub const PRICE_UPDATE_V2_FULL_LEN: usize = 133;
/// sha256("account:PriceUpdateV2")[..8]
pub const PRICE_UPDATE_V2_DISCRIMINATOR: [u8; 8] = [34, 241, 35, 99, 157, 126, 244, 205];
/// `VerificationLevel` Borsh tags.
pub const VERIFICATION_PARTIAL: u8 = 0;
pub const VERIFICATION_FULL: u8 = 1;

/// Byte offsets of a `Full` update (with the discriminator).
pub mod offsets {
    pub const DISCRIMINATOR: usize = 0;
    pub const WRITE_AUTHORITY: usize = 8;
    pub const VERIFICATION_LEVEL: usize = 40;
    pub const FEED_ID: usize = 41;
    pub const PRICE: usize = 73;
    pub const CONF: usize = 81;
    pub const EXPONENT: usize = 89;
    pub const PUBLISH_TIME: usize = 93;
    pub const PREV_PUBLISH_TIME: usize = 101;
    pub const EMA_PRICE: usize = 109;
    pub const EMA_CONF: usize = 117;
    pub const POSTED_SLOT: usize = 125;
    /// A `Partial` update stores `num_signatures` here and shifts every
    /// later field by one byte.
    pub const PARTIAL_NUM_SIGNATURES: usize = 41;
    pub const PARTIAL_SHIFT: usize = 1;
}

/// A `Full` update's fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PriceUpdateV2View {
    pub write_authority: [u8; 32],
    pub feed_id: [u8; 32],
    pub price: i64,
    pub conf: u64,
    pub exponent: i32,
    pub publish_time: i64,
    pub prev_publish_time: i64,
    pub ema_price: i64,
    pub ema_conf: u64,
    pub posted_slot: u64,
}

/// Why an account is not a usable `PriceUpdateV2`, in the order checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseRejection {
    /// Fewer than `PRICE_UPDATE_V2_FULL_LEN` bytes.
    TooShort,
    WrongDiscriminator,
    /// `VerificationLevel::Partial`: fewer guardian signatures than a full quorum.
    NotFullyVerified,
    /// A verification tag that is neither Partial nor Full.
    BadVerificationLevel,
}

fn rd8(d: &[u8], at: usize) -> [u8; 8] {
    let mut b = [0u8; 8];
    b.copy_from_slice(&d[at..at + 8]);
    b
}

fn rd_i64(d: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(rd8(d, at))
}

fn rd_u64(d: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(rd8(d, at))
}

fn rd_i32(d: &[u8], at: usize) -> i32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&d[at..at + 4]);
    i32::from_le_bytes(b)
}

fn rd32(d: &[u8], at: usize) -> [u8; 32] {
    let mut b = [0u8; 32];
    b.copy_from_slice(&d[at..at + 32]);
    b
}

/// Parse a `Full` `PriceUpdateV2`. Checks, in order: length, discriminator,
/// verification level. Nothing else (owner, feed id, age) is checked here.
pub fn parse_price_update_v2(data: &[u8]) -> Result<PriceUpdateV2View, ParseRejection> {
    use offsets as o;
    if data.len() < PRICE_UPDATE_V2_FULL_LEN {
        return Err(ParseRejection::TooShort);
    }
    if data[o::DISCRIMINATOR..o::DISCRIMINATOR + 8] != PRICE_UPDATE_V2_DISCRIMINATOR {
        return Err(ParseRejection::WrongDiscriminator);
    }
    match data[o::VERIFICATION_LEVEL] {
        VERIFICATION_FULL => {}
        VERIFICATION_PARTIAL => return Err(ParseRejection::NotFullyVerified),
        _ => return Err(ParseRejection::BadVerificationLevel),
    }
    Ok(PriceUpdateV2View {
        write_authority: rd32(data, o::WRITE_AUTHORITY),
        feed_id: rd32(data, o::FEED_ID),
        price: rd_i64(data, o::PRICE),
        conf: rd_u64(data, o::CONF),
        exponent: rd_i32(data, o::EXPONENT),
        publish_time: rd_i64(data, o::PUBLISH_TIME),
        prev_publish_time: rd_i64(data, o::PREV_PUBLISH_TIME),
        ema_price: rd_i64(data, o::EMA_PRICE),
        ema_conf: rd_u64(data, o::EMA_CONF),
        posted_slot: rd_u64(data, o::POSTED_SLOT),
    })
}

/// How far a publish time may be ahead of the cluster clock, whatever the
/// age limit (docs/lp-pool.md D52). `publish_time` is Pythnet/publisher wall
/// time and `Clock::unix_timestamp` is the cluster's stake-weighted estimate,
/// which can run seconds behind it, so a just-pushed price can be "in the
/// future"; with a venue's 1–15 s age limit a two-sided check would refuse
/// the freshest price there is. Equal to `MAX_PRICE_AGE_SECS`, so reads at
/// that limit are what they were (±60 s).
pub const MAX_FUTURE_PUBLISH_SECS: u64 = 60;

/// Whether a price published at `publish_time` may be used at `now`: at
/// most `max_age_secs` old (`now − publish_time ≤ max_age_secs`) and at most
/// `MAX_FUTURE_PUBLISH_SECS` ahead of the clock (`publish_time − now`). The
/// SDK's `get_price_no_older_than` checks only the age; the future bound is
/// a sanity limit on a clock lag, separate from the age limit.
pub fn is_fresh(publish_time: i64, now: i64, max_age_secs: u64) -> bool {
    let ahead = publish_time as i128 - now as i128;
    if ahead >= 0 {
        ahead as u128 <= MAX_FUTURE_PUBLISH_SECS as u128
    } else {
        (-ahead) as u128 <= max_age_secs as u128
    }
}

/// Write `v` as a `Full` update into `buf[..PRICE_UPDATE_V2_FULL_LEN]`
/// (discriminator included); later bytes are left as they are.
pub fn write_price_update_v2(buf: &mut [u8], v: &PriceUpdateV2View) {
    write_fields(buf, v, VERIFICATION_FULL, 0);
}

/// Write `v` as a `Partial { num_signatures }` update (134 bytes), as the
/// Receiver stores a partially verified one. Tests and the mock only.
pub fn write_price_update_v2_partial(buf: &mut [u8], v: &PriceUpdateV2View, num_signatures: u8) {
    write_fields(buf, v, VERIFICATION_PARTIAL, num_signatures);
}

fn write_fields(buf: &mut [u8], v: &PriceUpdateV2View, level: u8, num_signatures: u8) {
    use offsets as o;
    buf[o::DISCRIMINATOR..o::DISCRIMINATOR + 8].copy_from_slice(&PRICE_UPDATE_V2_DISCRIMINATOR);
    buf[o::WRITE_AUTHORITY..o::WRITE_AUTHORITY + 32].copy_from_slice(&v.write_authority);
    buf[o::VERIFICATION_LEVEL] = level;
    let s = if level == VERIFICATION_PARTIAL {
        buf[o::PARTIAL_NUM_SIGNATURES] = num_signatures;
        o::PARTIAL_SHIFT
    } else {
        0
    };
    buf[s + o::FEED_ID..s + o::FEED_ID + 32].copy_from_slice(&v.feed_id);
    buf[s + o::PRICE..s + o::PRICE + 8].copy_from_slice(&v.price.to_le_bytes());
    buf[s + o::CONF..s + o::CONF + 8].copy_from_slice(&v.conf.to_le_bytes());
    buf[s + o::EXPONENT..s + o::EXPONENT + 4].copy_from_slice(&v.exponent.to_le_bytes());
    buf[s + o::PUBLISH_TIME..s + o::PUBLISH_TIME + 8].copy_from_slice(&v.publish_time.to_le_bytes());
    buf[s + o::PREV_PUBLISH_TIME..s + o::PREV_PUBLISH_TIME + 8].copy_from_slice(&v.prev_publish_time.to_le_bytes());
    buf[s + o::EMA_PRICE..s + o::EMA_PRICE + 8].copy_from_slice(&v.ema_price.to_le_bytes());
    buf[s + o::EMA_CONF..s + o::EMA_CONF + 8].copy_from_slice(&v.ema_conf.to_le_bytes());
    buf[s + o::POSTED_SLOT..s + o::POSTED_SLOT + 8].copy_from_slice(&v.posted_slot.to_le_bytes());
}

impl PriceUpdateV2View {
    /// A Full update of `price * 10^exponent` ± `conf`, published (and
    /// previously published) at `publish_time`, EMA equal to the price.
    /// With `prev_publish_time == publish_time` it never qualifies for an
    /// order (`order_window`); `with_times` gives it a window.
    pub fn new(feed_id: [u8; 32], price: i64, conf: u64, exponent: i32, publish_time: i64) -> Self {
        PriceUpdateV2View {
            write_authority: [0; 32],
            feed_id,
            price,
            conf,
            exponent,
            publish_time,
            prev_publish_time: publish_time,
            ema_price: price,
            ema_conf: conf,
            posted_slot: 0,
        }
    }

    /// The same update with `prev_publish_time` and `publish_time` set, as
    /// Pyth links consecutive updates: `with_times(t - 1, t)` is the first
    /// update at or after `t` on a 1 Hz feed, so it qualifies for an order
    /// with target time `t`.
    pub fn with_times(self, prev_publish_time: i64, publish_time: i64) -> Self {
        PriceUpdateV2View { prev_publish_time, publish_time, ..self }
    }

    /// The account's `PRICE_UPDATE_V2_LEN` bytes as a `Full` update.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut d = vec![0u8; PRICE_UPDATE_V2_LEN];
        write_price_update_v2(&mut d, self);
        d
    }

    /// The account's `PRICE_UPDATE_V2_LEN` bytes as a `Partial` update.
    pub fn to_partial_bytes(&self, num_signatures: u8) -> Vec<u8> {
        let mut d = vec![0u8; PRICE_UPDATE_V2_LEN];
        write_price_update_v2_partial(&mut d, self, num_signatures);
        d
    }
}

/// Restamp an update's `publish_time` and `prev_publish_time` in place (Full
/// or Partial layout, by its tag), as the test harnesses do when they warp
/// the clock. Other bytes are left as they are.
pub fn set_publish_times(d: &mut [u8], unix_timestamp: i64) {
    set_publish_window(d, unix_timestamp, unix_timestamp);
}

/// Restamp an update's `prev_publish_time` and `publish_time` in place to
/// two values (Full or Partial layout, by its tag), so a test account can
/// qualify for an order's target time: `(t* - 1, t*)` does. Other bytes are
/// left as they are.
pub fn set_publish_window(d: &mut [u8], prev_publish_time: i64, publish_time: i64) {
    use offsets as o;
    let s = if d[o::VERIFICATION_LEVEL] == VERIFICATION_PARTIAL { o::PARTIAL_SHIFT } else { 0 };
    d[s + o::PUBLISH_TIME..s + o::PUBLISH_TIME + 8].copy_from_slice(&publish_time.to_le_bytes());
    d[s + o::PREV_PUBLISH_TIME..s + o::PREV_PUBLISH_TIME + 8].copy_from_slice(&prev_publish_time.to_le_bytes());
}

// The delayed-order price rule (docs/lp-pool.md D57). An order committed at
// cluster time t_c, when the market's pinned feed held publish time p_c,
// gets a target time t* and fills at the one update whose
// (prev_publish_time, publish_time] holds t*, published at most the
// order's publish window after it. Pure, so the program, the keeper and the
// tests apply the same rule to the second; backend/pusher/src/timing.ts
// mirrors it (inOrderWindow, clockBehindFeed, targetTime, execDeadline) with
// the same arguments in the same order and the same checks in the same
// order.

/// Seconds after the publish window during which an order can still be
/// executed: `exec_deadline = t* + window + EXEC_GRACE_SECS`. A copy of
/// perps-core's `state::EXEC_GRACE_SECS`, since this file has no program
/// types; a perps-core test pins the two equal.
pub const EXEC_GRACE_SECS: i64 = 15;

/// Why an update does not qualify for an order's target time, in the order
/// `order_window` checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRejection {
    /// `publish_time < t*`: published before the target.
    BeforeTarget,
    /// `prev_publish_time >= t*`: a later update; the one before it was
    /// already at or after t*.
    NotFirst,
    /// `publish_time > t* + window`: the first update at or after t* came
    /// too late.
    PastWindow,
}

/// Whether an update with `prev_publish_time` and `publish_time` is the one
/// an order with target time `target_time` fills at:
///
///   prev_publish_time < t* <= publish_time <= t* + window_secs
///
/// Checked in i128, so no input overflows, in `WindowRejection`'s order
/// (timing.ts's `inOrderWindow` uses the same). An update with
/// `prev_publish_time >= publish_time` never qualifies, with no check of
/// its own: a malformed `prev_publish_time > publish_time` (Pyth does not
/// write one) is BeforeTarget when `publish_time < t*` and NotFirst
/// otherwise, since then `prev_publish_time > publish_time >= t*`. The
/// equal pair `new()` writes is refused the same way.
pub fn order_window(prev_publish_time: i64, publish_time: i64, target_time: i64, window_secs: i64) -> Result<(), WindowRejection> {
    let (prev, publish, t) = (prev_publish_time as i128, publish_time as i128, target_time as i128);
    if publish < t {
        return Err(WindowRejection::BeforeTarget);
    }
    if prev >= t {
        return Err(WindowRejection::NotFirst);
    }
    if publish > t + window_secs as i128 {
        return Err(WindowRejection::PastWindow);
    }
    Ok(())
}

/// Why commit cannot give an order a target time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetRejection {
    /// `p_c - (t_c + lead) > min_delay` (`clock_behind_feed`): perps-core's
    /// ClockBehindFeed.
    ClockBehindFeed,
    /// t* does not fit an i64.
    Overflow,
}

/// commit's ClockBehindFeed test: the pinned feed's publish time `p_c` is
/// ahead of the lead-corrected clock `t_c + lead_secs` by more than
/// `min_delay_secs`, so the clock visibly lags. The lead moves the line as
/// it moves t*'s clock term. In i128, so no input overflows.
pub fn clock_behind_feed(t_c: i64, p_c: i64, min_delay_secs: i64, lead_secs: i64) -> bool {
    p_c as i128 - (t_c as i128 + lead_secs as i128) > min_delay_secs as i128
}

/// `t* = max(t_c + lead_secs, p_c) + min_delay_secs`, in i128; `None` when
/// it does not fit an i64. Taking the later of the clock and the pinned
/// publish time means a lagging clock cannot pull t* into the past.
/// `lead_secs` estimates how far the clock lags; 0 for now (D57 (3)). No
/// ClockBehindFeed refusal: `target_time` adds it.
pub fn anchored_target_time(t_c: i64, p_c: i64, min_delay_secs: i64, lead_secs: i64) -> Option<i64> {
    let t = (t_c as i128 + lead_secs as i128).max(p_c as i128) + min_delay_secs as i128;
    i64::try_from(t).ok()
}

/// An order's target time as commit sets it: ClockBehindFeed when
/// `clock_behind_feed`, then `anchored_target_time` (Overflow if it does not
/// fit an i64). The same order as timing.ts's `targetTime`.
pub fn target_time(t_c: i64, p_c: i64, min_delay_secs: i64, lead_secs: i64) -> Result<i64, TargetRejection> {
    if clock_behind_feed(t_c, p_c, min_delay_secs, lead_secs) {
        return Err(TargetRejection::ClockBehindFeed);
    }
    anchored_target_time(t_c, p_c, min_delay_secs, lead_secs).ok_or(TargetRejection::Overflow)
}

/// `exec_deadline = t* + window_secs + EXEC_GRACE_SECS`: an order is
/// executable while the clock is before it and cancellable at or after it.
/// `None` when it does not fit an i64.
pub fn exec_deadline(target_time: i64, window_secs: i64) -> Option<i64> {
    i64::try_from(target_time as i128 + window_secs as i128 + EXEC_GRACE_SECS as i128).ok()
}

#[cfg(test)]
mod pyth_receiver_tests {
    use super::*;

    // A Full update built byte by byte from the documented offsets,
    // independent of the writer.
    fn fixture() -> Vec<u8> {
        let mut d = vec![0u8; 134];
        d[0..8].copy_from_slice(&[0x22, 0xf1, 0x23, 0x63, 0x9d, 0x7e, 0xf4, 0xcd]);
        d[8..40].copy_from_slice(&[0xaa; 32]);
        d[40] = 1;
        for (i, b) in d[41..73].iter_mut().enumerate() {
            *b = i as u8 + 1;
        }
        d[73..81].copy_from_slice(&7_512_345_678i64.to_le_bytes());
        d[81..89].copy_from_slice(&1_234u64.to_le_bytes());
        d[89..93].copy_from_slice(&(-8i32).to_le_bytes());
        d[93..101].copy_from_slice(&1_000i64.to_le_bytes());
        d[101..109].copy_from_slice(&999i64.to_le_bytes());
        d[109..117].copy_from_slice(&(-5i64).to_le_bytes());
        d[117..125].copy_from_slice(&77u64.to_le_bytes());
        d[125..133].copy_from_slice(&u64::MAX.to_le_bytes());
        d[133] = 0xee; // unused; the reader must not care
        d
    }

    fn feed_id() -> [u8; 32] {
        let mut f = [0u8; 32];
        for (i, b) in f.iter_mut().enumerate() {
            *b = i as u8 + 1;
        }
        f
    }

    fn expected() -> PriceUpdateV2View {
        PriceUpdateV2View {
            write_authority: [0xaa; 32],
            feed_id: feed_id(),
            price: 7_512_345_678,
            conf: 1_234,
            exponent: -8,
            publish_time: 1_000,
            prev_publish_time: 999,
            ema_price: -5,
            ema_conf: 77,
            posted_slot: u64::MAX,
        }
    }

    #[test]
    fn reads_every_field_at_its_offset() {
        assert_eq!(parse_price_update_v2(&fixture()), Ok(expected()));
        // 133 bytes (the Borsh length) is enough; longer is fine
        assert_eq!(parse_price_update_v2(&fixture()[..133]), Ok(expected()));
        let mut long = fixture();
        long.extend_from_slice(&[9; 50]);
        assert_eq!(parse_price_update_v2(&long), Ok(expected()));
    }

    #[test]
    fn discriminator_is_anchors_for_the_account_name() {
        // sha256("account:PriceUpdateV2") starts 22f123639d7ef4cd
        assert_eq!(PRICE_UPDATE_V2_DISCRIMINATOR, [0x22, 0xf1, 0x23, 0x63, 0x9d, 0x7e, 0xf4, 0xcd]);
    }

    #[test]
    fn rejects_short_buffers_first() {
        let d = fixture();
        assert_eq!(parse_price_update_v2(&d[..132]), Err(ParseRejection::TooShort));
        assert_eq!(parse_price_update_v2(&[]), Err(ParseRejection::TooShort));
        // Too short wins over a bad discriminator
        let mut bad = d[..100].to_vec();
        bad[0] ^= 1;
        assert_eq!(parse_price_update_v2(&bad), Err(ParseRejection::TooShort));
    }

    #[test]
    fn rejects_a_wrong_discriminator() {
        for i in 0..8 {
            let mut d = fixture();
            d[i] ^= 0x80;
            assert_eq!(parse_price_update_v2(&d), Err(ParseRejection::WrongDiscriminator), "byte {}", i);
        }
        // A legacy v2 price account (magic 0xa1b2c3d4) is not an update
        let mut legacy = vec![0u8; 3_312];
        legacy[0..4].copy_from_slice(&0xa1b2_c3d4u32.to_le_bytes());
        assert_eq!(parse_price_update_v2(&legacy), Err(ParseRejection::WrongDiscriminator));
        // Nor is an all-zero (uninitialized) account
        assert_eq!(parse_price_update_v2(&[0u8; 134]), Err(ParseRejection::WrongDiscriminator));
    }

    #[test]
    fn rejects_partial_and_unknown_verification() {
        let mut d = fixture();
        d[40] = 0;
        assert_eq!(parse_price_update_v2(&d), Err(ParseRejection::NotFullyVerified));
        for tag in [2u8, 3, 0x80, 0xff] {
            d[40] = tag;
            assert_eq!(parse_price_update_v2(&d), Err(ParseRejection::BadVerificationLevel), "tag {}", tag);
        }
        // A Partial account written by the writer is refused too
        let p = expected().to_partial_bytes(5);
        assert_eq!(p.len(), 134);
        assert_eq!(parse_price_update_v2(&p), Err(ParseRejection::NotFullyVerified));
    }

    #[test]
    fn partial_layout_shifts_fields_by_one() {
        let p = expected().to_partial_bytes(13);
        assert_eq!((p[40], p[41]), (0, 13));
        assert_eq!(&p[42..74], &feed_id());
        assert_eq!(&p[74..82], &7_512_345_678i64.to_le_bytes());
        assert_eq!(&p[94..102], &1_000i64.to_le_bytes());
        assert_eq!(&p[126..134], &u64::MAX.to_le_bytes());
    }

    #[test]
    fn writer_matches_the_fixture() {
        let w = expected().to_bytes();
        let f = fixture();
        assert_eq!(w.len(), PRICE_UPDATE_V2_LEN);
        assert_eq!(&w[..133], &f[..133]);
        assert_eq!(w[133], 0);
        assert_eq!(parse_price_update_v2(&w), Ok(expected()));
    }

    #[test]
    fn restamping_moves_both_publish_times() {
        let mut d = expected().to_bytes();
        set_publish_times(&mut d, 5_000);
        let v = parse_price_update_v2(&d).unwrap();
        assert_eq!((v.publish_time, v.prev_publish_time), (5_000, 5_000));
        assert_eq!(PriceUpdateV2View { publish_time: 1_000, prev_publish_time: 999, ..v }, expected());
        // Partial: the shifted fields
        let mut p = expected().to_partial_bytes(1);
        set_publish_times(&mut p, 6_000);
        assert_eq!(&p[94..102], &6_000i64.to_le_bytes());
        assert_eq!(&p[102..110], &6_000i64.to_le_bytes());
        assert_eq!(&p[74..82], &7_512_345_678i64.to_le_bytes());
    }

    #[test]
    fn freshness_is_two_sided_and_inclusive() {
        for (now, fresh) in [(10_060, true), (10_061, false), (9_940, true), (9_939, false), (10_000, true)] {
            assert_eq!(is_fresh(10_000, now, 60), fresh, "now {}", now);
        }
        assert!(is_fresh(10_000, 10_000, 0));
        assert!(!is_fresh(10_000, 10_001, 0));
        // Ahead of the clock: the fixed future bound, whatever the age limit (D52)
        for max_age in [0u64, 1, 15, 60, 3_600] {
            assert!(is_fresh(10_001, 10_000, max_age), "max_age {}", max_age);
            assert!(is_fresh(10_060, 10_000, max_age), "max_age {}", max_age);
            assert!(!is_fresh(10_061, 10_000, max_age), "max_age {}", max_age);
        }
        assert_eq!(MAX_FUTURE_PUBLISH_SECS, 60);
        // Extreme clocks are stale, not an overflow
        assert!(!is_fresh(i64::MIN, i64::MAX, u64::MAX - 1));
        assert!(is_fresh(i64::MIN, i64::MAX, u64::MAX));
        assert!(!is_fresh(i64::MAX, i64::MIN, 60));
    }

    #[test]
    fn new_sets_prev_and_ema_from_the_price() {
        let v = PriceUpdateV2View::new([7; 32], 5, 6, -3, 77);
        assert_eq!((v.prev_publish_time, v.ema_price, v.ema_conf, v.posted_slot), (77, 5, 6, 0));
        assert_eq!(parse_price_update_v2(&v.to_bytes()), Ok(v));
    }

    #[test]
    fn with_times_and_set_publish_window_set_both_times() {
        let v = PriceUpdateV2View::new([7; 32], 5, 6, -3, 77).with_times(99, 100);
        assert_eq!((v.prev_publish_time, v.publish_time), (99, 100));
        assert_eq!(PriceUpdateV2View { prev_publish_time: 77, publish_time: 77, ..v }, PriceUpdateV2View::new([7; 32], 5, 6, -3, 77));
        // Full: in place, other bytes untouched
        let mut d = expected().to_bytes();
        set_publish_window(&mut d, 4_999, 5_000);
        assert_eq!(parse_price_update_v2(&d), Ok(expected().with_times(4_999, 5_000)));
        // Partial: the shifted offsets
        let mut p = expected().to_partial_bytes(1);
        set_publish_window(&mut p, 5_999, 6_000);
        assert_eq!(&p[94..102], &6_000i64.to_le_bytes());
        assert_eq!(&p[102..110], &5_999i64.to_le_bytes());
        assert_eq!(&p[74..82], &7_512_345_678i64.to_le_bytes());
        // set_publish_times is the equal pair
        let (mut a, mut b) = (expected().to_bytes(), expected().to_bytes());
        set_publish_times(&mut a, 7_000);
        set_publish_window(&mut b, 7_000, 7_000);
        assert_eq!(a, b);
    }

    use WindowRejection::*;

    #[test]
    fn order_window_boundaries() {
        let w = |prev, publish| order_window(prev, publish, 1_000, 30);
        // The first update at or after t* = 1_000, up to t* + 30
        assert_eq!(w(999, 1_000), Ok(()));
        assert_eq!(w(998, 1_001), Ok(()));
        assert_eq!(w(999, 1_030), Ok(()));
        assert_eq!(w(i64::MIN, 1_000), Ok(()));
        // A later update (an earlier one already covered t*), an earlier one, a late one
        assert_eq!(w(1_000, 1_001), Err(NotFirst));
        assert_eq!(w(1_000, 1_000), Err(NotFirst));
        assert_eq!(w(998, 999), Err(BeforeTarget));
        assert_eq!(w(999, 1_031), Err(PastWindow));
        // Order: BeforeTarget, then NotFirst, then PastWindow
        assert_eq!(w(1_005, 999), Err(BeforeTarget));
        assert_eq!(w(1_000, 1_031), Err(NotFirst));
        // prev > publish never qualifies: BeforeTarget below t*, NotFirst from it on
        assert_eq!(w(1_001, 1_000), Err(NotFirst));
        assert_eq!(w(1_020, 1_010), Err(NotFirst));
        assert_eq!(w(999, 998), Err(BeforeTarget));
        // prev == publish (`new()`) never qualifies either
        for t in [999, 1_000, 1_001, 1_030] {
            assert!(w(t, t).is_err(), "{}", t);
        }
        // A zero window takes only publish == t*; a negative one nothing
        assert_eq!(order_window(999, 1_000, 1_000, 0), Ok(()));
        assert_eq!(order_window(999, 1_001, 1_000, 0), Err(PastWindow));
        assert_eq!(order_window(999, 1_000, 1_000, -1), Err(PastWindow));
    }

    #[test]
    fn order_window_extremes_do_not_overflow() {
        let (min, max) = (i64::MIN, i64::MAX);
        assert_eq!(order_window(max - 1, max, max, max), Ok(()));
        assert_eq!(order_window(min, max, max, 0), Ok(()));
        assert_eq!(order_window(min, 0, min + 1, max), Ok(()));
        assert_eq!(order_window(min, max, min + 1, max), Err(PastWindow));
        assert_eq!(order_window(min, max, min + 1, 0), Err(PastWindow));
        assert_eq!(order_window(min, min, min, max), Err(NotFirst));
        assert_eq!(order_window(max, min, max, max), Err(BeforeTarget));
        assert_eq!(order_window(min, max, min, min), Err(NotFirst));
        assert_eq!(order_window(min, 0, 0, min), Err(PastWindow));
        assert_eq!(order_window(-1, 0, 0, max), Ok(()));
    }

    /// On a chain of linked updates (each prev is the one before's publish
    /// time), every t* up to the last publish time has exactly one
    /// qualifying update, whatever the spacing, and it is the first at or
    /// after t*.
    #[test]
    fn exactly_one_linked_update_qualifies_for_each_target() {
        let publish = [100i64, 101, 102, 105, 106, 140, 141, 141 + 31];
        let prev: Vec<i64> = core::iter::once(90).chain(publish.iter().copied()).collect();
        for t in 91..=publish[publish.len() - 1] {
            let ok: Vec<usize> = (0..publish.len()).filter(|&i| order_window(prev[i], publish[i], t, 30).is_ok()).collect();
            let first = (0..publish.len()).find(|&i| publish[i] >= t).unwrap();
            // The first update at or after t* qualifies unless it is past the window
            if publish[first] - t <= 30 {
                assert_eq!(ok, vec![first], "t* {}", t);
            } else {
                assert!(ok.is_empty(), "t* {}", t);
            }
        }
    }

    use TargetRejection::*;

    #[test]
    fn target_time_anchors_on_the_later_of_clock_and_feed() {
        let d = 3;
        // Clock ahead of the feed: t_c + d
        assert_eq!(target_time(1_000, 990, d, 0), Ok(1_003));
        // Feed ahead by at most d: p_c + d
        assert_eq!(target_time(1_000, 1_002, d, 0), Ok(1_005));
        assert_eq!(target_time(1_000, 1_003, d, 0), Ok(1_006));
        // Equal
        assert_eq!(target_time(1_000, 1_000, d, 0), Ok(1_003));
        // Feed ahead by d + 1: the clock visibly lags
        assert_eq!(target_time(1_000, 1_004, d, 0), Err(ClockBehindFeed));
        // A very stale feed: the clock sets it
        assert_eq!(target_time(1_000, 0, d, 0), Ok(1_003));
        assert_eq!(target_time(1_000, i64::MIN, d, 0), Ok(1_003));
        // A lead moves the clock term and the refusal line with it
        assert_eq!(target_time(1_000, 1_002, d, 4), Ok(1_007));
        assert_eq!(target_time(1_000, 1_007, d, 4), Ok(1_010));
        assert_eq!(target_time(1_000, 1_008, d, 4), Err(ClockBehindFeed));
        // Overflow, after the refusal
        assert_eq!(target_time(i64::MAX - 2, 0, d, 0), Err(Overflow));
        assert_eq!(target_time(i64::MAX - 1, i64::MAX, d, 0), Err(Overflow));
        assert_eq!(target_time(i64::MAX, 0, d, 1), Err(Overflow));
        assert_eq!(target_time(0, i64::MAX, d, 0), Err(ClockBehindFeed));
        assert_eq!(target_time(i64::MIN, i64::MAX, i64::MAX, 0), Err(ClockBehindFeed));
        assert_eq!(target_time(i64::MAX - 3, i64::MAX - 3, d, 0), Ok(i64::MAX));
        // The pieces
        assert!(!clock_behind_feed(1_000, 1_003, d, 0) && clock_behind_feed(1_000, 1_004, d, 0));
        assert!(clock_behind_feed(i64::MIN, i64::MAX, d, 0));
        assert!(!clock_behind_feed(i64::MAX, i64::MIN, d, i64::MAX));
        assert_eq!(anchored_target_time(1_000, 1_004, d, 0), Some(1_007));
        assert_eq!(anchored_target_time(i64::MIN, i64::MIN, 0, -1), Some(i64::MIN));
        assert_eq!(anchored_target_time(i64::MIN, i64::MIN, -1, 0), None);
    }

    /// Whenever commit accepts, t* is at least min_delay past both the
    /// lead-corrected clock and the pinned publish time, and at most
    /// 2·min_delay past the lead-corrected clock (state::MAX_ORDER_LIFETIME_SECS).
    #[test]
    fn accepted_targets_are_bounded() {
        for d in [1i64, 3, 30] {
            for lead in [0i64, 2] {
                for p_c in 900..1_100 {
                    let t_c = 1_000;
                    match target_time(t_c, p_c, d, lead) {
                        Ok(t) => {
                            assert!(t >= t_c + lead + d && t >= p_c + d, "{} {} {}", d, lead, p_c);
                            assert!(t <= t_c + lead + 2 * d, "{} {} {}", d, lead, p_c);
                            // The pinned update itself never qualifies
                            assert!(order_window(p_c - 1, p_c, t, 40).is_err());
                        }
                        Err(r) => assert_eq!((r, p_c - (t_c + lead) > d), (ClockBehindFeed, true)),
                    }
                }
            }
        }
    }

    #[test]
    fn exec_deadline_adds_the_window_and_grace() {
        assert_eq!(EXEC_GRACE_SECS, 15);
        assert_eq!(exec_deadline(1_000, 30), Some(1_045));
        assert_eq!(exec_deadline(1_000, 0), Some(1_015));
        assert_eq!(exec_deadline(i64::MAX - 45, 30), Some(i64::MAX));
        assert_eq!(exec_deadline(i64::MAX - 44, 30), None);
        assert_eq!(exec_deadline(i64::MAX, i64::MAX), None);
        assert_eq!(exec_deadline(i64::MIN, -16), None);
        // The latest qualifying publish time is before the deadline
        for t in [0i64, 1_000, 1_794_607_200] {
            for w in [5i64, 30, 40] {
                let deadline = exec_deadline(t, w).unwrap();
                assert_eq!(order_window(t - 1, t + w, t, w), Ok(()));
                assert_eq!(deadline - (t + w), EXEC_GRACE_SECS);
            }
        }
    }
}
