//! Exact decimal arithmetic from wire text to SQL `numeric`.
//!
//! Money and rates never pass through `f64` (Contract §1 A13, §3.3).

use std::fmt;

use serde_json::value::RawValue;

/// Exact base-10 decimal value: `mantissa * 10^(-scale)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decimal {
    mantissa: i128,
    scale: u32,
}

impl Decimal {
    pub const ZERO: Self = Self {
        mantissa: 0,
        scale: 0,
    };

    /// Parse a decimal string (optional leading `+`/`-`, optional fractional part,
    /// optional scientific exponent `e`/`E`). Rejects NaN, Inf, whitespace-only, or garbage.
    pub fn parse(input: &str) -> Result<Self, String> {
        let s = input.trim();
        if s.is_empty() {
            return Err("empty decimal value".to_owned());
        }

        let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };

        let (coeff, exp) = match rest.find(['e', 'E']) {
            Some(idx) => {
                let exp_str = &rest[idx + 1..];
                let exp: i32 = exp_str
                    .parse()
                    .map_err(|_| format!("invalid exponent in decimal '{s}'"))?;
                if !(-30..=30).contains(&exp) {
                    return Err(format!("decimal exponent out of range in '{s}'"));
                }
                (&rest[..idx], exp)
            }
            None => (rest, 0),
        };

        let (int_part, frac_part) = match coeff.split_once('.') {
            Some((a, b)) => {
                if b.contains('.') {
                    return Err(format!("multiple decimal points in '{s}'"));
                }
                (a, b)
            }
            None => (coeff, ""),
        };

        if int_part.is_empty() && frac_part.is_empty() {
            return Err(format!("no digits in decimal '{s}'"));
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(format!("non-digit characters in decimal '{s}'"));
        }

        let mut digits = String::with_capacity(int_part.len() + frac_part.len());
        digits.push_str(int_part);
        digits.push_str(frac_part);

        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            return Ok(Self::ZERO);
        }

        let mut mantissa: i128 = trimmed
            .parse()
            .map_err(|_| format!("decimal overflow in '{s}'"))?;
        if neg {
            mantissa = -mantissa;
        }

        let base_scale = frac_part.len() as i32;
        let final_scale = base_scale - exp;
        if final_scale >= 0 {
            Ok(Self {
                mantissa,
                scale: final_scale as u32,
            }
            .normalized())
        } else {
            let factor = 10_i128
                .checked_pow((-final_scale) as u32)
                .ok_or_else(|| format!("decimal overflow in '{s}'"))?;
            let scaled = mantissa
                .checked_mul(factor)
                .ok_or_else(|| format!("decimal overflow in '{s}'"))?;
            Ok(Self {
                mantissa: scaled,
                scale: 0,
            })
        }
    }

    /// Parse a JSON `RawValue` that is either a JSON number (`0.1`) or a JSON string (`"0.1"`),
    /// directly from its literal text without touching `f64`.
    pub fn parse_raw_json(raw: &RawValue) -> Result<Self, String> {
        let text = raw.get().trim();
        if text.starts_with('"') {
            let s: String =
                serde_json::from_str(text).map_err(|e| format!("invalid JSON string: {e}"))?;
            Self::parse(&s)
        } else {
            Self::parse(text)
        }
    }

    /// Remove trailing fractional zeros while keeping the exact value.
    pub fn normalized(mut self) -> Self {
        if self.mantissa == 0 {
            return Self::ZERO;
        }
        while self.scale > 0 && self.mantissa % 10 == 0 {
            self.mantissa /= 10;
            self.scale -= 1;
        }
        self
    }

    pub fn is_zero(&self) -> bool {
        self.mantissa == 0
    }

    pub fn is_positive(&self) -> bool {
        self.mantissa > 0
    }

    pub fn is_negative(&self) -> bool {
        self.mantissa < 0
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Divide by 100 exactly (convert cents to dollars, once).
    pub fn div_by_100(self) -> Self {
        if self.mantissa == 0 {
            return Self::ZERO;
        }
        Self {
            mantissa: self.mantissa,
            scale: self.scale + 2,
        }
        .normalized()
    }

    /// Exact signed addition.
    pub fn checked_add(self, rhs: Self) -> Result<Self, String> {
        let target_scale = self.scale.max(rhs.scale);
        let a = self.rescale_exact(target_scale)?;
        let b = rhs.rescale_exact(target_scale)?;
        let sum = a
            .checked_add(b)
            .ok_or_else(|| "decimal addition overflow".to_owned())?;
        Ok(Self {
            mantissa: sum,
            scale: target_scale,
        }
        .normalized())
    }

    /// Round half up (away from zero on `.5` tie; symmetric for negative values) to `places` decimal places.
    pub fn round_half_up(self, places: u32) -> Result<Self, String> {
        if self.scale <= places {
            let scaled = self.rescale_exact(places)?;
            return Ok(Self {
                mantissa: scaled,
                scale: places,
            });
        }
        let drop = self.scale - places;
        let divisor = 10_i128
            .checked_pow(drop)
            .ok_or_else(|| "decimal rounding overflow".to_owned())?;
        let half = divisor / 2;
        let neg = self.mantissa < 0;
        let abs = self.mantissa.unsigned_abs();
        let udiv = divisor as u128;
        let q = abs / udiv;
        let r = abs % udiv;
        let rounded_abs = if r >= half as u128 { q + 1 } else { q };
        let rounded_i128 = i128::try_from(rounded_abs).map_err(|_| "decimal rounding overflow")?;
        let mantissa = if neg && rounded_i128 != 0 {
            -rounded_i128
        } else {
            rounded_i128
        };
        Ok(Self {
            mantissa,
            scale: places,
        })
    }

    /// Format as a fixed 2-decimal-place USD money string (rounded half up).
    pub fn to_cents_string(self) -> Result<String, String> {
        let rounded = self.round_half_up(2)?;
        Ok(rounded.format_fixed(2))
    }

    /// Format with an exact number of fractional digits (assuming `self.scale == places`).
    pub fn format_fixed(self, places: u32) -> String {
        let mantissa = if self.scale == places {
            self.mantissa
        } else if self.scale < places {
            self.mantissa * 10_i128.pow(places - self.scale)
        } else {
            self.round_half_up(places)
                .map(|d| d.mantissa)
                .unwrap_or(self.mantissa)
        };
        if places == 0 {
            return mantissa.to_string();
        }
        let sign = if mantissa < 0 { "-" } else { "" };
        let abs = mantissa.unsigned_abs();
        let divisor = 10_u128.pow(places);
        let int_part = abs / divisor;
        let frac_part = abs % divisor;
        format!(
            "{sign}{int_part}.{frac_part:0width$}",
            width = places as usize
        )
    }

    fn rescale_exact(self, target_scale: u32) -> Result<i128, String> {
        if self.scale == target_scale {
            return Ok(self.mantissa);
        }
        let diff = target_scale - self.scale;
        let factor = 10_i128
            .checked_pow(diff)
            .ok_or_else(|| "decimal scale overflow".to_owned())?;
        self.mantissa
            .checked_mul(factor)
            .ok_or_else(|| "decimal scale overflow".to_owned())
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_fixed(self.scale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_sum_avoids_float_error() {
        let a: Box<RawValue> = serde_json::from_str("0.1").unwrap();
        let b: Box<RawValue> = serde_json::from_str("0.2").unwrap();
        let sum = Decimal::parse_raw_json(&a)
            .unwrap()
            .checked_add(Decimal::parse_raw_json(&b).unwrap())
            .unwrap();
        assert_eq!(sum.to_cents_string().unwrap(), "0.30");
    }

    #[test]
    fn sub_cent_split_and_credits() {
        // Three entities at 0.004 each store 0.00 each (Contract §8.9).
        let tiny = Decimal::parse("0.004").unwrap();
        assert_eq!(tiny.to_cents_string().unwrap(), "0.00");

        // Same entity with three 0.004 charges sums to 0.012 -> 0.01.
        let summed = tiny
            .checked_add(tiny)
            .unwrap()
            .checked_add(tiny)
            .unwrap();
        assert_eq!(summed.to_cents_string().unwrap(), "0.01");

        // Negative credit is kept signed.
        let credit = Decimal::parse("-5.00").unwrap();
        assert_eq!(credit.to_cents_string().unwrap(), "-5.00");
        let combined = Decimal::parse("2.30").unwrap().checked_add(credit).unwrap();
        assert_eq!(combined.to_cents_string().unwrap(), "-2.70");
    }

    #[test]
    fn cents_conversion_and_half_up_rounding() {
        // Anthropic legacy cost report sends cents as decimal strings.
        let cents = Decimal::parse("1234.5").unwrap();
        let usd = cents.div_by_100();
        assert_eq!(usd.to_string(), "12.345");
        assert_eq!(usd.to_cents_string().unwrap(), "12.35");

        let neg = Decimal::parse("-0.005").unwrap();
        assert_eq!(neg.to_cents_string().unwrap(), "-0.01");

        let sci = Decimal::parse("1.25e-2").unwrap();
        assert_eq!(sci.to_string(), "0.0125");
        assert_eq!(sci.to_cents_string().unwrap(), "0.01");
    }

    #[test]
    fn rejects_invalid_decimals() {
        assert!(Decimal::parse("").is_err());
        assert!(Decimal::parse("NaN").is_err());
        assert!(Decimal::parse("Infinity").is_err());
        assert!(Decimal::parse("1.2.3").is_err());
        assert!(Decimal::parse("$10.00").is_err());
    }
}
