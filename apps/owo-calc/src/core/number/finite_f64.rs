//! Type-enforced finite `f64` wrapper banning `NaN`, `±Inf`, and `-0.0` (`PROG-102`).
//!
//! All transcendental and non-exact floating-point arithmetic in `core::number` routes through
//! [`FiniteF64`] so non-finite values cannot enter the calculator value domain.

// PROG-102: sole confined wrapper for raw f64 arithmetic and transcendentals in core::number.

use std::cmp::Ordering;
use std::f64::consts::PI;
use std::fmt;
use std::hash::{Hash, Hasher};

use super::NumberError;

/// Lanczos coefficients (`g = 7`, `n = 9`, Paul Godfrey) for IEEE-754 double-precision `Γ(z)`.
const LANCZOS_G: f64 = 7.0;
const LANCZOS_P: [f64; 9] = [
    0.999_999_999_999_809_9,
    676.520_368_121_885_1,
    -1_259.139_216_722_402_8,
    771.323_428_777_653_1,
    -176.615_029_162_140_6,
    12.507_343_278_686_905,
    -0.138_571_095_265_720_12,
    9.984_369_578_019_572e-6,
    1.505_632_735_149_311_6e-7,
];

/// Guaranteed-finite IEEE-754 `f64` with `-0.0` normalized to `+0.0` and total `Ord`/`Eq`/`Hash`.
///
/// Invariants:
/// - `self.0.is_finite()` is always `true`.
/// - `self.0` is never negative zero (`(-0.0_f64).to_bits()` is impossible).
#[derive(Debug, Clone, Copy)]
pub struct FiniteF64(f64);

impl FiniteF64 {
    /// Canonical positive zero (`+0.0`).
    pub const ZERO: Self = Self(0.0);

    /// Canonical one (`1.0`).
    pub const ONE: Self = Self(1.0);

    /// Constructs a [`FiniteF64`], rejecting `NaN`/`±Inf` with [`NumberError::NonFiniteResult`]
    /// and normalizing `-0.0` to `+0.0`.
    pub fn new(value: f64) -> Result<Self, NumberError> {
        if !value.is_finite() {
            return Err(NumberError::NonFiniteResult);
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        Ok(Self(normalized))
    }

    /// Returns the underlying guaranteed-finite `f64` (never `NaN`, `±Inf`, or `-0.0`).
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }

    /// Converts any `i128` to a finite `f64` (all `i128` values fit within `f64` magnitude bounds;
    /// values with `|value| > 2^53` round to the nearest IEEE-754 double).
    #[must_use]
    pub fn from_i128(value: i128) -> Self {
        let f = value as f64;
        Self(if f == 0.0 { 0.0 } else { f })
    }

    /// Parses a finite decimal/scientific `f64` literal.
    ///
    /// Returns [`NumberError::InvalidLiteral`] on syntax failure and
    /// [`NumberError::NonFiniteResult`] when parsed as `NaN` or `±Inf`.
    pub fn parse(raw: &str) -> Result<Self, NumberError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(NumberError::InvalidLiteral);
        }
        let parsed: f64 = trimmed.parse().map_err(|_| NumberError::InvalidLiteral)?;
        Self::new(parsed)
    }

    /// Negates while keeping `+0.0` normalized; never overflows.
    #[must_use]
    pub fn checked_neg(self) -> Self {
        if self.0 == 0.0 {
            Self::ZERO
        } else {
            Self(-self.0)
        }
    }

    /// Checked addition failing with [`NumberError::NonFiniteResult`] on overflow to `±Inf`.
    pub fn checked_add(self, rhs: Self) -> Result<Self, NumberError> {
        Self::new(self.0 + rhs.0)
    }

    /// Checked subtraction failing with [`NumberError::NonFiniteResult`] on overflow to `±Inf`.
    pub fn checked_sub(self, rhs: Self) -> Result<Self, NumberError> {
        Self::new(self.0 - rhs.0)
    }

    /// Checked multiplication failing with [`NumberError::NonFiniteResult`] on overflow to `±Inf`.
    pub fn checked_mul(self, rhs: Self) -> Result<Self, NumberError> {
        Self::new(self.0 * rhs.0)
    }

    /// Checked division: `0.0 / 0.0` returns [`NumberError::NonFiniteResult`], nonzero `/ 0.0`
    /// returns [`NumberError::DivisionByZero`], and overflow returns [`NumberError::NonFiniteResult`].
    pub fn checked_div(self, rhs: Self) -> Result<Self, NumberError> {
        if rhs.0 == 0.0 {
            return if self.0 == 0.0 {
                Err(NumberError::NonFiniteResult)
            } else {
                Err(NumberError::DivisionByZero)
            };
        }
        Self::new(self.0 / rhs.0)
    }

    /// Checked floating-point remainder (`%`); returns [`NumberError::DivisionByZero`] when `rhs == 0.0`.
    pub fn checked_rem(self, rhs: Self) -> Result<Self, NumberError> {
        if rhs.0 == 0.0 {
            return Err(NumberError::DivisionByZero);
        }
        Self::new(self.0 % rhs.0)
    }

    /// Sine (radians); returns [`NumberError::NonFiniteResult`] if the libm result is non-finite.
    pub fn sin(self) -> Result<Self, NumberError> {
        Self::new(self.0.sin())
    }

    /// Cosine (radians); returns [`NumberError::NonFiniteResult`] if the libm result is non-finite.
    pub fn cos(self) -> Result<Self, NumberError> {
        Self::new(self.0.cos())
    }

    /// Tangent (radians); returns [`NumberError::NonFiniteResult`] if the libm result is non-finite.
    pub fn tan(self) -> Result<Self, NumberError> {
        Self::new(self.0.tan())
    }

    /// Arcsine (radians); returns [`NumberError::DomainError`] outside `[-1, 1]`.
    pub fn asin(self) -> Result<Self, NumberError> {
        if !(-1.0..=1.0).contains(&self.0) {
            return Err(NumberError::DomainError);
        }
        Self::new(self.0.asin())
    }

    /// Arccosine (radians); returns [`NumberError::DomainError`] outside `[-1, 1]`.
    pub fn acos(self) -> Result<Self, NumberError> {
        if !(-1.0..=1.0).contains(&self.0) {
            return Err(NumberError::DomainError);
        }
        Self::new(self.0.acos())
    }

    /// Arctangent (radians); returns [`NumberError::NonFiniteResult`] if the libm result is non-finite.
    pub fn atan(self) -> Result<Self, NumberError> {
        Self::new(self.0.atan())
    }

    /// Four-quadrant arctangent `atan2(self, x)` (radians); returns
    /// [`NumberError::NonFiniteResult`] if the libm result is non-finite.
    pub fn atan2(self, x: Self) -> Result<Self, NumberError> {
        Self::new(self.0.atan2(x.0))
    }

    /// Exponential `e^self`; returns [`NumberError::NonFiniteResult`] on overflow (`self > ~709.78`).
    pub fn exp(self) -> Result<Self, NumberError> {
        Self::new(self.0.exp())
    }

    /// Natural logarithm; returns [`NumberError::DomainError`] when `self <= 0`.
    pub fn ln(self) -> Result<Self, NumberError> {
        if self.0 <= 0.0 {
            return Err(NumberError::DomainError);
        }
        Self::new(self.0.ln())
    }

    /// Base-10 logarithm; returns [`NumberError::DomainError`] when `self <= 0`.
    pub fn log10(self) -> Result<Self, NumberError> {
        if self.0 <= 0.0 {
            return Err(NumberError::DomainError);
        }
        Self::new(self.0.log10())
    }

    /// Base-2 logarithm; returns [`NumberError::DomainError`] when `self <= 0`.
    pub fn log2(self) -> Result<Self, NumberError> {
        if self.0 <= 0.0 {
            return Err(NumberError::DomainError);
        }
        Self::new(self.0.log2())
    }

    /// Square root; returns [`NumberError::DomainError`] when `self < 0`.
    pub fn sqrt(self) -> Result<Self, NumberError> {
        if self.0 < 0.0 {
            return Err(NumberError::DomainError);
        }
        Self::new(self.0.sqrt())
    }

    /// Real power `self^exp`.
    ///
    /// Returns [`NumberError::DomainError`] for negative base with non-integer exponent,
    /// [`NumberError::DivisionByZero`] for `0^neg`, and [`NumberError::NonFiniteResult`] on overflow.
    pub fn powf(self, exp: Self) -> Result<Self, NumberError> {
        if self.0 < 0.0 && exp.0.fract() != 0.0 {
            return Err(NumberError::DomainError);
        }
        if self.0 == 0.0 && exp.0 < 0.0 {
            return Err(NumberError::DivisionByZero);
        }
        Self::new(self.0.powf(exp.0))
    }

    /// Euler Gamma function `Γ(self)` via Lanczos (`g = 7, n = 9`) and Euler reflection.
    ///
    /// Returns [`NumberError::DomainError`] at non-positive integer poles (`0, -1, -2, ...`) and
    /// [`NumberError::NonFiniteResult`] when `Γ(self)` exceeds `f64::MAX`.
    pub fn gamma(self) -> Result<Self, NumberError> {
        let x = self.0;
        if x <= 0.0 && x.fract() == 0.0 {
            return Err(NumberError::DomainError);
        }
        // Small positive integer factorials are exact in IEEE-754 f64 up to 22! (x = 23).
        if x > 0.0 && x <= 23.0 && x.fract() == 0.0 {
            let n = (x as u32) - 1;
            let mut fact = 1.0_f64;
            for k in 2..=n {
                fact *= f64::from(k);
            }
            return Self::new(fact);
        }
        if x < 0.5 {
            // Range-reduce `sin(π * x)` around the nearest integer to preserve precision near
            // negative integers and small negative inputs.
            let nearest = x.round();
            let dist = x - nearest;
            let is_even = (nearest * 0.5).fract() == 0.0;
            let raw_sin = (PI * dist).sin();
            let sin_pi_x = if is_even { raw_sin } else { -raw_sin };
            let lg = lgamma_lanczos(1.0 - x);
            let mag = ((PI / sin_pi_x.abs()).ln() - lg).exp();
            let signed = if sin_pi_x < 0.0 { -mag } else { mag };
            return Self::new(signed);
        }
        Self::new(lgamma_lanczos(x).exp())
    }
}

fn lgamma_lanczos(z: f64) -> f64 {
    let zm1 = z - 1.0;
    let mut sum = LANCZOS_P[0];
    for (idx, &coeff) in LANCZOS_P.iter().enumerate().skip(1) {
        sum += coeff / (zm1 + (idx as f64));
    }
    let t = zm1 + LANCZOS_G + 0.5;
    0.5 * (2.0 * PI).ln() + (zm1 + 0.5) * t.ln() - t + sum.ln()
}

impl PartialEq for FiniteF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for FiniteF64 {}

impl Hash for FiniteF64 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

impl Ord for FiniteF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl PartialOrd for FiniteF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for FiniteF64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
