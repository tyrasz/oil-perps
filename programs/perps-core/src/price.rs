// Pyth price conversion and validation, free of Anchor and program types so
// the keeper (backend/keeper) and prop-amm compile this same file via
// `#[path]` / `include!`. Keep it dependency-free.

/// Number of decimals used for all prices inside the program.
pub const PRICE_DECIMALS: i32 = 6;

/// Convert a Pyth price (`price * 10^expo`) into the program's 6-decimal
/// fixed-point format, i.e. `price * 10^(6 + expo)`.
///
/// Returns `None` if the price is not positive, the result overflows `u64`,
/// or the result rounds down to zero (an unusable price).
pub fn normalize_pyth_price(price: i64, expo: i32) -> Option<u64> {
    if price <= 0 {
        return None;
    }
    let price = price as u128;
    let shift = PRICE_DECIMALS.checked_add(expo)?;

    let normalized = if shift >= 0 {
        price.checked_mul(10u128.checked_pow(shift as u32)?)?
    } else {
        // 10^39 overflows u128; any shift that large rounds the price to zero.
        let divisor = 10u128.checked_pow(shift.unsigned_abs()).unwrap_or(u128::MAX);
        price / divisor
    };

    if normalized == 0 {
        return None;
    }
    u64::try_from(normalized).ok()
}

/// Oracle prices older than this are rejected.
pub const MAX_PRICE_AGE_SECS: u64 = 60;
/// Confidence limit used when a market has none configured: 1% of the price.
pub const DEFAULT_MAX_CONFIDENCE_BPS: u32 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceRejection {
    /// Zero, negative, or not representable in 6 decimals.
    Invalid,
    /// Pyth's confidence interval is too wide relative to the price.
    ConfidenceTooWide,
    /// Below the market's configured minimum price.
    BelowFloor,
}

/// Check a Pyth price and convert it to 6 decimals.
///
/// `conf` shares the price's exponent, so the confidence ratio is `conf / price`.
/// `max_confidence_bps == 0` uses `DEFAULT_MAX_CONFIDENCE_BPS`;
/// `min_price == 0` disables the floor.
pub fn validate_price(
    price: i64,
    conf: u64,
    expo: i32,
    max_confidence_bps: u32,
    min_price: u64,
) -> core::result::Result<u64, PriceRejection> {
    let normalized = normalize_pyth_price(price, expo).ok_or(PriceRejection::Invalid)?;

    let limit = if max_confidence_bps == 0 { DEFAULT_MAX_CONFIDENCE_BPS } else { max_confidence_bps };
    if (conf as u128) * 10_000 > (price as u128) * limit as u128 {
        return Err(PriceRejection::ConfidenceTooWide);
    }
    if normalized < min_price {
        return Err(PriceRejection::BelowFloor);
    }
    Ok(normalized)
}

/// The oracle price moved against the trader by its confidence, in 6
/// decimals: `(price + conf)·10^(6+expo)` rounded up for a buy,
/// `(price − conf)·10^(6+expo)` rounded down for a sell, so neither the
/// band nor the rounding favours the trader (docs/lp-pool.md D57 (6), used
/// only where `Market.conf_adverse_fill` is set). Computed in u128.
///
/// `None`, either side, when `price − conf <= 0` (a band reaching zero says
/// nothing about the price), on overflow, or when the value is below one
/// 6-dp unit, which `normalize_pyth_price` also refuses. With `conf == 0` a
/// sell is `normalize_pyth_price`, and so is a buy whenever the price is a
/// whole number of 6-dp units; otherwise the buy is one unit above it.
pub fn adverse_price(price: i64, conf: u64, expo: i32, buy: bool) -> Option<u64> {
    if price <= 0 || conf >= price as u64 {
        return None;
    }
    let (p, c) = (price as u128, conf as u128);
    let band = if buy { p + c } else { p - c };
    let shift = PRICE_DECIMALS.checked_add(expo)?;
    let scaled = if shift >= 0 {
        band.checked_mul(10u128.checked_pow(shift as u32)?)?
    } else {
        // A divisor past u128 (shift <= -39) leaves less than one unit
        let divisor = 10u128.checked_pow(shift.unsigned_abs())?;
        let floor = band / divisor;
        if floor == 0 {
            return None;
        }
        if buy && band % divisor != 0 {
            floor + 1
        } else {
            floor
        }
    };
    if scaled == 0 {
        return None;
    }
    u64::try_from(scaled).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_tight_confidence() {
        // $75.00 +/- $0.05 (0.07%)
        assert_eq!(validate_price(7_500_000_000, 5_000_000, -8, 0, 0), Ok(75_000_000));
    }

    #[test]
    fn rejects_wide_confidence_with_default_limit() {
        // $75.00 +/- $0.75 is exactly 1%: allowed; one tick more is not
        assert_eq!(validate_price(7_500_000_000, 75_000_000, -8, 0, 0), Ok(75_000_000));
        assert_eq!(
            validate_price(7_500_000_000, 75_000_001, -8, 0, 0),
            Err(PriceRejection::ConfidenceTooWide)
        );
    }

    #[test]
    fn uses_configured_confidence_limit() {
        // 2% band allowed under a 3% limit, rejected under 1%
        assert!(validate_price(7_500_000_000, 150_000_000, -8, 300, 0).is_ok());
        assert_eq!(
            validate_price(7_500_000_000, 150_000_000, -8, 100, 0),
            Err(PriceRejection::ConfidenceTooWide)
        );
    }

    #[test]
    fn enforces_price_floor() {
        // $4.99 under a $5 floor
        assert_eq!(validate_price(499_000_000, 0, -8, 0, 5_000_000), Err(PriceRejection::BelowFloor));
        assert_eq!(validate_price(500_000_000, 0, -8, 0, 5_000_000), Ok(5_000_000));
    }

    #[test]
    fn rejects_negative_prices_like_april_2020() {
        // WTI May 2020 settled at -$37.63
        assert_eq!(validate_price(-3_763_000_000, 1_000_000, -8, 0, 0), Err(PriceRejection::Invalid));
    }

    #[test]
    fn scales_down_when_expo_below_minus_six() {
        // $75.00 with Pyth's common expo of -8
        assert_eq!(normalize_pyth_price(7_500_000_000, -8), Some(75_000_000));
    }

    #[test]
    fn scales_up_when_expo_above_minus_six() {
        // $75.00 with expo -5
        assert_eq!(normalize_pyth_price(7_500_000, -5), Some(75_000_000));
        // $75 with expo 0
        assert_eq!(normalize_pyth_price(75, 0), Some(75_000_000));
    }

    #[test]
    fn passes_through_when_expo_is_minus_six() {
        assert_eq!(normalize_pyth_price(75_000_000, -6), Some(75_000_000));
    }

    #[test]
    fn truncates_extra_precision() {
        // $75.12345678 -> $75.123456
        assert_eq!(normalize_pyth_price(7_512_345_678, -8), Some(75_123_456));
    }

    #[test]
    fn rejects_non_positive_prices() {
        assert_eq!(normalize_pyth_price(0, -8), None);
        assert_eq!(normalize_pyth_price(-1, -8), None);
    }

    #[test]
    fn rejects_prices_that_round_to_zero() {
        assert_eq!(normalize_pyth_price(99, -8), None);
        assert_eq!(normalize_pyth_price(i64::MAX, i32::MIN), None);
    }

    #[test]
    fn rejects_overflow() {
        assert_eq!(normalize_pyth_price(i64::MAX, 0), None);
        assert_eq!(normalize_pyth_price(1, i32::MAX), None);
    }

    /// With no confidence a sell is the normalized price at every exponent,
    /// and a buy too whenever the price is whole 6-dp units.
    #[test]
    fn adverse_price_without_confidence_is_the_normalized_price() {
        let cases: [(i64, i32); 9] = [
            (7_500_000_000, -8),
            (7_512_345_678, -8),
            (7_512_345, -5),
            (75, 0),
            (7, 1),
            (75_000_000, -6),
            (75_123_456_789_012, -12),
            (3_623_512, -3),
            (99, -8),
        ];
        for (price, expo) in cases {
            assert_eq!(adverse_price(price, 0, expo, false), normalize_pyth_price(price, expo), "sell {} {}", price, expo);
        }
        for (price, expo) in [(7_500_000_000i64, -8), (7_512_345, -5), (75, 0), (7, 1), (75_000_000, -6), (3_623_512, -3)] {
            assert_eq!(adverse_price(price, 0, expo, true), normalize_pyth_price(price, expo), "buy {} {}", price, expo);
        }
        // $75.12345678 truncates to $75.123456; a buy pays $75.123457
        assert_eq!(adverse_price(7_512_345_678, 0, -8, true), Some(75_123_457));
        assert_eq!(adverse_price(75_123_456_789_012, 0, -12, true), Some(75_123_457));
    }

    /// A buy rounds up and a sell down; at expo -5, 0 and +1 the value is
    /// exact, so the two directions only differ by the band.
    #[test]
    fn adverse_price_rounds_against_the_trader() {
        // expo -8: $75.12345678 ± $0.00000101 → buy ceil($75.12345779), sell floor($75.12345577)
        assert_eq!(adverse_price(7_512_345_678, 101, -8, true), Some(75_123_458));
        assert_eq!(adverse_price(7_512_345_678, 101, -8, false), Some(75_123_455));
        // A band ending exactly on a 6-dp unit is not moved further
        assert_eq!(adverse_price(7_512_345_600, 100, -8, true), Some(75_123_457));
        assert_eq!(adverse_price(7_512_345_600, 100, -8, false), Some(75_123_455));
        // A band smaller than one unit still rounds against the trader
        assert_eq!(adverse_price(7_500_000_000, 1, -8, true), Some(75_000_001));
        assert_eq!(adverse_price(7_500_000_000, 1, -8, false), Some(74_999_999));
        // expo -5: $75.12345 ± $0.00002 → exact
        assert_eq!(adverse_price(7_512_345, 2, -5, true), Some(75_123_470));
        assert_eq!(adverse_price(7_512_345, 2, -5, false), Some(75_123_430));
        // expo 0: $75 ± $1
        assert_eq!(adverse_price(75, 1, 0, true), Some(76_000_000));
        assert_eq!(adverse_price(75, 1, 0, false), Some(74_000_000));
        // expo +1: $70 ± $10
        assert_eq!(adverse_price(7, 1, 1, true), Some(80_000_000));
        assert_eq!(adverse_price(7, 1, 1, false), Some(60_000_000));
        // Real XAU/USD (pro, D53): $3,623.512 ± $0.263
        assert_eq!(adverse_price(3_623_512, 263, -3, true), Some(3_623_775_000));
        assert_eq!(adverse_price(3_623_512, 263, -3, false), Some(3_623_249_000));
        // Always on the trader's wrong side of the normalized price
        for (price, conf, expo) in [(7_512_345_678i64, 5_000_000u64, -8), (7_512_345, 3, -5), (8_272_215, 672_107, -5)] {
            let mid = normalize_pyth_price(price, expo).unwrap();
            assert!(adverse_price(price, conf, expo, true).unwrap() > mid);
            assert!(adverse_price(price, conf, expo, false).unwrap() < mid);
        }
    }

    #[test]
    fn adverse_price_refuses_a_band_reaching_zero() {
        // conf >= price: None on a sell, and on a buy too
        for conf in [7_500_000_000u64, 7_500_000_001, u64::MAX] {
            assert_eq!(adverse_price(7_500_000_000, conf, -8, false), None, "{}", conf);
            assert_eq!(adverse_price(7_500_000_000, conf, -8, true), None, "{}", conf);
        }
        assert_eq!(adverse_price(7_500_000_000, 7_499_999_999, -8, false), None); // $0.00000001 rounds to 0
        assert_eq!(adverse_price(7_500_000_000, 7_499_999_900, -8, false), Some(1));
        // Not positive
        assert_eq!(adverse_price(0, 0, -8, true), None);
        assert_eq!(adverse_price(-3_763_000_000, 0, -8, false), None);
        // Below one 6-dp unit, either side
        assert_eq!(adverse_price(99, 0, -8, true), None);
        assert_eq!(adverse_price(i64::MAX, 0, i32::MIN, true), None);
        assert_eq!(adverse_price(i64::MAX, 0, -45, true), None);
    }

    #[test]
    fn adverse_price_does_not_overflow() {
        // price + conf past i64::MAX is fine in u128: 2^64 - 3 units still fit a u64
        assert_eq!(adverse_price(i64::MAX, i64::MAX as u64 - 1, -6, true), Some(u64::MAX - 2));
        assert_eq!(adverse_price(i64::MAX, 1, -6, true), Some(1 << 63));
        assert_eq!(adverse_price(i64::MAX, 1, -8, true), Some((1u64 << 63) / 100 + 1));
        assert_eq!(adverse_price(i64::MAX, 1, -8, false), Some((i64::MAX as u64 - 1) / 100));
        // Past a u64, or an exponent past i32
        assert_eq!(adverse_price(i64::MAX, 1, 0, true), None);
        assert_eq!(adverse_price(i64::MAX, i64::MAX as u64 - 1, -5, true), None);
        assert_eq!(adverse_price(1, 0, i32::MAX, true), None);
    }
}
