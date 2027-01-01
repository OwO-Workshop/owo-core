//! Multiplicative vector OOM ceilings and proportional CPU step budgets (`COMP-INV-04`, `COMP-INV-05`).
//!
//! All default caps originate from [`crate::core::limits`] (`PROG-051`). Memory reservations check
//! single-vector, per-tab, and per-workbook ceilings and call [`Vec::try_reserve_exact`] before
//! committing element counts. Step charges run before `O(n)` and `O(n log n)` vector operations.

use crate::core::limits::{
    MAX_EVAL_STEPS_PER_TAB, MAX_TAB_TOTAL_ELEMENTS, MAX_VECTOR_LEN, MAX_WORKBOOK_TOTAL_ELEMENTS,
};

use super::ComputeError;

/// Which memory ceiling rejected an attempted vector allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryBudgetKind {
    /// Single vector exceeded [`MAX_VECTOR_LEN`].
    VectorLength,
    /// Aggregate tab vector elements exceeded [`MAX_TAB_TOTAL_ELEMENTS`].
    TabElements,
    /// Aggregate workbook vector elements exceeded [`MAX_WORKBOOK_TOTAL_ELEMENTS`].
    WorkbookElements,
    /// Host allocator failed `Vec::try_reserve_exact`.
    AllocatorRejected,
}

/// Computes `ceil(log2(n))` using pure integer bit math (`0` for `n <= 1`).
#[must_use]
pub const fn ceil_log2(n: usize) -> usize {
    if n <= 1 {
        0
    } else {
        (usize::BITS - (n - 1).leading_zeros()) as usize
    }
}

/// Computes the proportional `O(n log n)` step charge `max(1, n * max(1, ceil_log2(n)))`.
///
/// Saturates to `usize::MAX` on overflow so huge `n` always fails closed against `max_steps`.
#[must_use]
pub const fn nlogn_cost(n: usize) -> usize {
    if n <= 1 {
        return 1;
    }
    let factor = ceil_log2(n);
    match n.checked_mul(factor) {
        Some(cost) if cost > 0 => cost,
        Some(_) => 1,
        None => usize::MAX,
    }
}

/// Pre-allocation memory budget enforcing `10k` / `100k` / `500k` vector element ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    max_vector_len: usize,
    max_tab_elements: usize,
    max_workbook_elements: usize,
    tab_elements: usize,
    workbook_elements: usize,
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryBudget {
    /// Constructs a memory budget initialized from [`crate::core::limits`] constants.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_limits(
            MAX_VECTOR_LEN,
            MAX_TAB_TOTAL_ELEMENTS,
            MAX_WORKBOOK_TOTAL_ELEMENTS,
        )
    }

    /// Constructs a memory budget with explicit single-vector, per-tab, and per-workbook ceilings.
    #[must_use]
    pub const fn with_limits(
        max_vector_len: usize,
        max_tab_elements: usize,
        max_workbook_elements: usize,
    ) -> Self {
        Self {
            max_vector_len,
            max_tab_elements,
            max_workbook_elements,
            tab_elements: 0,
            workbook_elements: 0,
        }
    }

    /// Elements committed in the current tab.
    #[must_use]
    pub const fn tab_elements(&self) -> usize {
        self.tab_elements
    }

    /// Elements committed across the current workbook.
    #[must_use]
    pub const fn workbook_elements(&self) -> usize {
        self.workbook_elements
    }

    /// Maximum elements permitted in one vector.
    #[must_use]
    pub const fn max_vector_len(&self) -> usize {
        self.max_vector_len
    }

    /// Resets per-tab element usage while retaining aggregate workbook usage across distinct tabs.
    pub fn reset_tab(&mut self) {
        self.tab_elements = 0;
    }

    /// Replaces the current tab's allocation in place, releasing its previous `tab_elements` from
    /// `workbook_elements` before resetting `tab_elements` to zero for a tab re-evaluation.
    pub fn replace_tab(&mut self) {
        // saturating_sub - tab_elements never exceeds workbook_elements; clamp prevents underflow.
        self.workbook_elements = self.workbook_elements.saturating_sub(self.tab_elements);
        self.tab_elements = 0;
    }

    /// Resets both per-tab and aggregate workbook element counters to zero.
    pub fn reset_workbook(&mut self) {
        self.tab_elements = 0;
        self.workbook_elements = 0;
    }

    /// Verifies that `len` elements fit within vector, tab, and workbook caps without mutating state.
    pub fn check_allocate(&self, len: usize) -> Result<(), ComputeError> {
        if len > self.max_vector_len {
            return Err(ComputeError::MemoryBudgetExceeded {
                kind: MemoryBudgetKind::VectorLength,
                requested: len,
                used: 0,
                limit: self.max_vector_len,
            });
        }
        let next_tab = self.tab_elements.checked_add(len);
        if next_tab.is_none_or(|v| v > self.max_tab_elements) {
            return Err(ComputeError::MemoryBudgetExceeded {
                kind: MemoryBudgetKind::TabElements,
                requested: len,
                used: self.tab_elements,
                limit: self.max_tab_elements,
            });
        }
        let next_wb = self.workbook_elements.checked_add(len);
        if next_wb.is_none_or(|v| v > self.max_workbook_elements) {
            return Err(ComputeError::MemoryBudgetExceeded {
                kind: MemoryBudgetKind::WorkbookElements,
                requested: len,
                used: self.workbook_elements,
                limit: self.max_workbook_elements,
            });
        }
        Ok(())
    }

    /// Checks all ceilings, allocates a `Vec<T>` via [`Vec::try_reserve_exact`], and commits `len`.
    ///
    /// On error, neither `tab_elements` nor `workbook_elements` is modified.
    pub fn reserve_vec<T>(&mut self, len: usize) -> Result<Vec<T>, ComputeError> {
        self.check_allocate(len)?;
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| {
            ComputeError::MemoryBudgetExceeded {
                kind: MemoryBudgetKind::AllocatorRejected,
                requested: len,
                used: self.tab_elements,
                limit: self.max_tab_elements,
            }
        })?;
        self.tab_elements += len;
        self.workbook_elements += len;
        Ok(out)
    }

    /// Commits `len` elements previously allocated via [`Self::reserve_scratch_vec`] after
    /// population succeeds, ensuring failed elementwise operations leave counters untouched.
    pub fn commit_reserved(&mut self, len: usize) -> Result<(), ComputeError> {
        self.check_allocate(len)?;
        self.tab_elements += len;
        self.workbook_elements += len;
        Ok(())
    }

    /// Allocates an ephemeral scratch `Vec<T>` via [`Vec::try_reserve_exact`] enforcing peak
    /// vector/tab/workbook caps without permanently charging `tab_elements` once dropped.
    pub fn reserve_scratch_vec<T>(&self, len: usize) -> Result<Vec<T>, ComputeError> {
        self.check_allocate(len)?;
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| {
            ComputeError::MemoryBudgetExceeded {
                kind: MemoryBudgetKind::AllocatorRejected,
                requested: len,
                used: self.tab_elements,
                limit: self.max_tab_elements,
            }
        })?;
        Ok(out)
    }
}

/// Pre-execution CPU step budget preventing runaway loops and `O(n log n)` sort bombs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepBudget {
    max_steps: usize,
    steps_used: usize,
}

impl Default for StepBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl StepBudget {
    /// Constructs a step budget capped at [`MAX_EVAL_STEPS_PER_TAB`].
    #[must_use]
    pub const fn new() -> Self {
        Self::with_limit(MAX_EVAL_STEPS_PER_TAB)
    }

    /// Constructs a step budget with an explicit maximum step count.
    #[must_use]
    pub const fn with_limit(max_steps: usize) -> Self {
        Self {
            max_steps,
            steps_used: 0,
        }
    }

    /// Steps consumed so far in the current tab evaluation.
    #[must_use]
    pub const fn steps_used(&self) -> usize {
        self.steps_used
    }

    /// Maximum steps permitted before fail-closed termination.
    #[must_use]
    pub const fn max_steps(&self) -> usize {
        self.max_steps
    }

    /// Resets consumed steps to zero for a new tab evaluation.
    pub fn reset(&mut self) {
        self.steps_used = 0;
    }

    /// Charges `cost` steps atomically before execution; leaves `steps_used` untouched on failure.
    pub fn charge(&mut self, cost: usize) -> Result<(), ComputeError> {
        let next = self.steps_used.checked_add(cost);
        match next {
            Some(total) if total <= self.max_steps => {
                self.steps_used = total;
                Ok(())
            }
            _ => Err(ComputeError::StepBudgetExceeded {
                requested: cost,
                used: self.steps_used,
                max_steps: self.max_steps,
            }),
        }
    }

    /// Charges a single evaluation step (`cost = 1`).
    pub fn charge_one(&mut self) -> Result<(), ComputeError> {
        self.charge(1)
    }

    /// Charges proportional `O(n)` step cost (`cost = max(1, n)`) before executing a linear op.
    pub fn charge_linear(&mut self, n: usize) -> Result<(), ComputeError> {
        self.charge(n.max(1))
    }

    /// Charges proportional `O(n log n)` step cost (`cost = nlogn_cost(n)`) before sorting.
    pub fn charge_nlogn(&mut self, n: usize) -> Result<(), ComputeError> {
        self.charge(nlogn_cost(n))
    }
}

/// Combined memory and CPU step budget threaded through every vector, stats, fn, and plot call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EvalBudget {
    /// Vector element allocation ceilings (`10k` / `100k` / `500k`).
    pub memory: MemoryBudget,
    /// Per-tab proportional CPU step ceiling (`50_000`).
    pub steps: StepBudget,
}

impl EvalBudget {
    /// Constructs a budget using [`crate::core::limits`] defaults.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            memory: MemoryBudget::new(),
            steps: StepBudget::new(),
        }
    }

    /// Constructs a budget with explicit memory and step ceilings.
    #[must_use]
    pub const fn with_limits(
        max_vector_len: usize,
        max_tab_elements: usize,
        max_workbook_elements: usize,
        max_steps: usize,
    ) -> Self {
        Self {
            memory: MemoryBudget::with_limits(
                max_vector_len,
                max_tab_elements,
                max_workbook_elements,
            ),
            steps: StepBudget::with_limit(max_steps),
        }
    }

    /// Resets per-tab memory and step counters while preserving workbook-wide element totals.
    pub fn reset_tab(&mut self) {
        self.memory.reset_tab();
        self.steps.reset();
    }

    /// Replaces the current tab's memory footprint in the workbook total and resets step usage.
    pub fn replace_tab(&mut self) {
        self.memory.replace_tab();
        self.steps.reset();
    }
}
