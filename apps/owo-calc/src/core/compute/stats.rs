//! Budget-gated 1D vector statistics (`COMP-INV-04`, `COMP-INV-05`, `PROG-102`).
//!
//! Linear aggregations (`sum`, `mean`, `min`, `max`, `var`, `stdev`) charge `O(n)` steps before
//! executing; order-statistic operations (`sort`, `median`, `percentile`, `p50`, `p90`, `p95`,
//! `p99`) charge `O(n log n)` (`n * ceil_log2(n)`) steps BEFORE allocating scratch sort buffers.

use crate::core::number::{Dec128, FiniteF64, NumberError, RadixHint, Scalar};

use super::budget::EvalBudget;
use super::units::{Quantity, Unit};
use super::vector::Vector;
use super::{
    fast_dec_from_parts, fast_scalar_add, fast_scalar_div, fast_scalar_mul, fast_scalar_sub,
    ComputeError, POW10_I128,
};

/// Returns the element count of `vec` as an exact dimensionless integer (`O(1)` step cost).
pub fn count(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    budget.steps.charge_one()?;
    Ok(Quantity::scalar(Scalar::Int(
        vec.len() as i128,
        RadixHint::Dec,
    )))
}

/// Sums every element in `vec` (`O(n)` step cost).
///
/// Rejects offset affine temperatures (`°C`, `°F`) with [`ComputeError::UnitMismatch`].
pub fn sum(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    if vec.is_offset_temperature() {
        return Err(ComputeError::UnitMismatch {
            reason: format!(
                "cannot sum absolute temperature vector in '{}'; convert to Δ°C/Δ°F/K",
                vec.unit().symbol()
            ),
        });
    }
    budget.steps.charge_linear(vec.len())?;
    let acc = sum_scalars(vec.elements())?;
    Ok(Quantity::new(acc, vec.unit()))
}

/// Returns the minimum element in `vec` (`O(n)` step cost), preserving its [`Unit`].
pub fn min(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: "min" });
    }
    budget.steps.charge_linear(vec.len())?;
    let best = extrema_element(vec.elements(), true)?;
    Ok(Quantity::new(best, vec.unit()))
}

/// Returns the maximum element in `vec` (`O(n)` step cost), preserving its [`Unit`].
pub fn max(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: "max" });
    }
    budget.steps.charge_linear(vec.len())?;
    let best = extrema_element(vec.elements(), false)?;
    Ok(Quantity::new(best, vec.unit()))
}

/// Computes the arithmetic mean of `vec` (`O(n)` step cost), preserving its [`Unit`].
///
/// For offset affine temperatures (`°C`, `°F`), computes the affine-invariant mean
/// `x0 + sum(x_i - x0) / n` cleanly.
pub fn mean(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: "mean" });
    }
    budget.steps.charge_linear(vec.len())?;
    let avg = mean_unchecked(vec.elements(), vec.is_offset_temperature())?;
    Ok(Quantity::new(avg, vec.unit()))
}

/// Computes the population variance (`ddof = 0`, `O(n)` step cost).
///
/// Output unit is `(vec.unit)^2` (or `(Δ°C)^2` / `(Δ°F)^2` for offset temperatures; scaled
/// dimensionless ratios like `%`/`bps` fold `scale^2` into bare dimensionless [`Unit::NONE`]).
pub fn var(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    variance_with_ddof(vec, 0, "var", budget)
}

/// Computes the sample variance (`ddof = 1`, requires `len >= 2`, `O(n)` step cost).
pub fn var_sample(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    variance_with_ddof(vec, 1, "var_sample", budget)
}

/// Computes the population standard deviation (`ddof = 0`, `O(n)` step cost).
///
/// Output unit preserves `vec.unit()` (including `%`/`bps`, or the matching delta unit for offset
/// temperatures).
pub fn stdev(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    stdev_with_ddof(vec, 0, "stdev", budget)
}

/// Computes the sample standard deviation (`ddof = 1`, requires `len >= 2`, `O(n)` step cost).
pub fn stdev_sample(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    stdev_with_ddof(vec, 1, "stdev_sample", budget)
}

/// Returns a new sorted ascending [`Vector`], charging `O(n log n)` steps and checking memory
/// BEFORE allocating or mutating counters (sorts in place with a single allocation).
pub fn sort(vec: &Vector, budget: &mut EvalBudget) -> Result<Vector, ComputeError> {
    let len = vec.len();
    budget.memory.check_allocate(len)?;
    budget.steps.charge_nlogn(len)?;
    let mut out = budget.memory.reserve_scratch_vec(len)?;

    if has_any_float(vec.elements()) {
        for &elem in vec.elements() {
            out.push(Scalar::Float(elem.to_finite_f64()?));
        }
        out.sort_by(|a, b| match (a, b) {
            (Scalar::Float(x), Scalar::Float(y)) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
    } else {
        for &elem in vec.elements() {
            out.push(Scalar::Dec(elem.to_dec128()?));
        }
        out.sort_by(|a, b| match (a, b) {
            (Scalar::Dec(x), Scalar::Dec(y)) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
    }

    budget.memory.commit_reserved(len)?;
    Ok(Vector::from_reserved(out, vec.unit()))
}

/// Computes the `p`-th percentile (`p in [0, 100]`, R-7 linear interpolation), charging
/// `O(n log n)` steps BEFORE allocating the ephemeral sort scratch buffer.
pub fn percentile(
    vec: &Vector,
    p: Dec128,
    budget: &mut EvalBudget,
) -> Result<Quantity, ComputeError> {
    if p < Dec128::zero() || p > Dec128::from_i128(100) {
        return Err(ComputeError::DomainError {
            message: format!("percentile must be in [0, 100], got {p}"),
        });
    }
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: "percentile" });
    }
    let len = vec.len();
    budget.steps.charge_nlogn(len)?;

    let last_idx = len - 1;
    let rank_dec = p
        .checked_mul(Dec128::from_i128(last_idx as i128))?
        .checked_div(Dec128::from_i128(100))?;
    let lo_dec = rank_dec.checked_sub(rank_dec.checked_rem(Dec128::one())?)?;
    let lo = usize::try_from(lo_dec.to_i128_exact().ok_or(NumberError::Overflow)?)
        .map_err(|_| NumberError::Overflow)?;
    let frac = rank_dec.checked_sub(lo_dec)?;
    let hi = if frac.is_zero() || lo >= last_idx {
        lo
    } else {
        lo + 1
    };

    let result = if has_any_float(vec.elements()) {
        let mut sorted: Vec<FiniteF64> = budget.memory.reserve_scratch_vec(len)?;
        for &elem in vec.elements() {
            sorted.push(elem.to_finite_f64()?);
        }
        sorted.sort();
        let a = sorted[lo];
        let b = sorted[hi];
        if lo == hi {
            Scalar::Float(a)
        } else {
            let t = frac.to_finite_f64()?;
            Scalar::Float(a.checked_add(b.checked_sub(a)?.checked_mul(t)?)?)
        }
    } else {
        let mut sorted: Vec<Dec128> = budget.memory.reserve_scratch_vec(len)?;
        for &elem in vec.elements() {
            sorted.push(elem.to_dec128()?);
        }
        sorted.sort();
        let a = sorted[lo];
        let b = sorted[hi];
        if lo == hi {
            Scalar::Dec(a)
        } else {
            Scalar::Dec(a.checked_add(b.checked_sub(a)?.checked_mul(frac)?)?)
        }
    };

    Ok(Quantity::new(result, vec.unit()))
}

/// Computes the 50th percentile (`median`), charging `O(n log n)` steps before sorting.
pub fn median(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    percentile(vec, Dec128::from_i128(50), budget)
}

/// Alias for [`median`] (50th percentile).
pub fn p50(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    percentile(vec, Dec128::from_i128(50), budget)
}

/// Computes the 90th percentile (`O(n log n)` step cost).
pub fn p90(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    percentile(vec, Dec128::from_i128(90), budget)
}

/// Computes the 95th percentile (`O(n log n)` step cost).
pub fn p95(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    percentile(vec, Dec128::from_i128(95), budget)
}

/// Computes the 99th percentile (`O(n log n)` step cost).
pub fn p99(vec: &Vector, budget: &mut EvalBudget) -> Result<Quantity, ComputeError> {
    percentile(vec, Dec128::from_i128(99), budget)
}

fn has_any_float(elems: &[Scalar]) -> bool {
    elems.iter().any(|s| matches!(s, Scalar::Float(_)))
}

fn extrema_element(elems: &[Scalar], want_min: bool) -> Result<Scalar, ComputeError> {
    if has_any_float(elems) {
        let mut best = elems[0].to_finite_f64()?;
        for &elem in elems.iter().skip(1) {
            let f = elem.to_finite_f64()?;
            if (want_min && f < best) || (!want_min && f > best) {
                best = f;
            }
        }
        Ok(Scalar::Float(best))
    } else {
        let mut best = elems[0].to_dec128()?;
        for &elem in elems.iter().skip(1) {
            let d = elem.to_dec128()?;
            if (want_min && d < best) || (!want_min && d > best) {
                best = d;
            }
        }
        Ok(Scalar::Dec(best))
    }
}

/// Accumulates `elems` with a single trailing-zero normalization at the end when all elements are
/// `Scalar::Dec` and stay within `i128` at their common scale (falls back to `fast_scalar_add`
/// cleanly on `Float`/`Int`/overflow).
fn sum_scalars(elems: &[Scalar]) -> Result<Scalar, ComputeError> {
    let mut acc_m: i128 = 0;
    let mut acc_s: u8 = 0;
    let mut idx = 0usize;
    while idx < elems.len() {
        let Scalar::Dec(d) = elems[idx] else {
            break;
        };
        if d.is_zero() {
            idx += 1;
            continue;
        }
        let ds = d.scale();
        let dm = d.mantissa();
        if ds == acc_s {
            let Some(next) = acc_m.checked_add(dm) else {
                break;
            };
            acc_m = next;
        } else if ds > acc_s {
            let Some(&f) = POW10_I128.get(usize::from(ds - acc_s)) else {
                break;
            };
            let Some(next) = acc_m.checked_mul(f).and_then(|v| v.checked_add(dm)) else {
                break;
            };
            acc_m = next;
            acc_s = ds;
        } else {
            let Some(&f) = POW10_I128.get(usize::from(acc_s - ds)) else {
                break;
            };
            let Some(next) = dm.checked_mul(f).and_then(|v| acc_m.checked_add(v)) else {
                break;
            };
            acc_m = next;
        }
        idx += 1;
    }
    let mut total = Scalar::Dec(fast_dec_from_parts(acc_m, acc_s)?);
    for &elem in &elems[idx..] {
        total = fast_scalar_add(total, elem)?;
    }
    Ok(total)
}

fn mean_unchecked(elems: &[Scalar], affine_anchor: bool) -> Result<Scalar, ComputeError> {
    let n = Scalar::Dec(Dec128::from_i128(elems.len() as i128));
    if affine_anchor {
        let base = elems[0];
        let mut offset_sum = Scalar::Dec(Dec128::zero());
        for &elem in elems.iter().skip(1) {
            offset_sum = fast_scalar_add(offset_sum, fast_scalar_sub(elem, base)?)?;
        }
        return Ok(fast_scalar_add(base, fast_scalar_div(offset_sum, n)?)?);
    }
    let total = sum_scalars(elems)?;
    Ok(fast_scalar_div(total, n)?)
}

fn raw_variance_scalar(
    vec: &Vector,
    ddof: usize,
    op_name: &'static str,
    budget: &mut EvalBudget,
) -> Result<Scalar, ComputeError> {
    if vec.is_empty() {
        return Err(ComputeError::EmptyVector { op: op_name });
    }
    if vec.len() <= ddof {
        return Err(ComputeError::DomainError {
            message: format!("{op_name} requires at least {} elements", ddof + 1),
        });
    }
    budget.steps.charge_linear(vec.len())?;
    let avg = mean_unchecked(vec.elements(), vec.is_offset_temperature())?;
    let mut sq_sum = Scalar::Dec(Dec128::zero());
    for &elem in vec.elements() {
        let d = fast_scalar_sub(elem, avg)?;
        sq_sum = fast_scalar_add(sq_sum, fast_scalar_mul(d, d)?)?;
    }
    let denom = Scalar::Dec(Dec128::from_i128((vec.len() - ddof) as i128));
    Ok(fast_scalar_div(sq_sum, denom)?)
}

fn variance_unit(unit: Unit) -> Result<Unit, ComputeError> {
    if unit.dim().is_dimensionless() {
        return Ok(Unit::NONE);
    }
    let linear = unit.to_delta_temp();
    let probe = Quantity::new(Scalar::Dec(Dec128::one()), linear);
    let sq = probe.checked_pow(&Quantity::dec(Dec128::from_i128(2)))?;
    Ok(sq.unit)
}

fn variance_with_ddof(
    vec: &Vector,
    ddof: usize,
    op_name: &'static str,
    budget: &mut EvalBudget,
) -> Result<Quantity, ComputeError> {
    let raw_var = raw_variance_scalar(vec, ddof, op_name, budget)?;
    let unit = vec.unit();
    if unit.dim().is_dimensionless() && !unit.is_bare_dimensionless() {
        return Quantity::new(raw_var, unit)
            .checked_mul(&Quantity::new(Scalar::Dec(Dec128::one()), unit));
    }
    let out_unit = variance_unit(unit)?;
    Ok(Quantity::new(raw_var, out_unit))
}

fn stdev_with_ddof(
    vec: &Vector,
    ddof: usize,
    op_name: &'static str,
    budget: &mut EvalBudget,
) -> Result<Quantity, ComputeError> {
    let raw_var = raw_variance_scalar(vec, ddof, op_name, budget)?;
    let root = raw_var.sqrt()?;
    Ok(Quantity::new(root, vec.unit().to_delta_temp()))
}
