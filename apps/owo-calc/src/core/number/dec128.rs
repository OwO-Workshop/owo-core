//! Exact base-10 fixed-scale-bounded decimal arithmetic (`CALC-INV-02`, `CALC-INV-04`, `PROG-057`).
//!
//! Uses `i128` signed mantissas with scale `0..=28` (`MAX_SCALE`), [`U256`] wide intermediate
//! arithmetic, and exact half-to-even (banker's) rounding without binary floating-point drift.

use std::cmp::Ordering;
use std::fmt;

use super::finite_f64::FiniteF64;
use super::u256::U256;
use super::{unsigned_to_signed, NumberError};

/// Maximum fractional decimal digits supported by [`Dec128`] (`0..=28`).
///
/// Chosen to match Python `decimal.Decimal` default precision (`28`) while leaving at least 10
/// integer digits inside a signed `i128` (`~1.7e38`) before scale reduction occurs.
pub const MAX_SCALE: u8 = 28;

/// Precomputed powers of 10 that fit in `u128` (`10^0..=10^38`).
const POW10_U128: [u128; 39] = {
    let mut table = [1u128; 39];
    let mut i = 1usize;
    while i < 39 {
        table[i] = table[i - 1] * 10;
        i += 1;
    }
    table
};

/// Maximum decimal digits representable by a `U256` (`10^77 < 2^256 < 10^78`).
const MAX_U256_POW10_EXP: u8 = 77;

/// Exact base-10 decimal (`mantissa * 10^-scale`), always canonically normalized.
///
/// Invariants:
/// - `scale <= MAX_SCALE` (`28`).
/// - `mantissa == 0` implies `scale == 0`.
/// - `scale > 0` implies `mantissa % 10 != 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dec128 {
    mantissa: i128,
    scale: u8,
}

impl Dec128 {
    /// Canonical exact zero (`0`, `scale = 0`).
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            mantissa: 0,
            scale: 0,
        }
    }

    /// Canonical exact one (`1`, `scale = 0`).
    #[must_use]
    pub const fn one() -> Self {
        Self {
            mantissa: 1,
            scale: 0,
        }
    }

    /// Constructs an exact integer [`Dec128`] (`scale = 0`) losslessly for any `i128`.
    #[must_use]
    pub const fn from_i128(value: i128) -> Self {
        Self {
            mantissa: value,
            scale: 0,
        }
    }

    /// Constructs a canonically normalized [`Dec128`] from `(mantissa, scale)`.
    ///
    /// Returns [`NumberError::Overflow`] when `scale > MAX_SCALE`.
    pub fn from_parts(mantissa: i128, scale: u8) -> Result<Self, NumberError> {
        if scale > MAX_SCALE {
            return Err(NumberError::Overflow);
        }
        Ok(Self::normalize(mantissa, scale))
    }

    #[must_use]
    const fn normalize(mut mantissa: i128, mut scale: u8) -> Self {
        if mantissa == 0 {
            return Self::zero();
        }
        while scale > 0 && mantissa % 10 == 0 {
            mantissa /= 10;
            scale -= 1;
        }
        Self { mantissa, scale }
    }

    /// Raw normalized base-10 mantissa (`scale > 0` guarantees `mantissa % 10 != 0`).
    #[must_use]
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// Number of fractional decimal digits (`0..=MAX_SCALE`).
    #[must_use]
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Returns `true` when this decimal equals exact zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// Returns the exact `i128` value when `scale == 0`, or `None` if fractional.
    #[must_use]
    pub const fn to_i128_exact(self) -> Option<i128> {
        if self.scale == 0 {
            Some(self.mantissa)
        } else {
            None
        }
    }

    /// Converts this decimal to the nearest IEEE-754 [`FiniteF64`] via exact decimal parsing.
    ///
    /// Returns [`NumberError::NonFiniteResult`] only if parsing fails finiteness checks (unreachable
    /// for valid `Dec128` values whose range `[~-1.7e38, ~1.7e38]` sits well inside `f64`).
    pub fn to_finite_f64(self) -> Result<FiniteF64, NumberError> {
        FiniteF64::parse(&self.to_string())
    }

    /// Parses a base-10 decimal literal with optional leading sign, `_` digit separators,
    /// fractional point, and optional scientific exponent (`e`/`E`).
    ///
    /// Returns [`NumberError::InvalidLiteral`] on malformed syntax and [`NumberError::Overflow`]
    /// when the exact value exceeds `i128` bounds or requires `scale > MAX_SCALE`.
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

        let (sig_part, exp_opt) = match rest.find(['e', 'E']) {
            Some(idx) => {
                let exp_str = &rest[idx + 1..];
                if exp_str.contains(['e', 'E']) {
                    return Err(NumberError::InvalidLiteral);
                }
                (&rest[..idx], Some(exp_str))
            }
            None => (rest, None),
        };

        let parsed_exp: Option<i32> = match exp_opt {
            Some(exp_s) => Some(parse_exponent(exp_s)?),
            None => None,
        };

        let (int_part, frac_part) = match sig_part.split_once('.') {
            Some((int_s, frac_s)) => {
                if frac_s.contains('.') {
                    return Err(NumberError::InvalidLiteral);
                }
                (int_s, Some(frac_s))
            }
            None => (sig_part, None),
        };

        let (int_seen, int_nonzero) = scan_decimal_digits(int_part)?;
        let (frac_seen, frac_nonzero) = match frac_part {
            Some(frac_s) => scan_decimal_digits(frac_s)?,
            None => (false, false),
        };

        if !(int_seen || frac_seen) {
            return Err(NumberError::InvalidLiteral);
        }
        if !(int_nonzero || frac_nonzero) {
            return Ok(Self::zero());
        }

        let exp_val = parsed_exp.unwrap_or_default();
        if exp_val == i32::MIN {
            return Err(NumberError::Overflow);
        }

        let effective_frac = frac_part
            .map(|f| f.trim_end_matches(['0', '_']))
            .unwrap_or("");

        // Trim trailing integer zeros only when no nonzero fractional digits exist so literals
        // like `1000000000000000000000000000000000000000e-30` never overflow `u128` prematurely.
        let (effective_int, trimmed_int_zeros): (&str, i32) = if effective_frac.is_empty() {
            let trimmed_int = int_part.trim_end_matches(['0', '_']);
            let mut zeros: i32 = 0;
            for ch in int_part[trimmed_int.len()..].chars() {
                if ch == '0' {
                    zeros = zeros.checked_add(1).ok_or(NumberError::Overflow)?;
                }
            }
            (trimmed_int, zeros)
        } else {
            (int_part, 0)
        };

        let mut mag: u128 = 0;
        for ch in effective_int.chars() {
            if let '0'..='9' = ch {
                let digit = u128::from((ch as u8) - b'0');
                mag = mag
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(digit))
                    .ok_or(NumberError::Overflow)?;
            }
        }

        let mut frac_digits: i32 = 0;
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

        let net_exp = exp_val
            .checked_add(trimmed_int_zeros)
            .and_then(|v| v.checked_sub(frac_digits))
            .ok_or(NumberError::Overflow)?;

        let final_scale: u8 = if net_exp >= 0 {
            let shift = usize::try_from(net_exp).map_err(|_| NumberError::Overflow)?;
            let factor = POW10_U128
                .get(shift)
                .copied()
                .ok_or(NumberError::Overflow)?;
            mag = mag.checked_mul(factor).ok_or(NumberError::Overflow)?;
            0
        } else {
            let scale_u32 = net_exp.unsigned_abs();
            if scale_u32 > u32::from(MAX_SCALE) {
                return Err(NumberError::Overflow);
            }
            scale_u32 as u8
        };

        let signed = unsigned_to_signed(mag, negative)?;
        Ok(Self::normalize(signed, final_scale))
    }

    /// Formats this decimal with thousands grouping separator `sep` in the integer part while
    /// keeping the sign and normalized fractional digits intact.
    #[must_use]
    pub fn format_grouped(self, sep: char) -> String {
        let plain = self.to_string();
        let (sign, unsigned) = match plain.strip_prefix('-') {
            Some(rest) => ("-", rest),
            None => ("", plain.as_str()),
        };
        let (int_part, frac_part) = match unsigned.split_once('.') {
            Some((i, f)) => (i, Some(f)),
            None => (unsigned, None),
        };

        let mut out = String::with_capacity(plain.len() + int_part.len() / 3);
        out.push_str(sign);
        let len = int_part.len();
        for (idx, ch) in int_part.chars().enumerate() {
            if idx > 0 && (len - idx).is_multiple_of(3) {
                out.push(sep);
            }
            out.push(ch);
        }
        if let Some(frac) = frac_part {
            out.push('.');
            out.push_str(frac);
        }
        out
    }

    /// Rounds this decimal half-to-even to `decimals` fractional digits and pads trailing zeros.
    ///
    /// Returns [`NumberError::Overflow`] when `decimals > MAX_SCALE`.
    pub fn format_fixed(self, decimals: u8) -> Result<String, NumberError> {
        if decimals > MAX_SCALE {
            return Err(NumberError::Overflow);
        }
        let rounded = self.round_dp(decimals);
        if decimals == 0 {
            return Ok(rounded.to_string());
        }
        let plain = rounded.to_string();
        let mut out = String::with_capacity(plain.len() + usize::from(decimals) + 1);
        out.push_str(&plain);
        match plain.split_once('.') {
            Some((_, frac)) => {
                // saturating_sub - rounded has at most `decimals` fractional digits; clamp pads to 0.
                let pad = usize::from(decimals).saturating_sub(frac.len());
                for _ in 0..pad {
                    out.push('0');
                }
            }
            None => {
                out.push('.');
                for _ in 0..decimals {
                    out.push('0');
                }
            }
        }
        Ok(out)
    }

    /// Exact half-to-even (banker's) rounding to `decimals` fractional places.
    ///
    /// Values already at `scale <= decimals` are returned unchanged; never overflows.
    #[must_use]
    pub fn round_dp(self, decimals: u8) -> Self {
        if self.mantissa == 0 || self.scale <= decimals {
            return self;
        }
        let drop = self.scale - decimals;
        let negative = self.mantissa < 0;
        let mag = self.mantissa.unsigned_abs();
        let divisor = POW10_U128[usize::from(drop)];
        let mut q = mag / divisor;
        let rem = mag % divisor;
        if rem != 0 && should_round_half_even_u128(q, rem, divisor) {
            // `drop >= 1` implies `divisor >= 10`, so `q <= 2^127 / 10` and `q + 1` fits in `i128`.
            q += 1;
        }
        let signed = if q == 0 {
            0
        } else if negative {
            -(q as i128)
        } else {
            q as i128
        };
        Self::normalize(signed, decimals)
    }

    const fn trunc(self) -> Self {
        if self.scale == 0 {
            return self;
        }
        let divisor = POW10_U128[self.scale as usize] as i128;
        Self {
            mantissa: self.mantissa / divisor,
            scale: 0,
        }
    }

    /// Checked negation matching `0 - self` and `-1 * self`.
    ///
    /// Returns [`NumberError::Overflow`] when `self` is integer `i128::MIN` (`scale == 0`); for
    /// fractional `i128::MIN` (`scale > 0`), sheds one fractional digit with half-to-even rounding.
    pub fn checked_neg(self) -> Result<Self, NumberError> {
        if self.mantissa == 0 {
            return Ok(Self::zero());
        }
        round_u256_to_dec128(
            U256::from_u128(self.mantissa.unsigned_abs()),
            u16::from(self.scale),
            self.mantissa > 0,
        )
    }

    /// Checked exact addition (`0.1 + 0.2 == 0.3`) with [`U256`] scale alignment and half-to-even
    /// rounding when fractional digits must be shed to fit `i128`.
    ///
    /// Returns [`NumberError::Overflow`] when the rounded integer magnitude exceeds `i128` bounds.
    pub fn checked_add(self, rhs: Self) -> Result<Self, NumberError> {
        add_signed_magnitudes(
            self.mantissa.unsigned_abs(),
            self.scale,
            self.mantissa < 0,
            rhs.mantissa.unsigned_abs(),
            rhs.scale,
            rhs.mantissa < 0,
        )
    }

    /// Checked exact subtraction, handling `i128::MIN - i128::MIN == 0` and fractional `0 - MIN`
    /// without spurious overflow.
    ///
    /// Returns [`NumberError::Overflow`] when the rounded integer magnitude exceeds `i128` bounds.
    pub fn checked_sub(self, rhs: Self) -> Result<Self, NumberError> {
        add_signed_magnitudes(
            self.mantissa.unsigned_abs(),
            self.scale,
            self.mantissa < 0,
            rhs.mantissa.unsigned_abs(),
            rhs.scale,
            rhs.mantissa > 0,
        )
    }

    /// Checked exact multiplication using widening [`U256::mul_u128`] and half-to-even rounding.
    ///
    /// Returns [`NumberError::Overflow`] when the rounded integer magnitude exceeds `i128` bounds.
    pub fn checked_mul(self, rhs: Self) -> Result<Self, NumberError> {
        if self.mantissa == 0 || rhs.mantissa == 0 {
            return Ok(Self::zero());
        }
        let negative = (self.mantissa < 0) ^ (rhs.mantissa < 0);
        let prod = U256::mul_u128(self.mantissa.unsigned_abs(), rhs.mantissa.unsigned_abs());
        let scale = u16::from(self.scale) + u16::from(rhs.scale);
        round_u256_to_dec128(prod, scale, negative)
    }

    /// Checked exact division using [`U256`] wide division with half-to-even rounding at up to
    /// [`MAX_SCALE`] (`28`) fractional digits.
    ///
    /// Returns [`NumberError::DivisionByZero`] when `rhs == 0` and [`NumberError::Overflow`]
    /// when the rounded integer magnitude exceeds `i128` bounds.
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
        let max_mag = max_signed_magnitude(negative);

        // Compute integer-scale (`s = 0`) quotient first to detect overflow early and bound `s_hi`.
        let Some((q0, round_up0)) = div_at_scale(num, den, self.scale, rhs.scale, 0, max_mag)?
        else {
            return Err(NumberError::Overflow);
        };

        let s_hi: u8 = if q0 == 0 {
            MAX_SCALE
        } else {
            let digits = decimal_digits_u128(q0);
            // saturating_sub - `digits` is in `1..=39`; `39 - digits` is the max extra fractional digits fitting `i128`.
            MAX_SCALE.min(39u8.saturating_sub(digits))
        };

        let (mut q, round_up, mut final_scale) = if s_hi == 0 {
            (q0, round_up0, 0u8)
        } else if let Some((q_hi, ru_hi)) =
            div_at_scale(num, den, self.scale, rhs.scale, s_hi, max_mag)?
        {
            (q_hi, ru_hi, s_hi)
        } else {
            let s_lo = s_hi - 1;
            let (q_lo, ru_lo) = div_at_scale(num, den, self.scale, rhs.scale, s_lo, max_mag)?
                .ok_or(NumberError::Overflow)?;
            (q_lo, ru_lo, s_lo)
        };

        if round_up {
            q = carry_and_fit(q, max_mag, &mut final_scale)?;
        }

        let signed = unsigned_to_signed(q, negative)?;
        Ok(Self::normalize(signed, final_scale))
    }

    /// Checked truncated remainder toward zero (`a - trunc(a / b) * b`), matching Python `Decimal %`.
    ///
    /// Returns [`NumberError::DivisionByZero`] when `rhs == 0`. Never overflows for any valid pair.
    pub fn checked_rem(self, rhs: Self) -> Result<Self, NumberError> {
        if rhs.mantissa == 0 {
            return Err(NumberError::DivisionByZero);
        }
        if self.mantissa == 0 {
            return Ok(Self::zero());
        }
        let target_scale = self.scale.max(rhs.scale);
        let a_u = U256::mul_u128(
            self.mantissa.unsigned_abs(),
            POW10_U128[usize::from(target_scale - self.scale)],
        );
        let b_u = U256::mul_u128(
            rhs.mantissa.unsigned_abs(),
            POW10_U128[usize::from(target_scale - rhs.scale)],
        );
        let (_, rem_u) = a_u.div_rem_u256(b_u)?;
        let rem_u128 = rem_u.to_u128().ok_or(NumberError::Overflow)?;
        let signed = unsigned_to_signed(rem_u128, self.mantissa < 0)?;
        Ok(Self::normalize(signed, target_scale))
    }

    /// Checked integer exponentiation (`0^0 == 1`).
    ///
    /// Uses a single-rounding exact [`U256`] path whenever `|mantissa|^|exp|` fits in 256 bits
    /// (and `scale * |exp| <= 77` for negative exponents), guaranteeing 0-ULP half-to-even parity
    /// with arbitrary-precision `Decimal`. For larger exponents exceeding 256-bit intermediates,
    /// falls back to bounded `O(log |exp|)` fixed-scale-28 binary exponentiation (with possible
    /// intermediate rounding drift; results smaller than `0.5e-28` round to `0`).
    ///
    /// Returns [`NumberError::DivisionByZero`] on `0^neg` and [`NumberError::Overflow`] when the
    /// integer magnitude exceeds `i128` bounds.
    pub fn checked_pow_i32(self, exp: i32) -> Result<Self, NumberError> {
        self.checked_pow_i128(i128::from(exp))
    }

    pub(crate) fn checked_pow_i128(self, exp: i128) -> Result<Self, NumberError> {
        if exp == 0 {
            return Ok(Self::one());
        }
        if self.mantissa == 0 {
            return if exp < 0 {
                Err(NumberError::DivisionByZero)
            } else {
                Ok(Self::zero())
            };
        }
        if self == Self::one() {
            return Ok(Self::one());
        }
        if self == Self::from_i128(-1) {
            return if exp % 2 == 0 {
                Ok(Self::one())
            } else {
                Ok(Self::from_i128(-1))
            };
        }

        let abs_exp = exp.unsigned_abs();
        let result_neg = self.mantissa < 0 && (abs_exp & 1) == 1;
        let mag_u256 = U256::from_u128(self.mantissa.unsigned_abs());

        // Single-rounding exact U256 fast path when `|mantissa|^|exp|` fits in 256 bits.
        if let Some(mag_pow) = mag_u256.checked_pow(abs_exp) {
            let total_scale_u128 = u128::from(self.scale).checked_mul(abs_exp);
            if exp > 0 {
                match total_scale_u128 {
                    // `mag_pow < 2^256 < 10^78`, so `total_scale > 106` implies `< 10^-29 < 0.5e-28`.
                    Some(ts) if ts <= 106 => {
                        return round_u256_to_dec128(mag_pow, ts as u16, result_neg);
                    }
                    _ => return Ok(Self::zero()),
                }
            } else if let Some(ts) = total_scale_u128
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&v| v <= MAX_U256_POW10_EXP)
            {
                if let Some(num0) = U256::pow10(ts) {
                    return div_u256_to_dec128(num0, mag_pow, result_neg);
                }
            }
        }

        if exp > 0 {
            return self.checked_pow_u128_rounded(abs_exp);
        }

        let abs_ge_one = self.trunc().mantissa != 0;
        if abs_ge_one {
            match self.checked_pow_u128_rounded(abs_exp) {
                Ok(denom) => Self::one().checked_div(denom),
                // `|self|^|exp| > i128::MAX > 1.7e38` implies `|1 / self^|exp|| < 6e-39 < 0.5e-28`.
                Err(NumberError::Overflow) => Ok(Self::zero()),
                Err(err) => Err(err),
            }
        } else {
            Self::one()
                .checked_div(self)?
                .checked_pow_u128_rounded(abs_exp)
        }
    }

    fn checked_pow_u128_rounded(self, mut exp: u128) -> Result<Self, NumberError> {
        let mut acc = Self::one();
        let mut base = self;
        while exp > 0 {
            if (exp & 1) == 1 {
                acc = acc.checked_mul(base)?;
                if acc.is_zero() {
                    return Ok(Self::zero());
                }
            }
            exp >>= 1;
            if exp > 0 {
                base = base.checked_mul(base)?;
                if base.is_zero() {
                    return Ok(Self::zero());
                }
            }
        }
        Ok(acc)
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

fn scan_decimal_digits(part: &str) -> Result<(bool, bool), NumberError> {
    let mut seen_digit = false;
    let mut has_nonzero = false;
    for ch in part.chars() {
        match ch {
            '0' => seen_digit = true,
            '1'..='9' => {
                seen_digit = true;
                has_nonzero = true;
            }
            '_' => {}
            _ => return Err(NumberError::InvalidLiteral),
        }
    }
    Ok((seen_digit, has_nonzero))
}

/// Parses an exponent string after `e`/`E`, validating syntax strictly and using `i32::MIN` as an
/// internal overflow sentinel so `0e999999999999` still parses as exact zero.
fn parse_exponent(exp_s: &str) -> Result<i32, NumberError> {
    if exp_s.is_empty() {
        return Err(NumberError::InvalidLiteral);
    }
    let (neg, digits) = if let Some(r) = exp_s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = exp_s.strip_prefix('+') {
        (false, r)
    } else {
        (false, exp_s)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NumberError::InvalidLiteral);
    }
    let mut acc: i32 = 0;
    let mut overflowed = false;
    for b in digits.bytes() {
        let d = i32::from(b - b'0');
        match acc.checked_mul(10).and_then(|v| v.checked_add(d)) {
            Some(next) => acc = next,
            None => overflowed = true,
        }
    }
    if overflowed {
        return Ok(i32::MIN);
    }
    if neg {
        Ok(acc.checked_neg().unwrap_or(i32::MIN))
    } else {
        Ok(acc)
    }
}

fn add_signed_magnitudes(
    mag_a: u128,
    scale_a: u8,
    neg_a: bool,
    mag_b: u128,
    scale_b: u8,
    neg_b: bool,
) -> Result<Dec128, NumberError> {
    if mag_a == 0 {
        return round_u256_to_dec128(U256::from_u128(mag_b), u16::from(scale_b), neg_b);
    }
    if mag_b == 0 {
        return round_u256_to_dec128(U256::from_u128(mag_a), u16::from(scale_a), neg_a);
    }

    let target_scale = scale_a.max(scale_b);
    let a_u = U256::mul_u128(mag_a, POW10_U128[usize::from(target_scale - scale_a)]);
    let b_u = U256::mul_u128(mag_b, POW10_U128[usize::from(target_scale - scale_b)]);

    let (mag, negative) = if neg_a == neg_b {
        // `a_u, b_u <= 2^127 * 10^28 < 2^221`, so `a_u + b_u < 2^222 << 2^256`.
        let sum = a_u.checked_add(b_u).ok_or(NumberError::Overflow)?;
        (sum, neg_a)
    } else {
        match a_u.cmp(&b_u) {
            Ordering::Equal => return Ok(Dec128::zero()),
            Ordering::Greater => {
                let diff = a_u.checked_sub(b_u).ok_or(NumberError::Overflow)?;
                (diff, neg_a)
            }
            Ordering::Less => {
                let diff = b_u.checked_sub(a_u).ok_or(NumberError::Overflow)?;
                (diff, neg_b)
            }
        }
    };

    round_u256_to_dec128(mag, u16::from(target_scale), negative)
}

fn round_u256_to_dec128(
    mut mag: U256,
    mut scale: u16,
    negative: bool,
) -> Result<Dec128, NumberError> {
    if mag.is_zero() {
        return Ok(Dec128::zero());
    }
    let max_mag = max_signed_magnitude(negative);
    let max_mag_u256 = U256::from_u128(max_mag);

    let mut last_dropped: u64 = 0;
    let mut sticky_nonzero = false;

    while scale > u16::from(MAX_SCALE) || (scale > 0 && mag > max_mag_u256) {
        if last_dropped != 0 {
            sticky_nonzero = true;
        }
        let (next_mag, rem) = mag.div_rem_u64(10)?;
        mag = next_mag;
        last_dropped = rem;
        scale -= 1;
    }

    if mag > max_mag_u256 {
        return Err(NumberError::Overflow);
    }

    let mut scale_u8 = u8::try_from(scale).map_err(|_| NumberError::Overflow)?;
    let mut q = mag.to_u128().ok_or(NumberError::Overflow)?;
    let round_up = match last_dropped.cmp(&5) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => sticky_nonzero || (q & 1) == 1,
    };
    if round_up {
        q = carry_and_fit(q, max_mag, &mut scale_u8)?;
    }

    let signed = unsigned_to_signed(q, negative)?;
    Ok(Dec128::normalize(signed, scale_u8))
}

/// Exact single-rounding quotient `num / den` for arbitrary `U256` numerator and non-zero `U256`
/// denominator without overflowing 256-bit intermediates when expanding fractional digits.
fn div_u256_to_dec128(num: U256, den: U256, negative: bool) -> Result<Dec128, NumberError> {
    let max_mag = max_signed_magnitude(negative);
    let (q0_u256, mut rem) = num.div_rem_u256(den)?;
    let Some(mut q) = q0_u256.to_u128() else {
        return Err(NumberError::Overflow);
    };
    if q > max_mag {
        return Err(NumberError::Overflow);
    }

    let mut final_scale: u8 = 0;
    while !rem.is_zero() && final_scale < MAX_SCALE {
        let (digit, next_rem) = mul10_div_rem_u256(rem, den)?;
        let Some(next_q) = q
            .checked_mul(10)
            .and_then(|v| v.checked_add(u128::from(digit)))
        else {
            break;
        };
        if next_q > max_mag {
            break;
        }
        q = next_q;
        rem = next_rem;
        final_scale += 1;
    }

    if !rem.is_zero() && should_round_half_even_u256(q, rem, den) {
        q = carry_and_fit(q, max_mag, &mut final_scale)?;
    }

    let signed = unsigned_to_signed(q, negative)?;
    Ok(Dec128::normalize(signed, final_scale))
}

fn add_div_rem_u256(a: U256, b: U256, den: U256) -> Result<(u64, U256), NumberError> {
    let gap = den.checked_sub(a).ok_or(NumberError::Overflow)?;
    if b >= gap {
        Ok((1, b.checked_sub(gap).ok_or(NumberError::Overflow)?))
    } else {
        Ok((0, a.checked_add(b).ok_or(NumberError::Overflow)?))
    }
}

fn mul10_div_rem_u256(rem: U256, den: U256) -> Result<(u64, U256), NumberError> {
    let (c2, r2) = add_div_rem_u256(rem, rem, den)?;
    let (c4, r4) = add_div_rem_u256(r2, r2, den)?;
    let (c8, r8) = add_div_rem_u256(r4, r4, den)?;
    let (c10, r10) = add_div_rem_u256(r8, r2, den)?;
    Ok((c2 * 5 + c4 * 2 + c8 + c10, r10))
}

fn div_at_scale(
    num: u128,
    den: u128,
    scale_a: u8,
    scale_b: u8,
    target_scale: u8,
    max_mag: u128,
) -> Result<Option<(u128, bool)>, NumberError> {
    let shift = i32::from(target_scale) + i32::from(scale_b) - i32::from(scale_a);
    if shift >= 0 {
        let exp = u8::try_from(shift).map_err(|_| NumberError::Overflow)?;
        let pow10 = U256::pow10(exp).ok_or(NumberError::Overflow)?;
        let Some(num_scaled) = U256::from_u128(num).checked_mul(pow10) else {
            // `num * 10^shift >= 2^256` with `den <= 2^127` guarantees `quot >= 2^129 > max_mag`.
            return Ok(None);
        };
        let (q_u256, rem) = num_scaled.div_rem_u256_by_u128(den)?;
        let Some(q) = q_u256.to_u128() else {
            return Ok(None);
        };
        if q > max_mag {
            return Ok(None);
        }
        let round_up = rem != 0 && should_round_half_even_u128(q, rem, den);
        Ok(Some((q, round_up)))
    } else {
        let exp = u8::try_from(shift.unsigned_abs()).map_err(|_| NumberError::Overflow)?;
        let pow10 = U256::pow10(exp).ok_or(NumberError::Overflow)?;
        let den_scaled = U256::from_u128(den)
            .checked_mul(pow10)
            .ok_or(NumberError::Overflow)?;
        let (q_u256, rem_u256) = U256::from_u128(num).div_rem_u256(den_scaled)?;
        let Some(q) = q_u256.to_u128() else {
            return Ok(None);
        };
        if q > max_mag {
            return Ok(None);
        }
        let round_up = !rem_u256.is_zero() && should_round_half_even_u256(q, rem_u256, den_scaled);
        Ok(Some((q, round_up)))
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
/// `scale > 0`. Since `i128::MAX % 10 == 7` and `(|i128::MIN|) % 10 == 8`, the dropped digit
/// plus carry is always `>= 7.5`, so scaling down by 10 has no double-rounding tie.
fn carry_and_fit(q: u128, max_mag: u128, scale: &mut u8) -> Result<u128, NumberError> {
    if let Some(inc) = q.checked_add(1) {
        if inc <= max_mag {
            return Ok(inc);
        }
        if *scale > 0 {
            let rem = inc % 10;
            let mut shrunk = inc / 10;
            if should_round_half_even_u128(shrunk, rem, 10) {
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

const fn decimal_digits_u128(v: u128) -> u8 {
    let mut digits = 1u8;
    while (digits as usize) < POW10_U128.len() && v >= POW10_U128[digits as usize] {
        digits += 1;
    }
    digits
}

/// Overflow-safe half-to-even (banker's) rounding decision for `0 < rem < den`.
const fn should_round_half_even_u128(q: u128, rem: u128, den: u128) -> bool {
    let complement = den - rem;
    if rem > complement {
        true
    } else if rem < complement {
        false
    } else {
        (q & 1) == 1
    }
}

/// Overflow-safe half-to-even (banker's) rounding decision for `0 < rem < den` in `U256`.
fn should_round_half_even_u256(q: u128, rem: U256, den: U256) -> bool {
    let Some(complement) = den.checked_sub(rem) else {
        return false;
    };
    match rem.cmp(&complement) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => (q & 1) == 1,
    }
}

fn compare_magnitudes(mag_a: u128, scale_a: u8, mag_b: u128, scale_b: u8) -> Ordering {
    let div_a = POW10_U128[usize::from(scale_a)];
    let div_b = POW10_U128[usize::from(scale_b)];
    let int_a = mag_a / div_a;
    let int_b = mag_b / div_b;
    match int_a.cmp(&int_b) {
        Ordering::Equal => {
            let mut rem_a = mag_a % div_a;
            let mut rem_b = mag_b % div_b;
            if scale_a < scale_b {
                rem_a *= POW10_U128[usize::from(scale_b - scale_a)];
            } else if scale_b < scale_a {
                rem_b *= POW10_U128[usize::from(scale_a - scale_b)];
            }
            rem_a.cmp(&rem_b)
        }
        other => other,
    }
}
