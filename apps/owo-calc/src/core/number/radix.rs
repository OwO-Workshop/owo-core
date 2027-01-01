//! Exact `i128` programmer-radix parsing/formatting (`0x`, `0b`, `0o`, `_`) and checked bitwise
//! and integer arithmetic (`CALC-INV-04`, `PROG-072`).

use super::{unsigned_to_signed, NumberError};

/// Display radix remembered from a programmer-mode integer literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RadixHint {
    /// Base 10 (`42`).
    #[default]
    Dec,
    /// Base 16 (`0xDEAD`).
    Hex,
    /// Base 2 (`0b1010`).
    Bin,
    /// Base 8 (`0o755`).
    Oct,
}

impl RadixHint {
    /// Numeric base corresponding to this hint (`10`, `16`, `2`, or `8`).
    #[must_use]
    pub const fn base(self) -> u32 {
        match self {
            Self::Dec => 10,
            Self::Hex => 16,
            Self::Bin => 2,
            Self::Oct => 8,
        }
    }
}

/// Parses a signed `i128` integer literal in decimal, hex (`0x`/`0X`), binary (`0b`/`0B`), or
/// octal (`0o`/`0O`) with optional `_` digit separators, returning `(value, RadixHint)`.
///
/// Validates syntax across the full literal before checking range: returns
/// [`NumberError::InvalidLiteral`] on malformed syntax and [`NumberError::Overflow`] when a
/// syntactically valid literal exceeds signed `i128` bounds (`[i128::MIN, i128::MAX]`).
pub fn parse_int_radix(raw: &str) -> Result<(i128, RadixHint), NumberError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(NumberError::InvalidLiteral);
    }
    let (negative, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (false, r)
    } else {
        (false, trimmed)
    };
    if rest.is_empty() {
        return Err(NumberError::InvalidLiteral);
    }

    let (hint, digits) =
        if let Some(r) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (RadixHint::Hex, r)
        } else if let Some(r) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (RadixHint::Bin, r)
        } else if let Some(r) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (RadixHint::Oct, r)
        } else {
            (RadixHint::Dec, rest)
        };

    let base = u128::from(hint.base());
    let mut seen_digit = false;
    let mut mag: u128 = 0;
    let mut overflowed = false;

    for ch in digits.chars() {
        if ch == '_' {
            continue;
        }
        let digit = ch
            .to_digit(hint.base())
            .ok_or(NumberError::InvalidLiteral)?;
        seen_digit = true;
        if !overflowed {
            match mag
                .checked_mul(base)
                .and_then(|v| v.checked_add(u128::from(digit)))
            {
                Some(next) => mag = next,
                None => overflowed = true,
            }
        }
    }

    if !seen_digit {
        return Err(NumberError::InvalidLiteral);
    }
    if overflowed {
        return Err(NumberError::Overflow);
    }

    let signed = unsigned_to_signed(mag, negative)?;
    Ok((signed, hint))
}

/// Formats `value` in the requested [`RadixHint`], lossless across all `i128` including `i128::MIN`.
#[must_use]
pub fn format_int_radix(value: i128, radix: RadixHint) -> String {
    let sign = if value < 0 { "-" } else { "" };
    let mag = value.unsigned_abs();
    match radix {
        RadixHint::Dec => value.to_string(),
        RadixHint::Hex => format!("{sign}0x{mag:X}"),
        RadixHint::Bin => format!("{sign}0b{mag:b}"),
        RadixHint::Oct => format!("{sign}0o{mag:o}"),
    }
}

/// Returns the two's-complement 128-bit bitwise AND (`lhs & rhs`); infallible.
#[must_use]
pub const fn bit_and(lhs: i128, rhs: i128) -> i128 {
    lhs & rhs
}

/// Returns the two's-complement 128-bit bitwise OR (`lhs | rhs`); infallible.
#[must_use]
pub const fn bit_or(lhs: i128, rhs: i128) -> i128 {
    lhs | rhs
}

/// Returns the two's-complement 128-bit bitwise XOR (`lhs ^ rhs`); infallible.
#[must_use]
pub const fn bit_xor(lhs: i128, rhs: i128) -> i128 {
    lhs ^ rhs
}

/// Returns the two's-complement 128-bit bitwise NOT (`!value`); infallible.
#[must_use]
pub const fn bit_not(value: i128) -> i128 {
    !value
}

/// Checked 128-bit left shift (`<<`) with strict `0..128` shift bounds.
///
/// Discards bits shifted past bit 127 (two's-complement bit shift, not arithmetic overflow) and
/// rejects negative or `>= 128` shift counts with [`NumberError::InvalidShift`].
pub fn checked_shl(value: i128, shift: i128) -> Result<i128, NumberError> {
    if !(0..128).contains(&shift) {
        return Err(NumberError::InvalidShift);
    }
    Ok(((value as u128) << (shift as u32)) as i128)
}

/// Checked 128-bit logical/unsigned right shift (`>>`) with strict `0..128` shift bounds.
///
/// Zero-fills high bits rather than sign-extending so `0xDEADBEEF >> 16 == 0xDEAD` and
/// `i128::MIN >> 127 == 1`. Rejects negative or `>= 128` shift counts with
/// [`NumberError::InvalidShift`].
pub fn checked_shr(value: i128, shift: i128) -> Result<i128, NumberError> {
    if !(0..128).contains(&shift) {
        return Err(NumberError::InvalidShift);
    }
    Ok(((value as u128) >> (shift as u32)) as i128)
}

/// Checked `i128` negation; returns [`NumberError::Overflow`] on `i128::MIN`.
pub fn checked_int_neg(value: i128) -> Result<i128, NumberError> {
    value.checked_neg().ok_or(NumberError::Overflow)
}

/// Checked `i128` addition; returns [`NumberError::Overflow`] outside `[i128::MIN, i128::MAX]`.
pub fn checked_int_add(lhs: i128, rhs: i128) -> Result<i128, NumberError> {
    lhs.checked_add(rhs).ok_or(NumberError::Overflow)
}

/// Checked `i128` subtraction; returns [`NumberError::Overflow`] outside `[i128::MIN, i128::MAX]`.
pub fn checked_int_sub(lhs: i128, rhs: i128) -> Result<i128, NumberError> {
    lhs.checked_sub(rhs).ok_or(NumberError::Overflow)
}

/// Checked `i128` multiplication; returns [`NumberError::Overflow`] outside `[i128::MIN, i128::MAX]`.
pub fn checked_int_mul(lhs: i128, rhs: i128) -> Result<i128, NumberError> {
    lhs.checked_mul(rhs).ok_or(NumberError::Overflow)
}

/// Checked truncating `i128` division; returns [`NumberError::DivisionByZero`] when `rhs == 0`
/// and [`NumberError::Overflow`] on `i128::MIN / -1`.
pub fn checked_int_div(lhs: i128, rhs: i128) -> Result<i128, NumberError> {
    if rhs == 0 {
        return Err(NumberError::DivisionByZero);
    }
    lhs.checked_div(rhs).ok_or(NumberError::Overflow)
}

/// Checked `i128` remainder; returns [`NumberError::DivisionByZero`] when `rhs == 0` and `Ok(0)`
/// on `i128::MIN % -1` without triggering a hardware divide trap.
pub fn checked_int_rem(lhs: i128, rhs: i128) -> Result<i128, NumberError> {
    if rhs == 0 {
        return Err(NumberError::DivisionByZero);
    }
    if lhs == i128::MIN && rhs == -1 {
        return Ok(0);
    }
    lhs.checked_rem(rhs).ok_or(NumberError::Overflow)
}

/// Checked non-negative `i128` integer power (`0^0 == 1`); returns [`NumberError::Overflow`]
/// outside `[i128::MIN, i128::MAX]`.
pub fn checked_int_pow(base: i128, exp: u32) -> Result<i128, NumberError> {
    base.checked_pow(exp).ok_or(NumberError::Overflow)
}
