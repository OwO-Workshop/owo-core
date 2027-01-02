//! Pure compute engine: `DimVec` units, affine temperature, offline FX triangulation, bounded 1D
//! vectors, statistics, pure non-recursive user functions, and finite pole-guarded chart samplers
//! (`COMP-INV-01`..`COMP-INV-08`, `PROG-099`, `PROG-102`).

pub mod budget;
pub mod funcs;
pub mod fx;
pub mod plot;
pub mod stats;
pub mod units;
pub mod vector;

use std::fmt;
use std::sync::Arc;

use thiserror::Error;

use crate::core::number::{Dec128, NumberError, Scalar, MAX_SCALE};

pub use budget::{EvalBudget, MemoryBudget, MemoryBudgetKind, StepBudget};
pub use funcs::{ComputeEnv, ComputeTabResult, ExprTree, FnRegistry, UserFn, MAX_FN_CALL_DEPTH};
pub use fx::{CurrencyCode, FxDirective, FxTable};
pub use plot::{
    HistBinDto, HistChartDto, HistSummaryDto, PlotChartDto, PlotPoint, PlotSegment, SparklineDto,
    MAX_HIST_BINS, MAX_PLOT_SAMPLES, MAX_SPARKLINE_BUCKETS,
};
pub use units::{DimVec, Quantity, TempKind, Unit, UnitContext};
pub use vector::Vector;

/// Exact powers of 10 fitting comfortably in `i128` (`10^0..=10^18`).
const POW10_I128: [i128; 19] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
];

/// Exact powers of 10 fitting in `u64` (`10^0..=10^9`) for base-`10^9` hardware division.
const POW10_U64: [u64; 10] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
];

/// Exact powers of 5 (`5^0..=5^12`).
const POW5_I128: [i128; 13] = [
    1,
    5,
    25,
    125,
    625,
    3_125,
    15_625,
    78_125,
    390_625,
    1_953_125,
    9_765_625,
    48_828_125,
    244_140_625,
];

// shortcut: duplicated Dec128 fast paths in compute::mod because core/number is frozen in this wave, fold into Dec128::checked_* in Wave 4

/// Pre-strips trailing base-10 zeros in hardware 64-bit arithmetic before invoking
/// [`Dec128::from_parts`] (avoids software 128-bit `__modti3`/`__divti3` loops on ARM64).
#[inline]
pub(crate) fn fast_dec_from_parts(m: i128, mut scale: u8) -> Result<Dec128, NumberError> {
    if scale > MAX_SCALE {
        return Err(NumberError::Overflow);
    }
    if m == 0 {
        return Ok(Dec128::zero());
    }
    if scale == 0 {
        return Ok(Dec128::from_i128(m));
    }
    if let Ok(mut m64) = i64::try_from(m) {
        while scale > 0 && m64 % 10 == 0 {
            m64 /= 10;
            scale -= 1;
        }
        return if scale == 0 {
            Ok(Dec128::from_i128(i128::from(m64)))
        } else {
            Dec128::from_parts(i128::from(m64), scale)
        };
    }
    Dec128::from_parts(m, scale)
}

#[inline]
fn fast_dec_add(a: Dec128, b: Dec128) -> Result<Dec128, NumberError> {
    if a.is_zero() {
        return Ok(b);
    }
    if b.is_zero() {
        return Ok(a);
    }
    let sa = a.scale();
    let sb = b.scale();
    if sa == sb {
        if let Some(m) = a.mantissa().checked_add(b.mantissa()) {
            return fast_dec_from_parts(m, sa);
        }
    } else if sa > sb {
        let diff = usize::from(sa - sb);
        if let Some(&f) = POW10_I128.get(diff) {
            if let Some(bm) = b.mantissa().checked_mul(f) {
                if let Some(m) = a.mantissa().checked_add(bm) {
                    return fast_dec_from_parts(m, sa);
                }
            }
        }
    } else {
        let diff = usize::from(sb - sa);
        if let Some(&f) = POW10_I128.get(diff) {
            if let Some(am) = a.mantissa().checked_mul(f) {
                if let Some(m) = am.checked_add(b.mantissa()) {
                    return fast_dec_from_parts(m, sb);
                }
            }
        }
    }
    a.checked_add(b)
}

#[inline]
fn fast_dec_sub(a: Dec128, b: Dec128) -> Result<Dec128, NumberError> {
    if b.is_zero() {
        return Ok(a);
    }
    let sa = a.scale();
    let sb = b.scale();
    if sa == sb {
        if let Some(m) = a.mantissa().checked_sub(b.mantissa()) {
            return fast_dec_from_parts(m, sa);
        }
    } else if sa > sb {
        let diff = usize::from(sa - sb);
        if let Some(&f) = POW10_I128.get(diff) {
            if let Some(bm) = b.mantissa().checked_mul(f) {
                if let Some(m) = a.mantissa().checked_sub(bm) {
                    return fast_dec_from_parts(m, sa);
                }
            }
        }
    } else {
        let diff = usize::from(sb - sa);
        if let Some(&f) = POW10_I128.get(diff) {
            if let Some(am) = a.mantissa().checked_mul(f) {
                if let Some(m) = am.checked_sub(b.mantissa()) {
                    return fast_dec_from_parts(m, sb);
                }
            }
        }
    }
    a.checked_sub(b)
}

/// Exact `i128` fast path for `Dec128::checked_mul` (bit-identical; falls back to `U256` on overflow).
#[inline]
pub(crate) fn fast_dec_mul(a: Dec128, b: Dec128) -> Result<Dec128, NumberError> {
    if a.is_zero() || b.is_zero() {
        return Ok(Dec128::zero());
    }
    if a == Dec128::one() {
        return Ok(b);
    }
    if b == Dec128::one() {
        return Ok(a);
    }
    let scale = a.scale() + b.scale();
    if scale <= MAX_SCALE {
        if let Some(m) = a.mantissa().checked_mul(b.mantissa()) {
            return fast_dec_from_parts(m, scale);
        }
    }
    a.checked_mul(b)
}

/// Exact `i64`/`i128` fast path for `Dec128::checked_div` covering exact quotients and terminating
/// `2^p * 5^q * 10^r` divisors (bit-identical; falls back to `U256` division otherwise).
#[inline]
pub(crate) fn fast_dec_div(a: Dec128, b: Dec128) -> Result<Dec128, NumberError> {
    let bm = b.mantissa();
    if bm == 0 {
        return Err(NumberError::DivisionByZero);
    }
    let am = a.mantissa();
    if am == 0 {
        return Ok(Dec128::zero());
    }
    let sa = a.scale();
    let sb = b.scale();
    if bm == 1 && sb == 0 {
        return Ok(a);
    }
    // 64-bit hardware `sdiv` fast path avoids software `__modti3`/`__divti3` on ARM64.
    let exact_q = if let (Ok(am64), Ok(bm64)) = (i64::try_from(am), i64::try_from(bm)) {
        if !(am64 == i64::MIN && bm64 == -1) && am64 % bm64 == 0 {
            Some(i128::from(am64 / bm64))
        } else {
            None
        }
    } else if !(am == i128::MIN && bm == -1) && am % bm == 0 {
        Some(am / bm)
    } else {
        None
    };
    if let Some(q) = exact_q {
        if sa >= sb {
            return fast_dec_from_parts(q, sa - sb);
        }
        let grow = usize::from(sb - sa);
        if let Some(&f) = POW10_I128.get(grow) {
            if let Some(scaled) = q.checked_mul(f) {
                return Ok(Dec128::from_i128(scaled));
            }
        }
    }
    // Terminating decimal divisor `|bm| == 2^p * 5^q * 10^r` (`<= 10^15`, pure 64-bit hardware math).
    if bm != i128::MIN {
        let neg = bm < 0;
        let mag128 = bm.unsigned_abs();
        if mag128 <= 1_000_000_000_000_000 {
            let mut mag = mag128 as u64;
            let mut pow10: i32 = 0;
            while mag.is_multiple_of(10) {
                mag /= 10;
                pow10 += 1;
            }
            let p2 = mag.trailing_zeros();
            mag >>= p2;
            let mut p5: u32 = 0;
            while mag.is_multiple_of(5) {
                mag /= 5;
                p5 += 1;
            }
            if mag == 1 && p2 <= 12 && p5 <= 12 {
                let factor = if p2 > 0 {
                    POW5_I128[p2 as usize]
                } else {
                    1i128 << p5
                };
                let net_scale = i32::from(sa) + pow10 + (p2 as i32) + (p5 as i32) - i32::from(sb);
                if let Some(mut m) = am.checked_mul(factor) {
                    if neg {
                        if let Some(nm) = m.checked_neg() {
                            m = nm;
                        } else {
                            return a.checked_div(b);
                        }
                    }
                    if net_scale >= 0 && net_scale <= i32::from(MAX_SCALE) {
                        return fast_dec_from_parts(m, net_scale as u8);
                    } else if net_scale < 0 {
                        let grow = net_scale.unsigned_abs() as usize;
                        if let Some(&f) = POW10_I128.get(grow) {
                            if let Some(scaled) = m.checked_mul(f) {
                                return Ok(Dec128::from_i128(scaled));
                            }
                        }
                    }
                }
            }
        }
    }
    // Base-10^9 hardware `u64` long division for non-terminating quotients with `|am| <= u64::MAX`
    // and `|bm| <= 10^9` (avoids 256-bit software restoring division on ARM64; bit-identical to
    // `Dec128::checked_div` whenever the 28-dp rounded quotient fits in `i128`).
    let a_mag = am.unsigned_abs();
    let d_mag = bm.unsigned_abs();
    if a_mag <= u128::from(u64::MAX) && d_mag <= 1_000_000_000 {
        let neg = (am < 0) ^ (bm < 0);
        let max_mag: u128 = if neg {
            (i128::MAX as u128) + 1
        } else {
            i128::MAX as u128
        };
        let a0 = a_mag as u64;
        let d = d_mag as u64;
        let shift = i32::from(MAX_SCALE) + i32::from(sb) - i32::from(sa);
        if shift >= 0 {
            let mut q = u128::from(a0 / d);
            let mut r = a0 % d;
            let mut rem_digits = shift as u32;
            let mut overflowed = false;
            while rem_digits > 0 && r != 0 {
                let chunk = rem_digits.min(9);
                let p = POW10_U64[chunk as usize];
                let num = r * p;
                let dq = num / d;
                r = num % d;
                match q.checked_mul(u128::from(p)).and_then(|v| v.checked_add(u128::from(dq))) {
                    Some(v) => q = v,
                    None => {
                        overflowed = true;
                        break;
                    }
                }
                rem_digits -= chunk;
            }
            if !overflowed {
                let scale: Option<u8> = if r == 0 && rem_digits > 0 {
                    if rem_digits <= u32::from(MAX_SCALE) {
                        Some(MAX_SCALE - (rem_digits as u8))
                    } else {
                        let grow = (rem_digits - u32::from(MAX_SCALE)) as usize;
                        POW10_I128
                            .get(grow)
                            .and_then(|&f| q.checked_mul(f as u128))
                            .map(|scaled| {
                                q = scaled;
                                0u8
                            })
                    }
                } else {
                    if r != 0 {
                        let twice_r = r * 2;
                        if twice_r > d || (twice_r == d && (q & 1) == 1) {
                            match q.checked_add(1) {
                                Some(v) => q = v,
                                None => overflowed = true,
                            }
                        }
                    }
                    Some(MAX_SCALE)
                };
                if !overflowed && q <= max_mag {
                    if let Some(final_scale) = scale {
                        let signed_q = if neg {
                            if q == (i128::MAX as u128) + 1 {
                                i128::MIN
                            } else {
                                -(q as i128)
                            }
                        } else {
                            q as i128
                        };
                        return fast_dec_from_parts(signed_q, final_scale);
                    }
                }
            }
        }
    }
    a.checked_div(b)
}

#[inline]
fn fast_dec_pow_u32(base: Dec128, orig_exp: u32) -> Result<Dec128, NumberError> {
    if orig_exp == 0 {
        return Ok(Dec128::one());
    }
    if orig_exp == 1 {
        return Ok(base);
    }
    if u32::from(base.scale()).saturating_mul(orig_exp) <= u32::from(MAX_SCALE) {
        let mut exp = orig_exp;
        let mut acc = Dec128::one();
        let mut b = base;
        let mut ok = true;
        while exp > 0 {
            if (exp & 1) == 1 {
                let s = acc.scale() + b.scale();
                if s <= MAX_SCALE {
                    if let Some(m) = acc.mantissa().checked_mul(b.mantissa()) {
                        acc = fast_dec_from_parts(m, s)?;
                    } else {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            }
            exp >>= 1;
            if exp > 0 {
                let s = b.scale() + b.scale();
                if s <= MAX_SCALE {
                    if let Some(m) = b.mantissa().checked_mul(b.mantissa()) {
                        b = fast_dec_from_parts(m, s)?;
                    } else {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return Ok(acc);
        }
    }
    let exp_i32 = i32::try_from(orig_exp).map_err(|_| NumberError::Overflow)?;
    base.checked_pow_i32(exp_i32)
}

/// Exact fast path for [`Scalar::checked_add`].
#[inline]
pub(crate) fn fast_scalar_add(a: Scalar, b: Scalar) -> Result<Scalar, NumberError> {
    match (a, b) {
        (Scalar::Dec(x), Scalar::Dec(y)) => Ok(Scalar::Dec(fast_dec_add(x, y)?)),
        _ => a.checked_add(b),
    }
}

/// Exact fast path for [`Scalar::checked_sub`].
#[inline]
pub(crate) fn fast_scalar_sub(a: Scalar, b: Scalar) -> Result<Scalar, NumberError> {
    match (a, b) {
        (Scalar::Dec(x), Scalar::Dec(y)) => Ok(Scalar::Dec(fast_dec_sub(x, y)?)),
        _ => a.checked_sub(b),
    }
}

/// Exact fast path for [`Scalar::checked_mul`].
#[inline]
pub(crate) fn fast_scalar_mul(a: Scalar, b: Scalar) -> Result<Scalar, NumberError> {
    match (a, b) {
        (Scalar::Dec(x), Scalar::Dec(y)) => Ok(Scalar::Dec(fast_dec_mul(x, y)?)),
        _ => a.checked_mul(b),
    }
}

/// Exact fast path for [`Scalar::checked_div`].
#[inline]
pub(crate) fn fast_scalar_div(a: Scalar, b: Scalar) -> Result<Scalar, NumberError> {
    match (a, b) {
        (Scalar::Dec(x), Scalar::Dec(y)) => Ok(Scalar::Dec(fast_dec_div(x, y)?)),
        _ => a.checked_div(b),
    }
}

/// Exact fast path for [`Scalar::checked_pow`].
#[inline]
pub(crate) fn fast_scalar_pow(a: Scalar, b: Scalar) -> Result<Scalar, NumberError> {
    if let (Scalar::Dec(base), Scalar::Dec(exp)) = (a, b) {
        if let Some(e) = exp.to_i128_exact() {
            if (0..=16).contains(&e) {
                return Ok(Scalar::Dec(fast_dec_pow_u32(base, e as u32)?));
            }
        }
    }
    a.checked_pow(b)
}

/// Typed fail-closed errors returned by pure compute operations (`CALC-INV-04`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ComputeError {
    /// Underlying exact decimal, integer, radix, or finite-float arithmetic error.
    #[error(transparent)]
    Number(#[from] NumberError),

    /// Dimensional incompatibility or illegal affine temperature operation (`COMP-INV-01`, `COMP-INV-02`).
    #[error("unit mismatch: {reason}")]
    UnitMismatch {
        /// Human-readable explanation of the incompatible dimensions or temperature operation.
        reason: String,
    },

    /// Unrecognized unit symbol or currency token.
    #[error("unknown unit '{symbol}'")]
    UnknownUnit {
        /// Raw symbol token that failed unit lookup.
        symbol: String,
    },

    /// Dimensional exponent exceeded signed 8-bit bounds (`-128..=127`).
    #[error("dimension exponent overflow")]
    DimensionOverflow,

    /// Currency conversion requested without an offline FX rate (`COMP-INV-03`).
    #[error("missing offline FX rate for {from} -> {to}")]
    MissingFxRate {
        /// Source currency code.
        from: CurrencyCode,
        /// Target currency code.
        to: CurrencyCode,
    },

    /// Offline FX rate was `<= 0` or violated pivot identity (`COMP-INV-03`).
    #[error("invalid FX rate for {currency}: must be strictly positive")]
    InvalidFxRate {
        /// Currency code whose rate failed validation.
        currency: CurrencyCode,
    },

    /// Vector allocation exceeded `10k` / `100k` / `500k` ceiling or failed `try_reserve_exact` (`COMP-INV-04`).
    #[error("memory budget exceeded ({kind:?}): requested {requested}, used {used}, limit {limit}")]
    MemoryBudgetExceeded {
        /// Which memory cap rejected the allocation.
        kind: MemoryBudgetKind,
        /// Number of elements requested.
        requested: usize,
        /// Elements already committed under the violated cap.
        used: usize,
        /// Hard ceiling enforced for `kind`.
        limit: usize,
    },

    /// Evaluation step budget (`MAX_EVAL_STEPS_PER_TAB = 50_000`) exhausted (`COMP-INV-05`).
    #[error("step budget exceeded: requested {requested}, used {used}, max {max_steps}")]
    StepBudgetExceeded {
        /// Step cost of the rejected operation.
        requested: usize,
        /// Steps already consumed before this operation.
        used: usize,
        /// Per-tab maximum step ceiling.
        max_steps: usize,
    },

    /// Elementwise operation received vectors of differing lengths.
    #[error("vector length mismatch: {lhs} vs {rhs}")]
    VectorLengthMismatch {
        /// Left-hand vector length.
        lhs: usize,
        /// Right-hand vector length.
        rhs: usize,
    },

    /// Statistical or chart operation required at least one vector element.
    #[error("empty vector is invalid for '{op}'")]
    EmptyVector {
        /// Name of the statistical or chart operation that rejected an empty vector.
        op: &'static str,
    },

    /// Pure user function attempted direct or mutual recursion (`COMP-INV-06`).
    #[error("recursion is not allowed in pure function '{fn_name}'")]
    RecursionNotAllowed {
        /// Name of the user function involved in a direct or mutual call cycle.
        fn_name: String,
    },

    /// User function call chain exceeded [`MAX_FN_CALL_DEPTH`] (`COMP-INV-06`).
    #[error("function call depth exceeded maximum ({max_depth})")]
    CallDepthExceeded {
        /// Maximum permitted static and runtime call depth.
        max_depth: usize,
    },

    /// Function invoked with wrong argument count.
    #[error("function '{name}' expected {expected} argument(s), got {got}")]
    ArityMismatch {
        /// Function name invoked.
        name: String,
        /// Required parameter count.
        expected: usize,
        /// Actual argument count supplied.
        got: usize,
    },

    /// Call referenced an undefined built-in or user function.
    #[error("unknown function '{name}'")]
    UnknownFunction {
        /// Unrecognized function identifier.
        name: String,
    },

    /// Expression referenced an unbound variable or missing `prev`.
    #[error("undefined variable '{name}'")]
    UndefinedVariable {
        /// Unbound variable identifier.
        name: String,
    },

    /// Expression nesting exceeded [`crate::core::limits::MAX_EXPR_DEPTH`].
    #[error("expression nesting exceeded maximum ({max_depth})")]
    ExprDepthExceeded {
        /// Maximum permitted nesting depth.
        max_depth: usize,
    },

    /// Syntactically invalid compute expression or directive.
    #[error("invalid expression: {message}")]
    Parse {
        /// Human-readable syntax diagnostic.
        message: String,
    },

    /// Operation argument fell outside its valid mathematical or chart domain.
    #[error("domain error: {message}")]
    DomainError {
        /// Human-readable domain violation detail.
        message: String,
    },

    /// Operation received a value variant incompatible with its expected type.
    #[error("type mismatch: expected {expected}, got {got}")]
    TypeMismatch {
        /// Expected value kind label.
        expected: &'static str,
        /// Actual value kind label supplied.
        got: &'static str,
    },
}

/// Unified pure computed value produced by OwO Calc's compute engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// Scalar numeric quantity (exact decimal, programmer integer, or finite float + [`Unit`]).
    Scalar(Quantity),
    /// Bounded homogeneous-unit 1D vector (`O(1)` shared clone via `Arc`).
    Vector(Arc<Vector>),
    /// Bounded pole-segmented 2D plot DTO (`<= 256` finite samples).
    Plot(Box<PlotChartDto>),
    /// Bounded histogram DTO (`1..=64` bins + summary stats).
    Hist(Box<HistChartDto>),
    /// Bounded inline sparkline DTO (`<= 64` finite buckets).
    Sparkline(Box<SparklineDto>),
}

impl Value {
    /// Human-readable variant label used in [`ComputeError::TypeMismatch`] diagnostics.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Scalar(_) => "scalar",
            Self::Vector(_) => "vector",
            Self::Plot(_) => "plot",
            Self::Hist(_) => "hist",
            Self::Sparkline(_) => "sparkline",
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scalar(q) => q.fmt(f),
            Self::Vector(v) => v.fmt(f),
            Self::Plot(p) => write!(
                f,
                "plot({} pts, {} segs)",
                p.total_points,
                p.segments.len()
            ),
            Self::Hist(h) => write!(f, "hist({} bins, n={})", h.bins.len(), h.summary.count),
            Self::Sparkline(s) => write!(f, "sparkline({} buckets)", s.buckets.len()),
        }
    }
}

#[cfg(test)]
mod fast_dec_parity_tests {
    use super::*;

    fn next_u64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    #[test]
    fn fast_dec_ops_match_dec128_bit_for_bit() -> Result<(), NumberError> {
        let edges: [Dec128; 16] = [
            Dec128::zero(),
            Dec128::one(),
            Dec128::from_i128(-1),
            Dec128::from_i128(i128::from(i64::MIN)),
            Dec128::from_i128(i128::from(i64::MAX)),
            Dec128::from_i128(i128::MIN),
            Dec128::from_i128(i128::MAX),
            Dec128::from_parts(1, 28)?,
            Dec128::from_parts(-1, 28)?,
            Dec128::from_parts(125, 3)?,
            Dec128::from_parts(-625, 4)?,
            Dec128::from_parts(1_000_000_000_000_000, 12)?,
            Dec128::from_parts(3, 0)?,
            Dec128::from_parts(18, 0)?,
            Dec128::from_parts(92, 2)?,
            Dec128::from_parts(10_000_000_000_000_000_000, 18)?,
        ];

        for (num, den) in [
            ("500", "18"),
            ("7900", "92"),
            ("10", "15"),
            ("1", "3"),
            ("-1", "3"),
            ("1", "7"),
            ("22", "7"),
            ("10000000000", "3"),
            ("20000000000", "3"),
            ("17014118346", "1"),
            ("1", "999999999"),
            ("100", "0.92"),
            ("0.0000000000000000000000000001", "3"),
        ] {
            let a = Dec128::parse(num)?;
            let b = Dec128::parse(den)?;
            assert_eq!(fast_dec_div(a, b), a.checked_div(b), "div({num}, {den})");
            assert_eq!(fast_dec_div(b, a), b.checked_div(a), "div({den}, {num})");
        }

        assert_eq!(
            fast_dec_from_parts(123, MAX_SCALE + 1),
            Dec128::from_parts(123, MAX_SCALE + 1)
        );
        assert_eq!(
            fast_dec_pow_u32(Dec128::from_i128(2), u32::MAX),
            Err(NumberError::Overflow)
        );

        for &a in &edges {
            for &b in &edges {
                assert_eq!(fast_dec_add(a, b), a.checked_add(b), "add({a}, {b})");
                assert_eq!(fast_dec_sub(a, b), a.checked_sub(b), "sub({a}, {b})");
                assert_eq!(fast_dec_mul(a, b), a.checked_mul(b), "mul({a}, {b})");
                assert_eq!(fast_dec_div(a, b), a.checked_div(b), "div({a}, {b})");
            }
            for exp in 0..=16u32 {
                assert_eq!(
                    fast_dec_pow_u32(a, exp),
                    a.checked_pow_i32(exp as i32),
                    "pow({a}, {exp})"
                );
            }
        }

        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..1_500 {
            let ma_raw = next_u64(&mut seed) as i64;
            let mb_raw = next_u64(&mut seed) as i64;
            let sa = (next_u64(&mut seed) % 29) as u8;
            let sb = (next_u64(&mut seed) % 29) as u8;
            let ma = if next_u64(&mut seed) & 3 == 0 {
                i128::from(ma_raw) * i128::from((next_u64(&mut seed) % 1_000_000) as i64)
            } else {
                i128::from(ma_raw)
            };
            let mb = if next_u64(&mut seed) & 3 == 0 {
                i128::from(mb_raw) % 10_000
            } else {
                i128::from(mb_raw)
            };
            let a = fast_dec_from_parts(ma, sa)?;
            let b = fast_dec_from_parts(mb, sb)?;
            assert_eq!(a, Dec128::from_parts(ma, sa)?);
            assert_eq!(b, Dec128::from_parts(mb, sb)?);
            assert_eq!(fast_dec_add(a, b), a.checked_add(b));
            assert_eq!(fast_dec_sub(a, b), a.checked_sub(b));
            assert_eq!(fast_dec_mul(a, b), a.checked_mul(b));
            assert_eq!(fast_dec_div(a, b), a.checked_div(b));
            let exp = (next_u64(&mut seed) % 17) as u32;
            assert_eq!(fast_dec_pow_u32(a, exp), a.checked_pow_i32(exp as i32));
        }
        Ok(())
    }
}
