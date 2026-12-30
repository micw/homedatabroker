//! Decimal invariants at the measurement boundary (ADR 0010).
use bigdecimal::{BigDecimal, Zero};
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
