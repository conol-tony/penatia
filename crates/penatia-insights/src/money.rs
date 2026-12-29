//! Exact decimal money and rate arithmetic without `f64`.

use std::fmt;
use std::ops::{Add, Neg, Sub};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Monetary amount in integer minor units (cents, 2 decimal places).
///
/// Serializes as a JSON decimal string with 2 fractional digits and optional
/// ASCII `-` sign (e.g. `"-39.90"`, `"308.00"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Money(pub i64);

impl Money {
    pub const ZERO: Self = Self(0);

    pub const fn from_cents(cents: i64) -> Self {
        Self(cents)
    }

    pub const fn cents(self) -> i64 {
        self.0
    }

    pub const fn abs(self) -> Self {
        Self(self.0.abs())
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    /// Strict parse of a decimal string with optional leading `-`, integer digits,
    /// and at most 2 fraction digits. Rejects whitespace, `+`, commas, exponents,
    /// or more than 2 fractional digits.
    pub fn parse_strict(s: &str) -> Result<Self, &'static str> {
        let dec = Decimal::parse_strict(s)?;
        if dec.scale > 2 {
            return Err("at most 2 decimal places allowed");
        }
        let factor = match 2 - dec.scale {
            0 => 1_i128,
            1 => 10_i128,
            2 => 100_i128,
            _ => unreachable!(),
        };
        let cents = dec
            .mantissa
            .checked_mul(factor)
            .ok_or("amount out of range")?;
        let cents = i64::try_from(cents).map_err(|_| "amount out of range")?;
        Ok(Self(cents))
    }

    /// Parse a decimal string that may come from SQL `numeric::text` (exact up to
    /// 2 fraction digits, or trailing zeros beyond 2 that are all zero).
    pub fn parse_sql(s: &str) -> Result<Self, &'static str> {
        let dec = Decimal::parse_strict(s.trim())?;
        let cents = dec.round_half_up_to_scale(2)?;
        let cents = i64::try_from(cents).map_err(|_| "amount out of range")?;
        Ok(Self(cents))
    }

    /// Format with exactly two fraction digits and ASCII `-` when negative.
    pub fn to_wire(self) -> String {
        let neg = self.0 < 0;
        let abs = i128::from(self.0).unsigned_abs();
        let whole = abs / 100;
        let frac = abs % 100;
        if neg {
            format!("-{whole}.{frac:02}")
        } else {
            format!("{whole}.{frac:02}")
        }
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

impl Add for Money {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl Sub for Money {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl Neg for Money {
    type Output = Self;
    fn neg(self) -> Self {
        Self(-self.0)
    }
}

impl Serialize for Money {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_wire())
    }
}

impl<'de> Deserialize<'de> for Money {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_strict(&s).map_err(serde::de::Error::custom)
    }
}

/// Exact fixed-point decimal `(mantissa, scale)` representing `mantissa * 10^(-scale)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decimal {
    pub mantissa: i128,
    pub scale: u8,
}

impl Decimal {
    pub const fn new(mantissa: i128, scale: u8) -> Self {
        Self { mantissa, scale }
    }

    pub const fn from_money(m: Money) -> Self {
        Self {
            mantissa: m.0 as i128,
            scale: 2,
        }
    }

    /// Strict decimal parser: optional `-`, one or more ASCII digits, optional
    /// `.` followed by one or more ASCII digits.
    pub fn parse_strict(s: &str) -> Result<Self, &'static str> {
        if s.is_empty() {
            return Err("empty decimal");
        }
        let (neg, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        if rest.is_empty() {
            return Err("invalid decimal");
        }
        let (int_part, frac_part) = match rest.split_once('.') {
            Some((a, b)) => {
                if a.is_empty() || b.is_empty() {
                    return Err("invalid decimal");
                }
                (a, b)
            }
            None => (rest, ""),
        };
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("invalid decimal digits");
        }
        let scale = u8::try_from(frac_part.len()).map_err(|_| "decimal scale too large")?;
        if scale > 18 {
            return Err("decimal scale too large");
        }
        let mut mag: i128 = 0;
        for b in int_part.bytes().chain(frac_part.bytes()) {
            mag = mag
                .checked_mul(10)
                .and_then(|v| v.checked_add(i128::from(b - b'0')))
                .ok_or("decimal overflow")?;
        }
        let mantissa = if neg {
            mag.checked_neg().ok_or("decimal overflow")?
        } else {
            mag
        };
        Ok(Self { mantissa, scale })
    }

    pub fn is_positive(self) -> bool {
        self.mantissa > 0
    }

    pub fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// Round half away from zero to `target_scale` and return scaled integer mantissa.
    pub fn round_half_up_to_scale(self, target_scale: u8) -> Result<i128, &'static str> {
        if self.scale <= target_scale {
            let factor = pow10(u32::from(target_scale - self.scale))?;
            self.mantissa.checked_mul(factor).ok_or("decimal overflow")
        } else {
            let divisor = pow10(u32::from(self.scale - target_scale))?;
            Ok(div_round_half_up(self.mantissa, divisor))
        }
    }

    /// Multiply two decimals and round half away from zero to `Money` (2 decimals).
    pub fn mul_to_money(self, rhs: Self) -> Result<Money, &'static str> {
        let prod = self
            .mantissa
            .checked_mul(rhs.mantissa)
            .ok_or("decimal overflow")?;
        let total_scale = self
            .scale
            .checked_add(rhs.scale)
            .ok_or("decimal scale overflow")?;
        let cents = Self {
            mantissa: prod,
            scale: total_scale,
        }
        .round_half_up_to_scale(2)?;
        let cents = i64::try_from(cents).map_err(|_| "amount out of range")?;
        Ok(Money(cents))
    }

    /// Divide `self / rhs` and round half away from zero to `Money` (2 decimals).
    pub fn div_to_money(self, rhs: Self) -> Result<Money, &'static str> {
        if rhs.mantissa == 0 {
            return Err("division by zero");
        }
        // value = (m1 * 10^s2) / (m2 * 10^s1); want value * 100
        let num_shift = u32::from(rhs.scale) + 2;
        let den_shift = u32::from(self.scale);
        let (num, den) = if num_shift >= den_shift {
            let f = pow10(num_shift - den_shift)?;
            (
                self.mantissa.checked_mul(f).ok_or("decimal overflow")?,
                rhs.mantissa,
            )
        } else {
            let f = pow10(den_shift - num_shift)?;
            (
                self.mantissa,
                rhs.mantissa.checked_mul(f).ok_or("decimal overflow")?,
            )
        };
        let cents = div_round_half_up(num, den);
        let cents = i64::try_from(cents).map_err(|_| "amount out of range")?;
        Ok(Money(cents))
    }

    /// Normalize string representation without trailing fractional zeros beyond
    /// what is significant (keeps integer form if fractional part is all zero).
    pub fn to_trimmed_string(self) -> String {
        if self.scale == 0 {
            return self.mantissa.to_string();
        }
        let neg = self.mantissa < 0;
        let abs = self.mantissa.unsigned_abs();
        let factor = 10_u128.pow(u32::from(self.scale));
        let whole = abs / factor;
        let frac = abs % factor;
        if frac == 0 {
            return if neg && whole > 0 {
                format!("-{whole}")
            } else {
                whole.to_string()
            };
        }
        let frac_str = format!("{:0width$}", frac, width = usize::from(self.scale));
        let trimmed = frac_str.trim_end_matches('0');
        if neg {
            format!("-{whole}.{trimmed}")
        } else {
            format!("{whole}.{trimmed}")
        }
    }
}

pub fn pow10(exp: u32) -> Result<i128, &'static str> {
    10_i128.checked_pow(exp).ok_or("decimal overflow")
}

/// Exact integer division `num / den` rounded half away from zero.
/// Panics if `den == 0`.
pub fn div_round_half_up(num: i128, den: i128) -> i128 {
    assert!(den != 0, "division by zero");
    let neg = (num < 0) ^ (den < 0);
    let a = num.unsigned_abs();
    let b = den.unsigned_abs();
    let q = a / b;
    let r = a % b;
    let rounded = if r.saturating_mul(2) >= b { q + 1 } else { q };
    let signed = i128::try_from(rounded).expect("rounded quotient fits in i128");
    if neg { -signed } else { signed }
}

/// Contract §2.1 `Percent` for a non-negative ratio `num / den`:
/// rounded half up, except `< 100%` never displays as `100` (shows `99`)
/// and `> 100%` never displays as `100` (shows `101`).
/// Returns `None` if `den <= 0`.
pub fn ratio_percent(num: i128, den: i128) -> Option<i64> {
    if den <= 0 {
        return None;
    }
    if num == den {
        return Some(100);
    }
    let raw = div_round_half_up(num.checked_mul(100)?, den);
    let clamped = if num < den && raw >= 100 {
        99
    } else if num > den && raw <= 100 {
        101
    } else {
        raw
    };
    i64::try_from(clamped).ok()
}

/// Percentage change `(current - previous) / previous` as an integer `Percent`.
/// Returns `None` when `previous <= 0`.
pub fn change_percent(current: i128, previous: i128) -> Option<i64> {
    if previous <= 0 {
        return None;
    }
    let diff = current - previous;
    if diff == 0 {
        return Some(0);
    }
    let raw = div_round_half_up(diff.checked_mul(100)?, previous);
    // Preserve the §2.1 non-100 rule on positive ratios around +100%
    let clamped = if diff > 0 && diff < previous && raw >= 100 {
        99
    } else if diff > previous && raw <= 100 {
        101
    } else {
        raw
    };
    i64::try_from(clamped).ok()
}

/// Signed percentage with one fractional digit (`"+47.7"`, `"-16.0"`, `"0.0"`),
/// used by Wealth `Change.percent` and `Holding.pl.percent`.
/// Returns `None` when `baseline == 0`.
pub fn signed_percent_tenths(diff: i128, baseline: i128) -> Option<String> {
    if baseline == 0 {
        return None;
    }
    // tenths of a percent = round_half_up(diff * 1000 / baseline)
    let tenths = div_round_half_up(diff.checked_mul(1000)?, baseline);
    let abs = tenths.unsigned_abs();
    let whole = abs / 10;
    let frac = abs % 10;
    if tenths > 0 {
        Some(format!("+{whole}.{frac}"))
    } else if tenths < 0 {
        Some(format!("-{whole}.{frac}"))
    } else {
        Some("0.0".to_owned())
    }
}

/// Convert `amount` in `from_ccy` to `to_ccy` using `usd_sgd` rate (SGD per 1 USD),
/// rounding half up to cents.
pub fn convert_money(
    amount: Money,
    from_ccy: &str,
    to_ccy: &str,
    usd_sgd: Option<Decimal>,
) -> Option<Money> {
    if from_ccy == to_ccy {
        return Some(amount);
    }
    let rate = usd_sgd?;
    if !rate.is_positive() {
        return None;
    }
    let src = Decimal::from_money(amount);
    match (from_ccy, to_ccy) {
        ("USD", "SGD") => src.mul_to_money(rate).ok(),
        ("SGD", "USD") => src.div_to_money(rate).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_parse_and_format() {
        assert_eq!(Money::parse_strict("308.00").unwrap().cents(), 30800);
        assert_eq!(Money::parse_strict("-39.90").unwrap().to_wire(), "-39.90");
        assert_eq!(Money::parse_strict("0").unwrap().to_wire(), "0.00");
        assert_eq!(Money::parse_strict("12.5").unwrap().to_wire(), "12.50");
        assert!(Money::parse_strict("12.345").is_err());
        assert!(Money::parse_strict("+12.00").is_err());
        assert!(Money::parse_strict("1,000.00").is_err());
        assert!(Money::parse_strict("").is_err());
    }

    #[test]
    fn ratio_percent_clamping() {
        // 99.6% is 99, never 100
        assert_eq!(ratio_percent(996, 1000), Some(99));
        // exact 100% is 100
        assert_eq!(ratio_percent(1000, 1000), Some(100));
        // 100.1% is 101, never 100
        assert_eq!(ratio_percent(1001, 1000), Some(101));
        // 0% is 0
        assert_eq!(ratio_percent(0, 1000), Some(0));
        // zero denominator is None
        assert_eq!(ratio_percent(10, 0), None);
        // §8.4 checks
        assert_eq!(ratio_percent(48829, 70000), Some(70));
        assert_eq!(ratio_percent(2830, 2500), Some(113));
    }

    #[test]
    fn wealth_eth_rounding_order() {
        // 13.3 * 1522.92 = 20254.836 -> native 20254.84 -> * 1.30025 = 26336.3557 -> 26336.36
        let qty = Decimal::parse_strict("13.3").unwrap();
        let px = Decimal::parse_strict("1522.92").unwrap();
        let native = qty.mul_to_money(px).unwrap();
        assert_eq!(native.to_wire(), "20254.84");
        let fx = Decimal::parse_strict("1.30025").unwrap();
        let sgd = convert_money(native, "USD", "SGD", Some(fx)).unwrap();
        assert_eq!(sgd.to_wire(), "26336.36");
    }

    #[test]
    fn wealth_pl_percents() {
        assert_eq!(
            signed_percent_tenths(589200, 1236000).as_deref(),
            Some("+47.7")
        );
        assert_eq!(
            signed_percent_tenths(232908, 647530).as_deref(),
            Some("+36.0")
        );
        assert_eq!(
            signed_percent_tenths(-384516, 2410000).as_deref(),
            Some("-16.0")
        );
        assert_eq!(signed_percent_tenths(0, 1000).as_deref(), Some("0.0"));
        assert_eq!(signed_percent_tenths(100, 0), None);
    }

    #[test]
    fn work_indicative_fx() {
        // 488.29 * 1.30025 = 634.8990725 -> 634.90
        let usd = Money::parse_strict("488.29").unwrap();
        let fx = Decimal::parse_strict("1.30025").unwrap();
        let sgd = convert_money(usd, "USD", "SGD", Some(fx)).unwrap();
        assert_eq!(sgd.to_wire(), "634.90");
    }
}
