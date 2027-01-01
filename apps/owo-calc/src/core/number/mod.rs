//! Seed exact base-10 decimal arithmetic (`CALC-INV-02`, `CALC-INV-04`).
//!
//! Wave 2 (`#712`) extends this module with full `U256` wide mul/div, `FiniteF64`, and `Int128`
//! programmer radix/bitwise operations without changing the module path.

use std::cmp::Ordering;
use std::fmt;

use thiserror::Error;

/// Maximum fractional digits supported by [`Dec128`].
pub const MAX_SCALE: u8 = 28;

/// Precomputed powers of 10 that fit in `i128` (`10^0..=10^38`).
const POW10_I128: [i128; 39] = {
    let mut table = [1i128; 39];
    let mut i = 1usize;
    while i < 39 {
        table[i] = table[i - 1] * 10;
        i += 1;
    }
    table
};

/// Typed errors returned by exact decimal operations (`CALC-INV-04`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NumberError {
    #[error("decimal arithmetic overflow")]
    Overflow,

    #[error("division by zero")]
    DivisionByZero,

    #[error("invalid decimal literal")]
    InvalidLiteral,
}

/// Exact base-10 decimal (`mantissa * 10^-scale`, always normalized).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dec128 {
    mantissa: i128,
    scale: u8,
}

impl Dec128 {
    /// Canonical exact zero (`0`).
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            mantissa: 0,
            scale: 0,
        }
    }

    /// Constructs a normalized [`Dec128`] from `(mantissa, scale)`.
    pub fn from_parts(mantissa: i128, scale: u8) -> Result<Self, NumberError> {
        if scale > MAX_SCALE {
            return Err(NumberError::Overflow);
        }
        Ok(Self::normalize(mantissa, scale))
    }

    #[must_use]
    const fn normalize(mut mantissa: i128, mut scale: u8) -> Self {
        if mantissa == 0 {
            return Self {
                mantissa: 0,
                scale: 0,
            };
        }
        while scale > 0 && mantissa % 10 == 0 {
            mantissa /= 10;
            scale -= 1;
        }
        Self { mantissa, scale }
    }

    /// Raw normalized base-10 mantissa.
    #[must_use]
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// Number of fractional decimal digits (`0..=28`).
    #[must_use]
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Parses a base-10 decimal literal (optional leading sign, optional `_` separators).
    pub fn parse(raw: &str) -> Result<Self, NumberError> {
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

        let (int_part, frac_part) = match rest.split_once('.') {
            Some((int_s, frac_s)) => {
                if frac_s.contains('.') {
                    return Err(NumberError::InvalidLiteral);
                }
                (int_s, Some(frac_s))
            }
            None => (rest, None),
        };

        let mut seen_digit = false;
        let mut mag: u128 = 0;

        for ch in int_part.chars() {
            match ch {
                '0'..='9' => {
                    seen_digit = true;
                    let digit = u128::from((ch as u8) - b'0');
                    mag = mag
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(digit))
                        .ok_or(NumberError::Overflow)?;
                }
                '_' => {}
                _ => return Err(NumberError::InvalidLiteral),
            }
        }

        let mut frac_digits: u32 = 0;
        if let Some(frac_s) = frac_part {
            // Validate all fractional chars first, then trim trailing fractional zeros before
            // scaling `mag` so e.g. `1.000...0` (50 zeros) never overflows `u128`.
            for ch in frac_s.chars() {
                match ch {
                    '0'..='9' => seen_digit = true,
                    '_' => {}
                    _ => return Err(NumberError::InvalidLiteral),
                }
            }
            let effective_frac = frac_s.trim_end_matches(['0', '_']);
            for ch in effective_frac.chars() {
                if let '0'..='9' = ch {
                    let digit = u128::from((ch as u8) - b'0');
                    mag = mag
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(digit))
                        .ok_or(NumberError::Overflow)?;
                    frac_digits = frac_digits.checked_add(1).ok_or(NumberError::Overflow)?;
                }
            }
        }

        if !seen_digit {
            return Err(NumberError::InvalidLiteral);
        }
        if frac_digits > u32::from(MAX_SCALE) {
            return Err(NumberError::Overflow);
        }
        let signed = unsigned_to_signed(mag, negative)?;
        Ok(Self::normalize(signed, frac_digits as u8))
    }

    /// Checked negation.
    pub fn checked_neg(self) -> Result<Self, NumberError> {
        let m = self.mantissa.checked_neg().ok_or(NumberError::Overflow)?;
        Ok(Self::normalize(m, self.scale))
    }

    /// Checked exact addition (`0.1 + 0.2 == 0.3`).
    pub fn checked_add(self, rhs: Self) -> Result<Self, NumberError> {
        let (a, b, scale) = align_scales(self, rhs)?;
        let sum = a.checked_add(b).ok_or(NumberError::Overflow)?;
        Ok(Self::normalize(sum, scale))
    }

    /// Checked exact subtraction.
    pub fn checked_sub(self, rhs: Self) -> Result<Self, NumberError> {
        let (a, b, scale) = align_scales(self, rhs)?;
        let diff = a.checked_sub(b).ok_or(NumberError::Overflow)?;
        Ok(Self::normalize(diff, scale))
    }

    /// Checked exact multiplication using widening `u128 × u128` product and half-to-even rounding
    /// so `π * π` and `(1 / 3) * (1 / 3)` never overflow `u128` prematurely.
    pub fn checked_mul(self, rhs: Self) -> Result<Self, NumberError> {
        if self.mantissa == 0 || rhs.mantissa == 0 {
            return Ok(Self::zero());
        }
        let negative = (self.mantissa < 0) ^ (rhs.mantissa < 0);
        let (hi, lo) = mul_u128_wide(self.mantissa.unsigned_abs(), rhs.mantissa.unsigned_abs());
        let mut limbs = [
            lo as u64,
            (lo >> 64) as u64,
            hi as u64,
            (hi >> 64) as u64,
        ];
        let mut scale = u16::from(self.scale) + u16::from(rhs.scale);
        let max_mag = max_signed_magnitude(negative);

        let mut last_dropped: u64 = 0;
        let mut sticky_nonzero = false;

        // First reduce scale down to MAX_SCALE, then reduce further only if wide limbs still
        // exceed `i128` bounds while fractional scale remains.
        while scale > u16::from(MAX_SCALE) || (scale > 0 && limbs_exceed_u128(&limbs, max_mag)) {
            if last_dropped != 0 {
                sticky_nonzero = true;
            }
            last_dropped = div_limbs_by_10(&mut limbs);
            scale -= 1;
        }

        if limbs_exceed_u128(&limbs, max_mag) {
            return Err(NumberError::Overflow);
        }

        let mut q = u128_from_lo_limbs(&limbs);
        let round_up = match last_dropped.cmp(&5) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => sticky_nonzero || (q & 1) == 1,
        };
        if round_up {
            q = carry_and_fit(q, max_mag, &mut scale)?;
        }

        let signed = unsigned_to_signed(q, negative)?;
        Ok(Self::normalize(signed, scale as u8))
    }

    /// Checked exact division with banker's (half-to-even) rounding at `MAX_SCALE` (`28`).
    pub fn checked_div(self, rhs: Self) -> Result<Self, NumberError> {
        if rhs.mantissa == 0 {
            return Err(NumberError::DivisionByZero);
        }
        if self.mantissa == 0 {
            return Ok(Self::zero());
        }
        let negative = (self.mantissa < 0) ^ (rhs.mantissa < 0);
        let num = self.mantissa.unsigned_abs();
        let den = rhs.mantissa.unsigned_abs();

        let mut q = num / den;
        let mut rem = num % den;
        let mut scale: i32 = i32::from(self.scale) - i32::from(rhs.scale);

        // Shift integer digits into `q` until scale reaches >= 0.
        while scale < 0 {
            let (digit, next_rem) = mul10_div_rem(rem, den);
            q = q
                .checked_mul(10)
                .and_then(|v| v.checked_add(digit))
                .ok_or(NumberError::Overflow)?;
            rem = next_rem;
            scale += 1;
        }

        let max_mag = max_signed_magnitude(negative);
        // Expand fractional digits up to MAX_SCALE without overflowing i128 bounds.
        while rem != 0 && scale < i32::from(MAX_SCALE) {
            let (digit, next_rem) = mul10_div_rem(rem, den);
            let Some(next_q) = q.checked_mul(10).and_then(|v| v.checked_add(digit)) else {
                break;
            };
            if next_q > max_mag {
                break;
            }
            q = next_q;
            rem = next_rem;
            scale += 1;
        }

        let mut scale_u16 = u16::try_from(scale).map_err(|_| NumberError::Overflow)?;
        if rem != 0 && should_round_half_even(q, rem, den) {
            q = carry_and_fit(q, max_mag, &mut scale_u16)?;
        }

        let signed = unsigned_to_signed(q, negative)?;
        Ok(Self::normalize(signed, scale_u16 as u8))
    }
}

impl Ord for Dec128 {
    fn cmp(&self, other: &Self) -> Ordering {
        let neg_a = self.mantissa < 0;
        let neg_b = other.mantissa < 0;
        match (neg_a, neg_b) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let mag_ord = compare_magnitudes(
            self.mantissa.unsigned_abs(),
            self.scale,
            other.mantissa.unsigned_abs(),
            other.scale,
        );
        if neg_a {
            mag_ord.reverse()
        } else {
            mag_ord
        }
    }
}

impl PartialOrd for Dec128 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Dec128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scale == 0 {
            return write!(f, "{}", self.mantissa);
        }
        if self.mantissa < 0 {
            f.write_str("-")?;
        }
        let digits = self.mantissa.unsigned_abs().to_string();
        let scale = usize::from(self.scale);
        if digits.len() <= scale {
            f.write_str("0.")?;
            for _ in 0..(scale - digits.len()) {
                f.write_str("0")?;
            }
            f.write_str(&digits)
        } else {
            let split = digits.len() - scale;
            write!(f, "{}.{}", &digits[..split], &digits[split..])
        }
    }
}

fn pow10_i128(exp: u8) -> Result<i128, NumberError> {
    POW10_I128
        .get(usize::from(exp))
        .copied()
        .ok_or(NumberError::Overflow)
}

fn align_scales(a: Dec128, b: Dec128) -> Result<(i128, i128, u8), NumberError> {
    if a.scale == b.scale {
        return Ok((a.mantissa, b.mantissa, a.scale));
    }
    if a.scale < b.scale {
        let factor = pow10_i128(b.scale - a.scale)?;
        let scaled = a.mantissa.checked_mul(factor).ok_or(NumberError::Overflow)?;
        Ok((scaled, b.mantissa, b.scale))
    } else {
        let factor = pow10_i128(a.scale - b.scale)?;
        let scaled = b.mantissa.checked_mul(factor).ok_or(NumberError::Overflow)?;
        Ok((a.mantissa, scaled, a.scale))
    }
}

const fn max_signed_magnitude(negative: bool) -> u128 {
    if negative {
        (i128::MAX as u128) + 1
    } else {
        i128::MAX as u128
    }
}

/// Applies `+1` rounding carry to `q`, scaling down by one decimal place when `q == max_mag` and
/// `scale > 0` so valid fractional results never report a spurious overflow.
fn carry_and_fit(q: u128, max_mag: u128, scale: &mut u16) -> Result<u128, NumberError> {
    if let Some(inc) = q.checked_add(1) {
        if inc <= max_mag {
            return Ok(inc);
        }
        if *scale > 0 {
            let rem = inc % 10;
            let mut shrunk = inc / 10;
            if should_round_half_even(shrunk, rem, 10) {
                shrunk = shrunk.checked_add(1).ok_or(NumberError::Overflow)?;
            }
            *scale -= 1;
            if shrunk <= max_mag {
                return Ok(shrunk);
            }
        }
    }
    Err(NumberError::Overflow)
}

fn unsigned_to_signed(mag: u128, negative: bool) -> Result<i128, NumberError> {
    if mag == 0 {
        return Ok(0);
    }
    if negative {
        if mag == (i128::MAX as u128) + 1 {
            return Ok(i128::MIN);
        }
        let pos = i128::try_from(mag).map_err(|_| NumberError::Overflow)?;
        pos.checked_neg().ok_or(NumberError::Overflow)
    } else {
        i128::try_from(mag).map_err(|_| NumberError::Overflow)
    }
}

/// Exact widening `u128 × u128 -> (hi, lo)` without `unsafe`.
const fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
    const MASK64: u128 = 0xFFFF_FFFF_FFFF_FFFF;
    let a_lo = a & MASK64;
    let a_hi = a >> 64;
    let b_lo = b & MASK64;
    let b_hi = b >> 64;

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let mid = (ll >> 64) + (lh & MASK64) + (hl & MASK64);
    let lo = (ll & MASK64) | ((mid & MASK64) << 64);
    let hi = hh + (lh >> 64) + (hl >> 64) + (mid >> 64);
    (hi, lo)
}

const fn u128_from_lo_limbs(limbs: &[u64; 4]) -> u128 {
    (limbs[0] as u128) | ((limbs[1] as u128) << 64)
}

const fn limbs_exceed_u128(limbs: &[u64; 4], max_mag: u128) -> bool {
    limbs[2] != 0 || limbs[3] != 0 || u128_from_lo_limbs(limbs) > max_mag
}

/// Divides little-endian `[u64; 4]` by `10` in place, returning the remainder digit (`0..=9`).
fn div_limbs_by_10(limbs: &mut [u64; 4]) -> u64 {
    let mut rem: u128 = 0;
    for limb in limbs.iter_mut().rev() {
        let cur = (rem << 64) | u128::from(*limb);
        *limb = (cur / 10) as u64;
        rem = cur % 10;
    }
    rem as u64
}

/// Overflow-safe `(carry, (a + b) % den)` for `a < den` and `b < den`.
const fn add_div_rem(a: u128, b: u128, den: u128) -> (u128, u128) {
    let gap = den - a;
    if b >= gap {
        (1, b - gap)
    } else {
        (0, a + b)
    }
}

/// Overflow-safe exact `(floor(10 * rem / den), (10 * rem) % den)` for any `rem < den`.
const fn mul10_div_rem(rem: u128, den: u128) -> (u128, u128) {
    let (c2, r2) = add_div_rem(rem, rem, den);
    let (c4, r4) = add_div_rem(r2, r2, den);
    let (c8, r8) = add_div_rem(r4, r4, den);
    let (c10, r10) = add_div_rem(r8, r2, den);
    (c2 * 5 + c4 * 2 + c8 + c10, r10)
}

/// Overflow-safe half-to-even (banker's) rounding decision for `rem < den`.
const fn should_round_half_even(q: u128, rem: u128, den: u128) -> bool {
    let complement = den - rem;
    if rem > complement {
        true
    } else if rem < complement {
        false
    } else {
        (q & 1) == 1
    }
}

fn compare_magnitudes(mag_a: u128, scale_a: u8, mag_b: u128, scale_b: u8) -> Ordering {
    let div_a = POW10_I128[usize::from(scale_a)] as u128;
    let div_b = POW10_I128[usize::from(scale_b)] as u128;
    let int_a = mag_a / div_a;
    let int_b = mag_b / div_b;
    match int_a.cmp(&int_b) {
        Ordering::Equal => {
            let mut rem_a = mag_a % div_a;
            let mut rem_b = mag_b % div_b;
            if scale_a < scale_b {
                rem_a *= POW10_I128[usize::from(scale_b - scale_a)] as u128;
            } else if scale_b < scale_a {
                rem_b *= POW10_I128[usize::from(scale_a - scale_b)] as u128;
            }
            rem_a.cmp(&rem_b)
        }
        other => other,
    }
}
