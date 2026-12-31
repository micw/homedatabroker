//! Decimal invariants at the measurement boundary (ADR 0010).
use bigdecimal::{BigDecimal, Signed, Zero, num_bigint::BigInt};
use std::{fmt, str::FromStr};

const MAX_TOKEN_BYTES: usize = 256;
const MAX_SCALE: u64 = 1024;

/// The private coefficient and scale cannot be mutated by a source or output.
#[derive(Clone, Debug, Eq)]
pub struct Value(BigDecimal);

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        // bigdecimal 0.4.11's Eq fast path can overflow a carry across limbs
        // when scales differ. Ord uses checked scaling and a digit fallback.
        self.0.cmp(&other.0).is_eq()
    }
}

impl FromStr for Value {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "expected a bounded decimal number";
        if text.len() > MAX_TOKEN_BYTES {
            return Err(INVALID);
        }
        // BigDecimal accepts separators and even signs after a decimal point.
        // Validate the untrusted token before allocating or expanding an exponent.
        let text = text.trim();
        let (base, exponent) = match text.split_once(['e', 'E']) {
            Some((base, exp)) => (base, exp.parse::<i32>().map_err(|_| INVALID)?),
            None => (text, 0),
        };
        let digits = base.strip_prefix(['+', '-']).unwrap_or(base);
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        if (whole.is_empty() && fraction.is_empty())
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(INVALID);
        }
        let scale = fraction.len() as i64 - i64::from(exponent);
        if scale.unsigned_abs() > MAX_SCALE {
            return Err(INVALID);
        }
        text.parse().map(Self).map_err(|_| INVALID)
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Self(n.into())
    }
}
impl From<u64> for Value {
    fn from(n: u64) -> Self {
        Self(n.into())
    }
}

impl Value {
    pub(crate) fn decimal(&self) -> &BigDecimal {
        &self.0
    }

    /// Both types fit the resource limits by construction. Widen before negation.
    pub fn from_scaled_integer(mantissa: i128, exponent: i8) -> Self {
        Self(BigDecimal::new(mantissa.into(), -i64::from(exponent)))
    }

    /// Configured decimal powers can exceed the SML wire exponent range.
    pub(crate) fn scaled_register(mantissa: i64, exponent: i16) -> Option<Self> {
        let scale = -i64::from(exponent);
        (scale.unsigned_abs() <= MAX_SCALE).then(|| Self(BigDecimal::new(mantissa.into(), scale)))
    }

    /// Format at the original width, never via a widened binary approximation.
    pub fn from_f32(value: f32) -> Result<Self, &'static str> {
        format!("{value:e}").parse()
    }

    /// Scientific notation keeps even the smallest subnormal within the token limit.
    pub fn from_f64(value: f64) -> Result<Self, &'static str> {
        format!("{value:e}").parse()
    }

    /// Sum up to 256 values exactly (zero for no terms). Keep the greatest
    /// operand scale unless dropping trailing zeros is necessary to fit.
    /// Return `None` for too many terms or an unrepresentable result.
    pub fn checked_sum<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<Value> {
        const MAX_TERMS: usize = 256;
        const MAX_DIGITS: usize = 256;

        let mut values = values.into_iter();
        let Some(first) = values.next() else {
            return Some(Self::from(0_i64));
        };
        let (mut sum, mut scale) = first.0.as_bigint_and_exponent();
        // Align integer coefficients without rounding. Even before cancellation
        // we need at most 256 + 2048 (scale gap) + 3 (carry) decimal digits.
        for (index, value) in values.enumerate() {
            if index >= MAX_TERMS - 1 {
                return None;
            }
            let (mut term, term_scale) = value.0.as_bigint_and_exponent();
            if term_scale > scale {
                sum *= BigInt::from(10).pow((term_scale - scale) as u32);
                scale = term_scale;
            } else if term_scale < scale {
                term *= BigInt::from(10).pow((scale - term_scale) as u32);
            }
            sum += term;
        }

        // Rebuild from only the retained digits so cancellation never leaves
        // an oversized accumulator allocation in a queued measurement.
        let (sign, digits) = sum.to_radix_be(10);
        let (kept, excess) = digits.split_at(digits.len().min(MAX_DIGITS));
        scale -= excess.len() as i64;
        if scale.unsigned_abs() > MAX_SCALE || excess.iter().any(|&digit| digit != 0) {
            return None;
        }
        Some(Self(BigDecimal::new(
            BigInt::from_radix_be(sign, kept, 10)?,
            scale,
        )))
    }

    /// Sum exactly before dividing. Preserve terminating quotients; round
    /// recurring quotients once, half-even, to 34 significant decimal digits.
    pub(crate) fn checked_mean<'a>(values: impl Iterator<Item = &'a Value>) -> Option<Self> {
        let mut sum = BigDecimal::zero();
        let mut count = 0u32;
        for value in values {
            count += 1;
            if count > 4096 {
                return None;
            }
            sum += &value.0;
        }
        if count == 0 {
            return None;
        }
        if sum.is_zero() {
            return Some(Self::from(0_i64));
        }
        // 12 extra decimal places cover every terminating divisor <= 4096
        // (2^12). At least 38 numerator digits guarantee 34 quotient digits.
        let extra = 38u64.saturating_sub(sum.digits()).max(12);
        let (coefficient, mut scale) = sum.into_bigint_and_scale();
        let numerator = coefficient * BigInt::from(10).pow(extra as u32);
        scale += extra as i64;
        let mut quotient = &numerator / count;
        if !(&numerator % count).is_zero() {
            let drop = quotient
                .to_str_radix(10)
                .trim_start_matches('-')
                .len()
                .checked_sub(34)?;
            let divisor = BigInt::from(count) * BigInt::from(10).pow(drop as u32);
            quotient = &numerator / &divisor;
            let twice = (&numerator % &divisor).magnitude() * 2u32;
            let cmp = twice.cmp(divisor.magnitude());
            if cmp.is_gt() || (cmp.is_eq() && quotient.bit(0)) {
                quotient += if numerator.is_negative() { -1 } else { 1 };
            }
            scale -= drop as i64;
        }
        let mut mean = BigDecimal::new(quotient, scale).normalized();
        if mean.fractional_digit_count() < -(MAX_SCALE as i64) {
            mean = mean.with_scale(-(MAX_SCALE as i64));
        }
        (mean.digits() <= 256 && mean.fractional_digit_count() <= MAX_SCALE as i64)
            .then_some(Self(mean))
    }

    /// Round only to check range. The actual wire value remains decimal.
    pub fn as_f64_text(&self) -> Option<String> {
        let text = self.to_string();
        let target = text.parse::<f64>().ok()?;
        (target.is_finite() && (target != 0.0 || self.0.is_zero())).then_some(text)
    }

    /// 256 decimal digits need at most 851 bits. Reserve two 128-byte blocks
    /// for the coefficient and capacity slack, even when stored inline.
    pub(crate) const HEAP_BUDGET: usize = 256;
}

impl fmt::Display for Value {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_zero() && self.0.fractional_digit_count() < 0 {
            return out.write_str("0");
        }
        self.0.write_plain_string(out)
    }
}
