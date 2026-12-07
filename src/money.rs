//! Fixed-point monetary values scaled to four decimal places (`0.0001`).

use std::error::Error;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::str::FromStr;

/// Number of fixed-point units per `1.0000`.
const SCALE: i128 = 10_000;

/// Maximum fractional digits accepted on input and emitted on output.
const MAX_FRACTIONAL_DIGITS: usize = 4;

/// Signed fixed-point monetary amount where `1` unit equals `0.0001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Money(i128);

impl Money {
    /// Zero balance (`0.0000`).
    pub const ZERO: Self = Self(0);

    /// Constructs a `Money` value from raw `0.0001` units.
    #[must_use]
    pub const fn from_units(units: i128) -> Self {
        Self(units)
    }

    /// Returns the raw signed `0.0001` units.
    #[must_use]
    pub const fn units(self) -> i128 {
        self.0
    }

    /// Returns `true` if this amount is strictly less than zero.
    #[must_use]
    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    /// Adds two monetary values, returning `None` on overflow.
    #[must_use]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(units) => Some(Self(units)),
            None => None,
        }
    }

    /// Subtracts `rhs` from `self`, returning `None` on overflow.
    #[must_use]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(units) => Some(Self(units)),
            None => None,
        }
    }
}

impl Display for Money {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        // Track the sign separately and divide `unsigned_abs()` so both
        // `i128::MIN` and negative sub-unit values (`-0.5000`) format safely.
        let negative = self.0 < 0;
        let abs_units = self.0.unsigned_abs();
        let scale = SCALE as u128;
        let whole = abs_units / scale;
        let fractional = abs_units % scale;
        if negative {
            write!(f, "-{whole}.{fractional:04}")
        } else {
            write!(f, "{whole}.{fractional:04}")
        }
    }
}

/// Strictly positive (`> 0`) monetary amount used for deposits and withdrawals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PositiveAmount(i128);

impl PositiveAmount {
    /// Constructs a `PositiveAmount` from raw `0.0001` units if strictly positive.
    #[must_use]
    pub const fn from_units(units: i128) -> Option<Self> {
        if units > 0 { Some(Self(units)) } else { None }
    }

    /// Converts this positive amount into a signed `Money` balance value.
    #[must_use]
    pub const fn as_money(self) -> Money {
        Money(self.0)
    }

    /// Parses a trimmed decimal string into a strictly positive `0.0001`-scaled amount.
    ///
    /// # Errors
    ///
    /// Fatal errors are checked before decline reasons:
    /// - [`AmountError::InvalidSyntax`] for malformed decimal literals,
    /// - [`AmountError::Overflow`] if the scaled value lies outside `i128::MIN..=i128::MAX`,
    /// - [`AmountError::NonPositive`] for in-range values `<= 0`,
    /// - [`AmountError::ExcessPrecision`] for in-range positive values with more than four
    ///   fractional digits.
    pub fn parse(input: &str) -> Result<Self, AmountError> {
        let parts = split_decimal_parts(input)?;

        let whole = if parts.whole.is_empty() {
            0_u128
        } else {
            parts
                .whole
                .parse::<u128>()
                .map_err(|_| AmountError::Overflow)?
        };
        let scaled_whole = whole
            .checked_mul(SCALE.unsigned_abs())
            .ok_or(AmountError::Overflow)?;

        let (fraction_head, fraction_tail) = parts
            .fractional
            .split_at_checked(MAX_FRACTIONAL_DIGITS)
            .unwrap_or((parts.fractional, ""));
        let floor_magnitude = scaled_whole
            .checked_add(parse_scaled_fraction(fraction_head))
            .ok_or(AmountError::Overflow)?;

        let max_magnitude = if parts.is_negative {
            i128::MIN.unsigned_abs()
        } else {
            i128::MAX.unsigned_abs()
        };
        let has_extra_nonzero = fraction_tail.bytes().any(|byte| byte != b'0');
        if floor_magnitude > max_magnitude
            || (floor_magnitude == max_magnitude && has_extra_nonzero)
        {
            return Err(AmountError::Overflow);
        }

        if parts.is_negative {
            return Err(AmountError::NonPositive);
        }
        if !fraction_tail.is_empty() {
            return Err(AmountError::ExcessPrecision);
        }

        let units = i128::try_from(floor_magnitude).map_err(|_| AmountError::Overflow)?;
        Self::from_units(units).ok_or(AmountError::NonPositive)
    }
}

struct DecimalParts<'a> {
    is_negative: bool,
    whole: &'a str,
    fractional: &'a str,
}

fn split_decimal_parts(input: &str) -> Result<DecimalParts<'_>, AmountError> {
    let (is_negative, unsigned) = if let Some(rest) = input.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = input.strip_prefix('+') {
        (false, rest)
    } else {
        (false, input)
    };

    let (whole, fractional) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let has_digits = !whole.is_empty() || !fractional.is_empty();
    let all_ascii_digits = whole.bytes().all(|byte| byte.is_ascii_digit())
        && fractional.bytes().all(|byte| byte.is_ascii_digit());
    if !has_digits || !all_ascii_digits {
        return Err(AmountError::InvalidSyntax);
    }

    Ok(DecimalParts {
        is_negative,
        whole,
        fractional,
    })
}

fn parse_scaled_fraction(fraction_head: &str) -> u128 {
    let mut units: u128 = 0;
    for byte in fraction_head.bytes() {
        units = units * 10 + u128::from(byte - b'0');
    }
    for _ in fraction_head.len()..MAX_FRACTIONAL_DIGITS {
        units *= 10;
    }
    units
}

impl FromStr for PositiveAmount {
    type Err = AmountError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl From<PositiveAmount> for Money {
    fn from(amount: PositiveAmount) -> Self {
        amount.as_money()
    }
}

impl Display for PositiveAmount {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.as_money().fmt(f)
    }
}

/// Errors produced when parsing a decimal string into a [`PositiveAmount`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmountError {
    /// Valid decimal syntax, but less than or equal to zero.
    NonPositive,
    /// Valid decimal syntax, but more than four fractional digits.
    ExcessPrecision,
    /// Not a valid base-10 decimal literal.
    InvalidSyntax,
    /// Exceeds the `i128` fixed-point range.
    Overflow,
}

impl Display for AmountError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonPositive => f.write_str("amount must be greater than zero"),
            Self::ExcessPrecision => f.write_str("amount has more than four decimal places"),
            Self::InvalidSyntax => f.write_str("invalid decimal amount"),
            Self::Overflow => f.write_str("amount overflows 128-bit fixed-point range"),
        }
    }
}

impl Error for AmountError {}

#[cfg(test)]
mod tests {
    use super::AmountError;
    use super::Money;
    use super::PositiveAmount;

    #[test]
    fn parses_valid_positive_decimals() {
        let cases = [
            ("1", 10_000),
            ("1.0", 10_000),
            ("1.5", 15_000),
            ("0.0001", 1),
            ("+2.25", 22_500),
            ("0001.50", 15_000),
            (".5", 5_000),
            ("5.", 50_000),
        ];
        for (input, expected_units) in cases {
            let parsed =
                PositiveAmount::parse(input).expect("valid positive decimal literal must parse");
            assert_eq!(
                parsed.as_money().units(),
                expected_units,
                "unexpected scaled units for '{input}'"
            );
            let parsed_via_from_str: PositiveAmount = input
                .parse()
                .expect("FromStr must match PositiveAmount::parse");
            assert_eq!(
                parsed_via_from_str, parsed,
                "FromStr diverged from PositiveAmount::parse for '{input}'"
            );
        }
    }

    #[test]
    fn classifies_non_positive_and_excess_precision() {
        assert_eq!(PositiveAmount::parse("0"), Err(AmountError::NonPositive));
        assert_eq!(
            PositiveAmount::parse("0.0000"),
            Err(AmountError::NonPositive)
        );
        assert_eq!(PositiveAmount::parse("-0"), Err(AmountError::NonPositive));
        assert_eq!(
            PositiveAmount::parse("-0.0001"),
            Err(AmountError::NonPositive)
        );
        assert_eq!(PositiveAmount::parse("-5.0"), Err(AmountError::NonPositive));
        assert_eq!(
            PositiveAmount::parse("1.12345"),
            Err(AmountError::ExcessPrecision)
        );
        assert_eq!(
            PositiveAmount::parse("1.50000"),
            Err(AmountError::ExcessPrecision)
        );
        // Exact i128::MIN is still in signed 128-bit range and declines as NonPositive.
        assert_eq!(
            PositiveAmount::parse("-17014118346046923173168730371588410.5728"),
            Err(AmountError::NonPositive)
        );
        // Exact i128::MAX with a trailing zero 5th decimal digit is in range -> ExcessPrecision.
        assert_eq!(
            PositiveAmount::parse("17014118346046923173168730371588410.57270"),
            Err(AmountError::ExcessPrecision)
        );
        // In-range negative with >4 decimals classifies as NonPositive.
        assert_eq!(
            PositiveAmount::parse("-1.12345"),
            Err(AmountError::NonPositive)
        );
    }

    #[test]
    fn rejects_invalid_syntax_and_overflow() {
        assert_eq!(PositiveAmount::parse(""), Err(AmountError::InvalidSyntax));
        assert_eq!(PositiveAmount::parse("."), Err(AmountError::InvalidSyntax));
        assert_eq!(PositiveAmount::parse("+"), Err(AmountError::InvalidSyntax));
        assert_eq!(PositiveAmount::parse("-."), Err(AmountError::InvalidSyntax));
        assert_eq!(
            PositiveAmount::parse("1.2.3"),
            Err(AmountError::InvalidSyntax)
        );
        assert_eq!(
            PositiveAmount::parse("1e4"),
            Err(AmountError::InvalidSyntax)
        );
        assert_eq!(
            PositiveAmount::parse("abc"),
            Err(AmountError::InvalidSyntax)
        );
        // Exact i128::MAX parses; one unit above overflows.
        assert_eq!(
            PositiveAmount::parse("17014118346046923173168730371588410.5727"),
            Ok(PositiveAmount::from_units(i128::MAX).expect("i128::MAX is positive"))
        );
        assert_eq!(
            PositiveAmount::parse("17014118346046923173168730371588410.5728"),
            Err(AmountError::Overflow)
        );
        assert_eq!(
            PositiveAmount::parse("17014118346046923173168730371588410.57271"),
            Err(AmountError::Overflow)
        );
        // One unit below i128::MIN overflows rather than declining as NonPositive.
        assert_eq!(
            PositiveAmount::parse("-17014118346046923173168730371588410.5729"),
            Err(AmountError::Overflow)
        );
        assert_eq!(
            PositiveAmount::parse("-17014118346046923173168730371588410.57281"),
            Err(AmountError::Overflow)
        );
        // Fatal overflow takes precedence over NonPositive and ExcessPrecision.
        assert_eq!(
            PositiveAmount::parse("-999999999999999999999999999999999999999"),
            Err(AmountError::Overflow)
        );
        assert_eq!(
            PositiveAmount::parse("999999999999999999999999999999999999999.12345"),
            Err(AmountError::Overflow)
        );
    }

    #[test]
    fn formats_zero_positive_and_negative_values_safely() {
        assert_eq!(Money::ZERO.to_string(), "0.0000");
        assert_eq!(Money::from_units(1).to_string(), "0.0001");
        assert_eq!(Money::from_units(15_000).to_string(), "1.5000");
        assert_eq!(Money::from_units(-1).to_string(), "-0.0001");
        assert_eq!(Money::from_units(-5_000).to_string(), "-0.5000");
        assert_eq!(Money::from_units(-80_000).to_string(), "-8.0000");
        assert_eq!(
            Money::from_units(i128::MIN).to_string(),
            "-17014118346046923173168730371588410.5728"
        );
    }
}
