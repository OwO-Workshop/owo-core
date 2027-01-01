//! Pure numeric tower for `owo-calcd`: exact [`Dec128`] (backed by [`U256`]), finite
//! [`FiniteF64`] (`PROG-102`), exact `i128` programmer radix/bitwise operations, and unified
//! [`Scalar`] deterministic promotion rules (`CALC-INV-02`, `CALC-INV-04`, `PROG-099`).

pub mod dec128;
pub mod finite_f64;
pub mod radix;
pub mod u256;

use std::fmt;

use thiserror::Error;

pub use dec128::{Dec128, MAX_SCALE};
pub use finite_f64::FiniteF64;
pub use radix::{
    bit_and, bit_not, bit_or, bit_xor, checked_int_add, checked_int_div, checked_int_mul,
    checked_int_neg, checked_int_pow, checked_int_rem, checked_int_sub, checked_shl, checked_shr,
    format_int_radix, parse_int_radix, RadixHint,
};
pub use u256::U256;

/// Typed errors returned by exact decimal, integer, radix, and finite-float operations
/// (`CALC-INV-04`, `PROG-069`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NumberError {
    /// Result exceeded representable integer/decimal bounds or [`MAX_SCALE`].
    #[error("numeric arithmetic overflow")]
    Overflow,

    /// Attempted division or remainder by zero, or zero raised to a negative power.
    #[error("division by zero")]
    DivisionByZero,

    /// Floating-point computation produced `NaN`, `+Inf`, or `-Inf` (`PROG-102`).
    #[error("non-finite floating-point result")]
    NonFiniteResult,

    /// Bitwise shift count was negative or `>= 128`.
    #[error("invalid bit shift count (must be in 0..128)")]
    InvalidShift,

    /// Input string was not a valid decimal, integer, radix, or float literal.
    #[error("invalid numeric literal")]
    InvalidLiteral,

    /// Input fell outside the valid domain of a mathematical or integer-only operation.
    #[error("value outside function domain")]
    DomainError,
}

/// Converts an unsigned magnitude and sign flag into signed `i128`, handling `i128::MIN` (`2^127`).
pub(super) fn unsigned_to_signed(mag: u128, negative: bool) -> Result<i128, NumberError> {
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

/// Unified numeric scalar uniting exact decimal, programmer integer, and finite float values.
///
/// Promotion rules:
/// - Exact [`Dec128`] and `Int` remain exact through `+`, `-`, `*`, `/`, `%`, and integer `pow`.
/// - `Int` mixed with `Dec` promotes losslessly to `Dec` across all binary arithmetic and `pow`.
/// - `Int / Int` preserves `Int` when evenly divisible and promotes to exact `Dec` otherwise.
/// - `Int ^ Int` preserves `Int` for non-negative exponents and promotes to exact `Dec` for
///   negative exponents.
/// - Promotion to [`FiniteF64`] occurs only on transcendental operations, non-integer exponents,
///   or when an operand is already [`Scalar::Float`].
/// - Binary integer/bitwise ops merge [`RadixHint`] left-biased (keep `lhs` when non-`Dec`, else `rhs`).
/// - Derived `PartialEq`/`Eq`/`Hash` are structural (variant and `RadixHint`-sensitive), not
///   cross-variant numeric equality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scalar {
    /// Exact base-10 fixed-scale-bounded decimal.
    Dec(Dec128),
    /// Exact 128-bit signed integer with programmer-radix formatting hint.
    Int(i128, RadixHint),
    /// Type-enforced finite IEEE-754 `f64` (`PROG-102`).
    Float(FiniteF64),
}

impl Scalar {
    /// Converts exact variants (`Dec` or `Int`) losslessly to [`Dec128`].
    ///
    /// Returns [`NumberError::DomainError`] for [`Scalar::Float`] rather than fabricating exactness.
    pub fn to_dec128(self) -> Result<Dec128, NumberError> {
        match self {
            Self::Dec(d) => Ok(d),
            Self::Int(v, _) => Ok(Dec128::from_i128(v)),
            Self::Float(_) => Err(NumberError::DomainError),
        }
    }

    /// Converts any scalar to [`FiniteF64`] at transcendental or floating-point boundaries.
    ///
    /// Returns [`NumberError::NonFiniteResult`] if conversion cannot produce a finite `f64`.
    pub fn to_finite_f64(self) -> Result<FiniteF64, NumberError> {
        match self {
            Self::Dec(d) => d.to_finite_f64(),
            Self::Int(v, _) => Ok(FiniteF64::from_i128(v)),
            Self::Float(f) => Ok(f),
        }
    }

    /// Extracts an exact `i128` from `Int` or integer-valued `Dec`.
    ///
    /// Returns [`NumberError::DomainError`] for fractional `Dec` or any `Float`.
    pub fn to_i128_exact(self) -> Result<i128, NumberError> {
        match self {
            Self::Int(v, _) => Ok(v),
            Self::Dec(d) => d.to_i128_exact().ok_or(NumberError::DomainError),
            Self::Float(_) => Err(NumberError::DomainError),
        }
    }

    /// Checked unary negation preserving variant and [`RadixHint`].
    ///
    /// Returns [`NumberError::Overflow`] on integer `i128::MIN`.
    pub fn checked_neg(self) -> Result<Self, NumberError> {
        match self {
            Self::Dec(d) => Ok(Self::Dec(d.checked_neg()?)),
            Self::Int(v, hint) => Ok(Self::Int(checked_int_neg(v)?, hint)),
            Self::Float(f) => Ok(Self::Float(f.checked_neg())),
        }
    }

    /// Checked addition following [`Scalar`] promotion rules (left-biased [`RadixHint`] on `Int`).
    ///
    /// Returns [`NumberError::Overflow`] (exact) or [`NumberError::NonFiniteResult`] (`Float`).
    pub fn checked_add(self, rhs: Self) -> Result<Self, NumberError> {
        match (self, rhs) {
            (Self::Int(a, ha), Self::Int(b, hb)) => {
                Ok(Self::Int(checked_int_add(a, b)?, merge_radix(ha, hb)))
            }
            (Self::Float(a), other) => Ok(Self::Float(a.checked_add(other.to_finite_f64()?)?)),
            (other, Self::Float(b)) => Ok(Self::Float(other.to_finite_f64()?.checked_add(b)?)),
            (a, b) => Ok(Self::Dec(a.to_dec128()?.checked_add(b.to_dec128()?)?)),
        }
    }

    /// Checked subtraction following [`Scalar`] promotion rules (left-biased [`RadixHint`] on `Int`).
    ///
    /// Returns [`NumberError::Overflow`] (exact) or [`NumberError::NonFiniteResult`] (`Float`).
    pub fn checked_sub(self, rhs: Self) -> Result<Self, NumberError> {
        match (self, rhs) {
            (Self::Int(a, ha), Self::Int(b, hb)) => {
                Ok(Self::Int(checked_int_sub(a, b)?, merge_radix(ha, hb)))
            }
            (Self::Float(a), other) => Ok(Self::Float(a.checked_sub(other.to_finite_f64()?)?)),
            (other, Self::Float(b)) => Ok(Self::Float(other.to_finite_f64()?.checked_sub(b)?)),
            (a, b) => Ok(Self::Dec(a.to_dec128()?.checked_sub(b.to_dec128()?)?)),
        }
    }

    /// Checked multiplication following [`Scalar`] promotion rules (left-biased [`RadixHint`] on `Int`).
    ///
    /// Returns [`NumberError::Overflow`] (exact) or [`NumberError::NonFiniteResult`] (`Float`).
    pub fn checked_mul(self, rhs: Self) -> Result<Self, NumberError> {
        match (self, rhs) {
            (Self::Int(a, ha), Self::Int(b, hb)) => {
                Ok(Self::Int(checked_int_mul(a, b)?, merge_radix(ha, hb)))
            }
            (Self::Float(a), other) => Ok(Self::Float(a.checked_mul(other.to_finite_f64()?)?)),
            (other, Self::Float(b)) => Ok(Self::Float(other.to_finite_f64()?.checked_mul(b)?)),
            (a, b) => Ok(Self::Dec(a.to_dec128()?.checked_mul(b.to_dec128()?)?)),
        }
    }

    /// Checked division following [`Scalar`] promotion rules.
    ///
    /// Exact `Int / Int` divisions (`a % b == 0`) remain `Int` (left-biased [`RadixHint`]);
    /// non-divisible integer pairs promote to exact [`Dec128`] rather than truncating silently.
    /// Returns [`NumberError::DivisionByZero`], [`NumberError::Overflow`], or
    /// [`NumberError::NonFiniteResult`] (`0.0 / 0.0` or float overflow).
    pub fn checked_div(self, rhs: Self) -> Result<Self, NumberError> {
        match (self, rhs) {
            (Self::Int(a, ha), Self::Int(b, hb)) => {
                if checked_int_rem(a, b)? == 0 {
                    Ok(Self::Int(checked_int_div(a, b)?, merge_radix(ha, hb)))
                } else {
                    Ok(Self::Dec(
                        Dec128::from_i128(a).checked_div(Dec128::from_i128(b))?,
                    ))
                }
            }
            (Self::Float(a), other) => Ok(Self::Float(a.checked_div(other.to_finite_f64()?)?)),
            (other, Self::Float(b)) => Ok(Self::Float(other.to_finite_f64()?.checked_div(b)?)),
            (a, b) => Ok(Self::Dec(a.to_dec128()?.checked_div(b.to_dec128()?)?)),
        }
    }

    /// Checked remainder toward zero following [`Scalar`] promotion rules (left-biased
    /// [`RadixHint`] on `Int`).
    ///
    /// Returns [`NumberError::DivisionByZero`] when `rhs == 0` or [`NumberError::NonFiniteResult`]
    /// on non-finite float results.
    pub fn checked_rem(self, rhs: Self) -> Result<Self, NumberError> {
        match (self, rhs) {
            (Self::Int(a, ha), Self::Int(b, hb)) => {
                Ok(Self::Int(checked_int_rem(a, b)?, merge_radix(ha, hb)))
            }
            (Self::Float(a), other) => Ok(Self::Float(a.checked_rem(other.to_finite_f64()?)?)),
            (other, Self::Float(b)) => Ok(Self::Float(other.to_finite_f64()?.checked_rem(b)?)),
            (a, b) => Ok(Self::Dec(a.to_dec128()?.checked_rem(b.to_dec128()?)?)),
        }
    }

    /// Checked exponentiation following [`Scalar`] promotion rules: `(Int, Int)` with non-negative
    /// exponent preserves `Int` and base [`RadixHint`]; exact `(Dec, Int)`, `(Int, Dec)`, and
    /// `(Dec, Dec)` with integer exponent stay exact `Dec`; non-integer exponents or `Float`
    /// operands promote to [`FiniteF64`].
    ///
    /// Returns [`NumberError::DivisionByZero`] on `0^neg`, [`NumberError::Overflow`] on exact
    /// overflow, [`NumberError::DomainError`] on negative base with non-integer exponent, or
    /// [`NumberError::NonFiniteResult`] on float overflow.
    pub fn checked_pow(self, exp: Self) -> Result<Self, NumberError> {
        match (self, exp) {
            (Self::Float(_), _) | (_, Self::Float(_)) => Ok(Self::Float(
                self.to_finite_f64()?.powf(exp.to_finite_f64()?)?,
            )),
            (Self::Int(base, hint), Self::Int(e, _)) if e >= 0 => {
                if let Ok(exp_u32) = u32::try_from(e) {
                    Ok(Self::Int(checked_int_pow(base, exp_u32)?, hint))
                } else {
                    let dec = Dec128::from_i128(base).checked_pow_i128(e)?;
                    let exact_int = dec.to_i128_exact().ok_or(NumberError::Overflow)?;
                    Ok(Self::Int(exact_int, hint))
                }
            }
            (Self::Int(base, _), Self::Int(e, _)) => {
                Ok(Self::Dec(Dec128::from_i128(base).checked_pow_i128(e)?))
            }
            (base, Self::Int(e, _)) => Ok(Self::Dec(base.to_dec128()?.checked_pow_i128(e)?)),
            (base, Self::Dec(exp_dec)) => match exp_dec.to_i128_exact() {
                Some(e) => Ok(Self::Dec(base.to_dec128()?.checked_pow_i128(e)?)),
                None => Ok(Self::Float(
                    base.to_finite_f64()?.powf(exp_dec.to_finite_f64()?)?,
                )),
            },
        }
    }

    /// Checked bitwise AND preserving left-biased [`RadixHint`].
    ///
    /// Returns [`NumberError::DomainError`] if either operand is fractional `Dec` or `Float`.
    pub fn bit_and(self, rhs: Self) -> Result<Self, NumberError> {
        let hint = merge_radix(self.radix_hint(), rhs.radix_hint());
        Ok(Self::Int(
            bit_and(self.to_i128_exact()?, rhs.to_i128_exact()?),
            hint,
        ))
    }

    /// Checked bitwise OR preserving left-biased [`RadixHint`].
    ///
    /// Returns [`NumberError::DomainError`] if either operand is fractional `Dec` or `Float`.
    pub fn bit_or(self, rhs: Self) -> Result<Self, NumberError> {
        let hint = merge_radix(self.radix_hint(), rhs.radix_hint());
        Ok(Self::Int(
            bit_or(self.to_i128_exact()?, rhs.to_i128_exact()?),
            hint,
        ))
    }

    /// Checked bitwise XOR preserving left-biased [`RadixHint`].
    ///
    /// Returns [`NumberError::DomainError`] if either operand is fractional `Dec` or `Float`.
    pub fn bit_xor(self, rhs: Self) -> Result<Self, NumberError> {
        let hint = merge_radix(self.radix_hint(), rhs.radix_hint());
        Ok(Self::Int(
            bit_xor(self.to_i128_exact()?, rhs.to_i128_exact()?),
            hint,
        ))
    }

    /// Checked bitwise NOT preserving [`RadixHint`].
    ///
    /// Returns [`NumberError::DomainError`] if `self` is fractional `Dec` or `Float`.
    pub fn bit_not(self) -> Result<Self, NumberError> {
        Ok(Self::Int(bit_not(self.to_i128_exact()?), self.radix_hint()))
    }

    /// Checked 128-bit left shift preserving `self`'s [`RadixHint`].
    ///
    /// Returns [`NumberError::DomainError`] on non-integer operands and
    /// [`NumberError::InvalidShift`] when `shift` is outside `0..128`.
    pub fn checked_shl(self, shift: Self) -> Result<Self, NumberError> {
        let val = self.to_i128_exact()?;
        let amt = shift.to_i128_exact()?;
        Ok(Self::Int(checked_shl(val, amt)?, self.radix_hint()))
    }

    /// Checked 128-bit logical/unsigned right shift preserving `self`'s [`RadixHint`].
    ///
    /// Returns [`NumberError::DomainError`] on non-integer operands and
    /// [`NumberError::InvalidShift`] when `shift` is outside `0..128`.
    pub fn checked_shr(self, shift: Self) -> Result<Self, NumberError> {
        let val = self.to_i128_exact()?;
        let amt = shift.to_i128_exact()?;
        Ok(Self::Int(checked_shr(val, amt)?, self.radix_hint()))
    }

    /// Promotes to [`FiniteF64`] and computes sine (radians); fails with
    /// [`NumberError::NonFiniteResult`] if non-finite.
    pub fn sin(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.sin()?))
    }

    /// Promotes to [`FiniteF64`] and computes cosine (radians); fails with
    /// [`NumberError::NonFiniteResult`] if non-finite.
    pub fn cos(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.cos()?))
    }

    /// Promotes to [`FiniteF64`] and computes tangent (radians); fails with
    /// [`NumberError::NonFiniteResult`] if non-finite.
    pub fn tan(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.tan()?))
    }

    /// Promotes to [`FiniteF64`] and computes arcsine; fails with [`NumberError::DomainError`]
    /// outside `[-1, 1]`.
    pub fn asin(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.asin()?))
    }

    /// Promotes to [`FiniteF64`] and computes arccosine; fails with [`NumberError::DomainError`]
    /// outside `[-1, 1]`.
    pub fn acos(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.acos()?))
    }

    /// Promotes to [`FiniteF64`] and computes arctangent (radians); fails with
    /// [`NumberError::NonFiniteResult`] if non-finite.
    pub fn atan(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.atan()?))
    }

    /// Promotes both operands to [`FiniteF64`] and computes `atan2(self, x)` (radians); fails with
    /// [`NumberError::NonFiniteResult`] if non-finite.
    pub fn atan2(self, x: Self) -> Result<Self, NumberError> {
        Ok(Self::Float(
            self.to_finite_f64()?.atan2(x.to_finite_f64()?)?,
        ))
    }

    /// Promotes to [`FiniteF64`] and computes `e^self`; fails with [`NumberError::NonFiniteResult`]
    /// on overflow.
    pub fn exp(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.exp()?))
    }

    /// Promotes to [`FiniteF64`] and computes natural logarithm; fails with
    /// [`NumberError::DomainError`] when `self <= 0`.
    pub fn ln(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.ln()?))
    }

    /// Promotes to [`FiniteF64`] and computes base-10 logarithm; fails with
    /// [`NumberError::DomainError`] when `self <= 0`.
    pub fn log10(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.log10()?))
    }

    /// Promotes to [`FiniteF64`] and computes base-2 logarithm; fails with
    /// [`NumberError::DomainError`] when `self <= 0`.
    pub fn log2(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.log2()?))
    }

    /// Promotes to [`FiniteF64`] and computes square root; fails with [`NumberError::DomainError`]
    /// when `self < 0`.
    pub fn sqrt(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.sqrt()?))
    }

    /// Promotes to [`FiniteF64`] and computes `Γ(self)`; fails with [`NumberError::DomainError`]
    /// at non-positive integer poles and [`NumberError::NonFiniteResult`] on overflow.
    pub fn gamma(self) -> Result<Self, NumberError> {
        Ok(Self::Float(self.to_finite_f64()?.gamma()?))
    }

    const fn radix_hint(self) -> RadixHint {
        match self {
            Self::Int(_, hint) => hint,
            Self::Dec(_) | Self::Float(_) => RadixHint::Dec,
        }
    }
}

const fn merge_radix(lhs: RadixHint, rhs: RadixHint) -> RadixHint {
    match lhs {
        RadixHint::Dec => rhs,
        non_dec => non_dec,
    }
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dec(d) => d.fmt(f),
            Self::Int(v, hint) => f.write_str(&format_int_radix(*v, *hint)),
            Self::Float(x) => x.fmt(f),
        }
    }
}
