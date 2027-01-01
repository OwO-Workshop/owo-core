//! Bounded homogeneous-unit 1D numeric vectors (`COMP-INV-04`, `COMP-INV-05`).
//!
//! Every allocation passes through [`EvalBudget`] (`10k` / `100k` / `500k` element ceilings via
//! `Vec::try_reserve_exact` + proportional `O(n)` step charges) before touching heap capacity.

use std::fmt;

use crate::core::number::{Dec128, FiniteF64, NumberError, Scalar};

use super::budget::{EvalBudget, MemoryBudgetKind};
use super::fx::FxTable;
use super::units::{Quantity, TempKind, Unit};
use super::{fast_scalar_add, fast_scalar_div, fast_scalar_mul, fast_scalar_sub, ComputeError};

/// Bounded 1D numeric vector whose elements all share a single [`Unit`].
///
/// Enforcing a single [`Unit`] per vector makes heterogeneous invalid vectors like `[5 m, 3 s]`
/// unrepresentable at construction time and keeps inner loops free of per-element unit checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vector {
    elements: Vec<Scalar>,
    unit: Unit,
}

impl Vector {
    /// Constructs a [`Vector`] from raw scalars sharing `unit`, reserving via `budget` first.
    pub fn from_scalars(
        values: &[Scalar],
        unit: Unit,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let len = values.len();
        budget.memory.check_allocate(len)?;
        budget.steps.charge_linear(len)?;
        let mut elements = budget.memory.reserve_vec(len)?;
        elements.extend_from_slice(values);
        Ok(Self { elements, unit })
    }

    /// Constructs a [`Vector`] from already-reserved storage (used internally by `stats::sort`).
    pub(crate) const fn from_reserved(elements: Vec<Scalar>, unit: Unit) -> Self {
        Self { elements, unit }
    }

    /// Constructs a homogeneous [`Vector`] from [`Quantity`] items, converting each element to the
    /// first element's unit (using `fx` for currencies) and failing closed on [`ComputeError::UnitMismatch`].
    pub fn from_quantities(
        items: &[Quantity],
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let len = items.len();
        budget.memory.check_allocate(len)?;
        let unit = items.first().map_or(Unit::NONE, |q| q.unit);
        for item in items.iter().skip(1) {
            if item.unit.dim() != unit.dim() {
                return Err(ComputeError::UnitMismatch {
                    reason: format!(
                        "heterogeneous vector element '{}' incompatible with '{}'",
                        item.unit.symbol(),
                        unit.symbol()
                    ),
                });
            }
        }
        let mut elements = budget.memory.reserve_scratch_vec(len)?;
        budget.steps.charge_linear(len)?;
        for item in items {
            let converted = item.convert_to(&unit, fx)?;
            elements.push(converted.value);
        }
        budget.memory.commit_reserved(len)?;
        Ok(Self { elements, unit })
    }

    /// Generates `count` evenly spaced values from `start` through `end` (inclusive endpoints).
    ///
    /// Checks memory ceilings BEFORE step charges and BEFORE calling `Vec::try_reserve_exact` so
    /// oversized requests (`count > 10_000` or tab/workbook OOM) fail closed with
    /// [`ComputeError::MemoryBudgetExceeded`] and zero allocation.
    pub fn linspace(
        start: Quantity,
        end: Quantity,
        count: usize,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        budget.memory.check_allocate(count)?;
        let end_conv = end.convert_to(&start.unit, fx)?;
        let mut elements = budget.memory.reserve_scratch_vec(count)?;
        budget.steps.charge_linear(count)?;

        if count == 0 {
            budget.memory.commit_reserved(0)?;
            return Ok(Self {
                elements,
                unit: start.unit,
            });
        }
        if count == 1 {
            elements.push(start.value);
            budget.memory.commit_reserved(1)?;
            return Ok(Self {
                elements,
                unit: start.unit,
            });
        }

        let delta = fast_scalar_sub(end_conv.value, start.value)?;
        let denom = Scalar::Dec(Dec128::from_i128((count - 1) as i128));
        elements.push(start.value);
        for i in 1..(count - 1) {
            let idx = Scalar::Dec(Dec128::from_i128(i as i128));
            // Symmetric `delta * i / (n - 1)` guarantees half-to-even rounding errors cancel across
            // `(i, n - 1 - i)` pairs so `sum(linspace(0, 1, 5000)) == 2500` exactly.
            let offset = fast_scalar_div(fast_scalar_mul(delta, idx)?, denom)?;
            elements.push(fast_scalar_add(start.value, offset)?);
        }
        elements.push(end_conv.value);
        budget.memory.commit_reserved(count)?;
        Ok(Self {
            elements,
            unit: start.unit,
        })
    }

    /// Generates an inclusive range `start..=end` with optional `step` (default `+1` when
    /// `end >= start`, `-1` when `end < start`), computing exact length before allocating.
    pub fn range_inclusive(
        start: Quantity,
        end: Quantity,
        step: Option<Quantity>,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let end_conv = end.convert_to(&start.unit, fx)?;
        let diff = end_conv.value.checked_sub(start.value)?;
        let step_val = match step {
            Some(s) => {
                if s.unit.dim().is_dimensionless() {
                    s.as_dimensionless_scalar()?
                } else if start.unit.temp_kind().is_offset_point() {
                    s.convert_to(&start.unit.to_delta_temp(), fx)?.value
                } else {
                    s.convert_to(&start.unit, fx)?.value
                }
            }
            None => {
                let cmp = cmp_scalar_pair(end_conv.value, start.value)?;
                if cmp == std::cmp::Ordering::Less {
                    Scalar::Dec(Dec128::from_i128(-1))
                } else {
                    Scalar::Dec(Dec128::one())
                }
            }
        };

        let zero = Scalar::Dec(Dec128::zero());
        let step_ord = cmp_scalar_pair(step_val, zero)?;
        if step_ord == std::cmp::Ordering::Equal {
            return Err(ComputeError::DomainError {
                message: "range step cannot be zero".to_owned(),
            });
        }
        let diff_ord = cmp_scalar_pair(diff, zero)?;
        if (diff_ord == std::cmp::Ordering::Greater && step_ord == std::cmp::Ordering::Less)
            || (diff_ord == std::cmp::Ordering::Less && step_ord == std::cmp::Ordering::Greater)
        {
            budget.steps.charge_one()?;
            return Ok(Self {
                elements: Vec::new(),
                unit: start.unit,
            });
        }

        let steps_count = compute_range_steps(diff, step_val, budget.memory.max_vector_len())?;
        let count = steps_count
            .checked_add(1)
            .ok_or(ComputeError::MemoryBudgetExceeded {
                kind: MemoryBudgetKind::VectorLength,
                requested: usize::MAX,
                used: 0,
                limit: budget.memory.max_vector_len(),
            })?;

        budget.memory.check_allocate(count)?;
        let mut elements = budget.memory.reserve_scratch_vec(count)?;
        budget.steps.charge_linear(count)?;
        for i in 0..count {
            let idx = Scalar::Dec(Dec128::from_i128(i as i128));
            elements.push(start.value.checked_add(step_val.checked_mul(idx)?)?);
        }
        budget.memory.commit_reserved(count)?;
        Ok(Self {
            elements,
            unit: start.unit,
        })
    }

    /// Number of elements in this vector.
    #[must_use]
    pub fn len(&self) -> usize {
        self.elements.len()
    }

    /// Returns `true` when the vector contains zero elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Shared dimensional [`Unit`] of every element in this vector.
    #[must_use]
    pub const fn unit(&self) -> Unit {
        self.unit
    }

    /// Raw scalar slice backing this vector.
    #[must_use]
    pub fn elements(&self) -> &[Scalar] {
        &self.elements
    }

    /// Returns the element at `idx` paired with this vector's unit.
    #[must_use]
    pub fn get(&self, idx: usize) -> Option<Quantity> {
        self.elements
            .get(idx)
            .copied()
            .map(|value| Quantity::new(value, self.unit))
    }

    fn map_elements<F>(
        &self,
        out_unit: Unit,
        budget: &mut EvalBudget,
        mut op: F,
    ) -> Result<Self, ComputeError>
    where
        F: FnMut(Scalar) -> Result<Scalar, ComputeError>,
    {
        let len = self.elements.len();
        budget.memory.check_allocate(len)?;
        let mut out = budget.memory.reserve_scratch_vec(len)?;
        budget.steps.charge_linear(len)?;
        for &a in &self.elements {
            out.push(op(a)?);
        }
        budget.memory.commit_reserved(len)?;
        Ok(Self {
            elements: out,
            unit: out_unit,
        })
    }

    fn zip_elements<F>(
        &self,
        rhs: &Self,
        out_unit: Unit,
        budget: &mut EvalBudget,
        mut op: F,
    ) -> Result<Self, ComputeError>
    where
        F: FnMut(Scalar, Scalar) -> Result<Scalar, ComputeError>,
    {
        check_same_len(self.len(), rhs.len())?;
        let len = self.elements.len();
        budget.memory.check_allocate(len)?;
        let mut out = budget.memory.reserve_scratch_vec(len)?;
        budget.steps.charge_linear(len)?;
        for (&a, &b) in self.elements.iter().zip(rhs.elements.iter()) {
            out.push(op(a, b)?);
        }
        budget.memory.commit_reserved(len)?;
        Ok(Self {
            elements: out,
            unit: out_unit,
        })
    }

    /// Converts every element in this vector to `target` unit.
    pub fn convert_to(
        &self,
        target: &Unit,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::zero()), self.unit);
        let _ = probe.convert_to(target, fx)?;
        self.map_elements(*target, budget, |a| {
            Ok(Quantity::new(a, self.unit).convert_to(target, fx)?.value)
        })
    }

    /// Elementwise unary negation (rejects offset temperatures `°C`/`°F`).
    pub fn neg(&self, budget: &mut EvalBudget) -> Result<Self, ComputeError> {
        let _ = Quantity::new(Scalar::Dec(Dec128::zero()), self.unit).checked_neg()?;
        self.map_elements(self.unit, budget, |a| Ok(a.checked_neg()?))
    }

    /// Elementwise vector + vector addition.
    pub fn add(
        &self,
        rhs: &Self,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        check_same_len(self.len(), rhs.len())?;
        let probe = Quantity::new(Scalar::Dec(Dec128::zero()), self.unit)
            .checked_add(&Quantity::new(Scalar::Dec(Dec128::zero()), rhs.unit), fx)?;
        self.zip_elements(rhs, probe.unit, budget, |a, b| {
            Ok(Quantity::new(a, self.unit)
                .checked_add(&Quantity::new(b, rhs.unit), fx)?
                .value)
        })
    }

    /// Elementwise vector - vector subtraction.
    pub fn sub(
        &self,
        rhs: &Self,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        check_same_len(self.len(), rhs.len())?;
        let probe = Quantity::new(Scalar::Dec(Dec128::zero()), self.unit)
            .checked_sub(&Quantity::new(Scalar::Dec(Dec128::zero()), rhs.unit), fx)?;
        self.zip_elements(rhs, probe.unit, budget, |a, b| {
            Ok(Quantity::new(a, self.unit)
                .checked_sub(&Quantity::new(b, rhs.unit), fx)?
                .value)
        })
    }

    /// Elementwise vector * vector multiplication.
    pub fn mul(&self, rhs: &Self, budget: &mut EvalBudget) -> Result<Self, ComputeError> {
        check_same_len(self.len(), rhs.len())?;
        let probe = Quantity::new(Scalar::Dec(Dec128::one()), self.unit)
            .checked_mul(&Quantity::new(Scalar::Dec(Dec128::one()), rhs.unit))?;
        self.zip_elements(rhs, probe.unit, budget, |a, b| {
            Ok(Quantity::new(a, self.unit)
                .checked_mul(&Quantity::new(b, rhs.unit))?
                .value)
        })
    }

    /// Elementwise vector / vector division.
    pub fn div(
        &self,
        rhs: &Self,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        check_same_len(self.len(), rhs.len())?;
        let probe = Quantity::new(Scalar::Dec(Dec128::one()), self.unit)
            .checked_div(&Quantity::new(Scalar::Dec(Dec128::one()), rhs.unit), fx)?;
        self.zip_elements(rhs, probe.unit, budget, |a, b| {
            Ok(Quantity::new(a, self.unit)
                .checked_div(&Quantity::new(b, rhs.unit), fx)?
                .value)
        })
    }

    /// Elementwise vector + scalar broadcast.
    pub fn add_scalar(
        &self,
        rhs: Quantity,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::zero()), self.unit).checked_add(&rhs, fx)?;
        self.map_elements(probe.unit, budget, |a| {
            Ok(Quantity::new(a, self.unit).checked_add(&rhs, fx)?.value)
        })
    }

    /// Elementwise vector - scalar broadcast.
    pub fn sub_scalar(
        &self,
        rhs: Quantity,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::zero()), self.unit).checked_sub(&rhs, fx)?;
        self.map_elements(probe.unit, budget, |a| {
            Ok(Quantity::new(a, self.unit).checked_sub(&rhs, fx)?.value)
        })
    }

    /// Elementwise scalar - vector broadcast.
    pub fn rsub_scalar(
        &self,
        lhs: Quantity,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let probe = lhs.checked_sub(&Quantity::new(Scalar::Dec(Dec128::zero()), self.unit), fx)?;
        self.map_elements(probe.unit, budget, |b| {
            Ok(lhs.checked_sub(&Quantity::new(b, self.unit), fx)?.value)
        })
    }

    /// Elementwise vector * scalar broadcast.
    pub fn mul_scalar(&self, rhs: Quantity, budget: &mut EvalBudget) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::one()), self.unit).checked_mul(&rhs)?;
        self.map_elements(probe.unit, budget, |a| {
            Ok(Quantity::new(a, self.unit).checked_mul(&rhs)?.value)
        })
    }

    /// Elementwise vector / scalar broadcast.
    pub fn div_scalar(
        &self,
        rhs: Quantity,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::one()), self.unit).checked_div(&rhs, fx)?;
        self.map_elements(probe.unit, budget, |a| {
            Ok(Quantity::new(a, self.unit).checked_div(&rhs, fx)?.value)
        })
    }

    /// Elementwise scalar / vector broadcast.
    pub fn rdiv_scalar(
        &self,
        lhs: Quantity,
        fx: Option<&FxTable>,
        budget: &mut EvalBudget,
    ) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::one()), lhs.unit)
            .checked_div(&Quantity::new(Scalar::Dec(Dec128::one()), self.unit), fx)?;
        self.map_elements(probe.unit, budget, |b| {
            Ok(lhs.checked_div(&Quantity::new(b, self.unit), fx)?.value)
        })
    }

    /// Elementwise vector ^ scalar exponentiation.
    pub fn pow_scalar(&self, exp: Quantity, budget: &mut EvalBudget) -> Result<Self, ComputeError> {
        let probe = Quantity::new(Scalar::Dec(Dec128::one()), self.unit).checked_pow(&exp)?;
        self.map_elements(probe.unit, budget, |a| {
            Ok(Quantity::new(a, self.unit).checked_pow(&exp)?.value)
        })
    }

    /// Applies a pure scalar function elementwise across a dimensionless vector.
    pub fn map_dimensionless_unary<F>(
        &self,
        budget: &mut EvalBudget,
        mut op: F,
    ) -> Result<Self, ComputeError>
    where
        F: FnMut(Scalar) -> Result<Scalar, NumberError>,
    {
        if !self.unit.dim().is_dimensionless() {
            return Err(ComputeError::UnitMismatch {
                reason: format!(
                    "expected dimensionless vector, got unit '{}'",
                    self.unit.symbol()
                ),
            });
        }
        self.map_elements(Unit::NONE, budget, |elem| {
            let scaled = Quantity::new(elem, self.unit).as_dimensionless_scalar()?;
            Ok(op(scaled)?)
        })
    }

    /// Returns `true` when this vector holds absolute offset temperatures (`°C`/`°F`).
    #[must_use]
    pub const fn is_offset_temperature(&self) -> bool {
        matches!(self.unit.temp_kind(), TempKind::Celsius | TempKind::Fahrenheit)
    }
}

impl fmt::Display for Vector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        let preview = self.elements.len().min(6);
        for (idx, elem) in self.elements.iter().take(preview).enumerate() {
            if idx > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{elem}")?;
        }
        if self.elements.len() > preview {
            write!(f, ", ... ({} items)", self.elements.len())?;
        }
        f.write_str("]")?;
        if !self.unit.symbol().is_empty() {
            write!(f, " {}", self.unit.symbol())?;
        }
        Ok(())
    }
}

fn check_same_len(lhs: usize, rhs: usize) -> Result<(), ComputeError> {
    if lhs != rhs {
        return Err(ComputeError::VectorLengthMismatch { lhs, rhs });
    }
    Ok(())
}

fn cmp_scalar_pair(a: Scalar, b: Scalar) -> Result<std::cmp::Ordering, ComputeError> {
    match (a, b) {
        (Scalar::Float(_), _) | (_, Scalar::Float(_)) => {
            Ok(a.to_finite_f64()?.cmp(&b.to_finite_f64()?))
        }
        _ => Ok(a.to_dec128()?.cmp(&b.to_dec128()?)),
    }
}

fn compute_range_steps(
    diff: Scalar,
    step: Scalar,
    max_vector_len: usize,
) -> Result<usize, ComputeError> {
    let ratio = diff.checked_div(step)?;
    let steps_i128 = match ratio {
        Scalar::Int(v, _) => v,
        Scalar::Dec(d) => {
            // Exact floor toward zero (ratio >= 0 by construction).
            let floored = d.checked_sub(d.checked_rem(Dec128::one())?)?;
            floored.to_i128_exact().ok_or(NumberError::Overflow)?
        }
        Scalar::Float(f) => {
            if f < FiniteF64::ZERO {
                return Ok(0);
            }
            let max_allowed = FiniteF64::from_i128(max_vector_len as i128);
            if f > max_allowed {
                return Err(ComputeError::MemoryBudgetExceeded {
                    kind: MemoryBudgetKind::VectorLength,
                    requested: max_vector_len.saturating_add(1),
                    used: 0,
                    limit: max_vector_len,
                });
            }
            f.get() as i128
        }
    };
    if steps_i128 < 0 {
        return Ok(0);
    }
    let steps_usize = usize::try_from(steps_i128).map_err(|_| ComputeError::MemoryBudgetExceeded {
        kind: MemoryBudgetKind::VectorLength,
        requested: usize::MAX,
        used: 0,
        limit: max_vector_len,
    })?;
    if steps_usize >= max_vector_len {
        return Err(ComputeError::MemoryBudgetExceeded {
            kind: MemoryBudgetKind::VectorLength,
            requested: steps_usize.saturating_add(1),
            used: 0,
            limit: max_vector_len,
        });
    }
    Ok(steps_usize)
}
